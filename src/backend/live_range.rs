//! Linear scan register allocator data structures.
//!
//! Core types:
//! - [`LiveRange`]: live interval plus uses, loop depth, priority, hints, cascade
//! - [`ActiveInterval`]: a range that currently occupies a physical register
//! - [`LinearScanAllocator`]: Poletto–Sarkar scan with loop-aware eviction
//!
//! # Invariants
//!
//! - Program points are dense: one per instruction, then one per terminator,
//!   in block order. [`build_live_ranges`] and [`pgo_point_weights`] share
//!   this numbering.
//! - `LiveRange.uses` is sorted ascending and unique after
//!   [`build_live_ranges`]. [`next_use_after`] / [`LinearScanAllocator::future_uses`]
//!   binary-search it.
//! - SSA use-before-def: every operand use at point `p` precedes the single
//!   definition at `p`. Die-at-birth sharing (`a.end == b.start` and `a`'s
//!   last *recorded* use is at `a.end`) is therefore sound.
//! - The rotation path in [`LinearScanAllocator::find_free_register`] never
//!   applies die-at-birth sharing. Only the hint path does, and only for
//!   emitters that compute into the destination with the operand pre-loaded.
//!   Applying it to every GPR pair produced `or %r9,%r9` in
//!   `sqlite_get_varint` (measured miscompile).
//! - Eviction may not steal a register while a still-active co-holder
//!   conflicts with the incoming range ([`LinearScanAllocator::register_steal_is_safe`]).
//! - Under lifetime-demotion, a spilled value pays a slot access at every
//!   remaining use. There is no reload-at-next-use in this module; that is
//!   a backend / `regalloc.rs` policy.
//!
//! # Spill / eviction cost model
//!
//! Incoming I vs victim V at scan point `I.start`:
//! - `cost(I) = I.uses.len()` — I is not in a register; every use is future
//!   slot traffic if I is demoted.
//! - `cost(V) = |{ u in V.uses | u > I.start }|` — V is in a register *now*;
//!   a use at `I.start` is a register read, not a spill.
//!
//! These two formulas are *supposed* to differ. Unifying them is a bug.

use super::liveness::{
    LiveInterval, for_each_operand_in_instruction, for_each_operand_in_terminator,
    for_each_value_use_in_instruction,
};
use super::regalloc::{PhysReg, RaConfig};
use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::types::IrType;
use crate::ir::intrinsics::IntrinsicOp;
use crate::ir::reexports::{Instruction, IrBinOp, IrFunction, IrUnaryOp, Operand, Terminator};
use std::sync::Arc;

/// Enhanced live interval with priority, uses, and spill weight.
///
/// Extends [`LiveInterval`] with:
/// - `uses`: individual use points within `[start, end]` (sorted, unique)
/// - `loop_depth`: max of def-block depth and hottest use-site depth
/// - `priority`: profile-weighted uses × `10^min(depth, 4)`
/// - `reg_hint`: caller-supplied preferred physical register
/// - `follow_value`: producer whose assigned register we want to inherit
/// - `spill_weight`: `priority / live_span` (higher = more painful to spill)
/// - `cascade`: eviction-chain generation (LLVM RegAllocGreedy lineage)
/// - `segments`: hole-aware live coverage as sorted, disjoint, CLOSED point
///   intervals (RA-05). Empty = no segment data: every conflict test falls
///   back to the fat envelope and the allocator behaves exactly as before
///   this field existed. Populated by `regalloc.rs` for GPR/XMM scans from
///   `liveness.segments` (coalesce-owner unions for phi webs).
/// - `use_weights` / `suffix_cost`: the **position-relative cost model**
///   (see [`LiveRange::remaining_cost`]).
/// - `spans_loop`: the fat envelope covers a natural loop's whole
///   `[header_start, latch_end]` extent — the register is held for the
///   entire loop body, every iteration (phi webs, loop-invariant bases).
///   Set by [`mark_loop_spanning`]; drives the allocator's loop-span
///   admission cap.
#[derive(Debug, Clone)]
pub struct LiveRange {
    pub value_id: u32,
    pub start: u32,
    pub end: u32,
    pub uses: Vec<u32>,
    pub loop_depth: u32,
    pub priority: u64,
    /// Preferred physical register. Honour only if it is in the current
    /// allocation class and [`LiveRange::conflicts_with`] allows the share.
    /// Callers / later passes may populate this; [`build_live_ranges`] does
    /// not (it uses [`LiveRange::follow_value`] instead).
    pub reg_hint: Option<PhysReg>,
    /// Soft register preference (an outgoing call-argument slot). Unlike
    /// `reg_hint` it is no codegen contract: it only steers which FREE
    /// register the range takes, and the range stays an ordinary eviction
    /// and exchange candidate.
    pub reg_pref: Option<PhysReg>,
    /// Producer to follow. Resolved at allocation time: the producer is
    /// defined earlier, so its assignment is already known. Sharing is
    /// accepted only when the producer's final *recorded* use is this
    /// consumer's definition (use-before-def).
    pub follow_value: Option<u32>,
    pub spill_weight: f64,
    /// An interval that won its register by eviction carries
    /// `victim.cascade + 1` and may only be evicted by an interval with
    /// equal or higher cascade. Bounds ping-pong (used by mode 5).
    pub cascade: u32,
    /// Hole-aware live coverage: sorted, disjoint, CLOSED intervals of
    /// program points. Always a subset of `[start, end]`. See the struct doc.
    pub segments: Vec<(u32, u32)>,
    /// Per-use execution frequency, parallel to `uses`.
    ///
    /// `use_weights[i]` is the estimated execution count of the block that
    /// contains `uses[i]` — `10^min(depth(block(uses[i])), 4)` scaled by the
    /// PGO factor of that point. **Not** a single scalar for the whole range:
    /// `priority` multiplies every use by `10^max_depth`, which values a
    /// range with one inner-loop use exactly like a range with twenty.
    /// GCC (`REG_FREQ_FROM_BB`) and LLVM (`MachineBlockFrequencyInfo`) both
    /// weight per use site; this field is that model.
    ///
    /// Empty = no per-use data. Every accessor then degrades to the
    /// unit-weight count, i.e. exactly the pre-existing behaviour, so
    /// hand-built ranges (unit tests, synthetic vector intervals, phase-2b
    /// span ranges) are bit-identical.
    pub use_weights: Vec<u64>,
    pub spans_loop: bool,
    /// When `spans_loop`: the measured peak concurrency of block-local
    /// ranges inside the spanned loop(s) — the number of registers the
    /// admission cap reserves for them. Set by [`mark_loop_spanning`].
    pub span_reserve: u32,
    /// When `spans_loop`: the spill-cost bar below which capping this span
    /// in favour of the loop's block-local ranges pays off — the shorts'
    /// total weighted cost divided by their peak concurrency, i.e. the
    /// traffic one reserved register buys for them. A span whose own
    /// remaining cost exceeds the bar is worth more than that and is left
    /// to the ordinary cost-model path. 0 = no bar (cap by count alone).
    pub span_cost_bar: u64,
    /// True when this range (or, for a coalesced web, any member) has at
    /// least one recorded use point inside a loop extent it spans. A span
    /// without in-loop reads gets zero benefit from holding its register
    /// across the loop — every reload is outside, staged once — so under
    /// the admission cap it is demoted first, before the register-count
    /// check, and its slot goes to spans (or block-local shorts) that do
    /// read in-loop. chacha20_core's two loop-invariant pointer spans sat
    /// on callee-saved registers for the whole 10-round loop while 12
    /// state webs were demoted.
    pub span_has_in_loop_use: bool,
    /// Largest body size (latch_end - header_start, in instruction
    /// positions) among the loop extents this range spans. Demoting a
    /// span whose in-loop reads are exposed costs a reload per read per
    /// iteration; whether that is amortizable depends on how much other
    /// work the loop body contains. Used by the structural admission
    /// cap's arming decision.
    pub span_max_extent_len: u32,
    /// True when EVERY use of this range is an addressing fold point
    /// (GEP/Load/Store base recorded in `folded_at`): the value never
    /// feeds an ALU operand. Such a range's register holds a base that
    /// memory operands consume; it is not part of the loop's
    /// register-bound arithmetic pressure, and spilling it merely moves
    /// the base into an addressing reload. Pressure models and the
    /// span-pressure valve must ignore it: counting fold-only bases as
    /// loop pressure armed the structural cap for zlib_ng_adler32's
    /// foldable byte loads (18 "shorts" that never needed 18 registers)
    /// and demoted its marching pointer for nothing.
    pub fold_only_uses: bool,
    /// True when EVERY use of this range — and of every coalesced web
    /// member — is servable from its spill slot with ZERO extra
    /// instructions: the RHS of an integer compare on x86-64, where both
    /// emitter paths fold the slot directly into the compare
    /// (`cmpq N(%rsp), %rax`; see `emit_int_cmp_insn_typed` arms 1/4 and
    /// `emit_int_cmp_replay_insn`). Distinct from `fold_only_uses`
    /// (addressing bases, whose slot service still pays a pipelined
    /// reload): a slot-operand-only range's memory residency costs exactly
    /// one store at its def. Set by [`mark_loop_spanning`].
    ///
    /// The cost-ratio escape must never fire on such an incoming: the
    /// escape buys register residency for reloads that sit on latency
    /// chains, and a slot-operand-only incoming has none — the steal only
    /// displaces the victim and squeezes the pool for the incoming's whole
    /// remaining life (the rot() shape: the sign-extended loop bound,
    /// priority 20, stole a priority-1 entry web's register at the 16x
    /// escape and cascaded the rotation's e-web through a per-iteration
    /// stack round trip — +4 instructions vs the escape-off allocation,
    /// while the bound itself is free in a slot as a `cmp` memory operand).
    pub slot_operand_only: bool,
    /// In-loop use points per pass (web-wide, max over spanned loops) —
    /// the span's reload density inside the loop it spans. Feeds the
    /// admission ceiling: a span read many times per pass pays that many
    /// spill-reload round-trips (folded loads still pay store-to-load
    /// forwarding latency when the reads sit on the loop's serial chain —
    /// sha256's a..h state, read 6x per pass, measured +16% when demoted),
    /// while a sparsely-read span (chacha20's state words, 1-2x per pass,
    /// reads on independent column chains) amortizes.
    pub span_in_loop_uses: u32,
    /// In-loop use points per pass whose consumer context is
    /// latency-exposed (ALU/compare/call sources rather than folded
    /// addressing bases) — see `mark_loop_spanning`. This is the admission
    /// signal that separates profitable demotion from chain-stalling
    /// demotion: sha256's state words (6 exposed reads on a fully serial
    /// round chain) must keep their registers, chacha20's (1-2 exposed
    /// reads on independent column chains) amortize, fannkuch's array
    /// bases (0 exposed — every read is a GEP/Load fold) demote freely.
    pub span_exposed_uses: u32,
    /// True when the coalesced web is loop-recurrence-carried: some
    /// non-phi member's defining instruction consumes another member of
    /// the same web (`acc2 = Add(acc1, ..)` — arith_loop's accumulators,
    /// sha256's a..h schedule). Demoting such a web places the
    /// spill store → reload on the carried dependence chain itself, where
    /// the store-to-load forwarding latency is paid once per iteration on
    /// the critical path (measured +9.7% arith_loop, +16% sha256 at
    /// reserve 3 before this flag existed). A web whose members are all
    /// defined from NON-member values (chacha20's state: the body computes
    /// through fresh block-local SSA versions, the web only carries the
    /// latch result) amortizes demotion across independent chains.
    ///
    /// The phi itself is exempt from the check: a phi web is by
    /// construction {phi} ∪ {backedge sources}, so the phi's incoming
    /// operands are always members and say nothing about recurrence.
    pub span_recurrence: bool,
    /// True for a value that a copy carries round a loop: a value written
    /// by several copies (what phi elimination makes of a phi) and every
    /// value on a chain of definitions from it back to one of those copies
    /// (`state = state * a + c`: the phi, the product and the sum). Its
    /// slot would sit between one iteration and the next.
    ///
    /// `span_recurrence` says as much of a web, but only of one that spans
    /// a loop, and it does not see the source of a latch copy that kept a
    /// home of its own -- the phi coalescing took no candidate from it, so
    /// it is in no web and in no back-edge pair. This flag is set for every
    /// range of a function with a loop and is read by the recurrence floor
    /// alone, which must not serve one carried chain with the register of
    /// another (see `find_recurrence_floor_victim`).
    pub carried_round_loop: bool,
    /// Set by `mark_loop_spanning` once it has measured this range's
    /// in-loop use profile. Hand-built ranges (tests) leave it false,
    /// which the invariant-demotion gate reads as "not analyzed" and
    /// treats conservatively: the pigeonhole demotion only fires on
    /// profiles that were actually computed, never on an unmeasured
    /// `span_has_in_loop_use == false`.
    pub span_marked: bool,
    /// Suffix sums of `use_weights`: `suffix_cost[i] == Σ_{j≥i} use_weights[j]`,
    /// with a terminating `0`. Length is `use_weights.len() + 1` whenever
    /// `use_weights` is non-empty. Makes [`LiveRange::remaining_cost`] a
    /// binary search plus one index.
    pub suffix_cost: Vec<u64>,
    /// Policy multiplier applied on top of the measured use costs.
    ///
    /// The allocator's policy layer (`regalloc.rs`) boosts values whose real
    /// read frequency is invisible in the IR use chain — folded SIB indices,
    /// GEP bases folded into addressing, coalesce-group leaders. Those
    /// boosts historically only touched `priority`; the cost model needs the
    /// same information, and multiplying is the composable way to express
    /// "this value is read k× more often than the IR shows".
    pub cost_boost: u64,
    /// Number of program points actually covered by `segments` (Σ of
    /// `e - s + 1`). `0` = unknown, use the fat envelope. The *occupied*
    /// length, not the envelope, is the correct denominator for a
    /// density-style spill weight: a value with a huge envelope but a tiny
    /// live coverage barely occupies the register.
    pub occupancy_len: u32,
    /// True when this range (or a coalesced member) is a base of one or more
    /// constant-offset GEP folds: prefer registers in
    /// `LinearScanAllocator::fold_base_regs` (avoiding scratch-excluded regs
    /// such as `%r11`/`%rdx` on x86-64) when one is free.
    pub prefer_fold_base: bool,
}

impl LiveRange {
    /// Create a placeholder range. [`build_live_ranges`] overwrites uses,
    /// priority, hints and spill weight with the real facts.
    pub fn from_interval(interval: LiveInterval, loop_depth: u32) -> Self {
        let loop_weight = loop_depth_weight(loop_depth);
        Self {
            value_id: interval.value_id,
            start: interval.start,
            end: interval.end,
            uses: Vec::new(),
            loop_depth,
            priority: loop_weight,
            reg_hint: None,
            reg_pref: None,
            follow_value: None,
            spill_weight: loop_weight as f64 / live_span(interval.start, interval.end),
            cascade: 0,
            segments: Vec::new(),
            use_weights: Vec::new(),
            suffix_cost: Vec::new(),
            spans_loop: false,
            span_reserve: 0,
            span_cost_bar: 0,
            span_has_in_loop_use: false,
            span_max_extent_len: 0,
            fold_only_uses: false,
            slot_operand_only: false,
            span_in_loop_uses: 0,
            span_exposed_uses: 0,
            span_recurrence: false,
            carried_round_loop: false,
            span_marked: false,
            cost_boost: 1,
            occupancy_len: 0,
            prefer_fold_base: false,
        }
    }

    /// Whether the value is alive at some point of the closed interval
    /// `[from, to]`. A range without hole data is its envelope, which the
    /// caller has tested: it is alive throughout.
    pub(crate) fn alive_within(&self, from: u32, to: u32) -> bool {
        self.segments.is_empty() || self.segments.iter().any(|&(s, e)| s <= to && e >= from)
    }

    /// Install hole-aware live coverage (sorted, disjoint, CLOSED point
    /// intervals). Callers sort/normalize; this only records. Every segment
    /// must lie within `[start, end]` — the interference tests rely on the
    /// fat envelope as a conservative superset for mixed fat/segment pairs.
    pub fn set_segments(&mut self, segments: Vec<(u32, u32)>) {
        self.occupancy_len = segments
            .iter()
            .map(|&(s, e)| e.saturating_sub(s).saturating_add(1))
            .fold(0u32, |a, b| a.saturating_add(b));
        self.segments = segments;
    }

    /// Install `uses` together with their per-site execution frequencies.
    ///
    /// `weights[i]` belongs to `uses[i]` *before* sorting; the pair is sorted
    /// jointly and duplicate points are merged by **summing** their weights
    /// (an instruction reading the same value twice really does pay twice).
    /// Then the suffix-cost prefix table is built.
    pub fn set_uses_weighted(&mut self, uses: Vec<u32>, weights: Vec<u64>) {
        debug_assert_eq!(
            uses.len(),
            weights.len(),
            "set_uses_weighted: uses and weights must be parallel"
        );
        let mut pairs: Vec<(u32, u64)> = uses.into_iter().zip(weights).collect();
        pairs.sort_unstable_by_key(|&(p, _)| p);
        let mut pts: Vec<u32> = Vec::with_capacity(pairs.len());
        let mut wts: Vec<u64> = Vec::with_capacity(pairs.len());
        for (p, w) in pairs {
            if pts.last() == Some(&p) {
                let last = wts.last_mut().expect("pts and wts stay parallel");
                *last = last.saturating_add(w);
            } else {
                pts.push(p);
                wts.push(w);
            }
        }
        self.uses = pts;
        self.rebuild_cost_table(wts);
    }

    /// Recompute `suffix_cost` from `weights` (which becomes `use_weights`).
    fn rebuild_cost_table(&mut self, weights: Vec<u64>) {
        let n = weights.len();
        let mut suffix = vec![0u64; n + 1];
        for i in (0..n).rev() {
            suffix[i] = suffix[i + 1].saturating_add(weights[i]);
        }
        self.use_weights = weights;
        self.suffix_cost = suffix;
    }

    /// Weighted cost of every use **strictly after** `pos`.
    ///
    /// This is the quantity a spill decision at scan position `pos` actually
    /// trades away: uses at or before `pos` are sunk cost, already paid as
    /// register reads. Comparing two ranges by their *global* totals (what
    /// `priority` does) systematically over-protects a victim whose uses are
    /// nearly all behind the scan point — the exact pathology the repo
    /// previously papered over with a bolted-on "zero-future-use dead
    /// victim" override (measured, reverted twice: see the note on
    /// `select_evict_victim`). Making the cost *position-relative* subsumes
    /// that special case inside one consistent order.
    ///
    /// Falls back to the unweighted future-use count when no per-use data is
    /// attached, so unenriched ranges behave exactly as before.
    pub fn remaining_cost(&self, pos: u32) -> u64 {
        debug_assert_uses_sorted(&self.uses);
        let i = self.uses.partition_point(|&u| u <= pos);
        if self.suffix_cost.len() == self.uses.len() + 1 {
            self.suffix_cost[i]
        } else {
            (self.uses.len() - i) as u64
        }
    }

    /// Weighted cost of every use in the range (the `pos = 0`-exclusive
    /// total). Equals `uses.len()` when no per-use data is attached.
    pub fn total_cost(&self) -> u64 {
        if let Some(&total) = self.suffix_cost.first() {
            if self.suffix_cost.len() == self.uses.len() + 1 {
                return total;
            }
        }
        self.uses.len() as u64
    }

    /// The value the allocator loses by demoting this range at `pos`:
    /// the remaining weighted use cost, scaled by the policy multiplier.
    ///
    /// Saturating so a pathological boost cannot wrap into a *low* cost and
    /// make a hot value look free to spill.
    pub fn spill_cost_at(&self, pos: u32) -> u64 {
        self.remaining_cost(pos)
            .saturating_mul(self.cost_boost.max(1))
    }

    /// Multiply the policy cost boost (see [`LiveRange::cost_boost`]).
    /// Idempotent-safe under repeated calls only in the sense that the
    /// caller decides the factor; the allocator never calls this twice for
    /// the same reason.
    pub fn boost_cost(&mut self, factor: u64) {
        self.cost_boost = self.cost_boost.saturating_mul(factor.max(1));
    }

    /// Number of program points this range actually occupies a register for.
    /// Segment coverage when known, the fat envelope otherwise.
    pub fn occupied_points(&self) -> u32 {
        if self.occupancy_len > 0 {
            self.occupancy_len
        } else {
            self.end.saturating_sub(self.start).saturating_add(1)
        }
    }

    /// Install `uses`, enforcing the sorted+unique invariant that the
    /// binary-search helpers depend on.
    ///
    /// Drops any attached per-use cost table: the new use list invalidates
    /// it, and a stale parallel array would silently mis-price the range.
    /// Callers that have frequencies should use
    /// [`LiveRange::set_uses_weighted`].
    pub fn set_uses(&mut self, mut uses: Vec<u32>) {
        uses.sort_unstable();
        uses.dedup();
        self.uses = uses;
        self.use_weights.clear();
        self.suffix_cost.clear();
    }

    /// Recalculate spill weight from the current priority and span.
    pub fn calculate_spill_weight(&mut self) {
        self.spill_weight = self.priority as f64 / live_span(self.start, self.end);
    }

    /// Half-open overlap test against `[start, end)`.
    pub fn overlaps(&self, start: u32, end: u32) -> bool {
        self.start < end && start < self.end
    }

    /// True iff the last recorded use sits exactly at `point`.
    ///
    /// Ends extended by liveness (live-through, GEP-fold bases, F128 source
    /// pointers, …) are *not* recorded uses; those ranges stay conservative
    /// in [`LiveRange::conflicts_with`].
    #[inline]
    fn last_use_is_at(&self, point: u32) -> bool {
        self.uses.last() == Some(&point)
    }

    /// Whether `self` and `other` may **not** share one physical register.
    ///
    /// Ranges conflict when their live-point sets intersect, except the
    /// use-before-def adjacency: if `self` dies exactly where `other` is
    /// born *and* `self` is genuinely used at that point, the read precedes
    /// the write and they may coalesce. An artificially extended end fails
    /// [`LiveRange::last_use_is_at`] and never shares.
    #[inline]
    pub fn conflicts_with(&self, other: &LiveRange) -> bool {
        if self.start > other.end || other.start > self.end {
            return false;
        }
        if self.end == other.start && self.last_use_is_at(self.end) {
            return false;
        }
        if other.end == self.start && other.last_use_is_at(other.end) {
            return false;
        }
        true
    }

    /// Hole-aware generalization of [`LiveRange::conflicts_with`] (RA-05).
    ///
    /// Two ranges conflict when any live segment of one properly covers a
    /// live point of the other, except the use-before-def adjacency: a
    /// single shared point `p` (one coverage ending at `p`, the other
    /// starting at `p`) is not a conflict when the dying side's last
    /// *recorded* use is exactly `p` — the read at `p` precedes the other's
    /// def at `p` within the same instruction. This is the same rule the
    /// fat test applies at whole-envelope granularity; segment coverage
    /// only removes phantom conflicts inside holes (points where liveness
    /// proved the value dead on every path).
    ///
    /// When either side has no segment data the fat envelopes are used as
    /// single-segment coverage, which reproduces [`LiveRange::conflicts_with`]
    /// exactly (both sides fat pairs are routed through the original test so
    /// existing behavior is bit-identical).
    pub fn conflicts_with_segments(&self, other: &LiveRange) -> bool {
        if self.segments.is_empty() && other.segments.is_empty() {
            return self.conflicts_with(other);
        }
        // Materialize fat coverage for whichever side lacks segments; a
        // stack array keeps this allocation-free.
        let fat_a = [(self.start, self.end)];
        let fat_b = [(other.start, other.end)];
        let a: &[(u32, u32)] = if self.segments.is_empty() {
            &fat_a
        } else {
            &self.segments
        };
        let b: &[(u32, u32)] = if other.segments.is_empty() {
            &fat_b
        } else {
            &other.segments
        };
        let (mut ai, mut bi) = (0usize, 0usize);
        while ai < a.len() && bi < b.len() {
            let (sa, ea) = a[ai];
            let (sb, eb) = b[bi];
            if sa <= eb && sb <= ea {
                // Shared closed span [max(sa,sb), min(ea,eb)].
                let shared_start = sa.max(sb);
                let shared_end = ea.min(eb);
                if shared_end > shared_start {
                    return true;
                }
                // Exactly one shared point: the use-before-def adjacency.
                // Legal only when the dying side's globally last recorded use
                // is that point (the read precedes the other side's def
                // within the same instruction). A side that merely has a
                // segment boundary there (live-through a hole, reviving
                // later) keeps its value in this register across the hole
                // and must not be clobbered.
                if ea == sb {
                    // A handoff is valid only at the dying owner's global
                    // death and the arriving owner's global birth. At an
                    // internal hole boundary, keep the register reserved:
                    // SharerLiveIndex must not evict a value that becomes
                    // live again after the hole.
                    if ai + 1 != a.len() || bi != 0 || !self.last_use_is_at(ea) {
                        return true;
                    }
                } else if eb == sa {
                    if bi + 1 != b.len() || ai != 0 || !other.last_use_is_at(eb) {
                        return true;
                    }
                } else {
                    // Both segments end at the shared point (degenerate
                    // zero-width coverage); build_segments never produces
                    // this. Fail closed.
                    return true;
                }
            }
            if ea <= eb {
                ai += 1;
            } else {
                bi += 1;
            }
        }
        false
    }
}

/// Inclusive live-span length. Inverted intervals do not underflow.
#[inline]
fn live_span(start: u32, end: u32) -> f64 {
    end.saturating_sub(start).saturating_add(1).max(1) as f64
}

/// `10^min(depth, 4)`. Cap keeps the ranking strict: depths 5+ must not
/// collapse into one saturated weight and flatten eviction.
#[inline]
pub(crate) fn loop_depth_weight(loop_depth: u32) -> u64 {
    10u64.pow(loop_depth.min(4) as u32)
}

/// Set [`LiveRange::slot_operand_only`] on every range whose uses (and, for
/// a web leader, every merged member's uses) are all servable from the
/// spill slot with zero instructions. `members_of` maps a web leader to its
/// merged members; `meta_uses` is the [`RangeMetadata::uses`] map the
/// ranges were cut from. Shared by the GPR scan (via
/// [`mark_loop_spanning`]) and the x86-64 XMM scan.
pub(crate) fn mark_slot_operand_only(
    ranges: &mut [LiveRange],
    func: &IrFunction,
    members_of: &FxHashMap<u32, Vec<u32>>,
    meta_uses: &FxHashMap<u32, Vec<u32>>,
) {
    // SLOT-OPERAND CLASSIFICATION — `mark_loop_spanning` runs it
    // unconditionally, before its loop bail-out: the cost-ratio escape in
    // `select_evict_victim` runs in every function, loop-free ones
    // included, and it must not fire on behalf of an incoming whose every
    // remaining use is servable from its spill slot with ZERO
    // instructions; the free-victim rank there relies on the same flag.
    // Two such use contexts exist, both x86-64: the RHS of an integer
    // compare, where both emitter paths fold the slot directly into the
    // compare (`cmpq N(%rsp), %rax` — `emit_int_cmp_insn_typed` arms 1/4
    // and `emit_int_cmp_replay_insn`), and the scalar FP binop operand
    // positions described below.
    //
    // This is deliberately NOT conflated with `folded_at` (addressing
    // bases, whose slot service still pays a pipelined reload that feeds
    // pressure models): a slot-operand-only range's memory residency costs
    // exactly one store at its def, so register residency buys it nothing
    // and a steal on its behalf only displaces the victim and squeezes the
    // pool for the incoming's whole remaining life. Alloca-derived
    // operands are excluded — an alloca's home slot holds the OBJECT's
    // bytes, not the address value, so the emitter's fold arms (is_alloca
    // guard) reload them.
    let slot_direct_enabled =
        crate::common::types::target_elf_machine() == crate::backend::elf::EM_X86_64;
    if slot_direct_enabled {
        let mut alloca_dests: FxHashSet<u32> = FxHashSet::default();
        let mut slot_direct_at: FxHashMap<u32, FxHashSet<u32>> = FxHashMap::default();
        for block in &func.blocks {
            for inst in &block.instructions {
                if let Instruction::Alloca { dest, .. } = inst {
                    alloca_dests.insert(dest.0);
                }
            }
        }
        // Scalar FP binops (x86-64 SSE/AVX). `emit_float_binop` serves a
        // slot-homed operand as the instruction's memory source with zero
        // extra instructions in exactly two positions: the RHS of
        // add/sub/mul/div (`vsubsd N(%rsp), %xmmL, %xmmD`, and the
        // spilled-dest fallback's `subsd N(%rsp), %xmm0`) and the LHS of a
        // commutative add/mul (swapped into the src2 position). A
        // non-commutative LHS is staged with a load, and `x op x` stages x
        // once, so neither qualifies. A multiply that may be contracted
        // into its single add/sub user (`emit_fused_fma`) loads both
        // operands into registers (`movsd N(%rsp), %xmm1; vfmadd231sd
        // %xmm1, ...`), so its operands are excluded conservatively.
        let fp_scalar = |ty: &IrType| matches!(ty, IrType::F32 | IrType::F64);
        let mut use_count: FxHashMap<u32, u32> = FxHashMap::default();
        let mut fp_addsub_operand: FxHashSet<u32> = FxHashSet::default();
        for block in &func.blocks {
            for inst in &block.instructions {
                // Every use: operand positions plus bare-`Value` positions
                // (pointers, GEP bases) -- the two walkers are disjoint.
                for_each_operand_in_instruction(inst, |o| {
                    if let Operand::Value(v) = o {
                        *use_count.entry(v.0).or_insert(0) += 1;
                    }
                });
                for_each_value_use_in_instruction(inst, |v| {
                    *use_count.entry(v.0).or_insert(0) += 1;
                });
                if let Instruction::BinOp {
                    op: IrBinOp::Add | IrBinOp::Sub,
                    lhs,
                    rhs,
                    ty,
                    ..
                } = inst
                {
                    if fp_scalar(ty) {
                        for o in [lhs, rhs] {
                            if let Operand::Value(v) = o {
                                fp_addsub_operand.insert(v.0);
                            }
                        }
                    }
                }
            }
            for_each_operand_in_terminator(&block.terminator, |o| {
                if let Operand::Value(v) = o {
                    *use_count.entry(v.0).or_insert(0) += 1;
                }
            });
        }
        {
            // Dense point numbering of `collect_range_metadata` (one point
            // per instruction, one for the block terminator) so the map
            // aligns with `meta_uses` by construction.
            let mut point = 0u32;
            for block in &func.blocks {
                for inst in &block.instructions {
                    if let Instruction::Cmp {
                        rhs: Operand::Value(rv),
                        ty,
                        ..
                    } = inst
                    {
                        // Integer widths the emitter serves from a slot
                        // with the width-matched mnemonic (cmpb..cmpq);
                        // I128 compares take the multi-instruction
                        // emit_i128_cmp path and must not be classified.
                        if ty.is_integer() && ty.size() <= 8 && !alloca_dests.contains(&rv.0) {
                            slot_direct_at.entry(point).or_default().insert(rv.0);
                        }
                    }
                    if let Instruction::BinOp {
                        dest,
                        op,
                        lhs,
                        rhs,
                        ty,
                    } = inst
                    {
                        let arith = matches!(
                            op,
                            IrBinOp::Add
                                | IrBinOp::Sub
                                | IrBinOp::Mul
                                | IrBinOp::SDiv
                                | IrBinOp::UDiv
                        );
                        let may_contract = *op == IrBinOp::Mul
                            && use_count.get(&dest.0) == Some(&1)
                            && fp_addsub_operand.contains(&dest.0);
                        if fp_scalar(ty) && arith && !may_contract {
                            let same = matches!((lhs, rhs),
                                (Operand::Value(l), Operand::Value(r)) if l.0 == r.0);
                            if !same {
                                if let Operand::Value(rv) = rhs {
                                    slot_direct_at.entry(point).or_default().insert(rv.0);
                                }
                                if matches!(op, IrBinOp::Add | IrBinOp::Mul) {
                                    if let Operand::Value(lv) = lhs {
                                        slot_direct_at.entry(point).or_default().insert(lv.0);
                                    }
                                }
                            }
                        }
                    }
                    point = point.saturating_add(1);
                }
                point = point.saturating_add(1);
            }
        }
        let all_slot_direct = |vid: u32, uses: &[u32]| {
            !uses.is_empty()
                && uses
                    .iter()
                    .all(|u| slot_direct_at.get(u).is_some_and(|s| s.contains(&vid)))
        };
        for range in ranges.iter_mut() {
            let mut slot_direct = all_slot_direct(range.value_id, &range.uses);
            // Web-wide: a coalesced member with any latency-exposed (or
            // unknown) use disqualifies the leader exactly as it does for
            // the in-loop-use flag below — merged members own no range of
            // their own, so their uses are read from `meta_uses`.
            if slot_direct {
                if let Some(members) = members_of.get(&range.value_id) {
                    for &m in members {
                        let m_ok = meta_uses.get(&m).is_some_and(|us| all_slot_direct(m, us));
                        if !m_ok {
                            slot_direct = false;
                            break;
                        }
                    }
                }
            }
            range.slot_operand_only = slot_direct;
        }
    }
}

/// Flag ranges whose fat envelope covers a whole natural loop extent
/// (`[header_start, latch_end]`, see `LivenessResult::loop_extents`).
///
/// Such a range occupies its register for the entire loop body on every
/// iteration; a block-local range only occupies its few instructions. The
/// distinction is what the loop-span admission cap trades on: when
/// loop-spanning ranges outnumber the capped pool, excess ones spill at
/// admission so the short ranges do not lose every register to them.
///
/// `meta_uses` is [`RangeMetadata::uses`] for this function — the *same* map the
/// ranges' own `uses` were cut from in `build_live_ranges_with_config`. It is
/// used to give merged coalesce members the in-extent accounting they cannot get
/// from a range of their own; sharing the source is what makes the two sides of
/// the web-wide sum comparable. Pass the map through rather than re-deriving it:
/// a second walk risks drifting from this numbering.
///
/// `web_inloop_use` enables that supply (kill switch `CCC_NO_WEB_INLOOP_USE=1`,
/// plumbed as `RaConfig::no_web_inloop_use`). With it off the flag is derived
/// from each range's own `uses` alone — the historical behaviour, which silently
/// under-counts every web whose leader is a cold preheader definition.
pub(crate) fn mark_loop_spanning(
    ranges: &mut [LiveRange],
    loop_extents: &[(u32, u32)],
    coalesce_member_of: &FxHashMap<u32, u32>,
    func: &IrFunction,
    meta_uses: &FxHashMap<u32, Vec<u32>>,
    web_inloop_use: bool,
    phi_backedges: &[(u32, u32)],
) {
    mark_loop_spanning_with_copy_policy(
        ranges,
        loop_extents,
        coalesce_member_of,
        func,
        meta_uses,
        web_inloop_use,
        phi_backedges,
        false,
    );
}

/// Preserve conditional dependencies only for the sparse call-spanning policy.
/// Ordinary functions retain their measured allocation and recurrence pricing.
pub(crate) fn mark_loop_spanning_with_copy_policy(
    ranges: &mut [LiveRange],
    loop_extents: &[(u32, u32)],
    coalesce_member_of: &FxHashMap<u32, u32>,
    func: &IrFunction,
    meta_uses: &FxHashMap<u32, Vec<u32>>,
    web_inloop_use: bool,
    phi_backedges: &[(u32, u32)],
    preserve_conditional_copies: bool,
) {
    // Web leader -> members (built once, used by the unconditional
    // slot-operand classification below and the extent pass after it).
    let mut members_of: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    for (&member, &owner) in coalesce_member_of {
        if member != owner {
            members_of.entry(owner).or_default().push(member);
        }
    }
    mark_slot_operand_only(ranges, func, &members_of, meta_uses);
    // Nothing below is reachable without a loop, and the two IR walks that
    // follow are O(instructions): bail out before paying for them. (`folded_at`,
    // `def_uses` and the per-range pass all feed only the extent loop.)
    if loop_extents.is_empty() {
        return;
    }
    // Def instruction per value id, and the set of operands each def
    // consumes, for the recurrence test below.
    let mut def_uses: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    let mut def_is_phi: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            let Some(dest) = inst.dest() else { continue };
            let mut ops: Vec<u32> = Vec::new();
            for_each_operand_in_instruction(inst, |op| {
                if let Operand::Value(v) = op {
                    ops.push(v.0);
                }
            });
            for_each_value_use_in_instruction(inst, |v| ops.push(v.0));
            if matches!(inst, Instruction::Phi { .. }) {
                def_is_phi.insert(dest.0);
            }
            if preserve_conditional_copies {
                // A last textual entry/constant Copy must not hide an
                // arithmetic backedge of the sparse conditional state.
                def_uses.entry(dest.0).or_default().extend(ops);
            } else {
                def_uses.insert(dest.0, ops);
            }
        }
    }
    let carried_round_loop = values_carried_round_loop(func, &def_uses, &def_is_phi);
    // (point -> vids consumed there as the folding-friendly address or
    // base of the access itself). Every other use context — ALU source,
    // compare operand, select arm, call argument, phi materialization —
    // is latency-exposed: the spilled reload's store-to-load forwarding
    // delay lands on the dependence chain that consumes the value, while
    // an addressing base folds into the memory access and its reload
    // overlaps the load pipeline.
    let mut folded_at: FxHashMap<u32, FxHashSet<u32>> = FxHashMap::default();
    {
        let mut point = 0u32;
        for block in &func.blocks {
            for inst in &block.instructions {
                let folded: Option<u32> = match inst {
                    Instruction::GetElementPtr { base, .. } => Some(base.0),
                    Instruction::Load { ptr, .. } => Some(ptr.0),
                    Instruction::Store { ptr, .. } => Some(ptr.0),
                    Instruction::AtomicLoad {
                        ptr: Operand::Value(v),
                        ..
                    }
                    | Instruction::AtomicStore {
                        ptr: Operand::Value(v),
                        ..
                    } => Some(v.0),
                    _ => None,
                };
                if let Some(vid) = folded {
                    folded_at.entry(point).or_default().insert(vid);
                }
                point = point.saturating_add(1);
            }
            point = point.saturating_add(1);
        }
    }
    // Per loop: the peak number of simultaneously-live BLOCK-LOCAL ranges
    // (born and dying strictly inside the loop). That is exactly how many
    // registers the loop's short ranges can profitably use — they expire
    // within a few instructions and the same register then serves the next
    // one, so the peak, not the count, is the requirement. A loop whose
    // body has no short-range pressure (the working set is loop-carried
    // state, e.g. arith_loop's 32 live-out ints) measures a peak near zero
    // and its spans keep the pool, which is what makes the cap safe to
    // leave on universally.
    // Fold-only ranges: every use is an addressing fold point. Computed
    // before the peaks pass because pressure must exclude them (a base
    // consumed exclusively by memory operands is not register-bound
    // arithmetic pressure; its spill becomes an addressing reload).
    let mut fold_only: FxHashSet<u32> = FxHashSet::default();
    for r in ranges.iter() {
        let mut all_uses_folded = !r.uses.is_empty();
        for &u in &r.uses {
            if !folded_at
                .get(&u)
                .is_some_and(|vids| vids.contains(&r.value_id))
            {
                all_uses_folded = false;
                break;
            }
        }
        if all_uses_folded {
            fold_only.insert(r.value_id);
        }
    }
    let mut peaks: Vec<u32> = Vec::with_capacity(loop_extents.len());
    // Per extent: peak concurrency AND the shorts' total weighted cost —
    // the latter prices what one reserved register buys for them (their
    // cost divided by their peak). A span is only demoted in their favour
    // when it is worth less than that.
    let mut bars: Vec<u64> = Vec::with_capacity(loop_extents.len());
    for &(header_start, latch_end) in loop_extents {
        let mut events: Vec<(u32, i32)> = Vec::new();
        let mut shorts_cost = 0u64;
        for r in ranges.iter() {
            if r.start >= header_start && r.end <= latch_end {
                // Fold-only bases (every use an addressing fold) are not
                // register-bound pressure: a spill turns them into an
                // addressing reload, not a dependence-chain stall, and
                // their consumers can often absorb the slot directly.
                // Counting them made adler32's unrolled byte loads look
                // like 18 registers of demand.
                if fold_only.contains(&r.value_id) {
                    continue;
                }
                // Segment-aware concurrency: the allocator assigns by
                // real live segments (RA-05), not fat envelopes, and a
                // peak computed on fat envelopes wildly overcounts
                // interleaved short lifetimes — an unrolled
                // load-add-chain's 16 byte temporaries share registers
                // through their holes and never occupy 16 registers at
                // once, but their envelopes all overlap the loop body
                // (zlib_ng_adler32 measured a fake peak of 18 against a
                // 14-register pool, arming the structural cap for
                // nothing). Fat ranges (no segment data) contribute
                // their whole envelope, exactly as before.
                if r.segments.is_empty() {
                    events.push((r.start, 1));
                    events.push((r.end.saturating_add(1), -1));
                } else {
                    for &(seg_start, seg_end) in &r.segments {
                        if seg_start >= header_start && seg_end <= latch_end {
                            events.push((seg_start, 1));
                            events.push((seg_end.saturating_add(1), -1));
                        }
                    }
                }
                shorts_cost = shorts_cost.saturating_add(r.total_cost());
            }
        }
        events.sort_unstable();
        let mut live = 0i32;
        let mut peak = 0i32;
        for (_, delta) in events {
            live += delta;
            peak = peak.max(live);
        }
        let peak = peak.max(0) as u32;
        peaks.push(peak);
        bars.push(shorts_cost.saturating_div(peak.max(1) as u64).max(1));
    }
    // A range that covers a whole loop extent holds its register for the
    // entire body; its reserve is the (max) measured peak of the loops it
    // spans. Nested loops: the outer extent's strictly-inside set includes
    // the inner loop's short ranges, so the outer span's reserve is at
    // least the inner pressure — conservative in the right direction.
    // Web-wide use-point list per leader: a phi web's reads are recorded on
    // the members' ranges, so the leader's own `uses` under-count it.
    // (`members_of` was built above the loop bail-out, alongside the
    // unconditional slot-operand classification.)
    // Per value id: does its own range have a use inside ANY measured loop
    // extent, and how many of its uses fall inside the extents? Computed
    // once up front (read-only pass) so the mutation loop below can ask
    // about web members without re-borrowing `ranges`.
    let mut uses_in_extents: FxHashMap<u32, u32> = FxHashMap::default();
    let mut exposed_in_extents: FxHashMap<u32, u32> = FxHashMap::default();
    // Merged coalesce members with at least one read inside a measured extent.
    // Kept apart from the two count maps on purpose: these feed a boolean, not
    // the cap's counts.
    let mut member_in_extent: FxHashSet<u32> = FxHashSet::default();
    for r in ranges.iter() {
        let mut n = 0u32;
        let mut exposed = 0u32;
        let mut last_point: Option<u32> = None;
        for &u in &r.uses {
            let folded_here = folded_at
                .get(&u)
                .is_some_and(|vids| vids.contains(&r.value_id));
            if loop_extents.iter().any(|&(hs, le)| u >= hs && u <= le) {
                n += 1;
                if last_point != Some(u) && !folded_here {
                    exposed += 1;
                }
            }
            last_point = Some(u);
        }
        if n > 0 {
            uses_in_extents.insert(r.value_id, n);
            exposed_in_extents.insert(r.value_id, exposed);
        }
    }
    // Merged members: does any of them get read inside an extent the LEADER
    // spans? That is a boolean question and it is the one the supply answers.
    //
    // A coalesced member is merged into its leader's interval and owns no
    // `LiveRange`, so the per-range pass above never sees its reads. That is
    // precisely the case the aggregation below is documented to handle — "the
    // member map carries the web-wide in-loop-use flag: a leader's own `uses`
    // under-count a phi web exactly the way its priority does" — and without
    // this supply the sum adds nothing for every merged member, degrading the
    // flag to "does the LEADER have an in-extent use". For a phi web led by a
    // cold preheader definition — the shape every loop-carried recurrence has —
    // that is always false, so the in-loop-USELESS-span demotion rule fired on
    // the hottest values in the loop. Measured on `sha256_transform`: the
    // recurrence words `a` and `e` are `leader=v166 members=[166,389]`
    // (`Load state[0]`) and `leader=v182 members=[182,392]` (`Load state[4]`),
    // each reloaded seven times per iteration — 14 of the round loop's 15
    // memory operations on two slots.
    //
    // Two details matter:
    //
    // * The points come from `meta_uses`, the map the leaders' `uses` were cut
    //   from, so the numbering cannot drift. It also carries terminator uses
    //   (recorded at the block-end point), which a hand-rolled instruction walk
    //   omits — and the block-end point is exactly `loop_extents`' latch end, so
    //   a value read only by a loop's terminating branch is in-extent. Proven by
    //   `mark_loop_spanning_member_terminator_use_supplies_the_flag`, which fails
    //   against a terminator-blind mutant.
    // * A leader's `uses` are clipped to its range envelope. A member has no
    //   envelope, and borrowing the leader's would be redundant: this is only
    //   read when the leader `spans` an extent, which means
    //   `start <= header_start && end >= latch_end`, i.e. the extent lies wholly
    //   inside the leader's envelope, so every in-extent point is in-envelope.
    //
    // What the supply deliberately does NOT do is feed the cap's use COUNTS
    // (`span_in_loop_uses` / `span_exposed_uses`); see the aggregation below for
    // the measured reason. Because a boolean is all that is needed, the member
    // walk stops at the first in-extent point instead of tallying, and no dedup
    // or fold attribution is required on this side.
    //
    // Members that DO own a range are skipped: their entry already came from
    // `range.uses`, and recomputing it from unclipped points would change
    // existing behaviour. This touches span flags only — never `LiveRange::uses`
    // or `priority`, because inflating a web's priority in the main scan waves
    // reorders the whole allocation and is a measured negative (expat -30%,
    // adler32 -23%, arith_loop -12%, sha256_transform -56%).
    if web_inloop_use && !coalesce_member_of.is_empty() {
        let has_range: FxHashSet<u32> = ranges.iter().map(|r| r.value_id).collect();
        for &member in coalesce_member_of.keys() {
            // A member that owns a range was already accounted for by the
            // per-range pass above. `uses_in_extents` only ever receives
            // `r.value_id` for `r` in `ranges`, so its keys are a subset of
            // `has_range` and no separate membership test is needed.
            if has_range.contains(&member) {
                continue;
            }
            let Some(points) = meta_uses.get(&member) else {
                continue;
            };
            if points
                .iter()
                .any(|&u| loop_extents.iter().any(|&(hs, le)| u >= hs && u <= le))
            {
                member_in_extent.insert(member);
            }
        }
    }
    // Per-WEB resolution of the boolean, keyed by coalesce owner.
    //
    // The supply above answers "does this web have a read inside an extent?".
    // Asking it only through `members_of.get(range.value_id)` makes the answer
    // depend on WHICH member of the web happens to own the range being marked:
    // an owner's range heard about its members, but a member that owns a range
    // of its own heard about nobody, so two ranges of one web could disagree
    // about a property that is physically shared -- coalesced members occupy one
    // register, so a hot reload either happens for the whole web or not at all.
    // Resolve the flag once per web and let every range in it read the same
    // answer. Ranges that belong to no web are simply absent from this map and
    // keep falling back to their own count, so nothing widens for them.
    // "Does value `v` get read inside any measured extent?" A member that owns a
    // range is answered by `uses_in_extents`; a merged member by
    // `member_in_extent`. Shared by the web precompute and the per-range lookup
    // below so the two can never drift.
    let has_extent_use = |v: u32| -> bool {
        member_in_extent.contains(&v) || uses_in_extents.get(&v).copied().unwrap_or(0) > 0
    };
    let mut web_in_loop_use_of: FxHashMap<u32, bool> = FxHashMap::default();
    if web_inloop_use {
        for (&owner, members) in members_of.iter() {
            let flag = has_extent_use(owner) || members.iter().any(|&m| has_extent_use(m));
            web_in_loop_use_of.insert(owner, flag);
        }
    }
    for range in ranges.iter_mut() {
        let mut spans = false;
        let mut reserve = 0u32;
        let mut bar = 0u64;
        let mut max_extent_len = 0u32;
        let mut in_loop_use = false;
        for (((header_start, latch_end), peak), b) in loop_extents.iter().zip(&peaks).zip(&bars) {
            // The envelope covers the loop, and the value is alive somewhere
            // in it. A value that is alive only on a way round the loop --
            // defined ahead of it and read behind it in the layout, the loop
            // on no path between the two -- holds no register while the
            // loop runs: the scan tests interference on the segments, so
            // the loop's own values take its register for the length of
            // the hole. Counted as a span it was demoted before anything
            // else (it has no read in the loop).
            if range.start <= *header_start
                && range.end >= *latch_end
                && range.alive_within(*header_start, *latch_end)
            {
                spans = true;
                reserve = reserve.max(*peak);
                bar = bar.max(*b);
                max_extent_len = max_extent_len.max(latch_end.saturating_sub(*header_start));
            }
        }
        // Two different questions are asked about a span, and they must not
        // share one number.
        //
        // (a) "Would demoting this web stage a HOT reload?" — a boolean, and it
        //     is WEB-WIDE by physics: coalesced members share one register, so a
        //     read of any member inside an extent the leader spans becomes a hot
        //     reload if the web is demoted. The in-loop-useless demotion sites
        //     gate on this, and getting it wrong is what reloaded
        //     `sha256_transform`'s recurrence words `a` and `e` seven times per
        //     iteration each (measured +3.68% median / +3.92% min when fixed).
        //
        // (b) "How much latency-exposed in-loop traffic does THIS RANGE carry?"
        //     — the counts the admission cap thresholds against
        //     MAX_SPAN_EXPOSED_USES. These stay PER-RANGE, as calibrated
        //     (2026-09-08: chacha20's ARX webs cost 11-21 against
        //     zlib_ng_adler32's 110-1100).
        //
        // Making (b) web-wide too was implemented and measured, and it is a large
        // negative — the single worst regression this fix produced anywhere in
        // the corpus. On lz4_compress it lifts `main`'s v212 (remcost 100,
        // exposed 1 -> 3, recur=false) out of `worth_capping`, so the cap stops
        // demoting it; the pressure is then handed to the span-pressure valve,
        // which picks v133 (remcost 1110) — an 11x more expensive victim, chosen
        // on a future-use count with no cost term. Net: +4 frame refs inside the
        // hot loop and 40.53% slower at IDENTICAL instruction count (251 insns
        // both arms), median and min in agreement, sign-test p=0.0000.
        // `mark_loop_spanning_member_uses_do_not_inflate_the_cap_counts` pins it.
        //
        // The cap is not wrong about v212 — a web-wide count really does mean
        // three hot reloads per iteration. The defect it exposes is that a veto
        // with no replacement policy hands victim selection to a cost-blind
        // selector. Making the valve cost-aware is the real fix and is tracked
        // separately (see FOLLOWUP-2026-09-11-valve-cost-blindness); it changes
        // core RA victim selection, whose whole measured history (chacha20,
        // adler32, glibc_memcmp) would have to be re-derived, so it is not
        // bundled into this change.
        let in_loop_uses = uses_in_extents.get(&range.value_id).copied().unwrap_or(0);
        let exposed_uses = exposed_in_extents
            .get(&range.value_id)
            .copied()
            .unwrap_or(0);
        // (a), web-wide: this range's own reads, or any web-mate's. A member
        // that owns a range is accounted for in `uses_in_extents`; a merged
        // member is in `member_in_extent`; and the union over the whole web was
        // precomputed above so a member's range gets the same answer its owner
        // would (F3 -- the lookup used to be owner-only).
        //
        // Monotone by construction, not by measurement: the answer is the OR of
        // this range's own reads, the web it belongs to (via its coalesce
        // owner), and -- retained deliberately -- the members it owns itself.
        // The third term is redundant whenever `coalesce_member_of` is flattened
        // to roots, which it is today; keeping it means a value that is BOTH an
        // owner and a member can never see its sub-web dropped, so the fix can
        // only ever widen the flag and can never narrow it. Verified
        // output-neutral across all 805 corpus TUs.
        let mut web_in_loop_use = in_loop_uses > 0 || has_extent_use(range.value_id);
        if !web_in_loop_use {
            let owner = coalesce_member_of
                .get(&range.value_id)
                .copied()
                .unwrap_or(range.value_id);
            web_in_loop_use = web_in_loop_use_of.get(&owner).copied().unwrap_or(false);
        }
        if !web_in_loop_use {
            if let Some(members) = members_of.get(&range.value_id) {
                web_in_loop_use = members.iter().any(|&m| has_extent_use(m));
            }
        }
        if !in_loop_use {
            in_loop_use = web_in_loop_use;
        }
        // Recurrence test: does any non-phi member's def consume a member?
        let mut recurrence = false;
        {
            let mut members: Vec<u32> = vec![range.value_id];
            if let Some(ms) = members_of.get(&range.value_id) {
                members.extend_from_slice(ms);
            }
            for &m in &members {
                if def_is_phi.contains(&m) {
                    continue;
                }
                if let Some(ops) = def_uses.get(&m) {
                    if ops.iter().any(|o| members.contains(o)) {
                        recurrence = true;
                        break;
                    }
                }
            }
            // Phi-coalesce backedge supply. The HOMELESS optimization
            // (regalloc.rs: a backedge source whose only consumer is the
            // latch copy is removed from `eligible` BEFORE
            // `build_coalesce_groups`) excludes exactly the increment
            // values from the coalesce webs, so the member walk above is
            // blind to the most common recurrence shape in post-phi-IR:
            //
            //     v_next = GEP/BinOp(v_cur, k)   <- consumes the web
            //     Copy  v_cur = v_next           <- the latch copy
            //
            // The web then reports `recur=false`, loses every
            // recurrence protection (worth_capping, the span-pressure
            // valve's victim guard, the span-steal victim guard) and is
            // demoted at the no-victim site while loop-invariant spans
            // keep registers — linux_rbtree's outer-loop cursors
            // (v1003/v1006/v1009: &root, &node_pool[i], the search key)
            // all measured `recur=false` with 5 in-loop uses each.
            // Feed the candidate (dest, src) edges directly: when the
            // source's def consumes a member of this web, the web IS a
            // recurrence, whether or not the source was coalesced into
            // it.
            if !recurrence {
                // The dependency walk below is bounded by
                // `RECURRENCE_CHAIN_DEPTH`.
                // The visited set is per query, not shared across the pairs:
                // the walk is breadth-first and stops at the depth bound, so
                // a node first reached at the bound never explores its
                // operands, and a single shared set would then let that
                // truncated visit mask the same node reached deeper inside
                // the budget by a later pair.
                let depends_on_member = |start: u32| -> bool {
                    let mut seen: FxHashSet<u32> = FxHashSet::default();
                    let mut frontier: Vec<u32> = vec![start];
                    for _ in 0..RECURRENCE_CHAIN_DEPTH {
                        let mut next: Vec<u32> = Vec::new();
                        for v in frontier {
                            let Some(ops) = def_uses.get(&v) else {
                                continue;
                            };
                            for &o in ops {
                                if members.contains(&o) {
                                    return true;
                                }
                                if !def_is_phi.contains(&o) && seen.insert(o) {
                                    next.push(o);
                                }
                            }
                        }
                        if next.is_empty() {
                            return false;
                        }
                        frontier = next;
                    }
                    false
                };
                for &(dest, src) in phi_backedges {
                    if members.contains(&dest) && depends_on_member(src) {
                        recurrence = true;
                        break;
                    }
                }
            }
        }
        range.fold_only_uses = fold_only.contains(&range.value_id);
        // A web is carried when one of its members is: they share the home.
        range.carried_round_loop = carried_round_loop.contains(&range.value_id)
            || members_of
                .get(&range.value_id)
                .is_some_and(|ms| ms.iter().any(|m| carried_round_loop.contains(m)));
        if spans {
            range.spans_loop = true;
            range.span_in_loop_uses = in_loop_uses;
            range.span_exposed_uses = exposed_uses;
            range.span_recurrence = recurrence;
            range.span_marked = true;
            range.span_reserve = reserve.max(1);
            range.span_cost_bar = bar;
            range.span_max_extent_len = max_extent_len;
            range.span_has_in_loop_use = in_loop_use;
        }
    }
}

/// The longest chain of definitions from a phi back to the value copied
/// into it that is taken for one recurrence. A recurrence is a CYCLE, and
/// every cycle the allocator can act on is short. Three hops is one more
/// than the longest faithful chain measured (`if`-converted body: phi ->
/// Select -> BinOp -> phi); the bound keeps a pathological acyclic fan-in
/// from making the flag fire on work that never loops back.
const RECURRENCE_CHAIN_DEPTH: usize = 3;

/// The values a copy carries round a loop (`LiveRange::carried_round_loop`).
///
/// After phi elimination a phi is a value with several `Copy` definitions,
/// one in each predecessor. A copy whose source is computed from that value
/// closes a cycle, and there is no way from a value back to itself but
/// round a loop: the phi, the source and every definition between them are
/// carried from one iteration to the next. `def_uses` gives the operands of
/// a definition and `def_is_phi` the phis that are still instructions; the
/// walk does not go through another phi (that is another chain) and is
/// `RECURRENCE_CHAIN_DEPTH` definitions long at most.
fn values_carried_round_loop(
    func: &IrFunction,
    def_uses: &FxHashMap<u32, Vec<u32>>,
    def_is_phi: &FxHashSet<u32>,
) -> FxHashSet<u32> {
    // What each phi takes its value from. A constant is a definition like
    // any other and no source.
    let mut copied_from: FxHashMap<u32, (u32, Vec<u32>)> = FxHashMap::default();
    for inst in func.blocks.iter().flat_map(|b| &b.instructions) {
        if let Instruction::Copy { dest, src } = inst {
            let (definitions, sources) = copied_from.entry(dest.0).or_default();
            *definitions += 1;
            if let Operand::Value(v) = src {
                sources.push(v.0);
            }
        }
    }
    let mut phis: FxHashMap<u32, Vec<u32>> = copied_from
        .into_iter()
        .filter(|(_, (definitions, _))| *definitions > 1)
        .map(|(phi, (_, sources))| (phi, sources))
        .collect();
    for &phi in def_is_phi {
        phis.insert(phi, def_uses.get(&phi).cloned().unwrap_or_default());
    }
    // Whether a chain of at most `steps` definitions leads from `value` to
    // a read of `phi`; every value on such a chain is recorded.
    fn reads(
        value: u32,
        phi: u32,
        steps: usize,
        def_uses: &FxHashMap<u32, Vec<u32>>,
        phis: &FxHashMap<u32, Vec<u32>>,
        carried: &mut FxHashSet<u32>,
    ) -> bool {
        if steps == 0 || phis.contains_key(&value) {
            return false;
        }
        let Some(operands) = def_uses.get(&value) else {
            return false;
        };
        let mut found = false;
        for &operand in operands {
            found |= operand == phi || reads(operand, phi, steps - 1, def_uses, phis, carried);
        }
        if found {
            carried.insert(value);
        }
        found
    }
    let mut carried: FxHashSet<u32> = FxHashSet::default();
    for (&phi, sources) in &phis {
        for &source in sources {
            if reads(
                source,
                phi,
                RECURRENCE_CHAIN_DEPTH,
                def_uses,
                &phis,
                &mut carried,
            ) {
                carried.insert(phi);
            }
        }
    }
    carried
}

/// Ceiling on latency-exposed in-loop reads per pass for a span to be
/// demoted at admission (see `span_admission_demotion_allowed`). The
/// valve relies on its position-specific future-use ceiling instead.
const MAX_SPAN_EXPOSED_USES: u32 = 2;

/// Ceiling on a span's remaining weighted cost for it to be demotable
/// under structural auto-arming or evictable by the span-pressure valve.
/// The measured separation among ADMISSION demotees: chacha20's ARX webs
/// cost 11-21 while every workload that must not lose its spans costs
/// 110-1100 (zlib_ng_adler32's checksum webs) — two orders of magnitude.
const MAX_SPAN_REMCOST: u64 = 100;

/// Ceiling on a span's remaining future-use points for it to be evictable
/// by the span-pressure valve (see `find_span_valve_victim`).
const MAX_VALVE_SPAN_FUTURE_USES: u32 = 2;

/// Floor on a span's remaining future-use points for it to be evictable
/// by the valve: a span with NO future use must expire on its own (free —
/// expiry never spills) rather than be evicted (try_evict unconditionally
/// allocates a spill slot and the backend stores a dead value). Firing
/// for dead spans measured pure harm on gzip_crc32 (+5 insns, +2 pushes
/// from 2 dead-span evictions); the win cases all evict live spans.
const MIN_VALVE_SPAN_FUTURE_USES: u32 = 1;

/// Ceiling on the incoming range's use points for the valve to fire for
/// it. The valve's contract is turnover: the freed register must be one
/// that short ranges cycle through within a few instructions. A long
/// incoming (measured: sqlite's 67-point 10-use range) holds the stolen
/// register for its whole life — no turnover, just theft plus the
/// downstream cascade. Every win-case fire (chacha20: 14/14) serves an
/// incoming with 1–2 uses; dead (0-use) incomings never fire either,
/// since spilling a dead def costs a store while evicting for it costs
/// the span's store plus its reloads.
const MAX_VALVE_INCOMING_USES: usize = 2;

/// Ceiling on the incoming range's point span (`end - start`) for the
/// valve to fire for it. Use count alone does not capture holding time:
/// a 1-use range whose use sits 58 points past its def (measured:
/// sqlite's v143 [52,110]) pins the stolen register for 58 points —
/// again no turnover. Every win-case incoming spans at most 11 points
/// (chacha20), so 16 keeps all of them with headroom while rejecting
/// the 58-point escapee.
const MAX_VALVE_INCOMING_LEN: u32 = 16;

#[inline]
fn debug_assert_uses_sorted(uses: &[u32]) {
    debug_assert!(
        uses.windows(2).all(|w| w[0] <= w[1]),
        "LiveRange.uses must be sorted ascending (LiveRange::set_uses / build_live_ranges)"
    );
}

/// An interval that currently occupies a physical register.
#[derive(Debug, Clone)]
pub struct ActiveInterval {
    pub range: LiveRange,
    /// Physical register occupied by this interval. Retained after eviction so
    /// `handled` can verify the complete assignment history.
    pub phys_reg: PhysReg,
    /// Last program point for which this interval occupied `phys_reg`. This is
    /// shortened to the incoming range's start when the value is evicted.
    pub occupancy_end: u32,
    /// First use at or after the assignment point. Informational / API;
    /// eviction recomputes against the *current* scan position.
    pub next_use: Option<u32>,
    /// Half-open `[start, end)` occupancy spans this interval held on
    /// `phys_reg`, truncated at eviction. Under the fat model this is the
    /// single span `[start, occupancy_end + 1)`; with segment coverage each
    /// closed segment `[s, e]` contributes `[s, e + 1)`. Used by
    /// [`LinearScanAllocator::verify_handled_history`] to validate
    /// segment-aware sharing (RA-05).
    pub occupancy_spans: Vec<(u32, u32)>,
}

/// Linear-scan allocator state.
///
/// After [`LinearScanAllocator::run`]:
/// - `ranges` is empty (consumed)
/// - `assignments` maps allocated values to physical registers
/// - `spill_slots` maps demoted values to a placeholder slot id
/// - `active` ∪ `handled` hold every range that received a register
///   (evicted ranges sit in `handled` with a spill slot and no assignment)
pub struct LinearScanAllocator {
    pub ranges: Vec<LiveRange>,
    pub active: Vec<ActiveInterval>,
    /// Retired intervals. Public API; iteration order is not semantic.
    pub handled: Vec<ActiveInterval>,
    pub assignments: FxHashMap<u32, PhysReg>,
    /// One past the last use of the most recent occupant of each register.
    pub reg_free_until: FxHashMap<PhysReg, u32>,
    /// Segment-aware occupancy (RA-05): per register, the union of the
    /// half-open `[start, end+1)` spans of every current holder's live
    /// segments (fat envelope when a holder has no segment data), merged
    /// into a sorted disjoint list. Only maintained when `segment_mode` is
    /// set; the fat `reg_free_until` above is maintained in BOTH modes so
    /// `earliest_free_position` and non-segment callers keep their exact
    /// pre-existing semantics.
    pub reg_occupancy: FxHashMap<PhysReg, Vec<(u32, u32)>>,
    /// Whether the scan consults `reg_occupancy` / segment conflicts.
    /// Enabled by [`LinearScanAllocator::new`] when any incoming range
    /// carries segment coverage and the `CCC_NO_SEGMENT_SCAN` kill switch
    /// is unset. With no segmented ranges the allocator is bit-identical
    /// to the pre-RA-05 fat scan.
    pub segment_mode: bool,
    pub spill_slots: FxHashMap<u32, i32>,
    pub available_regs: Vec<PhysReg>,
    /// Immutable policy copied by Arc from the invocation-owned RaConfig.
    pub ra_config: Arc<RaConfig>,
    pub next_spill_slot: i32,
    /// Reserved. Live-range *splitting* is an IR pre-pass (`split_ranges.rs`),
    /// not this flag. Kept so existing setters do not break.
    pub enable_splitting: bool,
    /// Rotation cursor: consecutive unhinted assignments start at different
    /// registers to expose ILP on Raptor Lake's extra integer ports.
    pub next_reg_idx: usize,
    /// The pool charges a register's FIRST use (callee-saved: a prologue
    /// push/pop pair per call). Unhinted picks then prefer a free register
    /// this scan already touched (an earlier assignment or a seed) and
    /// rotate only to open a fresh one. Rotation buys nothing for such a
    /// pool -- register renaming removes the false dependencies it spreads
    /// -- while every extra register is saved and restored on each call
    /// (linux_find_bit: a 4-point load temp opened %r15 in a 261K-call leaf
    /// while rbx/r12/r13 sat dead). Set by the callee-saved phases.
    pub prefer_touched: bool,
    /// Give a register the scan left idle to a span it demoted for holding
    /// one across a loop it is not read in (the first admission rule of
    /// [`LinearScanAllocator::allocate_range`]).
    ///
    /// That rule fires when the spans alone could fill the pool and then
    /// demotes every such span, not the excess: six call-spanning values
    /// against the six callee-saved registers lost five homes, and five
    /// registers stayed unused while each read of those values reloaded a
    /// stack slot (`pm_qos_update_flags`: a parameter with seventeen uses).
    /// The rule's purpose is to leave registers to the ranges inside the
    /// loop; a register no range took over the span's whole life served none
    /// of them, so the span has it after all, costliest span first.
    ///
    /// Set for the call-spanning wave of the callee-saved pool only.  Its
    /// values have no other home, and an unused callee-saved register is
    /// scratch for nobody.  A caller-saved register the scan left idle is
    /// the scratch of the instruction windows inside the loop -- the reason
    /// the rule exists -- and stays free.
    pub rescue_demoted_spans: bool,
    /// The spans [`Self::rescue_demoted_spans`] may bring back.
    demoted_spans: Vec<LiveRange>,
    /// Loop-spanning ranges in the original worklist (see the admission
    /// cap in [`LinearScanAllocator::allocate_range`]).
    pub total_spans: usize,
    /// Rank a slot-operand-only active as the free eviction in
    /// [`Self::select_evict_victim`]. Set by the x86-64 XMM scan only:
    /// there the classified ranges are hoisted FP constants read as SSE
    /// memory operands. In the GPR scan the classified ranges are integer
    /// compare right-hand sides -- loop bounds -- whose eviction the
    /// depth, next-use and cost-ratio gates are tuned around; ranking them
    /// free bypassed those gates and cascaded (rot(): 51 -> 55 insns,
    /// 2 -> 5 stack refs; zstd_count +3 stack refs; expat +6 moves).
    pub free_slot_victims: bool,
    /// Phase-2c leftover scan: allow hot in-loop spans to evict
    /// non-loop-spanning temporaries whose spill cost is at least 4x lower
    /// (keeping the span-pressure valve intact).
    pub phase2c_span_over_local: bool,
    /// Registers that can serve as constant-offset fold bases (`RegAllocConfig::fold_base_regs`).
    /// Ranges with `prefer_fold_base` try these before falling back to other pool regs.
    pub fold_base_regs: Vec<PhysReg>,
}

impl LinearScanAllocator {
    /// Test/utility constructor using the documented default policy. Normal
    /// compilation calls [`Self::new_with_config`] with the driver-owned Arc.
    pub fn new(ranges: Vec<LiveRange>, available_regs: Vec<PhysReg>) -> Self {
        Self::new_with_config(ranges, available_regs, &Arc::new(RaConfig::default()))
    }

    pub fn new_with_config(
        ranges: Vec<LiveRange>,
        available_regs: Vec<PhysReg>,
        ra_config: &Arc<RaConfig>,
    ) -> Self {
        // RA-05: enter segment mode only when the worklist actually carries
        // hole-aware coverage AND the kill switch is unset. Unit tests and
        // unenriched scans (Phase 2b, synthetic vector intervals) run the
        // exact fat kernel.
        let segment_mode =
            !ra_config.no_segment_scan && ranges.iter().any(|r| !r.segments.is_empty());
        let total_spans = ranges.iter().filter(|r| r.spans_loop).count();
        Self {
            ranges,
            active: Vec::new(),
            handled: Vec::new(),
            assignments: FxHashMap::default(),
            reg_free_until: FxHashMap::default(),
            reg_occupancy: FxHashMap::default(),
            segment_mode,
            spill_slots: FxHashMap::default(),
            available_regs,
            ra_config: Arc::clone(ra_config),
            next_spill_slot: 0,
            enable_splitting: false,
            next_reg_idx: 0,
            prefer_touched: false,
            rescue_demoted_spans: false,
            demoted_spans: Vec::new(),
            total_spans,
            free_slot_victims: false,
            phase2c_span_over_local: false,
            fold_base_regs: Vec::new(),
        }
    }

    /// Mark every register in the current pool free from point 0.
    /// Clears first so a second call with a different pool cannot leave
    /// stale occupancy from the previous class (GPR → XMM, phase 2 → 2c).
    pub fn init_registers(&mut self) {
        self.reg_free_until.clear();
        for &reg in &self.available_regs {
            self.reg_free_until.insert(reg, 0);
        }
    }

    pub fn earliest_free_position(&self) -> u32 {
        self.reg_free_until.values().copied().min().unwrap_or(0)
    }

    pub fn occupy_register(&mut self, reg: PhysReg, until: u32) {
        self.reg_free_until.insert(reg, until);
    }

    /// Allocator-local “this value is demoted” record. Slot *packing* and
    /// type-accurate sizes live in the backend stack-layout pass; the
    /// 8-byte stride is an ABI-neutral placeholder.
    ///
    /// Idempotent: a value already demoted keeps its slot (eviction + a
    /// later defensive call must not punch a second hole in the frame).
    pub fn allocate_spill_slot(&mut self, value_id: u32) -> i32 {
        if let Some(&existing) = self.spill_slots.get(&value_id) {
            return existing;
        }
        debug_assert!(
            self.next_spill_slot > i32::MIN + 8,
            "spill-slot arena exhausted"
        );
        let slot = self.next_spill_slot;
        self.spill_slots.insert(value_id, slot);
        self.next_spill_slot = self.next_spill_slot.saturating_sub(8);
        slot
    }

    /// Drop intervals whose last live point is strictly before `current_start`.
    ///
    /// Occupancy is already in `reg_free_until` (`end + 1` at assignment),
    /// so expiry does not poke that map. `swap_remove` is used because
    /// `active` order is not semantic (the worklist order is `ranges`).
    pub fn expire_old_intervals(&mut self, current_start: u32) {
        let mut i = 0;
        while i < self.active.len() {
            if self.active[i].range.end < current_start {
                let expired = self.active.swap_remove(i);
                self.handled.push(expired);
            } else {
                i += 1;
            }
        }
    }

    /// Pick a register for `range`.
    ///
    /// 1. Honour `reg_hint` / `follow_value` / `reg_pref` if the register is in
    ///    this pool and [`Self::register_compatible`] (the only path that
    ///    applies use-before-def adjacency).
    /// 2. If `prefer_touched` is enabled, prefer an already-touched free
    ///    register (rotating to avoid crowding one register).
    /// 3. Otherwise a register whose last occupant died *strictly before*
    ///    `range.start`, rotating the start index for ILP. In segment mode
    ///    (RA-05) "free" means no occupancy span of the register overlaps
    ///    the range's live segments — a register held across a liveness
    ///    hole can be reused inside that hole. Touching spans are still
    ///    rejected here: the rotation path never applies die-at-birth
    ///    sharing, exactly like the fat `free_until <= start` test it
    ///    generalizes.
    pub fn find_free_register(&mut self, range: &LiveRange) -> Option<PhysReg> {
        let prefer_fold = range.prefer_fold_base && !self.fold_base_regs.is_empty();
        let fold_ok = |reg: PhysReg| !prefer_fold || self.fold_base_regs.contains(&reg);

        if let Some(hint) = range.reg_hint {
            if fold_ok(hint)
                && self.is_allocatable_reg(hint)
                && self.register_compatible(hint, range)
            {
                return Some(hint);
            }
        } else if let Some(producer) = range.follow_value {
            if let Some(&hint) = self.assignments.get(&producer) {
                if fold_ok(hint)
                    && self.is_allocatable_reg(hint)
                    && self.register_compatible(hint, range)
                {
                    return Some(hint);
                }
            }
        } else if let Some(pref) = range.reg_pref {
            if fold_ok(pref)
                && self.is_allocatable_reg(pref)
                && self.register_compatible(pref, range)
            {
                return Some(pref);
            }
        }

        if let Some(reg) = self.find_free_register_in_pool(range, prefer_fold) {
            return Some(reg);
        }
        if prefer_fold {
            // Every fold-compatible register in the pool was busy; fall back
            // to non-fold hint/follow/pref or any free register.
            if let Some(hint) = range.reg_hint {
                if self.is_allocatable_reg(hint) && self.register_compatible(hint, range) {
                    return Some(hint);
                }
            } else if let Some(producer) = range.follow_value {
                if let Some(&hint) = self.assignments.get(&producer) {
                    if self.is_allocatable_reg(hint) && self.register_compatible(hint, range) {
                        return Some(hint);
                    }
                }
            } else if let Some(pref) = range.reg_pref {
                if self.is_allocatable_reg(pref) && self.register_compatible(pref, range) {
                    return Some(pref);
                }
            }
            return self.find_free_register_in_pool(range, false);
        }
        None
    }

    fn find_free_register_in_pool(
        &mut self,
        range: &LiveRange,
        require_fold_base: bool,
    ) -> Option<PhysReg> {
        let n = self.available_regs.len();
        if n == 0 {
            return None;
        }
        if self.prefer_touched && !self.ra_config.no_callee_sticky {
            // `occupy_register` stores `end + 1 >= 1` and `init_registers`
            // zeroes the pool, so a non-zero entry means touched. The scan
            // still rotates (among touched registers): packing every value
            // into the lowest free one crowds a loop phi's register with
            // short holders and its backedge copy stops coalescing.
            let start = self.next_reg_idx % n;
            for offset in 0..n {
                let idx = (start + offset) % n;
                let reg = self.available_regs[idx];
                if require_fold_base && !self.fold_base_regs.contains(&reg) {
                    continue;
                }
                let touched = self.reg_free_until.get(&reg).is_some_and(|&u| u > 0);
                let free = if self.segment_mode {
                    self.register_free_for_segments(reg, range)
                } else {
                    self.reg_free_until.get(&reg).copied().unwrap_or(0) <= range.start
                };
                if touched && free {
                    self.next_reg_idx = idx + 1;
                    return Some(reg);
                }
            }
        }
        let start = self.next_reg_idx % n;
        for offset in 0..n {
            let idx = (start + offset) % n;
            let reg = self.available_regs[idx];
            if require_fold_base && !self.fold_base_regs.contains(&reg) {
                continue;
            }
            if self.segment_mode {
                if self.register_free_for_segments(reg, range) {
                    self.next_reg_idx = idx + 1;
                    return Some(reg);
                }
            } else {
                let free_until = self.reg_free_until.get(&reg).copied().unwrap_or(0);
                if free_until <= range.start {
                    self.next_reg_idx = idx + 1;
                    return Some(reg);
                }
            }
        }
        None
    }

    /// Segment-mode rotation check: no occupancy span of `reg` may share
    /// even a single point with `range`'s live coverage (half-open spans;
    /// touching spans are rejected because the rotation path never applies
    /// the die-at-birth exception — same conservatism as the fat test
    /// `reg_free_until[reg] <= range.start`).
    fn register_free_for_segments(&self, reg: PhysReg, range: &LiveRange) -> bool {
        let Some(occupied) = self.reg_occupancy.get(&reg) else {
            return true;
        };
        let fat = [(range.start, range.end)];
        let cov: &[(u32, u32)] = if range.segments.is_empty() {
            &fat
        } else {
            &range.segments
        };
        // Both lists are sorted; a merge scan is sufficient.
        let (mut oi, mut ci) = (0usize, 0usize);
        while oi < occupied.len() && ci < cov.len() {
            let (os, oe) = occupied[oi]; // half-open [os, oe)
            let (cs, ce) = cov[ci]; // closed [cs, ce] -> span [cs, ce+1)
            if os < ce + 1 && cs < oe {
                return false;
            }
            if oe <= cs {
                oi += 1;
            } else {
                ci += 1;
            }
        }
        true
    }

    /// Whether `reg` belongs to the current allocation class.
    #[inline]
    fn is_allocatable_reg(&self, reg: PhysReg) -> bool {
        self.available_regs.contains(&reg)
    }

    /// Whether `reg` may hold `range` for its whole lifetime.
    ///
    /// 1. **Occupancy.** Fat mode: `reg_free_until[reg] - 1` is the last
    ///    occupant's end. Strictly past `range.start` ⇒ the occupant is
    ///    still needed after `range`'s def. Equality is the die-at-birth
    ///    case and is decided by (2). Segment mode (RA-05): no occupancy
    ///    span may properly overlap `range`'s live coverage (single-point
    ///    use-before-def adjacency is permitted by (2)'s conflict test).
    /// 2. **Interference.** No active holder of `reg` may conflict with
    ///    `range` ([`LiveRange::conflicts_with_segments`] in segment mode,
    ///    [`LiveRange::conflicts_with`] otherwise).
    ///
    /// `|active|` is bounded by the register file plus die-at-birth
    /// extras; a per-register index would add sync surface for tens of
    /// comparisons.
    fn register_compatible(&self, reg: PhysReg, range: &LiveRange) -> bool {
        if self.segment_mode {
            if !self.register_free_for_segments(reg, range) {
                // A proper span overlap is a hard reject. The single-point
                // die-at-birth case surfaces as a touching span here and is
                // adjudicated by the active-holder conflict test below.
                let touching_only = self.register_touches_only(reg, range);
                if !touching_only {
                    return false;
                }
            }
        } else {
            let free_until = self.reg_free_until.get(&reg).copied().unwrap_or(0);
            let occupant_end = free_until.saturating_sub(1);
            if occupant_end > range.start {
                return false;
            }
        }
        self.active
            .iter()
            .filter(|a| self.assignments.get(&a.range.value_id) == Some(&reg))
            .all(|a| {
                if self.segment_mode {
                    !a.range.conflicts_with_segments(range)
                } else {
                    !a.range.conflicts_with(range)
                }
            })
    }

    /// Segment-mode helper: whether every overlap between `reg`'s occupancy
    /// spans and `range`'s coverage is a single shared boundary point
    /// (candidate die-at-birth adjacency — final legality is decided by the
    /// active-holder conflict test in [`Self::register_compatible`]).
    /// Segment-mode helper: whether every overlap between `reg`'s occupancy
    /// spans and `range`'s coverage is a single shared boundary point
    /// (candidate die-at-birth adjacency — final legality is decided by the
    /// active-holder conflict test in [`Self::register_compatible`]).
    ///
    /// Deliberately NO boundary-anchor restriction here: an earlier revision
    /// only allowed the single shared unit at the range's global first/last
    /// live point, but that gate interacted with the follow-hint pairing to
    /// miscompile the preboot decompressor (misc.c zstd). Genuine mid-range
    /// clobbers are caught by the conflict tests and, as the authoritative
    /// backstop, by the post-RA class-union overlap repair in regalloc.rs.
    /// Segment-mode helper: whether every overlap between `reg`'s occupancy
    /// spans and `range`'s coverage is a single shared boundary point
    /// (candidate die-at-birth adjacency — final legality is decided by the
    /// active-holder conflict test in [`Self::register_compatible`]).
    ///
    /// Deliberately NO boundary-anchor restriction here: an earlier revision
    /// only allowed the single shared unit at the range's global first/last
    /// live point, but that gate interacted with the follow-hint pairing to
    /// miscompile the preboot decompressor (misc.c zstd). Genuine mid-range
    /// clobbers are caught by the conflict tests and, as the authoritative
    /// backstop, by the post-RA class-union overlap repair in regalloc.rs.
    /// Segment-mode helper: whether every overlap between `reg`'s occupancy
    /// spans and `range`'s coverage is a single shared boundary point
    /// (candidate die-at-birth adjacency — final legality is decided by the
    /// active-holder conflict test in [`Self::register_compatible`]).
    ///
    /// Deliberately NO boundary-anchor restriction here: an earlier revision
    /// only allowed the single shared unit at the range's global first/last
    /// live point, but that gate interacted with the follow-hint pairing to
    /// miscompile the preboot decompressor (misc.c zstd). Genuine mid-range
    /// clobbers are caught by the conflict tests and, as the authoritative
    /// backstop, by the post-RA class-union overlap repair in regalloc.rs.
    fn register_touches_only(&self, reg: PhysReg, range: &LiveRange) -> bool {
        let Some(occupied) = self.reg_occupancy.get(&reg) else {
            return true;
        };
        let fat = [(range.start, range.end)];
        let cov: &[(u32, u32)] = if range.segments.is_empty() {
            &fat
        } else {
            &range.segments
        };
        let (mut oi, mut ci) = (0usize, 0usize);
        while oi < occupied.len() && ci < cov.len() {
            let (os, oe) = occupied[oi]; // half-open [os, oe)
            let (cs, ce) = cov[ci]; // closed [cs, ce] -> span [cs, ce+1)
            if os < ce + 1 && cs < oe {
                // Overlap span [max(os,cs), min(oe, ce+1)).
                let lo = os.max(cs);
                let hi = oe.min(ce + 1);
                if hi - lo > 1 {
                    return false;
                }
            }
            // Advance whichever side ends first. Advancing the COVERAGE on
            // an occupant that ends inside it (put_dec: the allowed
            // die-at-birth unit (41,43)x(42,49] advanced ci, exhausted the
            // coverage list and returned true WITHOUT ever examining the
            // seeded (48,50) span — the follow hint then shared the
            // register with the seed) silently skips every later occupancy
            // span.
            if oe <= cs {
                oi += 1;
            } else if ce + 1 <= os {
                ci += 1;
            } else if oe <= ce + 1 {
                oi += 1;
            } else {
                ci += 1;
            }
        }
        true
    }

    /// Uses of `range` strictly after `pos`. Under lifetime-demotion this
    /// is the slot-traffic cost of demoting an interval that is *currently
    /// in a register* at `pos`.
    fn future_uses(range: &LiveRange, pos: u32) -> u32 {
        debug_assert_uses_sorted(&range.uses);
        let uses = range.uses.as_slice();
        let i = uses.partition_point(|&u| u <= pos);
        (uses.len() - i) as u32
    }

    /// Whether giving `evicted_vid`'s register to `incoming` is sound.
    ///
    /// Die-at-birth sharing leaves two active intervals on one physical
    /// register. Evicting only one of them and handing that register to a
    /// third interval that conflicts with the surviving partner is a
    /// silent miscompile.
    ///
    /// Corollary used by [`Self::occupy_register`]: a still-active
    /// co-holder that does *not* conflict with `incoming` must be the
    /// die-at-birth partner and therefore dies at `incoming.start`.
    /// Occupying until `incoming.end + 1` cannot go live too early.
    fn register_steal_is_safe(&self, evicted_vid: u32, incoming: &LiveRange) -> bool {
        let Some(&reg) = self.assignments.get(&evicted_vid) else {
            return false;
        };
        if !self.is_allocatable_reg(reg) {
            return false;
        }
        let conflicts = |holder: &LiveRange| {
            if self.segment_mode {
                holder.conflicts_with_segments(incoming)
            } else {
                holder.conflicts_with(incoming)
            }
        };
        if self.active.iter().any(|a| {
            a.range.value_id != evicted_vid
                && self.assignments.get(&a.range.value_id) == Some(&reg)
                && conflicts(&a.range)
        }) {
            return false;
        }
        // Cross-wave / cross-phase steals are NOT filtered here. The former
        // occupancy-based filters (a victim-coverage "explained" test plus
        // a fat seed horizon) miscompiled the preboot decompressor: an
        // occupant span lying inside the victim's coverage can belong to a
        // still-assigned SEEDED value that try_evict does not cut, so the
        // "explained" steal handed the register to `incoming` on top of it
        // (misc.c: every zstd pattern failed; the RA verifier only caught
        // part of the fallout because die-at-birth single-unit shares are
        // exempt there too). Soundness for cross-phase sharing is instead
        // guaranteed by the post-RA class-union overlap repair backstop in
        // regalloc.rs, which demotes the colder class of any genuinely
        // overlapping pair to a stack slot.
        true
    }

    /// Exchange eviction (mode 5): evict the legal victim with the fewest
    /// *future* uses, provided that is strictly less than the incoming's
    /// total uses (see module-level cost model). Cascade-illegal and
    /// steal-unsafe victims are skipped.
    ///
    /// Measured & rejected as the *default* (gzip 1.14, Raptor Lake):
    /// locally profitable exchanges cascaded into net-higher slot traffic
    /// in `longest_match`. Kept behind `CCC_EVICT_MODE=5` / Phase 2c.
    pub fn find_exchange_candidate(&self, range: &LiveRange) -> Option<usize> {
        if self.active.is_empty() {
            return None;
        }
        // Incoming is not in a register: every recorded use is future cost.
        let incoming_future = range.uses.len() as u32;
        let mut best_idx: Option<usize> = None;
        let mut best_future = u32::MAX;
        let mut best_next_use = 0u32;
        for (idx, interval) in self.active.iter().enumerate() {
            if interval.range.cascade > range.cascade {
                continue;
            }
            if !self.register_steal_is_safe(interval.range.value_id, range) {
                continue;
            }
            // ABI-hinted ParamRefs are a codegen contract (see
            // `select_evict_victim`); exchanging them out of their ABI
            // register breaks the ordered-copy elision.
            if interval.range.reg_hint.is_some() {
                continue;
            }
            let fut = Self::future_uses(&interval.range, range.start);
            let nxt = next_use_after(&interval.range, range.start);
            // Min future cost; ties → farthest next use (Braun–Hack MIN).
            if fut < best_future || (fut == best_future && nxt > best_next_use) {
                best_idx = Some(idx);
                best_future = fut;
                best_next_use = nxt;
            }
        }
        match best_idx {
            Some(idx) if best_future < incoming_future => Some(idx),
            _ => None,
        }
    }

    /// Lowest-priority active interval, ties → farthest next use, then
    /// lowest spill weight. No steal filter (public API).
    pub fn find_evict_candidate(&self, current_pos: u32) -> Option<usize> {
        self.find_evict_candidate_filtered(current_pos, None)
    }

    fn find_evict_candidate_filtered(
        &self,
        current_pos: u32,
        incoming: Option<&LiveRange>,
    ) -> Option<usize> {
        if self.active.is_empty() {
            return None;
        }
        let mut best_idx: Option<usize> = None;
        let mut best_priority = u64::MAX;
        let mut best_next_use = 0u32;
        let mut best_spill_weight = f64::INFINITY;

        for (idx, interval) in self.active.iter().enumerate() {
            if let Some(incoming) = incoming {
                if !self.register_steal_is_safe(interval.range.value_id, incoming) {
                    continue;
                }
            }
            let priority = interval.range.priority;
            let next_use = next_use_after(&interval.range, current_pos);
            let sw = interval.range.spill_weight;
            let better = match best_idx {
                None => true,
                Some(_) => {
                    priority < best_priority
                        || (priority == best_priority && next_use > best_next_use)
                        || (priority == best_priority
                            && next_use == best_next_use
                            && sw < best_spill_weight)
                }
            };
            if better {
                best_idx = Some(idx);
                best_priority = priority;
                best_next_use = next_use;
                best_spill_weight = sw;
            }
        }
        best_idx
    }

    /// Mode-aware victim search: consider **every** interval that passes
    /// the soundness / profitability guards, then rank.
    ///
    /// Pick-then-reject (v1 / repo) chose the globally cheapest victim and
    /// abandoned eviction entirely when that one failed the mode-3
    /// next-use window. A slightly costlier victim with `next_use` past
    /// `incoming.end` is a strictly better decision than spilling a hot
    /// incoming.
    ///
    /// Guards (all must pass, unless the victim is already dead at the scan
    /// point — see below):
    /// - steal-safe
    /// - the incoming must be *strictly more expensive to spill* than the
    ///   victim (never evict a hotter value)
    /// - mode 1 only: `victim.loop_depth < incoming.loop_depth`
    /// - mode ≥ 3: victim's next use is strictly after `incoming.end`
    ///
    /// # Cost order (mode 6 vs modes 1–3)
    ///
    /// Modes 1–3 rank by the **global** `priority`
    /// (`Σ uses × 10^max_loop_depth`). Mode 6 ranks by
    /// [`LiveRange::spill_cost_at`] at the scan point: the *remaining*
    /// per-use-frequency-weighted cost. Two independent corrections:
    ///
    /// 1. **Per-use frequency.** `priority` multiplies every use by
    ///    `10^max_depth`, so one inner-loop use makes a range as expensive
    ///    as twenty. The cost model weights each use by its own block.
    /// 2. **Position relativity.** A victim's uses before the scan point are
    ///    sunk cost — they were served from a register. Comparing global
    ///    totals over-protects a nearly-dead victim.
    ///
    /// Correction (2) is what the twice-reverted "zero-future-use dead
    /// victim" experiments were groping for. Both attempts bolted a special
    /// case on top of the *unchanged* global order (as a ranking override,
    /// then as a last resort), which perturbed the eviction cascade in
    /// unrolled kernels: the zlib-ng Adler DO8 loop regressed 59.9 → 70.4 ms.
    /// Mode 6 instead makes the whole order consistent, so a dead victim is
    /// simply the cheapest one rather than an out-of-band override, and the
    /// profitability guard uses the same currency as the ranking.
    /// `CCC_NO_DEAD_EVICT` no longer changes behaviour and is kept only for
    /// the documented experiment trail.
    fn select_evict_victim(&self, incoming: &LiveRange, mode: i32) -> Option<usize> {
        if self.active.is_empty() || mode <= 0 {
            return None;
        }
        let cost_order = mode >= 6;
        let pos = incoming.start;
        let incoming_cost = incoming.spill_cost_at(pos);
        let mut best_idx: Option<usize> = None;
        let mut best_priority = u64::MAX;
        let mut best_next_use = 0u32;
        let mut best_spill_weight = f64::INFINITY;

        for (idx, interval) in self.active.iter().enumerate() {
            if !self.register_steal_is_safe(interval.range.value_id, incoming) {
                continue;
            }
            // RECURRENCE-VICTIM VETO (RA-RECURRENCE-KEEP): a resident loop
            // recurrence is never whole-value demoted for a PHANTOM
            // conflict that the rank key prices at ZERO. Both conditions
            // are required.
            //
            //  * Remaining spill cost 0 is exactly where the rank key
            //    lies for a recurrence: eviction removes the final home
            //    (`try_evict`), so EVERY reference — including the
            //    loop-hot reads *behind* the scan point that the
            //    position-relative model no longer counts — becomes slot
            //    traffic, while the model prices the victim as free.
            //  * No segment overlap means the conflict is a fat-interval
            //    artifact: the victim is provably dead at every point the
            //    incoming lives, so the eviction frees nothing the
            //    incoming actually needs.
            //
            // The motivating shape is zstd_count's setup-loop counter
            // (priority 60, remaining cost 0, fat interval stretched over
            // the later loops because layout parks the loop's tail block
            // last): a single-use cast living wholly inside the counter's
            // liveness hole evicted it, turning ~3M loop-1 register reads
            // into stack round-trips (+5.3M Ir, 1.15x vs GCC). Both
            // single-condition gates were measured and REJECTED: a
            // hole-containment-only veto cost +3.5% Ir on
            // gzip_longest_match (a costat=50 recurrence was protected
            // from two hot prio=1000 hole-contained incomings and the
            // cascade slotted uses=1000 values; a blanket recurrence veto
            // was worse still, +6.8% on zstd_double_fast), and a
            // zero-cost-only veto cost +0.6% on the same benchmark
            // (costat=0 recurrences whose segments REALLY overlapped hot
            // prio=50000 incomings kept the pool). The vetoed shape is
            // not starved: its remaining uses are behind the scan point,
            // so it only needs to KEEP the home it already holds, and the
            // hole-contained incoming is served by the segment-aware
            // hole-filling waves. `CCC_RA_NO_RECURRENCE_KEEP` is the A/B
            // switch.
            let victim_cost_at = interval.range.spill_cost_at(pos);
            if interval.range.span_recurrence
                && !self.ra_config.no_recurrence_keep
                && victim_cost_at == 0
                && !interval.range.conflicts_with_segments(incoming)
            {
                continue;
            }
            // ABI-hinted values (leading ParamRefs) are a codegen contract:
            // the ordered parallel-copy emitter elides the entry copy when a
            // param's home equals its ABI register. Evicting such a value
            // hands its ABI register to someone else and another param may
            // take it, after which the elided copy is missing and the param
            // is read from the wrong register (sqlite_vdbe_peephole
            // corruption: `op` read from %dil instead of %sil). Never evict
            // a hinted value; spill the incoming instead.
            if interval.range.reg_hint.is_some() {
                continue;
            }
            // SLOT-OPERAND VICTIM: demoting a slot-operand-only active costs
            // exactly one store at its def -- every remaining use reads the
            // slot as a memory operand with zero instructions -- so it is
            // the cheapest victim there is, and the next-use churn gate
            // below (which prices a victim's reload) does not apply: there
            // is no reload. The canonical case is a hoisted FP constant
            // holding an XMM register across a loop whose temporaries then
            // round-trip the stack (struct_copy: three `fp_const_hoist`
            // homes cost every dx/dy/dz a store + reload per pair, +16M
            // Ir). An incoming that is itself slot-operand-only gains
            // nothing from the register, so it never claims this rank.
            let free_victim = self.free_slot_victims
                && interval.range.slot_operand_only
                && !incoming.slot_operand_only;
            // Rank key. Mode 6: position-relative weighted spill cost.
            // Modes 1-3: the historical global priority.
            let priority = if free_victim {
                0
            } else if cost_order {
                victim_cost_at
            } else {
                interval.range.priority
            };
            let bar = if cost_order {
                incoming_cost
            } else {
                incoming.priority
            };
            if bar <= priority {
                continue;
            }
            if mode < 2 && !free_victim && interval.range.loop_depth >= incoming.loop_depth {
                continue;
            }
            let nxt = next_use_after(&interval.range, incoming.start);
            // HOT-SPAN STEAL (RA-SPAN-STEAL): the mode-3 guard compares the
            // victim's next use against the INCOMING's death point. That is
            // the right churn guard for short incomings — a victim whose
            // next use lies inside the incoming's life would be reloaded
            // almost immediately. For a LOOP-SPANNING incoming the death
            // point is (near) the end of the function, so the guard vetoes
            // every active whose next use is anywhere inside the loop —
            // i.e. it vetoes the steal exactly where the steal matters
            // (lz4_compress: `ip` arrived at a full 6-register callee pool,
            // remcost 1110, while spans of remcost 20-100 held registers;
            // the guard demoted `ip` instead and every scan-loop read
            // became a stack reload — 3.3x vs GCC). For span incomings the
            // profitable-victim question is purely the cost comparison the
            // `bar <= priority` check above already makes: a span holds
            // its register from NOW to its death, so evicting a
            // cost-dominated victim pays the victim's remaining cost once
            // and buys the incoming's entire remaining cost. Keep two
            // protections, both cheaper than the old blanket veto:
            //
            //  * recurrence-carried victims keep their register — their
            //    reload sits ON the loop-carried chain (the sha256 a..h
            //    lesson: +16% when those webs lose their homes), and the
            //    cost model cannot see chain latency;
            //  * the steal must be cost-dominated by a margin, so
            //    near-equal costs never churn (register pressure is high
            //    exactly where both costs are large; a marginal steal
            //    would trade a cheap reload for an equally cheap reload).
            // The span-steal relaxation below is i686-only (EM_386). On the
            // register-starved 7-GPR i686 ABI the steal is a measured win
            // (lz4 scan loop: `ip` demoted to per-iteration reloads at a
            // full callee pool). On x86-64 (14 GPRs) the census measured
            // ZERO dynamic benefit (lz4 101,503,811 vs 101,503,907 Ir with
            // vs without) and a static cost (expat_xml_scan +4 mov reg-reg
            // from the home-assignment ripple: fused `lea 1(%r),%r`
            // increments degraded to mov+add). Keep S01 eviction semantics
            // for every non-i686 target, bit for bit.
            let span_steal_arch =
                crate::common::types::target_elf_machine() == crate::backend::elf::EM_386;
            if mode >= 3
                && !free_victim
                && nxt <= incoming.end
                && (!incoming.spans_loop || !span_steal_arch)
            {
                // Cost-ratio escape: the next-use gate protects short
                // chain-links (struct_copy/sha256: evicting hot shorts
                // for spans measured ~2x), but it is absolute — a span
                // orders of magnitude hotter than the short still spills
                // (lz4's src base, prio 700 vs a prio-20 temp: 2 hot
                // reloads/iter). Escape when the incoming outweighs the
                // short by more than Kx (default 16: struct_copy's ~7x
                // stays gated, lz4's 35x escapes). K=0 disables.
                // The escape requires the victim's next use strictly
                // inside the incoming's life (nxt > pos): a use AT the
                // incoming position is a use-before-def hazard (the
                // incoming would overwrite a value read first).
                // The victim must also DIE at its next use (no remaining
                // cost past nxt): the escape then costs exactly one victim
                // reload and the victim never re-competes. A victim with
                // future cost reloads at nxt and keeps fighting for its
                // register, cascading into recoloring churn the local
                // ratio cannot see (measured: expat victims with vrem
                // 1-210 cost +5 moves with zero spill win; every winning
                // escape — rbtree spills 29->14, moving_stats 12->5 —
                // had vrem=0). Evaluated last: O(log n) suffix lookup,
                // only reached when the O(1) ratio already passes.
                let k = self.ra_config.evict_short_k;
                let escapes = k > 0
                    && nxt > pos
                    && (priority as u128) * (k as u128) < (bar as u128)
                    && interval.range.remaining_cost(nxt) == 0
                    // A slot-operand-only incoming gains ~nothing from the
                    // register: its remaining uses are served from the slot
                    // with zero instructions (an integer compare's RHS
                    // folds into `cmpq N(%rsp), %rax`), so residency saves
                    // exactly the one def-side store. The escape buys
                    // register residency for reloads that sit on latency
                    // chains — vacuous here. The steal would only displace
                    // the victim and squeeze the pool for the incoming's
                    // whole remaining life: the rot() contract in
                    // check_phi_acyclic_order — the sign-extended loop
                    // bound (priority 20) stole a priority-1 entry web's
                    // register at the default K=16 and cascaded the
                    // rotation's e-web through a per-iteration stack round
                    // trip, 59 insns/4 stkref vs the escape-off 55/2.
                    && !incoming.slot_operand_only;
                if !escapes {
                    continue;
                }
            }
            if mode >= 3 && incoming.spans_loop && span_steal_arch {
                if interval.range.span_recurrence {
                    continue;
                }
                // Same cascade bound mode 5 uses: a span that already won
                // its register by eviction may only lose it to an incoming
                // of equal-or-higher generation, so hot-span steals cannot
                // ping-pong through the pool.
                if interval.range.cascade > incoming.cascade {
                    continue;
                }
                // Cost domination with a 2x margin, on the position-aware
                // weighted cost the mode-6 rank uses (the global priority
                // comparison above stays as the mode-3 rank key).
                let victim_cost = interval.range.spill_cost_at(pos);
                if incoming_cost < victim_cost.saturating_mul(2) {
                    continue;
                }
            }
            let sw = interval.range.spill_weight;
            let better = best_idx.is_none()
                || priority < best_priority
                || (priority == best_priority && nxt > best_next_use)
                || (priority == best_priority && nxt == best_next_use && sw < best_spill_weight);
            if better {
                best_idx = Some(idx);
                best_priority = priority;
                best_next_use = nxt;
                best_spill_weight = sw;
            }
        }
        best_idx
    }

    /// Shape predicates shared by both demotion paths:
    ///
    /// * recurrence-carried webs keep their home (demoting them puts the
    ///   spill store→reload on the carried dependence chain);
    /// * folded in-loop reads (`span_in_loop_uses > span_exposed_uses`)
    ///   keep their home: spilling destroys the memory-operand fold and
    ///   stages the base in a register before every use (PERF-01).
    fn span_demotion_shape_allowed(range: &LiveRange) -> bool {
        !range.span_recurrence && range.span_exposed_uses >= range.span_in_loop_uses
    }

    /// Demotion core shared by the admission cap and the span-pressure
    /// valve at a scan position whose remaining weighted cost is
    /// `remaining`: the shared shape predicates plus the truncation-cost
    /// ceiling under structural auto-arming (`MAX_SPAN_REMCOST`). The
    /// explicit reserve knob keeps the bar-only contract.
    fn span_demotion_core_allowed(&self, range: &LiveRange, remaining: u64) -> bool {
        let structural_arm = self.ra_config.loop_span_reserve == 0;
        Self::span_demotion_shape_allowed(range)
            && (!structural_arm || remaining <= MAX_SPAN_REMCOST)
    }

    /// Admission-cap eligibility: the shared core plus the two
    /// admission-specific policy gates — the per-pass exposed-use ceiling
    /// (`MAX_SPAN_EXPOSED_USES`) and the span's value relative to the
    /// loop's short ranges (`span_cost_bar`).
    fn span_admission_demotion_allowed(&self, range: &LiveRange) -> bool {
        let remaining = range.remaining_cost(range.start);
        self.span_demotion_core_allowed(range, remaining)
            && range.span_exposed_uses <= MAX_SPAN_EXPOSED_USES
            && (range.span_cost_bar == 0 || remaining < range.span_cost_bar)
    }

    /// Valve eligibility: the shared demotion core evaluated at the
    /// incoming range's start, plus a position-aware relief for a
    /// slot-operand-only span. The admission-only exposed-use cap and
    /// cost bar are intentionally not reapplied here. The valve already
    /// bounds the victim's remaining future uses
    /// (`MIN/MAX_VALVE_SPAN_FUTURE_USES`) and remaining weighted cost;
    /// repeating the whole-loop admission policy at an eviction point
    /// over-protects spans at real short-range pressure (measured: the
    /// exposed cap alone slowed `zlib_ng_huffman_heap` by 2.5%, the
    /// combined admission-only gates by 2.1%, while removing no hot
    /// stack traffic, and the bar gate perturbed the same register
    /// layout without a win).
    ///
    /// Position-aware relief (PERF-03): a slot-operand-only span's uses
    /// are servable from its spill slot with zero instructions, so one
    /// remaining use is cheap even when its weighted cost exceeds
    /// `MAX_SPAN_REMCOST` (fannkuch's fold-readmit victims sit at 1000).
    /// Grant it only under structural auto-arming (the only arm whose
    /// core applies the cost ceiling), for exactly one remaining use, and
    /// only when the victim's remaining weighted cost is no greater than
    /// the incoming's — the victim is then no hotter than the range
    /// taking its register. Higher-cost, multi-use and ordinary reload
    /// spans stay excluded, preserving the gzip_longest_match win and
    /// the byte-identical zlib_ng_huffman_heap baseline.
    fn span_valve_demotion_allowed(&self, range: &LiveRange, incoming: &LiveRange) -> bool {
        let pos = incoming.start;
        let remaining = range.remaining_cost(pos);
        if self.span_demotion_core_allowed(range, remaining) {
            return true;
        }
        self.ra_config.loop_span_reserve == 0
            && Self::span_demotion_shape_allowed(range)
            && range.slot_operand_only
            && Self::future_uses(range, pos) == 1
            && remaining <= incoming.remaining_cost(pos)
    }

    /// Allocate one range: expire → hint/free register → evict or spill.
    pub fn allocate_range(&mut self, range: LiveRange) {
        self.expire_old_intervals(range.start);

        // Loop-span admission cap (RA-PRESSURE-1). A loop-spanning range
        // holds its register for the whole body of a loop on every
        // iteration, while block-local ranges expire within a few
        // instructions and free the register for the next one. In a
        // whole-range linear scan the spans arrive first (earliest start)
        // and a short range can never outbid a span's remaining-use cost,
        // so uncapped, the spans saturate the pool and EVERY short range
        // in the loop is staged through memory (measured: chacha20's ~60
        // quarter-round temporaries, 178 movs vs GCC's 65). The cap keeps
        // `loop_span_reserve` registers for the short ranges by spilling
        // excess spans at admission; a span under the cap may still take
        // any FREE register, but never evicts — evicting a short range to
        // make room for a span is exactly the theft the cap prevents, and
        // span-vs-span eviction is zero-sum (it only moves the spill).
        //
        // Cost bar: the measured per-register value of the loop's
        // block-local ranges (their weighted cost over their peak). A span
        // whose remaining cost is at or above the bar is worth more than
        // what a reserved register buys the shorts, and takes the ordinary
        // path instead — this is what keeps pointer-carrier loops (matmul:
        // few, hot, in-inner-loop-used spans) at their old allocation
        // while ARX-shaped loops (chacha20: 16 sparsely-used webs vs ~60
        // single-use temporaries) get the reserve.
        //
        // Seeded occupancy from earlier waves is not counted against the
        // cap (the seed carries no value identity); the arg-staging waves
        // that seed the main scan hold few registers for long.
        // In-loop-useless spans, pigeonhole-gated and independent of the
        // reserve knob: when the worklist's spans alone could fill the
        // pool, a register held across a whole loop by a value with NO
        // read inside any loop it spans is pure loss — every reload is
        // outside the loop (staged once, cold), while the register is
        // denied to the loop's block-local ranges and to the machinst
        // window allocator's scratch pool for the entire body. Every
        // loop extent is a natural loop (back-edge-derived), so this is
        // automatically heat-gated: cold straight-line code never
        // demotes. chacha20_core's two loop-invariant pointer spans sat
        // on callee-saved registers for the whole 10-round loop.
        if range.spans_loop
            && range.span_marked
            && !range.span_has_in_loop_use
            && self.total_spans >= self.available_regs.len()
            // Under the explicit knob the historical contract demotes
            // every in-loop-useless span; under structural auto-arming
            // the same MAX_SPAN_REMCOST ceiling as worth_capping applies
            // — an in-loop-useless span can still be expensive to stage
            // once at its cold reload sites (zlib_ng_adler32's inlined
            // NMAX loop: the loop-invariant pointers cost 110-1100 and
            // demoting them bought nothing, +7 stack slots and +12%
            // runtime measured 2026-09-08; chacha20's two pointer spans
            // cost 10-20 and their demotion is part of the ARX win).
            && (self.ra_config.loop_span_reserve > 0
                || range.remaining_cost(range.start) <= MAX_SPAN_REMCOST)
        {
            if self.ra_config.trace_alloc {
                lccc::cli::stderr_line(format_args!(
                    "[SPILL-TRACE] demote v{} @{} spans_loop={} in_loop_use={} in_loop_uses={} exposed={} recur={} remcost={} bar={} reserve={} total_spans={} site={}",
                    range.value_id,
                    range.start,
                    range.spans_loop,
                    range.span_has_in_loop_use,
                    range.span_in_loop_uses,
                    range.span_exposed_uses,
                    range.span_recurrence,
                    range.remaining_cost(range.start),
                    range.span_cost_bar,
                    range.span_reserve,
                    self.total_spans,
                    0
                ));
            }
            self.allocate_spill_slot(range.value_id);
            if self.rescue_demoted_spans {
                self.demoted_spans.push(range);
            }
            return;
        }
        // Structural auto-arming: the admission cap runs even with the
        // policy knob at 0 when the span's own measurement shows a loop
        // whose block-local shorts could fill the ENTIRE pool on their
        // own — the absolute pigeonhole: with more shorts wanting
        // registers simultaneously than registers exist, some
        // per-iteration spill is forced no matter what the spans do, and
        // demoting the excess spans up front (position-independent,
        // priced by the exposed-use model) is strictly better than
        // letting the scan's arrival order decide who spills
        // positionally. This is the mechanism that carries the ARX
        // shape: chacha20's quarter-round loop measures 17 concurrent
        // register-bound shorts against a 14-register pool, so its 16
        // loop-spanning state webs are capped at admission and the
        // shorts cycle through the freed registers (456 vs 491 insns).
        // Below the absolute threshold nothing changes: the shorts fit
        // alongside the spans with room to spare (adler32's byte loop at
        // reserve 9 and 4 after fold-only exclusion, crc32, varint —
        // measured: demoting there only added reload traffic, +17
        // stackmem in the golden gate), and the historical knob remains
        // available as an explicit override.
        // Amortization floor: a demoted span's exposed reloads are paid
        // once per read PER ITERATION, so the trade only clears when the
        // loop body has enough other work for them to amortize against.
        // zlib_ng_adler32's inlined check loop (reserve 18 after fat-
        // envelope overcounting was fixed, body ~25 positions) demoted
        // its pointers and paid +14 stackmem in the golden gate for
        // shorts that were never register-starved in the first place;
        // chacha20's quarter-round body (~150 positions) pays ~24
        // reloads against ~600 instructions of register-hungry ARX work
        // and wins massively. 96 positions is the empirical line between
        // those two bodies — roughly a full LSD/DSB delivery window.
        const STRUCTURAL_MIN_EXTENT_LEN: u32 = 96;
        let structural_pressure = range.spans_loop
            && self.ra_config.loop_span_reserve == 0
            // STRICT pigeonhole: the loop's block-local shorts, on their
            // own, outnumber the whole pool. When they merely FILL it
            // (zlib_ng_adler32's NMAX loop: peak 10 against 10) the scan
            // can home every short once the spans sort themselves out,
            // and pre-demoting spans only moves who spills (measured:
            // +7 stack slots, runtime flat). When they EXCEED it
            // (chacha20's interleaved quarter-round chains: peak 17
            // against 14) some short spills no matter what, and the
            // cap's cheap-first demotion is what hands the registers to
            // the shorts instead of the arrival order (chacha20 771ms ->
            // 442ms measured on 4f4f417d).
            && (range.span_reserve as usize) > self.available_regs.len()
            && range.span_max_extent_len >= STRUCTURAL_MIN_EXTENT_LEN;
        if range.spans_loop && (self.ra_config.loop_span_reserve > 0 || structural_pressure) {
            // Measured per-loop requirement, clamped by the policy knob:
            // the knob is a ceiling (and 0 disables), the measurement is
            // the loop's own block-local peak concurrency. Under
            // structural auto-arming the knob is absent and the
            // measurement IS the reserve.
            let reserve = if self.ra_config.loop_span_reserve > 0 {
                (range.span_reserve as usize).min(self.ra_config.loop_span_reserve)
            } else {
                range.span_reserve as usize
            };
            let allowed = self.available_regs.len().saturating_sub(reserve);
            // In-loop-useless spans are demoted first, before the count
            // check: their reloads all sit outside the loop (staged once,
            // cold), so a register held across the body buys them nothing.
            // This must run ahead of the free-register path below, which
            // would otherwise home the earliest-arriving spans
            // (function-entry pointers) and push the actually-read webs
            // out of the pool.
            //
            // "In-loop-useless" must be judged web-wide, not per range: a
            // loop-carried recurrence whose hot reads are folded into its
            // block-def point (sha256 state words a/e) has spans_loop=true
            // while its own `uses` all sit in the preheader. `mark_loop_
            // spanning` supplies merged coalesce members through the separate
            // `member_in_extent` set — deliberately NOT through
            // `uses_in_extents`, which stays per-range so the admission cap's
            // counts are untouched — so the flag reflects the whole web and
            // this rule no longer demotes the hottest values in the loop.
            if range.span_marked && !range.span_has_in_loop_use && self.total_spans > allowed {
                if self.ra_config.trace_alloc {
                    lccc::cli::stderr_line(format_args!(
                        "[SPILL-TRACE] demote v{} @{} spans_loop={} in_loop_use={} in_loop_uses={} exposed={} recur={} remcost={} bar={} reserve={} total_spans={} site={}",
                        range.value_id,
                        range.start,
                        range.spans_loop,
                        range.span_has_in_loop_use,
                        range.span_in_loop_uses,
                        range.span_exposed_uses,
                        range.span_recurrence,
                        range.remaining_cost(range.start),
                        range.span_cost_bar,
                        range.span_reserve,
                        self.total_spans,
                        1
                    ));
                }
                self.allocate_spill_slot(range.value_id);
                return;
            }
            // Pigeonhole gate: when the worklist's spans fit inside the
            // allowed count, capping could only demote a span that would
            // have been homed anyway — the exact loss measured on matmul
            // (outer-loop base pointers, few spans, uses inside the inner
            // loop) and expat (byte-classifier chains). The cap only has
            // work to do when spans OUTNUMBER the allowed registers,
            // which is also precisely when someone must spill.
            // Like-for-like: the bar is built from the shorts' plain
            // weighted-use totals, so the span's side of the comparison
            // must not include the coalesce/GEB policy boosts either
            // (those exist to protect it in EVICTION, and including them
            // here made every bumped web look too expensive to cap and
            // silently disabled the reserve).
            // Admission ceiling (measured 2026-09-08): a span read more
            // than `MAX_SPAN_LOOP_USES` times per pass through the loop it
            // spans must keep its register even when the bar would demote
            // it. Each in-loop read of a demoted span is a spill-reload:
            // memory-operand folding removes the instruction but NOT the
            // store-to-load forwarding latency, and on a loop whose body
            // is one serial dependence chain (sha256's a..h schedule,
            // read 6x per pass — measured +16% at reserve 3) that latency
            // is paid on the chain, once per read. A sparsely-read span
            // (chacha20's state words: 1-2 reads per pass, on four
            // independent column chains where the reload overlaps other
            // work) amortizes the forwarding and the freed register buys
            // the loop's single-use temporaries their in-place chain.
            // The retired 2026-09-07 frequency FLOOR (>= 3 uses required
            // to demote) had this test backwards for both shapes: it
            // blocked chacha20's 1-2-read webs while admitting sha256's
            // 6-read ones.
            // Absolute demotion ceiling under auto-arming (2026-09-08):
            // the bar alone cannot separate the ARX shape from the
            // unrolled-accumulator shape, because the bar is DERIVED from
            // the same loop's shorts — an unrolled byte-load chain's
            // single-use temporaries carry huge weighted costs, so the
            // bar grows with exactly the loop that should not be
            // demoted (zlib_ng_adler32's inlined NMAX loop: bar 7750,
            // its checksum webs cost 110-1100, and demoting them bought
            // nothing — the loop's shorts were never register-starved;
            // it merely paid their reload traffic as +14 stack slots).
            // chacha20's ARX state webs cost 11-21 against bar 89 — a
            // ~50x separation no relative bar can express. Under
            // auto-arming (no explicit knob) a span is demotable only
            // when its whole remaining weighted cost is trivial; the
            // explicit knob keeps the bar-only contract.
            // A FOLDED in-loop read (in-loop use count above the
            // exposed count) must keep its register: spilling does not
            // produce a priced reload, it DESTROYS the memory-operand
            // fold and stages the base into a register before every use
            // — unpriced, per-iteration cost. This is the adler32
            // marching-pointer lesson from the valve experiments, applied
            // at admission where it belongs.
            let worth_capping = self.span_admission_demotion_allowed(&range);
            if self.total_spans > allowed && worth_capping {
                if self.loop_spanned_register_count() >= allowed {
                    if self.ra_config.trace_alloc {
                        lccc::cli::stderr_line(format_args!(
                            "[SPILL-TRACE] demote v{} @{} spans_loop={} in_loop_use={} in_loop_uses={} exposed={} recur={} remcost={} bar={} reserve={} total_spans={} site={}",
                            range.value_id,
                            range.start,
                            range.spans_loop,
                            range.span_has_in_loop_use,
                            range.span_in_loop_uses,
                            range.span_exposed_uses,
                            range.span_recurrence,
                            range.remaining_cost(range.start),
                            range.span_cost_bar,
                            range.span_reserve,
                            self.total_spans,
                            2
                        ));
                    }
                    self.allocate_spill_slot(range.value_id);
                    return;
                }
                // Under the cap: a span may take a FREE register but never
                // evicts — evicting a short range to make room for a span
                // is exactly the theft the cap prevents, and span-vs-span
                // eviction is zero-sum (it only moves the spill).
                if let Some(reg) = self.find_free_register(&range) {
                    self.commit_assignment(range, reg);
                    return;
                }
                if self.ra_config.trace_alloc {
                    lccc::cli::stderr_line(format_args!(
                        "[SPILL-TRACE] demote v{} @{} spans_loop={} in_loop_use={} in_loop_uses={} exposed={} recur={} remcost={} bar={} reserve={} total_spans={} site={}",
                        range.value_id,
                        range.start,
                        range.spans_loop,
                        range.span_has_in_loop_use,
                        range.span_in_loop_uses,
                        range.span_exposed_uses,
                        range.span_recurrence,
                        range.remaining_cost(range.start),
                        range.span_cost_bar,
                        range.span_reserve,
                        self.total_spans,
                        3
                    ));
                }
                self.allocate_spill_slot(range.value_id);
                return;
            }
            // Spans fit: ordinary path (free register or cost-model
            // eviction) with no admission restriction.
        }

        if let Some(reg) = self.find_free_register(&range) {
            if self.ra_config.trace_alloc {
                for active in &self.active {
                    if let Some(&areg) = self.assignments.get(&active.range.value_id) {
                        if areg == reg
                            && (if self.segment_mode {
                                active.range.conflicts_with_segments(&range)
                            } else {
                                active.range.conflicts_with(&range)
                            })
                        {
                            lccc::cli::stderr_line(format_args!(
                                "[ALLOC-BUG] Assigning val{}[{}-{}] to reg={} but val{}[{}-{}] already in reg={}!",
                                range.value_id,
                                range.start,
                                range.end,
                                reg.0,
                                active.range.value_id,
                                active.range.start,
                                active.range.end,
                                areg.0
                            ));
                        }
                    }
                }
            }
            debug_assert!(
                self.register_compatible(reg, &range),
                "find_free_register returned an interfering register"
            );
            self.commit_assignment(range, reg);
            return;
        }

        // ── In-loop-useless span demotion (pressure-gated) ────────────
        // The pool is exhausted (no free register was found above) and
        // the incoming is a span with NO read inside any loop it spans:
        // spilling it now costs only cold outside-the-loop reloads,
        // while evicting a hot active to serve it would stage hot
        // reloads through memory. Every loop extent is a natural loop
        // (back-edge-derived), so cold straight-line code never demotes.
        // Proven pressure is REQUIRED here: demoting on the old static
        // `total_spans >= pool` proxy measured pure harm on glibc_memcmp
        // (+2 stackmem — a loop-useless address span spilled although
        // the loop body had room for it). chacha20_core's two
        // loop-invariant pointer spans still demote here because their
        // loop IS pressured; when it is not, the span homes freely and
        // ordinary cost-model eviction (it is the cheapest victim) frees
        // it later if pressure ever arrives.
        if range.spans_loop && range.span_marked && !range.span_has_in_loop_use {
            if self.ra_config.trace_alloc {
                lccc::cli::stderr_line(format_args!(
                    "[SPILL-TRACE] demote v{} @{} spans_loop={} in_loop_use={} in_loop_uses={} exposed={} recur={} remcost={} bar={} reserve={} total_spans={} site={}",
                    range.value_id,
                    range.start,
                    range.spans_loop,
                    range.span_has_in_loop_use,
                    range.span_in_loop_uses,
                    range.span_exposed_uses,
                    range.span_recurrence,
                    range.remaining_cost(range.start),
                    range.span_cost_bar,
                    range.span_reserve,
                    self.total_spans,
                    4
                ));
            }
            self.allocate_spill_slot(range.value_id);
            return;
        }

        // ── Span-pressure valve (RA-PRESSURE-2) ─────────────────────────
        // A non-span range arriving at an exhausted pool may evict an
        // active loop-spanning range whose remaining reads are few and
        // which is not recurrence-carried. This is the position-aware
        // form of the admission cap: spans are demoted only at points of
        // real short/mid-range pressure, only as many as the pool needs
        // to reach steady-state turnover (each eviction frees a register
        // that shorts then cycle through), and never the webs whose
        // store→reload would sit on the loop's carried chain. Spans
        // arriving later still see the freed registers; nothing is
        // pre-emptively demoted.
        // `no_span_valve` (CCC_NO_SPAN_VALVE, and always set for the
        // Phase-2c leftover scan) disables the valve: the leftovers are
        // disproportionately loop state that already lost to temps once,
        // and must not lose to them again. The valve also only fires for
        // SHORT live incomings (1–2 uses spanning at most 16 points):
        // turnover requires shorts, and a dead incoming must never
        // trigger an eviction. And it only
        // fires under SPAN-LOCK (every active interval is a span):
        // span-theft is only justified when ordinary eviction has
        // nothing BUT spans to victimize (shorts fully starved);
        // otherwise evicting an ordinary short serves the incoming
        // without storing and reloading a span, and firing only
        // perturbs the scan (measured: +5 insns/+2 pushes on crc32,
        // +6 stackmem on adler32 from non-locked fires).
        if !range.spans_loop
            && !self.ra_config.no_span_valve
            && !range.uses.is_empty()
            && range.uses.len() <= MAX_VALVE_INCOMING_USES
            && range.end.saturating_sub(range.start) <= MAX_VALVE_INCOMING_LEN
            && self.pool_is_span_locked()
        {
            if let Some(evict_idx) = self.find_span_valve_victim(&range) {
                let incoming_id = range.value_id;
                if self.try_evict(evict_idx, range) {
                    return;
                }
                self.allocate_spill_slot(incoming_id);
                return;
            }
        }

        let mode = self.ra_config.evict_mode;
        let victim = if mode == 5 {
            self.find_exchange_candidate(&range)
        } else {
            self.select_evict_victim(&range, mode)
        };
        // Recurrence floor (RA-RECURRENCE-FLOOR): the incoming is a loop
        // recurrence with in-loop reads and ordinary eviction found no
        // victim (the mode-3 next-use gate vetoes every active for a
        // function-spanning incoming). Before slotting the loop's carried
        // state, try the cost-ranked floor: the cheapest non-recurrence
        // active is a strictly better victim than a hot chain's slot
        // round-trip. Fail-closed (no victim -> slot) keeps today's
        // behavior whenever every active is itself a recurrence, hinted,
        // or steal-unsafe.
        let floor_victim = if victim.is_none() {
            let idx = self
                .find_recurrence_floor_victim(&range)
                .or_else(|| self.find_phase2c_non_span_victim(&range));
            if idx.is_some() && self.ra_config.trace_alloc {
                lccc::cli::stderr_line(format_args!(
                    "[SPILL-TRACE] recurrence-floor steal for v{} @{} remcost={} site=6",
                    range.value_id,
                    range.start,
                    range.remaining_cost(range.start),
                ));
            }
            idx
        } else {
            None
        };
        if let Some(evict_idx) = victim.or(floor_victim) {
            if self.try_evict(evict_idx, range) {
                return;
            }
        } else {
            // `range` moved only on the success path above.
            if self.ra_config.trace_alloc {
                lccc::cli::stderr_line(format_args!(
                    "[SPILL-TRACE] demote v{} @{} spans_loop={} in_loop_use={} in_loop_uses={} exposed={} recur={} remcost={} bar={} reserve={} total_spans={} site={}",
                    range.value_id,
                    range.start,
                    range.spans_loop,
                    range.span_has_in_loop_use,
                    range.span_in_loop_uses,
                    range.span_exposed_uses,
                    range.span_recurrence,
                    range.remaining_cost(range.start),
                    range.span_cost_bar,
                    range.span_reserve,
                    self.total_spans,
                    5
                ));
            }
            self.allocate_spill_slot(range.value_id);
            return;
        }
        // try_evict refused (defensive): incoming was moved into it and
        // returned, so this path is unreachable. Keep a spill for the
        // type-checker if the signature ever changes.
        // (try_evict takes `range` by value; on failure it must not
        // consume — see try_evict.)
    }

    /// True when every active interval is a loop-spanning range: the pool
    /// is span-locked and ordinary eviction can only victimize spans.
    /// (The pool is never empty on the valve path — it runs only when no
    /// free register was found — so the vacuous-true case is unreachable;
    /// the explicit guard documents that instead of relying on it.)
    fn pool_is_span_locked(&self) -> bool {
        !self.active.is_empty() && self.active.iter().all(|a| a.range.spans_loop)
    }

    /// Span-pressure valve victim: the active, steal-safe loop-spanning
    /// range with the fewest future use points at the incoming's start,
    /// provided that count is within
    /// `MIN_VALVE_SPAN_FUTURE_USES..=MAX_VALVE_SPAN_FUTURE_USES` and the
    /// span passes the valve demotion gate
    /// (`span_valve_demotion_allowed`: shared core plus the PERF-03
    /// position-aware relief for single-use slot-operand-only spans).
    /// Ties break to the farthest next use (Braun–Hack MIN: the victim
    /// whose register is least urgently needed). Falls through to the
    /// ordinary eviction when no span qualifies — today's behavior for
    /// every loop whose spans carry recurrences or still have reads to
    /// serve (sha256's schedule, fannkuch's counters, matmul's base
    /// pointers).
    fn find_span_valve_victim(&self, incoming: &LiveRange) -> Option<usize> {
        let mut best_idx: Option<usize> = None;
        let mut best_future = u32::MAX;
        let mut best_next_use = 0u32;
        for (idx, interval) in self.active.iter().enumerate() {
            let victim = &interval.range;
            if !victim.spans_loop
                || !self.span_valve_demotion_allowed(victim, incoming)
                || !self.register_steal_is_safe(victim.value_id, incoming)
            {
                continue;
            }
            // The valve must not break the admission cap's accounting: a
            // span homed under an armed cap holds one of the allowed
            // slots; evicting it merely frees the slot earlier. No span
            // under the cap is ever evicted BY a span (the cap forbids
            // span-vs-span eviction); the valve only ever hands a span's
            // register to a non-span.
            let fut = Self::future_uses(victim, incoming.start);
            if fut < MIN_VALVE_SPAN_FUTURE_USES || fut > MAX_VALVE_SPAN_FUTURE_USES {
                continue;
            }
            let nxt = next_use_after(victim, incoming.start);
            if fut < best_future || (fut == best_future && nxt > best_next_use) {
                best_idx = Some(idx);
                best_future = fut;
                best_next_use = nxt;
            }
        }
        best_idx
    }

    /// Recurrence floor victim: the cheapest non-recurrence, steal-safe,
    /// non-hinted active range, for an incoming loop RECURRENCE that
    /// ordinary eviction refused to serve.
    ///
    /// This is the second pass at the no-victim demotion site. The mode-3
    /// next-use gate compares the victim's next use against the INCOMING's
    /// death point; for a function-spanning recurrence every active's next
    /// use lies inside its life, so the gate vetoes every steal and the
    /// incoming — the loop's carried state, with reads ON the dependence
    /// chain — is slotted while loop-invariant and cold spans keep their
    /// registers. That inversion is the single most expensive shape this
    /// allocator produces (linux_rbtree's outer-loop cursors: 4 slot
    /// round-trips per iteration where GCC keeps 4 registers; the sha256
    /// `a..h` lesson and the lz4 `ip` 3.3x are the same inversion at
    /// different sites).
    ///
    /// The floor's victim policy is deliberately NARROWER than ordinary
    /// eviction: recurrence-carried victims are never touched (their
    /// reload sits on their own loop's carried chain — one hot chain is
    /// never a fair price for another), ABI-hinted values are codegen
    /// contracts, and the search is cost-ranked by the SAME
    /// position-relative `spill_cost_at(pos)` the mode-6 rank uses, so the
    /// victim chosen is the one whose reload traffic is cheapest at the
    /// point of the steal. There is no churn risk: the incoming never held
    /// a register (this path only runs when it would otherwise be slotted),
    /// and the victim is demoted permanently — linear scan is single-pass.
    ///
    /// Gate: the incoming must be a MARKED span recurrence with in-loop
    /// uses; `no_recurrence_floor` (`CCC_RA_NO_RECURRENCE_FLOOR`) is the
    /// diagnostic kill switch.
    fn find_recurrence_floor_victim(&self, incoming: &LiveRange) -> Option<usize> {
        if self.active.is_empty() || self.ra_config.no_recurrence_floor {
            return None;
        }
        if !(incoming.spans_loop
            && incoming.span_marked
            && incoming.span_recurrence
            && incoming.span_has_in_loop_use)
        {
            return None;
        }
        let pos = incoming.start;
        // Every slot access the two sides pay per pass through the loop, not
        // the remaining-use total: a recurrence is READ and WRITTEN on every
        // iteration, and the write is mandatory -- the value must be in memory
        // before each call inside the loop it spans.  A loop-invariant span is
        // never written there; it pays a reload only where its block runs.
        // Pricing the recurrence at one use per in-loop read therefore
        // under-states it by exactly the store the co-tenant does not pay, and
        // that is the difference between a chain of slot round-trips and a
        // reload on the path that reads the invariant.  Counted here rather
        // than in `spill_cost_at`, which is shared with ordinary eviction.
        let incoming_cost = incoming.spill_cost_at(pos).saturating_mul(2);
        if incoming_cost == 0 {
            return None;
        }
        let mut best_idx: Option<usize> = None;
        let mut best_cost = u64::MAX;
        let mut best_next_use = 0u32;
        for (idx, interval) in self.active.iter().enumerate() {
            // Never trade one hot chain for another.
            if interval.range.span_marked && interval.range.span_recurrence {
                continue;
            }
            // Nor for one that the test above does not see: the web spans
            // no loop that was measured, or the value is the source of a
            // latch copy with a home of its own. zstd_count's query loop
            // lost `state = state * 1664525 + 1013904223` here: the sum is
            // read four times in the body, so it is no member of the phi's
            // web, and its slot put a store and a reload between one query
            // and the next (+5 % to +7 % wall clock, 301 paired rounds).
            if interval.range.carried_round_loop {
                continue;
            }
            // ABI-hinted values are a codegen contract (see
            // select_evict_victim's hint guard for the corruption this
            // prevents).
            if interval.range.reg_hint.is_some() {
                continue;
            }
            if !self.register_steal_is_safe(interval.range.value_id, incoming) {
                continue;
            }
            // Same cascade bound the span-steal path uses: a span that won
            // its register by eviction may only lose it to an incoming of
            // equal-or-higher generation, so floor steals cannot ping-pong
            // through the pool.
            if interval.range.cascade > incoming.cascade {
                continue;
            }
            let cost = interval.range.spill_cost_at(pos);
            if cost == 0 {
                // A zero-remaining-cost victim expires on its own; taking
                // it would mask a real pressure signal for nothing. The
                // ordinary scan reuses the register at expiry.
                continue;
            }
            if cost >= incoming_cost {
                continue;
            }
            let nxt = next_use_after(&interval.range, pos);
            if cost < best_cost || (cost == best_cost && nxt > best_next_use) {
                best_idx = Some(idx);
                best_cost = cost;
                best_next_use = nxt;
            }
        }
        best_idx
    }

    /// Phase-2c fallback victim: when ordinary eviction and the recurrence
    /// floor refuse to evict a short non-loop-spanning active for a hot
    /// in-loop-used span (e.g. a 2-instruction depth-2 cast holding `%rbp`
    /// across the entry of a depth-3 loop invariant), allow eviction when the
    /// incoming span's remaining spill cost dominates the non-span victim by
    /// at least 4x.
    fn find_phase2c_non_span_victim(&self, incoming: &LiveRange) -> Option<usize> {
        if !self.phase2c_span_over_local
            || self.active.is_empty()
            || incoming.slot_operand_only
            || !(incoming.spans_loop && incoming.span_marked && incoming.span_has_in_loop_use)
        {
            return None;
        }
        let pos = incoming.start;
        let incoming_cost = incoming.spill_cost_at(pos);
        if incoming_cost == 0 {
            return None;
        }
        let mut best_idx: Option<usize> = None;
        let mut best_cost = u64::MAX;
        let mut best_next_use = 0u32;
        for (idx, interval) in self.active.iter().enumerate() {
            if interval.range.spans_loop || interval.range.reg_hint.is_some() {
                continue;
            }
            if !self.register_steal_is_safe(interval.range.value_id, incoming)
                || interval.range.cascade > incoming.cascade
            {
                continue;
            }
            let cost = interval.range.spill_cost_at(pos);
            if cost == 0 || incoming_cost < cost.saturating_mul(4) {
                continue;
            }
            let nxt = next_use_after(&interval.range, pos);
            if cost < best_cost || (cost == best_cost && nxt > best_next_use) {
                best_idx = Some(idx);
                best_cost = cost;
                best_next_use = nxt;
            }
        }
        best_idx
    }

    /// Distinct registers currently held by loop-spanning active ranges —
    /// the quantity the admission cap limits.
    fn loop_spanned_register_count(&self) -> usize {
        let mut regs: Vec<PhysReg> = Vec::new();
        for interval in &self.active {
            if interval.range.spans_loop && !regs.contains(&interval.phys_reg) {
                regs.push(interval.phys_reg);
            }
        }
        regs.len()
    }

    fn commit_assignment(&mut self, range: LiveRange, reg: PhysReg) {
        let next = next_use_after(&range, range.start);
        self.assignments.insert(range.value_id, reg);
        // First point at which the register is free again. Saturating:
        // a range ending at u32::MAX must not wrap to 0 and look free.
        self.occupy_register(reg, range.end.saturating_add(1));
        let occupancy_end = range.end;
        // RA-05: record exact occupancy spans (half-open). Fat coverage is
        // the single span [start, end+1); segment coverage contributes
        // [s, e+1) per closed segment.
        let occupancy_spans: Vec<(u32, u32)> = if range.segments.is_empty() {
            vec![(range.start, range.end.saturating_add(1))]
        } else {
            range
                .segments
                .iter()
                .map(|&(s, e)| (s, e.saturating_add(1)))
                .collect()
        };
        if self.segment_mode {
            self.insert_occupancy(reg, &occupancy_spans);
        }
        self.active.push(ActiveInterval {
            range,
            phys_reg: reg,
            occupancy_end,
            next_use: Some(next),
            occupancy_spans,
        });
    }

    /// Merge half-open spans into a register's sorted occupancy union.
    fn insert_occupancy(&mut self, reg: PhysReg, spans: &[(u32, u32)]) {
        let entry = self.reg_occupancy.entry(reg).or_default();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(entry.len() + spans.len());
        let (mut i, mut j) = (0usize, 0usize);
        while i < entry.len() || j < spans.len() {
            let next = if j == spans.len() || (i < entry.len() && entry[i] <= spans[j]) {
                let v = entry[i];
                i += 1;
                v
            } else {
                let v = spans[j];
                j += 1;
                v
            };
            if let Some(last) = merged.last_mut() {
                if next.0 <= last.1 {
                    last.1 = last.1.max(next.1);
                    continue;
                }
            }
            merged.push(next);
        }
        *entry = merged;
    }

    /// Subtract `removed` (sorted, disjoint, half-open) from a register's
    /// occupancy union. Only the evicted victim's post-cut coverage is
    /// removed — other holders keep theirs (they never properly overlap
    /// the victim, at most a single die-at-birth point). The boundary point
    /// of each removed span is *kept*: a later range born exactly at the
    /// cut point is still rejected by the rotation check, matching the fat
    /// model's cross-wave seed conservatism.
    fn subtract_from_occupancy(&mut self, reg: PhysReg, removed: &[(u32, u32)]) {
        if removed.is_empty() {
            return;
        }
        let Some(entry) = self.reg_occupancy.get_mut(&reg) else {
            return;
        };
        // Shrink each removed span to its interior (rs+1, re): keep the
        // boundary point rs in the union.
        let interiors: Vec<(u32, u32)> = removed
            .iter()
            .map(|&(rs, re)| (rs + 1, re))
            .filter(|&(s, e)| e > s)
            .collect();
        if interiors.is_empty() {
            return;
        }
        let mut out: Vec<(u32, u32)> = Vec::with_capacity(entry.len());
        'outer: for &(es, ee) in entry.iter() {
            let mut start = es;
            for &(rs, re) in &interiors {
                if re <= start || rs >= ee {
                    continue; // no overlap with the remaining piece
                }
                if rs > start {
                    out.push((start, rs));
                }
                start = start.max(re);
                if start >= ee {
                    continue 'outer;
                }
            }
            if start < ee {
                out.push((start, ee));
            }
        }
        *entry = out;
    }

    /// Evict `active[evict_idx]`, give its register to `incoming`.

    fn try_evict(&mut self, evict_idx: usize, incoming: LiveRange) -> bool {
        if evict_idx >= self.active.len() {
            return false;
        }
        let evicted_vid = self.active[evict_idx].range.value_id;
        let evicted_cascade = self.active[evict_idx].range.cascade;
        if !self.register_steal_is_safe(evicted_vid, &incoming) {
            return false;
        }
        let Some(reg) = self.assignments.remove(&evicted_vid) else {
            return false;
        };

        self.allocate_spill_slot(evicted_vid);

        if self.ra_config.trace_allocstats {
            lccc::cli::stderr_line(format_args!(
                "[EVICT] val{} reg={} -> val{}[{}] fut_in={}",
                evicted_vid,
                reg.0,
                incoming.value_id,
                incoming.start,
                incoming.uses.len()
            ));
        }

        let mut incoming = incoming;
        incoming.cascade = evicted_cascade.saturating_add(1);
        let mut evicted = self.active.swap_remove(evict_idx);
        evicted.occupancy_end = incoming.start;
        // RA-05: the victim keeps its pre-cut occupancy; everything from the
        // incoming's start onward is handed to the incoming range.
        if self.segment_mode {
            let cut = incoming.start;
            let full_spans = evicted.occupancy_spans.clone();
            evicted.occupancy_spans = full_spans
                .iter()
                .map(|&(s, e)| (s, e.min(cut.max(s))))
                .filter(|&(s, e)| e > s)
                .collect();
            let removed: Vec<(u32, u32)> = full_spans
                .iter()
                .map(|&(s, e)| (s.max(cut), e))
                .filter(|&(s, e)| e > s)
                .collect();
            self.subtract_from_occupancy(reg, &removed);
        }
        self.handled.push(evicted);
        self.commit_assignment(incoming, reg);
        true
    }

    /// [`Self::rescue_demoted_spans`]: after the scan, hand each demoted span
    /// a register that is free over its whole coverage, costliest first.
    ///
    /// The occupancy record is complete by now, and the test is the strict
    /// one: no point shared with any span on the register in segment mode,
    /// nothing on the register from the range's start on otherwise.  (The
    /// scan also lets a range share the point at which another dies; that
    /// call is made against the ACTIVE set, which has moved on.)  A rescued
    /// span enters the record like any other assignment, so the next one
    /// sees it.  A register some range already uses goes first: a fresh
    /// callee-saved register is a push and a pop.
    fn rescue_spans_into_idle_registers(&mut self) {
        let mut demoted = std::mem::take(&mut self.demoted_spans);
        if demoted.is_empty() {
            return;
        }
        demoted.sort_by(|a, b| {
            b.remaining_cost(b.start)
                .cmp(&a.remaining_cost(a.start))
                .then_with(|| a.start.cmp(&b.start))
                .then_with(|| a.value_id.cmp(&b.value_id))
        });
        for range in demoted {
            let free = |reg: &PhysReg| {
                if self.segment_mode {
                    self.register_free_for_segments(*reg, &range)
                } else {
                    self.reg_free_until.get(reg).copied().unwrap_or(0) <= range.start
                }
            };
            let touched = |reg: &PhysReg| self.reg_free_until.get(reg).is_some_and(|&u| u > 0);
            let pick = self
                .available_regs
                .iter()
                .copied()
                .find(|reg| touched(reg) && free(reg))
                .or_else(|| self.available_regs.iter().copied().find(free));
            let Some(reg) = pick else {
                continue;
            };
            if self.ra_config.trace_alloc {
                lccc::cli::stderr_line(format_args!(
                    "[SPILL-TRACE] rescue v{} @{} remcost={} reg={}",
                    range.value_id,
                    range.start,
                    range.remaining_cost(range.start),
                    reg.0
                ));
            }
            self.spill_slots.remove(&range.value_id);
            self.commit_assignment(range, reg);
        }
    }

    /// Full scan. Idempotent: a second call reallocates from a clean slate.
    /// Sorts here so callers that skip [`build_live_ranges`] cannot feed an
    /// unsorted worklist. Tie-break `value_id` keeps the assignment
    /// deterministic across equal start+priority.
    pub fn run(&mut self) {
        self.run_with_seed(&FxHashMap::default());
    }

    /// Like [`Self::run`], but the given `(register, spans)` pairs are
    /// applied on top of the cleared occupancy BEFORE the allocation loop.
    /// Lets a second allocation wave see the homes already handed out by an
    /// earlier wave (e.g. Phase 2's arg-register-free pass for call-argument
    /// values) so it cannot reuse a register that is still occupied by one of
    /// those values.
    ///
    /// RA-precise-seed (v12): each register's seed is a list of half-open
    /// `[start, end)` occupancy spans — the *actual* live ranges of the
    /// values earlier waves homed there. The previous fat `[0, until)` seed
    /// starved the whole function of a register whenever an earlier wave
    /// homed a value whose `end` reached a late call (e.g. printf at function
    /// end), forcing every early loop value into a stack slot. Precise spans
    /// let wave 4 reuse that register inside the loop so long as the new
    /// value's range does not overlap any seeded span.
    pub fn run_with_seed(&mut self, seed: &FxHashMap<PhysReg, Vec<(u32, u32)>>) {
        self.active.clear();
        self.handled.clear();
        self.assignments.clear();
        self.demoted_spans.clear();
        self.spill_slots.clear();
        self.next_spill_slot = 0;
        self.next_reg_idx = 0;
        self.init_registers();
        self.reg_occupancy.clear();
        if !self.ra_config.no_segment_scan
            && !self.segment_mode
            && seed.values().any(|spans| spans.len() > 1)
        {
            self.segment_mode = true;
        }
        for (reg, spans) in seed {
            // Fat-mode invariant: reg_free_until is the latest occupied point
            // (max end across spans). Fat mode cannot represent holes, so a
            // multi-span seed collapses to [0, max_end) there; segment mode
            // records each span precisely.
            let max_end = spans.iter().map(|&(_, e)| e).max().unwrap_or(0);
            if max_end > 0 {
                let cur = self.reg_free_until.entry(*reg).or_insert(0);
                *cur = (*cur).max(max_end);
            }
            if self.segment_mode && !spans.is_empty() {
                let mut sorted: Vec<(u32, u32)> = spans.iter().copied().collect();
                sorted.sort_unstable_by_key(|&(s, _)| s);
                self.insert_occupancy(*reg, &sorted);
            }
        }

        let mut ranges = std::mem::take(&mut self.ranges);
        // START ORDER IS AN INVARIANT, not a preference: the scan consults the
        // ACTIVE set at the incoming range's start, so admitting a later range
        // first parks a register on an interval that has not begun and the
        // earlier range is slotted while the pool looks occupied by a range it
        // does not overlap. Ranking an over-subscribed wave by the cost model
        // instead was measured at 5 % on `hot_web_loop` and rejected for that
        // reason (`tests/regression/check_hot_loop_register_homes.sh`). The
        // cost model decides who keeps the last register in the victim
        // selection below, which is order-independent.
        ranges.sort_by(|a, b| {
            a.start
                .cmp(&b.start)
                .then_with(|| b.priority.cmp(&a.priority))
                .then_with(|| a.value_id.cmp(&b.value_id))
        });
        for range in ranges {
            self.allocate_range(range);
        }
        self.rescue_spans_into_idle_registers();
        if self.ra_config.verify_regalloc {
            self.verify_handled_history();
        }
    }

    /// Validate the actual register-occupancy history, including ranges that
    /// expired or were evicted and therefore disappeared from final
    /// `assignments`. `occupancy_end` records the eviction cut point, so legal
    /// lifetime demotion is distinguished from a true overlapping assignment.
    ///
    /// RA-05: in segment mode the check runs on the exact half-open
    /// `occupancy_spans`. Two spans may share at most ONE point, and only
    /// when the earlier-ending side provably released the register there:
    /// either it was evicted (cut) at that boundary, or the point is its
    /// last recorded use (use-before-def with the other side's def). Any
    /// wider overlap is a real double-assignment.
    fn verify_handled_history(&self) {
        if self.segment_mode {
            self.verify_handled_history_segments();
            return;
        }
        let mut by_reg: FxHashMap<PhysReg, Vec<(u32, u32, u32)>> = FxHashMap::default();
        for interval in self.handled.iter().chain(self.active.iter()) {
            if interval.occupancy_end <= interval.range.start {
                continue;
            }
            by_reg.entry(interval.phys_reg).or_default().push((
                interval.range.start,
                interval.occupancy_end,
                interval.range.value_id,
            ));
        }
        for (reg, intervals) in &mut by_reg {
            intervals.sort_unstable();
            let mut previous: Option<(u32, u32, u32)> = None;
            for &(start, end, value) in intervals.iter() {
                if let Some((prev_start, prev_end, prev_value)) = previous {
                    assert!(
                        start >= prev_end,
                        "linear-scan history overlap: r{} v{}[{}, {}) vs v{}[{}, {})",
                        reg.0,
                        prev_value,
                        prev_start,
                        prev_end,
                        value,
                        start,
                        end
                    );
                    if end <= prev_end {
                        continue;
                    }
                }
                previous = Some((start, end, value));
            }
        }
    }

    /// Segment-mode history verifier (RA-05). See
    /// [`Self::verify_handled_history`].
    fn verify_handled_history_segments(&self) {
        // (start, end, value, cut_at_end, last_use)
        type Rec = (u32, u32, u32, bool, Option<u32>);
        let mut by_reg: FxHashMap<PhysReg, Vec<Rec>> = FxHashMap::default();
        for interval in self.handled.iter().chain(self.active.iter()) {
            let evicted = interval.occupancy_end < interval.range.end;
            let last_use = interval.range.uses.last().copied();
            if interval.occupancy_spans.is_empty() {
                // Defensive: a committed interval always records spans.
                if interval.occupancy_end <= interval.range.start {
                    continue;
                }
                by_reg.entry(interval.phys_reg).or_default().push((
                    interval.range.start,
                    interval.occupancy_end.saturating_add(1),
                    interval.range.value_id,
                    evicted,
                    last_use,
                ));
                continue;
            }
            for &(s, e) in &interval.occupancy_spans {
                if e <= s {
                    continue;
                }
                // `cut_at_end` marks spans whose end IS the eviction cut:
                // the holder's register reads provably stop there.
                let cut_at_end = evicted && e == interval.occupancy_end;
                by_reg.entry(interval.phys_reg).or_default().push((
                    s,
                    e,
                    interval.range.value_id,
                    cut_at_end,
                    last_use,
                ));
            }
        }
        for (reg, spans) in &mut by_reg {
            spans.sort_unstable();
            for w in spans.windows(2) {
                let (prev, next) = (w[0], w[1]);
                if prev.1 == prev.0 || next.1 == next.0 {
                    continue;
                }
                if next.0 >= prev.1 {
                    continue; // apart or touching: fine
                }
                // Overlap. Half-open spans overlap in [next.0, prev.1).
                let shared_len = prev.1 - next.0;
                if shared_len == 1 && (prev.3 || prev.4 == Some(next.0)) {
                    // Single shared point and the earlier side provably
                    // released the register there: evicted at the cut, or
                    // its last recorded use (use-before-def).
                    continue;
                }
                panic!(
                    "segment-scan history overlap: r{} v{}[{}, {}) vs v{}[{}, {})",
                    reg.0, prev.2, prev.0, prev.1, next.2, next.0, next.1
                );
            }
        }
    }
}

/// First use at or after `pos`, or `range.end` if none.
fn next_use_after(range: &LiveRange, pos: u32) -> u32 {
    debug_assert_uses_sorted(&range.uses);
    let uses = range.uses.as_slice();
    let i = uses.partition_point(|&u| u < pos);
    if i < uses.len() { uses[i] } else { range.end }
}

/// Eviction policy selector (`RaConfig::evict_mode`, parsed from
/// `CCC_EVICT_MODE` once per invocation).
///
/// | mode | victim search | rank key |
/// |------|---------------|----------|
/// | 0 | disabled (always demote the incoming) | — |
/// | 1 | strictly-colder loop depth required | global `priority` |
/// | 2 | no loop-depth guard | global `priority` |
/// | 3 | **default** — victim's next use must be past `incoming.end` | global `priority` |
/// | 5 | exchange ([`LinearScanAllocator::find_exchange_candidate`]) | future-use count |
/// | 6 | same guards as 3 | **position-relative weighted spill cost** |
///
/// Mode 6 is the cost-model-correct order (see
/// [`LinearScanAllocator::select_evict_victim`]). Mode 3 remains the default
/// until mode 6 has a measured win on the benchmark corpus; mode 5 lost gzip
/// and stays opt-in.

/// LiveInterval → LiveRange: one IR walk for defs, uses, loop depth, hints.
/// Compatibility helper for unit tests and non-allocator analyses. The
/// production allocator passes the invocation-owned config below.
pub fn build_live_ranges(
    intervals: &[LiveInterval],
    loop_depth: &[u32],
    func: &IrFunction,
) -> Vec<LiveRange> {
    build_live_ranges_with_config(intervals, loop_depth, func, &Arc::new(RaConfig::default()))
}

pub(crate) fn build_live_ranges_with_config(
    intervals: &[LiveInterval],
    loop_depth: &[u32],
    func: &IrFunction,
    ra_config: &Arc<RaConfig>,
) -> Vec<LiveRange> {
    build_live_ranges_with_config_and_meta(intervals, loop_depth, func, ra_config, None).0
}

/// As [`build_live_ranges_with_config`], but also hands back the
/// [`RangeMetadata`] the ranges were built from. `mark_loop_spanning` needs
/// `meta.uses` to account for merged coalesce members, which own no range;
/// returning it here costs nothing (the walk already happened) and keeps the
/// leader and member sides of that web-wide sum on one numbering by
/// construction rather than by convention.
pub(crate) fn build_live_ranges_with_config_and_meta(
    intervals: &[LiveInterval],
    loop_depth: &[u32],
    func: &IrFunction,
    ra_config: &Arc<RaConfig>,
    use_transfer: Option<&FxHashMap<u32, Vec<u32>>>,
) -> (Vec<LiveRange>, RangeMetadata) {
    let mut meta = collect_range_metadata(func, loop_depth);
    let point_depths = point_loop_depths(func, loop_depth);
    if let Some(transfer) = use_transfer {
        meta.transfer_uses(func, transfer, &point_depths);
    }
    let pgo_point_weights = pgo_point_weights(func, ra_config);

    let mut ranges: Vec<LiveRange> = intervals
        .iter()
        .map(|interval| {
            let def_depth = meta
                .def_block
                .get(&interval.value_id)
                .and_then(|&bidx| loop_depth.get(bidx).copied())
                .unwrap_or(0);
            let use_depth = meta
                .max_use_depth
                .get(&interval.value_id)
                .copied()
                .unwrap_or(0);
            LiveRange::from_interval(*interval, def_depth.max(use_depth))
        })
        .collect();

    for range in &mut ranges {
        if let Some(uses) = meta.uses.get(&range.value_id) {
            let kept: Vec<u32> = uses
                .iter()
                .copied()
                .filter(|&u| u >= range.start && u <= range.end)
                .collect();
            // Per-use execution frequency: the loop depth of the block that
            // contains THIS use, times its PGO factor. `point_depths` is the
            // program-point -> block-depth table built alongside the same
            // dense numbering `collect_range_metadata` walks.
            let weights: Vec<u64> = kept
                .iter()
                .map(|&u| {
                    let d = point_depths.get(u as usize).copied().unwrap_or(0);
                    loop_depth_weight(d)
                        .saturating_mul(pgo_point_weights.get(&u).copied().unwrap_or(1))
                })
                .collect();
            range.set_uses_weighted(kept, weights);
        }

        let loop_weight = loop_depth_weight(range.loop_depth);
        let weighted_uses: u64 = range
            .uses
            .iter()
            .map(|u| pgo_point_weights.get(u).copied().unwrap_or(1))
            .sum();
        range.priority = weighted_uses.max(1).saturating_mul(loop_weight);
        range.follow_value = meta.hints.get(&range.value_id).copied();
        range.calculate_spill_weight();
    }

    ranges.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then_with(|| b.priority.cmp(&a.priority))
            .then_with(|| a.value_id.cmp(&b.value_id))
    });
    (ranges, meta)
}

/// Loop depth of the block owning each program point, in the dense numbering
/// shared by [`build_live_ranges`], [`collect_range_metadata`] and
/// [`pgo_point_weights`] (one point per instruction, then one per terminator,
/// in block order).
///
/// This is the block-frequency table the per-use cost model needs. Keeping it
/// as a flat `Vec` indexed by point makes the per-use lookup a bounds-checked
/// index instead of a hash probe, and makes the numbering contract explicit
/// in one place instead of implicit in three walks.
fn point_loop_depths(func: &IrFunction, loop_depth: &[u32]) -> Vec<u32> {
    let total: usize = func
        .blocks
        .iter()
        .map(|b| b.instructions.len().saturating_add(1))
        .sum();
    let mut out = Vec::with_capacity(total);
    for (block_idx, block) in func.blocks.iter().enumerate() {
        let d = loop_depth.get(block_idx).copied().unwrap_or(0);
        for _ in &block.instructions {
            out.push(d);
        }
        out.push(d); // terminator point
    }
    out
}

pub(crate) struct RangeMetadata {
    def_block: FxHashMap<u32, usize>,
    max_use_depth: FxHashMap<u32, u32>,
    /// Value id -> ascending use points (duplicates adjacent, one per operand
    /// occurrence), in the same dense numbering as `loop_extents`.
    pub(crate) uses: FxHashMap<u32, Vec<u32>>,
    hints: FxHashMap<u32, u32>,
}

impl RangeMetadata {
    /// Move the base reads of deferred constant-offset fold addresses
    /// (`transfer[base]`; see `RegAllocConfig::fold_base_regs`) from each
    /// address's GEP to its accesses. A folded GEP emits nothing: the
    /// backend reads `base`'s register at every access instead, so the
    /// GEP's own use of `base` (one point, the GEP's) is replaced by the
    /// address's use points. Adding them instead double-counts each
    /// adjacent `GEP p, C` + load pair and inflates cold bases.
    ///
    /// `max_use_depth[base]` is recomputed exactly from the final points
    /// (`point_depths` is the same dense numbering), so a GEP in a deeper
    /// block than all of its accesses no longer props up the base's depth.
    /// An address with no use point is left alone (nothing reads it).
    fn transfer_uses(
        &mut self,
        func: &IrFunction,
        transfer: &FxHashMap<u32, Vec<u32>>,
        point_depths: &[u32],
    ) {
        let moved: FxHashSet<u32> = transfer.values().flatten().copied().collect();
        let mut def_point: FxHashMap<u32, u32> = FxHashMap::default();
        let mut point = 0u32;
        for block in &func.blocks {
            for inst in &block.instructions {
                if let Some(dest) = inst.dest()
                    && moved.contains(&dest.0)
                {
                    def_point.insert(dest.0, point);
                }
                point = point.saturating_add(1);
            }
            point = point.saturating_add(1);
        }
        for (&base, addrs) in transfer {
            let mut gained: Vec<u32> = Vec::new();
            let mut retired: Vec<u32> = Vec::new();
            for v in addrs {
                let Some(points) = self.uses.get(v).filter(|p| !p.is_empty()) else {
                    continue;
                };
                gained.extend_from_slice(points);
                if let Some(&g) = def_point.get(v) {
                    retired.push(g);
                }
            }
            if gained.is_empty() {
                continue;
            }
            let entry = self.uses.entry(base).or_default();
            for g in retired {
                // One occurrence per GEP: a constant-offset GEP reads its
                // base exactly once. Points are sorted ascending.
                if let Ok(idx) = entry.binary_search(&g) {
                    entry.remove(idx);
                }
            }
            entry.extend(gained);
            entry.sort_unstable();
            let depth = entry
                .iter()
                .map(|&p| point_depths.get(p as usize).copied().unwrap_or(0))
                .max()
                .unwrap_or(0);
            if depth == 0 {
                self.max_use_depth.remove(&base);
            } else {
                self.max_use_depth.insert(base, depth);
            }
        }
    }
}

/// Single walk: def sites, use points, hottest use-site loop depth, hints.
///
/// Point numbering matches [`pgo_point_weights`].
fn collect_range_metadata(func: &IrFunction, loop_depth: &[u32]) -> RangeMetadata {
    let mut meta = RangeMetadata {
        def_block: FxHashMap::default(),
        max_use_depth: FxHashMap::default(),
        uses: FxHashMap::default(),
        hints: FxHashMap::default(),
    };
    let mut point = 0u32;

    for (block_idx, block) in func.blocks.iter().enumerate() {
        let bdepth = loop_depth.get(block_idx).copied().unwrap_or(0);
        for inst in &block.instructions {
            if let Some(dest) = inst.dest() {
                // SSA: one def. First write wins if IR is broken.
                meta.def_block.entry(dest.0).or_insert(block_idx);
            }
            if let Some((consumer, producer)) = hint_from_instruction(inst) {
                meta.hints.entry(consumer).or_insert(producer);
            }
            record_instruction_uses(inst, point, bdepth, &mut meta);
            point = point.saturating_add(1);
        }
        record_terminator_uses(&block.terminator, point, bdepth, &mut meta);
        point = point.saturating_add(1);
    }
    meta
}

fn record_instruction_uses(inst: &Instruction, point: u32, bdepth: u32, meta: &mut RangeMetadata) {
    // Same visitors as liveness: Intrinsic args, InlineAsm inputs, atomic
    // pointers, SetReturnF*Second, Phi incoming (Phi is an *instruction*
    // in this IR, not a terminator).
    for_each_operand_in_instruction(inst, |op| {
        if let Operand::Value(v) = op {
            record_use(v.0, point, bdepth, meta);
        }
    });
    for_each_value_use_in_instruction(inst, |v| {
        record_use(v.0, point, bdepth, meta);
    });
}

/// Terminator operands via the canonical visitor so a future
/// `Invoke` / `Catch` / `Cleanup` variant cannot be forgotten. Today the
/// IR has four value-carrying terminators (Return, CondBranch,
/// IndirectBranch, Switch); Branch and Unreachable carry none. Phi
/// incoming values are **not** terminator operands — they live on
/// `Instruction::Phi` and are recorded above.
fn record_terminator_uses(term: &Terminator, point: u32, bdepth: u32, meta: &mut RangeMetadata) {
    for_each_operand_in_terminator(term, |op| {
        if let Operand::Value(v) = op {
            record_use(v.0, point, bdepth, meta);
        }
    });
}

#[inline]
fn record_use(vid: u32, point: u32, bdepth: u32, meta: &mut RangeMetadata) {
    meta.uses.entry(vid).or_default().push(point);
    if bdepth != 0 {
        let entry = meta.max_use_depth.entry(vid).or_insert(0);
        *entry = (*entry).max(bdepth);
    }
}

/// Bounded PGO hotness per program point. Missing profile → empty map →
/// every use weights 1 (pure loop-depth heuristic).
///
/// Default `CCC_PGO_WEIGHT_MAX=1` (neutral). A 4× cap was measured as a
/// +4.7 % gzip-compress regression: it double-counts `10^loop_depth` and
/// makes inner-loop temps near-unevictable (+16 slot accesses in
/// `longest_match`).
fn pgo_point_weights(func: &IrFunction, ra_config: &RaConfig) -> FxHashMap<u32, u64> {
    let mut out = FxHashMap::default();
    let Some(fp) = crate::pgo::active_profile_for_function(func) else {
        return out;
    };
    let max = fp.block_counts.values().copied().max().unwrap_or(0);
    if max == 0 {
        return out;
    }
    let max_factor = ra_config.pgo_weight_max;
    let span = max_factor - 1;
    let mut point = 0u32;
    for block in &func.blocks {
        let count = fp.block_count(block.label);
        let factor = if count == 0 {
            1
        } else {
            1 + (count.saturating_mul(span) / max).min(span)
        };
        for _ in &block.instructions {
            out.insert(point, factor);
            point = point.saturating_add(1);
        }
        out.insert(point, factor);
        point = point.saturating_add(1);
    }
    out
}

/// Producer→consumer hint for one instruction, or `None`.
///
/// Recorded only for emitters that compute **into** the destination with
/// the operand pre-loaded, so die-at-birth sharing deletes a copy instead
/// of clobbering a live operand:
///
/// - FP BinOp **LHS** (`emit_float_binop_into_reg`). RHS would be
///   clobbered by the LHS load (`subsd %xmm4,%xmm4` ≡ 0).
/// - GPR simple ALU **LHS** (`emit_alu_reg_direct`: Add/Sub/And/Or/Xor/Mul,
///   not i128). Same RHS rule (`or %r9,%r9` ≡ 0).
/// - Copy (`emit_copy_value` is a no-op when dest ≡ src).
/// - GPR unary Neg/Not/Bswap (`neg/not/bswap %reg` in place).
/// - Scalar Sqrt/Fabs (`sqrtsd` / `andpd` in place).
fn hint_from_instruction(inst: &Instruction) -> Option<(u32, u32)> {
    match inst {
        Instruction::BinOp {
            dest,
            lhs: Operand::Value(lhs),
            ty,
            ..
        } if *ty == IrType::F64 || *ty == IrType::F32 => Some((dest.0, lhs.0)),
        Instruction::BinOp {
            dest,
            lhs: Operand::Value(lhs),
            ty,
            op,
            ..
        } if ty.is_integer()
            && !matches!(ty, IrType::I128 | IrType::U128)
            && matches!(
                op,
                IrBinOp::Add
                    | IrBinOp::Sub
                    | IrBinOp::And
                    | IrBinOp::Or
                    | IrBinOp::Xor
                    | IrBinOp::Mul
                    // Two-address read-modify-write forms on every target
                    // this backend ships: x86 legacy `shl/sar/shr/rol/ror
                    // %cl, %r` and the AArch64/RISC-V register forms all
                    // read the lhs in the dest register. ARX chains
                    // (chacha20/sha256: add → xor → rol) re-enter the same
                    // register at every link — the rotate was the missing
                    // hint that split each chain at `rol` and forced the
                    // accumulator round-trip (movq %rax,%r11 in the loop).
                    // Same die-at-birth gating as the ALU ops above: the
                    // share is only accepted when the lhs's final use is
                    // this instruction.
                    | IrBinOp::Shl
                    | IrBinOp::AShr
                    | IrBinOp::LShr
                    | IrBinOp::RotateLeft
                    | IrBinOp::RotateRight
            ) =>
        {
            Some((dest.0, lhs.0))
        }
        Instruction::Copy {
            dest,
            src: Operand::Value(src),
        } => Some((dest.0, src.0)),
        Instruction::Select {
            dest,
            false_val: Operand::Value(fv),
            ty,
            ..
        } if !ty.is_float() && !matches!(ty, IrType::I128 | IrType::U128 | IrType::F128) => {
            Some((dest.0, fv.0))
        }
        Instruction::UnaryOp {
            dest,
            op,
            src: Operand::Value(src),
            ty,
        } if !ty.is_float()
            && !matches!(ty, IrType::I128 | IrType::U128 | IrType::F128)
            && matches!(op, IrUnaryOp::Neg | IrUnaryOp::Not | IrUnaryOp::Bswap) =>
        {
            Some((dest.0, src.0))
        }
        Instruction::Intrinsic {
            dest: Some(dest),
            op,
            args,
            ..
        } if matches!(
            op,
            IntrinsicOp::SqrtF64
                | IntrinsicOp::SqrtF32
                | IntrinsicOp::FabsF64
                | IntrinsicOp::FabsF32
                | IntrinsicOp::RoundScalarF64(_)
                | IntrinsicOp::RoundScalarF32(_)
        ) =>
        {
            match args.as_slice() {
                [Operand::Value(src)] => Some((dest.0, src.0)),
                _ => None,
            }
        }
        _ => None,
    }
}

#[expect(dead_code)]
fn find_register_hints(func: &IrFunction) -> FxHashMap<u32, u32> {
    let mut hints = FxHashMap::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Some((consumer, producer)) = hint_from_instruction(inst) {
                hints.entry(consumer).or_insert(producer);
            }
        }
    }
    hints
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── loop-span admission cap (RA-PRESSURE-1) ────────────────────────────

    fn empty_fn() -> IrFunction {
        let mut f = IrFunction::new("t".to_string(), IrType::I32, vec![], false);
        f.blocks.push(crate::ir::reexports::BasicBlock {
            label: crate::ir::reexports::BlockId(0),
            instructions: vec![],
            terminator: Terminator::Return(None),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        f
    }

    fn spanned(id: u32, start: u32, end: u32, uses: Vec<u32>, priority: u64) -> LiveRange {
        let mut r = lr(id, start, end, uses, priority);
        r.spans_loop = true;
        r.span_reserve = 1;
        r
    }

    #[test]
    fn loop_span_cap_demotes_cheap_spans_for_block_local_shorts() {
        // The bar decides, not a use-count floor: a span whose remaining
        // weighted use is worth less than one register of the loop's
        // block-local shorts (bar 10 vs rem 2) is demoted at admission so
        // the shorts get the register. This is the chacha20_core shape —
        // 16 sparsely-read state webs vs ~60 single-use quarter-round
        // temporaries — where the retired frequency floor (>= 3 in-loop
        // uses) blocked every demotion: the webs record only 1-2 uses per
        // pass because the in-body reads hit the short SSA versions, not
        // the carried web.
        let mut cheap_span = spanned(1, 0, 900, vec![100, 900], 300);
        cheap_span.span_cost_bar = 10;
        let short = lr(2, 120, 130, vec![125], 10);
        let mut cfg = RaConfig::default();
        cfg.loop_span_reserve = 1;
        let mut alloc = LinearScanAllocator::new_with_config(
            vec![short, cheap_span],
            vec![PhysReg(1)],
            &std::sync::Arc::new(cfg),
        );
        alloc.run();
        // The span arrived first (start 0) but is demoted at admission;
        // the short range is then homed.
        assert!(!alloc.assignments.contains_key(&1));
        assert!(alloc.assignments.contains_key(&2));
    }

    #[test]
    fn loop_span_bar_protects_expensive_spans() {
        // A span whose remaining use outweighs the shorts' per-register
        // value (bar 10 vs rem 50) keeps the ordinary path and outbids the
        // short range on cost — the arith_loop shape that motivated the
        // retired frequency guard, now protected by the bar instead.
        let mut expensive = spanned(1, 0, 900, (100..150).collect(), 300);
        expensive.span_cost_bar = 10;
        let short = lr(2, 120, 130, vec![125], 10);
        let mut cfg = RaConfig::default();
        cfg.loop_span_reserve = 1;
        let mut alloc = LinearScanAllocator::new_with_config(
            vec![short, expensive],
            vec![PhysReg(1)],
            &std::sync::Arc::new(cfg),
        );
        alloc.run();
        assert!(alloc.assignments.contains_key(&1));
        assert!(!alloc.assignments.contains_key(&2));
    }

    #[test]
    fn mark_loop_spanning_measures_the_block_local_peak() {
        // Loop extent [100, 500]. Two chains of short ranges inside:
        // v1..v3 overlap pairwise (peak 2), v4 runs alone after them.
        // The spanning web must be flagged with reserve == 2.
        // v2, v3, v4 are all live together on [180, 200] (peak 3); v5
        // runs alone after them.
        let mut ranges = vec![
            lr(1, 10, 900, vec![10, 900], 40), // spans the loop
            lr(2, 110, 200, vec![150], 10),
            lr(3, 150, 260, vec![200], 10),
            lr(4, 180, 300, vec![250], 10),
            lr(5, 400, 480, vec![450], 10),
        ];
        mark_loop_spanning(
            &mut ranges,
            &[(100, 500)],
            &FxHashMap::default(),
            &empty_fn(),
            &FxHashMap::default(),
            true,
            &[],
        );
        let web = ranges.iter().find(|r| r.value_id == 1).unwrap();
        assert!(web.spans_loop);
        assert_eq!(web.span_reserve, 3);
        for id in 2..=5 {
            let r = ranges.iter().find(|r| r.value_id == id).unwrap();
            assert!(!r.spans_loop);
            assert_eq!(r.span_reserve, 0);
        }
        // A loop with no block-local pressure: the span keeps a reserve of
        // 1 (the floor), i.e. effectively no cap beyond one register.
        let mut ranges = vec![lr(1, 10, 900, vec![10, 900], 40)];
        mark_loop_spanning(
            &mut ranges,
            &[(100, 500)],
            &FxHashMap::default(),
            &empty_fn(),
            &FxHashMap::default(),
            true,
            &[],
        );
        assert_eq!(ranges[0].span_reserve, 1);
    }

    #[test]
    fn mark_loop_spanning_covers_only_whole_extents() {
        let mut ranges = vec![
            lr(1, 10, 400, vec![10, 400], 40),   // covers [50,390]
            lr(2, 100, 110, vec![105], 10),      // strictly inside the loop
            lr(3, 380, 420, vec![385, 415], 20), // enters the tail, no header
            lr(4, 5, 45, vec![40], 10),          // ends before the latch
        ];
        mark_loop_spanning(
            &mut ranges,
            &[(50, 390)],
            &FxHashMap::default(),
            &empty_fn(),
            &FxHashMap::default(),
            true,
            &[],
        );
        let flag =
            |rs: &[LiveRange], id: u32| rs.iter().find(|r| r.value_id == id).unwrap().spans_loop;
        // Only the range whose envelope covers the whole loop extent spans.
        assert!(flag(&ranges, 1));
        assert!(!flag(&ranges, 2));
        assert!(!flag(&ranges, 3));
        assert!(!flag(&ranges, 4));
        // A hole over the whole extent: the value is alive ahead of the
        // loop and behind it, and the loop is on no path between the two.
        // It holds no register while the loop runs and is no span. Alive
        // in a part of the extent, it is one.
        let mut ranges = vec![
            lr(1, 10, 400, vec![10, 400], 40),
            lr(2, 10, 400, vec![10, 400], 40),
            lr(3, 10, 400, vec![10, 400], 40),
            lr(4, 10, 400, vec![10, 400], 40),
        ];
        ranges[1].set_segments(vec![(10, 49), (391, 400)]);
        ranges[2].set_segments(vec![(10, 50), (391, 400)]);
        ranges[3].set_segments(vec![(10, 20), (390, 400)]);
        mark_loop_spanning(
            &mut ranges,
            &[(50, 390)],
            &FxHashMap::default(),
            &empty_fn(),
            &FxHashMap::default(),
            true,
            &[],
        );
        assert!(flag(&ranges, 1), "no hole data: the envelope");
        assert!(!flag(&ranges, 2), "dead from the header to the latch");
        assert!(flag(&ranges, 3), "alive at the header");
        assert!(flag(&ranges, 4), "alive at the latch");
        // Empty extent list marks nothing.
        let mut x = vec![lr(9, 0, 100, vec![1], 1)];
        mark_loop_spanning(
            &mut x,
            &[],
            &FxHashMap::default(),
            &empty_fn(),
            &FxHashMap::default(),
            true,
            &[],
        );
        assert!(!x[0].spans_loop);
    }

    /// The slot-operand classification: a value whose every use is the RHS
    /// of an integer compare is `slot_operand_only` (its spill slot is
    /// served with zero instructions — `cmpq N(%rsp), %rax`); any other use
    /// context (compare LHS, ALU operand, float compare, alloca-derived
    /// operand) disqualifies, and a coalesced web member with a
    /// latency-exposed use disqualifies the leader. The classification runs
    /// even without loops (the cost-ratio escape is loop-independent), and
    /// is x86-64-only (the i686 emitter deliberately stages slotted compare
    /// operands through %ecx for deferred-slot safety; ARM/RISC-V have no
    /// memory-operand compares at all).
    #[test]
    fn slot_operand_classification_is_position_type_and_web_exact() {
        if crate::common::types::target_elf_machine() != crate::backend::elf::EM_X86_64 {
            return; // classification disabled off x86-64
        }
        use crate::ir::reexports::{IrCmpOp, Value};
        let v = |id: u32| Operand::Value(Value(id));
        let mut f = IrFunction::new("t".to_string(), IrType::I32, vec![], false);
        f.blocks.push(crate::ir::reexports::BasicBlock {
            label: crate::ir::reexports::BlockId(0),
            instructions: vec![
                // point 0: v2 folds (rhs); v1 (lhs) does not.
                Instruction::Cmp {
                    dest: Value(10),
                    op: IrCmpOp::Slt,
                    lhs: v(1),
                    rhs: v(2),
                    ty: IrType::I64,
                },
                // point 1: v3 folds (rhs); v2 as LHS disqualifies v2.
                Instruction::Cmp {
                    dest: Value(11),
                    op: IrCmpOp::Slt,
                    lhs: v(2),
                    rhs: v(3),
                    ty: IrType::I64,
                },
                // point 2: v4 has an ALU use (v8 is the web-member probe).
                Instruction::BinOp {
                    dest: Value(12),
                    op: IrBinOp::Add,
                    lhs: v(4),
                    rhs: v(8),
                    ty: IrType::I32,
                },
                // point 3: v4 also folds here — but not everywhere.
                Instruction::Cmp {
                    dest: Value(13),
                    op: IrCmpOp::Slt,
                    lhs: v(1),
                    rhs: v(4),
                    ty: IrType::I64,
                },
                // point 4: an alloca whose address value is compared...
                Instruction::Alloca {
                    dest: Value(5),
                    ty: IrType::Ptr,
                    size: 8,
                    align: 0,
                    volatile: false,
                    semantic_volatile: false,
                },
                // point 5: ...as rhs (excluded: the slot holds the object).
                Instruction::Cmp {
                    dest: Value(14),
                    op: IrCmpOp::Slt,
                    lhs: v(1),
                    rhs: v(5),
                    ty: IrType::I64,
                },
                // point 6: v7 in a FLOAT compare (excluded).
                Instruction::Cmp {
                    dest: Value(15),
                    op: IrCmpOp::Slt,
                    lhs: v(6),
                    rhs: v(7),
                    ty: IrType::F64,
                },
            ],
            terminator: Terminator::Return(Some(v(10))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        // meta_uses on the same dense numbering the classification walk
        // uses (one point per instruction, terminator after the block).
        let mut meta_uses: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
        meta_uses.insert(1, vec![0, 1, 5]);
        meta_uses.insert(2, vec![0, 1]);
        meta_uses.insert(3, vec![1]);
        meta_uses.insert(4, vec![2, 3]);
        meta_uses.insert(5, vec![5]);
        meta_uses.insert(6, vec![6]);
        meta_uses.insert(7, vec![6]);
        meta_uses.insert(8, vec![2]);
        // v3 (leader) carries the coalesced member v8 whose only use is the
        // ALU operand at point 2 — the web is disqualified.
        let mut coalesce_member_of: FxHashMap<u32, u32> = FxHashMap::default();
        coalesce_member_of.insert(8, 3);
        let mut ranges = vec![
            lr(1, 0, 5, vec![0, 1, 5], 10),
            lr(2, 0, 1, vec![0, 1], 10),
            lr(3, 1, 2, vec![1], 10),
            lr(4, 2, 3, vec![2, 3], 10),
            lr(5, 4, 5, vec![5], 10),
            lr(6, 6, 6, vec![6], 10),
            lr(7, 6, 6, vec![6], 10),
        ];
        // EMPTY loop extents on purpose: the classification must not depend
        // on the function having a loop (the escape does not).
        mark_loop_spanning(
            &mut ranges,
            &[],
            &coalesce_member_of,
            &f,
            &meta_uses,
            true,
            &[],
        );
        let flag = |rs: &[LiveRange], id: u32| {
            rs.iter()
                .find(|r| r.value_id == id)
                .unwrap()
                .slot_operand_only
        };
        // v3's own use folds, but web member v8's ALU use disqualifies.
        assert!(
            !flag(&ranges, 3),
            "web member with a latency-exposed use must disqualify the leader"
        );
        // Positive control: the same v3 WITHOUT the coalesce web — its own
        // single use (point 1, integer compare RHS) now classifies.
        let mut ranges2 = vec![lr(3, 1, 2, vec![1], 10)];
        mark_loop_spanning(
            &mut ranges2,
            &[],
            &FxHashMap::default(),
            &f,
            &meta_uses,
            true,
            &[],
        );
        assert!(
            ranges2[0].slot_operand_only,
            "a value whose only use is an integer compare RHS must classify"
        );
        // Negative controls, all on the first call's ranges:
        assert!(!flag(&ranges, 1), "compare LHS never folds");
        assert!(
            !flag(&ranges, 2),
            "a value used as compare LHS anywhere is disqualified"
        );
        assert!(
            !flag(&ranges, 4),
            "an ALU use anywhere disqualifies (mixed fold/non-fold)"
        );
        assert!(
            !flag(&ranges, 5),
            "alloca-derived compare RHS is excluded (slot holds the object)"
        );
        assert!(
            !flag(&ranges, 7),
            "float compare RHS is excluded (ucomis needs registers)"
        );
    }

    #[test]
    fn loop_span_cap_spills_excess_spans_and_keeps_short_reserve() {
        // Pool of 4, reserve 1: at most 3 loop-spanning ranges may hold
        // registers; the 4th span spills at admission, and a short range
        // arriving later can still take the register the excess span did
        // not consume.
        let ranges = vec![
            spanned(1, 0, 900, vec![100, 900], 300),
            spanned(2, 0, 900, vec![100, 900], 300),
            spanned(3, 0, 900, vec![100, 900], 300),
            spanned(4, 0, 900, vec![100, 900], 300),
            lr(5, 120, 130, vec![125], 10),
            lr(6, 200, 210, vec![205], 10),
        ];
        let mut cfg = RaConfig::default();
        cfg.loop_span_reserve = 1;
        let mut alloc = LinearScanAllocator::new_with_config(
            ranges,
            vec![PhysReg(1), PhysReg(2), PhysReg(3), PhysReg(4)],
            &std::sync::Arc::new(cfg),
        );
        alloc.run();
        let homed_spans = (1..=4)
            .filter(|id| alloc.assignments.contains_key(id))
            .count();
        assert_eq!(homed_spans, 3, "cap must spill the 4th loop-spanning range");
        // Both short ranges are homed: they expire quickly and reuse the
        // register the spilled span left free.
        assert!(alloc.assignments.contains_key(&5));
        assert!(alloc.assignments.contains_key(&6));
    }

    #[test]
    fn loop_span_cap_inactive_when_spans_fit() {
        // Two spans, pool 4, reserve 1: allowed = 3 >= total_spans = 2,
        // so the pigeonhole gate keeps the cap off and the spans are homed
        // by the ordinary path.
        let ranges = vec![
            spanned(1, 0, 900, vec![100, 900], 300),
            spanned(2, 0, 900, vec![100, 900], 300),
        ];
        let mut cfg = RaConfig::default();
        cfg.loop_span_reserve = 1;
        let mut alloc = LinearScanAllocator::new_with_config(
            ranges,
            vec![PhysReg(1), PhysReg(2), PhysReg(3), PhysReg(4)],
            &std::sync::Arc::new(cfg),
        );
        alloc.run();
        assert_eq!(alloc.assignments.len(), 2);
    }

    #[test]
    fn loop_span_cap_zero_disables() {
        // reserve = 0: every span may home (pre-cap behaviour).
        let ranges = vec![
            spanned(1, 0, 900, vec![100, 900], 300),
            spanned(2, 0, 900, vec![100, 900], 300),
            spanned(3, 0, 900, vec![100, 900], 300),
            spanned(4, 0, 900, vec![100, 900], 300),
        ];
        let mut cfg = RaConfig::default();
        cfg.loop_span_reserve = 0;
        let mut alloc = LinearScanAllocator::new_with_config(
            ranges,
            vec![PhysReg(1), PhysReg(2), PhysReg(3), PhysReg(4)],
            &std::sync::Arc::new(cfg),
        );
        alloc.run();
        assert_eq!(alloc.assignments.len(), 4);
    }

    #[test]
    fn loop_span_never_evicts_a_short_range() {
        // A short range sits in the only register. A high-cost span arrives:
        // with the cap active it must NOT evict the short range (that is
        // the theft the cap prevents) — it spills instead.
        let ranges = vec![
            lr(1, 10, 20, vec![15], 5),
            spanned(2, 0, 900, vec![100, 900], 300),
        ];
        let mut cfg = RaConfig::default();
        cfg.loop_span_reserve = 1;
        let mut alloc = LinearScanAllocator::new_with_config(
            ranges,
            vec![PhysReg(1)],
            &std::sync::Arc::new(cfg),
        );
        alloc.run();
        assert!(
            alloc.assignments.contains_key(&1),
            "short range keeps its home"
        );
        assert!(
            !alloc.assignments.contains_key(&2),
            "span must not evict it"
        );
        assert!(alloc.spill_slots.contains_key(&2));
    }

    // ── span-pressure valve (RA-PRESSURE-2) ─────────────────────────────

    fn valve_span(id: u32, uses: Vec<u32>) -> LiveRange {
        // A span measured by mark_loop_spanning: in-loop reads, no
        // recurrence, cheap enough to demote under pressure.
        let mut r = spanned(id, 0, 900, uses, 60);
        r.span_marked = true;
        r.span_has_in_loop_use = true;
        r
    }

    #[test]
    fn valve_gives_exhausted_short_a_nonrecurrent_span() {
        // chacha20's shape: the span holds the only register; a block-local
        // short arrives with the pool exhausted. The valve hands the span's
        // register over — the span's remaining single read folds into a
        // memory operand, while the short would otherwise pay an acc
        // round-trip every pass.
        let ranges = vec![
            valve_span(1, vec![100, 900]),
            lr(2, 120, 130, vec![125], 20),
        ];
        let mut alloc = LinearScanAllocator::new_with_config(
            ranges,
            vec![PhysReg(1)],
            &std::sync::Arc::new(RaConfig::default()),
        );
        alloc.run();
        assert!(
            !alloc.assignments.contains_key(&1),
            "span demoted by the valve"
        );
        assert!(
            alloc.assignments.contains_key(&2),
            "short takes the register"
        );
        assert!(alloc.spill_slots.contains_key(&1));
    }

    #[test]
    fn valve_protects_recurrence_carried_spans() {
        // arith_loop's shape: the span IS the carried chain (its next value
        // is computed from itself). Demoting it puts the spill store→reload
        // on the chain itself. The ordinary path keeps the carried span
        // homed and spills the weaker incoming short (the removed
        // positional valve never demoted these either; the admission cap's
        // recurrence guard carries the same invariant).
        let mut span = valve_span(1, vec![100, 900]);
        span.span_recurrence = true;
        let ranges = vec![span, lr(2, 120, 130, vec![125], 20)];
        let mut alloc = LinearScanAllocator::new_with_config(
            ranges,
            vec![PhysReg(1)],
            &std::sync::Arc::new(RaConfig::default()),
        );
        alloc.run();
        assert!(
            alloc.assignments.contains_key(&1),
            "carried span keeps its home"
        );
        assert!(!alloc.assignments.contains_key(&2));
    }

    #[test]
    fn valve_allows_equal_exposed_and_in_loop_uses() {
        // One exposed in-loop read and no folded reads: the admission
        // contract's fold guard must not block a legitimately sparse span.
        let mut span = valve_span(1, vec![100, 900]);
        span.span_in_loop_uses = 1;
        span.span_exposed_uses = 1;
        let ranges = vec![span, lr(2, 120, 130, vec![125], 20)];
        let mut alloc = LinearScanAllocator::new_with_config(
            ranges,
            vec![PhysReg(1)],
            &std::sync::Arc::new(RaConfig::default()),
        );
        alloc.run();
        assert!(
            !alloc.assignments.contains_key(&1),
            "eligible sparse span is evicted by the valve"
        );
        assert!(alloc.assignments.contains_key(&2));
    }

    #[test]
    fn valve_respects_folded_in_loop_read_guard() {
        // PERF-01 shape: a folded in-loop read (in-loop uses above the
        // exposed count) must keep its register against the valve too.
        // Evicting it destroys the memory-operand fold and stages the base
        // before every use; the admission cap already refuses this.
        let mut span = valve_span(1, vec![100, 900]);
        span.span_in_loop_uses = 3;
        span.span_exposed_uses = 1;
        let ranges = vec![span, lr(2, 120, 130, vec![125], 20)];
        let mut alloc = LinearScanAllocator::new_with_config(
            ranges,
            vec![PhysReg(1)],
            &std::sync::Arc::new(RaConfig::default()),
        );
        alloc.run();
        assert!(
            alloc.assignments.contains_key(&1),
            "span with a folded in-loop read keeps its home"
        );
        assert!(!alloc.assignments.contains_key(&2));
    }

    #[test]
    fn valve_does_not_reapply_admission_exposed_read_cap() {
        // More latency-exposed in-loop reads than MAX_SPAN_EXPOSED_USES
        // keeps a span homed at admission, but at a valve eviction point
        // only its remaining future uses matter: the valve's own
        // future-use bound already limits the eviction cost, and the
        // exposed cap here measured a 2.1% zlib_ng_huffman_heap regression.
        let mut span = valve_span(1, vec![100, 900]);
        span.span_in_loop_uses = 3;
        span.span_exposed_uses = 3;
        let ranges = vec![span, lr(2, 120, 130, vec![125], 20)];
        let mut alloc = LinearScanAllocator::new_with_config(
            ranges,
            vec![PhysReg(1)],
            &std::sync::Arc::new(RaConfig::default()),
        );
        alloc.run();
        assert!(
            !alloc.assignments.contains_key(&1),
            "valve evicts the position-sparse span despite three exposed reads"
        );
        assert!(alloc.assignments.contains_key(&2));
        assert!(alloc.spill_slots.contains_key(&1));
    }

    #[test]
    fn valve_respects_structural_remcost_cap() {
        // Under structural auto-arming a span whose remaining weighted
        // cost exceeds MAX_SPAN_REMCOST must not be evicted by the valve.
        // Two future uses weight 120 > 100; every other valve and
        // admission predicate passes, so only the remcost guard can keep
        // the span homed.
        let mut span = valve_span(1, vec![100, 300, 900]);
        span.set_uses_weighted(vec![100, 300, 900], vec![10, 60, 60]);
        span.span_in_loop_uses = 2;
        span.span_exposed_uses = 2;
        let ranges = vec![span, lr(2, 120, 130, vec![125], 20)];
        let mut alloc = LinearScanAllocator::new_with_config(
            ranges,
            vec![PhysReg(1)],
            &std::sync::Arc::new(RaConfig::default()),
        );
        alloc.run();
        assert!(
            alloc.assignments.contains_key(&1),
            "span over MAX_SPAN_REMCOST keeps its home under auto-arming"
        );
        assert!(!alloc.assignments.contains_key(&2));
    }

    #[test]
    fn valve_positional_relief_allows_single_use_slot_only_span_at_equal_cost() {
        // PERF-03 / fannkuch shape: the span's only remaining use is deep
        // in loops (weight 1000 > MAX_SPAN_REMCOST) but servable directly
        // from its slot as a zero-instruction memory operand, and the
        // incoming short's remaining weighted cost is at least as high.
        // The positional relief lets the valve hand the register over.
        let mut span = valve_span(1, vec![100, 300]);
        span.set_uses_weighted(vec![100, 300], vec![10, 1000]);
        span.slot_operand_only = true;
        let mut short = lr(2, 120, 130, vec![125], 20);
        short.set_uses_weighted(vec![125], vec![1000]);
        let mut alloc = LinearScanAllocator::new_with_config(
            vec![span, short],
            vec![PhysReg(1)],
            &std::sync::Arc::new(RaConfig::default()),
        );
        alloc.run();
        assert!(
            !alloc.assignments.contains_key(&1),
            "single-use slot-only span at or below the incoming's cost is evicted"
        );
        assert!(
            alloc.assignments.contains_key(&2),
            "incoming short takes the register"
        );
        assert!(alloc.spill_slots.contains_key(&1));
    }

    #[test]
    fn valve_positional_relief_rejects_span_hotter_than_incoming() {
        // Same single-use slot-only shape, but the victim's remaining
        // weighted cost (2000) exceeds the incoming short's (1000): the
        // relief must not trade a hotter span for a colder incoming.
        let mut span = valve_span(1, vec![100, 300]);
        span.set_uses_weighted(vec![100, 300], vec![10, 2000]);
        span.slot_operand_only = true;
        let mut short = lr(2, 120, 130, vec![125], 20);
        short.set_uses_weighted(vec![125], vec![1000]);
        let mut alloc = LinearScanAllocator::new_with_config(
            vec![span, short],
            vec![PhysReg(1)],
            &std::sync::Arc::new(RaConfig::default()),
        );
        alloc.run();
        assert!(
            alloc.assignments.contains_key(&1),
            "span hotter than the incoming keeps its home"
        );
        assert!(!alloc.assignments.contains_key(&2));
    }

    #[test]
    fn valve_positional_relief_requires_a_single_future_use() {
        // Two remaining uses, even at the incoming's weighted cost and
        // inside the valve's general MAX_VALVE_SPAN_FUTURE_USES bound:
        // the relief is limited to the one-reload slot-only case.
        let mut span = valve_span(1, vec![100, 300, 900]);
        span.set_uses_weighted(vec![100, 300, 900], vec![10, 500, 500]);
        span.slot_operand_only = true;
        let mut short = lr(2, 120, 130, vec![125], 20);
        short.set_uses_weighted(vec![125], vec![1000]);
        let mut alloc = LinearScanAllocator::new_with_config(
            vec![span, short],
            vec![PhysReg(1)],
            &std::sync::Arc::new(RaConfig::default()),
        );
        alloc.run();
        assert!(
            alloc.assignments.contains_key(&1),
            "two remaining uses disqualify the positional relief"
        );
        assert!(!alloc.assignments.contains_key(&2));
    }

    #[test]
    fn valve_positional_relief_requires_slot_operand_only() {
        // One remaining use at the incoming's cost, but the span's uses
        // need real reload instructions rather than zero-instruction slot
        // operands: it must stay homed.
        let mut span = valve_span(1, vec![100, 300]);
        span.set_uses_weighted(vec![100, 300], vec![10, 1000]);
        span.slot_operand_only = false;
        let mut short = lr(2, 120, 130, vec![125], 20);
        short.set_uses_weighted(vec![125], vec![1000]);
        let mut alloc = LinearScanAllocator::new_with_config(
            vec![span, short],
            vec![PhysReg(1)],
            &std::sync::Arc::new(RaConfig::default()),
        );
        alloc.run();
        assert!(
            alloc.assignments.contains_key(&1),
            "ordinary reload span keeps its home over MAX_SPAN_REMCOST"
        );
        assert!(!alloc.assignments.contains_key(&2));
    }

    #[test]
    fn valve_does_not_reapply_admission_span_cost_bar() {
        // The admission bar protects a span from wholesale demotion at
        // definition. At the valve's pressure point the position-specific
        // remaining-cost ceiling is the governing gate; reapplying the
        // admission bar perturbed zlib_ng_huffman_heap's register layout
        // without reducing instructions or stack traffic.
        let mut span = valve_span(1, vec![100, 900]);
        span.span_in_loop_uses = 1;
        span.span_exposed_uses = 1;
        span.span_cost_bar = 1;
        let ranges = vec![span, lr(2, 120, 130, vec![125], 20)];
        let mut alloc = LinearScanAllocator::new_with_config(
            ranges,
            vec![PhysReg(1)],
            &std::sync::Arc::new(RaConfig::default()),
        );
        alloc.run();
        assert!(
            !alloc.assignments.contains_key(&1),
            "valve uses position remaining cost, not the admission bar"
        );
        assert!(alloc.assignments.contains_key(&2));
    }

    #[test]
    fn ordinary_path_keeps_read_rich_spans_homed() {
        // sha256's shape: the span still has several reads to serve inside
        // the loop. Evicting it trades N folded reloads for one short's
        // register — the ordinary cost path keeps it homed.
        let ranges = vec![
            valve_span(1, (100..140).collect()),
            lr(2, 120, 130, vec![125], 20),
        ];
        let mut alloc = LinearScanAllocator::new_with_config(
            ranges,
            vec![PhysReg(1)],
            &std::sync::Arc::new(RaConfig::default()),
        );
        alloc.run();
        assert!(
            alloc.assignments.contains_key(&1),
            "read-rich span keeps its home"
        );
        assert!(!alloc.assignments.contains_key(&2));
    }

    #[test]
    fn valve_prefers_the_fewest_future_uses_then_farthest_next_use() {
        // Two steal-safe spans, one with a single remaining read at 880 and
        // one with two remaining reads (300, 880). The valve must pick the
        // single-read span: fewer folded reloads, same register gained.
        let ranges = vec![
            valve_span(1, vec![100, 300, 880]),
            valve_span(2, vec![100, 880]),
            lr(3, 120, 130, vec![125], 20),
        ];
        let mut alloc = LinearScanAllocator::new_with_config(
            ranges,
            vec![PhysReg(1), PhysReg(2)],
            &std::sync::Arc::new(RaConfig::default()),
        );
        alloc.run();
        assert!(
            !alloc.assignments.contains_key(&2),
            "1-future-use span demoted"
        );
        assert!(
            alloc.assignments.contains_key(&1),
            "2-future-use span keeps its home"
        );
        assert!(
            alloc.assignments.contains_key(&3),
            "short takes the freed register"
        );
    }

    #[test]
    fn valve_never_fires_for_a_span_incoming() {
        // The valve is the shorts' lever only: a span arriving at an
        // exhausted pool must not use it to steal another span's register
        // (zero-sum churn).
        let ranges = vec![valve_span(1, vec![100, 900]), {
            let mut later = valve_span(2, vec![100, 900]);
            later.start = 50;
            later
        }];
        let mut alloc = LinearScanAllocator::new_with_config(
            ranges,
            vec![PhysReg(1)],
            &std::sync::Arc::new(RaConfig::default()),
        );
        alloc.run();
        // Span 2 arrives second at the exhausted pool; without the valve
        // for spans, the ordinary path keeps the earlier span homed.
        assert!(alloc.assignments.contains_key(&1));
    }

    #[test]
    fn mark_loop_spanning_detects_web_recurrence() {
        // An accumulator web: the phi (v1) collects v2, and v2's defining
        // instruction reads v1 — the classic `acc = acc + x` recurrence.
        // A chacha-style web: the phi (v3) collects v4, but v4 is defined
        // from values outside the web.
        let mut f = empty_fn();
        use crate::common::types::IrType;
        use crate::ir::reexports::{BlockId, Instruction, IrBinOp, Operand, Value};
        f.blocks[0].instructions = vec![
            Instruction::Phi {
                dest: Value(1),
                ty: IrType::I32,
                incoming: vec![(Operand::Value(Value(2)), BlockId(0))],
            },
            Instruction::BinOp {
                dest: Value(2),
                op: IrBinOp::Add,
                lhs: Operand::Value(Value(1)),
                rhs: Operand::Value(Value(9)),
                ty: IrType::I32,
            },
            Instruction::Phi {
                dest: Value(3),
                ty: IrType::I32,
                incoming: vec![(Operand::Value(Value(4)), BlockId(0))],
            },
            Instruction::BinOp {
                dest: Value(4),
                op: IrBinOp::Add,
                lhs: Operand::Value(Value(7)),
                rhs: Operand::Value(Value(8)),
                ty: IrType::I32,
            },
        ];
        // coalesce_member_of is member -> web leader.
        let member_of: FxHashMap<u32, u32> = [(2u32, 1u32), (4u32, 3u32)].into_iter().collect();
        let mut ranges = vec![
            lr(1, 0, 900, vec![10, 900], 60),
            lr(3, 0, 900, vec![10, 900], 60),
        ];
        mark_loop_spanning(
            &mut ranges,
            &[(100, 500)],
            &member_of,
            &f,
            &collect_range_metadata(&f, &[]).uses,
            true,
            &[],
        );
        let acc = ranges.iter().find(|r| r.value_id == 1).unwrap();
        let independent = ranges.iter().find(|r| r.value_id == 3).unwrap();
        assert!(
            acc.span_recurrence,
            "acc web self-reference must be detected"
        );
        assert!(
            !independent.span_recurrence,
            "body-computed web is not carried"
        );
        assert!(acc.span_marked && independent.span_marked);
    }

    /// The web-wide in-loop-use supply, and its kill switch
    /// (`CCC_NO_WEB_INLOOP_USE` -> `RaConfig::no_web_inloop_use`).
    ///
    /// A leader whose own uses all sit OUTSIDE the loop, but whose merged
    /// coalesce member is read INSIDE it, must be flagged as having an in-loop
    /// use. Before the fix the member owned no `LiveRange` — it was merged into
    /// the leader's interval — so `uses_in_extents` had no entry for it and the
    /// web-wide sum, whose own comment says the member map "carries the
    /// web-wide in-loop-use flag", added nothing at all. The flag came out
    /// false and the in-loop-USELESS-span demotion rule fired on the hottest
    /// values in the loop: `sha256_transform`'s recurrence words `a` and `e`,
    /// reloaded seven times per iteration each.
    ///
    /// Both arms are pinned. `false` must reproduce the historical
    /// per-range-only behaviour exactly, so the kill switch is provably wired
    /// rather than merely present, and a future regression can be attributed
    /// without a rebuild.
    #[test]
    fn mark_loop_spanning_web_inloop_use_supplies_merged_members() {
        use crate::common::types::IrType;
        use crate::ir::reexports::{BlockId, Instruction, IrBinOp, Operand, Value};
        let mut f = empty_fn();
        // Dense use-point numbering: instruction i sits at point i.
        f.blocks[0].instructions = vec![
            // point 0: the phi leader v1 collects member v2.
            Instruction::Phi {
                dest: Value(1),
                ty: IrType::I32,
                incoming: vec![(Operand::Value(Value(2)), BlockId(0))],
            },
            // point 1: v2 = v1 + v9, inside the extent.
            Instruction::BinOp {
                dest: Value(2),
                op: IrBinOp::Add,
                lhs: Operand::Value(Value(1)),
                rhs: Operand::Value(Value(9)),
                ty: IrType::I32,
            },
            // point 2: v5 = v2 + v8 — the MERGED MEMBER read inside the extent.
            Instruction::BinOp {
                dest: Value(5),
                op: IrBinOp::Add,
                lhs: Operand::Value(Value(2)),
                rhs: Operand::Value(Value(8)),
                ty: IrType::I32,
            },
        ];
        // coalesce_member_of is member -> web leader; v2 owns no range.
        let member_of: FxHashMap<u32, u32> = [(2u32, 1u32)].into_iter().collect();
        // The leader's own uses are all OUTSIDE the extent [1, 2].
        let build = || vec![lr(1, 0, 900, vec![900], 60)];

        let mut on = build();
        mark_loop_spanning(
            &mut on,
            &[(1, 2)],
            &member_of,
            &f,
            &collect_range_metadata(&f, &[]).uses,
            true,
            &[],
        );
        let r = on.iter().find(|r| r.value_id == 1).unwrap();
        assert!(r.span_marked, "the leader's envelope covers the extent");
        assert!(
            r.span_has_in_loop_use,
            "the web-wide supply must see the merged member's in-extent read"
        );
        assert_eq!(
            r.span_in_loop_uses, 0,
            "the supply sets the boolean only; the cap's counts stay per-range"
        );

        let mut off = build();
        mark_loop_spanning(
            &mut off,
            &[(1, 2)],
            &member_of,
            &f,
            &collect_range_metadata(&f, &[]).uses,
            false,
            &[],
        );
        let r = off.iter().find(|r| r.value_id == 1).unwrap();
        assert!(r.span_marked, "marking is independent of the supply");
        assert!(
            !r.span_has_in_loop_use,
            "kill switch must reproduce the historical per-range-only flag"
        );
        assert_eq!(
            r.span_in_loop_uses, 0,
            "kill switch must not supply the member's uses"
        );
    }

    /// A merged member whose ONLY in-extent read is by the block terminator must
    /// still supply the web-wide flag.
    ///
    /// `collect_range_metadata` records terminator operands at the block-end
    /// point (`record_terminator_uses`), because a loop's terminating branch is
    /// a canonical reader of the value it tests. The hand-rolled instruction
    /// walk this replaced iterated `block.instructions` only and so dropped
    /// exactly those reads — an asymmetry with the leader side of the same sum.
    /// Here v2 is read at point 0 (the phi back edge, out of extent) and at
    /// point 2 (the terminator, in extent); the extent is [1, 2], so the
    /// terminator read is the only thing that can set the flag.
    /// RA-RECURRENCE-SIGHT: a HOMELESS backedge source (removed from the
    /// coalesce webs before the member map is built) hides the recurrence
    /// edge from the member walk. The (dest, src) pairs must be fed
    /// directly: when the source's def consumes a member of the web, the
    /// web IS a recurrence.
    #[test]
    fn mark_loop_spanning_phi_backedge_supplies_recurrence() {
        use crate::common::types::IrType;
        use crate::ir::reexports::{BlockId, Instruction, Operand, Value};
        let mut f = empty_fn();
        f.blocks[0].instructions = vec![
            // point 0: the increment. v2 = v1 + 8 reads the web member v1,
            // but v2 is NOT a coalesce member (the HOMELESS exclusion), so
            // the member walk cannot see this edge.
            Instruction::GetElementPtr {
                dest: Value(2),
                base: Value(1),
                offset: Operand::Const(crate::ir::constants::IrConst::I64(8)),
                ty: IrType::I8,
            },
            // point 1: the latch copy the phi-coalesce machinery emitted.
            Instruction::Copy {
                dest: Value(1),
                src: Operand::Value(Value(2)),
            },
        ];
        f.blocks[0].terminator = Terminator::CondBranch {
            cond: Operand::Value(Value(1)),
            true_label: BlockId(0),
            false_label: BlockId(1),
        };
        // No coalesce members: the HOMELESS shape.
        let no_members: FxHashMap<u32, u32> = FxHashMap::default();
        let build = || vec![lr(1, 0, 900, vec![100, 200, 900], 60)];

        // Without the backedge supply the web is NOT a recurrence: no
        // member's def consumes a member (v1's def is the Copy, whose
        // operand v2 is not a member).
        let mut off = build();
        mark_loop_spanning(
            &mut off,
            &[(50, 250)],
            &no_members,
            &f,
            &collect_range_metadata(&f, &[]).uses,
            true,
            &[],
        );
        let r = off.iter().find(|r| r.value_id == 1).unwrap();
        assert!(r.span_marked);
        assert!(
            !r.span_recurrence,
            "no member edge: the Copy reads v2, not v1"
        );

        // With the (dest=v1, src=v2) backedge pair the recurrence is
        // visible: v2's def (the GEP) consumes the member v1.
        let mut on = build();
        mark_loop_spanning(
            &mut on,
            &[(50, 250)],
            &no_members,
            &f,
            &collect_range_metadata(&f, &[]).uses,
            true,
            &[(1u32, 2u32)],
        );
        let r = on.iter().find(|r| r.value_id == 1).unwrap();
        assert!(r.span_marked);
        assert!(
            r.span_recurrence,
            "the backedge source v2 = v1 + 8 consumes the web member v1"
        );
    }

    #[test]
    fn conditional_merge_keeps_every_backedge_dependency() {
        use crate::ir::constants::IrConst;
        use crate::ir::reexports::{BasicBlock, BlockId, IrBinOp, Value};
        let copy = |dest, src| Instruction::Copy {
            dest: Value(dest),
            src,
        };
        let val = |v| Operand::Value(Value(v));
        let zero = || Operand::Const(IrConst::I32(0));
        let block = |label, instructions, terminator| BasicBlock {
            label: BlockId(label),
            instructions,
            terminator,
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        };
        let mut f = empty_fn();
        f.blocks = vec![
            block(0, vec![copy(1, zero())], Terminator::Branch(BlockId(1))),
            block(
                1,
                vec![Instruction::BinOp {
                    dest: Value(2),
                    op: IrBinOp::Add,
                    lhs: val(1),
                    rhs: Operand::Const(IrConst::I32(8)),
                    ty: IrType::I32,
                }],
                Terminator::CondBranch {
                    cond: val(1),
                    true_label: BlockId(2),
                    false_label: BlockId(3),
                },
            ),
            block(2, vec![copy(3, val(2))], Terminator::Branch(BlockId(4))),
            // Last in textual order is the constant arm, not the cyclic arm.
            block(3, vec![copy(3, zero())], Terminator::Branch(BlockId(4))),
            block(
                4,
                vec![copy(1, val(3))],
                Terminator::CondBranch {
                    cond: val(1),
                    true_label: BlockId(1),
                    false_label: BlockId(5),
                },
            ),
            block(5, vec![], Terminator::Return(Some(val(1)))),
        ];
        let mut ranges = vec![lr(1, 0, 10, vec![2, 3, 9, 10], 40)];
        let mut ordinary = ranges.clone();
        mark_loop_spanning(
            &mut ordinary,
            &[(2, 9)],
            &FxHashMap::default(),
            &f,
            &collect_range_metadata(&f, &[]).uses,
            true,
            &[(1, 3)],
        );
        assert!(
            !ordinary[0].span_recurrence,
            "ordinary policy remains unchanged"
        );
        mark_loop_spanning_with_copy_policy(
            &mut ranges,
            &[(2, 9)],
            &FxHashMap::default(),
            &f,
            &collect_range_metadata(&f, &[]).uses,
            true,
            &[(1, 3)],
            true,
        );
        assert!(
            ranges[0].span_recurrence,
            "the constant arm must not erase 1 -> 2 -> 3 -> 1"
        );
    }

    /// The rule that demotes a span for holding a register across a loop it
    /// is not read in fires once the spans alone could fill the pool, and
    /// then takes every such span: two spans against two registers lost both
    /// homes and both registers stayed empty.  With the rescue, a register no
    /// range claimed over a demoted span's whole life goes back to it, the
    /// costlier span first; a register something holds is not touched.
    #[test]
    fn a_span_demoted_for_a_loop_takes_a_register_the_scan_left_idle() {
        let useless = |id: u32, start: u32, end: u32, uses: Vec<u32>| {
            let mut r = spanned(id, start, end, uses, 300);
            r.span_marked = true;
            r.span_has_in_loop_use = false;
            r
        };
        let cheap = || useless(1, 0, 900, vec![10, 900]);
        let costly = || useless(2, 5, 950, vec![20, 930, 940, 950]);
        let config = std::sync::Arc::new(RaConfig::default());
        let scan = |ranges: Vec<LiveRange>, regs: Vec<PhysReg>, rescue: bool| {
            let mut alloc = LinearScanAllocator::new_with_config(ranges, regs, &config);
            alloc.rescue_demoted_spans = rescue;
            alloc.run();
            alloc
        };
        let two = || vec![PhysReg(1), PhysReg(2)];

        // The rule as it was: both demoted, both registers idle.
        let before = scan(vec![cheap(), costly()], two(), false);
        assert!(before.assignments.is_empty(), "{:?}", before.assignments);
        assert!(before.spill_slots.contains_key(&1) && before.spill_slots.contains_key(&2));

        // Rescued: each has a register of its own and no slot.
        let after = scan(vec![cheap(), costly()], two(), true);
        assert_eq!(after.assignments.len(), 2, "{:?}", after.assignments);
        assert_ne!(after.assignments[&1], after.assignments[&2]);
        assert!(after.spill_slots.is_empty(), "{:?}", after.spill_slots);

        // One register left idle: the costlier span gets it.  The other
        // register belongs to a range that is read inside the loop, which the
        // rule never demotes.
        let mut held = spanned(3, 0, 960, vec![100, 400, 700, 960], 900);
        held.span_marked = true;
        held.span_has_in_loop_use = true;
        let contested = scan(vec![cheap(), costly(), held], two(), true);
        assert!(contested.assignments.contains_key(&3));
        assert!(contested.assignments.contains_key(&2), "the costlier span");
        assert!(
            !contested.assignments.contains_key(&1),
            "the cheaper one waits"
        );
        assert_ne!(contested.assignments[&2], contested.assignments[&3]);
        assert!(contested.spill_slots.contains_key(&1));

        // No register idle over the span's life: nothing to give back.  A
        // short range inside the span takes the only register after the span
        // was demoted, and keeps it.
        let short = lr(4, 300, 320, vec![310, 320], 10);
        let full = scan(
            vec![cheap(), useless(5, 2, 800, vec![9, 800]), short],
            vec![PhysReg(1)],
            true,
        );
        assert_eq!(full.assignments.get(&4), Some(&PhysReg(1)));
        assert_eq!(full.assignments.len(), 1, "{:?}", full.assignments);
    }

    /// RA-RECURRENCE-FLOOR: a marked recurrence with in-loop uses that
    /// ordinary eviction cannot serve (the mode-3 next-use gate vetoes every
    /// active for a spanning incoming) steals the cheapest non-recurrence
    /// active instead of taking a slot. The floor must refuse to trade one
    /// recurrence for another.
    #[test]
    fn recurrence_floor_steals_cheapest_non_recurrence_active() {
        // The cold span holds the only register; its next use lies inside
        // the incoming's life, so mode 3 vetoes the ordinary steal.
        let mut cold = spanned(1, 0, 900, vec![100, 900], 300);
        cold.span_marked = true;
        cold.span_recurrence = false;
        // In-loop use keeps the cold span out of the admission demotion
        // sites (it must genuinely HOLD the register when the recurrence
        // arrives, or the test would pass vacuously via site 0).
        cold.span_has_in_loop_use = true;
        // The hot recurrence: marked, in-loop uses, higher remaining cost.
        let mut hot = spanned(2, 50, 850, vec![100, 300, 500, 850], 500);
        hot.span_marked = true;
        hot.span_recurrence = true;
        hot.span_has_in_loop_use = true;
        let mut cfg = RaConfig::default();
        cfg.loop_span_reserve = 1;
        let mut alloc = LinearScanAllocator::new_with_config(
            vec![cold, hot],
            vec![PhysReg(1)],
            &std::sync::Arc::new(cfg),
        );
        alloc.run();
        assert!(
            alloc.assignments.contains_key(&2),
            "the recurrence floor must home the marked recurrence"
        );
        assert!(
            !alloc.assignments.contains_key(&1),
            "the cold non-recurrence span is the floor's victim"
        );
        assert!(alloc.spill_slots.contains_key(&1));
    }

    /// The floor never trades one recurrence for another: with a recurrence
    /// active and a recurrence incoming, both keep today's behavior (the
    /// incoming takes the slot).
    #[test]
    fn recurrence_floor_never_steals_a_recurrence() {
        let mut held = spanned(1, 0, 900, vec![100, 900], 300);
        held.span_marked = true;
        held.span_recurrence = true;
        held.span_has_in_loop_use = true;
        let mut incoming = spanned(2, 50, 850, vec![100, 300, 500, 850], 500);
        incoming.span_marked = true;
        incoming.span_recurrence = true;
        incoming.span_has_in_loop_use = true;
        let mut cfg = RaConfig::default();
        cfg.loop_span_reserve = 1;
        let mut alloc = LinearScanAllocator::new_with_config(
            vec![held, incoming],
            vec![PhysReg(1)],
            &std::sync::Arc::new(cfg),
        );
        alloc.run();
        assert!(alloc.assignments.contains_key(&1));
        assert!(
            !alloc.assignments.contains_key(&2),
            "one hot chain is never a fair price for another"
        );
        assert!(alloc.spill_slots.contains_key(&2));
    }

    /// The floor does not take a value that a copy carries round a loop
    /// either, marked a recurrence or not: zstd_count's `state = state *
    /// 1664525 + 1013904223` is no member of its phi's web (the body reads
    /// the sum four times, so it keeps a home of its own) and was the
    /// cheapest active when the match pointer came in.
    #[test]
    fn recurrence_floor_never_steals_a_value_carried_round_a_loop() {
        let scan = |carried: bool| {
            // Two registers, both held when the recurrence arrives; the
            // state is the cheaper of the two holders.
            // Three exposed reads in the loop each: more than the cap at
            // admission demotes, so both hold a register at that point.
            let held = |id: u32, uses: Vec<u32>| {
                let mut r = spanned(id, 0, 900, uses, 300);
                r.span_marked = true;
                r.span_has_in_loop_use = true;
                r.span_in_loop_uses = 3;
                r.span_exposed_uses = 3;
                r
            };
            let mut state = held(1, vec![100, 900]);
            state.carried_round_loop = carried;
            let invariant = held(3, vec![100, 400, 900]);
            let mut hot = spanned(2, 50, 850, vec![100, 300, 500, 850], 500);
            hot.span_marked = true;
            hot.span_recurrence = true;
            hot.span_has_in_loop_use = true;
            let cfg = RaConfig {
                loop_span_reserve: 1,
                ..RaConfig::default()
            };
            let mut alloc = LinearScanAllocator::new_with_config(
                vec![state, invariant, hot],
                vec![PhysReg(1), PhysReg(2)],
                &std::sync::Arc::new(cfg),
            );
            alloc.run();
            alloc
        };
        // The cheapest active is the victim...
        let plain = scan(false);
        assert!(
            plain.assignments.contains_key(&2),
            "{:?}",
            plain.assignments
        );
        assert!(
            plain.spill_slots.contains_key(&1),
            "{:?}",
            plain.spill_slots
        );
        assert!(plain.assignments.contains_key(&3));
        // ...unless it is carried: then the next one is.
        let carried = scan(true);
        assert!(
            carried.assignments.contains_key(&2),
            "{:?}",
            carried.assignments
        );
        assert!(
            carried.assignments.contains_key(&1),
            "the state keeps its register: {:?}",
            carried.assignments
        );
        assert!(
            carried.spill_slots.contains_key(&3),
            "{:?}",
            carried.spill_slots
        );
    }

    /// What `carried_round_loop` is set for: the phi (a value with several
    /// copies), the value copied back into it and the definitions between
    /// the two; three definitions at most, and not through another phi.
    #[test]
    fn mark_loop_spanning_finds_what_a_copy_carries_round_a_loop() {
        use crate::ir::constants::IrConst;
        use crate::ir::reexports::{BasicBlock, BlockId, IrBinOp, Value};
        let copy = |dest, src| Instruction::Copy {
            dest: Value(dest),
            src,
        };
        let val = |v| Operand::Value(Value(v));
        let num = |n| Operand::Const(IrConst::I32(n));
        let op = |dest, op, lhs, rhs| Instruction::BinOp {
            dest: Value(dest),
            op,
            lhs,
            rhs,
            ty: IrType::I32,
        };
        let block = |label, instructions, terminator| BasicBlock {
            label: BlockId(label),
            instructions,
            terminator,
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        };
        let mut f = empty_fn();
        f.blocks = vec![
            block(
                0,
                vec![
                    copy(1, num(1)),  // state
                    copy(5, num(0)),  // a phi that is fed, not carried
                    copy(10, num(0)), // a chain of three definitions
                    copy(20, num(0)), // and one of four
                    copy(30, num(0)), // two phis that feed each other
                    copy(31, num(0)),
                ],
                Terminator::Branch(BlockId(1)),
            ),
            block(
                1,
                vec![
                    op(2, IrBinOp::Mul, val(1), num(1664525)),
                    op(3, IrBinOp::Add, val(2), num(1013904223)),
                    // A reader of the sum that is on no way back.
                    op(4, IrBinOp::And, val(3), num(127)),
                    op(11, IrBinOp::Add, val(10), num(1)),
                    op(12, IrBinOp::Add, val(11), num(1)),
                    op(13, IrBinOp::Add, val(12), num(1)),
                    op(21, IrBinOp::Add, val(20), num(1)),
                    op(22, IrBinOp::Add, val(21), num(1)),
                    op(23, IrBinOp::Add, val(22), num(1)),
                    op(24, IrBinOp::Add, val(23), num(1)),
                    op(32, IrBinOp::Add, val(31), num(1)),
                    copy(1, val(3)),
                    copy(5, val(4)),
                    copy(10, val(13)),
                    copy(20, val(24)),
                    copy(31, val(30)),
                    copy(30, val(32)),
                ],
                Terminator::CondBranch {
                    cond: val(4),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            block(2, vec![], Terminator::Return(Some(val(5)))),
        ];
        let ids = [
            1, 2, 3, 4, 5, 10, 11, 12, 13, 20, 21, 22, 23, 24, 30, 31, 32,
        ];
        // No range is a span here (the extent is behind all of them): the
        // flag does not depend on it.
        let mut ranges: Vec<LiveRange> = ids.iter().map(|&v| lr(v, 0, 30, vec![30], 1)).collect();
        mark_loop_spanning(
            &mut ranges,
            &[(40, 50)],
            &FxHashMap::default(),
            &f,
            &FxHashMap::default(),
            true,
            &[],
        );
        let carried: Vec<u32> = ranges
            .iter()
            .filter(|r| r.carried_round_loop)
            .map(|r| r.value_id)
            .collect();
        assert_eq!(
            carried,
            [1, 2, 3, 10, 11, 12, 13],
            "the state and its two definitions, the chain of three and its phi; \
             not the reader, the fed phi, the chain of four or the two phis"
        );
        assert!(ranges.iter().all(|r| !r.spans_loop));

        // A web is carried with any of its members: 3 is merged into 50.
        let mut web = vec![lr(50, 0, 30, vec![30], 1), lr(51, 0, 30, vec![30], 1)];
        let member_of: FxHashMap<u32, u32> = [(3, 50), (4, 51)].into_iter().collect();
        mark_loop_spanning(
            &mut web,
            &[(40, 50)],
            &member_of,
            &f,
            &FxHashMap::default(),
            true,
            &[],
        );
        assert!(web[0].carried_round_loop, "a member of 50 is carried");
        assert!(!web[1].carried_round_loop, "no member of 51 is");

        // A function without a loop has nothing to carry and is not looked at.
        let mut none = vec![lr(1, 0, 30, vec![30], 1)];
        mark_loop_spanning(
            &mut none,
            &[],
            &FxHashMap::default(),
            &f,
            &FxHashMap::default(),
            true,
            &[],
        );
        assert!(!none[0].carried_round_loop);
    }

    /// RA-RECURRENCE-KEEP: ordinary eviction never whole-value demotes a
    /// resident loop recurrence for a PHANTOM conflict priced at ZERO —
    /// i.e. when the recurrence's position-relative remaining spill cost
    /// reads 0 (exactly where the rank key lies for a recurrence: the
    /// loop-hot reads BEHIND the scan point would be retroactively
    /// repriced into slot traffic by `try_evict`'s final-home removal)
    /// AND the incoming lives entirely inside the recurrence's liveness
    /// hole (the eviction frees nothing the incoming actually needs).
    /// This is the zstd_count shape: the setup-loop counter's uses all
    /// sit behind the second loop's admission point (remaining cost 0,
    /// priority 60, fat interval stretched over the later loops by the
    /// layout of the loop's tail block), and a priority-100 single-use
    /// temp living wholly inside the counter's hole evicted it, turning
    /// ~3M register reads into stack round-trips.
    #[test]
    fn ordinary_eviction_never_takes_a_recurrence_for_a_zero_cost_phantom_conflict() {
        // Every use of the recurrence lies behind the incoming's start
        // (remaining cost 0); its fat interval still spans the incoming,
        // so pre-veto it is active and the cheapest victim under both
        // rank keys (priority 60 < 100, remaining cost 0, next use past
        // the incoming's death). The segment data proves the hole
        // [37, 599] that contains the incoming [400, 450] in full — and
        // lets the short share the register instead of starving.
        let mut counter = spanned(1, 0, 900, vec![10, 20, 30], 60);
        counter.span_marked = true;
        counter.span_recurrence = true;
        counter.span_has_in_loop_use = true;
        counter.set_segments(vec![(0, 36), (600, 900)]);
        let hot_short = lr(2, 400, 450, vec![410, 440], 100);
        let mut alloc = LinearScanAllocator::new_with_config(
            vec![counter, hot_short],
            vec![PhysReg(1)],
            &std::sync::Arc::new(RaConfig::default()),
        );
        alloc.run();
        assert!(
            alloc.assignments.contains_key(&1),
            "the resident recurrence keeps its register"
        );
        assert!(
            !alloc.spill_slots.contains_key(&1),
            "the recurrence must not be whole-value demoted for a phantom conflict"
        );
        // The short is NOT starved by the veto: segment-aware occupancy
        // places it inside the recurrence's hole (both values share
        // PhysReg(1) at disjoint points). The contract pinned here is that
        // the recurrence is never the victim; the short's home is the
        // hole, not the recurrence's register.
        assert_eq!(alloc.assignments.get(&2), Some(&PhysReg(1)));
    }

    /// The veto requires BOTH conditions — a recurrence with real
    /// remaining spill cost or a real segment overlap stays an ordinary
    /// victim, because then the position-relative model tells the truth
    /// and the rank comparison decides. Measured rejections of wider
    /// gates: a blanket recurrence veto cost +6.8% Ir on
    /// zstd_double_fast (hot incomings slotted while cold resident
    /// recurrences kept the pool), a hole-containment-only gate cost
    /// +3.5% on gzip_longest_match (a costat=50 recurrence was protected
    /// from two hot prio=1000 incomings living in its hole and the
    /// cascade slotted uses=1000 values), and a zero-cost-only gate cost
    /// +0.6% on the same benchmark (really-overlapping costat=0
    /// recurrences kept the pool against prio=50000 incomings).
    #[test]
    fn recurrence_with_remaining_cost_and_real_overlap_stays_an_ordinary_victim() {
        let mut counter = spanned(1, 0, 900, vec![10, 20, 800], 60);
        counter.span_marked = true;
        counter.span_recurrence = true;
        counter.span_has_in_loop_use = true;
        // Live through [380, 900] with a use at 800 ahead of the incoming:
        // the remaining cost at the incoming's start is non-zero and the
        // incoming [400, 450] really conflicts.
        counter.set_segments(vec![(0, 36), (380, 900)]);
        let hot_short = lr(2, 400, 450, vec![410, 440], 100);
        let mut alloc = LinearScanAllocator::new_with_config(
            vec![counter, hot_short],
            vec![PhysReg(1)],
            &std::sync::Arc::new(RaConfig::default()),
        );
        alloc.run();
        assert!(
            alloc.assignments.contains_key(&2),
            "a really-conflicting short keeps its profitable steal"
        );
        assert!(!alloc.assignments.contains_key(&1));
    }

    /// The third quadrant of the two-condition gate: remaining cost ZERO
    /// but a REAL segment overlap also stays an ordinary victim. This is
    /// the gzip_longest_match shape that rejected the zero-cost-only
    /// gate (+0.6% Ir): costat=0 recurrences whose live segments really
    /// covered hot incomings kept the register pool, and the cascade
    /// slotted the hot values instead. Zero remaining cost alone proves
    /// nothing when the incoming genuinely needs the victim's register
    /// at points where the victim is live — the rank comparison decides.
    #[test]
    fn zero_cost_recurrence_with_real_overlap_stays_an_ordinary_victim() {
        let mut counter = spanned(1, 0, 900, vec![10, 20, 30], 60);
        counter.span_marked = true;
        counter.span_recurrence = true;
        counter.span_has_in_loop_use = true;
        // All uses behind the incoming's start (remaining cost 0 at 400),
        // but live through [380, 900]: the incoming [400, 450] REALLY
        // conflicts — no phantom, so the veto must not fire.
        counter.set_segments(vec![(0, 36), (380, 900)]);
        let hot_short = lr(2, 400, 450, vec![410, 440], 100);
        let mut alloc = LinearScanAllocator::new_with_config(
            vec![counter, hot_short],
            vec![PhysReg(1)],
            &std::sync::Arc::new(RaConfig::default()),
        );
        alloc.run();
        assert!(
            alloc.assignments.contains_key(&2),
            "zero remaining cost without a phantom conflict is no shield"
        );
        assert!(!alloc.assignments.contains_key(&1));
    }

    #[test]
    fn mark_loop_spanning_member_terminator_use_supplies_the_flag() {
        use crate::common::types::IrType;
        use crate::ir::reexports::{BlockId, Instruction, IrBinOp, Operand, Value};
        let mut f = empty_fn();
        f.blocks[0].instructions = vec![
            // point 0: phi leader v1 <- member v2. Out of extent [1, 2].
            Instruction::Phi {
                dest: Value(1),
                ty: IrType::I32,
                incoming: vec![(Operand::Value(Value(2)), BlockId(0))],
            },
            // point 1: v2 = v1 + v9, the loop-carried update. Reads v1, not v2.
            Instruction::BinOp {
                dest: Value(2),
                op: IrBinOp::Add,
                lhs: Operand::Value(Value(1)),
                rhs: Operand::Value(Value(9)),
                ty: IrType::I32,
            },
        ];
        // point 2: the terminator tests v2 — the ONLY in-extent read of the
        // merged member.
        f.blocks[0].terminator = Terminator::CondBranch {
            cond: Operand::Value(Value(2)),
            true_label: BlockId(0),
            false_label: BlockId(1),
        };
        let member_of: FxHashMap<u32, u32> = [(2u32, 1u32)].into_iter().collect();
        // The leader's own uses are all OUTSIDE the extent.
        let build = || vec![lr(1, 0, 900, vec![900], 60)];

        let mut on = build();
        mark_loop_spanning(
            &mut on,
            &[(1, 2)],
            &member_of,
            &f,
            &collect_range_metadata(&f, &[]).uses,
            true,
            &[],
        );
        let r = on.iter().find(|r| r.value_id == 1).unwrap();
        assert!(r.span_marked, "the leader's envelope covers the extent");
        assert!(
            r.span_has_in_loop_use,
            "a terminator read of a merged member is an in-extent use"
        );
        assert_eq!(
            r.span_in_loop_uses, 0,
            "the terminator read sets the boolean; it must not reach the cap's \
             per-range count"
        );

        let mut off = build();
        mark_loop_spanning(
            &mut off,
            &[(1, 2)],
            &member_of,
            &f,
            &collect_range_metadata(&f, &[]).uses,
            false,
            &[],
        );
        let r = off.iter().find(|r| r.value_id == 1).unwrap();
        assert!(
            !r.span_has_in_loop_use,
            "kill switch must reproduce the historical per-range-only flag"
        );
    }

    /// The web-wide supply must set the in-loop-use BOOLEAN without inflating
    /// the admission cap's use COUNTS.
    ///
    /// Both are derived from the same member reads, but they gate different
    /// decisions that were calibrated separately, and coupling them is the worst
    /// regression this fix produced anywhere in the corpus. Counting a member's
    /// in-extent reads into `span_exposed_uses` pushed lz4_compress `main`'s v212
    /// (remcost 100, exposed 1 -> 3) past `MAX_SPAN_EXPOSED_USES`, so
    /// `worth_capping` stopped demoting it and the span-pressure valve took the
    /// pressure instead — picking v133 at remcost 1110, an 11x more expensive
    /// victim selected on a future-use count with no cost term. lz4 came out
    /// 40.53% slower at IDENTICAL instruction count (251 insns both arms,
    /// median and min in agreement, p=0.0000), with +4 frame refs inside its hot
    /// loop. The counts therefore stay per-range and only the boolean is
    /// web-wide; see the aggregation comment for the full argument.
    ///
    /// Here the merged member is read at four distinct in-extent points — twice
    /// the cap's ceiling — so a regression that re-couples them fails loudly
    /// instead of showing up as a 40% benchmark loss.
    #[test]
    fn mark_loop_spanning_member_uses_do_not_inflate_the_cap_counts() {
        use crate::common::types::IrType;
        use crate::ir::reexports::{BlockId, Instruction, IrBinOp, Operand, Value};
        let mut f = empty_fn();
        let read_v2 = |d: u32| Instruction::BinOp {
            dest: Value(d),
            op: IrBinOp::Add,
            lhs: Operand::Value(Value(2)),
            rhs: Operand::Value(Value(8)),
            ty: IrType::I32,
        };
        f.blocks[0].instructions = vec![
            // point 0: phi leader v1 <- member v2 (out of extent [1, 5]).
            Instruction::Phi {
                dest: Value(1),
                ty: IrType::I32,
                incoming: vec![(Operand::Value(Value(2)), BlockId(0))],
            },
            // point 1: v2 = v1 + v9.
            Instruction::BinOp {
                dest: Value(2),
                op: IrBinOp::Add,
                lhs: Operand::Value(Value(1)),
                rhs: Operand::Value(Value(9)),
                ty: IrType::I32,
            },
            // points 2..5: the merged member read at FOUR distinct in-extent
            // points, i.e. above MAX_SPAN_EXPOSED_USES.
            read_v2(20),
            read_v2(21),
            read_v2(22),
            read_v2(23),
        ];
        let member_of: FxHashMap<u32, u32> = [(2u32, 1u32)].into_iter().collect();
        // The leader's own uses are all OUTSIDE the extent, so its per-range
        // counts are zero and any leak from the member supply is visible.
        let mut ranges = vec![lr(1, 0, 900, vec![900], 60)];
        mark_loop_spanning(
            &mut ranges,
            &[(1, 5)],
            &member_of,
            &f,
            &collect_range_metadata(&f, &[]).uses,
            true,
            &[],
        );
        let r = &ranges[0];
        assert!(r.span_marked);
        assert!(
            r.span_has_in_loop_use,
            "the boolean IS web-wide: a member's in-extent read means demotion \
             would stage a hot reload"
        );
        assert_eq!(
            r.span_in_loop_uses, 0,
            "the cap's count must stay per-range: four member reads must not \
             reach span_in_loop_uses (lz4_compress v212, -40.53%)"
        );
        assert_eq!(
            r.span_exposed_uses, 0,
            "the cap's exposed count must stay per-range: inflating it past \
             MAX_SPAN_EXPOSED_USES un-caps a cheap span and hands victim \
             selection to the cost-blind valve"
        );
    }

    /// Regression: put_dec Wave-4 (vsprintf.c). v39 [41,42] takes %r10-class
    /// PhysReg(10) by rotation (seeded spans [(13,20),(48,50)] leave it free
    /// there); v50 [42,50] (segments [(42,49)], closed) follows v39. The
    /// seed (48,50) — Wave-3's v42 [48,49] — overlaps v50's coverage, so the
    /// follow hint must be refused; before the fix the scan handed v50 the
    /// register anyway and the store index collided with the staged digit.
    #[test]
    fn wave4_follow_vs_seeded_span() {
        let mut v39 = lr_seg(39, 41, 42, vec![42], 10, vec![(41, 42)]);
        v39.follow_value = None;
        // Pin the producer to PhysReg(10) deterministically: the rotation
        // order of a four-register pool is otherwise free to home it
        // elsewhere, which would mask exactly the follow-path refusal this
        // test exists to pin.
        v39.reg_hint = Some(PhysReg(10));
        let mut v50 = lr_seg(50, 42, 50, vec![43, 49], 10, vec![(42, 49)]);
        v50.follow_value = Some(39);
        let v6 = lr_seg(6, 4, 5, vec![5], 10, vec![(4, 5)]);
        let v24 = lr_seg(24, 26, 27, vec![27], 10, vec![(26, 27)]);
        let v32 = lr_seg(32, 34, 35, vec![35], 10, vec![(34, 35)]);
        let v43 = lr_seg(43, 49, 50, vec![50], 10, vec![(49, 50)]);
        let v51 = lr_seg(51, 43, 50, vec![48], 10, vec![(43, 48)]);
        let ranges = vec![v6, v24, v32, v39, v50, v51, v43];
        let mut alloc = LinearScanAllocator::new(
            ranges,
            vec![PhysReg(10), PhysReg(11), PhysReg(12), PhysReg(13)],
        );
        let mut seed: FxHashMap<PhysReg, Vec<(u32, u32)>> = FxHashMap::default();
        seed.insert(PhysReg(10), vec![(48, 50), (13, 20)]);
        seed.insert(PhysReg(11), vec![(35, 42)]);
        alloc.run_with_seed(&seed);
        let got = alloc.assignments.get(&50).copied();
        assert_ne!(
            got,
            Some(PhysReg(10)),
            "v50 must not share PhysReg(10) with seeded v42 [48,50); got {:?}",
            got
        );
    }

    fn lr(value_id: u32, start: u32, end: u32, uses: Vec<u32>, priority: u64) -> LiveRange {
        let mut r = LiveRange {
            value_id,
            start,
            end,
            uses: Vec::new(),
            loop_depth: 0,
            priority,
            reg_hint: None,
            reg_pref: None,
            follow_value: None,
            spill_weight: priority as f64 / live_span(start, end),
            cascade: 0,
            segments: Vec::new(),
            use_weights: Vec::new(),
            suffix_cost: Vec::new(),
            spans_loop: false,
            span_reserve: 0,
            span_cost_bar: 0,
            span_has_in_loop_use: false,
            fold_only_uses: false,
            slot_operand_only: false,
            span_max_extent_len: 0,
            span_in_loop_uses: 0,
            span_exposed_uses: 0,
            span_recurrence: false,
            carried_round_loop: false,
            span_marked: false,
            cost_boost: 1,
            occupancy_len: 0,
            prefer_fold_base: false,
        };
        r.set_uses(uses);
        r
    }

    /// Range with hole-aware segment coverage (closed point intervals).
    fn lr_seg(
        value_id: u32,
        start: u32,
        end: u32,
        uses: Vec<u32>,
        priority: u64,
        segments: Vec<(u32, u32)>,
    ) -> LiveRange {
        let mut r = lr(value_id, start, end, uses, priority);
        r.set_segments(segments);
        r
    }

    #[test]
    fn test_segment_conflicts_hole_is_not_interference() {
        // v1 lives [0,10] and [40,50]; v2 lives only inside v1's hole.
        // Fat envelopes overlap; segment coverage must not conflict.
        let a = lr_seg(1, 0, 50, vec![0, 10, 40, 50], 10, vec![(0, 10), (40, 50)]);
        let b = lr_seg(2, 20, 30, vec![20, 30], 10, vec![(20, 30)]);
        assert!(!a.conflicts_with_segments(&b));
        assert!(!b.conflicts_with_segments(&a));
        // Fat envelope sanity: the old test still sees a conflict.
        assert!(a.conflicts_with(&b));
    }

    #[test]
    fn test_segment_conflicts_proper_overlap_still_conflicts() {
        let a = lr_seg(1, 0, 50, vec![0, 10, 40, 50], 10, vec![(0, 10), (40, 50)]);
        let b = lr_seg(2, 5, 45, vec![5, 45], 10, vec![(5, 45)]);
        assert!(a.conflicts_with_segments(&b));
        assert!(b.conflicts_with_segments(&a));
    }

    #[test]
    fn test_segment_conflicts_die_at_birth_point_share() {
        // v1's last recorded use is exactly where v2 is born: legal share.
        let a = lr_seg(1, 0, 10, vec![0, 10], 10, vec![(0, 10)]);
        let b = lr_seg(2, 10, 20, vec![10, 20], 10, vec![(10, 20)]);
        assert!(!a.conflicts_with_segments(&b));
        assert!(!b.conflicts_with_segments(&a));
    }

    #[test]
    fn test_segment_conflicts_point_share_without_last_use_is_conflict() {
        // v1 is live through point 10 (its last use is earlier); v2 born at
        // 10 would clobber the value v1 still needs at 10.
        let a = lr_seg(1, 0, 10, vec![0, 5], 10, vec![(0, 10)]);
        let b = lr_seg(2, 10, 20, vec![10, 20], 10, vec![(10, 20)]);
        assert!(a.conflicts_with_segments(&b));
        assert!(b.conflicts_with_segments(&a));
    }

    #[test]
    fn test_segment_conflicts_hole_boundary_revival_is_conflict() {
        // v1's coverage revives at 10 with a later segment; a v2 born at 10
        // cannot share the register because v1's value must survive the hole
        // *in that register* (single-home model). The dying side's last use
        // is not 10, so this is a conflict.
        let a = lr_seg(1, 0, 50, vec![0, 5, 40], 10, vec![(0, 10), (40, 50)]);
        let b = lr_seg(2, 10, 30, vec![10, 30], 10, vec![(10, 30)]);
        assert!(a.conflicts_with_segments(&b));
        assert!(b.conflicts_with_segments(&a));
    }

    #[test]
    fn test_segment_conflicts_fat_fallback_is_identical() {
        // Mixed fat/segment pair: the fat side is treated as its envelope.
        let fat = lr(1, 0, 50, vec![0, 50], 10);
        let seg = lr_seg(2, 60, 70, vec![60, 70], 10, vec![(60, 70)]);
        assert!(!fat.conflicts_with_segments(&seg));
        assert!(!seg.conflicts_with_segments(&fat));
        let seg_overlap = lr_seg(2, 40, 70, vec![40, 70], 10, vec![(40, 70)]);
        assert!(fat.conflicts_with_segments(&seg_overlap));
        assert!(seg_overlap.conflicts_with_segments(&fat));
    }

    #[test]
    fn test_segment_scan_shares_register_through_hole() {
        // Two ranges whose fat envelopes overlap but whose segments are
        // disjoint must share one register in segment mode (one-register
        // pool forces the sharing decision).
        let a = lr_seg(1, 0, 50, vec![0, 10, 40, 50], 10, vec![(0, 10), (40, 50)]);
        let b = lr_seg(2, 20, 30, vec![20, 30], 5, vec![(20, 30)]);
        let mut alloc = LinearScanAllocator::new(vec![a, b], vec![PhysReg(1)]);
        assert!(alloc.segment_mode);
        alloc.run();
        assert_eq!(alloc.assignments.get(&1), Some(&PhysReg(1)));
        assert_eq!(alloc.assignments.get(&2), Some(&PhysReg(1)));
    }

    #[test]
    fn test_segment_scan_rejects_register_on_real_overlap() {
        let a = lr_seg(1, 0, 50, vec![0, 10, 40, 50], 10, vec![(0, 10), (40, 50)]);
        let b = lr_seg(2, 5, 45, vec![5, 45], 100, vec![(5, 45)]);
        let mut alloc = LinearScanAllocator::new(vec![a, b], vec![PhysReg(1)]);
        assert!(alloc.segment_mode);
        alloc.run();
        // Real overlap on a one-register pool: the lower-priority range is
        // demoted (eviction guards require the victim's next use strictly
        // after the incoming's end, so here the incoming just spills).
        assert!(alloc.assignments.len() <= 1);
    }

    #[test]
    fn test_segment_scan_unsegmented_worklist_is_fat_mode() {
        let a = lr(1, 0, 50, vec![0, 50], 10);
        let b = lr(2, 20, 30, vec![20, 30], 5);
        let mut alloc = LinearScanAllocator::new(vec![a, b], vec![PhysReg(1)]);
        assert!(!alloc.segment_mode);
        alloc.run();
        // Fat envelopes overlap: only one value can hold the register.
        assert!(alloc.assignments.len() <= 1);
    }

    #[test]
    fn test_segment_scan_verification_accepts_legal_sharing() {
        // Hole sharing (rotation) + die-at-birth point share (hint path) must
        // both pass the segment history verifier.
        let a = lr_seg(1, 0, 10, vec![0, 10], 10, vec![(0, 10)]);
        // b is born exactly at a's last use: legal point share, reachable
        // only through the hint path (rotation never applies die-at-birth).
        let mut b = lr_seg(2, 10, 20, vec![10, 20], 10, vec![(10, 20)]);
        b.reg_hint = Some(PhysReg(1));
        // c lives in a's second hole.
        let c = lr_seg(3, 30, 40, vec![30, 40], 10, vec![(30, 40)]);
        let mut alloc = LinearScanAllocator::new(vec![a, b, c], vec![PhysReg(1)]);
        assert!(alloc.segment_mode);
        alloc.run();
        // The verifier runs under CCC_VERIFY_REGALLOC; call it explicitly.
        alloc.verify_handled_history();
        assert_eq!(alloc.assignments.get(&1), Some(&PhysReg(1)));
        assert_eq!(alloc.assignments.get(&2), Some(&PhysReg(1)));
        assert_eq!(alloc.assignments.get(&3), Some(&PhysReg(1)));
    }

    #[test]
    fn test_hint_from_instruction_select_follows_false_val() {
        let sel_i32 = Instruction::Select {
            dest: crate::ir::reexports::Value(10),
            cond: Operand::Value(crate::ir::reexports::Value(1)),
            true_val: Operand::Const(crate::ir::reexports::IrConst::I32(0)),
            false_val: Operand::Value(crate::ir::reexports::Value(9)),
            ty: IrType::I32,
        };
        assert_eq!(hint_from_instruction(&sel_i32), Some((10, 9)));

        let sel_f64 = Instruction::Select {
            dest: crate::ir::reexports::Value(11),
            cond: Operand::Value(crate::ir::reexports::Value(1)),
            true_val: Operand::Value(crate::ir::reexports::Value(2)),
            false_val: Operand::Value(crate::ir::reexports::Value(3)),
            ty: IrType::F64,
        };
        assert_eq!(hint_from_instruction(&sel_f64), None);
    }

    #[test]
    fn test_live_range_from_interval() {
        let interval = LiveInterval {
            value_id: 42,
            start: 10,
            end: 20,
        };
        let range = LiveRange::from_interval(interval, 1);
        assert_eq!(range.value_id, 42);
        assert_eq!(range.start, 10);
        assert_eq!(range.end, 20);
        assert_eq!(range.loop_depth, 1);
        assert!(range.priority > 0);
        assert!(range.spill_weight > 0.0);
    }

    #[test]
    fn test_from_interval_inverted_span_does_not_underflow() {
        let interval = LiveInterval {
            value_id: 1,
            start: 20,
            end: 10,
        };
        let range = LiveRange::from_interval(interval, 0);
        assert!(range.spill_weight.is_finite());
        assert!(range.spill_weight > 0.0);
    }

    #[test]
    fn test_set_uses_sorts_and_dedups() {
        let mut r = lr(1, 0, 10, vec![], 1);
        r.set_uses(vec![8, 2, 2, 5, 0]);
        assert_eq!(r.uses, vec![0, 2, 5, 8]);
    }

    #[test]
    fn test_overlap_detection() {
        let range = lr(1, 10, 20, vec![], 1);
        assert!(range.overlaps(15, 25));
        assert!(range.overlaps(5, 15));
        assert!(range.overlaps(5, 25));
        assert!(!range.overlaps(21, 30));
        assert!(!range.overlaps(0, 9));
    }

    #[test]
    fn test_conflicts_with_die_at_birth() {
        let producer = lr(1, 0, 5, vec![0, 5], 2);
        let consumer = lr(2, 5, 10, vec![5, 10], 2);
        assert!(!producer.conflicts_with(&consumer));
        assert!(!consumer.conflicts_with(&producer));

        let extended = lr(3, 0, 5, vec![0], 2);
        assert!(extended.conflicts_with(&consumer));

        let overlapping = lr(4, 3, 7, vec![3, 7], 2);
        assert!(producer.conflicts_with(&overlapping));

        let disjoint = lr(5, 20, 30, vec![20, 30], 2);
        assert!(!producer.conflicts_with(&disjoint));
    }

    #[test]
    fn test_priority_weighting() {
        let interval = LiveInterval {
            value_id: 1,
            start: 0,
            end: 100,
        };
        let no_loop = LiveRange::from_interval(interval, 0);
        let in_loop = LiveRange::from_interval(interval, 1);
        let nested_loop = LiveRange::from_interval(interval, 2);
        assert!(in_loop.priority > no_loop.priority);
        assert!(nested_loop.priority > in_loop.priority);
        let d4 = LiveRange::from_interval(interval, 4);
        let d5 = LiveRange::from_interval(interval, 5);
        assert_eq!(d4.priority, d5.priority);
    }

    #[test]
    fn test_spill_weight_calculation() {
        let short_range = lr(1, 0, 10, vec![], 100);
        let long_range = lr(2, 0, 100, vec![], 100);
        assert!(short_range.spill_weight > long_range.spill_weight);
    }

    #[test]
    fn test_linear_scan_basic_allocation() {
        let ranges = vec![
            lr(1, 0, 10, vec![0, 5, 10], 3),
            lr(2, 20, 30, vec![20, 25, 30], 3),
            lr(3, 40, 50, vec![40, 45, 50], 3),
        ];
        let mut allocator = LinearScanAllocator::new(ranges, vec![PhysReg(0), PhysReg(1)]);
        allocator.run();
        assert_eq!(allocator.assignments.len(), 3);
        assert!(allocator.assignments.contains_key(&1));
        assert!(allocator.assignments.contains_key(&2));
        assert!(allocator.assignments.contains_key(&3));
    }

    #[test]
    fn test_linear_scan_spilling() {
        let ranges = vec![
            lr(1, 0, 100, vec![0, 50, 100], 3),
            lr(2, 10, 90, vec![10, 50, 90], 2),
        ];
        let mut allocator = LinearScanAllocator::new(ranges, vec![PhysReg(0)]);
        allocator.run();
        assert!(allocator.assignments.contains_key(&1));
        assert!(allocator.assignments.len() <= 2);
        assert!(allocator.assignments.contains_key(&1) || allocator.spill_slots.contains_key(&1));
        assert!(allocator.assignments.contains_key(&2) || allocator.spill_slots.contains_key(&2));
    }

    #[test]
    fn test_linear_scan_no_registers() {
        let mut allocator = LinearScanAllocator::new(vec![lr(1, 0, 10, vec![0, 10], 1)], vec![]);
        allocator.run();
        assert!(allocator.spill_slots.contains_key(&1));
        assert!(allocator.assignments.is_empty());
    }

    #[test]
    fn test_run_is_idempotent_and_sorts() {
        let ranges = vec![lr(2, 20, 30, vec![20, 30], 1), lr(1, 0, 10, vec![0, 10], 1)];
        let mut allocator = LinearScanAllocator::new(ranges, vec![PhysReg(0)]);
        allocator.run();
        assert_eq!(allocator.assignments.len(), 2);
        allocator.ranges = vec![lr(3, 0, 5, vec![0, 5], 1)];
        allocator.run();
        assert!(allocator.assignments.contains_key(&3));
        assert!(!allocator.assignments.contains_key(&1));
        assert!(!allocator.assignments.contains_key(&2));
        assert!(allocator.spill_slots.is_empty());
    }

    #[test]
    fn test_die_at_birth_hint_reuses_register() {
        let producer = lr(1, 0, 5, vec![0, 5], 2);
        let mut consumer = lr(2, 5, 10, vec![10], 2);
        consumer.follow_value = Some(1);
        let mut allocator =
            LinearScanAllocator::new(vec![producer, consumer], vec![PhysReg(0), PhysReg(1)]);
        allocator.run();
        let r1 = *allocator.assignments.get(&1).expect("producer assigned");
        let r2 = *allocator.assignments.get(&2).expect("consumer assigned");
        assert_eq!(r1, r2, "die-at-birth follow hint must coalesce");
    }

    #[test]
    fn test_evict_does_not_break_shared_register() {
        let a = lr(1, 0, 10, vec![0, 10], 1);
        let mut b = lr(2, 10, 40, vec![10, 20, 40], 100);
        b.follow_value = Some(1);
        let c = lr(3, 10, 30, vec![10, 30], 50);
        let mut allocator = LinearScanAllocator::new(vec![a, b, c], vec![PhysReg(0)]);
        allocator.run();
        assert!(allocator.assignments.contains_key(&2));
        if let (Some(&rb), Some(&rc)) =
            (allocator.assignments.get(&2), allocator.assignments.get(&3))
        {
            panic!(
                "B and overlapping C both assigned (regs {} and {})",
                rb.0, rc.0
            );
        }
        assert!(allocator.spill_slots.contains_key(&3) || !allocator.assignments.contains_key(&3));
    }

    #[test]
    fn test_select_evict_victim_skips_soon_use() {
        // A is cheapest but needed at 15 (inside incoming [10, 50]).
        // B is slightly costlier but not needed until 80 (after incoming).
        // Pick-then-reject would select A, fail the mode-3 window, and
        // spill the incoming. The multi-candidate search must pick B.
        let mut a = LinearScanAllocator::new(vec![], vec![PhysReg(0), PhysReg(1)]);
        a.init_registers();
        a.assignments.insert(1, PhysReg(0));
        a.assignments.insert(2, PhysReg(1));
        a.occupy_register(PhysReg(0), 101);
        a.occupy_register(PhysReg(1), 101);
        a.active.push(ActiveInterval {
            range: lr(1, 0, 100, vec![0, 15, 100], 1),
            phys_reg: PhysReg(0),
            occupancy_end: 100,
            occupancy_spans: vec![(0, 101)],

            next_use: None,
        });
        a.active.push(ActiveInterval {
            range: lr(2, 0, 100, vec![0, 80, 100], 2),
            phys_reg: PhysReg(1),
            occupancy_end: 100,
            occupancy_spans: vec![(0, 101)],

            next_use: None,
        });
        let incoming = lr(3, 10, 50, vec![10, 50], 10);

        let idx3 = a.select_evict_victim(&incoming, 3).expect("legal victim");
        assert_eq!(
            a.active[idx3].range.value_id, 2,
            "mode 3 must skip soon-used A and evict far-next-use B"
        );

        let idx2 = a.select_evict_victim(&incoming, 2).expect("mode-2 victim");
        assert_eq!(
            a.active[idx2].range.value_id, 1,
            "mode 2 has no next-use window: cheapest (A) wins"
        );
    }

    #[test]
    fn test_select_evict_victim_same_point_use_is_not_dead() {
        // A's last use is AT the incoming's start point (use-before-def in
        // the same instruction). Evicting A would hand its register to a
        // value whose definition overwrites it while A's operand is read.
        // The strict mode-3 window hides A (next use 15 <= incoming.end)
        // and no other victim exists, so the incoming is spilled. Guards
        // against reintroducing a "dead victim" search that ignores
        // same-point uses.
        let mut a = LinearScanAllocator::new(vec![], vec![PhysReg(0)]);
        a.init_registers();
        a.assignments.insert(1, PhysReg(0));
        a.occupy_register(PhysReg(0), 51);
        a.active.push(ActiveInterval {
            range: lr(1, 0, 50, vec![0, 15], 1),
            phys_reg: PhysReg(0),
            occupancy_end: 50,
            occupancy_spans: vec![(0, 51)],

            next_use: None,
        });
        let incoming = lr(3, 15, 100, vec![15, 40, 100], 50);
        assert!(
            a.select_evict_victim(&incoming, 3).is_none(),
            "victim whose last use coincides with incoming.start must not be evicted"
        );
    }

    #[test]
    fn test_select_evict_victim_never_evicts_abi_hinted() {
        // A is an ABI-hinted ParamRef (home == ABI register is a codegen
        // contract for the ordered parallel-copy emitter). A is dead at the
        // scan point, which would otherwise make it the ideal victim —
        // the hint protection must outrank the dead-victim exception.
        let mut a = LinearScanAllocator::new(vec![], vec![PhysReg(0)]);
        a.init_registers();
        a.assignments.insert(1, PhysReg(0));
        a.occupy_register(PhysReg(0), 51);
        let mut victim = lr(1, 0, 50, vec![0, 10], 1);
        victim.reg_hint = Some(PhysReg(0));
        a.active.push(ActiveInterval {
            range: victim,
            phys_reg: PhysReg(0),
            occupancy_end: 50,
            occupancy_spans: vec![(0, 51)],

            next_use: None,
        });
        let incoming = lr(3, 15, 100, vec![15, 40, 100], 50);
        assert!(
            a.select_evict_victim(&incoming, 3).is_none(),
            "ABI-hinted ParamRef must never be evicted, dead or not"
        );
    }

    #[test]
    fn test_next_use_after_binary_search() {
        let range = lr(1, 0, 50, vec![0, 10, 20, 40, 50], 5);
        assert_eq!(next_use_after(&range, 0), 0);
        assert_eq!(next_use_after(&range, 11), 20);
        assert_eq!(next_use_after(&range, 40), 40);
        assert_eq!(next_use_after(&range, 51), 50);
        assert_eq!(LinearScanAllocator::future_uses(&range, 20), 2);
        assert_eq!(LinearScanAllocator::future_uses(&range, 50), 0);
    }

    #[test]
    fn test_occupy_does_not_wrap() {
        let mut allocator = LinearScanAllocator::new(vec![], vec![PhysReg(0)]);
        allocator.init_registers();
        allocator.occupy_register(PhysReg(0), u32::MAX);
        assert_eq!(
            allocator.reg_free_until.get(&PhysReg(0)).copied(),
            Some(u32::MAX)
        );
    }

    #[test]
    fn test_allocate_spill_slot_is_stable() {
        let mut allocator = LinearScanAllocator::new(vec![], vec![]);
        let a = allocator.allocate_spill_slot(7);
        let b = allocator.allocate_spill_slot(7);
        let c = allocator.allocate_spill_slot(8);
        assert_eq!(a, b, "double allocate must return the same slot");
        assert_ne!(a, c, "distinct values must not alias slots");
    }

    #[test]
    fn test_exchange_incoming_cost_is_all_uses() {
        // Documents the intentional mode-5 asymmetry: incoming cost is
        // uses.len(), victim cost is uses strictly after scan point.
        let incoming = lr(1, 10, 40, vec![10, 20, 40], 3);
        let victim = lr(2, 0, 50, vec![0, 10, 30, 50], 3);
        assert_eq!(incoming.uses.len(), 3);
        assert_eq!(LinearScanAllocator::future_uses(&victim, incoming.start), 2);
        assert_eq!(
            LinearScanAllocator::future_uses(&incoming, incoming.start),
            2
        );
    }

    // ======================================================================
    // Position-relative cost model (per-use frequency + suffix costs)
    // ======================================================================

    /// Build a range whose uses carry explicit per-site frequencies.
    fn lr_weighted(
        value_id: u32,
        start: u32,
        end: u32,
        uses_weights: Vec<(u32, u64)>,
    ) -> LiveRange {
        let mut r = lr(value_id, start, end, Vec::new(), 1);
        let (u, w): (Vec<u32>, Vec<u64>) = uses_weights.into_iter().unzip();
        r.set_uses_weighted(u, w);
        r
    }

    /// With no per-use data attached every accessor must reproduce the
    /// pre-existing unit-weight behaviour exactly. This is the compatibility
    /// contract that keeps synthetic/hand-built ranges bit-identical.
    #[test]
    fn cost_model_degrades_to_use_counts_without_weights() {
        let r = lr(1, 0, 100, vec![10, 20, 30, 40], 7);
        assert!(r.use_weights.is_empty());
        assert_eq!(r.total_cost(), 4);
        assert_eq!(r.remaining_cost(0), 4);
        assert_eq!(r.remaining_cost(10), 3);
        assert_eq!(r.remaining_cost(30), 1);
        assert_eq!(r.remaining_cost(40), 0);
        assert_eq!(r.remaining_cost(999), 0);
        // Identical to the historical future-use count at every position.
        for pos in 0..=45u32 {
            assert_eq!(
                r.remaining_cost(pos),
                u64::from(LinearScanAllocator::future_uses(&r, pos)),
                "remaining_cost must equal future_uses at pos {pos}"
            );
        }
    }

    #[test]
    fn suffix_costs_are_exact_and_position_relative() {
        let r = lr_weighted(1, 0, 100, vec![(10, 1), (20, 10), (30, 100), (40, 1)]);
        assert_eq!(r.use_weights, vec![1, 10, 100, 1]);
        assert_eq!(r.suffix_cost, vec![112, 111, 101, 1, 0]);
        assert_eq!(r.total_cost(), 112);
        assert_eq!(r.remaining_cost(0), 112);
        assert_eq!(r.remaining_cost(10), 111);
        assert_eq!(r.remaining_cost(19), 111);
        assert_eq!(r.remaining_cost(20), 101);
        assert_eq!(r.remaining_cost(30), 1);
        assert_eq!(r.remaining_cost(40), 0);
    }

    /// Two reads of the same value by one instruction really do cost twice.
    #[test]
    fn duplicate_use_points_sum_their_weights() {
        let r = lr_weighted(1, 0, 50, vec![(10, 3), (10, 4), (20, 5)]);
        assert_eq!(r.uses, vec![10, 20]);
        assert_eq!(r.use_weights, vec![7, 5]);
        assert_eq!(r.total_cost(), 12);
        assert_eq!(r.remaining_cost(10), 5);
    }

    #[test]
    fn unsorted_weighted_uses_are_sorted_jointly() {
        let r = lr_weighted(1, 0, 50, vec![(30, 100), (10, 1), (20, 10)]);
        assert_eq!(r.uses, vec![10, 20, 30]);
        assert_eq!(r.use_weights, vec![1, 10, 100]);
        assert_eq!(r.remaining_cost(15), 110);
    }

    #[test]
    fn set_uses_invalidates_a_stale_cost_table() {
        let mut r = lr_weighted(1, 0, 50, vec![(10, 1000)]);
        assert_eq!(r.total_cost(), 1000);
        r.set_uses(vec![10, 20, 30]);
        assert!(r.use_weights.is_empty(), "stale weights must be dropped");
        assert_eq!(r.total_cost(), 3, "falls back to the unit-weight count");
        assert_eq!(r.remaining_cost(10), 2);
    }

    #[test]
    fn cost_boost_scales_and_saturates() {
        let mut r = lr_weighted(1, 0, 50, vec![(10, 2), (20, 3)]);
        assert_eq!(r.spill_cost_at(0), 5);
        r.boost_cost(64);
        assert_eq!(r.cost_boost, 64);
        assert_eq!(r.spill_cost_at(0), 320);
        assert_eq!(r.spill_cost_at(10), 192);
        // A zero factor must not zero out the cost.
        r.boost_cost(0);
        assert_eq!(r.cost_boost, 64);
        // Saturation, never wraparound into a bogus *low* cost.
        r.boost_cost(u64::MAX);
        assert_eq!(r.spill_cost_at(0), u64::MAX);
    }

    #[test]
    fn occupied_points_prefers_segment_coverage() {
        let mut r = lr(1, 0, 1000, vec![5, 900], 1);
        assert_eq!(r.occupied_points(), 1001, "no segments -> fat envelope");
        r.set_segments(vec![(0, 9), (900, 909)]);
        assert_eq!(r.occupancy_len, 20);
        assert_eq!(r.occupied_points(), 20);
    }

    // ======================================================================
    // Mode 6: position-relative eviction order
    // ======================================================================

    /// The defect mode-6 exists to fix.
    ///
    /// `victim` is a value with many uses that are ALL behind the scan point:
    /// at position 50 it is dead, so demoting it is free. `incoming` has two
    /// live uses ahead of it. The global-priority order (modes 1-3) protects
    /// the victim because its *lifetime total* is larger, and spills the
    /// incoming instead. The position-relative order sees the victim's
    /// remaining cost is 0 and takes the register.
    #[test]
    fn mode6_evicts_the_value_that_is_dead_at_the_scan_point() {
        let regs = vec![PhysReg(0)];
        let mut victim = lr_weighted(1, 0, 200, vec![(1, 100), (2, 100), (3, 100)]);
        victim.priority = 300;
        let mut incoming = lr_weighted(2, 50, 120, vec![(60, 1), (110, 1)]);
        incoming.priority = 2;

        assert_eq!(
            victim.remaining_cost(50),
            0,
            "victim is dead at the scan point"
        );
        assert_eq!(incoming.remaining_cost(50), 2);

        // Global-priority order (mode 3): 2 <= 300, so the victim is immune
        // and the incoming is demoted.
        let mut a3 = LinearScanAllocator::new(vec![], regs.clone());
        a3.init_registers();
        a3.allocate_range(victim.clone());
        assert_eq!(a3.select_evict_victim(&incoming, 3), None);

        // Position-relative order (mode 6): the victim costs 0 to demote.
        let mut a6 = LinearScanAllocator::new(vec![], regs);
        a6.init_registers();
        a6.allocate_range(victim);
        assert_eq!(a6.select_evict_victim(&incoming, 6), Some(0));
    }

    /// Mode 6 must still refuse to evict a value that is genuinely hotter
    /// from the scan point onward: the profitability guard is a strict
    /// comparison in the same currency as the ranking.
    #[test]
    fn mode6_never_evicts_a_hotter_remaining_value() {
        let regs = vec![PhysReg(0)];
        // Victim keeps a hot inner-loop use ahead of the scan point.
        let victim = lr_weighted(1, 0, 200, vec![(10, 1), (150, 1000)]);
        let incoming = lr_weighted(2, 50, 190, vec![(60, 1), (70, 1)]);
        assert!(victim.remaining_cost(50) > incoming.remaining_cost(50));

        let mut a = LinearScanAllocator::new(vec![], regs);
        a.init_registers();
        a.allocate_range(victim);
        assert_eq!(a.select_evict_victim(&incoming, 6), None);
    }

    /// Per-use frequency, not one scalar for the whole range: a value with a
    /// single inner-loop use must not outrank a value with many.
    #[test]
    fn mode6_ranks_by_per_use_frequency_not_max_depth() {
        let regs = vec![PhysReg(0), PhysReg(1)];
        // `one_hot`: one use at depth 2 (weight 100) plus cold uses.
        let mut one_hot = lr_weighted(1, 0, 300, vec![(100, 100), (101, 1), (102, 1)]);
        // `many_hot`: four uses at depth 2.
        let mut many_hot = lr_weighted(
            2,
            0,
            300,
            vec![(100, 100), (101, 100), (102, 100), (103, 100)],
        );
        // The legacy scalar model gives BOTH `10^2 * n_uses`, and `one_hot`
        // (3 uses) would even look comparable to `many_hot` (4 uses).
        one_hot.priority = 300;
        many_hot.priority = 400;

        let mut a = LinearScanAllocator::new(vec![], regs);
        a.init_registers();
        a.allocate_range(one_hot.clone());
        a.allocate_range(many_hot.clone());

        // An incoming hotter than `one_hot` but colder than `many_hot` must
        // pick `one_hot` as the victim.
        let incoming = lr_weighted(3, 50, 60, vec![(55, 200)]);
        let pick = a
            .select_evict_victim(&incoming, 6)
            .expect("a victim exists");
        assert_eq!(
            a.active[pick].range.value_id, 1,
            "must evict the range with the lower REMAINING weighted cost"
        );
    }

    /// Mode 6 keeps every soundness guard of mode 3: ABI-hinted values are
    /// never evicted, and the victim's next use must be past `incoming.end`.
    #[test]
    fn mode6_keeps_the_mode3_soundness_guards() {
        let regs = vec![PhysReg(0)];

        // (a) ABI-hinted victim is immune even at zero remaining cost.
        let mut hinted = lr_weighted(1, 0, 200, vec![(1, 100)]);
        hinted.reg_hint = Some(PhysReg(0));
        let incoming = lr_weighted(2, 50, 120, vec![(60, 1000)]);
        let mut a = LinearScanAllocator::new(vec![], regs.clone());
        a.init_registers();
        a.allocate_range(hinted);
        assert_eq!(a.select_evict_victim(&incoming, 6), None);

        // (b) A victim needed DURING the incoming's lifetime is refused.
        let victim = lr_weighted(3, 0, 200, vec![(1, 100), (80, 200)]);
        let incoming2 = lr_weighted(4, 50, 120, vec![(60, 1000), (119, 1000)]);
        assert!(victim.remaining_cost(50) < incoming2.remaining_cost(50));
        let mut b = LinearScanAllocator::new(vec![], regs);
        b.init_registers();
        b.allocate_range(victim);
        assert_eq!(
            b.select_evict_victim(&incoming2, 6),
            None,
            "next use 80 lies inside [50,120]: reload thrash, refuse"
        );
    }

    /// A soft preference is no contract: the range takes its preferred
    /// register when that is free, yet stays evictable (the guard that
    /// protects ABI-hinted ParamRefs must not cover it -- lz4's hot loop
    /// lost its end pointer to a call argument that could not be evicted).
    #[test]
    fn soft_register_preference_is_taken_but_stays_evictable() {
        let regs = vec![PhysReg(0), PhysReg(1)];
        let mut a = LinearScanAllocator::new(vec![], regs.clone());
        a.init_registers();
        let mut pref = lr_weighted(1, 0, 200, vec![(1, 100)]);
        pref.reg_pref = Some(PhysReg(1));
        assert_eq!(a.find_free_register(&pref), Some(PhysReg(1)));

        let one = vec![PhysReg(0)];
        let mut soft = lr_weighted(1, 0, 200, vec![(1, 100)]);
        soft.reg_pref = Some(PhysReg(0));
        let incoming = lr_weighted(2, 50, 120, vec![(60, 1000)]);
        let mut b = LinearScanAllocator::new(vec![], one.clone());
        b.init_registers();
        b.allocate_range(soft);
        assert_eq!(b.select_evict_victim(&incoming, 6), Some(0));

        let mut hard = lr_weighted(1, 0, 200, vec![(1, 100)]);
        hard.reg_hint = Some(PhysReg(0));
        let mut c = LinearScanAllocator::new(vec![], one);
        c.init_registers();
        c.allocate_range(hard);
        assert_eq!(c.select_evict_victim(&incoming, 6), None);
    }

    /// Cost-ratio escape (mode 3, K=CCC_EVICT_SHORT_K default 16): a victim
    /// whose next use lies inside the incoming's life is normally refused,
    /// but escapes when the incoming outweighs it by more than Kx (lz4's
    /// prio-700 span vs a prio-20 short: 35x escapes; struct_copy's ~7x
    /// stays gated). Demands nxt strictly inside (use-before-def hazard
    /// at nxt == pos refuses regardless of ratio), the victim dead at nxt
    /// (no remaining cost past it, else re-competition churn), and K=0
    /// disables.
    #[test]
    fn short_victim_escapes_by_cost_ratio() {
        let regs = vec![PhysReg(0)];
        // (a) 35x escapes: hot span takes the short's register.
        let victim = lr(1, 0, 200, vec![1, 80], 20);
        let incoming = lr(2, 50, 120, vec![60, 119], 700);
        let mut a = LinearScanAllocator::new(vec![], regs.clone());
        a.init_registers();
        a.allocate_range(victim);
        assert_eq!(a.select_evict_victim(&incoming, 3), Some(0));
        // (b) 7x stays gated: the short keeps its register.
        let victim = lr(3, 0, 200, vec![1, 80], 100);
        let incoming = lr(4, 50, 120, vec![60, 119], 700);
        let mut b = LinearScanAllocator::new(vec![], regs.clone());
        b.init_registers();
        b.allocate_range(victim);
        assert_eq!(b.select_evict_victim(&incoming, 3), None);
        // (c) nxt == pos refuses even at 35x (use-before-def hazard).
        let victim = lr(5, 0, 200, vec![1, 50], 20);
        let incoming = lr(6, 50, 120, vec![60, 119], 700);
        let mut c = LinearScanAllocator::new(vec![], regs.clone());
        c.init_registers();
        c.allocate_range(victim);
        assert_eq!(c.select_evict_victim(&incoming, 3), None);
        // (d) K=0 disables the escape entirely.
        let victim = lr(7, 0, 200, vec![1, 80], 20);
        let incoming = lr(8, 50, 120, vec![60, 119], 700);
        let mut d = LinearScanAllocator::new(vec![], regs.clone());
        d.init_registers();
        d.allocate_range(victim);
        Arc::get_mut(&mut d.ra_config).unwrap().evict_short_k = 0;
        assert_eq!(d.select_evict_victim(&incoming, 3), None);
        // (e) A victim that lives past its next use refuses even at 35x:
        // it would reload at nxt and keep re-competing (expat churn).
        let victim = lr(9, 0, 200, vec![1, 80, 150], 20);
        let incoming = lr(10, 50, 120, vec![60, 119], 700);
        let mut e = LinearScanAllocator::new(vec![], regs);
        e.init_registers();
        e.allocate_range(victim);
        assert_eq!(e.select_evict_victim(&incoming, 3), None);
    }

    /// The escape never fires on behalf of a slot-operand-only incoming
    /// (every remaining use servable from the spill slot with zero
    /// instructions — an integer compare's RHS on x86-64). Register
    /// residency buys such a value nothing but one saved def store; the
    /// steal would only displace the victim and squeeze the pool for the
    /// incoming's whole remaining life. The rot() regression: the
    /// sign-extended loop bound (priority 20) stole a priority-1 entry
    /// web's register at the default K=16 and cascaded the rotation's
    /// e-web through a per-iteration stack round trip.
    #[test]
    fn slot_operand_only_incoming_never_escapes() {
        let regs = vec![PhysReg(0)];
        // Same 35x pair that escapes in (a) above — but the incoming is a
        // compare-RHS-only value: the escape must refuse.
        let victim = lr(1, 0, 200, vec![1, 80], 20);
        let mut incoming = lr(2, 50, 120, vec![60, 119], 700);
        incoming.slot_operand_only = true;
        let mut a = LinearScanAllocator::new(vec![], regs.clone());
        a.init_registers();
        a.allocate_range(victim);
        assert_eq!(
            a.select_evict_victim(&incoming, 3),
            None,
            "a slot-operand-only incoming must not win the cost-ratio escape"
        );
        // Positive control: the identical pair without the flag still
        // escapes (the flag is the only difference).
        let incoming = lr(3, 50, 120, vec![60, 119], 700);
        let mut b = LinearScanAllocator::new(vec![], regs);
        b.init_registers();
        b.allocate_range(lr(4, 0, 200, vec![1, 80], 20));
        assert_eq!(b.select_evict_victim(&incoming, 3), Some(0));
        // The flag does not suppress CLEAN evictions (victim's next use
        // past the incoming's end): a slot-operand-only incoming may still
        // take a register nobody else needs in the window.
        let victim = lr(5, 0, 200, vec![1, 200], 20);
        let mut incoming = lr(6, 50, 120, vec![60, 119], 700);
        incoming.slot_operand_only = true;
        let mut c = LinearScanAllocator::new(vec![], vec![PhysReg(0)]);
        c.init_registers();
        c.allocate_range(victim);
        assert_eq!(
            c.select_evict_victim(&incoming, 3),
            Some(0),
            "clean eviction (nxt > incoming.end) is unaffected by the flag"
        );
    }

    /// A slot-operand-only VICTIM is the free eviction: demoting it costs
    /// one store at its def and no reload, so even a lower-priority incoming
    /// takes its register, and the next-use churn gate does not apply. The
    /// struct_copy regression: three hoisted FP constants (priority 40)
    /// held XMM registers while every dx/dy/dz temporary (priority 10-20)
    /// round-tripped the stack. Only scans that opt in (the x86-64 XMM
    /// scan) rank it so; the GPR default keeps the ordinary gates.
    #[test]
    fn slot_operand_only_victim_is_the_free_eviction() {
        let regs = vec![PhysReg(0)];
        let constant = |slot: bool, hinted: bool| {
            let mut r = lr(1, 0, 200, vec![10, 150], 40);
            r.slot_operand_only = slot;
            if hinted {
                r.reg_hint = Some(PhysReg(0));
            }
            r
        };
        let evict_in = |free: bool, victim: LiveRange, incoming: &LiveRange| {
            let mut a = LinearScanAllocator::new(vec![], regs.clone());
            a.free_slot_victims = free;
            a.init_registers();
            a.allocate_range(victim);
            a.select_evict_victim(incoming, 3)
        };
        let evict = |victim: LiveRange, incoming: &LiveRange| evict_in(true, victim, incoming);
        // Next use 150 > incoming end 60 would pass the gate anyway; use a
        // victim used INSIDE the incoming's life to prove the gate is skipped.
        let inside = |slot: bool| {
            let mut r = lr(1, 0, 200, vec![10, 58, 150], 40);
            r.slot_operand_only = slot;
            r
        };
        let temp = lr(2, 50, 60, vec![55, 59], 10);
        assert_eq!(evict(constant(true, false), &temp), Some(0));
        assert_eq!(
            evict(inside(true), &temp),
            Some(0),
            "no reload: churn gate skipped"
        );
        // Controls: the flag is the only difference.
        assert_eq!(evict(constant(false, false), &temp), None);
        assert_eq!(evict(inside(false), &temp), None);
        // A slot-operand-only incoming gains nothing from the register.
        let mut slot_temp = lr(3, 50, 60, vec![55, 59], 10);
        slot_temp.slot_operand_only = true;
        assert_eq!(evict(constant(true, false), &slot_temp), None);
        // ABI-hinted values stay protected.
        assert_eq!(evict(constant(true, true), &temp), None);
        // A scan that does not opt in (GPR) keeps the ordinary gates: the
        // slot-operand-only victim is protected exactly like the control.
        assert_eq!(evict_in(false, constant(true, false), &temp), None);
        assert_eq!(evict_in(false, inside(true), &temp), None);
    }

    /// The x86-64 scalar FP slot-operand positions: the RHS of
    /// add/sub/mul/div and the LHS of commutative add/mul fold the slot as
    /// the memory source; a non-commutative LHS, `x op x`, the operands of a
    /// multiply that may contract into its single add/sub user, and integer
    /// ALU operands do not.
    #[test]
    fn fp_binop_slot_operand_positions_are_exact() {
        if crate::common::types::target_elf_machine() != crate::backend::elf::EM_X86_64 {
            return; // classification disabled off x86-64
        }
        use crate::ir::reexports::Value;
        let v = |id: u32| Operand::Value(Value(id));
        let bin = |dest: u32, op: IrBinOp, lhs: u32, rhs: u32, ty: IrType| Instruction::BinOp {
            dest: Value(dest),
            op,
            lhs: v(lhs),
            rhs: v(rhs),
            ty,
        };
        let mut f = IrFunction::new("t".to_string(), IrType::F64, vec![], false);
        f.blocks.push(crate::ir::reexports::BasicBlock {
            label: crate::ir::reexports::BlockId(0),
            instructions: vec![
                bin(20, IrBinOp::Mul, 1, 2, IrType::F64),    // 0: both fold
                bin(21, IrBinOp::Sub, 3, 4, IrType::F64),    // 1: rhs only
                bin(22, IrBinOp::Mul, 5, 5, IrType::F64),    // 2: x*x stages x
                bin(23, IrBinOp::Mul, 6, 7, IrType::F64),    // 3: may contract...
                bin(24, IrBinOp::Add, 23, 8, IrType::F64),   // 4: ...into this add
                bin(25, IrBinOp::Add, 9, 10, IrType::I64),   // 5: integer ALU
                bin(26, IrBinOp::SDiv, 12, 11, IrType::F32), // 6: f32 div rhs
            ],
            terminator: Terminator::Return(Some(v(20))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        let points: [(u32, u32); 12] = [
            (1, 0),
            (2, 0),
            (3, 1),
            (4, 1),
            (5, 2),
            (6, 3),
            (7, 3),
            (8, 4),
            (9, 5),
            (10, 5),
            (11, 6),
            (12, 6),
        ];
        let mut ranges: Vec<LiveRange> = points
            .iter()
            .map(|&(id, p)| lr(id, 0, p, vec![p], 10))
            .collect();
        mark_slot_operand_only(
            &mut ranges,
            &f,
            &FxHashMap::default(),
            &FxHashMap::default(),
        );
        let flag = |id: u32| {
            ranges
                .iter()
                .find(|r| r.value_id == id)
                .unwrap()
                .slot_operand_only
        };
        assert!(flag(1), "commutative mul LHS folds");
        assert!(flag(2), "mul RHS folds");
        assert!(!flag(3), "sub LHS is staged");
        assert!(flag(4), "sub RHS folds");
        assert!(!flag(5), "x*x stages x once");
        assert!(
            !flag(6) && !flag(7),
            "a contractible mul loads both operands"
        );
        assert!(flag(8), "the add consuming it still folds its RHS");
        assert!(
            !flag(9) && !flag(10),
            "integer ALU operands are not slot-direct"
        );
        assert!(flag(11), "f32 div RHS folds");
        assert!(!flag(12), "div LHS is staged");
    }

    /// Modes 1-3 must be untouched by the cost model: same victim, same
    /// refusal, whether or not per-use weights happen to be attached.
    #[test]
    fn legacy_modes_are_unaffected_by_attached_weights() {
        let regs = vec![PhysReg(0)];
        let build = |weighted: bool| {
            let mut victim = if weighted {
                lr_weighted(1, 0, 200, vec![(1, 1), (2, 1)])
            } else {
                lr(1, 0, 200, vec![1, 2], 2)
            };
            victim.priority = 2;
            let mut incoming = if weighted {
                lr_weighted(2, 50, 120, vec![(130, 1), (140, 1), (150, 1)])
            } else {
                lr(2, 50, 120, vec![130, 140, 150], 3)
            };
            incoming.priority = 3;
            (victim, incoming)
        };
        for weighted in [false, true] {
            let (victim, incoming) = build(weighted);
            let mut a = LinearScanAllocator::new(vec![], regs.clone());
            a.init_registers();
            a.allocate_range(victim);
            assert_eq!(
                a.select_evict_victim(&incoming, 3),
                Some(0),
                "mode 3 decision must not depend on the cost table (weighted={weighted})"
            );
        }
    }

    // ── prefer_touched (RA-CALLEE-STICKY) ───────────────────────────────────

    fn sticky_run(no_sticky: bool, prefer: bool) -> FxHashMap<u32, PhysReg> {
        // v1 [0,5] and v2 [2,8] need two registers; v3 [10,12] starts after
        // both died. Rotation hands v3 the untouched third register.
        let ranges = vec![
            lr(1, 0, 5, vec![5], 10),
            lr(2, 2, 8, vec![8], 10),
            lr(3, 10, 12, vec![12], 10),
        ];
        let mut cfg = RaConfig::default();
        cfg.no_callee_sticky = no_sticky;
        let mut alloc = LinearScanAllocator::new_with_config(
            ranges,
            vec![PhysReg(1), PhysReg(2), PhysReg(3)],
            &std::sync::Arc::new(cfg),
        );
        alloc.prefer_touched = prefer;
        alloc.run();
        alloc.assignments
    }

    #[test]
    fn prefer_touched_reuses_a_dead_touched_register_before_a_fresh_one() {
        let a = sticky_run(false, true);
        assert_eq!(a[&1], PhysReg(1));
        assert_eq!(a[&2], PhysReg(2));
        assert!(
            a[&3] == PhysReg(1) || a[&3] == PhysReg(2),
            "a third callee-saved register was opened: {a:?}"
        );
    }

    #[test]
    fn rotation_is_kept_without_the_flag_or_under_the_knob() {
        assert_eq!(sticky_run(false, false)[&3], PhysReg(3));
        assert_eq!(sticky_run(true, true)[&3], PhysReg(3));
    }

    #[test]
    fn phase2c_hot_loop_span_evicts_cheap_non_span_victim() {
        let mut short = lr_weighted(1, 5, 12, vec![(12, 100)]);
        short.spans_loop = false;

        let mut hot_span = lr_weighted(2, 8, 50, vec![(20, 600), (40, 500)]);
        hot_span.spans_loop = true;
        hot_span.span_marked = true;
        hot_span.span_has_in_loop_use = true;

        let mut alloc = LinearScanAllocator::new(vec![short, hot_span], vec![PhysReg(6)]);
        alloc.phase2c_span_over_local = true;
        alloc.run();
        assert_eq!(alloc.assignments.get(&2), Some(&PhysReg(6)));
        assert!(!alloc.assignments.contains_key(&1));
    }

    #[test]
    fn phase2c_non_span_victim_ignores_slot_operand_only_incoming() {
        let mut short = lr_weighted(1, 5, 12, vec![(12, 100)]);
        short.spans_loop = false;

        let mut bound = lr_weighted(2, 8, 50, vec![(20, 600), (40, 500)]);
        bound.spans_loop = true;
        bound.span_marked = true;
        bound.span_has_in_loop_use = true;
        bound.slot_operand_only = true;

        let mut alloc = LinearScanAllocator::new(vec![short, bound], vec![PhysReg(6)]);
        alloc.phase2c_span_over_local = true;
        alloc.run();
        assert_eq!(alloc.assignments.get(&1), Some(&PhysReg(6)));
        assert!(!alloc.assignments.contains_key(&2));
    }

    #[test]
    fn prefer_fold_base_prefers_fold_pool_and_falls_back_when_busy() {
        // Non-fold reg PhysReg(10) (%r11 on x86) sits ahead of fold-capable
        // PhysReg(11) (%r10) in available_regs and is also requested as reg_pref:
        // a fold-base range must still pick PhysReg(11) while free, and fall
        // back to PhysReg(10) only once PhysReg(11) is occupied.
        let mut r1 = lr(1, 0, 20, vec![0, 20], 10);
        r1.prefer_fold_base = true;
        r1.reg_pref = Some(PhysReg(10));

        let mut r2 = lr(2, 2, 18, vec![2, 18], 10);
        r2.prefer_fold_base = true;

        let mut alloc = LinearScanAllocator::new(vec![r1, r2], vec![PhysReg(10), PhysReg(11)]);
        alloc.fold_base_regs = vec![PhysReg(11)];
        alloc.run();
        assert_eq!(alloc.assignments.get(&1), Some(&PhysReg(11)));
        assert_eq!(alloc.assignments.get(&2), Some(&PhysReg(10)));
    }
}
