//! Bounded CFG expansion for a measured head-query fast path. The original
//! call remains reachable at mapped address zero; no dereference UB is used.

use super::rewrite::NullGuard;
use crate::common::types::IrType;
use crate::ir::reexports::{
    BasicBlock, BlockId, Instruction, IrCmpOp, IrConst, IrFunction, Operand, Terminator,
};

pub(super) fn splittable(func: &IrFunction) -> bool {
    // Keep edge-sensitive asm-goto and computed-goto functions unchanged.
    // Also leave malformed provenance for the verifier, never repair it by
    // truncating a drifted list while moving instructions into fresh blocks.
    func.blocks.iter().all(|block| {
        (block.source_spans.is_empty() || block.spans_parallel())
            && block.inline_ids_consistent()
            && !matches!(block.terminator, Terminator::IndirectBranch { .. })
            && !block.instructions.iter().any(|i| {
                matches!(i, Instruction::InlineAsm { goto_labels, .. } if !goto_labels.is_empty())
            })
    })
}

pub(super) fn apply(
    func: &mut IrFunction,
    bi: usize,
    at: usize,
    fast_insts: Vec<Instruction>,
    guard: NullGuard,
    first_label: u32,
) {
    // Labels and values were checked/reserved transactionally before any edit.
    // Reverse application keeps all earlier (block, instruction) indices valid.
    let (fast, slow, join) = (
        BlockId(first_label),
        BlockId(first_label + 1),
        BlockId(first_label + 2),
    );
    let block = &mut func.blocks[bi];
    let before = block.label;
    let (spans, ids) = (block.spans_parallel(), block.inline_ids_parallel());
    let (span, inline) = (block.span_at(at), block.inline_id_at(at));
    let tail_insts = block.instructions.split_off(at + 1);
    let tail_spans = if spans {
        block.source_spans.split_off(at + 1)
    } else {
        vec![]
    };
    let tail_ids = if ids {
        block.source_inline_ids.split_off(at + 1)
    } else {
        vec![]
    };
    block.instructions.pop();
    if spans {
        block.source_spans.pop();
    }
    if ids {
        block.source_inline_ids.pop();
    }
    block.instructions.push(Instruction::Cmp {
        dest: guard.condition,
        op: IrCmpOp::Eq,
        lhs: guard.source,
        rhs: Operand::Const(IrConst::ptr_int(0)),
        ty: IrType::Ptr,
    });
    if spans {
        block.source_spans.push(span);
    }
    if ids {
        block.source_inline_ids.push(inline);
    }
    let old_term = std::mem::replace(
        &mut block.terminator,
        Terminator::CondBranch {
            cond: Operand::Value(guard.condition),
            true_label: slow,
            false_label: fast,
        },
    );
    if let Some(old_span) = func.terminator_spans.span_of(before, &old_term) {
        let old_inline = func.terminator_spans.inline_of(before, &old_term);
        func.terminator_spans
            .record_inline(join, old_span, old_inline, &old_term);
    }
    // No instruction-level/indirect edges survive the eligibility proof.
    // Every old outgoing edge, including a self-loop or duplicate switch
    // target, now comes from the join. Do this before adding the new PHI.
    for block in &mut func.blocks {
        for inst in &mut block.instructions {
            if let Instruction::Phi { incoming, .. } = inst {
                for (_, label) in incoming {
                    if *label == before {
                        *label = join;
                    }
                }
            }
        }
    }
    let generated = |label, instructions: Vec<Instruction>, terminator| {
        let n = instructions.len();
        BasicBlock {
            label,
            instructions,
            terminator,
            source_spans: if spans { vec![span; n] } else { vec![] },
            source_inline_ids: if ids { vec![inline; n] } else { vec![] },
        }
    };
    let hot = generated(fast, fast_insts, Terminator::Branch(join));
    let cold = generated(slow, guard.fallback, Terminator::Branch(join));
    let mut continuation = generated(
        join,
        vec![Instruction::Phi {
            dest: guard.dest,
            ty: IrType::I32,
            incoming: vec![
                (Operand::Value(guard.fast), fast),
                (Operand::Value(guard.slow), slow),
            ],
        }],
        old_term,
    );
    continuation.instructions.extend(tail_insts);
    continuation.source_spans.extend(tail_spans);
    continuation.source_inline_ids.extend(tail_ids);
    // Put the common path next to its continuation; the out-of-line cold
    // block keeps the hot path free of an unconditional branch around it.
    func.blocks.splice(bi + 1..bi + 1, [hot, continuation]);
    func.blocks.push(cold);
}
