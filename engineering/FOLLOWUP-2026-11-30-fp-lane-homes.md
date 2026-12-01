# FP lane extracts get register homes by default (2026-11-30)

`VecExtractLaneF32x4/F32x8/F64x2/F64x4` produce a scalar `float`/`double` out
of a vector.  Since 2026-10-06 the register allocator has been able to give
that scalar an XMM register like any other scalar FP value, behind the opt-in
`CCC_FP_EXTRACT_HOMES`; by default the lane was written to a stack slot and
read back by its consumer.  This note records why the default is now the
register, and what the switch is called now: **`CCC_NO_FP_EXTRACT_HOMES`**
(present = lanes in slots, the old default).

## What was known

`FOLLOWUP-2026-10-06-ivsr-domain-audit.md` §2.1 and
`FOLLOWUP-2026-10-07-perf-ivsr-ptradd.md` §5 kept the homes opt-in on one
measurement, taken on a host that is no longer available:

| nbody, `-O2 -march=x86-64-v3` | homes OFF | homes ON |
|---|---|---|
| Callgrind `Ir` | 2,700,122,542 | 2,400,122,541 (−11.1%) |
| wall clock, median of 15 | 224.51 ms | 366.42 ms (**+63.2%**) |

with every simulated cache and branch metric flat, and the instruction "Do not
re-propose enabling it on the strength of an instruction count, a `.text`
size, or a static matrix."  The mechanism was never found ("the page-split-
store hypothesis is plausible and this VM has no PMU").

That instruction is honoured here: nothing below is an instruction count.

## What is measured now

Host: Intel Xeon (Ice Lake-SP, family 6 model 106), 2.6 GHz, the machine this
series is developed on and the one its user runs.  Compiler: this branch at
the commit that carries this note.  `slots` is `CCC_NO_FP_EXTRACT_HOMES=1`,
`homes` is the default.  Every pair of binaries prints the same output.

### nbody (`tests/benchmark/programs/nbody.c`), wall clock

Nine interleaved runs per binary (`slots, homes, slots, homes, ...`), minimum
in ms; the ratio is homes / slots.

| options | linked with `-lm` | | | without | | |
|---|---|---|---|---|---|---|
| | slots | homes | ratio | slots | homes | ratio |
| `-O2` | 346.4 | 327.5 | 0.945 | 333.1 | 321.2 | 0.964 |
| `-O2 -march=x86-64-v3` | 268.7 | 253.4 | 0.943 | 270.0 | 257.0 | 0.952 |
| `-O2 -march=native` | 270.7 | 256.7 | 0.948 | 274.3 | 256.3 | 0.934 |
| `-O3 -march=x86-64-v3` | 268.5 | 256.6 | 0.956 | 269.5 | 257.2 | 0.954 |

(GCC 16.2: 328 / 242 / 247 / 225 ms; Clang 23.1.5: 317 / 225 / 226 / 177 ms.)

The October measurement was reported as link-layout sensitive (+52.9% without
`-lm`, −20.5% with it), so the layout was moved as well: a pad of K bytes in
front of `bodies` and a pad function of K/8 statements in front of the code,
`-O2 -march=x86-64-v3`, seven interleaved runs each, minimum:

| K | `bodies` at | slots | homes | ratio |
|---|---|---|---|---|
| 0 | 0x405020 | 271.0 | 259.4 | 0.957 |
| 8 | 0x405020 | 271.0 | 249.6 | 0.921 |
| 24 | 0x405030 | 280.4 | 263.9 | 0.941 |
| 40 | 0x405040 | 270.1 | 261.1 | 0.967 |
| 56 | 0x405050 | 289.7 | 278.8 | 0.962 |
| 72 | 0x405060 | 276.0 | 263.4 | 0.954 |
| 104 | 0x405080 | 270.6 | 263.8 | 0.975 |

Fifteen configurations, fifteen times faster with the homes, by 2.5% to 7.9%.

### Lane kernels (`tests/bench/cpu_model/fp_lane_homes.c`)

Five loops that read lanes of a vector made in the loop, best of five rounds,
ms (the table is in the file's header, with GCC and Clang beside it):

| kernel | `-O2` slots → homes | `-march=x86-64-v3` | `-march=native` |
|---|---|---|---|
| `hsum_loop` | 20.3 → 14.9 | 20.4 → 14.9 | 20.4 → 14.8 |
| `call_lanes` | 37.7 → 33.5 | 39.3 → 33.5 | 39.2 → 33.4 |
| `dchain` | 29.6 → 29.7 | 29.6 → 29.6 | 29.6 → 29.7 |
| `lanes_store` | 21.3 → 16.2 | 20.9 → 15.6 | 20.9 → 15.5 |
| `lane_max` | 59.2 → 59.3 | 59.3 → 59.3 | 59.3 → 59.4 |

Faster by 11% to 27% where the lanes are on the path, the same to 0.1 ms where
something else is (the loop-carried multiply in `dchain`, the compare chain in
`lane_max`).

### Coverage, not evidence

For the record only, since it is the kind of number the October note rules
out as an argument: over the 1,620 files of `tests/regression` at `-O2`, 42
compile to different code, all 42 shorter, none longer (−1,685 instructions);
of `tests/benchmark/programs`, only nbody differs.

## What probably happened in October

Not proven, and stated as a hypothesis.  The October build encoded part of the
homed path in legacy SSE inside a VEX function (it still does: `pshufd $0x0E,
%xmm15, %xmm4` between `vmovapd` and `vfmadd231sd` in today's nbody), and
before `src/backend/x86_vzeroupper.rs` (2026-11-29) a function could run such
an instruction with the upper halves of the YMM registers in use.  On this
processor a legacy write of an XMM register in that state merges into the
stale upper half and inherits a dependency on it -- the `mulsd` loop of
`tests/bench/cpu_model/avx_upper_state.c` runs 6.98 times slower behind a
256-bit load -- and a lane in a register is exactly such a write on the
dependency chain of the loop, where a lane in a slot is a store.  That gives
fewer instructions, flat cache and branch counters, a large slowdown, and a
dependence on what ran before `main` (the dynamic loader differs with and
without `-lm`).  The placement pass now guarantees a clean state at every call
and return boundary, and today's nbody has no 256-bit instruction at all.

Whether or not that was it, the decision rests on the wall clock above, on the
host that matters.

## What changed

* `RaConfig::fp_extract_homes` (opt-in) is `RaConfig::no_fp_extract_homes`
  (kill switch), read from `CCC_NO_FP_EXTRACT_HOMES`.
* `collect_f64_values` names the four extract opcodes instead of admitting
  every intrinsic whose `result_type()` is a scalar FP type: an intrinsic that
  gains such a type later does not thereby get a register its emitter was
  never written to store into.  (Today the two sets are the same four.)
* `tests/regression/check_fp_extract_homes.sh` runs both programs at every
  level and ISA with the lanes in registers and in slots, each with narrow and
  with 8-byte slots (96 runs, was 72), and checks that the switch switches
  something.

## Not done here

* The vector a call returns is still stored to its home and reloaded for each
  lane after the first (`call_lanes`: 33.5 ms against GCC's 18.3).
* With FMA, `s = s * a + x * y` fused `x * y` and left the loop-carried
  multiply on the chain (`dchain`: 29.6 ms against 14.9 for GCC and Clang).
  That was never a question of where the lanes live.  Done since, in
  `src/passes/fma_chain_order.rs` (`dchain` 14.8 ms); the kernels and the
  table are in `tests/bench/cpu_model/fma_recurrence.c`.
