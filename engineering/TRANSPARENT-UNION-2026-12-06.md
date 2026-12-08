# Transparent-union ABI and conversions (2026-12-06)

Decision record for the `transparent_union` work on `arena/b5ab47f2-lccc`.
Oracle: GCC 16.2 (`gcc-16`); the ABI gate runs with `GCC=gcc-16` in CI and `ci_local.sh`. Clang and ICX were not run for this change
(ICX is blocked in this sandbox; see the scope note).

## What GCC does

A `transparent_union` parameter is passed exactly as its first member:

* A scalar (integer or pointer) first member travels as that scalar.
* An aggregate first member (struct, union, array, vector) is a by-value
  aggregate, classified by the psABI rules for that member alone. The other
  members are never read by the call, so they do not affect the class.
* The attribute is kept only when the first member has the union's machine
  mode (GCC's rule). Measured on GCC 16.2: `union { struct F3 s; float v[3]; }`
  is accepted. `union { struct F3 s; void *p; }` (12-byte struct, 16-byte union)
  is accepted with no warning and passed in SSE registers, like the first
  member; an earlier note that called it rejected was wrong.
  `union { struct II s; void *p; char pad[16]; }` and `union { float x; int i; }`
  are rejected with GCC's "cannot be made transparent" warning, and GCC passes
  them as ordinary unions.
* Known gap: sema tests the first member's *size* against the union's, which is
  an approximation of the mode rule. It warns "union cannot be made transparent"
  for `union { struct F3 s; void *p; }`, where GCC is silent (diagnostic only).
  Lowering marks every `transparent_union` (as it did before this change), so
  the ABI for that shape matches GCC. The pad-16 shape above is passed as
  transparent here, where GCC passes an ordinary union. Not in the gate.
* A function type that names the union is compatible with one that names its
  first member, in both directions. Two different transparent unions are not.

## Defects found (all in the working tree before this change)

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

## Decisions and alternatives

| Choice | Alternative weighed | Why this one |
|---|---|---|
| Classify a transparent union by its first field only, in the one classifier (`sysv_classify::classify_record`) | Special-case each call site (callee metadata, caller args, struct params) | One rule, one place. Every site that asks for the class gets the psABI answer. A scalar first member gives the same INTEGER as the old merge, so the tested scalar path is unchanged. |
| Exclude a transparent union from the aggregate path only when its first member is scalar (`ctype_is_scalar_transparent_union`) | Keep excluding all transparent unions and convert aggregate first members to scalars | Converting a struct to a scalar loses its SSE class. The aggregate path already passes the bytes with the right class. |
| Mark prototype unions in `param_decl_ctype`, the one function both paths use | Mark in `convert_param_decls` and in the prototype path separately | One place, and each invalid union warns once per declaration (2 warnings, matching GCC on the probe). |
| Borrow the prototype's parameter list instead of cloning it | Make the anonymous-record key structural (span or content) | A structural key could merge two distinct unions written with identical text in macro expansions. Keeping the AST address keeps identity exact. Cost: none (a borrow). |
| Move the lowering marking loop to `mark_transparent_declared_params` | Leave it in `lower()` and re-baseline the census | `lower()` crossed 500 lines (503). The rule prefers removal to re-baselining, so the loop moved to a helper. The census counts are unchanged. |
| Apply the first-member rule to AAPCS64 too | Leave AAPCS64 alone | Same defect class in the same family of classifiers. Not run here (no AArch64 toolchain). See the scope note. |

## Evidence

* `tests/regression/check_transparent_union_abi.sh` (new): caller and callee
  built as separate objects and linked across `gcc:gcc` (oracle),
  `lccc:lccc`, `lccc:gcc`, `gcc:lccc` at `-O0 -O1 -O2 -O3 -Os`. Result: 20
  mixed-pair executions passed, 20 unmeasured (`-m32`; this sandbox cannot link
  i386 executables, and the gate reports that rather than passing it).
  Mutation check: disabling the classifier rule makes the gate fail with
  `FAIL -m64 -O0 caller=lccc callee=gcc`. The file was restored byte-for-byte
  and the build rerun.
* `tests/regression/transparent_union_abi_cases.c` (new fixture; standalone and
  split builds): the anonymous prototype, a typedef spelling, a union-typed
  argument, a 12-byte two-eightbyte struct, and an integer struct. The runner
  compares it with GCC.
* `tests/regression/check_transparent_union_conversions.py` (new): 51 pinned
  rows (17 accept, 34 reject). GCC 16.2's verdict is re-measured on every run,
  and LCCC must match the pin. 48 rows match strictly. The 3 rows in
  `KNOWN_GAPS` are pre-existing (two distinct anonymous records named by a
  redeclaration: GCC rejects, LCCC accepts) and are not transparent-union
  defects. A mutation that erases both sides of a transparent pair flipped 3
  rows, and the checker failed.
* `tests/regression/anon_transparent_union_param.c`,
  `anon_transparent_union_array_member.c` (new): same-compiler runtime plus
  GCC comparison.
* The 28 negative probes (pointer-compatibility rejections GCC enforces) match
  GCC: 28 of 28 (earlier notes recorded 16 DIFF; the current build matches).
* Runner groups (`run_regression.py --lccc --gcc`): transparent 4/4, union
  13/13, anonymous transparent 2/2, aggregate 24 passed and 4 skipped-run (the
  `-m32` leg).
* Unit tests: 32 pass. New: `transparent_union_classifies_as_its_sse_first_member`,
  `ordinary_union_still_merges_its_members`,
  `transparent_union_with_pointer_first_member_is_integer`,
  `aapcs64_transparent_union_is_its_first_member_hfa`.
* `cargo fmt --all -- --check` clean. `scripts/audit_census.py --check` PASS
  with every count unchanged. `check_ci_lane_plan.py` PASS.

## Scope and limits

* ICX, Clang, and an AArch64 or RISC-V toolchain were not run for this change.
  The AAPCS64 change is covered by a unit test only.
* `-m32` is unmeasured on this host, so the i686 leg of the new gate runs in
  CI only.
* The number of "union cannot be made transparent" warnings differs: GCC
  printed 1 on a probe where lccc printed 3. Both reject the attribute and
  generate the same code. This is diagnostic volume, not an ABI defect, and is
  not changed here.
* CI wiring: the gate runs as a second command in the existing `Aggregate-call
  byte boundaries and cross-compiler ABI` step, and in `scripts/ci_local.sh`. The
  lane plan records step names and costs, not command text, so it did not need a
  re-split (`check_ci_lane_plan.py` PASS).
* Disk: the sandbox has about 1.6 GB free. The fastbuild advisory (below 8 GiB)
  is printed by `build_lccc_fast.sh` as a `warning:` line. It is environmental
  and is not a compiler warning. `target/fastbuild` was not deleted.
