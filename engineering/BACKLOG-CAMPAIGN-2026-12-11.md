# Backlog campaign selection — 2026-12-11

## Scope and selection method

This campaign is based on the checked-out `main` head `f7ce10d931957857f1876ad0422617391d7d44d6` (the local `main` and `origin/main` were equal; `git fetch origin main` confirmed no newer commit). The working branch remains `arena/c70d89b4-lccc`; branch changes are not allowed in this session.

For a reproducible initial shortlist, I considered backlog item headings **before** the later `## 16. Current-tree delta audit (2026-12-15, ...)` section, retained entries with an explicit backlog ROI score of at least 3.2, and sorted by descending score, then P0→P3, then item ID. There are 31 eligible entries; the first 30 are selected below. This uses the backlog's *prioritisation estimates*, not a claim that those values are current measurements or that an implementation will deliver a particular speedup. The current-tree gate/source shown in each row is the evidence anchor to re-run before changing or closing that item.

The repository contains an audit section dated 2026-12-15, after this campaign's 2026-12-11 selection cutoff. The date comparison explains why that section was excluded from the initial ranking; it is not a claim that the audit date is future relative to whoever later reads this file. The audit material and its alleged measurements were not used to rank or validate the 30 items. `TOOLCHAIN-01` is handled separately as an additional, independently reproduced current-tree inconsistency; its ROI score and narrative were not used. No item is considered complete merely because a listed gate exists or passes.

## Ranked 30-item shortlist

| # | Item | Backlog priority / ROI | Item-specific current-tree evidence anchor and next proof |
|---:|---|---:|---|
| 1 | GP-01 | P0 / 4.6 | `tests/regression/check_attribute_diagnostics.py` and `scripts/check_backlog_roi_dynamic.py`; remeasure the complete accepted/unimplemented attribute inventory and GCC 16.2 positive/negative diagnostics. |
| 2 | GP-22 | P0 / 4.5 | `scripts/option_effect_ledger.py`, `tests/regression/check_driver_option_contract.sh`; run the ledger against the fastbuild binary and review remaining accepted options, not just the protected priority subset. |
| 3 | MB-02 | P0 / 4.5 | `tests/linker/run_linker_tests.py`; enumerate BFD/LLD/mold option surfaces and prove effect/refusal for each remaining accepted option. |
| 4 | MB-20 | P1 / 4.5 | `scripts/callgrind_compiler.py` (paired compiler-work harness; `callgrind_ab.py` supplies pinned geometry/event parsing) and `src/backend/x86/codegen/peephole/`; compare matched compiler builds that emit byte-identical assembly over repeated, fixed-geometry profiles, then measure pinned native compile-time distributions separately before any cache/decode change. |
| 5 | GP-05 | P0 / 4.4 | `tests/regression/check_macro_parity.py`, `src/frontend/preprocessor/predefined_macros.rs`; re-run the target/dialect macro matrix and independently verify every remaining missing/extra spelling. |
| 6 | GP-02 | P0 / 4.2 | `tests/regression/check_ms_abi.sh`, `check_ms_abi_records.sh`, and `check_ms_abi_varargs.sh`; re-run both GCC→LCCC and LCCC→GCC cross-object signatures on supported x86 ABIs. |
| 7 | MB-04 | P0 / 4.2 | `tests/regression/check_pie_link_execution.sh` and `tests/linker/run_linker_tests.py`; verify default executable type, interpreter, build-id and explicit `-no-pie`/static controls. |
| 8 | GP-23 | P0 / 4.0 | `tests/regression/check_macro_parity.py` and `check_macro_parity.sh`; execute the full target/dialect matrix and mutation controls; gate health alone does not close GP-05's semantic inventory. |
| 9 | AU-02 | P1 / 4.0 | `tests/fuzz/mutate_frontend.py`, `tests/regression/check_malformed_define.sh`; run a bounded seeded hostile-input sweep, retain exact seed/command/result, and inspect whether nightly coverage is actually wired. |
| 10 | GP-09 | P1 / 4.0 | `tests/regression/check_warning_compat.py`; remeasure group expansion, pragma/promotion behavior and workload precision against GCC 16.2. |
| 11 | GP-18 | P1 / 3.9 | `scripts/check_intrinsic_arity.py`, `tests/regression/check_intrinsic_feature_gate.sh`; compare `__has_builtin` answers to lowering and test representative missing/overclaimed builtin families. |
| 12 | GP-17 | P0 / 3.8 | `tests/regression/check_asm_operand_diagnostics.sh`; rerun the constraint positive/refusal matrix for x86-64/i686 and execute accepted cases. |
| 13 | GP-03 | P1 / 3.8 | `tests/regression/check_gnu_retain_sections.py` and `src/backend/generation.rs`; inspect emitted section flags/names and prove retained objects survive `--gc-sections`. |
| 14 | GP-20 | P1 / 3.8 | `tests/regression/check_dwarf_delivery.py` and `check_dwarf_quality.py`; validate DIEs, locations and debugger-visible parameters/locals on bounded fixtures. |
| 15 | MB-10 | P1 / 3.8 | `tests/regression/check_dwarf_line_tables.py` and `check_dwarf_quality.py`; verify decoded rows/relocations and enumerate remaining line-program/DIE gaps. |
| 16 | GP-12 | P2 / 3.8 | `tests/regression/check_warning_compat.py` plus `src/frontend/sema/`; establish positive/negative cases for each missing warning family and measure false positives on the workload set. |
| 17 | GP-24 | P1 / 3.7 | `tests/workloads/` and `tests/benchmark/run_benchmarks.py`; inventory represented project idioms and require diagnostics plus output/runtime comparisons, not only successful builds. |
| 18 | AU-03 | P1 / 3.6 | `scripts/ci_local.sh` and `.github/workflows/ci.yml`; establish whether Miri/coverage is currently absent, then scope a small linker-support subset before adding a lane. |
| 19 | GP-04 | P1 / 3.6 | `tests/regression/check_attribute_diagnostics.py` and `check_ms_abi.sh`; check semantic codegen attributes separately from diagnostic-only attributes and keep unsupported contracts refused. |
| 20 | GP-11 | P1 / 3.6 | `tests/regression/check_warning_compat.py` and `src/frontend/sema/`; test the recorded `-Wuninitialized`/`-Wmaybe-uninitialized` gap with kernel/workload false-positive controls. |
| 21 | GP-13 | P1 / 3.6 | `tests/regression/check_driver_option_contract.sh`; confirm gcov flags are honestly refused (or implement the complete `.gcno`/`.gcda` path); do not count the PGO format as gcov. |
| 22 | MB-01 | P1 / 3.5 | `scripts/lccc_options_inventory.py --check` and `--discover`; refresh the option universe with value-taking forms and reclassify artifact-changing options. |
| 23 | GP-19 | P2 / 3.5 | `scripts/gen_x86_mflag_policy.py` and target feature-gate regressions; revalidate each accepted/refused `-m` flag and the emitted instruction boundary. |
| 24 | GP-07 | P1 / 3.4 | `tests/regression/check_c_digraphs.py` and `tests/regression/c23_ucn_named_escapes.c`; preserve digraph behavior while differentially testing UCN identifiers and invalid code points. |
| 25 | MB-12 | P1 / 3.4 | `tests/regression/check_warning_compat.py`; widen the current warning sample and measure lccc-only warnings on the benchmark/workload sources. |
| 26 | GP-10 | P2 / 3.4 | `tests/regression/check_warning_compat.py`; compare `-pedantic`/`-pedantic-errors` by ISO/GNU dialect and preserve extension acceptance in `gnu*` modes. |
| 27 | MB-11 | P2 / 3.3 | `tests/regression/check_c23_inventory.py`; retain the known `_BitInt` gap and add the exhaustive half-format proof before broad conformance claims. |
| 28 | MB-14 | P1 / 3.2 | `tests/linker/run_linker_tests.py`; target `--emit-relocs`, ELF32 `-r`, `common-page-size`, and print-option behavior with exact object/readelf controls. |
| 29 | AU-05 | P2 / 3.2 | `src/lib.rs` (`args()` ingestion and panic reporting) plus a process-level regression; distinguish ordinary diagnostics from ICEs without converting paths lossily. |
| 30 | GP-06 | P2 / 3.2 | `tests/regression/check_c23_inventory.py` and its `_BitInt` probes; keep the visible gap until width, conversions, layout, ABI and codegen are end-to-end tested. |

The next same-score item, GP-21 (P3 / 3.2), is not in this first 30 because the deterministic tie-break selects the P2 GP-06 first. It remains in the backlog and is not deleted.

## Additional scope

- **TOOLCHAIN-01 (extra, not counted in the 30):** independent source review confirmed that the manifest/Cargo policy says rolling stable/no MSRV while several checked-in build workflows selected Rust 1.99.1. The first campaign fix switches the Debian PR, PR red-team, opt-in kernel, and manual LLVM research build jobs to stable; refreshes the cache-publisher description and README policy; and adds a negative-control workflow-policy gate. Validation: `check_rust_toolchain_selector.sh` PASS (selector + bootstrap scenarios + 8 policy negative controls), `check_ci_workflow_shell.py` PASS (14 workflows), `tests.corpus.test_parallel_ci_layout` PASS (17 tests), and `check_toolchain_cache_freshness.py --offline` PASS (13 packages). Hosted checks are still required before closure.
- **MB-44 performance follow-through (unscored, additional):** this is the P0 runtime-gap workstream. Its old ratios are not current evidence. Establish a same-host, output-checked baseline on the available host before selecting an optimization; report CPU identity/affinity, compiler IDs, flags, sample distributions and architecture coverage. No performance timing or speedup claim has been made in this first tranche.

## Subsequent targeted checks (selection queue remains open)

Passing a sub-item gate is not closure of its parent backlog item; no shortlist item is declared complete here.

- `python3 scripts/check_backlog_roi.py --self-test` and `--json` both passed: 20/20 static ratchets, with all mutation controls caught. The live dynamic sweep passed 16/16 scoped probes (`MB-20/3`, `MB-01/1-2`, `MB-02/1-2`, `GP-22/5`, `GP-01/1`, `GP-23/1`, `GP-05/1`, `MB-12/1`, `GP-07/1`, `GP-08/1`, `GP-21/1`, `MB-13/1`, `SV-08/1`, `MB-04/3`) against the fastbuild compiler, GCC 16.2, and Clang 23.1.7. These are one contract each, not exhaustive validation of the 30.
- `check_lexer_extensions.sh` passed with GCC 16.2 and the fastbuild compiler. This supplements GP-07's lexer evidence; it does not replace the separate digraph, UCN inventory, or dialect gates.
- **GP-11 confirmed open.** On `int uninit(void) { int x; return x; }`, GCC 16.2 emits `[-Wuninitialized]` for `-Wuninitialized` (and `-Wall`) and makes `-Werror=uninitialized` fail. LCCC emits only its “tolerated but not implemented” option warning for `-Wuninitialized` / `-Wmaybe-uninitialized`; even `-Werror=uninitialized` exits 0, with no source diagnostic. Initialized and assigned-before-read controls are silent. The static warning registry has no uninitialized warning kind. This confirms a real diagnostics/option-contract gap, not an implementation plan; broader data-flow and false-positive fixtures are still needed.
- **AU-05 root cause reproduced, not fixed.** Passing an argv element containing byte `0xff` (both alone and after a valid argument) makes `std::env::args().collect()` in `src/lib.rs::compiler_main` panic in the standard library, then the wrapper labels it `ccc: internal error`; exit status is 1. The driver API and input list are `String`-based, so a lossless `args_os()` migration is wider than replacing the iterator. Any narrow mitigation must reject/report invalid text explicitly; do not use lossy conversion for paths. No change was made.
- **MB-20 profile follow-up decision: warranted, but the exploratory run is not an A/B.** The one-run Callgrind profile on `int_cmp_const_select_cross.c` highlighted peephole optimization and liveness; five pinned native runs had a 1.4214 s median (1.4089–1.4375 s). Callgrind used Valgrind 3.19.0 with auto-detected cache geometry, so its simulated Ir/cache events are not hardware counters or speedup. The current tree has a dedicated `scripts/callgrind_compiler.py` paired compiler-work harness; it pins geometry, alternates rounds, and requires byte-identical compiler output. Use it with a matched baseline/candidate pair, then report native compile-time distributions separately. No such pair or optimization change was available here, so no controlled follow-up or performance claim is recorded.

## Baseline and constraints

At campaign start, `scripts/check_backlog_roi.py --json` passed its existing 20/20 static ratchets and `scripts/audit_census.py --check` showed no metric growth. These are baseline health checks, not completion of the selected 30. No full local CI has been run; validation is targeted, and hosted CI for the current local diff remains outstanding.

The sandbox reports a two-vCPU KVM guest exposing an Intel Xeon Processor @ 2.60 GHz, 3.8 GiB RAM, AVX2 and AVX-512 feature flags, and an active 8 GiB swap file. Governor data is unavailable. This is not the user's physical 14700KF; results from this guest must not be labelled as that CPU's performance.

Toolchain constraints at campaign start: GCC 16.2.0 and Rust/Cargo 1.100.1 were provisioned previously; local Clang is 23.1.7, not the requested 23.1.8, and ICX 2026.2 has not been provisioned. Do not claim exact-trio or physical-host results until those gaps are closed or explicitly recorded as unavailable.
