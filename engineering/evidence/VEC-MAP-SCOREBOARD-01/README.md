# VEC-MAP-SCOREBOARD-01 — map scoreboard reconciliation

Status: the reconstructed six-kernel baseline and the earlier narrow
guarded-store candidate remain separately preserved in `baseline.json` and
`candidate-measurements.json`. The current implementation includes three-way
nested select-mask-load fusion, cache-aware predicate deferral, and register
preservation for the outer nested-select mask across its intervening compare.
The latest six-shape seven-round screen is
`post-predicate-preserve-full-measurements.json`, with assembly in
`post-predicate-preserve-full-assembly/`; it supersedes the earlier
`final-measurements.json` snapshot. The original candidate table below
measures only the earlier narrow guarded-store implementation, not later
guarded-store extensions or the nested-select lowering.

## Scope kept separate

The fixture contains six named kernels and emits assembly per compiler/opt arm:

1. `abs_ternary` — `src > 0 ? src : -src`, 8192 fixed trips.
2. `select_of_load` — one-level select between two indexed loads, with a
   pointer-parameter kernel and a runtime trip of 8192.
3. `ksel_ch` — fused nested select-mask-load shape, pointer parameters, and a
   runtime trip of 4096.
4. `conditional_store` — the original 8192-trip fixed conditional store.
5. `kcond_constant` — fused guarded store, 65536 constant trips.
6. `kcond_dynamic` — the same guarded-store expression with a runtime trip of
   4096.

For the select kernels, the driver invokes noinline adapters that pass the
fixed backing arrays and runtime trip to separately compiled kernel functions.
Kernel and driver translation units are not linked with LTO.

The historical comparison points from `docs/FOLLOWUP-2026-12-10-PR1265.md`
remain hypotheses. `/home/user/bench/perf4.c` was unavailable, so the checked-in
C fixtures reconstruct the documented expressions and sizes but cannot prove
byte-for-byte identity with the historical source. Keep this caveat attached to
any comparison with the old figures.

## Baseline and candidate results

Ratios are paired median runtime `LCCC / GCC 16 -O3`; above 1 means LCCC is
slower. Each column is `LCCC -O2 / GCC -O3`, then `LCCC -O3 / GCC -O3`.
The candidate scope is guarded-store admission and scalar-tail handling.
Unrelated rows are included for context, not as cross-run regression or
improvement claims; each run used separate randomized timing blocks.

| Kernel | Frozen baseline O2 / O3 | Candidate run O2 / O3 |
|---|---:|---:|
| `abs_ternary` | 1.042 / 1.011 | 1.015 / 0.998 |
| `select_of_load` | 1.034 / 1.058 | 1.057 / 1.049 |
| `ksel_ch` | 2.676 / 2.719 | 2.921 / 2.609 |
| `conditional_store` | 0.963 / 0.983 | 0.958 / 0.984 |
| `kcond_constant` | 0.967 / 0.971 | 0.949 / 0.951 |
| `kcond_dynamic` | **11.274 / 10.935** | **0.874 / 0.902** |

For `kcond_dynamic` (trip 4096), the baseline 95% paired-median bootstrap
intervals are `[10.635, 11.442]` at LCCC `-O2` and `[10.498, 11.377]` at
LCCC `-O3`. Candidate intervals are `[0.799, 0.930]` and `[0.815, 0.922]`.
Median LCCC time per call changed from 4133 ns (`-O2`) / 4103 ns (`-O3`) to
346 ns / 344 ns in these separate seven-block runs. The candidate assembly has
a packed compare, masked value load, masked store, and an exact conditional
scalar tail. This is a VM screening result, not a Raptor Lake claim.

Raw baseline evidence and assembly are in `baseline.json` and `assembly/`.
The separate candidate run, including raw samples, exact-output checks,
commands, hashes, toolchain/hardware identity, and paired intervals, is in
`candidate-measurements.json` and `candidate-assembly/`. `candidate.json`
records the selected scope and remaining gates. Both runs used seven paired
blocks per kernel; every accepted arm was at least 200 ms. For the dynamic
candidate row, the shortest accepted arm sample was 380 ms. Exact-output mode
checked all six kernels across three deterministic seeds and all three arms;
timed checksums matched in every paired block.

## Initial three-way `ksel_ch` fusion checkpoint

This initial nested-select measurement is distinct from the guarded-store
candidate rows above and is superseded by the final AVX2-gated results below.
The vectorizer recognizes the exact
`outer ? (inner ? x[i] : y[i]) : z[i]` masked-load tree and emits one internal
three-way op. Its x86 path forms disjoint path masks, issues three fault-safe
masked loads, and ORs the zero-filled lane results. The existing
`map_select_semantics.c` bit-exact `ksel_ch` check exercises the vector body,
NaN/equality cases, and scalar tail; the codegen gate additionally pins the
three masked loads and two ORs, with an upper bound on remaining frame moves.

The saved seven-round run is `threeway-experiment-measurements.json`; its
per-arm assembly is in `threeway-experiment-assembly/`. It used the current
local worktree at HEAD `2e653b160a04c85364f7e8e031fcf57d7e8ec28b` (dirty at
measurement), GCC 16.2 and Clang 23.1.7. Exact-output checks passed for all
three seeds across all four arms, and all paired timed checksums matched.
The paired median ratios (LCCC / reference, 95% bootstrap interval) were:

| Comparison | `-O2` / reference | `-O3` / reference |
|---|---:|---:|
| GCC 16.2 `-O3` | 1.832 [1.801, 1.877] | 1.868 [1.835, 1.875] |
| Clang 23.1.7 `-O3` | 0.482 [0.461, 0.488] | 0.493 [0.475, 0.498] |

Median time was 1.806 µs (`-O2`) / 1.828 µs (`-O3`) per call for LCCC,
0.986 µs for GCC, and 3.704 µs for Clang. In the captured LCCC `-O3`
`bench_ksel_ch` loop, frame-referencing vector moves fell from nine in the
saved pre-experiment assembly to four: the remaining four are two predicate
homes, one predicate reload, and the fused result home. The body now has three
masked loads and two ORs instead of three standalone masked-load results plus
two blends. This is evidence that the prior stack-heavy generic lowering was a
contributor, not proof that it explains the entire gap: LCCC remains about
1.87× slower than GCC in this run. The old and new timings were separate
randomized runs, so their ratio is suggestive rather than a paired causal
estimate. ICX 2026.2 was unavailable and is not included.

## Cache-aware predicate deferral follow-up

A source-level trace confirmed the nested-select consumer positions: the
outer predicate is argument 0 and the last-produced inner predicate is
argument 1 of `SelMaskLoad3*`. The first comparison must remain homed across
the second comparison, but the inner mask is consumed directly by the fused
op. The fused result is normally consumed by the adjacent `VecStoreF32x8`.
The generic deferral analysis did not classify `SelMaskLoad3*` as a
cache-aware consumer or vector SSA producer, so the inner mask and fused
result could each take avoidable frame round trips.

The follow-up adds the four `SelMaskLoad3*256` variants to those two analysis
sets. The x86 emitter resolves a pending mask into an unassigned YMM bank
before loading its peer; when two banks cannot be guaranteed, it commits the
pending value before the homed fallback reads its canonical slot. Regression
coverage checks the deferral use positions, direct inner-mask consumption,
result-to-store deferral, both pending-mask positions, and commit-before-read
ordering in the fallback. The existing semantic and codegen shell regression
also passes.

The first full post-VDEFER checkpoint is `post-vdefer-measurements.json`,
with emitted assembly in `post-vdefer-assembly/`. It used seven paired rounds
on the same 2-vCPU Xeon VM; exact-output checks passed for all six kernels,
three seeds, and all four compiler/optimization arms, and every timed paired
checksum matched. Its `ksel_ch` assembly has two frame-referencing vector
moves (the outer predicate home and reload), down from four in the preceding
all-shape capture; the inner predicate no longer takes its own home and the
fused result flows directly to the store. This static sequence change is
consistent with the timing trend, but the runs were not paired across source
versions and do not establish a causal speedup.

The fresh medians and LCCC `-O3` paired ratios (95% bootstrap intervals) are:

| Kernel | Median ns/call (LCCC O2 / O3; GCC O3; Clang O3) | LCCC O3 / GCC O3 | LCCC O3 / Clang O3 |
|---|---|---:|---:|
| `abs_ternary` | 697.43 / 695.82; 727.99; 865.69 | 0.973 [0.909, 0.990] | 0.806 [0.798, 0.843] |
| `select_of_load` | 1201.68 / 1199.37; 1180.08; 4642.11 | 1.012 [0.935, 1.019] | 0.260 [0.252, 0.265] |
| `ksel_ch` | 1477.55 / 1646.90; 989.23; 3675.29 | 1.656 [1.489, 1.713] | 0.439 [0.402, 0.451] |
| `conditional_store` | 899.92 / 902.42; 984.11; 997.37 | 0.919 [0.901, 0.943] | 0.905 [0.902, 0.911] |
| `kcond_constant` | 7477.80 / 7612.17; 7952.59; 8118.90 | 0.949 [0.909, 0.970] | 0.926 [0.920, 0.949] |
| `kcond_dynamic` | 321.34 / 320.57; 363.70; 313.43 | 0.893 [0.849, 0.913] | 1.032 [1.014, 1.044] |

At this checkpoint `ksel_ch` remained about 1.66x slower than GCC, and
`kcond_dynamic` was about 3.2% slower than Clang. `select_of_load` was close
to GCC, with its paired interval including 1. A separate focused `ksel_ch`
rerun reported LCCC/GCC 1.544 [1.515, 1.583] at `-O3`; this is supporting
screening evidence only, not a physical-client result. The later mask-schedule
and final all-shape measurements are recorded below. ICX 2026.2 was not
available.

## Mask scheduling follow-up and pre-register-preservation checkpoint

The retained emitter schedule computes both disjoint x/y path masks before
the first masked load. This keeps the y-mask instruction off the first load's
dependency chain; a targeted codegen assertion pins that order. A second
experiment put the z mask in an extra free YMM register and issued all three
loads before the OR merges. It passed the same correctness checks, but the
focused seven-round LCCC/GCC `-O3` ratio was 1.501 [1.486, 1.510], versus
1.490 [1.483, 1.529] for the previous schedule. Those intervals overlap and
the extra-register path showed no measured gain, so it was reverted; its
assembly and measurements remain in `ksel-parallel-assembly/` and
`ksel-parallel-measurements.json` for auditability.

The previous full run on the final AVX2-gated source is
`final-measurements.json`, with assembly in `final-assembly/`. It has seven
paired rounds and exact-output checks for all six kernels across three seeds
and all four LCCC/GCC/Clang arms; every timed paired checksum matched. In that
pre-register-preservation `ksel_ch` assembly there were two
frame-referencing vector moves, the outer predicate home and its reload; the
inner predicate and fused result remained in registers. The LCCC `-O3`/GCC
`-O3` paired median ratio was 1.504 [1.490, 1.673] in this full run; the
separate focused mask-schedule run was 1.490 [1.483, 1.529]. These are
historical screening checkpoints, not the latest source measurement.

That checkpoint's medians and LCCC `-O3` paired ratios (95% bootstrap
intervals; ratio below 1 means LCCC is faster) were:

| Kernel | Median ns/call (LCCC O2 / O3; GCC O3; Clang O3) | LCCC O3 / GCC O3 | LCCC O3 / Clang O3 |
|---|---|---:|---:|
| `abs_ternary` | 703.16 / 713.41; 716.97; 865.14 | 0.997 [0.981, 1.005] | 0.821 [0.811, 0.826] |
| `select_of_load` | 1191.20 / 1191.37; 1170.62; 4634.94 | 1.023 [1.012, 1.026] | 0.258 [0.254, 0.262] |
| `ksel_ch` | 1486.08 / 1487.58; 987.40; 3658.29 | 1.504 [1.490, 1.673] | 0.407 [0.400, 0.429] |
| `conditional_store` | 899.30 / 900.25; 985.20; 1010.37 | 0.911 [0.894, 0.936] | 0.896 [0.890, 0.900] |
| `kcond_constant` | 7481.03 / 7503.86; 7949.69; 7981.30 | 0.943 [0.926, 0.950] | 0.935 [0.921, 0.941] |
| `kcond_dynamic` | 321.39 / 322.01; 365.25; 323.20 | 0.889 [0.847, 0.903] | 0.990 [0.969, 1.033] |

At that earlier checkpoint `ksel_ch` was about 50% slower than GCC, while
`select_of_load` was about 2.3% slower with an interval excluding 1.
`kcond_dynamic` was at parity with Clang within its interval and `abs_ternary`
was at parity with GCC; the conditional-store and constant-guard kernels
were faster than both references. The following outer-mask preservation
follow-up supersedes those runtime conclusions for the current source. All
results remain VM-specific, not a Raptor Lake measurement or a universal
compiler-parity claim. ICX 2026.2 was unavailable and was not measured.

## Outer nested-select mask preservation and latest measurements

The `ksel_ch` loop computes `outer = (a[i] < b[i])`, then `inner =
(a[i] > 0)`, before `outer ? (inner ? x[i] : y[i]) : z[i]`. The previous
emitter homed `outer` to a frame slot before the second compare and reloaded it
for the fused three-way select. The two frame-referencing vector moves were
inside the packed loop, not merely prologue overhead.

The deferral analysis now admits that mask across exactly one independent
256-bit compare only when its sole consumer is `SelMaskLoad3*`. Before that
compare, the x86 emitter moves the pending mask from the reserved scratch
pair into a free allocator-unowned YMM bank; it does so only when there is
capacity for the peer mask as well. The compare retires its scratch banks
without discarding that explicit live claim. The fused consumer counts only
masks without an assigned/live home when deciding whether it can consume the
pending peer directly. Other intervening intrinsics, multiple compares, or
insufficient free-register capacity remain conservative and use the valid
stack-home path. Unit tests cover the narrow deferral window, non-compare
rejection, preservation across the compare, single-free-bank peer resolution,
and the existing spill-backed fallback. The shell codegen gate now requires
zero vector frame moves in the nested-select loop while retaining three
fault-safe masked loads and two OR merges.

Focused seven-round screens are preserved as `pre-predicate-preserve-` and
`post-predicate-preserve-` measurements/assembly. In those independent runs,
LCCC `-O3` `ksel_ch` changed from 1531.72 ns/call (GCC 16.2 `-O3`: 985.95;
paired LCCC/GCC ratio 1.542 [1.412, 1.703]) to 965.33 ns/call (GCC: 994.97;
ratio 0.975 [0.963, 0.979]). The captured loop assembly loses the mask
store/reload pair; the outer mask stays in `%ymm14`, the inner in `%ymm7`, and
the masked-load/OR sequence remains. The source-version runs were not paired
across builds, so the timing change is strong screening evidence consistent
with the assembly change, not an isolated causal estimate or a client-hardware
guarantee. The focused post-change `select_of_load` screen was 1.015
[0.991, 1.048] LCCC/GCC and therefore included parity.

The current six-shape seven-round comparison is
`post-predicate-preserve-full-measurements.json`, with assembly in
`post-predicate-preserve-full-assembly/`. Exact output, scalar-reference
bit-checks, and timed paired checksums passed for all six reconstructed
kernels, three deterministic seeds, and all four LCCC/GCC/Clang arms.
Medians and LCCC `-O3` paired ratios (95% bootstrap intervals; below 1 favors
LCCC) are:

| Kernel | Median ns/call (LCCC O2 / O3; GCC O3; Clang O3) | LCCC O3 / GCC O3 | LCCC O3 / Clang O3 |
|---|---|---:|---:|
| `abs_ternary` | 703.77 / 697.72; 708.22; 861.62 | 0.992 [0.976, 0.999] | 0.813 [0.807, 0.821] |
| `select_of_load` | 1196.50 / 1192.30; 1172.44; 4666.82 | 1.015 [1.009, 1.040] | 0.256 [0.252, 0.259] |
| `ksel_ch` | 951.60 / 954.75; 989.58; 3661.37 | 0.963 [0.953, 0.975] | 0.262 [0.259, 0.264] |
| `conditional_store` | 902.88 / 904.52; 984.26; 997.49 | 0.919 [0.897, 0.928] | 0.901 [0.889, 0.905] |
| `kcond_constant` | 7729.98 / 7581.81; 8066.97; 8103.34 | 0.957 [0.917, 0.992] | 0.942 [0.923, 1.019] |
| `kcond_dynamic` | 330.53 / 324.24; 363.45; 315.87 | 0.905 [0.880, 0.916] | 1.034 [0.974, 1.097] |

`ksel_ch` is no longer a measured GCC lag in this run. `select_of_load` is
still about 1.5% slower than GCC in the six-shape screen, although the focused
post-change run included parity; its small gap warrants caution on this shared
VM. Assembly inspection found one concrete next lead: LCCC constructs the
all-ones vector used for the false-arm mask inside the vector loop, whereas
GCC materializes its all-ones register before the loop. No safe hoisting fix
has been implemented or measured. `kcond_dynamic` is at parity with Clang
within the full-run interval. The host remains a shared 2-vCPU Xeon VM; ICX
2026.2 was unavailable, and the fixture still reconstructs rather than
byte-for-byte restores the unavailable historical benchmark.

## Current implementation scope and safeguards

The earlier guarded-store candidate is documented in `candidate.json` and
`candidate-measurements.json`; its new admission was a single-comparison
dynamic guard. Those measurements are useful evidence for that kernel shape
only; they are not a benchmark of every path in the current expanded PR.

The current implementation retains the floor-quotient packed loop, hardware
masked value loads/stores, exact scalar tail, and runtime dependence check for
uncertain aliases. It additionally:

- supports multi-term `&&`/`||` guards by masking each later condition load
  with the preceding short-circuit path; the scalar remainder reconstructs
  the branch CFG and only forms the destination address, loads the value tree,
  and stores on the taken path;
- supports constant non-width-divisible trips through the same quotient plus
  exact scalar remainder;
- treats a source as total only when its base is a direct zero-offset global,
  the complete known object extent covers the trip, and the byte calculation
  is valid in the exit comparison's signed/unsigned domain; shifted, unknown,
  and undersized sources retain masked loads;
- keeps explicitly volatile loads/stores and accesses to `semantic_volatile`
  allocas out of vectorized loops, while not mistaking a compiler-private
  non-promotable alloca for a semantic volatile object; and
- fails closed for unsupported masked-memory widths or unavailable target
  forms;
- keeps the nested three-way select-mask-load fusion x86 AVX2-only. Even its
  `Ps`/`Pd` variants use 256-bit integer path-mask operations, so AVX1/SSE2
  and non-x86 targets remain on their scalar fallback. The vectorizer has an
  AVX2 gate and the backend asserts it rather than emitting an unsupported
  YMM integer instruction.

Regression pins include exhaustive dynamic tails, constant odd tails,
all-false guards over `PROT_NONE` sources, short-circuit guard-page cases,
shifted/undersized global bounds, read-only destinations, overlapping-pointer
fallback, and explicit volatile load/store kernels. Unit and codegen tests
also pin the AVX1 scalar fallback (including a `-mavx -mno-avx2` compile), the
backend's AVX2 fail-closed assertion, and stack-homed stream-base handling in
both fused-emitter paths. Codegen checks require the masked load/store pairs
in admitted kernels and verify that the volatile kernels remain scalar. The
global-bound fixture uses a physical adjacent guard
page when the linker layout permits; its codegen pins are unconditional.

No performance rerun has yet measured the expanded multi-condition or constant
odd-trip paths. The historical single-comparison ratios below must not be
extrapolated to them.

## Measurement protocol

`scoreboard_runner.py` compiles the kernel and driver separately for LCCC
`-O2`, LCCC `-O3`, GCC 16.2 `-O3`, and Clang 23.1.7 `-O3`, all with
`-mavx2 -mfma`; GCC 16.2 links each object pair. ICX 2026.2 is optional and
was unavailable in this environment. Exact-output mode compares exit status
and stdout/stderr across arms, and the driver independently checks every
output float bit against a scalar reference. Each paired block uses one shared
seed and randomized arm order. The timed interval contains only repeated
calls to the noinline kernel; initialization, checks, and checksums are outside
it. The harness enforces at least 200 ms per accepted arm sample (default
target 300 ms) and stores raw samples, repetitions, ratios, confidence
intervals, commands, hashes, assembly, and environment identity.

The host is a 2-vCPU Intel Xeon VM. It is screening hardware, not Raptor Lake.

## Reproduce

After building the fastbuild compiler and restoring the GCC/Clang wrappers, a
fresh run can be kept separate from the saved evidence with:

```sh
source "$HOME/.cache/lccc/agent-toolchains/env.sh"
python3 engineering/evidence/VEC-MAP-SCOREBOARD-01/scoreboard_runner.py \
  --lccc "$PWD/target/fastbuild/lccc" \
  --gcc "$HOME/.cache/lccc/agent-toolchains/bin/gcc-16" \
  --clang "$HOME/.cache/lccc/agent-toolchains/bin/clang-23" \
  --rounds 7 --target-sample-ms 300 --minimum-sample-ms 200 \
  --work-dir /tmp/VEC-MAP-SCOREBOARD-01-work \
  --assembly-dir /tmp/VEC-MAP-SCOREBOARD-01-assembly \
  --output /tmp/VEC-MAP-SCOREBOARD-01-measurements.json
```

Always override the runner's output/assembly/work paths for a rerun. The
frozen `baseline.json`/`assembly/` and earlier `candidate-measurements.json`/
`candidate-assembly/` remain separate from current experiments.
