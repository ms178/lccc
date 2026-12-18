//! Collapse the canonical triangular reverse-prefix reduction.
//!
//! ```c
//! for (k = 1; k <= n; ++k)
//!     for (i = 0; i < k; ++i)
//!         sum += a[k - 1 - i];
//! ```
//!
//! The repeated, reversed prefixes contain the same mathematical terms as
//! `sum_prefix += a[j]; sum += sum_prefix;` for `j = 0..n-1`.  The latter is a
//! single linear scan instead of a triangular number of loads and additions.
//! This is an integer-reassociation transform, so it is deliberately limited
//! to strict signed-overflow semantics.  The prefix uses I64 (its absolute
//! bound is below 2^62); the total uses U32 because only its low 32 bits can
//! affect the I32 return.  Unsigned accumulation wraps by definition.  For any
//! defined source execution the exact total fits I32, so the narrowed return
//! is exact, while intermediate totals cannot introduce signed overflow.
//!
//! The matcher is intentionally structural and fail-closed: it requires the
//! complete two-loop CFG, a single non-volatile I32 load from the same
//! parameter at `k - 1 - i`, a zero-initialized I32 result, and no extra loop
//! effects.  It runs before vectorization so the new scan can use the ordinary
//! vectorizer and scalar cleanup passes.

use crate::common::fx_hash::FxHashSet;
use crate::common::types::{AddressSpace, IrType};
use crate::ir::analysis::CfgAnalysis;
use crate::ir::reexports::{
    BlockId, Instruction, IrBinOp, IrCmpOp, IrConst, IrFunction, Operand, Terminator, Value,
};
use crate::passes::loop_analysis::{self, NaturalLoop};

#[derive(Clone, Copy)]
struct Candidate {
    preheader: usize,
    outer_header: usize,
    body: usize,
    inner_header: usize,
    inner_body: usize,
    outer_latch: usize,
    exit: usize,
    array: Value,
    bound: Value,
}

macro_rules! reject_nest {
    ($debug:expr) => {{
        if $debug {
            lccc::cli::stderr_line(format_args!(
                "[TRI-REDUCE] rejected candidate at line {}",
                line!()
            ));
        }
        return None;
    }};
}

/// Rewrite one qualifying nest, if present.
pub(crate) fn run(func: &mut IrFunction, target: crate::backend::Target, debug: bool) -> usize {
    // The x86-64 implementation uses an I64 prefix and U32 modular result,
    // both native scalar types. Do not reassociate an explicitly wrapping
    // signed program: its defined per-operation wrap is not encoded in BinOp,
    // and preserving it is not worth weakening the legality check.
    if target != crate::backend::Target::X86_64
        || func.pass_policy.wrap_signed_overflow
        || func.return_type != IrType::I32
        || func.params.len() != 2
        || func.params[0].ty != IrType::Ptr
        || func.params[1].ty != IrType::I32
        || func.blocks.len() < 5
    {
        if debug {
            lccc::cli::stderr_line(format_args!(
                "[TRI-REDUCE] skip {} target={target:?} wrap={} ret={:?} params={} blocks={}",
                func.name,
                func.pass_policy.wrap_signed_overflow,
                func.return_type,
                func.params.len(),
                func.blocks.len()
            ));
        }
        return 0;
    }

    let cfg = CfgAnalysis::build(func);
    let loops = loop_analysis::merge_loops_by_header(loop_analysis::find_natural_loops(
        cfg.num_blocks,
        &cfg.preds,
        &cfg.succs,
        &cfg.idom,
    ));
    let mut outer_loops: Vec<_> = loops.iter().collect();
    outer_loops.sort_by_key(|lp| std::cmp::Reverse(lp.body.len()));

    for outer in outer_loops {
        if outer.body.len() != 5 {
            continue;
        }
        for inner in &loops {
            if inner.body.len() != 2 || !inner.is_subloop_of(outer) {
                continue;
            }
            if debug {
                lccc::cli::stderr_line(format_args!(
                    "[TRI-REDUCE] test {} outer={} inner={}",
                    func.name, outer.header, inner.header
                ));
            }
            let Some(candidate) = match_nest(func, &cfg, outer, inner, debug) else {
                if debug {
                    lccc::cli::stderr_line(format_args!(
                        "[TRI-REDUCE] no match {} outer={} inner={}",
                        func.name, outer.header, inner.header
                    ));
                }
                continue;
            };
            if rewrite(func, candidate) {
                if debug {
                    lccc::cli::stderr_line(format_args!(
                        "[TRI-REDUCE] collapsed {} outer={} inner={}",
                        func.name, outer.header, inner.header
                    ));
                }
                return 1;
            }
        }
    }
    0
}

fn match_nest(
    func: &IrFunction,
    cfg: &CfgAnalysis,
    outer: &NaturalLoop,
    inner: &NaturalLoop,
    debug: bool,
) -> Option<Candidate> {
    let labels = crate::ir::analysis::build_label_map(func);
    let outer_header = outer.header;
    let inner_header = inner.header;
    let outer_latch = outer.single_latch(&cfg.preds)?;
    let inner_body = inner.single_latch(&cfg.preds)?;
    if inner_body == inner_header || !inner.body.contains(&inner_body) {
        reject_nest!(debug);
    }
    let preheader = outer.find_preheader(&cfg.preds)?;
    if outer.body.contains(&preheader)
        || branch_target(&func.blocks[preheader].terminator)? != func.blocks[outer_header].label
    {
        reject_nest!(debug);
    }

    // The outer test's true arm enters a one-block setup which initializes the
    // inner loop; its false arm is the sole return block.
    let (outer_cond, body_label, exit_label) = match &func.blocks[outer_header].terminator {
        Terminator::CondBranch {
            cond: Operand::Value(cond),
            true_label,
            false_label,
        } => (*cond, *true_label, *false_label),
        _ => return None,
    };
    let body = *labels.get(&body_label)?;
    let exit = *labels.get(&exit_label)?;
    if body == outer_header
        || outer.body.len() != 5
        || !outer.body.contains(&body)
        || outer.body.contains(&exit)
        || inner.header == outer_header
        || !inner.body.contains(&inner_header)
    {
        reject_nest!(debug);
    }

    // Exact control-flow shape; this excludes extra exits, side entries,
    // traps, and loop bodies whose side effects would be reordered/removed.
    if branch_target(&func.blocks[body].terminator)? != func.blocks[inner_header].label
        || branch_target(&func.blocks[inner_body].terminator)? != func.blocks[inner_header].label
        || branch_target(&func.blocks[outer_latch].terminator)? != func.blocks[outer_header].label
    {
        reject_nest!(debug);
    }
    let (inner_cond, inner_body_label, inner_exit_label) =
        match &func.blocks[inner_header].terminator {
            Terminator::CondBranch {
                cond: Operand::Value(cond),
                true_label,
                false_label,
            } => (*cond, *true_label, *false_label),
            _ => return None,
        };
    if inner_body_label != func.blocks[inner_body].label
        || inner_exit_label != func.blocks[outer_latch].label
        || exit == body
    {
        reject_nest!(debug);
    }

    let expected_outer: FxHashSet<usize> =
        [outer_header, body, inner_header, inner_body, outer_latch]
            .into_iter()
            .collect();
    let expected_inner: FxHashSet<usize> = [inner_header, inner_body].into_iter().collect();
    if outer.body != expected_outer || inner.body != expected_inner {
        reject_nest!(debug);
    }
    if !row_is(&cfg.succs, outer_header, &[body, exit])
        || !row_is(&cfg.succs, body, &[inner_header])
        || !row_is(&cfg.succs, inner_header, &[inner_body, outer_latch])
        || !row_is(&cfg.succs, inner_body, &[inner_header])
        || !row_is(&cfg.succs, outer_latch, &[outer_header])
        || !row_is(&cfg.succs, preheader, &[outer_header])
        || !row_is(&cfg.preds, outer_header, &[preheader, outer_latch])
        || !row_is(&cfg.preds, body, &[outer_header])
        || !row_is(&cfg.preds, inner_header, &[body, inner_body])
        || !row_is(&cfg.preds, inner_body, &[inner_header])
        || !row_is(&cfg.preds, outer_latch, &[inner_header])
        || !row_is(&cfg.preds, exit, &[outer_header])
    {
        reject_nest!(debug);
    }

    let array = param_ref(func, 0, IrType::Ptr)?;
    let bound = param_ref(func, 1, IrType::I32)?;

    // Both loop headers have exactly two I32 phis and their one branch test.
    let outer_block = &func.blocks[outer_header];
    let inner_block = &func.blocks[inner_header];
    if outer_block.instructions.len() != 3 || inner_block.instructions.len() != 3 {
        reject_nest!(debug);
    }
    let (outer_index, outer_bound) = compare_operands(outer_block, outer_cond, IrCmpOp::Sle)?;
    if outer_bound != bound {
        reject_nest!(debug);
    }
    let (outer_phi_a, outer_phi_b) = two_i32_phis(outer_block)?;
    let outer_sum = if outer_phi_a == outer_index {
        outer_phi_b
    } else if outer_phi_b == outer_index {
        outer_phi_a
    } else {
        reject_nest!(debug);
    };
    let (inner_index, inner_bound) = compare_operands(inner_block, inner_cond, IrCmpOp::Slt)?;
    if inner_bound != outer_index {
        reject_nest!(debug);
    }
    let (inner_phi_a, inner_phi_b) = two_i32_phis(inner_block)?;
    let inner_sum = if inner_phi_a == inner_index {
        inner_phi_b
    } else if inner_phi_b == inner_index {
        inner_phi_a
    } else {
        reject_nest!(debug);
    };

    let pre_label = func.blocks[preheader].label;
    let body_block_label = func.blocks[body].label;
    let inner_body_label = func.blocks[inner_body].label;
    let outer_latch_label = func.blocks[outer_latch].label;

    // Outer k starts at one and advances by one after the inner loop.  The
    // accumulated result is zero-initialized and is exactly what the function
    // returns after the nest.
    let (outer_index_phi_ty, outer_index_incoming) = phi(func, outer_header, outer_index)?;
    let (outer_sum_phi_ty, outer_sum_incoming) = phi(func, outer_header, outer_sum)?;
    if outer_index_phi_ty != IrType::I32
        || outer_sum_phi_ty != IrType::I32
        || !is_phi_const_from(&outer_index_incoming, pre_label, 1)
        || !is_phi_const_from(&outer_sum_incoming, pre_label, 0)
    {
        reject_nest!(debug);
    }
    // The latch is removed by the rewrite, so it must contain only the
    // induction update: a call, volatile access, or any other instruction
    // would be an observable effect that cannot be discarded.
    if func.blocks[outer_latch].instructions.len() != 1 {
        reject_nest!(debug);
    }
    let outer_next = add_one_def(func, outer_latch, outer_index)?;
    if phi_value_from(&outer_index_incoming, outer_latch_label)? != outer_next {
        reject_nest!(debug);
    }
    if !func.blocks[exit].instructions.is_empty()
        || !matches!(&func.blocks[exit].terminator, Terminator::Return(Some(Operand::Value(v))) if *v == outer_sum)
    {
        reject_nest!(debug);
    }

    // Inner i starts at zero; the inner accumulator starts from the current
    // outer accumulator and feeds its final value back to the outer loop.
    let (inner_index_phi_ty, inner_index_incoming) = phi(func, inner_header, inner_index)?;
    let (inner_sum_phi_ty, inner_sum_incoming) = phi(func, inner_header, inner_sum)?;
    if inner_index_phi_ty != IrType::I32
        || inner_sum_phi_ty != IrType::I32
        || !is_phi_const_from(&inner_index_incoming, body_block_label, 0)
        || phi_value_from(&inner_sum_incoming, body_block_label)? != outer_sum
        || phi_value_from(&outer_sum_incoming, outer_latch_label)? != inner_sum
    {
        reject_nest!(debug);
    }

    // The setup computes anchor = k - 1.  The body reads exactly
    // array[anchor - i], adds it to the inner sum, increments i, and branches
    // back.  No other operation is allowed in either block.
    let anchor = sub_one_def(func, body, outer_index)?;
    if func.blocks[body].instructions.len() != 1 || func.blocks[inner_body].instructions.len() != 7
    {
        reject_nest!(debug);
    }
    let inner_next = add_one_def(func, inner_body, inner_index)?;
    if phi_value_from(&inner_index_incoming, inner_body_label)? != inner_next {
        reject_nest!(debug);
    }
    let load = func.blocks[inner_body]
        .instructions
        .iter()
        .find_map(|inst| match inst {
            Instruction::Load {
                dest,
                ptr,
                ty: IrType::I32,
                seg_override: AddressSpace::Default,
                volatile: false,
            } => Some((*dest, *ptr)),
            _ => None,
        })?;
    let (load_value, load_ptr) = load;
    let gep = def_in_block(func, inner_body, load_ptr)?;
    let offset = match gep {
        Instruction::GetElementPtr {
            base,
            offset: Operand::Value(offset),
            ty: IrType::Ptr,
            ..
        } if *base == array => *offset,
        _ => return None,
    };
    let shift = def_in_block(func, inner_body, offset)?;
    let cast_index = match shift {
        Instruction::BinOp {
            dest,
            op: IrBinOp::Shl,
            lhs: Operand::Value(lhs),
            rhs: Operand::Const(IrConst::I64(2)),
            ty: IrType::I64,
        } if *dest == offset => *lhs,
        _ => return None,
    };
    let cast = def_in_block(func, inner_body, cast_index)?;
    let index_expr = match cast {
        Instruction::Cast {
            dest,
            src: Operand::Value(src),
            from_ty: IrType::I32,
            to_ty: IrType::I64,
        } if *dest == cast_index => *src,
        _ => return None,
    };
    match def_in_block(func, inner_body, index_expr)? {
        Instruction::BinOp {
            op: IrBinOp::Sub,
            lhs: Operand::Value(lhs),
            rhs: Operand::Value(rhs),
            ty: IrType::I32,
            ..
        } if *lhs == anchor && *rhs == inner_index => {}
        _ => return None,
    }
    let sum_next = accumulator_add(func, inner_body, inner_sum, load_value)?;
    if phi_value_from(&inner_sum_incoming, inner_body_label)? != sum_next {
        reject_nest!(debug);
    }

    // A removed loop label or SSA value must not be observable elsewhere (in
    // particular through computed goto or an out-of-loop use of an induction
    // value). The sole allowed use at the exit is the return checked above.
    let removed = [inner_header, inner_body, outer_latch];
    if !no_escaping_references(func, outer, exit, &removed) {
        reject_nest!(debug);
    }

    Some(Candidate {
        preheader,
        outer_header,
        body,
        inner_header,
        inner_body,
        outer_latch,
        exit,
        array,
        bound,
    })
}

fn no_escaping_references(
    func: &IrFunction,
    outer: &NaturalLoop,
    exit: usize,
    removed: &[usize],
) -> bool {
    let removed_labels: FxHashSet<BlockId> = removed
        .iter()
        .map(|&block| func.blocks[block].label)
        .collect();
    if func
        .global_init_label_blocks
        .iter()
        .any(|label| removed_labels.contains(label))
    {
        return false;
    }
    for (block_index, block) in func.blocks.iter().enumerate() {
        if outer.body.contains(&block_index) || block_index == exit {
            continue;
        }
        for inst in &block.instructions {
            match inst {
                Instruction::LabelAddr { label, .. } if removed_labels.contains(label) => {
                    return false;
                }
                Instruction::InlineAsm { goto_labels, .. }
                    if goto_labels
                        .iter()
                        .any(|(_, label)| removed_labels.contains(label)) =>
                {
                    return false;
                }
                _ => {}
            }
        }
        let mut bad_target = false;
        block.terminator.for_each_target(|label| {
            bad_target |= removed_labels.contains(&label);
        });
        if bad_target {
            return false;
        }
    }
    let old_values: FxHashSet<u32> = outer
        .body
        .iter()
        .flat_map(|&block| func.blocks[block].instructions.iter())
        .filter_map(Instruction::dest)
        .map(|value| value.0)
        .collect();
    for (block_index, block) in func.blocks.iter().enumerate() {
        if outer.body.contains(&block_index) || block_index == exit {
            continue;
        }
        if block.instructions.iter().any(|inst| {
            inst.used_values()
                .iter()
                .any(|value| old_values.contains(value))
        }) || block
            .terminator
            .used_values()
            .iter()
            .any(|value| old_values.contains(value))
        {
            return false;
        }
    }
    true
}

fn rewrite(func: &mut IrFunction, candidate: Candidate) -> bool {
    let next = func.sound_next_value_id();
    let Some(final_next) = next.checked_add(14) else {
        return false;
    };
    let mut id = next;
    let mut fresh = || {
        let value = Value(id);
        id += 1;
        value
    };
    let index = fresh();
    let prefix = fresh();
    let total = fresh();
    let condition = fresh();
    let index64 = fresh();
    let byte_offset = fresh();
    let element_ptr = fresh();
    let element = fresh();
    let element64 = fresh();
    let next_prefix = fresh();
    let prefix_u32 = fresh();
    let next_total = fresh();
    let next_index = fresh();
    let result = fresh();
    debug_assert_eq!(id, final_next);

    let pre_label = func.blocks[candidate.preheader].label;
    let header_label = func.blocks[candidate.outer_header].label;
    let body_label = func.blocks[candidate.body].label;
    let exit_label = func.blocks[candidate.exit].label;

    let header = &mut func.blocks[candidate.outer_header];
    header.replace_insts_synthesized(vec![
        Instruction::Phi {
            dest: index,
            ty: IrType::I32,
            incoming: vec![
                (Operand::Const(IrConst::I32(0)), pre_label),
                (Operand::Value(next_index), body_label),
            ],
        },
        Instruction::Phi {
            dest: prefix,
            ty: IrType::I64,
            incoming: vec![
                (Operand::Const(IrConst::I64(0)), pre_label),
                (Operand::Value(next_prefix), body_label),
            ],
        },
        Instruction::Phi {
            dest: total,
            ty: IrType::U32,
            incoming: vec![
                (Operand::Const(IrConst::I32(0)), pre_label),
                (Operand::Value(next_total), body_label),
            ],
        },
        Instruction::Cmp {
            dest: condition,
            op: IrCmpOp::Slt,
            lhs: Operand::Value(index),
            rhs: Operand::Value(candidate.bound),
            ty: IrType::I32,
        },
    ]);
    header.terminator = Terminator::CondBranch {
        cond: Operand::Value(condition),
        true_label: body_label,
        false_label: exit_label,
    };

    let body = &mut func.blocks[candidate.body];
    body.replace_insts_synthesized(vec![
        Instruction::Cast {
            dest: index64,
            src: Operand::Value(index),
            from_ty: IrType::I32,
            to_ty: IrType::I64,
        },
        Instruction::BinOp {
            dest: byte_offset,
            op: IrBinOp::Shl,
            lhs: Operand::Value(index64),
            rhs: Operand::Const(IrConst::I64(2)),
            ty: IrType::I64,
        },
        Instruction::GetElementPtr {
            dest: element_ptr,
            base: candidate.array,
            offset: Operand::Value(byte_offset),
            ty: IrType::Ptr,
        },
        Instruction::Load {
            dest: element,
            ptr: element_ptr,
            ty: IrType::I32,
            seg_override: AddressSpace::Default,
            volatile: false,
        },
        Instruction::Cast {
            dest: element64,
            src: Operand::Value(element),
            from_ty: IrType::I32,
            to_ty: IrType::I64,
        },
        Instruction::BinOp {
            dest: next_prefix,
            op: IrBinOp::Add,
            lhs: Operand::Value(prefix),
            rhs: Operand::Value(element64),
            ty: IrType::I64,
        },
        Instruction::Cast {
            dest: prefix_u32,
            src: Operand::Value(next_prefix),
            from_ty: IrType::I64,
            to_ty: IrType::U32,
        },
        Instruction::BinOp {
            dest: next_total,
            op: IrBinOp::Add,
            lhs: Operand::Value(total),
            rhs: Operand::Value(prefix_u32),
            ty: IrType::U32,
        },
        Instruction::BinOp {
            dest: next_index,
            op: IrBinOp::Add,
            lhs: Operand::Value(index),
            rhs: Operand::Const(IrConst::I32(1)),
            ty: IrType::I32,
        },
    ]);
    body.terminator = Terminator::Branch(header_label);

    let exit = &mut func.blocks[candidate.exit];
    exit.replace_insts_synthesized(vec![Instruction::Cast {
        dest: result,
        src: Operand::Value(total),
        from_ty: IrType::U32,
        to_ty: IrType::I32,
    }]);
    exit.terminator = Terminator::Return(Some(Operand::Value(result)));

    let removed_labels: FxHashSet<BlockId> = [
        func.blocks[candidate.inner_header].label,
        func.blocks[candidate.inner_body].label,
        func.blocks[candidate.outer_latch].label,
    ]
    .into_iter()
    .collect();
    func.blocks
        .retain(|block| !removed_labels.contains(&block.label));
    for block in &mut func.blocks {
        for inst in &mut block.instructions {
            if let Instruction::Phi { incoming, .. } = inst {
                incoming.retain(|(_, label)| !removed_labels.contains(label));
            }
        }
    }
    func.next_value_id = final_next;
    true
}

fn branch_target(term: &Terminator) -> Option<BlockId> {
    match term {
        Terminator::Branch(target) => Some(*target),
        _ => None,
    }
}

fn row_is(adj: &crate::ir::analysis::FlatAdj, row: usize, expected: &[usize]) -> bool {
    let actual = adj.row(row);
    actual.len() == expected.len() && expected.iter().all(|&item| actual.contains(&(item as u32)))
}

fn param_ref(func: &IrFunction, param_idx: usize, ty: IrType) -> Option<Value> {
    let mut found = None;
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::ParamRef {
                dest,
                param_idx: actual_idx,
                ty: actual_ty,
            } = inst
            {
                if *actual_idx == param_idx {
                    if *actual_ty != ty || found.is_some() {
                        return None;
                    }
                    found = Some(*dest);
                }
            }
        }
    }
    found
}

fn two_i32_phis(block: &crate::ir::reexports::BasicBlock) -> Option<(Value, Value)> {
    let phis: Vec<Value> = block
        .instructions
        .iter()
        .filter_map(|inst| match inst {
            Instruction::Phi {
                dest,
                ty: IrType::I32,
                incoming,
            } if incoming.len() == 2 => Some(*dest),
            _ => None,
        })
        .collect();
    if phis.len() == 2 {
        Some((phis[0], phis[1]))
    } else {
        None
    }
}

fn compare_operands(
    block: &crate::ir::reexports::BasicBlock,
    condition: Value,
    op: IrCmpOp,
) -> Option<(Value, Value)> {
    block.instructions.iter().find_map(|inst| match inst {
        Instruction::Cmp {
            dest,
            op: actual_op,
            lhs: Operand::Value(lhs),
            rhs: Operand::Value(rhs),
            ty: IrType::I32,
        } if *dest == condition && *actual_op == op => Some((*lhs, *rhs)),
        _ => None,
    })
}

fn phi(func: &IrFunction, block: usize, dest: Value) -> Option<(IrType, Vec<(Operand, BlockId)>)> {
    func.blocks[block]
        .instructions
        .iter()
        .find_map(|inst| match inst {
            Instruction::Phi {
                dest: actual,
                ty,
                incoming,
            } if *actual == dest && incoming.len() == 2 => Some((*ty, incoming.clone())),
            _ => None,
        })
}

fn phi_value_from(incoming: &[(Operand, BlockId)], label: BlockId) -> Option<Value> {
    let mut found = None;
    for (op, predecessor) in incoming {
        if *predecessor == label {
            if found.is_some() {
                return None;
            }
            found = match op {
                Operand::Value(value) => Some(*value),
                Operand::Const(_) => return None,
            };
        }
    }
    found
}

fn is_phi_const_from(incoming: &[(Operand, BlockId)], label: BlockId, value: i32) -> bool {
    let mut matches = incoming
        .iter()
        .filter(|(_, predecessor)| *predecessor == label);
    matches.next().is_some_and(
        |(op, _)| matches!(op, Operand::Const(IrConst::I32(actual)) if *actual == value),
    ) && matches.next().is_none()
}

fn def_in_block(func: &IrFunction, block: usize, value: Value) -> Option<&Instruction> {
    func.blocks[block]
        .instructions
        .iter()
        .find(|inst| inst.dest() == Some(value))
}

fn add_one_def(func: &IrFunction, block: usize, value: Value) -> Option<Value> {
    let mut result = None;
    for inst in &func.blocks[block].instructions {
        if let Instruction::BinOp {
            dest,
            op: IrBinOp::Add,
            lhs,
            rhs,
            ty: IrType::I32,
        } = inst
        {
            let adds_value = matches!(lhs, Operand::Value(v) if *v == value)
                && matches!(rhs, Operand::Const(IrConst::I32(1)))
                || matches!(rhs, Operand::Value(v) if *v == value)
                    && matches!(lhs, Operand::Const(IrConst::I32(1)));
            if adds_value {
                if result.replace(*dest).is_some() {
                    return None;
                }
            }
        }
    }
    result
}

fn sub_one_def(func: &IrFunction, block: usize, value: Value) -> Option<Value> {
    let mut result = None;
    for inst in &func.blocks[block].instructions {
        if let Instruction::BinOp {
            dest,
            op: IrBinOp::Sub,
            lhs: Operand::Value(lhs),
            rhs: Operand::Const(IrConst::I32(1)),
            ty: IrType::I32,
        } = inst
        {
            if *lhs == value {
                if result.replace(*dest).is_some() {
                    return None;
                }
            }
        }
    }
    result
}

fn accumulator_add(func: &IrFunction, block: usize, acc: Value, addend: Value) -> Option<Value> {
    let mut result = None;
    for inst in &func.blocks[block].instructions {
        if let Instruction::BinOp {
            dest,
            op: IrBinOp::Add,
            lhs,
            rhs,
            ty: IrType::I32,
        } = inst
        {
            let matches = (matches!(lhs, Operand::Value(v) if *v == acc)
                && matches!(rhs, Operand::Value(v) if *v == addend))
                || (matches!(rhs, Operand::Value(v) if *v == acc)
                    && matches!(lhs, Operand::Value(v) if *v == addend));
            if matches {
                if result.replace(*dest).is_some() {
                    return None;
                }
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_prefix_fits_i64_for_an_i32_trip_count() {
        // Even with INT_MIN at every element, an I32-sized prefix is smaller
        // than 2^62. The running prefix therefore never overflows its signed
        // I64 representation; the returned I32 sum is accumulated unsigned.
        let n = i32::MAX as i128;
        let prefix_bound = n * (i32::MIN as i128).abs();
        assert!(prefix_bound < (1i128 << 62));
    }
}
