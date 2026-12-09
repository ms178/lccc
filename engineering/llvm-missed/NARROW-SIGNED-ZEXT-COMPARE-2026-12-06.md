# Signed compare of a zero extension: narrow to the source width

Follow-up on the `parse_wide` and `utf8_tgt` rows of
`tests/llvm-missed-optimizations/check_codegen.py`. This note records what
changed, what was measured, what was tried and rejected, and what remains open.

## The change

`narrow_cast_cmp` in `src/passes/simplify.rs` rewrites `Cmp(op, zext_T->W(x), C)`
to a compare at the source width `T` when the constant fits `T`. It already
accepted the unsigned predicates on an unsigned source and the signed
predicates on a signed source. It rejected a signed predicate on an unsigned
source, although the zero extension is non-negative and `C` is in `[0, 2^n)`,
so signed and unsigned order agree.

The rule now:

- maps `Slt/Sle/Sgt/Sge` on an unsigned source to `Ult/Ule/Ugt/Uge`, the
  predicate the narrowed compare must carry (emitting the signed predicate at
  the unsigned width would be a miscompile, and an earlier draft did exactly
  that);
- canonicalizes `Ule 0` to `Eq` and `Ugt 0` to `Ne`, the forms the range
  answer already gives, so the range and narrowing paths agree.

The census (`casts_dying_under_narrowing`) calls the same predicate, so the
census and the rewrite still decide together.

## Evidence

| check | result |
|---|---|
| `check_codegen.py` (lccc / GCC 16.2 / Clang 23.1.7) | `parse_wide` 9 → 8 (gap +2 → +1); other rows unchanged |
| `parse_wide` at `-O2` | `cmpw $10,%dx` now present, matches GCC's compare form |
| `tests/regression/zext_u16_signed_compare.c` | 0 mismatches over all 65536 values, `-O0`..`-O3` and GCC 16.2 |
| `cargo test --lib` | 10973 passed, 0 failed |
| `check_same_width_cast_range.py` | IR census PASS (29 lines); only failure is the local `mold` absence |
| `run_regression.py --filter cmp` / `narrow` / `cast` | 30 / 32 / 38 passed, 0 failed (skipped-run = `-m32` or host-only) |
| narrowing flag/width scripts | `check_narrow_cmp_flag_law`, `check_cross_domain_sext_cmp`, `check_narrow_cond_width`, `check_cmp_cast_branch_fusion`, `check_bitop_nonneg_zext`, `check_narrow_int_codegen` pass |

Two existing unit tests encoded the old conservative rule and were updated,
not weakened: the census test's blocker is now a negative bound (a bound the
zero extension cannot hold), and the zero-compare canonical form is pinned as
above.

## Found while validating: `IrConst::to_i64` truncated `I128`

The exhaustive matrix (`tests/regression/zext_compare_matrix.c`, 378 compare
functions over u8, u16, u32 and u64 sources) exposed a separate miscompile.
`IrConst::to_i64` returned `Some(v as i64)` for `IrConst::I128(v)`, so
`(__int128)x == 2^64` read the constant as `0` and folded to `x == 0`.

The fix makes `to_i64` exact: an `I128` outside the i64 range returns `None`.
Callers that want the low 64 bits must say so with `to_i128()` and an explicit
cast. `to_u64` remains a low-64-bit projection by design. The change is covered
by `to_i64_exactness_tests` in `src/ir/constants.rs` and by
`tests/regression/i128_wide_constant_compare.c` (17 bad at `-O2` before, 0 after).

A/B on the same binary family, matrix at `-O2`: without the fix, 17343
mismatches; with it, 0. An earlier run of 132025 came from an older binary
built before this edit, with a larger sample count, so it is not comparable.

The matrix's own compile time was also a finding. One `main()` with about 400
loop nests took 27 s at `-O0` and 40 s at `-O2`, while the same checks split
into one helper per function took 4 s and 6.6 s. The run time is 0.02 s.

Root cause, located and fixed (see the compile-time entry in the commit
history): the backward liveness solvers in the peephole pass iterated in
reverse textual order with a 64-round cap. At `-O0` a branch often targets an
earlier block, so a fact moved one block per round against the text. The
`main()` hit the cap, its liveness came back unknown, and 1026 of 1200 span
refreshes then fell back. Both solvers now visit nodes in postorder through
one shared helper. Separately, LICM asked O(depth) dominance questions per
candidate; `analysis::DomTree` answers them in O(1). The unsplit 378-step
`main()` now compiles in 4.3 s at `-O0` (was 10.9 s) and 16.0 s at `-O2` (was
21.8 s), with 0 mismatches. The `-O2` assembly is byte-identical; the `-O0`
assembly differs only in register choice and removes 204 lines, because the
solver now converges on `main`.

The matrix stays split in the committed test for its readability. The
remaining `-O2` cost is spread across inlining, the peephole pass and
`dominates_idom` callers in other passes (an O(depth) walk, not yet converted).

Final matrix at this tree (fastbuild, zero warnings): lccc `-O0`..`-O3` 0
mismatches, clang-23 `-O2` 0, GCC 16.2 `-O0` and `-O2` 0.

## Rejected: move the trailing mask past the select (`utf8_tgt`)

`Select(c, And(x, m), K) -> And(Select(c, x, K), m)` when `K & m == K` was
implemented, unit-tested and measured. It removed the `movsbl` that the
same-width signed cast emitted, but the result is still six instructions, the
same count as before: the select now reads a real `movzbl` of the zero
extension, because the old `and` consumed the byte in place and the extension
disappeared by accident. The rule was reverted. It is not a gain on its own.

## Re-audit of the two open rows (this change)

Both were re-checked against the code before any edit was made.

- `parse_wide`: lccc emits `movzwl %di,%r8d; subl $48,%r8d; addl %r8d,%esi`.
  `lower_binop` allows the three-operand LEA only when `size == S64`
  (`lea_size` keeps S32 for narrow ops, but the add path does not use it), and
  `Sub` is lowered by the generic two-address ALU routine with no fold hook.
  A fold needs (a) a 32-bit three-operand LEA, (b) the `sub` folded into the
  displacement, and (c) proof that the `sub` result has exactly one reader
  that is the add. That is cross-instruction isel work, expected to save one
  instruction. Left open rather than patched in a peephole.
- `utf8_tgt`: the rejected pattern rule confirms the gap is a demanded-bits
  fact (the select's consumer masks to a width no wider than the zero
  extension's source). Still open; a backend analysis.

## Still open

- `utf8_tgt` (+1, lccc 6, Clang 5). Clang reads `%edi` directly in the
  `cmovll`, because the select result is masked afterwards and the bits above
  the mask do not matter. Matching that needs a demanded-low-bits fact for a
  zero extension whose only consumer is a select feeding a mask no wider than
  its source. That is a backend demanded-bits analysis, not a pattern rule.
  Open.
- `parse_wide` (+1, lccc 8, GCC 7). The remaining gap is the fold
  `prefix + (zext(ch) - 48)` into one `leal -48(%rdi,%rsi)`. Lowering in
  `isel.rs` `lower_binop` allows the three-operand LEA only for 64-bit adds, so
  a 32-bit form is needed, and it must be proven adjacent to its single user.
  Open.
- Compile-time superlinearity for one large function with many loop nests:
  root cause fixed (postorder backward liveness, O(1) LICM dominance; see the
  matrix note above). Closed for the matrix; the other `dominates_idom`
  callers are a follow-up.
- `cvtph2ps` loop and `expat_xml_scan` runtime gaps: unchanged by this work.
  See the earlier records. Open.
