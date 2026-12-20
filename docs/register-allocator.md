---
layout: doc
title: Register Allocator
description: Current linear-scan register allocator.
prev_page:
  title: Architecture
  url: /docs/architecture
next_page:
  title: Optimization Passes
  url: /docs/optimization-passes
---

**Engineering index:** [`engineering/subsystems/register-allocation.md`](https://github.com/ms178/lccc/blob/main/engineering/subsystems/register-allocation.md) · backlog [`engineering/agent/BACKLOG.md`](https://github.com/ms178/lccc/blob/main/engineering/agent/BACKLOG.md)

# Register Allocator
{:.doc-subtitle}
Production RA is a **policy-heavy linear scan** with hole-aware segment
interference, a Tier-2 graph colorer for the eligible subset, and allocator-
owned accumulator/ABI assignments.

**Canonical write-up:** [`engineering/subsystems/register-allocation.md`](https://github.com/ms178/lccc/blob/main/engineering/subsystems/register-allocation.md). Work items: [`engineering/agent/BACKLOG.md`](https://github.com/ms178/lccc/blob/main/engineering/agent/BACKLOG.md). Negative-results ledger: [`engineering/DECISIONS.md`](https://github.com/ms178/lccc/blob/main/engineering/DECISIONS.md). Measurements: [`engineering/evidence/workloads/gzip-zlib-expat.md`](https://github.com/ms178/lccc/blob/main/engineering/evidence/workloads/gzip-zlib-expat.md).

## Modules

| File | Role |
|------|------|
| `src/backend/regalloc.rs` | Policy: eligibility, copy/phi coalescing, call-arg waves, i686 hazards, XMM/NEON, loop-pin, segment-aware scan wiring |
| `src/backend/live_range.rs` | `LinearScanAllocator`, eviction modes, hints, PGO weights (`enable_splitting` is the RA-06 stub gate) |
| `src/backend/liveness.rs` | Worklist dataflow producing fat `intervals` **and** hole-aware `segments` |
| `src/backend/split_ranges.rs` | IR pre-pass: call-split, loop-transparent split (use-rewriting, phi-safe) |
| `src/backend/stack_layout/` | Homes for **unallocated** values; `graph_coloring.rs` colors stack slots (Tier 2) |

## Algorithm (short)

1. Optional `split_ranges` IR rewrite (fail-closed volatile allocas).
2. Liveness: envelopes + segments. **Interference is decided on hole-aware
   segments** (`segments_conflict`), with the fat model as fallback;
   coalesce leaders use the member union; empty segments fall back safely.
3. Copy-group coalescing (pairwise-disjoint) + phi latch coalescing.
4. **Phase 1** linear scan on callee-saved for spanning values, with
   hot-loop use-site depth seeding and precise `[start,end)` occupancy
   spans (`run_with_seed`).
5. **Phase 2** caller-saved in constraint waves (`call_arg_regs`, indirect
   target, i686 `%ecx`/`%edx`, then leftover), waves cannot alias.
6. **Phase 2f residual fill**: segment coloring fills holes in
   already-saved callee registers without eviction (default-on, ranked:
   multi-piece values first, pressure-gated).
7. **Tier-2 graph coloring** (production default, `CCC_NO_TIER2_GRAPH`)
   for the eligible subset; copy/phi/multi-def/asm webs stay on the scan.
8. i686 2d/2e; AArch64 loop-pin; XMM/NEON second class.

Default eviction is **mode 3** (hotter incoming, victim next-use after
incoming end). Mode 5 (exchange) regressed gzip as a default and stays
opt-in.

### Whole-web hot-loop promotion

After the x86 allocation waves and before residual segment fill, missed
loop-phi owners may take an already-held callee-saved register from colder
non-loop holders. This is available on **i686 and x86-64**; the independent
AArch64 loop-pin policy remains. Costs include every member removed by
whole-copy-web eviction, even members outside the incoming interval, with
saturating sums and deterministic tie breaks. Loop-pair and ABI-hinted holders
are protected; unknown coverage declines. No caller-saved register is promoted
to an ABI-preserved one and no reserved register is added to the pool.

`CCC_NO_HOT_WEB_STEAL` disables the x86 phase; `CCC_HOT_WEB_STEAL=N` caps its
successful promotions (default 3). See
[`SCALAR-FACTS.md`](../engineering/llvm-missed/SCALAR-FACTS.md) for the safety boundaries,
negative tests and measurement scope.

### Spill cost model

Two distinct currencies coexist, and the difference is deliberate:

| quantity | definition | used by |
|----------|------------|---------|
| `priority` | `(Σ_uses pgo_weight) × 10^min(max_loop_depth, 4)` | modes 1–3, worklist ordering |
| `spill_cost_at(pos)` | `(Σ_{use > pos} 10^min(depth(block(use)),4) × pgo(use)) × cost_boost` | mode 6 |

`priority` is a **global, single-scalar** estimate: the loop weight is the
maximum depth over the def block and all use sites, applied uniformly to
every use. A range with one inner-loop use is therefore priced like a range
with twenty. `spill_cost_at` is the **position-relative, per-use-frequency**
model that GCC (`REG_FREQ_FROM_BB`) and LLVM (`MachineBlockFrequencyInfo`)
both use: each use is weighted by its own block, and uses at or before the
scan position are excluded because they are sunk cost — they were already
served from a register.

Backing storage on `LiveRange`: `use_weights` (parallel to `uses`) and
`suffix_cost` (suffix sums, so the query is a binary search plus one index).
`cost_boost` is the policy multiplier for reads that are invisible in the IR
use chain (folded SIB indices, GEP bases folded into addressing, coalesce
leaders); `regalloc.rs`'s three `bump_*_priority` helpers maintain it
alongside `priority`.

**Compatibility contract.** When `use_weights` is empty — hand-built unit
test ranges, synthetic vector intervals, Phase-2b span ranges — every
accessor degrades to the unit-weight count, so `remaining_cost(pos)` equals
the historical `future_uses(pos)` pointwise. `set_uses` clears any stale
cost table so a replaced use list can never be mis-priced by a leftover
parallel array.

**Mode 6** keeps every soundness guard of mode 3 (steal-safety, never evict
an ABI-hinted value, victim's next use strictly past `incoming.end`) and
changes only the currency. It is opt-in pending a measured win; see
`../engineering/journal/2026-09-W1.md` §2.1 for
the exact measurement plan and the guard-rails (gzip and the Adler DO8 loop
are where the previous eviction experiments died).

The position-relative order also subsumes the twice-reverted
"zero-future-use dead victim" experiments. Those failed because they bolted
a special case onto an unchanged *global* order; under a consistent
position-relative order a dead victim is simply the cheapest one, and the
profitability guard is expressed in the same currency as the ranking.

### Loop-spanning ranges (RA-PRESSURE-1/2)

A range whose envelope covers a whole back-edge-derived loop extent is a
**span**: a coalesced phi web or a long-lived value that holds a register
across the entire body. Three mechanisms price their registers against the
body's block-local work, in admission order:

1. **Invariant demotion** (knob-independent). A span with *no read inside
   any loop it spans* (`span_has_in_loop_use == false`, only trusted when
   `mark_loop_spanning` measured it — `span_marked`) is pure loss to keep
   in a register when spans alone could saturate the pool
   (`total_spans >= available_regs.len()`): every reload is outside the
   loop. It is admitted straight to memory; the pre-header and latch
   materializations fold into the spill slot.
2. **Admission cap** (`loop_span_reserve`, 0 disables). When spans
   outnumber the registers left after the reserve, a span is demoted at
   admission iff it passes the shared demotion core plus the two
   admission-only gates. The **core** is `!span_recurrence`, folded in-loop
   reads stay homed (`span_exposed_uses >= span_in_loop_uses`; spilling
   destroys the memory-operand fold and stages the base before every use),
   and under structural auto-arming the remaining weighted cost is
   `<= MAX_SPAN_REMCOST` (100). The admission-only gates are
   `span_exposed_uses <= 2` (latency-exposed in-loop reads per pass —
   memory-operand folding removes the instruction but not the store-to-load
   forwarding latency) and remaining weighted use below the bar built from
   the loop's shorts (`span_cost_bar`). Under the cap a span may take a free
   register but never evicts.
3. **Span-pressure valve** (RA-PRESSURE-2, knob-independent). When a
   *non-span* range arrives at an exhausted pool, it may evict an active
   span that is steal-safe, passes the same demotion core at the incoming's
   start (`!span_recurrence`, folded in-loop reads keep their home,
   structural-auto-arming remaining cost `<= MAX_SPAN_REMCOST`), and has at
   most `MAX_VALVE_SPAN_FUTURE_USES` (2) remaining use points — fewest
   future uses first, ties to the farthest next use (Braun–Hack MIN). The
   valve has one position-aware relief on that core (PERF-03): a
   `slot_operand_only` span
   (every use folds into a compare/FP operand with zero reload
   instructions) with exactly one remaining use and remaining weighted cost
   at most the incoming's is evictable even above `MAX_SPAN_REMCOST`. That
   restores `fannkuch`'s pre-fix register layout (byte-identical binary)
   without admitting hotter or multi-use slot-only spans that change
   `gzip_longest_match` or `zlib_ng_huffman_heap`. The
   valve does **not** reapply the admission-only exposed-read ceiling or
   cost bar: both were measured as perturbations on `zlib_ng_huffman_heap`
   (full parity: 2.10 % slower, p=1.94e-05, `huffman_merge` 210/61 ->
   213/59; the exposed-cap variant `fcm`: 2.48 % slower, p=0.00022; the
   bar-only variant `fmb`: 0.61 % slower, p=0.029) with no hot stack
   reduction. This is the position-aware form of the cap: spans are demoted
   exactly where short-range pressure is real, never wholesale, and the
   eviction stops itself once the freed registers reach steady-state
   turnover.

**Recurrence** (`span_recurrence`) is the discriminator that separates the
shapes the cap and valve may demote: a web is recurrence-carried when some
non-phi member's defining instruction consumes another member of the same
web (`acc2 = Add(acc1, …)` — arith_loop's accumulators, sha256's a..h
schedule). Demoting such a web puts the spill store→reload on the carried
dependence chain itself (measured +9.7% arith_loop, +16% sha256 at reserve
3). A web whose members are all defined from non-member values
(chacha20's state words: the body computes through fresh block-local SSA
versions; the web only carries the latch result) amortizes demotion across
independent chains.

Measured (2026-09-08, paired A/B, min/5): chacha20 −13%, sha256 −4.9%,
fannkuch −4.2%, spectral −3.3%, crc32 −2.0%, adler32 −1.1%, arith −0.7%,
memcmp/expat/matmul flat.

### Reserved registers

The ABI **static-chain** register (`%r10` on x86-64, `%ecx` on i686) is
removed from every allocatable pool in functions that contain a
`SetStaticChain`, because that instruction writes the register directly with
no IR dest — nothing else tells the scan it is redefined before the call.
Functions with only `GetStaticChain` are unaffected. See
`reserve_static_chain_reg` in `stack_layout/regalloc_helpers.rs`.

`CCC_VERIFY_REGALLOC=1` hard-verifies segment interference, final
assignments, and eviction occupancy history over a corpus.

## Interface (not frozen)

```rust
pub struct RegAllocConfig {
    pub available_regs: Vec<PhysReg>,
    pub caller_saved_regs: Vec<PhysReg>,
    pub call_arg_regs: Vec<PhysReg>,
    pub indirect_target_regs: Vec<PhysReg>,
    pub allow_inline_asm_regalloc: bool,
    pub xmm_regs: Vec<PhysReg>,
    pub never_materialized: FxHashSet<u32>,
    pub folded_index_uses: FxHashMap<u32, Vec<u32>>, // AArch64 only
}
```

## Open RA work (top of the catalog)

1. **RA-06 reload-at-next-use + in-place splitting** — the #1 gap (3–5×
   spill traffic); the scan still demotes whole lifetimes.
2. **RA-01/02** — gzip `longest_match` remat + IV homes.
3. **RA-01b** — marching-pointer recurrence homes (nbody stack refs).
4. **RA-03** — adler prefix-sum reassociation shape.

## Screening vs GCC (2026-08-25)

See the root `README.md` performance table for the canonical numbers;
kernel-level per-function counts come from `scripts/kernel_count.py` and
the Godbolt oracle (`scripts/godbolt.py`). gzip CRC is a **win** (0.86×);
adler (1.63×) is the tracked RA-06 gap.
