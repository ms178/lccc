# Next-50 campaign: measured selection and acceptance

Base: `dfb6a4e523fa0aa6e92cb0746b3d8571cbd3f357`, tree
`d9490c04839d012c6d1c6c91a9930ac39ce9aa23` (merged PR #1230).
This is a **new campaign**, not the prior 25-effect delivery in
`backlog-50-plan.md`. The selected slice is 50 distinct bounded library rules, as recorded in the
ledger. The number of test cases, function aliases, target widths and
assertions is **not** a completion count or a count of parent programmes.

## Accepted implementation and delivery record

Implementation/transport head **`f3326097bdd9b6361c609e9ced9b5d48f2f82a5f`**
has a complete **green hosted audit: 28 successful checks, three configured
skips, 126 notices and zero warning/failure annotations**. Both corpus lanes
pass. The exact GCC 16.2.0 / Clang 23.1.6 / Intel-PPA ICX 2026.2.1 receipts
are completely recovered and hash-verified: **80 host interactions, 50 bounded
effects, nine ROI workloads**. The receipt source tree matches the audited
head, and compiler identities agree across both reports.

The 50 distinct rules are implemented and measured, not 50 completed parent
programmes. Hosted candidate/disabled microkernel medians are **0.050–0.911**;
compile controls are 0.868 for the all-effect TU and 0.992/0.994 for gzip/Expat
(the latter objects are identical and no significant change is claimed).
The [updated ROI queue](BACKLOG-ROI-2026-11-18.md) retains all six original
rows and the three separate duration controls, with every quality warning and
sample. Scaled compare256 remains 1.369× Clang and scaled SQLite 1.083× GCC;
no application improvement is attributed to these library rules.

The final proof compiler also passes the six selected corpus cases under
`CCC_VERIFY_IR=abort` and `CCC_VERIFY_REGALLOC=1`. A fresh GDB 18.1 optimized
end-copy breakpoint, caller unwind, zero exit and frame decode pass. No
objtool/pahole/PMU success or physical-host/non-x86 native timing is claimed.
The subsequent documentation/evidence delivery commit keeps these identities;
its own exact-head CI/annotation audit is recorded in PR #1232, not inferred
from an ancestor. Strict base-to-head patch snapshots are refreshed after push.

## Repair and follow-up history

The complete hosted audit of `40dfbd0c48851662bfeafba4f5ca2b4b4e714adb`
is **green**: 28 successful checks, three intentional skips, 130 notices and
zero warning/failure annotations. Both the SSA and assertion-enabled corpus
lanes pass. This supersedes the red `4e5bbef` audit (25 success / three skip /
three failures), whose raw results are retained. The old assertion-corpus
artifact was transport-blocked; its specific historical failure is not guessed.

The first corrected local compiler passes 16 strict baseline/GCC/candidate/
disabled controls, 2,159 native/mechanism/policy checks, 28 four-ISA runs
including long-double images, and all six selected original/new corpus cases
with SSA and allocation validation enabled. The original snapshot failure and
GDB's ECX clobber, as well as the fixes, are in `repair-proof.json`.

- Final i686 homes are revalidated after all allocation/eviction authorities;
  whole copy/applied-phi classes are demoted to a monotone fixpoint. No
  hot-web/refinement or library transformation is disabled.
- F128/LongDouble and segment-overridden target-independent images refuse.
  Scalar/vector/computed-intrinsic images use producer coordinates, not a
  later consumer's memory state. Obsolete consumer parameters were removed
  after Clippy identified them; no warning was suppressed.
- The cross fixture uses the exact literal for 2^63+1, avoiding an incidental
  `__addtf3` dependency under freestanding O0. It still fails in the old
  compiler and passes all four targets; arithmetic itself was not this gate's
  contract. The original arithmetic-bearing corpus regression remains tested.

The subsequent bounded-proof follow-up has **120 image / 205 allocator /
22 library / 108 policy** targeted units and warning-denying Clippy passing
(selections overlap). It additionally:

- Invalidates the complete definition-dependent snapshot on duplicate IDs;
  deleting only an ambiguous pointer's fact could hide its aliasing writes
  or readers from other objects' proofs.
- Replaces recursive provenance with a reused iterative path, removing the
  separate visited hash set. Actual IR tests cover a 100,000-node chain and
  cycle on a 128-KiB stack and all 20,736 four-node functional graphs.
- Measures the helper alternative separately: nine randomized paired samples
  on the small graph model give new/old medians **0.583–0.812** for forward and
  reverse 32/256/2048-node queries. The old helper overflows the constrained
  probe stack; the iterative helper passes. These are NOT whole-compiler or
  generated-program speedups; `provenance-experiment.json` preserves scope,
  source and every sample.
- Adds 80 mandatory hosted host-CPU interaction checks with the exact GCC /
  Clang / ICX trio plus candidate/disabled arms; 64 available local controls
  pass. Native/cross gates still own the m32 and non-x86 coverage.
- Keeps all six original ROI workloads and adds separately identified longer
  compare256/LZ4/SQLite controls after their original hosted medians fell below
  20 ms. No old sample, MAD outlier or failure is deleted, and no threshold is
  relaxed. The initial three local correctness-only duration controls passed; the later
  local and complete hosted timings are separately identified below.

The `f9a3b7a` follow-up fastbuild (6m32s), 16 strict runtime controls,
2,159 native checks and 28 four-ISA runs now pass with compiler SHA-256
`03403f9145e273c85df877b61f3d0e68e8547f855b4c47125acdc4d6be256068`.
Its local 50-effect screen passes (candidate/disabled 0.031–0.941). Separate
compiler-cost controls produce identical objects to the first repaired
compiler, with candidate/first-repair medians 0.961–1.017 and no significant
paired result. The three duration controls run for 42/49/121 ms locally;
all candidate/first-repair binaries are byte-identical, and the noisy paired
ratios are not attributed to code generation. Every sample is retained.

The `f9a3b7a` exact-trio job also passed all 80 host interactions and all 50
effect measurements (0.054–0.889 candidate/disabled). **Its overall hosted
acceptance is not green:** the explicit unsharded-workload ledger had not yet
listed the three new separately-hosted duration IDs. The original generic
partition assertion stays unchanged; the corrected ledger now also pins the
nine-row mandatory exact-trio invocation. Separately, GitHub's 50-annotation
job cap silently dropped ROI chunk 13 of 15 despite successful publication
steps. The collector refused that receipt. Detailed progress rows now remain
ordinary logs plus lossless receipts; a joint budget check reserves 12 other
notices and refuses truncating jobs. Nine transport, eight shard-plan and 88
typed-parity tests pass (673 commands / 77 invocation contracts). The `f332609` correction passes both complete audit and receipt recovery;
every later delivery head must still pass its own audit.

The expanded cross gate was retimed three times (35.74–38.25 s); the existing
splitter now assigns 131/131 commands at 537.5/537.7 predicted seconds. All
old gates, samples and limits remain. Latest main remains the stated base.
Fastbuild, 8-GiB swap and targeted local tests only are used. Patch snapshots
are archived and strictly replayed after each push. No external approval,
universal optimum or exhaustive absence of bugs is asserted.

## Selection method

1. Reproduce a current-main gap; historical ratios and blanket missing-feature
   inventories are hypotheses, not evidence of a remaining defect.
2. Prefer bounded runtime work under MB-44 / the §8 performance programme and
   GP-18's builtin contract. Preserve those parent programmes until their
   entire acceptance criteria are demonstrated.
3. Choose the simplest semantics-preserving implementation. No broad alias
   precision, speculative reads, FP relaxation or register-allocation rewrite
   to obtain a microbenchmark win.
4. For every accepted effect, retain a baseline witness, positive runtime and
   mechanism checks, nearby refusal/side-effect/policy controls and a compiled
   disable/mutation witness. An alias or another integer width is coverage,
   never an additional effect.
5. Measure native generated-program runtime separately from compiler work;
   retain all raw samples, code hashes, order/affinity, durations and failures.
   GCC 16.2.0, Clang 23.1.6 and authenticated Intel ICX 2026.2.x are required for
   the final comparison. Partial local screens are explicitly nonfinal.

## Initial measured shortlist (not a selected-50 completion claim)

Current-main/GCC 16.2 `-O2 -Wall -Wextra -Werror` compilation finds call
elimination opportunities in:

- Literal `strnlen`, `strchr`, `strrchr`, `memchr`, `strstr`, `strpbrk`,
  `strspn`, `strcspn`, and offset-address `strlen`.
- Reflexive comparisons (`strcmp` / `strncmp` / `memcmp` / `bcmp`, grouped),
  reflexive `memmove`, and zero-length scan/copy/concatenation identities.
- Empty substring / set / append arguments.
- Small `mempcpy`, literal string copies and bounded copies, byte comparisons,
  and literal formatting. These later candidates require separate write,
  padding, returned-end-pointer, bounds and interposition review before use.

Already-working zero `memcpy` / `memmove`, small `memset`, stdc/generic bit
builtins and the previously completed diagnostics are excluded. GCC itself
rejects the screened `__builtin_memrchr`, `__builtin_rawmemchr`, and
`__builtin_strchrnul`; those probes are not GCC-parity gaps. A suspected
`_Float64x` parser problem was refuted: the preprocessor's existing format
mapping gives the correct 16/12/16/16-byte sizes on all four drivers.

## First implementation design

A bounded `library_fold` pass runs at the existing post-inline library-fold
point at optimizing levels only. `CCC_DISABLE_PASSES=library_fold` is the
same-source control. The older literal compare fold and its deliberately
conservative `strncmp` magnitude policy remain unchanged.

Facts come only from unique definitions of literal addresses, copies and
constant byte offsets. Address proofs check intermediate bounds, integer
width, overflow, embedded NULs and high execution bytes. They do not read
mutable globals or use phi guesses. Each call must carry `assume_library`
and its exact standard IR prototype. Original argument evaluation remains
in IR. The first tranche introduces no new calls, loads or writes.

Alternatives: frontend-only folding misses post-inline literals; importing
LLVM's nonnull/inbounds assumptions would change LCCC's conservative UB
policy; a whole-function fixed-point pointer cache adds invalidation and
worst-case work without evidence. The initial bounded def walk avoids all
three. Actual compile cost and generated-program performance remain gates,
not conclusions from the static screen.

## Research provenance

Fetched via the GitHub API at the start of this campaign:

- LLVM `5befb05ad26cfc78fb4c2f0094c6fa1f8bf7a5fb`,
  `llvm/lib/Transforms/Utils/SimplifyLibCalls.cpp`, SHA-256
  `e268e0758895c1d1a3a5b59c4a63693caea0d9794825aafae316cef6af5fa6c7`.
- GCC `4f76e6b8a24153d1a93a7c7441c3a08bdc5c2bb3`,
  `gcc/gimple-fold.cc`, SHA-256
  `be86a5b8bfbca96dd457e97dd85943ec77d4cb71817c074b4cc331b741198200`.

These sources inform boundary/alternative review; they are not LCCC test
results or proof of optimality. Source payloads and generated artifacts stay
in ignored storage. Only compact reproducible evidence belongs in Git.

## Delivery gates

Fastbuild compiler/linker, 8 GiB swap, targeted local tests only (no full
local CI); warning-free build/fmt/Clippy; adversarial regression and supported-
architecture audit; runtime and compiler-cost controls; latest-main rebase;
new PR and current-head hosted CI/annotation audit; a verified, nonempty
base-to-head `ms178-1.patch` with archived snapshots after validated fixes.

The old `ms178-1.patch` is the finished previous delivery. Do not relabel that
artifact as this campaign or replace it with an empty baseline diff.

## Historical initial tranche (pre-repair evidence)

The integrated expansion now covers 60 fixtures grouped into 50 **candidate**
effect IDs. This grouping is a screening ledger, not a completed-50 claim.
The bounded module adds exact-range copies/padding/end pointers, byte queries,
zero-only equality/length observations, literal/character formatting and
zero-element I/O/null-free identities. Replacement `strlen`/`strchr` calls
require their own synthesis permission; the musl `strchr` → `__strchrnul` →
public `strlen` edge is included conservatively. Normal/size expansion limits
are 16/4 bytes; their profitability still requires measurement.

Local fastbuild identity `79ec2dd93da03acc92f0468c35d43741c998199535d8fb8b55b04fc1063eef25`:

- 22 targeted Rust units pass, including unsigned bytes, repeated-prefix
  linear-time search, native-width/intermediate pointer bounds, full-value
  observers, independent synthesis policy, exact write extents, budgets,
  transactional refusals, span/inline provenance and sparse/fresh SSA IDs.
- 2,024 native/mechanism/policy checks pass against GCC 16.2.0/libc and the
  preserved current-main binary. The baseline retains all 60 selected calls
  on each of the four drivers. O0 remains unchanged; disabled-pass and Os
  budget controls retain the required calls.
- 28 cross-ISA runs pass (baseline/candidate O0/O2/Os plus disabled O2,
  four targets). Each executes 60 kernels × nine rows plus adversarial
  byte domains, unaligned comparisons and argument-side-effect controls.
  x86-64/i686 execute natively; AArch64/RISC-V use QEMU. The separately
  compiled O0 helper supplies bounded semantics, not a complete libc;
  native actual-libc checks are an independent gate. RISC-V startup must
  initialize `gp` without relaxation, as the psABI requires.

New unit tests first reproduced an allocator-cache OOM (206,158,429,776-byte
request) and stale-cache index panic in the candidate. Facts now use sparse
actual-definition storage, invalidate inline-asm definitions too, and obtain
fresh IDs through `sound_next_value_id()`. Those failures and the fixed
acceptance receipts are preserved in ignored campaign evidence; neither is
counted as an extra delivered effect. The free-null fix proves the lowering's
dummy Void destination is unused rather than assuming no destination exists.

At that initial stage the distinctness review, compiled mutation, exact-trio
measurements, compiler/application controls and hosted audit were outstanding.
Their later results appear above and in the linked receipts; no full local CI
run was authorized or performed.

## First native performance screen (not the exact-trio final gate)

`engineering/evidence/backlog-next50/local-measure.json` preserves nine
random-order, CPU-pinned samples per arm/effect, an excluded warm-up,
calibration/iteration counts, full-value/buffer/stream checksums, source,
compiler/object/executable hashes and function sizes. The common driver is
compiled separately by GCC; no LTO/caller constant propagation can delete
calls. All arms receive identical kernel source. Deliberately warning-producing
truncation/zero-strncpy witnesses stay in the correctness suite; the timing
representative uses a safe nontruncating bound and the already-grouped
stpncpy alias, with no warning suppression.

On this virtual Xeon 2.60 GHz host all 50 candidate representatives improve
versus the same-source disabled arm: candidate/disabled median ratios are
below 0.907; the smallest observed gain is the NUL-search→strlen rewrite
(0.907, paired sign p=0.039). This is a microkernel screen, not 50 independent
application-speedup claims or a multiplicity-corrected statistical discovery.
GCC 16.2.0 and the preserved main binary participate locally; missing local
Clang 23.1.6/ICX downloads prevent exact-trio acceptance here. A mandatory
hosted exact-trio step is now wired, including a nine-test harness refusal
suite; a local partial mode cannot satisfy that invocation contract.

Compile latency of the all-effect TU falls from 70.21 to 53.75 ms median
(candidate/disabled 0.766). Gzip/Expat compile controls are 0.999/1.002, with
byte-identical baseline/candidate/disabled objects. The canonical benchmark
runner remeasured six current ROI controls with nine paired rounds: all agree
with GCC outputs and candidate/baseline ratios stay within 0.998–1.008.
Historical rankings are not current gains: Huffman is already 0.931× GCC on
this host, whereas SQLite serial decode remains 1.128×. Short compare256/LZ4
samples are explicitly noise-limited. No corpus/app speedup is claimed.

## Selection and red-team closure record

The [50-rule ledger](../docs/reviews/backlog-next50-ledger.md) maps each
observable rule to its grouped fixtures, proof/refusal boundary, native
measurement and compiled-mutant detection. The
[red-team review](../docs/reviews/backlog-next50-redteam.md) records alternatives,
allocator defects, unsigned/full-value/bounds contracts, all target text sizes,
size-window measurements and their adverse alignment controls. Parent MB-44,
GP-18, the general backend programmes and unmeasured native ARM/RISC-V tuning
remain open; no old next25 effect, alias or width variant is recounted.

The initial local acceptance was 2,031 checks, 22 library units, 108 policy-related
units, 28 four-ISA runs, protected-page bounds, and an actual GDB optimized
breakpoint/unwind/normal-exit check. One compiled compound mutant is detected
by all 60 witnesses (54 value and six mechanism failures); source and all six
executable hashes were restored exactly and the native gate rerun. The
structured receipts, including adverse samples, are preserved under
`engineering/evidence/backlog-next50/`.

Hosted exact-trio library measurements and the six-workload shortlist passed
at `966f8630d8c5061efb231137d4b3398a900d189c`, check `145501390777`, with
GCC 16.2.0 / Clang 23.1.6 / authenticated ICX 2026.2.1. Two other checks exposed
the missing cross-gate entry in the CI shard plan. The gate was timed three
times (worst 40.63 s), then the existing splitter regenerated the full
backend-contract partition at 538.9/538.7 predicted seconds. No gate was
removed or tolerance changed. The partition self-test/audit and typed parity
check now pass (673 commands / 72 invocation contracts).

Final acceptance is always tied to the final pushed head's complete hosted
check/annotation audit and latest-main confirmation, not these initial screens. This work does not run a
full local CI suite. A nonempty base-to-head `ms178-1.patch` is regenerated,
archived outside campaign scratch wipes and strictly replayed after every
validated push.
