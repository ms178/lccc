# Same-width compare strip and the VLA guard analysis (2026-12-08)

Scope: the `utf8_tgt` residual in `tests/llvm-missed-optimizations/` and the
VLA diagnostic analysis that the strip exposed. Re-applies the simplifier rule
that was reverted in `8ad694b4`, with the analysis fix the revert note missed.

## The shape

`(int8_t)byte < -64` lowers to `v3 = Cast(U8 -> I8, byte)` and
`Cmp(Slt, v3, -64, I8)`. The cast is a same-width reinterpretation, and the
backend lowers it to `movsbl`, whose only reader is the compare.

## The rule

`Cmp(op, (T)x, C, W)` becomes `Cmp(op, x, C, W)` when the cast is a same-width
integer reinterpretation (`size(T) == size(W) <= 8`) and the cast dies under
the narrowing census. Both forms read the same W-bit pattern, so every
predicate (signed, unsigned, `Eq`/`Ne`) keeps its answer on every bit pattern.
The compare keeps its width and constant, so no constant is converted.

Gate: `simplify_skip("cmp")`, the existing compare knob, so no new knob is
introduced. The census (`casts_dying_under_narrowing`) and the rewrite decide
through the same `same_width_reinterpret` predicate, so neither can leave a cast
alive beside its replacement.

## What the reverted attempt was missing

The VLA diagnostic analysis (`src/driver/vla_diagnostics.rs`) reads the
optimized IR. Once the strip removes the cast, a compare reads a producer whose
own type is the other signedness, and the analysis mishandled that pairing:

* `unsigned-view-positive-guard` (`if ((unsigned)n > 16) return;` with `int n`)
  lost its fall-through bound `[0, 16]`. The unsigned-predicate rule keyed on
  the compare's type, not the producer's. Measured: 15 mismatches against GCC
  16.2 on x86 at `-O2`/`-Os`/`-Oz` in the gate's case table (1,872 checks).
* A latent unsoundness, present before this change: an unsigned predicate on a
  signed producer, e.g. `Ugt 0` on `I8` with compare type `U8`, claimed the
  interval `[1, 127]`, but `-128` (bit pattern `0x80`) satisfies the predicate.
  The new exhaustive sweep reproduces this (mutant run: `I8 Ugt 0 as U8:
  -128 outside 1..=127`).

The fix uses the producer's signedness for unsigned predicates. A signed
producer keeps only its nonnegative part under `Ule k` with `k >= 0`, and no
other unsigned bound is provable from the interval alone.

## Alternatives weighed

| Option | Result |
|---|---|
| Backend `movsbl`+`cmpb` rewrite | Unsound as a peephole: `andl $63,%edi` clobbers the source between the extension and the compare, and its flags block moving the compare up. Rejected. |
| Keep the cast, change only the VLA analysis | No effect on codegen; `utf8_tgt` stays at a `movsbl`. Rejected. |
| Strip and fix the VLA analysis (chosen) | One sign-extension fewer per byte compare; the VLA gate and soundness sweep pass. |
| Drop the strip for signed compares | Loses the case the backlog names. Rejected. |

## Measured effect

* `utf8_tgt` (`check_codegen.py`, `-O2 -march=x86-64-v3 -fwrapv`): body now
  `movzbl %dil,%edx; andl $63,%edx; cmpb $-64,%dil; movl $0,%eax; cmovll %edx,%eax; ret`.
  The `movsbl` is gone, and the compare reads `%dil` directly. The instruction
  count stays 6 (GCC 16.2: 6, Clang 23.1.7: 5). The residual +1 against Clang is
  a select-then-`and` shape (Clang selects `192` and masks once), a separate item.
  Claimed honestly: this is a removed sign-extension, not a count reduction.
* Runtime fixture `tests/regression/same_width_cmp_strip.c`: checksum
  `0a0dc88e21427ebe` on lccc, GCC 16.2 and Clang 23.1.7 at `-O0` and `-O2`.
* Unrelated rows of `check_codegen.py` are unchanged (verified in the same run).

## Tests

* Simplify unit tests: `same_width_cast_is_stripped_under_every_predicate`,
  `same_width_cast_strip_keeps_constant_on_the_right`, and the amended
  `zero_extensions_answer_signed_comparisons_against_zero` (522 simplify-filter
  tests pass).
* VLA unit tests (12 pass): `unsigned_guard_on_signed_producer_keeps_its_nonnegative_part`
  and the exhaustive 8-bit soundness sweep
  `constrained_bounds_contain_every_satisfying_byte_for_every_reading`. The sweep
  fails on the pre-fix rule (mutant verified).
* Shape: `tests/corpus/test_same_width_cmp_shape.py` (2 pass).
* Self-test: `scripts/check_same_width_cast_range.py --self-test` (49 mutations).
* VLA parity on x86: `tests/regression/check_vla_size_warnings.py` cases, all
  six `-O` levels and thirteen flag sets, 0 mismatches of 1,872. The other three
  backends need cross binaries, which only CI builds.
* Census: `scripts/audit_census.py --check` passes at baseline.
* `cargo fmt --all -- --check` passes. Zero warnings in the fastbuild and test builds.
