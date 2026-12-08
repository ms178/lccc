# Same-width compare cast: rejected rewrite and the VLA guard fix (2026-12-08)

Scope: the `utf8_tgt` residual in `tests/llvm-missed-optimizations/`, the
simplifier rule that tried to remove it, and the VLA diagnostic analysis that
the attempt exposed. Final decision: **the simplifier rule is not adopted**;
the VLA analysis fix is kept.

## The shape

`(signed char)byte < -64` lowers to `v3 = Cast(U8 -> I8, byte)` and
`Cmp(Slt, v3, -64, I8)`. The backend lowers the same-width cast to `movsbl`,
whose only reader is the compare.

## The rejected rule

`Cmp(op, (T)x, C, W)` -> `Cmp(op, x, C, W)` for a same-width integer
reinterpretation, when the cast dies under the narrowing census. It was
attempted twice (`d4493251`, reverted in `8ad694b4`; re-applied in
`18174a0f`, reverted again by this change). Both attempts failed CI on the
same jobs.

### Why it is rejected (measured)

| Evidence | Result |
|---|---|
| CI run `48114538928` on `18174a0f` | Failed five jobs: debug-assertions corpus, SSA corpus, Fast local contracts shard b, SV-03 ICX, Test Suite gate. Same six-job pattern as `d4493251`. |
| `tests/regression/path_range_var_minus_one_uintmax.c` at `-O2` | The `link_failure` edge that GCC 16.2 deletes (`(unsigned)(var-1) < UINT_MAX` with `var > 0`) survives. Knob bisection: `CCC_SIMPLIFY_SKIP=cmp` removes it, `cmprange` does not. The strip hides the cast from the path-range fact. |
| `scripts/check_same_width_cast_range.py` (IR census) | Fails: `i8_signbit`, `i16_signbit`, `i64_signbit` lose their required guard `Cast`. The census is the load-bearing ISA invariant (its header: an unconditional same-width fold removes all 17 guard casts; the host and four-ISA runtime cannot detect it because ABI canonicalization repairs upper bits). |
| `utf8_tgt` gain | One sign extension removed; instruction count unchanged (6, GCC 16.2 6, Clang 23.1.7 5). |
| `simplify.rs` test `exact_product_half_tests` | The strip changed an expectation (`lhs: Value(1)` -> `Value(0 | 1)`) to match the new IR. That is an accepted-to-fit change, not verification; reverting restores the original expectation. |

Cost against benefit: the rule breaks a documented ISA invariant and a
range fact, for one removed sign extension. Rejected.

## Alternatives for the `utf8_tgt` residual (not implemented here)

| Option | Status |
|---|---|
| Simplifier strip (above) | Rejected: census, range fact, CI. |
| Backend `movsbl`+`cmpb` peephole | Unsound as a peephole: `andl $63,%edi` clobbers the source before the compare, and the flags block moving the compare up. Rejected. |
| Backend compare-width selection: an 8-bit signed compare reads the byte register when the extension feeds only that compare | Keeps the IR census intact (the cast stays in IR, the backend chooses the width). Needs a liveness-checked peephole across the `andl`. Open item; the measured upside is one instruction. |

The `utf8_tgt` gap therefore remains: `movsbl` is present and the count is 6
against Clang's 5. The gap is documented, not claimed closed.

Status recheck (2026-12-06, HEAD `9d8c40c3a`): the count is still 6, the
assembly is `movsbl %dil,%esi; andl $63,%edi; cmpb $-64,%sil; movl $0,%eax;
cmovl`. The compare reads the copy in `%sil` because `andl` overwrites `%edi`
first. Two constraints for any backend route:

* A compare that reads the source byte directly must keep the source live until
  that compare. Otherwise it reads the masked value. The register allocator
  currently treats `%edi` as dead after the `andl`, so this is a liveness change,
  not a peephole.
* Replacing `movsbl` with a 32-bit copy keeps the instruction count at 6 by
  construction. It changes only the extension, not the count, so it does not
  close the gap.

## The VLA guard fix (kept)

`src/driver/vla_diagnostics.rs` judged an unsigned predicate by the compare's
type rather than the producer's signedness. That is a latent unsoundness that
exists without the strip: an unsigned predicate on a signed producer, e.g.
`Ugt 0` on `I8` read as `U8`, was given the interval `[1, 127]`, but `-128`
(bit pattern `0x80`) satisfies it.

The fix: a signed producer keeps only its nonnegative part under `Ule k` with
`k >= 0`; no other unsigned bound is provable from the interval alone.

Evidence:

* Exhaustive 8-bit soundness sweep
  `constrained_bounds_contain_every_satisfying_byte_for_every_reading` fails on
  the pre-fix rule (mutant verified: `I8 Ugt 0 as U8: -128 outside 1..=127`).
* VLA x86 parity gate (`tests/regression/check_vla_size_warnings.py` cases,
  six `-O` levels, thirteen flag sets): **1,872 checks, 0 mismatches** with the
  strip reverted. Before the fix, with the strip present, 15 mismatches.
* Unit tests: `unsigned_guard_on_signed_producer_keeps_its_nonnegative_part`
  and the sweep above.

## Tests kept or removed

* Kept: runtime fixture `tests/regression/same_width_cmp_strip.c` (same-width
  compare answers for every predicate; correctness, independent of the rule).
* Removed with the rule: `same_width_cast_is_stripped_under_every_predicate`,
  `same_width_cast_strip_keeps_constant_on_the_right`, the amended
  `zero_extensions_answer_signed_comparisons_against_zero` expectation, and
  the corpus test `test_same_width_cmp_shape.py` in the corpus directory (deleted with the rule; it pinned the rejected shape).

## Validation

* `scripts/check_same_width_cast_range.py --self-test`: PASS (49 mutations).
* Same checker, IR census on the local build: all `PASS IR` rows.
* Host and cross-ISA legs need `mold` (not installed locally); they run in CI.
* `tests/regression/path_range_var_minus_one_uintmax.c`: `link_failure` edge
  deleted at `-O2`, matching GCC 16.2.
