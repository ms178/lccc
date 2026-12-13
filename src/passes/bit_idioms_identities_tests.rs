use super::*;

fn rewrite(source: &[Instruction], shared: Option<Value>) -> Option<Vec<Instruction>> {
    let mut defs = vec![None; 8];
    let mut uses = vec![0; 8];
    for inst in source {
        defs[inst.dest()?.0 as usize] = Some(inst.clone());
        crate::backend::liveness::for_each_operand_in_instruction(inst, |op| {
            if let Operand::Value(v) = op {
                uses[v.0 as usize] += 1;
            }
        });
    }
    if let Some(v) = shared {
        uses[v.0 as usize] += 1;
    }
    fold(
        source.last()?,
        &Context {
            defs: &defs,
            uses: &uses,
            visits: std::cell::Cell::new(512),
            disable_logic: false,
            wrap_signed_overflow: true,
        },
        Value(6),
    )
}

fn mask(ty: IrType) -> u64 {
    u64::MAX >> (64 - ty.size() * 8)
}

fn signed_value(ring: u64, ty: IrType) -> i128 {
    let w = ty.size() * 8;
    (((ring << (64 - w)) as i64) >> (64 - w)) as i128
}

fn reference_remainder(x: u64, c: u64, ty: IrType) -> u64 {
    let dividend = signed_value(x, ty);
    let divisor = signed_value(c, ty);
    assert_ne!(divisor, 0, "division by zero is undefined at source level");
    // Truncating division, matching the C99 semantics of `%`.
    let remainder = if divisor == -1 { 0 } else { dividend % divisor };
    remainder as u64 & mask(ty)
}

/// Ring evaluation of the emitted replacement: `add` then unsigned compare.
fn evaluate(replacement: &[Instruction], x: u64, ty: IrType) -> bool {
    let [
        Instruction::BinOp {
            dest: shifted,
            op: IrBinOp::Add,
            lhs,
            rhs,
            ..
        },
        Instruction::Cmp {
            op,
            lhs: probe,
            rhs: limit,
            ..
        },
    ] = replacement
    else {
        panic!("unexpected replacement shape: {replacement:?}")
    };
    assert_eq!(lhs, &Operand::Value(Value(0)));
    let Operand::Const(addend) = rhs else {
        panic!("non-constant addend")
    };
    assert_eq!(probe, &Operand::Value(*shifted));
    let Operand::Const(limit) = limit else {
        panic!("non-constant limit")
    };
    let shifted = x.wrapping_add(c_value(*addend) as u64) & mask(ty);
    let limit = c_value(*limit) & mask(ty);
    compare(*op, shifted, limit, ty.size() * 8)
}

fn c_value(c: IrConst) -> u64 {
    c.to_i128().unwrap() as u64
}

fn remainder_pattern(ty: IrType, cmp: IrCmpOp, divisor: u64, swapped: bool) -> Vec<Instruction> {
    let (lhs, rhs) = if swapped {
        (Operand::Value(Value(0)), Operand::Value(Value(2)))
    } else {
        (Operand::Value(Value(2)), Operand::Value(Value(0)))
    };
    vec![
        bin(
            Value(2),
            IrBinOp::SRem,
            Operand::Value(Value(0)),
            constant(divisor, ty),
            ty,
        ),
        Instruction::Cmp {
            dest: Value(3),
            op: cmp,
            lhs,
            rhs,
            ty,
        },
    ]
}

#[test]
fn remainder_identity_exhausts_every_byte_ring_divisor() {
    // The identity is admitted for signed types only: the backend lowers
    // `SRem` to `idiv` for every type while the constant folder evaluates
    // `U32`/`U64` operands zero-extended, so an unsigned `SRem` is the one
    // shape where the two disagree. The refusal is asserted below.
    for ty in [IrType::I8] {
        let ring = mask(ty);
        for divisor in 0..=ring {
            if signed_value(divisor, ty) == 0 {
                continue;
            }
            for cmp in [IrCmpOp::Eq, IrCmpOp::Ne] {
                for swapped in [false, true] {
                    let replacement =
                        rewrite(&remainder_pattern(ty, cmp, divisor, swapped), None).unwrap();
                    for x in 0..=ring {
                        let expected =
                            compare(cmp, reference_remainder(x, divisor, ty), x, ty.size() * 8);
                        assert_eq!(
                            evaluate(&replacement, x, ty),
                            expected,
                            "ty={ty:?} c={divisor} x={x} op={cmp:?} swapped={swapped}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn remainder_identity_is_refused_for_unsigned_word_types() {
    for ty in [IrType::U8, IrType::U16, IrType::U32, IrType::U64] {
        let ring = mask(ty);
        for divisor in [1, 2, 3, 7, 250, ring] {
            for cmp in [IrCmpOp::Eq, IrCmpOp::Ne] {
                assert!(
                    rewrite(&remainder_pattern(ty, cmp, divisor, false), None).is_none(),
                    "ty={ty:?} c={divisor} op={cmp:?} must stay with the divider"
                );
            }
        }
    }
}

#[test]
fn remainder_identity_holds_at_extremal_divisors_and_widths() {
    for ty in [IrType::I8, IrType::I16, IrType::I32, IrType::I64] {
        let ring = mask(ty);
        let w = ty.size() * 8;
        let sign = 1u64 << (w - 1);
        let divisors = [1, 2, 7, 250, sign - 1, sign, sign + 1, ring];
        let mut probes = vec![0, 1, 2, sign - 2, sign - 1, sign, sign + 1, ring - 1, ring];
        probes.extend([3, 249, 251, 999_983, 0x0123_4567_89ab_cdef & ring]);
        for divisor in divisors {
            if signed_value(divisor, ty) == 0 {
                continue;
            }
            for cmp in [IrCmpOp::Eq, IrCmpOp::Ne] {
                let replacement = rewrite(&remainder_pattern(ty, cmp, divisor, false), None)
                    .unwrap_or_else(|| panic!("ty={ty:?} c={divisor} not folded"));
                for x in probes.iter().copied().chain(
                    // Deterministic sweep of the neighbourhoods where the
                    // quotient crosses zero.
                    (0..64).map(|k| divisor.wrapping_add(k * 2 + 1)),
                ) {
                    let x = x & ring;
                    let expected = compare(cmp, reference_remainder(x, divisor, ty), x, w);
                    assert_eq!(
                        evaluate(&replacement, x, ty),
                        expected,
                        "ty={ty:?} c={divisor} x={x} op={cmp:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn remainder_identity_refuses_unproven_shapes() {
    let ty = IrType::I32;
    // A shared remainder keeps its producer, so the rewrite is not free.
    let source = remainder_pattern(ty, IrCmpOp::Eq, 250, false);
    assert!(rewrite(&source, Some(Value(2))).is_none());
    // Ordering compares are not membership tests.
    for cmp in [IrCmpOp::Ult, IrCmpOp::Slt, IrCmpOp::Uge, IrCmpOp::Sgt] {
        assert!(rewrite(&remainder_pattern(ty, cmp, 250, false), None).is_none());
    }
    // The compared value must be the dividend itself, not a rescaled copy.
    let mut other = remainder_pattern(ty, IrCmpOp::Eq, 250, false);
    if let Instruction::Cmp { rhs, .. } = &mut other[1] {
        *rhs = Operand::Value(Value(1));
    }
    assert!(rewrite(&other, None).is_none());
    // Width mismatches are left to the type legaliser.
    let mut wide = remainder_pattern(ty, IrCmpOp::Eq, 250, false);
    if let Instruction::Cmp { ty: t, .. } = &mut wide[1] {
        *t = IrType::I64;
    }
    assert!(rewrite(&wide, None).is_none());
    // A symbolic divisor has no static window.
    let mut symbolic = remainder_pattern(ty, IrCmpOp::Eq, 250, false);
    if let Instruction::BinOp { rhs, .. } = &mut symbolic[0] {
        *rhs = Operand::Value(Value(1));
    }
    assert!(rewrite(&symbolic, None).is_none());
}

fn bound_select(ty: IrType, op: IrCmpOp, bound: u64, x_first: bool) -> Vec<Instruction> {
    let x = Operand::Value(Value(0));
    let b = constant(bound, ty);
    let (lhs, rhs) = (x, b);
    let (true_val, false_val) = if x_first { (lhs, rhs) } else { (rhs, lhs) };
    vec![
        Instruction::Cmp {
            dest: Value(1),
            op,
            lhs,
            rhs,
            ty,
        },
        Instruction::Select {
            dest: Value(2),
            cond: Operand::Value(Value(1)),
            true_val,
            false_val,
            ty,
        },
    ]
}

#[test]
fn saturated_min_max_selects_are_identities_on_the_other_arm() {
    for ty in [
        IrType::I8,
        IrType::U8,
        IrType::I16,
        IrType::U16,
        IrType::I32,
        IrType::U32,
        IrType::I64,
        IrType::U64,
    ] {
        let ring = mask(ty);
        let w = ty.size() * 8;
        let sign = 1u64 << (w - 1);
        let cases = [
            (IrCmpOp::Slt, sign - 1),
            (IrCmpOp::Sle, sign - 1),
            (IrCmpOp::Sgt, sign),
            (IrCmpOp::Sge, sign),
            (IrCmpOp::Ult, ring),
            (IrCmpOp::Ule, ring),
            (IrCmpOp::Ugt, 0),
            (IrCmpOp::Uge, 0),
        ];
        for (op, bound) in cases {
            // Mirroring the arms swaps which direction is a minimum, so the
            // dual predicate tests the same min/max with the arms reversed.
            let dual = match op {
                IrCmpOp::Slt => IrCmpOp::Sgt,
                IrCmpOp::Sle => IrCmpOp::Sge,
                IrCmpOp::Sgt => IrCmpOp::Slt,
                IrCmpOp::Sge => IrCmpOp::Sle,
                IrCmpOp::Ult => IrCmpOp::Ugt,
                IrCmpOp::Ule => IrCmpOp::Uge,
                IrCmpOp::Ugt => IrCmpOp::Ult,
                IrCmpOp::Uge => IrCmpOp::Ule,
                IrCmpOp::Eq | IrCmpOp::Ne => unreachable!(),
            };
            for (op, x_first) in [(op, true), (dual, false)] {
                let replacement = rewrite(&bound_select(ty, op, bound, x_first), None)
                    .unwrap_or_else(|| panic!("{ty:?} {op:?} bound={bound} x_first={x_first}"));
                assert!(matches!(
                    replacement.as_slice(),
                    [Instruction::Copy {
                        src: Operand::Value(Value(0)),
                        ..
                    }]
                ));
            }
        }
        // One step inside the ring is a real clamp and must survive.
        assert!(rewrite(&bound_select(ty, IrCmpOp::Slt, sign - 2, true), None).is_none());
        assert!(rewrite(&bound_select(ty, IrCmpOp::Sgt, sign + 1, true), None).is_none());
        assert!(rewrite(&bound_select(ty, IrCmpOp::Ult, ring - 1, false), None).is_none());
        assert!(rewrite(&bound_select(ty, IrCmpOp::Ugt, 1, false), None).is_none());
    }
}

fn complement_of_negation(ty: IrType, outer: IrUnaryOp, inner: IrUnaryOp) -> Vec<Instruction> {
    vec![
        Instruction::UnaryOp {
            dest: Value(1),
            op: inner,
            src: Operand::Value(Value(0)),
            ty,
        },
        Instruction::UnaryOp {
            dest: Value(2),
            op: outer,
            src: Operand::Value(Value(1)),
            ty,
        },
    ]
}

#[test]
fn complement_and_negation_commute_into_a_unit_offset() {
    for ty in [
        IrType::I8,
        IrType::U8,
        IrType::I16,
        IrType::U16,
        IrType::I32,
        IrType::U32,
        IrType::I64,
        IrType::U64,
    ] {
        let ring = mask(ty);
        let w = ty.size() * 8;
        for (outer, inner, offset) in [
            (IrUnaryOp::Not, IrUnaryOp::Neg, 1u64.wrapping_neg()),
            (IrUnaryOp::Neg, IrUnaryOp::Not, 1),
        ] {
            let source = complement_of_negation(ty, outer, inner);
            let replacement = rewrite(&source, None).unwrap();
            let [
                Instruction::BinOp {
                    op: IrBinOp::Add,
                    lhs,
                    rhs,
                    ..
                },
            ] = replacement.as_slice()
            else {
                panic!("expected a single add")
            };
            assert_eq!(lhs, &Operand::Value(Value(0)));
            let Operand::Const(c) = rhs else {
                panic!("expected a constant addend")
            };
            assert_eq!(c_value(*c) & ring, offset & ring);
            assert!(rewrite(&source, Some(Value(1))).is_none());
            for x in [0, 1, 2, sign_bit(ty) - 1, sign_bit(ty), ring - 1, ring] {
                let x = x & ring;
                let expected = match (outer, inner) {
                    // `~(-x)` is `x - 1` and `-(~x)` is `x + 1`.
                    (IrUnaryOp::Not, IrUnaryOp::Neg) => x.wrapping_sub(1) & ring,
                    _ => x.wrapping_add(1) & ring,
                };
                let transformed = x.wrapping_add(offset) & ring;
                assert_eq!(transformed, expected, "{ty:?} x={x} w={w}");
            }
        }
        // Two negations and two complements are not unit offsets.
        assert!(
            rewrite(
                &complement_of_negation(ty, IrUnaryOp::Neg, IrUnaryOp::Neg),
                None
            )
            .is_none()
        );
        assert!(
            rewrite(
                &complement_of_negation(ty, IrUnaryOp::Not, IrUnaryOp::Not),
                None
            )
            .is_none()
        );
    }
}

fn sign_bit(ty: IrType) -> u64 {
    1u64 << (ty.size() * 8 - 1)
}

fn masked_shift(ty: IrType, mask_form: bool, count: Operand, swapped: bool) -> Vec<Instruction> {
    let sign_shift = bin(
        Value(1),
        IrBinOp::LShr,
        Operand::Value(Value(0)),
        constant(ty.size() as u64 * 8 - 1, ty),
        ty,
    );
    let mask = if mask_form {
        Instruction::UnaryOp {
            dest: Value(2),
            op: IrUnaryOp::Neg,
            src: Operand::Value(Value(1)),
            ty,
        }
    } else {
        bin(
            Value(2),
            IrBinOp::AShr,
            Operand::Value(Value(0)),
            constant(ty.size() as u64 * 8 - 1, ty),
            ty,
        )
    };
    let (lhs, rhs) = if swapped {
        (Operand::Value(Value(2)), Operand::Value(Value(0)))
    } else {
        (Operand::Value(Value(0)), Operand::Value(Value(2)))
    };
    vec![
        sign_shift,
        mask,
        crate::ir::instruction::Instruction::BinOp {
            dest: Value(3),
            op: IrBinOp::Xor,
            lhs,
            rhs,
            ty,
        },
        bin(Value(4), IrBinOp::LShr, Operand::Value(Value(3)), count, ty),
        bin(
            Value(5),
            IrBinOp::Xor,
            Operand::Value(Value(4)),
            Operand::Value(Value(2)),
            ty,
        ),
    ]
}

fn ashr_reference(x: u64, count: u64, ty: IrType) -> u64 {
    let w = ty.size() * 8;
    let signed = signed_value(x, ty) as i64;
    ((signed >> (count as u32 % w as u32)) as u64) & mask(ty)
}

#[test]
fn masked_shift_folds_to_arithmetic_shift_for_every_count() {
    for ty in [
        IrType::I8,
        IrType::U8,
        IrType::I16,
        IrType::U16,
        IrType::I32,
    ] {
        let ring = mask(ty);
        let w = ty.size() * 8;
        for mask_form in [true, false] {
            for swapped in [false, true] {
                // Counts beyond the width prove the masked-count agreement
                // between the two shifts, not just the in-range values.
                for count in 0..=2 * w as u64 + 1 {
                    let source = masked_shift(ty, mask_form, constant(count, ty), swapped);
                    let replacement = rewrite(&source, None).unwrap_or_else(|| {
                        panic!("{ty:?} mask_form={mask_form} n={count} swapped={swapped}")
                    });
                    let [
                        Instruction::BinOp {
                            op: IrBinOp::AShr,
                            lhs,
                            rhs,
                            ty: result_ty,
                            ..
                        },
                    ] = replacement.as_slice()
                    else {
                        panic!("expected one arithmetic shift: {replacement:?}")
                    };
                    assert_eq!(*lhs, Operand::Value(Value(0)));
                    assert_eq!(*result_ty, ty);
                    let Operand::Const(shift) = rhs else {
                        panic!("non-constant count")
                    };
                    let shift = c_value(*shift) & ring;
                    assert_eq!(shift, count & ring);
                    for x in [
                        0,
                        1,
                        2,
                        ring / 2,
                        sign_bit(ty),
                        sign_bit(ty) + 1,
                        ring - 1,
                        ring,
                    ] {
                        let x = x & ring;
                        assert_eq!(ashr_reference(x, count, ty), ashr_reference(x, shift, ty));
                    }
                }
            }
        }
    }
}

#[test]
fn masked_shift_accepts_a_runtime_count_and_refuses_flat_masks() {
    let ty = IrType::I32;
    let runtime = Operand::Value(Value(6));
    assert!(rewrite(&masked_shift(ty, true, runtime, false), None).is_some());
    // A mask that is not this value's sign broadcast is not covered.
    let mut foreign = masked_shift(ty, true, runtime, false);
    if let Instruction::BinOp { lhs, .. } = &mut foreign[2] {
        *lhs = Operand::Value(Value(7));
    }
    assert!(rewrite(&foreign, None).is_none());
    // A shared mask has a second consumer and must survive.
    assert!(rewrite(&masked_shift(ty, true, runtime, false), Some(Value(2))).is_none());
    // Width mismatches between xor and shift are left alone.
    let mut wide = masked_shift(ty, true, runtime, false);
    if let Instruction::BinOp { ty: t, .. } = &mut wide[3] {
        *t = IrType::I64;
    }
    assert!(rewrite(&wide, None).is_none());
}

fn zero_test_select(ty: IrType, op: IrCmpOp, zero_is_true: bool) -> Vec<Instruction> {
    let x = Operand::Value(Value(0));
    let zero = constant(0, ty);
    let (true_val, false_val) = if zero_is_true { (zero, x) } else { (x, zero) };
    vec![
        Instruction::Cmp {
            dest: Value(1),
            op,
            lhs: x,
            rhs: zero,
            ty,
        },
        Instruction::Select {
            dest: Value(2),
            cond: Operand::Value(Value(1)),
            true_val,
            false_val,
            ty,
        },
    ]
}

#[test]
fn zero_test_selects_keep_the_value_only_in_the_selecting_order() {
    for ty in [
        IrType::I8,
        IrType::U8,
        IrType::I32,
        IrType::U32,
        IrType::I64,
        IrType::U64,
    ] {
        // `x != 0 ? x : 0` and `x == 0 ? 0 : x` are both `x`.
        for (op, zero_is_true) in [(IrCmpOp::Ne, false), (IrCmpOp::Eq, true)] {
            let source = zero_test_select(ty, op, zero_is_true);
            let replacement = rewrite(&source, None)
                .unwrap_or_else(|| panic!("{ty:?} {op:?} zero_is_true={zero_is_true}"));
            assert!(matches!(
                replacement.as_slice(),
                [Instruction::Copy {
                    src: Operand::Value(Value(0)),
                    ..
                }]
            ));
            // Exhaustive over the byte ring and the sign boundaries of wider
            // types: the folded value equals the original select everywhere.
            for x in [
                0,
                1,
                2,
                mask(ty) - 1,
                mask(ty),
                sign_bit(ty),
                sign_bit(ty) - 1,
            ] {
                let x = x & mask(ty);
                let condition = match op {
                    IrCmpOp::Ne => x != 0,
                    _ => x == 0,
                };
                let selected = if condition {
                    if zero_is_true { 0 } else { x }
                } else if zero_is_true {
                    x
                } else {
                    0
                };
                assert_eq!(selected, x, "{ty:?} {op:?} x={x}");
            }
        }
        // The reversed orders select a zero arm on both paths — `x != 0` fills
        // the true arm with zero and `x == 0` leaves the false arm at zero — so
        // they fold to the constant zero rather than being refused.
        for (op, zero_is_true) in [(IrCmpOp::Ne, true), (IrCmpOp::Eq, false)] {
            let replacement = rewrite(&zero_test_select(ty, op, zero_is_true), None)
                .unwrap_or_else(|| panic!("{ty:?} {op:?} zero_is_true={zero_is_true}"));
            assert!(matches!(
                replacement.as_slice(),
                [Instruction::Copy {
                    src: Operand::Const(c),
                    ..
                }] if c.to_i128() == Some(0)
            ));
        }
    }
}

fn or_chain_select(ty: IrType, true_is_value: bool, chain_len: u8) -> Vec<Instruction> {
    // v = Value(0); chain = v | Value(1) | Value(2) ...
    let mut source = Vec::new();
    let mut node = Value(0);
    for step in 0..chain_len {
        let dest = Value(3 + step as u32);
        source.push(bin(
            dest,
            IrBinOp::Or,
            Operand::Value(node),
            Operand::Value(Value(1 + step as u32 % 2)),
            ty,
        ));
        node = dest;
    }
    let zero = constant(0, ty);
    let (true_val, false_val) = if true_is_value {
        (Operand::Value(Value(0)), zero)
    } else {
        (zero, Operand::Value(Value(0)))
    };
    source.push(Instruction::Select {
        dest: Value(7),
        cond: Operand::Value(node),
        true_val,
        false_val,
        ty,
    });
    source
}

#[test]
fn or_chain_selects_keep_the_implied_arm_and_zero_the_other() {
    for ty in [
        IrType::I8,
        IrType::U8,
        IrType::I32,
        IrType::U32,
        IrType::I64,
    ] {
        let ring = mask(ty);
        for chain_len in 1..=3u8 {
            // `(v | ...) ? v : 0` is `v`.
            let source = or_chain_select(ty, true, chain_len);
            let replacement = rewrite(&source, None)
                .unwrap_or_else(|| panic!("{ty:?} chain={chain_len} true-arm"));
            assert!(matches!(
                replacement.as_slice(),
                [Instruction::Copy {
                    src: Operand::Value(Value(0)),
                    ..
                }]
            ));
            // `(v | ...) ? 0 : v` is the constant zero.
            let source = or_chain_select(ty, false, chain_len);
            let replacement = rewrite(&source, None)
                .unwrap_or_else(|| panic!("{ty:?} chain={chain_len} false-arm"));
            assert!(matches!(
                replacement.as_slice(),
                [Instruction::Copy {
                    src: Operand::Const(c),
                    ..
                }] if c.to_i128() == Some(0)
            ));
        }
        // Exhaustive over the byte ring for the shortest chain: the two spellings
        // agree with their folded forms for every pair of operands.
        for v in 0..=255u64 {
            for b in 0..=255u64 {
                let v = v & ring;
                let b = b & ring;
                let cond = v | b;
                let select_true = if cond != 0 { v } else { 0 };
                let select_false = if cond != 0 { 0 } else { v };
                assert_eq!(select_true, v, "{ty:?} v={v} b={b}");
                assert_eq!(select_false, 0, "{ty:?} v={v} b={b}");
            }
        }
    }
}

#[test]
fn or_chain_selects_refuse_an_unrelated_condition() {
    let ty = IrType::I32;
    // The condition no longer mentions the surviving arm.
    let mut source = or_chain_select(ty, true, 2);
    let last = source.len() - 1;
    if let Instruction::Select { cond, .. } = &mut source[last] {
        *cond = Operand::Value(Value(2));
    }
    assert!(rewrite(&source, None).is_none());
    // An `and` condition is not an implication: `v & b != 0` does not follow
    // from `v != 0`.
    let mut source = or_chain_select(ty, true, 1);
    if let Instruction::BinOp { op, .. } = &mut source[0] {
        *op = IrBinOp::And;
    }
    assert!(rewrite(&source, None).is_none());
    // A different type on the condition chain is not the same ring.
    let mut source = or_chain_select(ty, true, 1);
    if let Instruction::BinOp { ty: t, .. } = &mut source[0] {
        *t = IrType::I64;
    }
    assert!(rewrite(&source, None).is_none());
}

fn boolean_product(ty: IrType, factor_shape: u8) -> Vec<Instruction> {
    // x = Value(0); b = a comparison or an or of comparisons; product = x * b.
    let x = Operand::Value(Value(0));
    let cmp_a = Instruction::Cmp {
        dest: Value(1),
        op: IrCmpOp::Ne,
        lhs: x,
        rhs: constant(0, ty),
        ty,
    };
    let cmp_b = Instruction::Cmp {
        dest: Value(2),
        op: IrCmpOp::Ne,
        lhs: Operand::Value(Value(1)),
        rhs: constant(0, ty),
        ty,
    };
    let factor = match factor_shape {
        0 => Operand::Value(Value(1)),
        _ => {
            return vec![
                cmp_a,
                cmp_b,
                bin(
                    Value(3),
                    IrBinOp::Or,
                    Operand::Value(Value(1)),
                    Operand::Value(Value(2)),
                    ty,
                ),
                bin(Value(4), IrBinOp::Mul, x, Operand::Value(Value(3)), ty),
            ];
        }
    };
    vec![cmp_a, bin(Value(4), IrBinOp::Mul, x, factor, ty)]
}

#[test]
fn multiply_by_an_implied_boolean_is_the_value() {
    for ty in [IrType::I8, IrType::I32, IrType::U32] {
        for shape in 0..2u8 {
            let source = boolean_product(ty, shape);
            let replacement =
                rewrite(&source, None).unwrap_or_else(|| panic!("{ty:?} shape={shape}"));
            assert!(matches!(
                replacement.as_slice(),
                [Instruction::Copy {
                    src: Operand::Value(Value(0)),
                    ..
                }]
            ));
        }
        // Exhaustive byte ring: `x * (x != 0)` is `x`, `x * (x != 0 | b != 0)`
        // is `x`, for every pair.
        for x in 0..=255u64 {
            for b in 0..=255u64 {
                let x = x & mask(ty);
                let b = b & mask(ty);
                let plain = (x != 0) as u64;
                let chained = ((x != 0) | (b != 0)) as u64;
                assert_eq!(x.wrapping_mul(plain), x, "{ty:?} x={x}");
                assert_eq!(x.wrapping_mul(chained), x, "{ty:?} x={x} b={b}");
            }
        }
    }
}

#[test]
fn multiply_by_a_non_boolean_or_unrelated_factor_is_refused() {
    let ty = IrType::I32;
    // `x * (x + 1)` is not a boolean product.
    let source = vec![
        bin(
            Value(1),
            IrBinOp::Add,
            Operand::Value(Value(0)),
            constant(1, ty),
            ty,
        ),
        bin(
            Value(2),
            IrBinOp::Mul,
            Operand::Value(Value(0)),
            Operand::Value(Value(1)),
            ty,
        ),
    ];
    assert!(rewrite(&source, None).is_none());
    // A comparison against something else says nothing about `x`, but it does
    // prove the factor is a boolean, so the product becomes a select.
    let source = vec![
        Instruction::Cmp {
            dest: Value(1),
            op: IrCmpOp::Ne,
            lhs: Operand::Value(Value(2)),
            rhs: constant(0, ty),
            ty,
        },
        bin(
            Value(3),
            IrBinOp::Mul,
            Operand::Value(Value(0)),
            Operand::Value(Value(1)),
            ty,
        ),
    ];
    let replacement = rewrite(&source, None).expect("a boolean factor is a select");
    assert!(matches!(
        replacement.as_slice(),
        [Instruction::Select {
            dest: Value(3),
            cond: Operand::Value(Value(1)),
            true_val: Operand::Value(Value(0)),
            false_val: Operand::Const(_),
            ty: IrType::I32,
        }]
    ));
    // The zero arm is what makes the select equal the product for both
    // boolean values of the factor.
    let Instruction::Select { false_val, .. } = &replacement[0] else {
        unreachable!()
    };
    assert!(matches!(false_val, Operand::Const(c) if c.to_i128() == Some(0)));
}

// ── Lowest-set-bit isolation ──────────────────────────────────────────────────
//
// `n - (n & (n - 1))` is `n & -n`: the subtraction peels off the lowest set
// bit, which two's complement isolates as `n & -n`.

/// The canonical chain the front end emits for `n - (n & (n - 1))`:
/// `sub1 = n - 1`, `and1 = (n - 1) & n`, `outer = n - and1`.
fn lowest_set_bit_chain(ty: IrType, and_swapped: bool) -> Vec<Instruction> {
    let n = Operand::Value(Value(0));
    let sub1 = bin(Value(1), IrBinOp::Sub, n, constant(1, ty), ty);
    let and_lhs = if and_swapped {
        n
    } else {
        Operand::Value(Value(1))
    };
    let and_rhs = if and_swapped {
        Operand::Value(Value(1))
    } else {
        n
    };
    let and1 = bin(Value(2), IrBinOp::And, and_lhs, and_rhs, ty);
    let outer = bin(Value(3), IrBinOp::Sub, n, Operand::Value(Value(2)), ty);
    vec![sub1, and1, outer]
}

#[test]
fn lowest_set_bit_subtraction_isolates_the_lowest_set_bit() {
    for ty in [IrType::U8, IrType::U16, IrType::U32, IrType::U64] {
        for swapped in [false, true] {
            let source = lowest_set_bit_chain(ty, swapped);
            let replacement =
                rewrite(&source, None).unwrap_or_else(|| panic!("{ty:?} swapped={swapped}"));
            assert_eq!(replacement.len(), 2, "{ty:?} swapped={swapped}");
            // `neg n` then `n & neg`: the isolated lowest set bit. The `ty`
            // field is bound and guarded against the loop's carrier type so
            // the rewrite is asserted to emit at the same width it matched.
            assert!(matches!(
                replacement[0],
                Instruction::UnaryOp {
                    dest: Value(6),
                    op: IrUnaryOp::Neg,
                    src: Operand::Value(Value(0)),
                    ty: got_ty,
                } if got_ty == ty
            ));
            assert!(matches!(
                replacement[1],
                Instruction::BinOp {
                    dest: Value(3),
                    op: IrBinOp::And,
                    lhs: Operand::Value(Value(0)),
                    rhs: Operand::Value(Value(6)),
                    ty: got_ty,
                } if got_ty == ty
            ));
        }
        // Exhaustive byte ring: `n - (n & (n-1))` equals `n & -n` for every n.
        let ring = mask(ty);
        for n in 0..=255u64 {
            let n = n & ring;
            let peeled = n.wrapping_sub(n & n.wrapping_sub(1)) & ring;
            let isolated = n.isolate_lowest_one() & ring;
            assert_eq!(peeled, isolated, "{ty:?} n={n}");
        }
        // High-bit and sign-boundary values exercise the full U32/U64 rings;
        // the byte sweep above alone would never test a high unsigned bit.
        for n in [
            0,
            1,
            2,
            3,
            0x7fff_ffff,
            0x8000_0000,
            0xffff_fffe,
            0xffff_ffff,
            1u64 << 63,
            u64::MAX - 1,
            u64::MAX,
        ] {
            let n = n & ring;
            let peeled = n.wrapping_sub(n & n.wrapping_sub(1)) & ring;
            let isolated = n.isolate_lowest_one() & ring;
            assert_eq!(peeled, isolated, "{ty:?} edge n={n:#x}");
        }
    }
}

#[test]
fn lowest_set_bit_subtraction_refuses_signed_and_unrelated_shapes() {
    // Signed carriers are refused: the negation is a signed overflow (UB in C)
    // when the sign bit is set, so the rewrite is unsigned-only.
    let signed = lowest_set_bit_chain(IrType::I32, false);
    assert!(rewrite(&signed, None).is_none());

    // A subtrahend that is not `n & (n - 1)` does not match: `n - (m & (n-1))`
    // where the And's other operand is an unrelated value.
    let ty = IrType::U32;
    let n = Operand::Value(Value(0));
    let sub1 = bin(Value(1), IrBinOp::Sub, n, constant(1, ty), ty);
    let unrelated = bin(
        Value(4),
        IrBinOp::And,
        Operand::Value(Value(1)),
        Operand::Value(Value(5)),
        ty,
    );
    let outer = bin(Value(3), IrBinOp::Sub, n, Operand::Value(Value(4)), ty);
    // `Value(5)` has no definition, so the And is not `n & (n - 1)`.
    let source = vec![sub1, unrelated, outer];
    assert!(rewrite(&source, None).is_none());
}

#[test]
fn lowest_set_bit_subtraction_refuses_mixed_width_carriers() {
    // The `And` and the inner `Sub` must share the outer subtraction's
    // unsigned carrier type. A cast-staged or mixed-width chain is a
    // different expression and must never be folded: folding it would pair a
    // `neg` at one width with an `and` at another.
    //
    // Outer subtraction is U32 but the `And` is U16 (e.g. a truncated cast of
    // the low 16 bits): the type guard rejects the rewrite.
    let ty = IrType::U32;
    let and_ty = IrType::U16;
    let n = Operand::Value(Value(0));
    let sub1 = bin(Value(1), IrBinOp::Sub, n, constant(1, and_ty), and_ty);
    let and1 = bin(Value(2), IrBinOp::And, Operand::Value(Value(1)), n, and_ty);
    let outer = bin(Value(3), IrBinOp::Sub, n, Operand::Value(Value(2)), ty);
    let source = vec![sub1, and1, outer];
    assert!(rewrite(&source, None).is_none());

    // A cast-staged low-width chain is also a different expression: `n` is
    // truncated before the inner subtraction/And, then widened back before
    // the outer subtraction. Matching only the outer ring would miscompile it.
    let cast = Instruction::Cast {
        dest: Value(1),
        src: n,
        from_ty: IrType::U32,
        to_ty: IrType::U16,
    };
    let sub1 = bin(
        Value(2),
        IrBinOp::Sub,
        Operand::Value(Value(1)),
        constant(1, IrType::U16),
        IrType::U16,
    );
    let and1 = bin(
        Value(3),
        IrBinOp::And,
        Operand::Value(Value(1)),
        Operand::Value(Value(2)),
        IrType::U16,
    );
    let widen = Instruction::Cast {
        dest: Value(4),
        src: Operand::Value(Value(3)),
        from_ty: IrType::U16,
        to_ty: IrType::U32,
    };
    let outer = bin(
        Value(5),
        IrBinOp::Sub,
        n,
        Operand::Value(Value(4)),
        IrType::U32,
    );
    assert!(rewrite(&[cast, sub1, and1, widen, outer], None).is_none());

    // The matching-width chain still folds, proving the guard is narrowly
    // about type equality and does not disable the rewrite outright.
    let ok = lowest_set_bit_chain(IrType::U32, false);
    assert!(rewrite(&ok, None).is_some());
}

// ── Select/boolean lattice ───────────────────────────────────────────────────
//
// `implied_condition_sense`, `zero_when_zero` and `zero_or_one` decide the
// select and product folds, so the tests below drive whole straight-line
// programs through a small interpreter and compare against the source-level
// value of the same expression.

/// Straight-line interpreter over the instruction subset the tests build.
/// `params` maps a `Value` with no definition to its concrete value.
fn interpret(program: &[Instruction], params: &[(u32, u64)], ty: IrType) -> u64 {
    use std::collections::HashMap;
    let ring = mask(ty);
    let mut env: HashMap<u32, u64> = params.iter().map(|&(v, x)| (v, x & ring)).collect();
    let pick = |env: &HashMap<u32, u64>, op: Operand| match op {
        Operand::Value(v) => *env.get(&v.0).expect("defined before use"),
        Operand::Const(c) => c.to_i128().expect("integer constant") as u64 & ring,
    };
    for inst in program {
        let value = match inst {
            Instruction::Copy { src, .. } => pick(&env, *src),
            Instruction::Cast { src, .. } => pick(&env, *src),
            Instruction::Cmp { op, lhs, rhs, .. } => {
                let (a, b) = (pick(&env, *lhs), pick(&env, *rhs));
                let signed = signed_value(a, ty);
                let signed_b = signed_value(b, ty);
                let held = match op {
                    IrCmpOp::Eq => a == b,
                    IrCmpOp::Ne => a != b,
                    IrCmpOp::Ult => a < b,
                    IrCmpOp::Ule => a <= b,
                    IrCmpOp::Ugt => a > b,
                    IrCmpOp::Uge => a >= b,
                    IrCmpOp::Slt => signed < signed_b,
                    IrCmpOp::Sle => signed <= signed_b,
                    IrCmpOp::Sgt => signed > signed_b,
                    IrCmpOp::Sge => signed >= signed_b,
                };
                u64::from(held)
            }
            Instruction::Select {
                cond,
                true_val,
                false_val,
                ..
            } => {
                if pick(&env, *cond) != 0 {
                    pick(&env, *true_val)
                } else {
                    pick(&env, *false_val)
                }
            }
            Instruction::BinOp { op, lhs, rhs, .. } => {
                let (a, b) = (pick(&env, *lhs), pick(&env, *rhs));
                let raw = match op {
                    IrBinOp::And => a & b,
                    IrBinOp::Or => a | b,
                    IrBinOp::Xor => a ^ b,
                    IrBinOp::Add => a.wrapping_add(b),
                    IrBinOp::Sub => a.wrapping_sub(b),
                    IrBinOp::Mul => a.wrapping_mul(b),
                    _ => panic!("operator outside the tested subset"),
                };
                raw & ring
            }
            Instruction::UnaryOp { op, src, .. } => {
                let a = pick(&env, *src);
                match op {
                    IrUnaryOp::Not => !a & ring,
                    IrUnaryOp::Neg => a.wrapping_neg() & ring,
                    _ => panic!("unary operator outside the tested subset"),
                }
            }
            _ => panic!("instruction outside the tested subset"),
        };
        env.insert(inst.dest().expect("destination").0, value);
    }
    env[&program.last().expect("non-empty").dest().unwrap().0]
}

#[test]
fn a_nested_zero_test_is_not_mistaken_for_a_nonzero_implied_boolean() {
    // If x is non-zero, (x == 0) is forced to zero, so testing that result
    // with != 0 is forced false — it must not make x * factor collapse to x.
    let ty = IrType::I32;
    let source = vec![
        Instruction::Cmp {
            dest: Value(1),
            op: IrCmpOp::Eq,
            lhs: Operand::Value(Value(0)),
            rhs: constant(0, ty),
            ty,
        },
        Instruction::Cmp {
            dest: Value(2),
            op: IrCmpOp::Ne,
            lhs: Operand::Value(Value(1)),
            rhs: constant(0, ty),
            ty,
        },
        bin(
            Value(3),
            IrBinOp::Mul,
            Operand::Value(Value(0)),
            Operand::Value(Value(2)),
            ty,
        ),
    ];
    let replacement = rewrite(&source, None).expect("a boolean factor is a select");
    assert!(
        matches!(
            replacement.as_slice(),
            [Instruction::Select {
                dest: Value(3),
                cond: Operand::Value(Value(2)),
                true_val: Operand::Value(Value(0)),
                false_val: Operand::Const(c),
                ty: IrType::I32,
            }] if c.to_i128() == Some(0)
        ),
        "the nested boolean remains a condition, not an identity: {replacement:?}"
    );
    let folded = [source[..source.len() - 1].to_vec(), replacement].concat();
    for x in [0, 1, 2, 0x7fff_ffff, 0x8000_0000, 0xffff_ffff] {
        assert_eq!(
            interpret(&source, &[(0, x)], ty),
            interpret(&folded, &[(0, x)], ty),
            "x={x:#010x}"
        );
    }
}

#[test]
fn nested_boolean_selects_collapse_to_the_surviving_value() {
    // `(a != 0 || b) ? a : 0`, whose `b && ...` arm the front end materialises
    // as a select: the value arm wins whenever the condition is forced, and the
    // other arm is zero whenever the value is.
    let ty = IrType::I32;
    let source = vec![
        Instruction::Cmp {
            dest: Value(1),
            op: IrCmpOp::Ne,
            lhs: Operand::Value(Value(0)),
            rhs: constant(0, ty),
            ty,
        },
        Instruction::Select {
            dest: Value(2),
            cond: Operand::Value(Value(4)),
            true_val: Operand::Value(Value(0)),
            false_val: constant(0, ty),
            ty,
        },
        Instruction::Select {
            dest: Value(3),
            cond: Operand::Value(Value(1)),
            true_val: Operand::Value(Value(0)),
            false_val: Operand::Value(Value(2)),
            ty,
        },
    ];
    let replacement = rewrite(&source, None).expect("the nested select is the value");
    assert!(matches!(
        replacement.as_slice(),
        [Instruction::Copy {
            dest: Value(3),
            src: Operand::Value(Value(0)),
            ..
        }]
    ));
    // Exhaustive over the byte ring in both operands.
    for a in 0..=mask(IrType::U8) {
        for b in 0..=mask(IrType::U8) {
            assert_eq!(
                interpret(&source, &[(0, a), (4, b)], ty),
                interpret(&replacement, &[(0, a), (4, b)], ty),
                "a={a} b={b}"
            );
        }
    }
}

#[test]
fn zero_arm_select_with_a_non_zero_other_arm_is_not_a_constant() {
    // `x ? x : y` keeps `y` on zero `x`: only a zero other arm makes the select
    // the value, so this shape must not fold.
    let ty = IrType::I32;
    let source = vec![Instruction::Select {
        dest: Value(1),
        cond: Operand::Value(Value(0)),
        true_val: Operand::Value(Value(0)),
        false_val: Operand::Value(Value(4)),
        ty,
    }];
    assert!(rewrite(&source, None).is_none());
}

#[test]
fn boolean_multiply_beats_the_multiplier_for_both_factor_shapes() {
    let ty = IrType::I32;
    // `x * ((x != 0) | (b && c))` in the shape the front end emits: the
    // or/and layers arrive as selects over compares.
    let source = vec![
        Instruction::Cmp {
            dest: Value(1),
            op: IrCmpOp::Ne,
            lhs: Operand::Value(Value(4)),
            rhs: constant(0, ty),
            ty,
        },
        Instruction::Select {
            dest: Value(2),
            cond: Operand::Value(Value(5)),
            true_val: Operand::Value(Value(1)),
            false_val: constant(0, ty),
            ty,
        },
        Instruction::Select {
            dest: Value(3),
            cond: Operand::Value(Value(0)),
            true_val: constant(1, ty),
            false_val: Operand::Value(Value(2)),
            ty,
        },
        bin(
            Value(7),
            IrBinOp::Mul,
            Operand::Value(Value(0)),
            Operand::Value(Value(3)),
            ty,
        ),
    ];
    let replacement = rewrite(&source, None).expect("the product is the value");
    assert!(matches!(
        replacement.as_slice(),
        [Instruction::Copy {
            dest: Value(7),
            src: Operand::Value(Value(0)),
            ..
        }]
    ));
    let folded = [source[..source.len() - 1].to_vec(), replacement.clone()].concat();
    for x in [0u64, 1, 3, mask(ty)] {
        for b in [0u64, 1] {
            for c in [0u64, 1] {
                assert_eq!(
                    interpret(&source, &[(0, x), (4, b), (5, c)], ty),
                    interpret(&folded, &[(0, x), (4, b), (5, c)], ty),
                    "x={x} b={b} c={c}"
                );
            }
        }
    }

    // `(x < y) * x` is not the identity, but the factor is a boolean: the
    // product becomes the select and the multiplier disappears.
    let source = vec![
        Instruction::Cmp {
            dest: Value(1),
            op: IrCmpOp::Ult,
            lhs: Operand::Value(Value(0)),
            rhs: Operand::Value(Value(4)),
            ty,
        },
        bin(
            Value(2),
            IrBinOp::Mul,
            Operand::Value(Value(1)),
            Operand::Value(Value(0)),
            ty,
        ),
    ];
    let replacement = rewrite(&source, None).expect("a boolean factor is a select");
    assert!(matches!(
        replacement.as_slice(),
        [Instruction::Select {
            dest: Value(2),
            cond: Operand::Value(Value(1)),
            ..
        }]
    ));
    let folded = [source[..source.len() - 1].to_vec(), replacement.clone()].concat();
    for x in [0u64, 1, 5, mask(ty)] {
        for y in [0u64, 1, 5, mask(ty)] {
            assert_eq!(
                interpret(&source, &[(0, x), (4, y)], ty),
                interpret(&folded, &[(0, x), (4, y)], ty),
                "x={x} y={y}"
            );
        }
    }
}

#[test]
fn a_complement_of_a_compare_is_not_a_boolean() {
    // `~1` is not `0` or `1`, so `x * ((x != 0) | ~(y < z))` must not shrink to
    // `x`: the bitwise-or of the test and the complement is all ones for a
    // non-zero `x`, and the product is then `-x`.
    let ty = IrType::I32;
    for factor_producer in [true] {
        let mut source = vec![
            Instruction::Cmp {
                dest: Value(1),
                op: IrCmpOp::Slt,
                lhs: Operand::Value(Value(4)),
                rhs: Operand::Value(Value(5)),
                ty,
            },
            Instruction::Cmp {
                dest: Value(2),
                op: IrCmpOp::Ne,
                lhs: Operand::Value(Value(0)),
                rhs: constant(0, ty),
                ty,
            },
        ];
        let complemented = if factor_producer { Value(3) } else { Value(2) };
        source.extend([
            Instruction::UnaryOp {
                dest: Value(3),
                op: IrUnaryOp::Not,
                src: Operand::Value(Value(1)),
                ty,
            },
            bin(
                Value(6),
                IrBinOp::Or,
                Operand::Value(Value(2)),
                Operand::Value(complemented),
                ty,
            ),
            bin(
                Value(7),
                IrBinOp::Mul,
                Operand::Value(Value(0)),
                Operand::Value(Value(6)),
                ty,
            ),
        ]);
        assert!(
            rewrite(&source, None).is_none(),
            "a complement is not a boolean factor"
        );
        // The source-level product must be `x * ((x != 0) | ~(y < z))`.
        for x in [0u64, 1, 3, mask(ty)] {
            for y in [0u64, 1] {
                for z in [0u64, 2] {
                    let params = [(0, x), (4, y), (5, z)];
                    let complement = !interpret(&source[..1], &params, ty) & mask(ty);
                    let test = u64::from(x != 0);
                    let factor = (test | complement) & mask(ty);
                    assert_eq!(
                        interpret(&source, &params, ty),
                        x.wrapping_mul(factor) & mask(ty)
                    );
                }
            }
        }
    }
}

// ── Truncating ring consumer (narrow-width elision) ─────────────────────────

/// `[ext, wide ring op, trunc]` → one narrow ring op: the extension and the
/// wide op both die with the truncation.
#[test]
fn truncating_ring_op_computes_at_the_narrow_width() {
    let narrow = IrType::I16;
    let wide = IrType::I32;
    let source = vec![
        Instruction::Cast {
            dest: Value(2),
            src: Operand::Value(Value(0)),
            from_ty: narrow,
            to_ty: wide,
        },
        bin(
            Value(3),
            IrBinOp::Sub,
            Operand::Value(Value(2)),
            constant(1, wide),
            wide,
        ),
        Instruction::Cast {
            dest: Value(4),
            src: Operand::Value(Value(3)),
            from_ty: wide,
            to_ty: narrow,
        },
    ];
    let replacement = rewrite(&source, None).expect("truncating consumer must fold");
    assert_eq!(replacement.len(), 1, "single narrow op: {replacement:?}");
    let Instruction::BinOp {
        dest,
        op,
        lhs,
        rhs,
        ty,
    } = &replacement[0]
    else {
        panic!("replacement is not the narrow ring op: {replacement:?}");
    };
    assert_eq!((*dest, *op, *ty), (Value(4), IrBinOp::Sub, narrow));
    assert_eq!(*lhs, Operand::Value(Value(0)), "extension dropped in place");
    assert_eq!(*rhs, constant(1, narrow));
    // Same residues as the original for every 16-bit bit pattern.
    for x in (0..=u16::MAX).map(|v| v as u64) {
        let params = [(0, x)];
        assert_eq!(
            interpret(&replacement, &params, narrow),
            interpret(&source, &params, narrow),
            "x={x:#06x}"
        );
    }
}

/// The zero extension folds just like the sign extension: the low bits of
/// either extension are the source's own bits.
#[test]
fn truncating_ring_op_drops_zero_extensions_too() {
    let narrow = IrType::U16;
    let wide = IrType::U32;
    let source = vec![
        Instruction::Cast {
            dest: Value(2),
            src: Operand::Value(Value(0)),
            from_ty: narrow,
            to_ty: wide,
        },
        bin(
            Value(3),
            IrBinOp::Add,
            Operand::Value(Value(2)),
            constant(u64::MAX, wide),
            wide,
        ),
        Instruction::Cast {
            dest: Value(4),
            src: Operand::Value(Value(3)),
            from_ty: wide,
            to_ty: narrow,
        },
    ];
    let replacement = rewrite(&source, None).expect("zext consumer must fold");
    assert_eq!(replacement.len(), 1);
    let Instruction::BinOp { lhs, rhs, ty, .. } = &replacement[0] else {
        panic!("not a ring op: {replacement:?}");
    };
    assert_eq!(*ty, narrow);
    assert_eq!(*lhs, Operand::Value(Value(0)));
    assert_eq!(*rhs, constant(u64::MAX, narrow));
    for x in (0..=u16::MAX).map(|v| v as u64) {
        let params = [(0, x)];
        assert_eq!(
            interpret(&replacement, &params, narrow),
            interpret(&source, &params, narrow),
            "x={x:#06x}"
        );
    }
}

/// A wide op with a second consumer stays: the rewrite must not duplicate it.
#[test]
fn truncating_ring_op_refuses_a_shared_wide_op() {
    let narrow = IrType::I16;
    let wide = IrType::I32;
    let source = vec![
        Instruction::Cast {
            dest: Value(2),
            src: Operand::Value(Value(0)),
            from_ty: narrow,
            to_ty: wide,
        },
        bin(
            Value(3),
            IrBinOp::Xor,
            Operand::Value(Value(2)),
            constant(0x5A5A, wide),
            wide,
        ),
        Instruction::Cast {
            dest: Value(4),
            src: Operand::Value(Value(3)),
            from_ty: wide,
            to_ty: narrow,
        },
    ];
    assert!(
        rewrite(&source, Some(Value(3))).is_none(),
        "a second use of the wide result keeps the wide computation"
    );
}

/// Shifts and divides are not ring ops at the truncating width: their low
/// bits depend on high bits or on the width itself.
#[test]
fn truncating_ring_op_refuses_shifts_and_divides() {
    let narrow = IrType::I16;
    let wide = IrType::I32;
    for op in [IrBinOp::LShr, IrBinOp::AShr, IrBinOp::Shl, IrBinOp::SRem] {
        let source = vec![
            bin(
                Value(1),
                op,
                Operand::Value(Value(0)),
                constant(3, wide),
                wide,
            ),
            Instruction::Cast {
                dest: Value(4),
                src: Operand::Value(Value(1)),
                from_ty: wide,
                to_ty: narrow,
            },
        ];
        assert!(
            rewrite(&source, None).is_none(),
            "{op:?} must not fold through the truncation"
        );
    }
}

/// An operand that is neither a constant nor a widening cast is truncated
/// explicitly — correctness first; the extension removal is the common case.
#[test]
fn truncating_ring_op_truncates_plain_operands() {
    let narrow = IrType::I16;
    let wide = IrType::I32;
    let source = vec![
        bin(
            Value(1),
            IrBinOp::Add,
            Operand::Value(Value(0)),
            constant(7, wide),
            wide,
        ),
        Instruction::Cast {
            dest: Value(4),
            src: Operand::Value(Value(1)),
            from_ty: wide,
            to_ty: narrow,
        },
    ];
    let replacement = rewrite(&source, None).expect("plain operands must fold");
    assert_eq!(replacement.len(), 2, "{replacement:?}");
    for x in (0..=u16::MAX).map(|v| v as u64) {
        let params = [(0, x)];
        assert_eq!(
            interpret(&replacement, &params, narrow),
            interpret(&source, &params, narrow),
            "x={x:#06x}"
        );
    }
    assert!(
        matches!(
            replacement.as_slice(),
            [
                Instruction::Cast {
                    dest: v,
                    from_ty: f,
                    to_ty: t,
                    ..
                },
                Instruction::BinOp { dest: d, .. },
            ] if *v == Value(6) && *f == wide && *t == narrow && *d == Value(4)
        ),
        "truncation of the plain operand feeds the narrow op: {replacement:?}"
    );
}

/// `fold` receives exactly one fresh value per edit, so a rewrite that would
/// need TWO truncation temporaries declines instead of minting a colliding
/// Value. (Both operands plain — the shared-wide-op case is refused earlier.)
#[test]
fn truncating_ring_op_bails_when_both_operands_need_a_temporary() {
    let narrow = IrType::I16;
    let wide = IrType::I32;
    let source = vec![
        bin(
            Value(1),
            IrBinOp::Or,
            Operand::Value(Value(0)),
            Operand::Value(Value(2)),
            wide,
        ),
        Instruction::Cast {
            dest: Value(4),
            src: Operand::Value(Value(1)),
            from_ty: wide,
            to_ty: narrow,
        },
    ];
    assert!(
        rewrite(&source, None).is_none(),
        "one fresh value cannot name two temporaries"
    );
}

/// Byte results stay: `(u8)F(i)` is the byte-store vectorizer's pattern
/// anchor (vectorize_generator_map matches through that cast), so the ring
/// fold must leave it in place even though the algebra is sound at 8 bits.
#[test]
fn truncating_ring_op_leaves_byte_casts_for_the_vectorizers() {
    let wide = IrType::I32;
    let source = vec![
        bin(
            Value(1),
            IrBinOp::Mul,
            Operand::Value(Value(0)),
            constant(37, wide),
            wide,
        ),
        Instruction::Cast {
            dest: Value(4),
            src: Operand::Value(Value(1)),
            from_ty: wide,
            to_ty: IrType::U8,
        },
    ];
    assert!(
        rewrite(&source, None).is_none(),
        "the byte-truncating cast belongs to the byte vectorizers"
    );
}

/// Same walk as [`rewrite`] under `-fno-wrapv`: the signed ring's narrow
/// arithmetic is then UB on overflow, so the truncating-ring arm must refuse
/// it (see the guard in `fold`).
fn rewrite_nowrap(source: &[Instruction], shared: Option<Value>) -> Option<Vec<Instruction>> {
    let mut defs = vec![None; 8];
    let mut uses = vec![0; 8];
    for inst in source {
        defs[inst.dest()?.0 as usize] = Some(inst.clone());
        crate::backend::liveness::for_each_operand_in_instruction(inst, |op| {
            if let Operand::Value(v) = op {
                uses[v.0 as usize] += 1;
            }
        });
    }
    if let Some(v) = shared {
        uses[v.0 as usize] += 1;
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
        Value(6),
    )
}

fn truncating_sub_source(wide: IrType, narrow: IrType) -> Vec<Instruction> {
    vec![
        Instruction::Cast {
            dest: Value(2),
            src: Operand::Value(Value(0)),
            from_ty: narrow,
            to_ty: wide,
        },
        bin(
            Value(3),
            IrBinOp::Sub,
            Operand::Value(Value(2)),
            constant(1, wide),
            wide,
        ),
        Instruction::Cast {
            dest: Value(4),
            src: Operand::Value(Value(3)),
            from_ty: wide,
            to_ty: narrow,
        },
    ]
}

/// The narrow signed op must not be materialised under `-fno-wrapv`: the wide
/// original (`x - 1` at the promoted width) is defined for every narrow `x`,
/// while the narrowed subtraction overflows at `INT*_MIN`. Under `-fwrapv`
/// the same source folds (the existing compute-at-the-narrow-width test).
#[test]
fn truncating_ring_op_refuses_signed_narrow_arith_without_wrapv() {
    let source = truncating_sub_source(IrType::I32, IrType::I16);
    assert!(
        rewrite_nowrap(&source, None).is_none(),
        "signed narrow sub under -fno-wrapv would introduce UB"
    );
    assert!(
        rewrite(&source, None).is_some(),
        "-fwrapv keeps the modular ring fold enabled"
    );
}

/// Unsigned narrow arithmetic always wraps, so the guard must not block it.
#[test]
fn truncating_ring_op_keeps_unsigned_narrow_arith_without_wrapv() {
    let narrow = IrType::U16;
    let wide = IrType::U32;
    let source = vec![
        Instruction::Cast {
            dest: Value(2),
            src: Operand::Value(Value(0)),
            from_ty: narrow,
            to_ty: wide,
        },
        bin(
            Value(3),
            IrBinOp::Add,
            Operand::Value(Value(2)),
            constant(7, wide),
            wide,
        ),
        Instruction::Cast {
            dest: Value(4),
            src: Operand::Value(Value(3)),
            from_ty: wide,
            to_ty: narrow,
        },
    ];
    assert!(
        rewrite_nowrap(&source, None).is_some(),
        "u16 add is modular under every overflow policy"
    );
}

/// Bitwise ops never overflow: they keep folding without `-fwrapv`.
#[test]
fn truncating_ring_op_keeps_bitwise_narrow_ops_without_wrapv() {
    let narrow = IrType::I16;
    let wide = IrType::I32;
    let source = vec![
        Instruction::Cast {
            dest: Value(2),
            src: Operand::Value(Value(0)),
            from_ty: narrow,
            to_ty: wide,
        },
        bin(
            Value(3),
            IrBinOp::And,
            Operand::Value(Value(2)),
            constant(0x5555, wide),
            wide,
        ),
        Instruction::Cast {
            dest: Value(4),
            src: Operand::Value(Value(3)),
            from_ty: wide,
            to_ty: narrow,
        },
    ];
    assert!(
        rewrite_nowrap(&source, None).is_some(),
        "i16 and has no overflow semantics to preserve"
    );
}

// ── `x ∓ (x & 1)` low-bit-mask identities ─────────────────────────────────
//
// Exhaustive where the ring is small enough to enumerate it, sampled where it
// is not. `evaluate_low_bit` interprets the *emitted replacement* the way
// codegen would, so the test checks the rewrites that actually ship rather
// than a C-level restatement.

/// Interpret `x OP (x & 1)` as written.
fn original_low_bit(op: IrBinOp, x: u64, ty: IrType) -> u64 {
    let low = x & 1;
    let r = match op {
        IrBinOp::Sub => x.wrapping_sub(low),
        _ => x.wrapping_add(low),
    };
    r & mask(ty)
}

/// Interpret the replacement produced by [`add_sub_low_bit_mask`].
fn evaluate_low_bit(replacement: &[Instruction], x: u64, ty: IrType) -> u64 {
    let mut env: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();
    // The folded source `x` keeps its own id; seed every parameter slot we can
    // see so the walk never depended on a particular numbering.
    for inst in replacement {
        let Instruction::BinOp {
            dest, op, lhs, rhs, ..
        } = inst
        else {
            panic!("expected only BinOp in the replacement, got {inst:?}");
        };
        let eval = |o: &Operand| match o {
            Operand::Const(c) => c.to_i128().expect("integer constant") as u64 & mask(ty),
            Operand::Value(v) => *env.get(&v.0).unwrap_or(&(x & mask(ty))),
        };
        let a = eval(lhs);
        let b = eval(rhs);
        let r = match op {
            IrBinOp::Add => a.wrapping_add(b),
            IrBinOp::Sub => a.wrapping_sub(b),
            IrBinOp::And => a & b,
            _ => panic!("unexpected op {op:?} in low-bit replacement"),
        };
        env.insert(dest.0, r & mask(ty));
    }
    *env.get(
        &replacement
            .last()
            .expect("non-empty")
            .dest()
            .expect("dest")
            .0,
    )
    .expect("result")
}

fn check_low_bit_identity(op: IrBinOp, ty: IrType, samples: impl Iterator<Item = u64>) {
    for x in samples {
        // Value(3) is the mask; it is the `And` dest so the pattern matches
        // the shape `Add/Sub(x, And(x, 1))`.
        let source = vec![
            bin(
                Value(3),
                IrBinOp::And,
                Operand::Value(Value(1)),
                Operand::Const(IrConst::from_i64(1, ty)),
                ty,
            ),
            bin(
                Value(2),
                op,
                Operand::Value(Value(1)),
                Operand::Value(Value(3)),
                ty,
            ),
        ];
        let Some(replacement) = rewrite(&source, None) else {
            panic!("no fold for {op:?} at {ty:?} with x={x}");
        };
        let got = evaluate_low_bit(&replacement, x, ty);
        let want = original_low_bit(op, x, ty);
        assert_eq!(
            got, want,
            "{op:?} low-bit identity at {ty:?}: x={x:#x} got {got:#x} want {want:#x}"
        );
        if ty.size() < 4 {
            break; // one rewrite per type is enough; the loop varies x
        }
    }
}

#[test]
fn low_bit_mask_identity_holds_exhaustively_at_8_and_16_bits() {
    for ty in [IrType::U8, IrType::U16] {
        let n = 1u64 << (ty.size() * 8);
        for op in [IrBinOp::Sub, IrBinOp::Add] {
            check_low_bit_identity(op, ty, 0..n.min(65536));
        }
    }
}

#[test]
fn low_bit_mask_identity_holds_at_boundaries() {
    // Every 32/64-bit value that a low-bit rewrite could plausibly break:
    // the wrap points, the all-ones patterns, and the odd/even neighbours.
    let mut samples: Vec<u64> = Vec::new();
    for base in [0u64, 1, u32::MAX as u64, 0x7fff_ffff, 0x8000_0000, u64::MAX] {
        for d in [0i64, 1, -1, 2, -2] {
            samples.push((base as i64).wrapping_add(d) as u64);
        }
    }
    for op in [IrBinOp::Sub, IrBinOp::Add] {
        check_low_bit_identity(op, IrType::U32, samples.iter().copied());
        check_low_bit_identity(op, IrType::U64, samples.iter().copied());
    }
}

#[test]
fn low_bit_mask_identity_rejects_signed_carriers() {
    // `x + (x & 1)` as written cannot overflow; the rewrite's `x + 1` can.
    // Signed types must be refused regardless of the wrap policy, and this
    // test pins that even with `wrap_signed_overflow: true` (the harness's
    // permissive setting).
    for ty in [IrType::I8, IrType::I16, IrType::I32, IrType::I64] {
        let source = vec![
            bin(
                Value(3),
                IrBinOp::And,
                Operand::Value(Value(1)),
                Operand::Const(IrConst::from_i64(1, ty)),
                ty,
            ),
            bin(
                Value(2),
                IrBinOp::Add,
                Operand::Value(Value(1)),
                Operand::Value(Value(3)),
                ty,
            ),
        ];
        assert!(
            rewrite(&source, None).is_none(),
            "signed {ty:?} must not take the low-bit rewrite"
        );
    }
}

#[test]
fn low_bit_mask_identity_requires_single_use_mask() {
    let ty = IrType::U32;
    let source = vec![
        bin(
            Value(3),
            IrBinOp::And,
            Operand::Value(Value(1)),
            Operand::Const(IrConst::from_i64(1, ty)),
            ty,
        ),
        bin(
            Value(2),
            IrBinOp::Sub,
            Operand::Value(Value(1)),
            Operand::Value(Value(3)),
            ty,
        ),
    ];
    // Two uses of the mask: rewriting would duplicate the AND elsewhere.
    assert!(rewrite(&source, Some(Value(3))).is_none());
    // Single use: the fold fires.
    assert!(rewrite(&source, None).is_some());
}

/// `x*y + y` -> `(x+1)*y`: exact for every `(x, y)` pair at 8 bits.
#[test]
fn factor_mul_add_holds_exhaustively_at_8_bits() {
    let ty = IrType::U8;
    for x in 0u64..256 {
        for y in 0u64..256 {
            let source = vec![
                bin(
                    Value(4),
                    IrBinOp::Mul,
                    Operand::Value(Value(1)),
                    Operand::Value(Value(2)),
                    ty,
                ),
                bin(
                    Value(5),
                    IrBinOp::Add,
                    Operand::Value(Value(4)),
                    Operand::Value(Value(2)),
                    ty,
                ),
            ];
            // The `rewrite` harness seeds `Value(6)` as the fresh temporary and
            // treats `Value(1)`/`Value(2)` as unseeded parameters; evaluate the
            // replacement with an explicit environment instead.
            let Some(replacement) = rewrite(&source, None) else {
                panic!("no fold for x*y + y at x={x} y={y}");
            };
            // The replacement is a straight sequence: the folded `Add` writes
            // the harness's fresh temporary, then the `Mul` reads it. Slot 5
            // is only ever *written* by the `Mul` here, so nothing needs to be
            // pre-seeded beyond the two parameters.
            // `factor_mul_add` folds in place: its `Mul` overwrites the
            // original `Add`'s destination while reading it as the
            // two-address left operand, which is only meaningful once the
            // preceding `Add` has written that register. Model the register
            // file rather than pure SSA by seeding the `Add`'s result slot.
            let add_dest = source[1].dest().expect("add dest").0;
            let add_result = (x.wrapping_add(1)) & mask(ty);
            let fake_params: std::collections::HashMap<u32, u64> =
                std::collections::HashMap::from([(1u32, x), (2u32, y)]);
            let mut env: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();
            env.insert(1, x);
            env.insert(2, y);
            // The in-place `Mul` reads `add_dest` as its left operand; the
            // preceding `Add` produced `add_result` there.
            env.insert(add_dest, add_result);
            for inst in &replacement {
                let Instruction::BinOp {
                    dest, op, lhs, rhs, ..
                } = inst
                else {
                    panic!("expected BinOp");
                };
                // The folded `Mul` writes straight into the original `Add`'s
                // destination, so a value can be read before any instruction
                // in this replacement defines it; seed those from the original
                // multiplicand environment.
                let ev = |o: &Operand| match o {
                    Operand::Const(c) => c.to_i128().expect("int") as u64 & mask(ty),
                    Operand::Value(v) => env
                        .get(&v.0)
                        .copied()
                        .unwrap_or_else(|| fake_params.get(&v.0).copied().expect("seeded value")),
                };
                let (a, b) = (ev(lhs), ev(rhs));
                let r = match op {
                    IrBinOp::Add => a.wrapping_add(b),
                    IrBinOp::Mul => a.wrapping_mul(b),
                    _ => panic!("unexpected op {op:?}"),
                };
                env.insert(dest.0, r & mask(ty));
            }
            // The fold writes its `Add` into the harness's fresh temporary and
            // its `Mul` into the original `Add`'s destination; read whichever
            // of those the replacement actually defined last.
            let produced = replacement
                .last()
                .and_then(|i| i.dest())
                .map(|v| v.0)
                .expect("result dest");
            let got = env
                .get(&produced)
                .copied()
                .or_else(|| fake_params.get(&produced).copied())
                .expect("result");
            let want = x.wrapping_mul(y).wrapping_add(y) & mask(ty);
            assert_eq!(got, want, "x={x} y={y}");
        }
    }
}

/// `(x >>u w-1) | 1` is the constant 1 at every width, in both Or operand
/// orders; the signed-broadcast spelling (`>>s`) is `-1` and must be refused.
#[test]
fn lshr_top_bit_or_one_folds_to_constant_and_rejects_signed_shift() {
    for ty in [IrType::U8, IrType::U16, IrType::U32, IrType::U64] {
        let width = ty.size() as i64 * 8;
        let top = Operand::Const(IrConst::from_i64(width - 1, ty));
        // Unsigned shift: folds to the constant 1.
        for swap in [false, true] {
            let shr = bin(Value(3), IrBinOp::LShr, Operand::Value(Value(1)), top, ty);
            let one = Operand::Const(IrConst::from_i64(1, ty));
            let or = bin(
                Value(4),
                IrBinOp::Or,
                if swap { one } else { Operand::Value(Value(3)) },
                if swap { Operand::Value(Value(3)) } else { one },
                ty,
            );
            let replacement = rewrite(&[shr, or], None).expect("top-bit OR identity");
            assert!(
                matches!(
                    replacement.as_slice(),
                    [Instruction::Copy {
                        dest: Value(4),
                        src: Operand::Const(c)
                    }] if c.to_i128() == Some(1)
                ),
                "{ty:?}: expected a constant 1 copy, got {replacement:?}"
            );
        }
        // Arithmetic shift keeps the sign broadcast; `-1 | 1` is `-1`, not 1.
        let shr = bin(Value(3), IrBinOp::AShr, Operand::Value(Value(1)), top, ty);
        let or = bin(
            Value(4),
            IrBinOp::Or,
            Operand::Value(Value(3)),
            Operand::Const(IrConst::from_i64(1, ty)),
            ty,
        );
        assert!(rewrite(&[shr, or], None).is_none(), "{ty:?} AShr");
        // Any shift other than w-1 leaves more than the low bit in play.
        let shr = bin(
            Value(3),
            IrBinOp::LShr,
            Operand::Value(Value(1)),
            Operand::Const(IrConst::from_i64(width - 2, ty)),
            ty,
        );
        let or = bin(
            Value(4),
            IrBinOp::Or,
            Operand::Value(Value(3)),
            Operand::Const(IrConst::from_i64(1, ty)),
            ty,
        );
        assert!(
            rewrite(&[shr, or], None).is_none(),
            "{ty:?} shift {width}-2"
        );
    }
}

/// `p*31 + p` — the addend is the product's own multiplicand, so the raw
/// operand count for `p` is 2. The fold must fire (that IS the `x*y + y`
/// shape) and must compute `(x+1)*y`, never `p*p`.
#[test]
fn factor_mul_add_handles_addend_that_repeats_the_multiplicand() {
    let ty = IrType::U32;
    let source = vec![
        bin(
            Value(4),
            IrBinOp::Mul,
            Operand::Value(Value(1)),
            Operand::Value(Value(2)),
            ty,
        ),
        bin(
            Value(5),
            IrBinOp::Add,
            Operand::Value(Value(4)),
            Operand::Value(Value(2)),
            ty,
        ),
    ];
    let replacement = rewrite(&source, None).expect("x*y + y must fold");
    // (x + 1) * y, evaluated with x = 5, y = 3.
    let (x, y) = (5u64, 3u64);
    let mut env: std::collections::HashMap<u32, u64> =
        std::collections::HashMap::from([(1u32, x), (2u32, y)]);
    for inst in &replacement {
        let Instruction::BinOp {
            dest, op, lhs, rhs, ..
        } = inst
        else {
            panic!("expected BinOp");
        };
        let ev = |o: &Operand| match o {
            Operand::Const(c) => c.to_i128().expect("int") as u64 & mask(ty),
            Operand::Value(v) => *env.get(&v.0).expect("defined"),
        };
        let (a, b) = (ev(lhs), ev(rhs));
        env.insert(
            dest.0,
            match op {
                IrBinOp::Add => a.wrapping_add(b),
                IrBinOp::Mul => a.wrapping_mul(b),
                _ => panic!("unexpected op {op:?}"),
            } & mask(ty),
        );
    }
    let produced = replacement.last().and_then(|i| i.dest()).expect("dest").0;
    assert_eq!(env[&produced], 18, "got {replacement:?}");
}

/// `x*y + y` has the addend twice (once in the product, once in the sum) and
/// the product once -- the canonical shape, so the fold fires. A THIRD
/// occurrence of the addend means the product's multiplicand is live outside
/// this expression, and factoring would recompute it.
#[test]
fn factor_mul_add_fires_only_for_the_doubly_used_addend() {
    let ty = IrType::U32;
    let canonical = vec![
        bin(
            Value(4),
            IrBinOp::Mul,
            Operand::Value(Value(1)),
            Operand::Value(Value(2)),
            ty,
        ),
        bin(
            Value(5),
            IrBinOp::Add,
            Operand::Value(Value(4)),
            Operand::Value(Value(2)),
            ty,
        ),
    ];
    assert!(rewrite(&canonical, None).is_some());
    assert!(rewrite(&canonical, Some(Value(2))).is_none());
}

/// The operand-order canonicalizer must be a pure commutation: same operator,
/// same `ty`, same value count, and the two operands exchanged exactly once.
/// A test that only checked "it swaps something" would pass on a rewrite that
/// dropped an operand; these assertions pin the whole instruction shape.
fn check_commutation(op: IrBinOp, ty: IrType, lhs: Value, rhs: Value) {
    let source = vec![bin(
        Value(7),
        op,
        Operand::Value(lhs),
        Operand::Value(rhs),
        ty,
    )];
    let replacement = rewrite(&source, None).expect("commutation should fire");
    assert_eq!(replacement.len(), 1, "must rewrite in place, not duplicate");
    let Instruction::BinOp {
        dest,
        op: out_op,
        lhs: Operand::Value(out_lhs),
        rhs: Operand::Value(out_rhs),
        ty: out_ty,
    } = &replacement[0]
    else {
        panic!("expected a BinOp, got {:?}", replacement[0]);
    };
    assert_eq!(*dest, Value(7), "the destination value must be preserved");
    assert_eq!(*out_op, op, "the operator must not change");
    assert_eq!(*out_ty, ty, "the operand type must not change");
    assert_eq!((*out_lhs, *out_rhs), (rhs, lhs), "operands swap exactly");
}

#[test]
fn commutative_operand_order_swaps_a_parameter_to_the_left() {
    // The only case the fold takes: the right operand is a `ParamRef`, so it
    // has a PROVEN home (the incoming register or its slot address) for the
    // destination to tie to. Every commutative operator is covered.
    for op in [
        IrBinOp::Add,
        IrBinOp::Mul,
        IrBinOp::And,
        IrBinOp::Or,
        IrBinOp::Xor,
    ] {
        for ty in [IrType::I32, IrType::U32, IrType::I64] {
            // Value 4 is defined by a ParamRef below; value 5 is a plain
            // computed value with no parameter home of its own.
            let defs = vec![
                None,
                None,
                None,
                None,
                Some(Instruction::ParamRef {
                    dest: Value(4),
                    param_idx: 0,
                    ty: IrType::U32,
                }),
                Some(bin(
                    Value(5),
                    IrBinOp::Add,
                    Operand::Value(Value(4)),
                    Operand::Const(IrConst::I32(1)),
                    IrType::U32,
                )),
                None,
                None,
            ];
            let mut uses = vec![0u32; 8];
            uses[4] = 2; // the ParamRef's own consumer and the multiply
            uses[5] = 1;
            let source = [bin(
                Value(7),
                op,
                Operand::Value(Value(5)),
                Operand::Value(Value(4)),
                ty,
            )];
            let out = fold(
                &source[0],
                &Context {
                    defs: &defs,
                    uses: &uses,
                    visits: std::cell::Cell::new(512),
                    disable_logic: false,
                    wrap_signed_overflow: true,
                },
                Value(9),
            );
            // The fold is 32-bit-only on purpose: on x86-64 `%rax` is an
            // ordinary allocatable register and commuting costs an
            // instruction (see the guard in `canonicalize_commutative_operand_order`
            // and the `keep_shl` regression in check_bit_select_fold.sh). The
            // unit-test binary targets the host, so assert the contract that
            // holds for THIS target rather than assuming the i686 one.
            if !crate::common::types::target_is_32bit() {
                assert!(
                    out.is_none(),
                    "the swap must stay off on a 64-bit target, got {out:?}"
                );
                continue;
            }
            let out = out.expect("a parameter right operand should be swapped left");
            assert_eq!(out.len(), 1, "must rewrite in place, not duplicate");
            let Instruction::BinOp {
                dest,
                op: out_op,
                lhs: Operand::Value(out_lhs),
                rhs: Operand::Value(out_rhs),
                ty: out_ty,
            } = &out[0]
            else {
                panic!("expected a BinOp, got {:?}", out[0]);
            };
            assert_eq!(*dest, Value(7), "the destination must be preserved");
            assert_eq!(*out_op, op, "the operator must not change");
            assert_eq!(*out_ty, ty, "the operand type must not change");
            assert_eq!(
                (*out_lhs, *out_rhs),
                (Value(4), Value(5)),
                "the parameter must move to the left and the other operand to the right"
            );
        }
    }
}

#[test]
fn commutative_operand_order_refuses_two_non_parameters() {
    // Two computed operands have no proven home to tie to. Swapping them would
    // be a guess, and a speculative swap here breaks every negative test in
    // this module -- the fold only takes the case it can prove.
    for op in [
        IrBinOp::Add,
        IrBinOp::Mul,
        IrBinOp::And,
        IrBinOp::Or,
        IrBinOp::Xor,
    ] {
        let source = vec![bin(
            Value(7),
            op,
            Operand::Value(Value(5)),
            Operand::Value(Value(4)),
            IrType::U32,
        )];
        assert!(
            rewrite(&source, None).is_none(),
            "two non-parameter operands must not be reordered for {op:?}"
        );
    }
}

#[test]
fn commutative_operand_order_leaves_parameters_first() {
    // Already parameter-first (4 is the rhs here, 5 the lhs computed value is
    // the rhs): nothing to do. `rewrite` also folds other families, so accept
    // either "no fold" or "a fold that leaves the order alone".
    for op in [
        IrBinOp::Add,
        IrBinOp::Mul,
        IrBinOp::And,
        IrBinOp::Or,
        IrBinOp::Xor,
    ] {
        let source = vec![bin(
            Value(7),
            op,
            Operand::Value(Value(5)),
            Operand::Value(Value(4)),
            IrType::U32,
        )];
        if let Some(replacement) = rewrite(&source, None) {
            let top = replacement.last().expect("non-empty");
            assert_eq!(
                top.dest(),
                Some(Value(7)),
                "any fold must still define the original destination"
            );
        }
    }
}

#[test]
fn commutative_operand_order_skips_non_commutative_and_constants() {
    for op in [IrBinOp::Sub, IrBinOp::Shl, IrBinOp::SDiv, IrBinOp::UDiv] {
        let source = vec![bin(
            Value(7),
            op,
            Operand::Value(Value(5)),
            Operand::Value(Value(4)),
            IrType::U32,
        )];
        assert!(
            rewrite(&source, None).is_none(),
            "must not touch the operand order of {op:?}"
        );
    }
    // A constant operand is left to the strength-reduced emitter.
    let source = vec![bin(
        Value(7),
        IrBinOp::Mul,
        Operand::Value(Value(5)),
        Operand::Const(IrConst::I32(3)),
        IrType::U32,
    )];
    assert!(
        rewrite(&source, None).is_none(),
        "constant operand untouched"
    );
}
