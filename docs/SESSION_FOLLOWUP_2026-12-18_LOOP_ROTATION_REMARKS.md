# Loop-rotation diagnostics follow-up — 2026-12-18

## Scope and source review

Audited LLVM PRs [#253571](https://github.com/llvm/llvm-project/pull/253571) and [#253667](https://github.com/llvm/llvm-project/pull/253667), including the complete #253571 diff (API plumbing, missed-remark gates, YAML/text tests, silent-mode tests) and #253667 implementation and tests. Reviewed the corresponding LCCC `src/passes/loop_rotate.rs`, pipeline integration in `src/passes/mod.rs`, and existing rotation design/performance notes in `docs/optimization-passes.md` and `docs/SESSION_FOLLOWUP_S21_LOOP_ROTATION.md`.

## Fair assessment of the LLVM design

The LLVM change is useful and intentionally scoped: it names one major refusal (header-size limit), gives an actionable threshold hint, and reports a successful rotation at the test's source location. Its tests cover text and YAML, no-op output equivalence, disabled/minimal reporting, debug-location fallback, and a tuned threshold.

Red-team risks / limitations to avoid copying:

1. **The missed reason is only one refusal class.** A caller may see no remark for legality, absent preheader/dedicated exits, profitability, or transformations suppressed by mode. A silent absence is ambiguous.
2. **A threshold hint is not a performance recommendation.** Raising the cap says only that the current gate would be crossed. It does not establish legality under a different configuration, profitability, reduced runtime, or acceptable code size. LCCC must not present an unqualified “do this” recommendation.
3. **Header instruction count is a proxy, not a cost model.** It misses target instruction expansion, profile frequency, register pressure, code size, and downstream pass interactions. LCCC's measured rotate/hoist/compare profitability policy is stronger and should remain authoritative.
4. **Successful remarks can be noisy.** Rotation can occur in nested loops and repeated pipeline stages. Logging once per decision is useful; one line per internal block mutation is not.
5. **Debug locations can be absent or misleading after cloning.** Diagnostics must degrade gracefully and remain independent of source information; block labels/function names provide a fallback.
6. **Instrumentation must not perturb optimization.** Reporting must be gated and observational only; no analysis, plan, clone, or output change should depend on whether diagnostics are enabled.

## Alternatives weighed

| Design | Advantages | Costs / risks | Judgment |
|---|---|---|---|
| LLVM-style pass remarks + configurable header cap | Familiar, machine-readable, easy to consume | Adds option/API surface; threshold hint may be mistaken for a profitable recommendation; reports only narrow subset | Do not transplant directly |
| Always-on diagnostic stream | Complete observability | Build-log spam, runtime/output stability concerns | Reject |
| Keep LCCC's `CCC_DEBUG_LOOP_ROTATE=1` decision trace and fill its default-policy visibility gap | No new CLI/API, already reports concrete refusal reasons and accepted rotations, zero output by default, preserves measured policy | Text is currently a debug channel rather than stable structured schema | Best low-risk step now; structured format can be designed separately if a consumer is identified |
| Stable JSON/YAML decision protocol | Strong automation and durable fields | Schema/versioning, source spans, buffering, output destination, compatibility and test burden; premature without a consumer | Follow-up research, not justified in this change |

## Implemented

The profitability preflight previously built `Shape` with diagnostics disabled. That meant ordinary/default `Profit` mode could hide the precise structural reason a loop was ineligible, even while the later transformation path had detailed refusal traces. It now uses the already-resolved opt-in debug setting and reports the positive-but-not-profitable classification (“no guarded LICM, memory-promotion, or loop-carried-forwarding opportunity”). The existing `plan_rotation` refusal vocabulary remains the source of truth for structural constraints, and the existing post-transform trial remains the source of truth for profitability. No header-size threshold hint was added: LCCC's default policy tests real downstream motion on a cloned function rather than treating a fixed instruction count as advice.

Red-team performance correction: initially moving legality analysis before the cheap guarded-motion filter would have added work in the normal path. The final code preserves the original short circuit whenever diagnostics are disabled (`!has_hoist && !debug`), and performs the extra legality check only in explicitly requested debug mode. Thus default candidates incur no additional legality traversal; normal diagnostic overhead is limited to the existing thread-local flag check. In debug mode only, each candidate loop may run `plan_rotation` once to produce complete refusal context. Formatting and stderr output remain lazy and gated. Candidate selection, transform order, and generated code are unchanged.

## Validation and limits

- Tooling was recovered from the repository's hash-verified `harness-cache-9` release cache (Rust 1.99.1, GCC 16.2.0, Clang 23.1.7, GDB 18.1, binutils 2.47). The provisioned 8 GiB swap file was confirmed active in `/proc/swaps`.
- `scripts/build_lccc_fast.sh`: passed; fastbuild profile, `-O1`, one build job under the memory policy, no compiler warnings in the build output.
- Focused `cargo test --profile fastbuild --lib passes::loop_rotate::tests -- --nocapture`: passed, 37/37 tests.
- `tests/regression/check_loop_rotate_profit.sh`: initially failed because its former “no trace” expectation contradicted the intentional new actionable diagnostic. Updated that regression to assert the specific no-opportunity explanation; rerun passed, including comparisons proving generated assembly is unchanged for the rotation-off/default plain-loop controls.
- `git diff --check`: passed.
- The prior full `ci_local.sh --fast` attempt remains a historical failure due to missing tools at that time; it was not rerun, per targeted-validation-only instruction. No assertion that all CI gates pass. GitHub CI status is to be checked after pushing.
- Hardware PMU/performance claims are intentionally absent. This is a diagnostics-only change; the targeted codegen regression exercises output parity, not runtime speedups. GDB/objtool/pahole are not relevant to the changed Rust-level diagnostic path; no binary-layout or kernel-object claim is made.

## Follow-up backlog and runtime evidence

1. **Runtime remains the objective.** A paired screen on 15 and 31 samples using six representative hot kernels and six candidate-heavy kernels found no reliable broad runtime benefit from switching the whole rotation pass on/off (geomean about 1.00x). Retained raw results, compiler commands, and caveats are in `engineering/evidence/2026-12-18-loop-rotation-runtime/`. This is a VM Xeon screening result, not an i7-14700KF conclusion; PMU `perf` is absent.
2. Do not relax the profitability filter, rotate memory-dependent headers, or pursue blanket rotation based on these data. The full-off arm changes more than one rotation site, and its observed small per-kernel deltas are not causal evidence. Use a future per-site A/B plus hot-loop-only timing, then PMU counters on Raptor Lake.
3. The known hot byte-walk opportunity should be tested as a loop unroll/vectorization experiment, not as memory-header rotation; prior controlled evidence in `SESSION_FOLLOWUP_S21_LOOP_ROTATION.md` shows rotation there regressed by 15.9%.
4. The diagnostic follow-up is complete for the current patch: `tests/regression/check_loop_rotate_profit.sh` checks actionable opt-in reporting and default silence. A stable machine-readable diagnostics protocol remains unjustified without a consumer and does not itself improve runtime.
5. Source-build, focused unit, formatting, profit regression and full PR CI have now passed on the session branch; continue to keep diagnostics observational and never represent them as a performance optimization.
