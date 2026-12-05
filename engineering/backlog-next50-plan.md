# Next-50 campaign: measured selection and acceptance

Base: `dfb6a4e523fa0aa6e92cb0746b3d8571cbd3f357`, tree
`d9490c04839d012c6d1c6c91a9930ac39ce9aa23` (merged PR #1230).
This is a **new campaign**, not the prior 25-effect delivery in
`backlog-50-plan.md`. The target is 50 distinct new effects. Selection is
still being screened; the number of test cases, function aliases, target
widths and assertions is **not** a completion count.

## Current correctness repair (supersedes historical local acceptance below)

The complete hosted audit of `4e5bbefb6f1cc54aca592e21d5b8e856fe7a63ce`
is **red**: 25 successful checks, three skipped and three failed (SSA corpus,
assertion-enabled corpus, and their aggregate). Its exact-trio performance
receipts are not a substitute for correctness acceptance.

Two corpus defects have been reproduced with warning-free baseline/GCC/
candidate/disabled controls: x87 object bytes were confused with internal
binary128 in `maskfacts`, and a late i686 pointer spill invalidated the earlier
ECX scratch proof. GDB observed the live word `0x1003` overwritten by the
staged pointer `0xffffd628`. A new direct proof test also exposed scalar load
images incorrectly observing a later write. Corrections and regressions are
being pushed promptly for hosted validation, not labelled accepted yet:

- Revalidate final i686 homes after every allocation/eviction authority;
  demote whole copy/applied-phi classes to a monotone fixpoint. Retain the
  hot-web/refinement and bounded-library optimizations.
- Refuse target-independent F128/LongDouble and segment-overridden byte
  images; anchor scalar/vector image proofs at their unique producers.
  Repeated definitions cannot resurrect an ambiguous producer.
- Exercise both data models, PIC policies and optimization levels against
  exact GCC 16.2 and preserved baseline/disabled controls, plus four-ISA
  long-double value-byte execution. Require exact program output, no
  diagnostics, and successful exit; add harness rejection tests.
- Surface assertion-enabled corpus diagnostics through Checks annotations.
  The old artifact download is transport-blocked, so its detailed cause is
  still unverified and is not silently equated with the two SSA failures.

Targeted fastbuild tests and runtime validation are in progress with 8 GiB
swap; no full local CI is run. Latest main was fetched and remains the base
above. Final acceptance requires all final-head hosted checks and annotation
audit, followed by a strict-replay patch snapshot. No external reviewer or
universal-optimality approval is claimed.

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

## Expanded tranche — correctness accepted, performance acceptance pending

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

Remaining: per-effect distinctness/ROI review, compiled mutation experiment,
exact-trio library measurements, application/compiler-work controls, final
hosted CI and annotation audit. No full local CI run is authorized or claimed.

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

Current local acceptance is 2,031 checks, 22 library units, 108 policy-related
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

Final acceptance still requires the final pushed head's complete hosted
check/annotation audit and latest-main confirmation. This work does not run a
full local CI suite. A nonempty base-to-head `ms178-1.patch` is regenerated,
archived outside campaign scratch wipes and strictly replayed after every
validated push.
