# Scalar predicate folds: differences, intervals, membership, sign magnitude

This is the code half of the 2026-10-31 re-inventory. The audit itself — 151
reports, one verdict each, and the eight gaps it measured — lives in
[AUDIT-2026-10-31.md](AUDIT-2026-10-31.md). This document covers what the
compiler now does differently, why each rewrite is admissible, and what the
three oracles say.

Everything here was driven by measurement, not by taste: every rewrite was
first reproduced as a three-compiler instruction-count gap on x86-64 at `-O2`,
then implemented, then re-measured against the same three compilers.

**Round 3 (2026-11-01)** adds the two rewrites §10 and §11 describe: comparison
dominance (`(x != 0) & (x > 4)` is `x > 4`) and the truncated complement
(`trunc32(not64(sext64 v))` is `~v`). Both were reproduced as three-compiler
gaps on a 53-idiom scalar probe (`/home/user/probe3/probe.c` in the session that
wrote them; the shapes are reproduced in the gate scripts), and both are
measured on the same 2,791-file sweep as the earlier rounds.

**Round 2 (2026-11-01)** closed two of the items this document listed as "not
done" — the lowest-set-bit matcher and a ring-correct interval width that lets
windows crossing zero fold — and added the `0 - x` negation canonicalisation
they depend on, plus a truncated-negate fold (§9) that removes the last
extension/truncation round trip around a 32-bit negation. Sections 6–9 below
are new; the measurements table and the "What is not done" list are updated in
place.

## Names

The passes are named for what they do, not for when they were written. Nothing
in the tree is called a batch:

| Artifact | Name | What it is |
| --- | --- | --- |
| pass (`src/passes/difference_compare.rs`) | `diffcmp` | `(a - b) <op> 0` → `a <op> b` |
| pass (`src/passes/interval_compare.rs`) | `interval` | range and membership tests → one unsigned compare |
| pass (`src/passes/sign_magnitude.rs`) | `signmag` | `|x|` and `|a - b|` → mask, XOR, subtract |
| matcher (`bit_idioms.rs`) | `fold_shift_pair_into_mask` | `(x << k) >>u k` → `x & (2^(W-k)-1)` |
| matcher (`bit_idioms.rs`) | `fold_unit_interval_test` | `(x == 0) \| (x == 1)` → `x <=u 1` |
| matcher (`bit_idioms_compare_dominance.rs`) | `fold_compare_dominance` | `(x != 0) & (x > 4)` → `x > 4`; a join of two comparisons of one value is its stronger (or weaker) operand |
| matcher (`bit_idioms_bit_select.rs`) | `fold_bit_select` | `x \| 1 << n` → `BitSet`, `x & ~(1 << n)` → `BitClear`, `x ^ 1 << n` → `BitToggle`, `(x & 1 << n) != 0` → `BitTest`, and `(x ^ m) ^ m` → `x` |
| matcher (`bit_idioms_predicate.rs`) | `fold_eq_or_mask` | a disjunction of equality tests whose constants are the subsets of one mask → one mask test; a leaf that is itself a masked test is read back as the set of points it stands for |
| matcher (`bit_idioms.rs`) | `fold_lowest_set_bit` | `1 << Ctz(~x)` → `(x + 1) & ~x`, plus the exact `~x == 0` arm |
| rule (`simplify.rs`) | `zeroneg` | `0 - x` → `Neg x` (the modular negate, canonically spelled) |
| rule (`simplify.rs`) | `negcast` | `(i32)(-(i64)(i32)v)` → `-(i32)v` (a truncation distributes over a negate) |
| rule (`simplify.rs`) | `notcast` | `(i32)(~(i64)(i32)v)` → `~(i32)v` (a truncation distributes over a complement) |
| tests (`bit_idioms_mask_interval_tests.rs`) | — | production-matcher tests for the two matchers |
| gate (`check_predicate_differences_and_ranges.py`) | `predicate-differences-and-ranges` | the three passes |
| gate (`check_mask_and_interval_folds.py`) | `mask-and-interval-folds` | the two matchers |
| gate (`check_eq_or_mask_codegen.py`) | `eq-or-mask-codegen` | the equality-disjunction lattice fold, its masked leaves and their duals |
| gate (`check_lowest_set_bit_fold.sh`) | `lowest-set-bit-fold` | the lowest-set-bit matcher and `zeroneg` |
| gate (`check_narrow_negate_fold.sh`) | `narrow-negate-fold` | `zeroneg`, `negcast` and `notcast`, with the untouched widths pinned as controls |
| gate (`check_compare_dominance_fold.sh`) | `compare-dominance-fold` | `fold_compare_dominance`, both directions, with the two non-dominant shapes pinned as controls |
| gate (`check_bit_select_fold.sh`) | `bit-select-fold` | `fold_bit_select` on x86-64/i686/AArch64/RISC-V, with the non-single-bit shapes pinned as controls |
| tests (`bit_idioms_lowest_bit_tests.rs`) | — | executes the rewritten block against the reference semantics |
| tests (`bit_idioms_compare_dominance_tests.rs`) | — | evaluates the join and the returned `Copy` over the whole 8-/16-bit ring |
| tests (`bit_idioms_bit_select_tests.rs`) | — | evaluates the original shift shape and the returned bit operation over every ring |

## The five rewrites

### 1. Difference compare — `diffcmp`

```c
int f(int a, int b) { return (a - b) > 0; }        /* 5 -> 4 instructions */
```

`(a - b) <op> 0` reads the two subtrahends directly; the subtraction then has no
reader and DCE retires it. The rule is typed because modular subtraction is not
order-preserving:

* `Eq`/`Ne` fold at every width and signedness — a difference is zero exactly
  when the operands are equal.
* Unsigned `(a - b) >u 0` ↔ `a != b` and `(a - b) <=u 0` ↔ `a == b`; every other
  unsigned order form is refused, because wrapping turns "below" into "far
  above".
* Signed order (`Slt`/`Sle`/`Sgt`/`Sge`) is admitted only when the module's pass
  policy says signed overflow is undefined (`wrap_signed_overflow == false`, the
  C default). A module built with wrapping signed arithmetic keeps the
  subtraction — the test suite pins both branches.

The subtraction must have exactly one reader, the comparison. Its flags are
free in the original shape (`subl` sets them, `setg` reads them), so folding a
*shared* difference inserts a comparison where the backend had none. Measured
before the guard: +13 instructions in `div_mod_by_const_exhaustive.c` and +5 in
`sign_test_cmov.c`. With the guard both files are exactly as they were.

### 2. Interval and membership predicates — `interval`

```c
int      f(int x)      { return (x > 3) & (x < 10); }   /* 9 -> 5 */
int      g(int x)      { return x > 3 && x < 10; }      /* 7 -> 5 */
int      h(unsigned x) { return x == 0 || x == 1; }      /* 7 -> 4 */
unsigned k(unsigned x) { return (x < 4) | (x > 9); }    /* 9 -> 5 */
```

Four shapes collapse into one unsigned compare against a wrapped difference:

```text
(x >= L) & (x <= U)   ==   (uW)(x - L) <  U - L + 1
(x <  L) | (x >  U)   ==   (uW)(x - L) >  U - L
(x == A) | (x == A+1) ==   (uW)(x - A) <  2
```

The wrap is the trick: a value below the interval becomes a huge unsigned
number, so one compare covers both bounds. A window of `2^31` or more destroys
that argument and is refused, as is an empty window, a mixed `==`/`!=` pair, a
non-consecutive membership set (`{0, 2}` keeps both compares) and two predicates
on different values.

Both this pass and `diffcmp` run **late** — after every vectorizer and after
`range_check` — and that placement is a measurement, not a preference. Run
early, the interval fold took apart exactly the shapes the passes downstream
want: an `and` of two compares is what the vectorizers' mask-fusion matchers
recognize. Over the 3,016-file test corpus the early placement cost **141
instructions in `vec_range_mask_fusion.c`**, 19 in `range_fold_branch.c`, 6 in
`expat_name_scan_kernel.c` and 5 in `range_check_fold.c`, while the late
placement keeps every one of those files at its original size *and* keeps the
scalar wins below.

Two further details come straight out of that sweep. A window whose lower bound
is zero emits no subtraction at all — the first version emitted `subl $0` and
paid one instruction per folded test. And the if-converted `&&`/`||` spelling
only exists after if-conversion, so the late placement is also the earliest
point at which those shapes are visible at all.

### 3. Sign magnitude — `signmag`

```c
int f(int a, int b) { return a > b ? a - b : b - a; }   /* 8 -> 7 */
int g(int x)        { return x < 0 ? -x : x; }          /* 6 -> 6, branchless */
```

```text
s = x >>s (W-1);  |x| = (x ^ s) - s
d = a - b;        s = d >>s (W-1);  |a - b| = (d ^ s) - s
```

Both identities are exact in the ring — `Neg` of the type minimum wraps to the
type minimum and the identity agrees there — so no undefined-behaviour argument
is needed. Lowered this way the abs-difference select loses its conditional move
and matches GCC's count.

`|x|` itself is **count-neutral** (6 → 6): the three-instruction identity costs
the same as LCCC's conditional-move lowering because the return-value copy is
still needed. GCC reaches four instructions by reusing the negation's own flags
in the conditional move — an instruction-selection gap, tracked here rather than
claimed as a win. The gate reports it as a note, not as a pass.

### 4. Shift pair → mask — `fold_shift_pair_into_mask`

```c
uint32_t f(uint32_t x) { return (x << 3) >> 3; }        /* 4 -> 3 */
```

The surviving mask must fit an unsigned 32-bit immediate. Wider masks need a
materialized constant: `(x << 1) >>u 1` on `uint64_t` became `movabsq $0x7fff…;
andq` — four instructions and ten bytes of constant where the pair was four and
eight, and GCC emits `movq; btrq $63`. A 3,016-file asm sweep found that case in
`clang-c/C2y/n3369_3.c`; the guard now refuses it.

### 5. Unit-interval membership — `fold_unit_interval_test`

```c
int f(unsigned x) { return (x == 0) | (x == 1); }        /* 9 -> 4 */
```

`(x == 0) | (x == 1)` is `x <=u 1` and `(x != 0) & (x != 1)` is `x >u 1`. The
`{0, 2}` control keeps both compares.

### 6. Lowest-set-bit isolation — `fold_lowest_set_bit`

```c
unsigned      f(unsigned x)           { return 1u << __builtin_ctz(~x); }     /* 9 -> 8 */
unsigned long long g(unsigned long long x) { return 1ull << __builtin_ctzll(~x); } /* 12 -> 8 */
```

The shift count is masked modulo the operand width — every backend emits a bare
`shl %cl`, and `fold_binop` evaluates the same way — so the expression is
exactly

```text
1 << (ctz(~x) mod W) == ~x & -~x == (x + 1) & ~x     for ~x != 0
                     == 1                            for ~x == 0
```

and `-~x IS x + 1`, so the negate folds into the increment and only an `add`
and an `and` remain.

**The zero arm is not decoration.** At `~x == 0` the masked count wraps to
`1 << 0`, so the answer is `1`, while `(x + 1) & ~x` is `0`. Dropping the arm
would be a miscompile that the C source cannot show (`__builtin_ctz(0)` is
undefined behaviour) but that the IR can: `Ctz(0) == width` is part of its
contract, and `Shl` masks its count, so `1 << Ctz(0)` is well defined *there*.
One `cmov` restores the case on the flags the `and` already set — `and` clears
ZF exactly when the isolated bit is absent — so the sequence stays branch-free
and needs no test of its own.

The x86-64 win is mostly the 64-bit zero fixup: a 64-bit `Ctz` costs
`test/jnz/mov $64/jmp/bsfq` plus the count staging and the shift, while the
isolated-bit form is `not/add`, `and`, `mov $1`, `cmov` at both widths. The
remaining two instructions against GCC (8 versus 6) are register-allocation
copies, not fold work: the same shape written by hand in C
(`unsigned y = ~x, m = y & -y; return m ? m : 1u;`) also compiles to six.

**The plain `1 << Ctz(y)` is deliberately left alone.** Measured, the count path
is 5 instructions at 32 bits and 6 at 64 (the 32-bit zero fixup is the
`mov $32,%ecx` that `bsf` leaves untouched), while `y & -y` plus its zero arm is
8 at both widths. Recognising it would be a pessimisation, so the matcher
requires the complement, and `check_lowest_set_bit_fold.sh` pins the plain form's
instruction counts (≤5, ≤6) so a future change cannot quietly regress it. Clang
reaches 4 on both widths — it applies `y & -y` with no zero arm, which is only
sound because `ctz(0)` is undefined in C; the IR `Ctz(0) == width` is not, so the
arm cannot be dropped here. With
BMI1 available the isolated bit is a single `blsi`; that selection belongs in the
backend and is the reason to revisit the general form later.

### 7. Constant-zero negation — `zeroneg`

```c
unsigned f(unsigned x) { return 0u - x; }    /* 4 -> 3 */
```

`0 - x` is the modular negate. The identity is trivial; the spelling is not.
`Sub` has to materialise the zero (`xorl; subq`) while `Neg` is one `negl`, and
every consumer that understands a negation — the `x & -x` recognition above,
`try_cancel_add_sub`, the `bit_idioms` count-source rules, the backends' negate
and flag folds — only speaks `Neg`. Source negation already arrives as `Neg`;
this is the spelling that macro-expanded and unsigned code uses.

It is not applied to floats (`0.0 - x` is `+0.0` at `x = +0.0`, and `-x` is
`-0.0`), and `0 - 0` still folds to the constant first. The narrow-type case is
the interesting one in practice: the packed-mask kernels build masks as
`(u16)(0 - (u16)(a < b))`, and the `Neg` spelling lets the backend emit one
`negw` where the subtraction needed a full-width `xorl; subq` plus the reloads
that the fixed accumulator forces — 297 instructions off `packed_mask_tree_16_256`
and 499 off `packed_mask_shifts.c` as a whole, with the packed-mask gate green in
all 15 mode/level combinations (`correct: true`).

### 8. Domain-ordered interval width — `interval`

```c
int f(int x) { return x > -8 && x < 8; }      /* 7 -> 5, GCC 5 */
```

`interval` stores its bounds the way `predicate` normalised them: masked into the
operand ring. A window that starts below zero therefore stores its lower bound
*above* its upper one (`[-7, 7]` at 32 bits is `[0xFFFF_FFF9, 7]`), and the
"empty window" guard — a plain 64-bit `lower > upper` — read every crossing
window as ~2^64 values wide and refused it. That is why `x > 3 && x < 10` folded
and `x > -8 && x < 8` did not: same pass, same shape, one negative constant.

`Interval::width` now counts the span **in the comparison's own domain** —
sign-extended bounds for a signed window, plain unsigned for an unsigned one.
That is the whole subtlety, and getting it half right is a miscompile rather
than a missed fold: the signed window `[-7, 7]` and the unsigned predicate
`x >= 0xFFFF_FFF7u && x <= 10u` store the *same* masked bound pair, yet the
first has 15 values and the second has none. Counting the span around the ring
fabricates a 20-value window that accepts both `0..10` and
`0xFFFF_FFF7..0xFFFF_FFFF` — the phantom window `range_fold_branch.c` A11
reproduces live, at u32 and u64 width, which the SSA corpus caught on this
branch before it landed. A signed interval is contiguous in the ring, so
`emit`'s `(x - L) < width` stays exact; an unsigned inverted pair is empty and
`emit` refuses it. All eight mixed-strictness combinations of
`> -8 / >= -7 / < 8 / <= 7` fold to the same biased compare
(`leal 7(%rdi); cmpl $15; setb`), and the gate's brute-force sweep — which
previously skipped every such window by the old guard — now asserts them.

### 9. Truncated negate — `negcast`

```c
int f(int x) { return -(x != 0); }        /* 7 -> 6 */
```

The C integer promotions carry a 32-bit negation at 64 bits:
`trunc32(neg64(sext64(cmp))`. Negation is a ring operation and the extension's
high bits die in the truncation, so the whole expression is `-(i32)cmp` and
both the extension and the second copy disappear:

```text
before   testl %edi,%edi; setne %sil; movzbl %sil,%esi; movslq %esi,%rdx;
         negq %rdx; movl %edx,%eax
after    testl %edi,%edi; setne %sil; movzbl %sil,%esi; negl %esi;
         movl %esi,%eax                                    (GCC: 3, via sbb)
```

The fold is restricted to a 64-bit source and a 32-bit destination, because
that is the only width pair where it measured as a pure win. The two shapes it
does not touch were measured too, and both were net pessimisations over the
2,791-file sweep:

* a **32-bit source** (`trunc16(neg32(ext32(v)))`, the packed-mask idiom
  `(u16)(0 - (u16)(a < b))`) removes two instructions per site but flipped the
  vectorizer's decision in `packed_mask_shifts.c` to a worse 128-bit form: +60
  instructions across four functions against -1 or -2 at each scalar site;
* a **16-bit destination** leaves a partial-register negate whose consumers
  re-extend it, and register allocation paid for it (`bb_slp_unary_demote.c`
  +3, `sib_index_narrow_sext.c` +1, both spills rather than folds).

Both are pinned as controls in `check_narrow_negate_fold.sh`: their instruction
counts must not move, so widening the fold later has to arrive with a fresh
measurement instead of slipping in. The same gate records the one site where
`zeroneg` costs an instruction (`x & (u16)(0 - x)`: 5 with the subtraction,
6 with the narrow negate, because the 16-bit consumers mask it) rather than
hiding it — see "What is not done".

### 10. Comparison dominance — `fold_compare_dominance`

```c
int f1(int x)       { return (x != 0) & (x > 4); }    /* 9 -> 4 */
int f2(int x)       { return (x > 0)  & (x > 99); }   /* 9 -> 4 */
unsigned f3(unsigned x) { return (x < 10) & (x < 5); } /* 9 -> 4 */
int f4(int x)       { return (x != 0) | (x > 4); }    /* 9 -> 4 */
```

Two comparisons of the same value joined by `&` or `|` are how C spells a range
guard (`if (n && n > 4)`, `p && p->len > 8` once `p` has been proved non-null,
`assert(i < n && i < max)`). If one comparison's value set contains the other's,
the join collapses to one of its own operands: `A & B` is `B` when `B` implies
`A`, `A | B` is `A` under the same implication. Both oracles fold all four
shapes to four instructions; LCCC emitted the second compare, its
materialization, the logic op and the joining move (nine).

```text
before   testl %edi,%edi; setne %sil; movzbl %sil,%esi; cmpl $4,%edi;
         setg %dl; movzbl %dl,%edx; andl %edx,%esi; movl %esi,%eax
after    xorl %eax,%eax; cmpl $4,%edi; setg %al
```

Three properties keep it cheap to trust:

* **The replacement copies an operand of the join verbatim.** No compare is
  rebuilt, no type is re-derived and no boolean carrier is chosen: `(x != 0) &
  (x > 4)` becomes a `Copy` of the `x > 4` value, whatever its width and
  whatever casts sit around it. A wrong answer is therefore impossible unless
  the implication itself is wrong.
* **The implication is decided in the comparison's own ordering, exactly.** A
  compare denotes an interval, a singleton (`==`) or a co-singleton (`!=`) over
  the ordering it was written in; containment is decided over `i128` with
  sentinel infinities, with a sign- or zero-extension of the ring constant. Two
  ordering comparisons are only combined when they agree on the ordering
  (`x < 5` and `x <u 5` are refused); `Eq`/`Ne` participate in either. Sets that
  are empty *in their own ring* (`u32 x < 0`) are simply unmatched — in `i128`
  they look non-empty, so the fold misses and never guesses.
* **Both operands must be comparison results**, so `&`/`|` really are the
  Boolean conjunction/disjunction; a bitwise join of wider values is refused.

The first draft attributed `(x != 0) & (x > 4)` to `x != 0` — it kept the
operand that is implied rather than the one that implies. The instruction
counts fell the same way in both directions (9 → 4), so the matcher tests do not
assert an operand: they evaluate the ORIGINAL pair and the returned `Copy` over
every value of the 8- and 16-bit rings and compare the answers. The sweep is
what the first draft failed.

### 11. Truncated complement — `notcast`

```c
int f(int x, int n) { return x & ~(1 << n); }   /* 9 -> 8 */
```

The C promotions carry a 32-bit complement at 64 bits in exactly the shapes the
negate of §9 appears in: `~(1 << n)` reaches the backend as
`trunc32(not64(sext64(shl 1, n)))`, so the bit-clear pays `cltq; notq` where
`notl` is the whole complement. `Not` is bitwise, so it commutes with truncation
outright — the low bits of `~ext(v)` ARE `~v` — and the fold needs no width pair
restriction and no signedness argument, unlike the negate. What it does need is
a NARROWING outer cast: `ext(~v)` and `~ext(v)` differ in the high bits, so a
widening step cannot be dropped, and the two controls in
`check_narrow_negate_fold.sh` (`~(unsigned long)x`, and the unsigned spelling
that never widened) pin that.

### 12. Single-bit selection — `bit_select`

```c
unsigned set(unsigned x, unsigned n)   { return x | (1u << n); }        /* 6 -> 3 */
unsigned clr(unsigned x, unsigned n)   { return x & ~(1u << n); }       /* 8 -> 3 */
unsigned tog(unsigned x, unsigned n)   { return x ^ (1u << n); }        /* 6 -> 3 */
int      test(unsigned x, unsigned n)  { return (x & (1u << n)) != 0; } /* 7 -> 4 */
```

§11's shape ends in a truncation, and its last paragraph named the remaining gap
as instruction selection. It was: `x | 1u << n` reaches the backend as a
materialized constant, a variable shift pinned to `%cl`, and the logic op, and
no IR operation said "set bit n". `IrBinOp` now has `BitSet`, `BitClear` and
`BitToggle` next to the existing `BitTest`, all four with the same contract —
the index is taken **modulo the operand width**, so an index of W or more (an
undefined C shift that may sit in dead code) still compiles and still agrees
with the constant folder, and they are typed I32/U32/I64/U64 with the wide-int
pair path refusing 64-bit operations on a 32-bit target. `BitToggle` arrived a
round later than the other two: it is the third *modify* spelling, and the one
whose x86 mnemonic (`btc`) the first round left on the table.

`fold_bit_select` creates them, and it only ever replaces the instruction it
matched: the shift (and the complement above it) must be single-use, so DCE
deletes them and nothing needs the pass's producer-repurposing bookkeeping. All
four shapes are accepted in both operand orders, the complement may be spelled
`Not` or `Xor -1`, and the index is read *through* integer casts — `index mod W`
survives any of them (a narrowing cast drops bits that are multiples of 2^8, a
sign-extending one adds 2^(8k-1), and every W here divides those), which is what
removes the count's widened copy (`movslq %esi, %rdx`) from the 64-bit forms.

The toggle has one shape the other three do not: its own inverse. `x ^ m ^ m` is
`x`, and the earlier XOR of that pair has usually been folded to a `BitToggle`
before the outer one is reached, so the boolean pass that cancels `a ^ a` would
see two *different* operations. Folding both XORs is arithmetically right and
still a pessimisation — the shape measured 2 instructions before the fold and 5
after — so the matcher folds `BitToggle(BitToggle(x, n), n)` to a **copy of `x`**
and lets DCE finish it: 2 before, 2 after, pinned by the gate. The two masks have
to be the same `n` for that: `x ^ (1u << n) ^ (1u << (n + 1))` is not an identity
and stays two toggles.

The equality direction, `(x & 1 << n) == 0`, is deliberately *not* folded:
`BitTest` is a 0/1 value, so the negated form needs a second instruction on top
of it and the compare would survive anyway; the inequality direction folds
because `BitTest`'s 0/1 result *is* the answer. That is the one row of this
section's probe corpus that stays at its old count, and the gate pins it.

Backend lowerings, all of them measured in this section's probe corpus:

| Target | `BitSet` | `BitClear` | `BitToggle` | Note |
| --- | --- | --- | --- | --- |
| x86-64, i686 | `bts` | `btr` | `btc` | one instruction in place of the base; the register-direct form refuses the shapes where staging the base would destroy the index, and the accumulator form covers the rest (8-bit has no `btsb`/`btcb`, so it reduces the index and uses the 64-bit form) |
| AArch64 | `mov w3, #1` + `lsl` + `orr` | … + `bic` | … + `eor` | three instructions, the same count the shift/OR spelling costs, which is why the toggle's AArch64 counts do not move: the win there is the eliminated shift, not the mnemonic |
| RISC-V | `andi` (index mod W) + `li` + `sll` + `or` | … + `xori` + `and` | … + `xor` | no `bts`/`btr`/`btc` (Zbs), so the portable sequence with the index reduced explicitly |

### 13. Predicate materialization — `predicate`

```c
int f1(int a, int b) { return a != b ? 1 : 0; }   /* 5 -> 4 */
int f2(int a, int b) { return a != b ? 0 : 1; }   /* 5 -> 4 */
unsigned f3(int c)   { return c ? 1u : 0u; }      /* 5 -> 4 */
int f4(int a, int b) { return (a != 0) | (b != 0); }  /* 9 -> 4 */
int f5(int a, int b) { return (a == 0) & (b == 0); }  /* 9 -> 4 */
```

C spells a boolean result two ways, and they are the same program: `return a != b;`
lowers to the comparison itself, which every backend emits as one `setcc` off the
flags the compare already set, while `return a != b ? 1 : 0;` lowers to a `Select`
over the two constants. A `Select` needs its arms in registers, so x86 emitted
`mov $1,%ecx; mov $0,%eax; cmovne` where the comparison alone is
`xor %eax,%eax; setne %al`. Both oracles canonicalize the two spellings to the
same IR (gcc and clang both spend 4 instructions on every row above, before and
after), and LCCC spent 5 -- one instruction per boolean, forever, purely from the
spelling.

`fold_predicate_select` rewrites the select to the comparison it is hiding, and it
never needs a new value:

* `select(c, 1, 0)` where `c` *is* a comparison of the select's type becomes a
  **copy** of it -- the select only copied the boolean through two constants.
  Through a wider carrier (`(int)t` for a `_Bool`-shaped `t`, the shape
  `int_ptr_provenance_alias` stores) it becomes the **cast** that restates the
  carrier: the value is already a boolean, so only its type was ever in question.
* `select(c, 0, 1)` is `!c`. When the comparison behind `c` has this select as its
  only reader the fold answers with that comparison **inverted**, so the negated
  case costs the same as the plain one (no second compare); when it does not, and
  `c` is already a boolean, the select is left alone -- a zero test on top of a
  `setcc` pays for the materialization twice (`setne %dil; movzbl %dil,%edi;
  xorl %eax,%eax; testl %edi,%edi; setne %al`, measured, 5 where the select was 4).
* Any other integer condition gets the zero test it was hiding: `select(c, 1, 0)`
  is `(c != 0)` and `select(c, 0, 1)` is `(c == 0)`, so `c` needs only to be as
  wide as the result. That is the `c ? 1u : 0u` row, where the condition is a
  plain `int` and no comparison exists.

The arms are read **in the select's ring**, because the frontend emits the two
constants at a wider `IrConst` type than the select (`Const(I64(1))` on a `U32`
select, measured) -- refusing that mismatch would refuse every `? 1u : 0u`.
Everything else is refused: arms that are equal (`select(c,1,1)` is `simplify`'s
constant fold, not a comparison), arms outside `{0,1}` (`c ? 3 : 2` has no
comparison form), float and vector results (no `setcc`), and a condition narrower
than the result (it would have to be widened first, which is not free and needs a
value of its own).

`fold_predicate_merge` covers the mask algebra of the same family: a disjunction is
zero exactly when both halves are, so `(a != 0) | (b != 0)` is `(a | b) != 0` and
its De Morgan dual `(a == 0) & (b == 0)` is `(a | b) == 0`. Both replace two
`setcc` selectors and a logic op with one disjunction and one compare (9 -> 4), and
the chain form folds again (`(a != 0) | (b != 0) | (c != 0)` is 13 -> 5). The two
**mixed** forms are refused, and one of them is the reason this rewrite needs a
proof rather than a pattern: `(a != 0) & (b != 0)` is **not** `(a & b) != 0` --
`a = 1, b = 2` shares no set bit but is nonzero twice -- and `(a == 0) | (b == 0)`
is about two separate zeros, which no conjunction expresses. The matcher accepts
only the two laws above, requires both comparisons to have exactly one reader (so
the splice removes two instructions instead of adding one), and requires the
comparisons' carrier to match the join's.

The merge needs one value of its own for the disjunction, and the `bit_idioms` scan
forbids inserting values under coordinates it still has to visit, so the pair is
queued as an `Expansion` and spliced in after the scan (`queue_predicate_merge`),
with `defs`/`use_counts` updated immediately so later matchers see the post-rewrite
truth.

Two pipeline facts were learned by measuring, and both are pinned by the gate:

* **The fold runs only in the post-if-conversion invocation.** The select
  `c ? 1 : 0` is a shape the earlier passes consume: `int t = (x == 4); if (x == 4)
  r += 1; if (x == 4) r += 2;` folds the two `+=` into ONE select with the arm
  constants `3`/`0` (5 instructions), and converting `t` to a comparison before
  that pass has had its turn leaves `t + 2` arithmetic on the side (6 instructions,
  +3 for the function, measured on `signext_move_cross_block.c`).
* **A stored comparison is 0/1; a stored lane mask is 0/-1.** With the select gone,
  `d[i] = lo <= c && c <= hi ? 1 : 0` becomes a comparison feeding the map
  vectorizer, which stores the packed compare -- the raw mask. The loop
  `k_s_classify` in `vec_signed_range_fusion.c` then wrote `0xFFFFFFFF` where the C
  program writes `1`, and it *passed* the corpus sweep (which compares counts, not
  answers) at `-O2`: the sweep only noticed the file got longer. The vectorizer now
  materializes `& 1` for any mask-shaped root value tree, and
  `tests/regression/predicate_materialize_mask_store.c` reproduces the miscompile
  at `-O2` (verified: it fails without the normalization and passes with it). This
  is a pre-existing vectorizer bug that no earlier test reached, because the shape
  needed the select to be gone to parse; the fix is the reason the fold's
  `vec_signed_range_fusion` rows cost +70 static instructions (a 4-lane SIMD body
  and its prologue) and run ~3.3x fewer dynamic instructions.

### 14. Three-way indicator comparisons — `booldiff`

```c
int le(int a, int b) { int t = (a > b) - (a < b); return t <= 0; }  /* 9 -> 4 */
int lt(int a, int b) { int t = (a > b) - (a < b); return t < 0; }   /* 9 -> 4 */
long w(int a, int b) { long t = (a > b) - (a < b); return t <= 0; } /* 10 -> 5 */
int eq(int a, int b) { int t = (a >= b) - (a > b); return t > 0; }  /* 9 -> 4 */
```

§13's fold leaves a comparison where a select used to be, and the next shape in
every inlined comparator is the sign value built out of two of those
comparisons. `(a > b) - (a < b)` is the sign of `a - b`, so *any* `cmp` of it
against zero is a `cmp` of `a` and `b`: the two `setcc`s, the two `movzbl`s, the
subtraction and the second comparison are all one instruction's worth of
question. Clang folds this (4 instructions); GCC 16.2 does not (10), so the
fold ends one instruction behind the best oracle only because of the `xor
%eax,%eax` that materializes the answer.

`fold_cmp_of_boolean_indicators` accepts both spellings, because which one
arrives depends on whether the rest of the pass has already folded the
subtraction away: `indicator <op> indicator` directly, and `diff <op> 0` where
`diff` is their subtraction.

#### The design: enumerate the trichotomy, do not tabulate it

Both indicators are predicates over the same operand pair and the same ordering
class, so the pair `(a, b)` can only be in one of three states -- `a < b`,
`a == b`, `a > b` -- and within one class exactly one holds. A predicate over
that class is therefore exactly a three-row truth table
(`indicator_regions`), the difference `d = first - second` is `-1`, `0` or `1`
per row, and the question -- `d <op> 0`, or `first <op> second` -- evaluates to
one row set of booleans. There are exactly eight such row sets, and every one of
them is one comparison of the operands or a constant:

| rows (`<`, `==`, `>`) | answer | | rows | answer |
| --- | --- | --- | --- | --- |
| `000` | constant `0` | | `100` | `a < b` |
| `111` | constant `1` | | `110` | `a <= b` |
| `010` | `a == b` | | `001` | `a > b` |
| `101` | `a != b` | | `011` | `a >= b` |

`trichotomy_answer` *is* that table, so the mapping is total and cannot mislabel
an answer. The first version of this fold hand-tabulated the same information
instead, and it was wrong: it mirrored the predicate for the reversed operand
order *before* applying the unsigned-collapse rules, so `(a < b) - (a > b) >u 0`
was answered "never true" (`-1` is `UINT_MAX`, so it is true exactly when
`a > b`). Enumerating three rows removes the class of bug, not just the
instance: there is no order of operations to get wrong, and the unsigned
question is evaluated on the value it is about (`-1` as the all-ones pattern)
rather than derived from the signed one.

The enumeration also makes two shapes free that a hand table would have to be
extended for:

* **nested pairs** -- `(a >= b) - (a > b)` is the *equality* indicator, not a
  sign, so `> 0` is `a == b` (9 -> 4 on x86-64, matching both oracles);
* **any predicate pair in the same class** -- `(a == b) - (a < b) <= 0` is
  `a != b`, and the same predicate twice (`(a > b) - (a > b) <= 0`) is a
  constant.

What the enumeration cannot fix is where the *values* come from, and that is the
second half of the design.

#### The casts: which extension is it?

The difference reaches the comparison through whatever casts the C source asked
for, and peeling them is only sound while the signed reading of the
`{-1, 0, 1}` pattern survives. A same-width cast keeps the bits and a truncation
keeps the low bits (so `-1` becomes the all-ones pattern of the narrower type),
but a widening cast is transparent **only when it sign-extends**. The case that
proves it:

```c
int f(int a, int b) { unsigned char d = (a > b) - (a < b); return (int)d < 0; }
```

`d` holds `255` where the difference is negative, and `(int)d` reads `255`, not
`-1` -- so the answer is `0` for every input. A peel that ignores *which*
extension it is folds this to `a < b` and returns `1` whenever `a < b`. That
miscompile was in this round's first implementation and was caught by a
differential probe against GCC 16.2 and Clang 23.1.4 (both returned `0`):

| build | checksum of the probe |
| --- | --- |
| LCCC with the first `booldiff` implementation | 1001456958 |
| LCCC with `CCC_SIMPLIFY_SKIP=booldiff` | 2984546946 |
| GCC 16.2 | 2984546946 |
| Clang 23.1.4 | 2984546946 |

`peel_sign_preserving_casts` now refuses to cross a zero-extension, and
`sign_preserving_peel_stops_at_a_zero_extension` pins all three cases
(truncation, sign-extension, zero-extension). The shape is in the valence test
as `zext_uchar_{lt0,gt0,ule0}`, and re-introducing the unconditional peel makes
that test report `VALIDATION FAILED (30450)` with 20,300 of the failures in the
`zext`/`trunc_uchar` rows.

#### What is refused, and why

* **Mixed ordering classes** -- `(a >s b) - (a <u b)` is not a sign: with
  `a = -1, b = 1` both indicators are false, so the difference is not the sign of
  anything. Refused, and pinned by both the gate and the valence test.
* **Different operand pairs** -- `(a > b) - (c < d)` relates nothing.
* **Floating operands** -- with a NaN both comparisons are false, so the
  difference is `0` and every question about it answers from `0`; no trichotomy
  of the operands can express that. Refused, and pinned with a NaN in the
  valence test.
* **A second reader of the difference** is *not* a refusal any more: the folded
  comparison is never longer than the one it replaces (one `cmp` for one `cmp`),
  so folding one of several readers is a free win and the rest of the chain dies
  with the last reader. The gate asserts the multi-reader shape never gets
  longer rather than that it never moves.

#### The proof

The proof that this fold is right is not the four-instruction count:

* `tests/regression/three_way_boolean_compare.c` checks every predicate over
  every width and signedness against a branch-written reference, on the extrema
  (`INT_MIN`, `INT_MAX`, `ULLONG_MAX`), the values around zero, 40,000 seeded
  pairs and a full ±128 × ±128 sweep -- 231,000 comparisons, plus the eight
  refusal shapes above, NaN included. The reference value is forced through a
  `volatile` before it is questioned, so the *driver* computes the expectation
  and the file cannot agree with its own bug. It passes under LCCC, GCC 16.2 and
  Clang 23.1.4.
* `boolean_indicator_folds_agree_with_the_trichotomy_for_every_predicate_pair`
  is exhaustive where the C file is sampled: all 10 × 10 indicator predicate
  pairs × 10 outer predicates × both operand orders × both spellings = 1,000
  combinations, each checked against an oracle that evaluates the *original* C
  question with `IrCmpOp::eval_i64` on seven value pairs -- including
  `(-1, 1)` and `(1, -1)`, where the signed and unsigned classes disagree. It
  also asserts completeness: a same-class pair must fold, a mixed-class pair
  must not.
* Mutating the `<=` mapping to `>=` makes the C file report
  `VALIDATION FAILED (231000)`; mutating the cast peel makes it report
  `VALIDATION FAILED (30450)`.

#### Measurements

`g = (a > b)`, `l = (a < b)`, so `(g, l)` is `(0, 1)` when `a < b`, `(0, 0)` when
`a == b` and `(1, 0)` when `a > b`, and the raw trichotomy the fold enumerates
reads:

| question | `a < b` | `a == b` | `a > b` | answer |
| --- | --- | --- | --- | --- |
| `g == l` / `g != l` | `0` / `1` | `1` / `0` | `0` / `1` | `a == b` / `a != b` |
| `g < l` | `1` | `0` | `0` | `a < b` |
| `g <= l` | `1` | `1` | `0` | `a >= b` |
| `g > l` | `0` | `0` | `1` | `a > b` |
| `g >= l` | `0` | `1` | `1` | `a <= b` |
| `s = g - l`, `s <= 0` / `s < 0` | `1` / `1` | `1` / `0` | `0` / `0` | `a >= b` / `a < b` |
| `s <=u 0` | `0` | `1` | `0` | `a == b` |
| `s >u 0` | `1` | `0` | `1` | `a != b` |
| `s <u 0` / `s >=u 0` | `0` / `1` | `0` / `1` | `0` / `1` | constant `0` / `1` |

Two entries are worth stating because both are easy to get wrong and the gate
pins them: `g <= l` is `a >= b`, not `a < b` (the indicators being equal is
`a == b`, which satisfies `<=`), and the unsigned rows are not the signed ones
with a different flag -- `-1` is the all-ones value, so `s <u 0` is never true,
`s >=u 0` always is, and the other two collapse onto equality.

Fold off -> on, same binary, `-O2`, on the four targets:

| probe | x86-64 | i686 | AArch64 | RISC-V |
| --- | --- | --- | --- | --- |
| `int t = (a > b) - (a < b); return t <= 0` | 9 -> **4** | 19 -> **9** | 16 -> **10** | 17 -> **9** |
| `... return t < 0` | 9 -> **4** | 19 -> **9** | 16 -> **10** | 17 -> **8** |
| `long t = (a > b) - (a < b); return t <= 0` | 10 -> **5** | 19 -> **9** | 19 -> **13** | 19 -> **11** |
| `int t = (a >= b) - (a > b); return t > 0` (nested) | 9 -> **4** | 19 -> **9** | 16 -> **10** | 17 -> **9** |

On x86-64 the four-instruction answer is `xorl; cmpl; setle; ret` -- equal to
Clang 23.1.4 and six ahead of GCC 16.2. The `xorl` is the materialized boolean
of §13, not a leftover of this fold; the `three_way_val` row keeps one
`movzbl`/`movslq` pair because the result is returned in a 64-bit register. No
target gets longer on any probe, which is the invariant the cross-target gate
section and the sweeps check.

### 15. A zero-extension compared against zero — `simplify_cmp`

```c
int zx_lt0(unsigned char c) { return (int)c < 0; }   /* 4 -> 2, gcc 2, clang 2 */
int zx_le0(unsigned char c) { return (int)c <= 0; }  /* 4 -> 4, but `sete` */
```

A zero-extension is non-negative, so it answers the *signed* comparisons
against zero on its own: `(int)(unsigned char)c` is in `[0, 255]`, so `< 0` is
false, `>= 0` is true, and `<= 0`/`> 0` are `c == 0` and `c != 0` at the narrow
width (the extension is injective, so `zext(x) == 0` iff `x == 0`).
`simplify_cmp` already folded the same four questions for an
unsigned-*typed* operand (`unsigned u; return u < 0;` was two instructions);
it did not look through the extension, so the same question asked about a byte
cost four. Both oracles fold it.

This one is a three-line rule (a widening cast whose source is unsigned), and it
is what the `booldiff` probe below measures when the difference is carried in an
`unsigned char`: the whole indicator chain becomes dead once the comparison is a
constant, so the shape goes from ten instructions to two.

`CCC_SIMPLIFY_SKIP=cmp` attributes it, and the gate asserts both counts
(`zx_lt0` 2 with the rule, 4 without; `zx_le0` 4 either way, because `Eq 0` and
`Ule 0` against a byte both select `testb` plus one `setcc` -- only the
predicate moves). The *values* are covered by `three_way_boolean_compare.c`'s
`zext_uchar_*` shapes, which is also the shape that caught the cast-peel
miscompile in §14.

### 16. The operand's interval, not one comparison of it — `cmprange`

```c
int le_max(int x) { return (unsigned char)x <= 255; }   /* 4 -> 1, gcc 1, clang 1 */
int gt_max(int x) { return (unsigned char)x > 255; }    /* 4 -> 1, gcc 1, clang 1 */
int schar_lt(int x) { return (signed char)x < 128; }    /* 4 -> 1, gcc 1, clang 1 */
int imax(int x)     { return x > INT_MAX; }            /* 3 -> 1, gcc 1, clang 1 */
```

§15 answered four questions about a zero-extension because they were asked
against *zero*. The same argument answers every other constant: the operand of a
comparison can only hold an interval, and when the interval decides the question
the answer is a constant. The interval comes from one of two places:

* a widening cast's source type -- a zero-extension is in `[0, 2^n - 1]`, a
  sign-extension in `[-2^(n-1), 2^(n-1) - 1]`;
* the compare width's own domain -- `[0, 2^w - 1]` read unsigned,
  `[-2^(w-1), 2^(w-1) - 1]` read signed. The predicate says which reading the
  width's bits get; `Eq`/`Ne` read a number the bits alone do not determine, so
  without a cast they get no interval at all.

The four orderings are monotone in that operand, so the interval's endpoints
settle them: when both ends answer the same, every value between them answers
the same. `Eq`/`Ne` are not monotone and are decided by membership instead --
a constant outside the interval can never be equal, one inside can. That is one
rule for all ten predicates, and the interval carries its reading so the rule
never has to guess: the classical unsigned-bias fold
(`x - lo >u hi - lo`) is the same reasoning done by hand, and done by hand it
once wrapped a span and miscompiled (§14's cast peel).

Two things this rule has to get right, both of which the unit test now pins:

* **The constant may be wider than the compare.** A constant keeps its own type
  in the IR, so `x >=s 4294967295` on a 32-bit operand asks about the pattern
  `0xffffffff`, which is `-1` *signed*; a rule that read the 4294967295 answers
  "false for every x" and miscompiles. The first version of this fold did
  exactly that, and the interval test caught it before the fold was ever pushed
  (`c_signed` is now the low `ty` bits sign-extended, `c_unsigned` the same bits
  zero-extended).
* **It has to run before narrowing.** `Cmp(op, Cast(x, T->W), C, W)` narrows to
  the narrow width when every reader narrows (§`narrow_cast_cmp`), and a
  narrowed full-domain compare is a compare no later rule can fold on its own:
  `(unsigned char)x <= 255` became `cmpb $255, %dil; setbe`. That shape also
  explains why the fold is not a micro-optimization of an existing one: before
  it, `(unsigned char)x >= 0 && (unsigned char)x <= 255` folded as a *pair* --
  `range_fold_branch`'s "narrowed full-domain" case -- and folding one half to a
  constant (which §15 does) left the other half unfolded. The pair was never the
  reason; the interval is.

`CCC_SIMPLIFY_SKIP=cmprange` attributes it. The corpus sweep over the same 3,128
files as §13's (`evidence/2026-11-02-compare-intervals/sweep-cmprange.json`)
is 13 files shorter, **0 longer**, 2,320 unchanged with the rule on, net −545
bytes: `range_fold_branch.c` (1093 -> 1011) and `three_way_boolean_compare.c`
(2162 -> 2092) carry most of it, plus `ivw_wrapv_range.c`,
`range_fold_edges.c`, `vec_range_mask_fusion{,_sse2}.c` and
`vec_u16_saturating_sub.c`. No file grows, which is what a fold that replaces a
compare with a constant should look like. The one file the sweep times out on,
`tests/corpus/clang-c/Sema/many-logical-ops.c` (2,016 lines, 2,000 logical
operators), is a pre-existing compile-time outlier, not a regression: 81.9 s
with the rule and 80.7 s with `CCC_SIMPLIFY_SKIP=cmprange`, i.e. 1.2 s of 81.

### 17. The unsigned reading of a sign extension is two halves — `cmprange`

§16's one refusal was `keep_schar_ult`:

```c
int f(int x) { return (unsigned)(signed char)x < 300; }
```

The unsigned reading of `[-128, 127]` is `[0, 127] u [0xffffff80, 0xffffffff]`,
which is not an interval, so the interval rule said nothing and LCCC kept
`movsbl; xorl; cmpl $300; setb` (5 instructions) while GCC 16.2 emitted
`movsbl; notl; shrl $31` (4) and Clang 23.1.4 the same.

A constant *between the halves* makes the question the sign bit.  Write
`U = 2^width`, `lo' = 2^(w-1)`; the negative half is `[U - lo', U - 1]`.  Each
half is monotone under a comparison ordering, so its extreme settles it, and
"both halves settled, in opposite directions" is a sign test:

| predicate | non-negative half `[0, hi]` | negative half `[U-lo', U-1]` | rewritten to |
| --- | --- | --- | --- |
| `<u C` | all true when `hi < C` | all false when `C <= U-lo'` | `v >=s 0` |
| `<=u C` | all true when `hi <= C` | all false when `C < U-lo'` | `v >=s 0` |
| `>=u C` | all false when `hi < C` | all true when `C <= U-lo'` | `v <s 0` |
| `>u C` | all false when `hi <= C` | all true when `C < U-lo'` | `v <s 0` |

The strictness differs by predicate, and that is not decoration: with `<=u C`
reading the negative half's first member as still "settled false" at
`C == U - lo'`, `(unsigned)(signed char)-128 <= 0xffffff80` answers false where
C says true -- a miscompile at exactly one value per source width.  The
whole-domain unit test (`cross_domain_sign_tests_agree_with_the_whole_domain`,
every value of the 8- and 16-bit domains, a prime stride over the 32-bit one,
both readings of every constant) caught it; the C battery did not, because its
boundary probe used `<= 300` rather than the boundary itself, and now uses both.

The rewrite pays twice.  It is a sign test, so `narrow_cast_cmp` takes it to the
source's own width once the extension's only reader is this compare -- the
`casts_dying_under_narrowing` census had to learn that a cross-domain reader is
a narrowing reader, or the extension stayed live and the compare stayed wide.
And the sign test is what the backends select best: `testb`/`setns` on a byte.

| probe (`-O2`) | LCCC before | LCCC now | GCC 16.2 | Clang 23.1.4 | AArch64 | RISC-V |
| --- | --- | --- | --- | --- | --- | --- |
| `(unsigned)(signed char)x < 300` | 5 | **4** | 4 | 4 | 12 -> **12** | 16 -> **16** |
| `(unsigned)(signed char)x >= 300` | 5 | **3** | 3 | 3 | 12 -> **12** | 16 -> **15** |
| `(unsigned)(short)x >= 70000` | 5 | **3** | 3 | 3 | 15 -> **13** | 17 -> **15** |
| `(unsigned long long)(int)x >= 2^64-2^31` | 5 | **3** | 3 | 3 | 14 -> **12** | 11 -> **9** |

AArch64 kept its instruction count on the byte shapes only after the narrow
compare learned to take its constant as an immediate (`cmp w1, #imm` / `cmn w1,
#imm` instead of materializing the constant through `x0` and extending it
again): the same rule had made a byte compare two instructions *longer* there,
which the per-backend length check in `check_cross_domain_sext_cmp.sh` is there
to catch.  That immediate path is a win for every narrow compare against a
constant, not only for this rewrite.

What this does *not* do: a constant inside the non-negative half (`<u 5` on a
byte, `<u 300` on a short) still needs the compare.  The oracles narrow it to a
byte compare (`cmpb $4, %dil; setb`) by reading the low bits unsigned, which
LCCC's IR cannot express without a zero-extending reinterpretation of a signed
narrow value -- an unsigned compare of a signed-typed value is exactly what the
backends' "extend per declared type" rule forbids.  So that case stays 5 vs
GCC's 4, refused for the same reason `keep_schar_ult` refused before: a proof,
not a guess.

### 18. Parity is a flag, not a count — `simplify` + four backends

`__builtin_parity` was lowered as `popcount(x) & 1`: 18 instructions on x86-64
without `-mpopcnt`, and on RISC-V it pulled in the *looping* 64-bit count, so a
parity question became a jump-and-multiply dance (29 instructions).  All three
oracles answer it in 7 or 8, because parity is the population count modulo two
and every ISA in scope can compute *that* far more cheaply than the count:

| ISA | cheapest form | cost |
| --- | --- | --- |
| x86-64 / i686 | `shr; xor` fold down to 8 bits, then `xorb %ah, %al` + `setnp` + `movzbl` | 6 |
| AArch64 | `eor w, w, w, lsr` fold to bit 0, then `and #1` (one instruction per fold) | 6 / 7 (64-bit) |
| RISC-V | `srli; xor` fold to a nibble, then the 0x6996 table indexed by it | 10 |

The x86 line leans on x86's own answer to the question: `xorb %ah, %al` sets PF
from the parity of the low byte, which is what `setnp` (PF clear = odd) reads.
AArch64 has a shifted operand in `eor`, so a 32-bit fold costs a single
instruction (6) where RISC-V's fold costs two (`srli` + `xor`) — which is
exactly why the table wins on RISC-V (10 against the fold-to-bit form's 11)
while AArch64 prefers folding all the way to bit 0 (6 against the table's 7).
Clang picks the fold form on both, which costs it one instruction on RISC-V.

Three pieces:

1. **`IrUnaryOp::Parity`** is a first-class unary op, not a pattern.  It is what
   the frontend lowers `__builtin_parity{,l}` to, and it constant-folds
   exhaustively: every 8- and 16-bit value at both signednesses (the same width
   loops the other narrow unary ops use, so a width-dependent answer cannot slip
   through), plus explicit 32- and 64-bit edges, including the ones that
   distinguish widths (`0x8000_0000` is odd as a `U32` and odd only in its high
   half as a `U64`, and all-ones is even at every width).
2. **`popcount(x) & 1` is parity** (`fold_popcount_mask_to_parity`).  The rule
   is exact on purpose: the count must be the same width as the `and` (no cast
   between them), the mask must be exactly `1`, and the operation must be
   `And`.  Anything else is a different question — `popcount(x) & 3`, or
   `popcountll(x) & 1` where the frontend narrows the mask to 32 bits while the
   operand stays 64, a shape the unary op's single type field cannot express.
   That last case stays unfolded and is the remaining gap: `cnt1_64` is still
   22 on x86-64 where `par64` is 11.  The alternative design — carrying a
   separate source width on `UnaryDef` — was rejected: every `UnaryDef` reader
   would have to learn a field that exists for one pattern.
3. **RISC-V's `Popcount` became branch-free.**  It was a loop over the operand
   (bit test, `jal` back, 64-bit multiply at the end).  It is now the SWAR
   sequence the other backends already had — `lsr;and;sub`, `and;lsr;and;add`,
   `add;lsr;and`, `lui;addi;mul` — with the final multiply's shift taken as a
   *variable* shift, because RISC-V has no `srliwi`: the amount comes from
   `resolved_fast_popcount` (56 for a 64-bit operand, 24 for a 32-bit one), so a
   `Popcount` at `U32` cannot answer in the 64-bit frame's top byte.

Measured, `-O2`, total instruction lines of the function including `ret`:

| probe | before | **now** | GCC 16.2 | Clang 23.1.4 |
| --- | --- | --- | --- | --- |
| `__builtin_parity(u32)` x86-64 | 18 | **8** | 7 | 7 |
| `__builtin_parityll(u64)` x86-64 | 22 | **11** | 10 | 10 |
| `__builtin_parity(u32)` i686 | 23 | **13** | 14 | 14 |
| `__builtin_parityll(u64)` i686 | 27 | **16** | 17 | 17 |
| `__builtin_parity(u32)` AArch64 | 15 | **13** | 14 | 8 |
| `__builtin_parityll(u64)` AArch64 | 15 | **13** | 15 | 10 |
| `__builtin_parity(u32)` RISC-V | 29 | **17** | 15 | 14 |
| `__builtin_parityll(u64)` RISC-V | 29 | **17** | 16 | 14 |

(The "before" column is `-O2` with `CCC_SIMPLIFY_SKIP=parity`, which turns the
`&1` function back into a count plus `andl $1`; the oracles are the same probe
under the same flag-free `-O2`.)

The narrow forms are cheaper still, because neither needs the mask the count
does: `testb %al, %al` reads PF off a byte directly (a byte has nothing to
fold), and `xorb %ah, %al` touches only bits 8-15, which a load's sign
extension cannot reach.  They are only reachable when the IR carries a count at
a narrow type, though -- `__builtin_parity(uchar)` promotes its argument, so the
shape that actually arrives is the 32-bit one over a zero-extended byte (8
instructions where GCC, which tracks known-zero bits, spends 4).  Closing that
needs a known-bits fact in the IR or a second width on `UnaryDef`; the `Parity`
op fixes the *question*, not the promotion.

The residual instruction on x86-64 is the argument copy the backend makes for
a return value (`movl %edi, %eax`; the oracles fold the first shift into the
copy).  AArch64's lead for Clang is its absent frame: LCCC emits `stp x29, x30`
/ `mov x29, sp` / `str x19` / `mov x19, x0` / `mov x0, x19` / `ldr` / `ldp`
around a 6-instruction body while Clang emits the body and `ret`.  RISC-V's is
the same argument copy plus the `slli/srli` zero-extension pair an incoming
`u32` argument gets.  The algorithm itself is 6 instructions (8/16/32-bit) and
6/7/10 (64-bit) — at or below every oracle on every backend.

Verification.  `check_parity_and_popcount.sh` pins the emission on all four
ISAs: the `setnp` shape, the absence of `imul` and of any branch on x86-64,
`popcntl` under `-mpopcnt`, the `#0x6996` table on AArch64-without-SIMD and
RISC-V, `cnt` on AArch64's SIMD path, RISC-V's count being straight-line with
no `jal`/`call` and its `0x55555555` mask present, the attribution
(`CCC_SIMPLIFY_SKIP=parity` brings the count back in the `&1` function and
leaves `__builtin_parity` folded), the instruction counts above, and value
agreement with an independent model at `-O0`/`-O1`/`-O2`/`-O3`/`-Os`, paired
with GCC 16.2 at `-O2`.  The value oracle
(`tests/regression/parity_and_popcount.c`) walks every `u8` and `u16` (65536
values), 4096 arithmetic `u32`/`u64` operands, the edges and every single-bit
operand at both widths, and hashes its findings: `failures=0
hash=09dc4aea9979cf33`, identical under LCCC, GCC 16.2 and Clang 23.1.4.  The
emitted sequences were independently cross-checked against bit-exact C models
of the flag fold and of the table lookup
([evidence](../../engineering/evidence/2026-11-02-parity-and-popcount/)), 0
mismatches over the same domain, because LCCC's static cross-target binaries do
not run under qemu-user in this sandbox; `clang --target=aarch64`/`riscv64`
assembles every dump, which catches register-field and immediate mistakes.

What this does *not* do: `__builtin_popcountll(x) & 1` still unfolds (width
mismatch above), and a promoted narrow argument pays for the promotion (above).
The scratch pair the fold brackets its staging register with is elided on both
x86 backends by the scratch-save peephole -- but only when the liveness proof
holds: `-mregparm=3` can keep an argument live in `%ecx`, and then the pair is
real work, which is why it is emitted rather than assumed away.

### 19. The zero-guarded count is a sentinel, not a diamond — `x86`/`i686` `clz`

`Clz` in this IR is defined at zero (`clz(0) == width`, which is also what the
constant folder answers), so the baseline x86 lowering -- no `LZCNT` -- used a
diamond: `test; jnz; mov $32; jmp; .Lclz_nz: bsr; xor $31`.  On the common path
that is `test; jnz` in place of nothing, and on the zero path a taken `jmp`;
statically it is six instructions and two branches for a three-instruction
answer, and every one of those labels is a branch target the front end pays for
in the instruction cache.

`bsr` leaves its destination untouched when its source is zero -- the same
architectural guarantee this backend already leans on for `bsf` in
`emit_ctz32_rax_baseline` ("32-bit `bsf` zero fixup" in *What is not done*
below), and exactly what Clang emits for a `clz` that has to answer 32 at zero:

```asm
        movl    $63, %eax       # 63 ^ 31 == 32: the zero answer, preloaded
        bsrl    %edi, %eax      # untouched when %edi is 0
        xorl    $31, %eax       # 31 - bsr(x), or 32
```

So the result register is preloaded with `63` and the zero case falls out of the
same `xor`, with no branch and no second copy of the answer.  The operand has to
be staged when the source and the result are the same register (`%eax` here, as
in every accumulator path), which is what the `%rcx` bracketing pair is for --
the dead-scratch peephole removes it whenever no live value holds that register,
so the emitted body is four instructions, none of them a branch.  The 64-bit
form is the same sentinel one width up (`127 ^ 63 == 64`), and i686's
`emit_clz32_baseline` takes the sentinel too, including the source-equals-
destination staging and a direct `bsr %src, %dst` when they differ.

| (`-O2`, x86-64) | before | **now** | GCC 16.2 | Clang 23.1.4 |
| --- | --- | --- | --- | --- |
| defined-zero `clz32`: instructions (no `ret`) | 6 | **4** (3 when the operand is already staged) | 5 | 3 |
| defined-zero `clz32`: branches | 2 | **0** | 1 | 0 |
| `1u << (32 - __builtin_clz(x-1))` | 12 | **9** | 6 | 7 |

The comparison is the guarded question in all four columns: GCC's five are
`mov $32; test; je; bsr; xor` -- the diamond, kept because `__builtin_clz(0)` is
undefined for it and the guard is the *source's* -- and Clang's three are this
sentinel.  LCCC now emits Clang's three, plus the one staging copy when the
operand is not already in a second register.  The remaining `next_pow2` gap is
not the count: it is `1 << (32 - clz(v))` against `1 << (bsr(v) + 1)`, a
shift-amount rewrite the IR does not have, plus the `$1` materialization.

Verified: every value of the 32-bit domain (16 M multiplicative strides) and 2 M
`u64` strides, both with and without the complementary operand, plus the edges
and every single-bit operand, against a longhand reference at `-O0`/`-O1`/`-O2`/
`-O3`/`-Os` (`clz failures=0`); the in-tree `clz_zero_guard.c`,
`guarded_clz_ctz_ternary.c`, `clz_safe_guards.c` differentials pass, and
`check_clz_ctz_target_isa.sh`, `check_clz_zero_guard_fold.sh`,
`check_ptr_iv_collapse_codegen.sh` and `check_vectorize_isa_gate.sh` still pin
the shapes (including that the defined-zero diamond must *not* reappear on paths
where the guard has been folded away).

### 20. A count's width is the width of what it counts — `count_width`

§18 made parity a first-class operation, and §19 made the zero-guarded count a
sentinel, but both left the *width* of a count as the frontend had spelled it.
Two shapes showed that this is not always the width the count should run at, and
neither is expressible in the per-instruction simplifier for the same reason:
`UnaryOp` carries a single `ty`, which is both the width of the operand and the
width of the result, so a count that should *read* eight bits and *produce*
thirty-two has nowhere to say so, and the simplifier cannot allocate the second
value such a rewrite needs.

**Shape 1, the cross-width mask.** `__builtin_popcountll(x) & 1` reaches the
optimiser as a 64-bit `Popcount` masked by an `and` whose right operand is the
C `int` literal 1 — narrowed by the frontend to 32 bits, legitimately, since a
mask below 2^32 only reads the low half.  So the count is `U64`, the `and` is
`I32`, and `fold_popcount_mask_to_parity` — which compares sizes and rightly
insists they match — cannot fire.  The whole 64-bit scan plus `andl $1` is
emitted: 22 instructions on x86-64 where the *same* question spelled
`__builtin_parityll` costs 11.  It is the same question: the low bit of a count
is the parity of the operand *at the operand's width*, and a mask of 1 does not
care what width it was spelled at.

**Shape 2, the promoted narrow count.** `__builtin_parity(uchar)` promotes its
argument, so the IR counts `zext(x)` at 32 bits.  Popcount and parity are
invariant under zero extension, so the count can run at the byte's own width —
and at that width the parity is one `xorb %ah, %al` (8 → 5), while a byte's
*count* is five instructions with no scratch register and no 24-bit scan:

```asm
        imull   $0x08040201, %eax, %eax   # spread the eight bits into nibbles
        shrl    $3, %eax                  # three bits of shift: align them
        andl    $0x11111111, %eax         # one bit per nibble
        imull   $0x11111111, %eax, %eax   # sum the nibbles into the top one
        shrl    $28, %eax                 # the count
```

(17 → 8 on x86-64, 19 → 11 on i686; exact for all 256 inputs, checked
exhaustively.  AArch64 counts a zero-extended byte with the byte lanes of `cnt`
already.  RISC-V had no narrow form when this rule landed and gained one in the
follow-up below: a byte's SWAR masks (0x55, 0x33, 0x0f) all fit `andi`, so the
lane scan needs neither a constant load nor a scratch register.)

So `count_width` folds both shapes, and only both: each rewrite keeps the value
bit for bit, replaces one scan with a cheaper one, and emits at most one new
temporary — `UnaryOp` at the narrow width into the fresh id, then a `Cast` back
to the consumer's type.  The properties it needs, and refuses without:

* **The count is private** (`uses == 1`).  Replacing one use of a shared count
  would put a second scan beside it.
* **The narrowing chain is zero extensions only.**  `narrow_source` walks
  `Cast`s and stops unless every `from_ty` is unsigned and strictly narrower —
  in this IR a cast from an unsigned type widens by zero extension, so every
  value on the path holds the same bit pattern with leading zeros added, which
  no count can see.  A sign extension would add ones and is refused.
* **The mask is exactly 1**, read through the copies and constant casts the
  frontend leaves behind (the literal arrives as a `Cast` of an `i64`).
* **Same-width shapes stay with the simplifier.**  `masked_count` declines when
  the narrowed width equals the consumer's width, comparing *sizes* — an
  `unsigned` count masked by an `int` literal is still same-width, and
  `fold_popcount_mask_to_parity` owns it.  One instruction, one owner; the gate
  below pins both halves through `CCC_SIMPLIFY_SKIP=parity`.

The second half of the round is the extension back to the consumer's width, and
the first version of it was wrong about what that costs.  A count of an n-bit
operand cannot exceed n, so the value already fits the narrow type: the step
back to `int` is not an extension, it is a *copy*.  It was emitted as a `Cast`,
which asks every backend to re-normalise a value that was already clean —
`and w4, w19, #0xff` plus a prologue spill on AArch64, a chain of `mv`s on
RISC-V — so the rule had to be gated to x86, the one target where the extension
happened to be free.  Spelling it as `Copy` states the property instead of
working around it, and the widened type map (`Copy` propagates in both
directions) makes the narrow count's result `int`-typed with no instruction on
any target.  A unit test pins both halves: the second instruction is a `Copy`,
and it is the same on x86-64 and AArch64.

That removed the gate, so the two backends that had been keeping the promoted
form needed narrow sequences of their own, and both emitters had a latent bug
the gate had been hiding: they read *whole registers*.  `cnt v0.8b` counts eight
byte lanes and the RISC-V lane scan runs over the full word, so a narrow operand
must first be masked to its type — not a formality, because a signed narrow
value arrives sign-extended, and the promoted form used to guarantee the
cleanliness that the narrow form now has to establish itself.  Each narrow
emitter therefore masks first (one `and` on AArch64, one `andi` or a
`slli`/`srli` pair on RISC-V) and then runs a sequence that reads only the lanes
of its own width:

| shape | AArch64 | RISC-V |
| --- | --- | --- |
| `__builtin_parity(u8)` | mask + `cnt`/`uaddlv` + `and #1` | `andi` + three folds + `and 1` (12) |
| `__builtin_popcount(u8)` | mask + `fmov s0`/`cnt`/`uaddlv`/`fmov` | byte lane scan with `andi` masks (15) |
| `__builtin_popcount(u16)` | mask + the same | halfword lane scan, `0x5555`/`0x3333` (22) |

Within x86 the widths are still filtered: a parity is shorter at any narrower
width, a popcount only where the *algorithm* changes (a byte's multiplier form,
or 32 bits instead of 64) — a 16-bit count over an already-promoted value would
still run the 32-bit scan, so it is left alone, and that is now a statement
about the emitters rather than about a target.

`-O2`, instructions inside the function body including `ret`, `ccc` before this
round (`origin/main`, `d2e6814`) against after:

| shape | x86-64 | i686 | AArch64 | RISC-V | GCC 16.2 | Clang 23.1.4 |
| --- | --- | --- | --- | --- | --- | --- |
| `popcountll(x) & 1` | 22 → **11** | 27 → **16** | 15 → 14 | 29 → **18** | 10 | 10 |
| `__builtin_parity(u8)` | 8 → **5** | 10 → **6** | 14 → **13** | 16 → **12** | 4 | 4 |
| `__builtin_parity(u16)` | 8 → **5** | 10 → **7** | 14 → **13** | 18 → **16** | 5 | 5 |
| `__builtin_popcount(u8)` | 17 → **7** | 19 → **9** | 13 → **12** | 24 → **15** | 5* | 6 |
| `__builtin_popcount(u16)` | 17 = 17 | 19 = 19 | 13 → **12** | 26 → **22** | 5* | 18 |
| `__builtin_popcount(x) & 1` (all 32-bit) | 8 = 8 | 13 = 13 | 13 = 13 | 16 = 16 | 7 | 7 |
| `1u << (32 - __builtin_clz(x-1))` | 9 = 9 | 17 = 17 | 16 = 16 | 31 = 31 | 6 | 7 |

\* GCC's five instructions are `subq $8,%rsp` / `movl %edi,%edi` /
`call __popcountdi2` / `addq $8,%rsp` / `ret`: a libgcc call, which §18 already
documents as a linking decision, and its count is an instruction count for a
call that LCCC keeps inline.  Clang is the honest inline oracle for these rows,
and against it the remaining x86-64 deficits are one instruction for the byte
count and one for a 32- or 64-bit count (LCCC stages its scratch register with
`push %rcx`/`pop %rcx` where Clang uses an argument register the value has
already left).  The same applies to the last row, where Clang's seven
instructions include a `negb %cl` fold of `32 - clz` that LCCC does not yet
have — see "What is not done".

The first row is now the same body as `__builtin_parityll` (11 = 11), which is
the point: `popcount(x) & 1` and `parity(x)` are one question, and the two
spellings have to converge before the width they were written at can stop
mattering.

Verified: `count_width`'s own tests evaluate every replacement with an
independent IR evaluator (binop at its type, cast by the source's signedness,
count over its `ty` bits) exhaustively — every `u8` for every width pair, every
`u16` for the narrowing chains, `0..=0xffff` for the composed
mask-over-zero-extension shape — plus the refusals (sign extension, shared
count, mask ≠ 1, same width) and the fresh-id contract (one temporary, in the
`fresh` slot the driver hands out).  `check_parity_and_popcount.sh` grew from
six parts to eight: the byte count must be the two-multiplier form with no
`push`/`pop` and no `0x55555555`, the cross-width shape must land on the 64-bit
parity body, `CCC_SIMPLIFY_SKIP=parity` must still fold it (proving which rule
owns it), RISC-V's narrow shapes must be the lane scan and the fold (no nibble
table, no halfword-width fail), and
`tests/regression/parity_and_popcount.c` still prints
`failures=0 hash=09dc4aea9979cf33` at `-O0`/`-O1`/`-O2`/`-O3`/`-Os` and
against GCC 16.2.

The narrow emitters read whole registers, so their shapes are not enough: the
values have to be executed.  `check_narrow_count_runtime.py` links a
freestanding checksum (`tests/regression/fixtures/count_narrow/`, 256 byte
values plus a strided halfword sweep plus every single bit and its complement,
each through all four count questions at both signednesses) against LCCC's own
start stub and runs it on AArch64 and RISC-V under QEMU and natively on x86-64 at
five optimization levels — ten cross-target executions — against the value GCC
16.2 and Clang 23.1.4 measure on the same source
(`4177401467814966825`).  That gate is what caught the halfword parity mask
being written as a byte mask: the sign-extension cases pass only when the mask
is the type's own width, and no instruction-count pin can see the difference.

## What the LLVM tracker already knows about these shapes

The round started from a differential probe, and the gaps it found have
open `llvm-project` issues of their own, which is the useful cross-check: the
shapes are not LCCC-specific.

| issue | shape | status here |
| --- | --- | --- |
| [#228923](https://github.com/llvm/llvm-project/issues/228923) | clang 23 turns an inlined lexicographic comparator into a `setcc`/`and`/`or` chain where clang 22 branched, 18-88% slower in `std::ranges::sort` | **the reason §13 runs after if-conversion**: converting `c ? 1 : 0` earlier left live arithmetic behind, and the `simplify` fix that reads `Cast(cmp)` as the `{1,0}` leaf is what keeps the comparator itself a `cmp`. LCCC now folds the comparator to a single `cmp` (36 instructions in `merge_and_count`, where the pre-fix build had 50 and the fold-off build 36) |
| [#45213](https://github.com/llvm/llvm-project/issues/45213) | division by multiplication moves the numerator into `%rax` although the magic number is the commutative operand | open here too: `div_const` is 9 (GCC 8, Clang 5). A copy-coalescing fix, not a fold |
| [#33226](https://github.com/llvm/llvm-project/issues/33226) | comparison of a shift against zero keeps a redundant copy | open here: `int f(unsigned i, unsigned j, int a, int b) { if (0 == (i >> j)) return a; return b; }` is 9 (GCC 6; the `test` itself is already optimal -- the cost is a register copy and the duplicated `ret`) |
| [#205978](https://github.com/llvm/llvm-project/issues/205978) | `cmovne` re-reads memory when the value is already in a register (a WAR hazard in the scheduler) | not observed here: LCCC's aggregate-return lowering spills instead of re-reading (`struct a` return of `d[1]` writes through the stack), which is a different -- and separately documented -- cost |
| [#197671](https://github.com/llvm/llvm-project/issues/197671) | unnecessary comparison plus a duplicate addition for `__builtin_add_overflow` on AArch64 | open here on x86-64 as well: `add_ovf` is 8 (both oracles 4) |

## The sweep behind it

This round began as a measurement, not a fold: a 76-function differential probe
against gcc 16.2.0 and clang 23.1.4 at `-O2` over the scalar-predicate idioms the
project has not covered yet, to find where LCCC still loses. Counted inside the
function body, worst first (LCCC before this round / gcc / clang):

| function | LCCC | gcc | clang | status |
| --- | --- | --- | --- | --- |
| `pop32` (`__builtin_popcount`) | 17 | 5 | 16 | deferred: linking policy (see *What is not done*) |
| `par32` | 18 | 7 | 7 | deferred: same |
| `next_pow2` | 19 | 18 | 18 | no gap |
| `div_const` (unsigned magic division) | 9 | 8 | 5 | open: magic-number selection |
| `avg_u` (`(a & b) + ((a ^ b) >> 1)`) | 9 | 9 | 5 | open: instruction selection |
| `or_or` (`(a != 0) \| (b != 0)`) | 9 | 4 | 4 | **fixed here** |
| `and_and` (`(a != 0) & (b != 0)`) | 9 | 7 | 7 | refused: not a rewrite |
| `add_ovf` (`__builtin_add_overflow`) | 8 | 4 | 4 | open: same-width `seto` path |
| `sign_of` (`(x > 0) - (x < 0)`) | 8 | 6 | 6 | open: `sbb` form |
| `seclect`/`cond_neg`/`neg_sel` | 6-7 | 5 | 5 | open: `abs` selection |
| `align_up` | 7 | 4 | 5 | open: `neg`+`and` spelling |
| `and03`/`low_byte` (`x & 0xff` stores) | 4/3 | 3/2 | 3/2 | open: byte-extract selection |
| `sat_add` | 5 | 4 | 4 | open: `cmovae` form |
| `bool_ne`/`bool_le`/`zero_or_one`/`one_or_zero`/`max_mask`/`bool_from_cmp` | 5 | 4 | 4 | **fixed here** |
| `add_bytes` (`(u8)(a + b)`) | 5 | 2 | 2 | open: narrow ALU lattice |
| `absdiff`/`iabs`/`clamp` | 6-9 | 4-7 | 4-7 | open: `mov`+`neg`+`cmovs` |

The two rows this round closes are the boolean-materialization family, because it
is the one with a law behind it rather than an instruction-selection target: every
row above is a *different* gap, and the rest are listed here so the next round
starts from data. The wins that were already LCCC's stay wins (`sext_mul` 3 vs 4,
`rd32` 3 vs gcc 11 / clang 2, `clz32`/`ctz32` ahead of gcc).

## Measurements

x86-64, `-O2`, instructions counted inside each function body including `ret`.
GCC 16.2.0 and Clang 23.1.4 are the installed oracles; ICX 2026.2 is not
installed in this sandbox, so its column is absent rather than guessed.

| Shape | Before | After | GCC 16.2 | Clang 23.1.4 | Verdict |
| --- | --- | --- | --- | --- | --- |
| `(a - b) > 0` (int) | 5 | **4** | 4 | 4 | matches |
| `(a - b) >= 0` (int) | 5 | **4** | 4 | 4 | matches |
| `(a - b) == 0` (int) | 4 | 4 | 4 | 4 | already folded by `simplify` |
| `(x > 3) & (x < 10)` (int) | 9 | **5** | 5 | 5 | matches |
| `x > 3 && x < 10` (int) | 7 | **5** | 5 | 5 | matches |
| `x >= 4 && x <= 9` | 5 | 5 | 5 | 5 | already folded elsewhere |
| `x == 0 \|\| x == 1` (unsigned) | 7 | **4** | 4 | 4 | matches |
| `(x < 4) \| (x > 9)` (unsigned) | 9 | **5** | 5 | 5 | matches |
| `a > b ? a - b : b - a` (int) | 8 | **7** | 7 | 5 | matches GCC |
| `x < 0 ? -x : x` (int) | 6 | 6 | 4 | 4 | count-neutral; selection gap |
| `(x << 3) >> 3` (uint32) | 4 | **3** | 3 | 3 | matches |
| `1u << __builtin_ctz(~x)` | 9 | **8** | 6 | 4 | round 2; the rest is allocation |
| `1ull << __builtin_ctzll(~x)` | 12 | **8** | 6 | 4 | round 2, −33 % |
| `1u << __builtin_ctz(y)` (plain) | 5 | 5 | 5 | 4 | refused on purpose (see §6) |
| `1ull << __builtin_ctzll(y)` (plain) | 6 | 6 | 5 | 4 | refused on purpose (see §6) |
| `0u - x` / `0ull - x` | 4 | **3** | 3 | 3 | round 2 (`zeroneg`), now level |
| `x & (0u - x)` | 5 | 5 | 4 | 4 | count-neutral; the copy is allocation |
| `x > -8 && x < 8` (crossing window) | 7 | **5** | 5 | 5 | round 2, ring-correct width |
| `x > -8 && x <= 7` / `x >= -7 && x < 8` | 7 | **5** | 5 | 5 | round 2, all strictness mixes |
| `-(x != 0)` (int) | 7 | **6** | 3 | 4 | round 2 (`negcast`); the rest is the missing `neg`/`sbb` idiom |
| `(unsigned short)-x` | 4 | 4 | 3 | 3 | unchanged: the 32 → 16 fold measured as a loss |
| `(x != 0) & (x > 4)` | 9 | **4** | 4 | 4 | round 3 (`fold_compare_dominance`), now level |
| `(x != 0) & (x >= 7)` unsigned | 9 | **4** | 4 | 4 | round 3, now level |
| `(x > 0) & (x > 99)` | 9 | **4** | 4 | 4 | round 3, now level |
| `(x < 10) & (x < 5)` unsigned | 9 | **4** | 4 | 4 | round 3, now level |
| `(x != 0) \| (x > 4)` | 9 | **4** | 4 | 4 | round 3: the disjunction keeps the guard |
| `x & ~(1 << n)` | 9 | **8** | 3 | 3 | round 3 (`notcast`); the rest is `btr` selection |
| `x & ~(1u << n)` unsigned | 8 | 8 | 3 | 3 | never widened; the rest is `btr` selection |
| `~(unsigned long)x` | 4 | 4 | 3 | 3 | control: a widening cast keeps the 64-bit complement |
| `unsigned char c; return (int)c < 0` | 4 | **2** | 2 | 2 | round 6 (`cmp`): the constant `0` |
| `unsigned char c; return (int)c <= 0` | 4 | 4 | 4 | 4 | round 6: count-neutral, `sete` instead of `setbe` |
| `int t = (a > b) - (a < b); return t <= 0` | 9 | **4** | 10 | 4 | round 6 (`booldiff`): level with Clang, six ahead of GCC |
| `... return t < 0` | 9 | **4** | 10 | 4 | round 6, same answer from the same `cmp` |
| `long t = (a > b) - (a < b); return t <= 0` | 10 | **5** | 10 | 4 | round 6: the `movzbl`/`movslq` pair is the 64-bit return |
| `(a > b) <= (a < b)` | 9 | **4** | 4 | 4 | round 6, the form that survives once the `Sub` folds away |
| `int t = ...; return (unsigned)t <= 0u` | 10 | **4** | 4 | 4 | round 6: collapses onto `==`, not onto an ordering |
| `int t = ...; return (unsigned)t > 0u` | 10 | **4** | 4 | 4 | round 6: collapses onto `!=` |
| `((a >= b) - (a > b)) > 0` | 9 | **4** | 4 | 4 | round 6: the nested pair is the equality indicator, so this is `a == b` |
| `((a > b) - (c < d)) <= 0` | 10 | 10 | 11 | 7 | control: different operand pairs; already ahead of GCC |
| `((a > b) - ((int)((unsigned)a < (unsigned)b))) <= 0` | 9 | 9 | 8 | 6 | control: mixed signedness is not complementary |
| `unsigned char d = (a > b) - (a < b); return (int)d < 0` | 10 | **2** | 2 | 2 | control: a zero-extending carrier -- always false, and now folded as such (§15); this is the shape that caught the first implementation's cast peel |
Honest attribution, measured by re-running with
`CCC_DISABLE_PASSES=diffcmp,interval,signmag`: `diff_gt`/`diff_ge` 5 → 4,
`range_bitand` 9 → 5, `range_short` 7 → 5, `member_short` 7 → 4 and
`absdiff_select` 8 → 7 are these passes' wins. `diff_eq`, `diff_une`,
`range_closed`, `range_unsigned`, `outside_or`, `outside_short` and
`member_bitand` are already folded by `simplify`, `range_check` and
`set_membership`; for those the passes only guarantee "not worse". Five
near-miss controls (`(a - b) > 5`, `(x > 3) | (x > 10)`, `{0, 2}` membership,
two different values, and a select whose arms disagree) keep their original
shape at every level.

Round 2 was attributed the same way, with `CCC_NO_LOWEST_SET_BIT=1
CCC_SIMPLIFY_SKIP=zeroneg,negcast`: the lowest-set-bit matcher owns the
`lsb32`/`lsb64` rows, `zeroneg` owns the packed-mask negates, `negcast` owns the
`-(x != 0)` row (7 with the switch, 6 without), and the interval width fix is not
gated by a knob — it is attributed by the eight crossing-window cases in
`predicate_differences_and_ranges.c`, each of which the gate asserts is a single
compare. The pass-off run leaves `range_crossing_control` (`x > -8 && x < 1`, a
different pair of constants) at two compares, so the gate cannot pass by
accident.

## Verification

| Check | Result |
| --- | --- |
| `cargo test --lib` | **7,515 passed, 0 failed, 10 ignored** after round 6 (+29 in round 4, 4 in round 5, 4 in round 6: the 1,000-combination enumeration oracle, the cast-peel test, the zero-extension rule test and the direct-form spelling test) |
| `check_compare_dominance_fold.sh` | PASS — four dominant shapes in both directions, 8/16/32/64-bit widths, `CCC_NO_COMPARE_DOMINANCE=1` restores every one of them, the two non-dominant shapes pinned at 9 in both builds, `-O0`…`-O3` + the switch + GCC agree on a 65,536-row checksum |
| `check_bit_select_fold.sh` | PASS — set/clear/toggle/test at 8/16/32/64 bits and both operand orders, the dead `shl`/`not`/`xor` producers, `CCC_NO_BIT_SELECT=1` restoring every count, the non-single-bit controls pinned in both builds, never-longer lengths on i686/AArch64/RISC-V, and `-O0`…`-Os` + the switch + GCC agreeing on an executed checksum |
| `bit_idioms_bit_select_tests.rs` | 16 tests — the four shapes over every ring and both operand orders, the `Not`/`Xor -1` complement spellings, the cast-peeled index, the shift-at-another-width refusal, and the toggle involution |
| `bit_idioms_compare_dominance_tests.rs` | 14 tests — exhaustive 8-bit product of all ten comparison kinds × six constants in both joins, a reduced 16-bit product, and the refusal tables (different value, different width, mixed ordering, non-comparison operand, float) |
| `notcast` unit tests | `truncated_complement_of_an_extension_folds_to_the_narrow_complement`, `truncated_complement_controls` (widening cast, different-width extension, already-narrow operand) |
| `check_predicate_differences_and_ranges.py` | PASS — values at `-O0`…`-O3`, per-fold mechanism, five controls, attribution, GCC 16.2 length oracle (1.7 s) |
| `check_lowest_set_bit_fold.sh` | PASS — both widths, both arms of the zero select, plain forms pinned at ≤5/≤6 |
| `check_narrow_negate_fold.sh` | PASS — `negcast`/`notcast` ownership, `zeroneg` shapes, widening/float controls, the untouched widths pinned exactly, `-O0`…`-O3` + all three switches + GCC agree on a 65,536-row checksum |
| `Interval::width` unit tests | crossing window `[-7, 7]` = 15, inverted `[-5, -9]` = 0, `[7, 7]` = 1, unsigned wrapping window (`u32` and `u64`) refused, brute-force sweeps at every signed width |
| `check_mask_and_interval_folds.py` | PASS (0.6 s) |
| `check_eq_or_mask_codegen.py` | PASS (9 checks, 1.1 s) — the meaning against every available oracle over a window around zero, the 32-bit extremes and the 16-bit boundaries of the expanding masked leaf; the shape of every folded and masked-leaf form; the two refusals (the signed subtracting form, the unreadable masked leaf); the oracle parity; and the two known shape gaps pinned with bounds |
| Exhaustive matcher tests | 8/16-bit rings brute-forced for interval and membership; 32/64-bit boundary sweeps; refusal tables |
| Corpus A/B, 3,016 `tests/**/*.c` | **27 files shorter, 0 longer, net −147 instructions** with the three passes on versus off |
| `three_way_boolean_compare.c` (`-O2`) | PASS — every predicate over 8 widths, both operand orders and both signedness classes against a branch-written reference whose value is forced through a `volatile`, on the extrema, 40,000 seeded pairs and a ±128 × ±128 sweep, plus the refusal shapes (mixed classes, different pairs, a zero-extending carrier, NaN); `VALIDATION OK` under LCCC, GCC 16.2 and Clang 23.1.4, `VALIDATION FAILED (231000)` when the `<=` mapping is mutated to `>=`, and `VALIDATION FAILED (30450)` when the cast peel is made unconditional |
| `boolean_indicator_folds_agree_with_the_trichotomy_for_every_predicate_pair` | 1,000 combinations — 10 × 10 indicator predicate pairs × 10 outer predicates × both operand orders × both spellings, each checked against an oracle that evaluates the original C question on seven value pairs; also asserts that a same-class pair folds and a mixed-class pair does not |
| `sign_preserving_peel_stops_at_a_zero_extension` | the three cast cases: truncation and sign-extension are peeled, zero-extension is not |
| `zero_extensions_answer_signed_comparisons_against_zero` | eight cases — the four signed questions for `u8 -> i32` and `u16 -> i64`, plus the three refusals (signed source, same-width cast, no cast) |
| `check_predicate_materialize.sh` section 7 | PASS — `le`/`lt`/`rev`/`byte`/`nested_eq` at ≤5 instructions with exactly one `cmp` and one `setcc` and no `sub`, the two refusals (`keep_pairs`, `keep_mixed`) identical in both builds, and `keep_second_reader` never longer |
| `check_predicate_materialize.sh` section 7b | PASS — the same probes on i686, AArch64 and RISC-V: `le` is strictly shorter with the fold on every one, and no shape on any target gets longer |
| `check_predicate_materialize.sh` section 8 | PASS — the valence test (`three_way_boolean_compare.c`) returns `VALIDATION OK` inside the gate, so a green gate cannot come from counts alone |
| Corpus A/B for `booldiff`, 3,124 files | **0 files longer**, no verdict change; the only shorter file is the valence test itself (2,612 -> 1,717), because no other corpus file asks a question about the difference of two indicators. The i686 and AArch64 sweeps cannot compile that file (this sandbox has no cross libc), so for them the claim is the weaker one the invariant needs: no file moved at all |

## Corpus-wide result

The final A/B compiles every one of the 3,016 test sources twice — once with
`CCC_DISABLE_PASSES=diffcmp,interval,signmag` and once without — and counts the
instructions in each output:

| metric | value |
|---|---|
| files compiled both ways | 3,016 (765 skipped: they need headers this sandbox lacks) |
| shorter with the passes | **27** |
| longer with the passes | **0** |
| net instruction change | **−147** |
| largest single win | `predicate_differences_and_ranges.c` −60 |
| largest vector win | `vec_range_mask_fusion.c` and its SSE2 twin −10 each |

Round 2 repeats the sweep over the same corpus with the three new IR rules as
the only difference (`CCC_NO_LOWEST_SET_BIT=1
CCC_SIMPLIFY_SKIP=zeroneg,negcast` versus the default):

| metric | value |
|---|---|
| files compiled both ways | 2,791 (710 skipped for missing headers) |
| shorter with the rules | **16** |
| longer with the rules | 1 |
| net instruction change | **−986** |
| largest wins | `packed_mask_shifts.c` −499, `packed_vector_relations.c` −446 (both `zeroneg`: `negw`/`negq` replacing `xorl; subq`) |
| the one longer file | `ext_vector_layout.c` +1 |

Round 3 repeats the sweep over the same 2,802-file glob with the two new rules
as the only difference, once per rule:

| metric | `fold_compare_dominance` | `notcast` |
|---|---|---|
| files compiled both ways | 2,086 (716 skipped for missing headers) | 2,086 (716 skipped) |
| shorter with the rule | **1** | **1** |
| longer with the rule | 0 | 0 |
| net instruction change | **−10** | **−1** |
| the file | `predicate_differences_and_ranges.c` −10 | `bb_slp_unary_demote.c` −1 |

Round 4 repeats it for the single-bit selection fold, which is switched off as a
whole by `CCC_NO_BIT_SELECT=1`, over every `.c` file under `tests/` and
`engineering/`:

| target | files compiled both ways | shorter | longer | verdict changes | net instructions |
|---|---|---|---|---|---|
| x86-64 | 3,078 | **3** | 0 | 0 | **−47** |
| i686 | 3,078 | 1 | 0 | 0 | −33 |
| AArch64 | 3,078 | 1 | 0 | 0 | −11 |

Round 5 adds the toggle to the same fold and repeats the sweep:

| target | files compiled both ways | shorter | longer | verdict changes | net instructions |
|---|---|---|---|---|---|
| x86-64 | 3,079 | **6** | 0 | 0 | **−68** |
| i686 | 3,079 | 2 | 0 | 0 | −57 |
| AArch64 | 3,079 | 1 | 0 | 0 | −11 |

The x86-64 wins beyond the probes are `tests/regression/simd_avx2_defer_chain.c`
(178 → 164), `tests/benchmark/programs/glibc_memcmp.c` (158 → 156) and
`tests/benchmark/programs/linux_find_bit.c` (123 → 122) — real code that spells
the idiom, which is the point: the fold is a parity fix for code that already
asks for `bts`/`btr`/`btc`, not a transformation that fires everywhere. `both
reject` (775 / 1,808 / 1,853) is corpus noise that fails identically in both
builds — missing `-I` paths, `-m32`, target intrinsics — and `verdict: 0` is the
invariant the sweep exists to keep. Lists, scripts and per-function tables:
[`engineering/evidence/2026-11-01-bit-selection/`](../evidence/2026-11-01-bit-selection/README.md)
and
[`engineering/evidence/2026-11-01-bit-toggle/`](../evidence/2026-11-01-bit-toggle/README.md).

Both are honest near-zeroes on this corpus, and the reason is the corpus, not
the rules: the test tree is 2,086 single-function files whose guards are written
as `&&` (already if-converted into branches by `cfg_simplify`) rather than as
the `&`/`|` of two comparisons these folds answer, and it contains almost no
`x & ~(1 << n)` bit-clears. The `-10` is `predicate_differences_and_ranges.c`
itself, whose five near-miss controls are exactly the shapes the round-3 probe
added to it. The evidence for the folds is therefore the probe measurements
above (9 → 4 on four idioms, 9 → 8 on the bit-clear), each level with or within
one instruction of both oracles, plus the exhaustive matcher tests — not this
sweep. What the sweep does establish is that neither rule pessimises anything:
zero longer files across 2,086 translation units for each.

`negcast` contributes nothing to that total and costs nothing: it fires on the
32-bit-negation shapes the probe corpus carries (`-(x != 0)`, 7 → 6) and no test
file in this corpus happens to contain one. The same sweep is what restricted it
in the first place: the unrestricted version measured **−929** with **three**
longer files, and the +60 it added to `packed_mask_shifts.c` was a vectorization
flip, not a fold (§9).

The one +1 is worth naming rather than hiding: `main` there is a
663-instruction boolean-chain checker, and the two Compiler-IRs are identical in
shape (502 instructions, 116 blocks, before and after — verified with
`CCC_DUMP_EACH_PASS`), so the extra instruction comes from how the backend
allocates the `Neg` operand, not from the fold. It is recorded here so a future
sweep can check whether it disappears when narrow `Neg` selection improves.

## What is not done

* **The measured queue from §17's sweep** (2026-11-02, x86-64 `-O2`, `ret`
  counted, GCC 12.2 / Clang 22.1.8 in this sandbox; the shapes are
  `__builtin`-heavy and come from browser code -- Firefox's `mfbt/CheckedInt.h`
  is built on `__builtin_{add,sub,mul}_overflow`, `mfbt/MathAlgorithms.h` on
  `__builtin_{clz,ctz,popcount}`, Chromium's `base/numerics/clamped_math_impl.h`
  on `< 0 ? -v : v`):
  `__builtin_add_overflow` 10 vs 5 (both oracles: `add; seto` -- the IR's
  widen-add-truncate-sext-compare shape cannot reach the flag, so this needs an
  IR instruction that *is* a flag, and a target without flags needs the widened
  form as a fallback: a cross-backend design, not a peephole);
  `abs(x)` 6 vs 4 (`xor/sar/sub` where `neg; cmovs` reuses the negation's flags);
  `if (0 == (i >> 3))` 6 vs 4 (two `ret`s instead of one `cmov`);
  `x / 7u` 9 vs 8 (64-bit magic arithmetic where 32-bit suffices, plus a copy);
  `ctz32`/`clz32` 3/4 vs 3/3 (LCCC defines `ctz(0)`/`clz(0)` as the width; the
  oracles emit `rep bsf`/`bsr;xor` and leave zero undefined -- equal on ctz,
  one worse on clz, and both are 2 where `tzcnt`/`lzcnt` exist);
  `-x` at 8/16 bits 4 vs 3 (the narrow return convention: the upper half of a
  narrow return is dead, LCCC extends on both sides);
  `pop32` 17 vs 5/2 (libgcc call vs inlined SWAR vs `popcnt`, the linking
  decision this list already describes).
* **`(x ^ 1 << n) ^ 1 << n` as a *fold* rather than a copy** — handled at 2
  instructions (see §12), but only when the two masks are the same value. A
  spelling whose two `1u << n` are not CSE'd produces two `BitToggle`s that the
  identity would cancel; recognising them needs a structural index comparison
  (`BitToggle(BitToggle(x, a), b)` with `a == b` by value, not by SSA id), which
  no pass in this tree has. Rare enough to leave documented rather than to add a
  new value-equality mechanism for.
* **`__builtin_popcount` / parity below `-mpopcnt`** — the remaining gap is a
  linking decision, not a fold, and the numbers say so. With `-mpopcnt` LCCC
  already selects the instruction: `pop32` is `popcntl; mov; ret` (3, equal to
  GCC's 3 and one behind Clang's 2), `parity32` is `popcntl; andl $1; mov; ret`
  (4, equal to GCC) and `pop_and1` the same (4). Without `-mpopcnt` LCCC inlines
  the 17-instruction SWAR where GCC emits a call to libgcc's `__popcountdi2`
  (5) and Clang inlines 16; taking GCC's route would make every LCCC object
  depend on `libgcc` for one builtin, which the kernel and freestanding targets
  cannot assume, so the baseline stays inline. Parity is the same story from the
  other side: it used to be 18 instructions (the count plus `andl $1`) and is
  now 8 (§18) — what remains here is the linking decision for the count.
* **The `32 - clz` shift-amount fold** — `1u << (32 - __builtin_clz(x - 1))`
  (§20's last table row) is 9 instructions on x86-64 where Clang spends 7:
  `decl %edi; bsrl %edi, %ecx; xorl $31, %ecx; negb %cl; movl $1, %eax;
  shll %cl, %eax; ret`.  Two defects, both in instruction selection rather than
  in a rewrite: a `movl $63, %eax` seed before the `bsrl` that exists only to
  make `clz(0)` come out as 32 (the zero arm is unreachable here, and the seed
  only works because `bsr` leaves its destination alone on zero, which the ISA
  does not promise), and the `32 - (31 - bsr)` reduction, which is a `+1` —
  LCCC already finds it when the clamped operand is a bare parameter
  (`np2b` is 6, equal to GCC's 5 plus its own seed) and loses it when the
  operand is `x - 1`.  Clang's `negb %cl` is not portable: AArch64's `lsl` masks
  the shift amount to eight bits and RISC-V's `sll` to six, so only x86 can
  read `32 - n` as `-n`; the fold that generalises is `bsr` + 1.
* **AArch64 and RISC-V copy overhead around a count** — the narrow sequences
  are now in place (12/15/22 on RISC-V, 12/13/12/13 on AArch64), but both are
  still 4-6 instructions above Clang's body because of what surrounds them, not
  because of the count: an accumulator copy into the argument register and back
  (`mv a1, t0` / `mv a0, t0`), and on AArch64 a home slot for a parameter that
  is only read once (`str x19` / `ldr x19` plus `mov x19, x0`).  `f(void) { return
  1; }` pays the same frame, so this is a home-register and copy-coalescing
  question that a count-shaped fold cannot reach.
* **`1u << __builtin_ctz(y)` (no complement)** — refused on purpose: with the
  exact `Ctz(0) == width` arm it is no shorter than the count path (5/6 vs 8/8
  with the arm), and Clang's four-instruction form depends on `ctz(0)` being
  undefined. It becomes worth revisiting when the backend can select `blsi`
  under BMI1, where the isolated bit is one instruction without an arm.
* **Narrow negate at 8/16 bits** — `unsigned short f(unsigned short x) { return -x; }`
  still reloads through a truncation (`movzwl; negl; movzwl`) where GCC spends
  three instructions. The 32 → 16 fold of §9 recovers that and was measured as
  a *loss* (+60 on `packed_mask_shifts.c` from a vectorization flip, +4 from two
  spills), so it is not applied; the fix belongs in the narrow ALU lattice --
  an `And` at the narrow width should not need both operands masked
  (`x & (u16)(0 - x)`: 6 instructions now, 5 with the subtraction), which is the
  one site where `zeroneg` costs an instruction.
* **32-bit `bsf` zero fixup** — `Ctz` at 32 bits relies on `bsf` leaving its
  destination untouched and so needs a `mov $32, %ecx` that GCC/Clang do not
  pay. An instruction-selection detail of `Ctz`, not of the fold.
* **`|x|` instruction selection** — the identity is in place, but the
  conditional-move path still costs two instructions more than GCC's because it
  does not reuse the negation's flags. A backend change, not an IR fold.
* **Signed 8/16-bit difference compares** — refused on purpose; the C frontend
  promotes those widths, so the shape does not arise, and admitting it would
  require a no-overflow proof the IR does not carry.
* **The other 143 audited reports** stay deferred with their reasons in
  [audit-2026-10-31-sources.json](audit-2026-10-31-sources.json). Round 2 closed
  three items this list used to carry: the lowest-set-bit idiom, the truncated
  negate (at 64 → 32 bits; its 32 → 16 half is the narrow-ALU item above), and
  the crossing window -- which was never on the list, because `interval` looked
  like it already handled intervals and handled only the non-crossing ones. The
  backend items above and the remaining audited reports are the queue.
