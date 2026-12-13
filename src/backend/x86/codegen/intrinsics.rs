//! x86-64 SSE/AES/CRC intrinsic emission and floating-point math intrinsics.
//!
//! Handles the `emit_intrinsic` trait method for the x86-64 backend, covering:
//! - Memory fences (lfence, mfence, sfence, pause, clflush)
//! - Non-temporal stores (movnti, movntdq, movntpd, movntps)
//! - SSE/SSE2 128-bit packed operations (arithmetic, compare, shuffle, shift)
//! - SSE2 element insertion/extraction and type conversion
//! - AES-NI encryption/decryption and key generation
//! - CLMUL carry-less multiplication
//! - CRC32 instructions
//! - Frame/return address intrinsics
//! - SSE scalar float math (sqrt, fabs) for F32/F64

use super::emit::{X86Codegen, is_xmm_reg, phys_reg_name, phys_reg_name_256};
use crate::backend::common::checked_vec_control;
use crate::backend::regalloc::PhysReg;
use crate::backend::state::{StackSlot, vector_reg_bank};
use crate::common::types::IrType;
use crate::ir::reexports::{IntrinsicOp, IrConst, Operand, Value, packed_var_shift_mnemonic};

/// The `__builtin_apply_args` block on x86-64: the six SysV integer argument
/// registers (the four Microsoft ones are among them), `%rax` for the `%al`
/// vector-register count of a variadic call, then `%xmm0`-`%xmm7`.
pub(super) const APPLY_ARGS_GPRS: [&str; 6] = ["rdi", "rsi", "rdx", "rcx", "r8", "r9"];
pub(super) const APPLY_ARGS_AL_OFFSET: i64 = 48;
pub(super) const APPLY_ARGS_XMM_OFFSET: i64 = 56;
pub(super) const APPLY_ARGS_XMMS: i64 = 8;

/// Bytes of the block that carry registers: everything up to the vector
/// registers when the function may not touch them (`-mno-sse`).
pub(super) const fn apply_args_block_bytes(no_sse: bool) -> i64 {
    if no_sse {
        APPLY_ARGS_XMM_OFFSET
    } else {
        APPLY_ARGS_XMM_OFFSET + 16 * APPLY_ARGS_XMMS
    }
}

/// Whether `func` calls `__builtin_apply_args`, i.e. needs its incoming
/// argument registers captured at entry.
pub(super) fn function_saves_apply_args(func: &crate::ir::reexports::IrFunction) -> bool {
    func.blocks.iter().any(|block| {
        block.instructions.iter().any(|inst| {
            matches!(
                inst,
                crate::ir::reexports::Instruction::Intrinsic {
                    op: IntrinsicOp::SaveApplyArgs,
                    ..
                }
            )
        })
    })
}

/// Result destination of a value-producing intrinsic.  Source-level `_mm_`
/// intrinsics write through a memory result slot (`dest_ptr`); internal pass
/// emission uses the SSA form (`dest`).  Both spellings name the same result,
/// so every value-producing emitter must honour both: a group that honours
/// only `dest_ptr` silently drops the instruction for the SSA form and leaves
/// the result unwritten -- a read of uninitialised memory with no diagnostic.
/// Every helper reached from a routed group checks `reg_assignments` for the
/// destination first and falls back to its slot, so both homings emit.
#[inline]
fn result_dest<'a>(dest: &'a Option<Value>, dest_ptr: &'a Option<Value>) -> Option<&'a Value> {
    dest_ptr.as_ref().or(dest.as_ref())
}

/// Element width selector for the packed integer compare emitter.
///
/// x86 gives `pcmpeq`/`pcmpgt` a suffix per element width and provides NO
/// unsigned form below AVX-512, so both widths share one implementation that
/// differs only in the mnemonic suffix and in the per-lane sign-bias
/// constant used to remap the unsigned order onto the signed one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum IntCmpLane {
    /// 32-bit lanes: `pcmpeqd` / `pcmpgtd`, bias 0x8000_0000.
    Dword,
    /// 8-bit lanes: `pcmpeqb` / `pcmpgtb`, bias 0x80 in every byte.
    Byte,
    /// 16-bit lanes: `pcmpeqw` / `pcmpgtw`, bias 0x8000 in every word.
    Word,
    /// 64-bit lanes: `pcmpeqq` (SSE4.1) / `pcmpgtq` (SSE4.2), bias
    /// 0x8000_0000_0000_0000.  No packed unsigned min/max below AVX-512,
    /// so `le` keeps the bias + invert form.
    Qword,
}

/// Mnemonic domain for the SSE2-baseline lane-mask select (see
/// `emit_sse_blendv_128`): the FP payloads use the legacy PS/PD encodings
/// (domain-matched), integer payloads use pand/pandn/por (integer domain,
/// no float-bypass delay on the lane data).
pub(super) enum BlendvDomain {
    Ps,
    Pd,
    Int,
}

/// A resolved source operand for a 256-bit VEX instruction: either a tiled
/// memory operand (the fold case) or a register the value is already in.
///
/// In AT&T VEX syntax only the FIRST source may be memory, and a register is
/// legal in exactly that position, so `vminps 0x28(%rsp), %ymm0, %ymm0` and
/// `vminps %ymm15, %ymm0, %ymm0` are the SAME instruction with the SAME
/// semantics -- one instruction each. Substituting the register therefore costs
/// nothing while removing a load uop and the stack traffic from every iteration
/// of a hot loop.
#[derive(Clone, Debug)]
enum VecArgSrc {
    Mem(String),
    Reg(&'static str),
}

/// Renders as a bare memory operand or a `%reg` register operand, so every
/// existing `format_args!("... {} ...", src)` site keeps working unchanged.
impl core::fmt::Display for VecArgSrc {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            VecArgSrc::Mem(m) => f.write_str(m),
            VecArgSrc::Reg(r) => write!(f, "%{}", r),
        }
    }
}

/// Per-lane width of an SSE2 lane-mask select (`vblendvps`/`vblendvpd`
/// semantics).  `None` at the call site means "no canonicalization": the
/// producing IR op's contract is a per-BIT select, so the raw mask is already
/// correct.  `Dword` is `_mm_blendv_ps` (sign bit 31 of each 32-bit lane),
/// `Qword` is `_mm_blendv_pd` (sign bit 63 of each 64-bit lane).
#[derive(Clone, Copy, PartialEq, Eq)]
enum SseBlendvLane {
    Dword,
    Qword,
}

impl X86Codegen {
    /// Emitter-side commutativity table for the 128-bit VEX memfold: may the
    /// folded load sit in the IR args[0] (src1) position? The IR analysis
    /// (`memfold_consumer_128`) is the admission authority and only marks
    /// args[0] for commutative ops; this table is the independent, fail-closed
    /// defense at the point of emission — a mnemonic not listed here is
    /// treated as non-commutative and the fold is materialised instead. The
    /// vocabulary is exactly the set of legacy mnemonics the `Vec*` dispatch
    /// passes to `emit_sse_binary_128` (an unknown mnemonic can only come
    /// from a NEW dispatch site, which must be added here — or reviewed —
    /// deliberately).
    fn sse128_mnemonic_commutative(inst: &str) -> bool {
        matches!(
            inst,
            // Integer/FP add and mul (wrapping/IEEE lane arithmetic).
            "paddb" | "paddw" | "paddd" | "paddq"
                | "pmullw" | "pmulld"
                // Two SIGNED word streams: products commute (SA-36).  NOT
                // `pmaddubsw`, whose sources differ in signedness.
                | "pmaddwd"
                | "addps" | "addpd" | "mulps" | "mulpd"
                // Bitwise (integer and FP domains alike — pure lane XOR).
                | "pand" | "por" | "pxor" | "xorps" | "xorpd"
                // Integer min/max (no FP unordered/±0 asymmetry).
                | "pminub" | "pmaxub" | "pminsw" | "pmaxsw"
                | "pminsd" | "pmaxsd" | "pminud" | "pmaxud"
                // Sum of absolute byte differences: |a - b| is symmetric.
                | "psadbw"
        )
    }
    /// Load a float operand into %xmm0. Handles both Value operands (from stack)
    /// and float constants (loaded via their bit pattern into rax first).
    fn float_operand_to_xmm0(&mut self, op: &Operand, is_f32: bool) {
        // This writes %xmm0 outside the sse_load_arg/store_dest cache
        // protocol: any vector last-store entry would become stale.
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        match op {
            Operand::Const(c) => {
                match c {
                    IrConst::F64(_) => {
                        self.emit_fp_operand_to_xmm(op, IrType::F64, "xmm0");
                    }
                    IrConst::F32(_) => {
                        self.emit_fp_operand_to_xmm(op, IrType::F32, "xmm0");
                    }
                    _ => {
                        // Integer or other constants - load to rax and move to xmm
                        self.operand_to_reg(op, "rax");
                        if is_f32 {
                            self.state.emit("    movd %eax, %xmm0");
                        } else {
                            self.state.emit("    movq %rax, %xmm0");
                        }
                    }
                }
            }
            Operand::Value(_) => {
                // Load from stack slot to rax, then to xmm0
                self.operand_to_reg(op, "rax");
                if is_f32 {
                    self.state.emit("    movd %eax, %xmm0");
                } else {
                    self.state.emit("    movq %rax, %xmm0");
                }
            }
        }
    }

    fn emit_nontemporal_store(
        &mut self,
        op: &IntrinsicOp,
        dest_ptr: &Option<Value>,
        args: &[Operand],
    ) {
        let Some(ptr) = dest_ptr else { return };
        match op {
            IntrinsicOp::Movnti => {
                self.operand_to_reg(&args[0], "rcx");
                self.value_to_reg(ptr, "rax");
                self.state.emit("    movnti %ecx, (%rax)");
            }
            IntrinsicOp::Movnti64 => {
                self.operand_to_reg(&args[0], "rcx");
                self.value_to_reg(ptr, "rax");
                self.state.emit("    movnti %rcx, (%rax)");
            }
            IntrinsicOp::Movntdq | IntrinsicOp::Movntpd | IntrinsicOp::Movntps => {
                // Register-aware source load (GPR bases / direct slots /
                // last-stored values). The DESTINATION may only use the
                // GPR-base form "(%r10)": movntdq/movntpd REQUIRE 16-byte
                // alignment, and a stack slot's address is only 8-aligned —
                // the direct-slot form "movntdq %xmm0, slot(%rsp)" faults
                // (#GP) on _Alignas(16) destinations. value_to_reg
                // materializes the address with the alignment dance.
                // MOVNTPS is SSE1: its source load must be MOVUPS (float
                // domain, and the only legal 16-byte load on an SSE1-only
                // target), never the SSE2 MOVDQU.
                let (load, inst) = match op {
                    IntrinsicOp::Movntpd => ("movdqu", "movntpd"),
                    IntrinsicOp::Movntps => ("movups", "movntps"),
                    _ => ("movdqu", "movntdq"),
                };
                // Under -mavx the VEX.128 spellings: a legacy store here would
                // mix with dirty upper YMM state whenever `vex_promote` declines.
                let (load, inst) = if self.vex128() {
                    (format!("v{load}"), format!("v{inst}"))
                } else {
                    (load.to_string(), inst.to_string())
                };
                let (load, inst) = (load.as_str(), inst.as_str());
                if let Some(mem) = self.vec_arg_mem(&args[0]) {
                    self.state
                        .emit_fmt(format_args!("    {} {}, %xmm0", load, mem));
                } else {
                    self.sse_load_arg(&args[0], "xmm0");
                }
                let mut stored = false;
                if let Some(reg) = self.dest_reg(ptr) {
                    if !is_xmm_reg(reg) && X86Codegen::VEC_BASE_SAFE_REGS.contains(&reg.0) {
                        self.state.emit_fmt(format_args!(
                            "    {} %xmm0, (%{})",
                            inst,
                            phys_reg_name(reg)
                        ));
                        stored = true;
                    }
                }
                if !stored {
                    self.value_to_reg(ptr, "rax");
                    self.state
                        .emit_fmt(format_args!("    {} %xmm0, (%rax)", inst));
                }
                self.state.sse_last_store_reg = false;
            }
            _ => {}
        }
    }

    /// Emit SSE binary 128-bit op: load xmm0 from arg0 ptr, xmm1 from arg1 ptr,
    /// apply the given SSE instruction, store result xmm0 to dest_ptr.
    /// Load a vector operand into an XMM register.
    ///
    /// When the operand is a slot-resolvable address (the common case for
    /// vector temporaries), emits a single `movdqu slot(%rbp), %xmmN`,
    /// skipping the address materialization + indirect load that the legacy
    /// path emitted. Falls back to the legacy address-in-%rax path for
    /// computed pointers, constants, and over-aligned allocas. The slot
    /// remains the value's home, so this is purely an addressing
    /// optimization — no semantic change.
    /// XMM register currently holding a 128-bit source VALUE, for lane
    /// extracts that can fold the staging copy into the shuffle/move that
    /// reads it.  Mirrors the `sse_load_arg` lookup order (allocator home
    /// first — the cross-block source of truth — then an in-block
    /// `vec_live_regs` claim).  Callers must have flushed the pending
    /// deferred store first; the register content is then current.
    pub(super) fn extract_src_xmm(&self, arg: &Operand) -> Option<&'static str> {
        let Operand::Value(v) = arg else {
            return None;
        };
        self.reg_assignments
            .get(&v.0)
            .copied()
            .filter(|r| is_xmm_reg(*r))
            .map(phys_reg_name)
            .or_else(|| self.state.vec_live_xmm(v.0))
    }

    pub(super) fn sse_load_arg(&mut self, arg: &Operand, xmm: &'static str) {
        if let Operand::Value(v) = arg {
            // Register-allocated vector value (Phase 3b vecreg): its CONTENT
            // lives in the assigned XMM register across blocks. This check
            // must come first — the fallback path below would hand the value
            // to operand_to_reg, which consults the same assignment and emits
            // `movq %xmmN, %rax; movdqu (%rax), ...`, reinterpreting the
            // vector's low 64 bits as an ADDRESS (simd_movnt SIGSEGV: the
            // loop-carried accumulator held in xmm6 was dereferenced).
            // vec_live_regs only tracks within a block; reg_assignments is
            // the source of truth at block boundaries.
            if let Some(&reg) = self.reg_assignments.get(&v.0) {
                if is_xmm_reg(reg) {
                    let name = phys_reg_name(reg);
                    // A pending deferred store to this value flowed through
                    // the register; anything else must be flushed before we
                    // potentially clobber xmm0/xmm1 scratch.
                    if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                        self.state.pending_vec_store = None;
                    } else {
                        self.flush_pending_vec_store_impl();
                    }
                    if name != xmm {
                        self.state.emit_fmt(format_args!(
                            "    {} %{}, %{}",
                            self.xmm_move(true),
                            name,
                            xmm
                        ));
                        // The home->scratch copy overwrites `xmm`: every
                        // OTHER value's claim on that bank just died.
                        self.state.vec_evict_bank_except(xmm, v.0);
                    }
                    self.state.sse_last_store_reg = false;
                    return;
                }
            }
            // CCC_ENABLE_VECREG: value provably in an XMM register. The
            // claim must name `%xmm` (the 256-bit emitters book `%ymm`
            // entries here); anything else falls through to the slot load.
            if let Some(held) = self.state.vec_live_xmm(v.0) {
                if held != xmm {
                    self.state.emit_fmt(format_args!(
                        "    {} %{}, %{}",
                        self.xmm_move(true),
                        held,
                        xmm
                    ));
                    // The move-aside overwrites `xmm`: every OTHER value's
                    // claim on that bank just died.
                    self.state.vec_evict_bank_except(xmm, v.0);
                    self.state.sse_last_store_val = Some(v.0);
                    self.state.sse_last_store_reg = true;
                    self.state.sse_last_store_reg_name = Some(xmm);
                }
                return;
            }
            // Single-entry last-store peephole, generalized to ANY source
            // register (pblendvb results live in %xmm2). A real load of some
            // other value clears `sse_last_store_reg`, so the held register is
            // provably untouched whenever this fires.
            if self.state.sse_last_store_reg && self.state.sse_last_store_val == Some(v.0) {
                let held = self.state.sse_last_store_reg_name.unwrap_or("xmm0");
                if held != xmm {
                    self.state.emit_fmt(format_args!(
                        "    {} %{}, %{}",
                        self.xmm_move(true),
                        held,
                        xmm
                    ));
                    self.state.vec_evict_bank_except(xmm, v.0);
                    self.state.sse_last_store_reg_name = Some(xmm);
                } else {
                    self.state.sse_last_store_reg = false;
                }
                // The deferred value really flowed through the register: the
                // pending store is never needed (the v5 win).
                if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                    self.state.pending_vec_store = None;
                }
                return;
            }
            // Real memory load: flush any pending deferred store first — this
            // load either reads the never-written slot or clobbers the holding
            // register (lazy-flush soundness rule).
            self.flush_pending_vec_store_impl();
            // GPR-base / direct-slot addressing: single memory operand, no
            // `movq %r10, %rax` round trip (the v5 compare-chain win).
            if let Some(mem) = self.value_ptr_mem_operand(v.0) {
                self.state.emit_fmt(format_args!(
                    "    {} {}, %{}",
                    self.xmm_move(false),
                    mem,
                    xmm
                ));
                // The load overwrites `xmm` with `v`'s data: every OTHER
                // value's claim on that bank is now stale.
                self.state.vec_evict_bank_except(xmm, v.0);
                self.state.sse_last_store_reg = false;
                return;
            }
        }
        self.flush_pending_vec_store_impl();
        self.operand_to_reg(arg, "rax");
        self.state.emit_fmt(format_args!(
            "    {} (%rax), %{}",
            self.xmm_move(false),
            xmm
        ));
        if let Operand::Value(v) = arg {
            self.state.vec_evict_bank_except(xmm, v.0);
        }
        self.state.sse_last_store_reg = false;
    }

    /// Store an XMM register to a vector operand's home slot.
    #[inline]
    pub(super) fn sse_store_dest(&mut self, dest_ptr: &Value, xmm: &'static str) {
        // CCC_ENABLE_VECREG redirect: keep the result in its allocated register.
        if let Some(&reg) = self.reg_assignments.get(&dest_ptr.0) {
            if is_xmm_reg(reg) {
                let name = phys_reg_name(reg);
                if name != xmm {
                    if vector_reg_bank(xmm) < 3 {
                        self.state.vec_evict_bank(xmm);
                    }
                    self.state.emit_fmt(format_args!(
                        "    {} %{}, %{}",
                        self.xmm_move(true),
                        xmm,
                        name
                    ));
                }
                self.state.vec_claim_live_reg(dest_ptr.0, name);
                self.state.sse_last_store_val = Some(dest_ptr.0);
                self.state.sse_last_store_reg = true;
                self.state.sse_last_store_reg_name = Some(name);
                return;
            }
        }
        let deferred = self.state.vector_defer_values.contains(&dest_ptr.0);
        if deferred && std::env::var("CCC_DEBUG_VDEFER").is_ok() {
            lccc::cli::stderr_line(format_args!(
                "[VDEFER-EMIT] deferring result store for dest_ptr={}",
                dest_ptr.0
            ));
        }
        use crate::backend::state::SlotAddr;
        if let Some(addr) = self.state.resolve_slot_addr(dest_ptr.0) {
            if let SlotAddr::Direct(slot) = addr {
                if !deferred {
                    self.state.emit_fmt(format_args!(
                        "    {} %{}, {}",
                        self.xmm_move(false),
                        xmm,
                        self.slot_ref(slot.0)
                    ));
                } else {
                    // Lazy flush: keep the store pending; emitted only if the
                    // value does not flow into its consumer via the register.
                    self.state.pending_vec_store = Some((dest_ptr.0, xmm, false));
                }
                // `xmm` now holds THIS value (stored or pending): every
                // OTHER value's claim on that bank is stale — the producing
                // op (pclmulqdq/blend/etc. destructive forms that stage
                // through the scratch) overwrote it (the crc_fold_state1
                // stale-claim class).
                self.state.vec_evict_bank_except(xmm, dest_ptr.0);
                self.state.sse_last_store_slot = Some(slot.0);
                self.state.sse_last_store_val = Some(dest_ptr.0);
                self.state.sse_last_store_reg = true;
                self.state.sse_last_store_reg_name = Some(xmm);
                return;
            }
        }
        if !deferred {
            self.value_to_reg(dest_ptr, "rax");
            self.state.emit_fmt(format_args!(
                "    {} %{}, (%rax)",
                self.xmm_move(false),
                xmm
            ));
        } else {
            self.state.pending_vec_store = Some((dest_ptr.0, xmm, false));
        }
        self.state.vec_evict_bank_except(xmm, dest_ptr.0);
        self.state.sse_last_store_val = Some(dest_ptr.0);
        self.state.sse_last_store_reg = true;
        self.state.sse_last_store_reg_name = Some(xmm);
    }

    /// Four-lane `int32` product, sign- and wrap-agnostic.
    ///
    /// `pmulld` is SSE4.1, so on the x86-64 baseline (SSE2 only -- what a
    /// plain `cc file.c` and CI both target) the whole `VecMulI32x4` family
    /// used to be unavailable and the vectorizer had to decline I32 multiply
    /// maps and dot products outright. SSE2 does have `pmuludq`
    /// (32x32 -> 64, unsigned) on the even dwords, and a C int32 product only
    /// keeps the low 32 bits of each product -- the same bits whether the
    /// operands are read as signed or unsigned. Four lanes therefore cost two
    /// `pmuludq` plus the shuffles that select the half of each 64-bit
    /// product we want, and the result is bit-identical to `pmulld`:
    ///
    /// ```text
    /// lo = pmuludq(x, y)         ; dwords [x0*y0, hi, x2*y2, hi]
    /// xh = pshufd(x, 0xf5)       ; [x1, x1, x3, x3]
    /// yh = pshufd(y, 0xf5)       ; [y1, y1, y3, y3]
    /// hi = pmuludq(xh, yh)       ; dwords [x1*y1, hi, x3*y3, hi]
    /// lo = pshufd(lo, 0x08)      ; [x0*y0, x2*y2, x0*y0, x2*y2]
    /// hi = pshufd(hi, 0x08)      ; [x1*y1, x3*y3, x1*y1, x3*y3]
    /// r  = punpckldq(hi, lo)     ; [x0*y0, x1*y1, x2*y2, x3*y3]
    /// ```
    ///
    /// The `pshufd` pair is not decoration: `pmuludq` writes a full 64-bit
    /// product into each lane, so the ODD dword of every lane holds the HIGH
    /// half of an even-lane product. Combining with `por` after a shift looks
    /// like it selects the low halves and does not -- it ORs that garbage
    /// into the odd lanes, which is exactly what a first cut of this
    /// sequence did — arithmetically right, and wrong for every product
    /// wider than 31 bits or negative; the corpus differential
    /// (`double_reduction` and `sha256_transform`, both of which read every
    /// lane's sign bit) rejected the checksum immediately.
    /// `punpckldq` overwrites the odd dwords instead of OR-ing into them.
    ///
    /// The reconstruction costs seven SIMD instructions for four products
    /// without requiring SSE4.1. This instruction
    /// count excludes operand loads and the result store; it is not a claim
    /// about runtime speedup over scalar multiplication.
    ///
    /// The third register is `%xmm2`, following the contract the other
    /// multi-step 128-bit emitters use: `stack_layout::regalloc_helpers`
    /// withholds it from the vector pool when this lowering can be reached
    /// (see `clobbers_xmm2`), so it is never somebody's live home.
    fn emit_int_mul_i32x4(&mut self, dest: &Value, args: &[Operand]) {
        if self.isa.sse41 {
            self.emit_sse_binary_128(dest, args, "pmulld");
            return;
        }
        assert!(
            args.len() >= 2,
            "VecMulI32x4: malformed intrinsic ({} args)",
            args.len()
        );
        // src2 FIRST, src1 second: `sse_load_arg` documents that args[1] may
        // still be the pending deferred value living in %xmm0, and loading
        // args[0] into %xmm0 would clobber it (the pending store is then
        // discarded as "consumed", leaving the never-written slot to be read
        // back). Same order as `emit_sse_binary_128` takes.
        // Vector binary intrinsics may carry a scalar integer lane constant
        // (e.g. `v * 3`); load it via a tiled `.rodata` constant rather than
        // passing the raw immediate to `sse_load_arg` (which treats non-values
        // as zero-displacement or invalid scalars).
        self.sse_load_vec_or_lane_const(&args[1], 4, "xmm1");
        self.sse_load_vec_or_lane_const(&args[0], 4, "xmm0");
        // xmm0 = lo, xmm2 = scratch; xmm1 is dead after its last use below.
        // A non-destructive shuffle selects the odd lanes while making the
        // scratch copy: one instruction instead of movdqa + psrlq. Only the
        // even dwords feed pmuludq; the duplicated odd dwords are irrelevant.
        self.state.emit("    pshufd $0xf5, %xmm0, %xmm2");
        self.state.emit("    pmuludq %xmm1, %xmm0");
        self.state.emit("    pshufd $0xf5, %xmm1, %xmm1");
        self.state.emit("    pmuludq %xmm1, %xmm2");
        self.state.emit("    pshufd $0x08, %xmm0, %xmm0");
        self.state.emit("    pshufd $0x08, %xmm2, %xmm2");
        self.state.emit("    punpckldq %xmm2, %xmm0");
        self.sse_store_dest(dest, "xmm0");
    }

    /// Shared tail of the SSE2 value-shaped reduction steps: fold the
    /// scratch registers `parts` into the 128-bit integer accumulator `acc`
    /// with `add` (`paddq` for the I64x2 widening sums, `paddd` for the I32x4
    /// masked sum), producing `dest`. Every home combination is handled, so
    /// the result never depends on the allocator unifying the accumulator
    /// web: the accumulator is read from its XMM home or staged into %xmm1
    /// by `sse_load_arg` (slot, live claim, deferred holder); the sum is
    /// formed in the destination's home when it has one (no extra copy) and
    /// in %xmm1 otherwise, then committed through the canonical SSE
    /// bookkeeping. A constant accumulator is the zero identity and seeds
    /// from the first part. Scratch: %xmm1 only; `parts` must not name it,
    /// and homes are xmm3..xmm15 (the vector pool never hands out
    /// xmm0/xmm1/xmm2), so no part aliases a home.
    fn fold_xmm_parts_into_acc(&mut self, dest: &Value, acc: &Operand, parts: &[&str], add: &str) {
        debug_assert!(!parts.is_empty() && !parts.contains(&"xmm1"));
        let dst_home = self.dest_xmm_home_name(dest);
        let work = dst_home.unwrap_or("xmm1");
        let mut rest = parts;
        match acc {
            Operand::Value(a) => {
                let src = self.dest_xmm_home_name(a).unwrap_or_else(|| {
                    self.sse_load_arg(acc, "xmm1");
                    "xmm1"
                });
                if src != work {
                    self.state
                        .emit_fmt(format_args!("    movdqa %{src}, %{work}"));
                }
            }
            Operand::Const(_) => {
                self.state
                    .emit_fmt(format_args!("    movdqa %{}, %{work}", parts[0]));
                rest = &parts[1..];
            }
        }
        for part in rest {
            self.state
                .emit_fmt(format_args!("    {add} %{part}, %{work}"));
        }
        self.state.vector_values.insert(dest.0);
        if dst_home.is_some() {
            self.sse_commit_dest_direct(dest, work);
        } else {
            self.sse_store_dest(dest, "xmm1");
        }
    }

    /// Load the I32 lanes at `mem` into register 0 (`%xmm0`, or `%ymm0` when
    /// `wide`) masked to `lane > rhs ? lane : 0`, for the AVX memory-shaped
    /// masked steps. A zero guard arriving as a register-homed hoisted splat
    /// folds the load into the max: `vpmaxsd MEM, %zero, %reg0` (max(lane, 0)
    /// is exactly the masked lane for every signed lane), one micro-fused
    /// instruction per step — Clang 23's form. A slot-homed zero splat is
    /// still the constant 0, so it takes the rodata `vpmaxsd`; every other
    /// guard goes through `emit_guarded_i32_lanes`.
    fn emit_masked_lanes_from_mem(&mut self, mem: &str, rhs: &Operand, wide: bool) {
        let reg = if wide { "ymm" } else { "xmm" };
        let zero_splat =
            matches!(rhs, Operand::Value(v) if self.masked_guard_zero_splats.contains(&v.0));
        if zero_splat {
            let home = if wide {
                self.vec_home_256(rhs)
            } else {
                self.vec_home_128(rhs)
            };
            if let Some(zero) = home {
                self.state
                    .emit_fmt(format_args!("    vpmaxsd {mem}, {zero}, %{reg}0"));
                return;
            }
        }
        self.state
            .emit_fmt(format_args!("    vmovdqu {mem}, %{reg}0"));
        if zero_splat {
            self.emit_guarded_i32_lanes(&Operand::Const(IrConst::I32(0)), wide);
        } else {
            self.emit_guarded_i32_lanes(rhs, wide);
        }
    }

    /// Legacy-SSE masked lanes: `%xmm0 = lane > rhs ? lane : 0` (signed),
    /// shared by the SSE2 masked reduction steps.
    ///  * rhs 0 with SSE4.1: `pmaxsd` against a rodata zero (max(lane, 0) is
    ///    exactly the masked lane for every signed lane, INT_MIN included).
    ///  * other constants: a 16-byte-aligned rodata splat folded into
    ///    `pcmpgtd` (legacy m128 operands need the alignment; the
    ///    `lane_const_rip_operand` pool is `.p2align 4`).
    ///  * the vectorizer's hoisted preheader splat: read from its XMM home,
    ///    or staged into %xmm2 from its (possibly unaligned) slot.
    ///  * any other run-time rhs: `movd` + `pshufd $0` into %xmm2.
    /// Scratch: %xmm1, plus %xmm2 for a staged splat (pool-withheld for the
    /// ops that call this, see `clobbers_xmm2`).
    fn emit_sse_guarded_i32_lanes(&mut self, rhs: &Operand) {
        let guard = match rhs {
            Operand::Const(c) => {
                let k = c.to_i64().map_or(0, |v| v as i32);
                if k == 0 && self.isa.sse41 {
                    let zero = self.lane_const_rip_operand(0, 4, 16);
                    self.state
                        .emit_fmt(format_args!("    pmaxsd {zero}, %xmm0"));
                    return;
                }
                self.lane_const_rip_operand(u64::from(k as u32), 4, 16)
            }
            Operand::Value(v) if self.masked_guard_splats.contains(&v.0) => {
                self.vec_home_128(rhs).unwrap_or_else(|| {
                    self.sse_load_arg(rhs, "xmm2");
                    "%xmm2".to_string()
                })
            }
            Operand::Value(_) => {
                self.operand_to_reg(rhs, "rax");
                self.state.emit("    movd %eax, %xmm2");
                self.state.emit("    pshufd $0, %xmm2, %xmm2");
                "%xmm2".to_string()
            }
        };
        self.state.emit("    movdqa %xmm0, %xmm1");
        self.state
            .emit_fmt(format_args!("    pcmpgtd {guard}, %xmm1"));
        self.state.emit("    pand %xmm1, %xmm0");
    }

    /// SSE2 4-lane MASKED equal-width sum: `acc(I32x4) += vec` for lanes
    /// with `lane > guard_rhs` (signed), zero for the rest. args =
    /// [accumulator, vec(4×I32), guard_rhs]. The value-shaped 128-bit
    /// sibling of VecMaskedAddI32x8 for the baseline target: per 4 elements
    /// `movdqa`+`pcmpgtd`+`pand`+`paddd` (one `pmaxsd`+`paddd` for a zero
    /// guard on SSE4.1), the loop GCC 16.2 leaves scalar at -O2 and Clang
    /// 23 / ICX 2026.2 vectorize the same way. Legacy encodings: the op is
    /// reachable without AVX (see `emit_widen_add_value_i32x4`).
    fn emit_masked_add_value_i32x4(&mut self, dest: &Value, args: &[Operand]) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        debug_assert!(
            args.len() >= 3,
            "VecMaskedAddValueI32x4: malformed intrinsic ({} args)",
            args.len()
        );
        self.sse_load_arg(&args[1], "xmm0");
        self.emit_sse_guarded_i32_lanes(&args[2]);
        self.fold_xmm_parts_into_acc(dest, &args[0], &["xmm0"], "paddd");
    }

    /// Fold the integer lanes in `%ymm0` into the 256-bit accumulator `acc`
    /// with `add` (`vpaddq` for the I64x4 widening steps, `vpaddd` for the
    /// I32x8 masked step), producing `dest`: one three-operand add reading
    /// the accumulator's YMM home (or `%ymm1`, staged from its slot) and
    /// writing the destination's home (or `%ymm0`, then stored). Every home
    /// combination is handled, so the result never depends on the register
    /// allocator unifying the accumulator web; a constant accumulator is the
    /// zero identity. Scratch: ymm0/ymm1 only.
    fn fold_ymm0_into_acc_256(&mut self, dest: &Option<Value>, acc: &Operand, add: &str) {
        let Some(d) = dest else {
            return;
        };
        let home = |cg: &Self, v: u32| {
            cg.reg_assignments
                .get(&v)
                .copied()
                .filter(|r| is_xmm_reg(*r))
                .map(phys_reg_name_256)
        };
        let dst = home(self, d.0).unwrap_or("ymm0");
        match acc {
            Operand::Value(a) => {
                let src = home(self, a.0).unwrap_or_else(|| {
                    self.avx_load_arg_to(acc, "ymm1");
                    "ymm1"
                });
                self.state
                    .emit_fmt(format_args!("    {add} %ymm0, %{src}, %{dst}"));
            }
            Operand::Const(_) => {
                if dst != "ymm0" {
                    self.state
                        .emit_fmt(format_args!("    vmovdqa %ymm0, %{dst}"));
                }
            }
        }
        self.state.vector_values.insert(d.0);
        self.avx_store_dest_from(d, dst);
    }

    /// Replace the I32 lanes loaded into register 0 (`%xmm0`, or `%ymm0`
    /// when `wide`) by `lane > rhs ? lane : 0`, the masked-sum step. Scratch
    /// is register 1 only, so a register-homed accumulator survives.
    ///  * rhs 0: `max(lane, 0)` is exactly `(lane > 0) & lane` for every
    ///    signed lane (INT_MIN included), so one `vpmaxsd` against a folded
    ///    rodata zero replaces zero idiom + compare + and. The composite op
    ///    cannot keep a hoisted zero register, so the zero idiom used to be
    ///    re-executed every iteration. (`vpmaxsd` is AVX at 128 bits.)
    ///  * other constants: a RIP-relative rodata splat folded into
    ///    `vpcmpgtd` (one micro-fused load+compare, no in-loop broadcast).
    ///  * the vectorizer's hoisted preheader splat: read from its home (or
    ///    staged into register 1 from its slot) — no in-loop broadcast.
    ///  * other run-time rhs: `vmovd` + broadcast (`vpshufd $0` keeps the
    ///    128-bit form AVX1-legal; `vpbroadcastd` for 256 bits, AVX2).
    fn emit_guarded_i32_lanes(&mut self, rhs: &Operand, wide: bool) {
        let (reg, total) = if wide { ("ymm", 32) } else { ("xmm", 16) };
        let guard = match rhs {
            Operand::Const(c) => match c.to_i64().map_or(0, |v| v as i32) {
                0 => {
                    let zero = self.lane_const_rip_operand(0, 4, total);
                    self.state
                        .emit_fmt(format_args!("    vpmaxsd {zero}, %{reg}0, %{reg}0"));
                    return;
                }
                k => self.lane_const_rip_operand(u64::from(k as u32), 4, total),
            },
            // The vectorizer's hoisted preheader splat (I32x8 for the wide
            // form, I32x4 for the 128-bit one): its home is the compare's
            // second source; a slot-homed splat stages into register 1,
            // which the 3-operand compare may read and overwrite.
            Operand::Value(v) if self.masked_guard_splats.contains(&v.0) => {
                let home = if wide {
                    self.vec_home_256(rhs)
                } else {
                    self.vec_home_128(rhs)
                };
                home.unwrap_or_else(|| {
                    if wide {
                        self.avx_load_arg_to(rhs, "ymm1");
                    } else {
                        self.sse_load_arg(rhs, "xmm1");
                    }
                    format!("%{reg}1")
                })
            }
            op => {
                self.operand_to_reg(op, "rax");
                self.state.emit("    vmovd %eax, %xmm1");
                if wide {
                    self.state.emit("    vpbroadcastd %xmm1, %ymm1");
                } else {
                    self.state.emit("    vpshufd $0, %xmm1, %xmm1");
                }
                format!("%{reg}1")
            }
        };
        // mask = lanes > rhs (AT&T: vpcmpgtd src2=rhs, src1=lanes).
        self.state
            .emit_fmt(format_args!("    vpcmpgtd {guard}, %{reg}0, %{reg}1"));
        self.state
            .emit_fmt(format_args!("    vpand %{reg}1, %{reg}0, %{reg}0"));
    }

    /// SSE2 4-lane value-shaped widening sum: `acc(I64x2) += sext4(vec)`.
    ///
    /// args = [accumulator, vec(4×I32)]. One 128-bit value in, two 64-bit
    /// widened halves folded into the accumulator:
    ///
    /// ```text
    /// xmm0 = {a0,a1,a2,a3}
    /// xmm1 = copy;  xmm2 = copy
    /// xmm1 = psrad $31 (signs)
    /// xmm2 = punpckldq(xmm1, xmm2) = {sext(a0), sext(a1)}
    /// xmm0 = punpckhdq(xmm1, xmm0) = {sext(a2), sext(a3)}
    /// acc  += xmm2; acc += xmm0
    /// ```
    ///
    /// The dual unpack is the exact inverse of GCC's SSE2 baseline form
    /// (psrad + punpck pair + two paddq per 4 elements) — `pmovsxdq` is
    /// SSE4.1 and the memory-shaped sibling is AVX2-only, so this is the
    /// only 4-lane widening step the SSE2 transform can use. Scratch is the
    /// reserved xmm0/xmm1/xmm2 triple: xmm0/xmm1 never enter the vector
    /// pool, and xmm2 is withheld by `clobbers_xmm2` whenever this op is
    /// present, so no live home is clobbered. Legacy (non-VEX) encodings:
    /// the op is reachable without AVX, and a legacy instruction next to a
    /// dirty upper half would cost an AVX->SSE transition anyway.
    fn emit_widen_add_value_i32x4(&mut self, dest: &Value, args: &[Operand]) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        debug_assert!(
            args.len() >= 2,
            "VecWidenAddValueI32x4ToI64x2: malformed intrinsic ({} args)",
            args.len()
        );
        self.sse_load_arg(&args[1], "xmm0");
        self.state.emit("    movdqa %xmm0, %xmm1");
        self.state.emit("    movdqa %xmm0, %xmm2");
        self.state.emit("    psrad $31, %xmm1");
        self.state.emit("    punpckldq %xmm1, %xmm2");
        self.state.emit("    punpckhdq %xmm1, %xmm0");
        self.fold_xmm_parts_into_acc(dest, &args[0], &["xmm2", "xmm0"], "paddq");
    }

    /// SSE2 4-lane MASKED value-shaped widening sum:
    /// `acc(I64x2) += sext4(vec)` for lanes with `lane > guard_rhs`
    /// (signed), zero for the rest. args = [accumulator, vec, guard_rhs].
    ///
    /// Masking happens at I32 BEFORE the dual unpack, which is exact only
    /// because the pcmpgtd mask is all-ones/all-zeros per lane
    /// (sext(a & m) == sext(a) & sext(m) for m ∈ {0, -1}) — the same
    /// identity the AVX2 memory-shaped sibling relies on:
    ///
    /// ```text
    /// xmm0 = {a0,a1,a2,a3};  xmm1 = copy;  xmm2 = broadcast(rhs)
    /// xmm1 = pcmpgtd(xmm2, xmm1)   = {-1 where a > rhs}
    /// xmm0 = pand(xmm1, xmm0)      = zero-masked I32 values
    /// ... dual unpack of xmm0 into xmm2 (low) / xmm0 (high) ...
    /// acc  += xmm2; acc += xmm0
    /// ```
    ///
    /// For the common `lane > 0` guarded sum (rhs = 0) the broadcast is a
    /// `pxor` zero. Scratch: the reserved xmm0/xmm1/xmm2 triple (see the
    /// unmasked sibling for the register-safety argument).
    fn emit_widen_masked_add_value_i32x4(&mut self, dest: &Value, args: &[Operand]) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        debug_assert!(
            args.len() >= 3,
            "VecWidenMaskedAddValueI32x4ToI64x2: malformed intrinsic ({} args)",
            args.len()
        );
        self.sse_load_arg(&args[1], "xmm0");
        // A masked lane is `a` where `a > K` and 0 elsewhere.  For a constant
        // `K >= -1` every surviving `a` is >= 0, so sign- and zero-extension
        // agree and no sign mask is needed.  The accumulator is consumed only
        // as a whole-vector sum (VecHorizontalAddI64x2 -- lane placement is
        // not part of the contract, cf. NEON's pairwise VecSadalpI32x4), so
        // the two qword halves need not be {a0,a1}/{a2,a3}: split each qword
        // instead, `lo = q & 0xffffffff` = {a0,a2} and `hi = q >> 32` =
        // {a1,a3}.  That is `pand`+`psrlq` on the vector ALUs where the
        // unpack form needs a zero register and two shuffle-port `punpck`s
        // (ICX 2026.2 emits the punpck form plus a hoisted zero).
        //
        // A constant `K` compares against a 16-byte-aligned .rodata splat
        // (`lane_const_rip_operand` pools are `.p2align 4`, as legacy-SSE
        // `pcmpgtd m128` requires) rather than re-splatting it through %eax
        // every iteration; a loop-invariant run-time `K` arrives as the
        // vectorizer's hoisted preheader splat (see
        // `emit_sse_guarded_i32_lanes`).
        //
        // The halves always end in xmm2 (lo) / xmm0 (hi): the shared fold
        // stages a slot-homed accumulator through xmm1.
        let guard = match &args[2] {
            Operand::Const(c) => Some(c.to_i64().map_or(0, |v| i64::from(v as i32))),
            _ => None,
        };
        match guard {
            Some(k) if k >= -1 => {
                let splat = self.lane_const_rip_operand(u64::from(k as u32), 4, 16);
                let low_dwords = self.lane_const_rip_operand(0xffff_ffff, 8, 16);
                self.state.emit("    movdqa %xmm0, %xmm2");
                self.state
                    .emit_fmt(format_args!("    pcmpgtd {splat}, %xmm2"));
                self.state.emit("    pand %xmm2, %xmm0");
                self.state.emit("    movdqa %xmm0, %xmm2");
                self.state
                    .emit_fmt(format_args!("    pand {low_dwords}, %xmm2"));
                self.state.emit("    psrlq $32, %xmm0");
            }
            _ => {
                // K < -1 or run-time K (scalar or the hoisted splat).
                self.emit_sse_guarded_i32_lanes(&args[2]);
                // Negative lanes may survive: dual sign-unpack.
                self.state.emit("    movdqa %xmm0, %xmm1");
                self.state.emit("    movdqa %xmm0, %xmm2");
                self.state.emit("    psrad $31, %xmm1");
                self.state.emit("    punpckldq %xmm1, %xmm2");
                self.state.emit("    punpckhdq %xmm1, %xmm0");
            }
        }
        self.fold_xmm_parts_into_acc(dest, &args[0], &["xmm2", "xmm0"], "paddq");
    }

    /// Lazy-flush a pending deferred vector-result store: the producer
    /// kept its result in the holding register instead of storing it. Called
    /// whenever anything is about to clobber that register, read the slot, or
    /// leave the block without the consumer having taken the value — emits the
    /// store that was originally skipped, making deferred stores sound by
    /// construction. No-op when nothing is pending.
    /// VLFOLD entry (see `compute_vector_memfold_values`): elide an eligible
    /// 256-bit or 128-bit load and remember its source memory operand for the
    /// adjacent consumer. Returns `true` when nothing must be emitted for this
    /// intrinsic. Falls back to the ordinary load path unless base/index are
    /// RA-homed GPRs (or a zero constant) — scratch `%rax`/`%rcx` addressing
    /// would not survive the intervening load — and unless the destination
    /// EVEN WHEN the destination has an XMM home.
    ///
    /// Folding removes the load outright, so the comparison is
    ///
    ///   homed load + consumer  ->  `vmovdqu mem, %ymmL` ; `op %ymmL, %ymmS, %ymmD`
    ///   folded load            ->  `op mem, %ymmS, %ymmD`
    ///
    /// one instruction and one live register fewer per iteration.  GCC's byte
    /// clamp is exactly the folded form (`vpminub (%rsi,%rax), %ymm3, %ymm0`).
    ///
    /// 128-bit loads join under `vex128()` (AVX1): the VEX.128 encoding of the
    /// consumer reads r/m128 with NO alignment requirement, exactly like the
    /// VEX.256 forms (the whole point of VEX). Legacy SSE memory operands
    /// would require 16-byte alignment the streamed objects do not carry, so
    /// the 128-bit families stay ordinary loads without AVX2.
    ///
    /// This used to bail on a homed destination, and that bail WAS
    /// load-bearing -- but the hazard was never the single-use census, it was
    /// operand RESOLUTION.  An elided value has no materialised contents, yet
    /// `vec_home_256`/`vec_home_128`/`vec_arg_mem` reported the allocator's
    /// register (never written) or the home slot (never written) as if it did.
    /// A consumer that did not take the memory-fold path then read garbage:
    /// measured as a wrong FNV hash in `vec_load_sink_memfold` and an outright
    /// failure in `vectorize_map_expr_tree`.
    ///
    /// Those three resolvers now consult `pending_vec_memfold` FIRST -- the
    /// home resolvers report "not homed" and `vec_arg_mem` reports the
    /// recorded source operand -- joining `avx_load_arg_to`, which already
    /// re-issued the load into whatever scratch register the caller asked
    /// for.  With resolution memfold-aware, every consumer path is covered:
    /// it either consumes the memory operand or re-issues the load.  The
    /// register the allocator reserved simply goes unwritten, which is sound
    /// because the value's only use is the consumer doing the folding.
    fn try_elide_vec_load(
        &mut self,
        dest: &Option<Value>,
        op: &IntrinsicOp,
        args: &[Operand],
    ) -> bool {
        let Some(d) = dest else {
            return false;
        };
        // `args.is_empty()` and not `args.len() < 2`: the raw-pointer load
        // families carry a single pointer operand, and the two-operand floor
        // used to reject them here -- silently, which is why every
        // `_mm*_op(_mm*_loadu_*(p), b)` shape kept its separate load even
        // though the analysis had already marked it foldable.
        if !self.state.vector_memfold_values.contains(&d.0)
            || self.state.pending_vec_memfold.is_some()
            || args.is_empty()
        {
            return false;
        }
        // A register-homed load may only be elided when its consumer is one
        // of the audited memfold-first emitters (see
        // `compute_vector_memfold_homed_ok`).  For every other consumer the
        // home would be reported as live by that consumer's own operand
        // lookup while never having been written.
        if self
            .reg_assignments
            .get(&d.0)
            .is_some_and(|r| is_xmm_reg(*r))
            && !self.state.vector_memfold_homed_ok.contains(&d.0)
        {
            return false;
        }
        // Two address spellings reach this point:
        //
        //   * the vectorizer's `VecLoad*` families carry `(base, index,
        //     disp)` and fold through the SIB builder below;
        //   * the user-facing `_mm*_loadu_*` families carry ONE pointer
        //     operand and fold through `value_ptr_mem_operand` (a fresh GPR
        //     home or a direct slot).
        //
        // Both end in the same `PendingVecMemfold`, so the consumer side is
        // shared and a consumer can never tell which spelling fed it.
        let raw_ptr = matches!(
            op,
            IntrinsicOp::Loaddqu
                | IntrinsicOp::Loadu256
                | IntrinsicOp::Load256
                | IntrinsicOp::LoaduPs256
                | IntrinsicOp::LoaduPd256
        );
        let load_aligned16 = !raw_ptr
            && args.len() >= 2
            && self.vec_access_is_aligned16(
                &args[0],
                &args[1],
                if args.len() >= 3 {
                    Self::vec_disp_arg(args, 2)
                } else {
                    0
                },
            );
        let (mnemonic, width): (&'static str, u32) = match op {
            IntrinsicOp::VecLoadF64x4 => ("vmovupd", 32),
            IntrinsicOp::VecLoadF32x8 => ("vmovups", 32),
            // VecLoadI16x16 is the halfword twin of VecLoadI8x32: the same
            // vmovdqu %ymm stream load, the same vec_mem_operand arg layout
            // (base, index, const disp). Without this arm the elision
            // rejected every halfword map loop's stream load — one extra
            // vmovdqu + register-home round trip per fold (Review F1).
            IntrinsicOp::VecLoadI32x8 | IntrinsicOp::VecLoadI8x32 | IntrinsicOp::VecLoadI16x16 => {
                ("vmovdqu", 32)
            }
            IntrinsicOp::VecLoadI64x4 => ("vmovdqu", 32),
            // The 128-bit twins (VEX.128 forms are alignment-free, hence the
            // avx2 gate — see the doc comment above).
            IntrinsicOp::VecLoadF64x2 if self.vex128() => {
                (if load_aligned16 { "vmovapd" } else { "vmovupd" }, 16)
            }
            IntrinsicOp::VecLoadF32x4 if self.vex128() => {
                (if load_aligned16 { "vmovaps" } else { "vmovups" }, 16)
            }
            IntrinsicOp::VecLoadI32x4
            | IntrinsicOp::VecLoadI64x2
            | IntrinsicOp::VecLoadI16x8
            | IntrinsicOp::VecLoadI8x16
                if self.vex128() =>
            {
                (if load_aligned16 { "vmovdqa" } else { "vmovdqu" }, 16)
            }
            // User-facing raw-pointer loads. `Load256` keeps its aligned
            // mnemonic: the alignment requirement is the LOAD's, and a
            // memory operand inherits it unchanged. The 128-bit arm is
            // inside the VEX.128 gate (`vex128`, AVX1) for the same reason as its `VecLoad`
            // twins (legacy-SSE `paddb m128` faults on an unaligned
            // stream). `Loadu512` is deliberately absent: the 512-bit
            // consumer side has no fold admission table yet.
            IntrinsicOp::LoaduPs256 => ("vmovups", 32),
            IntrinsicOp::LoaduPd256 => ("vmovupd", 32),
            IntrinsicOp::Loadu256 => ("vmovdqu", 32),
            IntrinsicOp::Load256 => ("vmovdqa", 32),
            IntrinsicOp::Loaddqu if self.vex128() => ("vmovdqu", 16),
            _ => return false,
        };
        if raw_ptr {
            // The pointer operand is a value whose HOME must still be
            // readable at the consumer: a fresh GPR home or a direct slot.
            // A stale or scratch-homed pointer refuses the fold, and the
            // ordinary load stages the address itself.
            if args.len() != 1 {
                return false;
            }
            let Some(mem) = self.operand_ptr_mem_operand(&args[0]) else {
                return false;
            };
            if std::env::var("CCC_DEBUG_VLFOLD").is_ok() {
                lccc::cli::stderr_line(format_args!(
                    "[VLFOLD-EMIT] elide rawptr load %{} <- {} {}",
                    d.0, mnemonic, mem
                ));
            }
            self.state.vector_values.insert(d.0);
            self.state.pending_vec_memfold = Some(crate::backend::state::PendingVecMemfold {
                val: d.0,
                mem,
                mnemonic,
                width,
            });
            return true;
        }
        // The allocator only hands out rbx/r8-r15 (never rsp/rbp/rdi/rsi/rdx
        // and never the scratch pair), all legal base AND index registers.
        let is_gpr = |r: PhysReg| (1..=16).contains(&r.0);
        let Some(base) = self.operand_reg(&args[0]).filter(|r| is_gpr(*r)) else {
            return false;
        };
        // Two operand layouts reach here, and the OFFSET slot means different
        // things in each:
        //
        //   * the vectorizer's `(base, index, disp)` triple -- args[1] is an
        //     index register (or a constant 0), args[2] the displacement;
        //   * the two-operand `(base, offset)` form every `VecLoad*` emitted
        //     by the lowering through `emit_vec_load{,_at}` uses -- args[1] is
        //     the byte offset, EITHER a constant (the displacement) or a
        //     register (the index).
        //
        // Both roles must be honoured in both layouts.  The first version of
        // this branch read the two-operand form as "constant displacement
        // only" and silently dropped a register offset, folding an indexed
        // load at the base address; the SLP corpus (`word_map`, `f32_map`)
        // reported it as a value mismatch rather than as a small measure.  So
        // the register case is explicit here too, and anything that is
        // neither a constant nor a GPR refuses the fold (the staged load is
        // always correct).
        let (index, disp) = if args.len() == 2 {
            match &args[1] {
                Operand::Const(c) => match c.to_i64() {
                    Some(k) => (None, k),
                    None => return false,
                },
                other => match self.operand_reg(other) {
                    Some(r) if is_gpr(r) => (Some(r), 0),
                    _ => return false,
                },
            }
        } else {
            let index = match &args[1] {
                Operand::Const(c) if c.to_i64() == Some(0) => None,
                Operand::Const(_) => return false,
                other => match self.operand_reg(other) {
                    Some(r) if is_gpr(r) => Some(r),
                    _ => return false,
                },
            };
            (index, Self::vec_disp_arg(args, 2))
        };
        // Deferred operands must use stable allocated homes, never scratch
        // registers whose contents can change before the consumer. Refuse
        // an unencodable displacement; the ordinary load stages it safely.
        if i32::try_from(disp).is_err() {
            return false;
        }
        let disp_str = if disp == 0 {
            String::new()
        } else {
            disp.to_string()
        };
        let mem = match index {
            Some(ix) => format!(
                "{}(%{},%{})",
                disp_str,
                phys_reg_name(base),
                phys_reg_name(ix)
            ),
            None => format!("{}(%{})", disp_str, phys_reg_name(base)),
        };
        if std::env::var("CCC_DEBUG_VLFOLD").is_ok() {
            lccc::cli::stderr_line(format_args!(
                "[VLFOLD-EMIT] elide load %{} <- {} {}",
                d.0, mnemonic, mem
            ));
        }
        self.state.vector_values.insert(d.0);
        self.state.pending_vec_memfold = Some(crate::backend::state::PendingVecMemfold {
            val: d.0,
            mem,
            mnemonic,
            width,
        });
        true
    }

    /// Memory operand of a pending VLFOLD load if `arg` is that value.
    fn memfold_operand(&self, arg: &Operand) -> Option<String> {
        match (arg, &self.state.pending_vec_memfold) {
            (Operand::Value(v), Some(pf)) if v.0 == pf.val => Some(pf.mem.clone()),
            _ => None,
        }
    }

    /// Narrow a pending VLFOLD load of `arg` to its low 16 bytes.
    ///
    /// Only the low half of a 256-bit value is consumed by a 256→128 cast,
    /// and that half sits at offset 0 of the same address, so the elided
    /// load can be re-issued as a VEX.128 load of identical mnemonic
    /// (`vmovdqu`/`vmovups`/`vmovupd`/`vmovdqa`: the 32-byte alignment
    /// requirement implies the 16-byte one). Every width-32 fold is one of
    /// those plain loads (`try_elide_vec_load`), so no broadcast or
    /// arithmetic fold can be narrowed by mistake. Returns `true` when the
    /// load is pending for `arg` and is now a 16-byte fold.
    fn narrow_pending_memfold_to_low_half(&mut self, arg: &Operand) -> bool {
        match (arg, self.state.pending_vec_memfold.as_mut()) {
            (Operand::Value(v), Some(pf)) if v.0 == pf.val => {
                pf.width = 16;
                true
            }
            _ => false,
        }
    }

    /// Memory operand of `arg`'s 256-bit data, when that data is current in
    /// memory and not held in any register.
    ///
    /// Every register-resident state of the value is excluded: a live YMM
    /// claim, the last register store, a deferred store of the value, and an
    /// XMM home (a register is authoritative even when a memory copy exists).
    /// Only then is the memory image the value's current contents, so a
    /// 16-byte read of its first half is exact. Other values' deferred
    /// stores are flushed first, exactly as the 256-bit reload does.
    fn low_half_memory_operand(&mut self, arg: &Operand) -> Option<String> {
        let Operand::Value(v) = arg else {
            return None;
        };
        if self
            .reg_assignments
            .get(&v.0)
            .is_some_and(|r| is_xmm_reg(*r))
            || self.state.vec_live_ymm(v.0).is_some()
            || (self.state.vec_last_store_reg && self.state.vec_last_store_val == Some(v.0))
            || self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0)
        {
            return None;
        }
        self.flush_pending_vec_store_impl();
        self.value_ptr_mem_operand(v.0)
    }

    /// The XMM alias of `arg`'s register home, when the value lives in one.
    ///
    /// Mirrors the register-home arm of `avx_load_arg_to`: a deferred store
    /// of the same value is retired (the register is its home), any other
    /// deferred store is flushed first. A value still pending as an elided
    /// load is not in its register yet, so it returns `None`.
    fn xmm_home_of(&mut self, arg: &Operand) -> Option<&'static str> {
        let Operand::Value(v) = arg else {
            return None;
        };
        if self
            .state
            .pending_vec_memfold
            .as_ref()
            .is_some_and(|pf| pf.val == v.0)
        {
            return None;
        }
        let reg = *self.reg_assignments.get(&v.0)?;
        if !is_xmm_reg(reg) {
            return None;
        }
        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
            self.state.pending_vec_store = None;
        } else {
            self.flush_pending_vec_store_impl();
        }
        Some(phys_reg_name(reg))
    }

    /// Materialise a pending VLFOLD load through the scratch register and
    /// its ordinary home (register or slot). Never expected on the analysed
    /// shapes; keeps the elision sound if an unexpected instruction
    /// intervenes. WIDTH-EXACT: a 128-bit fold materialises through `%xmm0`
    /// and the SSE store discipline reading ONLY 16 bytes — a 32-byte read
    /// of a 16-byte object could cross a page the program never touched —
    /// and a VEX.128 load zeroes the upper YMM half, so no upper half is
    /// written, exactly as by every other 128-bit VEX load.
    pub(super) fn materialize_pending_memfold(&mut self) {
        let Some(pf) = self.state.pending_vec_memfold.take() else {
            return;
        };
        if std::env::var("CCC_DEBUG_VLFOLD").is_ok() {
            lccc::cli::stderr_line(format_args!(
                "[VLFOLD-EMIT] materialising %{} (unexpected consumer)",
                pf.val
            ));
        }
        self.flush_pending_vec_store_impl();
        if pf.width == 16 {
            self.state
                .emit_fmt(format_args!("    {} {}, %xmm0", pf.mnemonic, pf.mem));
            self.sse_store_dest(&Value(pf.val), "xmm0");
        } else {
            self.state
                .emit_fmt(format_args!("    {} {}, %ymm0", pf.mnemonic, pf.mem));
            self.avx_store_dest(&Value(pf.val));
        }
        // The value now has a real home; a later deferral is not permitted
        // to skip the store again for this def.
        self.flush_pending_vec_store_impl();
    }

    pub(super) fn flush_pending_vec_store_impl(&mut self) {
        let Some((val_id, reg, is_256)) = self.state.pending_vec_store.take() else {
            return;
        };
        if std::env::var("CCC_DEBUG_VDEFER").is_ok() {
            lccc::cli::stderr_line(format_args!(
                "[VDEFER-EMIT] flushing pending store for val={}",
                val_id
            ));
        }
        let val = Value(val_id);
        use crate::backend::state::SlotAddr;
        let inst = if is_256 {
            "vmovdqu"
        } else {
            self.xmm_move(false)
        };
        if let Some(addr) = self.state.resolve_slot_addr(val_id) {
            if let SlotAddr::Direct(slot) = addr {
                self.state.emit_fmt(format_args!(
                    "    {} %{}, {}",
                    inst,
                    reg,
                    self.slot_ref(slot.0)
                ));
                if is_256 {
                    self.state.vec_last_store_slot = Some(slot.0);
                    self.state.vec_last_store_val = Some(val_id);
                    self.state.vec_last_store_reg = true;
                    self.state.vec_last_store_reg_name = Some(reg);
                } else {
                    self.state.sse_last_store_slot = Some(slot.0);
                    self.state.sse_last_store_val = Some(val_id);
                    self.state.sse_last_store_reg = true;
                    self.state.sse_last_store_reg_name = Some(reg);
                }
                return;
            }
        }
        self.value_to_reg(&val, "rax");
        self.state
            .emit_fmt(format_args!("    {} %{}, (%rax)", inst, reg));
        if is_256 {
            self.state.vec_last_store_val = Some(val_id);
            self.state.vec_last_store_reg = true;
            self.state.vec_last_store_reg_name = Some(reg);
        } else {
            self.state.sse_last_store_val = Some(val_id);
            self.state.sse_last_store_reg = true;
            self.state.sse_last_store_reg_name = Some(reg);
        }
    }

    /// True when a deferred vector result is pending in bank 0 or 1: the two
    /// banks of the scratch pair. Only then does the broadcast have to stage
    /// around it. A pending value in a claimable bank is untouched by any
    /// scratch write, and `service_pending_vec_store` covers the rest.
    pub(super) fn broadcast_keeps_pending(&self) -> bool {
        self.state
            .pending_vec_store
            .is_some_and(|(_, reg, _)| vector_reg_bank(reg) < 2)
    }

    /// The `(xmm, ymm)` pair an integer broadcast stages in. A bank-0 pending
    /// result is preserved by staging in bank 1. Every other case uses bank 0,
    /// which holds no state that must survive: `pending_vec_store` is the only
    /// deferred scratch state, and `broadcast_keeps_pending` covers it.
    pub(super) fn broadcast_scratch_pair(&self) -> (&'static str, &'static str) {
        match self.state.pending_vec_store {
            Some((_, reg, _)) if vector_reg_bank(reg) == 0 => ("xmm1", "ymm1"),
            _ => ("xmm0", "ymm0"),
        }
    }

    /// General `_mm256_set1_epi32` lowering: `vmovd` the scalar into the
    /// staging XMM, `vpbroadcastd` it across the staging YMM, then home the
    /// result. Writes only the staging bank, never a live pending bank.
    fn emit_broadcast_i32x8_general(&mut self, args: &[Operand], dest: &Option<Value>) {
        if !self.broadcast_keeps_pending() {
            // Commit any pending result before a write could reach its bank.
            self.flush_pending_vec_store_impl();
        }
        let (xmm_stage, ymm_stage) = self.broadcast_scratch_pair();
        self.operand_to_reg(&args[0], "rax");
        // VEX `vmovd`: this AVX2-only op must not mix in a legacy-SSE write
        // (an SSE/AVX transition with a dirty upper half on pre-Skylake/Zen
        // parts).
        if self.avx2_enabled {
            self.state
                .emit_fmt(format_args!("    vmovd %eax, %{xmm_stage}"));
            self.state
                .emit_fmt(format_args!("    vpbroadcastd %{xmm_stage}, %{ymm_stage}"));
        } else {
            self.emit_avx1_splat_from_gpr(
                crate::backend::x86_common::SplatLane::B4,
                (xmm_stage, ymm_stage),
            );
        }
        // Only the staging bank was written. Claims never name banks 0/1
        // (`vec_claim_live_reg` refuses them) and `vec_home_reg` records only
        // banks >= 2, so the scratch-only invalidation is exact: it drops the
        // `*_last_store_*` records that may name the bank and keeps every live
        // claim and the pending record.
        self.state.invalidate_vec_scratch_peephole();
        if let Some(d) = dest {
            self.state.vector_values.insert(d.0);
            // A deferred destination takes the single pending slot, so commit
            // the current pending value first or its store obligation is lost.
            if self.vec_dest_defers(d) {
                self.flush_pending_vec_store_impl();
            }
            // Homed like every other 256-bit result: a deferred destination
            // becomes the pending value, a register-homed one is claimed, and
            // a plain one is stored. No unconditional commit here.
            self.avx_store_dest_from(d, ymm_stage);
        }
    }

    /// True when a vector result `d` would take the single pending-store slot
    /// if it were stored from a scratch register: it has no register home and
    /// is deferred. The current pending value must be committed first.
    pub(super) fn vec_dest_defers(&self, d: &Value) -> bool {
        let register_homed = self
            .reg_assignments
            .get(&d.0)
            .is_some_and(|&reg| is_xmm_reg(reg));
        !register_homed && self.state.vector_defer_values.contains(&d.0)
    }

    /// True when a pending deferred vector result is read by THIS intrinsic as
    /// a whole-vector operand, so the store may stay pending and the operand
    /// load may be elided.
    ///
    /// Soundness rests on the lazy-flush discipline in `avx_load_arg_to`, which
    /// every operand load goes through: a path that reads the value from a
    /// register clears `pending_vec_store`, and every path that reads it from
    /// MEMORY calls `flush_pending_vec_store_impl` first. So leaving the store
    /// pending can never make a consumer observe an unwritten slot.
    pub(super) fn pending_vec_store_consumed_by(&self, op: &IntrinsicOp, args: &[Operand]) -> bool {
        use crate::backend::stack_layout::copy_coalescing::is_raw_reader_intrinsic;
        let Some((pval, _, _)) = self.state.pending_vec_store else {
            return false;
        };
        use crate::ir::intrinsics::IntrinsicOp as O;
        // `VecStoreF32x8` takes its datum in `args[0]` and its address in
        // `dest_ptr` and `args[1]`. The emitter reads the datum from its
        // register and clears the deferral on every path where the datum is
        // the pending value (see its arm), so the deferral is consumed here
        // rather than committed to its home: that commit is a store nothing
        // reads. The refusal below exists for ops whose destination may be
        // the pending value; a pending value in an address position is
        // refused, so that case keeps the conservative flush.
        if matches!(op, O::VecStoreF32x8) && !is_raw_reader_intrinsic(op) {
            return matches!(args.first(), Some(Operand::Value(v)) if v.0 == pval)
                && !args[1..]
                    .iter()
                    .any(|a| matches!(a, Operand::Value(v) if v.0 == pval));
        }
        args.iter()
            .any(|a| matches!(a, Operand::Value(v) if v.0 == pval))
            && !is_raw_reader_intrinsic(op)
            // Ops that write memory through `args` carry their destination
            // there rather than in `dest_ptr`, so nothing here can tell
            // whether the pending value is the datum or the destination. Which
            // arg is which is not knowable from the operand list alone, so the
            // whole family is refused rather than guessed at. (The explicit
            // legacy list below is the pre-existing policy; this is its
            // args-side generalisation, the same rule `copy_prop` applies when
            // folding a memcpy into an intrinsic.)
            && !op.writes_memory_via_args()
            && !matches!(
                op,
                O::Pblendvb128
                    | O::Sha256rnds2128
                    | O::Storedqu
                    | O::Storeu256
                    | O::Store256
                    | O::Storeldi128
                    | O::Movntdq
                    | O::Movntpd
                    | O::Movntps
                    | O::Movntdq256
                    | O::Movntpd256
                    | O::Movntps256
                    | O::Movntdqa128
                    | O::Movntdqa256
            )
            && op.vmaskmov_form().is_none()
    }

    /// Lazy-flush entry check for an intrinsic about to be emitted: if a
    /// deferred vector result is pending and this instruction is NOT the
    /// cache-aware consumer of that value, flush the store first — this
    /// instruction may clobber the holding register or rely on slot contents.
    fn service_pending_vec_store(&mut self, op: &IntrinsicOp, args: &[Operand]) {
        // The integer broadcast stages around a live bank-0/1 result, so it
        // neither clobbers that result nor needs to commit it.
        if matches!(op, IntrinsicOp::VecBroadcastI32x8) && self.broadcast_keeps_pending() {
            return;
        }
        if !self.pending_vec_store_consumed_by(op, args) {
            if self.preserve_pending_select_mask_across_compare(op, args) {
                return;
            }
            self.flush_pending_vec_store_impl();
        }
    }

    #[inline]
    /// The destination's register home when it coincides with `a0`'s, and
    /// `a0` is an ordinary register-resident operand: the RA's destructive
    /// coalescing (the first source dies at this instruction). Returns the
    /// home's name, or `None` when the staged path must run.
    fn sha_destructive_home(&self, dest: &Value, a0: &Value, a1: &Value) -> Option<&'static str> {
        if a0.0 == a1.0 {
            return None;
        }
        let dest_reg = *self.reg_assignments.get(&dest.0)?;
        if !is_xmm_reg(dest_reg) || self.reg_assignments.get(&a0.0) != Some(&dest_reg) {
            return None;
        }
        if self
            .state
            .pending_vec_memfold
            .as_ref()
            .is_some_and(|pf| pf.val == a0.0)
        {
            return None;
        }
        Some(phys_reg_name(dest_reg))
    }

    /// In-place SHA-NI two-operand form (`sha1msg1/msg2/nexte`,
    /// `sha256msg1/msg2`). Every one of them is destructive in its first
    /// source and reads its second source (`xmm2/m128`) without writing it,
    /// so when the destination shares the first source's home the whole
    /// instruction is one `op %src, %home`: no staging through `%xmm0` and
    /// no write-back. Returns `false` (emitting nothing) when the shape does
    /// not hold.
    fn try_emit_sha_binary_in_place(
        &mut self,
        dest_ptr: &Value,
        args: &[Operand],
        inst: &str,
    ) -> bool {
        let (Operand::Value(a0), Operand::Value(a1)) = (&args[0], &args[1]) else {
            return false;
        };
        let Some(target) = self.sha_destructive_home(dest_ptr, a0, a1) else {
            return false;
        };
        let Some(src) = self.vec_operand_reg(a1) else {
            return false;
        };
        if src == target {
            return false;
        }
        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(a1.0) {
            self.state.pending_vec_store = None;
        }
        self.state
            .emit_fmt(format_args!("    {} %{}, %{}", inst, src, target));
        self.sse_mark_in_place(dest_ptr, target);
        true
    }

    /// In-place `sha256rnds2` (see the arm in `emit_intrinsic`). Operands:
    /// `args = [cdgh, abef, wk]`. Returns `false`, emitting nothing, when the
    /// destination does not share CDGH's home or ABEF has no register home.
    fn try_emit_sha256rnds2_in_place(&mut self, dptr: &Value, args: &[Operand]) -> bool {
        let (Operand::Value(cdgh), Operand::Value(abef)) = (&args[0], &args[1]) else {
            return false;
        };
        let Some(target) = self.sha_destructive_home(dptr, cdgh, abef) else {
            return false;
        };
        let Some(src) = self.vec_operand_reg(abef) else {
            return false;
        };
        if src == target {
            return false;
        }
        // WK is the implicit %xmm0 operand; no register home is %xmm0, so
        // it is always staged there.
        self.sse_load_arg(&args[2], "xmm0");
        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(abef.0) {
            self.state.pending_vec_store = None;
        }
        self.state
            .emit_fmt(format_args!("    sha256rnds2 %xmm0, %{}, %{}", src, target));
        self.sse_mark_in_place(dptr, target);
        true
    }

    /// Legacy-encoded SHA-NI binary op `inst %xmm1, %xmm0` (dst = args[0],
    /// src = args[1]), stored to `dest_ptr`.  SHA-NI has no VEX encoding, so
    /// this never takes the `v`-prefixed route of `emit_sse_binary_128`.
    /// In place when the destination shares the first source's home.
    pub(super) fn emit_sha_binary_128(&mut self, dest_ptr: &Value, args: &[Operand], inst: &str) {
        assert!(
            args.len() >= 2,
            "emit_sha_binary_128: malformed intrinsic {} ({} args)",
            inst,
            args.len()
        );
        if self.try_emit_sha_binary_in_place(dest_ptr, args, inst) {
            return;
        }
        self.sse_load_arg(&args[0], "xmm0");
        self.sse_load_arg(&args[1], "xmm1");
        self.state
            .emit_fmt(format_args!("    {} %xmm1, %xmm0", inst));
        self.sse_store_dest(dest_ptr, "xmm0");
    }

    /// `movss` / `movsd` merge: the result takes its low lane (64 bits for
    /// `movsd`) from `args[1]` and its upper lanes from `args[0]`. This is
    /// `_mm_move_ss` / `_mm_move_sd`, and `_mm_set_ss(x)` when `args[0]` is a
    /// zero register.
    ///
    /// The VEX form is three-operand, `vmovss %src, %base, %dst`, so the
    /// upper lanes come from `%base` and no legacy-SSE instruction runs while
    /// the upper YMM state may be dirty. The legacy form is two-operand and
    /// its destination must already hold `args[0]`. Both forms write `d` via
    /// `sse_store_dest`, which works for a register home and for a slot, so
    /// one helper serves the memory-result and the value-result emitters.
    pub(super) fn emit_movs_merge_128(&mut self, d: &Value, args: &[Operand], op: &IntrinsicOp) {
        assert!(
            args.len() >= 2,
            "emit_movs_merge_128: malformed intrinsic {:?} ({} args)",
            op,
            args.len()
        );
        let inst = if matches!(op, IntrinsicOp::Movsd128) {
            "movsd"
        } else {
            "movss"
        };
        // %xmm0 and %xmm1 are scratch and never hold a register-assigned value,
        // so loading the second source first cannot clobber the first.
        self.sse_load_arg(&args[1], "xmm1");
        self.sse_load_arg(&args[0], "xmm0");
        if self.vex128() {
            self.state
                .emit_fmt(format_args!("    v{} %xmm1, %xmm0, %xmm0", inst));
        } else {
            self.state
                .emit_fmt(format_args!("    {} %xmm1, %xmm0", inst));
        }
        self.sse_store_dest(d, "xmm0");
    }

    /// `{x, 0, 0, 0}` (`_mm_set_ss(x)`): lane 0 is the scalar `x`, lanes 1..3
    /// are zero. The scalar is loaded into %xmm0, the zero is a register idiom
    /// in %xmm1, and one merge completes the value in %xmm1. The merge takes
    /// lane 0 from its last source and lanes 1..3 from its middle source, so
    /// `vmovss %xmm0, %xmm1, %xmm1` keeps the zeroed %xmm1 in lanes 1..3. The
    /// legacy two-operand `movss %xmm0, %xmm1` writes only lane 0 of %xmm1 and
    /// keeps its zero upper lanes. Nothing is broadcast, and no lane is copied
    /// through a stack image.
    pub(super) fn emit_set_lane0_f32x4(&mut self, d: &Value, args: &[Operand]) {
        assert!(
            !args.is_empty(),
            "emit_set_lane0_f32x4: malformed intrinsic (no scalar operand)"
        );
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        self.emit_fp_operand_to_xmm(&args[0], IrType::F32, "xmm0");
        if self.vex128() {
            self.state.emit("    vxorps %xmm1, %xmm1, %xmm1");
            self.state.emit("    vmovss %xmm0, %xmm1, %xmm1");
        } else {
            self.state.emit("    xorps %xmm1, %xmm1");
            self.state.emit("    movss %xmm0, %xmm1");
        }
        self.state.vector_values.insert(d.0);
        self.sse_store_dest(d, "xmm1");
    }

    pub(super) fn emit_sse_binary_128(
        &mut self,
        dest_ptr: &Value,
        args: &[Operand],
        sse_inst: &str,
    ) {
        // Load operands into separate registers (direct slot addressing when
        // possible), perform the op, store the result to the destination slot.
        //
        // If args[1] is still provably in %xmm0 (the last-stored / deferred
        // value), load it FIRST into %xmm1 (a reg-to-reg move) so that
        // args[0]'s load into %xmm0 cannot clobber it. This makes the v5
        // deferred-store sound for the common `r = op(x, fresh_result)` shape.
        assert!(
            args.len() >= 2,
            "emit_sse_binary_128: malformed intrinsic {} ({} args)",
            sse_inst,
            args.len()
        );
        // A lane constant in the src2 position: `.rodata` r/m operand
        // (VEX.128 three-operand under AVX, legacy `op MEM, dst` below).
        if let Some(lane_bytes) = Self::int_lane_const_bytes(args.get(1)) {
            let vex = format!("v{}", sse_inst);
            if self.try_emit_bitwise_lane_const(dest_ptr, args, lane_bytes, false, &vex) {
                return;
            }
        }

        // VLFOLD (memfold-FIRST, before every in-place/accumulator path —
        // the emit_avx_binary_256_inner discipline): an elided single-use
        // 128-bit load becomes the consumer's r/m operand. AT&T VEX order
        // is `vop src2, src1, dst` and only the FIRST textual operand may
        // be memory, so:
        //   * the fold in args[1] (src2) emits `vop MEM, src1, dst` —
        //     legal for EVERY op (the r/m slot is exactly src2);
        //   * the fold in args[0] (src1) is only admitted by the IR
        //     analysis for COMMUTATIVE ops and emits `vop MEM, src2, dst`
        //     (= src2 op MEM = src1 op src2); the mnemonic table below is
        //     the emitter-side defense — an unknown mnemonic materialises
        //     instead of guessing.
        // Width-matched to 16: a foreign-width fold can never reach here
        // (the safety net materialises it first); this is defense.
        if self.vex128() {
            if let Some(pf) = self.state.pending_vec_memfold.clone() {
                if pf.width == 16 {
                    let at1 = matches!(&args[1], Operand::Value(v) if v.0 == pf.val);
                    let at0 = matches!(&args[0], Operand::Value(v) if v.0 == pf.val);
                    if at0 && at1 {
                        // The SAME elided value in both operand positions:
                        // the IR analysis rejects this shape (a0 == a1), so
                        // reaching it means an unanalysed producer —
                        // materialise rather than fold one side and read the
                        // never-written register for the other.
                        self.materialize_pending_memfold();
                    } else if at1 || (at0 && Self::sse128_mnemonic_commutative(sse_inst)) {
                        let dst_home = self.dest_xmm_home_name(dest_ptr);
                        let (mem_operand, reg_operand) = if at1 {
                            let src1 = self.vex128_source(&args[0], "xmm0");
                            (pf.mem, src1)
                        } else {
                            let src2 = self.vex128_source(&args[1], "xmm1");
                            (pf.mem, src2)
                        };
                        let dst = match dst_home {
                            Some(name) => format!("%{}", name),
                            None => "%xmm0".to_string(),
                        };
                        self.state.emit_fmt(format_args!(
                            "    v{} {}, {}, {}",
                            sse_inst, mem_operand, reg_operand, dst
                        ));
                        self.finish_lane_dest(dest_ptr, dst_home.unwrap_or("xmm0"));
                        self.state.pending_vec_memfold = None;
                        return;
                    } else if at0 || at1 {
                        // The op names the folded value but cannot fold it
                        // here (non-commutative src1 position, or an
                        // unrecognised mnemonic): materialise the load and
                        // fall through to the ordinary paths.
                        self.materialize_pending_memfold();
                    }
                }
            }
        }

        // In-place two-operand form (destructive-form coalescing in the
        // RA): the destination shares the first operand's home — the first
        // operand's last mention is this very instruction — and the second
        // operand resolves to a register (held deferred value, block-local
        // live register, or home).  One `op %src, %dst`, no staging.
        if let Some(&dest_reg) = self.reg_assignments.get(&dest_ptr.0) {
            if is_xmm_reg(dest_reg) {
                if let (Operand::Value(a0), Operand::Value(a1)) = (&args[0], &args[1]) {
                    if a0.0 != a1.0 && self.reg_assignments.get(&a0.0) == Some(&dest_reg) {
                        let target = phys_reg_name(dest_reg);
                        if let Some(src) = self.vec_operand_reg(a1) {
                            if src != target {
                                // The consumed second operand's pending
                                // deferred store (single-use by
                                // construction) flowed through its register.
                                if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(a1.0) {
                                    self.state.pending_vec_store = None;
                                }
                                // VEX form under AVX: the legacy 2-operand
                                // `op %src, %target` is SSE-encoded, and
                                // mixing it with the VEX shift/load forms
                                // in one loop pays a SSE→VEX transition
                                // penalty on every execution (the known
                                // mixing follow-up). The non-destructive
                                // encoding with dst == src1 is
                                // semantically identical.
                                if self.vex128() {
                                    self.state.emit_fmt(format_args!(
                                        "    v{} %{}, %{}, %{}",
                                        sse_inst, src, target, target
                                    ));
                                } else {
                                    self.state.emit_fmt(format_args!(
                                        "    {} %{}, %{}",
                                        sse_inst, src, target
                                    ));
                                }
                                self.sse_mark_in_place(dest_ptr, target);
                                return;
                            }
                        }
                    }
                }
            }
        }

        // A loop-carried accumulator and its backedge result are coalesced.
        // When args[1] is the freshly produced/deferred value in an XMM
        // register, update the assigned accumulator directly instead of
        // copying both inputs through xmm0/xmm1 and copying the result back.
        if let Some(&dest_reg) = self.reg_assignments.get(&dest_ptr.0) {
            if is_xmm_reg(dest_reg) {
                if let (Operand::Value(acc), Operand::Value(fresh)) = (&args[0], &args[1]) {
                    let acc_same = self
                        .reg_assignments
                        .get(&acc.0)
                        .is_some_and(|r| *r == dest_reg);
                    let fresh_held = self.state.sse_last_store_reg
                        && self.state.sse_last_store_val == Some(fresh.0);
                    if acc_same && fresh_held {
                        let held = self.state.sse_last_store_reg_name.unwrap_or("xmm0");
                        let target = phys_reg_name(dest_reg);
                        // VEX form under AVX (same reasoning as the
                        // in-place path above: no legacy/VEX mixing in
                        // one loop body).
                        if self.vex128() {
                            self.state.emit_fmt(format_args!(
                                "    v{} %{}, %{}, %{}",
                                sse_inst, held, target, target
                            ));
                        } else {
                            self.state
                                .emit_fmt(format_args!("    {} %{}, %{}", sse_inst, held, target));
                        }
                        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(fresh.0) {
                            self.state.pending_vec_store = None;
                        }
                        self.state.vec_claim_live_reg(dest_ptr.0, target);
                        self.state.sse_last_store_val = Some(dest_ptr.0);
                        self.state.sse_last_store_reg = true;
                        self.state.sse_last_store_reg_name = Some(target);
                        return;
                    }
                }
            }
        }

        // VEX.128 three-operand fast path (AVX2 enabled): every SSE2
        // integer/FP SIMD op has a non-destructive VEX.128 encoding
        // `v<op> SRC2, SRC1, DST`.  With both sources resolved to their
        // homes (or the %xmm0/%xmm1 scratch pair) and the destination to
        // its RA home, the op is ONE instruction with zero staging --
        // the register-register chains the destructive-form pre-
        // allocation builds (ARX rounds, accumulator chains) lower
        // without any movdqa at all.  Operand order follows the legacy
        // contract: args[0] is src1, args[1] is src2 (sub: src1-src2).
        if self.vex128() {
            let src1 = self.vex128_source(&args[0], "xmm0");
            let src2 = self.vex128_source(&args[1], "xmm1");
            let dst_home = self.dest_xmm_home_name(dest_ptr);
            let dst = match dst_home {
                Some(name) => format!("%{}", name),
                None => "%xmm0".to_string(),
            };
            if !(src1 == "%xmm0" && src2 == "%xmm0") {
                self.state.emit_fmt(format_args!(
                    "    v{} {}, {}, {}",
                    sse_inst, src2, src1, dst
                ));
                self.finish_lane_dest(dest_ptr, dst_home.unwrap_or("xmm0"));
                return;
            }
        }

        // Map broadcast in an assigned XMM family plus a streamed current
        // value in xmm0: the legacy two-operand form can consume both directly.
        if let (Operand::Value(current), Operand::Value(invariant)) = (&args[0], &args[1]) {
            let current_held = self.state.sse_last_store_reg
                && self.state.sse_last_store_val == Some(current.0)
                && self.state.sse_last_store_reg_name == Some("xmm0");
            if current_held {
                if let Some(&reg) = self.reg_assignments.get(&invariant.0) {
                    if is_xmm_reg(reg) {
                        self.state.emit_fmt(format_args!(
                            "    {} %{}, %xmm0",
                            sse_inst,
                            phys_reg_name(reg)
                        ));
                        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(current.0) {
                            self.state.pending_vec_store = None;
                        }
                        self.state.sse_last_store_reg = false;
                        self.sse_store_dest(dest_ptr, "xmm0");
                        return;
                    }
                }
            }
        }

        if args[0] == args[1] {
            self.sse_load_arg(&args[0], "xmm0");
            self.state
                .emit_fmt(format_args!("    {} %xmm0, %xmm0", sse_inst));
            self.sse_store_dest(dest_ptr, "xmm0");
            return;
        }

        if self.emit_sse_legacy_home_form(dest_ptr, &args[0], &args[1], sse_inst)
            || self.emit_sse_dying_operand_form(dest_ptr, args, sse_inst)
        {
            return;
        }

        let a1_last = matches!(&args[1], Operand::Value(v)
            if self.state.sse_last_store_reg && self.state.sse_last_store_val == Some(v.0));
        if a1_last {
            self.sse_load_arg(&args[1], "xmm1");
            self.sse_load_arg(&args[0], "xmm0");
        } else {
            self.sse_load_arg(&args[0], "xmm0");
            self.sse_load_arg(&args[1], "xmm1");
        }
        self.state
            .emit_fmt(format_args!("    {} %xmm1, %xmm0", sse_inst));
        self.sse_store_dest(dest_ptr, "xmm0");
    }

    /// Emit a commutative 128-bit op into an operand that is dying, instead
    /// of staging a copy of the live one.
    ///
    /// SSE is destructive: `op a, b` must destroy one operand.  When one of
    /// them dies at this instruction and lives in a register, destroy THAT
    /// one and read the other as the source: `op %live, %dying` — legal
    /// because `sse128_mnemonic_commutative` proved the swap is
    /// value-preserving.
    ///
    /// "Dies at this instruction" is `vector_dying_values`: read once, by an
    /// instruction of the block that defines it, so that every time the use
    /// is reached again the definition has run again first.  A use count of
    /// one is not that.  A broadcast hoisted in front of a loop is read at
    /// one place and by every iteration, and its register is its home for
    /// all of them: this form used to add the loaded bytes INTO such a home
    /// (`paddb %xmm4, %xmm8`, `%xmm8` the hoisted `c - 59` bias of a byte
    /// classifier) whenever the result had no register of its own, and
    /// every 16-byte step after the first classified against a bias that
    /// held the previous step's sum.  The FMA memory-fold emitters hold the
    /// same rule for the same reason (see `dying_home` there).
    ///
    /// SLP-vectorized FP loops are the payoff: in `c[j] += s * b[j]` the
    /// product is the operand that dies, and the add is computed into it
    /// instead of into a staged copy.
    ///
    /// Candidates are tried best-first: `args[1]` then `args[0]` (historical
    /// operand order when both are dying), and within that an operand whose
    /// register already IS the destination's home — nothing to destroy,
    /// nothing to move — before one that merely happens to be free.  When
    /// the destination has no home, any dying register serves: the result
    /// is claimed there and `finish_lane_dest` materialises the slot.
    ///
    /// Declines (returns false, letting the caller stage through %xmm0) on
    /// any missing premise: an operand that does not die here, no
    /// materialised register for the dying value, a deferred store still
    /// naming it, both operands resolving to one register, or a destination
    /// allocated to some third register.
    fn emit_sse_dying_operand_form(
        &mut self,
        dest_ptr: &Value,
        args: &[Operand],
        sse_inst: &str,
    ) -> bool {
        if !Self::sse128_mnemonic_commutative(sse_inst) {
            return false;
        }
        let (Operand::Value(v0), Operand::Value(v1)) = (&args[0], &args[1]) else {
            return false;
        };
        if v0.0 == v1.0 {
            return false;
        }
        let dest_home = self.dest_xmm_home_name(dest_ptr);
        for (live, dying) in [(v0, v1), (v1, v0)] {
            if !self.state.vector_dying_values.contains(&dying.0) {
                continue;
            }
            if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(dying.0) {
                continue;
            }
            let Some(dying_reg) = self.vec_operand_reg(dying) else {
                continue;
            };
            if dest_home.is_some_and(|home| home != dying_reg) {
                continue;
            }
            let Some(live_reg) = self.vec_operand_reg(live) else {
                continue;
            };
            if live_reg == dying_reg {
                continue;
            }
            self.state.emit_fmt(format_args!(
                "    {} %{}, %{}",
                sse_inst, live_reg, dying_reg
            ));
            self.finish_lane_dest(dest_ptr, dying_reg);
            return true;
        }
        false
    }

    /// Emit a 128-bit SSE binary op directly into the destination's home
    /// register, without the `%xmm0` staging the destructive form needs.
    ///
    /// Intel eliminates XMM register moves at rename, so staging
    /// (`movdqa` in, op, `movdqa` out to the home) is nearly free there and
    /// the pattern survived in this emitter.  AMD Zen does NOT eliminate
    /// vector register moves: each copy is a real uop with 1-cycle latency
    /// and, inside a loop-carried recurrence (an ARX cipher round, an
    /// accumulator chain), it lands on the critical path.  Measured: the
    /// 4-lane ChaCha20 core was 2.26x GCC's scalar loop on EPYC 9V45 while
    /// the same binary was at parity with GCC on Xeon.
    ///
    /// The fix is not to pick a different algorithm per vendor but to stop
    /// emitting the staging: load args[0] straight into the destination's
    /// home and destroy it there.  One instruction per lane op, no %xmm0
    /// round trip, and the result is born in the register the rest of the
    /// block already reads — the same shape the VEX.128 path produces, so
    /// both ISAs get one non-destructive op with no copies.  Nothing here
    /// branches on CPU vendor: the form is chosen on ISA feature, and it is
    /// never worse than the staging form on either vendor.
    ///
    /// Declines (returns false, letting the caller stage through %xmm0)
    /// when the destination has no XMM home (it lives in a slot); when
    /// either source already occupies the home register (the in-place and
    /// copy-coalesced paths own the `dest == src1` shape, and `dest ==
    /// src2` would clobber a live source); when a source is a pending
    /// memory fold (it has no materialised register contents); or when a
    /// source register was never claimed for a 128-bit width.
    fn emit_sse_legacy_home_form(
        &mut self,
        dest_ptr: &Value,
        arg0: &Operand,
        arg1: &Operand,
        sse_inst: &str,
    ) -> bool {
        if let (Operand::Value(a0), Operand::Value(a1)) = (arg0, arg1) {
            if a0.0 != a1.0 {
                let memfold_blocks = self
                    .state
                    .pending_vec_memfold
                    .as_ref()
                    .is_some_and(|pf| pf.val == a0.0 || pf.val == a1.0);
                if !memfold_blocks {
                    // The scratch is `%xmm0`, so a home there would be
                    // clobbered by the second load; the staging path below
                    // handles that shape correctly.
                    if let Some(home) = self.dest_xmm_home_name(dest_ptr).filter(|h| *h != "xmm0") {
                        let a0_home = self.vec_operand_reg(a0) == Some(home);
                        let a1_home = self.vec_operand_reg(a1) == Some(home);
                        if !a0_home && !a1_home {
                            // args[0] into the home, then args[1] into the
                            // scratch slot the destructive form consumes.
                            self.sse_load_arg(arg0, home);
                            self.sse_load_arg(arg1, "xmm0");
                            self.state
                                .emit_fmt(format_args!("    {} %xmm0, %{}", sse_inst, home));
                            if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(a1.0) {
                                self.state.pending_vec_store = None;
                            }
                            self.sse_commit_dest_direct(dest_ptr, home);
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    /// Emit SSE unary 128-bit op with immediate: load xmm0 from arg0 ptr,
    /// apply `inst $imm, %xmm0`, store result xmm0 to dest_ptr.
    fn emit_sse_unary_imm_128(&mut self, dest_ptr: &Value, args: &[Operand], sse_inst: &str) {
        let packed = crate::backend::x86_common::is_packed_element_shift(sse_inst);
        let constant = match args[1] {
            Operand::Const(value) => value.to_i64(),
            _ => None,
        };
        if packed && constant.is_none() {
            self.flush_pending_vec_store_impl();
            self.sse_load_arg(&args[0], "xmm0");
            self.operand_to_reg(&args[1], "rax");
            self.state.vec_evict_bank_except("xmm1", u32::MAX);
            self.state.emit("    movd %eax, %xmm1");
            self.state
                .emit_fmt(format_args!("    {} %xmm1, %xmm0", sse_inst));
        } else {
            self.sse_load_arg(&args[0], "xmm0");
            let mut imm = self.operand_to_imm_i64(&args[1]);
            if packed {
                imm = crate::backend::x86_common::packed_shift_immediate(imm);
            }
            self.state
                .emit_fmt(format_args!("    {} ${}, %xmm0", sse_inst, imm));
        }
        self.sse_store_dest(dest_ptr, "xmm0");
    }

    /// Assigned YMM register home for `value`, if `reg_assignments` holds an XMM/YMM reg.
    pub(super) fn ymm_assigned(&self, value: u32) -> Option<&'static str> {
        self.reg_assignments
            .get(&value)
            .copied()
            .filter(|&r| is_xmm_reg(r))
            .map(phys_reg_name_256)
    }

    /// Assigned XMM register home for `value`, if `reg_assignments` holds an XMM/YMM reg.
    pub(super) fn xmm_assigned(&self, value: u32) -> Option<&'static str> {
        self.reg_assignments
            .get(&value)
            .copied()
            .filter(|&r| is_xmm_reg(r))
            .map(phys_reg_name)
    }

    /// Resolve a 256-bit operand directly to its pending register or YMM home
    /// when available (and no pending memory fold); otherwise load into `scratch`.
    pub(super) fn ymm_source(&mut self, arg: &Operand, scratch: &'static str) -> &'static str {
        if let Operand::Value(v) = arg {
            let is_folded = self
                .state
                .pending_vec_memfold
                .as_ref()
                .is_some_and(|pf| pf.val == v.0);
            if !is_folded {
                if let Some((p, reg, wide)) = self.state.pending_vec_store
                    && p == v.0
                    && wide
                    && reg.starts_with("ymm")
                {
                    self.state.pending_vec_store = None;
                    return reg;
                }
                if let Some(home) = self.ymm_assigned(v.0) {
                    return home;
                }
            }
        }
        self.avx_load_arg_to(arg, scratch);
        scratch
    }

    /// Pick a YMM scratch register from `ymm0..=ymm2` disjoint from `used`.
    fn pick_free_ymm_scratch(used: &[&str]) -> &'static str {
        for &cand in &["ymm0", "ymm1", "ymm2"] {
            if !used.contains(&cand) {
                return cand;
            }
        }
        unreachable!("three YMM scratch registers cannot all match <= 2 operands")
    }

    /// Resolve two 256-bit operands into registers (`ymm0`/`ymm1` fallbacks)
    /// without clobbering a pending/last-store operand or colliding on scratch.
    pub(super) fn ymm_sources_2(
        &mut self,
        a0: &Operand,
        a1: &Operand,
    ) -> (&'static str, &'static str) {
        if a0 == a1 {
            let r = self.ymm_source(a0, "ymm0");
            return (r, r);
        }
        let a1_pending = matches!(a1, Operand::Value(v)
            if self.ymm_assigned(v.0).is_none()
                && (self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0)
                    || (self.state.vec_last_store_reg
                        && self.state.vec_last_store_val == Some(v.0))));
        if a1_pending {
            let r1 = self.ymm_source(a1, "ymm1");
            let r0 = self.ymm_source(a0, if r1 == "ymm0" { "ymm1" } else { "ymm0" });
            (r0, r1)
        } else {
            let r0 = self.ymm_source(a0, "ymm0");
            let r1 = self.ymm_source(a1, if r0 == "ymm1" { "ymm0" } else { "ymm1" });
            (r0, r1)
        }
    }

    /// Resolve three 256-bit source operands into registers without clobbering
    /// any pending/last-store operand or colliding on scratch registers.
    pub(super) fn ymm_sources_3(
        &mut self,
        a0: &Operand,
        a1: &Operand,
        a2: &Operand,
    ) -> (&'static str, &'static str, &'static str) {
        let ops = [a0, a1, a2];
        let mut regs: [Option<&'static str>; 3] = [None; 3];
        let pending_val = self.state.pending_vec_store.map(|(p, _, _)| p).or_else(|| {
            if self.state.vec_last_store_reg {
                self.state.vec_last_store_val
            } else {
                None
            }
        });
        if let Some(pv) = pending_val
            && let Some(i) = ops.iter().position(|op| {
                matches!(op, Operand::Value(v) if v.0 == pv && self.ymm_assigned(v.0).is_none())
            })
        {
            let r = self.ymm_source(ops[i], "ymm0");
            for (j, slot) in regs.iter_mut().enumerate() {
                if ops[j] == ops[i] {
                    *slot = Some(r);
                }
            }
        }
        for i in 0..3 {
            if regs[i].is_some() {
                continue;
            }
            let used: Vec<&str> = regs.iter().flatten().copied().collect();
            let scratch = Self::pick_free_ymm_scratch(&used);
            let r = self.ymm_source(ops[i], scratch);
            for j in i..3 {
                if ops[j] == ops[i] {
                    regs[j] = Some(r);
                }
            }
        }
        (regs[0].unwrap(), regs[1].unwrap(), regs[2].unwrap())
    }

    /// Select a destination YMM register for a 3-operand tied instruction
    /// (FMA3, VNNI) whose sources have already been resolved into `(rm, vvvv,
    /// tied)`. The returned register holds `tied`'s value and is strictly
    /// disjoint from both `rm` and `vvvv`.
    pub(super) fn ymm_tied_dest(
        &mut self,
        dest_ptr: &Value,
        rm: &'static str,
        vvvv: &'static str,
        tied: &'static str,
    ) -> &'static str {
        let dst = match self.ymm_assigned(dest_ptr.0) {
            Some(d) if d != rm && d != vvvv => d,
            _ if tied != rm && tied != vvvv && matches!(tied, "ymm0" | "ymm1" | "ymm2") => tied,
            _ => Self::pick_free_ymm_scratch(&[rm, vvvv]),
        };
        if self
            .state
            .pending_vec_store
            .is_some_and(|(_, r, _)| r == dst)
        {
            self.flush_pending_vec_store_impl();
        }
        if tied != dst {
            self.state
                .emit_fmt(format_args!("    vmovdqa %{}, %{}", tied, dst));
            self.state.vec_evict_bank(dst);
        }
        dst
    }

    /// Resolve a 128-bit operand directly to its pending register's XMM view
    /// or XMM home when available (and no pending memory fold); otherwise load
    /// into `scratch`.
    pub(super) fn xmm_source(&mut self, arg: &Operand, scratch: &'static str) -> &'static str {
        if let Operand::Value(v) = arg {
            let is_folded = self
                .state
                .pending_vec_memfold
                .as_ref()
                .is_some_and(|pf| pf.val == v.0);
            if !is_folded {
                if let Some((p, reg, _)) = self.state.pending_vec_store
                    && p == v.0
                {
                    let xmm = match reg {
                        "ymm0" | "xmm0" => Some("xmm0"),
                        "ymm1" | "xmm1" => Some("xmm1"),
                        r if r.starts_with("xmm") => Some(r),
                        _ => None,
                    };
                    if let Some(xmm) = xmm {
                        self.state.pending_vec_store = None;
                        return xmm;
                    }
                }
                if let Some(home) = self.xmm_assigned(v.0) {
                    return home;
                }
            }
        }
        self.sse_load_arg(arg, scratch);
        scratch
    }

    /// Whether `arg` is already held in an assigned XMM/YMM home or in a live
    /// scratch/deferred vector register, so memory folding must be bypassed.
    pub(super) fn operand_is_reg_or_pending(&self, arg: &Operand) -> bool {
        matches!(arg, Operand::Value(v)
            if self.ymm_assigned(v.0).is_some()
                || self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0)
                || (self.state.vec_last_store_reg && self.state.vec_last_store_val == Some(v.0)))
    }

    /// Target YMM register for `dest_ptr`: its assigned YMM home if any, else `scratch`.
    pub(super) fn ymm_target(&self, dest_ptr: &Value, scratch: &'static str) -> &'static str {
        self.ymm_assigned(dest_ptr.0).unwrap_or(scratch)
    }

    /// Target XMM register for `dest_ptr`: its assigned XMM home if any, else `scratch`.
    pub(super) fn xmm_target(&self, dest_ptr: &Value, scratch: &'static str) -> &'static str {
        self.xmm_assigned(dest_ptr.0).unwrap_or(scratch)
    }

    fn emit_avx_packed_shift(&mut self, dptr: &Value, args: &[Operand], inst: &str) {
        let constant = match args[1] {
            Operand::Const(value) => value.to_i64(),
            _ => None,
        };
        if constant.is_none() {
            self.flush_pending_vec_store_impl();
        }
        let src = self.ymm_source(&args[0], "ymm0");
        let dst = self.ymm_target(dptr, "ymm0");
        if let Some(count) = constant {
            let count = crate::backend::x86_common::packed_shift_immediate(count);
            self.state
                .emit_fmt(format_args!("    {} ${}, %{}, %{}", inst, count, src, dst));
        } else {
            self.operand_to_reg(&args[1], "rax");
            self.state.vec_evict_bank_except("ymm1", u32::MAX);
            self.state.emit("    vmovd %eax, %xmm1");
            self.state
                .emit_fmt(format_args!("    {} %xmm1, %{}, %{}", inst, src, dst));
        }
        self.avx_store_dest_from(dptr, dst);
    }

    /// Emit SSE shuffle with immediate: load xmm0, apply `inst $imm, %xmm0, %xmm0`,
    /// store result. Used for pshufd/pshuflw/pshufhw which read and write same register.

    pub(super) fn avx_load_arg_to(&mut self, arg: &Operand, ymm: &'static str) {
        // Every path below leaves 256 bits of `arg` in `ymm` (re-issued fold,
        // home or block-local copy, last-store rename, reload) except the
        // WIDTH-EXACT 16-byte fold, a VEX.128 load.
        if let Operand::Value(v) = arg {
            // VLFOLD: a consumer path that needs the elided load in a
            // register performs the load itself (from the recorded source
            // operand, never from the never-written home slot). WIDTH-EXACT:
            // a 128-bit fold re-issues a 16-byte load into the XMM view of
            // the requested register (a 32-byte read of a 16-byte object
            // could cross a page); the upper YMM half then holds nothing
            // this family reads, and nothing is written there, exactly as
            // by every other VEX.128 load.
            if let Some(pf) = self.state.pending_vec_memfold.clone() {
                if v.0 == pf.val {
                    self.state.pending_vec_memfold = None;
                    if self.state.pending_vec_store.map(|(_, r, _)| r) == Some(ymm) {
                        self.flush_pending_vec_store_impl();
                    }
                    // `ymm` is always "ymmN" (the reserved scratch pair);
                    // its 128-bit view is "xmmN".
                    let dst = if pf.width == 16 {
                        format!("x{}", &ymm[1..])
                    } else {
                        ymm.to_string()
                    };
                    self.state
                        .emit_fmt(format_args!("    {} {}, %{}", pf.mnemonic, pf.mem, dst));
                    // The re-issued load overwrites the register: every
                    // OTHER value's claim on that bank just died.
                    self.state.vec_evict_bank_except(ymm, v.0);
                    self.state.vec_last_store_reg = false;
                    return;
                }
            }
            // Width-aware register allocation: PhysReg 20..33 names the SIMD
            // register family; this AVX helper selects its YMM view. Consult
            // the assignment at every block boundary because vec_live_regs is
            // intentionally block-local.
            if let Some(&reg) = self.reg_assignments.get(&v.0) {
                if is_xmm_reg(reg) {
                    let name = phys_reg_name_256(reg);
                    if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                        self.state.pending_vec_store = None;
                    } else {
                        self.flush_pending_vec_store_impl();
                    }
                    if name != ymm {
                        self.state
                            .emit_fmt(format_args!("    vmovdqa %{}, %{}", name, ymm));
                        // The home->scratch copy overwrites `ymm`: every
                        // OTHER value's claim on that bank just died.
                        self.state.vec_evict_bank_except(ymm, v.0);
                    }
                    self.state.vec_last_store_reg = false;
                    return;
                }
            }
            // A claim at the WRONG width (an `%xmm` name feeding a 256-bit
            // operand) can only be malformed IR — every producer of a
            // 256-bit value claims the `%ymm` view. Falling through to the
            // slot load below is the only remaining home, so surface the
            // contradiction in assertion builds instead of silently reading
            // a slot the claim says may be stale.
            debug_assert!(
                !self.state.vec_live_regs.contains_key(&v.0)
                    || self.state.vec_live_ymm(v.0).is_some(),
                "256-bit operand %{} is claimed as {:?}, not a %%ymm register",
                v.0,
                self.state.vec_live_regs.get(&v.0)
            );
            // Value proven live in a YMM register within this block.
            if let Some(held) = self.state.vec_live_ymm(v.0) {
                if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                    self.state.pending_vec_store = None;
                }
                if held != ymm {
                    if self
                        .state
                        .pending_vec_store
                        .is_some_and(|(p, r, _)| p != v.0 && r == ymm)
                    {
                        self.flush_pending_vec_store_impl();
                    }
                    self.state
                        .emit_fmt(format_args!("    vmovdqa %{}, %{}", held, ymm));
                    // The move-aside overwrites `ymm`: every OTHER value's
                    // claim on that bank just died.
                    self.state.vec_evict_bank_except(ymm, v.0);
                    self.state.vec_last_store_val = Some(v.0);
                    self.state.vec_last_store_reg = true;
                    self.state.vec_last_store_reg_name = Some(ymm);
                }
                return;
            }
            // Vector-register peephole (value-based): if the very last emitted
            // vector store wrote THIS value into its register, that register
            // still holds it — skip the reload and rename into the target
            // register. Applies to ANY target register (not just ymm0): the
            // binary emitters' load-order swap loads a deferred args[1] FIRST
            // into %ymm1, and gating this on ymm0 made that path reload the
            // never-written slot (miscompile in 256-bit defer chains).
            if self.state.vec_last_store_reg && self.state.vec_last_store_val == Some(v.0) {
                let held = self.state.vec_last_store_reg_name.unwrap_or("ymm0");
                if held != ymm {
                    self.state
                        .emit_fmt(format_args!("    vmovdqa %{}, %{}", held, ymm));
                    self.state.vec_evict_bank_except(ymm, v.0);
                    self.state.vec_last_store_reg_name = Some(ymm);
                } else {
                    self.state.vec_last_store_reg = false;
                }
                // The deferred value really flowed through the register: the
                // pending store is never needed (the v5 win).
                if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                    self.state.pending_vec_store = None;
                }
                return;
            }
            // Real memory load: flush any pending deferred store first
            // (lazy-flush soundness rule).
            self.flush_pending_vec_store_impl();
            // GPR-base / direct-slot addressing (v5 compare-chain win).
            if let Some(mem) = self.value_ptr_mem_operand(v.0) {
                self.state
                    .emit_fmt(format_args!("    vmovdqu {}, %{}", mem, ymm));
                // The load overwrites `ymm` with `v`'s data: every OTHER
                // value's claim on that bank is now stale.
                self.state.vec_evict_bank_except(ymm, v.0);
                self.state.vec_last_store_reg = false;
                return;
            }
        }
        self.flush_pending_vec_store_impl();
        self.operand_to_reg(arg, "rax");
        self.state
            .emit_fmt(format_args!("    vmovdqu (%rax), %{}", ymm));
        if let Operand::Value(v) = arg {
            self.state.vec_evict_bank_except(ymm, v.0);
        } else {
            self.state.vec_evict_bank(ymm);
        }
        self.state.vec_last_store_reg = false;
    }
    pub(super) fn avx_load_arg(&mut self, arg: &Operand) {
        self.avx_load_arg_to(arg, "ymm0");
    }

    /// Materialize a constant's raw object bits into `%rax`.
    ///
    /// Integer constants go through the generic [`Self::operand_to_reg`]
    /// (immediates, `xorl` zero idiom). FP constants must move through
    /// their BIT PATTERN: `operand_to_reg`'s catch-all zeroes the
    /// register (its contract is integer immediates), which silently
    /// turned an FP constant gather lane into +0.0 (BB-SLP VecPackF64x2
    /// with a `Const` lane). F64 bits always go `movabsq` (64-bit
    /// patterns); F32 bits fit `movl`, which zero-extends into `%rax`.
    /// The decimal/half/long-double consts are not lane types any vector
    /// family gathers and keep the previous (zeroing) behavior.
    fn stage_const_bits_to_rax(&mut self, c: &crate::ir::constants::IrConst) {
        use crate::ir::constants::IrConst;
        match c {
            IrConst::F64(v) => {
                let bits = v.to_bits() as i64;
                self.state
                    .emit_fmt(format_args!("    movabsq ${}, %rax", bits));
            }
            IrConst::F32(v) => {
                let bits = v.to_bits() as i32;
                self.state
                    .emit_fmt(format_args!("    movl ${}, %eax", bits));
            }
            other => {
                self.operand_to_reg(&Operand::Const(other.clone()), "rax");
            }
        }
    }

    /// Zero-splat fast path for the integer broadcast families that have no
    /// dedicated `VecZero*` intrinsic (the byte/halfword families).
    ///
    /// `Splat(Const(0))` through the generic broadcast staging costs 3
    /// instructions (`xorl`+`movd`+`vpbroadcastw`); a self-xor builds the
    /// all-zero vector in ONE — the exact lowering the `VecZero*` families
    /// use. The predicate is `is_all_zero_bits` (bit-exact, so an FP +0.0
    /// can never route here — these are integer-only call sites anyway).
    ///
    /// The 256-bit form is written as the 256-bit clear it is; the
    /// `vzeroupper` placement narrows every such clear to the 128-bit one
    /// that zeroes the same register and writes no upper half
    /// (`x86_vzeroupper::narrowed_clear`).
    fn try_zero_splat(&mut self, args: &[Operand], dest: &Option<Value>, avx: bool) -> bool {
        match &args.first() {
            Some(Operand::Const(c)) if c.is_all_zero_bits() => {}
            _ => return false,
        }
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        if avx && self.avx2_enabled {
            self.state.emit("    vpxor %ymm0, %ymm0, %ymm0");
        } else if avx {
            // AVX1: `vxorps %xmm` is legal and VEX.128 zeroes bits 255:128.
            self.state.emit("    vxorps %xmm0, %xmm0, %xmm0");
        } else {
            self.state.emit("    pxor %xmm0, %xmm0");
        }
        if let Some(d) = dest {
            self.state.vector_values.insert(d.0);
            if avx {
                self.avx_store_dest(d);
            } else {
                self.sse_store_dest(d, "xmm0");
            }
        }
        true
    }

    /// AVX1 256-bit splat of the GPR value in `%rax` (`lane_bytes` 1, 2, 4 or
    /// 8). AVX1 has no `vpbroadcast{b,w,d,q}` ymm form, so each step is AVX1
    /// legal: `vmovd`/`vmovq` stage the scalar in the XMM half, the VEX
    /// unpack/shuffle replicates it across that half, and `vinsertf128` copies
    /// the low half into the high half. A VEX.128 write zeroes bits 255:128,
    /// so the staging YMM's low half is exactly the replicated XMM value.
    ///
    /// `pair` must name one register twice, `(xmmN, ymmN)`, which is what
    /// `broadcast_scratch_pair` returns.
    pub(super) fn emit_avx1_splat_from_gpr(
        &mut self,
        lane: crate::backend::x86_common::SplatLane,
        pair: (&'static str, &'static str),
    ) {
        let (x, y) = pair;
        debug_assert_eq!(&x[3..], &y[3..], "splat pair must name one register");
        match lane {
            crate::backend::x86_common::SplatLane::B8 => {
                self.state.emit_fmt(format_args!("    vmovq %rax, %{x}"))
            }
            _ => self.state.emit_fmt(format_args!("    vmovd %eax, %{x}")),
        }
        for line in crate::backend::x86_common::avx1_splat_xmm_lines(lane, x, y) {
            self.state.emit(&line);
        }
    }

    /// All-ones splat fast path for the integer broadcast families.
    ///
    /// `Splat(Const(-1))` — BB-SLP seeds, the loop vectorizer's clamp
    /// masks, hand-written constants — materialized through the generic
    /// broadcast staging costs 3-4 instructions (movabs/mov + movd +
    /// punpck*/pshufd). A self-compare computes it in ONE: `pcmpeqd
    /// %xmm0, %xmm0` compares every dword of the register with itself,
    /// so all 32 dwords go ones — the all-ones pattern for EVERY
    /// sub-dword lane width, and both qwords of the 64-bit families.
    /// The 256-bit form (`vpcmpeqd %ymm0, %ymm0, %ymm0`) writes the
    /// full register, so it needs no dirty-upper discipline (exactly
    /// like the `vpxor` in `VecZeroI32x8`).
    ///
    /// FP broadcasts never route here: an FP `cmpeq` compares lane
    /// VALUES, not bits, and the all-ones bit pattern is a NaN pair —
    /// the callers only pass the integer families.
    fn try_all_ones_splat(&mut self, args: &[Operand], dest: &Option<Value>, avx: bool) -> bool {
        match &args.first() {
            Some(Operand::Const(c)) if c.to_i64() == Some(-1) => {}
            _ => return false,
        }
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        // Homed destination: build the ones directly IN the home register —
        // the self-compare's operands are the destination itself, so the
        // legacy two-operand form writes it in place and the VEX form names
        // it three times. This removes the xmm0 staging copy entirely (the
        // `pcmpeqd %xmm0, %xmm0; movdqa %xmm0, %xmmN` pair the showdown
        // shapes paid on every all-ones splat).
        if let Some(d) = dest {
            if let Some(&reg) = self.reg_assignments.get(&d.0) {
                if is_xmm_reg(reg) {
                    if avx {
                        let name = phys_reg_name_256(reg);
                        if self.avx2_enabled {
                            self.state.emit_fmt(format_args!(
                                "    vpcmpeqd %{}, %{}, %{}",
                                name, name, name
                            ));
                        } else {
                            // AVX1 has no 256-bit integer compare. VCMPPS
                            // predicate 0x1F (TRUE_US) is all-ones for every
                            // input and does not signal on NaN operands.
                            self.state.emit_fmt(format_args!(
                                "    vcmpps $0x1f, %{}, %{}, %{}",
                                name, name, name
                            ));
                        }
                        self.note_vec_dest_in_home(d, &format!("%{}", name));
                    } else {
                        let name: &'static str = phys_reg_name(reg);
                        if self.avx2_enabled {
                            self.state.emit_fmt(format_args!(
                                "    vpcmpeqd %{}, %{}, %{}",
                                name, name, name
                            ));
                        } else {
                            self.state
                                .emit_fmt(format_args!("    pcmpeqd %{}, %{}", name, name));
                        }
                        self.sse_commit_dest_direct(d, name);
                    }
                    self.state.vector_values.insert(d.0);
                    return true;
                }
            }
        }
        if avx {
            if self.avx2_enabled {
                self.state.emit("    vpcmpeqd %ymm0, %ymm0, %ymm0");
            } else {
                self.state.emit("    vcmpps $0x1f, %ymm0, %ymm0, %ymm0");
            }
        } else if self.vex128() {
            self.state.emit("    vpcmpeqd %xmm0, %xmm0, %xmm0");
        } else {
            self.state.emit("    pcmpeqd %xmm0, %xmm0");
        }
        if let Some(d) = dest {
            self.state.vector_values.insert(d.0);
            if avx {
                self.avx_store_dest(d);
            } else {
                self.sse_store_dest(d, "xmm0");
            }
        }
        true
    }

    /// Splat of any other integer constant: one aligned load of the
    /// tiled `.rodata` vector (`vmovdqa .LCVEC_n(%rip), %ymmN`) instead
    /// of the `mov`/`vmovd`/`vpbroadcast` staging chain -- GCC's and
    /// Clang's spelling.  Width from `lane_bytes`; `wide` selects the
    /// 32-byte family.  Zero and all-ones are the callers' cheaper
    /// register-only idioms and are declined here.
    fn try_const_splat_load(
        &mut self,
        args: &[Operand],
        dest: &Option<Value>,
        lane_bytes: usize,
        wide: bool,
    ) -> bool {
        // Match the generic movd/movq path: wider integer constants are
        // truncated to the consuming lane, not tiled at their source width.
        // Narrower constants still need the generic sign-extension policy.
        if ![1, 2, 4, 8].contains(&lane_bytes) {
            return false;
        }
        let (bits, natural_width) = match args.first() {
            Some(Operand::Const(IrConst::I8(v))) => (*v as u8 as u64, 1),
            Some(Operand::Const(IrConst::I16(v))) => (*v as u16 as u64, 2),
            Some(Operand::Const(IrConst::I32(v))) => (*v as u32 as u64, 4),
            Some(Operand::Const(IrConst::I64(v))) => (*v as u64, 8),
            _ => return false,
        };
        if natural_width < lane_bytes {
            return false;
        }
        let mask = u64::MAX >> (64 - 8 * lane_bytes);
        let lane = bits & mask;
        // Test the TRUNCATED lane. Passing the original wider constant to
        // these helpers would miss zeros/ones present only in its low bits.
        if lane == 0 {
            return self.try_zero_splat(&[Operand::Const(IrConst::Zero)], dest, wide);
        }
        if lane == mask {
            return self.try_all_ones_splat(&[Operand::Const(IrConst::I64(-1))], dest, wide);
        }
        let total = if wide { 32 } else { 16 };
        let mut bytes = vec![0u8; total];
        for l in 0..total / lane_bytes {
            bytes[l * lane_bytes..(l + 1) * lane_bytes]
                .copy_from_slice(&lane.to_le_bytes()[..lane_bytes]);
        }
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        let label = self.state.get_vec_const_label(&bytes);
        // A 256-bit load is VEX-only: legacy `movdqa` cannot name a ymm
        // register, so the wide form is `vmovdqa` even under AVX1 alone.
        let mnemonic = if wide || self.vex128() {
            "vmovdqa"
        } else {
            "movdqa"
        };
        if let Some(d) = dest {
            if let Some(&reg) = self.reg_assignments.get(&d.0) {
                if is_xmm_reg(reg) {
                    if wide {
                        let name = phys_reg_name_256(reg);
                        self.state
                            .emit_fmt(format_args!("    {} {}(%rip), %{}", mnemonic, label, name));
                        self.note_vec_dest_in_home(d, &format!("%{}", name));
                    } else {
                        let name: &'static str = phys_reg_name(reg);
                        self.state
                            .emit_fmt(format_args!("    {} {}(%rip), %{}", mnemonic, label, name));
                        self.sse_commit_dest_direct(d, name);
                    }
                    self.state.vector_values.insert(d.0);
                    return true;
                }
            }
        }
        let stage = if wide { "ymm0" } else { "xmm0" };
        self.state
            .emit_fmt(format_args!("    {} {}(%rip), %{}", mnemonic, label, stage));
        if let Some(d) = dest {
            self.state.vector_values.insert(d.0);
            if wide {
                self.avx_store_dest(d);
            } else {
                self.sse_store_dest(d, "xmm0");
            }
        }
        true
    }

    /// Store an extracted F64 lane (sitting in %xmm1) to its scalar
    /// dest. The dest is an ordinary F64: an 8-BYTE slot or XMM home.
    /// `sse_store_dest` is WRONG here — its `movdqu` writes 16 bytes
    /// and overflows the F64 slot into its neighbour (observed: the
    /// neighbour was the seed vector's own spill slot, and the vector
    /// store then re-read the clobbered lane — dq[0] got lane 3's
    /// value). `store_xmm0_fp_dest` has the right 8-byte `movsd`
    /// discipline; the XMM-home path goes direct from %xmm1.
    fn store_f64_lane_dest(&mut self, d: &Value) {
        if let Some(&reg) = self.reg_assignments.get(&d.0) {
            if is_xmm_reg(reg) {
                let name = phys_reg_name(reg);
                if name != "xmm1" {
                    self.state
                        .emit_fmt(format_args!("    movapd %xmm1, %{}", name));
                }
                self.state.reg_cache.invalidate_acc();
                self.note_inplace_compute(reg, d.0);
                return;
            }
        }
        self.state.emit("    movapd %xmm1, %xmm0");
        self.store_xmm0_fp_dest(d, IrType::F64);
    }

    /// XMM alias of a 256-bit register name ("ymm7" -> "xmm7"): the
    /// low 128 bits of a YMM register are directly readable as the
    /// same-numbered XMM register. Unknown names conservatively map to
    /// xmm0 (never constructed for live registers in practice).
    fn ymm_name_to_xmm(name: &str) -> &'static str {
        match name {
            "ymm1" => "xmm1",
            "ymm2" => "xmm2",
            "ymm3" => "xmm3",
            "ymm4" => "xmm4",
            "ymm5" => "xmm5",
            "ymm6" => "xmm6",
            "ymm7" => "xmm7",
            "ymm8" => "xmm8",
            "ymm9" => "xmm9",
            "ymm10" => "xmm10",
            "ymm11" => "xmm11",
            "ymm12" => "xmm12",
            "ymm13" => "xmm13",
            "ymm14" => "xmm14",
            "ymm15" => "xmm15",
            _ => "xmm0",
        }
    }

    /// Resolve the 128-bit half of a 256-bit vector operand into `%xmm1`.
    /// `half` selects which half (0 = low, 1 = high — the caller derives it
    /// from the lane index and the family's lanes-per-half; dword families
    /// have 4 lanes per half, qword families 2). Home register: the XMM alias
    /// (low half) or `vextracti128 $1` (high half). Slot-homed source: the
    /// relevant half loads DIRECTLY from the slot (`vmovdqu +0/+16`), never
    /// staging the full YMM. Returns false when nothing held the value
    /// (caller falls back to the pending-memfold materialization, which is
    /// the only legal producer of an unheld value).
    fn stage_256_half_to_xmm1(&mut self, arg: &Operand, half: usize) -> bool {
        let Operand::Value(v) = arg else {
            return false;
        };
        // A pending deferred store keeps the value in a register with a
        // stale slot — flush FIRST so the slot read below sees it.
        self.flush_pending_vec_store_impl();
        if let Some(&reg) = self.reg_assignments.get(&v.0) {
            if is_xmm_reg(reg) {
                let ymm = phys_reg_name_256(reg);
                let xmm = phys_reg_name(reg);
                if half == 1 {
                    self.state.emit_fmt(format_args!(
                        "    {} $1, %{}, %xmm1",
                        crate::backend::x86_common::vextract128_name(self.avx2_enabled),
                        ymm
                    ));
                } else if xmm != "xmm1" {
                    self.state
                        .emit_fmt(format_args!("    movdqa %{}, %xmm1", xmm));
                }
                return true;
            }
        }
        if let Some(held) = self.state.vec_live_ymm(v.0) {
            if half == 1 {
                self.state.emit_fmt(format_args!(
                    "    {} $1, %{}, %xmm1",
                    crate::backend::x86_common::vextract128_name(self.avx2_enabled),
                    held
                ));
            } else {
                let xmm = Self::ymm_name_to_xmm(held);
                if xmm != "xmm1" {
                    self.state
                        .emit_fmt(format_args!("    movdqa %{}, %xmm1", xmm));
                }
            }
            return true;
        }
        if let Some(addr) = self.state.resolve_slot_addr(v.0) {
            if let crate::backend::state::SlotAddr::Direct(slot) = addr {
                let disp = if half == 1 { 16 } else { 0 };
                let mem = self.slot_ref(slot.0 + disp);
                self.state
                    .emit_fmt(format_args!("    vmovdqu {}, %xmm1", mem));
                return true;
            }
        }
        false
    }

    /// Store an extracted F32 lane (sitting in %xmm1) to its scalar dest.
    /// The dest is an ordinary F32: a 4-BYTE slot or XMM home. The same
    /// 16-byte-overflow discipline as `store_f64_lane_dest` (a `movdqu`
    /// store would clobber the 4-byte slot's neighbours); the XMM-home
    /// path goes direct from %xmm1 with `movaps`.
    fn store_f32_lane_dest(&mut self, d: &Value) {
        if let Some(&reg) = self.reg_assignments.get(&d.0) {
            if is_xmm_reg(reg) {
                let name = phys_reg_name(reg);
                if name != "xmm1" {
                    self.state
                        .emit_fmt(format_args!("    movaps %xmm1, %{}", name));
                }
                self.state.reg_cache.invalidate_acc();
                self.note_inplace_compute(reg, d.0);
                return;
            }
        }
        self.state.emit("    movaps %xmm1, %xmm0");
        self.store_xmm0_fp_dest(d, IrType::F32);
    }

    pub(super) fn avx_store_dest(&mut self, dest_ptr: &Value) {
        self.avx_store_dest_from(dest_ptr, "ymm0");
    }

    /// `avx_store_dest` with an explicit source register: the 256-bit
    /// result-homing discipline (RA home copy / slot store / deferred
    /// pending store) applied to a value that lives in `src` rather than
    /// `%ymm0` — e.g. the madd VLFOLD arm's 2XX form, which computes the
    /// result into the streamed operand's own (dying) register. Every
    /// downstream consumer of the pending/last-store machinery is
    /// register-name-generic, so the deferral and register-cache
    /// behaviour is identical to the %ymm0 spelling.
    pub(super) fn avx_store_dest_from(&mut self, dest_ptr: &Value, src: &'static str) {
        // A result nothing reads (see `unused_protected_values`) has no slot
        // and no consumer: homing it would be a store to nowhere. The
        // producing op still overwrote scratch `src`, so evict stale claims.
        if self.state.unused_protected_values.contains(&dest_ptr.0) {
            if vector_reg_bank(src) < 3 {
                self.state.vec_evict_bank(src);
            }
            return;
        }
        if let Some(&reg) = self.reg_assignments.get(&dest_ptr.0) {
            if is_xmm_reg(reg) {
                let name = phys_reg_name_256(reg);
                if name != src {
                    // The producing op overwrote scratch `src` before copying
                    // to `name`: evict any prior value's claim on `src` so a
                    // later read does not alias `dest_ptr`'s result.
                    if vector_reg_bank(src) < 3 {
                        self.state.vec_evict_bank(src);
                    }
                    self.state
                        .emit_fmt(format_args!("    vmovdqa %{}, %{}", src, name));
                }
                self.state.vec_claim_live_reg(dest_ptr.0, name);
                self.state.vec_last_store_val = Some(dest_ptr.0);
                self.state.vec_last_store_reg = true;
                self.state.vec_last_store_reg_name = Some(name);
                return;
            }
        }
        // A deferral keeps the only copy of the value in `src` until a flush.
        // Only the reserved scratch banks are safe for that: an allocator-owned
        // bank can be re-claimed by another value, which would destroy the
        // deferred result before the flush. Such a result takes the slot store.
        let deferred =
            self.state.vector_defer_values.contains(&dest_ptr.0) && vector_reg_bank(src) < 2;
        if deferred && std::env::var("CCC_DEBUG_VDEFER").is_ok() {
            lccc::cli::stderr_line(format_args!(
                "[VDEFER-EMIT] deferring result store for dest_ptr={}",
                dest_ptr.0
            ));
        }
        use crate::backend::state::SlotAddr;
        if let Some(addr) = self.state.resolve_slot_addr(dest_ptr.0) {
            if let SlotAddr::Direct(slot) = addr {
                if !deferred {
                    // VEC-KEEP-SLOT: home the result in its own stack slot AND
                    // record the register claim, so the two records can never
                    // disagree about the same value. The slot is then valid for
                    // every consumer this emitter cannot see (block copy, copy
                    // coalescing, scalar and narrow reads) while vector operands
                    // still read the register; the alternative — claim without
                    // the store — is exactly the stale-slot miscompile class
                    // this path used to have.
                    //
                    // The mnemonic stays `vmovdqu`: it imposes no alignment
                    // requirement, so it is legal for an unaligned frame slot
                    // exactly as `vmovups` would be, and the register-resident
                    // reduction contract pins this spelling (`vmovdqu %ymm0,
                    // disp(%rsp/%rbp)` in `CCC_NO_REDUCTION_VECREG`'s
                    // spill-backed control). `slot_ref` is the same resolver
                    // every sibling slot store in this file uses and it goes
                    // through `slot_operand_parts`, so a frame too large for an
                    // imm32 `%rbp` displacement is still addressed correctly.
                    let slot_ref = self.slot_ref(slot.0);
                    self.state
                        .emit_fmt(format_args!("    vmovdqu %{}, {}", src, slot_ref));
                    self.state.vec_claim_live_reg(dest_ptr.0, src);
                } else {
                    // Deferred: the register holds the value and the SLOT IS
                    // NOT written. Claiming here would let a fold read it, but
                    // any previous value's claim on `src` is now stale.
                    self.state.vec_evict_bank(src);
                    self.state.pending_vec_store = Some((dest_ptr.0, src, true));
                }
                self.state.vec_last_store_slot = Some(slot.0);
                self.state.vec_last_store_val = Some(dest_ptr.0);
                self.state.vec_last_store_reg = true;
                self.state.vec_last_store_reg_name = Some(src);
                return;
            }
        }
        if !deferred {
            self.value_to_reg(dest_ptr, "rax");
            self.state
                .emit_fmt(format_args!("    vmovdqu %{}, (%rax)", src));
            self.state.vec_evict_bank(src);
        } else {
            self.state.vec_evict_bank(src);
            self.state.pending_vec_store = Some((dest_ptr.0, src, true));
        }
        self.state.vec_last_store_val = Some(dest_ptr.0);
        self.state.vec_last_store_reg = true;
        self.state.vec_last_store_reg_name = Some(src);
    }

    /// Memory operand for a vector arg, or `None` when the value is provably
    /// still in a register so the caller must route through the register
    /// cache instead of reading a slot that the deferred-store optimization
    /// may have left stale.
    ///
    /// THREE independent records say "in a register", and this helper must
    /// consult all of them: a `vec_live_regs` claim (block-local), and the
    /// `vec_last_store_*` / `sse_last_store_*` peepholes. A `SlotAddr::Direct`
    /// home is NOT proof of the opposite: a value homed in a register has its
    /// slot written at most once — the 256-bit homing path is entitled to
    /// defer that store or skip it entirely (VLFOLD, `vector_defer_values`),
    /// and a block-local claim means no reload happened since. Folding such a
    /// value reads bytes the compiler never wrote, so the register records
    /// gate the fold FIRST and the slot validity only orders the answer.
    ///
    /// A still-pending deferred store (`pending_vec_store`) is NOT in that
    /// set: it is committed here and the fold still happens, because the slot
    /// is then valid and the memory operand remains the cheaper form.
    fn vec_arg_mem(&mut self, arg: &Operand) -> Option<String> {
        // A VLFOLD-elided value's SOURCE operand is its only materialisation;
        // its home slot was never written, so hand back the recorded source
        // rather than the slot.  (The caller that consumes it is responsible
        // for clearing `pending_vec_memfold`; every such path either does so
        // or routes through `avx_load_arg_to`.)
        if let Some(mem) = self.memfold_operand(arg) {
            return Some(mem);
        }
        match arg {
            Operand::Value(v) => {
                if self.vec_arg_register_held(v.0) {
                    return None;
                }
                // LAZY-FLUSH SOUNDNESS, the `evex_arg_mem` discipline applied
                // here. A deferred store is a further way for the slot to be
                // stale; it is tracked in a field the register records above
                // never consult. `vec_last_store_reg` can be cleared
                // afterwards by an unrelated load (`avx_load_arg_to` does
                // exactly that on paths whose flush is register-keyed and so
                // may not name this value), which would leave the pending
                // store as the only record that the slot is unwritten. Commit
                // first rather than refusing the fold: the slot is then valid
                // and the memory operand is still the cheaper form, exactly
                // the trade `evex_arg_mem` measured.
                if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                    self.flush_pending_vec_store_impl();
                }
                self.operand_ptr_mem_operand(arg)
            }
            _ => None,
        }
    }

    /// Is `v` provably in a vector register right now, so that no consumer may
    /// read its home slot?  The single predicate behind every fold decision at
    /// the vector operand boundary.
    ///
    /// WIDTH-AGNOSTIC on purpose: ANY claim means the value's home slot may be
    /// unwritten (`sse_store_dest` and the 256-bit register-home path both skip
    /// the slot store entirely when the value has a register home), so a fold
    /// must be refused no matter which width the claim spells. The width
    /// filters live in [`CodegenState::vec_live_ymm`] / `vec_live_xmm`, which
    /// only ever decide how to SPELL an operand — never whether the slot holds
    /// the value.
    fn vec_arg_register_held(&self, v: u32) -> bool {
        self.state.vec_live_regs.contains_key(&v)
            || self.ymm_assigned(v).is_some()
            || (self.state.vec_last_store_reg && self.state.vec_last_store_val == Some(v))
            || (self.state.sse_last_store_reg && self.state.sse_last_store_val == Some(v))
    }

    /// Extract the 16 payload bytes from any _Float128 constant form
    /// (LongDouble carries them explicitly; I128 carries them as bits).
    fn f128_const_bytes(op: &Operand) -> Option<[u8; 16]> {
        match op {
            Operand::Const(IrConst::LongDouble(_, bytes)) => Some(*bytes),
            Operand::Const(IrConst::I128(v)) => Some((*v as u128).to_le_bytes()),
            _ => None,
        }
    }

    /// Load a 16-byte _Float128 operand into an XMM register. Deterministic
    /// slot addressing; falls back to a pointer load only for register-held
    /// values (avoids sse_load_arg's assumptions for F128 slots).
    fn emit_f128_operand_to_xmm(&mut self, arg: &Operand, xmm: &str) {
        if let Operand::Value(v) = arg {
            if let Some(slot) = self.state.get_slot(v.0) {
                self.state
                    .with_out_checked(|o| o.emit_instr_rbp_reg("    movdqu", slot.0, xmm));
                return;
            }
            if let Some(held) = self.state.vec_live_xmm(v.0) {
                if held != xmm {
                    self.state
                        .emit_fmt(format_args!("    movdqa %{}, %{}", held, xmm));
                }
                return;
            }
        }
        self.operand_to_reg(arg, "rax");
        self.state
            .emit_fmt(format_args!("    movdqu (%rax), %{}", xmm));
    }

    /// Materialize a 16-byte _Float128 constant into an XMM register via a
    /// 16-byte stack scratch (constant propagation inlines literals into
    /// F128Fabs/F128Copysign intrinsics).
    fn emit_f128_const_to_xmm(&mut self, bytes: [u8; 16], xmm: &str) {
        let low = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
        let high = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        self.state.emit("    subq $16, %rsp");
        self.state
            .emit_fmt(format_args!("    movabsq ${}, %rax", low as i64));
        self.state.emit("    movq %rax, (%rsp)");
        self.state
            .emit_fmt(format_args!("    movabsq ${}, %rax", high as i64));
        self.state.emit("    movq %rax, 8(%rsp)");
        self.state
            .emit_fmt(format_args!("    movdqu (%rsp), %{}", xmm));
        self.state.emit("    addq $16, %rsp");
    }

    /// Store a long-double (10-byte) operand into (%rsp)+off. Handles stack
    /// slots and _Float128/long-double constants; values without a slot are
    /// copied via %xmm0 (16 bytes, pad bytes harmless).
    fn emit_ld10_to_rsp(&mut self, op: &Operand, off: i64) {
        match op {
            Operand::Value(v) => {
                if let Some(slot) = self.state.get_slot(v.0) {
                    self.state
                        .with_out_checked(|o| o.emit_instr_rbp_reg("    movq", slot.0, "rax"));
                    self.state
                        .emit_fmt(format_args!("    movq %rax, {}(%rsp)", off));
                    self.state
                        .out
                        .emit_instr_rbp_reg("    movzbl", slot.0 + 8, "ecx");
                    self.state
                        .emit_fmt(format_args!("    movb %cl, {}(%rsp)", off + 8));
                    self.state
                        .out
                        .emit_instr_rbp_reg("    movzbl", slot.0 + 9, "ecx");
                    self.state
                        .emit_fmt(format_args!("    movb %cl, {}(%rsp)", off + 9));
                } else {
                    // Register-held value: 16-byte copy through %xmm0.
                    self.emit_store_f128_xmm0_dest_to_rsp(v, off);
                }
            }
            Operand::Const(IrConst::LongDouble(_, bytes)) => {
                let low = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
                let high = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
                self.state
                    .emit_fmt(format_args!("    movabsq ${}, %rax", low as i64));
                self.state
                    .emit_fmt(format_args!("    movq %rax, {}(%rsp)", off));
                self.state
                    .emit_fmt(format_args!("    movabsq ${}, %rax", high as i64));
                self.state
                    .emit_fmt(format_args!("    movq %rax, {}(%rsp)", off + 8));
            }
            _ => {
                // Should not happen (frontend only produces these two shapes).
                self.state.emit("    ud2");
            }
        }
    }

    /// Copy a register-held 16-byte value to (%rsp)+off via %xmm0.
    fn emit_store_f128_xmm0_dest_to_rsp(&mut self, v: &Value, off: i64) {
        if let Some(held) = self.state.vec_live_xmm(v.0) {
            self.state
                .emit_fmt(format_args!("    movdqa %{}, %xmm0", held));
        } else if let Some(&reg) = self.reg_assignments.get(&v.0) {
            if is_xmm_reg(reg) {
                self.state
                    .emit_fmt(format_args!("    movdqa %{}, %xmm0", phys_reg_name(reg)));
            } else {
                self.state
                    .emit_fmt(format_args!("    movq %{}, %xmm0", phys_reg_name(reg)));
            }
        } else {
            self.operand_to_reg(&Operand::Value(*v), "rax");
            self.state.emit("    movdqu (%rax), %xmm0");
        }
        self.state
            .emit_fmt(format_args!("    movdqu %xmm0, {}(%rsp)", off));
    }

    /// AVX2 256-bit unary op with immediate, 3-operand form: `inst $imm, %ymm1, %ymm0`.
    fn emit_avx_unary_imm_256(&mut self, dest_ptr: &Value, args: &[Operand], inst: &str) {
        self.avx_load_arg(&args[0]);
        // The assembler's vpsll*/vpsrl* encoders use the VEX 3-operand form
        // ($imm, src, dst); the 2-operand legacy form is not accepted.
        self.state
            .emit_fmt(format_args!("    {} %ymm0, %ymm0", inst));
        self.avx_store_dest(dest_ptr);
    }
    fn emit_sse_shuffle_imm_128(&mut self, dest_ptr: &Value, args: &[Operand], sse_inst: &str) {
        self.sse_load_arg(&args[0], "xmm0");
        let imm = self.operand_to_imm_i64(&args[1]);
        self.state
            .emit_fmt(format_args!("    {} ${}, %xmm0, %xmm0", sse_inst, imm));
        self.sse_store_dest(dest_ptr, "xmm0");
    }

    /// Resolve the (base, index) GPR pair for a VecLoad memory operand, reusing
    /// register-allocated GPRs when the values already live in them (the
    /// vectorizer's loop-carried base pointers and byte-offset IV are
    /// register-allocated), instead of copying them into rax/rcx first — a
    /// 2–3 instruction-per-load win in reduction hot loops. Returns
    /// (base_reg, index_reg_or_none); index is None when the offset is the
    /// constant zero. Both returned names are valid x86 SIB components.
    fn vec_load_addr_regs(
        &mut self,
        base_arg: &Operand,
        off_arg: &Operand,
    ) -> (String, Option<String>) {
        // The allocator only hands out rbx/r12-r15/r11/r10/r8/r9 (never
        // rsp/rbp/rdi/rsi/rdx), all of which are legal base AND index regs.
        let is_gpr = |r: PhysReg| (1..=16).contains(&r.0);
        let base = if let Some(r) = self.operand_reg(base_arg) {
            if is_gpr(r) {
                phys_reg_name(r).to_string()
            } else {
                self.operand_to_reg(base_arg, "rax");
                "rax".to_string()
            }
        } else {
            self.operand_to_reg(base_arg, "rax");
            "rax".to_string()
        };
        let index = if let Operand::Const(c) = off_arg {
            if c.to_i64() == Some(0) {
                None
            } else {
                self.operand_to_reg(off_arg, "rcx");
                Some("rcx".to_string())
            }
        } else if let Some(r) = self.operand_reg(off_arg) {
            if is_gpr(r) {
                Some(phys_reg_name(r).to_string())
            } else {
                self.operand_to_reg(off_arg, "rcx");
                Some("rcx".to_string())
            }
        } else {
            self.operand_to_reg(off_arg, "rcx");
            Some("rcx".to_string())
        };
        (base, index)
    }

    /// Constant displacement argument of a vector memory intrinsic, if the
    /// caller appended one (stencil taps: `VecLoad(base, byte_iv, disp)`).
    /// `idx` is the argument position that carries it (2 for loads, 3 for
    /// stores).
    pub(super) fn vec_disp_arg(args: &[Operand], idx: usize) -> i64 {
        args.get(idx)
            .and_then(|o| match o {
                Operand::Const(c) => c.to_i64(),
                _ => None,
            })
            .unwrap_or(0)
    }

    /// Checked constant-index composition: both inputs fitting individually
    /// does not imply that their sum is an encodable signed disp32.
    fn vec_constant_displacement(offset: &Operand, disp: i64) -> Option<i64> {
        let Operand::Const(c) = offset else {
            return None;
        };
        let index = i64::try_from(c.to_i128()?).ok()?;
        let sum = disp.checked_add(index)?;
        i32::try_from(sum).ok().map(i64::from)
    }

    /// A normal alloca's slot IS the object, unlike a spilled pointer or a
    /// vector payload slot. Runtime-overaligned allocas must keep their
    /// computed address. Respect the active RBP/RSP frame addressing policy.
    fn vec_direct_stack_operand(&self, base: &Operand, displacement: i64) -> Option<String> {
        let Operand::Value(v) = base else { return None };
        if !self.state.is_alloca(v.0) {
            return None;
        }
        let crate::backend::state::SlotAddr::Direct(slot) = self.state.resolve_slot_addr(v.0)?
        else {
            return None;
        };
        let offset = slot.0.checked_add(displacement)?;
        let encoded = if self.state.out.use_rsp_addressing {
            self.state.out.rsp_frame_size.checked_add(offset)?
        } else {
            offset
        };
        i32::try_from(encoded).ok()?;
        Some(self.slot_ref(offset))
    }

    /// Full x86 memory operand for a vector access: `disp(%base,%index)`.
    /// A zero displacement omits the field, keeping the encoding
    /// byte-identical to the two-argument (map) form.
    pub(super) fn vec_mem_operand(
        &mut self,
        base_arg: &Operand,
        off_arg: &Operand,
        disp: i64,
    ) -> String {
        // A CONSTANT byte offset folds into the displacement: one SIB
        // operand, no %rcx staging. The ARX entry/exit state accesses and
        // every map load with a literal offset used to pay
        // `movl $16, %ecx; op (%rax,%rcx)` per access — the SIB disp form
        // (`vmovdqu 16(%rax)`) is one instruction. Only offsets that fit
        // the i32 disp field take this path; a huge constant still stages
        // through a register.
        if let Some(d) = Self::vec_constant_displacement(off_arg, disp) {
            if let Some(mem) = self.vec_direct_stack_operand(base_arg, d) {
                return mem;
            }
            let (base, _) = self.vec_load_addr_regs(base_arg, &Operand::Const(IrConst::I64(0)));
            let disp_str = if d == 0 {
                String::new()
            } else {
                format!("{}", d)
            };
            return format!("{}(%{})", disp_str, base);
        }
        let (base, index) = self.vec_load_addr_regs(base_arg, off_arg);
        if i32::try_from(disp).is_err() {
            // A SIB displacement is signed disp32, not an arbitrary i64.
            // Collapse base+index BEFORE reusing reserved scratch RCX, which
            // may currently hold the index. LEA/MOV preserve flags and the
            // allocated input homes; the address sum wraps at pointer width.
            // Normal disp32 accesses keep the existing zero-instruction path.
            let address = match index {
                Some(ix) => format!("(%{},%{})", base, ix),
                None => format!("(%{})", base),
            };
            self.state
                .emit_fmt(format_args!("    leaq {}, %rax", address));
            self.state
                .emit_fmt(format_args!("    movabsq ${}, %rcx", disp));
            return "(%rax,%rcx)".into();
        }
        let disp_str = if disp == 0 {
            String::new()
        } else {
            format!("{}", disp)
        };
        match index {
            Some(ix) => format!("{}(%{},%{})", disp_str, base, ix),
            None => format!("{}(%{})", disp_str, base),
        }
    }

    /// Store a packed map result either through its legacy materialized GEP or
    /// directly through `(base, byte_offset)` operands.  The latter lets the
    /// x86 SIB form replace two LEAs and a pointer shuttle in every iteration.
    /// A trailing constant argument (args[3]) is a displacement, folding the
    /// stencil tap offset into the same memory operand.
    /// Register currently holding a 256-bit vector value for a VecStore:
    /// the value's allocated XMM home (YMM view) when register-assigned,
    /// then the block-local `vec_live_regs` entry, else `%ymm0` (the caller
    /// performs the canonical slot/peephole load into it).
    fn vec_store_source_256(&mut self, arg: &Operand) -> &'static str {
        if let Operand::Value(v) = arg {
            if let Some(&reg) = self.reg_assignments.get(&v.0) {
                if is_xmm_reg(reg) {
                    return phys_reg_name_256(reg);
                }
            }
            if let Some(held) = self.state.vec_live_ymm(v.0) {
                return held;
            }
        }
        // WHICH register? `%ymm0` only when a record proves this value is
        // there. A scratch-only claim is unrepresentable (banks 0/1 are
        // unclaimable), so two exact records remain:
        //
        // * `pending_vec_store` names the register a DEFERRED value actually
        //   sits in (`ymm0` or `ymm1`) and is the only record that survives an
        //   intervening load — the `*_last_store_*` peephole is cleared by
        //   those. A `wide` entry is a full 256-bit value; a narrow one cannot
        //   feed a 256-bit store at all, so it declines to the canonical path
        //   (which flushes the deferral before reloading the slot).
        // * `vec_last_store_*` names the register the last store moved FROM.
        //   Only a reserved-scratch name is trusted directly; for an
        //   allocator-owned bank the store must go straight from that bank
        //   (see `VecStoreF32x8`), which the claim check in
        //   [`CodegenState::vec_holds_staging_reg`] is what licenses.
        if let Operand::Value(v) = arg {
            if let Some((p, reg, wide)) = self.state.pending_vec_store {
                if p == v.0 {
                    return if wide { reg } else { "ymm0" };
                }
            }
            if self.state.vec_last_store_reg
                && self.state.vec_last_store_val == Some(v.0)
                && let Some(name @ ("ymm0" | "ymm1")) = self.state.vec_last_store_reg_name
            {
                return name;
            }
        }
        "ymm0"
    }

    /// XMM-view twin for the 128-bit store paths.
    fn vec_store_source_128(&mut self, arg: &Operand) -> &'static str {
        if let Operand::Value(v) = arg {
            if let Some(&reg) = self.reg_assignments.get(&v.0) {
                if is_xmm_reg(reg) {
                    return phys_reg_name(reg);
                }
            }
            if let Some(held) = self.state.vec_live_xmm(v.0) {
                return held;
            }
            // Same scratch-identity rule as the 256-bit twin: only a reserved
            // scratch name is exact on its own; an allocator-owned bank is
            // only reachable as `src` through the store's Direct-slot arm.
            if let Some((p, reg, wide)) = self.state.pending_vec_store {
                if p == v.0 {
                    return if wide { "xmm0" } else { reg };
                }
            }
            if self.state.sse_last_store_reg
                && self.state.sse_last_store_val == Some(v.0)
                && let Some(name @ ("xmm0" | "xmm1")) = self.state.sse_last_store_reg_name
            {
                return name;
            }
        }
        "xmm0"
    }

    fn vec128_mov_mnemonic(&self, aligned16: bool, kind: u8) -> &'static str {
        match (self.vex128(), aligned16, kind) {
            (true, true, 0) => "vmovdqa",
            (true, false, 0) => "vmovdqu",
            (false, true, 0) => {
                if self.isa.simd {
                    "movdqa"
                } else {
                    "movaps"
                }
            }
            (false, false, 0) => {
                if self.isa.simd {
                    "movdqu"
                } else {
                    "movups"
                }
            }
            (true, true, 1) => "vmovaps",
            (true, false, 1) => "vmovups",
            (false, true, 1) => "movaps",
            (false, false, 1) => "movups",
            (true, true, _) => "vmovapd",
            (true, false, _) => "vmovupd",
            (false, true, _) => {
                if self.isa.simd {
                    "movapd"
                } else {
                    "movaps"
                }
            }
            (false, false, _) => {
                if self.isa.simd {
                    "movupd"
                } else {
                    "movups"
                }
            }
        }
    }

    fn vec128_store_dst_aligned16(&self, args: &[Operand], dest_ptr: &Option<Value>) -> bool {
        if args.len() >= 3 {
            self.vec_access_is_aligned16(&args[1], &args[2], Self::vec_disp_arg(args, 3))
        } else if let Some(ptr) = dest_ptr {
            self.ptr_is_aligned16(&Operand::Value(*ptr), 0)
        } else {
            false
        }
    }

    fn emit_vec_store_addr(
        &mut self,
        args: &[Operand],
        dest_ptr: &Option<Value>,
        mnemonic: &str,
        source_reg: &'static str,
    ) {
        let home = if args.len() >= 3 {
            match &args[1] {
                Operand::Value(v) => Some(v.0),
                _ => None,
            }
        } else {
            dest_ptr.map(|p| p.0)
        };
        if args.len() >= 3 {
            let disp = Self::vec_disp_arg(args, 3);
            let mem = self.vec_mem_operand(&args[1], &args[2], disp);
            self.state
                .emit_fmt(format_args!("    {} %{}, {}", mnemonic, source_reg, mem));
        } else if let Some(ptr) = dest_ptr {
            self.operand_to_reg(&Operand::Value(*ptr), "rax");
            self.state
                .emit_fmt(format_args!("    {} %{}, (%rax)", mnemonic, source_reg));
        }
        // HOME-CONTENT CLAIM. A whole-register store leaves the home's slot AND
        // `source_reg` both holding the value, so a later read of the home may
        // take the register instead of reloading. This is what lets a
        // loop-invariant vector constant (a clamp's `lo`/`hi`) stay in its YMM
        // register across every iteration instead of being spilled once and
        // re-read as a memory operand on each use.
        //
        // Gated on a DIRECT STACK SLOT -- the home must be a private frame
        // object, so no caller or aliasing store can observe or replace its
        // contents behind the backend's back. A computed or parameter pointer
        // (`*out = v`) is deliberately not tracked.
        //
        // Soundness rests on bank eviction, which the shared helpers now apply
        // to this map: any write to `source_reg`'s bank drops the entry, so the
        // register provably still holds the stored value whenever the entry is
        // present. Scratch banks are refused outright by `set_vec_home_reg`.
        if let Some(home) = home {
            let private_slot = matches!(
                self.state.resolve_slot_addr(home),
                Some(crate::backend::state::SlotAddr::Direct(_))
            );
            if private_slot {
                self.state.set_vec_home_reg(home, Some(source_reg));
            }
        }
    }

    /// `%rax = pdep/pext(%rax, mask = %rcx)`. A function that may use BMI2
    /// gets the instruction. One that may not (a `target("arch=x86-64")`
    /// caller of the inlined `bmi2intrin.h` under `-mbmi2`) gets an exact
    /// loop over the mask's set bits, with no data-dependent branch:
    ///
    /// * PDEP, lowest bit first: `low = m & -m`, merged into the result
    ///   (`%rdx`) by CMOV when the source's next bit is set.
    /// * PEXT, highest bit first: BSR finds the bit, BT copies the source
    ///   bit to CF, ADC shifts it into the result, BTR clears the mask bit.
    ///
    /// `%rdx`/`%rdi` are declared scratch in `x86_inst_fixed_scratch`.
    fn emit_pdep_pext(&mut self, op: &IntrinsicOp) {
        let wide = matches!(op, IntrinsicOp::Pdep64 | IntrinsicOp::Pext64);
        let deposit = matches!(op, IntrinsicOp::Pdep32 | IntrinsicOp::Pdep64);
        let (sfx, src, mask, acc, bit) = if wide {
            ('q', "rax", "rcx", "rdx", "rdi")
        } else {
            ('l', "eax", "ecx", "edx", "edi")
        };
        if self.bmi2_enabled {
            let mnemonic = if deposit { "pdep" } else { "pext" };
            self.state
                .emit_fmt(format_args!("    {mnemonic}{sfx} %{mask}, %{src}, %{src}"));
            return;
        }
        let head = self
            .state
            .fresh_label(if deposit { "pdep_loop" } else { "pext_loop" });
        let done = self
            .state
            .fresh_label(if deposit { "pdep_done" } else { "pext_done" });
        self.state.emit("    xorl %edx, %edx");
        self.state
            .emit_fmt(format_args!("    test{sfx} %{mask}, %{mask}"));
        self.state.out.emit_jcc_label("    je", &done);
        self.state.out.emit_named_label(&head);
        if deposit {
            self.state
                .emit_fmt(format_args!("    mov{sfx} %{mask}, %{bit}"));
            self.state.emit_fmt(format_args!("    neg{sfx} %{bit}"));
            self.state
                .emit_fmt(format_args!("    and{sfx} %{mask}, %{bit}"));
            self.state
                .emit_fmt(format_args!("    xor{sfx} %{bit}, %{mask}"));
            self.state
                .emit_fmt(format_args!("    or{sfx} %{acc}, %{bit}"));
            self.state.emit("    testb $1, %al");
            self.state
                .emit_fmt(format_args!("    cmovne{sfx} %{bit}, %{acc}"));
            self.state.emit_fmt(format_args!("    shr{sfx} $1, %{src}"));
        } else {
            self.state
                .emit_fmt(format_args!("    bsr{sfx} %{mask}, %{bit}"));
            self.state
                .emit_fmt(format_args!("    bt{sfx} %{bit}, %{src}"));
            self.state
                .emit_fmt(format_args!("    adc{sfx} %{acc}, %{acc}"));
            self.state
                .emit_fmt(format_args!("    btr{sfx} %{bit}, %{mask}"));
        }
        self.state
            .emit_fmt(format_args!("    test{sfx} %{mask}, %{mask}"));
        self.state.out.emit_jcc_label("    jne", &head);
        self.state.out.emit_named_label(&done);
        self.state
            .emit_fmt(format_args!("    mov{sfx} %{acc}, %{src}"));
        self.state.reg_cache.invalidate_all();
    }

    pub(super) fn emit_intrinsic_impl(
        &mut self,
        dest: &Option<Value>,
        op: &IntrinsicOp,
        dest_ptr: &Option<Value>,
        args: &[Operand],
    ) {
        // A vector parameter the prologue already moved into this load's
        // register home (`vec_param_preloaded`): nothing to emit. Checked
        // before VLFOLD so no consumer is ever told to fold the never
        // written parameter slot.
        if let Some(d) = dest {
            if self.state.vec_param_preloaded.contains(&d.0) {
                if let Some(&reg) = self.reg_assignments.get(&d.0) {
                    let wide = op.vector_home_width() == Some(32);
                    let name = if wide {
                        phys_reg_name_256(reg)
                    } else {
                        phys_reg_name(reg)
                    };
                    self.state.vector_values.insert(d.0);
                    self.state.vec_claim_live_reg(d.0, name);
                }
                return;
            }
            // A vector parameter that lives in memory, in the one slot that
            // is both its parameter object and its home
            // (`vec_param_slot_shared`): the prologue stored the incoming
            // argument there, which is this load's source and its
            // destination.
            if self.state.vec_param_slot_shared.contains(&d.0) {
                self.state.vector_values.insert(d.0);
                return;
            }
        }
        // VLFOLD: an eligible single-use 256-bit or 128-bit load emits
        // nothing; its adjacent consumer folds the source memory operand.
        if self.try_elide_vec_load(dest, op, args) {
            return;
        }
        // VLFOLD safety net: only the registered consumer or an intervening
        // pure vector load may follow an elided load; anything else
        // materialises it first.
        if let Some(pf) = self.state.pending_vec_memfold.clone() {
            // "Consumes" must mean the op can actually FOLD the elided
            // load's memory operand — an args match alone is not enough.
            // A lane extract (or any future non-folding consumer) naming
            // the value would otherwise read the register the allocator
            // reserved but the elided load never wrote. The consumer set
            // must ALSO match the fold's width: a 128-bit consumer cannot
            // fold a 256-bit memory operand (wrong family) and vice versa.
            use crate::backend::stack_layout::copy_coalescing as cc;
            // Immediate-shift consumers are width-irrelevant here: they can
            // never fold (VEX forms are register-only; see the ISA NOTE on
            // memfold_consumer_128), so a pending fold before one is always
            // materialised.
            let width_matches = if pf.width == 16 {
                cc::memfold_consumer_128(op).is_some()
                    || cc::memfold_consumer_fma_128(op)
                    || cc::memfold_cmp_consumer_128(op)
            } else {
                cc::memfold_consumer_256(op).is_some()
                    || cc::memfold_consumer_madd_256(op)
                    || cc::memfold_cmp_consumer_256(op)
                    || matches!(op, IntrinsicOp::Cast256to128)
            };
            let consumes = args
                .iter()
                .any(|a| matches!(a, Operand::Value(v) if v.0 == pf.val))
                && width_matches;
            if !consumes && !cc::is_vlfold_pure_load(op) {
                self.materialize_pending_memfold();
            }
        }
        // Lazy flush: a deferred vector result may be pending in a register.
        // Flush it before any intrinsic that is not its cache-aware consumer
        // (fences/pause/rdtsc neither clobber XMM regs nor read vector slots,
        // so they let the pending value pass untouched).
        match op {
            IntrinsicOp::Lfence
            | IntrinsicOp::Mfence
            | IntrinsicOp::Sfence
            | IntrinsicOp::Pause
            | IntrinsicOp::Rdtsc
            | IntrinsicOp::Vzeroupper => {}
            _ => self.service_pending_vec_store(op, args),
        }
        match op {
            IntrinsicOp::AvxWiden(op) => {
                if let Some(ptr) = dest_ptr {
                    self.sse_load_arg(&args[0], "xmm0");
                    self.state
                        .emit_fmt(format_args!("    {} %xmm0, %ymm0", op.mnemonic()));
                    self.avx_store_dest(ptr);
                }
            }
            IntrinsicOp::AvxTest(test) => {
                let (lhs, rhs) = if test.wide {
                    ("ymm0", "ymm1")
                } else {
                    ("xmm0", "xmm1")
                };
                self.simd_load_arg_to(&args[0], lhs);
                self.simd_load_arg_to(&args[1], rhs);
                self.state
                    .emit_fmt(format_args!("    {} %{}, %{}", test.mnemonic(), rhs, lhs));
                self.state
                    .emit_fmt(format_args!("    {} %al", test.setcc()));
                self.state.emit("    movzbl %al, %eax");
                self.state.reg_cache.invalidate_acc();
                if let Some(dest) = dest {
                    self.store_rax_to(dest);
                }
            }
            IntrinsicOp::Lfence => {
                self.state.emit("    lfence");
            }
            IntrinsicOp::Mfence => {
                self.state.emit("    mfence");
            }
            IntrinsicOp::Sfence => {
                self.state.emit("    sfence");
            }
            IntrinsicOp::Pause => {
                self.state.emit("    pause");
            }
            IntrinsicOp::Vzeroupper => {
                self.state.emit("    vzeroupper");
            }
            IntrinsicOp::Rdtsc => {
                // rdtsc: EDX:EAX -> RAX (matches GCC __builtin_ia32_rdtsc)
                self.state.emit("    rdtsc");
                self.state.emit("    shlq $32, %rdx");
                self.state.emit("    orq %rdx, %rax");
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::Rdtscp => {
                // rdtscp: EDX:EAX -> RAX, IA32_TSC_AUX (ecx) -> *args[0]
                self.state.emit("    rdtscp");
                self.operand_to_reg(&args[0], "rdi");
                self.state.emit("    movl %ecx, (%rdi)");
                self.state.emit("    shlq $32, %rdx");
                self.state.emit("    orq %rdx, %rax");
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::Clflush => {
                // args[0] = pointer to flush
                self.operand_to_reg(&args[0], "rax");
                self.state.emit("    clflush (%rax)");
            }
            IntrinsicOp::Prefetch(payload) => {
                // args[0] = address to prefetch. The mnemonic (GCC 16 parity,
                // including `prefetchw` under PRFCHW) comes from the shared
                // x86/i686 table; every form is a hint that cannot fault, so
                // no address-form guard is needed — including the constant-0
                // fallback for an argument that materialises as an
                // immediate. `prefetch_isa` is `None` under CCC_NO_PREFETCH.
                let mnemonic = self
                    .prefetch_isa
                    .and_then(|isa| crate::backend::x86_common::prefetch_mnemonic(*payload, isa));
                if let Some(mnemonic) = mnemonic {
                    self.operand_to_reg(&args[0], "rax");
                    self.state.emit_fmt(format_args!("    {} (%rax)", mnemonic));
                }
            }
            IntrinsicOp::Movnti
            | IntrinsicOp::Movnti64
            | IntrinsicOp::Movntdq
            | IntrinsicOp::Movntpd
            | IntrinsicOp::Movntps => {
                self.emit_nontemporal_store(op, dest_ptr, args);
            }
            IntrinsicOp::Movntdq256 | IntrinsicOp::Movntpd256 | IntrinsicOp::Movntps256 => {
                self.emit_avx_movnt_256(op, dest_ptr, args);
            }
            IntrinsicOp::Movntdqa128 | IntrinsicOp::Movntdqa256 => {
                self.emit_movntdqa(op, dest, dest_ptr, args);
            }
            IntrinsicOp::SelMaskLoadPs256
            | IntrinsicOp::SelMaskLoadPd256
            | IntrinsicOp::SelMaskLoadD256
            | IntrinsicOp::SelMaskLoadQ256 => {
                // Fused select-of-masked-loads: delegated to the maskmov
                // module (the maskmov emitter census rule — new emit arms
                // delegate rather than growing this match's body).
                self.emit_avx_sel_maskload(op, dest, args);
            }
            IntrinsicOp::SelMaskLoad3Ps256
            | IntrinsicOp::SelMaskLoad3Pd256
            | IntrinsicOp::SelMaskLoad3D256
            | IntrinsicOp::SelMaskLoad3Q256 => {
                self.emit_avx_sel_maskload3(op, dest, args);
            }
            IntrinsicOp::SelMaskStorePs256
            | IntrinsicOp::SelMaskStorePd256
            | IntrinsicOp::SelMaskStoreD256
            | IntrinsicOp::SelMaskStoreQ256 => {
                // Fused guarded stream store (the load+store twin above).
                self.emit_avx_sel_maskstore(op, dest_ptr, args);
            }
            _ if op.vmaskmov_form().is_some() => {
                self.emit_avx_maskmov(op, dest, dest_ptr, args);
            }
            IntrinsicOp::Loaddqu => {
                if let Some(dptr) = dest_ptr {
                    self.sse_load_arg(&args[0], "xmm0");
                    self.sse_store_dest(dptr, "xmm0");
                }
            }
            IntrinsicOp::Storedqu => {
                if let Some(ptr) = dest_ptr {
                    self.sse_load_arg(&args[0], "xmm0");
                    self.sse_store_dest(ptr, "xmm0");
                }
            }
            IntrinsicOp::Pcmpeqb128
            | IntrinsicOp::Pcmpeqd128
            | IntrinsicOp::Psubusb128
            | IntrinsicOp::Psubsb128
            | IntrinsicOp::Por128
            | IntrinsicOp::Pand128
            | IntrinsicOp::Pxor128
            | IntrinsicOp::AddPs128
            | IntrinsicOp::SubPs128
            | IntrinsicOp::MulPs128
            | IntrinsicOp::AddPd128
            | IntrinsicOp::SubPd128
            | IntrinsicOp::MulPd128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let inst = match op {
                        IntrinsicOp::Pcmpeqb128 => "pcmpeqb",
                        IntrinsicOp::Pcmpeqd128 => "pcmpeqd",
                        IntrinsicOp::Psubusb128 => "psubusb",
                        IntrinsicOp::Psubsb128 => "psubsb",
                        IntrinsicOp::Por128 => "por",
                        IntrinsicOp::Pand128 => "pand",
                        IntrinsicOp::Pxor128 => "pxor",
                        IntrinsicOp::AddPs128 => "addps",
                        IntrinsicOp::SubPs128 => "subps",
                        IntrinsicOp::MulPs128 => "mulps",
                        IntrinsicOp::AddPd128 => "addpd",
                        IntrinsicOp::SubPd128 => "subpd",
                        IntrinsicOp::MulPd128 => "mulpd",
                        _ => unreachable!("unexpected SSE binary op: {:?}", op),
                    };
                    self.emit_sse_binary_128(dptr, args, inst);
                }
            }
            IntrinsicOp::Pmovmskb128 => {
                self.sse_load_arg(&args[0], "xmm0");
                self.state.emit("    pmovmskb %xmm0, %eax");
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::SetEpi8 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.operand_to_reg(&args[0], "rax");
                    self.state.emit("    movd %eax, %xmm0");
                    self.state.emit("    punpcklbw %xmm0, %xmm0");
                    self.state.emit("    punpcklwd %xmm0, %xmm0");
                    self.state.emit("    pshufd $0, %xmm0, %xmm0");
                    self.sse_store_dest(dptr, "xmm0");
                }
            }
            IntrinsicOp::SetEpi32 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.operand_to_reg(&args[0], "rax");
                    self.state.emit("    movd %eax, %xmm0");
                    self.state.emit("    pshufd $0, %xmm0, %xmm0");
                    self.sse_store_dest(dptr, "xmm0");
                }
            }
            IntrinsicOp::UsubSat32 => {
                // SUB leaves the exact difference and sets CF precisely for
                // unsigned lhs < rhs.  A zero materialization preserves those
                // flags; CMOVC then replaces only a borrowing difference by
                // zero.  x86-64 guarantees CMOV, and this avoids the longer
                // SBB/NOT/AND dependency chain required by baseline i686.
                self.operand_to_rax_i32(&args[0]);
                self.operand_to_reg(&args[1], "rcx");
                self.state.emit("    subl %ecx, %eax");
                self.state.emit("    movl $0, %ecx");
                self.state.emit("    cmovcl %ecx, %eax");
                self.state.reg_cache.invalidate_sec();
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            // One half of a full adder whose partner is not directly
            // behind it (dead, or parted from it): the pair is emitted by
            // the driver (`emit_carry_pair`).
            IntrinsicOp::Carry(carry) => {
                let (word, out) = if carry.out {
                    (None, dest.as_ref())
                } else {
                    (dest.as_ref(), None)
                };
                self.emit_carry_impl(word, out, *carry, args);
            }
            IntrinsicOp::Pdep32
            | IntrinsicOp::Pdep64
            | IntrinsicOp::Pext32
            | IntrinsicOp::Pext64 => {
                self.operand_to_reg(&args[0], "rax");
                self.operand_to_reg(&args[1], "rcx");
                self.emit_pdep_pext(op);
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::Crc32_8
            | IntrinsicOp::Crc32_16
            | IntrinsicOp::Crc32_32
            | IntrinsicOp::Crc32_64 => {
                self.operand_to_reg(&args[0], "rax");
                self.operand_to_reg(&args[1], "rcx");
                let inst = match op {
                    IntrinsicOp::Crc32_8 => "crc32b %cl, %eax",
                    IntrinsicOp::Crc32_16 => "crc32w %cx, %eax",
                    IntrinsicOp::Crc32_32 => "crc32l %ecx, %eax",
                    IntrinsicOp::Crc32_64 => "crc32q %rcx, %rax",
                    _ => unreachable!("CRC32 dispatch matched non-CRC32 op: {:?}", op),
                };
                self.state.emit_fmt(format_args!("    {}", inst));
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::BuiltinSetjmp => {
                let buffer = args.first().expect("BuiltinSetjmp requires a buffer");
                self.operand_to_reg(buffer, "r11");
                let resume = self.state.fresh_label("builtin_setjmp_resume");
                let done = self.state.fresh_label("builtin_setjmp_done");
                self.state.emit("    movq %rbp, 0(%r11)");
                self.state
                    .emit_fmt(format_args!("    leaq {}(%rip), %rax", resume));
                self.state.emit("    movq %rax, 8(%r11)");
                self.state.emit("    movq %rsp, 16(%r11)");
                self.state.emit("    xorl %eax, %eax");
                self.state.out.emit_jmp_label(&done);
                self.state.out.emit_named_label(&resume);
                self.state.emit("    movl $1, %eax");
                self.state.out.emit_named_label(&done);
                if let Some(dest) = dest {
                    self.store_rax_to(dest);
                }
            }
            IntrinsicOp::BuiltinLongjmp => {
                let buffer = args.first().expect("BuiltinLongjmp requires a buffer");
                self.operand_to_reg(buffer, "rax");
                self.state.emit("    movq 8(%rax), %rdx");
                self.state.emit("    movq 0(%rax), %rcx");
                self.state.emit("    movq 16(%rax), %rsp");
                self.state.emit("    movq %rcx, %rbp");
                self.state.emit("    jmp *%rdx");
                self.state.reg_cache.invalidate_all();
            }

            // --- GCC __builtin_apply family ---
            //
            // The block layout is `APPLY_ARGS_*` at the top of this file.  Its size does not
            // depend on -mno-sse, so a block can cross translation units.
            IntrinsicOp::ApplyArgsAreaSize => {
                if let Some(d) = dest {
                    self.state.emit_fmt(format_args!(
                        "    movl ${}, %eax",
                        apply_args_block_bytes(false)
                    ));
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::SaveApplyArgs => {
                let area: Operand = dest_ptr
                    .as_ref()
                    .map(|v| Operand::Value(*v))
                    .or_else(|| args.first().cloned())
                    .expect("SaveApplyArgs requires an area pointer");
                // Copy the block the prologue captured at entry
                // (`emit_apply_args_capture`).  %rax and %rcx are never
                // homes, so nothing the allocator placed is disturbed.
                let capture = self
                    .apply_args_capture_offset
                    .expect("the frame reserves a capture block for SaveApplyArgs");
                self.operand_to_reg(&area, "rcx");
                for offset in (0..apply_args_block_bytes(self.no_sse)).step_by(8) {
                    self.state
                        .out
                        .emit_instr_rbp_reg("    movq", capture + offset, "rax");
                    self.state
                        .emit_fmt(format_args!("    movq %rax, {offset}(%rcx)"));
                }
                self.state.reg_cache.invalidate_all();
            }
            IntrinsicOp::DoBuiltinApply => {
                // args: [func, save_area, result_area, size (unused: the
                // SysV protocol is entirely register-passed; `size` is only
                // meaningful for i686 stack arguments)]
                let func = args.first().expect("DoBuiltinApply requires func");
                let area = args.get(1).expect("DoBuiltinApply requires save area");
                let result = args.get(2).expect("DoBuiltinApply requires result area");
                self.operand_to_reg(area, "r10");
                self.operand_to_reg(func, "r11");
                self.state.emit("    movq 0(%r10), %rdi");
                self.state.emit("    movq 8(%r10), %rsi");
                self.state.emit("    movq 16(%r10), %rdx");
                self.state.emit("    movq 24(%r10), %rcx");
                self.state.emit("    movq 32(%r10), %r8");
                self.state.emit("    movq 40(%r10), %r9");
                // Every vector argument register, whatever the saved %al
                // says: the block was captured unconditionally, and only a
                // variadic caller gives %al a meaning.
                if !self.no_sse {
                    for i in 0..APPLY_ARGS_XMMS {
                        self.state.emit_fmt(format_args!(
                            "    movups {}(%r10), %xmm{}",
                            APPLY_ARGS_XMM_OFFSET + 16 * i,
                            i
                        ));
                    }
                }
                // al must hold the SSE argument count for the callee's
                // varargs register-save prologue, whether or not it uses it.
                self.state.emit_fmt(format_args!(
                    "    movzbl {APPLY_ARGS_AL_OFFSET}(%r10), %eax"
                ));
                self.state.emit("    call *%r11");
                // Capture the return value: result[0]=rax, result[8]=rdx,
                // result[16]=xmm0 (movups: alignment-agnostic).
                self.operand_to_reg(result, "r10");
                self.state.emit("    movq %rax, 0(%r10)");
                self.state.emit("    movq %rdx, 8(%r10)");
                if !self.no_sse {
                    self.state.emit("    movups %xmm0, 16(%r10)");
                }
                self.state.reg_cache.invalidate_all();
            }
            IntrinsicOp::RestoreApplyResult => {
                let block = args.first().expect("RestoreApplyResult requires a block");
                self.operand_to_reg(block, "r10");
                self.state.emit("    movq 0(%r10), %rax");
                self.state.emit("    movq 8(%r10), %rdx");
                if !self.no_sse {
                    self.state.emit("    movups 16(%r10), %xmm0");
                }
                self.state.reg_cache.invalidate_acc();
            }
            IntrinsicOp::FrameAddress => {
                // __builtin_frame_address(0): return current frame pointer (rbp)
                self.state.emit("    movq %rbp, %rax");
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::ReturnAddress => {
                // __builtin_return_address(0): return address is above the frame
                if self.state.out.use_rsp_addressing {
                    let off = self.state.out.rsp_frame_size;
                    self.state
                        .emit_fmt(format_args!("    movq {}(%rsp), %rax", off));
                } else {
                    self.state.emit("    movq 8(%rbp), %rax");
                }
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::ThreadPointer => {
                // __builtin_thread_pointer(): read the TLS base from %fs:0
                self.state.emit("    movq %fs:0, %rax");
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::LoadStackGuard => emit_load_stack_guard_x86(self, dest),
            IntrinsicOp::FmaScalarF64 => {
                // dest = args[0]*args[1] + args[2], single rounding.
                // vfmadd231 form: dest_reg preloaded with the addend, then
                // dest = src2*src1 + dest — exactly emit_scalar_fma231's
                // contract (shared with the mul+add fusion pass).
                // Hardened: dest may be None only when DCE proves the
                // result dead; silently skipping is correct, but we verify
                // in debug that no live use was dropped.
                let Some(d) = dest else {
                    debug_assert!(
                        false,
                        "FmaScalarF64 with None dest: DCE should have removed the producer if dead"
                    );
                    return;
                };
                self.emit_scalar_fma231(&args[0], &args[1], &args[2], d, IrType::F64);
            }
            IntrinsicOp::FmaScalarF32 => {
                let Some(d) = dest else {
                    debug_assert!(
                        false,
                        "FmaScalarF32 with None dest: DCE should have removed the producer if dead"
                    );
                    return;
                };
                self.emit_scalar_fma231(&args[0], &args[1], &args[2], d, IrType::F32);
            }
            IntrinsicOp::FmaScalarF64Signed(np, na) => {
                // fma(-a, b, -c) & friends after the IR negation peel: the
                // sign flips ride the family selection (vfmsub / vfnmadd /
                // vfnmsub), the operand movement is the plain family's.
                // (np, na) == (false, false) is defensive — the peel emits
                // the plain intrinsic when both flags cancel.
                let Some(d) = dest else {
                    debug_assert!(false, "FmaScalarF64Signed({},{}) with None dest", np, na);
                    return;
                };
                self.emit_scalar_fma_signed(&args[0], &args[1], &args[2], d, IrType::F64, *np, *na);
            }
            IntrinsicOp::FmaScalarF32Signed(np, na) => {
                let Some(d) = dest else {
                    debug_assert!(false, "FmaScalarF32Signed({},{}) with None dest", np, na);
                    return;
                };
                self.emit_scalar_fma_signed(&args[0], &args[1], &args[2], d, IrType::F32, *np, *na);
            }
            IntrinsicOp::RoundScalarF64(imm) => {
                self.emit_fp_scalar_round(dest, &args[0], IrType::F64, *imm);
            }
            IntrinsicOp::RoundScalarF32(imm) => {
                self.emit_fp_scalar_round(dest, &args[0], IrType::F32, *imm);
            }
            IntrinsicOp::CopysignF64 => {
                self.emit_fp_copysign(dest, &args[0], &args[1], IrType::F64);
            }
            IntrinsicOp::CopysignF32 => {
                self.emit_fp_copysign(dest, &args[0], &args[1], IrType::F32);
            }
            IntrinsicOp::SqrtF64 => {
                // Prefer VEX scalar sqrt (ICX/GCC on x86-64-v3). Avoids the
                // legacy SSE encoding and matches the vmul/vadd path.
                self.emit_fp_scalar_unary(dest, &args[0], IrType::F64, "vsqrtsd");
            }
            IntrinsicOp::SqrtF32 => {
                self.emit_fp_scalar_unary(dest, &args[0], IrType::F32, "vsqrtss");
            }
            IntrinsicOp::F16ToF32 => {
                self.operand_to_rax_i32(&args[0]);
                self.state.emit("    vmovd %eax, %xmm0");
                self.state.emit("    vcvtph2ps %xmm0, %xmm0");
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.store_xmm_to(d, "xmm0", IrType::F32);
                }
            }
            IntrinsicOp::F32ToF16 => {
                self.emit_fp_operand_to_xmm(&args[0], IrType::F32, "xmm0");
                self.state.emit("    vcvtps2ph $4, %xmm0, %xmm0");
                self.state.emit("    vmovd %xmm0, %eax");
                self.state.emit("    movzwl %ax, %eax");
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::X86MxcsrRc => {
                // The 4-byte MXCSR image goes to a temporary just below rsp: no
                // red zone and no frame slot. The subq/addq pair brackets only the
                // store and the load, with no call and no rsp-relative operand
                // between them, so nothing else can observe the temporary.
                self.state.emit("    subq $8, %rsp");
                self.state.emit("    stmxcsr (%rsp)");
                self.state.emit("    movl (%rsp), %eax");
                self.state.emit("    addq $8, %rsp");
                self.state.emit("    shrl $13, %eax");
                self.state.emit("    andl $3, %eax");
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::FabsF64 => {
                // single andpd against a rodata mask, honoring the
                // XMM-allocated destination (was movabsq + movq + andpd +
                // GPR round-trip).
                if let Some(d) = dest {
                    if let Some(&reg) = self.reg_assignments.get(&d.0) {
                        if is_xmm_reg(reg) {
                            let dname = phys_reg_name(reg);
                            self.load_fp_to_reg(&args[0], IrType::F64, dname);
                            let label = self.state.get_fp_const_label(0x7FFF_FFFF_FFFF_FFFFu64);
                            self.state
                                .emit_fmt(format_args!("    andpd {}(%rip), %{}", label, dname));
                            self.state.reg_cache.invalidate_acc();
                            return;
                        }
                    }
                }
                self.load_fp_to_xmm0(&args[0], IrType::F64);
                let label = self.state.get_fp_const_label(0x7FFF_FFFF_FFFF_FFFFu64);
                self.state
                    .emit_fmt(format_args!("    andpd {}(%rip), %xmm0", label));
                if let Some(d) = dest {
                    self.store_xmm0_fp_dest(d, IrType::F64);
                }
            }
            IntrinsicOp::F128Fabs => {
                // _Float128 (16B in %xmm0): clear sign bit 127 (bit 63 of the
                // high qword). 5 uops, no memory operand, no rodata mask.
                if let Some(bytes) = Self::f128_const_bytes(&args[0]) {
                    self.emit_f128_const_to_xmm(bytes, "xmm0");
                } else {
                    self.emit_f128_operand_to_xmm(&args[0], "xmm0");
                }
                // Sign bit 127 lives in the HIGH qword: move it down with
                // movhlps, clear bit 63 with btrq (no 64-bit constant load —
                // the peephole must not eat the mask), re-insert via punpcklqdq.
                self.state.emit("    movhlps %xmm0, %xmm1");
                self.state.emit("    movq %xmm1, %rax");
                self.state.emit("    btrq $63, %rax");
                self.state.emit("    movq %rax, %xmm1");
                self.state.emit("    punpcklqdq %xmm1, %xmm0");
                self.state.sse_last_store_reg = false;
                if let Some(d) = dest {
                    // 16-byte bit-pattern value: mark so all copy/load/store
                    // paths treat it as 128-bit (not low-64-only).
                    self.state.i128_values.insert(d.0);
                    self.emit_store_f128_xmm0(d);
                }
            }
            IntrinsicOp::F128Neg => {
                // Toggle sign bit 127 (HIGH qword bit 63), constant-free
                // (btcq), matching fabs's structure. 6 uops, no memory.
                if let Some(bytes) = Self::f128_const_bytes(&args[0]) {
                    self.emit_f128_const_to_xmm(bytes, "xmm0");
                } else {
                    self.emit_f128_operand_to_xmm(&args[0], "xmm0");
                }
                self.state.emit("    movhlps %xmm0, %xmm1");
                self.state.emit("    movq %xmm1, %rax");
                // btcq TOGGLES bit 63: btsq only SETS it, so negating an
                // already-negative value (-4.0, bit set) left it negative.
                self.state.emit("    btcq $63, %rax");
                self.state.emit("    movq %rax, %xmm1");
                self.state.emit("    punpcklqdq %xmm1, %xmm0");
                self.state.sse_last_store_reg = false;
                if let Some(d) = dest {
                    // 16-byte bit-pattern value: mark so all copy/load/store
                    // paths treat it as 128-bit (not low-64-only).
                    self.state.i128_values.insert(d.0);
                    self.emit_store_f128_xmm0(d);
                }
            }
            IntrinsicOp::F128Copysign => {
                // _Float128 copysign(x, y): high qword = (x_hi & ~sign) | (y_hi & sign),
                // low qword = x_lo. 9 uops, no memory operands.
                if let Some(bytes) = Self::f128_const_bytes(&args[0]) {
                    self.emit_f128_const_to_xmm(bytes, "xmm0");
                } else {
                    self.emit_f128_operand_to_xmm(&args[0], "xmm0");
                }
                if let Some(bytes) = Self::f128_const_bytes(&args[1]) {
                    self.emit_f128_const_to_xmm(bytes, "xmm1");
                } else {
                    self.emit_f128_operand_to_xmm(&args[1], "xmm1");
                }
                // y's sign bit (bit 127, HIGH qword) and x's magnitude —
                // constant-free (btrq/shrq/shlq) so no 64-bit mask load can
                // be dropped by the peephole.
                self.state.emit("    movhlps %xmm1, %xmm2");
                self.state.emit("    movq %xmm2, %rdx");
                self.state.emit("    shrq $63, %rdx");
                self.state.emit("    movhlps %xmm0, %xmm2");
                self.state.emit("    movq %xmm2, %rax");
                self.state.emit("    btrq $63, %rax");
                self.state.emit("    shlq $63, %rdx");
                self.state.emit("    orq %rdx, %rax");
                self.state.emit("    movq %rax, %xmm1");
                self.state.emit("    punpcklqdq %xmm1, %xmm0");
                self.state.sse_last_store_reg = false;
                if let Some(d) = dest {
                    // 16-byte bit-pattern value: mark so all copy/load/store
                    // paths treat it as 128-bit (not low-64-only).
                    self.state.i128_values.insert(d.0);
                    self.emit_store_f128_xmm0(d);
                }
            }
            IntrinsicOp::LDFabs => {
                // long double (80-bit x87, 10 bytes in a 16-byte slot): clear
                // bit 79 (byte 9 bit 7). Pure GPR, no x87 round-trip.
                if let Some(d) = dest {
                    let sx = match &args[0] {
                        Operand::Value(v) => self.state.get_slot(v.0).map(|s| s.0),
                        _ => None,
                    };
                    let sd = self.state.get_slot(d.0).map(|s| s.0);
                    if let (Some(sx), Some(sd)) = (sx, sd) {
                        self.state
                            .with_out_checked(|o| o.emit_instr_rbp_reg("    movq", sx, "rax"));
                        self.state
                            .with_out_checked(|o| o.emit_instr_reg_rbp("    movq", "rax", sd));
                        self.state
                            .out
                            .emit_instr_rbp_reg("    movzbl", sx + 8, "ecx");
                        self.state
                            .with_out_checked(|o| o.emit_instr_reg_rbp("    movb", "cl", sd + 8));
                        self.state
                            .out
                            .emit_instr_rbp_reg("    movzbl", sx + 9, "ecx");
                        self.state.emit("    andb $0x7f, %cl");
                        self.state
                            .with_out_checked(|o| o.emit_instr_reg_rbp("    movb", "cl", sd + 9));
                        // x87-format result: the F128 return path must fldt
                        // from this slot, not fildq-convert a U128 integer.
                        if let Some(d) = dest {
                            self.state.f128_direct_slots.insert(d.0);
                        }
                        return;
                    }
                    // Constant operand: emit the 16-byte payload directly.
                    if let (Operand::Const(IrConst::LongDouble(_, bytes)), Some(sd)) =
                        (&args[0], sd)
                    {
                        let low = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
                        let high = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
                        self.state
                            .emit_fmt(format_args!("    movabsq ${}, %rax", low as i64));
                        self.state
                            .with_out_checked(|o| o.emit_instr_reg_rbp("    movq", "rax", sd));
                        self.state
                            .emit_fmt(format_args!("    movabsq ${}, %rax", high as i64));
                        self.state
                            .with_out_checked(|o| o.emit_instr_reg_rbp("    movq", "rax", sd + 8));
                        self.state
                            .out
                            .emit_instr_rbp_reg("    movzbl", sd + 9, "ecx");
                        self.state.emit("    andb $0x7f, %cl");
                        self.state
                            .with_out_checked(|o| o.emit_instr_reg_rbp("    movb", "cl", sd + 9));
                        return;
                    }
                    panic!("LDFabs: unsupported operand shape");
                }
            }
            IntrinsicOp::LDCopysign => {
                // long double copysign(x, y): byte9 = (y9 & 0x80) | (x9 & 0x7f),
                // bytes 0..8 copied from x. Pure GPR, no x87 round-trip.
                if let Some(d) = dest {
                    let sx = match &args[0] {
                        Operand::Value(v) => self.state.get_slot(v.0).map(|s| s.0),
                        _ => None,
                    };
                    let sy = match &args[1] {
                        Operand::Value(v) => self.state.get_slot(v.0).map(|s| s.0),
                        _ => None,
                    };
                    let sd = self.state.get_slot(d.0).map(|s| s.0);
                    if let (Some(sx), Some(sy), Some(sd)) = (sx, sy, sd) {
                        self.state
                            .with_out_checked(|o| o.emit_instr_rbp_reg("    movq", sx, "rax"));
                        self.state
                            .with_out_checked(|o| o.emit_instr_reg_rbp("    movq", "rax", sd));
                        self.state
                            .out
                            .emit_instr_rbp_reg("    movzbl", sx + 8, "ecx");
                        self.state
                            .with_out_checked(|o| o.emit_instr_reg_rbp("    movb", "cl", sd + 8));
                        self.state
                            .out
                            .emit_instr_rbp_reg("    movzbl", sy + 9, "eax");
                        self.state.emit("    andb $0x80, %al");
                        self.state
                            .out
                            .emit_instr_rbp_reg("    movzbl", sx + 9, "ecx");
                        self.state.emit("    andb $0x7f, %cl");
                        self.state.emit("    orb %cl, %al");
                        self.state
                            .with_out_checked(|o| o.emit_instr_reg_rbp("    movb", "al", sd + 9));
                        if let Some(d) = dest {
                            self.state.f128_direct_slots.insert(d.0);
                        }
                        return;
                    }
                    // Generic path: materialize both operands in a 32-byte
                    // scratch buffer at (%rsp), combine, copy to dest
                    // (glibc k_casinhl: copysignl(x, const)).
                    self.state.emit("    subq $32, %rsp");
                    self.emit_ld10_to_rsp(&args[0], 0);
                    self.emit_ld10_to_rsp(&args[1], 16);
                    self.state.emit("    movzbl 25(%rsp), %eax");
                    self.state.emit("    andb $0x80, %al");
                    self.state.emit("    movzbl 9(%rsp), %ecx");
                    self.state.emit("    andb $0x7f, %cl");
                    self.state.emit("    orb %cl, %al");
                    self.state.emit("    movb %al, 9(%rsp)");
                    if let Some(sd) = sd {
                        self.state.emit("    movq (%rsp), %rax");
                        self.state
                            .with_out_checked(|o| o.emit_instr_reg_rbp("    movq", "rax", sd));
                        self.state.emit("    movzbl 8(%rsp), %ecx");
                        self.state
                            .with_out_checked(|o| o.emit_instr_reg_rbp("    movb", "cl", sd + 8));
                        self.state.emit("    movzbl 9(%rsp), %ecx");
                        self.state
                            .with_out_checked(|o| o.emit_instr_reg_rbp("    movb", "cl", sd + 9));
                    } else {
                        // dest without slot: 16-byte copy through %xmm0
                        self.state.emit("    movdqu (%rsp), %xmm0");
                        self.state.f128_direct_slots.insert(d.0);
                        self.emit_store_f128_xmm0(d);
                    }
                    self.state.emit("    addq $32, %rsp");
                    return;
                }
            }
            IntrinsicOp::FabsF32 => {
                // single andps against a rodata mask, honoring the
                // XMM-allocated destination.
                if let Some(d) = dest {
                    if let Some(&reg) = self.reg_assignments.get(&d.0) {
                        if is_xmm_reg(reg) {
                            let dname = phys_reg_name(reg);
                            self.load_fp_to_reg(&args[0], IrType::F32, dname);
                            let label = self.state.get_fp_const_label(0x7FFF_FFFFu64);
                            self.state
                                .emit_fmt(format_args!("    andps {}(%rip), %{}", label, dname));
                            self.state.reg_cache.invalidate_acc();
                            return;
                        }
                    }
                }
                self.load_fp_to_xmm0(&args[0], IrType::F32);
                let label = self.state.get_fp_const_label(0x7FFF_FFFFu64);
                self.state
                    .emit_fmt(format_args!("    andps {}(%rip), %xmm0", label));
                if let Some(d) = dest {
                    self.store_xmm0_fp_dest(d, IrType::F32);
                }
            }
            // AES-NI binary ops: aesenc, aesenclast, aesdec, aesdeclast
            IntrinsicOp::Aesenc128
            | IntrinsicOp::Aesenclast128
            | IntrinsicOp::Aesdec128
            | IntrinsicOp::Aesdeclast128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let inst = match op {
                        IntrinsicOp::Aesenc128 => "aesenc",
                        IntrinsicOp::Aesenclast128 => "aesenclast",
                        IntrinsicOp::Aesdec128 => "aesdec",
                        IntrinsicOp::Aesdeclast128 => "aesdeclast",
                        _ => unreachable!("AES-NI dispatch matched non-AES op: {:?}", op),
                    };
                    self.emit_sse_binary_128(dptr, args, inst);
                }
            }
            // AES-NI unary: aesimc
            IntrinsicOp::Aesimc128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.sse_load_arg(&args[0], "xmm0");
                    self.state.emit("    aesimc %xmm0, %xmm0");
                    self.sse_store_dest(dptr, "xmm0");
                }
            }
            // AES-NI: aeskeygenassist with immediate
            IntrinsicOp::Aeskeygenassist128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.sse_load_arg(&args[0], "xmm0");
                    // args[1] is the immediate value
                    let imm = self.pinned_imm_i64(&args[1], "aeskeygenassist");
                    self.state
                        .emit_fmt(format_args!("    aeskeygenassist ${}, %xmm0, %xmm0", imm));
                    self.sse_store_dest(dptr, "xmm0");
                }
            }
            // SHA-NI, two vector operands: sha1nexte, sha1msg1/2, sha256msg1/2.
            // The instructions have no VEX form, so they are emitted legacy
            // (`emit_sha_binary_128`), never through the `v`-prefixed path.
            IntrinsicOp::Sha1nexte128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.emit_sha_binary_128(dptr, args, "sha1nexte");
                }
            }
            IntrinsicOp::Sha1msg1128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.emit_sha_binary_128(dptr, args, "sha1msg1");
                }
            }
            IntrinsicOp::Sha1msg2128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.emit_sha_binary_128(dptr, args, "sha1msg2");
                }
            }
            IntrinsicOp::Sha256msg1128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.emit_sha_binary_128(dptr, args, "sha256msg1");
                }
            }
            IntrinsicOp::Sha256msg2128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.emit_sha_binary_128(dptr, args, "sha256msg2");
                }
            }
            // SHA-NI sha1rnds4: args = [state, msg, imm8]. Destination and first
            // source are xmm0/xmm1; the immediate selects the round function.
            IntrinsicOp::Sha1rnds4128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    assert_eq!(args.len(), 3, "Sha1rnds4128 requires state, msg, imm8");
                    assert!(
                        matches!(args[2], Operand::Const(_)),
                        "sha1rnds4 immediate must be a compile-time constant"
                    );
                    self.sse_load_arg(&args[0], "xmm0");
                    self.sse_load_arg(&args[1], "xmm1");
                    let imm = self.pinned_imm_i64(&args[2], "sha1rnds4");
                    self.state
                        .emit_fmt(format_args!("    sha1rnds4 ${}, %xmm1, %xmm0", imm));
                    self.sse_store_dest(dptr, "xmm0");
                }
            }
            // SHA-NI sha256rnds2: args = [cdgh (dst), abef (src2), wk]. WK is
            // read from the implicit operand %xmm0, so it is loaded first and
            // the other operands are loaded into %xmm2 and %xmm1 (the result).
            IntrinsicOp::Sha256rnds2128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    assert_eq!(args.len(), 3, "Sha256rnds2128 requires cdgh, abef, wk");
                    // In place when CDGH's home is the destination's (the
                    // RA's destructive coalescing). The architecture pins
                    // only two things: the implicit WK operand is %xmm0, and
                    // the destination holds CDGH on entry. ABEF is read
                    // straight from its home (xmm2/m128 is read-only), so no
                    // operand is staged through %xmm1 or %xmm2.
                    if !self.try_emit_sha256rnds2_in_place(dptr, args) {
                        self.sse_load_arg(&args[2], "xmm0");
                        self.sse_load_arg(&args[1], "xmm2");
                        self.sse_load_arg(&args[0], "xmm1");
                        self.state.emit("    sha256rnds2 %xmm0, %xmm2, %xmm1");
                        self.sse_store_dest(dptr, "xmm1");
                    }
                }
            }
            // CLMUL: pclmulqdq with immediate
            IntrinsicOp::Pclmulqdq128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.sse_load_arg(&args[0], "xmm0");
                    self.sse_load_arg(&args[1], "xmm1");
                    let imm = self.pinned_imm_i64(&args[2], "pclmulqdq");
                    self.state
                        .emit_fmt(format_args!("    pclmulqdq ${}, %xmm1, %xmm0", imm));
                    self.sse_store_dest(dptr, "xmm0");
                }
            }
            // SSE2 shift-by-immediate operations
            IntrinsicOp::Pslldqi128
            | IntrinsicOp::Psrldqi128
            | IntrinsicOp::Psllqi128
            | IntrinsicOp::Psrlqi128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let inst = match op {
                        IntrinsicOp::Pslldqi128 => "pslldq",
                        IntrinsicOp::Psrldqi128 => "psrldq",
                        IntrinsicOp::Psllqi128 => "psllq",
                        IntrinsicOp::Psrlqi128 => "psrlq",
                        _ => unreachable!("unexpected SSE shift-by-immediate op: {:?}", op),
                    };
                    self.emit_sse_unary_imm_128(dptr, args, inst);
                }
            }
            // SSE2 shuffle with immediate (3-operand form: inst $imm, %src, %dst)
            IntrinsicOp::Pshufd128 => {
                if let Some(dptr) = dest_ptr {
                    self.emit_sse_shuffle_imm_128(dptr, args, "pshufd");
                } else if dest.is_some() {
                    panic!(
                        "x86 emit_intrinsic: {op:?} produces a value (dest) but only the dest_ptr form is supported here"
                    );
                }
            }
            // Load low 64 bits, zero upper (MOVQ)
            IntrinsicOp::Loadldi128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let mut loaded = false;
                    if let Some(mem) = self.vec_arg_mem(&args[0]) {
                        self.state.emit_fmt(format_args!("    movq {}, %xmm0", mem));
                        loaded = true;
                    } else if let Operand::Value(v) = &args[0] {
                        if let Some(held) = self.state.vec_live_xmm(v.0) {
                            if held != "xmm0" {
                                self.state
                                    .emit_fmt(format_args!("    movq %{}, %xmm0", held));
                            }
                            loaded = true;
                        }
                        if !loaded {
                            loaded = (self.state.sse_last_store_reg
                                && self.state.sse_last_store_val == Some(v.0))
                                || (self.state.vec_last_store_reg
                                    && self.state.vec_last_store_val == Some(v.0));
                        }
                    }
                    if !loaded {
                        self.operand_to_reg(&args[0], "rax");
                        self.state.emit("    movq (%rax), %xmm0");
                    }
                    self.sse_store_dest(dptr, "xmm0");
                }
            }

            // Legacy PBLENDVB reads its mask implicitly from XMM0.
            IntrinsicOp::Pblendvb128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    // args = [a, b, mask]; result = mask ? b : a
                    assert_eq!(args.len(), 3, "Pblendvb128 requires a, b, mask");
                    self.sse_load_arg(&args[2], "xmm0");
                    self.sse_load_arg(&args[1], "xmm1");
                    self.sse_load_arg(&args[0], "xmm2");
                    self.state.emit("    pblendvb %xmm1, %xmm2");
                    self.sse_store_dest(dptr, "xmm2");
                }
            }
            // PBLENDW: packed 16-bit blend with immediate mask.
            // _mm_blend_epi16(a, b, imm8) → pblendw $imm8, b, a
            IntrinsicOp::Pblendw128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    // args = [a, b, imm8]; result = blend words per imm8 bits
                    self.sse_load_arg(&args[0], "xmm0");
                    self.sse_load_arg(&args[1], "xmm1");
                    let imm = self.pinned_imm_i64(&args[2], "pblendw");
                    self.state
                        .emit_fmt(format_args!("    pblendw ${}, %xmm1, %xmm0", imm));
                    self.sse_store_dest(dptr, "xmm0");
                }
            }
            // SSE2 binary 128-bit operations
            IntrinsicOp::Paddw128
            | IntrinsicOp::Psubw128
            | IntrinsicOp::Pmulhw128
            | IntrinsicOp::Pmullw128
            | IntrinsicOp::Pmuludq128
            | IntrinsicOp::Pmuldq128
            | IntrinsicOp::Pmulld128
            | IntrinsicOp::Pmaddwd128
            | IntrinsicOp::Pmaddubsw128
            | IntrinsicOp::Pcmpgtw128
            | IntrinsicOp::Pcmpgtb128
            | IntrinsicOp::Paddd128
            | IntrinsicOp::Psubd128
            | IntrinsicOp::Paddb128
            | IntrinsicOp::Psubb128
            | IntrinsicOp::Psubusw128
            | IntrinsicOp::Psadbw128
            | IntrinsicOp::Pshufb128
            | IntrinsicOp::Pmaxub128
            | IntrinsicOp::Pminub128
            | IntrinsicOp::Packssdw128
            | IntrinsicOp::Packsswb128
            | IntrinsicOp::Packuswb128
            | IntrinsicOp::Punpcklbw128
            | IntrinsicOp::Punpckhbw128
            | IntrinsicOp::Punpcklwd128
            | IntrinsicOp::Punpckhwd128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let inst = match op {
                        IntrinsicOp::Paddw128 => "paddw",
                        IntrinsicOp::Psubw128 => "psubw",
                        IntrinsicOp::Pmulhw128 => "pmulhw",
                        IntrinsicOp::Pmuludq128 => "pmuludq",
                        IntrinsicOp::Pmuldq128 => "pmuldq",
                        IntrinsicOp::Pmulld128 => "pmulld",
                        IntrinsicOp::Pmullw128 => "pmullw",
                        IntrinsicOp::Pmaddwd128 => "pmaddwd",
                        IntrinsicOp::Pmaddubsw128 => "pmaddubsw",
                        IntrinsicOp::Pcmpgtw128 => "pcmpgtw",
                        IntrinsicOp::Pcmpgtb128 => "pcmpgtb",
                        IntrinsicOp::Paddd128 => "paddd",
                        IntrinsicOp::Psubd128 => "psubd",
                        IntrinsicOp::Paddb128 => "paddb",
                        IntrinsicOp::Psubb128 => "psubb",
                        IntrinsicOp::Psubusw128 => "psubusw",
                        IntrinsicOp::Psadbw128 => "psadbw",
                        IntrinsicOp::Pshufb128 => "pshufb",
                        IntrinsicOp::Pmaxub128 => "pmaxub",
                        IntrinsicOp::Pminub128 => "pminub",
                        IntrinsicOp::Packssdw128 => "packssdw",
                        IntrinsicOp::Packsswb128 => "packsswb",
                        IntrinsicOp::Packuswb128 => "packuswb",
                        IntrinsicOp::Punpcklbw128 => "punpcklbw",
                        IntrinsicOp::Punpckhbw128 => "punpckhbw",
                        IntrinsicOp::Punpcklwd128 => "punpcklwd",
                        IntrinsicOp::Punpckhwd128 => "punpckhwd",
                        _ => unreachable!("unexpected SSE binary op: {:?}", op),
                    };
                    self.emit_sse_binary_128(dptr, args, inst);
                }
            }
            // SSE4.1 widening conversions are unary.  They were historically
            // routed through emit_sse_binary_128, which asserted args.len() >= 2
            // and turned valid _mm_cvtepu8_epi16/_mm_cvtepu16_epi32 programs
            // into a compiler panic.
            IntrinsicOp::Pmovzxbw128 | IntrinsicOp::Pmovzxwd128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let inst = if matches!(op, IntrinsicOp::Pmovzxbw128) {
                        "pmovzxbw"
                    } else {
                        "pmovzxwd"
                    };
                    self.sse_load_arg(&args[0], "xmm0");
                    self.state
                        .emit_fmt(format_args!("    {} %xmm0, %xmm0", inst));
                    self.sse_store_dest(dptr, "xmm0");
                }
            }

            // SSSE3 horizontal add and alignr (imm arg in args[2] for alignr)
            IntrinsicOp::Phaddw128
            | IntrinsicOp::Phaddd128
            | IntrinsicOp::Phsubw128
            | IntrinsicOp::Phsubd128
            | IntrinsicOp::Phaddsw128
            | IntrinsicOp::Phsubsw128
            | IntrinsicOp::Psignb128
            | IntrinsicOp::Psignw128
            | IntrinsicOp::Psignd128
            | IntrinsicOp::Pmulhrsw128
            | IntrinsicOp::Palignr128 => {
                if let (Some(dptr), Some(inst)) = (dest_ptr, op.ssse3_binary_mnemonic()) {
                    self.sse_load_arg(&args[0], "xmm0");
                    self.sse_load_arg(&args[1], "xmm1");
                    if matches!(op, IntrinsicOp::Palignr128) {
                        let imm = self.operand_to_imm_i64(&args[2]);
                        if self.isa.avx {
                            self.state.emit_fmt(format_args!(
                                "    vpalignr ${}, %xmm1, %xmm0, %xmm0",
                                imm
                            ));
                        } else {
                            self.state
                                .emit_fmt(format_args!("    palignr ${}, %xmm1, %xmm0", imm));
                        }
                    } else if self.isa.avx {
                        // Keep AVX-enabled code in the VEX domain rather than
                        // introducing a legacy SSE instruction between VEX loads.
                        self.state
                            .emit_fmt(format_args!("    v{} %xmm1, %xmm0, %xmm0", inst));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    {} %xmm1, %xmm0", inst));
                    }
                    self.sse_store_dest(dptr, "xmm0");
                }
            }
            // SSE2 variable-shift (count in the low 64 bits of an xmm register).
            // Destructive, so it stages in %xmm2 (withheld from the allocator
            // pool by clobbers_xmm2); %xmm0 can hold a live parameter.
            IntrinsicOp::Psllw128
            | IntrinsicOp::Psrlw128
            | IntrinsicOp::Pslld128
            | IntrinsicOp::Psllq128
            | IntrinsicOp::Psrld128
            | IntrinsicOp::Psrlq128
            | IntrinsicOp::Psraw128
            | IntrinsicOp::Psrad128 => {
                if let (Some(dptr), Some(inst)) =
                    (result_dest(dest, dest_ptr), packed_var_shift_mnemonic(op))
                {
                    let count = self.staged_xmm2_rhs(&args[1]);
                    self.sse_load_arg(&args[0], "xmm2");
                    self.state
                        .emit_fmt(format_args!("    {} {}, %xmm2", inst, count));
                    self.sse_store_dest(dptr, "xmm2");
                }
            }

            // pabsb/pabsw/pabsd are UNARY (2-operand AT&T: src, dst). Fixes the
            // A latent bug where Pabsb128 was dispatched through the binary
            // emitter (panicked / malformed on `_mm_abs_epi8`).
            IntrinsicOp::Pabsb128 | IntrinsicOp::Pabsw128 | IntrinsicOp::Pabsd128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let inst = match op {
                        IntrinsicOp::Pabsb128 => "pabsb",
                        IntrinsicOp::Pabsw128 => "pabsw",
                        IntrinsicOp::Pabsd128 => "pabsd",
                        _ => unreachable!(),
                    };
                    self.sse_load_arg(&args[0], "xmm0");
                    self.state
                        .emit_fmt(format_args!("    {} %xmm0, %xmm0", inst));
                    self.sse_store_dest(dptr, "xmm0");
                }
            }
            // --- AVX2 256-bit integer ops ---
            IntrinsicOp::Paddb256
            | IntrinsicOp::Paddw256
            | IntrinsicOp::Paddd256
            | IntrinsicOp::Psubb256
            | IntrinsicOp::Psubw256
            | IntrinsicOp::Psubusw256
            | IntrinsicOp::Psadbw256
            | IntrinsicOp::Pmaddubsw256
            | IntrinsicOp::Pmaddwd256
            | IntrinsicOp::Pcmpeqb256
            | IntrinsicOp::Pcmpgtb256
            | IntrinsicOp::Pshufb256
            | IntrinsicOp::Pmaxub256
            | IntrinsicOp::Pminub256
            | IntrinsicOp::Pxor256
            | IntrinsicOp::Por256
            | IntrinsicOp::Pand256 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let inst = match op {
                        IntrinsicOp::Paddb256 => "vpaddb",
                        IntrinsicOp::Paddw256 => "vpaddw",
                        IntrinsicOp::Paddd256 => "vpaddd",
                        IntrinsicOp::Psubb256 => "vpsubb",
                        IntrinsicOp::Psubw256 => "vpsubw",
                        IntrinsicOp::Psubusw256 => "vpsubusw",
                        IntrinsicOp::Psadbw256 => "vpsadbw",
                        IntrinsicOp::Pmaddubsw256 => "vpmaddubsw",
                        IntrinsicOp::Pmaddwd256 => "vpmaddwd",
                        IntrinsicOp::Pcmpeqb256 => "vpcmpeqb",
                        IntrinsicOp::Pcmpgtb256 => "vpcmpgtb",
                        IntrinsicOp::Pshufb256 => "vpshufb",
                        IntrinsicOp::Pmaxub256 => "vpmaxub",
                        IntrinsicOp::Pminub256 => "vpminub",
                        IntrinsicOp::Pxor256 => "vpxor",
                        IntrinsicOp::Por256 => "vpor",
                        IntrinsicOp::Pand256 => "vpand",
                        _ => unreachable!("unexpected AVX2 binary op: {:?}", op),
                    };
                    // vpsadbw/padd*/pcmpeqb/pmaxub/pminub/vpxor/vpor/vpand/vpmaddwd
                    // are commutative -> args[0] may fold into the memory operand.
                    let commutative = matches!(
                        op,
                        IntrinsicOp::Paddb256
                            | IntrinsicOp::Paddw256
                            | IntrinsicOp::Paddd256
                            | IntrinsicOp::Psadbw256
                            | IntrinsicOp::Pmaddwd256
                            | IntrinsicOp::Pcmpeqb256
                            | IntrinsicOp::Pmaxub256
                            | IntrinsicOp::Pminub256
                            | IntrinsicOp::Pxor256
                            | IntrinsicOp::Por256
                            | IntrinsicOp::Pand256
                    );
                    self.emit_avx_binary_256(dptr, args, inst, commutative);
                }
            }
            // vpabsb/vpabsw are UNARY (2-operand AT&T: src, dst).
            IntrinsicOp::Pabsb256 | IntrinsicOp::Pabsw256 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let inst = if matches!(op, IntrinsicOp::Pabsb256) {
                        "vpabsb"
                    } else {
                        "vpabsw"
                    };
                    let dst = self.ymm_target(dptr, "ymm0");
                    if let Some(mem) = self.vec_arg_mem(&args[0]) {
                        self.state
                            .emit_fmt(format_args!("    {} {}, %{}", inst, mem, dst));
                    } else {
                        let src = self.ymm_source(&args[0], "ymm0");
                        self.state
                            .emit_fmt(format_args!("    {} %{}, %{}", inst, src, dst));
                    }
                    self.avx_store_dest_from(dptr, dst);
                }
            }
            IntrinsicOp::Psllidi256
            | IntrinsicOp::Psrlidi256
            | IntrinsicOp::Psllwi256
            | IntrinsicOp::Psrlwi256 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let inst = match op {
                        IntrinsicOp::Psllidi256 => "vpslld",
                        IntrinsicOp::Psrlidi256 => "vpsrld",
                        IntrinsicOp::Psllwi256 => "vpsllw",
                        IntrinsicOp::Psrlwi256 => "vpsrlw",
                        _ => unreachable!(),
                    };
                    self.emit_avx_packed_shift(dptr, args, inst);
                }
            }
            IntrinsicOp::Loadu256 | IntrinsicOp::Load256 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let inst = if matches!(op, IntrinsicOp::Loadu256) {
                        "vmovdqu"
                    } else {
                        "vmovdqa"
                    };
                    self.avx_load_arg(&args[0]);
                    self.state
                        .emit_fmt(format_args!("    {} %ymm0, %ymm0", inst));
                    self.avx_store_dest(dptr);
                }
            }
            IntrinsicOp::Storeu256 | IntrinsicOp::Store256 => {
                if let Some(dptr) = dest_ptr {
                    let src = self.ymm_source(&args[0], "ymm0");
                    self.avx_store_dest_from(dptr, src);
                }
            }
            IntrinsicOp::Broadcast128to256 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    // vbroadcasti128 only has a memory-source form. When the
                    // source is slot-resolvable, broadcast from the slot
                    // directly (1 uop on the load port); otherwise spill the
                    // 128 bits to a scratch slot and broadcast from there.
                    use crate::backend::state::SlotAddr;
                    let mut broadcasted = false;
                    if let Operand::Value(v) = &args[0] {
                        if let Some(SlotAddr::Direct(slot)) = self.state.resolve_slot_addr(v.0) {
                            self.state.emit_fmt(format_args!(
                                "    vbroadcasti128 {}, %ymm0",
                                self.slot_ref(slot.0)
                            ));
                            broadcasted = true;
                        }
                    }
                    if !broadcasted {
                        self.sse_load_arg(&args[0], "xmm0");
                        self.state.emit("    vinserti128 $1, %xmm0, %ymm0, %ymm0");
                    }
                    self.avx_store_dest(dptr);
                }
            }
            IntrinsicOp::Zext128to256 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    // Zero-extend 128→256. Any VEX-encoded 128-bit write zeroes
                    // bits 255:128 of its destination YMM register, so the
                    // zero-extension is one register move. This needs only AVX1.
                    // The former vpxor %ymm1 + vinserti128 pair was AVX2-only, so
                    // an AVX1 translation unit emitted instructions its target
                    // cannot execute; it was also two uops where this is one.
                    self.sse_load_arg(&args[0], "xmm0");
                    self.state.emit("    vmovdqa %xmm0, %xmm0");
                    self.avx_store_dest(dptr);
                }
            }
            IntrinsicOp::CastReinterpret128 => {
                // Free reinterpret cast: the operand pointer IS the result.
                // Nothing to emit (lowering returns the operand directly).
            }
            IntrinsicOp::Cast256to128 => {
                // The low 128 bits of a 256-bit value are the value's XMM
                // view. Three operand shapes, cheapest first:
                //   * a pending 32-byte load: narrow the load to its low 16
                //     bytes (same address; the low half is at offset 0), so
                //     no 32-byte read and no write of an upper half;
                //   * a register home: read the XMM alias directly, no
                //     `vextractf128` and no full YMM copy;
                //   * anything else: the full 256-bit load then `vextractf128`.
                // GCC lowers the same casts to zero instructions or a single
                // VEX.128 move, so this is the parity target.
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    if self.narrow_pending_memfold_to_low_half(&args[0]) {
                        self.avx_load_arg_to(&args[0], "ymm0");
                        self.sse_store_dest(dptr, "xmm0");
                    } else if let Some(src) = self.xmm_home_of(&args[0]) {
                        self.sse_store_dest(dptr, src);
                    } else if let Some(mem) = self.low_half_memory_operand(&args[0]) {
                        // The vector lives in memory (a stack temporary or a
                        // GPR-addressed buffer): read its low 16 bytes with one
                        // VEX.128 load. This is the dominant shape, since a
                        // 256-bit result that feeds a cast is spilled first.
                        self.state
                            .emit_fmt(format_args!("    vmovdqu {}, %xmm0", mem));
                        // Only the XMM half of `ymm0` is written, so no value's
                        // full-width claim on that bank survives this load.
                        self.state.vec_evict_bank_except("ymm0", u32::MAX);
                        self.state.vec_last_store_reg = false;
                        self.sse_store_dest(dptr, "xmm0");
                    } else {
                        self.avx_load_arg(&args[0]);
                        self.state.emit_fmt(format_args!(
                            "    {} $0, %ymm0, %xmm0",
                            crate::backend::x86_common::vextract128_name(self.avx2_enabled)
                        ));
                        self.sse_store_dest(dptr, "xmm0");
                    }
                }
            }
            IntrinsicOp::Insert128to256 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let ins_pending = matches!(&args[1], Operand::Value(v)
                        if self.xmm_assigned(v.0).is_none()
                            && self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0));
                    let (base, ins) = if ins_pending {
                        let ins = self.xmm_source(&args[1], "xmm1");
                        let base_scratch = if ins == "xmm0" { "ymm1" } else { "ymm0" };
                        let base = self.ymm_source(&args[0], base_scratch);
                        (base, ins)
                    } else {
                        let base = self.ymm_source(&args[0], "ymm0");
                        let ins_scratch = if base == "ymm1" { "xmm0" } else { "xmm1" };
                        let ins = self.xmm_source(&args[1], ins_scratch);
                        (base, ins)
                    };
                    let dst = self.ymm_target(dptr, "ymm0");
                    let lane = self.operand_to_imm_i64(&args[2]) & 1;
                    self.state.emit_fmt(format_args!(
                        "    vinserti128 ${}, %{}, %{}, %{}",
                        lane, ins, base, dst
                    ));
                    self.avx_store_dest_from(dptr, dst);
                }
            }
            IntrinsicOp::SetEpi8_256
            | IntrinsicOp::SetEpi16_256
            | IntrinsicOp::SetEpi32_256
            | IntrinsicOp::SetEpi64x256 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    // Constant splats lower to a single memory-source broadcast:
                    //   vpbroadcast{b,w,d,q} .LvcN(%rip), %ymm0
                    // which is 1 uop handled by the load port (the modern best
                    // choice — no movd, no port-5 shuffle). Runtime values use
                    // vmovd+vbroadcast (matches GCC/LLVM on AVX2).
                    let (inst, lane) = match op {
                        IntrinsicOp::SetEpi8_256 => {
                            ("vpbroadcastb", crate::backend::x86_common::SplatLane::B1)
                        }
                        IntrinsicOp::SetEpi16_256 => {
                            ("vpbroadcastw", crate::backend::x86_common::SplatLane::B2)
                        }
                        IntrinsicOp::SetEpi32_256 => {
                            ("vpbroadcastd", crate::backend::x86_common::SplatLane::B4)
                        }
                        IntrinsicOp::SetEpi64x256 => {
                            ("vpbroadcastq", crate::backend::x86_common::SplatLane::B8)
                        }
                        _ => unreachable!(),
                    };
                    let bits = lane.bytes();
                    if let Operand::Const(_) = &args[0] {
                        let v = self.operand_to_imm_i64(&args[0]);
                        let mask = if bits == 8 {
                            u64::MAX
                        } else {
                            (1u64 << (bits * 8)) - 1
                        };
                        if self.avx2_enabled {
                            let operand = self.vec_const_rip_operand((v as u64) & mask, bits);
                            self.state
                                .emit_fmt(format_args!("    {} {}, %ymm0", inst, operand));
                        } else {
                            // AVX1 memory broadcast is vbroadcastss/sd only. Replicate
                            // the lane into a 4- or 8-byte pool entry so the load never
                            // reads past its label (1- and 2-byte labels are `.byte`
                            // and `.short`).
                            let lane = (v as u64) & mask;
                            let (bcast, width, value) = match bits {
                                1 => ("vbroadcastss", 4u8, lane * 0x0101_0101),
                                2 => ("vbroadcastss", 4u8, lane * 0x0001_0001),
                                4 => ("vbroadcastss", 4u8, lane),
                                _ => ("vbroadcastsd", 8u8, lane),
                            };
                            let operand = self.vec_const_rip_operand(value, width);
                            self.state
                                .emit_fmt(format_args!("    {} {}, %ymm0", bcast, operand));
                        }
                    } else if !self.avx2_enabled {
                        self.operand_to_reg(&args[0], "rax");
                        self.emit_avx1_splat_from_gpr(lane, ("xmm0", "ymm0"));
                    } else if self.avx512_enabled {
                        // EVEX GPR-source vpbroadcast: 1 uop on port 5, no movd.
                        // operand_to_reg materialises through a 64-bit `movq`,
                        // so it must be handed the 64-bit register name; only
                        // the broadcast operand itself is width-specific.
                        self.operand_to_reg(&args[0], "rax");
                        let reg = if bits == 8 { "rax" } else { "eax" };
                        self.state
                            .emit_fmt(format_args!("    {} %{}, %ymm0", inst, reg));
                    } else {
                        // AVX2: vmovd + xmm-source vpbroadcast (matches GCC/LLVM).
                        //
                        // Always load through %rax: operand_to_reg emits
                        // `movq %src, %dst` and passing "eax" produced the
                        // invalid `movq %r8, %eax`, which the integrated
                        // assembler rightly rejected -- zlib-ng's
                        // slide_hash_avx2.c (`_mm256_set1_epi16((short)wsize)`)
                        // failed to build because of it. The narrowing to 32
                        // or 8 bits is expressed by the movd/movq that follows.
                        self.operand_to_reg(&args[0], "rax");
                        if bits == 8 {
                            self.state.emit("    movq %rax, %xmm0");
                        } else {
                            self.state.emit("    movd %eax, %xmm0");
                        }
                        self.state
                            .emit_fmt(format_args!("    {} %xmm0, %ymm0", inst));
                    }
                    self.avx_store_dest(dptr);
                }
            }
            // --- AVX-VNNI / INT8 / INT16 3-op dot products (128 + 256) ---
            IntrinsicOp::Dpbusd128
            | IntrinsicOp::Dpbusds128
            | IntrinsicOp::Dpwusd128
            | IntrinsicOp::Dpwusds128
            | IntrinsicOp::Dpbssd128
            | IntrinsicOp::Dpbssds128
            | IntrinsicOp::Dpbsud128
            | IntrinsicOp::Dpbsuds128
            | IntrinsicOp::Dpbuud128
            | IntrinsicOp::Dpbuuds128
            | IntrinsicOp::Dpwuud128
            | IntrinsicOp::Dpwuuds128
            | IntrinsicOp::Dpwssd128
            | IntrinsicOp::Dpwssds128
            | IntrinsicOp::Dpbusd256
            | IntrinsicOp::Dpbusds256
            | IntrinsicOp::Dpwusd256
            | IntrinsicOp::Dpwusds256
            | IntrinsicOp::Dpbssd256
            | IntrinsicOp::Dpbssds256
            | IntrinsicOp::Dpbsud256
            | IntrinsicOp::Dpbsuds256
            | IntrinsicOp::Dpbuud256
            | IntrinsicOp::Dpbuuds256
            | IntrinsicOp::Dpwuud256
            | IntrinsicOp::Dpwuuds256
            | IntrinsicOp::Dpwssd256
            | IntrinsicOp::Dpwssds256 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let inst = match op {
                        IntrinsicOp::Dpbusd128 | IntrinsicOp::Dpbusd256 => "vpdpbusd",
                        IntrinsicOp::Dpbusds128 | IntrinsicOp::Dpbusds256 => "vpdpbusds",
                        IntrinsicOp::Dpwusd128 | IntrinsicOp::Dpwusd256 => "vpdpwusd",
                        IntrinsicOp::Dpwusds128 | IntrinsicOp::Dpwusds256 => "vpdpwusds",
                        IntrinsicOp::Dpbssd128 | IntrinsicOp::Dpbssd256 => "vpdpbssd",
                        IntrinsicOp::Dpbssds128 | IntrinsicOp::Dpbssds256 => "vpdpbssds",
                        IntrinsicOp::Dpbsud128 | IntrinsicOp::Dpbsud256 => "vpdpbsud",
                        IntrinsicOp::Dpbsuds128 | IntrinsicOp::Dpbsuds256 => "vpdpbsuds",
                        IntrinsicOp::Dpbuud128 | IntrinsicOp::Dpbuud256 => "vpdpbuud",
                        IntrinsicOp::Dpbuuds128 | IntrinsicOp::Dpbuuds256 => "vpdpbuuds",
                        IntrinsicOp::Dpwuud128 | IntrinsicOp::Dpwuud256 => "vpdpwuud",
                        IntrinsicOp::Dpwuuds128 | IntrinsicOp::Dpwuuds256 => "vpdpwuuds",
                        IntrinsicOp::Dpwssd128 | IntrinsicOp::Dpwssd256 => "vpdpwssd",
                        IntrinsicOp::Dpwssds128 | IntrinsicOp::Dpwssds256 => "vpdpwssds",
                        _ => unreachable!(),
                    };
                    // The four AVX-VNNI forms also exist as EVEX (AVX512-VNNI),
                    // which assemblers pick by default; name the encoding the
                    // function's CPU executes (`vex_vnni`). The INT8/INT16
                    // forms are VEX-only.
                    let dual = matches!(inst, "vpdpbusd" | "vpdpbusds" | "vpdpwssd" | "vpdpwssds");
                    let hint = if dual && self.vex_vnni { "{vex} " } else { "" };
                    let is256 = matches!(
                        op,
                        IntrinsicOp::Dpbusd256
                            | IntrinsicOp::Dpbusds256
                            | IntrinsicOp::Dpwusd256
                            | IntrinsicOp::Dpwusds256
                            | IntrinsicOp::Dpbssd256
                            | IntrinsicOp::Dpbssds256
                            | IntrinsicOp::Dpbsud256
                            | IntrinsicOp::Dpbsuds256
                            | IntrinsicOp::Dpbuud256
                            | IntrinsicOp::Dpbuuds256
                            | IntrinsicOp::Dpwuud256
                            | IntrinsicOp::Dpwuuds256
                            | IntrinsicOp::Dpwssd256
                            | IntrinsicOp::Dpwssds256
                    );
                    if is256 {
                        let (acc, s1, s2) = self.ymm_sources_3(&args[0], &args[1], &args[2]);
                        let dst = self.ymm_tied_dest(dptr, s2, s1, acc);
                        self.state
                            .emit_fmt(format_args!("    {hint}{inst} %{s2}, %{s1}, %{dst}"));
                        self.avx_store_dest_from(dptr, dst);
                    } else {
                        self.sse_load_arg(&args[0], "xmm0");
                        self.sse_load_arg(&args[1], "xmm1");
                        self.sse_load_arg(&args[2], "xmm2");
                        self.state
                            .emit_fmt(format_args!("    {hint}{inst} %xmm2, %xmm1, %xmm0"));
                        self.sse_store_dest(dptr, "xmm0");
                    }
                }
            }
            // --- GFNI ---
            IntrinsicOp::Gf2p8mulb128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.sse_load_arg(&args[0], "xmm0");
                    self.sse_load_arg(&args[1], "xmm1");
                    self.state.emit("    gf2p8mulb %xmm1, %xmm0");
                    self.sse_store_dest(dptr, "xmm0");
                }
            }
            IntrinsicOp::Gf2p8affineqb128 | IntrinsicOp::Gf2p8affineinvqb128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let inst = if matches!(op, IntrinsicOp::Gf2p8affineqb128) {
                        "gf2p8affineqb"
                    } else {
                        "gf2p8affineinvqb"
                    };
                    self.sse_load_arg(&args[0], "xmm0");
                    self.sse_load_arg(&args[1], "xmm1");
                    let imm = self.operand_to_imm_i64(&args[2]);
                    // AT&T legacy form: imm, src, dst (dest is also NDS src).
                    self.state
                        .emit_fmt(format_args!("    {} ${}, %xmm1, %xmm0", inst, imm));
                    self.sse_store_dest(dptr, "xmm0");
                }
            }
            // --- VAES 256-bit + VPCLMULQDQ 256-bit ---
            IntrinsicOp::Aesenc256
            | IntrinsicOp::Aesenclast256
            | IntrinsicOp::Aesdec256
            | IntrinsicOp::Aesdeclast256 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let inst = match op {
                        IntrinsicOp::Aesenc256 => "vaesenc",
                        IntrinsicOp::Aesenclast256 => "vaesenclast",
                        IntrinsicOp::Aesdec256 => "vaesdec",
                        IntrinsicOp::Aesdeclast256 => "vaesdeclast",
                        _ => unreachable!(),
                    };
                    let (a, b) = self.ymm_sources_2(&args[0], &args[1]);
                    let dst = self.ymm_target(dptr, "ymm0");
                    self.state
                        .emit_fmt(format_args!("    {} %{}, %{}, %{}", inst, b, a, dst));
                    self.avx_store_dest_from(dptr, dst);
                }
            }
            IntrinsicOp::Vpclmulqdq256 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let (a, b) = self.ymm_sources_2(&args[0], &args[1]);
                    let dst = self.ymm_target(dptr, "ymm0");
                    let imm = self.operand_to_imm_i64(&args[2]);
                    self.state.emit_fmt(format_args!(
                        "    vpclmulqdq ${}, %{}, %{}, %{}",
                        imm, b, a, dst
                    ));
                    self.avx_store_dest_from(dptr, dst);
                }
            }
            IntrinsicOp::Sha512msg1256 => {
                // VEX.256 `vsha512msg1 %xmm1, %ymm0`: dst ymm0 = W[0..3] in,
                // xmm1 = the 16-byte operand (only its low qword is used). The
                // operand is read at 16 bytes, never 32: it is a 128-bit object.
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.avx_load_arg(&args[0]);
                    let src = self.vex128_source(&args[1], "xmm1");
                    self.state
                        .emit_fmt(format_args!("    vsha512msg1 {}, %ymm0", src));
                    self.avx_store_dest(dptr);
                }
            }
            IntrinsicOp::Sha512msg2256 => {
                // VEX.256 `vsha512msg2 %ymm1, %ymm0`: both operands are 256-bit.
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.avx_load_arg(&args[0]);
                    self.avx_load_arg_to(&args[1], "ymm1");
                    self.state.emit("    vsha512msg2 %ymm1, %ymm0");
                    self.avx_store_dest(dptr);
                }
            }
            IntrinsicOp::Sha512rnds2256 => {
                // VEX.256 `vsha512rnds2 %xmm2, %ymm1, %ymm0`: dst ymm0 = CDGH in,
                // vvvv ymm1 = ABEF, rm xmm2 = W+K (16 bytes). %xmm2 is the scratch
                // for the 16-byte operand; `regalloc_helpers` withholds it from the
                // pool for this op, as it does for SHA256RNDS2.
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.avx_load_arg(&args[0]);
                    self.avx_load_arg_to(&args[1], "ymm1");
                    let wk = self.vex128_source(&args[2], "xmm2");
                    self.state
                        .emit_fmt(format_args!("    vsha512rnds2 {}, %ymm1, %ymm0", wk));
                    self.avx_store_dest(dptr);
                }
            }
            IntrinsicOp::Pmovmskb256 => {
                let src = self.ymm_source(&args[0], "ymm0");
                self.state
                    .emit_fmt(format_args!("    vpmovmskb %{}, %eax", src));
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }

            // --- Newly wired SSE2 ops (were scalar header loops) ---
            IntrinsicOp::Paddusb128
            | IntrinsicOp::Paddsb128
            | IntrinsicOp::Paddusw128
            | IntrinsicOp::Paddsw128
            | IntrinsicOp::Psubsw128
            | IntrinsicOp::Pandn128
            | IntrinsicOp::Pcmpeqw128
            | IntrinsicOp::Pcmpgtd128
            | IntrinsicOp::Pavgb128
            | IntrinsicOp::Pavgw128
            | IntrinsicOp::Pminsw128
            | IntrinsicOp::Pmaxsw128
            | IntrinsicOp::Pmulhuw128
            | IntrinsicOp::Paddq128
            | IntrinsicOp::Psubq128
            | IntrinsicOp::Punpckldq128
            | IntrinsicOp::Punpckhdq128
            | IntrinsicOp::Punpcklqdq128
            | IntrinsicOp::Punpckhqdq128
            | IntrinsicOp::Pminud128
            | IntrinsicOp::Pmaxud128
            | IntrinsicOp::Pminsd128
            | IntrinsicOp::Pmaxsd128
            | IntrinsicOp::Pminsb128
            | IntrinsicOp::Pmaxsb128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let inst = match op {
                        IntrinsicOp::Paddusb128 => "paddusb",
                        IntrinsicOp::Paddsb128 => "paddsb",
                        IntrinsicOp::Paddusw128 => "paddusw",
                        IntrinsicOp::Paddsw128 => "paddsw",
                        IntrinsicOp::Psubsw128 => "psubsw",
                        IntrinsicOp::Pandn128 => "pandn",
                        IntrinsicOp::Pcmpeqw128 => "pcmpeqw",
                        IntrinsicOp::Pcmpgtd128 => "pcmpgtd",
                        IntrinsicOp::Pavgb128 => "pavgb",
                        IntrinsicOp::Pavgw128 => "pavgw",
                        IntrinsicOp::Pminsw128 => "pminsw",
                        IntrinsicOp::Pmaxsw128 => "pmaxsw",
                        IntrinsicOp::Pmulhuw128 => "pmulhuw",
                        IntrinsicOp::Paddq128 => "paddq",
                        IntrinsicOp::Psubq128 => "psubq",
                        IntrinsicOp::Punpckldq128 => "punpckldq",
                        IntrinsicOp::Punpckhdq128 => "punpckhdq",
                        IntrinsicOp::Punpcklqdq128 => "punpcklqdq",
                        IntrinsicOp::Punpckhqdq128 => "punpckhqdq",
                        IntrinsicOp::Pminud128 => "pminud",
                        IntrinsicOp::Pmaxud128 => "pmaxud",
                        IntrinsicOp::Pminsd128 => "pminsd",
                        IntrinsicOp::Pmaxsd128 => "pmaxsd",
                        IntrinsicOp::Pminsb128 => "pminsb",
                        IntrinsicOp::Pmaxsb128 => "pmaxsb",
                        _ => unreachable!(),
                    };
                    self.emit_sse_binary_128(dptr, args, inst);
                }
            }
            IntrinsicOp::Setzero128 | IntrinsicOp::SetzeroPs128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    if self.remat_zero_allocas.contains(&dptr.0) {
                        return;
                    }
                    self.state.emit(
                        if matches!(op, IntrinsicOp::SetzeroPs128) || !self.isa.simd {
                            "    xorps %xmm0, %xmm0"
                        } else {
                            "    pxor %xmm0, %xmm0"
                        },
                    );
                    self.sse_store_dest(dptr, "xmm0");
                }
            }
            IntrinsicOp::Testz128 => {
                self.sse_load_arg(&args[0], "xmm0");
                self.sse_load_arg(&args[1], "xmm1");
                self.state.emit("    ptest %xmm1, %xmm0");
                self.state.emit("    sete %al");
                self.state.emit("    movzbl %al, %eax");
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }

            // --- Newly wired AVX/AVX2 ops ---
            IntrinsicOp::Pmulld256
            | IntrinsicOp::Psubd256
            | IntrinsicOp::Paddq256
            | IntrinsicOp::Psubq256
            | IntrinsicOp::Pandn256
            | IntrinsicOp::Pcmpeqd256
            | IntrinsicOp::Pcmpeqq256
            | IntrinsicOp::Pcmpgtd256
            | IntrinsicOp::Pcmpgtq256
            | IntrinsicOp::AddPs256
            | IntrinsicOp::SubPs256
            | IntrinsicOp::MulPs256
            | IntrinsicOp::AddPd256
            | IntrinsicOp::SubPd256
            | IntrinsicOp::MulPd256
            | IntrinsicOp::Punpcklbw256
            | IntrinsicOp::Punpckhbw256
            | IntrinsicOp::Punpcklwd256
            | IntrinsicOp::Punpckhwd256
            | IntrinsicOp::Punpckldq256
            | IntrinsicOp::Punpckhdq256
            | IntrinsicOp::Punpcklqdq256
            | IntrinsicOp::Punpckhqdq256
            | IntrinsicOp::Pmullw256
            | IntrinsicOp::Pmulhw256
            | IntrinsicOp::Pminsd256
            | IntrinsicOp::Pmaxsd256
            | IntrinsicOp::Pminsb256
            | IntrinsicOp::Pmaxsb256
            | IntrinsicOp::Pminud256
            | IntrinsicOp::Pmaxud256
            | IntrinsicOp::Packssdw256
            | IntrinsicOp::Packsswb256
            | IntrinsicOp::Packuswb256
            | IntrinsicOp::Phaddw256
            | IntrinsicOp::Phaddd256
            | IntrinsicOp::Phaddsw256
            | IntrinsicOp::Phsubw256
            | IntrinsicOp::Phsubd256
            | IntrinsicOp::Phsubsw256
            | IntrinsicOp::Pmuludq256
            | IntrinsicOp::AndPs256
            | IntrinsicOp::OrPs256
            | IntrinsicOp::XorPs256
            | IntrinsicOp::AndNotPs256
            | IntrinsicOp::AndPd256
            | IntrinsicOp::OrPd256
            | IntrinsicOp::XorPd256
            | IntrinsicOp::AndNotPd256 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let (inst, comm) = match op {
                        IntrinsicOp::AndPs256 => ("vandps", true),
                        IntrinsicOp::OrPs256 => ("vorps", true),
                        IntrinsicOp::XorPs256 => ("vxorps", true),
                        IntrinsicOp::AndNotPs256 => ("vandnps", false),
                        IntrinsicOp::AndPd256 => ("vandpd", true),
                        IntrinsicOp::OrPd256 => ("vorpd", true),
                        IntrinsicOp::XorPd256 => ("vxorpd", true),
                        IntrinsicOp::AndNotPd256 => ("vandnpd", false),
                        IntrinsicOp::Pmulld256 => ("vpmulld", true),
                        IntrinsicOp::Psubd256 => ("vpsubd", false),
                        IntrinsicOp::Paddq256 => ("vpaddq", true),
                        IntrinsicOp::Psubq256 => ("vpsubq", false),
                        IntrinsicOp::Pandn256 => ("vpandn", false),
                        IntrinsicOp::Pcmpeqd256 => ("vpcmpeqd", true),
                        IntrinsicOp::Pcmpeqq256 => ("vpcmpeqq", true),
                        IntrinsicOp::Pcmpgtd256 => ("vpcmpgtd", false),
                        IntrinsicOp::Pcmpgtq256 => ("vpcmpgtq", false),
                        IntrinsicOp::AddPs256 => ("vaddps", true),
                        IntrinsicOp::SubPs256 => ("vsubps", false),
                        IntrinsicOp::MulPs256 => ("vmulps", true),
                        IntrinsicOp::AddPd256 => ("vaddpd", true),
                        IntrinsicOp::SubPd256 => ("vsubpd", false),
                        IntrinsicOp::MulPd256 => ("vmulpd", true),
                        IntrinsicOp::Punpcklbw256 => ("vpunpcklbw", false),
                        IntrinsicOp::Punpckhbw256 => ("vpunpckhbw", false),
                        IntrinsicOp::Punpcklwd256 => ("vpunpcklwd", false),
                        IntrinsicOp::Punpckhwd256 => ("vpunpckhwd", false),
                        IntrinsicOp::Punpckldq256 => ("vpunpckldq", false),
                        IntrinsicOp::Punpckhdq256 => ("vpunpckhdq", false),
                        IntrinsicOp::Punpcklqdq256 => ("vpunpcklqdq", false),
                        IntrinsicOp::Punpckhqdq256 => ("vpunpckhqdq", false),
                        IntrinsicOp::Pmullw256 => ("vpmullw", true),
                        IntrinsicOp::Pmulhw256 => ("vpmulhw", true),
                        IntrinsicOp::Pminsd256 => ("vpminsd", true),
                        IntrinsicOp::Pmaxsd256 => ("vpmaxsd", true),
                        IntrinsicOp::Pminsb256 => ("vpminsb", true),
                        IntrinsicOp::Pmaxsb256 => ("vpmaxsb", true),
                        IntrinsicOp::Pminud256 => ("vpminud", true),
                        IntrinsicOp::Pmaxud256 => ("vpmaxud", true),
                        IntrinsicOp::Packssdw256 => ("vpackssdw", false),
                        IntrinsicOp::Packsswb256 => ("vpacksswb", false),
                        IntrinsicOp::Packuswb256 => ("vpackuswb", false),
                        IntrinsicOp::Phaddw256 => ("vphaddw", false),
                        IntrinsicOp::Phaddd256 => ("vphaddd", false),
                        IntrinsicOp::Phaddsw256 => ("vphaddsw", false),
                        IntrinsicOp::Phsubw256 => ("vphsubw", false),
                        IntrinsicOp::Phsubd256 => ("vphsubd", false),
                        IntrinsicOp::Phsubsw256 => ("vphsubsw", false),
                        IntrinsicOp::Pmuludq256 => ("vpmuludq", true),
                        _ => unreachable!(),
                    };
                    self.emit_avx_binary_256(dptr, args, inst, comm);
                }
            }
            IntrinsicOp::Setzero256 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    // VEX.128 integer XOR is AVX1 and clears the upper YMM half.
                    let xmm = self.xmm_target(dptr, "xmm0");
                    let ymm = self.ymm_target(dptr, "ymm0");
                    self.state
                        .emit_fmt(format_args!("    vpxor %{}, %{}, %{}", xmm, xmm, xmm));
                    self.avx_store_dest_from(dptr, ymm);
                }
            }
            IntrinsicOp::Extracti128 => {
                // Width-changing 256 -> 128 producer. `result_dest` accepts both
                // spellings; `sse_store_dest` writes the register-homed result
                // (`reg_assignments`) or its slot.
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let src = self.ymm_source(&args[0], "ymm0");
                    let dst = self.xmm_target(dptr, "xmm0");
                    let lane = self.operand_to_imm_i64(&args[1]) & 1;
                    self.state.emit_fmt(format_args!(
                        "    {} ${}, %{}, %{}",
                        if self.avx2_enabled {
                            "vextracti128"
                        } else {
                            "vextractf128"
                        },
                        lane,
                        src,
                        dst
                    ));
                    self.sse_store_dest(dptr, dst);
                }
            }
            IntrinsicOp::LoaduPs256 | IntrinsicOp::LoaduPd256 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let dst = self.ymm_target(dptr, "ymm0");
                    self.avx_load_arg_to(&args[0], dst);
                    self.avx_store_dest_from(dptr, dst);
                }
            }
            IntrinsicOp::StoreuPs256 | IntrinsicOp::StoreuPd256 => {
                if let Some(dptr) = dest_ptr {
                    let src = self.ymm_source(&args[0], "ymm0");
                    self.state.vec_live_regs.remove(&dptr.0);
                    if let Some(mem) = self.value_ptr_mem_operand(dptr.0) {
                        self.state
                            .emit_fmt(format_args!("    vmovdqu %{}, {}", src, mem));
                    } else {
                        self.value_to_reg(dptr, "rax");
                        self.state
                            .emit_fmt(format_args!("    vmovdqu %{}, (%rax)", src));
                    }
                    self.state.vec_last_store_reg = false;
                }
            }
            IntrinsicOp::Permute2x128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let (a, b) = self.ymm_sources_2(&args[0], &args[1]);
                    let dst = self.ymm_target(dptr, "ymm0");
                    let imm = self.operand_to_imm_i64(&args[2]);
                    self.state.emit_fmt(format_args!(
                        "    vperm2i128 ${}, %{}, %{}, %{}",
                        imm, b, a, dst
                    ));
                    self.avx_store_dest_from(dptr, dst);
                }
            }
            IntrinsicOp::Permute4x64 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let src = self.ymm_source(&args[0], "ymm0");
                    let dst = self.ymm_target(dptr, "ymm0");
                    let imm = self.operand_to_imm_i64(&args[1]);
                    self.state
                        .emit_fmt(format_args!("    vpermq ${}, %{}, %{}", imm, src, dst));
                    self.avx_store_dest_from(dptr, dst);
                }
            }
            // VPERMD: dest[i] = src[idx[i] & 7]. AT&T: vpermd %src, %idx, %dest
            // (Intel VPERMD dest, idx, src).
            IntrinsicOp::Permutevar8x32 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let (src, idx) = self.ymm_sources_2(&args[0], &args[1]);
                    let dst = self.ymm_target(dptr, "ymm0");
                    self.state
                        .emit_fmt(format_args!("    vpermd %{}, %{}, %{}", src, idx, dst));
                    self.avx_store_dest_from(dptr, dst);
                }
            }
            IntrinsicOp::Pshufd256 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let src = self.ymm_source(&args[0], "ymm0");
                    let dst = self.ymm_target(dptr, "ymm0");
                    let imm = self.operand_to_imm_i64(&args[1]);
                    self.state
                        .emit_fmt(format_args!("    vpshufd ${}, %{}, %{}", imm, src, dst));
                    self.avx_store_dest_from(dptr, dst);
                }
            }
            IntrinsicOp::Pslldqi256 | IntrinsicOp::Psrldqi256 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let src = self.ymm_source(&args[0], "ymm0");
                    let dst = self.ymm_target(dptr, "ymm0");
                    let imm = self.operand_to_imm_i64(&args[1]) & 0xff;
                    let inst = if matches!(op, IntrinsicOp::Pslldqi256) {
                        "vpslldq"
                    } else {
                        "vpsrldq"
                    };
                    self.state
                        .emit_fmt(format_args!("    {} ${}, %{}, %{}", inst, imm, src, dst));
                    self.avx_store_dest_from(dptr, dst);
                }
            }
            IntrinsicOp::Psllqi256
            | IntrinsicOp::Psrlqi256
            | IntrinsicOp::Psrawi256
            | IntrinsicOp::Psradi256 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let inst = match op {
                        IntrinsicOp::Psllqi256 => "vpsllq",
                        IntrinsicOp::Psrlqi256 => "vpsrlq",
                        IntrinsicOp::Psrawi256 => "vpsraw",
                        IntrinsicOp::Psradi256 => "vpsrad",
                        _ => unreachable!(),
                    };
                    self.emit_avx_packed_shift(dptr, args, inst);
                }
            }
            IntrinsicOp::Pmovzxbw256
            | IntrinsicOp::Pmovzxbd256
            | IntrinsicOp::Pmovzxwd256
            | IntrinsicOp::Pmovsxbw256
            | IntrinsicOp::Pmovsxbd256
            | IntrinsicOp::Pmovsxwd256 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let src = self.xmm_source(&args[0], "xmm0");
                    let dst = self.ymm_target(dptr, "ymm0");
                    let inst = match op {
                        IntrinsicOp::Pmovzxbw256 => "vpmovzxbw",
                        IntrinsicOp::Pmovzxbd256 => "vpmovzxbd",
                        IntrinsicOp::Pmovzxwd256 => "vpmovzxwd",
                        IntrinsicOp::Pmovsxbw256 => "vpmovsxbw",
                        IntrinsicOp::Pmovsxbd256 => "vpmovsxbd",
                        IntrinsicOp::Pmovsxwd256 => "vpmovsxwd",
                        _ => unreachable!(),
                    };
                    self.state
                        .emit_fmt(format_args!("    {} %{}, %{}", inst, src, dst));
                    self.avx_store_dest_from(dptr, dst);
                }
            }
            IntrinsicOp::Pabsd256 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let src = self.ymm_source(&args[0], "ymm0");
                    let dst = self.ymm_target(dptr, "ymm0");
                    self.state
                        .emit_fmt(format_args!("    vpabsd %{}, %{}", src, dst));
                    self.avx_store_dest_from(dptr, dst);
                }
            }

            // SSE2 element shift-by-immediate operations
            IntrinsicOp::Psllwi128
            | IntrinsicOp::Psrlwi128
            | IntrinsicOp::Psrawi128
            | IntrinsicOp::Psradi128
            | IntrinsicOp::Pslldi128
            | IntrinsicOp::Psrldi128 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let inst = match op {
                        IntrinsicOp::Psllwi128 => "psllw",
                        IntrinsicOp::Psrlwi128 => "psrlw",
                        IntrinsicOp::Psrawi128 => "psraw",
                        IntrinsicOp::Psradi128 => "psrad",
                        IntrinsicOp::Pslldi128 => "pslld",
                        IntrinsicOp::Psrldi128 => "psrld",
                        _ => unreachable!("unexpected SSE element shift op: {:?}", op),
                    };
                    self.emit_sse_unary_imm_128(dptr, args, inst);
                }
            }

            // --- SSE2 set/insert/extract/convert ---
            IntrinsicOp::SetEpi16 => {
                // Broadcast 16-bit value to all 8 lanes
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.operand_to_reg(&args[0], "rax");
                    self.state.emit("    movd %eax, %xmm0");
                    self.state.emit("    punpcklwd %xmm0, %xmm0");
                    self.state.emit("    pshufd $0, %xmm0, %xmm0");
                    self.sse_store_dest(dptr, "xmm0");
                }
            }
            IntrinsicOp::Pinsrw128
            | IntrinsicOp::Pinsrd128
            | IntrinsicOp::Pinsrb128
            | IntrinsicOp::Pinsrq128 => {
                // Insert scalar at lane: pinsrX $imm, %ecx, %xmm0
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    let (inst, reg) = match op {
                        IntrinsicOp::Pinsrw128 => ("pinsrw", "ecx"),
                        IntrinsicOp::Pinsrd128 => ("pinsrd", "ecx"),
                        IntrinsicOp::Pinsrb128 => ("pinsrb", "ecx"),
                        IntrinsicOp::Pinsrq128 => ("pinsrq", "rcx"),
                        _ => unreachable!(),
                    };
                    self.sse_load_arg(&args[0], "xmm0");
                    self.operand_to_reg(&args[1], "rcx");
                    let imm = self.operand_to_imm_i64(&args[2]);
                    self.state
                        .emit_fmt(format_args!("    {} ${}, %{}, %xmm0", inst, imm, reg));
                    self.sse_store_dest(dptr, "xmm0");
                }
            }
            IntrinsicOp::Pextrw128
            | IntrinsicOp::Pextrd128
            | IntrinsicOp::Pextrb128
            | IntrinsicOp::Pextrq128 => {
                // Extract scalar at lane: pextrX $imm, %xmm0, %eax/%rax
                let (inst, reg) = match op {
                    IntrinsicOp::Pextrw128 => ("pextrw", "eax"),
                    IntrinsicOp::Pextrd128 => ("pextrd", "eax"),
                    IntrinsicOp::Pextrb128 => ("pextrb", "eax"),
                    IntrinsicOp::Pextrq128 => ("pextrq", "rax"),
                    _ => unreachable!(),
                };
                self.sse_load_arg(&args[0], "xmm0");
                let imm = self.operand_to_imm_i64(&args[1]);
                self.state
                    .emit_fmt(format_args!("    {} ${}, %xmm0, %{}", inst, imm, reg));
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::Storeldi128 => {
                // Store low 64 bits to memory (MOVQ)
                if let Some(ptr) = dest_ptr {
                    if let Some(mem) = self.vec_arg_mem(&args[0]) {
                        self.state
                            .emit_fmt(format_args!("    movdqu {}, %xmm0", mem));
                    } else {
                        self.sse_load_arg(&args[0], "xmm0");
                    }
                    if let Some(mem) = self.value_ptr_mem_operand(ptr.0) {
                        self.state.emit_fmt(format_args!("    movq %xmm0, {}", mem));
                    } else {
                        self.value_to_reg(ptr, "rax");
                        self.state.emit("    movq %xmm0, (%rax)");
                    }
                    self.state.sse_last_store_reg = false;
                }
            }
            IntrinsicOp::Cvtsi128Si32 => {
                // Extract low 32-bit integer (MOVD)
                self.sse_load_arg(&args[0], "xmm0");
                self.state.emit("    movd %xmm0, %eax");
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::Cvtsi32Si128 => {
                // Convert int to __m128i (MOVD, zero-extends upper bits)
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.operand_to_reg(&args[0], "rax");
                    self.state.emit("    movd %eax, %xmm0");
                    self.sse_store_dest(dptr, "xmm0");
                }
            }
            IntrinsicOp::Cvtsi128Si64 => {
                // Extract low 64-bit integer (MOVQ)
                self.sse_load_arg(&args[0], "xmm0");
                self.state.emit("    movq %xmm0, %rax");
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            // 64-bit rounding conversions: `_mm_cvtsd_si64` / `_mm_cvtss_si64`.
            // `cvtsd2si`/`cvtss2si` honour MXCSR.RC; the 64-bit destination is
            // what makes the full range expressible in one instruction.
            IntrinsicOp::Cvtsd2Si64 | IntrinsicOp::Cvtss2Si64 => {
                let inst = if matches!(op, IntrinsicOp::Cvtsd2Si64) {
                    "cvtsd2si"
                } else {
                    "cvtss2si"
                };
                self.sse_load_arg(&args[0], "xmm0");
                self.state
                    .emit_fmt(format_args!("    {} %xmm0, %rax", inst));
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::Pshuflw128 | IntrinsicOp::Pshufhw128 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::Pshuflw128 => "pshuflw",
                        IntrinsicOp::Pshufhw128 => "pshufhw",
                        _ => unreachable!("unexpected SSE shuffle op: {:?}", op),
                    };
                    self.emit_sse_shuffle_imm_128(dptr, args, inst);
                } else if dest.is_some() {
                    panic!(
                        "x86 emit_intrinsic: {op:?} produces a value (dest) but only the dest_ptr form is supported here"
                    );
                }
            }
            IntrinsicOp::FmaF64x2 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // dest_ptr[0..2] += broadcast(args[0]) * args[1][0..2]
                // args[0] = A pointer (scalar F64, broadcast to both lanes)
                // args[1] = B pointer (2×F64)
                // dest_ptr = C pointer (read+write, 2×F64)
                if let Some(c_ptr) = dest_ptr {
                    // Use the register allocator's assignments when available
                    // (mirrors FmaF64x4). The old operand_to_reg/value_to_reg
                    // path consulted the transient value cache, which conflated
                    // B and C GEPs sharing an offset but not a base, so C was
                    // loaded and stored through B's address (SSE2 matmul
                    // miscompile: every FMA wrote the B array).
                    let a_name = if let Some(r) = self.operand_reg(&args[0]) {
                        super::emit::phys_reg_name(r)
                    } else {
                        self.operand_to_reg(&args[0], "rcx");
                        "rcx"
                    };
                    let b_name = if let Some(r) = self.operand_reg(&args[1]) {
                        super::emit::phys_reg_name(r)
                    } else {
                        self.operand_to_reg(&args[1], "rdx");
                        "rdx"
                    };
                    let c_name = if let Some(r) = self.dest_reg(c_ptr) {
                        super::emit::phys_reg_name(r)
                    } else {
                        self.value_to_reg(c_ptr, "rax");
                        "rax"
                    };

                    // FMA3: load C, fused multiply-add with B, store back.
                    //
                    // Every move here uses the VEX encoding even though the
                    // 128-bit legacy forms are the same length. vfmadd231pd is
                    // VEX-only, so a legacy movsd/unpcklpd/movupd next to it
                    // would straddle the two domains; and this kernel runs
                    // inside loops that elsewhere emit 256-bit ymm code, where
                    // a dirty upper half turns each legacy instruction into an
                    // AVX->SSE state transition (~70 cycles on Intel). VEX-128
                    // zeroes the upper bits by definition, so no transition can
                    // occur. See scripts/check_avx_sse_transitions.py.
                    let b_a16 = self.ptr_is_aligned16(&args[1], 0);
                    let c_a16 = self.ptr_is_aligned16(&Operand::Value(*c_ptr), 0);
                    if self.isa.fma {
                        let c_mov = if c_a16 { "vmovapd" } else { "vmovupd" };
                        self.state
                            .emit_fmt(format_args!("    vmovsd (%{}), %xmm1", a_name)); // xmm1 = A scalar
                        self.state.emit("    vunpcklpd %xmm1, %xmm1, %xmm1"); // xmm1 = {A, A}
                        self.state
                            .emit_fmt(format_args!("    {} (%{}), %xmm0", c_mov, c_name)); // xmm0 = {C[j], C[j+1]}
                        self.state
                            .emit_fmt(format_args!("    vfmadd231pd (%{}), %xmm1, %xmm0", b_name));
                        self.state
                            .emit_fmt(format_args!("    {} %xmm0, (%{})", c_mov, c_name)); // store back
                    } else {
                        // Legacy SSE2 (`-mno-avx` / `-march=x86-64`): separate
                        // mulpd + addpd (two roundings, i.e. exactly the
                        // scalar semantics under the default
                        // -ffp-contract=off).  Aligned operands use movapd /
                        // direct `addpd m128`; unaligned fall back to movupd.
                        let b_mov = if b_a16 { "movapd" } else { "movupd" };
                        let c_mov = if c_a16 { "movapd" } else { "movupd" };
                        self.state
                            .emit_fmt(format_args!("    movsd (%{}), %xmm1", a_name));
                        self.state.emit("    unpcklpd %xmm1, %xmm1");
                        self.state
                            .emit_fmt(format_args!("    {} (%{}), %xmm0", b_mov, b_name));
                        self.state.emit("    mulpd %xmm1, %xmm0");
                        if c_a16 {
                            self.state
                                .emit_fmt(format_args!("    addpd (%{}), %xmm0", c_name));
                        } else {
                            self.state
                                .emit_fmt(format_args!("    movupd (%{}), %xmm1", c_name));
                            self.state.emit("    addpd %xmm1, %xmm0");
                        }
                        self.state
                            .emit_fmt(format_args!("    {} %xmm0, (%{})", c_mov, c_name));
                    }

                    self.state.reg_cache.invalidate_all();
                }
            }
            IntrinsicOp::FmaF64x2Hoisted | IntrinsicOp::MulAddF64x2Hoisted => {
                // Two-wide hoisted FMA group: C[0..4] += broadcast * B[0..4].
                // Primarily emitted by the AArch64 two-wide vectorizer (two
                // NEON fmla per group); reachable on x86 via LCCC_FORCE_SSE2.
                // This was a silent no-op stub here — the program only stayed
                // correct because the (then-buggy) remainder computation
                // restarted at element 0 and redid ALL the work scalar. With
                // the remainder start fixed (IV*4 for the group scheme) a
                // no-op body would silently drop the whole accumulation, so
                // emit the real thing: one 4-lane FMA via ymm, semantically
                // identical to the AArch64 pair of fmla v.2d.
                // args[0] = B pointer, dest_ptr = C pointer; the broadcast
                // factor is already in ymm1 (BroadcastLoadF64).
                //
                // `MulAddF64x2Hoisted` is the same group with the two
                // roundings kept separate, so it never takes the fused branch:
                // it is what the baseline (SSE2, no FMA3) and
                // `-ffp-contract=off` matmul lowering emits.
                let fused = *op == IntrinsicOp::FmaF64x2Hoisted && self.isa.fma && self.isa.ymm;
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                if let Some(c_ptr) = dest_ptr {
                    // Prefer the register allocator's assignments (same
                    // value-cache conflation hazard as FmaF64x2 above: B and
                    // C GEPs share the offset value but not the base).
                    let b_name = if let Some(r) = self.operand_reg(&args[0]) {
                        super::emit::phys_reg_name(r)
                    } else {
                        self.operand_to_reg(&args[0], "rdx");
                        "rdx"
                    };
                    let c_name = if let Some(r) = self.dest_reg(c_ptr) {
                        super::emit::phys_reg_name(r)
                    } else {
                        self.value_to_reg(c_ptr, "rax");
                        "rax"
                    };
                    let b_a16 = self.ptr_is_aligned16(&args[0], 0);
                    let c_a16 = self.ptr_is_aligned16(&Operand::Value(*c_ptr), 0);
                    if fused {
                        self.state
                            .emit_fmt(format_args!("    vmovupd (%{}), %ymm0", c_name));
                        self.state
                            .emit_fmt(format_args!("    vfmadd231pd (%{}), %ymm1, %ymm0", b_name));
                        self.state
                            .emit_fmt(format_args!("    vmovupd %ymm0, (%{})", c_name));
                    } else {
                        // Two-rounding form: two 2-lane mul+add pairs per
                        // group.  The broadcast factor {A, A} lives in the
                        // low half of %xmm1 (BroadcastLoadF64) and must
                        // survive both halves and every iteration.
                        if self.isa.avx {
                            let c_mov = if c_a16 { "vmovapd" } else { "vmovupd" };
                            for half in [0u32, 16] {
                                self.state.emit_fmt(format_args!(
                                    "    vmulpd {}(%{}), %xmm1, %xmm0",
                                    half, b_name
                                ));
                                self.state.emit_fmt(format_args!(
                                    "    vaddpd {}(%{}), %xmm0, %xmm0",
                                    half, c_name
                                ));
                                self.state.emit_fmt(format_args!(
                                    "    {} %xmm0, {}(%{})",
                                    c_mov, half, c_name
                                ));
                            }
                        } else {
                            let b_mov = if b_a16 { "movapd" } else { "movupd" };
                            let c_mov = if c_a16 { "movapd" } else { "movupd" };
                            for half in [0u32, 16] {
                                self.state.emit_fmt(format_args!(
                                    "    {} {}(%{}), %xmm0",
                                    b_mov, half, b_name
                                ));
                                self.state.emit("    mulpd %xmm1, %xmm0");
                                if c_a16 {
                                    self.state.emit_fmt(format_args!(
                                        "    addpd {}(%{}), %xmm0",
                                        half, c_name
                                    ));
                                } else {
                                    self.state.emit_fmt(format_args!(
                                        "    movupd {}(%{}), %xmm2",
                                        half, c_name
                                    ));
                                    self.state.emit("    addpd %xmm2, %xmm0");
                                }
                                self.state.emit_fmt(format_args!(
                                    "    {} %xmm0, {}(%{})",
                                    c_mov, half, c_name
                                ));
                            }
                        }
                    }
                    self.state.reg_cache.invalidate_all();
                }
            }
            IntrinsicOp::FmaF64x4 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // dest_ptr[0..4] += broadcast(args[0]) * args[1][0..4]
                // args[0] = A pointer (scalar F64, broadcast to all 4 lanes)
                // args[1] = B pointer (4×F64)
                // dest_ptr = C pointer (read+write, 4×F64)
                if let Some(c_ptr) = dest_ptr {
                    // Try SIB addressing: if B and C pointers come from GEPs
                    // with the same offset value, use (%base, %offset) directly.
                    let b_val = match &args[1] {
                        Operand::Value(v) => Some(v.0),
                        _ => None,
                    };
                    let c_val = c_ptr.0;

                    let b_gep = b_val.and_then(|bv| self.find_gep_base_offset(bv));
                    let c_gep = self.find_gep_base_offset(c_val);

                    // SIB disabled: GEP leaq optimization handles the address
                    // computation more reliably (no value ID matching needed).
                    let use_sib = false;
                    let _ = (&b_gep, &c_gep);

                    if use_sib {
                        let (c_base, offset) = c_gep.unwrap();
                        let (b_base, _) = b_gep.unwrap();

                        // Load order matters: load byte offset and B base first
                        // (these don't use rax as intermediate), then load C base
                        // and A ptr last (these may clobber rax).
                        // Final register assignment:
                        //   rsi = byte offset, rdx = B base, rax = C base, rcx = A ptr
                        self.value_to_reg(&Value(offset), "rsi");
                        self.value_to_reg(&Value(b_base), "rdx");
                        self.value_to_reg(&Value(c_base), "rax");
                        self.operand_to_reg(&args[0], "rcx");

                        self.state.emit("    vmovsd (%rcx), %xmm1");
                        self.state.emit("    vbroadcastsd %xmm1, %ymm1");
                        self.state.emit("    vmovupd (%rax,%rsi), %ymm0");
                        self.state.emit("    vfmadd231pd (%rdx,%rsi), %ymm1, %ymm0");
                        self.state.emit("    vmovupd %ymm0, (%rax,%rsi)");
                    } else {
                        // Use register-allocated pointers directly when available.
                        // This avoids unnecessary movq copies (e.g., movq %rbx, %rcx)
                        // when the pointer is already in a callee-saved register.
                        let a_name = if let Some(r) = self.operand_reg(&args[0]) {
                            super::emit::phys_reg_name(r)
                        } else {
                            self.operand_to_reg(&args[0], "rcx");
                            "rcx"
                        };
                        let b_name = if let Some(r) = self.operand_reg(&args[1]) {
                            super::emit::phys_reg_name(r)
                        } else {
                            self.operand_to_reg(&args[1], "rdx");
                            "rdx"
                        };
                        let c_name = if let Some(r) = self.dest_reg(c_ptr) {
                            super::emit::phys_reg_name(r)
                        } else {
                            self.value_to_reg(c_ptr, "rax");
                            "rax"
                        };

                        self.state
                            .emit_fmt(format_args!("    vmovsd (%{}), %xmm1", a_name));
                        self.state.emit("    vbroadcastsd %xmm1, %ymm1");
                        self.state
                            .emit_fmt(format_args!("    vmovupd (%{}), %ymm0", c_name));
                        self.state
                            .emit_fmt(format_args!("    vfmadd231pd (%{}), %ymm1, %ymm0", b_name));
                        self.state
                            .emit_fmt(format_args!("    vmovupd %ymm0, (%{})", c_name));
                    }

                    self.state.reg_cache.invalidate_all();
                }
            }
            IntrinsicOp::FmaF64x4Hoisted => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // Like FmaF64x4, but A[i][k] broadcast already in ymm1.
                // args[0] = B pointer (4×F64)
                // dest_ptr = C pointer (read+write, 4×F64)
                if let Some(c_ptr) = dest_ptr {
                    self.operand_to_reg(&args[0], "rdx"); // B ptr → %rdx
                    self.value_to_reg(c_ptr, "rax"); // C ptr → %rax

                    self.state.emit("    vmovupd (%rax), %ymm0"); // Load C[j..j+3]
                    self.state.emit("    vfmadd231pd (%rdx), %ymm1, %ymm0"); // ymm0 = ymm1*B + ymm0
                    self.state.emit("    vmovupd %ymm0, (%rax)"); // Store C[j..j+3]
                }
            }
            IntrinsicOp::BroadcastLoadF64 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // Load scalar F64 from pointer and broadcast it: four lanes
                // of ymm1 when the target has 256-bit vectors, {A, A} in
                // xmm1 otherwise.  Placed before the vectorized j-loop.
                //
                // The width is chosen from the register file, NOT from FMA3.
                // `vbroadcastsd %xmm1, %ymm1` (register source, AVX2, emitted
                // only under `isa.ymm`) needs no FMA unit, while the 128-bit
                // `unpcklpd` form only
                // ever fills two lanes.  Gating the wide form on `isa.fma`
                // made every non-FMA 256-bit consumer -- `-mno-fma`, and
                // `-ffp-contract=off`, which takes the unfused
                // `MulAddF64x4HoistedSIB` path -- multiply by whatever the
                // upper half happened to hold (measured: zero, so half of
                // every group was silently left unaccumulated; the LCCC
                // matmul oracle at `-march=x86-64-v3 -mno-fma` lost every
                // second pair of columns).  The 128-bit consumers read the
                // low half, which both forms fill with the same {A, A}.
                self.operand_to_reg(&args[0], "rcx");
                if self.isa.ymm {
                    self.state.emit("    vmovsd (%rcx), %xmm1");
                    self.state.emit("    vbroadcastsd %xmm1, %ymm1");
                } else {
                    self.state.emit("    movsd (%rcx), %xmm1");
                    self.state.emit("    unpcklpd %xmm1, %xmm1");
                }
            }
            IntrinsicOp::FmaF64x4SIB => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // FMA with SIB addressing: C[base+off] += broadcast(A) * B[base+off]
                // args[0] = A pointer (scalar F64)
                // args[1] = C base pointer
                // args[2] = B base pointer
                // args[3] = byte offset (j-loop IV)
                //
                // Uses SIB addressing: (%base, %offset) instead of computing
                // the full address. This eliminates ~5 address computation
                // instructions from the inner loop.
                self.operand_to_reg(&args[0], "rcx"); // A ptr → %rcx
                self.operand_to_reg(&args[1], "rax"); // C base → %rax
                self.operand_to_reg(&args[2], "rdx"); // B base → %rdx
                self.operand_to_reg(&args[3], "rsi"); // byte offset → %rsi

                // Load A, broadcast
                self.state.emit("    vmovsd (%rcx), %xmm1");
                self.state.emit("    vbroadcastsd %xmm1, %ymm1");

                // FMA with SIB addressing
                self.state.emit("    vmovupd (%rax,%rsi), %ymm0"); // Load C[j..j+3]
                self.state.emit("    vfmadd231pd (%rdx,%rsi), %ymm1, %ymm0"); // ymm0 = A*B + C
                self.state.emit("    vmovupd %ymm0, (%rax,%rsi)"); // Store C[j..j+3]

                self.state.reg_cache.invalidate_all();
            }
            IntrinsicOp::FmaF64x4HoistedSIB | IntrinsicOp::MulAddF64x4HoistedSIB => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // Optimal quad-FMA: SIB + hoisted broadcast.
                // args[0] = C base pointer (row base, loop-invariant)
                // args[1] = B base pointer (row base, loop-invariant)
                // args[2] = byte offset (j*8, shared across 4 chunks)
                // args[3] = optional displacement (0,32,64,96) as const
                //           If present, emits disp(%base,%off) without extra leaq.
                //           If absent, falls back to 3-arg form where offset
                //           may itself be Add(base, disp) — we fold that too.
                //
                // Result per iteration (godlike):
                //   movslq %r12d, %r10
                //   vmovupd (%rbx,%r10), %ymm0 / vfmadd (%r14,%r10), %ymm1, %ymm0 / vmovupd %ymm0, (%rbx,%r10)
                //   vmovupd 32(%rbx,%r10), %ymm0 / vfmadd 32(%r14,%r10), %ymm1, %ymm0 / ...
                //   vmovupd 64(%rbx,%r10), %ymm0 / ...
                //   vmovupd 96(%rbx,%r10), %ymm0 / ...
                // Total: 1 movslq + 12 FMA + loop control = ~15 insns vs GCC 25 total func.

                // Address canonicalization belongs before allocation. Peeling
                // an Add here creates hidden uses of possibly dead/reused
                // homes and also loses narrow-add wrap semantics. The IR
                // vecaddr pass encodes safe I64/U64 additions as args[3].
                let mut disp = Self::vec_disp_arg(args, 3);
                let off_operand = args[2];

                // Intrinsic-scratch pool (the caller-saved GP registers
                // the emitter may clobber around intrinsics; see the
                // FmaF64x4 scratch contract above). A reload fallback must
                // never land on a register already holding one of this
                // instruction's own operands: the C row base homed in %rsi
                // while a spilled j-offset reloaded into the fixed %rsi
                // scratch emitted `vmovupd (%rsi,%rsi)` — address 2*offset —
                // and miscompiled remainder-shaped FMA loops (segfault at
                // 2*j). Probe every operand's home up front so each reload
                // avoids all of them, not just the names resolved earlier.
                let c_home = self.operand_reg(&args[0]).map(super::emit::phys_reg_name);
                let b_home = self.operand_reg(&args[1]).map(super::emit::phys_reg_name);
                let off_home = self
                    .operand_reg(&off_operand)
                    .map(super::emit::phys_reg_name);
                let homes = [c_home, b_home, off_home];
                let pool = ["rax", "rcx", "rdx", "rsi", "rdi"];
                let home_taken = |r: &str| homes.iter().any(|h| *h == Some(r));
                let c_name = match c_home {
                    Some(name) => name,
                    None => {
                        let r = pool
                            .iter()
                            .find(|r| !home_taken(r))
                            .copied()
                            .expect("five-reg scratch pool, at most two operand homes");
                        self.operand_to_reg(&args[0], r);
                        r
                    }
                };
                let b_name = match b_home {
                    Some(name) => name,
                    None => {
                        let r = pool
                            .iter()
                            .find(|r| !home_taken(r) && **r != c_name)
                            .copied()
                            .expect("five-reg scratch pool, at most two operand homes");
                        self.operand_to_reg(&args[1], r);
                        r
                    }
                };
                let mut off_name = match off_home {
                    Some(name) => name,
                    None => {
                        let r = pool
                            .iter()
                            .find(|r| !home_taken(r) && **r != c_name && **r != b_name)
                            .copied()
                            .expect("five-reg scratch pool, at most two operand homes");
                        self.operand_to_reg(&off_operand, r);
                        r
                    }
                };

                if i32::try_from(disp).is_err() {
                    // Share a normalized index across both streams and the
                    // store, without mutating any allocated operand home.
                    let scratch = pool
                        .iter()
                        .copied()
                        .find(|r| !home_taken(r) && *r != c_name && *r != b_name && *r != off_name)
                        .expect("five scratch registers, at most three live address operands");
                    self.state
                        .emit_fmt(format_args!("    movabsq ${}, %{}", disp, scratch));
                    self.state.emit_fmt(format_args!(
                        "    leaq (%{},%{}), %{}",
                        off_name, scratch, scratch
                    ));
                    off_name = scratch;
                    disp = 0;
                }

                // The unfused sibling preserves C + (A * B), including the
                // two rounding steps. xmm2 is quarantined by regalloc_helpers;
                // ymm1 remains the loop-invariant broadcast in both modes.
                let c_mem = if disp == 0 {
                    format!("(%{},%{})", c_name, off_name)
                } else {
                    format!("{}(%{},%{})", disp, c_name, off_name)
                };
                let b_mem = if disp == 0 {
                    format!("(%{},%{})", b_name, off_name)
                } else {
                    format!("{}(%{},%{})", disp, b_name, off_name)
                };
                self.state
                    .emit_fmt(format_args!("    vmovupd {}, %ymm0", c_mem));
                if *op == IntrinsicOp::FmaF64x4HoistedSIB {
                    self.state
                        .emit_fmt(format_args!("    vfmadd231pd {}, %ymm1, %ymm0", b_mem));
                } else {
                    self.state
                        .emit_fmt(format_args!("    vmulpd {}, %ymm1, %ymm2", b_mem));
                    self.state.emit("    vaddpd %ymm2, %ymm0, %ymm0");
                }
                self.state
                    .emit_fmt(format_args!("    vmovupd %ymm0, {}", c_mem));

                self.state.reg_cache.invalidate_all();
            }

            // --- Vector loads for reduction patterns ---
            IntrinsicOp::LoadF64x4 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // Load 4 packed doubles: vmovupd (%base + %offset), %ymm0
                if let Some(dptr) = dest_ptr {
                    self.value_to_reg(dptr, "rdx"); // Load dest FIRST into %rdx
                    self.operand_to_reg(&args[0], "rax"); // base pointer
                    self.operand_to_reg(&args[1], "rcx"); // byte offset
                    self.state.emit("    vmovupd (%rax,%rcx), %ymm0");
                    self.state.emit("    vmovupd %ymm0, (%rdx)"); // Store to %rdx
                } else if dest.is_some() {
                    panic!(
                        "x86 emit_intrinsic: {op:?} produces a value (dest) but only the dest_ptr form is supported here"
                    );
                }
            }
            IntrinsicOp::LoadF64x2 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // Load 2 packed doubles: movupd (%base + %offset), %xmm0
                if let Some(dptr) = dest_ptr {
                    self.value_to_reg(dptr, "rdx"); // Load dest FIRST into %rdx
                    self.operand_to_reg(&args[0], "rax");
                    self.operand_to_reg(&args[1], "rcx");
                    self.state.emit("    movupd (%rax,%rcx), %xmm0");
                    self.state.emit("    movupd %xmm0, (%rdx)"); // Store to %rdx
                } else if dest.is_some() {
                    panic!(
                        "x86 emit_intrinsic: {op:?} produces a value (dest) but only the dest_ptr form is supported here"
                    );
                }
            }
            IntrinsicOp::LoadI32x8 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // Load 8 packed ints: vmovdqu (%base + %offset), %ymm0
                if let Some(dptr) = dest_ptr {
                    self.value_to_reg(dptr, "rdx"); // Load dest FIRST into %rdx
                    self.operand_to_reg(&args[0], "rax");
                    self.operand_to_reg(&args[1], "rcx");
                    self.state.emit("    vmovdqu (%rax,%rcx), %ymm0");
                    self.state.emit("    vmovdqu %ymm0, (%rdx)"); // Store to %rdx
                } else if dest.is_some() {
                    panic!(
                        "x86 emit_intrinsic: {op:?} produces a value (dest) but only the dest_ptr form is supported here"
                    );
                }
            }
            IntrinsicOp::LoadI32x4 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // Load 4 packed ints: movdqu (%base + %offset), %xmm0
                if let Some(dptr) = dest_ptr {
                    self.value_to_reg(dptr, "rdx"); // Load dest FIRST into %rdx
                    self.operand_to_reg(&args[0], "rax");
                    self.operand_to_reg(&args[1], "rcx");
                    self.state.emit("    movdqu (%rax,%rcx), %xmm0");
                    self.state.emit("    movdqu %xmm0, (%rdx)"); // Store to %rdx
                } else if dest.is_some() {
                    panic!(
                        "x86 emit_intrinsic: {op:?} produces a value (dest) but only the dest_ptr form is supported here"
                    );
                }
            }

            // --- Vector arithmetic ---
            IntrinsicOp::AddF64x4 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.emit_avx_binary_256(dptr, args, "vaddpd", true);
                }
            }
            IntrinsicOp::AddF64x2 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.emit_sse_binary_128(dptr, args, "addpd");
                }
            }
            IntrinsicOp::MulF64x4 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.emit_avx_binary_256(dptr, args, "vmulpd", true);
                }
            }
            IntrinsicOp::MulF64x2 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.emit_sse_binary_128(dptr, args, "mulpd");
                }
            }
            IntrinsicOp::AddI32x8 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.emit_avx_binary_256(dptr, args, "vpaddd", true);
                }
            }
            IntrinsicOp::AddI32x4 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.emit_sse_binary_128(dptr, args, "paddd");
                }
            }

            // --- Horizontal reduction ---
            IntrinsicOp::HorizontalAddF64x4 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // Reduce 4×F64 → 1×F64
                self.operand_to_reg(&args[0], "rax");
                self.state.emit("    vmovupd (%rax), %ymm0"); // Load 4 doubles
                self.state.emit("    vextractf128 $1, %ymm0, %xmm1"); // Extract upper 128 bits
                self.state.emit("    vaddpd %xmm1, %xmm0, %xmm0"); // Add upper + lower (4→2)
                self.state.emit("    vunpckhpd %xmm0, %xmm0, %xmm1"); // Shuffle element 1 to position 0
                self.state.emit("    vaddsd %xmm1, %xmm0, %xmm0"); // Final scalar add (2→1)
                // Keep the scalar result in the SSE domain: an XMM-homed
                // destination receives `movapd %xmm0, %xmmN`, a stack-slot
                // destination a direct `movsd`, never a GPR round trip.
                if let Some(d) = dest {
                    self.store_xmm_to(d, "xmm0", IrType::F64);
                }
            }
            IntrinsicOp::HorizontalAddF64x2 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // Reduce 2×F64 → 1×F64
                self.operand_to_reg(&args[0], "rax");
                self.state.emit("    movupd (%rax), %xmm0"); // Load {lo, hi}
                self.state.emit("    movapd %xmm0, %xmm1"); // copy
                self.state.emit("    unpckhpd %xmm0, %xmm1"); // xmm1 = {hi, hi}
                self.state.emit("    addsd %xmm1, %xmm0"); // xmm0.lo = lo + hi
                if let Some(d) = dest {
                    self.store_xmm_to(d, "xmm0", IrType::F64);
                }
            }
            IntrinsicOp::HorizontalAddI32x8 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // Reduce 8×I32 → 1×I32
                self.operand_to_reg(&args[0], "rax");
                self.state.emit("    vmovdqu (%rax), %ymm0"); // Load 8 ints
                self.state.emit_fmt(format_args!(
                    "    {} $1, %ymm0, %xmm1",
                    crate::backend::x86_common::vextract128_name(self.avx2_enabled)
                )); // Extract upper 128 (8→4)
                self.state.emit("    vpaddd %xmm1, %xmm0, %xmm0"); // Add halves (8→4)
                self.state.emit("    vpsrldq $8, %xmm0, %xmm1"); // Shift 8 bytes (4→2)
                self.state.emit("    vpaddd %xmm1, %xmm0, %xmm0"); // Add (4→2)
                self.state.emit("    vpsrldq $4, %xmm0, %xmm1"); // Shift 4 bytes (2→1)
                self.state.emit("    vpaddd %xmm1, %xmm0, %xmm0"); // Add (2→1)
                self.state.emit("    vmovd %xmm0, %eax"); // Extract to GPR
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::HorizontalAddI32x4 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // Reduce 4×I32 → 1×I32
                self.operand_to_reg(&args[0], "rax");
                self.state.emit("    movdqu (%rax), %xmm0"); // Load 4 ints
                self.state.emit("    movdqa %xmm0, %xmm1"); // copy
                self.state.emit("    psrldq $8, %xmm1"); // xmm1 = {0,0,a,b}
                self.state.emit("    paddd %xmm1, %xmm0"); // Add (4→2)
                self.state.emit("    movdqa %xmm0, %xmm1"); // copy
                self.state.emit("    psrldq $4, %xmm1"); // xmm1 = {0,a,b,a+c}
                self.state.emit("    paddd %xmm1, %xmm0"); // Add (2→1)
                self.state.emit("    movd %xmm0, %eax"); // Extract to GPR
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }

            // --- Register-based vector operations (SSA-friendly) ---
            IntrinsicOp::VecLoadF64x4 => {
                // %dest_vec = load_vector(base_ptr, offset) - AVX2 4×F64.
                // Store through avx_store_dest so a single-use result can be
                // deferred and folded by the next VecAdd/VecMul. Reuse
                // register-allocated base/offset GPRs (reduction hot loops).
                // An optional third argument is a stencil-tap displacement.
                // An XMM-homed destination loads directly into its home.
                let disp = Self::vec_disp_arg(args, 2);
                let mem = self.vec_mem_operand(&args[0], &args[1], disp);
                let mut loaded_home = false;
                if let Some(d) = dest {
                    if let Some(&reg) = self.reg_assignments.get(&d.0) {
                        if is_xmm_reg(reg) {
                            let name = phys_reg_name_256(reg);
                            self.state
                                .emit_fmt(format_args!("    vmovupd {}, %{}", mem, name));
                            self.state.vector_values.insert(d.0);
                            self.state.vec_claim_live_reg(d.0, name);
                            self.state.vec_last_store_val = Some(d.0);
                            self.state.vec_last_store_reg = true;
                            self.state.vec_last_store_reg_name = Some(name);
                            loaded_home = true;
                        }
                    }
                }
                if !loaded_home {
                    // A deferred result may still sit in %ymm0 (the defer
                    // analysis lets VLFOLD-elided loads be crossed; when the
                    // elision bails at emit time this load must not clobber
                    // the pending value): commit it first.
                    self.flush_pending_vec_store_impl();
                    self.state
                        .emit_fmt(format_args!("    vmovupd {}, %ymm0", mem));
                }
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    if !loaded_home {
                        self.avx_store_dest(d);
                    }
                }
            }
            IntrinsicOp::VecLoadWidenI32ToI64x2 => {
                // Two I32 lanes sign-extended to two I64 lanes (the SSE2
                // half of the widening `long += int[i]` reduction; the AVX2
                // form is `vpmovsxdq`).  SSE4.1's `pmovsxdq` is not in the
                // baseline ISA, so build the extension from SSE2 primitives:
                //   movq      mem, %xmm0     ; xmm0 = {a, b, 0, 0} (I32 lanes)
                //   movdqa    %xmm0, %xmm1
                //   psrad     $31, %xmm1     ; xmm1 = {sa, sb, 0, 0} (sign words)
                //   punpckldq %xmm1, %xmm0   ; xmm0 = {a, sa, b, sb} = {sext a, sext b}
                // Before this arm existed the op reached the emitter only via
                // LCCC_FORCE_SSE2 and ICEd ("unhandled intrinsic op"); with the
                // ISA gate selecting the 128-bit vectoriser for -mno-avx /
                // baseline TUs it is a mainstream path.
                let mem = self.vec_mem_operand(&args[0], &args[1], Self::vec_disp_arg(args, 2));
                self.state.emit_fmt(format_args!("    movq {}, %xmm0", mem));
                self.state.emit("    movdqa %xmm0, %xmm1");
                self.state.emit("    psrad $31, %xmm1");
                self.state.emit("    punpckldq %xmm1, %xmm0");
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    self.sse_store_dest(d, "xmm0");
                }
            }
            IntrinsicOp::VecLoadI64x2 => {
                // Load two I64 lanes (movdqu/movdqa). Same addressing as VecLoadF64x2.
                let disp = Self::vec_disp_arg(args, 2);
                let aligned16 = self.vec_access_is_aligned16(&args[0], &args[1], disp);
                let mov_mnem = self.vec128_mov_mnemonic(aligned16, 0);
                let mem = self.vec_mem_operand(&args[0], &args[1], disp);
                let mut loaded_home = false;
                if let Some(d) = dest {
                    if let Some(&reg) = self.reg_assignments.get(&d.0) {
                        if is_xmm_reg(reg) {
                            let name = phys_reg_name(reg);
                            self.state
                                .emit_fmt(format_args!("    {} {}, %{}", mov_mnem, mem, name));
                            self.state.vector_values.insert(d.0);
                            self.state.vec_claim_live_reg(d.0, name);
                            self.state.vec_last_store_val = Some(d.0);
                            self.state.vec_last_store_reg = true;
                            self.state.vec_last_store_reg_name = Some(name);
                            loaded_home = true;
                        }
                    }
                }
                if !loaded_home {
                    self.state
                        .emit_fmt(format_args!("    {} {}, %xmm0", mov_mnem, mem));
                }
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    if !loaded_home {
                        self.sse_store_dest(d, "xmm0");
                    }
                }
            }
            IntrinsicOp::VecLoadF64x2 => {
                // %dest_vec = load_vector(base_ptr, offset) - SSE2 2×F64.
                // An optional third argument is a stencil-tap displacement.
                // An XMM-homed destination loads directly into its home.
                let disp = Self::vec_disp_arg(args, 2);
                let aligned16 = self.vec_access_is_aligned16(&args[0], &args[1], disp);
                let mov_mnem = self.vec128_mov_mnemonic(aligned16, 2);
                let mem = self.vec_mem_operand(&args[0], &args[1], disp);
                let mut loaded_home = false;
                if let Some(d) = dest {
                    if let Some(&reg) = self.reg_assignments.get(&d.0) {
                        if is_xmm_reg(reg) {
                            let name = phys_reg_name(reg);
                            self.state
                                .emit_fmt(format_args!("    {} {}, %{}", mov_mnem, mem, name));
                            self.state.vector_values.insert(d.0);
                            self.state.vec_claim_live_reg(d.0, name);
                            self.state.vec_last_store_val = Some(d.0);
                            self.state.vec_last_store_reg = true;
                            self.state.vec_last_store_reg_name = Some(name);
                            loaded_home = true;
                        }
                    }
                }
                if !loaded_home {
                    self.state
                        .emit_fmt(format_args!("    {} {}, %xmm0", mov_mnem, mem));
                }
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    if !loaded_home {
                        self.sse_store_dest(d, "xmm0");
                    }
                }
            }
            IntrinsicOp::VecLoadStrided2I32x4 => {
                // Four exact-width reads at +0/+8/+16/+24, never a gap.
                // SSE2 has no pinsrd: `movd` zeroes the rest of its
                // destination, `punpckldq` pairs [e0, e8] and [e16, e24], and
                // `punpcklqdq` joins the pairs into lanes 0..3.
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                let mem = self.vec_mem_operand(&args[0], &args[1], Self::vec_disp_arg(args, 2));
                self.state.emit_fmt(format_args!("    leaq {}, %rax", mem));
                self.state.reg_cache.invalidate_acc();
                let dst_home = dest.and_then(|d| self.dest_xmm_home_name(&d));
                let work = dst_home.unwrap_or("xmm0");
                debug_assert_ne!(work, "xmm1");
                self.state
                    .emit_fmt(format_args!("    movd (%rax), %{}", work));
                self.state.emit("    movd 8(%rax), %xmm1");
                self.state
                    .emit_fmt(format_args!("    punpckldq %xmm1, %{}", work));
                if work == "xmm0" {
                    // xmm1 is the only scratch: shift each upper element into
                    // its lane and merge (two more ops than the form below).
                    self.state.emit("    movd 16(%rax), %xmm1");
                    self.state.emit("    pslldq $8, %xmm1");
                    self.state.emit("    por %xmm1, %xmm0");
                    self.state.emit("    movd 24(%rax), %xmm1");
                    self.state.emit("    pslldq $12, %xmm1");
                    self.state.emit("    por %xmm1, %xmm0");
                } else {
                    // xmm0 and xmm1 are both scratch here.
                    self.state.emit("    movd 16(%rax), %xmm0");
                    self.state.emit("    movd 24(%rax), %xmm1");
                    self.state.emit("    punpckldq %xmm1, %xmm0");
                    self.state
                        .emit_fmt(format_args!("    punpcklqdq %xmm0, %{}", work));
                }
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    if let Some(home) = dst_home {
                        self.sse_commit_dest_direct(&d, home);
                    } else {
                        self.sse_store_dest(&d, "xmm0");
                    }
                }
            }
            IntrinsicOp::VecLoadStrided2CompactI32x4 => {
                // The reducer has proved the full 32-byte window readable.
                // Compact dword lanes 0/2 from each 16-byte half into one
                // full XMM value: [0, 8, 16, 24] -> lanes [0, 1, 2, 3].
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                let mem = self.vec_mem_operand(&args[0], &args[1], Self::vec_disp_arg(args, 2));
                self.state.emit_fmt(format_args!("    leaq {}, %rax", mem));
                self.state.reg_cache.invalidate_acc();
                let dst_home = dest.and_then(|d| self.dest_xmm_home_name(&d));
                let work = dst_home.unwrap_or("xmm0");
                self.state
                    .emit_fmt(format_args!("    movdqu (%rax), %{}", work));
                // The extent proof does not imply 16-byte alignment. Keep
                // the second half in a register: legacy SHUFPS may fault on
                // an unaligned m128 operand even though MOVDQU is unaligned.
                self.state.emit("    movdqu 16(%rax), %xmm1");
                self.state
                    .emit_fmt(format_args!("    shufps $0x88, %xmm1, %{}", work));
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    if let Some(home) = dst_home {
                        self.sse_commit_dest_direct(&d, home);
                    } else {
                        self.sse_store_dest(&d, "xmm0");
                    }
                }
            }
            IntrinsicOp::VecLoadStrided2I32x8 => {
                // Four exact-width reads: no gap between scalar elements is
                // accessed, even when it contains a separately shared or
                // device-mapped object. The odd lanes are initialized to zero.
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                let mem = self.vec_mem_operand(&args[0], &args[1], Self::vec_disp_arg(args, 2));
                self.state.emit_fmt(format_args!("    leaq {}, %rax", mem));
                self.state.reg_cache.invalidate_acc();
                self.state.emit("    vmovd (%rax), %xmm0");
                self.state.emit("    vpinsrd $2, 8(%rax), %xmm0, %xmm0");
                self.state.emit("    vmovd 16(%rax), %xmm1");
                self.state.emit("    vpinsrd $2, 24(%rax), %xmm1, %xmm1");
                self.state.emit("    vinserti128 $1, %xmm1, %ymm0, %ymm0");
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    self.avx_store_dest(d);
                }
            }
            IntrinsicOp::VecLoadI32x8 => {
                // Load straight into the destination's YMM home when it has
                // one: the generic path stages through %ymm0 and pays a
                // `vmovdqa` per iteration.  The FP twin (VecLoadF64x4) has
                // always done this; the integer form had not, which cost one
                // register copy in every integer map/reduction loop.
                let mem = self.vec_mem_operand(&args[0], &args[1], Self::vec_disp_arg(args, 2));
                let mut loaded_home = false;
                if let Some(d) = dest {
                    if let Some(&reg) = self.reg_assignments.get(&d.0) {
                        if is_xmm_reg(reg) {
                            let name = phys_reg_name_256(reg);
                            self.state
                                .emit_fmt(format_args!("    vmovdqu {}, %{}", mem, name));
                            self.state.vector_values.insert(d.0);
                            self.state.vec_claim_live_reg(d.0, name);
                            self.state.vec_last_store_val = Some(d.0);
                            self.state.vec_last_store_reg = true;
                            self.state.vec_last_store_reg_name = Some(name);
                            loaded_home = true;
                        }
                    }
                }
                if !loaded_home {
                    // Defer-aware store; reuse register-allocated base/offset.
                    // Commit a pending deferred %ymm0 result before clobbering
                    // the scratch register (see VecLoadF64x4).  An optional
                    // third argument is a constant displacement (vec_interleave
                    // interleave slices), folded into the SIB operand.
                    self.flush_pending_vec_store_impl();
                    self.state
                        .emit_fmt(format_args!("    vmovdqu {}, %ymm0", mem));
                }
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    if !loaded_home {
                        self.avx_store_dest(d);
                    }
                }
            }
            IntrinsicOp::VecLoadI32x4 => {
                // An optional third argument is a constant displacement
                // (vec_interleave interleave slices), folded into the SIB
                // operand.
                let disp = Self::vec_disp_arg(args, 2);
                let aligned16 = self.vec_access_is_aligned16(&args[0], &args[1], disp);
                let mov_mnem = self.vec128_mov_mnemonic(aligned16, 0);
                let mem = self.vec_mem_operand(&args[0], &args[1], disp);
                let mut loaded_home = false;
                if let Some(d) = dest {
                    if let Some(&reg) = self.reg_assignments.get(&d.0) {
                        if is_xmm_reg(reg) {
                            let name = phys_reg_name(reg);
                            self.state
                                .emit_fmt(format_args!("    {} {}, %{}", mov_mnem, mem, name));
                            self.state.vector_values.insert(d.0);
                            self.state.vec_claim_live_reg(d.0, name);
                            self.state.vec_last_store_val = Some(d.0);
                            self.state.vec_last_store_reg = true;
                            self.state.vec_last_store_reg_name = Some(name);
                            loaded_home = true;
                        }
                    }
                }
                if !loaded_home {
                    self.state
                        .emit_fmt(format_args!("    {} {}, %xmm0", mov_mnem, mem));
                }
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    if !loaded_home {
                        self.sse_store_dest(d, "xmm0");
                    }
                }
            }

            IntrinsicOp::VecLoadI8x32 => {
                // Byte-lane map stream load: identical to VecLoadI32x8 —
                // 32 contiguous bytes via one vmovdqu %ymm.  A homed
                // destination loads straight into its register.
                if let Some(d) = dest {
                    if let Some(&reg) = self.reg_assignments.get(&d.0) {
                        if is_xmm_reg(reg) {
                            let name = phys_reg_name_256(reg);
                            // %ymm0 is NOT clobbered: a pending deferred
                            // value survives untouched for its consumer.
                            let mem = self.vec_mem_operand(
                                &args[0],
                                &args[1],
                                Self::vec_disp_arg(args, 2),
                            );
                            self.state
                                .emit_fmt(format_args!("    vmovdqu {}, %{}", mem, name));
                            self.state.vector_values.insert(d.0);
                            self.state.vec_claim_live_reg(d.0, name);
                            self.state.vec_last_store_val = Some(d.0);
                            self.state.vec_last_store_reg = true;
                            self.state.vec_last_store_reg_name = Some(name);
                            return;
                        }
                    }
                }
                self.flush_pending_vec_store_impl();
                let mem = self.vec_mem_operand(&args[0], &args[1], Self::vec_disp_arg(args, 2));
                self.state
                    .emit_fmt(format_args!("    vmovdqu {}, %ymm0", mem));
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    self.avx_store_dest(d);
                }
            }

            IntrinsicOp::VecLoadI16x16 => {
                // Halfword-lane stream load: 32 contiguous bytes via one
                // vmovdqu %ymm, identical in shape to VecLoadI8x32. A
                // homed destination loads straight into its register.
                if let Some(d) = dest {
                    if let Some(&reg) = self.reg_assignments.get(&d.0) {
                        if is_xmm_reg(reg) {
                            let name = phys_reg_name_256(reg);
                            // %ymm0 is NOT clobbered: a pending deferred
                            // value survives untouched for its consumer.
                            let mem = self.vec_mem_operand(
                                &args[0],
                                &args[1],
                                Self::vec_disp_arg(args, 2),
                            );
                            self.state
                                .emit_fmt(format_args!("    vmovdqu {}, %{}", mem, name));
                            self.state.vector_values.insert(d.0);
                            self.state.vec_claim_live_reg(d.0, name);
                            self.state.vec_last_store_val = Some(d.0);
                            self.state.vec_last_store_reg = true;
                            self.state.vec_last_store_reg_name = Some(name);
                            return;
                        }
                    }
                }
                self.flush_pending_vec_store_impl();
                let mem = self.vec_mem_operand(&args[0], &args[1], Self::vec_disp_arg(args, 2));
                self.state
                    .emit_fmt(format_args!("    vmovdqu {}, %ymm0", mem));
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    self.avx_store_dest(d);
                }
            }

            IntrinsicOp::VecAddF64x4 => {
                // route through the defer-aware, memory-operand-folding
                // emitter so single-use loads fold into the add (vaddpd slot,
                // %ymm1, %ymm0) instead of load+load+add round-trips.
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vaddpd", true);
                }
            }
            IntrinsicOp::VecAddF64x2 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "addpd");
                }
            }
            IntrinsicOp::VecAddI64x2 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "paddq");
                }
            }
            IntrinsicOp::VecSadbwU8x16 => {
                // `psadbw` (SSE2): two u64 group sums per XMM.  Same
                // lane-agnostic commutative binary contract as `paddq`, so
                // the shared emitter's home / VEX-only memfold paths apply.
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "psadbw");
                }
            }
            IntrinsicOp::VecWidenAddI32x4ToI64x4 => {
                // dest(I64x4 accumulator) += sext(load4×I32(base, off)).
                // args = [accumulator, base, byte_offset, (displacement)].
                //   vpmovsxdq m128, %ymm0   — load + sign-extend all 4 lanes
                //   vpaddq %ymm0, acc, dest — the accumulator's only touch
                // Full I64 precision per lane. The former I64x2 accumulator
                // needed vmovdqu + vpmovsxdq + vpunpckhqdq + vpmovsxdq +
                // 2×vpaddq for the same four lanes (GCC 16.2, Clang 23.1.4
                // and ICX 2026.2 all keep a YMM accumulator here). The
                // optional displacement comes from vec_interleave slices.
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                let mem = self.vec_mem_operand(&args[1], &args[2], Self::vec_disp_arg(args, 3));
                self.state
                    .emit_fmt(format_args!("    vpmovsxdq {mem}, %ymm0"));
                self.fold_ymm0_into_acc_256(dest, &args[0], "vpaddq");
            }
            IntrinsicOp::VecWidenMaskedAddI32x4ToI64x4 => {
                // dest(I64x4 accumulator) += sext(lane) for the 4×I32 lanes
                // loaded from (base, off) with lane > guard_rhs.
                // args = [acc, base, off, guard_rhs, (displacement)].
                //   vmovdqu m128, %xmm0
                //   xmm0 = lane > rhs ? lane : 0   (`emit_guarded_i32_lanes`)
                //   vpmovsxdq %xmm0, %ymm0
                //   vpaddq %ymm0, acc, dest
                // Masking at I32 is exact: sext(a & m) == sext(a) & sext(m)
                // for a 0/-1 lane mask m. Same per-4-lane body as Clang 23 and
                // ICX 2026.2 (they spell the widening vpmovzxdq when the rhs
                // proves surviving lanes non-negative; vpmovsxdq is the same
                // cost and needs no proof). The load reads exactly the 16
                // bytes the step consumes. Scratch: xmm0/xmm1 (ymm1 also for
                // a slot-homed accumulator), never a YMM home.
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                let mem = self.vec_mem_operand(&args[1], &args[2], Self::vec_disp_arg(args, 4));
                self.emit_masked_lanes_from_mem(&mem, &args[3], false);
                self.state.emit("    vpmovsxdq %xmm0, %ymm0");
                self.fold_ymm0_into_acc_256(dest, &args[0], "vpaddq");
            }
            IntrinsicOp::VecMaskedAddValueI32x4 => {
                if let Some(d) = dest {
                    self.emit_masked_add_value_i32x4(d, args);
                }
            }
            IntrinsicOp::VecWidenAddValueI32x4ToI64x2
            | IntrinsicOp::VecWidenMaskedAddValueI32x4ToI64x2 => {
                // SSE2 4-lane value-shaped widening sums (the (acc, vec)
                // composites the 128-bit register-based transform builds;
                // see the emitters for the lane math and the xmm0/xmm1/xmm2
                // scratch contract).
                if let Some(d) = dest {
                    match op {
                        IntrinsicOp::VecWidenAddValueI32x4ToI64x2 => {
                            self.emit_widen_add_value_i32x4(d, args);
                        }
                        IntrinsicOp::VecWidenMaskedAddValueI32x4ToI64x2 => {
                            self.emit_widen_masked_add_value_i32x4(d, args);
                        }
                        _ => unreachable!("narrowed by the outer match"),
                    }
                }
            }
            IntrinsicOp::VecMaskedAddI32x8 => {
                // dest(I32x8 accumulator) += lanes(load8×I32(base, off))
                // where lane > guard_rhs.  args = [acc, base, off,
                // guard_rhs].  Equal-width sibling of the masked widening
                // path:
                //   vmovdqu (mem)            → ymm0 = {a0..a7}
                //   vpcmpgtd G, ymm0 → ymm1 = {m0..m7} (0/-1 per lane)
                //     (`emit_guarded_i32_lanes`: rhs 0 is one vpmaxsd instead)
                //   vpand ymm1, ymm0 → ymm0   = {a&m}  (zero for lanes ≤ rhs)
                //   vpaddd ymm0, acc → dest
                // Scratch confined to ymm0/ymm1 so a register-homed I32x8
                // accumulator (ymm2..ymm15) is never clobbered — the same
                // discipline as the widening masked path.  Masking at I32 is
                // exact: the mask is 0/-1 from vpcmpgtd (lanes > rhs), and
                // vpand zero-masks strictly-below lanes before the fold, so
                // the guarded scalar semantics (skip lane when lane ≤ rhs)
                // hold bit-for-bit.
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // args[4]: optional constant displacement (vec_interleave
                // slices), folded into the SIB operand.
                let mem = self.vec_mem_operand(&args[1], &args[2], Self::vec_disp_arg(args, 4));
                // ymm0 = lanes masked to `lane > rhs` (a homed zero splat
                // folds the load into vpmaxsd), then fold into the
                // accumulator for every home combination.
                self.emit_masked_lanes_from_mem(&mem, &args[3], true);
                self.fold_ymm0_into_acc_256(dest, &args[0], "vpaddd");
            }
            IntrinsicOp::VecMulI64x2 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                self.sse_load_vec_or_lane_const(&args[1], 8, "xmm1");
                self.sse_load_vec_or_lane_const(&args[0], 8, "xmm0");
                self.state.emit("    movq %xmm0, %rax");
                self.state.emit("    movq %xmm1, %rcx");
                self.state.emit("    imulq %rcx, %rax");
                self.state.emit("    movq %rax, %xmm2");
                self.state.emit("    pshufd $0xee, %xmm0, %xmm0");
                self.state.emit("    pshufd $0xee, %xmm1, %xmm1");
                self.state.emit("    movq %xmm0, %rax");
                self.state.emit("    movq %xmm1, %rcx");
                self.state.emit("    imulq %rcx, %rax");
                self.state.emit("    movq %rax, %xmm0");
                self.state.emit("    punpcklqdq %xmm0, %xmm2");
                self.state.emit("    movdqa %xmm2, %xmm0");
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    self.sse_store_dest(d, "xmm0");
                }
            }
            IntrinsicOp::VecStoreI64x2 => {
                let dst_aligned16 = self.vec128_store_dst_aligned16(args, dest_ptr);
                let store_mnem = self.vec128_mov_mnemonic(dst_aligned16, 0);
                let reload_mnem = self.vec128_mov_mnemonic(false, 0);
                // Register-home source: store straight from the assigned XMM
                // register (mirrors VecStoreI32x4). The old form hardcoded
                // %xmm0 — correct only for deferred-slot chains; with an
                // RA-homed source (the BB-SLP I64x2 families home load/sub
                // results) it stored stale %xmm0 contents (miscompile:
                // simd_vecreg_new_ops' reference w64 subtraction).
                let src = self.vec_store_source_128(&args[0]);
                if src != "xmm0" {
                    if let Operand::Value(v) = &args[0] {
                        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                            self.state.pending_vec_store = None;
                        }
                    }
                    // Scratch-only, same reasoning as the canonical path
                    // below: this stores to memory from a register the value
                    // already occupies, so no allocator claim is disturbed.
                    self.state.invalidate_vec_scratch_peephole();
                    self.emit_vec_store_addr(args, dest_ptr, store_mnem, src);
                    return;
                }
                // Is the source in `%xmm0` ITSELF? Both records must name that
                // register, not merely the same value: `last_store_val` alone
                // survives the eviction of an allocator bank, and this arm
                // stores the hard-coded `%xmm0`. A DEFERRED value sits in
                // `%xmm0` with no `*_last_store_*` record at all, which is the
                // same fact recorded elsewhere.
                let in_reg = matches!(&args[0], Operand::Value(v)
                    if self.state.vec_holds_staging_reg(v.0, false));
                if !in_reg {
                    self.flush_pending_vec_store_impl();
                    if let Operand::Value(v) = &args[0] {
                        if let Some(addr) = self.state.resolve_slot_addr(v.0) {
                            if let crate::backend::state::SlotAddr::Direct(slot) = addr {
                                self.state.emit_fmt(format_args!(
                                    "    {reload_mnem} {}, %xmm0",
                                    self.slot_ref(slot.0)
                                ));
                            }
                        }
                    }
                } else if let Operand::Value(v) = &args[0] {
                    if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                        self.state.pending_vec_store = None;
                    }
                }
                // Scratch-only: this is a store to MEMORY. `vec_mem_operand`
                // and `emit_vec_store_addr` may write GPR addressing scratch
                // (`%rax`/`%rcx`), never a vector bank, so every allocator
                // claim still holds. A full wipe sent each later read of an
                // unrelated live value back to its stack slot.
                self.state.invalidate_vec_scratch_peephole();
                self.emit_vec_store_addr(args, dest_ptr, store_mnem, "xmm0");
            }
            IntrinsicOp::VecBroadcastI64x2 => {
                // All-ones splat: one self-compare instead of the staged
                // movq/movd/unpcklpd chain.
                if !self.try_all_ones_splat(args, dest, false)
                    && !self.try_const_splat_load(args, dest, 8, false)
                {
                    self.flush_pending_vec_store_impl();
                    self.state.invalidate_vec_peephole();
                    match &args[0] {
                        Operand::Value(v) => {
                            if let Some(&reg) = self.reg_assignments.get(&v.0) {
                                if !is_xmm_reg(reg) {
                                    self.state.emit_fmt(format_args!(
                                        "    movq %{}, %xmm0",
                                        phys_reg_name(reg)
                                    ));
                                } else {
                                    self.state.emit_fmt(format_args!(
                                        "    movdqa %{}, %xmm0",
                                        phys_reg_name(reg)
                                    ));
                                }
                            } else if let Some(slot) = self.state.get_slot(v.0) {
                                self.state.with_out_checked(|o| {
                                    o.emit_instr_rbp_reg("    movq", slot.0 as i64, "xmm0")
                                });
                            } else {
                                self.operand_to_reg(&args[0], "rax");
                                self.state.emit("    movq %rax, %xmm0");
                            }
                        }
                        _ => {
                            self.operand_to_reg(&args[0], "rax");
                            self.state.emit("    movq %rax, %xmm0");
                        }
                    }
                    self.state.emit("    unpcklpd %xmm0, %xmm0");
                    if let Some(d) = dest {
                        self.state.vector_values.insert(d.0);
                        self.sse_store_dest(d, "xmm0");
                    }
                }
            }
            IntrinsicOp::VecLoadI64x4 => {
                // 4×I64/U64 lanes (vmovdqu ymm) — the BB-SLP 32-byte copy
                // load. Mirrors VecLoadF64x4's home-direct discipline: an
                // XMM-homed destination loads straight into its YMM home.
                // (This arm used to be a no-op placeholder shared with
                // VecZeroI64x4; any IR reaching it silently did nothing.)
                let disp = Self::vec_disp_arg(args, 2);
                let mem = self.vec_mem_operand(&args[0], &args[1], disp);
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                let mut loaded_home = false;
                if let Some(d) = dest {
                    if let Some(&reg) = self.reg_assignments.get(&d.0) {
                        if is_xmm_reg(reg) {
                            let name = phys_reg_name_256(reg);
                            self.state
                                .emit_fmt(format_args!("    vmovdqu {}, %{}", mem, name));
                            self.state.vector_values.insert(d.0);
                            self.state.vec_claim_live_reg(d.0, name);
                            self.state.vec_last_store_val = Some(d.0);
                            self.state.vec_last_store_reg = true;
                            self.state.vec_last_store_reg_name = Some(name);
                            loaded_home = true;
                        }
                    }
                }
                if !loaded_home {
                    self.state
                        .emit_fmt(format_args!("    vmovdqu {}, %ymm0", mem));
                }
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    if !loaded_home {
                        self.avx_store_dest(d);
                    }
                }
            }
            IntrinsicOp::VecZeroI64x4 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    if let Some(&reg) = self.reg_assignments.get(&d.0).filter(|r| is_xmm_reg(**r)) {
                        let name = phys_reg_name_256(reg);
                        // VEX 3-operand form: `vpxor %r, %r` (2 operands)
                        // does not exist — the VEX encoding always carries
                        // dst, src1, src2. The 2-op form this arm used to
                        // emit was never assembled (no AVX2-gated test
                        // reached a VecZeroI64x4 before the BB-SLP
                        // constant-store seeds unlocked it).
                        self.state
                            .emit_fmt(format_args!("    vpxor %{}, %{}, %{}", name, name, name));
                        self.state.vec_claim_live_reg(d.0, name);
                    } else {
                        self.state.emit("    vpxor %ymm0, %ymm0, %ymm0");
                        self.avx_store_dest(d);
                    }
                }
            }
            IntrinsicOp::VecStoreI64x4 => {
                // 4×I64/U64 store (vmovdqu ymm → mem): register-home source
                // stores straight from the assigned YMM register, exactly
                // like VecStoreI32x8. Without the home path an RA-homed
                // source would store stale %ymm0 contents.
                let src = self.vec_store_source_256(&args[0]);
                if src != "ymm0" {
                    if let Operand::Value(v) = &args[0] {
                        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                            self.state.pending_vec_store = None;
                        }
                    }
                    // Scratch-only, same reasoning as the canonical path
                    // below: this stores to memory from a register the value
                    // already occupies, so no allocator claim is disturbed.
                    self.state.invalidate_vec_scratch_peephole();
                    self.emit_vec_store_addr(args, dest_ptr, "vmovdqu", src);
                    return;
                }
                // Is the source in `%ymm0` ITSELF? Same contract as the
                // `%xmm0` twin above: the record must name the staging
                // register, not merely the value.
                let in_reg = matches!(&args[0], Operand::Value(v)
                    if self.state.vec_holds_staging_reg(v.0, true));
                if !in_reg {
                    self.flush_pending_vec_store_impl();
                    if let Operand::Value(v) = &args[0] {
                        if let Some(addr) = self.state.resolve_slot_addr(v.0) {
                            if let crate::backend::state::SlotAddr::Direct(slot) = addr {
                                self.state.emit_fmt(format_args!(
                                    "    vmovdqu {}, %ymm0",
                                    self.slot_ref(slot.0)
                                ));
                            }
                        }
                    }
                } else if let Operand::Value(v) = &args[0] {
                    if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                        self.state.pending_vec_store = None;
                    }
                }
                // Scratch-only: this is a store to MEMORY. `vec_mem_operand`
                // and `emit_vec_store_addr` may write GPR addressing scratch
                // (`%rax`/`%rcx`), never a vector bank, so every allocator
                // claim still holds. A full wipe sent each later read of an
                // unrelated live value back to its stack slot.
                self.state.invalidate_vec_scratch_peephole();
                self.emit_vec_store_addr(args, dest_ptr, "vmovdqu", "ymm0");
            }
            IntrinsicOp::VecSubI64x4 => {
                // Lane-wise 4×I64 subtract (vpsubq): non-commutative, so a
                // folded memory operand is only legal in the src2 position.
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpsubq", false);
                }
            }
            IntrinsicOp::VecAndI64x4 => {
                if let Some(d) = dest {
                    let lane_bytes = 8;
                    if !self.try_emit_bitwise_lane_const(d, args, lane_bytes, true, "vpand") {
                        self.emit_avx_binary_256(d, args, "vpand", true);
                    }
                }
            }
            IntrinsicOp::VecOrI64x4 => {
                if let Some(d) = dest {
                    let lane_bytes = 8;
                    if !self.try_emit_bitwise_lane_const(d, args, lane_bytes, true, "vpor") {
                        self.emit_avx_binary_256(d, args, "vpor", true);
                    }
                }
            }
            IntrinsicOp::VecXorI64x4 => {
                if let Some(d) = dest {
                    let lane_bytes = 8;
                    if !self.try_emit_bitwise_lane_const(d, args, lane_bytes, true, "vpxor") {
                        self.emit_avx_binary_256(d, args, "vpxor", true);
                    }
                }
            }
            // Per-lane variable shifts (AVX2): `src1 op src2` lane-wise.
            IntrinsicOp::VecShlvI32x8 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpsllvd", false);
                }
            }
            IntrinsicOp::VecLShrvI32x8 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpsrlvd", false);
                }
            }
            IntrinsicOp::VecAShrvI32x8 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpsravd", false);
                }
            }
            IntrinsicOp::VecShlvI64x4 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpsllvq", false);
                }
            }
            IntrinsicOp::VecLShrvI64x4 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpsrlvq", false);
                }
            }
            // VEX.128 variable shifts: AVX2-only encodings (the lowering
            // emits them only under the 32-byte ceiling, i.e. AVX2).
            IntrinsicOp::VecShlvI32x4 => {
                if let Some(d) = dest {
                    self.emit_vex_binary_128(d, args, "vpsllvd");
                }
            }
            IntrinsicOp::VecLShrvI32x4 => {
                if let Some(d) = dest {
                    self.emit_vex_binary_128(d, args, "vpsrlvd");
                }
            }
            IntrinsicOp::VecAShrvI32x4 => {
                if let Some(d) = dest {
                    self.emit_vex_binary_128(d, args, "vpsravd");
                }
            }
            IntrinsicOp::VecShlvI64x2 => {
                if let Some(d) = dest {
                    self.emit_vex_binary_128(d, args, "vpsllvq");
                }
            }
            IntrinsicOp::VecLShrvI64x2 => {
                if let Some(d) = dest {
                    self.emit_vex_binary_128(d, args, "vpsrlvq");
                }
            }
            IntrinsicOp::VecBroadcastI64x4 => {
                // All-ones splat: one vpcmpeqd instead of the staged chain.
                if !self.try_all_ones_splat(args, dest, true)
                    && !self.try_const_splat_load(args, dest, 8, true)
                {
                    self.flush_pending_vec_store_impl();
                    self.state.invalidate_vec_peephole();
                    match &args[0] {
                        Operand::Value(v) => {
                            if let Some(&reg) = self.reg_assignments.get(&v.0) {
                                if !is_xmm_reg(reg) {
                                    self.state.emit_fmt(format_args!(
                                        "    movq %{}, %xmm0",
                                        phys_reg_name(reg)
                                    ));
                                } else {
                                    self.state.emit_fmt(format_args!(
                                        "    vmovdqa %{}, %xmm0",
                                        phys_reg_name_256(reg)
                                    ));
                                }
                            } else if let Some(slot) = self.state.get_slot(v.0) {
                                self.state.with_out_checked(|o| {
                                    o.emit_instr_rbp_reg("    movq", slot.0 as i64, "xmm0")
                                });
                            } else {
                                self.operand_to_reg(&args[0], "rax");
                                self.state.emit("    movq %rax, %xmm0");
                            }
                        }
                        _ => {
                            self.operand_to_reg(&args[0], "rax");
                            self.state.emit("    movq %rax, %xmm0");
                        }
                    }
                    self.state.emit("    vpbroadcastq %xmm0, %ymm0");
                    if let Some(d) = dest {
                        self.state.vector_values.insert(d.0);
                        self.avx_store_dest(d);
                    }
                }
            }
            IntrinsicOp::VecAndI64x2 => {
                if let Some(d) = dest {
                    let lane_bytes = 8;
                    if !self.try_emit_bitwise_lane_const(d, args, lane_bytes, false, "vpand") {
                        self.emit_sse_binary_128(d, args, "pand");
                    }
                }
            }
            IntrinsicOp::VecOrI64x2 => {
                if let Some(d) = dest {
                    let lane_bytes = 8;
                    if !self.try_emit_bitwise_lane_const(d, args, lane_bytes, false, "vpor") {
                        self.emit_sse_binary_128(d, args, "por");
                    }
                }
            }
            IntrinsicOp::VecXorI64x2 => {
                if let Some(d) = dest {
                    let lane_bytes = 8;
                    if !self.try_emit_bitwise_lane_const(d, args, lane_bytes, false, "vpxor") {
                        self.emit_sse_binary_128(d, args, "pxor");
                    }
                }
            }
            IntrinsicOp::VecLoadI16x8 | IntrinsicOp::VecLoadI8x16 => {
                // 8×I16 / 16×I8 lanes (movdqu/movdqa xmm) — byte/halfword copy
                // chains. Same home-direct discipline as VecLoadI64x2.
                let disp = Self::vec_disp_arg(args, 2);
                let aligned16 = self.vec_access_is_aligned16(&args[0], &args[1], disp);
                let mov_mnem = self.vec128_mov_mnemonic(aligned16, 0);
                let mem = self.vec_mem_operand(&args[0], &args[1], disp);
                let mut loaded_home = false;
                if let Some(d) = dest {
                    if let Some(&reg) = self.reg_assignments.get(&d.0) {
                        if is_xmm_reg(reg) {
                            let name = phys_reg_name(reg);
                            self.state
                                .emit_fmt(format_args!("    {} {}, %{}", mov_mnem, mem, name));
                            self.state.vector_values.insert(d.0);
                            self.state.vec_claim_live_reg(d.0, name);
                            self.state.vec_last_store_val = Some(d.0);
                            self.state.vec_last_store_reg = true;
                            self.state.vec_last_store_reg_name = Some(name);
                            loaded_home = true;
                        }
                    }
                }
                if !loaded_home {
                    self.state
                        .emit_fmt(format_args!("    {} {}, %xmm0", mov_mnem, mem));
                }
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    if !loaded_home {
                        self.sse_store_dest(d, "xmm0");
                    }
                }
            }
            IntrinsicOp::VecStoreI16x8 | IntrinsicOp::VecStoreI8x16 => {
                let dst_aligned16 = self.vec128_store_dst_aligned16(args, dest_ptr);
                let store_mnem = self.vec128_mov_mnemonic(dst_aligned16, 0);
                let reload_mnem = self.vec128_mov_mnemonic(false, 0);
                let src = self.vec_store_source_128(&args[0]);
                if src != "xmm0" {
                    if let Operand::Value(v) = &args[0] {
                        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                            self.state.pending_vec_store = None;
                        }
                    }
                    self.state.invalidate_vec_scratch_peephole();
                    self.emit_vec_store_addr(args, dest_ptr, store_mnem, src);
                    return;
                }
                let in_reg = matches!(&args[0], Operand::Value(v)
                    if self.state.vec_holds_staging_reg(v.0, false));
                if !in_reg {
                    self.flush_pending_vec_store_impl();
                    if let Operand::Value(v) = &args[0] {
                        if let Some(addr) = self.state.resolve_slot_addr(v.0) {
                            if let crate::backend::state::SlotAddr::Direct(slot) = addr {
                                self.state.emit_fmt(format_args!(
                                    "    {} {}, %xmm0",
                                    reload_mnem,
                                    self.slot_ref(slot.0)
                                ));
                            }
                        }
                    }
                } else if let Operand::Value(v) = &args[0] {
                    if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                        self.state.pending_vec_store = None;
                    }
                }
                self.state.invalidate_vec_scratch_peephole();
                self.emit_vec_store_addr(args, dest_ptr, store_mnem, "xmm0");
            }
            IntrinsicOp::VecAndI8x16 | IntrinsicOp::VecAndI16x8 => {
                if let Some(d) = dest {
                    let lane_bytes = if matches!(op, IntrinsicOp::VecAndI8x16) {
                        1
                    } else {
                        2
                    };
                    if !self.try_emit_bitwise_lane_const(d, args, lane_bytes, false, "vpand") {
                        self.emit_sse_binary_128(d, args, "pand");
                    }
                }
            }
            IntrinsicOp::VecOrI8x16 | IntrinsicOp::VecOrI16x8 => {
                if let Some(d) = dest {
                    let lane_bytes = if matches!(op, IntrinsicOp::VecOrI8x16) {
                        1
                    } else {
                        2
                    };
                    if !self.try_emit_bitwise_lane_const(d, args, lane_bytes, false, "vpor") {
                        self.emit_sse_binary_128(d, args, "por");
                    }
                }
            }
            IntrinsicOp::VecXorI8x16 | IntrinsicOp::VecXorI16x8 => {
                if let Some(d) = dest {
                    let lane_bytes = if matches!(op, IntrinsicOp::VecXorI8x16) {
                        1
                    } else {
                        2
                    };
                    if !self.try_emit_bitwise_lane_const(d, args, lane_bytes, false, "vpxor") {
                        self.emit_sse_binary_128(d, args, "pxor");
                    }
                }
            }
            IntrinsicOp::VecPackI64x2 | IntrinsicOp::VecPackF64x2 => {
                // Gather two GPR-domain scalars into one 2-lane vector:
                //   movq lo, %xmm0
                //   movq hi, %rax ; movq %rax, %xmm1
                //   punpcklqdq %xmm1, %xmm0
                // Arguments are scalars, so the XMM scratch pair is safe.
                // An XMM-homed FP source loads directly (movq xmm→xmm).
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                let load_lane_to_xmm0 = |this: &mut Self, arg: &Operand| {
                    if let Operand::Value(v) = arg {
                        if let Some(&reg) = this.reg_assignments.get(&v.0) {
                            if is_xmm_reg(reg) {
                                let name = phys_reg_name(reg);
                                this.state
                                    .emit_fmt(format_args!("    movq %{}, %xmm0", name));
                                return;
                            }
                        }
                        if let Some(slot) = this.state.get_slot(v.0) {
                            this.state
                                .out
                                .emit_instr_rbp_reg("    movq", slot.0 as i64, "xmm0");
                            return;
                        }
                    }
                    // Constant lanes: integer immediates through the
                    // generic path, FP constants through their BIT PATTERN
                    // (operand_to_reg's catch-all would zero the lane —
                    // the VecPackF64x2 const-lane miscompile).
                    if let Operand::Const(c) = arg {
                        this.stage_const_bits_to_rax(c);
                    } else {
                        this.operand_to_reg(arg, "rax");
                    }
                    this.state.emit("    movq %rax, %xmm0");
                };
                // ISPC GatherCoalescePass analogue: when CSE proves both
                // gather lanes are the SAME operand (two loads of one
                // address, or one constant used twice), the pack is a
                // splat. `punpcklqdq %xmm0, %xmm0` duplicates the low
                // qword into both lanes, so the second lane never needs
                // %rax/%xmm1 staging and never re-reads memory. The
                // comparison is `Operand: PartialEq`: an F64 bit pattern
                // and an integer zero are NOT equal, so no FP lane is
                // ever coerced through the integer path (the historical
                // VecPackF64x2 const-lane miscompile stays fixed).
                if args[0] == args[1] {
                    load_lane_to_xmm0(self, &args[0]);
                    self.state.emit("    punpcklqdq %xmm0, %xmm0");
                    if let Some(d) = dest {
                        self.state.vector_values.insert(d.0);
                        self.sse_store_dest(d, "xmm0");
                    }
                    return;
                }
                load_lane_to_xmm0(self, &args[0]);
                // Second lane: stage through %rax/%xmm1 (never clobbers
                // xmm0). Constant lanes take the bit-pattern path (see
                // lane 0).
                if let Operand::Value(v) = &args[1] {
                    if let Some(&reg) = self.reg_assignments.get(&v.0) {
                        if is_xmm_reg(reg) {
                            let name = phys_reg_name(reg);
                            self.state
                                .emit_fmt(format_args!("    movq %{}, %xmm1", name));
                            self.state.emit("    punpcklqdq %xmm1, %xmm0");
                            if let Some(d) = dest {
                                self.state.vector_values.insert(d.0);
                                self.sse_store_dest(d, "xmm0");
                            }
                            return;
                        }
                    }
                }
                if let Operand::Const(c) = &args[1] {
                    self.stage_const_bits_to_rax(c);
                } else {
                    self.operand_to_reg(&args[1], "rax");
                }
                self.state.emit("    movq %rax, %xmm1");
                self.state.emit("    punpcklqdq %xmm1, %xmm0");
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    self.sse_store_dest(d, "xmm0");
                }
            }
            IntrinsicOp::VecWidenByteFieldsI32x4 => {
                assert!(
                    self.isa.sse41 && args.len() == 2,
                    "byte fields require SSE4.1 and two operands"
                );
                let pattern = checked_vec_control(args.get(1), 0..=255, "byte-field pattern");
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                self.operand_to_reg(&args[0], "rax");
                let prefix = if self.vex128() { "v" } else { "" };
                self.state
                    .emit_fmt(format_args!("    {}movd %eax, %xmm0", prefix));
                self.state
                    .emit_fmt(format_args!("    {}pmovzxbd %xmm0, %xmm0", prefix));
                if pattern != 0xe4 {
                    self.state.emit_fmt(format_args!(
                        "    {}pshufd ${}, %xmm0, %xmm0",
                        prefix, pattern
                    ));
                }
                if let Some(d) = dest {
                    self.sse_store_dest(d, "xmm0");
                }
            }
            IntrinsicOp::VecLoadWidenU8ToI32x4 => {
                assert!(
                    self.isa.sse41 && args.len() == 5,
                    "byte widening requires SSE4.1 and five operands"
                );
                let pattern = checked_vec_control(args.get(3), 0..=255, "three-byte shuffle");
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                let disp = Self::vec_disp_arg(args, 2);
                let count = checked_vec_control(args.get(4), 3..=4, "widening byte count");
                let prefix = if self.vex128() { "v" } else { "" };
                if count == 4 {
                    let mem = self.vec_mem_operand(&args[0], &args[1], disp);
                    self.state
                        .emit_fmt(format_args!("    {}pmovzxbd {}, %xmm0", prefix, mem));
                } else {
                    let mem = self.vec_mem_operand(&args[0], &args[1], disp);
                    self.state
                        .emit_fmt(format_args!("    movzwl {}, %eax", mem));
                    self.state
                        .emit_fmt(format_args!("    {}movd %eax, %xmm0", prefix));
                    // Re-evaluate after EAX staging: slot-homed pointers may
                    // themselves use RAX as temporary address scratch.
                    let mem = self.vec_mem_operand(
                        &args[0],
                        &args[1],
                        disp.checked_add(2).expect("widening displacement overflow"),
                    );
                    if self.vex128() {
                        self.state
                            .emit_fmt(format_args!("    vpinsrb $2, {}, %xmm0, %xmm0", mem));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    pinsrb $2, {}, %xmm0", mem));
                    }
                    self.state
                        .emit_fmt(format_args!("    {}pmovzxbd %xmm0, %xmm0", prefix));
                }
                if pattern != 0xe4 {
                    self.state.emit_fmt(format_args!(
                        "    {}pshufd ${}, %xmm0, %xmm0",
                        prefix, pattern
                    ));
                }
                if let Some(d) = dest {
                    self.sse_store_dest(d, "xmm0");
                }
            }
            IntrinsicOp::VecLoadWidenU16ToI32x4 | IntrinsicOp::VecLoadWidenI16ToI32x4 => {
                // Exactly eight bytes even on SSE2: widening must not read
                // four unrequested halfwords beyond a guard-page boundary.
                assert!(
                    (2..=3).contains(&args.len()),
                    "halfword widening load arguments"
                );
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                if matches!(&args[1], Operand::Const(_)) {
                    checked_vec_control(args.get(1), i64::MIN..=i64::MAX, "widening load offset");
                }
                let disp = if args.len() == 3 {
                    checked_vec_control(
                        args.get(2),
                        i64::MIN..=i64::MAX,
                        "widening load displacement",
                    )
                } else {
                    0
                };
                let mem = self.vec_mem_operand(&args[0], &args[1], disp);
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    let home = self.dest_xmm_home_name(d);
                    let out = home.unwrap_or("xmm0");
                    let sign = *op == IntrinsicOp::VecLoadWidenI16ToI32x4;
                    let vex = if self.vex128() { "v" } else { "" };
                    if self.isa.sse41 {
                        let inst = if sign { "pmovsxwd" } else { "pmovzxwd" };
                        self.state
                            .emit_fmt(format_args!("    {vex}{inst} {mem}, %{out}"));
                    } else {
                        // Duplicate each word into both halves of a dword,
                        // then shift away its low copy. No extra scratch reg.
                        self.state
                            .emit_fmt(format_args!("    {vex}movq {mem}, %{out}"));
                        if self.vex128() {
                            self.state
                                .emit_fmt(format_args!("    vpunpcklwd %{out}, %{out}, %{out}"));
                        } else {
                            self.state
                                .emit_fmt(format_args!("    punpcklwd %{out}, %{out}"));
                        }
                        let shift = if sign { "psrad" } else { "psrld" };
                        if self.vex128() {
                            self.state
                                .emit_fmt(format_args!("    v{shift} $16, %{out}, %{out}"));
                        } else {
                            self.state.emit_fmt(format_args!("    {shift} $16, %{out}"));
                        }
                    }
                    if home.is_some() {
                        self.sse_commit_dest_direct(d, out);
                    } else {
                        self.sse_store_dest(d, out);
                    }
                }
            }
            IntrinsicOp::VecLoadI32x4Pair => {
                // HALF-WIDE dword-pair load: two consecutive dwords into
                // lanes 0/1, upper 64 bits ZEROED (MOVQ xmm, m64 clears
                // the high half in both the legacy and VEX encodings).
                // Home-direct discipline identical to VecLoadI64x2. The
                // load is NEVER elided into a consumer's r/m slot (the
                // VLFOLD match table deliberately does not list it — an
                // 8-byte fold would need width-8 pending machinery, and
                // the half-wide shapes want the explicit pair load).
                let mem = self.vec_mem_operand(&args[0], &args[1], Self::vec_disp_arg(args, 2));
                let mnemonic = if self.vex128() { "vmovq" } else { "movq" };
                let mut loaded_home = false;
                if let Some(d) = dest {
                    if let Some(&reg) = self.reg_assignments.get(&d.0) {
                        if is_xmm_reg(reg) {
                            let name = phys_reg_name(reg);
                            self.state
                                .emit_fmt(format_args!("    {} {}, %{}", mnemonic, mem, name));
                            self.state.vector_values.insert(d.0);
                            self.state.vec_claim_live_reg(d.0, name);
                            self.state.vec_last_store_val = Some(d.0);
                            self.state.vec_last_store_reg = true;
                            self.state.vec_last_store_reg_name = Some(name);
                            loaded_home = true;
                        }
                    }
                }
                if !loaded_home {
                    self.state
                        .emit_fmt(format_args!("    {} {}, %xmm0", mnemonic, mem));
                }
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    if !loaded_home {
                        self.sse_store_dest(d, "xmm0");
                    }
                }
            }
            IntrinsicOp::VecStoreNarrowMaxU8x4 | IntrinsicOp::VecNarrowMaxU8x4 => {
                let store = *op == IntrinsicOp::VecStoreNarrowMaxU8x4;
                assert!(
                    self.isa.sse41 && args.len() == if store { 5 } else { 2 },
                    "joint narrow/max store requires SSE4.1 and five operands"
                );
                let control = checked_vec_control(args.last(), 0..=7, "joint store control");
                self.flush_pending_vec_store_impl();
                self.sse_load_arg(&args[0], "xmm0");
                self.state.invalidate_vec_peephole();
                // Range proof belongs to the producer. In [0,255], signed
                // dword->unsigned word and signed word->unsigned byte packing
                // are exact, and byte-domain max commutes with narrowing.
                if self.vex128() {
                    self.state.emit("    vpackusdw %xmm0, %xmm0, %xmm0");
                    self.state.emit("    vpackuswb %xmm0, %xmm0, %xmm0");
                } else {
                    self.state.emit("    packusdw %xmm0, %xmm0");
                    self.state.emit("    packuswb %xmm0, %xmm0");
                }
                let alpha = control as usize & 3;
                let independent = control & 4 != 0;
                let mut lanes = (0..4).filter(|i| *i != alpha);
                if !independent {
                    lanes.next();
                } // producer duplicated this lane
                for lane in lanes {
                    let mut mask: Vec<u8> = (0..16).collect();
                    mask[alpha] = lane as u8;
                    let label = self.state.get_vec_const_label(&mask);
                    if self.vex128() {
                        self.state
                            .emit_fmt(format_args!("    vpshufb {}(%rip), %xmm0, %xmm1", label));
                        self.state.emit("    vpmaxub %xmm1, %xmm0, %xmm0");
                    } else {
                        self.state.emit("    movdqa %xmm0, %xmm1");
                        self.state
                            .emit_fmt(format_args!("    pshufb {}(%rip), %xmm1", label));
                        self.state.emit("    pmaxub %xmm1, %xmm0");
                    }
                }
                let mnemonic = if self.vex128() { "vmovd" } else { "movd" };
                if store {
                    self.emit_vec_store_addr(args, dest_ptr, mnemonic, "xmm0");
                } else if let Some(d) = dest {
                    self.state
                        .emit_fmt(format_args!("    {} %xmm0, %eax", mnemonic));
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::VecStoreI32x4Pair => {
                // HALF-WIDE dword-pair store: lanes 0/1 of the XMM source
                // as 8 bytes (MOVQ xmm, m64). Mirrors VecStoreI64x2's
                // register-home discipline exactly — the source is the
                // I32x4-family web's value, read through the shared
                // vec_store_source_128 path.
                let src = self.vec_store_source_128(&args[0]);
                let mnemonic = if self.vex128() { "vmovq" } else { "movq" };
                if src != "xmm0" {
                    if let Operand::Value(v) = &args[0] {
                        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                            self.state.pending_vec_store = None;
                        }
                    }
                    // Scratch-only, same reasoning as the canonical path
                    // below: this stores to memory from a register the value
                    // already occupies, so no allocator claim is disturbed.
                    self.state.invalidate_vec_scratch_peephole();
                    self.emit_vec_store_addr(args, dest_ptr, mnemonic, src);
                    return;
                }
                // Is the source in `%xmm0` ITSELF? Both records must name that
                // register, not merely the same value: `last_store_val` alone
                // survives the eviction of an allocator bank, and this arm
                // stores the hard-coded `%xmm0`. A DEFERRED value sits in
                // `%xmm0` with no `*_last_store_*` record at all, which is the
                // same fact recorded elsewhere.
                let in_reg = matches!(&args[0], Operand::Value(v)
                    if self.state.vec_holds_staging_reg(v.0, false));
                if !in_reg {
                    self.flush_pending_vec_store_impl();
                    if let Operand::Value(v) = &args[0] {
                        if let Some(addr) = self.state.resolve_slot_addr(v.0) {
                            if let crate::backend::state::SlotAddr::Direct(slot) = addr {
                                self.state.emit_fmt(format_args!(
                                    "    {} {}, %xmm0",
                                    mnemonic,
                                    self.slot_ref(slot.0)
                                ));
                            }
                        }
                    }
                } else if let Operand::Value(v) = &args[0] {
                    if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                        self.state.pending_vec_store = None;
                    }
                }
                // Scratch-only: this is a store to MEMORY. `vec_mem_operand`
                // and `emit_vec_store_addr` may write GPR addressing scratch
                // (`%rax`/`%rcx`), never a vector bank, so every allocator
                // claim still holds. A full wipe sent each later read of an
                // unrelated live value back to its stack slot.
                self.state.invalidate_vec_scratch_peephole();
                self.emit_vec_store_addr(args, dest_ptr, mnemonic, "xmm0");
            }
            IntrinsicOp::VecPackI32x4Pair => {
                // HALF-WIDE dword-pair gather: two scalar dwords into
                // lanes 0/1 with lanes 2/3 ZERO (movd clears bits 32..127,
                // punpckldq interleaves the low dwords of two
                // zero-uppered registers — [a,0,0,0] ⊕ [b,0,0,0] →
                // [a,b,0,0]). SSE2-exact: no pinsrd dependency.
                //   movd lo, %xmm0
                //   movd hi, %xmm1 ; punpckldq %xmm1, %xmm0
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                let load_lane = |this: &mut Self, arg: &Operand, xmm: &'static str| {
                    if let Operand::Value(v) = arg {
                        if let Some(&reg) = this.reg_assignments.get(&v.0) {
                            if !is_xmm_reg(reg) {
                                this.state.emit_fmt(format_args!(
                                    "    movd %{}, %{}",
                                    phys_reg_name(reg),
                                    xmm
                                ));
                                return;
                            }
                        }
                        if let Some(slot) = this.state.get_slot(v.0) {
                            this.state
                                .out
                                .emit_instr_rbp_reg("    movd", slot.0 as i64, xmm);
                            return;
                        }
                    }
                    this.operand_to_reg(arg, "rax");
                    this.state.emit_fmt(format_args!("    movd %rax, %{}", xmm));
                };
                load_lane(self, &args[0], "xmm0");
                load_lane(self, &args[1], "xmm1");
                self.state.emit("    punpckldq %xmm1, %xmm0");
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    self.sse_store_dest(d, "xmm0");
                }
            }
            IntrinsicOp::VecExtractLaneI64x2 => {
                // Lane → GPR scalar. Lane 0: movq; lane 1: pshufd $0x0E
                // first (SSE2 — no pextrq dependency). Scratch %xmm1 only.
                let lane = match &args[1] {
                    Operand::Const(c) => c.to_i64().unwrap_or(0),
                    _ => 0,
                };
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // REGISTER-SOURCED fast path (the vector-parameter lane
                // read): the staging copy folds into the instruction that
                // reads the home — lane 0 is a direct `movq %home, %rax`,
                // lane 1 one `pshufd` with the home as source.  The
                // pending store was flushed above, so the home content is
                // current.
                if let Some(src) = self.extract_src_xmm(&args[0]) {
                    if lane & 1 != 0 {
                        self.state
                            .emit_fmt(format_args!("    pshufd $0x0E, %{src}, %xmm1"));
                        // The shuffle overwrites %xmm1: every live-register
                        // claim on that bank — including a stale
                        // `sse_last_store_reg` single-entry claim — dies.
                        self.state.vec_evict_bank("xmm1");
                        self.state.sse_last_store_reg = false;
                        self.state.emit("    movq %xmm1, %rax");
                    } else {
                        self.state.emit_fmt(format_args!("    movq %{src}, %rax"));
                    }
                } else {
                    self.sse_load_arg(&args[0], "xmm1");
                    if lane & 1 != 0 {
                        self.state.emit("    pshufd $0x0E, %xmm1, %xmm1");
                    }
                    self.state.emit("    movq %xmm1, %rax");
                }
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::VecExtractLaneF64x2 => {
                // Lane → XMM scalar. Lane 0: identity move; lane 1:
                // pshufd $0x0E. The dest is an ordinary F64 SSE value.
                let lane = match &args[1] {
                    Operand::Const(c) => c.to_i64().unwrap_or(0),
                    _ => 0,
                };
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                let mut handled_fast = false;
                // REGISTER-SOURCED fast path (the nbody d² chain): a
                // homed or live XMM source extracts with ZERO staging —
                // lane 0 IS the register's low double (a direct
                // `movsd %src, DST` stores it), lane 1 is one pshufd.
                // The generic path below pays movdqa+movapd copies and a
                // slot round trip that sit directly on the d² dependency
                // chain of every vectorized pair loop.
                if let Operand::Value(v) = &args[0] {
                    let src_reg = self
                        .reg_assignments
                        .get(&v.0)
                        .copied()
                        .filter(|r| is_xmm_reg(*r))
                        .map(phys_reg_name)
                        .or_else(|| self.state.vec_live_xmm(v.0));
                    if let Some(src_name) = src_reg {
                        if let Some(d) = dest {
                            let dst_home = self.dest_xmm_home_name(d);
                            if lane & 1 == 0 {
                                match dst_home {
                                    Some(h) if h != src_name => {
                                        self.state.emit_fmt(format_args!(
                                            "    movapd %{}, %{}",
                                            src_name, h
                                        ));
                                        self.note_inplace_compute(
                                            self.reg_assignments.get(&d.0).copied().unwrap(),
                                            d.0,
                                        );
                                        self.state.reg_cache.invalidate_acc();
                                    }
                                    Some(_) => {
                                        self.state.reg_cache.invalidate_acc();
                                    }
                                    None => {
                                        if let Some(crate::backend::state::SlotAddr::Direct(slot)) =
                                            self.state.resolve_slot_addr(d.0)
                                        {
                                            self.state.emit_fmt(format_args!(
                                                "    movsd %{}, {}",
                                                src_name,
                                                self.slot_ref(slot.0)
                                            ));
                                            self.state.sse_last_store_slot = Some(slot.0);
                                        } else {
                                            self.state.emit_fmt(format_args!(
                                                "    movapd %{}, %xmm0",
                                                src_name
                                            ));
                                            self.store_xmm0_fp_dest(d, IrType::F64);
                                        }
                                    }
                                }
                            } else {
                                match dst_home {
                                    Some(h) => {
                                        self.state.emit_fmt(format_args!(
                                            "    pshufd $0x0E, %{}, %{}",
                                            src_name, h
                                        ));
                                        self.note_inplace_compute(
                                            self.reg_assignments.get(&d.0).copied().unwrap(),
                                            d.0,
                                        );
                                        self.state.reg_cache.invalidate_acc();
                                    }
                                    None => {
                                        self.state.emit_fmt(format_args!(
                                            "    pshufd $0x0E, %{}, %xmm0",
                                            src_name
                                        ));
                                        self.store_xmm0_fp_dest(d, IrType::F64);
                                    }
                                }
                            }
                            handled_fast = true;
                        }
                    }
                }
                if !handled_fast {
                    self.sse_load_arg(&args[0], "xmm1");
                    if lane & 1 != 0 {
                        self.state.emit("    pshufd $0x0E, %xmm1, %xmm1");
                    }
                    if let Some(d) = dest {
                        self.store_f64_lane_dest(d);
                    }
                }
            }
            IntrinsicOp::VecExtractLaneI64x4 => {
                // Lane → GPR scalar from a 256-bit source. The relevant
                // 128-bit half lands in %xmm1 (XMM alias of the YMM home,
                // vextracti128 for the high half, or a direct half-slot
                // load); then the I64x2 lane finish (odd lanes via
                // pshufd). Scratch: %xmm1 only — an XMM home is read,
                // never written.
                let lane = match &args[1] {
                    Operand::Const(c) => c.to_i64().unwrap_or(0),
                    _ => 0,
                };
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                if self.stage_256_half_to_xmm1(&args[0], (lane / 2) as usize) {
                    if lane & 1 != 0 {
                        self.state.emit("    pshufd $0x0E, %xmm1, %xmm1");
                    }
                    self.state.emit("    movq %xmm1, %rax");
                    if let Some(d) = dest {
                        self.store_rax_to(d);
                    }
                } else {
                    // No home/live register/slot held the value: the def
                    // was elided by VLFOLD. Materialize the pending load
                    // and retry once.
                    self.materialize_pending_memfold();
                    if self.stage_256_half_to_xmm1(&args[0], (lane / 2) as usize) {
                        if lane & 1 != 0 {
                            self.state.emit("    pshufd $0x0E, %xmm1, %xmm1");
                        }
                        self.state.emit("    movq %xmm1, %rax");
                        if let Some(d) = dest {
                            self.store_rax_to(d);
                        }
                    } else {
                        // Backend contract violation: every consumed
                        // vector value is register-homed, live-held, or
                        // slot-homed (VLFOLD materialization covers the
                        // elided-load case). Emitting nothing would be a
                        // SILENT MISCOMPILE — the dest would keep stale
                        // bits. Refuse loudly instead.
                        panic!(
                            "VecExtractLaneI64x4: source has no register/live/slot home (lane {lane})"
                        );
                    }
                }
            }
            IntrinsicOp::VecExtractLaneF64x4 => {
                // Lane → XMM scalar from a 256-bit source: the same
                // half-selection, then the F64x2 finish. The dest is an
                // ordinary F64 SSE value.
                let lane = match &args[1] {
                    Operand::Const(c) => c.to_i64().unwrap_or(0),
                    _ => 0,
                };
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                if self.stage_256_half_to_xmm1(&args[0], (lane / 2) as usize) {
                    if lane & 1 != 0 {
                        self.state.emit("    pshufd $0x0E, %xmm1, %xmm1");
                    }
                    if let Some(d) = dest {
                        self.store_f64_lane_dest(d);
                    }
                } else {
                    self.materialize_pending_memfold();
                    if self.stage_256_half_to_xmm1(&args[0], (lane / 2) as usize) {
                        if lane & 1 != 0 {
                            self.state.emit("    pshufd $0x0E, %xmm1, %xmm1");
                        }
                        if let Some(d) = dest {
                            self.store_f64_lane_dest(d);
                        }
                    } else {
                        panic!(
                            "VecExtractLaneF64x4: source has no register/live/slot home (lane {lane})"
                        );
                    }
                }
            }
            IntrinsicOp::VecExtractLaneF32x4 => {
                // Lane → F32 scalar from a 128-bit source: stage into
                // %xmm1, select the dword (lane 0 needs no shuffle), and
                // store with the 4-byte movss discipline.
                let lane = match &args[1] {
                    Operand::Const(c) => c.to_i64().unwrap_or(0),
                    _ => 0,
                };
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // REGISTER-SOURCED non-zero lane: the dword select reads
                // the home directly instead of a staging copy first.
                // Lane 0 keeps the staging path — `store_f32_lane_dest`
                // reads %xmm1 and the copy is the cheapest way there.
                match self.extract_src_xmm(&args[0]) {
                    Some(src) if lane != 0 => {
                        self.state
                            .emit_fmt(format_args!("    pshufd ${}, %{src}, %xmm1", lane & 3));
                        // %xmm1 overwritten: bank claims and the stale
                        // single-entry last-store claim both die.
                        self.state.vec_evict_bank("xmm1");
                        self.state.sse_last_store_reg = false;
                    }
                    _ => {
                        self.sse_load_arg(&args[0], "xmm1");
                        if lane != 0 {
                            self.state
                                .emit_fmt(format_args!("    pshufd ${}, %xmm1, %xmm1", lane & 3));
                        }
                    }
                }
                if let Some(d) = dest {
                    self.store_f32_lane_dest(d);
                }
            }
            IntrinsicOp::VecExtractLaneF32x8 => {
                // Lane → F32 scalar from a 256-bit source: half staging
                // (4 dwords per half), in-half dword select, movss store.
                let lane = match &args[1] {
                    Operand::Const(c) => c.to_i64().unwrap_or(0),
                    _ => 0,
                };
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                if self.stage_256_half_to_xmm1(&args[0], (lane / 4) as usize) {
                    if lane & 3 != 0 {
                        self.state
                            .emit_fmt(format_args!("    pshufd ${}, %xmm1, %xmm1", lane & 3));
                    }
                    if let Some(d) = dest {
                        self.store_f32_lane_dest(d);
                    }
                } else {
                    self.materialize_pending_memfold();
                    if self.stage_256_half_to_xmm1(&args[0], (lane / 4) as usize) {
                        if lane & 3 != 0 {
                            self.state
                                .emit_fmt(format_args!("    pshufd ${}, %xmm1, %xmm1", lane & 3));
                        }
                        if let Some(d) = dest {
                            self.store_f32_lane_dest(d);
                        }
                    } else {
                        panic!(
                            "VecExtractLaneF32x8: source has no register/live/slot home (lane {lane})"
                        );
                    }
                }
            }
            IntrinsicOp::VecExtractLaneI32x8 => {
                // Lane → GPR scalar from a 256-bit source: half staging
                // (4 dwords per half), then the I32x4 finish — pextrd on
                // SSE4.1 hosts, pshufd+movd on the SSE2 baseline.
                let lane = match &args[1] {
                    Operand::Const(c) => c.to_i64().unwrap_or(0),
                    _ => 0,
                };
                let in_half = lane & 3;
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                let finish = |this: &mut Self| {
                    if this.isa.sse41 {
                        this.state
                            .emit_fmt(format_args!("    pextrd ${}, %xmm1, %eax", in_half));
                    } else {
                        if in_half != 0 {
                            this.state
                                .emit_fmt(format_args!("    pshufd ${}, %xmm1, %xmm1", in_half));
                        }
                        this.state.emit("    movd %xmm1, %eax");
                    }
                    if let Some(d) = &dest {
                        this.store_rax_to(d);
                    }
                };
                if self.stage_256_half_to_xmm1(&args[0], (lane / 4) as usize) {
                    finish(self);
                } else {
                    self.materialize_pending_memfold();
                    if self.stage_256_half_to_xmm1(&args[0], (lane / 4) as usize) {
                        finish(self);
                    } else {
                        panic!(
                            "VecExtractLaneI32x8: source has no register/live/slot home (lane {lane})"
                        );
                    }
                }
            }
            IntrinsicOp::VecExtractLaneI16x8 => {
                // Lane → GPR scalar from a 128-bit halfword source:
                // `pextrw` (SSE2 baseline — no SSE4.1 dependency), then
                // the canonical GPR-value store.
                let lane = match &args[1] {
                    Operand::Const(c) => c.to_i64().unwrap_or(0),
                    _ => 0,
                };
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                self.sse_load_arg(&args[0], "xmm1");
                self.state
                    .emit_fmt(format_args!("    pextrw ${}, %xmm1, %eax", lane & 7));
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::VecExtractLaneI16x16 => {
                // Lane → GPR scalar from a 256-bit halfword source: half
                // staging (8 words per half) then pextrw of the in-half
                // lane.
                let lane = match &args[1] {
                    Operand::Const(c) => c.to_i64().unwrap_or(0),
                    _ => 0,
                };
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                if self.stage_256_half_to_xmm1(&args[0], (lane / 8) as usize) {
                    self.state
                        .emit_fmt(format_args!("    pextrw ${}, %xmm1, %eax", lane & 7));
                    if let Some(d) = dest {
                        self.store_rax_to(d);
                    }
                } else {
                    self.materialize_pending_memfold();
                    if self.stage_256_half_to_xmm1(&args[0], (lane / 8) as usize) {
                        self.state
                            .emit_fmt(format_args!("    pextrw ${}, %xmm1, %eax", lane & 7));
                        if let Some(d) = dest {
                            self.store_rax_to(d);
                        }
                    } else {
                        panic!(
                            "VecExtractLaneI16x16: source has no register/live/slot home (lane {lane})"
                        );
                    }
                }
            }
            IntrinsicOp::VecAddI64x4 => {
                // 4×I64 lane add (`vpaddq`): a plain commutative 3-operand
                // VEX binary — lane-agnostic, so the shared emitter's
                // home/memfold/all-homed paths apply unchanged.  Used by the
                // byte-predicate counting reduction to accumulate the four
                // `vpsadbw` partial sums.
                if let Some(d) = result_dest(dest, dest_ptr) {
                    self.emit_avx_binary_256(d, args, "vpaddq", true);
                }
            }
            // BlendPs256: the register-form result (`dest`) reaches the shared
            // 3-operand FP emitter with the resolved result value; the
            // `dest_ptr` form is routed there by `emit_simd_op` as before.
            IntrinsicOp::BlendPs256 => {
                if let Some(dptr) = result_dest(dest, dest_ptr) {
                    self.emit_avx_fp_256_op(dptr, op, args);
                }
            }
            IntrinsicOp::VecSadbwU8x32 => {
                // Sum of absolute byte differences (`vpsadbw`): commutative
                // 3-operand VEX binary over the byte lanes, producing four
                // u64 group sums per YMM.  The counting reduction pairs it
                // with an all-zero vector, so 0/1 byte lanes become exact
                // per-group counts.
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpsadbw", true);
                }
            }
            IntrinsicOp::VecMaddubsU8x32 => {
                // Unsigned×signed byte pair multiply-add (`vpmaddubsw`):
                // NON-commutative 3-operand VEX binary.  AT&T
                // `vpmaddubsw r/m, reg, dst` takes the SIGNED weights in
                // the r/m (first textual) slot = IR args[1], the unsigned
                // byte stream in the register slot = IR args[0]; operand
                // order is preserved by `commutative = false` so the two
                // roles can never swap (a swap would feed the byte stream
                // to the signed multiplier and the weights to the unsigned
                // one — a silent miscompile class).
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpmaddubsw", false);
                }
            }
            IntrinsicOp::VecMaddwdI16x16 => {
                // Word pair multiply-add (`vpmaddwd`): the Adler-32 epic
                // sums the maddubs word products with an all-ones table
                // into dword lanes.
                //
                // COMMUTATIVE, unlike its `maddubs` neighbour above.  PMADDWD
                // multiplies two SIGNED word streams and adds the adjacent
                // products, so exchanging the sources cannot change a lane
                // (SDM: tmp1 = src1.w0 * src2.w0, tmp2 = src1.w1 * src2.w1).
                // This arm used to inherit `commutative = false` "for the same
                // discipline as maddubs", but that discipline exists only
                // because maddubs' two sources have DIFFERENT signedness.
                // Here it bought nothing and cost the left-operand memory
                // fold on every `pmaddwd` whose first source was foldable
                // (SA-36).  The 512-bit twin already passed `true`; the new
                // check_simd_commutativity_agreement gate pins all widths.
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpmaddwd", true);
                }
            }
            IntrinsicOp::VecConstI8x32 => {
                // 32-byte .rodata constant vector (Adler-32 epic: the
                // `[32, 31, ..., 1]` weight table, the i16 ones table, the
                // lane-0 seed mask).  The byte pattern is deduplicated
                // through the shared `.LCVEC` const pool (the v6 FP-neg
                // infrastructure), then materialised like VecZeroI64x4:
                // straight into a register home when the web allocated one,
                // otherwise through the %ymm0 scratch + slot store.
                // Args MUST be exactly 32 const bytes — anything else is an
                // IR-construction bug, never a silent default.
                assert!(
                    args.len() == 32,
                    "VecConstI8x32: expected 32 const byte args, got {}",
                    args.len()
                );
                let mut bytes = [0u8; 32];
                for (i, slot) in bytes.iter_mut().enumerate() {
                    let byte = match &args[i] {
                        Operand::Const(c) => c.to_i64(),
                        _ => None,
                    };
                    let Some(byte) = byte else {
                        panic!(
                            "VecConstI8x32: arg {} is not a constant (IR construction bug)",
                            i
                        );
                    };
                    assert!(
                        (-128..=127).contains(&byte),
                        "VecConstI8x32: arg {} = {} out of byte range",
                        i,
                        byte
                    );
                    *slot = byte as u8;
                }
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                let label = self.state.get_vec_const_label(&bytes);
                let mem = format!("{}(%rip)", label);
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    if let Some(&reg) = self.reg_assignments.get(&d.0).filter(|r| is_xmm_reg(**r)) {
                        let name = phys_reg_name_256(reg);
                        self.state
                            .emit_fmt(format_args!("    vmovdqu {}, %{}", mem, name));
                        self.state.vec_claim_live_reg(d.0, name);
                        self.state.vec_last_store_val = Some(d.0);
                        self.state.vec_last_store_reg = true;
                        self.state.vec_last_store_reg_name = Some(name);
                    } else {
                        self.state
                            .emit_fmt(format_args!("    vmovdqu {}, %ymm0", mem));
                        self.avx_store_dest(d);
                    }
                }
            }
            IntrinsicOp::VecHorizontalAddI64x4 => {
                // 4×I64 YMM → one I64 scalar: extract the high 128 bits,
                // fold the four lanes down pairwise, land the result in
                // %rax.  `vpsadbw` accumulators are u64, so the counting
                // reduction's totals (bounded by the element count) stay
                // exact; the movq is a plain 64-bit move of lane 0.
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                self.avx_load_arg(&args[0]);
                // VEXTRACTI128's destination is an XMM register: the former
                // `%ymm1` spelling was accepted only by the integrated
                // assembler and made `-S` output unassemblable by GNU as.
                // Only the low 128 bits feed the rest of the fold, so the
                // add is 128-bit as well.
                self.state.emit_fmt(format_args!(
                    "    {} $1, %ymm0, %xmm1",
                    crate::backend::x86_common::vextract128_name(self.avx2_enabled)
                ));
                self.state.emit("    vpaddq %xmm1, %xmm0, %xmm0");
                self.state.emit("    vpshufd $0xEE, %xmm0, %xmm1");
                self.state.emit("    vpaddq %xmm1, %xmm0, %xmm0");
                self.state.emit("    movq %xmm0, %rax");
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::VecMulF64x4 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vmulpd", true);
                }
            }
            IntrinsicOp::VecMulF64x2 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "mulpd");
                }
            }
            IntrinsicOp::VecSubF64x4 => {
                if let Some(d) = dest {
                    // Non-commutative: preserve operand order.
                    self.emit_avx_binary_256(d, args, "vsubpd", false);
                }
            }
            IntrinsicOp::VecSubF64x2 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "subpd");
                }
            }
            IntrinsicOp::VecSubF32x8 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vsubps", false);
                }
            }
            IntrinsicOp::VecXorF32x8 => {
                if let Some(d) = dest {
                    // Bitwise lane XOR — commutative, pure, and the exact
                    // packed spelling of FP sign-bit manipulation idioms
                    // (see the IR enum doc on `VecXorF32x8`).
                    if !self.try_emit_bitwise_lane_const(d, args, 4, true, "vxorps") {
                        self.emit_avx_binary_256(d, args, "vxorps", true);
                    }
                }
            }
            IntrinsicOp::VecXorF64x4 => {
                if let Some(d) = dest {
                    if !self.try_emit_bitwise_lane_const(d, args, 8, true, "vxorpd") {
                        self.emit_avx_binary_256(d, args, "vxorpd", true);
                    }
                }
            }
            IntrinsicOp::VecXorF32x4 => {
                if let Some(d) = dest {
                    if !self.try_emit_bitwise_lane_const(d, args, 4, false, "vxorps") {
                        self.emit_sse_binary_128(d, args, "xorps");
                    }
                }
            }
            IntrinsicOp::VecXorF64x2 => {
                if let Some(d) = dest {
                    if !self.try_emit_bitwise_lane_const(d, args, 8, false, "vxorpd") {
                        self.emit_sse_binary_128(d, args, "xorpd");
                    }
                }
            }
            IntrinsicOp::VecSubF32x4 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "subps");
                }
            }
            IntrinsicOp::VecDivF64x4 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vdivpd", false);
                }
            }
            IntrinsicOp::VecDivF64x2 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "divpd");
                }
            }
            IntrinsicOp::VecDivF32x8 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vdivps", false);
                }
            }
            IntrinsicOp::VecDivF32x4 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "divps");
                }
            }
            // Packed min/max. `commutative = false` is a correctness
            // requirement, not a tuning choice: MINPS/MAXPS return the SECOND
            // source on unordered or both-zero lanes, so `min(a, b)` and
            // `min(b, a)` differ for NaN and ±0 exactly like the C ternaries
            // `a < b ? a : b` vs `b < a ? b : a` they implement.  The binary
            // helper's non-commutative path emits `op args[1], args[0], dst`
            // (VEX) / `op args[1], args[0]` (SSE), i.e. dst = op(args[0],
            // args[1]) with args[1] as the returned-on-unordered source.
            IntrinsicOp::VecMinF32x8 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vminps", false);
                }
            }
            IntrinsicOp::VecMaxF32x8 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vmaxps", false);
                }
            }
            IntrinsicOp::VecMinF64x4 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vminpd", false);
                }
            }
            IntrinsicOp::VecMaxF64x4 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vmaxpd", false);
                }
            }
            IntrinsicOp::VecMinF32x4 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "minps");
                }
            }
            IntrinsicOp::VecMaxF32x4 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "maxps");
                }
            }
            IntrinsicOp::VecMinF64x2 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "minpd");
                }
            }
            IntrinsicOp::VecMaxF64x2 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "maxpd");
                }
            }
            IntrinsicOp::VecCmpF32x8 | IntrinsicOp::VecCmpF64x4 => {
                if let Some(d) = dest {
                    let inst = if matches!(op, IntrinsicOp::VecCmpF32x8) {
                        "vcmpps"
                    } else {
                        "vcmppd"
                    };
                    self.emit_avx_cmp_256(d, args, inst);
                }
            }
            IntrinsicOp::VecCmpF32x4 | IntrinsicOp::VecCmpF64x2 => {
                if let Some(d) = dest {
                    let inst = if matches!(op, IntrinsicOp::VecCmpF32x4) {
                        "cmpps"
                    } else {
                        "cmppd"
                    };
                    self.emit_sse_cmp_128(d, args, inst);
                }
            }
            IntrinsicOp::VecBlendvF32x8 | IntrinsicOp::VecBlendvF64x4 => {
                if let Some(d) = dest {
                    let inst = if matches!(op, IntrinsicOp::VecBlendvF32x8) {
                        "vblendvps"
                    } else {
                        "vblendvpd"
                    };
                    self.emit_avx_blendv_256(d, args, inst);
                }
            }
            IntrinsicOp::VecBlendvF32x4 | IntrinsicOp::VecBlendvF64x2 => {
                if let Some(d) = dest {
                    let domain = if matches!(op, IntrinsicOp::VecBlendvF32x4) {
                        BlendvDomain::Ps
                    } else {
                        BlendvDomain::Pd
                    };
                    self.emit_sse_blendv_128(d, args, domain);
                }
            }
            IntrinsicOp::VecBlendvI32x8 => {
                if let Some(d) = dest {
                    // vblendvps is a bitwise dword-lane select keyed on the
                    // mask lane's sign bit — payload bits are copied
                    // verbatim, so the FP mnemonic is exact on I32/U32.
                    self.emit_avx_blendv_256(d, args, "vblendvps");
                }
            }
            IntrinsicOp::VecBlendvI8x32 => {
                if let Some(d) = dest {
                    // vpblendvb has the same operand semantics as
                    // vblendvps at byte granularity: each mask byte's sign
                    // bit selects the lane's source, payload copied
                    // verbatim — exact on I8/U8 payloads.
                    self.emit_avx_blendv_256(d, args, "vpblendvb");
                }
            }
            IntrinsicOp::VecBlendvI32x4 => {
                if let Some(d) = dest {
                    // Dword lanes: the vblendvps sign-bit select is exact
                    // at the lane granularity under SSE4.1+AVX2.
                    // VEX select: `vblendvps` and `vpblendvb` are
                    // VEX.128.66.0F3A.W0 4A / 4C -- plain AVX, not AVX2 (see
                    // the gate note in `emit_sse_blendv_128`).  Requiring
                    // `-mavx2` here made a `-mavx -mno-avx2` target pay the
                    // bitwise triple for a blend AVX encodes in one
                    // instruction.
                    if self.isa.avx {
                        self.emit_blendv_128_vex(d, args, "vblendvps");
                    } else {
                        self.emit_sse_blendv_128_int(d, args);
                    }
                }
            }
            IntrinsicOp::VecCmpI32x8 | IntrinsicOp::VecCmpI32x4 => {
                if let Some(d) = dest {
                    let avx2 = matches!(op, IntrinsicOp::VecCmpI32x8);
                    self.emit_int_cmp(d, args, avx2, IntCmpLane::Dword);
                }
            }
            IntrinsicOp::VecCmpI64x4 | IntrinsicOp::VecCmpI64x2 => {
                if let Some(d) = dest {
                    let avx2 = matches!(op, IntrinsicOp::VecCmpI64x4);
                    self.emit_int_cmp(d, args, avx2, IntCmpLane::Qword);
                }
            }
            // ---- Byte-lane (I8/U8) map ops -------------------------------
            //
            // 32 elements per YMM instead of the 8 an `int`-promoted tree
            // gets.  Each of these reuses the SAME defer-aware helper as its
            // dword twin, so the all-homed three-operand VEX fast paths, the
            // VLFOLD memory folding and the deferred-store discipline apply
            // unchanged.
            IntrinsicOp::VecCmpI8x32 | IntrinsicOp::VecCmpI8x16 => {
                if let Some(d) = dest {
                    let avx2 = matches!(op, IntrinsicOp::VecCmpI8x32);
                    self.emit_int_cmp(d, args, avx2, IntCmpLane::Byte);
                }
            }
            IntrinsicOp::VecAddI8x32 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpaddb", true);
                }
            }
            IntrinsicOp::VecAddI8x16 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "paddb");
                }
            }
            // Subtract is NON-commutative: `dest = src1 - src2`, and only the
            // src2 slot may carry a folded memory operand.
            IntrinsicOp::VecSubI8x32 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpsubb", false);
                }
            }
            IntrinsicOp::VecSubI8x16 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "psubb");
                }
            }
            // Unsigned byte min/max are SSE2 baseline instructions (unlike
            // the dword forms, which need SSE4.1), so the byte clamp idiom
            // lowers to two instructions on EVERY x86-64 target.
            IntrinsicOp::VecMinU8x32 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpminub", true);
                }
            }
            IntrinsicOp::VecMinU8x16 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "pminub");
                }
            }
            IntrinsicOp::VecMaxU8x32 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpmaxub", true);
                }
            }
            IntrinsicOp::VecMaxU8x16 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "pmaxub");
                }
            }
            // Signed byte min/max are SSE4.1 (`pminsb`/`pmaxsb`), so unlike
            // the unsigned pair they exist only on the AVX2 path; the 128-bit
            // baseline keeps the compare+blend form the demotion emits when
            // this op is unavailable.
            IntrinsicOp::VecMinI8x32 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpminsb", true);
                }
            }
            IntrinsicOp::VecMaxI8x32 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpmaxsb", true);
                }
            }
            // ---- Word-lane (I16/U16) map ops -----------------------------
            IntrinsicOp::VecCmpI16x16 | IntrinsicOp::VecCmpI16x8 => {
                if let Some(d) = dest {
                    let avx2 = matches!(op, IntrinsicOp::VecCmpI16x16);
                    self.emit_int_cmp(d, args, avx2, IntCmpLane::Word);
                }
            }
            IntrinsicOp::VecAddI16x16 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpaddw", true);
                }
            }
            IntrinsicOp::VecAddI16x8 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "paddw");
                }
            }
            IntrinsicOp::VecSubI16x16 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpsubw", false);
                }
            }
            IntrinsicOp::VecSubI16x8 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "psubw");
                }
            }
            IntrinsicOp::VecSubSatU16x16 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpsubusw", false);
                }
            }
            IntrinsicOp::VecSubSatU16x8 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "psubusw");
                }
            }
            // Words DO have a packed multiply (bytes do not); `pmullw` keeps
            // the low half, which is exact for both signednesses.
            IntrinsicOp::VecMulI16x16 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpmullw", true);
                }
            }
            IntrinsicOp::VecMulI16x8 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "pmullw");
                }
            }
            // Signed word min/max are SSE2 BASELINE (unlike both the byte and
            // the dword signed forms), so both widths have them.
            IntrinsicOp::VecMinI16x16 => {
                if let Some(d) = result_dest(dest, dest_ptr) {
                    self.emit_avx_binary_256(d, args, "vpminsw", true);
                }
            }
            IntrinsicOp::VecMinI16x8 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "pminsw");
                }
            }
            IntrinsicOp::VecMinU32x4 | IntrinsicOp::VecMaxU32x4 => {
                assert!(self.isa.sse41, "unsigned dword min/max requires SSE4.1");
                if let Some(d) = dest {
                    let inst = if *op == IntrinsicOp::VecMaxU32x4 {
                        "pmaxud"
                    } else {
                        "pminud"
                    };
                    self.emit_sse_binary_128(d, args, inst);
                }
            }
            IntrinsicOp::VecSminI32x4 => {
                if let Some(d) = dest {
                    self.emit_sminmax_i32x4(d, args, false);
                }
            }
            IntrinsicOp::VecSmaxI32x4 => {
                if let Some(d) = dest {
                    self.emit_sminmax_i32x4(d, args, true);
                }
            }
            IntrinsicOp::VecMaxI16x16 => {
                if let Some(d) = result_dest(dest, dest_ptr) {
                    self.emit_avx_binary_256(d, args, "vpmaxsw", true);
                }
            }
            IntrinsicOp::VecMaxI16x8 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "pmaxsw");
                }
            }
            // SSE4.1 unsigned word extrema at 128 bits: one `pminuw`/`pmaxuw`,
            // the twins of `VecMinU16x16`/`VecMaxU16x16` (and of the unsigned
            // dword pair above).  The SSE2 saturating-difference identity this
            // replaces cost two uops per operation.
            IntrinsicOp::VecMinU16x8 | IntrinsicOp::VecMaxU16x8 => {
                assert!(self.isa.sse41, "unsigned word min/max requires SSE4.1");
                if let Some(d) = result_dest(dest, dest_ptr) {
                    let inst = if *op == IntrinsicOp::VecMaxU16x8 {
                        "pmaxuw"
                    } else {
                        "pminuw"
                    };
                    self.emit_sse_binary_128(d, args, inst);
                }
            }
            // SSE4.1 signed BYTE extrema at 128 bits.  The 256-bit pair lives
            // with the AVX2 byte family above; these are the `pminsb`/
            // `pmaxsb` twins `_mm_min_epi8`/`_mm_max_epi8` route to.  Without
            // them the header computed the same function as a 16-iteration
            // scalar loop, which the SLP vectorizer could only recover as
            // `vpcmpgtb` + `vpblendvb`.
            IntrinsicOp::VecMinI8x16 => {
                if let Some(d) = dest {
                    self.emit_sminmax_i8x16(d, args, false);
                }
            }
            IntrinsicOp::VecMaxI8x16 => {
                if let Some(d) = dest {
                    self.emit_sminmax_i8x16(d, args, true);
                }
            }
            // The six SSE2 singles that had no register twin (RH-11): each is
            // one instruction, and each operand order below is the C-level
            // one, because several of these are NOT commutative or NOT
            // symmetric in their arguments (`pandn` negates args[0];
            // `packsswb`'s low half comes from args[0]; `punpcklbw`
            // interleaves low bytes in operand order).
            IntrinsicOp::VecAndNotI32x4 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "pandn");
                }
            }
            IntrinsicOp::VecAvgU8x16 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "pavgb");
                }
            }
            IntrinsicOp::VecMulHiU16x8 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "pmulhuw");
                }
            }
            IntrinsicOp::VecAddSatI8x16 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "paddsb");
                }
            }
            IntrinsicOp::VecPacksswbI16x8 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "packsswb");
                }
            }
            IntrinsicOp::VecUnpackLoI8x16 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "punpcklbw");
                }
            }
            IntrinsicOp::VecAndNotI32x8 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpandn", false);
                }
            }
            IntrinsicOp::VecUnpackLoI8x32 => {
                if let Some(d) = dest {
                    // Per-128-bit-lane interleave, like the intrinsic itself.
                    self.emit_avx_binary_256(d, args, "vpunpcklbw", false);
                }
            }
            // BB-SLP packed lane shifts by a uniform constant. The VEX
            // immediate forms are three-operand; the SSE2 forms are
            // destructive (the emitters stage through the destination
            // home or %xmm0). Per-family amount bounds live HERE, where
            // the lane width is known: 15 (word), 31 (dword), 63 (qword).
            IntrinsicOp::VecShlI16x16 => {
                if let Some(d) = dest {
                    self.emit_avx_shift_imm_256(d, args, "vpsllw", 15);
                }
            }
            IntrinsicOp::VecShlI16x8 => {
                if let Some(d) = dest {
                    self.emit_sse_shift_imm_128(d, args, "psllw", 15);
                }
            }
            IntrinsicOp::VecLShrI16x16 => {
                if let Some(d) = dest {
                    self.emit_avx_shift_imm_256(d, args, "vpsrlw", 15);
                }
            }
            IntrinsicOp::VecLShrI16x8 => {
                if let Some(d) = dest {
                    self.emit_sse_shift_imm_128(d, args, "psrlw", 15);
                }
            }
            IntrinsicOp::VecAShrI16x16 => {
                if let Some(d) = dest {
                    self.emit_avx_shift_imm_256(d, args, "vpsraw", 15);
                }
            }
            IntrinsicOp::VecAShrI16x8 => {
                if let Some(d) = dest {
                    self.emit_sse_shift_imm_128(d, args, "psraw", 15);
                }
            }
            IntrinsicOp::VecShlI32x8 => {
                if let Some(d) = dest {
                    self.emit_avx_shift_imm_256(d, args, "vpslld", 31);
                }
            }
            IntrinsicOp::VecShlI32x4 => {
                if let Some(d) = dest {
                    self.emit_sse_shift_imm_128(d, args, "pslld", 31);
                }
            }
            IntrinsicOp::VecLShrI32x8 => {
                if let Some(d) = dest {
                    self.emit_avx_shift_imm_256(d, args, "vpsrld", 31);
                }
            }
            IntrinsicOp::VecLShrI32x4 => {
                if let Some(d) = dest {
                    self.emit_sse_shift_imm_128(d, args, "psrld", 31);
                }
            }
            IntrinsicOp::VecAShrI32x8 => {
                if let Some(d) = dest {
                    self.emit_avx_shift_imm_256(d, args, "vpsrad", 31);
                }
            }
            IntrinsicOp::VecAShrI32x4 => {
                if let Some(d) = dest {
                    self.emit_sse_shift_imm_128(d, args, "psrad", 31);
                }
            }
            IntrinsicOp::VecShlI64x4 => {
                if let Some(d) = dest {
                    self.emit_avx_shift_imm_256(d, args, "vpsllq", 63);
                }
            }
            IntrinsicOp::VecShlI64x2 => {
                if let Some(d) = dest {
                    self.emit_sse_shift_imm_128(d, args, "psllq", 63);
                }
            }
            IntrinsicOp::VecLShrI64x4 => {
                if let Some(d) = dest {
                    self.emit_avx_shift_imm_256(d, args, "vpsrlq", 63);
                }
            }
            IntrinsicOp::VecLShrI64x2 => {
                if let Some(d) = dest {
                    self.emit_sse_shift_imm_128(d, args, "psrlq", 63);
                }
            }
            // Unsigned word min/max are SSE4.1, hence AVX2-only here.
            IntrinsicOp::VecMinU16x16 => {
                if let Some(d) = result_dest(dest, dest_ptr) {
                    self.emit_avx_binary_256(d, args, "vpminuw", true);
                }
            }
            IntrinsicOp::VecMaxU16x16 => {
                if let Some(d) = result_dest(dest, dest_ptr) {
                    self.emit_avx_binary_256(d, args, "vpmaxuw", true);
                }
            }
            // A word compare sets all 16 bits of its lane, so both bytes of
            // every lane carry the same sign bit and the per-BYTE blend is
            // exact at word granularity.
            IntrinsicOp::VecBlendvI16x16 => {
                if let Some(d) = dest {
                    self.emit_avx_blendv_256(d, args, "vpblendvb");
                }
            }
            IntrinsicOp::VecBlendvI16x8 => {
                if let Some(d) = dest {
                    // Word lanes: `vpblendvb` consults the sign bit of
                    // EVERY BYTE, and a word-compare mask sets all 16 bits
                    // of its lane — both bytes carry the same value, so
                    // the per-byte select is word-atomic and exact. The
                    // DWORD `vblendvps` would read only the HIGH word's
                    // mask into bits 31 of each dword — wrong whenever a
                    // dword's two word lanes disagree.
                    // VEX select: `vblendvps` and `vpblendvb` are
                    // VEX.128.66.0F3A.W0 4A / 4C -- plain AVX, not AVX2 (see
                    // the gate note in `emit_sse_blendv_128`).  Requiring
                    // `-mavx2` here made a `-mavx -mno-avx2` target pay the
                    // bitwise triple for a blend AVX encodes in one
                    // instruction.
                    if self.isa.avx {
                        self.emit_blendv_128_vex(d, args, "vpblendvb");
                    } else {
                        self.emit_sse_blendv_128_int(d, args);
                    }
                }
            }
            IntrinsicOp::VecBroadcastI16x16 => {
                // Zero splat: one vpxor instead of the staged chain (the
                // families with no VecZero intrinsic honor the same
                // is_zero contract emitter-locally).
                if !self.try_zero_splat(args, dest, true)
                    && !self.try_all_ones_splat(args, dest, true)
                    && !self.try_const_splat_load(args, dest, 2, true)
                {
                    self.flush_pending_vec_store_impl();
                    self.state.invalidate_vec_peephole();
                    self.operand_to_reg(&args[0], "rax");
                    if self.avx2_enabled {
                        self.state.emit("    movd %eax, %xmm0");
                        self.state.emit("    vpbroadcastw %xmm0, %ymm0");
                    } else {
                        self.emit_avx1_splat_from_gpr(
                            crate::backend::x86_common::SplatLane::B2,
                            ("xmm0", "ymm0"),
                        );
                    }
                    if let Some(d) = dest {
                        self.state.vector_values.insert(d.0);
                        self.avx_store_dest(d);
                        self.flush_pending_vec_store_impl();
                    }
                }
            }
            IntrinsicOp::VecBroadcastI16x8 => {
                // Zero splat then all-ones: one instruction each instead of
                // the staged movd/punpcklwd/pshufd chain.
                if !self.try_zero_splat(args, dest, false)
                    && !self.try_all_ones_splat(args, dest, false)
                    && !self.try_const_splat_load(args, dest, 2, false)
                {
                    self.state.invalidate_vec_peephole();
                    self.operand_to_reg(&args[0], "rax");
                    self.state.emit("    movd %eax, %xmm0");
                    if self.avx2_enabled {
                        // AVX2: one lane broadcast from the XMM source.
                        self.state.emit("    vpbroadcastw %xmm0, %xmm0");
                    } else {
                        self.state.emit("    punpcklwd %xmm0, %xmm0");
                        self.state.emit("    pshufd $0, %xmm0, %xmm0");
                    }
                    if let Some(d) = dest {
                        self.state.vector_values.insert(d.0);
                        self.sse_store_dest(d, "xmm0");
                    }
                }
            }
            // Byte splat of a RUNTIME value.  `vpbroadcastb` takes its source
            // from an XMM lane, so a GPR operand goes through `vmovd` first.
            IntrinsicOp::VecBroadcastI8x32 => {
                // Zero splat then all-ones: one instruction each instead of
                // the staged movd/vpbroadcastb chain.
                if !self.try_zero_splat(args, dest, true)
                    && !self.try_all_ones_splat(args, dest, true)
                    && !self.try_const_splat_load(args, dest, 1, true)
                {
                    self.flush_pending_vec_store_impl();
                    self.state.invalidate_vec_peephole();
                    self.operand_to_reg(&args[0], "rax");
                    if self.avx2_enabled {
                        self.state.emit("    movd %eax, %xmm0");
                        self.state.emit("    vpbroadcastb %xmm0, %ymm0");
                    } else {
                        self.emit_avx1_splat_from_gpr(
                            crate::backend::x86_common::SplatLane::B1,
                            ("xmm0", "ymm0"),
                        );
                    }
                    if let Some(d) = dest {
                        self.state.vector_values.insert(d.0);
                        self.avx_store_dest(d);
                        self.flush_pending_vec_store_impl();
                    }
                }
            }
            // SSE2 baseline byte splat: `pshufb` is SSSE3, so build the
            // broadcast from unpacks.  b -> {b,b} -> {b,b,b,b} -> all lanes.
            IntrinsicOp::VecBroadcastI8x16 => {
                // Zero splat then all-ones: one instruction each instead of
                // the movd/punpcklbw/punpcklwd/pshufd chain.
                if !self.try_zero_splat(args, dest, false)
                    && !self.try_all_ones_splat(args, dest, false)
                    && !self.try_const_splat_load(args, dest, 1, false)
                {
                    self.state.invalidate_vec_peephole();
                    self.operand_to_reg(&args[0], "rax");
                    self.state.emit("    movd %eax, %xmm0");
                    if self.avx2_enabled {
                        // AVX2: one lane broadcast from the XMM source.
                        self.state.emit("    vpbroadcastb %xmm0, %xmm0");
                    } else {
                        self.state.emit("    punpcklbw %xmm0, %xmm0");
                        self.state.emit("    punpcklwd %xmm0, %xmm0");
                        self.state.emit("    pshufd $0, %xmm0, %xmm0");
                    }
                    if let Some(d) = dest {
                        self.state.vector_values.insert(d.0);
                        self.sse_store_dest(d, "xmm0");
                    }
                }
            }
            // `vpblendvb` consults the sign bit of EVERY BYTE; the dword
            // blend (`vblendvps`) would smear one mask bit across four bytes
            // and is therefore never a legal substitute here.
            // The 128-bit bitwise select `(t & m) | (f & ~m)` is exact for a
            // byte mask as well (it is a per-BIT select), so the existing
            // SSE2 lowering serves the byte width with no SSE4.1 dependency.
            IntrinsicOp::VecBlendvI8x16 => {
                if let Some(d) = dest {
                    // Byte lanes: `vpblendvb` (per-BYTE sign select) is
                    // the exact one-instruction form; the dword blend
                    // would smear one mask bit across four bytes.
                    // VEX select: `vblendvps` and `vpblendvb` are
                    // VEX.128.66.0F3A.W0 4A / 4C -- plain AVX, not AVX2 (see
                    // the gate note in `emit_sse_blendv_128`).  Requiring
                    // `-mavx2` here made a `-mavx -mno-avx2` target pay the
                    // bitwise triple for a blend AVX encodes in one
                    // instruction.
                    if self.isa.avx {
                        self.emit_blendv_128_vex(d, args, "vpblendvb");
                    } else {
                        self.emit_sse_blendv_128_int(d, args);
                    }
                }
            }
            // ---- SSE2 byte-lane twins (baseline path) ----------------------
            // Same defer-aware helpers as the dword x4 forms.
            // Subtract is NON-commutative: `dest = src1 - src2`, and only
            // the src2 slot may carry a folded memory operand.
            // Unsigned byte min/max are SSE2 BASELINE instructions (unlike
            // the dword forms, which need SSE4.1), so the byte clamp idiom
            // lowers to two instructions on every x86-64 target.
            // `vpblendvb` consults the sign bit of EVERY BYTE; the dword
            // blend would smear one mask bit across four bytes.  The
            // 128-bit form is the lane-agnostic bitwise select
            // `(t & m) | (f & ~m)` — exact for a byte mask at SSE2.
            IntrinsicOp::VecRoundF64x4 | IntrinsicOp::VecRoundF32x8 => {
                assert!(
                    matches!(args.len(), 2..=4),
                    "packed round requires vector+imm or base+index[+disp]+imm: got {args:?}"
                );
                let Some(d) = dest else {
                    debug_assert!(
                        false,
                        "VecRound 256b {op:?} with None dest — DCE should have removed it"
                    );
                    return;
                };
                // Godlike validation: mem-fold must be base+index (Value) + optional disp/imm (Const).
                // Early typed assert gives a precise ICE rather than an opaque vec_mem_operand panic.
                if args.len() >= 3 {
                    assert!(
                        matches!(args[0], Operand::Value(_))
                            && matches!(args[1], Operand::Value(_)),
                        "packed round mem-fold base/index must be Value: {args:?}"
                    );
                    if args.len() == 4 {
                        assert!(
                            matches!(args[2], Operand::Const(_)),
                            "packed round disp must be Const: {args:?}"
                        );
                    }
                    assert!(
                        matches!(args.last().unwrap(), Operand::Const(_)),
                        "packed round imm must be Const: {args:?}"
                    );
                } else {
                    assert!(
                        matches!(args[0], Operand::Value(_)),
                        "packed round register source must be Value: {args:?}"
                    );
                }
                let inst = if matches!(op, IntrinsicOp::VecRoundF64x4) {
                    "vroundpd"
                } else {
                    "vroundps"
                };
                let imm = self.operand_to_imm_i64(args.last().unwrap_or(&args[0]));
                if args.len() >= 3 {
                    let disp = if args.len() == 4 {
                        Self::vec_disp_arg(args, 2)
                    } else {
                        0
                    };
                    let mem = self.vec_mem_operand(&args[0], &args[1], disp);
                    self.state
                        .emit_fmt(format_args!("    {} ${}, {}, %ymm0", inst, imm, mem));
                } else {
                    self.avx_load_arg_to(&args[0], "ymm0");
                    self.state
                        .emit_fmt(format_args!("    {} ${}, %ymm0, %ymm0", inst, imm));
                }
                self.state.vec_last_store_val = Some(d.0);
                self.state.vec_last_store_reg = true;
                self.state.vec_last_store_reg_name = Some("ymm0");
                self.avx_store_dest(d);
            }
            IntrinsicOp::VecRoundF64x2 | IntrinsicOp::VecRoundF32x4 => {
                assert!(
                    matches!(args.len(), 2..=4),
                    "packed round requires vector+imm or base+index[+disp]+imm: got {args:?}"
                );
                let Some(d) = dest else {
                    debug_assert!(false, "VecRound 128b {op:?} with None dest");
                    return;
                };
                if args.len() >= 3 {
                    assert!(
                        matches!(args[0], Operand::Value(_))
                            && matches!(args[1], Operand::Value(_)),
                        "packed round mem-fold base/index must be Value: {args:?}"
                    );
                    if args.len() == 4 {
                        assert!(
                            matches!(args[2], Operand::Const(_)),
                            "packed round disp must be Const: {args:?}"
                        );
                    }
                    assert!(
                        matches!(args.last().unwrap(), Operand::Const(_)),
                        "packed round imm must be Const: {args:?}"
                    );
                } else {
                    assert!(
                        matches!(args[0], Operand::Value(_)),
                        "packed round register source must be Value: {args:?}"
                    );
                }
                let inst = if matches!(op, IntrinsicOp::VecRoundF64x2) {
                    "roundpd"
                } else {
                    "roundps"
                };
                let imm = self.operand_to_imm_i64(args.last().unwrap_or(&args[0]));
                if args.len() >= 3 {
                    let disp = if args.len() == 4 {
                        Self::vec_disp_arg(args, 2)
                    } else {
                        0
                    };
                    let mem = self.vec_mem_operand(&args[0], &args[1], disp);
                    self.state
                        .emit_fmt(format_args!("    {} ${}, {}, %xmm0", inst, imm, mem));
                } else {
                    self.sse_load_arg(&args[0], "xmm0");
                    self.state
                        .emit_fmt(format_args!("    {} ${}, %xmm0, %xmm0", inst, imm));
                }
                self.sse_store_dest(d, "xmm0");
            }
            IntrinsicOp::VecSqrtF64x4 | IntrinsicOp::VecSqrtF32x8 => {
                // Unary AVX; a direct map load stays in the instruction's
                // legal r/m source slot instead of becoming a temporary.
                assert!(
                    matches!(args.len(), 1..=3),
                    "packed sqrt requires a vector or base+index[+disp]: got {args:?}"
                );
                let Some(d) = dest else {
                    debug_assert!(false, "VecSqrt 256b {op:?} with None dest");
                    return;
                };
                if args.len() >= 2 {
                    assert!(
                        matches!(args[0], Operand::Value(_))
                            && matches!(args[1], Operand::Value(_)),
                        "packed sqrt mem-fold base/index must be Value: {args:?}"
                    );
                    if args.len() == 3 {
                        assert!(
                            matches!(args[2], Operand::Const(_)),
                            "packed sqrt disp must be Const: {args:?}"
                        );
                    }
                } else {
                    assert!(
                        matches!(args[0], Operand::Value(_)),
                        "packed sqrt register source must be Value: {args:?}"
                    );
                }
                {
                    let inst = if matches!(op, IntrinsicOp::VecSqrtF64x4) {
                        "vsqrtpd"
                    } else {
                        "vsqrtps"
                    };
                    if args.len() >= 2 {
                        let disp = if args.len() == 3 {
                            Self::vec_disp_arg(args, 2)
                        } else {
                            0
                        };
                        let mem = self.vec_mem_operand(&args[0], &args[1], disp);
                        self.state
                            .emit_fmt(format_args!("    {} {}, %ymm0", inst, mem));
                    } else {
                        self.avx_load_arg_to(&args[0], "ymm0");
                        self.state
                            .emit_fmt(format_args!("    {} %ymm0, %ymm0", inst));
                    }
                    self.state.vec_last_store_val = Some(d.0);
                    self.state.vec_last_store_reg = true;
                    self.state.vec_last_store_reg_name = Some("ymm0");
                    self.avx_store_dest(d);
                }
            }
            IntrinsicOp::VecSqrtF64x2 | IntrinsicOp::VecSqrtF32x4 => {
                // Unary SSE2, including its memory-source encoding.
                assert!(
                    matches!(args.len(), 1..=3),
                    "packed sqrt requires a vector or base+index[+disp]: got {args:?}"
                );
                let Some(d) = dest else {
                    debug_assert!(false, "VecSqrt 128b {op:?} with None dest");
                    return;
                };
                if args.len() >= 2 {
                    assert!(
                        matches!(args[0], Operand::Value(_))
                            && matches!(args[1], Operand::Value(_)),
                        "packed sqrt mem-fold base/index must be Value: {args:?}"
                    );
                    if args.len() == 3 {
                        assert!(
                            matches!(args[2], Operand::Const(_)),
                            "packed sqrt disp must be Const: {args:?}"
                        );
                    }
                } else {
                    assert!(
                        matches!(args[0], Operand::Value(_)),
                        "packed sqrt register source must be Value: {args:?}"
                    );
                }
                {
                    let inst = if matches!(op, IntrinsicOp::VecSqrtF64x2) {
                        "sqrtpd"
                    } else {
                        "sqrtps"
                    };
                    if args.len() >= 2 {
                        let disp = if args.len() == 3 {
                            Self::vec_disp_arg(args, 2)
                        } else {
                            0
                        };
                        let mem = self.vec_mem_operand(&args[0], &args[1], disp);
                        self.state
                            .emit_fmt(format_args!("    {} {}, %xmm0", inst, mem));
                    } else {
                        self.sse_load_arg(&args[0], "xmm0");
                        self.state
                            .emit_fmt(format_args!("    {} %xmm0, %xmm0", inst));
                    }
                    self.sse_store_dest(d, "xmm0");
                }
            }
            IntrinsicOp::VecFmaF64x4 => {
                if let Some(d) = dest {
                    self.emit_avx_reduction_fma(d, args, "vfmadd231pd");
                }
            }
            IntrinsicOp::VecMaddF64x4 => {
                if let Some(d) = dest {
                    self.emit_avx_map_fma(d, args, "vfmadd132pd");
                }
            }
            IntrinsicOp::VecMaddF64x4Signed(np, na) => {
                if let Some(d) = dest {
                    // Builtin-semantics packed FMA with the sign algebra
                    // (MapExpr::Fma from __builtin_fma loops): same
                    // [input, scale, bias] operand movement as the plain
                    // affine madd, family selected by (np, na). The
                    // 132-family mnemonic is what emit_avx_map_fma's
                    // memory-fold re-encoding rewrites (213/231), so the
                    // signed families fold loads exactly like the plain one.
                    let mn = match (np, na) {
                        (false, false) => "vfmadd132pd",
                        (false, true) => "vfmsub132pd",
                        (true, false) => "vfnmadd132pd",
                        (true, true) => "vfnmsub132pd",
                    };
                    self.emit_avx_map_fma(d, args, mn);
                }
            }
            IntrinsicOp::VecMaddF32x8Signed(np, na) => {
                if let Some(d) = dest {
                    let mn = match (np, na) {
                        (false, false) => "vfmadd132ps",
                        (false, true) => "vfmsub132ps",
                        (true, false) => "vfnmadd132ps",
                        (true, true) => "vfnmsub132ps",
                    };
                    self.emit_avx_map_fma(d, args, mn);
                }
            }
            IntrinsicOp::VecFmaF64x2
            | IntrinsicOp::VecFnmaF64x2
            | IntrinsicOp::VecFmaF32x4
            | IntrinsicOp::VecFnmaF32x4
            | IntrinsicOp::VecFmsF64x2
            | IntrinsicOp::VecFmsF32x4
            | IntrinsicOp::VecFnmsF64x2
            | IntrinsicOp::VecFnmsF32x4 => {
                if let Some(d) = dest {
                    // args = [a, b, acc] → acc ± a·b (a·b − acc for the
                    // vfmsub family, −a·b − acc for vfnmsub), 128-bit
                    // lanes. The sign structure attaches to the algebraic
                    // terms in every 132/213/231 form, so one emitter
                    // serves all four families.
                    let (mn, ps) = match op {
                        IntrinsicOp::VecFmaF64x2 => ("vfmadd", "pd"),
                        IntrinsicOp::VecFnmaF64x2 => ("vfnmadd", "pd"),
                        IntrinsicOp::VecFmsF64x2 => ("vfmsub", "pd"),
                        IntrinsicOp::VecFnmsF64x2 => ("vfnmsub", "pd"),
                        IntrinsicOp::VecFmaF32x4 => ("vfmadd", "ps"),
                        IntrinsicOp::VecFmsF32x4 => ("vfmsub", "ps"),
                        IntrinsicOp::VecFnmsF32x4 => ("vfnmsub", "ps"),
                        _ => ("vfnmadd", "ps"),
                    };
                    self.emit_vec_fma_128(d, args, mn, ps);
                }
            }
            IntrinsicOp::VecPackssdwI16x16 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpackssdw", false);
                }
            }
            IntrinsicOp::VecAddI32x8 | IntrinsicOp::VecAddI32x4 => {
                // defer-aware emitters (vpaddd is 3-op VEX, paddd is 2-op).
                if let Some(d) = dest {
                    match op {
                        IntrinsicOp::VecAddI32x8 => {
                            self.emit_avx_binary_256(d, args, "vpaddd", true)
                        }
                        IntrinsicOp::VecAddI32x4 => self.emit_sse_binary_128(d, args, "paddd"),
                        _ => unreachable!(),
                    }
                }
            }
            IntrinsicOp::VecRotlI32x4 => {
                if let Some(d) = dest {
                    // A non-constant amount silently became rotl(0) here
                    // (a whole-vector identity) in release builds, where
                    // the old `debug_assert!` never fired. The ARX pass
                    // and the SLP pack builder only ever emit constants,
                    // so a non-const operand is a compiler bug — fail
                    // loudly instead of miscompiling.
                    let n = match &args[1] {
                        Operand::Const(c) => c.to_i64().unwrap_or(0) as i32,
                        _ => panic!("VecRotlI32x4: rotate amount must be a constant"),
                    };
                    assert!((1..=31).contains(&n), "VecRotlI32x4 bad amount {n}");
                    self.state.invalidate_vec_peephole();
                    if self.avx512vl_enabled {
                        // AVX-512VL: `vprold` rotates every lane in ONE µop —
                        // the AVX2 form spends three (vpslld/vpsrld/vpor) and
                        // a scratch register.  ChaCha20's double round holds
                        // eight rotates; measured −18.7% end-to-end vs the
                        // AVX2 form with -march=native on AVX512VL silicon
                        // (240.7ms vs 296.1ms median-of-9, taskset;
                        // PERF-PROVENANCE-S49 §1b).  The xmm form is #UD
                        // without VL (EVEX.L'L=00), hence the dedicated gate.
                        let src = self.vex128_source(&args[0], "xmm0");
                        let dst_home = self.dest_xmm_home_name(d);
                        let dst = match dst_home {
                            Some(name) => format!("%{}", name),
                            None => "%xmm0".to_string(),
                        };
                        self.state
                            .emit_fmt(format_args!("    vprold ${}, {}, {}", n, src, dst));
                        let dst_static: &'static str = dst_home.unwrap_or("xmm0");
                        self.sse_commit_dest_direct(d, dst_static);
                        if dst_home.is_none() {
                            let deferred = self.state.vector_defer_values.contains(&d.0);
                            use crate::backend::state::SlotAddr;
                            if let Some(crate::backend::state::SlotAddr::Direct(slot)) =
                                self.state.resolve_slot_addr(d.0)
                            {
                                if !deferred {
                                    self.state.emit_fmt(format_args!(
                                        "    movdqu %xmm0, {}",
                                        self.slot_ref(slot.0)
                                    ));
                                } else {
                                    self.state.pending_vec_store = Some((d.0, "xmm0", false));
                                }
                            }
                        }
                    } else if self.vex128() {
                        let src = self.vex128_source(&args[0], "xmm0");
                        let dst_home = self.dest_xmm_home_name(d);
                        let dst = match dst_home {
                            Some(name) => format!("%{}", name),
                            None => "%xmm0".to_string(),
                        };
                        self.state
                            .emit_fmt(format_args!("    vpsrld ${}, {}, %xmm1", 32 - n, src));
                        self.state
                            .emit_fmt(format_args!("    vpslld ${}, {}, {}", n, src, dst));
                        self.state
                            .emit_fmt(format_args!("    vpor %xmm1, {}, {}", dst, dst));
                        // Commit BEFORE creating the dest's own deferred store: the
                        // commit clears a pending naming the committed value (a SOURCE
                        // pending consumed by this write); the dest's own pending must
                        // survive it (the hsum stale-slot miscompile class).
                        let dst_static: &'static str = dst_home.unwrap_or("xmm0");
                        self.sse_commit_dest_direct(d, dst_static);
                        if dst_home.is_none() {
                            let deferred = self.state.vector_defer_values.contains(&d.0);
                            use crate::backend::state::SlotAddr;
                            if let Some(crate::backend::state::SlotAddr::Direct(slot)) =
                                self.state.resolve_slot_addr(d.0)
                            {
                                if !deferred {
                                    self.state.emit_fmt(format_args!(
                                        "    movdqu %xmm0, {}",
                                        self.slot_ref(slot.0)
                                    ));
                                } else {
                                    self.state.pending_vec_store = Some((d.0, "xmm0", false));
                                }
                            }
                        }
                    } else {
                        // Legacy SSE2 discipline: the dest-homed fast path
                        // in the shared helper (coalesced in-place forms,
                        // pending-store-aware staging).
                        self.emit_int_rotl_i32x4(d, args);
                    }
                }
            }
            IntrinsicOp::VecShlBytesI32x4 => {
                if let Some(d) = dest {
                    self.emit_sse_shift_imm_128(d, args, "pslldq", 16);
                }
            }
            IntrinsicOp::VecShufdI32x4 => {
                if let Some(d) = dest {
                    // Same hardening as VecRotlI32x4: a non-constant
                    // immediate silently became 0xE4 (a lane permutation)
                    // in release builds — a compiler bug must fail loudly.
                    let imm = checked_vec_control(args.get(1), 0..=255, "shuffle mask");
                    self.state.invalidate_vec_peephole();
                    if self.vex128() {
                        let src = self.vex128_source(&args[0], "xmm0");
                        let dst_home = self.dest_xmm_home_name(d);
                        let dst = match dst_home {
                            Some(name) => format!("%{}", name),
                            None => "%xmm0".to_string(),
                        };
                        self.state
                            .emit_fmt(format_args!("    vpshufd ${}, {}, {}", imm, src, dst));
                        // Commit BEFORE creating the dest's own deferred store: the
                        // commit clears a pending naming the committed value (a SOURCE
                        // pending consumed by this write); the dest's own pending must
                        // survive it (the hsum stale-slot miscompile class).
                        let dst_static: &'static str = dst_home.unwrap_or("xmm0");
                        self.sse_commit_dest_direct(d, dst_static);
                        if dst_home.is_none() {
                            let deferred = self.state.vector_defer_values.contains(&d.0);
                            use crate::backend::state::SlotAddr;
                            if let Some(crate::backend::state::SlotAddr::Direct(slot)) =
                                self.state.resolve_slot_addr(d.0)
                            {
                                if !deferred {
                                    self.state.emit_fmt(format_args!(
                                        "    movdqu %xmm0, {}",
                                        self.slot_ref(slot.0)
                                    ));
                                } else {
                                    self.state.pending_vec_store = Some((d.0, "xmm0", false));
                                }
                            }
                        }
                    } else {
                        // Legacy SSE2 discipline: the dest-homed fast path
                        // in the shared helper (coalesced in-place forms,
                        // pending-store-aware staging).
                        self.emit_int_shufd_i32x4(d, args);
                    }
                }
            }
            IntrinsicOp::VecShufbI32x4 => {
                if let Some(d) = dest {
                    self.state.invalidate_vec_peephole();
                    if self.vex128() {
                        let mask = self.vex128_source(&args[1], "xmm1");
                        let src = self.vex128_source(&args[0], "xmm0");
                        let dst_home = self.dest_xmm_home_name(d);
                        let dst = match dst_home {
                            Some(name) => format!("%{}", name),
                            None => "%xmm0".to_string(),
                        };
                        self.state
                            .emit_fmt(format_args!("    vpshufb {}, {}, {}", mask, src, dst));
                        // Commit BEFORE creating the dest's own deferred store: the
                        // commit clears a pending naming the committed value (a SOURCE
                        // pending consumed by this write); the dest's own pending must
                        // survive it (the hsum stale-slot miscompile class).
                        let dst_static: &'static str = dst_home.unwrap_or("xmm0");
                        self.sse_commit_dest_direct(d, dst_static);
                        if dst_home.is_none() {
                            let deferred = self.state.vector_defer_values.contains(&d.0);
                            use crate::backend::state::SlotAddr;
                            if let Some(crate::backend::state::SlotAddr::Direct(slot)) =
                                self.state.resolve_slot_addr(d.0)
                            {
                                if !deferred {
                                    self.state.emit_fmt(format_args!(
                                        "    movdqu %xmm0, {}",
                                        self.slot_ref(slot.0)
                                    ));
                                } else {
                                    self.state.pending_vec_store = Some((d.0, "xmm0", false));
                                }
                            }
                        }
                    } else {
                        // Legacy SSE2 discipline: the dest-homed fast path
                        // in the shared helper (coalesced in-place forms,
                        // pending-store-aware staging).
                        self.emit_int_shufb_i32x4(d, args);
                    }
                }
            }
            IntrinsicOp::VecPackI32x4 => {
                if let Some(d) = dest {
                    self.emit_int_pack_i32x4(d, args);
                }
            }
            IntrinsicOp::VecExtractLaneI32x4 => {
                self.emit_int_extract_i32x4(dest.as_ref(), args);
            }
            IntrinsicOp::VecMulI32x4 => {
                if let Some(d) = dest {
                    // ISA-gated: `pmulld` only under SSE4.1, the bit-identical
                    // `pmuludq` pair on the SSE2 baseline. (This arm used to
                    // emit `pmulld` unconditionally, shipping an SSE4.1
                    // instruction in default-baseline TUs — `emit_int_mul_i32x4`
                    // below is the gate with the full lane-math audit.)
                    self.emit_int_mul_i32x4(d, args);
                }
            }
            // Integer map lane ops. Sub is `src1 - src2` and NON-commutative:
            // the VLFOLD memory operand is only legal in the src2 slot, and
            // `emit_sse_binary_128` keeps args[0] as the destination-side
            // operand of the two-operand SSE form. And/Or/Xor are bit-exact
            // and commutative; `vpand`/`vpor`/`vpxor` and their SSE2 forms
            // are 1-cycle, 3/cycle on p015 — the cheapest 256-bit ops the
            // machine has.
            IntrinsicOp::VecSubI32x8 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpsubd", false);
                }
            }
            IntrinsicOp::VecSubI32x4 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "psubd");
                }
            }
            IntrinsicOp::VecSubI64x2 => {
                if let Some(d) = dest {
                    self.emit_sse_binary_128(d, args, "psubq");
                }
            }
            IntrinsicOp::VecAndI32x8 => {
                if let Some(d) = dest {
                    let lane_bytes = 4;
                    if !self.try_emit_bitwise_lane_const(d, args, lane_bytes, true, "vpand") {
                        self.emit_avx_binary_256(d, args, "vpand", true);
                    }
                }
            }
            IntrinsicOp::VecAndI32x4 => {
                if let Some(d) = dest {
                    let lane_bytes = 4;
                    if !self.try_emit_bitwise_lane_const(d, args, lane_bytes, false, "vpand") {
                        self.emit_sse_binary_128(d, args, "pand");
                    }
                }
            }
            IntrinsicOp::VecOrI32x8 => {
                if let Some(d) = dest {
                    let lane_bytes = 4;
                    if !self.try_emit_bitwise_lane_const(d, args, lane_bytes, true, "vpor") {
                        self.emit_avx_binary_256(d, args, "vpor", true);
                    }
                }
            }
            IntrinsicOp::VecOrI32x4 => {
                if let Some(d) = dest {
                    let lane_bytes = 4;
                    if !self.try_emit_bitwise_lane_const(d, args, lane_bytes, false, "vpor") {
                        self.emit_sse_binary_128(d, args, "por");
                    }
                }
            }
            IntrinsicOp::VecXorI32x8 => {
                if let Some(d) = dest {
                    let lane_bytes = 4;
                    if !self.try_emit_bitwise_lane_const(d, args, lane_bytes, true, "vpxor") {
                        self.emit_avx_binary_256(d, args, "vpxor", true);
                    }
                }
            }
            IntrinsicOp::VecAndI8x32 | IntrinsicOp::VecAndI16x16 => {
                if let Some(d) = dest {
                    let lane_bytes = if matches!(op, IntrinsicOp::VecAndI8x32) {
                        1
                    } else {
                        2
                    };
                    if !self.try_emit_bitwise_lane_const(d, args, lane_bytes, true, "vpand") {
                        self.emit_avx_binary_256(d, args, "vpand", true);
                    }
                }
            }
            IntrinsicOp::VecOrI8x32 | IntrinsicOp::VecOrI16x16 => {
                if let Some(d) = dest {
                    let lane_bytes = if matches!(op, IntrinsicOp::VecOrI8x32) {
                        1
                    } else {
                        2
                    };
                    if !self.try_emit_bitwise_lane_const(d, args, lane_bytes, true, "vpor") {
                        self.emit_avx_binary_256(d, args, "vpor", true);
                    }
                }
            }
            IntrinsicOp::VecXorI8x32 | IntrinsicOp::VecXorI16x16 => {
                if let Some(d) = dest {
                    let lane_bytes = if matches!(op, IntrinsicOp::VecXorI8x32) {
                        1
                    } else {
                        2
                    };
                    if !self.try_emit_bitwise_lane_const(d, args, lane_bytes, true, "vpxor") {
                        self.emit_avx_binary_256(d, args, "vpxor", true);
                    }
                }
            }
            IntrinsicOp::VecXorI32x4 => {
                if let Some(d) = dest {
                    let lane_bytes = 4;
                    if !self.try_emit_bitwise_lane_const(d, args, lane_bytes, false, "vpxor") {
                        self.emit_sse_binary_128(d, args, "pxor");
                    }
                }
            }
            IntrinsicOp::VecMulI32x8 => {
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpmulld", true);
                }
            }
            IntrinsicOp::VecMaxI32x8 => {
                // Lane-wise signed max of two 8×I32 vectors (vpmaxsd). Used by
                // the max-reduction vectorizer: the accumulator (running max)
                // and the freshly-loaded 8 lanes fold into a new accumulator.
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpmaxsd", true);
                }
            }
            IntrinsicOp::VecMinU32x8 | IntrinsicOp::VecMaxU32x8 => {
                assert!(self.avx2_enabled, "unsigned 8-dword min/max requires AVX2");
                if let Some(d) = dest {
                    let inst = if *op == IntrinsicOp::VecMaxU32x8 {
                        "vpmaxud"
                    } else {
                        "vpminud"
                    };
                    self.emit_avx_binary_256(d, args, inst, true);
                }
            }
            IntrinsicOp::VecMinI32x8 => {
                // Lane-wise signed min of two 8×I32 vectors (vpminsd). The
                // map vectorizer's integer min/max fold lowers exact integer
                // ternaries to it (clamp shapes: vpmaxsd + vpminsd).
                if let Some(d) = dest {
                    self.emit_avx_binary_256(d, args, "vpminsd", true);
                }
            }
            IntrinsicOp::VecBroadcastI32x4 => {
                // All-ones splat: one self-compare instead of
                // movq/movd/pshufd.
                if !self.try_all_ones_splat(args, dest, false)
                    && !self.try_const_splat_load(args, dest, 4, false)
                {
                    self.flush_pending_vec_store_impl();
                    self.state.invalidate_vec_peephole();
                    self.operand_to_reg(&args[0], "rax");
                    // A new I32x4 value owns its allocated register's whole
                    // family. Write its definition directly there (VEX under
                    // AVX2, legacy `movd`/`pshufd` otherwise — both write
                    // only the destination): routing through generic SSE
                    // store staging costs a copy, and leaves a legacy one
                    // when late VEX promotion is deliberately disabled.
                    let home = dest.and_then(|d| self.dest_xmm_home_name(&d));
                    let target = home.unwrap_or("xmm0");
                    if self.vex128() {
                        // This intrinsic owns its new home or scratch xmm0.
                        // Upper bits are dead: emit VEX at
                        // source instead of hoping a later text pass can
                        // prove the kill across a packed conversion/backedge.
                        self.state
                            .emit_fmt(format_args!("    vmovd %eax, %{}", target));
                        self.state
                            .emit_fmt(format_args!("    vpshufd $0x00, %{}, %{}", target, target));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    movd %eax, %{}", target));
                        self.state
                            .emit_fmt(format_args!("    pshufd $0x00, %{}, %{}", target, target));
                    }
                    if let Some(d) = dest {
                        self.state.vector_values.insert(d.0);
                        if home.is_some() {
                            self.sse_commit_dest_direct(d, target);
                        } else {
                            self.sse_store_dest(d, "xmm0");
                        }
                    }
                }
            }
            IntrinsicOp::VecBroadcastI32x8 => {
                if self.broadcast_keeps_pending() {
                    // A deferred bank-0/1 result is live: the fast paths
                    // stage in %ymm0/%xmm0 and flush on entry, so take the
                    // general path, which stages in the other bank.
                    self.emit_broadcast_i32x8_general(args, dest);
                } else if !self.try_all_ones_splat(args, dest, true)
                    && !self.try_const_splat_load(args, dest, 4, true)
                {
                    self.emit_broadcast_i32x8_general(args, dest);
                }
            }
            IntrinsicOp::VecStoreI32x4 => {
                let dst_aligned16 = self.vec128_store_dst_aligned16(args, dest_ptr);
                let store_mnem = self.vec128_mov_mnemonic(dst_aligned16, 0);
                let reload_mnem = self.vec128_mov_mnemonic(false, 0);
                let src = self.vec_store_source_128(&args[0]);
                if src != "xmm0" {
                    if let Operand::Value(v) = &args[0] {
                        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                            self.state.pending_vec_store = None;
                        }
                    }
                    self.state.invalidate_vec_scratch_peephole();
                    self.emit_vec_store_addr(args, dest_ptr, store_mnem, src);
                    return;
                }
                let in_reg = matches!(&args[0], Operand::Value(v)
                    if self.state.vec_holds_staging_reg(v.0, false));
                if !in_reg {
                    self.flush_pending_vec_store_impl();
                    if let Operand::Value(v) = &args[0] {
                        if let Some(addr) = self.state.resolve_slot_addr(v.0) {
                            if let crate::backend::state::SlotAddr::Direct(slot) = addr {
                                self.state.emit_fmt(format_args!(
                                    "    {} {}, %xmm0",
                                    reload_mnem,
                                    self.slot_ref(slot.0)
                                ));
                            }
                        }
                    }
                } else if let Operand::Value(v) = &args[0] {
                    if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                        self.state.pending_vec_store = None;
                    }
                }
                self.state.invalidate_vec_scratch_peephole();
                self.emit_vec_store_addr(args, dest_ptr, store_mnem, "xmm0");
            }
            IntrinsicOp::VecStoreI32x8
            | IntrinsicOp::VecStoreI8x32
            | IntrinsicOp::VecStoreI16x16 => {
                // Register-home source: store straight from the assigned YMM
                // register (no slot round trip), exactly like the FP stores.
                // Without this, an RA-homed source (e.g. an integer min/max
                // result) stored stale %ymm0 contents — the deferred-scratch
                // discipline only keeps unhomed results in %ymm0.
                let src = self.vec_store_source_256(&args[0]);
                if src != "ymm0" {
                    if let Operand::Value(v) = &args[0] {
                        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                            self.state.pending_vec_store = None;
                        }
                    }
                    // Scratch-only, same reasoning as the canonical path
                    // below: this stores to memory from a register the value
                    // already occupies, so no allocator claim is disturbed.
                    self.state.invalidate_vec_scratch_peephole();
                    self.emit_vec_store_addr(args, dest_ptr, "vmovdqu", src);
                    return;
                }
                // Peek register residency BEFORE invalidating the peephole —
                // otherwise every map/store pair pays a dead vmovdqu round-trip.
                // Is the source in `%ymm0` ITSELF? Same contract as the
                // `%xmm0` twin above: the record must name the staging
                // register, not merely the value.
                let in_reg = matches!(&args[0], Operand::Value(v)
                    if self.state.vec_holds_staging_reg(v.0, true));
                if !in_reg {
                    self.flush_pending_vec_store_impl();
                    if let Operand::Value(v) = &args[0] {
                        if let Some(addr) = self.state.resolve_slot_addr(v.0) {
                            if let crate::backend::state::SlotAddr::Direct(slot) = addr {
                                self.state.emit_fmt(format_args!(
                                    "    vmovdqu {}, %ymm0",
                                    self.slot_ref(slot.0)
                                ));
                            }
                        }
                    }
                } else if let Operand::Value(v) = &args[0] {
                    if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                        self.state.pending_vec_store = None;
                    }
                }
                // Scratch-only: this is a store to MEMORY. `vec_mem_operand`
                // and `emit_vec_store_addr` may write GPR addressing scratch
                // (`%rax`/`%rcx`), never a vector bank, so every allocator
                // claim still holds. A full wipe sent each later read of an
                // unrelated live value back to its stack slot.
                self.state.invalidate_vec_scratch_peephole();
                self.emit_vec_store_addr(args, dest_ptr, "vmovdqu", "ymm0");
            }

            IntrinsicOp::VecBroadcastF64x4 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                let mut done = false;
                if let Operand::Value(v) = &args[0] {
                    if let Some(addr) = self.state.resolve_slot_addr(v.0) {
                        if let crate::backend::state::SlotAddr::Direct(slot) = addr {
                            self.state.emit_fmt(format_args!(
                                "    vbroadcastsd {}, %ymm0",
                                self.slot_ref(slot.0)
                            ));
                            done = true;
                        }
                    }
                    if !done {
                        if let Some(&reg) = self.reg_assignments.get(&v.0) {
                            if is_xmm_reg(reg) {
                                self.emit_vbroadcast_xmm_to_ymm(true, phys_reg_name(reg), "ymm0");
                                done = true;
                            }
                        }
                    }
                }
                if !done {
                    self.emit_fp_operand_to_xmm(&args[0], IrType::F64, "xmm0");
                    self.emit_vbroadcast_xmm_to_ymm(true, "xmm0", "ymm0");
                }
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    self.avx_store_dest(d);
                    self.flush_pending_vec_store_impl();
                }
            }
            IntrinsicOp::VecBroadcastF64x2 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // AVX fast paths (the nbody mass/mag broadcasts): a
                // register-homed source broadcasts in place
                // (`vmovddup %xmmN, %xmmD`), a slot-homed one straight
                // from memory (`vmovddup SLOT, %xmmD`) — ONE instruction
                // where the SSE staging paid movsd+unpcklpd+movdqa (and
                // the staging copy `vmovsd %xmmN, %xmmN` was pure waste).
                if self.vex128() {
                    if let Some(d) = dest {
                        let dst_home = self.dest_xmm_home_name(d);
                        let mut done = false;
                        if let Operand::Value(v) = &args[0] {
                            if let Some(&reg) = self.reg_assignments.get(&v.0) {
                                if is_xmm_reg(reg) {
                                    let name = phys_reg_name(reg);
                                    match dst_home {
                                        Some(h) if h == name => {
                                            // dest reuses the dying source's
                                            // home: broadcast in place.
                                            self.state.emit_fmt(format_args!(
                                                "    vmovddup %{}, %{}",
                                                name, name
                                            ));
                                        }
                                        Some(h) => {
                                            self.state.emit_fmt(format_args!(
                                                "    vmovddup %{}, %{}",
                                                name, h
                                            ));
                                        }
                                        None => {
                                            self.state.emit_fmt(format_args!(
                                                "    vmovddup %{}, %xmm0",
                                                name
                                            ));
                                        }
                                    }
                                    done = true;
                                }
                            }
                            if !done {
                                if let Some(crate::backend::state::SlotAddr::Direct(slot)) =
                                    self.state.resolve_slot_addr(v.0)
                                {
                                    match dst_home {
                                        Some(h) => {
                                            self.state.emit_fmt(format_args!(
                                                "    vmovddup {}, %{}",
                                                self.slot_ref(slot.0),
                                                h
                                            ));
                                        }
                                        None => {
                                            self.state.emit_fmt(format_args!(
                                                "    vmovddup {}, %xmm0",
                                                self.slot_ref(slot.0)
                                            ));
                                        }
                                    }
                                    done = true;
                                }
                            }
                        }
                        if !done {
                            self.emit_fp_operand_to_xmm(&args[0], IrType::F64, "xmm0");
                            self.state.emit("    unpcklpd %xmm0, %xmm0");
                            self.sse_store_dest(d, "xmm0");
                        } else if let Some(h) = dst_home {
                            self.sse_commit_dest_direct(d, h);
                        } else {
                            self.sse_store_dest(d, "xmm0");
                        }
                        self.state.vector_values.insert(d.0);
                    }
                } else {
                    self.emit_fp_operand_to_xmm(&args[0], IrType::F64, "xmm0");
                    self.state.emit("    unpcklpd %xmm0, %xmm0");
                    if let Some(d) = dest {
                        self.state.vector_values.insert(d.0);
                        self.sse_store_dest(d, "xmm0");
                    }
                }
            }
            IntrinsicOp::VecBroadcastF32x8 => {
                // The broadcast below reads `args[0]` — through its home
                // register when it has one, else as a memory operand off its
                // slot — so a still-deferred store MUST be committed first:
                // that is the only write that ever reaches the slot. (Never
                // "consume" it here: `args[0]` may be the deferred value
                // itself, and its slot is unwritten until this flush.
                // RED-TEAM: the earlier draft that retired the pending store
                // instead of committing it broadcast uninitialised bytes.)
                self.flush_pending_vec_store_impl();
                // SCRATCH-ONLY invalidation: everything below writes the
                // reserved `%ymm0` scratch, so the *_last_store_* peepholes
                // die here, but a `vec_live_regs` claim on ANOTHER bank (a
                // loop-invariant `lo` in `%ymm2`) is untouched and must
                // survive. `avx_store_dest` then claims the result on the
                // register it actually used, and `vec_claim_live_reg` evicts
                // that bank's previous tenant. A blanket
                // `invalidate_vec_peephole` discarded every claim, so each
                // later read of an unrelated live value reloaded it from its
                // stack slot: one `vbroadcastss` in the inlined prefix was
                // enough to de-register a whole loop's invariants.
                self.state.invalidate_vec_scratch_peephole();
                // scalar f32 in args[0] -> all 8 lanes via vbroadcastss.
                // Prefer memory form; fall back to XMM then broadcast.
                let mut done = false;
                if let Operand::Value(v) = &args[0] {
                    if let Some(addr) = self.state.resolve_slot_addr(v.0) {
                        if let crate::backend::state::SlotAddr::Direct(slot) = addr {
                            self.state.emit_fmt(format_args!(
                                "    vbroadcastss {}, %ymm0",
                                self.slot_ref(slot.0)
                            ));
                            done = true;
                        }
                    }
                    // Value may already live in an XMM home from ParamRef/float path.
                    if !done {
                        if let Some(&reg) = self.reg_assignments.get(&v.0) {
                            if is_xmm_reg(reg) {
                                let name = phys_reg_name(reg);
                                self.emit_vbroadcast_xmm_to_ymm(false, name, "ymm0");
                                done = true;
                            }
                        }
                    }
                }
                if !done {
                    self.emit_fp_operand_to_xmm(&args[0], IrType::F32, "xmm0");
                    self.emit_vbroadcast_xmm_to_ymm(false, "xmm0", "ymm0");
                }
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    self.avx_store_dest(d);
                    // Consecutive broadcasts share %ymm0; materialise now.
                    self.flush_pending_vec_store_impl();
                }
            }
            IntrinsicOp::VecBroadcastF32x4 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                self.emit_fp_operand_to_xmm(&args[0], IrType::F32, "xmm0");
                // Under AVX2 the register form `vbroadcastss %xmm0, %xmm0` is
                // used instead of `shufps`. Its benefit is the memory source:
                // a `vmovss` load that feeds it is folded by the peephole
                // pass (`fold_broadcast_load_into_broadcast`) into one
                // load-only `vbroadcastss (mem)`, where the shuffle form kept
                // three instructions (vmovss, vmovaps, vshufps). Measured on
                // this host (Ice Lake-SP), the register form and `vshufps` have
                // the same one-cycle dependent latency, so the register form
                // costs nothing here. AVX1 has only the memory source for
                // VBROADCASTSS (the register source is AVX2), so plain AVX keeps
                // the shuffle.
                if self.avx2_enabled {
                    self.state.emit("    vbroadcastss %xmm0, %xmm0");
                } else {
                    self.state.emit("    shufps $0x00, %xmm0, %xmm0");
                }
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    self.sse_store_dest(d, "xmm0");
                }
            }
            IntrinsicOp::VecStoreF32x8 => {
                // Register-home source: store straight from the assigned YMM
                // register (no slot round trip).  A pending deferred store to
                // this same value flowed through the register and is void.
                //
                // There is deliberately NO Direct-slot arm here. A store to a
                // stack slot is exactly what the register-resident reduction
                // contract forbids (`no vector store to a stack slot anywhere
                // in the body`), and the value is ALREADY in a register in
                // every case where one could fire: `vec_store_source_256`
                // answers with the YMM home of a register-assigned value, and
                // a deferred result is covered by `pending_vec_store`. Adding
                // such an arm therefore bought only a RELOAD round trip — the
                // value's slot is not valid, so the arm had to write the slot
                // from the register first — while costing one extra store.
                let src = self.vec_store_source_256(&args[0]);
                if src != "ymm0" {
                    if let Operand::Value(v) = &args[0] {
                        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                            self.state.pending_vec_store = None;
                        }
                    }
                    // Scratch-only: the store writes memory, so every claim on
                    // an allocator-homed register still holds; retiring them
                    // all forced each later read of an unrelated live value
                    // back to its stack slot.
                    self.state.invalidate_vec_scratch_peephole();
                    self.emit_vec_store_addr(args, dest_ptr, "vmovups", src);
                    return;
                }
                // Is the source in `%ymm0` ITSELF? `last_store_val` alone is
                // not enough: it survives the eviction of an allocator bank,
                // and this arm stores the hard-coded `%ymm0`.
                let in_reg = matches!(&args[0], Operand::Value(v)
                    if self.state.vec_holds_staging_reg(v.0, true));
                if !in_reg {
                    self.flush_pending_vec_store_impl();
                    if let Operand::Value(v) = &args[0] {
                        if let Some(addr) = self.state.resolve_slot_addr(v.0) {
                            if let crate::backend::state::SlotAddr::Direct(slot) = addr {
                                self.state.emit_fmt(format_args!(
                                    "    vmovups {}, %ymm0",
                                    self.slot_ref(slot.0)
                                ));
                            }
                        }
                    }
                } else if let Operand::Value(v) = &args[0] {
                    if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                        self.state.pending_vec_store = None;
                    }
                }
                self.state.invalidate_vec_scratch_peephole();
                self.emit_vec_store_addr(args, dest_ptr, "vmovups", "ymm0");
            }
            IntrinsicOp::VecStoreF32x4 => {
                let dst_aligned16 = self.vec128_store_dst_aligned16(args, dest_ptr);
                let store_mnem = self.vec128_mov_mnemonic(dst_aligned16, 1);
                let reload_mnem = self.vec128_mov_mnemonic(false, 1);
                let src = self.vec_store_source_128(&args[0]);
                if src != "xmm0" {
                    if let Operand::Value(v) = &args[0] {
                        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                            self.state.pending_vec_store = None;
                        }
                    }
                    self.state.invalidate_vec_scratch_peephole();
                    self.emit_vec_store_addr(args, dest_ptr, store_mnem, src);
                    return;
                }
                let in_reg = matches!(&args[0], Operand::Value(v)
                    if self.state.vec_holds_staging_reg(v.0, false));
                if !in_reg {
                    self.flush_pending_vec_store_impl();
                    if let Operand::Value(v) = &args[0] {
                        if let Some(addr) = self.state.resolve_slot_addr(v.0) {
                            if let crate::backend::state::SlotAddr::Direct(slot) = addr {
                                self.state.emit_fmt(format_args!(
                                    "    {} {}, %xmm0",
                                    reload_mnem,
                                    self.slot_ref(slot.0)
                                ));
                            }
                        }
                    }
                } else if let Operand::Value(v) = &args[0] {
                    if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                        self.state.pending_vec_store = None;
                    }
                }
                self.state.invalidate_vec_scratch_peephole();
                self.emit_vec_store_addr(args, dest_ptr, store_mnem, "xmm0");
            }
            IntrinsicOp::VecStoreF64x4 => {
                let src = self.vec_store_source_256(&args[0]);
                if src != "ymm0" {
                    if let Operand::Value(v) = &args[0] {
                        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                            self.state.pending_vec_store = None;
                        }
                    }
                    // Scratch-peephole only: a store to memory writes no
                    // allocator bank, so every claim on a homed register still
                    // holds. Retiring them all forced each later read of an
                    // unrelated live value back to its stack slot.
                    self.state.invalidate_vec_scratch_peephole();
                    self.emit_vec_store_addr(args, dest_ptr, "vmovupd", src);
                    return;
                }
                // Is the source in `%ymm0` ITSELF? Same contract as the
                // `%xmm0` twin above: the record must name the staging
                // register, not merely the value.
                let in_reg = matches!(&args[0], Operand::Value(v)
                    if self.state.vec_holds_staging_reg(v.0, true));
                if !in_reg {
                    self.flush_pending_vec_store_impl();
                    if let Operand::Value(v) = &args[0] {
                        if let Some(addr) = self.state.resolve_slot_addr(v.0) {
                            if let crate::backend::state::SlotAddr::Direct(slot) = addr {
                                self.state.emit_fmt(format_args!(
                                    "    vmovupd {}, %ymm0",
                                    self.slot_ref(slot.0)
                                ));
                            }
                        }
                    }
                } else if let Operand::Value(v) = &args[0] {
                    if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                        self.state.pending_vec_store = None;
                    }
                }
                // Scratch-only, exactly like the register-home path above:
                // `emit_vec_store_addr` may emit address arithmetic into
                // `%rax`, but neither it nor `vec_mem_operand` writes a vector
                // bank, so every allocator claim still holds.
                self.state.invalidate_vec_scratch_peephole();
                self.emit_vec_store_addr(args, dest_ptr, "vmovupd", "ymm0");
            }
            IntrinsicOp::VecStoreF64x2 => {
                let dst_aligned16 = self.vec128_store_dst_aligned16(args, dest_ptr);
                let store_mnem = self.vec128_mov_mnemonic(dst_aligned16, 2);
                let reload_mnem = self.vec128_mov_mnemonic(false, 2);
                let src = self.vec_store_source_128(&args[0]);
                if src != "xmm0" {
                    if let Operand::Value(v) = &args[0] {
                        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                            self.state.pending_vec_store = None;
                        }
                    }
                    self.state.invalidate_vec_scratch_peephole();
                    self.emit_vec_store_addr(args, dest_ptr, store_mnem, src);
                    return;
                }
                let in_reg = matches!(&args[0], Operand::Value(v)
                    if self.state.vec_holds_staging_reg(v.0, false));
                if !in_reg {
                    self.flush_pending_vec_store_impl();
                    if let Operand::Value(v) = &args[0] {
                        if let Some(addr) = self.state.resolve_slot_addr(v.0) {
                            if let crate::backend::state::SlotAddr::Direct(slot) = addr {
                                self.state.emit_fmt(format_args!(
                                    "    {} {}, %xmm0",
                                    reload_mnem,
                                    self.slot_ref(slot.0)
                                ));
                            }
                        }
                    }
                } else if let Operand::Value(v) = &args[0] {
                    if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                        self.state.pending_vec_store = None;
                    }
                }
                self.state.invalidate_vec_scratch_peephole();
                self.emit_vec_store_addr(args, dest_ptr, store_mnem, "xmm0");
            }
            IntrinsicOp::StrictRecipMulAddF64x4 | IntrinsicOp::StrictRecipMulAddPackedF64x4 => {
                // Strict computed-expression reduction, four elements at a
                // time.  This is intentionally NOT a horizontal reduction:
                // binary64 addition is observable under ordinary (non-fast)
                // C semantics, so the final four scalar additions must remain
                // acc+p0, then +p1, then +p2, then +p3.
                //
                // Args are [acc, denom0..denom3, source_base, byte_offset,
                // scratch].  The scalar denominator DAG is cloned by the pass
                // for each lane; packing only its already-computed I32 leaves
                // C's signed-div/mod semantics to the ordinary scalar IR.
                // The packed variant instead has [acc, I32x4, base, offset,
                // scratch]; its four lanes have already been computed by
                // equivalent lane-wise modular integer operations.
                let packed = matches!(op, IntrinsicOp::StrictRecipMulAddPackedF64x4);
                assert!(
                    if packed {
                        matches!(args.len(), 5 | 6)
                    } else {
                        args.len() == 8
                    },
                    "strict reciprocal argument contract"
                );
                let base_index = if packed { 2 } else { 5 };
                let denom_memfold = if packed && self.avx2_enabled {
                    let m = self.memfold_operand(&args[1]);
                    if m.is_some() {
                        self.state.pending_vec_memfold = None;
                    }
                    m
                } else {
                    None
                };
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();

                if !self.avx2_enabled {
                    self.emit_strict_recip_sse2(dest.as_ref(), args, packed);
                    return;
                }

                // Pack d0..d3 into the low four i32 lanes, convert the full
                // XMM payload to four F64 lanes, and form 1.0 / denom.  All
                // scratch is confined to xmm0/ymm0 and xmm1/ymm1; the scalar
                // allocator deliberately reserves those families. Use VEX for
                // the entire pack: legacy movd/pinsrd in this AVX2 loop cause
                // an AVX/SSE transition on every iteration. The VEX.128
                // upper-zero rule is safe here: only the low 128 bits feed
                // vcvtdq2pd, which fully overwrites ymm0 before its next read.
                if packed {
                    // Read exactly XMM/m128, including all home-disabled modes.
                    // avx_load_arg would incorrectly read a 32-byte denominator.
                    let Operand::Value(value) = args[1] else {
                        unreachable!("packed denominator must be a vector SSA value");
                    };
                    let source = if let Some(mem) = denom_memfold {
                        mem
                    } else if let Some(name) = self
                        .vec_operand_reg(&value)
                        .filter(|name| name.starts_with("xmm"))
                    {
                        format!("%{}", name)
                    } else if let Some(memory) = self.value_ptr_mem_operand(value.0) {
                        memory
                    } else {
                        self.operand_to_reg(&args[1], "rax");
                        self.state.reg_cache.invalidate_acc();
                        "(%rax)".to_string()
                    };
                    self.state
                        .emit_fmt(format_args!("    vcvtdq2pd {}, %ymm0", source));
                } else {
                    self.operand_to_eax(&args[1]);
                    self.state.emit("    vmovd %eax, %xmm0");
                    for (lane, denom) in args[2..5].iter().enumerate() {
                        self.operand_to_eax(denom);
                        self.state.emit_fmt(format_args!(
                            "    vpinsrd ${}, %eax, %xmm0, %xmm0",
                            lane + 1
                        ));
                    }
                    self.state.emit("    vcvtdq2pd %xmm0, %ymm0");
                }
                let direct_dest = dest
                    .and_then(|d| self.reg_assignments.get(&d.0).copied())
                    .filter(|&r| is_xmm_reg(r))
                    .map(phys_reg_name)
                    .filter(|&name| name != "xmm0" && name != "xmm1");
                if let Some(one_reg) = packed
                    .then(|| args.get(5))
                    .flatten()
                    .and_then(|arg| self.vec_home_256(arg))
                    .filter(|name| {
                        name != "%ymm0"
                            && name != "%ymm1"
                            && !direct_dest
                                .is_some_and(|d| name.strip_prefix("%ymm") == d.strip_prefix("xmm"))
                    })
                {
                    // AT&T VEX order is src2, src1, dst: ymm0 = one_reg / ymm0.
                    self.state
                        .emit_fmt(format_args!("    vdivpd %ymm0, {}, %ymm0", one_reg));
                } else {
                    let one = self.vec_const_rip_operand(1.0f64.to_bits(), 8);
                    self.state
                        .emit_fmt(format_args!("    vbroadcastsd {}, %ymm1", one));
                    // AT&T VEX order is src2, src1, dst: ymm0 = ymm1 / ymm0.
                    self.state.emit("    vdivpd %ymm0, %ymm1, %ymm0");
                }

                // Form the contiguous source address before using rax for a
                // fallback scratch pointer; vec_mem_operand may materialize
                // non-register base/offset operands through rax/rcx.
                let source = self.vec_mem_operand(&args[base_index], &args[base_index + 1], 0);
                // Preserve the source expression's multiplication order:
                // original scalar IR is reciprocal * load, hence src1=ymm0
                // and src2=the memory operand in this AT&T VEX form.
                self.state
                    .emit_fmt(format_args!("    vmulpd {}, %ymm0, %ymm0", source));

                // Fast path: the destination is a normal scalar F64 register
                // (xmm2..xmm15).  Keep the accumulator there, extract the
                // upper pair before rewriting the lower pair in ymm0, then
                // consume lanes in source order.  No vector value can be live
                // in xmm0/xmm1 across this intrinsic.
                if let Some(name) = direct_dest {
                    self.state.reg_cache.invalidate_acc();
                    self.emit_fp_operand_to_xmm(&args[0], IrType::F64, name);
                    self.state.emit("    vextractf128 $1, %ymm0, %xmm1");
                    // acc = acc + p0
                    self.state
                        .emit_fmt(format_args!("    vaddsd %xmm0, %{}, %{}", name, name));
                    // ymm0.low becomes {p1, p1}; its upper half is dead after
                    // the earlier extract, so the VEX.128 upper-zero rule is
                    // harmless.
                    self.state.emit("    vunpckhpd %xmm0, %xmm0, %xmm0");
                    // acc = acc + p1
                    self.state
                        .emit_fmt(format_args!("    vaddsd %xmm0, %{}, %{}", name, name));
                    // xmm1 initially holds {p2,p3}.
                    self.state
                        .emit_fmt(format_args!("    vaddsd %xmm1, %{}, %{}", name, name));
                    self.state.emit("    vunpckhpd %xmm1, %xmm1, %xmm1");
                    // acc = acc + p3
                    self.state
                        .emit_fmt(format_args!("    vaddsd %xmm1, %{}, %{}", name, name));
                } else {
                    // Register pressure must not turn into a correctness hole.
                    // The transform supplies a private aligned alloca so the
                    // packed product can be spilled once and read lane-by-lane
                    // without clobbering an allocator-owned XMM register.
                    self.operand_to_reg(&args[base_index + 2], "rax");
                    self.state.emit("    vmovupd %ymm0, (%rax)");
                    self.state.reg_cache.invalidate_acc();
                    self.emit_fp_operand_to_xmm(&args[0], IrType::F64, "xmm0");
                    // Same VEX order as above: accumulator (src1) plus each
                    // lane memory operand (src2), strictly in lane order.
                    self.state.emit("    vaddsd (%rax), %xmm0, %xmm0");
                    self.state.emit("    vaddsd 8(%rax), %xmm0, %xmm0");
                    self.state.emit("    vaddsd 16(%rax), %xmm0, %xmm0");
                    self.state.emit("    vaddsd 24(%rax), %xmm0, %xmm0");
                    if let Some(d) = dest {
                        self.store_xmm_to(d, "xmm0", IrType::F64);
                    }
                }
            }
            IntrinsicOp::StrictRecipMulAddPackedF64x8 => {
                self.emit_strict_recip_packed_f64x8(dest.as_ref(), args);
            }
            IntrinsicOp::VecHorizontalAddF64x4 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // %scalar = horizontal_add(%vec) - AVX2 4×F64 → F64.
                // The generic loader handles both a protected stack home and
                // a width-aware register assignment.
                self.avx_load_arg(&args[0]);
                // Follow-up #3: when the scalar result is register-homed
                // (the XMM scan gives the horizontal combine the same
                // register as the remainder loop's carry web), emit the
                // reduction steps directly into the destination register
                // with 3-operand VEX so no store/copy move is needed at
                // the loop entry.  The scratch for the cross-lane halves
                // is %xmm1.  SOUNDNESS (red-team audit): %xmm2 is IN the
                // F64/XMM scan pool (regalloc_helpers keeps xmm2-xmm7 unless
                // the function contains the listed xmm2-clobbering emitters),
                // so a different value can be register-homed in %xmm2 and
                // live across this intrinsic — clobbering it as scratch
                // would corrupt that value, and the dest==%xmm1 case is only
                // knowable AFTER allocation (the function-level clobbers_xmm2
                // gate cannot cover it).  dest==%xmm1 therefore routes through
                // the legacy sequence below (compute in %xmm0 with %xmm1
                // scratch, then one store_xmm_to move — %xmm1 is scratch-only
                // and never in any pool, so the legacy shape is always safe).
                // vaddpd writes all 128 bits of the dest, so the final
                // vaddsd sees no stale upper bits and the sequence has no
                // false dependency on anything older.
                let direct_dest = dest
                    .and_then(|d| self.reg_assignments.get(&d.0).copied())
                    .filter(|&r| is_xmm_reg(r))
                    .map(phys_reg_name)
                    .filter(|&name| name != "xmm1");
                if let Some(name) = direct_dest {
                    // phys_reg_name yields the bare mnemonic ("xmm9").
                    let scratch = "%xmm1";
                    self.state
                        .emit_fmt(format_args!("    vextractf128 $1, %ymm0, {}", scratch));
                    self.state
                        .emit_fmt(format_args!("    vaddpd {}, %xmm0, %{}", scratch, name));
                    // CRITICAL: unpack the SUMMED halves (the vaddpd
                    // result), not the pre-sum input — the high lane of
                    // the sum (b+d) is what the final scalar add needs.
                    self.state.emit_fmt(format_args!(
                        "    vunpckhpd %{}, %{}, {}",
                        name, name, scratch
                    ));
                    self.state
                        .emit_fmt(format_args!("    vaddsd {}, %{}, %{}", scratch, name, name));
                } else {
                    self.state.emit("    vextractf128 $1, %ymm0, %xmm1");
                    self.state.emit("    vaddpd %xmm1, %xmm0, %xmm0");
                    self.state.emit("    vunpckhpd %xmm0, %xmm0, %xmm1");
                    self.state.emit("    vaddsd %xmm1, %xmm0, %xmm0");
                    if let Some(d) = dest {
                        self.store_xmm_to(d, "xmm0", IrType::F64);
                    }
                }
            }
            IntrinsicOp::VecHorizontalAddF64x2 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // %scalar = horizontal_add(%vec) - SSE2 2×F64 → F64
                self.sse_load_arg(&args[0], "xmm0");
                self.state.emit("    movapd %xmm0, %xmm1");
                self.state.emit("    unpckhpd %xmm0, %xmm1"); // xmm1 = {hi, hi}
                self.state.emit("    addsd %xmm1, %xmm0"); // xmm0.lo = lo + hi
                if let Some(d) = dest {
                    self.store_xmm_to(d, "xmm0", IrType::F64);
                }
            }
            IntrinsicOp::VecHorizontalAddI64x2 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // 2×I64 → I64 horizontal sum
                self.sse_load_arg(&args[0], "xmm0");
                self.state.emit("    pshufd $0xEE, %xmm0, %xmm1"); // xmm1 = {hi, hi}
                self.state.emit("    paddq %xmm1, %xmm0");
                self.state.emit("    movq %xmm0, %rax");
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::VecHorizontalAddI32x8 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // %scalar = horizontal_add(%vec) - AVX2 8×I32 → I32.
                // The generic loader handles both a protected stack home and
                // a width-aware register assignment.
                self.avx_load_arg(&args[0]);
                self.state.emit_fmt(format_args!(
                    "    {} $1, %ymm0, %xmm1",
                    crate::backend::x86_common::vextract128_name(self.avx2_enabled)
                ));
                self.state.emit("    vpaddd %xmm1, %xmm0, %xmm0");
                self.state.emit("    vpsrldq $8, %xmm0, %xmm1");
                self.state.emit("    vpaddd %xmm1, %xmm0, %xmm0");
                self.state.emit("    vpsrldq $4, %xmm0, %xmm1");
                self.state.emit("    vpaddd %xmm1, %xmm0, %xmm0");
                self.state.emit("    vmovd %xmm0, %eax");
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::VecHorizontalXorI32x8 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                self.avx_load_arg(&args[0]);
                self.state.emit_fmt(format_args!(
                    "    {} $1, %ymm0, %xmm1",
                    crate::backend::x86_common::vextract128_name(self.avx2_enabled)
                ));
                self.state.emit("    vpxor %xmm1, %xmm0, %xmm0");
                self.state.emit("    vpsrldq $8, %xmm0, %xmm1");
                self.state.emit("    vpxor %xmm1, %xmm0, %xmm0");
                self.state.emit("    vpsrldq $4, %xmm0, %xmm1");
                self.state.emit("    vpxor %xmm1, %xmm0, %xmm0");
                self.state.emit("    vmovd %xmm0, %eax");
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::VecHorizontalMinI32x8 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // %scalar = horizontal_min(%vec) - AVX2 8xI32 -> I32.
                // Same three-fold structure as the horizontal MAX, with
                // vpminsd; see that arm for why vpshufd (lane permute) and
                // not vpsrldq (zero-filling byte shift) is mandatory.
                self.avx_load_arg(&args[0]);
                // Halve 8->4: min of low 128 and high 128.
                self.state.emit_fmt(format_args!(
                    "    {} $1, %ymm0, %xmm1",
                    crate::backend::x86_common::vextract128_name(self.avx2_enabled)
                ));
                self.state.emit("    vpminsd %xmm1, %xmm0, %xmm0");
                // Reduce 4->2: permute lanes {2,3,0,1}, min-merge.
                self.state.emit("    vpshufd $0x4e, %xmm0, %xmm1");
                self.state.emit("    vpminsd %xmm1, %xmm0, %xmm0");
                // Reduce 2->1: permute lanes {1,0,3,2}, min-merge.
                self.state.emit("    vpshufd $0xb1, %xmm0, %xmm1");
                self.state.emit("    vpminsd %xmm1, %xmm0, %xmm0");
                self.state.emit("    vmovd %xmm0, %eax");
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::VecHorizontalMaxI32x8 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // %scalar = horizontal_max(%vec) - AVX2 8×I32 → I32.
                // x86 has no single smaxv, so reduce in three vpmaxsd steps.
                // CRITICAL: use vpshufd (lane permute, preserves sign bits)
                // — NOT vpsrldq (byte shift, zero-fills). A zero-fill would
                // compute max(lane, 0) which is WRONG for all-negative data
                // (find_max on negative integers): max(-5, 0) = 0 ≠ -5.
                // vpshufd keeps every lane's real value so the final max is
                // the true signed maximum.
                self.avx_load_arg(&args[0]);
                // Halve 8→4: max of low 128 and high 128.
                self.state.emit_fmt(format_args!(
                    "    {} $1, %ymm0, %xmm1",
                    crate::backend::x86_common::vextract128_name(self.avx2_enabled)
                ));
                self.state.emit("    vpmaxsd %xmm1, %xmm0, %xmm0");
                // Reduce 4→2: permute lanes {2,3,0,1}, max-merge.
                self.state.emit("    vpshufd $0x4e, %xmm0, %xmm1");
                self.state.emit("    vpmaxsd %xmm1, %xmm0, %xmm0");
                // Reduce 2→1: permute lanes {1,0,3,2}, max-merge.
                self.state.emit("    vpshufd $0xb1, %xmm0, %xmm1");
                self.state.emit("    vpmaxsd %xmm1, %xmm0, %xmm0");
                self.state.emit("    vmovd %xmm0, %eax");
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }
            IntrinsicOp::VecHorizontalAddI32x4 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // %scalar = horizontal_add(%vec) - SSE2 4×I32 → I32
                self.sse_load_arg(&args[0], "xmm0");
                self.state.emit("    movdqa %xmm0, %xmm1");
                self.state.emit("    psrldq $8, %xmm1"); // xmm1 = {0,0,a,b}
                self.state.emit("    paddd %xmm1, %xmm0");
                self.state.emit("    movdqa %xmm0, %xmm1");
                self.state.emit("    psrldq $4, %xmm1"); // xmm1 = {0,a,b,a+c}
                self.state.emit("    paddd %xmm1, %xmm0");
                self.state.emit("    movd %xmm0, %eax");
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
            }

            // ---- F32 reduction vector ops (8-wide AVX2 / 4-wide SSE2) ----
            IntrinsicOp::VecLoadF32x8 | IntrinsicOp::VecLoadF32x4 => {
                // Defer-aware store (single-use result folds into next op);
                // reuse register-allocated base/offset GPRs. An optional
                // third argument is a constant displacement (stencil tap),
                // folded into the SIB operand: `disp(%base,%idx)`.
                //
                // When the destination has an XMM home (defer-overflow or
                // broadcast promotion), load DIRECTLY into the home's YMM
                // name — no `%ymm0` staging move (OP-05a stencils).
                let is8 = matches!(op, IntrinsicOp::VecLoadF32x8);
                let disp = Self::vec_disp_arg(args, 2);
                let aligned16 = !is8 && self.vec_access_is_aligned16(&args[0], &args[1], disp);
                let f32_load_mnem = self.vec128_mov_mnemonic(aligned16, 1);
                let mem = self.vec_mem_operand(&args[0], &args[1], disp);
                let mut loaded_home = false;
                if let Some(d) = dest {
                    if let Some(&reg) = self.reg_assignments.get(&d.0) {
                        if is_xmm_reg(reg) {
                            let name = phys_reg_name_256(reg);
                            if is8 {
                                self.state
                                    .emit_fmt(format_args!("    vmovups {}, %{}", mem, name));
                            } else {
                                let n128 = phys_reg_name(reg);
                                self.state.emit_fmt(format_args!(
                                    "    {} {}, %{}",
                                    f32_load_mnem, mem, n128
                                ));
                            }
                            self.state.vector_values.insert(d.0);
                            self.state.vec_claim_live_reg(d.0, name);
                            self.state.vec_last_store_val = Some(d.0);
                            self.state.vec_last_store_reg = true;
                            self.state.vec_last_store_reg_name = Some(name);
                            loaded_home = true;
                        }
                    }
                }
                if !loaded_home {
                    // Commit a pending deferred %ymm0 result before
                    // clobbering the scratch register (see VecLoadF64x4).
                    self.flush_pending_vec_store_impl();
                    if is8 {
                        self.state
                            .emit_fmt(format_args!("    vmovups {}, %ymm0", mem));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    {} {}, %xmm0", f32_load_mnem, mem));
                    }
                }
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    if !loaded_home {
                        if is8 {
                            self.avx_store_dest(d);
                        } else {
                            self.sse_store_dest(d, "xmm0");
                        }
                    }
                }
            }
            IntrinsicOp::VecAddF32x8 | IntrinsicOp::VecAddF32x4 => {
                if let Some(d) = dest {
                    match op {
                        IntrinsicOp::VecAddF32x8 => {
                            self.emit_avx_binary_256(d, args, "vaddps", true)
                        }
                        IntrinsicOp::VecAddF32x4 => self.emit_sse_binary_128(d, args, "addps"),
                        _ => unreachable!(),
                    }
                }
            }
            IntrinsicOp::VecMulF32x8 | IntrinsicOp::VecMulF32x4 => {
                if let Some(d) = dest {
                    match op {
                        IntrinsicOp::VecMulF32x8 => {
                            self.emit_avx_binary_256(d, args, "vmulps", true)
                        }
                        IntrinsicOp::VecMulF32x4 => self.emit_sse_binary_128(d, args, "mulps"),
                        _ => unreachable!(),
                    }
                }
            }
            IntrinsicOp::VecFmaF32x8 => {
                if let Some(d) = dest {
                    self.emit_avx_reduction_fma(d, args, "vfmadd231ps");
                }
            }
            IntrinsicOp::VecMaddF32x8 => {
                if let Some(d) = dest {
                    self.emit_avx_map_fma(d, args, "vfmadd132ps");
                }
            }
            IntrinsicOp::FixedDistanceF32x8 => {
                if let Some(d) = dest {
                    self.emit_fixed_distance(d, args, false);
                }
            }
            IntrinsicOp::FixedDistanceF64x4 => {
                if let Some(d) = dest {
                    self.emit_fixed_distance(d, args, true);
                }
            }
            IntrinsicOp::VecHorizontalAddF32x8 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // 8×F32 → F32: cross-lane-safe halving reduction.
                self.avx_load_arg(&args[0]);
                // Follow-up #3: when the scalar result is register-homed
                // (XMM scan + FP copy web), emit the reduction directly
                // into the destination register with 3-operand VEX so no
                // store/copy move is needed at the remainder-loop entry.
                // Scratch is %xmm1.  SOUNDNESS (red-team audit): %xmm2 is IN
                // the F64/XMM scan pool (see the F64x4 arm above), so a value
                // homed in %xmm2 and live across this intrinsic would be
                // corrupted by using it as scratch; dest==%xmm1 is only
                // knowable after allocation, so it routes through the legacy
                // sequence below (always safe — %xmm1 is never in a pool).
                // vaddps writes all 128 bits of the dest, so the later steps
                // see no stale upper bits.
                let direct_dest = dest
                    .and_then(|d| self.reg_assignments.get(&d.0).copied())
                    .filter(|&r| is_xmm_reg(r))
                    .map(phys_reg_name)
                    .filter(|&name| name != "xmm1");
                if let Some(name) = direct_dest {
                    let scratch = "%xmm1";
                    self.state
                        .emit_fmt(format_args!("    vextractf128 $1, %ymm0, {}", scratch));
                    self.state
                        .emit_fmt(format_args!("    vaddps {}, %xmm0, %{}", scratch, name)); // [s0 s1 s2 s3]
                    self.state
                        .emit_fmt(format_args!("    vmovshdup %{}, {}", name, scratch)); // [s1 s1 s3 s3]
                    self.state
                        .emit_fmt(format_args!("    vaddps {}, %{}, %{}", scratch, name, name)); // [s0+s1, .., s2+s3, ..]
                    self.state.emit_fmt(format_args!(
                        "    vshufps $0xAA, %{}, %{}, {}",
                        name, name, scratch
                    )); // lanes {2,2,2,2}
                    self.state
                        .emit_fmt(format_args!("    vaddss {}, %{}, %{}", scratch, name, name)); // (s0+s1)+(s2+s3)
                } else {
                    self.state.emit("    vextractf128 $1, %ymm0, %xmm1");
                    self.state.emit("    vaddps %xmm1, %xmm0, %xmm0"); // [s0 s1 s2 s3]
                    self.state.emit("    vmovshdup %xmm0, %xmm1"); // [s1 s1 s3 s3]
                    self.state.emit("    vaddps %xmm1, %xmm0, %xmm0"); // [s0+s1, .., s2+s3, ..]
                    self.state.emit("    vshufps $0xAA, %xmm0, %xmm0, %xmm1"); // lanes {2,2,2,2}
                    self.state.emit("    vaddss %xmm1, %xmm0, %xmm0"); // (s0+s1)+(s2+s3)
                    if let Some(d) = dest {
                        self.store_xmm_to(d, "xmm0", IrType::F32);
                    }
                }
            }
            IntrinsicOp::VecHorizontalAddF32x4 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // 4×F32 → F32 (SSE2-only instruction sequence).
                self.sse_load_arg(&args[0], "xmm0");
                self.state.emit("    movaps %xmm0, %xmm1");
                self.state.emit("    movhlps %xmm0, %xmm1"); // xmm1 = [s2 s3 s2 s3]
                self.state.emit("    addps %xmm1, %xmm0"); // [s0+s2, s1+s3, ..]
                self.state.emit("    movaps %xmm0, %xmm1"); // refresh shuffle source
                self.state.emit("    shufps $0x55, %xmm0, %xmm1"); // [s1+s3 ×4]
                self.state.emit("    addss %xmm1, %xmm0"); // (s0+s2)+(s1+s3)
                if let Some(d) = dest {
                    self.store_xmm_to(d, "xmm0", IrType::F32);
                }
            }
            IntrinsicOp::VecZeroF32x8 | IntrinsicOp::VecZeroF32x4 => {
                self.flush_pending_vec_store_impl();
                // SCRATCH-ONLY invalidation, same contract as the F32x8
                // broadcast above: the zero idiom writes ONE bank — the
                // destination's home when it has one, else `%ymm0` — and the
                // claim recorded below evicts that bank. Wiping every claim
                // here forced unrelated live values back to their slots.
                self.state.invalidate_vec_scratch_peephole();
                let is8 = matches!(op, IntrinsicOp::VecZeroF32x8);
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    let assigned = self
                        .reg_assignments
                        .get(&d.0)
                        .copied()
                        .filter(|r| is_xmm_reg(*r));
                    if let Some(reg) = assigned {
                        let name = if is8 {
                            phys_reg_name_256(reg)
                        } else {
                            phys_reg_name(reg)
                        };
                        if is8 {
                            self.state.emit_fmt(format_args!(
                                "    vxorps %{}, %{}, %{}",
                                name, name, name
                            ));
                        } else {
                            self.state
                                .emit_fmt(format_args!("    xorps %{}, %{}", name, name));
                        }
                        self.state.vec_claim_live_reg(d.0, name);
                    } else if is8 {
                        self.state.emit("    vxorps %ymm0, %ymm0, %ymm0");
                        self.avx_store_dest(d);
                    } else {
                        self.state.emit("    xorps %xmm0, %xmm0");
                        self.sse_store_dest(d, "xmm0");
                    }
                }
            }
            IntrinsicOp::VecZeroF64x4 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // %dest_vec = {0.0, 0.0, 0.0, 0.0} - AVX2 4×F64
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    if let Some(&reg) = self.reg_assignments.get(&d.0).filter(|r| is_xmm_reg(**r)) {
                        let name = phys_reg_name_256(reg);
                        self.state
                            .emit_fmt(format_args!("    vxorpd %{}, %{}, %{}", name, name, name));
                        self.state.vec_claim_live_reg(d.0, name);
                    } else {
                        self.state.emit("    vxorpd %ymm0, %ymm0, %ymm0");
                        self.avx_store_dest(d);
                    }
                }
            }
            IntrinsicOp::VecZeroF64x2 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // %dest_vec = {0.0, 0.0} - SSE2 2×F64
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    if let Some(&reg) = self.reg_assignments.get(&d.0).filter(|r| is_xmm_reg(**r)) {
                        let name = phys_reg_name(reg);
                        self.state
                            .emit_fmt(format_args!("    xorpd %{}, %{}", name, name));
                        self.state.vec_claim_live_reg(d.0, name);
                    } else {
                        self.state.emit("    xorpd %xmm0, %xmm0");
                        self.sse_store_dest(d, "xmm0");
                    }
                }
            }
            IntrinsicOp::VecZeroI64x2 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    if let Some(&reg) = self.reg_assignments.get(&d.0).filter(|r| is_xmm_reg(**r)) {
                        let name = phys_reg_name(reg);
                        self.state
                            .emit_fmt(format_args!("    pxor %{}, %{}", name, name));
                        self.state.vec_claim_live_reg(d.0, name);
                    } else {
                        self.state.emit("    pxor %xmm0, %xmm0");
                        self.sse_store_dest(d, "xmm0");
                    }
                }
            }
            IntrinsicOp::VecZeroI32x8 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // %dest_vec = {0, 0, 0, 0, 0, 0, 0, 0} - AVX2 8×I32
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    if let Some(&reg) = self.reg_assignments.get(&d.0).filter(|r| is_xmm_reg(**r)) {
                        let name = phys_reg_name_256(reg);
                        self.state
                            .emit_fmt(format_args!("    vpxor %{}, %{}, %{}", name, name, name));
                        self.state.vec_claim_live_reg(d.0, name);
                    } else {
                        self.state.emit("    vpxor %ymm0, %ymm0, %ymm0");
                        self.avx_store_dest(d);
                    }
                }
            }
            IntrinsicOp::VecZeroI32x4 => {
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                // %dest_vec = {0, 0, 0, 0} - SSE2 4×I32
                if let Some(d) = dest {
                    self.state.vector_values.insert(d.0);
                    if let Some(&reg) = self.reg_assignments.get(&d.0).filter(|r| is_xmm_reg(**r)) {
                        let name = phys_reg_name(reg);
                        self.state
                            .emit_fmt(format_args!("    pxor %{}, %{}", name, name));
                        self.state.vec_claim_live_reg(d.0, name);
                    } else {
                        self.state.emit("    pxor %xmm0, %xmm0");
                        self.sse_store_dest(d, "xmm0");
                    }
                }
            }
            // AArch64-only intrinsics must never reach the x86 emitter; fall
            // through to the loud "unhandled" diagnostic below rather than
            // silently no-opping (which would miscompile). This covers
            // Lev's VecSadalp/VecSmlal* widening reductions too — the sadalp
            // transform is gated to the AArch64 pipeline entry.
            // Generic SIMD family (512-bit + FP): emitted by intrinsics_simd.rs.
            _ => {
                if !self.emit_simd_op(dest, op, dest_ptr, args) {
                    // A silently skipped intrinsic leaves its destination
                    // uninitialised and the object file "successfully"
                    // compiled — the worst failure mode a compiler has.  The
                    // driver maps this panic to `ccc: internal error` and a
                    // non-zero exit (lib.rs compiler_main), so the build
                    // stops here instead of at run time.
                    panic!(
                        "unhandled intrinsic op {:?} (dest_ptr={}, args={}) — no x86-64 lowering \
                         for this operation under the active ISA; this is a compiler bug",
                        op,
                        dest_ptr.is_some(),
                        args.len()
                    );
                }
            }
        }
    }

    /// Helper: Get stack slot for an operand if it's a Value
    fn get_slot_for_operand(&self, op: &Operand) -> Option<StackSlot> {
        match op {
            Operand::Value(v) => self.state.get_slot(v.0),
            _ => None,
        }
    }

    /// Emit a complete fixed-width squared distance directly to xmm0. The SLP
    /// legality proof guarantees contiguous full vectors and an immediate FP
    /// return; folding the second base into `vsubp*` avoids transient vector
    /// homes and exactly matches the target's three-operand dataflow.
    fn emit_fixed_distance(&mut self, dest: &Value, args: &[Operand], f64_lanes: bool) {
        assert!(args.len() == 2, "fixed distance expects two base pointers");
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        let is_gpr = |r: PhysReg| (1..=16).contains(&r.0);
        let a_reg = self.operand_reg(&args[0]).filter(|r| is_gpr(*r));
        let b_reg = self.operand_reg(&args[1]).filter(|r| is_gpr(*r));
        let (a, b) = match (a_reg, b_reg) {
            (Some(a), Some(b)) => (phys_reg_name(a).to_string(), phys_reg_name(b).to_string()),
            (Some(a), None) => {
                self.operand_to_reg(&args[1], "rax");
                (phys_reg_name(a).to_string(), "rax".to_string())
            }
            (None, Some(b)) => {
                self.operand_to_reg(&args[0], "rax");
                ("rax".to_string(), phys_reg_name(b).to_string())
            }
            (None, None) => {
                self.operand_to_reg(&args[0], "rax");
                self.state.emit("    movq %rax, %rdi");
                self.operand_to_reg(&args[1], "rax");
                ("rdi".to_string(), "rax".to_string())
            }
        };
        if f64_lanes {
            self.state
                .emit_fmt(format_args!("    vmovupd (%{}), %ymm0", a));
            self.state
                .emit_fmt(format_args!("    vsubpd (%{}), %ymm0, %ymm0", b));
            self.state.emit("    vmulpd %ymm0, %ymm0, %ymm0");
            self.state.emit("    vextractf128 $1, %ymm0, %xmm1");
            self.state.emit("    vaddpd %xmm1, %xmm0, %xmm0");
            self.state.emit("    vshufpd $1, %xmm0, %xmm0, %xmm1");
            self.state.emit("    vaddsd %xmm1, %xmm0, %xmm0");
        } else {
            self.state
                .emit_fmt(format_args!("    vmovups (%{}), %ymm0", a));
            self.state
                .emit_fmt(format_args!("    vsubps (%{}), %ymm0, %ymm0", b));
            self.state.emit("    vmulps %ymm0, %ymm0, %ymm0");
            self.state.emit("    vextractf128 $1, %ymm0, %xmm1");
            self.state.emit("    vaddps %xmm1, %xmm0, %xmm0");
            self.state.emit("    vshufpd $1, %xmm0, %xmm0, %xmm1");
            self.state.emit("    vaddps %xmm1, %xmm0, %xmm0");
            self.state.emit("    vmovshdup %xmm0, %xmm1");
            self.state.emit("    vaddss %xmm1, %xmm0, %xmm0");
        }
        // The `%ymm0` this wrote is cleaned where control leaves the
        // function (`x86_vzeroupper`), not behind every use of the kernel.
        self.state.direct_fp_result = Some(dest.0);
    }

    /// Emit a contract-legal affine map as `input * scale + bias`.  Broadcast
    /// scale/bias values normally have assigned YMM families, while the packed
    /// input streams through ymm0 from the preceding load.
    ///
    /// Scratch discipline: %ymm0/%ymm1 are RESERVED (never RA-assigned — the
    /// XMM pool starts at xmm2), so they are the only safe scratch registers.
    /// %ymm2..%ymm15 are assigned homes whose contents stay live across loop
    /// iterations: using one as scratch clobbers a live vector and every
    /// following iteration reads the wrong broadcast (the map-tree kernels
    /// with non-broadcast FMA operands exposed exactly this). The fallback
    /// therefore uses each operand's assigned home directly, a slot-homed
    /// operand as the memory source, and copies at most ONE operand through
    /// %ymm1.
    fn emit_avx_map_fma(&mut self, dest: &Value, args: &[Operand], mnemonic: &str) {
        let folded = self
            .state
            .pending_vec_memfold
            .as_ref()
            .map(|pf| pf.val)
            .filter(|pv| {
                args.iter()
                    .any(|a| matches!(a, Operand::Value(v) if v.0 == *pv))
            });
        self.emit_avx_map_fma_inner(dest, args, mnemonic);
        if folded.is_some() {
            self.state.pending_vec_memfold = None;
        }
    }

    /// Re-encode a 132-family FMA mnemonic to its 213/231 sibling.
    ///
    /// The three FMA3 forms differ only in operand POSITION — the sign
    /// structure (±product ±addend) attaches to the algebraic terms, not
    /// the operand slots — so every family mnemonic has exact siblings
    /// that compute the same value with the memory operand in a different
    /// role (213: the addend; 231: a multiplicand). This is the complete,
    /// CLOSED mapping over the eight family mnemonics the map-FMA emitter
    /// accepts: an unknown string fails loudly instead of silently
    /// passing through. (The `str::replace("132", …)` this replaces was
    /// correct for all eight spellings but a silent no-op for any future
    /// mnemonic lacking a "132" infix — the wrong answer for a
    /// correctness-critical re-encoding.)
    fn fma_form_reencode(mnemonic: &str, to_231: bool) -> &'static str {
        match mnemonic {
            "vfmadd132pd" => {
                if to_231 {
                    "vfmadd231pd"
                } else {
                    "vfmadd213pd"
                }
            }
            "vfmadd132ps" => {
                if to_231 {
                    "vfmadd231ps"
                } else {
                    "vfmadd213ps"
                }
            }
            "vfmsub132pd" => {
                if to_231 {
                    "vfmsub231pd"
                } else {
                    "vfmsub213pd"
                }
            }
            "vfmsub132ps" => {
                if to_231 {
                    "vfmsub231ps"
                } else {
                    "vfmsub213ps"
                }
            }
            "vfnmadd132pd" => {
                if to_231 {
                    "vfnmadd231pd"
                } else {
                    "vfnmadd213pd"
                }
            }
            "vfnmadd132ps" => {
                if to_231 {
                    "vfnmadd231ps"
                } else {
                    "vfnmadd213ps"
                }
            }
            "vfnmsub132pd" => {
                if to_231 {
                    "vfnmsub231pd"
                } else {
                    "vfnmsub213pd"
                }
            }
            "vfnmsub132ps" => {
                if to_231 {
                    "vfnmsub231ps"
                } else {
                    "vfnmsub213ps"
                }
            }
            other => unreachable!("not a 132-family FMA mnemonic: {other}"),
        }
    }

    fn emit_avx_map_fma_inner(&mut self, dest: &Value, args: &[Operand], mnemonic: &str) {
        assert!(args.len() == 3, "{} expects input, scale, bias", mnemonic);
        // All-homed register form (the GNU-vector contraction shape
        // `vecfma` produces: three register-valued operands, a homed
        // result). FMA3 is destructive — the destination is also a source
        // — so the form is chosen by which operand the result's own home
        // already holds; otherwise ONE register copy stages a multiplicand
        // into it. The sign structure attaches to the algebraic terms, so
        // every family re-encodes exactly (`fma_form_reencode`):
        //   d == a:     <fam132> b, c, d      d = d·b ± c
        //   d == b:     <fam132> a, c, d      d = d·a ± c
        //   d == c:     <fam231> b, a, d      d = a·b ± d   (231: ±d)
        //   otherwise:  vmovaps a, d ; <fam132> b, c, d
        // Term check per SDM for the 231 arm, all four families: vfmadd231
        // d = a·b + d, vfmsub231 d = a·b − d, vfnmadd231 d = −a·b + d,
        // vfnmsub231 d = −a·b − d — each the family's algebra with c = d.
        // Operands are read before the write, so a multiple alias
        // (`d == a == c`, the product `a*b + a` coalesced onto a) is also
        // exact through the first arm.
        if let Some(homes) = self.all_vec_homes_256(&[&args[0], &args[1], &args[2]], dest) {
            let (a, b, c, d) = (
                homes[0].clone(),
                homes[1].clone(),
                homes[2].clone(),
                homes[3].clone(),
            );
            let form132 = mnemonic;
            if d == a {
                self.state
                    .emit_fmt(format_args!("    {} {}, {}, {}", form132, b, c, d));
            } else if d == b {
                self.state
                    .emit_fmt(format_args!("    {} {}, {}, {}", form132, a, c, d));
            } else if d == c {
                let form231 = Self::fma_form_reencode(mnemonic, true);
                self.state
                    .emit_fmt(format_args!("    {} {}, {}, {}", form231, b, a, d));
            } else {
                self.state
                    .emit_fmt(format_args!("    vmovaps {}, {}", a, d));
                self.state
                    .emit_fmt(format_args!("    {} {}, {}, {}", form132, b, c, d));
            }
            self.note_vec_dest_in_home(dest, &d);
            return;
        }
        // VLFOLD forms (ICX saxpy shape): one of the three operands is an
        // elided single-use load and the FMA takes its SOURCE memory
        // operand directly, exactly like the audited binary emitter
        // (`emit_avx_binary_256_inner`). The Intel form algebra, with the
        // sign structure attached to the algebraic TERMS (invariant under
        // the operand permutation, re-derived against the SDM for all
        // four families — the 132-family mnemonic re-encodes exactly):
        //   fold = addend      (213): `<fam213> MEM, %src2, %dst` where
        //                         dst holds a MULTIPLICAND (the streamed
        //                         input), src2 the other multiplicand
        //                         (typically the homed broadcast), MEM
        //                         the folded bias.
        //   fold = multiplicand (231): `<fam231> MEM, %src2, %dst` where
        //                         dst holds the ADDEND (the streamed
        //                         bias), src2 the other multiplicand,
        //                         MEM the folded input.
        // Operand resolution mirrors the binary arm: a register source is
        // the operand's RA home or the scratch register holding its
        // DEFERRED store (consumed in place — the pending store never
        // fires; 256-bit pendings only, a 128-bit-named register would
        // splice a mixed-width operand into a YMM instruction). The
        // destination takes the dst-operand's OWN home (free: the
        // single-use operand dies at this instruction — the classic
        // destructive-form register reuse), its deferred scratch, or a
        // load into a free scratch register.
        //
        // RESOLUTION IS MANDATORY (the binary arm's rule): when a fold
        // names one of this op's operands — guaranteed by the
        // emit_intrinsic_impl safety net — this arm either CONSUMES the
        // fold or falls through, and every ordinary path below re-issues
        // or materialises it. A pending fold is never left dangling past
        // this intrinsic, so no later fast path can read the phantom
        // register the allocator reserved for the elided value.
        if let (Some(pf), Operand::Value(m0), Operand::Value(m1), Operand::Value(bias)) = (
            self.state.pending_vec_memfold.clone(),
            &args[0],
            &args[1],
            &args[2],
        ) {
            let (pv, mem) = (pf.val, pf.mem.clone());
            // Memfold-aware home: the live fold's value has no
            // materialised register — the RA reserved one but the elided
            // load never wrote it. Reporting that register here is how a
            // consumer silently reads garbage (the v6 clamp class).
            let home = |this: &Self, v: &Value| -> Option<PhysReg> {
                if v.0 == pv {
                    return None;
                }
                this.reg_assignments
                    .get(&v.0)
                    .copied()
                    .filter(|r| is_xmm_reg(*r))
            };
            // The scratch register holding an operand's DEFERRED store,
            // if that single-use store is still pending.
            let held = |this: &Self, v: &Value| -> Option<&'static str> {
                this.state
                    .pending_vec_store
                    .filter(|(p, _, wide)| *p == v.0 && *wide)
                    .map(|(_, r, _)| r)
            };
            // Shared tail: emit `<fam> MEM, %src2, %dst` with the full
            // result bookkeeping. `dst` must already hold the dst-operand
            // (dying home / deferred scratch / staged load).
            //
            // DST-HOMING SOUNDNESS: an operand's register home may serve as
            // dst ONLY when the operand provably dies at this instruction —
            // `vector_dying_values` (single use, same block as the def)
            // plus a live-regs claim on that home in THIS block (the
            // claim map is reset at block boundaries, which is what
            // excludes the loop-invariant broadcast: one static use site,
            // read by every iteration, claimed only in the preheader).
            // Any other home is read-only (src2) or stays untouched.
            let dying_home = |this: &Self, v: &Value, home: PhysReg| -> bool {
                let name = phys_reg_name_256(home);
                this.state.vector_dying_values.contains(&v.0)
                    && this.state.vec_live_regs.get(&v.0).copied() == Some(name)
            };
            let emit_2xx = |this: &mut Self,
                            form: &str,
                            src2: String,
                            dst: &'static str,
                            consumed_pending: bool| {
                if consumed_pending {
                    // The held operand's store never fires: its only use
                    // is this instruction (the VDEFER single-use window).
                    this.state.pending_vec_store = None;
                }
                this.state
                    .emit_fmt(format_args!("    {} {}, {}, %{}", form, mem, src2, dst));
                this.state.pending_vec_memfold = None;
                // The result now owns dst's bank: every OTHER value's
                // claim on it (the dying dst-operand's, in particular)
                // just ended.
                this.state.vec_evict_bank_except(dst, dest.0);
                this.state.vec_last_store_reg = false;
                this.avx_store_dest_from(dest, dst);
            };
            let dest_home = self
                .reg_assignments
                .get(&dest.0)
                .copied()
                .filter(|r| is_xmm_reg(*r));
            // 213: the fold is the addend. Both multiplicands must be
            // free of the fold (an aliased multiplicand would have to be
            // the memory operand AND a register source at once; the
            // matcher's alias-free gate makes this unreachable, the check
            // stays defensive).
            if bias.0 == pv && m0.0 != pv && m1.0 != pv {
                // ZERO-COPY PREFERENCE (form 213 into dest's own home):
                // when the allocator coalesced a multiplicand onto `dest`'s
                // home (e.g. a loop accumulator `acc = fma(acc, k, load)`
                // whose PHI is not in `vector_dying_values`), emitting
                // `<fam213> MEM, %src2, %dh` updates `dest` in place with
                // zero register copies before or after.
                if let Some(dh) = dest_home {
                    for (d_op, s_op) in [(m0, m1), (m1, m0)] {
                        if home(self, d_op) == Some(dh)
                            && let Some(src2) = home(self, s_op)
                                .map(|r| format!("%{}", phys_reg_name_256(r)))
                                .or_else(|| held(self, s_op).map(|h| format!("%{h}")))
                        {
                            let consumed = held(self, s_op).is_some();
                            emit_2xx(
                                self,
                                Self::fma_form_reencode(mnemonic, false),
                                src2,
                                phys_reg_name_256(dh),
                                consumed,
                            );
                            return;
                        }
                    }
                }
                // Two orders (the multiplicands commute). PREFERENCE: an
                // order whose dst-operand dies in its home (zero staging,
                // the GCC/ICX saxpy shape) beats one that merely resolves
                // src2 and stages the dst-operand through a scratch — so
                // every order is checked for a dying-home dst BEFORE any
                // staging fallback is taken.
                let mut staged: Option<(String, bool, &Operand)> = None;
                for (d_op, s_op, d_arg) in [(m0, m1, &args[0]), (m1, m0, &args[1])] {
                    let src2 = home(self, s_op)
                        .map(|r| format!("%{}", phys_reg_name_256(r)))
                        .or_else(|| held(self, s_op).map(|h| format!("%{h}")));
                    let Some(src2) = src2 else {
                        continue;
                    };
                    let consumed = held(self, s_op).is_some();
                    if let Some(dr) = home(self, d_op).filter(|&r| dying_home(self, d_op, r)) {
                        let dst = phys_reg_name_256(dr);
                        emit_2xx(
                            self,
                            Self::fma_form_reencode(mnemonic, false),
                            src2,
                            dst,
                            consumed,
                        );
                        return;
                    }
                    if let Some(h) = held(self, d_op) {
                        emit_2xx(
                            self,
                            Self::fma_form_reencode(mnemonic, false),
                            src2,
                            h,
                            consumed,
                        );
                        return;
                    }
                    staged = staged.or(Some((src2, consumed, d_arg)));
                }
                if let Some((src2, consumed, d_arg)) = staged {
                    // Stage directly into `dest`'s own home when it does not
                    // collide with `src2` (saving the trailing copy);
                    // otherwise stage into the scratch `src2` is not using.
                    let scratch: &'static str = if src2 == "%ymm0" { "ymm1" } else { "ymm0" };
                    let target: &'static str = dest_home
                        .map(phys_reg_name_256)
                        .filter(|&name| src2.strip_prefix('%') != Some(name))
                        .unwrap_or(scratch);
                    self.avx_load_arg_to(d_arg, target);
                    emit_2xx(
                        self,
                        Self::fma_form_reencode(mnemonic, false),
                        src2,
                        target,
                        consumed,
                    );
                    return;
                }
            }
            // 231: the fold is a multiplicand. The addend streams in dst;
            // src2 is the OTHER multiplicand (which must not itself be
            // the fold — see above).
            if (m0.0 == pv || m1.0 == pv) && bias.0 != pv {
                let other = if m0.0 == pv { m1 } else { m0 };
                // ZERO-COPY PREFERENCE (form 132): the result's OWN home
                // already holds the streamed multiplicand `other` — the
                // allocator coalesced them because `other` is single-use —
                // so the fold can be the MULTIPLIER and `other` the
                // accumulator: `d = d * MEM + addend`, one instruction and
                // no staging. This is the `_mm*_fma(mul_reg, *(p), addend)`
                // shape and exactly GCC's `vfmadd132ps (%rdi), %ymm1,
                // %ymm0`; the pre-132 emitter could only spell it as
                // 231-into-the-addend, which cost `vmovaps` + scratch +
                // `vmovdqa` (measured: 4 instructions vs GCC's 1, the
                // `fma_load_a/b/pd` homing-budget failure). Gated on the
                // DEST home so the write is one the RA already expects.
                if let Some(dh) = dest_home {
                    if home(self, other) == Some(dh) {
                        if let Some(src2) = home(self, bias)
                            .map(|r| format!("%{}", phys_reg_name_256(r)))
                            .or_else(|| held(self, bias).map(|h| format!("%{h}")))
                        {
                            let consumed = held(self, bias).is_some();
                            emit_2xx(self, mnemonic, src2, phys_reg_name_256(dh), consumed);
                            return;
                        }
                    }
                }
                let src2 = home(self, other)
                    .map(|r| format!("%{}", phys_reg_name_256(r)))
                    .or_else(|| held(self, other).map(|h| format!("%{h}")));
                if let Some(src2) = src2 {
                    let consumed = held(self, other).is_some();
                    // ZERO-COPY PREFERENCE (form 231 into dest's own home):
                    // e.g. a dot-product/SAXPY loop `acc = fma(load, k, acc)`
                    // where the accumulator PHI is coalesced onto `dest_home`.
                    if let Some(dh) = dest_home
                        && home(self, bias) == Some(dh)
                    {
                        emit_2xx(
                            self,
                            Self::fma_form_reencode(mnemonic, true),
                            src2,
                            phys_reg_name_256(dh),
                            consumed,
                        );
                        return;
                    }
                    if let Some(dr) = home(self, bias).filter(|&r| dying_home(self, bias, r)) {
                        let dst = phys_reg_name_256(dr);
                        emit_2xx(
                            self,
                            Self::fma_form_reencode(mnemonic, true),
                            src2,
                            dst,
                            consumed,
                        );
                        return;
                    }
                    if let Some(h) = held(self, bias) {
                        emit_2xx(
                            self,
                            Self::fma_form_reencode(mnemonic, true),
                            src2,
                            h,
                            consumed,
                        );
                        return;
                    }
                    let scratch: &'static str = if src2 == "%ymm0" { "ymm1" } else { "ymm0" };
                    let target: &'static str = dest_home
                        .map(phys_reg_name_256)
                        .filter(|&name| src2.strip_prefix('%') != Some(name))
                        .unwrap_or(scratch);
                    self.avx_load_arg_to(&args[2], target);
                    emit_2xx(
                        self,
                        Self::fma_form_reencode(mnemonic, true),
                        src2,
                        target,
                        consumed,
                    );
                    return;
                }
            }
            // No 2XX form applied (the fold aliases operands across
            // roles, or no register source resolved): fall through to the
            // hardened ordinary paths, which re-issue or materialise the
            // fold — the RESOLUTION IS MANDATORY rule above.
        }
        if let (Operand::Value(input), Operand::Value(scale), Operand::Value(bias)) =
            (&args[0], &args[1], &args[2])
        {
            let input_held = self.state.vec_last_store_reg
                && self.state.vec_last_store_val == Some(input.0)
                && self.state.vec_last_store_reg_name == Some("ymm0");
            // Memfold-aware sources (see the VLFOLD arm's `home`): an
            // elided scale/bias has no materialised register, and the
            // fast path must not read the phantom home. An elided input
            // is excluded by `input_held` itself (an elided load never
            // stores, so no last-store entry can name it).
            let live_fold = |this: &Self, v: &Value| -> bool {
                this.state
                    .pending_vec_memfold
                    .as_ref()
                    .is_some_and(|pf| pf.val == v.0)
            };
            let scale_reg = self
                .reg_assignments
                .get(&scale.0)
                .copied()
                .filter(|r| is_xmm_reg(*r))
                .filter(|_| !live_fold(self, scale));
            let bias_reg = self
                .reg_assignments
                .get(&bias.0)
                .copied()
                .filter(|r| is_xmm_reg(*r))
                .filter(|_| !live_fold(self, bias));
            if let (true, Some(scale_reg), Some(bias_reg)) = (input_held, scale_reg, bias_reg) {
                self.state.emit_fmt(format_args!(
                    "    {} %{}, %{}, %ymm0",
                    mnemonic,
                    phys_reg_name_256(scale_reg),
                    phys_reg_name_256(bias_reg)
                ));
                if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(input.0) {
                    self.state.pending_vec_store = None;
                }
                self.state.vec_last_store_reg = false;
                self.avx_store_dest(dest);
                return;
            }
        }

        // Fallback: the input streams through %ymm0. Every operand source is
        // chosen so that no RA-assigned home (%ymm2..%ymm15) is ever written:
        // homed operands are read directly as VEX sources, a slot-homed
        // operand is read as the memory source (legal in the multiplier
        // position), and at most ONE operand is copied through the reserved
        // %ymm1.
        self.avx_load_arg(&args[0]);

        let operand_reg_source = |this: &Self, arg: &Operand| -> Option<String> {
            let Operand::Value(v) = arg else {
                return None;
            };
            // Memfold-aware (LOAD-BEARING, mirrors `vec_home_256`): a value
            // whose load was elided into `pending_vec_memfold` has no
            // materialised contents — the register the allocator reserved
            // for it was never written. Reporting that register as a
            // source is how a consumer silently reads garbage; returning
            // None routes the operand through `avx_load_arg_to` (which
            // re-issues the load) or the `memfold_operand` memory source
            // in the (None, None) arm below.
            if this.memfold_operand(arg).is_some() {
                return None;
            }
            if let Some(&reg) = this.reg_assignments.get(&v.0) {
                if is_xmm_reg(reg) {
                    return Some(format!("%{}", phys_reg_name_256(reg)));
                }
                return None;
            }
            // A value provably sitting in a non-reserved YMM register within
            // this block can be read directly.
            if let Some(held) = this.state.vec_live_ymm(v.0) {
                if held != "ymm0" && held != "ymm1" {
                    return Some(format!("%{}", held));
                }
                return None;
            }
            None
        };

        let scale_reg = operand_reg_source(self, &args[1]);
        let bias_reg = operand_reg_source(self, &args[2]);

        match (scale_reg, bias_reg) {
            (Some(scale), Some(bias)) => {
                self.state
                    .emit_fmt(format_args!("    {} {}, {}, %ymm0", mnemonic, scale, bias));
                self.state.vec_last_store_reg = false;
                self.avx_store_dest(dest);
            }
            (Some(scale), None) => {
                self.avx_load_arg_to(&args[2], "ymm1");
                self.state
                    .emit_fmt(format_args!("    {} {}, %ymm1, %ymm0", mnemonic, scale));
                self.state.vec_last_store_reg = false;
                self.avx_store_dest(dest);
            }
            (None, Some(bias)) => {
                self.avx_load_arg_to(&args[1], "ymm1");
                self.state
                    .emit_fmt(format_args!("    {} %ymm1, {}, %ymm0", mnemonic, bias));
                self.state.vec_last_store_reg = false;
                self.avx_store_dest(dest);
            }
            (None, None) => {
                // Neither operand homed: the bias is copied through %ymm1 and
                // the scale is read from memory (the multiplier position
                // accepts a memory source). After `avx_load_arg(input)` every
                // non-homed operand is slot-homed — a deferred register store
                // was flushed to its slot by the input load — so the memory
                // operand always exists. (A value tracked in the reserved
                // %ymm0/%ymm1 pair cannot survive the input load either.)
                // Bias first: the scale's memory operand is unaffected.
                self.avx_load_arg_to(&args[2], "ymm1");
                let Operand::Value(sv) = &args[1] else {
                    unreachable!("vfmadd132 scale operand must be a value");
                };
                // VLFOLD soundness: an elided load leaves its home slot NEVER
                // WRITTEN, so a pending fold on the scale must be consumed as
                // the real source memory operand here — never through the
                // value's slot (the pre-fix vfmadd132pd read of an uninitialised
                // stack slot that miscompiled streamed `a*b+c` maps).
                let scale_mem = if let Some(mem) = self.memfold_operand(&args[1]) {
                    self.state.pending_vec_memfold = None;
                    mem
                } else {
                    self.value_ptr_mem_operand(sv.0).unwrap_or_else(|| {
                        unreachable!(
                            "vfmadd132 scale operand must be homed, tracked, or slot-homed"
                        )
                    })
                };
                self.state
                    .emit_fmt(format_args!("    {} {}, %ymm1, %ymm0", mnemonic, scale_mem));
                self.state.vec_last_store_reg = false;
                self.avx_store_dest(dest);
            }
        }
    }

    fn emit_strict_recip_packed_f64x8(&mut self, dest: Option<&Value>, args: &[Operand]) {
        if !self.avx2_enabled || args.len() < 5 {
            self.flush_pending_vec_store_impl();
            self.state.invalidate_vec_peephole();
            return;
        }
        let Operand::Value(denom_val) = args[1] else {
            self.flush_pending_vec_store_impl();
            self.state.invalidate_vec_peephole();
            return;
        };
        let denom_memfold = self.memfold_operand(&args[1]);
        if denom_memfold.is_some() {
            self.state.pending_vec_memfold = None;
        }
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        let denom_ymm = self
            .vec_home_256(&args[1])
            .filter(|name| name != "%ymm0" && name != "%ymm1");
        let denom_low = denom_ymm
            .as_deref()
            .map(|name| name.replacen("%y", "%x", 1));
        let direct_dest = dest
            .and_then(|d| self.reg_assignments.get(&d.0).copied())
            .filter(|&r| is_xmm_reg(r))
            .map(phys_reg_name)
            .filter(|&name| name != "xmm0" && name != "xmm1");
        let one_reg = args
            .get(5)
            .and_then(|arg| self.vec_home_256(arg))
            .filter(|name| {
                name != "%ymm0"
                    && name != "%ymm1"
                    && !direct_dest
                        .is_some_and(|d| name.strip_prefix("%ymm") == d.strip_prefix("xmm"))
            });
        let dest_aliases_denom = direct_dest.is_some_and(|name| {
            denom_low
                .as_deref()
                .is_some_and(|xmm| xmm.trim_start_matches('%') == name)
        });
        if dest_aliases_denom && let Some(ymm) = &denom_ymm {
            self.operand_to_reg(&args[4], "rax");
            self.state.reg_cache.invalidate_acc();
            self.state
                .emit_fmt(format_args!("    vextracti128 $1, {}, (%rax)", ymm));
        }
        for half in 0..2 {
            if let (Some(ymm), Some(xmm)) = (&denom_ymm, &denom_low) {
                if half == 0 {
                    self.state
                        .emit_fmt(format_args!("    vcvtdq2pd {}, %ymm0", xmm));
                } else if dest_aliases_denom {
                    self.operand_to_reg(&args[4], "rax");
                    self.state.reg_cache.invalidate_acc();
                    self.state.emit("    vcvtdq2pd (%rax), %ymm0");
                } else {
                    self.state
                        .emit_fmt(format_args!("    vextracti128 $1, {}, %xmm0", ymm));
                    self.state.emit("    vcvtdq2pd %xmm0, %ymm0");
                }
            } else if let Some(mem) = &denom_memfold {
                self.state.emit_fmt(format_args!("    leaq {}, %rax", mem));
                self.state.reg_cache.invalidate_acc();
                let off = if half == 0 { "" } else { "16" };
                self.state
                    .emit_fmt(format_args!("    vcvtdq2pd {}(%rax), %ymm0", off));
            } else {
                if let Some(memory) = self.value_ptr_mem_operand(denom_val.0) {
                    self.state
                        .emit_fmt(format_args!("    leaq {}, %rax", memory));
                } else {
                    self.operand_to_reg(&args[1], "rax");
                }
                self.state.reg_cache.invalidate_acc();
                let off = if half == 0 { "" } else { "16" };
                self.state
                    .emit_fmt(format_args!("    vcvtdq2pd {}(%rax), %ymm0", off));
            }
            if let Some(one) = &one_reg {
                self.state
                    .emit_fmt(format_args!("    vdivpd %ymm0, {}, %ymm0", one));
            } else {
                let one = self.vec_const_rip_operand(1.0f64.to_bits(), 8);
                self.state
                    .emit_fmt(format_args!("    vbroadcastsd {}, %ymm1", one));
                self.state.emit("    vdivpd %ymm0, %ymm1, %ymm0");
            }
            let source = self.vec_mem_operand(&args[2], &args[3], (half * 32) as i64);
            self.state
                .emit_fmt(format_args!("    vmulpd {}, %ymm0, %ymm0", source));
            if let Some(name) = direct_dest {
                if half == 0 {
                    self.state.reg_cache.invalidate_acc();
                    self.emit_fp_operand_to_xmm(&args[0], IrType::F64, name);
                }
                self.state.emit("    vextractf128 $1, %ymm0, %xmm1");
                self.state
                    .emit_fmt(format_args!("    vaddsd %xmm0, %{}, %{}", name, name));
                self.state.emit("    vunpckhpd %xmm0, %xmm0, %xmm0");
                self.state
                    .emit_fmt(format_args!("    vaddsd %xmm0, %{}, %{}", name, name));
                self.state
                    .emit_fmt(format_args!("    vaddsd %xmm1, %{}, %{}", name, name));
                self.state.emit("    vunpckhpd %xmm1, %xmm1, %xmm1");
                self.state
                    .emit_fmt(format_args!("    vaddsd %xmm1, %{}, %{}", name, name));
            } else {
                let scratch_slot = match &args[4] {
                    Operand::Value(v) => match self.state.resolve_slot_addr(v.0) {
                        Some(crate::backend::state::SlotAddr::Direct(slot)) => Some(slot.0),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(base) = scratch_slot {
                    let s0 = self.slot_ref(base);
                    self.state
                        .emit_fmt(format_args!("    vmovupd %ymm0, {}", s0));
                } else {
                    self.operand_to_reg(&args[4], "rax");
                    self.state.reg_cache.invalidate_acc();
                    self.state.emit("    vmovupd %ymm0, (%rax)");
                }
                if half == 0 {
                    self.emit_fp_operand_to_xmm(&args[0], IrType::F64, "xmm0");
                } else if let Some(d) = dest {
                    self.emit_fp_operand_to_xmm(&Operand::Value(*d), IrType::F64, "xmm0");
                }
                if let Some(base) = scratch_slot {
                    for lane_off in [0i64, 8, 16, 24] {
                        let sr = self.slot_ref(base + lane_off);
                        self.state
                            .emit_fmt(format_args!("    vaddsd {}, %xmm0, %xmm0", sr));
                    }
                } else {
                    self.operand_to_reg(&args[4], "rax");
                    self.state.reg_cache.invalidate_acc();
                    self.state.emit("    vaddsd (%rax), %xmm0, %xmm0");
                    self.state.emit("    vaddsd 8(%rax), %xmm0, %xmm0");
                    self.state.emit("    vaddsd 16(%rax), %xmm0, %xmm0");
                    self.state.emit("    vaddsd 24(%rax), %xmm0, %xmm0");
                }
                if let Some(d) = dest {
                    self.store_xmm_to(d, "xmm0", IrType::F64);
                }
            }
        }
    }

    /// Register name for an XMM-homed vector operand (YMM view), or `None`
    /// for slot-homed / deferred / memfolded values.
    ///
    /// The memfold clause is LOAD-BEARING and must stay first.  A value whose
    /// load was elided into `pending_vec_memfold` has no materialised
    /// contents: the register the allocator reserved for it was never
    /// written.  Reporting that register as its "home" is how a consumer
    /// silently reads garbage, so an elided value is reported as un-homed and
    /// the caller routes it through `avx_load_arg_to` (which re-issues the
    /// load) or consumes it as the folded memory operand.
    fn vec_home_256(&self, arg: &Operand) -> Option<String> {
        if self.memfold_operand(arg).is_some() {
            return None;
        }
        let Operand::Value(v) = arg else {
            return None;
        };
        self.reg_assignments
            .get(&v.0)
            .copied()
            .filter(|r| is_xmm_reg(*r))
            .map(|r| format!("%{}", phys_reg_name_256(r)))
    }

    /// YMM home names for a whole operand list plus a destination, or `None`
    /// if ANY of them is not register-homed.
    ///
    /// This is the admission test for the "all-homed" three-operand VEX fast
    /// paths: when every source and the destination own an XMM family, the
    /// operation can be computed register-to-register with no `%ymm0/%ymm1`
    /// staging and no home-store copy at all.  Two properties make it sound:
    ///
    /// * `avx_store_dest` NEVER defers a register-homed destination -- it
    ///   emits the `vmovdqa %ymm0, %ymmN` immediately -- so a homed value's
    ///   home always holds its current contents.  There is no staleness
    ///   window to check.
    /// * A value whose load was elided into a pending VLFOLD memory operand
    ///   has no materialised register contents, so it is rejected here and
    ///   the caller's slow path materialises it.
    ///
    /// Returns the destination home last, so callers destructure
    /// `[src.., dest]`.
    fn all_vec_homes_256(&self, srcs: &[&Operand], dest: &Value) -> Option<Vec<String>> {
        let pending_fold = self.state.pending_vec_memfold.as_ref().map(|pf| pf.val);
        let mut out = Vec::with_capacity(srcs.len() + 1);
        for s in srcs {
            let Operand::Value(v) = s else {
                return None;
            };
            if pending_fold == Some(v.0) {
                return None;
            }
            out.push(self.vec_home_256(s)?);
        }
        if pending_fold == Some(dest.0) {
            return None;
        }
        let &reg = self.reg_assignments.get(&dest.0)?;
        if !is_xmm_reg(reg) {
            return None;
        }
        out.push(format!("%{}", phys_reg_name_256(reg)));
        Some(out)
    }

    /// Bookkeeping shared by every all-homed fast path: the destination now
    /// lives in `dest_name` and no scratch staging is outstanding.
    fn note_vec_dest_in_home(&mut self, dest: &Value, dest_name: &str) {
        let name: &'static str = phys_reg_name_256(
            self.reg_assignments
                .get(&dest.0)
                .copied()
                .expect("all-homed fast path requires a destination home"),
        );
        debug_assert_eq!(format!("%{}", name), dest_name);
        self.state.vec_claim_live_reg(dest.0, name);
        self.state.vec_last_store_val = Some(dest.0);
        self.state.vec_last_store_reg = true;
        self.state.vec_last_store_reg_name = Some(name);
        self.state.reg_cache.invalidate_acc();
    }

    /// Same as `vec_home_256` with the XMM view (128-bit paths), including
    /// the memfold clause (see there).
    fn vec_home_128(&self, arg: &Operand) -> Option<String> {
        if self.memfold_operand(arg).is_some() {
            return None;
        }
        let Operand::Value(v) = arg else {
            return None;
        };
        self.reg_assignments
            .get(&v.0)
            .copied()
            .filter(|r| is_xmm_reg(*r))
            .map(|r| format!("%{}", phys_reg_name(r)))
    }

    /// Current machine location of a vector value's content as a register
    /// name (without '%'): the held deferred value's register, a
    /// block-local live register, or its RA home.  `None` when the value
    /// is only slot-homed.  Mirrors the resolution order of
    /// `sse_load_arg`'s peepholes so a fast path that reads the location
    /// directly emits exactly what the staged path would have loaded.
    fn vec_operand_reg(&self, v: &Value) -> Option<&'static str> {
        // VLFOLD defense (mirrors `vec_home_128`/`all_vec_homes_256`): a
        // value whose load was elided into `pending_vec_memfold` has NO
        // materialised contents — the register the allocator reserved was
        // never written. Reporting it here would hand the in-place paths a
        // garbage source; declining routes the caller through the memfold
        // consumers or the materialisation paths.
        if self
            .state
            .pending_vec_memfold
            .as_ref()
            .is_some_and(|pf| pf.val == v.0)
        {
            return None;
        }
        if self.state.sse_last_store_reg && self.state.sse_last_store_val == Some(v.0) {
            return Some(self.state.sse_last_store_reg_name.unwrap_or("xmm0"));
        }
        // Only a 128-bit-named claim may feed a legacy/VEX.128 operand; the
        // 256-bit emitters book `%ymm` entries in the same map, and splicing
        // one into `addps %src, %dst` is an illegal mixed-width encoding.
        // `vec_live_xmm` reports those absent, so the caller's staged path
        // loads the value from its slot instead.
        if let Some(held) = self.state.vec_live_xmm(v.0) {
            return Some(held);
        }
        self.reg_assignments
            .get(&v.0)
            .copied()
            .filter(|r| is_xmm_reg(*r))
            .map(|r| phys_reg_name(r))
    }

    /// Bookkeeping after an in-place op wrote `dest` into its home
    /// register `target`: the value is live in that register (block-local
    /// tracking + last-store peephole), exactly like the accumulator fast
    /// path.
    fn sse_mark_in_place(&mut self, dest: &Value, target: &'static str) {
        self.state.vec_claim_live_reg(dest.0, target);
        self.state.sse_last_store_val = Some(dest.0);
        self.state.sse_last_store_reg = true;
        self.state.sse_last_store_reg_name = Some(target);
    }

    /// Direct-read source for a VEX.128 3-operand form: the operand's RA
    /// home, its within-block live register, or a load into `scratch`.
    /// VEX forms are NON-destructive, so a homed source is read in place
    /// with zero staging copies — the entire point of the VEX.128 path.
    /// Returns the AT&T register operand ("%xmm5").
    pub(super) fn vex128_source(&mut self, arg: &Operand, scratch: &'static str) -> String {
        if let Operand::Value(v) = arg {
            if let Some(&reg) = self.reg_assignments.get(&v.0) {
                if is_xmm_reg(reg) {
                    if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                        self.state.pending_vec_store = None;
                    }
                    return format!("%{}", phys_reg_name(reg));
                }
            }
            // VEX.128 sources need a 128-bit-named claim; `vec_live_xmm`
            // reports a 256-bit one absent so this falls through to the
            // staged load (`movdqa %ymm5, %xmm?` is not encodable).
            if let Some(held) = self.state.vec_live_xmm(v.0) {
                self.state.vec_consume(v.0);
                // The table stores the bare name ("xmm0"); every caller
                // formats the result as a raw AT&T operand and expects the
                // '%' prefix, like the assignment and scratch paths below.
                return format!("%{}", held);
            }
        }
        self.sse_load_arg(arg, scratch);
        format!("%{}", scratch)
    }

    /// Commit a VEX.128 result that is ALREADY in `reg` (the 3-operand
    /// destination wrote it there): bookkeeping only, no copy. `reg` is
    /// the scratch/home register NAME ("xmm0", "xmm5").
    fn sse_commit_dest_direct(&mut self, d: &Value, reg: &'static str) {
        self.state.vec_claim_live_reg(d.0, reg);
        self.state.sse_last_store_val = Some(d.0);
        self.state.sse_last_store_reg = true;
        self.state.sse_last_store_reg_name = Some(reg);
        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(d.0) {
            self.state.pending_vec_store = None;
        }
    }

    /// Claim `reg` as the destination's home and materialise the slot when
    /// the allocator gave the value none.
    ///
    /// This is the single tail of every non-staging lane form (VEX.128
    /// three-operand, legacy direct-to-home, dying-operand).  It exists
    /// because the same bookkeeping had to be fixed once already: the commit
    /// MUST happen before a deferred store is created for this destination,
    /// since the commit clears any pending store naming the destination and a
    /// pending created first would kill the destination's only
    /// materialisation (the hsum stale-slot miscompile).  Three copies of
    /// that rule is three chances to drift; there is now one.
    fn finish_lane_dest(&mut self, dest_ptr: &Value, reg: &'static str) {
        // A value with a register home lives there: its slot (if any) is not
        // kept up to date, and `resolve_slot_addr` reports vec values as
        // Direct regardless of homing, so the homed check must come first.
        let homed = self.dest_xmm_home_name(dest_ptr).is_some();
        self.sse_commit_dest_direct(dest_ptr, reg);
        if homed {
            return;
        }
        let deferred = self.state.vector_defer_values.contains(&dest_ptr.0);
        use crate::backend::state::SlotAddr;
        if let Some(crate::backend::state::SlotAddr::Direct(slot)) =
            self.state.resolve_slot_addr(dest_ptr.0)
        {
            if !deferred {
                self.state.emit_fmt(format_args!(
                    "    movdqu %{}, {}",
                    reg,
                    self.slot_ref(slot.0)
                ));
            } else {
                self.state.pending_vec_store = Some((dest_ptr.0, reg, false));
            }
        }
    }

    /// The static register NAME ("xmm5") for a homed destination, if the
    /// RA assigned it an XMM register.
    fn dest_xmm_home_name(&self, d: &Value) -> Option<&'static str> {
        self.reg_assignments
            .get(&d.0)
            .copied()
            .filter(|r| is_xmm_reg(*r))
            .map(phys_reg_name)
    }

    /// Packed 128-bit FMA/FMS contraction (BB-SLP): `dest = args[2] ±
    /// args[0]·args[1]` under the FP-contract discipline. Two shapes:
    ///
    /// * VLFOLD fast path — the accumulator is an elided single-use
    ///   128-bit load (the SLP MemLoad pack's deferred tuple): the 132
    ///   form folds it as the memory operand, `v{f,n}madd132{ps,pd} %b,
    ///   MEM_acc, %a_dst` (dst preloaded with a) — ONE instruction, the
    ///   GCC nbody shape.
    /// * register path — the accumulator loads into the destination
    ///   register first (a no-op copy when the allocator coalesced dest
    ///   with the dying accumulator), then `v{f,n}madd231{ps,pd} %b, %a,
    ///   %dst`.
    ///
    /// FMA3-only: the caller gates on the ISA (the SLP pass refuses to
    /// build FMA packs without it), and the mnemonic is unconditional
    /// here exactly like the scalar vfmadd231 emitter.
    fn emit_vec_fma_128(&mut self, dest: &Value, args: &[Operand], mn: &str, ps: &str) {
        assert!(
            args.len() == 3,
            "emit_vec_fma_128: {} expects [a, b, acc]",
            mn
        );
        self.state.invalidate_vec_peephole();
        // A pending deferred store may name the accumulator or a
        // multiplicand; the FMA reads all three — flush first (the
        // pending discipline only survives one consumer).
        self.flush_pending_vec_store_impl();

        let pf = self.state.pending_vec_memfold.clone();
        let acc_fold: Option<String> = pf
            .as_ref()
            .filter(|pf| pf.width == 16 && matches!(&args[2], Operand::Value(v) if v.0 == pf.val))
            .map(|pf| pf.mem.clone());

        let dst_home = self.dest_xmm_home_name(dest);
        let (dst, dst_static): (String, &'static str) = match dst_home {
            Some(name) => (format!("%{}", name), name),
            None => ("%xmm0".to_string(), "xmm0"),
        };

        // ── Register-alias discipline ────────────────────────────────
        // Three operands (a, b, acc) are live at the FMA and any of them
        // may be the register the allocator REUSED for the dest (each
        // dies at the instruction). The operands need not be distinct
        // values (`x*x + c`, `a*b + a` from the GNU-vector contraction):
        // a shared multiplicand simply resolves both sources to one
        // register, and an accumulator aliasing a multiplicand takes the
        // move-aside below. The Intel forms — canonical AT&T
        // spelling (src3/r/m, src2/vvvv, dst), semantics CPU-verified:
        //   132: D = D × src3 + src2 — r/m is the SECOND MULTIPLICAND,
        //        VVVV the ADDEND. D must hold one MULTIPLICAND.
        //   213: D = src2 × D + src3 — r/m is the ADDEND, VVVV the first
        //        multiplier. D must hold one MULTIPLICAND.
        //   231: D = src2 × src3 + D — r/m is the second multiplier, D
        //        the ADDEND (the accumulator).
        // The alias of dst with a/b/acc selects the form; the product
        // commutes, so the multiplier register is whichever multiplicand
        // dst does NOT hold (or dst itself when both multiplicands are
        // the same value).
        //
        // Resolve the multiplicands first (homed: their register; unhomed:
        // staged into %xmm1/%xmm2). The resolution NAMES let the alias
        // checks below see live-reg claims too, not just RA homes.
        let b_src = self.vex128_source(&args[1], "xmm1");
        let a_src = self.vex128_source(&args[0], "xmm2");

        if let Some(mem) = acc_fold {
            // 213 with the accumulator folded as the memory operand — the
            // ONE form whose r/m slot is the ADDEND (132/231 put a
            // MULTIPLICAND in r/m). Spelling this as a 132 with the
            // memory in the middle operand slot computed a·acc + b — the
            // multiplier/addend roles inverted — and had never been
            // assembled before: the v6 safety-net tightening dead-pathed
            // this arm for its whole life, so no test ever executed it.
            // Canonical AT&T: `v{f,n}madd213{ps,pd} MEM_acc, %S2, %dst`
            // computes S2 × dst + MEM_acc = a·b + acc, dst holding a
            // multiplicand (loaded into dst when it holds neither).
            // `a_src == b_src == dst` is the squared multiplicand
            // (`x*x + acc` with dest coalesced onto x): the else-arm's
            // `213 MEM, dst, dst` computes dst·dst + MEM exactly.
            if a_src != dst && b_src != dst {
                // dst holds neither: load `a` into it (b is already
                // resolved to its own register/scratch).
                self.sse_load_arg(&args[0], dst_static);
                self.state.emit_fmt(format_args!(
                    "    {}213{} {}, {}, {}",
                    mn, ps, mem, b_src, dst
                ));
            } else {
                let s2 = if a_src == dst {
                    b_src.clone()
                } else {
                    a_src.clone()
                };
                self.state
                    .emit_fmt(format_args!("    {}213{} {}, {}, {}", mn, ps, mem, s2, dst));
            }
            self.state.pending_vec_memfold = None;
        } else {
            if let Some(pf) = pf {
                // A pending fold of a DIFFERENT value cannot survive the
                // register reads below (the staging may clobber the
                // never-materialised register).
                let _ = pf;
                self.materialize_pending_memfold();
            }
            if a_src == dst || b_src == dst {
                // dst holds a multiplicand: the 132 form with the
                // accumulator as the register src1. Resolving the acc
                // after the multiplicands cannot claim dst (it is
                // neither's scratch) — unless the allocator coalesced
                // dest with the ACC, which contradicts this branch
                // holding a multiplicand; the defensive move-aside
                // keeps that impossible case correct anyway.
                let s2 = if a_src == dst {
                    b_src.clone()
                } else {
                    a_src.clone()
                };
                let acc_src = self.vex128_source(&args[2], "xmm3");
                if acc_src == dst {
                    self.state
                        .emit_fmt(format_args!("    movdqa {}, %xmm3", dst));
                    self.state
                        .emit_fmt(format_args!("    {}132{} {}, %xmm3, {}", mn, ps, s2, dst));
                } else {
                    self.state.emit_fmt(format_args!(
                        "    {}132{} {}, {}, {}",
                        mn, ps, s2, acc_src, dst
                    ));
                }
            } else {
                // 231: dst holds the accumulator (copied in when the
                // allocator did not coalesce dest with the dying acc).
                let acc_src = self.vex128_source(&args[2], dst_static);
                if acc_src != dst {
                    self.state
                        .emit_fmt(format_args!("    movdqa {}, {}", acc_src, dst));
                }
                self.state.emit_fmt(format_args!(
                    "    {}231{} {}, {}, {}",
                    mn, ps, b_src, a_src, dst
                ));
            }
        }
        // Commit: homed dests claim their register (the FMA wrote it in
        // place); unhomed dests store %xmm0 to their slot — or defer the
        // store when the value is in the defer set (the VecRotlI32x4
        // commit discipline).
        self.sse_commit_dest_direct(dest, dst_static);
        if dst_home.is_none() {
            let deferred = self.state.vector_defer_values.contains(&dest.0);
            if let Some(crate::backend::state::SlotAddr::Direct(slot)) =
                self.state.resolve_slot_addr(dest.0)
            {
                if !deferred {
                    self.state
                        .emit_fmt(format_args!("    movdqu %xmm0, {}", self.slot_ref(slot.0)));
                } else {
                    self.state.pending_vec_store = Some((dest.0, "xmm0", false));
                }
                self.state.sse_last_store_slot = Some(slot.0);
            }
        }
    }

    /// VEX.128 three-operand binary: `inst src2, src1, dst` with
    /// dst = src1 OP src2 (AT&T operand order). Homed sources read their
    /// registers directly; unhomed stream through %xmm0/%xmm1; the result
    /// lands in the destination's RA home — or %xmm0 with the ordinary
    /// deferred-store chain when it has none. Replaces the legacy
    /// two-operand staging (movdqa+movdqa+op+movdqa) with ONE instruction
    /// for every homed shape.
    pub(super) fn emit_vex_binary_128(&mut self, dest_ptr: &Value, args: &[Operand], inst: &str) {
        assert!(
            args.len() >= 2,
            "emit_vex_binary_128: malformed intrinsic {} ({} args)",
            inst,
            args.len()
        );
        self.state.invalidate_vec_peephole();
        // src2 first: an unhomed src2 streams through %xmm1 so an unhomed
        // src1 can keep %xmm0 (both scratches distinct, VEX reads both
        // without destroying either).
        let src2 = self.vex128_source(&args[1], "xmm1");
        let src1 = self.vex128_source(&args[0], "xmm0");
        let dst_home = self.dest_xmm_home_name(dest_ptr);
        let dst = match dst_home {
            Some(name) => format!("%{}", name),
            None => "%xmm0".to_string(),
        };
        self.state
            .emit_fmt(format_args!("    {} {}, {}, {}", inst, src2, src1, dst));
        // Commit BEFORE creating the dest's own deferred store: the
        // commit clears a pending naming the committed value (a SOURCE
        // pending consumed by this write); the dest's own pending must
        // survive it (the hsum stale-slot miscompile class).
        self.vex128_commit_dest(dest_ptr, dst_home);
    }

    /// Commit a VEX.128 result written straight into `dst_home` (or into
    /// `%xmm0` when the destination has no register home): bookkeeping,
    /// then the slot store / deferral an unhomed destination needs.
    pub(super) fn vex128_commit_dest(&mut self, dest_ptr: &Value, dst_home: Option<&'static str>) {
        let dst_static: &'static str = dst_home.unwrap_or("xmm0");
        self.sse_commit_dest_direct(dest_ptr, dst_static);
        if dst_home.is_none() {
            // Unhomed destination: mirror sse_store_dest's slot discipline,
            // minus the register copy the VEX form made unnecessary.
            let deferred = self.state.vector_defer_values.contains(&dest_ptr.0);
            use crate::backend::state::SlotAddr;
            if let Some(addr) = self.state.resolve_slot_addr(dest_ptr.0) {
                if let SlotAddr::Direct(slot) = addr {
                    if !deferred {
                        let mov = if self.ptr_is_aligned16(&Operand::Value(*dest_ptr), 0) {
                            "vmovdqa"
                        } else {
                            "vmovdqu"
                        };
                        self.state.emit_fmt(format_args!(
                            "    {} %xmm0, {}",
                            mov,
                            self.slot_ref(slot.0)
                        ));
                    } else {
                        self.state.pending_vec_store = Some((dest_ptr.0, "xmm0", false));
                    }
                    self.state.sse_last_store_slot = Some(slot.0);
                } else if !deferred {
                    let mov = if self.ptr_is_aligned16(&Operand::Value(*dest_ptr), 0) {
                        "vmovdqa"
                    } else {
                        "vmovdqu"
                    };
                    self.value_to_reg(dest_ptr, "rax");
                    self.state
                        .emit_fmt(format_args!("    {} %xmm0, (%rax)", mov));
                } else {
                    self.state.pending_vec_store = Some((dest_ptr.0, "xmm0", false));
                }
            } else if !deferred {
                let mov = if self.ptr_is_aligned16(&Operand::Value(*dest_ptr), 0) {
                    "vmovdqa"
                } else {
                    "vmovdqu"
                };
                self.value_to_reg(dest_ptr, "rax");
                self.state
                    .emit_fmt(format_args!("    {} %xmm0, (%rax)", mov));
            } else {
                self.state.pending_vec_store = Some((dest_ptr.0, "xmm0", false));
            }
        }
    }

    /// Memory source for a non-homed vector operand AFTER every pending
    /// deferred store has been flushed: a pending VLFOLD (elided load) is
    /// consumed as the real source operand (its home slot was never
    /// written), otherwise the value's slot.  Callers must have flushed;
    /// a value that is neither homed, memfolded nor slot-homed is an
    /// invariant violation, never a silent fall-through.
    pub(super) fn vec_mem_source_after_flush(&mut self, arg: &Operand, what: &str) -> String {
        if let Some(mem) = self.memfold_operand(arg) {
            self.state.pending_vec_memfold = None;
            return mem;
        }
        let Operand::Value(v) = arg else {
            unreachable!("{}: vector operand must be a value", what);
        };
        self.value_ptr_mem_operand(v.0).unwrap_or_else(|| {
            unreachable!("{}: operand must be homed, folded, or slot-homed", what)
        })
    }

    /// Packed FP compare (AVX): `dest = args[0] PRED args[1]` as an all-ones /
    /// all-zeros lane mask, `args[2]` = CMPPS predicate immediate.
    /// AT&T `vcmpps $imm, src2, src1, dst` computes `src1 PRED src2`, so
    /// args[0] streams through %ymm0 (src1) and args[1] is the VEX source.
    /// Load order mirrors the binary emitters: args[1] is resolved FIRST so a
    /// deferred args[1] still sitting in %ymm0 is moved to %ymm1 before the
    /// args[0] load can overwrite it.
    ///
    /// FP-Neg fast path: `VecXorF*(vec, Const(-0.0))` with the sign mask
    /// folded as a .rodata MEMORY operand — ONE instruction for the whole
    /// pack, exactly the form GCC emits for packed `-x` lanes
    /// (`vxorps .LCVEC_0(%rip), %xmm0, %xmm0`). Returns false when the
    /// second operand is not the family's `-0.0` constant (the caller
    /// falls through to the generic two-value emitters).
    ///
    /// `lane_bytes` is 4 (F32) or 8 (F64); `wide` selects the 256-bit
    /// family; `vex_mnemonic` is the VEX form (`vxorps`/`vxorpd`). Under
    /// AVX the 3-operand VEX form takes the mask in the r/m slot; the
    /// legacy-SSE2 fallback (128-bit only) stages the source into the
    /// destination and uses the destructive 2-operand form
    /// `xorps mask(%rip), %dst` — the pool's `.p2align 4` satisfies the
    /// legacy 16-byte alignment requirement.
    ///
    /// Operand order: AT&T `vxorps MEM, src1, dst` — the mask takes the
    /// r/m (first textual) slot, the vector source keeps its home or
    /// streams through the scratch pair exactly like the memfold consumers
    /// (a pending VLFOLD on args[0] is materialised first: this emitter
    /// cannot fold a second memory operand into the same instruction).
    /// Byte width of an integer lane constant operand (`None` for values
    /// and non-integer constants). `IrConst::Zero` tiles to all zero bytes.
    fn int_lane_const_bytes(arg: Option<&Operand>) -> Option<usize> {
        match arg {
            Some(Operand::Const(IrConst::I8(_))) => Some(1),
            Some(Operand::Const(IrConst::I16(_))) => Some(2),
            Some(Operand::Const(IrConst::I32(_))) => Some(4),
            Some(Operand::Const(IrConst::I64(_))) => Some(8),
            Some(Operand::Const(IrConst::Zero)) => Some(8),
            _ => None,
        }
    }

    /// Load a 128-bit vector operand or a tiled scalar integer lane constant
    /// into `xmm` (bare name like `"xmm1"`). Used by 128-bit vector ops that
    /// bypass `emit_sse_binary_128` (e.g. SSE2 `VecMulI32x4` and `VecMulI64x2`).
    fn sse_load_vec_or_lane_const(
        &mut self,
        arg: &Operand,
        default_lane_bytes: usize,
        xmm: &'static str,
    ) {
        match arg {
            Operand::Const(IrConst::Zero) => {
                let clear = if self.isa.avx {
                    format!("    vpxor %{}, %{}, %{}", xmm, xmm, xmm)
                } else if self.isa.simd {
                    format!("    pxor %{}, %{}", xmm, xmm)
                } else {
                    format!("    xorps %{}, %{}", xmm, xmm)
                };
                self.state.emit(&clear);
            }
            Operand::Const(c) => {
                let (lane_bytes, lane_value) = match c {
                    IrConst::I8(v) => (1, *v as u8 as u64),
                    IrConst::I16(v) => (2, *v as u16 as u64),
                    IrConst::I32(v) => (4, *v as u32 as u64),
                    IrConst::I64(v) => (8, *v as u64),
                    _ => {
                        let _ = default_lane_bytes;
                        self.sse_load_arg(arg, xmm);
                        return;
                    }
                };
                let mut mask = [0u8; 16];
                for l in 0..16 / lane_bytes {
                    mask[l * lane_bytes..(l + 1) * lane_bytes]
                        .copy_from_slice(&lane_value.to_le_bytes()[..lane_bytes]);
                }
                let label = self.state.get_vec_const_label(&mask);
                let mov = if self.isa.avx { "vmovdqa" } else { "movdqa" };
                self.state
                    .emit_fmt(format_args!("    {} {}(%rip), %{}", mov, label, xmm));
            }
            Operand::Value(_) => self.sse_load_arg(arg, xmm),
        }
    }

    /// Broadcast the low F32 (`f64_lane == false`) or F64 lane of xmm register
    /// `src` (a bare name such as `xmm1`) to every lane of ymm `dst`.
    ///
    /// AVX2 has the register-source `vbroadcastss/sd %xmm, %ymm`. Plain AVX
    /// has only the memory-source forms, so under AVX1 the splat is built in
    /// the 128-bit half (`vshufps`, or `vmovddup` for F64; the VEX.128 write
    /// also zeroes the ymm upper half) and copied up with `vinsertf128`.
    /// Both spellings produce the same 256-bit value.
    pub(super) fn emit_vbroadcast_xmm_to_ymm(&mut self, f64_lane: bool, src: &str, dst: &str) {
        if self.avx2_enabled {
            let mnemonic = if f64_lane {
                "vbroadcastsd"
            } else {
                "vbroadcastss"
            };
            self.state
                .emit_fmt(format_args!("    {} %{}, %{}", mnemonic, src, dst));
            return;
        }
        let dst_x = dst.replacen("ymm", "xmm", 1);
        if f64_lane {
            self.state
                .emit_fmt(format_args!("    vmovddup %{}, %{}", src, dst_x));
        } else {
            self.state.emit_fmt(format_args!(
                "    vshufps $0, %{}, %{}, %{}",
                src, src, dst_x
            ));
        }
        self.state.emit_fmt(format_args!(
            "    vinsertf128 $1, %{}, %{}, %{}",
            dst_x, dst, dst
        ));
    }

    fn try_emit_bitwise_lane_const(
        &mut self,
        dest: &Value,
        args: &[Operand],
        lane_bytes: usize,
        wide: bool,
        vex_mnemonic: &str,
    ) -> bool {
        // The lane constant: the exact `-0.0` of an FP family, or any
        // integer constant of the integer family's lane width (the byte
        // multiply's `0x00ff` word mask, select masks, ...).
        let lane_value: u64 = match args.get(1) {
            Some(Operand::Const(IrConst::F32(v)))
                if lane_bytes == 4 && v.to_bits() == 0x8000_0000 =>
            {
                0x8000_0000
            }
            Some(Operand::Const(IrConst::F64(v)))
                if lane_bytes == 8 && v.to_bits() == 0x8000_0000_0000_0000 =>
            {
                0x8000_0000_0000_0000
            }
            Some(Operand::Const(IrConst::I8(v))) if lane_bytes == 1 => *v as u8 as u64,
            Some(Operand::Const(IrConst::I16(v))) if lane_bytes == 2 => *v as u16 as u64,
            Some(Operand::Const(IrConst::I32(v))) if lane_bytes == 4 => *v as u32 as u64,
            Some(Operand::Const(IrConst::I64(v))) if lane_bytes == 8 => *v as u64,
            Some(Operand::Const(IrConst::Zero)) => 0,
            _ => return false,
        };
        // A pending VLFOLD names args[0] (the analysis admits Xor consumers
        // in either position of the COMMUTATIVE op): this emitter's single
        // memory slot is the sign mask, so the fold must be materialised —
        // never read the elided value's never-written reserved register.
        if let Some(pf) = self.state.pending_vec_memfold.clone() {
            if matches!(&args[0], Operand::Value(v) if v.0 == pf.val) {
                self.materialize_pending_memfold();
            }
        }
        let total = if wide { 32 } else { 16 };
        let mut mask = vec![0u8; total];
        for l in 0..total / lane_bytes {
            mask[l * lane_bytes..(l + 1) * lane_bytes]
                .copy_from_slice(&lane_value.to_le_bytes()[..lane_bytes]);
        }
        let label = self.state.get_vec_const_label(&mask);
        let mem = format!("{}(%rip)", label);
        // Legacy SSE2 (128-bit only — the 256-bit families require AVX):
        // the destructive two-operand form stages the source into the
        // destination, then XORs the aligned mask memory in place.
        if !(self.avx_enabled || self.avx2_enabled) {
            assert!(!wide, "256-bit families require AVX");
            let legacy = &vex_mnemonic[1..]; // "xorps" / "xorpd"
            match self.dest_xmm_home_name(dest) {
                Some(name) => {
                    if let Some(h) = self.vec_home_128(&args[0]) {
                        if h != format!("%{}", name) {
                            self.state
                                .emit_fmt(format_args!("    movdqa {}, %{}", h, name));
                        }
                    } else {
                        self.sse_load_arg(&args[0], name);
                    }
                    self.state
                        .emit_fmt(format_args!("    {} {}, %{}", legacy, mem, name));
                    self.sse_mark_in_place(dest, name);
                }
                None => {
                    self.sse_load_arg(&args[0], "xmm0");
                    self.state
                        .emit_fmt(format_args!("    {} {}, %xmm0", legacy, mem));
                    self.sse_store_dest(dest, "xmm0");
                }
            }
            return true;
        }
        if wide {
            let dest_home = self
                .reg_assignments
                .get(&dest.0)
                .copied()
                .filter(|r| is_xmm_reg(*r));
            let src1 = match self.vec_home_256(&args[0]) {
                Some(h) => h,
                None => {
                    self.avx_load_arg(&args[0]);
                    "%ymm0".to_string()
                }
            };
            match dest_home {
                Some(dr) => {
                    let dst = phys_reg_name_256(dr);
                    self.state.emit_fmt(format_args!(
                        "    {} {}, {}, %{}",
                        vex_mnemonic, mem, src1, dst
                    ));
                    self.state.vec_claim_live_reg(dest.0, dst);
                    self.state.vec_last_store_val = Some(dest.0);
                    self.state.vec_last_store_reg = true;
                    self.state.vec_last_store_reg_name = Some(dst);
                }
                None => {
                    self.flush_pending_vec_store_impl();
                    self.state.emit_fmt(format_args!(
                        "    {} {}, {}, %ymm0",
                        vex_mnemonic, mem, src1
                    ));
                    self.state.vec_last_store_reg = false;
                    self.avx_store_dest(dest);
                }
            }
        } else {
            let dst_home = self.dest_xmm_home_name(dest);
            let src1 = match self.vec_home_128(&args[0]) {
                Some(h) => h,
                None => {
                    self.sse_load_arg(&args[0], "xmm0");
                    "%xmm0".to_string()
                }
            };
            let dst = match dst_home {
                Some(name) => format!("%{}", name),
                None => "%xmm0".to_string(),
            };
            self.state.emit_fmt(format_args!(
                "    {} {}, {}, {}",
                vex_mnemonic, mem, src1, dst
            ));
            // Commit BEFORE creating the dest's own deferred store: the
            // commit clears a pending naming the committed value (a SOURCE
            // pending consumed by this write); the dest's own pending must
            // survive it (the hsum stale-slot miscompile class).
            let dst_static: &'static str = dst_home.unwrap_or("xmm0");
            self.sse_commit_dest_direct(dest, dst_static);
            if dst_home.is_none() {
                let deferred = self.state.vector_defer_values.contains(&dest.0);
                use crate::backend::state::SlotAddr;
                if let Some(crate::backend::state::SlotAddr::Direct(slot)) =
                    self.state.resolve_slot_addr(dest.0)
                {
                    if !deferred {
                        self.state
                            .emit_fmt(format_args!("    movdqu %xmm0, {}", self.slot_ref(slot.0)));
                    } else {
                        self.state.pending_vec_store = Some((dest.0, "xmm0", false));
                    }
                }
            }
        }
        true
    }

    /// Lane-wise signed dword min/max, 128-bit (`VecSminI32x4`/`VecSmaxI32x4`).
    /// SSE4.1 `pminsd`/`pmaxsd` (the VEX form under AVX — memory-foldable
    /// through `emit_sse_binary_128`'s audited branch). x86 producers
    /// (the BB-SLP min/max fold) gate on SSE4.1 exactly like the loop
    /// vectorizer's dword min/max ("the SSE2 baseline lacks dword min/max
    /// entirely — fails closed"); the NEON producer never runs on x86.
    /// Reaching this emitter without SSE4.1 is a producer bug — panic
    /// loudly rather than emit an instruction the CPU cannot decode (the
    /// VecRotlI32x4 immediate-panic discipline).
    /// Lane-wise signed BYTE min/max, 128-bit (`VecSminI8x16`/
    /// `VecMaxI8x16`).
    ///
    /// `pminsb`/`pmaxsb` are SSE4.1; there is no SSE2 encoding, so a producer
    /// that admits this op without the feature is a bug and asserts here
    /// rather than silently emitting an instruction the target lacks.
    fn emit_sminmax_i8x16(&mut self, dest: &Value, args: &[Operand], is_max: bool) {
        assert!(
            self.isa.sse41,
            "VecM{}I8x16 requires SSE4.1 (pminsb/pmaxsb): an x86 producer \
             admitted it without the feature gate",
            if is_max { "ax" } else { "in" }
        );
        let inst = if is_max { "pmaxsb" } else { "pminsb" };
        self.emit_sse_binary_128(dest, args, inst);
    }

    fn emit_sminmax_i32x4(&mut self, dest: &Value, args: &[Operand], is_max: bool) {
        assert!(
            self.isa.sse41,
            "VecS{}I32x4 requires SSE4.1 (pminsd/pmaxsd): an x86 producer \
             admitted it without the feature gate",
            if is_max { "max" } else { "min" }
        );
        let inst = if is_max { "pmaxsd" } else { "pminsd" };
        self.emit_sse_binary_128(dest, args, inst);
    }

    pub(super) fn emit_avx_cmp_256(&mut self, dest: &Value, args: &[Operand], inst: &str) {
        assert!(args.len() == 3, "{}: expects lhs, rhs, predicate", inst);
        let imm = match &args[2] {
            Operand::Const(c) => c.to_i64().unwrap_or(0),
            _ => unreachable!("{}: predicate must be a constant immediate", inst),
        };
        // VLFOLD (memfold-FIRST, the emit_sse_binary_128 discipline): an
        // elided single-use stream load becomes the compare's r/m operand —
        // `vcmpps $imm, MEM, %src1, %dst` computes `src1 PRED MEM` and
        // saves one instruction + one uop per packed compare (gcc's
        // `vcmpltps cc(%rax)` shape).  The r/m slot is exactly the AT&T
        // src2 position (the emitter's rhs = args[1]); args[0] (the reg
        // field) may swap into the slot only for the symmetric EQ/NEQ
        // immediates (vcmpps has no GT/GE immediates and the complement
        // forms NLT/NLE are NaN-incorrect).
        if let Some(pf) = self.state.pending_vec_memfold.clone() {
            if pf.width == 32 {
                let at1 = matches!(&args[1], Operand::Value(v) if v.0 == pf.val);
                let at0 = matches!(&args[0], Operand::Value(v) if v.0 == pf.val);
                if at0 && at1 {
                    self.materialize_pending_memfold();
                } else if at1 || (at0 && (imm == 0 || imm == 4)) {
                    // The NON-folded operand streams through %ymm0 (the
                    // destructive src1/dst scratch of the register form):
                    // for `at1` that is the lhs, for the symmetric `at0`
                    // swap it is the rhs — `src1 PRED MEM` then computes
                    // `args[0] PRED args[1]` either way (EQ/NEQ are
                    // symmetric, NaNs included).
                    let other = if at1 { &args[0] } else { &args[1] };
                    self.avx_load_arg(other);
                    self.state.emit_fmt(format_args!(
                        "    {} ${}, {}, %ymm0, %ymm0",
                        inst, imm, pf.mem
                    ));
                    self.state.pending_vec_memfold = None;
                    self.state.vec_last_store_reg = false;
                    self.avx_store_dest(dest);
                    return;
                } else if at0 || at1 {
                    self.materialize_pending_memfold();
                }
            } else if matches!(&args[0..2], [Operand::Value(a), Operand::Value(b)] if a.0 == pf.val || b.0 == pf.val)
            {
                // Foreign-width fold naming one of our operands: an
                // unanalysed producer — materialise rather than read the
                // never-written register.
                self.materialize_pending_memfold();
            }
        }
        // Resolve the RHS before invalidating scratch-register forwarding.
        // A one-use MaskLoad result may still be pending in %ymm0/%ymm1; its
        // compare is the cache-aware consumer, and `avx_load_arg_to` moves it
        // into the RHS scratch register without committing its otherwise
        // unobserved slot. Invalidating first erased that last-store record,
        // forcing a store/reload chain (and a memory-source compare) in mixed
        // short-circuit guards. The later scratch retirement still happens
        // before loading the LHS and emitting this compare.
        let rhs = match self.vec_home_256(&args[1]) {
            Some(reg) => reg,
            None => {
                self.avx_load_arg_to(&args[1], "ymm1");
                "%ymm1".to_string()
            }
        };
        // This emitter writes only the reserved scratch pair and its own
        // destination home. Retire those banks precisely so a live nested
        // select mask parked in another YMM bank survives the intervening
        // compare; a blanket invalidation would force it back to its stack
        // slot (or make an unwritten deferred slot look usable).
        self.state.invalidate_vec_scratch_peephole();
        self.state.vec_evict_bank("ymm0");
        self.state.vec_evict_bank("ymm1");
        self.avx_load_arg(&args[0]);
        self.state
            .emit_fmt(format_args!("    {} ${}, {}, %ymm0, %ymm0", inst, imm, rhs));
        self.state.vec_last_store_reg = false;
        self.avx_store_dest(dest);
    }

    /// Packed FP compare (SSE2 baseline): `cmpps $imm, src, dst` computes
    /// `dst PRED src` in place; args[0] streams through %xmm0.
    ///
    /// Under AVX2 the THREE-OPERAND VEX form fires first — the same
    /// discipline `emit_int_cmp` got in v6: `vcmpps $imm, %src2, %src1,
    /// %dst` with every operand register-homed and ZERO staging (the
    /// legacy 2-operand form had to copy src1 into the destination
    /// first). The predicate immediates 0/1/2/4 coincide between the
    /// legacy and VEX vocabularies (EQ/LT/LE/NEQ), which are exactly the
    /// C spellings the producers admit.
    pub(super) fn emit_sse_cmp_128(&mut self, dest: &Value, args: &[Operand], inst: &str) {
        assert!(args.len() == 3, "{}: expects lhs, rhs, predicate", inst);
        let imm = match &args[2] {
            Operand::Const(c) => c.to_i64().unwrap_or(0),
            _ => unreachable!("{}: predicate must be a constant immediate", inst),
        };
        // No leading flush: a deferred rhs still held in %xmm0 must keep its
        // cache hit (the load below moves it aside).  Both operands are read
        // through registers only, so no slot can be observed stale.
        self.state.invalidate_vec_peephole();
        if self.vex128() {
            // VLFOLD (memfold-FIRST, the emit_sse_binary_128 discipline):
            // an elided single-use 128-bit load becomes the compare's r/m
            // operand (`vcmpps $imm, MEM, %src1, %src1`).  The r/m slot is
            // exactly the AT&T src2 position (the emitter's rhs = args[1]);
            // args[0] (the reg field) may swap into the slot only for the
            // symmetric EQ/NEQ immediates (vcmpps has no GT/GE immediates
            // and the complement forms NLT/NLE are NaN-incorrect).
            if let Some(pf) = self.state.pending_vec_memfold.clone() {
                if pf.width == 16 {
                    let at1 = matches!(&args[1], Operand::Value(v) if v.0 == pf.val);
                    let at0 = matches!(&args[0], Operand::Value(v) if v.0 == pf.val);
                    if at0 && at1 {
                        self.materialize_pending_memfold();
                    } else if at1 || (at0 && (imm == 0 || imm == 4)) {
                        // The NON-folded operand stages through %xmm2 (the
                        // destructive src1/dst scratch): `src1 PRED MEM`
                        // computes `args[0] PRED args[1]` either way (the
                        // symmetric swap keeps EQ/NEQ exact, NaNs
                        // included).
                        let other = if at1 { &args[0] } else { &args[1] };
                        self.sse_load_arg(other, "xmm2");
                        self.state.emit_fmt(format_args!(
                            "    v{} ${}, {}, %xmm2, %xmm2",
                            inst, imm, pf.mem
                        ));
                        self.state.pending_vec_memfold = None;
                        self.sse_store_dest(dest, "xmm2");
                        return;
                    } else if at0 || at1 {
                        self.materialize_pending_memfold();
                    }
                } else if matches!(
                    &args[0..2],
                    [Operand::Value(a), Operand::Value(b)] if a.0 == pf.val || b.0 == pf.val
                ) {
                    self.materialize_pending_memfold();
                }
            }
            // All-homed fast path: one instruction, no staging. A homed
            // destination may ALIAS a source home — the VEX form reads
            // every source before writing the destination. The homes are
            // the 128-BIT xmm views (this is the SSE-family compare).
            let a = self.vec_home_128(&args[0]);
            let b = self.vec_home_128(&args[1]);
            if let (Some(a), Some(b)) = (&a, &b) {
                if let Some(d) = self.dest_xmm_home_name(dest) {
                    self.state
                        .emit_fmt(format_args!("    v{} ${}, {}, {}, %{}", inst, imm, b, a, d));
                    self.sse_commit_dest_direct(dest, d);
                    return;
                }
            }
            // Staged VEX: rhs (src2) in the reserved second scratch,
            // lhs (src1) through %xmm2 — `vcmpps $imm, rhs, %xmm2, %xmm2`
            // computes lhs PRED rhs, overwriting the staged lhs. %xmm2 is
            // the destructive scratch; it is withheld from the allocator
            // pool (clobbers_xmm2), so no live value can be homed in it.
            let rhs = self.staged_xmm2_rhs(&args[1]);
            self.sse_load_arg(&args[0], "xmm2");
            self.state.emit_fmt(format_args!(
                "    v{} ${}, {}, %xmm2, %xmm2",
                inst, imm, rhs
            ));
            self.sse_store_dest(dest, "xmm2");
            return;
        }
        let rhs = self.staged_xmm2_rhs(&args[1]);
        self.sse_load_arg(&args[0], "xmm2");
        self.state
            .emit_fmt(format_args!("    {} ${}, {}, %xmm2", inst, imm, rhs));
        self.sse_store_dest(dest, "xmm2");
    }

    /// Resolve the right-hand operand of a destructive op staged in %xmm2
    /// (compare, shuffle, round, variable shift): a register home is used in
    /// place, a value with no register is loaded into the reserved %xmm1.
    /// Returns the AT&T operand text.
    pub(super) fn staged_xmm2_rhs(&mut self, rhs: &Operand) -> String {
        match self.vec_home_128(rhs) {
            Some(reg) => reg,
            None => {
                self.sse_load_arg(rhs, "xmm1");
                "%xmm1".to_string()
            }
        }
    }

    /// Packed INTEGER compare on dword lanes (the map vectorizer's
    /// conditional-map path): `dest[i] = (a[i] PRED b[i]) ? -1 : 0` with
    /// `args = [a, b, imm]` and the immediate vocabulary of `VecCmpI32x8`:
    /// 0=eq, 1=lt.s, 2=le.s, 4=ne, 5=lt.u, 6=le.u. `avx2` selects the
    /// 8-lane VEX encoding, else the SSE2 4-lane legacy encoding.
    ///
    /// Both RAW operands are resolved into registers first (the discipline
    /// of the FP compare emitters), so aliasing a==b and deferred-cache
    /// hits stay correct; only then is any biasing applied. The unsigned
    /// predicates XOR 0x80000000 into both operands — a monotone remap of
    /// the unsigned order onto the signed one — with the bias read from a
    /// full-width .rodata constant through vpxor/pxor (both tolerate
    /// unaligned memory). le/ne invert the primary mask by xoring with an
    /// all-ones built in the (then dead) second scratch register.
    pub(super) fn emit_int_cmp(
        &mut self,
        dest: &Value,
        args: &[Operand],
        avx2: bool,
        lane: IntCmpLane,
    ) {
        assert!(args.len() == 3, "int cmp: expects lhs, rhs, predicate");
        let imm = match &args[2] {
            Operand::Const(c) => c.to_i64().unwrap_or(-1),
            _ => unreachable!("int cmp: predicate must be a constant immediate"),
        };
        let unsigned = matches!(imm, 5 | 6);
        let invert = matches!(imm, 2 | 4 | 6);
        let eq = matches!(imm, 0 | 4);
        // Lane-derived spelling.  The dword and byte compares are the SAME
        // algorithm -- only the mnemonic suffix and the sign-bias constant
        // differ -- so they share one implementation instead of two copies
        // that can drift (the unsigned bias is the subtle part: it must be
        // the sign bit OF EACH LANE, i.e. 0x80 replicated per byte, not one
        // 0x8000_0000 word).
        let (sfx, bias_lane, bias_lane_bytes, minmax) = match lane {
            IntCmpLane::Dword => ("d", 0x8000_0000u64, 4u8, Some(("vpminsd", "vpminud"))),
            IntCmpLane::Byte => ("b", 0x8080_8080u64, 4u8, Some(("vpminsb", "vpminub"))),
            IntCmpLane::Word => ("w", 0x8000_8000u64, 4u8, Some(("vpminsw", "vpminuw"))),
            IntCmpLane::Qword => ("q", 0x8000_0000_0000_0000u64, 8u8, None),
        };
        // AVX2 writes only scratch/destination; keep parked YMM predicates live.
        if avx2 {
            self.state.invalidate_vec_scratch_peephole();
        } else {
            self.state.invalidate_vec_peephole();
        }
        // VEX three-operand spellings shared by the 256-bit all-homed path
        // and the VEX.128 path.  x86 provides only `pcmpeq` and `pcmpgt`
        // (plus packed min below the qword width), so the predicate
        // vocabulary maps as
        //
        //   imm 0  eq     -> vpcmpeq b, a, d
        //   imm 1  lt.s   -> vpcmpgt a, b, d              (d = b > a)
        //   imm 2  le.s   -> vpmins b, a, t ; vpcmpeq t, a, d   (min(a,b) == a)
        //                    qword: vpcmpgt b, a, d ; invert
        //   imm 4  ne     -> vpcmpeq b, a, d ; invert
        //   imm 5  lt.u   -> vpxor bias, a, s0 ; vpxor bias, b, s1 ; vpcmpgt s0, s1, d
        //   imm 6  le.u   -> vpminu b, a, t ; vpcmpeq t, a, d
        //                    qword: bias both ; vpcmpgt s1, s0, d ; invert
        //
        // AT&T `vpcmpgt src2, src1, dst` computes `src1 > src2`.  The
        // inversion xors with an all-ones built by `vpcmpeqd t, t, t`
        // (lane-agnostic: every lane equals itself at any width) in the
        // dead second scratch.  `d` may alias `a` or `b` (destructive chain
        // handoff): every form reads all sources before the single write.
        //
        // HISTORY -- do not "simplify" the predicate decode.  A guard once
        // written `if !unsigned && (eq || !invert)` admitted `ne` (eq =
        // true, invert = true) into the `eq` arm and emitted a bare
        // `vpcmpeqd`: `v != 0 ? -v : v` silently computed `v == 0 ? -v :
        // v`.  `emit_int_cmp` is covered predicate-by-predicate by
        // `tests/correctness` case `vectorize_cmp_predicate_matrix` and the
        // vector-extension compare matrix.
        struct VexCmp<'a> {
            a: &'a str,
            b: &'a str,
            d: &'a str,
            s0: &'a str,
            s1: &'a str,
            bias: String,
        }
        fn vex_cmp_lines(
            imm: i64,
            sfx: &str,
            minmax: Option<(&str, &str)>,
            r: &VexCmp<'_>,
        ) -> Vec<String> {
            let (a, b, d, s0, s1) = (r.a, r.b, r.d, r.s0, r.s1);
            let invert = |v: &mut Vec<String>| {
                v.push(format!("    vpcmpeqd {s1}, {s1}, {s1}"));
                v.push(format!("    vpxor {s1}, {d}, {d}"));
            };
            let mut v = Vec::new();
            match imm {
                0 => v.push(format!("    vpcmpeq{sfx} {b}, {a}, {d}")),
                4 => {
                    v.push(format!("    vpcmpeq{sfx} {b}, {a}, {d}"));
                    invert(&mut v);
                }
                1 => v.push(format!("    vpcmpgt{sfx} {a}, {b}, {d}")),
                2 => match minmax {
                    Some((mins, _)) => {
                        v.push(format!("    {mins} {b}, {a}, {s1}"));
                        v.push(format!("    vpcmpeq{sfx} {s1}, {a}, {d}"));
                    }
                    None => {
                        v.push(format!("    vpcmpgt{sfx} {b}, {a}, {d}"));
                        invert(&mut v);
                    }
                },
                5 => {
                    v.push(format!("    vpxor {}, {a}, {s0}", r.bias));
                    v.push(format!("    vpxor {}, {b}, {s1}", r.bias));
                    v.push(format!("    vpcmpgt{sfx} {s0}, {s1}, {d}"));
                }
                _ => match minmax {
                    Some((_, minu)) => {
                        v.push(format!("    {minu} {b}, {a}, {s1}"));
                        v.push(format!("    vpcmpeq{sfx} {s1}, {a}, {d}"));
                    }
                    None => {
                        v.push(format!("    vpxor {}, {a}, {s0}", r.bias));
                        v.push(format!("    vpxor {}, {b}, {s1}", r.bias));
                        v.push(format!("    vpcmpgt{sfx} {s1}, {s0}, {d}"));
                        invert(&mut v);
                    }
                },
            }
            v
        }
        if avx2 {
            // All-homed three-operand VEX form: no staging copies, no
            // `%ymm0` write except as the unsigned bias scratch (flushed
            // first: a deferred value may be parked there).
            if let Some(homes) = self.all_vec_homes_256(&[&args[0], &args[1]], dest) {
                let uses_s0 = unsigned && (!invert || minmax.is_none());
                if uses_s0 {
                    self.flush_pending_vec_store_impl();
                }
                let bias = if unsigned {
                    self.lane_const_rip_operand(bias_lane, bias_lane_bytes, 32)
                } else {
                    String::new()
                };
                let r = VexCmp {
                    a: &homes[0],
                    b: &homes[1],
                    d: &homes[2],
                    s0: "%ymm0",
                    s1: "%ymm1",
                    bias,
                };
                for line in vex_cmp_lines(imm, sfx, minmax, &r) {
                    self.state.emit(&line);
                }
                self.note_vec_dest_in_home(dest, &homes[2]);
                return;
            }

            // b: RA home, or staged in the reserved second scratch.
            let b = match self.vec_home_256(&args[1]) {
                Some(reg) => reg,
                None => {
                    self.avx_load_arg_to(&args[1], "ymm1");
                    "%ymm1".to_string()
                }
            };
            self.avx_load_arg(&args[0]); // a -> %ymm0
            // AT&T 3-operand order is `op src2, src1, dst` with
            // dst = src1 OP src2, so the SECOND operand is the GREATER-side
            // source of vpcmpgtd:
            //   lt  wants b > a  ->  `vpcmpgtd a, b, dst` (a in %ymm0 first)
            //   le  wants !(a>b) ->  `vpcmpgtd b, a, dst` (then inverted)
            // eq is commutative and shares either orientation.
            if unsigned {
                let bias = self.lane_const_rip_operand(bias_lane, bias_lane_bytes, 32);
                // a' = a ^ bias in place; b' = b ^ bias into %ymm1 (a home
                // is never written; a staged copy is this emitter's own
                // private temporary, dead after the compare).
                self.state
                    .emit_fmt(format_args!("    vpxor {}, %ymm0, %ymm0", bias));
                self.state
                    .emit_fmt(format_args!("    vpxor {}, {}, %ymm1", bias, b));
                if eq {
                    self.state
                        .emit_fmt(format_args!("    vpcmpeq{} %ymm1, %ymm0, %ymm0", sfx));
                } else if invert {
                    // le.u: !(a' > b')  [src1 = a' = %ymm0]
                    self.state
                        .emit_fmt(format_args!("    vpcmpgt{} %ymm1, %ymm0, %ymm0", sfx));
                } else {
                    // lt.u: b' > a'  [src1 = b' = %ymm1]
                    self.state
                        .emit_fmt(format_args!("    vpcmpgt{} %ymm0, %ymm1, %ymm0", sfx));
                }
            } else if eq {
                self.state
                    .emit_fmt(format_args!("    vpcmpeq{} {}, %ymm0, %ymm0", sfx, b));
            } else if invert {
                // le.s: !(a > b)  [src1 = a = %ymm0]
                self.state
                    .emit_fmt(format_args!("    vpcmpgt{} {}, %ymm0, %ymm0", sfx, b));
            } else {
                // lt.s: b > a  [src1 = b, src2 = a = %ymm0]
                self.state
                    .emit_fmt(format_args!("    vpcmpgt{} %ymm0, {}, %ymm0", sfx, b));
            }
            if invert {
                self.state
                    .emit_fmt(format_args!("    vpcmpeqd %ymm1, %ymm1, %ymm1"));
                self.state
                    .emit_fmt(format_args!("    vpxor %ymm1, %ymm0, %ymm0"));
            }
            self.state.vec_last_store_reg = false;
            self.avx_store_dest(dest);
        } else if self.vex128() {
            // VEX.128: the same non-destructive three-operand forms on the
            // XMM file (`emit_vex_binary_128`'s source/commit discipline).
            // The qword forms need SSE4.2 (`pcmpgtq`), which VEX implies.
            let src2 = self.vex128_source(&args[1], "xmm1");
            let src1 = self.vex128_source(&args[0], "xmm0");
            let dst_home = self.dest_xmm_home_name(dest);
            let dst = match dst_home {
                Some(name) => format!("%{}", name),
                None => "%xmm0".to_string(),
            };
            let bias = if unsigned {
                self.lane_const_rip_operand(bias_lane, bias_lane_bytes, 16)
            } else {
                String::new()
            };
            let r = VexCmp {
                a: &src1,
                b: &src2,
                d: &dst,
                s0: "%xmm0",
                s1: "%xmm1",
                bias,
            };
            for line in vex_cmp_lines(imm, sfx, minmax, &r) {
                self.state.emit(&line);
            }
            self.vex128_commit_dest(dest, dst_home);
        } else {
            // SSE2 legacy two-operand forms (`op src, dst` = dst OP src):
            // the destination register must carry the GREATER-side operand
            // of pcmpgtd — b for lt (b > a), a for le (a > b, then the
            // inversion). eq is commutative. The unsigned bias uses pxor's
            // memory form (unaligned-safe); a homed operand is copied to
            // %xmm1 because the home must not be clobbered.
            if !unsigned && !invert && self.try_emit_int_cmp_sse2_in_place(dest, args, eq, sfx) {
                return;
            }
            let lt_loads_b_first = eq || !invert;
            let (dst_arg, src_arg) = if lt_loads_b_first {
                (&args[1], &args[0]) // b -> %xmm0, a homed/staged
            } else {
                (&args[0], &args[1]) // a -> %xmm0, b homed/staged
            };
            let src = match self.vec_home_128(src_arg) {
                Some(reg) => reg,
                None => {
                    self.sse_load_arg(src_arg, "xmm1");
                    "%xmm1".to_string()
                }
            };
            self.sse_load_arg(dst_arg, "xmm0");
            if unsigned {
                let bias = self.lane_const_rip_operand(bias_lane, bias_lane_bytes, 16);
                // Bias both: the dst in place, the src into %xmm1.
                self.state
                    .emit_fmt(format_args!("    pxor {}, %xmm0", bias));
                if src == "%xmm1" {
                    self.state
                        .emit_fmt(format_args!("    pxor {}, %xmm1", bias));
                } else {
                    self.state
                        .emit_fmt(format_args!("    movdqa {}, %xmm1", src));
                    self.state
                        .emit_fmt(format_args!("    pxor {}, %xmm1", bias));
                }
                let mn = if eq {
                    format!("pcmpeq{sfx}")
                } else {
                    format!("pcmpgt{sfx}")
                };
                self.state.emit_fmt(format_args!("    {} %xmm1, %xmm0", mn));
            } else {
                let mn = if eq {
                    format!("pcmpeq{sfx}")
                } else {
                    format!("pcmpgt{sfx}")
                };
                // %xmm0 holds the greater-side operand (b for lt, a for
                // le); the src is the other side: dst > src.
                self.state
                    .emit_fmt(format_args!("    {} {}, %xmm0", mn, src));
            }
            if invert {
                // `pcmpeqd %r, %r` is the canonical all-ones idiom and is
                // lane-agnostic: every lane compares equal to itself, so the
                // result is all-ones whatever the element width.  No byte
                // spelling is needed (and `pcmpeqd` is the form the
                // microarchitecture recognises as a zeroing/ones idiom).
                self.state
                    .emit_fmt(format_args!("    pcmpeqd %xmm1, %xmm1"));
                self.state.emit_fmt(format_args!("    pxor %xmm1, %xmm0"));
            }
            self.sse_store_dest(dest, "xmm0");
        }
    }
    /// SSE2 in-place compare for the single-instruction predicates (`eq`,
    /// signed `lt`): when the destination shares the RA home of the operand
    /// the legacy form overwrites (destructive-form coalescing, so that
    /// operand's last mention is this compare), emit one `pcmp* %src, %home`
    /// instead of staging through %xmm0 and copying back.  `eq` is
    /// commutative and may overwrite either side; `lt` (`b > a`) must
    /// overwrite the greater side `b`.  Same contract as
    /// `emit_sse_binary_128`'s in-place path: the source resolves through
    /// `vec_operand_reg` (held, live, or home) and an elided memfold load is
    /// never treated as register-resident.
    fn try_emit_int_cmp_sse2_in_place(
        &mut self,
        dest: &Value,
        args: &[Operand],
        eq: bool,
        sfx: &str,
    ) -> bool {
        let Some(&dest_reg) = self.reg_assignments.get(&dest.0) else {
            return false;
        };
        if !is_xmm_reg(dest_reg) {
            return false;
        }
        let (Operand::Value(a), Operand::Value(b)) = (&args[0], &args[1]) else {
            return false;
        };
        if a.0 == b.0 {
            return false;
        }
        let homed_in_dest = |v: &Value| self.reg_assignments.get(&v.0) == Some(&dest_reg);
        let (overwritten, src_val) = if homed_in_dest(b) {
            (b, a)
        } else if eq && homed_in_dest(a) {
            (a, b)
        } else {
            return false;
        };
        if self
            .memfold_operand(&Operand::Value(*overwritten))
            .is_some()
        {
            return false;
        }
        let target = phys_reg_name(dest_reg);
        let Some(src) = self.vec_operand_reg(src_val) else {
            return false;
        };
        if src == target {
            return false;
        }
        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(src_val.0) {
            self.state.pending_vec_store = None;
        }
        let mn = if eq { "pcmpeq" } else { "pcmpgt" };
        self.state
            .emit_fmt(format_args!("    {}{} %{}, %{}", mn, sfx, src, target));
        self.sse_mark_in_place(dest, target);
        true
    }

    /// Packed byte-lane compare (VecCmpI8x32): the byte-granularity mirror
    /// of `emit_int_cmp`'s AVX2 branch — same predicate-immediate
    /// vocabulary, same operand orientation and inversion discipline, with
    /// `vpcmpgtb`/`vpcmpeqb` and a per-byte `0x80` bias for the unsigned
    /// forms (xor with 0x80 is a monotone map on the unsigned byte order,
    /// turning unsigned compares into signed ones the hardware provides).
    pub(super) fn emit_int_cmp_i8(&mut self, dest: &Value, args: &[Operand], avx2: bool) {
        assert!(args.len() == 3, "i8 cmp: expects lhs, rhs, predicate");
        let imm = match &args[2] {
            Operand::Const(c) => c.to_i64().unwrap_or(-1),
            _ => unreachable!("i8 cmp: predicate must be a constant immediate"),
        };
        let unsigned = matches!(imm, 5 | 6);
        let invert = matches!(imm, 2 | 4 | 6);
        let eq = matches!(imm, 0 | 4);
        self.state.invalidate_vec_peephole();
        // All-homed fast path for eq / signed lt (the fused range mask's
        // predicate): one vpcmpeqb/vpcmpgtb, zero staging.
        if !unsigned && (eq || !invert) {
            if let Some(homes) = self.all_vec_homes_256(&[&args[0], &args[1]], dest) {
                let (a, b, d) = (&homes[0], &homes[1], &homes[2]);
                if eq {
                    self.state
                        .emit_fmt(format_args!("    vpcmpeqb {}, {}, {}", b, a, d));
                } else {
                    self.state
                        .emit_fmt(format_args!("    vpcmpgtb {}, {}, {}", a, b, d));
                }
                self.note_vec_dest_in_home(dest, d);
                return;
            }
        }
        if !avx2 {
            self.emit_int_cmp_i8_sse2(dest, args, unsigned, invert, eq);
            return;
        }
        // b: RA home, or staged in the reserved second scratch.
        let b = match self.vec_home_256(&args[1]) {
            Some(reg) => reg,
            None => {
                self.avx_load_arg_to(&args[1], "ymm1");
                "%ymm1".to_string()
            }
        };
        self.avx_load_arg(&args[0]); // a -> %ymm0
        // Same AT&T orientation contract as the dword emitter:
        //   lt  wants b > a  ->  `vpcmpgtb a, b, dst` (a in %ymm0 first)
        //   le  wants !(a>b) ->  `vpcmpgtb b, a, dst` (then inverted)
        if unsigned {
            let bias = self.lane_const_rip_operand(0x80, 1, 32);
            self.state
                .emit_fmt(format_args!("    vpxor {}, %ymm0, %ymm0", bias));
            self.state
                .emit_fmt(format_args!("    vpxor {}, {}, %ymm1", bias, b));
            if eq {
                self.state
                    .emit_fmt(format_args!("    vpcmpeqb %ymm1, %ymm0, %ymm0"));
            } else if invert {
                // le.u: !(a' > b')  [src1 = a' = %ymm0]
                self.state
                    .emit_fmt(format_args!("    vpcmpgtb %ymm1, %ymm0, %ymm0"));
            } else {
                // lt.u: b' > a'  [src1 = b' = %ymm1]
                self.state
                    .emit_fmt(format_args!("    vpcmpgtb %ymm0, %ymm1, %ymm0"));
            }
        } else if eq {
            self.state
                .emit_fmt(format_args!("    vpcmpeqb {}, %ymm0, %ymm0", b));
        } else if invert {
            // le.s: !(a > b)  [src1 = a = %ymm0]
            self.state
                .emit_fmt(format_args!("    vpcmpgtb {}, %ymm0, %ymm0", b));
        } else {
            // lt.s: b > a  [src1 = b, src2 = a = %ymm0]
            self.state
                .emit_fmt(format_args!("    vpcmpgtb %ymm0, {}, %ymm0", b));
        }
        if invert {
            self.state
                .emit_fmt(format_args!("    vpcmpeqb %ymm1, %ymm1, %ymm1"));
            self.state
                .emit_fmt(format_args!("    vpxor %ymm1, %ymm0, %ymm0"));
        }
        self.state.vec_last_store_reg = false;
        self.avx_store_dest(dest);
    }

    /// SSE2-baseline 128-bit byte compare (VecCmpI8x16): the exact twin of
    /// `emit_int_cmp`'s SSE branch with the `b` mnemonic suffix —
    /// `pcmpeqb`/`pcmpgtb` are baseline SSE2, so the whole classifier
    /// lowering (fused `vpaddb`-shaped `paddb` + compare) survives on the
    /// GCC-exact `-march=x86-64` target with no SSSE3 dependency.
    fn emit_int_cmp_i8_sse2(
        &mut self,
        dest: &Value,
        args: &[Operand],
        unsigned: bool,
        invert: bool,
        eq: bool,
    ) {
        // EXACT mirror of `emit_int_cmp`'s SSE2 branch with the `b`
        // suffix: the destination register carries the GREATER-side
        // operand of pcmpgtb — b for lt (b > a), a for le (a > b, then
        // the inversion). eq is commutative. The unsigned bias is the
        // per-byte 0x80 XOR (monotone on the unsigned byte order, so it
        // turns unsigned compares into the signed ones the hardware
        // provides); a homed operand is copied to %xmm1 because the home
        // must not be clobbered.
        let lt_loads_b_first = eq || !invert;
        let (dst_arg, src_arg) = if lt_loads_b_first {
            (&args[1], &args[0]) // b -> %xmm0, a homed/staged
        } else {
            (&args[0], &args[1]) // a -> %xmm0, b homed/staged
        };
        let src = match self.vec_home_128(src_arg) {
            Some(reg) => reg,
            None => {
                self.sse_load_arg(src_arg, "xmm1");
                "%xmm1".to_string()
            }
        };
        self.sse_load_arg(dst_arg, "xmm0");
        if unsigned {
            // Bias both: the dst in place, the src into %xmm1.
            let bias = self.lane_const_rip_operand(0x80, 1, 16);
            self.state
                .emit_fmt(format_args!("    pxor {}, %xmm0", bias));
            if src == "%xmm1" {
                self.state
                    .emit_fmt(format_args!("    pxor {}, %xmm1", bias));
            } else {
                self.state
                    .emit_fmt(format_args!("    movdqa {}, %xmm1", src));
                self.state
                    .emit_fmt(format_args!("    pxor {}, %xmm1", bias));
            }
            let mn = if eq { "pcmpeqb" } else { "pcmpgtb" };
            self.state.emit_fmt(format_args!("    {} %xmm1, %xmm0", mn));
        } else {
            let mn = if eq { "pcmpeqb" } else { "pcmpgtb" };
            // %xmm0 holds the greater-side operand (b for lt, a for
            // le); the src is the other side: dst > src.
            self.state
                .emit_fmt(format_args!("    {} {}, %xmm0", mn, src));
        }
        if invert {
            // `pcmpeqd %r, %r` is the canonical all-ones idiom and is
            // lane-agnostic — every lane compares equal to itself.
            self.state.emit("    pcmpeqd %xmm1, %xmm1");
            self.state.emit("    pxor %xmm1, %xmm0");
        }
        self.state.sse_last_store_reg = false;
        self.sse_store_dest(dest, "xmm0");
    }

    pub(super) fn emit_int_rotl_i32x4(&mut self, dest: &Value, args: &[Operand]) {
        assert!(args.len() == 2, "i32x4 rotl: expects v, amount");
        let amt = match &args[1] {
            Operand::Const(c) => c.to_i64().unwrap_or(-1),
            _ => unreachable!("i32x4 rotl: amount must be a constant immediate"),
        };
        assert!(
            (1..=31).contains(&amt),
            "i32x4 rotl: rotate amount out of range"
        );
        self.state.invalidate_vec_peephole();
        // A 32-bit lane rotate by 16 is a swap of the two 16-bit halves
        // inside every dword, which SSE2 can do with two shuffles instead of
        // the shift/OR triple:
        //   pshuflw $0xb1, %src, %dst     (words 0..3: w1, w0, w3, w2)
        //   pshufhw $0xb1, %dst, %dst     (words 4..7: same swap)
        // Both are genuine three-operand encodings (ModRM reg = destination,
        // rm = source), so the destination home receives the result directly
        // and no %xmm0 staging, no `movdqa` source copy, and no second live
        // temporary are needed.  In the ARX transform this is the quarter
        // round's first rotate, emitted twice per double round, so the
        // specialization removes two instructions AND one 128-bit temporary
        // from every occurrence — which is what the register pressure of the
        // packing depends on.
        if amt == 16 {
            if let Some(&dest_reg) = self.reg_assignments.get(&dest.0) {
                if is_xmm_reg(dest_reg) {
                    if let Operand::Value(src_v) = &args[0] {
                        if let Some(src) = self.vec_operand_reg(src_v) {
                            let target = phys_reg_name(dest_reg);
                            if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(src_v.0) {
                                self.state.pending_vec_store = None;
                            } else {
                                self.flush_pending_vec_store_impl();
                            }
                            self.state
                                .emit_fmt(format_args!("    pshuflw $0xb1, %{}, %{}", src, target));
                            self.state.emit_fmt(format_args!(
                                "    pshufhw $0xb1, %{}, %{}",
                                target, target
                            ));
                            self.sse_mark_in_place(dest, target);
                            return;
                        }
                    }
                }
            }
            self.sse_load_arg(&args[0], "xmm0");
            self.state.emit("    pshuflw $0xb1, %xmm0, %xmm0");
            self.state.emit("    pshufhw $0xb1, %xmm0, %xmm0");
            self.state.sse_last_store_reg = false;
            self.sse_store_dest(dest, "xmm0");
            return;
        }
        // Dest-homed fast path: bring the input into the destination home
        // (a no-op when the RA coalesced the dying input onto it), then
        // pslld via %xmm0 and psrld in place —
        //   movdqa %t, %xmm0; pslld $a, %xmm0; psrld $(32-a), %t; por.
        if let Some(&dest_reg) = self.reg_assignments.get(&dest.0) {
            if is_xmm_reg(dest_reg) {
                if let Operand::Value(src_v) = &args[0] {
                    if let Some(src) = self.vec_operand_reg(src_v) {
                        let target = phys_reg_name(dest_reg);
                        // %xmm0 is clobbered below: flush any pending
                        // deferred store first, unless it is the source we
                        // consume by moving it into the target.
                        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(src_v.0) {
                            self.state.pending_vec_store = None;
                        } else {
                            self.flush_pending_vec_store_impl();
                        }
                        if src != target {
                            self.state
                                .emit_fmt(format_args!("    movdqa %{}, %{}", src, target));
                        }
                        self.state
                            .emit_fmt(format_args!("    movdqa %{}, %xmm0", target));
                        self.state
                            .emit_fmt(format_args!("    pslld ${}, %xmm0", amt));
                        self.state
                            .emit_fmt(format_args!("    psrld ${}, %{}", 32 - amt, target));
                        self.state
                            .emit_fmt(format_args!("    por %xmm0, %{}", target));
                        self.sse_mark_in_place(dest, target);
                        return;
                    }
                }
            }
        }
        self.sse_load_arg(&args[0], "xmm0");
        self.state.emit("    movdqa %xmm0, %xmm1");
        self.state
            .emit_fmt(format_args!("    pslld ${}, %xmm0", amt));
        self.state
            .emit_fmt(format_args!("    psrld ${}, %xmm1", 32 - amt));
        self.state.emit("    por %xmm1, %xmm0");
        self.state.sse_last_store_reg = false;
        self.sse_store_dest(dest, "xmm0");
    }

    /// ARX lane shuffle (VecShufdI32x4): `dest[i] = v[imm & 3 >> 2i]`,
    /// `args = [v, Const(imm)]` — one pshufd (SSE2).  The transform's
    /// lane-rotation between quarter-round groups.
    pub(super) fn emit_int_shufd_i32x4(&mut self, dest: &Value, args: &[Operand]) {
        assert!(args.len() == 2, "i32x4 shufd: expects v, imm");
        let imm = match &args[1] {
            Operand::Const(c) => c.to_i64().unwrap_or(-1),
            _ => unreachable!("i32x4 shufd: imm must be a constant immediate"),
        };
        assert!((0..=255).contains(&imm), "i32x4 shufd: imm8 out of range");
        self.state.invalidate_vec_peephole();
        // Dest-homed fast path: pshufd is a genuine three-operand form, so
        // `pshufd $imm, %src, %dst` needs no staging even across registers
        // — and when the RA coalesced a dying source onto the destination
        // the shuffle is fully in-place.
        if let Some(&dest_reg) = self.reg_assignments.get(&dest.0) {
            if is_xmm_reg(dest_reg) {
                if let Operand::Value(src_v) = &args[0] {
                    if let Some(src) = self.vec_operand_reg(src_v) {
                        let target = phys_reg_name(dest_reg);
                        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(src_v.0) {
                            // The source's pending deferred store (single
                            // use) flowed through the register.
                            self.state.pending_vec_store = None;
                        }
                        self.state
                            .emit_fmt(format_args!("    pshufd ${}, %{}, %{}", imm, src, target));
                        self.sse_mark_in_place(dest, target);
                        return;
                    }
                }
            }
        }
        // A register-homed source is the legacy 3-operand form's src
        // directly (`pshufd $imm, %home, %xmm0`); otherwise load to %xmm0
        // and shuffle in place.
        if let Some(home) = self.vec_home_128(&args[0]) {
            self.flush_pending_vec_store_impl();
            self.state
                // `home` already carries its own '%' (vec_home_128).
                .emit_fmt(format_args!("    pshufd ${}, {}, %xmm0", imm, home));
        } else {
            self.sse_load_arg(&args[0], "xmm0");
            self.state
                .emit_fmt(format_args!("    pshufd ${}, %xmm0, %xmm0", imm));
        }
        self.state.sse_last_store_reg = false;
        self.sse_store_dest(dest, "xmm0");
    }

    /// ARX byte shuffle (VecShufbI32x4): `dest byte i = v byte mask[i]`,
    /// `args = [v, mask]` — one pshufb (SSSE3; the transform only emits the
    /// op under SSSE3).  Covers dword rotates by whole bytes and fused
    /// rotate+lane-permute masks (the ARX transform's composition).
    pub(super) fn emit_int_shufb_i32x4(&mut self, dest: &Value, args: &[Operand]) {
        assert!(args.len() == 2, "i32x4 shufb: expects v, mask");
        self.state.invalidate_vec_peephole();
        // Dest-homed fast path: bring the data into the destination home
        // (a no-op when the RA coalesced the dying input onto it) and
        // shuffle in place with a resolvable mask register.
        if let Some(&dest_reg) = self.reg_assignments.get(&dest.0) {
            if is_xmm_reg(dest_reg) {
                if let (Operand::Value(data_v), Operand::Value(mask_v)) = (&args[0], &args[1]) {
                    if let (Some(data), Some(mask)) =
                        (self.vec_operand_reg(data_v), self.vec_operand_reg(mask_v))
                    {
                        let target = phys_reg_name(dest_reg);
                        if mask != target {
                            if data != target {
                                if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(data_v.0)
                                {
                                    self.state.pending_vec_store = None;
                                }
                                self.state
                                    .emit_fmt(format_args!("    movdqa %{}, %{}", data, target));
                            } else if self.state.pending_vec_store.map(|(p, _, _)| p)
                                == Some(data_v.0)
                            {
                                self.state.pending_vec_store = None;
                            }
                            if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(mask_v.0) {
                                self.state.pending_vec_store = None;
                            }
                            self.state
                                .emit_fmt(format_args!("    pshufb %{}, %{}", mask, target));
                            self.sse_mark_in_place(dest, target);
                            return;
                        }
                    }
                }
            }
        }
        self.sse_load_arg(&args[0], "xmm0");
        // The mask rides a register home when it kept one (the canonical
        // loop-invariant preheader-built shape); otherwise through xmm1.
        if let Some(home) = self.vec_home_128(&args[1]) {
            self.flush_pending_vec_store_impl();
            self.state
                // `home` already carries its own '%' (vec_home_128).
                .emit_fmt(format_args!("    pshufb {}, %xmm0", home));
        } else {
            self.sse_load_arg(&args[1], "xmm1");
            self.state.emit("    pshufb %xmm1, %xmm0");
        }
        self.state.sse_last_store_reg = false;
        self.sse_store_dest(dest, "xmm0");
    }

    /// BB-SLP packed lane shift by a uniform immediate (128-bit):
    /// `dest = <inst> $amount, src` for `psllw/psrlw/psraw/pslld/psrld/
    /// psrad/psllq/psrlq`. `args = [vector, Const(amount)]`; the amount's
    /// defined range [1, lane_bits-1] is enforced by the SLP pack builder
    /// (the only producer), so the assert here is a compiler-bug tripwire.
    ///
    /// Register-home aware: under AVX the VEX.128 three-operand immediate
    /// form `v<inst> $imm, %src, %dst` needs no staging at all (homed
    /// sources read in place, unhomed stream through %xmm0 with the
    /// ordinary deferred-store chain); the SSE2-only path stages through
    /// the destination home (movdqa + the destructive immediate shift)
    /// or through %xmm0.
    pub(super) fn emit_sse_shift_imm_128(
        &mut self,
        dest_ptr: &Value,
        args: &[Operand],
        sse_inst: &str,
        max_amount: i64,
    ) {
        assert!(
            args.len() == 2,
            "emit_sse_shift_imm_128: malformed intrinsic {} ({} args)",
            sse_inst,
            args.len()
        );
        let amount = self.operand_to_imm_i64(&args[1]);
        assert!(
            (1..=max_amount).contains(&amount),
            "emit_sse_shift_imm_128: shift amount {amount} outside the defined range 1..={max_amount}"
        );
        self.state.invalidate_vec_peephole();
        if self.vex128() {
            // NO VLFOLD here, ever: the VEX.128 immediate-shift encoding is
            // REGISTER-ONLY (the memory form exists solely under EVEX /
            // AVX-512 — see the ISA NOTE on `memfold_consumer_128`). The
            // analysis never admits a shift consumer, and the safety net
            // materialises any pending fold before this emitter runs.
            //
            // VEX.128 three-operand immediate form: `v<inst> $imm, %src,
            // %dst` — one instruction for every homed shape (the single
            // scratch cannot collide with itself, unlike the binary VEX
            // path's src1/src2 pair).
            let src = self.vex128_source(&args[0], "xmm0");
            let dst_home = self.dest_xmm_home_name(dest_ptr);
            let dst = match dst_home {
                Some(name) => format!("%{}", name),
                None => "%xmm0".to_string(),
            };
            self.state.emit_fmt(format_args!(
                "    v{} ${}, {}, {}",
                sse_inst, amount, src, dst
            ));
            // Commit BEFORE creating the dest's own deferred store: the
            // commit clears a pending naming the committed value (a SOURCE
            // pending consumed by this write); the dest's own pending must
            // survive it (the hsum stale-slot miscompile class).
            let dst_static: &'static str = dst_home.unwrap_or("xmm0");
            self.sse_commit_dest_direct(dest_ptr, dst_static);
            if dst_home.is_none() {
                let deferred = self.state.vector_defer_values.contains(&dest_ptr.0);
                use crate::backend::state::SlotAddr;
                if let Some(crate::backend::state::SlotAddr::Direct(slot)) =
                    self.state.resolve_slot_addr(dest_ptr.0)
                {
                    if !deferred {
                        self.state
                            .emit_fmt(format_args!("    movdqu %xmm0, {}", self.slot_ref(slot.0)));
                    } else {
                        self.state.pending_vec_store = Some((dest_ptr.0, "xmm0", false));
                    }
                }
            }
            return;
        }
        // SSE2-only: dest-homed in-place form. Bring the source into the
        // destination home (a no-op when the RA coalesced the dying source
        // onto it), then the destructive `inst $imm, %dst`.
        if let Some(&dest_reg) = self.reg_assignments.get(&dest_ptr.0) {
            if is_xmm_reg(dest_reg) {
                if let Operand::Value(src_v) = &args[0] {
                    if let Some(src) = self.vec_operand_reg(src_v) {
                        let target = phys_reg_name(dest_reg);
                        // %xmm0-adjacent staging below could clobber a
                        // pending deferred store: consume it when it is
                        // the source, flush it otherwise.
                        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(src_v.0) {
                            self.state.pending_vec_store = None;
                        } else {
                            self.flush_pending_vec_store_impl();
                        }
                        if src != target {
                            self.state
                                .emit_fmt(format_args!("    movdqa %{}, %{}", src, target));
                        }
                        self.state
                            .emit_fmt(format_args!("    {} ${}, %{}", sse_inst, amount, target));
                        self.sse_mark_in_place(dest_ptr, target);
                        return;
                    }
                }
            }
        }
        // sse_load_arg also handles a pending deferred source. Last-store
        // state was invalidated on entry, so a separate held-xmm0 branch here
        // was unreachable (and incorrectly spelled its SSE2 shift as VEX).
        self.sse_load_arg(&args[0], "xmm0");
        self.state
            .emit_fmt(format_args!("    {} ${}, %xmm0", sse_inst, amount));
        self.state.sse_last_store_reg = false;
        self.sse_store_dest(dest_ptr, "xmm0");
    }

    /// BB-SLP packed lane shift by a uniform immediate (256-bit):
    /// `dest = v<inst> $amount, src` for `vpsllw/vpsrlw/vpsraw/vpslld/
    /// vpsrld/vpsrad/vpsllq/vpsrlq` — the VEX immediate forms are genuine
    /// three-operand (r/m256 source, ymm destination), so a memfold-deferred
    /// load fuses into the shift (`v<inst> $imm, MEM, %dst`) and homed
    /// chains compute register-to-register with zero staging.
    pub(super) fn emit_avx_shift_imm_256(
        &mut self,
        dest_ptr: &Value,
        args: &[Operand],
        avx_inst: &str,
        max_amount: i64,
    ) {
        assert!(
            args.len() == 2,
            "emit_avx_shift_imm_256: malformed intrinsic {} ({} args)",
            avx_inst,
            args.len()
        );
        let amount = self.operand_to_imm_i64(&args[1]);
        assert!(
            (1..=max_amount).contains(&amount),
            "emit_avx_shift_imm_256: shift amount {amount} outside the defined range 1..={max_amount}"
        );
        self.state.invalidate_vec_peephole();
        // NO VLFOLD here, ever: the VEX.256 immediate-shift encoding is
        // REGISTER-ONLY (the memory form exists solely under EVEX /
        // AVX-512 — see the ISA NOTE on `memfold_consumer_128`). The
        // analysis never admits a shift consumer, and the safety net
        // materialises any pending fold before this emitter runs.
        //
        // All-homed fast path: `v<inst> $imm, %ymmS, %ymmD` with zero
        // staging (defer-overflow promoted chains).
        if let Operand::Value(v) = &args[0] {
            if let Some(&r0) = self.reg_assignments.get(&v.0) {
                if is_xmm_reg(r0) {
                    if let Some(&rd) = self.reg_assignments.get(&dest_ptr.0) {
                        if is_xmm_reg(rd) {
                            let n0 = phys_reg_name_256(r0);
                            let nd = phys_reg_name_256(rd);
                            self.state.emit_fmt(format_args!(
                                "    {} ${}, %{}, %{}",
                                avx_inst, amount, n0, nd
                            ));
                            self.state.vec_claim_live_reg(dest_ptr.0, nd);
                            self.state.vec_last_store_val = Some(dest_ptr.0);
                            self.state.vec_last_store_reg = true;
                            self.state.vec_last_store_reg_name = Some(nd);
                            self.state.reg_cache.invalidate_acc();
                            // The consumed source's pending deferred store
                            // (single-use by construction) flowed through
                            // its register.
                            if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                                self.state.pending_vec_store = None;
                            }
                            return;
                        }
                    }
                }
            }
        }
        // Held in %ymm0 (last-stored/deferred streaming shape): shift in
        // place; the value flows into the result through %ymm0.
        if matches!(&args[0], Operand::Value(v)
            if self.state.vec_last_store_reg
                && self.state.vec_last_store_val == Some(v.0)
                && self.state.vec_last_store_reg_name == Some("ymm0"))
        {
            if let Operand::Value(v) = &args[0] {
                if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                    self.state.pending_vec_store = None;
                }
            }
            self.state
                .emit_fmt(format_args!("    {} ${}, %ymm0, %ymm0", avx_inst, amount));
            self.state.vec_last_store_reg = false;
            self.avx_store_dest(dest_ptr);
            return;
        }
        // Staged fallback: load (register cache / slot / memory) into
        // %ymm0, shift in place, store.
        self.avx_load_arg(&args[0]);
        self.state
            .emit_fmt(format_args!("    {} ${}, %ymm0, %ymm0", avx_inst, amount));
        self.state.vec_last_store_reg = false;
        self.avx_store_dest(dest_ptr);
    }

    /// ARX pack (VecPackI32x4): four scalar u32 values into one 4×I32
    /// vector, `args = [x0, x1, x2, x3]` (lane order).  Two movd/punpckldq
    /// pairs and a punpcklqdq — xmm0/xmm1 only, no third scratch:
    ///   xmm0 = [x0, x1] (punpckldq), xmm1 = [x2, x3] (movq of the packed
    ///   GP pair), xmm0 = [x0, x1, x2, x3] (punpcklqdq).
    ///
    /// All-constant fast path: every ARX vectorizer materialises its
    /// loop-invariant pshufb rotate masks through this pack with four
    /// `IrConst::I32` lanes, and SLP packs of constants land here too.
    /// Building such a mask through the GPR staging dance below costs
    /// eleven instructions (and the rax/rcx scratch pair) PER MASK, once
    /// per CALL — the chacha20_block kernel runs 2M calls, so the
    /// prologue cost dominates.  Fold the four lanes into the shared
    /// `.LCVEC` const pool (deduplicated, 16-byte aligned, so the aligned
    /// load is legal on every profile) and load it in ONE instruction —
    /// the exact shape ICX emits for its rotate masks.  The prologue
    /// shrink (22 staging instructions → 2 loads in chacha20_core,
    /// verified in emitted asm) plus the chain-homing change (§1b of
    /// PERF-PROVENANCE-S49) carry the measured default-path delta;
    /// per-change isolation needs a dedicated A/B build, not prose.
    pub(super) fn emit_int_pack_i32x4(&mut self, dest: &Value, args: &[Operand]) {
        assert!(args.len() == 4, "i32x4 pack: expects four scalars");
        self.state.invalidate_vec_peephole();
        self.flush_pending_vec_store_impl();
        let mut lanes = [0u32; 4];
        let all_const = args.iter().enumerate().all(|(i, a)| match a {
            Operand::Const(c) => match c.to_i64() {
                Some(v) => {
                    lanes[i] = v as u32;
                    true
                }
                None => false,
            },
            _ => false,
        });
        if all_const {
            let mut bytes = [0u8; 16];
            for (i, l) in lanes.iter().enumerate() {
                bytes[i * 4..i * 4 + 4].copy_from_slice(&l.to_le_bytes());
            }
            let label = self.state.get_vec_const_label(&bytes);
            // VEX.128 aligned load under AVX+, the legacy aligned form on
            // the SSE2 baseline — the pool's per-entry `.p2align 4`
            // satisfies both.  Dest-homed values load straight into their
            // home (zero staging); unhomed values stream through %xmm0
            // into the dest's slot exactly like the staging path's tail.
            match self.dest_xmm_home_name(dest) {
                Some(name) => {
                    if self.vex128() {
                        self.state
                            .emit_fmt(format_args!("    vmovdqa {}(%rip), %{}", label, name));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    movdqa {}(%rip), %{}", label, name));
                    }
                    self.sse_commit_dest_direct(dest, name);
                }
                None => {
                    if self.vex128() {
                        self.state
                            .emit_fmt(format_args!("    vmovdqa {}(%rip), %xmm0", label));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    movdqa {}(%rip), %xmm0", label));
                    }
                    self.state.sse_last_store_reg = false;
                    self.sse_store_dest(dest, "xmm0");
                }
            }
            return;
        }
        // Splats (the vector-fill pass's run-time values): one broadcast
        // instead of the general four-lane assembly.  Same scratch registers
        // (%rax/%rcx, %xmm0/%xmm1) as the general path below.
        if args[1..].iter().all(|a| *a == args[0]) {
            self.operand_to_reg(&args[0], "rax");
            self.state.emit("    movd %eax, %xmm0");
            self.state.emit("    pshufd $0, %xmm0, %xmm0"); // [x0, x0, x0, x0]
            self.state.sse_last_store_reg = false;
            self.sse_store_dest(dest, "xmm0");
            return;
        }
        if args[2] == args[0] && args[3] == args[1] {
            self.operand_to_reg(&args[0], "rax");
            self.state.emit("    movd %eax, %xmm0");
            self.operand_to_reg(&args[1], "rcx");
            self.state.emit("    movd %ecx, %xmm1");
            self.state.emit("    punpckldq %xmm1, %xmm0"); // [x0, x1, 0, 0]
            self.state.emit("    punpcklqdq %xmm0, %xmm0"); // [x0, x1, x0, x1]
            self.state.sse_last_store_reg = false;
            self.sse_store_dest(dest, "xmm0");
            return;
        }
        if let Some(dst) = self
            .dest_xmm_home_name(dest)
            .filter(|d| self.isa.sse41 || (*d != "xmm0" && *d != "xmm1"))
        {
            if self.isa.sse41 {
                self.operand_to_reg(&args[0], "rax");
                self.state.emit_fmt(format_args!("    movd %eax, %{}", dst));
                self.operand_to_reg(&args[1], "rax");
                self.state
                    .emit_fmt(format_args!("    pinsrd $1, %eax, %{}", dst));
                self.operand_to_reg(&args[2], "rax");
                self.state
                    .emit_fmt(format_args!("    pinsrd $2, %eax, %{}", dst));
                self.operand_to_reg(&args[3], "rax");
                self.state
                    .emit_fmt(format_args!("    pinsrd $3, %eax, %{}", dst));
            } else {
                self.operand_to_reg(&args[0], "rax");
                self.state.emit_fmt(format_args!("    movd %eax, %{}", dst));
                self.operand_to_reg(&args[1], "rcx");
                self.state.emit("    movd %ecx, %xmm1");
                self.state
                    .emit_fmt(format_args!("    punpckldq %xmm1, %{}", dst));
                self.operand_to_reg(&args[2], "rax");
                self.state.emit("    movd %eax, %xmm1");
                self.operand_to_reg(&args[3], "rcx");
                self.state.emit("    movd %ecx, %xmm0");
                self.state.emit("    punpckldq %xmm0, %xmm1");
                self.state
                    .emit_fmt(format_args!("    punpcklqdq %xmm1, %{}", dst));
            }
            self.sse_commit_dest_direct(dest, dst);
            return;
        }
        self.operand_to_reg(&args[0], "rax");
        self.state.emit("    movd %eax, %xmm0");
        self.operand_to_reg(&args[1], "rcx");
        self.state.emit("    movd %ecx, %xmm1");
        self.state.emit("    punpckldq %xmm1, %xmm0"); // xmm0 = [x0, x1, ..]
        self.operand_to_reg(&args[2], "rax");
        // Lanes 2 and 3 share one 64-bit GPR. `operand_to_reg` sign-extends
        // a stored i32 into all 64 bits, so a negative lane 2 would fill the
        // high dword with ones and corrupt lane 3 in the OR. `movl %eax,
        // %eax` zero-extends lane 2 to exactly its 32 bits.
        self.state.emit("    movl %eax, %eax");
        self.operand_to_reg(&args[3], "rcx");
        self.state.emit("    movl %ecx, %ecx");
        self.state.emit("    shlq $32, %rcx");
        self.state.emit("    orq %rcx, %rax"); // rax = x2 | (x3 << 32)
        self.state.emit("    movq %rax, %xmm1"); // xmm1 = [x2, x3, 0, 0]
        self.state.emit("    punpcklqdq %xmm1, %xmm0"); // [x0..x3]
        self.state.sse_last_store_reg = false;
        self.sse_store_dest(dest, "xmm0");
    }

    /// ARX lane extract (VecExtractLaneI32x4): `dest = v[Const(lane)]`,
    /// `args = [v, Const(lane)]`, dest = scalar u32.  pextrd under
    /// SSE4.1 (1 op); pshufd-to-lane-0 + movd on the SSE2 baseline.
    pub(super) fn emit_int_extract_i32x4(&mut self, dest: Option<&Value>, args: &[Operand]) {
        assert!(args.len() == 2, "i32x4 extract: expects v, lane");
        let lane = checked_vec_control(args.get(1), 0..=3, "i32x4 extract lane");
        let Some(dest) = dest else {
            return;
        };
        self.state.invalidate_vec_peephole();
        // Fast path: a homed/held source extracts directly from its
        // register — no staging through %xmm0.  (SSE4.1 pextrd reads any
        // XMM source; the SSE2 fallback still needs the shuffle, but a
        // register source keeps the pshufd three-operand form.)
        if let Operand::Value(src_v) = &args[0] {
            if let Some(src) = self.vec_operand_reg(src_v) {
                if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(src_v.0) {
                    // Single-use deferred value consumed via register.
                    self.state.pending_vec_store = None;
                }
                if lane == 0 {
                    // MOVD has the same zero-extension semantics, without
                    // PEXTRD's extra shuffle-port work on several x86 CPUs.
                    self.state.emit_fmt(format_args!("    movd %{}, %eax", src));
                    self.store_rax_to(dest);
                    return;
                }
                if self.isa.sse41 {
                    self.state
                        .emit_fmt(format_args!("    pextrd ${}, %{}, %eax", lane, src));
                    self.store_rax_to(dest);
                    return;
                }
                // imm nibble i = lane: select lane into dword 0, straight
                // from the source register (three-operand pshufd).
                let imm = lane | (lane << 2) | (lane << 4) | (lane << 6);
                self.state
                    .emit_fmt(format_args!("    pshufd ${}, %{}, %xmm0", imm, src));
                self.state.emit("    movd %xmm0, %eax");
                self.store_rax_to(dest);
                return;
            }
        }
        self.sse_load_arg(&args[0], "xmm0");
        if self.isa.sse41 && lane != 0 {
            self.state
                .emit_fmt(format_args!("    pextrd ${}, %xmm0, %eax", lane));
        } else {
            if lane != 0 {
                // imm nibble i = lane: select lane into dword 0.
                let imm = lane | (lane << 2) | (lane << 4) | (lane << 6);
                self.state
                    .emit_fmt(format_args!("    pshufd ${}, %xmm0, %xmm0", imm));
            }
            self.state.emit("    movd %xmm0, %eax");
        }
        self.store_rax_to(dest);
    }

    /// Lane-mask select (AVX): `args = [false_vec, true_vec, mask]`,
    /// `vblendvps mask, true(reg/mem), false(reg), dst`.  The false vector
    /// streams through %ymm0; the mask and the true vector are read from
    /// their homes when register-allocated, otherwise at most ONE of them is
    /// copied through the reserved %ymm1 and the other is read as the memory
    /// source (legal in the src2 position).  No RA home (%ymm2..%ymm15) is
    /// ever written.
    pub(super) fn emit_avx_blendv_256(&mut self, dest: &Value, args: &[Operand], inst: &str) {
        assert!(args.len() == 3, "{}: expects false, true, mask", inst);
        // RESOLUTION DISCIPLINE (the condstore map's spill-defect class):
        // only the pending deferred store is committed on entry. The previous
        // `invalidate_vec_peephole()` here wiped the very claims
        // (`vec_live_regs` / `vec_last_store_*`) that let a park-resident or
        // deferred mask and arm vectors stay in registers across the blend,
        // forcing slot reloads of never-written homes for bank-parked values
        // (a miscompile) and stack round trips for everything else. A memory
        // *write* is what invalidates home-slot assumptions, and this emitter
        // performs none before the reads.
        self.flush_pending_vec_store_impl();
        // Degenerate `mask ? x : x` — the blend is the identity on x.
        if matches!((&args[0], &args[1]), (Operand::Value(a), Operand::Value(b)) if a == b) {
            self.avx_load_arg(&args[0]);
            self.state.vec_last_store_reg = false;
            self.avx_store_dest(dest);
            return;
        }
        let mask_home = self.vec_home_256(&args[2]);
        let true_home = self.vec_home_256(&args[1]);
        // All-homed three-operand VEX form: `blendv %mask, %true, %false, %dst`
        // with zero staging.  This is the shape the conditional-map vectorizer
        // produces once its compare and both arms are register-allocated; the
        // generic path below would spend a `vmovdqa` moving the false arm into
        // %ymm0 and another moving the result back out, i.e. two register
        // copies per loop iteration on the critical path.
        if let Some(homes) = self.all_vec_homes_256(&[&args[0], &args[1], &args[2]], dest) {
            let (f, t, m, d) = (&homes[0], &homes[1], &homes[2], &homes[3]);
            self.state
                .emit_fmt(format_args!("    {} {}, {}, {}, {}", inst, m, t, f, d));
            self.note_vec_dest_in_home(dest, d);
            return;
        }
        // The false vector streams through %ymm0 (src1 of vblendv) and is
        // loaded exactly once per arm.  Its load is also what commits any
        // unrelated pending deferred store before a memory source below
        // could go stale (the deferred-store window rules guarantee at most
        // one pending value at a time, so the mask move in the (None, None)
        // arm consumes it before the false load ever runs).
        let (mask, tval) = match (mask_home, true_home) {
            (Some(m), Some(t)) => {
                self.avx_load_arg(&args[0]);
                (m, t)
            }
            (Some(m), None) => {
                self.avx_load_arg(&args[0]);
                self.avx_load_arg_to(&args[1], "ymm1");
                (m, "%ymm1".to_string())
            }
            (None, Some(t)) => {
                // Resolve the MASK first (same rationale as the (None, None)
                // arm): when the mask is the deferred cmp result still held
                // in %ymm0, moving it aside now keeps the cache hit —
                // loading the false vector first would flush the deferred
                // mask to its (never-written) slot and re-read it: one dead
                // store + one stack load per iteration.  Both orders are
                // sound (the false load flushes whatever the mask move did
                // not commit); mask-first is simply the order the canonical
                // cmp→blendv chain needs.
                self.avx_load_arg_to(&args[2], "ymm1");
                self.avx_load_arg(&args[0]);
                ("%ymm1".to_string(), t)
            }
            (None, None) => {
                // Neither the mask nor the true vector is register-homed.
                // Resolve the MASK first: the canonical shape is a deferred
                // cmp result flowing straight into this blend, so the mask
                // is still held in %ymm0 — moving it aside BEFORE the false
                // vector's load keeps the cache hit (the false load would
                // otherwise flush the deferred mask to its slot and re-read
                // it: one dead store + one stack load per iteration).  The
                // true vector is then the src2 memory source, legal in that
                // position; its slot is fresh because the false load has
                // committed whatever the mask move did not.
                self.avx_load_arg_to(&args[2], "ymm1");
                self.avx_load_arg(&args[0]);
                // A bank-parked true arm has no slot at all: resolve its
                // live-claimed register first, then fall back to the fresh
                // slot/memory source for home-resident values.
                let t = match &args[1] {
                    Operand::Value(tv) => {
                        if let Some(held) = self.state.vec_live_ymm(tv.0) {
                            format!("%{}", held)
                        } else {
                            self.vec_mem_source_after_flush(&args[1], inst)
                        }
                    }
                    _ => self.vec_mem_source_after_flush(&args[1], inst),
                };
                ("%ymm1".to_string(), t)
            }
        };
        let dest_home = self
            .reg_assignments
            .get(&dest.0)
            .copied()
            .filter(|r| is_xmm_reg(*r))
            .map(phys_reg_name_256);
        let dst = dest_home
            .map(|n| format!("%{}", n))
            .unwrap_or_else(|| "%ymm0".to_string());
        self.state.emit_fmt(format_args!(
            "    {} {}, {}, %ymm0, {}",
            inst, mask, tval, dst
        ));
        match dest_home {
            Some(name) => {
                self.state.vec_claim_live_reg(dest.0, name);
                self.state.vec_last_store_val = Some(dest.0);
                self.state.vec_last_store_reg = true;
                self.state.vec_last_store_reg_name = Some(name);
                self.state.reg_cache.invalidate_acc();
            }
            None => {
                self.state.vec_last_store_reg = false;
                self.avx_store_dest(dest);
            }
        }
    }

    /// Lane-mask select (SSE2 baseline, no SSE4.1 `blendvps` dependency):
    /// `dst = (true & mask) | (false & ~mask)` as
    ///   xmm1 = mask; xmm0 = true; andps xmm1, xmm0; andnps false, xmm1;
    ///   orps xmm1, xmm0
    /// The false vector is read from its home / slot / fold as the
    /// `andnps` memory or register source, so only %xmm0/%xmm1 are written.
    ///
    /// `domain` picks the mnemonic triple: PS/PD for the FP lanes (legacy
    /// encodings, domain-aligned with the payload) and INT for integer
    /// payloads (pand/pandn/por — integer domain, no float-bypass delay).
    pub(super) fn emit_sse_blendv_128(
        &mut self,
        dest: &Value,
        args: &[Operand],
        domain: BlendvDomain,
    ) {
        assert!(args.len() == 3, "blendv128: expects false, true, mask");
        // VEX takes the ONE-instruction lane select first.
        //
        // The gate used to be `sse41 && avx2_enabled`, which is the `-mavx2`
        // permission.  That is one ISA level too strict: `vblendvps` and
        // `vblendvpd` are VEX.128.66.0F3A.W0 4A / VEX.128.66.0F3A.W0 4B —
        // plain **AVX**, not AVX2 (verified by round-tripping the encoding
        // through `as`/`objdump`).  So a `-mavx -mno-avx2` target was paying
        // the three-instruction `andps/andnps/orps` select plus a mask
        // canonicalization for no reason.  Gating on `isa.avx` instead makes
        // that target two/three instructions lighter per blend and is
        // exactly the feature the mnemonics require.
        //
        // `isa.sse41` is no longer part of the condition because it was only
        // ever a proxy for "has blendv": the VEX form needs VEX, not SSE4.1.
        // Legacy SSEx-only targets keep the bitwise triple (with the SA-10
        // mask canonicalization): the legacy `blendvps` carries its mask
        // IMPLICITLY in %xmm0, a different and destructive encoding, and
        // `vblendvps` without VEX is a guaranteed SIGILL.
        if self.isa.avx {
            let inst = match domain {
                BlendvDomain::Pd => "vblendvpd",
                _ => "vblendvps",
            };
            self.emit_blendv_128_vex(dest, args, inst);
            return;
        }
        let (and, andn, or) = match domain {
            BlendvDomain::Ps => ("andps", "andnps", "orps"),
            BlendvDomain::Pd => ("andpd", "andnpd", "orpd"),
            BlendvDomain::Int => ("pand", "pandn", "por"),
        };
        let lane = match domain {
            BlendvDomain::Ps => Some(SseBlendvLane::Dword),
            BlendvDomain::Pd => Some(SseBlendvLane::Qword),
            BlendvDomain::Int => None,
        };
        self.emit_sse_blendv_128_mnemonics_granular(dest, args, and, andn, or, lane);
    }

    /// Integer-domain lane-mask select (SSE2): pand/pandn/por — see
    /// `emit_sse_blendv_128`. The callers pick the width-aware VEX form
    /// first when the target and the LANE GRANULARITY admit it (dword
    /// lanes: vblendvps; word/byte lanes: vpblendvb — see the dispatch
    /// comments); this baseline stays the always-exact per-BIT select.
    pub(super) fn emit_sse_blendv_128_int(&mut self, dest: &Value, args: &[Operand]) {
        self.emit_sse_blendv_128_mnemonics(dest, args, "pand", "pandn", "por");
    }

    /// `vblendvX %mask, %true, %false, %dst` (128-bit, VEX — SSE4.1+AVX2
    /// gated, mnemonic picked by the CALLER for lane granularity):
    /// all-homed fast path with zero staging; otherwise the mask and
    /// false arm stream through the scratch pair with the true arm
    /// recovered from its home or slot (the audited blendv discipline,
    /// and the VEX /is4 slot constraints: the r/m operand is the AT&T
    /// SECOND source — the true arm — and VEX.vvvv the third — the false
    /// arm, register-only).
    fn emit_blendv_128_vex(&mut self, dest: &Value, args: &[Operand], inst: &str) {
        debug_assert!(args.len() == 3, "blendv128: expects false, true, mask");
        self.state.invalidate_vec_peephole();
        if matches!((&args[0], &args[1]), (Operand::Value(a), Operand::Value(b)) if a == b) {
            self.sse_load_arg(&args[0], "xmm0");
            self.sse_store_dest(dest, "xmm0");
            return;
        }
        // All-homed: one instruction, no staging.
        let f = self.vec_home_128(&args[0]);
        let t = self.vec_home_128(&args[1]);
        let m = self.vec_home_128(&args[2]);
        if let (Some(f), Some(t), Some(m)) = (&f, &t, &m) {
            if let Some(d) = self.dest_xmm_home_name(dest) {
                self.state
                    .emit_fmt(format_args!("    {} {}, {}, {}, %{}", inst, m, t, f, d));
                self.sse_commit_dest_direct(dest, d);
                return;
            }
        }
        // Generic: mask and FALSE arm through the scratch pair, true arm
        // recovered from home/slot — the VEX /is4 encoding constrains the
        // operand slots: AT&T `vblendvps %mask, %src2, %src1, %dst` puts
        // src2 in the ModRM.r/m (memory allowed) and src1 in VEX.vvvv
        // (REGISTER ONLY). lccc's blendv arg order is [false, true,
        // mask], so the FALSE arm is src1 (vvvv — must stream through a
        // register) and the TRUE arm is src2 (may take its slot as a
        // memory operand), exactly like `emit_avx_blendv_256`'s (None,
        // None) arm. The mask resolves first so a deferred cmp result
        // keeps its cache hit.
        self.sse_load_arg(&args[2], "xmm1");
        self.sse_load_arg(&args[0], "xmm0");
        let tsrc = match self.vec_home_128(&args[1]) {
            Some(reg) => reg,
            None => self.vec_mem_source_after_flush(&args[1], "blendv128"),
        };
        self.state
            .emit_fmt(format_args!("    {} %xmm1, {}, %xmm0, %xmm0", inst, tsrc));
        self.sse_store_dest(dest, "xmm0");
    }

    fn emit_sse_blendv_128_mnemonics(
        &mut self,
        dest: &Value,
        args: &[Operand],
        and: &str,
        andn: &str,
        or: &str,
    ) {
        self.emit_sse_blendv_128_mnemonics_granular(dest, args, and, andn, or, None);
    }

    fn emit_sse_blendv_128_mnemonics_granular(
        &mut self,
        dest: &Value,
        args: &[Operand],
        and: &str,
        andn: &str,
        or: &str,
        lane: Option<SseBlendvLane>,
    ) {
        // No leading flush: a deferred mask still held in %xmm0 must keep
        // its cache hit (the mask load below consumes it in place).  The
        // mask/true loads then commit or consume any other pending store,
        // so the false vector's memory source below is always fresh.
        self.state.invalidate_vec_peephole();
        if matches!((&args[0], &args[1]), (Operand::Value(a), Operand::Value(b)) if a == b) {
            self.sse_load_arg(&args[0], "xmm0");
            self.sse_store_dest(dest, "xmm0");
            return;
        }
        self.sse_load_arg(&args[2], "xmm1");
        // SA-10: the bitwise triple is a PER-BIT select, while the VEX path
        // this target would otherwise take (`vblendvps`/`vblendvpd`) -- and
        // the documented IR contract of `VecBlendvF32x4`/`VecBlendvF64x2` --
        // is a PER-LANE select keyed on each lane's SIGN BIT.  The two agree
        // only when every mask lane is all-ones or all-zeros, i.e. when the
        // mask came from a compare.  An arbitrary mask does not: the public
        // `_mm_blendv_ps` hands the caller's mask straight to this IR op, so
        // a mask lane of 0x0000_0001 selected `true` per-bit on an
        // SSE2/SSE4.1-without-AVX target but `false` on an AVX2 target --
        // same source, same flags, different answer.  Broadcast each lane's
        // sign bit across the lane first: `psrad $31` replicates a dword's
        // bit 31 over its 32 bits; for qword lanes a second `pshufd $0xF5`
        // replicates the HIGH dword over the pair, because a qword's sign bit
        // is bit 63 (== bit 31 of the high dword).  Cost is 1-2 instructions
        // on a target that has no one-instruction lane select at all, and
        // zero on AVX2 (the VEX path returns before this helper runs), so
        // the fast path is untouched.
        if lane.is_some() {
            // One `psrad` serves both widths: it replicates each DWORD's own
            // sign over that dword, which is already the whole lane for a
            // dword mask.
            self.state.emit("    psrad $31, %xmm1");
            if lane == Some(SseBlendvLane::Qword) {
                // [s0,s0,s1,s1] -> [s1,s1,s1,s1]: a qword's sign bit is bit
                // 63, i.e. bit 31 of its HIGH dword, so replicate dword 1
                // over dwords 0-1 and dword 3 over dwords 2-3.
                self.state.emit("    pshufd $0xF5, %xmm1, %xmm1");
            }
        }
        self.sse_load_arg(&args[1], "xmm0");
        self.state
            .emit_fmt(format_args!("    {} %xmm1, %xmm0", and));
        let fsrc = match self.vec_home_128(&args[0]) {
            Some(reg) => reg,
            None => self.vec_mem_source_after_flush(&args[0], andn),
        };
        self.state
            .emit_fmt(format_args!("    {} {}, %xmm1", andn, fsrc));
        self.state.emit_fmt(format_args!("    {} %xmm1, %xmm0", or));
        self.sse_store_dest(dest, "xmm0");
    }

    /// Emit one fused AVX reduction step directly from two memory streams:
    /// `dest = acc + load(a_base+a_off) * load(b_base+b_off)`.
    ///
    /// Keeping one multiplicand in YMM0 and folding the other into FMA avoids
    /// the old load-A stack home that had to be flushed before load B. The
    /// vectorizer only creates this intrinsic under a fast-contraction contract.
    pub(super) fn emit_avx_reduction_fma(
        &mut self,
        dest: &Value,
        args: &[Operand],
        mnemonic: &str,
    ) {
        assert!(
            args.len() >= 5,
            "{} expects accumulator plus two base/offset pairs",
            mnemonic
        );
        // Optional trailing constant displacements (vec_interleave):
        // args[5] folds into the A-stream memory operand, args[6] into the
        // B-stream one (`vfmadd231pd 32(%rsi,%rax), %ymm1, %ymm5`).  Absent
        // for the plain 5-arg vectorizer form.
        let a_disp = Self::vec_disp_arg(args, 5);
        let b_disp = Self::vec_disp_arg(args, 6);

        let assigned = self
            .reg_assignments
            .get(&dest.0)
            .copied()
            .filter(|r| is_xmm_reg(*r));
        // Fallback scratch MUST come from the reserved pair (ymm0/ymm1):
        // ymm2 is PhysReg(20), the FIRST allocatable SIMD register — using it
        // as scratch clobbers whichever live value the allocator parked
        // there whenever this dest itself missed allocation. ymm0 carries
        // the A-stream load below, so the accumulator staging uses ymm1.
        let target = assigned.map(phys_reg_name_256).unwrap_or("ymm1");
        let acc_same = match (&args[0], assigned) {
            (Operand::Value(acc), Some(reg)) => {
                self.reg_assignments.get(&acc.0).is_some_and(|r| *r == reg)
            }
            _ => false,
        };
        if !acc_same {
            self.avx_load_arg_to(&args[0], target);
        }

        let a_mem = self.vec_mem_operand(&args[1], &args[2], a_disp);
        self.state
            .emit_fmt(format_args!("    vmovdqu {}, %ymm0", a_mem));
        let b_mem = self.vec_mem_operand(&args[3], &args[4], b_disp);
        self.state.emit_fmt(format_args!(
            "    {} {}, %ymm0, %{}",
            mnemonic, b_mem, target
        ));

        self.state.vector_values.insert(dest.0);
        if let Some(reg) = assigned {
            let name = phys_reg_name_256(reg);
            self.state.vec_claim_live_reg(dest.0, name);
            self.state.vec_last_store_val = Some(dest.0);
            self.state.vec_last_store_reg = true;
            self.state.vec_last_store_reg_name = Some(name);
        } else {
            // target is the reserved ymm1 here (assigned==None).
            self.state
                .emit_fmt(format_args!("    vmovdqa %{}, %ymm0", target));
            self.avx_store_dest(dest);
        }
    }

    /// Emit AVX binary 256-bit op: load ymm0 from arg0 ptr, ymm1 from arg1 ptr,
    /// apply the given AVX instruction, store result ymm0 to dest_ptr.
    pub(super) fn emit_avx_binary_256(
        &mut self,
        dest_ptr: &Value,
        args: &[Operand],
        avx_inst: &str,
        commutative: bool,
    ) {
        // A lane constant in the src2 position (the SIMD lowering's
        // `v + 3`, `v & 0xff`, ...): a tiled `.rodata` r/m operand, no
        // broadcast sequence.  Width from the constant's own type.
        if let Some(lane_bytes) = Self::int_lane_const_bytes(args.get(1)) {
            if self.try_emit_bitwise_lane_const(dest_ptr, args, lane_bytes, true, avx_inst) {
                return;
            }
        }
        let folded = self
            .state
            .pending_vec_memfold
            .as_ref()
            .map(|pf| pf.val)
            .filter(|pv| {
                args.iter()
                    .any(|a| matches!(a, Operand::Value(v) if v.0 == *pv))
            });
        self.emit_avx_binary_256_inner(dest_ptr, args, avx_inst, commutative);
        // VLFOLD: every path of the consumer either used the memory operand
        // or materialised the load; the elided value is consumed now.
        if folded.is_some() {
            self.state.pending_vec_memfold = None;
        }
    }

    /// Emit a register-only 256-bit operation when every value has a YMM home.
    /// Pending memory folds must already have been consumed or materialized.
    fn try_emit_avx_256_all_homed(
        &mut self,
        dest_ptr: &Value,
        args: &[Operand],
        avx_inst: &str,
    ) -> bool {
        if let (Operand::Value(a0), Operand::Value(a1)) = (&args[0], &args[1]) {
            if let (Some(&r0), Some(&r1)) = (
                self.reg_assignments.get(&a0.0),
                self.reg_assignments.get(&a1.0),
            ) {
                if let Some(&rd) = self.reg_assignments.get(&dest_ptr.0) {
                    if is_xmm_reg(r0) && is_xmm_reg(r1) && is_xmm_reg(rd) {
                        let n0 = phys_reg_name_256(r0);
                        let n1 = phys_reg_name_256(r1);
                        let nd = phys_reg_name_256(rd);
                        self.state
                            .emit_fmt(format_args!("    {} %{}, %{}, %{}", avx_inst, n1, n0, nd));
                        self.state.vec_claim_live_reg(dest_ptr.0, nd);
                        self.state.vec_last_store_val = Some(dest_ptr.0);
                        self.state.vec_last_store_reg = true;
                        self.state.vec_last_store_reg_name = Some(nd);
                        self.state.reg_cache.invalidate_acc();
                        return true;
                    }
                }
            }
        }

        false
    }

    /// Consume -- or, failing that, materialise -- a pending 256-bit memory
    /// fold for this operation.
    ///
    /// Returns `true` when the instruction has been emitted and the caller must
    /// return immediately; `false` when the fold does not name one of this op's
    /// operands, or was materialised, so the ordinary paths should run.
    fn try_emit_avx_256_memfold(
        &mut self,
        dest_ptr: &Value,
        args: &[Operand],
        avx_inst: &str,
        commutative: bool,
    ) -> bool {
        // VLFOLD register forms. `acc' = op(acc, load)` with acc/acc' in one
        // YMM family becomes the single ICX reduction instruction
        // `op mem, %ymmA, %ymmA`; a homed non-accumulator source (map
        // broadcast invariant) gives `op mem, %ymmS, %ymmD` for a homed
        // destination or `op mem, %ymmS, %ymm0` + home store otherwise —
        // never a per-iteration `vmovdqa %ymmS, %ymm1` copy. WIDTH-MATCHED:
        // only a 32-byte fold belongs to this 256-bit family.
        //
        // RESOLUTION IS MANDATORY: when a width-matched fold names one of
        // this op's operands (guaranteed by the emit_intrinsic_impl safety
        // net — a non-consuming op materialises it first), this branch must
        // either CONSUME the fold or MATERIALISE it. Falling through with
        // the fold still pending lets every later fast path read the
        // elided value's RA-reserved register, which the elided load never
        // wrote (the v6 clamp miscompile: the map-kernel path read %ymm3
        // directly). The register source is therefore resolved in THREE
        // ways, in order: the other operand's RA home, the scratch
        // register holding its DEFERRED store (the clamp shape: the zero
        // splat deferred in %ymm0, consumed in place), or — failing both —
        // a materialisation of the fold so the ordinary paths reload it.
        if let Some(pf) = self.state.pending_vec_memfold.clone() {
            if pf.width == 32 {
                let pv = pf.val;
                if let (Operand::Value(x), Operand::Value(y)) = (&args[0], &args[1]) {
                    let other = if y.0 == pv {
                        Some(x)
                    } else if x.0 == pv && commutative {
                        Some(y)
                    } else {
                        None
                    };
                    // The deferred-scratch register holding `other`, if its
                    // single-use store is still pending (256-bit values only:
                    // a 128-bit-named register would splice an illegal
                    // mixed-width operand into this YMM instruction).
                    let held: Option<&'static str> = other.and_then(|o| {
                        self.state
                            .pending_vec_store
                            .filter(|(p, _, wide)| *p == o.0 && *wide)
                            .map(|(_, r, _)| r)
                    });
                    let other_reg = other
                        .and_then(|o| self.reg_assignments.get(&o.0).copied())
                        .filter(|r| is_xmm_reg(*r));
                    let src: Option<String> = other_reg
                        .map(|oreg| phys_reg_name_256(oreg).to_string())
                        .or_else(|| held.map(|h| h.to_string()));
                    if let Some(src) = src {
                        // A deferred `other` is consumed here: its pending
                        // store never fires (pure win, exactly like the
                        // register-cache consumers).
                        if held.is_some() {
                            self.state.pending_vec_store = None;
                        }
                        let dest_home = self
                            .reg_assignments
                            .get(&dest_ptr.0)
                            .copied()
                            .filter(|r| is_xmm_reg(*r));
                        if let Some(dest_reg) = dest_home {
                            let dst = phys_reg_name_256(dest_reg);
                            self.state.emit_fmt(format_args!(
                                "    {} {}, %{}, %{}",
                                avx_inst, pf.mem, src, dst
                            ));
                            self.state.vec_claim_live_reg(dest_ptr.0, dst);
                            self.state.vec_last_store_val = Some(dest_ptr.0);
                            self.state.vec_last_store_reg = true;
                            self.state.vec_last_store_reg_name = Some(dst);
                            self.state.reg_cache.invalidate_acc();
                        } else {
                            // The destination takes the scratch: any OTHER
                            // def's deferred store in %ymm0 must be committed
                            // first (a held-`other` was already consumed
                            // above, so this flush can only be for a
                            // different value).
                            self.flush_pending_vec_store_impl();
                            self.state.emit_fmt(format_args!(
                                "    {} {}, %{}, %ymm0",
                                avx_inst, pf.mem, src
                            ));
                            self.state.vec_last_store_reg = false;
                            self.avx_store_dest(dest_ptr);
                        }
                        self.state.pending_vec_memfold = None;
                        return true;
                    }
                    // No register source for the other operand (slot-homed
                    // splat, foreign-width... ): the fold cannot be consumed
                    // here. MATERIALISE it — never fall through with the
                    // elided value's reserved register still readable by the
                    // fast paths below.
                    if other.is_some() || x.0 == pv || y.0 == pv {
                        self.materialize_pending_memfold();
                    }
                }
            }
        }
        false
    }

    fn emit_avx_binary_256_inner(
        &mut self,
        dest_ptr: &Value,
        args: &[Operand],
        avx_inst: &str,
        commutative: bool,
    ) {
        if self.try_emit_avx_256_memfold(dest_ptr, args, avx_inst, commutative) {
            return;
        }

        // In AT&T VEX syntax only the first textual source may be memory.
        // Preserve operand order for non-commutative operations.
        //
        // A value still provably in a register (last-stored/deferred) must NOT
        // be folded as a memory operand — its slot contents may be stale under
        // the deferred-store optimization. The loaders route those through
        // the register cache instead. This also removes the old slot-only
        // reuse check, which could fire across coalesced slots holding
        // DIFFERENT values (latent miscompile class).
        assert!(
            args.len() >= 2,
            "emit_avx_binary_256: malformed intrinsic {} ({} args)",
            avx_inst,
            args.len()
        );

        // Direct loop-accumulator update. The allocator coalesces args[0], the
        // backedge result, and dest into one YMM family. args[1] is commonly a
        // deferred load/product still in ymm0, so the three-operand VEX form
        // can update the accumulator without any register-renaming moves.
        if let Some(&dest_reg) = self.reg_assignments.get(&dest_ptr.0) {
            if is_xmm_reg(dest_reg) {
                if let (Operand::Value(acc), Operand::Value(fresh)) = (&args[0], &args[1]) {
                    let acc_same = self
                        .reg_assignments
                        .get(&acc.0)
                        .is_some_and(|r| *r == dest_reg);
                    let fresh_held = self.state.vec_last_store_reg
                        && self.state.vec_last_store_val == Some(fresh.0);
                    if acc_same && fresh_held {
                        let held = self.state.vec_last_store_reg_name.unwrap_or("ymm0");
                        let target = phys_reg_name_256(dest_reg);
                        self.state.emit_fmt(format_args!(
                            "    {} %{}, %{}, %{}",
                            avx_inst, held, target, target
                        ));
                        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(fresh.0) {
                            self.state.pending_vec_store = None;
                        }
                        self.state.vec_claim_live_reg(dest_ptr.0, target);
                        self.state.vec_last_store_val = Some(dest_ptr.0);
                        self.state.vec_last_store_reg = true;
                        self.state.vec_last_store_reg_name = Some(target);
                        return;
                    }
                }
            }
        }

        // All three values have YMM homes: avoid scratch staging entirely.
        if self.try_emit_avx_256_all_homed(dest_ptr, args, avx_inst) {
            return;
        }

        // Map kernels keep loop-invariant broadcasts in assigned YMM families
        // and stream the current element value through %ymm0.  Use that family
        // directly as the VEX source instead of copying it through %ymm1 on
        // every iteration.
        if let (Operand::Value(current), Operand::Value(invariant)) = (&args[0], &args[1]) {
            let current_held = self.state.vec_last_store_reg
                && self.state.vec_last_store_val == Some(current.0)
                && self.state.vec_last_store_reg_name == Some("ymm0");
            if current_held {
                if let Some(&reg) = self.reg_assignments.get(&invariant.0) {
                    if is_xmm_reg(reg) {
                        let dst = self.ymm_target(dest_ptr, "ymm0");
                        self.state.emit_fmt(format_args!(
                            "    {} %{}, %ymm0, %{}",
                            avx_inst,
                            phys_reg_name_256(reg),
                            dst
                        ));
                        if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(current.0) {
                            self.state.pending_vec_store = None;
                        }
                        self.state.vec_last_store_reg = false;
                        self.avx_store_dest_from(dest_ptr, dst);
                        return;
                    }
                }
            }
        }

        let mem_of = |this: &Self, arg: &Operand| -> Option<VecArgSrc> {
            if let Some(mem) = this.memfold_operand(arg) {
                return Some(VecArgSrc::Mem(mem));
            }
            match arg {
                Operand::Value(v) => {
                    // REGISTER FIRST: a whole-register store proved this home's
                    // contents resident in an allocator-owned YMM register, so
                    // take it as a REGISTER source.
                    //
                    // This must be tested BEFORE `vec_arg_register_held` below,
                    // which answers a different question -- "may this value's
                    // slot be stale" -- about the home's own SSA value, not
                    // about the contents the home holds.
                    //
                    // Width-exact: `vec_home_reg_256` only ever yields "ymmN"
                    // names recorded by 32-byte stores, so all 32 bytes the
                    // instruction will read are present in the register.
                    if this.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                        return None;
                    }
                    if let Some(reg) = this.ymm_assigned(v.0) {
                        return Some(VecArgSrc::Reg(reg));
                    }
                    if let Some(reg) = this.state.vec_home_reg_256(v.0) {
                        return Some(VecArgSrc::Reg(reg));
                    }
                    // A register-held value has a possibly-unwritten slot. The
                    // three-record test is shared with `vec_arg_mem`, evaluated
                    // WITHOUT mutating the deferred state: the branches below
                    // decide for themselves whether this consumer takes it.
                    if this.vec_arg_register_held(v.0)
                        || this.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0)
                    {
                        return None;
                    }
                    this.value_ptr_mem_operand(v.0).map(VecArgSrc::Mem)
                }
                _ => None,
            }
        };
        // Commutative fast path: args[1] is the last-stored/deferred value
        // (still in %ymm0) and args[0] is a foldable memory operand. Then
        // `op m0, %ymm0, %ymm0` computes dst = ymm0 op m0 with no register
        // rename (saves one vmovdqa per reduction iteration). The deferred
        // value flows into dst through %ymm0, so its pending slot store is
        // void — exactly the same consumption contract as avx_load_arg_to.
        if commutative
            && self.state.vec_last_store_reg_name == Some("ymm0")
            && matches!(&args[1], Operand::Value(v)
                if self.state.vec_last_store_reg && self.state.vec_last_store_val == Some(v.0))
        {
            if let Some(m0) = mem_of(self, &args[0]) {
                self.state
                    .emit_fmt(format_args!("    {} {}, %ymm0, %ymm0", avx_inst, m0));
                if let Operand::Value(v) = &args[1] {
                    if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                        self.state.pending_vec_store = None;
                    }
                }
                self.state.vec_last_store_reg = false;
                self.avx_store_dest(dest_ptr);
                return;
            }
        }
        // If args[1] is still provably in %ymm0 (last-stored / deferred), load
        // it FIRST into %ymm1 so args[0]'s load into %ymm0 cannot clobber it
        // (sound deferred-store for `r = op(x, fresh_result)` in the AVX path).
        if matches!(&args[1], Operand::Value(v)
            if self.state.vec_last_store_reg && self.state.vec_last_store_val == Some(v.0))
        {
            self.avx_load_arg_to(&args[1], "ymm1");
            self.avx_load_arg(&args[0]);
            self.state
                .emit_fmt(format_args!("    {} %ymm1, %ymm0, %ymm0", avx_inst));
            self.state.vec_last_store_reg = false;
            self.avx_store_dest(dest_ptr);
            return;
        }
        let m0 = mem_of(self, &args[0]);
        let m1 = mem_of(self, &args[1]);
        match (m0, m1) {
            (Some(_m0), Some(m1)) => {
                self.avx_load_arg(&args[0]);
                self.state
                    .emit_fmt(format_args!("    {} {}, %ymm0, %ymm0", avx_inst, m1));
                self.state.vec_last_store_reg = false;
            }
            (Some(m0), None) if commutative => {
                // A REGISTER-HOMED args[1] (the Adler epic's zero/weight
                // tables, map kernels' clamp bounds) is the VEX.vvvv
                // source DIRECTLY — the home is read-only here, so no
                // `%ymm1` staging copy is needed (`vpsadbw m, %ymm6, %ymm0`
                // instead of `vmovdqa %ymm6, %ymm1` + `vpsadbw m, %ymm1,
                // %ymm0`: one instruction off every iteration).
                if let Operand::Value(v1) = &args[1] {
                    if let Some(r1) = self
                        .reg_assignments
                        .get(&v1.0)
                        .copied()
                        .filter(|r| is_xmm_reg(*r))
                    {
                        let n1 = phys_reg_name_256(r1);
                        self.state
                            .emit_fmt(format_args!("    {} {}, %{}, %ymm0", avx_inst, m0, n1));
                        self.state.vec_last_store_reg = false;
                        self.avx_store_dest(dest_ptr);
                        return;
                    }
                }
                self.avx_load_arg_to(&args[1], "ymm1");
                self.state
                    .emit_fmt(format_args!("    {} {}, %ymm1, %ymm0", avx_inst, m0));
                self.state.vec_last_store_reg = false;
            }
            (_, Some(m1)) => {
                self.avx_load_arg(&args[0]);
                self.state
                    .emit_fmt(format_args!("    {} {}, %ymm0, %ymm0", avx_inst, m1));
                self.state.vec_last_store_reg = false;
            }
            (_, None) => {
                self.avx_load_arg(&args[0]);
                self.avx_load_arg_to(&args[1], "ymm1");
                self.state
                    .emit_fmt(format_args!("    {} %ymm1, %ymm0, %ymm0", avx_inst));
                self.state.vec_last_store_reg = false;
            }
        }
        self.avx_store_dest(dest_ptr);
    }

    /// Four exact reciprocal/products as two SSE2 packets. The private
    /// 32-byte scratch holds denominators at 0..16; packet zero overwrites
    /// 16..32, then packet one may overwrite the now-dead denominators.
    /// No allocator-owned SIMD family is scratch, even with homes disabled.
    fn emit_strict_recip_sse2(&mut self, dest: Option<&Value>, args: &[Operand], packed: bool) {
        let base = if packed { 2 } else { 5 };
        let scratch = &args[base + 2];
        let scratch_mem = |this: &mut Self, offset: i64| -> String {
            if let Operand::Value(v) = scratch {
                if let Some(crate::backend::state::SlotAddr::Direct(slot)) =
                    this.state.resolve_slot_addr(v.0)
                {
                    return this.slot_ref(slot.0 + offset);
                }
            }
            this.operand_to_reg(scratch, "rax");
            format!("{}(%rax)", offset)
        };
        let denominator_home = if packed {
            match &args[1] {
                Operand::Value(v) => self
                    .vec_operand_reg(v)
                    .filter(|r| r.starts_with("xmm") && *r != "xmm0" && *r != "xmm1"),
                _ => None,
            }
        } else {
            None
        };
        if packed && denominator_home.is_none() {
            self.sse_load_arg(&args[1], "xmm0");
            let mem = scratch_mem(self, 0);
            self.state
                .emit_fmt(format_args!("    movdqu %xmm0, {}", mem));
        } else if !packed {
            for (lane, denominator) in args[1..5].iter().enumerate() {
                self.operand_to_eax(denominator);
                // Address materialization may use rax: preserve the scalar
                // denominator in reserved SIMD scratch first.
                self.state.emit("    movd %eax, %xmm0");
                let mem = scratch_mem(self, lane as i64 * 4);
                self.state.emit_fmt(format_args!("    movd %xmm0, {}", mem));
            }
        }
        let one = self.lane_const_rip_operand(1.0f64.to_bits(), 8, 16);
        for packet in 0..2 {
            if let Some(home) = denominator_home {
                if packet == 0 {
                    self.state
                        .emit_fmt(format_args!("    cvtdq2pd %{}, %xmm0", home));
                } else {
                    self.state
                        .emit_fmt(format_args!("    pshufd $0xee, %{}, %xmm0", home));
                    self.state.emit("    cvtdq2pd %xmm0, %xmm0");
                }
            } else {
                let denominator = scratch_mem(self, packet * 8);
                self.state
                    .emit_fmt(format_args!("    cvtdq2pd {}, %xmm0", denominator));
            }
            self.state
                .emit_fmt(format_args!("    movupd {}, %xmm1", one));
            self.state.emit("    divpd %xmm0, %xmm1");
            let source = self.vec_mem_operand(&args[base], &args[base + 1], packet * 16);
            // Legacy arithmetic m128 operands require alignment. The user
            // source is only double-aligned: explicitly load it unaligned.
            self.state
                .emit_fmt(format_args!("    movupd {}, %xmm0", source));
            self.state.emit("    mulpd %xmm0, %xmm1");
            let product = scratch_mem(self, if packet == 0 { 16 } else { 0 });
            self.state
                .emit_fmt(format_args!("    movupd %xmm1, {}", product));
        }
        self.state.reg_cache.invalidate_acc();
        let home = dest.and_then(|d| self.dest_xmm_home_name(d));
        let accumulator = home.unwrap_or("xmm0");
        self.emit_fp_operand_to_xmm(&args[0], IrType::F64, accumulator);
        for offset in [16, 24, 0, 8] {
            let product = scratch_mem(self, offset);
            self.state
                .emit_fmt(format_args!("    addsd {}, %{}", product, accumulator));
        }
        // sse_load_arg may have recorded the now-consumed denominator in
        // scratch. Both scratch banks have since been overwritten.
        self.state.vec_evict_bank_except("xmm0", u32::MAX);
        self.state.vec_evict_bank_except("xmm1", u32::MAX);
        self.state.invalidate_vec_peephole();
        if home.is_none() {
            if let Some(d) = dest {
                self.store_xmm_to(d, "xmm0", IrType::F64);
            }
        }
    }

    /// Look up GEP decomposition for a value: returns (base_id, offset_id) if the
    /// value was produced by a GEP(base, offset) instruction with a variable offset.
    fn find_gep_base_offset(&self, val_id: u32) -> Option<(u32, u32)> {
        self.state.gep_base_offset.get(&val_id).copied()
    }
}

/// The closed 132→{213,231} family table (`fma_form_reencode`): every
/// mnemonic the map-FMA emitter can be dispatched with has both siblings,
/// and the re-encode preserves lane width and sign family exactly. A
/// mnemonic added to the dispatch tables without extending this match
/// fails the exhaustive test below (and the emitter's `unreachable!`).
#[cfg(test)]
mod fma_form_reencode_tests {
    use super::X86Codegen;

    #[test]
    fn every_family_mnemonic_has_both_siblings() {
        // (132, 213, 231) × {pd, ps} × {vfmadd, vfmsub, vfnmadd, vfnmsub}
        let families = ["vfmadd", "vfmsub", "vfnmadd", "vfnmsub"];
        let widths = ["pd", "ps"];
        for f in families {
            for w in widths {
                let m132 = format!("{f}132{w}");
                let m213 = format!("{f}213{w}");
                let m231 = format!("{f}231{w}");
                assert_eq!(
                    X86Codegen::fma_form_reencode(&m132, false),
                    m213,
                    "213 sibling of {m132}"
                );
                assert_eq!(
                    X86Codegen::fma_form_reencode(&m132, true),
                    m231,
                    "231 sibling of {m132}"
                );
            }
        }
    }

    #[test]
    fn non_132_inputs_are_rejected_not_passthrough() {
        // The whole point of the closed table: a mnemonic that is not a
        // 132-family spelling must fail loudly (in tests) rather than
        // silently round-trip (the `str::replace` behaviour). Both the
        // already-re-encoded forms and foreign mnemonics are rejected.
        let bad = [
            "vfmadd213pd",
            "vfmadd231ps",
            "vpaddd",
            "vmovupd",
            "vfmadd132sd",
            "",
        ];
        for m in bad {
            let r213 = std::panic::catch_unwind(|| X86Codegen::fma_form_reencode(m, false));
            let r231 = std::panic::catch_unwind(|| X86Codegen::fma_form_reencode(m, true));
            assert!(r213.is_err(), "{m} must not re-encode to 213");
            assert!(r231.is_err(), "{m} must not re-encode to 231");
        }
    }
}

#[cfg(test)]
mod vector_address_contract_tests {
    use super::*;

    #[test]
    fn strided_load_reads_only_four_dwords() {
        let mut cg = X86Codegen::new();
        cg.reg_assignments.insert(0, super::super::machinst::R12);
        cg.reg_assignments.insert(1, super::super::machinst::R13);
        cg.reg_assignments.insert(2, PhysReg(24)); // xmm6 / ymm6
        cg.emit_intrinsic_impl(
            &Some(Value(2)),
            &IntrinsicOp::VecLoadStrided2I32x8,
            &None,
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Const(IrConst::I64(32)),
            ],
        );
        let out = &cg.state.out.buf;
        for inst in [
            "leaq 32(%r12,%r13), %rax",
            "vmovd (%rax), %xmm0",
            "vpinsrd $2, 8(%rax), %xmm0, %xmm0",
            "vmovd 16(%rax), %xmm1",
            "vpinsrd $2, 24(%rax), %xmm1, %xmm1",
            "vinserti128 $1, %xmm1, %ymm0, %ymm0",
            "vmovdqa %ymm0, %ymm6",
        ] {
            assert!(out.contains(inst), "missing {inst}: {out}");
        }
        assert!(!out.contains("vmovdqu"), "{out}");
    }

    /// The emitted instruction lines, without comments or directives.
    fn strided_gather_lines(dest: Option<Value>, home: Option<PhysReg>) -> Vec<String> {
        let mut cg = X86Codegen::new();
        cg.reg_assignments.insert(0, super::super::machinst::R12);
        cg.reg_assignments.insert(1, super::super::machinst::R13);
        if let Some(home) = home {
            cg.reg_assignments.insert(2, home);
        }
        cg.emit_intrinsic_impl(
            &dest,
            &IntrinsicOp::VecLoadStrided2I32x4,
            &None,
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Const(IrConst::I64(16)),
            ],
        );
        cg.state
            .out
            .buf
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with('.'))
            .map(str::to_owned)
            .collect()
    }

    /// Every memory operand is one of the four scalar elements' own dwords.
    fn assert_only_exact_element_reads(lines: &[String]) {
        let reads: Vec<&str> = lines
            .iter()
            .filter(|l| l.contains("(%rax)"))
            .map(String::as_str)
            .collect();
        assert_eq!(
            reads
                .iter()
                .map(|l| l.split(',').next().unwrap_or(""))
                .collect::<Vec<_>>(),
            [
                "movd (%rax)",
                "movd 8(%rax)",
                "movd 16(%rax)",
                "movd 24(%rax)"
            ],
            "{lines:?}"
        );
    }

    #[test]
    fn strided_load_sse2_gathers_four_exact_dwords() {
        let lines = strided_gather_lines(Some(Value(2)), Some(PhysReg(24))); // xmm6
        assert_eq!(
            lines,
            [
                "leaq 16(%r12,%r13), %rax",
                "movd (%rax), %xmm6",
                "movd 8(%rax), %xmm1",
                "punpckldq %xmm1, %xmm6",
                "movd 16(%rax), %xmm0",
                "movd 24(%rax), %xmm1",
                "punpckldq %xmm1, %xmm0",
                "punpcklqdq %xmm0, %xmm6",
            ]
        );
        assert_only_exact_element_reads(&lines);
    }

    /// Without an XMM home the result is built in xmm0 with xmm1 as the only
    /// scratch; the lane placement must still be `[e0, e8, e16, e24]`.
    #[test]
    fn strided_load_sse2_gather_without_home_uses_one_scratch() {
        let lines = strided_gather_lines(None, None);
        assert_eq!(
            lines,
            [
                "leaq 16(%r12,%r13), %rax",
                "movd (%rax), %xmm0",
                "movd 8(%rax), %xmm1",
                "punpckldq %xmm1, %xmm0",
                "movd 16(%rax), %xmm1",
                "pslldq $8, %xmm1",
                "por %xmm1, %xmm0",
                "movd 24(%rax), %xmm1",
                "pslldq $12, %xmm1",
                "por %xmm1, %xmm0",
            ]
        );
        assert_only_exact_element_reads(&lines);
    }

    #[test]
    fn strided_load_sse2_compacts_two_proven_wide_halves() {
        let mut cg = X86Codegen::new();
        cg.reg_assignments.insert(0, super::super::machinst::R12);
        cg.reg_assignments.insert(1, super::super::machinst::R13);
        cg.reg_assignments.insert(2, PhysReg(24)); // xmm6
        cg.emit_intrinsic_impl(
            &Some(Value(2)),
            &IntrinsicOp::VecLoadStrided2CompactI32x4,
            &None,
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Const(IrConst::I64(32)),
            ],
        );
        let out = &cg.state.out.buf;
        for inst in [
            "leaq 32(%r12,%r13), %rax",
            "movdqu (%rax), %xmm6",
            "movdqu 16(%rax), %xmm1",
            "shufps $0x88, %xmm1, %xmm6",
        ] {
            assert!(out.contains(inst), "missing {inst}: {out}");
        }
        assert!(!out.contains("movd "), "{out}");
        assert!(!out.contains("movdqa %xmm0, %xmm6"), "{out}");
    }

    #[test]
    fn unfused_packed_update_keeps_two_roundings_and_hoisted_factor() {
        for disp in [0, 32, 96, i64::from(i32::MAX) + 1, i64::MIN] {
            let mut cg = X86Codegen::new();
            for (id, reg) in [
                (0, super::super::machinst::R12),
                (1, super::super::machinst::R13),
                (2, super::super::machinst::R14),
            ] {
                cg.reg_assignments.insert(id, reg);
            }
            cg.emit_intrinsic_impl(
                &None,
                &IntrinsicOp::MulAddF64x4HoistedSIB,
                &None,
                &[
                    Operand::Value(Value(0)),
                    Operand::Value(Value(1)),
                    Operand::Value(Value(2)),
                    Operand::Const(IrConst::I64(disp)),
                ],
            );
            let out = &cg.state.out.buf;
            assert_eq!(out.matches("vmulpd").count(), 1, "{out}");
            assert_eq!(out.matches("vaddpd").count(), 1, "{out}");
            assert!(!out.contains("vfmadd"), "{out}");
            assert!(out.contains("vaddpd %ymm2, %ymm0, %ymm0"), "{out}");
            assert!(
                !out.lines().any(|line| line.trim_end().ends_with(", %ymm1")),
                "broadcast must survive: {out}"
            );
            assert!(
                !out.contains(", %r12") && !out.contains(", %r13") && !out.contains(", %r14"),
                "{out}"
            );
        }
    }

    #[test]
    fn masked_sum_constant_guards_fold_a_rodata_splat_into_the_compare() {
        use super::super::machinst::{R12, R13, RBX};
        for (op, reg, total) in [
            (IntrinsicOp::VecWidenMaskedAddI32x4ToI64x4, "xmm", 16u8),
            (IntrinsicOp::VecMaskedAddI32x8, "ymm", 32u8),
        ] {
            for guard in [
                Operand::Const(IrConst::I32(0)),
                Operand::Const(IrConst::I32(1000)),
                Operand::Const(IrConst::I32(-5)),
                Operand::Value(Value(3)),
            ] {
                let mut cg = X86Codegen::new();
                cg.reg_assignments.insert(1, R12);
                cg.reg_assignments.insert(2, R13);
                cg.reg_assignments.insert(3, RBX);
                cg.emit_intrinsic_impl(
                    &None,
                    &op,
                    &None,
                    &[
                        Operand::Value(Value(0)),
                        Operand::Value(Value(1)),
                        Operand::Value(Value(2)),
                        guard.clone(),
                    ],
                );
                let out = &cg.state.out.buf;
                let broadcast = out.contains("vmovd %eax, %xmm1");
                match &guard {
                    Operand::Const(IrConst::I32(0)) => {
                        // `(a > 0) & a == max(a, 0)`: one vpmaxsd against a
                        // folded zero, no per-iteration zero idiom.
                        let zero = cg
                            .lane_const_labels
                            .get(&(0, 4, total))
                            .expect("zero splat");
                        assert!(
                            out.contains(&format!("vpmaxsd {zero}(%rip), %{reg}0, %{reg}0")),
                            "{out}"
                        );
                        assert!(
                            !broadcast
                                && !out.contains("vpxor")
                                && !out.contains("vpcmpgtd")
                                && !out.contains("vpand"),
                            "{out}"
                        );
                    }
                    Operand::Const(IrConst::I32(k)) => {
                        let label = cg
                            .lane_const_labels
                            .get(&(u64::from(*k as u32), 4, total))
                            .unwrap_or_else(|| panic!("no splat for {k}: {out}"));
                        assert!(
                            out.contains(&format!("vpcmpgtd {label}(%rip), %{reg}0, %{reg}1")),
                            "{out}"
                        );
                        assert!(!broadcast && !out.contains("movl $"), "{out}");
                    }
                    _ => {
                        assert!(broadcast, "run-time guard keeps the broadcast: {out}");
                        assert!(cg.lane_const_labels.is_empty(), "{out}");
                    }
                }
            }
        }
    }

    /// Every 256-bit route into a YMM scratch writes the register at that
    /// width, and the text says so; only the width-exact 16-byte fold (a
    /// VEX.128 load) does not.  (A consumer loading its operands through
    /// `simd_load_arg_to`, e.g. `_mm256_testc_ps` from two folded loads, used
    /// to return with the upper state in use: the flag that stood for this
    /// was armed on the fold path only.)
    #[test]
    fn every_256_bit_load_route_writes_a_wide_register() {
        use crate::backend::state::PendingVecMemfold;
        let cases: [(&str, fn(&mut X86Codegen)); 4] = [
            ("home copy", |cg| {
                cg.reg_assignments.insert(0, PhysReg(23));
            }),
            ("slot reload", |cg| {
                cg.state.value_locations.insert(0, StackSlot(-64));
                cg.state.vector_values.insert(0);
            }),
            ("32-byte fold", |cg| {
                cg.state.pending_vec_memfold = Some(PendingVecMemfold {
                    val: 0,
                    mem: "(%rdi)".to_string(),
                    mnemonic: "vmovdqu",
                    width: 32,
                });
            }),
            ("16-byte fold", |cg| {
                cg.state.pending_vec_memfold = Some(PendingVecMemfold {
                    val: 0,
                    mem: "(%rdi)".to_string(),
                    mnemonic: "vmovdqu",
                    width: 16,
                });
            }),
        ];
        for (name, setup) in cases {
            let mut cg = X86Codegen::new();
            setup(&mut cg);
            cg.avx_load_arg_to(&Operand::Value(Value(0)), "ymm1");
            let out = cg.state.out.buf.clone();
            assert!(
                out.contains("%ymm1") || out.contains("%xmm1"),
                "{name}: {out}"
            );
            assert_eq!(
                crate::backend::x86_vzeroupper::writes_wide_register(&out),
                name != "16-byte fold",
                "{name}: {out}"
            );
        }
    }

    /// The SSE2 value-shaped steps fold into their 128-bit accumulator for
    /// EVERY home combination (the old I64x2 fold keyed on the accumulator's
    /// slot: a homed accumulator feeding a slot destination was dropped, a
    /// slot accumulator never wrote a homed destination, a constant
    /// accumulator emitted nothing), and every guard form lowers to legacy
    /// SSE with the right scratch.
    #[test]
    fn sse2_value_steps_fold_in_every_home_and_guard_form() {
        use super::super::machinst::RBX;
        let xmm = |n: u8| PhysReg(18 + n);
        let run = |op: IntrinsicOp,
                   acc: Operand,
                   guard: Operand,
                   homes: &[(u32, PhysReg)],
                   slots: &[u32],
                   sse41: bool,
                   splats: &[u32]| {
            let mut cg = X86Codegen::new();
            cg.isa.sse41 = sse41;
            cg.reg_assignments.insert(1, xmm(6));
            cg.reg_assignments.insert(3, RBX);
            for &(v, r) in homes {
                cg.reg_assignments.insert(v, r);
            }
            // Slot-homed operands here are vector SSA values: their slot
            // holds the vector itself (`resolve_slot_addr` -> Direct).
            for &v in slots {
                cg.state
                    .value_locations
                    .insert(v, StackSlot(-64 - 32 * v as i64));
                cg.state.vector_values.insert(v);
            }
            cg.masked_guard_splats.extend(splats.iter().copied());
            cg.emit_intrinsic_impl(
                &Some(Value(9)),
                &op,
                &None,
                &[acc, Operand::Value(Value(1)), guard],
            );
            let lines: Vec<String> = cg
                .state
                .out
                .buf
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect();
            lines
        };
        let v = |n| Operand::Value(Value(n));
        let k = |n| Operand::Const(IrConst::I32(n));
        let masked = IntrinsicOp::VecMaskedAddValueI32x4;
        // Guard + lane prologue shared by every fold case below (k = 1000).
        let has = |lines: &[String], want: &str| lines.iter().any(|l| l == want);
        let stores_xmm1 = |lines: &[String]| {
            lines
                .last()
                .is_some_and(|l| l.contains("%xmm1, ") && l.ends_with("(%rbp)"))
        };

        // acc and dest share one home: fold in place, no copy.
        let out = run(
            masked,
            v(0),
            k(1000),
            &[(0, xmm(5)), (9, xmm(5))],
            &[],
            false,
            &[],
        );
        assert_eq!(out[0], "movdqa %xmm6, %xmm0", "{out:?}");
        assert_eq!(out[1], "movdqa %xmm0, %xmm1", "{out:?}");
        assert!(
            out[2].starts_with("pcmpgtd .Lvc") && out[2].ends_with("(%rip), %xmm1"),
            "{out:?}"
        );
        assert_eq!(
            &out[3..],
            ["pand %xmm1, %xmm0", "paddd %xmm0, %xmm5"],
            "{out:?}"
        );
        // Distinct homes: one copy into the destination home.
        let out = run(
            masked,
            v(0),
            k(1000),
            &[(0, xmm(5)), (9, xmm(7))],
            &[],
            false,
            &[],
        );
        assert_eq!(
            &out[out.len() - 2..],
            ["movdqa %xmm5, %xmm7", "paddd %xmm0, %xmm7"],
            "{out:?}"
        );
        // Homed acc -> slot dest: the accumulator is NOT dropped.
        let out = run(masked, v(0), k(1000), &[(0, xmm(5))], &[9], false, &[]);
        assert!(
            has(&out, "movdqa %xmm5, %xmm1") && has(&out, "paddd %xmm0, %xmm1"),
            "{out:?}"
        );
        assert!(stores_xmm1(&out), "{out:?}");
        // Slot acc -> homed dest: the destination home IS written.
        let out = run(masked, v(0), k(1000), &[(9, xmm(7))], &[0], false, &[]);
        assert!(out.iter().any(|l| l.ends_with("(%rbp), %xmm1")), "{out:?}");
        assert_eq!(
            &out[out.len() - 2..],
            ["movdqa %xmm1, %xmm7", "paddd %xmm0, %xmm7"],
            "{out:?}"
        );
        // Slot acc -> slot dest.
        let out = run(masked, v(0), k(1000), &[], &[0, 9], false, &[]);
        assert!(
            has(&out, "paddd %xmm0, %xmm1") && stores_xmm1(&out),
            "{out:?}"
        );
        // Constant (zero) accumulator seeds from the lanes.
        let out = run(masked, k(0), k(1000), &[(9, xmm(7))], &[], false, &[]);
        assert_eq!(
            out.last().map(String::as_str),
            Some("movdqa %xmm0, %xmm7"),
            "{out:?}"
        );
        assert!(!out.iter().any(|l| l.starts_with("paddd")), "{out:?}");
        // The I64x2 widening sibling folds both halves with paddq.
        let out = run(
            IntrinsicOp::VecWidenMaskedAddValueI32x4ToI64x2,
            v(0),
            k(1000),
            &[(0, xmm(5))],
            &[9],
            false,
            &[],
        );
        assert!(
            has(&out, "movdqa %xmm5, %xmm1")
                && has(&out, "paddq %xmm2, %xmm1")
                && has(&out, "paddq %xmm0, %xmm1")
                && stores_xmm1(&out),
            "{out:?}"
        );

        let homes: &[(u32, PhysReg)] = &[(0, xmm(5)), (9, xmm(5))];
        // Zero guard: pmaxsd only with SSE4.1; SSE2 compares a rodata zero.
        let out = run(masked, v(0), k(0), homes, &[], true, &[]);
        assert!(
            out[1].starts_with("pmaxsd .Lvc") && out[1].ends_with("(%rip), %xmm0"),
            "{out:?}"
        );
        assert!(
            !out.iter()
                .any(|l| l.starts_with("pcmpgtd") || l.starts_with("pand")),
            "{out:?}"
        );
        let out = run(masked, v(0), k(0), homes, &[], false, &[]);
        assert!(
            !out.iter().any(|l| l.starts_with("pmaxsd")) && out[2].starts_with("pcmpgtd .Lvc"),
            "{out:?}"
        );
        // Scalar run-time guard: in-step re-splat through %xmm2.
        let out = run(masked, v(0), v(3), homes, &[], false, &[]);
        assert!(
            has(&out, "movd %eax, %xmm2") && has(&out, "pshufd $0, %xmm2, %xmm2"),
            "{out:?}"
        );
        assert!(has(&out, "pcmpgtd %xmm2, %xmm1"), "{out:?}");
        // Hoisted splat, homed: compare against the home, no re-splat.
        let mut splat_homes = homes.to_vec();
        splat_homes.push((4, xmm(8)));
        let out = run(masked, v(0), v(4), &splat_homes, &[], false, &[4]);
        assert!(has(&out, "pcmpgtd %xmm8, %xmm1"), "{out:?}");
        assert!(
            !out.iter()
                .any(|l| l.starts_with("movd ") || l.starts_with("pshufd")),
            "{out:?}"
        );
        // Hoisted splat, slot-homed: staged into %xmm2 (unaligned-safe).
        let out = run(masked, v(0), v(4), homes, &[4], false, &[4]);
        assert!(
            out.iter().any(|l| l.ends_with("(%rbp), %xmm2")) && has(&out, "pcmpgtd %xmm2, %xmm1"),
            "{out:?}"
        );
        assert!(
            !out.iter()
                .any(|l| l.starts_with("movd ") || l.starts_with("pshufd")),
            "{out:?}"
        );

        // AVX masked steps: a homed hoisted splat is the compare's second
        // source at the step's width — no per-step vmovd + broadcast.
        use super::super::machinst::{R12, R13};
        for (op, reg) in [
            (IntrinsicOp::VecMaskedAddI32x8, "ymm"),
            (IntrinsicOp::VecWidenMaskedAddI32x4ToI64x4, "xmm"),
        ] {
            let mut cg = X86Codegen::new();
            cg.reg_assignments.insert(1, R12);
            cg.reg_assignments.insert(2, R13);
            cg.reg_assignments.insert(4, xmm(8));
            cg.masked_guard_splats.insert(4);
            cg.emit_intrinsic_impl(&None, &op, &None, &[v(0), v(1), v(2), v(4)]);
            let out = &cg.state.out.buf;
            assert!(
                out.contains(&format!("vpcmpgtd %{reg}8, %{reg}0, %{reg}1")),
                "{out}"
            );
            assert!(
                !out.contains("vmovd ") && !out.contains("broadcast"),
                "{out}"
            );
        }

        // A homed ZERO splat folds the lane load into vpmaxsd (Clang 23's
        // two-instruction step); slot-homed, it is still the constant 0.
        let avx = |op: IntrinsicOp, homes: &[(u32, PhysReg)], slots: &[u32], zero: bool| {
            let mut cg = X86Codegen::new();
            cg.reg_assignments.insert(1, R12);
            cg.reg_assignments.insert(2, R13);
            for &(v, r) in homes {
                cg.reg_assignments.insert(v, r);
            }
            // Slot-homed operands here are vector SSA values: their slot
            // holds the vector itself (`resolve_slot_addr` -> Direct).
            for &v in slots {
                cg.state
                    .value_locations
                    .insert(v, StackSlot(-64 - 32 * v as i64));
                cg.state.vector_values.insert(v);
            }
            if zero {
                cg.masked_guard_splats.insert(4);
                cg.masked_guard_zero_splats.insert(4);
            }
            let guard = if zero { v(4) } else { k(1000) };
            cg.emit_intrinsic_impl(&Some(Value(9)), &op, &None, &[v(0), v(1), v(2), guard]);
            assert!(
                crate::backend::x86_vzeroupper::writes_wide_register(&cg.state.out.buf),
                "a 256-bit fold writes a wide register"
            );
            cg.state
                .out
                .buf
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect::<Vec<String>>()
        };
        let one_home: &[(u32, PhysReg)] = &[(0, xmm(5)), (9, xmm(5)), (4, xmm(8))];
        let out = avx(IntrinsicOp::VecMaskedAddI32x8, one_home, &[], true);
        assert_eq!(
            out,
            [
                "vpmaxsd (%r12,%r13), %ymm8, %ymm0",
                "vpaddd %ymm0, %ymm5, %ymm5"
            ],
            "{out:?}"
        );
        let out = avx(
            IntrinsicOp::VecWidenMaskedAddI32x4ToI64x4,
            one_home,
            &[],
            true,
        );
        assert_eq!(
            out,
            [
                "vpmaxsd (%r12,%r13), %xmm8, %xmm0",
                "vpmovsxdq %xmm0, %ymm0",
                "vpaddq %ymm0, %ymm5, %ymm5"
            ],
            "{out:?}"
        );
        let out = avx(
            IntrinsicOp::VecMaskedAddI32x8,
            &[(0, xmm(5)), (9, xmm(5))],
            &[4],
            true,
        );
        assert_eq!(out[0], "vmovdqu (%r12,%r13), %ymm0", "{out:?}");
        assert!(
            out[1].starts_with("vpmaxsd .Lvc") && out[1].ends_with("(%rip), %ymm0, %ymm0"),
            "{out:?}"
        );
        // The I32x8 fold covers every home combination: homed acc -> slot
        // dest keeps the accumulator (it used to double the lanes) ...
        let out = avx(IntrinsicOp::VecMaskedAddI32x8, &[(0, xmm(5))], &[9], false);
        assert!(
            out.iter().any(|l| l == "vpaddd %ymm0, %ymm5, %ymm0"),
            "{out:?}"
        );
        assert!(
            out.last()
                .is_some_and(|l| l.contains("%ymm0, ") && l.ends_with("(%rbp)")),
            "{out:?}"
        );
        assert!(
            !out.iter().any(|l| l == "vpaddd %ymm0, %ymm0, %ymm0"),
            "{out:?}"
        );
        // ... a slot acc writes the homed dest, distinct homes need no copy.
        let out = avx(IntrinsicOp::VecMaskedAddI32x8, &[(9, xmm(7))], &[0], false);
        assert!(out.iter().any(|l| l.ends_with("(%rbp), %ymm1")), "{out:?}");
        assert_eq!(
            out.last().map(String::as_str),
            Some("vpaddd %ymm0, %ymm1, %ymm7"),
            "{out:?}"
        );
        let out = avx(
            IntrinsicOp::VecMaskedAddI32x8,
            &[(0, xmm(5)), (9, xmm(7))],
            &[],
            false,
        );
        assert_eq!(
            out.last().map(String::as_str),
            Some("vpaddd %ymm0, %ymm5, %ymm7"),
            "{out:?}"
        );
        assert!(!out.iter().any(|l| l.starts_with("vmovdqa")), "{out:?}");
    }

    #[test]
    fn widening_steps_fold_into_an_i64x4_accumulator() {
        use super::super::machinst::{R12, R13};
        let ymm5 = PhysReg(23);
        let ymm6 = PhysReg(24);
        let run = |op: IntrinsicOp, args: &[Operand], homes: &[(u32, PhysReg)], slots: &[u32]| {
            let mut cg = X86Codegen::new();
            cg.reg_assignments.insert(1, R12);
            cg.reg_assignments.insert(2, R13);
            for &(v, r) in homes {
                cg.reg_assignments.insert(v, r);
            }
            // Slot-homed operands here are vector SSA values: their slot
            // holds the vector itself (`resolve_slot_addr` -> Direct).
            for &v in slots {
                cg.state
                    .value_locations
                    .insert(v, StackSlot(-64 - 32 * v as i64));
                cg.state.vector_values.insert(v);
            }
            cg.emit_intrinsic_impl(&Some(Value(9)), &op, &None, args);
            assert!(
                crate::backend::x86_vzeroupper::writes_wide_register(&cg.state.out.buf),
                "the accumulator is a YMM register"
            );
            cg.state.out.buf.clone()
        };
        let v = |n| Operand::Value(Value(n));
        let c = |n| Operand::Const(IrConst::I64(n));
        // Unmasked, accumulator web in one YMM home: two instructions.
        let out = run(
            IntrinsicOp::VecWidenAddI32x4ToI64x4,
            &[v(0), v(1), v(2)],
            &[(0, ymm5), (9, ymm5)],
            &[],
        );
        assert!(out.contains("vpmovsxdq (%r12,%r13), %ymm0"), "{out}");
        assert!(out.contains("vpaddq %ymm0, %ymm5, %ymm5"), "{out}");
        assert!(
            !out.contains("vpunpckhqdq") && !out.contains("vmovdqa"),
            "{out}"
        );
        // vec_interleave displacement (slot 3) folds into the load.
        let out = run(
            IntrinsicOp::VecWidenAddI32x4ToI64x4,
            &[v(0), v(1), v(2), c(48)],
            &[(0, ymm5), (9, ymm5)],
            &[],
        );
        assert!(out.contains("vpmovsxdq 48(%r12,%r13), %ymm0"), "{out}");
        // Masked: a 16-byte lane load, I32 guard, widen, one fold; the
        // displacement sits in slot 4 behind the guard rhs.
        let out = run(
            IntrinsicOp::VecWidenMaskedAddI32x4ToI64x4,
            &[v(0), v(1), v(2), Operand::Const(IrConst::I32(1000)), c(16)],
            &[(0, ymm5), (9, ymm5)],
            &[],
        );
        let lines: Vec<&str> = out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(lines.len(), 5, "{out}");
        assert!(lines[0] == "vmovdqu 16(%r12,%r13), %xmm0", "{out}");
        assert!(
            lines[1].starts_with("vpcmpgtd .Lvc") && lines[1].ends_with("(%rip), %xmm0, %xmm1"),
            "{out}"
        );
        assert_eq!(
            &lines[2..],
            [
                "vpand %xmm1, %xmm0, %xmm0",
                "vpmovsxdq %xmm0, %ymm0",
                "vpaddq %ymm0, %ymm5, %ymm5"
            ],
            "{out}"
        );
        // Mixed homes never drop the result: register acc -> slot dest ...
        let out = run(
            IntrinsicOp::VecWidenAddI32x4ToI64x4,
            &[v(0), v(1), v(2)],
            &[(0, ymm5)],
            &[9],
        );
        assert!(out.contains("vpaddq %ymm0, %ymm5, %ymm0"), "{out}");
        // The result is homed in its OWN slot, so the store must actually be
        // emitted — and it is `vmovdqu`, which imposes no alignment
        // requirement (its `dq` in the mnemonic means "unaligned dword/qword
        // pattern", not "aligned access"), so it is legal for a frame slot of
        // any alignment. The register-home copy path still spells `vmovdqa`.
        //
        // The spelling is pinned rather than incidental: the register-resident
        // reduction contract looks for exactly this store in its
        // spill-backed control leg (`vmovdqu %ymm0, disp(%rsp/%rbp)`).
        assert!(
            out.lines().any(|l| l.contains("vmovdqu %ymm0, ")),
            "dest must be stored: {out}"
        );
        // ... slot acc -> register dest (staged through ymm1, not a home) ...
        let out = run(
            IntrinsicOp::VecWidenAddI32x4ToI64x4,
            &[v(0), v(1), v(2)],
            &[(9, ymm6)],
            &[0],
        );
        assert!(
            out.contains(", %ymm1") && out.contains("vpaddq %ymm0, %ymm1, %ymm6"),
            "{out}"
        );
        // ... and slot -> slot.
        let out = run(
            IntrinsicOp::VecWidenAddI32x4ToI64x4,
            &[v(0), v(1), v(2)],
            &[],
            &[0, 9],
        );
        assert!(
            out.contains("vpaddq %ymm0, %ymm1, %ymm0") && out.contains("vmovdqu %ymm0, "),
            "{out}"
        );
    }

    #[test]
    fn constant_index_sum_must_fit_the_encoding_without_truncation() {
        let c = |v| Operand::Const(IrConst::I64(v));
        assert_eq!(X86Codegen::vec_constant_displacement(&c(8), -16), Some(-8));
        assert_eq!(
            X86Codegen::vec_constant_displacement(&c(1), i32::MAX as i64),
            None
        );
        assert_eq!(
            X86Codegen::vec_constant_displacement(&c(-1), i32::MIN as i64),
            None
        );
        assert_eq!(X86Codegen::vec_constant_displacement(&c(1), i64::MAX), None);
        assert_eq!(
            X86Codegen::vec_constant_displacement(&Operand::Const(IrConst::I128(1i128 << 80)), 0),
            None
        );
        assert_eq!(
            X86Codegen::vec_constant_displacement(&Operand::Value(Value(0)), 0),
            None
        );
    }

    #[test]
    fn deferred_vector_loads_refuse_unencodable_displacements() {
        for disp in [
            i64::MIN,
            i64::MAX,
            i64::from(i32::MIN) - 1,
            i64::from(i32::MAX) + 1,
            i64::from(i32::MIN),
            0,
            i64::from(i32::MAX),
        ] {
            let mut cg = X86Codegen::new();
            cg.reg_assignments.insert(0, super::super::machinst::R12);
            cg.reg_assignments.insert(1, super::super::machinst::R13);
            cg.state.vector_memfold_values.insert(2);
            let accepted = cg.try_elide_vec_load(
                &Some(Value(2)),
                &IntrinsicOp::VecLoadI32x8,
                &[
                    Operand::Value(Value(0)),
                    Operand::Value(Value(1)),
                    Operand::Const(IrConst::I64(disp)),
                ],
            );
            assert_eq!(accepted, i32::try_from(disp).is_ok());
            assert_eq!(cg.state.pending_vec_memfold.is_some(), accepted);
            assert!(
                cg.state.out.buf.is_empty(),
                "deferred addressing may not depend on scratch"
            );
        }
    }

    #[test]
    fn fma_three_operand_form_never_rebuilds_an_allocated_offset() {
        use crate::ir::reexports::{
            BasicBlock, BlockId, Instruction, IrBinOp, IrFunction, Terminator,
        };
        for ty in [IrType::I32, IrType::U32, IrType::I64, IrType::U64] {
            let mut f = IrFunction::new("offset".into(), IrType::Void, vec![], false);
            f.blocks.push(BasicBlock {
                label: BlockId(0),
                source_spans: vec![],
                source_inline_ids: Vec::new(),
                instructions: vec![Instruction::BinOp {
                    dest: Value(2),
                    op: IrBinOp::Add,
                    lhs: Operand::Value(Value(3)),
                    rhs: Operand::Const(IrConst::I64(32)),
                    ty,
                }],
                terminator: Terminator::Return(None),
            });
            let mut cg = X86Codegen::new();
            cg.set_current_function(&f);
            for (id, reg) in [
                (0, super::super::machinst::R12),
                (1, super::super::machinst::R13),
                (2, super::super::machinst::R14),
                (3, super::super::machinst::R15),
            ] {
                cg.reg_assignments.insert(id, reg);
            }
            cg.emit_intrinsic_impl(
                &None,
                &IntrinsicOp::FmaF64x4HoistedSIB,
                &None,
                &[
                    Operand::Value(Value(0)),
                    Operand::Value(Value(1)),
                    Operand::Value(Value(2)),
                ],
            );
            let out = &cg.state.out.buf;
            assert!(
                out.contains("(%r12,%r14)") && out.contains("(%r13,%r14)"),
                "{out}"
            );
            assert!(
                !out.contains("%r15"),
                "the Add's hidden input is no longer live: {out}"
            );
        }
    }

    #[test]
    fn large_fma_displacement_is_shared_without_clobbering_inputs() {
        for disp in [
            i64::MIN,
            i64::MAX,
            i64::from(i32::MIN) - 1,
            i64::from(i32::MAX) + 1,
        ] {
            for allocated in [false, true] {
                let mut cg = X86Codegen::new();
                if allocated {
                    for (id, reg) in [
                        (0, super::super::machinst::R12),
                        (1, super::super::machinst::R13),
                        (2, super::super::machinst::R14),
                    ] {
                        cg.reg_assignments.insert(id, reg);
                    }
                } else {
                    for id in 0..3 {
                        cg.state
                            .value_locations
                            .insert(id, StackSlot(-8 * (i64::from(id) + 1)));
                    }
                }
                cg.emit_intrinsic_impl(
                    &None,
                    &IntrinsicOp::FmaF64x4HoistedSIB,
                    &None,
                    &[
                        Operand::Value(Value(0)),
                        Operand::Value(Value(1)),
                        Operand::Value(Value(2)),
                        Operand::Const(IrConst::I64(disp)),
                    ],
                );
                let out = &cg.state.out.buf;
                assert_eq!(out.matches("movabsq").count(), 1, "{out}");
                assert_eq!(out.matches("leaq").count(), 1, "{out}");
                assert!(
                    out.contains(&format!("${disp},")) && !out.contains(&format!("{disp}(%")),
                    "{out}"
                );
                assert!(
                    !out.contains("addq")
                        && !out.contains(", %r12")
                        && !out.contains(", %r13")
                        && !out.contains(", %r14"),
                    "{out}"
                );
            }
        }
    }

    #[test]
    fn large_vector_displacements_use_flag_neutral_scratch_addressing() {
        for disp in [
            i64::MIN,
            i64::MAX,
            i64::from(i32::MIN) - 1,
            i64::from(i32::MAX) + 1,
        ] {
            // Allocated index, staged index (RCX), and no index. In every
            // case RCX must only be reused AFTER the effective base is read.
            for offset in [
                Operand::Value(Value(1)),
                Operand::Const(IrConst::I64(if disp < 0 { -7 } else { 7 })),
                Operand::Const(IrConst::I64(0)),
            ] {
                let mut cg = X86Codegen::new();
                cg.reg_assignments.insert(0, super::super::machinst::R12);
                cg.reg_assignments.insert(1, super::super::machinst::R13);
                let mem = cg.vec_mem_operand(&Operand::Value(Value(0)), &offset, disp);
                assert_eq!(mem, "(%rax,%rcx)");
                let out = &cg.state.out.buf;
                let lea = out.find("leaq ").expect("collapse base/index first");
                let imm = out.find(&format!("movabsq ${disp}, %rcx")).unwrap();
                assert!(lea < imm, "{out}");
                assert!(
                    !out.contains("addq") && !out.contains("push") && !out.contains("pop"),
                    "{out}"
                );
                assert!(
                    !out.contains(", %r12") && !out.contains(", %r13"),
                    "allocated homes must survive: {out}"
                );
            }
        }
    }

    #[test]
    fn encodable_vector_displacement_boundaries_need_no_staging() {
        for disp in [i32::MIN, -1, 0, 1, i32::MAX] {
            let mut cg = X86Codegen::new();
            cg.reg_assignments.insert(0, super::super::machinst::R12);
            cg.reg_assignments.insert(1, super::super::machinst::R13);
            let mem = cg.vec_mem_operand(
                &Operand::Value(Value(0)),
                &Operand::Value(Value(1)),
                i64::from(disp),
            );
            let prefix = if disp == 0 {
                String::new()
            } else {
                disp.to_string()
            };
            assert_eq!(mem, format!("{prefix}(%r12,%r13)"));
            assert!(
                cg.state.out.buf.is_empty(),
                "the common path must not gain instructions"
            );
        }
    }

    #[test]
    fn direct_object_slots_follow_frame_addressing_policy() {
        let mut cg = X86Codegen::new();
        cg.state.alloca_values.insert(0);
        cg.state.value_locations.insert(0, StackSlot(-64));
        let base = Operand::Value(Value(0));
        assert_eq!(
            cg.vec_direct_stack_operand(&base, 16).as_deref(),
            Some("-48(%rbp)")
        );
        cg.state.out.use_rsp_addressing = true;
        cg.state.out.rsp_frame_size = 128;
        assert_eq!(
            cg.vec_direct_stack_operand(&base, 16).as_deref(),
            Some("80(%rsp)")
        );
        assert_eq!(cg.vec_direct_stack_operand(&base, i64::MAX), None);
        cg.state.out.rsp_frame_size = i64::MAX;
        assert_eq!(cg.vec_direct_stack_operand(&base, 128), None);
    }

    #[test]
    fn payload_pointer_and_overaligned_slots_are_not_direct_objects() {
        let mut cg = X86Codegen::new();
        cg.state.value_locations.insert(0, StackSlot(-64));
        let base = Operand::Value(Value(0));
        assert_eq!(cg.vec_direct_stack_operand(&base, 16), None);
        cg.state.vector_values.insert(0);
        assert_eq!(cg.vec_direct_stack_operand(&base, 16), None);
        cg.state.alloca_values.insert(0);
        cg.state.alloca_alignments.insert(0, 32);
        assert_eq!(cg.vec_direct_stack_operand(&base, 16), None);
    }
}

#[cfg(test)]
mod strict_recip_sse2_tests {
    use super::*;

    fn setup() -> X86Codegen {
        let mut cg = X86Codegen::new();
        cg.avx2_enabled = false;
        cg.reg_assignments.insert(0, super::super::machinst::R12);
        cg.reg_assignments.insert(1, super::super::machinst::R13);
        cg.state.alloca_values.insert(9);
        cg.state.value_locations.insert(9, StackSlot(-64));
        cg
    }

    fn packed_args() -> Vec<Operand> {
        [4, 2, 0, 1, 9]
            .into_iter()
            .map(|v| Operand::Value(Value(v)))
            .collect()
    }

    #[test]
    fn sse2_reciprocal_home_aliases_keep_both_denominator_halves_before_the_sum() {
        for denominator in [20, 21, 32] {
            for destination in [denominator, 22, 33] {
                let mut cg = setup();
                cg.reg_assignments.insert(2, PhysReg(denominator));
                cg.reg_assignments.insert(3, PhysReg(destination));
                cg.reg_assignments.insert(4, PhysReg(23));
                cg.emit_strict_recip_sse2(Some(&Value(3)), &packed_args(), true);
                let text = &cg.state.out.buf;
                assert_eq!(text.matches("cvtdq2pd").count(), 2, "{text}");
                assert_eq!(text.matches("    divpd").count(), 2, "{text}");
                assert_eq!(text.matches("    mulpd").count(), 2, "{text}");
                assert_eq!(text.matches("    addsd").count(), 4, "{text}");
                assert!(text.find("pshufd $0xee").unwrap() < text.find("addsd").unwrap());
                assert!(!text.contains("%ymm") && !text.contains("%rdx"), "{text}");
                // Private scratch packet order is reversed, additions are not.
                let adds: Vec<_> = text.lines().filter(|l| l.contains("addsd")).collect();
                for (line, offset) in adds.iter().zip([-48, -40, -64, -56]) {
                    assert!(line.contains(&cg.slot_ref(offset)), "{text}");
                }
            }
        }
    }

    #[test]
    fn sse2_reciprocal_scalar_denominators_use_only_reserved_scratch() {
        let mut cg = setup();
        cg.state.value_locations.insert(4, StackSlot(-8));
        let mut args = vec![Operand::Value(Value(4))];
        args.extend(
            [0, -1, i32::MIN, i32::MAX]
                .into_iter()
                .map(|v| Operand::Const(IrConst::I32(v))),
        );
        args.extend([0, 1, 9].into_iter().map(|v| Operand::Value(Value(v))));
        cg.emit_strict_recip_sse2(None, &args, false);
        let text = &cg.state.out.buf;
        assert_eq!(text.matches("movd %xmm0,").count(), 4, "{text}");
        assert!(!text.contains("%rdx") && !text.contains("%ymm"), "{text}");
        assert_eq!(text.matches("    addsd").count(), 4, "{text}");
    }
}

fn emit_load_stack_guard_x86(cg: &mut X86Codegen, dest: &Option<Value>) {
    use crate::backend::stack_protector::EffectiveStackGuard;
    let guard = cg.state.stack_protector_guard.clone();
    match guard.as_ref() {
        Some(EffectiveStackGuard::Tls {
            reg,
            offset,
            symbol: Some(sym),
        }) => {
            cg.state
                .emit_fmt(format_args!("    movq %{}:{}(%rip), %rax", reg, sym));
            let _ = offset;
        }
        Some(EffectiveStackGuard::Tls {
            reg,
            offset,
            symbol: None,
        }) => {
            cg.state
                .emit_fmt(format_args!("    movq %{}:{}, %rax", reg, offset));
        }
        _ => {
            cg.state.emit("    movq %fs:40, %rax");
        }
    }
    cg.state.reg_cache.invalidate_acc();
    if let Some(d) = dest {
        cg.store_rax_to(d);
    }
}

/// The destination contract of value-producing intrinsics: the memory-result
/// form (`dest_ptr`, what source `_mm_` intrinsics use) and the SSA form
/// (`dest`, what internal passes emit) must both emit the instruction.
/// Whole opcode groups previously honoured only `dest_ptr`, silently dropping
/// the SSA form and leaving the result unwritten — a read of uninitialized
/// memory with no diagnostic.  These tests pin one representative of each
/// routed helper family so a regression cannot reintroduce the silence.
#[cfg(test)]
mod intrinsic_destination_contract_tests {
    use super::*;

    fn slot_homed(cg: &mut X86Codegen, id: u32) {
        cg.state.value_locations.insert(id, StackSlot(-32));
        cg.state.vector_values.insert(id);
    }

    fn xmm_homed(cg: &mut X86Codegen, id: u32) {
        cg.reg_assignments.insert(id, PhysReg(24)); // xmm6
    }

    /// (op, args, expected mnemonic) — one representative per routed helper
    /// family: SSE2 packed binary, SSE2 unary-immediate shift, SSSE3 pabs,
    /// SSE4.1 widening convert, AVX2 packed binary, AVX2 load, AVX2 broadcast.
    fn families() -> Vec<(IntrinsicOp, Vec<Operand>, &'static str)> {
        vec![
            (
                IntrinsicOp::Psubusw128,
                vec![Operand::Value(Value(0)), Operand::Value(Value(1))],
                "psubusw",
            ),
            (
                IntrinsicOp::Paddw128,
                vec![Operand::Value(Value(0)), Operand::Value(Value(1))],
                "paddw",
            ),
            (
                IntrinsicOp::Pmovzxbw128,
                vec![Operand::Value(Value(0))],
                "pmovzxbw",
            ),
            (
                IntrinsicOp::Pabsb128,
                vec![Operand::Value(Value(0))],
                "pabsb",
            ),
            (
                IntrinsicOp::Paddb256,
                vec![Operand::Value(Value(0)), Operand::Value(Value(1))],
                "vpaddb",
            ),
            (
                IntrinsicOp::Loadu256,
                vec![Operand::Value(Value(0)), Operand::Value(Value(1))],
                "vmovdqu",
            ),
        ]
    }

    #[test]
    fn routed_groups_emit_for_both_destination_spellings() {
        for (op, args, mnemonic) in families() {
            // SSA form: the result is register-homed (xmm6).
            let mut cg = X86Codegen::new();
            for id in [0u32, 1] {
                slot_homed(&mut cg, id);
            }
            xmm_homed(&mut cg, 2);
            cg.emit_intrinsic_impl(&Some(Value(2)), &op, &None, &args);
            let out = &cg.state.out.buf;
            assert!(
                out.contains(mnemonic),
                "{op:?} SSA form dropped the instruction entirely: {out}"
            );
            // 256-bit ops home in YMM registers; 128-bit ops in XMM.
            let home = if op.vector_home_width() == Some(32) {
                "ymm6"
            } else {
                "xmm6"
            };
            assert!(
                out.contains(home),
                "{op:?} SSA form ignored the register home: {out}"
            );

            // Memory-result form: the result goes to its stack slot.
            let mut cg = X86Codegen::new();
            for id in [0u32, 1, 3] {
                slot_homed(&mut cg, id);
            }
            cg.emit_intrinsic_impl(&None, &op, &Some(Value(3)), &args);
            let out = &cg.state.out.buf;
            assert!(
                out.contains(mnemonic),
                "{op:?} dest_ptr form regressed: {out}"
            );

            // Both spellings: the explicit memory result wins (the shape the
            // `_mm_` source path passes), and emission is unchanged.
            let mut cg = X86Codegen::new();
            for id in [0u32, 1, 3] {
                slot_homed(&mut cg, id);
            }
            xmm_homed(&mut cg, 2);
            cg.emit_intrinsic_impl(&Some(Value(2)), &op, &Some(Value(3)), &args);
            let both = cg.state.out.buf.clone();
            assert!(
                both.contains(mnemonic),
                "{op:?} both-spelling form regressed: {both}"
            );
        }
    }

    /// The dying-operand form destroys an operand that dies at this
    /// instruction, in either position, and only then.  Pinned in both
    /// directions: the positive shapes must emit exactly one instruction
    /// into the dying value's own register (no copy of the live operand),
    /// and every missing premise must decline so the caller stages instead.
    #[test]
    fn dying_operand_form_destroys_a_last_use_operand_in_either_position() {
        // v0 in xmm6 (PhysReg 24) and v1 in xmm7 (PhysReg 25); destination
        // v2 is slot-homed (no XMM home).  `dying` names the operands that
        // are read once, in the block that defines them.
        fn setup(dying: &[u32]) -> X86Codegen {
            let mut cg = X86Codegen::new();
            slot_homed(&mut cg, 2);
            cg.reg_assignments.insert(0, PhysReg(24));
            cg.reg_assignments.insert(1, PhysReg(25));
            cg.state.vector_values.insert(0);
            cg.state.vector_values.insert(1);
            cg.state.vector_dying_values.extend(dying.iter().copied());
            cg
        }
        let args = [Operand::Value(Value(0)), Operand::Value(Value(1))];

        // args[1] dies here: destroy it (xmm7), read args[0] (xmm6).
        let mut cg = setup(&[1]);
        assert!(
            cg.emit_sse_dying_operand_form(&Value(2), &args, "paddd"),
            "a dying args[1] must fire"
        );
        assert_eq!(
            cg.state.out.buf.lines().map(str::trim).collect::<Vec<_>>(),
            ["paddd %xmm6, %xmm7", "movdqu %xmm7, -32(%rbp)"],
            "args[1]-dying form: one op into the dying home, then the slot store"
        );

        // args[0] dies here and the op commutes: destroy args[0] (xmm6),
        // read args[1] (xmm7) -- the generalisation the candidate loop adds.
        let mut cg = setup(&[0]);
        assert!(
            cg.emit_sse_dying_operand_form(&Value(2), &args, "paddd"),
            "a dying args[0] must fire for a commutative op"
        );
        assert_eq!(
            cg.state.out.buf.lines().map(str::trim).collect::<Vec<_>>(),
            ["paddd %xmm7, %xmm6", "movdqu %xmm6, -32(%rbp)"],
            "args[0]-dying form must destroy args[0], not copy the live one"
        );

        // Neither operand dies here: decline, emit nothing.
        let mut cg = setup(&[]);
        assert!(!cg.emit_sse_dying_operand_form(&Value(2), &args, "paddd"));
        assert!(
            cg.state.out.buf.trim().is_empty(),
            "declined form emitted text"
        );

        // Non-commutative mnemonic: swapping operands changes the result, so the
        // form must never fire even with a perfect liveness premise.
        let mut cg = setup(&[1]);
        assert!(!cg.emit_sse_dying_operand_form(&Value(2), &args, "psubd"));
        assert!(
            cg.state.out.buf.trim().is_empty(),
            "psubd reached the commutative form"
        );

        // Destination homed to a THIRD register: destroying either operand would
        // clobber a register the allocator expects to hold the result.
        let mut cg = setup(&[1]);
        cg.reg_assignments.insert(2, PhysReg(26));
        assert!(!cg.emit_sse_dying_operand_form(&Value(2), &args, "paddd"));
        assert!(cg.state.out.buf.trim().is_empty());

        // Both operands resolving to one register would compute `x op x`.
        let mut cg = setup(&[1]);
        cg.reg_assignments.insert(0, PhysReg(25));
        assert!(!cg.emit_sse_dying_operand_form(&Value(2), &args, "paddd"));
        assert!(cg.state.out.buf.trim().is_empty());
    }

    /// One place that reads a value is not the value's last read.  A
    /// broadcast hoisted in front of a loop is read by the loop's one `paddb`
    /// in every iteration: its use count is one, its home has to hold it for
    /// all of them, and the op is staged through the scratch pair instead.
    #[test]
    fn dying_operand_form_leaves_a_loop_invariant_operand_its_home() {
        // v0 = the bytes loaded this iteration (xmm4, read again below),
        // v1 = the hoisted broadcast (xmm8), v2 = the sum, slot-homed.
        let mut cg = X86Codegen::new();
        slot_homed(&mut cg, 2);
        cg.reg_assignments.insert(0, PhysReg(22));
        cg.reg_assignments.insert(1, PhysReg(26));
        cg.state.vector_values.insert(0);
        cg.state.vector_values.insert(1);
        // What the emitter used to decide by: each operand's use count.
        cg.value_use_counts.insert(0, 4);
        cg.value_use_counts.insert(1, 1);
        cg.value_use_counts.insert(2, 1);
        let args = [Operand::Value(Value(0)), Operand::Value(Value(1))];
        assert!(
            !cg.emit_sse_dying_operand_form(&Value(2), &args, "paddb"),
            "a value read at one place by every iteration does not die there"
        );
        assert!(cg.state.out.buf.trim().is_empty());

        // The whole emitter: neither operand's register is written.
        let home_of = |reg: u8| phys_reg_name(PhysReg(reg));
        let (bytes, bias) = (home_of(22), home_of(26));
        cg.emit_sse_binary_128(&Value(2), &args, "paddb");
        let out = cg.state.out.buf.clone();
        for line in out.lines().map(str::trim) {
            let written = line.rsplit(", ").next().unwrap_or("");
            assert!(
                written != format!("%{bias}") && written != format!("%{bytes}"),
                "`{line}` writes an operand's home:\n{out}"
            );
        }
        assert!(
            out.contains("paddb"),
            "the add is still emitted, staged:\n{out}"
        );
    }

    /// `finish_lane_dest` is the single tail of every non-staging lane form.
    /// A homed destination is never re-stored (its slot is deliberately
    /// stale); a slot-homed one is stored to that slot; a deferred one
    /// records the pending store instead.  Ordering matters: the commit runs
    /// before the pending store is created, or the commit would clear it.
    #[test]
    fn lane_result_tail_stores_only_slot_homed_destinations() {
        // Homed: no store, and the value is claimed in the register.
        let mut cg = X86Codegen::new();
        slot_homed(&mut cg, 3);
        xmm_homed(&mut cg, 3);
        cg.finish_lane_dest(&Value(3), "xmm7");
        assert!(
            !cg.state.out.buf.contains("movdqu"),
            "a register-homed destination must not be re-stored: {}",
            cg.state.out.buf
        );
        assert_eq!(cg.state.sse_last_store_reg_name, Some("xmm7"));

        // Slot-homed, not deferred: exactly one store to the slot.
        let mut cg = X86Codegen::new();
        slot_homed(&mut cg, 3);
        cg.finish_lane_dest(&Value(3), "xmm7");
        assert_eq!(cg.state.out.buf.trim(), "movdqu %xmm7, -32(%rbp)");

        // Slot-homed, deferred: no store yet, and the pending store names the
        // destination in that register.
        let mut cg = X86Codegen::new();
        slot_homed(&mut cg, 3);
        cg.state.vector_defer_values.insert(3);
        cg.finish_lane_dest(&Value(3), "xmm7");
        assert!(!cg.state.out.buf.contains("movdqu"));
        assert_eq!(cg.state.pending_vec_store, Some((3, "xmm7", false)));
    }

    /// Round 8: the AVX-512 masked-memory folds need an EXACT 64-byte zero
    /// producer.  `Setzero128/256` write 16/32 bytes, so using either for a
    /// 512-bit all-off mask would leave stale upper bytes -- a silent
    /// miscompile.  Pin the new emitter: one EVEX XOR (no memory READ, no
    /// `kmov`), one full-width ZMM store, and the 256/512 upper-half marker.
    #[test]
    fn setzero512_emits_an_exact_64_byte_zero_without_a_memory_read() {
        let mut cg = X86Codegen::new();
        slot_homed(&mut cg, 3);
        // `CodegenState::value_use_counts` is a dense Vec indexed by value id
        // (the emitter's dead-dest skip reads `.get(id)`), not a map.  Mark
        // value 3 as live so the dead-dest skip does not elide the emission.
        cg.state.value_use_counts = vec![0; 4];
        cg.state.value_use_counts[3] = 1;
        cg.emit_intrinsic_impl(&None, &IntrinsicOp::Setzero512, &Some(Value(3)), &[]);
        let out = cg.state.out.buf.clone();
        assert!(
            out.contains("vpxorq %zmm0, %zmm0, %zmm0"),
            "Setzero512 must zero all 64 bytes in ONE EVEX instruction: {out}"
        );
        assert!(
            out.contains("vmovdqu64 %zmm0"),
            "Setzero512 must store the full ZMM: {out}"
        );
        assert!(
            !out.contains("kmov"),
            "a zero producer cannot need a k mask: {out}"
        );
        assert!(
            !out.contains("vpxor %xmm0"),
            "a 128-bit zero producer is NOT a 512-bit zero producer: {out}"
        );
        assert!(
            !out.contains("(%rax), %zmm") && !out.contains("(%rdi), %zmm"),
            "an all-off masked load must not introduce a memory read: {out}"
        );
        assert!(
            crate::backend::x86_vzeroupper::writes_wide_register(&out),
            "a 512-bit op writes a wide register: {out}"
        );
    }

    /// Round 8: `Loadu256Raw` is the ONLY 256-bit load the all-on masked fold
    /// may emit.  It MUST dereference a raw pointer; `Loadu256` would route
    /// through `avx_load_arg` and treat the address as a vector HOME.  Pin
    /// the exact two-instruction shape (no `kmov`, no EVEX mask, no
    /// deferred-store or register-home shortcut).
    #[test]
    fn loadu256raw_dereferences_the_pointer_and_never_uses_avx_load_arg() {
        let mut cg = X86Codegen::new();
        for id in [0u32, 3] {
            slot_homed(&mut cg, id);
        }
        cg.state.value_use_counts = vec![0; 4];
        cg.state.value_use_counts[3] = 1;
        cg.emit_intrinsic_impl(
            &None,
            &IntrinsicOp::Loadu256Raw,
            &Some(Value(3)),
            &[Operand::Value(Value(0))],
        );
        let out = cg.state.out.buf.clone();
        assert!(
            out.contains("vmovdqu (%rax), %ymm0"),
            "Loadu256Raw must DEREFERENCE the raw pointer: {out}"
        );
        assert!(!out.contains("kmov"), "no k mask is needed: {out}");
        assert!(!out.contains("vmovdqu8"), "no EVEX masked load: {out}");
        assert!(
            !out.contains("vmovdqa %ymm"),
            "a register-home shortcut would read the wrong bytes: {out}"
        );
        assert!(
            crate::backend::x86_vzeroupper::writes_wide_register(&out),
            "a 256-bit op writes a wide register: {out}"
        );
    }

    /// Round 8: identical gather lanes are a splat, not a two-lane gather.
    /// This is the LCCC-native form of ISPC's `GatherCoalescePass` (all-equal
    /// offsets): CSE hands `VecPackI64x2(v, v)` / `VecPackF64x2(c, c)` when
    /// both lanes read the same address or the same constant. Pin the exact
    /// code, the FP bit-pattern path, AND the negative case (distinct lanes
    /// must still stage through %xmm1).
    #[test]
    fn identical_gather_lanes_splat_without_second_lane_staging() {
        use crate::ir::constants::IrConst;

        let mut cg = X86Codegen::new();
        for id in [0u32, 3] {
            slot_homed(&mut cg, id);
        }
        cg.state.value_use_counts = vec![0; 4];
        cg.state.value_use_counts[3] = 1;
        let same = Operand::Value(Value(0));
        cg.emit_intrinsic_impl(
            &None,
            &IntrinsicOp::VecPackI64x2,
            &Some(Value(3)),
            &[same, same],
        );
        let out = cg.state.out.buf.clone();
        assert!(
            out.contains("punpcklqdq %xmm0, %xmm0"),
            "identical integer lanes must be a self-splat: {out}"
        );
        assert!(
            !out.contains("%xmm1"),
            "the second lane must not be staged at all: {out}"
        );
        // Count emitted instruction lines (4-space indent, mnemonic first;
        // never a label, a directive, or a blank line). Counting ALL
        // instructions rather than only `movq` also catches the `leaq`
        // address-of form a vector-homed lane takes through operand_to_reg.
        let count_pack_ins = |s: &str| {
            s.lines()
                .filter(|l| {
                    let t = l.trim_start();
                    l.starts_with("    ")
                        && t.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                        && !t.starts_with('.')
                        && !t.ends_with(':')
                })
                .count()
        };
        let splat_out = out.clone();
        let splat_ins = count_pack_ins(&out);

        // FP constants must keep their BIT PATTERN (never the integer-zero
        // catch-all) on the splat path too.
        let mut cg = X86Codegen::new();
        slot_homed(&mut cg, 3);
        cg.state.value_use_counts = vec![0; 4];
        cg.state.value_use_counts[3] = 1;
        let bits = 1.5f64.to_bits();
        let same = Operand::Const(IrConst::F64(1.5));
        cg.emit_intrinsic_impl(
            &None,
            &IntrinsicOp::VecPackF64x2,
            &Some(Value(3)),
            &[same, same],
        );
        let out = cg.state.out.buf.clone();
        assert!(
            out.contains(&format!("movabsq ${}, %rax", bits)),
            "an FP constant lane must move through its bits: {out}"
        );
        assert!(
            out.contains("punpcklqdq %xmm0, %xmm0"),
            "identical FP lanes must be a self-splat: {out}"
        );
        assert!(
            !out.contains("%xmm1"),
            "the FP second lane must not be staged at all: {out}"
        );

        // Negative: distinct operands keep the two-lane gather. An F64 and
        // an integer 0 are NOT PartialEq-equal even when their bits could
        // be confused by a sloppy numeric comparison.
        let mut cg = X86Codegen::new();
        for id in [0u32, 1, 3] {
            slot_homed(&mut cg, id);
        }
        cg.state.value_use_counts = vec![0; 4];
        cg.state.value_use_counts[3] = 1;
        cg.emit_intrinsic_impl(
            &None,
            &IntrinsicOp::VecPackI64x2,
            &Some(Value(3)),
            &[Operand::Value(Value(0)), Operand::Value(Value(1))],
        );
        let out = cg.state.out.buf.clone();
        assert!(
            out.contains("punpcklqdq %xmm1, %xmm0"),
            "distinct lanes must keep the two-lane gather: {out}"
        );
        // Quantified comparison on equivalent slot-homed inputs: coalescing
        // removes the second `movq slot,%rax`, `movq %rax,%xmm1` pair
        // (2 instructions). Both paths still pay the one `movq` for lane 0,
        // the one `punpcklqdq`, and the destination store.
        let gather_ins = count_pack_ins(&out);
        assert_eq!(
            gather_ins - splat_ins,
            2,
            "coalescing must save exactly 2 lane-staging instructions: \
             splat={splat_ins} gather={gather_ins}\nsplat:\n{splat_out}\ngather:\n{out}"
        );
    }

    /// The dead-dest skip in `emit_simd_op` must not ICE on a location-less
    /// result, and must still be silent (no spurious ZMM store).
    #[test]
    fn setzero512_dead_dest_is_skipped_without_emission() {
        let mut cg = X86Codegen::new();
        cg.emit_intrinsic_impl(&None, &IntrinsicOp::Setzero512, &Some(Value(3)), &[]);
        assert!(
            !cg.state.out.buf.contains("zmm"),
            "a dead vector result must emit nothing: {}",
            cg.state.out.buf
        );
    }

    #[test]
    fn a_value_with_no_destination_at_all_is_a_benign_dead_op() {
        let mut cg = X86Codegen::new();
        for id in [0u32, 1] {
            slot_homed(&mut cg, id);
        }
        cg.emit_intrinsic_impl(
            &None,
            &IntrinsicOp::Paddw128,
            &None,
            &[Operand::Value(Value(0)), Operand::Value(Value(1))],
        );
        assert!(
            !cg.state.out.buf.contains("paddw"),
            "a dead op must not emit: {}",
            cg.state.out.buf
        );
    }

    /// `Extracti128` is width-changing (256 -> 128) and takes both the
    /// memory form and the SSA form: the SSA result must be emitted, not
    /// refused (the register-result forwarding depends on it).
    #[test]
    fn extracti128_emits_the_ssa_form() {
        let mut cg = X86Codegen::new();
        slot_homed(&mut cg, 0);
        xmm_homed(&mut cg, 2);
        cg.emit_intrinsic_impl(
            &Some(Value(2)),
            &IntrinsicOp::Extracti128,
            &None,
            &[Operand::Value(Value(0)), Operand::Const(IrConst::I32(1))],
        );
        let out = cg.state.out.buf.clone();
        assert!(
            out.contains("vextracti128 $1, %ymm0, %xmm")
                || out.contains("vextractf128 $1, %ymm0, %xmm"),
            "SSA-form Extracti128 emitted no lane extract: {out}"
        );
    }

    /// Groups whose destination plumbing is memory-form only (scalar
    /// extracts, pointer-staged loads) refuse the SSA form loudly instead of
    /// silently emitting nothing.
    #[test]
    fn memory_form_only_groups_refuse_the_ssa_form_loudly() {
        for op in [IntrinsicOp::LoadF64x2] {
            let mut cg = X86Codegen::new();
            for id in [0u32, 1] {
                slot_homed(&mut cg, id);
            }
            xmm_homed(&mut cg, 2);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                cg.emit_intrinsic_impl(
                    &Some(Value(2)),
                    &op,
                    &None,
                    &[Operand::Value(Value(0)), Operand::Value(Value(1))],
                );
            }));
            let payload = result.expect_err("{op:?} silently accepted the SSA form again");
            let text = payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_string()))
                .unwrap_or_default();
            assert!(
                text.contains(&format!("{op:?}")),
                "diagnostic lost the operation name: {text}"
            );
            assert!(!text.contains("{op:?}"), "literal format hole: {text}");
        }
    }
}

#[cfg(test)]
mod scalar_saturation_cache_tests {
    use super::*;

    #[test]
    fn usub_sat32_invalidates_secondary_value_cache() {
        let mut cg = X86Codegen::new();
        cg.reg_assignments.insert(0, PhysReg(2));
        cg.reg_assignments.insert(1, PhysReg(3));
        cg.value_types.insert(0, IrType::U32);
        cg.value_types.insert(1, IrType::U32);
        cg.state.reg_cache.set_sec(77, false);
        cg.emit_intrinsic_impl(
            &None,
            &IntrinsicOp::UsubSat32,
            &None,
            &[Operand::Value(Value(0)), Operand::Value(Value(1))],
        );
        assert!(
            !cg.state.reg_cache.sec_has(77, false),
            "UsubSat32 clobbers %rcx and must not retain a stale secondary value:\n{}",
            cg.state.out.buf
        );
    }

    #[test]
    fn generic_rcx_staging_drops_the_previous_secondary_value() {
        for op in [Operand::Const(IrConst::I32(9)), Operand::Value(Value(0))] {
            let mut cg = X86Codegen::new();
            cg.reg_assignments.insert(0, PhysReg(7));
            cg.value_types.insert(0, IrType::I64);
            cg.state.reg_cache.set_sec(77, false);
            cg.operand_to_reg(&op, "rcx");
            assert!(
                !cg.state.reg_cache.sec_has(77, false),
                "generic %rcx staging retained the old value:\n{}",
                cg.state.out.buf
            );
        }
    }

    #[test]
    fn generic_rcx_staging_reuses_an_exact_secondary_hit() {
        let mut cg = X86Codegen::new();
        cg.reg_assignments.insert(0, PhysReg(7));
        cg.value_types.insert(0, IrType::I64);
        cg.state.park_sec(0, false);
        cg.operand_to_reg(&Operand::Value(Value(0)), "rcx");
        assert!(cg.state.reg_cache.sec_has(0, false));
        assert_eq!(cg.state.out.buf, "");
    }
}

#[cfg(test)]
mod bounded_vector_control_tests {
    use super::*;

    #[test]
    fn bounded_controls_accept_all_encodings_and_reject_bad_metadata() {
        for range in [0..=255, 3..=4, 0..=7] {
            for n in range.clone() {
                assert_eq!(
                    checked_vec_control(
                        Some(&Operand::Const(IrConst::I64(n))),
                        range.clone(),
                        "test"
                    ),
                    n
                );
            }
            let mut bad = vec![
                None,
                Some(Operand::Value(Value(1))),
                Some(Operand::Const(IrConst::F64(0.0))),
                Some(Operand::Const(IrConst::I64(*range.start() - 1))),
                Some(Operand::Const(IrConst::I64(*range.end() + 1))),
            ];
            for low in range.clone() {
                bad.push(Some(Operand::Const(IrConst::I128(
                    (1_i128 << 64) + i128::from(low),
                ))));
            }
            for arg in &bad {
                assert!(
                    std::panic::catch_unwind(|| checked_vec_control(
                        arg.as_ref(),
                        range.clone(),
                        "test"
                    ))
                    .is_err(),
                    "accepted {arg:?} for {range:?}"
                );
            }
        }
    }
}

#[cfg(test)]
mod truncated_splat_tests {
    use super::*;

    #[test]
    fn wide_constants_tile_only_consuming_lane_bytes() {
        let cases = [
            IrConst::I64(0x1234_5678_89ab_cdef),
            IrConst::I64(-257),
            IrConst::I32(0x1234_abcd),
            IrConst::I16(0x1234),
        ];
        for constant in cases {
            let width = match constant {
                IrConst::I64(_) => 8,
                IrConst::I32(_) => 4,
                _ => 2,
            };
            for lane_bytes in [1, 2, 4, 8] {
                for wide in [false, true] {
                    let mut cg = X86Codegen::new();
                    cg.avx2_enabled = wide;
                    let accepted = cg.try_const_splat_load(
                        &[Operand::Const(constant.clone())],
                        &None,
                        lane_bytes,
                        wide,
                    );
                    assert_eq!(accepted, lane_bytes <= width);
                    if !accepted {
                        continue;
                    }
                    let mask = u64::MAX >> (64 - lane_bytes * 8);
                    let lane = constant.to_i64().unwrap() as u64 & mask;
                    if lane == 0 || lane == mask {
                        assert!(cg.state.vec_const_pool.is_empty());
                    } else {
                        let expected = lane.to_le_bytes()[..lane_bytes].repeat(if wide {
                            32 / lane_bytes
                        } else {
                            16 / lane_bytes
                        });
                        assert!(cg.state.vec_const_pool.contains_key(&expected));
                    }
                }
            }
        }
    }

    #[test]
    fn truncated_zero_and_ones_do_not_read_a_constant_pool() {
        for (constant, lane_bytes) in [
            (IrConst::I64(1 << 32), 4),
            (IrConst::I64(0xffff_ffff), 4),
            (IrConst::I32(0x1_0000), 2),
            (IrConst::I32(0x1_ffff), 2),
            (IrConst::I16(0x100), 1),
            (IrConst::I16(0x1ff), 1),
        ] {
            for wide in [false, true] {
                let mut cg = X86Codegen::new();
                cg.avx2_enabled = wide;
                assert!(cg.try_const_splat_load(
                    &[Operand::Const(constant.clone())],
                    &None,
                    lane_bytes,
                    wide,
                ));
                assert!(cg.state.vec_const_pool.is_empty());
            }
        }
    }
}

#[cfg(test)]
mod avx_homed_fast_path_tests {
    use super::*;

    #[test]
    fn register_only_path_preserves_source_order_and_aliases() {
        for (left, right, dest) in [(24, 23, 25), (24, 24, 25), (24, 23, 24), (24, 23, 23)] {
            let mut cg = X86Codegen::new();
            for (value, reg) in [(0, left), (1, right), (2, dest)] {
                cg.reg_assignments.insert(value, PhysReg(reg));
            }
            cg.state.vector_values.extend([0, 1, 2]);
            assert!(cg.try_emit_avx_256_all_homed(
                &Value(2),
                &[Operand::Value(Value(0)), Operand::Value(Value(1))],
                "vsubps",
            ));
            assert_eq!(
                cg.state.out.buf.trim(),
                format!(
                    "vsubps %{}, %{}, %{}",
                    phys_reg_name_256(PhysReg(right)),
                    phys_reg_name_256(PhysReg(left)),
                    phys_reg_name_256(PhysReg(dest)),
                ),
            );
            assert_eq!(cg.state.vec_last_store_val, Some(2));
            assert!(cg.state.vec_last_store_reg);
            assert_eq!(
                cg.state.vec_last_store_reg_name,
                Some(phys_reg_name_256(PhysReg(dest)))
            );
        }
    }

    #[test]
    fn incomplete_or_gp_homes_leave_fallback_state_untouched() {
        for missing in 0..3 {
            for bad_home in [None, Some(PhysReg(0))] {
                let mut cg = X86Codegen::new();
                for (value, reg) in [(0, 24), (1, 23), (2, 25)] {
                    if value != missing {
                        cg.reg_assignments.insert(value, PhysReg(reg));
                    } else if let Some(bad) = bad_home {
                        cg.reg_assignments.insert(value, bad);
                    }
                }
                assert!(!cg.try_emit_avx_256_all_homed(
                    &Value(2),
                    &[Operand::Value(Value(0)), Operand::Value(Value(1))],
                    "vsubps",
                ));
                assert!(cg.state.out.buf.is_empty());
                assert_eq!(cg.state.vec_last_store_val, None);
            }
        }
    }
}

/// `vec_arg_mem` is the 256-bit path's memory-operand fold. Staleness of a
/// value's home slot is recorded in three separate places, and this helper
/// must consult all of them: `vec_live_regs`, `vec_last_store_*`, and
/// `pending_vec_store`.
#[cfg(test)]
mod vec_arg_mem_pending_store_tests {
    use super::*;

    /// Home value `id` to a plain (non-over-aligned) alloca slot so
    /// `operand_ptr_mem_operand` really can produce a memory operand for it —
    /// the fold must be live, or these tests would pass vacuously.
    fn slot_homed_alloca(cg: &mut X86Codegen, id: u32) {
        cg.state.value_locations.insert(id, StackSlot(-32));
        cg.state.alloca_values.insert(id);
        cg.state.vector_values.insert(id);
    }

    fn fresh() -> X86Codegen {
        let mut cg = X86Codegen::new();
        slot_homed_alloca(&mut cg, 0);
        cg
    }

    /// The fold must actually be reachable in this fixture, otherwise every
    /// assertion below is vacuous.
    #[test]
    fn fixture_really_folds_a_memory_operand() {
        let mut cg = fresh();
        let mem = cg.vec_arg_mem(&Operand::Value(Value(0)));
        assert!(
            mem.is_some(),
            "fixture is broken: no memory operand for a slot-homed alloca"
        );
        assert!(
            cg.state.pending_vec_store.is_none(),
            "no pending store, so nothing should have been flushed"
        );
    }

    /// The regression itself. A pending store means the register holds the
    /// value and the slot has NOT been written. `vec_last_store_reg` can be
    /// false at the same time (an intervening `avx_load_arg_to` clears it on
    /// paths whose flush is keyed by register and so may not name this value),
    /// which leaves the pending store as the only surviving record. Folding
    /// the slot then reads memory that was never stored.
    #[test]
    fn vec_arg_mem_commits_a_pending_store_before_folding_it() {
        let mut cg = fresh();
        cg.state.pending_vec_store = Some((0, "ymm0", true));
        // The state after an intervening load cleared the register peephole.
        cg.state.vec_last_store_reg = false;
        cg.state.sse_last_store_reg = false;

        let mem = cg.vec_arg_mem(&Operand::Value(Value(0)));
        assert!(
            mem.is_some(),
            "the fold must still happen after the commit: it is the cheaper form"
        );
        assert!(
            cg.state.pending_vec_store.is_none(),
            "a pending store means the slot was never written; it must be \
             committed before that slot can be read as a memory operand"
        );
        assert!(
            cg.state.out.buf.contains("vmovdqu %ymm0"),
            "the committed value must actually be written: {}",
            cg.state.out.buf
        );
    }

    /// The guard is value-specific: a pending store for an UNRELATED value must
    /// not be flushed by this fold, or the deferred-store optimization would
    /// collapse to "always flush" and lose its win.
    #[test]
    fn vec_arg_mem_leaves_an_unrelated_pending_store_alone() {
        let mut cg = fresh();
        cg.state.pending_vec_store = Some((7, "ymm0", true));
        let _ = cg.vec_arg_mem(&Operand::Value(Value(0)));
        assert!(
            cg.state.pending_vec_store.is_some(),
            "an unrelated value must not trigger the flush"
        );
        assert!(
            !cg.state.out.buf.contains("vmovdqu %ymm0"),
            "an unrelated value must not be written: {}",
            cg.state.out.buf
        );
    }

    /// The register records WIN over slot validity: a value provably in a
    /// register is folded to `None`, never to a slot read that may never have
    /// been written.
    ///
    /// This is the whole soundness contract of the fold, and it is not
    /// hypothetical. The 256-bit homing path is entitled to DEFER a value's
    /// slot store (`vector_defer_values`) or skip it entirely (VLFOLD), so
    /// `SlotAddr::Direct` says "a slot EXISTS", not "the slot was written". A
    /// `vec_live_regs` claim additionally means no reload happened since. The
    /// fold runs on the register records first and only then on the slot.
    ///
    /// The fixture deliberately homes the value in a Direct slot, because that
    /// is the shape the old slot-validity-first ordering got wrong.
    #[test]
    fn vec_arg_mem_refuses_register_held_values_even_with_a_valid_slot() {
        // Sanity: the fixture's slot really is foldable, so every assertion
        // below is about the register records and not about a broken fixture.
        // (`cg` is only queried here — `deny(warnings)` rejects a spare `mut`.)
        let cg = fresh();
        assert!(
            cg.state.resolve_slot_addr(0).is_some(),
            "fixture is broken: no slot for the value"
        );

        // (a) block-local live register — at EITHER width. Any claim means
        // the slot may be unwritten (`sse_store_dest` skips the slot store for
        // a register-homed value exactly like the 256-bit home path), so the
        // fold must be refused before slot validity is even considered.
        for claim in ["ymm1", "xmm1"] {
            let mut cg = fresh();
            cg.state.vec_live_regs.insert(0, claim);
            assert!(
                cg.vec_arg_mem(&Operand::Value(Value(0))).is_none(),
                "a {claim} claim must refuse the fold"
            );
        }

        // (b) the vector peephole: the last store wrote this value to a reg.
        let mut cg = fresh();
        cg.state.vec_last_store_val = Some(0);
        cg.state.vec_last_store_reg = true;
        assert!(cg.vec_arg_mem(&Operand::Value(Value(0))).is_none());

        // (c) the SSE peephole.
        let mut cg = fresh();
        cg.state.sse_last_store_val = Some(0);
        cg.state.sse_last_store_reg = true;
        assert!(cg.vec_arg_mem(&Operand::Value(Value(0))).is_none());

        // None of these is a pending store, so nothing may be emitted.
        assert!(!cg.state.out.buf.contains("vmovdqu %ymm0"));
    }

    /// The width contract of `vec_live_ymm`: only a 256-bit-named claim may
    /// feed a 256-bit operand. An `%xmm` or `%zmm` name is reported ABSENT so
    /// the consumer reloads, because naming one is an illegal encoding
    /// (`vmovdqu %xmm1, %ymm0` is rejected by the assembler; a VEX.256 operand
    /// may not use an EVEX-only register) and reading through the narrow view
    /// would silently truncate the upper lane.
    #[test]
    fn vec_live_ymm_reports_only_256_bit_claims() {
        let mut cg = fresh();
        cg.state.vec_live_regs.insert(0, "ymm3");
        assert_eq!(cg.state.vec_live_ymm(0), Some("ymm3"));
        cg.state.vec_live_regs.insert(0, "xmm3");
        assert_eq!(cg.state.vec_live_ymm(0), None);
        cg.state.vec_live_regs.insert(0, "zmm3");
        assert_eq!(
            cg.state.vec_live_ymm(0),
            None,
            "zmm is not encodable in a VEX.256 operand"
        );
        cg.state.vec_live_regs.insert(1, "ymm5");
        assert_eq!(cg.state.vec_live_xmm(1), None);
        cg.state.vec_live_regs.insert(1, "xmm5");
        assert_eq!(cg.state.vec_live_xmm(1), Some("xmm5"));
        assert_eq!(cg.state.vec_live_ymm(99), None);
    }

    /// End-to-end: the deferred 256-bit store must reach the slot before any
    /// consumer folds that slot, for each of the four call sites of
    /// `vec_arg_mem`.
    #[test]
    fn a_deferred_256_bit_result_reaches_its_slot_before_a_fold() {
        for pending_reg in ["ymm0", "ymm1"] {
            let mut cg = fresh();
            cg.state.pending_vec_store = Some((0, pending_reg, true));
            cg.state.vec_last_store_reg = false;
            cg.state.sse_last_store_reg = false;
            let _ = cg.vec_arg_mem(&Operand::Value(Value(0)));
            assert!(
                cg.state.pending_vec_store.is_none(),
                "pending in {pending_reg} must still be committed"
            );
            assert!(
                cg.state.out.buf.contains("vmovdqu"),
                "the store must be emitted for {pending_reg}: {}",
                cg.state.out.buf
            );
        }
    }
}

/// Store-source identity and invalidation SCOPE.
///
/// Two properties decide whether a `VecStore*` family emits a legal, correct
/// store, and neither is visible in the emitted text of a single test, so both
/// are pinned structurally here:
///
/// 1. **Which register holds the value.** `vec_store_source_*` must answer with
///    the register the value provably occupies, or with the staging default so
///    the caller loads it there first. Answering with a register that does NOT
///    hold the value is a silent miscompile (a stranger's bytes land in the
///    destination); answering too conservatively only costs a reload.
/// 2. **Which invalidation scope a store may use.** A store to MEMORY writes no
///    allocator-owned vector bank, so it may retire only the scratch peephole.
///    A full `invalidate_vec_peephole` is not unsound, but it discards every
///    `vec_live_regs` claim, and each later read of an unrelated live value
///    then pays a stack reload.
#[cfg(test)]
mod vec_store_source_identity_tests {
    use super::*;

    const FRESH: u32 = 0;

    fn fresh() -> X86Codegen {
        let mut cg = X86Codegen::new();
        cg.state.value_locations.insert(FRESH, StackSlot(-32));
        cg.state.vector_values.insert(FRESH);
        cg
    }

    /// A block-local claim is the first record: the value is in that register,
    /// and the store must read THAT register rather than the `%ymm0` default.
    #[test]
    fn a_live_claim_names_the_source_register() {
        let mut cg = fresh();
        cg.state.vec_claim_live_reg(FRESH, "ymm7");
        assert_eq!(
            cg.vec_store_source_256(&Operand::Value(Value(FRESH))),
            "ymm7",
            "the 256-bit resolver must name the claimed register"
        );
        cg.state.vec_claim_live_reg(FRESH, "xmm9");
        assert_eq!(
            cg.vec_store_source_128(&Operand::Value(Value(FRESH))),
            "xmm9",
            "the 128-bit resolver must name the claimed register"
        );
    }

    /// The claim is only consulted at its OWN width. A `%ymm` claim cannot
    /// supply an `%xmm` operand (illegal mixed-width encoding) and vice versa,
    /// so each resolver falls through to the staging default instead.
    #[test]
    fn a_claim_feed_only_its_own_width() {
        let mut cg = fresh();
        cg.state.vec_claim_live_reg(FRESH, "ymm7");
        assert_eq!(
            cg.vec_store_source_128(&Operand::Value(Value(FRESH))),
            "xmm0",
            "a %ymm claim must not be spliced into a 128-bit store"
        );
        let mut cg = fresh();
        cg.state.vec_claim_live_reg(FRESH, "xmm9");
        assert_eq!(
            cg.vec_store_source_256(&Operand::Value(Value(FRESH))),
            "ymm0",
            "an %xmm claim must not be spliced into a 256-bit store"
        );
    }

    /// A DEFERRED result lives in the register named by `pending_vec_store`,
    /// which is the only record that survives an intervening load. The 256-bit
    /// value is in `%ymm1` here, and answering `%ymm0` would store whatever the
    /// previous instruction left there.
    #[test]
    fn a_deferred_value_names_its_actual_register() {
        let mut cg = fresh();
        cg.state.pending_vec_store = Some((FRESH, "ymm1", true));
        assert_eq!(
            cg.vec_store_source_256(&Operand::Value(Value(FRESH))),
            "ymm1",
            "a deferred 256-bit value in %ymm1 must not be reported as %ymm0"
        );
        let mut cg = fresh();
        cg.state.pending_vec_store = Some((FRESH, "xmm1", false));
        assert_eq!(
            cg.vec_store_source_128(&Operand::Value(Value(FRESH))),
            "xmm1",
            "a deferred 128-bit value in %xmm1 must not be reported as %xmm0"
        );
    }

    /// A NARROW deferral cannot feed a 256-bit store. Reporting `%ymm0` routes
    /// the caller through the canonical path, which flushes the deferral and
    /// reloads the slot — always correct, and the only option, since the value
    /// is 128 bits wide.
    #[test]
    fn a_narrow_deferral_declines_the_256_bit_store() {
        let mut cg = fresh();
        cg.state.pending_vec_store = Some((FRESH, "xmm1", false));
        assert_eq!(
            cg.vec_store_source_256(&Operand::Value(Value(FRESH))),
            "ymm0",
            "a 128-bit deferral must decline a 256-bit store"
        );
        // ... and the converse: a 256-bit deferral makes the 128-bit store read
        // the LOW half of %xmm0, which is legal, but the value it names is
        // %ymm0's low half — so the answer stays the staging default, never a
        // register the caller would then read at the wrong width.
        let mut cg = fresh();
        cg.state.pending_vec_store = Some((FRESH, "ymm1", true));
        assert_eq!(
            cg.vec_store_source_128(&Operand::Value(Value(FRESH))),
            "xmm0",
            "a 256-bit deferral must decline a 128-bit store"
        );
    }

    /// The reserved-scratch peephole is exact for the scratch pair, and ONLY
    /// for it. A record naming an allocator bank does not license a store that
    /// reads the hard-coded `%xmm0`: the record says which VALUE was stored,
    /// never which register the caller is about to read.
    #[test]
    fn only_a_scratch_record_names_the_staging_register() {
        let mut cg = fresh();
        cg.state.sse_last_store_reg = true;
        cg.state.sse_last_store_val = Some(FRESH);
        cg.state.sse_last_store_reg_name = Some("xmm1");
        assert_eq!(
            cg.vec_store_source_128(&Operand::Value(Value(FRESH))),
            "xmm1",
            "the reserved scratch pair is exact on its own"
        );
        // The same value held in a NON-scratch bank: the resolver must not
        // answer, because the caller would read `%xmm0` from that answer.
        cg.state.vec_live_regs.clear();
        cg.state.sse_last_store_reg_name = Some("xmm3");
        assert_eq!(
            cg.vec_store_source_128(&Operand::Value(Value(FRESH))),
            "xmm0",
            "an allocator-bank record must not be spliced into a %xmm0 store"
        );
    }

    /// `vec_holds_staging_reg` is what licenses the "skip the reload" arm, so
    /// it must agree with the resolver about BOTH halves of the fact: the value
    /// and the register name.
    #[test]
    fn the_staging_predicate_requires_the_register_name_too() {
        let mut cg = fresh();
        // Value matches, register does not: NOT in `%xmm0`.
        cg.state.sse_last_store_reg = true;
        cg.state.sse_last_store_val = Some(FRESH);
        cg.state.sse_last_store_reg_name = Some("xmm3");
        assert!(
            !cg.state.vec_holds_staging_reg(FRESH, false),
            "a record naming %xmm3 must not license reading %xmm0"
        );
        // Both halves match.
        cg.state.sse_last_store_reg_name = Some("xmm0");
        assert!(cg.state.vec_holds_staging_reg(FRESH, false));
        // Value does not match.
        assert!(!cg.state.vec_holds_staging_reg(FRESH + 1, false));
        // Width does not match: the 256-bit record is a different record.
        assert!(!cg.state.vec_holds_staging_reg(FRESH, true));
        // A width-matched DEFERRED value sits in the staging register with no
        // `*_last_store_*` record at all (a deferred `VecLoad*` never stored).
        let mut cg = fresh();
        cg.state.pending_vec_store = Some((FRESH, "ymm0", true));
        assert!(
            cg.state.vec_holds_staging_reg(FRESH, true),
            "a deferred value in %ymm0 is in the staging register"
        );
        assert!(
            !cg.state.vec_holds_staging_reg(FRESH, false),
            "the 128-bit staging register is a different physical fact"
        );
    }

    /// The invalidation SCOPE of every memory-store arm. This is the property
    /// that keeps the register-resident reduction contract: a full wipe would
    /// drop allocator claims that a store to memory cannot possibly disturb.
    ///
    /// The test asserts on `vec_live_regs` directly, so it fails if any store
    /// arm goes back to the wide invalidation.
    #[test]
    fn a_memory_store_keeps_allocator_claims() {
        let mut cg = fresh();
        cg.state.vec_claim_live_reg(7, "ymm7");
        cg.state.invalidate_vec_scratch_peephole();
        assert_eq!(
            cg.state.vec_live_ymm(7),
            Some("ymm7"),
            "a memory store writes no allocator bank: the claim must survive"
        );
        // The contrast, so the two scopes cannot be silently interchanged: the
        // WIDE invalidation drops the claim.
        cg.state.invalidate_vec_peephole();
        assert_eq!(
            cg.state.vec_live_ymm(7),
            None,
            "the wide invalidation must drop allocator claims, or it is not wide"
        );
    }

    /// The scratch invalidation must NOT drop a pending deferred store.
    ///
    /// A `pending_vec_store` is a value whose slot has not been written yet:
    /// retiring the record without emitting the store would lose the value
    /// entirely (the slot stays stale and the flush never happens). It is
    /// retired only by `vec_consume` (a consumer took it from the register) or
    /// by the flush itself, so the scratch scope must leave it alone.
    #[test]
    fn the_scratch_scope_never_drops_a_deferred_store() {
        let mut cg = fresh();
        cg.state.pending_vec_store = Some((FRESH, "ymm0", true));
        cg.state.invalidate_vec_scratch_peephole();
        assert_eq!(
            cg.state.pending_vec_store,
            Some((FRESH, "ymm0", true)),
            "dropping the record would strand the value: its slot is unwritten"
        );
        // Only an explicit consume retires it, and only for ITS value.
        cg.state.vec_consume(FRESH + 1);
        assert!(
            cg.state.pending_vec_store.is_some(),
            "a consume must be value-exact"
        );
        cg.state.vec_consume(FRESH);
        assert!(cg.state.pending_vec_store.is_none());
    }

    /// The reserved scratch pair is never claimable: a claim there would
    /// outlive its own clobber, because `invalidate_vec_scratch_peephole` is
    /// exactly what does NOT clear `vec_live_regs`.
    #[test]
    fn the_reserved_scratch_pair_is_never_claimable() {
        for name in ["ymm0", "xmm0", "ymm1", "xmm1"] {
            let mut cg = fresh();
            cg.state.vec_claim_live_reg(FRESH, name);
            assert_eq!(
                cg.state.vec_live_regs.get(&FRESH),
                None,
                "{name} is reserved scratch and must never carry a claim"
            );
        }
        // An allocator-owned bank still takes the claim.
        let mut cg = fresh();
        cg.state.vec_claim_live_reg(FRESH, "ymm2");
        assert_eq!(cg.state.vec_live_regs.get(&FRESH), Some(&"ymm2"));
    }
}

#[cfg(test)]
mod broadcast_pending_bank_tests {
    use super::*;
    use crate::backend::state::StackSlot;
    use crate::ir::reexports::IrConst;

    /// Home `id` to a plain frame slot so a deferred commit has a direct slot
    /// to write, the same shape a real 256-bit temporary has.
    fn slot_homed(cg: &mut X86Codegen, id: u32) {
        cg.state.value_locations.insert(id, StackSlot(-32));
        cg.state.vector_values.insert(id);
    }

    fn fresh() -> X86Codegen {
        let mut cg = X86Codegen::new();
        slot_homed(&mut cg, 0);
        slot_homed(&mut cg, 1);
        cg
    }

    fn scalar() -> Operand {
        Operand::Const(IrConst::I32(0x3f80_0000))
    }

    /// The staging pair follows the pending bank, and the keep decision is
    /// exactly "a pending value sits in bank 0 or 1". Bank 2+ is never kept.
    #[test]
    fn staging_pair_and_keep_decision_follow_the_pending_bank() {
        let mut cg = fresh();
        assert_eq!(cg.broadcast_scratch_pair(), ("xmm0", "ymm0"));
        assert!(!cg.broadcast_keeps_pending());

        let cases: [(&'static str, bool, (&str, &str)); 5] = [
            ("ymm0", true, ("xmm1", "ymm1")),
            ("xmm0", true, ("xmm1", "ymm1")),
            ("ymm1", true, ("xmm0", "ymm0")),
            ("ymm2", false, ("xmm0", "ymm0")),
            ("ymm15", false, ("xmm0", "ymm0")),
        ];
        for (reg, keeps, pair) in cases {
            cg.state.pending_vec_store = Some((0, reg, true));
            assert_eq!(cg.broadcast_keeps_pending(), keeps, "pending {reg}");
            assert_eq!(cg.broadcast_scratch_pair(), pair, "pending {reg}");
        }
    }

    /// The fix's core property: a live bank-0 operand is neither clobbered nor
    /// committed by a general broadcast, and the broadcast writes only bank 1.
    #[test]
    fn bank0_pending_operand_survives_a_general_broadcast_untouched() {
        // Both permissions. AVX2 emits `vpbroadcastd`; AVX1 emits the VEX.128
        // shuffle plus `vinsertf128` form. The bank-1 property is shared.
        for avx2 in [true, false] {
            let mut cg = fresh();
            cg.avx2_enabled = avx2;
            cg.state.pending_vec_store = Some((0, "ymm0", true));
            cg.emit_broadcast_i32x8_general(&[scalar()], &None);
            let out = cg.state.out.buf.clone();
            assert_eq!(
                cg.state.pending_vec_store,
                Some((0, "ymm0", true)),
                "avx2={avx2}: the live operand must stay pending: {out}"
            );
            let staged_in_bank1 = if avx2 {
                out.contains("vmovd %eax, %xmm1") && out.contains("vpbroadcastd %xmm1, %ymm1")
            } else {
                out.contains("vmovd %eax, %xmm1")
                    && out.contains("vpshufd $0, %xmm1, %xmm1")
                    && out.contains("vinsertf128 $1, %xmm1, %ymm1, %ymm1")
                    && !out.contains("vpbroadcastd")
            };
            assert!(
                staged_in_bank1,
                "avx2={avx2}: the broadcast must stage in bank 1: {out}"
            );
            assert!(
                !out.contains("%xmm0") && !out.contains("%ymm0"),
                "avx2={avx2}: bank 0 must not be written or spilled: {out}"
            );
        }
    }

    /// A pending value in a claimable bank is not in the scratch pair, so the
    /// broadcast stages in bank 0 and commits that value before the write.
    #[test]
    fn claimable_bank_pending_is_committed_before_bank0_is_written() {
        let mut cg = fresh();
        cg.state.pending_vec_store = Some((0, "ymm2", true));
        cg.emit_broadcast_i32x8_general(&[scalar()], &None);
        let out = cg.state.out.buf.clone();
        assert_eq!(cg.state.pending_vec_store, None, "{out}");
        let commit = out
            .find("vmovdqu %ymm2")
            .expect("the pending value is committed");
        let stage = out.find("vmovd %eax, %xmm0").expect("bank 0 is the stage");
        assert!(commit < stage, "the commit must precede the write: {out}");
    }

    /// A non-deferred destination is stored from the stage, claims nothing in
    /// the scratch pair, and the live bank-0 operand keeps its pending record
    /// with no commit. Before the fix this path always spilled the operand.
    #[test]
    fn non_deferred_destination_stores_from_the_stage_and_keeps_the_operand() {
        let mut cg = fresh();
        cg.state.pending_vec_store = Some((0, "ymm0", true));
        cg.emit_broadcast_i32x8_general(&[scalar()], &Some(Value(1)));
        let out = cg.state.out.buf.clone();
        assert_eq!(cg.state.pending_vec_store, Some((0, "ymm0", true)), "{out}");
        assert!(
            out.contains("vmovdqu %ymm1, "),
            "the destination is stored from the stage: {out}"
        );
        assert!(!out.contains("vmovdqu %ymm0"), "no operand commit: {out}");
    }

    /// A deferred destination takes the single pending slot. The live bank-0
    /// operand must be committed first, or its store obligation is lost.
    #[test]
    fn deferred_destination_commits_the_operand_then_takes_the_slot() {
        let mut cg = fresh();
        cg.state.pending_vec_store = Some((0, "ymm0", true));
        cg.state.vector_defer_values.insert(1);
        cg.emit_broadcast_i32x8_general(&[scalar()], &Some(Value(1)));
        let out = cg.state.out.buf.clone();
        assert_eq!(
            cg.state.pending_vec_store,
            Some((1, "ymm1", true)),
            "the destination owns the slot: {out}"
        );
        assert!(
            out.contains("vmovdqu %ymm0, "),
            "the operand must be committed before the slot is taken: {out}"
        );
        assert!(
            !out.contains("vmovdqu %ymm1, "),
            "a deferred dest is not stored: {out}"
        );
    }
}

#[cfg(test)]
mod cast256_low_half_tests {
    use super::*;
    use crate::backend::state::PendingVecMemfold;

    /// Emit `dest = cast256to128(arg0)` and return the emitted text.
    fn emit_cast(cg: &mut X86Codegen) -> String {
        cg.emit_intrinsic_impl(
            &Some(Value(2)),
            &IntrinsicOp::Cast256to128,
            &None,
            &[Operand::Value(Value(0))],
        );
        cg.state.out.buf.clone()
    }

    fn fold(val: u32, width: u32, mnemonic: &'static str) -> PendingVecMemfold {
        PendingVecMemfold {
            val,
            mem: "(%rdi)".to_string(),
            mnemonic,
            width,
        }
    }

    #[test]
    fn pending_256_bit_load_narrows_to_one_xmm_load() {
        // The low half of `vmovdqu (%rdi)` is a 16-byte load of the same
        // address: no 32-byte read, no full YMM register, no `vzeroupper`.
        let mut cg = X86Codegen::new();
        cg.reg_assignments.insert(2, PhysReg(24)); // xmm6 / ymm6
        cg.state.value_locations.insert(0, StackSlot(-64));
        cg.state.vector_values.extend([0, 2]);
        cg.state.pending_vec_memfold = Some(fold(0, 32, "vmovdqu"));
        let out = emit_cast(&mut cg);
        assert!(out.contains("vmovdqu (%rdi), %xmm0"), "{out}");
        assert!(!out.contains("ymm") && !out.contains("vextract"), "{out}");
        assert!(
            !crate::backend::x86_vzeroupper::writes_wide_register(&out),
            "{out}"
        );
        assert!(cg.state.pending_vec_memfold.is_none(), "{out}");
    }

    #[test]
    fn pending_256_bit_aligned_load_keeps_its_aligned_mnemonic() {
        // `vmovdqa` at 32-byte alignment is also 16-byte aligned, so the
        // narrowed form keeps the aligned mnemonic and stays legal.
        let mut cg = X86Codegen::new();
        cg.reg_assignments.insert(2, PhysReg(24));
        cg.state.value_locations.insert(0, StackSlot(-64));
        cg.state.vector_values.extend([0, 2]);
        cg.state.pending_vec_memfold = Some(fold(0, 32, "vmovdqa"));
        let out = emit_cast(&mut cg);
        assert!(out.contains("vmovdqa (%rdi), %xmm0"), "{out}");
        assert!(!out.contains("vextract"), "{out}");
    }

    #[test]
    fn register_home_reads_its_xmm_alias_without_extract() {
        // The low alias of `ymm5` is `xmm5`: a register-homed cast is a
        // register-to-register move at most, never a YMM copy plus extract.
        let mut cg = X86Codegen::new();
        cg.reg_assignments.insert(0, PhysReg(23)); // xmm5 / ymm5
        cg.reg_assignments.insert(2, PhysReg(24)); // xmm6 / ymm6
        cg.state.vector_values.extend([0, 2]);
        let out = emit_cast(&mut cg);
        assert!(out.contains("%xmm5"), "{out}");
        assert!(!out.contains("%ymm5") && !out.contains("vextract"), "{out}");
        assert!(
            !crate::backend::x86_vzeroupper::writes_wide_register(&out),
            "{out}"
        );
    }

    #[test]
    fn slot_resident_operand_reads_its_low_half_with_one_xmm_load() {
        // The dominant real shape: a 256-bit result spilled to its stack
        // slot. The cast reads the first 16 bytes of that slot directly; the
        // 32-byte reload and `vextractf128` are not needed.
        let mut cg = X86Codegen::new();
        cg.reg_assignments.insert(2, PhysReg(24)); // xmm6 / ymm6
        cg.state.value_locations.insert(0, StackSlot(-64));
        cg.state.vector_values.extend([0, 2]);
        let out = emit_cast(&mut cg);
        assert!(out.contains("vmovdqu -64(%rbp), %xmm0"), "{out}");
        assert!(!out.contains("ymm") && !out.contains("vextract"), "{out}");
        assert!(
            !crate::backend::x86_vzeroupper::writes_wide_register(&out),
            "{out}"
        );
    }

    #[test]
    fn live_ymm_claim_keeps_the_register_path() {
        // A value still held in a YMM register is authoritative. Memory may
        // be stale, so the cast must read the register (move-aside + extract),
        // never the slot.
        let mut cg = X86Codegen::new();
        cg.reg_assignments.insert(2, PhysReg(24));
        cg.state.value_locations.insert(0, StackSlot(-64));
        cg.state.vector_values.extend([0, 2]);
        cg.state.vec_claim_live_reg(0, "ymm3");
        let out = emit_cast(&mut cg);
        assert!(!out.contains("-64(%rbp)"), "{out}");
        assert!(out.contains("%ymm3") && out.contains("vextract"), "{out}");
    }

    #[test]
    fn fold_of_another_value_is_not_narrowed() {
        // A pending load belongs to one value only. Narrowing a different
        // operand would re-issue the wrong load.
        let mut cg = X86Codegen::new();
        cg.reg_assignments.insert(2, PhysReg(24));
        cg.state.value_locations.insert(0, StackSlot(-64));
        cg.state.value_locations.insert(7, StackSlot(-96));
        cg.state.vector_values.extend([0, 2, 7]);
        cg.state.pending_vec_memfold = Some(fold(7, 32, "vmovdqu"));
        let out = emit_cast(&mut cg);
        // The foreign pending load is materialised first (its own width-32
        // load, stored to its home), and the cast then reads value 0's slot.
        assert!(out.contains("vmovdqu (%rdi), %ymm0"), "{out}");
        assert!(!out.contains("(%rdi), %xmm0"), "{out}");
        assert!(out.contains("vmovdqu -64(%rbp), %xmm0"), "{out}");
        assert!(!out.contains("vextract"), "{out}");
        assert!(cg.state.pending_vec_memfold.is_none(), "{out}");
    }

    #[test]
    fn strict_recip_packed_f64x8_avoids_one_splat_aliasing_direct_dest() {
        let mut cg = X86Codegen::new();
        cg.avx2_enabled = true;
        cg.reg_assignments.insert(1, PhysReg(21)); // denom: xmm3
        cg.reg_assignments.insert(5, PhysReg(20)); // one_splat: ymm2
        cg.reg_assignments.insert(10, PhysReg(20)); // direct_dest: xmm2 (same family!)
        cg.state.vector_values.extend([1, 5]);
        cg.state.value_locations.insert(0, StackSlot(-16));
        cg.state.value_locations.insert(4, StackSlot(-64));
        cg.state.value_locations.insert(10, StackSlot(-80));
        cg.emit_intrinsic_impl(
            &Some(Value(10)),
            &IntrinsicOp::StrictRecipMulAddPackedF64x8,
            &None,
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Const(IrConst::I64(0)),
                Operand::Const(IrConst::I64(0)),
                Operand::Value(Value(4)),
                Operand::Value(Value(5)),
            ],
        );
        let out = cg.state.out.buf.clone();
        assert!(
            !out.contains("vdivpd %ymm0, %ymm2, %ymm0"),
            "one_splat in ymm2 aliases direct_dest xmm2 and was clobbered:\n{out}"
        );
        assert!(
            out.contains("vbroadcastsd"),
            "must broadcast 1.0 into ymm1 instead of reading clobbered ymm2:\n{out}"
        );
    }

    #[test]
    fn strict_recip_packed_f64x8_consumes_pending_vec_memfold_denom() {
        let mut cg = X86Codegen::new();
        cg.avx2_enabled = true;
        cg.state.vector_values.insert(1);
        cg.state.value_locations.insert(0, StackSlot(-16));
        cg.state.value_locations.insert(1, StackSlot(-112));
        cg.state.value_locations.insert(4, StackSlot(-64));
        cg.state.pending_vec_memfold = Some(PendingVecMemfold {
            val: 1,
            mem: "(%rdi)".to_string(),
            mnemonic: "vmovdqu",
            width: 32,
        });
        let args = [
            Operand::Value(Value(0)),
            Operand::Value(Value(1)),
            Operand::Const(IrConst::I64(0)),
            Operand::Const(IrConst::I64(0)),
            Operand::Value(Value(4)),
        ];
        cg.emit_strict_recip_packed_f64x8(None, &args);
        let out = cg.state.out.buf.clone();
        assert!(cg.state.pending_vec_memfold.is_none(), "{out}");
        assert!(
            out.contains("leaq (%rdi), %rax"),
            "must consume pending_vec_memfold (%rdi) for denom:\n{out}"
        );
        assert!(
            !out.contains("-112(%rbp)"),
            "must not read unmaterialized stack slot -112(%rbp):\n{out}"
        );
    }
}

#[cfg(test)]
mod avx_map_fma_memfold_dest_home_tests {
    use super::*;
    use crate::backend::state::PendingVecMemfold;

    fn lines_of(buf: &str) -> Vec<&str> {
        buf.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with('.'))
            .collect()
    }

    /// Loop accumulator `acc = fmsub(acc, scale, load(src + i))` where `%acc`
    /// (PHI, not in `vector_dying_values`) is coalesced onto `dest`'s YMM home:
    /// must emit one `vfmsub213ps MEM, %scale, %acc` with zero `vmovdqa` copies.
    #[test]
    fn fma213_memfold_updates_coalesced_dest_home_in_place() {
        let mut cg = X86Codegen::new();
        cg.avx2_enabled = true;
        cg.reg_assignments.insert(1, PhysReg(33)); // ymm15 (acc_phi)
        cg.reg_assignments.insert(2, PhysReg(32)); // ymm14 (scale)
        cg.reg_assignments.insert(4, PhysReg(33)); // ymm15 (dest coalesced)
        cg.state.pending_vec_memfold = Some(PendingVecMemfold {
            val: 3,
            mem: "(%rdi, %rdx, 4)".to_string(),
            mnemonic: "vmovdqu",
            width: 32,
        });
        let args = [
            Operand::Value(Value(1)),
            Operand::Value(Value(2)),
            Operand::Value(Value(3)),
        ];
        cg.emit_avx_map_fma(&Value(4), &args, "vfmsub132ps");
        assert!(cg.state.pending_vec_memfold.is_none());
        assert_eq!(
            lines_of(&cg.state.out.buf),
            vec!["vfmsub213ps (%rdi, %rdx, 4), %ymm14, %ymm15"]
        );
    }

    /// Dot-product / SAXPY loop `acc = fmadd(load(a + i), scale, acc)` where
    /// the addend `%acc` is coalesced onto `dest`'s YMM home: must emit one
    /// `vfmadd231ps MEM, %scale, %acc` with zero `vmovdqa` copies.
    #[test]
    fn fma231_memfold_updates_coalesced_dest_home_in_place() {
        let mut cg = X86Codegen::new();
        cg.avx2_enabled = true;
        cg.reg_assignments.insert(2, PhysReg(32)); // ymm14 (scale)
        cg.reg_assignments.insert(3, PhysReg(33)); // ymm15 (acc_phi)
        cg.reg_assignments.insert(4, PhysReg(33)); // ymm15 (dest coalesced)
        cg.state.pending_vec_memfold = Some(PendingVecMemfold {
            val: 1,
            mem: "(%rdi, %rdx, 4)".to_string(),
            mnemonic: "vmovdqu",
            width: 32,
        });
        let args = [
            Operand::Value(Value(1)),
            Operand::Value(Value(2)),
            Operand::Value(Value(3)),
        ];
        cg.emit_avx_map_fma(&Value(4), &args, "vfmadd132ps");
        assert!(cg.state.pending_vec_memfold.is_none());
        assert_eq!(
            lines_of(&cg.state.out.buf),
            vec!["vfmadd231ps (%rdi, %rdx, 4), %ymm14, %ymm15"]
        );
    }

    /// When `dest`'s home differs from the non-dying dst-operand AND from
    /// `src2`, staging directly into `dest`'s home saves the trailing copy.
    #[test]
    fn fma213_memfold_stages_directly_into_disjoint_dest_home() {
        let mut cg = X86Codegen::new();
        cg.avx2_enabled = true;
        cg.reg_assignments.insert(1, PhysReg(31)); // ymm13 (m0, live-out)
        cg.reg_assignments.insert(2, PhysReg(32)); // ymm14 (m1)
        cg.reg_assignments.insert(4, PhysReg(33)); // ymm15 (dest)
        cg.state.pending_vec_memfold = Some(PendingVecMemfold {
            val: 3,
            mem: "(%rdi)".to_string(),
            mnemonic: "vmovdqu",
            width: 32,
        });
        let args = [
            Operand::Value(Value(1)),
            Operand::Value(Value(2)),
            Operand::Value(Value(3)),
        ];
        cg.emit_avx_map_fma(&Value(4), &args, "vfmsub132ps");
        assert!(cg.state.pending_vec_memfold.is_none());
        assert_eq!(
            lines_of(&cg.state.out.buf),
            vec![
                "vmovdqa %ymm13, %ymm15",
                "vfmsub213ps (%rdi), %ymm14, %ymm15",
            ]
        );
    }

    /// When `dest`'s home holds `src2`, direct staging into `dest_home` would
    /// clobber `src2` before the FMA reads it; staging must use scratch instead
    /// (unless the commutative swap puts `dest_home` in `d_op`, which here
    /// `s_op` is the unhomed operand so only one order applies).
    #[test]
    fn fma213_memfold_does_not_clobber_src2_aliasing_dest_home() {
        let mut cg = X86Codegen::new();
        cg.avx2_enabled = true;
        cg.state.value_locations.insert(1, StackSlot(-64)); // m0 spilled
        cg.state.vector_values.insert(1);
        cg.reg_assignments.insert(2, PhysReg(32)); // ymm14 (m1 = src2)
        cg.reg_assignments.insert(4, PhysReg(32)); // ymm14 (dest == src2)
        cg.state.pending_vec_memfold = Some(PendingVecMemfold {
            val: 3,
            mem: "(%rdi)".to_string(),
            mnemonic: "vmovdqu",
            width: 32,
        });
        let args = [
            Operand::Value(Value(1)),
            Operand::Value(Value(2)),
            Operand::Value(Value(3)),
        ];
        cg.emit_avx_map_fma(&Value(4), &args, "vfmsub132ps");
        assert!(cg.state.pending_vec_memfold.is_none());
        assert_eq!(
            lines_of(&cg.state.out.buf),
            vec![
                "vmovdqu -64(%rbp), %ymm0",
                "vfmsub213ps (%rdi), %ymm14, %ymm0",
                "vmovdqa %ymm0, %ymm14",
            ]
        );
    }
}

#[cfg(test)]
mod prefix_scan_emitter_tests {
    use super::*;

    #[test]
    fn scan_extract_rejects_malformed_controls_before_emission() {
        let invalid = [
            Operand::Const(IrConst::I128((1i128 << 80) + 3)),
            Operand::Const(IrConst::I64((1i64 << 32) + 3)),
            Operand::Const(IrConst::I32(-1)),
            Operand::Const(IrConst::I32(4)),
            Operand::Const(IrConst::F64(0.0)),
            Operand::Value(Value(9)),
        ];
        let mut controls: Vec<Vec<Operand>> = invalid
            .into_iter()
            .map(|lane| vec![Operand::Value(Value(0)), lane])
            .collect();
        controls.extend([
            vec![],
            vec![Operand::Value(Value(0))],
            vec![
                Operand::Value(Value(0)),
                Operand::Const(IrConst::I32(0)),
                Operand::Const(IrConst::I32(1)),
            ],
        ]);
        for args in controls {
            for dest in [Some(Value(1)), None] {
                let mut cg = X86Codegen::new();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    cg.emit_intrinsic_impl(&dest, &IntrinsicOp::VecExtractLaneI32x4, &None, &args);
                }));
                assert!(result.is_err(), "malformed extract accepted: {args:?}");
                assert!(
                    cg.state.out.buf.is_empty(),
                    "malformed extract emitted partial code"
                );
            }
        }
    }

    #[test]
    fn scan_extract_lane_zero_is_one_movd_at_every_isa_level() {
        for (sse41, avx) in [(false, false), (true, false), (true, true)] {
            for lane in 0..4 {
                let mut cg = X86Codegen::new();
                cg.isa.sse41 = sse41;
                cg.avx2_enabled = avx;
                cg.reg_assignments.insert(0, PhysReg(24));
                cg.reg_assignments.insert(1, super::super::machinst::R12);
                cg.emit_intrinsic_impl(
                    &Some(Value(1)),
                    &IntrinsicOp::VecExtractLaneI32x4,
                    &None,
                    &[Operand::Value(Value(0)), Operand::Const(IrConst::I32(lane))],
                );
                let text = &cg.state.out.buf;
                if lane == 0 {
                    assert!(text.contains("movd %xmm6, %eax"), "{text}");
                    assert!(
                        !text.contains("pextrd") && !text.contains("pshufd"),
                        "{text}"
                    );
                } else if sse41 {
                    assert!(
                        text.contains(&format!("pextrd ${lane}, %xmm6, %eax")),
                        "{text}"
                    );
                } else {
                    assert!(
                        text.contains(&format!("pshufd ${}, %xmm6, %xmm0", lane * 85)),
                        "{text}"
                    );
                }
            }
        }
    }

    #[test]
    fn scan_sse2_deferred_byte_shift_must_not_emit_vex() {
        let mut cg = X86Codegen::new();
        cg.state.value_locations.insert(0, StackSlot(-32));
        cg.state.value_locations.insert(1, StackSlot(-48));
        cg.state.vector_values.extend([0, 1]);
        cg.state.sse_last_store_reg = true;
        cg.state.sse_last_store_val = Some(0);
        cg.state.sse_last_store_reg_name = Some("xmm0");
        cg.state.pending_vec_store = Some((0, "xmm0", false));
        cg.emit_sse_shift_imm_128(
            &Value(1),
            &[Operand::Value(Value(0)), Operand::Const(IrConst::I32(4))],
            "pslldq",
            16,
        );
        let text = &cg.state.out.buf;
        assert!(text.contains("pslldq $4, %xmm0"), "{text}");
        assert!(
            !text.lines().any(|line| line.trim_start().starts_with('v')),
            "SSE2 emitted VEX: {text}"
        );
    }

    #[test]
    fn scan_widening_offsets_fail_closed_without_truncation() {
        for args in [
            vec![
                Operand::Value(Value(0)),
                Operand::Const(IrConst::I128((1i128 << 80) + 8)),
            ],
            vec![
                Operand::Value(Value(0)),
                Operand::Const(IrConst::I64(0)),
                Operand::Const(IrConst::I128((1i128 << 80) + 8)),
            ],
            vec![
                Operand::Value(Value(0)),
                Operand::Const(IrConst::I64(0)),
                Operand::Value(Value(2)),
            ],
        ] {
            let mut cg = X86Codegen::new();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                cg.emit_intrinsic_impl(
                    &Some(Value(1)),
                    &IntrinsicOp::VecLoadWidenU16ToI32x4,
                    &None,
                    &args,
                );
            }));
            assert!(
                result.is_err(),
                "malformed offset/displacement accepted: {args:?}"
            );
            assert!(
                cg.state.out.buf.is_empty(),
                "malformed intrinsic emitted a partial result"
            );
        }
    }

    #[test]
    fn scan_shuffle_controls_reject_malformed_masks_before_emission() {
        for mask in [
            Operand::Const(IrConst::I128((1i128 << 80) + 0xe4)),
            Operand::Const(IrConst::I64((1i64 << 32) + 0xe4)),
            Operand::Const(IrConst::I32(-1)),
            Operand::Const(IrConst::I64(256)),
            Operand::Const(IrConst::F64(0.0)),
            Operand::Value(Value(9)),
        ] {
            let mut cg = X86Codegen::new();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                cg.emit_intrinsic_impl(
                    &Some(Value(1)),
                    &IntrinsicOp::VecShufdI32x4,
                    &None,
                    &[Operand::Value(Value(0)), mask],
                );
            }));
            assert!(result.is_err());
            assert!(
                cg.state.out.buf.is_empty(),
                "malformed mask emitted a partial result"
            );
        }
    }

    #[test]
    fn scan_halfword_loads_are_exact_and_home_direct_at_both_isa_levels() {
        for signed in [false, true] {
            for (sse41, avx) in [(false, false), (true, false), (true, true)] {
                let mut cg = X86Codegen::new();
                cg.isa.sse41 = sse41;
                cg.avx2_enabled = avx;
                cg.reg_assignments.insert(0, super::super::machinst::R12);
                cg.reg_assignments.insert(1, super::super::machinst::R13);
                cg.reg_assignments.insert(2, PhysReg(24));
                cg.emit_intrinsic_impl(
                    &Some(Value(2)),
                    &if signed {
                        IntrinsicOp::VecLoadWidenI16ToI32x4
                    } else {
                        IntrinsicOp::VecLoadWidenU16ToI32x4
                    },
                    &None,
                    &[Operand::Value(Value(0)), Operand::Value(Value(1))],
                );
                let text = &cg.state.out.buf;
                if sse41 {
                    assert!(
                        text.contains(if signed { "pmovsxwd" } else { "pmovzxwd" }),
                        "{text}"
                    );
                } else {
                    assert!(
                        text.contains("movq ") && text.contains("punpcklwd %xmm6, %xmm6"),
                        "{text}"
                    );
                    assert!(
                        text.contains(if signed { "psrad $16" } else { "psrld $16" }),
                        "{text}"
                    );
                }
                assert!(
                    !text.contains("movdqu") && !text.contains("(%rbp)"),
                    "wide read/spill: {text}"
                );
                assert!(cg.state.vector_values.contains(&2));
            }
        }
    }
}
