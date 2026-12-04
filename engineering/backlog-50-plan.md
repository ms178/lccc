# Next 25 backlog deliverables: diagnostic precision and attribute propagation

## Baseline and selection

Baseline: merged PR #1229, `0168f642d6ff13035a75bb2aa58392193ca65f0f`.
The previous delivery is not part of this diff. The saved fastbuild compiler's
SHA-256 is `7d6f4cf0dd0ec6694dcd50106feef576547617a6fe6f3c587e2aa0fcaed53227`.
The initial measurements used the then-required 4 GiB swap file. Current builds
use explicit `LCCC_SWAP_SIZE=8G`, fastbuild, one job and denied Rust warnings.
The follow-up audit is in `docs/reviews/backlog-50-redteam.md`.
Only targeted local gates are run; hosted CI
is the final gate, not an unexecuted full local suite.

Screening independently compiled 50 source probes with the baseline and GCC
16.2.0. The ordinary/invalid UCN identifier probes already agree and are NOT new
work. The diagnostic deficits below reproduce. Each item is a bounded slice of
the root `backlog.md` programmes, not completion of an entire programme. Related
subfamilies share a row rather than inflating the count with flag aliases or
individual assertions.

| # | Backlog parent | New effect to deliver |
|---:|---|---|
| 1 | MB-12 / GP-09 | Unused labels, respecting direct/computed/asm goto and function scope |
| 2 | MB-12 / GP-09 | Assigned-but-unread parameters, including level/group policy |
| 3 | MB-12 / GP-09 | Unused local typedefs with lexical ownership and real type uses |
| 4 | MB-12 / GP-09 | Empty control-statement bodies without flagging deliberate loop idioms |
| 5 | MB-12 / GP-09 | Ambiguous dangling `else`, preserving explicit-brace controls |
| 6 | MB-12 / GP-09 | Suspicious logical operators, equal operands and incompatible ranges |
| 7 | MB-12 / GP-09 | Logical-not/comparison precedence, respecting parentheses |
| 8 | MB-12 / GP-09 | Constant comparisons outside boolean value ranges |
| 9 | MB-12 / GP-09 | Bitwise operations on boolean expressions |
| 10 | MB-12 / GP-09 | Suspicious integer arithmetic in boolean contexts |
| 11 | MB-12 / GP-09 | Always-nonnull addresses, with weak-symbol and macro controls |
| 12 | MB-12 / GP-09 | Array-to-array comparisons and explicit-decay controls |
| 13 | MB-12 / GP-09 | Tautological comparisons, excluding side effects/volatile/FP-NaN traps |
| 14 | MB-12 / GP-09 | Duplicated conditions in an `if`/`else if` chain |
| 15 | MB-12 / GP-09 | Identical conditional branches, preserving side effects and macro controls |
| 16 | MB-12 / GP-09 | Shift diagnostics: invalid counts, negative values and signed overflow |
| 17 | MB-12 / GP-09 | Void/function-pointer arithmetic diagnostics |
| 18 | MB-12 / GP-09 | Nested external declarations |
| 19 | MB-12 / GP-09 | Floating equality diagnostics with exact/self-comparison controls |
| 20 | MB-12 / GP-09 | `-Wwrite-strings` qualifier semantics rather than mere flag acceptance |
| 21 | MB-12 / GP-09 | `sizeof` misuse: pointer division, adjusted parameters and memory-call sizes |
| 22 | GP-04 / MB-12 | Nonnull call/parameter contracts and their independent warning policies |
| 23 | MB-12 / GP-12 | Format checking: annotated calls, scanf, format_arg, invalid/extra/empty formats and format=2 subfamilies |
| 24 | GP-04 / MB-12 | Deprecated/unavailable typedef, tag and member uses with lexical identity |
| 25 | GP-04 / MB-12 | Result contracts carried by function types through members, casts and returned pointers |

## Follow-up and research obligations

- Fix the previous delivery's valid-K&R unused-parameter/call caret gaps and the
  token-paste diagnostic-column discrepancy; these are additional follow-ups,
  not replacements for a selected new effect.
- Pin baseline failures, live GCC verdict/text/severity/policy, silent controls,
  four-target compilation, source provenance and regression compatibility.
- Reintroduce implementation defects in a compiled mutation experiment; source
  variants alone do not prove that the new gates detect implementation failures.
- Preserve type/ABI/codegen identity when adding diagnostic-only metadata. In
  particular attributes must not leak between same-named declarations, unrelated
  equal-signature function types, or record shadows.
- Research sources are pinned current GCC master
  `4e59197dddc31acbcfdc7c792ed2cfdc0763dee5` and LLVM main
  `e07e5844c5e59e8c5d2336dddd284a2e7efb8947`. GCC 16.2.0 remains the executed
  compatibility oracle; reading git HEAD is not execution or a speed comparison.
- Favor shared lexical metadata and operator-specific checks over repeated TU
  scans, name-based guesses or diagnostic-only pseudo implementations. Check
  disabled-warning costs and artifact identity; do not claim runtime superiority
  from static code shape. Any vendor performance comparison requires the exact
  GCC 16.2, Clang 23.1.6 and authenticated Intel ICX 2026.2 toolchains.

## Completion status

The 25 bounded effects and their K&R/paste follow-ups are implemented. Hosted-CI
record-clone/audit failures and the numeric format-operand follow-up are repaired
without weakening gates or changing nesting limits. Live GCC
source gates, four-target anchors, source/ABI identity controls and one compiled
compound mutation are recorded in `docs/reviews/backlog-50.md` and
`engineering/evidence/backlog-50/final.json`. Root backlog edits remove only
these bounded slices; the parent programmes remain open. Hosted CI is the final
acceptance gate and is recorded separately after the PR runs, never inferred
from the local results.
