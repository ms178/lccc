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

### Current corpus scan

A fresh full scan with `tests/llvm-missed-optimizations/check_codegen.py --local target/fastbuild/lccc --bodies` (default `-O2 -march=x86-64-v3 -fwrapv`, counting every instruction through the end of each function) gives this current LCCC/GCC 16.2/Clang 23.1.7 comparison:

| Function | LCCC | GCC | Clang | Gap to best oracle |
| --- | ---: | ---: | ---: | ---: |
| `chain_unfolded` | 7 | 6 | 6 | +1 |
| `trunc_zero` | 9 | 11 | 9 | 0 |
| `masked_zero` | 12 | 16 | 12 | 0 |
| `utf8_src` | 5 | 7 | 7 | -2 (LCCC leads) |
| `utf8_tgt` | 7 | 6 | 5 | +2 |
| `parse_wide` | 11 | 7 | 10 | +4 |
| `shl_lshr_pair` | 4 | 4 | 3 | +1 |
| `lshr_shl_same` | 3 | 3 | 3 | 0 |
| `pair64` | 4 | 4 | 4 | 0 |
| `sign_bits` | 4 | 5 | 4 | 0 |
| `odd_halve` | 3 | 3 | 3 | 0 |

This scan confirms the `odd_halve` gain is retained and identifies `parse_wide` as the largest remaining gap. Its current assembly materializes a selected value, adds `prefix`, then compares that selected value with `-1` and selects again. The promising proof is that `(uint16_t)(ch - 48) < 10` implies `48 <= ch <= 57`, making the second `r > -1` predicate redundant. That is a relational range fact, not a generally valid select fold; the report records it as the next measured candidate rather than adding an unproven pass. `utf8_tgt` is the next smaller opportunity (LCCC 7 vs Clang 5); the other corpus entries currently match or beat the best oracle.

The smaller `shl_lshr_pair` gap was also cost-checked before considering a fold: the equivalent C spelling `(x << 1) & ~127u` emits `addl; andl; movl; ret` in LCCC (4 instructions), the same count as the current `shrl; shll; movl; ret`; GCC and Clang emit three. Since this source-level rewrite did not demonstrate an LCCC instruction-count win, it is not being generalized into `bit_idioms` on algebra alone. The scan and this A/B check leave a concrete next candidate without adding a speculative optimization.

## Change and proof boundary

`cfg_simplify` rewrites a `CondBranch` to an unconditional branch only when **exactly one** successor is an instruction-free block ending in `Unreachable`. The condition itself is untouched; once dead, DCE can remove its pure producers while still retaining side-effecting instructions in the source block. The empty-target requirement means the rewrite moves or deletes no instructions, PHIs, or inline assembly. The subsequent existing unreachable-block pass removes the orphan block when no other root reaches it.

The first hosted CI run exposed an important representation gap in this proof boundary: LCCC had lowered both undefined `__builtin_unreachable()` and observable `__builtin_trap()` (as well as trap-mode UBSan and trapv guards) to the same empty `Unreachable` terminator. The run's GitHub check annotations identify `call_may_not_return` (the check returned after reading `1`) and `gcc16_ubsan_trap_suite` as failures in both assertion-enabled and SSA regression lanes; the frontend/ABI shard also failed in the preprocessor/feature-capability step. That step's `check_feature_capabilities.sh` explicitly runs signed overflow under `-fsanitize=undefined -fsanitize-trap=all` and requires `SIGILL`, so its failure is consistent with the same bug. The annotations are step-level rather than the inner log, and the run artifact download returned EOF; the exact assertion in that last script is therefore not directly observed. The common root cause addressed here is treating an intentional trap edge as undefined, which permits the optimizer to erase it.

The fix adds a distinct `Trap` terminator for explicit hardware traps, keeps the backend emission unchanged, and updates CFG/value visitors and analyses to recognize it as a terminal with no successors. `__builtin_unreachable()` remains `Unreachable`, which is the only terminator considered by this edge fold. A focused refusal test covers a conditional edge to `Trap`.

For every defined execution, the edge to an empty `Unreachable` cannot be taken, so the other edge is the only one that can produce a defined result. The fold deliberately refuses a non-empty `Unreachable` block, two `Unreachable` successors, an explicit `Trap` successor, and branches with two defined successors. It does not infer that `n` is odd and does not rewrite `(n - 1) / 2`; the transformation is only the semantically justified removal of the UB edge.

## Regression coverage

- Rust tests cover both true/false orientations, a live successor with a PHI, a non-empty `Unreachable` successor containing inline assembly, an explicit `Trap` successor, two `Unreachable` successors, and two ordinary defined successors. All surviving positive-case IR is verified.
- Focused unit tests after the trap/UB distinction: CFG simplifier **55 passed**, interprocedural purity **19 passed**, and interprocedural constant propagation **9 passed**. All three targeted regressions (`call_may_not_return`, `gcc16_ubsan_trap_suite`, and `odd_unreachable_branch`) passed with `CCC_VALIDATE_SSA=1`.
- After distinguishing `Trap`, `tests/regression/check_frontend_preprocessor_rules.sh` passed, including its nested feature-capability checks, fixed-seed has-query fuzz (538 cases), and query-operator lifetime checks (367 checks).
- The `-ftrapv` boundary matrix passed locally on **m64** (910 expected traps, 0 mismatches). The local m32 run could not start because this host lacks glibc multilib development headers (`bits/libc-header-start.h`, `sys/wait.h`); hosted CI passed both **m32 and m64** matrices.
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

- Built `lccc` and `lccc-ld` with `scripts/build_lccc_fast.sh`, `CARGO_INCREMENTAL=0`, and one Cargo job. The fastbuild script enforced `-D warnings`; build completed without compiler warnings. The requested **8 GiB swap is active** (confirmed by `free -h`).
- Subsequent fastbuild validation passed: `RUSTFLAGS='-D warnings' cargo check --profile fastbuild --locked --bin lccc -j 1`, strict Clippy for `--lib --bin lccc`, `cargo fmt --all -- --check`, and `git diff --check`.
- Targeted local validation only; **full local CI was not run**.
- `objdump` and GDB were available. `perf`, `objtool`, and `pahole` were not available; `objtool`/`pahole` are not needed for this userspace scalar CFG change. ICX 2026.2 is unavailable locally; the hosted lanes provisioned and exercised the exact vendor compiler.
- Hosted validation on commit `7b0d17b1682225ab31a55d390df15a7573507ed8` is green: [primary PR CI run 47902242781](https://github.com/ms178/lccc/actions/runs/47902242781) passed all 25 jobs, including the formerly red assertion-enabled corpus, SSA regression corpus, frontend/ABI shard b, both `-ftrapv` ABI matrices, and authenticated Intel ICX 2026.2 integration. The exact-version [Debian oracle](https://github.com/ms178/lccc/actions/runs/47902242683), [IPA/LRS](https://github.com/ms178/lccc/actions/runs/47902242551), [relocation/PGO](https://github.com/ms178/lccc/actions/runs/47902242782), and [same-host compiler research/Callgrind](https://github.com/ms178/lccc/actions/runs/47902242689) workflows also passed on the same commit.
- The work is in the existing open [PR #1243](https://github.com/ms178/lccc/pull/1243); no duplicate PR was created.
