# VEC-MAP-SCOREBOARD-01 — map scoreboard reconciliation

Status: the reconstructed six-kernel baseline and a narrow single-comparison
dynamic guarded-store implementation remain frozen in `baseline.json` and
`candidate-measurements.json`. A new tracked, reconstructed harness has also
measured the expanded current shapes; its raw results and assembly are kept
separately in `expanded-measurements.json` and `expanded-assembly/`. The current
implementation extends the narrow candidate with dynamic short-circuit path
masks, constant odd tails, stricter global extent proofs, and volatile-access
fallbacks. Historical measurements below still describe only the earlier
single-comparison implementation.

## Scope kept separate

The six historical fixture kernels emit assembly per compiler/opt arm:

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

## Expanded current-shape run

`expanded-measurements.json` is a separate seven-block run of the six legacy
kernels plus four extension probes: dynamic `&&`, dynamic `||`, a three-term
mixed short-circuit guard, and an 8193-element constant trip. Each row uses
three deterministic correctness seeds and four arms: LCCC `-O2`/`-O3`, GCC 16
`-O3`, and Clang 23 `-O3`; ICX was unavailable and is explicitly recorded as
omitted. All 30 kernel/seed combinations passed exact stdout/stderr/exit
comparison across arms, and the driver independently compared every output
float bit against a scalar reference. Every timed paired block also had
identical checksums.

Ratios below are paired median `LCCC / GCC 16 -O3`; a value above 1 means
LCCC is slower. The deterministic-bootstrap 95% intervals are in the raw JSON.

| Expanded kernel | LCCC `-O2` / GCC | 95% interval | LCCC `-O3` / GCC | 95% interval |
|---|---:|---:|---:|---:|
| `abs_ternary` | 1.040 | [0.968, 1.055] | 1.020 | [0.959, 1.069] |
| `select_of_load` | 1.042 | [0.987, 1.122] | 1.026 | [0.980, 1.174] |
| `ksel_ch` | 0.912 | [0.883, 0.922] | 0.886 | [0.877, 0.967] |
| `conditional_store` | 0.989 | [0.941, 0.997] | 0.980 | [0.882, 0.991] |
| `kcond_constant` | 0.956 | [0.756, 1.028] | 0.962 | [0.718, 1.006] |
| `kcond_dynamic` | 0.902 | [0.866, 0.980] | 0.853 | [0.785, 0.960] |
| `kcond_dynamic_and` | 0.995 | [0.903, 1.069] | 0.986 | [0.954, 1.054] |
| `kcond_dynamic_or` | 1.001 | [0.973, 1.010] | 1.004 | [0.942, 1.018] |
| `kcond_dynamic_mixed` | **1.510** | **[1.447, 1.520]** | **1.517** | **[1.493, 1.621]** |
| `kcond_odd` | 1.006 | [0.992, 1.027] | 1.004 | [0.997, 1.016] |

The mixed three-term guard is a repeatable performance gap: LCCC is about
51–52% slower than GCC on this reconstructed kernel. Its assembly has stack
spills for intermediate masks inside the packed loop; GCC and Clang keep the
masks in registers. This identifies a follow-up optimization opportunity, not
a correctness failure. Both LCCC/GCC bootstrap intervals remain above 1 despite
some block-to-block noise. The single `&&`, `||`, and odd-trip rows are within
parity on this screening run. These are VM results, not Raptor Lake claims, and
the historical six-kernel table above remains a separate run with its original
harness hash.

## Measurement protocol

The tracked `bench_scoreboard.py` is a reconstruction: the original ignored
runner was absent from the checkout, although its hash and protocol metadata
remain in the frozen JSON. The reconstructed harness emits its own source hash
and writes new output separately; it does not claim byte-for-byte reproduction
of that missing program. It compiles kernel and driver translation units
separately without LTO for LCCC `-O2`/`-O3`, GCC 16 `-O3`, and Clang 23 `-O3`
(all `-mavx2 -mfma`); GCC 16 links each object pair. Exact-output checks,
per-float scalar-reference checks, paired shared seeds, deterministic
randomized arm order, and checksum checks are performed as described above.
The timed interval contains only repeated calls to the noinline kernel;
initialization, checks, and checksums are outside it. Seven paired blocks are
used by default; each accepted arm sample is at least 200 ms (target 300 ms).
Raw samples, repetitions, ratios, confidence intervals, commands, hashes,
assembly, and host/toolchain identity are recorded in the JSON.

The host is a 2-vCPU Intel Xeon VM. It is screening hardware, not Raptor Lake.

## Reproduce

After building the compiler, keep a rerun separate from all frozen evidence:

```sh
source "$HOME/.cache/lccc/agent-toolchains/env.sh"
source engineering/verification/agent-env.sh
python3 engineering/evidence/VEC-MAP-SCOREBOARD-01/bench_scoreboard.py \
  --output /tmp/VEC-MAP-SCOREBOARD-01-rerun.json \
  --assembly-dir /tmp/VEC-MAP-SCOREBOARD-01-rerun-assembly
```

The script defaults to `/tmp/VEC-MAP-SCOREBOARD-01-current.json`; specifying
both paths as above preserves any previous rerun. `baseline.json` and
`assembly/` remain the frozen pre-candidate evidence; `candidate-measurements.json`
and `candidate-assembly/` remain the earlier narrow-candidate evidence. The
expanded current-shape run is kept separately in `expanded-measurements.json`
and `expanded-assembly/`.
