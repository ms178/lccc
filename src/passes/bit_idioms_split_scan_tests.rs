//! The split scan must test exactly the half whose count it selects.
use super::*;

fn value(id: u32) -> Operand {
    Operand::Value(Value(id))
}

fn split_scan(
    full_ty: IrType,
    op: IrUnaryOp,
    cmp: Option<(IrCmpOp, IrType, bool)>,
) -> Vec<Instruction> {
    let half_ty = match full_ty {
        IrType::U16 => IrType::U8,
        IrType::U32 => IrType::U16,
        IrType::U64 => IrType::U32,
        _ => unreachable!(),
    };
    let half = (half_ty.size() * 8) as u64;
    let (tested, other) = if matches!(op, IrUnaryOp::Clz | IrUnaryOp::ClzNonZero) {
        (value(3), value(1))
    } else {
        (value(1), value(3))
    };
    let mut code = vec![
        Instruction::Cast {
            dest: Value(1),
            src: value(0),
            from_ty: full_ty,
            to_ty: half_ty,
        },
        Instruction::BinOp {
            dest: Value(2),
            op: IrBinOp::LShr,
            lhs: value(0),
            rhs: constant(half, full_ty),
            ty: full_ty,
        },
        Instruction::Cast {
            dest: Value(3),
            src: value(2),
            from_ty: full_ty,
            to_ty: half_ty,
        },
        Instruction::UnaryOp {
            dest: Value(4),
            op,
            src: tested,
            ty: half_ty,
        },
        Instruction::UnaryOp {
            dest: Value(5),
            op,
            src: other,
            ty: half_ty,
        },
        Instruction::BinOp {
            dest: Value(6),
            op: IrBinOp::Add,
            lhs: value(5),
            rhs: constant(half, half_ty),
            ty: half_ty,
        },
    ];
    let mut cond = tested;
    let mut true_val = value(4);
    let mut false_val = value(6);
    if let Some((op, ty, swapped)) = cmp {
        let zero = constant(0, ty);
        code.push(Instruction::Cmp {
            dest: Value(7),
            op,
            lhs: if swapped { zero } else { tested },
            rhs: if swapped { tested } else { zero },
            ty,
        });
        cond = value(7);
        if op == IrCmpOp::Eq {
            std::mem::swap(&mut true_val, &mut false_val);
        }
    }
    code.push(Instruction::Select {
        dest: Value(8),
        cond,
        true_val,
        false_val,
        ty: half_ty,
    });
    code
}

fn rewrite(code: &[Instruction], extra_use: Option<u32>) -> Option<Vec<Instruction>> {
    let mut defs = vec![None; 16];
    let mut uses = vec![0; 16];
    for inst in code {
        defs[inst.dest().unwrap().0 as usize] = Some(inst.clone());
        inst.for_each_used_value(|id| uses[id as usize] += 1);
    }
    if let Some(id) = extra_use {
        uses[id as usize] += 1;
    }
    fold_split_half(
        code.last().unwrap(),
        &Context {
            defs: &defs,
            uses: &uses,
            visits: std::cell::Cell::new(512),
            disable_logic: false,
            wrap_signed_overflow: true,
        },
        &Facts(vec![]),
        Value(9),
    )
}

fn execute(code: &[Instruction], input: u64) -> u64 {
    let mut values = [0u64; 16];
    values[0] = input;
    for inst in code {
        let get = |op: Operand| match op {
            Operand::Value(v) => values[v.0 as usize],
            Operand::Const(c) => c.to_i64().unwrap() as u64,
        };
        let result = match inst {
            Instruction::Cast { src, to_ty, .. } => {
                get(*src) & (u64::MAX >> (64 - to_ty.size() * 8))
            }
            Instruction::BinOp {
                op, lhs, rhs, ty, ..
            } => {
                let result = match op {
                    IrBinOp::Add => get(*lhs).wrapping_add(get(*rhs)),
                    IrBinOp::Or => get(*lhs) | get(*rhs),
                    IrBinOp::LShr => get(*lhs) >> get(*rhs),
                    _ => panic!("unexpected binop {op:?}"),
                };
                result & (u64::MAX >> (64 - ty.size() * 8))
            }
            Instruction::UnaryOp { op, src, ty, .. } => {
                let bits = ty.size() * 8;
                let input = get(*src) & (u64::MAX >> (64 - bits));
                match op {
                    IrUnaryOp::Clz => u64::from(input.leading_zeros()) - (64 - bits) as u64,
                    IrUnaryOp::Ctz if input == 0 => bits as u64,
                    IrUnaryOp::Ctz => u64::from(input.trailing_zeros()),
                    _ => panic!("unexpected scan {op:?}"),
                }
            }
            Instruction::Cmp {
                op, lhs, rhs, ty, ..
            } => {
                let mask = u64::MAX >> (64 - ty.size() * 8);
                let a = get(*lhs) & mask;
                let b = get(*rhs) & mask;
                u64::from(match op {
                    IrCmpOp::Eq => a == b,
                    IrCmpOp::Ne => a != b,
                    IrCmpOp::Ugt => a > b,
                    _ => panic!("unexpected comparison {op:?}"),
                })
            }
            Instruction::Select {
                cond,
                true_val,
                false_val,
                ..
            } => get(if get(*cond) != 0 {
                *true_val
            } else {
                *false_val
            }),
            _ => panic!("unexpected instruction {inst:?}"),
        };
        values[inst.dest().unwrap().0 as usize] = result;
    }
    values[8]
}

#[test]
fn split_scans_agree_over_every_word_and_wide_edges() {
    crate::common::types::set_target_ptr_size(8);
    for (full, half) in [
        (IrType::U16, IrType::U8),
        (IrType::U32, IrType::U16),
        (IrType::U64, IrType::U32),
    ] {
        let mut inputs: Vec<u64> = if full == IrType::U16 {
            (0..=0xffff).collect()
        } else {
            vec![0, u64::MAX]
        };
        for bit in 0..full.size() * 8 {
            let one = 1u64 << bit;
            inputs.extend([one, one - 1, one.wrapping_add(1), !one]);
        }
        for op in [IrUnaryOp::Ctz, IrUnaryOp::Clz] {
            for cmp in [
                None,
                Some((IrCmpOp::Ne, half, false)),
                Some((IrCmpOp::Ne, half, true)),
                Some((IrCmpOp::Eq, half, false)),
                Some((IrCmpOp::Eq, half, true)),
                Some((IrCmpOp::Ugt, half, false)),
            ] {
                let original = split_scan(full, op, cmp);
                let replacement =
                    rewrite(&original, None).expect("whole-half zero test should merge");
                let mut reduced = original[..original.len() - 1].to_vec();
                reduced.extend(replacement);
                for &input in &inputs {
                    assert_eq!(
                        execute(&reduced, input),
                        execute(&original, input),
                        "{full:?}, {op:?}, {cmp:?}, {input:#x}"
                    );
                }
            }
        }
    }
}

#[test]
fn testing_only_a_byte_of_the_half_is_not_a_split_scan() {
    for op in [IrUnaryOp::Ctz, IrUnaryOp::Clz] {
        for cmp in [IrCmpOp::Eq, IrCmpOp::Ne, IrCmpOp::Ugt] {
            let original = split_scan(IrType::U32, op, Some((cmp, IrType::U8, false)));
            let input = if op == IrUnaryOp::Ctz {
                0x100
            } else {
                0x0100_0000
            };
            // This test selects the zero arm even though the scanned half
            // contains a set bit. A full-word scan would answer 8 or 7.
            assert_eq!(execute(&original, input), 32);
            assert!(rewrite(&original, None).is_none(), "{op:?}, {cmp:?}");
        }
    }
}

#[test]
fn split_scan_refuses_shared_results_mismatched_halves_and_undefined_zero() {
    for op in [IrUnaryOp::Ctz, IrUnaryOp::Clz] {
        let original = split_scan(IrType::U32, op, Some((IrCmpOp::Ne, IrType::U16, false)));
        for shared in [4, 5, 6, 7] {
            assert!(
                rewrite(&original, Some(shared)).is_none(),
                "shared v{shared}"
            );
        }
        let mut wrong_half = original.clone();
        if let Instruction::BinOp { rhs, .. } = &mut wrong_half[1] {
            *rhs = constant(8, IrType::U32);
        }
        assert!(rewrite(&wrong_half, None).is_none());
        let mut different_word = original.clone();
        if let Instruction::BinOp { lhs, .. } = &mut different_word[1] {
            *lhs = value(10);
        }
        assert!(rewrite(&different_word, None).is_none());
        let mut zero_is_not_width = original.clone();
        if let Instruction::BinOp { op, .. } = &mut zero_is_not_width[5] {
            *op = IrBinOp::Or;
        }
        assert!(rewrite(&zero_is_not_width, None).is_none());
        let mut undefined_zero = original;
        if let Instruction::UnaryOp { op, .. } = &mut undefined_zero[4] {
            *op = if *op == IrUnaryOp::Ctz {
                IrUnaryOp::CtzNonZero
            } else {
                IrUnaryOp::ClzNonZero
            };
        }
        assert!(rewrite(&undefined_zero, None).is_none());
    }
}

#[test]
fn a_pair_target_does_not_widen_its_native_scan() {
    crate::common::types::set_target_ptr_size(4);
    let original = split_scan(IrType::U64, IrUnaryOp::Ctz, None);
    assert!(rewrite(&original, None).is_none());
    crate::common::types::set_target_ptr_size(8);
}
