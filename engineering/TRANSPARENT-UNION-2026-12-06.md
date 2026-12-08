# Transparent-union ABI and conversions (2026-12-06)

Decision record for the `transparent_union` work on `arena/b5ab47f2-lccc`.
Oracle: GCC 16.2 (`gcc-16`); the ABI gate runs with `GCC=gcc-16` in CI and `ci_local.sh`. Clang and ICX were not run for this change
(ICX is blocked in this sandbox; see the scope note).

## What GCC does

A `transparent_union` parameter is passed exactly as its first member, **but
only when GCC keeps the attribute**. It keeps it only when the first member has
the union's machine mode. When it does not, GCC warns "union cannot be made
transparent" and passes an ordinary union by its merged eightbyte classes.

Machine modes, as modelled in `StructLayout::transparent_union_admits_first_member`
(`src/common/types.rs`):

* A union whose members share one mode has that mode. Otherwise it is BLKmode
  when any member is, and the integer mode of its size when none is.
* A scalar, pointer or enum has its integer (or SF/DF) mode. An array has the
  integer mode of its size (`char[8]` is DImode, `char[3]` is BLKmode).
* A struct with one non-empty, non-bitfield member of its own size takes that
  member's mode. Otherwise it has the integer mode of its size.
* Complex, vector, decimal, x87, `_Float128`, `_Float16` and void are never a
  transparent union's first-member mode.

This is a model fitted to GCC 16.2 verdicts, not a transcription of GCC's
source. The verdicts it reproduces are below. GCC's mode computation has more
cases than the probes exercise.

### Verdicts (probes, GCC 16.2 against lccc)

| Union | GCC | lccc before | lccc now |
|---|---|---|---|
| `{ struct F3 s; void *p; }` (12 vs 16 bytes) | accept | warn | accept |
| `{ struct II s; void *p; char pad[16]; }` | warn | warn; passed as transparent | warn; ordinary |
| `{ float x; int i; }` | warn | warn | warn |
| `{ char c; int i; }` | warn | warn | warn |
| `{ struct QQ { char c[3]; } s; int i; }` | accept | warn | accept |
| `{ double d; long l; }` | warn | **silent; passed as transparent (SSE)** | warn; ordinary |
| `{ struct D1 { double } s; long l; }` | warn | **silent; passed as transparent (SSE)** | warn; ordinary |
| `{ struct I4 s; float f; }` | accept | silent | accept |
| `{ struct II s; struct L l; }` | accept | accept | accept |
| `{ struct SF s; void *p; }` (two floats) | accept | accept | accept |
| `{ struct BX s; void *p; }` (`char[8]`) | accept | accept | accept |
| `{ struct L s; void *p; }` | accept | accept | accept |
| `union U { void *p; char c[8]; }` | accept | warn | accept |

The rows marked **silent** are the defect: lccc accepted them without a diagnostic,
passed the first member in SSE, and so disagreed with GCC's INTEGER class in a
cross-compiler call.

Other GCC facts measured earlier and kept:

* A function type that names the union is compatible with one that names its
  first member, in both directions. Two different transparent unions are not.
* Float or double first members are rejected by both compilers when the union's
  mode differs (`dbl.c`).
* `union { struct F3 s; float v[3]; }` is accepted.

## Defects found

1. **Wrong eightbyte class for an aggregate first member.** The classifier
   merged every member. `union { struct SF { float a, b; } s; void *p; }` is
   one SSE eightbyte when passed as its first member, but the merge gave
   INTEGER. Measured before the fix: lccc callee with a GCC caller returned
   `1.4e-44` instead of `8`; a GCC callee with an lccc caller returned `-45`.
   Same-compiler tests did not show it, because both sides agreed.
2. **Prototype unions were never marked.** Sema marked the union only for
   definitions (`convert_param_decls`). A prototype's anonymous union stayed
   an ordinary union, so a caller compiled against it passed INTEGER.
3. **Anonymous-union identity broke under a clone.** The anonymous record
   cache is keyed on the address of the field list. `register_function_meta`
   cloned the prototype's parameter list, so the prototype's union got a key no
   marking reached. Measured: the marked key was `__anon_struct_8`, the key used
   later was `__anon_struct_9` (unmarked).
4. **AAPCS64 HFA had the same merge.** `aapcs64_layout_members` took the maximum
   over all members. The same first-member rule applies.
5. **Dead, format-using code.** The TypeSpecifier-keyed
   `is_transparent_union` (`lowering/types.rs`) had no callers left after the
   change, and it called `format!` in lowering code.
6. **Size test admitted rejected unions (found in the red-team of this PR).**
   The admission test compared the first member's size with the union's size.
   Lowering marked every transparent union regardless of sema's warning.
   `union { double d; long l; }` and `union { struct { double d; } s; long l; }`
   were therefore passed in SSE, where GCC passes INTEGER, with no diagnostic.
   `union { struct II s; void *p; char pad[16]; }` was passed in one register,
   where GCC passes two. Fixed: one predicate (the machine-mode model) now gates
   both sema's warning and lowering's marking (`mark_transparent_layout`).

## Decisions and alternatives

| Choice | Alternative weighed | Why this one |
|---|---|---|
| Classify a transparent union by its first field only, in the one classifier (`sysv_classify::classify_record`) | Special-case each call site (callee metadata, caller args, struct params) | One rule, one place. Every site that asks for the class gets the psABI answer. A scalar first member gives the same INTEGER as the old merge, so the tested scalar path is unchanged. |
| Exclude a transparent union from the aggregate path only when its first member is scalar (`ctype_is_scalar_transparent_union`) | Keep excluding all transparent unions and convert aggregate first members to scalars | Converting a struct to a scalar loses its SSE class. The aggregate path already passes the bytes with the right class. |
| Mark prototype unions in `param_decl_ctype`, the one function both paths use | Mark in `convert_param_decls` and in the prototype path separately | One place, and each invalid union warns once per declaration (2 warnings, matching GCC on the probe). |
| Borrow the prototype's parameter list instead of cloning it | Make the anonymous-record key structural (span or content) | A structural key could merge two distinct unions written with identical text in macro expansions. Keeping the AST address keeps identity exact. Cost: none (a borrow). |
| Move the lowering marking loop to `mark_transparent_declared_params` | Leave it in `lower()` and re-baseline the census | `lower()` crossed 500 lines (503). The rule prefers removal to re-baselining, so the loop moved to a helper. The census counts are unchanged. |
| Apply the first-member rule to AAPCS64 too | Leave AAPCS64 alone | Same defect class in the same family of classifiers. Covered by a unit test only (no AArch64 toolchain). |
| **Admit a transparent union by the machine-mode model, in sema and lowering (one predicate)** | Keep the size test (accepts `{double; long}`, the defect above) | GCC's rule is about machine mode, not size: `{double; long}` and `{struct F3; void *}` have the same size but different verdicts. The model reproduces all thirteen measured verdicts. |
| Make lowering's marking conditional on the predicate | Keep marking every union and rely on sema's warning | Sema's warning does not change lowering's layout (the two layout tables are separate `Rc`s). Without the gate, a rejected union would still be passed as transparent. |

An earlier revision gated lowering on size and diverged from GCC on
`{ struct F3; void * }`. The machine-mode model does not use size, and it
accepts that shape, so the divergence does not return.

## Evidence

* **Probe matrix**: thirteen shapes, compiled by gcc-16 and lccc with
  `-c -Wall -Wextra`. The warning sets are identical (lines 11, 12, 14, 18, 19 of
  the probe file, which hold the five rejected unions). Before the fix, lccc's set
  differed: it warned on the `{F3; void*}` and `{QQ; int}` shapes GCC accepts,
  and it missed the `{D1; long}` shape GCC rejects.
* **Call-level check** (`-O1`): for `{D1; long}`, lccc passes `movl $7,%edi` (INTEGER), the same as gcc-16. For `{II; void*; char[16]}`, both pass two registers (`%rdi`, `%rsi`). The pre-fix lccc passed `{D1; long}` in SSE.
* `tests/regression/check_transparent_union_abi.sh` (two fixtures):
  * `transparent_union_abi_cases.c`: shapes GCC keeps transparent.
  * `transparent_union_rejected_abi_cases.c` (new): the two defect shapes. The
    callee reads `pad[8]`, which lives in the second register, so a one-register
    callee fails the value check. Compiled with `-w`, because GCC's rejection
    warning is the expected outcome.
  * Result: 40 mixed-pair executions passed (2 fixtures × 5 levels × 4 pairs). The 40 `-m32` configurations are unmeasured (this host cannot link i386).
  * **Mutation check**: reinstating the size test makes the gate fail with `FAIL -m64 transparent_union_rejected_abi_cases.c -O0 caller=lccc callee=gcc`. The file was then restored byte-for-byte and the build rerun, and the gate passed again.
* `tests/regression/check_transparent_union_conversions.py`: PASS. 51 rows; 48 match strictly; 3 rows in `KNOWN_GAPS` are pre-existing (two distinct anonymous records named by a redeclaration: GCC rejects, LCCC accepts) and are not transparent-union defects. The checker found a regression in an earlier revision of the model (`union U { void *p; char c[8]; }` is accepted by GCC, so arrays take their size's integer mode). The model now matches it.
* Unit tests: 37 pass under `transparent_union`, `aapcs64`, `sysv`, `union`, including `transparent_union_mode_rule_matches_gcc_verdicts` (thirteen shapes, the table above).
* Runner groups (`run_regression.py --lccc --gcc`): transparent 4/4; union 13/13; anon 7/7 (one `-m32` skipped-run); abi 18/18; aggregate 24 passed and 4 skipped-run (`-m32`).
* `cargo fmt --all -- --check` clean. `scripts/audit_census.py --check` PASS with every count unchanged. `scripts/build_lccc_fast.sh` zero warnings.
* Earlier evidence still holds: the 28 negative probes match GCC; the conversion table counts are unchanged.

## Scope and limits

* ICX, Clang, and an AArch64 or RISC-V toolchain were not run for this change.
  The AAPCS64 change is covered by a unit test only.
* `-m32` is unmeasured on this host, so the i686 leg of the gate runs in CI only.
* The mode model is fitted to thirteen measured verdicts, not GCC's source. Shapes it does not probe are unmodelled: float or double arrays, complex or vector first members beyond the probe, and bitfield-only structs. Each is a candidate for the next probe matrix.
* "Union cannot be made transparent" warnings now match GCC on the probe. The earlier count mismatch (GCC printed 1 where lccc printed 3) is gone.
* CI wiring: the gate runs as a second command in the existing `Aggregate-call
  byte boundaries and cross-compiler ABI` step, and in `scripts/ci_local.sh`. The
  lane plan records step names and costs, not command text, so it did not need a
  re-split (`check_ci_lane_plan.py` PASS).
* Disk: the sandbox has limited free space. The fastbuild advisory (below 8 GiB)
  is printed by `build_lccc_fast.sh` as a `warning:` line. It is environmental
  and is not a compiler warning. `target/fastbuild` was not deleted.
