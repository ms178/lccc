# Builtin / libcall synthesis policy

An existing call's identity and permission to introduce a **different** library
symbol are separate contracts. Both are published onto the IR immediately after
lowering by `src/passes/builtin_policy.rs`; there is no backend-global policy
lock. `src/common/pass_policy.rs` owns the CLI/policy representation.

| decision | fact consumed by a pass | consumers |
|---|---|---|
| interpret, remove or inline-expand an existing standard call | `CallInfo::assume_library`, plus the exact prototype/ABI | constant folding, `library_fold`, purity and memory passes |
| introduce a call to another symbol | `IrFunction::pass_policy.builtins.may_synthesize(Libcall)` | `loop_idiom`, `loop_memset`, `fortify_fold`, `library_fold/rewrite` |

## Symbol inventory and transitive closure

`builtin_policy::SymbolInventory::collect` records function bodies and opaque
names. An asm-label redirect, alias relation or mention in top-level assembly
withdraws the affected assumption. GNU `extern inline` wrappers are not ordinary
out-of-line definitions. Plain calls through a wrapper remain pending until
the inliner settles them; discarding the wrapper prematurely could drop its
checks. Explicit `__builtin_*` calls retain the builtin identity established by
lowering, but **do not authorize a forbidden replacement symbol**.

The assembler check uses `common::asm_scan`, shared with dead-static analysis.
It is deliberately mention-based rather than a partial GAS definition parser.
Definitions after a call matter too, and synthesis permission is withdrawn from
the whole TU, not just the function defining the name. Otherwise an inlined
helper or a call introduced elsewhere could reach user code the source never
called. The resulting policy travels with IR; conservative merging preserves
withdrawals when functions are inlined or cloned.

The `reach` table in `builtin_policy.rs` contains evidence-backed **public,
interposable** dependencies, not hidden implementation-helper names:

- `memmove` → `memcpy` (including musl's nonoverlap path).
- `puts` → `fputs` → `fwrite`, `strlen` in musl stdio.
- `strchr` → hidden `__strchrnul` → public `strlen` for the NUL character in
  musl `7813e9119eb5fe681b6750b8a033a0490bca0941`. This transitive public
  edge remains in policy even though the new singleton replacements use a
  nonzero character. The source path is
  [`src/string/strchrnul.c`](https://github.com/ifduyue/musl/blob/7813e9119eb5fe681b6750b8a033a0490bca0941/src/string/strchrnul.c);
  the dependency is protected by the policy regressions.

The synthesizable symbol inventory and `Libcall::ALL` are distinct: the latter
also represents fortified/stdio names used by existing-call policy. New names
must be added to the appropriate tables and exhaustive policy tests. A missing
public dependency can introduce interposition errors or self-recursion; an
unnecessary one loses an optimization. No universal vendor/libc claim follows
from this bounded dependency audit.

## CLI and stdio boundaries

Blanket `-fno-builtin` / `-ffreestanding` withdraw ordinary library assumptions;
blanket restore flags do not undo sticky per-name withdrawals. Non-synthesized
names are retained by `BuiltinFlags`, while `BuiltinPolicy` carries the compact
synthesis bits. `strlen` and `strchr` now belong to that compact policy too.
Tests must not keep treating them as examples of names outside `Libcall`.

`fortify_fold` and `library_fold` must validate the **original** call even when
the result contains no call at all. If they introduce `puts`, `fwrite`, `strlen`
or `strchr`, that replacement additionally needs synthesis permission.

The four fortified stdio entry points have a deliberately narrow GCC-compatible
exception: a TU body alone does not hide their builtin identity, as the GCC
`*-chk-1.c` execution tests require. Alias/asm opacity and CLI withdrawal still
block it. This exception does not apply to ordinary `printf`, `strlen` or other
library names. The controls live in `builtin_policy`'s fortified-stdio tests.

## `__*_chk` and `_FORTIFY_SOURCE`

The `__memcpy_chk` / `__printf_chk` family is a **glibc ABI surface**, not a
macro: a TU compiled with `-D_FORTIFY_SOURCE=2` (or a build system's default
`-O2 -D_FORTIFY_SOURCE=2`) calls those symbols directly, and lccc lowers them
to the checked equivalents.

`_FORTIFY_SOURCE` itself is **not** implemented: glibc's fortify headers
expand to `extern __inline __attribute__((__always_inline__))` wrappers built
on `__builtin_va_arg_pack()` and `__builtin_object_size()`, and a wrapper the
inliner refuses to inline has no out-of-line body — a link error rather than a
performance problem. The macro is therefore undefined for every translation
unit, and the driver **says so once** (`-D_FORTIFY_SOURCE=…` is diagnosed at
the option-policy layer): a build that asks for a fortified libc must not
discover from a security review that it did not get one. `LCCC_STRICT_OPTIONS=1`
turns that diagnostic into an error, so a capability probe can tell
"implemented" from "accepted".

## Option contract

Tolerating an optimisation flag is safe only while the optimisation it controls
does not exist here. `-fno-strict-aliasing` has nothing to switch off: this
compiler performs no type-based alias analysis. `-fwrapv` *is* implemented —
`wrap_signed_overflow` is a real pass policy, not a tolerated spelling.

The two `strict-overflow` spellings are not symmetric, and treating them as one
pair is how a capability probe gets a wrong answer:

* `-fno-strict-overflow` is **partially** implemented. Its signed-arithmetic
  half is honoured (the same policy as `-fwrapv`, which the kernel relies on
  when it passes the umbrella instead of `-fwrapv`); its pointer-overflow half
  is not established anywhere in this compiler. A build therefore gets one
  warning per translation unit and `LCCC_STRICT_OPTIONS=1` refuses it — a probe
  must not read half an implementation as a whole one.
* `-fstrict-overflow` asks for the *opposite*: permission to assume signed
  overflow never happens. Nothing here exploits that assumption, so the request
  is already satisfied in the only direction that can change an answer — this
  compiler is strictly more conservative than the flag allows. Normal mode
  accepts it silently, because there is no unmet part to report; strict mode
  still refuses it, because "no such optimisation exists" is not "the
  optimisation is implemented".
* `-fno-delete-null-pointer-checks` belongs to the *off-request* tier with
  `-Wno-<unknown>`: it asks that a pointer never be treated as non-null merely
  because it was dereferenced, and this compiler never derives null-check
  facts from dereference UB in the first place — the state the flag requests
  is already the state. It is accepted silently in normal **and** strict mode
  (a warning would tell each kernel translation unit something false, and a
  strict refusal would tell a capability probe the request is unmet when it is
  met). The evidence is measured, not assumed: nine canonical shapes keep
  their guards byte-identically with and without the flag at `-O2`/`-O3`,
  GCC-default deletes guards that GCC-`-fno-delete` keeps (the fixture's
  sensitivity check), and the positive `-fdelete-null-pointer-checks` spelling
  — which asks to delete checks that nothing here will delete — stays on the
  tolerated path and is refused by strict mode. All of it is pinned by
  `tests/regression/check_nullptr_check_policy.sh`. If a
  dereference-implies-nonnull fold is ever added, it must default off, be
  gated on this flag, extend `scripts/check_no_ub_exploitation.py` in the same
  change, and start setting a real driver policy bit from the flag's arm.

The precondition behind both is checked, but the check is a **tripwire, not a
proof**. `scripts/check_no_ub_exploitation.py` fails when one of an enumerated
set of TBAA/`inbounds`/poison spellings appears in `src/`; it cannot see an
optimisation that exploits undefined behaviour through a range or comparison
fold with no poison flag in the IR. Adding such a fold therefore requires
extending the tripwire in the same change, and the executable evidence is the
differential behaviour itself: `check_iabs_cmp_fold.sh` runs the wraparound legs
under `-fwrapv` and under the umbrella at every optimisation level, and
`check_divzero_constant_arms.sh` pins which constant arms may be folded against
GCC 16.2 in both target modes.

For current option capabilities and strict-mode diagnostics, consult
`src/driver/cli.rs` and its executable tests. Historical PR capability tables
must not be treated as the current driver contract.

## Extending it

* New synthesised callee → add it to `builtin_policy::reach` and `SYNTHESIZED` **with the measurement**
  that justifies the edge, plus a test that a TU defining the reached symbol
  blocks synthesis.
* New fold arm → gate it on the original callee *and* on every replacement
  name it emits; the abort-probe torture tests
  (`gcc.c-torture/execute/{printf,vprintf,fprintf,vfprintf}-chk-1.c`) define
  the hardened functions `noinline` and abort if a foldable call still reaches
  them, which is the end-to-end proof.
* New assembler spelling that can define a symbol → extend
  `common::asm_scan`, never a second scanner.
