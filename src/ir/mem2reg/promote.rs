//! mem2reg: Promote stack allocas to SSA registers with phi insertion.
//!
//! This implements the standard SSA construction algorithm:
//! 1. Identify promotable allocas (scalar, only loaded/stored, not address-taken)
//! 2. Build CFG (from terminators and InlineAsm goto edges)
//! 3. Compute dominator tree (Cooper-Harvey-Kennedy algorithm)
//! 4. Compute dominance frontiers
//! 5. Insert phi nodes at iterated dominance frontiers of defining blocks
//! 6. Rename variables via dominator tree DFS
//!
//! Reference: "A Simple, Fast Dominance Algorithm" by Cooper, Harvey, Kennedy (2001)

use crate::backend::inline_asm::constraint_is_memory_only;
use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::types::IrType;
use crate::ir::analysis;
use crate::ir::reexports::{
    BasicBlock, BlockId, Instruction, IrConst, IrFunction, IrModule, Operand, Terminator, Value,
};
use std::collections::VecDeque;

/// Maximum byte size for an alloca to be considered promotable to an SSA register.
/// This corresponds to the width of a general-purpose register (8 bytes on 64-bit,
/// 4 bytes on 32-bit). Allocas larger than this are aggregates (arrays, structs)
/// that cannot live in a single register.
const MAX_PROMOTABLE_ALLOCA_SIZE: usize = 8;

/// Promote allocas to SSA form with phi insertion.
/// Only promotes scalar allocas that are exclusively loaded/stored
/// (not address-taken by GEP, memcpy, va_start, etc.).
/// Promote allocas to SSA form, skipping parameter allocas.
/// This is the initial mem2reg pass that runs before inlining.
/// Parameter allocas are not promoted here because the inliner assumes
/// they exist for argument passing.
/// Span lookup that tolerates a spans vector SHORTER than the instruction
/// list. Earlier passes may append instructions without extending
/// source_spans (the invariant is "empty or same length" but several passes
/// only uphold "empty or prefix"); indexing blindly panicked with
/// "index out of bounds: the len is 2 but the index is 2" while compiling
/// the kernel's sound/core/seq/seq_timer.c. Debug info degrades to a dummy
/// span for the appended tail — never a crash.
#[inline]
fn span_at(spans: &[crate::common::source::Span], idx: usize) -> crate::common::source::Span {
    spans
        .get(idx)
        .copied()
        .unwrap_or_else(crate::common::source::Span::dummy)
}

pub fn promote_allocas(module: &mut IrModule) {
    for func in &mut module.functions {
        if func.is_declaration || func.blocks.is_empty() {
            continue;
        }
        promote_function(func, false);
    }
}

/// Promote allocas to SSA form, including parameter allocas.
/// This is the post-inlining mem2reg pass. Parameter allocas can now be
/// promoted because inlining has already completed and the IR lowering emits
/// explicit ParamRef + Store instructions that make parameter values visible.
pub fn promote_allocas_with_params(module: &mut IrModule) {
    for func in &mut module.functions {
        if func.is_declaration || func.blocks.is_empty() {
            continue;
        }
        promote_function(func, true);
    }
}

/// Information about a promotable alloca.
struct AllocaInfo {
    /// The Value that is the alloca's destination (pointer to the stack slot).
    alloca_value: Value,
    /// The IR type of the stored value.
    ty: IrType,
    /// Block indices where this alloca is stored to (defining blocks).
    def_blocks: FxHashSet<usize>,
    /// Block indices where this alloca is loaded from (use blocks).
    use_blocks: FxHashSet<usize>,
}

/// Promote allocas in a single function to SSA form.
/// If `promote_params` is true, parameter allocas in the entry block are also
/// eligible for promotion.
pub fn promote_function(func: &mut IrFunction, promote_params: bool) {
    if func.blocks.is_empty() {
        return;
    }

    // Functions containing NonlocalGotoSave receive non-local gotos to arbitrary
    // label blocks that have no intra-procedural CFG edges from the entry.
    // Promoting allocas to SSA would create disconnected/undefined phi nodes and
    // lose values across non-local gotos (which restore stack pointers but not registers).
    let has_nonlocal_goto_save = func.blocks.iter().any(|b| {
        b.instructions
            .iter()
            .any(|inst| matches!(inst, Instruction::NonlocalGotoSave { .. }))
    });
    if has_nonlocal_goto_save {
        return;
    }

    // Step 1: Identify promotable allocas
    let mut alloca_infos = find_promotable_allocas(func, promote_params);
    if std::env::var("CCC_DEBUG_MEM2REG").is_ok() {
        let total_allocas: usize = func.blocks[0]
            .instructions
            .iter()
            .filter(|i| matches!(i, Instruction::Alloca { .. }))
            .count();
        lccc::cli::stderr_line(format_args!(
            "[mem2reg] func '{}': {} total allocas, {} promotable, {} params",
            func.name,
            total_allocas,
            alloca_infos.len(),
            func.params.len()
        ));
    }
    if alloca_infos.is_empty() {
        return;
    }

    // Step 1b: give every asm-goto edge that matters a block to leave from.
    // Lowering ends a block at its asm goto, so this finds nothing to do on
    // IR that keeps the rule; see `isolate_asm_goto_edges`.
    let promoted: FxHashSet<u32> = alloca_infos
        .iter()
        .map(|info| info.alloca_value.0)
        .collect();
    if isolate_asm_goto_edges(func, &promoted) {
        // The blocks were renumbered; the candidates are the same ones.
        alloca_infos = find_promotable_allocas(func, promote_params);
    }

    // Step 2: Build CFG
    let num_blocks = func.blocks.len();
    let label_to_idx = analysis::build_label_map(func);
    let (preds, succs) = analysis::build_cfg(func, &label_to_idx);

    // Step 3: Compute dominator tree
    let idom = analysis::compute_dominators(num_blocks, &preds, &succs);

    // Step 4: Compute dominance frontiers
    let df = analysis::compute_dominance_frontiers(num_blocks, &preds, &idom);

    // Step 5: Insert phi nodes with cost limiting.
    //
    // Phi cost limiting: each phi with P predecessors generates ~P copies during
    // phi elimination. For functions with large switch/computed-goto patterns
    // (e.g. Lua's VM dispatch with 84 opcodes), promoting many allocas creates
    // O(cases * allocas) copies. We estimate the total copy cost and exclude
    // expensive allocas from promotion, leaving them as stack variables.
    //
    // 50K copies * 8 bytes per stack slot = ~400KB, well under the typical 8MB
    // stack limit while accommodating moderately complex functions.
    const MAX_PHI_COPY_COST: usize = 50_000;

    let phi_locations = insert_phis(&alloca_infos, &df, num_blocks);

    // Compute per-alloca phi cost: sum of predecessor counts at all phi sites
    let total_phi_cost: usize = alloca_infos
        .iter()
        .enumerate()
        .map(|(alloca_idx, _)| {
            phi_locations
                .iter()
                .enumerate()
                .filter(|(_, phi_set)| phi_set.contains(&alloca_idx))
                .map(|(block_idx, _)| preds.len(block_idx))
                .sum::<usize>()
        })
        .sum();

    if total_phi_cost > MAX_PHI_COPY_COST {
        // Compute per-alloca costs and remove the most expensive first
        let mut alloca_phi_costs: Vec<(usize, usize)> = alloca_infos
            .iter()
            .enumerate()
            .map(|(alloca_idx, _)| {
                let cost: usize = phi_locations
                    .iter()
                    .enumerate()
                    .filter(|(_, phi_set)| phi_set.contains(&alloca_idx))
                    .map(|(block_idx, _)| preds.len(block_idx))
                    .sum();
                (alloca_idx, cost)
            })
            .collect();
        alloca_phi_costs.sort_by(|a, b| b.1.cmp(&a.1));

        let mut remaining_cost = total_phi_cost;
        let mut remove_set: FxHashSet<usize> = FxHashSet::default();
        for &(alloca_idx, cost) in &alloca_phi_costs {
            if remaining_cost <= MAX_PHI_COPY_COST {
                break;
            }
            remove_set.insert(alloca_idx);
            remaining_cost -= cost;
        }

        if !remove_set.is_empty() {
            alloca_infos = alloca_infos
                .into_iter()
                .enumerate()
                .filter(|(idx, _)| !remove_set.contains(idx))
                .map(|(_, info)| info)
                .collect();
        }
    }

    if alloca_infos.is_empty() {
        return;
    }

    // Recompute phi locations after any cost-based filtering
    let phi_locations = insert_phis(&alloca_infos, &df, num_blocks);

    // Step 6: Rename variables
    let dom_children = analysis::build_dom_tree_children(num_blocks, &idom);
    rename_variables(
        func,
        &alloca_infos,
        &phi_locations,
        &dom_children,
        &label_to_idx,
    );
}

/// Find all allocas that can be promoted to SSA registers.
/// Scans all blocks (entry and non-entry) so that inlined locals are also found.
/// A promotable alloca must:
/// - Have scalar type (size <= MAX_PROMOTABLE_ALLOCA_SIZE)
/// - Only be used by Load and Store instructions (not address-taken)
/// - Not be volatile
fn find_promotable_allocas(func: &IrFunction, promote_params: bool) -> Vec<AllocaInfo> {
    // Collect all allocas from the entry block.  When `promote_params` is
    // false, parameter homes stay in memory because the prologue writes the
    // incoming ABI registers into them and the inliner binds arguments to
    // them.  Identify them by `func.param_alloca_values`, the same
    // authoritative set every other pass and `ParamAllocaIndex` uses -- not
    // by "the first `params.len()` allocas", which is wrong as soon as an
    // unrelated alloca precedes the homes.  When `promote_params` is true
    // (post-inlining) the homes are eligible because the IR has explicit
    // ParamRef + Store instructions for their initial values.
    let protected_homes: FxHashSet<u32> = if promote_params {
        FxHashSet::default()
    } else {
        func.param_alloca_values.iter().map(|v| v.0).collect()
    };
    let mut all_allocas: Vec<(Value, IrType, usize)> = func
        .blocks
        .first()
        .map(|block| block.instructions.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|inst| {
            if let Instruction::Alloca {
                dest,
                ty,
                size,
                volatile,
                ..
            } = inst
            {
                if protected_homes.contains(&dest.0) {
                    return None;
                }
                // Never promote volatile allocas -- volatile locals must remain
                // in memory so their values survive setjmp/longjmp and are not
                // cached in registers that longjmp would restore to stale values.
                if *volatile {
                    return None;
                }
                // Only promote scalar allocas that fit in a register.
                // Larger allocas are for arrays/structs passed by value.
                // Note: the alloca size may be larger than the IR type size
                // (e.g., int has type I32 = 4 bytes but alloc size 8 for alignment).
                // We allow promotion as long as the alloca is at most register-width
                // and the type itself is scalar (at most register-width).
                let type_size = ir_type_size(*ty);
                if *size <= MAX_PROMOTABLE_ALLOCA_SIZE && type_size <= MAX_PROMOTABLE_ALLOCA_SIZE {
                    Some((*dest, *ty, *size))
                } else {
                    None
                }
            } else {
                None
            }
        })
        .collect();

    // Also collect allocas from non-entry blocks. These come from inlined functions
    // whose entry blocks (containing their local variable allocas) are appended as
    // non-entry blocks in the caller. Without promoting these, inlined parameters
    // remain as store/load pairs through stack slots, preventing constant propagation
    // into inline asm "i" constraints and other optimizations.
    for block in func.blocks.iter().skip(1) {
        for inst in &block.instructions {
            if let Instruction::Alloca {
                dest,
                ty,
                size,
                volatile,
                ..
            } = inst
            {
                if *volatile {
                    continue;
                }
                let type_size = ir_type_size(*ty);
                if *size <= MAX_PROMOTABLE_ALLOCA_SIZE && type_size <= MAX_PROMOTABLE_ALLOCA_SIZE {
                    all_allocas.push((*dest, *ty, *size));
                }
            }
        }
    }

    if all_allocas.is_empty() {
        return Vec::new();
    }

    // Build set of candidate alloca values and their declared types
    let candidate_set: FxHashSet<u32> = all_allocas.iter().map(|(v, _, _)| v.0).collect();
    let alloca_types: FxHashMap<u32, IrType> =
        all_allocas.iter().map(|(v, ty, _)| (v.0, *ty)).collect();

    // Check all uses: only Load and Store targeting the alloca pointer are allowed
    let mut disqualified: FxHashSet<u32> = FxHashSet::default();
    let mut def_blocks: FxHashMap<u32, FxHashSet<usize>> = FxHashMap::default();
    let mut use_blocks: FxHashMap<u32, FxHashSet<usize>> = FxHashMap::default();

    for (block_idx, block) in func.blocks.iter().enumerate() {
        for inst in &block.instructions {
            match inst {
                // A volatile access is an observable side effect of its own (C11
                // 5.1.2.3), even when the object is not volatile: `volatile int *p
                // = &a; *p = 1;` writes `a` through a volatile lvalue. Such an
                // alloca stays in memory, so the access is neither removed nor
                // forwarded.
                Instruction::Load {
                    ptr, ty, volatile, ..
                } => {
                    if *volatile {
                        disqualified.insert(ptr.0);
                    }
                    if let Some(&expected_ty) = alloca_types.get(&ptr.0) {
                        if *ty != expected_ty {
                            disqualified.insert(ptr.0);
                        } else if !disqualified.contains(&ptr.0) {
                            use_blocks.entry(ptr.0).or_default().insert(block_idx);
                        }
                    }
                }
                Instruction::Store {
                    val,
                    ptr,
                    ty,
                    volatile,
                    ..
                } => {
                    if *volatile {
                        disqualified.insert(ptr.0);
                    }
                    if let Some(&expected_ty) = alloca_types.get(&ptr.0) {
                        if *ty != expected_ty {
                            disqualified.insert(ptr.0);
                        } else if !disqualified.contains(&ptr.0) {
                            def_blocks.entry(ptr.0).or_default().insert(block_idx);
                        }
                    }
                    // If a candidate alloca value appears as the stored VALUE (not ptr),
                    // it means the alloca's address is being used as data (e.g., array-to-pointer
                    // decay: Y.p = local_array). This is an address-taken use and the alloca
                    // must not be promoted, since promotion would lose the stack address.
                    if let Operand::Value(v) = val {
                        if candidate_set.contains(&v.0) {
                            disqualified.insert(v.0);
                        }
                    }
                }
                // InlineAsm: output pointers act as definitions (like Store),
                // while input operand Values that are allocas disqualify them
                // (the address is taken for memory/address constraints).
                // Memory-only output constraints (=m, =o, =V, =p) also disqualify
                // the alloca because the inline asm writes directly to the alloca's
                // stack memory through the template (the backend substitutes the
                // stack-relative address like -8(%rbp) for the operand).
                Instruction::InlineAsm {
                    outputs,
                    inputs,
                    goto_labels,
                    ..
                } => {
                    // Output pointers: treat as definitions of the alloca,
                    // unless the constraint is memory-only (=m) in which case
                    // the alloca must keep its stack slot.
                    for (constraint, ptr, _) in outputs {
                        if candidate_set.contains(&ptr.0) {
                            if !goto_labels.is_empty() {
                                // An asm-goto output is defined on both the
                                // fall-through edge and each label edge. The
                                // current SSA renamer models implicit edges
                                // from the instruction point, not per-edge
                                // output defs, so keep this object in memory;
                                // backend trampolines materialize it on label
                                // edges before the C block reads it.
                                disqualified.insert(ptr.0);
                            } else if constraint_is_memory_only(constraint, false) {
                                // Memory-only output: the inline asm template writes
                                // directly to the alloca's memory address. Must keep
                                // the alloca on the stack, not promote to SSA.
                                disqualified.insert(ptr.0);
                            } else if !disqualified.contains(&ptr.0) {
                                def_blocks.entry(ptr.0).or_default().insert(block_idx);
                            }
                        }
                    }
                    // Input operands: if a candidate alloca appears as a Value,
                    // its address is being taken (e.g., for "+m" or "+A" constraints).
                    // This disqualifies it from promotion.
                    for (_, op, _) in inputs {
                        if let Operand::Value(v) = op {
                            if candidate_set.contains(&v.0) {
                                disqualified.insert(v.0);
                            }
                        }
                    }
                }
                // Any other use of the alloca value disqualifies it
                _ => {
                    for used_val in inst.used_values() {
                        if candidate_set.contains(&used_val) {
                            disqualified.insert(used_val);
                        }
                    }
                }
            }
        }

        // Check terminator uses
        for used_val in block.terminator.used_values() {
            if candidate_set.contains(&used_val) {
                disqualified.insert(used_val);
            }
        }
    }

    // Build set of parameter alloca values for filtering below. A parameter
    // home is promotable only when its *entry definition* is IR-visible as a
    // Store fed by ParamRef. Merely having a later user Store is insufficient:
    // aggregate parameters are initialized only by backend ABI lowering, so
    // treating their first Load as undef/zero loses untouched fields.
    let param_alloca_set: FxHashSet<u32> = func.param_alloca_values.iter().map(|v| v.0).collect();
    let mut param_sources: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::ParamRef { dest, .. } = inst {
                param_sources.insert(dest.0);
            }
        }
    }
    loop {
        let mut changed = false;
        for block in &func.blocks {
            for inst in &block.instructions {
                match inst {
                    Instruction::Copy {
                        dest,
                        src: Operand::Value(src),
                    }
                    | Instruction::Cast {
                        dest,
                        src: Operand::Value(src),
                        ..
                    } if param_sources.contains(&src.0) => {
                        changed |= param_sources.insert(dest.0);
                    }
                    _ => {}
                }
            }
        }
        if !changed {
            break;
        }
    }
    let mut ir_initialized_params: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::Store {
                ptr,
                val: Operand::Value(value),
                ..
            } = inst
            {
                if param_alloca_set.contains(&ptr.0) && param_sources.contains(&value.0) {
                    ir_initialized_params.insert(ptr.0);
                }
            }
        }
    }

    // Build final list of promotable allocas
    all_allocas
        .into_iter()
        .filter(|(v, _, _)| !disqualified.contains(&v.0))
        .map(|(alloca_value, ty, _)| AllocaInfo {
            alloca_value,
            ty,
            def_blocks: def_blocks.remove(&alloca_value.0).unwrap_or_default(),
            use_blocks: use_blocks.remove(&alloca_value.0).unwrap_or_default(),
        })
        // Only promote allocas that are actually used (have loads or stores)
        .filter(|info| !info.def_blocks.is_empty() || !info.use_blocks.is_empty())
        // Parameter allocas (sret/aggregate params) whose ABI initialization
        // is backend-only must stay in memory. A body Store does not make the
        // incoming value visible to SSA; require a proven ParamRef-fed store.
        .filter(|info| {
            !param_alloca_set.contains(&info.alloca_value.0)
                || ir_initialized_params.contains(&info.alloca_value.0)
        })
        .collect()
}

/// Determine where phi nodes need to be inserted.
/// Returns a map: block_index -> set of alloca indices that need phis there.
fn insert_phis(
    alloca_infos: &[AllocaInfo],
    df: &[FxHashSet<usize>],
    num_blocks: usize,
) -> Vec<FxHashSet<usize>> {
    // phi_locations[block_idx] = set of alloca indices that need a phi at this block
    let mut phi_locations = vec![FxHashSet::default(); num_blocks];

    for (alloca_idx, info) in alloca_infos.iter().enumerate() {
        // Iterated dominance frontier algorithm
        let mut worklist: VecDeque<usize> = info.def_blocks.iter().copied().collect();
        let mut has_phi: FxHashSet<usize> = FxHashSet::default();
        let mut ever_in_worklist: FxHashSet<usize> = info.def_blocks.clone();

        while let Some(block) = worklist.pop_front() {
            for &df_block in &df[block] {
                if has_phi.insert(df_block) {
                    phi_locations[df_block].insert(alloca_idx);
                    if ever_in_worklist.insert(df_block) {
                        worklist.push_back(df_block);
                    }
                }
            }
        }
    }

    phi_locations
}

/// Rename variables to complete SSA construction.
/// This traverses the dominator tree, maintaining stacks of current definitions
/// for each promoted alloca, and rewrites loads/stores to use SSA values.
fn rename_variables(
    func: &mut IrFunction,
    alloca_infos: &[AllocaInfo],
    phi_locations: &[FxHashSet<usize>],
    dom_children: &[Vec<usize>],
    label_to_idx: &FxHashMap<BlockId, usize>,
) {
    let num_allocas = alloca_infos.len();

    // Map alloca value -> alloca index for quick lookup
    let alloca_to_idx: FxHashMap<u32, usize> = alloca_infos
        .iter()
        .enumerate()
        .map(|(i, info)| (info.alloca_value.0, i))
        .collect();

    // Use cached next_value_id if available, otherwise scan
    let mut next_value = if func.next_value_id > 0 {
        func.next_value_id
    } else {
        func.max_value_id() + 1
    };

    // First, insert phi instructions at the appropriate blocks.
    // We do this before renaming so the phi dests get fresh values during rename.
    // For now, insert placeholder phis with empty incoming lists.
    // phi_dests[block_idx][alloca_idx] = the Value for the phi's dest (if there is one)
    let mut phi_dests: Vec<FxHashMap<usize, Value>> = vec![FxHashMap::default(); func.blocks.len()];

    for (block_idx, alloca_set) in phi_locations.iter().enumerate() {
        let mut phi_instructions = Vec::new();
        for &alloca_idx in alloca_set {
            let info = &alloca_infos[alloca_idx];
            let dest = Value(next_value);
            next_value += 1;
            phi_dests[block_idx].insert(alloca_idx, dest);
            phi_instructions.push(Instruction::Phi {
                dest,
                ty: info.ty,
                incoming: Vec::new(), // will be filled during rename
            });
        }
        // Prepend phis to block instructions
        if !phi_instructions.is_empty() {
            // The primitive keeps spans AND inline provenance parallel; the
            // phis are synthesized at the block's entry context.
            func.blocks[block_idx].insert_insts(
                0,
                phi_instructions,
                crate::common::source::Span::dummy(),
            );
        }
    }

    // Rename using dominator tree DFS
    // def_stacks[alloca_idx] = stack of current SSA value for that alloca
    let mut def_stacks: Vec<Vec<Operand>> = vec![Vec::new(); num_allocas];

    // Initialize with undef (zero constant of appropriate type) for allocas
    // that might be read before being written
    for (i, info) in alloca_infos.iter().enumerate() {
        def_stacks[i].push(Operand::Const(IrConst::zero(info.ty)));
    }

    // phi dest -> alloca index (value ids are unique in the function).
    let phi_alloca: FxHashMap<u32, usize> = phi_dests
        .iter()
        .flat_map(|m| m.iter().map(|(&ai, &v)| (v.0, ai)))
        .collect();
    rename_blocks(
        func,
        &alloca_to_idx,
        alloca_infos,
        &mut def_stacks,
        &mut next_value,
        &phi_alloca,
        dom_children,
        label_to_idx,
    );

    // Remove promoted allocas from the entry block, and remove dead loads/stores
    remove_promoted_instructions(func, &alloca_to_idx);

    // Update cached next_value_id for downstream passes
    func.next_value_id = next_value;
}

/// Split blocks until no promoted alloca is defined behind an asm goto in
/// that asm goto's own block; returns whether a block was split.
///
/// An asm goto leaves its block from where it stands, not from the end.
/// Renaming knows that -- its label edges carry the values live at the asm
/// (`goto_label_snapshots`) -- but phi placement works on whole blocks and
/// did not: a store behind the asm goto was taken to reach every successor of
/// the block, the label included.  In
///
/// ```c
/// int err = -EFAULT;
/// asm goto("..." : : : : out);    /* unsafe_put_user(), a static branch */
/// err = 0;
/// out:
///     return err;
/// ```
///
/// one block defines `err` and dominates `out`, so `out` got no phi and read
/// the value from before the store on both ways in: the function returned
/// `-EFAULT` after falling through (GCC 16.2 and Clang 23.1.5: 0), at every
/// optimization level.  Nor can one predecessor label name the two values a
/// label needs when its block reaches it by the asm goto *and* by the
/// terminator, or by two asm gotos with a store between them.
///
/// Ending the block at the asm goto makes each of those an ordinary edge: the
/// label is reached from the head with the old value and from the tail with
/// the new one, the tail does not dominate it, and the dominance frontier
/// puts the phi there.  `cfg_simplify` does not merge across an asm goto, so
/// a tail stays a block of its own.
///
/// Lowering now ends every block at its asm goto (`lower_inline_asm_stmt`)
/// -- promotion was one of several passes that read a block as a whole, and
/// the others had no such step -- and the verifier reports a pass that puts
/// an instruction behind one.  On IR that keeps the rule nothing is split
/// here.  The step stays for the one consumer that turns the shape into a
/// wrong value at every optimization level, should a pass ever rebuild it.
fn isolate_asm_goto_edges(func: &mut IrFunction, promoted: &FxHashSet<u32>) -> bool {
    let defines_promoted = |inst: &Instruction| match inst {
        Instruction::Store { ptr, .. } => promoted.contains(&ptr.0),
        Instruction::InlineAsm { outputs, .. } => {
            outputs.iter().any(|(_, ptr, _)| promoted.contains(&ptr.0))
        }
        _ => false,
    };
    let first_label = func.next_label.max(
        func.blocks
            .iter()
            .map(|block| block.label.0)
            .max()
            .map_or(1, |max| max + 1),
    );
    let mut next_label = first_label;
    let mut idx = 0;
    while idx < func.blocks.len() {
        // The asm goto nearest ahead of the first promoted definition that
        // has one ahead of it.  Asm gotos before that one see the same
        // values as the head's end, and stay where they are.
        let mut nearest_asm_goto = None;
        let mut split_at = None;
        for (position, inst) in func.blocks[idx].instructions.iter().enumerate() {
            if is_asm_goto(inst) {
                nearest_asm_goto = Some(position);
            } else if nearest_asm_goto.is_some() && defines_promoted(inst) {
                split_at = nearest_asm_goto;
                break;
            }
        }
        if let Some(at) = split_at {
            split_block_after(func, idx, at, BlockId(next_label));
            next_label += 1;
        }
        // A tail is the next block, and may hold the next such asm goto.
        idx += 1;
    }
    if next_label == first_label {
        return false;
    }
    func.next_label = next_label;
    true
}

fn is_asm_goto(inst: &Instruction) -> bool {
    matches!(inst, Instruction::InlineAsm { goto_labels, .. } if !goto_labels.is_empty())
}

/// The labels the asm gotos among `instructions` may jump to.
fn asm_goto_targets(instructions: &[Instruction]) -> Vec<BlockId> {
    let mut targets = Vec::new();
    for inst in instructions {
        if let Instruction::InlineAsm { goto_labels, .. } = inst {
            for (_, label) in goto_labels {
                if !targets.contains(label) {
                    targets.push(*label);
                }
            }
        }
    }
    targets
}

/// End block `idx` after its instruction `at`.  What followed, and the
/// terminator, become the block `tail` right behind it; the head branches
/// there.
fn split_block_after(func: &mut IrFunction, idx: usize, at: usize, tail: BlockId) {
    let block = &mut func.blocks[idx];
    let head = block.label;
    // Asked before the instructions are cut: both tests compare lengths.
    let spans_parallel = block.spans_parallel();
    let ids_parallel = block.inline_ids_parallel();
    let instructions = block.instructions.split_off(at + 1);
    let source_spans = if spans_parallel {
        block.source_spans.split_off(at + 1)
    } else {
        // A list that had drifted must not come to fit the shorter head.
        block.source_spans.clear();
        Vec::new()
    };
    let source_inline_ids = if ids_parallel {
        block.source_inline_ids.split_off(at + 1)
    } else {
        block.source_inline_ids.clear();
        Vec::new()
    };
    let terminator = std::mem::replace(&mut block.terminator, Terminator::Branch(tail));
    let head_targets = asm_goto_targets(&block.instructions);

    // The statement a terminator belongs to goes where the terminator goes.
    if let Some(span) = func.terminator_spans.span_of(head, &terminator) {
        let inline_id = func.terminator_spans.inline_of(head, &terminator);
        func.terminator_spans
            .record_inline(tail, span, inline_id, &terminator);
    }

    // A successor names its incoming edges by predecessor label.  An edge
    // that leaves from the tail now is renamed.  A successor both halves
    // reach had one value for the two edges, and keeps it on each.
    let mut tail_targets = asm_goto_targets(&instructions);
    for label in get_successor_labels(&terminator) {
        if !tail_targets.contains(&label) {
            tail_targets.push(label);
        }
    }
    for successor in &mut func.blocks {
        if !tail_targets.contains(&successor.label) {
            continue;
        }
        let also_from_head = head_targets.contains(&successor.label);
        for inst in &mut successor.instructions {
            let Instruction::Phi { incoming, .. } = inst else {
                break; // Phis are always at the start of a block
            };
            if also_from_head {
                let on_the_tail_edge: Vec<(Operand, BlockId)> = incoming
                    .iter()
                    .filter(|(_, from)| *from == head)
                    .map(|(value, _)| (*value, tail))
                    .collect();
                incoming.extend(on_the_tail_edge);
            } else {
                for (_, from) in incoming.iter_mut() {
                    if *from == head {
                        *from = tail;
                    }
                }
            }
        }
    }

    func.blocks.insert(
        idx + 1,
        BasicBlock {
            label: tail,
            instructions,
            terminator,
            source_spans,
            source_inline_ids,
        },
    );
}

/// Push `val` as the current definition of alloca `ai`, logging the push so
/// the dominator-tree walk can undo exactly this block's definitions.
#[inline]
fn push_def(def_stacks: &mut [Vec<Operand>], undo: &mut Vec<usize>, ai: usize, val: Operand) {
    def_stacks[ai].push(val);
    undo.push(ai);
}

/// One step of the dominator-tree walk in `rename_blocks`.
enum RenameWork {
    /// Rename `block`.  `goto_snapshot` holds the def-stack tops at the asm
    /// goto that jumps to it from its dominator-tree parent: they are pushed
    /// first, so the block sees the definitions live along the goto edge,
    /// not those made after the asm in the parent.
    Enter {
        block: usize,
        goto_snapshot: Option<Vec<Operand>>,
    },
    /// Pop every definition pushed since the undo log had length `mark`.
    Exit { mark: usize },
}

/// Dominator-tree preorder walk for variable renaming (Cytron et al.).
///
/// Cost is linear in the size of the function: the definitions a block
/// pushes are recorded in one undo log and exactly those are popped when the
/// block's subtree is done (O(defs), where saving and restoring every
/// alloca's stack depth per block was O(blocks x allocas), quadratic in a long
/// function), a phi finds its alloca through `phi_alloca` (a per-block linear
/// search was quadratic in a block's phis), and the walk is iterative, so a
/// dominator chain thousands of blocks deep (a long sequence of loops) cannot
/// exhaust the stack.  Children are visited in `dom_children` order, as the
/// recursive walk did: fresh values (asm outputs) are numbered identically.
fn rename_blocks(
    func: &mut IrFunction,
    alloca_to_idx: &FxHashMap<u32, usize>,
    alloca_infos: &[AllocaInfo],
    def_stacks: &mut [Vec<Operand>],
    next_value: &mut u32,
    phi_alloca: &FxHashMap<u32, usize>,
    dom_children: &[Vec<usize>],
    label_to_idx: &FxHashMap<BlockId, usize>,
) {
    let mut undo: Vec<usize> = Vec::new();
    let undo = &mut undo;
    let mut work = vec![RenameWork::Enter {
        block: 0,
        goto_snapshot: None,
    }];
    while let Some(step) = work.pop() {
        let (block_idx, goto_snapshot) = match step {
            RenameWork::Exit { mark } => {
                // Unwind this subtree's pushes, newest first. `mark` was
                // the log length at entry, so the clamp never truncates.
                let keep = mark.min(undo.len());
                for ai in undo.drain(keep..).rev() {
                    def_stacks[ai].pop();
                }
                continue;
            }
            RenameWork::Enter {
                block,
                goto_snapshot,
            } => (block, goto_snapshot),
        };
        work.push(RenameWork::Exit { mark: undo.len() });
        if let Some(snapshot) = goto_snapshot {
            for (ai, snap_val) in snapshot.into_iter().enumerate() {
                push_def(def_stacks, undo, ai, snap_val);
            }
        }

        // Process phi nodes in this block - push their dests onto stacks
        for inst in &func.blocks[block_idx].instructions {
            if let Instruction::Phi { dest, .. } = inst {
                if let Some(&alloca_idx) = phi_alloca.get(&dest.0) {
                    push_def(def_stacks, undo, alloca_idx, Operand::Value(*dest));
                }
            }
        }

        // Rewrite instructions in this block.
        //
        // asm goto snapshot: An InlineAsm with goto_labels creates implicit
        // control-flow edges from the *point of the asm* to its label targets.
        // Any definitions that occur *after* the asm goto in the same block
        // (e.g., a subsequent InlineAsm output) must NOT be visible along
        // the goto edge.  We snapshot the def-stack tops at each asm goto
        // and use those snapshots when filling in phi incoming values for
        // the goto targets, instead of the end-of-block def-stack tops.
        let mut new_instructions = Vec::with_capacity(func.blocks[block_idx].instructions.len());
        let mut new_spans = Vec::new();
        let has_spans = !func.blocks[block_idx].source_spans.is_empty();
        if has_spans {
            new_spans.reserve(func.blocks[block_idx].source_spans.len());
        }
        // Map from goto-target BlockId to the def-stack snapshot at the goto point.
        // Each snapshot is a Vec<Operand> indexed by alloca_idx.
        let mut goto_label_snapshots: FxHashMap<BlockId, Vec<Operand>> = FxHashMap::default();
        let (old_spans, old_ids) = func.blocks[block_idx].take_parallel_debug();
        let mut new_ids: Vec<u32> = Vec::new();
        if has_spans {
            new_ids.reserve(old_ids.len());
        }
        let inline_at = |i: usize| {
            old_ids
                .get(i)
                .copied()
                .unwrap_or(crate::ir::instruction::NO_INLINE_INSTANCE)
        };
        for (inst_idx, inst) in func.blocks[block_idx].instructions.drain(..).enumerate() {
            match inst {
                Instruction::Load {
                    dest,
                    ptr,
                    ty,
                    seg_override,
                    volatile,
                    ..
                } => {
                    if let Some(&alloca_idx) = alloca_to_idx.get(&ptr.0) {
                        // Replace load with copy from current SSA value
                        let current_val = def_stacks[alloca_idx]
                            .last()
                            .cloned()
                            .unwrap_or(Operand::Const(IrConst::zero(ty)));
                        new_instructions.push(Instruction::Copy {
                            dest,
                            src: current_val,
                        });
                        if has_spans {
                            new_spans.push(span_at(&old_spans, inst_idx));
                            new_ids.push(inline_at(inst_idx));
                        }
                    } else {
                        new_instructions.push(Instruction::Load {
                            volatile,
                            dest,
                            ptr,
                            ty,
                            seg_override,
                        });
                        if has_spans {
                            new_spans.push(span_at(&old_spans, inst_idx));
                            new_ids.push(inline_at(inst_idx));
                        }
                    }
                }
                Instruction::Store {
                    val,
                    ptr,
                    ty,
                    seg_override,
                    volatile,
                    ..
                } => {
                    if let Some(&alloca_idx) = alloca_to_idx.get(&ptr.0) {
                        // Push the stored value onto the def stack.
                        // Narrow constants to match the alloca type: the IR lowering
                        // always produces I64 constants for integer literals, but on
                        // 32-bit targets this causes phi copies to use 64-bit
                        // operations for 32-bit values, leaving high bits
                        // uninitialized in some paths.
                        let narrowed_val = match val {
                            Operand::Const(c) => {
                                Operand::Const(c.narrowed_to(alloca_infos[alloca_idx].ty))
                            }
                            other => other,
                        };
                        push_def(def_stacks, undo, alloca_idx, narrowed_val);
                        // Remove the store (it's now represented by the SSA def)
                        // (span is dropped along with the instruction)
                    } else {
                        new_instructions.push(Instruction::Store {
                            volatile,
                            val,
                            ptr,
                            ty,
                            seg_override,
                        });
                        if has_spans {
                            new_spans.push(span_at(&old_spans, inst_idx));
                            new_ids.push(inline_at(inst_idx));
                        }
                    }
                }
                Instruction::InlineAsm {
                    template,
                    mut outputs,
                    inputs,
                    clobbers,
                    operand_types,
                    goto_labels,
                    input_symbols,
                    seg_overrides,
                } => {
                    // Snapshot def stacks BEFORE processing outputs, so goto
                    // targets see the values that were live at the point of the
                    // asm goto, not any definitions produced by the asm outputs.
                    if !goto_labels.is_empty() {
                        let snapshot: Vec<Operand> = (0..alloca_infos.len())
                            .map(|ai| {
                                def_stacks[ai]
                                    .last()
                                    .cloned()
                                    .unwrap_or(Operand::Const(IrConst::zero(alloca_infos[ai].ty)))
                            })
                            .collect();
                        for (_, label) in &goto_labels {
                            goto_label_snapshots.insert(*label, snapshot.clone());
                        }
                    }

                    // Replace output pointers that are promoted allocas with fresh SSA values
                    for (_, out_ptr, _) in outputs.iter_mut() {
                        if let Some(&alloca_idx) = alloca_to_idx.get(&out_ptr.0) {
                            let fresh = Value(*next_value);
                            *next_value += 1;
                            *out_ptr = fresh;
                            push_def(def_stacks, undo, alloca_idx, Operand::Value(fresh));
                        }
                    }
                    new_instructions.push(Instruction::InlineAsm {
                        template,
                        outputs,
                        inputs,
                        clobbers,
                        operand_types,
                        goto_labels,
                        input_symbols,
                        seg_overrides,
                    });
                    if has_spans {
                        new_spans.push(span_at(&old_spans, inst_idx));
                        new_ids.push(inline_at(inst_idx));
                    }
                }
                other => {
                    new_instructions.push(other);
                    if has_spans {
                        new_spans.push(span_at(&old_spans, inst_idx));
                        new_ids.push(inline_at(inst_idx));
                    }
                }
            }
        }
        func.blocks[block_idx].instructions = new_instructions;
        func.blocks[block_idx].source_spans = new_spans;
        func.blocks[block_idx].source_inline_ids = if old_ids.is_empty() {
            Vec::new()
        } else {
            new_ids
        };

        // Also rewrite terminator operands if they reference promoted allocas
        // (this shouldn't normally happen, but let's be safe)

        // Fill in phi incoming values in successor blocks
        let mut succ_labels = get_successor_labels(&func.blocks[block_idx].terminator);
        // InlineAsm goto_labels are implicit control flow edges.
        for inst in &func.blocks[block_idx].instructions {
            if let Instruction::InlineAsm { goto_labels, .. } = inst {
                for (_, label) in goto_labels {
                    if !succ_labels.contains(label) {
                        succ_labels.push(*label);
                    }
                }
            }
        }
        let current_block_label = func.blocks[block_idx].label;

        for succ_label in &succ_labels {
            if let Some(&succ_idx) = label_to_idx.get(succ_label) {
                // For each phi in the successor block, fill in our value.
                // For asm goto targets, use the snapshotted def values from the
                // point of the asm goto, not the end-of-block values.
                let goto_snapshot = goto_label_snapshots.get(succ_label);
                for inst in &mut func.blocks[succ_idx].instructions {
                    if let Instruction::Phi { dest, incoming, .. } = inst {
                        // Find which alloca this phi is for
                        if let Some(&alloca_idx) = phi_alloca.get(&dest.0) {
                            let current_val =
                                if let Some(snapshot) = goto_snapshot {
                                    snapshot[alloca_idx]
                                } else {
                                    def_stacks[alloca_idx].last().cloned().unwrap_or(
                                        Operand::Const(IrConst::zero(alloca_infos[alloca_idx].ty)),
                                    )
                                };
                            incoming.push((current_val, current_block_label));
                        }
                    } else {
                        break; // Phis are always at the start of a block
                    }
                }
            }
        }

        // Dominator-tree children, in order (pushed reversed onto the LIFO).
        // A child that is an asm-goto target of this block starts from the
        // snapshot taken at the goto (see `RenameWork::Enter`).
        for &child in dom_children[block_idx].iter().rev() {
            let goto_snapshot = goto_label_snapshots.iter().find_map(|(label, snapshot)| {
                (label_to_idx.get(label) == Some(&child)).then(|| snapshot.clone())
            });
            work.push(RenameWork::Enter {
                block: child,
                goto_snapshot,
            });
        }
    }
}

/// Get successor labels from a terminator.
fn get_successor_labels(term: &Terminator) -> Vec<BlockId> {
    match term {
        Terminator::Branch(label) => vec![*label],
        Terminator::CondBranch {
            true_label,
            false_label,
            ..
        } => {
            if true_label == false_label {
                vec![*true_label]
            } else {
                vec![*true_label, *false_label]
            }
        }
        Terminator::IndirectBranch {
            possible_targets, ..
        } => possible_targets.clone(),
        Terminator::Switch { cases, default, .. } => {
            // Order-preserving dedup (default first, then case arms). The
            // previous `targets.contains(&label)` scanned the growing row per
            // case — quadratic on wide switches (limits-caselabels.c's 100k
            // distinct case labels dominated mem2reg's rename phase).
            let mut targets = Vec::with_capacity(cases.len() + 1);
            let mut seen = FxHashSet::with_capacity_and_hasher(cases.len() + 1, Default::default());
            if seen.insert(*default) {
                targets.push(*default);
            }
            for &(_, label) in cases {
                if seen.insert(label) {
                    targets.push(label);
                }
            }
            targets
        }
        Terminator::Return(_) | Terminator::Unreachable | Terminator::Trap => Vec::new(),
    }
}

/// Remove promoted alloca, load, and store instructions.
fn remove_promoted_instructions(func: &mut IrFunction, alloca_to_idx: &FxHashMap<u32, usize>) {
    // `func.param_alloca_values` is the authoritative record of parameter
    // homes; every other pass (GVN, aggregate SROA, inlining, the backend's
    // `ParamAllocaIndex`) keys off it.  The old code here re-derived the set
    // by counting the first `params.len()` entry-block allocas, which is both
    // a redundant O(instructions) pass and WRONG as soon as an unrelated
    // alloca precedes the homes (inlining, VLA, volatile locals): it would
    // keep that local and delete a real parameter home, leaving the prologue
    // nowhere to spill the incoming ABI register.  It also indexed
    // `func.blocks[0]` unconditionally, which panics for a block-less
    // function.  Reading the field removes all three defects at once.
    //
    // Parameter homes must stay even when promoted: their `Alloca` is what
    // `ParamAllocaIndex` resolves, and the prologue writes the incoming
    // register arguments into it.
    let param_alloca_values: FxHashSet<u32> =
        func.param_alloca_values.iter().map(|v| v.0).collect();

    for block in &mut func.blocks {
        block.retain_insts(|inst| match inst {
            Instruction::Alloca { dest, .. } => {
                !alloca_to_idx.contains_key(&dest.0) || param_alloca_values.contains(&dest.0)
            }
            Instruction::Store { ptr, .. } | Instruction::Load { ptr, .. } => {
                !alloca_to_idx.contains_key(&ptr.0)
            }
            _ => true,
        });
    }
}

/// Return the byte size for an IrType.
fn ir_type_size(ty: IrType) -> usize {
    match ty {
        IrType::I8 | IrType::U8 => 1,
        IrType::I16 | IrType::U16 => 2,
        IrType::I32 | IrType::U32 | IrType::F32 => 4,
        IrType::I64 | IrType::U64 | IrType::F64 => 8,
        IrType::D32 => 4,
        IrType::D64 => 8,
        // Ptr: target-dependent (4 on ILP32, 8 on LP64)
        IrType::Ptr => crate::common::types::target_ptr_size(),
        IrType::I128 | IrType::U128 | IrType::F128 => 16,
        IrType::Void => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::types::AddressSpace;
    use crate::ir::reexports::{BasicBlock, CallInfo, IrBinOp, IrCmpOp, IrParam};

    /// Shapes for the asm-goto edge tests: one `int` in `Value(0)`.
    mod asm_goto_edges {
        use super::*;

        const SLOT: Value = Value(0);

        fn slot() -> Instruction {
            Instruction::Alloca {
                dest: SLOT,
                ty: IrType::I32,
                size: 4,
                align: 0,
                volatile: false,
                semantic_volatile: false,
            }
        }

        fn number(n: i32) -> Operand {
            Operand::Const(IrConst::I32(n))
        }

        fn store(val: Operand) -> Instruction {
            Instruction::Store {
                volatile: false,
                val,
                ptr: SLOT,
                ty: IrType::I32,
                seg_override: AddressSpace::Default,
            }
        }

        fn load(dest: u32) -> Instruction {
            Instruction::Load {
                volatile: false,
                dest: Value(dest),
                ptr: SLOT,
                ty: IrType::I32,
                seg_override: AddressSpace::Default,
            }
        }

        fn asm_goto(label: u32) -> Instruction {
            Instruction::InlineAsm {
                template: "jmp %l0".into(),
                outputs: vec![],
                inputs: vec![],
                clobbers: vec![],
                operand_types: vec![],
                goto_labels: vec![("out".into(), BlockId(label))],
                input_symbols: vec![],
                seg_overrides: vec![],
            }
        }

        fn block(label: u32, instructions: Vec<Instruction>, terminator: Terminator) -> BasicBlock {
            BasicBlock {
                label: BlockId(label),
                instructions,
                terminator,
                source_spans: Vec::new(),
                source_inline_ids: Vec::new(),
            }
        }

        fn promoted(blocks: Vec<BasicBlock>, next_value_id: u32) -> IrFunction {
            let mut func = IrFunction::new("f".to_string(), IrType::I32, vec![], false);
            func.blocks = blocks;
            func.next_value_id = next_value_id;
            promote_function(&mut func, false);
            func
        }

        fn by_label(func: &IrFunction, label: u32) -> &BasicBlock {
            func.blocks
                .iter()
                .find(|block| block.label == BlockId(label))
                .expect("the block")
        }

        /// The incoming edges of the first phi of block `label`, in a fixed
        /// order.
        fn first_phi(func: &IrFunction, label: u32) -> Vec<(Operand, u32)> {
            let Some(Instruction::Phi { incoming, .. }) =
                by_label(func, label).instructions.first()
            else {
                panic!(
                    "block {label} starts with a phi: {:?}",
                    by_label(func, label)
                );
            };
            let mut edges: Vec<(Operand, u32)> = incoming
                .iter()
                .map(|(value, from)| (*value, from.0))
                .collect();
            edges.sort_by_key(|(_, from)| *from);
            edges
        }

        /// `int err = 5; asm goto(out); err = 7; out: return err;`
        ///
        /// The label is reached by the asm goto with 5 and by falling through
        /// with 7.  One block defined `err` and dominated the label, so no
        /// phi was placed and both ways in read 5.
        #[test]
        fn a_store_behind_an_asm_goto_meets_the_old_value_in_a_phi() {
            let func = promoted(
                vec![
                    block(
                        0,
                        vec![slot(), store(number(5)), asm_goto(1), store(number(7))],
                        Terminator::Branch(BlockId(1)),
                    ),
                    block(
                        1,
                        vec![load(1)],
                        Terminator::Return(Some(Operand::Value(Value(1)))),
                    ),
                ],
                2,
            );
            assert_eq!(func.blocks.len(), 3, "the block ends at the asm goto");
            let head = &func.blocks[0];
            assert!(is_asm_goto(head.instructions.last().unwrap()));
            let Terminator::Branch(tail) = head.terminator else {
                panic!("the head falls through: {:?}", head.terminator);
            };
            assert_eq!(func.blocks[1].label, tail, "the tail follows its head");
            assert!(matches!(
                func.blocks[1].terminator,
                Terminator::Branch(BlockId(1))
            ));
            assert!(tail.0 < func.next_label, "the label is accounted for");
            assert_eq!(
                first_phi(&func, 1),
                [(number(5), 0), (number(7), tail.0)],
                "each edge brings the value live where it leaves"
            );
        }

        /// `r = 1; asm goto(out); r = 2; asm goto(out); r = 3; out:` -- three
        /// edges into the label, three values.
        #[test]
        fn every_asm_goto_with_a_store_behind_it_ends_a_block() {
            let func = promoted(
                vec![
                    block(
                        0,
                        vec![
                            slot(),
                            store(number(1)),
                            asm_goto(1),
                            store(number(2)),
                            asm_goto(1),
                            store(number(3)),
                        ],
                        Terminator::Branch(BlockId(1)),
                    ),
                    block(
                        1,
                        vec![load(1)],
                        Terminator::Return(Some(Operand::Value(Value(1)))),
                    ),
                ],
                2,
            );
            assert_eq!(func.blocks.len(), 4);
            let values: Vec<Operand> = first_phi(&func, 1).into_iter().map(|(v, _)| v).collect();
            assert_eq!(values, [number(1), number(2), number(3)]);
        }

        /// `r = 1; asm goto(out); asm goto(out); r = 2; out:` -- the two asm
        /// gotos leave with the same value, so one block end serves both.
        #[test]
        fn asm_gotos_that_see_the_same_values_share_a_block() {
            let func = promoted(
                vec![
                    block(
                        0,
                        vec![
                            slot(),
                            store(number(1)),
                            asm_goto(1),
                            asm_goto(1),
                            store(number(2)),
                        ],
                        Terminator::Branch(BlockId(1)),
                    ),
                    block(
                        1,
                        vec![load(1)],
                        Terminator::Return(Some(Operand::Value(Value(1)))),
                    ),
                ],
                2,
            );
            assert_eq!(func.blocks.len(), 3);
            let head = &func.blocks[0];
            assert_eq!(
                head.instructions.iter().filter(|i| is_asm_goto(i)).count(),
                2
            );
            let values: Vec<Operand> = first_phi(&func, 1).into_iter().map(|(v, _)| v).collect();
            assert_eq!(values, [number(1), number(2)]);
        }

        /// A bottom-tested loop whose exit is also the label:
        /// `do { asm goto(out); s += 1; } while (c); out: return s;`
        /// The back edge and the exit leave from the tail with the new sum;
        /// the asm goto leaves from the head with the old one.
        #[test]
        fn a_loop_that_falls_out_at_the_label_carries_the_new_value() {
            let func = promoted(
                vec![
                    block(
                        0,
                        vec![slot(), store(number(0))],
                        Terminator::Branch(BlockId(1)),
                    ),
                    block(
                        1,
                        vec![
                            asm_goto(2),
                            load(1),
                            Instruction::BinOp {
                                dest: Value(2),
                                op: IrBinOp::Add,
                                lhs: Operand::Value(Value(1)),
                                rhs: number(1),
                                ty: IrType::I32,
                            },
                            store(Operand::Value(Value(2))),
                        ],
                        Terminator::CondBranch {
                            cond: Operand::Value(Value(2)),
                            true_label: BlockId(1),
                            false_label: BlockId(2),
                        },
                    ),
                    block(
                        2,
                        vec![load(3)],
                        Terminator::Return(Some(Operand::Value(Value(3)))),
                    ),
                ],
                4,
            );
            assert_eq!(func.blocks.len(), 4);
            let Terminator::Branch(tail) = by_label(&func, 1).terminator else {
                panic!("the loop head falls through to its tail");
            };
            let Some(Instruction::Phi { dest: sum, .. }) = by_label(&func, 1).instructions.first()
            else {
                panic!("the loop carries the sum in a phi");
            };
            let new_sum = Operand::Value(Value(2));
            // The back edge comes from the tail now.
            assert_eq!(first_phi(&func, 1), [(number(0), 0), (new_sum, tail.0)]);
            assert_eq!(
                first_phi(&func, 2),
                [(Operand::Value(*sum), 1), (new_sum, tail.0)]
            );
        }

        /// A phi that was already there names the split block as one
        /// predecessor.  It had one value for the asm-goto edge and the
        /// terminator edge, and has it on both afterwards.
        #[test]
        fn a_phi_of_an_earlier_promotion_follows_the_split() {
            let existing = Instruction::Phi {
                dest: Value(9),
                ty: IrType::I32,
                incoming: vec![(number(11), BlockId(0)), (number(22), BlockId(1))],
            };
            let func = promoted(
                vec![
                    block(
                        0,
                        vec![slot(), store(number(5)), asm_goto(2), store(number(7))],
                        Terminator::CondBranch {
                            cond: number(1),
                            true_label: BlockId(1),
                            false_label: BlockId(2),
                        },
                    ),
                    block(1, vec![], Terminator::Branch(BlockId(2))),
                    block(
                        2,
                        vec![existing, load(1)],
                        Terminator::Return(Some(Operand::Value(Value(1)))),
                    ),
                ],
                10,
            );
            let Terminator::Branch(tail) = func.blocks[0].terminator else {
                panic!("the head falls through");
            };
            let phis: Vec<Vec<(Operand, u32)>> = by_label(&func, 2)
                .instructions
                .iter()
                .map_while(|inst| match inst {
                    Instruction::Phi { incoming, .. } => {
                        let mut edges: Vec<(Operand, u32)> = incoming
                            .iter()
                            .map(|(value, from)| (*value, from.0))
                            .collect();
                        edges.sort_by_key(|(_, from)| *from);
                        Some(edges)
                    }
                    _ => None,
                })
                .collect();
            let old = [(number(11), 0), (number(22), 1), (number(11), tail.0)];
            let new = [(number(5), 0), (number(7), 1), (number(7), tail.0)];
            assert_eq!(phis.len(), 2);
            assert!(phis.contains(&old.to_vec()), "{phis:?}");
            assert!(phis.contains(&new.to_vec()), "{phis:?}");
        }

        /// Nothing is split for an asm goto with no promoted store behind it:
        /// every edge out of that block carries the same values.
        #[test]
        fn a_block_keeps_its_shape_when_nothing_is_stored_behind_the_asm_goto() {
            let last = promoted(
                vec![
                    block(
                        0,
                        vec![slot(), store(number(5)), asm_goto(1)],
                        Terminator::Branch(BlockId(1)),
                    ),
                    block(
                        1,
                        vec![load(1)],
                        Terminator::Return(Some(Operand::Value(Value(1)))),
                    ),
                ],
                2,
            );
            assert_eq!(last.blocks.len(), 2);
            // A store to a slot that stays in memory is not this pass's edge
            // to get right: the load at the label reads memory.
            let volatile = Instruction::Alloca {
                dest: Value(5),
                ty: IrType::I32,
                size: 4,
                align: 0,
                volatile: true,
                semantic_volatile: true,
            };
            let to_memory = Instruction::Store {
                volatile: true,
                val: number(7),
                ptr: Value(5),
                ty: IrType::I32,
                seg_override: AddressSpace::Default,
            };
            let kept = promoted(
                vec![
                    block(
                        0,
                        vec![slot(), volatile, store(number(5)), asm_goto(1), to_memory],
                        Terminator::Branch(BlockId(1)),
                    ),
                    block(
                        1,
                        vec![load(1)],
                        Terminator::Return(Some(Operand::Value(Value(1)))),
                    ),
                ],
                6,
            );
            assert_eq!(kept.blocks.len(), 2);
        }
    }

    /// Helper to build a simple function with one local variable.
    /// int f() { int x = 42; return x; }
    fn make_simple_function() -> IrFunction {
        let mut func = IrFunction::new("f".to_string(), IrType::I32, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                // %0 = alloca i32
                Instruction::Alloca {
                    dest: Value(0),
                    ty: IrType::I32,
                    size: 4,
                    align: 0,
                    volatile: false,
                    semantic_volatile: false,
                },
                // store 42, %0
                Instruction::Store {
                    volatile: false,
                    val: Operand::Const(IrConst::I32(42)),
                    ptr: Value(0),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                },
                // %1 = load %0
                Instruction::Load {
                    volatile: false,
                    dest: Value(1),
                    ptr: Value(0),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(1)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func
    }

    #[test]
    fn test_simple_promotion() {
        let mut module = IrModule::new();
        module.functions.push(make_simple_function());
        promote_allocas(&mut module);

        let func = &module.functions[0];
        // The alloca should be removed, store removed, load replaced with copy
        let entry = &func.blocks[0];
        // Should have just a Copy instruction (load was replaced)
        assert!(
            entry
                .instructions
                .iter()
                .any(|inst| matches!(inst, Instruction::Copy { .. }))
        );
        // Should not have any Store to the promoted alloca
        assert!(
            !entry
                .instructions
                .iter()
                .any(|inst| matches!(inst, Instruction::Store { ptr: Value(0), .. }))
        );
    }

    /// A dominator chain 50 000 blocks deep (a long sequence of statements
    /// or loops each ending its block) renames on a 1 MiB stack: the walk is
    /// iterative, so its depth costs heap, not stack.  Every load must
    /// resolve to the store of the block before it.
    #[test]
    fn rename_walk_handles_deep_dominator_chain() {
        const N: u32 = 50_000;
        let run = || {
            let mut func = IrFunction::new("deep".to_string(), IrType::I32, vec![], false);
            let st = |val: Operand| Instruction::Store {
                volatile: false,
                val,
                ptr: Value(0),
                ty: IrType::I32,
                seg_override: AddressSpace::Default,
            };
            let ld = |dest: u32| Instruction::Load {
                volatile: false,
                dest: Value(dest),
                ptr: Value(0),
                ty: IrType::I32,
                seg_override: AddressSpace::Default,
            };
            func.blocks.push(BasicBlock {
                label: BlockId(0),
                instructions: vec![
                    Instruction::Alloca {
                        dest: Value(0),
                        ty: IrType::I32,
                        size: 4,
                        align: 0,
                        volatile: false,
                        semantic_volatile: false,
                    },
                    st(Operand::Const(IrConst::I32(0))),
                ],
                terminator: Terminator::Branch(BlockId(1)),
                source_spans: Vec::new(),
                source_inline_ids: Vec::new(),
            });
            // Block b: v(2b-1) = load x; v(2b) = v(2b-1) + 1; store v(2b).
            for b in 1..=N {
                func.blocks.push(BasicBlock {
                    label: BlockId(b),
                    instructions: vec![
                        ld(2 * b - 1),
                        Instruction::BinOp {
                            dest: Value(2 * b),
                            op: IrBinOp::Add,
                            lhs: Operand::Value(Value(2 * b - 1)),
                            rhs: Operand::Const(IrConst::I32(1)),
                            ty: IrType::I32,
                        },
                        st(Operand::Value(Value(2 * b))),
                    ],
                    terminator: Terminator::Branch(BlockId(b + 1)),
                    source_spans: Vec::new(),
                    source_inline_ids: Vec::new(),
                });
            }
            func.blocks.push(BasicBlock {
                label: BlockId(N + 1),
                instructions: vec![ld(2 * N + 1)],
                terminator: Terminator::Return(Some(Operand::Value(Value(2 * N + 1)))),
                source_spans: Vec::new(),
                source_inline_ids: Vec::new(),
            });
            func.next_value_id = 2 * N + 2;
            let mut module = IrModule::new();
            module.functions.push(func);
            promote_allocas(&mut module);
            let func = &module.functions[0];
            for blk in &func.blocks {
                for inst in &blk.instructions {
                    assert!(
                        !matches!(
                            inst,
                            Instruction::Alloca { .. }
                                | Instruction::Load { .. }
                                | Instruction::Store { .. }
                        ),
                        "unpromoted {inst:?} in block {}",
                        blk.label.0
                    );
                }
            }
            // Block b's load became a copy of block (b-1)'s sum (the
            // constant 0 for block 1), and the return reads block N's sum.
            for b in 1..=N as usize {
                let want = if b == 1 {
                    Operand::Const(IrConst::I32(0))
                } else {
                    Operand::Value(Value(2 * (b as u32 - 1)))
                };
                assert!(
                    func.blocks[b].instructions.iter().any(|i| matches!(i,
                        Instruction::Copy { dest, src }
                            if dest.0 == 2 * b as u32 - 1 && *src == want)),
                    "block {b}: load not renamed to {want:?}"
                );
            }
            assert!(
                func.blocks[N as usize + 1]
                    .instructions
                    .iter()
                    .any(|i| matches!(i,
                Instruction::Copy { dest, src: Operand::Value(Value(s)) }
                    if dest.0 == 2 * N + 1 && *s == 2 * N))
            );
        };
        std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(run)
            .expect("spawn")
            .join()
            .expect("deep-chain rename must not overflow a 1 MiB stack");
    }

    #[test]
    fn test_diamond_phi_insertion() {
        // int f(int cond) {
        //   int x;
        //   if (cond) x = 1; else x = 2;
        //   return x;
        // }
        let mut func = IrFunction::new(
            "f".to_string(),
            IrType::I32,
            vec![IrParam {
                ty: IrType::I32,
                noalias: false,
                struct_size: None,
                struct_align: None,
                param_align: None,
                struct_eightbyte_classes: Vec::new(),
                fp_agg_class: None,
                is_f128_sse: false,
            }],
            false,
        );

        // entry: alloca for param, alloca for x, branch
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                // %0 = alloca i32 (param)
                Instruction::Alloca {
                    dest: Value(0),
                    ty: IrType::I32,
                    size: 4,
                    align: 0,
                    volatile: false,
                    semantic_volatile: false,
                },
                // %1 = alloca i32 (x)
                Instruction::Alloca {
                    dest: Value(1),
                    ty: IrType::I32,
                    size: 4,
                    align: 0,
                    volatile: false,
                    semantic_volatile: false,
                },
                // %2 = load %0 (read param)
                Instruction::Load {
                    volatile: false,
                    dest: Value(2),
                    ptr: Value(0),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                },
                // %3 = cmp ne %2, 0
                Instruction::Cmp {
                    dest: Value(3),
                    op: IrCmpOp::Ne,
                    lhs: Operand::Value(Value(2)),
                    rhs: Operand::Const(IrConst::I32(0)),
                    ty: IrType::I32,
                },
            ],
            terminator: Terminator::CondBranch {
                cond: Operand::Value(Value(3)),
                true_label: BlockId(1),
                false_label: BlockId(2),
            },
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        // then: store 1 to x, branch to merge
        func.blocks.push(BasicBlock {
            label: BlockId(1),
            instructions: vec![Instruction::Store {
                volatile: false,
                val: Operand::Const(IrConst::I32(1)),
                ptr: Value(1),
                ty: IrType::I32,
                seg_override: AddressSpace::Default,
            }],
            terminator: Terminator::Branch(BlockId(3)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        // else: store 2 to x, branch to merge
        func.blocks.push(BasicBlock {
            label: BlockId(2),
            instructions: vec![Instruction::Store {
                volatile: false,
                val: Operand::Const(IrConst::I32(2)),
                ptr: Value(1),
                ty: IrType::I32,
                seg_override: AddressSpace::Default,
            }],
            terminator: Terminator::Branch(BlockId(3)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        // merge: load x, return
        func.blocks.push(BasicBlock {
            label: BlockId(3),
            instructions: vec![Instruction::Load {
                volatile: false,
                dest: Value(4),
                ptr: Value(1),
                ty: IrType::I32,
                seg_override: AddressSpace::Default,
            }],
            terminator: Terminator::Return(Some(Operand::Value(Value(4)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        let mut module = IrModule::new();
        module.functions.push(func);
        promote_allocas(&mut module);

        let func = &module.functions[0];
        // The merge block should have a phi node
        let merge = &func.blocks[3];
        let has_phi = merge
            .instructions
            .iter()
            .any(|inst| matches!(inst, Instruction::Phi { .. }));
        assert!(has_phi, "Expected phi node in merge block");

        // Verify phi has two incoming values
        if let Some(Instruction::Phi { incoming, .. }) = merge.instructions.first() {
            assert_eq!(incoming.len(), 2, "Phi should have 2 incoming values");
        }
    }

    #[test]
    fn test_non_promotable_address_taken() {
        // An alloca whose address is passed to a function should not be promoted
        let mut func = IrFunction::new("f".to_string(), IrType::I32, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::Alloca {
                    dest: Value(0),
                    ty: IrType::I32,
                    size: 4,
                    align: 0,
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
                // Pass address to a function (address-taken)
                Instruction::Call {
                    func: "use_ptr".to_string(),
                    info: CallInfo {
                        dest: None,
                        args: vec![Operand::Value(Value(0))],
                        arg_types: vec![IrType::Ptr],
                        return_type: IrType::Void,
                        is_variadic: false,
                        num_fixed_args: 1,
                        struct_arg_sizes: vec![None],
                        struct_arg_aligns: vec![],
                        struct_arg_classes: Vec::new(),
                        struct_arg_fp_agg_classes: Vec::new(),
                        struct_arg_is_f128_sse: Vec::new(),
                        is_sret: false,
                        calling_convention: crate::common::types::CallingConvention::Default,
                        is_fastcall: false,
                        regparm: None,
                        is_pure: false,
                        is_const: false,
                        memory: Default::default(),
                        assume_library: false,
                        ret_eightbyte_classes: Vec::new(),
                        ret_is_f128_sse: false,
                        ret_is_vector128: false,
                        cold: false,
                    },
                },
                Instruction::Load {
                    volatile: false,
                    dest: Value(1),
                    ptr: Value(0),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(1)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        let mut module = IrModule::new();
        module.functions.push(func);
        promote_allocas(&mut module);

        // The alloca should NOT be promoted (address is taken by call)
        let func = &module.functions[0];
        let has_alloca = func.blocks[0]
            .instructions
            .iter()
            .any(|inst| matches!(inst, Instruction::Alloca { dest: Value(0), .. }));
        assert!(has_alloca, "Address-taken alloca should not be promoted");
    }

    #[test]
    fn test_loop_phi() {
        // int f() { int sum = 0; for (int i = 0; i < 10; i++) sum += i; return sum; }
        let mut func = IrFunction::new("f".to_string(), IrType::I32, vec![], false);

        // entry: allocas, init, branch to loop header
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::Alloca {
                    dest: Value(0),
                    ty: IrType::I32,
                    size: 4,
                    align: 0,
                    volatile: false,
                    semantic_volatile: false,
                }, // sum
                Instruction::Alloca {
                    dest: Value(1),
                    ty: IrType::I32,
                    size: 4,
                    align: 0,
                    volatile: false,
                    semantic_volatile: false,
                }, // i
                Instruction::Store {
                    volatile: false,
                    val: Operand::Const(IrConst::I32(0)),
                    ptr: Value(0),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                },
                Instruction::Store {
                    volatile: false,
                    val: Operand::Const(IrConst::I32(0)),
                    ptr: Value(1),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                },
            ],
            terminator: Terminator::Branch(BlockId(1)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        // loop_header: load i, cmp, cond branch
        func.blocks.push(BasicBlock {
            label: BlockId(1),
            instructions: vec![
                Instruction::Load {
                    volatile: false,
                    dest: Value(2),
                    ptr: Value(1),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                },
                Instruction::Cmp {
                    dest: Value(3),
                    op: IrCmpOp::Slt,
                    lhs: Operand::Value(Value(2)),
                    rhs: Operand::Const(IrConst::I32(10)),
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

        // loop_body: sum += i, i++, branch back
        func.blocks.push(BasicBlock {
            label: BlockId(2),
            instructions: vec![
                Instruction::Load {
                    volatile: false,
                    dest: Value(4),
                    ptr: Value(0),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                },
                Instruction::Load {
                    volatile: false,
                    dest: Value(5),
                    ptr: Value(1),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                },
                Instruction::BinOp {
                    dest: Value(6),
                    op: IrBinOp::Add,
                    lhs: Operand::Value(Value(4)),
                    rhs: Operand::Value(Value(5)),
                    ty: IrType::I32,
                },
                Instruction::Store {
                    volatile: false,
                    val: Operand::Value(Value(6)),
                    ptr: Value(0),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                },
                Instruction::BinOp {
                    dest: Value(7),
                    op: IrBinOp::Add,
                    lhs: Operand::Value(Value(5)),
                    rhs: Operand::Const(IrConst::I32(1)),
                    ty: IrType::I32,
                },
                Instruction::Store {
                    volatile: false,
                    val: Operand::Value(Value(7)),
                    ptr: Value(1),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                },
            ],
            terminator: Terminator::Branch(BlockId(1)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        // exit: load sum, return
        func.blocks.push(BasicBlock {
            label: BlockId(3),
            instructions: vec![Instruction::Load {
                volatile: false,
                dest: Value(8),
                ptr: Value(0),
                ty: IrType::I32,
                seg_override: AddressSpace::Default,
            }],
            terminator: Terminator::Return(Some(Operand::Value(Value(8)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        let mut module = IrModule::new();
        module.functions.push(func);
        promote_allocas(&mut module);

        let func = &module.functions[0];
        // loop_header should have phi nodes for sum and i
        let header = &func.blocks[1];
        let phi_count = header
            .instructions
            .iter()
            .filter(|inst| matches!(inst, Instruction::Phi { .. }))
            .count();
        assert_eq!(phi_count, 2, "Loop header should have 2 phi nodes");
    }

    #[test]
    fn test_volatile_alloca_not_promoted() {
        // A volatile alloca should never be promoted to SSA, even though
        // it is scalar and only used by loads/stores.
        let mut func = IrFunction::new("f".to_string(), IrType::I32, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                // %0 = alloca i32 (volatile)
                Instruction::Alloca {
                    dest: Value(0),
                    ty: IrType::I32,
                    size: 4,
                    align: 0,
                    volatile: true,
                    semantic_volatile: true,
                },
                Instruction::Store {
                    volatile: false,
                    val: Operand::Const(IrConst::I32(42)),
                    ptr: Value(0),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                },
                Instruction::Load {
                    volatile: false,
                    dest: Value(1),
                    ptr: Value(0),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(1)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        let mut module = IrModule::new();
        module.functions.push(func);
        promote_allocas(&mut module);

        // The volatile alloca should NOT be promoted
        let func = &module.functions[0];
        let has_alloca = func.blocks[0].instructions.iter().any(|inst| {
            matches!(
                inst,
                Instruction::Alloca {
                    dest: Value(0),
                    volatile: true,
                    semantic_volatile: true,
                    ..
                }
            )
        });
        assert!(has_alloca, "Volatile alloca should not be promoted");
        // Store should still exist
        let has_store = func.blocks[0]
            .instructions
            .iter()
            .any(|inst| matches!(inst, Instruction::Store { ptr: Value(0), .. }));
        assert!(has_store, "Store to volatile alloca should not be removed");
    }

    #[test]
    fn test_dominator_computation() {
        // Simple diamond CFG: 0 -> 1, 0 -> 2, 1 -> 3, 2 -> 3
        let succs = analysis::FlatAdj::from_vecs_usize(&[
            vec![1, 2], // 0
            vec![3],    // 1
            vec![3],    // 2
            vec![],     // 3
        ]);
        let preds = analysis::FlatAdj::from_vecs_usize(&[
            vec![],     // 0
            vec![0],    // 1
            vec![0],    // 2
            vec![1, 2], // 3
        ]);
        let idom = analysis::compute_dominators(4, &preds, &succs);
        assert_eq!(idom[0], 0); // entry dominates itself
        assert_eq!(idom[1], 0); // 0 dominates 1
        assert_eq!(idom[2], 0); // 0 dominates 2
        assert_eq!(idom[3], 0); // 0 dominates 3 (join point)
    }

    #[test]
    fn test_dominance_frontier() {
        // Diamond: 0 -> 1, 0 -> 2, 1 -> 3, 2 -> 3
        let preds = analysis::FlatAdj::from_vecs_usize(&[
            vec![],     // 0
            vec![0],    // 1
            vec![0],    // 2
            vec![1, 2], // 3
        ]);
        let idom = vec![0, 0, 0, 0];
        let df = analysis::compute_dominance_frontiers(4, &preds, &idom);
        // DF(1) = {3}, DF(2) = {3}
        assert!(df[1].contains(&3));
        assert!(df[2].contains(&3));
        assert!(df[0].is_empty());
        assert!(df[3].is_empty());
    }

    #[test]
    fn test_inline_asm_output_promotion() {
        // Test that mem2reg promotes an alloca used as an InlineAsm output
        // with a register constraint ("=r"). The alloca should be replaced
        // with a fresh SSA value in the InlineAsm output.
        //
        // Pattern: unsigned long __ptr;
        //          asm("" : "=r"(__ptr) : "0"(addr));
        //          return __ptr;
        //
        // Before mem2reg:
        //   %0 = alloca i64
        //   inline_asm outputs=[("=r", %0)] inputs=[("0", ...)]
        //   %1 = load %0
        //   ret %1
        //
        // After mem2reg:
        //   inline_asm outputs=[("=r", %fresh)] inputs=[...]
        //   %1 = copy Value(%fresh)
        //   ret %1
        let mut func = IrFunction::new("test_asm_promote".to_string(), IrType::I64, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                // %0 = alloca i64
                Instruction::Alloca {
                    dest: Value(0),
                    ty: IrType::I64,
                    size: 8,
                    align: 8,
                    volatile: false,
                    semantic_volatile: false,
                },
                // inline_asm outputs=[("=r", %0)]
                Instruction::InlineAsm {
                    template: String::new(),
                    outputs: vec![("=r".to_string(), Value(0), None)],
                    inputs: vec![("0".to_string(), Operand::Const(IrConst::I64(100)), None)],
                    clobbers: vec![],
                    operand_types: vec![IrType::I64],
                    goto_labels: vec![],
                    input_symbols: vec![],
                    seg_overrides: vec![AddressSpace::Default],
                },
                // %1 = load %0
                Instruction::Load {
                    volatile: false,
                    dest: Value(1),
                    ptr: Value(0),
                    ty: IrType::I64,
                    seg_override: AddressSpace::Default,
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(1)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 2;

        let mut module = IrModule::new();
        module.functions.push(func);
        promote_allocas(&mut module);

        let func = &module.functions[0];
        // The alloca should be gone (promoted)
        let has_alloca = func.blocks[0]
            .instructions
            .iter()
            .any(|inst| matches!(inst, Instruction::Alloca { .. }));
        assert!(
            !has_alloca,
            "Alloca should be promoted when used only as InlineAsm output"
        );

        // The InlineAsm should now have a fresh SSA value as output (not the alloca)
        let asm_output = func.blocks[0].instructions.iter().find_map(|inst| {
            if let Instruction::InlineAsm { outputs, .. } = inst {
                Some(outputs[0].1.0) // Value ID of first output
            } else {
                None
            }
        });
        assert!(asm_output.is_some(), "InlineAsm instruction should exist");
        let fresh_id = asm_output.unwrap();
        assert_ne!(
            fresh_id, 0,
            "InlineAsm output should be a fresh value, not the original alloca"
        );

        // The load should be replaced with a Copy from the fresh value
        let has_copy_from_fresh = func.blocks[0].instructions.iter().any(|inst| {
            if let Instruction::Copy {
                src: Operand::Value(v),
                ..
            } = inst
            {
                v.0 == fresh_id
            } else {
                false
            }
        });
        assert!(
            has_copy_from_fresh,
            "Load should be replaced with Copy from fresh InlineAsm output"
        );

        // No Load instruction should remain (it was promoted to Copy)
        let has_load = func.blocks[0]
            .instructions
            .iter()
            .any(|inst| matches!(inst, Instruction::Load { .. }));
        assert!(!has_load, "Load from promoted alloca should be removed");
    }

    #[test]
    fn test_inline_asm_memory_constraint_not_promoted() {
        // InlineAsm with memory/address constraints ("+m", "+A") should NOT
        // be promoted because the alloca address is passed as a Value operand.
        //
        // Pattern: asm("csrrw %0, satp, %1" : "+m"(*ptr) : ...)
        //
        // The alloca's address is taken (used as input Value), so it must stay.
        let mut func = IrFunction::new(
            "test_asm_no_promote".to_string(),
            IrType::I64,
            vec![],
            false,
        );
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                // %0 = alloca i64
                Instruction::Alloca {
                    dest: Value(0),
                    ty: IrType::I64,
                    size: 8,
                    align: 8,
                    volatile: false,
                    semantic_volatile: false,
                },
                // store 42, %0
                Instruction::Store {
                    volatile: false,
                    val: Operand::Const(IrConst::I64(42)),
                    ptr: Value(0),
                    ty: IrType::I64,
                    seg_override: AddressSpace::Default,
                },
                // inline_asm outputs=[("=m", %0)] inputs=[("m", Value(%0))]
                // The input uses the alloca's address (Value(%0)), which means address-taken
                Instruction::InlineAsm {
                    template: "nop".to_string(),
                    outputs: vec![("=r".to_string(), Value(0), None)],
                    inputs: vec![("m".to_string(), Operand::Value(Value(0)), None)],
                    clobbers: vec![],
                    operand_types: vec![IrType::I64],
                    goto_labels: vec![],
                    input_symbols: vec![],
                    seg_overrides: vec![AddressSpace::Default, AddressSpace::Default],
                },
                // %1 = load %0
                Instruction::Load {
                    volatile: false,
                    dest: Value(1),
                    ptr: Value(0),
                    ty: IrType::I64,
                    seg_override: AddressSpace::Default,
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(1)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 2;

        let mut module = IrModule::new();
        module.functions.push(func);
        promote_allocas(&mut module);

        let func = &module.functions[0];
        // The alloca should still exist (NOT promoted because address is taken via input)
        let has_alloca = func.blocks[0]
            .instructions
            .iter()
            .any(|inst| matches!(inst, Instruction::Alloca { .. }));
        assert!(
            has_alloca,
            "Alloca should NOT be promoted when its address is used as InlineAsm input Value"
        );
    }

    #[test]
    fn test_inline_asm_memory_output_only_not_promoted() {
        // InlineAsm with "=m" output-only constraint should NOT be promoted.
        // The alloca appears ONLY in outputs (not inputs), but the inline asm
        // writes directly to the alloca's stack memory. Promoting it would cause
        // the backend to lose the stack address, resulting in writes to garbage.
        //
        // Pattern: asm("mov %1, %0" : "=m"(result) : "r"(value))
        let mut func = IrFunction::new(
            "test_asm_mem_output_only".to_string(),
            IrType::I32,
            vec![],
            false,
        );
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                // %0 = alloca i32 (for "=m" output)
                Instruction::Alloca {
                    dest: Value(0),
                    ty: IrType::I32,
                    size: 4,
                    align: 4,
                    volatile: false,
                    semantic_volatile: false,
                },
                // inline_asm outputs=[("=m", %0)] inputs=[("r", const 42)]
                // Output is memory-only; alloca must NOT be promoted.
                Instruction::InlineAsm {
                    template: "movl $42, %0".to_string(),
                    outputs: vec![("=m".to_string(), Value(0), None)],
                    inputs: vec![],
                    clobbers: vec![],
                    operand_types: vec![IrType::I32],
                    goto_labels: vec![],
                    input_symbols: vec![],
                    seg_overrides: vec![AddressSpace::Default],
                },
                // %1 = load %0
                Instruction::Load {
                    volatile: false,
                    dest: Value(1),
                    ptr: Value(0),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(1)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 2;

        let mut module = IrModule::new();
        module.functions.push(func);
        promote_allocas(&mut module);

        let func = &module.functions[0];
        // The alloca MUST still exist — it was NOT promoted because the "=m"
        // constraint means the inline asm writes directly to stack memory.
        let has_alloca = func.blocks[0]
            .instructions
            .iter()
            .any(|inst| matches!(inst, Instruction::Alloca { .. }));
        assert!(
            has_alloca,
            "Alloca should NOT be promoted when used as =m inline asm output"
        );
    }

    #[test]
    fn backend_initialized_aggregate_param_is_not_promoted_from_undef() {
        let mut func = IrFunction::new(
            "wide_bitfield_update".to_string(),
            IrType::I64,
            vec![IrParam {
                ty: IrType::Ptr,
                noalias: false,
                struct_size: Some(8),
                struct_align: Some(8),
                param_align: None,
                struct_eightbyte_classes: vec![crate::common::types::EightbyteClass::Integer],
                fp_agg_class: None,
                is_f128_sse: false,
            }],
            false,
        );
        func.param_alloca_values.push(Value(0));
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::Alloca {
                    dest: Value(0),
                    ty: IrType::Ptr,
                    size: 8,
                    align: 8,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Load {
                    volatile: false,
                    dest: Value(1),
                    ptr: Value(0),
                    ty: IrType::U64,
                    seg_override: AddressSpace::Default,
                },
                Instruction::BinOp {
                    dest: Value(2),
                    op: IrBinOp::Or,
                    lhs: Operand::Value(Value(1)),
                    rhs: Operand::Const(IrConst::I64(0x1200)),
                    ty: IrType::U64,
                },
                Instruction::Store {
                    volatile: false,
                    val: Operand::Value(Value(2)),
                    ptr: Value(0),
                    ty: IrType::U64,
                    seg_override: AddressSpace::Default,
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(2)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 3;

        let mut module = IrModule::new();
        module.functions.push(func);
        promote_allocas_with_params(&mut module);

        let instructions = &module.functions[0].blocks[0].instructions;
        assert!(
            instructions
                .iter()
                .any(|inst| matches!(inst, Instruction::Load { ptr: Value(0), .. }))
        );
        assert!(
            instructions
                .iter()
                .any(|inst| matches!(inst, Instruction::Store { ptr: Value(0), .. }))
        );
    }

    /// A prefix alloca (inlined local, VLA, volatile local) must not be
    /// mistaken for a parameter home.  The parameter homes are identified by
    /// `func.param_alloca_values`, NOT by their position among entry-block
    /// allocas.  Before this fix the first `params.len()` allocas were
    /// protected, so the prefix local survived while the REAL home was
    /// promoted away -- leaving the prologue nowhere to spill the incoming
    /// ABI register.
    #[test]
    fn prefix_alloca_does_not_steal_parameter_home_protection() {
        let param = IrParam {
            ty: IrType::I32,
            noalias: false,
            struct_size: None,
            struct_align: None,
            param_align: None,
            struct_eightbyte_classes: Vec::new(),
            fp_agg_class: None,
            is_f128_sse: false,
        };
        let mut func = IrFunction::new("f".to_string(), IrType::I32, vec![param], false);
        // Value(0) is an unrelated local placed BEFORE the home Value(1).
        func.param_alloca_values = vec![Value(1)];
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
                Instruction::Alloca {
                    dest: Value(1),
                    ty: IrType::I32,
                    size: 4,
                    align: 4,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Store {
                    val: Operand::Const(IrConst::I32(7)),
                    ptr: Value(0),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                },
                Instruction::ParamRef {
                    dest: Value(2),
                    param_idx: 0,
                    ty: IrType::I32,
                },
                Instruction::Store {
                    val: Operand::Value(Value(2)),
                    ptr: Value(1),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                },
                Instruction::Load {
                    dest: Value(3),
                    ptr: Value(0),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                },
                Instruction::Load {
                    dest: Value(4),
                    ptr: Value(1),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                },
                Instruction::BinOp {
                    dest: Value(5),
                    op: IrBinOp::Add,
                    lhs: Operand::Value(Value(3)),
                    rhs: Operand::Value(Value(4)),
                    ty: IrType::I32,
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(5)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });

        promote_function(&mut func, false);

        let allocas: Vec<u32> = func.blocks[0]
            .instructions
            .iter()
            .filter_map(|i| match i {
                Instruction::Alloca { dest, .. } => Some(dest.0),
                _ => None,
            })
            .collect();
        assert_eq!(
            allocas,
            vec![1],
            "the authoritative parameter home must survive; the prefix local \
             must be promoted away"
        );
        assert_eq!(func.param_alloca_values, vec![Value(1)]);
    }

    /// A block-less function must not panic in either mem2reg scan.
    #[test]
    fn empty_block_list_is_a_no_op() {
        let mut func = IrFunction::new("f".to_string(), IrType::Void, vec![], false);
        promote_function(&mut func, false);
        assert!(func.blocks.is_empty());
        assert!(find_promotable_allocas(&func, false).is_empty());
        remove_promoted_instructions(&mut func, &FxHashMap::default());
        assert!(func.blocks.is_empty());
    }
}
