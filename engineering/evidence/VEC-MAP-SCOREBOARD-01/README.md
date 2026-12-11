# VEC-MAP-SCOREBOARD-01 — map scoreboard reconciliation

Status: the reconstructed six-kernel baseline is complete, and the dynamic-trip
conditional-store gap reproduces on the screening VM. A narrowly scoped
single-comparison dynamic guarded-store candidate has been implemented and
measured separately; the frozen baseline remains in `baseline.json`.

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

## Candidate scope and safeguards

The candidate admits dynamic guarded stores only when their guard is one
comparison. The vector loop covers `floor(trip / packed_width)` full groups,
uses hardware masked value loads/stores, and resumes in a scalar tail that
branches on the original guard before evaluating the value tree. Streams whose
pointers may overlap use the existing runtime dependence check and fall back
to that exact scalar loop when the dependence is unsafe.

Dynamic short-circuit guards remain scalar. Short-circuit constant guards are
admitted only with a constant divisible trip, alias-free streams, and
proven-total condition inputs. Constant guarded trips that are not divisible
by packed width and unsupported masked-memory element types remain scalar.

Regression pins include an odd dynamic tail, an all-false guard with a
`PROT_NONE` value stream (including the scalar tail), a read-only destination,
and a loop-carried overlapping-pointer case. Codegen asserts dynamic masked
load/store pairs and preserves the short-circuit declines.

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
