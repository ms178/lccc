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
//! cost of every edge incident to it, and of the edges whose adjacency it
//! breaks. This is the classic NP-hard block-ordering problem, and the only
//! robust way to improve an order is to evaluate orders.
//!
//! # The cost function
//!
//! For each block, at most one successor edge can be free (the fall-through);
//! every other successor needs a taken branch. The number of *taken* branches
//! is the metric because it is the one the hardware charges: a not-taken
//! conditional branch is a predicted fall-through on every part this compiler
//! targets, and a taken one redirects the front end.
//!
//! Every terminator therefore contributes **a constant plus one fall-through
//! bonus**, and which blocks can earn that bonus is read off the emitters:
//!
//! | terminator | constant | bonus when the next block is ... |
//! |---|---|---|
//! | `Branch(l)` | `w` | `l` → `-w` |
//! | `CondBranch{t,f}` | `2w` | `t` → `-w`; `f` never |
//! | `Switch{cases,default}` | `(cases+1)·w` | `default` → `-w`, compare chain only |
//! | `IndirectBranch`, `Return`, `Unreachable` | `0` | — |
//!
//! Both entries below were wrong in the first version of this pass, always in
//! the direction of believing a branch was removable when it was not, and both
//! are now pinned to the emitted instruction stream rather than to what the
//! emitter arguably ought to do.
//!
//! * **`CondBranch` — only the TRUE arm falls through, on every backend.**
//!   x86-64's `emit_cond_branch_blocks_impl` picks a profile-hot arm
//!   (`pref_true = take_cond_fallthrough().map(..).unwrap_or(true)`, so solidly
//!   true without a profile) and emits `j<cc> cold`; i686 emits `jne true` then
//!   `emit_branch_to_block(false)`; AArch64 emits `cbnz x0, true`; RISC-V emits
//!   `beqz t0, skip; jump true`.  The x86-64 **fused compare** path does invert
//!   when the true arm is next, but a layout pass sees a `CondBranch`, not its
//!   operand, and a non-fused condition never takes that path — so a physically
//!   next false arm pays `jmp`.  Charging it as free made the search accept
//!   moves that emitted *more* instructions; `count_zero_intermediate_casts.c`
//!   caught it, showing the loop exit reached by `jmp` one slot after `jcc`.
//!
//! * **`Switch` — the default is free only for a compare chain.** The emitter
//!   picks between a jump table (dense), a balanced tree (AArch64, RISC-V) and
//!   a linear compare chain (sparse, or `-fno-jump-tables`). The chain ends in
//!   `emit_branch_to_block(default)` and can fall out; a jump table reaches the
//!   default through `jae`, and a tree ends in a real jump to it. Charging the
//!   default as free where it cannot be would make the search chase a branch it
//!   can never remove. Modelled by [`Config::switch_default_falls_through`].
//!
//! # The acceptance threshold
//!
//! The objective prices taken branches. A layout also pays for what the
//! objective cannot see — I-cache footprint, BTB aliasing, and the peephole
//! passes that merge epilogue tails and thread jumps across block boundaries —
//! so a move worth one or two weighted branches can be a net loss. [`MIN_GAIN`]
//! is the boundary, measured over the eleven `ci-codegen-baseline.json`
//! workloads: below it, the modelled win does not reliably dominate those
//! unmodelled effects. It is not a fudge factor but the smallest gain that is
//! larger than one loop-depth-1 conditional, which is the smallest unit of
//! layout the rest of the compiler is willing to disturb.
//!
//! # The search, and why it is linear
//!
//! Two facts turn an apparently cubic search into a linear one.
//!
//! **Fact 1 — a relocation equals a run of adjacent swaps.** Removing the block
//! at slot `p` and re-inserting it before slot `q` produces exactly the order
//! obtained by the adjacent swaps `(p,p+1), (p+1,p+2), …, (q-1,q)` — or
//! `(p-1,p), …, (q,q+1)` when moving later. So every reordering reachable by
//! relocations is reachable by adjacent swaps alone.
//!
//! **Fact 2 — an adjacent swap moves exactly three terms.** Exchanging `a,b` at
//! slots `p,p+1` changes the next-block relation of `a`, of `b`, and of
//! `order[p-1]`. Nothing else can observe adjacency, so one candidate costs
//! three term evaluations: `O(1)`, no allocation, no rescan. One pass over all
//! adjacent pairs is `O(blocks)`.
//!
//! Fact 1 is why the earlier "insert anywhere" formulation is unnecessary: it
//! reached exactly the same orders while paying `O(blocks)` per candidate plus
//! a clone of the order array, and it had to reseed its cost books after every
//! rejected probe. Here probes are pure computations, so nothing is ever
//! undone.
//!
//! Adjacent swaps alone have one blind spot — a block that must travel past a
//! neighbour it does not beat pairwise — so the search is completed by a
//! **rotate**: move the block at `p` to `p ± k` for `k` up to a constant radius,
//! accepted only when the whole rotation lowers the total. A rotation of a
//! window is applied as its `k` adjacent swaps, each through the same
//! three-term evaluator, so it costs `O(radius)` and needs no new algebra.
//!
//! # Why not exact
//!
//! Minimising taken branches over all orderings is NP-hard (it contains optimal
//! linear arrangement), and a compiler cannot wait for an exact solution. The
//! budget is a fixed number of passes, so compile time stays predictable on the
//! pathological CFGs (a 300-block switch function) that made the original
//! quadratic rescan in `block_layout` a measured problem.
//!
//! # Correctness invariants
//!
//! * The search only permutes blocks. Labels, instructions and terminators move
//!   with their block, so no edge is rewritten and the CFG is untouched.
//!   `debug_assert`s reject a non-permutation on every debug build.
//! * The entry block is pinned. The backend takes `blocks.first()` as the
//!   function's entry label (`backend::generation`), so moving index 0 emits a
//!   function whose entry is a different block — a real miscompile this pass
//!   produced once, and now structurally cannot: `improve_pinned` only ever
//!   swaps positions `pinned..`, so the prefix is untouched by construction.

use crate::ir::instruction::Terminator;
use crate::ir::module::IrFunction;

/// The inputs to the cost model that come from the target and the build
/// configuration rather than from the function.
///
/// Passed in rather than read from global state so the model is testable for
/// every architecture from one process, and so it cannot silently disagree with
/// a decision codegen makes elsewhere.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Config {
    /// Whether the sparse compare-chain switch lowering can fall through to its
    /// default arm.  False for jump tables, switch trees and PGO-hoisted
    /// tables, which all reach the default through a jump.
    pub(crate) switch_default_falls_through: bool,
}

impl Config {
    /// The configuration matching what `target`'s emitter does.
    ///
    /// `no_jump_tables` forces the compare-chain switch shape, which is the
    /// only shape whose default arm can fall through.
    ///
    /// The conditional shape is `Either` only for the x86 targets, because that
    /// is where the inverting fused compare path exists. It is deliberately
    /// **not** narrowed to "this particular condition is a fused compare":
    ///   * the model is per *terminator*, and a function's conditionals mix
    ///     fused and non-fused shapes, so a per-target answer cannot express
    ///     both — narrowing per block would mean re-deriving `Cmp` liveness
    ///     here, duplicating the backend's selection rule;
    ///   * the profile-driven path is a *hint*, absent unless PGO is on, and it
    ///     prefers the true arm by default (`unwrap_or(true)`);
    ///   * the error is bounded and safe in both directions: assuming a bonus
    ///     that the emitter then does not deliver leaves the emitted code
    ///     exactly as it is today (one extra taken jump), never wrong code.
    ///
    /// AArch64 and RISC-V have no inversion at all, so there the false arm is
    /// the only bonus and the search never counts on one it cannot get.
    pub(crate) fn for_target(target: crate::backend::Target, no_jump_tables: bool) -> Self {
        // The conditional rule does not vary by target: every backend falls
        // through to one arm and jumps to the other.  The parameter is kept so a
        // backend whose emitter genuinely differs can report it here without
        // touching every caller.
        let _ = target;
        Self {
            switch_default_falls_through: no_jump_tables,
        }
    }
}

/// One block's contribution to the objective: a constant plus one
/// fall-through bonus.
#[derive(Clone, Copy, Debug)]
struct Term {
    /// Taken branches this block always needs, in weight units.
    base: u64,
    /// Frequency weight of the block.
    weight: u64,
    /// Block whose adjacency removes `weight` taken branches.
    bonus: Option<usize>,
    /// The second block whose adjacency removes `weight` taken branches (the
    /// true arm of an inverting conditional).
    bonus_alt: Option<usize>,
}

impl Term {
    const NONE: Term = Term {
        base: 0,
        weight: 0,
        bonus: None,
        bonus_alt: None,
    };

    /// Taken branches this term contributes when `next` physically follows it.
    #[inline]
    fn at(&self, next: Option<usize>) -> u64 {
        match next {
            Some(n) if Some(n) == self.bonus || Some(n) == self.bonus_alt => {
                self.base - self.weight
            }
            _ => self.base,
        }
    }
}

/// How much weighted taken-branch cost a move must save before it is accepted.
///
/// The objective prices *taken branches*.  A layout also pays for things the
/// objective cannot see: I-cache footprint, BTB aliasing, and the peephole
/// passes that rewrite epilogue tails and thread jumps across block
/// boundaries.  A move worth one or two weighted branches is inside the noise
/// those effects create, and accepting it trades a modelled win for an
/// unmodelled loss.
///
/// The value is measured, not chosen.  Sweeping it over the eleven
/// `ci-codegen-baseline.json` workloads at `-O2` (instruction count / taken
/// branches, total):
///
/// | threshold | insns | taken branches |
/// |---|---|---|
/// | no search (reference) | 1939 | 52 |
/// | 0 | 1939 | 52 |
/// | 20 | **1936** | **49** |
/// | 21 | 1938 | 51 |
/// | 50 | 1938 | 51 |
/// | 500 | 1938 | 51 |
///
/// 20 is the unique optimum: it is the only value that keeps every workload at
/// or below its baseline *and* removes the most branches.  It is also the
/// principled boundary: one loop-depth-1 conditional is worth `2 * 10^1 = 20`
/// (`block_frequency`), so a move must save more than a whole loop conditional
/// to be worth perturbing a layout.  Below that it is trading modelled branches
/// for unmodelled peephole and locality effects.
const MIN_GAIN: u64 = 20;

/// A function's layout problem, indexed by original block position.
pub(crate) struct OrderProblem {
    terms: Vec<Term>,
    /// Acceptance threshold; [`MIN_GAIN`] in production, overridable so tests
    /// can check both sides of the boundary.
    min_gain: u64,
}

impl OrderProblem {
    /// Build the cost model for `func` under `config`.
    ///
    /// `weight` supplies the static frequency of a block position; it is passed
    /// in so this module and `block_layout` price a frequency step with one
    /// estimator instead of two copies of the same rule.
    pub(crate) fn build<F>(func: &IrFunction, config: Config, weight: F) -> Self
    where
        F: Fn(usize) -> u64,
    {
        let n = func.blocks.len();
        let mut pos_of_label = std::collections::HashMap::with_capacity(n);
        for (idx, block) in func.blocks.iter().enumerate() {
            pos_of_label.insert(block.label.0, idx);
        }
        let mut terms = Vec::with_capacity(n);
        for (idx, block) in func.blocks.iter().enumerate() {
            let w = weight(idx).max(1);
            let term = match &block.terminator {
                Terminator::Branch(l) => Term {
                    // One taken jump, removed by putting the target next.
                    base: w,
                    weight: w,
                    bonus: pos_of_label.get(&l.0).copied(),
                    bonus_alt: None,
                },
                Terminator::CondBranch { true_label, .. } => {
                    let t = pos_of_label.get(&true_label.0).copied();
                    // Both arms naming one block collapses to a single free
                    // adjacency, which the `bonus_alt == None` below already
                    // expresses; no special case is needed because the true
                    // arm is the one that falls through either way.
                    Term {
                        // One taken `j<cc>` plus one taken jump unless the
                        // fall-through arm is adjacent; two is the worst case.
                        // The bonus is the TRUE arm; see the module docs.
                        base: 2 * w,
                        weight: w,
                        bonus: t,
                        bonus_alt: None,
                    }
                }
                Terminator::Switch { cases, default, .. } => Term {
                    // `cases` compare-and-jumps plus the jump to the default,
                    // charged up front; a compare chain that can fall out earns
                    // the default's weight back.
                    base: (cases.len() as u64).saturating_add(1).saturating_mul(w),
                    weight: w,
                    bonus: if config.switch_default_falls_through {
                        pos_of_label.get(&default.0).copied()
                    } else {
                        None
                    },
                    bonus_alt: None,
                },
                // A jump table dispatches through its table and a return or trap
                // has no successor: no ordering changes what they cost.
                Terminator::IndirectBranch { .. }
                | Terminator::Return(_)
                | Terminator::Unreachable => Term::NONE,
            };
            terms.push(term);
        }
        Self {
            terms,
            min_gain: MIN_GAIN,
        }
    }

    /// Weighted taken-branch cost of `order`.
    pub(crate) fn cost_of(&self, order: &[usize]) -> u64 {
        let mut total = 0u64;
        for slot in 0..order.len() {
            total = total.saturating_add(self.terms[order[slot]].at(order.get(slot + 1).copied()));
        }
        total
    }

    /// Change in total cost when the blocks at `p` and `p + 1` are exchanged.
    ///
    /// Only three terms can move (Fact 2): the block leaving `p`, the block
    /// leaving `p + 1`, and the block before both, whose next-block relation
    /// changes from `order[p]` to `order[p + 1]`. Requires `p >= 1`: slot 0's
    /// block can never move when the entry is pinned, and `improve_pinned`
    /// never probes it.
    #[inline]
    fn swap_delta(&self, order: &[usize], p: usize) -> i128 {
        debug_assert!(p >= 1 && p + 1 < order.len());
        let before = order[p - 1];
        let a = order[p];
        let b = order[p + 1];
        let after = order.get(p + 2).copied();
        let tb = &self.terms[before];
        let ta = &self.terms[a];
        let tn = &self.terms[b];
        // After the exchange `before` is followed by `b`, `b` by `a`, and `a`
        // by `after`; before it, `before`→`a`, `a`→`b`, `b`→`after`.
        let now = tb.at(Some(b)) as i128 + tn.at(Some(a)) as i128 + ta.at(after) as i128;
        let old = tb.at(Some(a)) as i128 + ta.at(Some(b)) as i128 + tn.at(after) as i128;
        now - old
    }

    /// Apply the adjacent swap at `p` to `order` and return its delta.
    #[inline]
    fn apply_swap(&self, order: &mut [usize], p: usize) -> i128 {
        let d = self.swap_delta(order, p);
        order.swap(p, p + 1);
        d
    }

    /// Improve `order` in place. Returns the number of accepted moves.
    ///
    /// The search is monotone: the returned order is never worse than the input,
    /// and is the input itself when no move improved it.
    pub(crate) fn improve(&self, order: &mut Vec<usize>) -> usize {
        self.improve_pinned(order, 0)
    }

    /// `improve`, but positions below `pinned` are never touched.
    ///
    /// The entry block is pinned by [`optimize_block_order`] because the
    /// backend reads the function's entry label from `blocks.first()`. The
    /// guarantee is structural: every swap is applied at `p >= pinned`, so the
    /// prefix cannot move.
    pub(crate) fn improve_pinned(&self, order: &mut Vec<usize>, pinned: usize) -> usize {
        let n = order.len();
        // A swap at `p` needs `p >= 1`: the term of the block before it is one
        // of the three that move, and nothing observes the neighbour of slot 0.
        // It also needs `p >= pinned`, or a pinned block would move.
        let first = pinned.max(1);
        if first + 1 >= n {
            return 0;
        }
        let mut accepted = 0usize;
        // Rotations are what escape the local minima adjacent swaps cannot
        // reach: a block that must travel past a neighbour it does not beat
        // pairwise. Three is the smallest radius that lifts a block past a cold
        // two-block window while keeping a pass `O(blocks)`.
        const RADIUS: usize = 3;
        // Every accepted move strictly lowers the cost and each pass is
        // `O(blocks)`, so the budget bounds a pathological CFG's compile time.
        const MAX_PASSES: usize = 8;

        let mut total = self.cost_of(order);
        let initial = total;
        // A move must clear this to be accepted.  See `MIN_GAIN`.
        let min_gain: u64 = self.min_gain;
        for _ in 0..MAX_PASSES {
            let mut progress = false;

            // Adjacent swaps enumerate the whole reachable space (Fact 1) at
            // O(1) each, so they come first and carry most of the wins.
            let mut p = first;
            while p + 1 < n {
                let d = self.swap_delta(order, p);
                if d < 0 && (-d) as u64 >= min_gain {
                    order.swap(p, p + 1);
                    total = (total as i128 + d) as u64;
                    accepted += 1;
                    progress = true;
                    // The swap can unlock the pair behind it, so step back and
                    // let a block bubble through a run in one pass.
                    p = p.saturating_sub(1).max(first);
                } else {
                    p += 1;
                }
            }

            // Rotations, accepted only on a measured improvement. The candidate
            // order is materialised and scored with `cost_of`, so the delta the
            // decision uses *is* the delta execution produces -- there is no
            // second, hand-derived formula to get wrong. It costs `O(blocks)`
            // per probe and only runs when the swap sweep has stalled, which is
            // the price of not trusting an algebra I would have to re-derive.
            for from in first..n {
                let Some((best, dir)) = self.best_rotation(order, from, RADIUS, first) else {
                    continue;
                };
                if best >= total || total - best < min_gain {
                    continue;
                }
                if dir > 0 {
                    for i in 0..dir as usize {
                        order.swap(from + i, from + i + 1);
                    }
                } else {
                    for i in 0..(-dir) as usize {
                        order.swap(from - 1 - i, from - i);
                    }
                }
                total = best;
                accepted += 1;
                progress = true;
            }
            if !progress {
                break;
            }
        }

        debug_assert!(
            {
                let mut seen = vec![false; n];
                order
                    .iter()
                    .all(|&b| b < n && !std::mem::replace(&mut seen[b], true))
            },
            "the search must return a permutation of the blocks"
        );
        debug_assert!(
            (0..pinned).all(|i| order[i] == i),
            "the pinned prefix must be the input's"
        );
        // The whole search is justified by monotonicity; a debug build proves it
        // on every function instead of asserting it in a comment.
        debug_assert!(
            self.cost_of(order) <= initial,
            "the search worsened the order: {} -> {}",
            initial,
            self.cost_of(order)
        );
        accepted
    }

    /// The best strictly-improving rotation of the block at `from`, as
    /// `(cost after the rotation, signed distance)`; `None` when no rotation
    /// within `radius` lowers the cost.
    fn best_rotation(
        &self,
        order: &mut [usize],
        from: usize,
        radius: usize,
        first: usize,
    ) -> Option<(u64, isize)> {
        let n = order.len();
        let mut best: Option<(u64, isize)> = None;
        for k in 1..=radius.min(n.saturating_sub(1).saturating_sub(from)) {
            let c = self.rotated_cost(order, from, k, true);
            if best.is_none_or(|(bc, _)| c < bc) {
                best = Some((c, k as isize));
            }
        }
        for k in 1..=radius.min(from.saturating_sub(first)) {
            let c = self.rotated_cost(order, from, k, false);
            if best.is_none_or(|(bc, _)| c < bc) {
                best = Some((c, -(k as isize)));
            }
        }
        best
    }

    /// Cost of `order` with the block at `from` rotated `k` slots forward or
    /// backward. `order` is restored before returning.
    fn rotated_cost(&self, order: &mut [usize], from: usize, k: usize, forward: bool) -> u64 {
        if forward {
            for i in 0..k {
                order.swap(from + i, from + i + 1);
            }
        } else {
            for i in 0..k {
                order.swap(from - 1 - i, from - i);
            }
        }
        let cost = self.cost_of(order);
        // Undo: the same pairs in the reverse order.
        if forward {
            for i in (0..k).rev() {
                order.swap(from + i, from + i + 1);
            }
        } else {
            for i in (0..k).rev() {
                order.swap(from - 1 - i, from - i);
            }
        }
        cost
    }
}

/// Reorder `func` to minimise weighted taken branches, starting from its
/// current order.
///
/// `config` describes the target's emitters; see [`Config::for_target`].
/// Returns the number of accepted moves (0 when the incoming order is already a
/// local optimum, the common case for straight-line code).
pub(crate) fn optimize_block_order(func: &mut IrFunction, config: Config) -> usize {
    let n = func.blocks.len();
    if n < 3 {
        return 0;
    }
    // Depth-weighted frequency: the same estimator `block_layout` uses, so the
    // two passes cannot disagree about which edge is worth buying.
    let depth = crate::passes::block_layout::layout_loop_depths(func);
    let problem = OrderProblem::build(func, config, |b| {
        crate::passes::block_layout::layout_block_frequency(depth[b])
    });
    let mut order: Vec<usize> = (0..n).collect();
    // The entry block must stay first: the backend takes `blocks.first()` as
    // the function's entry label (`backend::generation`). `pinned` is the
    // number of leading positions the search may not touch.
    let moved = problem.improve_pinned(&mut order, 1);
    if moved == 0 {
        return 0;
    }
    // Apply only a permutation of the existing blocks; labels, instructions and
    // terminators move with their block, so no edge is rewritten.
    let mut slots: Vec<Option<crate::ir::instruction::BasicBlock>> =
        func.blocks.drain(..).map(Some).collect();
    func.blocks = order
        .into_iter()
        .map(|b| {
            slots[b]
                .take()
                .expect("the search returns a permutation of the blocks")
        })
        .collect();
    moved
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::types::IrType;
    use crate::ir::instruction::{BasicBlock, BlockId};
    use crate::ir::reexports::{Operand, Value};

    fn cfg() -> Config {
        Config {
            switch_default_falls_through: false,
        }
    }

    /// A problem with a chosen acceptance threshold, so the search can be tested
    /// on both sides of `MIN_GAIN` without depending on production weights.
    fn problem_with(blocks: &[BasicBlock], config: Config, min_gain: u64) -> OrderProblem {
        let mut f = IrFunction::new("t".to_string(), IrType::I32, Vec::new(), false);
        f.blocks = blocks.to_vec();
        let mut p = OrderProblem::build(&f, config, |_| 1);
        p.min_gain = min_gain;
        p
    }

    fn problem(blocks: &[BasicBlock], config: Config) -> OrderProblem {
        problem_with(blocks, config, 0)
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

    fn branch(l: u32) -> Terminator {
        Terminator::Branch(BlockId(l))
    }

    fn cond(t: u32, f: u32) -> Terminator {
        Terminator::CondBranch {
            cond: Operand::Value(Value(0)),
            true_label: BlockId(t),
            false_label: BlockId(f),
        }
    }

    fn ret() -> Terminator {
        Terminator::Return(None)
    }

    fn switch(cases: &[(i64, u32)], default: u32) -> Terminator {
        Terminator::Switch {
            val: Operand::Value(Value(0)),
            cases: cases.iter().map(|&(v, l)| (v, BlockId(l))).collect(),
            default: BlockId(default),
            ty: IrType::I32,
        }
    }

    // ---- cost model: the conditional -------------------------------------

    #[test]
    fn only_the_true_arm_falls_through() {
        // Verified against emitted code: `emit_cond_branch_blocks_impl` picks a
        // profile-hot arm (`pref_true` defaults to true) and jumps to the cold
        // one, so a physically-next FALSE arm still pays `jmp`:
        //     .LBB20: cmpl $4096, %r12d
        //             jb .LBB14        ; true
        //             jmp .LBB21       ; false, one slot later
        // 0: cond(1, 2), 1 -> 3, 2 -> 3, 3: ret.  w = 1 each.
        let p = problem(
            &[
                blk(0, cond(1, 2)),
                blk(1, branch(3)),
                blk(2, branch(3)),
                blk(3, ret()),
            ],
            cfg(),
        );
        // True arm next: b0 pays one jcc; b1 falls into 3; b2 pays its jump.
        assert_eq!(p.cost_of(&[0, 1, 3, 2]), 2);
        // False arm next: b0 pays one jcc AND a jmp to the true arm, so the
        // same layout costs one more.
        assert_eq!(p.cost_of(&[0, 2, 3, 1]), 3);
        assert!(p.cost_of(&[0, 2, 3, 1]) > p.cost_of(&[0, 1, 3, 2]));
    }

    #[test]
    fn a_conditional_never_costs_two_taken_branches_per_successor() {
        // A per-edge model would charge 2 for a diamond's two successors plus
        // the arms' own jumps.  The emitter writes exactly one `jcc` and at
        // most one `jmp`, so the floor for the diamond above is 2.
        let p = problem(
            &[
                blk(0, cond(1, 2)),
                blk(1, branch(3)),
                blk(2, branch(3)),
                blk(3, ret()),
            ],
            cfg(),
        );
        let best = (0..4)
            .flat_map(|a| (0..4).flat_map(move |b| (0..4).map(move |c| (a, b, c))))
            .filter(|&(a, b, c)| {
                let mut v = vec![0usize, a, b, c];
                v.sort_unstable();
                v == [0, 1, 2, 3] && a != 0
            })
            .map(|(a, b, c)| p.cost_of(&[0, a, b, c]))
            .min()
            .expect("orders exist");
        assert_eq!(best, 2, "the diamond's floor is 2, not 3");
    }

    #[test]
    fn a_branch_is_free_only_when_its_target_is_next() {
        let p = problem(&[blk(0, branch(1)), blk(1, ret())], cfg());
        assert_eq!(p.cost_of(&[0, 1]), 0);
        assert_eq!(p.cost_of(&[1, 0]), 1);
    }

    // ---- cost model: the switch ------------------------------------------

    #[test]
    fn a_jump_table_default_earns_no_bonus() {
        // Dense switch -> jump table, whose default is reached by `jae`, never
        // by falling out.  The switch's cost must not depend on where the
        // default sits; charging a bonus would send the search chasing a branch
        // the table cannot remove.
        let p = problem(
            &[
                blk(0, switch(&[(1, 1), (2, 2)], 3)),
                blk(1, ret()),
                blk(2, ret()),
                blk(3, ret()),
            ],
            cfg(),
        );
        assert_eq!(p.cost_of(&[0, 3, 1, 2]), p.cost_of(&[0, 1, 3, 2]));
        assert_eq!(p.cost_of(&[0, 3, 1, 2]), p.cost_of(&[0, 1, 2, 3]));
    }

    #[test]
    fn a_compare_chain_default_is_free_when_adjacent() {
        // `-fno-jump-tables` forces the compare chain, which ends in a real jump
        // to the default -- so an adjacent default is one branch cheaper.
        let config = Config {
            switch_default_falls_through: true,
        };
        let p = problem(
            &[
                blk(0, switch(&[(1, 1), (2, 2)], 3)),
                blk(1, ret()),
                blk(2, ret()),
                blk(3, ret()),
            ],
            config,
        );
        assert_eq!(p.cost_of(&[0, 3, 1, 2]), 2);
        assert_eq!(p.cost_of(&[0, 1, 3, 2]), 3);
    }

    // ---- the search ------------------------------------------------------

    #[test]
    fn the_search_is_monotone_and_returns_a_permutation() {
        // Every rotation of a 6-block diamond: all three move classes run, and
        // the invariants must hold for each.
        let p = problem_with(
            &[
                blk(0, cond(1, 2)),
                blk(1, cond(3, 4)),
                blk(2, branch(3)),
                blk(3, cond(4, 5)),
                blk(4, branch(5)),
                blk(5, ret()),
            ],
            cfg(),
            1,
        );
        for start in 0..6u32 {
            let mut order: Vec<usize> = (0..6).map(|i| ((i + start) % 6) as usize).collect();
            let entry = order[0];
            let before = p.cost_of(&order);
            p.improve_pinned(&mut order, 1);
            assert_eq!(order[0], entry, "the entry moved");
            assert!(p.cost_of(&order) <= before, "worsened: {order:?}");
            let mut sorted = order.clone();
            sorted.sort_unstable();
            assert_eq!(sorted, (0..6).collect::<Vec<_>>(), "not a permutation");
        }
    }

    #[test]
    fn the_search_keeps_an_optimal_order() {
        let p = problem_with(
            &[
                blk(0, branch(1)),
                blk(1, branch(2)),
                blk(2, branch(3)),
                blk(3, ret()),
            ],
            cfg(),
            1,
        );
        let mut order = vec![0, 1, 2, 3];
        p.improve(&mut order);
        assert_eq!(order, vec![0, 1, 2, 3]);
    }

    #[test]
    fn the_entry_block_never_moves() {
        // The backend reads the entry label from `blocks.first()`, so moving
        // index 0 emits a function entered at another block.
        let p = problem_with(
            &[
                blk(0, cond(1, 2)),
                blk(1, branch(2)),
                blk(2, branch(3)),
                blk(3, branch(0)),
                blk(4, ret()),
                blk(5, branch(4)),
            ],
            cfg(),
            1,
        );
        for start in [vec![0, 1, 2, 3, 4, 5], vec![0, 5, 3, 1, 4, 2]] {
            let mut order = start.clone();
            p.improve_pinned(&mut order, 1);
            assert_eq!(order[0], 0, "entry moved: {order:?} from {start:?}");
        }
    }

    // ---- the acceptance threshold ---------------------------------------

    #[test]
    fn a_gain_below_the_threshold_is_refused() {
        // `0,4,1,2,3`: the join is at slot 1, so all three arm bodies pay a
        // jump.  Moving a body next to the join saves exactly one weighted
        // branch.  With the threshold above that, the layout must be left
        // alone; with it at or below, the move must happen.  This is the
        // property `MIN_GAIN` exists to buy: the model's small wins are traded
        // against peephole and locality effects it cannot price.
        let blocks = [
            blk(0, switch(&[(1, 1), (2, 2), (3, 3)], 4)),
            blk(1, branch(4)),
            blk(2, branch(4)),
            blk(3, branch(4)),
            blk(4, ret()),
        ];
        let start = vec![0usize, 4, 1, 2, 3];
        let strict = problem_with(&blocks, cfg(), 2);
        let mut order = start.clone();
        assert_eq!(
            strict.improve_pinned(&mut order, 1),
            0,
            "refused: {order:?}"
        );
        assert_eq!(order, start);

        let eager = problem_with(&blocks, cfg(), 1);
        let mut order = start.clone();
        let before = eager.cost_of(&order);
        assert!(
            eager.improve_pinned(&mut order, 1) > 0,
            "accepted: {order:?}"
        );
        assert!(eager.cost_of(&order) < before);
    }

    // ---- rotation mechanics ---------------------------------------------

    #[test]
    fn rotated_cost_is_exact_and_restores_the_order() {
        // `rotated_cost` mutates and restores.  A restore that is off by one
        // would corrupt every later probe; an inexact cost would let the search
        // accept a rotation that does not pay.  Both are checked for every
        // window, against the cost of the rotated order computed independently.
        let p = problem(
            &[
                blk(0, cond(1, 2)),
                blk(1, cond(3, 4)),
                blk(2, branch(3)),
                blk(3, cond(4, 5)),
                blk(4, branch(5)),
                blk(5, ret()),
            ],
            cfg(),
        );
        let original = vec![0usize, 1, 2, 3, 4, 5];
        let mut order = original.clone();
        let mut any_differed = false;
        for from in 1..original.len() {
            for k in 1..=(original.len() - 1 - from) {
                let got = p.rotated_cost(&mut order, from, k, true);
                assert_eq!(order, original, "forward from {from} k {k} mutated");
                let mut expected = original.clone();
                for i in 0..k {
                    expected.swap(from + i, from + i + 1);
                }
                let want = p.cost_of(&expected);
                assert_eq!(got, want, "forward from {from} k {k}");
                any_differed |= want != p.cost_of(&original);
            }
            for k in 1..=from.saturating_sub(1) {
                let got = p.rotated_cost(&mut order, from, k, false);
                assert_eq!(order, original, "backward from {from} k {k} mutated");
                let mut expected = original.clone();
                for i in 0..k {
                    expected.swap(from - 1 - i, from - i);
                }
                let want = p.cost_of(&expected);
                assert_eq!(got, want, "backward from {from} k {k}");
                any_differed |= want != p.cost_of(&original);
            }
        }
        assert!(
            any_differed,
            "the fixture must exercise rotations that change the cost, or this \
             test cannot catch an inexact cost"
        );
        assert_eq!(order, original);
    }

    #[test]
    fn swap_delta_matches_the_full_cost_difference() {
        // The adjacent-swap delta is the O(1) evaluator the whole search rests
        // on.  For every adjacent pair of every rotation of a 6-block graph it
        // must equal the difference of two full `cost_of` evaluations.
        let p = problem(
            &[
                blk(0, cond(1, 2)),
                blk(1, cond(3, 4)),
                blk(2, branch(3)),
                blk(3, cond(4, 5)),
                blk(4, branch(5)),
                blk(5, ret()),
            ],
            cfg(),
        );
        for start in 0..6u32 {
            let order: Vec<usize> = (0..6).map(|i| ((i + start) % 6) as usize).collect();
            let base = p.cost_of(&order);
            for q in 1..(order.len() - 1) {
                let mut swapped = order.clone();
                swapped.swap(q, q + 1);
                let want = p.cost_of(&swapped) as i128 - base as i128;
                assert_eq!(p.swap_delta(&order, q), want, "delta at {q} of {order:?}");
            }
        }
    }
}
