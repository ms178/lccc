# Bounded library folds: delivered scope

Merged [PR #1232](https://github.com/ms178/lccc/pull/1232) added **50 distinct
bounded library rules**, grouped into 60 fixtures. This was separate from the
preceding 25-effect batch. Neither aliases, target widths, assertions nor
benchmark repetitions count as new rules; MB-44 and GP-18 remain open.

The durable [rule ledger](../docs/reviews/backlog-next50-ledger.md) names each
transformation and its refusal controls. The [design review](../docs/reviews/backlog-next50-redteam.md)
explains the safety boundaries. A [compact merged outcome](evidence/backlog-next50/README.md)
links the exact final hosted run. Intermediate campaign receipts are no longer
copied into the source tree.

## Implementation boundaries

`library_fold` runs at the post-inline library-fold point at optimizing levels.
`CCC_DISABLE_PASSES=library_fold` is the same-source control. It preserves O0
and the older literal comparison pass's conservative nonzero `strncmp` policy.

Facts require unique literal/copy/native-width offset definitions, checked
arithmetic and bounds at every intermediate pointer. Each call needs both its
library permission and exact ABI/prototype. Replacement `strlen`/`strchr` calls
need independent synthesis permission. Original argument evaluation remains.

The 16-byte normal / four-byte size budgets bound expansion. x86-64/i686 use
at most 8/4-byte unaligned chunks; other targets use bytes. These are bounded
choices, not universal hardware-optimal thresholds. Larger/dynamic scans,
general formatting and native non-x86 profitability remain separate work.

The campaign also repaired i686 late scratch-home legality and target-independent
object-image proofs. Those fixes have durable regressions rather than a growing
archive of failure logs.

## Method for continued MB-44 / GP-18 work

1. Reproduce a gap on current main; historical rankings and missing-builtin
   inventories are hypotheses, not new work to count automatically.
2. Choose bounded transformations with independent semantic oracles, refusal
   cases, side-effect/permission checks and same-source disabled controls.
3. Separate generated-program time from compiler work and static instruction
   counts. Preserve all samples in the run artifact, including noisy/adverse
   results; keep only concise current findings in Git.
4. Use exact requested comparator releases. Never relabel an old measurement
   when a pin changes. Native/QEMU correctness is not native cross-ISA speed.
5. Use fastbuild and 8 GiB swap, targeted local checks and exact-head hosted CI;
   keep a replayable latest-main-to-head patch outside tracked source artifacts.

## Source review

The original implementation reviewed LLVM `SimplifyLibCalls.cpp` at
`5befb05ad26cfc78fb4c2f0094c6fa1f8bf7a5fb` and GCC `gimple-fold.cc` at
`4f76e6b8a24153d1a93a7c7441c3a08bdc5c2bb3`. They informed alternatives and
boundary analysis; they are not test results or proof of optimality.
