//! Liveness analysis for IR values.
//!
//! Two live-range views (both use the same program-point numbering:
//! +1 per instruction, +1 per terminator):
//!
//! * [`LivenessResult::intervals`] — **fat** `[earliest def, last preserve]`
//!   per value. Loop-carried values cover the whole layout span of the loop.
//!   Part 1 `iv_map` / phi-coalesce / loop-pin depend on one interval per
//!   value (last-write-wins on a segmented vec is a miscompile).
//! * [`LivenessResult::segments`] — **hole-aware** pieces. A value defined
//!   in B0, used in B2, dead in B1 (diamond) does *not* cover B1. Linear
//!   scan on `segments` is the cheap 80% of LLVM's split: a call on the
//!   dead arm no longer forces a callee-saved GPR.
//!
//! Pipeline:
//! 1. Sequential program points.
//! 2. Per-block gen/kill bitsets (dense value ids). Implicit uses (GEP-fold,
//!    F128 source pointer, phi-incoming Copies) are inserted into gen *before*
//!    dataflow.
//! 3. Backward dataflow to a true fixpoint (worklist, seeded so exits pop
//!    first). No iteration cap — a cap is an under-approx → miscompile.
//!    `live_in[B]  = gen[B] ∪ (live_out[B] − kill[B])`
//!    `live_out[B] = ⋃ live_in[S]`  for successors `S` of `B`
//! 4. Fat intervals from live-through blocks + setjmp extension.
//! 5. Segments from raw def/use + live_in/live_out (holes preserved).
//!
//! Safe degradation is **over**-approximation (more spills), never under.

use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::types::IrType;
use crate::ir::reexports::{Instruction, IrBinOp, IrConst, IrFunction, Operand, Terminator, Value};
use std::sync::OnceLock;

/// `[start, end]` in program-point numbering.
/// `start` = defining point (or block entry if live-in), `end` = last point
/// the value must be preserved. Closed on both ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveInterval {
    pub start: u32,
    pub end: u32,
    pub value_id: u32,
}

/// Count instructions plus terminators without consuming the undefined-point
/// sentinel (`u32::MAX`). The final exclusive endpoint must also fit below it.
/// Kept separate so boundary behavior is testable without enormous IR fixtures.
fn checked_program_point_count(lengths: impl IntoIterator<Item = usize>) -> Option<u32> {
    lengths.into_iter().try_fold(0u32, |total, len| {
        total
            .checked_add(u32::try_from(len).ok()?)?
            .checked_add(1)
            .filter(|&end| end < u32::MAX)
    })
}

/// Reject unsupported functions before constructing any liveness coordinates.
/// A capacity failure is deliberately explicit (reported by the compiler's
/// worker-panic diagnostic), never a saturated/aliased coordinate or lost range.
/// This O(blocks) preflight is shared by ordinary and synthetic liveness.
pub(crate) fn validate_program_point_capacity(func: &IrFunction) {
    assert!(
        checked_program_point_count(func.blocks.iter().map(|b| b.instructions.len())).is_some(),
        "function '{}' exceeds the supported liveness program-point capacity",
        func.name,
    );
}

/// Result of liveness analysis.
///
/// Extra fields beyond `intervals` / `call_points` / `block_loop_depth` are
/// additive: Part 1 that only reads those three stays correct. Switch the
/// linear scan to [`Self::segments`] to take the hole-aware win.
pub struct LivenessResult {
    /// Fat `[def, last_use]` — **exactly one** entry per value that has a def.
    pub intervals: Vec<LiveInterval>,
    /// Hole-aware pieces, sorted by `(start, value_id)`. Multiple per value.
    pub segments: Vec<LiveInterval>,
    /// Sorted program points that clobber the caller-saved set.
    pub call_points: Vec<u32>,
    /// Sorted subset of `call_points`: hidden call SEQUENCES that are not
    /// source-level calls -- a dynamic-model TLS address the backend emits as
    /// a branch-and-link (`common::tls::address_is_call_sequence`). They
    /// clobber exactly like a call for home ELIGIBILITY (no caller-saved home
    /// may span one: the text peephole models the `blr` as a full call), but
    /// the allocator's spill-PRIORITY heuristics (Phase 1 promotion, leaf
    /// detection, Phase 2c admission) must not treat them as calls: doing so
    /// handed every value spanning one TLS access the callee-saved pool ahead
    /// of the function's hot parameters, which then spilled.
    pub sequence_call_points: Vec<u32>,
    /// Sorted subset of `call_points`: calls whose `CallInfo::cold` hint is
    /// set, i.e. calls on rarely executed paths.
    pub cold_call_points: Vec<u32>,
    /// Result value of each cold call, parallel to `cold_call_points`.
    pub cold_call_results: Vec<Option<u32>>,
    /// Loop nesting depth per block. Length is always `func.blocks.len()`.
    pub block_loop_depth: Vec<u32>,
    /// Linearized `[header_start, latch_end]` extent of every natural loop
    /// (one entry per distinct back-edge target, latch end = the latest
    /// block end among that header's back-edge sources). A live range whose
    /// fat envelope covers such an extent holds its register for the whole
    /// body of the loop, on every iteration — the property the register
    /// allocator's loop-span admission cap keys on (RA-PRESSURE-1).
    pub loop_extents: Vec<(u32, u32)>,
    /// Inclusive start point of each block. Length = `func.blocks.len()`.
    pub block_starts: Vec<u32>,
    /// Inclusive terminator point of each block. Length = `func.blocks.len()`.
    pub block_ends: Vec<u32>,
    /// One past the last assigned program point.
    pub num_points: u32,
    /// Values whose liveness was extended past their direct uses because they
    /// are GEP bases folded into Load/Store addressing. Each folded access
    /// reads the base register at the access point, so these values are used
    /// far more often than the raw operand walk records; the allocator must
    /// not rank them by that under-count (see regalloc's priority boost).
    pub gep_base_values: FxHashSet<u32>,
    /// Exact program points at which a folded Load/Store re-reads a value's
    /// register with NO IR operand (the GEP chain was absorbed into the
    /// addressing). Map of value id → the access points. This is the exact
    /// hidden-read table the phi-coalesce destructive-update veto consults:
    /// the block-granular segments cannot distinguish a same-block latch
    /// phi's live-in/live-out whole-block cover from a real read inside the
    /// update window (every tight-loop accumulator web was vetoed).
    pub folded_read_points: FxHashMap<u32, Vec<u32>>,
    id_to_dense: FxHashMap<u32, usize>,
    live_in: Vec<BitSet>,
    live_out: Vec<BitSet>,
}

impl LivenessResult {
    pub fn is_live_in(&self, block_idx: usize, value_id: u32) -> bool {
        let Some(set) = self.live_in.get(block_idx) else {
            return false;
        };
        let Some(&d) = self.id_to_dense.get(&value_id) else {
            return false;
        };
        set.contains(d)
    }

    pub fn is_live_out(&self, block_idx: usize, value_id: u32) -> bool {
        let Some(set) = self.live_out.get(block_idx) else {
            return false;
        };
        let Some(&d) = self.id_to_dense.get(&value_id) else {
            return false;
        };
        set.contains(d)
    }

    /// Block containing `point`, or `None` if out of range.
    pub fn block_index_at(&self, point: u32) -> Option<usize> {
        if self.block_starts.is_empty() {
            return None;
        }
        let i = self.block_starts.partition_point(|&s| s <= point);
        if i == 0 {
            return None;
        }
        let b = i - 1;
        if point <= self.block_ends[b] {
            Some(b)
        } else {
            None
        }
    }

    /// Point query against hole-aware segments (closed `[start, end]`).
    pub fn is_live_at(&self, value_id: u32, point: u32) -> bool {
        self.segments
            .iter()
            .any(|iv| iv.value_id == value_id && iv.start <= point && point <= iv.end)
    }

    /// True iff `point` is the start coordinate of some block `b` (`point ==
    /// block_starts[b]`) and `value_id` is `live_in` to `b`.
    ///
    /// Because a block's entry and its first instruction share coordinate
    /// `block_starts[b]`, an interval or segment starting at `s` represents a
    /// birth at `s` only when `!is_live_in_at_point(value_id, s)`. When
    /// `is_live_in_at_point(value_id, s)` holds — including when all defining
    /// predecessors sit later in linear block layout (e.g. after inlining or
    /// jump threading) — `value_id` already carries a live value immediately
    /// before the instruction at `s` executes.
    #[inline]
    pub fn is_live_in_at_point(&self, value_id: u32, point: u32) -> bool {
        match self.block_starts.binary_search(&point) {
            Ok(b) => self.is_live_in(b, value_id),
            Err(_) => false,
        }
    }

    /// True iff `[start, end]` of `value_id` is live across any point in sorted
    /// `call_points`: strictly interior calls (`start < cp < end`) always span,
    /// and a boundary call at `cp == start < end` spans iff `value_id` is
    /// already live-in at `start` rather than born as the call's output.
    #[inline]
    pub fn range_spans_any_call(
        &self,
        value_id: u32,
        start: u32,
        end: u32,
        call_points: &[u32],
    ) -> bool {
        if start >= end {
            return false;
        }
        let idx = if self.is_live_in_at_point(value_id, start) {
            call_points.partition_point(|&cp| cp < start)
        } else {
            call_points.partition_point(|&cp| cp <= start)
        };
        idx < call_points.len() && call_points[idx] < end
    }

    /// True iff some **segment** is live across a call: `start < cp < end`, or
    /// `cp == start < end` when `value_id` is live-in to the block starting at
    /// `start` (e.g. a diamond arm or out-of-order loop header whose first
    /// instruction is a call).
    pub fn live_across_any_call(&self, value_id: u32) -> bool {
        self.segments.iter().any(|iv| {
            iv.value_id == value_id
                && self.range_spans_any_call(value_id, iv.start, iv.end, &self.call_points)
        })
    }

    pub fn fat_interval(&self, value_id: u32) -> Option<(u32, u32)> {
        self.intervals
            .iter()
            .find(|iv| iv.value_id == value_id)
            .map(|iv| (iv.start, iv.end))
    }
}

// ── Compact bitset for dataflow ──────────────────────────────────────────────

/// Bitset over a dense `[0..num_bits)` index space, stored as `u64` words.
#[derive(Clone, Debug)]
struct BitSet {
    words: Vec<u64>,
}

impl BitSet {
    fn new(num_bits: usize) -> Self {
        Self {
            words: vec![0u64; num_bits.div_ceil(64)],
        }
    }

    #[inline(always)]
    fn insert(&mut self, idx: usize) {
        debug_assert!(
            idx / 64 < self.words.len(),
            "BitSet::insert index {idx} out of range ({} words)",
            self.words.len()
        );
        let word = idx / 64;
        let bit = idx % 64;
        self.words[word] |= 1u64 << bit;
    }

    #[inline(always)]
    fn contains(&self, idx: usize) -> bool {
        let word = idx / 64;
        if word >= self.words.len() {
            return false;
        }
        let bit = idx % 64;
        (self.words[word] >> bit) & 1 != 0
    }

    /// `self |= other`. Returns whether `self` changed.
    fn union_with(&mut self, other: &BitSet) -> bool {
        debug_assert_eq!(self.words.len(), other.words.len());
        let mut changed = false;
        for (w, o) in self.words.iter_mut().zip(other.words.iter()) {
            let old = *w;
            *w |= *o;
            changed |= *w != old;
        }
        changed
    }

    /// `self = gen ∪ (out − kill)`. Returns whether `self` changed.
    fn assign_gen_union_out_minus_kill(
        &mut self,
        gen_set: &BitSet,
        out: &BitSet,
        kill: &BitSet,
    ) -> bool {
        debug_assert_eq!(self.words.len(), gen_set.words.len());
        debug_assert_eq!(self.words.len(), out.words.len());
        debug_assert_eq!(self.words.len(), kill.words.len());
        let mut changed = false;
        for i in 0..self.words.len() {
            let new_val = gen_set.words[i] | (out.words[i] & !kill.words[i]);
            if new_val != self.words[i] {
                self.words[i] = new_val;
                changed = true;
            }
        }
        changed
    }

    fn bits_eq(&self, other: &BitSet) -> bool {
        self.words == other.words
    }

    fn copy_from(&mut self, other: &BitSet) {
        debug_assert_eq!(self.words.len(), other.words.len());
        self.words.copy_from_slice(&other.words);
    }

    fn for_each_set_bit(&self, mut f: impl FnMut(usize)) {
        for (word_idx, &word) in self.words.iter().enumerate() {
            if word == 0 {
                continue;
            }
            let base = word_idx * 64;
            let mut w = word;
            while w != 0 {
                let tz = w.trailing_zeros() as usize;
                f(base + tz);
                w &= w - 1;
            }
        }
    }

    fn clear(&mut self) {
        for w in &mut self.words {
            *w = 0;
        }
    }
}

/// One value's def/use footprint inside one block.
#[derive(Clone, Copy, Debug)]
struct BlockTouch {
    block: u32,
    /// First program point in `block` that defines or reads the value.
    first: u32,
    /// Last program point in `block` that defines or reads the value.
    last: u32,
    /// `first` is a definition (the value is born there, not live-in).
    first_is_def: bool,
    /// Latest read in `block` strictly preceding `first_redef`.
    pre_redef_last_use: u32,
    /// First full-overwrite `Copy` redefinition in `block` after a read.
    first_redef: u32,
    /// False if any non-`Copy` def or conflicting event invalidates the split.
    redef_valid: bool,
}

/// Per-value, per-block def/use footprints — the local evidence
/// [`build_segments`] needs in addition to the block-level `live_in` /
/// `live_out` bits.
///
/// The global `def_points[d]` (FIRST def) and `last_use_points[d]` (LAST
/// use) are enough for the fat `[def, last_use]` interval, but a hole-aware
/// segment must be produced for EVERY block in which the value is defined
/// or read, including blocks where it is neither live-in nor live-out.
/// Phi-eliminated loop-carried values are the canonical shape: the latch
/// re-defines the value (`Copy v_phi ← v_next`) and reads it (the rotated
/// loop condition) with the value dead at both block boundaries. Deriving
/// segments from live-in/live-out bits alone left that block as a hole, and
/// the segment scan handed the value's register to a temporary between the
/// latch copy and the condition (preboot ZSTD `HUF_decompress4X2` on the
/// non-BMI2 path: `endSignal` was clobbered by the `op4 < oend` compare, the
/// 4-stream Huffman loop exited early, and the kernel decompressor reported
/// "ZSTD-compressed data is corrupt").
///
/// Every writer of `last_use_points` / `def_points` records the same event
/// here, so `touch(d, b)` is exactly the set of points the fat interval was
/// built from, split by block.
struct BlockTouches {
    per_value: Vec<Vec<BlockTouch>>,
}

impl BlockTouches {
    fn new(num_values: usize) -> Self {
        Self {
            per_value: vec![Vec::new(); num_values],
        }
    }

    /// Record that `dense` is defined (`is_def`) or read at `point` inside
    /// `block`. The main walk visits blocks in layout order with increasing
    /// points, so the common case is an update of the last entry; the
    /// post-walk extensions (folded reads, phi-incoming copies, F128 source
    /// pointers) may hit any earlier block and fall back to a search.
    fn add(&mut self, dense: usize, block: usize, point: u32, is_def: bool) {
        let block = block as u32;
        let list = &mut self.per_value[dense];
        let slot = match list.last_mut() {
            Some(t) if t.block == block => Some(t),
            _ => list.iter_mut().rev().find(|t| t.block == block),
        };
        match slot {
            Some(t) => {
                if is_def {
                    // Any non-Copy definition (including same-block multi-def)
                    // conservatively invalidates same-block redef splitting.
                    t.redef_valid = false;
                    t.first_redef = u32::MAX;
                } else if t.first_redef != u32::MAX {
                    if point < t.first_redef {
                        if t.pre_redef_last_use == u32::MAX || point > t.pre_redef_last_use {
                            t.pre_redef_last_use = point;
                        }
                    } else if point == t.first_redef {
                        t.redef_valid = false;
                        t.first_redef = u32::MAX;
                    }
                } else if !t.first_is_def {
                    if t.pre_redef_last_use == u32::MAX || point > t.pre_redef_last_use {
                        t.pre_redef_last_use = point;
                    }
                }
                if point < t.first || (point == t.first && is_def) {
                    t.first = point;
                    t.first_is_def = is_def;
                    if is_def {
                        t.redef_valid = false;
                        t.first_redef = u32::MAX;
                    }
                }
                if point > t.last {
                    t.last = point;
                }
            }
            None => list.push(BlockTouch {
                block,
                first: point,
                last: point,
                first_is_def: is_def,
                pre_redef_last_use: if is_def { u32::MAX } else { point },
                first_redef: u32::MAX,
                redef_valid: !is_def,
            }),
        }
    }

    fn add_copy_redef(&mut self, dense: usize, block: usize, point: u32) {
        let block_u32 = block as u32;
        let list = &mut self.per_value[dense];
        let slot = match list.last_mut() {
            Some(t) if t.block == block_u32 => Some(t),
            _ => list.iter_mut().rev().find(|t| t.block == block_u32),
        };
        match slot {
            Some(t) => {
                if t.redef_valid
                    && !t.first_is_def
                    && t.first_redef == u32::MAX
                    && t.pre_redef_last_use != u32::MAX
                    && point > t.pre_redef_last_use
                {
                    t.first_redef = point;
                } else if t.first_redef == u32::MAX {
                    t.redef_valid = false;
                }
                if point > t.last {
                    t.last = point;
                }
            }
            None => self.add(dense, block, point, true),
        }
    }

    fn get(&self, dense: usize, block: usize) -> Option<BlockTouch> {
        let block = block as u32;
        self.per_value[dense]
            .iter()
            .find(|t| t.block == block)
            .copied()
    }

    /// `block -> dense values touched in it` (for the segment builder).
    fn by_block(&self, num_blocks: usize) -> Vec<Vec<usize>> {
        let mut out: Vec<Vec<usize>> = vec![Vec::new(); num_blocks];
        for (dense, list) in self.per_value.iter().enumerate() {
            for t in list {
                out[t.block as usize].push(dense);
            }
        }
        out
    }
}

/// Block index containing program point `point` (`block_start_points` is
/// sorted ascending and every point belongs to exactly one block).
fn block_of_point(block_start_points: &[u32], point: u32) -> usize {
    block_start_points
        .partition_point(|&s| s <= point)
        .saturating_sub(1)
}

/// Intermediate state from Phase 1 (program points + gen/kill).
struct ProgramPointState {
    block_start_points: Vec<u32>,
    block_end_points: Vec<u32>,
    def_points: Vec<u32>,
    last_use_points: Vec<u32>,
    block_gen: Vec<BitSet>,
    block_kill: Vec<BitSet>,
    block_id_to_idx: FxHashMap<u32, usize>,
    setjmp_points: Vec<u32>,
    f128_loads: Vec<(u32, u32)>,
    /// SSA / phi-elim copy edges `dest → [src, …]`.
    copy_src: FxHashMap<u32, Vec<u32>>,
    call_points: Vec<u32>,
    sequence_call_points: Vec<u32>,
    cold_call_points: Vec<u32>,
    cold_call_results: Vec<Option<u32>>,
    num_points: u32,
    /// Per-value, per-block def/use footprints (see [`BlockTouches`]).
    touches: BlockTouches,
}

/// Compute live intervals for all non-alloca values in a function.
///
/// Always walks the IR (even when every dest is an alloca): vecreg builds
/// synthetic alloca intervals and *must* see real `call_points`.
pub fn compute_live_intervals(func: &IrFunction) -> LivenessResult {
    compute_live_intervals_with_hidden_reads(func, &FxHashMap::default())
}

/// [`compute_live_intervals`] plus backend-invisible operand reads.
///
/// `hidden_reads` maps an operand value id to the consumer value ids whose
/// emission re-reads that operand's register without any IR operand
/// recording it: the peeled root of a SIB-folded GEP index
/// (`resolve_index` looks through Cast/Shl/Mul/Add/Sub, so the register
/// read at the Load/Store is e.g. the U8 load feeding a zext, not the GEP's
/// own offset operand) and CMP-REPLAY operands re-compared at the Cmp's
/// consumers. The operand is treated as used at the consumer's definition
/// and at every IR use of the consumer, and the reads are fed into the
/// SAME backward dataflow as ordinary uses. Liveness is therefore exact on
/// every CFG path from the operand's definition to each hidden read,
/// independent of block layout: a post-hoc linear stretch of the operand's
/// last segment misses reads that sit in a hole before it (LCCC-SQLITE-WPS:
/// sqlite `wherePathSolver` re-read `nLoop`'s U8 load for
/// `aLoop[nLoop-1]` in blocks laid out before the load's final IR use, the
/// segment fill homed a load dest in the same register there, and the SIB
/// access dereferenced a pointer as an index).
pub fn compute_live_intervals_with_hidden_reads(
    func: &IrFunction,
    hidden_reads: &FxHashMap<u32, Vec<u32>>,
) -> LivenessResult {
    compute_live_intervals_with_hidden_and_point_reads(func, hidden_reads, &FxHashMap::default())
}

/// [`compute_live_intervals_with_hidden_reads`] plus exact `(block_idx, inst_idx)`
/// hidden operand reads (used by gap-FMA fusion where multiply operands are
/// re-read at the partner Add/Sub instruction rather than at later consumers).
pub fn compute_live_intervals_with_hidden_and_point_reads(
    func: &IrFunction,
    hidden_reads: &FxHashMap<u32, Vec<u32>>,
    point_reads: &FxHashMap<(usize, usize), Vec<u32>>,
) -> LivenessResult {
    validate_program_point_capacity(func);
    let num_blocks = func.blocks.len();
    if num_blocks == 0 {
        return LivenessResult {
            intervals: Vec::new(),
            segments: Vec::new(),
            call_points: Vec::new(),
            sequence_call_points: Vec::new(),
            cold_call_points: Vec::new(),
            cold_call_results: Vec::new(),
            block_loop_depth: Vec::new(),
            loop_extents: Vec::new(),
            block_starts: Vec::new(),
            block_ends: Vec::new(),
            num_points: 0,
            gep_base_values: FxHashSet::default(),
            folded_read_points: FxHashMap::default(),
            id_to_dense: FxHashMap::default(),
            live_in: Vec::new(),
            live_out: Vec::new(),
        };
    }

    let (alloca_set, value_ids, id_to_dense) = collect_values_and_allocas(func);
    let num_values = value_ids.len();

    let mut ps = assign_program_points(func, num_blocks, num_values, &alloca_set, &id_to_dense);

    let mut folded_read_points: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    let gep_base_values = extend_gep_base_liveness(
        func,
        &alloca_set,
        &id_to_dense,
        &ps.copy_src,
        &mut ps.last_use_points,
        &mut ps.block_gen,
        &mut folded_read_points,
        &mut ps.touches,
    );

    // Folded accesses re-read the operand's own register at the consumer.
    // Do not infer that this read is redundant from the liveness of a Copy
    // source: phi-eliminated destinations can have several reaching sources,
    // and block-entry liveness says neither which source reached this path nor
    // whether that source still contains the copied value at the exact access.
    // Retaining the hidden read is a safe over-approximation; the indexed-GEP
    // collector separately omits single-definition Copy destinations only
    // where the allocator's coalescing contract proves the source home covers it.
    let successors = build_successor_lists(func, num_blocks, &ps.block_id_to_idx);
    let predecessors = invert_cfg(&successors, num_blocks);
    let (back_edges, postorder) = analyze_forward_cfg(&successors, num_blocks);
    let block_loop_depth = compute_loop_depth(&predecessors, &back_edges, num_blocks);

    extend_hidden_operand_reads(
        func,
        hidden_reads,
        &alloca_set,
        &id_to_dense,
        &ps.copy_src,
        &mut ps.last_use_points,
        &mut ps.block_gen,
        &mut folded_read_points,
        &mut ps.touches,
    );

    extend_hidden_point_reads(
        func,
        point_reads,
        &alloca_set,
        &id_to_dense,
        &ps.copy_src,
        &mut ps.last_use_points,
        &mut ps.block_gen,
        &mut folded_read_points,
        &mut ps.touches,
    );

    apply_f128_source_gen(
        func,
        &ps.f128_loads,
        &id_to_dense,
        &ps.block_start_points,
        &mut ps.last_use_points,
        &mut ps.block_gen,
        &mut ps.touches,
    );

    // Natural-loop extents in linearized program points. One entry per
    // distinct back-edge target; the latch end is the latest block end of
    // any back-edge source into that header (a shared header with several
    // latches is one loop to a register allocator).
    let mut loop_extents: Vec<(u32, u32)> = Vec::new();
    for &(tail, header) in &back_edges {
        if header >= num_blocks || tail >= num_blocks {
            continue;
        }
        let hs = ps.block_start_points[header];
        let te = ps.block_end_points[tail];
        match loop_extents.iter_mut().find(|e| e.0 == hs) {
            Some(e) => e.1 = e.1.max(te),
            None => loop_extents.push((hs, te)),
        }
    }
    loop_extents.sort_unstable();

    let (live_in, live_out) = run_backward_dataflow(
        num_blocks,
        num_values,
        &successors,
        &predecessors,
        &postorder,
        &ps.block_gen,
        &ps.block_kill,
    );

    // Raw def/use *before* fat live-through pull — segments need holes.
    let raw_def = ps.def_points.clone();
    let raw_last = ps.last_use_points.clone();

    extend_intervals_from_liveness(
        num_blocks,
        &live_in,
        &live_out,
        &ps.touches,
        &ps.block_start_points,
        &ps.block_end_points,
        &mut ps.def_points,
        &mut ps.last_use_points,
    );

    resync_f128_last_use(&ps.f128_loads, &id_to_dense, &mut ps.last_use_points);

    extend_intervals_across_setjmp(
        &ps.setjmp_points,
        ps.num_points,
        &ps.def_points,
        &mut ps.last_use_points,
    );

    let intervals = build_intervals(&value_ids, &ps.def_points, &ps.last_use_points);

    let mut segments = build_segments(
        num_blocks,
        &value_ids,
        &raw_def,
        &raw_last,
        &ps.touches,
        &live_in,
        &live_out,
        &ps.block_start_points,
        &ps.block_end_points,
    );
    extend_segments_across_setjmp(&ps.setjmp_points, ps.num_points, &mut segments);
    resync_f128_segments(&ps.f128_loads, &mut segments);

    if let Some(target) = debug_live_target().filter(|_| debug_live_func_matches(&func.name)) {
        if let Some(&dense) = id_to_dense.get(&target) {
            lccc::cli::stderr_line(format_args!(
                "[LIVE] fn={} v{} def={} last_use={}",
                func.name, target, ps.def_points[dense], ps.last_use_points[dense]
            ));
            for (bi, b) in func.blocks.iter().enumerate() {
                let li = live_in[bi].contains(dense);
                let lo = live_out[bi].contains(dense);
                if li || lo {
                    lccc::cli::stderr_line(format_args!(
                        "[LIVE]   block {} (label {}) live_in={} live_out={} pts=[{},{}]",
                        bi, b.label.0, li, lo, ps.block_start_points[bi], ps.block_end_points[bi]
                    ));
                }
            }
            let segs: Vec<(u32, u32)> = segments
                .iter()
                .filter(|iv| iv.value_id == target)
                .map(|iv| (iv.start, iv.end))
                .collect();
            lccc::cli::stderr_line(format_args!("[LIVE]   call_points={:?}", ps.call_points));
            lccc::cli::stderr_line(format_args!("[LIVE]   segments={segs:?}"));
        }
    }

    LivenessResult {
        intervals,
        segments,
        call_points: ps.call_points,
        sequence_call_points: ps.sequence_call_points,
        cold_call_points: ps.cold_call_points,
        cold_call_results: ps.cold_call_results,
        block_loop_depth,
        loop_extents,
        block_starts: ps.block_start_points,
        block_ends: ps.block_end_points,
        num_points: ps.num_points,
        gep_base_values,
        folded_read_points,
        id_to_dense,
        live_in,
        live_out,
    }
}

/// `CCC_DEBUG_LIVE_FUNC=<name>` restricts the `CCC_DEBUG_LIVE` dump to one
/// function (value ids are per-function, so a TU-wide dump is mostly noise).
fn debug_live_func_matches(name: &str) -> bool {
    static F: std::sync::LazyLock<Option<String>> =
        std::sync::LazyLock::new(|| std::env::var("CCC_DEBUG_LIVE_FUNC").ok());
    F.as_deref().is_none_or(|f| f == name)
}

fn debug_live_target() -> Option<u32> {
    static T: std::sync::LazyLock<Option<u32>> = std::sync::LazyLock::new(|| {
        std::env::var("CCC_DEBUG_LIVE")
            .ok()
            .and_then(|s| s.parse().ok())
    });
    *T
}

/// `CCC_DEBUG_LIVE_TRACE=1` (with `CCC_DEBUG_LIVE=<v>`): print each raw
/// def/use event that touches the traced value, as it is recorded.
fn debug_live_trace_enabled() -> bool {
    static T: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("CCC_DEBUG_LIVE_TRACE").is_some());
    *T
}

/// Single IR walk: alloca set + dense remap of every non-alloca value.
fn collect_values_and_allocas(
    func: &IrFunction,
) -> (FxHashSet<u32>, Vec<u32>, FxHashMap<u32, usize>) {
    let mut alloca_set: FxHashSet<u32> = FxHashSet::default();
    let mut value_ids: Vec<u32> = Vec::new();
    let mut seen: FxHashSet<u32> = FxHashSet::default();
    // The counter is only a capacity HINT. An upstream pass that minted a
    // high id without syncing (or genuine id exhaustion near u32::MAX)
    // makes it far exceed the actual value count; reserving that much
    // OOMs on a sparse function. Cap by real content: each instruction
    // contributes at most one def plus a handful of operand ids, and the
    // dense structures below are sized by actual values anyway.
    let content_hint = func
        .blocks
        .iter()
        .map(|b| b.instructions.len() * 4 + 8)
        .sum::<usize>();
    let hint = (func.next_value_id as usize).min(content_hint);
    value_ids.reserve(hint);
    seen.reserve(hint);

    let add = |id: u32, seen: &mut FxHashSet<u32>, value_ids: &mut Vec<u32>| {
        if seen.insert(id) {
            value_ids.push(id);
        }
    };

    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::Alloca { dest, .. } = inst {
                alloca_set.insert(dest.0);
            }
            if let Some(dest) = inst.dest() {
                add(dest.0, &mut seen, &mut value_ids);
            }
            for_each_operand_in_instruction(inst, |op| {
                if let Operand::Value(v) = op {
                    add(v.0, &mut seen, &mut value_ids);
                }
            });
            for_each_value_use_in_instruction(inst, |v| {
                add(v.0, &mut seen, &mut value_ids);
            });
        }
        for_each_operand_in_terminator(&block.terminator, |op| {
            if let Operand::Value(v) = op {
                add(v.0, &mut seen, &mut value_ids);
            }
        });
    }

    value_ids.retain(|id| !alloca_set.contains(id));

    let mut id_to_dense: FxHashMap<u32, usize> = FxHashMap::default();
    id_to_dense.reserve(value_ids.len());
    for (dense_idx, &vid) in value_ids.iter().enumerate() {
        id_to_dense.insert(vid, dense_idx);
    }

    (alloca_set, value_ids, id_to_dense)
}

/// Vector / 128-bit+ values whose intra-block `Copy` redefinitions
/// (`chacha20_core` XMM/YMM phi accumulators) benefit from splitting
/// `[pre_redef_last_use, first_redef)`. Scalar GPR accumulators must not split
/// intra-block across backedge `Copy` redefs: x86-64 2-address/LEA peephole
/// folds (`walk` loop) modify the accumulator's GPR home in place across that
/// window, so punching a GPR segment hole lets a temporary clobber the home.
fn collect_copy_redef_eligible_values(func: &IrFunction) -> FxHashSet<u32> {
    let mut eligible: FxHashSet<u32> = FxHashSet::default();
    let mut copy_adj: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                Instruction::Intrinsic {
                    dest: Some(d), op, ..
                } if op.produces_vector_value() || op.vector_result_width().is_some() => {
                    eligible.insert(d.0);
                }
                Instruction::Load { dest, ty, .. }
                | Instruction::Phi { dest, ty, .. }
                | Instruction::ParamRef { dest, ty, .. }
                | Instruction::Select { dest, ty, .. }
                | Instruction::BinOp { dest, ty, .. }
                | Instruction::UnaryOp { dest, ty, .. }
                | Instruction::AtomicRmw { dest, ty, .. }
                | Instruction::AtomicLoad { dest, ty, .. }
                | Instruction::VaArg {
                    dest,
                    result_ty: ty,
                    ..
                }
                | Instruction::AtomicCmpxchg {
                    dest,
                    ty,
                    returns_bool: false,
                    ..
                } if matches!(ty, IrType::I128 | IrType::U128) => {
                    eligible.insert(dest.0);
                }
                Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. }
                    if matches!(info.return_type, IrType::I128 | IrType::U128) =>
                {
                    if let Some(dest) = info.dest {
                        eligible.insert(dest.0);
                    }
                }
                Instruction::Cast { dest, to_ty, .. }
                    if matches!(to_ty, IrType::I128 | IrType::U128) =>
                {
                    eligible.insert(dest.0);
                }
                Instruction::Copy {
                    dest,
                    src: Operand::Const(IrConst::I128(_)),
                } => {
                    eligible.insert(dest.0);
                }
                Instruction::Copy {
                    dest,
                    src: Operand::Value(src),
                } if dest.0 != src.0 => {
                    copy_adj.entry(dest.0).or_default().push(src.0);
                    copy_adj.entry(src.0).or_default().push(dest.0);
                }
                _ => {}
            }
        }
    }
    if eligible.is_empty() || copy_adj.is_empty() {
        return eligible;
    }
    let mut queue: Vec<u32> = eligible.iter().copied().collect();
    let mut head = 0usize;
    while head < queue.len() {
        let cur = queue[head];
        head += 1;
        if let Some(neighbors) = copy_adj.get(&cur) {
            for &next in neighbors {
                if eligible.insert(next) {
                    queue.push(next);
                }
            }
        }
    }
    eligible
}

/// Phase 1: program points, gen/kill, def/use, call points, setjmp, copies, F128 loads.
fn assign_program_points(
    func: &IrFunction,
    num_blocks: usize,
    num_values: usize,
    alloca_set: &FxHashSet<u32>,
    id_to_dense: &FxHashMap<u32, usize>,
) -> ProgramPointState {
    let copy_redef_eligible = collect_copy_redef_eligible_values(func);
    let mut point: u32 = 0;
    let mut block_start_points: Vec<u32> = Vec::with_capacity(num_blocks);
    let mut block_end_points: Vec<u32> = Vec::with_capacity(num_blocks);
    let mut def_points: Vec<u32> = vec![u32::MAX; num_values];
    let mut last_use_points: Vec<u32> = vec![u32::MAX; num_values];
    let mut block_gen: Vec<BitSet> = Vec::with_capacity(num_blocks);
    let mut block_kill: Vec<BitSet> = Vec::with_capacity(num_blocks);
    let mut block_id_to_idx: FxHashMap<u32, usize> = FxHashMap::default();
    block_id_to_idx.reserve(num_blocks);
    let mut setjmp_points: Vec<u32> = Vec::new();
    let mut f128_loads: Vec<(u32, u32)> = Vec::new();
    let mut copy_src: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    let mut call_points: Vec<u32> = Vec::new();
    let mut sequence_call_points: Vec<u32> = Vec::new();
    let mut cold_call_points: Vec<u32> = Vec::new();
    let mut cold_call_results: Vec<Option<u32>> = Vec::new();
    let mut touches = BlockTouches::new(num_values);

    let return_tail_exempt = return_tail_calls_exempt();
    for (block_idx, block) in func.blocks.iter().enumerate() {
        block_id_to_idx.insert(block.label.0, block_idx);
        block_start_points.push(point);
        let mut gen_set = BitSet::new(num_values);
        let mut kill = BitSet::new(num_values);
        let tail_call = if return_tail_exempt {
            return_tail_call_index(block)
        } else {
            None
        };

        for (inst_idx, inst) in block.instructions.iter().enumerate() {
            if is_returns_twice_call(inst) || matches!(inst, Instruction::NonlocalGotoSave { .. }) {
                setjmp_points.push(point);
            }
            if instruction_is_call_point(inst) && tail_call != Some(inst_idx) {
                call_points.push(point);
                if matches!(inst, Instruction::GlobalAddr { .. }) {
                    sequence_call_points.push(point);
                }
                if let Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } =
                    inst
                {
                    if info.cold {
                        cold_call_points.push(point);
                        cold_call_results.push(info.dest.map(|d| d.0));
                    }
                }
            }
            if let Instruction::Copy {
                dest,
                src: Operand::Value(src),
            } = inst
            {
                let srcs = copy_src.entry(dest.0).or_default();
                if !srcs.contains(&src.0) {
                    srcs.push(src.0);
                }
            }
            if let Instruction::Load { dest, ptr, ty, .. } = inst {
                if *ty == IrType::F128 && !alloca_set.contains(&ptr.0) {
                    f128_loads.push((ptr.0, dest.0));
                }
            }

            if let Some(t) = debug_live_target()
                .filter(|_| debug_live_trace_enabled() && debug_live_func_matches(&func.name))
            {
                let mut hit = false;
                for_each_operand_in_instruction(inst, |op| {
                    if let Operand::Value(v) = op {
                        hit |= v.0 == t;
                    }
                });
                for_each_value_use_in_instruction(inst, |v| hit |= v.0 == t);
                if hit || inst.dest().is_some_and(|d| d.0 == t) {
                    lccc::cli::stderr_line(format_args!(
                        "[LIVE-TRACE] pt={} block={} {:?}",
                        point, block_idx, inst
                    ));
                }
            }
            record_instruction_uses_dense(
                inst,
                point,
                block_idx,
                alloca_set,
                id_to_dense,
                &mut last_use_points,
                &mut touches,
            );

            // Kill *promoted* InlineAsm outputs (first def here) before gen
            // so they are not upward-exposed. Outputs already defined
            // (pointers passed through for `"=a"(*ptr)`) are uses of the
            // pointer, not defs — killing them truncated the pointer and
            // let the slot packer reuse it mid-loop.
            if let Instruction::InlineAsm { outputs, .. } = inst {
                for (_, out_val, _) in outputs {
                    if !alloca_set.contains(&out_val.0) {
                        if let Some(&dense) = id_to_dense.get(&out_val.0) {
                            if def_points[dense] == u32::MAX {
                                def_points[dense] = point;
                                kill.insert(dense);
                                touches.add(dense, block_idx, point, true);
                            }
                        }
                    }
                }
            }

            // A phi reads each incoming value on its predecessor edge, not
            // at the top of its own block: making the operands upward
            // exposed here put a loop's back-edge value (defined later, in
            // the latch) live-in at the header and so live-out of every
            // predecessor, back to the function entry -- and its preheader
            // value live across the whole loop.  The edge uses are added at
            // the predecessors' ends below.  The phi-point use itself stays
            // recorded (`record_instruction_uses_dense` above), so the
            // intervals still cover the phi position, where phi elimination
            // may place an edge's copy (`target_copies`).
            if !matches!(inst, Instruction::Phi { .. }) {
                collect_instruction_gen_dense(inst, alloca_set, id_to_dense, &kill, &mut gen_set);
            }

            if let Some(dest) = inst.dest() {
                if !alloca_set.contains(&dest.0) {
                    if let Some(&dense) = id_to_dense.get(&dest.0) {
                        let was_defined = def_points[dense] != u32::MAX;
                        if !was_defined {
                            def_points[dense] = point;
                        }
                        kill.insert(dense);
                        if was_defined
                            && matches!(inst, Instruction::Copy { .. })
                            && copy_redef_eligible.contains(&dest.0)
                        {
                            touches.add_copy_redef(dense, block_idx, point);
                        } else {
                            touches.add(dense, block_idx, point, true);
                        }
                    }
                }
            }

            point = point.saturating_add(1);
        }

        record_terminator_uses_dense(
            &block.terminator,
            point,
            block_idx,
            alloca_set,
            id_to_dense,
            &mut last_use_points,
            &mut touches,
        );
        collect_terminator_gen_dense(
            &block.terminator,
            alloca_set,
            id_to_dense,
            &kill,
            &mut gen_set,
        );
        block_end_points.push(point);
        point = point.saturating_add(1);

        block_gen.push(gen_set);
        block_kill.push(kill);
    }

    // Phi incoming: after phi elim each `(V, pred)` becomes a Copy at the
    // *end* of `pred`. V must be live there. On a back-edge `pred` is later
    // in layout than the Phi, so the Phi's own use point is *earlier* and
    // does not cover the Copy — sqlite3RunParser `n`/r13.
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::Phi { incoming, .. } = inst {
                for (op, pred_label) in incoming {
                    if let Operand::Value(v) = op {
                        if alloca_set.contains(&v.0) {
                            continue;
                        }
                        if let Some(&dense) = id_to_dense.get(&v.0) {
                            if let Some(&pred_idx) = block_id_to_idx.get(&pred_label.0) {
                                let pred_end = block_end_points[pred_idx];
                                let entry = &mut last_use_points[dense];
                                if *entry == u32::MAX || pred_end > *entry {
                                    *entry = pred_end;
                                }
                                // Upward exposed in `pred` only when `pred`
                                // does not define V; a latch computing V
                                // reads it after its own def, and the touch
                                // at `pred_end` already extends V's segment
                                // there to the block end.
                                if !block_kill[pred_idx].contains(dense) {
                                    block_gen[pred_idx].insert(dense);
                                }
                                touches.add(dense, pred_idx, pred_end, false);
                            }
                        }
                    }
                }
            }
        }
    }

    ProgramPointState {
        block_start_points,
        block_end_points,
        def_points,
        last_use_points,
        block_gen,
        block_kill,
        block_id_to_idx,
        setjmp_points,
        f128_loads,
        copy_src,
        call_points,
        sequence_call_points,
        cold_call_points,
        cold_call_results,
        num_points: point,
        touches,
    }
}

/// Whether return-tail calls leave the call points (`return_tail_call_index`):
/// AArch64 and RISC-V, whose sibling calls and allocators were measured with
/// it.  x86 keeps its established spanning model.
fn return_tail_calls_exempt() -> bool {
    const EM_AARCH64: u16 = 183;
    const EM_RISCV: u16 = 243;
    matches!(
        crate::common::types::target_elf_machine(),
        EM_AARCH64 | EM_RISCV
    )
}

/// The index of a call that ends `block` and is followed only by a `Return`
/// of nothing, of a constant or of the call's own result.  No value is live
/// across such a call on any path -- control leaves the function right after
/// it, reading at most the result the call defines -- so it is not a point a
/// live range can span: a value whose interval merely contains it (live in a
/// later-laid-out block of another path, `cond_tail`'s `b`) needs no
/// callee-saved home for it.  Exact whether or not the call becomes a
/// sibling call.  A returns-twice callee is excluded: its second return
/// re-enters with this frame's values.
fn return_tail_call_index(block: &crate::ir::reexports::BasicBlock) -> Option<usize> {
    let idx = block.instructions.len().checked_sub(1)?;
    let last = &block.instructions[idx];
    if is_returns_twice_call(last) {
        return None;
    }
    let dest = match last {
        Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } => info.dest,
        _ => return None,
    };
    match &block.terminator {
        Terminator::Return(None) | Terminator::Return(Some(Operand::Const(_))) => Some(idx),
        Terminator::Return(Some(Operand::Value(v))) if Some(*v) == dest => Some(idx),
        _ => None,
    }
}

/// Instructions that clobber the caller-saved set at the assembly level.
pub(crate) fn instruction_is_call_point(inst: &Instruction) -> bool {
    let is_32bit = crate::common::types::target_is_32bit();
    match inst {
        Instruction::Call { .. } | Instruction::CallIndirect { .. } => true,
        // `__builtin_apply` performs a real `call *%r11` and stages its
        // operands through %r10/%r11; `__builtin_setjmp` stages its buffer
        // through %r11. Both are lowered entirely outside the IR call model,
        // so they destroy caller-saved registers the scan cannot see: they
        // are call points (the keep-set and the allocator's call-clobber
        // model must both treat them as such, or values homed across them
        // are silently clobbered).
        Instruction::Intrinsic { op, .. }
            if matches!(
                op,
                crate::ir::intrinsics::IntrinsicOp::DoBuiltinApply
                    | crate::ir::intrinsics::IntrinsicOp::BuiltinSetjmp
            ) =>
        {
            true
        }
        // A dynamic-model TLS address that the backend emits as a real call
        // (`common::tls::set_call_sequence_symbols`).
        Instruction::GlobalAddr { name, .. } => crate::common::tls::address_is_call_sequence(name),
        Instruction::InlineAsm {
            template,
            outputs,
            inputs,
            clobbers,
            operand_types,
            goto_labels,
            input_symbols,
            ..
        } => {
            // x86-64: an asm that stages at most two operands, in registers
            // of the emitter's own choice, uses %rcx and %rdx for them (and
            // %rax in between) -- the function's scratch, which holds no
            // value across any instruction.  See
            // [`x86_64_asm_stages_in_fixed_scratch`].
            if x86_64_asm_stages_in_fixed_scratch(
                outputs,
                inputs,
                clobbers,
                operand_types,
                input_symbols,
            )
            .is_some()
            {
                return false;
            }
            // `asm volatile("" ::: "memory")` is a compiler barrier, not a
            // register clobber. A GP/XMM clobber list without operands
            // (`syscall ::: rcx,r11`) *is* a call point.
            //
            // The template, not the operand list, decides whether anything
            // can be clobbered: an empty template assembles to zero
            // instructions, so no register is destroyed no matter what the
            // operands say. `asm volatile("" : "+m"(x))` — the barrier form
            // that carries a read-write memory operand — used to look like
            // an operand-carrying asm and was therefore treated as a call
            // point, which forced every value live across it into a
            // callee-saved home or a stack slot and paid a store/reload pair
            // per iteration (zlib_ng_slide_hash `ref_slide_chain`: 2 extra
            // memory operations in a 25M-iteration loop). The memory effect
            // is unchanged: a `"memory"` clobber still orders the accesses at
            // the IR level (`may_write_memory`, LICM's barrier model); only
            // the register accounting is corrected.
            //
            // An empty template still stages REGISTER operands (`"+d"(y)`
            // loads %rdx, a tie delivers its value), so only the operand
            // classes the emitter provably skips qualify: the shared
            // `inline_asm_is_register_inert` contract.
            let inert = crate::backend::inline_asm::inline_asm_is_register_inert(
                template,
                outputs
                    .iter()
                    .map(|(c, ..)| c.as_str())
                    .chain(inputs.iter().map(|(c, ..)| c.as_str())),
                !goto_labels.is_empty(),
            );
            // An immediate input is text: the emitter prints the constant or
            // the symbol into the template and stages no register for it
            // (`AsmOperandKind::Immediate`), so it destroys none.  It is the
            // only operand the kernel's static keys have --
            // `asm goto("1: nop5 ... .quad %c0 + %c1 - ." : : "i"(key),
            // "i"(branch) : : l_yes)` -- and counted as a register operand it
            // made every `if (static_branch_unlikely(&key))` a call: whatever
            // was live across the test moved into a callee-saved register or
            // onto the stack for five bytes of `nop`.
            //
            // "Immediate" is read off the operand as well as the constraint:
            // a value that has neither folded to a constant nor been given
            // its symbol is no immediate yet, whatever the constraint says.
            let stages_a_register =
                |(i, (constraint, operand, _)): (usize, &(String, Operand, Option<String>))| {
                    !(crate::backend::inline_asm::constraint_is_immediate_only(constraint)
                        && (matches!(operand, Operand::Const(_))
                            || input_symbols.get(i).is_some_and(Option::is_some)))
                };
            !inert
                && (!outputs.is_empty()
                    || inputs.iter().enumerate().any(stages_a_register)
                    || clobbers.iter().any(|c| clobber_is_allocatable_reg(c)))
        }
        Instruction::Memcpy { .. }
        | Instruction::VaArg { .. }
        | Instruction::VaStart { .. }
        | Instruction::VaCopy { .. }
        | Instruction::VaArgStruct { .. } => true,
        // Writing a trampoline stages the buffer address, the static chain
        // and the target in argument registers on every backend (x86-64:
        // %rdi/%rsi/%rcx; AArch64: x0-x3; RISC-V: t0/t1/t3/t4; i386: the
        // emitter's scratch set), exactly like the inline `Memcpy`
        // expansion. Without the call point a value living across the
        // initialisation may be homed in one of them: in
        // gcc.c-torture/execute/nestfunc-3.c, `long nested_1(long a, long b)
        // { return use(nested_0, b, a) + sum; }` kept `b` in its incoming
        // %rsi, the trampoline for `nested_0` overwrote %rsi with the static
        // chain, and `use` received a stack address instead of `b` at -O1
        // and above. Trampolines are rare (an address-taken nested
        // function), so the conservative homes cost nothing measurable.
        Instruction::InitTrampoline { .. } => true,
        Instruction::BinOp { op, ty, .. }
            if matches!(
                op,
                IrBinOp::SDiv | IrBinOp::UDiv | IrBinOp::SRem | IrBinOp::URem
            ) && (matches!(ty, IrType::I128 | IrType::U128)
                || (is_32bit && matches!(ty, IrType::I64 | IrType::U64))) =>
        {
            true
        }
        Instruction::BinOp { ty, .. } if *ty == IrType::F128 => true,
        Instruction::UnaryOp { ty, .. } if *ty == IrType::F128 => true,
        Instruction::Cmp { ty, .. } if *ty == IrType::F128 => true,
        // 16-byte atomics are not single instructions. On x86-64 the store,
        // the load and every RMW lower to a `__atomic_*_16` libatomic call;
        // only the compare-exchange has an inline `cmpxchg16b` form, and even
        // that needs -mcx16. A libatomic call destroys every caller-saved
        // register, so the atomic must be a call point for exactly the reason
        // the i128 division and F128 helpers above are.
        //
        // Omitting it is a live miscompile, not a theoretical one. With the
        // call missing from `call_points`, `collect_call_spanning_owners`
        // finds nothing spanning it, and every caller-saved wave is then free
        // to home a value that lives across the atomic in a register the call
        // clobbers. gaddrcse supplies exactly such a value by merging the two
        // materialisations of one global's address into a single live range
        // that reaches past the atomic, and the 16-byte load on the far side
        // is emitted as `movdqu (%r11),%xmm0` with no instruction in the
        // function ever writing %r11 -- it dereferences whatever the PLT stub
        // left behind. Left unmerged the operand stays RIP-relative, needs no
        // register, and is correct, which is why this only shows at -O2.
        //
        // Restricted to 128-bit: every narrower atomic is inline on the
        // supported targets (`lock cmpxchg8b` on i386, plain `lock` forms on
        // x86-64), so those are not calls and must not pay for a call point.
        Instruction::AtomicRmw { ty, .. }
        | Instruction::AtomicInc { ty, .. }
        | Instruction::AtomicCmpxchg { ty, .. }
        | Instruction::AtomicLoad { ty, .. }
        | Instruction::AtomicStore { ty, .. } => matches!(ty, IrType::I128 | IrType::U128),
        Instruction::Cast { from_ty, to_ty, .. } => {
            let i128_fp = (matches!(from_ty, IrType::I128 | IrType::U128) && to_ty.is_float())
                || (from_ty.is_float() && matches!(to_ty, IrType::I128 | IrType::U128));
            let f128 = *from_ty == IrType::F128 || *to_ty == IrType::F128;
            // i686: I64 ↔ FP is `__floatdidf` / `__fixdfdi`.
            let i64_fp_32 = is_32bit
                && ((matches!(from_ty, IrType::I64 | IrType::U64) && to_ty.is_float())
                    || (from_ty.is_float() && matches!(to_ty, IrType::I64 | IrType::U64)));
            i128_fp || f128 || i64_fp_32
        }
        _ => false,
    }
}

/// Most scratch registers an inline asm may be given before one of them is a
/// register the allocator hands out: the x86-64 emitter takes them in the
/// order `%rcx`, `%rdx`, `%rsi`, ... (`X86_GP_SCRATCH`; `%rax`, `%rcx`, `%rdx`
/// for an operand printed through `%h`).
const X86_64_ASM_FIXED_SCRATCH_OPERANDS: usize = 2;

/// x86-64: `Some(n)` when the registers this asm statement is given are the
/// first `n <= 2` of the emitter's scratch order -- `%rcx`, then `%rdx` -- and
/// nothing else of the machine state is written that the statement does not
/// name itself.  `None` when that cannot be told from the statement.
///
/// GCC's contract for extended asm is that it changes its outputs and its
/// clobbers and nothing else.  LCCC adds registers of its own: an operand is
/// staged in a scratch register (an input is copied there, an output written
/// back from there, the address of an `m` operand held there), and since the
/// allocator did not know which, every operand-carrying asm was a call point:
/// whatever lived across `this_cpu_inc()`, `atomic_inc()` or `test_bit()`
/// needed a callee-saved register or a stack slot.  Kernel code is made of
/// those.
///
/// The first two scratch registers are no homes, though.  `%rax` and `%rcx`
/// never hold a value across an instruction, and `%rdx` only across
/// instructions [`crate::backend::regalloc::x86_inst_fixed_scratch`] clears --
/// which reports `%rdx` for a statement that takes two.  So an asm that
/// stages at most two operands destroys nothing the allocator owns.
///
/// Everything that could move the emitter off that order answers `None`:
///
/// * a clobber that names a register (it is skipped in the scratch order, so
///   the next choice may be `%rsi`), and an operand bound to a register by a
///   single-register constraint (`a`, `D`) or a register variable (lowered
///   to the constraint `{r8}`);
/// * an operand that is not a general register, memory or immediate one (`x`,
///   `t`, `k`: other register files, some of them allocatable), or whose type
///   needs a pair or the SSE file (128-bit integers, floating point);
/// * three or more operands that may each take a register.  Counted without
///   knowing where the values live: every output, and every input that is
///   neither the read half of a `+` output, nor tied to an output, nor
///   printed (a symbol, or a constant behind an immediate-only constraint).
///
/// Other targets answer `None`: their scratch orders begin with registers
/// their allocators use.
pub(crate) fn x86_64_asm_stages_in_fixed_scratch(
    outputs: &[(String, Value, Option<String>)],
    inputs: &[(String, Operand, Option<String>)],
    clobbers: &[String],
    operand_types: &[IrType],
    input_symbols: &[Option<String>],
) -> Option<usize> {
    if crate::common::types::target_elf_machine() != crate::backend::elf::EM_X86_64 {
        return None;
    }
    if clobbers.iter().any(|c| clobber_is_allocatable_reg(c)) {
        return None;
    }
    let scalar = |ty: &IrType| {
        matches!(
            ty,
            IrType::I8
                | IrType::U8
                | IrType::I16
                | IrType::U16
                | IrType::I32
                | IrType::U32
                | IrType::I64
                | IrType::U64
                | IrType::Ptr
        )
    };
    if !operand_types.iter().all(scalar) {
        return None;
    }
    let named = |i: usize| input_symbols.get(i).is_some_and(Option::is_some);
    let memory_only = |constraint: &str| {
        let class = constraint.trim_start_matches(['=', '+', '&', '%']);
        !class.is_empty() && class.chars().all(|c| matches!(c, 'm' | 'o' | 'V'))
    };
    let mut staged = 0usize;
    // The read half of the k-th `+` output is input k (lowering puts them
    // first, the emitter pairs them by that position) and shares the output's
    // operand: one register for both, or none when the operand is a symbol
    // the emitter addresses as `sym(%rip)`.
    let mut read_halves = 0usize;
    for (constraint, _, _) in outputs {
        if !asm_constraint_is_generic(constraint) {
            return None;
        }
        let by_name = if constraint.contains('+') {
            read_halves += 1;
            memory_only(constraint) && named(read_halves - 1)
        } else {
            false
        };
        if !by_name {
            staged += 1;
        }
    }
    for (i, (constraint, operand, _)) in inputs.iter().enumerate() {
        if !asm_constraint_is_generic(constraint) {
            return None;
        }
        if i < read_halves {
            continue;
        }
        let tied = constraint
            .trim_start_matches(['%', '&'])
            .starts_with(|c: char| c.is_ascii_digit());
        // A symbol is printed into the template whatever the constraint (as
        // `sym(%rip)` for a memory operand, as the name otherwise), and so is
        // a constant behind an immediate-only constraint.
        let printed = named(i)
            || (crate::backend::inline_asm::constraint_is_immediate_only(constraint)
                && matches!(operand, Operand::Const(_)));
        if !tied && !printed {
            staged += 1;
        }
    }
    (staged <= X86_64_ASM_FIXED_SCRATCH_OPERANDS).then_some(staged)
}

/// Whether an asm constraint lets the emitter choose the register: general
/// registers (`r`, `q`, `Q`, `R`, `l`), memory (`m`, `o`, `V`, `p`), either
/// (`g`), immediates, ties, a condition-code output, and the modifiers.  A
/// letter outside that set
/// names one register, another register file or a class this model has not
/// been taught -- all of them a reason to keep the statement a call point.
fn asm_constraint_is_generic(constraint: &str) -> bool {
    // `=@cc<cond>`: the flags, read into the operand's scratch register by a
    // `setcc` behind the template (or straight into the value's stack home).
    let class = constraint.trim_start_matches(['=', '+', '&', '%']);
    if let Some(cond) = class.strip_prefix("@cc") {
        return !cond.is_empty() && cond.bytes().all(|b| b.is_ascii_lowercase());
    }
    // `"k"`/`"Yk"`: the AVX-512 mask file. Its registers are handed out by
    // the emitter from a pool the register allocator never homes a value in,
    // and a mask operand costs no general register, so a statement made of
    // them is staged in the fixed scratch exactly like one made of `"r"`s.
    // Leaving `k` out made every mask statement a call point, which forced
    // each of its operands through memory.
    if crate::backend::inline_asm::x86_mask_constraint(class) {
        return true;
    }
    // A `#` starts a comment GCC skips for register preferencing; the
    // letters behind it still select alternatives, so they count.
    !constraint.is_empty()
        && constraint.chars().all(|c| {
            matches!(
                c,
                '=' | '+'
                    | '&'
                    | '%'
                    | ','
                    | '?'
                    | '!'
                    | '*'
                    | '#'
                    | 'r'
                    | 'q'
                    | 'Q'
                    | 'R'
                    | 'l'
                    | 'm'
                    | 'o'
                    | 'V'
                    | 'p'
                    | 'g'
                    | 'i'
                    | 'n'
                    | 'e'
                    | 'Z'
                    | 'I'
                    | 'J'
                    | 'K'
                    | 'L'
                    | 'M'
                    | 'N'
                    | 'O'
                    | 's'
            ) || c.is_ascii_digit()
        })
}

/// True if an asm clobber names an allocatable register (GPR / XMM / …),
/// as opposed to a token like `"memory"` / `"cc"`.
fn clobber_is_allocatable_reg(c: &str) -> bool {
    let c = c.trim().trim_start_matches('%');
    if c.is_empty() {
        return false;
    }
    let eq_ignore_ascii = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    !eq_ignore_ascii(c, "memory")
        && !eq_ignore_ascii(c, "cc")
        && !eq_ignore_ascii(c, "flags")
        && !eq_ignore_ascii(c, "fpsr")
        && !eq_ignore_ascii(c, "dirflag")
        && !eq_ignore_ascii(c, "uninitialized")
}

// ── GEP-fold implicit uses ───────────────────────────────────────────────────

enum GepOffset {
    Const(i64),
    Index(u32),
}

/// Hard bound on the number of address links one folded access may walk up
/// (`GEP(GEP(GEP(p,+a),+b),+c)` ...). The backend composes const chains into a
/// single `disp(%base)` and can carry at most one variable index, so real
/// chains are short; the bound only exists to keep the walk finite if the IR
/// ever contains a cycle.
const MAX_GEP_CHAIN_LINKS: usize = 64;

/// Keep GEP/Add bases (and variable indices) live at the Load/Store that
/// folds them into an addressing mode. Mirrors `build_gep_fold_map`.
fn extend_gep_base_liveness(
    func: &IrFunction,
    alloca_set: &FxHashSet<u32>,
    id_to_dense: &FxHashMap<u32, usize>,
    copy_src: &FxHashMap<u32, Vec<u32>>,
    last_use_points: &mut [u32],
    block_gen: &mut [BitSet],
    folded_read_points: &mut FxHashMap<u32, Vec<u32>>,
    touches: &mut BlockTouches,
) -> FxHashSet<u32> {
    let mut gep_info: FxHashMap<u32, (u32, GepOffset)> = FxHashMap::default();

    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                Instruction::GetElementPtr {
                    dest,
                    base,
                    offset: Operand::Const(c),
                    ..
                } => {
                    if alloca_set.contains(&base.0) {
                        continue;
                    }
                    let offset_val = match c {
                        IrConst::I64(n) => *n,
                        IrConst::I32(n) => *n as i64,
                        IrConst::I16(n) => *n as i64,
                        IrConst::I8(n) => *n as i64,
                        _ => continue,
                    };
                    if offset_val >= i32::MIN as i64 && offset_val <= i32::MAX as i64 {
                        gep_info.insert(dest.0, (base.0, GepOffset::Const(offset_val)));
                    }
                }
                Instruction::GetElementPtr {
                    dest,
                    base,
                    offset: Operand::Value(off),
                    ..
                } => {
                    if alloca_set.contains(&base.0) {
                        continue;
                    }
                    gep_info.insert(dest.0, (base.0, GepOffset::Index(off.0)));
                }
                Instruction::BinOp {
                    dest,
                    op: IrBinOp::Add,
                    lhs: Operand::Value(base),
                    rhs: Operand::Const(c),
                    ty,
                }
                | Instruction::BinOp {
                    dest,
                    op: IrBinOp::Add,
                    lhs: Operand::Const(c),
                    rhs: Operand::Value(base),
                    ty,
                } if !ty.is_float() && !ty.is_long_double() => {
                    if alloca_set.contains(&base.0) {
                        continue;
                    }
                    if let Some(offset) = c.to_i64() {
                        let offset = if offset >= i32::MIN as i64 && offset <= i32::MAX as i64 {
                            Some(offset)
                        } else if offset > i32::MAX as i64 && offset <= u32::MAX as i64 {
                            Some(offset as i32 as i64)
                        } else {
                            None
                        };
                        if let Some(offset) = offset {
                            gep_info.insert(dest.0, (base.0, GepOffset::Const(offset)));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if gep_info.is_empty() {
        return FxHashSet::default();
    }

    // ── Which GEP dests can the backend actually absorb? ───────────────────
    //
    // A GEP dest is foldable only if the backend can absorb it into the
    // addressing mode of *every* consumer. Two use kinds are absorbable:
    //
    //   1. the `ptr` of a foldable (non-i128) Load/Store — the access reads
    //      `disp(%base)` (or `disp(%base,%idx,scale)`) directly;
    //   2. the `base` / variable `offset` of ANOTHER foldable GEP — a const
    //      chain `GEP(GEP(p, +32), +16)` is composed by the backend into the
    //      single displacement `48(%p)` (`compose_const_gep_folds`), so the
    //      register the access reads is the ROOT `p`, not the intermediate.
    //
    // Anything else (call argument, stored value, Cmp operand, terminator
    // operand, i128 access, ...) materialises the address and is a hard
    // non-fold use.  Kind (2) is only absorbable while its consumer stays
    // foldable, so foldability is a fixed point over the address-link graph.
    //
    // The pre-session-30 code treated kind (2) as non-foldable and extended
    // only the IMMEDIATE base of a folded access.  For a chain of depth >= 2
    // that left the root's last use at the first GEP — before an inlined
    // callee body that (legally, per IR liveness) recycled the root's
    // register while the folded accesses still read it: sqlite3.50
    // `sqlite3FindIndex` inlines `sqlite3HashFind`/`findElementWithHash`, the
    // `strHash` loop takes the register holding `pSchema`, and
    // `pSchema->idxHash.ht` then dereferences the key pointer (SIGSEGV at
    // -O1; -O2 hides it because the allocation differs).
    let mut hard_bad: FxHashSet<u32> = FxHashSet::default();
    // address-link value -> GEP dests that consume it as `base`/`offset`.
    let mut link_users: FxHashMap<u32, Vec<u32>> = FxHashMap::default();

    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                Instruction::Load { ptr, ty, .. } => {
                    if matches!(ty, IrType::I128 | IrType::U128) && gep_info.contains_key(&ptr.0) {
                        hard_bad.insert(ptr.0);
                    }
                }
                Instruction::Store { val, ptr, ty, .. } => {
                    if let Operand::Value(v) = val {
                        if gep_info.contains_key(&v.0) {
                            hard_bad.insert(v.0);
                        }
                    }
                    if matches!(ty, IrType::I128 | IrType::U128) && gep_info.contains_key(&ptr.0) {
                        hard_bad.insert(ptr.0);
                    }
                }
                Instruction::GetElementPtr {
                    dest, base, offset, ..
                } => {
                    if gep_info.contains_key(&base.0) {
                        link_users.entry(base.0).or_default().push(dest.0);
                    }
                    if let Operand::Value(off) = offset {
                        if gep_info.contains_key(&off.0) {
                            link_users.entry(off.0).or_default().push(dest.0);
                        }
                    }
                }
                _ => {
                    for_each_operand_in_instruction(inst, |op| {
                        if let Operand::Value(v) = op {
                            if gep_info.contains_key(&v.0) {
                                hard_bad.insert(v.0);
                            }
                        }
                    });
                    for_each_value_use_in_instruction(inst, |v| {
                        if gep_info.contains_key(&v.0) {
                            hard_bad.insert(v.0);
                        }
                    });
                }
            }
        }
        for_each_operand_in_terminator(&block.terminator, |op| {
            if let Operand::Value(v) = op {
                if gep_info.contains_key(&v.0) {
                    hard_bad.insert(v.0);
                }
            }
        });
    }

    // Foldability fixed point. Dropping a dest re-exposes the bases it
    // consumed as ordinary (non-fold) uses, so iterate until stable.
    let mut foldable: FxHashSet<u32> = gep_info.keys().copied().collect();
    loop {
        let mut dropped: Vec<u32> = Vec::new();
        for &d in &foldable {
            let materialised = hard_bad.contains(&d)
                || link_users
                    .get(&d)
                    .is_some_and(|users| users.iter().any(|u| !foldable.contains(u)));
            if materialised {
                dropped.push(d);
            }
        }
        if dropped.is_empty() {
            break;
        }
        for d in dropped {
            foldable.remove(&d);
        }
    }
    gep_info.retain(|dest, _| foldable.contains(dest));
    if gep_info.is_empty() {
        return FxHashSet::default();
    }

    // Collect the folded base/index values: every folded Load/Store reads them
    // at its own program point, so their effective use count is far higher
    // than the raw operand walk records. The allocator uses this set to rank
    // them fairly (otherwise a hot-loop base with one recorded use loses its
    // register and every folded access reloads it).
    let mut folded_bases: FxHashSet<u32> = FxHashSet::default();
    // Debug A/B: `CCC_GEP_CHAIN_LIVENESS_DEPTH=1` restores the pre-session-30
    // immediate-base-only extension.
    let max_links: usize = match std::env::var("CCC_GEP_CHAIN_LIVENESS_DEPTH").ok() {
        Some(v) => v.parse().unwrap_or(MAX_GEP_CHAIN_LINKS),
        None => MAX_GEP_CHAIN_LINKS,
    };

    let mut block_point: u32 = 0;
    for (bi, block) in func.blocks.iter().enumerate() {
        for inst in &block.instructions {
            let ptr_id = match inst {
                Instruction::Load { ptr, .. } | Instruction::Store { ptr, .. } => Some(ptr.0),
                _ => None,
            };
            if let Some(ptr_id) = ptr_id {
                if gep_info.contains_key(&ptr_id) {
                    // Walk the WHOLE composed chain: `GEP(GEP(p,+32),+16)` is
                    // emitted as `48(%p)`, so `p` — not only the immediate
                    // base — is read at this access. Stop before a link the
                    // backend cannot fold into one addressing mode (a second
                    // variable index, or a displacement that leaves the i32
                    // disp range): that link is materialised into its own
                    // register, whose def/use the raw walk already records.
                    let mut cur = ptr_id;
                    let mut disp: i64 = 0;
                    let mut indices: usize = 0;
                    let mut hops: usize = 0;
                    while hops < max_links {
                        let Some(&(base_id, ref offset)) = gep_info.get(&cur) else {
                            break;
                        };
                        if let GepOffset::Index(idx_id) = *offset {
                            if indices > 0 {
                                break;
                            }
                            indices += 1;
                            // The same precise read contract as the RA's
                            // hidden-read walk: the folded access re-reads
                            // the INDEX's own register, not its Copy-chain
                            // sources' (a phi-elim pred's register is read
                            // by its Copy, which the raw walk records).
                            // The conservative chain walk stays behind
                            // CCC_HIDDEN_READ_COPY_CHAIN=1.
                            extend_use_following_copies(
                                idx_id,
                                block_point,
                                bi,
                                alloca_set,
                                id_to_dense,
                                copy_src,
                                hidden_read_copy_chain_enabled(),
                                last_use_points,
                                block_gen,
                                folded_read_points,
                                touches,
                            );
                            folded_bases.insert(idx_id);
                        } else if let GepOffset::Const(off) = *offset {
                            match disp.checked_add(off) {
                                Some(d) if (i32::MIN as i64..=i32::MAX as i64).contains(&d) => {
                                    disp = d;
                                }
                                _ => break,
                            }
                        }
                        extend_use_following_copies(
                            base_id,
                            block_point,
                            bi,
                            alloca_set,
                            id_to_dense,
                            copy_src,
                            // Precise read contract for GEP bases as well as
                            // operand/index sites: the folded access re-reads
                            // `base_id`'s own register, while its Copy-chain
                            // sources (preheader ParamRefs, latch loads) are
                            // read at their respective Copy instructions.
                            // Following the Copy chain here pinned preheader
                            // ParamRefs and latch loads through the entire loop
                            // (e.g. linux_list_sort's merge_and_count: v8/v10
                            // and v43/v49 spanned [0..35], costing 3 callee-saved
                            // pushes and blocking in-place pointer updates).
                            hidden_read_copy_chain_enabled(),
                            last_use_points,
                            block_gen,
                            folded_read_points,
                            touches,
                        );
                        folded_bases.insert(base_id);
                        hops += 1;
                        if gep_info.contains_key(&base_id) {
                            cur = base_id;
                        } else {
                            break;
                        }
                    }
                }
            }
            block_point = block_point.saturating_add(1);
        }
        block_point = block_point.saturating_add(1);
    }
    folded_bases
}

/// Record the hidden reads of [`compute_live_intervals_with_hidden_reads`]:
/// every operand linked to a consumer is read at the consumer's definition
/// point and at each instruction/terminator point that uses the consumer.
/// Program points follow `assign_program_points` (one per instruction, one
/// per terminator), exactly like `extend_gep_base_liveness`.
#[expect(clippy::too_many_arguments)]
fn extend_hidden_operand_reads(
    func: &IrFunction,
    hidden_reads: &FxHashMap<u32, Vec<u32>>,
    alloca_set: &FxHashSet<u32>,
    id_to_dense: &FxHashMap<u32, usize>,
    copy_src: &FxHashMap<u32, Vec<u32>>,
    last_use_points: &mut [u32],
    block_gen: &mut [BitSet],
    read_points: &mut FxHashMap<u32, Vec<u32>>,
    touches: &mut BlockTouches,
) {
    if hidden_reads.is_empty() {
        return;
    }
    let mut operands_of: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    for (&operand, consumers) in hidden_reads {
        for &consumer in consumers {
            let list = operands_of.entry(consumer).or_default();
            if !list.contains(&operand) {
                list.push(operand);
            }
        }
    }
    let mut point: u32 = 0;
    let mut hits: Vec<u32> = Vec::new();
    for (bi, block) in func.blocks.iter().enumerate() {
        let mut read_at = |hits: &mut Vec<u32>, point: u32| {
            hits.sort_unstable();
            hits.dedup();
            for consumer in hits.drain(..) {
                let Some(operands) = operands_of.get(&consumer) else {
                    continue;
                };
                for &operand in operands {
                    extend_use_following_copies(
                        operand,
                        point,
                        bi,
                        alloca_set,
                        id_to_dense,
                        copy_src,
                        // Precise read contract: a folded access re-reads
                        // the operand's own register, not its Copy-chain
                        // sources' registers (see the helper's doc). The
                        // conservative chain walk stays available behind
                        // CCC_HIDDEN_READ_COPY_CHAIN=1 for bisection.
                        hidden_read_copy_chain_enabled(),
                        last_use_points,
                        block_gen,
                        read_points,
                        touches,
                    );
                }
            }
        };
        for inst in &block.instructions {
            if let Some(dest) = inst.dest() {
                if operands_of.contains_key(&dest.0) {
                    hits.push(dest.0);
                }
            }
            for_each_operand_in_instruction(inst, |op| {
                if let Operand::Value(v) = op {
                    if operands_of.contains_key(&v.0) {
                        hits.push(v.0);
                    }
                }
            });
            for_each_value_use_in_instruction(inst, |v| {
                if operands_of.contains_key(&v.0) {
                    hits.push(v.0);
                }
            });
            read_at(&mut hits, point);
            point = point.saturating_add(1);
        }
        for_each_operand_in_terminator(&block.terminator, |op| {
            if let Operand::Value(v) = op {
                if operands_of.contains_key(&v.0) {
                    hits.push(v.0);
                }
            }
        });
        read_at(&mut hits, point);
        point = point.saturating_add(1);
    }
}

#[expect(clippy::too_many_arguments)]
fn extend_hidden_point_reads(
    func: &IrFunction,
    point_reads: &FxHashMap<(usize, usize), Vec<u32>>,
    alloca_set: &FxHashSet<u32>,
    id_to_dense: &FxHashMap<u32, usize>,
    copy_src: &FxHashMap<u32, Vec<u32>>,
    last_use_points: &mut [u32],
    block_gen: &mut [BitSet],
    read_points: &mut FxHashMap<u32, Vec<u32>>,
    touches: &mut BlockTouches,
) {
    if point_reads.is_empty() {
        return;
    }
    let mut point: u32 = 0;
    for (bi, block) in func.blocks.iter().enumerate() {
        for (ii, _inst) in block.instructions.iter().enumerate() {
            if let Some(operands) = point_reads.get(&(bi, ii)) {
                for &operand in operands {
                    extend_use_following_copies(
                        operand,
                        point,
                        bi,
                        alloca_set,
                        id_to_dense,
                        copy_src,
                        false,
                        last_use_points,
                        block_gen,
                        read_points,
                        touches,
                    );
                }
            }
            point = point.saturating_add(1);
        }
        point = point.saturating_add(1);
    }
}

/// `CCC_HIDDEN_READ_COPY_CHAIN=1`: restore the conservative Copy-chain walk
/// for backend-folded operand reads (phi-elim preds extended to the access).
/// Default OFF — the precise contract extends only the operand itself.
/// Tests force the mode through the atomic override (edition-2024 makes
/// `set_var` unsafe in the multithreaded test harness). The environment is
/// consulted ONCE per process (`OnceLock`): the flag cannot legitimately
/// change mid-compilation, and the per-query `var_os` lookups sat on the
/// hidden-read walk's hot path.
fn hidden_read_copy_chain_enabled() -> bool {
    let o = HIDDEN_READ_COPY_CHAIN_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed);
    if o >= 0 {
        return o == 1;
    }
    *HIDDEN_READ_COPY_CHAIN_ENV
        .get_or_init(|| std::env::var_os("CCC_HIDDEN_READ_COPY_CHAIN").is_some())
}

/// Process-lifetime cache of the `CCC_HIDDEN_READ_COPY_CHAIN` environment
/// decision (see [`hidden_read_copy_chain_enabled`]).
static HIDDEN_READ_COPY_CHAIN_ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Shared tri-state override for [`hidden_read_copy_chain_enabled`]: -1 =
/// follow the environment, 0/1 = forced precise/conservative (tests).
static HIDDEN_READ_COPY_CHAIN_OVERRIDE: std::sync::atomic::AtomicI8 =
    std::sync::atomic::AtomicI8::new(-1);

/// Extend `start_id` and (when `follow_copies`) every Copy-chain source (all
/// phi-elim preds) to `point`.
///
/// The `block_gen` insertion — which keeps the value live at the consuming
/// block's ENTRY so liveness propagates through intermediate blocks — is
/// applied ONLY when the value's def is OUTSIDE the consuming block
/// (cross-block fold). A value defined in the same block is NOT upward-
/// exposed: inserting it into gen anyway inflated its fat interval to the
/// whole block span (single-block functions: the whole function), which
/// masqueraded as register pressure and blocked homes for values whose real
/// ranges are a few instructions (vsprintf number()'s `num % base` digit
/// index measured [0..22] instead of [12..15]).
///
/// `follow_copies = false` models the PRECISE read contract of backend-folded
/// operand accesses: the access re-reads the OPERAND's own register. A
/// Copy-chain source's register is read by the COPY ITSELF (an ordinary IR
/// instruction whose liveness the raw walk already records), never by the
/// folded access — after the copy the operand's home carries the value. The
/// one exception is a coalesced copy (source and operand share a home): the
/// web then covers `[source def .. copy] ∪ [copy .. access]`, two ADJACENT
/// ranges with no hole between them — and the adjacency generalizes to
/// arbitrary copy CHAINS (`pred → c1 → c2 → operand`, all coalesced onto one
/// home): every intermediate Copy is an ordinary IR instruction whose src-use
/// the raw walk records, so c1 is live from its own def (the copy that birthed
/// it) to the copy that reads it, c2 likewise, and each segment shares its
/// endpoints with the next. The union of per-value segments over the shared
/// home is therefore contiguous BY CONSTRUCTION — for every program point in
/// `[pred def .. access]`, some chain member is live — which is precisely the
/// interference property the allocator needs: a third value can never be
/// assigned the shared home inside the span. (`hidden_read_coalesced_home_
/// union_has_no_hole` pins this mechanically.) Following the
/// chain anyway pins every phi-elim pred of a loop-carried folded index live
/// through the entire loop body (block_gen at the consumer block + backward
/// dataflow around the backedge), which forced sqlite_varint's reversal-loop
/// initializer into a callee-saved home (+1 push, +1 copy) and cost
/// expat_xml_scan/stencil5 their spill counts.
#[expect(clippy::too_many_arguments)]
fn extend_use_following_copies(
    start_id: u32,
    point: u32,
    block_idx: usize,
    alloca_set: &FxHashSet<u32>,
    id_to_dense: &FxHashMap<u32, usize>,
    copy_src: &FxHashMap<u32, Vec<u32>>,
    follow_copies: bool,
    last_use_points: &mut [u32],
    block_gen: &mut [BitSet],
    read_points: &mut FxHashMap<u32, Vec<u32>>,
    touches: &mut BlockTouches,
) {
    let mut stack = vec![start_id];
    let mut seen: FxHashSet<u32> = FxHashSet::default();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        if alloca_set.contains(&id) {
            continue;
        }
        if let Some(&dense) = id_to_dense.get(&id) {
            // Upward exposed unless a LOCAL def strictly precedes the read.
            // Asked of the block footprint, not of the global first def:
            // a phi-eliminated value is defined in several blocks, so its
            // first def says nothing about this block (a later local def
            // was missed and the read made the value live back to the
            // entry, pinning linux_rbtree's search pointer through the
            // whole function; a first def laid out AFTER the read in this
            // block would have hidden a real upward-exposed read). The
            // footprint is complete here: both callers run after the
            // main walk. Query it before recording this read.
            let local_def_before = touches
                .get(dense, block_idx)
                .is_some_and(|t| t.first_is_def && t.first < point);
            let entry = &mut last_use_points[dense];
            if *entry == u32::MAX || point > *entry {
                *entry = point;
            }
            touches.add(dense, block_idx, point, false);
            // The folded access re-reads this value's register at `point`
            // with no IR operand — record the exact point for the
            // phi-coalesce destructive-update veto (phi_live_in_window).
            read_points.entry(id).or_default().push(point);
            if !local_def_before {
                block_gen[block_idx].insert(dense);
            }
        }
        if follow_copies {
            if let Some(srcs) = copy_src.get(&id) {
                for &src in srcs {
                    if src != id {
                        stack.push(src);
                    }
                }
            }
        }
    }
}

// ── F128 source-pointer implicit uses ────────────────────────────────────────

/// Codegen reloads the F128 *source pointer* at the dest's last use
/// (`emit_f128_operand_to_a0_a1`). The pointer must stay live that long.
fn apply_f128_source_gen(
    func: &IrFunction,
    f128_loads: &[(u32, u32)],
    id_to_dense: &FxHashMap<u32, usize>,
    block_start_points: &[u32],
    last_use_points: &mut [u32],
    block_gen: &mut [BitSet],
    touches: &mut BlockTouches,
) {
    if f128_loads.is_empty() {
        return;
    }

    for &(ptr_id, dest_id) in f128_loads {
        let (Some(&dd), Some(&pd)) = (id_to_dense.get(&dest_id), id_to_dense.get(&ptr_id)) else {
            continue;
        };
        let dest_last = last_use_points[dd];
        if dest_last != u32::MAX {
            let ptr_entry = &mut last_use_points[pd];
            if *ptr_entry == u32::MAX || dest_last > *ptr_entry {
                *ptr_entry = dest_last;
            }
            touches.add(
                pd,
                block_of_point(block_start_points, dest_last),
                dest_last,
                false,
            );
        }
    }

    let mut dest_to_ptr: FxHashMap<u32, u32> = FxHashMap::default();
    dest_to_ptr.reserve(f128_loads.len());
    for &(ptr_id, dest_id) in f128_loads {
        dest_to_ptr.insert(dest_id, ptr_id);
    }

    for (bi, block) in func.blocks.iter().enumerate() {
        let mut mark = |vid: u32| {
            if let Some(&ptr_id) = dest_to_ptr.get(&vid) {
                if let Some(&pd) = id_to_dense.get(&ptr_id) {
                    block_gen[bi].insert(pd);
                }
            }
        };
        for inst in &block.instructions {
            for_each_operand_in_instruction(inst, |op| {
                if let Operand::Value(v) = op {
                    mark(v.0);
                }
            });
            for_each_value_use_in_instruction(inst, |v| mark(v.0));
        }
        for_each_operand_in_terminator(&block.terminator, |op| {
            if let Operand::Value(v) = op {
                mark(v.0);
            }
        });
    }
}

fn resync_f128_last_use(
    f128_loads: &[(u32, u32)],
    id_to_dense: &FxHashMap<u32, usize>,
    last_use_points: &mut [u32],
) {
    for &(ptr_id, dest_id) in f128_loads {
        let (Some(&dd), Some(&pd)) = (id_to_dense.get(&dest_id), id_to_dense.get(&ptr_id)) else {
            continue;
        };
        let dest_last = last_use_points[dd];
        if dest_last == u32::MAX {
            continue;
        }
        let ptr_entry = &mut last_use_points[pd];
        if *ptr_entry == u32::MAX || dest_last > *ptr_entry {
            *ptr_entry = dest_last;
        }
    }
}

fn resync_f128_segments(f128_loads: &[(u32, u32)], segments: &mut Vec<LiveInterval>) {
    if f128_loads.is_empty() {
        return;
    }
    for &(ptr_id, dest_id) in f128_loads {
        let dest_end = segments
            .iter()
            .filter(|iv| iv.value_id == dest_id)
            .map(|iv| iv.end)
            .max();
        let Some(dest_end) = dest_end else {
            continue;
        };
        let mut best: Option<usize> = None;
        for (i, iv) in segments.iter().enumerate() {
            if iv.value_id == ptr_id {
                best = Some(match best {
                    Some(j) if segments[j].end >= iv.end => j,
                    _ => i,
                });
            }
        }
        if let Some(i) = best {
            if segments[i].end < dest_end {
                segments[i].end = dest_end;
            }
        } else {
            segments.push(LiveInterval {
                value_id: ptr_id,
                start: dest_end,
                end: dest_end,
            });
        }
    }
}

// ── Use / gen recorders ──────────────────────────────────────────────────────

fn record_instruction_uses_dense(
    inst: &Instruction,
    point: u32,
    block_idx: usize,
    alloca_set: &FxHashSet<u32>,
    id_to_dense: &FxHashMap<u32, usize>,
    last_use: &mut [u32],
    touches: &mut BlockTouches,
) {
    let mut record = |vid: u32| {
        if alloca_set.contains(&vid) {
            return;
        }
        if let Some(&dense) = id_to_dense.get(&vid) {
            let entry = &mut last_use[dense];
            if *entry == u32::MAX || point > *entry {
                *entry = point;
            }
            touches.add(dense, block_idx, point, false);
        }
    };
    for_each_operand_in_instruction(inst, |op| {
        if let Operand::Value(v) = op {
            record(v.0);
        }
    });
    for_each_value_use_in_instruction(inst, |v| record(v.0));
}

fn record_terminator_uses_dense(
    term: &Terminator,
    point: u32,
    block_idx: usize,
    alloca_set: &FxHashSet<u32>,
    id_to_dense: &FxHashMap<u32, usize>,
    last_use: &mut [u32],
    touches: &mut BlockTouches,
) {
    for_each_operand_in_terminator(term, |op| {
        if let Operand::Value(v) = op {
            if alloca_set.contains(&v.0) {
                return;
            }
            if let Some(&dense) = id_to_dense.get(&v.0) {
                let entry = &mut last_use[dense];
                if *entry == u32::MAX || point > *entry {
                    *entry = point;
                }
                touches.add(dense, block_idx, point, false);
            }
        }
    });
}

fn collect_instruction_gen_dense(
    inst: &Instruction,
    alloca_set: &FxHashSet<u32>,
    id_to_dense: &FxHashMap<u32, usize>,
    kill: &BitSet,
    gen_set: &mut BitSet,
) {
    let mut add_use = |vid: u32| {
        if alloca_set.contains(&vid) {
            return;
        }
        if let Some(&dense) = id_to_dense.get(&vid) {
            if !kill.contains(dense) {
                gen_set.insert(dense);
            }
        }
    };
    for_each_operand_in_instruction(inst, |op| {
        if let Operand::Value(v) = op {
            add_use(v.0);
        }
    });
    for_each_value_use_in_instruction(inst, |v| add_use(v.0));
}

fn collect_terminator_gen_dense(
    term: &Terminator,
    alloca_set: &FxHashSet<u32>,
    id_to_dense: &FxHashMap<u32, usize>,
    kill: &BitSet,
    gen_set: &mut BitSet,
) {
    for_each_operand_in_terminator(term, |op| {
        if let Operand::Value(v) = op {
            if alloca_set.contains(&v.0) {
                return;
            }
            if let Some(&dense) = id_to_dense.get(&v.0) {
                if !kill.contains(dense) {
                    gen_set.insert(dense);
                }
            }
        }
    });
}

// ── CFG ──────────────────────────────────────────────────────────────────────

fn build_successor_lists(
    func: &IrFunction,
    num_blocks: usize,
    block_id_to_idx: &FxHashMap<u32, usize>,
) -> Vec<Vec<usize>> {
    // O(1) per edge: `push_unique` scanned the edge list it was building, so
    // a block with N successors cost O(N^2) -- and a wide `switch` makes one
    // block the successor of everything.  `SuccSet` is the shared primitive
    // the other three CFG builders use for the same reason.
    crate::common::succ_set::build_edges(num_blocks, block_id_to_idx, |idx, add| {
        let block = &func.blocks[idx];
        for_each_terminator_target(&block.terminator, |target_id| {
            add(target_id);
        });
        for inst in &block.instructions {
            if let Instruction::InlineAsm { goto_labels, .. } = inst {
                for (_, label) in goto_labels {
                    add(label.0);
                }
            }
        }
    })
}

fn invert_cfg(successors: &[Vec<usize>], num_blocks: usize) -> Vec<Vec<usize>> {
    let mut predecessors: Vec<Vec<usize>> = vec![Vec::new(); num_blocks];
    for (src, succs) in successors.iter().enumerate() {
        for &dst in succs {
            if dst < num_blocks {
                predecessors[dst].push(src);
            }
        }
    }
    predecessors
}

fn for_each_terminator_target(term: &Terminator, mut f: impl FnMut(u32)) {
    match term {
        Terminator::Branch(target) => f(target.0),
        Terminator::CondBranch {
            true_label,
            false_label,
            ..
        } => {
            f(true_label.0);
            f(false_label.0);
        }
        Terminator::IndirectBranch {
            possible_targets, ..
        } => {
            for t in possible_targets {
                f(t.0);
            }
        }
        Terminator::Switch { cases, default, .. } => {
            f(default.0);
            for (_, label) in cases {
                f(label.0);
            }
        }
        _ => {}
    }
}

/// One iterative DFS from every unvisited root: back-edges + postorder.
fn analyze_forward_cfg(
    successors: &[Vec<usize>],
    num_blocks: usize,
) -> (Vec<(usize, usize)>, Vec<usize>) {
    let mut state = vec![0u8; num_blocks];
    let mut postorder = Vec::with_capacity(num_blocks);
    let mut back_edges: Vec<(usize, usize)> = Vec::new();
    let mut next_succ = vec![0usize; num_blocks];
    for start in 0..num_blocks {
        if state[start] != 0 {
            continue;
        }
        state[start] = 1;
        let mut stack = vec![start];
        while let Some(&block) = stack.last() {
            let i = next_succ[block];
            if i < successors[block].len() {
                next_succ[block] = i + 1;
                let nxt = successors[block][i];
                if nxt >= num_blocks {
                    continue;
                }
                match state[nxt] {
                    0 => {
                        state[nxt] = 1;
                        stack.push(nxt);
                    }
                    1 => back_edges.push((block, nxt)),
                    _ => {}
                }
            } else {
                state[block] = 2;
                postorder.push(block);
                stack.pop();
            }
        }
    }
    (back_edges, postorder)
}

fn find_back_edges(successors: &[Vec<usize>], num_blocks: usize) -> Vec<(usize, usize)> {
    analyze_forward_cfg(successors, num_blocks).0
}

// ── Dataflow ─────────────────────────────────────────────────────────────────

/// Worklist backward liveness. Seeded so exits pop first.
///
/// Each `live_in` bit flips at most once (monotonic ∪), so each block is
/// dequeued at most `O(num_values)` times. No timeout.
fn run_backward_dataflow(
    num_blocks: usize,
    num_values: usize,
    successors: &[Vec<usize>],
    predecessors: &[Vec<usize>],
    postorder: &[usize],
    block_gen: &[BitSet],
    block_kill: &[BitSet],
) -> (Vec<BitSet>, Vec<BitSet>) {
    let mut live_in: Vec<BitSet> = (0..num_blocks).map(|_| BitSet::new(num_values)).collect();
    let mut live_out: Vec<BitSet> = (0..num_blocks).map(|_| BitSet::new(num_values)).collect();
    let mut tmp_out = BitSet::new(num_values);

    // postorder = exits first; rev puts exits at vec-end; pop = exits first.
    let mut worklist: Vec<usize> = postorder.iter().copied().rev().collect();
    let mut in_queue = vec![false; num_blocks];
    for &b in &worklist {
        in_queue[b] = true;
    }
    for b in 0..num_blocks {
        if !in_queue[b] {
            in_queue[b] = true;
            worklist.push(b);
        }
    }

    while let Some(idx) = worklist.pop() {
        in_queue[idx] = false;

        tmp_out.clear();
        for &succ in &successors[idx] {
            tmp_out.union_with(&live_in[succ]);
        }
        if !tmp_out.bits_eq(&live_out[idx]) {
            live_out[idx].copy_from(&tmp_out);
        }

        if live_in[idx].assign_gen_union_out_minus_kill(
            &block_gen[idx],
            &live_out[idx],
            &block_kill[idx],
        ) {
            for &pred in &predecessors[idx] {
                if !in_queue[pred] {
                    in_queue[pred] = true;
                    worklist.push(pred);
                }
            }
        }
    }

    (live_in, live_out)
}

/// Fat-interval live-through pull.
///
/// Live-*in* to B pulls `def` back to `B.start` (needed for loop-carried
/// values whose def is later in layout). It extends `last_use` to `B.end`
/// only when the value is also live-*out*; a value that dies in B
/// (`live_in && !live_out`) is covered to its LAST LOCAL EVENT -- def or
/// use, from the same per-block footprint the segments are built from.
/// The block-end pull made every value read in an exit block look live to
/// that block's end: zlib_ng_adler32's loop-carried sum, read once after
/// the loop, "conflicted" with every post-loop temporary (the phi coalesce
/// kept three latch copies per iteration) and any later call counted as
/// spanned. The footprint includes defs because a dead redefinition still
/// writes the home register; a live-in block with no recorded footprint
/// (impossible by the dataflow equations) keeps the block end.
/// `CCC_LIVE_IN_BLOCK_END=1` restores the historical pull for bisection.
///
/// Live-*out* of B only extends `last_use` to `B.end`. Pulling `def` back to
/// `B.start` for a value *defined in B* invented a live range before the def.
#[expect(clippy::too_many_arguments)]
fn extend_intervals_from_liveness(
    num_blocks: usize,
    live_in: &[BitSet],
    live_out: &[BitSet],
    touches: &BlockTouches,
    block_start_points: &[u32],
    block_end_points: &[u32],
    def_points: &mut [u32],
    last_use_points: &mut [u32],
) {
    let block_end_pull = live_in_block_end_pull();
    for idx in 0..num_blocks {
        let start = block_start_points[idx];
        let end = block_end_points[idx];

        live_in[idx].for_each_set_bit(|dense_idx| {
            let def_entry = &mut def_points[dense_idx];
            if *def_entry == u32::MAX || start < *def_entry {
                *def_entry = start;
            }
            let reach = if block_end_pull || live_out[idx].contains(dense_idx) {
                end
            } else {
                touches.get(dense_idx, idx).map_or(end, |t| t.last)
            };
            let entry = &mut last_use_points[dense_idx];
            if *entry == u32::MAX || reach > *entry {
                *entry = reach;
            }
        });

        live_out[idx].for_each_set_bit(|dense_idx| {
            if def_points[dense_idx] == u32::MAX {
                def_points[dense_idx] = start;
            }
            let entry = &mut last_use_points[dense_idx];
            if *entry == u32::MAX || end > *entry {
                *entry = end;
            }
        });
    }
}

/// `CCC_LIVE_IN_BLOCK_END=1`: the historical block-end pull for values that
/// die inside a block they are live-in to (fat intervals and the segment
/// envelope), see [`extend_intervals_from_liveness`]. Cached per process.
fn live_in_block_end_pull() -> bool {
    static PULL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *PULL.get_or_init(|| std::env::var_os("CCC_LIVE_IN_BLOCK_END").is_some())
}

/// Hole-aware segments from per-block def/use footprints + block
/// live_in/live_out.
///
/// A block where the value is neither live-in nor live-out and has no local
/// def/use is a **hole**. Adjacent covered blocks merge. Never
/// under-approximates:
///
/// * a block the value is live-in to is covered from its start, a block it
///   is live-out of is covered to its end;
/// * a block with a local footprint is covered from its first local def
///   (or the block start when the first local event is a read — an
///   upward-exposed read is live-in anyway, so this only over-approximates)
///   to its last local def/use;
/// * on top of that the historical envelope derived from the global
///   `raw_def` / `raw_last` points is kept as a floor in every block the
///   value is live-in to or live-out of, so no coverage this builder
///   produced before the per-block footprints existed is ever removed --
///   except in a `live_in && !live_out` block holding neither global
///   point, whose floor ends at the last local event exactly like the fat
///   interval (see [`extend_intervals_from_liveness`]; segments must never
///   outgrow the interval). The other exception is the start of a
///   `!live_in` block whose first local event is a def while the global
///   first def lies in another block (phi-eliminated multi-def values):
///   the value is provably dead before that def (an upward-exposed read
///   would make it live-in), and the old block-start floor made a call
///   between the block start and the def count as spanned — e.g. the cold
///   `sqrt` call whose result is copied into the errno-guard phi got a
///   dead XMM save/restore around it.
///
/// The per-block footprints are what make multi-def (phi-eliminated) values
/// correct: without them a latch block that re-defines and reads the value
/// while it is dead at both boundaries was a hole (see [`BlockTouches`]).
#[expect(clippy::too_many_arguments)]
fn build_segments(
    num_blocks: usize,
    value_ids: &[u32],
    raw_def: &[u32],
    raw_last: &[u32],
    touches: &BlockTouches,
    live_in: &[BitSet],
    live_out: &[BitSet],
    block_starts: &[u32],
    block_ends: &[u32],
) -> Vec<LiveInterval> {
    let nvals = value_ids.len();
    if nvals == 0 || num_blocks == 0 {
        return Vec::new();
    }

    let mut cover: Vec<Vec<(u32, u32)>> = vec![Vec::new(); nvals];
    let mut seen = vec![false; nvals];
    let mut touched: Vec<usize> = Vec::new();
    let touched_by_block = touches.by_block(num_blocks);
    let block_end_pull = live_in_block_end_pull();

    for b in 0..num_blocks {
        let bs = block_starts[b];
        let be = block_ends[b];

        let mut consider = |dense: usize| {
            if seen[dense] {
                return;
            }
            seen[dense] = true;
            touched.push(dense);

            let li = live_in[b].contains(dense);
            let lo = live_out[b].contains(dense);
            let touch = touches.get(dense, b);

            // Historical envelope from the global first-def / last-use
            // points (kept as a floor, see the doc comment). Blocks that
            // are neither live-in nor live-out were never considered by
            // the boundary-only builder, so they carry no envelope: their
            // coverage is exactly the local footprint.
            let def = raw_def[dense];
            let last = raw_last[dense];
            let def_in = def != u32::MAX && def >= bs && def <= be;
            let last_in = last != u32::MAX && last >= bs && last <= be;
            let envelope = if li || lo {
                let s = if li {
                    bs
                } else if def_in {
                    def
                } else if let Some(t) = touch.filter(|t| t.first_is_def) {
                    // Not live-in and born by a LOCAL def while the global
                    // first def is in another block (a phi-eliminated
                    // multi-def value): dead from the block start up to
                    // that def, so the floor must not start earlier.
                    t.first
                } else {
                    bs
                };
                let e = if lo {
                    be
                } else if last_in {
                    last
                } else if def_in {
                    def
                } else if let Some(t) = touch.filter(|_| li && !block_end_pull) {
                    t.last
                } else {
                    be
                };
                Some((s, e))
            } else {
                None
            };

            // Local footprint: born at the first local def (or live-in),
            // dead after the last local event (or live-out).
            let local = touch.map(|t| {
                let s = if li {
                    bs
                } else if t.first_is_def {
                    t.first
                } else {
                    bs
                };
                let e = if lo { be } else { t.last };
                (s, e)
            });

            // When a block is both live-in and live-out, yet the incoming
            // value finishes all pre-redef reads and is then unconditionally
            // overwritten by a full `Copy` redefinition in the same block,
            // `[pre_redef_last_use, first_redef)` is a genuine hole inside
            // the block (`chacha20_core` phi accumulators).
            if li
                && lo
                && let Some(t) = touch
                && t.redef_valid
                && t.first_redef != u32::MAX
                && t.pre_redef_last_use != u32::MAX
                && t.pre_redef_last_use < t.first_redef
            {
                let hole_hit =
                    |p: u32| p != u32::MAX && p > t.pre_redef_last_use && p < t.first_redef;
                if !hole_hit(def) && !hole_hit(last) {
                    if t.pre_redef_last_use >= bs {
                        cover[dense].push((bs, t.pre_redef_last_use));
                    }
                    if be >= t.first_redef {
                        cover[dense].push((t.first_redef, be));
                    }
                    return;
                }
            }

            let piece = match (envelope, local) {
                (Some((es, ee)), Some((ls, le))) => Some((es.min(ls), ee.max(le))),
                (Some(p), None) | (None, Some(p)) => Some(p),
                (None, None) => None,
            };
            if let Some((s, e)) = piece {
                if e >= s {
                    cover[dense].push((s, e));
                }
            }
        };

        live_in[b].for_each_set_bit(&mut consider);
        live_out[b].for_each_set_bit(&mut consider);
        for &dense in &touched_by_block[b] {
            consider(dense);
        }

        for d in touched.drain(..) {
            seen[d] = false;
        }
    }

    let mut result: Vec<LiveInterval> = Vec::with_capacity(nvals);
    for (d, &vid) in value_ids.iter().enumerate() {
        let segs = &mut cover[d];
        if segs.is_empty() {
            continue;
        }
        segs.sort_unstable_by_key(|&(s, _)| s);
        let mut cs = segs[0].0;
        let mut ce = segs[0].1;
        for &(s, e) in segs.iter().skip(1) {
            if s <= ce.saturating_add(1) {
                ce = ce.max(e);
            } else {
                result.push(LiveInterval {
                    start: cs,
                    end: ce,
                    value_id: vid,
                });
                cs = s;
                ce = e;
            }
        }
        result.push(LiveInterval {
            start: cs,
            end: ce,
            value_id: vid,
        });
    }
    result.sort_unstable_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then_with(|| a.value_id.cmp(&b.value_id))
    });
    result
}

/// Any value whose interval contains a setjmp point is live across a
/// returns-twice edge: longjmp restores the frame, so the slot/reg must
/// not be reused for the rest of the function.
fn extend_intervals_across_setjmp(
    setjmp_points: &[u32],
    num_points: u32,
    def_points: &[u32],
    last_use_points: &mut [u32],
) {
    if setjmp_points.is_empty() {
        return;
    }
    let func_end = num_points.saturating_sub(1);
    for &p in setjmp_points {
        for (dense_idx, &start) in def_points.iter().enumerate() {
            if start == u32::MAX || start > p {
                continue;
            }
            let end = last_use_points[dense_idx];
            if end == u32::MAX || end < p {
                continue;
            }
            if func_end > last_use_points[dense_idx] {
                last_use_points[dense_idx] = func_end;
            }
        }
    }
}

fn extend_segments_across_setjmp(
    setjmp_points: &[u32],
    num_points: u32,
    segments: &mut Vec<LiveInterval>,
) {
    if setjmp_points.is_empty() {
        return;
    }
    let func_end = num_points.saturating_sub(1);
    let mut extend: FxHashSet<u32> = FxHashSet::default();
    for iv in segments.iter() {
        for &p in setjmp_points {
            if iv.start <= p && p <= iv.end {
                extend.insert(iv.value_id);
                break;
            }
        }
    }
    if extend.is_empty() {
        return;
    }
    let mut last_idx: FxHashMap<u32, usize> = FxHashMap::default();
    for (i, iv) in segments.iter().enumerate() {
        if extend.contains(&iv.value_id) {
            last_idx.insert(iv.value_id, i);
        }
    }
    for (_, i) in last_idx {
        if segments[i].end < func_end {
            segments[i].end = func_end;
        }
    }
}

fn build_intervals(
    value_ids: &[u32],
    def_points: &[u32],
    last_use_points: &[u32],
) -> Vec<LiveInterval> {
    let mut intervals: Vec<LiveInterval> = Vec::with_capacity(value_ids.len());
    for (dense_idx, &vid) in value_ids.iter().enumerate() {
        let start = def_points[dense_idx];
        if start == u32::MAX {
            continue;
        }
        let end = last_use_points[dense_idx];
        let end = if end == u32::MAX {
            start
        } else {
            end.max(start)
        };
        intervals.push(LiveInterval {
            start,
            end,
            value_id: vid,
        });
    }
    intervals.sort_unstable_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then_with(|| a.value_id.cmp(&b.value_id))
    });
    intervals
}

/// Whether `inst` calls a function that can return a second time.
///
/// The names are GCC's (`special_function_p` in calls.cc, which sets
/// `ECF_RETURNS_TWICE` for exactly these): `setjmp` and `sigsetjmp` with
/// zero, one or two leading underscores, and `savectx`, `vfork` and
/// `getcontext` as spelled. `getcontext` matters as much as `setjmp`: a
/// `setcontext` or `swapcontext` back to the saved context resumes behind
/// the call with the registers of the first return, on a path the
/// control-flow graph does not have.
pub(crate) fn is_returns_twice_call(inst: &Instruction) -> bool {
    let Instruction::Call { func, .. } = inst else {
        return false;
    };
    let name = func.as_str();
    let bare = name
        .strip_prefix("__")
        .or_else(|| name.strip_prefix('_'))
        .unwrap_or(name);
    matches!(bare, "setjmp" | "sigsetjmp") || matches!(name, "savectx" | "vfork" | "getcontext")
}

// ── Canonical operand visitors (shared with live_range.rs) ───────────────────

/// Iterate over all `Operand` references in an instruction.
/// Single source of truth — liveness, use-counting, GEP-fold verification.
pub(crate) fn for_each_operand_in_instruction(inst: &Instruction, mut f: impl FnMut(&Operand)) {
    match inst {
        Instruction::Alloca { .. } | Instruction::PgoCounterInc { .. } => {}
        Instruction::DynAlloca { size, .. } => f(size),
        Instruction::Store { val, .. } => f(val),
        Instruction::Load { .. } => {}
        Instruction::BinOp { lhs, rhs, .. } => {
            f(lhs);
            f(rhs);
        }
        Instruction::UnaryOp { src, .. } => f(src),
        Instruction::Cmp { lhs, rhs, .. } => {
            f(lhs);
            f(rhs);
        }
        Instruction::Call { info, .. } => {
            for a in &info.args {
                f(a);
            }
        }
        Instruction::CallIndirect { func_ptr, info } => {
            f(func_ptr);
            for a in &info.args {
                f(a);
            }
        }
        Instruction::GetElementPtr { offset, .. } => f(offset),
        Instruction::Cast { src, .. } => f(src),
        Instruction::Copy { src, .. } => f(src),
        Instruction::GlobalAddr { .. } => {}
        Instruction::Memcpy { .. } => {}
        Instruction::VaArg { .. } => {}
        Instruction::VaStart { .. } => {}
        Instruction::VaEnd { .. } => {}
        Instruction::VaCopy { .. } => {}
        Instruction::VaArgStruct { .. } => {}
        Instruction::AtomicRmw { ptr, val, .. } => {
            f(ptr);
            f(val);
        }
        Instruction::AtomicInc { ptr, .. } => f(ptr),
        Instruction::AtomicCmpxchg {
            ptr,
            expected,
            desired,
            ..
        } => {
            f(ptr);
            f(expected);
            f(desired);
        }
        Instruction::AtomicLoad { ptr, .. } => f(ptr),
        Instruction::AtomicStore { ptr, val, .. } => {
            f(ptr);
            f(val);
        }
        Instruction::Fence { .. } => {}
        Instruction::Phi { incoming, .. } => {
            for (op, _) in incoming {
                f(op);
            }
        }
        Instruction::LabelAddr { .. } => {}
        Instruction::GetReturnF64Second { .. } => {}
        Instruction::SetReturnF64Second { src } => f(src),
        Instruction::GetReturnF32Second { .. } => {}
        Instruction::SetReturnF32Second { src } => f(src),
        Instruction::GetReturnF128Second { .. } => {}
        Instruction::SetReturnF128Second { src } => f(src),
        Instruction::InlineAsm { inputs, .. } => {
            for (_, op, _) in inputs {
                f(op);
            }
        }
        Instruction::Intrinsic { args, .. } => {
            for a in args {
                f(a);
            }
        }
        Instruction::Select {
            cond,
            true_val,
            false_val,
            ..
        } => {
            f(cond);
            f(true_val);
            f(false_val);
        }
        Instruction::StackSave { .. } => {}
        Instruction::StackRestore { .. } => {}
        Instruction::ParamRef { .. } => {}
        Instruction::GetStaticChain { .. } => {}
        Instruction::SetStaticChain { src } => f(src),
        Instruction::InitTrampoline { chain, .. } => f(chain),
        Instruction::NonlocalGotoSave { .. } => {}
        Instruction::NonlocalGoto { chain, .. } => f(chain),
    }
}

/// Iterate over bare `Value` uses (pointers, GEP bases, memcpy endpoints, …).
pub(crate) fn for_each_value_use_in_instruction(inst: &Instruction, mut f: impl FnMut(&Value)) {
    match inst {
        Instruction::Store { ptr, .. } => f(ptr),
        Instruction::Load { ptr, .. } => f(ptr),
        Instruction::GetElementPtr { base, .. } => f(base),
        Instruction::Memcpy { dest, src, .. } => {
            f(dest);
            f(src);
        }
        Instruction::VaArg { va_list_ptr, .. } => f(va_list_ptr),
        Instruction::VaStart { va_list_ptr } => f(va_list_ptr),
        Instruction::VaEnd { va_list_ptr } => f(va_list_ptr),
        Instruction::VaCopy { dest_ptr, src_ptr } => {
            f(dest_ptr);
            f(src_ptr);
        }
        Instruction::VaArgStruct {
            dest_ptr,
            va_list_ptr,
            ..
        } => {
            f(dest_ptr);
            f(va_list_ptr);
        }
        Instruction::InlineAsm { outputs, .. } => {
            for (_, v, _) in outputs {
                f(v);
            }
        }
        Instruction::Intrinsic {
            dest_ptr: Some(dp), ..
        } => {
            f(dp);
        }
        Instruction::StackRestore { ptr } => f(ptr),
        Instruction::InitTrampoline { buffer, .. } => f(buffer),
        Instruction::NonlocalGotoSave { frame, .. } => f(frame),
        _ => {}
    }
}

/// Iterate over `Operand`s in a terminator.
///
/// Phi incoming values are **not** terminator operands — they live on
/// `Instruction::Phi` and are visited by [`for_each_operand_in_instruction`].
pub(crate) fn for_each_operand_in_terminator(term: &Terminator, mut f: impl FnMut(&Operand)) {
    match term {
        Terminator::Return(Some(op)) => f(op),
        Terminator::CondBranch { cond, .. } => f(cond),
        Terminator::IndirectBranch { target, .. } => f(target),
        Terminator::Switch { val, .. } => f(val),
        _ => {}
    }
}

// ── Loop nesting depth ───────────────────────────────────────────────────────

/// Natural-loop nesting depth per block, used as `10^depth` in RA priority.
///
/// A back-edge `tail → header` defines a natural loop: `header` plus every
/// block that reaches `tail` without going through `header`. **All back-edges
/// that share a header are one loop** — incrementing once per back-edge
/// double-counted two-latch loops.
fn compute_loop_depth(
    predecessors: &[Vec<usize>],
    back_edges: &[(usize, usize)],
    num_blocks: usize,
) -> Vec<u32> {
    if num_blocks == 0 {
        return Vec::new();
    }
    let mut depth = vec![0u32; num_blocks];
    if back_edges.is_empty() {
        return depth;
    }

    let mut tails_of: FxHashMap<usize, Vec<usize>> = FxHashMap::default();
    for &(tail, header) in back_edges {
        if header < num_blocks && tail < num_blocks {
            tails_of.entry(header).or_default().push(tail);
        }
    }

    for (&header, tails) in &tails_of {
        let mut visited = vec![false; num_blocks];
        visited[header] = true;
        depth[header] = depth[header].saturating_add(1);

        let mut worklist: Vec<usize> = Vec::new();
        for &tail in tails {
            if tail == header || visited[tail] {
                continue;
            }
            visited[tail] = true;
            depth[tail] = depth[tail].saturating_add(1);
            worklist.push(tail);
        }
        while let Some(b) = worklist.pop() {
            for &pred in &predecessors[b] {
                if pred < num_blocks && !visited[pred] {
                    visited[pred] = true;
                    depth[pred] = depth[pred].saturating_add(1);
                    worklist.push(pred);
                }
            }
        }
    }
    depth
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::types::IrType;
    use crate::ir::reexports::{BasicBlock, BlockId, IrBinOp};

    fn empty_call_info(dest: Option<Value>) -> crate::ir::reexports::CallInfo {
        crate::ir::reexports::CallInfo {
            dest,
            args: Vec::new(),
            arg_types: Vec::new(),
            return_type: IrType::I32,
            is_variadic: false,
            num_fixed_args: 0,
            struct_arg_sizes: Vec::new(),
            struct_arg_aligns: Vec::new(),
            struct_arg_classes: Vec::new(),
            struct_arg_fp_agg_classes: Vec::new(),
            struct_arg_is_f128_sse: Vec::new(),
            ret_is_f128_sse: false,
            ret_is_vector128: false,
            is_sret: false,
            calling_convention: crate::common::types::CallingConvention::Default,
            is_fastcall: false,
            regparm: None,
            is_pure: false,
            is_const: false,
            memory: Default::default(),
            assume_library: false,
            ret_eightbyte_classes: Vec::new(),
            cold: false,
        }
    }

    /// 16-byte atomics lower to libatomic calls (or a stack-staging
    /// `lock cmpxchg16b`), so every kind clobbers the caller-saved set
    /// (a 16-byte test-and-set is `__atomic_exchange_16`); narrower atomics
    /// are inline and do not.
    #[test]
    fn sixteen_byte_atomics_are_call_points() {
        use crate::ir::ops::{AtomicOrdering, AtomicRmwOp};
        let p = Operand::Value(Value(1));
        let v = Operand::Value(Value(2));
        let sc = AtomicOrdering::SeqCst;
        for (ty, expect) in [
            (IrType::I128, true),
            (IrType::U128, true),
            (IrType::I64, false),
            (IrType::U32, false),
        ] {
            let insts = [
                Instruction::AtomicLoad {
                    dest: Value(3),
                    ptr: p,
                    ty,
                    ordering: sc,
                },
                Instruction::AtomicStore {
                    ptr: p,
                    val: v,
                    ty,
                    ordering: sc,
                },
                Instruction::AtomicRmw {
                    dest: Value(3),
                    op: AtomicRmwOp::Add,
                    ptr: p,
                    val: v,
                    ty,
                    ordering: sc,
                },
                Instruction::AtomicCmpxchg {
                    dest: Value(3),
                    ptr: p,
                    expected: v,
                    desired: v,
                    ty,
                    success_ordering: sc,
                    failure_ordering: sc,
                    returns_bool: true,
                },
                Instruction::AtomicRmw {
                    dest: Value(3),
                    op: AtomicRmwOp::TestAndSet,
                    ptr: p,
                    val: v,
                    ty,
                    ordering: sc,
                },
            ];
            for inst in &insts {
                assert_eq!(instruction_is_call_point(inst), expect, "{ty:?} {inst:?}");
            }
        }
    }

    /// A phi-eliminated multi-def value (`v5`) born by a LOCAL Copy after a
    /// call in a block it is not live-in to must not be live at that call:
    /// the historical block-start floor made the call count as spanned
    /// (dead XMM save/restore around the cold errno `sqrt` call).
    #[test]
    fn multi_def_value_is_not_live_before_its_local_def() {
        let mut func = IrFunction::new("guard".to_string(), IrType::I64, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![Instruction::BinOp {
                dest: Value(0),
                op: IrBinOp::Add,
                lhs: Operand::Const(IrConst::I64(40)),
                rhs: Operand::Const(IrConst::I64(2)),
                ty: IrType::I64,
            }],
            terminator: Terminator::CondBranch {
                cond: Operand::Value(Value(0)),
                true_label: BlockId(1),
                false_label: BlockId(3),
            },
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.blocks.push(BasicBlock {
            label: BlockId(1),
            instructions: vec![Instruction::Copy {
                dest: Value(5),
                src: Operand::Value(Value(0)),
            }],
            terminator: Terminator::Branch(BlockId(2)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.blocks.push(BasicBlock {
            label: BlockId(2),
            instructions: vec![],
            terminator: Terminator::Return(Some(Operand::Value(Value(5)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        let mut info = empty_call_info(Some(Value(6)));
        info.args = vec![Operand::Value(Value(0))];
        info.arg_types = vec![IrType::I64];
        info.return_type = IrType::I64;
        func.blocks.push(BasicBlock {
            label: BlockId(3),
            instructions: vec![
                Instruction::Call {
                    func: "slow".to_string(),
                    info,
                },
                Instruction::Copy {
                    dest: Value(5),
                    src: Operand::Value(Value(6)),
                },
            ],
            terminator: Terminator::Branch(BlockId(2)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 7;

        let r = compute_live_intervals(&func);
        let covers = |v: u32, p: u32| {
            r.segments
                .iter()
                .any(|s| s.value_id == v && s.start <= p && p <= s.end)
        };
        let &call = r.call_points.last().expect("the call in block 3");
        // The block-3 copy is the point right after the call.
        assert!(covers(5, call + 1), "v5 is live from its local def");
        assert!(
            !covers(5, call),
            "v5 must not be live at the call preceding its local def"
        );
        // Control: the argument is still read at the call.
        assert!(covers(0, call), "the call argument is read at the call");
    }

    /// LIVE-GEP-BASE-COPY-CHAIN (linux_rbtree's search loop): the base of a
    /// folded `GEP(p, +8)` is read at the access, and NOTHING behind it. `p`
    /// is loop-carried (entry `v1 = Copy(v0)`, latch `v1 = Copy(load)`); the
    /// former base walk followed the copy chain, making the entry source `v0`
    /// an upward-exposed read at the access — live around the backedge for
    /// the whole loop, which spilled the search pointer every iteration.
    #[test]
    fn folded_gep_base_does_not_pin_its_copy_source_through_the_loop() {
        use crate::common::types::AddressSpace;
        let mut func = IrFunction::new("search".to_string(), IrType::I32, vec![], false);
        // B0 points: v0 = 0, entry copy = 1, term = 2.
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::BinOp {
                    dest: Value(0),
                    op: IrBinOp::Add,
                    lhs: Operand::Const(IrConst::I64(4096)),
                    rhs: Operand::Const(IrConst::I64(0)),
                    ty: IrType::I64,
                },
                Instruction::Copy {
                    dest: Value(1),
                    src: Operand::Value(Value(0)),
                },
            ],
            terminator: Terminator::Branch(BlockId(1)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        // B1 points: GEP = 3, Load (the access) = 4, latch copy = 5,
        // Cmp = 6, term = 7.
        func.blocks.push(BasicBlock {
            label: BlockId(1),
            instructions: vec![
                Instruction::GetElementPtr {
                    dest: Value(2),
                    base: Value(1),
                    offset: Operand::Const(IrConst::I64(8)),
                    ty: IrType::Ptr,
                },
                Instruction::Load {
                    dest: Value(3),
                    ptr: Value(2),
                    ty: IrType::Ptr,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                },
                Instruction::Copy {
                    dest: Value(1),
                    src: Operand::Value(Value(3)),
                },
                Instruction::Cmp {
                    dest: Value(4),
                    op: crate::ir::reexports::IrCmpOp::Ne,
                    lhs: Operand::Value(Value(1)),
                    rhs: Operand::Const(IrConst::I64(0)),
                    ty: IrType::I64,
                },
            ],
            terminator: Terminator::CondBranch {
                cond: Operand::Value(Value(4)),
                true_label: BlockId(1),
                false_label: BlockId(2),
            },
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.blocks.push(BasicBlock {
            label: BlockId(2),
            instructions: vec![],
            terminator: Terminator::Return(Some(Operand::Const(IrConst::I32(0)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 5;
        // Forced precise: the assertion is the contract, independent of the
        // bisection knob (and serialized on the shared flag lock).
        let _pin =
            crate::test_support::TriStateFlagWindow::new(&HIDDEN_READ_COPY_CHAIN_OVERRIDE, 0);
        let r = compute_live_intervals_with_hidden_reads(&func, &FxHashMap::default());
        let covers = |v: u32, p: u32| {
            r.segments
                .iter()
                .any(|s| s.value_id == v && s.start <= p && p <= s.end)
        };
        assert!(covers(1, 4), "the folded base itself is read at the access");
        for p in 3..=7 {
            assert!(!covers(0, p), "v0 must die at the entry copy, live at {p}");
        }
    }

    /// LIVE-FOLDED-READ-FIRST-DEF: a folded read of a multi-def value defined
    /// LOCALLY before the read is not upward exposed. `v5`'s global first def
    /// is laid out in B1, so the former first-def test called B2's read
    /// upward exposed and made v5 live-in to B2 — and live back to the entry
    /// through B0, where it is not even defined yet.
    #[test]
    fn folded_read_after_a_local_def_of_a_multi_def_value_is_not_live_in() {
        use crate::common::types::AddressSpace;
        let mut func = IrFunction::new("merge".to_string(), IrType::I64, vec![], false);
        // B0 points: v0 = 0, term = 1.
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![Instruction::BinOp {
                dest: Value(0),
                op: IrBinOp::Add,
                lhs: Operand::Const(IrConst::I64(4096)),
                rhs: Operand::Const(IrConst::I64(0)),
                ty: IrType::I64,
            }],
            terminator: Terminator::CondBranch {
                cond: Operand::Value(Value(0)),
                true_label: BlockId(1),
                false_label: BlockId(2),
            },
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        // B1 points: the first def of v5 = 2, term = 3.
        func.blocks.push(BasicBlock {
            label: BlockId(1),
            instructions: vec![Instruction::Copy {
                dest: Value(5),
                src: Operand::Value(Value(0)),
            }],
            terminator: Terminator::Branch(BlockId(3)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        // B2 points: v6 = 4, local def of v5 = 5, GEP = 6, Load = 7, term = 8.
        func.blocks.push(BasicBlock {
            label: BlockId(2),
            instructions: vec![
                Instruction::BinOp {
                    dest: Value(6),
                    op: IrBinOp::Add,
                    lhs: Operand::Value(Value(0)),
                    rhs: Operand::Const(IrConst::I64(64)),
                    ty: IrType::I64,
                },
                Instruction::Copy {
                    dest: Value(5),
                    src: Operand::Value(Value(6)),
                },
                Instruction::GetElementPtr {
                    dest: Value(7),
                    base: Value(5),
                    offset: Operand::Const(IrConst::I64(8)),
                    ty: IrType::Ptr,
                },
                Instruction::Load {
                    dest: Value(8),
                    ptr: Value(7),
                    ty: IrType::I64,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                },
            ],
            terminator: Terminator::Branch(BlockId(3)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.blocks.push(BasicBlock {
            label: BlockId(3),
            instructions: vec![],
            terminator: Terminator::Return(Some(Operand::Value(Value(5)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 9;
        let _pin =
            crate::test_support::TriStateFlagWindow::new(&HIDDEN_READ_COPY_CHAIN_OVERRIDE, 0);
        let r = compute_live_intervals_with_hidden_reads(&func, &FxHashMap::default());
        let covers = |v: u32, p: u32| {
            r.segments
                .iter()
                .any(|s| s.value_id == v && s.start <= p && p <= s.end)
        };
        assert!(covers(5, 7), "the folded base is read at the access");
        assert!(!covers(5, 4), "v5 is dead in B2 before its local def");
        assert!(!covers(5, 1), "v5 must not be live at the end of B0");
    }

    /// A block-entry-live Copy source is not proof that a multi-def
    /// destination's folded index can be omitted at the access. The merge
    /// can select a different source on the other predecessor, while the
    /// unrelated first source remains live for an ordinary use in the merge
    /// block. The destination itself must therefore remain live through the
    /// hidden Load point.
    #[test]
    fn hidden_read_is_not_elided_by_an_unrelated_live_copy_source() {
        use crate::common::types::AddressSpace;
        let mut func = IrFunction::new("copy_index_merge".to_string(), IrType::I64, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::BinOp {
                    dest: Value(0),
                    op: IrBinOp::Add,
                    lhs: Operand::Const(IrConst::I64(4096)),
                    rhs: Operand::Const(IrConst::I64(0)),
                    ty: IrType::I64,
                },
                Instruction::BinOp {
                    dest: Value(1),
                    op: IrBinOp::Add,
                    lhs: Operand::Const(IrConst::I64(7)),
                    rhs: Operand::Const(IrConst::I64(0)),
                    ty: IrType::I64,
                },
                Instruction::BinOp {
                    dest: Value(2),
                    op: IrBinOp::Add,
                    lhs: Operand::Const(IrConst::I64(19)),
                    rhs: Operand::Const(IrConst::I64(0)),
                    ty: IrType::I64,
                },
            ],
            terminator: Terminator::CondBranch {
                cond: Operand::Const(IrConst::I32(1)),
                true_label: BlockId(1),
                false_label: BlockId(2),
            },
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.blocks.push(BasicBlock {
            label: BlockId(1),
            instructions: vec![Instruction::Copy {
                dest: Value(4),
                src: Operand::Value(Value(1)),
            }],
            terminator: Terminator::Branch(BlockId(3)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.blocks.push(BasicBlock {
            label: BlockId(2),
            instructions: vec![Instruction::Copy {
                dest: Value(4),
                src: Operand::Value(Value(2)),
            }],
            terminator: Terminator::Branch(BlockId(3)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        // B3 uses v1 before the folded access. v1 is consequently live-in,
        // but on the B2 path v4 contains v2, not v1. A block-level source
        // liveness check therefore cannot discharge the hidden read.
        func.blocks.push(BasicBlock {
            label: BlockId(3),
            instructions: vec![
                Instruction::BinOp {
                    dest: Value(5),
                    op: IrBinOp::Add,
                    lhs: Operand::Value(Value(1)),
                    rhs: Operand::Const(IrConst::I64(1)),
                    ty: IrType::I64,
                },
                Instruction::GetElementPtr {
                    dest: Value(6),
                    base: Value(0),
                    offset: Operand::Value(Value(4)),
                    ty: IrType::Ptr,
                },
                Instruction::Load {
                    dest: Value(7),
                    ptr: Value(6),
                    ty: IrType::U8,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(7)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 8;

        let mut hidden: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
        hidden.insert(4, vec![6]);
        let r = compute_live_intervals_with_hidden_reads(&func, &hidden);
        let covers = |v: u32, p: u32| {
            r.segments
                .iter()
                .any(|s| s.value_id == v && s.start <= p && p <= s.end)
        };
        // B3 points: ordinary use of v1 = 8, GEP = 9, folded Load = 10.
        assert!(covers(4, 9), "the index is used by the GEP");
        assert!(
            covers(4, 10),
            "the index register must survive until the folded Load"
        );
    }

    /// The precise Copy-web contract (sqlite_varint's reversal loop): a
    /// folded access re-reads the LOOP-CARRIED PHI's own register at the
    /// access, and NOTHING ELSE. The phi-elim entry Copy `v112 = Copy(v163)`
    /// is an ordinary IR instruction: v163's register is read by the COPY,
    /// not by the access, so v163 must NOT be live past the copy. The
    /// pre-PR-precise semantics extended every copy-chain source to the
    /// access point — pinning v163 through the whole loop body (block_gen at
    /// the consumer block + backward dataflow around the backedge), which
    /// forced the initializer into a callee-saved home (+1 push, +1 copy,
    /// sqlite_varint pushes 7->8) and cost expat_xml_scan/stencil5 their
    /// spill counts. The phi dests themselves (v111, v112) MUST stay live to
    /// the accesses — the SIB load/store re-reads their registers there.
    #[test]
    fn hidden_read_does_not_pin_phi_elim_entry_pred_through_the_loop() {
        use crate::common::types::AddressSpace;
        let load = |dest: u32, ptr: u32, ty: IrType| Instruction::Load {
            dest: Value(dest),
            ptr: Value(ptr),
            ty,
            seg_override: AddressSpace::Default,
            volatile: false,
        };
        let mut func = IrFunction::new("varint".to_string(), IrType::I32, vec![], false);
        // Preheader: the widened initializer v163 (the movslq result) and
        // the two loop phis' entry definitions (phi-elim Copies).
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::BinOp {
                    dest: Value(0),
                    op: IrBinOp::Add,
                    lhs: Operand::Const(IrConst::I64(4096)),
                    rhs: Operand::Const(IrConst::I64(8)),
                    ty: IrType::I64,
                },
                Instruction::Cast {
                    dest: Value(3),
                    src: Operand::Value(Value(0)),
                    from_ty: IrType::I32,
                    to_ty: IrType::I64,
                },
                Instruction::Copy {
                    dest: Value(4),
                    src: Operand::Const(IrConst::I64(0)),
                },
                Instruction::Copy {
                    dest: Value(5),
                    src: Operand::Value(Value(3)),
                },
            ],
            terminator: Terminator::Branch(BlockId(1)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        // Loop body: folded GEPs (indices = the phis v4/v5), the accesses,
        // the decrements, and the latch Copies.
        func.blocks.push(BasicBlock {
            label: BlockId(1),
            instructions: vec![
                Instruction::GetElementPtr {
                    dest: Value(6),
                    base: Value(0),
                    offset: Operand::Value(Value(4)),
                    ty: IrType::Ptr,
                },
                load(7, 6, IrType::U8),
                Instruction::GetElementPtr {
                    dest: Value(8),
                    base: Value(0),
                    offset: Operand::Value(Value(5)),
                    ty: IrType::Ptr,
                },
                Instruction::Store {
                    val: Operand::Value(Value(7)),
                    ptr: Value(8),
                    ty: IrType::U8,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                },
                Instruction::BinOp {
                    dest: Value(9),
                    op: IrBinOp::Sub,
                    lhs: Operand::Value(Value(5)),
                    rhs: Operand::Const(IrConst::I64(1)),
                    ty: IrType::I64,
                },
                Instruction::BinOp {
                    dest: Value(10),
                    op: IrBinOp::Add,
                    lhs: Operand::Value(Value(4)),
                    rhs: Operand::Const(IrConst::I64(1)),
                    ty: IrType::I64,
                },
                Instruction::Copy {
                    dest: Value(4),
                    src: Operand::Value(Value(10)),
                },
                Instruction::Copy {
                    dest: Value(5),
                    src: Operand::Value(Value(9)),
                },
                Instruction::Cmp {
                    dest: Value(11),
                    op: crate::ir::reexports::IrCmpOp::Sgt,
                    lhs: Operand::Value(Value(5)),
                    rhs: Operand::Const(IrConst::I64(0)),
                    ty: IrType::I64,
                },
            ],
            terminator: Terminator::CondBranch {
                cond: Operand::Value(Value(11)),
                true_label: BlockId(1),
                false_label: BlockId(2),
            },
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.blocks.push(BasicBlock {
            label: BlockId(2),
            instructions: vec![],
            terminator: Terminator::Return(Some(Operand::Const(IrConst::I32(0)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 12;

        let mut hidden: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
        hidden.insert(4, vec![6]);
        hidden.insert(5, vec![8]);
        // Pin FORCED-PRECISE for this assertion: the outcome is the precise
        // walk contract, which must hold regardless of any bisection env
        // knob; this also serializes the test against the flip windows on
        // the shared backend-flag lock (see test_support::TriStateFlagWindow).
        let _pin =
            crate::test_support::TriStateFlagWindow::new(&HIDDEN_READ_COPY_CHAIN_OVERRIDE, 0);
        let r = compute_live_intervals_with_hidden_reads(&func, &hidden);
        let covers = |r: &LivenessResult, v: u32, p: u32| {
            r.segments
                .iter()
                .any(|s| s.value_id == v && s.start <= p && p <= s.end)
        };
        // Points: B0 0..=4 (term), B1 5..=14 (term), B2 15.
        // GEP v6 at 5, its Load (the access) at 6; GEP v8 at 7, its Store
        // (the access) at 8; latch Copies at 12/13.
        // The phi dests stay live to the accesses (soundness of the fold).
        for p in 5..=6 {
            assert!(covers(&r, 4, p), "up-counter phi v4 must be live at {p}");
        }
        for p in 5..=8 {
            assert!(covers(&r, 5, p), "down-counter phi v5 must be live at {p}");
        }
        // The folded read points feed the phi-coalesce veto.
        assert!(
            r.folded_read_points
                .get(&4)
                .is_some_and(|pts| pts.contains(&6))
        );
        assert!(
            r.folded_read_points
                .get(&5)
                .is_some_and(|pts| pts.contains(&8))
        );
        // THE REGRESSION: the entry pred v163 (v3) must die at the entry
        // Copy (point 3), NOT be pinned through the loop body to the access
        // (point 8) — its register is read by the Copy, not by the access.
        assert!(
            !covers(&r, 3, 8),
            "entry pred v3 must not be live at the folded access"
        );
        assert!(
            !covers(&r, 3, 6),
            "entry pred v3 must not be live inside the loop body"
        );
        // ...but its normal IR liveness to the Copy is intact.
        assert!(covers(&r, 3, 3));
        // The latch sources die at their Copies (their registers are read
        // there), not at the next iteration's accesses.
        assert!(
            !covers(&r, 9, 6),
            "latch source v9 must not wrap to the load"
        );
        assert!(
            !covers(&r, 10, 6),
            "latch source v10 must not wrap to the load"
        );
        // The conservative chain walk (bisection knob) still pins the pred:
        // the model difference is statable, not accidental.
        // Tri-state window: forces the conservative walk for the compute
        // below and restores the previous override state (-1 env-follow)
        // on drop — panic-safe and order-independent under the shared
        // backend-flag lock (see test_support::TriStateFlagWindow).
        let _conservative =
            crate::test_support::TriStateFlagWindow::new(&HIDDEN_READ_COPY_CHAIN_OVERRIDE, 1);
        let conservative = compute_live_intervals_with_hidden_reads(&func, &hidden);
        assert!(
            covers(&conservative, 3, 8),
            "conservative chain walk pins the entry pred at the access"
        );
    }

    /// The COALESCED-shared-home case of the precise contract — the one
    /// place the argument could break, made mechanical. When the phi-elim
    /// entry Copy is coalesced (pred and operand share a home), the RA
    /// keeps a third value out of that home only if the per-value segments
    /// cover `[pred def .. access]` with NO hole. This pins the covering
    /// property directly: the pred dies at the Copy (precise contract) but
    /// its segment TOUCHES the operand's segment there, so every point of
    /// the span is covered by SOME chain member — in BOTH walk modes. The
    /// conservative mode extends the pred to the access (still contiguous,
    /// merely costlier); the precise mode keeps the two-segment union
    /// contiguous by construction. Either way the allocator cannot insert
    /// a third value into the shared home inside the span.
    #[test]
    fn hidden_read_coalesced_home_union_has_no_hole() {
        use crate::common::types::AddressSpace;
        let mut func = IrFunction::new("coalesced".to_string(), IrType::I32, vec![], false);
        // Entry: pred def (v3), the phi-elim entry Copy (v4 = v3), then a
        // folded GEP whose index is the operand v4, and the access (Load).
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::BinOp {
                    dest: Value(3),
                    op: IrBinOp::Add,
                    lhs: Operand::Const(IrConst::I64(4096)),
                    rhs: Operand::Const(IrConst::I64(8)),
                    ty: IrType::I64,
                },
                Instruction::Copy {
                    dest: Value(4),
                    src: Operand::Value(Value(3)),
                },
                Instruction::GetElementPtr {
                    dest: Value(6),
                    base: Value(0),
                    offset: Operand::Value(Value(4)),
                    ty: IrType::Ptr,
                },
                Instruction::Load {
                    dest: Value(7),
                    ptr: Value(6),
                    ty: IrType::U8,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(7)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 8;

        let mut hidden: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
        hidden.insert(4, vec![6]);
        // Pin FORCED-PRECISE for this assertion: the outcome is the precise
        // walk contract, which must hold regardless of any bisection env
        // knob; this also serializes the test against the flip windows on
        // the shared backend-flag lock (see test_support::TriStateFlagWindow).
        let _pin =
            crate::test_support::TriStateFlagWindow::new(&HIDDEN_READ_COPY_CHAIN_OVERRIDE, 0);
        let r = compute_live_intervals_with_hidden_reads(&func, &hidden);
        let covers = |r: &LivenessResult, v: u32, p: u32| {
            r.segments
                .iter()
                .any(|s| s.value_id == v && s.start <= p && p <= s.end)
        };
        // Points: pred def 0, Copy 1, GEP 2, access (Load) 3, Return 4.
        // THE PRECISE CONTRACT: the pred dies at the Copy — its register is
        // read by the Copy, never by the folded access.
        assert!(
            !covers(&r, 3, 3),
            "coalesced pred must not be pinned to the access"
        );
        assert!(!covers(&r, 3, 2));
        assert!(covers(&r, 3, 0), "pred live at its def");
        assert!(covers(&r, 3, 1), "pred live to the Copy that reads it");
        // The operand carries the shared home to the access.
        assert!(covers(&r, 4, 3), "operand live at the hidden read");
        assert!(covers(&r, 4, 2), "operand live at the GEP");
        assert!(covers(&r, 4, 1), "operand live from its def (the Copy)");
        // THE COVERING PROPERTY (the no-hole statement): every point of the
        // span is covered by SOME chain member, so the shared home has no
        // window for a third value anywhere between pred-def and access.
        for p in 0..=3 {
            assert!(
                covers(&r, 3, p) || covers(&r, 4, p),
                "shared home must be covered at point {p} (precise mode)"
            );
        }
        // The same covering property under the conservative chain walk —
        // the model difference is the COST (the pred is pinned to the
        // access), never the contiguity.
        // Tri-state window: forces the conservative walk for the compute
        // below and restores the previous override state (-1 env-follow)
        // on drop — panic-safe and order-independent under the shared
        // backend-flag lock (see test_support::TriStateFlagWindow).
        let _conservative =
            crate::test_support::TriStateFlagWindow::new(&HIDDEN_READ_COPY_CHAIN_OVERRIDE, 1);
        let conservative = compute_live_intervals_with_hidden_reads(&func, &hidden);
        for p in 0..=3 {
            assert!(
                covers(&conservative, 3, p) || covers(&conservative, 4, p),
                "shared home must be covered at point {p} (conservative mode)"
            );
        }
        assert!(
            covers(&conservative, 3, 3),
            "conservative walk pins the pred at the access (the documented cost)"
        );
    }

    /// LCCC-SQLITE-WPS shape: the SIB fold peels `aLoop[nLoop-1]` down to the
    /// U8 load `v1`, whose last IR use (the `nLoop == 2` Cmp) sits in a block
    /// laid out AFTER the access block. Without the hidden read `v1` has a
    /// hole exactly on the folded Load; with it the dataflow keeps `v1` live
    /// from its definition through the access block, and not beyond it.
    #[test]
    fn hidden_read_covers_folded_access_in_a_hole_before_the_last_use() {
        use crate::common::types::AddressSpace;
        use crate::ir::reexports::IrCmpOp;
        let load = |dest: u32, ptr: u32, ty: IrType| Instruction::Load {
            dest: Value(dest),
            ptr: Value(ptr),
            ty,
            seg_override: AddressSpace::Default,
            volatile: false,
        };
        let mut func = IrFunction::new("wps".to_string(), IrType::I32, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::BinOp {
                    dest: Value(0),
                    op: IrBinOp::Add,
                    lhs: Operand::Const(IrConst::I64(4096)),
                    rhs: Operand::Const(IrConst::I64(8)),
                    ty: IrType::I64,
                },
                load(1, 0, IrType::U8),
                Instruction::Cast {
                    dest: Value(2),
                    src: Operand::Value(Value(1)),
                    from_ty: IrType::U8,
                    to_ty: IrType::I32,
                },
            ],
            terminator: Terminator::CondBranch {
                cond: Operand::Value(Value(2)),
                true_label: BlockId(1),
                false_label: BlockId(3),
            },
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.blocks.push(BasicBlock {
            label: BlockId(1),
            instructions: vec![
                Instruction::BinOp {
                    dest: Value(3),
                    op: IrBinOp::Sub,
                    lhs: Operand::Value(Value(2)),
                    rhs: Operand::Const(IrConst::I32(1)),
                    ty: IrType::I32,
                },
                Instruction::BinOp {
                    dest: Value(4),
                    op: IrBinOp::Shl,
                    lhs: Operand::Value(Value(3)),
                    rhs: Operand::Const(IrConst::I64(3)),
                    ty: IrType::I64,
                },
                Instruction::GetElementPtr {
                    dest: Value(5),
                    base: Value(0),
                    offset: Operand::Value(Value(4)),
                    ty: IrType::Ptr,
                },
                load(6, 5, IrType::Ptr),
            ],
            terminator: Terminator::Branch(BlockId(2)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.blocks.push(BasicBlock {
            label: BlockId(2),
            instructions: vec![],
            terminator: Terminator::Return(Some(Operand::Value(Value(6)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.blocks.push(BasicBlock {
            label: BlockId(3),
            instructions: vec![Instruction::Cmp {
                dest: Value(7),
                op: IrCmpOp::Eq,
                lhs: Operand::Value(Value(1)),
                rhs: Operand::Const(IrConst::I8(2)),
                ty: IrType::U8,
            }],
            terminator: Terminator::Return(Some(Operand::Value(Value(7)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 8;

        // Points: B0 0..=3, B1 4..=8 (folded Load of v6 at 7), B2 9, B3 10..=11.
        let covers = |r: &LivenessResult, v: u32, p: u32| {
            r.segments
                .iter()
                .any(|s| s.value_id == v && s.start <= p && p <= s.end)
        };
        let plain = compute_live_intervals(&func);
        assert!(
            !covers(&plain, 1, 7),
            "precondition: IR liveness has a hole"
        );
        assert!(covers(&plain, 1, 10));

        let mut hidden: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
        hidden.insert(1, vec![5]);
        // Pin FORCED-PRECISE for this assertion: the outcome is the precise
        // walk contract, which must hold regardless of any bisection env
        // knob; this also serializes the test against the flip windows on
        // the shared backend-flag lock (see test_support::TriStateFlagWindow).
        let _pin =
            crate::test_support::TriStateFlagWindow::new(&HIDDEN_READ_COPY_CHAIN_OVERRIDE, 0);
        let r = compute_live_intervals_with_hidden_reads(&func, &hidden);
        for p in 1..=7 {
            assert!(covers(&r, 1, p), "v1 must be live at {p}");
        }
        assert!(covers(&r, 1, 10), "the IR use keeps its coverage");
        // The access block's live-in envelope runs to its terminator (8);
        // the successor B2, reached only after the access, stays a hole.
        assert!(!covers(&r, 1, 9), "no coverage past the access block");
        assert_eq!(
            r.folded_read_points.get(&1).map(|v| v.contains(&7)),
            Some(true)
        );
        let iv = r.intervals.iter().find(|iv| iv.value_id == 1).unwrap();
        assert!(iv.start <= 1 && iv.end >= 10);
    }

    /// One asm statement around which `v0` is live: the call points of the
    /// function are those of the statement.
    fn call_points_of_asm(asm: &AsmShape) -> usize {
        let mut func = IrFunction::new("test".to_string(), IrType::I32, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::BinOp {
                    dest: Value(0),
                    op: IrBinOp::Add,
                    lhs: Operand::Const(IrConst::I32(1)),
                    rhs: Operand::Const(IrConst::I32(2)),
                    ty: IrType::I32,
                },
                Instruction::InlineAsm {
                    template: "nop".to_string(),
                    outputs: asm.outputs.clone(),
                    inputs: asm.inputs.clone(),
                    clobbers: asm.clobbers.clone(),
                    operand_types: asm.types.clone(),
                    goto_labels: vec![],
                    input_symbols: asm.symbols.clone(),
                    seg_overrides: vec![],
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(0)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 8;
        compute_live_intervals(&func).call_points.len()
    }

    /// The operand lists of one asm statement, as lowering writes them: the
    /// read half of every `+` output first among the inputs.
    struct AsmShape {
        outputs: Vec<(String, Value, Option<String>)>,
        inputs: Vec<(String, Operand, Option<String>)>,
        clobbers: Vec<String>,
        types: Vec<IrType>,
        symbols: Vec<Option<String>>,
    }

    /// `outputs` and `inputs` as `(constraint, value id)`; an input with the
    /// id 0 is the symbol `sym`.  64-bit operands, `cc` and `memory` clobbered.
    fn asm_shape(outputs: &[(&str, u32)], inputs: &[(&str, u32)]) -> AsmShape {
        AsmShape {
            outputs: outputs
                .iter()
                .map(|(c, v)| (c.to_string(), Value(*v), None))
                .collect(),
            inputs: inputs
                .iter()
                .map(|(c, v)| (c.to_string(), Operand::Value(Value(*v)), None))
                .collect(),
            clobbers: vec!["cc".to_string(), "memory".to_string()],
            types: vec![IrType::I64; outputs.len() + inputs.len()],
            symbols: inputs
                .iter()
                .map(|(_, v)| (*v == 0).then(|| "sym".to_string()))
                .collect(),
        }
    }

    fn staged(asm: &AsmShape) -> Option<usize> {
        x86_64_asm_stages_in_fixed_scratch(
            &asm.outputs,
            &asm.inputs,
            &asm.clobbers,
            &asm.types,
            &asm.symbols,
        )
    }

    /// An asm whose registers the allocator cannot name is a call point:
    /// three operands reach `%rsi` in the scratch order, a register clobber
    /// shifts the order, and a single-register or SSE operand is outside it.
    #[test]
    fn test_inline_asm_with_operands_is_call_point() {
        let with = |mut asm: AsmShape, change: &dyn Fn(&mut AsmShape)| {
            change(&mut asm);
            asm
        };
        for (what, asm) in [
            (
                "three staged operands",
                asm_shape(&[("=r", 1)], &[("r", 2), ("r", 3)]),
            ),
            (
                "a register clobber",
                with(asm_shape(&[("=r", 1)], &[]), &|a| {
                    a.clobbers.push("rcx".to_string());
                }),
            ),
            (
                "an operand bound to a register",
                asm_shape(&[("=a", 1)], &[]),
            ),
            ("a register variable", asm_shape(&[], &[("{r10}", 2)])),
            ("a named tie", asm_shape(&[("=r", 1)], &[("[out]", 2)])),
            (
                "an SSE operand",
                with(asm_shape(&[("=x", 1)], &[]), &|a| {
                    a.types = vec![IrType::F64]
                }),
            ),
            (
                "a floating-point value in a general register",
                with(asm_shape(&[("=r", 1)], &[]), &|a| {
                    a.types = vec![IrType::F64]
                }),
            ),
            (
                "a 128-bit operand",
                with(asm_shape(&[("=r", 1)], &[]), &|a| {
                    a.types = vec![IrType::I128]
                }),
            ),
        ] {
            assert_eq!(staged(&asm), None, "{what}");
            assert_eq!(call_points_of_asm(&asm), 1, "{what}");
        }
    }

    /// x86-64: at most two operands staged in registers of the emitter's
    /// choice take `%rcx` and `%rdx`, which hold no value across an
    /// instruction.  Such a statement destroys nothing the allocator owns --
    /// the kernel's per-CPU accessors, atomics and `preempt_count` updates
    /// are all of this shape.
    #[test]
    fn x86_64_asm_staged_in_the_fixed_scratch_is_no_call_point() {
        for (what, asm, want) in [
            // movq %gs:var(%rip), %reg
            ("this_cpu_read", asm_shape(&[("=r", 1)], &[("m", 0)]), 1),
            // addl %reg, %gs:var(%rip): the variable is addressed by name,
            // through the output and through its read half.
            (
                "this_cpu_add",
                asm_shape(&[("+m", 1)], &[("m", 0), ("ri", 2)]),
                1,
            ),
            // lock incl (%reg): one register for the output and its read half.
            ("atomic_inc", asm_shape(&[("+m", 1)], &[("m", 1)]), 1),
            (
                "xadd",
                asm_shape(&[("+r", 1), ("+m", 2)], &[("r", 1), ("m", 2)]),
                2,
            ),
            (
                "xchg",
                asm_shape(&[("=r", 1), ("+m", 2)], &[("m", 2), ("0", 3)]),
                2,
            ),
            ("one output", asm_shape(&[("=rm", 1)], &[]), 1),
            ("one input", asm_shape(&[], &[("q", 2)]), 1),
            (
                "a condition code",
                asm_shape(&[("=@ccc", 1)], &[("m", 2)]),
                2,
            ),
            ("nothing staged", asm_shape(&[], &[("i", 0)]), 0),
        ] {
            assert_eq!(staged(&asm), Some(want), "{what}");
            assert_eq!(call_points_of_asm(&asm), 0, "{what}");
        }
        // A constant behind an immediate-only constraint is printed.
        let mut bit = asm_shape(&[("+m", 1)], &[("m", 1), ("r", 2), ("i", 3)]);
        bit.inputs[2].1 = Operand::Const(IrConst::I64(7));
        assert_eq!(staged(&bit), Some(2));
        // The same constant behind `ri` may still be given a register.
        bit.inputs[2].0 = "ri".to_string();
        assert_eq!(staged(&bit), None);
    }

    /// The scratch orders of the other targets begin with registers their
    /// allocators hand out: the same statement stays a call point there.
    #[test]
    fn asm_staging_is_a_call_point_off_x86_64() {
        use crate::backend::elf::{EM_386, EM_AARCH64, EM_RISCV};
        let asm = asm_shape(&[("=r", 1)], &[("m", 2)]);
        for machine in [EM_386, EM_AARCH64, EM_RISCV] {
            crate::common::types::set_target_elf_machine(machine);
            assert_eq!(staged(&asm), None, "e_machine {machine}");
            assert_eq!(call_points_of_asm(&asm), 1, "e_machine {machine}");
        }
        crate::common::types::set_target_elf_machine(crate::backend::elf::EM_X86_64);
        assert_eq!(staged(&asm), Some(2));
    }

    #[test]
    fn test_empty_inline_asm_barrier_not_call_point() {
        let mut func = IrFunction::new("test".to_string(), IrType::I32, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::BinOp {
                    dest: Value(0),
                    op: IrBinOp::Add,
                    lhs: Operand::Const(IrConst::I32(1)),
                    rhs: Operand::Const(IrConst::I32(2)),
                    ty: IrType::I32,
                },
                Instruction::InlineAsm {
                    template: String::new(),
                    outputs: vec![],
                    inputs: vec![],
                    clobbers: vec!["memory".to_string()],
                    operand_types: vec![],
                    goto_labels: vec![],
                    input_symbols: vec![],
                    seg_overrides: vec![],
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(0)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 1;

        let result = compute_live_intervals(&func);
        assert!(
            result.call_points.is_empty(),
            "Empty inline asm barriers should NOT be call points"
        );
    }

    #[test]
    fn test_empty_template_asm_with_memory_operand_is_not_call_point() {
        // `asm volatile("" : "+m"(x))` carries a read-write memory operand, so
        // the old "any operand makes it a call point" rule spilled every live
        // value across the barrier. The template is what reaches the
        // assembler, and an empty one emits nothing: no register dies.
        let mut func = IrFunction::new("test".to_string(), IrType::I32, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::BinOp {
                    dest: Value(0),
                    op: IrBinOp::Add,
                    lhs: Operand::Const(IrConst::I32(1)),
                    rhs: Operand::Const(IrConst::I32(2)),
                    ty: IrType::I32,
                },
                Instruction::InlineAsm {
                    template: "\n\t".to_string(),
                    outputs: vec![("+m".to_string(), Value(1), None)],
                    inputs: vec![("m".to_string(), Operand::Value(Value(2)), None)],
                    clobbers: vec!["memory".to_string()],
                    operand_types: vec![IrType::I64, IrType::I64],
                    goto_labels: vec![],
                    input_symbols: vec![],
                    seg_overrides: vec![],
                },
                Instruction::BinOp {
                    dest: Value(3),
                    op: IrBinOp::Add,
                    lhs: Operand::Value(Value(0)),
                    rhs: Operand::Value(Value(1)),
                    ty: IrType::I32,
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(3)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 4;

        let result = compute_live_intervals(&func);
        assert!(
            result.call_points.is_empty(),
            "an empty template cannot clobber a register: {:?}",
            result.call_points
        );
        // The same operands with a real instruction are staged: in the fixed
        // scratch on x86-64 (two registers at most, so still no call point),
        // in registers the allocator owns elsewhere.
        let mut with_body = func.clone();
        for inst in &mut with_body.blocks[0].instructions {
            if let Instruction::InlineAsm { template, .. } = inst {
                *template = "nop".to_string();
            }
        }
        assert!(compute_live_intervals(&with_body).call_points.is_empty());
        crate::common::types::set_target_elf_machine(crate::backend::elf::EM_AARCH64);
        let elsewhere = compute_live_intervals(&with_body);
        crate::common::types::set_target_elf_machine(crate::backend::elf::EM_X86_64);
        assert!(
            !elsewhere.call_points.is_empty(),
            "a non-empty template with operands stays a call point off x86-64"
        );
        // A third staged operand reaches a register the allocator owns.
        for inst in &mut with_body.blocks[0].instructions {
            if let Instruction::InlineAsm {
                inputs,
                operand_types,
                input_symbols,
                ..
            } = inst
            {
                for id in [5, 6] {
                    inputs.push(("r".to_string(), Operand::Value(Value(id)), None));
                    operand_types.push(IrType::I64);
                    input_symbols.push(None);
                }
            }
        }
        assert!(
            !compute_live_intervals(&with_body).call_points.is_empty(),
            "three staged operands are a call point"
        );
    }

    /// The register-effect contract shared with the emitter: an empty
    /// template is register-inert only when every operand is memory-only or
    /// immediate-only. A register operand is staged even when nothing is
    /// assembled (`"+d"(y)` loads %rdx), so it keeps the statement a call
    /// point; before this contract a value homed in %rdx across
    /// `asm("" : "+d"(y))` was overwritten by the staging move.
    #[test]
    fn test_empty_template_asm_register_operands_stay_call_points() {
        fn asm(template: &str, outs: &[&str], ins: &[&str], goto: bool) -> Instruction {
            Instruction::InlineAsm {
                template: template.to_string(),
                outputs: outs
                    .iter()
                    .enumerate()
                    .map(|(i, c)| (c.to_string(), Value(i as u32), None))
                    .collect(),
                inputs: ins
                    .iter()
                    .enumerate()
                    .map(|(i, c)| (c.to_string(), Operand::Value(Value(10 + i as u32)), None))
                    .collect(),
                clobbers: vec!["memory".to_string()],
                operand_types: vec![IrType::I32; outs.len() + ins.len()],
                goto_labels: if goto {
                    vec![("l".to_string(), BlockId(1))]
                } else {
                    vec![]
                },
                input_symbols: vec![None; ins.len()],
                seg_overrides: vec![],
            }
        }
        // An operand bound to a register, or to another register file: a
        // call point on every target.
        let register_bound: &[(&[&str], &[&str])] = &[
            (&["+d"], &[]),
            (&["+c"], &[]),
            (&["=a"], &[]),
            (&[], &["S"]),
            (&[], &["D"]),
            (&["={rdx}"], &[]),
            (&["=x"], &[]),
            (&["+{mm0}"], &[]),
        ];
        for (outs, ins) in register_bound {
            assert!(
                instruction_is_call_point(&asm("", outs, ins, false)),
                "an empty template still stages {outs:?} {ins:?}"
            );
        }
        // A register of the emitter's choice: staged all the same, on x86-64
        // in the fixed scratch (`x86_64_asm_stages_in_fixed_scratch`), which
        // is no call point; a call point where the scratch order starts with
        // a register the allocator hands out.
        let emitter_choice: &[(&[&str], &[&str])] = &[
            (&["+r"], &[]),
            (&["=r"], &["0"]),
            (&["+m"], &["0"]),
            (&["+rm"], &[]),
            (&["=g"], &[]),
            (&["+m"], &["r"]),
        ];
        for (outs, ins) in emitter_choice {
            assert!(
                !instruction_is_call_point(&asm("", outs, ins, false)),
                "x86-64 stages {outs:?} {ins:?} in the fixed scratch"
            );
        }
        crate::common::types::set_target_elf_machine(crate::backend::elf::EM_RISCV);
        let elsewhere: Vec<bool> = emitter_choice
            .iter()
            .map(|(outs, ins)| instruction_is_call_point(&asm("", outs, ins, false)))
            .collect();
        crate::common::types::set_target_elf_machine(crate::backend::elf::EM_X86_64);
        assert!(
            elsewhere.iter().all(|&call| call),
            "an empty template still stages a register off x86-64: {elsewhere:?}"
        );
        let inert: &[(&[&str], &[&str])] = &[
            (&["+m"], &[]),
            (&["=m"], &["m"]),
            (&["+o"], &["V"]),
            (&["=&m"], &["i"]),
            (&[], &["n"]),
        ];
        for (outs, ins) in inert {
            assert!(
                !instruction_is_call_point(&asm(" ;\n\t", outs, ins, false)),
                "memory/immediate operands under an empty template: {outs:?} {ins:?}"
            );
            // Controls: with a real instruction, or with goto labels, the
            // operands are staged -- a call point wherever the allocator owns
            // the scratch registers (x86-64 stages these in the fixed scratch).
            crate::common::types::set_target_elf_machine(crate::backend::elf::EM_AARCH64);
            let staged = [
                instruction_is_call_point(&asm("nop", outs, ins, false)),
                instruction_is_call_point(&asm("", outs, ins, true)),
                !instruction_is_call_point(&asm(" ;\n\t", outs, ins, false)),
            ];
            crate::common::types::set_target_elf_machine(crate::backend::elf::EM_X86_64);
            assert_eq!(staged, [true; 3], "{outs:?} {ins:?}");
        }
        // Dialect alternatives that are empty in both dialects assemble to
        // nothing; a non-empty alternative does not.  (i686 has the dialects
        // and an allocator that owns the scratch registers.)
        crate::common::types::set_target_elf_machine(crate::backend::elf::EM_386);
        let dialects = [
            !instruction_is_call_point(&asm("{|}", &["+m"], &[], false)),
            instruction_is_call_point(&asm("{nop|nop}", &["+m"], &[], false)),
        ];
        crate::common::types::set_target_elf_machine(crate::backend::elf::EM_X86_64);
        assert_eq!(dialects, [true; 2]);
        assert!(!instruction_is_call_point(&asm("{|}", &["+m"], &[], false)));
    }

    /// A static key (`asm/jump_label.h`): a `nop`, a table entry, and two
    /// immediates the entry is built from.  No register is staged and none
    /// is clobbered, with the goto label or without.
    #[test]
    fn test_asm_with_immediate_inputs_only_is_no_call_point() {
        fn asm(
            inputs: Vec<(&str, Operand, Option<&str>)>,
            clobbers: &[&str],
            goto: bool,
        ) -> Instruction {
            Instruction::InlineAsm {
                template: "1: nop\n.quad %c0 + %c1 - .".to_string(),
                outputs: vec![],
                operand_types: vec![IrType::I64; inputs.len()],
                input_symbols: inputs
                    .iter()
                    .map(|(_, _, s)| s.map(str::to_string))
                    .collect(),
                inputs: inputs
                    .into_iter()
                    .map(|(c, op, _)| (c.to_string(), op, None))
                    .collect(),
                clobbers: clobbers.iter().map(|c| c.to_string()).collect(),
                goto_labels: if goto {
                    vec![("l_yes".to_string(), BlockId(1))]
                } else {
                    vec![]
                },
                seg_overrides: vec![],
            }
        }
        let zero = Operand::Const(IrConst::I64(0));
        let value = Operand::Value(Value(7));
        for goto in [false, true] {
            // `"i"(&key)` after its symbol was resolved, and `"i"(branch)`.
            assert!(!instruction_is_call_point(&asm(
                vec![("i", zero, Some("key")), ("i", zero, None)],
                &[],
                goto
            )));
            assert!(!instruction_is_call_point(&asm(
                vec![("n", zero, None)],
                &["cc", "memory"],
                goto
            )));
            // A register in the clobber list is a call point everywhere.
            assert!(instruction_is_call_point(&asm(
                vec![("i", zero, Some("key"))],
                &["rax"],
                goto
            )));
            // What still takes a register: an immediate constraint whose
            // operand is a value (no immediate yet), one register operand
            // beside the immediates, a constraint that admits an immediate
            // among others.  One register is the fixed scratch on x86-64 and
            // no call point; it is one wherever the allocator owns the first
            // scratch register.
            let staged = [
                asm(vec![("i", value, None)], &[], goto),
                asm(
                    vec![("i", zero, Some("key")), ("r", value, None)],
                    &[],
                    goto,
                ),
                asm(vec![("ri", zero, None)], &[], goto),
            ];
            for statement in &staged {
                assert!(!instruction_is_call_point(statement), "{statement:?}");
            }
            crate::common::types::set_target_elf_machine(crate::backend::elf::EM_AARCH64);
            let elsewhere: Vec<bool> = staged.iter().map(instruction_is_call_point).collect();
            crate::common::types::set_target_elf_machine(crate::backend::elf::EM_X86_64);
            assert!(elsewhere.iter().all(|&call| call), "{elsewhere:?}");
        }
    }

    #[test]
    fn test_inline_asm_gpr_clobber_is_call_point() {
        let mut func = IrFunction::new("test".to_string(), IrType::I32, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::BinOp {
                    dest: Value(0),
                    op: IrBinOp::Add,
                    lhs: Operand::Const(IrConst::I32(1)),
                    rhs: Operand::Const(IrConst::I32(2)),
                    ty: IrType::I32,
                },
                Instruction::InlineAsm {
                    template: "syscall".to_string(),
                    outputs: vec![],
                    inputs: vec![],
                    clobbers: vec!["rcx".to_string(), "r11".to_string(), "memory".to_string()],
                    operand_types: vec![],
                    goto_labels: vec![],
                    input_symbols: vec![],
                    seg_overrides: vec![],
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(0)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 1;

        let result = compute_live_intervals(&func);
        assert!(
            !result.call_points.is_empty(),
            "InlineAsm that clobbers GPRs must be a call point"
        );
    }

    #[test]
    fn binop_address_fold_extends_base_through_load() {
        let mut func = IrFunction::new("binop_gep_liveness".to_string(), IrType::U8, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::ParamRef {
                    dest: Value(0),
                    param_idx: 0,
                    ty: IrType::Ptr,
                },
                Instruction::BinOp {
                    dest: Value(1),
                    op: IrBinOp::Add,
                    lhs: Operand::Value(Value(0)),
                    rhs: Operand::Const(IrConst::I64(4)),
                    ty: IrType::Ptr,
                },
                Instruction::Load {
                    volatile: false,
                    dest: Value(2),
                    ptr: Value(1),
                    ty: IrType::U8,
                    seg_override: crate::common::types::AddressSpace::Default,
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(2)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 3;

        let result = compute_live_intervals(&func);
        let base = result.intervals.iter().find(|iv| iv.value_id == 0).unwrap();
        assert!(base.end >= 2, "base ended before folded Load: {base:?}");
    }

    /// A phi reads each incoming on its predecessor EDGE. b0 -> b1(header:
    /// v1 = phi[v10 from b0, v2 from b2]) -> b2(latch: v2 = v1 + 2) -> b1,
    /// exit b3. The back-edge value v2 is defined in the latch, so it must
    /// not be live anywhere in the preheader b0 (gen'ing phi operands at
    /// the header made it live-in there and live-out of b0, back to the
    /// entry); the preheader value v10 dies on the b0 -> b1 edge and must
    /// not be live through the latch b2 (it was carried around the loop).
    #[test]
    fn phi_incomings_are_live_only_on_their_edges() {
        let add = |d: u32, a: u32, k: i64| Instruction::BinOp {
            dest: Value(d),
            op: IrBinOp::Add,
            lhs: Operand::Value(Value(a)),
            rhs: Operand::Const(IrConst::I64(k)),
            ty: IrType::I64,
        };
        let mut func = IrFunction::new("phi_edges".to_string(), IrType::I64, vec![], false);
        let block = |l: u32, instructions: Vec<Instruction>, terminator: Terminator| BasicBlock {
            label: BlockId(l),
            instructions,
            terminator,
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        };
        func.blocks = vec![
            block(
                0,
                vec![
                    Instruction::ParamRef {
                        dest: Value(0),
                        param_idx: 0,
                        ty: IrType::I64,
                    },
                    add(10, 0, 1),
                ],
                Terminator::Branch(BlockId(1)),
            ),
            block(
                1,
                vec![
                    Instruction::Phi {
                        dest: Value(1),
                        ty: IrType::I64,
                        incoming: vec![
                            (Operand::Value(Value(10)), BlockId(0)),
                            (Operand::Value(Value(2)), BlockId(2)),
                        ],
                    },
                    add(3, 1, 1),
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(Value(3)),
                    true_label: BlockId(2),
                    false_label: BlockId(3),
                },
            ),
            block(2, vec![add(2, 1, 2)], Terminator::Branch(BlockId(1))),
            block(
                3,
                vec![],
                Terminator::Return(Some(Operand::Value(Value(1)))),
            ),
        ];
        func.next_value_id = 11;

        let r = compute_live_intervals(&func);
        let overlaps = |vid: u32, b: usize| {
            r.segments.iter().any(|iv| {
                iv.value_id == vid && iv.start <= r.block_ends[b] && iv.end >= r.block_starts[b]
            })
        };
        assert!(
            !overlaps(2, 0),
            "back-edge v2 live in the preheader: {:?}",
            r.segments
        );
        assert!(
            !overlaps(10, 2),
            "preheader v10 live in the latch: {:?}",
            r.segments
        );
        // The edges themselves stay covered: v10 to the end of b0, v2 to the
        // end of the latch (where phi elimination places the edge copies).
        assert!(
            r.segments
                .iter()
                .any(|iv| iv.value_id == 10 && iv.end >= r.block_ends[0])
        );
        assert!(
            r.segments
                .iter()
                .any(|iv| iv.value_id == 2 && iv.end >= r.block_ends[2])
        );
    }

    #[test]
    fn no_values_still_reports_per_block_loop_depth() {
        let mut func = IrFunction::new("empty".to_string(), IrType::Void, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![],
            terminator: Terminator::Return(None),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 0;
        let result = compute_live_intervals(&func);
        assert!(result.intervals.is_empty());
        assert_eq!(result.block_loop_depth.len(), 1);
        assert_eq!(result.block_loop_depth[0], 0);
        assert_eq!(result.block_starts.len(), 1);
        assert_eq!(result.block_ends.len(), 1);
    }

    #[test]
    fn loop_depth_single_back_edge() {
        let succs = vec![vec![1], vec![2], vec![1, 3], vec![]];
        let preds = invert_cfg(&succs, 4);
        let back = find_back_edges(&succs, 4);
        let d = compute_loop_depth(&preds, &back, 4);
        assert_eq!(d[0], 0);
        assert_eq!(d[1], 1);
        assert_eq!(d[2], 1);
        assert_eq!(d[3], 0);
    }

    #[test]
    fn loop_depth_two_latches_not_double_counted() {
        let succs = vec![vec![1, 2], vec![0], vec![0]];
        let preds = invert_cfg(&succs, 3);
        let back = find_back_edges(&succs, 3);
        let d = compute_loop_depth(&preds, &back, 3);
        assert_eq!(d[0], 1, "header double-counted: {d:?}");
        assert_eq!(d[1], 1, "{d:?}");
        assert_eq!(d[2], 1, "{d:?}");
    }

    #[test]
    fn loop_depth_nested() {
        let succs = vec![vec![1], vec![2, 3], vec![1], vec![0]];
        let preds = invert_cfg(&succs, 4);
        let back = find_back_edges(&succs, 4);
        let d = compute_loop_depth(&preds, &back, 4);
        assert_eq!(d[0], 1, "{d:?}");
        assert!(d[1] >= 2, "inner header should be nested: {d:?}");
        assert!(d[2] >= 2, "inner latch should be nested: {d:?}");
        assert_eq!(d[3], 1, "{d:?}");
    }

    #[test]
    fn bitset_transfer_function() {
        let mut gen_set = BitSet::new(80);
        let mut kill = BitSet::new(80);
        let mut out = BitSet::new(80);
        let mut live_in = BitSet::new(80);
        gen_set.insert(1);
        gen_set.insert(70);
        kill.insert(2);
        out.insert(2);
        out.insert(3);
        assert!(live_in.assign_gen_union_out_minus_kill(&gen_set, &out, &kill));
        assert!(live_in.contains(1));
        assert!(live_in.contains(70));
        assert!(!live_in.contains(2), "killed");
        assert!(live_in.contains(3));
        assert!(!live_in.assign_gen_union_out_minus_kill(&gen_set, &out, &kill));
    }

    #[test]
    fn dataflow_propagates_through_long_chain() {
        let n = 80;
        let mut succs = vec![Vec::new(); n];
        for i in 0..n - 1 {
            succs[i].push(i + 1);
        }
        let preds = invert_cfg(&succs, n);
        let (_, post) = analyze_forward_cfg(&succs, n);

        let mut gen_set: Vec<BitSet> = (0..n).map(|_| BitSet::new(1)).collect();
        let kill: Vec<BitSet> = (0..n).map(|_| BitSet::new(1)).collect();
        gen_set[n - 1].insert(0);
        let mut kill0 = BitSet::new(1);
        kill0.insert(0);
        let mut kill = kill;
        kill[0] = kill0;

        let (live_in, live_out) =
            run_backward_dataflow(n, 1, &succs, &preds, &post, &gen_set, &kill);
        assert!(!live_in[0].contains(0), "def kills upward exposure");
        for i in 1..n {
            assert!(live_in[i].contains(0), "live_in[{i}] missing");
        }
        for i in 0..n - 1 {
            assert!(live_out[i].contains(0), "live_out[{i}] missing");
        }
    }

    #[test]
    fn diamond_hole_does_not_cover_dead_arm() {
        // B0: v0 = 1; condbr c, B2, B1
        // B1: call(); br B3          ← v0 is dead here
        // B2: v1 = v0 + 1; br B3
        // B3: ret v1
        //
        // Fat interval covers B1 (layout hole). Segments must not.
        let mut func = IrFunction::new("diamond".to_string(), IrType::I32, vec![], false);
        func.blocks = vec![
            BasicBlock {
                label: BlockId(0),
                instructions: vec![
                    Instruction::Copy {
                        dest: Value(0),
                        src: Operand::Const(IrConst::I32(1)),
                    },
                    Instruction::Copy {
                        dest: Value(3),
                        src: Operand::Const(IrConst::I32(1)),
                    },
                ],
                terminator: Terminator::CondBranch {
                    cond: Operand::Value(Value(3)),
                    true_label: BlockId(2),
                    false_label: BlockId(1),
                },
                source_spans: Vec::new(),
                source_inline_ids: Vec::new(),
            },
            BasicBlock {
                label: BlockId(1),
                instructions: vec![Instruction::Call {
                    func: "puts".to_string(),
                    info: empty_call_info(None),
                }],
                terminator: Terminator::Branch(BlockId(3)),
                source_spans: Vec::new(),
                source_inline_ids: Vec::new(),
            },
            BasicBlock {
                label: BlockId(2),
                instructions: vec![Instruction::BinOp {
                    dest: Value(1),
                    op: IrBinOp::Add,
                    lhs: Operand::Value(Value(0)),
                    rhs: Operand::Const(IrConst::I32(1)),
                    ty: IrType::I32,
                }],
                terminator: Terminator::Branch(BlockId(3)),
                source_spans: Vec::new(),
                source_inline_ids: Vec::new(),
            },
            BasicBlock {
                label: BlockId(3),
                instructions: vec![],
                terminator: Terminator::Return(Some(Operand::Value(Value(1)))),
                source_spans: Vec::new(),
                source_inline_ids: Vec::new(),
            },
        ];
        func.next_value_id = 4;

        let result = compute_live_intervals(&func);
        assert_eq!(result.block_starts.len(), 4);
        assert!(!result.call_points.is_empty(), "B1 call must be recorded");

        let b1_lo = result.block_starts[1];
        let b1_hi = result.block_ends[1];
        let covers_b1 = result
            .segments
            .iter()
            .any(|iv| iv.value_id == 0 && iv.start <= b1_hi && b1_lo <= iv.end);
        assert!(
            !covers_b1,
            "v0 segment must hole the dead call arm: segs={:?}",
            result
                .segments
                .iter()
                .filter(|iv| iv.value_id == 0)
                .collect::<Vec<_>>()
        );
        assert!(
            !result.live_across_any_call(0),
            "v0 must be caller-saved-eligible"
        );

        // Fat interval still spans the layout hole (Part 1 iv_map contract).
        let fat = result.fat_interval(0).unwrap();
        assert!(
            fat.0 <= b1_lo && fat.1 >= b1_lo,
            "fat interval must remain conservative: {fat:?}"
        );
    }

    /// A phi-eliminated loop-carried value that is re-defined AND read in
    /// the latch block while being live-in to and live-out of nothing there
    /// (the rotated `while ((op < oend) & endSignal)` shape of zstd's
    /// HUF_decompress4X2). The segment builder must cover [copy, read] in
    /// that block; a hole there let the register allocator reuse the
    /// value's register between the copy and the compare (preboot ZSTD
    /// "compressed data is corrupt" on non-BMI2 CPUs).
    #[test]
    fn latch_block_redef_and_read_is_covered() {
        // block 0: v0 = 1; br 1
        // block 1: v1 = v0 & v9; condbr v1 -> 2 / 3        (header)
        // block 2: v2 = call(); v0 = v2 (copy); v3 = v0 & v9; condbr v3 -> 2 / 3
        // block 3: ret v9
        let mut func = IrFunction::new("latch".to_string(), IrType::I32, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::Copy {
                    dest: Value(9),
                    src: Operand::Const(IrConst::I32(1)),
                },
                Instruction::Copy {
                    dest: Value(0),
                    src: Operand::Const(IrConst::I32(1)),
                },
            ],
            terminator: Terminator::Branch(BlockId(1)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.blocks.push(BasicBlock {
            label: BlockId(1),
            instructions: vec![Instruction::BinOp {
                dest: Value(1),
                op: IrBinOp::And,
                lhs: Operand::Value(Value(0)),
                rhs: Operand::Value(Value(9)),
                ty: IrType::I32,
            }],
            terminator: Terminator::CondBranch {
                cond: Operand::Value(Value(1)),
                true_label: BlockId(2),
                false_label: BlockId(3),
            },
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.blocks.push(BasicBlock {
            label: BlockId(2),
            instructions: vec![
                Instruction::Call {
                    func: "reload".to_string(),
                    info: empty_call_info(Some(Value(2))),
                },
                Instruction::Copy {
                    dest: Value(0),
                    src: Operand::Value(Value(2)),
                },
                Instruction::BinOp {
                    dest: Value(3),
                    op: IrBinOp::And,
                    lhs: Operand::Value(Value(0)),
                    rhs: Operand::Value(Value(9)),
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
        func.blocks.push(BasicBlock {
            label: BlockId(3),
            instructions: vec![],
            terminator: Terminator::Return(Some(Operand::Value(Value(9)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 10;

        let result = compute_live_intervals(&func);
        let b2_lo = result.block_starts[2];
        // Points in block 2: call = b2_lo, copy = b2_lo+1, and = b2_lo+2.
        let copy_pt = b2_lo + 1;
        let read_pt = b2_lo + 2;
        let segs: Vec<(u32, u32)> = result
            .segments
            .iter()
            .filter(|iv| iv.value_id == 0)
            .map(|iv| (iv.start, iv.end))
            .collect();
        assert!(
            segs.iter().any(|&(s, e)| s <= copy_pt && read_pt <= e),
            "v0 must be covered from the latch copy to the rotated read: segs={segs:?}"
        );
        // And the hole before the copy is real: v0 is dead across the call.
        assert!(
            !segs.iter().any(|&(s, e)| s <= b2_lo && b2_lo <= e),
            "v0 must not be live at the latch call: segs={segs:?}"
        );
    }

    #[test]
    fn one_fat_interval_per_value() {
        let mut func = IrFunction::new("uniq".to_string(), IrType::I32, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![Instruction::Copy {
                dest: Value(0),
                src: Operand::Const(IrConst::I32(1)),
            }],
            terminator: Terminator::Return(Some(Operand::Value(Value(0)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 1;
        let result = compute_live_intervals(&func);
        let n = result
            .intervals
            .iter()
            .filter(|iv| iv.value_id == 0)
            .count();
        assert_eq!(n, 1, "{:?}", result.intervals);
    }

    #[test]
    fn const_gep_base_does_not_pin_phi_elim_entry_pred_through_the_loop() {
        use crate::common::types::AddressSpace;
        use crate::ir::reexports::BasicBlock;

        let mut func = IrFunction::new("list_walk".to_string(), IrType::U64, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::ParamRef {
                    dest: Value(0),
                    param_idx: 0,
                    ty: IrType::Ptr,
                },
                Instruction::Copy {
                    dest: Value(1),
                    src: Operand::Value(Value(0)),
                },
            ],
            terminator: Terminator::Branch(BlockId(1)),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.blocks.push(BasicBlock {
            label: BlockId(1),
            instructions: vec![
                Instruction::GetElementPtr {
                    dest: Value(2),
                    base: Value(1),
                    offset: Operand::Const(IrConst::I64(8)),
                    ty: IrType::Ptr,
                },
                Instruction::Load {
                    dest: Value(3),
                    ptr: Value(2),
                    ty: IrType::U64,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                },
                Instruction::Load {
                    dest: Value(4),
                    ptr: Value(1),
                    ty: IrType::Ptr,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                },
                Instruction::Copy {
                    dest: Value(1),
                    src: Operand::Value(Value(4)),
                },
                Instruction::Cmp {
                    dest: Value(5),
                    op: crate::ir::reexports::IrCmpOp::Ne,
                    lhs: Operand::Value(Value(1)),
                    rhs: Operand::Const(IrConst::I64(0)),
                    ty: IrType::Ptr,
                },
            ],
            terminator: Terminator::CondBranch {
                cond: Operand::Value(Value(5)),
                true_label: BlockId(1),
                false_label: BlockId(2),
            },
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.blocks.push(BasicBlock {
            label: BlockId(2),
            instructions: vec![],
            terminator: Terminator::Return(Some(Operand::Value(Value(3)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 6;

        let covers = |r: &LivenessResult, v: u32, p: u32| {
            r.segments
                .iter()
                .any(|s| s.value_id == v && s.start <= p && p <= s.end)
        };
        {
            let _pin =
                crate::test_support::TriStateFlagWindow::new(&HIDDEN_READ_COPY_CHAIN_OVERRIDE, 0);
            let r = compute_live_intervals(&func);
            assert!(
                covers(&r, 1, 4),
                "loop-carried base v1 must cover the folded load"
            );
            assert!(
                !covers(&r, 0, 4),
                "entry ParamRef v0 must die at the preheader Copy, not span the loop"
            );
            assert!(
                !covers(&r, 4, 4),
                "latch load v4 must die at the latch Copy, not wrap to the top of the loop"
            );
        }
        {
            let _conservative =
                crate::test_support::TriStateFlagWindow::new(&HIDDEN_READ_COPY_CHAIN_OVERRIDE, 1);
            let r = compute_live_intervals(&func);
            assert!(
                covers(&r, 0, 4),
                "conservative chain walk pins the entry pred to the folded GEP load"
            );
        }
    }
}

#[cfg(test)]
mod program_point_capacity_tests {
    use super::checked_program_point_count;

    #[test]
    fn endpoints_reserve_the_undefined_sentinel_and_never_saturate() {
        assert_eq!(checked_program_point_count([]), Some(0));
        assert_eq!(checked_program_point_count([0, 2]), Some(4));
        assert_eq!(
            checked_program_point_count([u32::MAX as usize - 2]),
            Some(u32::MAX - 1)
        );
        assert_eq!(checked_program_point_count([u32::MAX as usize - 1]), None);
        assert_eq!(
            checked_program_point_count([u32::MAX as usize - 2, 0]),
            None
        );
        assert_eq!(checked_program_point_count([usize::MAX]), None);
    }
}

#[cfg(test)]
mod returns_twice_tests {
    use super::is_returns_twice_call;
    use crate::ir::reexports::{CallInfo, Instruction};

    /// The list is GCC's `special_function_p`: the underscore prefixes are
    /// dropped for `setjmp`/`sigsetjmp` only, the other three match as
    /// spelled, and nothing else — `longjmp` does not return at all.
    #[test]
    fn the_names_are_the_ones_gcc_marks_returns_twice() {
        let call = |name: &str| Instruction::Call {
            func: name.into(),
            info: CallInfo::default(),
        };
        for name in [
            "setjmp",
            "_setjmp",
            "__setjmp",
            "sigsetjmp",
            "_sigsetjmp",
            "__sigsetjmp",
            "savectx",
            "vfork",
            "getcontext",
        ] {
            assert!(is_returns_twice_call(&call(name)), "{name}");
        }
        for name in [
            "longjmp",
            "___setjmp",
            "setjmp_",
            "_vfork",
            "__getcontext",
            "setcontext",
            "swapcontext",
            "fork",
        ] {
            assert!(!is_returns_twice_call(&call(name)), "{name}");
        }
    }
}

#[cfg(test)]
mod trampoline_clobber_tests {
    use super::instruction_is_call_point;
    use crate::ir::reexports::{Instruction, Operand, Value};

    #[test]
    fn trampoline_staging_clobbers_but_reading_a_chain_does_not() {
        assert!(instruction_is_call_point(&Instruction::InitTrampoline {
            buffer: Value(1),
            chain: Operand::Value(Value(2)),
            func: "nested".into(),
        }));
        assert!(!instruction_is_call_point(&Instruction::GetStaticChain {
            dest: Value(3),
        }));
    }

    /// `__builtin_apply` performs a real `call *%r11` and stages its
    /// operands through `%r10`/`%r11`; `__builtin_setjmp` stages its
    /// buffer through `%r11`. Both are lowered entirely outside the IR
    /// call model, so the keep-set scan and the allocator's call-clobber
    /// model must treat them as call points, or values homed across them
    /// are silently clobbered.
    #[test]
    fn builtin_apply_and_setjmp_are_call_points() {
        use crate::ir::intrinsics::IntrinsicOp;
        let apply = Instruction::Intrinsic {
            dest: None,
            op: IntrinsicOp::DoBuiltinApply,
            dest_ptr: None,
            args: Vec::new(),
        };
        let setjmp = Instruction::Intrinsic {
            dest: None,
            op: IntrinsicOp::BuiltinSetjmp,
            dest_ptr: None,
            args: Vec::new(),
        };
        assert!(instruction_is_call_point(&apply), "{apply:?}");
        assert!(instruction_is_call_point(&setjmp), "{setjmp:?}");
        // A non-call intrinsic stays a non-call point.
        let fence = Instruction::Intrinsic {
            dest: None,
            op: IntrinsicOp::RestoreApplyResult,
            dest_ptr: None,
            args: Vec::new(),
        };
        assert!(!instruction_is_call_point(&fence), "{fence:?}");
    }
}

#[cfg(test)]
mod copy_redef_segment_split_tests {
    use super::{collect_copy_redef_eligible_values, compute_live_intervals};
    use crate::common::types::IrType;
    use crate::ir::intrinsics::IntrinsicOp;
    use crate::ir::reexports::{
        AtomicOrdering, BasicBlock, BlockId, Instruction, IrBinOp, IrConst, IrFunction, Operand,
        Terminator, Value,
    };

    #[test]
    fn scalar_copy_redef_stays_contiguous_while_vector_splits() {
        let mk_loop = |is_vec: bool| {
            let mut f = IrFunction::new("copy_redef_split".into(), IrType::Void, vec![], false);
            let pre_inst = if is_vec {
                Instruction::Intrinsic {
                    dest: Some(Value(1)),
                    op: IntrinsicOp::VecZeroI32x4,
                    dest_ptr: None,
                    args: vec![],
                }
            } else {
                Instruction::Copy {
                    dest: Value(1),
                    src: Operand::Const(IrConst::I64(0)),
                }
            };
            let step_inst = if is_vec {
                Instruction::Intrinsic {
                    dest: Some(Value(2)),
                    op: IntrinsicOp::VecAddI32x4,
                    dest_ptr: None,
                    args: vec![Operand::Value(Value(1)), Operand::Value(Value(1))],
                }
            } else {
                Instruction::BinOp {
                    dest: Value(2),
                    op: IrBinOp::Add,
                    lhs: Operand::Value(Value(1)),
                    rhs: Operand::Const(IrConst::I64(1)),
                    ty: IrType::U64,
                }
            };
            let extra_inst = if is_vec {
                Instruction::Intrinsic {
                    dest: Some(Value(3)),
                    op: IntrinsicOp::VecXorI32x4,
                    dest_ptr: None,
                    args: vec![Operand::Value(Value(2)), Operand::Value(Value(2))],
                }
            } else {
                Instruction::BinOp {
                    dest: Value(3),
                    op: IrBinOp::Xor,
                    lhs: Operand::Value(Value(2)),
                    rhs: Operand::Const(IrConst::I64(7)),
                    ty: IrType::U64,
                }
            };
            f.blocks.push(BasicBlock {
                label: BlockId(0),
                instructions: vec![pre_inst],
                terminator: Terminator::Branch(BlockId(1)),
                source_spans: vec![],
                source_inline_ids: vec![],
            });
            f.blocks.push(BasicBlock {
                label: BlockId(1),
                instructions: vec![
                    step_inst,
                    extra_inst,
                    Instruction::Copy {
                        dest: Value(1),
                        src: Operand::Value(Value(3)),
                    },
                ],
                terminator: Terminator::CondBranch {
                    cond: Operand::Const(IrConst::I8(1)),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
                source_spans: vec![],
                source_inline_ids: vec![],
            });
            f.blocks.push(BasicBlock {
                label: BlockId(2),
                instructions: vec![],
                terminator: Terminator::Return(None),
                source_spans: vec![],
                source_inline_ids: vec![],
            });
            f.next_value_id = 4;
            compute_live_intervals(&f)
                .segments
                .into_iter()
                .filter(|s| s.value_id == 1)
                .map(|s| (s.start, s.end))
                .collect::<Vec<_>>()
        };

        // Block 0: pt 0 (def v1), pt 1 (Branch).
        // Block 1: pt 2 (reads v1), pt 3 (extra), pt 4 (Copy redef v1), pt 5 (CondBranch).
        // Scalar U64 stays contiguous across [0, 5]; vector VecAddI32x4 splits [0, 2] and [4, 5].
        assert_eq!(mk_loop(false), vec![(0, 5)]);
        assert_eq!(mk_loop(true), vec![(0, 2), (4, 5)]);

        let mut f_i128 = IrFunction::new("i128_copy_redef".into(), IrType::Void, vec![], false);
        f_i128.next_value_id = 15;
        f_i128.blocks = vec![BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::AtomicLoad {
                    dest: Value(10),
                    ptr: Operand::Value(Value(0)),
                    ty: IrType::I128,
                    ordering: AtomicOrdering::SeqCst,
                },
                Instruction::VaArg {
                    dest: Value(11),
                    va_list_ptr: Value(1),
                    result_ty: IrType::U128,
                },
                Instruction::AtomicCmpxchg {
                    dest: Value(12),
                    ptr: Operand::Value(Value(0)),
                    expected: Operand::Value(Value(10)),
                    desired: Operand::Value(Value(11)),
                    ty: IrType::I128,
                    success_ordering: AtomicOrdering::SeqCst,
                    failure_ordering: AtomicOrdering::SeqCst,
                    returns_bool: true,
                },
                Instruction::Copy {
                    dest: Value(13),
                    src: Operand::Value(Value(10)),
                },
                Instruction::Copy {
                    dest: Value(14),
                    src: Operand::Value(Value(12)),
                },
            ],
            terminator: Terminator::Return(None),
            source_spans: vec![],
            source_inline_ids: vec![],
        }];
        let elig = collect_copy_redef_eligible_values(&f_i128);
        assert!(elig.contains(&10));
        assert!(elig.contains(&11));
        assert!(!elig.contains(&12));
        assert!(elig.contains(&13));
        assert!(!elig.contains(&14));
    }
}
