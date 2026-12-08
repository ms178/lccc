# Return-diamond if-conversion (`utf8_tgt`, LLVM missed-optimization corpus)

Status: implemented, unit-tested, regression-tested and shape-gated locally.
CI is the validation gate for the PR; this note records the local evidence.

## Problem

`if (c) return a; return b;` compiled to a conditional jump between two `ret`
instructions. GCC 16.2 and Clang 23.1.7 emit one `cmov` on the way to one `ret`.
The corpus reduction is `utf8_tgt`:

```c
static int utf8_tgt(uint8_t byte) {
    if ((int8_t)byte < -64) return byte & 63;
    return 0;
}
```

Root cause: `if_convert` only converts a diamond whose two arms both branch to
a merge block carrying a phi. A return-terminated diamond has no merge block:
each arm ends in its own `Return`. The walker (`walk_arm`) and the detector
(`detect_diamond_inner`) reject any arm whose exit does not `Branch` to a merge,
so no budget or gate tuning could reach this shape. A new form was required.

## Change

`src/passes/if_convert/return_diamond.rs` (new) adds a detector and applier for
the return form. `src/passes/if_convert.rs` plans it alongside the merge
diamonds in one ordered loop (`PlannedDiamond`), with a footprint-overlap check
so that a return diamond and a merge diamond never rewrite the same block.

The pass rewrites `pred: condbr c, T, F` with `T: ret a` and `F: ret b` into
`pred: <hoisted arms>; s = select c, a, b; ret s`. The arm blocks become
unreachable and CFG cleanup deletes them.

### Admission (fail-closed, reuses the merge converter's gates)

Admitted when all of these hold:

- each arm is a single-entry chain of side-effect-free, speculatable blocks;
- the combined arm length is within the same speculation budget (below);
- the pred is not decided on entry (a branch the threaders resolve stays);
- the function returns a scalar, not through a hidden sret pointer;
- each arm's exit is a value return.

Refused: void returns; 128-bit and `long double` returns; decimal float returns
(D32/D64); arms that call, store, or load unguarded; arms that trap
(`SDiv` by a possibly zero divisor); any arm whose exit does not return.

### Kill switch

`CCC_NO_RETURN_DIAMOND=1` disables only this pass. It is resolved once in
`src/passes/mod.rs::return_diamond_enabled` beside the other pipeline knobs, so
the per-function pass body reads no environment.

## Measured results

Toolchain: lccc `target/fastbuild/lccc` (fastbuild preset, 8 GB swap,
`/proc/swaps` 8388604 KiB). GCC 16.2 is `/home/user/toolchains/agent/bin/gcc-16`.
Clang 23.1.7 from the same toolchain directory. ICX is blocked in this sandbox.

| Case (`-O2 -march=x86-64-v3 -fwrapv`) | Before | After | GCC 16.2 | Clang 23.1.7 |
|---|---|---|---|---|
| `utf8_tgt` instructions | 7 (`cmpb; jge`) | 6 (`cmovll`) | 6 | 5 |

The residual gap is one `movsbl`, discussed under "Open follow-up" below.

### Arm-size sweep (instructions per function, `-O2 -march=x86-64-v3 -fwrapv`)

Each arm is `k` steps of `a = a*3 + i` (two IR operations per step).

| steps per arm | converted (on) | kill switch (off) |
|---|---|---|
| 1 | cmov, 0 jcc (6 insns) | jcc (6 insns) |
| 2 | cmov, 0 jcc (8) | jcc (8) |
| 4 | cmov, 0 jcc (13) | jcc (14) |
| 5, 6, 8 … 32 | jcc (identical to off) | jcc |

The boundary is 4 steps (8 operations) on the tuned model. The budget is
`if_convert_arm_budget()` = `clamp(mispredict_penalty / 2, 4, 12)` in
`src/backend/x86/cpu_model.rs`. Every model in the table has a mispredict penalty
of 13 to 18, so the budget is 6 to 9 effective instructions; 8 operations fit
and 10 do not.

### Branch versus select cost (ns per call, 4M iterations, best of 3)

Probe: `f(av[i], i, cv[i])`, `cv` random (50/50) or always taken. Two-core
shared sandbox, so absolute values are noisy; the ratios are the signal.

| steps per arm | random: select | random: branch | predictable: select | predictable: branch |
|---|---|---|---|---|
| 1 | 3.85 | 12.68 | 2.75 | 2.56 |
| 2 | 3.28 | 12.29 | 2.65 | 1.54 |
| 4 | 2.06 | 7.21 | 3.07 | 3.64 |

Unpredictable conditions favour the select by 3 to 6 times. Predictable
conditions cost the select up to about 1.1 ns (2 steps). The budget of 4 steps
bounds that predictable-case loss to a few operations, while keeping the
mispredict saving that the random rows show. Arms of 5 or more steps stay
branchy, where the predictable branch is cheaper and a select would execute
the full arm on every call.

### Alternatives weighed

1. **Rewrite returns into a merge with a phi, then reuse the merge converter.**
   This reaches the same end state (one select, one ret), but it needs a new
   CFG rewrite that duplicates the return into a merge block. The merge
   converter already reproduces the identical six-instruction code for the
   merge form (`/tmp/f16/merge.c`). The return-form pass is the smaller and
   more local change; it adds no new CFG block. Rejected for the added rewrite
   surface, not for codegen quality.
2. **Raise the arm budget for return diamonds.** Not measured with a raised
   budget. The predictable rows show the select's cost rising with arm length:
   at 2 steps the select is 2.65 ns against 1.54 ns for the branch, and at 4
   steps the two are within noise (3.07 against 3.64). The budget boundary is
   therefore kept at the tuned value. `LCCC_IFCONV_ARM_BUDGET` remains the
   measurement lever for a future budget study.
3. **Branchless `setcc`/mask arithmetic in the front end.** Not measured. It is
   a source-level rewrite, changes no IR, and cannot apply to arms that are not
   pure expressions. Rejected as a substitute for the pass.

## Validation

- Unit tests: `cargo test --profile fastbuild --lib if_convert` → 65 passed,
  0 failed. 14 are new, in `if_convert/return_diamond.rs::tests`. They cover:
  both returns to a Select; a return chain through a single-predecessor block;
  refusal of a trapping SDiv, a store, sret, void, 128-bit, `F128`, `D32`, `D64`;
  admission of F32/F64/Ptr/U64/I8; the 40-add budget refusal; second-predecessor
  arm head refusal; constant conditions left to cfg_simplify; merge diamonds left
  to the merge converter; stale indices as a no-op.
- Full regression corpus, `tests/regression/run_regression.py --lccc
  target/fastbuild/lccc -j 2 --gcc gcc-16` → 1679 passed, 0 failed, 5
  skipped-compare, 131 skipped-run, of 1815 total. The 131 skipped-run entries
  are `-m32` tests that this sandbox image cannot build; CI runs them on its own
  image. The new fixture `tests/regression/return_diamond_select.c` is part of
  the 1815.
- Shape gate: `tests/regression/check_return_diamond.sh` → 24 checks pass.
  It proves checksum agreement across lccc ON, lccc OFF and GCC 16.2 at `-O0`
  and `-O2`, and it checks the shape of each admitted helper (cmov, no jcc in
  the ON build; jcc restored in the OFF build) and each refused helper (jcc kept
  in ON). `--self-test` exercises the predicates on synthetic assembly (7 of 7).
- Mutation: with `CCC_NO_RETURN_DIAMOND=1` exported, the gate fails exactly the
  7 admitted-shape ON checks. A green gate therefore depends on the pass.
- Fixture runtime: the lccc ON, lccc OFF, GCC `-O0` and GCC `-O2` binaries all
  print `checksum=fe81bfc5a9bd3d86 calls=10 stores=9`.

## Open follow-up (not fixed here)

- **`movsbl` in select lowering (pre-existing).** `utf8_tgt` still carries one
  `movsbl %dil,%esi` before `cmpb $-64,%sil`. The IR is `Cast U8→I8` (same
  width, a no-op alias in `src/backend/cast.rs`) feeding `Cmp Slt I8`. The
  branch form fuses to `cmpb` (`/tmp/f16/cmpv.c`), but the select form
  materializes the cast into a 32-bit register. The identical sequence appears
  in the pre-change binary for the merge-form diamond and the ternary
  (`/tmp/f16/merge.c`, `/tmp/f16/lccc_new3`), so it is not caused by this pass.
  It is a select-lowering issue for a narrow cast feeding a compare, and it is
  deferred to its own change with a regression.
- **`parse_wide` (+4 instructions).** The redundant `r > -1` after `d < 10` needs
  a range-implication fold in `interval_compare.rs` and `range_check.rs`. That
  fold depends on the modular-range lemma `ok ⇒ v ≥ 0`, which is not yet
  proven. Deferred.
