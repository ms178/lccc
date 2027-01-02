//! Module, function, and instruction generation dispatch.
//!
//! Arch-independent entry points (`generate_module` / `generate_function` /
//! `generate_instruction` / `generate_terminator`) that drive `ArchCodegen`.
//!
//! Addressing-mode contract
//! ------------------------
//! A pointer producer (GEP / `Add` / `Sub` / copy-of-those) may be *skipped*
//! only when every later Load/Store of that dest is guaranteed to fold, or
//! when `generate_load`/`generate_store` can rematerialize it. The skip set
//! is `state.folded_gep_values`. Hitting a folded dest on the generic path
//! without rematerializing is a miscompile (use of an uncomputed pointer).

use super::common;
use super::liveness::{
    for_each_operand_in_instruction, for_each_operand_in_terminator,
    for_each_value_use_in_instruction,
};
use super::traits::ArchCodegen;
use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::source::{SourceManager, Span};
use crate::common::types::{AddressSpace, IrType};
use crate::ir::reexports::{
    BasicBlock, BlockId, CallInfo, GlobalInit, Instruction, IrBinOp, IrCmpOp, IrConst, IrFunction,
    IrModule, Operand, Terminator, Value,
};
use std::collections::hash_map::Entry;
use std::sync::OnceLock;

/// Sibling-call kill switch (`CCC_NO_SIBCALL=1`), resolved once per
/// process like the other `CCC_NO_*` switches: the generation driver reads
/// it once per function through `sibcall_enabled`, never per site, keeping
/// the environment-hygiene contract (one read per translation unit).
static SIBCALL_DISABLED: OnceLock<bool> = OnceLock::new();

/// The driver's `-f[no-]optimize-sibling-calls` request.  GCC defaults the
/// conversion ON at `-O2` and above and lets the option withdraw it, so the
/// default here is `true` and the driver records every invocation's answer
/// before lowering runs (the same process-global contract `set_char_unsigned`
/// uses: one target and one option set per driver process, re-recorded per
/// compilation so a flag cannot leak into the next one).
///
/// This is a *user-facing option*, not a debugging switch: the Linux kernel
/// passes `-fno-optimize-sibling-calls` in every translation unit, because a
/// tail `jmp` destroys the caller's frame and with it frame-pointer
/// unwinding, ftrace function-graph and objtool's ORC/CFI expectations.
/// Accepting the spelling while performing the conversion anyway is the
/// option-effect ledger's failure state, not a compatibility no-op.
static SIBCALL_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Record the invocation's `-f[no-]optimize-sibling-calls` answer.  Called
/// once by the driver before any lowering, next to the other per-invocation
/// process globals.
pub fn set_sibling_calls_requested(enabled: bool) {
    SIBCALL_REQUESTED.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the invocation asked for sibling calls at all.  The IR rewrite
/// that enables them (`backend::ret_dup`) must consult the same answer as
/// the backend that emits them, or the two halves disagree about a
/// conversion that is then only half withdrawn.
pub(crate) fn sibling_calls_requested() -> bool {
    SIBCALL_REQUESTED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether the sibling-call conversion may run for this invocation: the user
/// asked for it *and* the `CCC_NO_SIBCALL` kill switch is not set.  Both the
/// generation driver and the driver-side `ret_dup` rewrite go through this
/// single answer, so the option and the kill switch cannot disagree.
pub(crate) fn sibcall_conversion_enabled() -> bool {
    sibcall_enabled()
}

fn sibcall_enabled() -> bool {
    sibling_calls_requested()
        && !*SIBCALL_DISABLED.get_or_init(|| std::env::var_os("CCC_NO_SIBCALL").is_some())
}

/// GCC condition-code suffix of a single-output `=@cc<suffix>` constraint.
///
/// `None` for every other constraint shape, so callers cannot accidentally
/// treat an ordinary register output as a flag output.
fn asm_cc_output_suffix(
    constraint: &str,
) -> Option<&'static crate::common::asm_constraints::CondCode> {
    let suffix = constraint
        .trim_start_matches(['=', '+', '&', '%'])
        .strip_prefix("@cc")?;
    crate::common::asm_constraints::cond_code(suffix)
}

/// Identify the deliberately narrow case where an asm-goto condition-code
/// output is read only by immediate boolean branches. When the output object
/// has no other IR access, its setcc/store can be omitted; x86 flag-preserving
/// edge code lets each branch consume the original flags. Ambiguous CFG
/// predecessors, volatile reads, address escapes, or any extra value use fail
/// closed to ordinary output materialization and load-and-branch code.
///
/// Cost, measured in work rather than guessed: a function whose inline asm
/// never produces a single-output `@cc` result returns after one scan of its
/// asm instructions -- no CFG is built, nothing is allocated -- so ordinary
/// translation units pay nothing. The certification itself walks each
/// instruction's operand list exactly once through the allocation-free
/// liveness visitors, instead of materialising a `Vec` of used values per
/// instruction per output object.
fn collect_asm_goto_cc_branch_values(
    func: &IrFunction,
) -> (FxHashMap<u32, String>, FxHashSet<u32>, FxHashSet<BlockId>) {
    let nothing = || {
        (
            FxHashMap::default(),
            FxHashSet::default(),
            FxHashSet::default(),
        )
    };
    if func.blocks.is_empty() {
        return nothing();
    }

    // Pass 1 (cheap): the objects that receive a condition-code output from an
    // asm-goto with exactly one output. No other shape is certifiable.
    let mut cc_output_ptrs: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            let Instruction::InlineAsm {
                outputs,
                goto_labels,
                ..
            } = inst
            else {
                continue;
            };
            if goto_labels.is_empty() || outputs.len() != 1 {
                continue;
            }
            if asm_cc_output_suffix(&outputs[0].0).is_some() {
                cc_output_ptrs.insert(outputs[0].1.0);
            }
        }
    }
    if cc_output_ptrs.is_empty() {
        return nothing();
    }
    // Object id -> verdict slot, so every later scan is O(1) per operand.
    let ptr_slot: FxHashMap<u32, usize> = cc_output_ptrs
        .iter()
        .enumerate()
        .map(|(slot, &ptr)| (ptr, slot))
        .collect();

    // Pass 2: value use counts and asm-goto edge counts.
    let mut use_counts: FxHashMap<u32, u32> = FxHashMap::default();
    let mut asm_edge_counts: FxHashMap<crate::ir::reexports::BlockId, u32> = FxHashMap::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            for_each_operand_in_instruction(inst, |op| {
                if let Operand::Value(value) = op {
                    *use_counts.entry(value.0).or_insert(0) += 1;
                }
            });
            if let Instruction::InlineAsm { goto_labels, .. } = inst {
                for (_, label) in goto_labels {
                    *asm_edge_counts.entry(*label).or_insert(0) += 1;
                }
            }
        }
        for_each_operand_in_terminator(&block.terminator, |op| {
            if let Operand::Value(value) = op {
                *use_counts.entry(value.0).or_insert(0) += 1;
            }
        });
    }

    let label_to_idx = crate::ir::analysis::build_label_map(func);
    let (preds, _) = crate::ir::analysis::build_cfg(func, &label_to_idx);
    let mut fallthrough_fusions: FxHashMap<u32, String> = FxHashMap::default();
    let mut certified_dests: FxHashSet<u32> = FxHashSet::default();
    // Blocks whose CondBranch the backend fuses, keyed by the block label:
    // the fall-through block of an asm goto, or the label target.
    let mut fused_blocks: FxHashSet<BlockId> = FxHashSet::default();
    let mut label_fusions: Vec<(u32, &'static str, u32, BlockId)> = Vec::new();
    let mut target_edges: Vec<(usize, BlockId, u32, &'static str)> = Vec::new();

    for (source_idx, block) in func.blocks.iter().enumerate() {
        for (inst_idx, inst) in block.instructions.iter().enumerate() {
            let Instruction::InlineAsm {
                outputs,
                goto_labels,
                ..
            } = inst
            else {
                continue;
            };
            if outputs.len() != 1 || goto_labels.is_empty() {
                continue;
            }
            let (constraint, output_ptr, _) = &outputs[0];
            let Some(entry) = asm_cc_output_suffix(constraint) else {
                continue;
            };
            let jcc = entry.jcc;
            for (_, target) in goto_labels {
                target_edges.push((source_idx, *target, output_ptr.0, jcc));
            }

            // Fall-through edge.  The asm goto ends its block, so the branch
            // is the block it falls through into: nothing but the load of the
            // output, feeding that block's CondBranch, and no other way in --
            // neither another predecessor nor an asm-goto label, which would
            // arrive with flags of its own.  Between the template and the
            // fused test then stand the store of the output (a `setcc`), a
            // jump at most, and a label: none of them writes a flag.
            if inst_idx + 1 != block.instructions.len() {
                continue;
            }
            let Terminator::Branch(fallthrough) = &block.terminator else {
                continue;
            };
            let Some(&fall_idx) = label_to_idx.get(fallthrough) else {
                continue;
            };
            let predecessors = preds.row(fall_idx);
            if asm_edge_counts.contains_key(fallthrough)
                || predecessors.len() != 1
                || predecessors[0] as usize != source_idx
            {
                continue;
            }
            let fall_block = &func.blocks[fall_idx];
            if let (
                [
                    Instruction::Load {
                        dest,
                        ptr,
                        ty,
                        volatile: false,
                        ..
                    },
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(branch_value),
                    ..
                },
            ) = (fall_block.instructions.as_slice(), &fall_block.terminator)
            {
                if *ptr == *output_ptr
                    && matches!(*ty, IrType::I8 | IrType::U8)
                    && *branch_value == *dest
                    && use_counts.get(&dest.0) == Some(&1)
                {
                    fallthrough_fusions.insert(dest.0, jcc.to_string());
                    certified_dests.insert(dest.0);
                    fused_blocks.insert(fall_block.label);
                }
            }
        }
    }

    // A label-edge branch may reuse flags only when this asm-goto is its sole
    // possible asm predecessor AND the target has exactly that one CFG
    // predecessor. This rejects multiple asm sites to one label and ordinary
    // C gotos that would arrive with unrelated condition flags.
    for (source_idx, target, output_ptr, cc) in target_edges {
        if asm_edge_counts.get(&target) != Some(&1) {
            continue;
        }
        let Some(&target_idx) = label_to_idx.get(&target) else {
            continue;
        };
        let predecessors = preds.row(target_idx);
        if predecessors.len() != 1 || predecessors[0] as usize != source_idx {
            continue;
        }
        let target_block = &func.blocks[target_idx];
        let first = target_block
            .instructions
            .iter()
            .find(|inst| !matches!(inst, Instruction::Phi { .. }));
        if let (
            Some(Instruction::Load {
                dest,
                ptr,
                ty,
                volatile: false,
                ..
            }),
            Terminator::CondBranch {
                cond: Operand::Value(branch_value),
                ..
            },
        ) = (first, &target_block.terminator)
        {
            if ptr.0 == output_ptr
                && matches!(*ty, IrType::I8 | IrType::U8)
                && *branch_value == *dest
                && use_counts.get(&dest.0) == Some(&1)
            {
                label_fusions.push((dest.0, cc, output_ptr, target_block.label));
                certified_dests.insert(dest.0);
            }
        }
    }

    // Suppress the setcc and output stores only if every IR access to this
    // output object is one of the certified branch loads. Any address escape,
    // extra read/write, volatile access, or second asm output keeps the normal
    // output materialization path.
    let mut verdicts = vec![(0u32, 0u32, true); ptr_slot.len()];
    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                Instruction::InlineAsm {
                    outputs, inputs, ..
                } => {
                    for (_, ptr, _) in outputs {
                        if let Some(&slot) = ptr_slot.get(&ptr.0) {
                            verdicts[slot].0 += 1;
                        }
                    }
                    for (_, op, _) in inputs {
                        if let Operand::Value(value) = op {
                            if let Some(&slot) = ptr_slot.get(&value.0) {
                                verdicts[slot].2 = false;
                            }
                        }
                    }
                }
                Instruction::Load {
                    dest,
                    ptr,
                    volatile,
                    ..
                } => {
                    if let Some(&slot) = ptr_slot.get(&ptr.0) {
                        if *volatile || !certified_dests.contains(&dest.0) {
                            verdicts[slot].2 = false;
                        } else {
                            verdicts[slot].1 += 1;
                        }
                    }
                }
                _ => for_each_operand_in_instruction(inst, |op| {
                    if let Operand::Value(value) = op {
                        if let Some(&slot) = ptr_slot.get(&value.0) {
                            verdicts[slot].2 = false;
                        }
                    }
                }),
            }
        }
        for_each_operand_in_terminator(&block.terminator, |op| {
            if let Operand::Value(value) = op {
                if let Some(&slot) = ptr_slot.get(&value.0) {
                    verdicts[slot].2 = false;
                }
            }
        });
    }
    let mut elidable_output_ptrs: FxHashSet<u32> = FxHashSet::default();
    for (&output_ptr, &slot) in &ptr_slot {
        let (output_defs, branch_loads, safe) = verdicts[slot];
        if safe && output_defs == 1 && branch_loads > 0 {
            elidable_output_ptrs.insert(output_ptr);
        }
    }

    // Keep every fall-through fusion: its load is the only instruction of the
    // block the asm goto falls through into and the branch is that block's
    // terminator, so no instruction at all can sit between the template's
    // flags and the fused test. Keep a label-edge fusion
    // only when the output object carries no store anywhere; otherwise the
    // synthetic edge block materialises outputs and transfers control, and the
    // fused branch would consume flags produced by that path rather than by the
    // template. Gating here makes the "store preserves EFLAGS" property
    // unnecessary instead of merely true today, so teaching
    // `store_output_from_reg` a flag-writing fixup cannot silently break it.
    let mut result = fallthrough_fusions;
    for (dest, cc, output_ptr, label) in label_fusions {
        if elidable_output_ptrs.contains(&output_ptr) {
            result.insert(dest, cc.to_string());
            fused_blocks.insert(label);
        }
    }
    (result, elidable_output_ptrs, fused_blocks)
}

/// The blocks whose conditional branch the x86-64 backend fuses with an asm
/// goto's own flags (`@cc` output), by block label.
///
/// This is the backend's certification, not a looser approximation of it: the
/// same analysis decides the fusion at emission, so a pass that must not
/// convert such a branch (a select would store the flag through the output
/// object and reload it) asks this function rather than re-deriving the shape.
/// Only the x86-64 backend fuses these branches (`supports_asm_cc_branch_fusion`),
/// so other targets get an empty set and keep their conversions.
pub(crate) fn asm_goto_fused_branch_blocks(func: &IrFunction) -> FxHashSet<BlockId> {
    collect_asm_goto_cc_branch_values(func).2
}

/// Per-site sibling-call shape (TODO-3 / §5b): the block's LAST
/// instruction is a call whose dest is returned verbatim by the block's
/// `Return` terminator with no other use anywhere in the function
/// (`use_counts[v] == 1`: the Return itself), or a void call under
/// `Return(None)`. Anything else — a non-call tail, a result used
/// elsewhere, a different value returned, a constant returned — is a
/// miss, never a guess. The returned hint carries the instruction index;
/// a result id is not a call-site identity (void calls all have `None`).
pub(crate) fn sibcall_block_hint(
    block: &BasicBlock,
    use_counts: &FxHashMap<u32, u8>,
) -> Option<crate::backend::state::SibcallHint> {
    use crate::backend::state::SibcallHint;
    let instruction_index = block.instructions.len().checked_sub(1)?;
    let last = &block.instructions[instruction_index];
    // A returns-twice callee needs this function's frame on every return.
    // Handing its second return directly to our caller bypasses that
    // contract, so even an otherwise exact tail shape stays a normal call.
    if crate::backend::liveness::is_returns_twice_call(last) {
        return None;
    }
    let dest = match last {
        Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } => info.dest,
        _ => return vector_result_tail_hint(block, use_counts),
    };
    let hint = || {
        Some(SibcallHint {
            instruction_index,
            skips_result_reload: false,
        })
    };
    match (dest, &block.terminator) {
        (Some(v), Terminator::Return(Some(Operand::Value(w)))) if *w == v => {
            // Single-use: the value's one use anywhere is this Return.
            if use_counts.get(&v.0).copied() == Some(1) {
                hint()
            } else {
                None
            }
        }
        // Void forwarder with a discarded result: `int f(void) { puts(s); }`
        // lowers to `Call puts (dest Some(v))` + `Return(None)` — the
        // result is dead (count == 0), so the tail callee's exit is ours
        // and its %eax is ignored by our void contract. A result with any
        // other use, or a different value returned, stays refused.
        (Some(v), Terminator::Return(None)) if use_counts.get(&v.0).copied().unwrap_or(0) == 0 => {
            hint()
        }
        // Void forwarder: nothing to materialise, nothing to protect.
        (None, Terminator::Return(None)) => hint(),
        _ => None,
    }
}

/// The sibling-call shape of `return h(a, b);` when `h` returns a vector in
/// `%ymm0`/`%zmm0`.
///
/// The IR has no value wide enough to be such a result, so the call hands
/// over a buffer and the caller reads it back:
///
/// ```text
///   call h(%buf, a, b)        ; argument 0 in the IR, no argument in the ABI:
///                             ; the CALLER stores `%ymm0` through it
///   %v = VecLoad(%buf, 0)     ; ... and loads what it stored
///   Return(%v)                ; ... into `%ymm0`
/// ```
///
/// which is the callee's `%ymm0` handed to this function's caller by way of
/// 32 bytes of stack.  The block matches when the call is its last
/// instruction but one, the last is a whole-register load of exactly the
/// result from the buffer, the block returns that load, and nothing else
/// reads any of the three: the buffer is named by the call and the load
/// only, the load by the `Return` only, and the call's own IR result (the
/// buffer's address) by nothing.  A returns-twice callee is refused as in
/// the plain shape.
///
/// Only the 256-bit result has whole-register `VecLoad` families; a 512-bit
/// result is read back through another shape and is not matched.
fn vector_result_tail_hint(
    block: &BasicBlock,
    use_counts: &FxHashMap<u32, u8>,
) -> Option<crate::backend::state::SibcallHint> {
    use crate::ir::intrinsics::IntrinsicOp as O;
    let instruction_index = block.instructions.len().checked_sub(2)?;
    let call = &block.instructions[instruction_index];
    if crate::backend::liveness::is_returns_twice_call(call) {
        return None;
    }
    let (Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. }) = call else {
        return None;
    };
    let bytes = crate::backend::call_abi::hidden_vector_return_bytes(
        info.is_sret,
        &info.ret_eightbyte_classes,
    )?;
    let Some(Operand::Value(buffer)) = info.args.first() else {
        return None;
    };
    let Instruction::Intrinsic {
        dest: Some(reload),
        op,
        dest_ptr: None,
        args,
    } = &block.instructions[instruction_index + 1]
    else {
        return None;
    };
    let whole_result = bytes == 32
        && matches!(
            op,
            O::VecLoadF32x8
                | O::VecLoadF64x4
                | O::VecLoadI32x8
                | O::VecLoadI64x4
                | O::VecLoadI16x16
                | O::VecLoadI8x32
        );
    let from_buffer = matches!(
        args.as_slice(),
        [Operand::Value(p), Operand::Const(offset)] if p == buffer && offset.to_i64() == Some(0)
    );
    let returned = matches!(
        &block.terminator,
        Terminator::Return(Some(Operand::Value(v))) if v == reload
    );
    let uses = |id: u32| use_counts.get(&id).copied().unwrap_or(0);
    (whole_result
        && from_buffer
        && returned
        && uses(reload.0) == 1
        && uses(buffer.0) == 2
        && info.dest.is_none_or(|d| uses(d.0) == 0))
    .then_some(crate::backend::state::SibcallHint {
        instruction_index,
        skips_result_reload: true,
    })
}

/// Sibling-call site analysis, part 1 (see the call site in
/// `generate_function`): the function-level guards and the whole-function
/// use counts `sibcall_block_hint` needs, or `None` when no site of `func`
/// may convert. Shared with the x86-64 frame planner
/// (`calculate_stack_space_impl`), which must predict every conversion
/// exactly: a predicted sibling call that is emitted as a real `call`
/// would run on a frame without the call-alignment pad.
pub(crate) fn sibcall_function_use_counts(
    func: &IrFunction,
    incoming_byval_slots: &FxHashMap<u32, crate::backend::state::StackSlot>,
) -> Option<FxHashMap<u32, u8>> {
    if !sibcall_enabled() {
        return None;
    }
    let mut sibcall_use_counts: FxHashMap<u32, u8> = FxHashMap::default();
    for b in &func.blocks {
        for inst in &b.instructions {
            for id in inst.used_values() {
                let entry = sibcall_use_counts.entry(id).or_insert(0);
                *entry = entry.saturating_add(1);
            }
        }
        for id in b.terminator.used_values() {
            let entry = sibcall_use_counts.entry(id).or_insert(0);
            *entry = entry.saturating_add(1);
        }
    }
    let refused = func.blocks.iter().any(|b| {
        b.instructions.iter().any(|inst| match inst {
            // Dynamic stack allocation: memory below %rsp, and the
            // epilogue would hand the tail callee unowned stack.
            Instruction::DynAlloca { .. } => true,
            // Inline asm: unbounded stack expectations.
            Instruction::InlineAsm { .. } => true,
            _ => false,
        })
    });
    if refused {
        return None;
    }
    // The address of a LOCAL object could reach the tail callee, which runs
    // on the stack that held it.  A local that is only ever accessed -- a
    // parameter that is read, a variable that is assigned and loaded, the
    // stack object a vector waits in between two operations -- has no
    // address anyone else holds, and the frame can go.  Checked incoming
    // MEMORY parameter homes are different again: their storage belongs to
    // the caller's argument area and remains above the tail callee's frame
    // after our epilogue, so their address may go anywhere.
    if crate::backend::local_escape::local_address_escapes(func, |id| {
        incoming_byval_slots.contains_key(&id)
    }) {
        return None;
    }
    Some(sibcall_use_counts)
}

/// GEP/`Add`/`Sub` with a constant offset foldable into a Load/Store.
#[derive(Debug, Clone, Copy)]
pub(super) struct GepFoldInfo {
    /// Ultimate base (after const-chain composition).
    pub(super) base: Value,
    /// Signed byte displacement, guaranteed to fit in `i32`.
    pub(super) offset: i64,
}

/// `GEP(base, idx<<shift)` foldable into `[base, index, lsl #shift]`.
#[derive(Debug, Clone)]
pub(crate) struct IndexedGepInfo {
    pub(super) base: Value,
    pub(super) index: Value,
    /// IR type of the post-peel index root. Indexed emitters must materialise
    /// the index at this type's defined form before it reaches the address
    /// (x86-64 `ensure_sib_index_form`; the i686 mirror
    /// `extend_sib_index_form`), because the peel drops intermediate widening
    /// casts: `p[(int16_t)(i * 2)]` roots at `I16` while the producing
    /// instruction only maintains that value's low 16 bits. Seeded from
    /// `compute_value_type_map`; absent (unprovable) types default to `I64`,
    /// the map's conservative wide default.
    pub(crate) index_ty: IrType,
    /// Log2 scale in `0..=3`.
    pub(super) shift: u8,
    /// Constant byte displacement from `add(iv, const)` peeling
    /// (PF-06): allows `4(%base, %iv, 4)` for `a[j+1]` instead of
    /// materialising `(j+1)*4` as a separate LEA. Zero for plain
    /// `iv * elem_size` GEPs.
    pub(super) disp: i64,
    /// Original GEP offset operand, used to rematerialize if the backend
    /// refuses the indexed encoding after the GEP was skipped.
    pub(super) orig_offset: Value,
    /// Access types of the Load/Store consumers of this GEP (collected in
    /// [`build_indexed_gep_map`]).  Part of the can-fold/emitter agreement
    /// contract: the fold is only *guaranteed* when the backend's indexed
    /// emitter accepts EVERY consumer's access shape, so the skip and
    /// dead-offset-producer decisions must consult the backend via
    /// [`ArchCodegen::indexed_fold_ok`] instead of assuming a uniform
    /// "any scalar type" capability.
    pub(crate) access_tys: Vec<IrType>,
    /// True when any consumer is a Store.  Stores may need to stage the
    /// stored value through a scratch register at the access site, which
    /// narrows the emitter's acceptance (base/index must survive staging).
    pub(crate) feeds_store: bool,
}

fn env_flag_set(name: &str) -> bool {
    std::env::var_os(name).is_some()
}

/// Whether generic lowering may overwrite a vector/SSE scratch register.
///
/// Intrinsics are deliberately excluded: their consumers maintain a tightly
/// scoped forwarding chain of their own. Calls and other opaque operations
/// are conservatively classified as clobbers. Kept shared with deferred-store
/// analysis so eligibility and emission cannot drift.
pub(crate) fn instruction_may_clobber_vector_scratch(inst: &Instruction) -> bool {
    match inst {
        Instruction::Intrinsic { .. } => false,

        Instruction::Load { ty, .. }
        | Instruction::BinOp { ty, .. }
        | Instruction::UnaryOp { ty, .. }
        | Instruction::Cmp { ty, .. }
        | Instruction::ParamRef { ty, .. } => {
            ty.is_float() || ty.is_128bit() || ty.is_long_double()
        }
        Instruction::Cast { from_ty, to_ty, .. } => {
            from_ty.is_float()
                || from_ty.is_128bit()
                || from_ty.is_long_double()
                || to_ty.is_float()
                || to_ty.is_128bit()
                || to_ty.is_long_double()
        }

        // Copy lacks type information, and Select can absorb a floating-point
        // comparison during fused lowering. Treat both conservatively.
        Instruction::Copy { .. }
        | Instruction::Select { .. }
        | Instruction::DynAlloca { .. }
        | Instruction::SetStaticChain { .. }
        | Instruction::InitTrampoline { .. }
        | Instruction::NonlocalGotoSave { .. }
        | Instruction::NonlocalGoto { .. }
        | Instruction::Store { .. }
        | Instruction::Call { .. }
        | Instruction::CallIndirect { .. }
        | Instruction::InlineAsm { .. }
        | Instruction::Memcpy { .. }
        | Instruction::VaArg { .. }
        | Instruction::VaArgStruct { .. }
        | Instruction::VaStart { .. }
        | Instruction::VaEnd { .. }
        | Instruction::VaCopy { .. }
        | Instruction::AtomicRmw { .. }
        | Instruction::AtomicCmpxchg { .. }
        | Instruction::AtomicLoad { .. }
        | Instruction::AtomicStore { .. }
        | Instruction::AtomicInc { .. }
        | Instruction::Fence { .. }
        | Instruction::GetReturnF64Second { .. }
        | Instruction::SetReturnF64Second { .. }
        | Instruction::GetReturnF32Second { .. }
        | Instruction::SetReturnF32Second { .. }
        | Instruction::GetReturnF128Second { .. }
        | Instruction::SetReturnF128Second { .. } => true,

        // These lower entirely through integer/address machinery or emit no
        // machine operation at their IR position.
        Instruction::Alloca { .. }
        | Instruction::GetElementPtr { .. }
        | Instruction::GlobalAddr { .. }
        | Instruction::PgoCounterInc { .. }
        | Instruction::Phi { .. }
        | Instruction::LabelAddr { .. }
        | Instruction::GetStaticChain { .. }
        | Instruction::StackSave { .. }
        | Instruction::StackRestore { .. } => false,
    }
}

/// Strip every trailing `+digits` / `-digits` suffix (`foo+4+8` → `foo`).
fn asm_symbol_basename(sym: &str) -> &str {
    let mut s = sym;
    loop {
        let mut next = s;
        if let Some(i) = next.rfind('+') {
            if i > 0
                && !next[i + 1..].is_empty()
                && next[i + 1..].bytes().all(|b| b.is_ascii_digit())
            {
                next = &next[..i];
            }
        }
        if let Some(i) = next.rfind('-') {
            if i > 0
                && !next[i + 1..].is_empty()
                && next[i + 1..].bytes().all(|b| b.is_ascii_digit())
            {
                next = &next[..i];
            }
        }
        if next.len() == s.len() {
            return s;
        }
        s = next;
    }
}

fn escape_dwarf_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out
}

/// Displacement every backend can encode as a 32-bit signed mem operand.
///
/// `allow_u32_wrap` recovers `U32 0xFFFF_FFFF → -1` only for ≤32-bit adds.
/// Doing this for a 64-bit add would turn `base + 4294967295` into `base-1`.
pub(crate) fn foldable_const_disp(c: &IrConst, allow_u32_wrap: bool) -> Option<i64> {
    let v = c.to_i64()?;
    if (i32::MIN as i64..=i32::MAX as i64).contains(&v) {
        return Some(v);
    }
    if allow_u32_wrap && v > i32::MAX as i64 && v <= u32::MAX as i64 {
        return Some(v as i32 as i64);
    }
    None
}

/// Whether an instruction's own arithmetic ring makes peeling it into the SIB
/// form value-preserving (IVSR-WRAP-2's backend half).
///
/// `resolve_index` builds `disp(base, index, scale)`, which the CPU evaluates
/// as `base + extend(index, index's own type) * scale + disp` in the POINTER
/// ring. A scaling instruction (`shl`, `mul`, `add(v, v)`) or a displacement
/// `add`/`sub` may therefore only be peeled away when its ring IS the pointer
/// ring or wider -- there the two rings coincide -- or when it is a narrower
/// SIGNED ring only when this function does not promise wrapping overflow.
/// Under that non-wrapping policy, C17 6.5/5 supplies the same
/// theorem `iv_strength_reduce::offset_product_cannot_overflow` rests on.
/// With -fwrapv, signed narrow products and displacements must be materialized
/// in their own ring before extension, just like the unsigned case. Reading
/// the function-owned policy also keeps sequential translation units isolated.
/// An UNSIGNED narrower ring wraps by definition, and peeling it reinterprets
/// that wrap as pointer arithmetic: `buf[i*2]` with `uint32_t i` reached
/// `buf[0x100000000]` instead of `buf[0]` once `2*i` exceeded 2^32, because the
/// `add(i,i)` that the canonicalizer makes of the multiply was folded into
/// `scale = 2` of a zero-extended index (live miscompile at -O1..-O3, pinned by
/// `tests/regression/ivsr_scale_ring_wrap.c`).
#[inline]
fn scale_ring_is_linear(ty: IrType, wrap_signed_overflow: bool) -> bool {
    ty.is_integer()
        && ((ty.size() as usize) >= crate::common::types::target_ptr_size()
            || (!ty.is_unsigned() && !wrap_signed_overflow))
}

fn is_i32_disp(off: i64) -> bool {
    (i32::MIN as i64..=i32::MAX as i64).contains(&off)
}

fn is_foldable_mem_ty(ty: IrType) -> bool {
    !is_wide_int_type(ty) && ty != IrType::F128
}

/// Access types a segment-qualified indexed fold covers, and the only width
/// set the segment emitters accept: integers and pointers. Floats and wide
/// integers keep their GEP materialised. Every segment emitter and both
/// allocator/emitter map builders use this one definition.
pub(crate) fn seg_indexed_fold_ty(ty: IrType) -> bool {
    matches!(
        ty,
        IrType::I8
            | IrType::U8
            | IrType::I16
            | IrType::U16
            | IrType::I32
            | IrType::U32
            | IrType::I64
            | IrType::U64
            | IrType::Ptr
    )
}

/// Whether a Load/Store access may keep its pointer GEP in the indexed map.
/// Generic accesses always may (type rule only). A segment access may only
/// when the backend folds segment indexed accesses and the type is in the
/// segment width set; otherwise the GEP is dropped from the map, as before.
fn indexed_access_admissible(seg_indexed: bool, ty: IrType, seg: AddressSpace) -> bool {
    seg == AddressSpace::Default || (seg_indexed && seg_indexed_fold_ty(ty))
}

/// True iff `sym` (possibly `name+off`) must not be a RIP/PC-relative mem op.
fn rip_rel_blocked(cg: &dyn ArchCodegen, sym: &str) -> bool {
    let base = asm_symbol_basename(sym);
    cg.state_ref().needs_got_for_addr(base)
        || cg.state_ref().tls_symbols.contains(base)
        || cg.state_ref().absolute_symbols.contains(base)
}

/// Drop identities that cannot legally become a RIP/PC-relative mem operand.
/// Must run before [`build_foldable_global_addr_set`]: otherwise a skipped
/// producer + refused RIP-rel is a use of an uncomputed pointer.
fn filter_rip_legal_symbols(cg: &dyn ArchCodegen, map: &mut FxHashMap<u32, String>) {
    map.retain(|_, sym| !rip_rel_blocked(cg, sym));
}

fn can_const_addr_fold(cg: &dyn ArchCodegen, info: &GepFoldInfo) -> bool {
    can_const_addr_fold_for(cg, info, false)
}

/// `can_const_addr_fold` for segment-overridden accesses. Same liveness
/// contract; the backend's segment hook may accept bases that the generic
/// hook refuses because the generic fold stages through their registers.
/// A symbol or constant-address root is never materialized into a register, so
/// its home holds no address; only a root that is computed at run time may be
/// used as a register base.
fn seg_fold_base_in_register(
    info: &GepFoldInfo,
    global_addr_map: &FxHashMap<u32, String>,
    const_addr_vals: &FxHashMap<u32, i64>,
) -> bool {
    !global_addr_map.contains_key(&info.base.0) && !const_addr_vals.contains_key(&info.base.0)
}

fn can_seg_const_addr_fold(cg: &dyn ArchCodegen, info: &GepFoldInfo) -> bool {
    can_const_addr_fold_for(cg, info, true)
}

fn can_const_addr_fold_for(cg: &dyn ArchCodegen, info: &GepFoldInfo, seg: bool) -> bool {
    // The displacement must be an x86 sign-extended 32-bit immediate for every
    // fold, alloca bases included. This is the same predicate the emitters
    // check (`i32::try_from`), so a fold this function accepts is one the
    // emitter cannot refuse, and a refused emitter never falls back to a
    // truncated displacement.
    if !is_i32_disp(info.offset) {
        return false;
    }
    // A/B gate: force the pre-session-25 alloca-only contract.
    if env_flag_set("CCC_NO_REGBASE_FOLD") {
        return cg.state_ref().is_alloca(info.base.0);
    }
    // Alloca bases are always foldable: a stack address is re-computable
    // (lea / slot-relative) at every use site, independent of registers.
    if cg.state_ref().is_alloca(info.base.0) {
        return true;
    }
    // CCC_NO_FOLDED_INDEX_LIVENESS removes the RA-side interval extension
    // that every register-dependent fold's soundness contract rests on:
    // the access re-reads the base (here) or the SIB index (the indexed
    // form below) at its own point with NO IR operand, and the extension
    // is what keeps that register live past the offset chain's last IR
    // use. With the extension off but the fold still firing, an
    // in-place-coalesced chain instruction (the peeled `shl`) lands on
    // the register between its materialisation and the access — measured:
    // the bool-pair control kernel's store read `i*4` as the SIB index
    // with scale 4 still applied (base + 16*i) and SIGSEGV'd. The kill
    // switch must disable the WHOLE mechanism, never half of it.
    // Alloca bases are exempt (no register contract — see above).
    if env_flag_set("CCC_NO_FOLDED_INDEX_LIVENESS") {
        return false;
    }
    // REGISTER-RESIDENT bases fold only on backends that (a) extend the
    // base's live interval to the consuming Load/Store — the backend passes
    // collect_gep_fold_base_links(func) into register allocation — and
    // (b) keep the fold paths complete for register bases.  Without (a) the
    // allocator reuses the base register for the stored value (zlib-ng
    // gz_reset `movl %r15d,(%r15)` NULL store); without (b) the access can
    // silently fall through.  The backend hook performs the per-value
    // physical-register sanity check (emitter scratch exclusion).
    if seg {
        cg.seg_const_offset_fold_base_ok(&info.base)
    } else {
        cg.const_offset_fold_reg_base_ok(&info.base)
    }
}

/// Map-managed pointers may never have a materialized RA home. The producer's
/// `folded_gep_values` marker is emission-order dependent: a dominating block
/// can appear AFTER its consumer in the block vector (e.g. a LICM preheader).
/// Gate on the complete function maps, not that incremental marker, for BOTH
/// constant-offset and indexed folds. The classic load/store generators know
/// these maps and either fold the address or materialize it safely.
///
/// Non-memory consumers are handled by the map builders' use filters and the
/// normal operand-materialization path; this gate covers MachInst dereferences.
fn mapped_gep_memory_access(
    inst: &Instruction,
    gep_fold_map: &FxHashMap<u32, GepFoldInfo>,
    indexed_gep_map: &FxHashMap<u32, IndexedGepInfo>,
) -> bool {
    match inst {
        Instruction::Load { ptr, .. } | Instruction::Store { ptr, .. } => {
            gep_fold_map.contains_key(&ptr.0) || indexed_gep_map.contains_key(&ptr.0)
        }
        _ => false,
    }
}

/// TLS accesses carry model-specific segment/GOT semantics that the generic
/// MachInst memory selector cannot reconstruct from a materialized pointer.
/// Keep root-symbol accesses on the address-aware path, where LE/IE folding
/// and dynamic-model legality are decided together.
fn tls_global_memory_access(inst: &Instruction, tls_global_addrs: &FxHashSet<u32>) -> bool {
    match inst {
        Instruction::Load { ptr, .. } | Instruction::Store { ptr, .. } => {
            tls_global_addrs.contains(&ptr.0)
        }
        _ => false,
    }
}

/// TLS `GlobalAddr` roots the emitter never materializes (value id ->
/// symbol), computed ONCE per function before the prologue so that register
/// allocation, slot assignment and instruction emission agree by construction
/// (`CodegenState::omitted_tls_roots`).
///
/// A root qualifies when every use is an access the backend's direct hooks
/// fold, in the default address space:
/// * a `Load` through it of a `tls_direct_load_type_ok` type (LE/IE, plus the
///   dynamic models where `supports_tls_dynamic_load_fold`);
/// * a Local-Exec `Store` through it of a `tls_direct_store_type_ok` type
///   (storing the root ITSELF is a use of the address and disqualifies it).
///
/// A `__seg_fs`/`__seg_gs` access through the root takes the segment path,
/// which reads the root's register: it must keep the root (an omitted root
/// there read an unwritten register, `movslq %fs:(%rdi)`).
fn compute_omitted_tls_roots(cg: &dyn ArchCodegen, func: &IrFunction) -> FxHashMap<u32, String> {
    let st = cg.state_ref();
    if !cg.supports_tls_direct_load_fold() || st.disable_regalloc {
        return FxHashMap::default();
    }
    let mut roots: FxHashMap<u32, String> = func
        .blocks
        .iter()
        .flat_map(|block| &block.instructions)
        .filter_map(|inst| match inst {
            Instruction::GlobalAddr { dest, name }
                if st.tls_symbols.contains(name)
                    && (cg.supports_tls_dynamic_load_fold()
                        || matches!(
                            st.tls_model(name),
                            crate::ir::reexports::TlsModel::LocalExec
                                | crate::ir::reexports::TlsModel::InitialExec
                        )) =>
            {
                Some((dest.0, name.clone()))
            }
            _ => None,
        })
        .collect();
    if roots.is_empty() {
        return roots;
    }
    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                Instruction::Load {
                    ptr,
                    ty,
                    seg_override: AddressSpace::Default,
                    ..
                } if roots.contains_key(&ptr.0) && cg.tls_direct_load_type_ok(*ty) => continue,
                Instruction::Store {
                    val,
                    ptr,
                    ty,
                    seg_override: AddressSpace::Default,
                    ..
                } if roots.get(&ptr.0).is_some_and(|name| {
                    st.tls_model(name) == crate::ir::reexports::TlsModel::LocalExec
                }) && cg.tls_direct_store_type_ok(*ty) =>
                {
                    if let Operand::Value(v) = val {
                        roots.remove(&v.0);
                    }
                    continue;
                }
                _ => {}
            }
            for used in inst.used_values() {
                roots.remove(&used);
            }
        }
        for used in block.terminator.used_values() {
            roots.remove(&used);
        }
    }
    roots
}

/// The two callers ask two different questions, so the register-offset symbol
/// arm (see below) is parameterised by `deadened_addrs`:
///
/// * `Some(dead)` — "will the emitter TAKE this fold?" Used only by the two
///   skip decisions (`foldable_folds` and `idx_dead_producers`), which delete
///   instructions. A fold the emitter refuses must never delete them, so this
///   answer must be the dispatch's own answer, dead-`Add` gate included.
/// * `None` — "is an indexed form ENCODABLE here?" Used at the accesses,
///   where nothing is deleted: the emitter's dispatch picks the
///   register-offset symbol form for a deadened `Add` and the plain
///   register-base SIB otherwise. It must stay permissive for that class, or
///   the second of those two forms would be lost.
fn can_indexed_addr_fold(
    cg: &dyn ArchCodegen,
    info: &IndexedGepInfo,
    global_addr_map: &FxHashMap<u32, String>,
    reg_off_sym_map: &FxHashMap<u32, RegOffSym>,
    gep_dest: u32,
    deadened_addrs: Option<&FxHashSet<u32>>,
) -> bool {
    // CCC_NO_FOLDED_INDEX_LIVENESS: same contract as the register-base arm
    // of can_const_addr_fold above — the SIB re-reads the index register
    // (and a register base) at the access with no IR operand, and the
    // removed interval extension is what keeps it live there. Disable the
    // indexed fold with the extension, never half of the mechanism.
    if env_flag_set("CCC_NO_FOLDED_INDEX_LIVENESS") {
        return false;
    }
    // Backend agreement on the ACCESS profile first: types (and store
    // staging) the backend's indexed emitter refuses must also refuse the
    // fold here, or the skip/rematerialise path would read expired offset
    // homes (see ArchCodegen::indexed_fold_ok).  An empty profile means the
    // entry only feeds alias Copies/Casts — the access-site lookup governs
    // those and the skip alone stays harmless.
    if !cg.indexed_fold_ok(info) {
        return false;
    }
    // The index is consumed at the access in every indexed form; it must be
    // register-resident (the RA link extension keeps it live to there).
    if cg.get_phys_reg_for_value(info.index.0).is_none() {
        return false;
    }
    // Register-offset symbol base (`sym+disp(%off,%idx,scale)`): a GlobalAddr
    // `Add`ed with a register offset is consumed AT the access — the SIB's
    // base slot carries the offset register and the displacement the symbol.
    // The EMITTER dispatch only takes the symbol form once the deadening pass
    // has removed the `Add` (dead_global_addrs), because that is the only case
    // where the form pays for itself: a live `Add` reads fine through its own
    // register home. This arm must therefore mirror the dispatch EXACTLY. A
    // bare `reg_off_sym_fold_ok` answer is not enough: it says the SIB is
    // ENCODABLE, not that the emitter will take this arm, and a "yes" here
    // skips the GEP along with its whole offset chain (`idx_dead_producers`).
    // When the `Add` stayed live the emitter's fallback walks
    // `rematerialize_skipped_indexed`, which reads the offset's register home
    // — a definition this file just skipped (gzip longest_match at
    // `-O1 -fno-pie`: the skipped `Cast` of `best_len - 1` was read back as
    // `%r11`, the register a sibling had redefined in the same block).
    if let Some(ro) = reg_off_sym_map.get(&info.base.0) {
        let deadened = deadened_addrs.is_none_or(|dead| dead.contains(&info.base.0));
        if deadened && reg_off_sym_fold_ok(cg, ro, info) {
            return true;
        }
    }
    if cg.get_phys_reg_for_value(info.base.0).is_some() {
        return true;
    }
    // Alloca bases fold as `disp(%rbp/%rsp,%idx,scale)`: the frame slot is
    // re-computable at every use site, exactly like the const-offset alloca
    // fold (see can_const_addr_fold). This is the dominant shape for
    // inlined array kernels — the callee's `const double *v` parameter
    // becomes a caller alloca after inlining, and without this arm every
    // access paid a 4-instruction address materialisation
    // (`leaq slot,%rcx; shlq $3,%rax; addq; load`) instead of one SIB
    // operand (spectral_norm mul_Av/mul_Atv inner loops).
    //
    // ONLY plain Direct slots: an OverAligned alloca's runtime address is
    // `(slot+align-1)&~(align-1)`, which the frame-SIB emitter cannot
    // express — and a can-fold/emitter disagreement here is not merely a
    // missed fold: the dead-offset producer walk skips the offset chain
    // based on THIS answer, and the emitter's rematerialise fallback would
    // then reference the skipped producer (vzeroupper_after_ymm: compare
    // loop read `dst[i]` through a never-written index register).
    if cg.state_ref().is_alloca(info.base.0) {
        return matches!(
            cg.state_ref().resolve_slot_addr(info.base.0),
            Some(crate::backend::state::SlotAddr::Direct(_))
        );
    }
    // Symbol-base indexed addressing (`sym(,%idx,scale)`): the GlobalAddr
    // base was never materialised and has no register home.  Only backends
    // that emit the symbol form may take this path — otherwise the skipped
    // producer would rematerialise against an uncomputed GlobalAddr.
    // GOT/TLS/absolute symbols cannot be a bare memory-operand symbol on PIC
    // targets, so refuse them here (the consumer re-checks).
    if !cg.supports_indexed_sym_base() {
        return false;
    }
    if let Some(sym) = global_addr_map.get(&info.base.0) {
        if rip_rel_blocked(cg, sym) {
            return false;
        }
        // PIC cost rule: the symbol form rematerializes the base at EVERY
        // folded use (leaq sym(%rip),%rcx — RIP+index is unencodable), so a
        // GEP folded into N accesses pays N leas where one home + N SIB
        // uses costs a single lea (lz4's hot probe paid 2-3 in-loop leas
        // for globals the IR had hoisted to block 0). Fold only single-use
        // GEPs under PIC (one lea, and the base's home is saved); multi-use
        // GEPs keep their def (RA homes the base once, uses read it via
        // SIB). Non-PIC absolute sym(,%idx,scale) is free — always fold
        // there. An empty use table (backend didn't compute it) fails open.
        let st = cg.state_ref();
        if st.pic_mode {
            let counts = &st.value_use_counts;
            if !counts.is_empty() && counts.get(gep_dest as usize).copied().unwrap_or(0) > 1 {
                return false;
            }
        }
        return true;
    }
    false
}

/// Decision predicate for the register-offset symbol fold — the SAME
/// function the emitter dispatch uses, so "the deadening pass skipped the
/// `Add`" can never disagree with "the emitter refused and fell back to a
/// never-materialised address".
///
/// Every check here is STATIC (RA homes, symbol legality, mode), because the
/// decision is re-evaluated at the consumer with the same inputs; the only
/// dynamic gate left is the register-form freshness that the RA link
/// extension (`collect_folded_gep_links_all`) is contractually responsible
/// for — the identical division of labour the plain indexed fold uses (see
/// the CCC_NO_FOLDED_INDEX_LIVENESS contract).
fn reg_off_sym_fold_ok(cg: &dyn ArchCodegen, ro: &RegOffSym, info: &IndexedGepInfo) -> bool {
    if !cg.supports_indexed_sym_reg_base() {
        return false;
    }
    // Non-PIC only: the symbol must be a plain memory-operand displacement.
    // Under PIC it would need its own staging register and the SIB has no
    // third slot — the fold would cost exactly the LEA it removes.
    if cg.state_ref().pic_mode {
        return false;
    }
    if rip_rel_blocked(cg, &ro.sym) {
        return false;
    }
    // Both registers are consumed at the access with no IR operand.
    if cg.get_phys_reg_for_value(ro.off.0).is_none() {
        return false;
    }
    if cg.get_phys_reg_for_value(info.index.0).is_none() {
        return false;
    }
    true
}

/// Per-function def / alloca / param facts used by GEP-fold soundness.
pub(crate) struct BaseStability {
    is_alloca: FxHashSet<u32>,
    is_param: FxHashSet<u32>,
    def_count: FxHashMap<u32, u32>,
}

pub(crate) fn analyze_base_stability(func: &IrFunction) -> BaseStability {
    let mut stab = BaseStability {
        is_alloca: FxHashSet::default(),
        is_param: FxHashSet::default(),
        def_count: FxHashMap::default(),
    };
    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                Instruction::Alloca { dest, .. } => {
                    stab.is_alloca.insert(dest.0);
                }
                Instruction::ParamRef { dest, .. } => {
                    stab.is_param.insert(dest.0);
                }
                _ => {}
            }
            if let Some(d) = inst.dest() {
                *stab.def_count.entry(d.0).or_insert(0) += 1;
            }
        }
    }
    stab
}

fn base_is_fold_stable(
    stab: &BaseStability,
    base: u32,
    dest: u32,
    adjacent_base_stable: &FxHashSet<u32>,
) -> bool {
    stab.is_alloca.contains(&base)
        || stab.is_param.contains(&base)
        || stab.def_count.get(&base).copied().unwrap_or(0) == 1
        || adjacent_base_stable.contains(&dest)
}

/// PF-06 soundness gate: walk the SSA definition chain of `base_id` to
/// determine whether `iv_id` (or its aliases) appears transitively. Used to
/// refuse the SIB fold `disp(base, iv, scale)` when `base` already contains
/// the IV — the IV would be double-counted by the SIB index slot.
///
/// Walks BinOp(Add/Sub)/Cast/Copy/GEP operands recursively. Treats
/// multi-def values (post-phi, calls, loads) as leaves that cannot contain
/// `iv` (since we can't peer into them). Cycles are prevented by a visited
/// set; unanalysable instructions terminate the walk conservatively (the
/// walk returns `false`, "we cannot prove the IV is absent", but for the
/// SIB math the fold is sound when `disp = const*scale`, so this is fine).
fn base_chain_contains_iv(defs: &FxHashMap<u32, &Instruction>, base_id: u32, iv_id: u32) -> bool {
    if base_id == iv_id {
        return true;
    }
    let mut visited: FxHashSet<u32> = FxHashSet::default();
    let mut stack: Vec<u32> = vec![base_id];
    while let Some(id) = stack.pop() {
        if !visited.insert(id) {
            continue;
        }
        if id == iv_id {
            return true;
        }
        let Some(inst) = defs.get(&id).copied() else {
            continue; // multi-def / undef: leaf, can't peer in
        };
        let mut operands: Vec<u32> = Vec::new();
        match inst {
            Instruction::GetElementPtr {
                base,
                offset: Operand::Value(off),
                ..
            } => {
                operands.push(base.0);
                operands.push(off.0);
            }
            Instruction::GetElementPtr { base, .. } => {
                operands.push(base.0);
            }
            Instruction::BinOp { lhs, rhs, .. } => {
                if let Operand::Value(v) = lhs {
                    operands.push(v.0);
                }
                if let Operand::Value(v) = rhs {
                    operands.push(v.0);
                }
            }
            Instruction::Cast {
                src: Operand::Value(v),
                ..
            } => operands.push(v.0),
            Instruction::Copy {
                src: Operand::Value(v),
                ..
            } => operands.push(v.0),
            // Alloca / ParamRef / Const / GlobalAddress / Load / Call:
            // leaves. A Load cannot (in the IR's no-promotion model)
            // contain the IV unless it loads FROM an IV-derived pointer,
            // which we would have walked through via the GetElementPtr
            // case above. Be conservative: treat them as leaves.
            _ => {}
        }
        for op_id in operands {
            if op_id == iv_id {
                return true;
            }
            stack.push(op_id);
        }
    }
    false
}

/// Unique defining instruction of each single-def value. Multi-def (post-phi)
/// values are omitted — inspecting a non-unique def is unsafe.
fn index_single_defs<'a>(
    func: &'a IrFunction,
    stab: &BaseStability,
) -> FxHashMap<u32, &'a Instruction> {
    let mut index = FxHashMap::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Some(d) = inst.dest() {
                if stab.def_count.get(&d.0).copied() == Some(1) {
                    index.insert(d.0, inst);
                }
            }
        }
    }
    index
}

/// Adjacent `(addr_producer, Load/Store-of-that-addr)` pairs whose producer
/// is single-use. Only the producer dest is proven stable — NOT aliases
/// introduced by later copy-propagation (`GEP; redef base; Copy; Load`).
///
/// "Adjacent" is a bounded same-block WINDOW, not strict instruction
/// adjacency: the front-end materialises struct-field addresses eagerly
/// (`p = GEP(base, 28); t = i * 3; store t -> p`), and the pure RHS
/// computation between the producer and its single consuming access must not
/// block the fold. The window admits only instructions the skip cannot
/// observe (no memory writes, no phis, no redefinition of the producer's
/// operands) and stays within the block — the base-liveness link
/// (`collect_gep_fold_base_links`) extends the base's interval to the access
/// wherever they sit, so the only question is whether anything between them
/// could change the base's or the producer's meaning.
const ADDR_FOLD_WINDOW: usize = 8;

/// Instructions a folded-away address producer may safely slide across:
/// pure, side-effect-free, and not a Phi (Phis only appear at block start,
/// but the check keeps the invariant explicit if that ever changes).
fn window_transparent_for_addr_fold(inst: &Instruction) -> bool {
    !inst.may_write_memory()
        && !matches!(
            inst,
            Instruction::Phi { .. }
                | Instruction::Alloca { .. }
                | Instruction::DynAlloca { .. }
                | Instruction::StackRestore { .. }
                | Instruction::Fence { .. }
                | Instruction::AtomicLoad { .. }
                | Instruction::AtomicStore { .. }
                | Instruction::AtomicRmw { .. }
                | Instruction::AtomicCmpxchg { .. }
                | Instruction::Load { volatile: true, .. }
                | Instruction::Call { .. }
                | Instruction::CallIndirect { .. }
        )
}

/// Operand value ids the candidate producer reads (GEP base/offset, the
/// pointer operand of an Add/Sub identity). An intervening redefinition of
/// any of them would change what the folded displacement computes.
fn addr_producer_guard_operands(inst: &Instruction) -> Vec<u32> {
    match inst {
        Instruction::GetElementPtr { base, offset, .. } => {
            let mut ops = vec![base.0];
            if let Operand::Value(v) = offset {
                ops.push(v.0);
            }
            ops
        }
        Instruction::BinOp { lhs, rhs, .. } => {
            let mut ops = Vec::new();
            for op in [lhs, rhs] {
                if let Operand::Value(v) = op {
                    ops.push(v.0);
                }
            }
            ops
        }
        _ => Vec::new(),
    }
}

const ADDR_FOLD_MAX_USES: u32 = 4;

fn adjacent_addr_producers(
    func: &IrFunction,
    use_counts: &[u32],
    candidates: &FxHashSet<u32>,
) -> FxHashSet<u32> {
    let mut adjacent = FxHashSet::default();
    for block in &func.blocks {
        let insts = &block.instructions;
        for i in 0..insts.len() {
            let Some(dest) = insts[i].dest() else {
                continue;
            };
            let want_uses = use_counts.get(dest.0 as usize).copied().unwrap_or(0);
            if !candidates.contains(&dest.0) || !(1..=ADDR_FOLD_MAX_USES).contains(&want_uses) {
                continue;
            }
            // Pure address producers only: the window skip must be
            // unobservable, which starts with the producer itself.
            if !window_transparent_for_addr_fold(&insts[i]) {
                continue;
            }
            let guards = addr_producer_guard_operands(&insts[i]);
            let end = (i + 1 + ADDR_FOLD_WINDOW).min(insts.len());
            let mut seen_uses = 0u32;
            'window: for mid in &insts[(i + 1)..end] {
                // Foldable memory consumers of `dest` inside the window:
                // all `want_uses` uses in the function must appear here as
                // Load/Store pointers before any guard/dest redefinition.
                match mid {
                    Instruction::Load { ptr, .. } if ptr.0 == dest.0 => {
                        seen_uses += 1;
                        if seen_uses == want_uses {
                            adjacent.insert(dest.0);
                            break 'window;
                        }
                        if let Some(d) = mid.dest() {
                            if guards.contains(&d.0) || d.0 == dest.0 {
                                break 'window;
                            }
                        }
                    }
                    Instruction::Store { val, ptr, .. } if ptr.0 == dest.0 => {
                        if matches!(val, Operand::Value(v) if v.0 == dest.0) {
                            break 'window;
                        }
                        seen_uses += 1;
                        if seen_uses == want_uses {
                            adjacent.insert(dest.0);
                            break 'window;
                        }
                    }
                    _ => {
                        if !window_transparent_for_addr_fold(mid) {
                            break 'window;
                        }
                        // Redefinition of a producer operand: the base/offset value
                        // at the access would differ from the one at the producer.
                        if let Some(d) = mid.dest() {
                            if guards.contains(&d.0) || d.0 == dest.0 {
                                break 'window;
                            }
                        }
                    }
                }
            }
        }
    }
    adjacent
}

/// Flatten `GEP/Add/Sub` const chains into one displacement. Overflow refuses
/// the hop (the inner producer stays as the base). Bounded to prevent cycles.
fn compose_const_gep_folds(map: &mut FxHashMap<u32, GepFoldInfo>) {
    if map.is_empty() {
        return;
    }
    let keys: Vec<u32> = map.keys().copied().collect();
    for _ in 0..keys.len() {
        let mut changed = false;
        for &k in &keys {
            let Some(info) = map.get(&k).copied() else {
                continue;
            };
            let Some(parent) = map.get(&info.base.0).copied() else {
                continue;
            };
            let Some(off) = info.offset.checked_add(parent.offset) else {
                continue;
            };
            if !is_i32_disp(off) {
                continue;
            }
            if info.base.0 != parent.base.0 || info.offset != off {
                map.insert(
                    k,
                    GepFoldInfo {
                        base: parent.base,
                        offset: off,
                    },
                );
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

/// Copy / same-size integer-or-pointer Cast of an *already-stable* fold is
/// the same address. Must run AFTER the stability retain so a `Copy; Load`
/// adjacency cannot launder a multi-def base.
fn propagate_stable_aliases<T: Clone>(
    func: &IrFunction,
    stab: &BaseStability,
    map: &mut FxHashMap<u32, T>,
) {
    if map.is_empty() {
        return;
    }
    for _ in 0..=map.len() {
        let mut changed = false;
        for block in &func.blocks {
            for inst in &block.instructions {
                let (dest, src) = match inst {
                    Instruction::Copy {
                        dest,
                        src: Operand::Value(src),
                    } => (*dest, *src),
                    Instruction::Cast {
                        dest,
                        src: Operand::Value(src),
                        from_ty,
                        to_ty,
                        ..
                    } if from_ty.size() == to_ty.size()
                        && !from_ty.is_float()
                        && !to_ty.is_float()
                        && !from_ty.is_long_double()
                        && !to_ty.is_long_double() =>
                    {
                        (*dest, *src)
                    }
                    _ => continue,
                };
                if stab.def_count.get(&dest.0).copied() != Some(1) || map.contains_key(&dest.0) {
                    continue;
                }
                // Materialize the optional clone before mutating `map`.  This
                // gives its temporary an explicit scope under Rust 2024's
                // tail-expression drop order and makes the immutable/mutable
                // borrow boundary obvious to both readers and the borrow
                // checker.
                let copied_info = map.get(&src.0).cloned();
                if let Some(info) = copied_info {
                    map.insert(dest.0, info);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
}

fn retain_stable_bases(
    func: &IrFunction,
    use_counts: &[u32],
    stab: &BaseStability,
    map: &mut FxHashMap<u32, GepFoldInfo>,
) {
    let cand: FxHashSet<u32> = map.keys().copied().collect();
    let adjacent = adjacent_addr_producers(func, use_counts, &cand);
    map.retain(|dest, info| base_is_fold_stable(stab, info.base.0, *dest, &adjacent));
}

fn retain_stable_indexed(
    func: &IrFunction,
    use_counts: &[u32],
    stab: &BaseStability,
    map: &mut FxHashMap<u32, IndexedGepInfo>,
) {
    let cand: FxHashSet<u32> = map.keys().copied().collect();
    let adjacent = adjacent_addr_producers(func, use_counts, &cand);
    map.retain(|dest, info| base_is_fold_stable(stab, info.base.0, *dest, &adjacent));
}

/// Drop candidates that have a use which is not a foldable Load/Store ptr
/// and not an absorbed base of another still-foldable producer. Fixed-point
/// so invalidating a consumer re-exposes its base as a real use.
fn retain_ptr_only_uses(func: &IrFunction, map: &mut FxHashMap<u32, GepFoldInfo>) {
    loop {
        let mut bad: FxHashSet<u32> = FxHashSet::default();
        let mut mark = |id: u32| {
            if map.contains_key(&id) {
                bad.insert(id);
            }
        };
        for block in &func.blocks {
            for inst in &block.instructions {
                match inst {
                    Instruction::Load { ptr, ty, .. } => {
                        // A segment-overridden access folds the constant displacement
                        // into the `%gs:`/`%fs:` operand (`movq %gs:8(%rax), %rax`) when
                        // the base is register-held; generate_load/generate_store rebuild
                        // the address through emit_gep otherwise. Keeping the candidate
                        // here is what lets `getp()->field` compile to one instruction.
                        if !is_foldable_mem_ty(*ty) {
                            mark(ptr.0);
                        }
                    }
                    Instruction::Store { val, ptr, ty, .. } => {
                        if let Operand::Value(v) = val {
                            mark(v.0);
                        }
                        // A segment-overridden access folds the constant displacement
                        // too (`%gs:off(%base)`); see `emit_seg_load_with_const_offset`.
                        if !is_foldable_mem_ty(*ty) {
                            mark(ptr.0);
                        }
                    }
                    Instruction::GetElementPtr {
                        dest, base, offset, ..
                    } => {
                        if map.contains_key(&dest.0) {
                            if let Operand::Value(v) = offset {
                                mark(v.0);
                            }
                        } else {
                            mark(base.0);
                            if let Operand::Value(v) = offset {
                                mark(v.0);
                            }
                        }
                    }
                    Instruction::BinOp {
                        dest,
                        op: IrBinOp::Add | IrBinOp::Sub,
                        ..
                    } if map.contains_key(&dest.0) => {}
                    Instruction::Copy {
                        dest,
                        src: Operand::Value(_),
                    } if map.contains_key(&dest.0) => {}
                    Instruction::Cast {
                        dest,
                        src: Operand::Value(_),
                        ..
                    } if map.contains_key(&dest.0) => {}
                    _ => {
                        for_each_operand_in_instruction(inst, |op| {
                            if let Operand::Value(v) = op {
                                mark(v.0);
                            }
                        });
                        for_each_value_use_in_instruction(inst, |v| mark(v.0));
                    }
                }
            }
            for_each_operand_in_terminator(&block.terminator, |op| {
                if let Operand::Value(v) = op {
                    mark(v.0);
                }
            });
        }
        let before = map.len();
        for id in bad {
            map.remove(&id);
        }
        if map.len() == before {
            break;
        }
    }
}

fn retain_indexed_ptr_only_uses(
    func: &IrFunction,
    map: &mut FxHashMap<u32, IndexedGepInfo>,
    seg_indexed: bool,
) {
    let mut bad: FxHashSet<u32> = FxHashSet::default();
    let mut mark = |id: u32| {
        if map.contains_key(&id) {
            bad.insert(id);
        }
    };
    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                Instruction::Load {
                    ptr,
                    ty,
                    seg_override,
                    ..
                } => {
                    if !is_foldable_mem_ty(*ty)
                        || !indexed_access_admissible(seg_indexed, *ty, *seg_override)
                    {
                        mark(ptr.0);
                    }
                }
                Instruction::Store {
                    val,
                    ptr,
                    ty,
                    seg_override,
                    ..
                } => {
                    if let Operand::Value(v) = val {
                        mark(v.0);
                    }
                    if !is_foldable_mem_ty(*ty)
                        || !indexed_access_admissible(seg_indexed, *ty, *seg_override)
                    {
                        mark(ptr.0);
                    }
                }
                Instruction::Copy {
                    dest,
                    src: Operand::Value(_),
                } if map.contains_key(&dest.0) => {}
                Instruction::Cast {
                    dest,
                    src: Operand::Value(_),
                    ..
                } if map.contains_key(&dest.0) => {}
                _ => {
                    for_each_operand_in_instruction(inst, |op| {
                        if let Operand::Value(v) = op {
                            mark(v.0);
                        }
                    });
                    for_each_value_use_in_instruction(inst, |v| mark(v.0));
                }
            }
        }
        for_each_operand_in_terminator(&block.terminator, |op| {
            if let Operand::Value(v) = op {
                mark(v.0);
            }
        });
    }
    for id in bad {
        map.remove(&id);
    }
}

fn retain_used(map: &mut FxHashMap<u32, impl Sized>, use_counts: &[u32]) {
    map.retain(|val_id, _| {
        (*val_id as usize) < use_counts.len() && use_counts[*val_id as usize] > 0
    });
}

/// Offset producers whose every IR use disappears in guaranteed memory folds.
/// Machine-address index reads are not IR uses: protect ALL selected indices,
/// not just the index of the chain currently being visited. One value can be
/// peeled through in `a[2*(i+1)]` but remain the terminal index of
/// `b[2*(i+1)+1]`. Deleting it through the former leaves the latter reading an
/// unwritten register (SV-01). Store fallback paths still need orig_offset.
fn dead_indexed_offset_producers(
    func: &IrFunction,
    indexed: &FxHashMap<u32, IndexedGepInfo>,
    foldable: &FxHashSet<u32>,
    fallback_stores: &FxHashSet<u32>,
    uses: &[u32],
    stab: &BaseStability,
) -> FxHashSet<u32> {
    let mut required: FxHashSet<u32> = indexed.values().map(|info| info.index.0).collect();
    // A store through an alias can rematerialize the ORIGINAL offset even
    // when the original GEP itself only feeds loads. Protect that root across
    // all chains, just as we protect implicit machine-index reads.
    for ptr in fallback_stores {
        if let Some(info) = indexed.get(ptr) {
            required.insert(info.orig_offset.0);
        }
    }
    let defs = index_single_defs(func, stab);
    let mut attributed: FxHashMap<u32, u32> = FxHashMap::default();
    let mut work = Vec::new();
    for dest in foldable {
        if fallback_stores.contains(dest) {
            continue;
        }
        // Metadata aliases do NOT add IR offset uses. Credit exactly the
        // offset edge of a unique, actually eliminated GEP instruction.
        if let (
            Some(info),
            Some(Instruction::GetElementPtr {
                offset: Operand::Value(off),
                ..
            }),
        ) = (indexed.get(dest), defs.get(dest).copied())
        {
            if *off == info.orig_offset {
                *attributed.entry(off.0).or_insert(0) += 1;
                work.push(off.0);
            }
        }
    }
    let mut dead = FxHashSet::default();
    while let Some(v) = work.pop() {
        if required.contains(&v) || dead.contains(&v) {
            continue;
        }
        let Some(&total) = uses.get(v as usize) else {
            continue;
        };
        if total == 0 || attributed.get(&v).copied().unwrap_or(0) != total {
            continue;
        }
        let Some(inst) = defs.get(&v) else {
            continue;
        };
        // Fail closed if fold-map construction ever grows a new producer
        // class. A dead address value never licenses deleting its effects.
        let integer_or_pointer = |ty: IrType| ty.is_integer() || ty == IrType::Ptr;
        let pure = matches!(inst, Instruction::Copy { .. })
            || matches!(inst, Instruction::Cast { from_ty, to_ty, .. }
                if integer_or_pointer(*from_ty) && integer_or_pointer(*to_ty))
            || matches!(inst, Instruction::BinOp {
                op: IrBinOp::Add | IrBinOp::Sub | IrBinOp::Mul | IrBinOp::Shl, ty, ..
            } if integer_or_pointer(*ty));
        if !pure {
            continue;
        }
        dead.insert(v);
        for_each_operand_in_instruction(inst, |op| {
            if let Operand::Value(x) = op {
                *attributed.entry(x.0).or_insert(0) += 1;
                // Revisit only when an actual eliminated operand edge is
                // credited. Every instruction/edge is processed at most once.
                work.push(x.0);
            }
        });
    }
    dead
}

/// Variable-offset GEPs foldable into indexed addressing.

/// Map of folded-GEP INDEX value ids to their consumer GEP-dest value ids
/// (see RegAllocConfig::folded_index_uses). Derived from the SAME
/// build_indexed_gep_map the emitter uses, so allocator and emitter can
/// never disagree about which indices are consumed where.
pub(crate) fn collect_folded_index_links(
    func: &IrFunction,
    seg_indexed: bool,
) -> FxHashMap<u32, Vec<u32>> {
    let use_counts = count_value_uses(func);
    let stab = analyze_base_stability(func);
    let m = build_indexed_gep_map(func, &use_counts, &stab, seg_indexed);
    let mut out: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    for (dest, info) in &m {
        out.entry(info.index.0).or_default().push(*dest);
    }
    if std::env::var_os("CCC_DEBUG_FOLDED_INDEX").is_some() {
        let mut links: Vec<(&u32, &Vec<u32>)> = out.iter().collect();
        links.sort_unstable();
        lccc::cli::stderr_line(format_args!(
            "[FOLDIDX] fn={} links={} gep_map={}",
            func.name,
            links.len(),
            m.len()
        ));
        for (idx, dests) in links {
            lccc::cli::stderr_line(format_args!(
                "[FOLDIDX]   idx=v{} consumers={:?}",
                idx, dests
            ));
        }
    }
    out
}

/// Map of CONST-FOLDED-GEP BASE value ids to their consumer GEP-dest value
/// ids. `emit_{load,store}_with_const_offset` consumes `gep_info.base` at
/// the Load/Store position while the IR records the base's last use at the
/// (folded-away) GEP — the same RA-invisible-consumption family as the
/// indexed form, but for the BASE of a constant-offset fold. Without the
/// interval extension the allocator may reuse the base's register for the
/// stored value: zlib-ng gz_reset `state->x.have = 0` compiled to
/// `mov %r14,%r15; xorl %r15d,%r15d; movl %r15d,(%r15)` — the zero
/// materialisation (value homed r15) destroyed the base (also homed r15,
/// legal by IR liveness because the base "died" at the folded GEP), and the
/// store went through NULL.
pub(crate) fn collect_gep_fold_base_links(func: &IrFunction) -> FxHashMap<u32, Vec<u32>> {
    let use_counts = count_value_uses(func);
    let stab = analyze_base_stability(func);
    let m = build_gep_fold_map(func, &use_counts, &stab);
    let mut out: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    for (dest, info) in &m {
        out.entry(info.base.0).or_default().push(*dest);
    }
    out
}

/// Constant-offset frame addresses (`alloca + c`, including composed
/// `GEP(GEP(alloca, c1), c2)` chains) that the emitter provably never
/// materialises, so the allocator must not give them a home.
///
/// The emitter skips every `gep_fold_map` producer that passes
/// `can_const_addr_fold`, and an alloca root with a 32-bit displacement
/// always passes; the property is decided from the IR alone (every IR
/// `Alloca` enters `alloca_values` in `classify_alloca`), never from register
/// assignments. A skipped producer is rebuilt into its home only when an
/// access refuses the fold: a wide-integer or segment-qualified Load/Store,
/// or a consumer that is not a memory access at all. A candidate therefore
/// survives only when EVERY use is a plain Load/Store pointer of a foldable
/// type, or the base of another surviving candidate (fixpoint: dropping an
/// outer producer re-exposes its base). Phi, call, compare, atomic, inline
/// asm and terminator uses all drop it, failing closed.
///
/// Without this, a frame address defined in the entry block and folded into
/// accesses inside a loop with calls looks like a long call-spanning
/// interval: it won a callee-saved register that was never written, cost a
/// dead push/pop pair and displaced real loop state into a stack slot.
pub(crate) fn collect_never_materialized_frame_addrs(func: &IrFunction) -> FxHashSet<u32> {
    let use_counts = count_value_uses(func);
    let stab = analyze_base_stability(func);
    let map = build_gep_fold_map(func, &use_counts, &stab);
    if map.is_empty() {
        return FxHashSet::default();
    }
    let allocas: FxHashSet<u32> = func
        .blocks
        .iter()
        .flat_map(|b| &b.instructions)
        .filter_map(|inst| match inst {
            Instruction::Alloca { dest, .. } => Some(dest.0),
            _ => None,
        })
        .collect();
    let mut cand: FxHashSet<u32> = map
        .iter()
        .filter(|(_, info)| allocas.contains(&info.base.0) && is_i32_disp(info.offset))
        .map(|(&dest, _)| dest)
        .collect();
    let plain =
        |ty: IrType, seg: AddressSpace| is_foldable_mem_ty(ty) && seg == AddressSpace::Default;
    let mut here: Vec<u32> = Vec::new();
    loop {
        let mut total: FxHashMap<u32, u32> = FxHashMap::default();
        let mut folded: FxHashMap<u32, u32> = FxHashMap::default();
        for block in &func.blocks {
            for inst in &block.instructions {
                here.clear();
                // The two walkers are disjoint (Operand fields vs. bare
                // Value fields), so `total` counts every use exactly once.
                for_each_operand_in_instruction(inst, |op| {
                    if let Operand::Value(v) = op
                        && cand.contains(&v.0)
                    {
                        here.push(v.0);
                    }
                });
                for_each_value_use_in_instruction(inst, |v| {
                    if cand.contains(&v.0) {
                        here.push(v.0);
                    }
                });
                if here.is_empty() {
                    continue;
                }
                for &v in &here {
                    *total.entry(v).or_insert(0) += 1;
                }
                match inst {
                    Instruction::Load {
                        ptr,
                        ty,
                        seg_override,
                        ..
                    }
                    | Instruction::Store {
                        ptr,
                        ty,
                        seg_override,
                        ..
                    } if cand.contains(&ptr.0) && plain(*ty, *seg_override) => {
                        *folded.entry(ptr.0).or_insert(0) += 1;
                    }
                    // A surviving candidate's only Value operand is its base
                    // (`map` holds constant-offset GEP/Add producers only).
                    _ if inst.dest().is_some_and(|d| cand.contains(&d.0)) => {
                        for &v in &here {
                            *folded.entry(v).or_insert(0) += 1;
                        }
                    }
                    _ => {}
                }
            }
            for_each_operand_in_terminator(&block.terminator, |op| {
                if let Operand::Value(v) = op
                    && cand.contains(&v.0)
                {
                    *total.entry(v.0).or_insert(0) += 1;
                }
            });
        }
        let before = cand.len();
        cand.retain(|v| total.get(v) == folded.get(v));
        if cand.len() == before {
            return cand;
        }
    }
}

/// Frame-rooted INDEXED folds (`disp(%rsp,%idx,scale)`) that the emitter
/// takes whenever the index receives a register: the plain-slot alloca arm of
/// `can_indexed_addr_fold`, the backend's access-profile hook and the
/// cmp-mem priority guard are all decided from the IR; only the index home
/// is not. These producers must hold no register of their own: when the
/// fold happens the home is never written (a phantom callee-saved holder in
/// any loop with calls), and when it does not -- the index spilled -- the
/// producer is materialised into its stack slot, which is always sound.
/// Callers must therefore keep the slot (RA-side exclusion only, never
/// `state.never_materialized_values`). A miss here only costs the former
/// phantom home, never correctness.
pub(crate) fn collect_frame_indexed_fold_dests(
    cg: &dyn ArchCodegen,
    func: &IrFunction,
) -> FxHashSet<u32> {
    if !cg.supports_indexed_addr() || env_flag_set("CCC_NO_FOLDED_INDEX_LIVENESS") {
        return FxHashSet::default();
    }
    let use_counts = count_value_uses(func);
    let stab = analyze_base_stability(func);
    let map = build_indexed_gep_map(func, &use_counts, &stab, cg.supports_seg_indexed_fold());
    if map.is_empty() {
        return FxHashSet::default();
    }
    // `classify_alloca` gives every alignment up to 16 a plain Direct slot.
    let direct_allocas: FxHashSet<u32> = func
        .blocks
        .iter()
        .flat_map(|b| &b.instructions)
        .filter_map(|inst| match inst {
            Instruction::Alloca { dest, align, .. } if *align <= 16 => Some(dest.0),
            _ => None,
        })
        .collect();
    let mut load_cmp: FxHashSet<u32> = FxHashSet::default();
    if cg.supports_load_cmp_mem_fold() {
        for block in &func.blocks {
            for (_dest, (ptr, _ty, _imm)) in detect_load_cmp_mem_fold(block, &use_counts) {
                load_cmp.insert(ptr);
            }
        }
    }
    map.iter()
        .filter(|(dest, info)| {
            direct_allocas.contains(&info.base.0)
                && !load_cmp.contains(dest)
                && cg.indexed_fold_ok(info)
        })
        .map(|(&dest, _)| dest)
        .collect()
}

/// Non-frame, non-global indexed-fold GEPs (`dest -> (base, index)`) on x86-64.
/// When both `base` and `index` receive GPR homes, `can_indexed_addr_fold`
/// skips the GEP and folds `disp(%base,%index,scale)` directly at every access,
/// so a cross-block GEP dest never needs a register of its own.
pub(crate) fn collect_reg_indexed_fold_deps(
    func: &IrFunction,
    seg_indexed: bool,
) -> FxHashMap<u32, (u32, u32)> {
    let use_counts = count_value_uses(func);
    let stab = analyze_base_stability(func);
    let map = build_indexed_gep_map(func, &use_counts, &stab, seg_indexed);
    if map.is_empty() {
        return FxHashMap::default();
    }
    let mut non_reg_bases: FxHashSet<u32> = FxHashSet::default();
    let mut load_cmp: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                Instruction::Alloca { dest, .. } | Instruction::GlobalAddr { dest, .. } => {
                    non_reg_bases.insert(dest.0);
                }
                _ => {}
            }
        }
        for (_dest, (ptr, _ty, _imm)) in detect_load_cmp_mem_fold(block, &use_counts) {
            load_cmp.insert(ptr);
        }
    }
    map.into_iter()
        .filter(|(dest, info)| {
            !non_reg_bases.contains(&info.base.0)
                && !load_cmp.contains(dest)
                && info.shift <= 3
                && !info.access_tys.is_empty()
                && info.access_tys.iter().all(|t| {
                    matches!(
                        t,
                        IrType::F64
                            | IrType::F32
                            | IrType::D64
                            | IrType::D32
                            | IrType::I8
                            | IrType::U8
                            | IrType::I16
                            | IrType::U16
                            | IrType::I32
                            | IrType::U32
                            | IrType::I64
                            | IrType::U64
                            | IrType::Ptr
                    )
                })
        })
        .map(|(dest, info)| (dest, (info.base.0, info.index.0)))
        .collect()
}

/// Dest values of INDEXED-fold GEPs (the `base + index*scale` SIB shape),
/// plus their GlobalAddr BASES. The GEP dests are single-use address
/// temporaries: when the fold fires (the index holds a register), the GEP
/// emits NOTHING; when it does not, the fallback materialises through
/// %eax/%ecx staging and a slot is exactly as good as a register. The
/// GlobalAddr bases are the same steal-risk class with a sharper failure
/// mode: vsprintf number()'s digit table homed `digits` in %edx
/// [def..access] — that 2-point holder blocked the loop-carried remainder
/// (born in %edx at the fused div, [div..access]) from the register, the
/// load then unfolded to the 4-instruction `digits+r` materialisation, and
/// the fold's sym form never fired. Denied %edx/%ecx, the base either
/// takes a callee-saved home (reg-base SIB, still a single-instruction
/// load) or none at all (sym form `sym(,%idx,scale)`, base skipped as a
/// dead GlobalAddr) — both leave the caller-saved pool to the index.
pub(crate) fn collect_i686_scratch_denials(func: &IrFunction) -> FxHashSet<u32> {
    let use_counts = count_value_uses(func);
    let stab = analyze_base_stability(func);
    // i686 has no segment indexed emitters: the generic map is its map.
    let m = build_indexed_gep_map(func, &use_counts, &stab, false);
    let mut out: FxHashSet<u32> = m.keys().copied().collect();
    let mut global_addrs: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::GlobalAddr { dest, .. } = inst {
                global_addrs.insert(dest.0);
            }
        }
    }
    for info in m.values() {
        if global_addrs.contains(&info.base.0) {
            out.insert(info.base.0);
        }
    }
    // LOAD dests consuming indexed GEPs: their %edx/%ecx homes are worthless
    // (the access is a single instruction and the value flows through the
    // accumulator either way), while an %edx home at the access point is a
    // PRIORITY INVERSION — it both creates an edx hazard at the load (the
    // store-to-home write) and occupies the register the SIB INDEX needs.
    // vsprintf number()'s digit loop measured exactly this: the digit-char
    // dest took %edx in Phase 2 (loads were never edx hazards there), which
    // blocked the loop-carried remainder (born at the fused div, the load's
    // natural SIB index) from %edx in every later phase — the load unfolded
    // to base+addl staging and the digits GlobalAddr rematerialised inside
    // the loop. Store VALUES are deliberately NOT denied: a register home is
    // read directly by direct_store_src (`movl %edx, mem`), which is a win.
    // Denied values keep every other home path (callee-saved Phases 1/2c/2f,
    // %eax Phase 2e).
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::Load { ptr, dest, .. } = inst {
                if m.contains_key(&ptr.0) {
                    out.insert(dest.0);
                }
            }
        }
    }
    // DIV QUOTIENT dests: a quotient is BORN in %eax (divl/idivl write the
    // quotient to eax, the remainder to edx) — an %edx home is a
    // wrong-birth-register home requiring a pointless `movl %eax,%edx`, and
    // it occupies %edx across the div point exactly where the REMAINDER (the
    // value actually born in %edx) and the div-adjacent index chains need it.
    // number()'s digit loop: the quotient's [div..cast] %edx interval
    // fragmented the register across the remainder->GEP-index chain
    // [div..load], blocking the SIB fold. The quotient keeps %eax (Phase 2e,
    // its birth register) and callee-saved homes — GCC's shape (`movl %eax,
    // %ebp` after the div). Remainder dests are deliberately NOT denied:
    // %edx is THEIR birth register.
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::BinOp {
                dest,
                op: IrBinOp::UDiv | IrBinOp::SDiv,
                ..
            } = inst
            {
                out.insert(dest.0);
            }
        }
    }
    out
}

/// Compute per-block loop depth from the IR's CFG.
///
/// Returns a `Vec<u32>` indexed by block order: depth 0 = not in a loop,
/// depth ≥ 1 = inside at least one natural loop (nested loops accumulate).
/// Uses the standard back-edge + predecessor-walk algorithm: for each back
/// edge (tail → header), every block reachable from `tail` via predecessors
/// (without crossing `header`) is inside that loop.
fn compute_block_loop_depth(func: &IrFunction) -> Vec<u32> {
    let num_blocks = func.blocks.len();
    if num_blocks == 0 {
        return Vec::new();
    }
    // Build successor lists from terminators.
    let mut successors: Vec<Vec<u32>> = vec![Vec::new(); num_blocks];
    for (bi, block) in func.blocks.iter().enumerate() {
        match &block.terminator {
            Terminator::Branch(target) => {
                successors[bi].push(target.0);
            }
            Terminator::CondBranch {
                true_label,
                false_label,
                ..
            } => {
                successors[bi].push(true_label.0);
                successors[bi].push(false_label.0);
            }
            Terminator::Switch { cases, default, .. } => {
                for &(_, target) in cases {
                    successors[bi].push(target.0);
                }
                successors[bi].push(default.0);
            }
            Terminator::IndirectBranch {
                possible_targets, ..
            } => {
                for &target in possible_targets {
                    successors[bi].push(target.0);
                }
            }
            Terminator::Return(_) | Terminator::Unreachable | Terminator::Trap => {}
        }
    }
    // Invert to get predecessors.
    let mut predecessors: Vec<Vec<u32>> = vec![Vec::new(); num_blocks];
    for (src, succs) in successors.iter().enumerate() {
        for &dst in succs {
            if (dst as usize) < num_blocks {
                predecessors[dst as usize].push(src as u32);
            }
        }
    }
    // Find back edges via DFS (postorder-based, same as liveness analysis).
    let mut state: Vec<u8> = vec![0; num_blocks]; // 0=unvisited, 1=visiting, 2=done
    let mut back_edges: Vec<(u32, u32)> = Vec::new();
    for start in 0..num_blocks {
        if state[start] != 0 {
            continue;
        }
        let mut stack: Vec<(u32, u32)> = vec![(start as u32, 0)];
        state[start] = 1;
        while let Some((node, next_idx)) = stack.pop() {
            let succs = &successors[node as usize];
            if next_idx < succs.len() as u32 {
                stack.push((node, next_idx + 1));
                let succ = succs[next_idx as usize];
                if succ as usize >= num_blocks {
                    continue;
                }
                match state[succ as usize] {
                    0 => {
                        state[succ as usize] = 1;
                        stack.push((succ, 0));
                    }
                    1 => {
                        // Back edge: succ is currently on the DFS stack.
                        back_edges.push((node, succ));
                    }
                    _ => {}
                }
            }
        }
        // Mark all visited nodes as done (simple approach: re-walk from start).
        let mut worklist: Vec<u32> = vec![start as u32];
        while let Some(b) = worklist.pop() {
            state[b as usize] = 2;
            for &s in &successors[b as usize] {
                if (s as usize) < num_blocks && state[s as usize] == 1 {
                    worklist.push(s);
                }
            }
        }
    }
    // Compute loop depth: for each back-edge target (header), walk
    // predecessors from the tail without crossing the header.
    let mut depth: Vec<u32> = vec![0; num_blocks];
    let mut tails_of: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    for &(tail, header) in &back_edges {
        tails_of.entry(header).or_default().push(tail);
    }
    for (&header, tails) in &tails_of {
        let mut visited: Vec<bool> = vec![false; num_blocks];
        visited[header as usize] = true;
        depth[header as usize] = depth[header as usize].saturating_add(1);
        let mut worklist: Vec<u32> = Vec::new();
        for &tail in tails {
            if tail == header || visited[tail as usize] {
                continue;
            }
            visited[tail as usize] = true;
            depth[tail as usize] = depth[tail as usize].saturating_add(1);
            worklist.push(tail);
        }
        while let Some(b) = worklist.pop() {
            for &pred in &predecessors[b as usize] {
                if (pred as usize) < num_blocks && !visited[pred as usize] {
                    visited[pred as usize] = true;
                    depth[pred as usize] = depth[pred as usize].saturating_add(1);
                    worklist.push(pred);
                }
            }
        }
    }
    depth
}

/// Union of the per-kind folded-GEP consumption links (index + base) for
/// backends that fold BOTH forms. Each backend must pass exactly the links
/// for the forms its emitter actually consumes at the access position;
/// extending intervals for a form the emitter re-materialises only adds
/// register pressure (x86-64 `check_gpr_leaf_param_codegen::pointer_mix`
/// regressed +2 callee-saves when the INDEX extension was applied blindly).
pub(crate) fn collect_folded_gep_links_all(
    func: &IrFunction,
    seg_indexed: bool,
) -> FxHashMap<u32, Vec<u32>> {
    let mut out = collect_gep_fold_base_links(func);
    // Indexed folds consume BOTH the base and the index at the Load/Store
    // access position (the IR records their last uses at the folded-away
    // GEP).  Extending only the index leaves the base register free for
    // reuse between the GEP and the access on backends that emit the
    // indexed memory operand directly (arm, i686 SIB).
    let use_counts = count_value_uses(func);
    let stab = analyze_base_stability(func);
    let m = build_indexed_gep_map(func, &use_counts, &stab, seg_indexed);
    // A Copy dest used as a folded SIB index is a materialization of
    // another value. Extending the Copy dest's live range to the
    // Load/Store consumer (through `folded_index_uses` as a hidden read)
    // makes the Copy dest occupy a register across the loop, displacing
    // other loop-carried values that need the register more.
    //
    // The RA's `build_coalesce_groups` grants overlap tolerance for ALL
    // Copy edges (single-def Copy dests are bit-identical to their
    // source, so sharing one home is sound — the `def_le_1` guard in
    // the accept loop's `edge_pair` closure protects multi-def phi-elim
    // Copy dests). This means every single-def Copy dest is coalesced
    // onto its source's home. The source's register — already extended
    // to the Load/Store through the source's own hidden read or visible
    // uses — covers the access. The Copy dest's hidden read is therefore
    // REDUNDANT for all single-def Copy dests: filtering them from the
    // index links removes the register pressure without breaking
    // correctness.
    //
    // Multi-def Copy dests (phi-elim, def_count > 1) do NOT get overlap
    // tolerance — they rewrite the shared home at every definition. They
    // are NOT coalesced with their source and NEED their hidden read to
    // stay live at the Load/Store. They are kept in the map for
    // correctness (filtering them broke the benchmark output gate in
    // Attempt 13).
    //
    // The SIB fold itself still fires at the emitter (the emitter
    // checks `can_indexed_addr_fold` independently), so filtering these
    // indices here corrects the RA input without disabling the fold.
    let mut copy_dests: FxHashSet<u32> = FxHashSet::default();
    let mut def_counts: FxHashMap<u32, u32> = FxHashMap::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Some(dest) = inst.dest() {
                *def_counts.entry(dest.0).or_insert(0) += 1;
            }
            if let Instruction::Copy { dest, .. } = inst {
                copy_dests.insert(dest.0);
            }
        }
    }
    for (dest, info) in &m {
        out.entry(info.base.0).or_default().push(*dest);
        // Filter the single-def Copy dest index: the RA coalesces it with
        // its source (overlap tolerance for Copy edges, Attempt 28), so the
        // source's register covers the folded access and the Copy dest's
        // hidden read is redundant. Multi-def (phi-elim) Copy dests are
        // KEPT here: they are not coalesced with their source, and their
        // hidden read is conditionally skipped at the liveness level
        // (extend_hidden_operand_reads) when the source already covers the
        // access — the precise condition the RA's COPYEDGE diagnostics
        // revealed (expat overlap=true, shard-b overlap=false).
        let is_redundant_copy = copy_dests.contains(&info.index.0)
            && def_counts.get(&info.index.0).copied().unwrap_or(0) == 1;
        if !is_redundant_copy {
            out.entry(info.index.0).or_default().push(*dest);
        }
    }
    // Register-offset symbol folds consume the OFFSET register at the access
    // exactly like an index. The links map must be a SUPERSET of what the
    // emitter finally accepts, so it is built here from a map without the
    // GOT/TLS/absolute exclusions (a retained link only over-constrains the
    // allocator, never under-constrains — same argument as the cmp-replay
    // operand links in the x86 prologue).
    {
        let no_exclusions: FxHashSet<String> = FxHashSet::default();
        let unfiltered = build_global_addr_map(func, &no_exclusions, None);
        if !unfiltered.is_empty() {
            let reg_off = build_reg_offset_sym_map(func, &unfiltered);
            // The symbol arm is only ever TAKEN after the deadening pass
            // removed the `Add`, and deadening statically requires (a) every
            // use of the `Add` to be the base of a mapped indexed GEP and
            // (b) no store consumer among those GEPs.  Both tests are
            // RA-independent, so an `Add` that fails them here can NEVER
            // need the offset register at the access — linking it anyway
            // extended `cur`'s interval through the whole window loop and
            // moved the allocation of a DORMANT build (one extra
            // register copy in ra01_global_match, pinned by row 2 of
            // check_reg_off_sym_fold.sh).  An `Add` that passes them may
            // still be refused dynamically; its links are then the
            // documented harmless over-constraint.
            if !reg_off.is_empty() {
                let mut base_gep_uses: FxHashMap<u32, u32> = FxHashMap::default();
                for info in m.values() {
                    if reg_off.contains_key(&info.base.0) {
                        *base_gep_uses.entry(info.base.0).or_insert(0) += 1;
                    }
                }
                let mut store_fed: FxHashSet<u32> = FxHashSet::default();
                for block in &func.blocks {
                    for inst in &block.instructions {
                        if let Instruction::Store { ptr, .. } = inst {
                            if let Some(info) = m.get(&ptr.0) {
                                store_fed.insert(info.base.0);
                            }
                        }
                    }
                }
                for (dest, info) in &m {
                    let Some(ro) = reg_off.get(&info.base.0) else {
                        continue;
                    };
                    let total = use_counts.get(info.base.0 as usize).copied().unwrap_or(0);
                    let gep_uses = base_gep_uses.get(&info.base.0).copied().unwrap_or(0);
                    if total == gep_uses && !store_fed.contains(&info.base.0) {
                        out.entry(ro.off.0).or_default().push(*dest);
                    }
                }
            }
        }
    }
    if std::env::var_os("CCC_DEBUG_FOLDED_INDEX").is_some() {
        let mut links: Vec<(&u32, &Vec<u32>)> = out.iter().collect();
        links.sort_unstable();
        lccc::cli::stderr_line(format_args!(
            "[FOLDLINKS] fn={} links={} indexed_gep_map={}",
            func.name,
            links.len(),
            m.len()
        ));
        for (operand, dests) in links {
            lccc::cli::stderr_line(format_args!(
                "[FOLDLINKS]   operand=v{} consumers={:?}",
                operand, dests
            ));
        }
        // Debug: show Copy dests in the indexed GEP map with use/def counts.
        let mut copy_dests: FxHashSet<u32> = FxHashSet::default();
        let mut def_counts: FxHashMap<u32, u32> = FxHashMap::default();
        for block in &func.blocks {
            for inst in &block.instructions {
                if let Some(dest) = inst.dest() {
                    *def_counts.entry(dest.0).or_insert(0) += 1;
                }
                if let Instruction::Copy { dest, .. } = inst {
                    copy_dests.insert(dest.0);
                }
            }
        }
        for (dest, info) in &m {
            if copy_dests.contains(&info.index.0) {
                lccc::cli::stderr_line(format_args!(
                    "[FOLDCOPY] fn={} gep_dest=v{} index=v{} use_cnt={} def_cnt={}",
                    func.name,
                    dest,
                    info.index.0,
                    use_counts.get(info.index.0 as usize).copied().unwrap_or(0),
                    def_counts.get(&info.index.0).copied().unwrap_or(0),
                ));
            }
        }
    }
    out
}

/// Admit Copy/Phi-rooted indices when `full_ty` proves the source type.
/// The fold itself is a code-size/address-generation win; the allocator must
/// not promote the Copy materialization as an independent hot value. The
/// folded-read liveness contract and same-value coalescing keep the source
/// home valid at the actual Load/Store consumer, while the allocator's
/// loop-redefinition guard prevents spending scarce registers on values whose
/// definitions execute again each iteration.
const COPY_INDEX_FOLD_ENABLED: bool = true;

/// Whether a memory base is derived from a fixed or dynamic stack
/// allocation. For stack-local arrays, the original address can remain a
/// direct frame-relative SIB operand (for example disp(%rsp,index,scale)).
/// Peeling a phi-eliminated index there can force the backend to materialise
/// the frame address into a GPR and spill it, which is strictly worse.
/// Follow only address/value transport definitions; loads, calls and external
/// parameters are leaves.
fn base_has_stack_allocation_origin(
    stab: &BaseStability,
    defs: &FxHashMap<u32, Vec<&Instruction>>,
    base: u32,
) -> bool {
    let mut visited: FxHashSet<u32> = FxHashSet::default();
    let mut pending = vec![base];
    while let Some(value) = pending.pop() {
        if !visited.insert(value) {
            continue;
        }
        if stab.is_alloca.contains(&value) {
            return true;
        }
        let Some(value_defs) = defs.get(&value) else {
            continue;
        };
        for def in value_defs {
            match def {
                Instruction::Copy {
                    src: Operand::Value(source),
                    ..
                }
                | Instruction::Cast {
                    src: Operand::Value(source),
                    ..
                } => pending.push(source.0),
                Instruction::GetElementPtr { base, .. } => pending.push(base.0),
                // A pointer loaded from a local pointer slot may itself be
                // stack-derived. Following the slot address is conservative:
                // any Alloca-origin slot disqualifies the SIB Copy-root peel.
                Instruction::Load { ptr, .. } => pending.push(ptr.0),
                Instruction::BinOp {
                    op: IrBinOp::Add | IrBinOp::Sub,
                    lhs,
                    rhs,
                    ..
                } => {
                    for operand in [lhs, rhs] {
                        if let Operand::Value(source) = operand {
                            pending.push(source.0);
                        }
                    }
                }
                Instruction::Phi { incoming, .. } => {
                    for (operand, _) in incoming {
                        if let Operand::Value(source) = operand {
                            pending.push(source.0);
                        }
                    }
                }
                Instruction::Select {
                    true_val,
                    false_val,
                    ..
                } => {
                    for operand in [true_val, false_val] {
                        if let Operand::Value(source) = operand {
                            pending.push(source.0);
                        }
                    }
                }
                Instruction::Alloca { .. } | Instruction::DynAlloca { .. } => return true,
                _ => {}
            }
        }
    }
    false
}

/// Copy/Phi-rooted SIB indexes that the allocator can safely home.
///
/// This proof mirrors `collect_safe_folded_index_homes` in regalloc:
/// multiple definitions, every definition a Copy, exactly one visible use,
/// and not itself the source of another Copy. A propagated type alone is not
/// enough: admitting a multi-use Copy web extends hidden-read liveness across
/// unrelated accesses and can evict loop invariants from the GPR set.
fn collect_safe_copy_index_roots(func: &IrFunction, stab: &BaseStability) -> FxHashSet<u32> {
    let mut use_counts: FxHashMap<u32, u32> = FxHashMap::default();
    let mut copy_def_counts: FxHashMap<u32, u32> = FxHashMap::default();
    let mut copy_sources: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            for_each_operand_in_instruction(inst, |op| {
                if let Operand::Value(value) = op {
                    *use_counts.entry(value.0).or_insert(0) += 1;
                }
            });
            if let Instruction::Copy { dest, src } = inst {
                *copy_def_counts.entry(dest.0).or_insert(0) += 1;
                if let Operand::Value(source) = src {
                    copy_sources.insert(source.0);
                }
            }
        }
        for_each_operand_in_terminator(&block.terminator, |op| {
            if let Operand::Value(value) = op {
                *use_counts.entry(value.0).or_insert(0) += 1;
            }
        });
    }

    stab.def_count
        .iter()
        .filter_map(|(&value, &definitions)| {
            (definitions > 1
                && copy_def_counts.get(&value).copied() == Some(definitions)
                && use_counts.get(&value).copied() == Some(1)
                && !copy_sources.contains(&value)
                && !stab.is_param.contains(&value))
            .then_some(value)
        })
        .collect()
}

/// A safe Copy/Phi index may keep a hidden register read only for one GEP.
/// Multiple GEP consumers extend that root across unrelated accesses and
/// reintroduce the register-pressure regression this gate prevents.
fn retain_single_consumer_copy_index_roots(
    map: &mut FxHashMap<u32, IndexedGepInfo>,
    safe_roots: &FxHashSet<u32>,
) {
    if safe_roots.is_empty() || map.is_empty() {
        return;
    }
    let mut consumers: FxHashMap<u32, u32> = FxHashMap::default();
    for info in map.values() {
        if safe_roots.contains(&info.index.0) {
            *consumers.entry(info.index.0).or_insert(0) += 1;
        }
    }
    map.retain(|_, info| {
        !safe_roots.contains(&info.index.0) || consumers.get(&info.index.0).copied() == Some(1)
    });
}

fn build_indexed_gep_map(
    func: &IrFunction,
    use_counts: &[u32],
    stab: &BaseStability,
    seg_indexed: bool,
) -> FxHashMap<u32, IndexedGepInfo> {
    if env_flag_set("CCC_NO_GEP_FOLD") {
        return FxHashMap::default();
    }

    let defs = index_single_defs(func, stab);
    // Build the complete definition graph once. It is shared by the stack
    // provenance walk and by the late direct-Copy-root guard below.
    let mut base_defs: FxHashMap<u32, Vec<&Instruction>> = FxHashMap::default();
    let mut copy_def_counts: FxHashMap<u32, u32> = FxHashMap::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Some(dest) = inst.dest() {
                base_defs.entry(dest.0).or_default().push(inst);
            }
            if let Instruction::Copy { dest, .. } = inst {
                *copy_def_counts.entry(dest.0).or_insert(0) += 1;
            }
        }
    }
    let mut stack_sib_copy_roots: FxHashSet<u32> = copy_def_counts
        .into_iter()
        .filter_map(|(value, copies)| {
            let definitions = stab.def_count.get(&value).copied().unwrap_or(0);
            (definitions > 1 && copies == definitions).then_some(value)
        })
        .collect();
    // An explicit SSA Phi is a multi-input index root even though it has one
    // IR definition. Stack-local Phi roots need the same pre-peel protection
    // as phi-eliminated multi-def Copies; otherwise the pointer-ring Cast
    // peel replaces a direct frame-relative SIB index with LEA+spill traffic.
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::Phi { dest, .. } = inst {
                stack_sib_copy_roots.insert(dest.0);
            }
        }
    }
    // GEPs sharing a base reuse the result; provenance traversal is not
    // repeated for every access in the same function.
    let mut stack_base_cache: FxHashMap<u32, bool> = FxHashMap::default();
    // Only allocator-provable Copy/Phi roots may use the propagated-type
    // peel. Type evidence establishes value semantics, not register-home
    // economics; those require a separate single-use Copy-web proof.
    let safe_copy_index_roots = if COPY_INDEX_FOLD_ENABLED {
        collect_safe_copy_index_roots(func, stab)
    } else {
        FxHashSet::default()
    };
    // Full (Copy/Phi-propagated) types for the `index_ty` field of every
    // info below; unlike `val_ty` this must cover values whose defining
    // instruction carries no result type (the peel can root at a Copy/Phi).
    // Missing entries mean "no evidence" and become the documented `I64`
    // wide default at the construction sites.
    let full_ty = crate::backend::common::compute_value_type_map(func);
    // Static type of every defined value (multi-def accumulator-flow values
    // included: all defs of one value share a type). The cast peel below
    // needs the SOURCE value's own type, not merely the cast's `from_ty`.
    let val_ty: FxHashMap<u32, IrType> = func
        .blocks
        .iter()
        .flat_map(|b| b.instructions.iter())
        .filter_map(|i| Some((i.dest()?.0, i.result_type()?)))
        .collect();
    // Must be captured by `resolve_index`: when set, add/sub peeling is
    // skipped so the SIB index stays the add's RESULT (the pre-PF-06
    // behaviour). The later `iv_in_add = None` rewrite only dropped the
    // soundness gates and left the peeled `disp` in place — inverted.
    let pf06_add_peel_disabled = env_flag_set("CCC_NO_PF06_ADD_PEEL");
    let pointer_ring_peel = crate::common::types::target_elf_machine() == 62 // EM_X86_64
        && crate::common::types::target_ptr_size() == 8;

    // Resolve offset → (index, shift, displacement, iv_in_add, add_result).
    // Multi-def offsets are a plain index (shift 0, disp 0, no iv_in_add);
    // we refuse to inspect a non-unique definition.
    //
    // `iv_in_add` is `Some(iv)` ONLY when an `add(iv, const)` was peeled,
    // so the SIB fold becomes `disp(base, iv, scale)` and we must verify
    // the GEP base does NOT transitively depend on `iv` (else the index
    // gets double-counted). For all other shapes (plain `iv`, `iv*2^k`,
    // `add(iv,iv)`) the SIB is `0(base, iv, scale)` and the index is
    // counted exactly once regardless of the base, so no soundness check
    // is needed.
    //
    // `add_result` is the SSA value id of the add's RESULT (the input to
    // the next peel step, e.g. the shl). It's used by the soundness gate
    // to detect iv-update Copies: `v_iv = copy(v_add_result)`. The RA
    // would coalesce `v_iv` and `v_add_result`, and the scheduler may
    // move the coalesced add before the SIB load — reading the new iv
    // value instead of the old.
    let resolve_index = |off_id: u32,
                         stack_local_base: bool|
     -> Option<(Value, u8, i64, Option<u32>, Option<u32>)> {
        // Peel power-of-2 scalings and widening integer casts RECURSIVELY
        // (session 27): `p[i*8]` lowers to Shl(Shl(i,1),2) / Mul(i,8) chains
        // whose intermediates are accumulator-flow values with no register
        // home. Peeling to the natural index (typically the loop IV,
        // which IS homed) enables `mem(%base,%iv,8)` instead of
        // materialising the scaled offset. The accumulated shift must
        // fit the SIB scale field (≤3); when it does not, stop peeling
        // and use the current value as the index.
        //
        // PF-06 (session 70 attempted; v7 implements soundly): peel
        // through `add(iv, const)` — the `(j+1)*4` shape from `a[j+1]` —
        // recording the constant as a displacement scaled by the
        // accumulated shift at the add's position (`const << shift`).
        // This allows `4(%base,%j,4)` instead of a separate
        // `leaq 0(,%rax,4),%r12` every iteration.
        // A load whose only use is the cast is fused with it (`movzbl` writes
        // the extended value) and never materialised on its own, so it never
        // holds the register an indexed fold reads.  Peeling to it made every
        // such fold fail at emission after the RA had already dropped the
        // GEP's candidacy: the address was rebuilt with two `lea`s and stored
        // to a dead stack home (glibc_strstr's `shift_table[hay[h + n - 1]]`).
        // The cast result is the register-resident index; stop there.
        let single_use_load = |v: u32| {
            matches!(defs.get(&v).copied(), Some(Instruction::Load { .. }))
                && use_counts.get(v as usize).copied() == Some(1)
        };
        let mut id = off_id;
        let mut shift: u8 = 0;
        let mut disp: i64 = 0;
        let mut iv_in_add: Option<u32> = None;
        let mut add_result: Option<u32> = None;
        loop {
            let Some(inst) = defs.get(&id).copied() else {
                break;
            };
            match inst {
                // Cast peel. The peeled index is later extended to 64 bits
                // by `ensure_sib_index_form` according to ITS OWN type, so
                // the peel is sound only when that extension reproduces the
                // cast chain's value exactly:
                //   * `from_ty` must really be the source value's type (a
                //     cast whose `from_ty` disagrees with the def is a width
                //     lie the peel must not trust);
                //   * a same-signedness widening keeps the extension domain
                //     (sext.sext == sext, zext.zext == zext);
                //   * an unsigned->signed WIDENING is also fine: the zero
                //     extended value is non-negative in the wider type, so
                //     any later extension of it equals zext of the root.
                // Everything else changes the meaning of the root's bits.
                // `I32 -> U32 -> I64` (i.e. `t[(unsigned) i]`) peeled to the
                // I32 root and was SIGN-extended: `t[(unsigned char) c]` with
                // `c = -1` addressed `t[-1]` instead of `t[255]`. That shape
                // is every character/CRC/tolower table lookup.
                Instruction::Cast {
                    src: Operand::Value(v),
                    from_ty,
                    to_ty,
                    ..
                // The type relation is the shared
                // `IrType::cast_preserves_integer_value`, provably identical to
                // the inline restatement it replaces (both reduce to: identity,
                // or a widening whose extension domain is unchanged). It is
                // shared with `iv_strength_reduce`, which used to carry a
                // weaker `to_ty.size() >= from_ty.size()` version of this same
                // rule and miscompiled `p[(int32_t)i]` across a `uint32_t` wrap
                // (IVSR-DOMAIN-1). `val_ty` is this peel's own extra obligation
                // and stays here: a cast whose `from_ty` disagrees with the
                // source value's real type is a width lie the peel must not
                // trust.  For a value whose defining instruction carries no
                // result type (a Copy/Phi root) `val_ty` has no entry; the
                // propagated `full_ty` map is then the value's real type and
                // is accepted as the same evidence — this is what lets
                // `t[i*4]` whose index arrived through a Copy (the common
                // loop-counter shape) fold to `t(%base,%idx,4)` instead of
                // materialising the widened offset.
                //
                // A pointer-width signedness reinterpretation preserves the
                // address bits even when it changes the mathematical integer.
                // Enable this extra peel on x86-64, where it exposes Add/Sub
                // displacements to SIB addressing. Keep ILP32's old policy:
                // extending index live ranges there was measured unprofitable.
                // Normalized byte-copy chains in setcc/cmov fusion must stay
                // recognized as freeing these offset registers changes RA.
                //
                // Copy/Phi roots are admitted only through the propagated type map.
                } if (val_ty.get(&v.0) == Some(&from_ty)
                    || (val_ty.get(&v.0).is_none()
                        && ((safe_copy_index_roots.contains(&v.0)
                            && full_ty.get(&v.0) == Some(&from_ty))
                            || (from_ty.size() == 8
                                && to_ty.size() == 8
                                && !from_ty.is_float()
                                && !to_ty.is_float()))))
                    && (from_ty.cast_preserves_integer_value(*to_ty)
                        || (pointer_ring_peel && from_ty.cast_preserves_offset_value(*to_ty)))
                    // A stack-local multi-def Copy root keeps the Cast as
                    // the index, preserving direct disp(%rsp,index,scale).
                    // Do this before the peel: removing the GEP afterwards
                    // loses the existing frame-relative addressing mode.
                    && !(stack_local_base && stack_sib_copy_roots.contains(&v.0))
                    && !single_use_load(v.0) =>
                {
                    id = v.0;
                }
                Instruction::BinOp {
                    op: IrBinOp::Shl,
                    lhs: Operand::Value(idx),
                    rhs: Operand::Const(c),
                    ty,
                    ..
                } => {
                    if !scale_ring_is_linear(*ty, func.pass_policy.wrap_signed_overflow) {
                        break;
                    }
                    let k = c.to_i64()?;
                    if k < 0 || (shift as i64) + k > 3 {
                        break;
                    }
                    shift += k as u8;
                    // Do NOT scale `disp` here: the shift applies to the
                    // index (iv), not to the displacement. A displacement
                    // from an outer add is already scaled by the shift at
                    // the add's position; a displacement from an inner add
                    // (shl(add(iv,const),k)) is scaled at the add point.
                    id = idx.0;
                }
                Instruction::BinOp {
                    op: IrBinOp::Mul,
                    lhs: Operand::Value(idx),
                    rhs: Operand::Const(c),
                    ty,
                    ..
                }
                | Instruction::BinOp {
                    op: IrBinOp::Mul,
                    lhs: Operand::Const(c),
                    rhs: Operand::Value(idx),
                    ty,
                    ..
                } => {
                    if !scale_ring_is_linear(*ty, func.pass_policy.wrap_signed_overflow) {
                        break;
                    }
                    let n = c.to_i64()?;
                    if n <= 0 || !(n as u64).is_power_of_two() {
                        break;
                    }
                    let z = (n as u64).trailing_zeros();
                    if (shift as u32) + z > 3 {
                        break;
                    }
                    shift += z as u8;
                    // Same rationale: do NOT scale `disp`.
                    id = idx.0;
                }
                // Self-addition doubling: the frontend strength-reduces
                // `i*2` to `Add(i,i)`; peeling it as one more scale bit
                // reaches the homed loop IV underneath (`p[i*2]` int loads
                // arrive as Shl(Add(i,i),2) = shift 3).
                Instruction::BinOp {
                    op: IrBinOp::Add,
                    lhs: Operand::Value(a),
                    rhs: Operand::Value(b),
                    ty,
                    ..
                } if a == b && shift < 3 => {
                    if !scale_ring_is_linear(*ty, func.pass_policy.wrap_signed_overflow) {
                        break;
                    }
                    shift += 1;
                    // Same: do NOT scale `disp`.
                    id = a.0;
                }
                // PF-06 (v7): `add(iv, const)` and `sub(iv, const)` peeling.
                // Records the constant as a displacement SCALED BY THE
                // ACCUMULATED SHIFT at this point: `disp = ±const << shift`.
                // For the two shapes this produces:
                //
                //   * `add(shl(iv, k), D)` — peel add first, shift=0,
                //     so disp = D. Then peel shl, shift=k. Final:
                //     disp=D, shift=k. SIB `D(base, iv, 2^k)`.
                //   * `shl(add(iv, C), k)` — peel shl first, shift=k.
                //     Then peel add, disp = C << k. Final: disp=C<<k,
                //     shift=k. SIB `(C<<k)(base, iv, 2^k)`.
                //
                // Soundness: when the GEP's base also contains `iv`, the
                // SIB double-counts: `disp(base, iv, scale)` evaluates to
                // `base + iv*scale + disp`, and if `base = p + iv*scale_a`,
                // the total is `p + iv*(scale_a + scale) + disp` — but the
                // intended semantics is `base + (iv + const)*scale`,
                // i.e. `p + iv*scale_a + iv*scale + const*scale`.
                // These ARE equal when `disp = const*scale`, i.e. when
                // disp is correctly computed as `const << shift_at_add`.
                //
                // So the fold IS sound in this case too. But to be
                // defensive (and to match the previous session's
                // observation of 5 regression failures whose shape we
                // could not reproduce here), we record `iv_in_add =
                // Some(iv_id)` and require a soundness check at the call
                // site that the GEP base's SSA chain does not include
                // the IV — UNLESS the chain is unanalysable, in which
                // case we trust the math.
                Instruction::BinOp {
                    op: IrBinOp::Add,
                    lhs: Operand::Value(idx),
                    rhs: Operand::Const(c),
                    ty,
                    ..
                }
                | Instruction::BinOp {
                    op: IrBinOp::Add,
                    lhs: Operand::Const(c),
                    rhs: Operand::Value(idx),
                    ty,
                    ..
                } => {
                    if !scale_ring_is_linear(*ty, func.pass_policy.wrap_signed_overflow) {
                        break;
                    }
                    // Already saw an add(iv, const) — refuse nested adds.
                    if iv_in_add.is_some() {
                        break;
                    }
                    let k = c.to_i64()?;
                    // Scale by the accumulated shift at this point.
                    let scaled = if shift == 0 {
                        k
                    } else {
                        let scale_factor = 1i64 << shift;
                        match k.checked_mul(scale_factor) {
                            Some(v) => v,
                            None => break,
                        }
                    };
                    if !is_i32_disp(scaled) {
                        break;
                    }
                    disp = match disp.checked_add(scaled) {
                        Some(v) => v,
                        None => break,
                    };
                    if !is_i32_disp(disp) {
                        break;
                    }
                    // Record the add's RESULT (the current `id` before we
                    // reassign to the add's input `idx`). The soundness gate
                    // uses this to detect iv-update Copies
                    // `v_iv = copy(v_add_result)`.
                    add_result = Some(id);
                    iv_in_add = Some(idx.0);
                    id = idx.0;
                }
                // PF-06 (v7): `sub(iv, const)` is the same as
                // `add(iv, -const)`. Records `disp = -const << shift`.
                // Same soundness gate as Add applies via `iv_in_add`.
                Instruction::BinOp {
                    op: IrBinOp::Sub,
                    lhs: Operand::Value(idx),
                    rhs: Operand::Const(c),
                    ty,
                    ..
                } => {
                    if !scale_ring_is_linear(*ty, func.pass_policy.wrap_signed_overflow) {
                        break;
                    }
                    if pf06_add_peel_disabled {
                        break;
                    }
                    if iv_in_add.is_some() {
                        break;
                    }
                    let k = c.to_i64()?;
                    let neg_k = match k.checked_neg() {
                        Some(v) => v,
                        None => break,
                    };
                    let scaled = if shift == 0 {
                        neg_k
                    } else {
                        let scale_factor = 1i64 << shift;
                        match neg_k.checked_mul(scale_factor) {
                            Some(v) => v,
                            None => break,
                        }
                    };
                    if !is_i32_disp(scaled) {
                        break;
                    }
                    disp = match disp.checked_add(scaled) {
                        Some(v) => v,
                        None => break,
                    };
                    if !is_i32_disp(disp) {
                        break;
                    }
                    add_result = Some(id);
                    iv_in_add = Some(idx.0);
                    id = idx.0;
                }
                _ => break,
            }
        }
        Some((Value(id), shift, disp, iv_in_add, add_result))
    };

    let mut map: FxHashMap<u32, IndexedGepInfo> = FxHashMap::default();
    // PF-06 soundness precomputation: for each `add(iv, const)` we peeled,
    // we need to refuse the fold when `iv` and the add's RESULT are
    // copy-coalesceable. The RA coalesces `v_iv = copy v_add_result`
    // because the add's result dies at that copy and the iv is reborn.
    // After coalescing, the add `v_add_result = v_iv + const` becomes an
    // in-place `add $const, %reg` that overwrites the iv's register. If
    // the scheduler places this add BEFORE the SIB load (which uses the
    // iv's register as the SIB index), the SIB reads the NEW iv value
    // (= old iv + const) instead of the OLD iv value — a miscompile.
    //
    // The fix: scan the function for any `Copy { dest: iv, src: v49 }`
    // shape and record the (iv, v49) pairs. If the add's result is in
    // that set, refuse the fold.
    //
    // This catches the accumulator_pointer_load case:
    //   v49 = add(v69, 1); v51 = gep(v50, v49); v52 = load(v51);
    //   ...; v69 = copy(v49)   <-- iv-update Copy uses v49 -> refuse.
    //
    // It does NOT catch the prefix_sum case (which is sound):
    //   v11 = sub(v25, 1); v13 = shl(v11, 2); v14 = gep(v2, v13); v15 = load(v14);
    //   ...; v24 = add(v25, 1); v25 = copy(v24)   <-- iv-update uses v24, NOT v11.
    //
    // Kill switch: `CCC_NO_PF06_ADD_PEEL` (any non-empty value) disables
    // ONLY the add(iv, const) / sub(iv, const) peeling. The flag is
    // captured by `resolve_index` above so the peel itself is skipped,
    // not merely the soundness gates that used to wrap it.
    let mut iv_coalesce_pairs: FxHashSet<(u32, u32)> = FxHashSet::default();
    if !pf06_add_peel_disabled {
        for block in &func.blocks {
            for inst in &block.instructions {
                if let Instruction::Copy {
                    dest,
                    src: Operand::Value(src_v),
                } = inst
                {
                    iv_coalesce_pairs.insert((dest.0, src_v.0));
                }
                // Also handle Cast (the RA may coalesce across a no-op cast):
                // `v_iv = cast(v49)` where the cast preserves the value.
                // Be conservative: any Cast into v_iv counts.
                if let Instruction::Cast {
                    dest,
                    src: Operand::Value(src_v),
                    ..
                } = inst
                {
                    iv_coalesce_pairs.insert((dest.0, src_v.0));
                }
            }
        }
    }

    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::GetElementPtr {
                dest,
                base,
                offset: Operand::Value(off),
                ..
            } = inst
            {
                let stack_local_base = *stack_base_cache
                    .entry(base.0)
                    .or_insert_with(|| base_has_stack_allocation_origin(stab, &base_defs, base.0));
                let Some((index, shift, disp, iv_in_add, add_result)) =
                    resolve_index(off.0, stack_local_base)
                else {
                    continue;
                };
                // PF-06 soundness gate 1: when `add(iv, const)` was
                // peeled, verify the GEP base does NOT transitively
                // contain `iv` (the IV would be double-counted by the
                // SIB index slot — see the comment above
                // `base_chain_contains_iv`).
                //
                // PF-06 kill switch: when disabled, pretend no add was
                // peeled (treat the resolved iv as a regular index).
                let iv_in_add = if pf06_add_peel_disabled {
                    None
                } else {
                    iv_in_add
                };
                if let Some(iv_id) = iv_in_add {
                    if base_chain_contains_iv(&defs, base.0, iv_id) {
                        continue;
                    }
                    // PF-06 soundness gate 2: refuse the fold when the
                    // add's RESULT (`add_result`, the value fed into the
                    // next peel step) is used as the source of a Copy/Cast
                    // whose dest is the IV. The RA would coalesce the
                    // add's result with the IV, and the scheduler may
                    // place the coalesced add BEFORE the SIB load —
                    // reading the new IV value instead of the old.
                    //
                    // Note: we check (iv_id, add_result) — NOT
                    // (iv_id, off.0). The iv-update Copy uses the add's
                    // RESULT, which is the value BEFORE the shl/mul
                    // outer peel steps. `off.0` is the OUTERMOST value
                    // (e.g. the shl's result), which is NOT what the
                    // iv-update Copy uses.
                    if let Some(ar) = add_result {
                        if iv_coalesce_pairs.contains(&(iv_id, ar)) {
                            // Retarget instead of refusing. The offset
                            // chain semantically IS
                            // `base + add_result << shift` here (the
                            // peel walked through the add: address =
                            // base + ((iv + k) << shift_at_add) <<
                            // shift_after = base + add_result <<
                            // shift_final; disp held only the add's own
                            // `k << shift_at_add` because nested adds
                            // are refused above, so dropping it and
                            // indexing by the add's result is exact).
                            // The old-iv SIB form `k<<(base, iv, scale)`
                            // would read the iv's register after the
                            // coalesced in-place add overwrote it; the
                            // retargeted form reads the register the add
                            // WROTE, and liveness of add_result extends
                            // to the access (can_indexed_addr_fold), so
                            // the add is ordered before the SIB by a
                            // true dependence — no scheduling hazard
                            // regardless of block layout. This is the
                            // `i++; a[i]` post-increment scan shape
                            // (linux_find_bit: 2 extra instructions per
                            // scanned word; GCC folds it too).
                            map.insert(
                                dest.0,
                                IndexedGepInfo {
                                    base: *base,
                                    index: Value(ar),
                                    index_ty: full_ty.get(&ar).copied().unwrap_or(IrType::I64),
                                    shift,
                                    disp: 0,
                                    orig_offset: *off,
                                    access_tys: Vec::new(),
                                    feeds_store: false,
                                },
                            );
                            continue;
                        }
                    }
                }
                map.insert(
                    dest.0,
                    IndexedGepInfo {
                        base: *base,
                        index,
                        index_ty: full_ty.get(&index.0).copied().unwrap_or(IrType::I64),
                        shift,
                        disp,
                        orig_offset: *off,
                        access_tys: Vec::new(),
                        feeds_store: false,
                    },
                );
            }
        }
    }
    if map.is_empty() {
        return map;
    }

    retain_indexed_ptr_only_uses(func, &mut map, seg_indexed);
    retain_stable_indexed(func, use_counts, stab, &mut map);
    propagate_stable_aliases(func, stab, &mut map);
    retain_indexed_ptr_only_uses(func, &mut map, seg_indexed);
    retain_used(&mut map, use_counts);
    retain_single_consumer_copy_index_roots(&mut map, &safe_copy_index_roots);
    // Do not discard a direct Copy/Phi index merely because its GEP base is
    // stack-local. Such an index is already the visible GEP operand and can
    // use the ordinary frame-relative SIB form (disp(%rsp,index,scale)).
    // Only the Cast peel above is restricted: that is the path which changes
    // the register-home identity and can introduce an unnecessary base LEA.
    if map.is_empty() {
        return map;
    }

    // Consumer-access profile: every surviving entry is consumed exclusively
    // by Load/Store (retained above).  Record each consumer's access type and
    // whether any consumer is a Store, so can_indexed_addr_fold can ask the
    // backend whether its indexed emitter accepts EVERY access shape before
    // the GEP's emission is skipped and its offset chain declared dead.
    {
        let mut access: FxHashMap<u32, (Vec<IrType>, bool)> = FxHashMap::default();
        let mut postinc_long_store: FxHashSet<u32> = FxHashSet::default();
        for block in &func.blocks {
            let mut gep_pos: FxHashMap<u32, usize> = FxHashMap::default();
            let mut def_pos: FxHashMap<u32, usize> = FxHashMap::default();
            for (idx, inst) in block.instructions.iter().enumerate() {
                if let Some(d) = inst.dest() {
                    def_pos.insert(d.0, idx);
                }
                if let Instruction::GetElementPtr { dest, .. } = inst {
                    gep_pos.insert(dest.0, idx);
                }
                let (ptr, ty, is_store, is_default_seg) = match inst {
                    Instruction::Load {
                        ptr,
                        ty,
                        seg_override,
                        ..
                    } => (
                        ptr,
                        ty,
                        false,
                        *seg_override == crate::common::types::AddressSpace::Default,
                    ),
                    Instruction::Store {
                        ptr,
                        ty,
                        seg_override,
                        ..
                    } => (
                        ptr,
                        ty,
                        true,
                        *seg_override == crate::common::types::AddressSpace::Default,
                    ),
                    _ => continue,
                };
                if is_store && is_default_seg {
                    if let (Some(&gp), Some(info)) = (gep_pos.get(&ptr.0), map.get(&ptr.0)) {
                        if idx > gp + 2
                            && block.instructions[(idx + 1)..].iter().any(|later| {
                                matches!(
                                    later,
                                    Instruction::Copy {
                                        dest,
                                        src: Operand::Value(ar),
                                    } if dest.0 == info.index.0
                                        && def_pos.get(&ar.0).is_some_and(|&ap| ap < gp)
                                )
                            })
                        {
                            postinc_long_store.insert(ptr.0);
                        }
                    }
                }
                let e = access.entry(ptr.0).or_insert_with(|| (Vec::new(), false));
                e.0.push(*ty);
                e.1 |= is_store;
            }
        }
        map.retain(|dest, _| {
            !(postinc_long_store.contains(dest)
                && access.get(dest).is_some_and(|(tys, _)| tys.len() == 1))
        });
        for (dest, info) in map.iter_mut() {
            if let Some((tys, feeds_store)) = access.get(dest) {
                info.access_tys = tys.clone();
                info.feeds_store = *feeds_store;
            }
        }
    }
    map
}

/// Const-offset GEP / `Add` / `Sub` destinations foldable into Load/Store.
fn build_gep_fold_map(
    func: &IrFunction,
    use_counts: &[u32],
    stab: &BaseStability,
) -> FxHashMap<u32, GepFoldInfo> {
    if env_flag_set("CCC_NO_GEP_FOLD") {
        return FxHashMap::default();
    }
    let mut gep_map: FxHashMap<u32, GepFoldInfo> = FxHashMap::default();

    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                Instruction::GetElementPtr {
                    dest,
                    base,
                    offset: Operand::Const(c),
                    ..
                } => {
                    // Pointer-width GEP: never wrap a 64-bit `+4294967295`.
                    let Some(offset_val) = foldable_const_disp(c, false) else {
                        continue;
                    };
                    gep_map.insert(
                        dest.0,
                        GepFoldInfo {
                            base: *base,
                            offset: offset_val,
                        },
                    );
                }
                Instruction::BinOp {
                    dest,
                    op: IrBinOp::Add,
                    lhs: Operand::Value(base),
                    rhs: Operand::Const(c),
                    ty,
                }
                | Instruction::BinOp {
                    dest,
                    op: IrBinOp::Add,
                    lhs: Operand::Const(c),
                    rhs: Operand::Value(base),
                    ty,
                } => {
                    if ty.is_float() || ty.is_long_double() {
                        continue;
                    }
                    let Some(offset_val) = foldable_const_disp(c, ty.size() <= 4) else {
                        continue;
                    };
                    gep_map.insert(
                        dest.0,
                        GepFoldInfo {
                            base: *base,
                            offset: offset_val,
                        },
                    );
                }
                Instruction::BinOp {
                    dest,
                    op: IrBinOp::Sub,
                    lhs: Operand::Value(base),
                    rhs: Operand::Const(c),
                    ty,
                } => {
                    if ty.is_float() || ty.is_long_double() {
                        continue;
                    }
                    let Some(pos) = foldable_const_disp(c, ty.size() <= 4) else {
                        continue;
                    };
                    let Some(offset_val) = 0i64.checked_sub(pos) else {
                        continue;
                    };
                    if !is_i32_disp(offset_val) {
                        continue;
                    }
                    gep_map.insert(
                        dest.0,
                        GepFoldInfo {
                            base: *base,
                            offset: offset_val,
                        },
                    );
                }
                _ => {}
            }
        }
    }

    if gep_map.is_empty() {
        return gep_map;
    }
    let original_count = gep_map.len();

    // Compose const chains and propagate Copy/Cast aliases INTERLEAVED, to a
    // bounded fixed point.  Composing only once before propagating left
    // entries whose base was a later-propagated stable alias pointing at the
    // alias (e.g. `GEP(var_idx); Copy V25; GEP V27 = V25+16` composed with
    // base = V25) while V25's producer is absorbed (skipped, never emitted):
    // the consumer then read V25's stale register home — the variable index
    // silently dropped (sqlite ExprListSetSortOrder stored through &p->a
    // instead of &p->a[nExpr-1]; openDatabase SIGSEGV at -O0).  Session-24
    // fixed this with a single re-compose after propagate; the interleaved
    // fixed point additionally resolves deeper alias chains (each round can
    // expose one more link), and the safety net below catches anything the
    // bound leaves behind.
    for _ in 0..8 {
        compose_const_gep_folds(&mut gep_map);
        propagate_stable_aliases(func, stab, &mut gep_map);
    }
    compose_const_gep_folds(&mut gep_map);
    retain_stable_bases(func, use_counts, stab, &mut gep_map);
    propagate_stable_aliases(func, stab, &mut gep_map);
    compose_const_gep_folds(&mut gep_map);
    retain_ptr_only_uses(func, &mut gep_map);
    // SAFETY NET: a fold entry whose base is STILL a map key would read a
    // register (or slot) its skipped producer never wrote.  Composition
    // removes all such edges when the offsets fit; overflow-truncated
    // compositions are the only survivors — drop them (conservative, always
    // sound: the producer is emitted instead).  Removal re-exposes the
    // dropped dest's base as a real (non-fold) use, so re-run the
    // retain_ptr_only_uses fixed point after each round.
    loop {
        let bad: Vec<u32> = gep_map
            .iter()
            .filter(|(_, info)| gep_map.contains_key(&info.base.0))
            .map(|(dest, _)| *dest)
            .collect();
        if bad.is_empty() {
            break;
        }
        for d in bad {
            gep_map.remove(&d);
        }
        retain_ptr_only_uses(func, &mut gep_map);
    }
    retain_used(&mut gep_map, use_counts);

    if env_flag_set("CCC_DEBUG_GEPFOLD") {
        lccc::cli::stderr_line(format_args!(
            "[GEPFOLD] total_candidates={} remaining={}",
            original_count,
            gep_map.len()
        ));
    }
    gep_map
}

pub fn build_global_addr_map_for(
    func: &IrFunction,
    tls_symbols: &FxHashSet<String>,
) -> FxHashMap<u32, String> {
    build_global_addr_map(func, tls_symbols, None)
}

pub fn build_foldable_global_addr_set_for(
    func: &IrFunction,
    global_addr_map: &FxHashMap<u32, String>,
) -> FxHashSet<u32> {
    build_foldable_global_addr_set(func, global_addr_map)
}

/// `GlobalAddr` → `"name"`, plus `GEP`/`Add`/`Sub`/`Copy`/same-size Cast of
/// those → `"name+offset"`. TLS and absolute (`.set sym, <imm>`) symbols are
/// excluded: they must not become RIP-relative memory operands.
fn build_global_addr_map(
    func: &IrFunction,
    tls_symbols: &FxHashSet<String>,
    absolute_symbols: Option<&FxHashSet<String>>,
) -> FxHashMap<u32, String> {
    let excluded = |name: &str| {
        tls_symbols.contains(name) || absolute_symbols.is_some_and(|s| s.contains(name))
    };

    let mut map: FxHashMap<u32, String> = FxHashMap::default();
    let mut const_off_edges: Vec<(u32, u32, i64)> = Vec::new();
    let mut copy_edges: Vec<(u32, u32)> = Vec::new();

    let mut def_count: FxHashMap<u32, u32> = FxHashMap::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Some(dest) = inst.dest() {
                *def_count.entry(dest.0).or_insert(0) += 1;
            }
        }
    }
    let single = |id: u32| def_count.get(&id).copied() == Some(1);

    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                Instruction::GlobalAddr { dest, name } => {
                    if !excluded(name.as_str()) {
                        map.insert(dest.0, name.clone());
                    }
                }
                Instruction::GetElementPtr {
                    dest,
                    base,
                    offset: Operand::Const(c),
                    ..
                } if single(dest.0) => {
                    if let Some(off) = foldable_const_disp(c, false) {
                        const_off_edges.push((dest.0, base.0, off));
                    }
                }
                Instruction::BinOp {
                    dest,
                    op: IrBinOp::Add,
                    lhs: Operand::Value(base),
                    rhs: Operand::Const(c),
                    ty,
                }
                | Instruction::BinOp {
                    dest,
                    op: IrBinOp::Add,
                    lhs: Operand::Const(c),
                    rhs: Operand::Value(base),
                    ty,
                } if !ty.is_float() && !ty.is_long_double() && single(dest.0) => {
                    if let Some(off) = foldable_const_disp(c, ty.size() <= 4) {
                        const_off_edges.push((dest.0, base.0, off));
                    }
                }
                Instruction::BinOp {
                    dest,
                    op: IrBinOp::Sub,
                    lhs: Operand::Value(base),
                    rhs: Operand::Const(c),
                    ty,
                } if !ty.is_float() && !ty.is_long_double() && single(dest.0) => {
                    if let Some(pos) = foldable_const_disp(c, ty.size() <= 4) {
                        if let Some(off) = 0i64.checked_sub(pos) {
                            if is_i32_disp(off) {
                                const_off_edges.push((dest.0, base.0, off));
                            }
                        }
                    }
                }
                Instruction::Copy {
                    dest,
                    src: Operand::Value(src),
                } if single(dest.0) => {
                    copy_edges.push((dest.0, src.0));
                }
                Instruction::Cast {
                    dest,
                    src: Operand::Value(src),
                    from_ty,
                    to_ty,
                    ..
                } if single(dest.0)
                    && from_ty.size() == to_ty.size()
                    && !from_ty.is_float()
                    && !to_ty.is_float() =>
                {
                    copy_edges.push((dest.0, src.0));
                }
                _ => {}
            }
        }
    }

    let mut users: FxHashMap<u32, Vec<(u32, i64)>> = FxHashMap::default();
    for (dest, src, off) in const_off_edges {
        users.entry(src).or_default().push((dest, off));
    }
    for (dest, src) in copy_edges {
        users.entry(src).or_default().push((dest, 0));
    }

    let mut queue: Vec<u32> = map.keys().copied().collect();
    let mut head = 0;
    while head < queue.len() {
        let src = queue[head];
        head += 1;
        let Some(name) = map.get(&src).cloned() else {
            continue;
        };
        if let Some(destinations) = users.get(&src) {
            for &(dest, off) in destinations {
                if map.contains_key(&dest) {
                    continue;
                }
                let sym = if off == 0 {
                    name.clone()
                } else if off > 0 {
                    format!("{}+{}", name, off)
                } else {
                    format!("{}{}", name, off)
                };
                map.insert(dest, sym);
                queue.push(dest);
            }
        }
    }
    map
}

/// A `Add(symbol-address, register-offset)` destination foldable as
/// `sym+disp(%off,%idx,scale)` — the sliding-window shape (`window[cur_match]`)
/// GCC keeps as a single memory operand. The `Add` itself never materialises
/// when every one of its uses is the base of a GEP taking the register-offset
/// arm of `can_indexed_addr_fold` (see the deadening block there).
pub(crate) struct RegOffSym {
    /// Symbol string exactly as `global_addr_map` composes it (`sym` or
    /// `sym+K`).
    pub(super) sym: String,
    /// The symbol-address VALUE (`global_addr_map[sym_val] == sym`). Needed by
    /// the refusal escape, which rebuilds the `Add` from the symbol's NAME
    /// (never from a home — the GlobalAddr may itself have been deadened).
    pub(super) sym_val: Value,
    /// The register-resident offset operand.
    pub(super) off: Value,
}

/// Map of `Add(symbol, register)` destinations. Built from the SAME filtered
/// `global_addr_map` the emitters consult, so "is this Add a symbol+register
/// address" is answered identically on the deciding side and at the access.
///
/// Shape requirements, each chosen to make the fold's contract checkable:
///   * the `Add` has a single definition, is 8 bytes wide (pointer arithmetic)
///     and is not a float;
///   * one operand is a mapped symbol address, the other a VALUE of integral
///     type (any width — `window + (unsigned)t` is the common C shape);
///   * the offset operand is not itself a mapped symbol (symbol+symbol is
///     not a register offset and can never fold).
///
/// Narrow offsets are admitted on the same terms the SIB INDEX already is:
/// `ensure_sib_index_form` extends them in place at the access (movslq /
/// movl / movzbq ...), which is sound because the extension preserves the
/// low bits and only writes the DEFINED 64-bit form of the value — the RA
/// link extension keeps the home live to that point (see
/// collect_folded_gep_links_all).
pub(super) fn build_reg_offset_sym_map(
    func: &IrFunction,
    global_addr_map: &FxHashMap<u32, String>,
) -> FxHashMap<u32, RegOffSym> {
    if env_flag_set("CCC_NO_REG_OFF_SYM") || global_addr_map.is_empty() {
        return FxHashMap::default();
    }
    let mut def_count: FxHashMap<u32, u32> = FxHashMap::default();
    let mut val_ty: FxHashMap<u32, IrType> = FxHashMap::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Some(dest) = inst.dest() {
                *def_count.entry(dest.0).or_insert(0) += 1;
                if let Some(ty) = inst.result_type() {
                    val_ty.insert(dest.0, ty);
                }
            }
        }
    }
    let single = |id: u32| def_count.get(&id).copied() == Some(1);

    // Segment-qualified accesses travel their own emit ladder
    // (`emit_seg_load_indexed`/`rematerialize_skipped_indexed`), which
    // rebuilds a refused address from the GEP's BASE home — a home that a
    // deadened `Add` never writes.  The seg ladder has no sym+reg emitter,
    // so any `Add` reachable from a seg access (directly, or as the base of
    // a GEP a seg access consumes) must stay out of the map: it then
    // materialises normally and every seg decision keeps its exact old
    // meaning.
    let mut seg_reached: FxHashSet<u32> = FxHashSet::default();
    {
        let mut gep_base: FxHashMap<u32, u32> = FxHashMap::default();
        for block in &func.blocks {
            for inst in &block.instructions {
                if let Instruction::GetElementPtr { dest, base, .. } = inst {
                    gep_base.insert(dest.0, base.0);
                }
            }
        }
        for block in &func.blocks {
            for inst in &block.instructions {
                let (ptr, seg) = match inst {
                    Instruction::Load {
                        ptr, seg_override, ..
                    }
                    | Instruction::Store {
                        ptr, seg_override, ..
                    } => (ptr, seg_override),
                    _ => continue,
                };
                if *seg == AddressSpace::Default {
                    continue;
                }
                seg_reached.insert(ptr.0);
                if let Some(base) = gep_base.get(&ptr.0) {
                    seg_reached.insert(*base);
                }
            }
        }
    }

    let mut map: FxHashMap<u32, RegOffSym> = FxHashMap::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            let Instruction::BinOp {
                dest,
                op: IrBinOp::Add,
                lhs,
                rhs,
                ty,
            } = inst
            else {
                continue;
            };
            if seg_reached.contains(&dest.0) {
                continue;
            }
            if ty.is_float() || ty.is_long_double() || ty.size() != 8 || !single(dest.0) {
                continue;
            }
            let (Operand::Value(x), Operand::Value(y)) = (lhs, rhs) else {
                continue;
            };
            let (sym_side, off) = if global_addr_map.contains_key(&x.0) {
                (x, y)
            } else if global_addr_map.contains_key(&y.0) {
                (y, x)
            } else {
                continue;
            };
            if global_addr_map.contains_key(&off.0) {
                continue;
            }
            match val_ty.get(&off.0) {
                Some(ty) if ty.is_integer() || *ty == IrType::Ptr => {}
                _ => continue,
            }
            map.insert(
                dest.0,
                RegOffSym {
                    sym: global_addr_map[&sym_side.0].clone(),
                    sym_val: *sym_side,
                    off: *off,
                },
            );
        }
    }
    map
}

/// Values whose *every* use is a RIP-foldable Load/Store ptr (or the absorbed
/// base of another still-dead derived address). The incoming map must already
/// have GOT/TLS/abs symbols stripped.
fn build_foldable_global_addr_set(
    func: &IrFunction,
    global_addr_map: &FxHashMap<u32, String>,
) -> FxHashSet<u32> {
    let mut live: FxHashSet<u32> = global_addr_map.keys().copied().collect();
    if live.is_empty() {
        return live;
    }

    loop {
        let mut bad: FxHashSet<u32> = FxHashSet::default();
        let mark = |id: u32, bad: &mut FxHashSet<u32>| {
            if live.contains(&id) {
                bad.insert(id);
            }
        };

        for block in &func.blocks {
            for inst in &block.instructions {
                match inst {
                    Instruction::Load { ptr, ty, .. } => {
                        // Segment-overridden loads of a mapped symbol still
                        // fold (`emit_seg_load_symbol`); they do not need lea.
                        let foldable = live.contains(&ptr.0)
                            && global_addr_map.contains_key(&ptr.0)
                            && is_foldable_mem_ty(*ty);
                        if !foldable {
                            mark(ptr.0, &mut bad);
                        }
                    }
                    Instruction::Store { val, ptr, ty, .. } => {
                        let foldable = live.contains(&ptr.0)
                            && global_addr_map.contains_key(&ptr.0)
                            && is_foldable_mem_ty(*ty);
                        if !foldable {
                            mark(ptr.0, &mut bad);
                        }
                        if let Operand::Value(v) = val {
                            mark(v.0, &mut bad);
                        }
                    }
                    Instruction::GetElementPtr {
                        dest, base, offset, ..
                    } => {
                        if live.contains(&dest.0) {
                            if let Operand::Value(v) = offset {
                                mark(v.0, &mut bad);
                            }
                        } else {
                            mark(base.0, &mut bad);
                            if let Operand::Value(v) = offset {
                                mark(v.0, &mut bad);
                            }
                        }
                    }
                    Instruction::BinOp {
                        dest,
                        op: IrBinOp::Add | IrBinOp::Sub,
                        ..
                    } if live.contains(&dest.0) => {}
                    Instruction::Copy {
                        dest,
                        src: Operand::Value(_),
                    } if live.contains(&dest.0) => {}
                    Instruction::Cast {
                        dest,
                        src: Operand::Value(_),
                        ..
                    } if live.contains(&dest.0) => {}
                    _ => {
                        for v in inst.used_values() {
                            mark(v, &mut bad);
                        }
                    }
                }
            }
            for v in block.terminator.used_values() {
                mark(v, &mut bad);
            }
        }

        let before = live.len();
        for id in bad {
            live.remove(&id);
        }
        if live.len() == before {
            break;
        }
    }
    live
}

/// Root `GlobalAddr` values that can be omitted and reconstructed at each use.
///
/// This is deliberately narrower than the symbol identity map. A candidate's
/// every use must be either an already-proven direct scalar Load/Store or one
/// address derivation that the target hook can emit as `symbol + offset`.
/// Passing an address as data, comparing it, storing it as a value, using a
/// wide/segment memory operation, or placing it in a terminator rejects the
/// root. The fail-closed scan is what makes removing its register/stack home
/// safe: no generic operand path can encounter an unmaterialized value.
pub fn build_rematerializable_global_addr_set_for(
    func: &IrFunction,
    global_addr_map: &FxHashMap<u32, String>,
) -> FxHashSet<u32> {
    if env_flag_set("CCC_NO_GLOBAL_ADDR_REMAT") {
        return FxHashSet::default();
    }

    let mut roots = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::GlobalAddr { dest, .. } = inst {
                if global_addr_map.contains_key(&dest.0) {
                    roots.insert(dest.0);
                }
            }
        }
    }
    if roots.is_empty() {
        return roots;
    }

    let op_is_root = |op: &Operand, id: u32| matches!(op, Operand::Value(v) if v.0 == id);
    let op_uses_root = |op: &Operand, id: u32| op_is_root(op, id);

    let allowed = |inst: &Instruction, id: u32| -> bool {
        match inst {
            Instruction::Load {
                ptr,
                ty,
                seg_override,
                ..
            } => ptr.0 == id && *seg_override == AddressSpace::Default && is_foldable_mem_ty(*ty),
            Instruction::Store {
                val,
                ptr,
                ty,
                seg_override,
                ..
            } => {
                ptr.0 == id
                    && !op_uses_root(val, id)
                    && *seg_override == AddressSpace::Default
                    && is_foldable_mem_ty(*ty)
            }
            Instruction::GetElementPtr { base, offset, .. } => {
                base.0 == id && !op_uses_root(offset, id)
            }
            Instruction::BinOp {
                op: IrBinOp::Add,
                lhs,
                rhs,
                ty,
                ..
            } => !ty.is_float() && ty.size() == 8 && (op_is_root(lhs, id) ^ op_is_root(rhs, id)),
            Instruction::BinOp {
                op: IrBinOp::Sub,
                lhs,
                rhs,
                ty,
                ..
            } => !ty.is_float() && ty.size() == 8 && op_is_root(lhs, id) && !op_is_root(rhs, id),
            Instruction::Call { func, info } => {
                // A call argument that is a bare GlobalAddr root: the
                // x86 call emitter rebuilds home-less GlobalAddrs
                // (operand_to_rax funnels into value_to_reg's LEA
                // rebuild; IntReg stages LEA directly into the
                // argument register), so spilling the address across
                // the call is pure waste — a store plus a reload the
                // callee-saved file or the slot need not carry.
                // Admitted only when the call REACHES the generic
                // emitter: inline-expanded memcpy/memset bypass it
                // (their expansion reads homed operands), and
                // sret/fastcall take unaudited argument paths.
                // used_values for Call is args-only, so reaching this
                // arm proves the root is used as an argument value.
                !info.is_sret
                    && !info.is_fastcall
                    && inline_memcpy_len(func.as_str(), info).is_none()
                    && x86_inline_memset_len(func.as_str(), info).is_none()
            }
            // A Copy of the root forwards the ADDRESS VALUE into a
            // new SSA value (IVSR's recurrence initialization is
            // exactly `Copy rec ← GlobalAddr`). The copy emitter
            // rematerializes the root (`leaq sym(%rip), home`) at
            // the copy site (generate_instruction's Copy arm), so
            // the root itself needs no home. The copy DEST is an
            // ordinary homed value with unconstrained uses — the
            // audit only governs the root's own uses.
            // Pre-S38 this arm fell to `_ => false`, rejecting every
            // loop whose address is strength-reduced into a pointer
            // recurrence (rbtree main: eight node_pool roots, three
            // stack-homed, reloaded at every recurrence touch).
            Instruction::Copy { src, .. } => op_is_root(src, id),
            Instruction::CallIndirect { func_ptr, info } => {
                // Same audit as Call: indirect-call arguments stage
                // through the identical IntReg/Stack paths. The root
                // must not be the call TARGET — only argument
                // positions are audited (indirect calls never inline-
                // expand, so no memcpy/memset exclusion applies).
                !info.is_sret && !info.is_fastcall && !op_uses_root(func_ptr, id)
            }
            _ => false,
        }
    };

    // One pass: each instruction's operands are collected once and checked
    // against the roots they mention.  Auditing root by root re-walked the
    // whole function per root (and allocated `used_values` for every
    // instruction each time): quadratic in functions with many distinct
    // globals -- every string literal of a `printf`-dense function is a root.
    let mut rejected: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            for id in inst.used_values() {
                if roots.contains(&id) && !rejected.contains(&id) && !allowed(inst, id) {
                    rejected.insert(id);
                }
            }
        }
        for id in block.terminator.used_values() {
            if roots.contains(&id) {
                rejected.insert(id);
            }
        }
    }
    roots.retain(|id| !rejected.contains(id));
    roots
}

/// GlobalAddr ids that flow to a memory pointer (kernel code model: those
/// need RIP-relative addressing; integer-only uses want R_X86_64_32S).
fn build_global_addr_ptr_set(func: &IrFunction) -> FxHashSet<u32> {
    let mut global_addrs: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::GlobalAddr { dest, .. } = inst {
                global_addrs.insert(dest.0);
            }
        }
    }
    if global_addrs.is_empty() {
        return FxHashSet::default();
    }

    let mut edges: Vec<(u32, u32)> = Vec::new();
    let mut ptr_uses: Vec<u32> = Vec::new();

    let track_op = |dest: u32, op: &Operand, edges: &mut Vec<(u32, u32)>| {
        if let Operand::Value(v) = op {
            edges.push((dest, v.0));
        }
    };

    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                Instruction::GetElementPtr { dest, base, .. } => {
                    edges.push((dest.0, base.0));
                }
                Instruction::Copy { dest, src } => track_op(dest.0, src, &mut edges),
                Instruction::Cast { dest, src, .. } => track_op(dest.0, src, &mut edges),
                Instruction::BinOp {
                    dest,
                    op: IrBinOp::Add | IrBinOp::Sub,
                    lhs,
                    rhs,
                    ..
                } => {
                    track_op(dest.0, lhs, &mut edges);
                    track_op(dest.0, rhs, &mut edges);
                }
                Instruction::Phi { dest, incoming, .. } => {
                    for (op, _) in incoming {
                        track_op(dest.0, op, &mut edges);
                    }
                }
                Instruction::Select {
                    dest,
                    true_val,
                    false_val,
                    ..
                } => {
                    track_op(dest.0, true_val, &mut edges);
                    track_op(dest.0, false_val, &mut edges);
                }
                Instruction::Load { ptr, .. } => ptr_uses.push(ptr.0),
                Instruction::Store { ptr, .. } => ptr_uses.push(ptr.0),
                Instruction::Memcpy { dest, src, .. } => {
                    ptr_uses.push(dest.0);
                    ptr_uses.push(src.0);
                }
                Instruction::AtomicLoad { ptr, .. }
                | Instruction::AtomicStore { ptr, .. }
                | Instruction::AtomicRmw { ptr, .. }
                | Instruction::AtomicCmpxchg { ptr, .. } => {
                    if let Operand::Value(v) = ptr {
                        ptr_uses.push(v.0);
                    }
                }
                Instruction::AtomicInc { ptr, .. } => {
                    if let Operand::Value(v) = ptr {
                        ptr_uses.push(v.0);
                    }
                }
                Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } => {
                    for arg in &info.args {
                        if let Operand::Value(v) = arg {
                            ptr_uses.push(v.0);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut derived_from: FxHashMap<u32, u32> = FxHashMap::default();
    let mut users: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    for (dest, src) in &edges {
        users.entry(*src).or_default().push(*dest);
    }
    let mut queue: Vec<u32> = global_addrs.iter().copied().collect();
    for &g in &queue {
        derived_from.insert(g, g);
    }
    let mut head = 0;
    while head < queue.len() {
        let src = queue[head];
        head += 1;
        let orig = derived_from[&src];
        if let Some(dests) = users.get(&src) {
            for &dest in dests {
                if let Entry::Vacant(e) = derived_from.entry(dest) {
                    e.insert(orig);
                    queue.push(dest);
                }
            }
        }
    }

    let mut ptr_set: FxHashSet<u32> = FxHashSet::default();
    for id in ptr_uses {
        if let Some(&orig) = derived_from.get(&id) {
            ptr_set.insert(orig);
        }
    }
    ptr_set
}

/// Use counts indexed by Value ID. Sized from both defs *and* uses so an
/// out-of-range operand cannot silently report 0.
pub(crate) fn count_value_uses(func: &IrFunction) -> Vec<u32> {
    let mut max_id: u32 = 0;
    let bump = |max_id: &mut u32, id: u32| {
        if id > *max_id {
            *max_id = id;
        }
    };
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Some(dest) = inst.dest() {
                bump(&mut max_id, dest.0);
            }
            for_each_operand_in_instruction(inst, |op| {
                if let Operand::Value(v) = op {
                    bump(&mut max_id, v.0);
                }
            });
            for_each_value_use_in_instruction(inst, |v| bump(&mut max_id, v.0));
        }
        for_each_operand_in_terminator(&block.terminator, |op| {
            if let Operand::Value(v) = op {
                bump(&mut max_id, v.0);
            }
        });
    }
    let mut counts = vec![0u32; max_id as usize + 1];
    let mut count_id = |id: u32| {
        if (id as usize) < counts.len() {
            counts[id as usize] += 1;
        }
    };
    for block in &func.blocks {
        for inst in &block.instructions {
            for_each_operand_in_instruction(inst, |op| {
                if let Operand::Value(v) = op {
                    count_id(v.0);
                }
            });
            for_each_value_use_in_instruction(inst, |v| count_id(v.0));
        }
        for_each_operand_in_terminator(&block.terminator, |op| {
            if let Operand::Value(v) = op {
                count_id(v.0);
            }
        });
    }
    counts
}

/// What kind of flag-producing instruction anchors a fused branch.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FusedBranchKind {
    Cmp,
    BitTest,
    /// `[t = BitTest(x, n); y = BitSet|BitClear|BitToggle(x, n)]` ending the
    /// block, branch on `t`: one modify whose carry is the old bit.  The
    /// modify's destination and opcode ride along, so emission never has to
    /// re-find (and re-validate) the partner instruction.
    BitTestModify {
        modify_dest: Value,
        modify_op: IrBinOp,
    },
}

/// Whether `inst` is a `BitSet`/`BitClear`/`BitToggle` reading exactly
/// `base` and `index` at `width` bytes: the partner of a `BitTest(base,
/// index)` whose answer the modify's carry reproduces.
pub(crate) fn bit_modify_partner_of(
    inst: &Instruction,
    base: &Operand,
    index: &Operand,
    width: usize,
) -> bool {
    matches!(
        inst,
        Instruction::BinOp {
            op: IrBinOp::BitSet | IrBinOp::BitClear | IrBinOp::BitToggle,
            lhs,
            rhs,
            ty,
            ..
        } if lhs == base && rhs == index && ty.size() == width && ty.is_integer()
    )
}

/// The widths a fused test + modify is formed at: 32-bit everywhere, 64-bit
/// only on a 64-bit target (the 32-bit targets keep 64-bit values in pairs).
fn bit_test_modify_width(ty: IrType) -> bool {
    matches!(ty, IrType::I32 | IrType::U32)
        || (matches!(ty, IrType::I64 | IrType::U64) && !crate::common::types::target_is_32bit())
}

/// `[t = BitTest(x, n); y = op(x, n)]` as the last two instructions of a
/// block whose `CondBranch` reads `t` and nothing else does: the branch form
/// of the test + modify fusion.  Returns (test index, modify index).
fn detect_bit_test_modify_branch(
    block: &BasicBlock,
    use_counts: &[u32],
) -> Option<(usize, usize, FusedBranchKind)> {
    let Terminator::CondBranch {
        cond: Operand::Value(cond),
        ..
    } = &block.terminator
    else {
        return None;
    };
    let n = block.instructions.len();
    if n < 2 {
        return None;
    }
    let Instruction::BinOp {
        dest,
        op: IrBinOp::BitTest,
        lhs,
        rhs,
        ty,
    } = &block.instructions[n - 2]
    else {
        return None;
    };
    if dest != cond
        || use_counts.get(dest.0 as usize).copied() != Some(1)
        || !bit_test_modify_width(*ty)
        || lhs == rhs
        || matches!(lhs, Operand::Const(_))
        || !bit_modify_partner_of(&block.instructions[n - 1], lhs, rhs, ty.size())
    {
        return None;
    }
    let Instruction::BinOp {
        dest: modify_dest,
        op: modify_op,
        ..
    } = block.instructions[n - 1]
    else {
        return None;
    };
    Some((
        n - 2,
        n - 1,
        FusedBranchKind::BitTestModify {
            modify_dest,
            modify_op,
        },
    ))
}

/// Value form of the test + modify fusion: every adjacent `[t = BitTest(x,
/// n); y = op(x, n)]` pair outside the branch anchor.  The backend's static
/// admission check runs at emission time, before either instruction is
/// emitted, so a refused pair simply emits both normally.
fn detect_bit_test_modify_pairs(block: &BasicBlock, branch_anchor: Option<usize>) -> Vec<usize> {
    let mut tests = Vec::new();
    for (idx, pair) in block.instructions.windows(2).enumerate() {
        if Some(idx) == branch_anchor {
            continue;
        }
        if let Instruction::BinOp {
            op: IrBinOp::BitTest,
            lhs,
            rhs,
            ty,
            ..
        } = &pair[0]
        {
            if bit_test_modify_width(*ty)
                && lhs != rhs
                && !matches!(lhs, Operand::Const(_))
                && bit_modify_partner_of(&pair[1], lhs, rhs, ty.size())
            {
                tests.push(idx);
            }
        }
    }
    tests
}

/// `[t = BitTest(x, n); c = Cmp Eq|Ne (t, 0)]` with `t` read only by the
/// compare: the compare can be answered from the test's flags directly
/// (`bt; setnc`).  Returns (test index, compare is `== 0`) pairs; compares
/// already claimed by another fusion are excluded by the caller.
fn detect_bit_test_cmp_pairs(block: &BasicBlock, use_counts: &[u32]) -> Vec<(usize, bool)> {
    let mut out = Vec::new();
    for (idx, pair) in block.instructions.windows(2).enumerate() {
        let Instruction::BinOp {
            dest,
            op: IrBinOp::BitTest,
            ..
        } = &pair[0]
        else {
            continue;
        };
        if use_counts.get(dest.0 as usize).copied() != Some(1) {
            continue;
        }
        let Instruction::Cmp {
            op: op @ (IrCmpOp::Eq | IrCmpOp::Ne),
            lhs,
            rhs,
            ty,
            ..
        } = &pair[1]
        else {
            continue;
        };
        if !ty.is_integer() || is_wide_int_type(*ty) {
            continue;
        }
        let reads_test = |o: &Operand| matches!(o, Operand::Value(v) if v == dest);
        let zero = |o: &Operand| cmp_rhs_is_zero(o) || matches!(o, Operand::Const(IrConst::I64(0)));
        if (reads_test(lhs) && zero(rhs)) || (reads_test(rhs) && zero(lhs)) {
            out.push((idx, *op == IrCmpOp::Eq));
        }
    }
    out
}

/// A `[t = BitTest(x, n); (c = Cast t;) s = a + t | t + a | a - t]` run:
/// the tested bit can be folded into the sum from the test's flags (`bt; adc
/// $0` / `bt; sbb $0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BitTestAdd {
    /// Index of the `BitTest`.
    pub(crate) test: usize,
    /// Index of the add (`test + 1`, or `test + 2` through the cast).
    pub(crate) add: usize,
    /// The addend is the add's lhs (else its rhs).
    pub(crate) addend_is_lhs: bool,
    /// `a - t` (`sbb`) rather than an add.
    pub(crate) sub: bool,
    /// `test - 1` when the addend is itself a single-use `p + q` right before
    /// the test: the carry form then takes `q` as `adc`'s register operand
    /// (`mov p, d; bt; adc q, d`), one add fewer -- Clang 23.1.4's
    /// `leal (%rsi,%rdi),%eax; ...; btl; adcl %edx,%eax` in `shared_four`.
    pub(crate) inner: Option<usize>,
}

impl BitTestAdd {
    /// The first instruction the fused form covers.
    pub(crate) fn start(&self) -> usize {
        self.inner.unwrap_or(self.test)
    }
}

/// Every `BitTestAdd` run in `block`.  The test (and the cast, when present)
/// must be read only by the next instruction; the cast must be a same-width
/// integer cast -- a sign reinterpretation of the 0/1 value, which C's
/// promotions put between an `int` test and an `unsigned` sum
/// (`s += (byte >> (i & 7)) & 1`).  `t + t` and `t - a` have no carry form.
/// Adds another fusion claims are excluded by the caller.
pub(crate) fn detect_bit_test_add_pairs(block: &BasicBlock, use_counts: &[u32]) -> Vec<BitTestAdd> {
    let single_use = |v: &Value| use_counts.get(v.0 as usize).copied() == Some(1);
    let mut out = Vec::new();
    for (idx, inst) in block.instructions.iter().enumerate() {
        let Instruction::BinOp {
            dest,
            op: IrBinOp::BitTest,
            ty: bt_ty,
            ..
        } = inst
        else {
            continue;
        };
        if !single_use(dest) {
            continue;
        }
        let mut read = *dest;
        let mut add = idx + 1;
        if let Some(Instruction::Cast {
            dest: cast_dest,
            src: Operand::Value(src),
            from_ty,
            to_ty,
        }) = block.instructions.get(add)
        {
            if src != dest
                || !single_use(cast_dest)
                || !from_ty.is_integer()
                || !to_ty.is_integer()
                || from_ty.size() != to_ty.size()
            {
                continue;
            }
            read = *cast_dest;
            add += 1;
        }
        let Some(Instruction::BinOp {
            op: op @ (IrBinOp::Add | IrBinOp::Sub),
            lhs,
            rhs,
            ty,
            ..
        }) = block.instructions.get(add)
        else {
            continue;
        };
        if !ty.is_integer() || is_wide_int_type(*ty) || ty.size() != bt_ty.size() {
            continue;
        }
        let reads_test = |o: &Operand| matches!(o, Operand::Value(v) if *v == read);
        let addend_is_lhs = match (reads_test(lhs), reads_test(rhs)) {
            (false, true) => true,
            (true, false) if *op == IrBinOp::Add => false,
            _ => continue,
        };
        let sub = *op == IrBinOp::Sub;
        let addend = if addend_is_lhs { lhs } else { rhs };
        let inner = match (
            sub,
            addend,
            idx.checked_sub(1).map(|i| &block.instructions[i]),
        ) {
            (
                false,
                Operand::Value(a),
                Some(Instruction::BinOp {
                    dest: inner_dest,
                    op: IrBinOp::Add,
                    ty: inner_ty,
                    ..
                }),
            ) if inner_dest == a && single_use(a) && inner_ty.size() == ty.size() => Some(idx - 1),
            _ => None,
        };
        out.push(BitTestAdd {
            test: idx,
            add,
            addend_is_lhs,
            sub,
            inner,
        });
    }
    out
}

/// The instructions a block's other fusions already claim.  A bit-test
/// fusion never takes one of them: the claiming fusion reads the test's
/// materialized value (or owns the add) and is emitted on its own terms.
struct OtherFusionClaims<'a> {
    /// The branch anchor's range (`[anchor, chain end]`).
    branch_range: Option<(usize, usize)>,
    conditional_increment_cmps: &'a FxHashSet<usize>,
    conditional_increment_adds: &'a FxHashSet<usize>,
    cmp_select_fusions: &'a [(usize, usize, Option<usize>)],
    gap_add_fusions: &'a FxHashMap<usize, (usize, IrBinOp)>,
    mul_add_fusions: &'a FxHashMap<usize, MulAddFusion>,
}

impl OtherFusionClaims<'_> {
    fn by_branch(&self, i: usize) -> bool {
        self.branch_range
            .is_some_and(|(a, end)| (a..=end).contains(&i))
    }

    /// An add some other fusion emits (multiply-add, gap-fma, conditional
    /// increment) or the branch anchor covers.
    fn add(&self, i: usize) -> bool {
        self.by_branch(i)
            || self.conditional_increment_adds.contains(&i)
            || self.gap_add_fusions.contains_key(&i)
            || self.mul_add_fusions.values().any(|m| m.partner_idx == i)
    }

    /// A compare the branch anchor, a conditional increment or a
    /// compare-select (directly or through its copy) consumes.
    fn cmp(&self, i: usize) -> bool {
        self.by_branch(i)
            || self.conditional_increment_cmps.contains(&i)
            || self
                .cmp_select_fusions
                .iter()
                .any(|&(_, ci, copy_i)| ci == i || copy_i == Some(i))
    }
}

/// The block's bit-test fusions outside the branch anchor, planned once per
/// block and emitted as the instruction walk reaches each anchor:
///
/// * `[t = BitTest(x, n); y = op(x, n)]` value pairs: one `bts`/`btr`/`btc`
///   whose carry is `t`;
/// * `[t = BitTest(x, n); c = Cmp Eq|Ne (t, 0)]`: `bt; setnc` / `bt; setc`;
/// * `[(i = p + q;) t = BitTest(x, n); (Cast;) s = a + t]`: `bt; adc`.
///
/// Every fused form is a backend opt-in (`supports_*` / `*_fusable`), and a
/// refusal at emission time simply emits the instructions normally.
struct BitTestFusionPlan {
    modify_tests: Vec<usize>,
    cmp_pairs: Vec<(usize, bool)>,
    add_runs: Vec<BitTestAdd>,
    /// Tests whose three-instruction form was refused at the inner add: the
    /// plain two-instruction form is still tried at the test.
    add_retry: Vec<usize>,
    /// Instructions a fusion emitted at an earlier index already covers.
    covered: usize,
}

impl BitTestFusionPlan {
    fn new(
        cg: &dyn ArchCodegen,
        block: &BasicBlock,
        use_counts: &[u32],
        branch_anchor: Option<usize>,
        claims: &OtherFusionClaims<'_>,
    ) -> Self {
        let modify_tests: Vec<usize> = detect_bit_test_modify_pairs(block, branch_anchor)
            .into_iter()
            .filter(|&i| !claims.by_branch(i) && !claims.by_branch(i + 1))
            .collect();
        let cmp_pairs: Vec<(usize, bool)> = if cg.supports_fused_bit_test_cmp() {
            detect_bit_test_cmp_pairs(block, use_counts)
                .into_iter()
                .filter(|&(i, _)| {
                    !claims.by_branch(i) && !claims.cmp(i + 1) && !modify_tests.contains(&i)
                })
                .collect()
        } else {
            Vec::new()
        };
        let add_runs: Vec<BitTestAdd> = if cg.supports_fused_bit_test_add() {
            detect_bit_test_add_pairs(block, use_counts)
                .into_iter()
                .map(|mut f| {
                    // The inner add joins only when no other fusion wants it.
                    if f.inner.is_some_and(|i| {
                        claims.add(i)
                            || modify_tests.contains(&i)
                            || cmp_pairs.iter().any(|&(c, _)| c == i || c + 1 == i)
                    }) {
                        f.inner = None;
                    }
                    f
                })
                .filter(|f| {
                    (f.test..f.add).all(|i| !claims.by_branch(i))
                        && !claims.add(f.add)
                        && !modify_tests.contains(&f.test)
                })
                .collect()
        } else {
            Vec::new()
        };
        Self {
            modify_tests,
            cmp_pairs,
            add_runs,
            add_retry: Vec::new(),
            covered: 0,
        }
    }

    /// Whether the current instruction was already emitted by a fusion
    /// anchored earlier (consumes it).
    fn take_covered(&mut self) -> bool {
        let covered = self.covered > 0;
        self.covered = self.covered.saturating_sub(1);
        covered
    }

    /// Emit the fusion anchored at `idx`, if any; true when it consumed the
    /// instruction (the covered tail is skipped by [`Self::take_covered`]).
    fn try_emit(&mut self, cg: &mut dyn ArchCodegen, block: &BasicBlock, idx: usize) -> bool {
        let insts = &block.instructions;
        let (Some(inst), next) = (insts.get(idx), insts.get(idx + 1)) else {
            return false;
        };
        if self.modify_tests.contains(&idx) {
            if let (
                Instruction::BinOp {
                    dest: test_dest,
                    lhs,
                    rhs,
                    ty,
                    ..
                },
                Some(Instruction::BinOp {
                    dest: modify_dest,
                    op: modify_op,
                    ..
                }),
            ) = (inst, next)
            {
                if cg.bit_test_modify_fusable(Some(test_dest), modify_dest, lhs, rhs, *ty) {
                    cg.flush_machinst();
                    cg.emit_fused_bit_test_modify(
                        test_dest,
                        modify_dest,
                        *modify_op,
                        lhs,
                        rhs,
                        *ty,
                    );
                    self.covered = 1;
                    return true;
                }
            }
        }
        if let Some(&(_, bit_clear)) = self.cmp_pairs.iter().find(|(i, _)| *i == idx) {
            if let (
                Instruction::BinOp { lhs, rhs, ty, .. },
                Some(Instruction::Cmp { dest: cmp_dest, .. }),
            ) = (inst, next)
            {
                cg.flush_machinst();
                if cg.emit_fused_bit_test_cmp(cmp_dest, lhs, rhs, *ty, bit_clear) {
                    self.covered = 1;
                    return true;
                }
            }
        }
        self.try_emit_add(cg, block, idx)
    }

    fn try_emit_add(&mut self, cg: &mut dyn ArchCodegen, block: &BasicBlock, idx: usize) -> bool {
        let retry = self.add_retry.contains(&idx);
        let Some(&fusion) = self
            .add_runs
            .iter()
            .find(|f| f.start() == idx || (retry && f.test == idx))
        else {
            return false;
        };
        let insts = &block.instructions;
        let (
            Some(Instruction::BinOp { lhs, rhs, ty, .. }),
            Some(Instruction::BinOp {
                dest: add_dest,
                lhs: add_lhs,
                rhs: add_rhs,
                ty: add_ty,
                ..
            }),
        ) = (insts.get(fusion.test), insts.get(fusion.add))
        else {
            return false;
        };
        let triple = fusion.inner == Some(idx);
        let (addend, addend2) = match (triple, insts.get(idx)) {
            (true, Some(Instruction::BinOp { lhs: p, rhs: q, .. })) => (p, Some(q)),
            _ if fusion.addend_is_lhs => (add_lhs, None),
            _ => (add_rhs, None),
        };
        cg.flush_machinst();
        if cg.emit_fused_bit_test_add(
            add_dest, lhs, rhs, *ty, addend, addend2, fusion.sub, *add_ty,
        ) {
            self.covered = fusion.add - idx;
            return true;
        }
        if triple {
            self.add_retry.push(fusion.test);
        }
        false
    }
}

/// Cmp or BitTest (optionally through Copy / integer Cast) used only by
/// CondBranch. `fuse_bt` gates the BitTest form on backend support: BT sets
/// CF directly, so `bt; jc` needs no setc/movzbl/test materialization.
fn detect_cmp_branch_fusion(
    block: &BasicBlock,
    use_counts: &[u32],
    fuse_fp: bool,
    fuse_bt: bool,
) -> Option<(usize, Option<usize>, FusedBranchKind)> {
    let cond = match &block.terminator {
        Terminator::CondBranch { cond, .. } => cond,
        _ => return None,
    };
    if fuse_bt {
        if let Some((test, modify, kind)) = detect_bit_test_modify_branch(block, use_counts) {
            return Some((test, Some(modify), kind));
        }
    }
    let cond_val = match cond {
        Operand::Value(v) => v,
        _ => return None,
    };

    // Cmp → [Copy | integer Cast]* → CondBranch. Cmp is exactly 0/1, so
    // integer width/sign casts preserve truth value (i8 → int promotions).
    let n = block.instructions.len();
    if n == 0 {
        return None;
    }
    let mut wanted = cond_val.0;
    let mut scan = n;
    let mut chain_end = None;
    let (cmp_idx, kind) = loop {
        if scan == 0 {
            return None;
        }
        scan -= 1;
        match &block.instructions[scan] {
            Instruction::Cmp { dest, .. } if dest.0 == wanted => {
                break (scan, FusedBranchKind::Cmp);
            }
            Instruction::BinOp {
                dest,
                op: IrBinOp::BitTest,
                ..
            } if fuse_bt && dest.0 == wanted => break (scan, FusedBranchKind::BitTest),
            Instruction::Copy {
                dest,
                src: Operand::Value(src),
            } if dest.0 == wanted => {
                if use_counts.get(dest.0 as usize).copied().unwrap_or(u32::MAX) != 1 {
                    return None;
                }
                chain_end.get_or_insert(n - 1);
                wanted = src.0;
            }
            Instruction::Cast {
                dest,
                src: Operand::Value(src),
                from_ty,
                to_ty,
            } if dest.0 == wanted && from_ty.is_integer() && to_ty.is_integer() => {
                if use_counts.get(dest.0 as usize).copied().unwrap_or(u32::MAX) != 1 {
                    return None;
                }
                chain_end.get_or_insert(n - 1);
                wanted = src.0;
            }
            _ => return None,
        }
    };

    let (cmp_dest, ty) = match &block.instructions[cmp_idx] {
        Instruction::Cmp { dest, ty, .. } => (dest.0, ty),
        Instruction::BinOp {
            dest,
            op: IrBinOp::BitTest,
            ty,
            ..
        } => (dest.0, ty),
        _ => unreachable!(),
    };
    if wanted != cmp_dest
        || use_counts
            .get(cmp_dest as usize)
            .copied()
            .unwrap_or(u32::MAX)
            != 1
    {
        return None;
    }

    if is_wide_int_type(*ty) {
        return None;
    }
    // F32/F64 only, and only when the backend's fused CC matches cset
    // (AArch64). F128/long-double is a libcall; a d-reg fcmp reads half.
    if ty.is_float() && !(fuse_fp && matches!(ty, IrType::F32 | IrType::F64)) {
        return None;
    }
    if crate::common::types::target_is_32bit() && matches!(ty, IrType::I64 | IrType::U64) {
        return None;
    }
    // A float-typed BitTest cannot exist (simplify only builds integer ones);
    // fail closed if one ever appears.
    if kind == FusedBranchKind::BitTest && !ty.is_integer() {
        return None;
    }
    Some((cmp_idx, chain_end, kind))
}

/// `rhs` is a zero constant of any integer width (or the canonical Zero).
pub(crate) fn cmp_rhs_is_zero(rhs: &Operand) -> bool {
    matches!(rhs, Operand::Const(IrConst::Zero))
        || matches!(
            rhs,
            Operand::Const(IrConst::I8(0) | IrConst::I16(0) | IrConst::I32(0))
        )
}

/// The immediate a `Cmp { Eq|Ne }` may be folded with a sub-word load into
/// `cmp{b,w} $imm, (mem)`. For `Eq`/`Ne` the memory compare agrees with the
/// load+register-compare exactly on ZF whenever the constant is in a range
/// where both sign- and zero-extending the sub-word value keep `== imm` and
/// `byte/word == imm` equivalent: `[0, 127]` for bytes, `[0, 32767]` for
/// words (the constant is then non-negative, so a match can only occur for
/// values whose extension equals the value itself). Full 32-bit loads accept
/// any i32. Returns `None` when the operand is not such a constant.
pub(crate) fn cmp_fold_imm(rhs: &Operand, load_ty: IrType) -> Option<i64> {
    let v = match rhs {
        Operand::Const(IrConst::Zero) => 0,
        Operand::Const(IrConst::I8(v)) => *v as i64,
        Operand::Const(IrConst::I16(v)) => *v as i64,
        Operand::Const(IrConst::I32(v)) => *v as i64,
        _ => return None,
    };
    match load_ty {
        IrType::I8 | IrType::U8 => (0..128).contains(&v).then_some(v),
        IrType::I16 | IrType::U16 => (0..32768).contains(&v).then_some(v),
        IrType::I32 | IrType::U32 | IrType::Ptr => Some(v),
        _ => None,
    }
}

/// Adjacent `load; cmp { Eq | Ne, rhs = imm }` pairs where the load's single
/// use is the compare. The backend folds these into `cmpb/cmpw/cmpl $imm,
/// (mem)`, eliminating a sub-word load + register-compare pair (and the
/// register that held the loaded value, which on the accumulator-based i686
/// backend is the dominant string-loop bloat vs GCC). Returns a map from the
/// Load's dest value id to (pointer value id, loaded type, compare immediate).
///
/// Soundness: for `Eq`/`Ne` only the ZF flag is consumed, and
/// `cmp{b,w,l} $imm, (mem)` agrees exactly with the folded `movX + cmpl` on ZF
/// for the immediates admitted by `cmp_fold_imm` (see there). The adjacency
/// requirement guarantees the pointer is still live at the compare site (no
/// instruction can redefine it in between), and `use_count == 1` guarantees no
/// other consumer reads the skipped load's value.
fn detect_load_cmp_mem_fold(
    block: &BasicBlock,
    use_counts: &[u32],
) -> FxHashMap<u32, (u32, IrType, i64)> {
    let mut out = FxHashMap::default();
    let n = block.instructions.len();
    for i in 0..n.saturating_sub(1) {
        let (load_dest, ptr, ty, seg) = match &block.instructions[i] {
            Instruction::Load {
                dest,
                ptr,
                ty,
                seg_override,
                volatile,
            } => {
                if *volatile {
                    // A volatile load must reach the backend as a real load
                    // instruction; folding it into a memory compare would
                    // still read memory once, BUT the folded form bypasses
                    // the Load emission path the dead-load peepholes key on,
                    // and single-use adjacency is not a sound proxy for the
                    // access contract.  Keep it simple and honest: no fold.
                    continue;
                }
                (dest.0, ptr.0, *ty, *seg_override)
            }
            _ => continue,
        };
        if seg != AddressSpace::Default {
            continue;
        }
        // Foldable widths map 1:1 onto cmpb/cmpw/cmpl; anything else (wide
        // pairs, floats, vectors, i128) is excluded.
        match ty {
            IrType::I8
            | IrType::U8
            | IrType::I16
            | IrType::U16
            | IrType::I32
            | IrType::U32
            | IrType::Ptr => {}
            _ => continue,
        }
        // The load's only consumer is the compare.
        if use_counts
            .get(load_dest as usize)
            .copied()
            .unwrap_or(u32::MAX)
            != 1
        {
            continue;
        }
        let (op, lhs, rhs, cmp_ty) = match &block.instructions[i + 1] {
            Instruction::Cmp {
                op, lhs, rhs, ty, ..
            } => (*op, lhs, rhs, *ty),
            _ => continue,
        };
        if !matches!(op, IrCmpOp::Eq | IrCmpOp::Ne) {
            continue;
        }
        if !matches!(lhs, Operand::Value(v) if v.0 == load_dest) {
            continue;
        }
        let Some(imm) = cmp_fold_imm(rhs, ty) else {
            continue;
        };
        match cmp_ty {
            IrType::I8
            | IrType::U8
            | IrType::I16
            | IrType::U16
            | IrType::I32
            | IrType::U32
            | IrType::Ptr => {}
            _ => continue,
        }
        out.insert(load_dest, (ptr, ty, imm));
    }
    out
}

/// Whole-function set of values that the codegen loop folds away entirely —
/// they emit no code and write no value, so they must not occupy a register or
/// a stack slot (the register allocator otherwise parks the dead value in a
/// caller-saved register, stealing it from a live loop pointer). Two cases:
///
/// 1. Loads whose single use is a foldable adjacent `Cmp { Eq|Ne, imm }` AND
///    whose pointer is a plain value (not a folded GEP / indexed GEP / global
///    address) — folded into `cmp{b,w,l} $imm,(mem)`.
/// 2. Cmp results (plus their Copy/Cast chain) fused into a CondBranch — the
///    boolean is never materialized.
///
/// Mirrors the generation-loop skip conditions exactly.
pub(crate) fn build_folded_value_set(
    func: &IrFunction,
    tls_symbols: &FxHashSet<String>,
    absolute_symbols: &FxHashSet<String>,
) -> FxHashSet<u32> {
    let use_counts = count_value_uses(func);
    let stab = analyze_base_stability(func);
    let gep_fold_map = build_gep_fold_map(func, &use_counts, &stab);
    let global_addr_map = build_global_addr_map(func, tls_symbols, Some(absolute_symbols));
    let mut set = FxHashSet::default();
    for block in &func.blocks {
        // (1) load → memory compare.  Indexed GEPs feeding these loads are
        // never skipped at generation (the load_cmp_ptrs priority guard), so
        // they do not block the fold; const-folded / global ptrs are still
        // skipped producers the memory compare cannot resolve.
        for (dest, (ptr, _ty, _imm)) in detect_load_cmp_mem_fold(block, &use_counts) {
            if !gep_fold_map.contains_key(&ptr) && !global_addr_map.contains_key(&ptr) {
                set.insert(dest);
            }
        }
        // (2) fused compare-and-branch: the boolean (and any Copy/Cast chain)
        // feeding the CondBranch never materializes. Integer compares only —
        // FP fusion is backend-gated (false on i686, where this set is used).
        if let Some((cmp_idx, chain_end, _)) =
            detect_cmp_branch_fusion(block, &use_counts, false, true)
        {
            let end = chain_end.unwrap_or(cmp_idx);
            for inst in &block.instructions[cmp_idx..=end] {
                if let Some(dest) = inst.dest() {
                    set.insert(dest.0);
                }
            }
        }
    }
    set
}

/// Adjacent `cmp; select` / `cmp; copy|zcast; select`.
/// Returns `(select_idx, cmp_idx, dead_mid_idx)`.
fn detect_cmp_select_fusion(
    block: &BasicBlock,
    use_counts: &[u32],
) -> Vec<(usize, usize, Option<usize>)> {
    let uses = |v: u32| -> u32 { use_counts.get(v as usize).copied().unwrap_or(u32::MAX) };
    let mut out = Vec::new();
    for (sel_idx, inst) in block.instructions.iter().enumerate() {
        let Instruction::Select {
            cond: Operand::Value(cond_v),
            ty: sel_ty,
            ..
        } = inst
        else {
            continue;
        };
        if sel_ty.is_long_double() || sel_ty.is_128bit() || sel_idx == 0 {
            continue;
        }
        // Adjacent only: re-emitting the Cmp at the Select clobbers any
        // scratch the intervening ops reused (pgo_sections k-87 bug).
        let mut cmp_idx = None;
        let mut mid_idx = None;
        match &block.instructions[sel_idx - 1] {
            Instruction::Cmp { dest, .. } if dest.0 == cond_v.0 => {
                cmp_idx = Some(sel_idx - 1);
            }
            Instruction::Copy {
                dest,
                src: Operand::Value(src),
            } if dest.0 == cond_v.0 && sel_idx >= 2 => {
                if let Instruction::Cmp { dest: cd, .. } = &block.instructions[sel_idx - 2] {
                    if cd.0 == src.0 {
                        cmp_idx = Some(sel_idx - 2);
                        mid_idx = Some(sel_idx - 1);
                    }
                }
            }
            Instruction::Cast {
                dest,
                src: Operand::Value(src),
                from_ty,
                to_ty,
            } if dest.0 == cond_v.0
                && sel_idx >= 2
                && from_ty.is_integer()
                && to_ty.is_integer() =>
            {
                if let Instruction::Cmp { dest: cd, .. } = &block.instructions[sel_idx - 2] {
                    if cd.0 == src.0 {
                        cmp_idx = Some(sel_idx - 2);
                        mid_idx = Some(sel_idx - 1);
                    }
                }
            }
            _ => {}
        }
        let Some(ci) = cmp_idx else { continue };
        let Instruction::Cmp {
            dest: cmp_dest,
            ty: cmp_ty,
            ..
        } = &block.instructions[ci]
        else {
            continue;
        };
        if cmp_ty.is_float() || cmp_ty.is_long_double() || cmp_ty.is_128bit() {
            continue;
        }
        if crate::common::types::target_is_32bit() && matches!(cmp_ty, IrType::I64 | IrType::U64) {
            continue;
        }
        if mid_idx.is_some() {
            if uses(cmp_dest.0) != 1 || uses(cond_v.0) != 1 {
                continue;
            }
        } else if uses(cmp_dest.0) != 1 {
            continue;
        }
        out.push((sel_idx, ci, mid_idx));
    }
    out
}

#[derive(Clone)]
struct ConditionalIncrementFusion {
    select_idx: usize,
    add_idx: usize,
    cmp_idx: Option<usize>,
    base: Operand,
    increment_ty: IrType,
    select_ty: IrType,
    increment_on_true: bool,
}

/// Recognize an integer compare/select arm of the form `base + 1` while the
/// other arm is exactly `base`.  The producer has one use, so a backend with a
/// conditional-increment instruction may omit the Add entirely.
///
/// This is deliberately an SSA-level combine rather than an assembly
/// peephole. The other Select arm keeps `base` live through the Select in the
/// allocator, and the one-use proof makes deleting the Add independent of
/// physical-register assignment and CFG layout.
fn detect_conditional_increment_selects(
    block: &BasicBlock,
    use_counts: &[u32],
    base_stability: &BaseStability,
) -> Vec<ConditionalIncrementFusion> {
    let definitions: FxHashMap<u32, (usize, &Instruction)> = block
        .instructions
        .iter()
        .enumerate()
        .filter_map(|(index, instruction)| {
            instruction
                .dest()
                .map(|dest| (dest.0, (index, instruction)))
        })
        .collect();
    let mut out = Vec::new();
    for (select_idx, instruction) in block.instructions.iter().enumerate() {
        let Instruction::Select {
            cond,
            true_val,
            false_val,
            ty,
            ..
        } = instruction
        else {
            continue;
        };
        if !ty.is_integer() || ty.is_128bit() {
            continue;
        }

        for (increment, base, increment_on_true) in
            [(true_val, false_val, true), (false_val, true_val, false)]
        {
            let Operand::Value(increment_value) = increment else {
                continue;
            };
            if use_counts
                .get(increment_value.0 as usize)
                .copied()
                .unwrap_or(u32::MAX)
                != 1
                || base_stability.def_count.get(&increment_value.0).copied() != Some(1)
            {
                continue;
            }

            let Some(&(add_idx, add)) = definitions.get(&increment_value.0) else {
                continue;
            };
            if add_idx >= select_idx {
                continue;
            }
            let Instruction::BinOp {
                op: IrBinOp::Add,
                lhs,
                rhs,
                ty: add_ty,
                ..
            } = add
            else {
                continue;
            };
            // Preserve the Add's arithmetic width. The frontend currently
            // represents a U32 conditional expression as an I64 Select even
            // though both arms are zero-extended U32 values. A 32-bit CSINC
            // reproduces the required U32 wrap and zero-extension; widening
            // signed or narrowing combinations require explicit casts and are
            // deliberately left to ordinary lowering.
            let width_compatible = add_ty == ty
                || (add_ty.is_integer()
                    && ty.is_integer()
                    && !ty.is_128bit()
                    && (add_ty.size() == ty.size() || (*add_ty == IrType::U32 && ty.size() >= 4)));
            if !width_compatible || !matches!(add_ty.size(), 4 | 8) {
                continue;
            }
            let is_one = |operand: &Operand| matches!(operand, Operand::Const(constant) if constant.to_i64() == Some(1));
            let same_operand = |a: &Operand, b: &Operand| match (a, b) {
                (Operand::Value(a), Operand::Value(b)) => a == b,
                (Operand::Const(a), Operand::Const(b)) => a.to_hash_key() == b.to_hash_key(),
                _ => false,
            };
            let matches_base = (same_operand(lhs, base) && is_one(rhs))
                || (same_operand(rhs, base) && is_one(lhs));
            if !matches_base {
                continue;
            }
            // LCCC's post-phi IR permits repeated Copy definitions of one
            // value id. The Add and Select still observe the same dynamic base
            // only when no intervening instruction redefines that id.
            if let Operand::Value(base_value) = base {
                if block.instructions[add_idx + 1..select_idx]
                    .iter()
                    .any(|instruction| instruction.dest() == Some(*base_value))
                {
                    continue;
                }
            }

            // If the condition is a single-use integer Cmp and the only IR
            // instruction between it and the Select is the Add being removed,
            // consume the comparison flags directly. This covers the common
            // frontend order `Cmp; Add; Select` without the unsafe general
            // reordering that the ordinary cmp-select fusion intentionally
            // rejects.
            let cmp_idx = match cond {
                Operand::Value(condition)
                    if use_counts
                        .get(condition.0 as usize)
                        .copied()
                        .unwrap_or(u32::MAX)
                        == 1
                        && base_stability.def_count.get(&condition.0).copied() == Some(1) =>
                {
                    definitions.get(&condition.0).and_then(
                        |&(index, instruction)| match instruction {
                            Instruction::Cmp { ty, .. }
                                if index < select_idx
                                    && !ty.is_float()
                                    && !ty.is_long_double()
                                    && !ty.is_128bit()
                                    && (index + 1 == select_idx
                                        || (index + 2 == select_idx && add_idx == index + 1)) =>
                            {
                                Some(index)
                            }
                            _ => None,
                        },
                    )
                }
                _ => None,
            };

            out.push(ConditionalIncrementFusion {
                select_idx,
                add_idx,
                cmp_idx,
                base: base.clone(),
                increment_ty: *add_ty,
                select_ty: *ty,
                increment_on_true,
            });
            break;
        }
    }
    out
}

/// Mul whose single use is a nearby Add. Map: mul_idx → add_idx.
/// One recorded mul→(add/sub) fusion.
///
/// The negation fields carry the sign algebra: a `Neg` wrapping the product
/// (`-(a*b) ± c`, shape 1) and/or a `Neg` wrapping the partner's result
/// (`-(a*b ± c)`, shape 2) flips the fused family, which the driver
/// materialises through `emit_fused_fma`.  Both Neg instructions are consumed
/// by the fusion and skipped at emission time, exactly like the partner.
#[derive(Clone, Copy)]
struct MulAddFusion {
    partner_idx: usize,
    neg_product_idx: Option<usize>,
    neg_result_idx: Option<usize>,
    negate_product: bool,
    negate_addend: bool,
}

/// A float `Add` whose destination feeds the loop-carried accumulator web
/// AND whose non-product operand is itself a member of that web: the
/// reduction step `acc' = acc + product` (either operand order). Splitting
/// it keeps the multiply off the serial chain. See `detect_mul_add_fusions`.
fn reduction_step(
    accumulator_dests: &FxHashSet<u32>,
    add_dest: u32,
    product: u32,
    lhs: &Operand,
    rhs: &Operand,
) -> bool {
    let addend = match (lhs, rhs) {
        (Operand::Value(v), other) | (other, Operand::Value(v)) if v.0 == product => other,
        _ => return false,
    };
    accumulator_dests.contains(&add_dest)
        && matches!(addend, Operand::Value(a) if accumulator_dests.contains(&a.0))
}

/// A float `Sub` into the accumulator web whose PRODUCT is what carries the
/// recurrence: one factor of the multiply is a member of the web and the
/// other operand of the subtraction is not, as in `s' = s * a - x` and
/// `s' = x - s * a`.
///
/// This is the opposite of a reduction step.  There the accumulator is the
/// operand the product is subtracted from, and fusing would put the
/// multiply's latency on a chain that had only the subtraction's.  Here the
/// multiply IS on the chain -- the next `s` cannot start before `s * a` --
/// and fusing takes it off: a multiply and a subtract (8 cycles on every x86
/// core since Haswell) become one fused instruction (4).  Measured on an Ice
/// Lake Xeon, ns per iteration: `s = s * a - x[i]` 2.41 split, 1.19 for GCC
/// 16.2 and Clang 23.1.5, which fuse it.
fn recurrence_product(
    accumulator_dests: &FxHashSet<u32>,
    factors: (&Operand, &Operand),
    product: u32,
    lhs: &Operand,
    rhs: &Operand,
) -> bool {
    let carried =
        |op: &Operand| matches!(op, Operand::Value(v) if accumulator_dests.contains(&v.0));
    let other = match (lhs, rhs) {
        (Operand::Value(v), other) | (other, Operand::Value(v)) if v.0 == product => other,
        _ => return false,
    };
    (carried(factors.0) || carried(factors.1)) && !carried(other)
}

fn detect_mul_add_fusions(
    block: &BasicBlock,
    use_counts: &[u32],
    fuse_float: bool,
    fp_contract: crate::common::fp_contract::FpContract,
    fp_tags: &crate::common::fp_contract::FpExprTags,
    // Integer `acc - a*b` -> msub (AArch64; see supports_fused_int_mul_sub).
    fuse_int_sub: bool,
    // Float Mul;Sub -> fmsub/fnmsub (levkropp e3b21b8f, audited port).
    // False when the backend lacks the instruction or CCC_NO_FMSUB is set.
    fuse_float_sub: bool,
    // Loop-carried accumulator web (see `accumulator_dests` in
    // generate_function). Fusing a reduction step `acc' = acc + a*b` puts
    // the multiply on the accumulator's serial dependency chain: each
    // iteration pays the FMA latency instead of the add latency, while the
    // multiply could have issued off-chain. llvm-mca (LLVM 23.1) on the
    // dot-product body: split 3.0 cycles/iteration on alderlake,
    // sapphirerapids, znver4 and znver5 vs fused 5.0 (Intel) / 4.0 (AMD).
    // The plain-Add family is refused only for a true reduction step (see
    // `reduction_step`), GCC's avoid_fma_chains criterion: when the addend
    // is loop-invariant and the product itself depends on the recurrence
    // (mandelbrot's `zi' = 2*zr*zi + ci`) the multiply is ON the chain
    // anyway and fusion shortens it. The Sub and negated families keep their
    // measured destination-only calibration (fmsub into an accumulator was a
    // 13% nbody regression). Integer fusion is unaffected: integer madd/msub
    // latency equals the multiply's, so no chain grows.
    accumulator_dests: &FxHashSet<u32>,
) -> FxHashMap<usize, MulAddFusion> {
    let mut fusion_map: FxHashMap<usize, MulAddFusion> = FxHashMap::default();
    // `a*b + c*d` must not fuse the first mul with an add whose other
    // operand is a not-yet-executed mul.
    let mut claimed_adds: FxHashSet<usize> = FxHashSet::default();

    for (idx, inst) in block.instructions.iter().enumerate() {
        let (mul_dest, mul_ty, factors) = match inst {
            Instruction::BinOp {
                dest,
                op: IrBinOp::Mul,
                lhs,
                rhs,
                ty,
            } => (dest, ty, (lhs, rhs)),
            _ => continue,
        };
        if (mul_ty.is_float() && !fuse_float)
            || matches!(mul_ty, IrType::F128 | IrType::I128 | IrType::U128)
            || (crate::common::types::target_is_32bit()
                && matches!(mul_ty, IrType::I64 | IrType::U64))
        {
            continue;
        }
        if use_counts.get(mul_dest.0 as usize).copied().unwrap_or(0) != 1 {
            continue;
        }

        // Fused sequence is emitted AT the mul, before skipped insts run.
        // Skipped Copy/Cast must not define an Add operand (nbody energy()).
        let mut add_idx = None;
        let mut add_lhs_r = None;
        let mut add_rhs_r = None;
        let mut add_ty_r = None;
        let mut skipped_defs: [u32; 6] = [u32::MAX; 6];
        let mut skipped_count = 0usize;
        // Shape 1: `-(a*b) ± c`.  The product-side value the partner must
        // consume starts as the mul's own dest and becomes the Neg's dest
        // once a single-use Neg wrapped it.
        let mut neg_product_idx = None;
        let mut product_val = mul_dest.0;
        let max_scan = (idx + 6).min(block.instructions.len());
        for scan in (idx + 1)..max_scan {
            match &block.instructions[scan] {
                Instruction::Copy { dest, .. } | Instruction::Cast { dest, .. } => {
                    if skipped_count < skipped_defs.len() {
                        skipped_defs[skipped_count] = dest.0;
                        skipped_count += 1;
                    }
                }
                // `-(a*b) ± c`: a single-use Neg on the product flips the
                // product's sign; the fused instruction reads the mul's
                // ORIGINAL operands, so the Neg itself becomes dead.
                Instruction::UnaryOp {
                    dest,
                    op: crate::ir::reexports::IrUnaryOp::Neg,
                    src,
                    ..
                } if mul_ty.is_float()
                    && neg_product_idx.is_none()
                    && matches!(src, Operand::Value(v) if v.0 == mul_dest.0)
                    && use_counts.get(dest.0 as usize).copied().unwrap_or(0) == 1 =>
                {
                    neg_product_idx = Some(scan);
                    product_val = dest.0;
                }
                Instruction::BinOp {
                    dest: add_dest,
                    op: IrBinOp::Add,
                    lhs,
                    rhs,
                    ty,
                } if !(mul_ty.is_float()
                    && reduction_step(accumulator_dests, add_dest.0, product_val, lhs, rhs)) =>
                {
                    add_idx = Some(scan);
                    add_lhs_r = Some(lhs);
                    add_rhs_r = Some(rhs);
                    add_ty_r = Some(ty);
                    break;
                }
                // Float Sub fusion: `a - b*c` -> fmsub, `b*c - a` -> fnmsub
                // (both single-rounding, matching GCC -ffp-contract=fast).
                // Subs whose dest is a loop-carried accumulator stay split
                // (see accumulator_dests above) -- unless the product is
                // what carries the recurrence (`recurrence_product`).
                Instruction::BinOp {
                    dest: sub_dest,
                    op: IrBinOp::Sub,
                    lhs,
                    rhs,
                    ty,
                    ..
                } if mul_ty.is_float()
                    && fuse_float_sub
                    && (!accumulator_dests.contains(&sub_dest.0)
                        || recurrence_product(
                            accumulator_dests,
                            factors,
                            product_val,
                            lhs,
                            rhs,
                        )) =>
                {
                    add_idx = Some(scan);
                    add_lhs_r = Some(lhs);
                    add_rhs_r = Some(rhs);
                    add_ty_r = Some(ty);
                    break;
                }
                // Integer Sub fusion: `acc - a*b` -> msub (levkropp 9f064faa,
                // audited port). ONLY when the mul is the Sub's RHS — `a*b -
                // acc` has no msub form. Used by magic-number division
                // (strlen/itoa: q = n/10; r = n - q*10). No accumulator gate:
                // integer msub has the same latency as mul on shipping
                // AArch64 cores, so the chain never lengthens.
                Instruction::BinOp {
                    op: IrBinOp::Sub,
                    lhs,
                    rhs,
                    ty,
                    ..
                } if !mul_ty.is_float()
                    && fuse_int_sub
                    && matches!(rhs, Operand::Value(v) if v.0 == mul_dest.0) =>
                {
                    add_idx = Some(scan);
                    add_lhs_r = Some(lhs);
                    add_rhs_r = Some(rhs);
                    add_ty_r = Some(ty);
                    break;
                }
                _ => break,
            }
        }
        let (Some(next_idx), Some(add_lhs), Some(add_rhs), Some(add_ty)) =
            (add_idx, add_lhs_r, add_rhs_r, add_ty_r)
        else {
            continue;
        };
        if claimed_adds.contains(&next_idx) {
            continue;
        }
        let mul_is_lhs = matches!(add_lhs, Operand::Value(v) if v.0 == product_val);
        let mul_is_rhs = matches!(add_rhs, Operand::Value(v) if v.0 == product_val);
        if !mul_is_lhs && !mul_is_rhs {
            continue;
        }
        let defined_between = |op: &Operand| matches!(op, Operand::Value(v) if skipped_defs[..skipped_count].contains(&v.0));
        if defined_between(add_lhs) || defined_between(add_rhs) || mul_ty != add_ty {
            continue;
        }
        // The partner op decides the base family: Add -> +(product) + acc;
        // Sub with the product on the left -> +(product) - acc; Sub with it
        // on the right -> acc - product = -(product) + acc.
        let partner_op = match &block.instructions[next_idx] {
            Instruction::BinOp { op, .. } => *op,
            _ => continue,
        };
        let mut negate_product = neg_product_idx.is_some();
        let mut negate_addend = false;
        match partner_op {
            IrBinOp::Add => {}
            IrBinOp::Sub => {
                if mul_is_lhs {
                    negate_addend = true;
                } else {
                    negate_product = !negate_product;
                }
            }
            _ => continue,
        }
        // Shape 2: `-(a*b ± c)` — a single-use Neg directly on the partner's
        // result.  Folding it is exactly value-preserving GIVEN the fusion
        // (IEEE negation is a sign flip and every supported rounding mode
        // satisfies round(-x) = -round(x) for the fused vs split question
        // the contract governs), so it adds no contraction of its own; the
        // pair gate below therefore stays (mul_tag, partner_tag), the same
        // one the plain fusion answers to.  The fused instruction writes
        // the NEG's destination; the partner's dest dies with it.
        let mut neg_result_idx = None;
        if mul_ty.is_float() {
            // The trailing Neg must directly follow the partner: allowing
            // instructions between it and the partner would need the same
            // deferred-read clash analysis the gap fusion carries.
            if let Some(Instruction::UnaryOp {
                op: crate::ir::reexports::IrUnaryOp::Neg,
                src: neg_src,
                ..
            }) = block.instructions.get(next_idx + 1)
            {
                let partner_dest = match &block.instructions[next_idx] {
                    Instruction::BinOp { dest, .. } => dest.0,
                    _ => u32::MAX,
                };
                if matches!(neg_src, Operand::Value(v) if v.0 == partner_dest)
                    && use_counts.get(partner_dest as usize).copied().unwrap_or(0) == 1
                {
                    // Flip both signs: -(p ± a) = (-p) ∓ a.
                    negate_product = !negate_product;
                    negate_addend = !negate_addend;
                    neg_result_idx = Some(next_idx + 1);
                }
            }
        }
        // OP-36: FP contraction is pair-gated. `fast` fuses freely; `on`
        // requires the mul and the add to share one statement-root tag
        // (same source expression); untagged values (pass-generated,
        // inlined) fail closed. Integer fusion is unaffected.
        if mul_ty.is_float() {
            let add_dest = block.instructions[next_idx].dest().map(|d| d.0);
            let mul_tag = fp_tags.get(&mul_dest.0).copied();
            let add_tag = add_dest.and_then(|a| fp_tags.get(&a).copied());
            if !fp_contract.fuse_pair(mul_tag, add_tag) {
                continue;
            }
        }
        // Negated families carry the Sub-fusion discipline: the kill switch
        // applies, and neither the partner's nor the folded Neg's
        // destination may be a loop-carried accumulator (`acc += -(a*b)`
        // is `acc -= a*b` in source terms; the nbody calibration rules it).
        let negated = neg_product_idx.is_some() || neg_result_idx.is_some();
        if negated {
            if !fuse_float_sub {
                continue;
            }
            // The partner's own dest was gated at the scan; a folded Neg
            // writes the final value, which must not feed the chain either.
            let final_dest = match neg_result_idx {
                Some(n) => block.instructions[n].dest().map(|d| d.0),
                None => None,
            };
            if final_dest.is_some_and(|d| accumulator_dests.contains(&d)) {
                continue;
            }
        }
        claimed_adds.insert(next_idx);
        fusion_map.insert(
            idx,
            MulAddFusion {
                partner_idx: next_idx,
                neg_product_idx,
                neg_result_idx,
                negate_product,
                negate_addend,
            },
        );
    }
    fusion_map
}

/// Gap-fused multiply-add candidates (levkropp 2e57bcf2, audited port):
/// `fmul` at idx, one or two Load/GEP instructions between (nbody's j-side
/// address computation and velocity load), then `fadd` consuming the mul
/// result. The fmadd is emitted AT the Add so the gap instructions execute
/// first, in order. Returns (mul_idx, add_idx); the driver recomputes the
/// gap indices and validates register aliasing before committing (the multiply operands are
/// read LATER than liveness recorded, so no gap destination register may
/// alias them). Windows are disjoint from detect_mul_add_fusions by
/// construction: that scan breaks at Load/GEP, this one breaks at Copy/Cast,
/// so an Add is claimed by at most one detector. CCC_NO_GAP_FMA disables.
fn detect_gap_fma_fusions(
    block: &BasicBlock,
    use_counts: &[u32],
    fuse_float: bool,
    accumulator_dests: &FxHashSet<u32>,
    fp_contract: crate::common::fp_contract::FpContract,
    fp_tags: &crate::common::fp_contract::FpExprTags,
    fuse_float_sub: bool,
) -> Vec<(usize, usize, IrBinOp)> {
    let mut out = Vec::new();
    if !fuse_float || env_flag_set("CCC_NO_GAP_FMA") {
        return out;
    }
    // OP-36 pair gate helper: integer candidates skip the contract check.
    struct FpIntHelper;
    impl FpIntHelper {
        fn like(&self, ty: &IrType) -> bool {
            !ty.is_float()
        }
    }
    let fp_int = FpIntHelper;
    for (idx, inst) in block.instructions.iter().enumerate() {
        let (mul_dest, mul_ty, factors) = match inst {
            Instruction::BinOp {
                dest,
                op: IrBinOp::Mul,
                lhs,
                rhs,
                ty,
            } => (dest, ty, (lhs, rhs)),
            _ => continue,
        };
        if !mul_ty.is_float() || matches!(mul_ty, IrType::F128) {
            continue;
        }
        // Exactly one (global) use: the Add. Skipping the standalone Mul
        // emission is then safe -- nothing else ever reads mul_dest.
        if use_counts.get(mul_dest.0 as usize).copied().unwrap_or(0) != 1 {
            continue;
        }
        let mut gap_len = 0usize;
        let mut found = None;
        for j in (idx + 1)..block.instructions.len() {
            match &block.instructions[j] {
                // The gap may carry the full ADDRESS COMPUTATION chain —
                // Cast/Shl/Add integer math for the index, GEP, the
                // accumulator Load (the `p[i].vx -= t * mag` shapes where
                // expr_sink lifted the multiply above the address chain).
                // Every gap instruction must be SIDE-EFFECT-FREE for the
                // registers its dest may claim; the call-site clash
                // analysis rejects any gap dest whose physical register
                // or stack slot aliases a mul operand's (the deferred
                // emission re-reads the operands after the gap ran).
                // Bound the window so pathological blocks stay fast.
                Instruction::Load { .. }
                | Instruction::GetElementPtr { .. }
                | Instruction::Cast { .. }
                | Instruction::Copy { .. }
                | Instruction::GlobalAddr { .. }
                    if gap_len < 8 =>
                {
                    gap_len += 1;
                }
                Instruction::BinOp {
                    op:
                        IrBinOp::Shl
                        | IrBinOp::LShr
                        | IrBinOp::AShr
                        | IrBinOp::Add
                        | IrBinOp::Sub
                        | IrBinOp::Mul
                        | IrBinOp::And
                        | IrBinOp::Or
                        | IrBinOp::Xor,
                    ty: gty,
                    ..
                } if gap_len < 8 && !gty.is_float() => {
                    // Integer-only: an FP Add/Sub is the PARTNER, never a
                    // gap filler (match arms are ordered — this arm would
                    // otherwise swallow the fusion partner itself).
                    gap_len += 1;
                }
                Instruction::BinOp {
                    dest: add_dest,
                    op: partner_op @ (IrBinOp::Add | IrBinOp::Sub),
                    lhs,
                    rhs,
                    ty: add_ty,
                } if gap_len > 0 => {
                    let mul_used = matches!(lhs, Operand::Value(v) if v.0 == mul_dest.0)
                        || matches!(rhs, Operand::Value(v) if v.0 == mul_dest.0);
                    // Float Sub fusion mirrors the adjacent detector's
                    // policy: only under the fmsub contract, never into a
                    // loop-carried accumulator (the serial-chain latency
                    // discipline). The `acc - product` spelling (mul on the
                    // rhs) and `product - acc` (mul on the lhs) both fuse —
                    // vfnmadd/vfmsub respectively, matching GCC
                    // -ffp-contract=fast on the load-gap shapes
                    // (`p[i].vx -= t * mag` with the accumulator loaded
                    // between the multiply and the subtract).
                    let sub_ok = *partner_op == IrBinOp::Add || fuse_float_sub;
                    // Accumulator gate mirrors the adjacent detector: a
                    // plain-Add reduction step (`reduction_step`) and a
                    // Sub into the accumulator web stay split, since fusing
                    // them lengthens the serial dependency chain -- unless
                    // the product is what carries the chain
                    // (`recurrence_product`: `s = s * a - x[i]`, the load
                    // of `x[i]` being the gap).
                    let chain_step = if *partner_op == IrBinOp::Add {
                        reduction_step(accumulator_dests, add_dest.0, mul_dest.0, lhs, rhs)
                    } else {
                        accumulator_dests.contains(&add_dest.0)
                            && !recurrence_product(accumulator_dests, factors, mul_dest.0, lhs, rhs)
                    };
                    if mul_used
                        && add_ty == mul_ty
                        && sub_ok
                        && !chain_step
                        && (fp_int.like(mul_ty)
                            || fp_contract.fuse_pair(
                                fp_tags.get(&mul_dest.0).copied(),
                                fp_tags.get(&add_dest.0).copied(),
                            ))
                    {
                        found = Some((j, *partner_op));
                    }
                    break;
                }
                _ => break,
            }
        }
        if let Some((add_idx, partner_op)) = found {
            out.push((idx, add_idx, partner_op));
        }
    }
    out
}

fn collect_accumulator_dests(func: &IrFunction) -> FxHashSet<u32> {
    let mut accs: FxHashSet<u32> = func.loop_promoted_f64_values.iter().map(|v| v.0).collect();
    let mut copy_edges: Vec<(u32, u32)> = Vec::new(); // (dest, src)
    let mut copy_def_count: FxHashMap<u32, u32> = FxHashMap::default();
    for b in &func.blocks {
        for inst in &b.instructions {
            match inst {
                Instruction::Phi { dest, .. } => {
                    accs.insert(dest.0);
                }
                Instruction::Copy { dest, src } => {
                    if let Operand::Value(sv) = src {
                        copy_edges.push((dest.0, sv.0));
                    }
                    let c = copy_def_count.entry(dest.0).or_insert(0);
                    *c += 1;
                    if *c == 2 {
                        accs.insert(dest.0);
                    }
                }
                _ => {}
            }
        }
    }
    // Reverse closure over the (small) copy-edge list instead of
    // re-walking every instruction per round: O(rounds * edges).
    loop {
        let mut grew = false;
        for &(d, src) in &copy_edges {
            if accs.contains(&d) && accs.insert(src) {
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    accs
}

/// Hidden operand reads at the partner instruction of `detect_gap_fma_fusions`:
/// the multiply operands are consumed at `add_idx` rather than `mul_idx`, so
/// liveness must keep them alive across the intervening gap instructions
/// without extending past `add_idx` to `add_dest`'s later uses.
pub(crate) fn collect_gap_fma_point_reads(
    func: &IrFunction,
    fuse_float: bool,
    fp_contract: crate::common::fp_contract::FpContract,
    fuse_float_sub: bool,
) -> FxHashMap<(usize, usize), Vec<u32>> {
    let mut out: FxHashMap<(usize, usize), Vec<u32>> = FxHashMap::default();
    if !fuse_float || env_flag_set("CCC_NO_GAP_FMA") {
        return out;
    }
    let use_counts = count_value_uses(func);
    let accumulator_dests = collect_accumulator_dests(func);
    for (bi, block) in func.blocks.iter().enumerate() {
        for &(mul_idx, add_idx, _) in &detect_gap_fma_fusions(
            block,
            &use_counts,
            fuse_float,
            &accumulator_dests,
            fp_contract,
            &func.fp_expr_tags,
            fuse_float_sub,
        ) {
            if let Instruction::BinOp { lhs, rhs, .. } = &block.instructions[mul_idx] {
                let entry = out.entry((bi, add_idx)).or_default();
                for op in [lhs, rhs] {
                    if let Operand::Value(v) = op {
                        if !entry.contains(&v.0) {
                            entry.push(v.0);
                        }
                    }
                }
            }
        }
    }
    out
}

/// The GPR ALU-fusion width domain: scalar 32/64-bit integers.  Shared
/// by the middle-end fold prediction (bit_idioms' andn defer) and the
/// backend detectors below so the criteria exist in exactly one place
/// (audit P0-4: three independent spellings had to stay in sync by luck).
pub(crate) fn alu_fusion_width_ok(ty: IrType) -> bool {
    matches!(ty, IrType::I32 | IrType::U32 | IrType::I64 | IrType::U64)
}

/// The `CCC_NO_ANDN_FUSION` kill switch as ONE spelling: the middle-end
/// defer prediction (`scalar_andn_available` in passes/mod.rs) and the
/// backend emission gate (`supports_and_not`) must consult the same
/// switch, or the fold would defer to a fusion that never fires (or
/// fuse a shape the fold took back).  Read once per `run_passes`
/// invocation on the middle-end side, per emission on the backend side —
/// the value cannot change within one compilation either way.
pub(crate) fn andn_fusion_env_enabled() -> bool {
    std::env::var_os("CCC_NO_ANDN_FUSION").is_none()
}

/// Adjacent `shift-imm; op` that AArch64 encodes as one shifted-register
/// instruction (returns the index of `op`):
/// * `and`/`orr`/`eor` with the shift on either side;
/// * `add` with the shift on either side (`add d, o, x, lsl #k`);
/// * `sub` with the shift on the right (`sub d, o, x, lsl #k`): there is no
///   reverse-subtract, so `(x << k) - o` stays two instructions.
///
/// An add/sub whose other operand is a constant is left alone: the plain
/// shift followed by an immediate `add`/`sub` is the same two instructions
/// and needs no register for the constant. `shifted_operand_fusions`
/// filters the add/sub pairs another fusion already claims.
fn detect_shifted_logical_fusions(block: &BasicBlock, use_counts: &[u32]) -> FxHashSet<usize> {
    let mut logical_indices = FxHashSet::default();
    for (idx, pair) in block.instructions.windows(2).enumerate() {
        let (shift_dest, shift_ty, shift_amt) = match &pair[0] {
            Instruction::BinOp {
                dest,
                op,
                rhs: Operand::Const(c),
                ty,
                ..
            } if matches!(op, IrBinOp::Shl | IrBinOp::LShr | IrBinOp::AShr)
                && alu_fusion_width_ok(*ty) =>
            {
                (dest, ty, c)
            }
            _ => continue,
        };
        let Some(k) = shift_amt.to_i64() else {
            continue;
        };
        let max_shift = if matches!(shift_ty, IrType::I64 | IrType::U64) {
            63
        } else {
            31
        };
        if !(0..=max_shift).contains(&k) {
            continue;
        }
        if use_counts.get(shift_dest.0 as usize).copied().unwrap_or(0) != 1 {
            continue;
        }
        let (op, lhs, rhs, logical_ty) = match &pair[1] {
            Instruction::BinOp {
                op, lhs, rhs, ty, ..
            } if matches!(
                op,
                IrBinOp::And | IrBinOp::Or | IrBinOp::Xor | IrBinOp::Add | IrBinOp::Sub
            ) =>
            {
                (op, lhs, rhs, ty)
            }
            _ => continue,
        };
        let is_shift = |o: &Operand| matches!(o, Operand::Value(v) if v.0 == shift_dest.0);
        let register = |o: &Operand| !matches!(o, Operand::Const(_));
        let fusable = match op {
            IrBinOp::Add => (is_shift(lhs) && register(rhs)) || (is_shift(rhs) && register(lhs)),
            IrBinOp::Sub => is_shift(rhs) && !is_shift(lhs) && register(lhs),
            _ => is_shift(lhs) || is_shift(rhs),
        };
        if fusable && logical_ty == shift_ty {
            logical_indices.insert(idx + 1);
        }
    }
    logical_indices
}

/// `detect_shifted_logical_fusions` minus the add/sub pairs another fusion
/// owns: an add that a multiply-add, gap-fma or conditional increment emits
/// or the branch anchor covers (`OtherFusionClaims::add`), and a pair whose
/// shift sits inside the branch range. The shifted emission runs at the
/// shift and skips the partner, so a doubly claimed add would be emitted
/// twice. Logical partners are never claimed by those fusions.
fn shifted_operand_fusions(
    block: &BasicBlock,
    use_counts: &[u32],
    claims: &OtherFusionClaims<'_>,
) -> FxHashSet<usize> {
    detect_shifted_logical_fusions(block, use_counts)
        .into_iter()
        .filter(|&i| {
            let arithmetic = matches!(
                block.instructions.get(i),
                Some(Instruction::BinOp {
                    op: IrBinOp::Add | IrBinOp::Sub,
                    ..
                })
            );
            !arithmetic || !(claims.add(i) || claims.by_branch(i.saturating_sub(1)))
        })
        .collect()
}

/// Detect `Not` + `And` pairs fusable into one 3-operand `andn`.
/// `pub(crate)` so the bit_idioms contract test can run the REAL backend
/// detector next to the middle-end fold prediction over the same
/// scenarios (audit P0-2): the two predicates must agree, or the fold
/// would either erase a fusion the backend cannot emit or leave a Not
/// the backend would have fused.
pub(crate) fn detect_and_not_fusions(block: &BasicBlock, use_counts: &[u32]) -> FxHashSet<usize> {
    let mut and_indices = FxHashSet::default();
    for (idx, pair) in block.instructions.windows(2).enumerate() {
        let (not_dest, not_ty) = match &pair[0] {
            Instruction::UnaryOp {
                dest,
                op: crate::ir::reexports::IrUnaryOp::Not,
                ty,
                ..
            } if alu_fusion_width_ok(*ty) => (*dest, *ty),
            _ => continue,
        };
        if use_counts.get(not_dest.0 as usize).copied().unwrap_or(0) != 1 {
            continue;
        }
        let Instruction::BinOp {
            op: IrBinOp::And,
            lhs,
            rhs,
            ty,
            ..
        } = &pair[1]
        else {
            continue;
        };
        if *ty == not_ty
            && (matches!(lhs, Operand::Value(v) if *v == not_dest)
                || matches!(rhs, Operand::Value(v) if *v == not_dest))
        {
            and_indices.insert(idx + 1);
        }
    }
    and_indices
}

fn function_text_section(func: &IrFunction, function_sections: bool, retain: bool) -> String {
    if let Some(ref sect) = func.section {
        if !sect.is_empty() {
            return sect.clone();
        }
    }
    if function_sections || retain {
        format!(".text.{}", func.name)
    } else {
        ".text".to_string()
    }
}

fn emit_switch_to_section(cg: &mut dyn ArchCodegen, sect: &str, retain: bool) {
    let sect = if sect.is_empty() { ".text" } else { sect };
    if cg.state_ref().current_text_section == sect && cg.state_ref().current_text_retain == retain {
        return;
    }
    cg.state().current_text_section = sect.to_string();
    cg.state().current_text_retain = retain;
    if sect == ".text" && !retain {
        cg.state().emit(".text");
    } else {
        cg.state().restore_current_text_section();
    }
}

pub fn generate_module_with_debug(
    cg: &mut dyn ArchCodegen,
    module: &IrModule,
    debug_info: bool,
    source_mgr: Option<&crate::common::source::SourceManager>,
) -> String {
    cg.state().debug_info = debug_info;
    generate_module(cg, module, source_mgr)
}

pub fn generate_module(
    cg: &mut dyn ArchCodegen,
    module: &IrModule,
    source_mgr: Option<&crate::common::source::SourceManager>,
) -> String {
    // Freeze this module's control once, not once per function, and avoid
    // running the analysis on backends whose switch emitters do not use it.
    // Not at -O0 (`disable_regalloc`): a jump table without its range check
    // leaves the default block with no way in, and only the optimizing tiers
    // retire that default (`switch_cover`). Unoptimized code keeps the check
    // and a reachable default, as GCC's does.
    cg.state().switch_bounds_enabled = cg.supports_switch_bounds()
        && !cg.state_ref().disable_regalloc
        && !crate::passes::pass_disabled(
            std::env::var("CCC_DISABLE_PASSES").unwrap_or_default(),
            "intbounds",
        );
    if let Some(homes) = &cg.state_ref().debug_homes {
        let mut homes = homes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        homes.parameters.clear();
        homes.locals.clear();
    }
    pre_size_output_buffer(cg, module);
    collect_symbol_sets(cg, module);
    let file_table = build_and_emit_dwarf_file_table(cg, module, source_mgr);

    let ptr_dir = cg.ptr_directive();
    let pic_mode = cg.state_ref().pic_mode;
    // GCC-parity data-alignment policy: under -Os/-Oz GCC stops promoting
    // large statics to 16-byte alignment (DATA_ALIGNMENT honors
    // optimize_size); the padding would be real flat-image bytes in
    // size-gated segments such as the Linux boot setup.
    let optimize_size = cg.optimize_for_size();
    let referenced_symbols = collect_referenced_symbols(module);
    let split_data = cg.state_ref().data_sections;
    common::emit_data_sections(
        &mut cg.state().out,
        module,
        ptr_dir,
        pic_mode,
        optimize_size,
        split_data,
        &referenced_symbols,
    );
    cg.state().optimize_size = optimize_size;
    let aligned_globals =
        super::global_alignment::aligned16_globals(module, ptr_dir, optimize_size, cg.state_ref());
    let aligned_static_params = super::global_alignment::compute_aligned16_static_params(
        module,
        &aligned_globals,
        optimize_size,
    );
    cg.state().aligned16_globals = aligned_globals;
    cg.state().aligned16_static_params = aligned_static_params;

    // Top-level asm("...") (e.g. musl `_start`). Switch to .text first so
    // labels/code land in the correct section.
    //
    // File-scope `__asm__` is user-authored text — the same provenance class
    // as function-body inline asm — so it gets the target's `#APP`/`#NO_APP`
    // brackets: the driver's -mgeneral-regs-only SIMD scanner must exempt a
    // top-level `__asm__("movi v0.16b, #0")` exactly like a function-body
    // one, and the x86 text peephole must never rewrite a top-level user
    // template.  One deliberate, documented divergence from gcc's .s shape
    // (gcc emits top-level asm unmarked): the markers are assembler comment
    // lines, semantically invisible to GAS/objdump/objcopy.
    if !module.toplevel_asm.is_empty() {
        cg.state().emit(".text");
        let markers = cg.asm_block_markers();
        let nonempty = module.toplevel_asm.iter().any(|s| !s.trim().is_empty());
        if let Some((open, _)) = markers {
            if nonempty {
                cg.state().emit(open);
            }
        }
        for asm_str in &module.toplevel_asm {
            cg.emit_toplevel_asm(asm_str);
        }
        if let Some((_, close)) = markers {
            if nonempty {
                cg.state().emit(close);
            }
        }
    }

    // Numeric `.set sym, <number>` → absolute symbols (glibc `_NL_CURRENT_DEFINE`).
    // Addresses are link-time constants and must never go through the GOT.
    for asm_str in &module.toplevel_asm {
        for line in asm_str.lines() {
            let t = line.trim();
            if let Some(rest) = t.strip_prefix(".set ") {
                let mut it = rest.splitn(2, ',');
                if let (Some(sym), Some(val)) = (it.next(), it.next()) {
                    let sym = sym.trim();
                    let val = val.trim();
                    if !sym.is_empty() && looks_like_absolute_imm(val) {
                        cg.state().absolute_symbols.insert(sym.to_string());
                    }
                }
            }
        }
    }

    emit_extern_visibility_directives(cg, module, &referenced_symbols);
    let ipa_reorder = cg.ipa_reorder_functions();
    emit_functions_and_sections(cg, module, source_mgr, &file_table, ipa_reorder);
    emit_aliases(cg, module);
    emit_ifuncs(cg, module);
    emit_symver_directives(cg, module);
    emit_symbol_attrs(cg, module, &referenced_symbols);
    emit_init_fini_arrays(cg, module, ptr_dir);

    cg.emit_runtime_stubs();
    cg.state().emit_fp_const_pool();

    // Flush collected nested-function trampoline template/slot blocks.
    // They switch to .data.rel.ro and MUST live outside any function body:
    // interleaving data directives mid-function corrupted the peephole /
    // assembler stream at -O1 (label/instruction mapping shifted; see
    // 20000822-1). At the very end of the text section this is safe — the
    // trailing GNU-stack note below switches sections again anyway.
    for block in std::mem::take(&mut cg.state().trampoline_data_blocks) {
        cg.state().emit(&block);
        cg.state().emit("");
    }

    cg.state().emit("");
    // Nested-function trampolines execute code on the stack: mark the
    // stack executable (GCC does the same for trampoline-using units).
    if cg.state_ref().requires_executable_stack {
        cg.state().emit(".section .note.GNU-stack,\"x\",@progbits");
    } else {
        cg.state().emit(".section .note.GNU-stack,\"\",@progbits");
    }

    // Drain any dual-layout records that were never consumed (functions
    // the emission loop skips — e.g. gnu_inline definitions): a stale
    // record must not outlive this module's emission, or a later
    // translation unit compiled by this process could take it by name and
    // reconstruct a garbage "original" order from the wrong block count
    // (the count check would catch it, but draining closes the class).
    crate::passes::block_layout::clear_chain_candidates();

    // Debug-only mechanical closure of the sink-coverage invariant: every
    // byte the backends emitted was classified by the shadow-epoch scanner.
    // An emit method that completes a line without debug_scan_tail() (the
    // emit_cmp_zero_mem_sized escape hatch the PR #637 audit found) fails
    // HERE, at the only point where "nothing else will touch the buffer"
    // is guaranteed, instead of silently blinding the validator to its
    // text. Release builds compile this away with the rest of the epoch
    // machinery; foreign-ISA targets return immediately (they never scan).
    cg.state().out.debug_assert_fully_scanned();

    std::mem::take(&mut cg.state().out.buf)
}

/// Conservative recogniser for numeric `.set` RHSes (`42`, `-1`, `0x1f`).
fn looks_like_absolute_imm(val: &str) -> bool {
    let s = val.strip_prefix(['+', '-']).unwrap_or(val);
    if s.is_empty() {
        return false;
    }
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        return !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit());
    }
    s.chars().all(|c| c.is_ascii_digit())
}

fn pre_size_output_buffer(cg: &mut dyn ArchCodegen, module: &IrModule) {
    let total_insts: usize = module
        .functions
        .iter()
        .map(|f| {
            f.blocks
                .iter()
                .map(|b| b.instructions.len() + 1)
                .sum::<usize>()
        })
        .sum();
    let estimated_bytes = (total_insts * 40).clamp(256 * 1024, 64 * 1024 * 1024);
    let state = cg.state();
    if state.out.buf.capacity() < estimated_bytes {
        state
            .out
            .buf
            .reserve(estimated_bytes - state.out.buf.capacity());
    }
}

fn collect_symbol_sets(cg: &mut dyn ArchCodegen, module: &IrModule) {
    let state = cg.state();
    state
        .extern_function_symbols
        .extend(module.extern_function_symbols.iter().cloned());
    state
        .noplt_symbols
        .extend(module.noplt_symbols.iter().cloned());
    for func in &module.functions {
        if func.is_fastcall {
            state.i686_fastcall_symbols.insert(func.name.clone());
        }
        if !func.is_declaration {
            state.defined_symbols.insert(func.name.clone());
        }
        if func.is_static
            || matches!(
                func.visibility.as_deref(),
                Some("hidden" | "internal" | "protected")
            )
        {
            state.local_symbols.insert(func.name.clone());
        }
    }
    for (alias_name, _, _) in &module.aliases {
        state.defined_symbols.insert(alias_name.clone());
    }
    for (ifunc_name, _, is_local, vis) in &module.ifuncs {
        state.defined_symbols.insert(ifunc_name.clone());
        if *is_local || matches!(vis.as_deref(), Some("hidden" | "internal" | "protected")) {
            state.local_symbols.insert(ifunc_name.clone());
        }
    }
    for global in &module.globals {
        if global.is_static
            || matches!(
                global.visibility.as_deref(),
                Some("hidden" | "internal" | "protected")
            )
        {
            state.local_symbols.insert(global.name.clone());
        }
        if global.is_thread_local {
            state.tls_symbols.insert(global.name.clone());
        }
        if global.is_weak && global.is_extern {
            state.weak_extern_symbols.insert(global.name.clone());
        }
    }
    for (name, is_weak, visibility) in &module.symbol_attrs {
        if matches!(
            visibility.as_deref(),
            Some("hidden" | "internal" | "protected")
        ) {
            state.local_symbols.insert(name.clone());
        }
        if *is_weak {
            state.weak_extern_symbols.insert(name.clone());
        }
    }
    // One model per TLS symbol, decided once for the whole module so every
    // access of the symbol (and every backend) agrees.
    state.tls_models = crate::common::tls::model_table(module, state.tls_policy);
    crate::common::tls::install_call_sequence_symbols(&state.tls_models);
    for (label, _) in &module.string_literals {
        state.local_symbols.insert(label.clone());
    }
    for (label, _) in &module.wide_string_literals {
        state.local_symbols.insert(label.clone());
    }
    // `__builtin_cpu_supports` emits its probe helper into this translation
    // unit (see common::cpu_probe), so the helper's words, its `ready` flag
    // and its initialiser are local definitions here.  Without this the i686
    // PIC backend takes them for external data and materialises each probe
    // read through a GOT slot (`movl __lccc_cpu_w..@GOT(%ebx)`, `call
    // __lccc_cpu_init@PLT`), which costs an indirection per read and made the
    // object depend on the assembler's GOT-relocation handling; GCC addresses
    // its own `__cpu_model` directly.  Harmless on targets that never
    // reference the symbols (AArch64/RISC-V lower the builtin to a constant).
    if crate::common::cpu_probe::runtime_needed() {
        for symbol in crate::common::cpu_probe::defined_symbols() {
            state.local_symbols.insert(symbol.to_string());
        }
    }
}

fn build_and_emit_dwarf_file_table(
    cg: &mut dyn ArchCodegen,
    module: &IrModule,
    source_mgr: Option<&crate::common::source::SourceManager>,
) -> FxHashMap<String, u32> {
    if !cg.state_ref().debug_info {
        return FxHashMap::default();
    }
    let Some(sm) = source_mgr else {
        return FxHashMap::default();
    };

    // The unit's own file is always entry 1: a function that folds away at
    // -O2 carries no instruction spans, and a table built from spans alone
    // would then name no file at all -- taking every `.loc`, the line program
    // and the compile unit with it, which is how `-g` used to produce an
    // object with no debug sections whenever a translation unit optimized to
    // nothing. GCC lists the primary file unconditionally for the same reason.
    let mut table: FxHashMap<String, u32> = FxHashMap::default();
    let mut next_id: u32 = 1;
    if let Some(name) = sm.primary_file_name() {
        table.insert(name.to_string(), 1);
        next_id = 2;
    }
    let mut add_span = |span: crate::common::source::Span| {
        if span.start == 0 && span.end == 0 {
            return;
        }
        let loc = sm.resolve_span(span);
        if let Entry::Vacant(e) = table.entry(loc.file) {
            e.insert(next_id);
            next_id += 1;
        }
    };
    for func in &module.functions {
        if func.is_declaration {
            continue;
        }
        for block in &func.blocks {
            for span in &block.source_spans {
                add_span(*span);
            }
        }
        // Inline instances name a call file and a declarator file in
        // `.debug_info` (`DW_AT_call_file` / abstract-origin `decl_file`).
        // A system-header inline can survive with no instruction `.loc` in
        // that header (every body row folded into the caller or became a
        // builtin), so spans alone omit the file and the writer rightly
        // refuses to emit a call-file index into a table that lacks it.
        // GCC keeps the header in the line file table for the same reason.
        add_span(func.decl_span);
        add_span(func.body_span);
        for instance in &func.debug_inline_instances {
            add_span(instance.call_span);
            add_span(instance.decl_span);
        }
    }

    if !table.is_empty() {
        let mut entries: Vec<(&String, &u32)> = table.iter().collect();
        entries.sort_by_key(|(_name, id)| *id);
        for (name, id) in entries {
            cg.state()
                .emit_fmt(format_args!(".file {} \"{}\"", id, escape_dwarf_path(name)));
        }
    }
    table
}

fn collect_referenced_symbols(module: &IrModule) -> FxHashSet<String> {
    let mut refs = FxHashSet::default();

    for func in &module.functions {
        if func.is_declaration {
            continue;
        }
        for block in &func.blocks {
            for inst in &block.instructions {
                match inst {
                    Instruction::Call { func: callee, .. } => {
                        refs.insert(callee.clone());
                    }
                    Instruction::GlobalAddr { name, .. } => {
                        refs.insert(name.clone());
                    }
                    Instruction::InlineAsm { input_symbols, .. } => {
                        for s in input_symbols.iter().flatten() {
                            let base = s.split('+').next().unwrap_or(s);
                            refs.insert(base.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    for global in &module.globals {
        fn collect_global_refs(init: &GlobalInit, refs: &mut FxHashSet<String>) {
            match init {
                GlobalInit::GlobalAddr(name) | GlobalInit::GlobalAddrOffset(name, _) => {
                    refs.insert(name.clone());
                }
                GlobalInit::GlobalLabelDiff(a, b, _) => {
                    refs.insert(a.clone());
                    refs.insert(b.clone());
                }
                GlobalInit::Compound(inits) => {
                    for sub in inits {
                        collect_global_refs(sub, refs);
                    }
                }
                _ => {}
            }
        }
        collect_global_refs(&global.init, &mut refs);
    }

    for asm_str in &module.toplevel_asm {
        for (sym_name, _, _) in &module.symbol_attrs {
            if asm_str.contains(sym_name.as_str()) {
                refs.insert(sym_name.clone());
            }
        }
    }

    for func in &module.functions {
        if !func.is_declaration {
            refs.insert(func.name.clone());
        }
    }
    for global in &module.globals {
        if !global.is_extern {
            refs.insert(global.name.clone());
        }
    }
    for (alias_name, target, _) in &module.aliases {
        refs.insert(alias_name.clone());
        refs.insert(target.clone());
    }
    for (ifunc_name, resolver, _, _) in &module.ifuncs {
        refs.insert(ifunc_name.clone());
        refs.insert(resolver.clone());
    }
    refs
}

fn emit_extern_visibility_directives(
    cg: &mut dyn ArchCodegen,
    module: &IrModule,
    referenced_symbols: &FxHashSet<String>,
) {
    for func in &module.functions {
        if func.is_declaration && referenced_symbols.contains(&func.name) {
            cg.state().emit_visibility(&func.name, &func.visibility);
        }
    }
}

/// Decide whether the dual-layout emission keeps the static-chain order.
///
/// The metric is `lines + branch_term * branch_cost` plus a stack-traffic veto,
/// all of it a *static count* of what a placement leaves taken. When the two
/// orders tie on that count the model has no opinion, and the historical rule
/// (`chain_count < orig_count`) handed the decision back to whichever order the
/// middle-end passes happened to append. When the rule was introduced
/// (8c4d1eac7) that was not a corner case: over the 49 benchmark programs then,
/// 32 of the 44 functions reaching this comparison were exact ties
/// (`CCC_DEBUG_CHAIN=1`). Later pipeline work decides most of them outright;
/// exact ties are now rare (four sites over the 86 benchmark programs and the
/// 1,220-file regression corpus), but where one sits on a hot path the rule
/// still decides it (see `tests/regression/check_layout_tie_rule.sh`).
///
/// On a tie the chain order is the better-founded default: its fall-throughs
/// were chosen by a greedy walk over the *same* structural weights the metric
/// sums, while the pre-chain order is an artefact of pass order. Measured at its
/// introduction, the tie rule was worth -7.4 % to -8.7 % wall-clock on
/// `expat_xml_scan` (31 interleaved paired rounds, two independent runs) and
/// inside the noise band on every other benchmark of the set. On the current
/// pipeline the same tie (reached with `CCC_DISABLE_PASSES=jump_thread`)
/// removes 0.59 % of the program's executed taken transfers (Callgrind,
/// identical output): the tie is the case where the append order is
/// demonstrably the wrong one.
///
/// The stack term is what keeps a tie from being a free choice, and it is
/// applied differently on each side of the tie:
///
/// * **Tie**: there is no placement win left to protect, so the only remaining
///   evidence is memory traffic, and the comparison is strict
///   (`chain_stack <= orig_stack`). A layout that buys fall-throughs by
///   lengthening a live range loses here -- this is what keeps a tie whose
///   chain order spills a loop counter on the append order.
/// * **No tie**: the historical 10 % band is kept exactly as measured. It is
///   asymmetric on purpose -- a wrongly accepted spill costs a few cycles, a
///   wrongly rejected layout costs the whole placement win -- and tightening it
///   would change decisions that were never the subject of this rule. The band
///   is calibrated on the measured disagreements that bracket it:
///   `linux_rbtree` (+2 operands on 28, +7.1 %, 13.6 % faster) is admitted,
///   `zstd_count` (+3 on 8, +37.5 %, 8.7 % slower -- the moved block spills a
///   loop counter that is reloaded every iteration) is not, and the +1-on-8
///   case (`double_reduction`) is discussed in
///   `docs/FOLLOWUP-2026-10-22-round2-layout-branch-cost.md`.
///
/// `tie_to_chain` is false when `CCC_LAYOUT_TIE_ORIG=1` is set, which restores
/// the historical `chain_count < orig_count` rule exactly (A/B bisection
/// surface, not a behaviour knob).
fn adopt_chain_layout(
    chain_count: u64,
    orig_count: u64,
    chain_stack: usize,
    orig_stack: usize,
    tie_to_chain: bool,
) -> bool {
    let tie = tie_to_chain && chain_count == orig_count;
    // The 10 % band exists because "a wrongly rejected layout costs the whole
    // placement win". On a tie there is no placement win left to protect -- the
    // metric has already declined to separate the orders -- so the only
    // evidence that remains is the stack term, and there the honest comparison
    // is strict: no measured win means no extra memory traffic.
    let stack_ok = if tie {
        chain_stack <= orig_stack
    } else {
        chain_stack * 10 <= orig_stack * 11
    };
    stack_ok && (chain_count < orig_count || tie)
}

/// Preserve the historical stack veto except for a strictly better masked-arm
/// layout whose extra static slots introduce no extra estimated hot-loop
/// traffic. A tie or an unmappable block never gets this exception.
fn adopt_chain_layout_with_hot_traffic(
    chain_count: u64,
    orig_count: u64,
    chain_stack: usize,
    orig_stack: usize,
    tie_to_chain: bool,
    hot_stack: Option<(usize, usize)>,
) -> bool {
    adopt_chain_layout(
        chain_count,
        orig_count,
        chain_stack,
        orig_stack,
        tie_to_chain,
    ) || (chain_count < orig_count && hot_stack.is_some_and(|(c, o)| c <= o))
}

/// Always re-selects the function's section immediately before emission so a
/// previous function's `.rodata` constant pool or PFE section cannot leak.
fn emit_functions_and_sections(
    cg: &mut dyn ArchCodegen,
    module: &IrModule,
    source_mgr: Option<&crate::common::source::SourceManager>,
    file_table: &FxHashMap<String, u32>,
    ipa_reorder: bool,
) {
    let function_sections = cg.state().function_sections;
    let max_block_id = module
        .functions
        .iter()
        .flat_map(|func| func.blocks.iter().map(|block| block.label.0))
        .max();
    cg.state().reserve_synthetic_block_ids_after(max_block_id);
    if !function_sections {
        cg.state().emit(".text");
        cg.state().current_text_section = ".text".to_string();
        cg.state().current_text_retain = false;
    }
    // Direct callees are emitted first when x86 IPA-RA is active.  This does
    // not change the order of unrelated functions, but it turns the summary
    // lookup from an emission-order lottery into a stable dependency order:
    // every acyclic local callee is available before its caller's prologue is
    // allocated. Recursive components remain fail-closed in ipa_ra.
    let order = if ipa_reorder {
        let mut by_name: FxHashMap<&str, usize> = FxHashMap::default();
        for (index, func) in module.functions.iter().enumerate() {
            if !func.is_declaration && !func.is_gnu_inline_def {
                by_name.insert(func.name.as_str(), index);
                if let Some(asm_name) = module.asm_labels.get(&func.name) {
                    by_name.insert(asm_name.as_str(), index);
                }
            }
        }
        let mut deps = vec![Vec::new(); module.functions.len()];
        for (index, func) in module.functions.iter().enumerate() {
            for inst in func.blocks.iter().flat_map(|block| &block.instructions) {
                let crate::ir::reexports::Instruction::Call { func: callee, .. } = inst else {
                    continue;
                };
                let Some(&callee_index) = by_name.get(callee.as_str()) else {
                    continue;
                };
                if callee_index != index && !deps[index].contains(&callee_index) {
                    deps[index].push(callee_index);
                }
            }
        }
        crate::backend::x86::codegen::ipa_ra::callee_first_order(&deps)
    } else {
        (0..module.functions.len()).collect()
    };
    // Dual-layout selection records are keyed by function name and CONSUMED
    // (taken) by the emission loop below, so the side channel drains as the
    // module is emitted and cannot leak into a later translation unit.
    for function_index in order {
        let func = &module.functions[function_index];
        // GNU89/gnu_inline: `extern inline __attribute__((gnu_inline))`
        // bodies exist ONLY for inlining. Match GCC: never emit a standalone
        // copy (glibc _FORTIFY_SOURCE wrappers lose va_arg_pack otherwise).
        if func.is_gnu_inline_def {
            continue;
        }
        if !func.is_declaration {
            let retain = module.retained_functions.contains(&func.name);
            let sect = function_text_section(func, function_sections, retain);
            emit_switch_to_section(cg, &sect, retain);
            // This function's own `aligned(N)`, in the three states GCC
            // distinguishes, handed to `generate_function` as its placement:
            //
            //   * None          -- no attribute; the backend's
            //                      `-falign-functions` default applies.
            //   * Some(Some(l)) -- the attribute fixes the entry at 2^l and
            //                      REPLACES that default rather than merging
            //                      with it. Measured, GCC 14 `-O2`: with
            //                      `-falign-functions=32`, `aligned(2)` still
            //                      emits `.align 2` while an unannotated
            //                      neighbour gets `.p2align 5`.
            //   * Some(None)    -- `aligned(1)`: natural alignment, which GCC
            //                      expresses by emitting NO directive, i.e. it
            //                      suppresses the default instead of falling
            //                      back to it.
            //
            // The nesting is the point: a plain `Option<u32>` cannot tell
            // "no attribute" from "an attribute that requires no padding", and
            // conflating them is exactly the bug -- the default directive
            // would come back and force 16-byte alignment on a request for 1.
            //
            // Emitting the attribute directive here (and letting the default
            // follow it) used to mean max(attribute, default), because
            // `.p2align` only ever ADVANCES the location counter: `aligned(2)`
            // came out 16-byte aligned. It also put two directives in front of
            // one label, which reads as if the second overrode the attribute.
            let attr_align = module
                .function_alignments
                .get(&func.name)
                .copied()
                .map(|a| {
                    if a > 1 && a.is_power_of_two() {
                        Some(a.trailing_zeros())
                    } else {
                        // aligned(1) => natural alignment. Any other non-power-of-
                        // two value is rejected by GCC's front end; the
                        // conservative reading of an unusable request is "no
                        // padding", not "some other alignment".
                        None
                    }
                });
            // Dual-layout emission: when the static chain pass reordered this
            // function's blocks, emit it with BOTH the chain order and the
            // pre-chain order, and keep whichever compiles smaller. The
            // register allocator's interval decisions are linearized over
            // the block order, and their response to the reorder is not
            // predictable from static structure (measured: the same
            // branch-quality reorder won -42 instructions on linux_rbtree
            // and lost +38 on strlen_bench). Measurement beats modeling;
            // cost is one extra emission for the chain-fired functions only.
            // CCC_NO_DUAL_LAYOUT=1 keeps the chain order unconditionally
            // (A/B bisection surface).
            let chain_perm = if std::env::var_os("CCC_NO_DUAL_LAYOUT").is_none() {
                crate::passes::block_layout::take_chain_candidate(&func.name)
            } else {
                // Consume the record either way so the side channel
                // drains deterministically.
                let _ = crate::passes::block_layout::take_chain_candidate(&func.name);
                None
            };
            if let Some(perm) = chain_perm {
                // Exploratory phase: emit both orders, measure each through
                // the backend's peephole (the metric must see what the
                // peephole does — zstd_count's damage only appears
                // post-peephole). Debug traces are suppressed (the flag)
                // because these emissions are not the shipped code.
                let mark = cg.state().out.buf.len();
                // Unwind-safe: if anything below panics, the guard's `Drop`
                // restores the flag, so no later function can inherit an
                // exploratory scope and silently skip its committed facts.
                let exploration = crate::backend::state::ExploratoryEmissionScope::enter();
                generate_function(cg, attr_align, func, source_mgr, file_table);
                let chain_raw = cg.state_ref().out.buf[mark..].to_string();
                cg.state().out.buf.truncate(mark);
                // Rebuild the pre-chain order: perm[j] is the ORIGINAL
                // position of the block now at position j, so
                // orig[perm[j]] = chain[j] restores it exactly.
                let mut alt = func.clone();
                // A usable record is a PERMUTATION: the right length, every
                // entry in range, and every position claimed exactly once.  The
                // last condition is not implied by the first two -- a record
                // with a repeated position (`[0, 0, 1]`) passes a range check
                // and then leaves a hole, which is why the reconstruction below
                // returns `None` instead of carrying an `expect` on it.  This
                // is the branch the comment calls defensive: it must degrade to
                // a normal emission, never panic, because a panic propagates
                // out of a live `EXPLORATORY_EMISSION` scope.
                let perm_ok =
                    perm.len() == func.blocks.len() && perm.iter().all(|&p| p < func.blocks.len());
                let rebuild = || -> Option<Vec<crate::ir::reexports::BasicBlock>> {
                    let mut orig: Vec<Option<crate::ir::reexports::BasicBlock>> =
                        (0..func.blocks.len()).map(|_| None).collect();
                    for (j, &orig_pos) in perm.iter().enumerate() {
                        // `perm_ok` guarantees the index is in range; the
                        // `Option` being already populated is the duplicate
                        // case, and it is a rejected record, not a panic.
                        let slot = orig.get_mut(orig_pos)?;
                        if slot.is_some() {
                            return None;
                        }
                        *slot = Some(func.blocks[j].clone());
                    }
                    orig.into_iter().collect()
                };
                let rebuilt = if perm_ok { rebuild() } else { None };
                if let Some(blocks) = rebuilt {
                    alt.blocks = blocks;
                    generate_function(cg, attr_align, &alt, source_mgr, file_table);
                    let orig_raw = cg.state_ref().out.buf[mark..].to_string();
                    cg.state().out.buf.truncate(mark);
                    let (chain_peep, orig_peep) = cg.peephole_pair_for_metric(chain_raw, orig_raw);
                    // Lines PLUS the static cost of the transitions the
                    // layout leaves taken (`layout_branch_cost`): counting
                    // lines alone is blind to what block placement controls.
                    // Kill switch: `CCC_NO_LAYOUT_BRANCH_COST`.
                    let branch_term: u64 =
                        if std::env::var_os("CCC_NO_LAYOUT_BRANCH_COST").is_some() {
                            0
                        } else {
                            1
                        };
                    let chain_lines =
                        crate::passes::block_layout::count_instruction_lines(&chain_peep) as u64;
                    let orig_lines =
                        crate::passes::block_layout::count_instruction_lines(&orig_peep) as u64;
                    let chain_branch =
                        branch_term * crate::passes::block_layout::layout_branch_cost(func);
                    let orig_branch =
                        branch_term * crate::passes::block_layout::layout_branch_cost(&alt);
                    let chain_count = chain_lines + chain_branch;
                    let orig_count = orig_lines + orig_branch;
                    let chain_stack =
                        crate::passes::block_layout::count_stack_operands(&chain_peep);
                    let orig_stack = crate::passes::block_layout::count_stack_operands(&orig_peep);
                    if std::env::var_os("CCC_DEBUG_CHAIN").is_some() {
                        lccc::cli::stderr_line(format_args!(
                            "[LAYOUT] chain {} ins + {} br = {} (stack {}) | orig {} ins + {} br = {} (stack {})",
                            chain_lines,
                            chain_branch,
                            chain_count,
                            chain_stack,
                            orig_lines,
                            orig_branch,
                            orig_count,
                            orig_stack
                        ));
                    }
                    drop(exploration);
                    // Emit the measured winner for real: debug traces fire
                    // exactly once per site (count-based test assertions),
                    // and the shipped text comes from a non-exploratory
                    // emission in both arms.
                    // The winner is chosen by `adopt_chain_layout`, which
                    // carries the rule, its stack-traffic veto and the measured
                    // calibration cases.
                    let tie_to_chain = std::env::var_os("CCC_LAYOUT_TIE_ORIG").is_none();
                    let hot_stack = crate::passes::block_layout::masked_layout_hot_stack_operands(
                        &chain_peep,
                        func,
                    )
                    .zip(
                        crate::passes::block_layout::masked_layout_hot_stack_operands(
                            &orig_peep, &alt,
                        ),
                    );
                    if adopt_chain_layout_with_hot_traffic(
                        chain_count,
                        orig_count,
                        chain_stack,
                        orig_stack,
                        tie_to_chain,
                        hot_stack,
                    ) {
                        generate_function(cg, attr_align, func, source_mgr, file_table);
                    } else {
                        generate_function(cg, attr_align, &alt, source_mgr, file_table);
                    }
                } else {
                    // Malformed record (block count changed after the layout
                    // pass — defensive): emit once with the live order.
                    drop(exploration);
                    generate_function(cg, attr_align, func, source_mgr, file_table);
                }
            } else {
                generate_function(cg, attr_align, func, source_mgr, file_table);
            }
        }
    }
}

/// Emit symbol aliases from __attribute__((alias("target"))).
fn emit_aliases(cg: &mut dyn ArchCodegen, module: &IrModule) {
    for (alias_name, target_name, is_weak) in &module.aliases {
        // Alias name is already asm-resolved by the lowerer. Resolving it
        // again corrupts glibc hidden_ver (`__strdup` → self-alias).
        // The TARGET may still need asm resolution.
        let target_resolved = module.asm_labels.get(target_name).unwrap_or(target_name);
        if alias_name.as_str() == target_resolved.as_str() {
            continue;
        }
        cg.state().emit("");
        if *is_weak {
            cg.state().emit_fmt(format_args!(".weak {}", alias_name));
        } else {
            cg.state().emit_fmt(format_args!(".globl {}", alias_name));
        }
        cg.state()
            .emit_fmt(format_args!(".set {},{}", alias_name, target_resolved));
    }
}

/// Emit GNU indirect function declarations (`__attribute__((ifunc("resolver")))`
/// / `[[gnu::ifunc("resolver")]]`).
fn emit_ifuncs(cg: &mut dyn ArchCodegen, module: &IrModule) {
    let ifunc_type_dir = if cg.function_type_directive().starts_with('%') {
        "%gnu_indirect_function"
    } else {
        "@gnu_indirect_function"
    };
    for (ifunc_name, resolver_name, is_local, visibility) in &module.ifuncs {
        let resolver_resolved = module
            .asm_labels
            .get(resolver_name)
            .unwrap_or(resolver_name);
        if ifunc_name.as_str() == resolver_resolved.as_str() {
            continue;
        }
        cg.state().emit("");
        if !*is_local {
            cg.state().emit_fmt(format_args!(".globl {}", ifunc_name));
            cg.state().emit_visibility(ifunc_name, visibility);
        }
        cg.state()
            .emit_fmt(format_args!(".type {}, {}", ifunc_name, ifunc_type_dir));
        cg.state()
            .emit_fmt(format_args!(".set {},{}", ifunc_name, resolver_resolved));
    }
}

fn emit_symver_directives(cg: &mut dyn ArchCodegen, module: &IrModule) {
    for (func_name, symver_str) in &module.symver_directives {
        cg.state()
            .emit_fmt(format_args!(".symver {},{}", func_name, symver_str));
    }
}

fn emit_symbol_attrs(
    cg: &mut dyn ArchCodegen,
    module: &IrModule,
    referenced_symbols: &FxHashSet<String>,
) {
    // The objects defined here. (A declaration is no definition: counted
    // as one, an `extern` nothing refers to still got its `.weak` or
    // `.hidden`, and with it an undefined symbol in the object -- see
    // `common::emit_globals`.)
    let defined_labels: FxHashSet<&str> = module
        .globals
        .iter()
        .filter(|g| !g.is_extern)
        .map(|g| g.name.as_str())
        .collect();
    for (name, is_weak, visibility) in &module.symbol_attrs {
        let resolved = module
            .asm_labels
            .get(name)
            .map(|s| s.as_str())
            .unwrap_or(name.as_str());
        if !referenced_symbols.contains(name) && !defined_labels.contains(resolved) {
            continue;
        }
        if *is_weak {
            cg.state().emit_fmt(format_args!(".weak {}", resolved));
        }
        cg.state().emit_visibility(resolved, visibility);
    }
}

fn emit_init_fini_arrays(
    cg: &mut dyn ArchCodegen,
    module: &IrModule,
    ptr_dir: super::common::PtrDirective,
) {
    let align = crate::common::types::target_ptr_size();
    if !module.constructors.is_empty() {
        cg.state().emit("");
        cg.state().emit(".section .init_array,\"aw\",@init_array");
        cg.state()
            .emit_fmt(format_args!(".align {}", ptr_dir.align_arg(align)));
        for ctor in &module.constructors {
            cg.state()
                .emit_fmt(format_args!("{} {}", ptr_dir.as_str(), ctor));
        }
    }
    if !module.destructors.is_empty() {
        cg.state().emit("");
        cg.state().emit(".section .fini_array,\"aw\",@fini_array");
        cg.state()
            .emit_fmt(format_args!(".align {}", ptr_dir.align_arg(align)));
        for dtor in &module.destructors {
            cg.state()
                .emit_fmt(format_args!("{} {}", ptr_dir.as_str(), dtor));
        }
    }
}

/// One `asm` statement of a naked function, whose body is its statements'
/// text and nothing else.
///
/// The text is a template like any other (`common::asm_template`), and it
/// used to be written out raw: the `%%rax` of an extended statement reached
/// the assembler with both percent signs, and `jmp %P0` with an `"i"`
/// operand as it stands.  GCC documents basic statements as the only ones
/// to rely on in a naked function, and prints the others all the same
/// (16.2: `movq %rax, %rbx`, `movq $42, %rbx`, `jmp target`).
///
/// A statement whose operands are all constants needs no register and no
/// frame to print them, and goes the way of every statement.  Any other
/// operand would have to be loaded by code a naked function does not have;
/// its statement is printed with the reference left in, which the assembler
/// reports.
fn emit_naked_asm(cg: &mut dyn ArchCodegen, inst: &Instruction) {
    use crate::backend::inline_asm::{
        expand_dialect_alternatives, expand_unique_labels, has_unique_label_marker,
    };
    use crate::common::asm_constraints::constraint_is_immediate_only;
    let Instruction::InlineAsm {
        template,
        outputs,
        inputs,
        clobbers,
        operand_types,
        goto_labels,
        input_symbols,
        seg_overrides,
    } = inst
    else {
        return;
    };
    let constants_only = outputs.is_empty()
        && goto_labels.is_empty()
        && !inputs.is_empty()
        && inputs
            .iter()
            .all(|(constraint, ..)| constraint_is_immediate_only(constraint));
    if constants_only {
        cg.emit_inline_asm_with_segs(
            template,
            outputs,
            inputs,
            clobbers,
            operand_types,
            goto_labels,
            input_symbols,
            seg_overrides,
        );
        return;
    }
    let text = expand_dialect_alternatives(template);
    let text = if has_unique_label_marker(&text) {
        let id = cg.state().next_label_id();
        std::borrow::Cow::Owned(expand_unique_labels(&text, id))
    } else {
        text
    };
    if text.contains("%%") {
        cg.emit_raw_inline_asm(&text.replace("%%", "%"));
    } else {
        cg.emit_raw_inline_asm(&text);
    }
}

/// Frame-pointer names that inline asm may capture. Bare `"fp"` is *not*
/// listed: it matches `fpsr` / `__fp16` and wrongly forces a frame pointer.
fn template_mentions_frame_pointer(template: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "%rbp", "{rbp}", "%%rbp", "%ebp", "{ebp}", "%%ebp", "x29", "{x29}", "%x29", "%fp", "{fp}",
        "%%fp",
    ];
    NEEDLES.iter().any(|n| template.contains(n))
}

fn clobber_is_frame_pointer(c: &str) -> bool {
    let l = c.trim().trim_start_matches('%').to_ascii_lowercase();
    matches!(l.as_str(), "rbp" | "ebp" | "x29" | "fp")
}

/// `__memcpy_chk(dest, src, n, destlen)` may only be inlined when the
/// fortify destlen covers `n` (or is `(size_t)-1` / SIZE_MAX).
pub(crate) fn destlen_covers_n(destlen: &IrConst, n: i64) -> bool {
    match destlen.to_i64() {
        Some(-1) => true,
        Some(d) if d >= n => true,
        _ => false,
    }
}

/// Largest constant size for which a `memcpy`-family call is expanded
/// inline instead of becoming a PLT call.
///
/// The bound is the emitter's, not a policy knob: `emit_memcpy_impl_impl`
/// has a straight-line lowering for every size up to 64 bytes (one 16-byte
/// vector chunk per 16 bytes, with a single `vmovdqu %ymm` pair for a full
/// 64-byte copy), which is where the straight-line shape stops beating a
/// call.  It used to be 32 — an artefact of the first implementation — so
/// every 33..64-byte `memcpy` paid a libc call plus its callee-saved
/// register spill while GCC and Clang inlined it (`ZSTD_copy`-style struct
/// moves, 48-byte `Particle` copies, `stpncpy` tails).
const INLINE_COPY_MAX: i64 = 64;

/// Largest constant size for which `memmove` is expanded inline.
///
/// Smaller than `INLINE_COPY_MAX` because the memmove expansion must be
/// overlap-safe *without* a direction-flag dance: it loads every chunk into
/// a scratch register first and only then stores, which caps the size at
/// the scratch the expansion is allowed to touch (%rax/%rcx/%xmm0/%xmm1 —
/// the same set the memcpy expansion and the allocator's inline-libc model
/// already assume).  Two 16-byte chunks cover 17..32 bytes; above that a
/// libc call is both smaller and faster than rep movsb.
const INLINE_MEMMOVE_MAX: i64 = 32;

/// `Some(n)` if this call is a fixed-size memcpy/memmove we may expand
/// inline.
///
/// Expansion replaces the call with the library function's semantics, so
/// it requires `CallInfo::assume_library`: the call is spelled
/// `__builtin_memcpy`, was created by the compiler, or the builtin policy
/// (`-fno-builtin`, `-ffreestanding`, a TU definition or redirect of
/// `memcpy`) permits treating the plain name as the library function.
///
/// Every consumer of this predicate (the emitters, the allocator's
/// parameter-home model, the frame-alignment scan and the MachInst
/// typed-call gate) treats "Some" as "this call is replaced by straight-line
/// code that touches only %rdi/%rsi/%rcx/%rax/%xmm0/%xmm1", so the two
/// families must stay inside that contract.
pub(crate) fn inline_memcpy_len(func: &str, info: &CallInfo) -> Option<usize> {
    let (args, is_variadic) = (&info.args, info.is_variadic);
    if !info.assume_library || is_variadic || args.len() < 3 {
        return None;
    }
    let bound = if is_memmove_libcall(func) {
        INLINE_MEMMOVE_MAX
    } else {
        INLINE_COPY_MAX
    };
    let n = match args.get(2) {
        Some(Operand::Const(c)) => c.to_i64().filter(|s| (0..=bound).contains(s))?,
        _ => return None,
    };
    match func {
        "memcpy" | "memmove" => Some(n as usize),
        "__memcpy_chk" | "__memmove_chk" => {
            if args.len() < 4 {
                return None;
            }
            match args.get(3) {
                Some(Operand::Const(d)) if destlen_covers_n(d, n) => Some(n as usize),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Whether the fixed-size expansion of this call must be overlap-safe
/// (`memmove`/`__memmove_chk`) rather than a plain `memcpy` lowering.
pub(crate) fn is_memmove_libcall(func: &str) -> bool {
    matches!(func, "memmove" | "__memmove_chk")
}

/// `Some(n)` if this call is a fixed-size `memset` / `__memset_chk` whose
/// byte count is a compile-time constant.  Whether it is *profitable* to
/// expand inline is the backend's call (`ArchCodegen::inline_memset_len`
/// consults the CPU tuning row); this helper only answers the shape
/// question so the x86 emitter and the MachInst typed-call gate agree on
/// exactly the same set of calls.  `__memset_chk` is admitted only when the
/// fortify `destlen` covers `n` (same rule as `inline_memcpy_len`), and
/// only for an `assume_library` call (also the same rule).
pub(crate) fn inline_memset_const_len(func: &str, info: &CallInfo) -> Option<usize> {
    let (args, is_variadic) = (&info.args, info.is_variadic);
    if !info.assume_library || is_variadic || args.len() < 3 {
        return None;
    }
    let n = match args.get(2) {
        Some(Operand::Const(c)) => c.to_i64().filter(|s| *s >= 0)?,
        _ => return None,
    };
    match func {
        "memset" => Some(n as usize),
        "__memset_chk" => {
            if args.len() < 4 {
                return None;
            }
            match args.get(3) {
                Some(Operand::Const(d)) if destlen_covers_n(d, n) => Some(n as usize),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Whether the result value of an inline-expanded libc call has any use.
/// `value_use_counts` is populated per function before instruction
/// selection; an absent entry means the value was never referenced.  A
/// conservative `true` is returned when the table is empty (e.g. a backend
/// that does not compute it) so the copy is never dropped by accident.
fn call_result_is_used(cg: &dyn ArchCodegen, v: &Value) -> bool {
    let counts = &cg.state_ref().value_use_counts;
    if counts.is_empty() {
        return true;
    }
    counts.get(v.0 as usize).copied().unwrap_or(0) != 0
}

/// x86-64 policy for `inline_memset_const_len`: the fixed-size fill is
/// expanded inline unless the active tuning row classifies it as `LibCall`
/// (above ¼ of the shared L3 on ERMS rows, 8 KiB otherwise — glibc's
/// non-temporal path wins there).  The libcall bound does not depend on the
/// vector width, so the 16-byte width is a faithful stand-in for the
/// `-march`-dependent width the emitter uses.  This one function is
/// consulted by the x86 emitter *and* by the register allocator's
/// parameter-home policy (`regalloc::x86_param_caller_homes_safe`), so the
/// two can never disagree about whether a call instruction is a real call.
pub(crate) fn x86_inline_memset_len(func: &str, info: &CallInfo) -> Option<usize> {
    use crate::backend::x86::cpu_model::{CopyStrategy, active};
    let n = inline_memset_const_len(func, info)?;
    match active().memset_strategy(n, 16) {
        CopyStrategy::LibCall => None,
        _ => Some(n),
    }
}

/// The entry alignment of the function currently being emitted: its own
/// `aligned(N)` when it has one, otherwise the backend's `-falign-functions`
/// default (2^log2, or None for "emit no directive").
///
/// Kept as one function so the attribute cannot be honoured on one path and
/// forgotten on another: every placement site in `generate_function` -- plain,
/// `-fpatchable-function-entry` with and without a leading pad, and the
/// non-function-section path -- goes through here.
fn fn_entry_align_log2(cg: &dyn ArchCodegen, attr: Option<Option<u32>>) -> Option<u32> {
    let preferred = match attr {
        Some(fixed) => fixed,
        None => cg.function_alignment_log2(),
    };
    let minimum = cg.state_ref().min_function_alignment;
    // GCC 16 rounds this option DOWN to a power of two (17 means 16),
    // unlike the optimization hint's alignment grammar. An explicit aligned(1)
    // suppresses the hint, but cannot suppress this unconditional floor.
    if minimum > 1 {
        preferred.max(Some(minimum.ilog2()))
    } else {
        preferred
    }
}

/// Emit one function under its own ISA: `target("...")` features apply
/// for exactly this function (register allocation included, since isel's
/// BMI2 shift policy shapes the `%cl` constraint) and the TU's ISA is
/// restored on every exit path of the body.
fn generate_function(
    cg: &mut dyn ArchCodegen,
    attr_align: Option<Option<u32>>,
    func: &IrFunction,
    source_mgr: Option<&SourceManager>,
    file_table: &FxHashMap<String, u32>,
) {
    let physical = cg.legalize_function_abi(func);
    let func = physical.as_ref();
    cg.set_function_target_features(&func.target_features);
    let mark = cg.state_ref().out.buf.len();
    generate_function_body(cg, attr_align, func, source_mgr, file_table);
    cg.set_function_target_features(&[]);
    // Exploratory (dual-layout measurement) emissions are truncated away;
    // only the shipped emission may define a summary or a keep record.
    if !crate::backend::state::EXPLORATORY_EMISSION.with(std::cell::Cell::get) {
        cg.note_function_emitted(func, mark);
        if let Some(homes) = &cg.state_ref().debug_homes {
            let state = cg.state_ref();
            let mut homes = homes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for index in 0..func.params.len() {
                // Physical ABI slots are not source parameters: a hidden sret
                // pointer or a decomposed vector piece must not steal the next
                // parameter's name.  Synthesized functions with no map fail closed.
                let Some(Some(original)) = func.debug_param_indices.get(index) else {
                    continue;
                };
                if state.param_pre_stored.contains(&index) {
                    continue;
                }
                let Some(Some((slot, _, alloca_id))) = state.param_alloca_slots.get(index) else {
                    continue;
                };
                // Over-aligned allocas store an adjusted address, not the raw
                // slot base; leave those to a later CFA-relative description.
                if state.alloca_over_align(*alloca_id).is_some() {
                    continue;
                }
                let Some((base_register, offset)) = cg.debug_frame_home(*slot) else {
                    continue;
                };
                homes.parameters.insert(
                    (func.name.clone(), *original),
                    crate::backend::DebugHome {
                        base_register,
                        offset,
                    },
                );
            }
            for local in &func.debug_locals {
                // Only a fixed Alloca denotes object storage here.  A DynAlloca
                // or a promoted value may also have a value_locations entry, but
                // that slot holds a pointer/SSA value, not the source object.
                if !state.is_alloca(local.alloca.0) {
                    continue;
                }
                let Some(&slot) = state.value_locations.get(&local.alloca.0) else {
                    continue;
                };
                if state.alloca_over_align(local.alloca.0).is_some() {
                    continue;
                }
                let Some((base_register, offset)) = cg.debug_frame_home(slot) else {
                    continue;
                };
                homes.locals.insert(
                    (func.name.clone(), local.alloca.0),
                    crate::backend::DebugHome {
                        base_register,
                        offset,
                    },
                );
            }
        }
        if let Some(report) = &cg.state_ref().frame_report {
            report
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    func.name.clone(),
                    (func.body_span, cg.state_ref().frame_size.max(0) as u64),
                );
        }
    }
}

fn generate_function_body(
    cg: &mut dyn ArchCodegen,
    attr_align: Option<Option<u32>>,
    func: &IrFunction,
    source_mgr: Option<&SourceManager>,
    file_table: &FxHashMap<String, u32>,
) {
    // Derive the section from the function, not from `current_text_section`.
    // `reset_for_function` may clear that field to `""`, and restoring it
    // would emit `.section ,"ax",@progbits`.
    let function_sections = cg.state_ref().function_sections;
    let func_retain = cg.state_ref().current_text_retain;
    let func_sect = function_text_section(func, function_sections, func_retain);

    cg.state().reset_for_function();
    if cg.supports_asm_cc_branch_fusion() {
        let (branch_values, output_ptrs, _) = collect_asm_goto_cc_branch_values(func);
        cg.state().asm_cc_branch_values = branch_values;
        cg.state().asm_cc_branch_output_ptrs = output_ptrs;
    }

    let dump_ir = cg.state_ref().ra_config.dump_ir;
    let dump_ir_func = cg.state_ref().ra_config.dump_ir_func.clone();
    if dump_ir
        && dump_ir_func
            .as_deref()
            .map(|filter| func.name.contains(filter))
            .unwrap_or(true)
    {
        use std::fmt::Write as _;
        let mut out = String::new();
        let _ = writeln!(out, "\n//=== IR dump: {} ===", func.name);
        for (bi, block) in func.blocks.iter().enumerate() {
            let _ = writeln!(out, "block {} ({}):", bi, block.label);
            for inst in &block.instructions {
                let _ = writeln!(out, "  {:?}", inst);
            }
            let _ = writeln!(out, "  term: {:?}", block.terminator);
        }
        lccc::cli::stderr_line(format_args!("{}", out));
    }

    let type_dir = cg.function_type_directive();

    cg.state()
        .emit_linkage(&func.name, func.is_static, func.is_weak);
    cg.state().emit_visibility(&func.name, &func.visibility);

    // -fpatchable-function-entry=N,M. Skip for inline functions: emitting
    // __patchable_function_entries for every static inline from a header
    // overwhelms the kernel's ftrace initialization (~1400 vs ~5).
    let emit_patchable = !func.is_inline;
    if emit_patchable {
        if let Some((total, before)) = cg.state().patchable_function_entry {
            if total > 0 {
                let pfe_id = cg.state().next_label_id();
                let pfe_label = format!(".LPFE{}", pfe_id);

                cg.state().emit_fmt(format_args!(
                    ".section __patchable_function_entries,\"awo\",@progbits,{}",
                    pfe_label
                ));
                // We just left the text section via a RAW `.section` directive,
                // which does not update `current_text_section`. Without
                // invalidating it, `emit_switch_to_section` below would see the
                // stale text-section name, skip the switch back, and leave this
                // function's body inside the writable, non-executable
                // __patchable_function_entries section (reproduced on main:
                // `-fpatchable-function-entry=2,0` buried whole bodies there).
                cg.state().invalidate_text_section();
                let pfe_align = crate::common::types::target_ptr_size();
                let pfe_dir = cg.ptr_directive();
                cg.state().emit_fmt(format_args!(".align {}", pfe_align));
                cg.state()
                    .emit_fmt(format_args!("{} {}", pfe_dir.as_str(), pfe_label));

                // Restore THIS function's section (custom / .text.foo / .text),
                // not a hard-coded `.text` that would break -ffunction-sections
                // and leave the body in the PFE section.
                emit_switch_to_section(cg, &func_sect, func_retain);

                if let Some(log2) = fn_entry_align_log2(cg, attr_align) {
                    cg.state().emit_fmt(format_args!(".p2align {}", log2));
                }

                cg.state().emit_fmt(format_args!("{}:", pfe_label));
                for _ in 0..before {
                    cg.state().emit("nop");
                }
            } else if let Some(log2) = fn_entry_align_log2(cg, attr_align) {
                cg.state().emit_fmt(format_args!(".p2align {}", log2));
            }
        } else if let Some(log2) = fn_entry_align_log2(cg, attr_align) {
            cg.state().emit_fmt(format_args!(".p2align {}", log2));
        }
    } else if let Some(log2) = fn_entry_align_log2(cg, attr_align) {
        cg.state().emit_fmt(format_args!(".p2align {}", log2));
    }

    cg.state()
        .emit_fmt(format_args!(".type {}, {}", func.name, type_dir));
    cg.state().emit_fmt(format_args!("{}:", func.name));
    // `-g`: record the function's two entry rows.  `insert_fn_entry_locs`
    // places them after the label once the peephole and CFI synthesis are done
    // (see `CodegenState::fn_entry_locs`).  Without the body row the prologue
    // bytes had no line and a debugger's prologue skip had no row to skip
    // *from*: `break func` and frames stopped in the prologue had no
    // file:line.  The declarator row is what `DW_AT_decl_line` and
    // `DW_AT_decl_column` are defined to name -- gcc 12.2 reports `main` at
    // `16:5` for a body that opens on line 17 -- and the `.loc` channel is the
    // only one the assembler accepts, so it travels as a non-statement row.
    if cg.state_ref().debug_info
        && !file_table.is_empty()
        && let Some(sm) = source_mgr
        && let Some(body) = entry_loc(&func.body_span, sm, file_table)
    {
        let decl = entry_loc(&func.decl_span, sm, file_table);
        cg.state().fn_entry_locs.insert(
            func.name.clone(),
            crate::backend::state::FnEntryRows { decl, body },
        );
    }
    // Function delimiters. A backend with `fn_boundary_markers` (x86-64,
    // i686) gets bare markers: after its peephole they are either expanded
    // into full CFI derived from the final code (cfi_synth) or stripped
    // when unwind tables are off.
    let markers = cg.state().fn_boundary_markers;
    let emit_cfi = cg.state().emit_cfi || markers;
    if emit_cfi {
        cg.state().emit(".cfi_startproc");
        if markers {
            cg.state().fn_boundary_marked.insert(func.name.clone());
        }
    }
    if emit_patchable {
        if let Some((total, before)) = cg.state().patchable_function_entry {
            let after = total.saturating_sub(before);
            for _ in 0..after {
                cg.state().emit("nop");
            }
        }
    }

    // Function-entry mcount instrumentation (-pg / -mfentry / -mrecord-mcount /
    // -mnop-mcount). The site is the very first program point of the function
    // (after any patchable_function_entry 'after' NOPs, before any prologue
    // save), matching measured GCC 14.2 output. objtool --mcount reads the
    // __mcount_loc entries at link time and patches the site as DYNAMIC_FTRACE
    // needs. Skipped for: inline functions (no standalone body is emitted for
    // purely-inlined code), naked functions (no prologue to instrument; the
    // body is pure asm), and __attribute__((no_instrument_function)) — the
    // kernel marks early-boot / NMI / .noinstr.text functions that way because
    // the tracer infrastructure isn't mapped yet and calling it would
    // triple-fault. Classic (non-fentry) mcount is deferred to the backend
    // prologue: its ABI requires the frame to be established first.
    if !func.is_inline && !func.is_naked && !func.no_instrument {
        if let Some(mc) = cg.state().mcount {
            let classic = !mc.nop && !mc.use_fentry;
            if classic && !cg.supports_classic_mcount() {
                if !cg.state().mcount_unsupported_warned {
                    cg.state().mcount_unsupported_warned = true;
                    lccc::cli::stderr_line(format_args!(
                        "ccc: warning: classic -pg (call mcount) is not yet implemented \
                         for this target; use -mfentry/-mnop-mcount or disable ftrace"
                    ));
                }
            } else if cg.supports_mcount() {
                let mcount_label = if mc.record {
                    Some(format!(".LMC{}", cg.state().next_label_id()))
                } else {
                    None
                };
                // __mcount_loc entry: a pointer to the call site (mirrors
                // __patchable_function_entries' layout). Only emitted with
                // -mrecord-mcount (CONFIG_FTRACE_MCOUNT_USE_CC=y); without it,
                // objtool finds the call by scanning.
                if mc.record {
                    let lbl = mcount_label.as_deref().unwrap();
                    cg.state().emit_fmt(format_args!(
                        ".section {},\"a\",@progbits,{}",
                        mc.record_section_name(),
                        lbl
                    ));
                    // Raw non-text `.section` emission: invalidate so the
                    // switch back below cannot be skipped (same class of bug
                    // as the PFE section leak — skipping it would leave the
                    // mcount site AND the entire function body in the
                    // non-executable __mcount_loc section).
                    cg.state().invalidate_text_section();
                    let ptr_align = crate::common::types::target_ptr_size();
                    let ptr_dir = cg.ptr_directive();
                    cg.state().emit_fmt(format_args!(".align {}", ptr_align));
                    cg.state()
                        .emit_fmt(format_args!("{} {}", ptr_dir.as_str(), lbl));
                    emit_switch_to_section(cg, &func_sect, func_retain);
                }
                if mc.nop {
                    // 5-byte NOP, the exact encoding the kernel mandates
                    // (arch/x86/include/asm/nops.h GENERIC_NOP5 =
                    // 0f 1f 44 00 00). The runtime patcher overwrites these
                    // five bytes with a 5-byte `call ftrace_caller`. `.byte`
                    // is used instead of `nopl 0(%rax,%rax,1)` because the
                    // assembler peephole may shorten a zero-displacement SIB
                    // form to 4 bytes, leaving the patcher one byte short and
                    // corrupting the next instruction.
                    if let Some(lbl) = &mcount_label {
                        cg.state().emit_fmt(format_args!("{}:", lbl));
                    }
                    cg.state().emit(".byte 0x0f, 0x1f, 0x44, 0x00, 0x00");
                } else if mc.use_fentry {
                    if let Some(lbl) = &mcount_label {
                        cg.state().emit_fmt(format_args!("{}:", lbl));
                    }
                    cg.state()
                        .emit_fmt(format_args!("call {}", mc.fentry_symbol()));
                } else {
                    // Classic `call mcount`: deferred until AFTER the frame is
                    // set up (push %rbp; mov %rsp,%rbp) — the mcount ABI reads
                    // the parent PC through the frame; GCC measures to the
                    // same shape and rejects -pg with -fomit-frame-pointer.
                    // The label is emitted at the site only when recording.
                    cg.state().pending_classic_mcount_label = mcount_label
                        .or_else(|| Some(format!(".LMC{}", cg.state().next_label_id())));
                }
            } else if !cg.state().mcount_unsupported_warned {
                cg.state().mcount_unsupported_warned = true;
                lccc::cli::stderr_line(format_args!(
                    "ccc: warning: -pg function-entry instrumentation is not yet \
                     implemented for this target; no mcount/__fentry__ sites are emitted"
                ));
            }
        }
    }

    if func.is_naked {
        for block in &func.blocks {
            for inst in &block.instructions {
                emit_naked_asm(cg, inst);
            }
        }
        if emit_cfi {
            cg.state().emit(".cfi_endproc");
        }
        cg.state()
            .emit_fmt(format_args!(".size {}, .-{}", func.name, func.name));
        cg.state().emit("");
        return;
    }

    let has_dyn_alloca = func.blocks.iter().any(|block| {
        block.instructions.iter().any(|inst| {
            matches!(
                inst,
                Instruction::DynAlloca { .. } | Instruction::StackRestore { .. }
            )
        })
    });
    cg.state().has_dyn_alloca = has_dyn_alloca;
    // An FP-register aggregate result keeps the sret shape in the IR, but
    // its hidden pointer arrives in no register (x8/a0 stay free): the
    // backend homes it as a private buffer (`hidden_fp_agg_return`).
    cg.state().uses_sret = func.uses_sret
        && crate::backend::call_abi::hidden_fp_agg_return(
            func.uses_sret,
            func.params.first().and_then(|p| p.fp_agg_class),
        )
        .is_none();

    // An x86-64 statement that takes %rbp for itself (a clobber, a register
    // variable) asks for the opposite of one that reads it: the function
    // must not address its frame through a register the statement destroys.
    // It used to get a frame pointer like the readers, and every slot access
    // behind the statement went through the destroyed register. Now %rbp is
    // an ordinary callee-saved register of such a function, as in GCC --
    // and where the function cannot do without its frame pointer the
    // statement is refused in GCC's words, below. (i686 decides the same in
    // its own prologue; the other targets keep their rule.)
    let asm_takes_frame_pointer = crate::common::types::target_elf_machine() == 62 // EM_X86_64
        && func.blocks.iter().any(|block| {
            block.instructions.iter().any(|inst| {
                matches!(inst, Instruction::InlineAsm { outputs, inputs, clobbers, .. }
                    if crate::backend::inline_asm::x86_asm_takes_frame_pointer(
                        outputs, inputs, clobbers,
                    ))
            })
        });
    let has_inline_asm_fp = !asm_takes_frame_pointer
        && func.blocks.iter().any(|block| {
            block.instructions.iter().any(|inst| {
                if let Instruction::InlineAsm {
                    template, clobbers, ..
                } = inst
                {
                    template_mentions_frame_pointer(template)
                        || clobbers.iter().any(|c| clobber_is_frame_pointer(c))
                } else {
                    false
                }
            })
        });
    let has_frame_address = func.blocks.iter().any(|block| {
        block.instructions.iter().any(|inst| {
            matches!(
                inst,
                Instruction::Intrinsic {
                    op: crate::ir::intrinsics::IntrinsicOp::FrameAddress
                        | crate::ir::intrinsics::IntrinsicOp::BuiltinSetjmp,
                    ..
                }
            )
        })
    });
    let has_vector_intrinsics = func.blocks.iter().any(|block| {
        block.instructions.iter().any(|inst| {
            matches!(inst, Instruction::Intrinsic { op, .. }
            if matches!(op,
                crate::ir::intrinsics::IntrinsicOp::FmaF64x4
                | crate::ir::intrinsics::IntrinsicOp::FmaF64x4Hoisted
                | crate::ir::intrinsics::IntrinsicOp::FmaF64x4SIB
                | crate::ir::intrinsics::IntrinsicOp::FmaF64x4HoistedSIB | crate::ir::intrinsics::IntrinsicOp::MulAddF64x4HoistedSIB
                | crate::ir::intrinsics::IntrinsicOp::FmaF64x2
                | crate::ir::intrinsics::IntrinsicOp::FmaF64x2Hoisted
                | crate::ir::intrinsics::IntrinsicOp::MulAddF64x2Hoisted
                // The `VecZero*` family was listed here too; its emitters
                // write a register home or go through the mode-aware slot
                // addressing (`emit_instr_rbp_reg` resolves %rsp-relative
                // under FPO), so a zero seed alone never needs %rbp. Keeping
                // it pinned a frame pointer (push/mov/pop and a 32-byte
                // realigned frame) onto every `v32f s = {}` accumulator
                // loop whose body otherwise needed no stack at all.
                | crate::ir::intrinsics::IntrinsicOp::LoadF64x4
                | crate::ir::intrinsics::IntrinsicOp::LoadF64x2
            ))
        })
    });
    // Frame-pointer omission is only legal when the function body can be
    // addressed purely %rsp-relative: no dynamic alloca (the frame size is no
    // longer a compile-time constant), no inline asm that reads %rbp-relative
    // operands, and no vector intrinsics that rely on the frame pointer. The
    // user's `-fomit-frame-pointer`/`-fno-omit-frame-pointer` request is the
    // gate; previously the CLI flag was dropped entirely (so
    // `-fno-omit-frame-pointer` silently did nothing) and variadic functions
    // were unconditionally pinned to a frame pointer.
    // Calls passing an argument whose natural alignment exceeds 16 bytes
    // need the caller-side dynamic %rsp realignment (SysV AMD64, GCC ≥ 4.6
    // ABI — see emit_call_stack_args_impl). The runtime realignment delta
    // forbids %rsp-relative slot addressing for the rest of the function,
    // so such functions keep a frame pointer. The backend answers per call
    // site (`call_arg_realignment_pins_frame`): only a MEMORY-class stack
    // argument realigns %rsp — a register-passed over-aligned vector
    // (`__m256`/`__m512` in %ymm/%zmm) never touches the outgoing stack
    // area, so `v8 f(v8 a){ return ext8(a); }` keeps its %rsp-only frame.
    let has_overaligned_call_args = func.blocks.iter().any(|block| {
        block.instructions.iter().any(|inst| match inst {
            Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } => {
                cg.call_arg_realignment_pins_frame(info)
            }
            _ => false,
        })
    });
    let large_clash_frame = cg.state().stack_clash_protection
        && func
            .blocks
            .iter()
            .flat_map(|b| &b.instructions)
            .filter_map(|inst| match inst {
                Instruction::Alloca { size, .. } => Some(*size),
                _ => None,
            })
            .fold(0usize, |acc, s| acc.saturating_add(s))
            > 12_288;
    cg.state().omit_frame_pointer = func.calling_convention == crate::common::types::CallingConvention::Default
        && cg.state().fpo_requested
        && !has_dyn_alloca
        && !large_clash_frame
        && !has_inline_asm_fp
        && !has_frame_address
        && !has_vector_intrinsics
        && !has_overaligned_call_args
        // Classic `call mcount` (non-fentry -pg) reads the parent PC through
        // the frame; GCC rejects `-pg` together with `-fomit-frame-pointer`.
        // Keep a frame pointer so the deferred prologue site is well-defined.
        && cg.state().pending_classic_mcount_label.is_none();

    cg.state().current_func_name = func.name.clone();
    let omitted_tls_roots = compute_omitted_tls_roots(&*cg, func);
    cg.state().omitted_tls_roots = omitted_tls_roots;
    let raw_space = cg.calculate_stack_space(func);
    let frame_size = cg.aligned_frame_size(raw_space);
    cg.state().frame_size = frame_size;
    // A frame past the imm32 window is only addressable through a frame
    // pointer: with `%rbp` established, `%rsp` sits exactly `frame_size` below
    // it and serves as a second anchor for the bottom of the frame (and the
    // accesses no anchor reaches materialise their address). Without a frame
    // pointer `%rsp` is the only base, so every slot must be within 2 GiB of
    // it, which a frame of this size violates by construction. Keeping the
    // frame pointer costs one register in a function that cannot be written
    // by accident and makes one addressing mode -- the validated one -- total.
    if frame_size > i32::MAX as i64 {
        cg.state().omit_frame_pointer = false;
    }
    if asm_takes_frame_pointer && !cg.state_ref().omit_frame_pointer {
        // GCC reports it at the end of the function, where it finds out.
        let at = func.body_span.closing_delimiter().unwrap_or(func.body_span);
        cg.state_ref()
            .report_error(at, "bp cannot be used in 'asm' here");
    }
    cg.emit_prologue(func, frame_size);
    // Use counts must be visible to `emit_store_params`: the x86 prologue
    // materialises late ABI parameter reads through `store_rax_to`, which
    // consults them to skip dead destinations.
    let value_use_counts = count_value_uses(func);
    cg.state().value_use_counts = value_use_counts.clone();
    if cg.state_ref().switch_bounds_enabled {
        cg.state().switch_unsigned_bounds = crate::passes::integer_bounds::switch_bounds(func);
    }
    cg.emit_store_params(func);
    // `-g`: the prologue ends here (frame setup plus the parameter stores the
    // ABI entry needs); the next source row is where a prologue skip stops.
    if debug_rows_enabled(cg, source_mgr, file_table) {
        cg.state().pending_prologue_end = true;
    }

    let entry_label = func.blocks.first().map(|b| b.label);

    // Loop-carried accumulator destinations for the float-fusion gate
    // (levkropp e3b21b8f, audited; extended to every float family). Fusing
    // `acc ±= a*b` puts the multiply on the accumulator's serial dependency
    // chain (FMA latency > add latency; fmsub measured a 13% nbody
    // regression). Recognized accumulators: memory-
    // promoted loop F64 phis, surviving Phi dests, multi-Copy dests (the
    // phi-web shape after phi elimination), and — transitively — values
    // COPIED INTO any accumulator (the backedge source sits on the same
    // serial chain). The reverse closure is a fixpoint over Copy edges;
    // it terminates because each round strictly grows a set bounded by
    // the number of distinct value ids in the function.
    let accumulator_dests = collect_accumulator_dests(func);

    let stab = analyze_base_stability(func);
    let gep_fold_map = build_gep_fold_map(func, &value_use_counts, &stab);
    let indexed_gep_map = if cg.supports_indexed_addr() {
        build_indexed_gep_map(
            func,
            &value_use_counts,
            &stab,
            cg.supports_seg_indexed_fold(),
        )
    } else {
        FxHashMap::default()
    };
    // Values that are link-time integer CONSTANTS (Copy/Cast of Const, and
    // GEP of such a constant plus a constant offset). Segment-override
    // loads/stores through them use the direct `movq %fs:OFF` form —
    // glibc's THREAD_SELF/GETMEM/SETMEM all funnel through this shape, and
    // the register-indirect fallback costs 3 instructions per access.
    //
    // Only single-definition values are recorded. The IR is not SSA for every
    // value: a multi-def destination (a copy-propagated temporary reassigned
    // on another path) has no one constant. Recording its first definition
    // made a `__seg_gs` copy above 512 bytes read the wrong %gs offset.
    let const_addr_vals: FxHashMap<u32, i64> = {
        // SSA-soundness guard (miscompile: per-CPU pointer walk at -O2).  A
        // value defined MORE THAN ONCE in the function is not a link-time
        // constant, even when one of its definitions copies a constant.  The
        // phi-eliminated loop-carried pointer is exactly that shape: the
        // preheader definition is `Copy(Const 0)` — a segment-relative walk
        // that starts at offset 0, a NULL-terminated-ish chain, any
        // accumulation reset — while the latch definition copies the value
        // loaded from the previous node (`off = p->next`, the `Load` result).
        // The scan below runs in BLOCK ORDER and only ever grows the map, so
        // whichever arm it visits first wins for the whole function: with the
        // preheader first, the pointer was pinned to 0, `generate_load` took
        // the direct-address arm (`emit_seg_load_const_addr`), and every field
        // access became `movq %gs:8` / `%gs:16` — the base register dropped
        // because the address was "constant".  The loop then never reached
        // its terminator (reduced: `unsigned long walk(unsigned long off)` over
        // `struct node __seg_gs *p = (struct node __seg_gs *)off;` with the
        // caller passing a literal 0 hangs at -O2, correct at -O0/-O1 and in
        // gcc; `tests/benchmark/programs/percpu_ptr_walk.c`).  Counting
        // definitions first makes the map a genuine per-value constant set.
        let mut def_counts: FxHashMap<u32, u32> = FxHashMap::default();
        for block in &func.blocks {
            for inst in &block.instructions {
                if let Some(d) = inst.dest() {
                    *def_counts.entry(d.0).or_insert(0) += 1;
                }
            }
        }
        let single_def =
            |v: &Value, def_counts: &FxHashMap<u32, u32>| def_counts.get(&v.0).copied() == Some(1);
        let mut m: FxHashMap<u32, i64> = FxHashMap::default();
        let as_const = |op: &Operand, m: &FxHashMap<u32, i64>| -> Option<i64> {
            match op {
                Operand::Const(c) => ir_const_as_i64(c),
                Operand::Value(v) => m.get(&v.0).copied(),
            }
        };
        for block in &func.blocks {
            for inst in &block.instructions {
                match inst {
                    Instruction::Copy { dest, src } => {
                        if single_def(dest, &def_counts) {
                            if let Some(v) = as_const(src, &m) {
                                m.insert(dest.0, v);
                            }
                        }
                    }
                    Instruction::Cast { dest, src, .. } => {
                        if single_def(dest, &def_counts) {
                            if let Some(v) = as_const(src, &m) {
                                m.insert(dest.0, v);
                            }
                        }
                    }
                    Instruction::GetElementPtr {
                        dest, base, offset, ..
                    } => {
                        if single_def(dest, &def_counts) {
                            if let (Some(b), Some(o)) =
                                (m.get(&base.0).copied(), as_const(offset, &m))
                            {
                                m.insert(dest.0, b.wrapping_add(o));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        m
    };

    let tls_global_addrs: FxHashSet<u32> = func
        .blocks
        .iter()
        .flat_map(|block| &block.instructions)
        .filter_map(|inst| match inst {
            Instruction::GlobalAddr { dest, name } if cg.state_ref().tls_symbols.contains(name) => {
                Some(dest.0)
            }
            _ => None,
        })
        .collect();
    let mut global_addr_map = build_global_addr_map(
        func,
        &cg.state_ref().tls_symbols,
        Some(&cg.state_ref().absolute_symbols),
    );
    // GOT-required identities must not enter the dead-lea set.
    if cg.supports_global_addr_fold() {
        filter_rip_legal_symbols(cg, &mut global_addr_map);
    } else {
        // Even without RIP-rel folding, a GOT-required name+off must not be
        // treated as a direct symbol operand by emit_seg_load_symbol.
        filter_rip_legal_symbols(cg, &mut global_addr_map);
    }

    let global_addr_ptr_set = if cg.state_ref().code_model_kernel {
        build_global_addr_ptr_set(func)
    } else {
        FxHashSet::default()
    };

    // `Add(symbol, register)` bases (sliding-window shapes).  Built from the
    // already GOT/TLS/abs-filtered map so the deciding side and the emitter
    // agree on symbol legality by construction.
    let reg_off_sym_map = if cg.supports_indexed_sym_reg_base() {
        build_reg_offset_sym_map(func, &global_addr_map)
    } else {
        FxHashMap::default()
    };

    let mut remat_global_addrs = if cg.supports_global_addr_remat() {
        build_rematerializable_global_addr_set_for(func, &global_addr_map)
    } else {
        FxHashSet::default()
    };
    let mut dead_global_addrs = if cg.supports_global_addr_fold() {
        build_foldable_global_addr_set(func, &global_addr_map)
    } else {
        FxHashSet::default()
    };
    dead_global_addrs.extend(remat_global_addrs.iter().copied());
    // Omitted TLS roots (decided before the prologue): the direct hooks fold
    // every access through them; nothing else computes the address.
    dead_global_addrs.extend(cg.state_ref().omitted_tls_roots.keys().copied());
    // PF-07: the prologue promoted PIC indexed-symbol bases (defined at a
    // shallower loop depth than their consumers) out of the
    // never-materialized set so RA homes them. Honour that here: skipping
    // emission would leave the SIB base register unwritten, and keeping them
    // in `remat_global_addrs` would re-materialize `leaq sym(%rip)` at every
    // Add/Sub/GEP consumer instead of reusing the hoisted register home.
    // (PF-07 promotes non-TLS bases only, so the omitted TLS roots stand.)
    for v in &cg.state_ref().promoted_global_addr_homes {
        dead_global_addrs.remove(v);
        remat_global_addrs.remove(v);
    }

    // Indexed-fold guaranteed-offset-producer skipping (session 27): when an
    // indexed GEP folds into a Load's SIB memory operand, the GEP's offset
    // chain (the Shl/Mul/Add-doubling scaling composition) loses its only
    // use — yet the IR still holds it, so the backend would emit the whole
    // 3-5 instruction offset materialisation inside the hot loop.  Skip those
    // single-use producers here.
    //
    // SOUNDNESS GUARD: stores normally retain their offset for fallback.
    // A target may opt into store offset elimination only when staging has
    // the same guaranteed-fold contract as loads (x86-64's reserved staging
    // registers); i686/AArch64 retain their independent refusal paths.
    //
    // Load→cmp-mem priority: an indexed GEP that feeds a load→cmp-mem
    // candidate must be kept OUT of both the skip set and the dead-producer
    // set, because the memory-compare fold needs the pointer materialised in
    // a register/slot to emit `cmpX $imm,(ptr)`.  cmp-mem outranks SIB.
    let load_cmp_ptrs_func: FxHashSet<u32> = if cg.supports_load_cmp_mem_fold() {
        let mut s: FxHashSet<u32> = FxHashSet::default();
        for block in &func.blocks {
            for (_dest, (ptr, _ty, _imm)) in detect_load_cmp_mem_fold(block, &value_use_counts) {
                s.insert(ptr);
            }
        }
        s
    } else {
        FxHashSet::default()
    };
    let mut idx_dead_producers: FxHashSet<u32> = FxHashSet::default();
    if cg.supports_indexed_addr() && !indexed_gep_map.is_empty() {
        let mut foldable_folds: FxHashSet<u32> = FxHashSet::default();
        for (dest, info) in indexed_gep_map.iter() {
            if load_cmp_ptrs_func.contains(dest) {
                continue; // pointer needed materialised by a cmp-mem fold
            }
            if can_indexed_addr_fold(cg, info, &global_addr_map, &reg_off_sym_map, *dest, None) {
                foldable_folds.insert(*dest);
            }
        }
        // Indexed-fold GlobalAddr BASES: a symbol whose EVERY use is the
        // base of a guaranteed-folded indexed GEP never materializes — the
        // SIB memory operand embeds the symbol directly (sym(,%idx,scale)).
        // Without this, vsprintf number()'s digit table kept a dead
        // `movl $digits, slot` inside the loop after the load folded.
        // Guard: ALL of the base's uses must be bases of foldable folds
        // (use-count equality; a base shared with any other consumer — a
        // direct Load, an unfolded GEP, a Store value — still materializes).
        // Store-fed folds keep their base: the value-staging fallback
        // (`rematerialize_skipped_indexed`) may re-emit the GEP and read it.
        {
            let mut folded_base_uses: FxHashMap<u32, u32> = FxHashMap::default();
            for dest in &foldable_folds {
                if let Some(info) = indexed_gep_map.get(dest) {
                    if global_addr_map.contains_key(&info.base.0) {
                        *folded_base_uses.entry(info.base.0).or_insert(0) += 1;
                    } else if let Some(ro) = reg_off_sym_map.get(&info.base.0) {
                        // Only folds that actually take the REGISTER-OFFSET
                        // arm count as attributable uses: a fold that fell
                        // back to the register-base arm reads the `Add`'s
                        // own home, so the `Add` must keep materialising.
                        if reg_off_sym_fold_ok(cg, ro, info) {
                            *folded_base_uses.entry(info.base.0).or_insert(0) += 1;
                        }
                    }
                }
            }
            let mut has_store_consumer0: FxHashSet<u32> = FxHashSet::default();
            for block in &func.blocks {
                for inst in &block.instructions {
                    if let Instruction::Store { ptr, .. } = inst {
                        if foldable_folds.contains(&ptr.0) {
                            if let Some(info) = indexed_gep_map.get(&ptr.0) {
                                has_store_consumer0.insert(info.base.0);
                            }
                        }
                    }
                }
            }
            for (base, folded_uses) in folded_base_uses {
                let total = value_use_counts[base as usize];
                if total != folded_uses || has_store_consumer0.contains(&base) {
                    continue;
                }
                // SYM-FORM GUARANTEE: the materialisation may be skipped
                // only when the base value has NO register home. A homed
                // base makes `can_indexed_addr_fold` fold via the
                // REGISTER-base arm, and the emitter's first dispatch
                // (`emit_load_indexed`) then consumes the base register in
                // the SIB operand — a register the skipped `leaq/movl`
                // would have written (narrow_compare_constant_semantics:
                // `movzwl (%rbx,%r14,2)` read a never-written %rbx). An
                // UNHOMED base cannot take the register form (GlobalAddrs
                // are not allocas, so the frame-SIB arm refuses too), and
                // the fold only became foldable through the symbol arm —
                // which had already verified `supports_indexed_sym_base`,
                // `rip_rel_blocked` (the emitter's GOT verdict agrees, see
                // emit_load_indexed_sym_impl) and a register-resident
                // index. The symbol form therefore cannot refuse, and it
                // never reads the base's (now never-written) slot.
                // SYM-FORM GUARANTEE (see above): a mapped base with no
                // register home can only fold through the symbol arm, which
                // has already verified every refusal is precluded.
                //
                // REGISTER-OFFSET `Add` bases are the second such class: the
                // fold reads the OFFSET register, never the `Add`'s own home,
                // and `reg_off_sym_fold_ok` (checked for every attributed
                // use above) has excluded every static refusal.  Unlike a
                // GlobalAddr the `Add` does have a home — the RA homes it
                // because it is live in the IR — which is exactly why it
                // must be deadened here or the `leaq`/`addq` pair stays.
                //
                // The equality test above is the whole proof for this
                // class: `folded_uses` counted ONLY uses whose fold takes the
                // register-offset arm, so `total == folded_uses` says every
                // use does — and the store-consumer guard excluded the one
                // emitter class (value staging) that could refuse late.
                let reg_off_base = reg_off_sym_map.contains_key(&base);
                if cg.get_phys_reg_for_value(base).is_none() || reg_off_base {
                    dead_global_addrs.insert(base);
                }
            }
        }
        // Re-decide the foldability set with the deadening in place. The
        // register-offset arm is only available for an `Add` this pass just
        // deadened (the emitter's dispatch), so a fold whose base stayed live
        // drops out HERE, before the offset-producer walk below can skip a
        // chain for it. Without this second pass the walk would deaden the
        // offset chain of a fold the emitter then refuses, and the access's
        // rematerialisation path (`rematerialize_skipped_indexed`) would read
        // the never-written offset home.
        foldable_folds.retain(|dest| {
            indexed_gep_map.get(dest).is_some_and(|info| {
                can_indexed_addr_fold(
                    cg,
                    info,
                    &global_addr_map,
                    &reg_off_sym_map,
                    *dest,
                    Some(&dead_global_addrs),
                )
            })
        });
        let mut has_store_consumer: FxHashSet<u32> = FxHashSet::default();
        for block in &func.blocks {
            for inst in &block.instructions {
                if let Instruction::Store { ptr, .. } = inst {
                    if indexed_gep_map.contains_key(&ptr.0)
                        && (!foldable_folds.contains(&ptr.0) || !cg.guarantees_indexed_store_fold())
                    {
                        has_store_consumer.insert(ptr.0);
                    }
                }
            }
        }
        idx_dead_producers = dead_indexed_offset_producers(
            func,
            &indexed_gep_map,
            &foldable_folds,
            &has_store_consumer,
            &value_use_counts,
            &stab,
        );
    }

    let emit_debug = debug_rows_enabled(cg, source_mgr, file_table);
    let mut last_debug_row = EmittedRow::default();
    let mut active_inline_markers: Vec<(u32, u32)> = Vec::new();
    let mut inline_marker_serial = 0u32;
    cg.state().current_program_point = 0;
    // Blocks whose address is observable. Fall-through elision of an empty
    // one would make `&&label` compare equal to the next label. CFG merge
    // already refuses to fuse these; the emitter must not undo that by
    // omitting the only instruction that separated the labels.
    // One map, rather than two sets: true means an indirect-branch target;
    // false means an asm-goto-only label whose address identity still matters.
    let mut observable_labels: FxHashMap<_, bool> = func
        .global_init_label_blocks
        .iter()
        .copied()
        .map(|label| (label, true))
        .collect();
    for b in &func.blocks {
        for inst in &b.instructions {
            match inst {
                Instruction::LabelAddr { label, .. } => {
                    observable_labels.insert(*label, true);
                }
                Instruction::InlineAsm { goto_labels, .. } => {
                    for (_, label) in goto_labels {
                        observable_labels.entry(*label).or_insert(false);
                    }
                }
                _ => {}
            }
        }
    }

    // Sibling-call site analysis (TODO-3 / §5b of the codegen-gaps ledger),
    // part 1: the function-level guards and the whole-function use counts,
    // computed once. The conversion is sound only when no Alloca's
    // ADDRESS ESCAPES (a pointer to a local could reach the tail callee,
    // and the epilogue hands it unowned stack): the design's "no Alloca
    // whose address escapes", decided by `local_escape::local_address_escapes`
    // -- a local that is only loaded and stored through, in any number of
    // places, is frame space the epilogue discards. DynAlloca is
    // refused on sight (its memory lives below %rsp); inline asm anywhere
    // is refused on sight (the design's "no live inline-asm barrier", made
    // function-wide: an IR-level analysis cannot bound the asm's stack
    // expectations).
    let sibcall_use_counts = sibcall_function_use_counts(func, &cg.state().incoming_byval_slots);
    let sibcall_fn_ok = sibcall_use_counts.is_some();
    let sibcall_use_counts = sibcall_use_counts.unwrap_or_default();

    let entered_only_by_falling_in =
        crate::backend::label_identity::blocks_entered_only_by_falling_in(func, &observable_labels);

    for (block_idx, block) in func.blocks.iter().enumerate() {
        cg.begin_home_write_block(block.label);
        // Nothing names this block's label when the one jump that leads here
        // was left out (`blocks_entered_only_by_falling_in`).
        let label_is_named = !(std::mem::take(&mut cg.state().branch_elided_into_next_block)
            && entered_only_by_falling_in.contains(&block.label));
        // What the vector return register held at the end of the block
        // emitted before this one says nothing about the paths that enter
        // this one.
        cg.state().end_call_ret_vector_residency();
        // Sibling-call site analysis (TODO-3 / §5b of the codegen-gaps
        // ledger), part 2: per-block shape. The function-level guard and
        // the whole-function use counts were computed once above
        // (`sibcall_fn_ok` / `sibcall_use_counts`); a block qualifies when
        // its LAST instruction is the call, the terminator returns exactly
        // its result (or `Return(None)` for a void call), and the result
        // has no other use anywhere (count == 1: the Return itself).
        cg.state().sibcall_hint = None;
        let sibcall_hint = if sibcall_fn_ok {
            sibcall_block_hint(block, &sibcall_use_counts)
        } else {
            None
        };
        if Some(block.label) != entry_label {
            cg.state().reg_cache.invalidate_all();
            cg.flush_pending_vec_store();
            cg.flush_x87_pending();
            cg.state().vec_last_store_slot = None;
            cg.state().vec_last_store_val = None;
            cg.state().vec_last_store_reg = false;
            cg.state().sse_last_store_slot = None;
            cg.state().sse_last_store_val = None;
            cg.state().sse_last_store_reg = false;
            // Tight-loop marker: the structural audit in
            // passes::loop_align qualified this header; the integrated
            // assembler measures the exact encoded body span during its
            // branch-relaxation fixed point and inserts the
            // size-bucketed `.p2align K` (16/32/64), bounded by
            // `TIGHT_LOOP_MAX_SKIP_BYTES`, in front of the ordinary
            // bounded cascade below. Only present
            // in code destined for the integrated assembler (-S keeps
            // portable directives only).
            if label_is_named && crate::passes::loop_align::tight_header(block.label.0) {
                cg.state()
                    .emit_fmt(format_args!(".lccc_tight_loop .LBB{}", block.label.0));
            }
            // Loop-header / hot-join alignment directives decided by
            // passes::loop_align (post-layout, oracle-calibrated policy;
            // empty on -O0/-Os builds).
            if label_is_named && crate::passes::loop_align::directives_active() {
                if let Some(directives) = crate::passes::loop_align::directives(block.label.0) {
                    for d in &directives {
                        match d.max_skip {
                            Some(max_skip) => cg
                                .state()
                                .emit_fmt(format_args!(".p2align {},,{}", d.log2, max_skip)),
                            None => cg.state().emit_fmt(format_args!(".p2align {}", d.log2)),
                        }
                    }
                }
            }
            if label_is_named {
                cg.state().out.emit_block_label(block.label.0);
            }
        }
        let address_kind = observable_labels.get(&block.label).copied();
        cg.state()
            .begin_block_address_identity(address_kind.is_some());
        if address_kind == Some(true) && Some(block.label) != entry_label {
            cg.emit_indirect_branch_landing_pad();
        }

        let fuse_idx = detect_cmp_branch_fusion(
            block,
            &value_use_counts,
            cg.supports_fused_fp_cmp_branch(),
            cg.supports_fused_bit_test_branch(),
        )
        .filter(|&(test_idx, _, kind)| {
            // The test + modify branch also needs the backend's register
            // admission; refused, both instructions emit normally and the
            // branch tests the materialized answer.
            let FusedBranchKind::BitTestModify { modify_dest, .. } = kind else {
                return true;
            };
            let Instruction::BinOp { lhs, rhs, ty, .. } = &block.instructions[test_idx] else {
                return false;
            };
            cg.bit_test_modify_fusable(None, &modify_dest, lhs, rhs, *ty)
        });
        let mul_add_fusions = detect_mul_add_fusions(
            block,
            &value_use_counts,
            cg.supports_fused_float_mul_add(),
            cg.fp_contract(),
            &func.fp_expr_tags,
            cg.supports_fused_int_mul_sub(),
            cg.supports_fused_float_mul_sub() && !env_flag_set("CCC_NO_FMSUB"),
            &accumulator_dests,
        );
        // Gap-fused fmadd (levkropp 2e57bcf2, audited port): Mul, [Load/GEP
        // x1-2], Add. The fmadd is emitted at the Add, so the multiply
        // operands are read LATER than their IR liveness recorded. Two alias
        // hazards must be rejected, not one: (a) a gap destination's PHYSICAL
        // register aliasing a mul operand's register (levkropp's check), and
        // (b) a gap destination's STACK SLOT aliasing a slot-homed mul
        // operand -- Tier-2 slot coloring can legally pack a value born in
        // the gap into the slot of a value whose IR liveness ended at the
        // Mul (his check missed this class entirely).
        let mut gap_mul_skips: FxHashSet<usize> = FxHashSet::default();
        let mut gap_add_fusions: FxHashMap<usize, (usize, IrBinOp)> = FxHashMap::default();
        for &(mul_idx, add_idx, partner_op) in &detect_gap_fma_fusions(
            block,
            &value_use_counts,
            cg.supports_fused_float_mul_add(),
            &accumulator_dests,
            cg.fp_contract(),
            &func.fp_expr_tags,
            cg.supports_fused_float_mul_sub() && !env_flag_set("CCC_NO_FMSUB"),
        ) {
            let Instruction::BinOp {
                lhs: mul_lhs,
                rhs: mul_rhs,
                ..
            } = &block.instructions[mul_idx]
            else {
                continue;
            };
            let mut clash = false;
            for g in (mul_idx + 1)..add_idx {
                let gap_dest = match &block.instructions[g] {
                    Instruction::Load { dest, .. } => Some(*dest),
                    Instruction::GetElementPtr { dest, .. } => Some(*dest),
                    Instruction::Cast { dest, .. } => Some(*dest),
                    Instruction::Copy { dest, .. } => Some(*dest),
                    Instruction::GlobalAddr { dest, .. } => Some(*dest),
                    Instruction::BinOp { dest, .. } => Some(*dest),
                    _ => None,
                };
                let Some(gd) = gap_dest else { continue };
                let gap_phys = cg.get_phys_reg_for_value(gd.0);
                let gap_slot = cg.state_ref().get_slot(gd.0);
                for op in [mul_lhs, mul_rhs] {
                    if let Operand::Value(v) = op {
                        let op_phys = cg.get_phys_reg_for_value(v.0);
                        if gap_phys.is_some() && op_phys == gap_phys {
                            clash = true;
                        }
                        // Slot aliasing only matters when the operand will be
                        // RELOADED from its slot at the Add (no register home).
                        if op_phys.is_none() {
                            if let (Some(gs), Some(os)) = (gap_slot, cg.state_ref().get_slot(v.0)) {
                                if gs.0 == os.0 {
                                    clash = true;
                                }
                            }
                        }
                    }
                }
            }
            if !clash {
                gap_mul_skips.insert(mul_idx);
                gap_add_fusions.insert(add_idx, (mul_idx, partner_op));
            }
        }
        let cmp_select_fusions =
            if cg.supports_fused_cmp_select() && !env_flag_set("CCC_NO_FUSED_CSEL") {
                detect_cmp_select_fusion(block, &value_use_counts)
            } else {
                Vec::new()
            };
        let conditional_increment_fusions = if cg.supports_conditional_increment_select()
            && !env_flag_set("CCC_NO_CSINC_FOLD")
        {
            let mut fusions = detect_conditional_increment_selects(block, &value_use_counts, &stab);
            fusions.retain(|fusion| {
                cg.accepts_conditional_increment_widths(fusion.increment_ty, fusion.select_ty)
            });
            fusions
        } else {
            Vec::new()
        };
        let conditional_increment_adds: FxHashSet<usize> = conditional_increment_fusions
            .iter()
            .map(|fusion| fusion.add_idx)
            .collect();
        let conditional_increment_cmps: FxHashSet<usize> = conditional_increment_fusions
            .iter()
            .filter_map(|fusion| fusion.cmp_idx)
            .collect();
        let other_claims = OtherFusionClaims {
            branch_range: fuse_idx.map(|(a, end, _)| (a, end.unwrap_or(a))),
            conditional_increment_cmps: &conditional_increment_cmps,
            conditional_increment_adds: &conditional_increment_adds,
            cmp_select_fusions: &cmp_select_fusions,
            gap_add_fusions: &gap_add_fusions,
            mul_add_fusions: &mul_add_fusions,
        };
        let mut bit_test_fusions = BitTestFusionPlan::new(
            &*cg,
            block,
            &value_use_counts,
            fuse_idx.map(|f| f.0),
            &other_claims,
        );
        let shifted_logical_fusions = if cg.supports_shifted_logical() {
            shifted_operand_fusions(block, &value_use_counts, &other_claims)
        } else {
            FxHashSet::default()
        };
        let and_not_fusions = if cg.supports_and_not() {
            detect_and_not_fusions(block, &value_use_counts)
        } else {
            FxHashSet::default()
        };
        let load_cmp_folds = if cg.supports_load_cmp_mem_fold() {
            detect_load_cmp_mem_fold(block, &value_use_counts)
        } else {
            FxHashMap::default()
        };
        // Pointer ids of load→cmp-mem candidates.  An indexed GEP that feeds
        // such a load must NOT be skipped: the memory-compare fold needs the
        // pointer materialised (the cmp emits `cmpX $imm,(ptr)` directly and
        // cannot resolve a folded-away address).  cmp-mem outranks SIB
        // indexing — `cmpb $imm,(mem)` beats `movsbl+cmpl` by more than the
        // SIB fold saves (early_serial_console boot corpus).
        let load_cmp_ptrs: FxHashSet<u32> =
            load_cmp_folds.values().map(|(ptr, _, _)| *ptr).collect();
        let mut fused_add_skip: FxHashSet<usize> = FxHashSet::default();
        let mut skip_fused_logical = false;
        let mut skip_fused_and_not = false;
        let mut skip_f128_copy_store = false;
        // The 16-byte-int twin of `skip_f128_copy_store`: the fused
        // load/store pair emitted the store, so the loop must not emit it
        // again (it would read the value's now-stale frame slot).
        let mut skip_i128_copy_store = false;
        // The carry half of a full adder, emitted with the word before it:
        // its index in the block.
        let mut carry_out_emitted: Option<usize> = None;

        cg.state().block_use_counts.clear();
        cg.state().pending_load_cmp.clear();
        for inst in &block.instructions {
            for_each_operand_in_instruction(inst, |op| {
                if let Operand::Value(v) = op {
                    *cg.state().block_use_counts.entry(v.0).or_insert(0) += 1;
                }
            });
            // Mirror count_value_uses exactly.  The former hand-written
            // match omitted Intrinsic::dest_ptr (so every local vecreg looked
            // live-out and was needlessly spilled) and double-counted atomic
            // pointer operands (which could hide a genuine later-block use).
            for_each_value_use_in_instruction(inst, |v| {
                *cg.state().block_use_counts.entry(v.0).or_insert(0) += 1;
            });
        }

        for (idx, inst) in block.instructions.iter().enumerate() {
            // Publish the block's candidate only for its exact instruction.
            // In particular, earlier void calls must not observe the final
            // void call's hint and have their emission suppressed.
            cg.state().sibcall_hint = sibcall_hint.filter(|hint| hint.instruction_index == idx);
            // A vector call result is known to sit in the return register
            // only until something other than a rename of it is reached.
            // Decided here, ahead of every fused, deferred and MachInst
            // path below, so no emission route can skip the question.
            cg.state().expire_call_ret_vector_residency(inst);
            // The reload of the hidden result buffer behind a sibling call
            // the backend armed (`vector_result_tail_hint`): the `Return`
            // jumps to the callee, whose `%ymm0` is ours.  Nothing was
            // stored to the buffer (`emit_call_store_vector_return` skips
            // an armed site), so there is nothing to load either.
            if sibcall_hint
                .is_some_and(|hint| hint.skips_result_reload && idx == hint.instruction_index + 1)
                && cg.state_ref().pending_sibcall.is_some()
            {
                cg.state().current_program_point += 1;
                continue;
            }
            if Some(idx) == fuse_idx.map(|f| f.0) {
                cg.state().current_program_point += 1;
                continue;
            }
            if fuse_idx
                .and_then(|f| f.1.map(|end| idx > f.0 && idx <= end))
                .unwrap_or(false)
            {
                cg.state().current_program_point += 1;
                continue;
            }
            if cmp_select_fusions
                .iter()
                .any(|&(_, ci, copy_i)| ci == idx || copy_i == Some(idx))
            {
                cg.state().current_program_point += 1;
                continue;
            }
            if conditional_increment_adds.contains(&idx)
                || conditional_increment_cmps.contains(&idx)
            {
                cg.state().current_program_point += 1;
                continue;
            }
            if fused_add_skip.contains(&idx) {
                cg.state().current_program_point += 1;
                continue;
            }
            // Gap-fused fmadd: the Mul is computed by the fmadd emitted at
            // the Add (below), after the gap Load/GEP ran in program order.
            if gap_mul_skips.contains(&idx) {
                cg.state().current_program_point += 1;
                continue;
            }
            if let Some(&(mul_idx, partner_op)) = gap_add_fusions.get(&idx) {
                if let (
                    Instruction::BinOp {
                        dest: mul_dest,
                        lhs: mul_lhs,
                        rhs: mul_rhs,
                        ty: mul_ty,
                        ..
                    },
                    Instruction::BinOp {
                        dest: add_dest,
                        lhs: add_lhs,
                        rhs: add_rhs,
                        ..
                    },
                ) = (&block.instructions[mul_idx], inst)
                {
                    let mul_is_lhs = matches!(add_lhs, Operand::Value(v) if v.0 == mul_dest.0);
                    let acc_op = if mul_is_lhs { add_rhs } else { add_lhs };
                    cg.flush_machinst();
                    match partner_op {
                        IrBinOp::Add => {
                            cg.emit_fused_mul_add(
                                mul_dest, mul_lhs, mul_rhs, acc_op, add_dest, *mul_ty,
                            );
                        }
                        IrBinOp::Sub => {
                            // The gap detector only records float Subs
                            // when the backend advertised
                            // supports_fused_float_mul_sub and the
                            // accumulator gate passed. mul_is_lhs selects
                            // fmsub (product - acc) vs fnmadd
                            // (acc - product).
                            cg.emit_fused_mul_sub(
                                mul_dest, mul_lhs, mul_rhs, acc_op, add_dest, *mul_ty, mul_is_lhs,
                            );
                        }
                        _ => unreachable!("gap fusion partner must be Add or Sub"),
                    }
                    cg.state().current_program_point += 1;
                    continue;
                }
            }
            if skip_fused_logical {
                skip_fused_logical = false;
                cg.state().current_program_point += 1;
                continue;
            }
            if skip_fused_and_not {
                skip_fused_and_not = false;
                cg.state().current_program_point += 1;
                continue;
            }
            if skip_f128_copy_store {
                skip_f128_copy_store = false;
                cg.state().current_program_point += 1;
                continue;
            }
            if skip_i128_copy_store {
                skip_i128_copy_store = false;
                cg.state().current_program_point += 1;
                continue;
            }
            if bit_test_fusions.take_covered() {
                cg.state().current_program_point += 1;
                continue;
            }
            if carry_out_emitted == Some(idx) {
                cg.state().current_program_point += 1;
                continue;
            }

            // Exact F128 load->store is a copy of the object's bytes; bypass
            // x87/f64 approximation and intermediate homes on every backend.
            // The pair is not a liveness call point, so the hook writes
            // fixed scratch only (`ArchCodegen::emit_f128_exact_copy`).
            if let Instruction::Load {
                dest,
                ptr: src,
                ty: IrType::F128,
                volatile: false,
                ..
            } = inst
            {
                if value_use_counts.get(dest.0 as usize).copied() == Some(1) {
                    if let Some(Instruction::Store {
                        val: Operand::Value(v),
                        ptr: dst,
                        ty: IrType::F128,
                        volatile: false,
                        ..
                    }) = block.instructions.get(idx + 1)
                    {
                        if v == dest
                            && cg.state_ref().resolve_slot_addr(src.0).is_some()
                            && cg.state_ref().resolve_slot_addr(dst.0).is_some()
                        {
                            cg.flush_machinst();
                            cg.emit_f128_exact_copy(dst, src);
                            skip_f128_copy_store = true;
                            cg.state().current_program_point += 1;
                            continue;
                        }
                    }
                }
            }

            // The same fusion for the 16-byte INTEGER carriers (I128/U128).
            // Unlike the F128 pair above this one does not require slot
            // addresses: the addresses are materialised by the emitter
            // (`%rcx` at worst), so `__seg_gs`/`__seg_fs` copies -- whose
            // pointers are ordinary GPRs holding an offset -- fuse too.  The
            // pair costs two memory operations instead of four, and the four
            // 16-byte copies of a segmented 32-byte aggregate assignment are
            // the whole body of `k_seg_gs_copy`'s inner loop.
            if let Instruction::Load {
                dest,
                ptr: src,
                ty: load_ty @ (IrType::I128 | IrType::U128),
                seg_override: load_seg,
                volatile: false,
                ..
            } = inst
            {
                if value_use_counts.get(dest.0 as usize).copied() == Some(1) {
                    if let Some(Instruction::Store {
                        val: Operand::Value(v),
                        ptr: dst,
                        ty: store_ty,
                        seg_override: store_seg,
                        volatile: false,
                    }) = block.instructions.get(idx + 1)
                    {
                        if v == dest && store_ty.size() == load_ty.size() {
                            cg.flush_machinst();
                            if cg.emit_i128_exact_copy(dst, src, *load_seg, *store_seg, *load_ty) {
                                skip_i128_copy_store = true;
                                cg.state().current_program_point += 1;
                                continue;
                            }
                        }
                    }
                }
            }

            // Skip address producers whose result is folded. Use the
            // *ultimate* composed base (not the instruction's immediate
            // operand) so GEP(GEP(alloca,c1),c2) is skipped iff the load
            // can fold against alloca+c1+c2.
            if let Some(dest) = inst.dest() {
                if std::env::var_os("LCCC_DBG_FOLD").is_some() {
                    lccc::cli::stderr_line(format_args!(
                        "[FOLD] inst dest={} in_gep_map={} in_idx_map={} dead_gaddr={}",
                        dest.0,
                        gep_fold_map.get(&dest.0).is_some(),
                        indexed_gep_map.get(&dest.0).is_some(),
                        dead_global_addrs.contains(&dest.0)
                    ));
                }
                if let Some(info) = gep_fold_map.get(&dest.0) {
                    if can_const_addr_fold(cg, info) {
                        cg.state().folded_gep_values.insert(dest.0);
                        if std::env::var_os("LCCC_DBG_FOLD").is_some() {
                            lccc::cli::stderr_line(format_args!(
                                "[FOLD] SKIPPED dest={} base={} off={}",
                                dest.0, info.base.0, info.offset
                            ));
                        }
                        cg.state().current_program_point += 1;
                        continue;
                    }
                }
                if let Some(info) = indexed_gep_map.get(&dest.0) {
                    if !load_cmp_ptrs.contains(&dest.0)
                        && can_indexed_addr_fold(
                            cg,
                            info,
                            &global_addr_map,
                            &reg_off_sym_map,
                            dest.0,
                            Some(&dead_global_addrs),
                        )
                    {
                        cg.state().folded_gep_values.insert(dest.0);
                        cg.state().current_program_point += 1;
                        continue;
                    }
                }
                // Map is already GOT/TLS/abs-filtered: every dead identity
                // is a legal RIP-rel (or seg-symbol) operand.
                if dead_global_addrs.contains(&dest.0) {
                    match inst {
                        Instruction::GlobalAddr { .. }
                        | Instruction::GetElementPtr { .. }
                        | Instruction::Copy { .. }
                        | Instruction::Cast { .. }
                        | Instruction::BinOp {
                            op: IrBinOp::Add | IrBinOp::Sub,
                            ..
                        } => {
                            cg.state().current_program_point += 1;
                            continue;
                        }
                        _ => {}
                    }
                }
                // Dead offset producers of guaranteed-folded indexed GEPs
                // (load-only consumers; see idx_dead_producers above).
                if idx_dead_producers.contains(&dest.0) {
                    cg.state().current_program_point += 1;
                    continue;
                }
            }

            if emit_debug {
                transition_inline_markers(
                    cg,
                    func,
                    &mut active_inline_markers,
                    &mut inline_marker_serial,
                    block.inline_id_at(idx),
                );
                if let Some(span) = block.source_spans.get(idx) {
                    emit_loc_directive(
                        cg,
                        span,
                        source_mgr.expect("debug mode requires source manager"),
                        file_table,
                        &mut last_debug_row,
                    );
                }
            }

            // A deferred vector result lives only in a SIMD scratch register
            // until its consuming intrinsic. Materialise it before an unrelated
            // instruction that can reuse those scratch registers, and drop only
            // scratch aliases (allocator-managed xmm/ymm homes stay live).
            if instruction_may_clobber_vector_scratch(inst) {
                // RELATEDNESS: when the pending value is an operand of this
                // very instruction, this instruction IS the consumer.
                // Argument resolvers consume or lazily flush the pending
                // record themselves (a different argument resolving through
                // `avx_load_arg_to` materialises the pending first, and
                // memory-reading emitters flush at their boundaries), so the
                // pre-flush here only ever added a dead slot store: the
                // select-map and guarded-map chains paid one per iteration.
                let pending = cg.state().pending_vec_store.map(|(p, _, _)| p);
                let mut related = false;
                if let Some(p) = pending {
                    crate::backend::liveness::for_each_operand_in_instruction(inst, |op| {
                        if matches!(op, Operand::Value(v) if v.0 == p) {
                            related = true;
                        }
                    });
                }
                if !related {
                    cg.flush_pending_vec_store();
                    cg.state().invalidate_vec_scratch_peephole();
                }
            }

            // PF-15 deferred narrowing widens: every instruction other than
            // the two self-managing kinds flushes the recorded moves before
            // ANY lowering runs (fusion paths, MachInst queueing, and the
            // generate_instruction dispatch all bypass each other, so this
            // loop head is the only point that sees every instruction). A
            // Cast records or flushes inside its emitter; a Cmp folds the
            // pair into a narrow compare or flushes right here — including
            // when MachInst would have lowered it.
            if !matches!(inst, Instruction::Cmp { .. } | Instruction::Cast { .. }) {
                cg.flush_pending_widen();
            }
            if let Instruction::Cmp {
                dest,
                op: cmp_op,
                lhs: cmp_lhs,
                rhs: cmp_rhs,
                ..
            } = inst
            {
                if let Some((nl, nr, nty, nop)) =
                    cg.narrow_cmp_operands(dest.0, *cmp_op, cmp_lhs, cmp_rhs)
                {
                    // Folded: emit the narrow compare on the classic path
                    // (cmpb/cmpw). MachInst never sees the rewritten shape,
                    // so its per-instruction gates stay exactly as audited.
                    cg.flush_machinst();
                    cg.emit_cmp(dest, nop, &nl, &nr, nty);
                    cg.state().current_program_point += 1;
                    continue;
                }
            }

            if let Instruction::BinOp {
                dest,
                op: IrBinOp::Mul,
                lhs,
                rhs,
                ty,
            } = inst
            {
                if let Some(fusion) = mul_add_fusions.get(&idx) {
                    // Float always fuses (native fmadd/fmsub). Integer fuses
                    // when the temp is slot-homed, or unconditionally on
                    // targets where madd/msub cost the same as the mul
                    // (levkropp 9f064faa: one fewer instruction, freed reg).
                    if cg.get_phys_reg_for_value(dest.0).is_none()
                        || ty.is_float()
                        || cg.supports_fused_int_madd_reg()
                    {
                        if let Some(Instruction::BinOp {
                            dest: add_dest,
                            op: partner_op,
                            lhs: add_lhs,
                            rhs: add_rhs,
                            ty: add_ty,
                        }) = block.instructions.get(fusion.partner_idx)
                        {
                            let has_neg_shape =
                                fusion.neg_product_idx.is_some() || fusion.neg_result_idx.is_some();
                            if !has_neg_shape {
                                let mul_is_lhs =
                                    matches!(add_lhs, Operand::Value(v) if v.0 == dest.0);
                                let acc_op = if mul_is_lhs { add_rhs } else { add_lhs };
                                cg.flush_machinst();
                                match partner_op {
                                    IrBinOp::Add => {
                                        cg.emit_fused_mul_add(
                                            dest, lhs, rhs, acc_op, add_dest, *add_ty,
                                        );
                                    }
                                    IrBinOp::Sub => {
                                        // Detector only records float Subs when the
                                        // backend advertised supports_fused_float_mul_sub.
                                        // mul_is_lhs selects fnmsub (product - acc)
                                        // vs fmsub (acc - product).
                                        cg.emit_fused_mul_sub(
                                            dest, lhs, rhs, acc_op, add_dest, *add_ty, mul_is_lhs,
                                        );
                                    }
                                    _ => unreachable!("mul fusion partner must be Add or Sub"),
                                }
                                fused_add_skip.insert(fusion.partner_idx);
                            } else {
                                // A negated shape rides this fusion: the
                                // product the partner consumed is the
                                // shape-1 Neg's dest, and the FINAL
                                // destination is the trailing shape-2 Neg's
                                // dest when one was folded (the partner's
                                // dest dies with it).
                                let product_val = match fusion.neg_product_idx {
                                    Some(n) => match block.instructions[n].dest() {
                                        Some(d) => d.0,
                                        None => u32::MAX,
                                    },
                                    None => dest.0,
                                };
                                let prod_is_lhs =
                                    matches!(add_lhs, Operand::Value(v) if v.0 == product_val);
                                let acc_op = if prod_is_lhs { add_rhs } else { add_lhs };
                                let final_dest: Value = match fusion.neg_result_idx {
                                    Some(n) => block.instructions[n]
                                        .dest()
                                        .expect("shape-2 Neg carries a dest"),
                                    None => *add_dest,
                                };
                                cg.flush_machinst();
                                if fusion.negate_product || fusion.negate_addend {
                                    // A signed family (`-(a*b) ± c`, `c - a*b`
                                    // via shape 1, `-(a*b ± c)`): one FMA,
                                    // signs chosen by the two flags.
                                    cg.emit_fused_fma(
                                        lhs,
                                        rhs,
                                        acc_op,
                                        &final_dest,
                                        *add_ty,
                                        fusion.negate_product,
                                        fusion.negate_addend,
                                    );
                                } else {
                                    // Double negation folded back to the plain
                                    // family (`c - -(a*b)`, `-( -(a*b) - c)`):
                                    // exactly `a*b + acc`, so the plain fmadd
                                    // hook serves it -- emit_fused_fma's
                                    // contract reserves it for negated flags.
                                    cg.emit_fused_mul_add(
                                        dest,
                                        lhs,
                                        rhs,
                                        acc_op,
                                        &final_dest,
                                        *add_ty,
                                    );
                                }
                                fused_add_skip.insert(fusion.partner_idx);
                                if let Some(n) = fusion.neg_product_idx {
                                    fused_add_skip.insert(n);
                                }
                                if let Some(n) = fusion.neg_result_idx {
                                    fused_add_skip.insert(n);
                                }
                            }
                            cg.state().current_program_point += 1;
                            continue;
                        }
                    }
                }
            }

            if let Instruction::UnaryOp {
                dest: not_dest,
                op: crate::ir::reexports::IrUnaryOp::Not,
                src: not_src,
                ty,
            } = inst
            {
                if and_not_fusions.contains(&(idx + 1)) {
                    if let Some(Instruction::BinOp { dest, lhs, rhs, .. }) =
                        block.instructions.get(idx + 1)
                    {
                        let not_is_lhs = matches!(lhs, Operand::Value(v) if v == not_dest);
                        let other = if not_is_lhs { rhs } else { lhs };
                        let direct_return = idx + 2 == block.instructions.len()
                            && matches!(
                                &block.terminator,
                                Terminator::Return(Some(Operand::Value(value))) if value == dest
                            );
                        cg.flush_machinst();
                        cg.emit_and_not(not_dest, not_src, other, dest, *ty, direct_return);
                        skip_fused_and_not = true;
                        cg.state().current_program_point += 1;
                        continue;
                    }
                }
            }

            if let Instruction::BinOp {
                dest: shift_dest,
                op: shift_op,
                lhs: shift_lhs,
                rhs: shift_amount,
                ty,
            } = inst
            {
                if shifted_logical_fusions.contains(&(idx + 1)) {
                    if let Some(Instruction::BinOp {
                        dest,
                        op: logical_op,
                        lhs,
                        rhs,
                        ..
                    }) = block.instructions.get(idx + 1)
                    {
                        let shift_is_lhs = matches!(lhs, Operand::Value(v) if v.0 == shift_dest.0);
                        let other = if shift_is_lhs { rhs } else { lhs };
                        cg.flush_machinst();
                        cg.emit_shifted_logical(
                            shift_dest,
                            *shift_op,
                            shift_lhs,
                            shift_amount,
                            *logical_op,
                            other,
                            dest,
                            *ty,
                        );
                        skip_fused_logical = true;
                        cg.state().current_program_point += 1;
                        continue;
                    }
                }
            }

            // Bit test + modify / zero compare / add (`BitTestFusionPlan`).
            if bit_test_fusions.try_emit(cg, block, idx) {
                cg.state().current_program_point += 1;
                continue;
            }

            // The word of a full adder directly followed by its carry out:
            // one `adc` and its flag (`passes::carry_chain` places them so).
            if let (
                Instruction::Intrinsic {
                    dest: Some(word),
                    op: crate::ir::intrinsics::IntrinsicOp::Carry(carry),
                    args,
                    ..
                },
                Some(Instruction::Intrinsic {
                    dest: Some(out),
                    op: crate::ir::intrinsics::IntrinsicOp::Carry(partner),
                    args: out_args,
                    ..
                }),
            ) = (inst, block.instructions.get(idx + 1))
                && !carry.out
                && *partner == carry.partner()
                && args == out_args
            {
                cg.flush_machinst();
                if cg.emit_carry_pair(word, out, *carry, args) {
                    carry_out_emitted = Some(idx + 1);
                    cg.state().current_program_point += 1;
                    continue;
                }
            }

            if let Some(fusion) = conditional_increment_fusions
                .iter()
                .find(|fusion| fusion.select_idx == idx)
            {
                if let Instruction::Select { dest, cond, .. } = inst {
                    cg.flush_machinst();
                    let cmp_idx = fusion.cmp_idx.or_else(|| {
                        cmp_select_fusions
                            .iter()
                            .find(|&&(select_idx, _, _)| select_idx == idx)
                            .map(|&(_, cmp_idx, _)| cmp_idx)
                    });
                    if let Some(cmp_idx) = cmp_idx {
                        if let Instruction::Cmp {
                            op,
                            lhs,
                            rhs,
                            ty: cmp_ty,
                            ..
                        } = &block.instructions[cmp_idx]
                        {
                            cg.emit_fused_cmp_conditional_increment_select(
                                *op,
                                lhs,
                                rhs,
                                *cmp_ty,
                                &fusion.base,
                                fusion.increment_on_true,
                                dest,
                                fusion.increment_ty,
                            );
                        } else {
                            unreachable!("cmp-select fusion did not reference a Cmp");
                        }
                    } else {
                        cg.emit_conditional_increment_select(
                            dest,
                            cond,
                            &fusion.base,
                            fusion.increment_on_true,
                            fusion.increment_ty,
                        );
                    }
                    cg.state().current_program_point += 1;
                    continue;
                }
            }

            if let Some(&(_, ci, _)) = cmp_select_fusions.iter().find(|&&(si, _, _)| si == idx) {
                if let (
                    Instruction::Select {
                        dest,
                        true_val,
                        false_val,
                        ty: sel_ty,
                        ..
                    },
                    Instruction::Cmp {
                        op,
                        lhs,
                        rhs,
                        ty: cmp_ty,
                        ..
                    },
                ) = (inst, &block.instructions[ci])
                {
                    cg.flush_machinst();
                    cg.emit_fused_cmp_select(
                        *op, lhs, rhs, *cmp_ty, true_val, false_val, dest, *sel_ty,
                    );
                    cg.state().current_program_point += 1;
                    continue;
                }
            }

            // The folded-GEP marker is installed when its producer is
            // visited, but block-vector emission order need not be
            // dominance order.  A MachInst load/store can therefore see a
            // consumer before that marker exists, then read the never-written
            // pointer home instead of using the indexed-address map.  Route
            // every map-managed access through the address-aware generator.
            if !mapped_gep_memory_access(inst, &gep_fold_map, &indexed_gep_map)
                && !tls_global_memory_access(inst, &tls_global_addrs)
                && cg.try_lower_machinst(inst, &dead_global_addrs)
            {
                cg.state().current_program_point += 1;
                continue;
            }
            if matches!(
                inst,
                Instruction::Intrinsic {
                    op: crate::ir::intrinsics::IntrinsicOp::VecBroadcastI32x8,
                    ..
                }
            ) {
                cg.flush_machinst_before_broadcast();
            } else {
                cg.flush_machinst();
            }

            // Fold `load; cmp { Eq|Ne, 0 }` into a memory compare: skip the
            // load and hand its (ptr, ty) to the Cmp, which emits
            // `cmp{b,w,l} $0, (mem)`. The detection already proved the load's
            // single use is the adjacent Cmp; only skip plain value pointers
            // (a folded GEP / global-addr / indexed base is emitted through
            // generate_load and is not resolvable by the memory-compare path).
            if let Instruction::Load { dest, ptr, ty, .. } = inst {
                if let Some((_, _, imm)) = load_cmp_folds.get(&dest.0) {
                    // Indexed GEPs feeding this load were kept un-skipped
                    // (load_cmp_ptrs guard at the GEP skip site), so they do
                    // not block the fold; const-folded / global ptrs are
                    // still skipped producers the cmp cannot resolve.
                    if !gep_fold_map.contains_key(&ptr.0)
                        && (!indexed_gep_map.contains_key(&ptr.0) || load_cmp_ptrs.contains(&ptr.0))
                        && !global_addr_map.contains_key(&ptr.0)
                    {
                        cg.state()
                            .pending_load_cmp
                            .insert(dest.0, (ptr.0, *ty, *imm));
                        cg.state().current_program_point += 1;
                        continue;
                    }
                }
            }

            generate_instruction(
                cg,
                inst,
                &gep_fold_map,
                &indexed_gep_map,
                &global_addr_map,
                &reg_off_sym_map,
                &global_addr_ptr_set,
                &dead_global_addrs,
                &remat_global_addrs,
                &const_addr_vals,
            );
            cg.state().current_program_point += 1;
        }
        // Defensive PF-15 flush: a deferred widen whose single consumer
        // was eliminated after use counting must never leak between
        // blocks. No-op whenever every record was consumed or flushed.
        cg.flush_pending_widen();

        cg.flush_machinst();
        cg.flush_vecreg_liveout();

        cg.state().next_block_label = func.blocks.get(block_idx + 1).map(|b| b.label);
        // `-g`: the terminator's own statement (`return y;`, `goto`, a loop
        // step's back edge), then for a return the closing brace, which the
        // epilogue places.
        let mut closing_row = None;
        if emit_debug {
            let sm = source_mgr.expect("debug mode requires source manager");
            transition_inline_markers(
                cg,
                func,
                &mut active_inline_markers,
                &mut inline_marker_serial,
                func.terminator_spans
                    .inline_of(block.label, &block.terminator),
            );
            if let Some(span) = func
                .terminator_spans
                .span_of(block.label, &block.terminator)
            {
                emit_loc_directive(cg, &span, sm, file_table, &mut last_debug_row);
            }
            if matches!(block.terminator, Terminator::Return(_)) {
                closing_row = func
                    .body_span
                    .closing_delimiter()
                    .and_then(|close| entry_loc(&close, sm, file_table))
                    // A row is only redundant when it repeats the whole
                    // position: with a statement-per-row program, the closing
                    // brace of a one-line function sits on the same line as its
                    // last statement but at a column of its own, and dropping it
                    // would drop the `epilogue_begin` marker with it.
                    .filter(|&(file, line, column)| {
                        (file, line, column)
                            != (
                                last_debug_row.file,
                                last_debug_row.line,
                                last_debug_row.column,
                            )
                    });
                // `epilogue_begin` marks the row at the first instruction of the
                // epilogue (`finish` and the epilogue's own stepping start
                // there); the closing brace is that row.
                cg.state().pending_epilogue_loc = closing_row.map(|(file, line, column)| {
                    format!(".loc {file} {line} {column} epilogue_begin")
                });
            }
        }
        if let Some((fi, _, kind)) = fuse_idx {
            if let Terminator::CondBranch {
                true_label,
                false_label,
                ..
            } = &block.terminator
            {
                match (kind, &block.instructions[fi]) {
                    (
                        FusedBranchKind::Cmp,
                        Instruction::Cmp {
                            op, lhs, rhs, ty, ..
                        },
                    ) => {
                        cg.emit_fused_cmp_branch_blocks(
                            *op,
                            lhs,
                            rhs,
                            *ty,
                            *true_label,
                            *false_label,
                        );
                    }
                    (FusedBranchKind::BitTest, Instruction::BinOp { lhs, rhs, ty, .. }) => {
                        cg.emit_fused_bit_test_branch_blocks(
                            lhs,
                            rhs,
                            *ty,
                            *true_label,
                            *false_label,
                        );
                    }
                    (
                        FusedBranchKind::BitTestModify {
                            modify_dest,
                            modify_op,
                        },
                        Instruction::BinOp {
                            dest: test_dest,
                            lhs,
                            rhs,
                            ty,
                            ..
                        },
                    ) => {
                        cg.emit_fused_bit_test_modify_branch(
                            test_dest,
                            &modify_dest,
                            modify_op,
                            lhs,
                            rhs,
                            *ty,
                            *true_label,
                            *false_label,
                        );
                    }
                    _ => unreachable!("fuse_idx anchored on a non-fusable instruction"),
                }
            }
        } else {
            generate_terminator(cg, &block.terminator, frame_size, block.label.0);
        }
        if let Some((file, line, column)) = closing_row {
            // Placed by the epilogue unless this return emitted none.
            if cg.state().pending_epilogue_loc.take().is_none() {
                last_debug_row.file = file;
                last_debug_row.line = line;
                last_debug_row.column = column;
                // The pending row's span is the closing brace, which no
                // statement claims; clearing it keeps the next statement row
                // from being suppressed by this one's position.
                last_debug_row.span = None;
            }
        }
        if emit_debug {
            transition_inline_markers(
                cg,
                func,
                &mut active_inline_markers,
                &mut inline_marker_serial,
                crate::ir::instruction::NO_INLINE_INSTANCE,
            );
        }
        cg.state().current_program_point += 1;
    }

    cg.emit_pending_asm_goto_trampolines();
    if emit_cfi {
        cg.state().emit(".cfi_endproc");
    }
    cg.state()
        .emit_fmt(format_args!(".size {}, .-{}", func.name, func.name));
    cg.state().emit("");
    cg.emit_vector_const_rodata();
    // `emit_vector_const_rodata` switches to .rodata. Restore so the next
    // function cannot land in .rodata if it forgets its own `.section`.
    emit_switch_to_section(cg, &func_sect, func_retain);
}

/// Whether `-g` rows can be emitted at all: the flag is on, a source manager is
/// available and the unit has a file table to number rows against.
fn debug_rows_enabled(
    cg: &dyn ArchCodegen,
    source_mgr: Option<&SourceManager>,
    file_table: &FxHashMap<String, u32>,
) -> bool {
    cg.state_ref().debug_info && source_mgr.is_some() && !file_table.is_empty()
}

/// The `(file, line, column)` row of `span`, if it names a known file.
fn entry_loc(
    span: &Span,
    source_mgr: &SourceManager,
    file_table: &FxHashMap<String, u32>,
) -> Option<(u32, u32, u32)> {
    if span.start == 0 && span.end == 0 {
        return None;
    }
    let loc = source_mgr.resolve_span(*span);
    let file = *file_table.get(&loc.file)?;
    Some((file, loc.line, loc.column))
}

/// The last `-g` row a function emitted.
///
/// The span, not just `(file, line)`, is what decides whether a row is due:
/// two statements on one source line (`int f(void) { int a = 1; return a; }`)
/// are separate statements at separate addresses, and a debugger that only ever
/// sees one row per line cannot step between them -- gcc and clang both emit a
/// row per statement there.  `(file, line)` is kept as well because the
/// epilogue's closing-brace row is compared against the last row's position.
#[derive(Default)]
struct EmittedRow {
    span: Option<Span>,
    file: u32,
    line: u32,
    column: u32,
}

/// Zero-width marker label naming one end of an inline instance's concrete
/// address range. The assembler records these as data for the DWARF writer;
/// GAS treats them as ordinary local labels (the `.debug_info` payload is
/// already present in `-S` output), so they emit no bytes and survive both
/// delivery paths.
fn inline_marker_label(begin: bool, function: &str, id: u32, serial: u32) -> String {
    format!(
        ".Llccc_inline_{}_{}_{}_{}",
        if begin { 'b' } else { 'e' },
        id,
        serial,
        function
    )
}

/// The active inline stack for an instruction's provenance id, outermost first.
fn inline_chain(func: &IrFunction, id: u32) -> Vec<u32> {
    let mut chain = Vec::new();
    let mut cur = id;
    while cur != crate::ir::instruction::NO_INLINE_INSTANCE {
        let Some(instance) = func.debug_inline_instances.get(cur as usize) else {
            break;
        };
        chain.push(cur);
        cur = instance
            .parent
            .unwrap_or(crate::ir::instruction::NO_INLINE_INSTANCE);
    }
    chain.reverse();
    chain
}

/// Emit begin/end markers when the innermost inline instance changes. Parents
/// stay open across their children, so a nested instance's range lies inside
/// its parent's range exactly as the DWARF tree nests.
fn transition_inline_markers(
    cg: &mut dyn ArchCodegen,
    func: &IrFunction,
    active: &mut Vec<(u32, u32)>,
    serial: &mut u32,
    target: u32,
) {
    if func.debug_inline_instances.is_empty() {
        return;
    }
    let chain = inline_chain(func, target);
    let common = active
        .iter()
        .zip(chain.iter())
        .take_while(|((id, _), next)| id == *next)
        .count();
    for &(id, s) in active[common..].iter().rev() {
        let label = inline_marker_label(false, &func.name, id, s);
        cg.state().emit_fmt(format_args!("{label}:"));
    }
    active.truncate(common);
    for &id in &chain[common..] {
        let s = *serial;
        *serial = serial.saturating_add(1);
        let label = inline_marker_label(true, &func.name, id, s);
        cg.state().emit_fmt(format_args!("{label}:"));
        active.push((id, s));
    }
}

fn emit_loc_directive(
    cg: &mut dyn ArchCodegen,
    span: &Span,
    source_mgr: &SourceManager,
    file_table: &FxHashMap<String, u32>,
    last: &mut EmittedRow,
) {
    // `prologue_end` belongs to the first row after the prologue: that is where
    // a debugger's prologue skip should stop, and it must be stated on a row of
    // its own (a re-emitted position would fold into the previous row).
    let prologue_end = std::mem::take(&mut cg.state().pending_prologue_end);
    let Some((file, line, column)) = entry_loc(span, source_mgr, file_table) else {
        // Unknown position: the marker still has to land somewhere, so it goes
        // on the next row that can carry it.
        cg.state().pending_prologue_end = prologue_end;
        return;
    };
    if last.span != Some(*span) || prologue_end {
        let marker = if prologue_end { " prologue_end" } else { "" };
        cg.state()
            .emit_fmt(format_args!(".loc {file} {line} {column}{marker}"));
        last.span = Some(*span);
        last.file = file;
        last.line = line;
        last.column = column;
    }
}

fn clobber_after_call_like(cg: &mut dyn ArchCodegen) {
    cg.state().reg_cache.invalidate_all();
    cg.flush_pending_vec_store();
    cg.state().invalidate_vec_peephole();
}

fn rematerialize_const_addr(cg: &mut dyn ArchCodegen, ptr: &Value, info: &GepFoldInfo) {
    if cg.state_ref().folded_gep_values.contains(&ptr.0) {
        cg.emit_gep(ptr, &info.base, &Operand::Const(IrConst::I64(info.offset)));
        cg.state().folded_gep_values.remove(&ptr.0);
    }
}

fn rematerialize_skipped_indexed(cg: &mut dyn ArchCodegen, ptr: &Value, info: &IndexedGepInfo) {
    if cg.state_ref().folded_gep_values.contains(&ptr.0) {
        cg.emit_gep(ptr, &info.base, &Operand::Value(info.orig_offset));
        cg.state().folded_gep_values.remove(&ptr.0);
    }
}

/// Escape hatch for the register-offset symbol fold: rebuild a DEADENED
/// `Add(symbol, register)` through [`ArchCodegen::emit_rematerialized_global_addr`],
/// which needs only the symbol's NAME and the offset OPERAND — so it stays
/// sound when a dynamic edge the decision predicate cannot see (an intervening
/// clobber) invalidated the offset's home: the hook's general fallback routes
/// the operand through `operand_to_rcx`, i.e. the ordinary reload machinery.
/// The bare `Add`'s own home would be a never-written register at this point.
///
/// Unreachable in the absence of such a clobber — the emitter's refusals other
/// than freshness are all precluded by `reg_off_sym_fold_ok` — but a fold whose
/// refusal path reads a never-written register is exactly the bug class this
/// file's comments call out (narrow_compare_constant_semantics), so the path
/// is implemented, not assumed away. The assert fails loudly rather than
/// compiling a wrong address if a future refusal class appears.
fn rematerialize_dead_reg_off_add(cg: &mut dyn ArchCodegen, add: &Value, ro: &RegOffSym) {
    assert!(
        cg.emit_rematerialized_global_addr(add, &ro.sym, &Operand::Value(ro.off), false),
        "register-offset symbol fold refused at the access but its symbol cannot be rematerialised"
    );
}

/// S11: rematerialising a skipped GEP rebuilds the address through
/// %rax, destroying the accumulator. A store whose value came from a
/// dead-producer-skipped indexed load holds that value ONLY in %rax at this
/// point — no register home, no stack slot, and its producing Load is gone
/// from the instruction stream — so the remat makes the store's operand
/// permanently unmaterializable and `operand_to_rax`'s hard gate ICEs
/// (20020402-1 @O1: `listSmall[posGreatest] = listElem[i]` with the index
/// fold refused). Push/pop the accumulator around the remat and re-register
/// the residency afterwards so the pending store can still read its value.
/// push/pop are flag-neutral, so a fused-Cmp handshake cannot be disturbed,
/// and the stack stays balanced regardless of what the remat emits.
fn remat_indexed_acc_safe(
    cg: &mut dyn ArchCodegen,
    val: &Operand,
    remat: impl FnOnce(&mut dyn ArchCodegen),
) {
    let protected = match val {
        Operand::Value(v) => {
            let st = cg.state_ref();
            !cg.is_value_reg_assigned(v.0)
                && st.get_slot(v.0).is_none()
                && (st.acc_has_verified(v.0, st.is_alloca(v.0)) || st.is_accumulator_location(v.0))
        }
        Operand::Const(_) => false,
    };
    // The save/restore idiom is per-target, not per-pointer-size: this helper
    // is arch-agnostic, and hard-coding `pushq %rax` here emitted x86 text
    // into AArch64 and RISC-V assembly, where the assembler rejected it with
    // "unsupported instruction: pushq %rax" (BUG-2026-09-09). Each backend
    // supplies its own flags-neutral sequence and the stack-pointer delta it
    // applies; sp-relative slot references emitted inside the window honour
    // `out.rsp_frame_size`, and frame-pointer-based ones ignore it.
    let mut slot = 0i64;
    if protected {
        slot = cg.emit_acc_save();
        cg.state().out.rsp_frame_size += slot;
    }
    remat(cg);
    if protected {
        cg.state().out.rsp_frame_size -= slot;
        if let Operand::Value(v) = val {
            cg.emit_acc_restore();
            let is_alloca = cg.state_ref().is_alloca(v.0);
            cg.state().park_acc(v.0, is_alloca);
        }
    }
}

pub(super) fn generate_instruction(
    cg: &mut dyn ArchCodegen,
    inst: &Instruction,
    gep_fold_map: &FxHashMap<u32, GepFoldInfo>,
    indexed_gep_map: &FxHashMap<u32, IndexedGepInfo>,
    global_addr_map: &FxHashMap<u32, String>,
    reg_off_sym_map: &FxHashMap<u32, RegOffSym>,
    global_addr_ptr_set: &FxHashSet<u32>,
    dead_global_addrs: &FxHashSet<u32>,
    remat_global_addrs: &FxHashSet<u32>,
    const_addr_vals: &FxHashMap<u32, i64>,
) {
    cg.begin_ir_point();
    // A volatile access must survive the text peepholes (they cannot see the
    // IR's volatility). Its emitted lines are bracketed by markers that the
    // peephole pins; the buffered MachInst path is flushed first so earlier
    // code stays outside the region.
    if matches!(
        inst,
        Instruction::Load { volatile: true, .. } | Instruction::Store { volatile: true, .. }
    ) {
        cg.flush_machinst();
        cg.mark_volatile_access(true);
        generate_instruction_body(
            cg,
            inst,
            gep_fold_map,
            indexed_gep_map,
            global_addr_map,
            reg_off_sym_map,
            global_addr_ptr_set,
            dead_global_addrs,
            remat_global_addrs,
            const_addr_vals,
        );
        cg.flush_machinst();
        cg.mark_volatile_access(false);
    } else {
        generate_instruction_body(
            cg,
            inst,
            gep_fold_map,
            indexed_gep_map,
            global_addr_map,
            reg_off_sym_map,
            global_addr_ptr_set,
            dead_global_addrs,
            remat_global_addrs,
            const_addr_vals,
        );
    }
}

fn generate_instruction_body(
    cg: &mut dyn ArchCodegen,
    inst: &Instruction,
    gep_fold_map: &FxHashMap<u32, GepFoldInfo>,
    indexed_gep_map: &FxHashMap<u32, IndexedGepInfo>,
    global_addr_map: &FxHashMap<u32, String>,
    reg_off_sym_map: &FxHashMap<u32, RegOffSym>,
    global_addr_ptr_set: &FxHashSet<u32>,
    dead_global_addrs: &FxHashSet<u32>,
    remat_global_addrs: &FxHashSet<u32>,
    const_addr_vals: &FxHashMap<u32, i64>,
) {
    // PF-15 deferred narrowing widens: every instruction other than the
    // two self-managing kinds flushes the recorded moves first, so the
    // defer is invisible to all non-matching consumers. A Cast records or
    // flushes inside its emitter (try_record_pending_widen's refusal
    // contract); a Cmp folds the pair into a narrow compare or flushes in
    // its own dispatch arm below — including when MachInst lowers it.
    if !matches!(inst, Instruction::Cmp { .. } | Instruction::Cast { .. }) {
        cg.flush_pending_widen();
    }
    // The direct asm-goto flag branch consumes EFLAGS rather than the loaded
    // boolean. Its stack store remains observable to other program state, but
    // this one-use Load has no machine result to materialize.
    let asm_cc_load_elided = matches!(
        inst,
        Instruction::Load { dest, .. }
            if cg.state_ref().asm_cc_branch_values.contains_key(&dest.0)
    );
    // Captured up front: the destination this instruction defines, so the
    // home-freshness note below cannot be skipped by any early return
    // inside the dispatch arms (the inline-memcpy/memset Call arms return
    // early with the result value already materialised).
    let defined_dest = if asm_cc_load_elided {
        None
    } else {
        inst.dest()
    };
    // Diagnostic ([IRW], env-gated): watch instructions mentioning specific
    // value ids (`CCC_DEBUG_IR_VALS=312,384`), or every instruction
    // (`CCC_DEBUG_IR_VALS=ALL`). Cache the watch list once: the driver
    // cannot change the environment mid-process (same exactness argument
    // as the emit-side tracer family), and this fires per instruction.
    if let Some((all, watch)) = ir_watch() {
        let hit = all || watch.iter().any(|id| Some(*id) == inst.dest().map(|d| d.0)) || {
            let mut h = false;
            inst.for_each_used_value(|id| {
                if watch.contains(&id) {
                    h = true;
                }
            });
            h
        };
        if hit {
            lccc::cli::stderr_line(format_args!("[IRW] {:?}", inst));
        }
    }
    match inst {
        // GNU C nested-function support (static chain / trampoline /
        // non-local goto). x86-only; the trait defaults fail closed on
        // other targets.
        Instruction::GetStaticChain { dest } => {
            cg.emit_get_static_chain(dest);
            clobber_after_call_like(cg);
        }
        Instruction::SetStaticChain { src } => {
            cg.emit_set_static_chain(src);
            clobber_after_call_like(cg);
        }
        Instruction::InitTrampoline {
            buffer,
            chain,
            func,
        } => {
            cg.emit_init_trampoline(buffer, chain, func);
            clobber_after_call_like(cg);
        }
        Instruction::NonlocalGotoSave {
            frame,
            rbp_off,
            rsp_off,
        } => {
            cg.emit_nonlocal_goto_save(frame, *rbp_off, *rsp_off);
            clobber_after_call_like(cg);
        }
        Instruction::NonlocalGoto {
            chain,
            up,
            rbp_off,
            rsp_off,
            label,
        } => {
            cg.emit_nonlocal_goto(chain, *up, *rbp_off, *rsp_off, label);
            clobber_after_call_like(cg);
        }
        Instruction::PgoCounterInc {
            name,
            offset,
            atomic,
        } => {
            if env_flag_set("LCCC_PGO_NOP_COUNTERS") {
                cg.emit_pgo_counter_nop(name, *offset, *atomic);
            } else {
                cg.emit_pgo_counter_inc(name, *offset, *atomic);
            }
        }
        Instruction::Alloca { .. } => {}
        Instruction::Copy { dest, src } => {
            // A copy whose SOURCE is a rematerializable GlobalAddr root
            // forwards the address value (IVSR recurrence init, plain
            // address aliasing). The root has no home by design; rebuild it
            // here instead of going through generate_copy's operand load
            // (which would hit the home-less operand panic). The Copy arm of
            // the remat audit admits exactly this use shape.
            if let Operand::Value(v) = src {
                if remat_global_addrs.contains(&v.0) {
                    let sym = global_addr_map.get(&v.0).expect(
                        "rematerializable GlobalAddr must retain its legal symbol identity",
                    );
                    assert!(
                        cg.emit_rematerialized_global_addr(
                            dest,
                            sym,
                            &Operand::Const(IrConst::I64(0)),
                            false
                        ),
                        "backend accepted GlobalAddr rematerialisation but refused its audited Copy"
                    );
                } else {
                    generate_copy(cg, dest, src);
                }
            } else {
                generate_copy(cg, dest, src);
            }
        }

        Instruction::Load {
            dest,
            ptr,
            ty,
            seg_override,
            // Explicitly discarded, and deliberately so.  Volatility is an IR
            // property, and this is the IR -> machine boundary: by here the
            // optimizer has already refused to eliminate, forward, CSE, hoist
            // or sink the access, and `generate_load` emits exactly one load
            // instruction for every instruction it is handed, so no backend
            // decision can change the access count.  The three places that CAN
            // rewrite an access check the flag themselves before reaching
            // this point -- the memory-reordering barrier predicate above
            // (`Instruction::Load { volatile: true, .. }`), the memcmp fold,
            // and x86 instruction selection, which declines both the volatile
            // load and the split volatile store.
            //
            // Written as `volatile: _` rather than left bound-and-unused on
            // purpose: `src/lib.rs` allows `unused_variables` crate-wide, so a
            // silently dead safety flag is invisible to the build.  See
            // `scripts/check_volatile_destructuring.py`, which fails when a
            // `volatile` destructured from an IR access is not used and this
            // explicit discard is not written instead.
            volatile: _,
        } => {
            if !asm_cc_load_elided {
                generate_load(
                    cg,
                    dest,
                    ptr,
                    *ty,
                    *seg_override,
                    gep_fold_map,
                    indexed_gep_map,
                    global_addr_map,
                    reg_off_sym_map,
                    dead_global_addrs,
                    const_addr_vals,
                );
            }
        }
        Instruction::BinOp {
            dest,
            op,
            lhs,
            rhs,
            ty,
        } => {
            // A rematerializable GlobalAddr has deliberately no home. Rebuild
            // it only at this audited address derivation; every other use shape
            // was rejected before allocation.
            let remat = match (op, lhs, rhs) {
                (IrBinOp::Add, Operand::Value(base), offset)
                    if remat_global_addrs.contains(&base.0) =>
                {
                    global_addr_map.get(&base.0).map(|sym| (sym, offset, false))
                }
                (IrBinOp::Add, offset, Operand::Value(base))
                    if remat_global_addrs.contains(&base.0) =>
                {
                    global_addr_map.get(&base.0).map(|sym| (sym, offset, false))
                }
                (IrBinOp::Sub, Operand::Value(base), offset)
                    if remat_global_addrs.contains(&base.0) =>
                {
                    global_addr_map.get(&base.0).map(|sym| (sym, offset, true))
                }
                _ => None,
            };
            if let Some((sym, offset, subtract)) = remat {
                assert!(
                    cg.emit_rematerialized_global_addr(dest, sym, offset, subtract),
                    "backend accepted GlobalAddr rematerialisation but refused its audited use"
                );
            } else {
                // per_cpu_ptr()-style Add: Cast(GlobalAddr) base (symbol) +
                // register-resident offset. The Cast result IS in
                // global_addr_map (copy edges are followed for same-size
                // non-float casts) but is NOT rematerializable (the remat set
                // only roots original GlobalAddr defs with allowed uses), so
                // the remat path above doesn't fire and emit_binop would
                // strand the dest without a register home (the Cast result is
                // slot-resident) → operand_to_rax ICE
                // (workqueue_prepare_cpu: "value N has no register home").
                // Fold the symbol base + register index into a SIB leaq,
                // mirroring the GEP fold above (commit 804ce8c upstream).
                let mut folded = false;
                if *op == IrBinOp::Add && !ty.is_float() && ty.size() == 8 {
                    for (base, index) in [(lhs, rhs), (rhs, lhs)] {
                        if let (Operand::Value(b), Operand::Value(idx)) = (base, index) {
                            if cg.get_phys_reg_for_value(b.0).is_none() {
                                if let Some(sym) = global_addr_map.get(&b.0) {
                                    if !rip_rel_blocked(cg, sym)
                                        && cg.emit_leaq_sym_index(dest, sym, idx, 0, 0)
                                    {
                                        folded = true;
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                if !folded {
                    cg.emit_binop(dest, *op, lhs, rhs, *ty);
                    if is_wide_int_type(*ty) {
                        cg.state().reg_cache.invalidate_all();
                    }
                }
            }
        }
        Instruction::UnaryOp { dest, op, src, ty } => {
            cg.emit_unaryop(dest, *op, src, *ty);
            if is_wide_int_type(*ty) {
                cg.state().reg_cache.invalidate_all();
            }
        }
        Instruction::Cmp {
            dest,
            op,
            lhs,
            rhs,
            ty,
        } => {
            // PF-15 consume happened at the per-instruction loop head (the
            // only point all lowering paths share). Deferred widens are
            // materialized or folded by the time we get here.
            cg.emit_cmp(dest, *op, lhs, rhs, *ty);
        }
        Instruction::Cast {
            dest,
            src,
            from_ty,
            to_ty,
        } => {
            cg.emit_cast(dest, src, *from_ty, *to_ty);
            if is_wide_int_type(*to_ty) || is_wide_int_type(*from_ty) {
                cg.state().reg_cache.invalidate_all();
            }
        }
        Instruction::GetElementPtr {
            dest, base, offset, ..
        } => {
            if remat_global_addrs.contains(&base.0) {
                let sym = global_addr_map
                    .get(&base.0)
                    .expect("rematerializable GlobalAddr must retain its legal symbol identity");
                assert!(
                    cg.emit_rematerialized_global_addr(dest, sym, offset, false),
                    "backend accepted GlobalAddr rematerialisation but refused its audited GEP"
                );
            } else {
                if let Operand::Value(off_val) = offset {
                    cg.state()
                        .gep_base_offset
                        .insert(dest.0, (base.0, off_val.0));
                }
                // per_cpu()-style GEP: GlobalAddr base (symbol) + register
                // offset. The GlobalAddr base has no register home (it is
                // materialised to a slot), so the default emit_gep's
                // register-offset path strands the dest and the consumer
                // hits the operand_to_rax "no register home" ICE
                // (workqueue_prepare_cpu / cpu_to_node). Fold the symbol
                // base into a SIB leaq directly, mirroring
                // emit_load_indexed_sym_impl but emitting `leaq` (address
                // compute) instead of `movq` (load).
                let mut folded = false;
                if let Operand::Value(off_val) = offset {
                    if cg.get_phys_reg_for_value(base.0).is_none() {
                        if let Some(sym) = global_addr_map.get(&base.0) {
                            if !rip_rel_blocked(cg, sym)
                                && cg.emit_leaq_sym_index(dest, sym, off_val, 0, 0)
                            {
                                folded = true;
                            }
                        }
                    }
                }
                if !folded {
                    cg.emit_gep(dest, base, offset);
                }
            }
        }
        Instruction::GlobalAddr { dest, name } => {
            // Defence in depth: the block loop already skipped dead addrs.
            let is_dead = dead_global_addrs.contains(&dest.0);
            if !is_dead {
                if cg.state_ref().tls_symbols.contains(name.as_str()) {
                    cg.emit_tls_global_addr(dest, name);
                } else if cg.state_ref().absolute_symbols.contains(name.as_str())
                    || (cg.state_ref().code_model_kernel && !global_addr_ptr_set.contains(&dest.0))
                {
                    cg.emit_global_addr_absolute(dest, name);
                } else {
                    cg.emit_global_addr(dest, name);
                }
            }
        }
        Instruction::Select {
            dest,
            cond,
            true_val,
            false_val,
            ty,
        } => {
            cg.emit_select(dest, cond, true_val, false_val, *ty);
        }
        Instruction::LabelAddr { dest, label } => {
            cg.emit_label_addr(dest, &label.as_label());
        }

        Instruction::Store {
            val,
            ptr,
            ty,
            seg_override,
            ..
        } => {
            generate_store(
                cg,
                val,
                ptr,
                *ty,
                *seg_override,
                gep_fold_map,
                indexed_gep_map,
                global_addr_map,
                reg_off_sym_map,
                dead_global_addrs,
                const_addr_vals,
            );
            clobber_after_call_like(cg);
        }
        Instruction::DynAlloca {
            dest,
            size,
            align,
            vla_span: _,
        } => {
            cg.emit_dyn_alloca(dest, size, *align);
            cg.state().protected_slot_values.insert(dest.0);
            clobber_after_call_like(cg);
        }
        Instruction::Call { func, info } => {
            // Inline fixed-size memcpy and memmove (the latter through the
            // backend's overlap-safe expansion).  __memcpy_chk /
            // __memmove_chk are inlined only when destlen covers n.
            // GATE ON BACKEND SUPPORT: the trait default of
            // emit_inline_memcpy_call is an EMPTY body.
            let inline_len = if cg.supports_inline_memcpy_call() {
                inline_memcpy_len(func.as_str(), info)
            } else {
                None
            };
            if let Some(size) = inline_len {
                // memcpy / memmove (and their __*_chk spellings) return
                // dest.  The backend stores it (it must be captured before
                // the expansion clobbers the operand registers); an unused
                // result is not materialised.
                let result = info.dest.filter(|d| call_result_is_used(cg, d));
                if is_memmove_libcall(func.as_str()) {
                    cg.emit_inline_memmove_call(
                        &info.args[0],
                        &info.args[1],
                        size,
                        result.as_ref(),
                    );
                } else {
                    cg.emit_inline_memcpy_call(&info.args[0], &info.args[1], size, result.as_ref());
                }
                clobber_after_call_like(cg);
                if let Some(d) = defined_dest {
                    cg.note_dest_defined(&d);
                }
                return;
            }
            // Fixed-size memset / __memset_chk: the backend decides per CPU
            // tuning row (X86Tune::memset_strategy) whether straight-line
            // stores, a vector loop or `rep stosb` beat the libc call; it
            // answers None for sizes above the L3-derived libcall bound.
            if let Some(size) = cg.inline_memset_len(func.as_str(), info) {
                let result = info.dest.filter(|d| call_result_is_used(cg, d));
                cg.emit_inline_memset_call(&info.args[0], &info.args[1], size, result.as_ref());
                clobber_after_call_like(cg);
                if let Some(d) = defined_dest {
                    cg.note_dest_defined(&d);
                }
                return;
            }
            // Sibling call (TODO-3 / §5b): arm when the driver's block-tail
            // hint matches this site; the backend applies its own ABI
            // refusals (zero stack arguments, non-variadic, not sret).
            if cg.state().sibcall_hint.is_some() {
                cg.arm_sibcall_candidate(info);
            }
            cg.emit_call(
                &info.args,
                &info.arg_types,
                Some(func),
                None,
                info.dest,
                info.return_type,
                info.is_variadic,
                info.num_fixed_args,
                &info.struct_arg_sizes,
                &info.struct_arg_aligns,
                &info.struct_arg_classes,
                &info.struct_arg_fp_agg_classes,
                &info.struct_arg_is_f128_sse,
                info.is_sret,
                info.calling_convention,
                info.is_fastcall,
                info.regparm,
                &info.ret_eightbyte_classes,
                info.ret_is_f128_sse,
                info.ret_is_vector128,
            );
            clobber_after_call_like(cg);
        }
        Instruction::CallIndirect { func_ptr, info } => {
            // Sibling call (TODO-3 / §5b): arm when the driver's block-tail
            // hint matches this site; the backend applies its own ABI
            // refusals (zero stack arguments, non-variadic, not sret).
            if cg.state().sibcall_hint.is_some() {
                cg.arm_sibcall_candidate(info);
            }
            cg.emit_call(
                &info.args,
                &info.arg_types,
                None,
                Some(func_ptr),
                info.dest,
                info.return_type,
                info.is_variadic,
                info.num_fixed_args,
                &info.struct_arg_sizes,
                &info.struct_arg_aligns,
                &info.struct_arg_classes,
                &info.struct_arg_fp_agg_classes,
                &info.struct_arg_is_f128_sse,
                info.is_sret,
                info.calling_convention,
                info.is_fastcall,
                info.regparm,
                &info.ret_eightbyte_classes,
                info.ret_is_f128_sse,
                info.ret_is_vector128,
            );
            clobber_after_call_like(cg);
        }
        Instruction::Memcpy { dest, src, size } => {
            cg.emit_memcpy(dest, src, *size);
            clobber_after_call_like(cg);
        }
        Instruction::VaArg {
            dest,
            va_list_ptr,
            result_ty,
        } => {
            // A 128-bit va_arg result is definitionally a 128-bit value:
            // without this marker, later pair loads via operand_to_x0_x1
            // and friends would read only the low 8 bytes and zero-extend
            // (the is_i128_value fast path would never fire).
            if is_i128_type(*result_ty) {
                cg.state().i128_values.insert(dest.0);
            }
            cg.emit_va_arg(dest, va_list_ptr, *result_ty);
            clobber_after_call_like(cg);
        }
        Instruction::VaStart { va_list_ptr } => {
            cg.emit_va_start(va_list_ptr);
            clobber_after_call_like(cg);
        }
        Instruction::VaEnd { va_list_ptr } => {
            cg.emit_va_end(va_list_ptr);
            clobber_after_call_like(cg);
        }
        Instruction::VaCopy { dest_ptr, src_ptr } => {
            cg.emit_va_copy(dest_ptr, src_ptr);
            clobber_after_call_like(cg);
        }
        Instruction::VaArgStruct {
            dest_ptr,
            va_list_ptr,
            size,
            align,
            eightbyte_classes,
            fp_agg_class,
        } => {
            match fp_agg_class.and_then(|class| class.hfa()) {
                Some((member_size, count)) => {
                    cg.emit_va_arg_hfa(dest_ptr, va_list_ptr, *size, *align, member_size, count)
                }
                None => cg.emit_va_arg_struct_ex(
                    dest_ptr,
                    va_list_ptr,
                    *size,
                    *align,
                    eightbyte_classes,
                ),
            }
            clobber_after_call_like(cg);
        }
        Instruction::AtomicRmw {
            dest,
            op,
            ptr,
            val,
            ty,
            ordering,
        } => {
            cg.emit_atomic_rmw(dest, *op, ptr, val, *ty, *ordering);
            clobber_after_call_like(cg);
        }
        Instruction::AtomicInc {
            ptr,
            offset,
            ty,
            ordering,
        } => {
            cg.emit_atomic_inc(ptr, *offset, *ty, *ordering);
            clobber_after_call_like(cg);
        }
        Instruction::AtomicCmpxchg {
            dest,
            ptr,
            expected,
            desired,
            ty,
            success_ordering,
            failure_ordering,
            returns_bool,
        } => {
            cg.emit_atomic_cmpxchg(
                dest,
                ptr,
                expected,
                desired,
                *ty,
                *success_ordering,
                *failure_ordering,
                *returns_bool,
            );
            clobber_after_call_like(cg);
        }
        Instruction::AtomicLoad {
            dest,
            ptr,
            ty,
            ordering,
        } => {
            cg.emit_atomic_load(dest, ptr, *ty, *ordering);
            clobber_after_call_like(cg);
        }
        Instruction::AtomicStore {
            ptr,
            val,
            ty,
            ordering,
        } => {
            cg.emit_atomic_store(ptr, val, *ty, *ordering);
            clobber_after_call_like(cg);
        }
        Instruction::Fence { ordering } => {
            cg.emit_fence(*ordering);
            clobber_after_call_like(cg);
        }
        Instruction::Phi { .. } => { /* resolved before codegen */ }
        Instruction::GetReturnF64Second { dest } => {
            cg.emit_get_return_f64_second(dest);
            clobber_after_call_like(cg);
        }
        Instruction::SetReturnF64Second { src } => {
            cg.emit_set_return_f64_second(src);
            clobber_after_call_like(cg);
        }
        Instruction::GetReturnF32Second { dest } => {
            cg.emit_get_return_f32_second(dest);
            clobber_after_call_like(cg);
        }
        Instruction::SetReturnF32Second { src } => {
            cg.emit_set_return_f32_second(src);
            clobber_after_call_like(cg);
        }
        Instruction::GetReturnF128Second { dest } => {
            cg.emit_get_return_f128_second(dest);
            clobber_after_call_like(cg);
        }
        Instruction::SetReturnF128Second { src } => {
            cg.emit_set_return_f128_second(src);
            clobber_after_call_like(cg);
        }
        Instruction::InlineAsm {
            template,
            outputs,
            inputs,
            clobbers,
            operand_types,
            goto_labels,
            input_symbols,
            seg_overrides,
        } => {
            cg.emit_inline_asm_with_segs(
                template,
                outputs,
                inputs,
                clobbers,
                operand_types,
                goto_labels,
                input_symbols,
                seg_overrides,
            );
            clobber_after_call_like(cg);
        }
        Instruction::Intrinsic {
            dest,
            op,
            dest_ptr,
            args,
        } => {
            // Intrinsics are the PRODUCERS of the vector-peephole state, not
            // clobberers of it: the individual emitters flush the pending
            // vector store and invalidate the peephole at their START, and a
            // scalar-in-XMM result producer (FixedDistance*, VecHorizontalAdd*)
            // records itself in `direct_fp_result` at its END for the return
            // path to consume. Running clobber_after_call_like() here cleared
            // direct_fp_result right after it was set, so the F32/F64 result
            // was re-materialised from its never-written home slot (the
            // FixedDistance SLP kernels returned 0).
            cg.emit_intrinsic(dest, op, dest_ptr, args);
            cg.state().reg_cache.invalidate_all();
        }
        Instruction::StackSave { dest } => {
            cg.emit_stack_save(dest);
            clobber_after_call_like(cg);
        }
        Instruction::StackRestore { ptr } => {
            cg.emit_stack_restore(ptr);
            clobber_after_call_like(cg);
        }
        Instruction::ParamRef {
            dest,
            param_idx,
            ty,
        } => {
            cg.emit_param_ref(dest, *param_idx, *ty);
            clobber_after_call_like(cg);
        }
    }

    // Home-register freshness bookkeeping (see ArchCodegen::note_dest_defined).
    // Runs on EVERY dispatch path: the accumulator emitters reuse operand
    // registers in place for derived values, so each definition evicts every
    // OTHER value sharing that destination's home register.
    if let Some(dest) = defined_dest {
        cg.note_dest_defined(&dest);
    }
}

fn generate_copy(cg: &mut dyn ArchCodegen, dest: &Value, src: &Operand) {
    // Alloca source: materialize the ADDRESS, not a load from the slot.
    if let Operand::Value(src_val) = src {
        if cg.state_ref().is_alloca(src_val.0) {
            if let Some(addr) = cg.state_ref().resolve_slot_addr(src_val.0) {
                match addr {
                    crate::backend::state::SlotAddr::OverAligned(slot, id) => {
                        cg.emit_alloca_aligned_addr_to_acc(slot, id);
                    }
                    crate::backend::state::SlotAddr::Direct(slot) => {
                        cg.emit_gep_direct_const(slot, 0);
                    }
                    crate::backend::state::SlotAddr::Indirect(_) => {
                        unreachable!("alloca address cannot use an indirect slot");
                    }
                    crate::backend::state::SlotAddr::Reg(reg) => cg.emit_reg_to_acc(reg),
                }
                cg.state().park_acc(src_val.0, true);
                cg.emit_store_result(dest);
                return;
            }
        }
    }

    // Same-slot elision is valid ONLY when neither side is register-resident.
    if let Operand::Value(src_val) = src {
        if !cg.is_value_reg_assigned(dest.0) && !cg.is_value_reg_assigned(src_val.0) {
            let dest_slot = cg.state_ref().get_slot(dest.0);
            let src_slot = cg.state_ref().get_slot(src_val.0);
            if let (Some(ds), Some(ss)) = (dest_slot, src_slot) {
                if ds.0 == ss.0 {
                    if cg.state_ref().acc_has_verified(src_val.0, false) {
                        cg.state().park_acc(dest.0, false);
                    }
                    return;
                }
            }
        }
    }

    let is_i128_copy = match src {
        Operand::Value(v) => cg.state_ref().is_i128_value(v.0),
        Operand::Const(IrConst::I128(_)) => true,
        _ => false,
    };
    if is_i128_copy {
        cg.state().i128_values.insert(dest.0);
        cg.emit_copy_i128(dest, src);
        cg.state().reg_cache.invalidate_all();
        return;
    }

    let is_wide = match src {
        Operand::Value(v) => cg.state_ref().is_wide_value(v.0),
        Operand::Const(IrConst::F64(_) | IrConst::D64(_)) => {
            crate::common::types::target_is_32bit()
        }
        Operand::Const(IrConst::I64(val)) => {
            crate::common::types::target_is_32bit()
                && (*val < i32::MIN as i64 || *val > u32::MAX as i64)
        }
        _ => false,
    };
    if is_wide {
        cg.state().wide_values.insert(dest.0);
    }
    cg.emit_copy_value(dest, src);
}

/// Integer view of an IR constant for address-constant tracking.
fn ir_const_as_i64(c: &IrConst) -> Option<i64> {
    match c {
        IrConst::I8(v) => Some(*v as i64),
        IrConst::I16(v) => Some(*v as i64),
        IrConst::I32(v) => Some(*v as i64),
        IrConst::I64(v) => Some(*v),
        IrConst::Zero => Some(0),
        _ => None,
    }
}

fn generate_load(
    cg: &mut dyn ArchCodegen,
    dest: &Value,
    ptr: &Value,
    ty: IrType,
    seg_override: AddressSpace,
    gep_fold_map: &FxHashMap<u32, GepFoldInfo>,
    indexed_gep_map: &FxHashMap<u32, IndexedGepInfo>,
    global_addr_map: &FxHashMap<u32, String>,
    reg_off_sym_map: &FxHashMap<u32, RegOffSym>,
    dead_global_addrs: &FxHashSet<u32>,
    const_addr_vals: &FxHashMap<u32, i64>,
) {
    if seg_override != AddressSpace::Default {
        if let Some(sym) = global_addr_map.get(&ptr.0) {
            if !rip_rel_blocked(cg, sym) {
                cg.emit_seg_load_symbol(dest, sym, ty, seg_override);
                return;
            }
        }
        // Constant offset (glibc TLS macros): direct one-instruction form.
        if let Some(&addr) = const_addr_vals.get(&ptr.0) {
            if cg.emit_seg_load_const_addr(dest, addr, ty, seg_override) {
                return;
            }
        }
        // Segment indexed fold: `seg:disp(base,idx,scale)` / `seg:sym(,idx,scale)`.
        // Same guard as the generic fold so the skip and emit decisions agree.
        if let Some(info) = indexed_gep_map.get(&ptr.0) {
            if seg_indexed_fold_ty(ty)
                && can_indexed_addr_fold(cg, info, global_addr_map, reg_off_sym_map, ptr.0, None)
            {
                if cg.emit_seg_load_indexed(dest, info, ty, seg_override) {
                    return;
                }
                if let Some(sym) = global_addr_map.get(&info.base.0) {
                    if !rip_rel_blocked(cg, sym)
                        && cg.emit_seg_load_indexed_sym(dest, sym, info, ty, seg_override)
                    {
                        return;
                    }
                }
            }
        }
        // If the GlobalAddr/GEP was skipped as dead, rematerialize first.
        // Constant GEP offset on the segment pointer: fold the displacement
        // into the `%gs:`/`%fs:` operand (`movq %gs:8(%rax), %rax`) instead of
        // materialising base+offset into %rcx first.
        //
        // `can_const_addr_fold` is the same gate the GEP-skip used: it is true
        // exactly when the producer was dropped and the base's live interval
        // was extended to this point, which is what makes re-reading the base
        // register here sound. When it is false the GEP was materialised
        // normally and `rematerialize_const_addr` below is a no-op.
        if let Some(info) = gep_fold_map.get(&ptr.0) {
            // 16-byte types take the same fold: the backend answers false
            // when the shape is not expressible, and the generic segment
            // load below is exact either way. Refusing wide types here used
            // to cost one `leaq` per element on per-CPU aggregate arrays.
            if can_const_addr_fold(cg, info)
                && cg.emit_seg_load_with_const_offset(
                    dest,
                    &info.base,
                    info.offset,
                    ty,
                    seg_override,
                )
            {
                return;
            }
            rematerialize_const_addr(cg, ptr, info);
        } else if let Some(info) = indexed_gep_map.get(&ptr.0) {
            rematerialize_skipped_indexed(cg, ptr, info);
        }
        cg.emit_seg_load(dest, ptr, ty, seg_override);
        return;
    }
    // PF-TLS-1: a Local-Exec `__thread` access folds into ONE instruction
    // (`movX %fs:sym@TPOFF+N, %dst`) instead of the two-instruction base
    // materialization plus the access. Tried before the RIP-relative global
    // fold because a TLS symbol is never RIP-addressable; the helper answers
    // false for every non-TLS, PIC or non-local symbol, so the ladder below
    // is untouched for everything else.
    if cg.try_emit_tls_direct_load(dest, ptr, 0, ty) {
        return;
    }
    if cg.supports_global_addr_fold() && is_foldable_mem_ty(ty) {
        if let Some(sym) = global_addr_map.get(&ptr.0) {
            if !rip_rel_blocked(cg, sym) {
                cg.emit_global_load_rip_rel(dest, sym, ty);
                return;
            }
        }
    }
    if let Some(gep_info) = gep_fold_map.get(&ptr.0) {
        if !is_wide_int_type(ty) && can_const_addr_fold(cg, gep_info) {
            // TLS arrays: `tls_array[CONST]` folds the same way, with the
            // constant offset carried by the TPOFF relocation's addend.
            if cg.try_emit_tls_direct_load(dest, &gep_info.base, gep_info.offset, ty) {
                return;
            }
            cg.emit_load_with_const_offset(dest, &gep_info.base, gep_info.offset, ty);
            return;
        }
        rematerialize_const_addr(cg, ptr, gep_info);
    }
    if let Some(info) = indexed_gep_map.get(&ptr.0) {
        if !is_wide_int_type(ty)
            && can_indexed_addr_fold(cg, info, global_addr_map, reg_off_sym_map, ptr.0, None)
        {
            // Register-offset symbol form — ONLY when the base `Add` was
            // deadened, i.e. when every one of its uses is a fold taking
            // this arm (the deadening pass proved exactly that; the base is
            // therefore never materialised, and the register-base arm below
            // must never read its home).  A live `Add` keeps the plain
            // register-base form: reading the symbol through its offset
            // register would extend that register's live range for no
            // instruction saved (measured: RA-01's probe body is 87 either
            // way, and the aggressive dispatch only added pressure).
            if let Some(ro) = reg_off_sym_map.get(&info.base.0) {
                if dead_global_addrs.contains(&info.base.0) {
                    if reg_off_sym_fold_ok(cg, ro, info)
                        && cg.emit_load_indexed_sym_reg_base(
                            dest,
                            &ro.sym,
                            &ro.off,
                            &info.index,
                            info.shift,
                            info.disp,
                            ty,
                        )
                    {
                        return;
                    }
                    // Dynamic refusal (freshness): rebuild the address and
                    // take the generic tail. The paths below would read the
                    // deadened `Add`'s never-written home.
                    rematerialize_dead_reg_off_add(cg, &info.base, ro);
                    rematerialize_skipped_indexed(cg, ptr, info);
                    cg.emit_load(dest, ptr, ty);
                    return;
                }
            }
            if cg.emit_load_indexed(dest, &info.base, &info.index, info.shift, info.disp, ty) {
                return;
            }
            // Symbol-base form: the GlobalAddr base has no register home.
            if let Some(sym) = global_addr_map.get(&info.base.0) {
                if !rip_rel_blocked(cg, sym)
                    && cg.emit_load_indexed_sym(dest, sym, &info.index, info.shift, info.disp, ty)
                {
                    return;
                }
            }
        }
        rematerialize_skipped_indexed(cg, ptr, info);
    }
    cg.emit_load(dest, ptr, ty);
    if is_wide_int_type(ty) {
        cg.state().reg_cache.invalidate_all();
    }
}

fn generate_store(
    cg: &mut dyn ArchCodegen,
    val: &Operand,
    ptr: &Value,
    ty: IrType,
    seg_override: AddressSpace,
    gep_fold_map: &FxHashMap<u32, GepFoldInfo>,
    indexed_gep_map: &FxHashMap<u32, IndexedGepInfo>,
    global_addr_map: &FxHashMap<u32, String>,
    reg_off_sym_map: &FxHashMap<u32, RegOffSym>,
    dead_global_addrs: &FxHashSet<u32>,
    const_addr_vals: &FxHashMap<u32, i64>,
) {
    if seg_override != AddressSpace::Default {
        if let Some(sym) = global_addr_map.get(&ptr.0) {
            if !rip_rel_blocked(cg, sym) {
                cg.emit_seg_store_symbol(val, sym, ty, seg_override);
                return;
            }
        }
        // Constant offset (glibc THREAD_SETMEM): direct one-instruction form.
        if let Some(&addr) = const_addr_vals.get(&ptr.0) {
            if cg.emit_seg_store_const_addr(val, addr, ty, seg_override) {
                return;
            }
        }
        if let Some(gep_info) = gep_fold_map.get(&ptr.0) {
            if seg_fold_base_in_register(gep_info, global_addr_map, const_addr_vals)
                && can_seg_const_addr_fold(cg, gep_info)
                && cg.emit_seg_store_with_const_offset(
                    val,
                    &gep_info.base,
                    gep_info.offset,
                    ty,
                    seg_override,
                )
            {
                return;
            }
        }
        if let Some(info) = indexed_gep_map.get(&ptr.0) {
            if seg_indexed_fold_ty(ty)
                && can_indexed_addr_fold(cg, info, global_addr_map, reg_off_sym_map, ptr.0, None)
            {
                if cg.emit_seg_store_indexed(val, info, ty, seg_override) {
                    return;
                }
                if let Some(sym) = global_addr_map.get(&info.base.0) {
                    if !rip_rel_blocked(cg, sym)
                        && cg.emit_seg_store_indexed_sym(val, sym, info, ty, seg_override)
                    {
                        return;
                    }
                }
            }
        }
        if let Some(info) = gep_fold_map.get(&ptr.0) {
            remat_indexed_acc_safe(cg, val, |cg| rematerialize_const_addr(cg, ptr, info));
        } else if let Some(info) = indexed_gep_map.get(&ptr.0) {
            remat_indexed_acc_safe(cg, val, |cg| rematerialize_skipped_indexed(cg, ptr, info));
        }
        cg.emit_seg_store(val, ptr, ty, seg_override);
        return;
    }
    // PF-TLS-1, store side: see the load ladder above for the legality rule.
    if cg.try_emit_tls_direct_store(val, ptr, 0, ty) {
        return;
    }
    if cg.supports_global_addr_fold() && is_foldable_mem_ty(ty) {
        if let Some(sym) = global_addr_map.get(&ptr.0) {
            if !rip_rel_blocked(cg, sym) {
                cg.emit_global_store_rip_rel(val, sym, ty);
                return;
            }
        }
    }
    if let Some(gep_info) = gep_fold_map.get(&ptr.0) {
        if !is_wide_int_type(ty) && can_const_addr_fold(cg, gep_info) {
            if cg.try_emit_tls_direct_store(val, &gep_info.base, gep_info.offset, ty) {
                return;
            }
            cg.emit_store_with_const_offset(val, &gep_info.base, gep_info.offset, ty);
            return;
        }
        remat_indexed_acc_safe(cg, val, |cg| rematerialize_const_addr(cg, ptr, gep_info));
    }
    if let Some(info) = indexed_gep_map.get(&ptr.0) {
        if !is_wide_int_type(ty)
            && can_indexed_addr_fold(cg, info, global_addr_map, reg_off_sym_map, ptr.0, None)
        {
            // Register-offset symbol form, deadened-`Add` only (see
            // generate_load).
            if let Some(ro) = reg_off_sym_map.get(&info.base.0) {
                if dead_global_addrs.contains(&info.base.0) {
                    if reg_off_sym_fold_ok(cg, ro, info)
                        && cg.emit_store_indexed_sym_reg_base(
                            val,
                            &ro.sym,
                            &ro.off,
                            &info.index,
                            info.shift,
                            info.disp,
                            ty,
                        )
                    {
                        return;
                    }
                    // Dynamic refusal (freshness): rebuild the address and
                    // take the generic tail (see generate_load).
                    rematerialize_dead_reg_off_add(cg, &info.base, ro);
                    remat_indexed_acc_safe(cg, val, |cg| {
                        rematerialize_skipped_indexed(cg, ptr, info)
                    });
                    cg.emit_store(val, ptr, ty);
                    return;
                }
            }
            if cg.emit_store_indexed(val, &info.base, &info.index, info.shift, info.disp, ty) {
                return;
            }
            // Symbol-base form: the GlobalAddr base has no register home.
            if let Some(sym) = global_addr_map.get(&info.base.0) {
                if !rip_rel_blocked(cg, sym)
                    && cg.emit_store_indexed_sym(val, sym, &info.index, info.shift, info.disp, ty)
                {
                    return;
                }
            }
        }
        remat_indexed_acc_safe(cg, val, |cg| rematerialize_skipped_indexed(cg, ptr, info));
    }
    cg.emit_store(val, ptr, ty);
}

/// The `CCC_DEBUG_IR_VALS` watch configuration, cached once (the driver
/// cannot change the environment mid-process — same exactness argument as
/// the emit-side tracer family). `Some((all, ids))`: `all` is the `ALL`
/// watch-everything form; `ids` are the individually watched value ids.
fn ir_watch() -> Option<(bool, crate::common::fx_hash::FxHashSet<u32>)> {
    static WATCH: std::sync::LazyLock<Option<(bool, crate::common::fx_hash::FxHashSet<u32>)>> =
        std::sync::LazyLock::new(|| {
            let raw = std::env::var("CCC_DEBUG_IR_VALS").ok()?;
            let mut all = false;
            let mut set = crate::common::fx_hash::FxHashSet::default();
            for part in raw.split(',') {
                if part.trim().eq_ignore_ascii_case("all") {
                    all = true;
                } else if let Ok(id) = part.trim().parse::<u32>() {
                    set.insert(id);
                }
            }
            if all || !set.is_empty() {
                Some((all, set))
            } else {
                None
            }
        });
    WATCH.clone()
}

fn generate_terminator(
    cg: &mut dyn ArchCodegen,
    term: &Terminator,
    frame_size: i64,
    block_label: u32,
) {
    cg.begin_ir_point();
    // PF-15: a terminator ends the compare's adjacency window — flush any
    // deferred widening moves before control flow leaves the block.
    cg.flush_pending_widen();
    // Diagnostic ([IRW], env-gated): watch terminators mentioning the watched
    // value ids. Terminators bypass generate_instruction, so the
    // instruction-side watcher never sees them — the acpi_pci_irq_lookup
    // triage needed exactly this (the refusing Switch operand never printed).
    if let Some((all, watch)) = ir_watch() {
        let hit = all || term.used_values().iter().any(|id| watch.contains(&id));
        if hit {
            lccc::cli::stderr_line(format_args!("[IRW-term] {:?}", term));
        }
    }
    match term {
        Terminator::Return(val) => {
            cg.emit_return(val.as_ref(), frame_size);
            cg.set_home_fallthrough(false);
        }
        Terminator::Branch(label) => {
            cg.emit_branch_to_block(*label);
            cg.record_branch_edge(*label);
            cg.set_home_fallthrough(false);
        }
        Terminator::CondBranch {
            cond,
            true_label,
            false_label,
        } => {
            crate::pgo::set_cond_fallthrough(crate::pgo::cond_fallthrough(block_label));
            cg.emit_cond_branch_blocks(cond, *true_label, *false_label);
            // Both exits leave the register state unchanged (a flags test
            // writes no GP home): the same state flows into each edge.
            cg.record_branch_edge(*true_label);
            cg.record_branch_edge(*false_label);
            // The fallthrough edge is ARCHITECTURAL, not a courtesy: the
            // emitted shape is `jcc <true>; jmp <false>` (possibly inverted),
            // so the next emitted block is entered by physical fallthrough
            // ONLY when it is one of the two targets. Unconditionally
            // claiming fallthrough let the pre-branch state leak into an
            // unrelated successor's entry join (kernel acpi_pci_irq_lookup:
            // `CondBranch ->52/:55` followed by a `Branch ->56` block made
            // the join of 56 — reachable from 52/55 only through other
            // edges — absorb a clobbered state that belongs to no path
            // into 56, and the refinement refused the loop phi's switch
            // operand). When the next block IS a target, the flag is
            // load-bearing: it is the jcc's physical fallthrough.
            let falls_into_next = cg
                .state_ref()
                .next_block_label
                .is_some_and(|next| next == *true_label || next == *false_label);
            cg.set_home_fallthrough(falls_into_next);
            crate::pgo::set_cond_fallthrough(None);
        }
        Terminator::IndirectBranch { target, .. } => {
            cg.emit_indirect_branch(target);
            // Computed Goto: every label is a potential target.
            cg.poison_home_write_state();
            cg.set_home_fallthrough(false);
        }
        Terminator::Switch {
            val,
            cases,
            default,
            ty,
        } => {
            crate::pgo::set_switch_hint(crate::pgo::switch_hint(block_label));
            cg.emit_switch(val, cases, default, *ty);
            // The dispatcher's register effects are already reflected in
            // the state; every case edge carries that same state.
            for (_, target) in cases {
                cg.record_branch_edge(*target);
            }
            cg.record_branch_edge(*default);
            cg.set_home_fallthrough(false);
        }
        Terminator::Unreachable | Terminator::Trap => {
            cg.emit_unreachable();
            cg.set_home_fallthrough(false);
        }
    }
}

pub fn is_i128_type(ty: IrType) -> bool {
    matches!(ty, IrType::I128 | IrType::U128)
}

/// Wide = needs register-pair ops. Only I128/U128. i686 I64 is handled by
/// the i686 overrides; including it here would disable GEP folding / fused
/// branches on everyday widened I32 arithmetic.
pub fn is_wide_int_type(ty: IrType) -> bool {
    matches!(ty, IrType::I128 | IrType::U128)
}

/// Collect single-definition ≤32-bit SSA values whose 32-bit representation is
/// provably non-negative (bit 31 == 0) and written by a 32-bit-zero-extending
/// producer on x86-64 / AArch64.
///
/// For any value in this set, zero-extension from 32 to 64 bits equals
/// sign-extension from 32 to 64 bits.
pub(crate) fn collect_bitop_nonneg_values(func: &IrFunction) -> FxHashSet<u32> {
    let mut def_counts: FxHashMap<u32, u32> = FxHashMap::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Some(d) = inst.dest() {
                *def_counts.entry(d.0).or_insert(0) += 1;
            }
        }
    }
    let op_nonneg_i32 = |op: &Operand, set: &FxHashSet<u32>| -> bool {
        match op {
            Operand::Const(c) => c.to_i64().is_some_and(|v| (v as i32) >= 0),
            Operand::Value(v) => set.contains(&v.0),
        }
    };
    // A value becomes known at most once. Revisit only its consumers rather
    // than rescanning every block with an arbitrary iteration cap. Flat linked
    // use lists avoid one heap allocation per SSA value in long copy chains.
    let mut candidates = Vec::new();
    let mut heads: FxHashMap<u32, usize> = FxHashMap::default();
    let mut edges: Vec<(usize, Option<usize>)> = Vec::new();
    for block in &func.blocks {
        for inst in &block.instructions {
            let Some(dest) = inst.dest() else { continue };
            if def_counts.get(&dest.0) != Some(&1)
                || !matches!(
                    inst,
                    Instruction::UnaryOp { .. }
                        | Instruction::Cast { .. }
                        | Instruction::Copy { .. }
                        | Instruction::BinOp {
                            ty: IrType::I32 | IrType::U32,
                            ..
                        }
                        | Instruction::Select {
                            ty: IrType::I32 | IrType::U32,
                            ..
                        }
                )
            {
                continue;
            }
            let index = candidates.len();
            candidates.push((inst, dest));
            inst.for_each_used_value(|source| {
                let edge = edges.len();
                let previous = heads.insert(source, edge);
                edges.push((index, previous));
            });
        }
    }
    let mut nonneg = crate::passes::integer_bounds::nonneg_i32_values(func);
    let mut worklist: Vec<usize> = (0..candidates.len()).rev().collect();
    while let Some(index) = worklist.pop() {
        let (inst, dest) = candidates[index];
        if nonneg.contains(&dest.0) {
            continue;
        }
        let is_nonneg = match inst {
            Instruction::UnaryOp { op, ty, .. } => {
                matches!(
                    op,
                    crate::ir::reexports::IrUnaryOp::Clz
                        | crate::ir::reexports::IrUnaryOp::ClzNonZero
                        | crate::ir::reexports::IrUnaryOp::Ctz
                        | crate::ir::reexports::IrUnaryOp::CtzNonZero
                        | crate::ir::reexports::IrUnaryOp::Popcount
                ) && !ty.is_float()
                    && ty.size() <= 4
            }
            Instruction::Cast {
                src: Operand::Value(sv),
                from_ty,
                to_ty,
                ..
            } => {
                matches!(to_ty, IrType::I32 | IrType::U32)
                    && (matches!(from_ty, IrType::U8 | IrType::U16)
                        || (matches!(from_ty, IrType::I32 | IrType::U32) && nonneg.contains(&sv.0)))
            }
            Instruction::Copy {
                src: Operand::Value(sv),
                ..
            } => nonneg.contains(&sv.0),
            Instruction::BinOp {
                op, lhs, rhs, ty, ..
            } if matches!(ty, IrType::I32 | IrType::U32) => match op {
                IrBinOp::And => op_nonneg_i32(lhs, &nonneg) || op_nonneg_i32(rhs, &nonneg),
                IrBinOp::Or | IrBinOp::Xor => {
                    op_nonneg_i32(lhs, &nonneg) && op_nonneg_i32(rhs, &nonneg)
                }
                IrBinOp::LShr => match rhs {
                    Operand::Const(c) => c.to_i64().is_some_and(|k| {
                        (1..32).contains(&k) || (k == 0 && op_nonneg_i32(lhs, &nonneg))
                    }),
                    _ => false,
                },
                IrBinOp::AShr | IrBinOp::UDiv | IrBinOp::URem => op_nonneg_i32(lhs, &nonneg),
                _ => false,
            },
            Instruction::Select {
                true_val,
                false_val,
                ty,
                ..
            } if matches!(ty, IrType::I32 | IrType::U32) => {
                op_nonneg_i32(true_val, &nonneg) && op_nonneg_i32(false_val, &nonneg)
            }
            _ => false,
        };

        if is_nonneg {
            nonneg.insert(dest.0);
            let mut edge = heads.get(&dest.0).copied();
            while let Some(index) = edge {
                let (user, previous) = edges[index];
                worklist.push(user);
                edge = previous;
            }
        }
    }
    nonneg
}

pub use super::stack_layout::{
    ParamAllocaIndex, calculate_stack_space_common, collect_inline_asm_callee_saved,
    collect_inline_asm_callee_saved_with_generic, filter_available_regs,
    leaves_through_nonlocal_goto, run_regalloc_and_merge_clobbers,
    run_regalloc_and_merge_clobbers_ex,
};

#[cfg(test)]
mod sibcall_block_hint_tests {
    //! The two block shapes the driver offers the backends as sibling calls.
    use super::*;
    use crate::common::types::EightbyteClass;
    use crate::ir::intrinsics::IntrinsicOp;
    use crate::ir::reexports::{BasicBlock, BlockId, CallInfo, IrConst, Value};

    fn val(id: u32) -> Operand {
        Operand::Value(Value(id))
    }

    fn block(instructions: Vec<Instruction>, terminator: Terminator) -> BasicBlock {
        BasicBlock {
            label: BlockId(0),
            instructions,
            terminator,
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        }
    }

    /// Whole-function use counts of a one-block function, as
    /// `sibcall_function_use_counts` computes them.
    fn counts(block: &BasicBlock) -> FxHashMap<u32, u8> {
        let mut counts: FxHashMap<u32, u8> = FxHashMap::default();
        for inst in &block.instructions {
            for id in inst.used_values() {
                *counts.entry(id).or_insert(0) += 1;
            }
        }
        for id in block.terminator.used_values() {
            *counts.entry(id).or_insert(0) += 1;
        }
        counts
    }

    /// `%3 = call h(%4 /* result buffer */, %8)` returning 32 bytes in `%ymm0`.
    fn ymm_call(callee: &str) -> Instruction {
        let ymm = vec![
            EightbyteClass::Sse,
            EightbyteClass::SseUp,
            EightbyteClass::SseUp,
            EightbyteClass::SseUp,
        ];
        Instruction::Call {
            func: callee.to_string(),
            info: CallInfo {
                dest: Some(Value(3)),
                args: vec![val(4), val(8)],
                arg_types: vec![IrType::Ptr, IrType::Ptr],
                return_type: IrType::Ptr,
                num_fixed_args: 2,
                struct_arg_sizes: vec![None, Some(32)],
                struct_arg_classes: vec![Vec::new(), ymm.clone()],
                is_sret: true,
                ret_eightbyte_classes: ymm,
                ..CallInfo::default()
            },
        }
    }

    fn reload(op: IntrinsicOp, ptr: u32, offset: i64) -> Instruction {
        Instruction::Intrinsic {
            dest: Some(Value(5)),
            op,
            dest_ptr: None,
            args: vec![val(ptr), Operand::Const(IrConst::I64(offset))],
        }
    }

    fn hint_of(b: &BasicBlock) -> Option<crate::backend::state::SibcallHint> {
        sibcall_block_hint(b, &counts(b))
    }

    #[test]
    fn a_call_returned_verbatim_is_the_plain_shape() {
        let call = Instruction::Call {
            func: "g".to_string(),
            info: CallInfo {
                dest: Some(Value(3)),
                return_type: IrType::I32,
                ..CallInfo::default()
            },
        };
        let b = block(vec![call], Terminator::Return(Some(val(3))));
        let hint = hint_of(&b).expect("the plain tail shape");
        assert_eq!(hint.instruction_index, 0);
        assert!(!hint.skips_result_reload);
    }

    /// `return h(a);` for a `%ymm0`-returning callee: the call, the reload
    /// of its hidden result buffer, the return of the reload.
    #[test]
    fn a_ymm_result_returned_through_its_buffer_is_a_tail_shape() {
        for op in [
            IntrinsicOp::VecLoadF32x8,
            IntrinsicOp::VecLoadF64x4,
            IntrinsicOp::VecLoadI32x8,
            IntrinsicOp::VecLoadI64x4,
            IntrinsicOp::VecLoadI16x16,
            IntrinsicOp::VecLoadI8x32,
        ] {
            let b = block(
                vec![ymm_call("h"), reload(op, 4, 0)],
                Terminator::Return(Some(val(5))),
            );
            let hint = hint_of(&b).unwrap_or_else(|| panic!("{op:?}"));
            assert_eq!(hint.instruction_index, 0, "the CALL is the site");
            assert!(hint.skips_result_reload);
        }
    }

    /// Everything else that looks alike is no tail: the load reads half the
    /// result, another object or another offset; the block returns something
    /// else; the buffer, the reload or the call's IR result has another
    /// reader; the callee may return twice; an instruction sits in between.
    #[test]
    fn near_misses_of_the_buffer_shape_are_refused() {
        let good = || vec![ymm_call("h"), reload(IntrinsicOp::VecLoadF32x8, 4, 0)];
        let returns = Terminator::Return(Some(val(5)));

        let narrow = block(
            vec![ymm_call("h"), reload(IntrinsicOp::VecLoadF32x4, 4, 0)],
            returns.clone(),
        );
        assert!(
            hint_of(&narrow).is_none(),
            "a 16-byte load of a 32-byte result"
        );

        let elsewhere = block(
            vec![ymm_call("h"), reload(IntrinsicOp::VecLoadF32x8, 9, 0)],
            returns.clone(),
        );
        assert!(hint_of(&elsewhere).is_none(), "a load of another object");

        let offset = block(
            vec![ymm_call("h"), reload(IntrinsicOp::VecLoadF32x8, 4, 32)],
            returns.clone(),
        );
        assert!(hint_of(&offset).is_none(), "a load behind the result");

        let other_return = block(good(), Terminator::Return(Some(val(8))));
        assert!(hint_of(&other_return).is_none(), "the argument is returned");
        let void_return = block(good(), Terminator::Return(None));
        assert!(hint_of(&void_return).is_none());

        // A second reader of the buffer: the stored result is observed.
        let mut read_twice = good();
        read_twice.insert(
            1,
            Instruction::Intrinsic {
                dest: Some(Value(6)),
                op: IntrinsicOp::VecLoadF32x8,
                dest_ptr: None,
                args: vec![val(4), Operand::Const(IrConst::I64(0))],
            },
        );
        assert!(hint_of(&block(read_twice, returns.clone())).is_none());

        // The call's IR result (the buffer's address) is read.
        let mut address_read = good();
        address_read.insert(
            1,
            Instruction::Copy {
                dest: Value(6),
                src: val(3),
            },
        );
        assert!(hint_of(&block(address_read, returns.clone())).is_none());

        let twice = block(
            vec![ymm_call("setjmp"), reload(IntrinsicOp::VecLoadF32x8, 4, 0)],
            returns.clone(),
        );
        assert!(hint_of(&twice).is_none(), "a returns-twice callee");

        // A memory-class result: the callee writes the buffer itself.
        let mut memory = good();
        if let Instruction::Call { info, .. } = &mut memory[0] {
            info.ret_eightbyte_classes.clear();
        }
        assert!(hint_of(&block(memory, returns)).is_none());
    }
}

#[cfg(test)]
mod conditional_increment_tests {
    use super::*;

    fn function_with(instructions: Vec<Instruction>) -> IrFunction {
        let mut function = IrFunction::new("csinc_test".to_string(), IrType::U32, vec![], false);
        function.blocks.push(BasicBlock {
            label: crate::ir::reexports::BlockId(0),
            instructions,
            terminator: Terminator::Unreachable,
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        function.next_value_id = 8;
        function
    }

    fn prefix() -> Vec<Instruction> {
        vec![
            Instruction::ParamRef {
                dest: Value(0),
                param_idx: 0,
                ty: IrType::U32,
            },
            Instruction::ParamRef {
                dest: Value(1),
                param_idx: 1,
                ty: IrType::U32,
            },
            Instruction::BinOp {
                dest: Value(2),
                op: IrBinOp::Add,
                lhs: Operand::Value(Value(0)),
                rhs: Operand::Const(IrConst::I32(1)),
                ty: IrType::U32,
            },
        ]
    }

    fn select() -> Instruction {
        Instruction::Select {
            dest: Value(3),
            cond: Operand::Value(Value(1)),
            true_val: Operand::Value(Value(2)),
            false_val: Operand::Value(Value(0)),
            ty: IrType::I64,
        }
    }

    fn detect(function: &IrFunction) -> Vec<ConditionalIncrementFusion> {
        let uses = count_value_uses(function);
        let stability = analyze_base_stability(function);
        detect_conditional_increment_selects(&function.blocks[0], &uses, &stability)
    }

    #[test]
    fn detects_u32_wrapping_increment_with_widened_select() {
        let mut instructions = prefix();
        instructions.push(select());
        let fusions = detect(&function_with(instructions));
        assert_eq!(fusions.len(), 1);
        assert_eq!(fusions[0].add_idx, 2);
        assert_eq!(fusions[0].increment_ty, IrType::U32);
        assert!(fusions[0].increment_on_true);
    }

    #[test]
    fn rejects_increment_with_another_use() {
        let mut instructions = prefix();
        instructions.push(Instruction::Copy {
            dest: Value(4),
            src: Operand::Value(Value(2)),
        });
        instructions.push(select());
        assert!(detect(&function_with(instructions)).is_empty());
    }

    #[test]
    fn rejects_base_redefinition_between_add_and_select() {
        let mut instructions = prefix();
        instructions.push(Instruction::Copy {
            dest: Value(0),
            src: Operand::Const(IrConst::I32(9)),
        });
        instructions.push(select());
        assert!(detect(&function_with(instructions)).is_empty());
    }

    #[test]
    fn rejects_non_unit_delta() {
        let mut instructions = prefix();
        if let Instruction::BinOp { rhs, .. } = &mut instructions[2] {
            *rhs = Operand::Const(IrConst::I32(2));
        }
        instructions.push(select());
        assert!(detect(&function_with(instructions)).is_empty());
    }
}

#[cfg(test)]
mod scale_ring_tests {
    use super::*;

    #[test]
    fn wrapping_signed_scale_is_computed_before_pointer_extension() {
        let ptr = crate::common::types::target_ptr_size();
        for ty in [
            IrType::I8,
            IrType::I16,
            IrType::I32,
            IrType::I64,
            IrType::U8,
            IrType::U16,
            IrType::U32,
            IrType::U64,
        ] {
            assert_eq!(
                scale_ring_is_linear(ty, true),
                ty.size() as usize >= ptr,
                "{ty:?}"
            );
        }
        // The independently executed char-address witness: the product wraps
        // to zero, while extending first leaves a four-GiB displacement.
        let i = 1_073_741_824i32;
        assert_eq!(i.wrapping_mul(4), 0);
        assert_eq!(i64::from(i) * 4, 4_294_967_296);
    }

    /// The SIB peel is value-preserving only for rings the CPU's address
    /// arithmetic can reproduce: the pointer ring itself, anything wider, and
    /// narrower SIGNED rings only without the wrapping policy. An unsigned
    /// narrower ring wraps by definition -- `add(uint32 i, uint32 i)` peeled to
    /// `scale = 2` of a zero-extended index read `buf[0x100000000]` instead of
    /// `buf[0]`, a live miscompile at -O1..-O3 (IVSR-WRAP-2, pinned by
    /// tests/regression/ivsr_scale_ring_wrap.c).
    #[test]
    fn peel_requires_a_ring_the_address_arithmetic_can_reproduce() {
        let ptr = crate::common::types::target_ptr_size();
        for ty in [
            IrType::U8,
            IrType::U16,
            IrType::U32,
            IrType::I8,
            IrType::I16,
            IrType::I32,
        ] {
            let narrow = (ty.size() as usize) < ptr;
            assert_eq!(
                scale_ring_is_linear(ty, false),
                !narrow || !ty.is_unsigned(),
                "{ty:?}"
            );
            assert_eq!(scale_ring_is_linear(ty, true), !narrow, "wrapping {ty:?}");
        }
        // At or above the pointer width both spellings share one ring.
        for ty in [IrType::I64, IrType::U64] {
            assert!(scale_ring_is_linear(ty, false), "{ty:?}");
            assert!(scale_ring_is_linear(ty, true), "wrapping {ty:?}");
        }
        // Non-integer rings are never a scaling instruction's ring, and are
        // refused rather than trusted.
        for ty in [
            IrType::F32,
            IrType::F64,
            IrType::F128,
            IrType::Ptr,
            IrType::Void,
        ] {
            assert!(!scale_ring_is_linear(ty, false), "{ty:?}");
            assert!(!scale_ring_is_linear(ty, true), "wrapping {ty:?}");
        }
    }
}

#[cfg(test)]
mod safe_copy_index_root_tests {
    use crate::ir::reexports::IrParam;

    fn param(ty: IrType) -> IrParam {
        IrParam {
            ty,
            noalias: false,
            struct_size: None,
            struct_align: None,
            param_align: None,
            struct_eightbyte_classes: Vec::new(),
            is_f128_sse: false,
            fp_agg_class: None,
        }
    }

    fn indexed_diamond(
        stack_base: bool,
        mixed_root_def: bool,
        extra_root_use: bool,
        second_access: bool,
    ) -> IrFunction {
        let entry = if stack_base {
            vec![Instruction::Alloca {
                dest: Value(0),
                ty: IrType::Ptr,
                size: 1024,
                align: 8,
                volatile: false,
                semantic_volatile: false,
            }]
        } else {
            vec![Instruction::ParamRef {
                dest: Value(0),
                param_idx: 0,
                ty: IrType::Ptr,
            }]
        };
        let mut join = Vec::new();
        if mixed_root_def {
            join.push(def(3, 23));
        }
        join.push(Instruction::Cast {
            dest: Value(4),
            src: Operand::Value(Value(3)),
            from_ty: IrType::I32,
            to_ty: IrType::I64,
        });
        if extra_root_use {
            join.push(Instruction::Cmp {
                dest: Value(7),
                op: IrCmpOp::Ne,
                lhs: Operand::Value(Value(3)),
                rhs: Operand::Const(IrConst::I32(0)),
                ty: IrType::I32,
            });
        }
        join.push(Instruction::GetElementPtr {
            dest: Value(5),
            base: Value(0),
            offset: Operand::Value(Value(4)),
            ty: IrType::Ptr,
        });
        join.push(Instruction::Load {
            dest: Value(6),
            ptr: Value(5),
            ty: IrType::I32,
            seg_override: AddressSpace::Default,
            volatile: false,
        });
        if second_access {
            join.push(Instruction::GetElementPtr {
                dest: Value(8),
                base: Value(0),
                offset: Operand::Value(Value(4)),
                ty: IrType::Ptr,
            });
            join.push(Instruction::Load {
                dest: Value(9),
                ptr: Value(8),
                ty: IrType::I32,
                seg_override: AddressSpace::Default,
                volatile: false,
            });
        }
        let params = if stack_base {
            Vec::new()
        } else {
            vec![param(IrType::Ptr)]
        };
        let mut func = IrFunction::new("indexed_copy_root".into(), IrType::I32, params, false);
        func.blocks = vec![
            block(
                0,
                entry,
                Terminator::CondBranch {
                    cond: Operand::Const(IrConst::I32(1)),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            block(
                1,
                vec![
                    def(1, 7),
                    Instruction::Copy {
                        dest: Value(3),
                        src: Operand::Value(Value(1)),
                    },
                ],
                Terminator::Branch(BlockId(3)),
            ),
            block(
                2,
                vec![
                    def(2, 19),
                    Instruction::Copy {
                        dest: Value(3),
                        src: Operand::Value(Value(2)),
                    },
                ],
                Terminator::Branch(BlockId(3)),
            ),
            block(3, join, Terminator::Return(Some(Operand::Value(Value(6))))),
        ];
        func.next_value_id = 10;
        func
    }

    #[test]
    fn indexed_gep_map_uses_the_proven_copy_root_as_its_sib_index() {
        let func = indexed_diamond(false, false, false, false);
        let stability = analyze_base_stability(&func);
        let uses = count_value_uses(&func);
        let indexed = build_indexed_gep_map(&func, &uses, &stability, false);
        let info = indexed
            .get(&5)
            .expect("the single-access Copy-rooted GEP must survive the indexed-fold map");
        assert_eq!(
            info.index,
            Value(3),
            "the SIB map must carry the allocator-proven Copy/Phi root, not its widening Cast"
        );
        assert_eq!(info.index_ty, IrType::I32);
    }

    #[test]
    fn indexed_gep_map_keeps_the_cast_for_unproven_copy_roots() {
        let mixed = indexed_diamond(false, true, false, false);
        let stability = analyze_base_stability(&mixed);
        let uses = count_value_uses(&mixed);
        let indexed = build_indexed_gep_map(&mixed, &uses, &stability, false);
        assert_eq!(
            indexed.get(&5).map(|info| info.index),
            Some(Value(3)),
            "an explicitly typed multi-def BinOp root keeps the pre-existing typed peel"
        );

        let multi_use = indexed_diamond(false, false, true, false);
        let stability = analyze_base_stability(&multi_use);
        let uses = count_value_uses(&multi_use);
        let indexed = build_indexed_gep_map(&multi_use, &uses, &stability, false);
        assert_eq!(
            indexed.get(&5).map(|info| info.index),
            Some(Value(4)),
            "a root with another visible use must retain its Cast"
        );
    }

    #[test]
    fn indexed_gep_map_keeps_stack_local_copy_indexes_on_frame_relative_path() {
        let func = indexed_diamond(true, false, false, false);
        let stability = analyze_base_stability(&func);
        let uses = count_value_uses(&func);
        let indexed = build_indexed_gep_map(&func, &uses, &stability, false);
        assert_eq!(
            indexed.get(&5).map(|info| info.index),
            Some(Value(4)),
            "an Alloca-derived base must retain the pre-existing Cast index for frame-relative SIB addressing"
        );

        // The same early refusal is required when the Copy root has another
        // visible use and therefore is not admitted by the new single-use
        // homeability proof. The older pointer-ring peel must not bypass the
        // stack-base profitability gate.
        let multi_use = indexed_diamond(true, false, true, false);
        let stability = analyze_base_stability(&multi_use);
        let uses = count_value_uses(&multi_use);
        let indexed = build_indexed_gep_map(&multi_use, &uses, &stability, false);
        assert_eq!(
            indexed.get(&5).map(|info| info.index),
            Some(Value(4)),
            "a multi-use stack-local Copy root must also retain the Cast index: {indexed:?}"
        );

        // A direct loop-carried Copy/Phi index is already the visible GEP
        // operand (unlike the Cast-peel case above). Keep this map entry so
        // the stack slot can be addressed directly as disp(%rsp,index,scale).
        let mut direct = indexed_diamond(true, false, false, false);
        direct.blocks[3]
            .instructions
            .retain(|inst| !matches!(inst, Instruction::Cast { dest: Value(4), .. }));
        let Instruction::GetElementPtr { offset, .. } = &mut direct.blocks[3].instructions[0]
        else {
            panic!("expected direct-root GEP after removing Cast");
        };
        *offset = Operand::Value(Value(3));
        let stability = analyze_base_stability(&direct);
        let uses = count_value_uses(&direct);
        let indexed = build_indexed_gep_map(&direct, &uses, &stability, false);
        assert_eq!(
            indexed.get(&5).map(|info| info.index),
            Some(Value(3)),
            "a direct stack-local Copy root must remain a folded SIB index: {indexed:?}"
        );
    }

    #[test]
    fn indexed_gep_map_keeps_stack_local_phi_indexes_on_frame_relative_path() {
        let entry = vec![Instruction::Alloca {
            dest: Value(0),
            ty: IrType::Ptr,
            size: 1024,
            align: 8,
            volatile: false,
            semantic_volatile: false,
        }];
        let mut func = IrFunction::new(
            "indexed_stack_phi_root".into(),
            IrType::I32,
            Vec::new(),
            false,
        );
        func.blocks = vec![
            block(
                0,
                entry,
                Terminator::CondBranch {
                    cond: Operand::Const(IrConst::I32(1)),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            block(1, vec![def(1, 7)], Terminator::Branch(BlockId(3))),
            block(2, vec![def(2, 19)], Terminator::Branch(BlockId(3))),
            block(
                3,
                vec![
                    Instruction::Phi {
                        dest: Value(3),
                        ty: IrType::I32,
                        incoming: vec![
                            (Operand::Value(Value(1)), BlockId(1)),
                            (Operand::Value(Value(2)), BlockId(2)),
                        ],
                    },
                    Instruction::Cast {
                        dest: Value(4),
                        src: Operand::Value(Value(3)),
                        from_ty: IrType::I32,
                        to_ty: IrType::I64,
                    },
                    Instruction::GetElementPtr {
                        dest: Value(5),
                        base: Value(0),
                        offset: Operand::Value(Value(4)),
                        ty: IrType::Ptr,
                    },
                    Instruction::Load {
                        dest: Value(6),
                        ptr: Value(5),
                        ty: IrType::I32,
                        seg_override: AddressSpace::Default,
                        volatile: false,
                    },
                ],
                Terminator::Return(Some(Operand::Value(Value(6)))),
            ),
        ];
        func.next_value_id = 7;

        let stability = analyze_base_stability(&func);
        let uses = count_value_uses(&func);
        let indexed = build_indexed_gep_map(&func, &uses, &stability, false);
        assert_eq!(
            indexed.get(&5).map(|info| info.index),
            Some(Value(4)),
            "an Alloca-derived explicit Phi root must keep the original Cast index for frame-relative SIB addressing"
        );
    }

    #[test]
    fn indexed_gep_map_refuses_multi_consumer_copy_roots() {
        let func = indexed_diamond(false, false, false, true);
        let stability = analyze_base_stability(&func);
        let uses = count_value_uses(&func);
        let indexed = build_indexed_gep_map(&func, &uses, &stability, false);
        assert!(
            !indexed.contains_key(&5) && !indexed.contains_key(&8),
            "a Copy root shared by two GEP consumers must not extend hidden liveness: {indexed:?}"
        );
    }

    use super::*;

    fn block(label: u32, instructions: Vec<Instruction>, terminator: Terminator) -> BasicBlock {
        BasicBlock {
            label: BlockId(label),
            instructions,
            terminator,
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        }
    }

    fn def(dest: u32, value: i32) -> Instruction {
        Instruction::BinOp {
            dest: Value(dest),
            op: IrBinOp::Add,
            lhs: Operand::Const(IrConst::I32(value)),
            rhs: Operand::Const(IrConst::I32(0)),
            ty: IrType::I32,
        }
    }

    fn diamond(extra_join_use: Option<Instruction>, mixed_root_def: bool) -> IrFunction {
        let mut join = vec![Instruction::Cast {
            dest: Value(4),
            src: Operand::Value(Value(3)),
            from_ty: IrType::I32,
            to_ty: IrType::I64,
        }];
        if let Some(inst) = extra_join_use {
            join.push(inst);
        }
        if mixed_root_def {
            join.insert(0, def(3, 23));
        }
        let mut func = IrFunction::new("safe_copy_index_root".into(), IrType::I64, vec![], false);
        func.blocks = vec![
            block(
                0,
                Vec::new(),
                Terminator::CondBranch {
                    cond: Operand::Const(IrConst::I32(1)),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            block(
                1,
                vec![
                    def(1, 7),
                    Instruction::Copy {
                        dest: Value(3),
                        src: Operand::Value(Value(1)),
                    },
                ],
                Terminator::Branch(BlockId(3)),
            ),
            block(
                2,
                vec![
                    def(2, 19),
                    Instruction::Copy {
                        dest: Value(3),
                        src: Operand::Value(Value(2)),
                    },
                ],
                Terminator::Branch(BlockId(3)),
            ),
            block(3, join, Terminator::Return(Some(Operand::Value(Value(4))))),
        ];
        func.next_value_id = 6;
        func
    }

    #[test]
    fn admits_single_use_all_copy_multi_def_root() {
        let func = diamond(None, false);
        let roots = collect_safe_copy_index_roots(&func, &analyze_base_stability(&func));
        assert!(roots.contains(&3), "expected safe Copy root v3: {roots:?}");
    }

    #[test]
    fn rejects_multi_use_copy_root() {
        let extra = Instruction::Cmp {
            dest: Value(5),
            op: IrCmpOp::Ne,
            lhs: Operand::Value(Value(3)),
            rhs: Operand::Const(IrConst::I32(0)),
            ty: IrType::I32,
        };
        let func = diamond(Some(extra), false);
        let roots = collect_safe_copy_index_roots(&func, &analyze_base_stability(&func));
        assert!(
            !roots.contains(&3),
            "multi-use root must not extend hidden liveness"
        );
    }

    #[test]
    fn rejects_root_with_noncopy_definition() {
        let func = diamond(None, true);
        let roots = collect_safe_copy_index_roots(&func, &analyze_base_stability(&func));
        assert!(
            !roots.contains(&3),
            "mixed-definition root must retain legacy lowering"
        );
    }

    #[test]
    fn rejects_root_that_is_itself_a_copy_source() {
        let extra = Instruction::Copy {
            dest: Value(5),
            src: Operand::Value(Value(3)),
        };
        let func = diamond(Some(extra), false);
        let roots = collect_safe_copy_index_roots(&func, &analyze_base_stability(&func));
        assert!(
            !roots.contains(&3),
            "Copy source roots remain outside this homeability class"
        );
    }

    #[test]
    fn rejects_a_copy_root_with_multiple_folded_gep_consumers() {
        let roots: FxHashSet<u32> = [3].into_iter().collect();
        let info = |index| IndexedGepInfo {
            base: Value(0),
            index: Value(index),
            index_ty: IrType::I32,
            shift: 0,
            disp: 0,
            orig_offset: Value(9),
            access_tys: Vec::new(),
            feeds_store: false,
        };
        let mut map: FxHashMap<u32, IndexedGepInfo> = [(10, info(3)), (11, info(3)), (12, info(8))]
            .into_iter()
            .collect();
        retain_single_consumer_copy_index_roots(&mut map, &roots);
        assert!(
            !map.contains_key(&10),
            "first use of shared Copy root must be rejected"
        );
        assert!(
            !map.contains_key(&11),
            "second use of shared Copy root must be rejected"
        );
        assert!(
            map.contains_key(&12),
            "unrelated non-Copy fold must be untouched"
        );
    }
}

#[cfg(test)]
mod indexed_gep_machinst_gate_tests {
    use super::*;
    use crate::ir::reexports::IrParam;

    fn param(ty: IrType) -> IrParam {
        IrParam {
            ty,
            noalias: false,
            struct_size: None,
            struct_align: None,
            param_align: None,
            struct_eightbyte_classes: Vec::new(),
            is_f128_sse: false,
            fp_agg_class: None,
        }
    }

    fn late_gep_function() -> IrFunction {
        let mut function = IrFunction::new(
            "indexed_gep_block_order".to_string(),
            IrType::U32,
            vec![param(IrType::Ptr), param(IrType::U32)],
            false,
        );
        // The entry jumps to the GEP block (vector index 2), which dominates
        // the consumer (vector index 1).  Code generation still walks the
        // block vector, so it sees the consumer before the dominating GEP.
        function.blocks = vec![
            BasicBlock {
                label: crate::ir::reexports::BlockId(0),
                instructions: vec![
                    Instruction::ParamRef {
                        dest: Value(0),
                        param_idx: 0,
                        ty: IrType::Ptr,
                    },
                    Instruction::ParamRef {
                        dest: Value(1),
                        param_idx: 1,
                        ty: IrType::U32,
                    },
                ],
                terminator: Terminator::Branch(crate::ir::reexports::BlockId(2)),
                source_spans: Vec::new(),
                source_inline_ids: Vec::new(),
            },
            BasicBlock {
                label: crate::ir::reexports::BlockId(1),
                instructions: vec![Instruction::Load {
                    dest: Value(4),
                    ptr: Value(3),
                    ty: IrType::U16,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                }],
                terminator: Terminator::Return(Some(Operand::Const(IrConst::I32(0)))),
                source_spans: Vec::new(),
                source_inline_ids: Vec::new(),
            },
            BasicBlock {
                label: crate::ir::reexports::BlockId(2),
                instructions: vec![Instruction::GetElementPtr {
                    dest: Value(3),
                    base: Value(0),
                    offset: Operand::Value(Value(1)),
                    ty: IrType::Ptr,
                }],
                terminator: Terminator::Branch(crate::ir::reexports::BlockId(1)),
                source_spans: Vec::new(),
                source_inline_ids: Vec::new(),
            },
        ];
        function.next_value_id = 5;
        function
    }

    #[test]
    fn constant_access_bypasses_machinst_before_its_dominating_gep() {
        let mut function = late_gep_function();
        if let Instruction::GetElementPtr { offset, .. } = &mut function.blocks[2].instructions[0] {
            *offset = Operand::Const(IrConst::I64(16));
        } else {
            panic!("fixture must define the GEP in the late block");
        }
        let uses = count_value_uses(&function);
        let stability = analyze_base_stability(&function);
        let constants = build_gep_fold_map(&function, &uses, &stability);
        let indexed = build_indexed_gep_map(&function, &uses, &stability, false);
        assert!(constants.contains_key(&3));
        assert!(!indexed.contains_key(&3));
        let load = &function.blocks[1].instructions[0];
        assert!(mapped_gep_memory_access(load, &constants, &indexed));
        let store = Instruction::Store {
            val: Operand::Const(IrConst::I32(7)),
            ptr: Value(3),
            ty: IrType::U16,
            seg_override: AddressSpace::Default,
            volatile: false,
        };
        assert!(mapped_gep_memory_access(&store, &constants, &indexed));
        // Empty maps retain the ordinary typed-memory path. A non-memory
        // producer is not blocked just because its result is in a map.
        assert!(!mapped_gep_memory_access(
            load,
            &FxHashMap::default(),
            &indexed
        ));
        assert!(!mapped_gep_memory_access(
            &function.blocks[2].instructions[0],
            &constants,
            &indexed
        ));
    }

    #[test]
    fn constant_access_bypasses_machinst_before_producer_is_emitted() {
        for offset in [-16, 0, 16, i32::MAX as i64] {
            let mut function = late_gep_function();
            if let Instruction::GetElementPtr { offset: op, .. } =
                &mut function.blocks[2].instructions[0]
            {
                *op = Operand::Const(IrConst::I64(offset));
            }
            let uses = count_value_uses(&function);
            let stability = analyze_base_stability(&function);
            let folds = build_gep_fold_map(&function, &uses, &stability);
            assert_eq!(folds.get(&3).unwrap().offset, offset);
            let indexed = FxHashMap::default();
            assert!(mapped_gep_memory_access(
                &function.blocks[1].instructions[0],
                &folds,
                &indexed
            ));
            for volatile in [false, true] {
                let store = Instruction::Store {
                    val: Operand::Const(IrConst::I32(1)),
                    ptr: Value(3),
                    ty: IrType::U16,
                    seg_override: AddressSpace::Default,
                    volatile,
                };
                assert!(mapped_gep_memory_access(&store, &folds, &indexed));
            }
            assert!(!mapped_gep_memory_access(
                &function.blocks[2].instructions[0],
                &folds,
                &indexed
            ));
        }
    }

    #[test]
    fn indexed_access_bypasses_machinst_when_consumer_precedes_gep_in_emission_order() {
        let function = late_gep_function();
        let use_counts = count_value_uses(&function);
        let stability = analyze_base_stability(&function);
        let indexed_gep_map = build_indexed_gep_map(&function, &use_counts, &stability, false);
        assert!(indexed_gep_map.contains_key(&3));

        let consumer_block = &function.blocks[1];
        let gep_block = &function.blocks[2];
        assert!(
            function
                .blocks
                .iter()
                .position(|b| b.label == consumer_block.label)
                .unwrap()
                < function
                    .blocks
                    .iter()
                    .position(|b| b.label == gep_block.label)
                    .unwrap()
        );
        assert!(mapped_gep_memory_access(
            &consumer_block.instructions[0],
            &FxHashMap::default(),
            &indexed_gep_map
        ));
        let indexed_store = Instruction::Store {
            val: Operand::Value(Value(4)),
            ptr: Value(3),
            ty: IrType::U16,
            seg_override: AddressSpace::Default,
            volatile: false,
        };
        assert!(mapped_gep_memory_access(
            &indexed_store,
            &FxHashMap::default(),
            &indexed_gep_map
        ));

        let unrelated_load = Instruction::Load {
            dest: Value(5),
            ptr: Value(6),
            ty: IrType::U16,
            seg_override: AddressSpace::Default,
            volatile: false,
        };
        assert!(!mapped_gep_memory_access(
            &unrelated_load,
            &FxHashMap::default(),
            &indexed_gep_map
        ));
    }
}

#[cfg(test)]
mod reg_offset_sym_map_tests {
    use super::*;

    /// `window` GlobalAddr plus a register offset added to it, with the GEP
    /// that consumes the sum as its base.
    fn function_with(mirrored: bool, second_def: bool) -> IrFunction {
        let mut function =
            IrFunction::new("reg_off_sym".to_string(), IrType::U32, Vec::new(), false);
        let mut instructions = vec![
            Instruction::GlobalAddr {
                dest: Value(0),
                name: "window".to_string(),
            },
            // The offset is an 8-byte integer here; narrow integer types
            // are accepted too (they are extended in place at the access),
            // while symbol-typed operands are rejected — the rejection case
            // below exercises exactly that.
            Instruction::Cast {
                dest: Value(1),
                src: Operand::Const(IrConst::I32(3)),
                from_ty: IrType::I32,
                to_ty: IrType::I64,
            },
            Instruction::BinOp {
                dest: Value(2),
                op: IrBinOp::Add,
                lhs: if mirrored {
                    Operand::Value(Value(1))
                } else {
                    Operand::Value(Value(0))
                },
                rhs: if mirrored {
                    Operand::Value(Value(0))
                } else {
                    Operand::Value(Value(1))
                },
                ty: IrType::I64,
            },
            Instruction::GetElementPtr {
                dest: Value(3),
                base: Value(2),
                offset: Operand::Const(IrConst::I64(5)),
                ty: IrType::Ptr,
            },
        ];
        if second_def {
            instructions.push(Instruction::BinOp {
                dest: Value(2),
                op: IrBinOp::Add,
                lhs: Operand::Value(Value(0)),
                rhs: Operand::Value(Value(1)),
                ty: IrType::I64,
            });
        }
        function.blocks = vec![BasicBlock {
            label: crate::ir::reexports::BlockId(0),
            instructions,
            terminator: Terminator::Return(Some(Operand::Const(IrConst::I32(0)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        }];
        function.next_value_id = 4;
        function
    }

    fn map_for() -> FxHashMap<u32, String> {
        let mut m: FxHashMap<u32, String> = FxHashMap::default();
        m.insert(0, "window".to_string());
        m
    }

    #[test]
    fn accepts_add_of_global_and_register_value() {
        let function = function_with(false, false);
        let map = build_reg_offset_sym_map(&function, &map_for());
        let ro = map.get(&2).expect("Add(GlobalAddr, Value) must map");
        assert_eq!(ro.sym, "window");
        assert_eq!(ro.sym_val.0, 0);
        assert_eq!(ro.off.0, 1);
    }

    #[test]
    fn accepts_mirrored_operand_order() {
        let function = function_with(true, false);
        let map = build_reg_offset_sym_map(&function, &map_for());
        assert_eq!(map.get(&2).map(|ro| ro.off.0), Some(1));
    }

    #[test]
    fn rejects_multi_def_add() {
        let function = function_with(false, true);
        assert!(build_reg_offset_sym_map(&function, &map_for()).is_empty());
    }

    #[test]
    fn rejects_symbol_plus_symbol() {
        let function = function_with(false, false);
        let mut map = map_for();
        // The offset operand is itself a mapped symbol: not a register offset.
        map.insert(1, "other".to_string());
        assert!(build_reg_offset_sym_map(&function, &map).is_empty());
    }

    #[test]
    fn rejects_unmapped_addends() {
        let function = function_with(false, false);
        assert!(build_reg_offset_sym_map(&function, &FxHashMap::default()).is_empty());
    }
}

#[cfg(test)]
mod remat_call_arg_tests {
    use super::*;

    fn function_with_global_addr_call(
        args: Vec<Operand>,
        func: &str,
        is_sret: bool,
        is_fastcall: bool,
    ) -> IrFunction {
        let mut function = IrFunction::new("remat_test".to_string(), IrType::I32, vec![], false);
        function.blocks.push(BasicBlock {
            label: crate::ir::reexports::BlockId(0),
            instructions: vec![
                Instruction::GlobalAddr {
                    dest: Value(0),
                    name: "g".to_string(),
                },
                Instruction::Call {
                    func: func.to_string(),
                    info: CallInfo {
                        dest: Some(Value(1)),
                        args,
                        arg_types: vec![IrType::Ptr],
                        return_type: IrType::I32,
                        is_variadic: false,
                        num_fixed_args: 1,
                        is_sret,
                        is_fastcall,
                        // A call to the library function (`memset` here
                        // must be eligible for inline expansion).
                        assume_library: true,
                        ..Default::default()
                    },
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(1)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        function.next_value_id = 8;
        function
    }

    fn global_addr_map() -> FxHashMap<u32, String> {
        let mut map = FxHashMap::default();
        map.insert(0, "g".to_string());
        map
    }

    #[test]
    fn call_arg_use_is_rematerializable() {
        // glibc_memcmp's glibc_left: a bare GlobalAddr passed as a call
        // argument must join the remat set so the x86 call emitter LEAs it
        // straight into the argument register instead of spilling it.
        let func =
            function_with_global_addr_call(vec![Operand::Value(Value(0))], "callee", false, false);
        let set = build_rematerializable_global_addr_set_for(&func, &global_addr_map());
        assert!(set.contains(&0));
    }

    #[test]
    fn memcpy_shaped_call_is_excluded() {
        // Fixed-size memcpy bypasses the generic call emitter via inline
        // expansion, which reads homed operands: the root must keep a home.
        let func = function_with_global_addr_call(
            vec![
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Const(IrConst::I64(8)),
            ],
            "memcpy",
            false,
            false,
        );
        let set = build_rematerializable_global_addr_set_for(&func, &global_addr_map());
        assert!(!set.contains(&0));
    }

    #[test]
    fn module_defined_memcpy_keeps_the_root_homed() {
        // The other half of the exclusion above.  A module that *defines*
        // `memcpy` makes the const-size call a real call again (A14: the
        // callee is no longer the library's), so it travels the
        // remat-capable call emitter and the root must stay in the set —
        // the exclusion tracks the expansion decision, not the call shape.
        // `passes::builtin_policy::apply` leaves `assume_library` unset on
        // a call to a TU-defined name.
        let mut func = function_with_global_addr_call(
            vec![
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Const(IrConst::I64(8)),
            ],
            "memcpy",
            false,
            false,
        );
        let Instruction::Call { info, .. } = &mut func.blocks[0].instructions[1] else {
            unreachable!()
        };
        info.assume_library = false;
        let set = build_rematerializable_global_addr_set_for(&func, &global_addr_map());
        assert!(
            set.contains(&0),
            "a TU-defined memcpy is not inline-expanded: the root must be rematerializable"
        );
    }

    #[test]
    fn memset_exclusion_mirrors_backend_policy() {
        // The set must agree EXACTLY with the x86 inline-memset predicate:
        // excluded iff the backend would inline-expand (which bypasses the
        // remat-capable call emitter). The policy itself is CPU-row
        // dependent, so the test pins the wiring, not the row — and it
        // pins it in every world the predicate distinguishes: the library
        // builtin, a module that defines `memset`, and a CLI withdrawal.
        let args = vec![
            Operand::Value(Value(0)),
            Operand::Const(IrConst::I32(0)),
            Operand::Const(IrConst::I64(16)),
        ];
        let mut func = function_with_global_addr_call(args.clone(), "memset", false, false);
        let set = build_rematerializable_global_addr_set_for(&func, &global_addr_map());
        let Instruction::Call { info, .. } = &mut func.blocks[0].instructions[1] else {
            unreachable!()
        };
        let inlined = x86_inline_memset_len("memset", info).is_some();
        assert_eq!(set.contains(&0), !inlined);
        // A plain `memset` the builtin policy withdrew is a real call: never
        // expanded, so its GlobalAddr argument stays rematerializable.
        info.assume_library = false;
        assert!(x86_inline_memset_len("memset", info).is_none());
        let set = build_rematerializable_global_addr_set_for(&func, &global_addr_map());
        assert!(set.contains(&0));
    }

    #[test]
    fn sret_and_fastcall_calls_are_excluded() {
        for (is_sret, is_fastcall) in [(true, false), (false, true)] {
            let func = function_with_global_addr_call(
                vec![Operand::Value(Value(0))],
                "callee",
                is_sret,
                is_fastcall,
            );
            let set = build_rematerializable_global_addr_set_for(&func, &global_addr_map());
            assert!(
                !set.contains(&0),
                "sret={is_sret} fastcall={is_fastcall} must stay homed"
            );
        }
    }

    #[test]
    fn indirect_call_args_allowed_target_excluded() {
        // Indirect-call arguments stage through the same IntReg/Stack paths
        // as direct calls, but the call TARGET is not an audited position.
        let mut function = IrFunction::new("remat_test".to_string(), IrType::I32, vec![], false);
        function.blocks.push(BasicBlock {
            label: crate::ir::reexports::BlockId(0),
            instructions: vec![
                Instruction::GlobalAddr {
                    dest: Value(0),
                    name: "g".to_string(),
                },
                Instruction::CallIndirect {
                    func_ptr: Operand::Value(Value(1)),
                    info: CallInfo {
                        dest: Some(Value(2)),
                        args: vec![Operand::Value(Value(0))],
                        arg_types: vec![IrType::Ptr],
                        return_type: IrType::I32,
                        ..Default::default()
                    },
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(2)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        function.next_value_id = 8;
        let set = build_rematerializable_global_addr_set_for(&function, &global_addr_map());
        assert!(set.contains(&0));

        let mut target_use = function;
        if let Instruction::CallIndirect { func_ptr, .. } =
            &mut target_use.blocks[0].instructions[1]
        {
            *func_ptr = Operand::Value(Value(0));
        }
        let set = build_rematerializable_global_addr_set_for(&target_use, &global_addr_map());
        assert!(!set.contains(&0));
    }

    #[test]
    fn terminator_use_still_excluded() {
        // Returning the address keeps it out of the set (the pre-existing
        // terminator veto is unaffected by the call-argument widening).
        let mut function = IrFunction::new("remat_test".to_string(), IrType::Ptr, vec![], false);
        function.blocks.push(BasicBlock {
            label: crate::ir::reexports::BlockId(0),
            instructions: vec![Instruction::GlobalAddr {
                dest: Value(0),
                name: "g".to_string(),
            }],
            terminator: Terminator::Return(Some(Operand::Value(Value(0)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        function.next_value_id = 8;
        let set = build_rematerializable_global_addr_set_for(&function, &global_addr_map());
        assert!(!set.contains(&0));
    }
}

#[cfg(test)]
mod frame_addr_nohome_tests {
    use super::*;
    use crate::ir::reexports::BlockId;

    fn alloca(dest: u32) -> Instruction {
        Instruction::Alloca {
            dest: Value(dest),
            ty: IrType::Ptr,
            size: 64,
            align: 8,
            volatile: false,
            semantic_volatile: false,
        }
    }

    fn gep(dest: u32, base: u32, off: i64) -> Instruction {
        Instruction::GetElementPtr {
            dest: Value(dest),
            base: Value(base),
            offset: Operand::Const(IrConst::I64(off)),
            ty: IrType::Ptr,
        }
    }

    fn load(dest: u32, ptr: u32, ty: IrType, seg: AddressSpace) -> Instruction {
        Instruction::Load {
            dest: Value(dest),
            ptr: Value(ptr),
            ty,
            seg_override: seg,
            volatile: false,
        }
    }

    fn store(val: Operand, ptr: u32) -> Instruction {
        Instruction::Store {
            val,
            ptr: Value(ptr),
            ty: IrType::U64,
            seg_override: AddressSpace::Default,
            volatile: false,
        }
    }

    fn func(instructions: Vec<Instruction>, terminator: Terminator) -> IrFunction {
        let mut f = IrFunction::new("frame_addrs".to_string(), IrType::U64, vec![], false);
        let next = instructions
            .iter()
            .filter_map(|i| i.dest())
            .map(|d| d.0 + 1)
            .max()
            .unwrap_or(0);
        f.blocks = vec![BasicBlock {
            label: BlockId(0),
            instructions,
            terminator,
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        }];
        f.next_value_id = next;
        f
    }

    fn ret0() -> Terminator {
        Terminator::Return(Some(Operand::Const(IrConst::I64(0))))
    }

    fn set(f: &IrFunction) -> Vec<u32> {
        let mut v: Vec<u32> = collect_never_materialized_frame_addrs(f)
            .into_iter()
            .collect();
        v.sort_unstable();
        v
    }

    /// Plain loads/stores through `alloca + c` and a composed
    /// `GEP(GEP(alloca, 8), 8)` fold to `disp(%rsp)`: no home, no slot.
    #[test]
    fn plain_and_composed_frame_addresses_need_no_home() {
        let f = func(
            vec![
                alloca(0),
                gep(1, 0, 8),
                gep(2, 1, 8),
                store(Operand::Const(IrConst::I64(7)), 1),
                load(3, 1, IrType::U64, AddressSpace::Default),
                load(4, 2, IrType::U32, AddressSpace::Default),
            ],
            ret0(),
        );
        assert_eq!(set(&f), vec![1, 2]);
    }

    /// Every access shape that makes the emitter rebuild the address into the
    /// value's home keeps the home: wide integer, segment-qualified, stored
    /// as data, returned, or not frame-rooted at all.
    #[test]
    fn refusing_or_escaping_uses_keep_the_home() {
        let wide = func(
            vec![
                alloca(0),
                gep(1, 0, 16),
                load(2, 1, IrType::I128, AddressSpace::Default),
            ],
            ret0(),
        );
        assert!(set(&wide).is_empty(), "i128 access refuses the fold");
        let seg = func(
            vec![
                alloca(0),
                gep(1, 0, 8),
                load(2, 1, IrType::U64, AddressSpace::SegGs),
            ],
            ret0(),
        );
        assert!(
            set(&seg).is_empty(),
            "segment access may rebuild the address"
        );
        let as_data = func(
            vec![
                alloca(0),
                gep(1, 0, 8),
                gep(2, 0, 16),
                store(Operand::Value(Value(1)), 2),
            ],
            ret0(),
        );
        assert_eq!(
            set(&as_data),
            vec![2],
            "a stored address is data, not a fold"
        );
        let returned = func(
            vec![
                alloca(0),
                gep(1, 0, 8),
                load(2, 1, IrType::U64, AddressSpace::Default),
            ],
            Terminator::Return(Some(Operand::Value(Value(1)))),
        );
        assert!(set(&returned).is_empty(), "terminator use materialises it");
        let not_frame = func(
            vec![
                Instruction::ParamRef {
                    dest: Value(0),
                    param_idx: 0,
                    ty: IrType::Ptr,
                },
                gep(1, 0, 8),
                load(2, 1, IrType::U64, AddressSpace::Default),
            ],
            ret0(),
        );
        assert!(
            set(&not_frame).is_empty(),
            "register bases are RA-dependent"
        );
    }

    /// Dropping an outer producer re-exposes its base: the inner frame
    /// address is then a real operand of an emitted GEP and keeps its home.
    #[test]
    fn an_escaping_outer_producer_keeps_its_inner_base_home() {
        let f = func(
            vec![
                alloca(0),
                gep(1, 0, 8),
                gep(2, 1, 8),
                load(3, 1, IrType::U64, AddressSpace::Default),
            ],
            Terminator::Return(Some(Operand::Value(Value(2)))),
        );
        assert!(set(&f).is_empty());
    }

    /// Displacements outside a sign-extended imm32 are never folded.
    #[test]
    fn displacement_beyond_imm32_keeps_the_home() {
        let f = func(
            vec![
                alloca(0),
                gep(1, 0, i64::from(i32::MAX) + 1),
                load(2, 1, IrType::U64, AddressSpace::Default),
            ],
            ret0(),
        );
        assert!(set(&f).is_empty());
    }
}

#[cfg(test)]
mod seg_fold_displacement_tests {
    use super::{foldable_const_disp, is_i32_disp};
    use crate::ir::constants::IrConst;

    /// Every fold site and emitter must agree on one displacement width:
    /// `can_const_addr_fold_for` tests `is_i32_disp`, the emitters test
    /// `i32::try_from`. A fold accepted by the decider must never be refused
    /// by the emitter, so the two predicates are pinned at the boundaries.
    #[test]
    fn decider_and_emitter_agree_on_displacement_width() {
        let edges = [
            i64::from(i32::MIN) - 1,
            i64::from(i32::MIN),
            -1,
            0,
            i64::from(i32::MAX),
            i64::from(i32::MAX) + 1,
            i64::from(u32::MAX),
            i64::MIN,
            i64::MAX,
        ];
        for v in edges {
            assert_eq!(
                is_i32_disp(v),
                i32::try_from(v).is_ok(),
                "decider and emitter disagree at {v}"
            );
        }
    }

    /// A segment fold of a constant too wide for a displacement is never built
    /// into the fold map (`foldable_const_disp` refuses it), so the decider
    /// never sees it.
    #[test]
    fn wide_constant_never_becomes_a_fold() {
        let wide = IrConst::I64(i64::from(i32::MAX) + 1);
        assert_eq!(foldable_const_disp(&wide, false), None);
        let narrow = IrConst::I64(i64::from(i32::MAX));
        assert_eq!(
            foldable_const_disp(&narrow, false),
            Some(i64::from(i32::MAX))
        );
    }

    #[test]
    fn collect_bitop_nonneg_values_closes_over_masked_and_shifted_ops() {
        use super::collect_bitop_nonneg_values;
        use crate::common::types::IrType;
        use crate::ir::reexports::{
            BasicBlock, BlockId, Instruction, IrBinOp, IrFunction, Operand, Terminator, Value,
        };

        let mut func = IrFunction::new("nonneg_test".into(), IrType::I64, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::ParamRef {
                    dest: Value(0),
                    param_idx: 0,
                    ty: IrType::I32,
                },
                Instruction::BinOp {
                    dest: Value(1),
                    op: IrBinOp::And,
                    lhs: Operand::Value(Value(0)),
                    rhs: Operand::Const(IrConst::I32(255)),
                    ty: IrType::I32,
                },
                Instruction::BinOp {
                    dest: Value(2),
                    op: IrBinOp::LShr,
                    lhs: Operand::Value(Value(0)),
                    rhs: Operand::Const(IrConst::I32(1)),
                    ty: IrType::I32,
                },
                Instruction::BinOp {
                    dest: Value(3),
                    op: IrBinOp::Xor,
                    lhs: Operand::Value(Value(1)),
                    rhs: Operand::Value(Value(2)),
                    ty: IrType::I32,
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(3)))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func.next_value_id = 4;
        let set = collect_bitop_nonneg_values(&func);
        assert!(!set.contains(&0));
        assert!(set.contains(&1));
        assert!(set.contains(&2));
        assert!(set.contains(&3));
    }
}

#[cfg(test)]
#[path = "nonneg_value_tests.rs"]
mod nonneg_value_tests;

#[cfg(test)]
mod chain_permutation_tests {
    use crate::ir::instruction::BlockId;
    use crate::ir::reexports::{BasicBlock, Terminator};

    /// Rebuild the pre-chain order from a recorded permutation, exactly as the
    /// dual-layout block does.  Kept in lockstep with that code by
    /// construction; the point of the tests is the *rejection* contract.
    fn rebuild(labels: &[u32], perm: &[usize]) -> Option<Vec<u32>> {
        if perm.len() != labels.len() || perm.iter().any(|&p| p >= labels.len()) {
            return None;
        }
        let mut orig: Vec<Option<u32>> = (0..labels.len()).map(|_| None).collect();
        for (j, &orig_pos) in perm.iter().enumerate() {
            let slot = orig.get_mut(orig_pos)?;
            if slot.is_some() {
                return None;
            }
            *slot = Some(labels[j]);
        }
        orig.into_iter().collect()
    }

    #[test]
    fn a_valid_permutation_restores_the_pre_chain_order() {
        // perm[j] = original position of the block now at position j.
        // Chain order [0,1,2] with perm [2,0,1] came from [1,2,0].
        assert_eq!(rebuild(&[0, 1, 2], &[2, 0, 1]), Some(vec![1, 2, 0]));
    }

    #[test]
    fn a_repeated_position_is_rejected_not_panicked() {
        // The case the range check alone cannot catch: [0,0,1] is in range and
        // the right length, but leaves position 2 unfilled.  Before this was a
        // rejection it reached an `expect` and aborted the compilation.
        assert_eq!(rebuild(&[0, 1, 2], &[0, 0, 1]), None);
        assert_eq!(rebuild(&[0, 1], &[0, 0]), None);
    }

    #[test]
    fn out_of_range_and_wrong_length_are_rejected() {
        assert_eq!(rebuild(&[0, 1, 2], &[0, 1, 3]), None);
        assert_eq!(rebuild(&[0, 1, 2], &[0, 1]), None);
        assert_eq!(rebuild(&[0, 1], &[0, 1, 2]), None);
        // The identity is the valid base case, not a rejection.
        assert_eq!(rebuild(&[0, 1, 2], &[0, 1, 2]), Some(vec![0, 1, 2]));
    }

    fn block(label: u32) -> BasicBlock {
        BasicBlock {
            label: BlockId(label),
            instructions: Vec::new(),
            terminator: Terminator::Return(None),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        }
    }

    /// The real reconstruction must accept the records the layout pass actually
    /// produces (identity included) and hand back the block objects.
    #[test]
    fn reconstruction_over_ir_blocks_uses_the_permutation() {
        let blocks: Vec<BasicBlock> = (0..3).map(block).collect();
        let labels: Vec<u32> = blocks.iter().map(|b| b.label.0).collect();
        assert_eq!(labels, vec![0, 1, 2]);
        assert_eq!(rebuild(&labels, &[2, 0, 1]), Some(vec![1, 2, 0]));
        assert_eq!(rebuild(&labels, &[1, 1, 2]), None);
    }
}

#[cfg(test)]
mod adopt_chain_layout_tests {
    use super::adopt_chain_layout;

    /// (chain_count, orig_count, chain_stack, orig_stack, tie_to_chain)
    const NO_TIE: u64 = 128;

    #[test]
    fn a_strict_win_keeps_the_chain_order() {
        // 67 < 68: the historical rule and the tie rule agree, and the stack
        // band is the historical one.
        assert!(adopt_chain_layout(67, 68, 28, 28, true));
        assert!(adopt_chain_layout(67, 68, 28, 28, false));
    }

    #[test]
    fn a_strict_loss_keeps_the_append_order() {
        assert!(!adopt_chain_layout(68, 67, 28, 28, true));
        assert!(!adopt_chain_layout(68, 67, 28, 28, false));
    }

    #[test]
    fn a_tie_keeps_the_chain_order_when_it_costs_no_stack_traffic() {
        assert!(adopt_chain_layout(NO_TIE, NO_TIE, 28, 28, true));
        assert!(adopt_chain_layout(NO_TIE, NO_TIE, 27, 28, true));
    }

    #[test]
    fn a_tie_that_adds_a_single_stack_operand_is_refused() {
        // Strict on a tie: there is no placement win to trade the spill
        // against, so one extra stack operand is already too many.
        assert!(!adopt_chain_layout(NO_TIE, NO_TIE, 29, 28, true));
    }

    #[test]
    fn a_non_tie_win_keeps_the_historical_ten_percent_band() {
        // +2 stack operands on 28 is inside the band and is still adopted.
        assert!(adopt_chain_layout(67, 68, 30, 28, true));
        // +3 on 28 is outside it and is not.
        assert!(!adopt_chain_layout(67, 68, 31, 28, true));
    }

    #[test]
    fn the_kill_switch_restores_the_historical_tie_rule() {
        // With the switch, a tie is a loss whatever the stack term says, and
        // the historical band decides instead.
        assert!(!adopt_chain_layout(NO_TIE, NO_TIE, 28, 28, false));
        assert!(adopt_chain_layout(67, 68, 30, 28, false));
    }
}

#[cfg(test)]
mod masked_layout_selection_tests {
    use super::adopt_chain_layout_with_hot_traffic;
    #[test]
    fn cold_slots_need_a_strict_layout_win_and_no_extra_hot_stack_traffic() {
        assert!(adopt_chain_layout_with_hot_traffic(
            79,
            84,
            12,
            9,
            true,
            Some((0, 0))
        ));
        assert!(!adopt_chain_layout_with_hot_traffic(
            79,
            84,
            12,
            9,
            true,
            Some((1, 0))
        ));
        assert!(!adopt_chain_layout_with_hot_traffic(
            79, 84, 12, 9, true, None
        ));
        assert!(!adopt_chain_layout_with_hot_traffic(
            84,
            84,
            12,
            9,
            true,
            Some((0, 0))
        ));
        assert!(!adopt_chain_layout_with_hot_traffic(
            85,
            84,
            12,
            9,
            true,
            Some((0, 0))
        ));
    }
}

#[cfg(test)]
mod indexed_offset_dead_tests {
    use super::*;
    use crate::ir::reexports::BlockId;

    fn fixture() -> IrFunction {
        let mut f = IrFunction::new("shared_index".into(), IrType::Void, vec![], false);
        let add = |dest, lhs, rhs| Instruction::BinOp {
            dest: Value(dest),
            op: IrBinOp::Add,
            lhs: Operand::Value(Value(lhs)),
            rhs,
            ty: IrType::I64,
        };
        f.blocks.push(BasicBlock {
            label: BlockId(0),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
            instructions: vec![
                Instruction::GlobalAddr {
                    dest: Value(0),
                    name: "a".into(),
                },
                Instruction::Copy {
                    dest: Value(1),
                    src: Operand::Const(IrConst::I64(7)),
                },
                add(2, 1, Operand::Const(IrConst::I64(1))),
                add(3, 2, Operand::Value(Value(2))),
                Instruction::BinOp {
                    dest: Value(4),
                    op: IrBinOp::Shl,
                    lhs: Operand::Value(Value(3)),
                    rhs: Operand::Const(IrConst::I64(2)),
                    ty: IrType::I64,
                },
                add(5, 3, Operand::Const(IrConst::I64(1))),
                Instruction::BinOp {
                    dest: Value(6),
                    op: IrBinOp::Shl,
                    lhs: Operand::Value(Value(5)),
                    rhs: Operand::Const(IrConst::I64(2)),
                    ty: IrType::I64,
                },
                Instruction::GetElementPtr {
                    dest: Value(7),
                    base: Value(0),
                    offset: Operand::Value(Value(4)),
                    ty: IrType::Ptr,
                },
                Instruction::GetElementPtr {
                    dest: Value(8),
                    base: Value(0),
                    offset: Operand::Value(Value(6)),
                    ty: IrType::Ptr,
                },
            ],
            terminator: Terminator::Return(None),
        });
        f.next_value_id = 9;
        f.next_label = 1;
        f
    }

    fn folds() -> FxHashMap<u32, IndexedGepInfo> {
        [(7, 1, 4, 8), (8, 2, 6, 4)]
            .into_iter()
            .map(|(dest, index, off, disp)| {
                (
                    dest,
                    IndexedGepInfo {
                        base: Value(0),
                        index: Value(index),
                        index_ty: IrType::I64,
                        shift: 3,
                        disp,
                        orig_offset: Value(off),
                        access_tys: vec![IrType::F32],
                        feeds_store: false,
                    },
                )
            })
            .collect()
    }

    fn dead(
        f: &IrFunction,
        map: &FxHashMap<u32, IndexedGepInfo>,
        stores: &[u32],
    ) -> FxHashSet<u32> {
        dead_indexed_offset_producers(
            f,
            map,
            &map.keys().copied().collect(),
            &stores.iter().copied().collect(),
            &count_value_uses(f),
            &analyze_base_stability(f),
        )
    }

    #[test]
    fn preserves_indices_selected_by_other_folds() {
        let f = fixture();
        let d = dead(&f, &folds(), &[]);
        assert!(!d.contains(&1));
        assert!(!d.contains(&2), "odd-field SIB still reads i+1");
        for id in [3, 4, 5, 6] {
            assert!(d.contains(&id), "offset v{id} is still eliminated");
        }
    }

    fn shared_offset() -> (IrFunction, FxHashMap<u32, IndexedGepInfo>) {
        let mut f = fixture();
        // Both accesses use one scaled offset. Remove the unused odd chain.
        f.blocks[0]
            .instructions
            .retain(|i| !matches!(i.dest(), Some(Value(5 | 6))));
        if let Instruction::GetElementPtr { offset, .. } = &mut f.blocks[0].instructions[6] {
            *offset = Operand::Value(Value(4));
        } else {
            panic!("expected second GEP");
        }
        let mut m = folds();
        let first = m[&7].clone();
        m.insert(8, first);
        (f, m)
    }

    #[test]
    fn shared_offsets_reach_fixed_point_in_either_insertion_order() {
        let (f, m) = shared_offset();
        for order in [[7, 8], [8, 7]] {
            let map = order.into_iter().map(|id| (id, m[&id].clone())).collect();
            let d = dead(&f, &map, &[]);
            assert_eq!(d, [2, 3, 4].into_iter().collect());
        }
    }

    #[test]
    fn store_fallback_keeps_shared_offset_materialized() {
        let (f, m) = shared_offset();
        assert!(dead(&f, &m, &[8]).is_empty());
    }

    #[test]
    fn ordinary_use_keeps_offset_materialized() {
        let (mut f, m) = shared_offset();
        f.blocks[0].instructions.push(Instruction::Copy {
            dest: Value(9),
            src: Operand::Value(Value(4)),
        });
        f.next_value_id = 10;
        assert!(dead(&f, &m, &[]).is_empty());
    }

    fn alias(f: &mut IrFunction, map: &mut FxHashMap<u32, IndexedGepInfo>) {
        f.blocks[0].instructions.push(Instruction::Copy {
            dest: Value(9),
            src: Operand::Value(Value(7)),
        });
        f.next_value_id = 10;
        map.insert(9, map[&7].clone());
    }

    #[test]
    fn alias_metadata_must_not_double_credit_an_offset_use() {
        let (mut f, mut m) = shared_offset();
        alias(&mut f, &mut m);
        f.blocks[0].instructions.push(Instruction::Copy {
            dest: Value(10),
            src: Operand::Value(Value(4)),
        });
        f.next_value_id = 11;
        assert!(
            dead(&f, &m, &[]).is_empty(),
            "ordinary offset use survives alias folding"
        );
    }

    #[test]
    fn fallback_through_alias_keeps_original_offset() {
        let (mut f, mut m) = shared_offset();
        alias(&mut f, &mut m);
        assert!(
            dead(&f, &m, &[9]).is_empty(),
            "alias rematerialization needs orig_offset"
        );
    }

    #[test]
    fn side_effecting_offset_definition_is_never_suppressed() {
        let (mut f, m) = shared_offset();
        f.blocks[0].instructions[4] = Instruction::Load {
            dest: Value(4),
            ptr: Value(0),
            ty: IrType::I64,
            volatile: true,
            seg_override: crate::common::types::AddressSpace::Default,
        };
        assert!(dead(&f, &m, &[]).is_empty());
    }

    #[test]
    fn floating_conversion_is_not_an_effect_free_offset_producer() {
        let (mut f, m) = shared_offset();
        f.blocks[0].instructions[4] = Instruction::Cast {
            dest: Value(4),
            src: Operand::Const(IrConst::F64(1.25)),
            from_ty: IrType::F64,
            to_ty: IrType::I64,
        };
        assert!(dead(&f, &m, &[]).is_empty());
    }

    #[test]
    fn incomplete_use_metadata_must_fail_closed() {
        let (f, m) = shared_offset();
        let d = dead_indexed_offset_producers(
            &f,
            &m,
            &m.keys().copied().collect(),
            &FxHashSet::default(),
            &[],
            &analyze_base_stability(&f),
        );
        assert!(d.is_empty());
    }

    #[test]
    fn exhaustive_fold_alias_fallback_inventory_matches_slow_edge_oracle() {
        // Independent pull-style oracle: subtract actual removed GEP edges,
        // then repeatedly scan the remaining IR, rather than using a worklist.
        for alias_present in [false, true] {
            for ordinary_use in [false, true] {
                for fold_mask in 0..8 {
                    for fallback_mask in 0..8 {
                        let (mut f, mut m) = shared_offset();
                        if alias_present {
                            alias(&mut f, &mut m);
                        }
                        if ordinary_use {
                            f.blocks[0].instructions.push(Instruction::Copy {
                                dest: Value(10),
                                src: Operand::Value(Value(4)),
                            });
                            f.next_value_id = 11;
                        }
                        let folds: FxHashSet<u32> = (7..=9)
                            .filter(|id| m.contains_key(id) && fold_mask & (1 << (id - 7)) != 0)
                            .collect();
                        let fallback: FxHashSet<u32> = (7..=9)
                            .filter(|id| m.contains_key(id) && fallback_mask & (1 << (id - 7)) != 0)
                            .collect();
                        let uses = count_value_uses(&f);
                        let mut residual = uses.clone();
                        let protected: FxHashSet<u32> = m
                            .values()
                            .map(|i| i.index.0)
                            .chain(fallback.iter().map(|id| m[id].orig_offset.0))
                            .collect();
                        for inst in &f.blocks[0].instructions {
                            if let Instruction::GetElementPtr {
                                dest,
                                offset: Operand::Value(v),
                                ..
                            } = inst
                            {
                                if folds.contains(&dest.0) && !fallback.contains(&dest.0) {
                                    residual[v.0 as usize] -= 1;
                                }
                            }
                        }
                        let mut expected = FxHashSet::default();
                        loop {
                            let before = expected.len();
                            for inst in &f.blocks[0].instructions {
                                let Some(dest) = inst.dest() else {
                                    continue;
                                };
                                // This fixture's only candidate producers are 2,3,4.
                                if !(2..=4).contains(&dest.0)
                                    || protected.contains(&dest.0)
                                    || expected.contains(&dest.0)
                                    || residual[dest.0 as usize] != 0
                                {
                                    continue;
                                }
                                expected.insert(dest.0);
                                for_each_operand_in_instruction(inst, |op| {
                                    if let Operand::Value(v) = op {
                                        residual[v.0 as usize] -= 1;
                                    }
                                });
                            }
                            if before == expected.len() {
                                break;
                            }
                        }
                        let got = dead_indexed_offset_producers(
                            &f,
                            &m,
                            &folds,
                            &fallback,
                            &uses,
                            &analyze_base_stability(&f),
                        );
                        assert_eq!(
                            got, expected,
                            "alias={alias_present} ordinary={ordinary_use} folds={fold_mask} fallback={fallback_mask}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn ambiguous_definition_is_not_deleted() {
        let (mut f, m) = shared_offset();
        f.blocks[0].instructions.push(Instruction::Copy {
            dest: Value(4),
            src: Operand::Const(IrConst::I64(0)),
        });
        assert!(dead(&f, &m, &[]).is_empty());
    }
}

#[cfg(test)]
mod shifted_operand_fusion_tests {
    use super::*;
    use crate::ir::reexports::BlockId;

    fn bin(dest: u32, op: IrBinOp, lhs: Operand, rhs: Operand) -> Instruction {
        Instruction::BinOp {
            dest: Value(dest),
            op,
            lhs,
            rhs,
            ty: IrType::I64,
        }
    }

    fn v(id: u32) -> Operand {
        Operand::Value(Value(id))
    }

    fn block(instructions: Vec<Instruction>) -> BasicBlock {
        BasicBlock {
            label: BlockId(0),
            instructions,
            terminator: Terminator::Return(None),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        }
    }

    /// `[s = x << 3; d = op(..)]` with the shift used once.
    fn pair(op: IrBinOp, lhs: Operand, rhs: Operand) -> BasicBlock {
        block(vec![
            bin(10, IrBinOp::Shl, v(1), Operand::Const(IrConst::I64(3))),
            bin(11, op, lhs, rhs),
        ])
    }

    fn counts() -> Vec<u32> {
        let mut c = vec![0u32; 16];
        c[10] = 1;
        c
    }

    #[test]
    fn add_either_side_and_sub_right_side_fuse() {
        let c = counts();
        let k = || Operand::Const(IrConst::I64(5));
        for (op, lhs, rhs, fused) in [
            (IrBinOp::Add, v(2), v(10), true),
            (IrBinOp::Add, v(10), v(2), true),
            (IrBinOp::Sub, v(2), v(10), true),
            // No reverse subtract; a constant other operand stays an
            // immediate after the plain shift.
            (IrBinOp::Sub, v(10), v(2), false),
            (IrBinOp::Add, v(10), k(), false),
            (IrBinOp::Add, k(), v(10), false),
            (IrBinOp::Sub, k(), v(10), false),
            // The logical family is unchanged.
            (IrBinOp::Xor, v(10), v(2), true),
            (IrBinOp::And, v(2), v(10), true),
            (IrBinOp::Mul, v(2), v(10), false),
        ] {
            let b = pair(op, lhs, rhs);
            let got = detect_shifted_logical_fusions(&b, &c).contains(&1);
            assert_eq!(got, fused, "{op:?}");
        }
        // A shift with a second use is materialized anyway.
        let mut two = counts();
        two[10] = 2;
        assert!(detect_shifted_logical_fusions(&pair(IrBinOp::Add, v(2), v(10)), &two).is_empty());
    }

    #[test]
    fn claimed_adds_are_left_to_their_fusion() {
        let c = counts();
        let b = pair(IrBinOp::Add, v(2), v(10));
        let empty_set = FxHashSet::default();
        let empty_gap = FxHashMap::default();
        let empty_mul = FxHashMap::default();
        let claims = |branch_range, adds, mul_add| OtherFusionClaims {
            branch_range,
            conditional_increment_cmps: &empty_set,
            conditional_increment_adds: adds,
            cmp_select_fusions: &[],
            gap_add_fusions: &empty_gap,
            mul_add_fusions: mul_add,
        };
        assert!(
            shifted_operand_fusions(&b, &c, &claims(None, &empty_set, &empty_mul)).contains(&1)
        );
        let incr: FxHashSet<usize> = [1].into_iter().collect();
        assert!(shifted_operand_fusions(&b, &c, &claims(None, &incr, &empty_mul)).is_empty());
        let mut mul: FxHashMap<usize, MulAddFusion> = FxHashMap::default();
        mul.insert(
            0,
            MulAddFusion {
                partner_idx: 1,
                neg_product_idx: None,
                neg_result_idx: None,
                negate_product: false,
                negate_addend: false,
            },
        );
        assert!(shifted_operand_fusions(&b, &c, &claims(None, &empty_set, &mul)).is_empty());
        // The shift inside the branch range, or the add itself.
        assert!(
            shifted_operand_fusions(&b, &c, &claims(Some((0, 0)), &empty_set, &empty_mul))
                .is_empty()
        );
        assert!(
            shifted_operand_fusions(&b, &c, &claims(Some((1, 1)), &empty_set, &empty_mul))
                .is_empty()
        );
        // A logical partner keeps its fusion whatever the claims say.
        let x = pair(IrBinOp::Or, v(2), v(10));
        assert!(shifted_operand_fusions(&x, &c, &claims(None, &incr, &mul)).contains(&1));
    }

    #[test]
    fn adjacent_addr_producers_accepts_same_block_load_store_rmw_multi_use() {
        use crate::ir::reexports::{BasicBlock, BlockId, IrFunction, Terminator};
        let mut func = IrFunction::new("rmw".to_string(), IrType::Void, vec![], false);
        // Value(10) is multi-def (Phi-style base across two blocks)
        let b0 = BasicBlock {
            label: BlockId(0),
            instructions: vec![Instruction::Copy {
                dest: Value(10),
                src: Operand::Const(IrConst::I64(0)),
            }],
            terminator: Terminator::Branch(BlockId(1)),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        };
        let b1 = BasicBlock {
            label: BlockId(1),
            instructions: vec![
                Instruction::Copy {
                    dest: Value(10),
                    src: v(10),
                },
                Instruction::GetElementPtr {
                    dest: Value(20),
                    base: Value(10),
                    offset: Operand::Const(IrConst::I64(40)),
                    ty: IrType::Ptr,
                },
                Instruction::Load {
                    dest: Value(21),
                    ptr: Value(20),
                    ty: IrType::F64,
                    volatile: false,
                    seg_override: AddressSpace::Default,
                },
                Instruction::BinOp {
                    dest: Value(22),
                    op: IrBinOp::Add,
                    lhs: v(21),
                    rhs: Operand::Const(IrConst::F64(1.0)),
                    ty: IrType::F64,
                },
                Instruction::Store {
                    val: v(22),
                    ptr: Value(20),
                    ty: IrType::F64,
                    volatile: false,
                    seg_override: AddressSpace::Default,
                },
            ],
            terminator: Terminator::Return(None),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        };
        func.blocks = vec![b0, b1];
        func.next_value_id = 23;
        let use_counts = count_value_uses(&func);
        let stab = analyze_base_stability(&func);
        let map = build_gep_fold_map(&func, &use_counts, &stab);
        assert!(
            map.contains_key(&20),
            "2-use GEP feeding Load+Store in same block window must fold even with multi-def base"
        );
    }
}
