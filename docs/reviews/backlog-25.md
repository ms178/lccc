# Backlog delivery: 25 bounded trust and diagnostic fixes

## Scope and disposition

The [selection plan](../../engineering/backlog-25-plan.md) contains **25 new,
bounded backlog subitems**, not 25 whole roadmap programmes. All 25 have a
reproduced missing effect, a passing effect gate, negative controls and a killed
compiled implementation mutation. The parent programmes remain open in the
root `backlog.md`. GitHub CI is the final merge gate; this report does not
substitute local checks for it.

- Screening base: `2ae633d6a20007b5ee5a83fe8b82784c116dc312` (merged #1227).
- Rebased delivery base: `bad80023316a26da6496cd16d151f0eafb9ecc60` (includes #1228).
- Before compiler SHA-256: `5439c10d208a806093c86f2ff9a9e134fb841cf488c80dbd24588a9092b372c4`.
- Compiled-mutation control compiler SHA-256: `85820ee03829c7f5c3592816263d246ac4db9cded4750533ae3eb45c19d3df18`.
- Final restored/rebuilt compiler SHA-256: `7d6f4cf0dd0ec6694dcd50106feef576547617a6fe6f3c587e2aa0fcaed53227`; [all four effect gates rerun](../../engineering/evidence/backlog-25/final-validation.json).
- Normative diagnostic oracle: **GCC 16.2.0**, actually executed; GNU ld is the
  native GC-report oracle. This is not a performance-comparison campaign.

Machine-readable [before/after evidence](../../engineering/evidence/backlog-25/before-after.json)
contains one reproduced failure per item and the per-item check counts. The old
compiler had no saved AArch64/RISC-V companions; that limitation is recorded,
not counted as a pass. Current and compiled-mutant gates build all four targets.
Before/after row sets grew during review, so their totals are **not** a conformance
percentage.

## The 25 changes

The last column counts assertions killed by the **single compound implementation
mutant**, not independent mutation builds or additional backlog items.

| # | Delivered contract / original defect | Parent | Mutant failures |
|---:|---|---|---:|
| 1 | `inline` was reserved even as a valid C90 identifier; actual revision now controls it, preserving GNU89 and reserved aliases | MB-11 / GP-08 | 3 |
| 2 | `restrict` was reserved in C90/GNU90; it is now an identifier until C99 | MB-11 / GP-08 | 4 |
| 3 | UTF string prefixes were accepted too early; lexer, macro expansion and token pasting now share the C11/GNU99 boundary | MB-11 / GP-08 | 37 |
| 4 | Strict C90 silently accepted active ordinary line comments; it now diagnoses them with include/line provenance and contextual exemptions | MB-11 / GP-08 | 8 |
| 5 | `-Wshadow` produced no source diagnostic; scoped objects, parameters, typedefs, enumerators and callable shadows now diagnose | GP-12 / MB-12 | 17 |
| 6 | `-Woverflow` missed implicit constant integer conversion loss; range/sign-aware classification now diagnoses it | GP-12 | 33 |
| 7 | `-Wconversion` missed narrowing arithmetic; assignments, initializers, arguments, returns, conditional and compound expressions now diagnose | GP-12 | 83 |
| 8 | `-Wsign-conversion` had no effect; it now independently diagnoses sign changes and obeys child-option specificity | GP-12 | 18 |
| 9 | `-Wswitch` missed uncovered enum values without a default; lexical coverage now reports them | GP-12 | 19 |
| 10 | `-Wswitch-enum` missed omissions with a default; independent control and nonduplicating precedence now work | GP-12 | 10 |
| 11 | `-Wcast-qual` missed discarded qualifiers and unsafe deep additions; nested pointer checks now diagnose | GP-12 | 17 |
| 12 | Unreferenced internal function definitions were silent; static/inline/used/address-taken/alias/redeclaration distinctions now work | MB-12 | 16 |
| 13 | Unreferenced named parameters were silent; definition-only tracking, VLA bounds, attributes and group conjunction now work | MB-12 | 20 |
| 14 | Deprecated ordinary function/object references were silent; bound declaration messages now reach uses | GP-04 / GP-12 | 32 |
| 15 | Unavailable ordinary function/object references compiled; uses now hard-error, even under `-w` and in `sizeof` | GP-04 | 23 |
| 16 | Discarded `warn_unused_result` calls were silent; named callables and function typedefs now carry the result contract | GP-04 / MB-12 | 32 |
| 17 | `strub` silently emitted ordinary code; unsupported stack-scrubbing semantics now refuse by name | GP-04 | 128 |
| 18 | `hardbool` silently used an ordinary integer; unsupported hardened representation now refuses | GP-04 | 128 |
| 19 | `ms_hook_prologue` silently emitted an ordinary entry; unsupported patchable-prologue semantics now refuse | GP-04 | 128 |
| 20 | `musttail` silently lost its guarantee; unsupported GNU guaranteed-tail-call requests now refuse | GP-04 | 128 |
| 21 | Explicit `-fstack-reuse=` policies were tolerated despite no implementation; valid modes now refuse and malformed values error | MB-01 | 24 |
| 22 | Explicit `-fzero-init-padding-bits=` policies were ignored; valid modes now refuse and malformed values error | MB-01 | 24 |
| 23 | Enabled `-fvtable-verify=` was ignored; enabled modes now refuse, `none` is explicitly inert with byte-identical ELF controls | MB-01 | 16 |
| 24 | `--print-gc-sections` reported no real sweep events; supported linkers now report actual removals deterministically | MB-02 / MB-14 | 8 |
| 25 | `-m32` changed `-dumpmachine`; the configured triple is now independent of active multilib queries and option order | GP-21 | 3 |

Refusal is an **honesty fix**, not an implementation of the refused security,
ABI or code-generation semantics. Existing working VLA/prototype warnings,
digraphs and other driver queries were screened out and are not counted.
`-Wfloat-conversion` is supporting infrastructure for items 7/8, not a 26th item.

## Design and review findings

### Lexical ownership rather than basename matching

Declaration-use records live in the ordinary-identifier scopes. Attributes merge
for the same linked entity, including a block `extern` that subsequently leaves
scope, but neither the name nor its attributes leak into an unrelated local
shadow. A nearest symbol without metadata stops lookup. Parameter lists,
comma declarators, nested definitions and initializer declarations save/restore
their owners independently. Function-type result attributes propagate through
named typedef chains without copying a typedef's own deprecated annotation onto
an unrelated object.

A translation-unit-wide `name -> attributes` table was rejected: it warns on the
wrong entity after shadowing. Reusing unused-variable state unchanged was also
wrong: `(void)(x=1)` consumes a variable value, whereas `(void)f()` does not satisfy
`warn_unused_result`. The existing layout/unused gate caught that interaction;
separate discarded-call state fixed it without relaxing the old assertion.

### Conversion and switch diagnostics

Integer diagnostics normalize typed constants through signed/unsigned 128-bit
ranges. Ordinary `const` objects are not treated as language constants in runtime
conversions; static-initializer folding is a separate context, matching measured
GCC behavior. Boolean results, widening casts, masks, safe constants, explicit
casts and arithmetic-only cases are controls. Float/sign children retain
specificity when their `-Wconversion` parent is enabled or promoted.

Switch coverage is collected during the lexical walk, not a later AST scan that
could resolve case constants in the wrong scope. Nested function/switch state is
isolated. Sorted, merged case intervals avoid enumerator-by-label quadratic
searches; aliases, ranges, default labels, constant controls and unused
enumerators are tested. `-Wswitch` takes precedence without duplicate messages.

Research used five exact GCC 16.2 source files at
`78d4ac73dd391005b895a6148cd9831e28e1208b`; the
[manifest](../../engineering/evidence/backlog-25/gcc-source-manifest.json) records
URLs, blob identities and SHA-256. The review covered C declaration/type checks,
conversion warnings, switch coverage and attribute rules, **not** an exhaustive
GCC/LLVM audit or an independent third-party approval.

### GC reports and the additional data-section defect

Reports come from the actual GC sweep, before unrelated COMDAT/ICF exclusions,
in input/section order. Retained sections, script `KEEP`, archives, disable
precedence and `--fatal-warnings` are checked. Unswept shared/RISC-V/i686-userspace
combinations refuse rather than fabricate diagnostics; x86 native/script and
AArch64 executable paths have effect tests.

This exposed a separate `-fdata-sections` defect: the shared emitter did not
consume the option. The fix preserves explicit sections, TLS, COMMON, retained
objects and PIC relocatable readonly data. The same ELF gate on the old native/
i686 binaries failed **44 of 256** checks; the final four-target plus GCC64/32
gate passed **384/384**. This additional correction is **not a substitute** for
any of the 25 selected items.

## Executed validation

All compiler/linker builds used `fastbuild`, one job, `-D warnings` and explicit
`LCCC_SWAP_SIZE=4G`. No full local CI suite was run.

| Targeted gate | Result |
|---|---|
| Revision boundaries and configured-target queries | 312/312 |
| New diagnostics: live oracle, 220 independently pinned review cases, policy and four-target controls | 625/625 |
| Attribute/option contracts, strict/normal modes, four targets, disabled-mode ELF identity | 752/752 |
| Real GC events, ELF effects and deterministic output | 14/14 |
| Shared data-section emitter | 384 ELF checks, 0 failures |
| Existing C23, standard diagnostic/DWARF and digraph gates | PASS; declared `_BitInt` gaps retained |
| Existing core warning matrix | 33 leaves, 428 cells; exact message/severity/label checks |
| Existing attribute gate | 62 probes, 8 header/optimization controls, 65 ignored-inventory names, 32 ABI cells |
| Existing warning-precedence umbrella | PASS, including 602 diagnostic-pragma, 697 include-path, 1,108 date/time, 2,940 layout/unused and 720 enum-conversion checks |
| Option-effect ledger / generated inventory | 30 rows / 16 probes / 8 priority options PASS; 64-row document regenerated |
| Focused Rust tests: diagnostic engine / symbol table / dialect / parser / preprocessor | 19 / 5 / 3 / 110 / 151 passed |
| Existing backlog structure/mutation ratchet | 20/20; self-test 0 failures |

The benchmark-source warning precision sweep ran 87 programs, with **3 existing
compile divergences skipped and 7 GCC-only known-gap lines retained**. This is
not a corpus-wide zero-gap claim. The existing enum ABI gate explicitly reported
ICX 2026.2 unavailable; no unavailable oracle is counted as a pass. No runtime
performance comparison, native cross-target speed, GDB, objtool or pahole result
is claimed for this diagnostic delivery.

### Compiled implementation mutation

`tests/regression/mutate_backlog25.py --run` first required **1,703/1,703**
unmutated effect assertions to pass. It then edited seven Rust implementation
files to restore premature dialect acceptance, drop the new diagnostic effects,
silently accept the unsupported contracts, suppress actual GC reports, and
report the active rather than configured target. It rebuilt all targets with
fastbuild and reran the **ordinary gates**, not special mutant-only assertions.

Result: **959 assertions failed**, covering **all 25 items**, while **48
diagnostic controls and 40 ordinary/inert-artifact controls** remained valid.
The mutant compiler SHA-256 was
`12fcd1bebe3c011a4cffb330bc3fc38fa7dc485026483bbb00553b188816d8cb`.
Exact production source bytes and validated binaries were restored in `finally`.
[The report](../../engineering/evidence/backlog-25/compiled-mutation.json) includes
every item's killed assertion and the before/after source hashes.

This is **one compound compiled mutant**, not 25 independent mutation builds.
The per-item source-only mutants in the diagnostic gate are additional negative
controls; they are not presented as a replacement for implementation mutation.

## Deliberate limits retained in the backlog

- No claim of complete GCC warnings, optimizer value-range analysis,
  `-Warith-conversion`, complex/decimal conversions, or an exhaustive FP proof.
- Deprecated/unavailable type/member annotations and arbitrary attributed
  function-pointer casts, fields and returned values remain broader GP-04 work.
- Core warning text/severity/labels are checked; complete GCC caret/note-layout
  identity is not claimed. The malformed K&R control pins rejection and the
  named root cause, not identical parser recovery cascades.
- Refused attributes are covered in GNU spellings, aliases and `gnu::` syntax;
  this is not a universal claim about every unscoped C23 attribute placement.
- `_BitInt`, full C dialect conformance, full linker option coverage, currently
  unsupported GC paths, real stack-policy/padding/vtable instrumentation, and
  actual implementations of the refused attributes remain open.

## Reproduction

```sh
LCCC_SWAP_SIZE=4G LCCC_BUILD_JOBS=1 scripts/build_lccc_fast.sh
python3 tests/regression/check_backlog25_language.py --gcc gcc-16
python3 tests/regression/check_backlog25_diagnostics.py --gcc gcc-16 --require-cross
python3 tests/regression/check_backlog25_contracts.py --require-cross
python3 tests/regression/check_print_gc_sections.py --gcc gcc-16 --require-cross
python3 tests/regression/check_data_sections.py --gcc gcc-16 --require-cross
# Optional destructive-but-restoring implementation experiment:
python3 tests/regression/mutate_backlog25.py --run
```

The five ordinary effect gates are wired into GitHub CI. Mutation logs and
binaries belong in ignored `target/`; only compact evidence is committed.
