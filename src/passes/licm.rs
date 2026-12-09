//! Loop-Invariant Code Motion (LICM) pass.
//!
//! Identifies natural loops in the CFG and hoists loop-invariant instructions
//! to preheader blocks that execute before the loop. An instruction is
//! loop-invariant if all of its operands are either:
//! - Constants
//! - Defined outside the loop
//! - Defined by other loop-invariant instructions
//!
//! This is particularly important for:
//! - Array index computations (i * n) in inner loops
//! - Address calculations that depend on outer loop variables
//! - Casts and extensions of loop-invariant values
//!
//! The pass requires loops to have a single-entry preheader block. Loops with
//! multiple outside predecessors are skipped (a future improvement could create
//! dedicated preheader blocks for these cases).
//!
//! Safety: Pure (side-effect-free) instructions are always hoisted. Loads are
//! hoisted only when we can prove the memory location is not modified inside
//! the loop:
//! - Loads from allocas that are NOT address-taken and have no stores in the loop
//! - Loads from GlobalAddr pointers when the loop has no function calls and no
//!   stores to any GlobalAddr target (since calls and stores to unknown pointers
//!   could potentially modify any global variable)
//!
//! Address-taken allocas (used in GEP, passed to calls, etc.) are never hoisted
//! because stores through derived pointers may not be tracked in `stored_allocas`.

use super::{
    alias,
    loop_analysis::{self, NaturalLoop},
};
use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::ir::analysis;
use crate::ir::intrinsics::IntrinsicOp;
use crate::ir::reexports::{Instruction, IrConst, IrFunction, Operand, Terminator, Value};

/// Run LICM using pre-computed CFG analysis (avoids redundant analysis when
/// called from a pipeline that shares analysis across GVN, LICM, IVSR).
pub(crate) fn licm_with_analysis(
    func: &mut IrFunction,
    cfg: &analysis::CfgAnalysis,
    safe_globals: &SpeculationSafeGlobals,
) -> usize {
    if super::fp_environment_blocks_reordering(func) {
        return 0;
    }
    if cfg.num_blocks < 2 {
        return 0;
    }

    // Find natural loops
    let loops =
        loop_analysis::find_natural_loops(cfg.num_blocks, &cfg.preds, &cfg.succs, &cfg.idom);
    if loops.is_empty() {
        return 0;
    }

    // Merge natural loops that share the same header block.
    let loops = loop_analysis::merge_loops_by_header(loops);

    // Pre-compute function-level alloca analysis for load hoisting.
    let alloca_info = analyze_allocas(func);

    let mut total_hoisted = 0;

    // One numbering of the dominator tree serves every loop of this function:
    // each candidate asks several dominance questions, and a chain walk per
    // question is O(depth) on the long branch chains that generated code has.
    let dom = analysis::DomTree::new(&cfg.idom);

    // Process loops from innermost to outermost (smaller loops first).
    let mut sorted_loops = loops;
    sorted_loops.sort_by_key(|l| l.body.len());

    for natural_loop in &sorted_loops {
        total_hoisted += hoist_loop_invariants_with(
            func,
            natural_loop,
            &cfg.preds,
            &dom,
            &alloca_info,
            safe_globals,
        );
    }

    total_hoisted
}

/// Check if an instruction is safe to hoist (pure, no side effects, not a phi).
/// Division and remainder can trap with SIGFPE on divide-by-zero, so they must
/// not be speculatively hoisted past a guard condition: they are not
/// hoistable in this sense, and `hoist_loop_invariants_with` moves one only
/// where its execution is certain (see its trapping-`BinOp` rule).
fn is_hoistable(inst: &Instruction) -> bool {
    matches!(
        inst,
        Instruction::BinOp { op, .. } if !op.can_trap()
    ) || matches!(
        inst,
        Instruction::UnaryOp { .. }
            | Instruction::Cmp { .. }
            | Instruction::Cast { .. }
            | Instruction::GetElementPtr { .. }
            | Instruction::Copy { .. }
            | Instruction::GlobalAddr { .. }
            | Instruction::Select { .. }
    ) || matches!(
        inst,
        // A fixed-size alloca is a static frame-slot DECLARATION, not an
        // allocation that executes: `calculate_stack_space_common` walks
        // every block of the function when it lays out the frame, so the
        // slot exists (at the same address) wherever the instruction
        // sits, and re-"executing" it each iteration is already a no-op.
        // It has no operands, cannot trap and touches no memory, so it is
        // trivially loop-invariant.  Hoisting it matters because the
        // vector-intrinsic lowering places the result slot of an __m128i
        // temporary next to its use: without this arm the `dest_ptr`
        // invariance requirement (added together with it) would strand
        // `Setzero128`-style result materializations in the loop — the
        // conservative-but-slower half of the fix for the simd_crc_adler
        // dominance violations.  With it, the slot hoists first and the
        // intrinsic follows through the ordinary fixpoint, reproducing
        // the previous (desirable) codegen with valid SSA.  Slot
        // coalescing only ever sees a WIDER apparent lifetime from the
        // motion — never two aliased live ranges — but losing merges is
        // a real cost (struct_copy regressed 94 -> 220 instructions when
        // every loop alloca hoisted), so `hoist_loop_invariants_with`
        // additionally gates alloca motion on profitability: only result
        // slots of hoist-candidate intrinsics move (see
        // `intrinsic_slot_allocas`).  `DynAlloca` (runtime stack growth,
        // has a size operand) stays non-hoistable.
        Instruction::Alloca { .. }
    ) || matches!(
        inst,
        // `is_pure` means SIDE-EFFECT-FREE (DCE-eligible) — it does NOT
        // mean the result depends only on its operands. The `VecLoad*`
        // families are pure in the first sense yet READ MEMORY: hoisting
        // one out of a loop that writes the loaded bytes replays the
        // step-0 value forever (nbody: the BB-SLP position-update loads
        // left the step loop; the energy computed from frozen positions).
        // Only intrinsics that neither read nor write memory may take
        // the generic pure-hoist path; loads go through the dedicated
        // load-hoisting analysis, which models stores.
        Instruction::Intrinsic { op, .. }
            if op.is_pure() && !op.may_read_memory() && !op.writes_memory_via_args()
    )
}

/// Information about allocas in a function, used for load hoisting analysis.
struct AllocaAnalysis {
    /// Set of value IDs that are alloca destinations.
    alloca_values: FxHashSet<u32>,
    /// Set of alloca value IDs that are "address-taken" — used by anything
    /// other than direct Load/Store (e.g., passed to a call, used in GEP
    /// as a non-base, stored as a value, etc.). Loads from address-taken
    /// allocas cannot be safely hoisted past calls.
    address_taken: FxHashSet<u32>,
}

/// Analyze all allocas in a function to determine which are address-taken.
///
/// An alloca is "address-taken" if its value (the pointer) is used by any
/// instruction other than Load (as ptr) or Store (as ptr). This includes:
/// - Passed as a call argument
/// - Stored as a value (the pointer itself is stored somewhere)
/// - Used as an operand in a BinOp, Cast, etc.
/// - Used in a GEP (the resulting pointer could be passed anywhere)
///
/// Allocas that are NOT address-taken can only be accessed via direct
/// Load/Store, so we can reason precisely about which stores modify them.
fn analyze_allocas(func: &IrFunction) -> AllocaAnalysis {
    let mut alloca_values = FxHashSet::default();
    let mut address_taken = FxHashSet::default();

    // Collect all alloca values from every block. After inlining, allocas
    // from callee entry blocks appear in non-entry blocks of the caller.
    // All such allocas must be tracked so that LICM correctly identifies
    // intrinsic instructions that read from loop-modified alloca memory.
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::Alloca { dest, .. } = inst {
                alloca_values.insert(dest.0);
            }
        }
    }

    if alloca_values.is_empty() {
        return AllocaAnalysis {
            alloca_values,
            address_taken,
        };
    }

    // Scan all instructions to find address-taken allocas.
    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                // Load from alloca is fine (direct access).
                Instruction::Load { ptr, .. } => {
                    // ptr is used as a load target - this is fine, not address-taken.
                    let _ = ptr;
                }
                // Store TO an alloca is fine. But storing an alloca's value
                // (as the stored data) means its address escapes.
                Instruction::Store { val, ptr, .. } => {
                    let _ = ptr; // Storing to alloca is fine.
                    // If the stored VALUE is an alloca pointer, it's address-taken.
                    if let Operand::Value(v) = val {
                        if alloca_values.contains(&v.0) {
                            address_taken.insert(v.0);
                        }
                    }
                }
                // Alloca definitions themselves are fine.
                Instruction::Alloca { .. } | Instruction::DynAlloca { .. } => {}
                // All other instructions: any alloca used as an operand is address-taken.
                _ => {
                    for_each_operand_value(inst, |val_id| {
                        if alloca_values.contains(&val_id) {
                            address_taken.insert(val_id);
                        }
                    });
                }
            }
        }

        // Check terminator operands.
        for_each_terminator_value(&block.terminator, |val_id| {
            if alloca_values.contains(&val_id) {
                address_taken.insert(val_id);
            }
        });
    }

    AllocaAnalysis {
        alloca_values,
        address_taken,
    }
}

/// Visit each Value ID used as operands by any instruction (for address-taken analysis).
/// Uses a callback to avoid allocating a Vec per call.
#[inline]
fn for_each_operand_value(inst: &Instruction, mut f: impl FnMut(u32)) {
    #[inline]
    fn collect(op: &Operand, f: &mut impl FnMut(u32)) {
        if let Operand::Value(v) = op {
            f(v.0);
        }
    }

    match inst {
        Instruction::PgoCounterInc { .. } => {}
        Instruction::GetStaticChain { .. } => {}
        Instruction::SetStaticChain { src } => collect(src, &mut f),
        Instruction::InitTrampoline { buffer, chain, .. } => {
            f(buffer.0);
            collect(chain, &mut f);
        }
        Instruction::NonlocalGotoSave { frame, .. } => f(frame.0),
        Instruction::NonlocalGoto { chain, .. } => collect(chain, &mut f),
        Instruction::BinOp { lhs, rhs, .. } => {
            collect(lhs, &mut f);
            collect(rhs, &mut f);
        }
        Instruction::UnaryOp { src, .. } => collect(src, &mut f),
        Instruction::Cmp { lhs, rhs, .. } => {
            collect(lhs, &mut f);
            collect(rhs, &mut f);
        }
        Instruction::Cast { src, .. } => collect(src, &mut f),
        Instruction::GetElementPtr { base, offset, .. } => {
            f(base.0);
            collect(offset, &mut f);
        }
        Instruction::Copy { src, .. } => collect(src, &mut f),
        Instruction::Call { info, .. } => {
            for a in &info.args {
                collect(a, &mut f);
            }
        }
        Instruction::CallIndirect { func_ptr, info } => {
            collect(func_ptr, &mut f);
            for a in &info.args {
                collect(a, &mut f);
            }
        }
        Instruction::Memcpy { dest, src, .. } => {
            f(dest.0);
            f(src.0);
        }
        Instruction::VaStart { va_list_ptr, .. } => f(va_list_ptr.0),
        Instruction::VaEnd { va_list_ptr } => f(va_list_ptr.0),
        Instruction::VaCopy { dest_ptr, src_ptr } => {
            f(dest_ptr.0);
            f(src_ptr.0);
        }
        Instruction::VaArg { va_list_ptr, .. } => f(va_list_ptr.0),
        Instruction::VaArgStruct {
            dest_ptr,
            va_list_ptr,
            ..
        } => {
            f(dest_ptr.0);
            f(va_list_ptr.0);
        }
        Instruction::AtomicRmw { ptr, val, .. } => {
            collect(ptr, &mut f);
            collect(val, &mut f);
        }
        Instruction::AtomicInc { ptr, .. } => collect(ptr, &mut f),
        Instruction::AtomicCmpxchg {
            ptr,
            expected,
            desired,
            ..
        } => {
            collect(ptr, &mut f);
            collect(expected, &mut f);
            collect(desired, &mut f);
        }
        Instruction::AtomicLoad { ptr, .. } => collect(ptr, &mut f),
        Instruction::AtomicStore { ptr, val, .. } => {
            collect(ptr, &mut f);
            collect(val, &mut f);
        }
        Instruction::InlineAsm {
            outputs, inputs, ..
        } => {
            // Output pointers are alloca Values that the backend stores asm results into.
            // They must be tracked as address-taken to prevent LICM from hoisting loads
            // of those allocas out of loops containing inline asm.
            for (_, ptr, _) in outputs {
                f(ptr.0);
            }
            for (_, op, _) in inputs {
                collect(op, &mut f);
            }
        }
        Instruction::Intrinsic { args, .. } => {
            for a in args {
                collect(a, &mut f);
            }
        }
        Instruction::Phi { incoming, .. } => {
            for (op, _) in incoming {
                collect(op, &mut f);
            }
        }
        Instruction::SetReturnF64Second { src } => collect(src, &mut f),
        Instruction::SetReturnF32Second { src } => collect(src, &mut f),
        Instruction::SetReturnF128Second { src } => collect(src, &mut f),
        Instruction::DynAlloca { size, .. } => collect(size, &mut f),
        Instruction::Select {
            cond,
            true_val,
            false_val,
            ..
        } => {
            collect(cond, &mut f);
            collect(true_val, &mut f);
            collect(false_val, &mut f);
        }
        // These don't use Value operands (or are already handled above).
        Instruction::Alloca { .. }
        | Instruction::Store { .. }
        | Instruction::Load { .. }
        | Instruction::GlobalAddr { .. }
        | Instruction::LabelAddr { .. }
        | Instruction::GetReturnF64Second { .. }
        | Instruction::GetReturnF32Second { .. }
        | Instruction::GetReturnF128Second { .. }
        | Instruction::Fence { .. }
        | Instruction::StackSave { .. }
        | Instruction::StackRestore { .. }
        | Instruction::ParamRef { .. } => {}
    }
}

/// Visit each Value ID used in a terminator.
#[inline]
fn for_each_terminator_value(term: &Terminator, mut f: impl FnMut(u32)) {
    match term {
        Terminator::Return(Some(Operand::Value(v))) => f(v.0),
        Terminator::CondBranch {
            cond: Operand::Value(v),
            ..
        } => f(v.0),
        Terminator::IndirectBranch {
            target: Operand::Value(v),
            ..
        } => f(v.0),
        Terminator::Switch {
            val: Operand::Value(v),
            ..
        } => f(v.0),
        _ => {}
    }
}

/// Visit each Value ID referenced as operands by a hoistable instruction (not including dest).
/// This is used for the invariance check during hoisting.
/// Uses a callback to avoid allocating a Vec per call in the hot fixpoint loop.
#[inline]
fn for_each_hoistable_operand(inst: &Instruction, mut f: impl FnMut(u32)) {
    #[inline]
    fn collect_op(op: &Operand, f: &mut impl FnMut(u32)) {
        if let Operand::Value(v) = op {
            f(v.0);
        }
    }

    match inst {
        Instruction::BinOp { lhs, rhs, .. } => {
            collect_op(lhs, &mut f);
            collect_op(rhs, &mut f);
        }
        Instruction::UnaryOp { src, .. } => {
            collect_op(src, &mut f);
        }
        Instruction::Cmp { lhs, rhs, .. } => {
            collect_op(lhs, &mut f);
            collect_op(rhs, &mut f);
        }
        Instruction::Cast { src, .. } => {
            collect_op(src, &mut f);
        }
        Instruction::GetElementPtr { base, offset, .. } => {
            f(base.0);
            collect_op(offset, &mut f);
        }
        Instruction::Copy { src, .. } => {
            collect_op(src, &mut f);
        }
        Instruction::GlobalAddr { .. } => {
            // No value operands
        }
        Instruction::Load { ptr, .. } => {
            // The pointer is the operand we need to check for loop-invariance.
            f(ptr.0);
        }
        Instruction::Select {
            cond,
            true_val,
            false_val,
            ..
        } => {
            collect_op(cond, &mut f);
            collect_op(true_val, &mut f);
            collect_op(false_val, &mut f);
        }
        Instruction::Intrinsic { dest_ptr, args, .. } => {
            // `dest_ptr` is a VALUE OPERAND: the slot the intrinsic
            // materializes its result through. Omitting it let a
            // `Setzero128 { dest_ptr: %slot, args: [] }` report zero
            // operands and hoist above the in-loop `Alloca %slot` that
            // defines it — the licm/ivsr dominance violations the
            // CCC_VERIFY_IR gate flagged on simd_crc_adler (`v37`/`v44`
            // used in the preheader, defined in the body). The slot
            // write itself is the intrinsic's value-definition mechanism
            // (see `analyze_loop_memory`, which already models it); only
            // the SSA availability of the pointer was unchecked.
            if let Some(ptr) = dest_ptr {
                f(ptr.0);
            }
            for a in args {
                collect_op(a, &mut f);
            }
        }
        Instruction::Call { info, .. } => {
            for a in &info.args {
                collect_op(a, &mut f);
            }
        }
        Instruction::Alloca { .. } => {
            // No value operands: a fixed-size alloca is a static frame-slot
            // declaration (see `is_hoistable` for why motion is sound).
        }
        // All other instructions are non-hoistable and should never reach here.
        _ => unreachable!("for_each_hoistable_operand called on non-hoistable instruction"),
    }
}

/// Analyze which allocas are stored to within a loop body.
struct LoopMemoryInfo {
    /// Alloca value IDs that have stores targeting them within the loop.
    stored_allocas: FxHashSet<u32>,
    /// Base alloca IDs that are modified (directly or through GEP-derived
    /// pointers) within the loop. This resolves GEP chains so that stores
    /// through `gep(alloca, offset1)` are recognized as modifying the same
    /// base alloca that an intrinsic reads through `gep(alloca, offset2)`.
    modified_base_allocas: FxHashSet<u32>,
    /// Whether the loop body contains any impure function calls (Call,
    /// CallIndirect, or InlineAsm with clobbers). Impure calls can modify any
    /// global variable, so loads from ordinary globals cannot be hoisted past them.
    has_calls: bool,
    /// Whether the loop body calls `__lccc_cpu_init` (the only routine
    /// that writes `__lccc_cpu_*` feature-indicator probe words).
    has_cpu_init_call: bool,
    /// Whether the loop body has stores through pointers that can't be
    /// traced to any known GlobalAddr. Such pointers (e.g., loaded from
    /// a struct field at runtime) could alias any global, so all global
    /// loads must be blocked when this is true.
    has_unknown_derived_stores: bool,
    /// Set of GlobalAddr value IDs whose derived pointers are stored to
    /// within the loop. Loads from OTHER globals can still be hoisted.
    stored_global_bases: FxHashSet<u32>,
}

impl LoopMemoryInfo {
    /// Whether the loop has any store operations at all (to any target).
    fn has_any_stores(&self) -> bool {
        !self.stored_allocas.is_empty()
            || self.has_unknown_derived_stores
            || !self.stored_global_bases.is_empty()
    }
}

/// Build a mapping from GEP/Copy result values to their ultimate base alloca.
/// Follows chains like `gep(gep(alloca, off1), off2)` → alloca.
fn build_value_to_base_alloca(
    func: &IrFunction,
    alloca_info: &AllocaAnalysis,
) -> FxHashMap<u32, u32> {
    let mut map: FxHashMap<u32, u32> = FxHashMap::default();
    // Seed: every alloca maps to itself
    for &alloca_id in &alloca_info.alloca_values {
        map.insert(alloca_id, alloca_id);
    }
    // Propagate through GEP and Copy chains (fixpoint)
    let mut changed = true;
    while changed {
        changed = false;
        for block in &func.blocks {
            for inst in &block.instructions {
                match inst {
                    Instruction::GetElementPtr { dest, base, .. } => {
                        if let Some(&base_alloca) = map.get(&base.0) {
                            if map.insert(dest.0, base_alloca) != Some(base_alloca) {
                                changed = true;
                            }
                        }
                    }
                    Instruction::Copy {
                        dest,
                        src: Operand::Value(src_val),
                    } => {
                        if let Some(&base_alloca) = map.get(&src_val.0) {
                            if map.insert(dest.0, base_alloca) != Some(base_alloca) {
                                changed = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    map
}

/// Build a mapping from GEP/Copy result values to their ultimate base GlobalAddr.
/// Follows chains like `gep(gep(GlobalAddr, off1), off2)` → GlobalAddr.
fn build_value_to_base_global(
    func: &IrFunction,
    global_addr_values: &FxHashSet<u32>,
) -> FxHashMap<u32, u32> {
    // Build canonical mapping: multiple GlobalAddr instructions for the same
    // symbol should map to the same canonical ID. Without this, stores through
    // one GlobalAddr for "perm" won't block loads through another GlobalAddr
    // for "perm", causing incorrect hoisting.
    let mut symbol_canonical: FxHashMap<String, u32> = FxHashMap::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::GlobalAddr { dest, name } = inst {
                symbol_canonical.entry(name.clone()).or_insert(dest.0);
            }
        }
    }
    let mut canonical_for: FxHashMap<u32, u32> = FxHashMap::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::GlobalAddr { dest, name } = inst {
                let canonical = symbol_canonical[name];
                if canonical != dest.0 {
                    canonical_for.insert(dest.0, canonical);
                }
            }
        }
    }

    let mut map: FxHashMap<u32, u32> = FxHashMap::default();
    // Seed: every GlobalAddr maps to its canonical ID
    for &gid in global_addr_values {
        let canonical = canonical_for.get(&gid).copied().unwrap_or(gid);
        map.insert(gid, canonical);
    }
    // Propagate through GEP and Copy chains (fixpoint)
    let mut changed = true;
    while changed {
        changed = false;
        for block in &func.blocks {
            for inst in &block.instructions {
                match inst {
                    Instruction::GetElementPtr { dest, base, .. } => {
                        if let Some(&base_global) = map.get(&base.0) {
                            if map.insert(dest.0, base_global) != Some(base_global) {
                                changed = true;
                            }
                        }
                    }
                    Instruction::Copy {
                        dest,
                        src: Operand::Value(src_val),
                    } => {
                        if let Some(&base_global) = map.get(&src_val.0) {
                            if map.insert(dest.0, base_global) != Some(base_global) {
                                changed = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    map
}

/// Ordering effects can invalidate ordinary-load invariance even without a
/// direct write to its address (e.g. acquire followed by a published load).
fn orders_memory(inst: &Instruction) -> bool {
    matches!(
        inst,
        Instruction::AtomicLoad { .. }
            | Instruction::AtomicStore { .. }
            | Instruction::AtomicRmw { .. }
            | Instruction::AtomicCmpxchg { .. }
            | Instruction::AtomicInc { .. }
            | Instruction::Fence { .. }
    ) || matches!(inst, Instruction::Intrinsic { op, .. }
            if matches!(op, IntrinsicOp::Lfence | IntrinsicOp::Mfence | IntrinsicOp::Sfence))
}

/// Scan a loop body to determine which allocas are modified and what
/// memory side effects the loop has (calls, stores to unknown pointers).
fn analyze_loop_memory(
    func: &IrFunction,
    loop_body: &FxHashSet<usize>,
    alloca_info: &AllocaAnalysis,
    global_addr_values: &FxHashSet<u32>,
    value_to_base_alloca: &FxHashMap<u32, u32>,
) -> LoopMemoryInfo {
    let mut stored_allocas = FxHashSet::default();
    let mut has_calls = false;
    let mut has_cpu_init_call = false;
    let mut has_unknown_derived_stores = false;
    let mut stored_global_bases: FxHashSet<u32> = FxHashSet::default();

    // Build a mapping from GEP/Copy results to their base GlobalAddr value.
    let value_to_base_global = build_value_to_base_global(func, global_addr_values);

    let collect_ptr = |op: &Operand, set: &mut FxHashSet<u32>| {
        if let Operand::Value(v) = op {
            set.insert(v.0);
        }
    };

    for &block_idx in loop_body {
        if block_idx >= func.blocks.len() {
            continue;
        }
        for inst in &func.blocks[block_idx].instructions {
            has_calls |= orders_memory(inst);
            match inst {
                Instruction::Store { ptr, .. } => {
                    stored_allocas.insert(ptr.0);
                    if !alloca_info.alloca_values.contains(&ptr.0) {
                        // Try to trace the pointer to a specific GlobalAddr base.
                        if let Some(&base) = value_to_base_global.get(&ptr.0) {
                            stored_global_bases.insert(base);
                        } else {
                            // Unknown pointer — could alias any global.
                            has_unknown_derived_stores = true;
                        }
                    }
                }
                Instruction::AtomicRmw { ptr, .. } => {
                    collect_ptr(ptr, &mut stored_allocas);
                    if let Operand::Value(v) = ptr {
                        if !alloca_info.alloca_values.contains(&v.0) {
                            if let Some(&base) = value_to_base_global.get(&v.0) {
                                stored_global_bases.insert(base);
                            } else {
                                has_unknown_derived_stores = true;
                            }
                        }
                    }
                }
                Instruction::AtomicCmpxchg { ptr, .. } => {
                    collect_ptr(ptr, &mut stored_allocas);
                    if let Operand::Value(v) = ptr {
                        if !alloca_info.alloca_values.contains(&v.0) {
                            if let Some(&base) = value_to_base_global.get(&v.0) {
                                stored_global_bases.insert(base);
                            } else {
                                has_unknown_derived_stores = true;
                            }
                        }
                    }
                }
                Instruction::AtomicStore { ptr, .. } => {
                    collect_ptr(ptr, &mut stored_allocas);
                    if let Operand::Value(v) = ptr {
                        if !alloca_info.alloca_values.contains(&v.0) {
                            if let Some(&base) = value_to_base_global.get(&v.0) {
                                stored_global_bases.insert(base);
                            } else {
                                has_unknown_derived_stores = true;
                            }
                        }
                    }
                }
                // AtomicInc writes *ptr (PGO counters use it precisely
                // because it needs no SSA dest). Same modeling as the
                // other atomics; it was historically missing here.
                Instruction::AtomicInc { ptr, .. } => {
                    collect_ptr(ptr, &mut stored_allocas);
                    if let Operand::Value(v) = ptr {
                        if !alloca_info.alloca_values.contains(&v.0) {
                            if let Some(&base) = value_to_base_global.get(&v.0) {
                                stored_global_bases.insert(base);
                            } else {
                                has_unknown_derived_stores = true;
                            }
                        }
                    }
                }
                Instruction::Memcpy { dest, .. } => {
                    stored_allocas.insert(dest.0);
                    if !alloca_info.alloca_values.contains(&dest.0) {
                        if let Some(&base) = value_to_base_global.get(&dest.0) {
                            stored_global_bases.insert(base);
                        } else {
                            has_unknown_derived_stores = true;
                        }
                    }
                }
                // Impure function calls can modify any global state; read-only
                // (`is_pure`) and read-none (`is_const`) non-sret calls do not.
                // A callee that writes nothing but may trap or park
                // (`CallInfo::memory` alone) stays a barrier here: every
                // hoist this flag gates would run above it, in executions
                // the call would have ended.
                Instruction::Call { func, info } => {
                    if func == crate::common::cpu_probe::INIT_SYMBOL {
                        has_cpu_init_call = true;
                    }
                    if !((info.is_pure || info.is_const) && !info.is_sret) {
                        has_calls = true;
                    }
                }
                Instruction::CallIndirect { info, .. } => {
                    if !((info.is_pure || info.is_const) && !info.is_sret) {
                        has_calls = true;
                        has_cpu_init_call = true;
                    }
                }
                // InlineAsm output operands are pointers (allocas) that the backend
                // stores results into. Track them as stores to prevent LICM from
                // hoisting loads of those allocas out of loops with inline asm.
                // InlineAsm with clobbers is also treated as a call-like barrier.
                Instruction::InlineAsm {
                    outputs, clobbers, ..
                } => {
                    for (_, ptr, _) in outputs {
                        stored_allocas.insert(ptr.0);
                    }
                    // InlineAsm with "memory" clobber or any clobbers conservatively
                    // treated as potentially modifying globals.
                    if !clobbers.is_empty() {
                        has_calls = true;
                    }
                }
                // Modeled register-dest `VecLoad*`/`VecStore*` intrinsics
                // (`writes_memory_via_args` with a known `(base, index, disp)`
                // address): loads read only and stores write only through
                // their modeled address, never acting as a call barrier.
                Instruction::Intrinsic { op, args, .. }
                    if alias::vec_intrinsic_access(op, args).is_some() =>
                {
                    if let Some((true, _, base, index, _)) = alias::vec_intrinsic_access(op, args) {
                        let mut record_ptr = |v: Value| {
                            stored_allocas.insert(v.0);
                            if let Some(&gbase) = value_to_base_global.get(&v.0) {
                                stored_global_bases.insert(gbase);
                            } else if global_addr_values.contains(&v.0) {
                                stored_global_bases.insert(v.0);
                            } else if !alloca_info.alloca_values.contains(&v.0)
                                && !value_to_base_alloca.contains_key(&v.0)
                            {
                                has_unknown_derived_stores = true;
                            }
                        };
                        match base {
                            Operand::Value(v) => record_ptr(*v),
                            Operand::Const(_) => match index {
                                Operand::Value(iv) => record_ptr(*iv),
                                Operand::Const(_) => has_unknown_derived_stores = true,
                            },
                        }
                    }
                }
                // Vec128 intrinsics write their result through dest_ptr.
                // Track this as a store so that reads from the same alloca
                // (by other intrinsics or loads) are not incorrectly hoisted.
                Instruction::Intrinsic {
                    dest_ptr: Some(dptr),
                    op,
                    ..
                } if !op.writes_memory_via_args() => {
                    stored_allocas.insert(dptr.0);
                    if let Some(&base) = value_to_base_global.get(&dptr.0) {
                        stored_global_bases.insert(base);
                    } else if !alloca_info.alloca_values.contains(&dptr.0) {
                        has_unknown_derived_stores = true;
                    }
                }
                // Intrinsics that write through `args[0]` instead of
                // `dest_ptr` (jump buffers / apply areas) or that restore
                // a saved frame: conservative call-class barrier. They are
                // rare enough that precision here buys nothing.
                Instruction::Intrinsic { op, .. }
                    if matches!(
                        op,
                        IntrinsicOp::BuiltinSetjmp
                            | IntrinsicOp::BuiltinLongjmp
                            | IntrinsicOp::DoBuiltinApply
                            | IntrinsicOp::RestoreApplyResult
                    ) =>
                {
                    has_calls = true;
                }
                // va_arg for structs writes dest_ptr (an alloca) and
                // advances the va_list state (also an alloca).
                Instruction::VaArgStruct {
                    dest_ptr,
                    va_list_ptr,
                    ..
                } => {
                    stored_allocas.insert(dest_ptr.0);
                    stored_allocas.insert(va_list_ptr.0);
                }
                // Trampoline initialization writes the 16-byte buffer
                // alloca; non-local-goto save writes the frame struct.
                Instruction::InitTrampoline { buffer, .. } => {
                    stored_allocas.insert(buffer.0);
                }
                Instruction::NonlocalGotoSave { frame, .. } => {
                    stored_allocas.insert(frame.0);
                }
                // PGO counters are globals; a nonlocal goto restores a
                // saved frame and transfers control out of the loop.
                Instruction::PgoCounterInc { .. } | Instruction::NonlocalGoto { .. } => {
                    has_calls = true;
                }
                // VaStart/VaEnd/VaCopy/VaArg modify va_list state (an
                // alloca), not globals — tracked so loads of the va_list
                // itself are not hoisted above the state change.
                Instruction::VaStart { va_list_ptr }
                | Instruction::VaEnd { va_list_ptr }
                | Instruction::VaArg { va_list_ptr, .. } => {
                    stored_allocas.insert(va_list_ptr.0);
                }
                Instruction::VaCopy { dest_ptr, src_ptr } => {
                    stored_allocas.insert(dest_ptr.0);
                    stored_allocas.insert(src_ptr.0);
                }
                // A canonical write without a complete address model is a
                // barrier in *all* profiles, not just a debug assertion. This
                // also covers args-side vector stores and scratch writers.
                _ if inst.may_write_memory() => has_calls = true,
                _ => {}
            }
        }
    }

    // Resolve stored pointers to their base allocas so that stores through
    // gep(alloca, off1) are recognized as modifying the same base alloca
    // that an intrinsic might read through gep(alloca, off2).
    let mut modified_base_allocas = FxHashSet::default();
    for &stored_id in &stored_allocas {
        // Every pointer-writing arm above participates, including inline-asm
        // outputs, varargs and frame helpers. Recording only the SSA pointer
        // ID misses loads from the root of a derived global destination.
        if let Some(&base) = value_to_base_global.get(&stored_id) {
            stored_global_bases.insert(base);
        } else if !alloca_info.alloca_values.contains(&stored_id)
            && !value_to_base_alloca.contains_key(&stored_id)
        {
            has_unknown_derived_stores = true;
        }
        if let Some(&base) = value_to_base_alloca.get(&stored_id) {
            modified_base_allocas.insert(base);
        }
    }

    LoopMemoryInfo {
        stored_allocas,
        modified_base_allocas,
        has_calls,
        has_cpu_init_call,
        has_unknown_derived_stores,
        stored_global_bases,
    }
}

struct LoopAliasInfo {
    forms: FxHashMap<u32, alias::LinForm>,
    stores: Vec<(alias::LinForm, i64)>,
    vec_loads: FxHashMap<u32, (alias::LinForm, i64)>,
    complete: bool,
}

fn build_loop_alias_info(func: &IrFunction, natural_loop: &NaturalLoop) -> LoopAliasInfo {
    let mut def_block = FxHashMap::default();
    let mut multi_def = FxHashSet::default();
    let mut defs = FxHashMap::default();
    for (block_idx, block) in func.blocks.iter().enumerate() {
        for inst in &block.instructions {
            if let Some(dest) = inst.dest() {
                if def_block.insert(dest.0, block_idx).is_some() {
                    multi_def.insert(dest.0);
                }
                defs.insert(dest.0, inst);
            }
        }
    }
    let frames = alias::LoopFrames {
        def_block,
        frames: vec![(natural_loop.header, natural_loop.body.clone())],
        block_frame: vec![alias::NO_FRAME; func.blocks.len()],
        multi_def,
    };

    let mut pointer_values = FxHashSet::default();
    let mut store_specs = Vec::new();
    let mut vec_store_specs = Vec::new();
    let mut vec_load_specs = Vec::new();
    let mut complete = true;
    for &block_idx in &natural_loop.body {
        for inst in &func.blocks[block_idx].instructions {
            match inst {
                Instruction::Load { ptr, .. } => {
                    pointer_values.insert(*ptr);
                }
                Instruction::Store { ptr, ty, .. } => {
                    pointer_values.insert(*ptr);
                    store_specs.push((*ptr, ty.size() as i64));
                }
                Instruction::Intrinsic {
                    dest,
                    op,
                    args,
                    dest_ptr,
                    ..
                } => {
                    if let Some((is_store, bytes, base, index, disp)) =
                        alias::vec_intrinsic_access(op, args)
                    {
                        if is_store {
                            vec_store_specs.push((*base, *index, disp, bytes));
                        } else if let Some(d) = dest {
                            vec_load_specs.push((d.0, *base, *index, disp, bytes));
                        }
                    } else if dest_ptr.is_some() || inst.may_write_memory() || orders_memory(inst) {
                        complete = false;
                    }
                }
                Instruction::Call { .. }
                | Instruction::CallIndirect { .. }
                | Instruction::AtomicRmw { .. }
                | Instruction::AtomicCmpxchg { .. }
                | Instruction::AtomicStore { .. }
                | Instruction::Memcpy { .. }
                | Instruction::InlineAsm { .. } => {
                    complete = false;
                }
                // A missing write must never look like an empty store set.
                _ if inst.may_write_memory() || orders_memory(inst) => complete = false,
                _ => {}
            }
        }
    }

    let mut forms = FxHashMap::default();
    for pointer in pointer_values {
        if let Some(form) = alias::resolve_in_frame(func, &defs, &frames, 0, pointer) {
            forms.insert(pointer.0, form);
        }
    }
    let mut stores = Vec::new();
    for (pointer, size) in store_specs {
        let Some(form) = forms.get(&pointer.0).cloned() else {
            complete = false;
            continue;
        };
        stores.push((form, size));
    }
    for (base, index, disp, size) in vec_store_specs {
        let Some(form) =
            alias::resolve_vec_addr_in_frame(func, &defs, &frames, 0, &base, &index, disp)
        else {
            complete = false;
            continue;
        };
        stores.push((form, size));
    }
    let mut vec_loads = FxHashMap::default();
    for (dest_id, base, index, disp, size) in vec_load_specs {
        if let Some(form) =
            alias::resolve_vec_addr_in_frame(func, &defs, &frames, 0, &base, &index, disp)
        {
            vec_loads.insert(dest_id, (form, size));
        }
    }
    if std::env::var_os("CCC_DEBUG_LICM_ALIAS").is_some() {
        lccc::cli::stderr_line(format_args!(
            "[LICM-ALIAS] fn={} header={} forms={:?} stores={:?} complete={}",
            func.name, natural_loop.header, forms, stores, complete
        ));
    }
    LoopAliasInfo {
        forms,
        stores,
        vec_loads,
        complete,
    }
}

/// Emit a LICM diagnostic when `CCC_DEBUG_LICM` is set.
///
/// Without this, "why was this invariant load left in the loop?" costs an
/// instrumented rebuild per hypothesis: the rejection has six independent
/// causes (volatility, must-execute, preheader shape, aliasing, calls,
/// address-taken allocas) and the emitted assembly shows only the result.
#[inline]
fn licm_debug(f: impl FnOnce()) {
    if std::env::var("CCC_DEBUG_LICM").is_ok() {
        f();
    }
}

/// Check if a Load instruction is safe to hoist from a loop.
///
/// A load is safe to hoist if:
/// 1. Its pointer operand is loop-invariant
/// 2. The memory it reads is not modified inside the loop:
///    a. If ptr is an alloca that IS address-taken: never hoisted
///    b. If ptr is an alloca that is NOT address-taken: safe if no store targets it
///    c. If ptr is a GlobalAddr: safe if the loop has no calls, no unknown stores,
///    and no store targets that specific GlobalAddr value
fn is_load_hoistable(
    ptr: &Value,
    alloca_info: &AllocaAnalysis,
    loop_mem: &LoopMemoryInfo,
    loop_defined: &FxHashSet<u32>,
    invariant: &FxHashSet<u32>,
    global_addr_values: &FxHashSet<u32>,
    root_global_addr_values: &FxHashSet<u32>,
    probe_word_global_values: &FxHashSet<u32>,
    value_to_base_global: &FxHashMap<u32, u32>,
    alias_info: &LoopAliasInfo,
    load_size: i64,
    preheader_is_dedicated: bool,
) -> bool {
    let ptr_id = ptr.0;

    // The pointer must be loop-invariant (defined outside the loop or already hoisted).
    let ptr_is_invariant = !loop_defined.contains(&ptr_id) || invariant.contains(&ptr_id);
    if !ptr_is_invariant {
        return false;
    }

    // Check if loading from an alloca.
    if alloca_info.alloca_values.contains(&ptr_id) {
        // If the alloca is address-taken (used in GEP, passed to call, etc.),
        // it can be modified through derived pointers — but every write
        // channel is modeled by `analyze_loop_memory`, so reject only the
        // channels that can actually reach THIS frame slot:
        //   * a call-class barrier (calls, asm, atomics, fences, unmodeled
        //     writers — all funneled into `has_calls`) can write anything;
        //   * a store through an untraceable pointer (`has_unknown_derived_
        //     stores`) can alias any object;
        //   * a direct store to this alloca value, or a store through a
        //     GEP/Copy chain resolving to it (`modified_base_allocas`).
        // What REMAINS are stores that trace to a different alloca or to a
        // global object — distinct storage that cannot overlap this frame
        // slot. (sqlite_vdbe_serial: the FNV byte loop re-loaded `cell.z`
        // from the escaped decode cell every iteration; the only in-loop
        // store is to the global digest, which cannot alias the cell.)
        // The direct alloca access cannot fault, exactly as in the
        // non-address-taken arm below.
        if alloca_info.address_taken.contains(&ptr_id) {
            return !loop_mem.has_calls
                && !loop_mem.has_unknown_derived_stores
                && !loop_mem.modified_base_allocas.contains(&ptr_id)
                && !loop_mem.stored_allocas.contains(&ptr_id);
        }

        // The alloca itself must not be stored to inside the loop.
        if loop_mem.stored_allocas.contains(&ptr_id) {
            return false;
        }

        return true;
    }

    // Check if loading from a GlobalAddr pointer.
    // A load from a GlobalAddr is safe to hoist if:
    // 1. No function calls in the loop (calls could modify any global)
    // 2. No stores to unknown pointers (could alias any global)
    // 3. No store in the loop directly targets this GlobalAddr value
    //
    // This is particularly important for inner rendering loops (e.g., DOOM's
    // R_DrawColumn) where globals like dc_source and dc_colormap are read
    // every iteration but never written.
    //
    // Speculation safety: only a load of the *root* symbol address is
    // unconditionally dereferenceable. A GEP-derived global pointer with a
    // loop-invariant but runtime-variable offset (g.s[x]) can fault when the
    // guard protecting the loop is false, so it needs a dedicated preheader
    // like any other derived pointer.
    if global_addr_values.contains(&ptr_id) {
        // Compiler-internal CPU probe words (`__lccc_cpu_w*`) are populated
        // once in the entry block's guarded `__lccc_cpu_init` prologue and
        // never aliased by user stores or ordinary calls.
        if probe_word_global_values.contains(&ptr_id) && !loop_mem.has_cpu_init_call {
            return true;
        }
        if !preheader_is_dedicated && !root_global_addr_values.contains(&ptr_id) {
            licm_debug(|| {
                lccc::cli::stderr_line(format_args!("[LICM] global load: preheader not dedicated"))
            });
            return false;
        }
        if loop_mem.has_calls {
            return false;
        }
        if loop_mem.has_unknown_derived_stores {
            return false;
        }
        // Trace the pointer to its root GlobalAddr base and check if that
        // specific global is stored to in the loop. Different globals don't alias.
        let base_global = value_to_base_global.get(&ptr_id).copied().unwrap_or(ptr_id);
        if loop_mem.stored_global_bases.contains(&base_global) {
            return false;
        }
        if loop_mem.stored_allocas.contains(&ptr_id) {
            return false;
        }
        return true;
    }

    // GEP/derived pointer: use the shared loop-linear-form engine. Every
    // memory write in the loop must be modeled, and each modeled store must be
    // provably disjoint in this exact loop frame. An empty store set is safe
    // when there are no calls/unmodeled writes.
    //
    // Unlike the alloca and direct-global classes above, a derived pointer
    // (call result, parameter, GEP chain) is not provably dereferenceable:
    // executing the load on a path that never enters the loop can fault.
    // Such loads may only move into a *dedicated* preheader, whose sole
    // successor is the loop header (see hoist_loop_invariants).
    if !preheader_is_dedicated {
        licm_debug(|| {
            lccc::cli::stderr_line(format_args!(
                "[LICM] derived-pointer load v{}: preheader is not dedicated \
                 (LOOP-PREHEADER-1 inserts one)",
                ptr_id
            ))
        });
        return false;
    }
    if std::env::var_os("CCC_NO_LICM_ALIAS").is_some() {
        licm_debug(|| {
            lccc::cli::stderr_line(format_args!("[LICM] load v{}: alias engine off", ptr_id))
        });
        return false;
    }
    if loop_mem.has_calls {
        licm_debug(|| {
            lccc::cli::stderr_line(format_args!("[LICM] load v{}: loop has calls", ptr_id))
        });
        return false;
    }
    if !alias_info.complete {
        licm_debug(|| {
            lccc::cli::stderr_line(format_args!(
                "[LICM] load v{}: alias info incomplete",
                ptr_id
            ))
        });
        return false;
    }
    if alias_info.stores.is_empty() {
        // `complete` with no store: nothing in the loop writes memory, so
        // what the load reads cannot change from trip to trip, whatever its
        // address is. It needs no linear form: there is nothing to tell it
        // apart from. (A pointer that reaches the loop through a phi has
        // none, and a list walk or a search loop reads fields through
        // exactly such pointers.)
        return true;
    }
    let Some(load_form) = alias_info.forms.get(&ptr_id) else {
        licm_debug(|| {
            lccc::cli::stderr_line(format_args!(
                "[LICM] load v{}: pointer has no linear form",
                ptr_id
            ))
        });
        return false;
    };
    alias_info.stores.iter().all(|(store_form, store_size)| {
        alias::forms_disjoint(load_form, load_size, store_form, *store_size, true)
    })
}

/// Whether a call to `callee` may run in an execution that would not have
/// reached it: a read-none C library function that is defined for every
/// argument (`fabs`, `sqrt`, ...) and is passed no pointer.
///
/// Neither `const` nor coming from a library says as much.  glibc declares
/// `div` `const`, and a header may declare any
/// `extern int quot(int, int) __attribute__((const));` -- both divide, and
/// both raised SIGFPE once hoisted above the `if (b == 0) return -1;` that
/// guarded their loop (GCC 16.2 and Clang 23.1.5 return -1: neither runs a
/// call the program would not have made).  Every other call moves only to a
/// point that implies its execution.
pub(super) fn call_may_be_speculated(callee: &str, info: &crate::ir::reexports::CallInfo) -> bool {
    info.is_const
        && info.assume_library
        && !info.arg_types.contains(&crate::common::types::IrType::Ptr)
        && super::ip_purity::library_function_is_total(callee)
}

/// Whether control may fail to reach the instruction after `inst`: a call
/// not known to return (`exit`, `longjmp`, an assertion handler, a check
/// that traps or parks -- anything not `is_pure`/`is_const`), an asm goto,
/// or a non-local transfer.
///
/// An instruction hoisted above one of these runs in executions that would
/// never have reached it.  What the instruction does to memory is a separate
/// question (`LoopMemoryInfo::has_calls`).
///
/// Inline assembly without labels is not one of them.  GCC documents that it
/// "assumes that asm execution falls through to the next statement", and
/// tells the author of one that does not to say so with
/// `__builtin_unreachable()`, which ends the block here; GCC 16.2 hoists a
/// division and a `const` call above `asm volatile("nop")` accordingly
/// (Clang 23.1.5 hoists neither).  An asm goto sits *inside* its block in
/// this IR while its label edges leave from it, so what follows it in the
/// block is skipped whenever a label is taken.
fn may_not_return(inst: &Instruction) -> bool {
    use crate::ir::intrinsics::IntrinsicOp;
    match inst {
        Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } => {
            !(info.is_pure || info.is_const)
        }
        Instruction::InlineAsm { goto_labels, .. } => !goto_labels.is_empty(),
        Instruction::NonlocalGoto { .. } => true,
        Instruction::Intrinsic { op, .. } => matches!(
            op,
            IntrinsicOp::BuiltinSetjmp
                | IntrinsicOp::BuiltinLongjmp
                | IntrinsicOp::SaveApplyArgs
                | IntrinsicOp::DoBuiltinApply
                | IntrinsicOp::RestoreApplyResult
        ),
        _ => false,
    }
}

/// Whether something ahead of instruction `at` in `block` can keep control
/// from reaching it.
fn may_not_reach(block: &crate::ir::reexports::BasicBlock, at: usize) -> bool {
    block.instructions[..at].iter().any(may_not_return)
}

/// Whether control entering `block` may not leave it through its terminator.
fn block_may_not_return(block: &crate::ir::reexports::BasicBlock) -> bool {
    block.instructions.iter().any(may_not_return)
}

fn eval_typed_int_cmp(
    op: crate::ir::reexports::IrCmpOp,
    lhs: i64,
    rhs: i64,
    ty: crate::common::types::IrType,
) -> Option<bool> {
    use crate::common::types::IrType;
    let (ls, rs, lu, ru): (i64, i64, u64, u64) = match ty {
        IrType::I8 | IrType::U8 => (
            (lhs as i8) as i64,
            (rhs as i8) as i64,
            (lhs as u8) as u64,
            (rhs as u8) as u64,
        ),
        IrType::I16 | IrType::U16 => (
            (lhs as i16) as i64,
            (rhs as i16) as i64,
            (lhs as u16) as u64,
            (rhs as u16) as u64,
        ),
        IrType::I32 | IrType::U32 => (
            (lhs as i32) as i64,
            (rhs as i32) as i64,
            (lhs as u32) as u64,
            (rhs as u32) as u64,
        ),
        IrType::I64 | IrType::U64 | IrType::Ptr => (lhs, rhs, lhs as u64, rhs as u64),
        _ => return None,
    };
    use crate::ir::reexports::IrCmpOp;
    Some(match op {
        IrCmpOp::Eq => lu == ru,
        IrCmpOp::Ne => lu != ru,
        IrCmpOp::Slt => ls < rs,
        IrCmpOp::Sle => ls <= rs,
        IrCmpOp::Sgt => ls > rs,
        IrCmpOp::Sge => ls >= rs,
        IrCmpOp::Ult => lu < ru,
        IrCmpOp::Ule => lu <= ru,
        IrCmpOp::Ugt => lu > ru,
        IrCmpOp::Uge => lu >= ru,
    })
}

/// Prove that entering `header` from `preheader` on iteration 0 unconditionally
/// reaches `target_block` before any back-edge or anything that may not
/// return ([`may_not_return`]).  What precedes the instruction of interest
/// inside `target_block` is the caller's to check ([`may_not_reach`]).
fn loop_first_iter_reaches_block(
    func: &IrFunction,
    preheader: usize,
    header: usize,
    target_block: usize,
    loop_body: &FxHashSet<usize>,
    _dom: &analysis::DomTree,
) -> bool {
    if target_block == header {
        return true;
    }
    if block_may_not_return(&func.blocks[header]) {
        return false;
    }
    let preheader_label = func.blocks[preheader].label;
    let resolve_entry_const = |op: &Operand| -> Option<i64> {
        let mut cur = *op;
        for _ in 0..4 {
            match cur {
                Operand::Const(c) => return c.to_i64(),
                Operand::Value(v) => {
                    let mut next = None;
                    for inst in &func.blocks[header].instructions {
                        if let Instruction::Phi { dest, incoming, .. } = inst
                            && dest.0 == v.0
                        {
                            for (inc_op, inc_lbl) in incoming {
                                if *inc_lbl == preheader_label {
                                    next = Some(*inc_op);
                                    break;
                                }
                            }
                        }
                    }
                    if next.is_none() {
                        for (bi, blk) in func.blocks.iter().enumerate() {
                            if loop_body.contains(&bi) {
                                continue;
                            }
                            for inst in &blk.instructions {
                                if let Instruction::Copy { dest, src } = inst
                                    && dest.0 == v.0
                                {
                                    next = Some(*src);
                                    break;
                                }
                            }
                            if next.is_some() {
                                break;
                            }
                        }
                    }
                    cur = next?;
                }
            }
        }
        None
    };

    let first_label = match &func.blocks[header].terminator {
        Terminator::Branch(lbl) => *lbl,
        Terminator::CondBranch {
            cond,
            true_label,
            false_label,
        } => {
            let taken = match cond {
                Operand::Const(c) => c.to_i64().map(|x| x != 0),
                Operand::Value(cv) => {
                    let mut res = None;
                    for inst in &func.blocks[header].instructions {
                        if let Instruction::Cmp {
                            dest,
                            op,
                            lhs,
                            rhs,
                            ty,
                        } = inst
                            && dest.0 == cv.0
                        {
                            if let (Some(lv), Some(rv)) =
                                (resolve_entry_const(lhs), resolve_entry_const(rhs))
                            {
                                res = eval_typed_int_cmp(*op, lv, rv, *ty);
                            }
                            break;
                        }
                    }
                    res
                }
            };
            let Some(taken) = taken else { return false };
            if taken { *true_label } else { *false_label }
        }
        _ => return false,
    };

    let find_loop_block = |lbl: crate::ir::reexports::BlockId| -> Option<usize> {
        func.blocks
            .iter()
            .position(|b| b.label == lbl)
            .filter(|idx| loop_body.contains(idx))
    };

    let Some(mut cur_idx) = find_loop_block(first_label) else {
        return false;
    };
    for _ in 0..4 {
        if cur_idx == target_block {
            return true;
        }
        if cur_idx == header || block_may_not_return(&func.blocks[cur_idx]) {
            return false;
        }
        match &func.blocks[cur_idx].terminator {
            Terminator::Branch(next_lbl) => {
                let Some(next_idx) = find_loop_block(*next_lbl) else {
                    return false;
                };
                cur_idx = next_idx;
            }
            _ => return false,
        }
    }
    false
}

fn dominates_block(dom: &analysis::DomTree, a: usize, b: usize) -> bool {
    dom.dominates(a, b)
}

/// True when every execution of `preheader` is guaranteed to branch into
/// `header` — either directly via an unconditional `Branch(header)` or via a
/// `CondBranch` whose condition is provably constant toward `header` (such as
/// `loop_rotate`'s `if (0 < N)` entry guard for a constant-trip loop).
fn preheader_always_enters_header(
    func: &IrFunction,
    preheader: usize,
    header: usize,
    preds: &analysis::FlatAdj,
    dom: &analysis::DomTree,
) -> bool {
    let header_label = func.blocks[header].label;
    match &func.blocks[preheader].terminator {
        Terminator::Branch(l) => *l == header_label,
        Terminator::CondBranch {
            cond,
            true_label,
            false_label,
        } if *true_label == header_label || *false_label == header_label => {
            let max_id = func.max_value_id() as usize;
            let mut def_counts = vec![0u8; max_id + 1];
            for b in &func.blocks {
                for inst in &b.instructions {
                    if let Some(d) = inst.dest()
                        && let Some(slot) = def_counts.get_mut(d.0 as usize)
                    {
                        *slot = slot.saturating_add(1);
                    }
                }
            }
            let mut const_vals: FxHashMap<u32, IrConst> = FxHashMap::default();
            for (bi, b) in func.blocks.iter().enumerate() {
                if !dominates_block(dom, bi, preheader) {
                    continue;
                }
                for inst in &b.instructions {
                    if let Some(d) = inst.dest()
                        && def_counts.get(d.0 as usize).copied() != Some(1)
                    {
                        continue;
                    }
                    match inst {
                        Instruction::Copy {
                            dest,
                            src: Operand::Const(c),
                        } => {
                            const_vals.insert(dest.0, *c);
                        }
                        Instruction::Copy {
                            dest,
                            src: Operand::Value(sv),
                        } => {
                            if let Some(&c) = const_vals.get(&sv.0) {
                                const_vals.insert(dest.0, c);
                            }
                        }
                        Instruction::Phi { dest, incoming, .. } if bi == preheader => {
                            let ph_preds = preds.row(preheader);
                            if !ph_preds.is_empty() {
                                let mut common: Option<IrConst> = None;
                                let mut all_match = true;
                                for &pred_bi in ph_preds {
                                    let pred_lbl = func.blocks[pred_bi as usize].label;
                                    let Some((op, _)) =
                                        incoming.iter().find(|(_, l)| *l == pred_lbl)
                                    else {
                                        all_match = false;
                                        break;
                                    };
                                    let val_c = match op {
                                        Operand::Const(c) => Some(*c),
                                        Operand::Value(v) => const_vals.get(&v.0).copied(),
                                    };
                                    match (common, val_c) {
                                        (None, Some(c)) => common = Some(c),
                                        (Some(a), Some(b)) if a.to_i128() == b.to_i128() => {}
                                        _ => {
                                            all_match = false;
                                            break;
                                        }
                                    }
                                }
                                if all_match && let Some(c) = common {
                                    const_vals.insert(dest.0, c);
                                }
                            }
                        }
                        Instruction::Cmp {
                            dest,
                            op,
                            lhs,
                            rhs,
                            ty,
                        } => {
                            let l = match lhs {
                                Operand::Const(c) => Some(*c),
                                Operand::Value(v) => const_vals.get(&v.0).copied(),
                            };
                            let r = match rhs {
                                Operand::Const(c) => Some(*c),
                                Operand::Value(v) => const_vals.get(&v.0).copied(),
                            };
                            if let (Some(lc), Some(rc)) = (l, r)
                                && let Some(folded) =
                                    super::constant_fold::eval_cmp_const(*op, lc, rc, *ty)
                            {
                                const_vals.insert(dest.0, folded);
                            }
                        }
                        _ => {}
                    }
                }
            }
            let cond_const = match cond {
                Operand::Const(c) => Some(*c),
                Operand::Value(v) => const_vals.get(&v.0).copied(),
            };
            match cond_const.and_then(|c| c.to_i128()) {
                Some(n) if n != 0 => *true_label == header_label,
                Some(0) => *false_label == header_label,
                _ => false,
            }
        }
        _ => false,
    }
}

/// Hoist loop-invariant instructions from a natural loop to a preheader.
///
/// Returns the number of instructions hoisted.
#[cfg(test)]
fn hoist_loop_invariants(
    func: &mut IrFunction,
    natural_loop: &NaturalLoop,
    preds: &analysis::FlatAdj,
    idom: &[usize],
    alloca_info: &AllocaAnalysis,
) -> usize {
    hoist_loop_invariants_with(
        func,
        natural_loop,
        preds,
        &analysis::DomTree::new(idom),
        alloca_info,
        &SpeculationSafeGlobals::default(),
    )
}

/// Global objects a load may read speculatively: name -> bytes that are
/// certainly mapped and readable at the symbol's address in every complete
/// program this unit links into (see [`speculation_safe_globals`]).
pub(crate) type SpeculationSafeGlobals = FxHashMap<String, usize>;

/// The data symbols a speculative load cannot fault on, with their
/// guaranteed size.
///
/// LICM's must-execute rule keeps a load in its loop when its block does
/// not dominate every loop block (`for (...) if (p) x = *p;` must not
/// dereference `p` before the test, gcc.c-torture 20051215-1), and before a
/// loop is rotated even the body block of `for (i = 0; i < n; i++) c += G;`
/// fails it, so LCCC re-read `G` on every iteration (GCC 16.2, Clang 23.1.4
/// and ICX 2026.2 all load it once). The rule exists for pointers that can
/// be invalid; a non-weak object symbol cannot be: once the program links,
/// its address is that of a real object, at least as large as this unit
/// declares it (C11 6.2.7p2 requires compatible declarations), in mapped,
/// readable storage. Speculating such a load is the dereferenceability
/// argument GCC's `tree_could_trap_p` and LLVM's `isDereferenceablePointer`
/// make for the same symbols.
///
/// Excluded, because the argument fails for them: weak symbols (a weak
/// declaration may resolve to address 0; `#pragma weak` included),
/// alias/`redefine_extname` names (the size belongs to another object),
/// thread-locals (a per-thread address, and the access is not a plain
/// load), and objects of unknown or zero size (`extern int a[];`).
///
/// An object this unit only declares (`extern int E;`) qualifies under the
/// same rules with its declared size ([`IrModule::extern_data_sizes`]), as
/// it does for GCC 16.2, Clang 23.1.4 and ICX 2026.2, which all load `E`
/// once ahead of `for (...) if (p[i]) c += E;`. A name this unit also
/// defines is judged by its definition alone, so a weak or thread-local
/// definition cannot be readmitted through a declaration.
///
/// [`IrModule::extern_data_sizes`]: crate::ir::module::IrModule::extern_data_sizes
/// Whether the loop changes the object is a separate question, answered by
/// the unchanged `is_load_hoistable` memory analysis.
pub(crate) fn speculation_safe_globals(
    module: &crate::ir::module::IrModule,
) -> SpeculationSafeGlobals {
    let redirected: FxHashSet<&str> = module
        .aliases
        .iter()
        .flat_map(|(name, target, _)| [name.as_str(), target.as_str()])
        .chain(
            module
                .symbol_attrs
                .iter()
                .filter(|(_, weak, _)| *weak)
                .map(|(name, _, _)| name.as_str()),
        )
        .collect();
    let defined: FxHashSet<&str> = module.globals.iter().map(|g| g.name.as_str()).collect();
    let declared_only = module
        .extern_data_sizes
        .iter()
        .filter(|(name, _)| !defined.contains(name.as_str()) && !redirected.contains(name.as_str()))
        .map(|(name, &size)| (name.clone(), size));
    module
        .globals
        .iter()
        .filter(|g| {
            !g.is_weak && !g.is_thread_local && g.size > 0 && !redirected.contains(g.name.as_str())
        })
        .map(|g| (g.name.clone(), g.size))
        .chain(declared_only)
        .collect()
}

/// `value -> (symbol, constant byte offset)` for every `GlobalAddr` of a
/// speculation-safe symbol and every constant-offset GEP chain from one.
fn speculation_safe_addresses<'a>(
    func: &IrFunction,
    safe_globals: &'a SpeculationSafeGlobals,
) -> FxHashMap<u32, (&'a str, usize, i64)> {
    let mut map: FxHashMap<u32, (&'a str, usize, i64)> = FxHashMap::default();
    if safe_globals.is_empty() {
        return map;
    }
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::GlobalAddr { dest, name } = inst {
                if let Some((key, &size)) = safe_globals.get_key_value(name) {
                    map.insert(dest.0, (key.as_str(), size, 0));
                }
            }
        }
    }
    // GEP chains may be listed before their base in block order; iterate to
    // a fixpoint (each round adds at least one value or stops).
    loop {
        let mut grew = false;
        for block in &func.blocks {
            for inst in &block.instructions {
                if let Instruction::GetElementPtr {
                    dest,
                    base,
                    offset: Operand::Const(c),
                    ..
                } = inst
                {
                    if map.contains_key(&dest.0) {
                        continue;
                    }
                    let (Some(&(name, size, off)), Some(delta)) = (map.get(&base.0), c.to_i64())
                    else {
                        continue;
                    };
                    if let Some(total) = off.checked_add(delta) {
                        map.insert(dest.0, (name, size, total));
                        grew = true;
                    }
                }
            }
        }
        if !grew {
            return map;
        }
    }
}

/// `value -> (object_size, constant byte offset)` for every non-volatile
/// `Alloca` and every constant-offset GEP chain from one. A bounded access
/// through such a pointer cannot fault (the frame slot exists for the whole
/// function), so it is speculation-safe exactly like the bounded
/// defined-global accesses in [`speculation_safe_addresses`].
fn speculation_safe_alloca_addresses(func: &IrFunction) -> FxHashMap<u32, (i64, i64)> {
    let mut map: FxHashMap<u32, (i64, i64)> = FxHashMap::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::Alloca {
                dest,
                size,
                volatile: false,
                semantic_volatile: false,
                ..
            } = inst
            {
                map.insert(dest.0, (*size as i64, 0));
            }
        }
    }
    // GEP chains may be listed before their base in block order; iterate to
    // a fixpoint (each round adds at least one value or stops).
    loop {
        let mut grew = false;
        for block in &func.blocks {
            for inst in &block.instructions {
                if let Instruction::GetElementPtr {
                    dest,
                    base,
                    offset: Operand::Const(c),
                    ..
                } = inst
                {
                    if map.contains_key(&dest.0) {
                        continue;
                    }
                    let (Some(&(size, off)), Some(delta)) = (map.get(&base.0), c.to_i64()) else {
                        continue;
                    };
                    let Some(total) = off.checked_add(delta) else {
                        continue;
                    };
                    map.insert(dest.0, (size, total));
                    grew = true;
                }
            }
        }
        if !grew {
            return map;
        }
    }
}

fn hoist_loop_invariants_with(
    func: &mut IrFunction,
    natural_loop: &NaturalLoop,
    preds: &analysis::FlatAdj,
    dom: &analysis::DomTree,
    alloca_info: &AllocaAnalysis,
    safe_globals: &SpeculationSafeGlobals,
) -> usize {
    let safe_addresses = speculation_safe_addresses(func, safe_globals);
    let safe_alloca_addresses = speculation_safe_alloca_addresses(func);
    let header = natural_loop.header;

    // Find the preheader: the single predecessor of the header outside the loop.
    let preheader = loop_analysis::find_preheader(header, &natural_loop.body, preds);
    let preheader = match preheader {
        Some(ph) => ph,
        None => return 0, // No suitable preheader found
    };

    // A *dedicated* preheader has the loop header as its ONLY successor
    // (unconditional branch). Hoisting a potentially-faulting load into a
    // NON-dedicated preheader executes it on paths that never enter the
    // loop — speculation across the very guard that makes the load legal.
    //
    // Miscompile this gate fixes (SQLite 3.53.4 jsonCacheSearch, inlined
    // into jsonParseFuncArg; speedtest1 --testset json SIGSEGV):
    //
    //   p = sqlite3_get_auxdata(ctx, JSON_CACHE_ID);
    //   if( p==0 ) return 0;
    //   for(i=0; i<p->nUsed; i++) ...
    //
    // The `if(p==0)` block is the unique loop predecessor, so it *is* the
    // preheader — but it branches both into the loop and to the early
    // return. Hoisting the `p->nUsed` load to its end dereferenced NULL
    // whenever the cache was empty.
    //
    // Loads that are provably dereferenceable regardless of the guard
    // (allocas and direct data-symbol globals) remain hoistable into
    // non-dedicated preheaders; only the derived-pointer path (call
    // results, params, GEP chains — anything that can fault) requires the
    // dedicated shape.
    let preheader_is_dedicated =
        preheader_always_enters_header(func, preheader, header, preds, dom);

    // Build the set of Value IDs defined inside the loop.
    // InlineAsm outputs are included: after mem2reg promotion, InlineAsm output
    // pointers become fresh SSA values that define new values, but
    // Instruction::dest() returns None for InlineAsm, so we must add them
    // explicitly to prevent LICM from hoisting uses of those values.
    let mut loop_defined: FxHashSet<u32> = FxHashSet::default();
    for &block_idx in &natural_loop.body {
        if block_idx < func.blocks.len() {
            for inst in &func.blocks[block_idx].instructions {
                if let Some(dest) = inst.dest() {
                    loop_defined.insert(dest.0);
                }
                if let Instruction::InlineAsm { outputs, .. } = inst {
                    for (_, out_val, _) in outputs {
                        loop_defined.insert(out_val.0);
                    }
                }
            }
        }
    }

    // Build a set of Value IDs that point to global memory — this includes
    // direct GlobalAddr instructions AND any GetElementPtr that derives a
    // pointer from a GlobalAddr (transitively). Stores through any of these
    // pointers can modify global variables, so they must be tracked to prevent
    // incorrect hoisting of global loads.
    //
    // IMPORTANT: Multiple GlobalAddr instructions for the same symbol get different
    // Value IDs. We canonicalize them so that stores through one GlobalAddr for "perm"
    // correctly block loads through a different GlobalAddr for "perm".
    let mut global_addr_values: FxHashSet<u32> = FxHashSet::default();
    let mut root_global_addr_values: FxHashSet<u32> = FxHashSet::default();
    let mut probe_word_global_values: FxHashSet<u32> = FxHashSet::default();
    for block in func.blocks.iter() {
        for inst in &block.instructions {
            if let Instruction::GlobalAddr { dest, name } = inst {
                global_addr_values.insert(dest.0);
                root_global_addr_values.insert(dest.0);
                if crate::common::cpu_probe::is_probe_word_symbol(name) {
                    probe_word_global_values.insert(dest.0);
                }
            }
        }
    }
    // Transitively include values derived from GlobalAddr: GEP results whose
    // base is a GlobalAddr-derived value, and Copy destinations whose source
    // is a GlobalAddr-derived value. Without this transitive closure, stores
    // through derived pointers (e.g., `p->j = ...` where `p = &global_struct`)
    // are not recognized as global-derived stores, causing LICM to incorrectly
    // hoist loads of globals from loops containing such stores.
    let mut changed_closure = true;
    while changed_closure {
        changed_closure = false;
        for block in func.blocks.iter() {
            for inst in &block.instructions {
                match inst {
                    Instruction::GetElementPtr { dest, base, .. } => {
                        if global_addr_values.contains(&base.0) && global_addr_values.insert(dest.0)
                        {
                            changed_closure = true;
                        }
                    }
                    Instruction::Copy {
                        dest,
                        src: Operand::Value(src_val),
                    } => {
                        if global_addr_values.contains(&src_val.0)
                            && global_addr_values.insert(dest.0)
                        {
                            changed_closure = true;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // Build a mapping from values to their base alloca (following GEP chains).
    let value_to_base_alloca = build_value_to_base_alloca(func, alloca_info);

    // Build a mapping from values to their base GlobalAddr (following GEP chains).
    // Used for precise global-store aliasing: loads from global A can be hoisted
    // even when the loop stores to a different global C.
    let value_to_base_global = build_value_to_base_global(func, &root_global_addr_values);

    // Analyze loop memory for load hoisting.
    let loop_mem = analyze_loop_memory(
        func,
        &natural_loop.body,
        alloca_info,
        &global_addr_values,
        &value_to_base_alloca,
    );
    let alias_info = build_loop_alias_info(func, natural_loop);

    // Fixed-size allocas are position-independent (see `is_hoistable`),
    // but moving one is only PROFITABLE when it unblocks an intrinsic
    // hoist: relocating an unrelated struct temporary to the preheader
    // widens its apparent live range across the whole loop, which can
    // block stack-slot coalescing wholesale (struct_copy: 94 -> 220
    // instructions at -O2 -march=x86-64-v3 when every loop alloca
    // hoists — the vector-copy-elimination gate's budget is 136).
    // Restrict alloca motion to the result slots of intrinsics that are
    // themselves hoist candidates, i.e. exactly the slots whose in-loop
    // definition would otherwise strand the intrinsic (the fail-closed
    // `dest_ptr` operand rule) in the loop.
    let mut intrinsic_slot_allocas: FxHashSet<u32> = FxHashSet::default();
    for &block_idx in &natural_loop.body {
        if block_idx >= func.blocks.len() {
            continue;
        }
        for inst in &func.blocks[block_idx].instructions {
            if let Instruction::Intrinsic {
                dest_ptr: Some(ptr),
                ..
            } = inst
            {
                if is_hoistable(inst) {
                    intrinsic_slot_allocas.insert(ptr.0);
                }
            }
        }
    }

    // Iteratively identify loop-invariant instructions.
    // An instruction is loop-invariant if:
    // 1. It is hoistable (pure, no side effects) OR it is a safe-to-hoist load
    // 2. All its Value operands are either:
    //    a. Not defined in the loop (defined outside), OR
    //    b. Already identified as loop-invariant
    let mut invariant: FxHashSet<u32> = FxHashSet::default();
    let mut hoistable_insts: Vec<(usize, usize, Instruction)> = Vec::new(); // (block_idx, inst_idx, inst)

    let mut changed = true;
    while changed {
        changed = false;
        for &block_idx in &natural_loop.body {
            if block_idx >= func.blocks.len() {
                continue;
            }
            let block = &func.blocks[block_idx];
            for (inst_idx, inst) in block.instructions.iter().enumerate() {
                let dest = match inst.dest() {
                    Some(d) => d,
                    None => continue,
                };

                // Skip if already identified as invariant
                if invariant.contains(&dest.0) {
                    continue;
                }

                // Determine if this instruction can be hoisted
                let can_hoist = if matches!(inst, Instruction::Alloca { .. })
                    && !intrinsic_slot_allocas.contains(&dest.0)
                {
                    // Legal but unprofitable: see `intrinsic_slot_allocas`.
                    false
                } else if is_hoistable(inst) {
                    // Pure instruction: check all operands are loop-invariant
                    // Use callback to avoid Vec allocation in this hot loop
                    let mut all_invariant = true;
                    for_each_hoistable_operand(inst, |val_id| {
                        if all_invariant
                            && loop_defined.contains(&val_id)
                            && !invariant.contains(&val_id)
                        {
                            all_invariant = false;
                        }
                    });
                    // For pure intrinsics: also check that pointer args don't read
                    // from allocas that are modified inside the loop. The pointer
                    // value itself may be loop-invariant (e.g., an alloca defined
                    // in the entry block), but the data at that pointer can change.
                    //
                    // Three checks are applied:
                    // 1. Direct: arg IS an alloca that's directly stored to in the loop
                    // 2. GEP-derived: arg resolves through GEP chains to a base alloca
                    //    that's modified (directly or through GEPs) in the loop
                    // 3. Address-taken: arg IS an address-taken alloca (its data can
                    //    be modified through derived pointers like GEPs whose stores
                    //    may not be directly attributed to the base alloca)
                    if all_invariant {
                        if let Instruction::Intrinsic { args, .. } = inst {
                            for arg in args {
                                if let Operand::Value(v) = arg {
                                    // Direct alloca check (original)
                                    if alloca_info.alloca_values.contains(&v.0)
                                        && loop_mem.stored_allocas.contains(&v.0)
                                    {
                                        all_invariant = false;
                                        break;
                                    }
                                    // Address-taken alloca check: if the arg is an alloca
                                    // whose address is taken (used in GEP, passed to calls),
                                    // the data it points to can be modified through derived
                                    // pointers. We must check if ANY store in the loop
                                    // could potentially modify this alloca's data.
                                    if alloca_info.alloca_values.contains(&v.0)
                                        && alloca_info.address_taken.contains(&v.0)
                                        && loop_mem.has_any_stores()
                                    {
                                        all_invariant = false;
                                        break;
                                    }
                                    // GEP-derived pointer check: resolve to base alloca
                                    // and check if that base alloca is modified in the loop
                                    // (including through other GEP-derived pointers)
                                    if let Some(&base) = value_to_base_alloca.get(&v.0) {
                                        if loop_mem.modified_base_allocas.contains(&base) {
                                            all_invariant = false;
                                            break;
                                        }
                                        // Also check if the base alloca is address-taken
                                        // and the loop has stores (which could go through
                                        // derived pointers not tracked by stored_allocas)
                                        if alloca_info.address_taken.contains(&base)
                                            && loop_mem.has_any_stores()
                                        {
                                            all_invariant = false;
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    all_invariant
                } else if let Instruction::BinOp { op, lhs, rhs, .. } = inst
                    && op.can_trap()
                {
                    // A division or remainder traps on a zero divisor and on
                    // the one quotient that overflows, so it is never
                    // speculated (`is_hoistable` keeps it out of the rule
                    // above). It moves only to a point that implies its
                    // execution, by the rule of a call nobody knows: a
                    // preheader that always enters the loop, for an
                    // instruction the first trip is certain to reach, with
                    // nothing ahead of it in its own block that can keep
                    // control from it. Then it traps in the hoisted program
                    // exactly when it trapped in the first trip of the
                    // original; what the first trip did before trapping is
                    // lost, and the program that divides by zero has no
                    // defined behaviour to lose.
                    //
                    // A top-tested loop has no such instruction outside its
                    // header's test, which is why the quotient of two
                    // loop-invariant values used to be recomputed on every
                    // trip of every `for`. Loop rotation gives the loop a
                    // preheader behind its guard, and the body's straight
                    // line of blocks then qualifies.
                    let stays_put = |operand: &Operand| match operand {
                        Operand::Const(_) => true,
                        Operand::Value(v) => {
                            !loop_defined.contains(&v.0) || invariant.contains(&v.0)
                        }
                    };
                    stays_put(lhs)
                        && stays_put(rhs)
                        && preheader_is_dedicated
                        && !may_not_reach(&func.blocks[block_idx], inst_idx)
                        && (block_idx == header
                            || loop_first_iter_reaches_block(
                                func,
                                preheader,
                                header,
                                block_idx,
                                &natural_loop.body,
                                dom,
                            ))
                } else if let Instruction::Load {
                    ptr, ty, volatile, ..
                } = inst
                {
                    // Volatile loads must execute exactly as written: hoisting
                    // one out of its loop changes the number of observable
                    // accesses (C11 5.1.2.3). Non-volatile loads also must not
                    // be speculated from a conditional loop block into the
                    // preheader: `if (p) x = *p;` inside the loop may be safe
                    // for `p == NULL`, while the hoisted load would fault
                    // before the guard (gcc.c-torture/execute/20051215-1.c).
                    // Require the load's original block to dominate every
                    // loop block, i.e. it is must-execute for any iteration.
                    //
                    // The volatility check is the FIRST arm on purpose, and it
                    // is spelled as its own branch rather than folded into the
                    // conjunction below, so that the safety condition cannot be
                    // lost by editing the dominance expression.
                    //
                    // Regression history: a debug-print refactor of this chain
                    // lost a `!*volatile` term and turned `while (!regs[4]) {}`
                    // (MMIO spin-wait) into a load-once infinite loop.  It
                    // compiled clean and *linted* clean only because
                    // `src/lib.rs` carried a crate-wide
                    // `#![allow(unused_variables, ...)]`; with that allow
                    // removed rustc reports this exact deletion at this exact
                    // line ("unused variable: `volatile` ... help: try ignoring
                    // the field: `volatile: _`").  Three independent guards now
                    // cover it: the lint, the gates below, and
                    // `scripts/check_volatile_destructuring.py`.
                    //
                    // Gates that fail when this arm is deleted (mutation-
                    // verified both directions):
                    // `tests/regression/check_volatile_spin_loop.sh`,
                    // `tests/regression/check_volatile_licm.sh`,
                    // `tests/regression/check_volatile_pointer_subscript.sh`.
                    // `check_volatile_access_semantics.sh` does NOT: it checks
                    // forwarding/CSE/DCE and cannot observe a hoist.
                    if *volatile {
                        licm_debug(|| {
                            lccc::cli::stderr_line(format_args!(
                                "[LICM] load v{} in block {} not hoisted: volatile \
                                 (hoisting would change the number of observable \
                                 accesses, C11 5.1.2.3)",
                                dest.0, block_idx
                            ))
                        });
                        false
                    } else if !(natural_loop
                        .body
                        .iter()
                        .all(|&b| dominates_block(dom, block_idx, b)))
                        && !safe_addresses.get(&ptr.0).is_some_and(|&(_, size, off)| {
                            // The whole access lies inside the object.
                            off >= 0
                                && off
                                    .checked_add(ty.size() as i64)
                                    .is_some_and(|end| end <= size as i64)
                        })
                        // A bounded access to a frame slot cannot fault
                        // either: the alloca exists for the whole function,
                        // so the load may run on iterations (or zero-trip
                        // paths) where the original would not have.
                        && !safe_alloca_addresses.get(&ptr.0).is_some_and(|&(size, off)| {
                            off >= 0
                                && off
                                    .checked_add(ty.size() as i64)
                                    .is_some_and(|end| end <= size)
                        })
                    {
                        licm_debug(|| {
                            lccc::cli::stderr_line(format_args!(
                                "[LICM] load v{} in block {} not hoisted: its block does \
                                 not dominate every loop block (block is not the header, \
                                 so the load is not must-execute)",
                                dest.0, block_idx
                            ))
                        });
                        false
                    } else {
                        is_load_hoistable(
                            ptr,
                            alloca_info,
                            &loop_mem,
                            &loop_defined,
                            &invariant,
                            &global_addr_values,
                            &root_global_addr_values,
                            &probe_word_global_values,
                            &value_to_base_global,
                            &alias_info,
                            ty.size() as i64,
                            preheader_is_dedicated,
                        )
                    }
                } else if let Instruction::Call { func: callee, info } = inst {
                    // Loop-invariant direct pure/const scalar call hoisting:
                    // -Callee must be `is_pure || is_const`, non-sret, non-variadic,
                    //  with a scalar return (`dest.is_some()`).
                    // -Every argument must be loop-invariant.
                    // -A call is never speculated: only a read-none C library
                    //  function may run on a path that skips the loop, and nothing
                    //  ahead of the call may keep control from it.
                    // -For read-only (`!info.is_const` or pointer-taking) calls:
                    //  the loop must have no stores or impure calls, the call's
                    //  block must dominate all loop blocks (or execute on the first
                    //  iteration via a dedicated preheader whose first iteration is
                    //  guaranteed to enter the call's block), and `preheader_is_dedicated`
                    //  must hold so dereferences inside the callee are never speculated
                    //  across an outer guard or a zero-trip loop.
                    let scalar_ret = info.dest.is_some()
                        && info.return_type != crate::common::types::IrType::Void
                        && !info.return_type.is_long_double()
                        && !info.return_type.is_128bit();
                    let args_invariant = info.args.iter().all(|a| match a {
                        Operand::Const(_) => true,
                        Operand::Value(v) => {
                            !loop_defined.contains(&v.0) || invariant.contains(&v.0)
                        }
                    });
                    if (info.is_pure || info.is_const)
                        && !info.is_sret
                        && !info.is_variadic
                        && scalar_ret
                        && args_invariant
                    {
                        let has_ptr_arg =
                            info.arg_types.contains(&crate::common::types::IrType::Ptr);
                        if info.is_const && !has_ptr_arg {
                            // Read-none scalar call without pointers.  It runs
                            // whenever the loop is entered if its block
                            // dominates the loop (it is the header) or the
                            // first iteration provably reaches it.
                            let runs_on_entry = natural_loop
                                .body
                                .iter()
                                .all(|&b| dominates_block(dom, block_idx, b))
                                || (preheader_is_dedicated
                                    && loop_first_iter_reaches_block(
                                        func,
                                        preheader,
                                        header,
                                        block_idx,
                                        &natural_loop.body,
                                        dom,
                                    ));
                            // A C library function that is defined for every
                            // argument (`fabs`, `sqrt`, ...) needs no more:
                            // running it early -- even on a path that skips
                            // the loop -- changes nothing.
                            //
                            // Any other callee can fault on an argument the
                            // surrounding code rules out, and "no pointer" is
                            // not "no fault": `static int quot(int a, int b)
                            // { return a / b; }` behind `if (b == 0) return
                            // -1;` was hoisted above that test and raised
                            // SIGFPE (GCC 16.2 and Clang 23.1.5 return -1).
                            // Such a call moves only to a point that implies
                            // its execution: a preheader that always enters
                            // the loop, with nothing ahead of the call in its
                            // own block that can keep control from it.
                            runs_on_entry
                                && (call_may_be_speculated(callee, info)
                                    || (preheader_is_dedicated
                                        && !may_not_reach(&func.blocks[block_idx], inst_idx)))
                        } else {
                            preheader_is_dedicated
                                && !loop_mem.has_calls
                                && !loop_mem.has_any_stores()
                                && !may_not_reach(&func.blocks[block_idx], inst_idx)
                                && loop_first_iter_reaches_block(
                                    func,
                                    preheader,
                                    header,
                                    block_idx,
                                    &natural_loop.body,
                                    dom,
                                )
                        }
                    } else {
                        false
                    }
                } else if let Instruction::Intrinsic {
                    dest_ptr: None,
                    op,
                    args,
                    ..
                } = inst
                    && let Some((false, bytes, base, index, disp)) =
                        alias::vec_intrinsic_access(op, args)
                {
                    let op_invariant = |opnd: &Operand| match opnd {
                        Operand::Const(_) => true,
                        Operand::Value(v) => {
                            !loop_defined.contains(&v.0) || invariant.contains(&v.0)
                        }
                    };
                    let must_execute = natural_loop
                        .body
                        .iter()
                        .all(|&b| dominates_block(dom, block_idx, b));
                    let bounded_base = match (base, index) {
                        (Operand::Value(ptr), Operand::Const(idx_c)) => {
                            let off_add = idx_c.to_i64().and_then(|c| c.checked_add(disp));
                            off_add.is_some_and(|delta| {
                                safe_addresses.get(&ptr.0).is_some_and(|&(_, size, off)| {
                                    off.checked_add(delta).is_some_and(|start| {
                                        start >= 0
                                            && start
                                                .checked_add(bytes)
                                                .is_some_and(|end| end <= size as i64)
                                    })
                                }) || safe_alloca_addresses.get(&ptr.0).is_some_and(
                                    |&(size, off)| {
                                        off.checked_add(delta).is_some_and(|start| {
                                            start >= 0
                                                && start
                                                    .checked_add(bytes)
                                                    .is_some_and(|end| end <= size)
                                        })
                                    },
                                )
                            })
                        }
                        _ => false,
                    };
                    let dedicated_or_root = preheader_is_dedicated
                        || (bounded_base
                            && matches!(base, Operand::Value(ptr) if root_global_addr_values.contains(&ptr.0) || alloca_info.alloca_values.contains(&ptr.0)));
                    args.iter().all(op_invariant)
                        && ((must_execute && !may_not_reach(&func.blocks[block_idx], inst_idx))
                            || bounded_base)
                        && dedicated_or_root
                        && std::env::var_os("CCC_NO_LICM_ALIAS").is_none()
                        && !loop_mem.has_calls
                        && alias_info.complete
                        && (alias_info.stores.is_empty()
                            || alias_info.vec_loads.get(&dest.0).is_some_and(|(vf, vsz)| {
                                alias_info.stores.iter().all(|(sf, ssz)| {
                                    alias::forms_disjoint(vf, *vsz, sf, *ssz, true)
                                })
                            }))
                } else {
                    false
                };

                if can_hoist {
                    invariant.insert(dest.0);
                    hoistable_insts.push((block_idx, inst_idx, inst.clone()));
                    changed = true;
                }
            }
        }
    }

    if hoistable_insts.is_empty() {
        return 0;
    }

    // Record original locations before consuming the candidates into the
    // topologically sorted insertion slice. No IR mutation occurs yet.
    let mut to_remove: FxHashMap<usize, FxHashSet<usize>> = FxHashMap::default();
    for &(block_idx, inst_idx, _) in &hoistable_insts {
        to_remove.entry(block_idx).or_default().insert(inst_idx);
    }

    // Sort by (block_idx in RPO order, then inst_idx) to preserve def-before-use.
    hoistable_insts.sort_by_key(|&(block_idx, inst_idx, _)| (block_idx, inst_idx));

    // Deduplicate: if the same instruction was found multiple times (shouldn't happen
    // with our algorithm, but be safe), keep only the first occurrence.
    let mut seen_dests: FxHashSet<u32> = FxHashSet::default();
    let mut unique_insts: Vec<Instruction> = Vec::new();
    for (_, _, inst) in hoistable_insts {
        if let Some(dest) = inst.dest() {
            if seen_dests.insert(dest.0) {
                unique_insts.push(inst);
            }
        } else {
            unique_insts.push(inst);
        }
    }

    let num_hoisted = unique_insts.len();

    // Topologically sort: if instruction A defines a value used by instruction B,
    // A must come before B in the preheader.
    let sorted = topological_sort_instructions(unique_insts);

    if preheader >= func.blocks.len() {
        return 0;
    }

    // Compute a legal insertion interval before mutating the loop. Existing
    // preheader definitions consumed by the hoisted slice form the lower
    // bound; existing uses of hoisted destinations form the upper bound. If
    // the bounds cross, preserving the preheader's existing order and SSA
    // dependencies is impossible, so reject the transformation unchanged.
    let hoisted_dests: FxHashSet<u32> = sorted
        .iter()
        .filter_map(|instruction| instruction.dest().map(|dest| dest.0))
        .collect();
    let mut needed_existing_values = FxHashSet::default();
    for instruction in &sorted {
        instruction.for_each_used_value(|value| {
            if !hoisted_dests.contains(&value) {
                needed_existing_values.insert(value);
            }
        });
    }
    let preheader_instructions = &func.blocks[preheader].instructions;
    let earliest_existing_use = preheader_instructions.iter().position(|instruction| {
        let mut uses_hoisted = false;
        instruction.for_each_used_value(|value| {
            uses_hoisted |= hoisted_dests.contains(&value);
        });
        uses_hoisted
    });
    let latest_needed_definition = preheader_instructions
        .iter()
        .enumerate()
        .filter_map(|(index, instruction)| {
            instruction
                .dest()
                .filter(|dest| needed_existing_values.contains(&dest.0))
                .map(|_| index)
        })
        .max();
    let lower_bound = latest_needed_definition.map_or(0, |index| index + 1);
    let insert_pos = earliest_existing_use.unwrap_or(preheader_instructions.len());
    if lower_bound > insert_pos {
        return 0;
    }

    // Only now is it safe to remove the originals. Deferring mutation until
    // after the legality proof makes failure atomic.
    for (&block_idx, indices) in &to_remove {
        if block_idx < func.blocks.len() {
            let block = &mut func.blocks[block_idx];
            let mut new_instructions = Vec::with_capacity(block.instructions.len());
            let (old_spans, old_ids) = block.take_parallel_debug();
            let spans_in_lockstep = !old_spans.is_empty();
            let ids_in_lockstep = !old_ids.is_empty();
            let mut new_spans = if spans_in_lockstep {
                Vec::with_capacity(old_spans.len())
            } else {
                Vec::new()
            };
            let mut new_ids = if ids_in_lockstep {
                Vec::with_capacity(old_ids.len())
            } else {
                Vec::new()
            };
            for (index, instruction) in block.instructions.drain(..).enumerate() {
                if !indices.contains(&index) {
                    new_instructions.push(instruction);
                    if spans_in_lockstep {
                        new_spans.push(old_spans[index]);
                    }
                    if ids_in_lockstep {
                        new_ids.push(old_ids[index]);
                    }
                }
            }
            block.instructions = new_instructions;
            block.source_spans = new_spans;
            block.source_inline_ids = new_ids;
        }
    }

    let preheader_block = &mut func.blocks[preheader];
    let tail = preheader_block.instructions.split_off(insert_pos);
    preheader_block.instructions.extend(sorted);
    preheader_block.instructions.extend(tail);
    // Moving instructions across blocks destroys the one-to-one source-span
    // mapping. An empty vector is the established representation for
    // unavailable per-instruction locations and is safer than stale indices.
    if !preheader_block.source_spans.is_empty() {
        preheader_block.source_spans.clear();
    }
    // Provenance travels with spans; a preheader whose span table is dropped
    // must not keep a stale inline-id array (the verifier rejects nonempty ids
    // without parallel spans/instructions).
    preheader_block.source_inline_ids.clear();

    num_hoisted
}

/// Topologically sort instructions so that definitions come before uses.
/// This ensures SSA correctness in the preheader.
fn topological_sort_instructions(mut insts: Vec<Instruction>) -> Vec<Instruction> {
    if insts.len() <= 1 {
        return insts;
    }

    // Build a map from dest value ID to index in insts
    let mut def_to_idx: FxHashMap<u32, usize> = FxHashMap::default();
    for (i, inst) in insts.iter().enumerate() {
        if let Some(dest) = inst.dest() {
            def_to_idx.insert(dest.0, i);
        }
    }

    // Build dependency edges: inst[i] depends on inst[j] if inst[i] uses a value defined by inst[j]
    let n = insts.len();
    let mut in_degree = vec![0u32; n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];

    for (i, inst) in insts.iter().enumerate() {
        for_each_hoistable_operand(inst, |val_id| {
            if let Some(&def_idx) = def_to_idx.get(&val_id) {
                if def_idx != i {
                    dependents[def_idx].push(i);
                    in_degree[i] += 1;
                }
            }
        });
    }

    // Kahn's algorithm
    let mut queue: Vec<usize> = Vec::new();
    for i in 0..n {
        if in_degree[i] == 0 {
            queue.push(i);
        }
    }

    let mut order: Vec<usize> = Vec::with_capacity(n);
    while let Some(idx) = queue.pop() {
        order.push(idx);
        for &dep in &dependents[idx] {
            in_degree[dep] -= 1;
            if in_degree[dep] == 0 {
                queue.push(dep);
            }
        }
    }

    // If there's a cycle (shouldn't happen in SSA), fall back to original order
    if order.len() != n {
        return insts;
    }

    // Reorder instructions according to topological order.
    // Use Option slots to allow taking ownership from arbitrary positions.
    let mut result = Vec::with_capacity(n);
    let mut slots: Vec<Option<Instruction>> = insts.drain(..).map(Some).collect();
    for &idx in &order {
        if let Some(inst) = slots[idx].take() {
            result.push(inst);
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::types::{AddressSpace, IrType};
    use crate::ir::reexports::{BasicBlock, BlockId, IrBinOp, IrCmpOp, IrConst};

    #[test]
    fn declared_externs_are_speculation_safe_under_the_definition_rules() {
        use crate::ir::reexports::{GlobalInit, IrGlobal};
        let global = |name: &str, weak: bool, tls: bool| IrGlobal {
            name: name.to_string(),
            ty: IrType::I32,
            size: 4,
            align: 4,
            init: GlobalInit::Zero,
            is_static: false,
            is_extern: tls,
            is_common: false,
            section: None,
            is_weak: weak,
            visibility: None,
            has_explicit_align: false,
            is_const: false,
            is_used: false,
            is_retain: false,
            is_nocommon: false,
            is_thread_local: tls,
        };
        let mut module = crate::ir::module::IrModule::new();
        // Defined: plain (safe), weak and thread-local (refused). The weak
        // and TLS names are also declared `extern`, which must not readmit
        // them.
        module.globals = vec![
            global("G", false, false),
            global("DW", true, false),
            global("T", false, true),
        ];
        for (name, size) in [("E", 4), ("A", 40), ("DW", 4), ("T", 4), ("W", 4), ("R", 4)] {
            module.extern_data_sizes.insert(name.to_string(), size);
        }
        // `extern int W __attribute__((weak));` / `#pragma weak W`, and a
        // `redefine_extname`/alias name.
        module.symbol_attrs.push(("W".to_string(), true, None));
        module
            .aliases
            .push(("R".to_string(), "R2".to_string(), false));
        let safe = speculation_safe_globals(&module);
        let mut names: Vec<_> = safe.iter().map(|(n, &s)| (n.as_str(), s)).collect();
        names.sort_unstable();
        assert_eq!(names, [("A", 40), ("E", 4), ("G", 4)]);
    }

    /// Helper to create a simple loop: preheader -> header -> body -> header, header -> exit
    fn make_loop_func() -> IrFunction {
        let mut func = IrFunction::new("test_loop".to_string(), IrType::I32, vec![], false);

        // Block 0 (preheader): i = 0, n = 10
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::Copy {
                    dest: Value(0),
                    src: Operand::Const(IrConst::I32(0)),
                },
                Instruction::Copy {
                    dest: Value(1),
                    src: Operand::Const(IrConst::I32(10)),
                },
            ],
            terminator: Terminator::Branch(BlockId(1)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        // Block 1 (header): phi for i, check i < n
        func.blocks.push(BasicBlock {
            label: BlockId(1),
            instructions: vec![
                Instruction::Phi {
                    dest: Value(2),
                    ty: IrType::I32,
                    incoming: vec![
                        (Operand::Value(Value(0)), BlockId(0)),
                        (Operand::Value(Value(5)), BlockId(2)),
                    ],
                },
                Instruction::Cmp {
                    dest: Value(3),
                    op: IrCmpOp::Slt,
                    lhs: Operand::Value(Value(2)),
                    rhs: Operand::Value(Value(1)),
                    ty: IrType::I32,
                },
            ],
            terminator: Terminator::CondBranch {
                cond: Operand::Value(Value(3)),
                true_label: BlockId(2),
                false_label: BlockId(3),
            },
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        // Block 2 (body): loop-invariant computation (n * 4), then i++
        func.blocks.push(BasicBlock {
            label: BlockId(2),
            instructions: vec![
                // n * 4 is loop-invariant (both n=Value(1) and 4 are outside loop)
                Instruction::BinOp {
                    dest: Value(4),
                    op: IrBinOp::Mul,
                    lhs: Operand::Value(Value(1)),
                    rhs: Operand::Const(IrConst::I32(4)),
                    ty: IrType::I32,
                },
                // i + 1 is NOT loop-invariant (uses i = Value(2) which is a phi)
                Instruction::BinOp {
                    dest: Value(5),
                    op: IrBinOp::Add,
                    lhs: Operand::Value(Value(2)),
                    rhs: Operand::Const(IrConst::I32(1)),
                    ty: IrType::I32,
                },
            ],
            terminator: Terminator::Branch(BlockId(1)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        // Block 3 (exit)
        func.blocks.push(BasicBlock {
            label: BlockId(3),
            instructions: vec![],
            terminator: Terminator::Return(Some(Operand::Value(Value(4)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        func.next_value_id = 6;
        func
    }

    #[test]
    fn every_args_writer_blocks_both_licm_memory_models() {
        let mut ops = crate::ir::intrinsics::VECTOR_STORES.to_vec();
        ops.extend([
            IntrinsicOp::StrictRecipMulAddF64x4,
            IntrinsicOp::StrictRecipMulAddPackedF64x4,
            IntrinsicOp::StrictRecipMulAddPackedF64x8,
        ]);
        for op in ops {
            let mut func = make_loop_func();
            func.blocks[2].instructions.push(Instruction::Intrinsic {
                dest: None,
                op,
                dest_ptr: None,
                args: vec![Operand::Value(Value(99)); 8],
            });
            let cfg = analysis::CfgAnalysis::build(&func);
            let loops = loop_analysis::find_natural_loops(
                func.blocks.len(),
                &cfg.preds,
                &cfg.succs,
                &cfg.idom,
            );
            let info = analyze_allocas(&func);
            let memory = analyze_loop_memory(
                &func,
                &loops[0].body,
                &info,
                &FxHashSet::default(),
                &FxHashMap::default(),
            );
            assert!(memory.has_calls, "{op:?}: unmodeled write is a barrier");
            assert!(!build_loop_alias_info(&func, &loops[0]).complete, "{op:?}");
        }
    }

    #[test]
    fn atomic_increment_is_not_an_empty_precise_store_set() {
        let mut func = make_loop_func();
        func.blocks[2].instructions.push(Instruction::AtomicInc {
            ptr: Operand::Value(Value(99)),
            offset: 0,
            ty: IrType::I32,
            ordering: crate::ir::reexports::AtomicOrdering::SeqCst,
        });
        let cfg = analysis::CfgAnalysis::build(&func);
        let loops =
            loop_analysis::find_natural_loops(func.blocks.len(), &cfg.preds, &cfg.succs, &cfg.idom);
        assert!(!build_loop_alias_info(&func, &loops[0]).complete);
    }

    #[test]
    fn inline_asm_outputs_keep_derived_global_writes_visible() {
        let mut func = make_loop_func();
        func.blocks[0].instructions.extend([
            Instruction::GlobalAddr {
                dest: Value(98),
                name: "g".into(),
            },
            Instruction::Copy {
                dest: Value(99),
                src: Operand::Value(Value(98)),
            },
        ]);
        func.blocks[2].instructions.push(Instruction::InlineAsm {
            template: String::new(),
            outputs: vec![("=r".into(), Value(99), None)],
            inputs: vec![],
            clobbers: vec![],
            operand_types: vec![IrType::I32],
            goto_labels: vec![],
            input_symbols: vec![],
            seg_overrides: vec![AddressSpace::Default],
        });
        let info = analyze_allocas(&func);
        let memory = analyze_loop_memory(
            &func,
            &FxHashSet::from_iter([1, 2]),
            &info,
            &FxHashSet::from_iter([98]),
            &FxHashMap::default(),
        );
        assert!(memory.stored_global_bases.contains(&98));
    }

    #[test]
    fn acquire_load_and_fences_block_ordinary_load_motion() {
        let ops = [
            Instruction::AtomicLoad {
                dest: Value(99),
                ptr: Operand::Value(Value(98)),
                ty: IrType::I32,
                ordering: crate::ir::reexports::AtomicOrdering::Acquire,
            },
            Instruction::Fence {
                ordering: crate::ir::reexports::AtomicOrdering::SeqCst,
            },
            Instruction::Intrinsic {
                dest: None,
                op: IntrinsicOp::Mfence,
                dest_ptr: None,
                args: vec![],
            },
        ];
        for inst in ops {
            let mut func = make_loop_func();
            func.blocks[2].instructions.push(inst);
            let cfg = analysis::CfgAnalysis::build(&func);
            let loops = loop_analysis::find_natural_loops(
                func.blocks.len(),
                &cfg.preds,
                &cfg.succs,
                &cfg.idom,
            );
            let info = analyze_allocas(&func);
            assert!(
                analyze_loop_memory(
                    &func,
                    &loops[0].body,
                    &info,
                    &FxHashSet::default(),
                    &FxHashMap::default()
                )
                .has_calls
            );
            assert!(!build_loop_alias_info(&func, &loops[0]).complete);
        }
    }

    #[test]
    fn test_find_natural_loops() {
        let func = make_loop_func();
        let label_to_idx = analysis::build_label_map(&func);
        let (preds, succs) = analysis::build_cfg(&func, &label_to_idx);
        let idom = analysis::compute_dominators(func.blocks.len(), &preds, &succs);
        let loops = loop_analysis::find_natural_loops(func.blocks.len(), &preds, &succs, &idom);

        assert_eq!(loops.len(), 1);
        assert_eq!(loops[0].header, 1); // header is block 1
        assert!(loops[0].body.contains(&1)); // header in body
        assert!(loops[0].body.contains(&2)); // loop body block in body
        assert!(!loops[0].body.contains(&0)); // preheader not in body
        assert!(!loops[0].body.contains(&3)); // exit not in body
    }

    #[test]
    fn test_licm_hoists_invariant() {
        let mut func = make_loop_func();
        let alloca_info = analyze_allocas(&func);
        let label_to_idx = analysis::build_label_map(&func);
        let (preds, succs) = analysis::build_cfg(&func, &label_to_idx);
        let idom = analysis::compute_dominators(func.blocks.len(), &preds, &succs);
        let loops = loop_analysis::find_natural_loops(func.blocks.len(), &preds, &succs, &idom);

        let hoisted = hoist_loop_invariants(&mut func, &loops[0], &preds, &idom, &alloca_info);

        // n * 4 should be hoisted (1 instruction)
        assert_eq!(hoisted, 1);

        // The preheader (block 0) should now have 3 instructions
        assert_eq!(func.blocks[0].instructions.len(), 3);

        // The loop body (block 2) should have only i+1 (the non-invariant)
        assert_eq!(func.blocks[2].instructions.len(), 1);

        // Check that the hoisted instruction is the multiply
        let last_preheader_inst = func.blocks[0].instructions.last().unwrap();
        match last_preheader_inst {
            Instruction::BinOp {
                op: IrBinOp::Mul, ..
            } => {} // correct
            other => panic!("Expected BinOp::Mul, got {:?}", other),
        }
    }

    /// The simd_crc_adler dominance regression (CCC_VERIFY_IR): a pure
    /// intrinsic whose `dest_ptr` names an IN-LOOP alloca used to hoist
    /// alone — `Setzero128 { dest_ptr: %slot, args: [] }` reported zero
    /// operands, moved to the preheader, and left `Alloca %slot` behind in
    /// the body (`v37`/`v44` used in block #0, defined in block #2).  With
    /// `dest_ptr` in the operand walk AND fixed-size allocas hoistable,
    /// BOTH move, slot before intrinsic, reproducing the previous codegen
    /// with valid SSA.
    #[test]
    fn intrinsic_result_slot_hoists_with_its_alloca() {
        let mut func = make_loop_func();
        // Body gains: slot = alloca 16; Setzero128 dest_ptr=slot.
        func.blocks[2].instructions.insert(
            0,
            Instruction::Alloca {
                dest: Value(6),
                ty: IrType::Ptr,
                size: 16,
                align: 16,
                volatile: false,
                semantic_volatile: false,
            },
        );
        func.blocks[2].instructions.insert(
            1,
            Instruction::Intrinsic {
                dest: Some(Value(7)),
                op: IntrinsicOp::Setzero128,
                dest_ptr: Some(Value(6)),
                args: vec![],
            },
        );
        func.next_value_id = 8;
        let alloca_info = analyze_allocas(&func);
        let label_to_idx = analysis::build_label_map(&func);
        let (preds, succs) = analysis::build_cfg(&func, &label_to_idx);
        let idom = analysis::compute_dominators(func.blocks.len(), &preds, &succs);
        let loops = loop_analysis::find_natural_loops(func.blocks.len(), &preds, &succs, &idom);

        let hoisted = hoist_loop_invariants(&mut func, &loops[0], &preds, &idom, &alloca_info);

        // alloca + setzero + the invariant multiply all hoist.
        assert_eq!(hoisted, 3, "expected alloca, Setzero128 and n*4 to hoist");
        let pre = &func.blocks[0].instructions;
        let alloca_pos = pre
            .iter()
            .position(|i| matches!(i, Instruction::Alloca { dest, .. } if dest.0 == 6))
            .expect("alloca must be in the preheader");
        let zero_pos = pre
            .iter()
            .position(|i| matches!(i, Instruction::Intrinsic { dest_ptr: Some(p), .. } if p.0 == 6))
            .expect("Setzero128 must be in the preheader");
        assert!(
            alloca_pos < zero_pos,
            "slot definition must precede the intrinsic that writes it \
             (def-dominates-use in the preheader)"
        );
    }

    /// Fail-closed half of the same fix: when the result slot CANNOT hoist
    /// (its address derives from the induction variable), the intrinsic
    /// must stay in the loop rather than hoist above the slot definition.
    #[test]
    fn intrinsic_with_variant_result_slot_stays_in_the_loop() {
        let mut func = make_loop_func();
        // Entry gains a 64-byte arena alloca the body indexes by the IV.
        func.blocks[0].instructions.push(Instruction::Alloca {
            dest: Value(6),
            ty: IrType::Ptr,
            size: 64,
            align: 16,
            volatile: false,
            semantic_volatile: false,
        });
        // Body: slot = gep(arena, i) — IV-dependent, NOT invariant — then
        // Setzero128 dest_ptr=slot.
        func.blocks[2].instructions.insert(
            0,
            Instruction::GetElementPtr {
                dest: Value(7),
                base: Value(6),
                offset: Operand::Value(Value(2)),
                ty: IrType::Ptr,
            },
        );
        func.blocks[2].instructions.insert(
            1,
            Instruction::Intrinsic {
                dest: Some(Value(8)),
                op: IntrinsicOp::Setzero128,
                dest_ptr: Some(Value(7)),
                args: vec![],
            },
        );
        func.next_value_id = 9;
        let alloca_info = analyze_allocas(&func);
        let label_to_idx = analysis::build_label_map(&func);
        let (preds, succs) = analysis::build_cfg(&func, &label_to_idx);
        let idom = analysis::compute_dominators(func.blocks.len(), &preds, &succs);
        let loops = loop_analysis::find_natural_loops(func.blocks.len(), &preds, &succs, &idom);

        let hoisted = hoist_loop_invariants(&mut func, &loops[0], &preds, &idom, &alloca_info);

        // Only the invariant multiply hoists; the GEP and the intrinsic stay.
        assert_eq!(hoisted, 1, "only n*4 may hoist");
        assert!(
            func.blocks[2]
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Intrinsic { dest_ptr: Some(p), .. } if p.0 == 7)),
            "the intrinsic must remain in the loop body with its variant slot"
        );
        assert!(
            !func.blocks[0]
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Intrinsic { .. })),
            "no intrinsic may reach the preheader (pre-fix behaviour hoisted it)"
        );
    }

    /// Profitability half of the alloca-hoist rule: a loop alloca that is
    /// NOT the result slot of a hoist-candidate intrinsic stays in the
    /// body.  Hoisting it is position-independently legal, but widening
    /// an unrelated temporary's apparent live range across the loop can
    /// block stack-slot coalescing wholesale (struct_copy regressed
    /// 94 -> 220 instructions, blowing the vector-copy-elimination
    /// budget of 136, when every loop alloca hoisted).
    #[test]
    fn plain_loop_alloca_is_not_hoisted() {
        let mut func = make_loop_func();
        func.blocks[2].instructions.insert(
            0,
            Instruction::Alloca {
                dest: Value(6),
                ty: IrType::Ptr,
                size: 48,
                align: 16,
                volatile: false,
                semantic_volatile: false,
            },
        );
        func.next_value_id = 7;
        let alloca_info = analyze_allocas(&func);
        let label_to_idx = analysis::build_label_map(&func);
        let (preds, succs) = analysis::build_cfg(&func, &label_to_idx);
        let idom = analysis::compute_dominators(func.blocks.len(), &preds, &succs);
        let loops = loop_analysis::find_natural_loops(func.blocks.len(), &preds, &succs, &idom);

        let hoisted = hoist_loop_invariants(&mut func, &loops[0], &preds, &idom, &alloca_info);

        // Only the invariant multiply hoists; the bare alloca stays put.
        assert_eq!(hoisted, 1, "only n*4 may hoist");
        assert!(
            func.blocks[2]
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Alloca { dest, .. } if dest.0 == 6)),
            "a plain loop alloca (no intrinsic result slot) must stay in the body"
        );
    }

    #[test]
    fn test_licm_inserts_hoisted_def_before_existing_preheader_use() {
        let mut func = make_loop_func();
        func.blocks[0].instructions.push(Instruction::BinOp {
            dest: Value(6),
            op: IrBinOp::Add,
            lhs: Operand::Value(Value(4)),
            rhs: Operand::Const(IrConst::I32(1)),
            ty: IrType::I32,
        });
        func.next_value_id = 7;

        let alloca_info = analyze_allocas(&func);
        let labels = analysis::build_label_map(&func);
        let (preds, succs) = analysis::build_cfg(&func, &labels);
        let idom = analysis::compute_dominators(func.blocks.len(), &preds, &succs);
        let loops = loop_analysis::find_natural_loops(func.blocks.len(), &preds, &succs, &idom);
        assert_eq!(
            hoist_loop_invariants(&mut func, &loops[0], &preds, &idom, &alloca_info),
            1
        );

        let def = func.blocks[0]
            .instructions
            .iter()
            .position(|instruction| instruction.dest() == Some(Value(4)))
            .unwrap();
        let use_site = func.blocks[0]
            .instructions
            .iter()
            .position(|instruction| instruction.dest() == Some(Value(6)))
            .unwrap();
        assert!(
            def < use_site,
            "hoisted definition must dominate existing use"
        );
    }

    #[test]
    fn test_licm_rejects_crossed_preheader_dependency_bounds_atomically() {
        let mut func = make_loop_func();
        // Existing use of the candidate precedes the preheader definition that
        // the candidate itself needs: no order-preserving insertion exists.
        func.blocks[0].instructions.insert(
            0,
            Instruction::BinOp {
                dest: Value(6),
                op: IrBinOp::Add,
                lhs: Operand::Value(Value(4)),
                rhs: Operand::Const(IrConst::I32(1)),
                ty: IrType::I32,
            },
        );
        func.next_value_id = 7;
        let before = format!("{:?}", func.blocks);

        let alloca_info = analyze_allocas(&func);
        let labels = analysis::build_label_map(&func);
        let (preds, succs) = analysis::build_cfg(&func, &labels);
        let idom = analysis::compute_dominators(func.blocks.len(), &preds, &succs);
        let loops = loop_analysis::find_natural_loops(func.blocks.len(), &preds, &succs, &idom);
        assert_eq!(
            hoist_loop_invariants(&mut func, &loops[0], &preds, &idom, &alloca_info),
            0
        );
        assert_eq!(
            format!("{:?}", func.blocks),
            before,
            "failed hoist mutated IR"
        );
    }

    #[test]
    fn test_topological_sort() {
        // a = 1 + 2, b = a + 3 -> b depends on a, so a must come first
        let insts = vec![
            Instruction::BinOp {
                dest: Value(10),
                op: IrBinOp::Add,
                lhs: Operand::Value(Value(5)), // uses value defined by second inst
                rhs: Operand::Const(IrConst::I32(3)),
                ty: IrType::I32,
            },
            Instruction::BinOp {
                dest: Value(5),
                op: IrBinOp::Add,
                lhs: Operand::Const(IrConst::I32(1)),
                rhs: Operand::Const(IrConst::I32(2)),
                ty: IrType::I32,
            },
        ];

        let sorted = topological_sort_instructions(insts);
        // Value(5) should come before Value(10)
        assert_eq!(sorted[0].dest(), Some(Value(5)));
        assert_eq!(sorted[1].dest(), Some(Value(10)));
    }

    #[test]
    fn test_licm_hoists_load_from_unmodified_alloca() {
        // Test: load from alloca that is NOT address-taken and NOT stored to
        // in the loop should be hoisted.
        //
        // entry:
        //   %0 = alloca i32       (parameter alloca for 'n')
        //   store 42, %0          (initial parameter store)
        //   br loop_header
        //
        // loop_header:
        //   %2 = phi [%init, entry], [%5, body]
        //   %3 = load %0          (load from alloca - HOISTED)
        //   %cmp = cmp slt %2, %3
        //   br %cmp, body, exit
        //
        // body:
        //   %5 = add %2, 1
        //   br loop_header
        //
        // exit:
        //   ret %2
        let mut func = IrFunction::new("test_load_hoist".to_string(), IrType::I32, vec![], false);

        // Block 0 (entry): alloca + store + init
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::Alloca {
                    dest: Value(0),
                    ty: IrType::I32,
                    size: 4,
                    align: 4,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Store {
                    volatile: false,
                    val: Operand::Const(IrConst::I32(42)),
                    ptr: Value(0),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                },
                Instruction::Copy {
                    dest: Value(1),
                    src: Operand::Const(IrConst::I32(0)),
                },
            ],
            terminator: Terminator::Branch(BlockId(1)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        // Block 1 (header): phi + load from alloca + compare
        func.blocks.push(BasicBlock {
            label: BlockId(1),
            instructions: vec![
                Instruction::Phi {
                    dest: Value(2),
                    ty: IrType::I32,
                    incoming: vec![
                        (Operand::Value(Value(1)), BlockId(0)),
                        (Operand::Value(Value(5)), BlockId(2)),
                    ],
                },
                Instruction::Load {
                    volatile: false,
                    dest: Value(3),
                    ptr: Value(0),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                },
                Instruction::Cmp {
                    dest: Value(4),
                    op: IrCmpOp::Slt,
                    lhs: Operand::Value(Value(2)),
                    rhs: Operand::Value(Value(3)),
                    ty: IrType::I32,
                },
            ],
            terminator: Terminator::CondBranch {
                cond: Operand::Value(Value(4)),
                true_label: BlockId(2),
                false_label: BlockId(3),
            },
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        // Block 2 (body): i++
        func.blocks.push(BasicBlock {
            label: BlockId(2),
            instructions: vec![Instruction::BinOp {
                dest: Value(5),
                op: IrBinOp::Add,
                lhs: Operand::Value(Value(2)),
                rhs: Operand::Const(IrConst::I32(1)),
                ty: IrType::I32,
            }],
            terminator: Terminator::Branch(BlockId(1)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        // Block 3 (exit)
        func.blocks.push(BasicBlock {
            label: BlockId(3),
            instructions: vec![],
            terminator: Terminator::Return(Some(Operand::Value(Value(2)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        func.next_value_id = 6;

        let alloca_info = analyze_allocas(&func);
        let label_to_idx = analysis::build_label_map(&func);
        let (preds, succs) = analysis::build_cfg(&func, &label_to_idx);
        let idom = analysis::compute_dominators(func.blocks.len(), &preds, &succs);
        let loops = loop_analysis::find_natural_loops(func.blocks.len(), &preds, &succs, &idom);

        assert_eq!(loops.len(), 1);
        let hoisted = hoist_loop_invariants(&mut func, &loops[0], &preds, &idom, &alloca_info);

        // The load from the unmodified, non-address-taken alloca should be hoisted
        assert_eq!(hoisted, 1);

        // The preheader (block 0) should now have 4 instructions (alloca + store + copy + hoisted load)
        assert_eq!(func.blocks[0].instructions.len(), 4);

        // The loop header (block 1) should have lost the load: phi + cmp
        assert_eq!(func.blocks[1].instructions.len(), 2);
    }

    #[test]
    fn test_licm_does_not_hoist_load_from_modified_alloca() {
        // Test: load from an alloca that IS stored to in the loop should NOT be hoisted.
        let mut func = IrFunction::new("test_no_hoist".to_string(), IrType::I32, vec![], false);

        // Block 0: alloca + initial store
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::Alloca {
                    dest: Value(0),
                    ty: IrType::I32,
                    size: 4,
                    align: 4,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Store {
                    volatile: false,
                    val: Operand::Const(IrConst::I32(0)),
                    ptr: Value(0),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                },
            ],
            terminator: Terminator::Branch(BlockId(1)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        // Block 1 (header): load from alloca
        func.blocks.push(BasicBlock {
            label: BlockId(1),
            instructions: vec![
                Instruction::Load {
                    volatile: false,
                    dest: Value(1),
                    ptr: Value(0),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                },
                Instruction::Cmp {
                    dest: Value(2),
                    op: IrCmpOp::Slt,
                    lhs: Operand::Value(Value(1)),
                    rhs: Operand::Const(IrConst::I32(10)),
                    ty: IrType::I32,
                },
            ],
            terminator: Terminator::CondBranch {
                cond: Operand::Value(Value(2)),
                true_label: BlockId(2),
                false_label: BlockId(3),
            },
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        // Block 2 (body): store to same alloca (modifies it!)
        func.blocks.push(BasicBlock {
            label: BlockId(2),
            instructions: vec![
                Instruction::BinOp {
                    dest: Value(3),
                    op: IrBinOp::Add,
                    lhs: Operand::Value(Value(1)),
                    rhs: Operand::Const(IrConst::I32(1)),
                    ty: IrType::I32,
                },
                Instruction::Store {
                    volatile: false,
                    val: Operand::Value(Value(3)),
                    ptr: Value(0),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                },
            ],
            terminator: Terminator::Branch(BlockId(1)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        // Block 3 (exit)
        func.blocks.push(BasicBlock {
            label: BlockId(3),
            instructions: vec![],
            terminator: Terminator::Return(Some(Operand::Value(Value(1)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        func.next_value_id = 4;

        let alloca_info = analyze_allocas(&func);
        let label_to_idx = analysis::build_label_map(&func);
        let (preds, succs) = analysis::build_cfg(&func, &label_to_idx);
        let idom = analysis::compute_dominators(func.blocks.len(), &preds, &succs);
        let loops = loop_analysis::find_natural_loops(func.blocks.len(), &preds, &succs, &idom);

        assert_eq!(loops.len(), 1);
        let hoisted = hoist_loop_invariants(&mut func, &loops[0], &preds, &idom, &alloca_info);

        // Nothing should be hoisted because the alloca is stored to in the loop
        assert_eq!(hoisted, 0);
    }

    #[test]
    fn test_licm_does_not_hoist_load_from_inline_asm_output_alloca() {
        // Test: load from an alloca that is written by InlineAsm in the loop
        // should NOT be hoisted. This is the pattern from CAS loops like:
        //   do { asm("cmpxchg8b" : "=r"(succeeded) : ...); } while (!succeeded);
        //
        // entry:
        //   %0 = alloca i32       (succeeded alloca)
        //   br loop_header
        //
        // loop_header (body):
        //   inline_asm outputs=[%0]  (writes to succeeded alloca)
        //   br cond_block
        //
        // cond_block:
        //   %1 = load %0          (load succeeded - must NOT be hoisted)
        //   %2 = cmp eq %1, 0     (check !succeeded)
        //   br %2, loop_header, exit
        //
        // exit:
        //   ret 0
        let mut func = IrFunction::new("test_asm_output".to_string(), IrType::I32, vec![], false);

        // Block 0 (entry): alloca for succeeded
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![Instruction::Alloca {
                dest: Value(0),
                ty: IrType::I32,
                size: 4,
                align: 4,
                volatile: false,
                semantic_volatile: false,
            }],
            terminator: Terminator::Branch(BlockId(1)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        // Block 1 (loop body): inline asm that writes to the alloca
        func.blocks.push(BasicBlock {
            label: BlockId(1),
            instructions: vec![Instruction::InlineAsm {
                template: "nop".to_string(),
                outputs: vec![("=r".to_string(), Value(0), None)],
                inputs: vec![],
                clobbers: vec![],
                operand_types: vec![IrType::I32],
                goto_labels: vec![],
                input_symbols: vec![],
                seg_overrides: vec![AddressSpace::Default],
            }],
            terminator: Terminator::Branch(BlockId(2)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        // Block 2 (cond): load succeeded, check if zero, branch back or exit
        func.blocks.push(BasicBlock {
            label: BlockId(2),
            instructions: vec![
                Instruction::Load {
                    volatile: false,
                    dest: Value(1),
                    ptr: Value(0),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                },
                Instruction::Cmp {
                    dest: Value(2),
                    op: IrCmpOp::Eq,
                    lhs: Operand::Value(Value(1)),
                    rhs: Operand::Const(IrConst::I32(0)),
                    ty: IrType::I32,
                },
            ],
            terminator: Terminator::CondBranch {
                cond: Operand::Value(Value(2)),
                true_label: BlockId(1),  // loop back
                false_label: BlockId(3), // exit
            },
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        // Block 3 (exit)
        func.blocks.push(BasicBlock {
            label: BlockId(3),
            instructions: vec![],
            terminator: Terminator::Return(Some(Operand::Const(IrConst::I32(0)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        func.next_value_id = 3;

        let alloca_info = analyze_allocas(&func);
        let label_to_idx = analysis::build_label_map(&func);
        let (preds, succs) = analysis::build_cfg(&func, &label_to_idx);
        let idom = analysis::compute_dominators(func.blocks.len(), &preds, &succs);
        let loops = loop_analysis::find_natural_loops(func.blocks.len(), &preds, &succs, &idom);

        assert_eq!(loops.len(), 1);
        let hoisted = hoist_loop_invariants(&mut func, &loops[0], &preds, &idom, &alloca_info);

        // Nothing should be hoisted: the alloca is written by inline asm in the loop
        assert_eq!(hoisted, 0);

        // The cond block should still have its load + cmp
        assert_eq!(func.blocks[2].instructions.len(), 2);
    }

    #[test]
    fn test_promoted_asm_output_not_hoisted() {
        // Regression test: after mem2reg promotes an InlineAsm output alloca to
        // an SSA value, LICM must recognize the fresh SSA output as loop-defined.
        // Without this fix, LICM incorrectly hoists instructions using the
        // InlineAsm output because Instruction::dest() returns None for InlineAsm,
        // so the output value doesn't appear in loop_defined.
        //
        // This is the pattern from Linux kernel's per_cpu_ptr macro:
        //   asm("" : "=r"(__ptr) : "0"(addr))  →  output is fresh SSA Value
        //   result = __ptr + __per_cpu_offset[cpu]
        //
        // After mem2reg, the InlineAsm output is Value(5) (not an alloca).
        // The Copy from Value(5) must NOT be hoisted to the preheader.
        //
        // entry:
        //   %0 = globaladdr @addr        (loop-invariant address)
        //   br loop_header
        //
        // loop_header:
        //   %3 = phi [entry: 0, body: %7]
        //   %4 = cmp lt %3, 10
        //   br %4, body, exit
        //
        // body:
        //   inline_asm outputs=[%5] inputs=[%0]  (%5 is fresh SSA output)
        //   %6 = copy %5                         (must NOT be hoisted)
        //   %7 = binop add %3, 1
        //   br loop_header
        //
        // exit:
        //   ret 0
        use crate::common::types::AddressSpace;

        let mut func = IrFunction::new("test_promoted_asm".to_string(), IrType::I32, vec![], false);

        // Block 0 (entry): globaladdr + branch
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![Instruction::GlobalAddr {
                dest: Value(0),
                name: "addr".to_string(),
            }],
            terminator: Terminator::Branch(BlockId(1)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        // Block 1 (loop_header): phi + cmp + condbranch
        func.blocks.push(BasicBlock {
            label: BlockId(1),
            instructions: vec![
                Instruction::Phi {
                    dest: Value(3),
                    ty: IrType::I32,
                    incoming: vec![
                        (Operand::Const(IrConst::I32(0)), BlockId(0)),
                        (Operand::Value(Value(7)), BlockId(2)),
                    ],
                },
                Instruction::Cmp {
                    dest: Value(4),
                    op: IrCmpOp::Slt,
                    lhs: Operand::Value(Value(3)),
                    rhs: Operand::Const(IrConst::I32(10)),
                    ty: IrType::I32,
                },
            ],
            terminator: Terminator::CondBranch {
                cond: Operand::Value(Value(4)),
                true_label: BlockId(2),  // body
                false_label: BlockId(3), // exit
            },
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        // Block 2 (body): inline asm with promoted output + copy + increment
        func.blocks.push(BasicBlock {
            label: BlockId(2),
            instructions: vec![
                // InlineAsm with promoted output: Value(5) is a fresh SSA value
                // (not an alloca pointer). This is what mem2reg produces.
                Instruction::InlineAsm {
                    template: String::new(), // empty template like per_cpu_ptr
                    outputs: vec![("=r".to_string(), Value(5), None)],
                    inputs: vec![("0".to_string(), Operand::Value(Value(0)), None)],
                    clobbers: vec![],
                    operand_types: vec![IrType::I64],
                    goto_labels: vec![],
                    input_symbols: vec![],
                    seg_overrides: vec![AddressSpace::Default],
                },
                // Copy from the InlineAsm output — this MUST NOT be hoisted
                Instruction::Copy {
                    dest: Value(6),
                    src: Operand::Value(Value(5)),
                },
                // Loop increment
                Instruction::BinOp {
                    dest: Value(7),
                    op: IrBinOp::Add,
                    lhs: Operand::Value(Value(3)),
                    rhs: Operand::Const(IrConst::I32(1)),
                    ty: IrType::I32,
                },
            ],
            terminator: Terminator::Branch(BlockId(1)), // back to header
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        // Block 3 (exit)
        func.blocks.push(BasicBlock {
            label: BlockId(3),
            instructions: vec![],
            terminator: Terminator::Return(Some(Operand::Const(IrConst::I32(0)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        func.next_value_id = 8;

        let alloca_info = analyze_allocas(&func);
        let label_to_idx = analysis::build_label_map(&func);
        let (preds, succs) = analysis::build_cfg(&func, &label_to_idx);
        let idom = analysis::compute_dominators(func.blocks.len(), &preds, &succs);
        let loops = loop_analysis::find_natural_loops(func.blocks.len(), &preds, &succs, &idom);

        assert_eq!(loops.len(), 1);
        let hoisted = hoist_loop_invariants(&mut func, &loops[0], &preds, &idom, &alloca_info);

        // The Copy from Value(5) must NOT be hoisted because Value(5) is
        // defined by InlineAsm inside the loop. The BinOp depends on the
        // phi (also loop-defined), so it shouldn't be hoisted either.
        assert_eq!(
            hoisted, 0,
            "Nothing should be hoisted: Copy depends on InlineAsm output defined inside loop"
        );

        // The body block should still have all 3 instructions
        assert_eq!(func.blocks[2].instructions.len(), 3);
    }

    #[test]
    fn hoists_cpu_probe_word_across_call_and_pure_call_into_rotated_guard_preheader() {
        let mut func = IrFunction::new("probe_and_pure".into(), IrType::I64, vec![], false);
        // Block 0: rotated constant-true entry guard (`0 < 8`) -> Block 1 (loop) / Block 2 (exit).
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::GlobalAddr {
                    dest: Value(0),
                    name: "__lccc_cpu_w0".into(),
                },
                Instruction::Copy {
                    dest: Value(1),
                    src: Operand::Const(IrConst::I32(0)),
                },
                Instruction::Cmp {
                    dest: Value(2),
                    op: crate::ir::reexports::IrCmpOp::Ult,
                    lhs: Operand::Value(Value(1)),
                    rhs: Operand::Const(IrConst::I32(8)),
                    ty: IrType::U32,
                },
            ],
            terminator: Terminator::CondBranch {
                cond: Operand::Value(Value(2)),
                true_label: BlockId(1),
                false_label: BlockId(2),
            },
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        });
        // Block 1: rotated single-block loop loading `__lccc_cpu_w0` and calling a pure fn.
        func.blocks.push(BasicBlock {
            label: BlockId(1),
            instructions: vec![
                Instruction::Phi {
                    dest: Value(3),
                    ty: IrType::U32,
                    incoming: vec![
                        (Operand::Value(Value(1)), BlockId(0)),
                        (Operand::Value(Value(6)), BlockId(1)),
                    ],
                },
                Instruction::Load {
                    dest: Value(4),
                    ptr: Value(0),
                    ty: crate::common::types::IrType::U64,
                    seg_override: crate::common::types::AddressSpace::Default,
                    volatile: false,
                },
                Instruction::Call {
                    func: "pure_helper".into(),
                    info: crate::ir::reexports::CallInfo {
                        dest: Some(Value(5)),
                        args: vec![Operand::Value(Value(4))],
                        arg_types: vec![crate::common::types::IrType::U64],
                        return_type: crate::common::types::IrType::I64,
                        is_pure: true,
                        ..crate::ir::reexports::CallInfo::default()
                    },
                },
                Instruction::BinOp {
                    dest: Value(6),
                    op: crate::ir::reexports::IrBinOp::Add,
                    lhs: Operand::Value(Value(3)),
                    rhs: Operand::Const(IrConst::I32(1)),
                    ty: IrType::U32,
                },
                Instruction::Cmp {
                    dest: Value(7),
                    op: crate::ir::reexports::IrCmpOp::Ult,
                    lhs: Operand::Value(Value(6)),
                    rhs: Operand::Const(IrConst::I32(8)),
                    ty: IrType::U32,
                },
            ],
            terminator: Terminator::CondBranch {
                cond: Operand::Value(Value(7)),
                true_label: BlockId(1),
                false_label: BlockId(2),
            },
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        });
        func.blocks.push(BasicBlock {
            label: BlockId(2),
            instructions: vec![],
            terminator: Terminator::Return(Some(Operand::Const(IrConst::I64(0)))),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 8;

        let alloca_info = analyze_allocas(&func);
        let label_to_idx = analysis::build_label_map(&func);
        let (preds, succs) = analysis::build_cfg(&func, &label_to_idx);
        let idom = analysis::compute_dominators(func.blocks.len(), &preds, &succs);
        let loops = loop_analysis::find_natural_loops(func.blocks.len(), &preds, &succs, &idom);
        assert_eq!(loops.len(), 1);
        let hoisted = hoist_loop_invariants(&mut func, &loops[0], &preds, &idom, &alloca_info);
        assert_eq!(
            hoisted, 2,
            "both __lccc_cpu_w0 load and pure_helper call should hoist"
        );
    }

    /// Where an impure call sits relative to the read-none one in the loop.
    #[derive(Clone, Copy, PartialEq)]
    enum Impure {
        Absent,
        Before,
        After,
    }

    /// `if (b == 0) return -1; do { s += quot(a, b); } while (++j < 3);`
    ///
    /// Block 0 tests `b` and is the loop's only outside predecessor; with
    /// `guarded` it branches around the loop as well, otherwise it always
    /// enters.  Block 1 is the whole loop: the read-none call on the two
    /// parameters, optionally with an impure call beside it.
    fn bottom_tested_call_loop(guarded: bool, library: bool, impure: Impure) -> IrFunction {
        use crate::ir::reexports::CallInfo;
        let mut func = IrFunction::new("sum".into(), IrType::I32, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::ParamRef {
                    dest: Value(0),
                    param_idx: 0,
                    ty: IrType::I32,
                },
                Instruction::ParamRef {
                    dest: Value(1),
                    param_idx: 1,
                    ty: IrType::I32,
                },
                Instruction::Cmp {
                    dest: Value(2),
                    op: IrCmpOp::Eq,
                    lhs: Operand::Value(Value(1)),
                    rhs: Operand::Const(IrConst::I32(0)),
                    ty: IrType::I32,
                },
            ],
            terminator: if guarded {
                Terminator::CondBranch {
                    cond: Operand::Value(Value(2)),
                    true_label: BlockId(2),
                    false_label: BlockId(1),
                }
            } else {
                Terminator::Branch(BlockId(1))
            },
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        });
        let quot = Instruction::Call {
            func: if library { "labs" } else { "quot" }.into(),
            info: CallInfo {
                dest: Some(Value(5)),
                args: vec![Operand::Value(Value(0)), Operand::Value(Value(1))],
                arg_types: vec![IrType::I32, IrType::I32],
                return_type: IrType::I32,
                is_pure: true,
                is_const: true,
                assume_library: library,
                ..CallInfo::default()
            },
        };
        let check = Instruction::Call {
            func: "require_nonzero".into(),
            info: CallInfo {
                args: vec![Operand::Value(Value(1))],
                arg_types: vec![IrType::I32],
                return_type: IrType::Void,
                ..CallInfo::default()
            },
        };
        let mut body = vec![Instruction::Phi {
            dest: Value(3),
            ty: IrType::I32,
            incoming: vec![
                (Operand::Const(IrConst::I32(0)), BlockId(0)),
                (Operand::Value(Value(6)), BlockId(1)),
            ],
        }];
        match impure {
            Impure::Absent => body.push(quot),
            Impure::Before => body.extend([check, quot]),
            Impure::After => body.extend([quot, check]),
        }
        body.extend([
            Instruction::BinOp {
                dest: Value(6),
                op: IrBinOp::Add,
                lhs: Operand::Value(Value(3)),
                rhs: Operand::Const(IrConst::I32(1)),
                ty: IrType::I32,
            },
            Instruction::Cmp {
                dest: Value(7),
                op: IrCmpOp::Slt,
                lhs: Operand::Value(Value(6)),
                rhs: Operand::Const(IrConst::I32(3)),
                ty: IrType::I32,
            },
        ]);
        func.blocks.push(BasicBlock {
            label: BlockId(1),
            instructions: body,
            terminator: Terminator::CondBranch {
                cond: Operand::Value(Value(7)),
                true_label: BlockId(1),
                false_label: BlockId(2),
            },
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        });
        func.blocks.push(BasicBlock {
            label: BlockId(2),
            instructions: vec![],
            terminator: Terminator::Return(Some(Operand::Const(IrConst::I32(-1)))),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 8;
        func
    }

    /// `func` after LICM on its one loop.
    fn hoisted(mut func: IrFunction) -> IrFunction {
        let alloca_info = analyze_allocas(&func);
        let label_to_idx = analysis::build_label_map(&func);
        let (preds, succs) = analysis::build_cfg(&func, &label_to_idx);
        let idom = analysis::compute_dominators(func.blocks.len(), &preds, &succs);
        let loops = loop_analysis::find_natural_loops(func.blocks.len(), &preds, &succs, &idom);
        assert_eq!(loops.len(), 1);
        hoist_loop_invariants(&mut func, &loops[0], &preds, &idom, &alloca_info);
        func
    }

    /// The block holding the call to `callee`.
    fn block_calling(func: &IrFunction, callee: &str) -> usize {
        func.blocks
            .iter()
            .position(|block| {
                block
                    .instructions
                    .iter()
                    .any(|inst| matches!(inst, Instruction::Call { func, .. } if func == callee))
            })
            .unwrap_or_else(|| panic!("the call to {callee} is still somewhere"))
    }

    /// Block the read-none call of `bottom_tested_call_loop` ends up in.
    fn block_of_the_call(func: IrFunction) -> usize {
        let func = hoisted(func);
        func.blocks
            .iter()
            .position(|block| {
                block
                    .instructions
                    .iter()
                    .any(|inst| matches!(inst, Instruction::Call { info, .. } if info.is_const))
            })
            .expect("the call is still somewhere")
    }

    /// The `require_nonzero` call of `bottom_tested_call_loop`.
    fn the_check(func: &mut IrFunction) -> &mut crate::ir::reexports::CallInfo {
        func.blocks
            .iter_mut()
            .flat_map(|block| &mut block.instructions)
            .find_map(|inst| match inst {
                Instruction::Call { func, info } if func == "require_nonzero" => Some(info),
                _ => None,
            })
            .expect("the check")
    }

    /// `bottom_tested_call_loop` with the call to `quot` replaced by the
    /// division it stands for: `v5 = a / b` (or `%`), on the two parameters.
    fn bottom_tested_division_loop(guarded: bool, op: IrBinOp, impure: Impure) -> IrFunction {
        let mut func = bottom_tested_call_loop(guarded, false, impure);
        for inst in func.blocks.iter_mut().flat_map(|b| &mut b.instructions) {
            if matches!(inst, Instruction::Call { func: callee, .. } if callee == "quot") {
                *inst = Instruction::BinOp {
                    dest: Value(5),
                    op,
                    lhs: Operand::Value(Value(0)),
                    rhs: Operand::Value(Value(1)),
                    ty: IrType::I32,
                };
            }
        }
        func
    }

    /// The block the division of `bottom_tested_division_loop` is in.
    fn block_dividing(func: &IrFunction) -> usize {
        func.blocks
            .iter()
            .position(|block| {
                block
                    .instructions
                    .iter()
                    .any(|inst| matches!(inst, Instruction::BinOp { op, .. } if op.can_trap()))
            })
            .expect("the division is still somewhere")
    }

    const TRAPPING: [IrBinOp; 4] = [IrBinOp::SDiv, IrBinOp::UDiv, IrBinOp::SRem, IrBinOp::URem];

    /// The guard is what makes the division legal: above `if (b == 0)
    /// return -1;` it would raise SIGFPE in the execution that returns -1.
    #[test]
    fn a_division_is_not_hoisted_above_the_test_that_guards_its_loop() {
        for op in TRAPPING {
            let func = hoisted(bottom_tested_division_loop(true, op, Impure::Absent));
            assert_eq!(block_dividing(&func), 1, "{op:?}");
        }
    }

    /// Behind a preheader that always enters the loop, the first trip was
    /// going to divide: once before the loop is the same program.
    #[test]
    fn a_division_the_first_trip_reaches_moves_to_a_preheader_that_enters_the_loop() {
        for op in TRAPPING {
            let func = hoisted(bottom_tested_division_loop(false, op, Impure::Absent));
            assert_eq!(block_dividing(&func), 0, "{op:?}");
            // A call behind the division does not keep control from it.
            let func = hoisted(bottom_tested_division_loop(false, op, Impure::After));
            assert_eq!(block_dividing(&func), 0, "{op:?}, a call after it");
        }
    }

    /// `require_nonzero(b); a / b`: the call ahead may not return, and then
    /// the division does not run.
    #[test]
    fn a_division_stays_behind_a_call_that_may_not_return() {
        for op in TRAPPING {
            let func = hoisted(bottom_tested_division_loop(false, op, Impure::Before));
            assert_eq!(block_dividing(&func), 1, "{op:?}");
        }
    }

    /// A division by a value the loop computes is not invariant, whatever
    /// its position.
    #[test]
    fn a_division_by_a_value_of_the_loop_stays() {
        for op in TRAPPING {
            let mut func = bottom_tested_division_loop(false, op, Impure::Absent);
            for inst in func.blocks.iter_mut().flat_map(|b| &mut b.instructions) {
                if let Instruction::BinOp { op, rhs, .. } = inst
                    && op.can_trap()
                {
                    // The loop's counter.
                    *rhs = Operand::Value(Value(3));
                }
            }
            assert_eq!(block_dividing(&hoisted(func)), 1, "{op:?}");
        }
    }

    /// The guarded loop gets its safe place from the preheader pass, like
    /// the call it stands for: below the test, once.
    #[test]
    fn the_preheader_pass_gives_a_guarded_division_somewhere_safe_to_go() {
        for op in TRAPPING {
            let mut func = bottom_tested_division_loop(true, op, Impure::Absent);
            assert_eq!(crate::passes::loop_preheader::run_function(&mut func), 1);
            let preheader = preheader_of(&func);
            assert_eq!(block_dividing(&hoisted(func)), preheader, "{op:?}");
        }
    }

    /// A division in a block the first trip may skip stays where it is:
    /// `do { if (j & 1) s += a / b; } while (++j < 3);`.
    #[test]
    fn a_division_the_first_trip_may_skip_stays() {
        for op in TRAPPING {
            let mut func = IrFunction::new("cond".into(), IrType::I32, vec![], false);
            let block =
                |label: u32, instructions: Vec<Instruction>, terminator: Terminator| BasicBlock {
                    label: BlockId(label),
                    instructions,
                    terminator,
                    source_spans: vec![],
                    source_inline_ids: Vec::new(),
                };
            let value = |n: u32| Operand::Value(Value(n));
            let int = |n: i32| Operand::Const(IrConst::I32(n));
            func.blocks = vec![
                block(
                    0,
                    vec![
                        Instruction::ParamRef {
                            dest: Value(0),
                            param_idx: 0,
                            ty: IrType::I32,
                        },
                        Instruction::ParamRef {
                            dest: Value(1),
                            param_idx: 1,
                            ty: IrType::I32,
                        },
                    ],
                    Terminator::Branch(BlockId(1)),
                ),
                block(
                    1,
                    vec![
                        Instruction::Phi {
                            dest: Value(3),
                            ty: IrType::I32,
                            incoming: vec![(int(0), BlockId(0)), (value(6), BlockId(3))],
                        },
                        Instruction::BinOp {
                            dest: Value(4),
                            op: IrBinOp::And,
                            lhs: value(3),
                            rhs: int(1),
                            ty: IrType::I32,
                        },
                    ],
                    Terminator::CondBranch {
                        cond: value(4),
                        true_label: BlockId(2),
                        false_label: BlockId(3),
                    },
                ),
                block(
                    2,
                    vec![Instruction::BinOp {
                        dest: Value(5),
                        op,
                        lhs: value(0),
                        rhs: value(1),
                        ty: IrType::I32,
                    }],
                    Terminator::Branch(BlockId(3)),
                ),
                block(
                    3,
                    vec![
                        Instruction::BinOp {
                            dest: Value(6),
                            op: IrBinOp::Add,
                            lhs: value(3),
                            rhs: int(1),
                            ty: IrType::I32,
                        },
                        Instruction::Cmp {
                            dest: Value(7),
                            op: IrCmpOp::Slt,
                            lhs: value(6),
                            rhs: int(3),
                            ty: IrType::I32,
                        },
                    ],
                    Terminator::CondBranch {
                        cond: value(7),
                        true_label: BlockId(1),
                        false_label: BlockId(4),
                    },
                ),
                block(4, vec![], Terminator::Return(Some(int(0)))),
            ];
            func.next_value_id = 8;
            assert_eq!(block_dividing(&hoisted(func)), 2, "{op:?}");
        }
    }

    /// The guard is what makes the division legal: above it, `quot(a, 0)`
    /// runs in the execution that was supposed to return -1.
    #[test]
    fn a_read_none_call_is_not_hoisted_above_the_test_that_guards_its_loop() {
        assert_eq!(
            block_of_the_call(bottom_tested_call_loop(true, false, Impure::Absent)),
            1
        );
    }

    /// With a preheader that always enters the loop, the call would have run
    /// anyway: hoisting it is the optimization, not speculation.
    #[test]
    fn a_read_none_call_is_hoisted_into_a_preheader_that_always_enters() {
        assert_eq!(
            block_of_the_call(bottom_tested_call_loop(false, false, Impure::Absent)),
            0
        );
    }

    /// `require_nonzero(b); s += quot(a, b);` -- the first call may exit.
    /// One that comes after cannot stop the division from having run.
    #[test]
    fn a_read_none_call_stays_behind_a_call_that_may_not_return() {
        assert_eq!(
            block_of_the_call(bottom_tested_call_loop(false, false, Impure::Before)),
            1
        );
        assert_eq!(
            block_of_the_call(bottom_tested_call_loop(false, false, Impure::After)),
            0
        );
    }

    /// A check that writes nothing is no easier to hoist over, and no easier
    /// to hoist: what it may do instead of returning is why it is there.
    /// `CallInfo::memory` describes the first half only.
    #[test]
    fn a_check_that_writes_nothing_is_still_a_check() {
        use crate::ir::reexports::MemoryEffect;
        for memory in [MemoryEffect::ReadNone, MemoryEffect::ReadOnly] {
            let mut func = bottom_tested_call_loop(false, false, Impure::Before);
            let check = the_check(&mut func);
            check.memory = memory;
            // Give it the scalar result a hoistable call has, so that only
            // the missing `is_pure`/`is_const` keeps it where it is.
            check.dest = Some(Value(9));
            check.return_type = IrType::I32;
            func.next_value_id = 10;
            let func = hoisted(func);
            assert_eq!(block_calling(&func, "require_nonzero"), 1, "{memory:?}");
            assert_eq!(block_calling(&func, "quot"), 1, "{memory:?}");
        }
    }

    /// Once the check is known to return it is an ordinary read-none call:
    /// both move, which is what telling the two facts apart buys.
    #[test]
    fn a_check_known_to_return_moves_with_the_call_behind_it() {
        let mut func = bottom_tested_call_loop(false, false, Impure::Before);
        let check = the_check(&mut func);
        check.is_pure = true;
        check.dest = Some(Value(9));
        check.return_type = IrType::I32;
        func.next_value_id = 10;
        let func = hoisted(func);
        assert_eq!(block_calling(&func, "quot"), 0);
    }

    /// `bottom_tested_call_loop` with inline assembly ahead of its call:
    /// plain, or an asm goto whose label is the block after the loop.
    fn call_after_asm(read_only: bool, goto_exit: bool) -> IrFunction {
        let mut func = bottom_tested_call_loop(false, false, Impure::Absent);
        the_call(&mut func).is_const = !read_only;
        let at = func.blocks[1]
            .instructions
            .iter()
            .position(|inst| matches!(inst, Instruction::Call { .. }))
            .unwrap();
        let asm = Instruction::InlineAsm {
            template: if goto_exit { "jmp %l0" } else { "nop" }.into(),
            outputs: vec![],
            inputs: vec![],
            clobbers: vec![],
            operand_types: vec![],
            goto_labels: if goto_exit {
                vec![("out".into(), BlockId(2))]
            } else {
                vec![]
            },
            input_symbols: vec![],
            seg_overrides: vec![],
        };
        func.blocks[1].instructions.insert(at, asm);
        func
    }

    /// Inline assembly falls through to the next statement: that is GCC's
    /// documented assumption, and GCC 16.2 hoists the call above
    /// `asm volatile("nop")`.  Holding every hoist back behind a `pause` or a
    /// barrier would cost the loops that have one for nothing.
    #[test]
    fn a_call_moves_above_inline_assembly_that_falls_through() {
        for read_only in [false, true] {
            assert_eq!(
                block_calling(&hoisted(call_after_asm(read_only, false)), "quot"),
                0,
                "read_only={read_only}"
            );
        }
    }

    /// An asm goto may leave by its label instead, from the middle of the
    /// block: the call behind it does not run in that iteration, and must not
    /// be made to run before the loop.
    #[test]
    fn a_call_stays_behind_an_asm_goto() {
        for read_only in [false, true] {
            assert_eq!(
                block_calling(&hoisted(call_after_asm(read_only, true)), "quot"),
                1,
                "read_only={read_only}"
            );
        }
    }

    /// `const` and from a library is not "defined for every argument": glibc
    /// declares `div` `const`, and a header can declare any external function
    /// so.  Such a call has the rule of a callee nobody knows -- it is not
    /// run above the test that guards its loop, nor above a check.
    #[test]
    fn a_library_function_that_can_fault_is_not_speculated() {
        for name in ["div", "safe_quot"] {
            let block_of = |guarded: bool, impure: Impure| {
                let mut func = bottom_tested_call_loop(guarded, true, impure);
                for inst in func.blocks.iter_mut().flat_map(|b| &mut b.instructions) {
                    if let Instruction::Call { func: callee, .. } = inst
                        && callee == "labs"
                    {
                        *callee = name.into();
                    }
                }
                block_calling(&hoisted(func), name)
            };
            assert_eq!(block_of(true, Impure::Absent), 1, "{name}: above the guard");
            assert_eq!(block_of(false, Impure::Before), 1, "{name}: above a check");
            // It is still an invariant call, and moves where it would have run.
            assert_eq!(block_of(false, Impure::Absent), 0, "{name}");
            assert_eq!(block_of(false, Impure::After), 0, "{name}");
        }
    }

    /// A read-none C library function is defined for every argument, so the
    /// rule it had is the rule it keeps.
    #[test]
    fn a_library_function_keeps_its_hoist() {
        for impure in [Impure::Absent, Impure::Before, Impure::After] {
            for guarded in [false, true] {
                assert_eq!(
                    block_of_the_call(bottom_tested_call_loop(guarded, true, impure)),
                    0
                );
            }
        }
    }

    fn the_call(func: &mut IrFunction) -> &mut crate::ir::reexports::CallInfo {
        func.blocks
            .iter_mut()
            .flat_map(|block| &mut block.instructions)
            .find_map(|inst| match inst {
                Instruction::Call { info, .. } if info.is_const => Some(info),
                _ => None,
            })
            .expect("the read-none call")
    }

    /// The soundness rule must not cost the optimization where it is sound:
    /// the preheader pass gives the guarded loop a block that is entered only
    /// with the loop, and the call moves there -- below the test, once.
    #[test]
    fn the_preheader_pass_gives_a_guarded_call_somewhere_safe_to_go() {
        let mut func = bottom_tested_call_loop(true, false, Impure::Absent);
        assert_eq!(crate::passes::loop_preheader::run_function(&mut func), 1);
        let preheader = preheader_of(&func);
        assert_eq!(block_of_the_call(func), preheader);
    }

    /// The block the preheader pass put between the guard of
    /// `bottom_tested_call_loop` and its loop.
    fn preheader_of(func: &IrFunction) -> usize {
        let guard_false_arm = match &func.blocks[0].terminator {
            Terminator::CondBranch { false_label, .. } => *false_label,
            other => panic!("the guard still branches: {other:?}"),
        };
        let preheader = func
            .blocks
            .iter()
            .position(|block| block.label == guard_false_arm)
            .expect("the new block");
        assert!(matches!(
            func.blocks[preheader].terminator,
            Terminator::Branch(BlockId(1))
        ));
        preheader
    }

    /// A preheader is spent only where it can unlock a hoist.
    #[test]
    fn the_preheader_pass_spends_no_block_on_a_call_it_cannot_help() {
        // A library function defined for every argument hoists without one.
        let mut library = bottom_tested_call_loop(true, true, Impure::Absent);
        assert_eq!(crate::passes::loop_preheader::run_function(&mut library), 0);
        // One that can fault does not, and gets the block: the call then
        // moves below the guard instead of staying in the loop.
        let mut faulting = bottom_tested_call_loop(true, true, Impure::Absent);
        for inst in faulting.blocks.iter_mut().flat_map(|b| &mut b.instructions) {
            if let Instruction::Call { func: callee, .. } = inst
                && callee == "labs"
            {
                *callee = "div".into();
            }
        }
        assert_eq!(
            crate::passes::loop_preheader::run_function(&mut faulting),
            1
        );
        let preheader = preheader_of(&faulting);
        assert_eq!(block_calling(&hoisted(faulting), "div"), preheader);
        // An argument computed in the loop keeps the call in the loop.
        let mut variant = bottom_tested_call_loop(true, false, Impure::Absent);
        the_call(&mut variant).args[0] = Operand::Value(Value(3));
        assert_eq!(crate::passes::loop_preheader::run_function(&mut variant), 0);
        // LICM does not hoist a call without a scalar result.
        let mut no_result = bottom_tested_call_loop(true, false, Impure::Absent);
        the_call(&mut no_result).dest = None;
        assert_eq!(
            crate::passes::loop_preheader::run_function(&mut no_result),
            0
        );
        // A read-only callee dereferences: same rule as the read-none one.
        let mut read_only = bottom_tested_call_loop(true, false, Impure::Absent);
        the_call(&mut read_only).is_const = false;
        assert_eq!(
            crate::passes::loop_preheader::run_function(&mut read_only),
            1
        );
    }

    /// `p = c ? a : b; do { s += *p; } while (s < 100);`: the address of the
    /// load is a join of two pointers, which has no linear form.  Blocks:
    /// 0 and 1 choose, 2 joins and always enters the loop, 3 is the loop.
    /// With `store` the loop also writes through `b`.
    fn loop_reading_a_joined_pointer(store: bool) -> IrFunction {
        let block =
            |label: u32, instructions: Vec<Instruction>, terminator: Terminator| BasicBlock {
                label: BlockId(label),
                instructions,
                terminator,
                source_spans: vec![],
                source_inline_ids: Vec::new(),
            };
        let param = |dest: u32, ty: IrType| Instruction::ParamRef {
            dest: Value(dest),
            param_idx: dest as usize,
            ty,
        };
        let mut body = vec![
            Instruction::Phi {
                dest: Value(4),
                ty: IrType::I32,
                incoming: vec![
                    (Operand::Const(IrConst::I32(0)), BlockId(2)),
                    (Operand::Value(Value(6)), BlockId(3)),
                ],
            },
            Instruction::Load {
                dest: Value(5),
                ptr: Value(3),
                ty: IrType::I32,
                seg_override: AddressSpace::Default,
                volatile: false,
            },
        ];
        if store {
            body.push(Instruction::Store {
                val: Operand::Value(Value(4)),
                ptr: Value(1),
                ty: IrType::I32,
                seg_override: AddressSpace::Default,
                volatile: false,
            });
        }
        body.extend([
            Instruction::BinOp {
                dest: Value(6),
                op: IrBinOp::Add,
                lhs: Operand::Value(Value(4)),
                rhs: Operand::Value(Value(5)),
                ty: IrType::I32,
            },
            Instruction::Cmp {
                dest: Value(7),
                op: IrCmpOp::Slt,
                lhs: Operand::Value(Value(6)),
                rhs: Operand::Const(IrConst::I32(100)),
                ty: IrType::I32,
            },
        ]);
        let mut func = IrFunction::new("sum".into(), IrType::I32, vec![], false);
        func.blocks = vec![
            block(
                0,
                vec![
                    param(0, IrType::Ptr),
                    param(1, IrType::Ptr),
                    param(2, IrType::I32),
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(Value(2)),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            block(1, vec![], Terminator::Branch(BlockId(2))),
            block(
                2,
                vec![Instruction::Phi {
                    dest: Value(3),
                    ty: IrType::Ptr,
                    incoming: vec![
                        (Operand::Value(Value(0)), BlockId(0)),
                        (Operand::Value(Value(1)), BlockId(1)),
                    ],
                }],
                Terminator::Branch(BlockId(3)),
            ),
            block(
                3,
                body,
                Terminator::CondBranch {
                    cond: Operand::Value(Value(7)),
                    true_label: BlockId(3),
                    false_label: BlockId(4),
                },
            ),
            block(
                4,
                vec![],
                Terminator::Return(Some(Operand::Value(Value(6)))),
            ),
        ];
        func.next_value_id = 8;
        func.next_label = 5;
        func
    }

    /// The block the load of `loop_reading_a_joined_pointer` is in.
    fn block_loading(func: &IrFunction) -> usize {
        func.blocks
            .iter()
            .position(|block| {
                block
                    .instructions
                    .iter()
                    .any(|inst| matches!(inst, Instruction::Load { .. }))
            })
            .expect("the load is still somewhere")
    }

    /// Nothing in the loop writes memory, so what the load reads is the same
    /// on every trip, whatever its address is made of.
    #[test]
    fn a_load_leaves_a_loop_that_writes_nothing_whatever_its_address_is() {
        let func = hoisted(loop_reading_a_joined_pointer(false));
        assert_eq!(
            block_loading(&func),
            2,
            "in the block that always enters the loop"
        );
    }

    /// One store in the loop, and the load's address has to be told apart
    /// from the store's.  An address without a linear form cannot be.
    #[test]
    fn a_load_through_an_address_without_a_form_stays_next_to_a_store() {
        let func = hoisted(loop_reading_a_joined_pointer(true));
        assert_eq!(block_loading(&func), 3);
    }

    #[test]
    fn vec_store_to_unknown_pointer_and_global_blocks_global_load_hoist() {
        use crate::ir::intrinsics::IntrinsicOp;

        let make_func = |store_to_global: bool| {
            let mut func = IrFunction::new("vec_store_alias".into(), IrType::I32, vec![], false);
            func.blocks = vec![
                BasicBlock {
                    label: BlockId(0),
                    instructions: vec![
                        Instruction::ParamRef {
                            dest: Value(0),
                            param_idx: 0,
                            ty: IrType::Ptr,
                        },
                        Instruction::GlobalAddr {
                            dest: Value(1),
                            name: "g_buf".into(),
                        },
                        Instruction::Copy {
                            dest: Value(2),
                            src: Operand::Const(IrConst::I64(0)),
                        },
                    ],
                    terminator: Terminator::Branch(BlockId(1)),
                    source_spans: vec![],
                    source_inline_ids: vec![],
                },
                BasicBlock {
                    label: BlockId(1),
                    instructions: vec![],
                    terminator: Terminator::Branch(BlockId(2)),
                    source_spans: vec![],
                    source_inline_ids: vec![],
                },
                BasicBlock {
                    label: BlockId(2),
                    instructions: vec![
                        Instruction::Load {
                            dest: Value(3),
                            ptr: Value(1),
                            ty: IrType::I32,
                            volatile: false,
                            seg_override: AddressSpace::Default,
                        },
                        Instruction::Intrinsic {
                            dest: None,
                            op: IntrinsicOp::VecStoreI32x4,
                            dest_ptr: None,
                            args: vec![
                                Operand::Const(IrConst::I64(0)),
                                Operand::Value(if store_to_global { Value(1) } else { Value(0) }),
                                Operand::Const(IrConst::I64(0)),
                                Operand::Const(IrConst::I64(0)),
                            ],
                        },
                        Instruction::BinOp {
                            dest: Value(4),
                            op: IrBinOp::Add,
                            lhs: Operand::Value(Value(2)),
                            rhs: Operand::Const(IrConst::I64(1)),
                            ty: IrType::I64,
                        },
                        Instruction::Copy {
                            dest: Value(2),
                            src: Operand::Value(Value(4)),
                        },
                        Instruction::Cmp {
                            dest: Value(5),
                            op: IrCmpOp::Slt,
                            lhs: Operand::Value(Value(4)),
                            rhs: Operand::Const(IrConst::I64(4)),
                            ty: IrType::I64,
                        },
                    ],
                    terminator: Terminator::CondBranch {
                        cond: Operand::Value(Value(5)),
                        true_label: BlockId(2),
                        false_label: BlockId(3),
                    },
                    source_spans: vec![],
                    source_inline_ids: vec![],
                },
                BasicBlock {
                    label: BlockId(3),
                    instructions: vec![],
                    terminator: Terminator::Return(Some(Operand::Value(Value(3)))),
                    source_spans: vec![],
                    source_inline_ids: vec![],
                },
            ];
            func.next_value_id = 6;
            func.next_label = 4;
            func
        };

        for store_to_global in [false, true] {
            let func = hoisted(make_func(store_to_global));
            assert_eq!(
                block_loading(&func),
                2,
                "VecStore* (store_to_global={store_to_global}) must prevent hoisting Load from global"
            );
        }
    }
}
