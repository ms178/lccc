# AUDIT: a one-byte `"k"` operand (2026-12-10)

Branch `arena/3ad887b6-lccc`, commits `5ed71ad` and `b479b47`, on top of the
AVX-512 mask-operand work of `41a0e17`..`7663200`.

## The defect

`mask_type_bytes` in `src/backend/x86/codegen/asm_emitter.rs` ended in
`_ => 2`, so every type narrower than a half-word was reported as two bytes
and carried by `kmovw`. For a memory operand that is a two-byte access to a
one-byte object: an over-read into the mask register on the way in, and, on
the way out, a two-byte **write** into the neighbouring object.

Measured, not inferred. `__asm__("knotb %0, %0" : "+k"(p[1]))` on a
`char[3]` initialised to `{0x11, 0x22, 0x33}`:

```
lccc (before):  ... kmovw %k1, (%r10)      ; p[1] = ~0x22, AND p[2] = 0
gcc 16.2:       ... kmovw %k0, %eax
                    movb  %al, 1(%rdi)     ; p[2] untouched
```

The i686 backend had the same defect through `mask_move_for_type`'s
`_ => ("kmovw", 4)`.

## Why the unit test did not catch it

Every existing check in `asm_mask_register_operands.c` used a value whose
neighbours were not observable, so a write one byte too wide was invisible.
The new shape matrix adds, for each of 8/16/32/64 bits, a read-modify-write of
the *middle* element of a three-element array and asserts the neighbours.

## The fix

1. `mask_type_bytes` reports the true width (`I16|U16 => 2`, everything
   narrower `=> 1`), and every transfer names a move of exactly that size.
2. `mask_exact_move(bytes)` maps a width to its exact `kmov`, including
   `kmovb` for one byte. `kmovb` is AVX512DQ-only, so x86-64 now tracks that
   permission (`avx512dq_enabled`, mirroring `avx512_enabled`); without it a
   byte travels through a general register (`movzbl` in, `movb` out). This is
   the same widening GCC performs, and GCC widens through a *register* only --
   which is why the register case is safe and the memory case was not.
3. i686 has no byte mask-move at any ISA level and always takes the byte
   register path; `mask_byte_carrier` picks a carrier that is neither the
   destination address register nor a live home.

## Two more defects in the same code, found while fixing the above

* **The store scratch could be the address register.** With the destination
  in memory through `%r10`, `store_mask_byte` picked its carrier from a list
  that began with `r10`, emitting `kmovw %k1, %r10d` and then
  `movb %r10b, (%r10)` -- the pointer clobbered before it was used. The picker
  now takes an exclusion. Its fallback had the same hazard and asserted a
  false premise in its comment (`%r10` is not exempt from being the excluded
  register); it now refuses.
* **`reg_to_8l` on a 32-bit name.** Given `%r10d` it produced `%r10db`. Byte
  views are derived from the 64-bit name.

## Fail-closed behaviour

`load_mask_input` and `store_mask_output` previously fell off the end when a
mask operand had neither a stack slot nor a register home, emitting nothing --
the template then read or wrote whatever `%k` held. Both now refuse. That is
two new `panic_sites`, re-baselined in `scripts/audit_census_baseline.json`
in the same commit, as the ratchet requires.

## Verification

Twelve configurations -- x86-64 and i686, `-O0`/`-O2`/`-O3`, with and without
`-mavx512dq` -- all preserve neighbours at 8, 16, 32 and 64 bits. The oracle
gate (`tests/regression/check_x86_asm_register_operands.py`) agrees with GCC
16.2 on all 600 generated statements. `asm_mask_register_operands.c` runs 33
checks per configuration on both ISAs. Entire CI is green on `b479b47`,
including the Rust/Clang cache restore, Callgrind, the Debian oracle, the
IPA-PTA and PGO contracts, and the research workflow.

## Still open (measured, deliberately not folded in here)

`"+k"` and `"+r"` asm **outputs** have no register home, so they round-trip
through a stack slot:

```
lccc:  subq $8,%rsp; kmovw %edi,%k1; knotw %k1,%k1; kmovw %k1,0(%rsp);
       movzwl 0(%rsp),%eax; addq $8,%rsp; ret
gcc:   kmovw %edi,%k0; knotw %k0,%k0; kmovw %k0,%eax; ret
```

The mask-transfer count is at parity with GCC (28 vs 27 over the shape
matrix); the whole remaining gap is this surrounding code, and it is not
mask-specific -- `"+r"` costs the same three instructions. The cause is
structural: every production caller passes
`allow_inline_asm_regalloc = false` (x86-64 `codegen/prologue.rs`), and
`remove_ineligible_operands` strips asm outputs from the home-eligible set so
the write-back can tell "the statement defined this value" from "the statement
stored through this pointer" by slot. Removing that distinction is a
restructuring of the asm write-back path with its own risk profile, so it is
scoped separately rather than attached to a correctness fix.
