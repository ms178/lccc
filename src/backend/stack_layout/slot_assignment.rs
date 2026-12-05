//! Slot assignment: classification of instructions into allocation tiers,
//! block-local greedy slot reuse (Tier 3), liveness-based packing (Tier 2),
//! deferred slot finalization, copy alias resolution, and wide value propagation.
//!
//! This module implements Phases 2-7 of the three-tier stack allocation scheme.

use crate::backend::liveness::{
    compute_live_intervals, for_each_operand_in_instruction, for_each_operand_in_terminator,
    for_each_value_use_in_instruction,
};
use crate::backend::regalloc::PhysReg;
use crate::backend::state::StackSlot;
use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::types::IrType;
use crate::ir::reexports::{Instruction, IrConst, IrFunction, Operand, Terminator, Value};

use super::alloca_sharing::{self, SharedCandidate};
use super::{BlockLocalValue, DeferredSlot, MultiBlockValue, StackLayoutContext};

/// Place `func.ssp.stack_guard_alloca` at the start of `non_local_space` on
/// negative-offset architectures (x86-64, i686, RISC-V), where smaller
/// displacement from FP corresponds to the highest local stack address.
pub(super) fn place_stack_guard_early(
    state: &mut crate::backend::state::CodegenState,
    func: &IrFunction,
    assign_slot: &impl Fn(i64, i64, i64) -> (i64, i64),
    non_local_space: &mut i64,
) {
    let Some(guard) = func.ssp.stack_guard_alloca else {
        return;
    };
    let ptr_size = crate::common::types::target_ptr_size() as i64;
    let (probe_slot, _) = assign_slot(*non_local_space, ptr_size, ptr_size);
    if probe_slot < 0 {
        let (slot, new_space) = assign_slot(*non_local_space, ptr_size, ptr_size);
        let word_ty = if ptr_size == 4 {
            IrType::U32
        } else {
            IrType::U64
        };
        state.alloca_values.insert(guard.0);
        state.alloca_types.insert(guard.0, word_ty);
        state.protected_slot_values.insert(guard.0);
        state.volatile_alloca_values.insert(guard.0);
        state.value_locations.insert(guard.0, StackSlot(slot));
        *non_local_space = new_space;
    }
}

/// Place `func.ssp.stack_guard_alloca` at the top of `total_space` on
/// positive-offset architectures (AArch64), where larger offset from `x29`/`sp`
/// corresponds to the highest local stack address.
pub(super) fn place_stack_guard_late(
    state: &mut crate::backend::state::CodegenState,
    func: &IrFunction,
    assign_slot: &impl Fn(i64, i64, i64) -> (i64, i64),
    total_space: i64,
) -> i64 {
    let Some(guard) = func.ssp.stack_guard_alloca else {
        return total_space;
    };
    if state.value_locations.contains_key(&guard.0) {
        return total_space;
    }
    let ptr_size = crate::common::types::target_ptr_size() as i64;
    let (slot, new_space) = assign_slot(total_space, ptr_size, ptr_size);
    let word_ty = if ptr_size == 4 {
        IrType::U32
    } else {
        IrType::U64
    };
    state.alloca_values.insert(guard.0);
    state.alloca_types.insert(guard.0, word_ty);
    state.protected_slot_values.insert(guard.0);
    state.volatile_alloca_values.insert(guard.0);
    state.value_locations.insert(guard.0, StackSlot(slot));
    new_space
}

/// Whether `func` contains a `__builtin_setjmp` intrinsic (a returns-twice
/// function).  Such functions must never rely on liveness models that only
/// cover the ordinary CFG: the resume edge from any call that longjmps back
/// into the setjmp frame re-enters the function at the setjmp site.
pub(crate) fn has_builtin_setjmp(func: &IrFunction) -> bool {
    func.blocks.iter().any(|block| {
        block.instructions.iter().any(|inst| {
            matches!(
                inst,
                Instruction::Intrinsic {
                    op: crate::ir::intrinsics::IntrinsicOp::BuiltinSetjmp,
                    ..
                }
            )
        })
    })
}

/// Determine if a non-alloca value can be assigned to a block-local pool slot (Tier 3).
/// Returns `Some(def_block_idx)` if the value is defined and used only within a
/// single block, making it safe to share stack space with values from other blocks.
/// Maximum number of IR instructions in a block for Tier 3 greedy slot reuse.
/// Above this threshold, the accumulator-based codegen's instruction ordering
/// diverges too much from IR instruction order, making the greedy coloring's
/// liveness analysis unreliable. Large blocks use Tier 2 (liveness-packed)
/// which uses proper live interval computation instead.
pub(super) const MAX_TIER3_BLOCK_INSTRUCTIONS: usize = 200;

pub(super) fn coalescable_group(
    val_id: u32,
    ctx: &StackLayoutContext,
    state: &crate::backend::state::CodegenState,
) -> Option<usize> {
    if !ctx.coalesce {
        return None;
    }
    // Protected values (DynAlloca results, vector temps) must use Tier 2 (multi-block)
    // to get permanent, non-reusable slots. Tier 3 (block-local) slots are shared
    // across blocks via deferred finalization, which can cause aliasing issues.
    if state.protected_slot_values.contains(&val_id) {
        return None;
    }
    // Values defined in multiple blocks (from phi elimination) must use Tier 2.
    if ctx.multi_def_values.contains(&val_id) {
        return None;
    }
    if let Some(&def_blk) = ctx.def_block.get(&val_id) {
        // Values used as phi incoming must NOT be block-local because phi
        // elimination places Copies at predecessor block ends. If the source
        // value's slot was already reused (Tier 3 block-local), the phi Copy
        // reads garbage. Check all blocks for phi references.
        if ctx.phi_incoming_values.contains(&val_id) {
            return None;
        }

        if let Some(blocks) = ctx.use_blocks_map.get(&val_id) {
            let mut unique: Vec<usize> = blocks.clone();
            unique.sort_unstable();
            unique.dedup();

            if unique.is_empty() {
                return Some(def_blk); // Dead value, safe to coalesce.
            }

            // Single-block value: defined and used in the same block.
            // Skip Tier 3 for large blocks where greedy coloring is unreliable.
            if unique.len() == 1 && unique[0] == def_blk {
                if ctx.large_blocks.contains(&def_blk) {
                    return None; // Use Tier 2 for large blocks
                }
                return Some(def_blk);
            }
        } else {
            return Some(def_blk); // No uses - dead value.
        }
    }
    None
}

/// Walk all instructions and classify each into Tier 1 (permanent alloca slots),
/// Tier 2 (multi-block, liveness-packed), or Tier 3 (block-local, greedy reuse).
pub(super) fn classify_instructions(
    state: &mut crate::backend::state::CodegenState,
    func: &IrFunction,
    ctx: &StackLayoutContext,
    assign_slot: &impl Fn(i64, i64, i64) -> (i64, i64),
    reg_assigned: &FxHashMap<u32, PhysReg>,
    non_local_space: &mut i64,
    deferred_slots: &mut Vec<DeferredSlot>,
    multi_block_values: &mut Vec<MultiBlockValue>,
    block_local_values: &mut Vec<BlockLocalValue>,
    block_space: &mut FxHashMap<usize, i64>,
    max_block_local_space: &mut i64,
    defer_giant: &mut Vec<(u32, i64, i64)>,
    vector_params: &[VectorParamHome],
) {
    let mut collected_values: FxHashSet<u32> = FxHashSet::default();

    // Values whose codegen materialisation width is >4 bytes: the emitters
    // move these with `movq`, so a 4-byte small slot would make the reload
    // read four bytes of the neighbouring slot (`ZSTD_decodeLiteralsBlock`
    // in the -O2 preboot decompressor stored `movl %eax,80(%rsp)` on one CFG
    // path and the join reloaded `movq 80(%rsp),%rax`). Sizing the slot from
    // the defining instruction's `result_type()` alone is not enough because
    // Copy/Phi dests inherit their type from an incoming value that may be
    // wider. Refusing the narrow slot is strictly conservative: slots only
    // ever get bigger, never smaller.
    let wide_typed: FxHashSet<u32> = crate::backend::common::wide_typed_values(func);

    // Copy has no result type in the IR, but on i686 a copy of a value no
    // wider than one GPR is itself no wider than one GPR.  Infer that fact to
    // a fixed point before assigning slots.  Doing this during the allocation
    // walk is insufficient: phi elimination may put a backedge Copy before
    // the typed producer in block order, and an 8-byte fallback slot then
    // prevents otherwise-safe copy-slot coalescing with its 4-byte source.
    //
    // This set is intentionally i686-only.  x86-64's established small-slot
    // contract remains unchanged; pointers and ordinary integer Copy webs are
    // eight bytes there unless an instruction carries an explicit narrow type.
    let mut compact_i686_values: FxHashSet<u32> = FxHashSet::default();
    if crate::common::types::target_is_32bit()
        && crate::common::types::target_small_slots()
        && std::env::var_os("CCC_NO_SMALL_SLOTS").is_none()
    {
        for block in &func.blocks {
            for inst in &block.instructions {
                if let (Some(dest), Some(ty)) = (inst.dest(), inst.result_type()) {
                    if ty != IrType::Void && ty.size() <= 4 {
                        compact_i686_values.insert(dest.0);
                    }
                }
                if let Instruction::Copy {
                    dest,
                    src:
                        Operand::Const(
                            IrConst::I8(_) | IrConst::I16(_) | IrConst::I32(_) | IrConst::F32(_),
                        ),
                } = inst
                {
                    compact_i686_values.insert(dest.0);
                }
            }
        }
        loop {
            let before = compact_i686_values.len();
            for block in &func.blocks {
                for inst in &block.instructions {
                    if let Instruction::Copy {
                        dest,
                        src: Operand::Value(src),
                    } = inst
                    {
                        if compact_i686_values.contains(&src.0) {
                            compact_i686_values.insert(dest.0);
                        }
                    }
                }
            }
            if compact_i686_values.len() == before {
                break;
            }
        }
        // Copy/Phi dests fed by zero-extended `I64` constants (from_i64's
        // U32/U16/U8 storage form) have none of the narrow seeds above:
        // Copy carries no result type and the constant arm admits only
        // I8/I16/I32/F32 spellings. Their width is proven by the shared
        // value-type map's strong def/use evidence instead; admit them to
        // the single-word class exactly when that evidence is ≤4 bytes.
        // Decimals are excluded to match the constant arm (no D32 there);
        // the width invariant (CCC_VERIFY_SLOT_WIDTHS) cross-checks every
        // admitted value against the same map.
        for (&v, t) in &crate::backend::common::compute_value_type_map(func) {
            if t.size() <= 4 && !matches!(t, IrType::D32 | IrType::D64) {
                compact_i686_values.insert(v);
            }
        }
    }

    // F128 Copy webs.  Copy carries no result type after phi elimination, so
    // a Copy of an F128 value (loads that mem2reg turned into copies, phi
    // elimination temps, staging values for x87 compares) would otherwise be
    // classified by the default 8-byte arm.  fstpt spills 10 raw bytes of
    // 80-bit x87 data, so an 8-byte slot lets the store run into the low half
    // of the adjacent slot and corrupts it (observed as va-arg-pack-1.c
    // aborting its long-double compare on i686 at -O1/-O2).  Propagate
    // F128-ness to a fixed point over Copy{src: Value} edges and give the
    // whole web the wide F128 slot class.  Target-independent: x86-64's
    // 16-byte movdqu spills have exactly the same overflow shape.
    let mut f128_web_values: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Some(dest) = inst.dest() {
                if inst.result_type() == Some(IrType::F128) {
                    f128_web_values.insert(dest.0);
                }
                if let Instruction::Copy {
                    dest,
                    src: Operand::Const(IrConst::LongDouble(..)),
                } = inst
                {
                    f128_web_values.insert(dest.0);
                }
            }
        }
    }
    loop {
        let before = f128_web_values.len();
        for block in &func.blocks {
            for inst in &block.instructions {
                if let Instruction::Copy {
                    dest,
                    src: Operand::Value(src),
                } = inst
                {
                    if f128_web_values.contains(&src.0) {
                        f128_web_values.insert(dest.0);
                    }
                }
            }
        }
        if f128_web_values.len() == before {
            break;
        }
    }

    // Build set of values that are defined (as dest) by non-InlineAsm
    // instructions. This identifies "indirect" asm output pointers:
    //
    // When an InlineAsm output is "=r"(*ptr), the output value is the
    // loaded pointer (from a Load that became a Copy after mem2reg).
    // This value is defined by a Copy/Load/Phi instruction, AND it
    // appears as an InlineAsm output. The asm result must be stored
    // THROUGH the pointer, not directly into a stack slot.
    //
    // When an InlineAsm output is "=r"(x) and x was promoted by mem2reg,
    // the output value is a fresh SSA value created by mem2reg. This
    // value is NOT defined by any other instruction -- it only appears
    // in the InlineAsm outputs. This value DOES need a direct stack slot.
    //
    // The distinction: if an InlineAsm output value is also the dest of
    // a non-InlineAsm instruction, it's an indirect pointer that should
    // NOT be promoted to a direct asm output slot.
    let mut non_asm_defined: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if !matches!(inst, Instruction::InlineAsm { .. }) {
                if let Some(dest) = inst.dest() {
                    non_asm_defined.insert(dest.0);
                }
            }
        }
    }

    // Pre-scan: find param allocas whose memory is modified after the initial
    // emit_store_params Store. The ParamRef optimization (reusing the alloca
    // slot for the initial parameter value) is only safe when the alloca's
    // content is never overwritten. If any additional store targets the param
    // alloca (directly, through a GEP, or via an escaped pointer to a callee),
    // the alloca may hold a different value than the ParamRef expects.
    let modified_param_allocas: FxHashSet<u32> = {
        let param_alloca_set: FxHashSet<u32> =
            func.param_alloca_values.iter().map(|v| v.0).collect();

        // Map GEP dest -> param alloca root (for chained GEPs)
        let mut gep_to_param: FxHashMap<u32, u32> = FxHashMap::default();
        for block in &func.blocks {
            for inst in &block.instructions {
                if let Instruction::GetElementPtr { dest, base, .. } = inst {
                    if param_alloca_set.contains(&base.0) {
                        gep_to_param.insert(dest.0, base.0);
                    } else if let Some(&root) = gep_to_param.get(&base.0) {
                        gep_to_param.insert(dest.0, root);
                    }
                }
            }
        }

        // Count stores to each param alloca. The initial emit_store_params
        // generates exactly one store per param. Any additional store means
        // the param alloca is modified.
        let mut store_count: FxHashMap<u32, u32> = FxHashMap::default();
        let mut escaped = FxHashSet::default();
        for block in &func.blocks {
            for inst in &block.instructions {
                match inst {
                    Instruction::Store { ptr, .. } => {
                        // Direct store to param alloca
                        if param_alloca_set.contains(&ptr.0) {
                            *store_count.entry(ptr.0).or_insert(0) += 1;
                        }
                        // Store through GEP of param alloca
                        if let Some(&root) = gep_to_param.get(&ptr.0) {
                            *store_count.entry(root).or_insert(0) += 1;
                        }
                    }
                    Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } => {
                        // If param alloca address (or GEP of it) is passed to
                        // a call, the callee may modify it.
                        for arg in &info.args {
                            if let Operand::Value(v) = arg {
                                if let Some(&root) = gep_to_param.get(&v.0) {
                                    escaped.insert(root);
                                }
                                if param_alloca_set.contains(&v.0) {
                                    escaped.insert(v.0);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // A param alloca is "modified" if it has more than 1 store (the
        // initial emit_store_params store) or its address escapes to a call.
        let mut modified = escaped;
        for (&alloca_id, &count) in &store_count {
            if count > 1 {
                modified.insert(alloca_id);
            }
        }
        modified
    };

    // Objects that are never live together share a slot (`alloca_sharing`).
    // One variable, one slot at -O0, and in a function reachability cannot
    // describe.
    let share_slots = ctx.coalesce
        && !state.disable_regalloc
        && alloca_sharing::enabled()
        && !alloca_sharing::has_irregular_control(func);
    let all_param_allocas: FxHashSet<u32> = func.param_alloca_values.iter().map(|v| v.0).collect();

    if func.ssp.stack_guard_alloca.is_some() {
        classify_ssp_allocas(
            state,
            func,
            ctx,
            assign_slot,
            non_local_space,
            deferred_slots,
            block_space,
            max_block_local_space,
            defer_giant,
            share_slots,
            vector_params,
        );
    }

    let mut shared: Vec<SharedCandidate> = Vec::new();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::Alloca {
                dest,
                size,
                ty,
                align,
                semantic_volatile,
                ..
            } = inst
            {
                if func.ssp.stack_guard_alloca.is_some() {
                    continue;
                }
                // An object the back end keeps in a register has no memory
                // and gets no slot.
                if state.register_homed_allocas.contains(&dest.0) {
                    continue;
                }
                if defer_vector_param_object(state, vector_params, dest, *ty) {
                    continue;
                }
                if *semantic_volatile {
                    state.volatile_alloca_values.insert(dest.0);
                }
                let is_param_alloca = all_param_allocas.contains(&dest.0);
                classify_alloca(
                    state,
                    dest,
                    *size,
                    *ty,
                    *align,
                    *semantic_volatile,
                    false,
                    is_param_alloca,
                    ctx,
                    assign_slot,
                    non_local_space,
                    deferred_slots,
                    block_space,
                    max_block_local_space,
                    defer_giant,
                    (share_slots && !is_param_alloca).then_some(&mut shared),
                );
            } else if let Instruction::InlineAsm {
                outputs,
                operand_types,
                ..
            } = inst
            {
                // Promoted InlineAsm output values need stack slots to hold
                // the output register value. These are "direct" slots (like
                // allocas) -- the slot contains the value itself, not a pointer.
                //
                // However, values defined by non-InlineAsm instructions (Copy,
                // Load, Phi, etc.) are pointer dereference outputs (e.g.,
                // "=r"(*ptr)). After mem2reg, the Load that produced the
                // pointer becomes a Copy, but the value still represents a
                // pre-existing pointer. These must NOT be promoted to direct
                // slots -- their stack slot holds the pointer itself, and
                // store_output_from_reg must store the asm result THROUGH
                // the pointer. Promoting them would cause the result to be
                // written to the slot instead of through the pointer.
                //
                // This check is more robust than checking reg_assigned alone,
                // because it also handles the case where the pointer value
                // is NOT register-allocated (e.g., due to register pressure
                // forcing the pointer to a stack slot).
                for (out_idx, (_, out_val, _)) in outputs.iter().enumerate() {
                    if !state.alloca_values.contains(&out_val.0)
                        && !non_asm_defined.contains(&out_val.0)
                        && collected_values.insert(out_val.0)
                    {
                        let slot_size: i64 = if out_idx < operand_types.len() {
                            match operand_types[out_idx] {
                                IrType::I128 | IrType::U128 | IrType::F128 => 16,
                                _ => 8,
                            }
                        } else {
                            8
                        };
                        state.asm_output_values.insert(out_val.0);
                        // On 32-bit targets, track 64-bit asm output values as "wide"
                        // so that Copy instructions referencing them use the multi-word
                        // copy path (copying both 32-bit halves) instead of only copying
                        // the low 32 bits. Without this, mem2reg-promoted 64-bit inline
                        // asm outputs (e.g., "+r" on unsigned long long) lose their high
                        // 32 bits when the value is copied to subsequent uses.
                        if crate::common::types::target_is_32bit() && out_idx < operand_types.len()
                        {
                            let is_wide = matches!(
                                operand_types[out_idx],
                                IrType::F64 | IrType::I64 | IrType::U64 | IrType::D64
                            );
                            if is_wide {
                                state.wide_values.insert(out_val.0);
                            }
                        }
                        multi_block_values.push(MultiBlockValue {
                            dest_id: out_val.0,
                            slot_size,
                        });
                    }
                }
            } else if let Instruction::ParamRef {
                dest,
                param_idx,
                ty,
            } = inst
            {
                // ParamRef loads a parameter value from its alloca slot.
                // Instead of allocating a separate stack slot for the ParamRef
                // dest, reuse the param alloca's slot. This saves 8 bytes per
                // promoted parameter (significant for kernel functions with
                // many parameters where frame size is critical).
                //
                // Safety: the alloca slot is rounded up to 8 bytes (by the
                // assign_slot callback), so storing a full 8-byte movq is safe.
                // emit_param_ref loads from the alloca with sign/zero extension,
                // then stores back to the same slot, which is a valid self-update
                // that sets the upper bytes to the correct extension.
                //
                // Exception: when the param alloca is modified after the initial
                // store (e.g., by an inlined callee writing to it directly, or
                // its address escaping to a call), the ParamRef must have its
                // own separate slot. Otherwise the ParamRef would read back the
                // modified value instead of the original parameter value.
                //
                // Second exception: OVER-ALIGNED (>16) param allocas. Their
                // slot is padded and every access — including the prologue
                // capture — targets the EFFECTIVE align_up'd address, not the
                // raw base. A ParamRef dest sharing that slot would access the
                // RAW base (its accesses resolve as a plain value), so the
                // capture (aligned) and the dest (raw) desync by the alignment
                // pad: the dest reads/writes padding garbage and, worse,
                // writes it back over the captured value (the garbage-copy
                // regression with runtime-nondeterministic results). The dest
                // keeps its own plain slot and emit_param_ref materializes it
                // FROM the alloca through the aligned address.
                if *param_idx < func.param_alloca_values.len() {
                    let alloca_val = func.param_alloca_values[*param_idx];
                    if !modified_param_allocas.contains(&alloca_val.0)
                        && !state.alloca_alignments.contains_key(&alloca_val.0)
                        && !reg_assigned.contains_key(&dest.0)
                    {
                        if let Some(&slot) = state.value_locations.get(&alloca_val.0) {
                            state.value_locations.insert(dest.0, slot);
                            // Propagate type tracking even when reusing the alloca
                            // slot, so downstream Copy instructions use the correct
                            // multi-word paths for wide/i128/f128 values.
                            if matches!(ty, IrType::I128 | IrType::U128) {
                                state.i128_values.insert(dest.0);
                            }
                            if crate::common::types::target_is_32bit()
                                && matches!(
                                    ty,
                                    IrType::F64 | IrType::I64 | IrType::U64 | IrType::D64
                                )
                            {
                                state.wide_values.insert(dest.0);
                            }
                            continue;
                        }
                    }
                }
                // Fallthrough: if alloca not found or modified, classify normally.
                classify_value(
                    state,
                    *dest,
                    inst,
                    ctx,
                    reg_assigned,
                    &compact_i686_values,
                    &f128_web_values,
                    &wide_typed,
                    &mut collected_values,
                    multi_block_values,
                    block_local_values,
                );
            } else if let Some(dest) = inst.dest() {
                classify_value(
                    state,
                    dest,
                    inst,
                    ctx,
                    reg_assigned,
                    &compact_i686_values,
                    &f128_web_values,
                    &wide_typed,
                    &mut collected_values,
                    multi_block_values,
                    block_local_values,
                );
            }
        }
    }

    place_shared_allocas(state, func, assign_slot, non_local_space, &shared);

    // Debug-only cross-check of the width invariant the whole small-slot
    // scheme rests on: a value in `small_slot_values` (4-byte slot, accessed
    // with ≤4-byte instructions on every path) must never be typed wider than
    // 4 bytes by the *single source of truth* the emitters consult
    // (`compute_value_type_map`, now a fixed point). Any violation here is a
    // future `movl store + movq reload` corruption waiting to happen — catch
    // it at compile time instead of as a kernel-boot miscompile.
    if std::env::var_os("CCC_VERIFY_SLOT_WIDTHS").is_some() && !state.small_slot_values.is_empty() {
        let map = crate::backend::common::compute_value_type_map(func);
        let mut bad: Vec<u32> = state
            .small_slot_values
            .iter()
            .copied()
            .filter(|v| map.get(v).is_some_and(|t| t.size() > 4))
            .collect();
        bad.sort_unstable();
        if !bad.is_empty() {
            panic!(
                "CCC_VERIFY_SLOT_WIDTHS: {} small-slot value(s) typed wider than \
                 4 bytes by compute_value_type_map in '{}': {:?}",
                bad.len(),
                func.name,
                bad
            );
        }
    }
}

/// ProPolice 2-tier local ordering for SSP-instrumented functions: place array,
/// byte-buffer, and address-taken non-parameter allocas directly below the
/// stack canary, and place scalar/pointer/parameter allocas below all buffers
/// so an upward buffer overflow hits the canary before corrupting local
/// pointers or loop bounds.
#[allow(clippy::too_many_arguments)]
fn classify_ssp_allocas(
    state: &mut crate::backend::state::CodegenState,
    func: &IrFunction,
    ctx: &StackLayoutContext,
    assign_slot: &impl Fn(i64, i64, i64) -> (i64, i64),
    non_local_space: &mut i64,
    deferred_slots: &mut Vec<DeferredSlot>,
    block_space: &mut FxHashMap<usize, i64>,
    max_block_local_space: &mut i64,
    defer_giant: &mut Vec<(u32, i64, i64)>,
    share_slots: bool,
    vector_params: &[VectorParamHome],
) {
    let param_set: FxHashSet<u32> = func.param_alloca_values.iter().map(|v| v.0).collect();
    let mut addr_taken: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                Instruction::GetElementPtr { base, .. } => {
                    addr_taken.insert(base.0);
                }
                Instruction::Store {
                    val: Operand::Value(v),
                    ..
                } => {
                    addr_taken.insert(v.0);
                }
                Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } => {
                    for arg in &info.args {
                        if let Operand::Value(v) = arg {
                            addr_taken.insert(v.0);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let ptr_size = crate::common::types::target_ptr_size();
    let downward = assign_slot(0, 8, 8).0 < 0;
    // Two passes order buffer and non-buffer allocas. Giant objects are not
    // placed here at all -- they are deferred to the end of the frame (see the
    // deferral note in `classify_alloca`), so the pass shape is the same for
    // every function.
    let pass_order: [bool; 2] = if downward {
        [true, false]
    } else {
        [false, true]
    };
    for want_buffer in pass_order {
        // Buffers share with buffers and the rest with the rest, each inside
        // its own region: the canary stays next to every buffer.
        let mut shared: Vec<SharedCandidate> = Vec::new();
        for block in &func.blocks {
            for inst in &block.instructions {
                let Instruction::Alloca {
                    dest,
                    size,
                    ty,
                    align,
                    semantic_volatile,
                    ..
                } = inst
                else {
                    continue;
                };
                if func.ssp.stack_guard_alloca == Some(*dest) {
                    continue;
                }
                // See the same test in `classify_instructions`: no slot for
                // an object in a register, with or without a canary.
                if state.register_homed_allocas.contains(&dest.0) {
                    continue;
                }
                if defer_vector_param_object(state, vector_params, dest, *ty) {
                    continue;
                }
                let is_buffer = !param_set.contains(&dest.0)
                    && (*size > ptr_size
                        || matches!(*ty, IrType::I8 | IrType::U8)
                        || addr_taken.contains(&dest.0));
                if is_buffer != want_buffer {
                    continue;
                }
                if *semantic_volatile {
                    state.volatile_alloca_values.insert(dest.0);
                }
                let is_param_alloca = param_set.contains(&dest.0);
                classify_alloca(
                    state,
                    dest,
                    *size,
                    *ty,
                    *align,
                    *semantic_volatile,
                    is_buffer,
                    is_param_alloca,
                    ctx,
                    assign_slot,
                    non_local_space,
                    deferred_slots,
                    block_space,
                    max_block_local_space,
                    defer_giant,
                    (share_slots && !is_param_alloca).then_some(&mut shared),
                );
            }
        }
        place_shared_allocas(state, func, assign_slot, non_local_space, &shared);
    }
    if !downward {
        *non_local_space = place_stack_guard_late(state, func, assign_slot, *non_local_space);
    }
}

/// A vector parameter whose value lives in memory: the entry load `value`
/// of the parameter object `object` (`vector_param_homes`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct VectorParamHome {
    /// The value the entry load defines.
    pub(super) value: u32,
    /// The parameter object it loads, which the prologue fills.
    pub(super) object: u32,
    /// Size and requested alignment of the object, for the slot it needs
    /// when it cannot take the value's home after all.
    pub(super) object_size: i64,
    pub(super) object_align: i64,
}

/// The vector twin of the `ParamRef` rule in `classify_instructions`: entry
/// load -> parameter object, for the vector parameters whose value lives in
/// memory.
///
/// A vector parameter that `vec_ssa` promoted is read by ONE entry load of
/// its parameter object (`x86_vector_param_loads`).  When the load's value has
/// an XMM home the prologue hands the incoming register over and the object
/// is dead.  When it has none -- it is live across a call -- the prologue
/// stored the register into the object and the load then copied the object
/// into the value's home: the same bytes held twice, a load and a store to do
/// it, and 16 or 32 bytes of frame.
///
/// Instead the object has no slot of its own.  The value is placed like any
/// other value -- its tier, its alignment, its copy web and whatever shares
/// its slot are decided by the rules that decide them for every value -- and
/// once all homes are final the OBJECT is put where the value lives
/// (`settle_vector_param_homes`).  The prologue's capture of the argument is
/// then the value's definition, and the load emits nothing
/// (`vec_param_slot_shared`).
///
/// (The other direction, the value moving into a slot the object owns, is
/// what this replaced before it was ever released: a value's home is not its
/// own to choose.  `f4 s = a;` after a call and in front of a loop that
/// accumulates into `s` makes the value a member of the accumulator's copy
/// web, `resolve_copy_aliases` moves every member to the root's slot, and the
/// parameter was then read from a slot nothing had written.)
///
/// Why one slot is sound:
/// * the object is mentioned by that load and by nothing else (the helper's
///   own condition), so the capture is the only write the object ever sees
///   and nothing but the load would read a slot of its own;
/// * the entry block runs once, first (checked here: nothing branches to
///   it), and the load sits in its prefix behind allocas, `ParamRef`s and
///   loads of other parameter objects.  The only values defined between the
///   prologue and the load are those the prefix defines, and none of them
///   can be dead before the load, for nothing in the prefix reads them.  So
///   whatever shares the home with this value -- its web, a colour class,
///   the block-local pool -- is not in it yet when the capture writes it,
///   and the capture is exactly the definition the load would have been.
///
/// Left alone: an over-aligned object (its address is computed, not a slot),
/// one that lies in the caller's argument area, one the back end keeps in a
/// register or has no use for, and a load whose value gets no slot.  The
/// last group repeats `classify_value`'s tests term for term: a candidate is
/// a value that function places.
pub(super) fn vector_param_homes(
    state: &crate::backend::state::CodegenState,
    func: &IrFunction,
    ctx: &StackLayoutContext,
    reg_assigned: &FxHashMap<u32, PhysReg>,
) -> Vec<VectorParamHome> {
    if crate::common::types::target_elf_machine() != 62 || state.disable_regalloc {
        return Vec::new();
    }
    let loads = super::regalloc_helpers::x86_vector_param_loads(func);
    if loads.iter().all(Option::is_none) {
        return Vec::new();
    }
    let Some(entry) = func.blocks.first() else {
        return Vec::new();
    };
    let mut entry_runs_once = true;
    for block in &func.blocks {
        block
            .terminator
            .for_each_target(|target| entry_runs_once &= target != entry.label);
        for successor in crate::ir::analysis::asm_goto_successors(block) {
            entry_runs_once &= successor != entry.label;
        }
    }
    if !entry_runs_once {
        return Vec::new();
    }
    let requested_align: FxHashMap<u32, usize> = entry
        .instructions
        .iter()
        .filter_map(|inst| match inst {
            Instruction::Alloca { dest, align, .. } => Some((dest.0, *align)),
            _ => None,
        })
        .collect();
    loads
        .into_iter()
        .enumerate()
        .filter_map(|(index, load)| {
            let (dest, bytes) = load?;
            let object = func.param_alloca_values.get(index)?.0;
            let align = *requested_align.get(&object)?;
            let object_has_a_plain_slot = align <= 16
                && !ctx.dead_param_allocas.contains(&object)
                && !state.incoming_byval_slots.contains_key(&object)
                && !state.register_homed_allocas.contains(&object)
                && !state.asm_cc_branch_output_ptrs.contains(&object);
            let value_is_placed = ctx.used_values.contains(&dest.0)
                && !reg_assigned.contains_key(&dest.0)
                && !state.never_materialized_values.contains(&dest.0)
                && !ctx.immediately_consumed.contains(&dest.0);
            (object_has_a_plain_slot && value_is_placed).then_some(VectorParamHome {
                value: dest.0,
                object,
                object_size: bytes as i64,
                object_align: align as i64,
            })
        })
        .collect()
}

/// Whether `dest` is a parameter object that `settle_vector_param_homes`
/// places.  It is then registered as the object it is and gets no slot yet,
/// exactly like a dead parameter object.
fn defer_vector_param_object(
    state: &mut crate::backend::state::CodegenState,
    vector_params: &[VectorParamHome],
    dest: &Value,
    ty: IrType,
) -> bool {
    if !vector_params.iter().any(|param| param.object == dest.0) {
        return false;
    }
    state.alloca_values.insert(dest.0);
    state.alloca_types.insert(dest.0, ty);
    true
}

/// Put each parameter object of `params` where the vector read from it
/// lives, now that every home is final, and record the loads that therefore
/// emit nothing (`vec_param_slot_shared`).  See `vector_param_homes`.
/// Returns the frame space, which grows only in the cases below.
///
/// An object gets a slot of its own after all, and its load stays an
/// ordinary load, when the value has no slot, when its home is already the
/// home of another parameter of `params`, or when its home is the slot of
/// some other object.  None of the three follows from the candidate rule --
/// a candidate is a value `classify_value` places, and two parameters that
/// are live at once cannot share a slot -- so they are the answer to a fault
/// elsewhere, and the answer is the code this optimisation replaces rather
/// than a wrong program.
pub(super) fn settle_vector_param_homes(
    state: &mut crate::backend::state::CodegenState,
    params: &[VectorParamHome],
    assign_slot: &impl Fn(i64, i64, i64) -> (i64, i64),
    mut total_space: i64,
) -> i64 {
    if params.is_empty() {
        return total_space;
    }
    let object_slots: FxHashSet<i64> = state
        .alloca_values
        .iter()
        .filter_map(|id| state.value_locations.get(id))
        .map(|slot| slot.0)
        .collect();
    let mut homes: FxHashSet<i64> = FxHashSet::default();
    for param in params {
        let home = state
            .value_locations
            .get(&param.value)
            .copied()
            .filter(|home| !object_slots.contains(&home.0) && homes.insert(home.0));
        match home {
            Some(home) => {
                state.value_locations.insert(param.object, home);
                state.vec_param_slot_shared.insert(param.value);
            }
            None => {
                let (slot, new_space) =
                    assign_slot(total_space, param.object_size, param.object_align);
                state.value_locations.insert(param.object, StackSlot(slot));
                total_space = new_space;
            }
        }
    }
    total_space
}

/// Classify a single Alloca instruction into Tier 1 (permanent) or Tier 3 (block-local).
#[allow(clippy::too_many_arguments)]
fn classify_alloca(
    state: &mut crate::backend::state::CodegenState,
    dest: &Value,
    size: usize,
    ty: IrType,
    align: usize,
    semantic_volatile: bool,
    pin_near_canary: bool,
    is_param_alloca: bool,
    ctx: &StackLayoutContext,
    assign_slot: &impl Fn(i64, i64, i64) -> (i64, i64),
    non_local_space: &mut i64,
    deferred_slots: &mut Vec<DeferredSlot>,
    block_space: &mut FxHashMap<usize, i64>,
    max_block_local_space: &mut i64,
    defer_giant: &mut Vec<(u32, i64, i64)>,
    shared: Option<&mut Vec<SharedCandidate>>,
) {
    // `Alloca.align` is authoritative, for parameter allocas too: the
    // lowering homes a parameter alloca at `max(struct_align, param_align)`
    // (func_lowering.rs, `allocate_function_params`), and the only pass that
    // lowers it afterwards is `downgrade_nonescaping_vector_align`, which
    // does so exactly when it has proven every use alignment-insensitive
    // (the capture store and every x86 param copy are unaligned moves).
    // Re-raising it here from `IrParam` undid that proof for every
    // 32-byte `vector_size` parameter the SIMD lowering did not take whole:
    // a per-access `leaq; addq $31; andq $-32` realign for each lane.
    //
    // Non-parameter local objects of >= 16 bytes on 64-bit targets (outside
    // size builds) get at least 16-byte stack alignment so SSE/VEX vector
    // accesses on local buffers (e.g. ChaCha state / stack arrays) can use
    // aligned loads/stores and fold into arithmetic instructions.
    let effective_align = if !is_param_alloca
        && size >= 16
        && size <= i32::MAX as usize
        && align < 16
        && !crate::common::types::target_is_32bit()
        && !state.optimize_size
    {
        16
    } else {
        align
    };
    let extra = if effective_align > 16 {
        effective_align - 1
    } else {
        0
    };
    let ptr_size = crate::common::types::target_ptr_size() as i64;
    // Alloca slots must be at least pointer-sized (8 bytes on 64-bit, 4 on 32-bit)
    // to safely hold ParamRef values that store via movq/sd (full register width).
    let raw_size = if size == 0 {
        ptr_size
    } else {
        (size as i64).max(ptr_size)
    };

    state.alloca_values.insert(dest.0);
    state.alloca_types.insert(dest.0, ty);
    if state.asm_cc_branch_output_ptrs.contains(&dest.0) {
        // The condition-code result is consumed only by certified branches;
        // no machine output store or stack object survives that proof.
        return;
    }
    // The caller already created this callee-owned by-value object. Its
    // checked ABI alignment satisfies Alloca.align, including >16 alignment;
    // do not register a runtime align-up or reserve a second local object.
    if let Some(&slot) = state.incoming_byval_slots.get(&dest.0) {
        state.value_locations.insert(dest.0, slot);
        return;
    }
    if effective_align > 16 {
        state.alloca_alignments.insert(dest.0, effective_align);
    }

    // Skip dead param allocas (still registered so backend recognizes them).
    if ctx.dead_param_allocas.contains(&dest.0) {
        if std::env::var("CCC_DEBUG_SLOTS").is_ok() {
            lccc::cli::stderr_line(format_args!(
                "[SLOTS]   alloca v{} SKIPPED: dead param",
                dest.0
            ));
        }
        return;
    }

    // Skip dead non-param allocas (never referenced by any instruction).
    if ctx.coalescable_allocas.dead.contains(&dest.0) {
        if std::env::var("CCC_DEBUG_SLOTS").is_ok() {
            lccc::cli::stderr_line(format_args!(
                "[SLOTS]   alloca v{} SKIPPED: dead (no recorded uses)",
                dest.0
            ));
        }
        return;
    }

    // A giant object -- one that on its own forces the frame past the imm32
    // window -- is placed LAST, at the deepest address in the frame, by
    // `place_giant_allocas_late`. Its own accesses materialise the address
    // (its base is far from the frame register by construction), while
    // parameter homes, spill slots and temporaries then stay within a few
    // kilobytes of the frame register. That is what keeps their displacements
    // encodable in `-fomit-frame-pointer` mode -- where no second anchor
    // exists -- and in a function with a dynamic alloca, which moves `%rsp`
    // behind the allocator's back. Ordinary frames never reach this branch.
    if size > i32::MAX as usize {
        defer_giant.push((dest.0, raw_size + extra as i64, effective_align as i64));
        return;
    }

    // Single-block allocas: use block-local coalescing (Tier 3).
    // Over-aligned allocas (> 16) are excluded because their alignment
    // padding complicates coalescing.
    // Allocas whose single use-block is inside a LOOP are excluded too: the
    // block-local region shares offsets across blocks assuming exclusive
    // execution, but loop bodies re-enter, so a loop-carried alloca (written
    // in iteration N, read in N+1) is clobbered by other values at the same
    // offset (simd_avx2_256 / vector_defer_multidef_slot regressions). Loop
    // allocas get permanent Tier-1 slots instead.
    let use_block_in_loop = ctx
        .coalescable_allocas
        .single_block
        .get(&dest.0)
        .map(|&ub| ctx.block_loop_depth.get(ub).copied().unwrap_or(1) != 0)
        .unwrap_or(false);
    if effective_align <= 16 && !semantic_volatile && !pin_near_canary && !use_block_in_loop {
        if let Some(&use_block) = ctx.coalescable_allocas.single_block.get(&dest.0) {
            let alloca_size = raw_size + extra as i64;
            let alloca_align = effective_align as i64;
            let bs = block_space.entry(use_block).or_insert(0);
            let before = *bs;
            let (_, new_space) = assign_slot(*bs, alloca_size, alloca_align);
            *bs = new_space;
            if new_space > *max_block_local_space {
                *max_block_local_space = new_space;
            }
            deferred_slots.push(DeferredSlot {
                dest_id: dest.0,
                size: alloca_size,
                align: alloca_align,
                block_offset: before,
            });
            return;
        }
    }

    // Non-coalescable allocas get permanent Tier 1 slots: one each, or one
    // for several that are never live together, decided once all of them are
    // known (`place_shared_allocas`).
    if let Some(shared) = shared
        && effective_align <= 16
        && !semantic_volatile
    {
        shared.push(SharedCandidate {
            id: dest.0,
            size: raw_size + extra as i64,
            align: effective_align as i64,
        });
        return;
    }
    let (slot, new_space) = assign_slot(
        *non_local_space,
        raw_size + extra as i64,
        effective_align as i64,
    );
    state.value_locations.insert(dest.0, StackSlot(slot));
    *non_local_space = new_space;
}

/// Give the collected Tier 1 objects their slots, in the order they were
/// declared: one slot per class of objects that are never live together
/// (`alloca_sharing::share_classes`), as large and as aligned as its largest
/// member, placed where the class's first object stands.
fn place_shared_allocas(
    state: &mut crate::backend::state::CodegenState,
    func: &IrFunction,
    assign_slot: &impl Fn(i64, i64, i64) -> (i64, i64),
    non_local_space: &mut i64,
    shared: &[SharedCandidate],
) {
    if shared.is_empty() {
        return;
    }
    let classes = alloca_sharing::share_classes(func, shared);
    let class_count = classes.iter().map(|&c| c as usize + 1).max().unwrap_or(0);
    let mut extent = vec![(0i64, 0i64); class_count];
    for (candidate, &class) in shared.iter().zip(&classes) {
        let (size, align) = &mut extent[class as usize];
        *size = (*size).max(candidate.size);
        *align = (*align).max(candidate.align);
    }
    let mut slots: Vec<Option<StackSlot>> = vec![None; class_count];
    for (candidate, &class) in shared.iter().zip(&classes) {
        let slot = *slots[class as usize].get_or_insert_with(|| {
            let (size, align) = extent[class as usize];
            let (slot, new_space) = assign_slot(*non_local_space, size, align);
            *non_local_space = new_space;
            StackSlot(slot)
        });
        state.value_locations.insert(candidate.id, slot);
    }
}

/// Classify a non-alloca value into Tier 2 (multi-block) or Tier 3 (block-local).
fn classify_value(
    state: &mut crate::backend::state::CodegenState,
    dest: Value,
    inst: &Instruction,
    ctx: &StackLayoutContext,
    reg_assigned: &FxHashMap<u32, PhysReg>,
    compact_i686_values: &FxHashSet<u32>,
    f128_web_values: &FxHashSet<u32>,
    wide_typed: &FxHashSet<u32>,
    collected_values: &mut FxHashSet<u32>,
    multi_block_values: &mut Vec<MultiBlockValue>,
    block_local_values: &mut Vec<BlockLocalValue>,
) {
    let mut is_i128 = matches!(inst.result_type(), Some(IrType::I128) | Some(IrType::U128));
    let is_f128 = matches!(inst.result_type(), Some(IrType::F128))
        || matches!(
            inst,
            Instruction::Copy {
                src: Operand::Const(IrConst::LongDouble(..)),
                ..
            }
        )
        || f128_web_values.contains(&dest.0);

    // Copy instructions have result_type() = None, so we must check whether
    // the source operand is an I128 value. If it is, the Copy dest also needs
    // a 16-byte slot; otherwise the codegen's emit_copy_i128 will overflow an
    // 8-byte slot into the adjacent stack slot, corrupting other values.
    if !is_i128 {
        if let Instruction::Copy {
            src: Operand::Value(src_val),
            ..
        } = inst
        {
            if state.i128_values.contains(&src_val.0) {
                is_i128 = true;
            }
        }
    }

    // Detect values whose spill representation fits in four bytes.  x86-64
    // uses this for explicitly typed ≤32-bit results.  i686 additionally uses
    // the fixed-point Copy inference above because pointers and all ordinary
    // scalar GPR values are naturally four bytes, while Copy itself carries no
    // result type after phi elimination.
    //
    // Slot sharing is partitioned by exact size class (Tier 3 free lists,
    // Tier 2 graph coloring, copy aliases), so a 4-byte slot is never shared
    // with an 8-byte value.  That makes the old stale-upper-half hazard
    // structurally impossible rather than dependent on allocation order.
    let small_slots_enabled = crate::common::types::target_small_slots()
        && std::env::var_os("CCC_NO_SMALL_SLOTS").is_none();
    // A narrow `result_type()` is necessary but NOT sufficient: Copy/Phi dests
    // inherit their type from an incoming value, so a value the emitters will
    // move with `movq` can still be defined here with a 32-bit result type.
    // Such a value must keep an 8-byte slot (see `wide_typed` above).
    let is_small = small_slots_enabled
        && !wide_typed.contains(&dest.0)
        && (compact_i686_values.contains(&dest.0)
            || matches!(
                inst.result_type(),
                Some(IrType::I8)
                    | Some(IrType::U8)
                    | Some(IrType::I16)
                    | Some(IrType::U16)
                    | Some(IrType::I32)
                    | Some(IrType::U32)
                    | Some(IrType::F32)
            ));
    let is_vector = state.vector_values.contains(&dest.0);
    let is_vector128 = state.vector128_values.contains(&dest.0);
    let memcpy_width = ctx.memcpy_value_sizes.get(&dest.0).copied().unwrap_or(0) as i64;
    let mut slot_size: i64 = if is_vector && !is_vector128 {
        32 // AVX2 256-bit vectors need 32 bytes
    } else if is_vector128 {
        16 // SSE 128-bit vectors need 16 bytes
    } else if is_i128 || is_f128 {
        16
    } else if is_small {
        // Width-partitioned small slot: only ever shared with other 4-byte
        // values, and only accessed with ≤4-byte instructions.
        4
    } else {
        8
    };
    // A value that is a Memcpy dest/src can need a wider slot than its type
    // suggests: struct-by-value temps are copied through their pointer, and
    // the documented regression (simd_avx2_256 mul_ps) had a 32-byte vector
    // copy overflowing an 8-byte fallback slot. That protection is bounded
    // at 32 bytes on purpose: `Memcpy`'s dest/src operands are POINTERS
    // (backend/generation.rs marks them ptr_uses), and any copy larger than
    // a vector is by construction a buffer copy through those pointers —
    // the pointer value's own home stays 8 bytes. Unbounded, the floor
    // handed ZSTD_decodeLiteralsBlock's 64 KiB literal-buffer copies
    // (rep movsb / memmove of 65536 bytes) 65536-byte spill slots: the
    // frame ballooned to 131 KB, the boot stack ran out of .bss, spilled
    // frames landed INSIDE .text, and the overwritten code triple-faulted
    // the preboot decompressor (session-35 kernel boot failure).
    //
    // The widened size is rounded up to a canonical slot class (8/16/32).
    // The block-local (Tier-3) pool packs entries at their exact size, while
    // every arch closure reserves `size` rounded up to 4 or 8 when the final
    // mapping `assign_slot(base + offset, size, ..)` runs.  A raw width such
    // as 5 (an i686 pointer that feeds a 5-byte `__builtin_memcpy`) therefore
    // advanced the pool by 5 but was placed 8 deep: the second such value
    // landed 4 bytes below the emitted `subl $N, %esp`, where the memcpy's own
    // `pushl %esi` overwrote the source pointer (torture memcpy-a1/a2 -O1,
    // i686).  Canonical classes are also the only sizes the pool's free
    // lists can share.
    if memcpy_width > slot_size && memcpy_width <= 32 {
        slot_size = (memcpy_width as u64).next_power_of_two().max(8) as i64;
    }

    if is_i128 {
        state.i128_values.insert(dest.0);
    }

    // On 32-bit targets, track values wider than 32 bits for multi-word copy handling.
    if crate::common::types::target_is_32bit() {
        let is_wide = matches!(
            inst.result_type(),
            Some(IrType::F64 | IrType::I64 | IrType::U64 | IrType::D64)
        );
        if is_wide {
            state.wide_values.insert(dest.0);
        }
    }

    // SIMD home metadata comes from IntrinsicOp::vector_home_width in the
    // stack-layout pre-scan, then propagates through value copies and PHIs.
    // These homes need protected slots to prevent reuse from corrupting data.
    // vector_result_width describes actual results instead; a store's source
    // home metadata is neither a produced value nor a memory-effect proof.
    if (is_vector || is_vector128) && !state.vector_temp_released.contains(&dest.0) {
        state.protected_slot_values.insert(dest.0);
    }

    let debug_protect = std::env::var("LCCC_DEBUG_PROTECT").is_ok();

    // Skip values codegen will fold away entirely (no code, no slot),
    // including a ZMM-homed hidden 64-byte return-buffer `ParamRef(0)`.
    if state.never_materialized_values.contains(&dest.0)
        || state.register_homed_allocas.contains(&dest.0)
    {
        return;
    }
    // Skip register-assigned values (no stack slot needed).
    if reg_assigned.contains_key(&dest.0) {
        if debug_protect && state.protected_slot_values.contains(&dest.0) {
            lccc::cli::stderr_line(format_args!(
                "[CLASSIFY] SSA {} is protected but register-assigned, skipping slot",
                dest.0
            ));
        }
        return;
    }

    // Skip dead values (defined but never used).
    if !ctx.used_values.contains(&dest.0) {
        if state.protected_slot_values.contains(&dest.0) {
            state.unused_protected_values.insert(dest.0);
        }
        if debug_protect && state.protected_slot_values.contains(&dest.0) {
            lccc::cli::stderr_line(format_args!(
                "[CLASSIFY] SSA {} is protected but not in used_values, skipping slot",
                dest.0
            ));
        }
        return;
    }

    // Skip copy-aliased values (they'll share root's slot). Not for i128/f128.
    // Also don't skip protected values (vectors, DynAlloca results) - they need
    // unique slots even if copy-aliased, to prevent corruption from slot reuse.
    // Also don't skip multi-defined values (from phi elimination): they have
    // complex liveness across blocks that makes slot sharing unsafe. The alias
    // root might be block-local (Tier 3, reusable), but the multi-def value
    // needs persistence across blocks.
    let is_copy_aliased = ctx.copy_alias.contains_key(&dest.0);
    let is_protected = state.protected_slot_values.contains(&dest.0);
    let is_multi_def = ctx.multi_def_values.contains(&dest.0);
    // Don't skip copy-aliased values that have cross-block uses: the alias
    // root might be block-local (Tier 3, reusable), but this value needs
    // its data to persist across blocks.
    let has_cross_block_use = ctx.use_blocks_map.get(&dest.0).is_some_and(|blks| {
        blks.iter()
            .any(|&b| ctx.def_block.get(&dest.0).is_none_or(|&db| b != db))
    });
    // Always classify copy-aliased values into their own slots. The
    // resolve_copy_aliases phase may later share the slot with the alias root
    // when safe (no interference), but values must have their own fallback slot
    // in case resolve_copy_aliases blocks the sharing due to liveness conflicts.
    // Skipping classification here can leave a live value without a location.
    if !is_i128
        && !is_f128
        && !is_protected
        && !is_multi_def
        && !has_cross_block_use
        && is_copy_aliased
    {
        if std::env::var("CCC_NO_SLOT_COALESCE").is_ok() {
            // When slot coalescing is fully disabled, classify normally (fall through).
        }
        // Otherwise: fall through to normal classification — give the value its own slot.
    }
    if debug_protect && is_protected && is_copy_aliased {
        lccc::cli::stderr_line(format_args!(
            "[CLASSIFY] SSA {} is protected AND copy-aliased, allocating slot anyway",
            dest.0
        ));
    }

    // Skip immediately-consumed values: produced and consumed in adjacent
    // instructions, kept alive in the accumulator register cache without
    // needing a stack slot. Values wider than the accumulator never get here:
    // the allocator's accumulator-home selection excludes them by their
    // value-type-map width (which, unlike `result_type()`, also types Copy
    // destinations). Not for i128/f128 (need 16-byte special handling).
    if !is_i128 && !is_f128 && ctx.immediately_consumed.contains(&dest.0) {
        return;
    }

    // Dedup multi-def values (phi results appear in multiple blocks).
    if !collected_values.insert(dest.0) {
        return;
    }

    // Track values that use 4-byte slots so store/load paths can emit
    // 4-byte instructions (movl, sw/lw, str/ldr w-reg) instead of 8-byte.
    if is_small {
        state.small_slot_values.insert(dest.0);
    }

    if let Some(target_blk) = coalescable_group(dest.0, ctx, state) {
        block_local_values.push(BlockLocalValue {
            dest_id: dest.0,
            slot_size,
            block_idx: target_blk,
        });
    } else {
        multi_block_values.push(MultiBlockValue {
            dest_id: dest.0,
            slot_size,
        });
    }
}

/// Assign stack slots for block-local values using intra-block greedy reuse.
///
/// Within a single block, values have short lifetimes. By tracking when each
/// value is last used, we can reuse its stack slot for later values. This is
/// critical for functions like blake2s_compress_generic where macro expansion
/// creates thousands of short-lived intermediates in a single loop body block.

/// Per-block last-use / definition-index computation for Tier-3 block-local
/// slot coloring (extracted from `assign_tier3_block_local_slots` to keep
/// that function under the audit census limit).
fn compute_tier3_block_local_liveness(
    func: &IrFunction,
    ctx: &StackLayoutContext,
    block_local_set: &FxHashSet<u32>,
) -> (FxHashMap<u32, usize>, FxHashMap<u32, usize>) {
    let mut last_use: FxHashMap<u32, usize> = FxHashMap::default();
    let mut def_inst_idx: FxHashMap<u32, usize> = FxHashMap::default();

    for block in &func.blocks {
        for (inst_idx, inst) in block.instructions.iter().enumerate() {
            if let Some(dest) = inst.dest() {
                if block_local_set.contains(&dest.0) {
                    def_inst_idx.insert(dest.0, inst_idx);
                }
            }
            for_each_operand_in_instruction(inst, |op| {
                if let Operand::Value(v) = op {
                    if block_local_set.contains(&v.0) {
                        last_use.insert(v.0, inst_idx);
                    }
                    // Extend copy-alias root's last_use when the aliased
                    // value is used as an operand.
                    if let Some(&root) = ctx.copy_alias.get(&v.0) {
                        if block_local_set.contains(&root) {
                            let root_last = last_use.get(&root).copied().unwrap_or(0);
                            if inst_idx > root_last {
                                last_use.insert(root, inst_idx);
                            }
                        }
                    }
                }
            });
            for_each_value_use_in_instruction(inst, |v| {
                if block_local_set.contains(&v.0) {
                    last_use.insert(v.0, inst_idx);
                }
                // Extend copy-alias root's last_use when the aliased
                // value is used as a value reference (e.g., dest_ptr in
                // Intrinsic, ptr in Store/Load).
                if let Some(&root) = ctx.copy_alias.get(&v.0) {
                    if block_local_set.contains(&root) {
                        let root_last = last_use.get(&root).copied().unwrap_or(0);
                        if inst_idx > root_last {
                            last_use.insert(root, inst_idx);
                        }
                    }
                }
            });
            // Extend last_use for InlineAsm output pointer values: Phase 4 reads
            // these from stack slots AFTER the asm executes. Also extend
            // copy-alias roots which hold the actual slot.
            if let Instruction::InlineAsm { outputs, .. } = inst {
                for (_, v, _) in outputs {
                    let extended = inst_idx + 1;
                    if block_local_set.contains(&v.0) {
                        last_use.insert(v.0, extended);
                    }
                    if let Some(&root) = ctx.copy_alias.get(&v.0) {
                        if block_local_set.contains(&root) {
                            last_use.insert(root, extended);
                        }
                    }
                }
            }
        }
        for_each_operand_in_terminator(&block.terminator, |op| {
            if let Operand::Value(v) = op {
                if block_local_set.contains(&v.0) {
                    last_use.insert(v.0, block.instructions.len());
                }
            }
        });

        // F128 source pointer liveness extension (Tier 3 block-local mirror).
        //
        // When an F128 Load uses a pointer, the codegen records that pointer so
        // Call emission can reload the full 128-bit value later. The pointer's
        // slot must stay live until the F128 dest's last use, otherwise the
        // greedy slot coloring reuses it and the Call dereferences garbage.
        for inst in &block.instructions {
            if let Instruction::Load { dest, ptr, ty, .. } = inst {
                if *ty == IrType::F128 && block_local_set.contains(&ptr.0) {
                    if let Some(&dest_last) = last_use.get(&dest.0) {
                        let ptr_last = last_use.get(&ptr.0).copied().unwrap_or(0);
                        if dest_last > ptr_last {
                            last_use.insert(ptr.0, dest_last);
                        }
                        if let Some(&root) = ctx.copy_alias.get(&ptr.0) {
                            if block_local_set.contains(&root) {
                                let root_last = last_use.get(&root).copied().unwrap_or(0);
                                if dest_last > root_last {
                                    last_use.insert(root, dest_last);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    (last_use, def_inst_idx)
}

/// Patch Tier-3 block-local def/last_use intervals for backend-fused
/// same-block div/rem pairs and i686 mul-acc chains, mirroring
/// `patch_divrem_tail_intervals` and `patch_mulacc_intervals` in regalloc.
/// Without this, a fused tail dest written at its head instruction can have
/// its slot reused by an intervening value in `[head..tail)`, and a virtual
/// mul-acc feeder or dead I64<->U64 nop-cast source whose cast emits
/// nothing can have its slot expired and overwritten before the fused head
/// reads it.
fn patch_tier3_fused_intervals(
    func: &IrFunction,
    ctx: &StackLayoutContext,
    block_local_set: &FxHashSet<u32>,
    last_use: &mut FxHashMap<u32, usize>,
    def_inst_idx: &mut FxHashMap<u32, usize>,
) {
    let ra_config = crate::backend::regalloc::RaConfig::from_process_env();
    let mut block_start: Vec<u32> = Vec::with_capacity(func.blocks.len());
    let mut pt = 0u32;
    for block in &func.blocks {
        block_start.push(pt);
        pt += block.instructions.len() as u32 + 1;
    }
    let pt_to_block_inst = |p: u32| -> Option<(usize, usize)> {
        let bi = block_start.partition_point(|&s| s <= p).checked_sub(1)?;
        let local = (p - block_start[bi]) as usize;
        Some((bi, local))
    };
    let extend_last_use = |last_use: &mut FxHashMap<u32, usize>, val_id: u32, idx: usize| {
        if block_local_set.contains(&val_id) {
            let cur = last_use.get(&val_id).copied().unwrap_or(0);
            if idx > cur {
                last_use.insert(val_id, idx);
            }
        }
        if let Some(&root) = ctx.copy_alias.get(&val_id) {
            if block_local_set.contains(&root) {
                let cur = last_use.get(&root).copied().unwrap_or(0);
                if idx > cur {
                    last_use.insert(root, idx);
                }
            }
        }
    };
    let pull_def_earlier =
        |def_inst_idx: &mut FxHashMap<u32, usize>, val_id: u32, head_idx: usize| {
            if block_local_set.contains(&val_id) {
                let cur = def_inst_idx.get(&val_id).copied().unwrap_or(usize::MAX);
                if head_idx < cur {
                    def_inst_idx.insert(val_id, head_idx);
                }
            }
            if let Some(&root) = ctx.copy_alias.get(&val_id) {
                if block_local_set.contains(&root) {
                    let cur = def_inst_idx.get(&root).copied().unwrap_or(usize::MAX);
                    if head_idx < cur {
                        def_inst_idx.insert(root, head_idx);
                    }
                }
            }
        };
    if let Some(target) = crate::backend::regalloc::divrem_target_for_current_arch() {
        let pairs = crate::backend::regalloc::compute_i686_divrem_pairs_with_config(
            func, target, &ra_config,
        );
        for (&tail_dest, &head_pt) in &pairs.head_point_of_tail {
            if let Some((_, head_idx)) = pt_to_block_inst(head_pt) {
                let orig_def = def_inst_idx.get(&tail_dest).copied().unwrap_or(head_idx);
                pull_def_earlier(&mut *def_inst_idx, tail_dest, head_idx);
                // Keep the tail slot alive at least through its IR def point
                // in case the backend falls back to non-fused emission.
                extend_last_use(&mut *last_use, tail_dest, orig_def);
            }
        }
    }
    if crate::common::types::target_is_32bit() {
        let chains =
            crate::backend::regalloc::compute_i686_mulacc_chains_with_config(func, &ra_config);
        if !chains.chains.is_empty() {
            let mut cast_src: FxHashMap<u32, Operand> = FxHashMap::default();
            for block in &func.blocks {
                for inst in &block.instructions {
                    if let Instruction::Cast {
                        dest,
                        src,
                        from_ty,
                        to_ty,
                    } = inst
                    {
                        if matches!(
                            (from_ty, to_ty),
                            (
                                IrType::U8
                                    | IrType::U16
                                    | IrType::U32
                                    | IrType::Ptr
                                    | IrType::I8
                                    | IrType::I16
                                    | IrType::I32
                                    | IrType::I64
                                    | IrType::U64,
                                IrType::I64 | IrType::U64
                            )
                        ) {
                            cast_src.insert(dest.0, src.clone());
                        }
                    }
                }
            }
            for chain in &chains.chains {
                if let Some((_, head_idx)) = pt_to_block_inst(chain.head_point) {
                    let tail_orig = def_inst_idx
                        .get(&chain.tail_dest)
                        .copied()
                        .unwrap_or(head_idx);
                    let end_idx = head_idx.max(tail_orig);
                    pull_def_earlier(&mut *def_inst_idx, chain.tail_dest, head_idx);
                    extend_last_use(&mut *last_use, chain.tail_dest, end_idx);
                    for f in chain.feeders().chain(chain.dead_nop_casts.iter().copied()) {
                        if let Some(Operand::Value(sv)) = cast_src.get(&f) {
                            extend_last_use(&mut *last_use, sv.0, end_idx);
                        }
                    }
                    for op in [&chain.rhs, &chain.addend] {
                        if let Operand::Value(sv) = op {
                            extend_last_use(&mut *last_use, sv.0, end_idx);
                        }
                    }
                }
            }
        }
    }
}

pub(super) fn assign_tier3_block_local_slots(
    state: &crate::backend::state::CodegenState,
    func: &IrFunction,
    ctx: &StackLayoutContext,
    coalesce: bool,
    block_local_values: &[BlockLocalValue],
    deferred_slots: &mut Vec<DeferredSlot>,
    block_space: &mut FxHashMap<usize, i64>,
    max_block_local_space: &mut i64,
    assign_slot: &impl Fn(i64, i64, i64) -> (i64, i64),
) {
    if block_local_values.is_empty() {
        return;
    }

    if !coalesce {
        // Fallback: no reuse, just accumulate. Offsets keep natural
        // alignment (8 for ≥8-byte slots) so the finalize-time mapping
        // cannot shift a wide slot onto a neighbour (see the coalescing
        // path's alignment note).
        for blv in block_local_values {
            let bs = block_space.entry(blv.block_idx).or_insert(0);
            // 16/32-byte vector slots are 16-byte aligned in the pool:
            // legacy-SSE memory-form consumers (andnpd/pandn/memfolds) read
            // vector homes directly and fault on unaligned operands.
            let vec_align = blv.slot_size >= 16;
            let before = if vec_align {
                (*bs + 15) & !15
            } else if blv.slot_size >= 8 {
                (*bs + 7) & !7
            } else {
                *bs
            };
            let (_, new_space) = assign_slot(before, blv.slot_size, if vec_align { 16 } else { 0 });
            // new_space already includes the closure's FPO shift for the
            // align-16 entries, so the bs advance absorbs it exactly.
            *bs = new_space.max(before + blv.slot_size);
            if new_space > *max_block_local_space {
                *max_block_local_space = new_space;
            }
            deferred_slots.push(DeferredSlot {
                dest_id: blv.dest_id,
                size: blv.slot_size,
                align: if vec_align { 16 } else { 0 },
                block_offset: before,
            });
        }
        return;
    }

    // Probe the arch closure's FPO alignment shift ONCE (x86 FPO returns
    // -24 for a 16-byte/16-aligned probe allocation, everything else -16 or
    // a positive slot): 16/32-byte deferred entries map with align=16 and
    // their finalize-time +8 address shift must be pre-absorbed here by
    // advancing the block space past the shifted window, exactly like the
    // single-block coalescable-alloca path already does via assign_slot's
    // new_space.
    let fpo_vec_shift = {
        let probe = assign_slot(0, 16, 16).0;
        if probe < 0 { (-16 - probe).max(0) } else { 0 }
    };
    // Effective window of a deferred entry: align-16 entries sit +shift
    // into their pool reservation (the finalize mapping rounds the END up
    // and shifts by the same amount).
    let window = |off: i64, size: i64| -> (i64, i64) {
        if size >= 16 {
            (off + fpo_vec_shift, size)
        } else {
            (off, size)
        }
    };

    let block_local_set: FxHashSet<u32> = block_local_values.iter().map(|v| v.dest_id).collect();
    let (mut last_use, mut def_inst_idx) =
        compute_tier3_block_local_liveness(func, ctx, &block_local_set);
    patch_tier3_fused_intervals(
        func,
        ctx,
        &block_local_set,
        &mut last_use,
        &mut def_inst_idx,
    );

    // Group block-local values by block, preserving effective definition order.
    let mut per_block: FxHashMap<usize, Vec<(u32, i64)>> = FxHashMap::default();
    for blv in block_local_values {
        per_block
            .entry(blv.block_idx)
            .or_default()
            .push((blv.dest_id, blv.slot_size));
    }
    // Restore definition-order soundness invariant after pulling fused
    // divrem/mulacc tail definitions earlier to their head instruction index.
    for values in per_block.values_mut() {
        values.sort_by_key(|&(dest_id, _)| def_inst_idx.get(&dest_id).copied().unwrap_or(0));
    }

    // For each block, assign slots with greedy coloring.
    //
    // PROCESSING ORDER IS A SOUNDNESS INVARIANT: values MUST be visited in
    // definition order. The expiry rule (`active[i].0 < my_def`) frees an
    // occupant's slot relative to the CURRENT value's def point; visiting a
    // later-defined value first would free slots that an earlier-defined,
    // still-unprocessed value (whose lifetime encloses the occupant's) must
    // not reuse — the zlib-ng build_tree v89/v319 overlap was exactly this
    // bug when a size-descending reorder was tried. Size-class packing gains
    // must come from the exact-size free lists alone, never from reordering.
    let debug_protect = std::env::var("LCCC_DEBUG_PROTECT").is_ok();
    for (blk_idx, values) in &per_block {
        let mut active: Vec<(usize, i64, i64)> = Vec::new(); // (last_use, offset, size)
        let mut free_4: Vec<i64> = Vec::new();
        let mut free_8: Vec<i64> = Vec::new();
        let mut free_16: Vec<i64> = Vec::new();
        let mut free_32: Vec<i64> = Vec::new();
        let mut block_peak: i64 = block_space.get(blk_idx).copied().unwrap_or(0);

        for &(dest_id, slot_size) in values {
            let my_def = def_inst_idx.get(&dest_id).copied().unwrap_or(0);

            // Release expired slots.
            let mut i = 0;
            while i < active.len() {
                if active[i].0 < my_def {
                    let (_, off, sz) = active.swap_remove(i);
                    if sz >= 32 {
                        free_32.push(off);
                    } else if sz == 16 {
                        free_16.push(off);
                    } else if sz == 8 {
                        free_8.push(off);
                    } else {
                        free_4.push(off);
                    }
                } else {
                    i += 1;
                }
            }

            // Try to reuse a freed slot of EXACTLY matching size. The exact-
            // size partition is what makes 4-byte slots sound: a 4-byte store
            // into a slot previously owned by an 8-byte value would leave that
            // value's stale upper half readable by later 64-bit accesses.
            // Protected values (DynAlloca results, vector temps) must get unique slots.
            //
            // Reuse is additionally gated to the four canonical size classes.
            // The release side buckets EVERY non-16/8 size into free_4, so a
            // 12-byte value used to reuse a 4-byte slot: its 12-byte extent
            // then overlapped the two slots following that offset (silent
            // corruption of live neighbours) AND block_peak never grew, so
            // total_space undercounted and the deepest slot landed below the
            // emitted `subl $N` frame — where the prologue's push-staging
            // (push %esi/%edi) clobbers it (stdarg-3 va_arg temp: s2 written
            // to fini_array instead of the global). Non-canonical sizes are
            // never freed into a list they can safely share: allocate fresh,
            // reserving what the arch closure will actually occupy (below).
            let can_reuse = !state.protected_slot_values.contains(&dest_id)
                && matches!(slot_size, 4 | 8 | 16 | 32);
            let free_list = if slot_size >= 32 {
                &mut free_32
            } else if slot_size == 16 {
                &mut free_16
            } else if slot_size == 8 {
                &mut free_8
            } else {
                &mut free_4
            };
            let mut reused_offset: Option<i64> = None;
            if can_reuse && free_list.len() > 0 {
                let reused = free_list.pop().unwrap();
                // OCCUPANCY CHECK — the exact-size free lists are not
                // cross-checked, so an entry can be STALE: the offset may
                // have been re-allocated to a value from a DIFFERENT size
                // list that is still live (free_16 keeps offset O after its
                // 16-byte owner expired; an 8-byte value then takes O from
                // free_8 and is live when a later 16-byte value pops O from
                // free_16 again). Reuse only when no active entry's WINDOW
                // overlaps this one's; otherwise fall through to a fresh
                // pool slot (the stale entry is dropped, not re-pushed).
                let (rstart, rsize) = window(reused, slot_size);
                let overlaps_active = active.iter().any(|&(_, aoff, asz)| {
                    let (astart, asize) = window(aoff, asz);
                    rstart < astart + asize && astart < rstart + rsize
                });
                if !overlaps_active {
                    if debug_protect {
                        lccc::cli::stderr_line(format_args!(
                            "[PROTECT-T3] SSA {} reused block-local slot {}",
                            dest_id, reused
                        ));
                    }
                    reused_offset = Some(reused);
                }
            }
            let offset = if let Some(reused) = reused_offset {
                reused
            } else {
                // Natural alignment inside the pool is what keeps the final
                // `assign_slot(nls + block_offset, size, ..)` mapping
                // shift-free: finalize rounds an 8-byte value at a 4-mod-8
                // pool offset up to the next 8-byte boundary, silently
                // shifting it ONTO the following small slot's bytes (the
                // rot() v11/v14 [40,48) vs [44,48) overlap). Reused offsets
                // are already size-aligned by construction.
                //
                // 16/32-byte vector slots additionally align to 16 (see the
                // fallback path note): legacy-SSE memory-form consumers of a
                // vector home require it. Reused 16-class offsets inherit
                // the alignment because every 16-class slot entered the
                // free list from this same 16-aligned placement.
                //
                // The reservation must also cover what the finalize-time
                // `assign_slot` occupies, not just `slot_size`: every arch
                // closure rounds a non-4-byte allocation up to a multiple of
                // 8 (and places it at an 8-aligned depth), so a size outside
                // the canonical classes (none are produced today; see the
                // memcpy-width note in `classify_value`) is placed 8-aligned
                // and reserves its rounded extent.  Packing it at its exact
                // size let the finalize mapping push the deepest slot below
                // the frame.
                let canonical = matches!(slot_size, 4 | 8 | 16 | 32);
                let off = if slot_size >= 16 {
                    (block_peak + 15) & !15
                } else if (slot_size >= 8 || !canonical) && block_peak % 8 != 0 {
                    (block_peak + 7) & !7
                } else {
                    block_peak
                };
                let extent = if slot_size >= 16 {
                    (slot_size + 15) & !15
                } else if canonical {
                    slot_size
                } else {
                    (slot_size + 7) & !7
                };
                // Absorb the FPO address shift into the block space so the
                // NEXT entry's reservation starts past this entry's shifted
                // window (mirrors assign_slot's new_space bookkeeping).
                block_peak = off + extent + if slot_size >= 16 { fpo_vec_shift } else { 0 };
                if debug_protect && !can_reuse {
                    lccc::cli::stderr_line(format_args!(
                        "[PROTECT-T3] SSA {} is protected, forced new slot at offset {}",
                        dest_id, off
                    ));
                }
                off
            };

            let my_last = last_use.get(&dest_id).copied().unwrap_or(my_def);
            active.push((my_last, offset, slot_size));

            deferred_slots.push(DeferredSlot {
                dest_id,
                size: slot_size,
                // >=16 entries carry align=16: the closure's FPO +8 makes
                // their final ADDRESS 16-aligned; the pool advance above
                // pre-absorbs the shift, so the mapping stays collision-free.
                align: if slot_size >= 16 { 16 } else { 0 },
                block_offset: offset,
            });
        }

        if block_peak > *max_block_local_space {
            *max_block_local_space = block_peak;
        }
    }
}

/// Assign stack slots for multi-block values using liveness-based packing.
///
/// Uses a greedy interval coloring algorithm: sort by start point, greedily assign
/// to the first slot whose previous occupant's interval has ended. This is optimal
/// for interval graphs (chromatic number equals clique number).
pub(super) fn assign_tier2_liveness_packed_slots(
    state: &mut crate::backend::state::CodegenState,
    coalesce: bool,
    cached_liveness: Option<crate::backend::liveness::LivenessResult>,
    func: &IrFunction,
    multi_block_values: &[MultiBlockValue],
    non_local_space: &mut i64,
    assign_slot: &impl Fn(i64, i64, i64) -> (i64, i64),
) {
    if multi_block_values.is_empty() {
        return;
    }

    // RA-23 makes accumulator homes explicit and the caller quarantines
    // copy/phi/multi-def webs whose edge semantics are resolved later. Ordinary
    // SSA values use hole-aware closed-boundary coloring by default.
    //
    // Returns-twice functions (__builtin_setjmp) must never use packed slots:
    // the resume edge from any call that longjmps back into the setjmp frame
    // is not modeled by the plain-CFG liveness that drives the packing, so a
    // packed slot can be handed to an unrelated value in another block while
    // a setjmp-live value still occupies it.  gcc.c-torture
    // execute/built-in-setjmp.c at -O2 caught exactly this: the "test" string
    // pointer's slot was reused by the alloca/loop else-branch, so after the
    // longjmp landed, strcmp compared against a clobbered pointer and the
    // test aborted.  Fall back to distinct permanent slots instead.
    //
    // TIER-2 SLOT SHARING IS ON BY DEFAULT (opt out with CCC_NO_TIER2_GRAPH=1;
    // CCC_TIER2_GRAPH=1 is accepted as a historical no-op alias).
    //
    // Why this is sound after PR #358's width fix: the -O2 preboot-ZSTD
    // corruption ("ZSTD-compressed data is corrupt", errcode=20 at
    // zstd_decompress_block.c:242) was a *width* bug, not a coloring bug.
    // ZSTD_decodeLiteralsBlock stored one CFG path's value with
    // `movl %eax,80(%rsp)` (a 4-byte small slot) and the join reloaded it
    // with `movq 80(%rsp),%rax`, so the high half was a neighbour's bytes.
    // The layout's own evidence proves the coloring was never the trigger:
    //   * convex-hull (fat) interference instead of per-segment holes: still
    //     FAILS  ->  even fat-interval-disjoint sharing could not help,
    //     because the corrupting store/reload pair was a SINGLE value whose
    //     slot was simply too narrow for one of its own accesses.
    //   * CCC_NO_SMALL_SLOTS=1 (all 8-byte slots) -> MATCH  (the width veto)
    //   * disabling every IR pass individually (34 names): no change.
    // Once a value whose materialisation width exceeds 4 bytes is refused a
    // 4-byte slot (backend::common::wide_typed_values + the fixpoint
    // compute_value_type_map), every small slot is accessed ≤4 bytes wide on
    // ALL paths, so sharing between width-partitioned slot classes cannot
    // resurrect the stale-high-half read.
    //
    // The colorer itself (graph_coloring::color_stack_slots) compares the
    // CONVEX HULL of each value's segments — i.e. it colours fat intervals,
    // the same model the linear-scan register allocator uses. Two values
    // share a slot only when their full live ranges are disjoint, so the
    // CFG-hole under-recording that the old per-segment test was exposed to
    // cannot hand a live slot to a neighbour (a value live across an
    // unrecorded hole keeps its hull spanning that hole, and the neighbour's
    // hull overlaps it -> no sharing). CCC_TIER2_SEGMENTS=1 opts back into
    // the maximum per-segment sharing for A/B measurement only; it is the
    // risky model (requires the liveness to record every hole exactly) and is
    // therefore never the default.
    if !coalesce || std::env::var_os("CCC_NO_TIER2_GRAPH").is_some() || has_builtin_setjmp(func) {
        // Single-block vector temporaries share slots by live interval. A
        // returns-twice function keeps every value in a unique slot (the
        // setjmp resume edge is not in the interval model).
        let pool = std::mem::take(&mut state.vector_pool);
        let placed: FxHashSet<u32> = if pool.is_empty() || has_builtin_setjmp(func) {
            FxHashSet::default()
        } else {
            let members: Vec<(u32, i64)> = multi_block_values
                .iter()
                .map(|m| (m.dest_id, m.slot_size))
                .collect();
            super::vector_pool::assign_pool_slots(
                &mut state.value_locations,
                &pool,
                &members,
                non_local_space,
                assign_slot,
            )
        };
        state.vector_pool = pool;
        for mbv in multi_block_values {
            if placed.contains(&mbv.dest_id) {
                continue;
            }
            // Vector slots (16/32 bytes) are 16-aligned — see the Tier-3
            // note; the same legacy-SSE memory-form consumers apply.
            let align = if mbv.slot_size >= 16 { 16 } else { 0 };
            let (slot, new_space) = assign_slot(*non_local_space, mbv.slot_size, align);
            state.value_locations.insert(mbv.dest_id, StackSlot(slot));
            *non_local_space = new_space;
        }
        return;
    }

    let liveness = cached_liveness.unwrap_or_else(|| {
        let mut lv = compute_live_intervals(func);
        let ra_config = crate::backend::regalloc::RaConfig::from_process_env();
        crate::backend::regalloc::patch_divrem_tail_intervals(func, &mut lv, &ra_config);
        if crate::common::types::target_is_32bit() {
            crate::backend::regalloc::patch_mulacc_intervals(func, &mut lv, &ra_config);
        }
        lv
    });
    let values: Vec<(u32, i64)> = multi_block_values
        .iter()
        .map(|value| (value.dest_id, value.slot_size))
        .collect();
    super::graph_coloring::color_stack_slots(
        state,
        func,
        &liveness,
        &values,
        non_local_space,
        assign_slot,
    );
}

/// Assign final offsets for deferred block-local values. All deferred values
/// share a pool starting at `non_local_space`; each value's final slot is
/// computed by adding its block-local offset to the global base.
///
/// When coalescable allocas with alignment > 8 are mixed with non-aligned
/// block-local values, `assign_slot(nls + block_offset, size, align)` can
/// produce overlapping slot offsets because alignment rounding in assign_slot
/// may cause differently-sized/aligned values to collapse to the same final
/// offset. To prevent this, we align `non_local_space` up to the maximum
/// alignment required by any deferred slot before computing final offsets.
/// This ensures that `nls + block_offset` preserves the alignment invariants
/// that were established during the block-space accumulation phase.
pub(super) fn finalize_deferred_slots(
    state: &mut crate::backend::state::CodegenState,
    deferred_slots: &[DeferredSlot],
    non_local_space: i64,
    max_block_local_space: i64,
    assign_slot: &impl Fn(i64, i64, i64) -> (i64, i64),
) -> i64 {
    if !deferred_slots.is_empty() && max_block_local_space > 0 {
        // Find the maximum alignment required by any deferred slot and align
        // non_local_space to it. This prevents alignment rounding in assign_slot
        // from causing adjacent slots to overlap when nls is not aligned.
        // 16/32-byte deferred slots (vector temps) demand a 16-aligned base:
        // their pool offsets are 0 mod 16 (see the Tier-3 allocator), so a
        // 0-mod-16 base makes every final ADDRESS 16-aligned — the
        // legacy-SSE memory-form consumers of vector homes require exactly
        // that. ds.align itself stays 0: the deferred mapping is positional
        // and must never trigger the arch closure's >=16 address shift (on
        // x86 FPO that shift slides a slot's extent 8 bytes onto its pool
        // neighbour's bytes).
        let max_align = deferred_slots
            .iter()
            .map(|ds| {
                if ds.align > 0 {
                    ds.align
                } else if ds.size >= 16 {
                    16
                } else {
                    8
                }
            })
            .max()
            .unwrap_or(8);
        // ALWAYS 8-align the deferred-region base: Tier-2 small slots leave
        // non_local_space at a 4-mod-8 value, and the pool offsets of 8-byte
        // values are 8-aligned only relative to an 8-aligned base. With a
        // 4-mod-8 base, finalize's alignment rounding shifts wide slots onto
        // small slots' bytes (rot() v11/v14 overlap).
        let aligned_nls = if max_align > 8 {
            crate::common::types::align_up(non_local_space as usize, max_align as usize) as i64
        } else {
            (non_local_space + 7) & !7
        };
        // NOTE: the base must stay 0 mod 16 (NOT shifted by the closure's
        // FPO +8). The deferred mapping is only self-consistent when
        // round_up(B + o + s, a) == B + round_up(o + s, a) for every entry,
        // which requires B == 0 mod a; each align-16 entry's per-slot FPO
        // shift is then exactly absorbed by the +shift advance its
        // allocation site already baked into the block-space sequence
        // (site-607 allocas always did this; the Tier-3 pool/fallback do it
        // via the same probed shift).
        if std::env::var("CCC_DEBUG_SLOTS").is_ok() {
            lccc::cli::stderr_line(format_args!(
                "[SLOTS]   block-region base aligned_nls={} max_block_local_space={} n_deferred={}",
                aligned_nls,
                max_block_local_space,
                deferred_slots.len()
            ));
        }
        // The pool accounting (`max_block_local_space`) and the placement
        // below must agree: a slot whose extent reaches past the returned
        // space lies outside the emitted frame, where pushes, calls and
        // signal frames overwrite it.  The returned space therefore covers
        // the deepest placement unconditionally; debug builds additionally
        // insist that the pool accounting already did.
        let pool_end = aligned_nls + max_block_local_space;
        let mut deepest_end = pool_end;
        for ds in deferred_slots {
            let (slot, end) = assign_slot(aligned_nls + ds.block_offset, ds.size, ds.align);
            debug_assert!(
                end <= pool_end,
                "deferred slot v{} (pool offset {}, size {}) ends at {} past the block-local \
                 region end {}",
                ds.dest_id,
                ds.block_offset,
                ds.size,
                end,
                pool_end
            );
            deepest_end = deepest_end.max(end);
            if std::env::var("CCC_DEBUG_SLOTS").is_ok() {
                lccc::cli::stderr_line(format_args!(
                    "[SLOTS]   deferred v{} block_offset={} size={} align={} -> slot {}",
                    ds.dest_id, ds.block_offset, ds.size, ds.align, slot
                ));
            }
            state.value_locations.insert(ds.dest_id, StackSlot(slot));
        }
        deepest_end
    } else {
        non_local_space
    }
}

/// Propagate stack slots from root values to their copy aliases.
/// Each aliased value gets the same StackSlot as its root, eliminating
/// a separate slot allocation and making the Copy a harmless self-move.
pub(super) fn resolve_copy_aliases(
    state: &mut crate::backend::state::CodegenState,
    copy_alias: &FxHashMap<u32, u32>,
    phi_web_aliases: &FxHashSet<u32>,
    loop_phi_aliases: &FxHashSet<u32>,
    func: &crate::ir::reexports::IrFunction,
) {
    let debug_slot_coalesce = std::env::var("CCC_DEBUG_SLOT_COALESCE").is_ok();
    let mut resolved_count = 0usize;
    let mut blocked_overlap_count = 0usize;
    let mut blocked_width_mismatch_count = 0usize;
    let mut blocked_missing_root_count = 0usize;
    // Build liveness intervals for interference checking.
    // We use a lightweight approach: compute def-point and last-use-point for
    // each value by scanning all instructions. Two values interfere if their
    // [def, last_use] intervals overlap.
    let mut def_point: FxHashMap<u32, u32> = FxHashMap::default();
    let mut last_use: FxHashMap<u32, u32> = FxHashMap::default();
    let mut point: u32 = 0;
    for block in &func.blocks {
        for inst in &block.instructions {
            // Record definition point
            if let Some(dest) = inst.dest() {
                def_point.entry(dest.0).or_insert(point);
            }
            // Record uses
            inst.for_each_used_value(|vid| {
                last_use.insert(vid, point);
            });
            point += 1;
        }
        // Terminator uses
        block.terminator.for_each_used_value(|vid| {
            last_use.insert(vid, point);
        });
        point += 1;
    }

    for (&dest_id, &root_id) in copy_alias {
        // An over-aligned (>16) alloca's slot is PADDED: the effective
        // address (align_up) differs from the raw slot base, and every
        // access routes through the aligned address. A plain SSA value
        // sharing that slot would read/write the RAW base and desync
        // from the aligned accesses (the parameter capture writes the
        // aligned slot; ParamRef copies read it through the same aligned
        // address). Refuse the share for BOTH endpoints so the aliased
        // value keeps its own plain slot — its accesses are then correct
        // by construction, and the copy between the two runs through the
        // aligned address on the alloca side.
        if state.alloca_alignments.contains_key(&dest_id)
            || state.alloca_alignments.contains_key(&root_id)
        {
            continue;
        }
        // For phi-web coalesced values, force-overwrite the existing slot with
        // the root's slot. These values were checked for interference during
        // phi-web analysis and are safe to share. Loop-backedge phi aliases are
        // likewise certified (by detect_phi_coalesce_groups) and must also
        // overwrite the Tier-3 slot the backedge source already received.
        if !phi_web_aliases.contains(&dest_id) && !loop_phi_aliases.contains(&dest_id) {
            // For non-phi-web aliases, skip values that already have slots.
            if state.value_locations.contains_key(&dest_id) {
                continue;
            }
        }

        // Skip non-phi-web aliases when slot coalescing is disabled.
        // Copy aliases can incorrectly share slots between values with
        // different lifetimes in complex functions (e.g., sqlite3_str_vappendf).
        // Phi-web aliases have been verified for interference during analysis.
        // Skip ALL copy aliases when slot coalescing is disabled.
        // Both regular and phi-web aliases can cause slot collisions
        // in large functions like sqlite3_str_vappendf (24KB, 500+ locals).
        if std::env::var("CCC_NO_SLOT_COALESCE").is_ok() {
            continue;
        }

        // The CFG-aware coalescer has already proven that every member of this
        // alias class is non-interfering on real CFG edges. Its members must
        // therefore override their fallback slots. The legacy heuristic retains
        // its old linear interval guard when explicitly selected for bisection.
        let cfg_proven = std::env::var("CCC_NO_CFG_COPY_COALESCE").is_err()
            && phi_web_aliases.contains(&dest_id);
        // Width-class UNIFICATION for a web whose root already owns the wider
        // slot.
        //
        // A copy/phi web carries one C type, yet its members can land in
        // different width classes: `is_small` requires `!wide_typed`, and a
        // Copy/Phi dest is `wide_typed` because its emitter moves it with
        // `movq`, while the BinOp feeding it has a narrow `result_type()` and
        // is classified small. Every member is then rejected below as a width
        // mismatch and the web never coalesces.
        //
        // Measured cost of that rejection on `arith_loop` (32 loop-carried
        // ints): the CFG coalescer proved all 21 phi pairs non-interfering and
        // `resolve=0, blocked_width_mismatch=21`. Each rejected pair keeps two
        // slots and a latch copy, so `c += d*e` compiled to
        // `movl slot_old,%eax; imull; addl slot_other,%eax; movl %eax,slot_new`
        // — three stack references where GCC emits one in-place
        // `addl %r15d, slot`. Hot-loop stack refs: lccc 123, GCC 50.
        //
        // Unify toward the WIDER class, and only when the root is the wide
        // one: the dest then stores through `movq` into the root's 8-byte
        // slot, so every access to the shared slot is 8 bytes wide and no
        // stale upper half can survive. (A 32-bit x86-64 ALU result is
        // zero-extended into the full register, so the `movq` store of a
        // narrow value writes a well-defined zero-extended image.) The
        // opposite direction — a wide dest into a 4-byte root slot — would
        // overrun the slot and is still refused.
        if state.small_slot_values.contains(&dest_id) && !state.small_slot_values.contains(&root_id)
        {
            state.small_slot_values.remove(&dest_id);
        }
        // Width-class guard: never share a slot across 4-byte/8-byte classes.
        // A small value storing movl into an 8-byte root's slot leaves the
        // root's stale upper half for later 64-bit readers; conversely an
        // 8-byte movq store into a 4-byte slot corrupts the slot's neighbour.
        // Copy/phi webs carry one type, so a mismatch here can only come from
        // a Cast-fed copy web — keep both values in their own slots instead.
        if state.small_slot_values.contains(&dest_id) != state.small_slot_values.contains(&root_id)
        {
            blocked_width_mismatch_count += 1;
            continue;
        }
        if let Some(&slot) = state.value_locations.get(&root_id) {
            // Loop-backedge phi aliases are certified by
            // detect_phi_coalesce_groups: the phi dest (root) is provably dead
            // after the backedge source (dest) is defined, so the generic
            // def/last-use check — which conservatively rejects them because
            // the phi dest is used again on later iterations — does not apply.
            // CFG-proven aliases (phi-web analysis) carry their own proof too.
            if std::env::var("CCC_DEBUG_LOOP_PHI").is_ok() && loop_phi_aliases.contains(&dest_id) {
                lccc::cli::stderr_line(format_args!(
                    "[LOOP_PHI-RESOLVE] dest=v{} root=v{} slot={} certified",
                    dest_id, root_id, slot.0
                ));
            }
            if !cfg_proven && !loop_phi_aliases.contains(&dest_id) {
                let dest_def = def_point.get(&dest_id).copied().unwrap_or(u32::MAX);
                let root_last = last_use.get(&root_id).copied().unwrap_or(0);
                if dest_def <= root_last {
                    blocked_overlap_count += 1;
                    continue; // Root still live when dest is defined
                }
            }
            state.value_locations.insert(dest_id, slot);
            resolved_count += 1;
        } else {
            blocked_missing_root_count += 1;
            continue;
        }
        // Propagate small-slot property
        if state.small_slot_values.contains(&root_id) {
            state.small_slot_values.insert(dest_id);
        }
        // Propagate alloca status
        if state.alloca_values.contains(&root_id) {
            state.alloca_values.insert(dest_id);
        }
        if let Some(&align) = state.alloca_alignments.get(&root_id) {
            state.alloca_alignments.insert(dest_id, align);
        }
    }

    if debug_slot_coalesce && !copy_alias.is_empty() {
        lccc::cli::stderr_line(format_args!(
            "[SLOT-COALESCE] resolve fn={} requested={} resolved={} blocked_overlap={} blocked_missing_root={} blocked_width_mismatch={}",
            func.name,
            copy_alias.len(),
            resolved_count,
            blocked_overlap_count,
            blocked_missing_root_count,
            blocked_width_mismatch_count,
        ));
    }
}

/// On 32-bit targets, propagate wide-value status through Copy chains.
///
/// Copy instructions for 64-bit values (F64, I64, U64) need 8-byte copies
/// (two movl instructions) instead of the default 4-byte. The initial
/// wide_values set only includes typed instructions; phi elimination creates
/// Copy chains where the destination has no type info. A worklist visits
/// each copy/alias edge once in each direction, including cycles.
pub(super) fn propagate_wide_values(
    state: &mut crate::backend::state::CodegenState,
    func: &IrFunction,
    copy_alias: &FxHashMap<u32, u32>,
) {
    if !crate::common::types::target_is_32bit() {
        return;
    }

    let is_wide_ty =
        |ty: IrType| matches!(ty, IrType::F64 | IrType::I64 | IrType::U64 | IrType::D64);

    // A value whose own producer yields a scalar that fits one register is
    // never a pair, whatever a consuming instruction's declared type claims.
    //
    // `Cast { from_ty: U64, to_ty: U8 }` of a comparison result is the shape
    // that reaches here: simplification removes the zero-extension between a
    // comparison and its truncation (`c = (u8)(u64)(a < b)`) but leaves the
    // truncation's `from_ty` at the removed extension's width, and the
    // use-context marking below then types the I8 boolean as a pair. The
    // register allocator homes such a value in ONE GPR (`collect_non_gpr_values`
    // classifies by the defining instruction), so the mark is unsatisfiable
    // by construction: the i686 pair loader skips a register home for a
    // non-`zext_wide_values` wide value and reads whatever `%eax` holds
    // instead (carry-chain fuzz seed 12, `-O2 -m32`, f0: a stray
    // `movzbl %al, %eax` after a wide select's pair store). The mark is also
    // pointless for a truncating cast, which only ever needs the low word.
    //
    // `Copy` destinations inherit the evidence: a copy of a narrow value is
    // narrow, and it is the copy that a wide consumer usually names. A
    // phi-eliminated web may copy from several sources, so a destination is
    // narrow only when EVERY definition is (one wide or untyped definition
    // keeps the pair). In particular, a constant Copy has no result type:
    // ignoring that edge would lose the high half of `phi(narrow, 1<<40)`.
    let mut typed_wide: FxHashSet<u32> = FxHashSet::default();
    let mut typed_narrow: FxHashSet<u32> = FxHashSet::default();
    let mut untyped_defs: FxHashSet<u32> = FxHashSet::default();
    let mut copy_sources: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    let mut copy_dests: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Some(dest) = inst.dest() {
                match inst.result_type() {
                    Some(ty) if is_wide_ty(ty) => {
                        typed_wide.insert(dest.0);
                    }
                    Some(_) => {
                        typed_narrow.insert(dest.0);
                    }
                    None => {
                        if !matches!(
                            inst,
                            Instruction::Copy {
                                src: Operand::Value(_),
                                ..
                            }
                        ) {
                            untyped_defs.insert(dest.0);
                        }
                    }
                }
            }
            if let Instruction::Copy {
                dest,
                src: Operand::Value(src),
            } = inst
            {
                copy_sources.entry(dest.0).or_default().push(src.0);
                copy_dests.entry(src.0).or_default().push(dest.0);
            }
        }
    }
    let mut narrow_defined: FxHashSet<u32> = typed_narrow
        .into_iter()
        .filter(|id| {
            !typed_wide.contains(id) && !untyped_defs.contains(id) && !copy_sources.contains_key(id)
        })
        .collect();
    let mut narrow_source_count: FxHashMap<u32, usize> = FxHashMap::default();
    let mut work: Vec<u32> = narrow_defined.iter().copied().collect();
    while let Some(id) = work.pop() {
        let Some(dests) = copy_dests.get(&id) else {
            continue;
        };
        for &d in dests {
            if narrow_defined.contains(&d) || typed_wide.contains(&d) || untyped_defs.contains(&d) {
                continue;
            }
            let seen = narrow_source_count.entry(d).or_insert(0);
            *seen += 1;
            if *seen == copy_sources.get(&d).map_or(0, Vec::len) {
                narrow_defined.insert(d);
                work.push(d);
            }
        }
    }

    for block in &func.blocks {
        for inst in &block.instructions {
            if let Some(dest) = inst.dest() {
                if let Some(ty) = inst.result_type() {
                    if is_wide_ty(ty) {
                        state.wide_values.insert(dest.0);
                    }
                }
            }
            match inst {
                Instruction::Store {
                    val: Operand::Value(v),
                    ty,
                    ..
                } if is_wide_ty(*ty) => {
                    state.wide_values.insert(v.0);
                }
                Instruction::Call { info, .. } => {
                    for (arg, &arg_ty) in info.args.iter().zip(&info.arg_types) {
                        if is_wide_ty(arg_ty) {
                            if let Operand::Value(v) = arg {
                                state.wide_values.insert(v.0);
                            }
                        }
                    }
                }
                Instruction::BinOp {
                    op, lhs, rhs, ty, ..
                } if is_wide_ty(*ty) => {
                    if let Operand::Value(v) = lhs {
                        state.wide_values.insert(v.0);
                    }
                    if !matches!(
                        op,
                        crate::ir::ops::IrBinOp::Shl
                            | crate::ir::ops::IrBinOp::LShr
                            | crate::ir::ops::IrBinOp::AShr
                    ) {
                        if let Operand::Value(v) = rhs {
                            state.wide_values.insert(v.0);
                        }
                    }
                }
                Instruction::Cmp { lhs, rhs, ty, .. } if is_wide_ty(*ty) => {
                    if let Operand::Value(v) = lhs {
                        state.wide_values.insert(v.0);
                    }
                    if let Operand::Value(v) = rhs {
                        state.wide_values.insert(v.0);
                    }
                }
                Instruction::Cast {
                    src: Operand::Value(v),
                    from_ty,
                    ..
                } if is_wide_ty(*from_ty) => {
                    state.wide_values.insert(v.0);
                }
                Instruction::UnaryOp {
                    src: Operand::Value(v),
                    ty,
                    ..
                } if is_wide_ty(*ty) => {
                    state.wide_values.insert(v.0);
                }
                Instruction::Phi { dest, ty, incoming } if is_wide_ty(*ty) => {
                    state.wide_values.insert(dest.0);
                    for (op, _) in incoming {
                        if let Operand::Value(v) = op {
                            state.wide_values.insert(v.0);
                        }
                    }
                }
                Instruction::Select {
                    true_val,
                    false_val,
                    ty,
                    ..
                } if is_wide_ty(*ty) => {
                    if let Operand::Value(v) = true_val {
                        state.wide_values.insert(v.0);
                    }
                    if let Operand::Value(v) = false_val {
                        state.wide_values.insert(v.0);
                    }
                }
                _ => {}
            }
        }
        if let Terminator::Return(Some(Operand::Value(v))) = &block.terminator {
            if is_wide_ty(func.return_type) {
                state.wide_values.insert(v.0);
            }
        }
    }

    if !state.wide_values.is_empty() {
        // Reuse the adjacency maps, adding stable aliases only AFTER the
        // directional narrow proof. Wide use evidence travels both ways.
        for (&dest_id, &root_id) in copy_alias {
            copy_sources.entry(dest_id).or_default().push(root_id);
            copy_dests.entry(root_id).or_default().push(dest_id);
        }
        work.extend(state.wide_values.iter().copied());
        while let Some(id) = work.pop() {
            for &neighbor in copy_sources
                .get(&id)
                .into_iter()
                .flatten()
                .chain(copy_dests.get(&id).into_iter().flatten())
            {
                if state.wide_values.insert(neighbor) {
                    work.push(neighbor);
                }
            }
        }
        // No iteration cap: a reverse-ordered chain needs one round per
        // edge under a flat fixpoint scan. Stopping after 100 rounds used to
        // silently truncate the unvisited tail of an otherwise wide web.
        // Each value is queued once here, so cycles terminate in O(V + E).
    }

    // Last word: the producer's own type. A use-context mark (including one
    // that arrived through a Copy edge above) never overrides it.
    state.wide_values.retain(|v| !narrow_defined.contains(v));
}

/// Place deferred giant objects at the deepest addresses of the frame.
///
/// A giant object forces the frame past the imm32 displacement window, so its
/// own base cannot be named by a frame-relative memory operand; every access
/// to it materialises the address instead. Placing it after every other slot
/// keeps the ordinary slots (parameters, spills, temporaries) inside the
/// window, which is what makes their displacements encodable when no second
/// anchor exists. Alignment is honoured exactly as `assign_slot` does
/// elsewhere, and the returned total space covers the objects.
pub(super) fn place_giant_allocas_late(
    state: &mut crate::backend::state::CodegenState,
    deferred: &mut Vec<(u32, i64, i64)>,
    assign_slot: &impl Fn(i64, i64, i64) -> (i64, i64),
    mut total_space: i64,
) -> i64 {
    for (dest_id, size, align) in deferred.drain(..) {
        let (slot, new_space) = assign_slot(total_space, size, align);
        state.value_locations.insert(dest_id, StackSlot(slot));
        total_space = new_space;
    }
    total_space
}

#[cfg(test)]
mod scalar_lane_slot_tests {
    use super::*;
    use crate::common::types::{self, AddressSpace};
    use crate::ir::reexports::{BasicBlock, BlockId, IntrinsicOp};

    struct TargetGuard(usize, bool);
    impl Drop for TargetGuard {
        fn drop(&mut self) {
            types::set_target_ptr_size(self.0);
            types::set_target_small_slots(self.1);
        }
    }

    #[test]
    fn scalar_lane_slots_are_width_partitioned_even_without_fp_homes() {
        let _restore = TargetGuard(types::target_ptr_size(), types::target_small_slots());
        types::set_target_ptr_size(8);
        types::set_target_small_slots(true);
        let mut f = IrFunction::new("lane_slots".into(), IrType::Void, vec![], false);
        let mut ins = vec![Instruction::Copy {
            dest: Value(99),
            src: Operand::Const(IrConst::I64(4096)),
        }];
        let ops = [
            (
                IntrinsicOp::VecZeroF32x4,
                IntrinsicOp::VecExtractLaneF32x4,
                IrType::F32,
            ),
            (
                IntrinsicOp::VecZeroF32x8,
                IntrinsicOp::VecExtractLaneF32x8,
                IrType::F32,
            ),
            (
                IntrinsicOp::VecZeroF64x2,
                IntrinsicOp::VecExtractLaneF64x2,
                IrType::F64,
            ),
            (
                IntrinsicOp::VecZeroF64x4,
                IntrinsicOp::VecExtractLaneF64x4,
                IrType::F64,
            ),
        ];
        for (i, (zero, _, _)) in ops.iter().enumerate() {
            ins.push(Instruction::Intrinsic {
                dest: Some(Value(100 + i as u32)),
                op: zero.clone(),
                dest_ptr: None,
                args: vec![],
            });
        }
        for (i, (_, extract, _)) in ops.iter().enumerate() {
            ins.push(Instruction::Intrinsic {
                dest: Some(Value(i as u32)),
                op: extract.clone(),
                dest_ptr: None,
                args: vec![
                    Operand::Value(Value(100 + i as u32)),
                    Operand::Const(IrConst::I32(1)),
                ],
            });
        }
        // All four results overlap in liveness. No adjacent-use deferral can
        // replace their slots; each store also supplies an independent width.
        for (i, (_, _, ty)) in ops.iter().enumerate() {
            ins.push(Instruction::Store {
                ptr: Value(99),
                val: Operand::Value(Value(i as u32)),
                ty: *ty,
                volatile: true,
                seg_override: AddressSpace::Default,
            });
        }
        f.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: ins,
            terminator: Terminator::Return(None),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        });
        f.next_value_id = 104;
        // The lanes of this test live in slots: the configuration of the
        // kill switch (no register assignment is handed to the layout below).
        let mut state = crate::backend::state::CodegenState::new_with_ra_config(
            std::sync::Arc::new(crate::backend::regalloc::RaConfig {
                no_fp_extract_homes: true,
                ..Default::default()
            }),
        );
        assert!(state.ra_config.no_fp_extract_homes);
        let total = super::super::calculate_stack_space_common(
            &mut state,
            &f,
            0,
            |space, size, align| {
                // align=0 means natural alignment in the allocator API.
                let align = if align == 0 { size.min(8) } else { align };
                let start = (space + align - 1) & -align;
                (start, start + size)
            },
            &FxHashMap::default(),
            &[],
            None,
        );
        let mut spans = Vec::new();
        for (i, (_, _, ty)) in ops.iter().enumerate() {
            assert_eq!(state.small_slot_values.contains(&(i as u32)), i < 2);
            let start = state.value_locations[&(i as u32)].0 as usize;
            spans.push((start, start + ty.size()));
        }
        for i in 0..4 {
            for j in i + 1..4 {
                assert!(
                    spans[i].1 <= spans[j].0 || spans[j].1 <= spans[i].0,
                    "overlapping live scalar lanes"
                );
            }
        }
        assert_eq!(
            spans[0].0.abs_diff(spans[1].0),
            4,
            "exercise an actual adjacent four-byte boundary"
        );
        let patterns: [u64; 4] = [
            0x80000000,
            0x3fa00000,
            0x400921fb54442d18,
            0xbff0000000000000,
        ];
        let mut memory = vec![0xa5; total as usize];
        for (i, (lo, hi)) in spans.iter().copied().enumerate() {
            memory[lo..hi].copy_from_slice(&patterns[i].to_le_bytes()[..hi - lo]);
        }
        for (i, (lo, hi)) in spans.iter().copied().enumerate() {
            assert_eq!(&memory[lo..hi], &patterns[i].to_le_bytes()[..hi - lo]);
        }
    }
}

#[cfg(test)]
mod vector_param_home_tests {
    use super::*;
    use crate::backend::state::CodegenState;
    use crate::common::types::EightbyteClass::{Sse, SseUp};
    use crate::ir::reexports::{BasicBlock, BlockId, CallInfo, IntrinsicOp, IrParam};

    fn vector_param(bytes: usize) -> IrParam {
        IrParam {
            ty: IrType::Ptr,
            noalias: false,
            struct_size: Some(bytes),
            struct_align: Some(16),
            param_align: None,
            struct_eightbyte_classes: if bytes == 16 {
                vec![Sse, SseUp]
            } else {
                vec![Sse, SseUp, SseUp, SseUp]
            },
            is_f128_sse: false,
            fp_agg_class: None,
        }
    }

    fn int_param() -> IrParam {
        IrParam {
            ty: IrType::I32,
            noalias: false,
            struct_size: None,
            struct_align: None,
            param_align: None,
            struct_eightbyte_classes: Vec::new(),
            is_f128_sse: false,
            fp_agg_class: None,
        }
    }

    fn object(dest: u32, size: usize, align: usize) -> Instruction {
        Instruction::Alloca {
            dest: Value(dest),
            ty: IrType::Ptr,
            size,
            align,
            volatile: false,
            semantic_volatile: false,
        }
    }

    fn load(dest: u32, object: u32) -> Instruction {
        Instruction::Intrinsic {
            dest: Some(Value(dest)),
            op: IntrinsicOp::VecLoadF32x4,
            dest_ptr: None,
            args: vec![
                Operand::Value(Value(object)),
                Operand::Const(IrConst::I64(0)),
            ],
        }
    }

    fn load_256(dest: u32, object: u32) -> Instruction {
        Instruction::Intrinsic {
            dest: Some(Value(dest)),
            op: IntrinsicOp::VecLoadF32x8,
            dest_ptr: None,
            args: vec![
                Operand::Value(Value(object)),
                Operand::Const(IrConst::I64(0)),
            ],
        }
    }

    fn add(dest: u32, a: u32, b: u32) -> Instruction {
        Instruction::Intrinsic {
            dest: Some(Value(dest)),
            op: IntrinsicOp::VecAddF32x4,
            dest_ptr: None,
            args: vec![Operand::Value(Value(a)), Operand::Value(Value(b))],
        }
    }

    fn call() -> Instruction {
        Instruction::Call {
            func: "sink".to_string(),
            info: CallInfo {
                return_type: IrType::Void,
                ..Default::default()
            },
        }
    }

    fn copy(dest: u32, src: u32) -> Instruction {
        Instruction::Copy {
            dest: Value(dest),
            src: Operand::Value(Value(src)),
        }
    }

    fn block(label: u32, instructions: Vec<Instruction>, terminator: Terminator) -> BasicBlock {
        BasicBlock {
            label: BlockId(label),
            instructions,
            terminator,
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        }
    }

    fn function(params: Vec<IrParam>, objects: &[u32], blocks: Vec<BasicBlock>) -> IrFunction {
        let mut f = IrFunction::new("vector_params".into(), IrType::Void, params, false);
        f.param_alloca_values = objects.iter().map(|&id| Value(id)).collect();
        f.blocks = blocks;
        f.next_value_id = 100;
        f
    }

    /// `f4 keep(f4 a, f4 b) { sink(); return a + b; }` after `vec_ssa`.
    fn keep() -> IrFunction {
        function(
            vec![vector_param(16), vector_param(16)],
            &[0, 1],
            vec![block(
                0,
                vec![
                    object(0, 16, 16),
                    object(1, 16, 16),
                    load(10, 0),
                    load(11, 1),
                    call(),
                    add(5, 10, 11),
                ],
                Terminator::Return(Some(Operand::Value(Value(5)))),
            )],
        )
    }

    /// `f4 web(f4 a, int n) { sink(); f4 s = a; do { s += s; sink(); }
    /// while (n); return s; }`: the parameter is copied into the
    /// accumulator's web after a call.
    fn web() -> IrFunction {
        function(
            vec![vector_param(16), int_param()],
            &[0, 1],
            vec![
                block(
                    0,
                    vec![
                        object(0, 16, 16),
                        Instruction::Alloca {
                            dest: Value(1),
                            ty: IrType::I32,
                            size: 4,
                            align: 0,
                            volatile: false,
                            semantic_volatile: false,
                        },
                        Instruction::ParamRef {
                            dest: Value(2),
                            param_idx: 1,
                            ty: IrType::I32,
                        },
                        load(23, 0),
                        call(),
                        copy(21, 23),
                    ],
                    Terminator::Branch(BlockId(1)),
                ),
                block(
                    1,
                    vec![add(15, 21, 21), call(), copy(21, 15)],
                    Terminator::CondBranch {
                        cond: Operand::Value(Value(2)),
                        true_label: BlockId(1),
                        false_label: BlockId(2),
                    },
                ),
                block(
                    2,
                    vec![],
                    Terminator::Return(Some(Operand::Value(Value(21)))),
                ),
            ],
        )
    }

    /// Frame slots that grow down from a 16-aligned base, as with `%rbp`.
    fn assign(space: i64, size: i64, align: i64) -> (i64, i64) {
        let align = if align > 0 { align.max(8) } else { 8 };
        let end = (space + ((size + 7) & !7) + align - 1) / align * align;
        (-end, end)
    }

    fn layout(func: &IrFunction, reg_assigned: &FxHashMap<u32, PhysReg>) -> (CodegenState, i64) {
        let mut state = CodegenState::new_with_ra_config(std::sync::Arc::new(
            crate::backend::regalloc::RaConfig::default(),
        ));
        let total = super::super::calculate_stack_space_common(
            &mut state,
            func,
            0,
            assign,
            reg_assigned,
            &[],
            None,
        );
        (state, total)
    }

    fn slot(state: &CodegenState, value: u32) -> i64 {
        state
            .value_locations
            .get(&value)
            .unwrap_or_else(|| panic!("value {value} has no slot"))
            .0
    }

    /// The contract the emitter relies on: a load that emits nothing reads
    /// the slot the prologue wrote.
    fn assert_shared_loads_sit_on_their_objects(state: &CodegenState, func: &IrFunction) {
        let loads = crate::backend::stack_layout::x86_vector_param_loads(func);
        for (index, load) in loads.into_iter().enumerate() {
            let Some((value, _)) = load else { continue };
            if state.vec_param_slot_shared.contains(&value.0) {
                assert_eq!(
                    slot(state, value.0),
                    slot(state, func.param_alloca_values[index].0),
                    "the load of parameter {index} emits nothing but is not where the \
                     prologue stores the argument"
                );
            }
        }
    }

    #[test]
    fn prefix_scan_widening_parameter_loads_must_not_be_elided_as_bit_copies() {
        // Matching result width is NOT enough: the input bytes need extension
        // or high-half zero filling. Neither the prologue nor a shared slot
        // performs that conversion on behalf of the intrinsic.
        use crate::ir::intrinsics::IntrinsicOp as O;
        for op in [
            O::VecLoadI32x4Pair,
            O::VecLoadWidenU8ToI32x4,
            O::VecLoadWidenU16ToI32x4,
            O::VecLoadWidenI16ToI32x4,
            O::VecLoadWidenI32ToI64x2,
        ] {
            let mut f = keep();
            if let Instruction::Intrinsic {
                op: load_op, args, ..
            } = &mut f.blocks[0].instructions[2]
            {
                *load_op = op;
                if op == O::VecLoadWidenU8ToI32x4 {
                    args.extend([
                        Operand::Const(IrConst::I64(0)),
                        Operand::Const(IrConst::I64(0xe4)),
                        Operand::Const(IrConst::I64(4)),
                    ]);
                }
            } else {
                panic!("expected load fixture");
            }
            let loads = crate::backend::stack_layout::x86_vector_param_loads(&f);
            assert!(
                loads[0].is_none(),
                "{op:?} was classified as a bit-preserving parameter capture"
            );
            let (state, _) = layout(&f, &FxHashMap::default());
            assert!(
                !state.vec_param_slot_shared.contains(&10),
                "{op:?}: elided conversion"
            );
        }
    }

    #[test]
    fn a_parameter_that_is_live_across_a_call_lives_in_its_object() {
        let func = keep();
        let (state, total) = layout(&func, &FxHashMap::default());
        let mut shared: Vec<u32> = state.vec_param_slot_shared.iter().copied().collect();
        shared.sort_unstable();
        assert_eq!(shared, [10, 11]);
        assert_shared_loads_sit_on_their_objects(&state, &func);
        assert_ne!(slot(&state, 10), slot(&state, 11));
        // Two parameters and the sum: three 16-byte slots, not five.
        assert_eq!(total, 48);
        for value in [10, 11] {
            assert_eq!(
                slot(&state, value).rem_euclid(16),
                0,
                "a vector home is 16-aligned"
            );
        }
    }

    #[test]
    fn a_parameter_copied_into_a_web_is_stored_where_the_web_lives() {
        let func = web();
        let (state, _) = layout(&func, &FxHashMap::default());
        assert!(state.vec_param_slot_shared.contains(&23));
        assert_shared_loads_sit_on_their_objects(&state, &func);
        // The web is one slot, and the object is on it: the prologue's
        // capture is the accumulator's first value.
        assert_eq!(slot(&state, 23), slot(&state, 21));
        assert_eq!(slot(&state, 0), slot(&state, 21));
    }

    #[test]
    fn a_256_bit_parameter_is_placed_the_same_way() {
        let func = function(
            vec![vector_param(32)],
            &[0],
            vec![block(
                0,
                vec![
                    object(0, 32, 0),
                    load_256(10, 0),
                    call(),
                    Instruction::Intrinsic {
                        dest: Some(Value(5)),
                        op: IntrinsicOp::VecAddF32x8,
                        dest_ptr: None,
                        args: vec![Operand::Value(Value(10)), Operand::Value(Value(10))],
                    },
                ],
                Terminator::Return(Some(Operand::Value(Value(5)))),
            )],
        );
        let (state, _) = layout(&func, &FxHashMap::default());
        assert!(state.vec_param_slot_shared.contains(&10));
        assert_shared_loads_sit_on_their_objects(&state, &func);
    }

    #[test]
    fn a_parameter_with_a_register_home_is_no_candidate() {
        let func = keep();
        let mut reg_assigned: FxHashMap<u32, PhysReg> = FxHashMap::default();
        reg_assigned.insert(10, PhysReg(22));
        let (state, _) = layout(&func, &reg_assigned);
        assert!(!state.vec_param_slot_shared.contains(&10));
        assert!(!state.value_locations.contains_key(&10));
        assert!(state.vec_param_slot_shared.contains(&11));
        assert_shared_loads_sit_on_their_objects(&state, &func);
    }

    #[test]
    fn an_over_aligned_object_keeps_a_slot_of_its_own() {
        let mut func = keep();
        func.blocks[0].instructions[0] = object(0, 16, 64);
        let (state, _) = layout(&func, &FxHashMap::default());
        assert!(!state.vec_param_slot_shared.contains(&10));
        assert_ne!(slot(&state, 0), slot(&state, 10));
        assert!(state.vec_param_slot_shared.contains(&11));
    }

    #[test]
    fn an_object_that_is_read_twice_keeps_a_slot_of_its_own() {
        let mut func = keep();
        func.blocks[0].instructions.push(load(12, 0));
        func.blocks[0].instructions.push(add(13, 12, 5));
        func.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(13))));
        let (state, _) = layout(&func, &FxHashMap::default());
        assert!(state.vec_param_slot_shared.is_empty());
        assert_ne!(slot(&state, 0), slot(&state, 10));
    }

    #[test]
    fn an_unused_load_is_no_candidate() {
        let mut func = keep();
        func.blocks[0].instructions[5] = add(5, 11, 11);
        let (state, _) = layout(&func, &FxHashMap::default());
        assert!(!state.vec_param_slot_shared.contains(&10));
        assert!(state.vec_param_slot_shared.contains(&11));
    }

    fn candidates(func: &IrFunction) -> Vec<VectorParamHome> {
        let mut state = CodegenState::new_with_ra_config(std::sync::Arc::new(
            crate::backend::regalloc::RaConfig::default(),
        ));
        // The context the layout builds, without the layout.
        let ctx = super::super::build_layout_context(
            func,
            func.blocks.len() >= 2,
            &FxHashMap::default(),
            &[],
            &state.register_homed_allocas,
            &state.ra_accumulator_values,
            &None,
            &state.ra_config,
        );
        state.alloca_values.clear();
        vector_param_homes(&state, func, &ctx, &FxHashMap::default())
    }

    #[test]
    fn the_candidates_name_value_object_size_and_alignment() {
        assert_eq!(
            candidates(&keep()),
            [
                VectorParamHome {
                    value: 10,
                    object: 0,
                    object_size: 16,
                    object_align: 16,
                },
                VectorParamHome {
                    value: 11,
                    object: 1,
                    object_size: 16,
                    object_align: 16,
                },
            ]
        );
    }

    /// No pass builds an entry block that is branched to, and the rule does
    /// not depend on that: the load would then run again and again emit
    /// nothing, with whatever the home holds by then.
    #[test]
    fn an_entry_block_that_runs_again_has_no_candidates() {
        let mut func = web();
        func.blocks[1].terminator = Terminator::CondBranch {
            cond: Operand::Value(Value(2)),
            true_label: BlockId(0),
            false_label: BlockId(2),
        };
        assert!(candidates(&func).is_empty());
        assert_eq!(candidates(&web()).len(), 1);
    }

    #[test]
    fn only_x86_64_has_candidates() {
        struct Restore(u16);
        impl Drop for Restore {
            fn drop(&mut self) {
                crate::common::types::set_target_elf_machine(self.0);
            }
        }
        let _restore = Restore(crate::common::types::target_elf_machine());
        for machine in [3, 183, 243] {
            crate::common::types::set_target_elf_machine(machine);
            assert!(candidates(&keep()).is_empty(), "machine {machine}");
        }
        crate::common::types::set_target_elf_machine(62);
        assert_eq!(candidates(&keep()).len(), 2);
    }

    fn param(value: u32, object: u32) -> VectorParamHome {
        VectorParamHome {
            value,
            object,
            object_size: 16,
            object_align: 16,
        }
    }

    fn state_with(slots: &[(u32, i64)], objects: &[u32]) -> CodegenState {
        let mut state = CodegenState::new_with_ra_config(std::sync::Arc::new(
            crate::backend::regalloc::RaConfig::default(),
        ));
        for &(value, at) in slots {
            state.value_locations.insert(value, StackSlot(at));
        }
        state.alloca_values.extend(objects.iter().copied());
        state
    }

    #[test]
    fn settling_puts_the_object_on_the_value_and_takes_no_space() {
        let mut state = state_with(&[(10, -32), (11, -48)], &[0, 1]);
        let total =
            settle_vector_param_homes(&mut state, &[param(10, 0), param(11, 1)], &assign, 48);
        assert_eq!(total, 48);
        assert_eq!(slot(&state, 0), -32);
        assert_eq!(slot(&state, 1), -48);
        assert!(state.vec_param_slot_shared.contains(&10));
        assert!(state.vec_param_slot_shared.contains(&11));
    }

    #[test]
    fn a_value_without_a_slot_leaves_an_ordinary_load_from_a_new_slot() {
        let mut state = state_with(&[], &[0]);
        let total = settle_vector_param_homes(&mut state, &[param(10, 0)], &assign, 40);
        assert!(state.vec_param_slot_shared.is_empty());
        assert_eq!(slot(&state, 0), -64);
        assert_eq!(total, 64);
    }

    #[test]
    fn two_parameters_never_share_one_home() {
        let mut state = state_with(&[(10, -32), (11, -32)], &[0, 1]);
        let total =
            settle_vector_param_homes(&mut state, &[param(10, 0), param(11, 1)], &assign, 32);
        assert!(state.vec_param_slot_shared.contains(&10));
        assert!(!state.vec_param_slot_shared.contains(&11));
        assert_eq!(slot(&state, 0), -32);
        assert_eq!(slot(&state, 1), -48);
        assert_eq!(total, 48);
    }

    #[test]
    fn an_object_never_moves_onto_another_object() {
        // Value 10 sits in the slot of object 7, which is no parameter of
        // the list.
        let mut state = state_with(&[(10, -32), (7, -32)], &[0, 7]);
        let total = settle_vector_param_homes(&mut state, &[param(10, 0)], &assign, 32);
        assert!(state.vec_param_slot_shared.is_empty());
        assert_eq!(slot(&state, 0), -48);
        assert_eq!(total, 48);
    }

    #[test]
    fn the_hidden_return_buffer_is_wanted_only_by_a_reader_of_its_pointer() {
        // Parameter 0 is the hidden pointer: an object nobody placed and no
        // `ParamRef`.
        let value_return = function(
            vec![int_param(), vector_param(32)],
            &[0, 1],
            vec![block(
                0,
                vec![object(1, 32, 0), load_256(10, 1)],
                Terminator::Return(Some(Operand::Value(Value(10)))),
            )],
        );
        let state = state_with(&[(1, -32)], &[1]);
        assert!(!state.hidden_return_pointer_is_read(&value_return));

        // Its object has a slot: the prologue writes the buffer's address
        // there.
        let homed = state_with(&[(0, -8)], &[0]);
        assert!(homed.hidden_return_pointer_is_read(&value_return));

        // A `ParamRef` of it computes the address.
        let mut read = value_return;
        read.blocks[0].instructions.push(Instruction::ParamRef {
            dest: Value(3),
            param_idx: 0,
            ty: IrType::Ptr,
        });
        assert!(state.hidden_return_pointer_is_read(&read));
    }
}

#[cfg(test)]
mod wide_value_tests {
    use super::*;
    use crate::backend::state::CodegenState;
    use crate::common::types::{self, AddressSpace};
    use crate::ir::reexports::{BasicBlock, BlockId, IrBinOp, IrCmpOp};

    struct TargetGuard(usize, bool);
    impl Drop for TargetGuard {
        fn drop(&mut self) {
            types::set_target_ptr_size(self.0);
            types::set_target_small_slots(self.1);
        }
    }

    fn block(instructions: Vec<Instruction>) -> BasicBlock {
        BasicBlock {
            label: BlockId(0),
            instructions,
            terminator: Terminator::Return(None),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        }
    }

    fn load(dest: u32, ptr: u32, ty: IrType) -> Instruction {
        Instruction::Load {
            dest: Value(dest),
            ptr: Value(ptr),
            ty,
            seg_override: AddressSpace::Default,
            volatile: false,
        }
    }

    fn state() -> CodegenState {
        CodegenState::new_with_ra_config(std::sync::Arc::new(
            crate::backend::regalloc::RaConfig::default(),
        ))
    }

    /// `c = (u8)(u64)(a < b)` with the comparison feeding a wide select and
    /// the truncation: the use-context marks would type the boolean as a
    /// pair, the producer's own type (`Cmp` -> I8) says otherwise.
    #[test]
    fn a_comparison_is_never_a_pair_whatever_a_cast_claims() {
        let _restore = TargetGuard(types::target_ptr_size(), types::target_small_slots());
        types::set_target_ptr_size(4);
        types::set_target_small_slots(true);

        let mut f = IrFunction::new("f0".into(), IrType::Void, Vec::new(), false);
        f.blocks = vec![block(vec![
            load(1, 100, IrType::U64),
            load(2, 101, IrType::U64),
            Instruction::Cmp {
                dest: Value(3),
                op: IrCmpOp::Ult,
                lhs: Operand::Value(Value(1)),
                rhs: Operand::Value(Value(2)),
                ty: IrType::U64,
            },
            Instruction::Select {
                dest: Value(4),
                cond: Operand::Value(Value(3)),
                true_val: Operand::Const(IrConst::I64(-1)),
                false_val: Operand::Const(IrConst::I64(0)),
                ty: IrType::U64,
            },
            Instruction::Cast {
                dest: Value(5),
                src: Operand::Value(Value(3)),
                from_ty: IrType::U64,
                to_ty: IrType::U8,
            },
            Instruction::Copy {
                dest: Value(6),
                src: Operand::Value(Value(3)),
            },
            Instruction::Store {
                val: Operand::Value(Value(6)),
                ptr: Value(102),
                ty: IrType::U64,
                seg_override: AddressSpace::Default,
                volatile: false,
            },
        ])];
        f.next_value_id = 200;

        let mut st = state();
        propagate_wide_values(&mut st, &f, &FxHashMap::default());
        // The boolean and its copy stay single-register values.
        assert!(!st.wide_values.contains(&3));
        assert!(!st.wide_values.contains(&5));
        assert!(!st.wide_values.contains(&6));
        // The genuinely wide values keep the mark.
        assert!(st.wide_values.contains(&1));
        assert!(st.wide_values.contains(&2));
        assert!(st.wide_values.contains(&4));
    }

    /// A copy of a wide value is wide; the reverse edge must not survive a
    /// later prune of the narrow producer either.
    #[test]
    fn wide_status_survives_copies_of_wide_values() {
        let _restore = TargetGuard(types::target_ptr_size(), types::target_small_slots());
        types::set_target_ptr_size(4);
        types::set_target_small_slots(true);

        let mut f = IrFunction::new("f1".into(), IrType::Void, Vec::new(), false);
        f.blocks = vec![block(vec![
            load(1, 100, IrType::U64),
            Instruction::Copy {
                dest: Value(2),
                src: Operand::Value(Value(1)),
            },
            Instruction::Copy {
                dest: Value(3),
                src: Operand::Value(Value(2)),
            },
            Instruction::BinOp {
                dest: Value(4),
                op: IrBinOp::Add,
                lhs: Operand::Value(Value(3)),
                rhs: Operand::Const(IrConst::I64(1)),
                ty: IrType::U64,
            },
        ])];
        f.next_value_id = 200;

        let mut st = state();
        propagate_wide_values(&mut st, &f, &FxHashMap::default());
        for id in [1, 2, 3, 4] {
            assert!(st.wide_values.contains(&id), "value {id}");
        }
    }

    /// A phi-eliminated web that copies from a boolean on one edge and a real
    /// 64-bit value on the other stays a pair: one wide source is enough.
    #[test]
    fn a_mixed_copy_web_keeps_the_pair() {
        let _restore = TargetGuard(types::target_ptr_size(), types::target_small_slots());
        types::set_target_ptr_size(4);
        types::set_target_small_slots(true);

        let mut f = IrFunction::new("f3".into(), IrType::Void, Vec::new(), false);
        f.blocks = vec![block(vec![
            load(1, 100, IrType::U64),
            load(2, 101, IrType::U64),
            Instruction::Cmp {
                dest: Value(3),
                op: IrCmpOp::Ult,
                lhs: Operand::Value(Value(1)),
                rhs: Operand::Value(Value(2)),
                ty: IrType::U64,
            },
            Instruction::Copy {
                dest: Value(4),
                src: Operand::Value(Value(3)),
            },
            Instruction::Copy {
                dest: Value(4),
                src: Operand::Value(Value(1)),
            },
            Instruction::Store {
                val: Operand::Value(Value(4)),
                ptr: Value(102),
                ty: IrType::U64,
                seg_override: AddressSpace::Default,
                volatile: false,
            },
        ])];
        f.next_value_id = 200;

        let mut st = state();
        propagate_wide_values(&mut st, &f, &FxHashMap::default());
        assert!(!st.wide_values.contains(&3));
        assert!(st.wide_values.contains(&4));
    }

    /// The evidence reaches through a chain of copies.
    #[test]
    fn narrow_evidence_reaches_through_a_copy_chain() {
        let _restore = TargetGuard(types::target_ptr_size(), types::target_small_slots());
        types::set_target_ptr_size(4);
        types::set_target_small_slots(true);

        let mut f = IrFunction::new("f4".into(), IrType::Void, Vec::new(), false);
        f.blocks = vec![block(vec![
            load(1, 100, IrType::U64),
            load(2, 101, IrType::U64),
            Instruction::Cmp {
                dest: Value(3),
                op: IrCmpOp::Ult,
                lhs: Operand::Value(Value(1)),
                rhs: Operand::Value(Value(2)),
                ty: IrType::U64,
            },
            Instruction::Copy {
                dest: Value(4),
                src: Operand::Value(Value(3)),
            },
            Instruction::Copy {
                dest: Value(5),
                src: Operand::Value(Value(4)),
            },
            Instruction::Cast {
                dest: Value(6),
                src: Operand::Value(Value(5)),
                from_ty: IrType::U64,
                to_ty: IrType::U8,
            },
        ])];
        f.next_value_id = 200;

        let mut st = state();
        propagate_wide_values(&mut st, &f, &FxHashMap::default());
        for id in [3, 4, 5] {
            assert!(!st.wide_values.contains(&id), "value {id}");
        }
        assert!(!st.wide_values.contains(&6));
    }

    #[test]
    fn a_constant_edge_does_not_prove_a_copy_web_narrow() {
        let _restore = TargetGuard(types::target_ptr_size(), types::target_small_slots());
        types::set_target_ptr_size(4);
        let mut f = IrFunction::new("constant_edge".into(), IrType::U64, vec![], false);
        f.blocks = vec![block(vec![
            load(1, 100, IrType::U32),
            Instruction::Copy {
                dest: Value(2),
                src: Operand::Value(Value(1)),
            },
            Instruction::Copy {
                dest: Value(2),
                src: Operand::Const(IrConst::I64(1i64 << 40)),
            },
        ])];
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(2))));
        let mut st = state();
        propagate_wide_values(&mut st, &f, &FxHashMap::default());
        assert!(!st.wide_values.contains(&1));
        assert!(
            st.wide_values.contains(&2),
            "the constant's high half must survive"
        );
    }

    #[test]
    fn a_narrow_definition_cannot_hide_a_wide_copy_definition() {
        let _restore = TargetGuard(types::target_ptr_size(), types::target_small_slots());
        types::set_target_ptr_size(4);
        let mut f = IrFunction::new("multiple_defs".into(), IrType::U64, vec![], false);
        f.blocks = vec![block(vec![
            load(1, 100, IrType::U32),
            load(2, 101, IrType::U64),
            Instruction::Copy {
                dest: Value(1),
                src: Operand::Value(Value(2)),
            },
        ])];
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(1))));
        let mut st = state();
        propagate_wide_values(&mut st, &f, &FxHashMap::default());
        assert!(st.wide_values.contains(&1));
        assert!(st.wide_values.contains(&2));
    }

    #[test]
    fn long_reversed_copy_chains_and_alias_cycles_reach_a_true_fixpoint() {
        let _restore = TargetGuard(types::target_ptr_size(), types::target_small_slots());
        types::set_target_ptr_size(4);
        for reversed in [false, true] {
            let mut copies: Vec<_> = (1..=320)
                .map(|id| Instruction::Copy {
                    dest: Value(id),
                    src: Operand::Value(Value(id - 1)),
                })
                .collect();
            if reversed {
                copies.reverse();
            }
            copies.push(load(0, 1000, IrType::U64));
            let mut f = IrFunction::new("long_web".into(), IrType::Void, vec![], false);
            f.blocks = vec![block(copies)];
            // The alias-only tail closes back onto the Copy chain.
            let mut aliases: FxHashMap<_, _> = (321..=640).map(|id| (id, id - 1)).collect();
            aliases.insert(320, 640);
            let mut st = state();
            propagate_wide_values(&mut st, &f, &aliases);
            for id in 0..=640 {
                assert!(st.wide_values.contains(&id), "reversed={reversed}, v{id}");
            }
        }
    }

    /// 64-bit targets never mark anything.
    #[test]
    fn sixty_four_bit_targets_mark_nothing() {
        let _restore = TargetGuard(types::target_ptr_size(), types::target_small_slots());
        types::set_target_ptr_size(8);
        types::set_target_small_slots(true);

        let mut f = IrFunction::new("f2".into(), IrType::Void, Vec::new(), false);
        f.blocks = vec![block(vec![load(1, 100, IrType::U64)])];
        f.next_value_id = 200;

        let mut st = state();
        propagate_wide_values(&mut st, &f, &FxHashMap::default());
        assert!(st.wide_values.is_empty());
    }
}
