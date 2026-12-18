# Loop-rotation runtime screen (2026-12-18)

## Question

Does the current default loop-rotation policy improve runtime on representative x86-64 hot kernels, and is there evidence to justify broadening it?

## Machine and method

- Environment: virtualized x86-64, Linux `6.1.158+`, exposed Intel Xeon Processor @ 2.60 GHz, 2 vCPUs; timed processes pinned to CPU 0 by `scripts/bench_kernels.py`.
- This is **not** the requested i7-14700KF/Raptor Lake. No claim about Raptor Lake or PMU events is made. The VM does not expose usable PMU evidence here.
- LCCC fastbuild binary built with Rust 1.99.1; C benchmark flags `-O2 -march=x86-64-v3`.
- Paired arms: current LCCC default vs same binary compiled with `CCC_NO_LOOP_ROTATE=1`, GCC 16.2, and cached Clang 23.1.7. Shared driver compiled/linked via GCC 16.2. Harness pins execution, interleaves arms, checks outputs/checksums, and reports the best of 15 or 31 samples. This reduces (but does not eliminate) noise. The persisted JSON records commands, checksums, and sample values.
- Commands are recoverable from each JSON's `_builds` entries and the harness invocation in this document.

## Results

### General-purpose loop microkernels (15 samples)

| Kernel | LCCC | LCCC rotation off | Default / off | GCC 16.2 | Clang 23.1.7 |
|---|---:|---:|---:|---:|---:|
| adler32 | 6.570 ms | 6.576 ms | 1.001x | 5.573 ms | 3.877 ms |
| matchlen | 208.962 ms | 208.720 ms | 0.999x | 257.084 ms | 307.129 ms |
| memchr | 0.268 ms | 0.262 ms | 1.023x | 0.583 ms | 0.351 ms |
| namechars | 0.689 ms | 0.689 ms | 1.000x | 2.587 ms | 6.190 ms |
| strlen_scan | 178.036 ms | 178.468 ms | 0.998x | 174.895 ms | 0.150 ms |
| utf8_validate | 15.445 ms | 15.501 ms | 0.996x | 16.539 ms | 19.059 ms |

Geometric mean default-vs-rotation-off: **0.997x**. No reproducible aggregate win from enabling rotation on these kernels. The largest single deltas are small (about 2.3%) and inconsistent in direction; without paired raw-distribution analysis and hardware counters they are not accepted as causal.

### Candidate-heavy kernels (15 samples)

| Kernel | LCCC | Rotation off | Default / off | GCC | Clang |
|---|---:|---:|---:|---:|---:|
| adler32_do8 | 3.960 ms | 3.964 ms | 1.001x | 3.952 ms | 3.882 ms |
| base64_decode | 9.276 ms | 9.298 ms | 1.002x | 8.549 ms | 7.500 ms |
| bn_mul128 | 2.687 ms | 2.695 ms | 1.003x | 2.929 ms | 2.868 ms |
| crc32_slice8 | 11.023 ms | 10.736 ms | 0.974x | 13.701 ms | 13.930 ms |
| jhash | 7.241 ms | 7.258 ms | 1.002x | 7.709 ms | 7.096 ms |
| sqlite_varint_scan | 4.488 ms | 4.491 ms | 0.999x | 4.017 ms | 3.455 ms |

Geometric mean default-vs-off: **0.997x**. The apparent crc32_slice8 difference is about 2.7%; it is not accepted as a loop-rotation regression without paired uncertainty analysis. Inspection shows the measured `bench_run` is the steady-state CRC loop and the successful rotation traces are in `bench_setup`; setup is outside the timed region. The assembly differs broadly because disabling the pass also changes downstream pipeline/allocator inputs, so a simple full-function assembly diff cannot attribute the timing delta to a single rotated loop.

### Confirmation sample (31 samples)

| Kernel | LCCC | Rotation off | Default / off |
|---|---:|---:|---:|
| crc32_slice8 | 11.027 ms | 10.708 ms | 0.971x |
| memchr | 0.258 ms | 0.262 ms | 1.016x |
| namechars | 0.653 ms | 0.653 ms | 1.000x |

This reproduces the crc32 best-of delta, but still does **not** establish causation: setup is unmeasured, the two arms' raw samples have overlapping VM/scheduler uncertainty, and `CCC_NO_LOOP_ROTATE` suppresses all rotation sites, not one identified site. The JSON is retained for further paired statistical analysis rather than converted into a heuristic change.

## Decision

**No broader rotation, memory-header rotation, or threshold relaxation is justified by these measurements.** The safest performance decision is to retain the measured Profit policy. This is consistent with the established result in `docs/SESSION_FOLLOWUP_S21_LOOP_ROTATION.md`: blanket rotation was harmful, and memory-header rotation regressed the byte walk by 15.9% on prior controlled hardware experiments.

The present patch's diagnostics change has no role in hot-loop code generation and is not a runtime optimization. It can help diagnose why transformations occur, but it must not be represented as a performance win.

## Next performance experiment (not implemented here)

1. Create benchmark arms that disable exactly one loop transformation site rather than all rotation; identify sites via function/loop labels.
2. Split `bench_setup` and steady-state `bench_run` timing so setup-only rotation cannot be mistaken for hot-loop speed.
3. Record all paired samples, confidence intervals and output checksums; use cycles/instructions/branches only on a PMU-enabled target.
4. Focus the byte-walk opportunity on measured unrolling/vectorization of the hot loop, not rotating a memory-dependent top test. Keep the current refusal until the alternative wins without correctness or code-size regressions.
5. Repeat on Raptor Lake before claiming hardware-specific runtime behavior.
