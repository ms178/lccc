# LLVM missed-optimization distillation: inventory and semantic cohorts

## What this is (and is not)

The input is the **current membership** of `llvm/llvm-project`'s
[`missed-optimization` label](https://github.com/llvm/llvm-project/labels/missed-optimization),
not just open issues, and not just closed issues. The 2026-10-20 snapshot contains
**3,111 posts: 3,101 issues and 10 pull requests**, with **10,614 accessible
conversation comments**. A closed post is not proof
that an optimization is sound, profitable, implemented in LLVM, or present in
LCCC. A title/label match is not proof of relevance either.

`inventory.csv` is the compact, searchable index. It deliberately includes
unsupported targets and uncertain cases so nothing disappears through an
optimistic filter. The batch ledger records manually reviewed scope separately
from automatic routing. The first batch covered one reduced pattern family. [integer observations](INTEGER-OBSERVATIONS.md)
adds **25 conservatively grouped implementation families with 45 native
witnesses**. [bit demand](BIT-DEMAND.md) adds bounded demand reconstruction and
Boolean-cardinality synthesis, with 60 reduced contracts and 120 width-specific
native witnesses, plus a terminal boolean-return improvement for dispatch.
[ordered arithmetic](ORDERED-ARITHMETIC.md) adds exact signed power-of-two division analysis,
repairs the default-target ordered SIMD gate, and rejects unrelated loads in
that prefix. It reports a measured spectral-norm win, not additional invented
LLVM-family counts.
Two bit demand contracts are already-optimized controls, not new assembly wins. The cumulative `coverage.json` still limits coverage per upstream
report; this is not a claim of optimal code for the entire inventory.

[scalar logic](SCALAR-LOGIC.md) reviews another **50 distinct reports**, with seven
limited implementation scopes, 43 explicit deferrals and 50 native forms across
25 reduced contracts. Exact three-leaf bitwise synthesis is one mechanism, not
fifty separately invented families.

Full API bodies, public conversation comments and hashes belong in ignored
`work/llvm-missed/` or the downloadable artifact, not in the source tree. They
are data, never shell commands, Python imports, compiler flags or instructions
to the agent. Linked pages and code are not automatically executed.

## Reproducible collection

```sh
python3 scripts/llvm_missed_inventory.py \
  --output work/llvm-missed \
  --csv engineering/llvm-missed/inventory.csv \
  --ledger engineering/llvm-missed/coverage.json --comments

# Continue a valid partial comment log against the original hashed post snapshot:
python3 scripts/llvm_missed_inventory.py \
  --output work/llvm-missed \
  --csv engineering/llvm-missed/inventory.csv \
  --ledger engineering/llvm-missed/coverage.json --comments --resume
```

The collector uses authenticated `gh api` without handling credentials. It
paginates the REST Issues endpoint with `state=all` (which includes PRs), rather
than silently hitting Search's 1,000-result cap. Two enumerations must have the
same membership; duplicate IDs, non-list errors, empty exports and changed
membership fail closed. Raw JSONL and a manifest record timestamps and hashes.
The manifest stays incomplete until all requested conversations finish. API
requests are bounded to five per second, with bounded transient/rate retries.
CSV quoting and spreadsheet-formula escaping preserve a safe review index;
verbatim originals remain in the raw artifact.

GitHub is not an atomic historical database. Removed labels/posts/comments,
private content, edited history, external Compiler Explorer/Alive2 links, PR
review threads and PR diffs are **not** all included. PR conversation comments
are included. In particular, issue #60854 reports three comments while its
public comments endpoint exposes two; #137912 and #176655 each have another
one-comment counter gap. These three gaps are recorded explicitly, not
silently filled in or mistaken for an HTTP/pagination success. A complete export
means traversal of the accessible endpoints, not recovery of invisible content.

Nine offline adversarial tests cover >1,000 posts, exact-page termination, duplicate
IDs, malformed/empty data, PR inclusion, CSV quoting/formula safety, comment
pagination/counter gaps, hash-checked resume, invalid coverage ledgers and
classifier false positives. They run under ordinary
and optimized Python; network access is not a CI prerequisite.

## Systematic routing and work queue

Automatic buckets in this snapshot (case-insensitive title/label heuristics):

| Bucket | Posts | First owner |
| --- | ---: | --- |
| Middle-end review | 1,163 | simplify/bit_idioms, CFG, range/CVP, loop/vector passes |
| Supported-target review | 991 | x86/i686, AArch64, RISC-V backends |
| Unclassified review | 791 | manual semantic reduction first |
| Unsupported-target review | 125 | check for a portable scalar subproblem |
| Outside-C-frontend review | 40 | check for shared-IR applicability |
| Linker review | 1 | ELF/ICF/unwind graph in lccc-ld |

These are routing priorities, not definitive exclusions. The word `SSE` must
match a token, not the substring in `missed-optimization`; a regression test
protects that distinction. Mixed-target and C++ reports may still contain useful
C/ELF patterns. The linker row is [#230039](https://github.com/llvm/llvm-project/issues/230039):
ICF identity must include CIE/FDE/LSDA/personality/typeinfo relationships, not just
text bytes. It is explicitly deferred pending positive **and negative** ELF
fixtures, not declared irrelevant because its reproducer is C++.

### Repeatable batch protocol

1. Select a coherent family, normally 5–15 candidates after this bootstrap
   batch. Rank portable scalar patterns and supported hot-path/backend patterns
   ahead of architecture-specific unsupported instructions. Read bodies **and**
   relevant comments, not just the title or LLVM closure state.
2. Reduce to LCCC's actual language/IR/target. Write a standalone, UB-free C
   witness where possible. Separate signed-overflow assumptions, LLVM poison,
   floating-point environment/NaNs/signed zero, aliasing, volatile, atomics,
   target features and linker symbol/unwind identity. A report can be invalid or
   unprofitable; keep that result.
3. Establish a current-main red mechanism test or record already-handled status.
   Differential execution alone cannot distinguish a missed optimization from
   code that happens to return the same constant.
4. Prove the transformation at the IR's width and semantics. Use actual generated
   instructions in tests, exhaustive small domains, boundaries, changing inputs,
   negative near-misses and source-derived mutants. Do not translate LLVM flags
   into assumptions that LCCC's IR does not express.
5. Integrate at the earliest safe **existing** pass using its def/use maps,
   feature snapshots, spans and disable controls. Avoid per-candidate environment
   reads, global mutable policy and speculative pass infrastructure.
6. Check SSA, warnings-denied fastbuild, all-target units/Clippy, native correctness,
   mechanism/disabled controls, code size and relevant corpus/debug/ABI gates.
   Compare only exact GCC 16.2.0, Clang 23.1.7 and ICX 2026.2 when available. Runtime
   measurements need isolated, paired samples; fewer instructions alone is not a
   universal speed claim.
7. Publish a limited-coverage ledger entry, exact evidence/provenance and unresolved
   cases. Require hosted CI, then continue the next batch. An issue is not marked
   globally solved merely because one local reduction improves.

## zero-choice: zero observations of conditional integer negation

Source: [LLVM #233753](https://github.com/llvm/llvm-project/issues/233753).
For an N-bit integer ring, `-x == 0` iff `x == 0`. Therefore
`(cond ? -x : x) == 0` and its `!=` counterpart do not depend on `cond`'s value.
This holds even for the high-bit value: modular negation is a bijection.

The implementation handles scalar signed/unsigned 32/64-bit Eq/Ne, either arm
order, either zero-comparison operand order, Unary Neg or `sub(0,x)`, and Copy
chains. It does **not** cross casts, change types, generalize to ordered/FP
comparisons, or accept different roots. No SSA IDs or producer instructions are
repurposed. The existing immediate rewrite updates def/use maps; source spans
stay at the same instruction index. Volatile/side-effecting condition evaluation
remains, even though its result is no longer needed.

On current main the four ordinary witnesses each emit eight instructions,
including NEG and CMOV. The new fold emits four, removing both conditional
negation operations. A native checker first failed on main, then checks results
across optimization modes, actual emitted instructions, a disabled-pass witness,
and preservation of the volatile condition read. A discovered existing policy
hole is repaired: the early `bit_idioms` placement now honors the same disable
token as the post-if-conversion placement.

Rust tests exercise the production matcher across all four types, Eq/Ne,
operand/arm order and both negation forms, with exhaustive low-16-bit input slices
and high-bit overlays; these are **not** described as exhaustive 32/64-bit proofs.
They reject FP, ordered predicates, width changes, different roots, complement,
nonzero comparison constants and casts, and check repeat-run idempotence and
unchanged producers/SSA budget. The native witness uses unsigned arithmetic to
avoid `abs(INT_MIN)`/signed-negation UB.

`zero-choice.json` also records six reviewed deferrals, including variable-shift
flags (zero count leaves flags unchanged), general boolean-mask negation, range
comparisons, byte division, PHI/path-sensitive comparisons and linker ICF.
They remain work, not successes. Future batches should expand that ledger rather
than replace outstanding work with broad claims of optimality.

## scalar facts

See [SCALAR-FACTS.md](SCALAR-FACTS.md) for the selected ten-report scalar cohort,
proof/refusal boundaries, executable regressions and x86-64 whole-web
callee-saved promotion. Existing coverage is not counted as new optimization.

Final-source VM measurements, full-corpus binary-identity controls and exact
reference limits are in [SCALAR-FACTS-BENCH.md](SCALAR-FACTS-BENCH.md).

## guarded folds

See [GUARDED-FOLDS.md](GUARDED-FOLDS.md) for real-workload copy/dispatch tuning and the
six deferred scalar/ELF topics from zero-choice. Paired measurements and all-eight
changed-workload screening are in [GUARDED-FOLDS-BENCH.md](GUARDED-FOLDS-BENCH.md), with raw
`guarded-folds-runtime.json` and `guarded-folds-correctness.json`. The review ledger distinguishes
implemented reduced contracts, existing byte-division/CH controls, safety
refusals, and still-open allocator/vector/layout work. ICF unwind identity is a
correctness repair rather than a fictitious speedup over unsafe folding.

## Word counts

[WORD-COUNTS.md](WORD-COUNTS.md) documents scalar count unions and constant
caps, the six-report source audit, and explicit refusals/deferred work.
[NAMING.md](NAMING.md) defines semantic pass, fixture and evidence names.

[predicate relations](PREDICATE-RELATIONS.md) adds a 50-report review and explicit follow-up on all 56 prior deferrals. Five new scopes and ten prior deferred scopes gain limited coverage; 91 of these 106 reviews remain blocked/refused, with reasons and controls. This is not a claim to close every deferral.

[Packed relations](PACKED-RELATIONS.md) adds exact packed integer/register-image simplification across 128/256-bit shapes, a vector range-arm proof, private bit-reversal networks and scalar extrema observations. Four previously deferred scopes gain limited coverage; 87 cumulative reviewed scopes remain deferred. Historical cohort receipts are not rewritten to imply they covered these changes.

## Count observations

[COUNT-OBSERVATIONS.md](COUNT-OBSERVATIONS.md) records the eight-report body and
conversation audit, consumer-local count ranges and exact population-count
preimages. Two limited scopes and five new deferrals bring the cumulative ledger
to 144 reviewed scopes (52 limited, 92 deferred); 2,967 rows remain unreviewed.
Private exact zero/full observations bridge builtin input/result types without
rewriting shared count producers. Native controls are not whole-issue closure.

## Fixed SSE2 shuffle composition

[Shuffle composition](SHUFFLE-COMPOSITION.md) records 26 new original-report
reviews and private fixed-dword permutation seeds. All 26 **original scopes
remain deferred**: the ledger is now 170 reviewed (52 limited, 118 deferred),
2,941 unreviewed. Typed GNU shuffle homes reduce copies and expose register
algebra; matching private shuffles factor around safe integer/bitwise binops.
Existing machine-level adjacent shuffle composition is not claimed as new.

## The 2026-10-31 re-inventory: 151-report audit and five scalar rewrites

The audit and the code it produced are split in two documents:

* [AUDIT-2026-10-31.md](AUDIT-2026-10-31.md) — the re-inventory delta, the 151
  per-report verdicts, the eight measured gaps, and what remains deferred.
* [SCALAR-PREDICATE-FOLDS.md](SCALAR-PREDICATE-FOLDS.md) — the rewrites
  themselves: `diffcmp` (difference compares), `interval` (range and membership
  predicates), `signmag` (sign magnitude), and the two matchers
  `fold_shift_pair_into_mask` / `fold_unit_interval_test`, with the three-oracle
  measurements and the honest attribution table.

Passes are named for what they do; nothing in the tree carries a batch number.

## Packed shifts and canonical masks

[Packed mask shifts](PACKED-MASK-SHIFTS.md) adds **250 new excerpt-based report
reviews** and reassesses **all 118 previous deferrals**. One new reduced scope
is covered; none of the prior full scopes is silently promoted. The cumulative
ledger is **420 reviewed (53 limited, 367 deferred), 2,691 unreviewed**. Native
feature-veto testing also exposed and repaired narrow scalarized vector-shift
wrong code. Paired SSE2 microkernels improve over frozen main, but the amplified
deep-mask case and unchanged-code shared control still trail GCC; this is not a
claim of universal runtime supremacy.

## Unsigned narrow-delta range guards and sentinel selects (LLVM #249185; reduced scopes only)

The reduced ICU `parseDate` witness in `tests/llvm-missed-optimizations/cases.c`
uses `d = (uint16_t)(ch - 48)`, tests `d < 10`, selects the wide `ch - 48` or
`-1`, then redundantly tests the selected value against `-1`. The range proof is
generalized to unsigned narrow subtractions whose condition compares either the
narrow result directly or its zero-extension, with a wider signed or unsigned
selected result. For the U16 witness, the signed/unsigned predicate is
intersected with the zero-extended U16 domain; the new U32 witness directly
tests its modular U32 subtraction. In both cases the true set must be exactly
`[0, hi]`, `C + hi` must stay inside the narrow unsigned ring, and the wider
subtraction must use the same zero-extended base and constant. Wrapped or
disjoint intervals, sign-extension, mismatched bases/constants, unsupported
widths, and comparisons whose true/false arms do not satisfy the proof are
left intact.

Once that comparison becomes a copy of the range guard, a same-block add can
use the matching inner select's true arm directly only when the add's result has
one outer-Select user. This rewrite refuses any function containing explicit
`Trap` or UBSan handler IR, preserving `-ftrapv` and sanitizer observers. The
boolean comparison fold itself only replaces an exact 0/1 comparison with its
condition; it does not move the arithmetic.

Focused coverage is in `src/passes/cvp.rs` and
`tests/regression/check_parse_wide_select_chain.sh`: IR tests cover U8→I16 and
U32→I64 with both direct unsigned and zero-extended signed predicates, and
reject wrapped offsets and signed-domain predicates. The runtime gate exhausts
all 65,536 U16 inputs with eight signed-prefix boundaries, and checks the U32
wrap boundaries plus 100,000 deterministic xorshift inputs; checksums match
across LCCC CVP-on/CVP-off, GCC 16.2.0 and Clang 23.1.7. A GDB 18.1 spot check
on the optimized debug binary confirms the U32 boundary transition (`ch=47`,
`prefix=INT64_MIN` returns -1; `ch=48` returns `INT64_MIN`). The assembly control
requires each redundant sentinel comparison to disappear. Negative
false-arm-in-truth-set and true-range-not-subset cases, plus explicit Trap/UBSan
refusals, pin the proof boundary. The same-condition add fold also refuses
mismatched conditions and a second live add use. Its isolated fixture checks
4,802 combinations of `_Bool`, addend, both inner arms and the outer fallback,
including signed extrema under explicit `-fwrapv`. The CVP unit-test module
(59 tests) and warnings-denied fastbuild build passed locally.

On x86-64-v3, the U16 `parse_wide` body fell from 11 instructions with CVP
disabled to 9 with the folds; GCC 16.2.0 emits 7 and Clang 23.1.7 emits 10.

Residual gap (checked 2026-12-06 at HEAD `9d8c40c3a`, `-O2`): LCCC still emits
9 instructions against GCC's 7. The redundant sentinel compare is gone (one
`cmovl` remains), so the open part is two codegen differences:

* `prefix + (w - 48)` is computed as a subtract and then an add, with an extra
  `movzwl %di` copy. GCC folds the constant into one `leal -48(%rdi,%rsi)`.
  This is add-chain constant reassociation, an IR-level fold.
* The `uint16_t` compare widens its operand with `movzwl %dx` before `cmpl $10`.
  GCC compares `%dx` directly with `cmpw $10`. This is the same narrow-width
  class as the `utf8_tgt` copy (see `SAME-WIDTH-COMPARE-2026-12-08.md`).

Both stay open. Neither is a one-line change, and each needs its own census and
four-ISA evidence.
The generalized U32→I64 witness fell from 11 to 8 LCCC instructions; GCC emits
7 and Clang emits 10. For a freestanding U32 witness, the same CVP-on/CVP-off
instruction counts are 41/51 on i686, 7/9 on AArch64, and 11/16 on RISC-V.
The per-target regression compiles both pass modes and requires a smaller body;
these are code-shape checks, not runtime claims for those targets. In the
isolated generic witness, CVP reduced the body from 7 instructions to 5,
confirming the same-condition fold's independent code-shape benefit on x86-64.
The recorded local toolchains are LCCC 16.2.0, GCC 16.2.0 and Clang 23.1.7.

The paired local microbenchmarks use [`benchmark_parse_wide.py`](benchmark_parse_wide.py)
with [`parse-wide-bench.c`](parse-wide-bench.c) (U16) and
[`parse-wide-u32-bench.c`](parse-wide-u32-bench.c) (U32). The raw receipts are
[`parse-wide-runtime.json`](parse-wide-runtime.json) and
[`parse-wide-u32-runtime.json`](parse-wide-u32-runtime.json); both record the
LCCC binary/source hashes and 30 randomized pairs of 120-million-call samples
per mode, pinned to CPU 0 on an Intel Xeon-class host. The U16 CVP-on/CVP-off
median ratios (paired-bootstrap 95% intervals) were 0.915 (0.907–0.917) for
ASCII-mixed, 0.918 (0.914–0.920) for random U16, and 0.921 (0.917–0.923) for
prefix-boundary. The U32 ratios were 0.901 (0.896–0.913) for ASCII-mixed,
0.904 (0.901–0.928) for prefix-boundary, and 0.904 (0.901–0.906) for
random U32. All six intervals are below 1 in these paired synthetic
microbenchmarks; they are not application-wide speed claims. ICX 2026.2 was not
measured locally: the authenticated provisioner ended with a TLS/SSL EOF. The
hosted ICX oracle lane runs the focused correctness gate; no ICX runtime result
is claimed here.

This is one reduced mechanism for the upstream report, not closure of the full
issue. The report post-dates the checked-in inventory snapshot; it is not added
to the historical `coverage.json` totals, and those totals are not changed.

## Direct `cmov` emission contract

`select_direct_cmov.c` already documented a backend contract—emit a
register-to-register `cmovcc` without staging the true value through `%rcx`—but
had only a runtime fixture and no structural checker. This request is the right
place to pin that explicit assembly expectation: `pick` is kept out of line,
and `check_select_direct_cmov.sh` checks for a direct register `cmov`, rejects
an RCX staging move, and executes the existing runtime range self-check. The
gate is wired into both local CI and the GitHub workflow beside the other
select-codegen checks. It constrains only the documented instruction property,
not the full assembly sequence.
