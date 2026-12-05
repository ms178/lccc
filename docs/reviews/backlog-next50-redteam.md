# Bounded library folds: design and adverse-case review

This is an engineering review, not external approval or an assertion that the
optimizer is defect-free. The [ledger](backlog-next50-ledger.md) lists the 50
rules delivered in merged PR #1232. The [compact outcome](../../engineering/evidence/backlog-next50/README.md)
links the final hosted run; transient repair logs and repeated measurements are
not maintained in the source tree.

## Why this design

- **Post-inline IR placement** exposes literal/offset facts without deleting
  source argument evaluation. A separate pass supports an actual disable
  control and leaves full-result literal comparison policy unchanged.
- **Sparse unique definitions**, checked native-width offsets and a 64-edge
  bound avoid trusting cached maximum IDs, narrowing casts or arbitrary phi
  facts. A global pointer fixed point was rejected: there was no demonstrated
  benefit justifying its invalidation and dominance complexity.
- **Transactional rewriting** allocates fresh IDs through
  `sound_next_value_id()`, refuses exhaustion and preserves source/inline
  provenance. Stale/high cached-ID regressions protect against both collisions
  and source-sized accidental allocations.
- **Bounded source work:** substring folding uses a linear prefix table;
  accept/reject searches use a 256-byte membership table. Repeated-prefix and
  exhaustive small-word tests prevent accidental quadratic algorithms.
- **Exact ABI and permissions:** spelling alone is insufficient. Aggregate,
  vector/F128, variadic, fastcall and regparm mismatches refuse. Replacement
  calls need separate synthesis permission, including public libc dependencies.
  Explicit builtin spelling does not override that policy.
- **Full values are not predicates:** zero-only equality/length rewrites require
  every surviving observation to be an integer comparison with zero. Returns,
  casts, copies, stores, phis and ordered comparisons refuse. One-byte ordering
  uses unsigned-byte promotion; sign equivalence does not permit changing an
  observable nonzero `strncmp` magnitude.
- **Exact writes and I/O:** copies preserve extent, padding and destination/end
  pointers. Formatting is limited to a percent-free literal, literal `%s` or
  `%c`; bounded output preserves the untruncated return count. Zero-element
  I/O retains argument effects and stream state. Removing `free(NULL)` also
  proves its lowering-generated dummy result unused.

## Correctness seams repaired

**i686 scratch homes.** GDB traced ECX being overwritten by pointer staging
following a late spill. Final allocation now recomputes emission hazards after
all home changes, demoting whole copy/applied-phi classes to a monotone fixpoint.
One scan is insufficient: evicting a destination can create another staging
write. Tests cover cascades, birth exemptions, block-entry live-ins, phi classes,
idempotence and target isolation. Disabling GVN or library folding would have
hidden the defect rather than repaired it.

**Object images and provenance.** Internal binary128 is not an x87 byte image.
F128/LongDouble and segment-overridden target-independent proofs refuse.
Scalar/vector/intrinsic images observe memory at their producer rather than a
later consumer. Duplicate SSA IDs invalidate the whole definition-dependent
snapshot: dropping only one ambiguous fact can hide aliasing writes to another
object. The iterative provenance walk handles cycles without host recursion;
100,000-node constrained-stack tests and exhaustive small graphs remain in the
unit suite. Its separate helper-model timing was not a whole-compiler speedup.

## Expansion and performance boundaries

Normal/size limits are 16/four bytes, with 8/4-byte x86-64/i686 chunks and byte
accesses elsewhere. Larger windows were not adopted without evidence. Local
budget experiments exposed layout-sensitive regressions even for unchanged
calls; aligned follow-ups did not justify changing production alignment or
discarding the adverse samples from the run record.

Cross-target function text generally shrank, but eight-byte equality grew on
AArch64/RISC-V; Os keeps the call. Cross execution establishes semantics, not
native ARM/RISC-V profitability. Original short ROI workloads and their separate
duration variants are not interchangeable binaries. The merged campaign did
not establish an attributable application-level improvement.

## Durable adversarial coverage

- Positive values and exact buffers, all unsigned-byte pairs, high/converted
  needles, zero/full-value observers and evaluated argument effects.
- Protected pages around exact equality/copy/output ranges, every mismatch
  position and zero-byte output; complete destination-page and source checks.
- Native libc differential tests plus four-target O0/O2/Os/disabled controls.
  Freestanding cross helpers are not full libc oracles.
- One compound compiled mutation detected by all 60 witnesses, covering the
  50 groups. This is not 50 independent mutant builds or exhaustive defect
  coverage.
- Optimized GDB breakpoint/caller/exit and decoded frame checks were performed.
  No objtool, pahole, PMU or physical 14700KF result was claimed.
- CI receipt transport refuses incomplete chunk sets and checks the combined
  annotation budget. A green publisher step alone is not receipt completeness.

Raw new runs belong in ignored scratch or hosted artifacts. Source retains
regression mechanisms and concise current conclusions, not duplicate JSON.
