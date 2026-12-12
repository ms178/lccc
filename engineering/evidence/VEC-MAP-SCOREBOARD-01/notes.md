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
