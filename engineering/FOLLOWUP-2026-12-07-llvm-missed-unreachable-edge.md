# FOLLOWUP 2026-12-07 — conditional edges to empty `Unreachable` blocks

## Candidate and fresh baseline

Rechecked LLVM #61223 on current main (`03ea4c4b1fbee6e4ad15fc8cb94ee0c95055c917`), rather than relying on the prior campaign's measurements. The case is:

```c
unsigned odd_halve(unsigned n) {
    if ((n & 1u) == 0) __builtin_unreachable();
    return (n - 1u) / 2u;
}
```

The even-input path is undefined by the source contract; no test or benchmark calls it. With `-O2 -march=x86-64-v3 -fwrapv`, the fresh main binary measured **LCCC 6 instructions vs GCC 16.2.0 3 vs Clang 23.1.7 3** (`odd_halve`, gap +3). LCCC's extra body was `testb; jne; ud2`; both oracles emitted only `leal; shrl; ret`. The actual division sequence was already parity, so this is a CFG miss, not a quotient-strength-reduction opportunity. ICX 2026.2 is not installed in this environment.

The baseline was recorded with `tests/llvm-missed-optimizations/check_codegen.py odd_halve --bodies --local /tmp/lccc-main-baseline`; the source is retained in that corpus as a future comparison point.

## Change and proof boundary

`cfg_simplify` now rewrites a `CondBranch` to an unconditional branch only when **exactly one** successor is an instruction-free block ending in `Unreachable`. The condition itself is untouched; once dead, DCE can remove its pure producers while still retaining side-effecting instructions in the source block. The empty-target requirement means the rewrite moves or deletes no instructions, PHIs, or inline assembly. The subsequent existing unreachable-block pass removes the orphan block when no other root reaches it.

For every defined execution, the edge to `Unreachable` cannot be taken, so the other edge is the only one that can produce a defined result. The fold deliberately refuses a non-empty `Unreachable` block, two `Unreachable` successors, and branches with two defined successors. It does not infer that `n` is odd and does not rewrite `(n - 1) / 2`; the transformation is only the semantically justified removal of the UB edge.

## Regression coverage

- Rust tests cover both true/false orientations, a live successor with a PHI, a non-empty `Unreachable` successor containing inline assembly, two `Unreachable` successors, and two ordinary defined successors. All surviving positive-case IR is verified.
- `cargo test --profile fastbuild --locked --lib passes::cfg_simplify -- --nocapture`: **54 passed, 0 failed**.
- `tests/regression/odd_unreachable_branch.c` calls `odd_halve` only with odd boundary values and checks a separate ordinary two-way choice. Targeted regression runner: **1 passed; LCCC/GCC output matched**.
- The same C regression compiled with `-Wall -Wextra -Werror` and ran successfully with LCCC at `-O0`, `-O1`, `-O2`, and `-O3`, and with GCC 16.2 / Clang 23.1.7 at `-O2`.
- After the change, the current LCCC binary measures **3/3/3** for LCCC/GCC/Clang at each of `-O1`, `-O2`, and `-O3`, with bodies `leal; shrl; ret` (no test, conditional jump, or `ud2`).

## Host-runtime probe

On the available Intel Xeon processor (family 6, model 106, 2.60 GHz), a small direct-call microbenchmark ran **60 million odd-input calls per run**, CPU-pinned to CPU 0, for 15 randomized rounds. The main harness and linker were held constant; only the separately compiled `odd_halve` body changed between old LCCC, new LCCC, GCC, and Clang. All variants returned the same checksum (`81758336`). Median wall times:

| Function body | Median |
| --- | ---: |
| Old LCCC | 0.077252 s |
| New LCCC | 0.058311 s |
| GCC 16.2.0 | 0.058307 s |
| Clang 23.1.7 | 0.060467 s |

The new body was **24.5% lower median wall time than old LCCC** in this narrow, predictable hot-leaf test, and tracked the oracle bodies. This is not a workload-wide performance claim; the measurement is short and host scheduling/frequency remain sources of noise. GDB 18.1 stopped at `odd_halve` with `n=1`, showed `lea; shr; ret`, and observed the correct return value 0.

## Build / environment / remaining gate

- Built `lccc` and `lccc-ld` with `scripts/build_lccc_fast.sh`, `CARGO_INCREMENTAL=0`, and one Cargo job. The fastbuild script enforced `-D warnings`; build completed without compiler warnings. The requested **8 GiB swap is active** at `/swapfile` in this run.
- Targeted local validation only; **full local CI was not run**.
- `objdump` and GDB were available. `perf`, `objtool`, and `pahole` were not available; `objtool`/`pahole` are not needed for this userspace scalar CFG change. ICX 2026.2 is unavailable locally.
- GitHub CI is still required for the pushed follow-up. This note must be updated with the hosted result and PR number after that gate is resolved.
