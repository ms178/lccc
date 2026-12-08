use super::*;
use crate::ir::reexports::{BasicBlock, BlockId, IrFunction, IrParam, Terminator};

fn integer_constant(ty: IrType, value: u64) -> IrConst {
    if ty.size() > 8 {
        IrConst::I128(value as i128)
    } else {
        IrConst::I64(value as i64)
    }
}

fn pattern(ty: IrType, constant: u64) -> IrFunction {
    let mut function = IrFunction::new(
        "ne_even_parity".into(),
        IrType::I32,
        vec![IrParam {
            ty,
            noalias: false,
            struct_size: None,
            struct_align: None,
            param_align: None,
            struct_eightbyte_classes: Vec::new(),
            is_f128_sse: false,
            fp_agg_class: None,
        }],
        false,
    );
    function.blocks.push(BasicBlock {
        label: BlockId(0),
        instructions: vec![
            Instruction::ParamRef {
                dest: Value(0),
                param_idx: 0,
                ty,
            },
            Instruction::Cmp {
                dest: Value(1),
                op: IrCmpOp::Ne,
                lhs: Operand::Value(Value(0)),
                rhs: Operand::Const(integer_constant(ty, constant)),
                ty,
            },
            Instruction::BinOp {
                dest: Value(2),
                op: IrBinOp::And,
                lhs: Operand::Value(Value(0)),
                rhs: Operand::Const(integer_constant(ty, 1)),
                ty,
            },
            Instruction::Cmp {
                dest: Value(3),
                op: IrCmpOp::Eq,
                lhs: Operand::Value(Value(2)),
                rhs: Operand::Const(integer_constant(ty, 0)),
                ty,
            },
            Instruction::BinOp {
                dest: Value(4),
                op: IrBinOp::And,
                lhs: Operand::Value(Value(1)),
                rhs: Operand::Value(Value(3)),
                ty: IrType::I32,
            },
        ],
        terminator: Terminator::Return(Some(Operand::Value(Value(4)))),
        source_spans: Vec::new(),
        source_inline_ids: Vec::new(),
    });
    function.next_value_id = 5;
    function
}

fn destination(function: &IrFunction, value: Value) -> &Instruction {
    function.blocks[0]
        .instructions
        .iter()
        .find(|instruction| instruction.dest() == Some(value))
        .unwrap_or_else(|| panic!("missing definition for {value:?}"))
}

fn eval_operand(operand: Operand, values: &[u64]) -> u64 {
    match operand {
        Operand::Value(value) => values[value.0 as usize],
        Operand::Const(constant) => constant.to_i128().unwrap() as u64,
    }
}

fn width_mask(ty: IrType) -> u64 {
    let bits = ty.size() as usize * 8;
    if bits == 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    }
}

/// Evaluate the small production IR used by these fixtures. The input is a
/// bit pattern, so signed and unsigned equality share the same exact model.
fn evaluate(function: &IrFunction, input: u64) -> u64 {
    let mut values = vec![0u64; function.max_value_id() as usize + 1];
    for instruction in &function.blocks[0].instructions {
        match instruction {
            Instruction::ParamRef {
                dest,
                param_idx,
                ty,
            } => {
                values[dest.0 as usize] = if *param_idx == 0 { input } else { 0 } & width_mask(*ty);
            }
            Instruction::Cmp {
                dest,
                op,
                lhs,
                rhs,
                ty,
            } => {
                let mask = width_mask(*ty);
                let lhs = eval_operand(*lhs, &values) & mask;
                let rhs = eval_operand(*rhs, &values) & mask;
                let result = match op {
                    IrCmpOp::Eq => lhs == rhs,
                    IrCmpOp::Ne => lhs != rhs,
                    other => panic!("unexpected comparison in parity fixture: {other:?}"),
                };
                values[dest.0 as usize] = u64::from(result);
            }
            Instruction::BinOp {
                dest,
                op,
                lhs,
                rhs,
                ty,
            } => {
                let lhs = eval_operand(*lhs, &values);
                let rhs = eval_operand(*rhs, &values);
                let result = match op {
                    IrBinOp::And => lhs & rhs,
                    IrBinOp::Xor => lhs ^ rhs,
                    other => panic!("unexpected binop in parity fixture: {other:?}"),
                };
                values[dest.0 as usize] = result & width_mask(*ty);
            }
            Instruction::Copy { dest, src } => {
                values[dest.0 as usize] = eval_operand(*src, &values);
            }
            other => panic!("unexpected instruction in parity fixture: {other:?}"),
        }
    }
    match &function.blocks[0].terminator {
        Terminator::Return(Some(value)) => eval_operand(*value, &values),
        other => panic!("unexpected terminator in parity fixture: {other:?}"),
    }
}

fn require_folded(mut function: IrFunction) -> IrFunction {
    let changes = simplify_function(&mut function);
    assert!(
        changes > 0,
        "the exact even-constant parity witness must fold"
    );
    assert!(matches!(
        destination(&function, Value(4)),
        Instruction::BinOp {
            op: IrBinOp::Xor,
            lhs: Operand::Value(Value(1)),
            rhs: Operand::Value(Value(2)),
            ty: IrType::I32,
            ..
        }
    ));
    function
}

#[test]
fn exhaustive_u8_and_i8_constants_and_inputs_match_the_original_ir() {
    for ty in [IrType::U8, IrType::I8] {
        for constant in (0u64..=255).step_by(2) {
            let original = pattern(ty, constant);
            let folded = require_folded(original.clone());
            for input in 0u64..=255 {
                assert_eq!(
                    evaluate(&folded, input),
                    evaluate(&original, input),
                    "{ty:?}: x={input:#04x}, C={constant:#04x}"
                );
            }
        }
    }
}

#[test]
fn wider_signed_and_unsigned_edges_and_deterministic_values_match() {
    let cases = [
        (IrType::U16, 0x0000_0000_0000_0000),
        (IrType::U16, 0x0000_0000_0000_fffe),
        (IrType::I32, 0x0000_0000_8000_0000),
        (IrType::U32, 0x0000_0000_1234_5678),
        (IrType::I64, 0x8000_0000_0000_0000),
        (IrType::U64, 0xffff_ffff_ffff_fff0),
    ];
    let edge_inputs = [
        0,
        1,
        2,
        3,
        0x7fff_ffff,
        0x8000_0000,
        0xffff_fffe,
        0xffff_ffff,
        0x7fff_ffff_ffff_fffe,
        0x7fff_ffff_ffff_ffff,
        0x8000_0000_0000_0000,
        0x8000_0000_0000_0001,
        0xffff_ffff_ffff_fffe,
        0xffff_ffff_ffff_ffff,
    ];
    let mut random = 0x9e37_79b9_7f4a_7c15u64;
    for (ty, constant) in cases {
        let original = pattern(ty, constant);
        let folded = require_folded(original.clone());
        for input in edge_inputs {
            assert_eq!(
                evaluate(&folded, input),
                evaluate(&original, input),
                "{ty:?}: x={input:#018x}, C={constant:#018x}"
            );
        }
        for _ in 0..10_000 {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            assert_eq!(
                evaluate(&folded, random),
                evaluate(&original, random),
                "{ty:?}: x={random:#018x}, C={constant:#018x}"
            );
        }
    }
}

#[test]
fn operand_order_is_irrelevant_but_semantically_different_near_misses_refuse() {
    let mut reversed = pattern(IrType::U32, 0x1234_5678);
    if let Instruction::Cmp { lhs, rhs, .. } = &mut reversed.blocks[0].instructions[1] {
        std::mem::swap(lhs, rhs);
    }
    if let Instruction::BinOp { lhs, rhs, .. } = &mut reversed.blocks[0].instructions[2] {
        std::mem::swap(lhs, rhs);
    }
    if let Instruction::Cmp { lhs, rhs, .. } = &mut reversed.blocks[0].instructions[3] {
        std::mem::swap(lhs, rhs);
    }
    if let Instruction::BinOp { lhs, rhs, .. } = &mut reversed.blocks[0].instructions[4] {
        std::mem::swap(lhs, rhs);
    }
    assert!(matches!(
        destination(&require_folded(reversed), Value(4)),
        Instruction::BinOp {
            op: IrBinOp::Xor,
            ..
        }
    ));

    let odd_constant = pattern(IrType::U32, 5);
    let mut wide_mask = pattern(IrType::U32, 4);
    if let Instruction::BinOp { rhs, .. } = &mut wide_mask.blocks[0].instructions[2] {
        *rhs = Operand::Const(IrConst::I64(3));
    }
    let mut wrong_parity = pattern(IrType::U32, 4);
    if let Instruction::Cmp { op, .. } = &mut wrong_parity.blocks[0].instructions[3] {
        *op = IrCmpOp::Ne;
    }
    let mut nonzero = pattern(IrType::U32, 4);
    if let Instruction::Cmp { rhs, .. } = &mut nonzero.blocks[0].instructions[3] {
        *rhs = Operand::Const(IrConst::I64(1));
    }
    let mut equality_not_inequality = pattern(IrType::U32, 4);
    if let Instruction::Cmp { op, .. } = &mut equality_not_inequality.blocks[0].instructions[1] {
        *op = IrCmpOp::Eq;
    }
    let mut disjunction = pattern(IrType::U32, 4);
    if let Instruction::BinOp { op, .. } = &mut disjunction.blocks[0].instructions[4] {
        *op = IrBinOp::Or;
    }
    let mut different_input = pattern(IrType::U32, 4);
    different_input.blocks[0].instructions.insert(
        1,
        Instruction::ParamRef {
            dest: Value(5),
            param_idx: 1,
            ty: IrType::U32,
        },
    );
    if let Instruction::BinOp { lhs, .. } = &mut different_input.blocks[0].instructions[3] {
        *lhs = Operand::Value(Value(5));
    }
    different_input.next_value_id = 6;
    let too_wide = pattern(IrType::U128, 4);

    for (name, mut function) in [
        ("odd C", odd_constant),
        ("mask wider than bit zero", wide_mask),
        ("odd-bit comparison", wrong_parity),
        ("nonzero parity comparison", nonzero),
        ("equality predicate", equality_not_inequality),
        ("OR instead of AND", disjunction),
        ("different input values", different_input),
        ("128-bit input", too_wide),
    ] {
        simplify_function(&mut function);
        assert!(
            !matches!(
                destination(&function, Value(4)),
                Instruction::BinOp {
                    op: IrBinOp::Xor,
                    ..
                }
            ),
            "near-miss must remain unfurled: {name}"
        );
    }
}
