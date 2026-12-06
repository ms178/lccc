use super::*;

fn v(n: u32) -> Operand {
    Operand::Value(Value(n))
}
fn rewrite(source: &[Instruction], extra_user: Option<u32>) -> Option<Vec<Instruction>> {
    let mut defs = vec![None; 40];
    let mut uses = vec![0; 40];
    for inst in source {
        if let Some(dest) = inst.dest() {
            defs[dest.0 as usize] = Some(inst.clone());
        }
        crate::backend::liveness::for_each_operand_in_instruction(inst, |op| {
            if let Operand::Value(value) = op {
                uses[value.0 as usize] += 1;
            }
        });
    }
    if let Some(n) = extra_user {
        uses[n as usize] += 1;
    }
    fold(
        source.last()?,
        &Context {
            defs: &defs,
            uses: &uses,
            visits: std::cell::Cell::new(512),
            disable_logic: false,
            wrap_signed_overflow: false,
        },
        Value(32),
    )
}
fn extract(ty: IrType, mask: Operand, reverse: bool) -> Vec<Instruction> {
    let (a, b) = if reverse { (v(3), v(2)) } else { (v(2), v(3)) };
    vec![
        bin(
            Value(1),
            IrBinOp::And,
            v(0),
            constant((ty.size() * 8 - 1) as u64, ty),
            ty,
        ),
        bin(Value(3), IrBinOp::Shl, mask, v(1), ty),
        bin(Value(4), IrBinOp::And, a, b, ty),
        bin(Value(5), IrBinOp::LShr, v(4), v(1), ty),
    ]
}
fn one_hot(ty: IrType, power: u64, op: IrBinOp, reverse: bool, unary: bool) -> Vec<Instruction> {
    let mut source = vec![
        bin(
            Value(1),
            IrBinOp::And,
            v(0),
            constant((ty.size() * 8 - 1) as u64, ty),
            ty,
        ),
        bin(Value(3), IrBinOp::Shl, constant(power, ty), v(1), ty),
    ];
    source.push(if unary {
        Instruction::UnaryOp {
            dest: Value(4),
            op: IrUnaryOp::Neg,
            src: v(3),
            ty,
        }
    } else {
        bin(Value(4), IrBinOp::Sub, constant(0, ty), v(3), ty)
    });
    let (a, b) = if reverse { (v(4), v(3)) } else { (v(3), v(4)) };
    source.push(bin(Value(5), op, a, b, ty));
    source
}
fn eval(program: &[Instruction], x: u64, count: u64, runtime_mask: u64) -> u64 {
    let mut values = [0u64; 40];
    values[0] = count;
    values[1] = count;
    values[2] = x;
    values[6] = runtime_mask;
    let mut result = 0;
    for inst in program {
        let operand = |op: Operand, width| match op {
            Operand::Value(v) => values[v.0 as usize],
            _ => const_in_ring(op, width).unwrap(),
        };
        let (dest, value, ty) = match *inst {
            Instruction::BinOp {
                dest,
                op,
                lhs,
                rhs,
                ty,
            } => {
                let width = ty.size() * 8;
                let a = operand(lhs, width);
                let b = operand(rhs, width);
                let value = match op {
                    IrBinOp::And => a & b,
                    IrBinOp::Or => a | b,
                    IrBinOp::Xor => a ^ b,
                    IrBinOp::Sub => a.wrapping_sub(b),
                    IrBinOp::Shl => a << b,
                    IrBinOp::LShr => a >> b,
                    _ => panic!("unexpected operation: {op:?}"),
                };
                (dest, value, ty)
            }
            Instruction::UnaryOp {
                dest,
                op: IrUnaryOp::Neg,
                src,
                ty,
            } => (dest, operand(src, ty.size() * 8).wrapping_neg(), ty),
            _ => panic!("unexpected instruction: {inst:?}"),
        };
        result = value & (u64::MAX >> (64 - ty.size() * 8));
        values[dest.0 as usize] = result;
    }
    result
}

#[test]
fn all_byte_inputs_masks_counts_and_operand_orders_agree() {
    for ty in [IrType::U8, IrType::I8] {
        for reverse in [false, true] {
            let source = extract(ty, v(6), reverse);
            let replacement = rewrite(&source, None).unwrap();
            assert_eq!(replacement.len(), 2);
            for count in 0..8 {
                for x in 0..256 {
                    for mask in 0..256 {
                        assert_eq!(
                            eval(&source, x, count, mask),
                            eval(&replacement, x, count, mask),
                            "{ty:?} x={x} mask={mask} count={count}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn sparse_full_width_masks_and_every_one_hot_position_include_shifted_out_zero() {
    for ty in [IrType::U8, IrType::U16, IrType::U32, IrType::U64] {
        let width = ty.size() * 8;
        let full = u64::MAX >> (64 - width);
        for mask in [0, 1, 3, 7, 0x55, 0x81, 0xdead_beef, full, full >> 1] {
            for reverse in [false, true] {
                let source = extract(ty, constant(mask, ty), reverse);
                let replacement = rewrite(&source, None).unwrap();
                for count in 0..width as u64 {
                    for x in [0, 1, full, full >> 1, 0x81, 0x9876_5432_10fe_dcba & full] {
                        assert_eq!(eval(&source, x, count, 0), eval(&replacement, x, count, 0));
                    }
                }
            }
        }
        for bit in 0..width {
            for op in [IrBinOp::Or, IrBinOp::Xor] {
                for reverse in [false, true] {
                    for unary in [false, true] {
                        let source = one_hot(ty, 1 << bit, op, reverse, unary);
                        let replacement = rewrite(&source, None).unwrap();
                        assert_eq!(replacement.len(), 1);
                        for count in 0..width as u64 {
                            assert_eq!(eval(&source, 0, count, 0), eval(&replacement, 0, count, 0));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn refuse_unbounded_mismatched_arithmetic_casted_and_shared_extractions() {
    let ty = IrType::U32;
    let source = extract(ty, constant(3, ty), false);
    for shared in [3, 4] {
        assert!(rewrite(&source, Some(shared)).is_none());
    }
    for index in [1, 3] {
        let mut changed = source.clone();
        if let Instruction::BinOp { rhs, .. } = &mut changed[index] {
            *rhs = v(0);
        }
        assert!(rewrite(&changed, None).is_none());
    }
    let mut changed = source.clone();
    if let Instruction::BinOp { rhs, .. } = &mut changed[0] {
        *rhs = constant(32, ty);
    }
    assert!(rewrite(&changed, None).is_none());
    let mut changed = source.clone();
    if let Instruction::BinOp { op, .. } = &mut changed[3] {
        *op = IrBinOp::AShr;
    }
    assert!(rewrite(&changed, None).is_none());
    let mut changed = source.clone();
    if let Instruction::BinOp { ty, .. } = &mut changed[1] {
        *ty = IrType::U64;
    }
    assert!(rewrite(&changed, None).is_none());
    let mut changed = source;
    changed.insert(
        2,
        Instruction::Cast {
            dest: Value(7),
            src: v(3),
            from_ty: ty,
            to_ty: IrType::U64,
        },
    );
    if let Instruction::BinOp { rhs, .. } = &mut changed[3] {
        *rhs = v(7);
    }
    assert!(rewrite(&changed, None).is_none());
}

#[test]
fn refuse_non_one_hot_signed_mixed_width_or_shared_negations() {
    let ty = IrType::U64;
    for op in [IrBinOp::Or, IrBinOp::Xor] {
        for power in [0, 3, 7, u64::MAX] {
            assert!(rewrite(&one_hot(ty, power, op, false, true), None).is_none());
        }
        for signed in [IrType::I8, IrType::I16, IrType::I32, IrType::I64] {
            assert!(rewrite(&one_hot(signed, 1, op, false, true), None).is_none());
        }
        let source = one_hot(ty, 1, op, false, true);
        for shared in [3, 4] {
            assert!(rewrite(&source, Some(shared)).is_none());
        }
        let mut changed = source.clone();
        if let Instruction::BinOp { rhs, .. } = &mut changed[0] {
            *rhs = constant(64, ty);
        }
        assert!(rewrite(&changed, None).is_none());
        let mut changed = source;
        if let Instruction::UnaryOp { ty, .. } = &mut changed[2] {
            *ty = IrType::U32;
        }
        assert!(rewrite(&changed, None).is_none());
    }
}
