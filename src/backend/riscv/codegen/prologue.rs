//! RiscvCodegen: prologue/epilogue and stack frame operations.

use super::emit::{
    CALL_TEMP_CALLEE_SAVED, RISCV_ARG_REGS, RISCV_CALLEE_SAVED, RiscvCodegen, callee_saved_name,
    collect_inline_asm_callee_saved_riscv,
};
use crate::backend::call_abi::{ParamClass, classify_params};
use crate::backend::generation::{ParamAllocaIndex, calculate_stack_space_common};
use crate::backend::state::StackSlot;
use crate::common::types::IrType;
use crate::ir::reexports::IrFunction;

impl RiscvCodegen {
    // ---- calculate_stack_space ----

    /// IR-level eligibility for the caller-saved (a0–a7) register pool.
    ///
    /// Thin policy wrapper over [`Self::riscv_call_free_ir`]: the pool may open
    /// only for a function that cannot emit any `call` at all, so the hidden
    /// dynamic-TLS resolver disqualifies it like every other call.
    fn riscv_caller_pool_eligible(&self, func: &IrFunction) -> bool {
        if std::env::var_os("CCC_NO_RISCV_CALLER_POOL").is_some() {
            return false;
        }
        self.riscv_call_free_ir(func, false)
    }

    /// IR-level proof that `func` emits no `call` other than -- when
    /// `allow_dynamic_tls` is set -- the hidden dynamic-TLS resolver.
    ///
    /// The Phase-2 allocator homes only non-call-spanning values in the
    /// caller-saved pool, which makes every IR-visible call safe (the same
    /// model x86-64/i686/AArch64 already run).  What the shared liveness
    /// cannot see on RISC-V are EMITTER-side a-register clobberers that are
    /// not IR call points: the F128 soft-float helper sequences, the i128
    /// helper calls, libm calls from the RoundScalar intrinsics, and the
    /// a2–a5 scratch usage inside the atomic RMW sequences.  A call-free
    /// function therefore contains only instructions whose emitters touch
    /// t-regs and s-regs exclusively, over scalar (<=64-bit integer /
    /// F32/F64/Ptr) types.  Anything else keeps the pure callee-saved pool.
    ///
    /// This is an allowlist, never a denylist, and that is load-bearing: any
    /// IR variant not explicitly proven call-free falls into `_ => false`.  A
    /// future lowering that emits a libcall therefore CLOSES these
    /// optimizations instead of silently opening them, which is exactly how a
    /// value parked in `a0` would otherwise be destroyed underneath its last
    /// use.
    ///
    /// `allow_dynamic_tls` is the only difference between the two callers.  A
    /// GD/LD `GlobalAddr` is itself a hidden call, so the register pool must
    /// reject it outright; the TLS optimizations exist to serve precisely that
    /// one call and so permit it while still rejecting every other libcall.
    fn riscv_call_free_ir(&self, func: &IrFunction, allow_dynamic_tls: bool) -> bool {
        self.riscv_emitter_safe_ir(func, allow_dynamic_tls, false)
    }

    /// The caller-saved (a0-a7) pool for a function WITH calls.
    ///
    /// Every call must be an ordinary direct or indirect call of scalar
    /// arguments and result (`allow_calls` of `riscv_emitter_safe_ir`): the
    /// allocator sees it as a call point, so a value live across it takes a
    /// callee-saved home, and `collect_call_arg_values` gives each argument
    /// the depth of the staging writes that precede its read (the indirect
    /// target too: it is read after the staging), so no argument sits in an
    /// a-register written before it.  Everything else is the call-free
    /// allowlist: emitters that touch t- and s-registers only.  The
    /// parameters must be read in the entry prefix, which the allocator's
    /// entry guard takes as given.
    fn riscv_call_pool_eligible(&self, func: &IrFunction) -> bool {
        std::env::var_os("CCC_NO_RISCV_CALLER_POOL").is_none()
            && self.riscv_emitter_safe_ir(func, false, true)
            && crate::backend::regalloc::riscv_params_in_entry_prefix(func)
    }

    /// Whether every call of `func` will be emitted as a sibling call --
    /// the block-tail shape the generation driver arms
    /// (`sibcall_function_use_counts` + `sibcall_block_hint`, the exact
    /// inputs it uses) and `sibcall_abi_admits` -- with scalar arguments and
    /// result, so neither the argument setup nor the result path calls a
    /// helper.  Such a function never needs ra saved: each tail is a bare
    /// `tail`.  (`emit_call_instruction_impl` guards ra around any call
    /// emitted after all.)
    fn every_call_is_sibling(&self, func: &IrFunction) -> bool {
        use crate::ir::reexports::Instruction;
        let Some(counts) = crate::backend::generation::sibcall_function_use_counts(
            func,
            &self.state.incoming_byval_slots,
        ) else {
            return false;
        };
        for block in &func.blocks {
            let hint = crate::backend::generation::sibcall_block_hint(block, &counts);
            for (idx, inst) in block.instructions.iter().enumerate() {
                let info = match inst {
                    Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } => info,
                    _ => continue,
                };
                if hint.map(|h| h.instruction_index) != Some(idx)
                    || !self.sibcall_abi_admits(info)
                    || !info
                        .arg_types
                        .iter()
                        .all(|&t| super::calls::rv_sibcall_scalar(t))
                    || !(info.return_type == IrType::Void
                        || super::calls::rv_sibcall_scalar(info.return_type))
                {
                    return false;
                }
            }
        }
        true
    }

    /// The allowlist behind [`Self::riscv_call_free_ir`]; with `allow_calls`
    /// it also admits ordinary calls of scalar arguments and result
    /// (`riscv_call_pool_eligible`).  Calls returning twice stay out: their
    /// second return resumes with whatever the a-registers hold.
    fn riscv_emitter_safe_ir(
        &self,
        func: &IrFunction,
        allow_dynamic_tls: bool,
        allow_calls: bool,
    ) -> bool {
        use crate::ir::reexports::{Instruction, IrConst, Operand};
        let scalar = |ty: &IrType| {
            matches!(
                ty,
                IrType::I8
                    | IrType::I16
                    | IrType::I32
                    | IrType::I64
                    | IrType::U8
                    | IrType::U16
                    | IrType::U32
                    | IrType::U64
                    | IrType::F32
                    | IrType::F64
                    | IrType::Ptr
            )
        };
        for block in &func.blocks {
            for inst in &block.instructions {
                match inst {
                    Instruction::BinOp { ty, .. }
                    | Instruction::UnaryOp { ty, .. }
                    | Instruction::Cmp { ty, .. }
                    | Instruction::Load { ty, .. }
                    | Instruction::Store { ty, .. }
                    | Instruction::Select { ty, .. }
                    | Instruction::ParamRef { ty, .. }
                    | Instruction::Alloca { ty, .. } => {
                        if !scalar(ty) {
                            return false;
                        }
                    }
                    Instruction::Cast { from_ty, to_ty, .. } => {
                        if !scalar(from_ty) || !scalar(to_ty) {
                            return false;
                        }
                    }
                    // A Copy has no type of its own; a widened or 128-bit
                    // constant always flows through a typed producer, but
                    // the F128/I128 constant CARRIERS are checked here so a
                    // bare const copy cannot slip through.
                    Instruction::Copy { src, .. } => {
                        if let Operand::Const(c) = src {
                            if matches!(c, IrConst::LongDouble(..) | IrConst::I128(..)) {
                                return false;
                            }
                        }
                    }
                    Instruction::GetElementPtr { .. }
                    | Instruction::LabelAddr { .. }
                    | Instruction::GetStaticChain { .. }
                    | Instruction::SetStaticChain { .. } => {}
                    // Atomic loads and stores (any width but 16 bytes) and
                    // word/doubleword AMOs and LR/SC loops write t0-t4 and
                    // read their operands in place (`atomics.rs`); fences
                    // touch no register.  The sub-word RMW/CAS loops write
                    // a2-a5 and 16-byte atomics call libatomic: both keep
                    // the callee-saved pool.
                    Instruction::AtomicLoad { ty, .. } | Instruction::AtomicStore { ty, .. } => {
                        if !scalar(ty) {
                            return false;
                        }
                    }
                    Instruction::AtomicRmw { ty, .. } | Instruction::AtomicCmpxchg { ty, .. } => {
                        if !scalar(ty) || Self::is_subword_type(*ty) {
                            return false;
                        }
                    }
                    Instruction::Fence { .. } => {}
                    // Scalar FP intrinsics that lower inline on t0 and
                    // ft0-ft2 (`fsqrt.d`, `fabs.d`, `fsgnj.d`, `fmadd.d`):
                    // no call, no a-register.  The rounding family calls
                    // libm and stays out.
                    Instruction::Intrinsic { op, .. } if riscv_call_free_scalar_intrinsic(op) => {}
                    Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. }
                        if allow_calls
                            && !crate::backend::liveness::is_returns_twice_call(inst)
                            && !info.is_sret
                            && info.arg_types.len() == info.args.len()
                            && info.arg_types.iter().all(scalar)
                            && (info.return_type == IrType::Void || scalar(&info.return_type)) => {}
                    Instruction::GlobalAddr { name, .. } => {
                        if !allow_dynamic_tls
                            && self.state.tls_symbols.contains(name)
                            && matches!(
                                self.state.tls_model(name),
                                crate::ir::reexports::TlsModel::GlobalDynamic
                                    | crate::ir::reexports::TlsModel::LocalDynamic
                            )
                        {
                            return false;
                        }
                    }
                    // Everything else (calls, inline asm, memcpys, sub-word
                    // and 16-byte atomic RMW/CAS,
                    // intrinsics, varargs, F128/i128 carriers, non-local
                    // goto plumbing, dynamic allocas) keeps the pure
                    // callee-saved pool.
                    _ => return false,
                }
            }
        }
        true
    }

    pub(super) fn calculate_stack_space_impl(&mut self, func: &IrFunction) -> i64 {
        // Clz/Ctz/Popcount on ≤32-bit integer types produce results in
        // [0, bitwidth] — the count is built from 0 upward in a full 64-bit
        // register — so their I32→I64 widening casts skip the `sext.w`
        // (see cast_ops and the x86-64 bitop_nonneg_values design this
        // transfers).
        {
            let mut nonneg = crate::common::fx_hash::FxHashSet::default();
            for block in &func.blocks {
                for inst in &block.instructions {
                    if let crate::ir::reexports::Instruction::UnaryOp { dest, op, ty, .. } = inst {
                        if matches!(
                            op,
                            crate::ir::reexports::IrUnaryOp::Clz
                                | crate::ir::reexports::IrUnaryOp::ClzNonZero
                                | crate::ir::reexports::IrUnaryOp::Ctz
                                | crate::ir::reexports::IrUnaryOp::CtzNonZero
                                | crate::ir::reexports::IrUnaryOp::Popcount
                        ) && !ty.is_float()
                            && ty.size() <= 4
                        {
                            nonneg.insert(dest.0);
                        }
                    }
                }
            }
            self.bitop_nonneg_values = nonneg;
        }

        // For variadic functions, count the actual GP registers used by named
        // parameters. A struct that occupies 2 GP regs counts as 2, not 1.
        // This is critical for va_start to correctly point to the first variadic arg.
        if func.is_variadic {
            // Named parameters classify as named even in a variadic
            // function: floats in FP registers, 2×XLEN arguments without
            // even-register rounding (psABI; GCC and Clang alike).
            let classification =
                crate::backend::call_abi::classify_params_full(func, &self.call_abi_config_impl());
            // Use the effective GP register index (includes alignment gaps for I128/F128 pairs)
            // rather than summing gp_reg_count(), so we correctly skip over alignment padding.
            self.va_named_gp_count = classification.int_reg_idx.min(8);
            // Track stack bytes consumed by named params that overflowed to the caller's stack.
            self.va_named_stack_bytes =
                crate::backend::call_abi::named_params_stack_bytes(&classification.classes);
            self.is_variadic = true;
        } else {
            self.is_variadic = false;
        }

        // Run register allocator BEFORE stack space computation so we can
        // skip allocating stack slots for values assigned to registers.
        //
        // For functions with inline asm, collect callee-saved registers that are
        // clobbered or used as explicit constraints, then filter them from the
        // allocation pool. This allows register allocation to proceed using the
        // remaining registers, rather than disabling it entirely. Many kernel
        // functions contain inline asm from inlined spin_lock/spin_unlock; without
        // this, they get no register allocation and enormous stack frames (4KB+),
        // causing kernel stack overflows.
        let mut asm_clobbered_regs: Vec<crate::backend::regalloc::PhysReg> = Vec::new();
        collect_inline_asm_callee_saved_riscv(func, &mut asm_clobbered_regs);

        // Build the full set of available callee-saved registers.
        // All of s1-s11 are available for register allocation since call argument
        // staging now uses only caller-saved t3/t4/t5 (no s-register staging).
        let mut all_available: Vec<crate::backend::regalloc::PhysReg> = RISCV_CALLEE_SAVED.to_vec();
        for &reg in CALL_TEMP_CALLEE_SAVED.iter() {
            all_available.push(reg);
        }

        let mut available_regs =
            crate::backend::generation::filter_available_regs(&all_available, &asm_clobbered_regs);
        // A nested function leaving through a nonlocal `goto` never runs its
        // epilogue's restores (see `leaves_through_nonlocal_goto`).
        if self.state.disable_regalloc
            || crate::backend::generation::leaves_through_nonlocal_goto(func)
        {
            available_regs.clear();
        }
        // Caller-saved Phase-2 pool: a0–a7 for emitter-safe functions (see
        // riscv_caller_pool_eligible).  The allocator only homes non-
        // call-spanning values there, and its call_arg_regs wave split keeps
        // argument-consumed values out of the staging targets, so the call
        // argument staging (which writes a0–a7 in ABI order) can never pull
        // a live value out from under a later argument.  t-regs stay reserved
        // as emitter scratch (t0 acc / t1 secondary / t2 static chain and
        // indirect-call target / t3–t5 call staging / t6 jump tables).
        //
        // A function with calls opens the same pool on the conditions of
        // `riscv_call_pool_eligible`: the allocator keeps call-spanning
        // values out of it, and the staging-hazard depths keep each argument
        // out of the a-registers its staging writes first.
        let caller_saved_regs: Vec<crate::backend::regalloc::PhysReg> =
            if !self.state.disable_regalloc
                && !self.is_variadic
                && !func.uses_sret
                && ((self.riscv_caller_pool_eligible(func)
                    // The entry-prefix write guard is computed from block 0
                    // alone; opening the pool is only sound when every
                    // ParamRef really sits in that entry prefix
                    // (generation's lowering contract).  Belt and
                    // suspenders: refuse the pool outright otherwise.  Also
                    // re-asserts call-freeness.
                    && crate::backend::regalloc::riscv_param_caller_homes_safe_with_config(
                        func,
                        &self.state.ra_config,
                    ))
                    || self.riscv_call_pool_eligible(func))
            {
                (12..=19).map(crate::backend::regalloc::PhysReg).collect()
            } else {
                Vec::new()
            };
        let call_arg_regs = caller_saved_regs.clone();
        let (
            mut reg_assigned,
            cached_liveness,
            _caller_save_spans,
            accumulator_assignments,
            _ra_eligible,
        ) = crate::backend::generation::run_regalloc_and_merge_clobbers_ex(
            func,
            available_regs,
            caller_saved_regs,
            &asm_clobbered_regs,
            &mut self.reg_assignments,
            &mut self.used_callee_saved,
            true, // RISC-V asm emitter checks reg_assignments for inline asm operands
            None,
            call_arg_regs,
            Vec::new(),
            // RISC-V folds constant-offset GEPs against register bases (`imm12(base)`);
            // extend base intervals to the consuming Load/Store instructions.
            crate::backend::generation::collect_gep_fold_base_links(func),
            (1u8..=19)
                .map(crate::backend::regalloc::PhysReg)
                .filter(|&r| super::emit::riscv_const_fold_base_reg(r))
                .collect(),
            &self.state.ra_config,
            // Not alias-aware yet: ignored scratch map keeps the pre-alias freshness behavior.
            &mut crate::common::fx_hash::FxHashMap::default(),
        );

        // The hidden dynamic-TLS resolver is this function's ONLY call, so its
        // result cannot be live across a call and nothing later can clobber it:
        // home it in a0 and drop the otherwise artificial s-register relay from
        // the dominant address/load shapes.  Other values stay in the pure
        // callee-saved pool.
        //
        // `riscv_call_free_ir(func, true)` is what makes "nothing later can
        // clobber it" true.  It rejects the emitter-side a-register clobberers
        // that are NOT IR call points -- the i128 helper calls, the F128
        // soft-float sequences, the libm intrinsic calls, the atomic RMW a2-a5
        // scratch -- every one of which would otherwise destroy a0 between the
        // resolver and the value's last use.  sret and variadic are excluded
        // for the same reason both frame gates exclude them: each gives a0 an
        // ABI meaning of its own.
        let dynamic_tls_dests: Vec<u32> = func
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .filter_map(|inst| match inst {
                crate::ir::reexports::Instruction::GlobalAddr { dest, name }
                    if self.state.tls_symbols.contains(name)
                        && matches!(
                            self.state.tls_model(name),
                            crate::ir::reexports::TlsModel::GlobalDynamic
                                | crate::ir::reexports::TlsModel::LocalDynamic
                        ) =>
                {
                    Some(dest.0)
                }
                _ => None,
            })
            .collect();
        // Computed here, with the frame size, and consumed by the RA-only frame
        // gate in `emit_prologue_impl`, so the a0 homing and the frame shape can
        // never disagree about what counts as a call.
        self.tls_resolver_only =
            !dynamic_tls_dests.is_empty() && self.riscv_call_free_ir(func, true);
        if self.tls_resolver_only
            && dynamic_tls_dests.len() == 1
            && !func.uses_sret
            && !self.is_variadic
        {
            let dest = dynamic_tls_dests[0];
            let a0 = crate::backend::regalloc::PhysReg(12);
            // a0 is absent from `available_regs` (s1-s11 only) and becomes
            // allocatable solely through `caller_saved_regs`, which stays closed
            // for any dynamic-TLS function because `riscv_caller_pool_eligible`
            // passes `allow_dynamic_tls = false`.  Assert that invariant instead
            // of trusting it: were the pool ever opened here, two values would
            // silently share a0.
            debug_assert!(
                !self.reg_assignments.values().any(|&reg| reg == a0),
                "a0 must be free before the TLS resolver result is homed there"
            );
            let old = self.reg_assignments.insert(dest, a0);
            reg_assigned.insert(dest, a0);
            // Release the displaced callee-saved home only once nothing else
            // still occupies it, so the frame never under-reserves a save slot.
            if let Some(old) = old
                && !self.reg_assignments.values().any(|&reg| reg == old)
            {
                self.used_callee_saved.retain(|&reg| reg != old);
            }
            // In the dominant single-load return shape (`GlobalAddr` -> `Load`
            // -> `Return`), the address dies at the load and the loaded 64-bit
            // scalar is returned directly in a0. Home the load destination in
            // a0 too so it neither claims a callee-saved register nor forces a
            // full s0 frame over the minimal ra-only frame.
            if func.blocks.len() == 1
                && let [
                    crate::ir::reexports::Instruction::GlobalAddr { dest: ga_dest, .. },
                    crate::ir::reexports::Instruction::Load {
                        dest: load_dest,
                        ptr,
                        ty,
                        ..
                    },
                ] = func.blocks[0].instructions.as_slice()
                && ga_dest.0 == dest
                && ptr.0 == dest
                && matches!(ty, IrType::I64 | IrType::U64 | IrType::Ptr)
                && matches!(
                    func.blocks[0].terminator,
                    crate::ir::reexports::Terminator::Return(Some(
                        crate::ir::reexports::Operand::Value(ret_val)
                    )) if ret_val.0 == load_dest.0
                )
            {
                let old_load = self.reg_assignments.insert(load_dest.0, a0);
                reg_assigned.insert(load_dest.0, a0);
                if let Some(old_load) = old_load
                    && !self.reg_assignments.values().any(|&reg| reg == old_load)
                {
                    self.used_callee_saved.retain(|&reg| reg != old_load);
                }
            }
        }

        self.state.ra_accumulator_values =
            accumulator_assignments.iter().map(|a| a.value_id).collect();
        // Store function pointer for consumer-side definition lookups
        // (operand_to_t0's no-home hard gate), mirroring the x86-64 backend.
        self.current_func = Some(func as *const IrFunction);
        let space = calculate_stack_space_common(
            &mut self.state,
            func,
            16,
            |space, alloc_size, align| {
                // RISC-V uses negative offsets from s0 (frame pointer)
                // Honor alignment: round up space to alignment boundary before allocating
                let effective_align = if align > 0 { align.max(8) } else { 8 };
                let alloc = ((alloc_size + 7) & !7).max(8);
                let new_space =
                    ((space + alloc + effective_align - 1) / effective_align) * effective_align;
                (-new_space, new_space)
            },
            &reg_assigned,
            &RISCV_CALLEE_SAVED,
            cached_liveness,
        );

        // A flattened float struct result: the body writes it through the
        // hidden return pointer, which is homed as the address of this
        // private buffer (below the slots, above the callee saves); the
        // return loads fa0/fa1/a0 from it.
        let mut space = space;
        self.fp_ret_buffer = crate::backend::call_abi::hidden_fp_agg_return(
            func.uses_sret,
            func.params.first().and_then(|p| p.fp_agg_class),
        )
        .map(|class| {
            let bytes = crate::backend::call_abi::fp_agg_return_buffer_bytes(class) as i64;
            space = (space + bytes + 15) & !15;
            (-space, class)
        });

        // No value slot, alloca or return buffer below the frame record:
        // nothing in the body addresses the frame through s0 (one of the
        // conditions of the frame-pointer-free frame, `fp_less_frame`).
        self.slot_free = space == 16 && self.fp_ret_buffer.is_none();

        // Add space for saving callee-saved registers.
        // Each callee-saved register needs 8 bytes on the stack.
        let callee_save_space = (self.used_callee_saved.len() as i64) * 8;
        space + callee_save_space
    }

    /// The frame-pointer-free frame (`fp_less_frame`): ra above the
    /// callee-saved registers, everything sp-relative, `size` bytes --
    /// GCC's and Clang's -O2 shape.
    ///
    /// Requirements, each load-bearing:
    /// * frame-pointer omission requested and possible (`omit_frame_pointer`:
    ///   not `-fno-omit-frame-pointer`, no `__builtin_frame_address`, no
    ///   dynamic alloca, no frame-pointer inline asm);
    /// * no slot, alloca or return buffer (`slot_free`): the body never
    ///   addresses the frame through s0;
    /// * neither variadic (the save area sits above s0) nor sret, and no
    ///   parameter on the stack (read s0-relative);
    /// * the emitter-safe allowlist with plain scalar calls
    ///   (`riscv_emitter_safe_ir`): no intrinsic, inline asm or nonlocal-goto
    ///   plumbing reads s0;
    /// * no call passes stack arguments: sp never moves inside the body, so
    ///   the CFA stays `sp + size` at every call an unwinder may walk out of.
    fn fp_less_frame_ok(&self, func: &IrFunction) -> bool {
        use crate::ir::reexports::Instruction;
        let config = self.call_abi_config_impl();
        self.state.omit_frame_pointer
            && self.slot_free
            && !self.is_variadic
            && !func.uses_sret
            && !self.state.has_dyn_alloca
            && Self::fits_imm12(self.fp_less_frame_size())
            && !classify_params(func, &config)
                .iter()
                .any(|c| !matches!(c, ParamClass::IntReg { .. } | ParamClass::FloatReg { .. }))
            && self.riscv_emitter_safe_ir(func, true, true)
            && func.blocks.iter().all(|block| {
                block.instructions.iter().all(|inst| match inst {
                    Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } => {
                        !crate::backend::call_abi::classify_call_args(
                            &info.args,
                            &info.arg_types,
                            &info.struct_arg_sizes,
                            &info.struct_arg_aligns,
                            &info.struct_arg_classes,
                            &info.struct_arg_fp_agg_classes,
                            &info.struct_arg_is_f128_sse,
                            info.is_variadic.then_some(info.num_fixed_args),
                            &config,
                        )
                        .iter()
                        .any(crate::backend::call_abi::CallArgClass::is_stack)
                    }
                    _ => true,
                })
            })
    }

    /// The `fp_less_frame` size: ra plus the callee-saved registers,
    /// 16-byte aligned.
    fn fp_less_frame_size(&self) -> i64 {
        (8 + 8 * self.used_callee_saved.len() as i64 + 15) & !15
    }

    /// The `fp_less_frame` prologue: `addi sp, sp, -size`, ra at the top,
    /// callee-saved registers from sp upward, each with its CFA row (the CFA
    /// is `sp + size` throughout the body).
    fn emit_fp_less_prologue(&mut self) {
        let size = self.fp_less_frame_size();
        self.state
            .emit_fmt(format_args!("    addi sp, sp, -{}", size));
        if self.state.emit_cfi {
            self.state
                .emit_fmt(format_args!("    .cfi_def_cfa_offset {}", size));
        }
        self.state
            .emit_fmt(format_args!("    sd ra, {}(sp)", size - 8));
        if self.state.emit_cfi {
            self.state.emit("    .cfi_offset ra, -8");
        }
        let used_regs = self.used_callee_saved.clone();
        for (i, &reg) in used_regs.iter().enumerate() {
            let offset = i as i64 * 8;
            let reg_name = callee_saved_name(reg);
            self.state
                .emit_fmt(format_args!("    sd {}, {}(sp)", reg_name, offset));
            if self.state.emit_cfi {
                self.state.emit_fmt(format_args!(
                    "    .cfi_offset {}, {}",
                    reg_name,
                    offset - size
                ));
            }
        }
    }

    /// The `fp_less_frame` epilogue (no `ret`).
    fn emit_fp_less_epilogue(&mut self) {
        let size = self.fp_less_frame_size();
        let used_regs = self.used_callee_saved.clone();
        for (i, &reg) in used_regs.iter().enumerate() {
            self.state.emit_fmt(format_args!(
                "    ld {}, {}(sp)",
                callee_saved_name(reg),
                i as i64 * 8
            ));
        }
        self.state
            .emit_fmt(format_args!("    ld ra, {}(sp)", size - 8));
        self.state
            .emit_fmt(format_args!("    addi sp, sp, {}", size));
    }

    // ---- aligned_frame_size ----

    pub(super) fn aligned_frame_size_impl(&self, raw_space: i64) -> i64 {
        (raw_space + 15) & !15
    }

    // ---- emit_prologue ----

    pub(super) fn emit_prologue_impl(&mut self, func: &IrFunction, frame_size: i64) {
        self.current_return_type = func.return_type;
        self.func_ret_is_f128_sse = func.ret_is_f128_sse;
        self.current_frame_size = frame_size;
        // The general registers the closing `ret` hands back, for the text
        // peephole's liveness (the x86 backend's `# LCCC_RET_*` contract):
        // without it a0 and a1 both count as read at every `ret`, so a value
        // the allocator homed in a1 and wrote there on the way out survived
        // as a dead write in every single-register function.  FP results
        // travel in fa0/fa1; a flattened FP struct (hidden sret buffer),
        // 2xXLEN scalars, long double and anything unclassified keep both.
        let ret_regs = if func.is_naked || func.uses_sret || self.fp_ret_buffer.is_some() {
            "a0 a1"
        } else {
            match func.return_type {
                IrType::Void | IrType::F32 | IrType::F64 => "-",
                IrType::I8
                | IrType::U8
                | IrType::I16
                | IrType::U16
                | IrType::I32
                | IrType::U32
                | IrType::I64
                | IrType::U64
                | IrType::Ptr => "a0",
                _ => "a0 a1",
            }
        };
        self.state
            .emit_fmt(format_args!("    # lccc-ret-regs {ret_regs}"));
        self.emit_arg_extension_marker(func);
        // Frameless leaf: the 16-byte frame is EXACTLY the ra/s0 save
        // reservation (no slots, no allocas, no callee saves) plus
        // call-free plus every parameter in a register — there is NOTHING
        // to set up: sp stays where the caller left it, ra/s0 are
        // untouched, and the closing `ret` returns directly.  Stack-passed
        // parameters would need s0 == entry sp, so they disqualify.
        // (frame_size floors at 16 because the stack-space computation
        // always reserves room for the ra/s0 saves the frameless form
        // no longer makes; anything above 16 means real frame content.)
        self.frameless_leaf = frame_size == 16
            && !self.is_variadic
            && !func.uses_sret
            // `riscv_caller_pool_eligible` is an allowlist that rejects every
            // call-shaped instruction and every dynamic-TLS `GlobalAddr`, so it
            // already implies call-freeness.  That matters here: without a
            // prologue the return address stays in `ra`, so any call -- including
            // the hidden dynamic-TLS resolver -- would clobber it before the
            // closing `ret`.  The one exception: every call a sibling call
            // (`every_call_is_sibling`), which leaves through `tail` with ra
            // untouched.
            && (self.riscv_caller_pool_eligible(func)
                || (self.every_call_is_sibling(func)
                    && self.riscv_emitter_safe_ir(func, false, true)))
            && {
                let config = self.call_abi_config_impl();
                let classes = crate::backend::call_abi::classify_params(func, &config);
                !classes.iter().any(|c| {
                    matches!(
                        c,
                        crate::backend::call_abi::ParamClass::StackScalar { .. }
                            | crate::backend::call_abi::ParamClass::I128Stack { .. }
                            | crate::backend::call_abi::ParamClass::F128Stack { .. }
                            | crate::backend::call_abi::ParamClass::F128AlwaysStack { .. }
                            | crate::backend::call_abi::ParamClass::StructStack { .. }
                            | crate::backend::call_abi::ParamClass::StructSplitRegStack { .. }
                    )
                })
            };
        // Minimal RA-only frame: byte-for-byte clang 23.1.3's shape for a
        // function whose only call is the dynamic-TLS resolver (`addi sp,sp,-16`
        // / `sd ra,8(sp)`, no `s0` setup, resolver call, `ld ra,8(sp)` /
        // `addi sp,sp,16`).  `tls_resolver_only` carries the call-free allowlist
        // proof computed with the frame size, and that proof is load-bearing:
        // `__builtin_frame_address`/`__builtin_return_address` lower to
        // `mv t0, s0` / `ld t0, -8(s0)`, so a frame that never establishes `s0`
        // would silently read the CALLER's frame -- and could fault outright on
        // the load if the caller left no frame pointer at all.  The allowlist
        // rejects every intrinsic, closing that hazard by construction instead
        // of by enumerating builtin opcodes.
        self.ra_only_frame = frame_size == 16
            && !self.is_variadic
            && !func.uses_sret
            && self.used_callee_saved.is_empty()
            && self.tls_resolver_only;
        self.fp_less_frame =
            !self.frameless_leaf && !self.ra_only_frame && self.fp_less_frame_ok(func);
        if self.frameless_leaf {
            return;
        }
        if self.fp_less_frame {
            self.emit_fp_less_prologue();
            return;
        }
        if self.ra_only_frame {
            self.state.emit("    addi sp, sp, -16");
            self.state.emit("    sd ra, 8(sp)");
            if self.state.emit_cfi {
                self.state.emit("    .cfi_def_cfa_offset 16");
                self.state.emit("    .cfi_offset ra, -8");
            }
            return;
        }
        self.emit_prologue_riscv(frame_size);

        // Save callee-saved registers used by the register allocator.
        // They are saved at the bottom of the frame (highest negative offsets from s0).
        // Each save gets its CFA-relative row (the CFA is `s0 + above`, see
        // `emit_frame_record_cfi`): without them an unwinder resumes the
        // caller with this function's values in s1-s11.
        let above = if self.is_variadic { 64 } else { 0 };
        let used_regs = self.used_callee_saved.clone();
        for (i, &reg) in used_regs.iter().enumerate() {
            let offset = -frame_size + (i as i64 * 8);
            let reg_name = callee_saved_name(reg);
            self.emit_store_to_s0(reg_name, offset, "sd");
            if self.state.emit_cfi {
                self.state.emit_fmt(format_args!(
                    "    .cfi_offset {}, {}",
                    reg_name,
                    offset - above
                ));
            }
        }
    }

    // ---- emit_epilogue ----

    pub(super) fn emit_epilogue_impl(&mut self, frame_size: i64) {
        if self.frameless_leaf {
            return;
        }
        if self.fp_less_frame {
            self.emit_fp_less_epilogue();
            return;
        }
        if self.ra_only_frame {
            self.state.emit("    ld ra, 8(sp)");
            self.state.emit("    addi sp, sp, 16");
            if self.state.emit_cfi {
                self.state.emit("    .cfi_restore ra");
                self.state.emit("    .cfi_def_cfa_offset 0");
            }
            return;
        }
        // Restore callee-saved registers before epilogue.
        let used_regs = self.used_callee_saved.clone();
        for (i, &reg) in used_regs.iter().enumerate() {
            let offset = -frame_size + (i as i64 * 8);
            let reg_name = callee_saved_name(reg);
            self.emit_load_from_s0(reg_name, offset, "ld");
        }
        self.emit_epilogue_riscv(frame_size);
    }

    // ---- emit_store_params ----

    /// Store `reg` into a parameter alloca home slot: over-aligned (>16)
    /// allocas have a padded slot and every reader resolves the EFFECTIVE
    /// align_up'd address — the capture must target it too or the incoming
    /// value desyncs from its readers by the alignment pad (the silent
    /// value-corruption class on over-aligned parameters). `over_aligned`
    /// reports whether t2 currently holds that effective base (computed
    /// once per parameter in `emit_store_params_impl`); `instr` is the
    /// store mnemonic (sd/sw/fsd/fsw).
    fn emit_param_home_store_impl(
        &mut self,
        over_aligned: bool,
        instr: &str,
        reg: &str,
        slot: StackSlot,
        off: i64,
    ) {
        if over_aligned {
            if Self::fits_imm12(off) {
                self.state
                    .emit_fmt(format_args!("    {} {}, {}(t2)", instr, reg, off));
            } else {
                self.state.emit_fmt(format_args!("    li t6, {}", off));
                self.state.emit("    add t6, t2, t6");
                self.state
                    .emit_fmt(format_args!("    {} {}, 0(t6)", instr, reg));
            }
        } else {
            self.emit_store_to_s0(reg, slot.0 + off, instr);
        }
    }

    pub(super) fn emit_store_params_impl(&mut self, func: &IrFunction) {
        // One O(instructions + params) pass replaces every
        // parameter-home full scan in this prologue.
        let param_homes = ParamAllocaIndex::build(func);
        let float_arg_regs = ["fa0", "fa1", "fa2", "fa3", "fa4", "fa5", "fa6", "fa7"];

        // For variadic functions: save all integer register args (a0-a7) to the
        // register save area at POSITIVE offsets from s0.
        if func.is_variadic {
            for i in 0..8usize {
                self.emit_store_to_s0(RISCV_ARG_REGS[i], (i as i64) * 8, "sd");
            }
        }

        // Use shared parameter classification.  Every declared parameter is
        // named, so a variadic function receives its named floats in FP
        // registers like any other; only the unnamed ones (read by va_arg
        // from the GP save area) travel in GP registers.
        let config = self.call_abi_config_impl();
        let param_classes = classify_params(func, &config);
        // Save param classes for ParamRef instructions
        self.state.param_classes = param_classes.clone();
        self.state.num_params = func.params.len();
        self.state.func_is_variadic = func.is_variadic;

        // Pre-compute param alloca slots for emit_param_ref
        self.state.param_alloca_slots = (0..func.params.len())
            .map(|i| {
                param_homes.get(i).and_then(|(dest, ty)| {
                    self.state.get_slot(dest.0).map(|slot| (slot, ty, dest.0))
                })
            })
            .collect();

        // Stack-passed params are at positive s0 offsets.
        // For variadic: register save area occupies s0+0..s0+56, stack params at s0+64+.
        let stack_base: i64 = if func.is_variadic { 64 } else { 0 };

        // Nothing below calls a function or writes an argument register, so
        // every parameter is read straight from its register.  (A long
        // double parameter once paid a __trunctfdf2 call here, behind a
        // 128-byte save area of all sixteen argument registers.)

        for (i, _param) in func.params.iter().enumerate() {
            let class = param_classes[i];

            let (slot, ty, dest_id) = match param_homes.get(i) {
                Some((dest, ty)) => match self.state.get_slot(dest.0) {
                    Some(slot) => (slot, ty, dest.0),
                    None => continue,
                },
                None => continue,
            };
            // Over-aligned (>16) param allocas: the slot is padded and every
            // reader resolves the EFFECTIVE align_up'd address; the capture
            // must target it too or the incoming value desyncs from its
            // readers by the alignment pad. t2 holds the effective base for
            // the whole arm (t0 is the per-arm staging scratch, t1 is the
            // by-ref struct source pointer, t6 is emit_alloca_addr's
            // scratch).
            let over_aligned = self
                .state
                .alloca_over_align(dest_id)
                .filter(|&a| a > 16)
                .is_some();
            if over_aligned {
                self.emit_alloca_addr("t2", dest_id, slot.0);
            }

            match class {
                // I64RegPair exists only under i686 gcc_regparm_mode; this
                // backend never sets that config flag.
                ParamClass::I64RegPair { .. } => unreachable!("I64RegPair is i686-regparm-only"),
                ParamClass::IntReg { reg_idx } => {
                    // GP register param - extend sub-64-bit values to full
                    // 64 bits and store with sd so the entire 8-byte slot is
                    // valid for subsequent ld loads (e.g. from Copy values
                    // sharing the slot via slot coalescing).
                    if func.is_variadic {
                        // For variadic, load from save area with extending load.
                        let save_off = (reg_idx as i64) * 8;
                        let load_instr = Self::load_for_type(ty);
                        self.emit_load_from_s0("t0", save_off, load_instr);
                        self.emit_param_home_store_impl(over_aligned, "sd", "t0", slot, 0);
                    } else if Self::arg_arrives_extended(ty) {
                        // Already in register form (see arg_arrives_extended).
                        self.emit_param_home_store_impl(
                            over_aligned,
                            "sd",
                            RISCV_ARG_REGS[reg_idx],
                            slot,
                            0,
                        );
                    } else {
                        Self::emit_extend_reg(&mut self.state, RISCV_ARG_REGS[reg_idx], "t0", ty);
                        self.emit_param_home_store_impl(over_aligned, "sd", "t0", slot, 0);
                    }
                }
                ParamClass::FloatReg { reg_idx } => {
                    if ty == IrType::U16 {
                        self.state
                            .emit_fmt(format_args!("    fmv.x.w t0, {}", float_arg_regs[reg_idx]));
                        self.state.emit("    slli t0, t0, 48");
                        self.state.emit("    srli t0, t0, 48");
                    } else if ty == IrType::F32 {
                        self.state
                            .emit_fmt(format_args!("    fmv.x.w t0, {}", float_arg_regs[reg_idx]));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    fmv.x.d t0, {}", float_arg_regs[reg_idx]));
                    }
                    self.emit_param_home_store_impl(over_aligned, "sd", "t0", slot, 0);
                }
                ParamClass::I128RegPair { base_reg_idx } => {
                    if func.is_variadic {
                        let lo_off = (base_reg_idx as i64) * 8;
                        let hi_off = ((base_reg_idx + 1) as i64) * 8;
                        self.emit_load_from_s0("t0", lo_off, "ld");
                        self.emit_param_home_store_impl(over_aligned, "sd", "t0", slot, 0);
                        self.emit_load_from_s0("t0", hi_off, "ld");
                        self.emit_param_home_store_impl(over_aligned, "sd", "t0", slot, 8);
                    } else {
                        self.emit_param_home_store_impl(
                            over_aligned,
                            "sd",
                            RISCV_ARG_REGS[base_reg_idx],
                            slot,
                            0,
                        );
                        self.emit_param_home_store_impl(
                            over_aligned,
                            "sd",
                            RISCV_ARG_REGS[base_reg_idx + 1],
                            slot,
                            8,
                        );
                    }
                }
                ParamClass::StructByValReg { base_reg_idx, size } => {
                    if func.is_variadic {
                        let lo_off = (base_reg_idx as i64) * 8;
                        self.emit_load_from_s0("t0", lo_off, "ld");
                        self.emit_param_home_store_impl(over_aligned, "sd", "t0", slot, 0);
                        if size > 8 {
                            let hi_off = ((base_reg_idx + 1) as i64) * 8;
                            self.emit_load_from_s0("t0", hi_off, "ld");
                            self.emit_param_home_store_impl(over_aligned, "sd", "t0", slot, 8);
                        }
                    } else {
                        self.emit_param_home_store_impl(
                            over_aligned,
                            "sd",
                            RISCV_ARG_REGS[base_reg_idx],
                            slot,
                            0,
                        );
                        if size > 8 {
                            self.emit_param_home_store_impl(
                                over_aligned,
                                "sd",
                                RISCV_ARG_REGS[base_reg_idx + 1],
                                slot,
                                8,
                            );
                        }
                    }
                }
                ParamClass::F128GpPair {
                    lo_reg_idx,
                    hi_reg_idx,
                } => {
                    // F128 in GP register pair: store full 16-byte f128 directly to alloca.
                    // This preserves quad precision (e.g., LDBL_MIN != 0).
                    if func.is_variadic {
                        let lo_off = (lo_reg_idx as i64) * 8;
                        let hi_off = (hi_reg_idx as i64) * 8;
                        self.emit_load_from_s0("t0", lo_off, "ld");
                        self.emit_param_home_store_impl(over_aligned, "sd", "t0", slot, 0);
                        self.emit_load_from_s0("t0", hi_off, "ld");
                        self.emit_param_home_store_impl(over_aligned, "sd", "t0", slot, 8);
                    } else {
                        self.emit_param_home_store_impl(
                            over_aligned,
                            "sd",
                            RISCV_ARG_REGS[lo_reg_idx],
                            slot,
                            0,
                        );
                        self.emit_param_home_store_impl(
                            over_aligned,
                            "sd",
                            RISCV_ARG_REGS[hi_reg_idx],
                            slot,
                            8,
                        );
                    }
                }
                ParamClass::F128Stack { offset } | ParamClass::F128AlwaysStack { offset } => {
                    // F128 from stack: store full 16-byte f128 directly to alloca.
                    let src = stack_base + offset;
                    self.emit_load_from_s0("t0", src, "ld");
                    self.emit_param_home_store_impl(over_aligned, "sd", "t0", slot, 0);
                    self.emit_load_from_s0("t0", src + 8, "ld");
                    self.emit_param_home_store_impl(over_aligned, "sd", "t0", slot, 8);
                }
                ParamClass::I128Stack { offset } => {
                    let src = stack_base + offset;
                    self.emit_load_from_s0("t0", src, "ld");
                    self.emit_param_home_store_impl(over_aligned, "sd", "t0", slot, 0);
                    self.emit_load_from_s0("t0", src + 8, "ld");
                    self.emit_param_home_store_impl(over_aligned, "sd", "t0", slot, 8);
                }
                ParamClass::StackScalar { offset } => {
                    // Load with extending load so the full 8-byte dest
                    // slot is valid for subsequent ld loads.
                    let src = stack_base + offset;
                    let load_instr = Self::load_for_type(ty);
                    self.emit_load_from_s0("t0", src, load_instr);
                    self.emit_param_home_store_impl(over_aligned, "sd", "t0", slot, 0);
                }
                ParamClass::StructStack { offset, size }
                | ParamClass::LargeStructStack { offset, size } => {
                    let src = stack_base + offset;
                    let n_dwords = size.div_ceil(8);
                    for qi in 0..n_dwords {
                        let src_off = src + (qi as i64 * 8);
                        self.emit_load_from_s0("t0", src_off, "ld");
                        self.emit_param_home_store_impl(
                            over_aligned,
                            "sd",
                            "t0",
                            slot,
                            (qi as i64) * 8,
                        );
                    }
                }
                ParamClass::LargeStructByRefReg { reg_idx, size } => {
                    // RISC-V LP64: register holds a pointer to the struct data.
                    // Copy size bytes from the pointer into the local alloca.
                    let src_reg = if func.is_variadic {
                        let off = (reg_idx as i64) * 8;
                        self.emit_load_from_s0("t0", off, "ld");
                        "t0"
                    } else {
                        RISCV_ARG_REGS[reg_idx]
                    };
                    // t1 = pointer to struct data
                    if src_reg != "t1" {
                        self.state.emit_fmt(format_args!("    mv t1, {}", src_reg));
                    }
                    // Large structs (>2048 bytes) have dword offsets exceeding
                    // RISC-V's 12-bit signed immediate; emit_load_from_reg handles this.
                    let n_dwords = size.div_ceil(8);
                    for qi in 0..n_dwords {
                        let src_off = (qi * 8) as i64;
                        Self::emit_load_from_reg(&mut self.state, "t0", "t1", src_off, "ld");
                        self.emit_param_home_store_impl(over_aligned, "sd", "t0", slot, src_off);
                    }
                }
                ParamClass::LargeStructByRefStack { offset, size } => {
                    // RISC-V LP64: stack slot holds a pointer to the struct data.
                    // Load the pointer, then copy the struct data into the alloca.
                    let caller_offset = stack_base + offset;
                    self.emit_load_from_s0("t1", caller_offset, "ld");
                    let n_dwords = size.div_ceil(8);
                    for qi in 0..n_dwords {
                        let src_off = (qi * 8) as i64;
                        Self::emit_load_from_reg(&mut self.state, "t0", "t1", src_off, "ld");
                        self.emit_param_home_store_impl(over_aligned, "sd", "t0", slot, src_off);
                    }
                }
                ParamClass::StructSplitRegStack {
                    reg_idx,
                    stack_offset,
                    size,
                } => {
                    // RISC-V psABI: first 8 bytes in GP register, remaining bytes on the stack.
                    if func.is_variadic {
                        // Variadic: load first half from register save area
                        let off = (reg_idx as i64) * 8;
                        self.emit_load_from_s0("t0", off, "ld");
                        self.emit_param_home_store_impl(over_aligned, "sd", "t0", slot, 0);
                    } else {
                        self.emit_param_home_store_impl(
                            over_aligned,
                            "sd",
                            RISCV_ARG_REGS[reg_idx],
                            slot,
                            0,
                        );
                    }
                    // Second half from the caller's stack
                    let src = stack_base + stack_offset;
                    let remaining = size - 8;
                    let n_dwords = remaining.div_ceil(8);
                    for qi in 0..n_dwords {
                        let src_off = src + (qi as i64 * 8);
                        self.emit_load_from_s0("t0", src_off, "ld");
                        self.emit_param_home_store_impl(
                            over_aligned,
                            "sd",
                            "t0",
                            slot,
                            8 + (qi as i64) * 8,
                        );
                    }
                }
                // The hidden return pointer of a flattened float struct
                // result is the address of the private return buffer.
                ParamClass::RegReturnBuffer { .. } => {
                    if let Some((offset, _)) = self.fp_ret_buffer {
                        self.emit_addi_s0("t0", offset);
                        self.emit_param_home_store_impl(over_aligned, "sd", "t0", slot, 0);
                    }
                }
                // F128 in FP reg doesn't happen on RISC-V, nor do the
                // AAPCS64 homogeneous aggregates.
                ParamClass::F128FpReg { .. }
                | ParamClass::F128SseReg { .. }
                | ParamClass::StructHfaReg { .. }
                | ParamClass::ZeroSizeSkip => {}

                // RISC-V LP64D: struct with float/double fields passed in FP registers.
                ParamClass::StructSseReg {
                    lo_fp_idx,
                    hi_fp_idx,
                    size,
                } => {
                    let float_arg_regs_inner =
                        ["fa0", "fa1", "fa2", "fa3", "fa4", "fa5", "fa6", "fa7"];
                    let rv_class = func.params[i].fp_agg_class;
                    let (lo_sz, hi_sz, hi_offset) = match rv_class {
                        Some(crate::common::types::FpAggClass::OneFloat { size, .. }) => {
                            (size, 4, 0)
                        }
                        Some(crate::common::types::FpAggClass::TwoFloats {
                            lo_size,
                            hi_size,
                            hi_offset,
                            ..
                        }) => (lo_size, hi_size, hi_offset),
                        _ => (
                            if size > 4 { 8 } else { 4 },
                            8,
                            if size > 4 { 8 } else { 4 },
                        ),
                    };
                    self.emit_store_riscv_fp_field(
                        over_aligned,
                        float_arg_regs_inner[lo_fp_idx],
                        slot,
                        0,
                        lo_sz,
                    );
                    if let Some(hi_idx) = hi_fp_idx {
                        self.emit_store_riscv_fp_field(
                            over_aligned,
                            float_arg_regs_inner[hi_idx],
                            slot,
                            hi_offset as i64,
                            hi_sz,
                        );
                    }
                }
                ParamClass::StructMixedIntSseReg {
                    int_reg_idx,
                    fp_reg_idx,
                    size: _,
                } => {
                    let float_arg_regs_inner =
                        ["fa0", "fa1", "fa2", "fa3", "fa4", "fa5", "fa6", "fa7"];
                    let rv_class = func.params[i].fp_agg_class;
                    let (float_sz, int_size, float_offset) = match rv_class {
                        Some(crate::common::types::FpAggClass::IntAndFloat {
                            float_size,
                            int_size,
                            float_offset,
                            ..
                        }) => (float_size, int_size, float_offset),
                        _ => (8, 8, 8),
                    };
                    self.emit_param_home_store_impl(
                        over_aligned,
                        super::fp_agg::int_member_store(int_size),
                        RISCV_ARG_REGS[int_reg_idx],
                        slot,
                        0,
                    );
                    self.emit_store_riscv_fp_field(
                        over_aligned,
                        float_arg_regs_inner[fp_reg_idx],
                        slot,
                        float_offset as i64,
                        float_sz,
                    );
                }
                ParamClass::StructMixedSseIntReg {
                    fp_reg_idx,
                    int_reg_idx,
                    size: _,
                } => {
                    let float_arg_regs_inner =
                        ["fa0", "fa1", "fa2", "fa3", "fa4", "fa5", "fa6", "fa7"];
                    let rv_class = func.params[i].fp_agg_class;
                    let (float_sz, int_offset, int_size) = match rv_class {
                        Some(crate::common::types::FpAggClass::FloatAndInt {
                            float_size,
                            int_offset,
                            int_size,
                            ..
                        }) => (float_size, int_offset, int_size),
                        _ => (8, 8, 8),
                    };
                    self.emit_store_riscv_fp_field(
                        over_aligned,
                        float_arg_regs_inner[fp_reg_idx],
                        slot,
                        0,
                        float_sz,
                    );
                    // Store integer part at its offset
                    self.emit_param_home_store_impl(
                        over_aligned,
                        super::fp_agg::int_member_store(int_size),
                        RISCV_ARG_REGS[int_reg_idx],
                        slot,
                        int_offset as i64,
                    );
                }
            }
        }
    }

    /// Does an incoming integer argument of type `ty` already hold LCCC's
    /// register form for it?  The RISC-V psABI widens an argument narrower
    /// than XLEN by its type's signedness to 32 bits and then sign-extends
    /// it to 64 (callers conform: GCC, Clang, and this backend's own call
    /// staging, pinned both ways by `check_riscv_psabi_narrow_args.sh`).  For
    /// `char`/`short`/`int` and their unsigned 8/16-bit forms that IS the
    /// register form -- signed types sign-filled, unsigned ones zero-filled,
    /// since their 32-bit widening leaves bit 31 clear -- so the entry
    /// extension is the identity, and GCC and Clang emit none.  `unsigned
    /// int` arrives sign-extended while LCCC keeps it zero-extended, so it
    /// (and a float in a GP register) keeps its normalization.  A K&R
    /// definition's narrow parameter is an `int` in the IR (the caller
    /// promoted it) and narrows in the body.
    pub(super) fn arg_arrives_extended(ty: IrType) -> bool {
        matches!(
            ty,
            IrType::I8 | IrType::I16 | IrType::I32 | IrType::U8 | IrType::U16
        )
    }

    /// The prologue's `# lccc-arg-ext` line for the text peephole: each
    /// argument register holding an integer parameter narrower than XLEN,
    /// which the psABI delivers sign-extended from bit 31 (`unsigned int`
    /// included), tagged `/z8` or `/z16` when its 32-bit widening was a zero
    /// extension from 8 or 16 bits (`unsigned char`/`unsigned short`) and
    /// `/s8` or `/s16` when it was a sign extension from bit 7 or 15
    /// (`signed char`/`short`: a narrow signed value's register form is that
    /// extension here too, so this backend's own call sites deliver it as
    /// GCC's and Clang's do).  The facts hold at the function's entry, where
    /// the line sits; the passes that read it track every later write.
    /// `long f(int x) { return x; }` then needs no `sext.w`,
    /// `parity16(unsigned short x)` no re-normalising shift pair, and
    /// `int f(signed char c) { return c < 0; }` no `slli; srai` pair.
    fn emit_arg_extension_marker(&mut self, func: &IrFunction) {
        if func.is_naked || func.is_variadic {
            return;
        }
        let config = self.call_abi_config_impl();
        let classes = classify_params(func, &config);
        let mut facts = String::new();
        for (param, class) in func.params.iter().zip(classes.iter()) {
            let ParamClass::IntReg { reg_idx } = *class else {
                continue;
            };
            if param.struct_size.is_some() {
                continue;
            }
            let tag = match param.ty {
                IrType::I32 | IrType::U32 => "",
                IrType::U8 => "/z8",
                IrType::U16 => "/z16",
                IrType::I8 => "/s8",
                IrType::I16 => "/s16",
                _ => continue,
            };
            facts.push(' ');
            facts.push_str(RISCV_ARG_REGS[reg_idx]);
            facts.push_str(tag);
        }
        if !facts.is_empty() {
            self.state
                .emit_fmt(format_args!("    # lccc-arg-ext{facts}"));
        }
    }

    /// Sign/zero-extend a GP register value to 64 bits for sub-64-bit types.
    /// For 64-bit or larger types, just moves src to dest.
    fn emit_extend_reg(
        state: &mut crate::backend::state::CodegenState,
        src: &str,
        dest: &str,
        ty: IrType,
    ) {
        match ty {
            IrType::I8 => {
                if src != dest {
                    state.emit_fmt(format_args!("    mv {}, {}", dest, src));
                }
                state.emit_fmt(format_args!("    slli {}, {}, 56", dest, dest));
                state.emit_fmt(format_args!("    srai {}, {}, 56", dest, dest));
            }
            IrType::U8 => {
                state.emit_fmt(format_args!("    andi {}, {}, 0xff", dest, src));
            }
            IrType::I16 => {
                if src != dest {
                    state.emit_fmt(format_args!("    mv {}, {}", dest, src));
                }
                state.emit_fmt(format_args!("    slli {}, {}, 48", dest, dest));
                state.emit_fmt(format_args!("    srai {}, {}, 48", dest, dest));
            }
            IrType::U16 => {
                if src != dest {
                    state.emit_fmt(format_args!("    mv {}, {}", dest, src));
                }
                state.emit_fmt(format_args!("    slli {}, {}, 48", dest, dest));
                state.emit_fmt(format_args!("    srli {}, {}, 48", dest, dest));
            }
            IrType::I32 => {
                state.emit_fmt(format_args!("    sext.w {}, {}", dest, src));
            }
            IrType::U32 | IrType::F32 => {
                if src != dest {
                    state.emit_fmt(format_args!("    mv {}, {}", dest, src));
                }
                state.emit_fmt(format_args!("    slli {}, {}, 32", dest, dest));
                state.emit_fmt(format_args!("    srli {}, {}, 32", dest, dest));
            }
            _ => {
                if src != dest {
                    state.emit_fmt(format_args!("    mv {}, {}", dest, src));
                }
            }
        }
    }

    fn emit_store_riscv_fp_field(
        &mut self,
        over_aligned: bool,
        freg: &str,
        slot: crate::backend::state::StackSlot,
        offset: i64,
        size: u8,
    ) {
        match size {
            8 => self.emit_param_home_store_impl(over_aligned, "fsd", freg, slot, offset),
            2 => {
                self.state
                    .emit_fmt(format_args!("    fmv.x.w t0, {}", freg));
                self.emit_param_home_store_impl(over_aligned, "sh", "t0", slot, offset);
            }
            _ => self.emit_param_home_store_impl(over_aligned, "fsw", freg, slot, offset),
        }
    }

    // ---- emit_param_ref ----

    pub(super) fn emit_param_ref_impl(
        &mut self,
        dest: &crate::ir::reexports::Value,
        param_idx: usize,
        ty: IrType,
    ) {
        if param_idx >= self.state.param_classes.len() {
            return;
        }

        // Prefer loading from the param alloca slot (where emit_store_params
        // already saved the incoming register value). This avoids issues where
        // ABI registers get clobbered during emit_store_params' processing.
        if param_idx < self.state.param_alloca_slots.len() {
            if let Some((slot, alloca_ty, alloca_id)) = self.state.param_alloca_slots[param_idx] {
                let load_instr = Self::load_for_type(alloca_ty);
                if self.state.alloca_over_align(alloca_id).is_some() {
                    // Over-aligned (>16) param alloca: the capture wrote the
                    // EFFECTIVE align_up'd address; a raw slot load would
                    // read the alignment pad.
                    self.emit_alloca_addr("t2", alloca_id, slot.0);
                    self.state
                        .emit_fmt(format_args!("    {} t0, 0(t2)", load_instr));
                } else {
                    self.emit_load_from_s0("t0", slot.0, load_instr);
                }
                self.store_t0_to(dest);
                return;
            }
        }

        // Fallback: read directly from ABI location
        let class = self.state.param_classes[param_idx];
        let stack_base: i64 = if self.state.func_is_variadic { 64 } else { 0 };

        match class {
            ParamClass::IntReg { reg_idx } => {
                // Home-aware fast paths: a register-homed destination is a
                // single move (none at all when the home IS the incoming
                // register); only a slot destination needs the t0 round
                // trip.  Sub-64-bit homes keep the sign/zero-filling extend
                // (canonical-form discipline: homes hold sext/zext values).
                let home = self.reg_assignments.get(&dest.0).copied();
                // A 64-bit value and an argument already in register form
                // (see arg_arrives_extended) need a plain copy at most.
                let is_word64 = matches!(ty, IrType::I64 | IrType::U64 | IrType::Ptr)
                    || Self::arg_arrives_extended(ty);
                if let Some(home) = home {
                    let home_name = callee_saved_name(home);
                    let arg = RISCV_ARG_REGS[reg_idx];
                    if is_word64 {
                        if home_name != arg {
                            self.state
                                .emit_fmt(format_args!("    mv {}, {}", home_name, arg));
                        }
                    } else if home_name == arg {
                        // Home IS the incoming register: extend in place —
                        // one instruction, no staging round trip.
                        Self::emit_extend_reg(&mut self.state, arg, arg, ty);
                    } else {
                        Self::emit_extend_reg(&mut self.state, RISCV_ARG_REGS[reg_idx], "t0", ty);
                        if home_name != "t0" {
                            self.state
                                .emit_fmt(format_args!("    mv {}, t0", home_name));
                        }
                    }
                } else {
                    if Self::arg_arrives_extended(ty) {
                        self.state
                            .emit_fmt(format_args!("    mv t0, {}", RISCV_ARG_REGS[reg_idx]));
                    } else {
                        Self::emit_extend_reg(&mut self.state, RISCV_ARG_REGS[reg_idx], "t0", ty);
                    }
                    self.store_t0_to(dest);
                }
            }
            ParamClass::FloatReg { reg_idx } => {
                let float_arg_regs = ["fa0", "fa1", "fa2", "fa3", "fa4", "fa5", "fa6", "fa7"];
                if ty == IrType::U16 {
                    self.state
                        .emit_fmt(format_args!("    fmv.x.w t0, {}", float_arg_regs[reg_idx]));
                    self.state.emit("    slli t0, t0, 48");
                    self.state.emit("    srli t0, t0, 48");
                } else if ty == IrType::F32 {
                    self.state
                        .emit_fmt(format_args!("    fmv.x.w t0, {}", float_arg_regs[reg_idx]));
                } else {
                    self.state
                        .emit_fmt(format_args!("    fmv.x.d t0, {}", float_arg_regs[reg_idx]));
                }
                self.store_t0_to(dest);
            }
            ParamClass::StackScalar { offset } => {
                let src = stack_base + offset;
                let load_instr = Self::load_for_type(ty);
                self.emit_load_from_s0("t0", src, load_instr);
                self.store_t0_to(dest);
            }
            ParamClass::RegReturnBuffer { .. } => {
                if let Some((offset, _)) = self.fp_ret_buffer {
                    self.emit_addi_s0("t0", offset);
                    self.store_t0_to(dest);
                }
            }
            // Struct/i128/F128 params remain in allocas
            _ => {}
        }
    }

    // ---- emit_epilogue_and_ret ----

    pub(super) fn emit_epilogue_and_ret_impl(&mut self, frame_size: i64) {
        self.state.flush_epilogue_loc();
        if self.frameless_leaf {
            self.state.emit("    ret");
            return;
        }
        if self.fp_less_frame {
            self.emit_fp_less_epilogue();
            self.state.emit("    ret");
            return;
        }
        if self.ra_only_frame {
            self.state.emit("    ld ra, 8(sp)");
            self.state.emit("    addi sp, sp, 16");
            if self.state.emit_cfi {
                self.state.emit("    .cfi_restore ra");
                self.state.emit("    .cfi_def_cfa_offset 0");
            }
            self.state.emit("    ret");
            return;
        }
        // Restore callee-saved registers before frame teardown.
        let used_regs = self.used_callee_saved.clone();
        for (i, &reg) in used_regs.iter().enumerate() {
            let offset = -frame_size + (i as i64 * 8);
            let reg_name = callee_saved_name(reg);
            self.emit_load_from_s0(reg_name, offset, "ld");
        }
        self.emit_epilogue_riscv(frame_size);
        self.state.emit("    ret");
    }

    // ---- store_instr_for_type / load_instr_for_type ----

    pub(super) fn store_instr_for_type_impl(&self, ty: IrType) -> &'static str {
        Self::store_for_type(ty)
    }

    pub(super) fn load_instr_for_type_impl(&self, ty: IrType) -> &'static str {
        Self::load_for_type(ty)
    }

    // ---- Internal prologue/epilogue helpers ----

    /// Emit prologue: allocate stack and save ra/s0.
    ///
    /// Stack layout (s0 points to top of frame = old sp):
    ///   s0 - 8:  saved ra
    ///   s0 - 16: saved s0
    ///   s0 - 16 - ...: local data (allocas and value slots)
    ///   sp: bottom of frame
    pub(super) fn emit_prologue_riscv(&mut self, frame_size: i64) {
        // For variadic functions, the register save area (64 bytes for a0-a7) is
        // placed ABOVE s0, contiguous with the caller's stack-passed arguments.
        // Layout: s0+0..s0+56 = a0..a7, s0+64+ = caller stack args.
        // This means total_alloc = frame_size + 64 for variadic, but s0 = sp + frame_size.
        let total_alloc = if self.is_variadic {
            frame_size + 64
        } else {
            frame_size
        };

        const PAGE_SIZE: i64 = 4096;

        // Small-frame path requires ALL immediates to fit in 12 bits:
        // -total_alloc (sp adjust), and frame_size (s0 setup).
        if Self::fits_imm12(-total_alloc) && Self::fits_imm12(total_alloc) {
            // Small frame: all offsets fit in 12-bit immediates
            self.state
                .emit_fmt(format_args!("    addi sp, sp, -{}", total_alloc));
            // The CFA moves with sp from here on: without this row an
            // asynchronous unwind (a profiler sample, a signal) between the
            // allocation and the s0 setup computed it as the new sp.
            if self.state.emit_cfi {
                self.state
                    .emit_fmt(format_args!("    .cfi_def_cfa_offset {}", total_alloc));
            }
            // ra and s0 are saved relative to s0, which is sp + frame_size
            // (NOT sp + total_alloc for variadic functions!)
            self.state
                .emit_fmt(format_args!("    sd ra, {}(sp)", frame_size - 8));
            self.state
                .emit_fmt(format_args!("    sd s0, {}(sp)", frame_size - 16));
            self.state
                .emit_fmt(format_args!("    addi s0, sp, {}", frame_size));
            self.emit_frame_record_cfi(frame_size, total_alloc);
        } else if total_alloc > PAGE_SIZE {
            // Stack probing: for large frames, touch each page so the kernel
            // can grow the stack mapping. Without this, a single large sub
            // can skip guard pages and cause a segfault.
            let probe_label = self.state.fresh_label("stack_probe");
            self.state
                .emit_fmt(format_args!("    li t1, {}", total_alloc));
            self.state
                .emit_fmt(format_args!("    li t2, {}", PAGE_SIZE));
            self.state.emit_fmt(format_args!("{}:", probe_label));
            self.state.emit("    sub sp, sp, t2");
            self.state.emit("    sd zero, 0(sp)");
            self.state.emit("    sub t1, t1, t2");
            self.state
                .emit_fmt(format_args!("    bgt t1, t2, {}", probe_label));
            self.state.emit("    sub sp, sp, t1");
            self.state.emit("    sd zero, 0(sp)");
            // Compute s0 = sp + frame_size (NOT total_alloc)
            self.state
                .emit_fmt(format_args!("    li t0, {}", frame_size));
            self.state.emit("    add t0, sp, t0");
            // Save ra and old s0 at s0-8, s0-16
            self.state.emit("    sd ra, -8(t0)");
            self.state.emit("    sd s0, -16(t0)");
            self.state.emit("    mv s0, t0");
            self.emit_frame_record_cfi(frame_size, total_alloc);
        } else {
            // Large frame: use t0 for offsets
            self.state
                .emit_fmt(format_args!("    li t0, {}", total_alloc));
            self.state.emit("    sub sp, sp, t0");
            if self.state.emit_cfi {
                self.state
                    .emit_fmt(format_args!("    .cfi_def_cfa_offset {}", total_alloc));
            }
            // Compute s0 = sp + frame_size (NOT total_alloc)
            self.state
                .emit_fmt(format_args!("    li t0, {}", frame_size));
            self.state.emit("    add t0, sp, t0");
            // Save ra and old s0 at s0-8, s0-16
            self.state.emit("    sd ra, -8(t0)");
            self.state.emit("    sd s0, -16(t0)");
            self.state.emit("    mv s0, t0");
            self.emit_frame_record_cfi(frame_size, total_alloc);
        }
    }

    /// CFA rows once s0 is the frame pointer: `s0 = sp + frame_size`, and
    /// the CFA (the entry sp) is `sp + total_alloc`, so it sits `total_alloc -
    /// frame_size` above s0 -- 0 normally, 64 in a variadic function, whose
    /// a0-a7 save area lies between s0 and the caller's stack arguments. The
    /// saved ra/s0 are at s0-8/s0-16. The old fixed `.cfi_def_cfa s0, 0`
    /// put a variadic function's CFA 64 bytes low and every unwind through
    /// one (C++ exceptions through `printf`-style callbacks, `backtrace()`)
    /// read its return address from the register save area.
    fn emit_frame_record_cfi(&mut self, frame_size: i64, total_alloc: i64) {
        if !self.state.emit_cfi {
            return;
        }
        let above = total_alloc - frame_size;
        self.state
            .emit_fmt(format_args!("    .cfi_def_cfa s0, {}", above));
        self.state
            .emit_fmt(format_args!("    .cfi_offset ra, {}", -8 - above));
        self.state
            .emit_fmt(format_args!("    .cfi_offset s0, {}", -16 - above));
    }

    /// Emit epilogue: restore ra/s0 and deallocate stack.
    pub(super) fn emit_epilogue_riscv(&mut self, frame_size: i64) {
        let total_alloc = if self.is_variadic {
            frame_size + 64
        } else {
            frame_size
        };
        // When DynAlloca is used, SP was modified at runtime, so we must restore
        // from s0 (frame pointer) rather than using SP-relative offsets.
        if !self.state.has_dyn_alloca
            && Self::fits_imm12(-total_alloc)
            && Self::fits_imm12(total_alloc)
        {
            // Small frame: restore from known sp offsets
            // ra/s0 saved at sp + frame_size - 8/16 (relative to current sp)
            self.state
                .emit_fmt(format_args!("    ld ra, {}(sp)", frame_size - 8));
            self.state
                .emit_fmt(format_args!("    ld s0, {}(sp)", frame_size - 16));
            self.state
                .emit_fmt(format_args!("    addi sp, sp, {}", total_alloc));
        } else {
            // Large frame or DynAlloca: restore from s0-relative offsets (always fit in imm12).
            self.state.emit("    ld ra, -8(s0)");
            self.state.emit("    ld t0, -16(s0)");
            // For variadic functions, s0 + 64 = old_sp, so sp = s0 + 64
            if self.is_variadic {
                self.state.emit("    addi sp, s0, 64");
            } else {
                self.state.emit("    mv sp, s0");
            }
            self.state.emit("    mv s0, t0");
        }
    }
}

/// Scalar FP intrinsics whose RISC-V lowering (`intrinsics.rs`) is inline
/// on t0 and ft0-ft2 -- the counterpart of AArch64's
/// `arm_call_free_scalar_intrinsic` minus the rounding family, which RV64D
/// routes through libm (`rint`, `floor`, ...).
fn riscv_call_free_scalar_intrinsic(op: &crate::ir::reexports::IntrinsicOp) -> bool {
    use crate::ir::reexports::IntrinsicOp;
    matches!(
        op,
        IntrinsicOp::FabsF32
            | IntrinsicOp::FabsF64
            | IntrinsicOp::SqrtF32
            | IntrinsicOp::SqrtF64
            | IntrinsicOp::FmaScalarF32
            | IntrinsicOp::FmaScalarF64
            | IntrinsicOp::FmaScalarF32Signed(..)
            | IntrinsicOp::FmaScalarF64Signed(..)
            | IntrinsicOp::CopysignF32
            | IntrinsicOp::CopysignF64
    )
}
