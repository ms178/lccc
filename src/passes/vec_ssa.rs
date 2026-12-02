//! Whole-vector SSA promotion (`vecssa`).
//!
//! GNU/ext vector values have no IR type: the lowering keeps every vector
//! object in a stack alloca and, for the SIMD-shaped widths (16/32 bytes,
//! `src/ir/lowering/vector_simd.rs`), reads and writes it exclusively through
//! the full-width `VecLoad*` / `VecStore*` intrinsic pair of one register
//! family.  Such an alloca is a scalar variable in disguise — only the
//! "scalar" is an XMM/YMM register image — and this pass is mem2reg for it:
//!
//! ```text
//!   %t = alloca 32, align 32
//!   VecStoreF32x8 %t <- %sum          ==>   (phi/copy web of %sum)
//!   %r = VecLoadF32x8 %t                    uses of %r read %sum directly
//! ```
//!
//! Eligibility is fail-closed.  An alloca is promoted only when EVERY
//! mention of it in the function is a full-width, zero-offset load or store
//! of full-register families whose width equals the alloca size. These loads
//! and stores copy register images: changing the lane interpretation is a
//! bitcast, not a numeric conversion (Intel SDM Vol. 1 §4.6.2). Any other use — a GEP
//! (lane access), a `Memcpy`, a scalar `Load`/`Store`, a call that receives
//! the ADDRESS, a terminator operand, a different byte width — keeps the object
//! in memory.
//!
//! On x86-64 two more mentions read the object BY VALUE and are rewritten to
//! the SSA value that reaches them: a register operand of an intrinsic
//! (`classify_register_operand`) and a by-value argument of a call that
//! travels in one vector register (`classify_call_argument`).  The second is
//! what lets a vector that only ever goes to a call leave memory: the
//! lowering spells `g(a + b, b)` as "store the sum, pass its address", the
//! backend used to load the argument register back through that address,
//! and the alloca in between pinned a frame, a store and a reload under
//! every vector call.  Which arguments are such register arguments is not
//! decided here: the pass asks the classification the call emission runs
//! (`call_abi::x86_64_vector_register_args`), so a vector that overflows to
//! the stack, an unnamed `__m256` of a variadic call, the hidden buffer of a
//! `%ymm0` result and a Win64 by-reference vector all keep their address.
//!
//! Parameter allocas take part too: their initial contents are
//! written by the backend prologue capture (no IR producer), so a read not
//! dominated by a store is seeded with ONE entry-prefix `VecLoad` of the
//! alloca — the shape `hoist_param_loads` produces for read-only parameters,
//! which the x86 prologue turns into a register move
//! (`x86_vector_param_loads`) — and the alloca itself stays as the capture's
//! target.  `v32f acc` parameters updated in a loop therefore become
//! register-resident accumulators exactly like locals.
//!
//! Phis are placed with the usual iterated-dominance-frontier construction.
//! A read reachable without any store (C-level use of an indeterminate
//! value) receives the family's `VecZero*` so the phi web stays total.  The
//! phi carries the lane IrType purely as a placeholder: after
//! `eliminate_phis` the value travels through `Copy` instructions and the
//! register allocator classifies it through the vector copy web
//! (`collect_vector_values`), exactly like the loop-carried accumulators the
//! loop vectorizer already produces.
//!
//! Runs late (after inlining and the optimisation loop, before the vector
//! temp promotion cleanups) so every vector chain is seen whole and no
//! scalar-typed pass ever meets a placeholder-typed phi.

use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::types::IrType;
use crate::ir::analysis;
use crate::ir::instruction::{replace_values_in_inst_map, replace_values_in_terminator_map};
use crate::ir::intrinsics::IntrinsicOp;
use crate::ir::reexports::{BasicBlock, Instruction, IrFunction, IrModule, Operand, Value};
use crate::passes::slp_vectorizer::family_for;
use crate::passes::vector_temp_promotion::{
    register_operand_arg_width, register_result_form_is_self_contained,
};

/// One register family admitted by the pass: the load/store endpoints, the
/// zero producer and the byte width of the register image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Family {
    load: IntrinsicOp,
    store: IntrinsicOp,
    zero: IntrinsicOp,
    lane_ty: IrType,
    bytes: usize,
}

/// Family lookup keyed by the load AND the store opcode.
/// On SSE1-only x86-64 (`-mno-sse2 -msse`, `sse2_allowed == false`), only the
/// 4x`f32` family is legal; integer and `f64` 128-bit vector operations require
/// SSE2 (`movdqu`/`movupd` are illegal under `-mno-sse2`).
fn family_table_for(sse2_allowed: bool) -> FxHashMap<IntrinsicOp, Family> {
    let mut table = FxHashMap::default();
    let lane_types = [
        IrType::I8,
        IrType::U8,
        IrType::I16,
        IrType::U16,
        IrType::I32,
        IrType::U32,
        IrType::I64,
        IrType::U64,
        IrType::F32,
        IrType::F64,
    ];
    for lane_ty in lane_types {
        if !sse2_allowed && lane_ty != IrType::F32 {
            continue;
        }
        let lane_size = lane_ty.size();
        for bytes in [16usize, 32] {
            if !sse2_allowed && bytes > 16 {
                continue;
            }
            let lanes = bytes / lane_size;
            let Some(fam) = family_for(lane_ty, lanes) else {
                continue;
            };
            // Half-wide pair endpoints are 8-byte memory accesses; the
            // family table excludes them by requiring the register width to
            // equal the alloca width, which is what `bytes` encodes here.
            if fam.size as usize * lanes != bytes {
                continue;
            }
            let entry = Family {
                load: fam.load,
                store: fam.store,
                zero: fam.zero,
                lane_ty,
                bytes,
            };
            table.entry(fam.load).or_insert(entry);
            table.entry(fam.store).or_insert(entry);
        }
    }
    table
}

#[cfg(test)]
fn family_table() -> FxHashMap<IntrinsicOp, Family> {
    family_table_for(true)
}

fn const_is_zero(op: &Operand) -> bool {
    matches!(op, Operand::Const(c) if c.to_i64() == Some(0))
}

/// Shape of one instruction with respect to candidate alloca `a`.
enum Access {
    /// `dest = VecLoad(a, 0)`.
    Load { dest: Value, op: IntrinsicOp },
    /// `VecStore(a) <- val`.
    Store { val: Value, op: IntrinsicOp },
    /// `a` is read as a REGISTER operand at each listed position, paired
    /// with that position's byte width: an operand of an intrinsic
    /// (`value_consumer_arg_width`), or a by-value argument of a call that
    /// travels in one vector register (`classify_call_argument`).
    /// The operand carries the object's value at this point of the program,
    /// so the rewrite substitutes the reaching SSA value; nothing is deleted.
    ArgRead { positions: Vec<(usize, usize)> },
    /// `dest_ptr = a` on a producer whose register result is `value`: the
    /// instruction now defines the object instead of storing into it. The
    /// `dest_ptr` is dropped. Memory loads (`Loadu256`/`Load256`) are not
    /// definitions: see `classify_register_operand`.
    Def { value: Value, width: usize },
    /// Both a register-operand read of `a` (at `positions`) AND a whole-object
    /// definition of `a` (`dest_ptr = a`, producing `value`), e.g. an in-place
    /// accumulator update `acc = _mm256_add_epi32(acc, x)`. The rename walk
    /// rewrites `args` to the reaching SSA value BEFORE pushing `value`, and
    /// clears `dest_ptr`.
    ReadAndDef {
        positions: Vec<(usize, usize)>,
        value: Value,
        width: usize,
    },
    /// Whole-object `Memcpy { dest, src: a, size }`: reads `a`'s full image.
    /// If `dest` is also promoted, the copy becomes pure SSA propagation and
    /// the `Memcpy` is deleted; if `dest` stays in memory, the `Memcpy` is
    /// rewritten to the family `VecStore*` from `a`'s reaching SSA value.
    CopyRead { dest: u32, bytes: usize },
    /// Whole-object `Memcpy { dest: a, src, size }`: defines `a` from `src`.
    /// Admitted only when `src` is also promoted (enforced by fixpoint).
    CopyWrite { src: u32, bytes: usize },
}

/// Family-form access: `VecLoad(a, 0)` or `VecStore(a) <- val` of `fam`.
fn classify_family(
    dest: &Option<Value>,
    op: IntrinsicOp,
    dest_ptr: &Option<Value>,
    args: &[Operand],
    a: u32,
    fam: &Family,
) -> Option<Access> {
    if op == fam.load {
        if dest_ptr.is_some() || args.len() != 2 {
            return None;
        }
        if !matches!(args[0], Operand::Value(p) if p.0 == a) || !const_is_zero(&args[1]) {
            return None;
        }
        return Some(Access::Load { dest: (*dest)?, op });
    }
    if op == fam.store {
        if dest.is_some() || args.len() != 3 || *dest_ptr != Some(Value(a)) {
            return None;
        }
        let Operand::Value(val) = args[0] else {
            return None;
        };
        if val.0 == a
            || !matches!(args[1], Operand::Value(p) if p.0 == a)
            || !const_is_zero(&args[2])
        {
            return None;
        }
        return Some(Access::Store { val, op });
    }
    None
}

/// Register-operand access of `a` by an intrinsic that is not a family
/// endpoint: a `dest_ptr = a` definition, or a register-operand read.
///
/// Only called on x86-64 (the caller gates it): the register forms are the
/// ones the x86-64 emitters take, and i686 keeps address-form operands.
fn classify_register_operand(
    dest: &Option<Value>,
    op: IntrinsicOp,
    dest_ptr: &Option<Value>,
    args: &[Operand],
    a: u32,
) -> Option<Access> {
    if *dest_ptr == Some(Value(a)) {
        // A memory load into the object (`Loadu256`/`Load256`) is not a
        // definition the pass may take over. Its result has no register-home
        // form here, and rewriting it into the family load leaves the
        // following copy into a local unmatched by `veccopychain` (which
        // needs the load to write its home directly), so the compare reads
        // the local from memory. The 485-case AVX-512VL matrix grew from 5136
        // to 7440 runtime bytes; the object stays in memory instead.
        if matches!(op, IntrinsicOp::Loadu256 | IntrinsicOp::Load256) {
            return None;
        }
        let value = (*dest)?;
        if !register_result_form_is_self_contained(op) {
            return None;
        }
        let width = op.vector_result_width()? as usize;
        let mut positions: Vec<(usize, usize)> = Vec::new();
        for (idx, arg) in args.iter().enumerate() {
            if matches!(arg, Operand::Value(v) if v.0 == a) {
                positions.push((idx, register_operand_arg_width(op, idx)?));
            }
        }
        if positions.is_empty() {
            return Some(Access::Def { value, width });
        }
        return Some(Access::ReadAndDef {
            positions,
            value,
            width,
        });
    }
    // A register-operand read. `dest_ptr` may name a different memory
    // destination; that write is independent of the operand read.
    let mut positions: Vec<(usize, usize)> = Vec::new();
    for (idx, arg) in args.iter().enumerate() {
        if matches!(arg, Operand::Value(v) if v.0 == a) {
            positions.push((idx, register_operand_arg_width(op, idx)?));
        }
    }
    if positions.is_empty() {
        return None;
    }
    Some(Access::ArgRead { positions })
}

/// A by-value use of `a` as a call argument that the x86-64 call sequence
/// stages into ONE vector register (`CallArgClass::StructXmmReg`).
///
/// The lowering hands a vector to a call as the ADDRESS of a stack copy,
/// because the IR has no vector type to put in the argument list.  The
/// backend then loads the register from that address, so every vector that
/// reaches a call is stored first and its object can never leave memory:
/// `g(a + b, b)` costs a store, a reload and a frame where GCC emits
/// `addps %xmm1, %xmm0; jmp g`.  The x86-64 backend reads such an argument
/// the way it reads an intrinsic's vector operand -- an address or a
/// register value (`sse_load_arg` / `avx_load_arg_to`) -- so the read is a
/// register-operand read like any other and the reaching SSA value takes
/// the alloca's place.
///
/// The positions come from the emission's own classification
/// (`call_abi::x86_64_vector_register_args`), which is what makes the
/// refusals exact rather than approximate: a ninth vector is copied to the
/// outgoing stack area from its ADDRESS, an unnamed `__m256` of a variadic
/// call is demoted to memory, the hidden `%ymm0` result buffer is WRITTEN
/// by the call, and Win64 passes vectors by reference.  A mention in any of
/// those positions (or as the callee of an indirect call) answers `None`
/// here or fails the mention count in `find_candidates`, and the object
/// stays in memory.
///
/// Only called on x86-64 (the caller gates it), like
/// `classify_register_operand`.
fn classify_call_argument(info: &crate::ir::reexports::CallInfo, a: u32) -> Option<Access> {
    let mut positions: Vec<(usize, usize)> = Vec::new();
    let mut register_args: Option<Vec<(usize, usize)>> = None;
    for (idx, arg) in info.args.iter().enumerate() {
        if !matches!(arg, Operand::Value(v) if v.0 == a) {
            continue;
        }
        let register_args = register_args
            .get_or_insert_with(|| crate::backend::call_abi::x86_64_vector_register_args(info));
        let &(_, bytes) = register_args.iter().find(|&&(i, _)| i == idx)?;
        positions.push((idx, bytes));
    }
    if positions.is_empty() {
        return None;
    }
    Some(Access::ArgRead { positions })
}

fn classify(
    inst: &Instruction,
    a: u32,
    table: &FxHashMap<IntrinsicOp, Family>,
    register_operands: bool,
) -> Option<Access> {
    match inst {
        Instruction::Intrinsic {
            dest,
            op,
            dest_ptr,
            args,
        } => {
            if let Some(fam) = table.get(op) {
                return classify_family(dest, *op, dest_ptr, args, a, fam);
            }
            if !register_operands {
                return None;
            }
            classify_register_operand(dest, *op, dest_ptr, args, a)
        }
        Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. }
            if register_operands =>
        {
            classify_call_argument(info, a)
        }
        Instruction::Memcpy { dest, src, size }
            if register_operands && matches!(*size, 16 | 32) && dest.0 != src.0 =>
        {
            if dest.0 == a {
                Some(Access::CopyWrite {
                    src: src.0,
                    bytes: *size,
                })
            } else if src.0 == a {
                Some(Access::CopyRead {
                    dest: dest.0,
                    bytes: *size,
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

struct Candidate {
    alloca: u32,
    family: Family,
    def_blocks: FxHashSet<usize>,
    /// A parameter alloca: the prologue capture is its (IR-invisible)
    /// initial store, so the seed for reads without a dominating store is
    /// ONE entry-prefix `VecLoad` of the alloca instead of the family zero,
    /// and the alloca itself stays (the capture's target).
    is_param: bool,
    /// Source allocas of `Memcpy { dest: self.alloca, src, size }` writes into
    /// this candidate. Every listed source must survive promotion so the copy
    /// can be bridged in SSA rather than leaving a dangling read.
    copy_sources: Vec<u32>,
}

fn uses_of(inst: &Instruction, a: u32) -> usize {
    let mut n = 0;
    inst.for_each_used_value(|v| {
        if v == a {
            n += 1;
        }
    });
    n
}

fn find_candidates(
    func: &IrFunction,
    table: &FxHashMap<IntrinsicOp, Family>,
    register_operands: bool,
) -> Vec<Candidate> {
    let params: FxHashSet<u32> = func.param_alloca_values.iter().map(|v| v.0).collect();
    let mut cands: FxHashMap<u32, Candidate> = FxHashMap::default();
    let mut order: Vec<u32> = Vec::new();
    // Every block, not only the entry: a per-iteration temporary (a register
    // result stored into a loop-body alloca) is the commonest vector object
    // of a vector loop, and its alloca dominates all of its own uses. The
    // rename walk and the phi placement are already CFG-general.
    for inst in func.blocks.iter().flat_map(|b| b.instructions.iter()) {
        if let Instruction::Alloca {
            dest,
            size,
            volatile: false,
            semantic_volatile: false,
            ..
        } = inst
        {
            if matches!(*size, 16 | 32) {
                cands.insert(
                    dest.0,
                    Candidate {
                        alloca: dest.0,
                        family: Family {
                            load: IntrinsicOp::VecZeroF32x4,
                            store: IntrinsicOp::VecZeroF32x4,
                            zero: IntrinsicOp::VecZeroF32x4,
                            lane_ty: IrType::Void,
                            bytes: 0,
                        },
                        def_blocks: FxHashSet::default(),
                        is_param: params.contains(&dest.0),
                        copy_sources: Vec::new(),
                    },
                );
                order.push(dest.0);
            }
        }
    }
    if cands.is_empty() {
        return Vec::new();
    }
    let mut rejected: FxHashSet<u32> = FxHashSet::default();
    // Allocas with a direct read (`Load`, `ArgRead`, `ReadAndDef`), allocas
    // that receive a register result (`Def`/`ReadAndDef`), and outgoing
    // `Memcpy` copy destinations (`a -> dest`) for live-read propagation.
    let mut direct_read_allocas: FxHashSet<u32> = FxHashSet::default();
    let mut copy_reads_of: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    let mut result_home_allocas: FxHashSet<u32> = FxHashSet::default();
    let mut sizes: FxHashMap<u32, usize> = FxHashMap::default();
    for inst in func.blocks.iter().flat_map(|b| b.instructions.iter()) {
        if let Instruction::Alloca { dest, size, .. } = inst {
            sizes.insert(dest.0, *size);
        }
    }
    for (bi, block) in func.blocks.iter().enumerate() {
        for inst in &block.instructions {
            let mut touched: Vec<u32> = Vec::new();
            inst.for_each_used_value(|v| {
                if cands.contains_key(&v) && !touched.contains(&v) {
                    touched.push(v);
                }
            });
            for a in touched {
                if rejected.contains(&a) {
                    continue;
                }
                let size_a = sizes.get(&a).copied().unwrap_or(0);
                let access = classify(inst, a, table, register_operands);
                match &access {
                    Some(Access::Load { .. }) | Some(Access::ArgRead { .. }) => {
                        direct_read_allocas.insert(a);
                    }
                    Some(Access::Def { .. }) => {
                        result_home_allocas.insert(a);
                    }
                    Some(Access::ReadAndDef { .. }) => {
                        direct_read_allocas.insert(a);
                        result_home_allocas.insert(a);
                    }
                    Some(Access::CopyRead { dest, .. }) => {
                        copy_reads_of.entry(a).or_default().push(*dest);
                    }
                    _ => {}
                }
                let ok = match access {
                    Some(Access::Load { op, .. }) | Some(Access::Store { op, .. }) => {
                        let fam = table[&op];
                        // `touched` was filtered through `cands`; an absent
                        // entry would be a bookkeeping fault, answered as a
                        // rejection rather than a panic.
                        let Some(cand) = cands.get_mut(&a) else {
                            rejected.insert(a);
                            continue;
                        };
                        // Mentions of `a` must be exactly the pointer slots
                        // of this access: 1 for a load, 2 for a store
                        // (`for_each_used_value` visits `dest_ptr` and the
                        // pointer argument copy).
                        let expected = if matches!(access, Some(Access::Store { .. })) {
                            2
                        } else {
                            1
                        };
                        let shape_ok = uses_of(inst, a) == expected
                            && fam.bytes == size_a
                            && (cand.family.bytes == 0 || cand.family.bytes == fam.bytes);
                        if shape_ok {
                            // Every admitted endpoint copies ALL bytes, without
                            // a numeric conversion or an alignment promise.
                            // FP/integer lane labels do not change the image;
                            // retain a concrete family only for seeds/phis.
                            cand.family = fam;
                            if matches!(access, Some(Access::Store { .. })) {
                                cand.def_blocks.insert(bi);
                            }
                        }
                        shape_ok
                    }
                    Some(Access::ArgRead { ref positions }) => {
                        // Every mention of `a` in this instruction is one of
                        // the register-operand positions, each reading the
                        // full image.
                        uses_of(inst, a) == positions.len()
                            && positions.iter().all(|&(_, w)| w == size_a)
                    }
                    Some(Access::Def { width, .. }) => {
                        let shape_ok = uses_of(inst, a) == 1 && width == size_a;
                        if shape_ok {
                            if let Some(cand) = cands.get_mut(&a) {
                                cand.def_blocks.insert(bi);
                            }
                        }
                        shape_ok
                    }
                    Some(Access::ReadAndDef {
                        ref positions,
                        width,
                        ..
                    }) => {
                        // `positions.len()` operand reads + 1 `dest_ptr` write.
                        let shape_ok = uses_of(inst, a) == positions.len() + 1
                            && width == size_a
                            && positions.iter().all(|&(_, w)| w == size_a);
                        if shape_ok {
                            if let Some(cand) = cands.get_mut(&a) {
                                cand.def_blocks.insert(bi);
                            }
                        }
                        shape_ok
                    }
                    Some(Access::CopyRead { bytes, .. }) => {
                        uses_of(inst, a) == 1 && bytes == size_a
                    }
                    Some(Access::CopyWrite { src, bytes }) => {
                        let shape_ok = uses_of(inst, a) == 1
                            && bytes == size_a
                            && sizes.get(&src) == Some(&size_a);
                        if shape_ok {
                            if let Some(cand) = cands.get_mut(&a) {
                                cand.def_blocks.insert(bi);
                                if !cand.copy_sources.contains(&src) {
                                    cand.copy_sources.push(src);
                                }
                            }
                        }
                        shape_ok
                    }
                    None => false,
                };
                if !ok {
                    rejected.insert(a);
                }
            }
        }
        block.terminator.for_each_used_value(|v| {
            if cands.contains_key(&v) {
                rejected.insert(v);
            }
        });
    }
    // Fixpoint closure over `CopyWrite` dependencies and live-read checks:
    //  1. A candidate with a `CopyWrite { src }` survives only if `src` also
    //     survives.
    //  2. A candidate with a register-result `Def` (`result_home_allocas`)
    //     must have at least one live read — either a direct read, a
    //     `CopyRead` into a non-promoted destination (becomes `VecStore*`), or
    //     a `CopyRead` into a promoted destination that itself has a live
    //     read — so dropping `dest_ptr` never orphans a zero-use value.
    let mut alive: FxHashSet<u32> = order
        .iter()
        .copied()
        .filter(|a| !rejected.contains(a))
        .filter(|a| {
            cands.get(a).is_some_and(|c| {
                c.family.bytes != 0
                    || ((c.is_param || !c.def_blocks.is_empty())
                        && sizes
                            .get(a)
                            .and_then(|&sz| image_family(table, sz))
                            .is_some())
            })
        })
        .collect();
    loop {
        let before = alive.len();
        let snapshot = alive.clone();
        alive.retain(|a| {
            cands
                .get(a)
                .is_some_and(|c| c.copy_sources.iter().all(|src| snapshot.contains(src)))
        });
        let mut live_read: FxHashSet<u32> = FxHashSet::default();
        for &a in &alive {
            if direct_read_allocas.contains(&a)
                || copy_reads_of
                    .get(&a)
                    .is_some_and(|ds| ds.iter().any(|d| !alive.contains(d)))
            {
                live_read.insert(a);
            }
        }
        loop {
            let lr_before = live_read.len();
            for &a in &alive {
                if !live_read.contains(&a)
                    && copy_reads_of
                        .get(&a)
                        .is_some_and(|ds| ds.iter().any(|d| live_read.contains(d)))
                {
                    live_read.insert(a);
                }
            }
            if live_read.len() == lr_before {
                break;
            }
        }
        alive.retain(|a| !(result_home_allocas.contains(a) && !live_read.contains(a)));
        if alive.len() == before {
            break;
        }
    }
    order
        .into_iter()
        .filter(|a| alive.contains(a))
        .filter_map(|a| cands.remove(&a))
        .filter_map(|mut c| {
            // A candidate with no endpoint family of its own (only register
            // reads and definitions) takes the family of its own width: its
            // phi/seed lane type is a placeholder, and the seed needs a zero
            // and a load of that width. A definition or a parameter seed is
            // needed; a candidate with neither is never written.
            if c.family.bytes == 0 {
                if !(c.is_param || !c.def_blocks.is_empty()) {
                    return None;
                }
                c.family = image_family(table, *sizes.get(&c.alloca)?)?;
            }
            Some(c)
        })
        .filter(|c| c.family.bytes != 0)
        .collect()
}

fn alloc_value(func: &mut IrFunction) -> Value {
    if func.next_value_id == 0 {
        func.next_value_id = func.max_value_id() + 1;
    }
    let v = Value(func.next_value_id);
    func.next_value_id += 1;
    v
}

/// Remove the instructions at `drop` from `block`, keeping `source_spans`
/// parallel when it is tracked.
fn retain_instructions(block: &mut BasicBlock, drop: &FxHashSet<usize>) {
    if drop.is_empty() {
        return;
    }
    let mut idx = 0usize;
    block.retain_insts(|_| {
        let keep = !drop.contains(&idx);
        idx += 1;
        keep
    });
}

/// Insert `inst` at `idx` of `block`, keeping `source_spans` parallel.
fn insert_instruction(block: &mut BasicBlock, idx: usize, inst: Instruction) {
    if !block.source_spans.is_empty() && !block.spans_parallel() {
        block.source_spans.clear();
        block.source_inline_ids.clear();
    }
    let span = block
        .source_spans
        .get(idx.saturating_sub(1))
        .or_else(|| block.source_spans.get(idx))
        .copied()
        .unwrap_or_else(crate::common::source::Span::dummy);
    block.insert_inst(idx, inst, span);
}

/// Index just past the leading `Alloca`/`ParamRef`/`Phi` prefix of the
/// entry block: zero seeds go there so the prologue-prefix invariants the
/// register allocator checks (`x86_param_caller_homes_safe`) stay intact.
fn entry_insert_point(block: &BasicBlock) -> usize {
    block
        .instructions
        .iter()
        .position(|i| {
            !matches!(
                i,
                Instruction::Alloca { .. } | Instruction::ParamRef { .. } | Instruction::Phi { .. }
            )
        })
        .unwrap_or(block.instructions.len())
}

/// Blocks reachable from the entry, and the candidates no unreachable block
/// touches.  Blocks unreachable from the entry have no dominator; a
/// candidate touched there is left in memory (the rename walk never visits
/// it, so its accesses would survive the deletion sweep half-rewritten).
fn drop_unreachable_candidates(
    func: &IrFunction,
    succs: &analysis::FlatAdj,
    cands: Vec<Candidate>,
) -> (FxHashSet<usize>, Vec<Candidate>) {
    let mut reachable: FxHashSet<usize> = FxHashSet::default();
    let mut stack = vec![0usize];
    while let Some(b) = stack.pop() {
        if reachable.insert(b) {
            for &s in succs.row(b) {
                stack.push(s as usize);
            }
        }
    }
    let cand_index: FxHashMap<u32, usize> = cands
        .iter()
        .enumerate()
        .map(|(i, c)| (c.alloca, i))
        .collect();
    let mut touched_unreachable: FxHashSet<usize> = FxHashSet::default();
    for (bi, block) in func.blocks.iter().enumerate() {
        if reachable.contains(&bi) {
            continue;
        }
        for inst in &block.instructions {
            inst.for_each_used_value(|v| {
                if let Some(&ci) = cand_index.get(&v) {
                    touched_unreachable.insert(ci);
                }
            });
        }
    }
    let mut cands: Vec<Candidate> = cands
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !touched_unreachable.contains(i))
        .map(|(_, c)| c)
        .collect();
    // Re-close `CopyWrite` dependencies in case a copy's source was dropped.
    loop {
        let surviving: FxHashSet<u32> = cands.iter().map(|c| c.alloca).collect();
        let before = cands.len();
        cands.retain(|c| c.copy_sources.iter().all(|src| surviving.contains(src)));
        if cands.len() == before {
            break;
        }
    }
    (reachable, cands)
}

/// Phi placement on the iterated dominance frontier of each candidate's
/// definition blocks: `phi_sites[block] = Vec<(cand_idx, phi_value)>`.
fn place_phis(
    func: &mut IrFunction,
    cands: &[Candidate],
    df: &[FxHashSet<usize>],
    reachable: &FxHashSet<usize>,
) -> Vec<Vec<(usize, Value)>> {
    let mut phi_sites: Vec<Vec<(usize, Value)>> = vec![Vec::new(); func.blocks.len()];
    for (ci, cand) in cands.iter().enumerate() {
        let mut has_phi: FxHashSet<usize> = FxHashSet::default();
        let mut work: Vec<usize> = cand.def_blocks.iter().copied().collect();
        let mut queued: FxHashSet<usize> = cand.def_blocks.clone();
        while let Some(b) = work.pop() {
            for &d in &df[b] {
                if !reachable.contains(&d) || !has_phi.insert(d) {
                    continue;
                }
                let v = alloc_value(func);
                phi_sites[d].push((ci, v));
                if queued.insert(d) {
                    work.push(d);
                }
            }
        }
    }
    phi_sites
}

/// Promote every eligible vector alloca of `func`. Returns the number of
/// allocas promoted.
/// The value a read of `cand` sees when no store dominates it: the family
/// zero (an indeterminate C object) or, for a parameter alloca, ONE
/// entry-prefix full-width load of the prologue-captured argument.  Created
/// once per candidate; the instruction is queued for the entry prefix.
fn seed_value(
    func: &mut IrFunction,
    cand: &Candidate,
    seed: &mut Option<Value>,
    seed_insts: &mut Vec<Instruction>,
) -> Value {
    if let Some(z) = *seed {
        return z;
    }
    let z = alloc_value(func);
    *seed = Some(z);
    seed_insts.push(if cand.is_param {
        Instruction::Intrinsic {
            dest: Some(z),
            op: cand.family.load,
            dest_ptr: None,
            args: vec![
                Operand::Value(Value(cand.alloca)),
                Operand::Const(crate::ir::reexports::IrConst::I64(0)),
            ],
        }
    } else {
        Instruction::Intrinsic {
            dest: Some(z),
            op: cand.family.zero,
            dest_ptr: None,
            args: Vec::new(),
        }
    });
    z
}

/// The SSA value a register-operand read or a load of candidate `ci` sees:
/// the top of its store stack, or the seed when no store dominates the read.
fn reaching_value(
    func: &mut IrFunction,
    cands: &[Candidate],
    stacks: &[Vec<Value>],
    zero_of: &mut [Option<Value>],
    zero_insts: &mut Vec<Instruction>,
    ci: usize,
) -> Value {
    match stacks[ci].last() {
        Some(&v) => v,
        None => seed_value(func, &cands[ci], &mut zero_of[ci], zero_insts),
    }
}

/// Follows the rename chain of a promoted load to the value that replaces it.
fn resolve(rename: &FxHashMap<u32, u32>, mut v: Value) -> Value {
    while let Some(&n) = rename.get(&v.0) {
        v = Value(n);
    }
    v
}

/// Results of the dominator-tree rename walk that the apply phase consumes.
struct RenameWalk {
    /// `rename[v]` is the value that replaces the promoted load destination `v`.
    rename: FxHashMap<u32, u32>,
    /// Zero seeds created lazily for candidates read before any store.
    zero_insts: Vec<Instruction>,
    /// `phi_incoming[phi]` lists the `(incoming value, predecessor label)` pairs.
    phi_incoming: FxHashMap<u32, Vec<(Value, crate::ir::reexports::BlockId)>>,
    /// Per block: the load/store instruction indices promoted away.
    delete: Vec<FxHashSet<usize>>,
    /// Register-operand reads: (block, instruction, alloca, reaching value).
    arg_edits: Vec<(usize, usize, u32, Value)>,
    /// Register-operand definitions: (block, instruction).
    def_edits: Vec<(usize, usize)>,
    /// `Memcpy { dest, src, size }` where `src` is promoted and `dest` stays
    /// in memory: rewrite to `VecStore*(reaching, dest, 0)`.
    copy_store_edits: Vec<(usize, usize, Value, Value, IntrinsicOp)>,
}

/// Walks the dominator tree, renaming every promoted load and store of `cands`
/// to the SSA value that reaches it, and records the phi operands and the
/// register-operand rewrites for `promote_function`'s apply phase.
#[allow(clippy::too_many_arguments)]
fn rename_walk(
    func: &mut IrFunction,
    table: &FxHashMap<IntrinsicOp, Family>,
    register_operands: bool,
    cands: &[Candidate],
    cand_index: &FxHashMap<u32, usize>,
    phi_sites: &[Vec<(usize, Value)>],
    succs: &analysis::FlatAdj,
    children: &[Vec<usize>],
    reachable: &FxHashSet<usize>,
) -> RenameWalk {
    let num_blocks = func.blocks.len();
    // ── Rename ─────────────────────────────────────────────────────────
    // rename[v] = value that replaces load dest `v`.
    let mut rename: FxHashMap<u32, u32> = FxHashMap::default();
    // Lazily created zero seeds per candidate.
    let mut zero_of: Vec<Option<Value>> = vec![None; cands.len()];
    let mut zero_insts: Vec<Instruction> = Vec::new();
    // phi_incoming[(block, phi_value)] = Vec<(value, pred_label)>
    let mut phi_incoming: FxHashMap<u32, Vec<(Value, crate::ir::reexports::BlockId)>> =
        FxHashMap::default();
    let mut delete: Vec<FxHashSet<usize>> = vec![FxHashSet::default(); num_blocks];
    let mut stacks: Vec<Vec<Value>> = vec![Vec::new(); cands.len()];
    // Register-operand rewrites recorded by the walk: (block, instruction,
    // alloca, reaching value) for reads, (block, instruction) for definitions.
    // Applied before any deletion so the indices stay valid.
    let mut arg_edits: Vec<(usize, usize, u32, Value)> = Vec::new();
    let mut def_edits: Vec<(usize, usize)> = Vec::new();
    let mut copy_store_edits: Vec<(usize, usize, Value, Value, IntrinsicOp)> = Vec::new();

    // Explicit DFS over the dominator tree (no recursion: deep CFGs).
    enum Step {
        Enter(usize),
        Leave(usize, Vec<usize>),
    }
    let mut stack: Vec<Step> = vec![Step::Enter(0)];
    while let Some(step) = stack.pop() {
        match step {
            Step::Enter(b) => {
                let mut pushed: Vec<usize> = Vec::new();
                for &(ci, v) in &phi_sites[b] {
                    stacks[ci].push(v);
                    pushed.push(ci);
                }
                let block_label = func.blocks[b].label;
                let n_inst = func.blocks[b].instructions.len();
                for ii in 0..n_inst {
                    let inst = &func.blocks[b].instructions[ii];
                    // Every candidate this instruction mentions, in operand
                    // order. One instruction may read one object and define
                    // another (`BlendPs256 dest_ptr=b, args=[a, c]`), so the
                    // walk cannot stop at the first mention.
                    let mut mentioned: Vec<u32> = Vec::new();
                    inst.for_each_used_value(|v| {
                        if cand_index.contains_key(&v) && !mentioned.contains(&v) {
                            mentioned.push(v);
                        }
                    });
                    if mentioned.is_empty() {
                        continue;
                    }
                    let events: Vec<(usize, Access)> = mentioned
                        .into_iter()
                        .filter_map(|v| {
                            let ci = cand_index[&v];
                            classify(inst, v, table, register_operands).map(|acc| (ci, acc))
                        })
                        .collect();
                    // Register-operand reads see the value that reaches this
                    // instruction, i.e. BEFORE its own definition takes effect.
                    let mut copy_val: Option<Value> = None;
                    for (ci, acc) in &events {
                        match acc {
                            Access::ArgRead { .. } | Access::ReadAndDef { .. } => {
                                let cur = reaching_value(
                                    func,
                                    &cands,
                                    &stacks,
                                    &mut zero_of,
                                    &mut zero_insts,
                                    *ci,
                                );
                                arg_edits.push((b, ii, cands[*ci].alloca, cur));
                            }
                            Access::Load { dest, .. } => {
                                let cur = reaching_value(
                                    func,
                                    &cands,
                                    &stacks,
                                    &mut zero_of,
                                    &mut zero_insts,
                                    *ci,
                                );
                                rename.insert(dest.0, resolve(&rename, cur).0);
                                delete[b].insert(ii);
                            }
                            Access::Store { val, .. } => {
                                stacks[*ci].push(resolve(&rename, *val));
                                pushed.push(*ci);
                                delete[b].insert(ii);
                            }
                            Access::CopyRead { dest, .. } => {
                                let cur = reaching_value(
                                    func,
                                    &cands,
                                    &stacks,
                                    &mut zero_of,
                                    &mut zero_insts,
                                    *ci,
                                );
                                if cand_index.contains_key(dest) {
                                    copy_val = Some(resolve(&rename, cur));
                                } else {
                                    copy_store_edits.push((
                                        b,
                                        ii,
                                        cur,
                                        Value(*dest),
                                        cands[*ci].family.store,
                                    ));
                                }
                            }
                            Access::Def { .. } | Access::CopyWrite { .. } => {}
                        }
                    }
                    for (ci, acc) in &events {
                        match acc {
                            Access::Def { value, .. } | Access::ReadAndDef { value, .. } => {
                                stacks[*ci].push(*value);
                                pushed.push(*ci);
                                def_edits.push((b, ii));
                            }
                            Access::CopyWrite { .. } => {
                                if let Some(val) = copy_val {
                                    stacks[*ci].push(val);
                                    pushed.push(*ci);
                                    delete[b].insert(ii);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                for &s in succs.row(b) {
                    let s = s as usize;
                    for &(ci, phi_v) in &phi_sites[s] {
                        let cur = match stacks[ci].last() {
                            Some(&v) => v,
                            None => seed_value(func, &cands[ci], &mut zero_of[ci], &mut zero_insts),
                        };
                        phi_incoming
                            .entry(phi_v.0)
                            .or_default()
                            .push((cur, block_label));
                    }
                }
                stack.push(Step::Leave(b, pushed));
                for &c in children[b].iter().rev() {
                    if reachable.contains(&c) {
                        stack.push(Step::Enter(c));
                    }
                }
            }
            Step::Leave(_, pushed) => {
                for ci in pushed.into_iter().rev() {
                    stacks[ci].pop();
                }
            }
        }
    }

    RenameWalk {
        rename,
        zero_insts,
        phi_incoming,
        delete,
        arg_edits,
        def_edits,
        copy_store_edits,
    }
}

fn promote_function(
    func: &mut IrFunction,
    table: &FxHashMap<IntrinsicOp, Family>,
    register_operands: bool,
) -> usize {
    if func.is_declaration || func.blocks.is_empty() {
        return 0;
    }
    if func.blocks.iter().any(|b| {
        b.instructions
            .iter()
            .any(|i| matches!(i, Instruction::NonlocalGotoSave { .. }))
    }) {
        return 0;
    }
    let cands = find_candidates(func, table, register_operands);
    if cands.is_empty() {
        return 0;
    }
    let num_blocks = func.blocks.len();
    let label_to_idx = analysis::build_label_map(func);
    let (preds, succs) = analysis::build_cfg(func, &label_to_idx);
    let idom = analysis::compute_dominators(num_blocks, &preds, &succs);
    let df = analysis::compute_dominance_frontiers(num_blocks, &preds, &idom);
    let children = analysis::build_dom_tree_children(num_blocks, &idom);
    let (reachable, cands) = drop_unreachable_candidates(func, &succs, cands);
    if cands.is_empty() {
        return 0;
    }
    let cand_index: FxHashMap<u32, usize> = cands
        .iter()
        .enumerate()
        .map(|(i, c)| (c.alloca, i))
        .collect();
    let phi_sites = place_phis(func, &cands, &df, &reachable);

    let RenameWalk {
        rename,
        zero_insts,
        mut phi_incoming,
        mut delete,
        arg_edits,
        def_edits,
        copy_store_edits,
    } = rename_walk(
        func,
        table,
        register_operands,
        &cands,
        &cand_index,
        &phi_sites,
        &succs,
        &children,
        &reachable,
    );

    // ── Apply ──────────────────────────────────────────────────────────
    // 0. Register-operand edits, applied first so the instruction indices the
    //    walk recorded are still valid. A read operand takes the reaching SSA
    //    value; a definition drops its memory destination.
    for (b, ii, alloca, cur) in arg_edits {
        let cur = resolve(&rename, cur);
        // Every mention of the alloca in the instruction is one of the read
        // positions (`find_candidates` counted them), so the operand list is
        // rewritten wholesale: an intrinsic's operands, a call's arguments.
        let args = match &mut func.blocks[b].instructions[ii] {
            Instruction::Intrinsic { args, .. } => args,
            Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } => {
                &mut info.args
            }
            _ => continue,
        };
        for arg in args.iter_mut() {
            if matches!(arg, Operand::Value(v) if v.0 == alloca) {
                *arg = Operand::Value(cur);
            }
        }
    }
    for (b, ii) in def_edits {
        if let Instruction::Intrinsic { dest_ptr, .. } = &mut func.blocks[b].instructions[ii] {
            *dest_ptr = None;
        }
    }
    for (b, ii, cur, dest_val, store_op) in copy_store_edits {
        let cur = resolve(&rename, cur);
        func.blocks[b].instructions[ii] = Instruction::Intrinsic {
            dest: None,
            op: store_op,
            dest_ptr: Some(dest_val),
            args: vec![
                Operand::Value(cur),
                Operand::Value(dest_val),
                Operand::Const(crate::ir::reexports::IrConst::I64(0)),
            ],
        };
    }
    // 1. Delete promoted loads/stores and the allocas themselves (parameter
    //    allocas stay: the prologue capture writes them and the entry seed
    //    load reads them).
    let alloca_ids: FxHashSet<u32> = cands
        .iter()
        .filter(|c| !c.is_param)
        .map(|c| c.alloca)
        .collect();
    // Each candidate's alloca leaves the block that defines it: block 0 for
    // the object's own home, a loop body for a per-iteration temporary.
    for (bi, block) in func.blocks.iter().enumerate() {
        for (inst_idx, inst) in block.instructions.iter().enumerate() {
            if let Instruction::Alloca { dest, .. } = inst {
                if alloca_ids.contains(&dest.0) {
                    delete[bi].insert(inst_idx);
                }
            }
        }
    }
    for (bi, block) in func.blocks.iter_mut().enumerate() {
        retain_instructions(block, &delete[bi]);
    }
    func.param_alloca_values
        .retain(|v| !alloca_ids.contains(&v.0));
    // 2. Insert phis (block heads) with their incoming operands.
    for (bi, sites) in phi_sites.iter().enumerate() {
        for &(ci, phi_v) in sites.iter().rev() {
            let incoming: Vec<(Operand, crate::ir::reexports::BlockId)> = phi_incoming
                .remove(&phi_v.0)
                .unwrap_or_default()
                .into_iter()
                .map(|(v, l)| (Operand::Value(resolve(&rename, v)), l))
                .collect();
            insert_instruction(
                &mut func.blocks[bi],
                0,
                Instruction::Phi {
                    dest: phi_v,
                    ty: cands[ci].family.lane_ty,
                    incoming,
                },
            );
        }
    }
    // 3. Seeds after the entry prefix: parameter loads FIRST (the x86
    //    prologue contract `x86_vector_param_loads` reads the prefix up to
    //    the first non-load instruction), then the zero seeds.
    if !zero_insts.is_empty() {
        let at = entry_insert_point(&func.blocks[0]);
        let is_load =
            |i: &Instruction| !matches!(i, Instruction::Intrinsic { args, .. } if args.is_empty());
        let (loads, zeros): (Vec<Instruction>, Vec<Instruction>) =
            zero_insts.into_iter().partition(is_load);
        for (k, inst) in loads.into_iter().chain(zeros).enumerate() {
            insert_instruction(&mut func.blocks[0], at + k, inst);
        }
    }
    // 4. Rewrite every read of a promoted load through the rename map
    //    (fully resolved so chains collapse in one sweep).
    let resolved: FxHashMap<u32, u32> = rename
        .keys()
        .map(|&k| (k, resolve(&rename, Value(k)).0))
        .collect();
    if !resolved.is_empty() {
        for block in &mut func.blocks {
            for inst in &mut block.instructions {
                replace_values_in_inst_map(inst, &resolved);
            }
            replace_values_in_terminator_map(&mut block.terminator, &resolved);
        }
    }
    // 5. Dead-phi sweep: phis whose only readers are other dead phis (or
    //    nobody) would otherwise survive to eliminate_phis as register
    //    copies.
    let inserted: FxHashSet<u32> = phi_sites
        .iter()
        .flat_map(|s| s.iter().map(|&(_, v)| v.0))
        .collect();
    if !inserted.is_empty() {
        loop {
            let mut uses: FxHashMap<u32, usize> = FxHashMap::default();
            for block in &func.blocks {
                for inst in &block.instructions {
                    inst.for_each_used_value(|v| {
                        if inserted.contains(&v) {
                            *uses.entry(v).or_insert(0) += 1;
                        }
                    });
                }
                block.terminator.for_each_used_value(|v| {
                    if inserted.contains(&v) {
                        *uses.entry(v).or_insert(0) += 1;
                    }
                });
            }
            let mut removed = false;
            for block in &mut func.blocks {
                let mut drop: FxHashSet<usize> = FxHashSet::default();
                for (i, inst) in block.instructions.iter().enumerate() {
                    if let Instruction::Phi { dest, .. } = inst {
                        if inserted.contains(&dest.0)
                            && uses.get(&dest.0).copied().unwrap_or(0) == 0
                        {
                            drop.insert(i);
                        }
                    }
                }
                if !drop.is_empty() {
                    removed = true;
                    retain_instructions(block, &drop);
                }
            }
            if !removed {
                break;
            }
        }
    }
    cands.len()
}

/// Hoist the whole-vector reads of a parameter alloca into ONE entry-prefix
/// `VecLoad`.
///
/// A vector parameter arrives in `%xmmN`/`%ymmN`; the backend prologue
/// captures it into the parameter alloca because the IR has no producer for
/// its value.  When every use of that alloca is a full-width load of one
/// family, the loads are all the same value — the parameter — so they
/// collapse to a single load placed right after the entry prefix (allocas,
/// `ParamRef`s).  That position is the contract the x86 backend relies on
/// (`backend::call_abi::x86_vector_param_loads`): the incoming register is
/// still intact there, so the prologue can move it straight into the load's
/// register home and skip both the capture store and the reload.
fn hoist_param_loads(func: &mut IrFunction, table: &FxHashMap<IntrinsicOp, Family>) -> usize {
    if func.is_declaration || func.blocks.is_empty() || func.param_alloca_values.is_empty() {
        return 0;
    }
    let params: FxHashSet<u32> = func.param_alloca_values.iter().map(|v| v.0).collect();
    let mut sizes: FxHashMap<u32, usize> = FxHashMap::default();
    for inst in &func.blocks[0].instructions {
        if let Instruction::Alloca {
            dest,
            size,
            volatile: false,
            semantic_volatile: false,
            ..
        } = inst
        {
            if params.contains(&dest.0) && matches!(*size, 16 | 32) {
                sizes.insert(dest.0, *size);
            }
        }
    }
    if sizes.is_empty() {
        return 0;
    }
    // alloca -> (family, load dests)
    let mut loads: FxHashMap<u32, (Family, Vec<Value>)> = FxHashMap::default();
    let mut rejected: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            let mut touched: Vec<u32> = Vec::new();
            inst.for_each_used_value(|v| {
                if sizes.contains_key(&v) && !touched.contains(&v) {
                    touched.push(v);
                }
            });
            for a in touched {
                let ok = match classify(inst, a, table, false) {
                    Some(Access::Load { dest, op }) => {
                        let fam = table[&op];
                        let entry = loads.entry(a).or_insert((fam, Vec::new()));
                        let shape_ok =
                            uses_of(inst, a) == 1 && fam.bytes == sizes[&a] && entry.0 == fam;
                        if shape_ok {
                            entry.1.push(dest);
                        }
                        shape_ok
                    }
                    _ => false,
                };
                if !ok {
                    rejected.insert(a);
                }
            }
        }
        block.terminator.for_each_used_value(|v| {
            if sizes.contains_key(&v) {
                rejected.insert(v);
            }
        });
    }
    let mut order: Vec<u32> = func
        .param_alloca_values
        .iter()
        .map(|v| v.0)
        .filter(|a| loads.contains_key(a) && !rejected.contains(a))
        .collect();
    order.dedup();
    if order.is_empty() {
        return 0;
    }
    let mut rename: FxHashMap<u32, u32> = FxHashMap::default();
    let mut hoisted: Vec<Instruction> = Vec::new();
    let mut drop_dests: FxHashSet<u32> = FxHashSet::default();
    for a in &order {
        let (fam, dests) = &loads[a];
        let lead = alloc_value(func);
        hoisted.push(Instruction::Intrinsic {
            dest: Some(lead),
            op: fam.load,
            dest_ptr: None,
            args: vec![
                Operand::Value(Value(*a)),
                Operand::Const(crate::ir::reexports::IrConst::I64(0)),
            ],
        });
        for d in dests {
            rename.insert(d.0, lead.0);
            drop_dests.insert(d.0);
        }
    }
    for block in &mut func.blocks {
        let drop: FxHashSet<usize> = block
            .instructions
            .iter()
            .enumerate()
            .filter(|(_, inst)| {
                matches!(inst, Instruction::Intrinsic { dest: Some(d), .. } if drop_dests.contains(&d.0))
            })
            .map(|(i, _)| i)
            .collect();
        retain_instructions(block, &drop);
    }
    let at = entry_insert_point(&func.blocks[0]);
    for (k, inst) in hoisted.into_iter().enumerate() {
        insert_instruction(&mut func.blocks[0], at + k, inst);
    }
    for block in &mut func.blocks {
        for inst in &mut block.instructions {
            replace_values_in_inst_map(inst, &rename);
        }
        replace_values_in_terminator_map(&mut block.terminator, &rename);
    }
    order.len()
}

/// Module driver. Returns the number of allocas promoted.
/// Integer identity folds the promotion exposes: once the `{}` seed and
/// the operation on it meet in registers, `x + 0`, `0 + x`, `x - 0`,
/// `x | 0`, `0 | x`, `x ^ 0`, `0 ^ x` are the other operand.  Integer
/// families only -- FP `x + 0.0` is not an identity for `-0.0`, and the
/// `-0.0` xor is the negation idiom.  `(v32i){} + x` (the GNU splat
/// spelling) becomes the bare broadcast.
///
/// A zero is the family's zero op, or a broadcast of the constant 0
/// (the byte/word families spell zero that way).  The folded instruction
/// is deleted and its uses rewritten (a `Phi`-free function-wide map);
/// the zero producer stays and dies with the ordinary dead-code sweep.
fn fold_zero_identities(func: &mut IrFunction) -> usize {
    use crate::ir::reexports::IrBinOp;
    let ops: Vec<(IntrinsicOp, IrBinOp)> = {
        let mut v = Vec::new();
        for ty in [IrType::I8, IrType::I16, IrType::I32, IrType::I64] {
            for bytes in [16usize, 32] {
                let lanes = bytes / ty.size();
                for bin in [IrBinOp::Add, IrBinOp::Sub, IrBinOp::Or, IrBinOp::Xor] {
                    if let Some(op) = crate::passes::slp_vectorizer::packed_binop(bin, ty, lanes) {
                        v.push((op, bin));
                    }
                }
            }
        }
        v
    };
    let zero_ops: FxHashSet<IntrinsicOp> = [IrType::I8, IrType::I16, IrType::I32, IrType::I64]
        .iter()
        .flat_map(|&ty| [16usize, 32].into_iter().map(move |b| (ty, b / ty.size())))
        .filter_map(|(ty, lanes)| family_for(ty, lanes))
        .map(|f| f.zero)
        .collect();
    let broadcast_ops: FxHashSet<IntrinsicOp> = [IrType::I8, IrType::I16, IrType::I32, IrType::I64]
        .iter()
        .flat_map(|&ty| [16usize, 32].into_iter().map(move |b| (ty, b / ty.size())))
        .filter_map(|(ty, lanes)| family_for(ty, lanes))
        .map(|f| f.broadcast)
        .collect();

    // Zero-valued vector defs.
    let mut zeros: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::Intrinsic {
                dest: Some(d),
                op,
                args,
                ..
            } = inst
            {
                // The byte/word families' `zero` IS their broadcast op:
                // a broadcast is zero only with the constant-0 operand.
                let is_zero = if broadcast_ops.contains(op) {
                    args.first().is_some_and(const_is_zero)
                } else {
                    zero_ops.contains(op)
                };
                if is_zero {
                    zeros.insert(d.0);
                }
            }
        }
    }
    if zeros.is_empty() {
        return 0;
    }
    let mut map: FxHashMap<u32, u32> = FxHashMap::default();
    let mut drops: Vec<FxHashSet<usize>> = vec![FxHashSet::default(); func.blocks.len()];
    for (bi, block) in func.blocks.iter().enumerate() {
        for (ii, inst) in block.instructions.iter().enumerate() {
            let Instruction::Intrinsic {
                dest: Some(d),
                op,
                args,
                ..
            } = inst
            else {
                continue;
            };
            let Some((_, bin)) = ops.iter().find(|(o, _)| o == op) else {
                continue;
            };
            let (Some(Operand::Value(a)), Some(Operand::Value(b))) = (args.first(), args.get(1))
            else {
                continue;
            };
            let a_zero = zeros.contains(&a.0);
            let b_zero = zeros.contains(&b.0);
            let keep = match bin {
                IrBinOp::Sub => {
                    if b_zero {
                        Some(a.0)
                    } else {
                        None
                    }
                }
                _ => {
                    if b_zero {
                        Some(a.0)
                    } else if a_zero {
                        Some(b.0)
                    } else {
                        None
                    }
                }
            };
            if let Some(src) = keep {
                // Chase an earlier fold so chains resolve in one pass.
                let src = *map.get(&src).unwrap_or(&src);
                map.insert(d.0, src);
                drops[bi].insert(ii);
            }
        }
    }
    if map.is_empty() {
        return 0;
    }
    for (bi, block) in func.blocks.iter_mut().enumerate() {
        retain_instructions(block, &drops[bi]);
        for inst in &mut block.instructions {
            replace_values_in_inst_map(inst, &map);
        }
        replace_values_in_terminator_map(&mut block.terminator, &map);
    }
    map.len()
}

/// `(m & x) | (~m & y)` with `m` a packed compare result (every lane
/// all-ones or all-zeros) is one byte-granular variable blend,
/// `VecBlendvI8x{32,16}(y, x, m)` (`vpblendvb`): the mask bytes are
/// uniform per lane, so the sign-bit select IS the bitwise select.
/// `~m` is the all-ones xor in either operand order, the all-ones a
/// `-1` broadcast or a `-1` lane constant; the and/or operands commute.
/// The mask's producer is required to be a compare so a mask with
/// arbitrary payload bits never meets the sign-bit rule.
fn fold_select_idioms(func: &mut IrFunction) -> usize {
    use crate::ir::reexports::IrBinOp;
    let int_tys = [IrType::I8, IrType::I16, IrType::I32, IrType::I64];
    let mut and_ops: FxHashMap<IntrinsicOp, usize> = FxHashMap::default();
    let mut or_ops: FxHashMap<IntrinsicOp, usize> = FxHashMap::default();
    let mut xor_ops: FxHashMap<IntrinsicOp, usize> = FxHashMap::default();
    let mut ones_ops: FxHashSet<IntrinsicOp> = FxHashSet::default();
    for ty in int_tys {
        for bytes in [16usize, 32] {
            let lanes = bytes / ty.size();
            if let Some(op) = crate::passes::slp_vectorizer::packed_binop(IrBinOp::And, ty, lanes) {
                and_ops.insert(op, bytes);
            }
            if let Some(op) = crate::passes::slp_vectorizer::packed_binop(IrBinOp::Or, ty, lanes) {
                or_ops.insert(op, bytes);
            }
            if let Some(op) = crate::passes::slp_vectorizer::packed_binop(IrBinOp::Xor, ty, lanes) {
                xor_ops.insert(op, bytes);
            }
            if let Some(f) = family_for(ty, lanes) {
                ones_ops.insert(f.broadcast);
            }
        }
    }
    let is_cmp = |op: &IntrinsicOp| {
        matches!(
            op,
            IntrinsicOp::VecCmpF32x8
                | IntrinsicOp::VecCmpF32x4
                | IntrinsicOp::VecCmpF64x4
                | IntrinsicOp::VecCmpF64x2
                | IntrinsicOp::VecCmpI32x8
                | IntrinsicOp::VecCmpI32x4
                | IntrinsicOp::VecCmpI64x4
                | IntrinsicOp::VecCmpI64x2
                | IntrinsicOp::VecCmpI8x32
                | IntrinsicOp::VecCmpI8x16
                | IntrinsicOp::VecCmpI16x16
                | IntrinsicOp::VecCmpI16x8
        )
    };
    // Single pass over the defs: (op, args) per value id.
    let mut defs: FxHashMap<u32, (IntrinsicOp, Vec<Operand>)> = FxHashMap::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::Intrinsic {
                dest: Some(d),
                op,
                args,
                ..
            } = inst
            {
                defs.insert(d.0, (*op, args.clone()));
            }
        }
    }
    let val = |o: &Operand| match o {
        Operand::Value(v) => Some(v.0),
        _ => None,
    };
    let is_all_ones = |o: &Operand| match o {
        Operand::Const(c) => c.to_i64() == Some(-1),
        Operand::Value(v) => defs.get(&v.0).is_some_and(|(op, args)| {
            ones_ops.contains(op)
                && matches!(args.first(), Some(Operand::Const(c)) if c.to_i64() == Some(-1))
        }),
    };
    // `~m` for a compare-defined `m`: Some(m).
    let not_of = |v: u32| -> Option<u32> {
        let (op, args) = defs.get(&v)?;
        let bytes = *xor_ops.get(op)?;
        let (a, b) = (args.first()?, args.get(1)?);
        let m = if is_all_ones(b) {
            val(a)?
        } else if is_all_ones(a) {
            val(b)?
        } else {
            return None;
        };
        let (mop, _) = defs.get(&m)?;
        (is_cmp(mop) && mop.vector_home_width() == Some(bytes as u32)).then_some(m)
    };
    // `And(m, x)` with a compare-defined `m` or `And(~m, y)`:
    // (mask, payload, negated).
    let and_of = |v: u32| -> Option<(u32, u32, bool, usize)> {
        let (op, args) = defs.get(&v)?;
        let bytes = *and_ops.get(op)?;
        let (a, b) = (val(args.first()?)?, val(args.get(1)?)?);
        for (cand, other) in [(a, b), (b, a)] {
            if let Some((mop, _)) = defs.get(&cand) {
                if is_cmp(mop) && mop.vector_home_width() == Some(bytes as u32) {
                    return Some((cand, other, false, bytes));
                }
            }
            if let Some(m) = not_of(cand) {
                return Some((m, other, true, bytes));
            }
        }
        None
    };
    let mut rewrites: Vec<(u32, IntrinsicOp, Vec<Operand>)> = Vec::new();
    for block in &func.blocks {
        for inst in &block.instructions {
            let Instruction::Intrinsic {
                dest: Some(d),
                op,
                args,
                ..
            } = inst
            else {
                continue;
            };
            let Some(&bytes) = or_ops.get(op) else {
                continue;
            };
            let (Some(a), Some(b)) = (args.first().and_then(val), args.get(1).and_then(val)) else {
                continue;
            };
            let (Some(pa), Some(pb)) = (and_of(a), and_of(b)) else {
                continue;
            };
            if pa.0 != pb.0 || pa.2 == pb.2 || pa.3 != bytes || pb.3 != bytes {
                continue;
            }
            // (mask & x) | (~mask & y) -> blendv(y, x, mask).
            let (x, y) = if pa.2 { (pb.1, pa.1) } else { (pa.1, pb.1) };
            let blend = if bytes == 32 {
                IntrinsicOp::VecBlendvI8x32
            } else {
                IntrinsicOp::VecBlendvI8x16
            };
            rewrites.push((
                d.0,
                blend,
                vec![
                    Operand::Value(Value(y)),
                    Operand::Value(Value(x)),
                    Operand::Value(Value(pa.0)),
                ],
            ));
        }
    }
    if rewrites.is_empty() {
        return 0;
    }
    let by_dest: FxHashMap<u32, (IntrinsicOp, Vec<Operand>)> = rewrites
        .into_iter()
        .map(|(d, op, args)| (d, (op, args)))
        .collect();
    let mut n = 0;
    for block in &mut func.blocks {
        for inst in &mut block.instructions {
            if let Instruction::Intrinsic {
                dest: Some(d),
                op,
                args,
                ..
            } = inst
            {
                if let Some((nop, nargs)) = by_dest.get(&d.0) {
                    *op = *nop;
                    *args = nargs.clone();
                    n += 1;
                }
            }
        }
    }
    n
}

/// The per-function half of [`promote_vector_allocas`].  `table` must have
/// been built under the ISA this function is allowed to use.
/// Full-width register-family load for a 16- or 32-byte image, from the
/// table. `None` when the table lacks it (AVX-less 256-bit code).
fn image_family(table: &FxHashMap<IntrinsicOp, Family>, bytes: usize) -> Option<Family> {
    let loads: &[IntrinsicOp] = match bytes {
        32 => &[IntrinsicOp::VecLoadF32x8, IntrinsicOp::VecLoadI64x4],
        16 => &[IntrinsicOp::VecLoadF32x4, IntrinsicOp::VecLoadI64x2],
        _ => return None,
    };
    loads
        .iter()
        .find_map(|op| table.get(op).copied())
        .filter(|fam| fam.bytes == bytes)
}

/// Canonicalise the image read of a 16- or 32-byte alloca by a pointer-form
/// store into a full-width family load, so the local can promote.
///
/// `_mm256_storeu_si256(q, v)` where `v` is a reassigned `__m256i` local lowers
/// to `Storeu256 {dest_ptr: q, args: [alloca]}`: the source is read as an image
/// through the local's stack slot, and the alloca is not a family endpoint, so
/// the local stays in memory even on plain AVX2 code. The rewrite reads the
/// same bytes through the family load:
///
/// ```text
///   Storeu256 {dest_ptr: q, args: [a]}  ==>  %t = VecLoad(a, 0); Storeu256 {dest_ptr: q, args: [%t]}
/// ```
///
/// Only allocas of exactly that width, defined in block 0 and not volatile,
/// are touched. A temporary that `vector_store_forward` admits (one whole-vector
/// `VecStore*` writer, only same-width readers) is skipped: that pass deletes it
/// outright, and rewriting it here first would leave the forwarder nothing to
/// measure (`check_vector_store_forward.sh` pins that it does). The admission
/// test is the forwarder's own, so the two passes cannot disagree.
///
/// The unaligned load side (`Loadu256`/`Loaddqu` into an alloca) is not
/// rewritten. Measured on the AVX-512VL mask-compare matrix, rewriting it grew
/// the runtime code from 5136 to 8080 bytes (GCC 16.2: 5308).
///
/// Returns the number of rewritten stores. The caller runs this on x86-64 only
/// (see `promote_vector_allocas`).
fn normalize_vector_image_endpoints(
    func: &mut IrFunction,
    table: &FxHashMap<IntrinsicOp, Family>,
) -> usize {
    // Same admission guards as `promote_function`, checked first: the pre-pass
    // must not touch a function the promotion itself would leave alone.
    if func.is_declaration
        || func.blocks.is_empty()
        || func.blocks.iter().any(|b| {
            b.instructions
                .iter()
                .any(|i| matches!(i, Instruction::NonlocalGotoSave { .. }))
        })
    {
        return 0;
    }
    let mut widths: FxHashMap<u32, usize> = FxHashMap::default();
    for inst in &func.blocks[0].instructions {
        if let Instruction::Alloca {
            dest,
            size,
            volatile: false,
            semantic_volatile: false,
            ..
        } = inst
        {
            if matches!(*size, 16 | 32) {
                widths.insert(dest.0, *size);
            }
        }
    }
    if widths.is_empty() {
        return 0;
    }
    let forwarded = crate::passes::vector_store_forward::forwardable_temporaries(func);
    let mut plan: Vec<(usize, usize, Value, usize, Family)> = Vec::new();
    for (bi, block) in func.blocks.iter().enumerate() {
        for (ii, inst) in block.instructions.iter().enumerate() {
            let Instruction::Intrinsic {
                op,
                dest_ptr: Some(q),
                args,
                ..
            } = inst
            else {
                continue;
            };
            let bytes = match op {
                IntrinsicOp::Storeu256 => 32,
                IntrinsicOp::Storedqu => 16,
                _ => continue,
            };
            let [Operand::Value(a)] = args.as_slice() else {
                continue;
            };
            if widths.get(&a.0) != Some(&bytes) || q.0 == a.0 || forwarded.contains(&a.0) {
                continue;
            }
            let Some(fam) = image_family(table, bytes) else {
                continue;
            };
            plan.push((bi, ii, *a, bytes, fam));
        }
    }
    if plan.is_empty() {
        return 0;
    }
    let count = plan.len();
    // Apply from the back, so the indices of earlier sites stay valid.
    for (bi, ii, alloca, _bytes, fam) in plan.into_iter().rev() {
        let img = alloc_value(func);
        let block = &mut func.blocks[bi];
        insert_instruction(
            block,
            ii,
            Instruction::Intrinsic {
                dest: Some(img),
                op: fam.load,
                dest_ptr: None,
                args: vec![
                    Operand::Value(alloca),
                    Operand::Const(crate::ir::reexports::IrConst::I64(0)),
                ],
            },
        );
        if let Instruction::Intrinsic { args, .. } = &mut block.instructions[ii + 1] {
            args[0] = Operand::Value(img);
        }
    }
    count
}

fn promote_one_function(
    func: &mut IrFunction,
    table: &FxHashMap<IntrinsicOp, Family>,
    canonicalise_endpoints: bool,
) -> usize {
    // The endpoint rewrites introduce register-valued vector operands. The
    // x86-64 backend accepts them; the i686 backend's legacy SSE/AVX emitters
    // still read a vector operand as an address (a `movdqu` through the
    // value's home), so 32-bit code keeps the original shape.
    let mut n = if canonicalise_endpoints {
        normalize_vector_image_endpoints(func, table)
    } else {
        0
    };
    n += promote_function(func, table, canonicalise_endpoints);
    n += hoist_param_loads(func, table);
    n += fold_zero_identities(func);
    n += fold_select_idioms(func);
    n
}

pub(crate) fn promote_vector_allocas(
    module: &mut IrModule,
    target: crate::backend::Target,
    base_isa: crate::backend::x86::isa::X86Isa,
    base_avx512vl: bool,
) -> usize {
    let base_sse2 = target != crate::backend::Target::X86_64 || base_isa.simd;
    let base_table = family_table_for(base_sse2);
    if base_table.is_empty() {
        return 0;
    }
    let canonicalise = target == crate::backend::Target::X86_64;
    let mut total = 0;
    for func in &mut module.functions {
        // `family_for` gates its 256-bit arms on AVX2, so the table is
        // ISA-dependent and has to follow the function rather than the TU: a
        // `__attribute__((target("avx2")))` function compiled in a baseline TU
        // has ymm families the module-wide table knows nothing about, and
        // promotion would silently leave its vector objects in memory.
        // Functions with no target features reuse the baseline table, which
        // keeps this free for the overwhelmingly common case.
        let feats = func.target_features.clone();
        if target == crate::backend::Target::X86_64 && !feats.is_empty() {
            total += crate::passes::with_function_x86_vec_isa(
                target,
                base_isa,
                base_avx512vl,
                &feats,
                |fn_isa| promote_one_function(func, &family_table_for(fn_isa.simd), canonicalise),
            );
        } else {
            total += promote_one_function(func, &base_table, canonicalise);
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::reexports::{BlockId, IrFunction, Terminator};

    fn fam(table: &FxHashMap<IntrinsicOp, Family>, op: IntrinsicOp) -> Family {
        table[&op]
    }

    fn func_with_blocks(blocks: Vec<BasicBlock>) -> IrFunction {
        let mut f = IrFunction::new("t".to_string(), IrType::Void, vec![], false);
        f.blocks = blocks;
        f
    }

    fn block(label: u32, instructions: Vec<Instruction>, terminator: Terminator) -> BasicBlock {
        BasicBlock {
            label: BlockId(label),
            instructions,
            terminator,
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        }
    }

    /// A pointer-form store that reads a 16-byte local's image through its
    /// alloca address is rewritten into a family load feeding the store.
    #[test]
    fn unaligned_16_byte_store_image_is_canonicalised() {
        crate::passes::vectorize::set_x86_simd_isa(true, false, false, true, false);
        let table = family_table();
        let a = Value(0);
        let blocks = vec![block(
            0,
            vec![
                Instruction::Alloca {
                    dest: a,
                    ty: IrType::Ptr,
                    size: 16,
                    align: 16,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Intrinsic {
                    dest: None,
                    op: IntrinsicOp::Storedqu,
                    dest_ptr: Some(Value(2)),
                    args: vec![Operand::Value(a)],
                },
            ],
            Terminator::Return(None),
        )];
        let mut f = func_with_blocks(blocks);
        f.next_value_id = 10;
        assert_eq!(normalize_vector_image_endpoints(&mut f, &table), 1);
        // The store reads a fresh register image, not the alloca address.
        let reads_alloca = f.blocks[0].instructions.iter().any(|inst| {
            matches!(inst, Instruction::Intrinsic { op: IntrinsicOp::Storedqu, args, .. }
                if matches!(args.first(), Some(Operand::Value(v)) if *v == a))
        });
        assert!(!reads_alloca);
    }

    /// A temporary that `vector_store_forward` admits (one whole-register
    /// `VecStore*` writer, one same-width reader) is left to that pass.
    #[test]
    fn forwarder_admitted_temporary_is_left_to_forwarding() {
        crate::passes::vectorize::set_x86_simd_isa(true, false, false, true, false);
        let table = family_table();
        let a = Value(0);
        let blocks = vec![block(
            0,
            vec![
                Instruction::Alloca {
                    dest: a,
                    ty: IrType::Ptr,
                    size: 16,
                    align: 16,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Intrinsic {
                    dest: None,
                    op: IntrinsicOp::VecStoreI64x2,
                    dest_ptr: Some(a),
                    args: vec![
                        val(1),
                        val(0),
                        Operand::Const(crate::ir::reexports::IrConst::I64(0)),
                    ],
                },
                Instruction::Intrinsic {
                    dest: None,
                    op: IntrinsicOp::Storedqu,
                    dest_ptr: Some(Value(2)),
                    args: vec![Operand::Value(a)],
                },
            ],
            Terminator::Return(None),
        )];
        let mut f = func_with_blocks(blocks);
        f.next_value_id = 10;
        assert_eq!(normalize_vector_image_endpoints(&mut f, &table), 0);
    }

    /// The reassigned-local shape (`a = f(a, t); store(q, a)`): the alloca has a
    /// non-`VecStore` writer as well, so the forwarder refuses it and the
    /// store-side rewrite must still canonicalise the read.
    #[test]
    fn reassigned_local_read_is_canonicalised_when_forwarder_refuses() {
        crate::passes::vectorize::set_x86_simd_isa(true, true, true, true, false);
        let table = family_table();
        let a = Value(0);
        let blocks = vec![block(
            0,
            vec![
                Instruction::Alloca {
                    dest: a,
                    ty: IrType::Ptr,
                    size: 32,
                    align: 32,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Intrinsic {
                    dest: None,
                    op: IntrinsicOp::Loadu256,
                    dest_ptr: Some(a),
                    args: vec![val(1)],
                },
                Instruction::Intrinsic {
                    dest: None,
                    op: IntrinsicOp::VecStoreI64x4,
                    dest_ptr: Some(a),
                    args: vec![
                        val(3),
                        val(0),
                        Operand::Const(crate::ir::reexports::IrConst::I64(0)),
                    ],
                },
                Instruction::Intrinsic {
                    dest: None,
                    op: IntrinsicOp::Storeu256,
                    dest_ptr: Some(Value(2)),
                    args: vec![Operand::Value(a)],
                },
            ],
            Terminator::Return(None),
        )];
        let mut f = func_with_blocks(blocks);
        f.next_value_id = 10;
        assert_eq!(normalize_vector_image_endpoints(&mut f, &table), 1);
    }

    #[test]
    fn straight_line_store_load_is_forwarded() {
        crate::passes::vectorize::set_x86_simd_isa(true, false, false, true, false);
        let table = family_table();
        let f32x4 = fam(&table, IntrinsicOp::VecLoadF32x4);
        let a = Value(0);
        let x = Value(1);
        let l = Value(2);
        let blocks = vec![block(
            0,
            vec![
                Instruction::Alloca {
                    dest: a,
                    ty: IrType::Ptr,
                    size: 16,
                    align: 16,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Intrinsic {
                    dest: Some(x),
                    op: f32x4.zero,
                    dest_ptr: None,
                    args: vec![],
                },
                Instruction::Intrinsic {
                    dest: None,
                    op: f32x4.store,
                    dest_ptr: Some(a),
                    args: vec![
                        Operand::Value(x),
                        Operand::Value(a),
                        Operand::Const(crate::ir::reexports::IrConst::I64(0)),
                    ],
                },
                Instruction::Intrinsic {
                    dest: Some(l),
                    op: f32x4.load,
                    dest_ptr: None,
                    args: vec![
                        Operand::Value(a),
                        Operand::Const(crate::ir::reexports::IrConst::I64(0)),
                    ],
                },
                Instruction::Intrinsic {
                    dest: None,
                    op: f32x4.store,
                    dest_ptr: Some(Value(9)),
                    args: vec![
                        Operand::Value(l),
                        Operand::Value(Value(9)),
                        Operand::Const(crate::ir::reexports::IrConst::I64(0)),
                    ],
                },
            ],
            Terminator::Return(None),
        )];
        let mut f = func_with_blocks(blocks);
        f.next_value_id = 10;
        assert_eq!(promote_function(&mut f, &table, false), 1);
        let insts = &f.blocks[0].instructions;
        assert_eq!(insts.len(), 2, "{insts:?}");
        assert!(matches!(
            &insts[1],
            Instruction::Intrinsic { args, .. } if args[0] == Operand::Value(x)
        ));
    }

    #[test]
    fn equal_width_bitcast_families_forward_the_exact_register_image() {
        crate::passes::vectorize::set_x86_simd_isa(true, true, true, true, false);
        let table = family_table();
        for bytes in [16usize, 32] {
            for source_ty in [
                IrType::I8,
                IrType::I16,
                IrType::I32,
                IrType::I64,
                IrType::F32,
                IrType::F64,
            ] {
                for result_ty in [
                    IrType::I8,
                    IrType::I16,
                    IrType::I32,
                    IrType::I64,
                    IrType::F32,
                    IrType::F64,
                ] {
                    let source = family_for(source_ty, bytes / source_ty.size()).unwrap();
                    let result = family_for(result_ty, bytes / result_ty.size()).unwrap();
                    let mut f = func_with_blocks(vec![block(
                        0,
                        vec![
                            Instruction::Alloca {
                                dest: Value(0),
                                ty: IrType::Ptr,
                                size: bytes,
                                align: bytes,
                                volatile: false,
                                semantic_volatile: false,
                            },
                            intr(
                                1,
                                source.load,
                                vec![
                                    val(9),
                                    Operand::Const(crate::ir::reexports::IrConst::I64(0)),
                                ],
                            ),
                            Instruction::Intrinsic {
                                dest: None,
                                op: source.store,
                                dest_ptr: Some(Value(0)),
                                args: vec![
                                    val(1),
                                    val(0),
                                    Operand::Const(crate::ir::reexports::IrConst::I64(0)),
                                ],
                            },
                            intr(
                                2,
                                result.load,
                                vec![
                                    val(0),
                                    Operand::Const(crate::ir::reexports::IrConst::I64(0)),
                                ],
                            ),
                        ],
                        Terminator::Return(Some(val(2))),
                    )]);
                    f.next_value_id = 10;
                    assert_eq!(
                        promote_function(&mut f, &table, false),
                        1,
                        "{bytes}/{source_ty:?}/{result_ty:?}"
                    );
                    assert_eq!(
                        f.blocks[0].instructions.len(),
                        1,
                        "no bit conversion or memory bridge"
                    );
                    assert_eq!(returned(&f), 1, "must preserve the producer's exact bits");
                }
            }
        }
    }

    #[test]
    fn different_width_bitcast_and_volatile_images_stay_in_memory() {
        crate::passes::vectorize::set_x86_simd_isa(true, false, false, true, false);
        let table = family_table();
        for (load, volatile, semantic_volatile, offset) in [
            (IntrinsicOp::VecLoadF64x4, false, false, 0),
            (IntrinsicOp::VecLoadF64x2, true, false, 0),
            (IntrinsicOp::VecLoadF64x2, false, true, 0),
            (IntrinsicOp::VecLoadF64x2, false, false, 8),
        ] {
            let mut f = func_with_blocks(vec![block(
                0,
                vec![
                    Instruction::Alloca {
                        dest: Value(0),
                        ty: IrType::Ptr,
                        size: 16,
                        align: 16,
                        volatile,
                        semantic_volatile,
                    },
                    intr(
                        1,
                        IntrinsicOp::VecLoadI64x2,
                        vec![
                            val(9),
                            Operand::Const(crate::ir::reexports::IrConst::I64(0)),
                        ],
                    ),
                    Instruction::Intrinsic {
                        dest: None,
                        op: IntrinsicOp::VecStoreI64x2,
                        dest_ptr: Some(Value(0)),
                        args: vec![
                            val(1),
                            val(0),
                            Operand::Const(crate::ir::reexports::IrConst::I64(0)),
                        ],
                    },
                    intr(
                        2,
                        load,
                        vec![
                            val(0),
                            Operand::Const(crate::ir::reexports::IrConst::I64(offset)),
                        ],
                    ),
                ],
                Terminator::Return(Some(val(2))),
            )]);
            f.next_value_id = 10;
            assert_eq!(promote_function(&mut f, &table, false), 0);
            assert_eq!(f.blocks[0].instructions.len(), 4);
        }
    }

    #[test]
    fn lane_access_keeps_the_object_in_memory() {
        crate::passes::vectorize::set_x86_simd_isa(true, false, false, true, false);
        let table = family_table();
        let f32x4 = fam(&table, IntrinsicOp::VecLoadF32x4);
        let a = Value(0);
        let blocks = vec![block(
            0,
            vec![
                Instruction::Alloca {
                    dest: a,
                    ty: IrType::Ptr,
                    size: 16,
                    align: 16,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Intrinsic {
                    dest: Some(Value(1)),
                    op: f32x4.load,
                    dest_ptr: None,
                    args: vec![
                        Operand::Value(a),
                        Operand::Const(crate::ir::reexports::IrConst::I64(0)),
                    ],
                },
                Instruction::GetElementPtr {
                    dest: Value(2),
                    base: a,
                    offset: Operand::Const(crate::ir::reexports::IrConst::I64(4)),
                    ty: IrType::F32,
                },
            ],
            Terminator::Return(None),
        )];
        let mut f = func_with_blocks(blocks);
        f.next_value_id = 10;
        assert_eq!(promote_function(&mut f, &table, false), 0);
        assert_eq!(f.blocks[0].instructions.len(), 3);
    }

    // ---- by-value vector arguments of calls ----

    use crate::common::types::EightbyteClass;
    use crate::ir::reexports::CallInfo;

    /// A call whose every argument is a by-value vector of `bytes` bytes,
    /// handed over as the lowering does: the address of the object, with the
    /// psABI classes of ONE vector register.
    fn vector_call(args: Vec<Operand>, bytes: usize) -> CallInfo {
        let n = args.len();
        let mut classes = vec![EightbyteClass::Sse];
        classes.resize(bytes / 8, EightbyteClass::SseUp);
        CallInfo {
            args,
            arg_types: vec![IrType::Ptr; n],
            return_type: IrType::Void,
            num_fixed_args: n,
            struct_arg_sizes: vec![Some(bytes); n],
            struct_arg_aligns: vec![Some(bytes); n],
            struct_arg_classes: vec![classes; n],
            struct_arg_fp_agg_classes: vec![None; n],
            struct_arg_is_f128_sse: vec![false; n],
            ..CallInfo::default()
        }
    }

    /// `a = alloca; x = zero; VecStore(a) <- x; <call>`: the smallest function
    /// in which `call` is the only reader of a stored 16- or 32-byte object.
    ///
    /// The family table comes back with the function: it depends on the ISA
    /// this helper selects (the 32-byte families exist under AVX2 only), so a
    /// table built before the call would make every "stays in memory"
    /// assertion pass for want of a family rather than for the reason tested.
    fn function_calling(
        bytes: usize,
        call: Instruction,
    ) -> (IrFunction, Value, FxHashMap<IntrinsicOp, Family>) {
        crate::passes::vectorize::set_x86_simd_isa(true, true, true, true, false);
        let table = family_table();
        let family = fam(
            &table,
            if bytes == 16 {
                IntrinsicOp::VecLoadF32x4
            } else {
                IntrinsicOp::VecLoadF32x8
            },
        );
        let a = Value(0);
        let x = Value(1);
        let mut f = func_with_blocks(vec![block(
            0,
            vec![
                Instruction::Alloca {
                    dest: a,
                    ty: IrType::Ptr,
                    size: bytes,
                    align: bytes,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Intrinsic {
                    dest: Some(x),
                    op: family.zero,
                    dest_ptr: None,
                    args: vec![],
                },
                Instruction::Intrinsic {
                    dest: None,
                    op: family.store,
                    dest_ptr: Some(a),
                    args: vec![
                        Operand::Value(x),
                        Operand::Value(a),
                        Operand::Const(crate::ir::reexports::IrConst::I64(0)),
                    ],
                },
                call,
            ],
            Terminator::Return(None),
        )]);
        f.next_value_id = 40;
        (f, x, table)
    }

    fn call_args(f: &IrFunction) -> &[Operand] {
        f.blocks[0]
            .instructions
            .iter()
            .find_map(|inst| match inst {
                Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } => {
                    Some(info.args.as_slice())
                }
                _ => None,
            })
            .expect("the function has a call")
    }

    fn direct(info: CallInfo) -> Instruction {
        Instruction::Call {
            func: "g".to_string(),
            info,
        }
    }

    /// The reason for the whole change: an object whose readers are calls
    /// leaves memory, and the call receives the value that reaches it.
    #[test]
    fn vector_register_argument_takes_the_reaching_value() {
        for bytes in [16, 32] {
            let (mut f, x, table) =
                function_calling(bytes, direct(vector_call(vec![val(0), val(0)], bytes)));
            assert_eq!(promote_function(&mut f, &table, true), 1, "{bytes} bytes");
            assert_eq!(call_args(&f), &[Operand::Value(x), Operand::Value(x)]);
            // The alloca and its store are gone: nothing reads the object.
            assert!(
                !f.blocks[0].instructions.iter().any(|inst| matches!(
                    inst,
                    Instruction::Alloca { .. }
                        | Instruction::Intrinsic {
                            dest_ptr: Some(_),
                            ..
                        }
                )),
                "{:?}",
                f.blocks[0].instructions
            );
        }
    }

    /// The register form is the x86-64 emitters' convention.  Everywhere else
    /// a call argument of this shape is an address and stays one.
    #[test]
    fn call_arguments_stay_addresses_without_register_operands() {
        let (mut f, _, table) = function_calling(16, direct(vector_call(vec![val(0)], 16)));
        assert_eq!(promote_function(&mut f, &table, false), 0);
        assert_eq!(call_args(&f), &[val(0)]);
    }

    /// Eight vectors ride in `%xmm0`..`%xmm7`.  The ninth is copied to the
    /// outgoing stack area from its ADDRESS, so its object stays in memory;
    /// the same object in a register position of another call would too
    /// (one refused mention keeps the alloca).
    #[test]
    fn ninth_vector_argument_keeps_its_address() {
        // Arguments 0..7 are some other object (value 30); the candidate is ninth.
        let mut args: Vec<Operand> = vec![val(30); 8];
        args.push(val(0));
        let (mut f, _, table) = function_calling(16, direct(vector_call(args.clone(), 16)));
        assert_eq!(promote_function(&mut f, &table, true), 0);
        assert_eq!(call_args(&f), args.as_slice());

        // In the eighth position it is a register argument.
        let mut args: Vec<Operand> = vec![val(30); 7];
        args.push(val(0));
        let (mut f, x, table) = function_calling(16, direct(vector_call(args, 16)));
        assert_eq!(promote_function(&mut f, &table, true), 1);
        assert_eq!(call_args(&f)[7], Operand::Value(x));
    }

    /// psABI 3.2.3: an unnamed `__m256` of a variadic call is MEMORY (the
    /// register save area has no room for the upper lanes); a named one, and
    /// an unnamed `__m128`, ride in a register.
    #[test]
    fn unnamed_wide_vector_of_a_variadic_call_keeps_its_address() {
        let variadic = |args: Vec<Operand>, bytes: usize, named: usize| {
            let mut info = vector_call(args, bytes);
            info.is_variadic = true;
            info.num_fixed_args = named;
            direct(info)
        };
        // f(named, ...): the candidate is the unnamed 32-byte argument.
        let (mut f, _, table) = function_calling(32, variadic(vec![val(30), val(0)], 32, 1));
        assert_eq!(promote_function(&mut f, &table, true), 0);
        assert_eq!(call_args(&f)[1], val(0));
        // The named 32-byte argument of the same call is a register argument.
        let (mut f, x, table) = function_calling(32, variadic(vec![val(0), val(30)], 32, 1));
        assert_eq!(promote_function(&mut f, &table, true), 1);
        assert_eq!(call_args(&f)[0], Operand::Value(x));
        // An unnamed 16-byte vector is a register argument as well.
        let (mut f, x, table) = function_calling(16, variadic(vec![val(30), val(0)], 16, 1));
        assert_eq!(promote_function(&mut f, &table, true), 1);
        assert_eq!(call_args(&f)[1], Operand::Value(x));
    }

    /// The buffer of a `%ymm0` result is argument 0 of the call in the IR and
    /// no argument at all in the ABI: the call WRITES it.
    #[test]
    fn hidden_vector_result_buffer_keeps_its_address() {
        let mut info = vector_call(vec![val(0), val(30)], 32);
        info.is_sret = true;
        info.ret_eightbyte_classes = vec![
            EightbyteClass::Sse,
            EightbyteClass::SseUp,
            EightbyteClass::SseUp,
            EightbyteClass::SseUp,
        ];
        info.struct_arg_sizes[0] = None;
        info.struct_arg_aligns[0] = None;
        info.struct_arg_classes[0] = Vec::new();
        let (mut f, _, table) = function_calling(32, direct(info));
        assert_eq!(promote_function(&mut f, &table, true), 0);
        assert_eq!(call_args(&f)[0], val(0));
    }

    /// Win64 passes a vector by reference, fastcall and regparm take argument
    /// paths of their own: the address is what the callee receives.
    #[test]
    fn other_conventions_keep_the_address() {
        let mut ms = vector_call(vec![val(0)], 16);
        ms.calling_convention = crate::common::types::CallingConvention::MicrosoftX64;
        let mut fastcall = vector_call(vec![val(0)], 16);
        fastcall.is_fastcall = true;
        let mut regparm = vector_call(vec![val(0)], 16);
        regparm.regparm = Some(3);
        for info in [ms, fastcall, regparm] {
            let (mut f, _, table) = function_calling(16, direct(info));
            assert_eq!(promote_function(&mut f, &table, true), 0);
            assert_eq!(call_args(&f), &[val(0)]);
        }
    }

    /// An object that is the CALLEE of an indirect call, or a scalar or
    /// pointer argument (no vector classes), is used as an address.
    #[test]
    fn callee_and_plain_pointer_uses_keep_the_address() {
        let (mut f, _, table) = function_calling(
            16,
            Instruction::CallIndirect {
                func_ptr: val(0),
                info: vector_call(vec![val(30)], 16),
            },
        );
        assert_eq!(promote_function(&mut f, &table, true), 0);

        let plain = CallInfo {
            args: vec![val(0)],
            arg_types: vec![IrType::Ptr],
            return_type: IrType::Void,
            num_fixed_args: 1,
            struct_arg_sizes: vec![None],
            struct_arg_aligns: vec![None],
            struct_arg_classes: vec![Vec::new()],
            struct_arg_fp_agg_classes: vec![None],
            struct_arg_is_f128_sse: vec![false],
            ..CallInfo::default()
        };
        let (mut f, _, table) = function_calling(16, direct(plain));
        assert_eq!(promote_function(&mut f, &table, true), 0);
        assert_eq!(call_args(&f), &[val(0)]);

        // An indirect call with the object as a register ARGUMENT promotes.
        let (mut f, x, table) = function_calling(
            16,
            Instruction::CallIndirect {
                func_ptr: val(31),
                info: vector_call(vec![val(0)], 16),
            },
        );
        assert_eq!(promote_function(&mut f, &table, true), 1);
        assert_eq!(call_args(&f), &[Operand::Value(x)]);
    }

    /// One object in a register position and in a stack position of the same
    /// call: the stack copy needs the address, so the object stays whole.
    #[test]
    fn one_refused_mention_keeps_every_mention() {
        let mut args: Vec<Operand> = vec![val(0)];
        args.extend(vec![val(30); 7]);
        args.push(val(0));
        let (mut f, _, table) = function_calling(16, direct(vector_call(args.clone(), 16)));
        assert_eq!(promote_function(&mut f, &table, true), 0);
        assert_eq!(call_args(&f), args.as_slice());
    }

    fn intr(dest: u32, op: IntrinsicOp, args: Vec<Operand>) -> Instruction {
        Instruction::Intrinsic {
            dest: Some(Value(dest)),
            op,
            dest_ptr: None,
            args,
        }
    }

    fn val(v: u32) -> Operand {
        Operand::Value(Value(v))
    }

    fn fold_ops(instructions: Vec<Instruction>) -> (usize, IrFunction) {
        crate::passes::vectorize::set_x86_simd_isa(true, false, false, true, false);
        let mut f = func_with_blocks(vec![block(
            0,
            instructions,
            Terminator::Return(Some(val(9))),
        )]);
        f.next_value_id = 20;
        let n = fold_zero_identities(&mut f);
        (n, f)
    }

    fn returned(f: &IrFunction) -> u32 {
        match &f.blocks[0].terminator {
            Terminator::Return(Some(Operand::Value(v))) => v.0,
            other => panic!("unexpected terminator {:?}", other),
        }
    }

    #[test]
    fn integer_zero_identities_fold_on_either_side() {
        use crate::ir::reexports::IrConst;
        let x = intr(
            1,
            IntrinsicOp::VecBroadcastI32x4,
            vec![Operand::Const(IrConst::I32(7))],
        );
        let z = intr(2, IntrinsicOp::VecZeroI32x4, vec![]);
        for (op, a, b) in [
            (IntrinsicOp::VecAddI32x4, 1, 2),
            (IntrinsicOp::VecAddI32x4, 2, 1),
            (IntrinsicOp::VecOrI32x4, 2, 1),
            (IntrinsicOp::VecXorI32x4, 1, 2),
            (IntrinsicOp::VecSubI32x4, 1, 2),
        ] {
            let (n, f) = fold_ops(vec![
                x.clone(),
                z.clone(),
                intr(9, op, vec![val(a), val(b)]),
            ]);
            assert_eq!(n, 1, "{:?}", op);
            assert_eq!(returned(&f), 1, "{:?}", op);
            assert_eq!(f.blocks[0].instructions.len(), 2, "{:?}", op);
        }
        // A chain resolves in one pass: ((x + 0) ^ 0) -> x.
        let (n, f) = fold_ops(vec![
            x.clone(),
            z.clone(),
            intr(3, IntrinsicOp::VecAddI32x4, vec![val(1), val(2)]),
            intr(9, IntrinsicOp::VecXorI32x4, vec![val(3), val(2)]),
        ]);
        assert_eq!(n, 2);
        assert_eq!(returned(&f), 1);
    }

    #[test]
    fn mask_and_or_select_idiom_becomes_a_byte_blend() {
        use crate::ir::reexports::IrConst;
        // The 32-byte families are AVX2.
        crate::passes::vectorize::set_x86_simd_isa(true, true, true, true, false);
        // m = a < b (compare); (m & x) | (~m & y) in mixed operand orders.
        let base =
            |xor_args: Vec<Operand>, and1: Vec<Operand>, and2: Vec<Operand>, or: Vec<Operand>| {
                vec![
                    intr(
                        1,
                        IntrinsicOp::VecCmpI32x8,
                        vec![val(10), val(11), Operand::Const(IrConst::I64(1))],
                    ),
                    intr(
                        2,
                        IntrinsicOp::VecBroadcastI32x8,
                        vec![Operand::Const(IrConst::I32(-1))],
                    ),
                    intr(3, IntrinsicOp::VecXorI32x8, xor_args),
                    intr(4, IntrinsicOp::VecAndI32x8, and1),
                    intr(5, IntrinsicOp::VecAndI32x8, and2),
                    intr(9, IntrinsicOp::VecOrI32x8, or),
                ]
            };
        for (xa, a1, a2, o) in [
            (
                vec![val(1), val(2)],
                vec![val(1), val(12)],
                vec![val(3), val(13)],
                vec![val(4), val(5)],
            ),
            (
                vec![val(2), val(1)],
                vec![val(12), val(1)],
                vec![val(13), val(3)],
                vec![val(5), val(4)],
            ),
        ] {
            let mut f = func_with_blocks(vec![block(
                0,
                base(xa, a1, a2, o),
                Terminator::Return(Some(val(9))),
            )]);
            f.next_value_id = 20;
            assert_eq!(fold_select_idioms(&mut f), 1);
            let last = f.blocks[0].instructions.last().unwrap();
            match last {
                Instruction::Intrinsic { op, args, .. } => {
                    assert_eq!(*op, IntrinsicOp::VecBlendvI8x32);
                    // blendv(false = y, true = x, mask).
                    assert_eq!(args, &vec![val(13), val(12), val(1)]);
                }
                other => panic!("unexpected {:?}", other),
            }
        }
        // A mask that is not a compare result (payload bits) is kept.
        let mut f = func_with_blocks(vec![block(
            0,
            vec![
                intr(1, IntrinsicOp::VecAddI32x8, vec![val(10), val(11)]),
                intr(
                    2,
                    IntrinsicOp::VecBroadcastI32x8,
                    vec![Operand::Const(IrConst::I32(-1))],
                ),
                intr(3, IntrinsicOp::VecXorI32x8, vec![val(1), val(2)]),
                intr(4, IntrinsicOp::VecAndI32x8, vec![val(1), val(12)]),
                intr(5, IntrinsicOp::VecAndI32x8, vec![val(3), val(13)]),
                intr(9, IntrinsicOp::VecOrI32x8, vec![val(4), val(5)]),
            ],
            Terminator::Return(Some(val(9))),
        )]);
        f.next_value_id = 20;
        assert_eq!(fold_select_idioms(&mut f), 0);
        crate::passes::vectorize::set_x86_simd_isa(true, false, false, true, false);
    }

    #[test]
    fn zero_minus_x_and_fp_and_nonzero_broadcasts_are_kept() {
        use crate::ir::reexports::IrConst;
        let x = intr(
            1,
            IntrinsicOp::VecBroadcastI32x4,
            vec![Operand::Const(IrConst::I32(7))],
        );
        let z = intr(2, IntrinsicOp::VecZeroI32x4, vec![]);
        // 0 - x is a negation, not an identity.
        let (n, f) = fold_ops(vec![
            x.clone(),
            z.clone(),
            intr(9, IntrinsicOp::VecSubI32x4, vec![val(2), val(1)]),
        ]);
        assert_eq!(n, 0);
        assert_eq!(f.blocks[0].instructions.len(), 3);
        // x + 0.0 is not an identity for -0.0.
        let (n, _) = fold_ops(vec![
            intr(
                1,
                IntrinsicOp::VecBroadcastF32x4,
                vec![Operand::Const(IrConst::F32(1.0))],
            ),
            intr(2, IntrinsicOp::VecZeroF32x4, vec![]),
            intr(9, IntrinsicOp::VecAddF32x4, vec![val(1), val(2)]),
        ]);
        assert_eq!(n, 0);
        // The byte family's zero IS its broadcast: only constant 0 counts.
        let (n, _) = fold_ops(vec![
            intr(
                1,
                IntrinsicOp::VecBroadcastI8x16,
                vec![Operand::Const(IrConst::I8(5))],
            ),
            intr(
                2,
                IntrinsicOp::VecBroadcastI8x16,
                vec![Operand::Const(IrConst::I8(3))],
            ),
            intr(9, IntrinsicOp::VecXorI8x16, vec![val(1), val(2)]),
        ]);
        assert_eq!(n, 0);
        let (n, f) = fold_ops(vec![
            intr(
                1,
                IntrinsicOp::VecBroadcastI8x16,
                vec![Operand::Const(IrConst::I8(5))],
            ),
            intr(
                2,
                IntrinsicOp::VecBroadcastI8x16,
                vec![Operand::Const(IrConst::I8(0))],
            ),
            intr(9, IntrinsicOp::VecXorI8x16, vec![val(1), val(2)]),
        ]);
        assert_eq!(n, 1);
        assert_eq!(returned(&f), 1);
    }

    fn avx2_family_table() -> FxHashMap<IntrinsicOp, Family> {
        let mut table = FxHashMap::default();
        let f32x8 = Family {
            load: IntrinsicOp::VecLoadF32x8,
            store: IntrinsicOp::VecStoreF32x8,
            zero: IntrinsicOp::VecZeroF32x8,
            lane_ty: IrType::F32,
            bytes: 32,
        };
        table.insert(f32x8.load, f32x8);
        table.insert(f32x8.store, f32x8);
        let f32x4 = Family {
            load: IntrinsicOp::VecLoadF32x4,
            store: IntrinsicOp::VecStoreF32x4,
            zero: IntrinsicOp::VecZeroF32x4,
            lane_ty: IrType::F32,
            bytes: 16,
        };
        table.insert(f32x4.load, f32x4);
        table.insert(f32x4.store, f32x4);
        table
    }

    #[test]
    fn in_place_read_and_def_accumulator_promotes() {
        let mut f = IrFunction::new("acc_inplace".into(), IrType::I32, vec![], false);
        f.blocks.push(block(
            0,
            vec![
                Instruction::Alloca {
                    dest: Value(1),
                    size: 32,
                    ty: IrType::Ptr,
                    align: 32,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Alloca {
                    dest: Value(2),
                    size: 32,
                    ty: IrType::Ptr,
                    align: 32,
                    volatile: false,
                    semantic_volatile: false,
                },
                // Init acc = Setzero256; update acc = Paddd256(acc, x); read via Pmovmskb256.
                Instruction::Intrinsic {
                    dest: Some(Value(10)),
                    op: IntrinsicOp::Setzero256,
                    dest_ptr: Some(Value(1)),
                    args: vec![],
                },
                Instruction::Intrinsic {
                    dest: Some(Value(11)),
                    op: IntrinsicOp::Paddd256,
                    dest_ptr: Some(Value(1)),
                    args: vec![val(1), val(2)],
                },
                Instruction::Intrinsic {
                    dest: Some(Value(12)),
                    op: IntrinsicOp::Pmovmskb256,
                    dest_ptr: None,
                    args: vec![val(1)],
                },
            ],
            Terminator::Return(Some(val(12))),
        ));
        f.param_alloca_values.push(Value(2));
        f.next_value_id = 20;
        let table = avx2_family_table();
        let promoted = promote_function(&mut f, &table, true);
        assert_eq!(promoted, 2);
        // `acc`'s alloca (1) is deleted; Paddd256 reads Value(10) directly and has dest_ptr = None.
        assert!(
            !f.blocks[0]
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Alloca { dest, .. } if dest.0 == 1))
        );
        let padd = f.blocks[0]
            .instructions
            .iter()
            .find(|i| {
                matches!(
                    i,
                    Instruction::Intrinsic {
                        op: IntrinsicOp::Paddd256,
                        ..
                    }
                )
            })
            .expect("Paddd256 present");
        match padd {
            Instruction::Intrinsic { dest_ptr, args, .. } => {
                assert!(dest_ptr.is_none());
                assert_eq!(args[0], val(10));
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn memcpy_copy_bridging_promotes_both_and_deletes_memcpy() {
        let mut f = IrFunction::new("copy_bridge".into(), IrType::I32, vec![], false);
        f.blocks.push(block(
            0,
            vec![
                Instruction::Alloca {
                    dest: Value(1),
                    size: 32,
                    ty: IrType::Ptr,
                    align: 32,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Alloca {
                    dest: Value(2),
                    size: 32,
                    ty: IrType::Ptr,
                    align: 32,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Alloca {
                    dest: Value(3),
                    size: 32,
                    ty: IrType::Ptr,
                    align: 32,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Intrinsic {
                    dest: Some(Value(10)),
                    op: IntrinsicOp::Paddd256,
                    dest_ptr: Some(Value(2)),
                    args: vec![val(1), val(1)],
                },
                Instruction::Memcpy {
                    dest: Value(3),
                    src: Value(2),
                    size: 32,
                },
                Instruction::Intrinsic {
                    dest: Some(Value(11)),
                    op: IntrinsicOp::MovemaskPs256,
                    dest_ptr: None,
                    args: vec![val(3)],
                },
            ],
            Terminator::Return(Some(val(11))),
        ));
        f.param_alloca_values.push(Value(1));
        f.next_value_id = 20;
        let table = avx2_family_table();
        let promoted = promote_function(&mut f, &table, true);
        assert_eq!(promoted, 3);
        assert!(
            !f.blocks[0]
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Memcpy { .. }))
        );
        let mm = f.blocks[0]
            .instructions
            .iter()
            .find(|i| {
                matches!(
                    i,
                    Instruction::Intrinsic {
                        op: IntrinsicOp::MovemaskPs256,
                        ..
                    }
                )
            })
            .expect("MovemaskPs256 present");
        match mm {
            Instruction::Intrinsic { args, .. } => assert_eq!(args[0], val(10)),
            _ => unreachable!(),
        }
    }

    #[test]
    fn memcpy_to_memory_rewrites_to_vec_store_and_dead_copy_stays() {
        // Case 1: promoted src copied into an unpromoted pointer -> VecStore*.
        let mut f = IrFunction::new("copy_to_mem".into(), IrType::Void, vec![], false);
        f.blocks.push(block(
            0,
            vec![
                Instruction::Alloca {
                    dest: Value(1),
                    size: 32,
                    ty: IrType::Ptr,
                    align: 32,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Alloca {
                    dest: Value(2),
                    size: 32,
                    ty: IrType::Ptr,
                    align: 32,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Intrinsic {
                    dest: Some(Value(10)),
                    op: IntrinsicOp::Paddd256,
                    dest_ptr: Some(Value(2)),
                    args: vec![val(1), val(1)],
                },
                Instruction::Memcpy {
                    dest: Value(99),
                    src: Value(2),
                    size: 32,
                },
            ],
            Terminator::Return(None),
        ));
        f.param_alloca_values.push(Value(1));
        f.next_value_id = 100;
        let table = avx2_family_table();
        assert_eq!(promote_function(&mut f, &table, true), 2);
        assert!(
            !f.blocks[0]
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Memcpy { .. }))
        );
        assert!(f.blocks[0].instructions.iter().any(|i| matches!(
            i,
            Instruction::Intrinsic {
                dest_ptr: Some(Value(99)),
                args,
                ..
            } if args.first() == Some(&val(10))
        )));

        // Case 2: dead copy chain (`a` copied to unread `b`) must NOT promote
        // `a` so no zero-use register-result value is orphaned.
        let mut dead = IrFunction::new("dead_copy".into(), IrType::Void, vec![], false);
        dead.blocks.push(block(
            0,
            vec![
                Instruction::Alloca {
                    dest: Value(1),
                    size: 32,
                    ty: IrType::Ptr,
                    align: 32,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Alloca {
                    dest: Value(2),
                    size: 32,
                    ty: IrType::Ptr,
                    align: 32,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Alloca {
                    dest: Value(3),
                    size: 32,
                    ty: IrType::Ptr,
                    align: 32,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Intrinsic {
                    dest: Some(Value(10)),
                    op: IntrinsicOp::Paddd256,
                    dest_ptr: Some(Value(2)),
                    args: vec![val(1), val(1)],
                },
                Instruction::Memcpy {
                    dest: Value(3),
                    src: Value(2),
                    size: 32,
                },
            ],
            Terminator::Return(None),
        ));
        dead.param_alloca_values.push(Value(1));
        dead.next_value_id = 20;
        assert_eq!(promote_function(&mut dead, &table, true), 1); // only param 1, not 2 or 3
        assert!(
            dead.blocks[0]
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Memcpy { .. }))
        );
    }

    #[test]
    fn sse1_only_family_table_excludes_sse2_integer_and_f64_families() {
        crate::passes::vectorize::set_x86_simd_isa(true, false, false, true, false);
        let sse1_only = family_table_for(false);
        assert!(sse1_only.contains_key(&IntrinsicOp::VecLoadF32x4));
        assert!(sse1_only.contains_key(&IntrinsicOp::VecStoreF32x4));
        assert!(!sse1_only.contains_key(&IntrinsicOp::VecLoadI32x4));
        assert!(!sse1_only.contains_key(&IntrinsicOp::VecLoadI64x2));
        assert!(!sse1_only.contains_key(&IntrinsicOp::VecLoadF64x2));
        assert!(!sse1_only.contains_key(&IntrinsicOp::VecLoadF32x8));
    }
}
