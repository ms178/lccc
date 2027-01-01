# Toolchain refresh — 2026-12 delivery review

## Disposition

This branch (`backlog/toolchain-refresh-25`, based on `bcaefa41c` with branch
commits through the 2027-01-01 CI repair) delivers the tested subset described
in the [plan](../../engineering/toolchain-refresh-plan-2026-12.md). It does
**not** claim completion of every item in the 25-item refresh; the deferred
list below is part of the disposition. GitHub CI remains the final merge gate.

Evidence: [validation.json](../../engineering/evidence/toolchain-refresh-2026-12/validation.json).

## Delivered and measured

The focused gate `tests/regression/check_toolchain_refresh_25.py` runs the live
GCC oracle and compares verdicts/diagnostics or validates semantic query
answers. It reported **129 PASS checks** against host GCC 16.2.1 and **129 PASS
checks** against the pinned GCC 16.2.0 oracle (unpacked from the checked-in
oracle archive). `--self-test` passed before both runs.

| Surface | Evidence in gate |
|---|---|
| Multilib mode queries | 8 mode orders × `-print-multi-directory` + `-print-multi-os-directory` (default, `-m32`, `-m16`, `-m64`, mixed orders). |
| Search/support queries | `-print-search-dirs` default/`-m32` semantic and exact-when-install-matches checks; `-print-file-name={crtbegin.o,libgcc.a}` default/`-m32` semantic/exact checks. |
| PGO/AutoFDO | Missing-profile cases (object/link, dir/trailing slash/bare/`-fprofile-dir`, `.exe` stripping, suppression, `-Werror`), native profile silence, present `.gcda` explicit refusal, AutoFDO missing/bad-magic/version/preprocess-only/syntax-only and valid-v3 refusal. |
| Preprocessor | Redefinition equivalence, include back, `-Werror`, system-header suppression including `-isystem` and bundled `include/` headers; unused-macros used/ifdef/defined/undef/redef/function-like/include/pragma/command-line/off/`-Werror`; endif-labels active/else/nested/skipped/comment with suppression/error. |
| Inline asm | `Z`/`V` range and addressability, named-reference malformed syntax, alternative mismatch and direction ordering, `-m32`/`-m64`. |
| Honesty controls | Deferred flags stay diagnosed as tolerated/unimplemented and fail under `LCCC_STRICT_OPTIONS`; malformed `-Wimplicit-fallthrough=` matches GCC wording. |

## Host versus oracle differences

- The pinned GCC 16.2.0 oracle (`x86_64-pc-linux-gnu`) reports
  `-print-multi-os-directory` as `../lib64`/`../lib32`; host CachyOS GCC 16.2.1
  folds the primary answer to `../lib` while `-m32` remains `../lib32`. LCCC
  implements the canonical oracle pair and the gate permits only that
  documented host fold.
- Search-dir and support-file paths differ by installation prefix
  (`/usr/lib/gcc/x86_64-pc-linux-gnu/16.2.1` on host versus the relocated oracle
  prefix). The gate validates shape, existence, versioned prefix and runtime
  siblings, and compares exact output only when the runtime directory matches.
- Before this batch, host `-m32 -print-file-name=crtbegin.o` and
  `-m32 -print-file-name=libgcc.a` returned bare names because the i686
  multilib probe only listed `/usr/lib/gcc/x86_64-linux-gnu`; adding the
  `x86_64-pc-linux-gnu`/`x86_64-redhat-linux` and `/usr/lib64` bases fixes it
  and the gate now checks `-m32`.

## Negative and mutation controls

- `--self-test` injects malformed search-dir/support-file answers (relative
  install, missing runtime, missing 32-bit runtime, bare fallback, stale
  directory) and proves the validators reject each; it also verifies profile and
  asm diagnostic extraction against synthetic extracts.
- A runtime wrapper mutation returning `../lib` for `-print-multi-os-directory`
  made the gate fail with explicit mismatches in every affected mode
  (`mutation_rc=1`), confirming the differential comparison is not vacuous.
- The gate includes negative controls: `-Wno-endif-labels`,
  `-Wno-unused-macros`, `-Wno-missing-profile`, system-header suppression,
  preprocess/syntax-only AutoFDO silence, and `LCCC_STRICT_OPTIONS` refusal.
- Existing warning registry checks remain green (33-kind matrix, 428 cases;
  MB-01 tolerated policy and `-Wsign-compare=1` controls; precision sweep
  89 programs with 3 compile-divergence skips and 7 GCC-only known-gap lines
  retained). `check_pgo_io.py` passed 75/75; `run_pgo_roundtrip.sh` and
  `check_driver_option_contract.sh --skip-trapv-matrix` passed;
  `check_asm_constraints.py` passed 21 rows × 2 modes; oracle
  `check_driver_queries.py` passed.
- Full local `cargo test --profile fastbuild --all-targets --locked -j 16`
  passed: **11203 passed, 0 failed, 10 ignored**. The suite initially exposed a
  pre-existing nondeterminism in `emission_is_deterministic`: another parallel
  unit test could republish the process-global x86 ISA between the two
  emissions and change `vmulsd` to `movapd`+`mulsd`. The emitter now has a
  fully explicit `emit_machinst_with_tune_and_isa` entry point and the test
  exercises both SSE2 and x86-64-v3 deterministically without reading mutable
  process-global state. `check_clippy_policy.py` (strict clean, 75 lint names)
  and `cargo fmt --all -- --check` passed.

## Hosted CI repair (2027-01-01)

The first hosted run exposed four classes of failures, all repaired and
revalidated locally:

- **Bundled/system-header macro redefinition.** Preprocessor warnings only
  suppressed path-shaped system headers, not headers classified as system by
  their include search slot. The bundled `include/` tree and explicit
  `-isystem` directories now use `Preprocessor::is_system_directory` in
  addition to `is_system_header_path`; the duplicate bundled
  `__CCC_M128I_FROM_BUILTIN` definition in `include/emmintrin.h` is guarded so
  `-Werror` builds including intrinsic headers stay clean.
- **Stale active version pins.** Escaped `23\.1\.7` and `2026\.2` checks and the
  numeric `__INTEL_LLVM_COMPILER` gate (`202602`) still remained in harnesses
  and gates after the cache refresh. Every active pin was updated to the
  reviewed Clang 23.1.8 and ICX 2026.3 versions; obsolete-version rejection
  lists were preserved.
- **Rootfs write-policy false positive.** The new gate self-test used a local
  variable named `install` followed by a string ending in `/`, which the static
  policy scanner mistook for an `install ... /` live-root write. The variable
  was renamed without changing the self-test.
- **Audit census regression.** The driver query work pushed
  `handle_query_flags` to 319 lines. Extracting `format_search_dirs` keeps the
  over-300 function count at its baseline (232) with no rebaseline.

After the repair, the focused gate passed 129 checks against both host GCC
16.2.1 and oracle GCC 16.2.0; full Rust tests passed 11203; and the warning
compatibility, precedence, PGO, inline-asm, driver query/option, rootfs,
census, lane-plan/parity, AVX/ZMM/FMA regression gates were rerun green.

## Explicitly deferred (not fixed here)

- Semantic warning emitters: `-Wredundant-decls`,
  `-Wmissing-variable-declarations`, `-Wdeclaration-after-statement`,
  `-Woverride-init`, `-Wmissing-braces`, `-Wtype-limits`,
  `-Wdouble-promotion`, `-Wimplicit-fallthrough` emission, `-Wlong-long`.
- C90/pedantic diagnostic parity and attribute argument validation.
- Valid AutoFDO import and GCC `.gcda` import; PGO architecture redesign and
  profile-format versioning/documentation audit.
- `harness-cache-11` immutable refresh to Rust 1.101.0 + mold 3.1.0.
- Complete GP-17 inline-asm matrix and complete GP-21 installation/sysroot
  query matrix.

## Local validation environment limits

Local host is GCC 16.2.1 (not the pinned 16.2.0), so checks that require the
exact 16.2.0 pin were run against the unpacked oracle where applicable; the
host `-print-multiarch` difference is a pre-existing CachyOS configuration
difference. The repository oracle installers provisioned the pinned GCC 16.2.0
and Clang 23.1.8 prefixes locally, and version-pinned gates ran with those
oracles on `PATH`; the system Clang 23.1.7 was not used for version-pinned
evidence. No full local CI suite is claimed; hosted CI is authoritative for the
remaining lanes.
