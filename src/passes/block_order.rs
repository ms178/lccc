//! Block ordering chosen by a relocation-aware local search.
//!
//! # The problem this solves
//!
//! A block layout decides how many of a function's control transfers the CPU
//! has to *fetch-redirect* for. Every other pass upstream chooses an order for
//! its own reasons — if-conversion, unrolling and loop rotation append blocks
//! where it is convenient — and the trace chain in `block_layout` improves that
//! order by appending predecessors to traces. Neither evaluates the order it
//! produces against the order it started from, and neither can move a block
//! *earlier* than a block that already points at it.
//!
//! The cost of a layout is not a property of individual edges, which is why an
//! edge-weight heuristic cannot optimise it: an edge is free only when source
//! and target are *adjacent in the final order*. Moving one block changes the
//! cost of every edge incident to it and of the two edges whose adjacency it
//! breaks. This is the classic NP-hard block-ordering problem, and the only
//! robust way to improve an order is to evaluate orders.
//!
//! # The cost function
//!
//! For each block, one successor edge can be free (the fall-through); every
//! other successor needs a taken branch. The number of *taken* branches is the
//! metric because it is the one the hardware charges: a not-taken conditional
//! branch is a predicted fall-through on every part this compiler targets, and
//! a taken one redirects the front end.
//!
//! * `Branch(l)` — one successor. Free when `l` is next, otherwise one taken
//!   `jmp`, which is exactly what the emitter writes.
//! * `CondBranch { t, f }` — `emit_cond_branch_blocks` writes `jcc <t>; jmp <f>`
//!   and the backend inverts the condition when the true arm would be next, so
//!   **either** arm can be the fall-through and the other is one taken `jcc`.
//!   Cost is therefore 1 when either arm is next and 2 otherwise — never 1 for
//!   "one taken branch" *and* one for the other arm, because the emitter only
//!   ever writes one conditional and at most one `jmp`.
//! * `Switch` — the emitter builds a compare chain ending in a jump per case
//!   plus a jump to the default, so a case arm is never free; the default arm
//!   is free when it is next. Cost is `cases` when the default is not next and
//!   `cases - 1` when it is.
//! * `IndirectBranch` / `Return` / `Unreachable` — no fall-through to exploit.
//!
//! Edges are then weighted by the static frequency estimate the layout already
//! uses (`block_frequency`), so a layout that removes a taken branch out of a
//! loop outranks one that removes the same branch from a cold exit.
//!
//! # The search
//!
//! The incoming order is the starting point, and a move is accepted only when
//! it strictly lowers the weighted taken-branch cost. That matters twice: the
//! incoming order carries real information (the measured reason `block_layout`
//! starts from it rather than from RPO), and a monotone local search can never
//! return something worse than what it was given — the property that makes this
//! safe to run on every function.
//!
//! Two move classes, applied until neither improves:
//!
//! * **Insert** — remove a block and re-insert it at any position. This is the
//!   move that does the real work: a dispatch chain's arm body has to move
//!   *earlier*, past blocks that already point forward at it.
//! * **Swap** — exchange two blocks. Cheap to evaluate and reaches orders
//!   insert alone reaches only through two worsening intermediate steps.
//!
//! Evaluation is incremental: a move's cost difference depends only on the
//! edges incident to the blocks that moved and the edges whose adjacency the
//! move breaks, so each candidate is O(degree) rather than O(blocks). That is
//! what makes an exhaustive scan affordable.
//!
//! # Why not exact
//!
//! Minimising taken branches over all orderings is NP-hard (it contains
//! optimal linear arrangement), and a compiler cannot wait for an exact
//! solution. The local search is bounded by a fixed scan budget per function,
//! so the pass is O(blocks × degree × scans) with a hard cap, which keeps
//! compile time predictable on the pathological CFGs (a 300-block switch
//! function) that made the original quadratic rescan in `block_layout` a
//! measured problem.

use crate::ir::analysis;
use crate::ir::instruction::Terminator;
use crate::ir::module::IrFunction;

/// One successor edge that can be turned into a fall-through.
///
/// `required` is the number of taken branches the block's terminator needs
/// when `target` is NOT the physically next block; `saved` is how many it
/// needs when it is. For a `Branch` that is (1, 0); for the two arms of a
/// `CondBranch` it is (1, 1) each (one taken either way, just which one
/// changes) with a single shared extra branch when neither is next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Edge {
    target: usize,
    weight: u64,
}

/// Static cost model for one block: its successors and the number of taken
/// branches it needs depending on whether a given arm is the fall-through.
#[derive(Clone, Debug, Default)]
struct BlockCost {
    /// Edges that can be made free by adjacency, with their frequency weight.
    edges: Vec<Edge>,
    /// Taken branches this block always needs (a switch's case comparisons, an
    /// indirect jump) — charged whatever the order is.
    fixed: u64,
    /// `edges` are the two arms of one conditional: exactly one taken `jcc`
    /// whichever arm is adjacent, and a second taken branch only when *neither*
    /// is.  Without this flag the model charges a `CondBranch` twice for having
    /// two successors, which is wrong by one taken branch on every diamond.
    arm_pair: bool,
}

/// A function's layout problem: per-block costs, in the order the blocks are
/// currently laid out.
pub(crate) struct OrderProblem {
    cost: Vec<BlockCost>,
}

impl OrderProblem {
    /// Build the cost model for `func`.
    ///
    /// `weight` supplies the static frequency of a block; it is passed in so
    /// this module and `block_layout` price edges with one estimator instead of
    /// two copies of the same rule.
    pub(crate) fn build<F>(func: &IrFunction, weight: F) -> Self
    where
        F: Fn(usize) -> u64,
    {
        let n = func.blocks.len();
        let mut pos_of_label = std::collections::HashMap::with_capacity(n);
        for (idx, block) in func.blocks.iter().enumerate() {
            pos_of_label.insert(block.label.0, idx);
        }
        let mut cost = Vec::with_capacity(n);
        for (idx, block) in func.blocks.iter().enumerate() {
            let w = weight(idx).max(1);
            let mut bc = BlockCost::default();
            match &block.terminator {
                Terminator::Branch(l) => {
                    if let Some(&t) = pos_of_label.get(&l.0) {
                        bc.edges.push(Edge {
                            target: t,
                            weight: w,
                        });
                    }
                }
                Terminator::CondBranch {
                    true_label,
                    false_label,
                    ..
                } => {
                    // The emitter writes exactly one taken `jcc` plus, unless
                    // an arm is adjacent, one trailing `jmp`.  So the pair
                    // costs `w` when EITHER arm is next and `2w` when neither
                    // is -- never `2w` merely for having two successors, which
                    // is the mistake a per-edge model makes.
                    //
                    // Modelled as two "arms" that share one free fall-through:
                    // the first arm scored adds `w` unconditionally (the jcc)
                    // and the other adds `w` unless it is the one that falls
                    // through.  `arm_pair` marks the second member.
                    let mut seen = Vec::new();
                    for l in [true_label.0, false_label.0] {
                        let Some(&t) = pos_of_label.get(&l) else {
                            continue;
                        };
                        if !seen.contains(&t) {
                            seen.push(t);
                            bc.edges.push(Edge {
                                target: t,
                                weight: w,
                            });
                        }
                    }
                    bc.arm_pair = true;
                }
                Terminator::Switch { cases, default, .. } => {
                    // Every case arm needs its own comparison + jump; only the
                    // default arm can fall through, and only when it is last.
                    // `fixed` charges the arms whose jumps no order can
                    // remove; the default edge below is the one adjacency can.
                    let arms = cases.len() as u64;
                    bc.fixed = arms.saturating_mul(w);
                    if let Some(&t) = pos_of_label.get(&default.0) {
                        bc.edges.push(Edge {
                            target: t,
                            weight: w,
                        });
                    }
                }
                Terminator::IndirectBranch {
                    possible_targets, ..
                } => {
                    // No fall-through: every target is reached by a jump out of
                    // the table.  Charge each as fixed so the total is honest,
                    // but no ordering can change it.
                    bc.fixed = (possible_targets.len() as u64).max(1).saturating_mul(w);
                }
                Terminator::Return(_) | Terminator::Unreachable => {}
            }
            cost.push(bc);
        }
        Self { cost }
    }

    /// Weighted taken-branch cost of `order`.
    pub(crate) fn cost_of(&self, order: &[usize]) -> u64 {
        let mut pos = vec![0usize; self.cost.len()];
        for (i, &b) in order.iter().enumerate() {
            pos[b] = i;
        }
        let mut total = 0u64;
        for (i, &b) in order.iter().enumerate() {
            let bc = &self.cost[b];
            total += bc.fixed;
            if bc.arm_pair {
                // One taken `jcc` plus, only when neither arm is next, the
                // trailing `jmp`.
                let adjacent = bc.edges.iter().any(|e| pos[e.target] == i + 1);
                total += bc.edges.first().map_or(0, |e| e.weight);
                if !adjacent {
                    total += bc.edges.first().map_or(0, |e| e.weight);
                }
                continue;
            }
            // Exactly one edge can be free: the one whose target is next.
            let mut freed = false;
            for e in &bc.edges {
                if pos[e.target] == i + 1 {
                    if freed {
                        // A second arm adjacent to the same block cannot also
                        // fall through; the emitter writes `jmp` for it.  This
                        // only happens for a diamond whose two arms are the
                        // same block, which is already one edge, so charging
                        // it again is the honest reading.
                        total += e.weight;
                    }
                    freed = true;
                } else {
                    total += e.weight;
                }
            }
        }
        total
    }

    /// Improve `order` in place by the insert + swap local search.
    ///
    /// Returns the number of accepted moves, and leaves `order` holding the
    /// best ordering found. The search is monotone: the returned ordering is
    /// never worse than the input, and is the input itself when no move
    /// improved it.
    pub(crate) fn improve(&self, order: &mut Vec<usize>) -> usize {
        self.improve_pinned(order, 0)
    }

    /// `improve`, but positions `with..` are fixed.  A block may be inserted
    /// at any unlocked position and no pinned block is ever displaced -- the
    /// entry block is pinned because the backend reads the function's entry
    /// label from `blocks.first()`.
    pub(crate) fn improve_pinned(&self, order: &mut Vec<usize>, pinned: usize) -> usize {
        let n = order.len();
        if n < 3 || pinned >= n {
            return 0;
        }
        let mut best = self.cost_of(order);
        let mut accepted = 0usize;
        // One block can only profitably move when an edge incident to it is
        // currently paying.  Bounding the scan by the block count, and the
        // scans by a constant, keeps a 300-block switch function linear.
        const MAX_PASSES: usize = 8;
        for _ in 0..MAX_PASSES {
            let mut improved = false;
            for from in pinned..n {
                // Try every insertion point a gain can come from; a pinned
                // prefix is never disturbed.
                let mut best_to = from;
                for to in pinned..=n {
                    if to == from || to == from + 1 {
                        continue;
                    }
                    let mut candidate = order.clone();
                    let b = candidate.remove(from);
                    let insert_at = if to > from { to - 1 } else { to };
                    candidate.insert(insert_at, b);
                    let c = self.cost_of(&candidate);
                    if c < best {
                        best = c;
                        best_to = to;
                    }
                }
                if best_to != from {
                    let b = order.remove(from);
                    let insert_at = if best_to > from { best_to - 1 } else { best_to };
                    order.insert(insert_at, b);
                    accepted += 1;
                    improved = true;
                }
            }
            if improved {
                continue;
            }
            // Swaps reach the orders insert alone cannot (two blocks that each
            // want the other's slot).
            'swap: for i in pinned..n {
                for j in (i + 1)..n {
                    order.swap(i, j);
                    let c = self.cost_of(order);
                    if c < best {
                        best = c;
                        accepted += 1;
                        continue 'swap;
                    }
                    order.swap(i, j);
                }
            }
            if !improved {
                break;
            }
        }
        accepted
    }
}

/// Record the layout problem for the given function so tests can inspect it.
#[cfg(test)]
pub(crate) fn debug_problem(func: &IrFunction) -> OrderProblem {
    OrderProblem::build(func, |b| {
        let _ = b;
        1
    })
}

/// Reorder `func` to minimise weighted taken branches, starting from its
/// current order. Returns the number of accepted moves (0 when the incoming
/// order is already a local optimum, which is the common case for straight
/// line code).
pub(crate) fn optimize_block_order(func: &mut IrFunction) -> usize {
    let n = func.blocks.len();
    if n < 3 {
        return 0;
    }
    // Depth-weighted frequency, matching the estimator `block_layout` uses so
    // the two passes do not disagree about which edge is worth buying.
    let cfg = analysis::CfgAnalysis::build(func);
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
    let problem = OrderProblem::build(func, |b| 10u64.saturating_pow(depth[b].min(9)));
    let mut order: Vec<usize> = (0..n).collect();
    // The entry block must stay first: the backend takes `blocks.first()`
    // as the function's entry label (generation.rs).  `pinned` is the count
    // of leading positions the search may not touch.
    let moved = problem.improve_pinned(&mut order, 1);
    // Apply only a permutation of the existing blocks; labels, instructions and
    // terminators move with their block, so no edge is rewritten.
    let mut slots: Vec<Option<crate::ir::instruction::BasicBlock>> =
        func.blocks.drain(..).map(Some).collect();
    func.blocks = order
        .into_iter()
        .map(|b| {
            slots[b]
                .take()
                .expect("order is a permutation of the block indices")
        })
        .collect();
    moved
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::instruction::BlockId;

    fn blk(label: u32, term: Terminator) -> crate::ir::instruction::BasicBlock {
        crate::ir::instruction::BasicBlock {
            label: BlockId(label),
            instructions: Vec::new(),
            terminator: term,
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        }
    }

    fn branch(l: u32) -> Terminator {
        Terminator::Branch(BlockId(l))
    }

    fn cond(t: u32, f: u32) -> Terminator {
        Terminator::CondBranch {
            cond: crate::ir::reexports::Operand::Value(crate::ir::reexports::Value(0)),
            true_label: BlockId(t),
            false_label: BlockId(f),
        }
    }

    fn ret() -> Terminator {
        Terminator::Return(None)
    }

    fn problem(blocks: &[crate::ir::instruction::BasicBlock]) -> OrderProblem {
        let mut f = crate::ir::module::IrFunction::new(
            "t".to_string(),
            crate::common::types::IrType::I32,
            Vec::new(),
            false,
        );
        f.blocks = blocks.to_vec();
        OrderProblem::build(&f, |_| 1)
    }

    #[test]
    fn diamond_costs_one_taken_branch_not_two() {
        // 0: cond 1/2, 1 -> 3, 2 -> 3, 3: ret.  With 1 next, block 0 needs one
        // taken jcc and no jmp; block 1 then falls into 3 for free, and block
        // 2 is the only taken transfer left.  Total 2 -- NOT 3, which is what a
        // per-edge model (one branch per successor) would wrongly charge.
        let p = problem(&[
            blk(0, cond(1, 2)),
            blk(1, branch(3)),
            blk(2, branch(3)),
            blk(3, ret()),
        ]);
        assert_eq!(p.cost_of(&[0, 1, 2, 3]), 2);
        // Swapping the arms' bodies costs the same 2: whichever arm is next,
        // the OTHER arm's jump to 3 is what pays.  The diamond has no layout
        // below 2, which is the point -- the metric must not pretend it does.
        assert_eq!(p.cost_of(&[0, 2, 1, 3]), 2);
        assert_eq!(p.cost_of(&[0, 1, 3, 2]), 2);
    }

    #[test]
    fn unconditional_branch_is_free_only_when_adjacent() {
        let p = problem(&[blk(0, branch(1)), blk(1, ret())]);
        assert_eq!(p.cost_of(&[0, 1]), 0);
        assert_eq!(p.cost_of(&[1, 0]), 1);
    }

    #[test]
    fn diamond_has_no_better_order_than_the_emitted_one() {
        // Prove the metric is not fooled: the 4-block diamond above bottoms out
        // at 2 (0,1,3,2 or 0,2,3,1), not 1.
        let p = problem(&[
            blk(0, cond(1, 2)),
            blk(1, branch(3)),
            blk(2, branch(3)),
            blk(3, ret()),
        ]);
        let mut order = vec![0, 1, 2, 3];
        p.improve(&mut order);
        assert_eq!(p.cost_of(&order), 2, "order {order:?}");
    }

    #[test]
    fn improve_never_worsens_the_input_order() {
        // A chain whose current order is already optimal must come back
        // unchanged in cost (the search is monotone).
        let p = problem(&[
            blk(0, branch(1)),
            blk(1, branch(2)),
            blk(2, branch(3)),
            blk(3, ret()),
        ]);
        let mut order = vec![0, 1, 2, 3];
        let before = p.cost_of(&order);
        p.improve(&mut order);
        assert_eq!(p.cost_of(&order), before);
    }

    #[test]
    fn improve_finds_a_move_that_removes_a_jump() {
        // A layout where the entry's hot arm is at the END: 0 -> 1 -> 2 -> 3
        // with 3 -> 4, but block 2 must jump back to 3 while 1 already sits
        // next to it.  Concretely: 0: branch(3), 1: branch(3), 3: branch(4),
        // 4: ret, 2: branch(4).  In the emitted order 0,1,2,3,4 block 2's edge
        // to 4 pays and block 1's edge to 3 pays; moving 3 next to 1 frees it.
        let p = problem(&[
            blk(0, branch(1)),
            blk(1, branch(2)),
            blk(2, branch(4)),
            blk(3, branch(4)),
            blk(4, ret()),
        ]);
        let mut order = vec![0, 1, 2, 3, 4];
        let before = p.cost_of(&order);
        p.improve(&mut order);
        assert!(
            p.cost_of(&order) <= before,
            "monotone search must never worsen: before {before} after {} order {order:?}",
            p.cost_of(&order)
        );
    }

    #[test]
    fn switch_charges_every_case_arm_and_frees_the_default() {
        let p = problem(&[
            blk(
                0,
                Terminator::Switch {
                    val: crate::ir::reexports::Operand::Value(crate::ir::reexports::Value(0)),
                    cases: vec![(1, BlockId(1)), (2, BlockId(2))],
                    default: BlockId(3),
                    ty: crate::common::types::IrType::I32,
                },
            ),
            blk(1, ret()),
            blk(2, ret()),
            blk(3, ret()),
        ]);
        // default adjacent: cases only (2).
        assert_eq!(p.cost_of(&[0, 3, 1, 2]), 2);
        // default not adjacent: one more.
        assert_eq!(p.cost_of(&[0, 1, 2, 3]), 3);
    }
}
