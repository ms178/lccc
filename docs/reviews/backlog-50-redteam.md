# Follow-up red-team review: converted ranges and frontend scaling

This extends PR #1230's 25 bounded effects; it does not count new backlog items
or complete MB-12/GP-09/GP-04/GP-12. The earlier implementation/mutation matrix
in `backlog-50.md` remains historical evidence for its recorded revision.

## Reproduced defects and design

- **Signed/unsigned range warnings were unsound.** The preserved `77ea31a`
  fastbuild warns that `x < 1U || x > -1` is always true. `x = -2` disproves it.
  Each comparison now uses its own promoted/common type. The bounded proof
  handles the unsigned wrap discontinuity, `_Bool` and bit-field domains using
  at most 16 stack-held probes, not three heap vectors. Unsupported 128-bit
  domains are declined rather than truncated. GCC's conservative spelling
  policy remains separate from the mathematical proof; stronger proofs are not
  automatically broader warnings.
- **Operator classification lost a GCC diagnostic.** `BinOp::is_comparison`
  includes logical operators. Range predicates need exactly the six relational/
  equality operators; conflating these also suppressed GCC's non-boolean-mask
  warning for `(x && y) && 8`. Both conjunction/disjunction controls now match.
- **A pre-existing ICE query repeatedly folded runtime prefixes.** `IceChecker`
  asked for values before rejecting nonconstant forms in logical/conditional/
  choose-expression controls. Form checks now precede value requests; required
  form checks on unevaluated operands and value checks on evaluated ones remain.
  This avoids adding a scope/evaluation-state-sensitive global cache.
- **Warning-only work is pruned before walking subtrees.** Shape equality comes
  before side-effect/constant scans, irrelevant boolean-context shapes do not
  enter constant evaluation, and structural equality allocates its worklist
  only for matching non-leaf shapes. Volatile/side-effect controls remain live.

## Executed local checks

All compiler/linker builds use **fastbuild, one Cargo job and active 8 GiB swap**.
No full local CI suite was run.

- **1,648 expression + 552 contract + 223 follow-up checks pass**. The expression
  gate adds 284 signedness/endpoint/bit-field cases on each of four drivers and
  two host logical-mask controls. ARM/RISC-V are compile/diagnostic checks, not
  an assertion of cross-runtime execution.
- The preserved compiler fails **231** of the expanded expression checks;
  all of these newly exposed deficits pass after the repair (58 host, 61 i686,
  56 AArch64 and 56 RISC-V). Existing controls were not deleted.
- The range proof agrees with an independent arithmetic-modulo exhaustive
  model over **110,700** small-domain predicate pairs. The final focused
  **160-test sema run** passes. ICE callback-count tests reject folding
  nonconstant controls at all.
- A new **compiled implementation mutation** restores the old ICE body and
  drops unsigned conversion in the real range module, retaining the new tests:
  **four fail, 156 controls pass**. Exact source bytes are restored; rebuilding
  and rerunning restores **160/160**. Separately the selected-effect compound
  mutant still kills **25/25 effects through 851 assertions**, preserving 29
  source controls and 64 artifact identities. This is not 25 independent builds.
- **2,420 GCC division/constant-arm comparisons**, 14 deep-nesting cases and
  18 parser-depth controls pass. The sema-constraint shell gate passes.
- **64 object-identity controls**, six host runtime controls and 90 precision
  translation units are included in the 223 follow-up checks, not extra counts.
- Fastbuild and lib Clippy with `-D warnings` pass. The unchanged census holds:
  hot panic sites 93, >300-line functions 232, >500-line functions 96.
- Exact-trio preflight units 9/9, frontend-measurement refusal/accounting units
  6/6, workflow-layout units 15/15 and mocked swap units 7/7 pass. CI/local
  parity is **669 commands / 67 invocation contracts**.

## Measurement scope and remaining acceptance

Final-code Callgrind 3.19.0 profiles on the local Intel Xeon VM:

| Terms | Explicit `-Wlogical-op`: before → after instructions | `-Wall -Wextra -Werror`: before → after instructions |
|---:|---:|---:|
| 64 | 44,750,964 → 6,506,733 | 37,565,319 → 6,707,403 |
| 128 | 290,444,299 → 8,955,732 | 261,047,422 → 9,332,729 |
| 256 | 2,168,222,814 → 14,449,030 | 2,049,285,587 → 15,192,878 |

These compile with `-fsyntax-only`; the compiler itself is fastbuild. The
preserved baseline copy has debug sections stripped. This measures instrumented
compiler work, **not native elapsed time, generated-program speed, or universal
linearity**. The 256-term explicit-warning case uses 99.33% fewer instructions.
The earlier screen (2,168,221,802 → 14,380,680) was intermediate, not the final
binary measurement.

The alternatives considered were scope/evaluation-state memoization, broader
unsigned-domain proofs as warnings, and eager scans. Form-first rejection avoids
new retained state. Fixed-capacity domain probes replace range-sized iteration
and three vectors; GCC precision guards keep valid mathematical equivalences
from becoming excess warnings. The 284-case live matrix caught overly broad
proof-to-warning mappings before publication. No unmeasured cache design is
claimed faster, and no proof claims every compiler function is optimal.

`check_frontend_scaling.py` adds a correctness-gated hosted measurement: identical
`-O1 -Wall -Wextra -Werror -fsyntax-only` inputs, 64/256/1024-term AND/OR chains,
two warmups, nine rotated repetitions, CPU affinity, medians and MAD. Its broad
4x-input/24x-time ceiling rejects the old cubic behavior without asserting
linearity. Native O0/O2 counterexamples execute with all three required oracles.
No missing/version-nearby compiler can enter this timing gate.

The new **code head `c4ad7530e9b8`** passed the exact-trio IPA/scaling job
[145374670462](https://github.com/ms178/lccc/actions/runs/47428300780/job/145374670462).
The host was an Intel Xeon 6975P-C, pinned to CPU 0. GCC **16.2.0**, Clang
**23.1.6** and freshly authenticated Intel **2026.2.1** all executed, including
**eight O0/O2 native value controls**. No timing/correctness leg was skipped.

| Source | Terms | LCCC median ms | GCC median ms | Clang median ms | ICX median ms |
|---|---:|---:|---:|---:|---:|
| AND | 64 | 3.507 | 6.514 | 7.339 | 11.581 |
| AND | 256 | 4.284 | 7.026 | 7.724 | 12.068 |
| AND | 1024 | 9.314 | 9.189 | 9.347 | 14.180 |
| OR | 64 | 3.511 | 6.491 | 7.392 | 11.717 |
| OR | 256 | 4.268 | 6.844 | 7.705 | 12.036 |
| OR | 1024 | 9.602 | 8.715 | 9.346 | 14.216 |

Nine rotated samples, two warmups; MAD and exact identities are in
`engineering/evidence/backlog-50/redteam.json`. LCCC's 4x-input time ratios are
**2.174x AND / 2.250x OR**. These are short frontend cases with startup costs,
not a general speed ranking: at 1024 terms GCC is faster in both rows.

The earlier `77ea31a` CI completed **28 success / 3 conditional skips**, with
**91 notice / zero warning / zero failure annotations**. At this record's
capture, code head `c4ad753` has **29 successes, five explicit conditional skips
and one ongoing research job**, with no failed check. This is not a prediction
that the later evidence-head CI is green; the final check/annotation audit is
posted on PR #1230 after that head completes.

Local exact Clang/ICX provisioning and artifact download are blocked by the
sandbox's allowed-host network boundary (TLS EOF after redirects / Intel
access). No substitute was used, and no local exact-trio timing is claimed.
Local native counterexamples also pass with the before/candidate/GCC binaries
at O0/O2. GDB 18.1 stops at `a(x=-2147483648)`, displays the argument and caller,
then exits normally. Objtool/pahole are unavailable locally; no new ABI-layout
optimization or inspection with those tools is claimed.

Current reproduction/workflow/mutation overrides now request **8 GiB**. Dated
4 GiB measurement records remain historical facts, not current instructions.

The durable red-team evidence records source/binary/log hashes, the two compiled
mutation experiments, final profiles, live-oracle before/after identities and
hosted exact-version observations. Latest GCC/LLVM source research is pinned
there separately from executed release-oracle evidence. The one formatting
failure on `cfc5487` was fixed by module ordering in `c4ad753`; gates were not
weakened or skipped to make it pass.

## Subsequent boolean-domain correction

The final review found two more bounded defects in effects **8 and 9**, not
additional selected items. The earlier results above keep their original
code-head identity; the following evidence is in
`engineering/evidence/backlog-50/boolean-domains.json`.

- For `_Bool x`, `x > 0xffffffffffffffffULL` was diagnosed as **always true**
  with constant `-1`. GCC 16.2 correctly reports **always false** and the
  unsigned value `18446744073709551615`. The warning had interpreted an
  `IrConst` signed carrier without its C type; unsigned 128-bit values and
  wide-value spelling were affected too.
- GNU vector comparisons yield **zero/all-ones masks**, not scalar zero/one.
  Treating their AST comparison operator as a boolean proof invented
  `-Wbool-compare` and `-Wbool-operation` diagnostics on valid vector code.
- The correction reuses the existing conversion-warning typed integer model
  and GCC formatter, rather than changing every raw integer warning helper.
  Zero and one survive integer promotions/common types; typed signed/unsigned
  comparisons therefore cover the complete scalar boolean domain without a
  range allocation or new cache. Formatting occurs only for a proved warning.
  Boolean classification now also requires a scalar integer result. Unrelated
  unary operators bypass that type query.

**3,940 expression + 552 contract + 223 follow-up checks pass: 4,715 total.**
The 2,292 additional checks include 2,016 scalar cases over four drivers, 180
host-only explicit `__int128` cases, 72 vector controls and 24 other-type
controls. All six comparison operators, both operand orders, `_Bool`, scalar
comparison results, logical-not, zero/one, signed/unsigned endpoints and LP64/
ILP32 distinctions are covered. GCC i686 does not support `__int128`; no such
cross execution is claimed. The preserved `e8e6f83` compiler fails **900** of
these expanded item-8/9 checks (1,475/2,375 pass).

A fresh **compiled two-substitution implementation mutant** drops typed
constant interpretation and restores the AST-only boolean classifier. It fails
**828 checks**, while **1,547 controls pass**, including all 83 existing item-8/9
controls and 288 zero/one cases. All 223 follow-up checks, including 64 object
identity controls, still pass under the mutant. Exact source bytes and all six
production binaries are restored and SHA-256 verified; rebuilding is identical.
This is one compound experiment, not two independent builds or extra items.

The restored **160 sema units** pass, including the 110,700-pair range model.
Full rustfmt, lib Clippy `-D warnings`, the unchanged census, backlog self-test
and 669-command/67-contract parity pass. No full local CI was run. An
intermediate disk-headroom advisory was resolved by reclaiming only idle
generated incremental caches; final fastbuild confirmation has no warning.

Fresh e8-before/current Callgrind comparisons retain the frontend scaling
repair. At 256 terms: **14,457,190 → 14,445,429** instructions with explicit
`-Wlogical-op`, and **15,199,209 → 15,224,218** with the common warning flags.
All measured ratios across 64/128/256 terms differ by less than **0.17%**.
These are bounded whole-compiler instruction counts, including startup/path
work, not an isolated attribution, native-time speedup or equivalence proof.

The prior `e8e6f83` CI ultimately completed **30 successes / 5 conditional
skips / 143 notices / 0 warnings / 0 failures**. That complete prior-head audit
**does not validate this subsequent correction**. Final-head acceptance is
posted on PR #1230 only after the corrected head's hosted checks complete.
