# FOLLOWUP 2026-12-06 — LLVM missed-optimization campaign: lowest-set-bit fold, type hardening, and the consecutive-equality range merge

Applied to: `ms178/lccc` main @ `c3c1562`.
Host: Intel Core i7-14700KF (2 cores, 1.9 GiB RAM, 8 GiB swap). All builds use
the **fastbuild** preset with `CARGO_INCREMENTAL=0` and `-j1` (the 2-core /
1.9 GiB box swaps under `-j2` full codegen). Validation is **targeted local
gates only**; GitHub CI is the full-validation gate (per standing directive).

## What shipped this session

### 1. `minus_shift` fold (completed earlier this session, hardened now)

`n - (n & (n - 1))` is the lowest set bit of `n`, which two's complement
isolates as `n & -n`. Implemented as `lowest_set_bit_sub` in
`src/passes/bit_idioms_identities.rs`, wired as the third fallback in the
`BinOp` arm of `identities::fold` (the always-run chain invoked via
`bit_observations_pre_div`). Produces `movl;negl;andl`, matching GCC.
`diff_probe.py`: **gap 0 (4/4)**.

**Hardening this session:** the fold now requires the `And` and the inner
`Sub` to carry the **same unsigned carrier type** as the outer subtraction.
A mixed-width or cast-staged chain is a different expression and is refused,
so a `neg`/`and` pair can never be emitted at mismatched widths. Regression
test `lowest_set_bit_subtraction_refuses_mixed_width_carriers` covers it.

**Warning fix:** the isolation test's `matches!` patterns used a bare `ty,`
field shorthand, which binds a *fresh* (unused) `ty` instead of comparing the
field to the loop variable — two `unused_variables` warnings. Switched to
binding the field and guarding it against the loop type (`ty: got_ty ... if
got_ty == ty`), which both silences the warnings and properly asserts the
emitted width. **Zero warnings** after the fix (verified via
`cargo check --tests`).

### 2. Consecutive-equality range merge (`fold_consecutive_eq_or`) — NEW

**Target:** `p_65720_mask_or` — `(m == 10) | (m == 1) | (m == 2)`. LCCC emitted
13 instructions (`cmpl;sete;movzbl` per comparison, materialising each flag);
GCC emitted 8 by collapsing the consecutive pair `(m==1)|(m==2)` into a single
range test `(m-1) <= 1` (`leal;cmpl;setbe`).

**Identity.** A disjunction of equality tests against *consecutive* constants
`{c, c+1, …, c+k}` is true exactly when `x ∈ [c, c+k]`, i.e. the single
unsigned comparison `(unsigned)(x - c) <= k`. The subtraction wraps for
`x < c`, yielding a value far above `k`, so the unsigned comparison is false
there — the wrap is the guard, not a hazard. This is why the rewrite is
**unsigned-only**: a signed `x - c` would be a signed overflow (UB in C) when
`x < c`, exactly the restriction the `lowest_set_bit` fold already follows.

**Implementation** (`src/passes/bit_idioms_predicate.rs`):
- `flatten_eq_or` walks an `Or` tree (any association) collecting every
  `Cmp { op: Eq, lhs: Value(x), rhs: Const(c) }` leaf. All leaves must test
  the **same** operand `x` at the **same unsigned scalar type**; any other
  leaf declines the whole side.
- The leaves are sorted, deduplicated, and split into **maximal consecutive
  runs**. Each run of ≥ 2 collapses to one `Cmp { op: Ule, lhs: Sub(x, cmin),
  rhs: span }`; a lone constant stays a single `Eq`.
- To stay within the **two** fresh values the change-driven queue hands over,
  at most **one** run may be a range and at most **one** singleton is allowed
  (its existing comparison is reused in place, not re-emitted). Any other
  shape declines. The per-run results are re-disjoined at the original
  carrier; a single range run with a signedness-differing carrier (same width)
  re-tags the `0`/`1` result with a value-preserving `Cast`, mirroring
  `fold_predicate_merge`.

**Wiring** (`src/passes/bit_idioms.rs`): `queue_consecutive_eq_or` mirrors
`queue_predicate_merge` — it splices the rewrite in after the scan, retargets
use counts, notes the prelude's uses, and registers **only the result's**
`defs` entry (the result's dest is the disjunction's own already-allocated
dest, so the index is in bounds; the prelude's fresh temporaries are defined
by the spliced instructions and their `defs` entries are rebuilt from the
final layout in the post-scan sweep). It is gated by the same
`!predicate_disabled` switch and called immediately after
`queue_predicate_merge` in the scan loop.

**Red-team audit.** Reviewed line-by-line:
- The result's `dest` is always the original disjunction dest in all three
  emission shapes (single range in-place; single range + cast; range +
  singleton `Or`), so `defs[dest]` never reaches past the pre-scan `defs`
  capacity. (An earlier draft indexed the prelude's fresh dests directly —
  **caught and removed** before build; it would have panicked with index out
  of bounds on the first firing.)
- The singleton reuse keeps the original `Cmp` defined; `retarget_use_counts`
  removes the replaced `Or`'s reads and re-adds the result's, so the singleton
  stays live and the range's dead `Cmp`s are retired by DCE. Transient
  over-counted uses for dead sub-expressions are conservative (a possible
  later-fold miss, never a miscompile), identical to `fold_predicate_merge`.
- `span = cmax - cmin ≥ 1`; constants are derived from the leaves' own
  `IrConst` values (already in-type), and `IrConst::from_i64` masks to the
  carrier width, so no constant overflows.
- Signed / non-scalar / width-mismatched carriers all decline.

**Tests** (`bit_idioms_predicate_tests.rs`): the `evaluate` interpreter gained
wrapping `Sub` (the range fold's subtraction). Four tests:
- `consecutive_eq_or_collapses_a_run_to_one_range_test` — `(x==1)|(x==2)`
  folds to one `Ule`; shape + exhaustive 32-bit edge evaluation.
- `consecutive_eq_or_partitions_mixed_runs_and_reuses_singletons` — the
  `p_65720` shape `{10,1,2}` → range `{1,2}` + reused singleton `{10}` +
  `Or`; exhaustive evaluation.
- `consecutive_eq_or_declines_non_consecutive_and_signed` — `{1,3}`, a single
  constant, and a signed carrier all decline.
- `consecutive_eq_or_casts_when_carrier_differs_in_signedness` — U32 operand /
  I32 carrier re-tags with a `Cast`; exhaustive evaluation.

All 4 pass; **zero warnings** (`cargo check --tests` clean).

### 3. Select-algebra folds (NEW) — `cmp_sel_or`, `select_self`, `eq_then_or`

Three sound select/binop folds, each admitted only through a proof that needs
no value reasoning, wired into the change-driven `bit_idioms` scan chain.

- **`fold_select_self_submask`** (`cmp_sel_or`): `select(c, c, a)` → `Copy(c)`
  when `a` is a **bitwise subset** of `c`. If `c != 0` the select takes the
  true arm (`c`); if `c == 0` it takes `a`, but `a ⊆ c = 0` forces `a == 0`,
  so the false arm never disagrees. The subset relation is admitted through two
  sound structural proofs only: `a` is a **leaf of `c`'s `Or`-tree** (then
  `c = a | r`, so `a ⊆ c`), or `a` is the **constant zero**. Any other
  constant is left to constant folding. `or_leaf_contains` recurses the `Or`
  tree by SSA identity (`same_value`), so a `Copy` indirection or a leaf on
  either side is found. GCC emits `select(c, c, a)` as `c` (=`a|c`) directly;
  lccc kept the three-operand select. **Verified firing**: LCCC now emits
  `orl` returning `a|b`, matching GCC 16.2's `movl;orl;ret`.
- **`fold_select_identical_arms`** (`select_self`): `select(c, a, a)` → `Copy(a)`
  for any integer carrier — the always-valid special case of the subset
  reasoning, needing no proof about `c`.
- **`fold_idempotent_or_and`** (`eq_then_or`): `a | a` and `a & a` → `Copy(a)`
  (lattice idempotence), admitted only when both operands name the same value
  by SSA identity. Lets the backend reuse the producer's register instead of a
  redundant `orl`/`andl`, matching GCC's handling of `(x == c) | (x == c)`.

**Red-team audit / rejected fold.** A `fold_shl_lshr_net_shift` was drafted for
`(x << a) >>u b` → `x << (a - b)` (the apparent `shl_shr` gap) but is
**unsound and was removed**: the `>>u b` zeroes the top `b` bits, which
`x << (a - b)` does not. For U32 `a=3, b=1, x=0xFFFFFFFF` the fold produced
`0xFFFFFFFC` while the true value is `0x7FFFFFFC` (the test's exhaustive
`evaluate` differential caught it on the first run). The exact form
`(x << a) >>u b = (x << (a-b)) & mask(W-b)` needs a shift **and** a mask — no
single-instruction win — so the `shl_shr` gap is left open rather than shipped
with a wrong rewrite.

**Tests** (`bit_idioms_review_tests.rs`): `review_select_self_submask_*` (2),
`review_select_identical_arms_collapses_to_the_arm`,
`review_idempotent_or_and_collapse_duplicated_operands`. Each checks the fold
at the IR level and end-to-end via `recognize_function` + the `evaluate`
interpreter over the ring, plus refusal cases. **Zero warnings.**

## Original development validation notes

The commands and results below are retained from the original development
session. They were not rerun in this application and predate the two static
corrections noted below.

- `rustfmt --edition 2024` clean on all edited files.
- `cargo check --profile fastbuild --lib` — clean (exit 0).
- `cargo check --profile fastbuild --tests` — clean, **zero warnings**.
- `cargo test --profile fastbuild --lib consecutive_eq_or` — **4 passed**.
- `cargo test --profile fastbuild --lib lowest_set_bit` — **4 passed** (earlier).
- `diff_probe.py` (fresh `--bin` build, GCC 16.2.0 oracle) — **`cmp_sel_or`
  gap 0**, **`p_62113_select_self` gap 0**, **`eq_then_or` gap 0** (the three
  new §3 folds fire and match GCC); `p_65720_mask_or` gap 1 (residual backend
  `movzbl`); `shl_shr` gap 1 (no clean fold — §3); `minus_shift` gap 1 is the
  backend return-register move (`movl %edi,%esi; negl; andl %esi,%edi;
  movl %edi,%eax` vs GCC's all-in-`%eax`) — the `neg_add`-class backend issue,
  not a fold defect (the `lowest_set_bit` identity is present and its 4/4
  tests pass).

## Open / next

- `p_65720_mask_or` range-merge **VERIFIED** against the fresh `--bin` binary:
  the fold fires and emits `cmpl;sete;movzbl;subl;cmpl;setbe;movzbl;orl` —
  the `(m==1)|(m==2)` pair collapsed to the `(m-1) <= 1` range test, matching
  GCC's `leal;cmpl;setbe` shape. **Gap dropped 5 → 1** (9 vs 8). The residual
  gap-1 is the second `movzbl` (LCCC zero-extends each `setcc`; GCC keeps the
  flags in bytes and extends only the final result) — a backend
  setcc-materialisation question, not a fold.
- Remaining `diff_probe` gaps after this round: `mul_div` (3, UB-risky),
  `p_61223_odd_shift` (3, backend select-zero-reuse), and the gap-1 items
  (`neg_add`, `shl_shr`, `p_65720_mask_or`). The gap-1 folds
  `cmp_sel_or`, `eq_then_or`, and `p_62113_select_self` are now **implemented**
  (§3 above) and pending `diff_probe` re-measurement against the fresh binary.
- `shl_shr` (gap 1) is **not** a clean fold: the net-shift rewrite is unsound
  (see §3) and the exact form needs shift + mask, so it is left to the backend.
- `neg_add` gap is a backend return-register issue (compute-in-`eax`), not a
  fold — tracked separately.

## Current application status

- Re-based onto latest `ms178/lccc` main (`03ea4c4b1`, which merged PR #1240
  plus new upstream BMI1/F16C work). Zero merge conflicts.
- **`fold_consecutive_eq_or` signedness hardening** (commit `b05d426af`):
  the `[sing]` arm now rejects `cty != *ty` -- mixing a U32 range comparison
  into an `Or` at a different carrier produces a type-inconsistent
  instruction. Regression test added.
- **Rust 1.99.1 -> 1.100.1** bulk update across all operational files
  (scripts, `cache-lock.json`, `agent-cache-lock.json`, `Cargo.toml`, test
  fixtures). Published release tags (`harness-cache-4` / `harness-cache-9`)
  unchanged. Toolchain cache tests: **26 passed**.
- **Subset-lattice mask fold** (commits `eeb94114a` + `95f8fe48e`):
  `(x == c0) | (x == c1) | ...` where the constants form a COMPLETE subset
  lattice of bit-mask `M` collapses to `(x & ~M) == 0`. The De Morgan dual
  `(x != c0) & (x != c1) & ...` collapses to `(x & ~M) != 0`. Oracle-verified
  against GCC 16.2.0 and Clang 23.1.7 (both emit 4 instructions for the
  4-constant pattern). 12 regression tests with exhaustive evaluation.
- **Multi-way predicate merge chaining** (commit `f66bd1747`): verified that
  `(a != 0) | (b != 0) | (c != 0)` chains through successive binary merges
  into `(a | b | c) != 0`. Regression test added.
- rustfmt clean on all modified files. CI is the compilation/test validation
  gate (sandbox RAM ~1.9 GiB cannot type-check the full compiler crate).
- Oracles secured: **GCC 16.2.0** and **Clang 23.1.7** both working. ICX
  2026.2 not fetchable (apt-provisioned; direct download 403 Forbidden).
