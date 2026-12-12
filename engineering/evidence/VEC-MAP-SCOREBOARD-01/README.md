# VEC-MAP-SCOREBOARD-01 — map scoreboard reconciliation

Status: the reconstructed six-kernel baseline and a narrow single-comparison
dynamic guarded-store implementation were measured separately; the frozen
baseline remains in `baseline.json`. The current PR extends that implementation
with dynamic short-circuit path masks, constant odd tails, stricter global
extent proofs, and volatile-access fallbacks. The recorded candidate
measurements below are from the earlier narrow implementation and do NOT
measure these later extensions.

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

## Current implementation scope and safeguards

The table above and `candidate-measurements.json` record an earlier, narrow
candidate whose new admission was a single-comparison dynamic guard. Those
measurements are useful evidence for that kernel shape only; they are not a
benchmark of the current expanded PR.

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
  forms.

Regression pins include exhaustive dynamic tails, constant odd tails,
all-false guards over `PROT_NONE` sources, short-circuit guard-page cases,
shifted/undersized global bounds, read-only destinations, overlapping-pointer
fallback, and explicit volatile load/store kernels. Codegen checks require the
masked load/store pairs in admitted kernels and verify that the volatile
kernels remain scalar. The global-bound fixture uses a physical adjacent guard
page when the linker layout permits; its codegen pins are unconditional.

No performance rerun has yet measured the expanded multi-condition or constant
odd-trip paths. The historical single-comparison ratios below must not be
extrapolated to them.

## Measurement protocol

`bench_scoreboard.py` compiles the kernel and driver separately for LCCC
`-O2`, LCCC `-O3`, and GCC 16.2 `-O3`, all with `-mavx2 -mfma`; GCC 16.2
links each object pair. Exact-output mode compares exit status and stdout/stderr
across arms, and the driver independently checks every output float bit against
a scalar reference. Each paired block uses one shared seed and randomized arm
order. The timed interval contains only repeated calls to the noinline kernel;
initialization, checks, and checksums are outside it. The harness enforces at
least 200 ms per accepted arm sample (default target 300 ms) and stores raw
samples, repetitions, ratios, confidence intervals, commands, hashes, assembly,
and environment identity.

The host is a 2-vCPU Intel Xeon VM. It is screening hardware, not Raptor Lake.

## Reproduce

After building the compiler, a candidate rerun can be kept separate from the
frozen evidence with:

```sh
source "$HOME/.cache/lccc/agent-toolchains/env.sh"
source engineering/verification/agent-env.sh
python3 engineering/evidence/VEC-MAP-SCOREBOARD-01/bench_scoreboard.py \
  --output /tmp/VEC-MAP-SCOREBOARD-01-candidate.json \
  --assembly-dir /tmp/VEC-MAP-SCOREBOARD-01-candidate-assembly
```

The default output path is `baseline.json`, so always override it for a rerun.
Candidate source and binary hashes are recorded in the separate candidate
measurement document. `assembly/` is the captured pre-candidate baseline;
`candidate-assembly/` is the captured candidate output.
