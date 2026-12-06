use super::*;

fn v(n: u32) -> Operand {
    Operand::Value(Value(n))
}

fn source(ty: IrType, predicate: IrCmpOp, threshold: u64, reverse: bool) -> Vec<Instruction> {
    let (lhs, rhs) = if reverse {
        (constant(threshold, ty), v(3))
    } else {
        (v(3), constant(threshold, ty))
    };
    vec![
        bin(Value(2), IrBinOp::Or, v(1), constant(1, ty), ty),
        bin(Value(3), IrBinOp::UDiv, v(0), v(2), ty),
        Instruction::Cmp {
            dest: Value(4),
            op: if reverse {
                predicate.swapped()
            } else {
                predicate
            },
            lhs,
            rhs,
            ty,
        },
    ]
}

fn rewrite(source: &[Instruction], shared: bool) -> Option<Vec<Instruction>> {
    let mut defs = vec![None; 16];
    let mut uses = vec![0; 16];
    for inst in source {
        if let Some(dest) = inst.dest() {
            defs[dest.0 as usize] = Some(inst.clone());
        }
        crate::backend::liveness::for_each_operand_in_instruction(inst, |operand| {
            if let Operand::Value(value) = operand {
                uses[value.0 as usize] += 1;
            }
        });
    }
    if shared {
        uses[3] += 1;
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
        &Facts(vec![]),
        Value(8),
    )
}

fn evaluate(program: &[Instruction], x: u64, y: u64) -> u64 {
    let mut values = [0u64; 16];
    values[0] = x;
    values[1] = y;
    let mut result = 0;
    for inst in program {
        let operand = |op: Operand, ty: IrType| {
            let full = u64::MAX >> (64 - ty.size() * 8);
            match op {
                Operand::Value(v) => values[v.0 as usize] & full,
                _ => const_in_ring(op, ty.size() * 8).unwrap(),
            }
        };
        let (dest, value) = match *inst {
            Instruction::BinOp {
                dest,
                op,
                lhs,
                rhs,
                ty,
            } => {
                let (a, b) = (operand(lhs, ty), operand(rhs, ty));
                let value = match op {
                    IrBinOp::Or => a | b,
                    IrBinOp::UDiv => a / b,
                    IrBinOp::LShr => a >> b,
                    _ => panic!("unexpected operation {op:?}"),
                };
                (dest, value)
            }
            Instruction::Cmp {
                dest,
                op,
                lhs,
                rhs,
                ty,
            } => (
                dest,
                u64::from(compare(
                    op,
                    operand(lhs, ty),
                    operand(rhs, ty),
                    ty.size() * 8,
                )),
            ),
            _ => panic!("unexpected instruction {inst:?}"),
        };
        values[dest.0 as usize] = value;
        result = value;
    }
    result
}

// Keep the divisor construction, remove only the private quotient and replace
// its observation. The evaluator must not assume an odd divisor by seeding v2.
fn transformed(source: &[Instruction], replacement: Vec<Instruction>) -> Vec<Instruction> {
    let mut program = source[..source.len() - 2].to_vec();
    program.extend(replacement);
    program
}

#[test]
fn exhaustive_byte_quotients_all_power_thresholds_and_operand_orders() {
    for k in 0..8 {
        let threshold = 1 << k;
        for (predicate, bound) in [
            (IrCmpOp::Uge, threshold),
            (IrCmpOp::Ugt, threshold - 1),
            (IrCmpOp::Ult, threshold),
            (IrCmpOp::Ule, threshold - 1),
        ] {
            for reverse in [false, true] {
                // Every nonzero byte is exercised, including even divisors.
                // Each individual bit can provide the nonzero certificate.
                for bit in 0..8 {
                    let mut src = source(IrType::U8, predicate, bound, reverse);
                    src[0] = bin(
                        Value(2),
                        IrBinOp::Or,
                        v(1),
                        constant(1 << bit, IrType::U8),
                        IrType::U8,
                    );
                    let dst = transformed(&src, rewrite(&src, false).unwrap());
                    for x in 0..256 {
                        for y in 0..256 {
                            assert_eq!(evaluate(&src, x, y), evaluate(&dst, x, y));
                        }
                    }
                }
            }
        }
    }
}

// T == 1 (k == 0): the shift is a no-op, so no LShr instruction is emitted
// and the dividend is compared directly with the divisor.
#[test]
fn threshold_one_emits_no_shift() {
    for predicate in [IrCmpOp::Uge, IrCmpOp::Ugt, IrCmpOp::Ult, IrCmpOp::Ule] {
        for reverse in [false, true] {
            let bound = match predicate {
                IrCmpOp::Uge | IrCmpOp::Ult => 1,
                IrCmpOp::Ugt | IrCmpOp::Ule => 0,
                _ => unreachable!("loop only iterates unsigned ordered predicates"),
            };
            let mut src = source(IrType::U8, predicate, bound, reverse);
            src[0] = bin(
                Value(2),
                IrBinOp::Or,
                v(1),
                constant(1, IrType::U8),
                IrType::U8,
            );
            let Some(replacement) = rewrite(&src, false) else {
                panic!("threshold-one rewrite should succeed for {predicate:?}");
            };
            // k == 0: no LShr may be emitted; the dividend is compared directly.
            assert!(
                !replacement.iter().any(|inst| matches!(
                    inst,
                    Instruction::BinOp {
                        op: IrBinOp::LShr,
                        ..
                    }
                )),
                "LShr must not be emitted for k == 0 ({predicate:?})"
            );
            assert_eq!(replacement.len(), 1);
            let Instruction::Cmp { lhs, rhs, ty, .. } = &replacement[0] else {
                panic!("expected a Cmp replacement");
            };
            assert_eq!(ty, &IrType::U8);
            assert_eq!(rhs, &Operand::Value(Value(2))); // divisor = y | 1
            if reverse {
                assert_eq!(lhs, &Operand::Value(Value(0))); // dividend compared directly
            } else {
                assert_eq!(lhs, &Operand::Value(Value(0)));
            }
            for x in 0..256 {
                for y in 0..256 {
                    assert_eq!(
                        evaluate(&src, x, y),
                        evaluate(&transformed(&src, replacement.clone()), x, y)
                    );
                }
            }
        }
    }
}

#[test]
fn full_width_divisors_include_threshold_products_that_overflow() {
    for ty in [IrType::U16, IrType::U32, IrType::U64] {
        let width = ty.size() * 8;
        let full = u64::MAX >> (64 - width);
        let sign = 1u64 << (width - 1);
        for k in 1..width {
            for (predicate, bound) in [
                (IrCmpOp::Uge, 1 << k),
                (IrCmpOp::Ult, 1 << k),
                (IrCmpOp::Ugt, (1 << k) - 1),
                (IrCmpOp::Ule, (1 << k) - 1),
            ] {
                for reverse in [false, true] {
                    for mask in [1, 2, sign] {
                        let mut src = source(ty, predicate, bound, reverse);
                        src[0] = bin(Value(2), IrBinOp::Or, v(1), constant(mask, ty), ty);
                        let dst = transformed(&src, rewrite(&src, false).unwrap());
                        for x in [0, 1, 2, 3, sign - 1, sign, full - 1, full] {
                            for y in [0, 1, 2, 3, sign - 1, sign, full - 1, full] {
                                assert_eq!(evaluate(&src, x, y), evaluate(&dst, x, y));
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn refuse_unknown_zero_signed_shared_mixed_width_and_non_power_thresholds() {
    for ty in [IrType::I8, IrType::I16, IrType::I32, IrType::I64] {
        assert!(rewrite(&source(ty, IrCmpOp::Uge, 2, false), false).is_none());
    }
    for predicate in [IrCmpOp::Eq, IrCmpOp::Ne, IrCmpOp::Slt, IrCmpOp::Sge] {
        assert!(rewrite(&source(IrType::U64, predicate, 2, false), false).is_none());
    }
    // bound == 1 (T == 1, k == 0) is now accepted: x / (y | 1) >= 1 iff x >= (y | 1) iff x >> 0 >= (y | 1).
    // The divisor y | 1 is proven nonzero by its known-one bit 0.
    for bound in [0, 3, 5, u64::MAX] {
        assert!(rewrite(&source(IrType::U64, IrCmpOp::Uge, bound, false), false).is_none());
    }
    for bound in [u64::MAX, u64::MAX - 1] {
        assert!(rewrite(&source(IrType::U64, IrCmpOp::Ugt, bound, false), false).is_none());
    }
    let src = source(IrType::U64, IrCmpOp::Uge, 2, false);
    assert!(rewrite(&src, true).is_none());
    let mut unknown = src.clone();
    unknown[0] = bin(
        Value(2),
        IrBinOp::And,
        v(1),
        constant(1, IrType::U64),
        IrType::U64,
    );
    assert!(rewrite(&unknown, false).is_none());
    let mut narrow = src.clone();
    if let Instruction::BinOp { ty, .. } = &mut narrow[1] {
        *ty = IrType::U32;
    }
    assert!(rewrite(&narrow, false).is_none());
    let mut signed = src;
    if let Instruction::BinOp { op, .. } = &mut signed[1] {
        *op = IrBinOp::SDiv;
    }
    assert!(rewrite(&signed, false).is_none());
}
