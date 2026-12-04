# Backlog delivery plan — 25 bounded fixes

Screening base: merged PR #1227, `2ae633d6a20007b5ee5a83fe8b82784c116dc312`.
Rebased delivery base: `bad80023316a26da6496cd16d151f0eafb9ecc60`.
Status: all 25 bounded implementations and compiled mutation checks passed;
GitHub CI is the final delivery gate. Evidence: [`backlog-25 review`](../docs/reviews/backlog-25.md). The scope below is **25 concrete backlog
subtasks**, not 25 completed multi-week projects and not 25 passing old ratchets.
Parent projects remain open unless their full acceptance criteria are met.

Selection follows the backlog's trust/craft priorities: current reproductions,
observable missing behavior, bounded changes, and high confidence of regression
coverage. Initial probes were run against the saved production fastbuild binary
and exact GCC 16.2.0. Already-working `-Wmissing-prototypes`,
`-Wstrict-prototypes`, digraphs, and several driver queries are not counted as new
work. The old blanket descriptions of these features must be corrected when the
backlog is updated.

| # | Backlog source | Deliverable | Baseline failure / acceptance |
|---:|---|---|---|
| 1 | MB-11 remaining work 3; GP-08 | C90 `inline` keyword boundary | Strict C90 permits `inline` as an identifier; GNU89 and C99+ reserve it as a keyword, and GNU reserved aliases stay valid. |
| 2 | MB-11 remaining work 3; GP-08 | C90 `restrict` keyword boundary | Strict and GNU C90 permit `restrict` as an identifier; C99+ reserves it, and GNU reserved aliases stay valid. |
| 3 | MB-11 remaining work 3; GP-08 | C11 UTF-8 string-prefix boundary | Strict pre-C11 and GNU89 modes must not turn `u8` + string into a prefixed literal; GNU99+, modern strict modes and token pasting tested. |
| 4 | MB-11 remaining work 3; GP-08 | Strict C90 line-comment rejection | Diagnose actual source comments, not `//` inside literals; preprocessing/include boundaries covered. |
| 5 | GP-12; MB-12 | `-Wshadow` | Diagnose shadowed objects/parameters without rejecting valid redeclarations; explicit controls and scope tested. |
| 6 | GP-12 | `-Woverflow` | Diagnose value-changing implicit constant integer conversions, preserve explicit casts and in-range values. |
| 7 | GP-12 | `-Wconversion` | Diagnose potentially value-changing implicit arithmetic conversions; ranges, constants, boolean/narrowed expressions and suppression covered. |
| 8 | GP-12 | `-Wsign-conversion` | Diagnose implicit signedness changes with separate severity/precedence and safe-value controls. |
| 9 | GP-12 | `-Wswitch` | Diagnose uncovered enum values when no default handles the switch; nested switches and aliases tested. |
| 10 | GP-12 | `-Wswitch-enum` | Diagnose uncovered enumerators even with a default; do not double-report when both leaves are enabled. |
| 11 | GP-12 | `-Wcast-qual` | Diagnose explicit qualifier-dropping pointer casts; nested pointer qualification and safe casts tested. |
| 12 | MB-12 step 2 | `-Wunused-function` | Unreferenced internal definitions, with inline/used/unused/address-taken/redeclaration controls. |
| 13 | MB-12 step 2 | `-Wunused-parameter` | Unreferenced named parameters, respecting references, `(void)`, attributes, prototypes and nested scopes. |
| 14 | GP-04; GP-12 | Deprecated declaration use | Implement function/object-use diagnostics and message propagation; suppression, redeclaration and scope controls. |
| 15 | GP-04 | Unavailable declaration use | Hard error on forbidden function/object references, with message and valid declaration-only controls. |
| 16 | GP-04; MB-12 | Ignored `warn_unused_result` calls | Diagnose discarded results without warning on consumed calls or ordinary functions. |
| 17 | GP-04(a) | `strub` contract honesty | Refuse unsupported stack-scrubbing semantics by name instead of emitting an ordinary function. |
| 18 | GP-04 | `hardbool` representation honesty | Refuse unsupported hardened boolean representation instead of silently using a plain integer. |
| 19 | GP-04(a) | `ms_hook_prologue` contract honesty | Refuse the unsupported patchable prologue by name; no ordinary code advertised as honoring it. |
| 20 | GP-04 | `musttail` contract honesty | Refuse an unsupported guaranteed-tail-call request instead of silently losing the guarantee. |
| 21 | MB-01 | `-fstack-reuse=` artifact contract | Classify requested modes explicitly; refuse modes not honored, validate values, test strict and normal modes. |
| 22 | MB-01 | `-fzero-init-padding-bits=` artifact contract | Refuse unsupported padding-zeroing requests with a named diagnostic and validate values. |
| 23 | MB-01 | `-fvtable-verify=` artifact contract | Explicit policy for enabled/disabled modes instead of tolerated unimplemented instrumentation. |
| 24 | MB-02; MB-14 residual 4 | Real `--print-gc-sections` | Emit deterministic actual discarded-section diagnostics for supported linker paths; no fabricated report when GC is off. |
| 25 | GP-21 | Configured-target `-dumpmachine` | Fix the current early-query target shadowing: `-m32` changes active multilib queries, not the configured target triple. |

## Completion rules

- Each counted item must have an observed before failure, a tested after effect,
  and negative controls. No old pass is renamed into a new improvement.
- Prefer common semantic/diagnostic infrastructure over parallel tables; no
  accepted ABI/security promise without its implementation or explicit refusal.
- Differential GCC 16.2 is authoritative for GCC-compatible diagnostics. Other
  exact vendor versions are independently identified; no silent version swaps.
- Local validation is targeted only, as requested. GitHub CI is the final gate.
  Build LCCC/lccc-ld only with fastbuild, explicit `LCCC_SWAP_SIZE=4G`, one job.
- Keep the backlog's parent acceptance criteria intact. Update `backlog.md` with
  completed subtask removals and truthful residual scope, not a blanket closure.
- Push validated batches promptly on the existing session branch; keep checked
  `ms178-1.patch` snapshots. Open the new PR after the implementation is ready.
