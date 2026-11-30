//! Collapse a 16-byte aggregate round trip through the integer unit.
//!
//! LCCC has no IR vector type: a `__m128d` / `__m128i` / `__m128` value is a
//! 16-byte aggregate, and an aggregate *value* that crosses a call boundary in
//! a register pair travels as `I128` (see `src/ir/lowering/aggregate_abi.rs`,
//! "packed as I128 in the IR").  When such a function is then inlined -- and
//! every SSE intrinsic wrapper in `include/xmmintrin.h` /
//! `include/emmintrin.h` is `__always_inline__` -- the packing and the
//! unpacking it was written for both survive, and the aggregate round trip
//! becomes eight integer instructions and two GPRs:
//!
//! ```text
//!   %lo  = load %p            (I64)
//!   %hp  = gep %p, 8
//!   %hi  = load %hp           (I64)
//!   %clo = cast %lo -> I128
//!   %chi = cast %hi -> I128
//!   %sh  = shl %chi, 64
//!   %agg = or  %sh, %clo
//!   %dlo = cast shr %agg      -> I64 ; store %q
//!   %shr = lshr %agg, 64
//!   %dhi = cast shr %shr      -> I64 ; store %q + 8
//! ```
//!
//! The net effect of that sequence is a 16-byte copy from `%p` to `%q`, so the
//! integer carrier becomes one `Loaddqu` intrinsic. This is the difference
//! between the stock lowering of `_mm_loadu_pd` and what GCC and Clang emit,
//! and it is why every row of `tests/regression/check_sse2_codegen_matrix.py`
//! used to cost nine more instructions than both oracles: the copy, not the SSE
//! op, was the cost.
//!
//! Correctness is fail-closed and the match is deliberately narrow:
//!
//! * every instruction of the pattern must be in ONE basic block, and each
//!   intermediate value must have exactly one use in the whole function (so
//!   deleting it cannot strand a reader);
//! * the two loads must address `p` and `p + 8` (same base, provable 8-byte
//!   step) and the two stores must address `q` and `q + 8`, so the pattern
//!   really is a whole 16-byte object and never a lane-pair subset;
//! * no memory-clobbering instruction may sit between the loads and the
//!   stores: the rewrite moves the read of `p` later (to the store site), and
//!   a store, call, memcpy, atomic or fence in between could change what `p`
//!   reads;
//! * if `p` and `q` share an object, the ranges must be identical or
//!   non-overlapping. Partial overlap is valid for the original staged
//!   load/store sequence, but the replacement's later 16-byte read could see
//!   the first half-store and produce a different result;
//! * multi-definition value ids (post-phi-coalescing webs) are refused
//!   outright, the same guard `load_forward` and `gvn` use: their content is
//!   position dependent, so a single-use count is not a proof.
//!
//! Pass name for `CCC_DISABLE_PASSES`: "aggcopy16".
//!
//! WHY A PASS AND NOT A BACKEND PEEPHOLE: the pack/unpack pair is separated
//! from the copy it implements by the call/return structure, and it appears in
//! four different backend paths (SSE return, SSE argument, `va_arg`, union
//! member forwarding). Rewriting it once in the IR exposes `Loaddqu` to every
//! backend. On x86 the existing vector-temp forwarding recognizes the paired
//! `Loaddqu`/`Storedqu` operations and folds the copy into the consuming SIMD
//! memory operand; other backends lower the same 16-byte copy operation.

use super::module_symbol_facts::ModuleSymbolFacts;
use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::types::{AddressSpace, IrType};
use crate::ir::provenance::{ChainStep, RootLeaf, chain_step, root_leaf};
use crate::ir::reexports::{Instruction, IrBinOp, IrConst, IrFunction, Operand, Terminator, Value};

/// Bytes covered by the pattern: two 8-byte halves.
const COPY_BYTES: usize = 16;
const HALF: i64 = 8;

/// The identity of a root object the shared IR provenance rules can prove.
/// Unknown roots are represented by `None`, never by the SSA id of an opaque
/// producer such as a pointer load or a call result.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ObjectRoot {
    Global(String),
    Alloca(u32),
    Param { index: usize, noalias: bool },
}

/// Return the unique definition of `value`. Duplicate definitions make the
/// pointer chain position-dependent, so they cannot support an alias proof.
fn unique_def(func: &IrFunction, value: Value) -> Option<&Instruction> {
    let mut found = None;
    for block in &func.blocks {
        for inst in &block.instructions {
            if inst.dest() == Some(value) {
                if found.is_some() {
                    return None;
                }
                found = Some(inst);
            }
        }
    }
    found
}

/// Trace pointer provenance to a typed object root and, when possible, its
/// constant byte offset. This pass uses the canonical `root_leaf` and
/// `chain_step` rules: GEP/Copy/Ptr-to-Ptr-cast chains are followed, while a
/// load, call, integer-pointer conversion, unknown definition, or cycle fails
/// closed. A dynamic GEP offset retains the root but loses only the offset.
fn root_and_offset(func: &IrFunction, start: Value) -> Option<(ObjectRoot, Option<i64>)> {
    let mut cur = start;
    let mut offset = Some(0i64);
    let mut seen = FxHashSet::default();
    for _ in 0..128 {
        if !seen.insert(cur) {
            return None;
        }
        let inst = unique_def(func, cur)?;
        match root_leaf(inst) {
            RootLeaf::Global(name) => return Some((ObjectRoot::Global(name), offset)),
            RootLeaf::Alloca(id) => return Some((ObjectRoot::Alloca(id), offset)),
            RootLeaf::Param(index) => {
                let noalias = func.params.get(index).is_some_and(|param| param.noalias);
                return Some((ObjectRoot::Param { index, noalias }, offset));
            }
            RootLeaf::NotLeaf => {}
        }
        if let Instruction::GetElementPtr { offset: step, .. } = inst {
            let step = match step {
                Operand::Const(IrConst::I64(bytes)) => Some(*bytes),
                Operand::Const(IrConst::I32(bytes)) => Some(i64::from(*bytes)),
                _ => None,
            };
            offset = match (offset, step) {
                (Some(total), Some(step)) => total.checked_add(step),
                _ => None,
            };
        }
        match chain_step(inst) {
            ChainStep::Follow(next) => cur = next,
            ChainStep::Stop => return None,
        }
    }
    None
}

fn same_root(a: &ObjectRoot, b: &ObjectRoot) -> bool {
    match (a, b) {
        (ObjectRoot::Global(a), ObjectRoot::Global(b)) => a == b,
        (ObjectRoot::Alloca(a), ObjectRoot::Alloca(b)) => a == b,
        (ObjectRoot::Param { index: a, .. }, ObjectRoot::Param { index: b, .. }) => a == b,
        _ => false,
    }
}

/// Object/restrict rules for this copy proof: distinct current-frame stack
/// homes cannot alias; a current-frame alloca cannot alias an incoming
/// parameter; a global may alias an ordinary parameter; and two parameters
/// need a restrict/noalias contract. Distinct global names are disjoint when
/// `ModuleSymbolFacts::globals_distinct` proves it (one strong, locally binding
/// definition and no alias/asm-label redirect). Unknown roots never reach this
/// function because `root_and_offset` returns `None` for them.
fn roots_proven_distinct(a: &ObjectRoot, b: &ObjectRoot, facts: &ModuleSymbolFacts) -> bool {
    match (a, b) {
        (ObjectRoot::Alloca(a), ObjectRoot::Alloca(b)) => a != b,
        (ObjectRoot::Global(a), ObjectRoot::Global(b)) => facts.globals_distinct(a, b),
        (ObjectRoot::Alloca(_), ObjectRoot::Global(_))
        | (ObjectRoot::Global(_), ObjectRoot::Alloca(_))
        | (ObjectRoot::Alloca(_), ObjectRoot::Param { .. })
        | (ObjectRoot::Param { .. }, ObjectRoot::Alloca(_)) => true,
        (ObjectRoot::Global(_), ObjectRoot::Param { noalias, .. })
        | (ObjectRoot::Param { noalias, .. }, ObjectRoot::Global(_)) => *noalias,
        (
            ObjectRoot::Param {
                index: a_index,
                noalias: a_noalias,
            },
            ObjectRoot::Param {
                index: b_index,
                noalias: b_noalias,
            },
        ) => a_index != b_index && (*a_noalias || *b_noalias),
    }
}

/// Follow only provenance-preserving edges from `start` until `target` is
/// reached, accumulating the constant byte delta. This relative proof remains
/// available when both pointers share a dynamic GEP: the dynamic offset is
/// already embodied in the common SSA value and cancels out.
fn offset_to_ancestor(func: &IrFunction, start: Value, target: Value) -> Option<i64> {
    let mut current = start;
    let mut offset = 0i64;
    let mut seen = FxHashSet::default();
    for _ in 0..128 {
        if current == target {
            return Some(offset);
        }
        if !seen.insert(current) {
            return None;
        }
        let inst = unique_def(func, current)?;
        if let Instruction::GetElementPtr { offset: step, .. } = inst {
            let step = match step {
                Operand::Const(IrConst::I64(bytes)) => *bytes,
                Operand::Const(IrConst::I32(bytes)) => i64::from(*bytes),
                _ => return None,
            };
            offset = offset.checked_add(step)?;
        }
        match chain_step(inst) {
            ChainStep::Follow(next) => current = next,
            ChainStep::Stop => return None,
        }
    }
    None
}

/// `a - b` in bytes when it is provable: equal pointers are 0; a pointer
/// directly derived from the other has a relative offset even when the shared
/// base has a dynamic GEP; otherwise two chains rooted at the same object must
/// have known absolute offsets. `None` means "cannot prove" -- callers fail
/// closed.
fn offset_from(func: &IrFunction, a: Value, b: Value) -> Option<i64> {
    if a == b {
        return Some(0);
    }
    if let Some(offset) = offset_to_ancestor(func, a, b) {
        return Some(offset);
    }
    if let Some(offset) = offset_to_ancestor(func, b, a) {
        return offset.checked_neg();
    }
    let (a_root, a_offset) = root_and_offset(func, a)?;
    let (b_root, b_offset) = root_and_offset(func, b)?;
    if !same_root(&a_root, &b_root) {
        return None;
    }
    a_offset?.checked_sub(b_offset?)
}

fn is_cst(v: &Operand, want: i64) -> bool {
    match v {
        Operand::Const(IrConst::I64(x)) => *x == want,
        Operand::Const(IrConst::I32(x)) => i64::from(*x) == want,
        _ => false,
    }
}

/// Memory-writing operations and ordering/observation barriers across which
/// this pass may not move the source read. `may_write_memory` is exhaustive;
/// the extra cases cover operations that order or expose memory without
/// writing bytes (fences, atomic/volatile loads, and stack restoration).
fn memory_motion_barrier(inst: &Instruction) -> bool {
    inst.may_write_memory()
        || matches!(
            inst,
            Instruction::Load { volatile: true, .. }
                | Instruction::AtomicLoad { .. }
                | Instruction::AtomicStore { .. }
                | Instruction::AtomicRmw { .. }
                | Instruction::AtomicInc { .. }
                | Instruction::AtomicCmpxchg { .. }
                | Instruction::Fence { .. }
                | Instruction::StackRestore { .. }
                | Instruction::Intrinsic {
                    op: crate::ir::intrinsics::IntrinsicOp::Lfence
                        | crate::ir::intrinsics::IntrinsicOp::Mfence
                        | crate::ir::intrinsics::IntrinsicOp::Sfence,
                    ..
                }
        )
}

/// Immutable facts about one candidate, resolved before any mutation.
struct Candidate {
    block: usize,
    drop: Vec<usize>,
    insert_at: usize,
    dest_ptr: Value,
    src_ptr: Value,
}

/// The alloca a store destination provably belongs to, when it is a stack
/// home. Unknown or non-stack destinations remain opaque to the clobber scan.
fn store_root(func: &IrFunction, ptr: Value) -> Option<u32> {
    match root_and_offset(func, ptr)?.0 {
        ObjectRoot::Alloca(root) => Some(root),
        ObjectRoot::Global(_) | ObjectRoot::Param { .. } => None,
    }
}

/// Whether a 16-byte copy from `src` to `dst` can be proven not to overlap
/// partially. Same-pointer copies are exact; same-object pointers are safe
/// only at offset zero or at least 16 bytes apart. Distinct typed roots follow
/// the same C object/restrict rules as the vectorizer. Unknown roots (notably
/// loaded/call-returned pointers) fail closed instead of being mistaken for
/// pointers outside the current stack frame.
fn provably_disjoint(func: &IrFunction, src: Value, dst: Value, facts: &ModuleSymbolFacts) -> bool {
    if src == dst {
        return true;
    }
    let Some((src_root, src_offset)) = root_and_offset(func, src) else {
        return false;
    };
    let Some((dst_root, dst_offset)) = root_and_offset(func, dst) else {
        return false;
    };
    if same_root(&src_root, &dst_root) {
        return match (src_offset, dst_offset) {
            (Some(src_offset), Some(dst_offset)) => {
                dst_offset.checked_sub(src_offset).is_some_and(|distance| {
                    distance == 0 || distance.unsigned_abs() >= COPY_BYTES as u64
                })
            }
            _ => false,
        };
    }
    roots_proven_distinct(&src_root, &dst_root, facts)
}

pub(crate) fn run(func: &mut IrFunction) -> usize {
    run_with_symbol_facts(func, &ModuleSymbolFacts::default(), true)
}

/// `value_lane_extracts`: may this pass introduce VALUE forms -- a
/// `VecExtractLane*` intrinsic or a by-value call argument whose operand is
/// the vector itself rather than its address?  True on x86-64 (the emitters
/// produce `movss`/`movsd`/`movd`/`movq`/`pextr*` from a register image, and
/// the call sequence stages a vector register from one); false on targets
/// whose backends implement only the pointer form (i686's
/// `reject_value_form` ICEs on a value-form extract) or that never route
/// x86 SIMD shapes here at all.  Only the scalar-lane store-to-load
/// forwarding and the carrier-to-argument forwarding are gated: every other
/// rewrite in this pass removes or substitutes existing instructions
/// without minting new operand kinds.
pub(crate) fn run_with_symbol_facts(
    func: &mut IrFunction,
    facts: &ModuleSymbolFacts,
    value_lane_extracts: bool,
) -> usize {
    let mut total = 0;
    // Each successful rewrite removes at least five instructions, so the loop
    // terminates; the bound is a belt-and-braces guard for a malformed IR.
    for _ in 0..4096 {
        let Some(c) = find_one(func, facts) else {
            break;
        };
        apply(func, &c);
        total += 1;
    }
    let mut collapsed = 0;
    // Round-trip forwarding can expose a carrier collapse and vice versa
    // (a forwarded vector feeds a staging slot whose reload was the only
    // thing keeping the carrier split alive), so iterate the pair to a
    // fixpoint; each round removes at least one instruction, and the bound
    // is a belt-and-braces guard against malformed IR.
    //
    // The purge runs INSIDE the loop: a collapse or forward removes the
    // only READ of a staging home, and the dead store left behind is often
    // the one non-return use that keeps the next collapse fail-closed.
    // Observed on `__m128i v = _mm_setzero_si128(); v = f(p); return v;`:
    // the forwarder hands the carrier reload to the home's reader, the
    // reload's remaining use is the (now unreadable) home store, and only
    // after that store is purged does the carrier collapse see a
    // return-only reload.  The generic DSE phases all ran before this
    // pass, so nobody else retires these stores — unpurged they survive
    // to codegen as two stores plus the frame slot (measured: 12
    // instructions instead of 5 on `return f()`).
    for _ in 0..8 {
        let round = forward_vector_roundtrips(func)
            + collapse_carrier_reloads(func)
            + kill_overwritten_vec16_stores(func)
            + if value_lane_extracts {
                forward_scalar_lane_loads(func)
                    + forward_param_lane_loads(func)
                    + forward_carriers_to_call_arguments(func)
                    + load_register_results_for_call_arguments(func)
            } else {
                0
            };
        // Last, and only when nothing else matched: every rewrite above
        // reads the two-store shape, and a pair that has a reader to hand
        // its carrier to is dead after that and goes with the purge.
        let round = if round == 0 && value_lane_extracts {
            merge_carrier_half_stores(func)
        } else {
            round
        };
        if round == 0 {
            break;
        }
        collapsed += round;
        purge_unread_local_stores(func);
    }
    // One unconditional purge: the rewrites above may have completed in an
    // EARLIER invocation of this pass (the pipeline runs it more than once),
    // leaving a dead zero-fill or staging store behind with zero productive
    // rounds here — observed as a lone `pxor` + frame slot surviving on
    // `__m128i v = _mm_setzero_si128(); v = f(p); return v;` once the
    // carrier collapse started firing a pipeline iteration sooner.  The
    // purge is idempotent and fully proof-gated, so running it when there
    // is nothing to do costs one scan and changes nothing.
    purge_unread_local_stores(func);
    sink_second_return_sets(func);
    total + collapsed
}

/// Move every `SetReturn*Second` to immediately before its block's
/// `Return`.
///
/// `SetReturn*Second` pins the second return register (`%xmm1` for the
/// two-eightbyte `[Sse, Sse]` shapes) from its emission point to the
/// `ret`, but the lane-extract and staging emitters treat `%xmm1` as free
/// scratch — any instruction the rewrites above leave inside that window
/// silently destroys the high half of the return value (caught by the
/// SysV ABI differential on `struct { v2f; v2i }`: the lane-0 extract's
/// `movdqu %xmm0, %xmm1` staging overwrote the just-placed high
/// eightbyte).  The only observer of the pinned register is the `Return`
/// itself, so sinking the set to the terminator is semantically free and
/// collapses the hazard window to zero instructions.  Call-like
/// instructions and `GetReturn*Second` never sit between a correct set
/// and its return (they clobber/read the same registers), so crossing
/// them is refused — fail closed, keep the original position.
fn sink_second_return_sets(func: &mut IrFunction) {
    for block in &mut func.blocks {
        if !matches!(block.terminator, Terminator::Return(_)) {
            continue;
        }
        let n = block.instructions.len();
        let Some(si) = block.instructions.iter().position(|i| {
            matches!(
                i,
                Instruction::SetReturnF64Second { .. }
                    | Instruction::SetReturnF32Second { .. }
                    | Instruction::SetReturnF128Second { .. }
            )
        }) else {
            continue;
        };
        if si + 1 == n {
            continue; // already adjacent to the terminator
        }
        let blocked = block.instructions[si + 1..].iter().any(|i| {
            matches!(
                i,
                Instruction::Call { .. }
                    | Instruction::CallIndirect { .. }
                    | Instruction::InlineAsm { .. }
                    | Instruction::GetReturnF64Second { .. }
                    | Instruction::GetReturnF32Second { .. }
                    | Instruction::GetReturnF128Second { .. }
                    | Instruction::SetReturnF64Second { .. }
                    | Instruction::SetReturnF32Second { .. }
                    | Instruction::SetReturnF128Second { .. }
            )
        });
        if blocked {
            continue;
        }
        let span = block.span_at(si);
        let set = block.remove_inst(si);
        let end = block.instructions.len();
        block.insert_inst(end, set, span);
    }
}

/// Delete every store to a stack object that is provably never read and
/// never escapes — and then the object itself (alloca plus derived GEPs),
/// unless it is a parameter home the prologue writes behind the IR's back.
///
/// The proof is a closed-world walk over the object's pointer web, fail
/// closed at every step: starting from each non-volatile `Alloca`, a derived
/// pointer may be used ONLY as a `GetElementPtr` base (extending the web) or
/// as the POINTER of a plain non-volatile store whose value operand is not
/// itself in the web.  Any other use — a load of any kind, an intrinsic, a
/// call argument, a store of the pointer AS a value, a terminator operand, a
/// volatile or non-default-address-space access, a GEP whose OFFSET is in
/// the web — keeps the object and every store to it.  Multi-definition ids
/// are refused outright, same as every other proof in this pass.
fn purge_unread_local_stores(func: &mut IrFunction) {
    let multi_def = super::gvn::find_multi_def_values(func);
    let mut allocas: Vec<Value> = Vec::new();
    // Every value id read anywhere (instruction operands and terminators):
    // the zero-fill intrinsics carry a VALUE destination alongside their
    // pointer write, and deleting one is only sound when that value is
    // provably unused.
    let mut used_values: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            inst.for_each_used_value(|v| {
                used_values.insert(v);
            });
            if let Instruction::Alloca {
                dest,
                volatile: false,
                semantic_volatile: false,
                ..
            } = inst
            {
                if !multi_def.contains(&dest.0) {
                    allocas.push(*dest);
                }
            }
        }
        block.terminator.for_each_used_value(|v| {
            used_values.insert(v);
        });
    }

    'alloca: for root in allocas {
        // Pointer web: the alloca plus every GEP chained off it.
        let mut web: FxHashSet<u32> = FxHashSet::default();
        web.insert(root.0);
        loop {
            let before = web.len();
            for block in &func.blocks {
                for inst in &block.instructions {
                    if let Instruction::GetElementPtr {
                        dest, base, offset, ..
                    } = inst
                    {
                        if web.contains(&base.0)
                            && !matches!(offset, Operand::Value(v) if web.contains(&v.0))
                            && !multi_def.contains(&dest.0)
                        {
                            web.insert(dest.0);
                        }
                    }
                }
            }
            if web.len() == before {
                break;
            }
        }

        // Every use of every web pointer must be a GEP base (already walked)
        // or the pointer of a deletable plain store.
        for block in &func.blocks {
            for inst in &block.instructions {
                let mut touches = false;
                inst.for_each_used_value(|v| {
                    if web.contains(&v) {
                        touches = true;
                    }
                });
                if !touches {
                    continue;
                }
                let ok = match inst {
                    // The GEP's own result must have made it INTO the web
                    // (multi-def dests were refused above): otherwise the
                    // derived pointer is an untracked alias of the object.
                    Instruction::GetElementPtr {
                        dest, base, offset, ..
                    } => {
                        web.contains(&dest.0)
                            && web.contains(&base.0)
                            && !matches!(offset, Operand::Value(v) if web.contains(&v.0))
                    }
                    Instruction::Store {
                        ptr,
                        val,
                        seg_override: AddressSpace::Default,
                        volatile: false,
                        ..
                    } => {
                        web.contains(&ptr.0)
                            && !matches!(val, Operand::Value(v) if web.contains(&v.0))
                    }
                    // A whole-vector store INTO the object: a plain write,
                    // deletable like `Store` — the stored value must not be
                    // a web pointer and both pointer slots must stay inside
                    // the web (the intrinsic names the destination twice).
                    Instruction::Intrinsic {
                        dest: None,
                        op,
                        dest_ptr: Some(dp),
                        args,
                    } if is_vec16_store_op(*op) => {
                        web.contains(&dp.0)
                            && matches!(
                                args.as_slice(),
                                [val, Operand::Value(p2), _]
                                    if web.contains(&p2.0)
                                        && !matches!(val, Operand::Value(v) if web.contains(&v.0))
                            )
                    }
                    // A zero-fill INTO the object (`_mm_setzero_*` written
                    // straight to the variable's home): a plain write of
                    // constant bytes, deletable like `Store` — but only when
                    // its VALUE destination is provably unused, because the
                    // instruction also defines the zero vector as an SSA
                    // value and deleting a used definition is never sound.
                    Instruction::Intrinsic {
                        dest: Some(zdest),
                        op,
                        dest_ptr: Some(dp),
                        args,
                    } if is_zero_fill_op(*op) => {
                        args.is_empty() && web.contains(&dp.0) && !used_values.contains(&zdest.0)
                    }
                    // A whole-vector load FROM the object whose result is
                    // provably unused: a read in form only.  The collapse
                    // rounds orphan these (the forwarder rewrote the load's
                    // consumers), and left in place the dead read pins the
                    // object's zero-prefill — observed as a lone `pxor`
                    // plus a frame slot after everything else collapsed.
                    Instruction::Intrinsic {
                        dest: Some(ld),
                        op,
                        dest_ptr: None,
                        args,
                    } if is_vec16_load_op(*op) => {
                        matches!(
                            args.as_slice(),
                            [Operand::Value(p), Operand::Const(_)] if web.contains(&p.0)
                        ) && !used_values.contains(&ld.0)
                    }
                    _ => false,
                };
                if !ok {
                    continue 'alloca;
                }
            }
            let mut in_term = false;
            block.terminator.for_each_used_value(|v| {
                if web.contains(&v) {
                    in_term = true;
                }
            });
            if in_term {
                continue 'alloca;
            }
        }

        // Proven write-only and local: every store to the web is dead, and
        // once the stores are gone nothing reads a web pointer at all (the
        // proof above admitted ONLY GEP-base and store-pointer uses), so the
        // GEPs and the alloca itself are dead too.  Parameter homes are the
        // one exception: the prologue writes them through `param_alloca_values`
        // identity, so the slot must survive even when IR-visible stores die.
        // Retiring the object matters as much as retiring the stores — a
        // surviving 16-byte/16-align alloca costs 32 frame bytes (slot plus
        // alignment padding) that no later pass reclaims, because generic DCE
        // must preserve allocas in any function that contains a call
        // (measured on `_mm_add_epi32(f(p), w)`: 184- vs 152-byte frame).
        let drop_object = !func.param_alloca_values.iter().any(|pv| *pv == root);
        for block in &mut func.blocks {
            let mut i = 0;
            while i < block.instructions.len() {
                let drop = match &block.instructions[i] {
                    Instruction::Store { ptr, .. } => web.contains(&ptr.0),
                    Instruction::Intrinsic {
                        dest: None,
                        op,
                        dest_ptr: Some(dp),
                        ..
                    } => is_vec16_store_op(*op) && web.contains(&dp.0),
                    Instruction::Intrinsic {
                        dest: Some(_),
                        op,
                        dest_ptr: Some(dp),
                        ..
                    } => is_zero_fill_op(*op) && web.contains(&dp.0),
                    Instruction::Intrinsic {
                        dest: Some(ld),
                        op,
                        dest_ptr: None,
                        args,
                    } => {
                        is_vec16_load_op(*op)
                            && matches!(
                                args.as_slice(),
                                [Operand::Value(p), Operand::Const(_)] if web.contains(&p.0)
                            )
                            && !used_values.contains(&ld.0)
                    }
                    Instruction::Alloca { dest, .. } | Instruction::GetElementPtr { dest, .. } => {
                        drop_object && web.contains(&dest.0)
                    }
                    _ => false,
                };
                if drop {
                    block.remove_inst(i);
                } else {
                    i += 1;
                }
            }
        }
    }
}

/// Collapse the OTHER direction of the same carrier round trip: an `I128`
/// SSA value (typically an `[Sse, SseUp]` call result) split into two `I64`
/// halves, staged through a stack home, and immediately read back whole:
///
/// ```text
///   %lo = cast %x           (I128 -> I64)
///   store %lo  -> %a        (I64)
///   %sh = lshr %x, 64       (I128)
///   %hi = cast %sh          (I128 -> I64)
///   store %hi  -> %a + 8    (I64)
///   %v  = VecLoadI64x2 %a   ; reads exactly the 16 bytes just stored
/// ```
///
/// `%v` is bit-for-bit `%x` (lane 0 = bits 63:0, lane 1 = bits 127:64 —
/// little-endian lane order is the memory order the two stores wrote), so
/// every use of `%v` is rewritten to `%x` and the load is dropped.  The
/// stores, casts, shift and home then die by the ordinary dead-code rules
/// once nothing reads the home.  This is the `return f()` / `struct wrap
/// w = { f() };` shape for a 16-byte vector aggregate: without the rewrite
/// the call result takes a `movdqu` + two 64-bit reloads + two stores + a
/// `movdqu` round trip that costs ten instructions and two
/// store-to-load-forwarding stalls on the return path (RH-09iii).
///
/// Fail-closed discipline, same as `find_one`:
///
/// * every pattern piece sits in ONE block, the stores strictly before the
///   load;
/// * the addresses are proven with `offset_from` (same provenance rules as
///   the forward match): low store at the load address, high store exactly
///   8 bytes above;
/// * no memory-motion barrier between the first matched store and the
///   load, the two matched stores themselves excepted — any other store,
///   call, fence, atomic or volatile access declines;
/// * both stores are plain `I64`/default-address-space/non-volatile;
/// * `%x` and `%v` are single-definition values (`find_multi_def_values`),
///   so the substitution cannot change a position-dependent web.
/// The four whole-register 16-byte vector LOAD intrinsics.  They differ
/// only in lane interpretation; all read exactly 16 bytes at `ptr + off`
/// into one XMM-class SSA value, so for bit-identity reasoning they are
/// interchangeable.
fn is_vec16_load_op(op: crate::ir::intrinsics::IntrinsicOp) -> bool {
    use crate::ir::intrinsics::IntrinsicOp as I;
    matches!(
        op,
        I::VecLoadI64x2 | I::VecLoadI32x4 | I::VecLoadF32x4 | I::VecLoadF64x2
    )
}

/// The four whole-register 16-byte vector STORE intrinsics (same lane
/// interpretations as [`is_vec16_load_op`]; all write exactly 16 bytes).
fn is_vec16_store_op(op: crate::ir::intrinsics::IntrinsicOp) -> bool {
    use crate::ir::intrinsics::IntrinsicOp as I;
    matches!(
        op,
        I::VecStoreI64x2 | I::VecStoreI32x4 | I::VecStoreF32x4 | I::VecStoreF64x2
    )
}

/// 16-byte vector COMPUTE ops whose every `Operand::Value` argument is
/// consumed as whole-register vector DATA (through `sse_load_arg` /
/// `vec_arg_mem` and the AVX loaders, all of which read a value's 16-byte
/// slot) — never as a pointer, lane index, shift count or other scalar.
/// The allowlist is the safety proof for substituting an `[Sse, SseUp]`
/// call carrier into an argument position: loads, gathers, broadcasts and
/// every other op with a POINTER value argument stay out, as do the
/// irregular multi-role ops (`VecMaskedAddValueI32x4`, `VecSadalpI32x4`,
/// `VecSmlalLo/HiI32x4`), so an unproven consumer fails the gate instead
/// of guessing.
fn is_vec16_value_compute_op(op: crate::ir::intrinsics::IntrinsicOp) -> bool {
    use crate::ir::intrinsics::IntrinsicOp as I;
    matches!(
        op,
        // Arithmetic (integer lanes).
        I::VecAddI8x16 | I::VecAddI16x8 | I::VecAddI32x4 | I::VecAddI64x2
            | I::VecAddSatI8x16
            | I::VecSubI8x16 | I::VecSubI16x8 | I::VecSubI32x4 | I::VecSubI64x2
            | I::VecMulI16x8 | I::VecMulI32x4 | I::VecMulI64x2 | I::VecMulHiU16x8
            // Arithmetic (FP lanes).
            | I::VecAddF32x4 | I::VecAddF64x2
            | I::VecSubF32x4 | I::VecSubF64x2
            | I::VecMulF32x4 | I::VecMulF64x2
            | I::VecDivF32x4 | I::VecDivF64x2
            | I::VecSqrtF32x4 | I::VecSqrtF64x2
            | I::VecRoundF32x4 | I::VecRoundF64x2
            | I::VecFmaF32x4 | I::VecFmaF64x2
            | I::VecFmsF32x4 | I::VecFmsF64x2
            | I::VecFnmaF32x4 | I::VecFnmaF64x2
            | I::VecFnmsF32x4 | I::VecFnmsF64x2
            // Bitwise.
            | I::VecAndI8x16 | I::VecAndI16x8 | I::VecAndI32x4 | I::VecAndI64x2
            | I::VecAndNotI32x4
            | I::VecOrI8x16 | I::VecOrI16x8 | I::VecOrI32x4 | I::VecOrI64x2
            | I::VecXorI8x16 | I::VecXorI16x8 | I::VecXorI32x4 | I::VecXorI64x2
            | I::VecXorF32x4 | I::VecXorF64x2
            // Min/max and compares.
            | I::VecMinI8x16 | I::VecMinU8x16 | I::VecMinI16x8 | I::VecMinU32x4
            | I::VecMaxI8x16 | I::VecMaxU8x16 | I::VecMaxI16x8 | I::VecMaxU32x4
            | I::VecSminI32x4 | I::VecSmaxI32x4
            | I::VecMinF32x4 | I::VecMinF64x2
            | I::VecMaxF32x4 | I::VecMaxF64x2
            | I::VecCmpI8x16 | I::VecCmpI16x8 | I::VecCmpI32x4 | I::VecCmpI64x2
            | I::VecCmpF32x4 | I::VecCmpF64x2
            | I::VecBlendvI8x16 | I::VecBlendvI16x8 | I::VecBlendvI32x4
            | I::VecBlendvF32x4 | I::VecBlendvF64x2
            // Shifts, rotates, shuffles (counts/immediates are consts).
            | I::VecShlI16x8 | I::VecShlI32x4 | I::VecShlI64x2
            | I::VecLShrI16x8 | I::VecLShrI32x4 | I::VecLShrI64x2
            | I::VecAShrI16x8 | I::VecAShrI32x4
            | I::VecShlvI32x4 | I::VecShlvI64x2
            | I::VecLShrvI32x4 | I::VecLShrvI64x2
            | I::VecAShrvI32x4
            | I::VecRotlI32x4 | I::VecShufdI32x4 | I::VecShufbI32x4
            | I::VecUnpackLoI8x16
            // Reductions and lane extracts (consumed lanes → scalar dest).
            | I::VecHorizontalAddI32x4 | I::VecHorizontalAddI64x2
            | I::VecHorizontalAddF32x4 | I::VecHorizontalAddF64x2
            | I::VecHorizontalMaxI32x4
            | I::VecExtractLaneI16x8
            | I::VecExtractLaneI32x4 | I::VecExtractLaneI64x2
            | I::VecExtractLaneF32x4 | I::VecExtractLaneF64x2
    )
}

/// May the uses of `v` (a whole-register 16-byte vector SSA value) be
/// rewritten to read an `[Sse, SseUp]` I128 call carrier instead?  True
/// only when EVERY use is one of the three proven consumer paths:
///
/// * a `Return` operand — the backend's vector128 return path reads the
///   carrier's slot (or forwards `%xmm0` directly);
/// * a vector-data argument of a compute op from the
///   [`is_vec16_value_compute_op`] allowlist — those emitters read the
///   16-byte slot that `emit_call_store_vector128` fills and marks wide;
/// * the PAYLOAD (argument 0) of a whole-vector 16-byte store — the same
///   slot-read discipline, with the pointer argument positions checked to
///   NOT be `v`.
///
/// Anything else — a scalar `Store`/`Cast`/`BinOp`/`Copy`, a call
/// argument, an intrinsic `dest_ptr`, a load's pointer operand, a
/// non-return terminator — fails closed: those consumers route I128
/// values through the GP-register splitter or reinterpret the value as an
/// address, and the substitution must never feed them.
fn carrier_substitution_uses_safe(func: &IrFunction, v: Value) -> bool {
    for b in &func.blocks {
        for inst in &b.instructions {
            let mut used_here = false;
            inst.for_each_used_value(|u| {
                if u == v.0 {
                    used_here = true;
                }
            });
            if !used_here {
                continue;
            }
            let safe = match inst {
                Instruction::Intrinsic {
                    op, dest_ptr, args, ..
                } => {
                    if matches!(dest_ptr, Some(dp) if dp.0 == v.0) {
                        false
                    } else if is_vec16_value_compute_op(*op) {
                        true
                    } else if is_vec16_store_op(*op) {
                        // Payload position only: args[1] is the pointer.
                        matches!(args.first(), Some(Operand::Value(a0)) if a0.0 == v.0)
                            && !args
                                .iter()
                                .skip(1)
                                .any(|a| matches!(a, Operand::Value(av) if av.0 == v.0))
                    } else {
                        false
                    }
                }
                _ => false,
            };
            if !safe {
                return false;
            }
        }
        let mut term_uses = false;
        b.terminator.for_each_used_value(|u| {
            if u == v.0 {
                term_uses = true;
            }
        });
        if term_uses && !matches!(&b.terminator, Terminator::Return(_)) {
            return false;
        }
    }
    true
}

/// The zero-fill intrinsics: a constant write of 16/32/64 zero bytes to
/// `dest_ptr` that ALSO defines the zero vector as an SSA value.  For the
/// write-only purge they are plain stores; the value destination is the
/// caller's problem (deletable only when provably unused).
fn is_zero_fill_op(op: crate::ir::intrinsics::IntrinsicOp) -> bool {
    use crate::ir::intrinsics::IntrinsicOp as I;
    matches!(
        op,
        I::Setzero128 | I::SetzeroPs128 | I::Setzero256 | I::Setzero512
    )
}

/// Replace every use of `v` with `x` (instruction operands and terminators,
/// all blocks) and remove `v`'s defining instruction.  `v` must be a
/// single-definition value; `x`'s definition dominates `v`'s by
/// construction in both callers (same block, strictly earlier).
fn substitute_and_drop(func: &mut IrFunction, v: Value, x: Value) {
    for block in &mut func.blocks {
        let drop_at = block
            .instructions
            .iter()
            .position(|inst| inst.dest() == Some(v));
        if let Some(at) = drop_at {
            block.remove_inst(at);
        }
        for inst in &mut block.instructions {
            inst.for_each_operand_mut(|op| {
                if matches!(op, Operand::Value(u) if *u == v) {
                    *op = Operand::Value(x);
                }
            });
        }
        block.terminator.for_each_operand_mut(|op| {
            if matches!(op, Operand::Value(u) if *u == v) {
                *op = Operand::Value(x);
            }
        });
    }
}

/// Forward a whole-vector store straight to a whole-vector reload of the
/// same 16 bytes:
///
/// ```text
///   VecStore<T>  %val -> %p + off      ; writes all 16 bytes
///   ...                                ; no memory-motion barrier
///   %v = VecLoad<U> %p + off           ; reads the same 16 bytes
/// ```
///
/// `%v` is bit-for-bit `%val` — both live in the XMM register file and the
/// lane types only label the bits — so every use of `%v` is rewritten to
/// `%val` and the load is dropped.  This is the post-vectorizer staging
/// shape (`_mm_add_epi32(f(p), w)` stores the sum into a private home and
/// reloads it for the return; `_mm_set1_ps(x)` is stored and reloaded as
/// I64x2 before a call), measured at two instructions and one
/// store-to-load-forwarding stall per occurrence.
///
/// Fail-closed discipline, same as the carrier collapse: single block,
/// backward scan from the load so the LATEST store wins, any intervening
/// memory-motion barrier declines (every other store IS a barrier, so a
/// clobbered slot can never forward), addresses proven with `offset_from`,
/// single-definition values only, and the argument shapes are matched
/// exactly (`[val, ptr, off]` / `[ptr, off]` with constant offsets) so any
/// future intrinsic signature change fails the match instead of silently
/// mis-pairing.
fn forward_vector_roundtrips(func: &mut IrFunction) -> usize {
    let mut total = 0;
    loop {
        let Some((v, val)) = find_vector_roundtrip(func) else {
            break;
        };
        substitute_and_drop(func, v, val);
        total += 1;
    }
    total
}

/// Locate one forwardable store/reload pair: `(reload dest, stored value)`.
fn find_vector_roundtrip(func: &IrFunction) -> Option<(Value, Value)> {
    let multi_def = super::gvn::find_multi_def_values(func);
    for block in &func.blocks {
        'load: for (li, inst) in block.instructions.iter().enumerate() {
            let Instruction::Intrinsic {
                dest: Some(v),
                op: load_op,
                dest_ptr: None,
                args,
            } = inst
            else {
                continue;
            };
            if !is_vec16_load_op(*load_op) || multi_def.contains(&v.0) {
                continue;
            }
            let [Operand::Value(q), off_arg] = args.as_slice() else {
                continue;
            };
            let load_off = match off_arg {
                Operand::Const(IrConst::I64(n)) => *n,
                Operand::Const(IrConst::I32(n)) => i64::from(*n),
                _ => continue,
            };

            // Walk BACKWARD: the first store hit is the latest one — the
            // one whose bytes the load observes.  Anything else that can
            // move memory declines before an older store can mis-match.
            for si in (0..li).rev() {
                let cand = &block.instructions[si];
                if let Instruction::Intrinsic {
                    dest: None,
                    op: store_op,
                    dest_ptr: Some(_),
                    args: sargs,
                } = cand
                {
                    if is_vec16_store_op(*store_op) {
                        let [Operand::Value(val), Operand::Value(p2), soff_arg] = sargs.as_slice()
                        else {
                            continue 'load;
                        };
                        let store_off = match soff_arg {
                            Operand::Const(IrConst::I64(n)) => *n,
                            Operand::Const(IrConst::I32(n)) => i64::from(*n),
                            _ => continue 'load,
                        };
                        let Some(delta) = offset_from(func, *q, *p2) else {
                            continue 'load; // may alias: fail closed
                        };
                        if delta + load_off != store_off || multi_def.contains(&val.0) || *val == *v
                        {
                            continue 'load;
                        }
                        // The forwarded value must come from a vector
                        // intrinsic (broadcast, arithmetic, load…): a true
                        // XMM-class SSA value every consumer can read.  An
                        // I128 call carrier stored via VecStore would trip
                        // the same backend hole the carrier collapse fails
                        // closed on (see collapse_carrier_reloads).
                        let vector_producer = matches!(
                            unique_def(func, *val),
                            Some(Instruction::Intrinsic { dest: Some(_), .. })
                        );
                        if !vector_producer {
                            continue 'load;
                        }
                        return Some((*v, *val));
                    }
                }
                if memory_motion_barrier(cand) {
                    continue 'load;
                }
            }
        }
    }
    None
}

/// Forward a SCALAR load out of a whole-vector 16-byte store as a lane
/// extract: `VecStore<T>x<N> X -> [w+s]` followed by `Load <scalar> from
/// [w+s+k*size]` becomes `VecExtractLane(X, k)` — the store-to-load round
/// trip through the stack (4-7 cycle store-forward latency plus a frame
/// slot) is replaced by a register-file lane read (lane 0: one `movss` /
/// `movsd` / `movd` / `movq`; other lanes: shuffle + move).
///
/// Observed shape (`float f(const float *p) { __m128 v = mkf(p); return
/// _mm_cvtss_f32(v); }`): the callee's result is stored to `v`'s home and
/// lane 0 reloaded as an F32 — after this rewrite and the write-only purge
/// the function is `call; ret` with no frame, exactly the oracle output.
///
/// Fail-closed discipline, same as the carrier collapse: single block,
/// backward scan so the LATEST store wins, every intervening barrier
/// declines, addresses proven with `offset_from`, single-definition values
/// only, exact argument-shape matches, and the lane byte range must sit
/// wholly inside the stored 16 bytes at a lane-aligned offset.  The lane
/// EXTRACT op is chosen by the SCALAR type (bytes are bytes: an F64 read
/// of two F32 lanes is a legal pun and extracts the same bits).
fn forward_scalar_lane_loads(func: &mut IrFunction) -> usize {
    use crate::ir::intrinsics::IntrinsicOp as I;
    let mut total = 0;
    loop {
        let multi_def = super::gvn::find_multi_def_values(func);
        let mut found: Option<(usize, usize, Value, Value, I, i64)> = None;
        'outer: for (bi, block) in func.blocks.iter().enumerate() {
            'load: for (li, inst) in block.instructions.iter().enumerate() {
                let Instruction::Load {
                    dest: d,
                    ptr,
                    ty,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                } = inst
                else {
                    continue;
                };
                let (size, extract_op) = match ty {
                    IrType::F32 => (4i64, I::VecExtractLaneF32x4),
                    IrType::F64 => (8, I::VecExtractLaneF64x2),
                    IrType::I32 => (4, I::VecExtractLaneI32x4),
                    IrType::I64 => (8, I::VecExtractLaneI64x2),
                    _ => continue,
                };
                if multi_def.contains(&d.0) {
                    continue;
                }
                for si in (0..li).rev() {
                    let cand = &block.instructions[si];
                    if let Instruction::Intrinsic {
                        dest: None,
                        op: store_op,
                        dest_ptr: Some(_),
                        args: sargs,
                    } = cand
                    {
                        if is_vec16_store_op(*store_op) {
                            let [Operand::Value(x), Operand::Value(p2), soff_arg] =
                                sargs.as_slice()
                            else {
                                continue 'load;
                            };
                            let store_off = match soff_arg {
                                Operand::Const(IrConst::I64(n)) => *n,
                                Operand::Const(IrConst::I32(n)) => i64::from(*n),
                                _ => continue 'load,
                            };
                            let Some(delta) = offset_from(func, *ptr, *p2) else {
                                continue 'load; // may alias: fail closed
                            };
                            let pos = delta - store_off;
                            if pos < 0
                                || pos + size > 16
                                || pos % size != 0
                                || multi_def.contains(&x.0)
                                || x.0 == d.0
                            {
                                continue 'load;
                            }
                            // The payload must be a whole-register 16-byte
                            // producer — a vector intrinsic result or an
                            // [Sse, SseUp] call carrier.  Anything else
                            // (and any unknown producer) fails closed: the
                            // extract emitters read 16 bytes of `x`'s
                            // home, which only those producers guarantee.
                            let wide_producer = match unique_def(func, *x) {
                                Some(Instruction::Intrinsic { dest: Some(_), .. }) => true,
                                Some(
                                    Instruction::Call { info, .. }
                                    | Instruction::CallIndirect { info, .. },
                                ) => info.ret_is_vector128,
                                _ => false,
                            };
                            if !wide_producer {
                                continue 'load;
                            }
                            found = Some((bi, li, *d, *x, extract_op, pos / size));
                            break 'outer;
                        }
                    }
                    if memory_motion_barrier(cand) {
                        continue 'load;
                    }
                }
            }
        }
        let Some((bi, li, d, x, op, lane)) = found else {
            break;
        };
        func.blocks[bi].instructions[li] = Instruction::Intrinsic {
            dest: Some(d),
            op,
            dest_ptr: None,
            args: vec![Operand::Value(x), Operand::Const(IrConst::I32(lane as i32))],
        };
        total += 1;
    }
    total
}

/// Destination of a full-width 16-byte store, as `(pointer id, offset)`:
/// the `VecStore*` family (`args`: value, pointer, offset) and the
/// slot-to-slot `Storedqu` copy (writes 16 bytes at its `dest_ptr`).
fn vec16_store_dest(inst: &Instruction) -> Option<(u32, i64)> {
    let Instruction::Intrinsic {
        dest: None,
        op,
        dest_ptr: Some(dp),
        args,
    } = inst
    else {
        return None;
    };
    if is_vec16_store_op(*op) {
        let Some(Operand::Value(p)) = args.get(1) else {
            return None;
        };
        // The emitters keep `dest_ptr` and the pointer argument in sync;
        // treat any divergence as an unknown store (fail closed).
        if dp.0 != p.0 {
            return None;
        }
        let off = match args.get(2) {
            Some(Operand::Const(c)) => c.to_i64()?,
            None => 0,
            _ => return None,
        };
        Some((p.0, off))
    } else if matches!(op, crate::ir::intrinsics::IntrinsicOp::Storedqu) {
        Some((dp.0, 0))
    } else {
        None
    }
}

/// An alloca whose ADDRESS provably never escapes: every mention across
/// the function sits in a pointer slot of the 16-byte vector move family
/// (`VecStore*` pointer/`dest_ptr`, `Storedqu`/`Loaddqu` source, pure
/// `VecLoad*` base).  Such a slot cannot alias any pointer not derived
/// from it — and derivation (GEP, cast, call, scalar store of the
/// address) is exactly what disqualifies.
fn non_escaping_vec_slot(func: &IrFunction, a: u32) -> bool {
    use crate::ir::intrinsics::IntrinsicOp as I;
    let mut is_alloca = false;
    for inst in func.blocks.first().map_or(&[][..], |b| &b.instructions) {
        if let Instruction::Alloca {
            dest,
            volatile: false,
            semantic_volatile: false,
            ..
        } = inst
        {
            if dest.0 == a {
                is_alloca = true;
                break;
            }
        }
    }
    if !is_alloca {
        return false;
    }
    for block in &func.blocks {
        for inst in &block.instructions {
            let mut mentioned = false;
            inst.for_each_used_value(|v| {
                if v == a {
                    mentioned = true;
                }
            });
            if !mentioned {
                continue;
            }
            // Position-exact: the id must sit ONLY in pointer slots.  An
            // appearance in a value or offset position (storing or
            // computing with the address itself) is an escape.
            let ok = match inst {
                Instruction::Intrinsic {
                    op, dest_ptr, args, ..
                } => {
                    if is_vec16_store_op(*op) {
                        // args: [value, pointer, offset] — pointer only.
                        !matches!(args.first(), Some(Operand::Value(v)) if v.0 == a)
                            && !args
                                .iter()
                                .skip(2)
                                .any(|arg| matches!(arg, Operand::Value(v) if v.0 == a))
                    } else if matches!(op, I::Storedqu | I::Loaddqu) {
                        // Single pointer argument (plus `dest_ptr`): every
                        // mention is a pointer role.
                        true
                    } else {
                        crate::backend::stack_layout::copy_coalescing::is_pure_vec_load(op)
                            && matches!(args.first(), Some(Operand::Value(v)) if v.0 == a)
                            && !args
                                .iter()
                                .skip(1)
                                .any(|arg| matches!(arg, Operand::Value(v) if v.0 == a))
                            && dest_ptr.is_none()
                    }
                }
                _ => false,
            };
            if !ok {
                return false;
            }
        }
        let mut term_use = false;
        block.terminator.for_each_used_value(|v| {
            if v == a {
                term_use = true;
            }
        });
        if term_use {
            return false;
        }
    }
    true
}

/// May `inst` sit between a 16-byte store to `[p, p+16)` and the
/// same-address store that overwrites it, without observing the dead
/// bytes?  Writes never block — the killer overwrites the full region
/// either way — so only potential READS (and ordering primitives) do.
///
/// Two disjointness proofs apply, either sufficing:
/// * `p_clean` — the DEAD destination is a non-escaping staging slot: no
///   pointer not derived from `p` can reach it (and derivation is exactly
///   what `non_escaping_vec_slot` excludes), so every instruction that
///   does not mention `p` is transparent, calls included — the standard
///   DSE argument for address-not-taken locals.  Inline asm stays a
///   blocker (it could scan the frame), as does any mention of `p`.
/// * the READER is clean — a pure vector load (or `Loaddqu`) whose base
///   is a non-escaping slot distinct from `p` reads provably disjoint
///   bytes regardless of what `p` is.
///
/// Everything unproven fails closed.
///
/// `memo` caches `non_escaping_vec_slot` per id so each proof runs once
/// per `kill_overwritten_vec16_stores` invocation (the scan is otherwise
/// quadratic in pathological all-SIMD blocks).
fn cached_clean(
    func: &IrFunction,
    memo: &mut crate::common::fx_hash::FxHashMap<u32, bool>,
    id: u32,
) -> bool {
    *memo
        .entry(id)
        .or_insert_with(|| non_escaping_vec_slot(func, id))
}

fn vec16_dse_transparent(
    func: &IrFunction,
    inst: &Instruction,
    p: u32,
    p_clean: bool,
    memo: &mut crate::common::fx_hash::FxHashMap<u32, bool>,
) -> bool {
    use crate::ir::intrinsics::IntrinsicOp as I;
    if p_clean {
        if matches!(inst, Instruction::InlineAsm { .. }) {
            return false;
        }
        let mut mentions_p = false;
        inst.for_each_used_value(|v| {
            if v == p {
                mentions_p = true;
            }
        });
        return !mentions_p;
    }
    match inst {
        Instruction::Alloca { .. }
        | Instruction::BinOp { .. }
        | Instruction::UnaryOp { .. }
        | Instruction::Cmp { .. }
        | Instruction::GetElementPtr { .. }
        | Instruction::Cast { .. }
        | Instruction::Copy { .. }
        | Instruction::GlobalAddr { .. }
        | Instruction::LabelAddr { .. }
        | Instruction::ParamRef { .. }
        | Instruction::Phi { .. }
        | Instruction::Select { .. }
        // Scalar `Store` is write-only (val, ptr).
        | Instruction::Store { .. } => true,
        Instruction::Intrinsic {
            op,
            args,
            dest_ptr: None,
            ..
        } if crate::backend::stack_layout::copy_coalescing::is_pure_vec_load(op)
            || matches!(op, I::Loaddqu) =>
        {
            matches!(
                args.first(),
                Some(Operand::Value(b)) if b.0 != p && cached_clean(func, memo, b.0)
            )
        }
        Instruction::Intrinsic { op, .. } => {
            !op.may_read_memory() && !matches!(op, I::Lfence | I::Mfence | I::Sfence)
        }
        _ => false,
    }
}

/// Backlog item (b): a full-width 16-byte vector store overwritten by a
/// later full-width store to the SAME pointer and offset in the same
/// block, with only read-free instructions in between, is dead — the
/// classic `_mm_storeu_si128(p, a); ...; _mm_storeu_si128(p, b)` shape,
/// where GCC drops both the first store and its computation.  Deleting
/// the store here lets ordinary DCE retire the computation.
///
/// A `Storedqu` KILLER also reads 16 bytes from its source slot; it only
/// proves the earlier store dead when that read is provably disjoint —
/// the source is a non-escaping staging alloca distinct from the dest.
fn kill_overwritten_vec16_stores(func: &mut IrFunction) -> usize {
    use crate::ir::intrinsics::IntrinsicOp as I;
    let multi_def = super::gvn::find_multi_def_values(func);
    let mut clean_memo: crate::common::fx_hash::FxHashMap<u32, bool> =
        crate::common::fx_hash::FxHashMap::default();
    let mut total = 0;
    for bi in 0..func.blocks.len() {
        let mut dead: Vec<usize> = Vec::new();
        {
            let insts = &func.blocks[bi].instructions;
            for (i, s1) in insts.iter().enumerate() {
                let Some((p, off)) = vec16_store_dest(s1) else {
                    continue;
                };
                // A multi-defined pointer id may name different objects at
                // the two stores: fail closed.
                if multi_def.contains(&p) {
                    continue;
                }
                let p_clean = cached_clean(func, &mut clean_memo, p);
                for cand in insts.iter().skip(i + 1) {
                    if let Some((p2, off2)) = vec16_store_dest(cand) {
                        if p2 == p && off2 == off {
                            // The killer overwrites every dead byte; a
                            // `Storedqu` killer additionally READS 16
                            // bytes from its source slot, which must be
                            // provably disjoint from the dead region
                            // (either proof suffices — see
                            // `vec16_dse_transparent`).
                            let kills = match cand {
                                Instruction::Intrinsic {
                                    op: I::Storedqu,
                                    args,
                                    ..
                                } => match args.first() {
                                    Some(Operand::Value(src)) => {
                                        src.0 != p
                                            && (p_clean
                                                || cached_clean(func, &mut clean_memo, src.0))
                                    }
                                    _ => false,
                                },
                                // The VecStore* family reads no memory.
                                _ => true,
                            };
                            if kills {
                                dead.push(i);
                            }
                            break;
                        }
                        // A full-width store elsewhere: a plain write never
                        // blocks, but a `Storedqu` also READS its source.
                        if let Instruction::Intrinsic {
                            op: I::Storedqu,
                            args,
                            ..
                        } = cand
                        {
                            let disjoint = match args.first() {
                                Some(Operand::Value(src)) => {
                                    src.0 != p
                                        && (p_clean || cached_clean(func, &mut clean_memo, src.0))
                                }
                                _ => false,
                            };
                            if !disjoint {
                                break;
                            }
                        }
                        continue;
                    }
                    if !vec16_dse_transparent(func, cand, p, p_clean, &mut clean_memo) {
                        break;
                    }
                }
            }
        }
        for i in dead.into_iter().rev() {
            func.blocks[bi].remove_inst(i);
            total += 1;
        }
    }
    total
}

/// `((long long *)&a)[1]`-class lane reads of a 16-byte vector-register
/// parameter.
///
/// The parameter's alloca has no IR writes — the prologue fills it from the
/// incoming XMM register — and every use is a lane-aligned scalar load,
/// directly or through a constant-offset GEP used only by such loads.
/// Rewriting each load to `VecExtractLane*` of one fresh entry-prefix
/// full-width `VecLoad` leaves the alloca with exactly one mention:
/// `x86_vector_param_loads` then routes the incoming register straight to
/// the load's XMM home, the prologue spill dies, and each read becomes a
/// register lane extract (`pshufd`+`movq` / `pextrq`) instead of a
/// 16-byte stack round trip.
fn forward_param_lane_loads(func: &mut IrFunction) -> usize {
    use crate::ir::intrinsics::IntrinsicOp as I;
    if func.param_alloca_values.is_empty()
        || func.blocks.is_empty()
        || func.calling_convention != crate::common::types::CallingConvention::Default
    {
        return 0;
    }
    // Only parameters the SysV classifier placed in ONE XMM register take
    // the prologue preload path; an XMM-budget overflow (9th vector
    // argument) arrives on the stack, where the rewrite would trade a
    // scalar reload for a full `movdqu` + extract.  Count the budget the
    // way `classify_params` does: scalar F32/F64 and single-register
    // vectors consume one XMM argument register each.
    let mut float_idx = 0usize;
    let mut sse_param: Vec<bool> = Vec::with_capacity(func.params.len());
    for p in &func.params {
        let one_vec_reg = p.struct_size == Some(16)
            && crate::common::sysv_classify::vector_reg_bytes_of(&p.struct_eightbyte_classes)
                == Some(16);
        sse_param.push(one_vec_reg && float_idx < 8);
        if one_vec_reg
            || p.is_f128_sse
            || (p.struct_size.is_none() && matches!(p.ty, IrType::F32 | IrType::F64))
        {
            float_idx += 1;
        }
    }
    if !sse_param.contains(&true) {
        return 0;
    }
    let candidates: crate::common::fx_hash::FxHashSet<u32> = func
        .param_alloca_values
        .iter()
        .enumerate()
        .take(func.params.len())
        .filter(|(i, _)| sse_param[*i])
        .map(|(_, v)| v.0)
        .collect();
    // The candidate must be a plain non-volatile 16-byte entry alloca.
    let mut allocas: crate::common::fx_hash::FxHashSet<u32> =
        crate::common::fx_hash::FxHashSet::default();
    for inst in &func.blocks[0].instructions {
        if let Instruction::Alloca {
            dest,
            size: 16,
            volatile: false,
            semantic_volatile: false,
            ..
        } = inst
        {
            if candidates.contains(&dest.0) {
                allocas.insert(dest.0);
            }
        }
    }
    let multi_def = super::gvn::find_multi_def_values(func);
    let lane_of = |ty: &IrType, off: i64| -> Option<(I, i64)> {
        let (size, op) = match ty {
            IrType::F32 => (4i64, I::VecExtractLaneF32x4),
            IrType::F64 => (8, I::VecExtractLaneF64x2),
            IrType::I32 => (4, I::VecExtractLaneI32x4),
            IrType::I64 => (8, I::VecExtractLaneI64x2),
            _ => return None,
        };
        if off >= 0 && off % size == 0 && off + size <= 16 {
            Some((op, off / size))
        } else {
            None
        }
    };
    let mut total = 0usize;
    'alloca: for a in allocas {
        if multi_def.contains(&a) {
            continue;
        }
        // Classify every mention of the alloca and of its constant-offset
        // GEPs.  Anything that is not a lane-aligned scalar load (or a GEP
        // feeding only such loads) disqualifies the whole web: an escape,
        // a store, a volatile access or a terminator use all mean the slot
        // bytes — or their address — are observable.
        let mut geps: crate::common::fx_hash::FxHashMap<u32, i64> =
            crate::common::fx_hash::FxHashMap::default();
        let mut gep_pos: Vec<(usize, usize)> = Vec::new();
        for block in &func.blocks {
            for inst in &block.instructions {
                if let Instruction::GetElementPtr {
                    dest,
                    base,
                    offset: Operand::Const(c),
                    ..
                } = inst
                {
                    if base.0 == a && !multi_def.contains(&dest.0) {
                        if let Some(off) = c.to_i64() {
                            geps.insert(dest.0, off);
                        }
                    }
                }
            }
        }
        // (dest block, dest index, load dest, extract op, lane)
        let mut rewrites: Vec<(usize, usize, Value, I, i64)> = Vec::new();
        for (bi, block) in func.blocks.iter().enumerate() {
            for (li, inst) in block.instructions.iter().enumerate() {
                match inst {
                    Instruction::Alloca { .. } => continue,
                    Instruction::GetElementPtr {
                        dest, base, offset, ..
                    } if base.0 == a => {
                        // Admitted above only in the const-offset single-def
                        // form; anything else disqualifies.
                        if !geps.contains_key(&dest.0) || !matches!(offset, Operand::Const(_)) {
                            continue 'alloca;
                        }
                        gep_pos.push((bi, li));
                        continue;
                    }
                    Instruction::Load {
                        dest,
                        ptr,
                        ty,
                        seg_override: AddressSpace::Default,
                        volatile: false,
                    } => {
                        let off = if ptr.0 == a {
                            Some(0i64)
                        } else {
                            geps.get(&ptr.0).copied()
                        };
                        if let Some(off) = off {
                            let Some((op, lane)) = lane_of(ty, off) else {
                                continue 'alloca;
                            };
                            if multi_def.contains(&dest.0) {
                                continue 'alloca;
                            }
                            rewrites.push((bi, li, *dest, op, lane));
                            continue;
                        }
                    }
                    _ => {}
                }
                // Any other mention of the alloca or of one of its GEPs —
                // including a GEP result flowing anywhere but a lane load —
                // fails the web closed.
                let mut dirty = false;
                inst.for_each_used_value(|v| {
                    if v == a || geps.contains_key(&v) {
                        dirty = true;
                    }
                });
                if dirty {
                    continue 'alloca;
                }
            }
            let mut dirty = false;
            block.terminator.for_each_used_value(|v| {
                if v == a || geps.contains_key(&v) {
                    dirty = true;
                }
            });
            if dirty {
                continue 'alloca;
            }
        }
        if rewrites.is_empty() {
            continue;
        }
        let fresh = Value(func.sound_next_value_id());
        func.next_value_id = fresh.0 + 1;
        for (bi, li, d, op, lane) in &rewrites {
            func.blocks[*bi].instructions[*li] = Instruction::Intrinsic {
                dest: Some(*d),
                op: *op,
                dest_ptr: None,
                args: vec![
                    Operand::Value(fresh),
                    Operand::Const(IrConst::I32(*lane as i32)),
                ],
            };
        }
        gep_pos.sort_unstable();
        for (bi, li) in gep_pos.into_iter().rev() {
            func.blocks[bi].remove_inst(li);
        }
        // The VecLoad must sit inside the entry prefix (allocas, ParamRefs
        // and other whole-vector parameter loads) for
        // `x86_vector_param_loads` to see it.
        let at = func.blocks[0]
            .instructions
            .iter()
            .position(|i| match i {
                Instruction::Alloca { .. } | Instruction::ParamRef { .. } => false,
                Instruction::Intrinsic {
                    dest: Some(_),
                    op,
                    dest_ptr: None,
                    args,
                } => {
                    !(crate::backend::stack_layout::copy_coalescing::is_pure_vec_load(op)
                        && args.len() == 2)
                }
                _ => true,
            })
            .unwrap_or(func.blocks[0].instructions.len());
        func.blocks[0].insert_inst(
            at,
            Instruction::Intrinsic {
                dest: Some(fresh),
                op: I::VecLoadI32x4,
                dest_ptr: None,
                args: vec![Operand::Value(Value(a)), Operand::Const(IrConst::I64(0))],
            },
            crate::common::source::Span::dummy(),
        );
        total += rewrites.len();
    }
    total
}

fn collapse_carrier_reloads(func: &mut IrFunction) -> usize {
    let mut total = 0;
    loop {
        let Some((v, x)) = find_carrier_reload(func) else {
            break;
        };
        substitute_and_drop(func, v, x);
        total += 1;
    }
    total
}

/// Locate one collapsible split/reload: returns `(reload dest, carrier)`.
fn find_carrier_reload(func: &IrFunction) -> Option<(Value, Value)> {
    let multi_def = super::gvn::find_multi_def_values(func);
    for block in &func.blocks {
        'load: for (li, inst) in block.instructions.iter().enumerate() {
            let Instruction::Intrinsic {
                dest: Some(v),
                op: load_op,
                dest_ptr: None,
                args,
            } = inst
            else {
                continue;
            };
            // Any whole-register 16-byte load: the lane type only labels
            // the bits (observed live: the vectorizer reloads the carrier
            // staging as I32x4 when the consumer is a 32-bit lane op).
            if !is_vec16_load_op(*load_op) || multi_def.contains(&v.0) {
                continue;
            }
            let [Operand::Value(p), off_arg] = args.as_slice() else {
                continue;
            };
            let load_off = match off_arg {
                Operand::Const(IrConst::I64(n)) => *n,
                Operand::Const(IrConst::I32(n)) => i64::from(*n),
                _ => continue,
            };

            // The two carrier-half stores feeding the loaded bytes, of a
            // carrier that is a call's `%xmm0` result.
            let Some((lo_i, hi_i, lo_x)) =
                carrier_half_stores(func, block, li, *p, load_off, &multi_def)
            else {
                continue;
            };
            // Every use of the reload must be a proven carrier-consumer
            // path (return operand, allowlisted vector-compute argument,
            // whole-vector store payload); the full safety argument lives
            // on `carrier_substitution_uses_safe`.  The historic hazard —
            // a register-homed carrier whose home no instruction ever
            // wrote (`movdqa %xmm15, %xmm0` reading an uninitialized
            // %xmm15) — is closed at both ends: the SSE chain collector no
            // longer admits non-committing producers as operand homes, and
            // `emit_call_store_vector128` initialises an assigned home
            // regardless.
            if !carrier_substitution_uses_safe(func, *v) {
                continue;
            }

            // Nothing between the first matched store and the load may move
            // memory, the matched stores themselves excepted.
            if memory_moves_between(block, lo_i, hi_i, li) {
                continue 'load;
            }
            return Some((*v, lo_x));
        }
    }
    None
}

/// The two stores, before instruction `before` of `block`, that write the
/// halves of ONE call's `%xmm0` result (the I128 carrier of a 16-byte
/// vector) to `p + off` and `p + off + 8`: `(low store, high store,
/// carrier)`.
///
/// This is how the lowering puts a vector call result into memory when the
/// IR has no vector type to store it with:
///
/// ```text
///   %lo = cast %x -> I64            ; store %lo -> q          (q == p + off)
///   %sh = lshr %x, 64
///   %hi = cast %sh -> I64           ; store %hi -> q + 8
/// ```
///
/// The LAST store to each half is the one reported; whether anything
/// between the pair and the reader moves memory is the caller's question
/// (`memory_moves_between`).
///
/// The carrier must be a call return that ALREADY lives in an XMM register
/// (`ret_is_vector128`: SysV classes [Sse, SseUp]).  That is the whole
/// safety argument for handing it to a reader of the 16 bytes -- the reader
/// receives the bit-identical value in the same register file.  An
/// [Integer, Integer] I128 (e.g. `__int128` punned to a vector through a
/// union) reaches this pass as a single un-split `Store I128` today and so
/// never matches, but that is an accident of lowering, not a guarantee;
/// the requirement is encoded instead of inherited.
fn carrier_half_stores(
    func: &IrFunction,
    block: &crate::ir::reexports::BasicBlock,
    before: usize,
    p: Value,
    off: i64,
    multi_def: &FxHashSet<u32>,
) -> Option<(usize, usize, Value)> {
    let mut lo: Option<(usize, Value)> = None; // (store idx, carrier)
    let mut hi: Option<(usize, Value)> = None;
    for (si, st) in block.instructions.iter().enumerate().take(before) {
        let Instruction::Store {
            val: Operand::Value(sv),
            ptr,
            ty: IrType::I64,
            seg_override: AddressSpace::Default,
            volatile: false,
        } = st
        else {
            continue;
        };
        let Some(Instruction::Cast {
            src: Operand::Value(cast_src),
            from_ty: IrType::I128,
            to_ty: IrType::I64,
            ..
        }) = unique_def(func, *sv)
        else {
            continue;
        };
        let Some(delta) = offset_from(func, *ptr, p) else {
            continue;
        };
        if delta == off {
            // Low half: the cast reads the carrier directly.
            if !multi_def.contains(&cast_src.0) {
                lo = Some((si, *cast_src));
            }
        } else if delta == off + 8 {
            // High half: the cast reads `lshr %x, 64`.
            if let Some(Instruction::BinOp {
                op: IrBinOp::LShr,
                lhs: Operand::Value(shift_src),
                rhs,
                ty: IrType::I128,
                ..
            }) = unique_def(func, *cast_src)
            {
                if is_cst(rhs, 64) && !multi_def.contains(&shift_src.0) {
                    hi = Some((si, *shift_src));
                }
            }
        }
    }
    let ((lo_i, lo_x), (hi_i, hi_x)) = (lo?, hi?);
    if lo_x != hi_x {
        return None;
    }
    let carrier_in_xmm = matches!(
        unique_def(func, lo_x),
        Some(
            Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. }
        ) if info.ret_is_vector128
    );
    carrier_in_xmm.then_some((lo_i, hi_i, lo_x))
}

/// Write a call's `%xmm0` result to memory with the one 16-byte store it
/// is, where the lowering wrote its two halves.
///
/// `*p = gw(a);` and, in a loop, `a = gw(a);` -- with `gw` returning a
/// `struct { __m128 v; }`, or any 16 bytes of classes `[Sse, SseUp]` that are
/// assigned as an aggregate -- reach this pass as
///
/// ```text
///   %x  = call gw(...)              ; the result is %xmm0
///   %lo = cast %x -> I64            ; store %lo -> q
///   %sh = lshr %x, 64
///   %hi = cast %sh -> I64           ; store %hi -> q + 8
/// ```
///
/// with no 16-byte reader in the block for `collapse_carrier_reloads` to
/// hand `%x` to.  The code generator then homed `%xmm0`, read the home back
/// eight bytes at a time through `%rax` and stored those:
///
/// ```text
///   movups %xmm0, 16(%rsp)
///   movq 16(%rsp), %rax ; movq %rax, (%rbx)
///   movq 24(%rsp), %rax ; movq %rax, 8(%rbx)
/// ```
///
/// five instructions and a slot for `movdqu %xmm0, (%rbx)`, and whoever
/// loads the 16 bytes of `q` next reads two 8-byte stores, which no
/// processor forwards.
///
/// The pair becomes one `VecStoreI64x2 %x -> q` (an unaligned 16-byte
/// store: the two scalar stores asked no alignment of `q` either), standing
/// where the later of the two stood.  It writes the same sixteen bytes; the
/// only change is that the earlier half arrives later, so nothing between
/// the two stores may read or write memory -- the lines between them are
/// the casts, the shift and the address arithmetic of the pair itself, and
/// anything else declines.  Both halves must come from ONE carrier that is a
/// call's `[Sse, SseUp]` result (`ret_is_vector128`), which is what puts the
/// value in a vector register for the store to read
/// (`carrier_half_stores` has the same requirement, for the same reason).
///
/// Returns the number of pairs merged.
fn merge_carrier_half_stores(func: &mut IrFunction) -> usize {
    let mut total = 0;
    let mut feeders: Vec<Value> = Vec::new();
    while let Some((block, lo_i, hi_i, q, carrier)) = find_carrier_half_store_pair(func) {
        let (first, last) = (lo_i.min(hi_i), lo_i.max(hi_i));
        let block = &mut func.blocks[block];
        for at in [lo_i, hi_i] {
            if let Instruction::Store {
                val: Operand::Value(half),
                ptr,
                ..
            } = &block.instructions[at]
            {
                feeders.extend([*half, *ptr]);
            }
        }
        block.instructions[last] = Instruction::Intrinsic {
            dest: None,
            op: crate::ir::intrinsics::IntrinsicOp::VecStoreI64x2,
            dest_ptr: Some(q),
            args: vec![
                Operand::Value(carrier),
                Operand::Value(q),
                Operand::Const(IrConst::I64(0)),
            ],
        };
        block.remove_inst(first);
        total += 1;
    }
    drop_unused_feeders(func, feeders);
    total
}

/// Delete what only fed the two stores a merge replaced: the truncations,
/// the shift under the high one and the address of the high half -- each
/// only when nothing reads it any more, and nothing but these three kinds
/// of instruction.
///
/// Not tidiness.  `%q + 8` left behind is a mention of the object that is
/// not a whole-vector access, and whole-vector accesses only are what lets
/// `vec_ssa` take the object out of memory; it runs next, before any
/// dead-code pass, so the accumulator of `for (...) a = gw(a);` stayed a
/// load and a store around every call for an instruction nobody executes.
fn drop_unused_feeders(func: &mut IrFunction, mut feeders: Vec<Value>) {
    while let Some(value) = feeders.pop() {
        let mut read = false;
        let mut defs: Vec<(usize, usize)> = Vec::new();
        for (bi, block) in func.blocks.iter().enumerate() {
            for (ii, inst) in block.instructions.iter().enumerate() {
                inst.for_each_used_value(|v| read |= v == value.0);
                if inst.dest() == Some(value) {
                    defs.push((bi, ii));
                }
            }
            block
                .terminator
                .for_each_used_value(|v| read |= v == value.0);
        }
        let [(bi, ii)] = defs[..] else { continue };
        if read {
            continue;
        }
        let operands: Vec<Operand> = match &func.blocks[bi].instructions[ii] {
            Instruction::Cast { src, .. } => vec![*src],
            Instruction::BinOp {
                op: IrBinOp::LShr | IrBinOp::Add,
                lhs,
                rhs,
                ..
            } => vec![*lhs, *rhs],
            Instruction::GetElementPtr { base, offset, .. } => {
                vec![Operand::Value(*base), *offset]
            }
            _ => continue,
        };
        func.blocks[bi].remove_inst(ii);
        feeders.extend(operands.into_iter().filter_map(|op| match op {
            Operand::Value(v) => Some(v),
            Operand::Const(_) => None,
        }));
    }
}

/// Register arithmetic on integers and addresses.  It reads no memory and
/// writes none, it cannot fault (no division) and it cannot raise a
/// floating-point exception (no floating operand or result), so moving a
/// store from one side of it to the other changes no execution -- not even
/// one that ends in a signal handler looking at the stored bytes.
///
/// That is what may stand between the two halves of a pair: the pair's own
/// shift, truncation and second address always do, and an index scaled for
/// the address (`t[i] = gw(a)`) or a counter may.
fn is_silent_integer_arithmetic(inst: &Instruction) -> bool {
    match inst {
        Instruction::GetElementPtr { .. } => true,
        Instruction::Copy { .. } => true,
        Instruction::Cast { from_ty, to_ty, .. } => !from_ty.is_float() && !to_ty.is_float(),
        Instruction::BinOp { op, ty, .. } => !op.can_trap() && !ty.is_float(),
        _ => false,
    }
}

/// One pair for [`merge_carrier_half_stores`]: `(block, low store, high
/// store, address of the low half, carrier)`.
fn find_carrier_half_store_pair(func: &IrFunction) -> Option<(usize, usize, usize, Value, Value)> {
    // One walk decides for nearly every function: without a call that
    // returns in `%xmm0` and a truncation of a 128-bit value there is no
    // pair, and nothing below (whose proofs look definitions up by scanning)
    // is asked.
    let mut truncations: FxHashSet<u32> = FxHashSet::default();
    let mut vector_call = false;
    for inst in func.blocks.iter().flat_map(|b| &b.instructions) {
        match inst {
            Instruction::Cast {
                dest,
                from_ty: IrType::I128,
                to_ty: IrType::I64,
                ..
            } => {
                truncations.insert(dest.0);
            }
            Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } => {
                vector_call |= info.ret_is_vector128;
            }
            _ => {}
        }
    }
    if !vector_call || truncations.is_empty() {
        return None;
    }
    let multi_def = super::gvn::find_multi_def_values(func);
    for (bi, block) in func.blocks.iter().enumerate() {
        for (lo_i, inst) in block.instructions.iter().enumerate() {
            // The low half names its address: the candidate `q`.
            let Instruction::Store {
                val: Operand::Value(sv),
                ptr: q,
                ty: IrType::I64,
                seg_override: AddressSpace::Default,
                volatile: false,
            } = inst
            else {
                continue;
            };
            if !truncations.contains(&sv.0) || multi_def.contains(&q.0) {
                continue;
            }
            let Some(Instruction::Cast {
                src: Operand::Value(x),
                from_ty: IrType::I128,
                to_ty: IrType::I64,
                ..
            }) = unique_def(func, *sv)
            else {
                continue;
            };
            // Both stores of `q` and `q + 8`, the LAST of each in the block,
            // of one `ret_is_vector128` carrier ...
            let Some((lo, hi, carrier)) =
                carrier_half_stores(func, block, block.instructions.len(), *q, 0, &multi_def)
            else {
                continue;
            };
            // ... of which this store is the low one,
            if lo != lo_i || carrier != *x {
                continue;
            }
            // ... with nothing in between that an execution could tell the
            // order of the earlier store against.
            let (first, last) = (lo.min(hi), lo.max(hi));
            if block.instructions[first + 1..last]
                .iter()
                .all(is_silent_integer_arithmetic)
            {
                return Some((bi, lo, hi, *q, carrier));
            }
        }
    }
    None
}

/// Whether an instruction of `block` between the first of the two matched
/// stores `lo_i`/`hi_i` and the reader at `reader` moves memory, the two
/// stores themselves excepted: any other store, call, fence, atomic or
/// volatile access.
fn memory_moves_between(
    block: &crate::ir::reexports::BasicBlock,
    lo_i: usize,
    hi_i: usize,
    reader: usize,
) -> bool {
    let first = lo_i.min(hi_i);
    block
        .instructions
        .iter()
        .enumerate()
        .take(reader)
        .skip(first)
        .any(|(mi, mid)| mi != lo_i && mi != hi_i && memory_motion_barrier(mid))
}

/// Hand a call the vector that an earlier call returned, instead of the
/// address of the stack copy the lowering made of it.
///
/// `g(f(a), b)` reaches this pass as
///
/// ```text
///   %x = call f(...)                 ; [Sse, SseUp]: the result is %xmm0
///   store lo(%x) -> %t ; store hi(%x) -> %t + 8
///   call g(%t, ...)                  ; argument 0: 16 bytes by value
/// ```
///
/// and nothing downstream could improve it: the temporary is written by two
/// scalar stores, so it is no whole-vector object for `vecssa`, and its one
/// reader is a call, which no forwarding pass looks at.  The value went
/// `%xmm0` -> slot -> two general registers -> slot -> `%xmm0`.  On x86-64 a
/// by-value vector argument that travels in one register may be the vector
/// VALUE (see `vec_ssa::classify_call_argument`), so the call takes `%x`
/// itself; the stores are then dead and `purge_unread_local_stores` retires
/// them with the temporary.
///
/// The proof is the one `find_carrier_reload` uses for a `VecLoad` reader:
/// the two half stores of one `ret_is_vector128` carrier cover exactly the
/// 16 bytes the argument names, in the reader's block, with no instruction
/// in between that moves memory.  Which arguments are register arguments
/// is the call emission's own answer (`x86_64_vector_register_args`): one
/// that overflows to the stack is copied from its address and stays as it
/// is.
fn forward_carriers_to_call_arguments(func: &mut IrFunction) -> usize {
    let mut total = 0;
    while let Some((block, inst, arg, carrier)) = find_carrier_call_argument(func) {
        if let Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } =
            &mut func.blocks[block].instructions[inst]
        {
            info.args[arg] = Operand::Value(carrier);
            total += 1;
        }
    }
    total
}

/// Hand a call the 256-bit vector another call returned, as a value.
///
/// `h(h(a, b), b)` with `h` returning in `%ymm0` reaches this pass as
///
/// ```text
///   call h(%r1, a, b)       ; %r1: the hidden buffer of a register result.
///                           ; No ABI passes it; the CALLER stores `%ymm0`
///                           ; through it when the call has returned.
///   call h(%r2, %r1, b)     ; argument 1: 32 bytes by value, read from %r1
/// ```
///
/// The outer call names the buffer as a by-value argument, which is the
/// address of a local in a call argument: the buffer cannot leave memory,
/// and the function cannot end in a sibling call because a local's address
/// is in an argument list.  The read is made explicit instead,
///
/// ```text
///   call h(%r1, a, b)
///   %v = VecLoadI64x4(%r1, 0)
///   call h(%r2, %v, b)
/// ```
///
/// which is what the call sequence does with the address anyway (load the
/// register through it), moved in front of the call.  It is the same read
/// at the same point when nothing between the producing call and the
/// consuming one moves memory, and it leaves the buffer with two accesses
/// and no argument position -- so the frame rule lets the outer call be the
/// `jmp` it is in GCC's and Clang's output, and the store/reload of the
/// buffer is a pair the backend forwards.
///
/// 256 bits only: that is the width the IR has a whole-register load for
/// behind a hidden result buffer (a 16-byte result is a carrier value,
/// `forward_carriers_to_call_arguments`).  Which arguments are register
/// arguments is the call emission's own answer.
fn load_register_results_for_call_arguments(func: &mut IrFunction) -> usize {
    use crate::ir::intrinsics::IntrinsicOp;
    let mut total = 0;
    while let Some((block, inst, arg, buffer)) = find_register_result_argument(func) {
        let fresh = Value(func.sound_next_value_id());
        func.next_value_id = fresh.0 + 1;
        let b = &mut func.blocks[block];
        if let Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } =
            &mut b.instructions[inst]
        {
            info.args[arg] = Operand::Value(fresh);
        }
        let span = b.span_at(inst);
        b.insert_inst(
            inst,
            Instruction::Intrinsic {
                dest: Some(fresh),
                op: IntrinsicOp::VecLoadI64x4,
                dest_ptr: None,
                args: vec![Operand::Value(buffer), Operand::Const(IrConst::I64(0))],
            },
            span,
        );
        total += 1;
    }
    total
}

/// Locate one call argument `load_register_results_for_call_arguments`
/// rewrites: `(block, consuming call, argument, result buffer)`.
fn find_register_result_argument(func: &IrFunction) -> Option<(usize, usize, usize, Value)> {
    const YMM_BYTES: usize = 32;
    let ymm_result_buffer = |inst: &Instruction| -> Option<Value> {
        let (Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. }) = inst else {
            return None;
        };
        let bytes = crate::backend::call_abi::hidden_vector_return_bytes(
            info.is_sret,
            &info.ret_eightbyte_classes,
        )?;
        match info.args.first() {
            Some(Operand::Value(buffer)) if bytes == YMM_BYTES => Some(*buffer),
            _ => None,
        }
    };
    for (bi, block) in func.blocks.iter().enumerate() {
        for (ci, inst) in block.instructions.iter().enumerate() {
            let (Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. }) = inst
            else {
                continue;
            };
            for (arg, bytes) in crate::backend::call_abi::x86_64_vector_register_args(info) {
                if bytes != YMM_BYTES {
                    continue;
                }
                let Operand::Value(buffer) = info.args[arg] else {
                    continue;
                };
                // The latest call before this one that the buffer is the
                // result buffer of, with nothing in between that moves
                // memory: the bytes the argument names are that result.
                let producer = block.instructions[..ci]
                    .iter()
                    .rposition(|earlier| ymm_result_buffer(earlier) == Some(buffer));
                let Some(producer) = producer else {
                    continue;
                };
                if block.instructions[producer + 1..ci]
                    .iter()
                    .any(memory_motion_barrier)
                {
                    continue;
                }
                return Some((bi, ci, arg, buffer));
            }
        }
    }
    None
}

/// Locate one call argument `forward_carriers_to_call_arguments` rewrites:
/// `(block, instruction, argument, carrier)`.
fn find_carrier_call_argument(func: &IrFunction) -> Option<(usize, usize, usize, Value)> {
    let multi_def = super::gvn::find_multi_def_values(func);
    for (bi, block) in func.blocks.iter().enumerate() {
        for (ci, inst) in block.instructions.iter().enumerate() {
            let (Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. }) = inst
            else {
                continue;
            };
            if info.args.is_empty() {
                continue;
            }
            for (arg, bytes) in crate::backend::call_abi::x86_64_vector_register_args(info) {
                if bytes != COPY_BYTES {
                    continue;
                }
                let Operand::Value(p) = info.args[arg] else {
                    continue;
                };
                let Some((lo_i, hi_i, carrier)) =
                    carrier_half_stores(func, block, ci, p, 0, &multi_def)
                else {
                    continue;
                };
                if memory_moves_between(block, lo_i, hi_i, ci) {
                    continue;
                }
                return Some((bi, ci, arg, carrier));
            }
        }
    }
    None
}

fn find_one(func: &IrFunction, facts: &ModuleSymbolFacts) -> Option<Candidate> {
    let multi_def = super::gvn::find_multi_def_values(func);
    // Use counts over the whole function, so a single-use proof also covers
    // uses in other blocks.
    let mut uses: FxHashMap<u32, usize> = FxHashMap::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            inst.for_each_used_value(|id| *uses.entry(id).or_default() += 1);
        }
        block
            .terminator
            .for_each_used_value(|id| *uses.entry(id).or_default() += 1);
    }
    let single_use = |v: u32| uses.get(&v).copied().unwrap_or(0) == 1;

    for (bi, block) in func.blocks.iter().enumerate() {
        for (oi, inst) in block.instructions.iter().enumerate() {
            let Instruction::BinOp {
                dest: agg,
                op: IrBinOp::Or,
                lhs,
                rhs,
                ty: IrType::I128,
            } = inst
            else {
                continue;
            };
            // The Or must be `shl(hi) | lo`, possibly with the operands swapped.
            let mut sides = [(lhs, rhs), (rhs, lhs)];
            let mut matched = None;
            for (a, b) in sides.iter_mut() {
                let (Some(hi_src), Some(lo_src)) = (shl_source(block, a), lo_source(block, b))
                else {
                    continue;
                };
                matched = Some((hi_src, lo_src));
                break;
            }
            let Some((hi_src, lo_src)) = matched else {
                continue;
            };

            // Exactly two uses of `agg`: the low truncation and the 64-shift.
            let mut trunc = None;
            let mut shifted = None;
            for (ii, other) in block.instructions.iter().enumerate() {
                match other {
                    Instruction::Cast {
                        dest,
                        src: Operand::Value(s),
                        from_ty: IrType::I128,
                        to_ty: IrType::I64,
                    } if s.0 == agg.0 => trunc = Some((ii, dest.0)),
                    Instruction::BinOp {
                        dest,
                        op: IrBinOp::LShr,
                        lhs: Operand::Value(s),
                        rhs,
                        ty: IrType::I128,
                    } if s.0 == agg.0 && is_cst(rhs, 64) => shifted = Some((ii, dest.0)),
                    _ => {}
                }
            }
            let (Some((trunc_i, trunc_dest)), Some((shift_i, shift_dest))) = (trunc, shifted)
            else {
                continue;
            };
            if uses.get(&agg.0).copied().unwrap_or(0) != 2 {
                continue;
            }

            // The two stores, one for each half.
            let mut store_lo = None;
            let mut store_hi = None;
            for (ii, other) in block.instructions.iter().enumerate() {
                let Instruction::Store {
                    val: Operand::Value(v),
                    ptr,
                    ty: IrType::I64,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                } = other
                else {
                    continue;
                };
                if v.0 == trunc_dest && ii > trunc_i {
                    store_lo = Some((ii, *ptr));
                }
            }
            // The high half is `cast (lshr agg, 64)`; find that cast then its store.
            let mut hi_cast = None;
            for (ii, other) in block.instructions.iter().enumerate() {
                if let Instruction::Cast {
                    dest,
                    src: Operand::Value(s),
                    from_ty: IrType::I128,
                    to_ty: IrType::I64,
                } = other
                {
                    if s.0 == shift_dest && ii > shift_i {
                        hi_cast = Some((ii, dest.0));
                    }
                }
            }
            let Some((hi_cast_i, hi_cast_dest)) = hi_cast else {
                continue;
            };
            for (ii, other) in block.instructions.iter().enumerate() {
                let Instruction::Store {
                    val: Operand::Value(v),
                    ptr,
                    ty: IrType::I64,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                } = other
                else {
                    continue;
                };
                if v.0 == hi_cast_dest && ii > hi_cast_i {
                    store_hi = Some((ii, *ptr));
                }
            }
            let (Some((store_lo_i, q_lo)), Some((store_hi_i, q_hi))) = (store_lo, store_hi) else {
                continue;
            };

            // Every intermediate must be single-use, single-definition, and
            // the halves must be exactly 8 bytes apart on both sides.
            let mut hops = vec![
                lo_src.cast_dest,
                hi_src.cast_dest,
                hi_src.shift_dest,
                agg.0,
                trunc_dest,
                shift_dest,
                hi_cast_dest,
            ];
            hops.extend(lo_src.load_dest);
            hops.extend(hi_src.load_dest);
            if hops.iter().any(|id| multi_def.contains(id)) {
                continue;
            }
            if !single_use(hi_src.shift_dest)
                || !single_use(trunc_dest)
                || !single_use(hi_cast_dest)
                || !single_use(lo_src.cast_dest)
                || !single_use(hi_src.cast_dest)
                || !single_use(shift_dest)
                || lo_src.load_dest.is_some_and(|id| !single_use(id))
                || hi_src.load_dest.is_some_and(|id| !single_use(id))
            {
                continue;
            }

            // The two halves must be exactly 8 bytes apart on both sides.
            if offset_from(func, hi_src.ptr, lo_src.ptr) != Some(HALF)
                || offset_from(func, q_hi, q_lo) != Some(HALF)
            {
                continue;
            }
            if !provably_disjoint(func, lo_src.ptr, q_lo, facts) {
                continue;
            }
            let Some((p_root, _)) = root_and_offset(func, lo_src.ptr) else {
                continue;
            };
            let Some((q_root, _)) = root_and_offset(func, q_lo) else {
                continue;
            };

            // The read of `p` moves later (to the store site), so an
            // intervening write, ordering operation, or volatile access is
            // only harmless when we prove it cannot affect the source or
            // destination. Ordinary stores to a distinct stack home are the
            // sole refined case; every other effect fails closed.
            let first = lo_src.load_index.min(hi_src.load_index);
            let last = store_lo_i.max(store_hi_i);
            let replaced = [store_lo_i, store_hi_i];
            let mut blocked = false;
            for (ii, inst) in block.instructions.iter().enumerate() {
                if ii < first || ii > last || replaced.contains(&ii) || !memory_motion_barrier(inst)
                {
                    continue;
                }
                if let Instruction::Store {
                    ptr,
                    volatile: false,
                    seg_override: AddressSpace::Default,
                    ..
                } = inst
                {
                    let Some(write_root) = store_root(func, *ptr) else {
                        blocked = true;
                        break;
                    };
                    let aliases_p =
                        matches!(p_root, ObjectRoot::Alloca(root) if root == write_root);
                    let aliases_q =
                        matches!(q_root, ObjectRoot::Alloca(root) if root == write_root);
                    if aliases_p || aliases_q {
                        blocked = true;
                        break;
                    }
                } else {
                    blocked = true;
                    break;
                }
            }
            if blocked {
                continue;
            }

            let mut drop = vec![
                lo_src.load_index,
                hi_src.load_index,
                lo_src.cast_index,
                hi_src.cast_index,
                hi_src.shift_index,
                oi,
                trunc_i,
                shift_i,
                hi_cast_i,
                store_lo_i,
                store_hi_i,
            ];
            drop.extend(lo_src.extra);
            drop.extend(hi_src.extra);
            drop.sort_unstable();
            drop.dedup();
            return Some(Candidate {
                block: bi,
                drop,
                insert_at: last,
                dest_ptr: q_lo,
                src_ptr: lo_src.ptr,
            });
        }
    }
    None
}

/// The load side of one half: the `cast` of a load into `I128`.
#[derive(Clone)]
struct HalfLoad {
    ptr: Value,
    load_dest: Option<u32>,
    load_index: usize,
    cast_index: usize,
    cast_dest: u32,
    shift_index: usize,
    shift_dest: u32,
    extra: Vec<usize>,
}

/// `shl (cast %hi -> i128), 64`
fn shl_source(block: &crate::ir::reexports::BasicBlock, op: &Operand) -> Option<HalfLoad> {
    let Operand::Value(sh) = op else { return None };
    for (si, inst) in block.instructions.iter().enumerate() {
        let Instruction::BinOp {
            dest,
            op: IrBinOp::Shl,
            lhs,
            rhs,
            ty: IrType::I128,
        } = inst
        else {
            continue;
        };
        if dest.0 != sh.0 || !is_cst(rhs, 64) {
            continue;
        }
        let (ci, cd, ptr, ld, li) = cast_of_load(block, lhs)?;
        return Some(HalfLoad {
            ptr,
            load_dest: ld,
            load_index: li,
            cast_index: ci,
            cast_dest: cd,
            shift_index: si,
            shift_dest: dest.0,
            extra: Vec::new(),
        });
    }
    None
}

/// `cast (load %lo) -> i128`
fn lo_source(block: &crate::ir::reexports::BasicBlock, op: &Operand) -> Option<HalfLoad> {
    let (ci, cd, ptr, ld, li) = cast_of_load(block, op)?;
    Some(HalfLoad {
        ptr,
        load_dest: ld,
        load_index: li,
        cast_index: ci,
        cast_dest: cd,
        shift_index: usize::MAX,
        shift_dest: 0,
        extra: Vec::new(),
    })
}

/// Resolve `cast (load %p) -> i128` to (cast index, cast dest, ptr, load dest,
/// load index), plus any `gep` that only feeds the load.
fn cast_of_load(
    block: &crate::ir::reexports::BasicBlock,
    op: &Operand,
) -> Option<(usize, u32, Value, Option<u32>, usize)> {
    let Operand::Value(cv) = op else { return None };
    for (ci, inst) in block.instructions.iter().enumerate() {
        let Instruction::Cast {
            dest,
            src: Operand::Value(s),
            from_ty,
            to_ty: IrType::I128,
        } = inst
        else {
            continue;
        };
        // This is a bit-preserving pack of an I64 load into the low/high
        // half of an I128 carrier. A signed I64 -> I128 cast sign-extends;
        // accepting it (especially on the low half) would let the `or` smear
        // sign bits into the other half, so only the explicit zero-extension
        // form is equivalent to a raw 16-byte copy.
        if dest.0 != cv.0 || *from_ty != IrType::U64 {
            continue;
        }
        for (li, other) in block.instructions.iter().enumerate() {
            let Instruction::Load {
                dest: ld,
                ptr,
                ty: IrType::I64,
                seg_override: AddressSpace::Default,
                volatile: false,
            } = other
            else {
                continue;
            };
            if ld.0 == s.0 {
                return Some((ci, cv.0, *ptr, Some(ld.0), li));
            }
        }
    }
    None
}

fn apply(func: &mut IrFunction, c: &Candidate) {
    // The replacement is the *intrinsic* 128-bit copy pair, not a `Memcpy`.
    // `Loaddqu`/`Storedqu` are what `vector_temp_promotion::fuse_vector_loads`
    // recognises as a forwardable vector producer and consumer, so the copy
    // this pattern implemented then disappears into the consuming SIMD
    // operation's memory operand instead of being emitted at all:
    //
    //   Loaddqu  %h <- %p          ==>  AddPd128 reads %p directly
    //   AddPd128 %r <- %h1, %h2         (no %h1/%h2 slot traffic)
    //   Storedqu %q <- %r          ==>  the result is stored to %q directly
    //
    // A `Memcpy` here would be correct but opaque to that forwarding.
    let block = &mut func.blocks[c.block];
    let (old_spans, old_ids) = block.take_parallel_debug();
    let tracked = !old_spans.is_empty();
    let mut rewritten = Vec::with_capacity(block.instructions.len());
    let mut spans = Vec::with_capacity(if tracked { rewritten.capacity() } else { 0 });
    let mut ids = Vec::with_capacity(if tracked { rewritten.capacity() } else { 0 });
    for (ii, inst) in block.instructions.iter().enumerate() {
        if ii == c.insert_at {
            if tracked {
                // The vector load stands in for the pair it replaces.
                spans.push(old_spans[ii]);
                ids.push(
                    old_ids
                        .get(ii)
                        .copied()
                        .unwrap_or(crate::ir::instruction::NO_INLINE_INSTANCE),
                );
            }
            rewritten.push(Instruction::Intrinsic {
                // `Loaddqu` writes the vector to `dest_ptr`; it has no SSA
                // result (the backend does not define `dest`).
                dest: None,
                op: crate::ir::intrinsics::IntrinsicOp::Loaddqu,
                dest_ptr: Some(c.dest_ptr),
                args: vec![Operand::Value(c.src_ptr)],
            });
        }
        if c.drop.binary_search(&ii).is_ok() {
            continue;
        }
        rewritten.push(inst.clone());
        if tracked {
            spans.push(old_spans[ii]);
            ids.push(
                old_ids
                    .get(ii)
                    .copied()
                    .unwrap_or(crate::ir::instruction::NO_INLINE_INSTANCE),
            );
        }
    }
    if old_ids.is_empty() {
        ids.clear();
    }
    block.replace_insts_inline(rewritten, spans, ids);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::types::IrType as T;
    use crate::ir::reexports::{
        BasicBlock, BlockId, Instruction, IrConst, Operand, Terminator, Value,
    };

    fn func_with(insts: Vec<Instruction>) -> IrFunction {
        let mut f = IrFunction::new("t".to_string(), T::Void, Vec::new(), false);
        f.params = vec![crate::ir::reexports::IrParam {
            ty: IrType::Ptr,
            noalias: false,
            struct_size: None,
            struct_align: None,
            param_align: None,
            struct_eightbyte_classes: Vec::new(),
            is_f128_sse: false,
            fp_agg_class: None,
        }];
        f.next_value_id = 256;
        f.blocks = vec![BasicBlock {
            label: BlockId(0),
            instructions: insts,
            terminator: Terminator::Return(None),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        }];
        f
    }

    fn param_ref(dest: u32, param_idx: usize) -> Instruction {
        Instruction::ParamRef {
            dest: Value(dest),
            param_idx,
            ty: IrType::Ptr,
        }
    }

    fn global_addr(dest: u32, name: &str) -> Instruction {
        Instruction::GlobalAddr {
            dest: Value(dest),
            name: name.to_string(),
        }
    }

    fn alloca(dest: u32, size: usize) -> Instruction {
        Instruction::Alloca {
            dest: Value(dest),
            ty: IrType::Ptr,
            size,
            align: 16,
            volatile: false,
            semantic_volatile: false,
        }
    }

    fn load(dest: u32, ptr: u32) -> Instruction {
        Instruction::Load {
            dest: Value(dest),
            ptr: Value(ptr),
            ty: IrType::I64,
            seg_override: AddressSpace::Default,
            volatile: false,
        }
    }

    fn cast(dest: u32, src: u32, from: IrType, to: IrType) -> Instruction {
        Instruction::Cast {
            dest: Value(dest),
            src: Operand::Value(Value(src)),
            from_ty: from,
            to_ty: to,
        }
    }

    fn store(val: u32, ptr: u32) -> Instruction {
        Instruction::Store {
            val: Operand::Value(Value(val)),
            ptr: Value(ptr),
            ty: IrType::I64,
            seg_override: AddressSpace::Default,
            volatile: false,
        }
    }

    fn store_const(ptr: u32) -> Instruction {
        Instruction::Store {
            val: Operand::Const(IrConst::I64(0)),
            ptr: Value(ptr),
            ty: IrType::I64,
            seg_override: AddressSpace::Default,
            volatile: false,
        }
    }

    fn store_ptr(val: u32, ptr: u32) -> Instruction {
        Instruction::Store {
            val: Operand::Value(Value(val)),
            ptr: Value(ptr),
            ty: IrType::Ptr,
            seg_override: AddressSpace::Default,
            volatile: false,
        }
    }

    fn load_ptr(dest: u32, ptr: u32) -> Instruction {
        Instruction::Load {
            dest: Value(dest),
            ptr: Value(ptr),
            ty: IrType::Ptr,
            seg_override: AddressSpace::Default,
            volatile: false,
        }
    }

    fn bin(op: IrBinOp, dest: u32, lhs: u32, rhs: Operand, ty: IrType) -> Instruction {
        Instruction::BinOp {
            dest: Value(dest),
            op,
            lhs: Operand::Value(Value(lhs)),
            rhs,
            ty,
        }
    }

    fn gep(dest: u32, base: u32, off: i64) -> Instruction {
        Instruction::GetElementPtr {
            dest: Value(dest),
            base: Value(base),
            offset: Operand::Const(IrConst::I64(off)),
            ty: IrType::I8,
        }
    }

    /// The exact shape `_mm_loadu_pd` + a 16-byte store lowers to today.
    /// `src` is a pointer parameter and `dst` is a local 16-byte home.
    fn roundtrip(src: u32, dst: u32) -> Vec<Instruction> {
        roundtrip_or_order(src, dst, false)
    }

    fn global_roundtrip(src: &str, dst: &str) -> Vec<Instruction> {
        let mut insts = vec![global_addr(2, src), global_addr(3, dst)];
        insts.extend(roundtrip_body(2, 3, false));
        insts
    }

    fn roundtrip_or_order(src: u32, dst: u32, swap_or: bool) -> Vec<Instruction> {
        let mut insts = vec![param_ref(src, 0), alloca(dst, 16)];
        insts.extend(roundtrip_body(src, dst, swap_or));
        insts
    }

    /// The pack/unpack sequence without pointer definitions. Tests use it to
    /// build aliasing roots other than an incoming parameter.
    fn roundtrip_body(src: u32, dst: u32, swap_or: bool) -> Vec<Instruction> {
        vec![
            load(10, src),
            gep(11, src, 8),
            load(12, 11),
            cast(13, 12, IrType::U64, IrType::I128),
            cast(14, 10, IrType::U64, IrType::I128),
            bin(
                IrBinOp::Shl,
                15,
                13,
                Operand::Const(IrConst::I64(64)),
                IrType::I128,
            ),
            if swap_or {
                bin(IrBinOp::Or, 16, 14, Operand::Value(Value(15)), IrType::I128)
            } else {
                bin(IrBinOp::Or, 16, 15, Operand::Value(Value(14)), IrType::I128)
            },
            cast(17, 16, IrType::I128, IrType::I64),
            store(17, dst),
            bin(
                IrBinOp::LShr,
                18,
                16,
                Operand::Const(IrConst::I64(64)),
                IrType::I128,
            ),
            cast(19, 18, IrType::I128, IrType::I64),
            gep(20, dst, 8),
            store(19, 20),
        ]
    }

    #[test]
    fn a_sixteen_byte_round_trip_becomes_one_128_bit_load() {
        let mut f = func_with(roundtrip(2, 3));
        let next_value_id = f.next_value_id;
        assert_eq!(run(&mut f), 1, "the canonical shape must be recognised");
        assert_eq!(
            f.next_value_id, next_value_id,
            "the memory copy has no SSA result"
        );
        let insts = &f.blocks[0].instructions;
        // The rewrite is the intrinsic 128-bit copy pair (`Loaddqu`), which the
        // later vector-load forwarding turns into the consumer's memory
        // operand instead of emitting the copy at all.
        let loads: Vec<&Instruction> = insts
            .iter()
            .filter(|i| {
                matches!(
                    i,
                    Instruction::Intrinsic {
                        dest: None,
                        op: crate::ir::intrinsics::IntrinsicOp::Loaddqu,
                        ..
                    }
                )
            })
            .collect();
        assert_eq!(
            loads.len(),
            1,
            "expected one 16-byte Loaddqu, got {insts:?}"
        );
        assert!(
            matches!(
                loads[0],
                Instruction::Intrinsic {
                    dest_ptr: Some(Value(3)),
                    args,
                    ..
                } if matches!(args.as_slice(), [Operand::Value(Value(2))])
            ),
            "the copy must read the source pointer into the destination home"
        );
        // None of the integer-carrier work may survive.
        assert!(
            !insts.iter().any(|i| matches!(
                i,
                Instruction::Store { .. }
                    | Instruction::Load { .. }
                    | Instruction::BinOp {
                        ty: IrType::I128,
                        ..
                    }
            )),
            "the I128 pack/unpack must be gone: {insts:?}"
        );
    }

    #[test]
    fn a_swapped_or_operand_order_is_recognised() {
        let insts = roundtrip_or_order(2, 3, true);
        let mut f = func_with(insts);
        assert_eq!(
            run(&mut f),
            1,
            "or(lo, shl) must collapse as well as or(shl, lo)"
        );
        assert!(
            !f.blocks[0].instructions.iter().any(|i| matches!(
                i,
                Instruction::BinOp {
                    ty: IrType::I128,
                    ..
                }
            )),
            "swapped operand order must collapse too"
        );
    }

    fn insert_after_high_load(insts: &mut Vec<Instruction>, effect: Instruction) {
        let high_load = insts
            .iter()
            .position(|inst| {
                matches!(
                    inst,
                    Instruction::Load {
                        dest: Value(12),
                        ..
                    }
                )
            })
            .expect("high-half source load");
        insts.insert(high_load + 1, effect);
    }

    #[test]
    fn an_unknown_store_between_the_loads_keeps_the_round_trip() {
        let mut insts = roundtrip(2, 3);
        insert_after_high_load(&mut insts, store_const(99));
        let mut f = func_with(insts);
        assert_eq!(run(&mut f), 0, "an unproven intervening store must refuse");
    }

    #[test]
    fn a_store_to_a_proven_distinct_stack_home_is_allowed() {
        let mut insts = roundtrip(2, 3);
        insert_after_high_load(&mut insts, alloca(30, 8));
        let at = insts
            .iter()
            .position(|inst| {
                matches!(
                    inst,
                    Instruction::Alloca {
                        dest: Value(30),
                        ..
                    }
                )
            })
            .unwrap()
            + 1;
        insts.insert(at, store_const(30));
        let mut f = func_with(insts);
        assert_eq!(run(&mut f), 1, "a disjoint local store should not block");
    }

    #[test]
    fn strong_private_globals_can_prove_a_nonoverlapping_copy() {
        let facts = ModuleSymbolFacts {
            aliased_names: FxHashSet::default(),
            identity_witnesses: ["source", "destination"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            ..ModuleSymbolFacts::default()
        };
        let mut f = func_with(global_roundtrip("source", "destination"));
        assert_eq!(
            run_with_symbol_facts(&mut f, &facts, true),
            1,
            "unredirected strong private globals retain the copy optimization"
        );
    }

    #[test]
    fn a_global_alias_is_not_mistaken_for_a_disjoint_object() {
        let facts = ModuleSymbolFacts {
            aliased_names: ["source", "alias_source"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            // Deliberately include both names: the alias marker, not just the
            // linkage class, must defeat the disjointness proof.
            identity_witnesses: ["source", "alias_source", "destination"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            ..ModuleSymbolFacts::default()
        };
        let mut f = func_with(global_roundtrip("source", "alias_source"));
        assert_eq!(
            run_with_symbol_facts(&mut f, &facts, true),
            0,
            "a GNU alias can make distinct GlobalAddr names overlap"
        );
    }

    #[test]
    fn a_shared_intermediate_keeps_the_round_trip() {
        let mut insts = roundtrip(2, 3);
        // A second reader of the packed aggregate.
        insts.push(cast(21, 16, IrType::I128, IrType::I64));
        insts.push(store(21, 98));
        let mut f = func_with(insts);
        assert_eq!(run(&mut f), 0);
    }

    #[test]
    fn overlapping_source_and_destination_keep_the_round_trip() {
        // src = base, dst = base + 8. The first destination half overwrites
        // the source's second half, so moving both source loads to the store
        // site would change the value being copied.
        let mut insts = vec![alloca(2, 32), gep(3, 2, 8)];
        insts.extend(roundtrip_body(2, 3, false));
        let mut f = func_with(insts);
        assert_eq!(run(&mut f), 0, "a partial overlap must refuse");
    }

    #[test]
    fn a_copy_chain_cannot_hide_a_partial_stack_alias() {
        let mut insts = vec![alloca(2, 32), gep(4, 2, 0)];
        insts.push(Instruction::Copy {
            dest: Value(5),
            src: Operand::Value(Value(4)),
        });
        insts.push(gep(3, 2, 8));
        insts.extend(roundtrip_body(5, 3, false));
        let mut f = func_with(insts);
        assert_eq!(run(&mut f), 0, "Copy must not hide the shared alloca root");
    }

    #[test]
    fn a_pointer_cast_chain_cannot_hide_a_partial_stack_alias() {
        let mut insts = vec![alloca(2, 32), gep(4, 2, 0)];
        insts.push(Instruction::Cast {
            dest: Value(5),
            src: Operand::Value(Value(4)),
            from_ty: IrType::Ptr,
            to_ty: IrType::Ptr,
        });
        insts.push(gep(3, 2, 8));
        insts.extend(roundtrip_body(5, 3, false));
        let mut f = func_with(insts);
        assert_eq!(run(&mut f), 0, "Ptr-to-Ptr casts must preserve provenance");
    }

    #[test]
    fn a_loaded_pointer_is_not_assumed_outside_the_current_frame() {
        // `src` is loaded from a local pointer slot and points at the same
        // stack object as `dst` (with an 8-byte offset). The old numeric-root
        // test classified this opaque load result as "not a stack home" and
        // incorrectly treated it as disjoint from the destination alloca.
        let mut insts = vec![
            alloca(2, 32),
            gep(3, 2, 8),
            alloca(4, 8),
            store_ptr(2, 4),
            load_ptr(5, 4),
        ];
        insts.extend(roundtrip_body(5, 3, false));
        let mut f = func_with(insts);
        assert_eq!(run(&mut f), 0, "loaded pointers must fail closed");
    }

    #[test]
    fn extra_uses_of_either_source_load_prevent_deletion() {
        for load_value in [10, 12] {
            let mut insts = roundtrip(2, 3);
            insts.push(cast(30, load_value, IrType::U64, IrType::I128));
            let mut f = func_with(insts);
            assert_eq!(
                run(&mut f),
                0,
                "source load %{} has a second reader",
                load_value
            );
        }
    }

    #[test]
    fn an_extra_use_of_the_right_shift_result_prevents_deletion() {
        let mut insts = roundtrip(2, 3);
        let shift = insts
            .iter()
            .position(|inst| {
                matches!(
                    inst,
                    Instruction::BinOp {
                        dest: Value(18),
                        ..
                    }
                )
            })
            .unwrap();
        // Keep the candidate's original high cast after this extra use so it
        // remains the cast selected as the store-producing half.
        insts.insert(shift + 1, cast(30, 18, IrType::I128, IrType::I64));
        let mut f = func_with(insts);
        assert_eq!(run(&mut f), 0, "the shift result is no longer single-use");
    }

    #[test]
    fn non_store_memory_and_ordering_effects_block_motion() {
        let effects = vec![
            Instruction::AtomicLoad {
                dest: Value(30),
                ptr: Operand::Value(Value(2)),
                ty: IrType::I64,
                ordering: crate::ir::ops::AtomicOrdering::SeqCst,
            },
            Instruction::Load {
                dest: Value(30),
                ptr: Value(2),
                ty: IrType::I64,
                seg_override: AddressSpace::Default,
                volatile: true,
            },
            Instruction::InlineAsm {
                template: "".into(),
                outputs: Vec::new(),
                inputs: Vec::new(),
                clobbers: vec!["memory".into()],
                operand_types: Vec::new(),
                goto_labels: Vec::new(),
                input_symbols: Vec::new(),
                seg_overrides: Vec::new(),
            },
            Instruction::Intrinsic {
                dest: None,
                op: crate::ir::intrinsics::IntrinsicOp::Storedqu,
                dest_ptr: Some(Value(2)),
                args: vec![Operand::Value(Value(31))],
            },
            Instruction::PgoCounterInc {
                name: "counter".into(),
                offset: 0,
                atomic: false,
            },
            Instruction::Intrinsic {
                dest: None,
                op: crate::ir::intrinsics::IntrinsicOp::Mfence,
                dest_ptr: None,
                args: Vec::new(),
            },
        ];
        for effect in effects {
            let label = format!("{effect:?}");
            let mut insts = roundtrip(2, 3);
            insts.insert(0, alloca(31, 16));
            insert_after_high_load(&mut insts, effect);
            let mut f = func_with(insts);
            assert_eq!(run(&mut f), 0, "must not move a read across {label}");
        }
    }

    #[test]
    fn a_non_adjacent_pair_keeps_the_round_trip() {
        let mut insts = roundtrip(2, 3);
        let high_ptr = insts
            .iter_mut()
            .find(|inst| {
                matches!(
                    inst,
                    Instruction::GetElementPtr {
                        dest: Value(11),
                        ..
                    }
                )
            })
            .unwrap();
        *high_ptr = gep(11, 2, 16); // high half 16 bytes away, not 8
        let mut f = func_with(insts);
        assert_eq!(run(&mut f), 0);
    }

    #[test]
    fn a_signed_low_half_is_not_mistaken_for_a_bitwise_copy() {
        let mut insts = roundtrip(2, 3);
        let low_cast = insts
            .iter_mut()
            .find(|inst| {
                matches!(
                    inst,
                    Instruction::Cast {
                        dest: Value(14),
                        ..
                    }
                )
            })
            .unwrap();
        *low_cast = cast(14, 10, IrType::I64, IrType::I128);
        let mut f = func_with(insts);
        assert_eq!(
            run(&mut f),
            0,
            "a signed widening cast can smear the low half's sign into the high half"
        );
    }

    #[test]
    fn a_32_bit_source_is_not_matched() {
        let mut insts = roundtrip(2, 3);
        let high_cast = insts
            .iter_mut()
            .find(|inst| {
                matches!(
                    inst,
                    Instruction::Cast {
                        dest: Value(13),
                        ..
                    }
                )
            })
            .unwrap();
        *high_cast = cast(13, 12, IrType::U32, IrType::I128);
        let mut f = func_with(insts);
        assert_eq!(run(&mut f), 0);
    }

    // ── Carrier reload collapse ─────────────────────────────────────────────
    //
    // The post-call shape of `return f()` for a 16-byte vector aggregate:
    // the I128 carrier is split into two 64-bit stores and immediately
    // reassembled by a `VecLoadI64x2` of the same staging slot.  The
    // collapse forwards the carrier to the load's users and then retires
    // the now-unreadable staging stores.

    fn vecload(dest: u32, ptr: u32, off: i64) -> Instruction {
        Instruction::Intrinsic {
            dest: Some(Value(dest)),
            op: crate::ir::intrinsics::IntrinsicOp::VecLoadI64x2,
            dest_ptr: None,
            args: vec![
                Operand::Value(Value(ptr)),
                Operand::Const(IrConst::I64(off)),
            ],
        }
    }

    /// A call returning a 16-byte vector through the I128 carrier:
    /// SysV classes [Sse, SseUp], i.e. the value arrives in %xmm0.
    fn vec128_call(dest: u32, arg: u32) -> Instruction {
        Instruction::Call {
            func: "mk4".to_string(),
            info: crate::ir::reexports::CallInfo {
                dest: Some(Value(dest)),
                args: vec![Operand::Value(Value(arg))],
                arg_types: vec![IrType::Ptr],
                num_fixed_args: 1,
                return_type: IrType::I128,
                ret_is_vector128: true,
                ..Default::default()
            },
        }
    }

    /// `run` on a split of carrier `%5` into the staging home `%6` whose
    /// READER must go on reading memory.  One rewrite is left, and it is not
    /// the reader's: the two half stores become the one 16-byte store of the
    /// carrier (`merge_carrier_half_stores`) -- the same sixteen bytes,
    /// written once, and the reader forwards from one store instead of
    /// stalling on two.
    fn assert_only_the_staging_halves_merge(f: &mut IrFunction) {
        assert_eq!(run(f), 1, "one rewrite, the merge of the half stores");
        let whole = (
            Operand::Value(Value(5)),
            Operand::Value(Value(6)),
            Operand::Const(IrConst::I64(0)),
        );
        let stores: Vec<_> = f.blocks[0]
            .instructions
            .iter()
            .filter_map(|i| match i {
                Instruction::Intrinsic {
                    dest: None,
                    op: crate::ir::intrinsics::IntrinsicOp::VecStoreI64x2,
                    dest_ptr: Some(_),
                    args,
                } => Some((args[0], args[1], args[2])),
                _ => None,
            })
            .collect();
        assert!(stores.contains(&whole), "{stores:?}");
        assert!(
            !f.blocks[0].instructions.iter().any(|i| matches!(
                i,
                Instruction::Store {
                    ptr: Value(6 | 10),
                    ..
                }
            )),
            "the two half stores are gone"
        );
    }

    /// carrier %5 (I128 vector128 call return), staging alloca %6,
    /// reload %11; `Return %11`.
    fn carrier_split(insts_before_load: &mut Vec<Instruction>) -> IrFunction {
        let mut insts = vec![
            param_ref(2, 0),
            vec128_call(5, 2),
            alloca(6, 16),
            cast(7, 5, IrType::I128, IrType::I64),
            store(7, 6),
            bin(
                IrBinOp::LShr,
                8,
                5,
                Operand::Const(IrConst::I64(64)),
                IrType::I128,
            ),
            cast(9, 8, IrType::I128, IrType::I64),
            gep(10, 6, 8),
            store(9, 10),
        ];
        insts.append(insts_before_load);
        insts.push(vecload(11, 6, 0));
        let mut f = func_with(insts);
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(11))));
        f
    }

    #[test]
    fn a_carrier_split_reload_collapses_to_the_carrier() {
        let mut f = carrier_split(&mut Vec::new());
        assert_eq!(run(&mut f), 1, "the collapse must be counted");
        let insts = &f.blocks[0].instructions;
        assert!(
            !insts.iter().any(|i| matches!(
                i,
                Instruction::Intrinsic {
                    op: crate::ir::intrinsics::IntrinsicOp::VecLoadI64x2,
                    ..
                }
            )),
            "the reload must be gone"
        );
        assert!(
            matches!(
                f.blocks[0].terminator,
                Terminator::Return(Some(Operand::Value(Value(5))))
            ),
            "the return must read the carrier directly: {:?}",
            f.blocks[0].terminator
        );
        assert!(
            !insts.iter().any(|i| matches!(i, Instruction::Store { .. })),
            "the staging stores are unreadable and must be purged: {insts:?}"
        );
    }

    #[test]
    fn a_zero_prefill_of_the_staging_home_is_purged_with_the_split() {
        // `__m128i v = _mm_setzero_si128(); v = f(p); return v;` leaves an
        // extra constant store into the same home before the split.
        let mut f = carrier_split(&mut Vec::new());
        f.blocks[0].instructions.insert(3, store_const(6));
        assert_eq!(run(&mut f), 1);
        assert!(
            !f.blocks[0]
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Store { .. })),
            "the zero prefill writes a slot nobody reads any more"
        );
    }

    #[test]
    fn a_memory_barrier_between_split_and_reload_declines() {
        // A store through an unrelated pointer may alias the staging home's
        // observers; the window scan must refuse to forward across it.
        let mut f = carrier_split(&mut vec![store_const(2)]);
        assert_only_the_staging_halves_merge(&mut f);
        assert!(f.blocks[0].instructions.iter().any(|i| matches!(
            i,
            Instruction::Intrinsic {
                op: crate::ir::intrinsics::IntrinsicOp::VecLoadI64x2,
                ..
            }
        )));
    }

    #[test]
    fn halves_of_two_different_carriers_decline() {
        let mut f = carrier_split(&mut Vec::new());
        // Retarget the high half's shift onto a second carrier %25.
        f.blocks[0].instructions.insert(2, vec128_call(25, 2));
        for inst in &mut f.blocks[0].instructions {
            if let Instruction::BinOp {
                dest: Value(8),
                lhs,
                ..
            } = inst
            {
                *lhs = Operand::Value(Value(25));
            }
        }
        assert_eq!(run(&mut f), 0);
    }

    #[test]
    fn a_carrier_that_is_not_a_vector128_call_return_declines() {
        // An [Integer, Integer] I128 — `__int128` punned to a vector — must
        // not be forwarded into vector users: the value lives in a GP pair,
        // not an XMM, and the substitution's safety argument does not hold.
        let mut f = carrier_split(&mut Vec::new());
        for inst in &mut f.blocks[0].instructions {
            if let Instruction::Call { info, .. } = inst {
                info.ret_is_vector128 = false;
            }
        }
        assert_eq!(run(&mut f), 0, "GP-pair carriers must fail closed");

        // Same for a carrier that is not a call return at all.
        let mut g = carrier_split(&mut Vec::new());
        g.blocks[0].instructions[1] = cast(5, 2, IrType::U64, IrType::I128);
        assert_eq!(run(&mut g), 0, "non-call carriers must fail closed");
    }

    // ── Carrier halves stored where no vector reads them ─────────────────────
    //
    // `*p = gw(a);`: the two halves of the call's `%xmm0` go to `p` and
    // `p + 8`, and nothing in the block loads the 16 bytes back.

    /// carrier %5 stored through the pointer parameter %2: low half first
    /// unless `high_first`, with `between` standing between the two stores.
    fn carrier_stored(high_first: bool, between: Vec<Instruction>) -> IrFunction {
        let low = vec![cast(7, 5, IrType::I128, IrType::I64), store(7, 2)];
        let high = vec![
            bin(
                IrBinOp::LShr,
                8,
                5,
                Operand::Const(IrConst::I64(64)),
                IrType::I128,
            ),
            cast(9, 8, IrType::I128, IrType::I64),
            gep(10, 2, 8),
            store(9, 10),
        ];
        let mut insts = vec![param_ref(2, 0), vec128_call(5, 2)];
        let (first, second) = if high_first { (high, low) } else { (low, high) };
        insts.extend(first);
        insts.extend(between);
        insts.extend(second);
        func_with(insts)
    }

    /// The whole-vector stores of `f`, as `(payload, pointer, offset)`.
    fn vector_stores(f: &IrFunction) -> Vec<(Operand, Operand, Operand)> {
        f.blocks[0]
            .instructions
            .iter()
            .filter_map(|i| match i {
                Instruction::Intrinsic {
                    dest: None,
                    op: crate::ir::intrinsics::IntrinsicOp::VecStoreI64x2,
                    dest_ptr: Some(_),
                    args,
                } => Some((args[0], args[1], args[2])),
                _ => None,
            })
            .collect()
    }

    fn scalar_stores(f: &IrFunction) -> usize {
        f.blocks[0]
            .instructions
            .iter()
            .filter(|i| matches!(i, Instruction::Store { .. }))
            .count()
    }

    #[test]
    fn the_two_halves_of_a_carrier_are_stored_as_the_vector_they_are() {
        for high_first in [false, true] {
            let mut f = carrier_stored(high_first, Vec::new());
            assert_eq!(run(&mut f), 1, "high_first={high_first}");
            assert_eq!(
                vector_stores(&f),
                [(
                    Operand::Value(Value(5)),
                    Operand::Value(Value(2)),
                    Operand::Const(IrConst::I64(0))
                )],
                "one 16-byte store of the carrier at the low half's address"
            );
            assert_eq!(scalar_stores(&f), 0, "both half stores are gone");
            // ... and so is what only fed them.  The call and the store are
            // all that is left: the object has whole-vector accesses only.
            let insts = &f.blocks[0].instructions;
            assert!(
                matches!(
                    insts.as_slice(),
                    [
                        Instruction::ParamRef { .. },
                        Instruction::Call { .. },
                        Instruction::Intrinsic { dest: None, .. }
                    ]
                ),
                "{insts:?}"
            );
        }
    }

    #[test]
    fn a_feeder_of_a_merged_pair_that_something_else_reads_stays() {
        // The high word is returned as well, and the high half is written
        // again through its address: the truncation, the shift under it and
        // the address keep their readers; only the low truncation goes.
        let mut f = carrier_stored(false, Vec::new());
        f.blocks[0].instructions.push(store_const(10));
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(9))));
        assert_eq!(run(&mut f), 1);
        let defined: Vec<u32> = f.blocks[0]
            .instructions
            .iter()
            .filter_map(|i| i.dest().map(|d| d.0))
            .collect();
        for kept in [8, 9, 10] {
            assert!(defined.contains(&kept), "%{kept} has a reader: {defined:?}");
        }
        assert!(
            !defined.contains(&7),
            "the low truncation fed the store only"
        );
        assert_eq!(vector_stores(&f).len(), 1);
        assert_eq!(scalar_stores(&f), 1, "the later write of the high half");
        assert!(
            matches!(
                f.blocks[0].instructions.last(),
                Some(Instruction::Store { ptr: Value(10), .. })
            ),
            "... which still comes after the vector store"
        );
    }

    #[test]
    fn a_carrier_stored_on_a_target_without_value_forms_keeps_its_halves() {
        let mut f = carrier_stored(false, Vec::new());
        assert_eq!(
            run_with_symbol_facts(&mut f, &ModuleSymbolFacts::default(), false),
            0
        );
        assert_eq!(scalar_stores(&f), 2);
        assert!(vector_stores(&f).is_empty());
    }

    #[test]
    fn halves_with_memory_traffic_between_them_stay_two_stores() {
        // The earlier half would arrive later: a load in between would read
        // the bytes it was to overwrite, a store or a call could be reordered
        // with it.
        let reads = load(40, 2);
        let writes = store_const(2);
        let calls = vec128_call(41, 2);
        for between in [reads, writes, calls] {
            for high_first in [false, true] {
                let mut f = carrier_stored(high_first, vec![between.clone()]);
                run(&mut f);
                assert!(
                    vector_stores(&f).is_empty(),
                    "merged across {between:?} (high_first={high_first})"
                );
                assert!(scalar_stores(&f) >= 2);
            }
        }
    }

    #[test]
    fn only_arithmetic_that_cannot_trap_may_stand_between_the_halves() {
        // The merged store stands where the later half stood.  A division
        // between the two can trap with the earlier half already written;
        // an addition cannot do anything anybody observes.
        for (op, ty, merges) in [
            (IrBinOp::Add, IrType::I64, true),
            (IrBinOp::Mul, IrType::I64, true),
            (IrBinOp::Shl, IrType::I64, true),
            (IrBinOp::SDiv, IrType::I64, false),
            (IrBinOp::UDiv, IrType::I64, false),
            (IrBinOp::SRem, IrType::I64, false),
            (IrBinOp::URem, IrType::I64, false),
            // An inexact or overflowing sum raises a flag, and with the
            // exception unmasked a signal.
            (IrBinOp::Add, IrType::F64, false),
            (IrBinOp::Mul, IrType::F32, false),
        ] {
            for high_first in [false, true] {
                let between = vec![bin(op, 40, 2, Operand::Value(Value(2)), ty)];
                let mut f = carrier_stored(high_first, between);
                // `%40` has a reader, so it is not swept as a dead feeder.
                f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(40))));
                run(&mut f);
                assert_eq!(
                    vector_stores(&f).len(),
                    usize::from(merges),
                    "{op:?} {ty:?} between the halves (high_first={high_first})"
                );
                assert_eq!(scalar_stores(&f), if merges { 0 } else { 2 });
            }
        }
        // A conversion from or to a floating type raises `invalid` for a
        // value out of range; one between integers raises nothing.
        for (from_ty, to_ty, merges) in [
            (IrType::I64, IrType::I32, true),
            (IrType::I64, IrType::F64, false),
            (IrType::F64, IrType::I64, false),
        ] {
            let mut f = carrier_stored(false, vec![cast(40, 2, from_ty, to_ty)]);
            f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(40))));
            run(&mut f);
            assert_eq!(
                vector_stores(&f).len(),
                usize::from(merges),
                "cast {from_ty:?} -> {to_ty:?} between the halves"
            );
        }
    }

    #[test]
    fn halves_of_another_carrier_or_another_kind_of_value_stay_two_stores() {
        // The high half comes from a second call's result.
        let mut f = carrier_stored(false, Vec::new());
        f.blocks[0].instructions.insert(2, vec128_call(25, 2));
        for inst in &mut f.blocks[0].instructions {
            if let Instruction::BinOp {
                dest: Value(8),
                lhs,
                ..
            } = inst
            {
                *lhs = Operand::Value(Value(25));
            }
        }
        assert_eq!(run(&mut f), 0);
        assert!(vector_stores(&f).is_empty());

        // The carrier is no `%xmm0` result: an `__int128` in a register pair.
        let mut g = carrier_stored(false, Vec::new());
        for inst in &mut g.blocks[0].instructions {
            if let Instruction::Call { info, .. } = inst {
                info.ret_is_vector128 = false;
            }
        }
        assert_eq!(run(&mut g), 0);
        assert!(vector_stores(&g).is_empty());

        // The two stores are not eight bytes apart.
        let mut h = carrier_stored(false, Vec::new());
        for inst in &mut h.blocks[0].instructions {
            if let Instruction::GetElementPtr { offset, .. } = inst {
                *offset = Operand::Const(IrConst::I64(16));
            }
        }
        assert_eq!(run(&mut h), 0);
        assert!(vector_stores(&h).is_empty());
    }

    #[test]
    fn a_carrier_that_a_vector_reads_back_is_handed_over_not_stored() {
        // The reload collapses first; the staging stores are purged, and
        // nothing is left to merge.
        let mut f = carrier_split(&mut Vec::new());
        assert_eq!(run(&mut f), 1);
        assert!(vector_stores(&f).is_empty());
        assert_eq!(scalar_stores(&f), 0);
    }

    // ── Carrier to call argument ────────────────────────────────────────────
    //
    // `g(f(a), b)`: the inner call's carrier is split into the temporary
    // that the outer call names as a by-value 16-byte vector argument.  On
    // x86-64 that argument may be the vector itself, so the call takes the
    // carrier and the temporary is gone.

    /// `call g(args...)`, every argument a 16-byte vector by value.
    fn vec_arg_call(args: &[u32]) -> Instruction {
        use crate::common::types::EightbyteClass::{Sse, SseUp};
        let n = args.len();
        Instruction::Call {
            func: "g".to_string(),
            info: crate::ir::reexports::CallInfo {
                dest: None,
                args: args.iter().map(|a| Operand::Value(Value(*a))).collect(),
                arg_types: vec![IrType::Ptr; n],
                num_fixed_args: n,
                return_type: IrType::Void,
                struct_arg_sizes: vec![Some(16); n],
                struct_arg_aligns: vec![Some(16); n],
                struct_arg_classes: vec![vec![Sse, SseUp]; n],
                struct_arg_fp_agg_classes: vec![None; n],
                struct_arg_is_f128_sse: vec![false; n],
                ..Default::default()
            },
        }
    }

    /// carrier %5 split into the staging alloca %6, then `call`.
    fn carrier_split_then(between: Vec<Instruction>, call: Instruction) -> IrFunction {
        let mut f = carrier_split(&mut Vec::new());
        // Drop the reload `carrier_split` ends with; the call is the reader.
        f.blocks[0].instructions.pop();
        f.blocks[0].instructions.extend(between);
        f.blocks[0].instructions.push(call);
        f.blocks[0].terminator = Terminator::Return(None);
        f
    }

    fn outer_call_args(f: &IrFunction) -> Vec<Operand> {
        f.blocks[0]
            .instructions
            .iter()
            .find_map(|i| match i {
                Instruction::Call { func, info } if func == "g" => Some(info.args.clone()),
                _ => None,
            })
            .expect("the outer call")
    }

    #[test]
    fn a_carrier_split_feeding_a_register_argument_becomes_the_carrier() {
        // The temporary in both positions: each is rewritten.
        let mut f = carrier_split_then(Vec::new(), vec_arg_call(&[6, 30, 6]));
        assert_eq!(run(&mut f), 2, "one rewrite per argument position");
        assert_eq!(
            outer_call_args(&f),
            vec![
                Operand::Value(Value(5)),
                Operand::Value(Value(30)),
                Operand::Value(Value(5))
            ]
        );
        let insts = &f.blocks[0].instructions;
        assert!(
            !insts
                .iter()
                .any(|i| matches!(i, Instruction::Store { .. } | Instruction::Alloca { .. })),
            "nothing reads the temporary any more: {insts:?}"
        );
    }

    #[test]
    fn a_memory_barrier_between_the_split_and_the_call_declines() {
        // The call reads the temporary's bytes at the call: a store in
        // between may have changed them.
        let mut f = carrier_split_then(vec![store_const(2)], vec_arg_call(&[6]));
        assert_only_the_staging_halves_merge(&mut f);
        assert_eq!(outer_call_args(&f), vec![Operand::Value(Value(6))]);
        // ... and so may another call.
        let mut f = carrier_split_then(vec![vec128_call(40, 2)], vec_arg_call(&[6]));
        assert_only_the_staging_halves_merge(&mut f);
        assert_eq!(outer_call_args(&f), vec![Operand::Value(Value(6))]);
    }

    #[test]
    fn an_argument_the_call_does_not_stage_from_a_register_keeps_its_address() {
        // The ninth vector overflows to the stack and is copied from its
        // address.
        let mut f = carrier_split_then(
            Vec::new(),
            vec_arg_call(&[30, 30, 30, 30, 30, 30, 30, 30, 6]),
        );
        assert_only_the_staging_halves_merge(&mut f);
        assert_eq!(outer_call_args(&f)[8], Operand::Value(Value(6)));

        // A plain pointer argument: the callee receives the address.
        let mut plain = vec_arg_call(&[6]);
        if let Instruction::Call { info, .. } = &mut plain {
            info.struct_arg_sizes = vec![None];
            info.struct_arg_aligns = vec![None];
            info.struct_arg_classes = vec![Vec::new()];
        }
        let mut f = carrier_split_then(Vec::new(), plain);
        assert_only_the_staging_halves_merge(&mut f);
        assert_eq!(outer_call_args(&f), vec![Operand::Value(Value(6))]);

        // Win64 passes the vector by reference.
        let mut ms = vec_arg_call(&[6]);
        if let Instruction::Call { info, .. } = &mut ms {
            info.calling_convention = crate::common::types::CallingConvention::MicrosoftX64;
        }
        let mut f = carrier_split_then(Vec::new(), ms);
        assert_only_the_staging_halves_merge(&mut f);
        assert_eq!(outer_call_args(&f), vec![Operand::Value(Value(6))]);
    }

    #[test]
    fn a_call_argument_stays_an_address_where_value_forms_are_not_emitted() {
        // i686, AArch64 and RISC-V read a by-value vector argument through
        // its address only.
        let mut f = carrier_split_then(Vec::new(), vec_arg_call(&[6]));
        assert_eq!(
            run_with_symbol_facts(&mut f, &ModuleSymbolFacts::default(), false),
            0
        );
        assert_eq!(outer_call_args(&f), vec![Operand::Value(Value(6))]);
    }

    #[test]
    fn a_call_argument_fed_by_another_kind_of_carrier_declines() {
        // A GP-pair I128 is not a vector register's content.
        let mut f = carrier_split_then(Vec::new(), vec_arg_call(&[6]));
        for inst in &mut f.blocks[0].instructions {
            if let Instruction::Call { func, info } = inst {
                if func == "mk4" {
                    info.ret_is_vector128 = false;
                }
            }
        }
        assert_eq!(run(&mut f), 0);
        assert_eq!(outer_call_args(&f), vec![Operand::Value(Value(6))]);

        // Halves of two different carriers are no single value.
        let mut f = carrier_split_then(Vec::new(), vec_arg_call(&[6]));
        f.blocks[0].instructions.insert(2, vec128_call(25, 2));
        for inst in &mut f.blocks[0].instructions {
            if let Instruction::BinOp {
                dest: Value(8),
                lhs,
                ..
            } = inst
            {
                *lhs = Operand::Value(Value(25));
            }
        }
        assert_eq!(run(&mut f), 0);
        assert_eq!(outer_call_args(&f), vec![Operand::Value(Value(6))]);
    }

    // ── A `%ymm0` result to a call argument ─────────────────────────────────
    //
    // `h(h(a, b), b)` at 256 bits: the inner result lives in the buffer the
    // inner call was handed, and the outer call names that buffer as a
    // by-value argument.  The read becomes an explicit whole-register load.

    /// `call h(%buf, args...)`: a 32-byte vector result through the hidden
    /// buffer `%buf`, every real argument a 32-byte vector by value.
    fn ymm_call(buf: u32, args: &[u32]) -> Instruction {
        use crate::common::types::EightbyteClass::{Sse, SseUp};
        let ymm = vec![Sse, SseUp, SseUp, SseUp];
        let n = args.len() + 1;
        let mut sizes = vec![Some(32); n];
        sizes[0] = None;
        let mut classes = vec![ymm.clone(); n];
        classes[0] = Vec::new();
        Instruction::Call {
            func: "h".to_string(),
            info: crate::ir::reexports::CallInfo {
                dest: None,
                args: std::iter::once(buf)
                    .chain(args.iter().copied())
                    .map(|a| Operand::Value(Value(a)))
                    .collect(),
                arg_types: vec![IrType::Ptr; n],
                num_fixed_args: n,
                return_type: IrType::Ptr,
                struct_arg_sizes: sizes,
                struct_arg_aligns: vec![None; n],
                struct_arg_classes: classes,
                struct_arg_fp_agg_classes: vec![None; n],
                struct_arg_is_f128_sse: vec![false; n],
                is_sret: true,
                ret_eightbyte_classes: ymm,
                ..Default::default()
            },
        }
    }

    fn calls_of(f: &IrFunction) -> Vec<Vec<Operand>> {
        f.blocks[0]
            .instructions
            .iter()
            .filter_map(|i| match i {
                Instruction::Call { info, .. } => Some(info.args.clone()),
                _ => None,
            })
            .collect()
    }

    fn ymm_loads_of(f: &IrFunction) -> Vec<(Value, Value)> {
        f.blocks[0]
            .instructions
            .iter()
            .filter_map(|i| match i {
                Instruction::Intrinsic {
                    dest: Some(d),
                    op: crate::ir::intrinsics::IntrinsicOp::VecLoadI64x4,
                    args,
                    ..
                } => match args.as_slice() {
                    [Operand::Value(p), Operand::Const(IrConst::I64(0))] => Some((*d, *p)),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_ymm_result_passed_on_is_loaded_and_passed_by_value() {
        // %6, %7: the result buffers of the inner and the outer call.
        let mut f = func_with(vec![
            alloca(6, 32),
            alloca(7, 32),
            ymm_call(6, &[30, 31]),
            ymm_call(7, &[6, 31, 6]),
        ]);
        assert_eq!(run(&mut f), 2, "one explicit read per argument position");
        let loads = ymm_loads_of(&f);
        assert_eq!(loads.len(), 2);
        assert!(loads.iter().all(|(_, p)| *p == Value(6)), "{loads:?}");
        let outer = &calls_of(&f)[1];
        assert_eq!(outer[0], Operand::Value(Value(7)), "its own buffer stays");
        assert_eq!(outer[1], Operand::Value(loads[0].0));
        assert_eq!(outer[2], Operand::Value(Value(31)));
        assert_eq!(outer[3], Operand::Value(loads[1].0));
        // The loads sit between the two calls, in front of the consumer.
        let insts = &f.blocks[0].instructions;
        let first_call = insts
            .iter()
            .position(|i| matches!(i, Instruction::Call { .. }))
            .expect("the producing call");
        assert!(matches!(
            insts[first_call + 1],
            Instruction::Intrinsic { .. }
        ));
        assert!(matches!(
            insts[first_call + 2],
            Instruction::Intrinsic { .. }
        ));
        assert!(matches!(insts[first_call + 3], Instruction::Call { .. }));
        // A second run finds nothing to do.
        assert_eq!(run(&mut f), 0);
    }

    #[test]
    fn a_ymm_argument_that_is_no_fresh_result_keeps_its_address() {
        // Memory moves between the producing call and the consumer.
        let mut f = func_with(vec![
            alloca(6, 32),
            alloca(7, 32),
            ymm_call(6, &[30]),
            store_const(2),
            ymm_call(7, &[6]),
        ]);
        assert_eq!(run(&mut f), 0);
        assert_eq!(calls_of(&f)[1][1], Operand::Value(Value(6)));

        // The buffer of no call at all: a plain 32-byte local.
        let mut f = func_with(vec![alloca(6, 32), alloca(7, 32), ymm_call(7, &[6])]);
        assert_eq!(run(&mut f), 0);

        // Another call's result: the latest writer of the buffer decides,
        // and here a call that does not write it sits in between.
        let mut f = func_with(vec![
            alloca(6, 32),
            alloca(7, 32),
            alloca(8, 32),
            ymm_call(6, &[30]),
            ymm_call(8, &[30]),
            ymm_call(7, &[6]),
        ]);
        assert_eq!(run(&mut f), 0);
        assert_eq!(calls_of(&f)[2][1], Operand::Value(Value(6)));

        // Value forms are an x86-64 shape.
        let mut f = func_with(vec![
            alloca(6, 32),
            alloca(7, 32),
            ymm_call(6, &[30]),
            ymm_call(7, &[6]),
        ]);
        assert_eq!(
            run_with_symbol_facts(&mut f, &ModuleSymbolFacts::default(), false),
            0
        );
        assert!(ymm_loads_of(&f).is_empty());
    }

    #[test]
    fn an_argument_that_names_half_of_the_temporary_declines() {
        // `%t + 8` names the high half and eight bytes beyond the object.
        let mut f = carrier_split_then(Vec::new(), vec_arg_call(&[10]));
        assert_only_the_staging_halves_merge(&mut f);
        assert_eq!(outer_call_args(&f), vec![Operand::Value(Value(10))]);
    }

    #[test]
    fn a_reload_at_the_wrong_offset_declines() {
        let mut f = carrier_split(&mut Vec::new());
        for inst in &mut f.blocks[0].instructions {
            if let Instruction::Intrinsic { args, .. } = inst {
                args[1] = Operand::Const(IrConst::I64(8));
            }
        }
        assert_only_the_staging_halves_merge(&mut f);
        assert!(
            matches!(
                f.blocks[0].terminator,
                Terminator::Return(Some(Operand::Value(Value(11))))
            ),
            "the reload is not the carrier: it reads eight bytes further on"
        );
    }

    // ── Whole-vector round-trip forwarding ──────────────────────────────
    //
    // The post-vectorizer staging shape: a vector intrinsic result is
    // stored whole into a private slot and immediately reloaded whole
    // (possibly under a different lane label).  The forwarder hands the
    // producer's register value straight to the reload's users; the purge
    // then retires the store, the slot and the slot's alloca.

    fn vecstore_f32(val: u32, ptr: u32, off: i64) -> Instruction {
        Instruction::Intrinsic {
            dest: None,
            op: crate::ir::intrinsics::IntrinsicOp::VecStoreF32x4,
            dest_ptr: Some(Value(ptr)),
            args: vec![
                Operand::Value(Value(val)),
                Operand::Value(Value(ptr)),
                Operand::Const(IrConst::I64(off)),
            ],
        }
    }

    fn broadcast_f32(dest: u32, src: u32) -> Instruction {
        Instruction::Intrinsic {
            dest: Some(Value(dest)),
            op: crate::ir::intrinsics::IntrinsicOp::VecBroadcastF32x4,
            dest_ptr: None,
            args: vec![Operand::Value(Value(src))],
        }
    }

    /// broadcast %5, staging alloca %6, store, reload %11; `Return %11`.
    fn vector_roundtrip(insts_between: &mut Vec<Instruction>) -> IrFunction {
        let mut insts = vec![
            param_ref(2, 0),
            alloca(6, 16),
            broadcast_f32(5, 2),
            vecstore_f32(5, 6, 0),
        ];
        insts.append(insts_between);
        insts.push(vecload(11, 6, 0));
        let mut f = func_with(insts);
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(11))));
        f
    }

    #[test]
    fn a_vector_roundtrip_forwards_the_stored_value() {
        let mut f = vector_roundtrip(&mut Vec::new());
        assert_eq!(run(&mut f), 1, "the forward must be counted");
        assert!(
            matches!(
                f.blocks[0].terminator,
                Terminator::Return(Some(Operand::Value(Value(5))))
            ),
            "the return must read the producer directly: {:?}",
            f.blocks[0].terminator
        );
        let insts = &f.blocks[0].instructions;
        assert!(
            !insts.iter().any(|i| matches!(
                i,
                Instruction::Intrinsic {
                    op: crate::ir::intrinsics::IntrinsicOp::VecLoadI64x2
                        | crate::ir::intrinsics::IntrinsicOp::VecStoreF32x4,
                    ..
                }
            )),
            "the store and the reload are both frame traffic: {insts:?}"
        );
        assert!(
            !insts
                .iter()
                .any(|i| matches!(i, Instruction::Alloca { .. })),
            "the staging object is dead and must not cost frame bytes: {insts:?}"
        );
    }

    #[test]
    fn the_latest_store_wins_a_forwarded_roundtrip() {
        // Two whole-vector stores to the same slot: the reload observes the
        // SECOND one's bytes, so the backward scan must forward %15, not %5.
        let mut f = vector_roundtrip(&mut vec![broadcast_f32(15, 2), vecstore_f32(15, 6, 0)]);
        // >= 1: the forward plus (since kill_overwritten_vec16_stores) the
        // now-dead FIRST store to the slot.
        assert!(run(&mut f) >= 1);
        assert!(
            matches!(
                f.blocks[0].terminator,
                Terminator::Return(Some(Operand::Value(Value(15))))
            ),
            "the reload observes the latest store: {:?}",
            f.blocks[0].terminator
        );
    }

    #[test]
    fn a_roundtrip_of_a_non_vector_producer_declines() {
        // The stored value is an I128 call carrier, not a vector intrinsic
        // result.  Forwarding it into the reload's users would hand an
        // [Sse, SseUp] carrier to consumers the backend only serves through
        // memory (observed live as a read of an uninitialized register:
        // `movdqa %xmm15, %xmm0`), so the producer gate must fail closed.
        let mut f = vector_roundtrip(&mut Vec::new());
        f.blocks[0].instructions[2] = vec128_call(5, 2);
        assert_eq!(run(&mut f), 0, "a call carrier is not a vector producer");
        assert!(f.blocks[0].instructions.iter().any(|i| matches!(
            i,
            Instruction::Intrinsic {
                op: crate::ir::intrinsics::IntrinsicOp::VecLoadI64x2,
                ..
            }
        )));
    }

    #[test]
    fn a_barrier_between_vector_store_and_reload_declines() {
        // A store through an unrelated pointer may alias the slot.
        let mut f = vector_roundtrip(&mut vec![store_const(2)]);
        assert_eq!(run(&mut f), 0);
    }

    #[test]
    fn a_roundtrip_at_a_different_offset_declines() {
        let mut f = vector_roundtrip(&mut Vec::new());
        for inst in &mut f.blocks[0].instructions {
            if let Instruction::Intrinsic {
                dest: Some(Value(11)),
                args,
                ..
            } = inst
            {
                args[1] = Operand::Const(IrConst::I64(8));
            }
        }
        assert_eq!(run(&mut f), 0, "offset 8 reads bytes the store never wrote");
    }

    #[test]
    fn a_param_home_survives_the_dead_object_purge() {
        // Same proven-dead web, but the alloca is a parameter home: the
        // prologue writes it behind the IR's back, so only the IR-visible
        // store may die — the slot itself must stay.
        let mut f = vector_roundtrip(&mut Vec::new());
        f.param_alloca_values = vec![Value(6)];
        assert_eq!(run(&mut f), 1, "the forward itself still fires");
        assert!(
            f.blocks[0]
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Alloca { dest: Value(6), .. })),
            "a parameter home must survive: {:?}",
            f.blocks[0].instructions
        );
    }

    fn setzero(dest: u32, ptr: u32) -> Instruction {
        Instruction::Intrinsic {
            dest: Some(Value(dest)),
            op: crate::ir::intrinsics::IntrinsicOp::Setzero128,
            dest_ptr: Some(Value(ptr)),
            args: vec![],
        }
    }

    fn vecstore_i64(val: u32, ptr: u32, off: i64) -> Instruction {
        Instruction::Intrinsic {
            dest: None,
            op: crate::ir::intrinsics::IntrinsicOp::VecStoreI64x2,
            dest_ptr: Some(Value(ptr)),
            args: vec![
                Operand::Value(Value(val)),
                Operand::Value(Value(ptr)),
                Operand::Const(IrConst::I64(off)),
            ],
        }
    }

    #[test]
    fn a_zero_initialized_home_collapses_through_the_purge_interleave() {
        // `__m128i v = _mm_setzero_si128(); v = f(p); return v;` — the
        // chain only collapses when the purge runs INSIDE the fixpoint:
        // the forwarder hands the carrier reload to the home's reader, the
        // reload's remaining use is the now-unreadable home store, and the
        // next collapse round needs that store gone to see a return-only
        // reload.  End state: `Return %carrier`, no stores, no loads, no
        // zero fill, no staging objects.
        let insts = vec![
            param_ref(2, 0),
            alloca(30, 16), // zero-prefill slot
            alloca(40, 16), // v's home
            setzero(31, 30),
            vecload(32, 30, 0),
            vecstore_i64(32, 40, 0),
            vec128_call(5, 2),
            alloca(6, 16), // carrier staging
            cast(7, 5, IrType::I128, IrType::I64),
            store(7, 6),
            bin(
                IrBinOp::LShr,
                8,
                5,
                Operand::Const(IrConst::I64(64)),
                IrType::I128,
            ),
            cast(9, 8, IrType::I128, IrType::I64),
            gep(10, 6, 8),
            store(9, 10),
            vecload(11, 6, 0),
            vecstore_i64(11, 40, 0),
            vecload(14, 40, 0),
        ];
        let mut f = func_with(insts);
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(14))));
        assert!(run(&mut f) >= 2, "forward + collapse must both fire");
        assert!(
            matches!(
                f.blocks[0].terminator,
                Terminator::Return(Some(Operand::Value(Value(5))))
            ),
            "the return must read the carrier directly: {:?}",
            f.blocks[0].terminator
        );
        let insts = &f.blocks[0].instructions;
        assert!(
            !insts.iter().any(|i| matches!(
                i,
                Instruction::Store { .. }
                    | Instruction::Alloca { .. }
                    | Instruction::Intrinsic { .. }
            )),
            "every store, staging object, zero fill and dead load must be \
             retired: {insts:?}"
        );
    }

    #[test]
    fn a_zero_fill_with_a_used_value_destination_keeps_its_object() {
        // The zero intrinsic's VALUE feeds a real consumer: deleting the
        // instruction would orphan it, so the web fails closed even though
        // the pointer write itself is unread.
        let insts = vec![
            param_ref(2, 0),
            alloca(30, 16),
            setzero(31, 30),
            // The zero VALUE escapes through a whole-vector store to the
            // caller's buffer — a live use the purge must respect.
            Instruction::Intrinsic {
                dest: None,
                op: crate::ir::intrinsics::IntrinsicOp::VecStoreI64x2,
                dest_ptr: Some(Value(2)),
                args: vec![
                    Operand::Value(Value(31)),
                    Operand::Value(Value(2)),
                    Operand::Const(IrConst::I64(0)),
                ],
            },
            vec128_call(5, 2),
            alloca(6, 16),
            cast(7, 5, IrType::I128, IrType::I64),
            store(7, 6),
            bin(
                IrBinOp::LShr,
                8,
                5,
                Operand::Const(IrConst::I64(64)),
                IrType::I128,
            ),
            cast(9, 8, IrType::I128, IrType::I64),
            gep(10, 6, 8),
            store(9, 10),
            vecload(11, 6, 0),
        ];
        let mut f = func_with(insts);
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(11))));
        assert_eq!(run(&mut f), 1, "the carrier collapse itself still fires");
        assert!(
            f.blocks[0].instructions.iter().any(|i| matches!(
                i,
                Instruction::Intrinsic {
                    op: crate::ir::intrinsics::IntrinsicOp::Setzero128,
                    ..
                }
            )),
            "a zero fill whose value is consumed must survive: {:?}",
            f.blocks[0].instructions
        );
    }

    fn scalar_load(dest: u32, ptr: u32, ty: IrType) -> Instruction {
        Instruction::Load {
            dest: Value(dest),
            ptr: Value(ptr),
            ty,
            seg_override: AddressSpace::Default,
            volatile: false,
        }
    }

    #[test]
    fn a_scalar_lane_0_load_forwards_as_an_extract() {
        // `VecStore X -> [w]` then `Load F32 [w]`: lane 0 of X, extracted
        // directly — the `_mm_cvtss_f32(f(p))` shape that previously paid a
        // 16-byte store plus a 4-byte reload through the stack.
        let insts = vec![
            param_ref(2, 0),
            alloca(30, 16),
            vecload(4, 2, 0), // 16-byte producer for the payload
            vecstore_i64(4, 30, 0),
            scalar_load(6, 30, IrType::F32),
        ];
        let mut f = func_with(insts);
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(6))));
        assert!(run(&mut f) >= 1, "the lane forward must fire");
        let extract = f.blocks[0].instructions.iter().find_map(|i| match i {
            Instruction::Intrinsic {
                dest: Some(d),
                op: crate::ir::intrinsics::IntrinsicOp::VecExtractLaneF32x4,
                args,
                ..
            } => Some((d, args)),
            _ => None,
        });
        let Some((d, args)) = extract else {
            panic!("expected a lane extract: {:?}", f.blocks[0].instructions);
        };
        assert_eq!(d.0, 6, "the extract takes the load's SSA id");
        assert!(
            matches!(
                args.as_slice(),
                [Operand::Value(Value(4)), Operand::Const(IrConst::I32(0))]
            ),
            "lane 0 of the stored payload: {args:?}"
        );
        assert!(
            !f.blocks[0]
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Load { .. })),
            "the scalar load must be gone"
        );
    }

    #[test]
    fn a_high_half_i64_load_forwards_as_lane_1() {
        // `Load I64 [w+8]` out of a 16-byte store at [w]: lane 1 — the
        // `((long long *)&v)[1]` shape (movhlps/pextrq instead of a stack
        // round trip).
        let insts = vec![
            param_ref(2, 0),
            alloca(30, 16),
            vecload(4, 2, 0),
            vecstore_i64(4, 30, 0),
            gep(31, 30, 8),
            scalar_load(6, 31, IrType::I64),
        ];
        let mut f = func_with(insts);
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(6))));
        assert!(run(&mut f) >= 1, "the lane forward must fire");
        assert!(
            f.blocks[0].instructions.iter().any(|i| matches!(
                i,
                Instruction::Intrinsic {
                    op: crate::ir::intrinsics::IntrinsicOp::VecExtractLaneI64x2,
                    args,
                    ..
                } if matches!(
                    args.as_slice(),
                    [Operand::Value(Value(4)), Operand::Const(IrConst::I32(1))]
                )
            )),
            "lane 1 extract expected: {:?}",
            f.blocks[0].instructions
        );
    }

    #[test]
    fn a_lane_load_with_an_intervening_call_declines() {
        // A call between the store and the load can rewrite the slot:
        // memory-motion barrier, fail closed.
        let insts = vec![
            param_ref(2, 0),
            alloca(30, 16),
            vecload(4, 2, 0),
            vecstore_i64(4, 30, 0),
            vec128_call(40, 2),
            scalar_load(6, 30, IrType::F32),
        ];
        let mut f = func_with(insts);
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(6))));
        run(&mut f);
        assert!(
            f.blocks[0]
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Load { .. })),
            "the load must survive a barrier: {:?}",
            f.blocks[0].instructions
        );
    }

    #[test]
    fn a_misaligned_lane_load_declines() {
        // `Load F64 [w+4]` straddles lanes: not lane-aligned, fail closed.
        let insts = vec![
            param_ref(2, 0),
            alloca(30, 16),
            vecload(4, 2, 0),
            vecstore_i64(4, 30, 0),
            gep(31, 30, 4),
            scalar_load(6, 31, IrType::F64),
        ];
        let mut f = func_with(insts);
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(6))));
        run(&mut f);
        assert!(
            f.blocks[0]
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Load { .. })),
            "a straddling load must survive: {:?}",
            f.blocks[0].instructions
        );
    }

    fn storedqu(src: u32, dst: u32) -> Instruction {
        Instruction::Intrinsic {
            dest: None,
            op: crate::ir::intrinsics::IntrinsicOp::Storedqu,
            dest_ptr: Some(Value(dst)),
            args: vec![Operand::Value(Value(src))],
        }
    }

    // ---- kill_overwritten_vec16_stores -----------------------------------

    #[test]
    fn an_overwritten_vec_store_dies() {
        // Two full-width stores to the same pointer+offset, pure compute
        // between: the first is dead (`_mm_storeu(p, a); _mm_storeu(p, b)`).
        let insts = vec![
            param_ref(2, 0),
            alloca(40, 16),
            vecload(4, 40, 0),
            vecload(5, 40, 0),
            vecstore_i64(4, 2, 0),
            vecstore_i64(5, 2, 0),
        ];
        let mut f = func_with(insts);
        assert!(run(&mut f) >= 1, "the dead store must be counted");
        let stores = f.blocks[0]
            .instructions
            .iter()
            .filter(|i| vec16_store_dest(i).is_some())
            .count();
        assert_eq!(stores, 1, "only the killer survives");
        assert!(
            f.blocks[0].instructions.iter().any(|i| matches!(
                i,
                Instruction::Intrinsic {
                    op: crate::ir::intrinsics::IntrinsicOp::VecStoreI64x2,
                    args,
                    ..
                } if matches!(args.first(), Some(Operand::Value(v)) if v.0 == 5)
            )),
            "the SECOND store survives: {:?}",
            f.blocks[0].instructions
        );
    }

    #[test]
    fn a_read_between_vec_stores_blocks_the_kill() {
        // A scalar load of the stored bytes observes the first store.
        let insts = vec![
            param_ref(2, 0),
            alloca(40, 16),
            vecload(4, 40, 0),
            vecload(5, 40, 0),
            vecstore_i64(4, 2, 0),
            // I16 is outside the lane-forwarder's type map, so the read
            // stays a real load and must block the kill.
            scalar_load(7, 2, IrType::I16),
            vecstore_i64(5, 2, 0),
        ];
        let mut f = func_with(insts);
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(7))));
        run(&mut f);
        let stores = f.blocks[0]
            .instructions
            .iter()
            .filter(|i| vec16_store_dest(i).is_some())
            .count();
        assert_eq!(stores, 2, "both stores survive a read between them");
    }

    #[test]
    fn a_call_between_vec_stores_blocks_the_kill() {
        let insts = vec![
            param_ref(2, 0),
            alloca(30, 16),
            vecload(4, 2, 0),
            vecstore_i64(4, 2, 0), // store through the PARAM pointer
            vec128_call(40, 2),    // callee may read [param]
            vecload(5, 2, 0),
            vecstore_i64(5, 2, 0),
        ];
        let mut f = func_with(insts);
        run(&mut f);
        let stores = f.blocks[0]
            .instructions
            .iter()
            .filter(|i| vec16_store_dest(i).is_some())
            .count();
        assert_eq!(stores, 2, "a call is an opaque reader");
    }

    #[test]
    fn different_offsets_do_not_kill() {
        // [w+0] and [w+16] are disjoint: neither store is dead.
        let insts = vec![
            param_ref(2, 0),
            alloca(40, 16),
            vecload(4, 40, 0),
            vecload(5, 40, 0),
            vecstore_i64(4, 2, 0),
            vecstore_i64(5, 2, 16),
        ];
        let mut f = func_with(insts);
        run(&mut f);
        let stores = f.blocks[0]
            .instructions
            .iter()
            .filter(|i| vec16_store_dest(i).is_some())
            .count();
        assert_eq!(stores, 2, "disjoint offsets both survive");
    }

    #[test]
    fn a_storedqu_killer_with_a_clean_staging_slot_kills() {
        // The ds1 shape: `Storedqu [p] <- (w1); VecStore [w2]; Storedqu
        // [p] <- (w2)`.  The killer reads w2 — a non-escaping staging
        // alloca distinct from p — so the first copy to [p] is dead.
        let insts = vec![
            param_ref(2, 0),
            alloca(30, 16),
            alloca(31, 16),
            alloca(40, 16),
            vecload(4, 40, 0),
            vecstore_i64(4, 30, 0),
            storedqu(30, 2),
            vecload(5, 40, 0),
            vecstore_i64(5, 31, 0),
            storedqu(31, 2),
        ];
        let mut f = func_with(insts);
        assert!(run(&mut f) >= 1, "the first slot-to-dest copy is dead");
        let dqus = f.blocks[0]
            .instructions
            .iter()
            .filter(|i| {
                matches!(
                    i,
                    Instruction::Intrinsic {
                        op: crate::ir::intrinsics::IntrinsicOp::Storedqu,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(dqus, 1, "only the final copy survives");
    }

    #[test]
    fn a_storedqu_killer_reading_an_escaping_slot_declines() {
        // The killer's source slot address escapes through a call: its
        // 16-byte read might alias the dead region — fail closed.
        let insts = vec![
            param_ref(2, 0),
            alloca(30, 16),
            alloca(31, 16),
            alloca(41, 16),
            vecload(4, 41, 0),
            vecstore_i64(4, 30, 0),
            storedqu(30, 2),
            vec128_call(40, 31), // 31 escapes (and is an opaque reader too)
            vecload(5, 41, 0),
            vecstore_i64(5, 31, 0),
            storedqu(31, 2),
        ];
        let mut f = func_with(insts);
        run(&mut f);
        let dqus = f.blocks[0]
            .instructions
            .iter()
            .filter(|i| {
                matches!(
                    i,
                    Instruction::Intrinsic {
                        op: crate::ir::intrinsics::IntrinsicOp::Storedqu,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(dqus, 2, "an escaping source blocks the kill");
    }

    /// A function with one 16-byte `[Sse, SseUp]` vector parameter whose
    /// alloca is `Value(0)` — the `((long long *)&a)[1]` test bed.
    fn vec_param_func(insts: Vec<Instruction>) -> IrFunction {
        use crate::common::types::EightbyteClass as E;
        let mut f = func_with(insts);
        f.params = vec![crate::ir::reexports::IrParam {
            ty: IrType::I128,
            noalias: false,
            struct_size: Some(16),
            struct_align: Some(16),
            param_align: None,
            struct_eightbyte_classes: vec![E::Sse, E::SseUp],
            is_f128_sse: false,
            fp_agg_class: None,
        }];
        f.param_alloca_values = vec![Value(0)];
        f
    }

    #[test]
    fn a_param_lane_read_becomes_a_preloadable_extract() {
        // `((long long *)&a)[1]`: GEP +8 and an I64 load collapse to one
        // entry-prefix VecLoad plus a lane-1 extract; the GEP dies.
        let insts = vec![alloca(0, 16), gep(2, 0, 8), load(3, 2)];
        let mut f = vec_param_func(insts);
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(3))));
        assert!(run(&mut f) >= 1, "the param lane forward must fire");
        let insts = &f.blocks[0].instructions;
        assert!(
            matches!(&insts[0], Instruction::Alloca { dest, .. } if dest.0 == 0),
            "alloca first: {insts:?}"
        );
        let Instruction::Intrinsic {
            dest: Some(vl),
            op: crate::ir::intrinsics::IntrinsicOp::VecLoadI32x4,
            args,
            ..
        } = &insts[1]
        else {
            panic!("entry-prefix VecLoad expected: {insts:?}");
        };
        assert!(
            matches!(
                args.as_slice(),
                [Operand::Value(Value(0)), Operand::Const(IrConst::I64(0))]
            ),
            "full-width load of the param slot: {args:?}"
        );
        assert!(
            matches!(
                &insts[2],
                Instruction::Intrinsic {
                    dest: Some(d),
                    op: crate::ir::intrinsics::IntrinsicOp::VecExtractLaneI64x2,
                    args,
                    ..
                } if d.0 == 3 && matches!(
                    args.as_slice(),
                    [Operand::Value(x), Operand::Const(IrConst::I32(1))] if x.0 == vl.0
                )
            ),
            "lane-1 extract with the load's id: {insts:?}"
        );
        assert!(
            !insts.iter().any(|i| matches!(
                i,
                Instruction::Load { .. } | Instruction::GetElementPtr { .. }
            )),
            "the scalar load and the GEP must be gone: {insts:?}"
        );
    }

    #[test]
    fn both_param_lanes_share_one_vec_load() {
        // `p[0] + p[1]`: two lane reads, one VecLoad, two extracts.
        let insts = vec![
            alloca(0, 16),
            load(3, 0),
            gep(4, 0, 8),
            load(5, 4),
            bin(IrBinOp::Add, 6, 3, Operand::Value(Value(5)), IrType::I64),
        ];
        let mut f = vec_param_func(insts);
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(6))));
        assert_eq!(run(&mut f), 2, "both lane reads forward");
        let loads = f.blocks[0]
            .instructions
            .iter()
            .filter(|i| {
                matches!(
                    i,
                    Instruction::Intrinsic {
                        op: crate::ir::intrinsics::IntrinsicOp::VecLoadI32x4,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(loads, 1, "one shared VecLoad");
        let extracts = f.blocks[0]
            .instructions
            .iter()
            .filter(|i| {
                matches!(
                    i,
                    Instruction::Intrinsic {
                        op: crate::ir::intrinsics::IntrinsicOp::VecExtractLaneI64x2,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(extracts, 2, "one extract per lane read");
    }

    #[test]
    fn a_written_param_slot_declines_the_lane_forward() {
        // A store through the alias means the slot bytes diverge from the
        // incoming register: fail closed.
        let insts = vec![alloca(0, 16), store(9, 0), gep(2, 0, 8), load(3, 2)];
        let mut f = vec_param_func(insts);
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(3))));
        run(&mut f);
        assert!(
            f.blocks[0]
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Load { .. })),
            "a written slot must keep its loads: {:?}",
            f.blocks[0].instructions
        );
    }

    #[test]
    fn an_escaping_param_slot_declines_the_lane_forward() {
        // The slot address flows into a call: anybody may rewrite it.
        let insts = vec![
            alloca(0, 16),
            Instruction::Call {
                func: "sink".to_string(),
                info: crate::ir::reexports::CallInfo {
                    dest: None,
                    args: vec![Operand::Value(Value(0))],
                    arg_types: vec![IrType::Ptr],
                    num_fixed_args: 1,
                    return_type: IrType::Void,
                    ..Default::default()
                },
            },
            gep(2, 0, 8),
            load(3, 2),
        ];
        let mut f = vec_param_func(insts);
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(3))));
        run(&mut f);
        assert!(
            f.blocks[0]
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Load { .. })),
            "an escaping slot must keep its loads: {:?}",
            f.blocks[0].instructions
        );
    }

    #[test]
    fn an_integer_class_param_declines_the_lane_forward() {
        // A 16-byte {long, long} struct arrives in GP registers — no XMM
        // home exists for an extract to read.
        use crate::common::types::EightbyteClass as E;
        let insts = vec![alloca(0, 16), gep(2, 0, 8), load(3, 2)];
        let mut f = vec_param_func(insts);
        f.params[0].struct_eightbyte_classes = vec![E::Integer, E::Integer];
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(3))));
        run(&mut f);
        assert!(
            f.blocks[0]
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Load { .. })),
            "an INTEGER-class parameter must keep its loads: {:?}",
            f.blocks[0].instructions
        );
    }

    #[test]
    fn a_misaligned_param_lane_read_declines() {
        // `Load I64 [slot+4]` straddles lanes: not extractable.
        let insts = vec![alloca(0, 16), gep(2, 0, 4), load(3, 2)];
        let mut f = vec_param_func(insts);
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(3))));
        run(&mut f);
        assert!(
            f.blocks[0]
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Load { .. })),
            "a straddling read must keep its load: {:?}",
            f.blocks[0].instructions
        );
    }

    #[test]
    fn the_param_lane_forward_is_fenced_off_without_value_extract_support() {
        let insts = vec![alloca(0, 16), gep(2, 0, 8), load(3, 2)];
        let mut f = vec_param_func(insts);
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(3))));
        run_with_symbol_facts(&mut f, &ModuleSymbolFacts::default(), false);
        assert!(
            f.blocks[0]
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Load { .. })),
            "no extract may be minted without backend support: {:?}",
            f.blocks[0].instructions
        );
    }

    #[test]
    fn second_return_sets_sink_to_the_terminator() {
        // The SysV `[Sse, Sse]` provider shape: a staging slot is stored,
        // the high eightbyte is extracted and pinned into %xmm1
        // (`SetReturnF64Second`), and the LOW eightbyte's load sits after
        // the pin.  The lane forward turns that load into an extract whose
        // emitter stages through %xmm1 — which destroyed the pinned high
        // half (caught by check_sysv_aggregate_abi on `struct{v2f;v2i}`).
        // After the pass, every instruction between the set and the
        // `Return` must be gone: the set is the LAST instruction.
        let insts = vec![
            param_ref(2, 0),
            alloca(30, 16),
            vecload(4, 2, 0),
            vecstore_i64(4, 30, 0),
            gep(31, 30, 8),
            Instruction::Load {
                dest: Value(10),
                ptr: Value(31),
                ty: IrType::F64,
                seg_override: AddressSpace::Default,
                volatile: false,
            },
            Instruction::SetReturnF64Second {
                src: Operand::Value(Value(10)),
            },
            Instruction::Load {
                dest: Value(11),
                ptr: Value(30),
                ty: IrType::F64,
                seg_override: AddressSpace::Default,
                volatile: false,
            },
        ];
        let mut f = func_with(insts);
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(11))));
        assert!(run(&mut f) >= 1, "the lane forwards must fire");
        let insts = &f.blocks[0].instructions;
        assert!(
            matches!(insts.last(), Some(Instruction::SetReturnF64Second { .. })),
            "the second-return set must be the last instruction: {insts:?}"
        );
        assert!(
            !insts.iter().any(|i| matches!(i, Instruction::Load { .. })),
            "both lane loads forward to extracts: {insts:?}"
        );
    }

    #[test]
    fn a_second_return_set_does_not_cross_a_call() {
        // A call between the set and the return would clobber %xmm1
        // regardless of placement — the sink must refuse to cross it and
        // keep the original position (fail closed).
        let insts = vec![
            param_ref(2, 0),
            Instruction::SetReturnF64Second {
                src: Operand::Value(Value(2)),
            },
            Instruction::Call {
                func: "ext".to_string(),
                info: crate::ir::reexports::CallInfo {
                    dest: None,
                    args: Vec::new(),
                    arg_types: Vec::new(),
                    num_fixed_args: 0,
                    return_type: IrType::Void,
                    ..Default::default()
                },
            },
        ];
        let mut f = func_with(insts);
        f.blocks[0].terminator = Terminator::Return(None);
        run(&mut f);
        assert!(
            matches!(
                f.blocks[0].instructions.get(1),
                Some(Instruction::SetReturnF64Second { .. })
            ),
            "the set must not move past a call: {:?}",
            f.blocks[0].instructions
        );
    }

    #[test]
    fn the_lane_forward_is_fenced_off_without_value_extract_support() {
        // i686 implements only the pointer form of `VecExtractLane*`
        // (`reject_value_form` ICEs on a value dest): with the capability
        // flag off the load must survive untouched.
        let insts = vec![
            param_ref(2, 0),
            alloca(30, 16),
            vecload(4, 2, 0),
            vecstore_i64(4, 30, 0),
            scalar_load(6, 30, IrType::F32),
        ];
        let mut f = func_with(insts);
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(6))));
        run_with_symbol_facts(&mut f, &ModuleSymbolFacts::default(), false);
        assert!(
            f.blocks[0]
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Load { .. })),
            "no lane extract may be minted without backend support: {:?}",
            f.blocks[0].instructions
        );
    }

    #[test]
    fn a_lane_load_from_a_scalar_payload_declines() {
        // The stored "payload" is a scalar Cast result, not a 16-byte
        // producer: the extract emitters would read 16 bytes of its home,
        // which nothing guarantees — fail closed.
        let insts = vec![
            param_ref(2, 0),
            alloca(30, 16),
            cast(4, 2, IrType::Ptr, IrType::I64),
            vecstore_i64(4, 30, 0),
            scalar_load(6, 30, IrType::I64),
        ];
        let mut f = func_with(insts);
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(6))));
        run(&mut f);
        assert!(
            f.blocks[0]
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Load { .. })),
            "a narrow payload must fail closed: {:?}",
            f.blocks[0].instructions
        );
    }

    #[test]
    fn a_carrier_reload_feeding_a_compute_op_collapses() {
        // The reload feeds `VecAddI32x4` (both operand positions): a
        // compute op from the proven allowlist, whose emitters read a
        // value's 16-byte slot — the same bytes through the same paths the
        // reload would have taken.  The collapse substitutes the carrier
        // and retires the whole staging dance (`return _mm_add_epi32(v,
        // v)` where `v = f(p)`: measured 13 instructions and a 152-byte
        // frame down to 6 instructions).
        let mut f = carrier_split(&mut Vec::new());
        f.blocks[0].instructions.push(Instruction::Intrinsic {
            dest: Some(Value(12)),
            op: crate::ir::intrinsics::IntrinsicOp::VecAddI32x4,
            dest_ptr: None,
            args: vec![Operand::Value(Value(11)), Operand::Value(Value(11))],
        });
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(12))));
        assert!(run(&mut f) >= 1, "a compute-op use collapses");
        let add = f.blocks[0]
            .instructions
            .iter()
            .find(|i| {
                matches!(
                    i,
                    Instruction::Intrinsic {
                        op: crate::ir::intrinsics::IntrinsicOp::VecAddI32x4,
                        ..
                    }
                )
            })
            .expect("the add survives");
        let Instruction::Intrinsic { args, .. } = add else {
            unreachable!()
        };
        assert!(
            args.iter().all(|a| matches!(a, Operand::Value(Value(5)))),
            "both operands must read the carrier directly: {args:?}"
        );
        assert!(
            !f.blocks[0].instructions.iter().any(|i| matches!(
                i,
                Instruction::Intrinsic {
                    op: crate::ir::intrinsics::IntrinsicOp::VecLoadI64x2,
                    ..
                }
            )),
            "the staging reload must be retired"
        );
    }

    #[test]
    fn a_carrier_reload_with_a_scalar_store_use_declines() {
        // The reload's value escapes through a scalar I64-typed `Store`:
        // that consumer routes an I128 value through the GP-register
        // splitter, which the substitution must never feed.
        let mut f = carrier_split(&mut Vec::new());
        f.blocks[0].instructions.push(alloca(20, 16));
        f.blocks[0].instructions.push(Instruction::Store {
            val: Operand::Value(Value(11)),
            ptr: Value(20),
            ty: IrType::I64,
            seg_override: AddressSpace::Default,
            volatile: false,
        });
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(11))));
        assert_only_the_staging_halves_merge(&mut f);
        assert!(
            matches!(
                f.blocks[0].terminator,
                Terminator::Return(Some(Operand::Value(Value(11))))
            ),
            "a scalar store use fails closed: the reload is not the carrier"
        );
    }

    #[test]
    fn a_carrier_reload_used_as_a_store_pointer_declines() {
        // The reload appears in a vector store's POINTER positions (a
        // nonsense shape, but exactly what the positional gate exists
        // for): consuming it as an address reinterprets vector data as a
        // pointer.
        let mut f = carrier_split(&mut Vec::new());
        f.blocks[0].instructions.push(Instruction::Intrinsic {
            dest: None,
            op: crate::ir::intrinsics::IntrinsicOp::VecStoreI64x2,
            dest_ptr: Some(Value(11)),
            args: vec![
                Operand::Value(Value(11)),
                Operand::Value(Value(11)),
                Operand::Const(IrConst::I64(0)),
            ],
        });
        f.blocks[0].terminator = Terminator::Return(None);
        assert_only_the_staging_halves_merge(&mut f);
        assert!(
            f.blocks[0].instructions.iter().any(|i| matches!(
                i,
                Instruction::Intrinsic {
                    dest_ptr: Some(Value(11)),
                    ..
                }
            )),
            "a pointer-position use fails closed: it still reads the reload"
        );
    }

    #[test]
    fn a_carrier_reload_feeding_a_load_pointer_declines() {
        // The reload is the POINTER argument of a whole-vector load — not
        // a compute op, so the allowlist refuses it even though the
        // instruction is an intrinsic.
        let mut f = carrier_split(&mut Vec::new());
        f.blocks[0].instructions.push(Instruction::Intrinsic {
            dest: Some(Value(21)),
            op: crate::ir::intrinsics::IntrinsicOp::VecLoadI32x4,
            dest_ptr: None,
            args: vec![Operand::Value(Value(11)), Operand::Const(IrConst::I64(0))],
        });
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(21))));
        assert_only_the_staging_halves_merge(&mut f);
        assert!(
            f.blocks[0].instructions.iter().any(|i| matches!(
                i,
                Instruction::Intrinsic {
                    dest: Some(Value(21)),
                    args,
                    ..
                } if args[0] == Operand::Value(Value(11))
            )),
            "a load-pointer use fails closed: it still reads the reload"
        );
    }

    #[test]
    fn a_carrier_reload_in_a_non_return_terminator_declines() {
        // The reload feeds a conditional branch: a non-return terminator
        // reads the value as a scalar condition.
        let mut f = carrier_split(&mut Vec::new());
        let exit = f.blocks[0].label;
        f.blocks[0].terminator = Terminator::CondBranch {
            cond: Operand::Value(Value(11)),
            true_label: exit,
            false_label: exit,
        };
        assert_only_the_staging_halves_merge(&mut f);
        assert!(
            matches!(
                f.blocks[0].terminator,
                Terminator::CondBranch {
                    cond: Operand::Value(Value(11)),
                    ..
                }
            ),
            "a branch-condition use fails closed: it still reads the reload"
        );
    }

    #[test]
    fn an_escaping_staging_home_keeps_its_bytes() {
        // The home's address is returned alongside: its sixteen bytes are
        // still written even though the reload itself collapses -- by the
        // one vector store the two half stores merge into.
        let mut f = carrier_split(&mut Vec::new());
        f.blocks[0].instructions.push(store_ptr(6, 2));
        assert_eq!(
            run(&mut f),
            2,
            "the reload collapses, and the two half stores merge"
        );
        assert!(
            matches!(
                f.blocks[0].terminator,
                Terminator::Return(Some(Operand::Value(Value(5))))
            ),
            "the reload itself still collapses"
        );
        assert_eq!(
            vector_stores(&f),
            [(
                Operand::Value(Value(5)),
                Operand::Value(Value(6)),
                Operand::Const(IrConst::I64(0))
            )],
            "an escaped home's bytes must survive"
        );
    }
}
