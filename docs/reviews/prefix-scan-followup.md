# Prefix-scan follow-up: critical-path and admission review

Work after merged PR #1226 (main `28ee1530b810b3dafca206de0ab4538513a8fe49`).
Status: **investigation in progress**, not a completed performance claim or
independent engineering approval. This review records decisions and measured
alternatives rather than asserting that every compiler function is optimal.

## Starting evidence and priorities

The preceding complete exact-vendor experiment had 30 rows on AMD EPYC 7763.
LCCC beat GCC 16.2 in 25, Clang 23.1.6 in 16, and ICX 2026.2.1 in 14. All five
eight-element rows lost to GCC on that host. Local Intel results differed.
Those results require a cost/critical-path investigation, not another blanket
claim that four lanes or a lower cutoff wins everywhere.

The current scan's carried dependency is `combine -> final-lane shuffle`.
Local prefixes are independent of the incoming carry. An alternative can
shuffle the **local** total first, then update carry and output independently.
It adds one packed arithmetic instruction but removes the shuffle from the
loop-carried cycle. This is an experiment, not yet the chosen production plan.

The current vector header also retests a positive rounded trip count on entry,
even though the entry guard already proves at least two groups. A one-block
latch-tested vector loop could remove that test and simplify SSA. Exit values
must be the post-body IV/carry, not the header values. Generated tails must
remain excluded from the original-header worklist.

Additional candidates, each requiring separate proof and negative controls:

- Subtractive scans: `seed - sum(prefix)`, **not** a reassociated subtraction
  tree, and never `input - accumulator`.
- Exclusive AND: preserve an all-ones identity; zero-filled shifts alone are
  wrong. Compare identity-mask and shifted-prefix formulations before choosing.
- Short-trip and alias setup: distinguish entry work, register pressure,
  native compiler layout and same-assembler experimental layout.
- Wider/unrolled scans: do not hoist a later group's load past an earlier
  store without expanding the dependence-distance proof. More lanes are not
  automatically more throughput.

## Pinned GCC/LLVM source research

`docs/performance/scan-followup/source-manifest.json` records exact revisions,
blob IDs, SHA-256 and permalinks for 17 retrieved files. This is a **relevant
source inventory and targeted review**, not a claim to have audited every
GCC/Clang source file. No GCC/LLVM implementation code is copied into LCCC.

Initial reviewed sections:

| Source | Relevant finding | Consequence |
|---|---|---|
| GCC `tree-vect-stmts.cc:7639–7823,7950–8265` | OpenMP scan matching is structurally separate; identity padding, exclusive output and inclusive carry have distinct roles. | Do not treat every observed prefix as an ordinary reduction; exclusive AND needs explicit identity handling. |
| GCC `tree-vect-loop.cc:4533–4720` | Profitability includes prologue/epilogue costs and caps unrolling by legal dependence width. | Measure entry/setup and preserve group scheduling before expanding width. |
| GCC `tree-vect-data-refs.cc:420–536` | Reordering grouped accesses requires a scalar-order proof; dependence distances bound VF and statement copying. | A future unroll must not inherit the old 16-byte guard without proof. |
| LLVM `IVDescriptors.cpp:552–690` | Varying-address intermediate reduction stores are rejected; noncommutative recurrences require the recurrence on the left. | Retain the explicit scan matcher and operand-order checks for subtraction. |
| LLVM `LoopVectorize.cpp:6954–7077` | Entry checks and exit work affect profitability; its documented approximation omits epilogue cost. | Measure actual emitted loops, not just arithmetic instruction counts. |

The remaining retrieved legality, VPlan, pattern and ISA files provide an
indexed review queue; downloading them is not counted as reading every line.

## Validation contract

- Only targeted local validation; GitHub CI is the delivery gate.
- All LCCC/lccc-ld builds use **fastbuild**, explicitly `LCCC_SWAP_SIZE=4G`,
  bounded to one build job on this host. Baseline production build passed.
- Restore exact GCC 16.2 from the reviewed repository tag cache. Exact Clang
  23.1.6 release fetch was attempted; the sandbox rejects its asset redirect.
  Cached Clang 23.1.5 is assembly/debug assistance only, not the comparator.
  Hosted exact-vendor installation must fetch/use 23.1.6 and authenticated
  latest ICX 2026.2. No silent substitution.
- ICX's documented stencil miscompile remains excluded by owner-approved
  policy, not counted as an ICX correctness pass. Integer scan comparisons
  remain independently checksum-gated.
- Test lane algebra, SSA live-outs, transactional rejection, all trip/tail
  boundaries, overlap directions, guard pages, signed/unsigned widths,
  unsupported order/effects, x86 SSE2/VEX and AArch64 NEON; i686/RV64 remain
  independently checked scalar targets.
- Compare paired, pinned-CPU raw samples, include losses, and separate compiler
  checkpoints, pass ablation and assembly-only experiments.
- Retain `ms178-1.patch` plus head-named archives outside Git after validated
  checkpoints. Rebase on current main and verify patch application at delivery.
