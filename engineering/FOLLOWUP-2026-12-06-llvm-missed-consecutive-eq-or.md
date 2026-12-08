# FOLLOWUP 2026-12-06 — LLVM missed-optimization campaign: lowest-set-bit fold, type hardening, and the consecutive-equality range merge

Applied to: `ms178/lccc` main @ `c3c1562`.
Host: Intel Core i7-14700KF (2 cores, 1.9 GiB RAM, 8 GiB swap). All builds use
the **fastbuild** preset with `CARGO_INCREMENTAL=0` and `-j1` (the 2-core /
1.9 GiB box swaps under `-j2` full codegen). Validation is **targeted local
gates only**; GitHub CI is the full-validation gate (per standing directive).

## What shipped this session

### 0. PR #1242 — CI diagnosis, narrow-mask backend, and the masked-leaf expansion

**CI diagnosis (run `47883308038`, four red jobs).** The four failures had
three causes, all diagnosed from the job/step metadata and the local
reproduction, not guessed:

* `Fast local contracts (shard b of 2)` and the `Test Suite` meta-job failed
  because `tests/regression/check_mask_and_interval_folds.py` still described
  the OLD behaviour of the equality-disjunction fold: it used the `{0, 2}`
  set as its negative control and required it to keep two comparisons. `{0,
  2}` IS the complete subset lattice of the mask 2, so the fold owns it and
  it collapses to one mask test — exactly as GCC 16.2 spells it. The
  contract now pins that shape and uses `{0, 3}` (neither a window nor a
  lattice) as the negative control. The `{0, 3}` control is also the
  *attribution* control: it has no win to own, so disabling the passes must
  not make it shorter.
* `Unit tests (release-profile flags)` and `Assertion-enabled units and
  corpus` failed on **two** Rust unit tests whose expectations the
  implementation had legitimately superseded:
  `eq_or_mask_declines_a_mismatched_carrier_width` and
  `eq_or_mask_declines_a_range_leaf`. Both were rewritten to pin the NEW
  behaviour *with a semantic proof* rather than a shape assertion: the
  mismatched-carrier test now checks that the mask test is computed at the
  COMPARISON's width, that the `0`/`1` result is re-tagged at the carrier by
  a `Cast`, and that the folded stream agrees with the original on every
  input; the range-leaf test now checks that the interval leaf is expanded
  into its points, that the union `{0,1,2,3}` is the complete lattice of the
  mask 3, and that the folded stream agrees on every input. The negative
  control for the range leaf (`{0,1,2}`, an INCOMPLETE lattice) is kept and
  still declines.
* No gate was weakened: every failing assertion was replaced by a stronger
  one, and the two regression checkers were corrected against the ORACLE
  (GCC 16.2), not against the old code.

**Narrow (8-bit) mask support — three coordinated changes.**

1. `src/backend/x86/codegen/emit.rs` + `alu.rs`: an `And` whose IR type is
   `I8/U8/I16/U16` applies its mask **at the operand's width**. The 64-bit
   spelling of an 8-bit mask (`andq $-13`) leaves the mask's bits set above
   the operand's width, so the AND's zero flag answers "are all 64 bits of
   the result zero" where the byte-wide test that follows it answers "are the
   operand's 8 bits zero" — two different questions. Spelling the mask in
   the operand's own width (`andl $243`) makes the AND's result have no bit
   above that width, so the two zero flags agree. The mask's own width is
   the only thing that changes: a mask is a bit pattern, so `0xF3` and `-13`
   name the same eight bits. This also makes the AND's zero flag
   *deterministic* where the 64-bit spelling depended on the bits above the
   operand's width, which the IR does not define.
2. `src/backend/x86/codegen/peephole/passes/logical_narrow_test.rs`: the
   narrow TEST after a wider AND is deleted when the AND's zero flag already
   answers it. The obligations are exact and per-flag: the mask must fit in
   the tested width, the AND must be at least as wide as the TEST, the TEST
   must name the AND's own destination in the canonical spelling (`%dil` is
   the low byte of `%rdi`; `%ah` is not the low byte of `%rax`), the TEST
   must be reachable from the AND through straight-line flag-neutral work
   only, and SF — the one flag the two forms can disagree on — must be dead
   after the TEST. At the same width the two forms agree on every flag
   including SF, so no SF proof is owed there. The window between the AND
   and the TEST is bounded (16 instructions), so the pass stays linear.
3. `src/backend/x86/codegen/peephole/passes/mask_test.rs`: a new rule 1b
   recognises the narrow fold's own shape — a mask followed by a zero test of
   the masked byte — and collapses the pair into the byte test itself
   (`andl $243, %edi; testb %dil, %dil` → `testb $243, %dil`). The mask
   must fit in the tested width; the reader must be SF-blind; the flags and
   the masked value must be dead after it.

**Measured effect** (GCC 16.2.0 oracle, `signed char`/`unsigned char`
inputs):

```text
GCC 16.2:  xorl %eax,%eax ; andl $243,%edi ; sete %al       ; ret   (4)
LCCC:      xorl %eax,%eax ; testb $243,%dil ; sete %al       ; ret   (4)
```

Same instruction count, two bytes less code, and the `andl $243` spelling
matches GCC's byte-for-byte. Before rule 1b LCCC emitted
`andl $243,%edi ; sete %sil ; movzbl %sil,%eax` (4 instructions, 13 bytes).

**Masked-leaf expansion (`expand_mask_test`).** A leaf that is itself a
masked test — `(x & C) == K` — is now read back as the set of points it
stands for, so a greedy inner fold cannot hide a larger lattice behind it.
The expansion is exact: the leaf `(y & keep) == k` stands for
`{k | s : s ⊆ ~keep}`, and the subtracting spelling
`((y - base) & keep) == k` for `{base + k + s}` (unsigned carriers only,
because `y - base` wraps there and overflows a signed one). A leaf whose
pinned bits fall OUTSIDE the kept mask (`(x & 0xF0) == 0x03`) is
IMPOSSIBLE — it stands for the empty set — and is not read as the point
{3}; the walk keeps it as a predicate over the masked value, which is what
it is. The walk refuses to mix the two readings (the operands must match),
so a leaf can never be read as a point over one operand and as a set over
another.

The enumeration is bounded, and the bound is what decides between the two
readings: a leaf whose free-bit count is too large to enumerate (2^24
points for `(x & 0xF0) == 0x30` on a 32-bit carrier) stays a predicate over
the masked value, while a leaf with eight free bits
(`(x & 0xFF00) == 0` on a 16-bit carrier, 256 points) is read back as the
set it stands for, and the lattice that results
(`{0..511}` = the complete subset lattice of the mask `0x1FF`) folds to one
mask test `(x & 0xFE00) == 0` — four instructions against GCC 16.2's nine.

**Verification.** Exhaustive differential against GCC 16.2.0 over all 65,536
8-bit inputs for the primal and the dual, plus the masked-leaf shapes
(`/tmp/maskmix.c`: satisfiable, impossible, two masked leaves, an expanding
masked leaf, and both duals) — identical hashes. Narrow-arithmetic
differential (`int8_t`/`uint8_t`/`int16_t`/`uint16_t` AND/OR/XOR/ADD against
GCC 16.2.0 over a 601×601 grid) — identical hash. The corpus contract
`tests/regression/check_eq_or_mask_codegen.py` (now a registered gate in
both CI mirrors) re-checks the meaning against every available oracle over
a window around zero, the 32-bit extremes, and the 16-bit boundaries of the
expanding leaf, and pins the shape of each masked-leaf form.

**Known gaps (pre-existing, NOT introduced by this patch, NOT fixed here).**
The always-TRUE masked leaf `(x & 0xF0) != 0x03` IS dropped by LCCC's
known-bits simplification — it does not appear in the body — so what keeps
the dual of the impossible leaf at nine instructions against GCC's four is
the three consecutive `!=` point comparisons that remain: `(x != 0) &
(x != 1) & (x != 2)` is the threshold `x > 2`, and LCCC combines only the
first two into `x > 1`, keeping `x != 2` beside it. The SEMANTICS are right
(the differential passes); this is a missed optimization in a different pass
(`simplify`/known-bits), and it is left alone rather than folded into a
predicate-fold patch. The dual of the
*satisfiable* masked leaf is behind the oracle for a different reason — the
masked leaf's set is too wide to enumerate, so it stays a predicate over
the masked value and the fold declines — and additionally there is no dual
fold for three `!=` leaves over consecutive points: fourteen instructions
against GCC's nine.

Both shapes are pinned by the corpus contract with BOUNDS (9 and 14), so a
regression fails the gate while closing the gap does not: the bound only
says the body may not grow. When the gap is closed, the bound is tightened
to the oracle's count.

**Terminal boolean behind the mask fold (`return_bool`).** The fold's own
mask test is an ALU instruction whose zero flag IS the answer, and the
terminal boolean behind it had the shape `andl $-13,%edi ; sete %sil ;
movzbl %sil,%eax` — one instruction and one register more than GCC 16.2's
`xorl %eax,%eax ; andl $-13,%edi ; sete %al`. The late `return_bool` peephole
already turns `cmp/test; setcc; movzx; ret` into that xor form, but it
recognised only a compare as the flag producer, so the mask test was left
alone. It now recognises an ALU producer too, which brings the fold's
output to GCC's spelling exactly (`lat0`..`lat3` and `dual0` of
`/tmp/latbench.c` are now byte-identical to GCC 16.2's).

The rewrite MOVES the producer one slot later, past the inserted
`xorl %eax, %eax` — and that xor DOES set the flags, which the old
comment claimed it did not. So the producer has to define every flag the
`setcc` reads; a flag it merely preserves (or leaves undefined) would
otherwise be read as the xor's value instead of the value it had when the
`setcc` ran. `flag_peepholes::flags_defined_mask` is the new shared model
for that question, and it is strictly narrower than the existing kill model
`flags_written_mask`: an undefined flag (AF after `and`) and a preserved one
(CF after `inc`/`dec`, ZF after `bt`) are both absent from it. The shift and
rotate families are absent altogether, because their flag effect depends on
the count operand — a count of zero leaves every flag alone — and the
mnemonic alone does not say which flags they define.

This also tightens the OLD behaviour: `bt` was accepted as a producer for
every condition, including `sete`/`setne`, whose ZF `bt` does not define.
Under the reading that `bt` preserves ZF, that rewrite changed the value of
the comparison; under the reading that `bt` leaves ZF undefined, it pinned a
value the original program left unspecified. A carry condition (`setb`,
`setae`) still folds, because CF is exactly what `bt` defines.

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
- **Rust 1.99.1 -> 1.100.1** bulk update across all operational files
  (scripts, `cache-lock.json`, `agent-cache-lock.json`, `Cargo.toml`, test
  fixtures). Published release tags (`harness-cache-4` / `harness-cache-9`)
  unchanged. Toolchain cache tests: **26 passed**.
  - The toolchain is **not** pinned by version: `rust-toolchain.toml` tracks
    the `stable` channel, so the `Cargo.toml` comment now says that instead
    of naming a version that no file enforces.
  - The Rust 1.100.1 archive's real content digest is
    `cf0d1dc00dbccc0bc63ec0bdb3da8bafe3e969cb3fbfa36dc5e6205467a50fea`
    (211,183,400 bytes), reconstructed from the three
    `kelexine/rust-toolchain` blobs and verified by installation
    (`rustc 1.100.1`, `cargo 1.100.1`, `rustfmt 1.11.0-stable`). The chunk
    pins in `scripts/arena_provision.py` were wrong before this audit and
    now name the real blobs.
  - **Remaining external action:** the content-addressed release asset
    `harness-cache-4/rust-1.100.1-cf0d1dc0….tar.xz` does not exist yet, so
    `scripts/restore_toolchain_cache.py` cannot fetch it by URL. Publishing
    it is one command once the network allows it:
    `gh release upload harness-cache-4 <archive> --repo ms178/lccc`.
    The upload host (`uploads.github.com`) is unreachable from the audit
    sandbox -- TLS `SSL_ERROR_SYSCALL` -- so it cannot be done here. The
    lock file states the correct digest, so the asset is publishable as-is.
- **Subset-lattice mask fold**:
  `(x == c0) | (x == c1) | ...` where the constants form a COMPLETE subset
  lattice of bit-mask `M` collapses to a mask test. The De Morgan dual
  `(x != c0) & (x != c1) & ...` collapses to the `!=` form. Oracle-verified
  against GCC 16.2.0 and Clang 23.1.7.
  - The lattice need not contain zero. A lattice shifted by a base has two
    exact spellings, and the oracles pick between them the same way this
    fold does:
    - the base's bits lie OUTSIDE the mask, so the set is
      `base | subsets(M)` and the test is `(x & ~M) == base` -- one AND,
      one comparison, **no subtraction** and therefore no overflow, so a
      signed carrier is fine too (GCC: `andl $-3; cmpl $1; sete`);
    - otherwise the set is `base + subsets(M)` and the test is
      `(x - base) & ~M == 0` -- one subtraction more, and **unsigned-only**,
      because `x - base` wraps for `x < base` (GCC: `subl $3; andl $-3;
      sete`).
  - A signed carrier is accepted for the subtraction-free spelling: the
    rewrite is a bitwise test, and GCC 16.2 and Clang 23.1.7 emit the same
    `and`/`test` for a signed `int` as for an `unsigned` one.
  - The mask fold now shares ONE flattening walk with the range merge, over
    a reusable scratch buffer, so the walks allocate nothing in steady
    state.
- **Multi-way predicate merge chaining** (commit `f66bd1747`): verified that
  `(a != 0) | (b != 0) | (c != 0)` chains through successive binary merges
  into `(a | b | c) != 0`. Regression test added.
- rustfmt clean on all modified files. CI is the compilation/test validation
  gate.
- Oracles secured: **GCC 16.2.0** and **Clang 23.1.7** both working. ICX
  2026.2 not fetchable (apt-provisioned; direct download 403 Forbidden).

### Contract reconciliation (audit round)

Two upstream regression contracts described the OLD behaviour of the
equality-disjunction fold and had to be reconciled with the oracles, not
with the old code:

* `tests/regression/check_predicate_differences_and_ranges.py` required
  `member_gap` (`x == 0 | x == 2`) to keep TWO comparisons. `{0, 2}` is the
  complete subset lattice of the mask 2, so GCC 16.2 and Clang 23.1.7 both
  collapse it to one mask test (`andl $-3; sete`). The contract now pins
  that shape, and a NEW control `member_sparse` (`x == 0 | x == 3`), which
  is neither a window nor a lattice, still has to keep both comparisons.
* `tests/regression/check_mask_and_interval_folds.py` used the same
  `{0, 2}` shape as its negative control and only checked it "did not
  become a threshold". The control now states the shape explicitly (one
  mask test, no threshold) and gained the same `{0, 3}` companion.
* Two Rust unit tests asserted that `{0, 4}` is an INCOMPLETE lattice. It
  is not: the mask 4 has ONE bit, so its complete lattice has TWO members.
  The tests now use `{0, 4, 8}` (three of the four subsets of the mask
  12) for the incomplete case and add positive tests for `{0, 4}`.

