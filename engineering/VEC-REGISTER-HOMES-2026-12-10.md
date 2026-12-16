# Structural analysis: i686 vector values have no register homes

## Symptom

`i686 -m32 -O2` keeps every 128-bit vector value in a stack slot and emits a
`movups` around each packed operation. Measured on an FMA-shaped map
(`sink[i] = a[i]*b[i] + {r,r,r,r}` over 2^20 x 4 x i32, 24 passes):

| compiler | inner loop | runtime |
|---|---|---|
| GCC 16.2 `-msse4.1` | 6 instructions (`movdqa`/`pmulld`/`paddd`/`movaps` + cmp/jcc) | 48 ms |
| LCCC before `pmulld` fix | 30 instructions, SSE2 emulation | 264 ms |
| LCCC after `pmulld` fix | 30 instructions | 269 ms |

The `pmulld` fix removed 6 of the 30 instructions but changed nothing
observable, because 18 of the remaining are `movups` slot round-trips:
`load operand -> store temp -> load temp -> op -> store result`. The
instruction count is dominated by memory traffic, not arithmetic, which is
why it did not move the clock.

## Root cause chain (four independent blockers)

### 1. The i686 register file cannot NAME an XMM register

`src/backend/i686/codegen/emit.rs:480` `phys_reg_name` maps exactly
`PhysReg(0..=6)` to `ebx/esi/edi/ebp/ecx/edx/eax` and **panics** on anything
else. Every i686 path that resolves a home goes through it, so an XMM home is
not merely unused -- it is unrepresentable. This is the hard blocker; the
others are consequences.

### 2. The allocator never hands i686 an XMM register

`src/backend/stack_layout/regalloc_helpers.rs:428` gates the whole XMM pool on
`!target_is_32bit()`:

```rust
let xmm_regs = if available_regs.iter().any(|r| r.0 == 1)
    && caller_saved_regs.iter().any(|r| r.0 == 10)   // x86-64 marker
    && !crate::common::types::target_is_32bit()      // <-- excludes i686
    && !ra_config.no_xmm_regalloc
    && !disable_scalar_fp_xmm
```

The comment records why it was added: an earlier attempt keyed the pool on
`available_regs.any(|r| r.0 == 1)`, which on i686 is `%esi` (PhysReg 1). The
i686 backend was therefore handed XMM `PhysReg(20+)` homes **it could not
emit** (blocker 1), the slot assigner skipped slots for those values, and
every read went to a nonexistent home: `fptest.c` returned garbage at `-O2`.
The `!target_is_32bit()` guard was the fix for that. So the pool was closed
because the backend could not name the registers, not because the registers
are unusable.

Note the gate is **two separate questions fused together**:
  (a) "does this target have an XMM register file?" -- for i686 the answer is
      yes, under `resolved_i686_sse2()` (the same predicate the frontend and
      the vectorizer already use for the 16-byte lowering ceiling);
  (b) "may the i686 backend name an XMM home?" -- currently no.

### 3. The i686 Vec emitters only understand slot images

`src/backend/i686/codegen/intrinsics.rs:3480` `vec_load_image` requires the
operand to be an `Operand::Value` with a stack slot and panics otherwise:

```rust
let slot = self.state.get_slot(v.0)
    .unwrap_or_else(|| panic!("i686 Vec op: value %{} has no stack slot", v.0));
```

`vec_store_result` is symmetric. So even with a register assigned, the
emitters would load from and store to the slot, ignoring the home.

The x86-64 backend solved the same problem: every `sse_*` helper checks
`reg_assignments` first and uses `emit_sse_binary_128` /
`avx_store_dest`, which are home-aware. See
`src/backend/x86/codegen/intrinsics.rs:61`: "Every helper reached from a
routed group checks `reg_assignments`".

### 4. The destructive-form pre-allocation pass is gated on the pool

`src/backend/regalloc.rs:8008` `if !config.xmm_regs.is_empty()` drives
`allocate_vector_registers_destructive` and the f64 scan. With an empty XMM
pool on i686 none of that runs, so the SSE2 chains get no `LCCC_DEBUG_SSE_CHAIN`
trace at all -- which is consistent with observing no output when running it.

## Implementation order

The blockers form a chain, so they must be lifted in this order; each step is
independently testable and independently revertable.

1. **Nameability** (`phys_reg_name`): teach it XMM ids 20..=33 as `xmm0`.. and
   fix every i686 call site that assumes only GPR results. Nothing changes
   behaviour yet -- the pool is still closed -- but it makes step 2
   expressible.

2. **Pool admission**: split the fused predicate into "target has an XMM file"
   and "backend can name it", then admit i686 under `resolved_i686_sse2()`
   *only for values that the emitters can actually home* (step 3 decides
   which). Start with the narrowest set that removes the round trip --
   the destructive 128-bit chain heads and their dying operands -- not the
   whole FP pool. Scalar FP and F64 must stay on the slot path at first:
   the recorded `fptest.c` failure was in exactly that area (an F64 value
   homed where nothing wrote it).

3. **Home-aware emitters**: make `vec_load_image` / `vec_store_result` consult
   `reg_assignments` and skip the memory traffic at both ends, mirroring
   x86-64's `emit_sse_binary_128` contract. `vec_load_image(v, "xmm0")` when
   `v` is homed to `xmm3` becomes `movaps %xmm3, %xmm0` (or nothing when the
   home already is the requested register).

4. **Register conservation**: with eight XMM registers and SSE2's destructive
   two-operand form, a chain with a live accumulator and two operands needs
   three registers and the `xmm2` scratch quarantine interacts (the SSE2
   i32-multiply emulation stages through `%xmm2`; that is now conditional on
   SSE4.1 being absent, which `clobbers_xmm2` already models).

## What must be proven before this ships

The bar is higher than "the benchmark got faster", because the earlier attempt
at this produced a miscompile that the corpus did not catch for a while.

* The recorded failure oracle (`fptest.c`: exit 1 at `-O2` against GCC's 23.0)
  must be in the tree as a gate.
* A differential over the existing regression corpus: every file that
  compiles today must produce identical *program output* at `-O0/-O1/-O2/-O3`
  with the pool closed and open. Assembly is allowed to differ; behaviour is
  not.
* The vectorizer's own corpus (`vectorize_*`, `slp_*`,
  `bb_slp_v7`, `map_*`) must stay byte-identical in behaviour, since they
  exercise exactly the chains being homed.
* A dedicated oracle for the round-trip defect: a loop whose accumulator
  lives across a call (the pool is caller-saved, so `spans_call` must refuse
  those -- `homeable_vector_coverage` already implements this and the
  reasoning is recorded there).
