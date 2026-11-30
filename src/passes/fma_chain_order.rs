//! Of two products that one add sums, fuse the one on the loop's recurrence.
//!
//! `s = s * a + x * y` in a loop is two multiplies and an add, and a target
//! with a fused multiply-add may contract either product into the add.  Which
//! one decides how fast the loop runs, because `s` is carried round it:
//!
//! ```text
//!   fuse x*y:   t = s * a            ; on the recurrence: a multiply ...
//!               s = fma(x, y, t)     ; ... and the fma behind it
//!
//!   fuse s*a:   t = x * y            ; depends on nothing the loop carries
//!               s = fma(s, a, t)     ; on the recurrence: the fma alone
//! ```
//!
//! The loop can start an iteration's `x * y` as early as it likes; it cannot
//! start `s * a` before the previous `s` exists.  With the first form every
//! iteration waits for a multiply and an fma (8 cycles on every x86 core
//! since Haswell), with the second for the fma (4).  This is the shape of an
//! exponential moving average, a one-pole filter, a damped integrator, a
//! Horner step with a second product:
//!
//! ```text
//!   for (...) { d2 v = c[i] + d[i]; s = s * 0.999 + v[0] * v[1]; }
//! ```
//!
//! ran at 29.6 ms per 12.3 million iterations on the Ice Lake Xeon this was
//! measured on, against 14.9 ms for GCC 16.2 and 14.8 ms for Clang 23.1.5,
//! which both fuse `s * 0.999` (`tests/bench/cpu_model/fp_lane_homes.c`,
//! `dchain`).  The backend fused the other one for a reason that has nothing
//! to do with either: its detector (`detect_mul_add_fusions`) pairs an add
//! with the multiply that stands directly in front of it, and the lowering
//! evaluates the operands of `+` left to right, so the product written
//! second is the one in front of the add.
//!
//! # What the pass does
//!
//! Nothing but move one instruction.  For a floating `Add` or `Sub` whose
//! two operands are both products with no other use, defined in its block:
//! when the earlier product depends on a value the innermost loop carries and
//! the later one does not, the earlier product is moved down to stand
//! directly in front of the add.  The detector then pairs the add with it
//! (for a subtraction that is `fmsub` or `fnmadd`, by the side the product
//! is on; the detector admits it into a carried destination exactly when
//! the product is what carries it -- `generation.rs`, `recurrence_product`).
//!
//! "Carries" is the recurrence analysis the integer reassociation already
//! uses (`reassoc_latency::recurrent_phis` / `tainted_values`): a header phi
//! that receives a value from inside the loop and is not an induction
//! variable, and everything computed from one.
//!
//! When both products are on the recurrence, or neither is, nothing moves:
//! the first case has no better answer here, the second no recurrence to
//! shorten.  When the product on the recurrence already stands second, the
//! backend fuses it today.
//!
//! # Why moving it is the same program
//!
//! The function is in SSA form, so the product's operands are defined above
//! its old position and therefore above its new one, and its only reader is
//! the add it now precedes.  A multiplication writes no memory.  It can raise
//! floating-point exception flags and it rounds in the current mode, so it
//! is moved only across instructions that neither read nor change the
//! floating-point environment ([`blind_to_fp_environment`]): no call, no
//! inline assembly, no intrinsic outside the pure set.  Loads and stores are
//! such instructions; a volatile access is, too -- the product reads no
//! memory, so the order of the two is not observable.
//!
//! The pass runs only where a contraction can follow: floating contraction
//! not switched off, and a target with the instruction.  (It is switched off
//! whenever the floating-point environment is declared observable.)
//!
//! Under `-ffp-contract=on` a product may be fused only with an add of the
//! same source expression.  A product the contract will not let the add take
//! is not moved either: it would then stand between the add and the product
//! the backend *can* fuse, and that fusion would be lost for nothing.
//!
//! Pass name for `CCC_DISABLE_PASSES`: `fmaorder`.

use crate::common::fp_contract::{FpContract, FpExprTags};
use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::ir::analysis;
use crate::ir::reexports::{BasicBlock, Instruction, IrBinOp, IrFunction, Operand};
use crate::passes::loop_analysis;
use crate::passes::reassoc_latency::{recurrent_phis, tainted_values};

/// An instruction a floating multiplication may be moved across: it neither
/// reads nor changes the rounding mode or the exception flags, in any way a
/// program can observe.
///
/// The list is closed.  A call can be `fetestexcept` or `fesetround`, inline
/// assembly can be `stmxcsr`, and an intrinsic outside the pure set may be
/// either; everything else that is not named here is refused for want of an
/// argument, not because a hazard is known.
fn blind_to_fp_environment(inst: &Instruction) -> bool {
    match inst {
        Instruction::BinOp { .. }
        | Instruction::UnaryOp { .. }
        | Instruction::Cast { .. }
        | Instruction::Cmp { .. }
        | Instruction::Copy { .. }
        | Instruction::GetElementPtr { .. }
        | Instruction::Select { .. }
        | Instruction::Load { .. }
        | Instruction::Store { .. } => true,
        Instruction::Intrinsic { op, .. } => op.is_pure(),
        _ => false,
    }
}

/// The product an add operand names, when it is one this pass may move: a
/// floating `Mul` of the add's type in the same block, above the add, read
/// by the add alone.  Returns its index in the block.
fn sole_use_product(
    instructions: &[Instruction],
    add_idx: usize,
    operand: &Operand,
    ty: crate::common::types::IrType,
    uses: &FxHashMap<u32, u32>,
) -> Option<usize> {
    let Operand::Value(v) = operand else {
        return None;
    };
    if uses.get(&v.0).copied() != Some(1) {
        return None;
    }
    instructions[..add_idx].iter().rposition(|inst| {
        matches!(
            inst,
            Instruction::BinOp { dest, op: IrBinOp::Mul, ty: mul_ty, .. }
                if *dest == *v && *mul_ty == ty
        )
    })
}

/// Reorder the products of one block; `tainted` is the set of values on the
/// recurrences of the block's innermost loop.  Returns the number moved.
fn order_block(
    block: &mut BasicBlock,
    tainted: &FxHashSet<u32>,
    uses: &FxHashMap<u32, u32>,
    contract: FpContract,
    tags: &FpExprTags,
) -> usize {
    let mut moved = 0;
    for add_idx in 0..block.instructions.len() {
        let instructions = &block.instructions;
        let Instruction::BinOp {
            dest: sum,
            op: IrBinOp::Add | IrBinOp::Sub,
            lhs,
            rhs,
            ty,
        } = &instructions[add_idx]
        else {
            continue;
        };
        if !ty.is_float() || lhs == rhs {
            continue;
        }
        let Some((a, b)) = sole_use_product(instructions, add_idx, lhs, *ty, uses)
            .zip(sole_use_product(instructions, add_idx, rhs, *ty, uses))
        else {
            continue;
        };
        let (first, second) = (a.min(b), a.max(b));
        let on_recurrence = |idx: usize| {
            instructions[idx]
                .dest()
                .is_some_and(|d| tainted.contains(&d.0))
        };
        // The product on the recurrence is the earlier one, the other is
        // not on it, the contract lets the add take it, and nothing between
        // the earlier one and the add minds a multiplication happening
        // later.
        let may_fuse = |idx: usize| {
            let product = instructions[idx].dest().map(|d| d.0);
            contract.fuse_pair(
                product.and_then(|p| tags.get(&p).copied()),
                tags.get(&sum.0).copied(),
            )
        };
        if !on_recurrence(first)
            || on_recurrence(second)
            || !may_fuse(first)
            || !instructions[first + 1..add_idx]
                .iter()
                .all(blind_to_fp_environment)
        {
            continue;
        }
        // The add keeps its index: one instruction leaves above it and
        // comes back directly in front of it.
        let span = block.span_at(first);
        let inline_id = block.inline_id_at(first);
        let product = block.remove_inst(first);
        block.insert_inst_inline(add_idx - 1, product, span, inline_id);
        moved += 1;
    }
    moved
}

/// Run the pass over one function under `contract`, the floating
/// contraction in force (the caller runs it under none when it is off).
/// Returns the number of products moved.
pub(crate) fn run_function(func: &mut IrFunction, contract: FpContract) -> usize {
    let n = func.blocks.len();
    // Nearly every function is done here: no floating product, no work.
    let has_float_product = func.blocks.iter().any(|block| {
        block.instructions.iter().any(
            |inst| matches!(inst, Instruction::BinOp { op: IrBinOp::Mul, ty, .. } if ty.is_float()),
        )
    });
    if n == 0 || !has_float_product {
        return 0;
    }
    let label_to_idx = analysis::build_label_map(func);
    let (preds, succs) = analysis::build_cfg(func, &label_to_idx);
    let idom = analysis::compute_dominators(n, &preds, &succs);
    let loops = loop_analysis::find_natural_loops(n, &preds, &succs, &idom);
    if loops.is_empty() {
        return 0;
    }
    // Innermost loop of each block: the smallest body containing it.
    let mut innermost: Vec<Option<usize>> = vec![None; n];
    for (li, lp) in loops.iter().enumerate() {
        for &b in &lp.body {
            if innermost[b].is_none_or(|cur| loops[cur].body.len() > lp.body.len()) {
                innermost[b] = Some(li);
            }
        }
    }
    let mut uses: FxHashMap<u32, u32> = FxHashMap::default();
    let mut def_block: FxHashMap<u32, usize> = FxHashMap::default();
    for (bi, block) in func.blocks.iter().enumerate() {
        for inst in &block.instructions {
            inst.for_each_used_value(|v| *uses.entry(v).or_insert(0) += 1);
            if let Some(d) = inst.dest() {
                def_block.insert(d.0, bi);
            }
        }
        block
            .terminator
            .for_each_used_value(|v| *uses.entry(v).or_insert(0) += 1);
    }
    let mut tainted_of_loop: FxHashMap<usize, FxHashSet<u32>> = FxHashMap::default();
    let mut moved = 0;
    for bi in 0..n {
        let Some(li) = innermost[bi] else { continue };
        let has_candidate = func.blocks[bi].instructions.iter().any(|inst| {
            matches!(
                inst,
                Instruction::BinOp { op: IrBinOp::Add | IrBinOp::Sub, ty, .. } if ty.is_float()
            )
        });
        if !has_candidate {
            continue;
        }
        if !tainted_of_loop.contains_key(&li) {
            let seeds = recurrent_phis(func, &loops[li], &def_block, &label_to_idx);
            let tainted = tainted_values(func, &loops[li], &seeds);
            tainted_of_loop.insert(li, tainted);
        }
        let tainted = &tainted_of_loop[&li];
        if tainted.is_empty() {
            continue;
        }
        let IrFunction {
            blocks,
            fp_expr_tags,
            ..
        } = &mut *func;
        moved += order_block(&mut blocks[bi], tainted, &uses, contract, fp_expr_tags);
    }
    moved
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::types::IrType;
    use crate::ir::reexports::{BlockId, IrConst, Terminator, Value};

    const F: IrType = IrType::F64;

    fn mul(dest: u32, lhs: u32, rhs: Operand) -> Instruction {
        Instruction::BinOp {
            dest: Value(dest),
            op: IrBinOp::Mul,
            lhs: Operand::Value(Value(lhs)),
            rhs,
            ty: F,
        }
    }

    fn add(dest: u32, lhs: u32, rhs: u32) -> Instruction {
        Instruction::BinOp {
            dest: Value(dest),
            op: IrBinOp::Add,
            lhs: Operand::Value(Value(lhs)),
            rhs: Operand::Value(Value(rhs)),
            ty: F,
        }
    }

    fn val(v: u32) -> Operand {
        Operand::Value(Value(v))
    }

    /// `for (;;) { body }`: block 0 enters, block 1 is the loop (header and
    /// latch), block 2 leaves.  `%1` is the carried phi `s`, fed by
    /// `carried` round the loop; `%2` is an induction variable; `%10` and
    /// `%11` are loop-invariant.
    fn loop_with(body: Vec<Instruction>, carried: u32) -> IrFunction {
        let mut f = IrFunction::new("f".into(), F, vec![], false);
        let block =
            |label: u32, instructions: Vec<Instruction>, terminator: Terminator| BasicBlock {
                label: BlockId(label),
                instructions,
                terminator,
                source_spans: Vec::new(),
                source_inline_ids: Vec::new(),
            };
        let entry = vec![
            Instruction::Copy {
                dest: Value(10),
                src: Operand::Const(IrConst::F64(0.999)),
            },
            Instruction::Copy {
                dest: Value(11),
                src: Operand::Const(IrConst::F64(2.5)),
            },
        ];
        let mut looped = vec![
            Instruction::Phi {
                dest: Value(1),
                ty: F,
                incoming: vec![(val(10), BlockId(0)), (val(carried), BlockId(1))],
            },
            Instruction::Phi {
                dest: Value(2),
                ty: IrType::I64,
                incoming: vec![
                    (Operand::Const(IrConst::I64(0)), BlockId(0)),
                    (val(3), BlockId(1)),
                ],
            },
            Instruction::BinOp {
                dest: Value(3),
                op: IrBinOp::Add,
                lhs: val(2),
                rhs: Operand::Const(IrConst::I64(1)),
                ty: IrType::I64,
            },
            Instruction::Cast {
                dest: Value(4),
                src: val(2),
                from_ty: IrType::I64,
                to_ty: F,
            },
        ];
        looped.extend(body);
        looped.push(Instruction::Cmp {
            dest: Value(9),
            op: crate::ir::reexports::IrCmpOp::Slt,
            lhs: val(3),
            rhs: Operand::Const(IrConst::I64(100)),
            ty: IrType::I64,
        });
        f.blocks
            .push(block(0, entry, Terminator::Branch(BlockId(1))));
        f.blocks.push(block(
            1,
            looped,
            Terminator::CondBranch {
                cond: val(9),
                true_label: BlockId(1),
                false_label: BlockId(2),
            },
        ));
        f.blocks
            .push(block(2, Vec::new(), Terminator::Return(Some(val(1)))));
        f.next_value_id = 100;
        f
    }

    /// The pass under `-ffp-contract=fast`, the C default.
    fn run_function(func: &mut IrFunction) -> usize {
        super::run_function(func, FpContract::Fast)
    }

    /// Destinations of the loop body's instructions, in order.
    fn order(f: &IrFunction) -> Vec<u32> {
        f.blocks[1]
            .instructions
            .iter()
            .filter_map(|i| i.dest().map(|d| d.0))
            .collect()
    }

    #[test]
    fn the_product_on_the_recurrence_moves_in_front_of_the_add() {
        // s' = s * a + i * b, written in that order.
        let body = vec![mul(20, 1, val(10)), mul(21, 4, val(11)), add(22, 20, 21)];
        let mut f = loop_with(body, 22);
        assert_eq!(run_function(&mut f), 1);
        assert_eq!(order(&f), [1, 2, 3, 4, 21, 20, 22, 9]);
        // Again: nothing left to do.
        assert_eq!(run_function(&mut f), 0);
    }

    #[test]
    fn the_operand_order_of_the_add_does_not_matter() {
        let body = vec![mul(20, 1, val(10)), mul(21, 4, val(11)), add(22, 21, 20)];
        let mut f = loop_with(body, 22);
        assert_eq!(run_function(&mut f), 1);
        assert_eq!(order(&f), [1, 2, 3, 4, 21, 20, 22, 9]);
    }

    #[test]
    fn a_difference_of_two_products_is_ordered_like_a_sum() {
        let sub = |dest: u32, lhs: u32, rhs: u32| Instruction::BinOp {
            dest: Value(dest),
            op: IrBinOp::Sub,
            lhs: val(lhs),
            rhs: val(rhs),
            ty: F,
        };
        // s' = s * a - i * b  and  s' = i * b - s * a, the carried product
        // written first in both.
        for (lhs, rhs) in [(20, 21), (21, 20)] {
            let body = vec![mul(20, 1, val(10)), mul(21, 4, val(11)), sub(22, lhs, rhs)];
            let mut f = loop_with(body, 22);
            assert_eq!(run_function(&mut f), 1, "sub({lhs}, {rhs})");
            assert_eq!(order(&f), [1, 2, 3, 4, 21, 20, 22, 9]);
        }
    }

    #[test]
    fn a_product_of_another_statement_is_not_moved_under_expression_contraction() {
        // t = s * a;  s = t + i * b;   Under `-ffp-contract=on` only `i * b`
        // may be fused with the add.  Moving `t` in front of the add would
        // put it between the two and the backend would fuse nothing.
        let build = |product_tag: u64| {
            let body = vec![mul(20, 1, val(10)), mul(21, 4, val(11)), add(22, 20, 21)];
            let mut f = loop_with(body, 22);
            f.fp_expr_tags.insert(20, product_tag);
            f.fp_expr_tags.insert(21, 7);
            f.fp_expr_tags.insert(22, 7);
            f
        };
        let mut other_statement = build(6);
        assert_eq!(
            super::run_function(&mut other_statement, FpContract::OnExpr),
            0
        );
        // The same statement: moved, as under `fast`.
        let mut same_statement = build(7);
        assert_eq!(
            super::run_function(&mut same_statement, FpContract::OnExpr),
            1
        );
        // `fast` does not ask.
        let mut fast = build(6);
        assert_eq!(super::run_function(&mut fast, FpContract::Fast), 1);
        // A value no statement tagged (a pass made it) fails closed.
        let mut untagged = build(6);
        untagged.fp_expr_tags.remove(&20);
        assert_eq!(super::run_function(&mut untagged, FpContract::OnExpr), 0);
    }

    #[test]
    fn a_product_on_the_recurrence_that_already_stands_second_stays() {
        let body = vec![mul(21, 4, val(11)), mul(20, 1, val(10)), add(22, 21, 20)];
        let mut f = loop_with(body, 22);
        assert_eq!(run_function(&mut f), 0);
        assert_eq!(order(&f), [1, 2, 3, 4, 21, 20, 22, 9]);
    }

    #[test]
    fn two_products_on_the_recurrence_or_none_stay() {
        // Both read `s`.
        let both = vec![mul(20, 1, val(10)), mul(21, 1, val(11)), add(22, 20, 21)];
        let mut f = loop_with(both, 22);
        assert_eq!(run_function(&mut f), 0);

        // Neither does: the sum is not carried at all (`s` is fed by %30).
        let neither = vec![
            mul(20, 4, val(10)),
            mul(21, 4, val(11)),
            add(22, 20, 21),
            add(30, 1, 22),
        ];
        let mut g = loop_with(neither, 30);
        assert_eq!(run_function(&mut g), 0);
        assert_eq!(order(&g), [1, 2, 3, 4, 20, 21, 22, 30, 9]);
    }

    #[test]
    fn a_product_with_a_second_reader_stays() {
        // `s * a` is also stored: it cannot be fused away, and moving it
        // would change nothing.
        let body = vec![
            mul(20, 1, val(10)),
            mul(21, 4, val(11)),
            add(22, 20, 21),
            add(23, 20, 4),
        ];
        let mut f = loop_with(body, 22);
        assert_eq!(run_function(&mut f), 0);
    }

    #[test]
    fn a_value_that_advances_by_a_constant_is_not_a_recurrence() {
        // `s += c` with `c` invariant: `s` is an induction variable, its
        // chain is one add whatever is fused, and a product of it is ready
        // as early as the counter's.
        let body = vec![
            mul(20, 1, val(10)),
            mul(21, 4, val(11)),
            add(22, 20, 21),
            Instruction::Store {
                val: val(22),
                ptr: Value(50),
                ty: F,
                seg_override: crate::common::types::AddressSpace::Default,
                volatile: false,
            },
            add(30, 1, 11),
        ];
        let mut f = loop_with(body, 30);
        assert_eq!(run_function(&mut f), 0);
        assert_eq!(order(&f), [1, 2, 3, 4, 20, 21, 22, 30, 9]);
    }

    #[test]
    fn a_call_or_an_unknown_intrinsic_between_keeps_the_order() {
        // `fetestexcept()` between the two would see the product's flags or
        // not, depending on the side the product stands on.
        let call = Instruction::Call {
            func: "fetestexcept".into(),
            info: crate::ir::reexports::CallInfo {
                dest: Some(Value(40)),
                return_type: IrType::I32,
                ..Default::default()
            },
        };
        let body = vec![
            mul(20, 1, val(10)),
            call,
            mul(21, 4, val(11)),
            add(22, 20, 21),
        ];
        let mut f = loop_with(body, 22);
        assert_eq!(run_function(&mut f), 0);
        assert_eq!(order(&f), [1, 2, 3, 4, 20, 40, 21, 22, 9]);
    }

    #[test]
    fn loads_stores_and_integer_work_between_are_crossed() {
        let between = vec![
            Instruction::GetElementPtr {
                dest: Value(41),
                base: Value(50),
                offset: val(2),
                ty: IrType::Ptr,
            },
            Instruction::Load {
                dest: Value(42),
                ptr: Value(41),
                ty: F,
                seg_override: crate::common::types::AddressSpace::Default,
                volatile: false,
            },
            Instruction::Store {
                val: val(4),
                ptr: Value(41),
                ty: F,
                seg_override: crate::common::types::AddressSpace::Default,
                volatile: false,
            },
        ];
        let mut body = vec![mul(20, 1, val(10))];
        body.extend(between);
        body.extend([mul(21, 42, val(11)), add(22, 20, 21)]);
        let mut f = loop_with(body, 22);
        assert_eq!(run_function(&mut f), 1);
        assert_eq!(order(&f), [1, 2, 3, 4, 41, 42, 21, 20, 22, 9]);
    }

    #[test]
    fn straight_line_code_and_integer_sums_are_left_alone() {
        // No loop.
        let mut f = IrFunction::new("f".into(), F, vec![], false);
        f.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![mul(20, 1, val(10)), mul(21, 4, val(11)), add(22, 20, 21)],
            terminator: Terminator::Return(Some(val(22))),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        assert_eq!(run_function(&mut f), 0);

        // An integer `a*b + c*d` in a loop: no fused form whose choice
        // matters is modelled here.
        let int_mul = |dest: u32, lhs: u32| Instruction::BinOp {
            dest: Value(dest),
            op: IrBinOp::Mul,
            lhs: val(lhs),
            rhs: Operand::Const(IrConst::I64(3)),
            ty: IrType::I64,
        };
        let body = vec![
            int_mul(20, 2),
            int_mul(21, 3),
            Instruction::BinOp {
                dest: Value(22),
                op: IrBinOp::Add,
                lhs: val(20),
                rhs: val(21),
                ty: IrType::I64,
            },
        ];
        let mut g = loop_with(body, 1);
        assert_eq!(run_function(&mut g), 0);
    }
}
