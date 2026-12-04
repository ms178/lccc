# Review: the next 25 bounded backlog effects

## Scope and verdict

The counts and 4 GiB measurements below describe the recorded implementation
revision, not later reruns. See [the follow-up red-team review](backlog-50-redteam.md)
for converted-range correctness, frontend profiling and current 8 GiB validation.

Base: `0168f642d6ff13035a75bb2aa58392193ca65f0f` (merged PR #1229).
Implementation: `17de22b08e8363cfd5aae5e2921c7714ecf43221`, including
the hosted-CI root-cause repairs and numeric format-index hardening. This is a **new** 25-item delivery, not a recount
of the previous PR. MB-12, GP-04, GP-09 and GP-12 remain open parent programmes.
Root `backlog.md` now describes their residual work, not a completion log.

Local effect gates passed **510 expression + 552 contract + 223 follow-up
checks**. The latter includes 90 benchmark translation units compiled under
`-O2 -Wall -Wextra` with their checked-in ISA flags: all 90 compile with GCC,
preserved baseline and candidate; there are **zero candidate-only diagnostics
in the families touched here**. This is not a timing experiment or a full
workload/kernel precision proof. Hosted CI is required and recorded separately.

## Baseline → implementation → compiled mutation

Every selected row has a reproduced failure in the preserved baseline compiler
(SHA-256 `7d6f4cf0dd0ec6694dcd50106feef576547617a6fe6f3c587e2aa0fcaed53227`),
live GCC 16.2.0 primary-diagnostic/status comparison, controls, and a compiled
missing-effect mutation. Counts below are assertions, **not additional items**.
Inputs live in the source gates/JSON fixture, not generated candidate verdicts.

| # | Bounded effect | Baseline failures | After passes | Mutant failures |
|---:|---|---:|---:|---:|
| 1 | Unused labels, respecting direct/computed/asm goto and function scope | 18 | 22 | 11 |
| 2 | Assigned-but-unread parameters, including level/group policy | 30 | 35 | 14 |
| 3 | Unused local typedefs with lexical ownership and real type uses | 21 | 25 | 11 |
| 4 | Empty control-statement bodies without flagging deliberate loop idioms | 17 | 21 | 12 |
| 5 | Ambiguous dangling `else`, preserving explicit-brace controls | 14 | 18 | 10 |
| 6 | Suspicious logical operators, equal operands and incompatible ranges | 20 | 26 | 12 |
| 7 | Logical-not/comparison precedence, respecting parentheses | 18 | 22 | 10 |
| 8 | Constant comparisons outside boolean value ranges | 59 | 63 | 41 |
| 9 | Bitwise operations on boolean expressions | 16 | 20 | 12 |
| 10 | Suspicious integer arithmetic in boolean contexts | 21 | 25 | 16 |
| 11 | Always-nonnull addresses, with weak-symbol and macro controls | 18 | 22 | 14 |
| 12 | Array-to-array comparisons and explicit-decay controls | 14 | 18 | 10 |
| 13 | Tautological comparisons, excluding side effects/volatile/FP-NaN traps | 19 | 23 | 12 |
| 14 | Duplicated conditions in an `if`/`else if` chain | 14 | 20 | 8 |
| 15 | Identical conditional branches, preserving side effects and macro controls | 13 | 19 | 10 |
| 16 | Shift diagnostics: invalid counts, negative values and signed overflow | 66 | 73 | 50 |
| 17 | Void/function-pointer arithmetic diagnostics | 14 | 20 | 11 |
| 18 | Nested external declarations | 13 | 19 | 9 |
| 19 | Floating equality diagnostics with exact/self-comparison controls | 13 | 19 | 9 |
| 20 | `-Wwrite-strings` qualifier semantics rather than mere flag acceptance | 46 | 52 | 35 |
| 21 | `sizeof` misuse: pointer division, adjusted parameters and memory-call sizes | 48 | 63 | 38 |
| 22 | Nonnull call/parameter contracts and their independent warning policies | 43 | 51 | 28 |
| 23 | Format checking: annotated calls, scanf, format_arg, invalid/extra/empty formats and format=2 subfamilies | 156 | 249 | 143 |
| 24 | Deprecated/unavailable typedef, tag and member uses with lexical identity | 66 | 80 | 66 |
| 25 | Result contracts carried by function types through members, casts and returned pointers | 39 | 57 | 40 |

The mutation is **one compiled compound mutant**, not 25 independent builds.
It removes the warning emissions/use constraints and real write-strings
qualification in Rust, fastbuilds all drivers, and is rejected for **25/25
selected effects (632 assertions)**. **29 negative source controls and 64
object-identity controls survive.** Exact source bytes and all six validated
binaries are restored in a `finally` block and verified by SHA-256. The ordinary
gates do not run this source-mutating experiment during CI.

## Design and alternative review

- **Lexical identity, not basename inference.** Label/typedef/parameter records
  belong to scopes; member/tag/typedef deprecation and unavailability follow the
  declared entity. Weak addresses, macros, explicit parentheses, side effects,
  volatile access and floating NaN semantics have explicit negative controls.
- **Callable contracts outside ABI identity.** Function types carry immutable,
  copy-on-write `Rc<CallableAttributes>` records. They propagate through typedefs,
  members, casts and returned callables but do not participate in structural
  equality or hashing. A separate global name table would lose shadow/cast
  identity; putting attributes into structural equality would contaminate type
  compatibility. Focused Eq/Hash/COW units and compiled `_Static_assert` controls
  reject both designs' failure modes. Redeclaration replacement reapplies merged
  attributes and updates linked visible symbols.
- **Actual qualifier semantics.** `-Wwrite-strings` changes element qualification,
  generic selection, conversions and mutation constraints. A warning-only shim
  would fail both compile-time generic selection and the executable O0/O1/O2
  controls. Quiet mode cannot erase qualification; positive pragmas begin at
  their own source offset rather than changing earlier literals. Width/signedness
  follows the target's wide-character type.
- **Shared warning policy.** New leaves use the existing registry for defaults,
  groups, explicit leaf overrides, levels, pragmas and promotion/demotion.
  Format=2 children and independent nonnull policies are tested. Type checking
  respects explicit callable casts and `-fno-builtin`; grammar/argument checking
  is shared by annotated and recognized library calls.
- **Avoid repeated chain scans.** Duplicated-condition chains use iterative hash
  buckets with structural collision checks. This is a complexity/design choice,
  not an asserted wall-time or runtime speed improvement.
- **Sparse diagnostic provenance.** Physical column resolution shares joined-line
  tables once per input and composes comment/splice maps. Encoding-prefix operand
  spelling origins travel separately through macro prescan/substitution; builtin
  `__LINE__` remains invocation-based. This avoids changing token text or guessing
  an origin by matching identifier spelling. Object-like `##` is now processed
  too. A general per-token expansion-note renderer remains outside this gate.

Pinned source research is in `source-manifest.json`: GCC master
`4e59197dddc31acbcfdc7c792ed2cfdc0763dee5` and LLVM main
`e07e5844c5e59e8c5d2336dddd284a2e7efb8947`, nine source files. The live compatibility
oracle is **GCC 16.2.0**, not git-HEAD source text. In particular the executed
array-tautology result prevailed over a git-HEAD exclusion. No source inspection
is presented as execution or as an independent reviewer's approval.

## Follow-ups and defects found during review

- K&R unused-parameter and discarded-call primary carets, and paste columns
  through `#line`, comments, splices, nested definitions and expanded/reordered
  arguments: **15 sources × four drivers = 60 primary-location checks**.
- Missing asm-goto template rejection and lexical label/typedef controls.
- WUR redeclaration metadata loss; adjusted-array sizeof duplicate warnings;
  unevaluated nonnull calls; fno-builtin memory/format controls; callable-attribute
  index/type/arity validation; positional-star wording; scanf scanset spelling;
  wide literal read-only diagnostics, including short wchar.
- The obsolete format/format_arg/nonnull ignored-attribute pins were removed only
  after real implementations and live effect tests existed. The gate now checks
  65 probes, two headers at four optimization levels, 62 remaining unsupported
  names and 32 ABI convention cells. Its Microsoft x64 scalar interop/unwind
  sentinel passes.
- The option ledger's pre-existing `-Wattributes` **Inert** classification was
  false: its fixture simply contained no attributed declaration. It now has a
  positive diagnostic and suppressed control. `-Wwrite-strings` is registered
  with an actual `_Generic` qualifier probe. Static class/probe pairing rejects
  reclassifying either observable effect as inert; dynamic tests still execute.
- Test-only record field initializers were repaired after metadata expansion.
  An incremental Rust unit build was SIGKILLed; the same fastbuild optimization
  profile with incremental disabled/debug=0 passed on this memory-constrained
  host. No warning suppression or test deletion was used.

## Hosted-CI root causes and bounded parsing repairs

- **Deep record clone:** the pre-repair head aborted on the existing named
  50,000-level record case; the preserved baseline returned a clean depth error.
  GDB stopped at recursive `TypeSpecifier` / `StructFieldDecl` cloning and
  located the root in `Parser::record_typedef_details`, before sema's depth guard.
  The parser only needs size, scalar-vector eligibility and struct classification,
  not a second owned record AST. Its cache now holds three small copied facts;
  exact unresolved layouts still defer to sema and lexical scopes restore the
  outer facts. Increasing the stack or lowering the accepted depth would mask
  the problem; neither was done. **14 robustness cases and all 18 parser-depth
  controls pass**, including the legal-depth floor. Five new cache units pin
  ownership, alias, pointer/function, overflow and deferred-local behavior.
- **Unchanged audit ratchet:** the new format routine and expanded expression
  dispatcher crossed the established size limits. The routines are split along
  policy, grammar, target-type and assignment-constraint boundaries. A parser
  `expect` call (not a Rust unwrap) now uses the shared closing-token recovery
  routine with its opening span. The ratchet is unchanged: hot panic-site
  census **93**, functions over 300 lines **232**, over 500 **96**. The entire
  13-part parameter-home/cross-ISA contract gate passes again.
- **Format operand arithmetic and grammar:** review found zero/out-of-range/
  huge operand numbers reaching unchecked prefix addition and misleading
  argument diagnostics. Range validation precedes checked arithmetic; a sparse
  position set is bounded by the actual format text, not its largest operand.
  Mixed dollar grammar, argument gaps and scanf pointer-gap exceptions follow
  the pinned GCC source design and executed **GCC 16.2.0** results. **52 added
  source assertions**, including four-target anchors, and five arithmetic/mode
  units pass. Three LCCC-only `%2147483647$d` va-format controls prove bounded
  warning/error/quiet behavior without intentionally exhausting the GCC oracle.
  Gap generation stops at the existing rendered-diagnostic cap plus sentinel;
  internal warning totals do not enumerate billions of invisible gap reports.
- **Final targeted units:** common **800**, parser **115**, preprocessor **151**,
  labels **7**, record correspondence **10**, format arguments **5** = **1,088**
  distinct tests. Lib Clippy passed with `-D warnings`. Negative diagnostic
  fixtures deliberately emit their expected diagnostics; there were no compiler
  build/Clippy warnings. This was not a full local CI run.

`engineering/evidence/backlog-50/ci-followups.json` retains GDB excerpts, failed
before/clean after verdicts, unchanged-ratchet results and hostile-format controls.
These repairs are additional follow-ups, not extra items in the selected 25.

## Executed validation and boundaries

- Fastbuild only, **4 GiB swap**, one Cargo job, denied Rust warnings.
- New gates: **510 + 552 + 223**, including **32 warning-policy object identities,
  32 baseline object identities, six host runtime cases, 90 precision files,
  and three bounded hostile-va-format controls**.
- Previous delivery: **312 language + 625 diagnostics + 752 semantic contracts**.
- **1,088 focused Rust units**, **26 ledger units**, four-target dynamic ledger,
  **88 CI parity units**, **668 mirrored commands / 67 invocation contracts**,
  and **20 backlog ratchet checks**.
- Targeted preprocessor gates: 1,346 feature-query checks, 538 query fuzz cases,
  367 operator-lifetime checks, capability probes, multiline-comment/splice and
  builtin-scope gates all pass. These are targeted gates, not full local CI.
- Expression/contract anchors compile for x86-64, i686, AArch64 and RISC-V. i686
  uses GCC `-m32`; ARM/RISC-V source warnings use the host GCC oracle. Additional
  policy/control rows are host-only. No unexecuted cross-runtime claim is made.
- Diagnostic gates compare primary verdict, text, severity and option labels;
  only the dedicated location gate checks primary file/line/column. They do not
  promise universal note/caret/rendering identity or a complete format language.
- No runtime optimization or vendor speed comparison is claimed. Exact local
  Clang 23.1.6 and ICX 2026.2 were not newly run, and nearby versions were not
  substituted. GDB was actually used for the record-clone crash (below).
  No objtool/pahole efficiency measurement is claimed for this diagnostic-only
  change; ABI identity and the existing unwind sentinel are executed evidence.

Machine-readable execution counts, per-item before/after anchors, binary/source
hashes and the compiled mutation summary are in
`engineering/evidence/backlog-50/final.json` and `compiled-mutation.json`.
Historical stage files are explicitly intermediate; `final.json` describes the
recorded implementation above. Later validation is in the linked red-team review.
Hosted current-head results are recorded separately.
