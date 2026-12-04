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
- The range proof agrees with an independent arithmetic-modulo exhaustive
  model over **110,700** small-domain predicate pairs. A focused **160-test sema
  run** also passed (before the final six-operator classifier adjustment); its
  ICE callback-count tests reject folding nonconstant controls at all.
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

A Callgrind 3.19.0 screen of the 256-term logical chain under `-Wlogical-op
-fsyntax-only` counted **2,168,221,802** instructions in the preserved compiler
and **14,380,680** after form-first/early-rejection changes. This screen preceded
the final classifier adjustment. It establishes the targeted hotspot, not a
universal compiler speedup, native-program speedup or oracle superiority.
Final-head paired profiles and hosted exact-trio results are recorded separately.

`check_frontend_scaling.py` adds a correctness-gated hosted measurement: identical
`-O1 -Wall -Wextra -Werror -fsyntax-only` inputs, 64/256/1024-term AND/OR chains,
two warmups, nine rotated repetitions, CPU affinity, medians and MAD. Its broad
4x-input/24x-time ceiling rejects the old cubic behavior without asserting
linearity. Native O0/O2 counterexamples execute with all three required oracles.
No missing/version-nearby compiler can enter this timing gate.

The repaired parent `77ea31a` CI completed **28 success / 3 conditional skips**.
Its IPA timing used GCC 16.2.0, Clang 23.1.6 and authenticated ICX 2026.2.1.
These results do not validate the new production changes. Local exact Clang/ICX
provisioning and artifact download are blocked by this sandbox's allowed-host
network boundary (TLS EOF after redirects / Intel access); no substitute was
used and no local exact-trio timing is claimed. The new-head hosted CI, including
the new scaling gate, is still the final acceptance requirement.

Current reproduction/workflow/mutation overrides now request **8 GiB**. Dated
4 GiB measurement records remain historical facts, not current instructions.
