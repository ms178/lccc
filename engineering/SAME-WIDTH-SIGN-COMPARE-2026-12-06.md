# Same-width sign reinterpretation under a compare: decision record

Status: the IR-level rule was reverted. This note records the measurement, why
the rule is unsound for this compiler, and what a sound version must do.

## Measured gain (real, but not reachable at the IR level)

`objdump` instruction counts for `(signed char)c < 0` in a loop, byte live
after the compare (`-O2 -march=x86-64-v3 -fwrapv`):

| build | instructions |
|---|---|
| main | 20 |
| IR rule: a same-width compare reads the source | 17 |
| GCC 16.2 | 21 |

The 17-instruction form reads the byte's register with `test %r10b,%r10b`
and uses a branch-free `cmovl`. The `movsbl` that defined the signed home of
the cast result disappears. The other shapes measured (`classify`, `range`,
`select`, `live_after`) and `utf8_tgt` are unchanged.

## Why the IR rule was rejected

`scripts/check_same_width_cast_range.py` pins the project's decision: a
same-width signedness cast is a guard. It may be deleted only when the
source's sign bit is provably clear. Its IR census requires 17 control
functions to keep their same-width cast in the final IR, and its red-team note
records that an unconditional fold removes all 17 and is caught only by that
census.

The IR rule deleted those casts for compares with no sign-bit proof. The
census failed (`i64_signbit: required guard Cast was lost`), and the ICX leg
of the same contract failed with it. Runtime results cannot catch this: the
backend re-canonicalizes the upper register bits on every ISA, so a missing
guard still runs correctly. The census is the only check that sees it.

## What a sound version needs

Keep the IR cast. Change codegen only: a same-width cast whose result is read
only by compares at its own width (`Cmp` at the cast's target type) takes its
operand from the source's home, at that width. The compare never reads the
upper bits, so the canonical extension of the cast result is never observed.
The IR census still sees the cast. The source register must stay live until
that compare: in `utf8_tgt`, `andl $63,%edi` overwrites the source before the
compare, so the route needs a liveness check across the `and` (see
`SAME-WIDTH-COMPARE-2026-12-08.md`). This is a backend-liveness change and needs
its own census and four-ISA evidence before it lands.

## Regression coverage kept

`tests/regression/same_width_sign_compare.c` checks every byte value against
arithmetic references (not the signed idiom), at `-O0` through `-O3`. It is a
runtime guard for any future version of this rule.
