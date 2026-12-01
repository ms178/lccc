# A fold is local, and so is what it costs

Date: 2026-11-29. Found while generating the arithmetic-conversion matrix
(PR #1211): one function of 3,200 lines took lccc 13 s at `-O0`, and twice
the function took four times as long. The cause is older than the PR.

## What was wrong

The x86-64 peephole asks two liveness oracles before it deletes anything:
`FileLiveness` (general registers) and `FpLiveness` (vector registers and
frame slots). Each is a backward dataflow over one function. A pass that
folds must bring the oracle up to date before its next question, and the
passes did it by analysing the function again: `refresh_at`. A pass folds
about once per statement, so the cost was the square of the function.

`FileLiveness` had a way out since the torture test 20001226-1
(`refresh_span`, a local recomputation with a proof that nothing outside the
span changed), but it refused every edit that changes what is live into the
span, which is what a store-to-load forward does, and several passes did not
use it. `FpLiveness` had none. One pass, `fold_copy_into_lea_base`, built the
oracle for the whole *file* once per candidate.

Measured on this host (2 cores, fastbuild), one `main` of N statements:

| input | flags | before | after | GCC 16.2 | Clang 23.1.5 |
|---|---|---|---|---|---|
| 2,000 `double` statements | `-O0` | 144.1 s | 2.0 s | 0.27 s | 0.08 s |
| 4,000 `double` statements | `-O0` | 590.3 s | 4.5 s | 0.92 s | 0.26 s |
| 2,000 `double` statements | `-O2` | 14.3 s | 1.7 s | 0.96 s | 0.55 s |
| 4,000 `double` statements | `-O2` | 57.6 s | 3.9 s | 2.29 s | 1.79 s |
| 4,000 integer statements | `-O2` | 7.3 s | 2.3 s | | |
| 8,000 integer statements | `-O2` | 27.3 s | 5.9 s | 6.69 s | 3.23 s |
| 800 conversion-matrix rows (6,400 lines) | `-O0` | 47.1 s | 4.9 s | 0.92 s | |
| the same | `-O2` | 14.8 s | 6.5 s | 3.61 s | |

`CCC_TIME_PEEPHOLE=1` named the passes (it now times the phase-1 passes
too): `fold_fp_register_loads`, `eliminate_fp_spill_around_load`,
`retarget_fp_load_into_copy` and the vector half of
`global_store_forwarding` through `FpLiveness`; `fold_copy_into_lea_base`,
`fold_copy_into_dying_operand` and `fuse_staged_add_and_relay` through
`FileLiveness`.

## What changed

1. `FpLiveness::refresh_span(lo, hi)`: the exact local form of `refresh_at`.
   A span is spliced when every line of it contributed, and contributes,
   nothing but its transfer function. The analysis records per line what the
   splice needs (effect, facts on both sides, whether the line may be
   edited) and per function what an edit could change behind the solver's
   back: the frame-pointer status, the `%rsp` discipline, the prologue, and
   why the slots are opaque when they are. The slot table must stay the one
   a full analysis would build, so a new slot, or the last mention of one,
   ends the splice; with opaque slots the reason must provably survive
   (operand counts per base, and a lower bound on the distinct slots).
2. Both `refresh_span`s grow the span upwards over unchanged straight-line
   instructions until the facts live into it are the recorded ones (at most
   64 instructions). A forward makes the stored register live from the load
   back to the store, which reads it already; the splice ends there. The
   lines of a span need not all be edited, so the proof of the splice covers
   the grown one unchanged.
3. `global_store_forwarding` declares every rewrite to both oracles. The
   general-register one used to be refreshed on pair fusions only (and
   whole), the vector one never by the general-register half; both now
   describe the text at every question.
4. `fold_copy_into_lea_base` asks its question of the solution it already
   has. The liveness of the temporary after the last rewritten line is the
   same in the original and the rewritten text (argued in the pass), so the
   solution built once answers every candidate, and a refused candidate
   leaves it untouched.

Two holes in the slot model went with the rewrite of `FpLiveness`'s line
classification, both in the conservative direction: `call *8(%rsp)` read its
slot without the model knowing, and a frame pointer stored beside a frame
operand (`movq %rbp, -8(%rbp)`) was not an address escape because the test
looked for `%rbp` outside a memory operand in the line as a whole.

## How it is checked

- `CCC_VERIFY_LIVENESS_SPAN=1` analyses the function from scratch after
  every splice of either oracle and aborts on any difference in what the
  facts answer or in what the next splice would read. It passes on every C
  file of `tests/regression` at the tests' own flags, at `-O0` and at
  `-O3 -march=x86-64-v3` (4,672 compiles), and on the SQLite 3.54.1
  amalgamation at `-O0` and `-O2`.
- The assembly of all of those is byte-identical before and after.
- `fp_liveness::tests::span_refresh_*`: each rule of the splice, and 4,800
  random edits of 120 random functions against a fresh analysis.
- `liveness_scaling_tests`: 200 folds in one function cost no
  whole-function analysis in six passes. Counted, not timed.

## What is left

- `coalesce_vector_brackets` scans the function per candidate for its
  privacy rule: 1.0 s of the 3.9 s above. It needs a per-register index of
  mentions, not a refresh.
- `coalesce_copy_into_rmw` is 0.8 s of the 5.9 s integer case.
- Growth stops at a conditional jump. Crossing one is exact when the facts
  only grew, which a forward satisfies; 988 of 52,420 general-register
  refreshes of SQLite at `-O2` still fall back, and 53 of 159 vector ones.
- Above 150,000 lines of assembly the peephole is skipped altogether (the
  gate predates this); SQLite at `-O0` is over it.
- lccc at `-O0` is still five times GCC on these inputs. The peephole runs
  at `-O0` because the code generator leans on it.
