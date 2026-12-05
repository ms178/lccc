# Next-50 bounded library evidence

Baseline: merged main `dfb6a4e523fa0aa6e92cb0746b3d8571cbd3f357` (not the
previous 25-effect task's base). Read the
[50-rule ledger](../../../docs/reviews/backlog-next50-ledger.md) and
[adverse-case review](../../../docs/reviews/backlog-next50-redteam.md) before
interpreting counts or timing ratios.

## Acceptance status

The complete hosted audit of `4e5bbefb6f1c` is red (25 success / three skipped /
three failed), notwithstanding its successful exact-trio timing lane. The
receipts below predate the i686 scratch, x87 byte-image and load-snapshot
repairs currently being validated. They must not be relabelled as final-head
correctness acceptance. See the campaign plan and adverse-case review for
the reproduced defects, controls and remaining hosted gate.

## Receipts

| File | What it proves / limitation |
|---|---|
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
`ci_publish_evidence.py` transport now splits the full raw receipt across two
explicit steps, in addition to the normal artifact upload. Missing chunks or
a wrong digest must not be treated as complete evidence.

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
