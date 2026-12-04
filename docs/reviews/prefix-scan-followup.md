# Prefix-scan follow-up: critical-path and admission review

Work after merged PR #1226 (main `28ee1530b810b3dafca206de0ab4538513a8fe49`).
Status: **compiler checkpoint `60a69910` validated**, with 28 successful hosted
checks and 3 intentional skips. Additional research-trigger/tooling changes
await their own head checks. This is a measured, bounded review, not independent
engineering approval or a claim that every compiler function is optimal.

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

## First validated implementation checkpoint

The latch experiment is **not shipped**. After restoring prefix-first operand
order, its compiler-generated code still required an extra callee-save register
on ordinary dword scans. Against the saved merged-main compiler, 30-row local
ratios had geomeans 0.978703 (AVX2) and 0.997462 (SSE2); ranges were
0.862066–1.109546 and 0.816264–1.182057. Those are mixed/regressive results, not
an optimization. Raw `order-native-*.json` receipts retain every loss.

The independent assembly-only split-carry experiment also failed: long-row
control/candidate ratios were 0.817483–1.025833 on AVX2 and
0.872085–0.970960 on SSE2. Both candidates used the same external assembler.
Raw `schedules-*.json` receipts are preliminary design evidence, not vendor or
production-layout results. No split-carry code is shipped.

The retained implementation instead:

1. Forms additive local prefixes for `s -= input`, then computes
   `carry - prefix`. Reversed `input - s` is deliberately rejected.
   Exclusive subtraction adds the current input back to its inclusive result.
2. Supports exclusive AND, using an invariant `[~0,0,0,0]` identity mask on
   its shifted local prefix; existing idempotent AND prefix shuffles remain.
3. Supports store-before-load exclusive folds only under an appropriate memory
   proof. Equal-width order rejects byte distances **-3..15**, implemented as
   unsigned `distance + 3 >= 19`. Load-before-store retains **1..15**. Widening
   still requires full disjointness; no load crosses a different group's store.
4. Extracts lane zero from the already-broadcast carry. It is identical on both
   incoming edges, avoids a redundant SSE2 shuffle, and uses MOVD even on
   SSE4.1. Nonzero lane extraction retains the existing ISA-selected sequence.
5. Rejects malformed dword-extraction controls, including wide integer
   truncation and ARM's former masking/defaulting of invalid lanes, before
   emitting code. This is defensive IR validation, not a reproduced C defect.

Targeted local checks for this checkpoint: production **O1 fastbuild PASS**,
**25 scan/emitter tests PASS**, assertion-enabled unit harness built with
fastbuild O0/debug0 for the 4-GiB environment; **9 native modes and 6 cross scan
runs PASS**, plus **8 native/6 cross stencil runs PASS**, GCC 16.2 oracle PASS.
Runtime checksum is `prefix-scan 4ecd919c37f82145 45208`. All builds used exact
4-GiB swap. No full local CI suite was run. Exact Clang/ICX follow-up results
are still pending hosted CI, not inferred from the preceding PR.

The timing driver now independently checks **every output and final carry**
before timing and checks the final timed output afterwards. In particular an
AND return of zero cannot conceal a broken prefix array. Reference halfword
reads use `memcpy`, not alias-undefined type punning. Five additional cases are
measured in a separate CI step to preserve lossless, bounded annotation packets.

### Additional reviewed source sections

- LLVM `VPlanRecipes.cpp:1007–1090`: reduction identities, ordered versus
  unordered results, and subtractive partial-combine semantics. This supports
  keeping scan prefixes and resume carry distinct rather than treating scans
  as ordinary reductions.
- LLVM `VPlanTransforms.cpp:4796–4915`: first-order recurrence resume/live-out
  extracts have different last/penultimate meanings. Our broadcast carry must
  be proved uniform on **every** incoming edge before selecting lane zero.
- LLVM `LoopVectorizationLegality.cpp:840–975`: reduction/induction/fixed-order
  PHIs have separate legality, and unidentified PHIs fail closed.
- GCC `tree-vect-patterns.cc:1046–1096`: reassociation patterns require an
  appropriate reduction and preserve noncommutative operand order. No blanket
  associativity flag is applied to subtraction.

### First hosted failure and root-cause repair

The first code head's two fast-contract lanes and parameter-home contract
failed the **same audit ratchet**: scan lowering grew from 292 to 342 lines,
raising `fns_over_300` from 232 to 233. The parameter-home runtime/ABI checks
all passed; its final ratchet check did not. No baseline or test is relaxed.
The four-lane value algebra is now a separate builder operation, alias
classification is explicit, and known same-base store-first plans decline
before allocating IR. The ratchet is back to **232**, panic sites are **853**
against a ceiling of 855, and the targeted parameter-home contract passes.
The entire scan-kernel `.text` is byte-identical before/after this refactor on
both SSE2 and AVX2. Allocation-budget assertions cover subsequent extensions.

GCC 16.2, exact Clang 23.1.6 and authenticated ICX 2026.2.1 all passed the
expanded integer-scan correctness fixture on the first code head. Two complete
30-row timing receipts were recovered (2,700 samples, ten packets), including
losses; they are tuning inputs, not evidence that final-head CI is green.

## Sequential-group scheduling decision

A second design experiment compares **one, two, and four sequential physical
four-lane groups**. It never hoists group two's load over group one's store.
The two-group variant retains the 16-byte dependence proof, rather than
pretending an eight-lane load schedule has the same legality. The four-group
candidate also needed a 16-trip entry cutoff and lost badly on short inputs.

Preliminary same-assembler experiment (30 rows, 7 rotated/reversed samples,
0.04-second fastest-leg calibration, checksums plus full-array validation):

| ISA | Groups | Control/candidate range | Wins | Equal-row geomean |
|---|---:|---:|---:|---:|
| AVX2 | 2 | 0.769036–1.590845 | 21/30 | 1.074898 |
| AVX2 | 4 | 0.518811–1.702312 | 14/30 | 0.947262 |
| SSE2 | 2 | 0.810600–1.521312 | 23/30 | 1.097753 |
| SSE2 | 4 | 0.485135–1.391078 | 16/30 | 0.961497 |

Four groups are rejected. Two groups were then implemented and tested using
**actual native compiler emission**, against the saved first production
checkpoint `aa9e9a4d` (not mislabeled as merged main). Same-driver raw receipts
`unroll2-native-*.json` include all samples and compiler/source SHA-256 values:

| ISA | Case set | Prior/current range | Wins | Equal-row geomean |
|---|---|---:|---:|---:|
| AVX2 | Original five | 0.840180–1.528075 | 21/30 | 1.087101 |
| AVX2 | New five | 0.866050–1.394919 | 26/30 | 1.080209 |
| SSE2 | Original five | 0.891615–1.301240 | 21/30 | 1.073343 |
| SSE2 | New five | 0.957327–1.344911 | 26/30 | 1.092354 |

This is a measured aggregate tradeoff, **not a per-row guarantee**. Some
12-element cases now have four scalar-tail elements; several long-array rows
also lose. Final exact-vendor measurements and merged-main comparison are
still required. Native NEON timing is unavailable, so its physical schedule
remains one group and its threshold stays 16. x86 uses two groups and the
existing threshold 8. i686/RV64 remain scalar.

The production builder shares only loop maintenance. Group displacements are
0/16 bytes for dwords and 0/8 for widening loads, with 16-byte stores. The
rounded iteration count is eight on x86, and the exact scalar resume may have
0–7 remaining elements. A new IR-level test requires **load/store/load/store**
order and checks the 64-value budget. The existing offset-16 overlap cases
would fail if the second load were hoisted; the runtime gate still passes all
9 native and 6 cross modes. **26 focused tests PASS** after this change.

The timing harness also now injects three real separately linked corruptions:
wrong middle prefix with unchanged final output/carry, wrong carry, and a bad
array only during the timed calls (after valid warmups). All three must be
rejected, while the clean wrapper must pass. No last-element-only or zero-AND
checksum can silently pass those controls.

## Production measurements and red-team outcome

All ratios below are **comparator time / current time**; greater than one is
faster current code. Geomeans weight each case/size row equally, not real-world
workload frequency. The local and hosted CPUs differ; do not compare their
absolute times or attribute a cross-host change to an optimization.

### Actual native emission against merged main

`main-native-{avx2,sse2}.json`: 60 rows per ISA, nine rotated/reversed pairs,
minimum 0.06-second fastest-leg calibration, four arms (current, pass ablation,
GCC 16.2, archived main `28ee1530`). All 4,320 samples are retained. This is a
GCC-only **local** comparison on the sandbox Intel Xeon @ 2.60 GHz, not a
substitution for the exact hosted vendors. All independent prefix/return/final
array checks passed.

| ISA | Families | Main/current range | Wins | Main/current GM | GCC/current GM |
|---|---|---:|---:|---:|---:|
| AVX2 | Original five | 0.935823–1.395239 | 23/30 | 1.091959 | 1.674373 |
| AVX2 | New five | 1.103575–2.407669 | 30/30 | 1.519780 | 1.524718 |
| SSE2 | Original five | 0.937354–1.303190 | 22/30 | 1.086286 | 1.552795 |
| SSE2 | New five | 1.121644–2.272424 | 30/30 | 1.471717 | 1.463603 |

There are **15 original-family main-comparison losses across the two ISAs**.
They are not erased by the 60 new-family wins. Paired bootstrap intervals and
all short/long cases remain in the receipts. This supports an aggregate
tradeoff, not a no-regression guarantee on every input size or microarchitecture.

### Exact hosted vendor receipts

`exact-60a6991-{base,new}.json` contains the verified checkout, parents, tree,
source hashes, binary versions, raw samples, correctness modes and all losses.
The checkout is `f92c84c6068081ad7e04ca387007f34b6e60817d` (parents merged main
and `60a69910`), tree `75c693edf1ff5873438af900cdfa6cb2ed2f8e29`, check
[145011445930](https://github.com/ms178/lccc/actions/runs/47323507892/job/145011445930).
The runner is **Intel Xeon 6975P-C**. Exact tools are **GCC 16.2.0, Clang
23.1.6, and authenticated ICX 2026.2.1 (2026.2.1.20261118)**. Two 30-row batches,
nine pairs, 2,700 timing samples and ten lossless annotation packets verified.

| Comparator | Original GM (wins/30) | New GM (wins/30) |
|---|---:|---:|
| Same-compiler pass ablation | 1.611295 (30) | 1.496108 (30) |
| GCC 16.2.0 | 1.630085 (30) | 1.500499 (30) |
| Clang 23.1.6 | 1.098368 (15) | 1.001011 (14) |
| ICX 2026.2.1 | 1.105036 (17) | 1.005190 (14) |

These batches have **no archived-main arm**, so their ablation is not mislabeled
as a pre-PR comparison. The Clang/ICX ranges contain substantial losses (as low
as 0.647354/0.620088 in the new families), despite nearly neutral aggregate
results there. The preceding `aa9e9a4d` receipts are also retained, on AMD EPYC
9V45; their mixed results are part of the record, **not an apples-to-apples
before/after** against the later Intel runner.

### Cost and tool checks

- **Compile cost:** eight selected loop-heavy translation units, one warmup and
  nine rotated/reversed compile-only pairs, retained in `compile-cost.json`.
  The scan-heavy fixture costs 1.301248x main and emits 10,660 rather than
  6,788 `.text` bytes; the standalone prefix scan costs 1.031968x and emits
  407 rather than 343 bytes. The six non-scan inputs have **identical `.text`**
  to main. This is a runtime/code-size/compile-time tradeoff, not free speed
  or a whole-compiler compile-speed claim.
- **26 focused scan/emitter tests and 295 wider vectorizer tests PASS**, using
  the assertion-enabled fastbuild harness. The broader filter includes the
  focused vectorizer tests; counts are not added as disjoint suites.
- Full targeted scan gate: **9 native and 6 cross modes PASS** (i686,
  AArch64/NEON, RV64/scalar); neighboring stencil modes remain checked.
  Exact hosted scan gate: **18 runtime and 9 codegen entries PASS**, with
  **16 stencil runtime entries** and one explicit non-pass ICX stencil-only
  exclusion. QEMU execution is correctness evidence, not native timing.
- Both SSE2 and AVX2 whole runtime fixtures pass **Memcheck 3.19.0** with zero
  errors/leaks and **GDB 18.1** normal exit. Both native kernel objects pass
  Linux `objtool --orc --dry-run --werror` with **empty diagnostic output**.
  Objtool on the entire fixture, including its switch-based reference helper,
  reports `ignoring unreachables due to jump table quirk`; the identical
  255-byte reference helper has the same diagnostic on merged main (SHA-256
  `eb6d270611c0c166d53f06ee8ec1c8ba42200fd3a2cfea3e9417e1a38bff0f06`).
  Thus the objtool pass is explicitly **kernel-only**, not a fabricated
  whole-program pass. No diagnostic filter or disabled unreachable check is
  used. The full fixture still runs under Memcheck and GDB.
- Strict Clippy/policy rerun **PASS**, 75 lint names, zero unknown compatibility
  names, 4m06s; explicit 4-GiB swap, one job, fastbuild. A separate discovered
  reporting bug is fixed: help/version/explanation exits no longer claim a
  strict pass. Four new isolated policy-verdict tests cover those bypasses,
  ordinary successful lint/probe execution and propagated failures.
- Audit census remains **232 functions over 300 lines**, panic sites **853**;
  ceilings were not raised. CI/local parity passes **660 commands / 61
  invocation contracts**; workflow shell policy passes **14 files / 2 rules**.
- Research CI now triggers on the actual scan/backend/harness files and selects
  exact Clang **23.1.6 before all comparisons**, while keeping the historical
  cache/bootstrap identity independently tested. The job requests **4 GiB**
  swap. Fifteen CI-layout tests pass; final-head hosted research remains its
  own evidence gate, not inferred from the completed scan measurements.

### Additional source review and rejected scope expansion

GCC `i386.cc:28034–28144` explicitly charges register pressure and bounds
suggested reduction unrolling by latency and available registers. That
reinforces the measured rejection of four groups and the latch candidate;
it is not a copied scan-specific profitability model. GCC
`aarch64-simd.md:4672–4730,8707–8720,8820–8852` distinguishes sign/zero lane
extraction, converts lane indices to byte indices for `ext`, and uses a simple
lane-zero move only for valid modes. LLVM x86/AArch64 extraction legalization
was reviewed alongside the constant-control checks. Valid controls must retain
their exact meaning; masked/defaulted malformed controls are not optimization.

The review deliberately does **not** expand to floating-point reassociation,
reverse subtraction, unproved wide-load alias schedules, or native-NEON
profitability claims. Those need different proofs and/or a native timing host.
No independent reviewer, exhaustive all-GCC/all-Clang audit, or universal
performance superiority is claimed.
