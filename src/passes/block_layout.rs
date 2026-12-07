//! Block layout: reorder function blocks into reverse post-order.
//!
//! Several passes (vectorization, inlining, switch outlining) append new
//! blocks at the end of `func.blocks`, leaving the linearized block order
//! unrelated to execution order. The backend's liveness analysis numbers
//! instructions in block order, so an out-of-order loop exit block stretches
//! live intervals across unrelated code — including calls — which defeats
//! register allocation (a vector or FP accumulator that should stay in a
//! register for the whole loop gets stack-homed instead).
//!
//! Re-layout in reverse post-order keeps each loop's blocks and its exit
//! block contiguous. Block identity is the `label` field (terminators
//! reference labels, not positions), so reordering the list is
//! semantics-preserving.
//!
//! # Why RPO alone is not enough
//!
//! RPO is a *topological* order; it has no notion of which edge is HOT. In a
//! search loop it happily places the cold `return` block between the body and
//! the latch:
//!
//! ```text
//! .LBB1:  cmpq %rdx, %rbx ; jae .LBB5     # loop test, not taken
//! .LBB2:  movzbl (%rdi,%rbx), %eax
//!         cmpl %r8d, %eax  ; jne .LBB4    # TAKEN every iteration
//! .LBB3:  <return the match>              # cold, executes at most once
//! .LBB4:  leaq 1(%rbx), %rbx ; jmp .LBB1  # TAKEN every iteration
//! .LBB5:  <return null>
//! ```
//!
//! Three branches per iteration, **two of them taken**, where Clang emits two
//! branches with one taken. The instruction count is not the problem — the
//! layout is.
//!
//! [`relayout_blocks_loop_aware`] fixes it by preferring, at every step, the
//! successor that stays inside the current loop. The cold returns sink past
//! the latch, the body falls straight into the latch, and the backend's
//! existing branch inversion (`comparison.rs`, which flips the condition when
//! the true-target is the next block) turns the taken `jne .LBB4` into a
//! not-taken `je .LBB3` for free. Same instructions, one fewer taken branch
//! per iteration.

use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::ir::instruction::{BasicBlock, Terminator};
use crate::ir::reexports::IrFunction;

/// Blocks reachable from the entry, following terminator and `asm goto` edges.
fn reachable_set(func: &IrFunction) -> std::collections::HashSet<usize> {
    let mut pos: FxHashMap<u32, usize> = FxHashMap::default();
    for (i, b) in func.blocks.iter().enumerate() {
        pos.insert(b.label.0, i);
    }
    let mut seen = std::collections::HashSet::new();
    if func.blocks.is_empty() {
        return seen;
    }
    let mut stack = vec![0usize];
    seen.insert(0usize);
    while let Some(bi) = stack.pop() {
        let mut succ: Vec<u32> = Vec::new();
        collect_successor_labels(&func.blocks[bi].terminator, &mut succ);
        for inst in &func.blocks[bi].instructions {
            if let crate::ir::instruction::Instruction::InlineAsm { goto_labels, .. } = inst {
                succ.extend(goto_labels.iter().map(|(_, l)| l.0));
            }
        }
        for sl in succ {
            if let Some(&sb) = pos.get(&sl) {
                if seen.insert(sb) {
                    stack.push(sb);
                }
            }
        }
    }
    seen
}

/// Reverse post-order of the block indices, entry first.
/// Unreachable blocks keep their original relative order at the end.
fn reverse_postorder(func: &IrFunction) -> Vec<usize> {
    let mut pos_of_label: FxHashMap<u32, usize> = FxHashMap::default();
    for (idx, block) in func.blocks.iter().enumerate() {
        pos_of_label.insert(block.label.0, idx);
    }
    let entry = func.blocks[0].label.0;
    let mut visited: FxHashSet<u32> = FxHashSet::default();
    let mut postorder: Vec<u32> = Vec::with_capacity(func.blocks.len());
    let mut stack: Vec<(u32, bool)> = vec![(entry, false)];
    while let Some((label, processed)) = stack.pop() {
        if processed {
            postorder.push(label);
            continue;
        }
        if !visited.insert(label) {
            continue;
        }
        stack.push((label, true));
        let mut succs: Vec<u32> = Vec::new();
        if let Some(&idx) = pos_of_label.get(&label) {
            collect_successor_labels(&func.blocks[idx].terminator, &mut succs);
            for inst in &func.blocks[idx].instructions {
                if let crate::ir::instruction::Instruction::InlineAsm { goto_labels, .. } = inst {
                    succs.extend(goto_labels.iter().map(|(_, l)| l.0));
                }
            }
        }
        for &sl in &succs {
            if pos_of_label.contains_key(&sl) && !visited.contains(&sl) {
                stack.push((sl, false));
            }
        }
    }
    postorder.reverse();
    let mut order: Vec<usize> = postorder.iter().map(|l| pos_of_label[l]).collect();
    let mut seen: FxHashSet<usize> = order.iter().copied().collect();
    for idx in 0..func.blocks.len() {
        if seen.insert(idx) {
            order.push(idx);
        }
    }
    order
}

/// Commit `new_order` to `func.blocks`. Returns 1 if anything moved.
fn apply_order(func: &mut IrFunction, new_order: Vec<usize>) -> usize {
    debug_assert_eq!(new_order.len(), func.blocks.len());
    if new_order
        .iter()
        .enumerate()
        .all(|(new_pos, &old_pos)| new_pos == old_pos)
    {
        return 0;
    }
    let mut old: Vec<Option<BasicBlock>> = func.blocks.drain(..).map(Some).collect();
    func.blocks = new_order
        .into_iter()
        .map(|i| old[i].take().expect("each block placed exactly once"))
        .collect();
    1
}

/// Reorder `func.blocks` into reverse post-order from the entry block.
/// Unreachable blocks (if any) keep their original relative order at the end.
/// Returns 1 if the order changed, 0 otherwise.
pub(crate) fn relayout_blocks_rpo(func: &mut IrFunction) -> usize {
    if func.blocks.len() < 2 {
        return 0;
    }
    let mut pos_of_label: FxHashMap<u32, usize> = FxHashMap::default();
    for (idx, block) in func.blocks.iter().enumerate() {
        pos_of_label.insert(block.label.0, idx);
    }

    // Iterative post-order DFS from the entry block. Successors are pushed in
    // natural (true, false) order so the stack explores the last successor
    // first; after the final reversal this places loop bodies right after
    // their header and exit blocks right after the loop.
    let entry = func.blocks[0].label.0;
    let mut visited: FxHashSet<u32> = FxHashSet::default();
    let mut postorder: Vec<u32> = Vec::with_capacity(func.blocks.len());
    let mut stack: Vec<(u32, bool)> = vec![(entry, false)];
    while let Some((label, processed)) = stack.pop() {
        if processed {
            postorder.push(label);
            continue;
        }
        if !visited.insert(label) {
            continue;
        }
        stack.push((label, true));
        let mut succs: Vec<u32> = Vec::new();
        if let Some(&idx) = pos_of_label.get(&label) {
            collect_successor_labels(&func.blocks[idx].terminator, &mut succs);
            // InlineAsm goto_labels are implicit control-flow edges.
            for inst in &func.blocks[idx].instructions {
                if let crate::ir::instruction::Instruction::InlineAsm { goto_labels, .. } = inst {
                    succs.extend(goto_labels.iter().map(|(_, l)| l.0));
                }
            }
        }
        for &s in &succs {
            // Non-local goto label aliases are file-unique: a nested
            // function's InlineAsm goto edge can name a block of the
            // ENCLOSING function, which is not in this function's
            // pos_of_label map.  Such an edge is not a real CFG successor
            // here (the branch happens after a full frame restore), so
            // skip it instead of panicking on the map index below.
            if pos_of_label.contains_key(&s) && !visited.contains(&s) {
                stack.push((s, false));
            }
        }
    }

    postorder.reverse();
    let mut new_order: Vec<usize> = postorder.iter().map(|l| pos_of_label[l]).collect();
    let mut placed: FxHashSet<usize> = new_order.iter().copied().collect();
    for idx in 0..func.blocks.len() {
        if placed.insert(idx) {
            new_order.push(idx);
        }
    }

    if new_order
        .iter()
        .enumerate()
        .all(|(new_pos, &old_pos)| new_pos == old_pos)
    {
        return 0;
    }
    let mut old: Vec<Option<BasicBlock>> = func.blocks.drain(..).map(Some).collect();
    func.blocks = new_order
        .into_iter()
        .map(|i| old[i].take().unwrap())
        .collect();
    1
}

/// Loop-aware block placement.
///
/// Starts from reverse post-order and makes the **minimum** deviation needed
/// to restore one property: every natural loop's body must be contiguous.
/// Blocks that are not in the loop but that RPO interleaved with it are pushed
/// out past the loop, preserving their relative order.
///
/// # Why minimal, and not a greedy hot-successor chain
///
/// The first version of this pass built a greedy chain, always extending with
/// the highest-loop-depth unplaced successor. On a search loop that produced
/// exactly the right answer (`memchr` −40%), but on straight-line-heavy code
/// where every candidate sits at the *same* depth the tie-break still walked
/// the CFG chain-first instead of topologically, reshuffling blocks for no
/// reason — the inlined SQLite varint decoder regressed 8.2%. Reordering
/// blocks is never free: it moves code across cache lines and changes which
/// branches are forward and backward.
///
/// So the rule is: if a region has no loop-contiguity problem, its RPO order
/// is left exactly as it was. The only blocks that move are the ones sitting
/// between a loop's blocks while not belonging to that loop.
///
/// # What it buys
///
/// In a search loop RPO lays the cold `return` out between the body and the
/// latch, so the body's branch to the latch is a TAKEN forward jump over it:
///
/// ```text
/// .LBB2:  cmpl %r8d, %eax ; jne .LBB4   # taken every iteration
/// .LBB3:  <return the match>            # cold
/// .LBB4:  leaq 1(%rbx), %rbx ; jmp .LBB1
/// ```
///
/// Sinking `.LBB3` makes the latch fall through, and the backend's existing
/// branch inversion (`comparison.rs` flips the condition when the true-target
/// is the next block) rewrites the branch to a NOT-taken `je .LBB4`. Same
/// instructions, one fewer taken branch per iteration.
///
/// Only the ORDER of `func.blocks` changes; terminators address blocks by
/// label, never by position, so this is semantics-preserving.
///
/// Returns 1 if the order changed, 0 otherwise.
pub(crate) fn relayout_blocks_loop_aware(func: &mut IrFunction) -> usize {
    relayout_blocks_loop_aware_impl(func, BlockLayoutStart::Existing)
}

/// RPO-start variant for size-optimized (`-Os`/`-Oz`) compilation.
///
/// The throughput pipeline starts from the function's existing block order
/// (see the comment in [`relayout_blocks_loop_aware_impl`]): that preserves
/// the fall-through topology earlier passes built, which keeps hot branches
/// not-taken — a measured ~19 % runtime win on `zlib_ng_adler32`.
///
/// That same property costs code size, and the cost is severe on 16-bit
/// real-mode boot images (`-m16 -Os`, the linux-cachymod setup code with its
/// hard 32 KiB `_end` gate): starting from RPO instead keeps mutually
/// branching blocks adjacent, which maximizes short rel8 branches. Measured
/// on the real-mode setup corpus this is worth ~570 B of `.text` — the
/// difference between passing the gate with headroom and overflowing it by
/// 2.5 KiB after the 4 KiB `.pecompat` alignment cliff. `-Os` users have
/// already chosen size over speed, so the RPO start is the right trade there.
pub(crate) fn relayout_blocks_loop_aware_rpo(func: &mut IrFunction) -> usize {
    relayout_blocks_loop_aware_impl(func, BlockLayoutStart::Rpo)
}

/// Which initial linearization [`relayout_blocks_loop_aware_impl`] compacts.
#[derive(Clone, Copy)]
enum BlockLayoutStart {
    /// Keep the function's current block order (reachable first, unreachable
    /// parked at the end) — the throughput default.
    Existing,
    /// Recompute reverse post-order from the entry — the size-optimized
    /// default (`-Os`/`-Oz`).
    Rpo,
}

fn relayout_blocks_loop_aware_impl(func: &mut IrFunction, start: BlockLayoutStart) -> usize {
    let n = func.blocks.len();
    if n < 2 {
        return 0;
    }

    // START FROM THE EXISTING ORDER, NOT FROM RPO.
    //
    // RPO is a *topological* order. It is a correct linearization and a
    // terrible layout: it discards the ordering the earlier passes
    // deliberately produced, and the backend then inverts every conditional
    // whose fall-through changed. Measured on `zlib_ng_adler32`, relayout in
    // RPO costs **19%** against not relaying out at all (55.8 vs 46.9 ms) --
    // a cost this pass has been paying since before it was loop-aware.
    //
    // The pass exists for one reason, stated in its own docstring: passes
    // append new blocks at the END of `func.blocks`, so a loop's exit block
    // can end up far from the loop and stretch live intervals across
    // unrelated code. That is a *contiguity* problem, and contiguity is all
    // that needs fixing. Everything else about the incoming order is
    // information -- keep it.
    //
    // Unreachable blocks are still parked at the end, and the loop-contiguity
    // compaction below is unchanged; only the starting point differs.
    //
    // `-Os`/`-Oz` (and therefore the `-m16` real-mode setup code) selects the
    // RPO start via the size policy; see [`relayout_blocks_loop_aware_rpo`].
    let mut order: Vec<usize> = match start {
        BlockLayoutStart::Existing => {
            let reachable = reachable_set(func);
            let mut v: Vec<usize> = (0..n).filter(|b| reachable.contains(b)).collect();
            v.extend((0..n).filter(|b| !reachable.contains(b)));
            v
        }
        BlockLayoutStart::Rpo => reverse_postorder(func),
    };

    let cfg = crate::ir::analysis::CfgAnalysis::build(func);
    let all_loops_for_depth = crate::passes::loop_analysis::merge_loops_by_header(
        crate::passes::loop_analysis::find_natural_loops(
            cfg.num_blocks,
            &cfg.preds,
            &cfg.succs,
            &cfg.idom,
        ),
    );
    // depth[b] = how many natural loops contain b. A block at depth 0 executes
    // O(1) times for the whole function; a block at depth >= 1 executes once
    // per iteration of whatever still encloses it.
    let mut depth = vec![0usize; n];
    for lp in &all_loops_for_depth {
        for &b in &lp.body {
            if b < n {
                depth[b] += 1;
            }
        }
    }

    let mut loops = crate::passes::loop_analysis::find_natural_loops(
        cfg.num_blocks,
        &cfg.preds,
        &cfg.succs,
        &cfg.idom,
    );
    if loops.is_empty() {
        return 0;
    }
    // Innermost first: compacting an inner loop cannot break an outer one,
    // because the outer body is a superset and compaction preserves relative
    // order within it. The reverse is not true.
    loops.sort_by_key(|lp| lp.body.len());

    for lp in &loops {
        // Positions, in current layout order, of this loop's blocks.
        let mut in_loop = vec![false; n];
        for &b in &lp.body {
            if b < n {
                in_loop[b] = true;
            }
        }
        let first = match order.iter().position(|&b| in_loop[b]) {
            Some(p) => p,
            None => continue,
        };
        let last = order
            .iter()
            .rposition(|&b| in_loop[b])
            .expect("first exists, so last does");
        // Already contiguous: nothing is interleaved, so nothing to sink.
        if last - first + 1 == lp.body.len() {
            continue;
        }

        // Only blocks that LEAVE the loop for good may be sunk.
        //
        // Sinking a block past the loop changes which successor of its
        // predecessor falls through, and the backend inverts the conditional
        // accordingly. That is a win exactly when the sunk block is cold, and
        // a loss when it is not -- on `zlib_ng_adler32` an earlier version of
        // this pass moved a block that re-enters the loop, flipping the hot
        // edge from fall-through to taken and costing **14.6%** (47.7 -> 55.9
        // ms), while the same transform won 40% on `memchr`.
        //
        // The discriminator has to be provable, not a guess about
        // probability. A block that is not in the loop body and whose every
        // successor is also outside the loop can be reached at most ONCE per
        // loop entry: control that arrives there never comes back. Sinking it
        // therefore cannot lengthen any path that executes per-iteration. A
        // block that re-enters the loop is on the iteration path by
        // definition and is left exactly where it is.
        //
        // `memchr`'s displaced block is a `return` -- no successors at all, so
        // trivially exit-only. adler32's is not, and is now left alone.
        let leaves_for_good = |bi: usize| -> bool {
            if in_loop[bi] {
                return false;
            }
            // AND it must be outside EVERY loop, not just this one.
            //
            // "Leaves this loop" does not imply cold. `zlib_ng_adler32` is
            // NMAX-chunked: the inner DO8 loop's exit block sits inside the
            // OUTER loop, so it runs once per outer iteration -- hot. Sinking
            // it flipped the hot edge from fall-through to taken and cost
            // 15.6% (47.2 -> 55.9 ms), and the earlier "exit-only" rule did
            // not catch it because the block genuinely never re-enters the
            // inner loop.
            //
            // Depth 0 is the provable statement: the block executes O(1) times
            // for the whole function, so no per-iteration path can get longer.
            // `memchr`'s displaced `return` is depth 0; adler32's is not.
            if depth[bi] != 0 {
                return false;
            }
            let mut succ: Vec<u32> = Vec::new();
            collect_successor_labels(&func.blocks[bi].terminator, &mut succ);
            for inst in &func.blocks[bi].instructions {
                if let crate::ir::instruction::Instruction::InlineAsm { goto_labels, .. } = inst {
                    succ.extend(goto_labels.iter().map(|(_, l)| l.0));
                }
            }
            succ.iter().all(|sl| {
                match func.blocks.iter().position(|b| b.label.0 == *sl) {
                    // An unresolvable target (a nested function's `asm goto`)
                    // is not a re-entry into this loop.
                    None => true,
                    Some(sb) => !in_loop[sb],
                }
            })
        };

        // Stable partition of the span [first, last]: loop blocks and any
        // interloper that can re-enter the loop keep their relative order and
        // stay put; only exit-only blocks are sunk past the loop.
        let span: Vec<usize> = order[first..=last].to_vec();
        let mut keep: Vec<usize> = Vec::with_capacity(span.len());
        let mut sink: Vec<usize> = Vec::new();
        for b in span {
            if !in_loop[b] && leaves_for_good(b) {
                sink.push(b);
            } else {
                keep.push(b);
            }
        }
        if sink.is_empty() {
            continue; // nothing provably cold to move
        }
        keep.extend(sink);
        order.splice(first..=last, keep);
    }

    apply_order(func, order)
}

/// Static hint, not a semantic/range fact: equality to zero of several
/// masked low bits is usually the exceptional arm of a loop diamond. Avoid
/// spending a taken branch on the nonzero arm merely because it has the same
/// loop depth. The limited mask range excludes single-bit predicates and
/// general null/integer-zero tests. Biased data can invalidate the frequency
/// estimate; never use it for deleting/speculating instructions.
fn rare_mask_zero_targets(func: &IrFunction) -> Vec<Option<u32>> {
    use crate::ir::reexports::{Instruction, IrBinOp, IrCmpOp, Operand};
    func.blocks
        .iter()
        .map(|block| {
            let Terminator::CondBranch {
                cond: Operand::Value(cond),
                true_label,
                false_label,
            } = &block.terminator
            else {
                return None;
            };
            let cmp = block
                .instructions
                .iter()
                .rev()
                .find(|i| i.dest() == Some(*cond))?;
            let Instruction::Cmp {
                op, lhs, rhs, ty, ..
            } = cmp
            else {
                return None;
            };
            if !ty.is_integer() || !matches!(op, IrCmpOp::Eq | IrCmpOp::Ne) {
                return None;
            }
            let masked = match (lhs, rhs) {
                (Operand::Value(v), Operand::Const(c)) | (Operand::Const(c), Operand::Value(v))
                    if c.to_i64() == Some(0) =>
                {
                    v
                }
                _ => return None,
            };
            let and = block
                .instructions
                .iter()
                .rev()
                .find(|i| i.dest() == Some(*masked))?;
            let Instruction::BinOp {
                op: IrBinOp::And,
                lhs,
                rhs,
                ty: mask_ty,
                ..
            } = and
            else {
                return None;
            };
            if mask_ty != ty {
                return None;
            }
            let mask = match (lhs, rhs) {
                (Operand::Value(_), Operand::Const(c)) | (Operand::Const(c), Operand::Value(_)) => {
                    c.to_i64()?
                }
                _ => return None,
            };
            if !(15..=65535).contains(&mask) || !((mask + 1) as u64).is_power_of_two() {
                return None;
            }
            Some(if *op == IrCmpOp::Eq {
                true_label.0
            } else {
                false_label.0
            })
        })
        .collect()
}

/// Propagate the hint only through single-entry straight-line arms in the
/// same innermost loop. Stop at joins, loop headers, branches and exits. An
/// edge out of a rare arm must not cancel the estimated saving on its entry.
fn masked_cold_blocks(
    func: &IrFunction,
    cfg: &crate::ir::analysis::CfgAnalysis,
    rare: &[Option<u32>],
    innermost: &[Option<usize>],
) -> Vec<bool> {
    let positions: FxHashMap<_, _> = func
        .blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.label.0, i))
        .collect();
    let mut cold = vec![false; func.blocks.len()];
    for (source, target) in rare.iter().enumerate() {
        let Some(mut target) = target.and_then(|label| positions.get(&label).copied()) else {
            continue;
        };
        let mut predecessor = source;
        loop {
            if cold[target]
                || innermost[source].is_none()
                || innermost[target] != innermost[source]
                || cfg.preds.row(target) != [predecessor as u32]
                || crate::ir::analysis::dominates_idom(&cfg.idom, target, predecessor)
            {
                break;
            }
            cold[target] = true;
            let Terminator::Branch(next) = &func.blocks[target].terminator else {
                break;
            };
            let Some(&next) = positions.get(&next.0) else {
                break;
            };
            predecessor = target;
            target = next;
        }
    }
    cold
}

/// Static-frequency greedy chain layout (profile-free block placement).
///
/// The throughput pipeline's historical start (`BlockLayoutStart::Existing`)
/// preserves the order passes happened to append blocks in; on
/// control-flow-heavy functions (rbtree insert/search, csv scanners) that
/// order scatters loop bodies across the whole function, so the backend's
/// fall-through machinery (`next_block_label`) never fires and every block
/// transition costs an explicit `jmp`. Measured on `linux_rbtree` main:
/// 108 unconditional jumps for 178 blocks, ZERO of them to the physically
/// adjacent block.
///
/// This pass builds a placement chain the way GCC/LLVM do without profiles:
/// walk from the entry, at each block place the *estimated-hottest*
/// unplaced successor next (it becomes the fall-through), and when the
/// current trace is stuck (all successors placed), start the next trace at
/// the unplaced block with the strongest claim (a placed predecessor and a
/// high static frequency). Edge estimates use loop structure plus a narrow masked-zero hint:
///
/// * an edge that stays inside a natural loop carries the iteration weight
///   (loops run many times);
/// * an edge that leaves a loop is cold;
/// * an edge that *enters* a loop from outside is hot (it leads to the
///   iterations);
/// * an in-loop zero arm of a low-bit mask with 4..16 bits is estimated rare,
///   including its single-entry straight-line continuation up to a join; this
///   is a frequency heuristic, not a value/range or uniform-data guarantee;
/// * everything else (straight-line, if/else arms) is neutral, and ties
///   keep the TRUE successor first — the same default the backend's
///   conditional emitter prefers (`pref_true`), so the two components agree
///   on which edge becomes fall-through instead of fighting over it.
///
/// Loop contiguity is a *consequence* of the weights (the in-loop successor
/// always outranks the exit), not a post-hoc patch, so live intervals of
/// loop-carried values stay compact — the property the loop-aware
/// compaction exists to protect. That compaction still runs afterwards as
/// a safety net for the one shape the chain cannot keep contiguous by
/// itself: a `break` whose block has no other successor pulls the join
/// block into the middle of the loop; the compaction sinks it (depth-0
/// exit-only, the same provable-cold rule as always).
///
/// Determinism: every choice is a total order — `(weight, block index)` —
/// so repeated compilations produce identical placement.
///
/// Kill switch: `CCC_NO_STATIC_CHAIN` (any value) restores the historical
/// `Existing`-start behavior, preserving the A/B bisection surface.
///
/// `dual_layout` selects whether a reordering is recorded for the backend's
/// dual-layout selection, which emits the function in both block orders and
/// keeps the smaller.  Without the record the chain order ships directly.
pub(crate) fn relayout_blocks_static_chain(
    func: &mut IrFunction,
    dual_layout: DualLayout,
) -> usize {
    if std::env::var("CCC_NO_STATIC_CHAIN").is_ok() {
        return relayout_blocks_loop_aware(func);
    }
    let n = func.blocks.len();
    if n < 3 {
        return relayout_blocks_loop_aware(func);
    }

    let reachable = reachable_set(func);
    // Original label positions, snapshotted BEFORE any reordering here: the
    // dual-layout selection in the backend reconstructs the pre-chain order
    // from the final permutation (labels are renumbered later in the
    // pipeline, so the permutation must be computed against the labels the
    // function had when this pass ran).
    let orig_label_pos: FxHashMap<u32, usize> = func
        .blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.label.0, i))
        .collect();
    let cfg = crate::ir::analysis::CfgAnalysis::build(func);
    let loops = crate::passes::loop_analysis::merge_loops_by_header(
        crate::passes::loop_analysis::find_natural_loops(
            cfg.num_blocks,
            &cfg.preds,
            &cfg.succs,
            &cfg.idom,
        ),
    );
    // Static nesting depth per block and the innermost loop containing it.
    let mut depth = vec![0u32; n];
    for lp in &loops {
        for &b in &lp.body {
            if b < n {
                depth[b] += 1;
            }
        }
    }
    let mut innermost: Vec<Option<usize>> = vec![None; n];
    for (li, lp) in loops.iter().enumerate() {
        for &b in &lp.body {
            if b >= n {
                continue;
            }
            match innermost[b] {
                None => innermost[b] = Some(li),
                Some(prev) => {
                    if loops[li].body.len() < loops[prev].body.len() {
                        innermost[b] = Some(li);
                    }
                }
            }
        }
    }

    // Successor indices, deduplicated: the terminator's edges, which a layout
    // can turn into falling through, then the labels of an asm goto, which it
    // cannot (`successors_terminator_first`).
    let (succs, named_by_terminator) = successors_terminator_first(func, &orig_label_pos);
    let out_of_line = reached_only_through_asm_goto_labels(&succs, &named_by_terminator);

    // Edge weight: which successor of `s` deserves the fall-through slot.
    let rare_zero = rare_mask_zero_targets(func);
    let masked_cold = masked_cold_blocks(func, &cfg, &rare_zero, &innermost);
    let weight = |s: usize, t: usize| -> u32 {
        if masked_cold[s] || out_of_line[s] {
            return 1;
        }
        if let Some(li) = innermost[s] {
            if loops[li].body.contains(&t) {
                if rare_zero[s] == Some(func.blocks[t].label.0) {
                    return 1;
                }
                if let Terminator::Switch { default, .. } = &func.blocks[s].terminator
                    && func.blocks[t].label == *default
                    && func.blocks[t].instructions.len() <= 8
                    && !matches!(
                        func.blocks[t].terminator,
                        Terminator::Return(_) | Terminator::Unreachable | Terminator::Trap
                    )
                    && succs[t].contains(&loops[li].header)
                {
                    return 10; // switch default loop latch: keep hot continuation adjacent
                }
                9 // stays inside the loop: the iteration path
            } else if depth[t] > depth[s] {
                8 // enters a deeper nest (cannot be an exit of `s`'s loop)
            } else {
                1 // leaves the loop: executes at most once per entry
            }
        } else if depth[t] > depth[s] {
            8 // entering a loop from outside: leads to the iterations
        } else if named_by_terminator[s] == 1 {
            5 // straight-line edge: the only way forward by falling through
        } else {
            4 // plain if/else arm: neutral, tie-break keeps TRUE first
        }
    };
    // Static frequency estimate for trace-head choice: nesting dominates.
    let freq = |b: usize| -> u64 {
        if masked_cold[b] {
            1
        } else {
            block_frequency(depth[b], out_of_line[b])
        }
    };

    let mut is_placed = vec![false; n];
    let mut placed_pred = vec![0usize; n]; // placed predecessors of each block
    // Position of the most recently placed predecessor (LIFO recency for
    // the trace-head choice): continuing the region that just closed — a
    // loop-exit continuation — beats an older frontier block at equal
    // frequency (measured shape: a loop's exit block vs the function's
    // early-exit arm both sit at depth 0; recency puts the exit right
    // after the loop, where the latch's fall-through lands).
    let mut last_pred_pos = vec![0usize; n];
    let mut placed: Vec<usize> = Vec::with_capacity(n);
    // Trace-head priority: frontier blocks (a placed predecessor keeps the
    // chain geodesic) first, then nesting depth, then LIFO recency of the
    // newest placed predecessor, then original position -- all static, all
    // total (the `Reverse(b)` component makes every key distinct).
    type HeadKey = (bool, u64, usize, std::cmp::Reverse<usize>);
    let head_key = |b: usize, placed_pred: &[usize], last_pred_pos: &[usize]| -> HeadKey {
        (
            placed_pred[b] > 0,
            freq(b),
            last_pred_pos[b],
            std::cmp::Reverse(b),
        )
    };
    // Max-heap of trace-head candidates with lazy invalidation.  A block's
    // key only ever grows (`placed_pred` and `last_pred_pos` are raised by
    // placements, `freq` is fixed), and every change pushes the new key, so
    // the largest entry that is unplaced and still current IS the maximum
    // over all unplaced reachable blocks -- the exact answer the former
    // linear rescan per trace end gave, at O(log n) instead of O(n) (the
    // rescan made this pass quadratic on long branch chains:
    // gcc.c-torture/compile 20001226-1).
    let mut heads: std::collections::BinaryHeap<HeadKey> = (0..n)
        .filter(|b| reachable.contains(b))
        .map(|b| head_key(b, &placed_pred, &last_pred_pos))
        .collect();
    let place = |b: usize,
                 is_placed: &mut Vec<bool>,
                 placed_pred: &mut Vec<usize>,
                 last_pred_pos: &mut Vec<usize>,
                 placed: &mut Vec<usize>,
                 heads: &mut std::collections::BinaryHeap<HeadKey>| {
        let pos = placed.len();
        is_placed[b] = true;
        placed.push(b);
        for &t in &succs[b] {
            placed_pred[t] += 1;
            last_pred_pos[t] = pos;
            if !is_placed[t] && reachable.contains(&t) {
                heads.push(head_key(t, placed_pred, last_pred_pos));
            }
        }
    };

    let entry = 0usize;
    debug_assert!(reachable.contains(&entry));
    place(
        entry,
        &mut is_placed,
        &mut placed_pred,
        &mut last_pred_pos,
        &mut placed,
        &mut heads,
    );
    let reachable_count = reachable.iter().filter(|b| **b < n).count();
    let mut cur = entry;
    while placed.len() < reachable_count {
        // The hottest unplaced successor; of two equally hot ones the one the
        // terminator names, because only that edge is saved a jump by lying
        // next; then the earlier block.
        let best = succs[cur]
            .iter()
            .enumerate()
            .filter(|&(_, &t)| !is_placed[t])
            .max_by_key(|&(i, &t)| {
                (
                    weight(cur, t),
                    i < named_by_terminator[cur],
                    std::cmp::Reverse(t),
                )
            })
            .map(|(_, &t)| t);
        let next = if let Some(best) = best {
            best
        } else {
            // Trace head (see `head_key`): discard placed blocks and keys
            // superseded by a later push.
            loop {
                let key = heads
                    .pop()
                    .expect("reachable_count guards non-empty candidate set");
                let b = key.3.0;
                if !is_placed[b] && key == head_key(b, &placed_pred, &last_pred_pos) {
                    break b;
                }
            }
        };
        place(
            next,
            &mut is_placed,
            &mut placed_pred,
            &mut last_pred_pos,
            &mut placed,
            &mut heads,
        );
        cur = next;
    }

    // LAZINESS GATE (measured, not folkloric): the incoming block order is
    // itself information — passes such as if-conversion, unrolling and
    // loop-inversion append blocks in an order that already reflects their
    // intended fall-throughs, and the register allocator's intervals are
    // linearized over whatever order survives here. Replacing a good order
    // with an equally-good-but-different one buys zero branches and
    // re-rolls the allocator's dice (measured: `sqlite_varint` main +12
    // instructions, `zlib_ng_adler32` +7 — both from slot round-trips the
    // old order did not have, with the SAME branch count). So the chain is
    // applied only when it strictly reduces the weighted count of
    // non-adjacent successor edges — the same structural frequency
    // estimates the chain itself uses, evaluated on both orders with one
    // metric. Cost(weight) per edge: the edge's estimate when its target
    // is not the physically next block (an explicit taken branch);
    // fall-through/adjacent edges cost nothing.
    let position_of: Vec<usize> = {
        let mut pos = vec![0usize; n];
        for (i, &b) in placed.iter().enumerate() {
            pos[b] = i;
        }
        pos
    };
    // Only a terminator's edges are priced: the jump to an asm goto's label
    // is taken from inside the template in either order.
    let chain_cost = {
        let mut cost: u64 = 0;
        for (i, &s) in placed.iter().enumerate() {
            for &t in &succs[s][..named_by_terminator[s]] {
                if position_of[t] != i + 1 {
                    cost += weight(s, t) as u64;
                }
            }
        }
        cost
    };
    let current_cost = {
        // Current order = identity over block indices: successor `t` is
        // adjacent to block `i` exactly when `t == i + 1`.
        let mut cost: u64 = 0;
        for s in 0..n {
            for &t in &succs[s][..named_by_terminator[s]] {
                if t != s + 1 {
                    cost += weight(s, t) as u64;
                }
            }
        }
        cost
    };
    if std::env::var("CCC_DEBUG_CHAIN").is_ok() {
        lccc::cli::stderr_line(format_args!(
            "[CHAIN] {}: blocks={} current_cost={} chain_cost={} gain={}",
            func.name,
            n,
            current_cost,
            chain_cost,
            current_cost.saturating_sub(chain_cost)
        ));
        lccc::cli::stderr_line(format_args!(
            "[CHAIN-ORDER] {}",
            placed
                .iter()
                .map(|b| b.to_string())
                .collect::<Vec<_>>()
                .join(",")
        ));
        let succ_dump: Vec<String> = (0..n)
            .map(|b| {
                format!(
                    "{}:{}",
                    b,
                    succs[b]
                        .iter()
                        .map(|x| x.to_string())
                        .collect::<Vec<_>>()
                        .join("/")
                )
            })
            .collect();
        lccc::cli::stderr_line(format_args!("[CHAIN-SUCCS] {}", succ_dump.join(" ")));
    }
    // Minimum improvement for the chain to fire. Below 4 weighted units the
    // reorder buys no meaningful branch saving — it is a pure register-
    // allocator dice re-roll (measured: `sqlite_varint` main, gain 1, static
    // +12 instructions and slot round-trips inside the hot loop, dynamic
    // icount loss; two gain-0 functions similarly). Above it the branch win
    // is real and the allocator outcome is small-stakes noise in both
    // directions (measured winners down to gain 1: matmul -7; losers up to
    // gain 19: zstd +1 — the static metric does not predict the re-roll,
    // so the gate only refuses to pay risk for nothing). `zlib_ng_adler32`
    // at gain 28 won 1.5% dynamic retired instructions under the
    // deterministic QEMU icount A/B despite +7 static.
    let gain = current_cost.saturating_sub(chain_cost);
    if gain < 4 {
        return relayout_blocks_loop_aware_impl(func, BlockLayoutStart::Existing);
    }

    // Park unreachable blocks at the end (original relative order).
    for b in 0..n {
        if !is_placed[b] {
            placed.push(b);
        }
    }

    let moved = apply_order(func, placed);
    // Safety net: sink provably-cold blocks that a single-successor `break`
    // pulled into a loop span (no-op when the chain kept loops contiguous).
    let compacted = relayout_blocks_loop_aware_impl(func, BlockLayoutStart::Existing);
    // Dual-layout selection record: the PRE-CHAIN order is preserved for the
    // backend, which emits the function with both orders and keeps the one
    // with fewer instructions (see `emit_functions_and_sections`). The
    // register allocator's response to a reorder is not predictable from
    // static structure — measured, the same branch-quality reorder won
    // -42 instructions on `linux_rbtree` and lost +38 on `strlen_bench` —
    // so the keep/revert decision is made by measuring both compilations.
    // The recorded permutation maps FINAL positions to ORIGINAL positions
    // (computed after the compaction so it matches the emitted order).
    let final_perm: Vec<usize> = func
        .blocks
        .iter()
        .map(|b| {
            orig_label_pos
                .get(&b.label.0)
                .copied()
                .unwrap_or(usize::MAX)
        })
        .collect();
    let identity: Vec<usize> = (0..n).collect();
    if dual_layout == DualLayout::Explore && final_perm != identity {
        record_chain_candidate(&func.name, final_perm);
    }
    moved + compacted
}

/// Whether the static chain layout offers its reordering to the backend's
/// dual-layout selection (see [`relayout_blocks_static_chain`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DualLayout {
    /// Record the permutation: the backend emits both orders, runs the
    /// peephole over each and keeps the one with fewer instructions.
    Explore,
    /// Ship the chain order without the two exploratory emissions.
    ChainOnly,
}

// ── Dual-layout selection side channel ─────────────────────────────────────
//
// The backend consumes this after codegen-level block order is final:
// `final_perm[j]` = the ORIGINAL position of the block that ended up at
// position `j`. Keyed by function name (stable across the label renumber
// that runs between this pass and codegen). Same LazyLock+Mutex shape as
// the pgo hint maps: codegen is single-threaded and per-TU sequential.
static CHAIN_CANDIDATES: std::sync::LazyLock<std::sync::Mutex<FxHashMap<String, Vec<usize>>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(FxHashMap::default()));

/// Record the chain permutation for one function (called by the layout pass
/// when the chain fired and the laziness gate accepted it).
pub(crate) fn record_chain_candidate(name: &str, final_perm: Vec<usize>) {
    CHAIN_CANDIDATES
        .lock()
        .unwrap()
        .insert(name.to_string(), final_perm);
}

/// Take (and remove) the chain permutation for one function (called by the
/// backend's function-emission loop).
pub(crate) fn take_chain_candidate(name: &str) -> Option<Vec<usize>> {
    CHAIN_CANDIDATES.lock().unwrap().remove(name)
}

/// Drop all records (called at the start of each module's emission so a
/// previous translation unit can never leak into this one).
pub(crate) fn clear_chain_candidates() {
    CHAIN_CANDIDATES.lock().unwrap().clear();
}

/// Count stack-frame memory operands in an emitted-text region: the spill
/// proxy for the dual-layout selection.
///
/// Static size is a bad proxy for what a layout costs.  `linux_rbtree`'s chain
/// order is eleven instructions LONGER and 13 % faster (16.65 vs 19.07 ms),
/// while `zstd_count`'s is one instruction longer and 9 % slower
/// (14.28 vs 13.08 ms) because the moved block pushes a loop counter into a
/// slot that is reloaded every iteration.  What separates them is spill
/// traffic, not size, and this counts it directly: a memory operand relative
/// to the frame or stack pointer is a value that a register could have held.
///
/// Per-architecture spellings: x86-64/i686 `%rsp`/`%esp`/`%rbp`/`%ebp`,
/// AArch64 `[sp,`/`[x29,`, RISC-V `(sp)`/`(s0)`.  A false positive can only
/// make the selection more conservative (keep the pre-chain order), never
/// change what the code computes.
pub(crate) fn count_stack_operands(region: &str) -> usize {
    region
        .lines()
        .filter(|l| is_instruction_line(l))
        .filter(|l| mentions_frame_register(l))
        .count()
}

/// Whether one instruction line reads or writes memory through the frame
/// register.
///
/// Per-architecture spellings.  x86-64/i686 bracket the frame register with
/// parentheses and put the displacement in front (`-8(%rbp)`, `16(%esp)`), so
/// the `(` anchors the match.  RISC-V always writes the trailing parentheses
/// with an immediate (`0(sp)`, `24(sp)`); a bare `(sp)` is not a legal operand
/// spelling, so the RISC-V patterns have no false-positive surface.  AArch64 is
/// the one ISA whose frame syntax is neither: it is `[base, #imm]`, and the
/// immediate is *omitted* for a zero offset and for the writeback forms --
/// `ldp x29, x30, [sp], #48` (post-index) and `stp x29, x30, [sp, #-48]!`
/// (pre-index).  Matching only the comma spelling therefore scored every
/// zero-offset and post-index access as free: measured on `spill2.c`, `ldp x29,
/// x30, [sp], #48` is a frame access that counted 0.  The `[`-anchored prefix
/// covers all three AArch64 forms with one pattern.  `[x29` is matched on its
/// own account because `ldp x29, x30, [sp, #16]` shows the frame-pointer
/// register read from the stack, not merely used as a base.
///
/// The match is anchored on the *whole* register name: the characters after the
/// prefix must close it (`)`/`]`) or start the next operand part (`,`).  A bare
/// prefix test would also accept `(%rbp2)` -- no such register is emitted today,
/// but the precise form is what keeps the two directions of error separable.
///
/// A false positive is harmless by construction: this count only feeds the
/// keep/revert veto, where a higher count on the chain side can only make the
/// selection *more* conservative (keep the pre-chain order).  A false negative
/// is the direction that must not happen, because it licenses a layout the
/// spill evidence does not support -- which is exactly why the zero-offset and
/// writeback forms are matched rather than only the indexed ones.
fn mentions_frame_register(line: &str) -> bool {
    // Base-register prefixes, and the characters that legitimately follow a
    // complete register name in that ISA's addressing syntax.
    const BASED: [(&str, [char; 2]); 6] = [
        ("(%rsp", [')', ',']),
        ("(%rbp", [')', ',']),
        ("(%esp", [')', ',']),
        ("(%ebp", [')', ',']),
        // AArch64: `[sp]`, `[sp, #16]`, `[sp], #48`, `[x29]`, `[x29, #-8]!`.
        ("[sp", [']', ',']),
        ("[x29", [']', ',']),
    ];
    // RISC-V's addressing syntax always closes the parentheses around the base
    // register, so these two are complete spellings on their own.
    const EXACT: [&str; 2] = ["(sp)", "(s0)"];
    EXACT.iter().any(|p| line.contains(p))
        || BASED.iter().any(|(prefix, follow)| {
            line.match_indices(prefix).any(|(at, _)| {
                line[at + prefix.len()..]
                    .chars()
                    .next()
                    .is_some_and(|c| follow.contains(&c))
            })
        })
}

/// Extra cold-arm/prologue slots are not extra per-iteration spill traffic.
/// For functions with a modeled masked-zero arm, count only stack operands in
/// non-rare loop blocks. None keeps the historical veto for every other shape
/// or an emitted label that cannot be mapped back to this IR. This is still
/// a static frequency estimate, not a dynamic profile or no-spill guarantee.
pub(crate) fn masked_layout_hot_stack_operands(region: &str, func: &IrFunction) -> Option<usize> {
    if func.blocks.is_empty() {
        return None;
    }
    let rare = rare_mask_zero_targets(func);
    if rare.iter().all(Option::is_none) {
        return None;
    }
    let cfg = crate::ir::analysis::CfgAnalysis::build(func);
    let loops = crate::passes::loop_analysis::merge_loops_by_header(
        crate::passes::loop_analysis::find_natural_loops(
            cfg.num_blocks,
            &cfg.preds,
            &cfg.succs,
            &cfg.idom,
        ),
    );
    let mut innermost: Vec<Option<usize>> = vec![None; func.blocks.len()];
    for (li, lp) in loops.iter().enumerate() {
        for &b in &lp.body {
            if innermost[b].is_none_or(|prev| lp.body.len() < loops[prev].body.len()) {
                innermost[b] = Some(li);
            }
        }
    }
    let cold = masked_cold_blocks(func, &cfg, &rare, &innermost);
    if !cold.iter().any(|&b| b) {
        return None;
    }
    let hot: FxHashMap<_, _> = func
        .blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.label.0, innermost[i].is_some() && !cold[i]))
        .collect();
    let mut current_hot = hot[&func.blocks[0].label.0];
    let mut count = 0;
    let mut saw_hot_label = false;
    for line in region.lines() {
        let text = line.trim();
        if let Some(label) = text.strip_prefix(".LBB").and_then(|t| t.strip_suffix(':')) {
            let label = label.parse::<u32>().ok()?;
            current_hot = *hot.get(&label)?;
            saw_hot_label |= current_hot;
        }
        if current_hot {
            count += count_stack_operands(line);
        }
    }
    saw_hot_label.then_some(count)
}

/// A line is an instruction when it is non-empty, is not a directive (leading
/// `.`), not a comment (`#` or `//`), and not a label (trailing `:`).
///
/// The single definition both halves of the dual-layout metric use -- the line
/// count and the stack-operand count.  `.cfi_*` rows need no separate test:
/// they are directives and start with `.`, so the directive rule already
/// excludes them (and the `//` form exists because comment syntax the backend
/// writes into text must never be priced as code).
fn is_instruction_line(line: &str) -> bool {
    let t = line.trim();
    !t.is_empty()
        && !t.starts_with('.')
        && !t.starts_with('#')
        && !t.starts_with("//")
        && !t.ends_with(':')
}

/// Loop nesting depth of every block: one level per natural loop a block is
/// in. Shared by every consumer of the layout's frequency estimate so the block
/// chain builder and the block-order search cannot disagree about which block is
/// hot -- two copies of this walk would be two chances to drift.
///
/// Entries past `func.blocks.len()` are `0`: a natural loop body can name a
/// block id the function no longer has after dead-block elimination, and
/// indexing the result with such an id must not panic.
pub(crate) fn layout_loop_depths(func: &IrFunction) -> Vec<u32> {
    let n = func.blocks.len();
    let cfg = crate::ir::analysis::CfgAnalysis::build(func);
    let loops = crate::passes::loop_analysis::merge_loops_by_header(
        crate::passes::loop_analysis::find_natural_loops(
            cfg.num_blocks,
            &cfg.preds,
            &cfg.succs,
            &cfg.idom,
        ),
    );
    let mut depth = vec![0u32; n];
    for lp in &loops {
        for &b in &lp.body {
            if b < n {
                depth[b] += 1;
            }
        }
    }
    depth
}

/// How often a block at loop nesting `depth` runs, as the layout estimates it:
/// ten times per level, and a decade less for a block only an asm goto's
/// label leads to (`reached_only_through_asm_goto_labels`) -- never, in a
/// function without loops, for what this estimate is used for.
fn block_frequency(depth: u32, out_of_line: bool) -> u64 {
    let frequency = 10u64.saturating_pow(depth.min(9));
    if out_of_line {
        frequency / 10
    } else {
        frequency
    }
}

/// [`block_frequency`]'s estimate for a block that is not out of line: the
/// value the block-order search weights with.
pub(crate) fn layout_block_frequency(depth: u32) -> u64 {
    block_frequency(depth, false)
}

/// Static cost of the block transitions a LAYOUT leaves without a
/// fall-through.
///
/// The dual-layout selection compares the chain order against the pre-chain
/// order by counting emitted instruction lines, which is blind to the one
/// thing block placement controls: a terminator whose target is the
/// physically next block emits no branch at all, and a `CondBranch` whose
/// preferred edge is next emits a NOT-taken `jcc` the front end runs straight
/// through.  Every other transition is a fetch redirect on every execution of
/// that block.
///
/// The unit is one instruction slot weighted by a static execution estimate:
/// the chain builder's own `10^depth` model and its own edge weights, so the
/// selection metric and the construction heuristic cannot disagree about
/// which edge is hot.  A cold error path's `jmp` is therefore worth ~nothing
/// and a loop-body transition is worth 10-1000 — the same proportions that
/// make the chain builder's cost function meaningful.
///
/// Layout is a CFG-independent permutation, so the loop depths computed here
/// are identical for every order of the same blocks: the metric prices only
/// the *order*, never the code.
pub(crate) fn layout_branch_cost(func: &IrFunction) -> u64 {
    let n = func.blocks.len();
    if n == 0 {
        return 0;
    }
    let cfg = crate::ir::analysis::CfgAnalysis::build(func);
    let loops = crate::passes::loop_analysis::merge_loops_by_header(
        crate::passes::loop_analysis::find_natural_loops(
            cfg.num_blocks,
            &cfg.preds,
            &cfg.succs,
            &cfg.idom,
        ),
    );
    let mut depth = vec![0u32; n];
    let mut innermost: Vec<Option<usize>> = vec![None; n];
    for (li, lp) in loops.iter().enumerate() {
        for &b in &lp.body {
            if b >= n {
                continue;
            }
            depth[b] += 1;
            match innermost[b] {
                None => innermost[b] = Some(li),
                Some(prev) => {
                    if lp.body.len() < loops[prev].body.len() {
                        innermost[b] = Some(li);
                    }
                }
            }
        }
    }
    let pos_of: FxHashMap<u32, usize> = func
        .blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.label.0, i))
        .collect();
    let (succs, named_by_terminator) = successors_terminator_first(func, &pos_of);
    let out_of_line = reached_only_through_asm_goto_labels(&succs, &named_by_terminator);
    // The chain builder's structural edge weights, mirrored: 9 stays inside
    // the loop, 8 enters a deeper nest, 5 the single successor of a
    // straight-line block, 4 a branch in straight-line code, 1 leaves a loop.
    // Masked-zero arms and their single-entry continuations carry weight 1,
    // and so do blocks only an asm goto's label leads to.
    let rare_zero = rare_mask_zero_targets(func);
    let masked_cold = masked_cold_blocks(func, &cfg, &rare_zero, &innermost);
    let weight = |s: usize, t: usize| -> u32 {
        if masked_cold[s] || out_of_line[s] {
            return 1;
        }
        if let Some(li) = innermost[s] {
            if loops[li].body.contains(&t) {
                if rare_zero[s] == Some(func.blocks[t].label.0) {
                    return 1;
                }
                9
            } else if depth[t] > depth[s] {
                8
            } else {
                1
            }
        } else if depth[t] > depth[s] {
            8
        } else if named_by_terminator[s] == 1 {
            5
        } else {
            4
        }
    };
    let mut cost = 0u64;
    for pos in 0..n {
        // Nothing to place: a return ends the block and a jump table's cost is
        // decided by the table, not by which case happens to be last.
        if matches!(
            func.blocks[pos].terminator,
            Terminator::Return(_)
                | Terminator::Unreachable
                | Terminator::Trap
                | Terminator::Switch { .. }
        ) {
            continue;
        }
        let best = succs[pos][..named_by_terminator[pos]]
            .iter()
            .map(|&t| (weight(pos, t), t))
            .max_by_key(|&(w, t)| (w, std::cmp::Reverse(t)));
        let Some((_, t)) = best else { continue };
        let falls_through =
            func.blocks.get(pos + 1).map(|b| b.label.0) == Some(func.blocks[t].label.0);
        if !falls_through {
            let frequency = if masked_cold[pos] {
                1
            } else {
                block_frequency(depth[pos], out_of_line[pos])
            };
            cost = cost.saturating_add(frequency);
        }
    }
    cost
}

/// Count instruction lines in an emitted-text region: the arch-neutral metric
/// for the dual-layout selection.
///
/// One definition of "instruction", shared with [`count_stack_operands`]: two
/// copies of this rule is how the two halves of one metric drift apart.  (The
/// rule used to mention `cfi_` a second time without the leading dot -- dead
/// text, since every line carrying `cfi_` begins with `.` and the directive
/// test below rejects it first.)
pub(crate) fn count_instruction_lines(region: &str) -> usize {
    region.lines().filter(|l| is_instruction_line(l)).count()
}

/// Every block's successors by position, and how many of them its terminator
/// names: those come first, the labels of an asm goto that the terminator
/// does not name as well behind them.
///
/// The two kinds differ in the one thing a layout decides.  A terminator's
/// edge costs no jump when its target is the block laid out next.  The jump
/// to an asm goto's label is part of the template (`jnz %l[out]`, a static
/// key's five-byte `nop` that is patched into a `jmp`, an exception table
/// entry): it is there wherever the label's block lies, and the block ahead
/// of it can never fall into it from the asm.
fn successors_terminator_first(
    func: &IrFunction,
    pos_of_label: &FxHashMap<u32, usize>,
) -> (Vec<Vec<usize>>, Vec<usize>) {
    let n = func.blocks.len();
    let mut named_by_terminator = vec![0usize; n];
    let mut labels: Vec<u32> = Vec::new();
    // `named_by_terminator[b]` is the number of distinct edges the
    // TERMINATOR names; asm-goto labels add edges of their own after it.
    // Counting the terminator's labels first and taking `add`'s "was this a
    // new edge" answer gives exactly the old value (the edge count at the
    // moment the terminator's labels ran out, deduplicated), in O(1) per
    // edge; the old loop read `succs[b].len()` at that same moment but
    // deduplicated with `Vec::contains`, which is quadratic in the degree.
    let succs = crate::common::succ_set::build_edges(n, pos_of_label, |b, add| {
        let block = &func.blocks[b];
        labels.clear();
        collect_successor_labels(&block.terminator, &mut labels);
        let terminator_labels = labels.len();
        labels.extend(crate::ir::analysis::asm_goto_successors(block).map(|l| l.0));
        let mut counted = 0usize;
        for (i, l) in labels.iter().enumerate() {
            if i == terminator_labels {
                named_by_terminator[b] = counted;
            }
            if add(*l) {
                counted += 1;
            }
        }
        // Runs when there are no asm-goto labels at all, and harmlessly
        // again (`counted` is final) when the cut above already fired.
        if labels.len() == terminator_labels {
            named_by_terminator[b] = counted;
        }
    });
    (succs, named_by_terminator)
}

/// The blocks every way into which passes an asm goto's label: reachable from
/// the entry, but not along terminators alone.
///
/// Such a block is out of line by construction -- control gets there by a
/// jump inside a template and no other way -- and the kernel's two users of
/// asm goto build on exactly that.  A static key (`asm/jump_label.h`) lays
/// the likely side out behind the asm, where execution falls through a `nop`,
/// and names the unlikely side by the label; `unsafe_get_user()` and friends
/// name the fault path.  GCC 16.2 and Clang 23.1.5 put both behind the
/// function's return.  The layout estimates them one decade colder than
/// their loop depth says, and their own jumps as cold as a loop exit.
fn reached_only_through_asm_goto_labels(
    succs: &[Vec<usize>],
    named_by_terminator: &[usize],
) -> Vec<bool> {
    let n = succs.len();
    if n == 0 || (0..n).all(|b| named_by_terminator[b] == succs[b].len()) {
        return vec![false; n];
    }
    let reach = |through_labels: bool| -> Vec<bool> {
        let mut seen = vec![false; n];
        let mut stack = vec![0usize];
        seen[0] = true;
        while let Some(b) = stack.pop() {
            let edges = if through_labels {
                &succs[b][..]
            } else {
                &succs[b][..named_by_terminator[b]]
            };
            for &t in edges {
                if !std::mem::replace(&mut seen[t], true) {
                    stack.push(t);
                }
            }
        }
        seen
    };
    let (reachable, in_line) = (reach(true), reach(false));
    (0..n).map(|b| reachable[b] && !in_line[b]).collect()
}

/// Collect the target label IDs of a terminator.
fn collect_successor_labels(term: &Terminator, out: &mut Vec<u32>) {
    match term {
        Terminator::Branch(l) => out.push(l.0),
        Terminator::CondBranch {
            true_label,
            false_label,
            ..
        } => {
            out.push(true_label.0);
            out.push(false_label.0);
        }
        Terminator::IndirectBranch {
            possible_targets, ..
        } => {
            out.extend(possible_targets.iter().map(|l| l.0));
        }
        Terminator::Switch { cases, default, .. } => {
            out.extend(cases.iter().map(|(_, l)| l.0));
            out.push(default.0);
        }
        Terminator::Return(_) | Terminator::Unreachable | Terminator::Trap => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::types::IrType;
    use crate::ir::instruction::BlockId;
    use crate::ir::reexports::{IrConst, Operand, Value};

    fn masked_diamond(mask: i64, predicate: crate::ir::reexports::IrCmpOp) -> IrFunction {
        use crate::ir::reexports::{Instruction, IrBinOp};
        let mut body = blk(
            2,
            Terminator::CondBranch {
                cond: Operand::Value(Value(2)),
                true_label: BlockId(4),
                false_label: BlockId(3),
            },
        );
        body.instructions = vec![
            Instruction::BinOp {
                dest: Value(1),
                op: IrBinOp::And,
                lhs: Operand::Value(Value(0)),
                rhs: Operand::Const(IrConst::I64(mask)),
                ty: IrType::U64,
            },
            Instruction::Cmp {
                dest: Value(2),
                op: predicate,
                lhs: Operand::Value(Value(1)),
                rhs: Operand::Const(IrConst::I64(0)),
                ty: IrType::U64,
            },
        ];
        func_of(vec![
            blk(0, br(1)),
            blk(1, cond(2, 6)),
            body,
            blk(3, br(5)),
            blk(4, br(5)),
            blk(5, cond(2, 6)),
            blk(6, ret()),
        ])
    }

    #[test]
    fn masked_zero_hint_is_narrow_and_understands_both_polarities() {
        use crate::ir::reexports::IrCmpOp;
        for (op, target) in [(IrCmpOp::Eq, 4), (IrCmpOp::Ne, 3)] {
            for mask in [15, 255, 65535] {
                assert_eq!(
                    rare_mask_zero_targets(&masked_diamond(mask, op))[2],
                    Some(target)
                );
            }
        }
        for mask in [-1, 0, 1, 3, 7, 16, 240, 65536] {
            assert_eq!(
                rare_mask_zero_targets(&masked_diamond(mask, IrCmpOp::Eq))[2],
                None
            );
        }
        assert_eq!(
            rare_mask_zero_targets(&masked_diamond(255, IrCmpOp::Ult))[2],
            None
        );
    }

    #[test]
    fn masked_zero_frequency_stops_at_the_join_and_does_not_predict_outside_loops() {
        let f = masked_diamond(255, crate::ir::reexports::IrCmpOp::Eq);
        let cfg = crate::ir::analysis::CfgAnalysis::build(&f);
        let rare = rare_mask_zero_targets(&f);
        let frames = vec![None, None, Some(0), Some(0), Some(0), Some(0), None];
        assert_eq!(
            masked_cold_blocks(&f, &cfg, &rare, &frames),
            vec![false, false, false, false, true, false, false]
        );
        assert!(
            masked_cold_blocks(&f, &cfg, &rare, &vec![None; f.blocks.len()])
                .iter()
                .all(|c| !c)
        );
        let mut alternative = f.clone();
        alternative.blocks[0].terminator = cond(1, 4);
        let multiple_entries = crate::ir::analysis::CfgAnalysis::build(&alternative);
        assert!(
            masked_cold_blocks(&alternative, &multiple_entries, &rare, &frames)
                .iter()
                .all(|c| !c)
        );
    }

    #[test]
    fn masked_zero_hint_does_not_mark_a_function_entry_self_loop_cold() {
        let mut f = masked_diamond(255, crate::ir::reexports::IrCmpOp::Eq);
        let mut entry = f.blocks.remove(2);
        entry.terminator = Terminator::CondBranch {
            cond: Operand::Value(Value(2)),
            true_label: entry.label,
            false_label: BlockId(6),
        };
        f.blocks = vec![entry, blk(6, ret())];
        let cfg = crate::ir::analysis::CfgAnalysis::build(&f);
        assert_eq!(
            masked_cold_blocks(&f, &cfg, &rare_mask_zero_targets(&f), &[Some(0), None]),
            vec![false, false]
        );
    }

    #[test]
    fn masked_layout_stack_metric_counts_hot_traffic_and_fails_closed_on_labels() {
        let f = masked_diamond(255, crate::ir::reexports::IrCmpOp::Eq);
        let text = "    movq %rax, 8(%rsp)\n.LBB2:\n    addq 16(%rsp), %rax\n.LBB4:\n    movq 24(%rsp), %rcx\n.LBB5:\n    movq 32(%rsp), %rdx\n.LBB6:\n    xorq 40(%rsp), %rdx\n";
        assert_eq!(masked_layout_hot_stack_operands(text, &f), Some(2));
        assert_eq!(
            masked_layout_hot_stack_operands(".LBB999:\n    movq (%rsp), %rax\n", &f),
            None
        );
        assert_eq!(
            masked_layout_hot_stack_operands(
                text,
                &masked_diamond(7, crate::ir::reexports::IrCmpOp::Eq)
            ),
            None
        );
    }

    #[test]
    fn masked_zero_loop_diamond_places_the_join_before_the_rare_arm() {
        let mut f = masked_diamond(255, crate::ir::reexports::IrCmpOp::Eq);
        let before_cost = layout_branch_cost(&f);
        let edges: std::collections::BTreeMap<_, _> = f
            .blocks
            .iter()
            .map(|b| (b.label.0, format!("{:?}", b.terminator)))
            .collect();
        let before: std::collections::BTreeSet<_> = f.blocks.iter().map(|b| b.label.0).collect();
        assert!(relayout_blocks_static_chain(&mut f, DualLayout::ChainOnly) > 0);
        let pos = |label| f.blocks.iter().position(|b| b.label.0 == label).unwrap();
        assert!(pos(5) < pos(4), "join should precede rare work");
        assert!(layout_branch_cost(&f) < before_cost);
        assert_eq!(
            edges,
            f.blocks
                .iter()
                .map(|b| (b.label.0, format!("{:?}", b.terminator)))
                .collect()
        );
        assert_eq!(before, f.blocks.iter().map(|b| b.label.0).collect());
    }

    fn blk(label: u32, term: Terminator) -> BasicBlock {
        BasicBlock {
            label: BlockId(label),
            instructions: Vec::new(),
            terminator: term,
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        }
    }

    fn br(t: u32) -> Terminator {
        Terminator::Branch(BlockId(t))
    }

    fn cond(t: u32, f: u32) -> Terminator {
        Terminator::CondBranch {
            cond: Operand::Value(Value(99)),
            true_label: BlockId(t),
            false_label: BlockId(f),
        }
    }

    fn ret() -> Terminator {
        Terminator::Return(Some(Operand::Const(IrConst::I32(0))))
    }

    fn func_of(blocks: Vec<BasicBlock>) -> IrFunction {
        let mut f = IrFunction::new("t".into(), IrType::I32, Vec::new(), false);
        f.blocks = blocks;
        f
    }

    fn labels(f: &IrFunction) -> Vec<u32> {
        f.blocks.iter().map(|b| b.label.0).collect()
    }

    /// The dual-layout metric must prefer the order whose hot block falls
    /// through: same instructions either way, one order reaching the body by a
    /// taken forward branch over a cold exit and the other by falling into it.
    /// This is `hash_table`'s and `linux_rbtree`'s shape, and the metric is
    /// worth 0.834 and 0.864 on them.
    #[test]
    fn branch_cost_prefers_the_fall_through_layout() {
        //   0:        -> 1
        //   1 header: cond(2, 4)       2 = body, 4 = exit
        //   2 body  : cond(5, 1)       5 = cold return, else loop
        //   4 exit  : ret
        //   5 cold  : ret
        let blocks = || {
            vec![
                blk(0, br(1)),
                blk(1, cond(2, 4)),
                blk(2, cond(5, 1)),
                blk(4, ret()),
                blk(5, ret()),
            ]
        };
        let good = func_of(blocks());
        let good_cost = layout_branch_cost(&good);
        let mut bad_blocks = blocks();
        bad_blocks.swap(2, 3); // the cold return wedges in before the body
        let bad_cost = layout_branch_cost(&func_of(bad_blocks));
        assert!(
            good_cost < bad_cost,
            "fall-through layout must be cheaper: good={} bad={}",
            good_cost,
            bad_cost
        );
    }

    /// Straight-line code has nothing to place, so it costs nothing: the metric
    /// must never justify moving a block in a function without loops.
    #[test]
    fn branch_cost_of_a_straight_line_chain_is_zero() {
        let f = func_of(vec![blk(0, br(1)), blk(1, br(2)), blk(2, ret())]);
        assert_eq!(layout_branch_cost(&f), 0);
    }

    /// The spill proxy counts frame-relative operands and nothing else, in
    /// every backend's spelling.
    #[test]
    fn stack_operands_are_counted_across_backends() {
        let text = "movq 8(%rsp), %rax\n\
                    movq %rax, -16(%rbp)\n\
                    ldr x0, [x29, #16]\n\
                    ld a0, 8(sp)\n\
                    movq %rax, %rbx\n\
                    # a comment mentioning (%rsp) must not count\n\
                    .directive (%rsp)\n";
        assert_eq!(count_stack_operands(text), 4);
    }

    /// The defect this pass exists for: a search loop whose cold `return` sits
    /// between the body and the latch, making the body's branch to the latch a
    /// TAKEN forward jump over it.
    ///
    ///   0 entry -> 1
    ///   1 header: i < n ? 2 : 5        (loop)
    ///   2 body:   hit  ? 3 : 4         (loop)
    ///   3 found:  return               (NOT in the loop -- must sink)
    ///   4 latch:  -> 1                 (loop)
    ///   5 exit:   return
    #[test]
    fn a_cold_block_between_the_body_and_the_latch_is_sunk_past_the_loop() {
        let mut f = func_of(vec![
            blk(0, br(1)),
            blk(1, cond(5, 2)),
            blk(2, cond(3, 4)),
            blk(3, ret()),
            blk(4, br(1)),
            blk(5, ret()),
        ]);
        assert_eq!(relayout_blocks_loop_aware(&mut f), 1, "layout must change");

        let order = labels(&f);
        let pos = |l: u32| order.iter().position(|&x| x == l).unwrap();
        assert_eq!(order[0], 0, "entry must stay first");
        // The loop {1,2,4} is contiguous...
        assert_eq!(pos(2), pos(1) + 1);
        assert_eq!(pos(4), pos(2) + 1);
        // ...and the cold return no longer splits it.
        assert!(
            pos(3) > pos(4),
            "cold block must sink past the latch: {:?}",
            order
        );
    }

    /// The property that keeps this pass from being a random shuffler. When a
    /// loop is already contiguous the order must come back BYTE-IDENTICAL --
    /// the greedy first version reshuffled equal-depth blocks here and cost
    /// 8.2% on the inlined SQLite varint decoder.
    #[test]
    fn an_already_contiguous_loop_is_left_exactly_as_it_was() {
        //   0 -> 1 ; 1: cond(2,4) ; 2 -> 3 ; 3 -> 1 ; 4: ret
        let before = vec![
            blk(0, br(1)),
            blk(1, cond(4, 2)),
            blk(2, br(3)),
            blk(3, br(1)),
            blk(4, ret()),
        ];
        let expected: Vec<u32> = before.iter().map(|b| b.label.0).collect();
        let mut f = func_of(before);
        assert_eq!(
            relayout_blocks_loop_aware(&mut f),
            0,
            "a contiguous loop must not be touched"
        );
        assert_eq!(labels(&f), expected);
    }

    /// Straight-line and branchy code with no loop at all must be untouched:
    /// there is no contiguity to restore, so there is no justification for
    /// moving anything.
    #[test]
    fn a_function_without_loops_is_left_exactly_as_it_was() {
        let before = vec![
            blk(0, cond(1, 2)),
            blk(1, br(3)),
            blk(2, br(3)),
            blk(3, ret()),
        ];
        let expected: Vec<u32> = before.iter().map(|b| b.label.0).collect();
        let mut f = func_of(before);
        assert_eq!(relayout_blocks_loop_aware(&mut f), 0);
        assert_eq!(labels(&f), expected);
    }

    /// Nested loops must both end up contiguous, and the inner one must stay
    /// inside the outer one.
    #[test]
    fn nested_loops_both_become_contiguous() {
        //   0 -> 1
        //   1 outer header : cond(6, 2)
        //   2 inner header : cond(5, 3)
        //   3 inner body   : -> 4          (cold block 7 interleaved after it)
        //   4 inner latch  : -> 2
        //   5 outer latch  : -> 1
        //   6 exit         : ret
        //   7 cold         : ret           (reached from 3)
        let mut f = func_of(vec![
            blk(0, br(1)),
            blk(1, cond(6, 2)),
            blk(2, cond(5, 3)),
            blk(3, cond(7, 4)),
            blk(4, br(2)),
            blk(5, br(1)),
            blk(6, ret()),
            blk(7, ret()),
        ]);
        relayout_blocks_loop_aware(&mut f);
        let order = labels(&f);
        let pos = |l: u32| order.iter().position(|&x| x == l).unwrap();

        for (name, body) in [("inner", vec![2u32, 3, 4]), ("outer", vec![1, 2, 3, 4, 5])] {
            let mut ps: Vec<usize> = body.iter().map(|&l| pos(l)).collect();
            ps.sort_unstable();
            assert_eq!(
                ps.last().unwrap() - ps[0] + 1,
                body.len(),
                "{} loop must be contiguous in {:?}",
                name,
                order
            );
        }
        assert!(pos(7) > pos(5), "cold block must sink past the outer loop");
    }

    /// The layout must not reorder a function that has no contiguity problem.
    ///
    /// This is the property whose absence cost 19%. The pass used to
    /// linearize every function into reverse post-order, which is a correct
    /// topological order but throws away the ordering earlier passes
    /// produced; the backend then inverts every conditional whose fall-through
    /// changed. On `zlib_ng_adler32` that was 55.8 ms against 46.9 ms for no
    /// relayout at all.
    ///
    /// The shape below is deliberately one RPO would permute: block 3 comes
    /// before block 2 in program order while the CFG reaches 2 first.
    #[test]
    fn a_function_with_contiguous_loops_is_not_reordered_at_all() {
        //   0 -> 1 ; 1: cond(3, 2) ; 2 -> 1 (latch) ; 3: ret
        let before = vec![
            blk(0, br(1)),
            blk(1, cond(3, 2)),
            blk(2, br(1)),
            blk(3, ret()),
        ];
        let expected: Vec<u32> = before.iter().map(|b| b.label.0).collect();
        let mut f = func_of(before);
        assert_eq!(
            relayout_blocks_loop_aware(&mut f),
            0,
            "no contiguity problem, so nothing may move"
        );
        assert_eq!(labels(&f), expected);
    }

    /// A block appended out of order -- the case the pass exists for -- is
    /// still pulled back next to its loop.
    #[test]
    fn an_appended_out_of_order_block_is_still_compacted() {
        //   0 -> 1 ; 1: cond(4, 2) ; 2 -> 3 ; 3 -> 1 (latch) ; 4: ret
        // with the cold return physically sitting between body and latch.
        let mut f = func_of(vec![
            blk(0, br(1)),
            blk(1, cond(4, 2)),
            blk(2, br(3)),
            blk(4, ret()),
            blk(3, br(1)),
        ]);
        assert_eq!(relayout_blocks_loop_aware(&mut f), 1, "must compact");
        let order = labels(&f);
        let pos = |l: u32| order.iter().position(|&x| x == l).unwrap();
        assert_eq!(pos(3), pos(2) + 1, "latch must follow the body: {order:?}");
        assert!(pos(4) > pos(3), "cold return must sink: {order:?}");
    }

    /// Reordering must never lose, duplicate or rename a block.
    #[test]
    fn every_block_survives_exactly_once() {
        let mut f = func_of(vec![
            blk(0, br(1)),
            blk(1, cond(5, 2)),
            blk(2, cond(3, 4)),
            blk(3, ret()),
            blk(4, br(1)),
            blk(5, ret()),
        ]);
        relayout_blocks_loop_aware(&mut f);
        let mut got = labels(&f);
        got.sort_unstable();
        assert_eq!(got, vec![0, 1, 2, 3, 4, 5]);
    }

    /// An unreachable block (not yet swept by cfg_simplify) must not be lost.
    #[test]
    fn an_unreachable_block_is_preserved() {
        let mut f = func_of(vec![
            blk(0, br(1)),
            blk(1, cond(5, 2)),
            blk(2, cond(3, 4)),
            blk(3, ret()),
            blk(4, br(1)),
            blk(5, ret()),
            blk(9, ret()), // unreachable
        ]);
        relayout_blocks_loop_aware(&mut f);
        let mut got = labels(&f);
        got.sort_unstable();
        assert_eq!(got, vec![0, 1, 2, 3, 4, 5, 9]);
    }
}

#[cfg(test)]
mod chain_tests {
    use super::*;
    use crate::common::types::IrType;
    use crate::ir::instruction::BlockId;
    use crate::ir::reexports::{IrConst, Operand, Value};

    fn blk(label: u32, term: Terminator) -> BasicBlock {
        BasicBlock {
            label: BlockId(label),
            instructions: Vec::new(),
            terminator: term,
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        }
    }

    fn br(t: u32) -> Terminator {
        Terminator::Branch(BlockId(t))
    }

    fn cond(t: u32, f: u32) -> Terminator {
        Terminator::CondBranch {
            cond: Operand::Value(Value(99)),
            true_label: BlockId(t),
            false_label: BlockId(f),
        }
    }

    fn ret() -> Terminator {
        Terminator::Return(Some(Operand::Const(IrConst::I32(0))))
    }

    fn func_of(blocks: Vec<BasicBlock>) -> IrFunction {
        let mut f = IrFunction::new("t".into(), IrType::I32, Vec::new(), false);
        f.blocks = blocks;
        f
    }

    fn labels(f: &IrFunction) -> Vec<u32> {
        f.blocks.iter().map(|b| b.label.0).collect()
    }

    /// A loop whose blocks were appended out of order (the pass's founding
    /// defect, in chain form): the chain walks entry -> header -> body ->
    /// latch and the exit lands after the latch, so every in-loop edge is
    /// adjacent and the loop is contiguous.
    #[test]
    fn chain_places_a_scattered_loop_contiguously() {
        // entry(0) -> header(1) cond {2 body, 5 exit}; 2 -> latch(3);
        // 3 -> 1 (back edge). Blocks given in a scrambled order.
        let f = func_of(vec![
            blk(0, cond(1, 6)),
            blk(6, ret()),
            blk(3, br(1)), // latch, appended early
            blk(1, cond(2, 5)),
            blk(5, br(6)), // loop exit path
            blk(2, br(3)), // body
        ]);
        let mut f = f;
        relayout_blocks_static_chain(&mut f, DualLayout::Explore);
        // The chain must start with entry and keep {1,2,3} contiguous with
        // the exit (5) right after the loop, before the return (6).
        assert_eq!(labels(&f)[0], 0);
        let l = labels(&f);
        let h = l.iter().position(|&x| x == 1).unwrap();
        assert_eq!(&l[h..h + 3], &[1, 2, 3], "loop body contiguous: {:?}", l);
        assert_eq!(l[h + 3], 5, "exit follows the loop: {:?}", l);
    }

    /// The laziness gate: when the incoming order is already optimal (the
    /// loop contiguous, exits adjacent), the gain is zero and the original
    /// order must be preserved exactly.
    #[test]
    fn chain_keeps_an_already_good_order_untouched() {
        let good = vec![
            blk(0, br(1)),
            blk(1, cond(2, 5)),
            blk(2, br(3)),
            blk(3, br(1)),
            blk(5, ret()),
        ];
        let mut f = func_of(good.clone());
        relayout_blocks_static_chain(&mut f, DualLayout::Explore);
        assert_eq!(labels(&f), labels(&func_of(good)));
    }

    /// Unreachable blocks stay parked at the tail, in original relative
    /// order, and never interleave the reachable chain.
    #[test]
    fn chain_parks_unreachable_blocks_at_the_tail() {
        let mut f = func_of(vec![
            blk(0, br(1)),
            blk(1, ret()),
            blk(7, ret()), // unreachable
            blk(8, br(7)), // unreachable
        ]);
        relayout_blocks_static_chain(&mut f, DualLayout::Explore);
        let l = labels(&f);
        assert_eq!(&l[..2], &[0, 1]);
        assert_eq!(&l[2..], &[7, 8], "unreachable keep relative order");
    }

    /// The dual-selection permutation round trip: what the layout records
    /// must let the backend reconstruct the pre-chain order exactly. Uses
    /// the permutation the pass ACTUALLY recorded (not a hand-written one),
    /// so the contract tested is the shipped one.
    #[test]
    fn chain_candidate_permutation_reconstructs_the_original_order() {
        let mut f = func_of(vec![
            blk(0, cond(1, 6)),
            blk(6, ret()),
            blk(3, br(1)),
            blk(1, cond(2, 5)),
            blk(5, br(6)),
            blk(2, br(3)),
        ]);
        let original_labels = labels(&f);
        relayout_blocks_static_chain(&mut f, DualLayout::Explore);
        let perm = take_chain_candidate("t").expect("chain fired and recorded");
        assert!(
            take_chain_candidate("t").is_none(),
            "take drains the record"
        );
        // Reconstruct exactly as the backend does: perm[j] is the ORIGINAL
        // position of the block at position j, so orig[perm[j]] = chain[j].
        let mut orig: Vec<Option<BasicBlock>> = (0..f.blocks.len()).map(|_| None).collect();
        for (j, &orig_pos) in perm.iter().enumerate() {
            orig[orig_pos] = Some(f.blocks[j].clone());
        }
        let restored: Vec<BasicBlock> = orig
            .into_iter()
            .map(|b| b.expect("total permutation"))
            .collect();
        assert_eq!(
            restored.iter().map(|b| b.label.0).collect::<Vec<_>>(),
            original_labels
        );
    }

    /// `DualLayout::ChainOnly` (the -O0 policy) produces the same order as
    /// `Explore` but leaves no record, so the backend emits the function
    /// once. Distinct function names: the record map is process-global and
    /// the test harness runs tests concurrently.
    #[test]
    fn chain_only_reorders_identically_without_a_record() {
        let shape = || {
            vec![
                blk(0, cond(1, 6)),
                blk(6, ret()),
                blk(3, br(1)),
                blk(1, cond(2, 5)),
                blk(5, br(6)),
                blk(2, br(3)),
            ]
        };
        let mut explored = func_of(shape());
        explored.name = "chain_only_ref".to_string();
        relayout_blocks_static_chain(&mut explored, DualLayout::Explore);
        assert!(
            take_chain_candidate("chain_only_ref").is_some(),
            "Explore records the reorder"
        );
        let mut chain_only = func_of(shape());
        chain_only.name = "chain_only_probe".to_string();
        relayout_blocks_static_chain(&mut chain_only, DualLayout::ChainOnly);
        assert!(
            take_chain_candidate("chain_only_probe").is_none(),
            "ChainOnly records nothing"
        );
        assert_eq!(labels(&chain_only), labels(&explored));
        assert_ne!(
            labels(&chain_only),
            vec![0, 6, 3, 1, 5, 2],
            "the chain did reorder"
        );
    }

    /// count_stack_operands: the spill veto must see every frame access the
    /// emitters actually spell, on every in-scope ISA.  Each expectation is
    /// taken from real emitter output, not invented: the AArch64 vectors are
    /// verbatim lines from `lccc-arm -O2 -S` on `spill2.c`, the i686/RISC-V/x86
    /// lines from the corresponding targets on the same source.
    #[test]
    fn count_stack_operands_matches_every_arch_spelling() {
        // AArch64: indexed, pre-index writeback (`!`), post-index writeback
        // (immediate AFTER the bracket), and zero-offset forms.
        let aarch64 = "\tstp x29, x30, [sp, #-64]!\n\
             \tstp x19, x20, [sp, #16]\n\
             \tldr x23, [x29]\n\
             \tldp x19, x20, [sp]\n\
             \tldp x29, x30, [sp], #64\n";
        assert_eq!(
            count_stack_operands(aarch64),
            5,
            "post-index `[sp],` and zero-offset `[sp]`/`[x29]` are frame accesses"
        );
        // RISC-V: always `imm(sp)` / `imm(s0)`.
        let riscv = "\tsd ra, 24(sp)\n\tld s1, 0(sp)\n\tld a0, 0(s0)\n\taddi sp, sp, 32\n";
        assert_eq!(
            count_stack_operands(riscv),
            3,
            "the sp-adjust is not a load/store"
        );
        // i686 / x86-64: parenthesised base with the displacement in front.
        let i686 = "\tmovl $0, 16(%esp)\n\tmovl 52(%ebp), %ecx\n\tleal (%ebx), %eax\n";
        assert_eq!(
            count_stack_operands(i686),
            2,
            "(%ebx) is not a frame register"
        );
        let x86 = "\tmovq %rax, -8(%rbp)\n\tmovq (%rsp), %rdx\n\tmovq (%rsp,%rcx,8), %rdx\n";
        assert_eq!(count_stack_operands(x86), 3);
        // Directives, labels, comments and CFI rows are not instructions, so a
        // `.cfi_def_cfa_offset` naming a frame register must not be counted.
        let non_instructions = ".cfi_def_cfa_offset 40\n.LBB1:\n\t# (%rbp) in a comment\n\n\tret\n";
        assert_eq!(count_stack_operands(non_instructions), 0);
        // A register whose *name* merely starts with a frame spelling must not
        // be counted: `(%rbp2)`/`[spx` are not operands this compiler emits.
        assert_eq!(count_stack_operands("\tmovq (%rbp2), %rax\n"), 0);
    }

    /// The AArch64 zero-offset/writeback forms are the reason the metric
    /// exists: a function whose chain order spills must not score as if it did
    /// not.  Regression guard for the miscount in `count_stack_operands`.
    #[test]
    fn count_stack_operands_counts_aarch64_writeback_frame_saves() {
        let region = "f:\n\tstp x29, x30, [sp, #-48]!\n\tstp x19, x20, [sp, #16]\n\
             \tstr x21, [sp, #32]\n\tldp x19, x20, [sp, #16]\n\tldr x21, [sp, #32]\n\
             \tldp x29, x30, [sp], #48\n\tret\n";
        assert_eq!(count_stack_operands(region), 6);
    }

    /// The two halves of the dual-layout metric must agree on what a code line
    /// is.  They were two hand-written copies of the rule, and one of them had
    /// grown a dead `.cfi_` special case the other never had; a line the count
    /// prices as code but the spill count skips (or the reverse) is exactly how
    /// the two terms of the metric stop describing the same emitted text.
    #[test]
    fn both_metric_halves_agree_on_what_an_instruction_is() {
        let text = ".text\n\
             .cfi_startproc\n\
             .LBB0_1:\n\
             \tpushq %rbx\n\
             \t.cfi_def_cfa_offset 16\n\
             \t# a comment\n\
             \t// another comment\n\
             \n\
             \tmovq -8(%rbp), %rax\n\
             \tret\n\
             .size f, .-f\n";
        // Only the push, the load and the ret are code.
        assert_eq!(count_instruction_lines(text), 3);
        // The spill scan sees the same three lines as code, and finds the one
        // frame access among them.
        let per_line: usize = text.lines().filter(|l| is_instruction_line(l)).count();
        assert_eq!(per_line, 3);
        assert_eq!(count_stack_operands(text), 1, "only the %rbp load");
    }

    /// count_instruction_lines: the arch-neutral metric must skip labels,
    /// directives, comments, and blank lines.
    #[test]
    fn count_instruction_lines_skips_non_instructions() {
        let text = ".text\nmain:\n\t pushq %rbx\n\t movq %rax, %rbx\n.L1:\n\t # comment\n\n\t ret\n.size main, .-main\n";
        assert_eq!(count_instruction_lines(text), 3);
    }
}

#[cfg(test)]
mod asm_goto_layout_tests {
    use super::*;
    use crate::common::types::IrType;
    use crate::ir::instruction::BlockId;
    use crate::ir::reexports::{Instruction, IrConst, Operand, Value};

    fn blk(label: u32, term: Terminator) -> BasicBlock {
        BasicBlock {
            label: BlockId(label),
            instructions: Vec::new(),
            terminator: term,
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        }
    }
    /// A block that ends in `asm goto(... : label)`.
    fn asm_goto(label: u32, goto_label: u32, term: Terminator) -> BasicBlock {
        let mut block = blk(label, term);
        block.instructions.push(Instruction::InlineAsm {
            template: "jnz %l0".into(),
            outputs: vec![],
            inputs: vec![],
            clobbers: vec![],
            operand_types: vec![],
            goto_labels: vec![("out".into(), BlockId(goto_label))],
            input_symbols: vec![],
            seg_overrides: vec![],
        });
        block
    }
    fn br(t: u32) -> Terminator {
        Terminator::Branch(BlockId(t))
    }
    fn cond(t: u32, f: u32) -> Terminator {
        Terminator::CondBranch {
            cond: Operand::Value(Value(99)),
            true_label: BlockId(t),
            false_label: BlockId(f),
        }
    }
    fn ret() -> Terminator {
        Terminator::Return(Some(Operand::Const(IrConst::I32(0))))
    }
    fn func_of(blocks: Vec<BasicBlock>) -> IrFunction {
        let mut f = IrFunction::new("t".into(), IrType::I32, Vec::new(), false);
        f.blocks = blocks;
        f
    }
    fn labels(f: &IrFunction) -> Vec<u32> {
        f.blocks.iter().map(|b| b.label.0).collect()
    }
    fn laid_out(blocks: Vec<BasicBlock>) -> Vec<u32> {
        let mut f = func_of(blocks);
        relayout_blocks_static_chain(&mut f, DualLayout::ChainOnly);
        labels(&f)
    }
    fn out_of_line(blocks: Vec<BasicBlock>) -> Vec<u32> {
        let f = func_of(blocks);
        let pos: FxHashMap<u32, usize> = f
            .blocks
            .iter()
            .enumerate()
            .map(|(i, b)| (b.label.0, i))
            .collect();
        let (succs, named) = successors_terminator_first(&f, &pos);
        reached_only_through_asm_goto_labels(&succs, &named)
            .iter()
            .enumerate()
            .filter_map(|(i, &cold)| cold.then_some(f.blocks[i].label.0))
            .collect()
    }

    /// `if (static_branch_unlikely(&key)) slow();` as the passes leave it: the
    /// asm goto falls through a `nop` to the code behind the `if`, and its
    /// label is the call.  Source order put the call in line and a `jmp` over
    /// it on the path every caller takes while the key is off.
    fn static_key_off() -> Vec<BasicBlock> {
        vec![
            blk(0, br(1)),
            asm_goto(1, 3, br(2)),
            blk(2, br(4)),
            blk(3, br(4)), // slow(): only the label leads here
            blk(4, ret()),
        ]
    }

    #[test]
    fn what_an_asm_goto_falls_through_into_lies_behind_it() {
        assert_eq!(laid_out(static_key_off()), [0, 1, 2, 4, 3]);
        // The label's block was laid out first: the asm goto still falls
        // into the block its terminator names.
        assert_eq!(
            laid_out(vec![
                asm_goto(0, 1, br(2)),
                blk(1, br(3)),
                blk(2, br(3)),
                blk(3, ret()),
            ]),
            [0, 2, 3, 1]
        );
    }

    /// The same key inside a loop: the call stays in the loop's span (the
    /// compaction's rule) but behind the latch, so that an iteration with the
    /// key off takes the back edge and no other jump.
    #[test]
    fn a_static_key_in_a_loop_keeps_the_iteration_path_straight() {
        let order = laid_out(vec![
            blk(0, cond(1, 6)),
            asm_goto(1, 3, br(2)), // header
            blk(2, br(4)),
            blk(3, br(4)),      // slow()
            blk(4, cond(1, 6)), // latch
            blk(6, ret()),
        ]);
        assert_eq!(order, [0, 1, 2, 4, 3, 6]);
    }

    /// Only blocks that nothing but a label leads to are out of line.  The
    /// label of `static_branch_likely()` is the code behind the `if`, which
    /// the likely side runs into as well.
    #[test]
    fn a_label_the_fallthrough_reaches_too_is_in_line() {
        assert_eq!(out_of_line(static_key_off()), [3]);
        assert_eq!(
            out_of_line(vec![
                asm_goto(0, 2, br(1)),
                blk(1, br(2)), // the likely statements
                blk(2, ret()),
            ]),
            [] as [u32; 0]
        );
        // What an out-of-line block leads to and nothing else does is out of
        // line with it; a block without any asm goto ahead of it is not.
        assert_eq!(
            out_of_line(vec![
                asm_goto(0, 2, br(1)),
                blk(1, ret()),
                blk(2, cond(3, 4)),
                blk(3, ret()),
                blk(4, br(1)),
            ]),
            [2, 3, 4]
        );
        assert_eq!(
            out_of_line(vec![blk(0, cond(1, 2)), blk(1, ret()), blk(2, ret())]),
            [] as [u32; 0]
        );
    }

    /// The jump to a label is inside the template in any order, and costs
    /// the same in each: the order that lets the terminator fall through is
    /// the cheaper one, by the metric the backend picks an order with.
    #[test]
    fn the_branch_cost_prices_the_terminator_and_not_the_label() {
        let source_order = func_of(static_key_off());
        let mut straight = func_of(static_key_off());
        relayout_blocks_static_chain(&mut straight, DualLayout::ChainOnly);
        assert!(layout_branch_cost(&straight) < layout_branch_cost(&source_order));
        assert_eq!(layout_branch_cost(&straight), 0);
        // With the label's block right behind the asm goto nothing is saved:
        // the asm goto's own block still has to jump to its fallthrough.
        let label_first = func_of(vec![
            asm_goto(0, 1, br(2)),
            blk(1, br(3)),
            blk(2, br(3)),
            blk(3, ret()),
        ]);
        assert_eq!(layout_branch_cost(&label_first), 1);
    }

    #[test]
    fn switch_default_loop_latch_is_placed_adjacent_to_switch_header() {
        let f = func_of(vec![
            blk(0, br(1)),
            blk(
                1,
                Terminator::Switch {
                    val: Operand::Const(IrConst::I32(0)),
                    cases: vec![(0, BlockId(3)), (1, BlockId(2))],
                    default: BlockId(4),
                    ty: IrType::I32,
                },
            ),
            blk(2, ret()),
            blk(3, cond(1, 5)),
            blk(4, cond(1, 5)),
            blk(5, ret()),
        ]);
        let mut out = f;
        relayout_blocks_static_chain(&mut out, DualLayout::ChainOnly);
        let pos_switch = out.blocks.iter().position(|b| b.label.0 == 1).unwrap();
        let pos_default = out.blocks.iter().position(|b| b.label.0 == 4).unwrap();
        assert_eq!(
            pos_default,
            pos_switch + 1,
            "default loop latch must follow switch header: {:?}",
            out.blocks.iter().map(|b| b.label.0).collect::<Vec<_>>()
        );
    }
}
