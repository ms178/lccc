# DESIGN: register homes for inline-asm outputs

Status: **proposed, not implemented.** Measured motivation and the exact
hazards below. Nothing here is landed.

## The measurement

`+k` and `+r` outputs round-trip through a stack slot. `noinline,noipa`,
`-O2 -mavx512bw`, GCC 16.2 vs lccc:

| function | lccc | gcc | lccc instructions | gcc |
|---|---|---|---|---|
| `knotw %0,%0 : "+k"(unsigned short)` | `subq`,`kmovw`,`knotw`,`kmovw mem`,`movzwl mem`,`addq`,`ret` | `kmovw`,`knotw`,`kmovw` | 7 | 3 |
| `knotd %0,%0 : "+k"(unsigned)` | `subq`,`kmovd`,`knotd`,`kmovd mem`,`movl mem`,`addq`,`ret` | `kmovd`,`knotd`,`kmovd` | 7 | 3 |
| `notl %0 : "+r"(unsigned)` | `subq`,`movq`,`notl`,`movl`,`movl`,`addq`,`ret` | `notl`,`ret` | 7 | 2 |

The redundant half is a store/load pair through a frame slot plus the frame
adjust, and it is not mask-specific: `+r` pays it identically. Over the
whole shape matrix the mask-transfer count is at parity with GCC (28 vs 27);
**this** is where the remaining instructions are.

## Why the allocator leaves asm outputs in slots

Two separate gates, both deliberate:

1. `remove_ineligible_operands` drops every non-`"m"` asm output from the
   home-eligible set (`src/backend/regalloc.rs`). The comment states the
   reason: the write-back tells a value the statement **defines** from a
   pointer it **stores through** by the value's slot.
2. `store_output_from_reg` reads that slot (or `is_direct_slot`) to decide
   where the result goes.

## The hazard that makes this non-trivial

The emitter distinguishes the two cases with a runtime test on the **same**
`ptr` value:

```rust
if self.state.is_direct_slot(ptr.0) { /* defined: write the value     */ }
else                                { /* pointer:  store through it   */ }
```

`is_direct_slot` is true for `alloca_values` **or** `asm_output_values`.
If an output becomes register-homed, the correct decision becomes "does this
value have a home?", which is a **static, per-value** property. That part is
easy. The dangerous part is what a homed output implies for *aliasing*: the
statement may write through a pointer that points at the same object a homed
input lives in, and the current model does not track that.

## What a correct implementation must establish

1. **Static discrimination.** A new predicate, e.g.
   `output_is_defined_not_addressed(value)`, derived from the operand's
   constraint (`=`/`+` vs `m`/`o`/`V` and the symbol table) rather than from
   a slot, and the write-back dispatches on it. `is_direct_slot` keeps its
   meaning for allocas.
2. **Interval shape.** An output's live interval starts at the asm
   statement. The allocator must not treat the template's own read (for
   `+`) as a use that extends the interval backwards past the statement.
3. **Clobber interplay.** Any register the template clobbers cannot be an
   output's home unless the emitter picks a non-clobbered one; today that
   falls out of the statement being a call point that kills caller-saved
   homes. Lifting `allow_inline_asm_regalloc` removes that safety net, so
   the clobber set must be subtracted explicitly.
4. **The aliasing case.** `"+k"(*p)` with `p` also reachable from a homed
   input: the emitter must not keep the input's value in a register across a
   store that could hit the same object, or must prove the store is to the
   output's own slot.
5. **Fallback.** Every shape that cannot be proven must keep today's
   slot behaviour, so the change is monotone: no shape gets worse, some get
   better.

## Testing that would have to accompany it

`check_asm_operand_equivalence.py` (96 pairs / 11 rows), `check_asm_registers.py`
(92 programs, both modes), `check_asm_constraints.py` (21 rows x 2 modes),
plus the zero-extension property now pinned by
`sh_out_clears_high`, and the neighbour-preservation matrix. The suite is
large because the existing design got its safety from a coarse rule; a finer
rule needs the coverage to match.

## Verdict

Worth doing: it is the only remaining structural gap against GCC on this
feature, and the measurements above say it is worth 2-4 instructions per asm
statement with an output. It is **not** worth attaching to a correctness fix
whose every shape is currently proven, which is why it is scoped here as its
own piece of work rather than folded into the byte-width commits.
