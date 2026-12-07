//! CFG Simplification pass.
//!
//! Simplifies the control flow graph by:
//! 1. Folding `CondBranch` with a known-constant condition to `Branch`
//! 2. Folding `Switch` with a known-constant value to `Branch` (matching case or default)
//! 3. Converting `CondBranch` where both targets are the same to `Branch`
//! 4. Threading jump chains: if block A branches to empty block B which just
//!    branches to C, redirect A to branch directly to C (only when safe)
//! 5. Removing dead (unreachable) blocks that have no predecessors
//! 6. Simplifying trivial phi nodes (single-entry or all-same-value) to Copy
//! 7. Merging single-predecessor blocks into their predecessor
//! 8. Returning the condition of a branch into two blocks that return the
//!    constants 1 and 0 (`if (c) return 1; return 0;` -> `return c != 0;`)
//! 9. Removing a conditional edge to an empty `Unreachable` block: that arm
//!    has no defined execution, so only the other arm can produce a result.
//!
//! This pass runs to a fixpoint, since one simplification can enable others.
//! Phi nodes in successor blocks are updated when edges are redirected.

use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::source::Span;
use crate::common::types::IrType;
use crate::ir::analysis::asm_goto_successors;
use crate::ir::reexports::{
    BasicBlock, BlockId, Instruction, IrBinOp, IrCmpOp, IrConst, IrFunction, Operand, Terminator,
    Value,
};

/// Maximum depth for walking single-predecessor chains when resolving
/// a value to a constant across blocks.
const MAX_PRED_CHAIN_DEPTH: usize = 8;

/// Maximum recursion depth for global cross-block value resolution.
const MAX_GLOBAL_RESOLVE_DEPTH: usize = 16;

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Per-function entry point for dirty-tracking pipeline.
pub(crate) fn run_function(func: &mut IrFunction) -> usize {
    simplify_cfg(func)
}

/// Module-level entry for the driver's pre-codegen integrity gate: strips
/// unreachable blocks from every defined function. See
/// `eliminate_unreachable_blocks` for the full soundness argument.
pub(crate) fn for_each_function_eliminate_unreachable(
    module: &mut crate::ir::module::IrModule,
) -> usize {
    module.for_each_function(eliminate_unreachable_blocks)
}

/// Simplify the CFG of a single function.
/// Iterates until no more simplifications are possible (fixpoint).
///
/// Builds the `label_to_idx` map once per fixpoint iteration and shares it
/// across sub-passes that need block lookups, avoiding redundant HashMap
/// construction.
pub(crate) fn simplify_cfg(func: &mut IrFunction) -> usize {
    if func.blocks.len() <= 1 {
        return 0;
    }

    let mut total = 0;
    loop {
        let mut changed = 0;
        // Build the label-to-index map once per fixpoint iteration.
        // Sub-passes that modify block structure (remove_dead_blocks,
        // merge_single_pred_blocks) invalidate this map, but they run last.
        let label_to_idx = build_label_to_idx(func);
        changed += fold_constant_cond_branches(func, &label_to_idx);
        changed += fold_constant_switches(func, &label_to_idx);
        changed += fold_known_indirect_branches(func, &label_to_idx);
        changed += simplify_redundant_cond_branches(func);
        changed += fold_boolean_return_branches(func, &label_to_idx);
        changed += thread_jump_chains(func, &label_to_idx);
        changed += thread_switch_case_relays(func, &label_to_idx);
        changed += fold_cond_branches_to_live_successor(func, &label_to_idx);
        changed += eliminate_unreachable_blocks(func);
        changed += simplify_trivial_phis(func);
        changed += merge_single_pred_blocks(func);
        if changed == 0 {
            break;
        }
        total += changed;
    }
    total
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Build a map from BlockId -> index in func.blocks for O(1) lookup.
#[inline]
fn build_label_to_idx(func: &IrFunction) -> FxHashMap<BlockId, usize> {
    func.blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.label, i))
        .collect()
}

/// Build predecessor count for each block.
///
/// Counts edges from terminators and from InlineAsm goto_labels (which are
/// implicit control flow edges). Also returns a single-predecessor map:
/// `single_pred[B] = A` iff A is B's only predecessor.
fn build_pred_info(func: &IrFunction) -> (FxHashMap<BlockId, u32>, FxHashMap<BlockId, BlockId>) {
    let mut pred_count: FxHashMap<BlockId, u32> = FxHashMap::default();
    let mut single_pred: FxHashMap<BlockId, BlockId> = FxHashMap::default();

    for block in func.blocks.iter() {
        let src = block.label;
        let mut add_edge = |target: BlockId| {
            let count = pred_count.entry(target).or_insert(0);
            *count += 1;
            if *count == 1 {
                single_pred.insert(target, src);
            } else {
                single_pred.remove(&target);
            }
        };
        for_each_terminator_target(&block.terminator, &mut add_edge);
        // InlineAsm goto_labels are implicit control flow edges.
        for inst in &block.instructions {
            if let Instruction::InlineAsm { goto_labels, .. } = inst {
                for (_, label) in goto_labels {
                    add_edge(*label);
                }
            }
        }
    }
    (pred_count, single_pred)
}

/// Remove phi entries that reference `source_label` from all phi nodes in `block`.
fn remove_phi_entries_from(block: &mut BasicBlock, source_label: BlockId) {
    for inst in &mut block.instructions {
        if let Instruction::Phi { incoming, .. } = inst {
            incoming.retain(|(_, label)| *label != source_label);
        }
    }
}

/// Remove phi entries from a block where the source label is in `dead_labels`.
fn remove_phi_entries_from_set(block: &mut BasicBlock, dead_labels: &FxHashSet<BlockId>) {
    for inst in &mut block.instructions {
        if let Instruction::Phi { incoming, .. } = inst {
            incoming.retain(|(_, label)| !dead_labels.contains(label));
        }
    }
}

/// Remap terminator targets using a label substitution map.
/// For each target in the terminator, if `remap[target]` exists, replace it.
fn remap_terminator_targets(term: &mut Terminator, remap: &FxHashMap<BlockId, BlockId>) {
    match term {
        Terminator::Branch(target) => {
            if let Some(&new) = remap.get(target) {
                *target = new;
            }
        }
        Terminator::CondBranch {
            true_label,
            false_label,
            ..
        } => {
            if let Some(&new) = remap.get(true_label) {
                *true_label = new;
            }
            if let Some(&new) = remap.get(false_label) {
                *false_label = new;
            }
        }
        Terminator::Switch { cases, default, .. } => {
            if let Some(&new) = remap.get(default) {
                *default = new;
            }
            for (_, label) in cases.iter_mut() {
                if let Some(&new) = remap.get(label) {
                    *label = new;
                }
            }
        }
        Terminator::IndirectBranch {
            possible_targets, ..
        } => {
            for target in possible_targets.iter_mut() {
                if let Some(&new) = remap.get(target) {
                    *target = new;
                }
            }
        }
        _ => {}
    }
}

/// Visit each branch target of a terminator, calling `f` for each target.
/// Switch targets are deduplicated against the default to avoid double-counting.
#[inline]
fn for_each_terminator_target(term: &Terminator, mut f: impl FnMut(BlockId)) {
    match term {
        Terminator::Branch(target) => f(*target),
        Terminator::CondBranch {
            true_label,
            false_label,
            ..
        } => {
            f(*true_label);
            f(*false_label);
        }
        Terminator::IndirectBranch {
            possible_targets, ..
        } => {
            for &target in possible_targets {
                f(target);
            }
        }
        Terminator::Switch { cases, default, .. } => {
            f(*default);
            for &(_, label) in cases {
                if label != *default {
                    f(label);
                }
            }
        }
        Terminator::Return(_) | Terminator::Unreachable | Terminator::Trap => {}
    }
}

// ---------------------------------------------------------------------------
// Sub-pass: redundant conditional branches
// ---------------------------------------------------------------------------

/// Convert `CondBranch { cond, true_label: X, false_label: X }` to `Branch(X)`.
/// The condition is dead and will be cleaned up by DCE.
///
/// The `Switch` form of the same redundancy: a case that goes where the
/// default goes selects nothing, so it is dropped, and a `Switch` left without
/// a case is `Branch(default)`. The set of successor blocks is unchanged, so
/// no phi arm moves. `case X: break;` reaches this shape once
/// [`thread_jump_chains`] has threaded its empty block; without it the
/// backends pay a table entry (or a compare) for a value the default already
/// covers, and a dense table can lose its lowest or highest entries.
fn simplify_redundant_cond_branches(func: &mut IrFunction) -> usize {
    let mut count = 0;
    for block in &mut func.blocks {
        match &mut block.terminator {
            Terminator::CondBranch {
                true_label,
                false_label,
                ..
            } if true_label == false_label => {
                let target = *true_label;
                block.terminator = Terminator::Branch(target);
                count += 1;
            }
            Terminator::Switch { cases, default, .. } => {
                let default = *default;
                let before = cases.len();
                cases.retain(|&(_, target)| target != default);
                if cases.len() != before {
                    count += 1;
                    if cases.is_empty() {
                        block.terminator = Terminator::Branch(default);
                    }
                }
            }
            _ => {}
        }
    }
    count
}

/// Fold a conditional branch when exactly one successor is an empty
/// `Unreachable` block. That terminator represents undefined behavior, not an
/// explicit trap: only the other arm can contribute to a defined execution.
/// Observable traps use `Terminator::Trap` and are deliberately not folded.
///
/// The deliberately narrow empty-block requirement avoids moving or deleting
/// instructions, PHIs, or inline-assembly statements as part of this CFG edit.
/// The condition's now-dead computation is left for DCE, which still preserves
/// any instructions with observable effects.
fn fold_cond_branches_to_live_successor(
    func: &mut IrFunction,
    label_to_idx: &FxHashMap<BlockId, usize>,
) -> usize {
    let is_empty_unreachable = |label: BlockId| {
        label_to_idx.get(&label).is_some_and(|&index| {
            func.blocks.get(index).is_some_and(|target| {
                target.instructions.is_empty()
                    && matches!(&target.terminator, Terminator::Unreachable)
            })
        })
    };

    let rewrites: Vec<(usize, BlockId)> = func
        .blocks
        .iter()
        .enumerate()
        .filter_map(|(index, block)| {
            let Terminator::CondBranch {
                true_label,
                false_label,
                ..
            } = &block.terminator
            else {
                return None;
            };
            match (
                is_empty_unreachable(*true_label),
                is_empty_unreachable(*false_label),
            ) {
                (true, false) => Some((index, *false_label)),
                (false, true) => Some((index, *true_label)),
                _ => None,
            }
        })
        .collect();

    for &(index, live_successor) in &rewrites {
        func.blocks[index].terminator = Terminator::Branch(live_successor);
    }
    rewrites.len()
}

// ---------------------------------------------------------------------------
// Sub-pass: constant branch folding
// ---------------------------------------------------------------------------

/// Fold `CondBranch` with a known-constant condition into an unconditional `Branch`.
///
/// After constant folding + copy propagation, a CondBranch may have a constant
/// condition (e.g., `CondBranch { cond: Const(1), true_label, false_label }`).
/// This arises in switch(sizeof(T)) patterns where the dispatch comparisons
/// fold to constants. Converting these to unconditional branches enables dead
/// block removal to eliminate the unreachable switch cases.
///
/// When folding, we must clean up phi nodes in the not-taken target block:
/// the phi entries referencing the current block must be removed since the edge
/// no longer exists. Without this cleanup, stale phi entries can cause
/// miscompilation when the not-taken block is still reachable from other paths.
fn fold_constant_cond_branches(
    func: &mut IrFunction,
    label_to_idx: &FxHashMap<BlockId, usize>,
) -> usize {
    // Build predecessor info for cross-block value resolution.
    let (_pred_count, single_pred) = build_pred_info(func);

    // Build a global value definition map for cross-block resolution.
    let global_val_map = build_global_value_map(func);

    // First pass: collect the folding decisions.
    // Each entry: (block_index, taken_target, not_taken_target, block_label)
    let mut folds: Vec<(usize, BlockId, BlockId, BlockId)> = Vec::new();

    for (idx, block) in func.blocks.iter().enumerate() {
        if let Terminator::CondBranch {
            cond,
            true_label,
            false_label,
        } = &block.terminator
        {
            let const_val = match cond {
                Operand::Const(c) => Some(c.is_nonzero()),
                Operand::Value(v) => resolve_cond_branch_value(
                    func,
                    block,
                    *v,
                    &single_pred,
                    label_to_idx,
                    &global_val_map,
                )
                .map(|c| c.is_nonzero()),
            };
            if let Some(is_true) = const_val {
                let taken = if is_true { *true_label } else { *false_label };
                let not_taken = if is_true { *false_label } else { *true_label };
                folds.push((idx, taken, not_taken, block.label));
            }
        }
    }

    if folds.is_empty() {
        return 0;
    }

    let count = folds.len();

    // Apply the folds and clean up phi nodes.
    for &(idx, taken, not_taken, block_label) in &folds {
        func.blocks[idx].terminator = Terminator::Branch(taken);
        // The dropped branch arm might share its target with an asm-goto edge.
        if taken != not_taken
            && !asm_goto_successors(&func.blocks[idx]).any(|label| label == not_taken)
        {
            if let Some(&block_idx) = label_to_idx.get(&not_taken) {
                remove_phi_entries_from(&mut func.blocks[block_idx], block_label);
            }
        }
    }

    count
}

/// Try to resolve a CondBranch condition value to a constant.
///
/// Walks through Copy/Phi/Cmp/Select chains in the current block, then up the
/// single-predecessor chain, then globally across blocks.
fn resolve_cond_branch_value(
    func: &IrFunction,
    block: &BasicBlock,
    v: Value,
    single_pred: &FxHashMap<BlockId, BlockId>,
    label_to_idx: &FxHashMap<BlockId, usize>,
    global_val_map: &FxHashMap<Value, (usize, usize)>,
) -> Option<IrConst> {
    // Try local resolution first.
    if let Some(c) = resolve_value_to_const_in_block(block, v) {
        return Some(c);
    }

    // Walk the single-predecessor chain (blocks with exactly one predecessor
    // that unconditionally branches here).
    let mut current_label = block.label;
    for _ in 0..MAX_PRED_CHAIN_DEPTH {
        let pred_label = *single_pred.get(&current_label)?;
        let &pred_idx = label_to_idx.get(&pred_label)?;
        let pred_block = &func.blocks[pred_idx];
        if !matches!(&pred_block.terminator, Terminator::Branch(t) if *t == current_label) {
            break;
        }
        if let Some(c) = resolve_value_to_const_in_block(pred_block, v) {
            return Some(c);
        }
        current_label = pred_label;
    }

    // Global cross-block resolution (needed for kernel's
    // `alternative_has_cap_unlikely()` pattern).
    resolve_value_globally(func, v, global_val_map, 0)
}

// ---------------------------------------------------------------------------
// Sub-pass: constant switch folding
// ---------------------------------------------------------------------------

/// Fold `Switch` with a known-constant value into an unconditional `Branch`.
///
/// After inlining + constant folding + copy propagation, a Switch may have a
/// constant value. This is critical for the Linux kernel's `cpucap_is_possible()`
/// pattern: a switch on a capability number that should resolve at compile time.
///
/// When folding, we clean up phi nodes in all not-taken target blocks.
fn fold_constant_switches(
    func: &mut IrFunction,
    label_to_idx: &FxHashMap<BlockId, usize>,
) -> usize {
    // Collect folding decisions: (block_index, taken_target, not_taken_targets, block_label)
    let mut folds: Vec<(usize, BlockId, Vec<BlockId>, BlockId)> = Vec::new();

    for (idx, block) in func.blocks.iter().enumerate() {
        if let Terminator::Switch {
            val,
            cases,
            default,
            ty,
        } = &block.terminator
        {
            let resolved_const = match val {
                Operand::Const(c) => Some(*c),
                Operand::Value(v) => resolve_value_to_const_in_block(block, *v),
            };
            if let Some(c) = resolved_const {
                if let Some(taken) = constant_switch_target(&c, *ty, cases, *default) {
                    // Collect unique not-taken targets.
                    let mut not_taken = Vec::with_capacity(16);
                    if *default != taken && !not_taken.contains(default) {
                        not_taken.push(*default);
                    }
                    for (_, label) in cases {
                        if *label != taken && !not_taken.contains(label) {
                            not_taken.push(*label);
                        }
                    }

                    folds.push((idx, taken, not_taken, block.label));
                }
            }
        }
    }

    if folds.is_empty() {
        return 0;
    }

    let count = folds.len();

    // Apply folds and clean up phi nodes.
    for (idx, taken, not_taken, block_label) in &folds {
        func.blocks[*idx].terminator = Terminator::Branch(*taken);
        for nt_target in not_taken {
            if !asm_goto_successors(&func.blocks[*idx]).any(|label| label == *nt_target)
                && let Some(&block_idx) = label_to_idx.get(nt_target)
            {
                remove_phi_entries_from(&mut func.blocks[block_idx], *block_label);
            }
        }
    }

    count
}

// ---------------------------------------------------------------------------
// Sub-pass: computed goto with one destination
// ---------------------------------------------------------------------------

/// Fold `goto *p` into `goto L` when `p` can only be `&&L`.
///
/// Two proofs, both local to the function because a label is: the operand is
/// (a copy of) one `LabelAddr`, which in SSA is its value at every use; or the
/// terminator lists a single possible target, and jumping anywhere else is
/// undefined. The chosen label must be one the terminator lists, so the phi
/// arm it already owns there stays the right one; the arms of the targets no
/// longer reached are removed, as for a folded `Switch`.
///
/// This is how the kernel's `drm_exec_until_all_locked()` retries
/// (include/drm/drm_exec.h): the loop stores `&&retry` in a local and
/// `drm_exec_retry_on_contention()` jumps through it. GCC 16.2 and Clang
/// 23.1.5 emit `jmp retry`. LCCC emitted `leaq retry(%rip), %rax; jmpq *%rax`,
/// an indirect branch the CPU has to predict, which objtool reads as a tail
/// call out of a live frame (`sibling call from callable instruction with
/// modified stack frame`, eight times in amdgpu).
fn fold_known_indirect_branches(
    func: &mut IrFunction,
    label_to_idx: &FxHashMap<BlockId, usize>,
) -> usize {
    if !func
        .blocks
        .iter()
        .any(|b| matches!(b.terminator, Terminator::IndirectBranch { .. }))
    {
        return 0;
    }
    // Every label address, and every copy of a value: computed gotos are rare
    // enough that the two maps are built only for a function that has one.
    let mut label_of: FxHashMap<Value, BlockId> = FxHashMap::default();
    let mut copy_of: FxHashMap<Value, Value> = FxHashMap::default();
    for inst in func.blocks.iter().flat_map(|b| &b.instructions) {
        match inst {
            Instruction::LabelAddr { dest, label } => {
                label_of.insert(*dest, *label);
            }
            Instruction::Copy {
                dest,
                src: Operand::Value(src),
            } => {
                copy_of.insert(*dest, *src);
            }
            _ => {}
        }
    }
    let label_address = |mut value: Value| {
        // A copy chain is acyclic in SSA; the bound only guards malformed IR.
        for _ in 0..=copy_of.len() {
            if let Some(label) = label_of.get(&value) {
                return Some(*label);
            }
            value = *copy_of.get(&value)?;
        }
        None
    };

    let mut folds: Vec<(usize, BlockId, Vec<BlockId>, BlockId)> = Vec::new();
    for (idx, block) in func.blocks.iter().enumerate() {
        let Terminator::IndirectBranch {
            target,
            possible_targets,
        } = &block.terminator
        else {
            continue;
        };
        let known = match (target, possible_targets.as_slice()) {
            (_, [only]) => Some(*only),
            (Operand::Value(value), _) => label_address(*value),
            _ => None,
        };
        let Some(taken) = known.filter(|label| possible_targets.contains(label)) else {
            continue;
        };
        let mut not_taken: Vec<BlockId> = Vec::new();
        for label in possible_targets {
            if *label != taken && !not_taken.contains(label) {
                not_taken.push(*label);
            }
        }
        folds.push((idx, taken, not_taken, block.label));
    }

    let count = folds.len();
    for (idx, taken, not_taken, block_label) in folds {
        func.blocks[idx].terminator = Terminator::Branch(taken);
        for target in not_taken {
            if !asm_goto_successors(&func.blocks[idx]).any(|label| label == target)
                && let Some(&block_idx) = label_to_idx.get(&target)
            {
                remove_phi_entries_from(&mut func.blocks[block_idx], block_label);
            }
        }
    }
    count
}

// ---------------------------------------------------------------------------
// Sub-pass: jump chain threading
// ---------------------------------------------------------------------------

/// Thread empty forwarding blocks using an immutable graph snapshot. No
/// instruction is cloned. Every source terminator and its PHI additions are
/// validated together before *any* CFG mutation; failure needs no rollback.
fn thread_jump_chains(func: &mut IrFunction, label_to_idx: &FxHashMap<BlockId, usize>) -> usize {
    if label_to_idx.len() != func.blocks.len() {
        return 0;
    }
    let forwarding: FxHashMap<_, _> = func
        .blocks
        .iter()
        .filter_map(|b| {
            if b.instructions.is_empty()
                && let Terminator::Branch(target) = b.terminator
            {
                Some((b.label, target))
            } else {
                None
            }
        })
        .collect();
    let resolved = crate::common::forwarding::resolve(&forwarding);
    if resolved.is_empty() {
        return 0;
    }
    // A sole predecessor of an empty relay is the only edge keeping that
    // relay's PHI contribution alive. Redirecting it deletes the arm unless
    // every consumer is rewritten in the same transaction. The measured
    // pipeline, including loop-header remat, depends on that relay remaining.
    // Multi-predecessor relays stay threadable: another edge preserves the arm.
    let (pred_counts, _) = build_pred_info(func);
    let mut phi_fed = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::Phi { incoming, .. } = inst {
                for (_, from) in incoming {
                    phi_fed.insert(*from);
                }
            }
        }
    }
    let unsafe_relay = |label: BlockId| {
        phi_fed.contains(&label) && pred_counts.get(&label).copied().unwrap_or(0) <= 1
    };

    // Empty blocks can still factor PHI copies. Bound metadata expansion by
    // the original arm count, rather than letting N predecessors times P phis
    // create an unbounded quadratic expansion of supposedly "free" nodes.
    let mut phi_budget = func
        .blocks
        .iter()
        .flat_map(|b| &b.instructions)
        .fold(0usize, |n, i| {
            if let Instruction::Phi { incoming, .. } = i {
                n.saturating_add(incoming.len())
            } else {
                n
            }
        });
    let mut plans = Vec::new();
    // Reused per block: `edges[k]` is the `(end, last relay)` of the k-th
    // target in `for_each_direct_target` order, or `None` to leave it alone.
    let mut edges: Vec<Option<(BlockId, BlockId)>> = Vec::new();
    for (source, b) in func.blocks.iter().enumerate() {
        // Computed branches and asm-goto destinations retain their
        // identities. An asm-goto *source* may have a normal edge; its
        // pre-existing successor PHI arm must agree with that edge.
        //
        // A `Switch` edge threads like a conditional one. `case X: break;`
        // lowers to an empty block, and leaving it to the backend cost a
        // relay per such case: the x86-64 text pass retargets the table entry
        // but can only delete the orphaned relay when it can prove the text
        // around the table contiguous, so Linux's `ftrace_bug`,
        // `rcu_preempt_ctxt_queue`, `compute_live_registers` and
        // `l1tf_apply_mitigation` each kept a `jmp` nothing reaches, which
        // objtool reports as `unreachable instruction`.
        edges.clear();
        if !for_each_direct_target(&b.terminator, |to| {
            edges.push(if unsafe_relay(to) {
                None
            } else {
                resolved.get(&to).copied()
            });
        }) {
            continue;
        }
        let wanted = edges.iter().flatten().count();
        if wanted == 0 {
            continue;
        }
        let additions = plan_thread_phis(func, b.label, &mut edges, label_to_idx, phi_budget);
        let accepted = edges.iter().flatten().count();
        // The two arms of a conditional branch thread together or not at all,
        // as they always have. The cases of a `Switch` are decided one by
        // one: a conflict on one of them must not pin its other hundred.
        let all_or_nothing = !matches!(b.terminator, Terminator::Switch { .. });
        if accepted == 0 || (all_or_nothing && accepted != wanted) {
            continue;
        }
        let mut terminator = b.terminator.clone();
        let mut next = edges.iter();
        for_each_direct_target_mut(&mut terminator, |to| {
            if let Some(Some((end, _))) = next.next() {
                *to = *end;
            }
        });
        phi_budget -= additions.len();
        plans.push((source, terminator, additions));
    }
    let changed = plans.len();
    for (source, terminator, additions) in plans {
        let label = func.blocks[source].label;
        func.blocks[source].terminator = terminator;
        for (target, instruction, value) in additions {
            if let Instruction::Phi { incoming, .. } =
                &mut func.blocks[target].instructions[instruction]
            {
                incoming.push((value, label));
            }
        }
    }
    changed
}

/// The targets [`thread_jump_chains`] may redirect, in a fixed order: the one
/// of a `Branch`, true then false of a `CondBranch`, default then each case of
/// a `Switch`. Returns false for every other terminator.
fn for_each_direct_target(term: &Terminator, mut f: impl FnMut(BlockId)) -> bool {
    match term {
        Terminator::Branch(to) => f(*to),
        Terminator::CondBranch {
            true_label,
            false_label,
            ..
        } => {
            f(*true_label);
            f(*false_label);
        }
        Terminator::Switch { cases, default, .. } => {
            f(*default);
            for (_, to) in cases {
                f(*to);
            }
        }
        _ => return false,
    }
    true
}

/// [`for_each_direct_target`] over the same targets in the same order, mutably.
fn for_each_direct_target_mut(term: &mut Terminator, mut f: impl FnMut(&mut BlockId)) {
    match term {
        Terminator::Branch(to) => f(to),
        Terminator::CondBranch {
            true_label,
            false_label,
            ..
        } => {
            f(true_label);
            f(false_label);
        }
        Terminator::Switch { cases, default, .. } => {
            f(default);
            for (_, to) in cases {
                f(to);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Sub-pass: switch-case relay threading
// ---------------------------------------------------------------------------

/// Opt-in switch (`CCC_SWITCH_RELAY_THREAD=1`): the convention for a
/// transformation that is correct but has no measured benefit yet on the
/// corpus it was written for.
///
/// MEASURED STATUS (2026-11-19, the reason this is not default-on): on the
/// zlib-ng/gzip/expat/sqlite extract corpus the pass fires zero times.  The
/// shape it removes -- a `switch` case arm that only copies a value and jumps
/// to a shared join -- is real and visible in the IR, but those blocks carry a
/// `Copy`, so the empty-relay half of this pass cannot see them, and the
/// `switch-case-relay` blocks that reach machine code as `movq %rsi, %rX; jmp`
/// pairs need PHI-equivalence promotion, which the current non-SSA copy webs
/// (one `Value` with several `Copy` definitions) do not let this pass prove
/// safe.  Keep the machinery behind a flag until that promotion exists; see
/// engineering/FOLLOWUP-2026-11-19-arena-session.md.
///
/// Resolved ONCE per translation unit in `run_passes` and installed through
/// [`set_switch_relay_thread_enabled`], like every other diagnostic gate in
/// this pass (see `src/passes/mod.rs`, which the env-read ratchet in
/// `tests/regression/check_env_test_hygiene.sh` deliberately excludes).  A
/// `LazyLock` in the pass body would cache the same answer but would still be
/// a counted `env::var_os` site, and the budget there is the measurement.
pub(crate) fn set_switch_relay_thread_enabled(enabled: bool) {
    SWITCH_RELAY_THREAD.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

static SWITCH_RELAY_THREAD: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn switch_relay_thread_enabled() -> bool {
    SWITCH_RELAY_THREAD.load(std::sync::atomic::Ordering::Relaxed)
}

/// Redirect `Switch` case edges that land on a relay (a block whose only
/// content is a branch to another block) straight to the relay's destination.
///
/// # Why this exists
///
/// `thread_jump_chains` runs the identical transformation for `Branch` and
/// `CondBranch` sources and then refuses relays that feed a PHI arm with a
/// single predecessor (`unsafe_relay`), because deleting that arm requires
/// rewriting every consumer in the same transaction.  A `Switch` case edge has
/// the same shape but no path through that pass at all -- and `merge_single_pred_blocks`
/// is narrower still, so the relay survives to machine code.
///
/// Lowering a `switch` whose cases fall through into shared tail logic produces
/// exactly one trivial relay per case (every arm copies its label variable and
/// jumps to the shared join).  Measured on Expat's `sip24_final` (the SipHash
/// finalizer, eight fall-through cases), LCCC emitted **eight** relay blocks of
/// the form `movq %rsi, %rREG ; jmp .LBBnn` that GCC does not have: 158 static
/// instructions against GCC's 81 for the same source and flags.
///
/// # Safety conditions (all verified before any mutation)
///
/// 1. The relay has NO instructions, so threading cannot drop work.
/// 2. The relay terminally `Branch`es (a `CondBranch` has two successors and
///    cannot be threaded by redirection).
/// 3. The relay's predecessor count, counting terminator edges AND `InlineAsm`
///    `goto_labels`, is exactly 1, so removing it is a pure edge retarget.  A
///    multi-predecessor relay is left alone rather than duplicated.
/// 4. The relay does not feed any PHI arm.  A single-predecessor arm is not
///    consumed by `_` on the switch arm or by `constant_switch_target`, and
///    rewriting it is NOT a local edit (the arm's entry names the relay's
///    label; the destination PHI needs a new arm for every source that is
///    retargeted).  Rather than duplicate that transaction here, the relay is
///    kept: this is the conservative half of the pass, and it is the half that
///    the measured case (`sip24_final`) exercises -- its eight relays feed no
///    PHI, they only carry a renamed value into the shared join.
/// 5. The relay's destination is not the relay itself.
///
/// Everything else is a straight rewrite of one arm of one `Switch`, which
/// leaves block order, labels, instruction order and every other edge intact.
fn thread_switch_case_relays(
    func: &mut IrFunction,
    label_to_idx: &FxHashMap<BlockId, usize>,
) -> usize {
    if !switch_relay_thread_enabled() {
        return 0;
    }
    thread_switch_case_relays_impl(func, label_to_idx)
}

/// The transformation itself, independent of the opt-in gate so unit tests
/// exercise the same code the flag enables rather than a re-implementation.
fn thread_switch_case_relays_impl(
    func: &mut IrFunction,
    label_to_idx: &FxHashMap<BlockId, usize>,
) -> usize {
    if label_to_idx.len() != func.blocks.len() {
        return 0;
    }
    if !func
        .blocks
        .iter()
        .any(|b| matches!(b.terminator, Terminator::Switch { .. }))
    {
        return 0;
    }
    // Edges from one source arrive together. Track just the last source and
    // a saturating count instead of allocating a predecessor set per block.
    let mut preds = vec![(None, 0u8); func.blocks.len()];
    let mut phi_fed = FxHashSet::default();
    for block in &func.blocks {
        let mut record = |target: BlockId| {
            if let Some(&idx) = label_to_idx.get(&target) {
                let (last, count) = &mut preds[idx];
                if *last != Some(block.label) {
                    *last = Some(block.label);
                    *count = count.saturating_add(1);
                }
            }
        };
        for_each_terminator_target(&block.terminator, &mut record);
        for inst in &block.instructions {
            match inst {
                Instruction::InlineAsm { goto_labels, .. } => {
                    for (_, target) in goto_labels {
                        record(*target);
                    }
                }
                Instruction::Phi { incoming, .. } => {
                    phi_fed.extend(incoming.iter().map(|(_, from)| *from));
                }
                _ => {}
            }
        }
    }
    // relay label -> destination, for every threadable relay.
    let mut relay_target: FxHashMap<BlockId, BlockId> = FxHashMap::default();
    for (idx, block) in func.blocks.iter().enumerate() {
        if !block.instructions.is_empty() {
            continue;
        }
        let Terminator::Branch(target) = block.terminator else {
            continue;
        };
        if target == block.label || preds[idx].1 != 1 || phi_fed.contains(&block.label) {
            continue;
        }
        relay_target.insert(block.label, target);
    }
    if relay_target.is_empty() {
        return 0;
    }
    // Follow chains so one fixpoint iteration reaches the whole relay run
    // instead of one hop per iteration.
    //
    // `resolve` returns `(terminal, last forwarding vertex)` -- NOT
    // `(terminal, terminal)`. Using the second field here retargeted every case
    // edge to the relay's own successor-in-the-chain, i.e. a no-op that still
    // reported "changed": `simplify_cfg`'s fixpoint then never terminated and
    // the kernel build wedged in `thread_switch_case_relays -> build_pred_info`
    // for >6 minutes of pure CPU on `mm/vmstat.o` (caught by gdb sampling,
    // 2026-11-19). The rewrite below is guarded so it can only ever shorten a
    // chain: a target is replaced solely when the replacement differs, so a
    // mis-resolved entry costs one wasted comparison instead of a hang.
    let resolved = crate::common::forwarding::resolve(&relay_target);
    let mut count = 0;
    for block in &mut func.blocks {
        let Terminator::Switch { cases, default, .. } = &mut block.terminator else {
            continue;
        };
        for (_, label) in cases.iter_mut() {
            if let Some(&(end, _)) = resolved.get(label)
                && end != *label
            {
                *label = end;
                count += 1;
            }
        }
        // The default is decided from its ORIGINAL target: reading it after the
        // case loop would compare against already-remapped arms, and a switch
        // whose default equals one of its cases (the shape this pass exists
        // for) would then keep a dangling edge into the relay it just removed
        // from every other arm.
        let original_default = *default;
        if let Some(&(end, _)) = resolved.get(&original_default)
            && end != original_default
        {
            *default = end;
            count += 1;
        }
    }
    count
}

fn unique_phi_value(incoming: &[(Operand, BlockId)], label: BlockId) -> Option<Operand> {
    let mut arms = incoming.iter().filter(|(_, from)| *from == label);
    let value = arms.next()?.0;
    arms.next().is_none().then_some(value)
}

/// Decide each edge of `source` on its own and return the PHI arms the
/// accepted ones add. An edge whose PHI translation is missing, ambiguous or
/// in conflict with an arm `source` already owns is cleared in `edges` and
/// keeps its relay; the caller decides whether the rest may still thread.
fn plan_thread_phis(
    func: &IrFunction,
    source: BlockId,
    edges: &mut [Option<(BlockId, BlockId)>],
    labels: &FxHashMap<BlockId, usize>,
    budget: usize,
) -> Vec<(usize, usize, Operand)> {
    let mut additions = Vec::new();
    // The relay through which `source` first reached each end: a second edge
    // into the same end becomes the same predecessor, so it must carry the
    // same values.
    let mut first_relay: FxHashMap<BlockId, BlockId> = FxHashMap::default();
    for edge in edges.iter_mut() {
        let Some((target, last)) = *edge else {
            continue;
        };
        let kept = additions.len();
        let earlier = first_relay.get(&target).copied();
        let accepted = (|| {
            let target_index = *labels.get(&target)?;
            for (instruction, inst) in func.blocks[target_index].instructions.iter().enumerate() {
                let Instruction::Phi { incoming, .. } = inst else {
                    continue;
                };
                let value = unique_phi_value(incoming, last)?;
                if incoming.iter().any(|(_, from)| *from == source) {
                    // Includes a direct other arm and implicit asm edges.
                    // Presence alone is NOT enough: the values must agree.
                    if !operands_equal(&value, &unique_phi_value(incoming, source)?) {
                        return None;
                    }
                } else if let Some(previous_last) = earlier {
                    // Both rewritten arms would become one predecessor in SSA.
                    if !operands_equal(&value, &unique_phi_value(incoming, previous_last)?) {
                        return None;
                    }
                } else {
                    if additions.len() == budget {
                        return None;
                    }
                    additions.push((target_index, instruction, value));
                }
            }
            Some(())
        })();
        if accepted.is_some() {
            first_relay.entry(target).or_insert(last);
        } else {
            additions.truncate(kept);
            *edge = None;
        }
    }
    additions
}

// ---------------------------------------------------------------------------
// Sub-pass: dead block elimination
// ---------------------------------------------------------------------------

/// Fold `CondBranch`/`Switch` terminators whose operand is a *direct* constant
/// into unconditional branches, width-normalized for Switch (two's-complement
/// comparison at the switch type's bit width — the same normalization the
/// backends' jump-table/compare-chain emission applies at runtime).
///
/// GCC folds `if (0)`, `while (0)`, `switch (3)`, ... in the front end at
/// every opt level, so dead regions never reach codegen and labeled dispatch
/// into a dead region (case/goto targets) survives with its live edge. LCCC
/// lowers these shapes to constant-condition terminators that this gate must
/// resolve *before* the reachability BFS, otherwise both successors look
/// live and dead-region calls are emitted (medce-1.c `link_error` at -O0).
///
/// Scope discipline: only direct `Operand::Const` is folded here. This gate
/// is a pure local CFG computation; cross-block constant resolution stays
/// `simplify_cfg`'s richer -O1+ contract (`fold_constant_cond_branches`).
/// A not-taken target can remain reachable through another predecessor.
/// Remove the dropped edge's phi entries immediately, not only entries from
/// dead blocks. Preserve a coincident asm-goto edge from the same predecessor.
/// Float condition constants keep C11 6.3.1.2 truthiness (NaN != 0 -> true);
/// float switch values are not a valid IR shape and are left unfolded.
fn fold_constant_terminators(func: &mut IrFunction) -> usize {
    let mut folded = 0usize;
    let mut dropped: FxHashMap<BlockId, FxHashSet<BlockId>> = FxHashMap::default();
    for block in &mut func.blocks {
        let target = match &block.terminator {
            Terminator::CondBranch {
                cond: Operand::Const(c),
                true_label,
                false_label,
            } => Some(if c.is_nonzero() {
                *true_label
            } else {
                *false_label
            }),
            Terminator::Switch {
                val: Operand::Const(c),
                cases,
                default,
                ty,
            } => constant_switch_target(c, *ty, cases, *default),
            _ => None,
        };
        let Some(target) = target else { continue };
        let asm_targets: FxHashSet<_> = asm_goto_successors(block).collect();
        for_each_terminator_target(&block.terminator, |old| {
            if old != target && !asm_targets.contains(&old) {
                dropped.entry(old).or_default().insert(block.label);
            }
        });
        block.terminator = Terminator::Branch(target);
        folded += 1;
    }
    if !dropped.is_empty() {
        let labels = build_label_to_idx(func);
        for (target, predecessors) in dropped {
            if let Some(&index) = labels.get(&target) {
                remove_phi_entries_from_set(&mut func.blocks[index], &predecessors);
            }
        }
    }
    folded
}

/// `CCC_NO_BOOL_RETURN`: keep every boolean-return branch (A/B measurement and
/// bisection). Presence is the answer, read once per process.
fn bool_return_disabled() -> bool {
    static DISABLED: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("CCC_NO_BOOL_RETURN").is_some());
    *DISABLED
}

/// The blocks whose branch the backend fuses with an asm goto's own flags
/// (`collect_asm_goto_cc_branch_values`), each with the flag object it reads:
/// `asm goto(... : "=@cc<cc>"(obj) ...)` ends its block, and the block it
/// falls through into holds `cond = load obj` and the branch on `cond`. The
/// branch costs no `setcc` and no memory round trip there; turning it into a
/// returned value would force the flag through the output object (`sete` to
/// the stack, a reload, a compare and a second `setcc`), so the
/// boolean-return fold leaves it alone.
fn asm_goto_flag_fallthroughs(func: &IrFunction) -> FxHashMap<BlockId, Value> {
    let mut out = FxHashMap::default();
    for block in &func.blocks {
        let (
            Some(Instruction::InlineAsm {
                outputs,
                goto_labels,
                ..
            }),
            Terminator::Branch(fallthrough),
        ) = (block.instructions.last(), &block.terminator)
        else {
            continue;
        };
        if !goto_labels.is_empty()
            && outputs.len() == 1
            && outputs[0]
                .0
                .trim_start_matches(['=', '+', '&', '%'])
                .starts_with("@cc")
        {
            out.insert(*fallthrough, outputs[0].1);
        }
    }
    out
}

/// Whether `block` is such a block: nothing but the load of the flag object
/// its asm goto wrote, feeding `cond`.
fn branches_on_asm_goto_flag_output(
    block: &BasicBlock,
    cond: Value,
    flag_fallthroughs: &FxHashMap<BlockId, Value>,
) -> bool {
    let Some(flag_object) = flag_fallthroughs.get(&block.label) else {
        return false;
    };
    matches!(
        block.instructions.as_slice(),
        [Instruction::Load { dest, ptr, .. }] if *dest == cond && ptr == flag_object
    )
}

/// `CondBranch(c, T, F)` where `T` and `F` are distinct, instruction-free
/// blocks returning the integer constants 1 and 0 (in either order) returns
/// the condition itself:
///
/// ```text
///   if (a < b) return 1; return 0;           ->  return a < b;
///   if ((m >> i) & 1) return 0; return 1;    ->  return !((m >> i) & 1);
/// ```
///
/// GCC 16.2 (phiopt) and Clang 23.1.4 (SimplifyCFG) return the flag; LCCC
/// kept a data-dependent branch into two return blocks (`cmpl; jge; movl $1,
/// %eax; ret; xorl %eax, %eax; ret` for `xorl; cmpl; setl; ret`), which costs
/// a misprediction per unpredictable bit test (sqlite3's `MASKBIT` guard,
/// `if (iCol >= 64 || (mask & MASKBIT(iCol)) == 0) return 0; return 1;`).
///
/// How the condition becomes the returned boolean, which is exactly 0 or 1
/// like the constants it replaces:
/// * a `Cmp` already is one (the frontend types its result `I32`): returned
///   as is, or recomputed with the inverted predicate -- integer predicates,
///   and float `==`/`!=`, whose inversion is exact under NaN; an ordered
///   float predicate is refused (`!(a < b)` is not `a >= b`);
/// * a `BitTest` is one in its own type: cast, or compared `== 0`;
/// * any other integer value is compared `!= 0` / `== 0`, the test
///   `CondBranch` itself performs.
///
/// The boolean is cast to the return type unless it already has it. `T` and
/// `F` keep their other predecessors and are swept with their last one. A
/// branch on an asm-goto `@cc` flag output is left to the backend's flag
/// fusion (`branches_on_asm_goto_flag_output`), and `CCC_NO_BOOL_RETURN`
/// keeps every such branch (bisection). The compare and cast that replace the
/// branch read only values the branch read
/// (or that dominate the compare it read), so the rewrite is sound on every
/// path, at every width, for every target.
fn fold_boolean_return_branches(
    func: &mut IrFunction,
    label_to_idx: &FxHashMap<BlockId, usize>,
) -> usize {
    let ret_ty = func.return_type;
    if !ret_ty.is_integer() || ret_ty.is_128bit() {
        return 0;
    }
    let returned_bit = |idx: usize| -> Option<bool> {
        let block = &func.blocks[idx];
        let Terminator::Return(Some(Operand::Const(c))) = &block.terminator else {
            return None;
        };
        if !block.instructions.is_empty() {
            return None;
        }
        match const_as_u128_masked(c, ret_ty)? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    };
    // Built on the first candidate: most functions have none.
    let mut flag_fallthroughs: Option<FxHashMap<BlockId, Value>> = None;
    // (branching block, condition, whether the branch returns the condition
    // itself rather than its complement)
    let mut plans: Vec<(usize, Value, bool)> = Vec::new();
    for (bi, block) in func.blocks.iter().enumerate() {
        let Terminator::CondBranch {
            cond: Operand::Value(cond),
            true_label,
            false_label,
        } = &block.terminator
        else {
            continue;
        };
        if true_label == false_label {
            continue;
        }
        let (Some(&t), Some(&f)) = (label_to_idx.get(true_label), label_to_idx.get(false_label))
        else {
            continue;
        };
        if let (Some(on_true), Some(on_false)) = (returned_bit(t), returned_bit(f))
            && on_true != on_false
            && !branches_on_asm_goto_flag_output(
                block,
                *cond,
                flag_fallthroughs.get_or_insert_with(|| asm_goto_flag_fallthroughs(func)),
            )
        {
            plans.push((bi, *cond, on_true));
        }
    }
    // The kill switch is consulted only once a candidate exists: the scan above
    // is the common, allocation-free path.
    if plans.is_empty() || bool_return_disabled() {
        return 0;
    }
    let wanted: FxHashSet<Value> = plans.iter().map(|&(_, cond, _)| cond).collect();
    let defs: FxHashMap<Value, Instruction> = func
        .blocks
        .iter()
        .flat_map(|b| &b.instructions)
        .filter_map(|inst| {
            let dest = inst.dest()?;
            wanted.contains(&dest).then(|| (dest, inst.clone()))
        })
        .collect();
    let mut next_id = func.sound_next_value_id();
    let mut folded = 0;
    for (bi, cond, keep) in plans {
        let Some(def) = defs.get(&cond) else {
            continue;
        };
        let Some((mut insts, value, ty)) = boolean_of_condition(def, cond, keep, &mut next_id)
        else {
            continue;
        };
        let value = if ty == ret_ty {
            value
        } else {
            let dest = Value(next_id);
            next_id += 1;
            insts.push(Instruction::Cast {
                dest,
                src: Operand::Value(value),
                from_ty: ty,
                to_ty: ret_ty,
            });
            dest
        };
        let block = &mut func.blocks[bi];
        block.extend_insts(insts, Span::dummy());
        block.terminator = Terminator::Return(Some(Operand::Value(value)));
        folded += 1;
    }
    func.next_value_id = next_id;
    folded
}

/// The instructions computing `cond != 0` (`keep`) or `cond == 0`, exactly 0
/// or 1, given `cond`'s definition; returns them, the boolean's value and its
/// type. `None` when the condition's type is unknown, not an integer, or
/// 128-bit, or when only an inexact inversion exists.
fn boolean_of_condition(
    def: &Instruction,
    cond: Value,
    keep: bool,
    next_id: &mut u32,
) -> Option<(Vec<Instruction>, Value, IrType)> {
    let mut fresh = || {
        let v = Value(*next_id);
        *next_id += 1;
        v
    };
    let test_zero = |dest: Value, ty: IrType| Instruction::Cmp {
        dest,
        op: if keep { IrCmpOp::Ne } else { IrCmpOp::Eq },
        lhs: Operand::Value(cond),
        rhs: Operand::Const(IrConst::zero(ty)),
        ty,
    };
    match def {
        Instruction::Cmp { .. } if keep => Some((Vec::new(), cond, IrType::I32)),
        Instruction::Cmp {
            op, lhs, rhs, ty, ..
        } => {
            let op = op.inverse_for(*ty)?;
            let dest = fresh();
            let inverted = Instruction::Cmp {
                dest,
                op,
                lhs: *lhs,
                rhs: *rhs,
                ty: *ty,
            };
            Some((vec![inverted], dest, IrType::I32))
        }
        Instruction::BinOp {
            op: IrBinOp::BitTest,
            ty,
            ..
        } if keep && ty.is_integer() && !ty.is_128bit() => Some((Vec::new(), cond, *ty)),
        _ => {
            let ty = def.result_type()?;
            if !ty.is_integer() || ty.is_128bit() {
                return None;
            }
            let dest = fresh();
            Some((vec![test_zero(dest, ty)], dest, IrType::I32))
        }
    }
}

/// Integer constant as u128 two's-complement bit pattern. `None` for float
/// constants (no valid Switch producer; conservative no-fold).
fn const_as_u128_masked(c: &IrConst, ty: IrType) -> Option<u128> {
    if !ty.is_integer() && ty != IrType::Ptr {
        return None;
    }
    let bits = ty.size() * 8;
    let mask = u128::MAX >> (128 - bits);
    Some((c.to_i128()? as u128) & mask)
}

/// The successor `Switch { cases, default, ty }` takes for the constant
/// selector `c`, or `None` when `c` or `ty` is not an integer.  Both sides
/// compare as `ty`-width bit patterns: a case is an i64 that the selector
/// width truncates or sign-extends, and the constant's carrier variant need
/// not match `ty` (an `I32(-1)` selector of a U32 switch, an `I128` whose low
/// half equals a case).  Every pass that folds a Switch on a constant --
/// this one, SCCP and the IPCP return evaluator -- must agree with the
/// backends here, so they share this function.
pub(crate) fn constant_switch_target(
    c: &IrConst,
    ty: IrType,
    cases: &[(i64, BlockId)],
    default: BlockId,
) -> Option<BlockId> {
    if !ty.is_integer() {
        return None;
    }
    let bits = const_as_u128_masked(c, ty)?;
    Some(
        cases
            .iter()
            .find(|(value, _)| const_as_u128_masked(&IrConst::I64(*value), ty) == Some(bits))
            .map_or(default, |(_, target)| *target),
    )
}

/// Opcode selects signed/unsigned ordering; type selects the operand width.
/// IrConst's signed carrier does not determine either. No floating evaluation.
fn cmp_integer_consts(op: IrCmpOp, ty: IrType, lhs: IrConst, rhs: IrConst) -> Option<bool> {
    let l = const_as_u128_masked(&lhs, ty)?;
    let r = const_as_u128_masked(&rhs, ty)?;
    let shift = 128 - ty.size() * 8;
    let signed = matches!(
        op,
        IrCmpOp::Slt | IrCmpOp::Sle | IrCmpOp::Sgt | IrCmpOp::Sge
    );
    let extend = |v: u128| {
        if signed {
            ((v << shift) as i128) >> shift
        } else {
            v as i128
        }
    };
    Some(op.eval_i128(extend(l), extend(r)))
}

/// Integer conversion: normalize the source, extend according to its type,
/// then reduce modulo the destination width. Retain the IR's canonical carrier
/// convention (unsigned sub-64-bit values use nonnegative I64 constants).
fn cast_integer_const(c: IrConst, from: IrType, to: IrType) -> Option<IrConst> {
    let bits = const_as_u128_masked(&c, from)?;
    let shift = 128 - from.size() * 8;
    let extended = if from.is_signed() {
        (((bits << shift) as i128) >> shift) as u128
    } else {
        bits
    };
    let bits = const_as_u128_masked(&IrConst::I128(extended as i128), to)?;
    Some(match to {
        IrType::I8 => IrConst::I8(bits as i8),
        IrType::I16 => IrConst::I16(bits as i16),
        IrType::I32 => IrConst::I32(bits as i32),
        IrType::I64 | IrType::U8 | IrType::U16 | IrType::U32 | IrType::U64 => {
            IrConst::I64(bits as i64)
        }
        IrType::I128 | IrType::U128 => IrConst::I128(bits as i128),
        IrType::Ptr => IrConst::ptr_int(bits as i64),
        _ => return None,
    })
}

fn integer_truth(c: IrConst) -> Option<bool> {
    Some(c.to_i128()? != 0)
}

/// Backend IR-integrity gate: remove every block unreachable from the entry
/// block, keeping the roots that carry observable semantics (LabelAddr /
/// static-local init labels, asm-goto targets). Runs verbatim at -O1+ as
/// part of simplify_cfg and — via the driver's pre-codegen hook — at every
/// opt level, so no backend can ever be handed a block without a
/// predecessor path from the entry block.
///
/// Why the -O0 hook exists: -O0 skips the optimizer entirely, but the
/// FRONTEND can still strand blocks. A nested short-circuit fold inside a
/// recursive `lower_condition_branch` (fold_comparison_pair:
/// `(x==0)||(x!=0)` -> true) terminates the current block with an
/// unconditional branch while the outer `||` arm's rhs_label block has
/// already been created and is lowered into afterwards. The stranded block
/// is unreachable, and its operands may reference values whose definitions
/// were removed together with the folded branch (gcc.c-torture
/// 20000314-1: the `*(char *) winds` arm kept a Load whose pointer value
/// lost its def; the x86 backend's session-26 hard gate — correctly —
/// refuses to materialise a value with no home and the compile ICEs).
/// Unreachable code has no observable semantics, so removing it is always
/// sound; reachable code is untouched. Phis and asm-goto label references
/// in surviving blocks are cleaned up below.
pub(crate) fn eliminate_unreachable_blocks(func: &mut IrFunction) -> usize {
    if func.blocks.len() <= 1 {
        return 0;
    }

    // Fold constant-condition terminators first (see fold_constant_terminators
    // for the soundness and GCC-parity argument) so the BFS below walks the
    // true CFG. The returned count feeds the caller's change tracking.
    let folded = fold_constant_terminators(func);

    let label_to_idx = build_label_to_idx(func);
    // Compute the set of blocks reachable from the entry block via BFS.
    let entry = func.blocks[0].label;
    let mut reachable = FxHashSet::default();
    reachable.insert(entry);
    let mut worklist = vec![entry];

    // Blocks referenced by static local initializers (&&label in global data).
    for &block_id in &func.global_init_label_blocks {
        if reachable.insert(block_id) {
            worklist.push(block_id);
        }
    }

    while let Some(block_id) = worklist.pop() {
        if let Some(&idx) = label_to_idx.get(&block_id) {
            for_each_terminator_target(&func.blocks[idx].terminator, |target| {
                if reachable.insert(target) {
                    worklist.push(target);
                }
            });
            for inst in &func.blocks[idx].instructions {
                if let Instruction::LabelAddr { label, .. } = inst {
                    if reachable.insert(*label) {
                        worklist.push(*label);
                    }
                }
                // Always mark asm goto target blocks as reachable.
                // The backend always emits the asm body (using $0 placeholders
                // for unsatisfiable immediate constraints), so goto target labels
                // must exist in the assembly output. Removing them would cause
                // linker errors when the asm template references %l[label].
                if let Instruction::InlineAsm { goto_labels, .. } = inst {
                    for (_, label) in goto_labels {
                        if reachable.insert(*label) {
                            worklist.push(*label);
                        }
                    }
                }
            }
        }
    }

    let dead_blocks: FxHashSet<BlockId> = func
        .blocks
        .iter()
        .map(|b| b.label)
        .filter(|label| !reachable.contains(label))
        .collect();

    if dead_blocks.is_empty() {
        return folded;
    }

    // Clean up phi nodes and InlineAsm goto_labels in reachable blocks.
    for block in &mut func.blocks {
        if !reachable.contains(&block.label) {
            continue;
        }
        remove_phi_entries_from_set(block, &dead_blocks);
        // Defensive: clean up InlineAsm goto_labels referencing dead blocks.
        for inst in &mut block.instructions {
            if let Instruction::InlineAsm { goto_labels, .. } = inst {
                goto_labels.retain(|(_, label)| !dead_blocks.contains(label));
            }
        }
    }

    let original_len = func.blocks.len();
    func.blocks.retain(|b| reachable.contains(&b.label));
    folded + (original_len - func.blocks.len())
}

// ---------------------------------------------------------------------------
// Sub-pass: trivial phi simplification
// ---------------------------------------------------------------------------

/// Simplify trivial phi nodes: phi nodes with exactly one incoming edge,
/// or where all incoming values are identical, are replaced with Copy.
///
/// This is critical for patterns like `if (1 || expr)` where the `||`
/// short-circuit generates a phi that merges two paths, but after constant
/// branch folding removes the dead path, the phi has only one incoming
/// edge remaining.
fn simplify_trivial_phis(func: &mut IrFunction) -> usize {
    let mut count = 0;
    for block in &mut func.blocks {
        let mut replaced_a_phi = false;
        for inst in &mut block.instructions {
            if let Instruction::Phi { dest, incoming, .. } = inst {
                let replacement = if incoming.len() == 1 {
                    Some(incoming[0].0)
                } else if incoming.len() > 1 {
                    let first = &incoming[0].0;
                    if incoming.iter().all(|(val, _)| operands_equal(val, first)) {
                        Some(*first)
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(src) = replacement {
                    *inst = Instruction::Copy { dest: *dest, src };
                    replaced_a_phi = true;
                    count += 1;
                }
            }
        }
        // Collapsing a phi to a Copy *in place* strands every phi that followed
        // it behind a non-phi instruction. Only some of a block's phis are
        // trivial in general, so this is the common case rather than a corner
        // one. Sinking the Copy below the phi prefix is sound: phis execute
        // simultaneously on block entry, so none of them can read this Copy.
        if replaced_a_phi {
            super::restore_phi_prefix(block);
        }
    }
    count
}

// ---------------------------------------------------------------------------
// Sub-pass: single-predecessor block merging
// ---------------------------------------------------------------------------

/// Merge single-predecessor blocks into their predecessor.
///
/// When block A ends with `Branch(B)` and B has exactly one predecessor (A),
/// the two blocks can be fused: B's instructions are appended to A and A
/// inherits B's terminator.
///
/// This is critical for stack frame reduction after inlining: each inlined
/// function body creates a chain of blocks connected by unconditional branches.
/// Without fusion, SSA values crossing these artificial block boundaries are
/// classified as multi-block and each gets a permanent stack slot (8 bytes).
fn merge_single_pred_blocks(func: &mut IrFunction) -> usize {
    if func.blocks.len() <= 1 || std::env::var("CCC_NO_MERGE_BLOCKS").is_ok() {
        return 0;
    }

    let (pred_count, _) = build_pred_info(func);
    let label_to_idx = build_label_to_idx(func);

    // Precompute sets of blocks that must keep their identity:
    // - blocks referenced by LabelAddr (computed goto targets)
    // - blocks referenced by InlineAsm goto_labels
    // - blocks referenced by global_init_label_blocks
    let (label_addr_targets, asm_goto_targets) = collect_unmergeable_targets(func);

    let fusions = find_fusion_candidates(
        func,
        &pred_count,
        &label_to_idx,
        &label_addr_targets,
        &asm_goto_targets,
    );

    if fusions.is_empty() {
        return 0;
    }

    let count = fusions.len();
    execute_fusions(func, &fusions);
    patch_absorbed_references(func, &fusions);
    count
}

/// Precompute sets of blocks that cannot be merged because they are referenced
/// by LabelAddr instructions or InlineAsm goto_labels across the function.
///
/// Computing these once avoids O(blocks * instructions) scans per fusion candidate.
fn collect_unmergeable_targets(func: &IrFunction) -> (FxHashSet<BlockId>, FxHashSet<BlockId>) {
    let mut label_addr_targets = FxHashSet::default();
    let mut asm_goto_targets = FxHashSet::default();

    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::LabelAddr { label, .. } = inst {
                label_addr_targets.insert(*label);
            }
            if let Instruction::InlineAsm { goto_labels, .. } = inst {
                for (_, label) in goto_labels {
                    asm_goto_targets.insert(*label);
                }
            }
        }
    }

    (label_addr_targets, asm_goto_targets)
}

/// Find (pred_idx, succ_idx) pairs where the predecessor can absorb the successor.
fn find_fusion_candidates(
    func: &IrFunction,
    pred_count: &FxHashMap<BlockId, u32>,
    label_to_idx: &FxHashMap<BlockId, usize>,
    label_addr_targets: &FxHashSet<BlockId>,
    asm_goto_targets: &FxHashSet<BlockId>,
) -> Vec<(usize, usize)> {
    let entry_label = func.blocks[0].label;
    let mut fusions = Vec::with_capacity(16);
    let mut absorbed: FxHashSet<usize> = FxHashSet::default();
    let mut absorbers: FxHashSet<usize> = FxHashSet::default();

    for (idx, block) in func.blocks.iter().enumerate() {
        let target = match &block.terminator {
            Terminator::Branch(t) => t,
            _ => continue,
        };

        if *target == entry_label {
            continue;
        }
        if pred_count.get(target).copied().unwrap_or(0) != 1 {
            continue;
        }

        let &succ_idx = match label_to_idx.get(target) {
            Some(si) => si,
            None => continue,
        };

        if idx == succ_idx {
            continue;
        }
        if absorbed.contains(&succ_idx) || absorbers.contains(&succ_idx) {
            continue;
        }
        if absorbed.contains(&idx) {
            continue;
        }

        // An asm-goto source is not a single-successor block even when its
        // terminator is Branch. Absorbing its fallthrough can coalesce two
        // different PHI values under one predecessor label (the implicit asm
        // exit versus normal fallthrough). Keep both sides of this boundary.
        let has_asm_goto = block.instructions.iter()
            .chain(&func.blocks[succ_idx].instructions).any(|inst| {
                matches!(inst, Instruction::InlineAsm { goto_labels, .. } if !goto_labels.is_empty())
            });
        if has_asm_goto {
            continue;
        }

        // Target is referenced by LabelAddr or asm goto — must keep identity.
        if label_addr_targets.contains(target) {
            continue;
        }
        if asm_goto_targets.contains(target) {
            continue;
        }

        // Target is referenced by global init (&&label in global data).
        if func.global_init_label_blocks.contains(target) {
            continue;
        }

        fusions.push((idx, succ_idx));
        absorbed.insert(succ_idx);
        absorbers.insert(idx);
    }

    fusions
}

/// Execute fusions: move successor instructions/terminator into predecessor.
fn execute_fusions(func: &mut IrFunction, fusions: &[(usize, usize)]) {
    for &(pred_idx, succ_idx) in fusions {
        // Take the debug arrays BEFORE the instructions: `take_parallel_debug`
        // validates against the instruction count still in place.
        let (succ_spans, succ_ids) = func.blocks[succ_idx].take_parallel_debug();
        let succ_instructions = std::mem::take(&mut func.blocks[succ_idx].instructions);
        let succ_terminator = std::mem::replace(
            &mut func.blocks[succ_idx].terminator,
            Terminator::Unreachable,
        );
        let pred_label = func.blocks[pred_idx].label;
        let succ_label = func.blocks[succ_idx].label;

        // Convert phi nodes to Copy (single-predecessor, so each Phi has one entry).
        let mut converted_instructions = Vec::with_capacity(succ_instructions.len());

        for inst in succ_instructions.into_iter() {
            if let Instruction::Phi { dest, incoming, .. } = &inst {
                let src = incoming
                    .iter()
                    .find(|(_, label)| *label == pred_label)
                    .map(|(op, _)| *op)
                    .unwrap_or_else(|| {
                        // Fallback: single-pred blocks should always have a matching entry.
                        debug_assert!(
                            !incoming.is_empty(),
                            "Phi with no incoming in single-pred block"
                        );
                        if !incoming.is_empty() {
                            incoming[0].0
                        } else {
                            Operand::Const(IrConst::I64(0))
                        }
                    });
                converted_instructions.push(Instruction::Copy { dest: *dest, src });
            } else {
                converted_instructions.push(inst);
            }
        }

        // Fuse the debug arrays by the same sparse-or-parallel law as
        // `append_spanned_inline`, but first materialize the predecessor's
        // side when only the successor tracks it.  Padding is concrete: an
        // untracked side contributes dummy spans / NO_INLINE_INSTANCE, never
        // an invented inline instance.  Recomputing from the taken successor
        // arrays (instead of a `track_ids` guess) keeps ids parallel when one
        // side is sparse and the other dense.
        let converted_len = converted_instructions.len();
        let pred_tracked = func.blocks[pred_idx].spans_parallel();
        let pred_inline = func.blocks[pred_idx].inline_ids_parallel();
        let final_tracked = pred_tracked || !succ_spans.is_empty();
        let final_inline = pred_inline || !succ_ids.is_empty();
        if final_tracked && !pred_tracked {
            let pred_inst_len = func.blocks[pred_idx].instructions.len();
            func.blocks[pred_idx]
                .source_spans
                .resize(pred_inst_len, crate::common::source::Span::dummy());
        }
        if final_inline && !pred_inline {
            let pred_inst_len = func.blocks[pred_idx].instructions.len();
            func.blocks[pred_idx]
                .source_inline_ids
                .resize(pred_inst_len, crate::ir::instruction::NO_INLINE_INSTANCE);
        }
        let mut converted_spans = if final_tracked {
            vec![crate::common::source::Span::dummy(); converted_len]
        } else {
            Vec::new()
        };
        if final_tracked {
            for (i, span) in succ_spans.iter().enumerate().take(converted_len) {
                converted_spans[i] = *span;
            }
        }
        let mut converted_ids = if final_inline {
            vec![crate::ir::instruction::NO_INLINE_INSTANCE; converted_len]
        } else {
            Vec::new()
        };
        if final_inline {
            for (i, id) in succ_ids.iter().enumerate().take(converted_len) {
                converted_ids[i] = *id;
            }
        }
        func.blocks[pred_idx]
            .instructions
            .extend(converted_instructions);
        func.blocks[pred_idx].terminator = succ_terminator;
        if final_tracked {
            func.blocks[pred_idx].source_spans.extend(converted_spans);
        }
        if final_inline {
            func.blocks[pred_idx]
                .source_inline_ids
                .extend(converted_ids);
        }
        // The successor's terminator statement now ends the predecessor; move
        // its recorded span/provenance with it so the branch/return keeps its
        // line and inline frame.
        if let Some(span) = func
            .terminator_spans
            .span_of(succ_label, &func.blocks[pred_idx].terminator)
        {
            let inline_id = func
                .terminator_spans
                .inline_of(succ_label, &func.blocks[pred_idx].terminator);
            func.terminator_spans.record_inline(
                pred_label,
                span,
                inline_id,
                &func.blocks[pred_idx].terminator,
            );
        }
    }
}

/// After fusing blocks, update phi nodes and terminators in all blocks to
/// replace references to absorbed block labels with their predecessor labels.
fn patch_absorbed_references(func: &mut IrFunction, fusions: &[(usize, usize)]) {
    let absorbed_to_pred: FxHashMap<BlockId, BlockId> = fusions
        .iter()
        .map(|&(pred_idx, succ_idx)| (func.blocks[succ_idx].label, func.blocks[pred_idx].label))
        .collect();

    for block in &mut func.blocks {
        for inst in &mut block.instructions {
            if let Instruction::Phi { incoming, .. } = inst {
                for (_, label) in incoming.iter_mut() {
                    if let Some(&new_label) = absorbed_to_pred.get(label) {
                        *label = new_label;
                    }
                }
            }
        }
        remap_terminator_targets(&mut block.terminator, &absorbed_to_pred);
    }
}

// ---------------------------------------------------------------------------
// Value resolution helpers
// ---------------------------------------------------------------------------

/// Build a map from Value -> (block_index, instruction_index) for the entire function.
fn build_global_value_map(func: &IrFunction) -> FxHashMap<Value, (usize, usize)> {
    let mut map = FxHashMap::default();
    for (bi, block) in func.blocks.iter().enumerate() {
        for (ii, inst) in block.instructions.iter().enumerate() {
            let dest = match inst {
                Instruction::Copy { dest, .. }
                | Instruction::Phi { dest, .. }
                | Instruction::Cmp { dest, .. }
                | Instruction::Cast { dest, .. }
                | Instruction::Select { dest, .. }
                | Instruction::BinOp { dest, .. }
                | Instruction::UnaryOp { dest, .. } => Some(*dest),
                _ => None,
            };
            if let Some(d) = dest {
                map.insert(d, (bi, ii));
            }
        }
    }
    map
}

/// Resolve a Value to a constant by following its definition chain across blocks.
///
/// This handles chains like: Phi → Copy → Cmp(Ne, Cast(Phi), 0) where the inner
/// Phi has collapsed to a constant but the outer chain spans multiple blocks.
fn resolve_value_globally(
    func: &IrFunction,
    v: Value,
    val_map: &FxHashMap<Value, (usize, usize)>,
    depth: usize,
) -> Option<IrConst> {
    if depth > MAX_GLOBAL_RESOLVE_DEPTH {
        return None;
    }
    let &(bi, ii) = val_map.get(&v)?;
    let inst = &func.blocks[bi].instructions[ii];
    match inst {
        Instruction::Copy {
            src: Operand::Const(c),
            ..
        } => Some(*c),
        Instruction::Copy {
            src: Operand::Value(sv),
            ..
        } => resolve_value_globally(func, *sv, val_map, depth + 1),
        Instruction::Phi { incoming, .. } => {
            // All incoming must be the same constant.
            let mut common_val: Option<i128> = None;
            let mut first_const: Option<IrConst> = None;
            for (op, _) in incoming {
                let c = match op {
                    Operand::Const(c) => Some(*c),
                    Operand::Value(pv) => resolve_value_globally(func, *pv, val_map, depth + 1),
                };
                match c {
                    Some(c) => {
                        let ci = c.to_i128()?;
                        if let Some(prev) = common_val {
                            if prev != ci {
                                return None;
                            }
                        } else {
                            common_val = Some(ci);
                            first_const = Some(c);
                        }
                    }
                    None => return None,
                }
            }
            first_const
        }
        Instruction::Cmp {
            op, lhs, rhs, ty, ..
        } => {
            let l = resolve_operand_globally(func, lhs, val_map, depth + 1)?;
            let r = resolve_operand_globally(func, rhs, val_map, depth + 1)?;
            let result = cmp_integer_consts(*op, *ty, l, r)?;
            Some(IrConst::I32(if result { 1 } else { 0 }))
        }
        Instruction::Cast {
            src,
            from_ty,
            to_ty,
            ..
        } => {
            let c = resolve_operand_globally(func, src, val_map, depth + 1)?;
            cast_integer_const(c, *from_ty, *to_ty)
        }
        Instruction::Select {
            cond,
            true_val,
            false_val,
            ..
        } => {
            let cond_val = resolve_operand_globally(func, cond, val_map, depth + 1)?;
            let chosen = if integer_truth(cond_val)? {
                true_val
            } else {
                false_val
            };
            match chosen {
                Operand::Const(c) => Some(*c),
                Operand::Value(cv) => resolve_value_globally(func, *cv, val_map, depth + 1),
            }
        }
        _ => None,
    }
}

/// Resolve an operand without discarding its carrier or high bits.
fn resolve_operand_globally(
    func: &IrFunction,
    op: &Operand,
    val_map: &FxHashMap<Value, (usize, usize)>,
    depth: usize,
) -> Option<IrConst> {
    match op {
        Operand::Const(c) => Some(*c),
        Operand::Value(v) => resolve_value_globally(func, *v, val_map, depth),
    }
}

/// Look through Copy, Phi, Cmp, and Select instructions in a block to resolve
/// a Value to a constant. This allows constant branch/switch folding to see
/// through instructions created by previous simplifications within the same
/// cfg_simplify fixpoint loop, without waiting for a separate copy_prop pass.
fn resolve_value_to_const_in_block(block: &BasicBlock, v: Value) -> Option<IrConst> {
    resolve_value_in_block(block, v, 0)
}

fn resolve_value_in_block(block: &BasicBlock, v: Value, depth: usize) -> Option<IrConst> {
    if depth > MAX_GLOBAL_RESOLVE_DEPTH {
        return None;
    }
    for inst in &block.instructions {
        match inst {
            Instruction::Copy {
                dest,
                src: Operand::Const(c),
            } if *dest == v => {
                return Some(*c);
            }
            Instruction::Phi { dest, incoming, .. } if *dest == v => {
                // Check if all incoming values are the same constant.
                let mut common_val: Option<i128> = None;
                let mut first_const: Option<IrConst> = None;
                for (op, _) in incoming {
                    match op {
                        Operand::Const(c) => {
                            let ci = c.to_i128()?;
                            if let Some(prev) = common_val {
                                if prev != ci {
                                    return None;
                                }
                            } else {
                                common_val = Some(ci);
                                first_const = Some(*c);
                            }
                        }
                        _ => return None,
                    }
                }
                return first_const;
            }
            Instruction::Cmp {
                dest,
                op,
                lhs,
                rhs,
                ty,
            } if *dest == v => {
                let l = resolve_operand_in_block(block, lhs, depth + 1)?;
                let r = resolve_operand_in_block(block, rhs, depth + 1)?;
                let result = cmp_integer_consts(*op, *ty, l, r)?;
                return Some(IrConst::I32(if result { 1 } else { 0 }));
            }
            Instruction::Select {
                dest,
                cond,
                true_val,
                false_val,
                ..
            } if *dest == v => {
                let cond_const = resolve_operand_in_block(block, cond, depth + 1)?;
                let chosen = if integer_truth(cond_const)? {
                    true_val
                } else {
                    false_val
                };
                return match chosen {
                    Operand::Const(c) => Some(*c),
                    Operand::Value(cv) => resolve_value_in_block(block, *cv, depth + 1),
                };
            }
            _ => {}
        }
    }
    None
}

/// Resolve an operand within a single block, retaining full precision.
fn resolve_operand_in_block(block: &BasicBlock, op: &Operand, depth: usize) -> Option<IrConst> {
    match op {
        Operand::Const(c) => Some(*c),
        Operand::Value(v) => resolve_value_in_block(block, *v, depth),
    }
}

/// Compare two operands for structural equality.
fn operands_equal(a: &Operand, b: &Operand) -> bool {
    match (a, b) {
        (Operand::Value(v1), Operand::Value(v2)) => v1.0 == v2.0,
        (Operand::Const(c1), Operand::Const(c2)) => consts_equal_for_phi(c1, c2),
        _ => false,
    }
}

/// Compare two IR constants for phi simplification.
/// Integer constants of different widths but same numeric value are considered
/// equal (e.g., I32(0) == I64(0)). Compare the full 128-bit value: narrowing
/// here would equate constants whose low 64 bits agree but whose truth values
/// differ. Floating constants only compare equal through their exact hash keys.
fn consts_equal_for_phi(a: &IrConst, b: &IrConst) -> bool {
    if a.to_hash_key() == b.to_hash_key() {
        return true;
    }
    match (a.to_i128(), b.to_i128()) {
        (Some(va), Some(vb)) => va == vb,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::module::IrParam;

    fn parameterized_conditional(
        unreachable_on_true: bool,
        unreachable_instructions: Vec<Instruction>,
    ) -> IrFunction {
        let param = IrParam {
            ty: IrType::I32,
            noalias: false,
            struct_size: None,
            struct_align: None,
            param_align: None,
            struct_eightbyte_classes: Vec::new(),
            is_f128_sse: false,
            fp_agg_class: None,
        };
        let mut func = IrFunction::new("unreachable_edge".into(), IrType::I32, vec![param], false);
        let unreachable = BlockId(1);
        let live = BlockId(2);
        let (true_label, false_label) = if unreachable_on_true {
            (unreachable, live)
        } else {
            (live, unreachable)
        };
        func.blocks.push(make_block(
            BlockId(0),
            vec![Instruction::ParamRef {
                dest: Value(0),
                param_idx: 0,
                ty: IrType::I32,
            }],
            Terminator::CondBranch {
                cond: Operand::Value(Value(0)),
                true_label,
                false_label,
            },
        ));
        func.blocks.push(make_block(
            unreachable,
            unreachable_instructions,
            Terminator::Unreachable,
        ));
        func.blocks.push(make_block(
            live,
            Vec::new(),
            Terminator::Return(Some(Operand::Const(IrConst::I32(42)))),
        ));
        func.next_value_id = 2;
        func.next_label = 3;
        func
    }

    #[test]
    fn conditional_edge_to_empty_unreachable_is_pruned_for_either_polarity() {
        for unreachable_on_true in [false, true] {
            let mut func = parameterized_conditional(unreachable_on_true, Vec::new());
            assert!(simplify_cfg(&mut func) > 0);
            assert!(
                !func
                    .blocks
                    .iter()
                    .any(|block| matches!(&block.terminator, Terminator::CondBranch { .. })),
                "the surviving defined edge must no longer be conditional"
            );
            assert!(
                !func.blocks.iter().any(|block| block.label == BlockId(1)),
                "the now-unreferenced empty unreachable block should be removed"
            );
            assert!(func.blocks.iter().any(|block| matches!(
                &block.terminator,
                Terminator::Return(Some(Operand::Const(IrConst::I32(42))))
            )));
            let mut violations = Vec::new();
            crate::passes::verify::verify_function(
                &func,
                "unreachable-edge-pruning",
                &mut violations,
            );
            assert!(violations.is_empty(), "{violations:?}");
        }
    }

    #[test]
    fn conditional_edge_to_explicit_trap_is_not_pruned() {
        let mut func = parameterized_conditional(true, Vec::new());
        func.blocks[1].terminator = Terminator::Trap;

        assert_eq!(simplify_cfg(&mut func), 0);
        assert!(matches!(
            &func.blocks[0].terminator,
            Terminator::CondBranch {
                true_label: BlockId(1),
                false_label: BlockId(2),
                ..
            }
        ));
        assert!(matches!(func.blocks[1].terminator, Terminator::Trap));
    }

    #[test]
    fn conditional_unreachable_edge_preserves_the_live_successors_phi() {
        let mut func = parameterized_conditional(true, Vec::new());
        func.blocks[2].instructions.push(Instruction::Phi {
            dest: Value(2),
            ty: IrType::I32,
            incoming: vec![(Operand::Const(IrConst::I32(42)), BlockId(0))],
        });
        func.blocks[2].terminator = Terminator::Return(Some(Operand::Value(Value(2))));
        func.next_value_id = 3;

        assert!(simplify_cfg(&mut func) > 0);
        let mut violations = Vec::new();
        crate::passes::verify::verify_function(&func, "unreachable-edge-live-phi", &mut violations);
        assert!(violations.is_empty(), "{violations:?}");
        assert!(!func.blocks.iter().any(|block| {
            block
                .instructions
                .iter()
                .any(|inst| matches!(inst, Instruction::Phi { .. }))
        }));
    }

    #[test]
    fn two_empty_unreachable_successors_are_not_arbitrarily_rewritten() {
        let mut func = parameterized_conditional(false, Vec::new());
        func.blocks[2].terminator = Terminator::Unreachable;
        assert_eq!(simplify_cfg(&mut func), 0);
        assert!(matches!(
            &func.blocks[0].terminator,
            Terminator::CondBranch {
                true_label: BlockId(2),
                false_label: BlockId(1),
                ..
            }
        ));
    }

    #[test]
    fn conditional_edge_to_nonempty_unreachable_is_conservatively_kept() {
        let mut func = parameterized_conditional(
            true,
            vec![Instruction::InlineAsm {
                template: "nop".into(),
                outputs: Vec::new(),
                inputs: Vec::new(),
                clobbers: vec!["memory".into()],
                operand_types: Vec::new(),
                goto_labels: Vec::new(),
                input_symbols: Vec::new(),
                seg_overrides: Vec::new(),
            }],
        );
        assert_eq!(simplify_cfg(&mut func), 0);
        assert!(matches!(
            &func.blocks[0].terminator,
            Terminator::CondBranch {
                true_label: BlockId(1),
                false_label: BlockId(2),
                ..
            }
        ));
        assert!(matches!(
            func.blocks[1].instructions.as_slice(),
            [Instruction::InlineAsm { .. }]
        ));
    }

    #[test]
    fn conditional_with_two_defined_successors_is_preserved() {
        let mut func = parameterized_conditional(false, Vec::new());
        func.blocks[1].terminator = Terminator::Return(Some(Operand::Const(IrConst::I32(17))));
        assert_eq!(simplify_cfg(&mut func), 0);
        assert!(matches!(
            &func.blocks[0].terminator,
            Terminator::CondBranch {
                true_label: BlockId(2),
                false_label: BlockId(1),
                ..
            }
        ));
    }

    #[test]
    fn pruning_constant_edges_repairs_live_phis_even_without_dead_blocks() {
        for switch in [false, true] {
            for asm_edge in [false, true] {
                for dead_block in [false, true] {
                    let mut f = IrFunction::new("live_phi".into(), IrType::I32, vec![], false);
                    f.next_label = 4;
                    f.next_value_id = 1;
                    let terminator = if switch {
                        Terminator::Switch {
                            val: Operand::Const(IrConst::I32(1)),
                            cases: vec![(1, BlockId(1)), (2, BlockId(2)), (3, BlockId(2))],
                            default: BlockId(2),
                            ty: IrType::I32,
                        }
                    } else {
                        Terminator::CondBranch {
                            cond: Operand::Const(IrConst::I32(1)),
                            true_label: BlockId(1),
                            false_label: BlockId(2),
                        }
                    };
                    let instructions = if asm_edge {
                        vec![Instruction::InlineAsm {
                            template: "# edge %l[merge]".into(),
                            outputs: vec![],
                            inputs: vec![],
                            clobbers: vec![],
                            operand_types: vec![],
                            goto_labels: vec![("merge".into(), BlockId(2))],
                            input_symbols: vec![],
                            seg_overrides: vec![],
                        }]
                    } else {
                        vec![]
                    };
                    f.blocks
                        .push(make_block(BlockId(0), instructions, terminator));
                    f.blocks.push(make_block(
                        BlockId(1),
                        vec![],
                        Terminator::Branch(BlockId(2)),
                    ));
                    let mut incoming = vec![
                        (Operand::Const(IrConst::I32(10)), BlockId(0)),
                        (Operand::Const(IrConst::I32(20)), BlockId(1)),
                    ];
                    if dead_block {
                        incoming.push((Operand::Const(IrConst::I32(30)), BlockId(3)));
                    }
                    f.blocks.push(make_block(
                        BlockId(2),
                        vec![Instruction::Phi {
                            dest: Value(0),
                            ty: IrType::I32,
                            incoming,
                        }],
                        Terminator::Return(Some(Operand::Value(Value(0)))),
                    ));
                    if dead_block {
                        f.blocks.push(make_block(
                            BlockId(3),
                            vec![],
                            Terminator::Branch(BlockId(2)),
                        ));
                    }
                    assert_eq!(
                        eliminate_unreachable_blocks(&mut f),
                        1 + usize::from(dead_block)
                    );
                    assert_eq!(f.blocks.len(), 3);
                    let Instruction::Phi { incoming, .. } = &f.blocks[2].instructions[0] else {
                        panic!("lost phi")
                    };
                    assert_eq!(incoming.len(), 1 + usize::from(asm_edge));
                    assert_eq!(incoming.iter().any(|(_, p)| *p == BlockId(0)), asm_edge);
                    let mut errors = Vec::new();
                    crate::passes::verify::verify_function(
                        &f,
                        "constant-edge-pruning",
                        &mut errors,
                    );
                    assert!(errors.is_empty(), "{errors:?}");
                }
            }
        }
    }

    /// Create a basic block for testing. Reduces boilerplate since
    /// `source_spans` is always empty in tests.
    /// Regression (2026-11-19): `thread_switch_case_relays` must terminate.
    ///
    /// The first implementation read `forwarding::resolve`'s SECOND tuple field
    /// (the last forwarding vertex) as the thread destination, so a case edge
    /// was retargeted to the relay's successor and the counter still
    /// incremented -- `simplify_cfg`'s fixpoint then spun forever. It wedged a
    /// Linux kernel build in `thread_switch_case_relays -> build_pred_info` for
    /// 6+ minutes of CPU on `mm/vmstat.o`. This test drives the real fixpoint
    /// on the exact shape (switch -> empty relay -> body) and asserts the
    /// rewrite lands, which a self-retargeting implementation cannot do.
    #[test]
    fn switch_case_relay_threads_to_the_terminal_block() {
        // The pass is opt-in; drive the un-gated implementation directly so the
        // test does not depend on the environment variable.
        let body = BlockId(9);
        let mut func = IrFunction::new("relay".into(), IrType::Void, vec![], false);
        func.blocks.push(make_block(
            BlockId(1),
            vec![Instruction::Copy {
                dest: Value(1),
                src: Operand::Value(Value(0)),
            }],
            Terminator::Switch {
                val: Operand::Value(Value(0)),
                cases: vec![(0, BlockId(2)), (1, BlockId(3))],
                default: BlockId(2),
                ty: IrType::I32,
            },
        ));
        func.blocks
            .push(make_block(BlockId(2), Vec::new(), Terminator::Branch(body)));
        func.blocks
            .push(make_block(BlockId(3), Vec::new(), Terminator::Branch(body)));
        func.blocks.push(make_block(
            body,
            vec![Instruction::Copy {
                dest: Value(2),
                src: Operand::Value(Value(1)),
            }],
            Terminator::Return(Some(Operand::Value(Value(2)))),
        ));
        let label_to_idx = build_label_to_idx(&func);
        let changed = thread_switch_case_relays_impl(&mut func, &label_to_idx);
        assert!(changed > 0, "the two relays must be threaded");
        let Terminator::Switch { cases, default, .. } = &func.blocks[0].terminator else {
            panic!("the switch terminator must survive threading");
        };
        assert_eq!(
            cases.iter().map(|(_, l)| *l).collect::<Vec<_>>(),
            vec![body, body],
            "case edges must land on the terminal block, not on the relay"
        );
        assert_eq!(*default, body);
        // A second call must be a no-op: the fixpoint relies on that.
        let map_again = build_label_to_idx(&func);
        let again = thread_switch_case_relays_impl(&mut func, &map_again);
        assert_eq!(again, 0, "threading must reach a fixpoint in ONE call");
    }

    /// A multi-predecessor relay is not threadable by redirection: retargeting
    /// one edge would delete a block that another edge still needs.
    #[test]
    fn switch_case_relay_with_two_predecessors_is_kept() {
        let relay = BlockId(2);
        let body = BlockId(3);
        let mut func = IrFunction::new("relay2".into(), IrType::Void, vec![], false);
        func.blocks.push(make_block(
            BlockId(1),
            vec![],
            Terminator::Switch {
                val: Operand::Value(Value(0)),
                cases: vec![(0, relay)],
                default: BlockId(4),
                ty: IrType::I32,
            },
        ));
        // The second predecessor is NOT an empty relay (it carries a Copy), so
        // the only block under test is `relay` itself and the expected count is
        // exactly zero. An empty second predecessor would have been threaded on
        // its own account and made the assertion meaningless.
        func.blocks.push(make_block(
            BlockId(4),
            vec![Instruction::Copy {
                dest: Value(7),
                src: Operand::Value(Value(0)),
            }],
            Terminator::Branch(relay),
        ));
        func.blocks
            .push(make_block(relay, vec![], Terminator::Branch(body)));
        func.blocks.push(make_block(
            body,
            vec![],
            Terminator::Return(Some(Operand::Const(IrConst::I32(0)))),
        ));
        let map = build_label_to_idx(&func);
        let changed = thread_switch_case_relays_impl(&mut func, &map);
        assert_eq!(changed, 0, "a shared relay must not be threaded");
    }

    /// A relay that feeds a PHI arm is kept: removing it requires rewriting the
    /// destination PHI in the same transaction.
    #[test]
    fn switch_case_relay_feeding_a_phi_is_kept() {
        let relay = BlockId(2);
        let mut func = IrFunction::new("relay3".into(), IrType::Void, vec![], false);
        func.blocks.push(make_block(
            BlockId(1),
            vec![],
            Terminator::Switch {
                val: Operand::Value(Value(0)),
                cases: vec![(0, relay)],
                default: BlockId(3),
                ty: IrType::I32,
            },
        ));
        func.blocks
            .push(make_block(relay, vec![], Terminator::Branch(BlockId(4))));
        func.blocks.push(make_block(
            BlockId(3),
            vec![],
            Terminator::Branch(BlockId(4)),
        ));
        func.blocks.push(make_block(
            BlockId(4),
            vec![Instruction::Phi {
                dest: Value(5),
                incoming: vec![
                    (Operand::Const(IrConst::I32(1)), relay),
                    (Operand::Const(IrConst::I32(2)), BlockId(3)),
                ],
                ty: IrType::I32,
            }],
            Terminator::Return(Some(Operand::Value(Value(5)))),
        ));
        let map = build_label_to_idx(&func);
        let changed = thread_switch_case_relays_impl(&mut func, &map);
        assert_eq!(changed, 0, "a PHI-feeding relay must not be threaded");
    }

    fn make_block(
        label: BlockId,
        instructions: Vec<Instruction>,
        terminator: Terminator,
    ) -> BasicBlock {
        BasicBlock {
            label,
            instructions,
            terminator,
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        }
    }

    // Each resolver sees the same legal, straight-line definition. Compare
    // results independently so a local failure cannot mask the global result.
    fn resolved_instruction(inst: Instruction, global: bool) -> Option<IrConst> {
        let mut f = IrFunction::new("constant_probe".into(), IrType::Void, vec![], false);
        f.blocks
            .push(make_block(BlockId(0), vec![inst], Terminator::Return(None)));
        f.next_label = 1;
        let mut violations = Vec::new();
        crate::passes::verify::verify_function(&f, "constant-probe", &mut violations);
        assert!(violations.is_empty(), "{violations:?}");
        if global {
            resolve_value_globally(&f, Value(0), &build_global_value_map(&f), 0)
        } else {
            resolve_value_to_const_in_block(&f.blocks[0], Value(0))
        }
    }

    #[test]
    fn folding_a_terminator_preserves_an_asm_goto_phi_arm() {
        for term in [
            Terminator::CondBranch {
                cond: Operand::Const(IrConst::I32(0)),
                true_label: BlockId(1),
                false_label: BlockId(2),
            },
            Terminator::Switch {
                val: Operand::Const(IrConst::I32(0)),
                cases: vec![(1, BlockId(1))],
                default: BlockId(2),
                ty: IrType::I32,
            },
        ] {
            let mut f = IrFunction::new("asm_edge".into(), IrType::I32, vec![], false);
            let from = (Operand::Const(IrConst::I32(11)), BlockId(0));
            f.blocks = vec![
                make_block(
                    BlockId(0),
                    vec![Instruction::InlineAsm {
                        template: "jmp %l[case]".into(),
                        outputs: vec![],
                        inputs: vec![],
                        clobbers: vec![],
                        operand_types: vec![],
                        goto_labels: vec![("case".into(), BlockId(1))],
                        input_symbols: vec![],
                        seg_overrides: vec![],
                    }],
                    term,
                ),
                make_block(
                    BlockId(1),
                    vec![Instruction::Phi {
                        dest: Value(0),
                        ty: IrType::I32,
                        incoming: vec![from],
                    }],
                    Terminator::Return(Some(Operand::Value(Value(0)))),
                ),
                make_block(
                    BlockId(2),
                    vec![],
                    Terminator::Return(Some(Operand::Const(IrConst::I32(22)))),
                ),
            ];
            let labels = crate::ir::analysis::build_label_map(&f);
            assert_eq!(
                fold_constant_cond_branches(&mut f, &labels)
                    + fold_constant_switches(&mut f, &labels),
                1
            );
            assert!(matches!(
                f.blocks[0].terminator,
                Terminator::Branch(BlockId(2))
            ));
            assert!(
                matches!(&f.blocks[1].instructions[0], Instruction::Phi { incoming, .. } if incoming.as_slice() == [from])
            );
        }
    }

    #[test]
    fn wide_comparisons_local() {
        check_wide_comparisons(false);
    }

    #[test]
    fn wide_comparisons_global() {
        check_wide_comparisons(true);
    }

    fn check_wide_comparisons(global: bool) {
        for (lhs, rhs) in [(0, 1i128 << 64), (1i128 << 64, 0)] {
            for (op, expected) in [(IrCmpOp::Eq, false), (IrCmpOp::Ne, true)] {
                let result = resolved_instruction(
                    Instruction::Cmp {
                        dest: Value(0),
                        op,
                        ty: IrType::I128,
                        lhs: Operand::Const(IrConst::I128(lhs)),
                        rhs: Operand::Const(IrConst::I128(rhs)),
                    },
                    global,
                );
                assert_eq!(result, Some(IrConst::I32(i32::from(expected))));
            }
        }
    }

    #[test]
    fn wide_select_local() {
        check_wide_select(false);
    }

    #[test]
    fn wide_select_global() {
        check_wide_select(true);
    }

    fn check_wide_select(global: bool) {
        let result = resolved_instruction(
            Instruction::Select {
                dest: Value(0),
                ty: IrType::I128,
                cond: Operand::Const(IrConst::I128(1i128 << 64)),
                true_val: Operand::Const(IrConst::I128(17)),
                false_val: Operand::Const(IrConst::I128(29)),
            },
            global,
        );
        assert_eq!(result, Some(IrConst::I128(17)));
    }

    #[test]
    fn unsigned_widening_cast_preserves_source_width() {
        let result = resolved_instruction(
            Instruction::Cast {
                dest: Value(0),
                src: Operand::Const(IrConst::I64(-1)),
                from_ty: IrType::U64,
                to_ty: IrType::U128,
            },
            true,
        );
        assert_eq!(result, Some(IrConst::I128(u64::MAX as i128)));
    }

    #[test]
    fn wide_switch_does_not_alias_case_zero() {
        let mut f = IrFunction::new("switch_probe".into(), IrType::I32, vec![], false);
        f.blocks = vec![
            make_block(
                BlockId(0),
                vec![],
                Terminator::Switch {
                    val: Operand::Const(IrConst::I128(1i128 << 64)),
                    ty: IrType::I128,
                    cases: vec![(0, BlockId(1))],
                    default: BlockId(2),
                },
            ),
            make_block(
                BlockId(1),
                vec![],
                Terminator::Return(Some(Operand::Const(IrConst::I32(1)))),
            ),
            make_block(
                BlockId(2),
                vec![],
                Terminator::Return(Some(Operand::Const(IrConst::I32(2)))),
            ),
        ];
        let indices = build_label_to_idx(&f);
        assert_eq!(fold_constant_switches(&mut f, &indices), 1);
        assert!(matches!(
            f.blocks[0].terminator,
            Terminator::Branch(BlockId(2))
        ));
    }

    #[test]
    fn integer_comparison_width_and_opcode_matrix() {
        for ty in [
            IrType::I8,
            IrType::U8,
            IrType::I16,
            IrType::U16,
            IrType::I32,
            IrType::U32,
            IrType::I64,
            IrType::U64,
            IrType::I128,
            IrType::U128,
        ] {
            let sign = IrConst::I128((1u128 << (ty.size() * 8 - 1)) as i128);
            let mask = u128::MAX >> (128 - ty.size() * 8);
            // IR predicate, not the signedness of the carrier or type, chooses
            // the order. Type supplies width, including truncation at 8/16/32.
            assert_eq!(
                cmp_integer_consts(IrCmpOp::Slt, ty, sign, IrConst::Zero),
                Some(true)
            );
            assert_eq!(
                cmp_integer_consts(IrCmpOp::Ult, ty, sign, IrConst::Zero),
                Some(false)
            );
            assert_eq!(
                cmp_integer_consts(
                    IrCmpOp::Eq,
                    ty,
                    IrConst::I8(-1),
                    IrConst::I128(mask as i128)
                ),
                Some(true)
            );
            assert_eq!(
                cmp_integer_consts(IrCmpOp::Sgt, ty, IrConst::Zero, sign),
                Some(true)
            );
        }
        assert_eq!(
            cmp_integer_consts(
                IrCmpOp::Eq,
                IrType::I128,
                IrConst::I128(u32::MAX as i128),
                IrConst::I32(-1)
            ),
            Some(false)
        );
        assert_eq!(
            cmp_integer_consts(
                IrCmpOp::Eq,
                IrType::F64,
                IrConst::F64(1.0),
                IrConst::F64(1.0)
            ),
            None
        );
    }

    #[test]
    fn integer_cast_boundary_matrix() {
        for (src, from, to, expected) in [
            (
                IrConst::I64(-1),
                IrType::U64,
                IrType::I128,
                IrConst::I128(u64::MAX as i128),
            ),
            (
                IrConst::I64(-1),
                IrType::I64,
                IrType::U128,
                IrConst::I128(-1),
            ),
            (
                IrConst::I8(-1),
                IrType::U8,
                IrType::I128,
                IrConst::I128(255),
            ),
            (
                IrConst::I128(255),
                IrType::I8,
                IrType::U128,
                IrConst::I128(-1),
            ),
            (
                IrConst::I128(1i128 << 64),
                IrType::I128,
                IrType::U64,
                IrConst::I64(0),
            ),
            (IrConst::I128(-1), IrType::U128, IrType::I8, IrConst::I8(-1)),
        ] {
            assert_eq!(cast_integer_const(src, from, to), Some(expected));
            let mut f = IrFunction::new("cast_copy".into(), to, vec![], false);
            f.blocks.push(make_block(
                BlockId(0),
                vec![
                    Instruction::Copy {
                        dest: Value(1),
                        src: Operand::Const(src),
                    },
                    Instruction::Cast {
                        dest: Value(0),
                        src: Operand::Value(Value(1)),
                        from_ty: from,
                        to_ty: to,
                    },
                ],
                Terminator::Return(Some(Operand::Value(Value(0)))),
            ));
            assert_eq!(
                resolve_value_globally(&f, Value(0), &build_global_value_map(&f), 0),
                Some(expected)
            );
        }
        assert_eq!(
            cast_integer_const(IrConst::I128(3), IrType::I128, IrType::F64),
            None
        );
    }

    #[test]
    fn switch_normalization_and_truth_are_full_width() {
        let cases = [(u32::MAX as i64, BlockId(1)), (-1, BlockId(2))];
        assert_eq!(
            constant_switch_target(&IrConst::I32(-1), IrType::U32, &cases, BlockId(3)),
            Some(BlockId(1))
        );
        assert_eq!(
            constant_switch_target(&IrConst::I128(-1), IrType::I128, &cases, BlockId(3)),
            Some(BlockId(2))
        );
        assert_eq!(
            constant_switch_target(
                &IrConst::I128(1i128 << 64),
                IrType::I128,
                &cases,
                BlockId(3)
            ),
            Some(BlockId(3))
        );
        assert_eq!(
            constant_switch_target(&IrConst::I32(0), IrType::Void, &cases, BlockId(3)),
            None
        );
        assert_eq!(integer_truth(IrConst::I128(1i128 << 64)), Some(true));
        assert_eq!(integer_truth(IrConst::I128(0)), Some(false));
        assert_eq!(integer_truth(IrConst::F64(1.0)), None);
    }

    #[test]
    fn cyclic_local_select_is_not_resolved() {
        // Invalid SSA must not make a defensive evaluator recurse forever.
        let b = make_block(
            BlockId(0),
            vec![Instruction::Select {
                dest: Value(0),
                ty: IrType::I32,
                cond: Operand::Const(IrConst::I32(1)),
                true_val: Operand::Value(Value(0)),
                false_val: Operand::Const(IrConst::I32(0)),
            }],
            Terminator::Return(None),
        );
        assert!(resolve_value_to_const_in_block(&b, Value(0)).is_none());
    }

    #[test]
    fn redteam_phi_equality_preserves_high_integer_bits() {
        let low = IrConst::I128(0);
        let high = IrConst::I128(1i128 << 64);
        assert!(!consts_equal_for_phi(&low, &high));
        assert!(!consts_equal_for_phi(&IrConst::I64(0), &high));
    }

    #[test]
    fn redteam_phi_resolution_preserves_high_integer_bits() {
        let mut func = IrFunction::new("wide_phi".into(), IrType::I128, vec![], false);
        func.blocks.extend([
            make_block(
                BlockId(0),
                vec![],
                Terminator::CondBranch {
                    cond: Operand::Const(IrConst::I32(1)),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            make_block(BlockId(1), vec![], Terminator::Branch(BlockId(3))),
            make_block(BlockId(2), vec![], Terminator::Branch(BlockId(3))),
        ]);
        func.next_label = 4;
        func.blocks.push(make_block(
            BlockId(3),
            vec![Instruction::Phi {
                dest: Value(0),
                ty: IrType::I128,
                incoming: vec![
                    (Operand::Const(IrConst::I128(0)), BlockId(1)),
                    (Operand::Const(IrConst::I128(1i128 << 64)), BlockId(2)),
                ],
            }],
            Terminator::Return(Some(Operand::Value(Value(0)))),
        ));
        let mut violations = Vec::new();
        crate::passes::verify::verify_function(&func, "wide-phi-fixture", &mut violations);
        assert!(violations.is_empty(), "{violations:?}");
        assert!(resolve_value_to_const_in_block(&func.blocks[3], Value(0)).is_none());
        assert!(
            resolve_value_globally(&func, Value(0), &build_global_value_map(&func), 0).is_none()
        );
        assert_eq!(simplify_trivial_phis(&mut func), 0);
    }

    #[test]
    fn redteam_phi_float_identity_is_bit_exact() {
        assert!(!consts_equal_for_phi(
            &IrConst::F64(0.0),
            &IrConst::F64(-0.0)
        ));
        let nan = IrConst::F64(f64::from_bits(0x7ff8_0000_0000_0001));
        assert!(consts_equal_for_phi(&nan, &nan));
        assert!(!consts_equal_for_phi(
            &nan,
            &IrConst::F64(f64::from_bits(0x7ff8_0000_0000_0002))
        ));
    }

    #[test]
    fn test_redundant_cond_branch() {
        let mut func = IrFunction::new("test".to_string(), IrType::Void, vec![], false);
        func.blocks.push(make_block(
            BlockId(0),
            vec![Instruction::Copy {
                dest: Value(0),
                src: Operand::Const(IrConst::I32(1)),
            }],
            Terminator::CondBranch {
                cond: Operand::Value(Value(0)),
                true_label: BlockId(1),
                false_label: BlockId(1),
            },
        ));
        func.blocks
            .push(make_block(BlockId(1), vec![], Terminator::Return(None)));

        let count = simplify_cfg(&mut func);
        assert!(count > 0);
        // After redundant cond branch -> Branch(1), then merge_single_pred_blocks
        // merges Block 1 into Block 0, so Block 0 ends with Return(None).
        assert!(matches!(
            func.blocks[0].terminator,
            Terminator::Return(None)
        ));
        assert_eq!(func.blocks.len(), 1);
    }

    #[test]
    fn test_jump_chain_threading() {
        let mut func = IrFunction::new("test".to_string(), IrType::Void, vec![], false);
        func.blocks.push(make_block(
            BlockId(0),
            vec![],
            Terminator::Branch(BlockId(1)),
        ));
        func.blocks.push(make_block(
            BlockId(1),
            vec![],
            Terminator::Branch(BlockId(2)),
        ));
        func.blocks
            .push(make_block(BlockId(2), vec![], Terminator::Return(None)));

        let count = simplify_cfg(&mut func);
        assert!(count > 0);
        // After threading Block 0 -> Block 2 (skipping Block 1), Block 1 is dead,
        // then merge_single_pred_blocks merges Block 2 into Block 0.
        assert!(matches!(
            func.blocks[0].terminator,
            Terminator::Return(None)
        ));
        assert_eq!(func.blocks.len(), 1);
    }

    #[test]
    fn test_dead_block_elimination() {
        let mut func = IrFunction::new("test".to_string(), IrType::Void, vec![], false);
        func.blocks
            .push(make_block(BlockId(0), vec![], Terminator::Return(None)));
        func.blocks.push(make_block(
            BlockId(1),
            vec![Instruction::Copy {
                dest: Value(0),
                src: Operand::Const(IrConst::I32(42)),
            }],
            Terminator::Return(None),
        ));

        let count = simplify_cfg(&mut func);
        assert!(count > 0);
        assert_eq!(func.blocks.len(), 1);
        assert_eq!(func.blocks[0].label, BlockId(0));
    }

    #[test]
    fn test_combined_simplifications() {
        // CondBranch(1,1) -> Branch(1) -> thread to 2 -> dead block removal -> merge.
        // After all simplifications, Block 0 absorbs everything reachable.
        let mut func = IrFunction::new("test".to_string(), IrType::Void, vec![], false);
        func.blocks.push(make_block(
            BlockId(0),
            vec![Instruction::Copy {
                dest: Value(0),
                src: Operand::Const(IrConst::I32(1)),
            }],
            Terminator::CondBranch {
                cond: Operand::Value(Value(0)),
                true_label: BlockId(1),
                false_label: BlockId(1),
            },
        ));
        func.blocks.push(make_block(
            BlockId(1),
            vec![],
            Terminator::Branch(BlockId(2)),
        ));
        func.blocks
            .push(make_block(BlockId(2), vec![], Terminator::Return(None)));
        func.blocks
            .push(make_block(BlockId(3), vec![], Terminator::Return(None)));

        let count = simplify_cfg(&mut func);
        assert!(count > 0);
        // After all passes: Block 3 is dead, intermediate blocks are merged.
        assert!(matches!(
            func.blocks[0].terminator,
            Terminator::Return(None)
        ));
        assert_eq!(func.blocks.len(), 1);
    }

    #[test]
    fn test_phi_update_on_thread() {
        // Block 0 -> Block 1 (empty) -> Block 2 (phi referencing Block 1).
        // Threading skips Block 1, then trivial phi simplifies to Copy,
        // then Block 2 merges into Block 0.
        let mut func = IrFunction::new("test".to_string(), IrType::I32, vec![], false);
        func.blocks.push(make_block(
            BlockId(0),
            vec![Instruction::Copy {
                dest: Value(0),
                src: Operand::Const(IrConst::I32(42)),
            }],
            Terminator::Branch(BlockId(1)),
        ));
        func.blocks.push(make_block(
            BlockId(1),
            vec![],
            Terminator::Branch(BlockId(2)),
        ));
        func.blocks.push(make_block(
            BlockId(2),
            vec![Instruction::Phi {
                dest: Value(1),
                ty: IrType::I32,
                incoming: vec![(Operand::Value(Value(0)), BlockId(1))],
            }],
            Terminator::Return(Some(Operand::Value(Value(1)))),
        ));

        let count = simplify_cfg(&mut func);
        assert!(count > 0);
        // After threading + dead block elimination + trivial phi -> Copy + merge:
        // Block 0 absorbs everything and ends with Return.
        assert!(matches!(
            func.blocks[0].terminator,
            Terminator::Return(Some(Operand::Value(Value(1))))
        ));
        // The Copy instruction should be in Block 0 now (from the merged phi-to-copy).
        let has_copy = func.blocks[0]
            .instructions
            .iter()
            .any(|inst| matches!(inst, Instruction::Copy { dest: Value(1), .. }));
        assert!(
            has_copy,
            "Block 0 should contain the Copy from the merged phi"
        );
    }

    #[test]
    fn test_no_thread_through_block_with_instructions() {
        // Block 1 has instructions, so it should NOT be threaded.
        // However, merge_single_pred_blocks will merge Block 1 into Block 0
        // (single pred), and then Block 2 into the merged block.
        let mut func = IrFunction::new("test".to_string(), IrType::I32, vec![], false);
        func.blocks.push(make_block(
            BlockId(0),
            vec![],
            Terminator::Branch(BlockId(1)),
        ));
        func.blocks.push(make_block(
            BlockId(1),
            vec![Instruction::Copy {
                dest: Value(0),
                src: Operand::Const(IrConst::I32(42)),
            }],
            Terminator::Branch(BlockId(2)),
        ));
        func.blocks.push(make_block(
            BlockId(2),
            vec![],
            Terminator::Return(Some(Operand::Value(Value(0)))),
        ));

        let _ = simplify_cfg(&mut func);
        // No threading, but merge_single_pred_blocks merges all three blocks.
        assert!(matches!(
            func.blocks[0].terminator,
            Terminator::Return(Some(Operand::Value(Value(0))))
        ));
        assert_eq!(func.blocks.len(), 1);
    }

    #[test]
    fn test_cond_branch_threading() {
        // Block 0 cond-branches to Block 1 and Block 2, both forward to Block 3.
        // Threading makes both targets Block 3, redundant cond branch -> Branch(3),
        // dead blocks removed, then Block 3 merged into Block 0.
        let mut func = IrFunction::new("test".to_string(), IrType::Void, vec![], false);
        func.blocks.push(make_block(
            BlockId(0),
            vec![Instruction::Copy {
                dest: Value(0),
                src: Operand::Const(IrConst::I32(1)),
            }],
            Terminator::CondBranch {
                cond: Operand::Value(Value(0)),
                true_label: BlockId(1),
                false_label: BlockId(2),
            },
        ));
        func.blocks.push(make_block(
            BlockId(1),
            vec![],
            Terminator::Branch(BlockId(3)),
        ));
        func.blocks.push(make_block(
            BlockId(2),
            vec![],
            Terminator::Branch(BlockId(3)),
        ));
        func.blocks
            .push(make_block(BlockId(3), vec![], Terminator::Return(None)));

        let count = simplify_cfg(&mut func);
        assert!(count > 0);
        // All intermediate blocks absorbed: Block 0 ends with Return(None).
        assert!(matches!(
            func.blocks[0].terminator,
            Terminator::Return(None)
        ));
        assert_eq!(func.blocks.len(), 1);
    }

    #[test]
    fn test_no_thread_when_phi_conflict() {
        let mut func = IrFunction::new("test".to_string(), IrType::I64, vec![], false);
        func.blocks.push(make_block(
            BlockId(0),
            vec![Instruction::Cmp {
                dest: Value(5),
                op: IrCmpOp::Eq,
                lhs: Operand::Value(Value(2)),
                rhs: Operand::Const(IrConst::I64(0)),
                ty: IrType::I64,
            }],
            Terminator::CondBranch {
                cond: Operand::Value(Value(5)),
                true_label: BlockId(1),
                false_label: BlockId(3),
            },
        ));
        func.blocks.push(make_block(
            BlockId(1),
            vec![],
            Terminator::Branch(BlockId(3)),
        ));
        func.blocks.push(make_block(
            BlockId(3),
            vec![Instruction::Phi {
                dest: Value(8),
                ty: IrType::I64,
                incoming: vec![
                    (Operand::Value(Value(2)), BlockId(0)),
                    (Operand::Const(IrConst::I64(1)), BlockId(1)),
                ],
            }],
            Terminator::Return(Some(Operand::Value(Value(8)))),
        ));

        simplify_cfg(&mut func);

        match &func.blocks[0].terminator {
            Terminator::CondBranch {
                true_label,
                false_label,
                ..
            } => {
                assert!(
                    *true_label == BlockId(1) || *false_label != *true_label,
                    "Should not thread both branches to same target when phi has different values"
                );
            }
            Terminator::Branch(_) => {
                panic!(
                    "CondBranch was incorrectly simplified to unconditional Branch, losing phi distinction"
                );
            }
            _ => panic!("Unexpected terminator"),
        }

        let merge_block = func.blocks.iter().find(|b| b.label == BlockId(3)).unwrap();
        if let Instruction::Phi { incoming, .. } = &merge_block.instructions[0] {
            assert!(
                incoming.len() >= 2,
                "Phi must retain at least 2 incoming edges"
            );
            let has_const_1 = incoming
                .iter()
                .any(|(val, _)| matches!(val, Operand::Const(IrConst::I64(1))));
            assert!(
                has_const_1,
                "Phi must still have the Const(1) incoming value"
            );
        } else {
            panic!("Expected Phi instruction in merge block");
        }
    }

    #[test]
    fn test_trivial_phi_simplification() {
        // Simulates `__builtin_constant_p(v) && expr`:
        // Block 0 has constant-false cond branch, so Block 1 becomes dead.
        // The phi in Block 2 loses one incoming edge -> trivial phi -> Copy.
        // Then blocks merge into Block 0.
        let mut func = IrFunction::new("test".to_string(), IrType::I32, vec![], false);
        func.blocks.push(make_block(
            BlockId(0),
            vec![],
            Terminator::CondBranch {
                cond: Operand::Const(IrConst::I64(0)),
                true_label: BlockId(1),
                false_label: BlockId(2),
            },
        ));
        func.blocks.push(make_block(
            BlockId(1),
            vec![Instruction::Cmp {
                dest: Value(1),
                op: IrCmpOp::Ne,
                lhs: Operand::Value(Value(0)),
                rhs: Operand::Const(IrConst::I64(0)),
                ty: IrType::I64,
            }],
            Terminator::Branch(BlockId(2)),
        ));
        func.blocks.push(make_block(
            BlockId(2),
            vec![Instruction::Phi {
                dest: Value(2),
                ty: IrType::I64,
                incoming: vec![
                    (Operand::Const(IrConst::I64(0)), BlockId(0)),
                    (Operand::Value(Value(1)), BlockId(1)),
                ],
            }],
            Terminator::CondBranch {
                cond: Operand::Value(Value(2)),
                true_label: BlockId(3),
                false_label: BlockId(4),
            },
        ));
        func.blocks.push(make_block(
            BlockId(3),
            vec![],
            Terminator::Return(Some(Operand::Const(IrConst::I32(1)))),
        ));
        func.blocks.push(make_block(
            BlockId(4),
            vec![],
            Terminator::Return(Some(Operand::Const(IrConst::I32(0)))),
        ));

        let _ = simplify_cfg(&mut func);

        // Block 1 should be dead (unreachable).
        let has_block_1 = func.blocks.iter().any(|b| b.label == BlockId(1));
        assert!(
            !has_block_1,
            "Dead block 1 (RHS of &&) should be eliminated"
        );

        // The phi should have been simplified to a Copy with Const(0).
        // This Copy may be in Block 0 (if Block 2 was merged) or Block 2.
        let has_copy_const_0 = func.blocks.iter().any(|b| {
            b.instructions.iter().any(|inst| {
                matches!(
                    inst,
                    Instruction::Copy {
                        dest: Value(2),
                        src: Operand::Const(IrConst::I64(0))
                    }
                )
            })
        });
        assert!(
            has_copy_const_0,
            "Should have Copy(Value(2), Const(0)) somewhere"
        );
    }

    #[test]
    fn test_fold_constant_switch() {
        let mut func = IrFunction::new("test".to_string(), IrType::I32, vec![], false);
        func.blocks.push(make_block(
            BlockId(0),
            vec![],
            Terminator::Switch {
                val: Operand::Const(IrConst::I64(37)),
                cases: vec![(10, BlockId(1)), (20, BlockId(2)), (30, BlockId(3))],
                default: BlockId(4),
                ty: IrType::I64,
            },
        ));
        func.blocks.push(make_block(
            BlockId(1),
            vec![],
            Terminator::Return(Some(Operand::Const(IrConst::I32(100)))),
        ));
        func.blocks.push(make_block(
            BlockId(2),
            vec![],
            Terminator::Return(Some(Operand::Const(IrConst::I32(200)))),
        ));
        func.blocks.push(make_block(
            BlockId(3),
            vec![],
            Terminator::Return(Some(Operand::Const(IrConst::I32(300)))),
        ));
        func.blocks.push(make_block(
            BlockId(4),
            vec![],
            Terminator::Return(Some(Operand::Const(IrConst::I32(-1)))),
        ));

        let count = simplify_cfg(&mut func);
        assert!(count > 0, "Should have made simplifications");
        // After switch fold -> Branch(4), dead blocks removed, Block 4 merged into Block 0.
        assert!(
            matches!(
                func.blocks[0].terminator,
                Terminator::Return(Some(Operand::Const(IrConst::I32(-1))))
            ),
            "Switch on constant 37 should result in Return(-1) after merge"
        );
        assert_eq!(func.blocks.len(), 1);
    }

    #[test]
    fn test_fold_constant_switch_matching_case() {
        let mut func = IrFunction::new("test".to_string(), IrType::I32, vec![], false);
        func.blocks.push(make_block(
            BlockId(0),
            vec![],
            Terminator::Switch {
                val: Operand::Const(IrConst::I64(20)),
                cases: vec![(10, BlockId(1)), (20, BlockId(2)), (30, BlockId(3))],
                default: BlockId(4),
                ty: IrType::I64,
            },
        ));
        func.blocks.push(make_block(
            BlockId(1),
            vec![],
            Terminator::Return(Some(Operand::Const(IrConst::I32(100)))),
        ));
        func.blocks.push(make_block(
            BlockId(2),
            vec![],
            Terminator::Return(Some(Operand::Const(IrConst::I32(200)))),
        ));
        func.blocks.push(make_block(
            BlockId(3),
            vec![],
            Terminator::Return(Some(Operand::Const(IrConst::I32(300)))),
        ));
        func.blocks.push(make_block(
            BlockId(4),
            vec![],
            Terminator::Return(Some(Operand::Const(IrConst::I32(-1)))),
        ));

        let count = simplify_cfg(&mut func);
        assert!(count > 0, "Should have made simplifications");
        // After switch fold -> Branch(2), dead blocks removed, Block 2 merged into Block 0.
        assert!(
            matches!(
                func.blocks[0].terminator,
                Terminator::Return(Some(Operand::Const(IrConst::I32(200))))
            ),
            "Switch on constant 20 should result in Return(200) after merge"
        );
        assert_eq!(func.blocks.len(), 1);
    }

    #[test]
    fn test_fold_constant_switch_phi_cleanup() {
        // Block 0: Copy(Value(1), Const(1)), CondBranch(Value(1), true:1, false:3)
        // Block 1: Switch(Const(10), case 10->Block 2, default->Block 3)
        // Block 2: Return(42)
        // Block 3: Phi from Block 0 and Block 1, Return(phi)
        //
        // After folding:
        // - Block 0's CondBranch resolves (cond=1) -> Branch(1)
        // - Block 1's Switch resolves (val=10) -> Branch(2), removes phi entry from Block 3
        // - Block 3 becomes dead (only Block 0 went to it, but that's folded to Block 1)
        // - Result: Block 0 -> Block 1 -> Block 2, all merge.
        let mut func = IrFunction::new("test".to_string(), IrType::I32, vec![], false);
        func.blocks.push(make_block(
            BlockId(0),
            vec![Instruction::Copy {
                dest: Value(1),
                src: Operand::Const(IrConst::I32(1)),
            }],
            Terminator::CondBranch {
                cond: Operand::Value(Value(1)),
                true_label: BlockId(1),
                false_label: BlockId(3),
            },
        ));
        func.blocks.push(make_block(
            BlockId(1),
            vec![],
            Terminator::Switch {
                val: Operand::Const(IrConst::I64(10)),
                cases: vec![(10, BlockId(2))],
                default: BlockId(3),
                ty: IrType::I64,
            },
        ));
        func.blocks.push(make_block(
            BlockId(2),
            vec![],
            Terminator::Return(Some(Operand::Const(IrConst::I32(42)))),
        ));
        func.blocks.push(make_block(
            BlockId(3),
            vec![Instruction::Phi {
                dest: Value(0),
                ty: IrType::I32,
                incoming: vec![
                    (Operand::Const(IrConst::I32(1)), BlockId(0)),
                    (Operand::Const(IrConst::I32(2)), BlockId(1)),
                ],
            }],
            Terminator::Return(Some(Operand::Value(Value(0)))),
        ));

        let count = simplify_cfg(&mut func);
        assert!(count > 0, "Should have made simplifications");

        // After all folding and merging, Block 0 should end with Return(42).
        assert!(
            matches!(
                func.blocks[0].terminator,
                Terminator::Return(Some(Operand::Const(IrConst::I32(42))))
            ),
            "After full simplification, should return 42"
        );
    }
}

#[cfg(test)]
#[path = "cfg_thread_tests.rs"]
mod thread_tests;

#[cfg(test)]
#[path = "cfg_simplify_bool_return_tests.rs"]
mod bool_return_tests;
