# IVSR: a dead CSE-glue copy must not block the reverse-affine recurrence

**2026-12-30 — targeted fix in `src/passes/iv_strength_reduce.rs`**

## The symptom

The reverse-affine arm of IV strength reduction replaces a per-iteration
narrow subtraction plus sign extension with a descending 64-bit recurrence:

```
sext(anchor - i) == sext(anchor) - sext(i)      (signed, no overflow)
```

It never fired on the shape it exists for. The classic in-place reversal

```c
for (i = 0; i < n / 2; i++) {
    int t = p[i];
    p[i]     = p[n - 1 - i];
    p[n - 1 - i] = t;
}
```

keeps emitting the narrow sequence every iteration:

```asm
movl $4095, %r11d
subl %esi, %r11d        ; 32-bit subtract
movslq %r11d, %r11      ; sign extension
movl (%rdi, %r11, 4), %eax
```

## The root cause

`p[n - 1 - i]` is spelled TWICE. The front end's CSE therefore leaves one
`Sub` behind plus a `Copy` of it — glue for the second spelling — and the
matcher's obligation was:

> the narrow `anchor - iv` subtraction may only be read by the I32->I64
> widening casts that feed the address, otherwise its old narrow value stays
> live and the recurrence is not a rewrite but an addition.

The old matcher counted **reads**, not **live reads**. The glue `Copy` is a
read, so the count was `casts.len() + 1` and the candidate was rejected. But
that copy is **DEAD**: nothing reads it. A dead copy keeps nothing live,
and counting it as a live use rejects the transform for exactly the shape
it exists to accelerate.

## The fix

`UseSite` classifies every read by the KIND of instruction that performs it:

| kind | meaning |
|---|---|
| `Cast` | `dest = (I32)src` — the widening read the matcher wants |
| `Copy` | `dest = src` — glue; liveness depends on `dest` |
| `Other` | any other reader: arithmetic, memory, branch, call |

`value_is_dead` walks a copy chain recursively (bounded at 16 links, failing
CLOSED — an over-long chain counts as live) and answers whether every read of
a value is a copy into a value that is itself dead. `live_use_count` then
counts only the reads that actually keep the value live.

The obligation itself is unchanged: a live non-cast read still rejects the
candidate. Two focused unit tests pin both directions — a LIVE copy still
rejects, a DEAD copy accepts.

The read SET is unchanged: `Instruction::Cast` and `Instruction::Copy` each
yield exactly one used value (`for_each_used_value` visits only the `src`
operand), so the classification is a faithful refinement of the old count,
not a different count.

## Correctness evidence

| check | result |
|---|---|
| Focused release IVSR suite | **68 passed, 0 failed** |
| Full regression corpus | **1853 passed, 0 failed, 3 skipped-compare, 1856 total** |
| `tests/regression/ivsr_reverse_affine_cse_glue.c` (new) | LCCC and GCC both print `OK 7257647212849375520` |
| `tests/regression/ivsr_reverse_affine.c` | `-25580896256`, identical to GCC |
| `tests/benchmark/programs/fannkuch.c` | `556355`, `Pfannkuchen(11) = 51` |
| `tests/regression/check_env_test_hygiene.sh` | PASS; 149/150 environment-read budget |

The new regression compares the repeated spelling against the split spelling
of the same reverse index:

```c
p[i] = p[n - 1 - i];       /* one subtraction, two uses */
q[i] = q[k] - j;           /* the same subtraction, split in two */
```

Both must produce the same checksum, and both must match GCC.

## Blast radius

Every program in `tests/benchmark/programs/*.c` was compiled with the
baseline compiler (`/tmp/lccc_pre`, base `f0bc104`) and the fixed compiler
(`/tmp/lccc_ra`), with and without the GCC include path, and the two
assembly outputs were compared byte for byte.

**92 programs. 1 changed. 0 compile failures.**

The single program that changed is
`tests/benchmark/programs/ivsr_reverse_affine_swap.c` — the new workload
that deliberately exercises the transform. All 91 pre-existing programs
produce **byte-identical** assembly with the baseline and the fixed
compiler, with and without the GCC include path.

That is the EXPECTED shape of this fix, not a null result: it does not change
what the compiler does for a program it already handled. It only ADDS a
transform for a shape that was previously rejected outright.

## Performance evidence

Same-profile compiler pair, `-O2 -march=x86-64-v3`, pinned CPU 0, paired
rounds with warm-ups excluded, measured with `scripts/native_runtime_oracle.py`
(the offline paired oracle — the Compiler-Explorer-backed oracles are
unreachable from this sandbox).

The workload is `tests/benchmark/programs/ivsr_reverse_affine_swap.c` — an
in-place reversal of a 4 KiB buffer whose reverse index is spelled twice, so
the front end's CSE produces the dead glue copy. The transform removes the
per-iteration 32-bit subtract plus sign extension and replaces it with a
descending 64-bit recurrence.

**Code**, loop body, baseline -> fixed:

```
movl %edx, %r10d   ; subl %r9d, %r10d   ; movslq %r10d, %r10   (3 dependent ops)
        ->
movslq %edx, %r9   (hoisted)            ; ... ; subq $1, %r9    (1 dependent op)
```

21 instructions -> 20.

**Runtime**, 41 paired rounds, 6 warm-ups:

| arm | median | MAD | LCCC/GCC ratio | 95% CI |
|---|---:|---:|---:|---|
| baseline (`/tmp/lccc_pre`) | 76.75 ms | 3.44 | **1.091** | **[1.072, 1.109]** |
| fixed (`/tmp/lccc_ra`) | **71.65 ms** | 3.68 | **1.008** | **[0.983, 1.041]** |
| GCC 16.2.0 | 69.43 ms | 3.11 | — | — |
| Clang 23.1.7 | 16.84 ms | 0.60 | 0.241 | [0.229, 0.246] |

**6.6% faster than the baseline**, with NON-OVERLAPPING confidence
intervals, and the gap to GCC closes from 1.091x to 1.008x — LCCC reaches
parity with GCC on this shape. A second, independent measurement of the same
shape (a 1 KiB buffer, 400 000 repetitions) reproduced the direction:
1.065x -> 1.003x.

Clang is still 4x faster because it VECTORISES the reversal with an SIMD
shuffle; that is a separate opportunity, not a claim made here.

## The registry cannot carry this workload

`tests/benchmark/run_benchmarks.py` CANNOT host the new measurement
workload. The checks-API annotation budget requires the identity notice, the
workload batches and the optional Callgrind counter batches to total at most
**10 notices of at most 3900 bytes each**; a 71st workload pushes the
workload batches from 14 to 15 rows each and the batch payload crosses
3900 bytes, so `tests/regression/check_benchmark_codegen_registry.py` fails.
The workload therefore lives in `tests/benchmark/programs/` **unregistered**
(the screening-kernel convention) and is measured with the offline oracle.

## Rejected alternatives

- **Broad `MemberKind::BinOpInvariant` widening** (admit signed invariant
  Add/Sub and widen in the preheader): A/B showed a fannkuch regression
  (2.8617 -> 3.0302 s), no heap/varint codegen change, and overlap with the
  reverse-affine arm. Rejected.
- **Running `iv_widen` after IVSR**: `analyze_iv` declined the candidate, so
  it did not compose. Reverted.
- **A second post-IVSR `iv_widen` experiment**: also failed to remove
  fannkuch's `addl`/`movslq`. Reverted.
- **Unconditional `memmove` for forward-overlap copies**: unsound for
  overlapping ranges. The proven-disjoint case uses `memcpy`; the uncertain
  case keeps scalar semantics.
- **Kill-switch A/B screens** with unrecognised environment controls: the
  timing differences were noise and the assembly was identical, so they
  cannot support a pass-policy decision.

## Environment work: qemu-user, mold and gdb

Three CI gates fail in a sandbox that lacks their tools, and they FAIL
rather than SKIP:

- `tests/regression/check_kernel_codegen_contracts.py` RUNS the freestanding
  i686/arm/riscv objects under `qemu-i386`/`qemu-aarch64`/`qemu-riscv64`
  ("missing target compilers or emulators are failures, not passes");
- `gnu-retain-sections` drives `--gc-sections` through `mold`;
- the DWARF gates resolve `gdb` by NAME and fail without it.

The Debian mirrors are not reachable from this sandbox, so all three now
travel the same digest-pinned git-blob route the other toolchains use
(`scripts/arena_provision.py`):

| tool | blob | SHA-256 | install |
|---|---|---|---|
| qemu-user 11.2.0 | `8e5f2af7…` | `3b12d961…` | `--with-qemu` |
| mold 3.0.0 | `3c3fffd8…` | `6c90d4a4…` | default |
| gdb 18.1 (prebuilt) | `ccb6a7e5…` | `9a38ba86…` | `--with-gdb` |

With them, `kernel-codegen-contracts` passes 332 object/runtime contracts
across x86, i686, arm, riscv, GCC and Clang, and all five DWARF gates pass.
