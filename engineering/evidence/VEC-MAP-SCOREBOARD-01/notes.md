# Notes

- The original request began with six separately named benchmark shapes; the
  historical figures were treated as hypotheses until local paired evidence
  existed.
- `/home/user/bench/perf4.c` is absent. The checked-in fixtures preserve the
  documented expressions and trip counts but are a reconstruction, not a
  bytewise restoration. This caveat is called out in the README and raw JSON.
- The pointer-parameter select kernels use dynamic trip arguments through
  noinline driver adapters; their call trips remain 8192 and 4096.
- Baseline `kcond_dynamic` slowdown reproduced on the 2-vCPU Xeon screening
  VM: LCCC/GCC paired median ratios 11.274 (`-O2`) and 10.935 (`-O3`), with
  95% bootstrap intervals that remain far above 1. This confirms the gap on
  the reconstructed source, not the unavailable historical source.
- The recorded candidate scope was a single-comparison dynamic guarded store
  with a masked vector body, exact guard-preserving scalar tail, and existing
  runtime dependence versioning. Its measurements and the 89-test map
  regression result apply to that recorded source hash; they do not validate
  the later expanded current branch.
- The current branch additionally admits dynamic `&&`/`||` guard chains with
  path-masked condition loads and an exact scalar CFG tail, constant odd trips,
  stricter direct-global extent proofs, and explicit volatile-access fallbacks.
  Those paths have regression pins but no new scoreboard timing in this
  directory.
- The measured `kcond_dynamic` median LCCC/GCC ratios are 0.874 (`-O2`) and
  0.902 (`-O3`); see `candidate.json`, `candidate-measurements.json`, and
  `candidate-assembly/`. The remaining `ksel_ch` slowdown is a separate
  question and was not included in those measurements.
- `baseline.json` and its `assembly/` are the pre-candidate measurement.
  `candidate-measurements.json` and `candidate-assembly/` are deliberately
  separate so reproduction never overwrites the baseline evidence.
- A separate nested-select experiment targets `ksel_ch`:
  `outer ? (inner ? x[i] : y[i]) : z[i]`. The exact vectorizer match emits
  three fault-safe masked reads and two ORs in place of the generic masked-load
  results plus blends. `check_map_select_codegen.sh` passes semantics, codegen,
  width-matrix, AVX1 fallback, and kill-switch checks; unit tests pin the final
  AVX2-only gate for all four lane forms. See
  `threeway-experiment-measurements.json` and
  `threeway-experiment-assembly/` for the seven-round run and compiler output.
  Exact-output checks passed across all four arms and three seeds. The initial
  LCCC/GCC ratios are 1.832 (`-O2`) and 1.868 (`-O3`); LCCC/Clang ratios are
  0.482 and 0.493. Frame-referencing vector moves in LCCC `-O3` `ksel_ch`
  assembly fell from nine in the saved baseline to four, but this does not
  prove the remaining cause: the measured LCCC/GCC gap is still about 1.87×.
  These separate randomized runs are suggestive, not a paired causal estimate.
  This is a 2-vCPU Xeon screening result rather than Raptor Lake; ICX 2026.2 was
  unavailable.
- A fresh source audit traced the `ksel_ch` predicate uses to `SelMaskLoad3*`
  args 0/1 and confirmed that the fused result normally feeds `VecStoreF32x8`.
  The generic VDEFER consumer/producer analysis omitted these ops. Adding all
  four AVX2 variants to the relevant sets and teaching the fused emitter to
  materialize a pending mask before loading its peer removed two of four
  frame-referencing vector moves from `bench_ksel_ch`; the remaining pair is
  the outer predicate's home/reload across the second compare. The fused
  result and last-produced inner predicate no longer take frame round trips.
- New evidence `post-vdefer-measurements.json` (assembly in
  `post-vdefer-assembly/`) covers all six reconstructed shapes in seven paired
  rounds on the same pinned Xeon VM. All six exact-output checks passed for
  three seeds across LCCC O2/O3, GCC 16.2 O3, and Clang 23.1.7 O3, and all
  paired timed checksums matched. Latest O3 LCCC/GCC ratios are 0.973, 1.012,
  1.656, 0.919, 0.949, and 0.893 in scoreboard order; LCCC/Clang ratios are
  0.806, 0.260, 0.439, 0.905, 0.926, and 1.032. `ksel_ch` remains about
  1.66x slower than GCC in this full run; `kcond_dynamic` remains about 3.2%
  slower than Clang. The select-of-load interval includes parity with GCC.
  These are screening measurements, not a physical-client result, and
  pre/post timings are independent runs rather than a paired causal estimate.
  ICX 2026.2 was not installed or measured.
- The retained three-way emitter now forms both x/y path masks before its
  first masked load, removing mask construction from that load's serial
  dependency chain. `ksel-mask-schedule-measurements.json` is the focused
  seven-round check; `post-mask-schedule-measurements.json` is the corresponding
  six-shape screen. A follow-up using an extra free bank to form z's mask and
  issue all three loads before OR-merging had no measurable advantage
  (`ksel-parallel-measurements.json`, LCCC/GCC 1.501 [1.486, 1.510] versus
  1.490 [1.483, 1.529] for the retained schedule); that version was reverted.
- Architecture review found that `SelMaskLoad3Ps/Pd` also emits AVX2 256-bit
  integer path-mask operations. The vectorizer already gates the masked-map
  family on AVX2; the backend now asserts the same requirement, including for
  floating lanes. Unit tests pin both the fail-closed AVX1 gate and AVX2 form
  mapping. No ARM/NEON lowering is added; unsupported targets keep the scalar
  path.
- Code review found that precomputing all three `vec_mem_operand` strings
  could leave an unassigned base/index reference to `%rax`/`%rcx` after a later
  address computation overwrote those scratch registers. The fast and homed
  three-way paths now materialize each stream address immediately before its
  masked load. Unit tests pin this ordering for stack-homed bases in both
  emitter paths.
- The pre-predicate-preservation checkpoint is retained as
  `final-measurements.json` and `final-assembly/`; its seven paired rounds
  passed exact-output checks for six shapes, three seeds, and all four compiler
  arms. Its `ksel_ch` O3/GCC ratio was 1.504 [1.490, 1.673], with the outer
  mask store/reload pair in the packed loop. The earlier observations
  (`select_of_load` 1.023 O3/GCC and `kcond_dynamic` at parity with Clang) are
  historical and superseded for current-source conclusions.
- Predicate-preservation investigation and current evidence are documented in
  `README.md`. The focused independent `ksel_ch` O3/GCC ratio changed from
  1.542 [1.412, 1.703] pre-fix to 0.975 [0.963, 0.979] post-fix, consistent
  with assembly that keeps both predicates in YMM registers and removes the
  loop's mask spill/reload. The six-kernel seven-round run is
  `post-predicate-preserve-full-measurements.json` with
  `post-predicate-preserve-full-assembly/`: exact outputs and timed checksums
  passed. Its `ksel_ch` ratio is 0.963 [0.953, 0.975]; `select_of_load` is
  1.015 [1.009, 1.040]. The full run's four compiler-arm, three-seed checks
  passed. This is screening evidence from the shared 2-vCPU Xeon VM; the
  reconstructed fixture is not claimed byte-identical to the unavailable
  historical benchmark, and ICX was unavailable.
