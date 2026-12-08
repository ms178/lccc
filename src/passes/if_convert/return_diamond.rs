//! Return-diamond if-conversion: `if (c) return a; return b;` as one `ret`.
//!
//! The merge-based diamond converter needs a block both arms branch to. A
//! ternary-shaped early return has none: each arm ends in its own `ret`.
//!
//! ```text
//!     pred:  condbr %c, T, F
//!     T:     %a = ...pure...; ret %a
//!     F:     %b = ...pure...; ret %b
//! ```
//!
//! The branch then survives as a conditional jump to two returns, where GCC
//! and Clang emit one `cmov` on the way to one `ret` (`utf8_tgt` in the LLVM
//! missed-optimization corpus: lccc 7 instructions, GCC 6, Clang 5). This
//! module converts that shape to
//!
//! ```text
//!     pred:  ...hoisted T and F...; %s = select %c, %a, %b; ret %s
//! ```
//!
//! and leaves the arms unreachable for the CFG cleanup to delete.
//!
//! Admission is fail-closed and reuses the merge converter's gates: both arm
//! regions are single-entry chains of side-effect-free, speculatable blocks,
//! within the same speculation budget; the pred is not decided on entry (a
//! branch that the threaders resolve must stay a branch, see
//! `branch_is_decided_on_entry`); the function returns a scalar and not via a
//! hidden sret pointer; and each arm's exit is a value return. A void return,
//! a 128-bit or long-double return, or an arm that calls, stores or loads
//! unguarded is refused, and so is any arm whose exit does not return.
//!
//! The operands of a `Select` take their width from the `Select` (`ty`), the
//! same convention the merge converter relies on. The front end casts a
//! `return` expression to the function's return type before the `ret`, so
//! both arm values already have that width.

use super::*;

/// A planned return-form conversion. The arms' instructions are hoisted into
/// the pred, the pred selects between the two returned values and returns the
/// result.
pub(super) struct ReturnDiamond {
    /// The block holding the `condbr`; it becomes the single return.
    pub pred_idx: usize,
    /// The condition the `condbr` tests.
    pub cond: Operand,
    /// The function's return type: the width of the `Select`.
    pub ret_ty: IrType,
    /// The value the true arm returns (its exit block's `ret`).
    pub true_val: Operand,
    /// The value the false arm returns.
    pub false_val: Operand,
    /// Instructions of the true arm region, in execution order.
    pub true_arm_insts: Vec<Instruction>,
    /// Instructions of the false arm region, in execution order.
    pub false_arm_insts: Vec<Instruction>,
    /// Every block of the true arm region (head first); all are cleared and
    /// made unreachable by `apply_return_diamond`.
    pub true_arm_blocks: Vec<usize>,
    /// Every block of the false arm region.
    pub false_arm_blocks: Vec<usize>,
}

/// Whether a function with this return type can return a `Select` result.
///
/// Integers up to 64 bits, pointers and binary32/binary64 are moved by the
/// `Select` lowering (the merge converter already selects these types). Refused:
/// 128-bit integers and long double, which need multi-register handling
/// `Select` does not provide; the decimal bit containers `D32`/`D64`, which are
/// neither signed nor unsigned and so fail `is_integer`; and `void`, which has
/// no value to select.
fn return_type_is_selectable(ty: IrType) -> bool {
    match ty {
        IrType::Void => false,
        IrType::Ptr | IrType::F32 | IrType::F64 => true,
        _ => ty.is_integer() && !ty.is_128bit() && !ty.is_long_double(),
    }
}

/// The value an arm's exit block returns, or `None` when the exit does not
/// return a value (a branch onward, a void `ret`, an unreachable exit).
fn returned_value(block: &BasicBlock) -> Option<Operand> {
    match &block.terminator {
        Terminator::Return(Some(op)) => Some(*op),
        _ => None,
    }
}

/// Detect a return diamond whose pred is `pred_idx`.
pub(super) fn detect_return_diamond(ctx: &IfConvCtx<'_>, pred_idx: usize) -> Option<ReturnDiamond> {
    let func = ctx.func;
    let pred_block = &func.blocks[pred_idx];
    if branch_reads_asm_goto_flag(ctx, pred_idx) {
        return None;
    }
    let Terminator::CondBranch {
        cond,
        true_label,
        false_label,
    } = &pred_block.terminator
    else {
        return None;
    };
    // A struct return travels through a hidden pointer, so its `ret` value is
    // not the value the arms compute. Refuse it.
    if func.uses_sret || !return_type_is_selectable(func.return_type) {
        return None;
    }
    if is_constant_condition(pred_block, cond) {
        return None;
    }
    let true_idx = *ctx.label_to_idx.get(true_label)?;
    let false_idx = *ctx.label_to_idx.get(false_label)?;
    if true_idx == false_idx || true_idx == pred_idx || false_idx == pred_idx {
        return None;
    }
    // Both arm heads are entered only from the pred: nothing else reaches
    // them, so their regions execute exactly when the pred's branch does.
    let preds = &ctx.preds;
    if preds.len(true_idx) != 1
        || preds.len(false_idx) != 1
        || preds.row(true_idx)[0] as usize != pred_idx
        || preds.row(false_idx)[0] as usize != pred_idx
    {
        return None;
    }

    // Each arm is a single-entry straight-line region (`walk_arm`). Its exit
    // must RETURN: a region that branches on reaches a merge, which is the
    // merge converter's business, not this one's.
    let true_arm = walk_arm(ctx, true_idx, pred_idx, false_idx)?;
    let false_arm = walk_arm(ctx, false_idx, pred_idx, true_idx)?;
    if true_arm.target.is_some() || false_arm.target.is_some() {
        return None;
    }
    let true_val = returned_value(&func.blocks[true_arm.exit])?;
    let false_val = returned_value(&func.blocks[false_arm.exit])?;

    // The same speculation gates as the merge converter, applied to every
    // block of both regions.
    if !true_arm
        .blocks
        .iter()
        .all(|&b| arm_is_speculatable(ctx, &func.blocks[b], pred_idx, Some(false_idx)))
        || !false_arm
            .blocks
            .iter()
            .all(|&b| arm_is_speculatable(ctx, &func.blocks[b], pred_idx, Some(true_idx)))
    {
        return None;
    }
    let true_budget = speculative_arm_budget(ctx, pred_idx, cond, true);
    let false_budget = speculative_arm_budget(ctx, pred_idx, cond, false);
    if true_arm.effective_len > true_budget || false_arm.effective_len > false_budget {
        return None;
    }

    // Fail closed where threading wins: a branch the entry already decides
    // is sent to its arm by the jump threaders at no cost, and a select would
    // compute both arms on a path that needed neither.
    if branch_is_decided_on_entry(pred_block) {
        return None;
    }

    Some(ReturnDiamond {
        pred_idx,
        cond: *cond,
        ret_ty: func.return_type,
        true_val,
        false_val,
        true_arm_insts: true_arm.insts,
        false_arm_insts: false_arm.insts,
        true_arm_blocks: true_arm.blocks,
        false_arm_blocks: false_arm.blocks,
    })
}

/// Convert one planned return diamond. Returns `false`, and changes nothing,
/// when the indices no longer name the planned blocks.
pub(super) fn apply_return_diamond(func: &mut IrFunction, d: &ReturnDiamond) -> bool {
    let arm_blocks = || d.true_arm_blocks.iter().chain(d.false_arm_blocks.iter());
    if d.pred_idx >= func.blocks.len()
        || arm_blocks().any(|&b| b >= func.blocks.len() || b == d.pred_idx)
    {
        return false;
    }
    // The select's destination is a fresh value: the hoisted arm values keep
    // their own definitions, and the arms are cleared below.
    let select_dest = Value(func.next_value_id);
    func.next_value_id += 1;

    let pred = &mut func.blocks[d.pred_idx];
    for inst in d.true_arm_insts.iter().chain(&d.false_arm_insts) {
        pred.push_inst(inst.clone(), crate::common::source::Span::dummy());
    }
    pred.push_inst(
        Instruction::Select {
            dest: select_dest,
            cond: d.cond,
            true_val: d.true_val,
            false_val: d.false_val,
            ty: d.ret_ty,
        },
        crate::common::source::Span::dummy(),
    );
    pred.terminator = Terminator::Return(Some(Operand::Value(select_dest)));

    // Every block of both arm regions is now unreachable. Their `ret`s still
    // name arm values, which are now defined in the pred, so the terminators
    // are replaced as well as the instructions cleared: a second definition
    // of a hoisted value, or a stale use, would be an SSA violation the
    // verifier rejects.
    for &b in arm_blocks() {
        func.blocks[b].clear_insts();
        func.blocks[b].terminator = Terminator::Unreachable;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::source::Span;
    use crate::ir::module::IrParam;

    fn param(ty: IrType) -> IrParam {
        IrParam {
            ty,
            noalias: false,
            struct_size: None,
            struct_align: None,
            param_align: None,
            struct_eightbyte_classes: vec![],
            is_f128_sse: false,
            fp_agg_class: None,
        }
    }

    fn block(label: u32, instructions: Vec<Instruction>, terminator: Terminator) -> BasicBlock {
        BasicBlock {
            label: BlockId(label),
            source_spans: vec![Span::dummy(); instructions.len()],
            source_inline_ids: Vec::new(),
            instructions,
            terminator,
        }
    }

    /// `int f(int x)`: block 0 is `x < 0`, block 1 returns `x & 63`, block 2
    /// returns 0. Value 0 is `x`, value 1 the compare, value 2 the `and`.
    fn utf8_shape(ret: IrType) -> IrFunction {
        let mut f = IrFunction::new("f".into(), ret, vec![param(IrType::I32)], false);
        f.blocks.push(block(
            0,
            vec![
                Instruction::ParamRef {
                    dest: Value(0),
                    param_idx: 0,
                    ty: IrType::I32,
                },
                Instruction::Cmp {
                    dest: Value(1),
                    op: IrCmpOp::Slt,
                    lhs: Operand::Value(Value(0)),
                    rhs: Operand::Const(IrConst::I32(0)),
                    ty: IrType::I32,
                },
            ],
            Terminator::CondBranch {
                cond: Operand::Value(Value(1)),
                true_label: BlockId(1),
                false_label: BlockId(2),
            },
        ));
        f.blocks.push(block(
            1,
            vec![Instruction::BinOp {
                dest: Value(2),
                op: IrBinOp::And,
                lhs: Operand::Value(Value(0)),
                rhs: Operand::Const(IrConst::I32(63)),
                ty: IrType::I32,
            }],
            Terminator::Return(Some(Operand::Value(Value(2)))),
        ));
        f.blocks.push(block(
            2,
            vec![],
            Terminator::Return(Some(Operand::Const(IrConst::I32(0)))),
        ));
        f.next_value_id = 3;
        f
    }

    fn count_selects(f: &IrFunction) -> usize {
        f.blocks
            .iter()
            .flat_map(|b| &b.instructions)
            .filter(|i| matches!(i, Instruction::Select { .. }))
            .count()
    }

    fn has_cond_branch(f: &IrFunction) -> bool {
        f.blocks
            .iter()
            .any(|b| matches!(b.terminator, Terminator::CondBranch { .. }))
    }

    #[test]
    fn both_returns_become_one_select_return() {
        let mut f = utf8_shape(IrType::I32);
        assert_eq!(if_convert_function(&mut f), 1);

        // The pred returns the select: one `ret`, no branch.
        let Terminator::Return(Some(Operand::Value(sel))) = f.blocks[0].terminator else {
            panic!(
                "pred must return the select, got {:?}",
                f.blocks[0].terminator
            );
        };
        let select = f.blocks[0]
            .instructions
            .iter()
            .find(|i| i.dest() == Some(sel))
            .expect("select defined in the pred");
        match select {
            Instruction::Select {
                cond,
                true_val,
                false_val,
                ty,
                ..
            } => {
                assert_eq!(*cond, Operand::Value(Value(1)));
                assert_eq!(*true_val, Operand::Value(Value(2)));
                assert_eq!(*false_val, Operand::Const(IrConst::I32(0)));
                assert_eq!(*ty, IrType::I32);
            }
            other => panic!("expected Select, got {other:?}"),
        }
        // The `and` was hoisted: it is defined in the pred now, once.
        let ands = f.blocks[0]
            .instructions
            .iter()
            .filter(|i| {
                matches!(
                    i,
                    Instruction::BinOp {
                        op: IrBinOp::And,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(ands, 1);
        // Both arms are unreachable and empty; nothing still names them.
        for arm in [1, 2] {
            assert!(f.blocks[arm].instructions.is_empty());
            assert!(matches!(f.blocks[arm].terminator, Terminator::Unreachable));
        }
        assert!(!has_cond_branch(&f));
    }

    #[test]
    fn a_return_chain_through_single_predecessor_blocks_converts() {
        // The true arm continues through a single-predecessor block to its ret.
        let mut f = utf8_shape(IrType::I32);
        f.blocks[1].terminator = Terminator::Branch(BlockId(3));
        f.blocks.push(block(
            3,
            vec![],
            Terminator::Return(Some(Operand::Value(Value(2)))),
        ));
        assert_eq!(if_convert_function(&mut f), 1);
        assert!(!has_cond_branch(&f));
        assert!(matches!(f.blocks[3].terminator, Terminator::Unreachable));
    }

    #[test]
    fn a_trapping_arm_is_refused() {
        // Speculating a division past the guard could trap: refuse.
        let mut f = utf8_shape(IrType::I32);
        f.blocks[1].instructions[0] = Instruction::BinOp {
            dest: Value(2),
            op: IrBinOp::SDiv,
            lhs: Operand::Value(Value(0)),
            rhs: Operand::Const(IrConst::I32(63)),
            ty: IrType::I32,
        };
        assert_eq!(if_convert_function(&mut f), 0);
        assert!(has_cond_branch(&f));
        assert_eq!(count_selects(&f), 0);
    }

    #[test]
    fn a_store_in_an_arm_is_refused() {
        let mut f = utf8_shape(IrType::I32);
        f.blocks[1].instructions.push(Instruction::Store {
            val: Operand::Const(IrConst::I32(1)),
            ptr: Value(0),
            ty: IrType::I32,
            seg_override: crate::common::types::AddressSpace::Default,
            volatile: false,
        });
        assert_eq!(if_convert_function(&mut f), 0);
        assert!(has_cond_branch(&f));
    }

    #[test]
    fn a_struct_return_through_sret_is_refused() {
        let mut f = utf8_shape(IrType::I32);
        f.uses_sret = true;
        assert_eq!(if_convert_function(&mut f), 0);
        assert!(has_cond_branch(&f));
    }

    #[test]
    fn a_void_return_is_refused() {
        let mut f = utf8_shape(IrType::Void);
        f.blocks[1].terminator = Terminator::Return(None);
        f.blocks[2].terminator = Terminator::Return(None);
        assert_eq!(if_convert_function(&mut f), 0);
        assert!(has_cond_branch(&f));
    }

    #[test]
    fn a_128_bit_or_long_double_return_is_refused() {
        for ret in [IrType::I128, IrType::F128] {
            let mut f = utf8_shape(IrType::I32);
            f.return_type = ret;
            assert_eq!(if_convert_function(&mut f), 0, "{ret:?}");
            assert!(has_cond_branch(&f), "{ret:?}");
        }
    }

    #[test]
    fn a_decimal_return_is_refused() {
        // D32/D64 are bit containers, not integers: `return_type_is_selectable`
        // must say no rather than select them as integers.
        for ret in [IrType::D32, IrType::D64] {
            assert!(!return_type_is_selectable(ret), "{ret:?}");
        }
    }

    #[test]
    fn a_float_or_pointer_return_is_admitted() {
        for ret in [
            IrType::F32,
            IrType::F64,
            IrType::Ptr,
            IrType::U64,
            IrType::I8,
        ] {
            assert!(return_type_is_selectable(ret), "{ret:?}");
        }
    }

    #[test]
    fn an_arm_over_the_speculation_budget_is_refused() {
        let mut f = utf8_shape(IrType::I32);
        // Forty adds: far over any arm budget the tuning model allows.
        f.blocks[1].instructions = (0..40)
            .map(|i| Instruction::BinOp {
                dest: Value(10 + i),
                op: IrBinOp::Add,
                lhs: Operand::Value(Value(0)),
                rhs: Operand::Const(IrConst::I32(i as i32)),
                ty: IrType::I32,
            })
            .collect();
        f.blocks[1].terminator = Terminator::Return(Some(Operand::Value(Value(10))));
        f.next_value_id = 60;
        assert_eq!(if_convert_function(&mut f), 0);
        assert!(has_cond_branch(&f));
    }

    #[test]
    fn an_arm_head_with_a_second_predecessor_is_refused() {
        // Block 3 also branches into block 1: the arm head is no longer
        // reached only from the pred.
        let mut f = utf8_shape(IrType::I32);
        f.blocks
            .push(block(3, vec![], Terminator::Branch(BlockId(1))));
        f.blocks[2].terminator = Terminator::Branch(BlockId(3));
        assert_eq!(if_convert_function(&mut f), 0);
        assert!(has_cond_branch(&f));
    }

    #[test]
    fn a_constant_condition_is_left_to_cfg_simplify() {
        let mut f = utf8_shape(IrType::I32);
        f.blocks[0].terminator = Terminator::CondBranch {
            cond: Operand::Const(IrConst::I32(1)),
            true_label: BlockId(1),
            false_label: BlockId(2),
        };
        assert_eq!(if_convert_function(&mut f), 0);
        assert_eq!(count_selects(&f), 0);
    }

    #[test]
    fn a_merging_diamond_is_left_to_the_merge_converter() {
        // Both arms branch to a merge with a phi: this is the merge converter's
        // shape. The return detector refuses it (the arms do not return), and
        // the merge converter converts it exactly once.
        let mut f = utf8_shape(IrType::I32);
        f.blocks[1].terminator = Terminator::Branch(BlockId(3));
        f.blocks[2].terminator = Terminator::Branch(BlockId(3));
        f.blocks.push(BasicBlock {
            label: BlockId(3),
            instructions: vec![Instruction::Phi {
                dest: Value(20),
                ty: IrType::I32,
                incoming: vec![
                    (Operand::Value(Value(2)), BlockId(1)),
                    (Operand::Const(IrConst::I32(0)), BlockId(2)),
                ],
            }],
            terminator: Terminator::Return(Some(Operand::Value(Value(20)))),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        });
        f.next_value_id = 21;
        assert_eq!(if_convert_function(&mut f), 1);
        assert_eq!(count_selects(&f), 1);
        assert!(!has_cond_branch(&f));
    }

    #[test]
    fn apply_refuses_stale_indices_without_touching_the_function() {
        let mut f = utf8_shape(IrType::I32);
        let before = f.blocks.len();
        let stale = ReturnDiamond {
            pred_idx: 99,
            cond: Operand::Value(Value(1)),
            ret_ty: IrType::I32,
            true_val: Operand::Value(Value(2)),
            false_val: Operand::Const(IrConst::I32(0)),
            true_arm_insts: vec![],
            false_arm_insts: vec![],
            true_arm_blocks: vec![1],
            false_arm_blocks: vec![2],
        };
        assert!(!apply_return_diamond(&mut f, &stale));
        assert_eq!(f.blocks.len(), before);
        assert!(has_cond_branch(&f));
        assert!(matches!(f.blocks[1].terminator, Terminator::Return(_)));
    }
}
