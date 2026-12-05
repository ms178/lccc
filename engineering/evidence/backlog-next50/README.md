# Next-50 bounded library evidence

Baseline: merged main `dfb6a4e523fa0aa6e92cb0746b3d8571cbd3f357` (not the
previous 25-effect task's base). Read the
[50-rule ledger](../../../docs/reviews/backlog-next50-ledger.md) and
[adverse-case review](../../../docs/reviews/backlog-next50-redteam.md) before
interpreting counts or timing ratios.

## Acceptance status

Implementation/transport head **`f3326097bdd9b6361c609e9ced9b5d48f2f82a5f`**
is completely green: **28 successful checks, three configured skips, 126
notices and zero warning/failure annotations**. Both corpus lanes pass.
Both full exact-trio receipts were recovered and verified against that head's
source tree and matching compiler identities: **80 interactions, 50 effects,
nine ROI workloads**. The missing-chunk collector refusal and the explicit
shard-ledger failure are preserved, not silently relabelled as passes.

The rebuilt local proof compiler passes fastbuild, warning-denying Clippy,
120/205/22/108 filtered units, 16 runtime controls, 2,159 native checks, 28
four-ISA runs and the six selected corpus cases with both validators enabled.
A fresh GDB source breakpoint/unwind/normal-exit and frame decode also pass.
All measurements keep their own compiler/source identities. The subsequent
documentation/evidence delivery commit's exact-head audit is tracked in
PR #1232; an ancestor's green result is never its substitute.

## Receipts

| File | What it proves / limitation |
|---|---|
| `hosted-f3326097bdd9-*` | Complete green check/annotation audit, both fully recovered exact-trio receipts and source-tree/compiler/hash manifest; 80 interactions, 50 effects and nine ROI rows. |
| `hosted-4e5bbefb6f1c-*`, `hosted-40dfbd0c4885-*` | Complete compact red/green check audits, losslessly recovered exact-trio/library-ROI receipts and verified source-tree/compiler/hash manifests. Per-compiler timing-quality warnings remain in the raw reports. |
| `hosted-f9a3b7a7b58a-library_measure.json`, `evidence-transport-audit.json` | Verified 16/16 chunks, 80 exact-trio host interactions and 50 effects. The separate ROI receipt lost chunk 13/15 to the 50/job annotation cap and is NOT accepted; includes the ledger-test red witness and both repairs. |
| `followup-validation.json`, `followup-{runtime,native,cross}.json` | Rebuilt `f9a3b7a` compiler identities, warning-denying Clippy/build, 120/205/22/108 filtered units, 16 strict controls, 2,159 native checks and 28 four-ISA runs; six selected corpus cases also pass with SSA/allocation validation. |
| `followup-{local-measure,scaled-measure,compiler-cost}.json` | All new local samples with the preserved first-corrected compiler, not a relabelled original-main baseline. Four compiler-cost TUs and three duration-workload executables are byte-identical between these compiler revisions; noisy runtime ratios are not codegen changes. |
| `followup-debug.json` | Fresh optimized source breakpoint, caller unwind, normal zero exit and decoded frame records using the rebuilt proof compiler; object/executable hashes included. |
| `followup-cross-cost.json` | Three expanded default-gate timings, compiler/source identities and report hashes; worst 38.25 s, budget rounded up to 38.26 s for a regenerated 131/131 partition. |
| `repair-runtime-{red,green}.json`, `repair-{pre-fix,pre-followup}-identity.json` | Warning-free red/green model controls with executable/source/compiler hashes. Each receipt retains its actual fixture revision; the exact-literal follow-up is not retroactively attributed to an older run. |
| `repair-native-green.json`, `repair-cross-green.json` | First corrected compiler: 2,159 native checks and 28 four-ISA runs, including new PIC/model and long-double value-byte coverage. |
| `repair-proof.json` | Original scalar snapshot failure, GDB scratch clobber, passing targeted tests/corpus selections and the warning-denying follow-up Clippy result; explicit limitations and fixture corrections. |
| `provenance-experiment.json` | Reproducible old/new helper model, 20,736 graph controls, stack red/green witness and all nine paired timings for each of six depth/order combinations. Not whole-compiler or generated-program performance. |
| `baseline-identity.json` | Preserved base/tree and six executable identities; artifacts themselves stay outside Git. |
| `checks.json` | 2,031 successful local native, guard-page, four-driver mechanism, baseline and policy checks. All 60 baseline witnesses retain the original calls. |
| `cross-runtime.json` | 28 successful baseline/candidate/disabled executions on four ISAs, 60 kernels × nine rows plus exhaustive/adverse byte, bounds, side-effect and zero-count I/O controls. ARM/RISC-V use QEMU, not physical-hardware timing. |
| `local-measure.json` | First local partial performance experiment; keep its original source/identity and every sample. Not exact-trio acceptance. |
| `local-portable-measure.json` | Repeated local screen after making the common source warning-clean for Clang's string-plus-integer/prototype diagnostics. Same source in every arm. Nine randomized paired rounds, checksums, sizes, all samples and separate compile controls. |
| `roi-controls.json` | Canonical benchmark runner: six remeasured workload controls, GCC 16.2 plus candidate and preserved main. No attributable application win; short rows are noise-limited. |
| `target-size.json` | Four-ISA O2/Os function text size census, not hardware timing or total executable size. |
| `budget-screen.json` | All 24 size variants, including three adverse retained-call/layout measurements. This first screen intentionally remains a failed receipt. Variants are not additional effects. |
| `budget-alignment-screen.json` | Separate nine-case alignment control; 16-byte transforms remain faster, retained 17/32-byte controls become 0.994–1.002. Production alignment and gate thresholds were not changed. |
| `mutation.json` | One compiled compound mutant: 54 value failures + six mechanism-only failures; all 60 cases / 50 effect groups detected. Not 50 independent mutation builds. |
| `compound-mutation.json` | Exact deliberately wrong unified diff with digest, JSON-escaped to preserve blank context without trailing whitespace in the delivery patch; evidence only; never part of the production source or ordinary CI execution. |
| `restoration.json` | Byte-identical restoration of all six compiler/linker executables after the mutant experiment. |
| `gdb.log`, `frames.log` | GDB 18.1 source/breakpoint/unwind/normal-exit check and decoded emitted frame records. No objtool/pahole success is claimed. |
| `compiler-sources.json`, `libc-sources.json` | Pinned LLVM/GCC and musl/glibc source provenance/hashes used for legality and dependency review. |
| `cross-cost.json`, `backend-contract-costs.tsv` | Three serial default-gate measurements; worst 40.63 s incorporated into the regenerated, balanced CI partition. All old gates retained. |

The exact-trio hosted job passed at source head
`966f8630d8c5061efb231137d4b3398a900d189c` (check `145501390777`), using
GCC 16.2.0, Clang 23.1.6 and authenticated ICX 2026.2.1. That is not a
substitute for the final PR-head check/annotation audit. The initial per-effect
notices exceeded GitHub's ten-notice-per-step cap; the lossless, hashed
`ci_publish_evidence.py` transport splits each full raw receipt across two explicit steps and checks the joint
50-annotation job budget (12 other-notice slots reserved), in addition to the
normal artifact upload. Detailed progress stays in ordinary logs. Missing
chunks or a wrong digest must not be treated as complete evidence.

## Reproduction (targeted, not a full local CI run)

Use the repository's fastbuild compiler/linker, an 8 GiB swap backstop and
exact GCC 16.2.0. Baseline and optional toolchain paths must name the preserved
identities, not an arbitrary executable called `baseline`.

```sh
cargo test --locked --profile fastbuild --lib passes::library_fold -- --test-threads=1
cargo test --locked --profile fastbuild --lib policy -- --test-threads=1
python3 tests/regression/check_library_fold.py --require-cross --json target/library-fold.json
python3 tests/regression/check_library_fold_cross.py --json target/library-fold-cross.json
python3 tests/corpus/test_library_measure.py
python3 tests/corpus/test_ci_publish_evidence.py
python3 tests/regression/measure_library_fold.py \
  --gcc gcc-16 --clang /path/to/clang-23.1.6 --icx /path/to/icx-2026.2 \
  --reps 9 --json target/library-fold-measure.json
```

`--local-screen` is a labelled partial mode, not an alternative hosted gate.
The production CI invocation cannot accept that flag under the typed parity
contract. No timing sample from a wrong-output execution is accepted.
