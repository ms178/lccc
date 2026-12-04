# Ordered integer prefix scans: design and adversarial review

Status: implemented and locally validated; the live [PR #1226](https://github.com/ms178/lccc/pull/1226)
records latest-head hosted CI and exact-vendor measurements. This is a
self-review, not independent engineering approval. New work after merged
PR #1225. Sections labeled initial/checkpoint are historical, not final-head
performance claims.

## Scope and invariant

The first implementation handles one-stream inclusive `+`, `^`, `|`, `&` dword
scans and exclusive `+`, `^`, `|` scans, including unsigned/signed halfword
extension, signed/unsigned 32/64-bit runtime bounds, constant nonnegative starts,
nonzero seeds, and returned final accumulators. The original loop is the scalar
fallback and remainder. Floating-point scans, exclusive AND, other recurrence
operators, multiple streams/effects, truncating addresses and internal branches
are intentionally not admitted.

Four local prefixes are computed with two doubling steps, then combined with
the previous group's broadcast carry. Modular addition is associative; XOR/OR
have zero identity. AND uses idempotent duplication rather than zero padding.
Every stored result equals its scalar prefix; the incoming seed is included
exactly once. The final SIMD carry is extracted only at vector exit. The kernel
never horizontal-reduces an observable running accumulator.

An exclusive scan must load before storing. `d[i] = s; s += a[i]` is NOT the
usual in-place exclusive scan: if `d == a`, the load observes the just-written
seed. The matcher rejects that order rather than assuming pointers differ.

## Pinned LLVM source audit

Reviewed revision: [`864daa3cd51b6af5ea3b43a7b87b1885221a15e7`](https://github.com/llvm/llvm-project/commit/864daa3cd51b6af5ea3b43a7b87b1885221a15e7),
LLVM main metadata dated 2026-12-03T21:36:17Z. Nine files were fetched through
GitHub's contents API, with blob IDs and SHA-256 recorded in the research
manifest. This is a source audit, **not a benchmark of a compiler built from
that LLVM-main revision**. The requested binary comparator is Clang 23.1.6.
No LLVM source code was copied into the implementation.

Relevant inspected implementation points:

| File (under `llvm/`) | Reviewed behavior | LCCC decision |
|---|---|---|
| `lib/Analysis/IVDescriptors.cpp`, `AddReductionVar`, lines 466–620 | Ordinary reduction chains constrain all uses; only stores to an invariant address can represent a final reduction. | A varying-address store of every prefix needs a separate transform. Never weaken the existing reduction use checks. |
| `lib/Analysis/IVDescriptors.cpp`, `isFixedOrderRecurrence`, lines 1177–1283 | Fixed-order recurrences require preheader/latch shape and reject a cycle when sinking reaches the previous value. | A self-dependent scan is not a previous-element splice. Prove the scan algebra and its carry separately. |
| `lib/Transforms/Vectorize/LoopVectorizationLegality.cpp`, lines 868–964 | Reduction, induction and fixed-order recurrence classification are separate legality cases; unknown header phis fail closed. | Require exactly the modeled IV and accumulator; reject every additional carried state. |
| `lib/Transforms/Vectorize/VPlanRecipes.cpp`, lines 3680–3794 | Ordered reductions and ordinary reductions use distinct recipes and scalar/vector chain contracts. | Keep integer scan state vector-homed, but preserve each prefix, not merely an ordered final sum. No FP reassociation. |
| `lib/Transforms/Vectorize/VPlanTransforms.cpp`, lines 4796–4904 | First-order recurrence exit repair distinguishes last and penultimate values and repairs scalar resume phis. | Resume the unchanged scalar loop with the exact next IV and final carry; keep all existing exit uses. |
| `lib/Transforms/Vectorize/LoopVectorize.cpp`, planning around lines 4990–5100 | Width candidates, costed plans, and epilogue decisions are separate from legality. | Use one auditable 128-bit plan first; measure it against scalar ablation before adding wider/unrolled variants. |
| `lib/Transforms/Vectorize/LoopVectorize.cpp`, `isOutsideLoopWorkProfitable`, lines 6954–7069 | Runtime checks and exit work contribute to the minimum profitable trip count. | Short-trip guard (initially 16 elements); benchmark small lengths as well as throughput. No unconditional vector setup on zero/negative trips. |
| `lib/Analysis/LoopAccessAnalysis.cpp`, lines 181–300 | Pointer extent/step/trip proofs use checked arithmetic and distinguish accessible bytes from a recurrence's numeric bound. | No widened memory access beyond the scalar footprint; 16-bit inputs load exactly eight bytes. Bound scaling cannot wrap. |
| `lib/Transforms/Scalar/IndVarSimplify.cpp`, lines 270–384 | Exit dominance, exact representability and the final increment's overflow matter, not just the initial IV. | Admit only the modeled `<`/unit-step form and preserve comparison signedness. Reject narrowing arithmetic before pointer-width extension. |
| `lib/Transforms/Utils/LoopUtils.cpp`, lines 2070–2094 | Exit replacements must preserve SSA/LCSSA and invalidate dependent analysis. | Construct before mutation; add scalar resume inputs explicitly and refresh the CFG before visiting the next original header. |
| `include/llvm/Analysis/IVDescriptors.h` | Declaration context for recurrence/induction descriptors (downloaded for cross-reference). | Keep recognition facts separate from lowering; no claim of a general LLVM-style VPlan infrastructure. |

## Alternatives and tradeoffs

* **Ordinary reduction or fixed-order splice:** rejected for the semantic
  reasons above. A final checksum alone would not expose losing intermediate
  outputs, so the runtime gate compares complete arrays and return values.
* **Scalar unrolling:** retains the serial recurrence on every element.
  The SIMD local-prefix DAG makes only one combine and one lane splat per four
  elements depend on the preceding group.
* **AVX2 eight-lane scan:** lane-local shifts do not propagate across the
  128-bit boundary; the extra half-carry/shuffle and register pressure must be
  measured, not assumed superior. The first plan uses SSE2/NEON-sized vectors
  even under AVX2, with VEX.128 instructions where allowed.
* **One opaque fused scan intrinsic:** would hide the dataflow from existing
  SSA/vector/register optimization. Instead the pass uses existing lane
  arithmetic/shuffle/extract operations, adding a generic byte shift and two
  exact halfword-widening loads with explicit memory/register metadata.
* **Full loop cloning for alias versioning:** unnecessary. Short/alias-failed
  paths enter the existing scalar header at its original seed/start; vector
  exit enters it at the exact next element and carry.
* **Masking an overreading input:** rejected. A mask after a full-width load
  cannot make inaccessible or independently observable bytes safe.

## Memory, integer and allocation audit

* Equal-width input/output: reject exactly forward byte distances 1–15. This
  preserves in-place, backwards overlap and safe larger dependence distances.
  The guard is byte-exact; it does not silently assume partial overlap is
  aligned. The unit test enumerates the four-iteration read/write schedule.
* Widening streams: require a reviewed distinct-object/restrict proof or
  disjoint full vector-prefix ranges. Different SSA IDs are not disjointness.
  Distance arithmetic avoids forming potentially overflowing end pointers.
* SIMD reads cover exactly 16 input bytes for dwords or eight for halfwords;
  stores cover exactly 16 bytes. No mask, gap read, or speculative tail load.
* Limits/seeds must dominate the preheader. Source bases must dominate it or
  be rematerializable global addresses. Every instruction/effect is accounted
  for and every body definition's use ownership is checked.
* Shift counts and loop constants use exact integer conversion. No I128
  truncation is used as a trip-count proof. 64-bit bounds have an additional
  runtime scale-fit guard; unsupported enormous extents stay scalar.
* Before mutation: unique definitions/labels, loop CFG, checked fresh-value
  budget, checked labels, and complete temporary blocks. Rejection preserves
  every function field and allocation cursor, including near-u32::MAX cases.
* Common vectorizer gates remain authoritative: FP environment, innermost
  loops, named spaces, volatile memory, PGO, ISA permission and CLI policy.
  `CCC_DISABLE_PASSES=prefix_scan` provides isolated attribution. i686/RV64 do
  not receive unsupported intrinsics; they retain scalar code.

## Initial validation and findings (not final-head evidence)

* Native runtime: 20,376 cases per configuration, checksum
  `prefix-scan 9ee1bca6f67002de 20376`; baseline SSE2, AVX2, O3, isolated ablation,
  master/loop/SLP policy combinations, no-SIMD and i686 all matched GCC 16.2.
* AArch64 and RV64: freestanding, self-checking QEMU runs passed O2/O3 and
  pass-disabled configurations. QEMU supplies correctness, not timing data.
* Guard-page tests cover lengths 0–79 for dwords and signed/unsigned halfwords;
  arrays also cover negative/zero trips, every short tail, seeded overflow and
  258 lengths across forward/backward/in-place overlap.
* Initial units: 12 passed, one failed. The failure exposed missing
  `vector_values` publication in the new x86 direct-home widening emitter.
  Production setup had masked it. Fixed at the emitter, not by weakening the
  test; the rerun passed all 13 targeted units.
* A suspected VEX-on-SSE2 fallback did **not** reproduce. Inspection proved
  its last-store predicate was always cleared at helper entry. Removed that
  unreachable, wrongly encoded branch; the normal pending-source loader is
  retained and tested. Do not report this as a reproduced illegal instruction.
* The normal optimized monolithic Rust test build was killed (SIGKILL).
  Production binaries still use normal O1 fastbuild with one job and 4 GiB
  swap. Targeted test execution used fastbuild with opt-level/debug 0 and
  debug assertions enabled to reduce test-harness codegen memory. This does
  not disable tests or correctness checks; hosted CI is the final gate.
* Initial local AVX2 tuning: five rotated/reversed samples, at least 40 ms
  calibration, CPU affinity, identical GCC driver object, separate kernel TUs,
  no LTO. Across five types and lengths 16/64/1024/16384, candidate/ablation
  speedups were 1.13–2.45x and GCC/candidate 1.14–2.52x. These are provisional
  synthetic workload results, not application-wide improvements. Exact Clang
  and ICX evidence is still required. No universal superiority claim.

## Delivery validation protocol

Delivery requires final-head targeted units/build/lint, red-team review, measured tuning,
exact GCC 16.2 / Clang 23.1.6 / authenticated latest ICX 2026.2 hosted runtime and
paired timing receipts, green GitHub CI, rebase on current main, and regenerated
`ms178-1.patch` with an archived snapshot. The sandbox's Clang release download
redirect is blocked and local ICX is absent; neither is replaced by an older
local compiler. No full local CI suite is run.

## First validated checkpoint

Production O1 fastbuild (one job, 4 GiB swap): PASS. All 13 targeted Rust
units: PASS with assertions enabled. The full new native/cross correctness
matrix passed again after the emitter fixes. Strict all-target fastbuild
Clippy: PASS, 75 policy lint names probed, zero unknown names and no warnings.
Formatting, CI/local command parity (660 commands/61 contracts), and lane-plan
integrity: PASS. These are targeted checks, not a full local CI run.

The audit census increase of six is explicit, not a silent ratchet bypass:
`packed_op` has one unreachable arm for an impossible post-admission operator;
the ARM internal-only intrinsic decoder adds three checked integer conversions
and two malformed-immediate rejections. None is reachable from a user builtin:
the typed operations have no frontend spelling. Rejecting malformed internal IR
is deliberate, rather than silently using a zero offset/shift. The audited
baseline records 855 -> 861 total sites; hot/frontend panic sites remain 93 and
all other census limits are unchanged. Consolidating these internal contracts
is follow-up design work, not claimed as eliminated technical debt.

The first SSE2 length sweep also passed checksum comparison (five samples,
60 ms calibration). For lengths 16/17/20/32/64/1024/16384 all five tested scan
types improved over ablation (1.07–1.97x). Below 16, the scalar fallback has
small overhead and some noisy regressions; this supports retaining a guard,
not a claim that every input size wins. A final repeated threshold/alternative
study and hosted exact-vendor results remain pending.

## Red-team follow-up after the first push

New adversarial tests failed before the follow-up fixes:

* The AArch64 byte-shift decoder accepted `(1 << 80) + 4` as four bytes.
  The shared exact integer-control decoder now rejects wide/floating/dynamic
  controls instead of truncating them; widening offsets/displacements use it
  on both ISAs. These are malformed-IR contract tests, not a claim that valid
  C generated this input. Nonzero positive/negative and register-plus-constant
  AArch64 displacements now have direct encoding tests.
* Parameter preloading conflated a pure load with a bit-preserving load.
  A 16-byte result does not imply 16 input bytes or unchanged bits: pair loads
  zero their high lanes and widening loads extend narrow lanes. Parameter
  capture now has a separate full-width/bit-preserving allowlist. The new
  regression uses legal argument layouts, including the existing pair load;
  no widening or pair conversion may disappear into an ABI capture/shared
  slot. This is a metadata contract repair, not a demonstrated source-C crash.
* One new displacement test originally used x86 pool-style PhysReg numbering
  on ARM. Corrected the test to ARM's architectural IDs; the correctly scaled
  address emission itself did not fail.

All **17** targeted scan/metadata/emitter units now pass. Production O1
fastbuild and the entire new native/cross gate pass after these repairs.
Sharing the existing control decoder and carrying an already-validated packed
opcode in the plan removes all six newly counted abort sites: the census is
back to the original **855**, with no weakened check and no baseline increase.

The first hosted run exposed a packaging mistake: the separate-TU timing
driver was placed among standalone benchmark programs. Regression/benchmark
corpora correctly rejected its unresolved kernel externs. Move the driver to
`tests/benchmark/fixtures/`, retaining its dedicated two-TU gate, rather than
skip/allowlist the failure. The new exact-oracle scan correctness step itself
passed with GCC 16.2.0, Clang 23.1.6 and ICX 2026.2.1 on head a15d994. Hosted
results include losses against Clang at some short lengths; no universal
superiority is established. The initial large timing annotation was truncated
by GitHub; follow-up reporting emits one complete, bounded receipt per row.

An inverse-based exclusive scan (inclusive sum minus the current input, or
inclusive XOR XOR the current input) replaces a shift plus carry combine with
one operation. Randomized lane proof and all runtime modes pass. Keep/revert
this schedule according to the saved-checkpoint paired measurements; OR has
no inverse and retains shift-plus-carry construction.

### Inverse-schedule measurement and acceptance

Saved initial checkpoint a15d994 vs follow-up compiler, nine rotated/reversed
pairs, >=100 ms calibration, identical driver and source, binary hashes in the
raw receipts (`local-inverse-{avx2,sse2}.json`):

* AVX2 exclusive add: throughput at 64/1024/16384 elements improves roughly
  4%/10%/11%; 16/20-element calls regress about 9%/6% vs the first scan plan,
  while still beating scalar ablation. This is a real tradeoff, not a uniform
  win. Shorter scalar paths are statistically close/noisy.
* SSE2 exclusive add: 16/20/64/1024/16384 improve roughly
  3%/8%/17%/19%/19% over the first plan.

Retain the inverse schedule for its long-scan throughput and SSE2 improvement;
no size-specific loop cloning is added just to win two tiny AVX2 points.
Final-head exact-vendor receipts remain the delivery gate. All 16 neighboring
vector-parameter-home tests and the existing bounded-control tests pass too.

## Measured trip cutoff and final targeted checkpoint

The guard-only study used actual emitted LCCC assembly and changed only the
entry compare immediate in the five timed kernels. All variants were assembled
by the same GCC assembler. The gate proves their entire `.text` sections differ
at **exactly five immediate bytes** (and nowhere else). Compare against the
unchanged **threshold-16 assembly control**, not the compiler's own object
layout: the assemblers can choose different alignments/NOPs. Reproduction with
the saved 5d7d53b compiler needs `--guard-original-threshold 16`; the tuned
compiler's default is eight.

* AVX2: thresholds 4/8/12/16/32, five scans × six sizes, nine samples and at
  least 100 ms calibration. Four can lose (~16% for exclusive add at n=4);
  eight improves all five n=8 rows over the guard-16 control and all n=12 rows
  by 25–59%. Raising the threshold to 32 loses the 16/20-element wins.
* SSE2: thresholds 8/12/16, five scans × nine sizes (8–16 inclusive), nine
  samples, same calibration and byte controls. Eight improves the 8–15 rows;
  results at 16 mostly agree within noise because the executed path is the
  same. Full raw samples, not only favorable rows, are archived.
* The production compiler was then rebuilt with an **eight-element x86
  cutoff** and compared directly with saved 5d7d53b binaries, using each
  compiler's own assembler. This confirms the small-trip gains broadly, but
  **AVX2 exclusive-add/n=8 regresses ~2.5% against the prior scan plan** and
  ~3.6% against ablation in this run. Keep and disclose this tradeoff rather
  than claim every row wins. AArch64 remains at 16: emulation is not evidence
  for native tuning. Unsupported backends remain scalar.

Targeted final-code validation: **18/18 scan tests**, strict Clippy without
warnings, fmt, audit census at the original limits, 22-function trace census,
nine native modes and six cross modes: PASS. Native SSE2 Memcheck reports
**zero errors, zero live heap blocks**; GDB exits normally. The GCC 16.2
ASan/UBSan oracle build could not link because the cache has no
`libasan_preinit.o`, `libasan` or `libubsan`: **not run**, not a sanitizer pass.
`objtool`/`pahole` are absent; no results are claimed for them.

The relevant sections of all nine pinned LLVM files (including declaration
contracts) have now been reviewed against the implemented shape, guards,
resume/live-out repair, memory extent and profitability choices. This remains
a bounded source audit, not a claim to have audited every LLVM optimization or
beaten an LLVM-main binary. Final-head hosted exact-vendor receipts/CI still
need to be collected after this tuning commit.

## Multi-loop scheduling audit

A new two-scan witness reproduced a missed optimization: only one scan emitted
`[VEC-SCAN]`. The first scan returned to avoid stale CFG data, but the driver
runs the unrestricted vectorizer only in iteration zero; the late-minmax rerun
cannot finish the remaining scans. This was not a wrong-result reproduction.

The ladder now visits a bounded list of **original header labels**, refreshing
CFG/dominance, loop membership and volatile-access facts after a successful
rewrite before analyzing the next header. The same invalidation discipline
also covers a sibling map/reduction preceding a scan. Generated vector loops
and scalar tails are never added to the worklist. This avoids recursive
re-entry, repeated scalar-tail versioning, and relying on a nonexistent later
unrestricted pass. There is no extra CFG rebuild when no transform fires.

Regressions include a twelve-scan SSA fixture with dependent seeds (all twelve
transform, verified IR, a second pass changes nothing), two runtime scans with
an inter-scan seed expression, a scan/map/scan function, and a preceding
volatile recurrence. The exact trace contract now requires **27 transforms in
25 functions**, with the original five refused functions still scalar. All
native modes now produce `prefix-scan 785f06caf3167df2 21671`; cross-target
freestanding self-checks also pass. Historical receipts retain their original
checksum and source revision rather than being relabeled as final evidence.

Validation after this fix: **19/19 focused tests; 236/236 vectorizer-module
units; nine native and six cross configurations; neighboring ISA and dead-tail
contracts; native Memcheck (zero errors/leaks); strict Clippy/fmt/census/parity
and lane plan: PASS**. The 236-module-unit count includes the 12 scan matcher
and algebra tests; it is not an additional disjoint test count. No full local
CI suite was run. Hosted final-head validation remains the delivery gate.

## Neighboring affine-stencil wrong-code repairs

The final neighboring-pass audit converted the earlier affine-cast concern
into an actual C reproduction. Two FP stencils using `(uint8_t)i` and
`(int8_t)i` yielded **644 mismatches** in LCCC versus zero in GCC 16.2. The
pre-existing helper discarded cast widths and modeled both as unbounded
contiguous offsets. A separate defined-C call with a nonzero stencil start,
`n = INT_MIN`, and null pointers **faulted (signal 11)** even though the scalar
loop executes no iterations: the packed trip subtraction underflowed.

Repairs, not test exclusions:

* Extract the stencil/strict-reciprocal affine proof into
  `vectorize_stencil_affine.rs`. Every narrow intermediate and cast must fit
  the actual scalar IV range before extension. Pointer-width arithmetic keeps
  its low-address-bit semantics. Coefficient shifts use checked multiplication
  (Rust's `checked_shl` checks the count, not discarded bits). Duplicate
  definitions and unsupported conversions fail closed.
* Tie the tested comparison, phi seed and unit increment to their actual CFG
  edges. Prove the final header evaluation as well as body iterations. Only
  the branch's comparison is rewritten, not unrelated comparisons.
* Select zero packed trips when the original comparison has no iterations,
  **before** interpreting a wrapped subtraction as a work count. Positive-trip
  representability is checked; the unchanged scalar mirror retains all source
  accesses and boundaries.
* Keep profitable, proven forms: the codegen gate requires packed linear,
  unsigned-start and bounded-u8 stencils, while dynamic u8/i8/u16 indexing,
  narrowed destinations and a narrowed strict-reciprocal input stay scalar.
  This is range-based admission, not a blanket stencil or cast disable.

`vectorize_stencil_affine.c` compares complete arrays across all lengths 0–513,
exercises the 65536 halfword boundary, checks the strict ordered FP sum and
runs inaccessible-pointer zero-trip calls. It is both a standalone corpus
regression and part of the existing native/cross gate. FP contraction is off
for this fixture; the no-SIMD integer-only mode intentionally does not compile
its floating-point functions. Eight native stencil modes, six cross modes,
the standalone corpus, **239 vectorizer units** and **21 focused scan/emitter
units** pass (counts overlap, not 260 distinct tests).

The final intrinsic audit also hardened the existing scan shuffle control on
x86 and AArch64: wide, negative, floating and dynamic masks now reject exactly,
before emission, instead of truncating or defaulting. Those are malformed-IR
contract tests, not additional demonstrated source-C miscompiles. The pure
memory/read-width/vector-home/capture/fold metadata has been cross-checked.
The aggregate-call-carrier allowlist intentionally declines the new byte shift;
the scan's load/phi operands do not create an eligible call-carrier roundtrip,
so no source optimization was shown lost there and the ABI proof was not
broadened speculatively.

Post-repair targeted build/gates/strict Clippy/format/census/parity/lane plan all
pass. Panic census is **854 against the unchanged 855 baseline**; all other
limits hold. The extended gate's measured cost is recorded as 30.77 seconds,
not hidden from the shard plan. No full local CI was run.

## Compile cost and complete evidence transport

The eight-TU compile-cost receipt (`local-compile-cost-2c92aae.json`) is an
explicit historical checkpoint, measured before the stencil repair. Nine
rotated/reversed samples, CPU pinning, one warmup, complete compile-only
commands, all raw samples and object `.text` hashes are recorded. The six
non-scan TUs have identical text across current/ablation/5d7d53b; their median
compile ratios against 5d7d53b are 0.995–1.007. This selected small corpus is
not proof of a global compile-speed result. The scan-heavy regression TU costs
181 ms versus 84 ms ablated and emits 6148 versus 2180 text bytes; the one-scan
benchmark costs 34 ms versus 28 ms. Runtime gains do have compile/code-size
costs; no claim of universal efficiency is made.

The exact-vendor job at 2c92aae passed, but GitHub retained only ten timing
notices from its single step: provenance plus nine of thirty rows. Per-row
notices solved byte truncation, not the per-step count limit. The harness now
transports **all raw samples** as at most nine numbered zlib/base64 packets
plus provenance, each under 3500 bytes. Packet counts, indices, SHA-256 and
roundtrip reconstruction are tested, including missing/duplicate/corrupt
negative controls; the ordinary JSON artifact still holds every derived
statistic. Collection must verify the complete packet set, never extrapolate
from the first nine favorable rows. Final-head hosted results remain required.

## Delivery evidence and reproducibility

The final local source checkpoint passed native SSE2 Memcheck for **both**
regression programs (zero errors and zero live heap blocks), and both GDB runs
exited normally. The nine downloaded LLVM source hashes were reverified against
the committed manifest. The latest-head hosted result and all thirty exact
GCC/Clang/ICX timing rows belong to the PR's delivery report; do not substitute
an older commit's green checks or incomplete annotations.

To reconstruct timing evidence, save the Intel check run's annotations via
GitHub's current REST API (`check-runs/<id>/annotations?per_page=100`; the PR
identifies the actual check-run ID). Decode all `Prefix scan receipt ` notices:

```python
import json
import sys

sys.path.insert(0, "scripts")
from benchmark_prefix_scans import unpack_receipt

with open("annotations.json") as stream:
    annotations = json.load(stream)
packets = [json.loads(a["message"]) for a in annotations
           if a["title"].startswith("Prefix scan receipt ")]
report = unpack_receipt(packets)
with open("prefix-scan-raw.json", "w") as stream:
    json.dump(report, stream, indent=2)
```

The decoder rejects missing, duplicate, mixed or corrupt packets. Each row's
`rounds`, `elements` and `samples_s` reproduce median nanoseconds per element
and competitor/LCCC ratios. `paired_over_lccc` in the ordinary CI artifact
uses the fixed bootstrap seed/algorithm in the benchmark script. Raw timing
samples, short-sample flags, CPU affinity, toolchain identities, source/binary
hashes and the exact git head are preserved; metadata is not independent
engineering approval. Published wins must be bounded to these workloads and
include losing rows, not just the best ratios.

### Confirmed ICX signed-byte vectorizer defect and oracle policy

Hosted validation initially stopped in the ICX stencil executable. The first
FP-model explanation was **not** the cause: ICX **2026.2.1** also fails with
`-fno-fast-math -fp-model=strict`. An intermediate diagnostic combination of
`-fp-model=precise -ffp-contract=off` triggered an overriding-option error under
`-Werror`; no warning was suppressed. That conflicting combination is removed.

The first mismatch is `n=128`, output index `127`: **511 instead of 255**.
`stencil_signed_cast_probe.c` is a minimal, self-contained reproducer. It
checks the implementation's `(int8_t)128 == -128` at runtime, uses only exact
binary32 integer values, and keeps **even the erroneous access** inside
`input[257]`. With the base at `input + 128`, the correct operands are
`input[255]` and `input[0]`. The packed ICX path reads `input[256]` instead.

The emitted loop sign-extends only its group base and performs two contiguous
four-float loads. At group base 124, the shifted load's last lane crosses the
signed-byte boundary without wrapping. O0/O1 and O2 with loop/SLP vectorization
disabled pass; strict O2, O2 with `-fwrapv`, and O2 with
`-fno-strict-overflow` fail. A **separate GCC-16.2 O2 driver** linked to the ICX
O2 kernel also returns 511, ruling out a miscompiled ICX test driver.

The complete 12 controls, two split-TU controls, emitted assembly, source hashes
and verified merge-checkout identity are retained in
`icx-stencil-diagnosis-f3bb4a2.json`. They came from check **144745633793**, via a
complete SHA-256-checked annotation packet. This is observed upstream wrong
code, not a passing ICX result. The saved same-PR 5d7d53b LCCC compiler before
the stencil repair also returns 511 on the minimal witness; current LCCC
returns 255. Those checkpoints are not mislabeled as pre-PR baselines.

**Owner-approved policy:** ICX is excluded from the **stencil correctness
oracle set**, rather than blocking this PR on a defect in the supplied external
compiler. The report explicitly lists the exclusion and its evidence. LCCC's
full native/cross stencil matrix and the exact GCC-16.2/Clang-23.1.6 strict
oracles retain every case and assertion. No candidate optimization is disabled
and no O0/no-vector result substitutes for a required O2 result. Integer scan
correctness and timing comparisons with exact ICX remain separately
checksum-gated; the stencil exclusion is not a universal ICX endorsement.

### Expanded local timing checkpoint

`local-delivery-{avx2,sse2}-3bac051.json` retains a clean **3bac051** measurement
checkpoint: five kernels, six lengths, nine pairs, all raw times and hashes.
Its compiler binary and timing-source hashes match the delivered source-code
checkpoint; later changes concerned the oracle investigation/reporting. The
original checkout identity is preserved, not rewritten to a final CI head.

| Local ISA | Comparator | Median-ratio wins | Competitor/LCCC range |
|---|---|---:|---:|
| AVX2 | same-binary scan ablation | 29/30 | 0.9998–2.4306 |
| AVX2 | GCC 16.2 | 30/30 | 1.0234–2.4655 |
| SSE2 | same-binary scan ablation | 30/30 | 1.0435–2.1129 |
| SSE2 | GCC 16.2 | 30/30 | 1.0430–2.0384 |

No short-sample flag was set. These are descriptive median-ratio counts, not
claims that every row is statistically significant. The AVX2 ablation result
near 1 is a near tie, not a hidden win. This local GCC-only checkpoint does not
substitute for the final exact three-vendor hosted timing receipt.
