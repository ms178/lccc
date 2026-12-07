//! Production-matcher tests for scalar bit-mask identities:
//!
//! * [`super::fold_shift_pair_into_mask`] — `(x << k) >>u k` becomes `x & (2^(W-k) - 1)`
//!   (LLVM's `InstCombine` "shift pair to mask"; the audit's `#233830` cohort
//!   kept hitting it in byte/nibble extraction).
//! * [`super::fold_lshr_shl_pair_into_mask`] — `(x >>u k) << k` clears the low
//!   `k` bits, and [`super::fold_lshr_shl_unequal_counts`] handles the measured
//!   `k` / `k+1` form as a doubled-and mask.
//! * [`super::fold_unit_interval_test`] — `(x == 0) | (x == 1)` becomes
//!   `x <=u 1`, and `(x != 0) & (x != 1)` becomes `x >u 1` (the comparator form
//!   of the implied-false disjunct in LLVM #234703 and the guarded-OR fold in
//!   #237533).
//!
//! The semantic checks evaluate the ORIGINAL instruction pair and the
//! REPLACEMENT the matcher returns.  They are exhaustive over every value of
//! the 8- and 16-bit rings, and boundary-plus-sweep for 32 and 64 bits, which
//! is what the campaign's protocol calls a reduced proof: the identity is
//! width-generic, but only the small rings are enumerated.
//!
//! The first draft of the shift fold masked with `2^k - 1` instead of
//! `2^(W-k) - 1` and was wrong for every `x` with a bit at or above `k`.
//! `shl_lshr_mask_matches_the_pair_exhaustively` is the test that now fails if
//! anybody reintroduces that mistake: it compares the emitted mask against the
//! pair's own two-step evaluation rather than against a hand-written constant.

use super::*;

fn v(n: u32) -> Operand {
    Operand::Value(Value(n))
}

fn ring_mask(bits: u32) -> u64 {
    if bits >= 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    }
}

/// `(x << k) >>u k` evaluated exactly as the two IR instructions would be, in
/// a container wide enough to do the left shift without losing bits.
fn pair_value(x: u64, k: u32, bits: u32) -> u64 {
    let mask = ring_mask(bits);
    let shifted = if k == 0 { x } else { (x << k) & mask };
    (shifted >> k) & mask
}

fn shl_lshr_fixture(
    ty: IrType,
    amount: u64,
    shift_amount: Option<u64>,
) -> (Vec<Option<Instruction>>, Instruction) {
    let mut defs = vec![None; 4];
    defs[1] = Some(Instruction::BinOp {
        dest: Value(1),
        op: IrBinOp::Shl,
        lhs: v(0),
        rhs: Operand::Const(IrConst::from_i64(shift_amount.unwrap_or(amount) as i64, ty)),
        ty,
    });
    let inst = Instruction::BinOp {
        dest: Value(2),
        op: IrBinOp::LShr,
        lhs: v(1),
        rhs: Operand::Const(IrConst::from_i64(amount as i64, ty)),
        ty,
    };
    (defs, inst)
}

fn expect_and_mask(replacement: &Instruction, ty: IrType, bits: u32, amount: u32) -> bool {
    let Instruction::BinOp {
        dest,
        op: IrBinOp::And,
        lhs,
        rhs: Operand::Const(mask),
        ty: and_ty,
    } = replacement
    else {
        return false;
    };
    *dest == Value(2)
        && *lhs == v(0)
        && *and_ty == ty
        && mask.to_i128() == Some(((1u64 << (bits - amount)) - 1) as i128)
}

#[test]
fn shl_lshr_mask_matches_the_pair_exhaustively() {
    // Every value of the 8- and 16-bit rings, every legal amount.
    for (ty, bits) in [(IrType::U8, 8u32), (IrType::U16, 16)] {
        for amount in 1..bits {
            let (defs, inst) = shl_lshr_fixture(ty, amount as u64, None);
            let replacement = fold_shift_pair_into_mask(&inst, &defs).expect("pair folds");
            assert!(
                expect_and_mask(&replacement, ty, bits, amount),
                "{ty:?} k={amount}: mask must be 2^(W-k)-1"
            );
            let Some(Operand::Const(mask)) = (match &replacement {
                Instruction::BinOp { rhs, .. } => Some(*rhs),
                _ => None,
            }) else {
                panic!("replacement must be an AND against a constant");
            };
            let mask = mask.to_i128().expect("integer constant") as u64;
            for x in 0..(1u64 << bits) {
                assert_eq!(
                    pair_value(x, amount, bits),
                    x & mask,
                    "{ty:?} k={amount} x={x}"
                );
            }
        }
    }
}

#[test]
fn shl_lshr_mask_matches_boundaries_at_32_and_64() {
    // Not exhaustive at these widths by construction; boundaries, the mask
    // edge, alternating bits and a deterministic sweep.
    for (ty, bits) in [
        (IrType::U32, 32u32),
        (IrType::I32, 32),
        (IrType::U64, 64),
        (IrType::I64, 64),
    ] {
        let full = ring_mask(bits);
        let mut probes = vec![
            0,
            1,
            full,
            full - 1,
            1u64 << (bits - 1),
            (1u64 << (bits - 1)) - 1,
        ];
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..64 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            probes.push(s & full);
        }
        // 64-bit widths admit only `k >= 32` (the mask must fit an immediate).
        let amounts: &[u32] = if bits == 64 {
            &[32, 33, 40, bits - 2, bits - 1]
        } else {
            &[1, 2, bits / 2, bits - 2, bits - 1]
        };
        for &amount in amounts {
            let (defs, inst) = shl_lshr_fixture(ty, amount as u64, None);
            let replacement = fold_shift_pair_into_mask(&inst, &defs).expect("pair folds");
            assert!(
                expect_and_mask(&replacement, ty, bits, amount),
                "{ty:?} k={amount}"
            );
            let Instruction::BinOp {
                rhs: Operand::Const(mask),
                ..
            } = &replacement
            else {
                panic!("and");
            };
            let mask = mask.to_i128().expect("integer constant") as u64;
            for &x in &probes {
                assert_eq!(
                    pair_value(x, amount, bits),
                    x & mask,
                    "{ty:?} k={amount} x={x:#x}"
                );
            }
        }
    }
}

#[test]
fn shl_lshr_mask_refuses_every_non_member() {
    // Arithmetic right shift: a sign extension of a low field, never a mask.
    let mut defs = vec![None; 4];
    defs[1] = Some(Instruction::BinOp {
        dest: Value(1),
        op: IrBinOp::Shl,
        lhs: v(0),
        rhs: Operand::Const(IrConst::from_i64(3, IrType::I32)),
        ty: IrType::I32,
    });
    let ashr = Instruction::BinOp {
        dest: Value(2),
        op: IrBinOp::AShr,
        lhs: v(1),
        rhs: Operand::Const(IrConst::from_i64(3, IrType::I32)),
        ty: IrType::I32,
    };
    assert!(fold_shift_pair_into_mask(&ashr, &defs).is_none());

    // k == 0 is already the identity.
    let (defs, inst) = shl_lshr_fixture(IrType::U32, 0, None);
    assert!(fold_shift_pair_into_mask(&inst, &defs).is_none());

    // k >= W is undefined in C and is refused rather than folded.
    let (defs, inst) = shl_lshr_fixture(IrType::U32, 32, None);
    assert!(fold_shift_pair_into_mask(&inst, &defs).is_none());
    let (defs, inst) = shl_lshr_fixture(IrType::U32, 40, None);
    assert!(fold_shift_pair_into_mask(&inst, &defs).is_none());

    // A mask wider than 32 bits needs a materialized constant on every
    // supported target, which costs more than the pair it would replace.
    let (defs, inst) = shl_lshr_fixture(IrType::U64, 1, None);
    assert!(fold_shift_pair_into_mask(&inst, &defs).is_none());
    let (defs, inst) = shl_lshr_fixture(IrType::U64, 31, None);
    assert!(fold_shift_pair_into_mask(&inst, &defs).is_none());
    let (defs, inst) = shl_lshr_fixture(IrType::U64, 32, None);
    assert!(fold_shift_pair_into_mask(&inst, &defs).is_some());

    // Mismatched amounts and mismatched widths are different operations.
    let (defs, inst) = shl_lshr_fixture(IrType::U32, 3, Some(4));
    assert!(fold_shift_pair_into_mask(&inst, &defs).is_none());
    let mut defs = vec![None; 4];
    defs[1] = Some(Instruction::BinOp {
        dest: Value(1),
        op: IrBinOp::Shl,
        lhs: v(0),
        rhs: Operand::Const(IrConst::from_i64(3, IrType::U64)),
        ty: IrType::U64,
    });
    let mixed = Instruction::BinOp {
        dest: Value(2),
        op: IrBinOp::LShr,
        lhs: v(1),
        rhs: Operand::Const(IrConst::from_i64(3, IrType::U32)),
        ty: IrType::U32,
    };
    assert!(fold_shift_pair_into_mask(&mixed, &defs).is_none());

    // A non-constant amount is a different value for each call.
    let mut defs = vec![None; 4];
    defs[1] = Some(Instruction::BinOp {
        dest: Value(1),
        op: IrBinOp::Shl,
        lhs: v(0),
        rhs: v(3),
        ty: IrType::U32,
    });
    let variable = Instruction::BinOp {
        dest: Value(2),
        op: IrBinOp::LShr,
        lhs: v(1),
        rhs: v(3),
        ty: IrType::U32,
    };
    assert!(fold_shift_pair_into_mask(&variable, &defs).is_none());
}

fn cmp_of(value: u32, op: IrCmpOp, constant: i64, ty: IrType, dest: u32) -> Instruction {
    Instruction::Cmp {
        dest: Value(dest),
        op,
        lhs: v(value),
        rhs: Operand::Const(IrConst::from_i64(constant, ty)),
        ty,
    }
}

fn membership_fixture(
    logic: IrBinOp,
    op: IrCmpOp,
    left: (u32, i64),
    right: (u32, i64),
    ty: IrType,
) -> (Vec<Option<Instruction>>, Instruction) {
    let mut defs = vec![None; 6];
    defs[1] = Some(cmp_of(left.0, op, left.1, ty, 1));
    defs[2] = Some(cmp_of(right.0, op, right.1, ty, 2));
    let inst = Instruction::BinOp {
        dest: Value(3),
        op: logic,
        lhs: v(1),
        rhs: v(2),
        ty: IrType::I8,
    };
    (defs, inst)
}

fn cmp_holds(op: IrCmpOp, a: u64, b: u64, bits: u32) -> bool {
    let mask = ring_mask(bits);
    let (a, b) = (a & mask, b & mask);
    let sign = 1u64 << (bits - 1);
    match op {
        IrCmpOp::Eq => a == b,
        IrCmpOp::Ne => a != b,
        IrCmpOp::Ult => a < b,
        IrCmpOp::Ule => a <= b,
        IrCmpOp::Ugt => a > b,
        IrCmpOp::Uge => a >= b,
        IrCmpOp::Slt => ((a ^ sign).wrapping_sub(sign)) < ((b ^ sign).wrapping_sub(sign)),
        IrCmpOp::Sle => ((a ^ sign).wrapping_sub(sign)) <= ((b ^ sign).wrapping_sub(sign)),
        IrCmpOp::Sgt => ((a ^ sign).wrapping_sub(sign)) > ((b ^ sign).wrapping_sub(sign)),
        IrCmpOp::Sge => ((a ^ sign).wrapping_sub(sign)) >= ((b ^ sign).wrapping_sub(sign)),
    }
}

#[test]
fn zero_one_membership_matches_the_pair_exhaustively() {
    // Both directions, both operand orders, both constant positions, on the
    // 8- and 16-bit rings where every value can be enumerated.
    for (ty, bits) in [(IrType::U8, 8u32), (IrType::U16, 16)] {
        for (logic, cmp_op, want) in [
            (IrBinOp::Or, IrCmpOp::Eq, IrCmpOp::Ule),
            (IrBinOp::And, IrCmpOp::Ne, IrCmpOp::Ugt),
        ] {
            for (left, right) in [((0u32, 0i64), (0u32, 1i64)), ((0, 1), (0, 0))] {
                let (defs, inst) = membership_fixture(logic, cmp_op, left, right, ty);
                let replacement = fold_unit_interval_test(&inst, &defs).expect("membership folds");
                let Instruction::Cmp {
                    dest,
                    op,
                    lhs,
                    rhs: Operand::Const(one),
                    ty: cmp_ty,
                } = &replacement
                else {
                    panic!("replacement must be a single comparison");
                };
                assert_eq!(*dest, Value(3));
                assert_eq!(*op, want);
                assert_eq!(*lhs, v(0), "the compared value is the shared root");
                assert_eq!(*cmp_ty, ty);
                assert_eq!(one.to_i128(), Some(1));
                for x in 0..(1u64 << bits) {
                    let original = if logic == IrBinOp::Or {
                        cmp_holds(cmp_op, x, 0, bits) | cmp_holds(cmp_op, x, 1, bits)
                    } else {
                        cmp_holds(cmp_op, x, 0, bits) & cmp_holds(cmp_op, x, 1, bits)
                    };
                    assert_eq!(original, cmp_holds(want, x, 1, bits), "{ty:?} x={x}");
                }
            }
        }
    }
}

#[test]
fn zero_one_membership_matches_signed_boundaries_at_32() {
    // The unsigned threshold is exact for signed inputs too: every negative
    // value is unsigned-above 1, and the signed {-1, -2, ...} band is exactly
    // what the identity must keep out of the set.
    let bits = 32u32;
    let probes: [u64; 10] = [
        0,
        1,
        2,
        0xFFFF_FFFF, // -1
        0xFFFF_FFFE, // -2
        0x8000_0000, // INT_MIN
        0x7FFF_FFFF, // INT_MAX
        3,
        0xFFFF_FF00,
        0x4000_0000,
    ];
    for x in probes {
        let original = cmp_holds(IrCmpOp::Eq, x, 0, bits) | cmp_holds(IrCmpOp::Eq, x, 1, bits);
        assert_eq!(original, cmp_holds(IrCmpOp::Ule, x, 1, bits), "x={x:#x}");
        let original_ne = cmp_holds(IrCmpOp::Ne, x, 0, bits) & cmp_holds(IrCmpOp::Ne, x, 1, bits);
        assert_eq!(original_ne, cmp_holds(IrCmpOp::Ugt, x, 1, bits), "x={x:#x}");
    }
}

#[test]
fn zero_one_membership_refuses_non_member_shapes() {
    let ty = IrType::U32;
    // Constants other than {0, 1}.
    for (l, r) in [(0i64, 2i64), (1, 2), (0, 3)] {
        let (defs, inst) = membership_fixture(IrBinOp::Or, IrCmpOp::Eq, (0, l), (0, r), ty);
        assert!(
            fold_unit_interval_test(&inst, &defs).is_none(),
            "{{{l}, {r}}} is not the {{0, 1}} set"
        );
    }
    // Mixed comparison ops are a different function (`x == 0 | x != 1`).
    let mut defs = vec![None; 6];
    defs[1] = Some(cmp_of(0, IrCmpOp::Eq, 0, ty, 1));
    defs[2] = Some(cmp_of(0, IrCmpOp::Ne, 1, ty, 2));
    let mixed = Instruction::BinOp {
        dest: Value(3),
        op: IrBinOp::Or,
        lhs: v(1),
        rhs: v(2),
        ty: IrType::I8,
    };
    assert!(fold_unit_interval_test(&mixed, &defs).is_none());
    // Different compared values.
    let (defs, inst) = membership_fixture(IrBinOp::Or, IrCmpOp::Eq, (0, 0), (1, 1), ty);
    assert!(fold_unit_interval_test(&inst, &defs).is_none());
    // `x != 0 | x != 1` is the tautology, not the threshold; and
    // `x == 0 & x == 1` is the empty set.  Neither is this fold.
    let (defs, inst) = membership_fixture(IrBinOp::Or, IrCmpOp::Ne, (0, 0), (0, 1), ty);
    assert!(fold_unit_interval_test(&inst, &defs).is_none());
    let (defs, inst) = membership_fixture(IrBinOp::And, IrCmpOp::Eq, (0, 0), (0, 1), ty);
    assert!(fold_unit_interval_test(&inst, &defs).is_none());
    // A non-comparison operand is not a membership test.
    let mut defs = vec![None; 6];
    defs[1] = Some(cmp_of(0, IrCmpOp::Eq, 0, ty, 1));
    let not_a_cmp = Instruction::BinOp {
        dest: Value(3),
        op: IrBinOp::Or,
        lhs: v(1),
        rhs: v(0),
        ty: IrType::I8,
    };
    assert!(fold_unit_interval_test(&not_a_cmp, &defs).is_none());
}

// ---------------------------------------------------------------------------
// `(x >>u k) << k` -> `x & ~((1 << k) - 1)`  (the mirrored order)
// ---------------------------------------------------------------------------

fn lshr_shl_fixture(ty: IrType, amount: u64) -> (Vec<Option<Instruction>>, Instruction) {
    let mut defs = vec![None; 4];
    defs[1] = Some(Instruction::BinOp {
        dest: Value(1),
        op: IrBinOp::LShr,
        lhs: v(0),
        rhs: Operand::Const(IrConst::from_i64(amount as i64, ty)),
        ty,
    });
    let inst = Instruction::BinOp {
        dest: Value(2),
        op: IrBinOp::Shl,
        lhs: v(1),
        rhs: Operand::Const(IrConst::from_i64(amount as i64, ty)),
        ty,
    };
    (defs, inst)
}

fn lshr_shl_unequal_fixture(
    ty: IrType,
    right_amount: u64,
    left_amount: u64,
) -> (Vec<Option<Instruction>>, Instruction, Vec<u32>) {
    let mut defs = vec![None; 4];
    defs[1] = Some(Instruction::BinOp {
        dest: Value(1),
        op: IrBinOp::LShr,
        lhs: v(0),
        rhs: Operand::Const(IrConst::from_i64(right_amount as i64, ty)),
        ty,
    });
    let inst = Instruction::BinOp {
        dest: Value(2),
        op: IrBinOp::Shl,
        lhs: v(1),
        rhs: Operand::Const(IrConst::from_i64(left_amount as i64, ty)),
        ty,
    };
    // The direct inner shift has exactly the consumer under test as its user.
    let mut use_counts = vec![0; 4];
    use_counts[1] = 1;
    (defs, inst, use_counts)
}

/// Evaluate the pair exactly the way the two IR instructions would: the right
/// shift first (in the ring), then the left shift (in the ring).  Values are
/// carried in a u64 and masked after each step so the 64-bit ring is exact.
fn lshr_shl_value(x: u64, k: u32, bits: u32) -> u64 {
    let mask = ring_mask(bits);
    (x >> k) << k & mask
}

#[test]
fn lshr_shl_mask_matches_the_pair_exhaustively() {
    for (ty, bits) in [(IrType::U8, 8u32), (IrType::U16, 16)] {
        for amount in 1..bits {
            let (defs, inst) = lshr_shl_fixture(ty, amount as u64);
            let replacement =
                fold_lshr_shl_pair_into_mask(&inst, &defs).expect("mirrored pair folds");
            let Some(Operand::Const(mask)) = (match &replacement {
                Instruction::BinOp { rhs, .. } => Some(*rhs),
                _ => None,
            }) else {
                panic!("replacement must be an AND against a constant");
            };
            let mask = mask.to_i128().expect("integer constant") as u64;
            // Clearing the low `amount` bits is the mirror mask; assert the
            // constant itself, then the semantics against the two-step pair.
            assert_eq!(
                mask,
                ring_mask(bits) & !((1u64 << amount) - 1),
                "{ty:?} k={amount}: mask must clear exactly the low k bits"
            );
            for x in 0..(1u64 << bits) {
                assert_eq!(
                    lshr_shl_value(x, amount, bits),
                    x & mask,
                    "{ty:?} k={amount} x={x}"
                );
            }
        }
    }
}

#[test]
fn lshr_shl_mask_matches_boundaries_at_32_and_64() {
    for (ty, bits) in [
        (IrType::U32, 32u32),
        (IrType::I32, 32),
        (IrType::U64, 64),
        (IrType::I64, 64),
    ] {
        for amount in 1..bits {
            let (defs, inst) = lshr_shl_fixture(ty, amount as u64);
            let folded = fold_lshr_shl_pair_into_mask(&inst, &defs);
            // This is the clear-low direction: the mask is `-(1 << k)`, an
            // imm32 exactly when the run of leading ones is at most 31. Only
            // then is the replacement one instruction, so only then may it fold.
            let cheap = amount <= 31;
            assert_eq!(
                folded.is_some(),
                cheap,
                "{ty:?} k={amount}: fold iff the mask fits a leading run of <=32 ones"
            );
            let Some(Instruction::BinOp {
                rhs: Operand::Const(mask),
                ..
            }) = folded
            else {
                continue;
            };
            let mask = mask.to_i128().expect("integer constant") as u64;
            let reach = ring_mask(bits);
            let mut samples = vec![0u64, 1, reach, u64::MAX, 0x8000_0000_0000_0000];
            samples.extend([
                0x0123_4567_89ab_cdef,
                0xfedc_ba98_7654_3210,
                (1u64 << (bits - amount)) - 1,
                1u64 << (bits - amount),
            ]);
            let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
            for _ in 0..64 {
                x = x
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                samples.push(x);
            }
            for x in samples {
                let x = x & reach;
                assert_eq!(
                    lshr_shl_value(x, amount, bits),
                    x & mask,
                    "{ty:?} k={amount} x={x:#x}"
                );
            }
        }
    }
}

#[test]
fn lshr_shl_mask_refuses_non_identities() {
    // `AShr` as the inner shift is an arithmetic shift: refused.
    let mut defs = vec![None; 4];
    defs[1] = Some(Instruction::BinOp {
        dest: Value(1),
        op: IrBinOp::AShr,
        lhs: v(0),
        rhs: Operand::Const(IrConst::from_i64(4, IrType::I32)),
        ty: IrType::I32,
    });
    let ashr_shl = Instruction::BinOp {
        dest: Value(2),
        op: IrBinOp::Shl,
        lhs: v(1),
        rhs: Operand::Const(IrConst::from_i64(4, IrType::I32)),
        ty: IrType::I32,
    };
    assert!(fold_lshr_shl_pair_into_mask(&ashr_shl, &defs).is_none());

    // Mismatched counts rotate (or produce a different mask): refused.
    let (defs, _) = lshr_shl_fixture(IrType::U32, 4);
    let mismatched = Instruction::BinOp {
        dest: Value(2),
        op: IrBinOp::Shl,
        lhs: v(1),
        rhs: Operand::Const(IrConst::from_i64(5, IrType::U32)),
        ty: IrType::U32,
    };
    assert!(fold_lshr_shl_pair_into_mask(&mismatched, &defs).is_none());

    // k == 0 is the identity; k >= W is undefined.
    let (defs, inst) = lshr_shl_fixture(IrType::U32, 0);
    assert!(fold_lshr_shl_pair_into_mask(&inst, &defs).is_none());
    let (defs, inst) = lshr_shl_fixture(IrType::U32, 32);
    assert!(fold_lshr_shl_pair_into_mask(&inst, &defs).is_none());

    // A cast between the two shifts changes the value: only `Copy` chains
    // are peeled, so a truncating cast is refused.
    let mut defs = vec![None; 4];
    defs[1] = Some(Instruction::Cast {
        dest: Value(1),
        src: v(0),
        from_ty: IrType::U64,
        to_ty: IrType::U32,
    });
    let casted = Instruction::BinOp {
        dest: Value(2),
        op: IrBinOp::Shl,
        lhs: v(1),
        rhs: Operand::Const(IrConst::from_i64(8, IrType::U32)),
        ty: IrType::U32,
    };
    assert!(fold_lshr_shl_pair_into_mask(&casted, &defs).is_none());
}

#[test]
fn lshr_shl_mask_is_a_skip_of_the_unfoldable_shapes_only() {
    // `>> 1 << 1` on u64 clears bit 0: mask `-2` is an imm32, so it folds —
    // this is the shape where a naive "pair is cheaper" rule would be wrong in
    // the opposite direction from the keep-low `0x7fff…` case.
    let (defs, inst) = lshr_shl_fixture(IrType::U64, 1);
    let folded = fold_lshr_shl_pair_into_mask(&inst, &defs).expect("imm32 mask folds");
    let Some(Instruction::BinOp {
        rhs: Operand::Const(mask),
        ..
    }) = Some(folded)
    else {
        panic!("fold returns an AND");
    };
    assert_eq!(mask.to_i128(), Some(-2), "mask must be -(1 << 1)");
    // The keep-low mirror of that pair, `(x << 1) >>u 1`, is `0x7fff…`, which
    // is NOT an imm32: that one keeps its pair (see the existing refusal test).
    let (defs, inst) = shl_lshr_fixture(IrType::U64, 1, None);
    assert!(fold_shift_pair_into_mask(&inst, &defs).is_none());
    // `>> 32 << 32` on u64 needs the 64-bit constant `0xffffffff00000000`,
    // which is not a sign-extended imm32: that shape keeps its pair too.
    let (defs, inst) = lshr_shl_fixture(IrType::U64, 32);
    assert!(fold_lshr_shl_pair_into_mask(&inst, &defs).is_none());
    // `>> 31 << 31` clears the low 31 bits: `andq $-2147483648` is an imm32.
    let (defs, inst) = lshr_shl_fixture(IrType::U64, 31);
    assert!(fold_lshr_shl_pair_into_mask(&inst, &defs).is_some());
}

fn assert_lshr_shl_unequal_fold(ty: IrType, right_amount: u32, left_amount: u32, values: &[u64]) {
    let (defs, inst, use_counts) =
        lshr_shl_unequal_fixture(ty, right_amount as u64, left_amount as u64);
    let bits = (ty.size() * 8) as u32;
    let (doubled, masked) = fold_lshr_shl_unequal_counts(&inst, &defs, &use_counts, Value(3))
        .unwrap_or_else(|| panic!("{ty:?} >> {right_amount} << {left_amount} must fold"));

    let Instruction::BinOp {
        dest: doubled_dest,
        op: IrBinOp::Add,
        lhs: doubled_lhs,
        rhs: doubled_rhs,
        ty: doubled_ty,
    } = &doubled
    else {
        panic!("prelude must double the source");
    };
    assert_eq!(*doubled_dest, Value(3));
    assert_eq!(*doubled_lhs, v(0));
    assert_eq!(*doubled_rhs, v(0));
    assert_eq!(*doubled_ty, ty);

    let Instruction::BinOp {
        dest,
        op: IrBinOp::And,
        lhs: Operand::Value(masked_source),
        rhs: Operand::Const(mask),
        ty: masked_ty,
    } = &masked
    else {
        panic!("result must be an AND");
    };
    assert_eq!(*dest, Value(2));
    assert_eq!(*masked_source, Value(3));
    assert_eq!(*masked_ty, ty);
    let mask = const_in_ring(Operand::Const(*mask), bits as usize).expect("integer mask");
    assert_eq!(
        mask,
        ring_mask(bits) & !((1u64 << left_amount) - 1),
        "the output mask clears exactly the low left-shift count"
    );

    let ring = ring_mask(bits);
    for &x in values {
        let x = x & ring;
        let original = ((x >> right_amount).wrapping_shl(left_amount)) & ring;
        let replacement = x.wrapping_add(x) & ring & mask;
        assert_eq!(replacement, original, "{ty:?} x={x:#x}");
    }
}

#[test]
fn lshr_shl_unequal_counts_match_exhaustively_at_u8_and_u16() {
    for (ty, bits) in [(IrType::U8, 8u32), (IrType::U16, 16)] {
        let values: Vec<u64> = (0..(1u64 << bits)).collect();
        for left in 2..=11.min(bits - 1) {
            let right = left - 1;
            assert_lshr_shl_unequal_fold(ty, right, left, &values);
        }
    }
}

#[test]
fn lshr_shl_unequal_counts_match_u32_u64_boundaries_and_sweep() {
    for (ty, bits) in [(IrType::U32, 32u32), (IrType::U64, 64)] {
        let ring = ring_mask(bits);
        let mut values = vec![
            0,
            1,
            ring,
            ring - 1,
            1u64 << (bits - 1),
            (1u64 << (bits - 1)) - 1,
            0x0123_4567_89ab_cdef & ring,
            0xfedc_ba98_7654_3210 & ring,
        ];
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..64 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            values.push(x & ring);
        }
        for (right, left) in [(1, 2), (6, 7), (10, 11)] {
            assert_lshr_shl_unequal_fold(ty, right, left, &values);
        }
    }
}

#[test]
fn lshr_shl_unequal_counts_decline_nonmembers_and_unprofitable_shapes() {
    // The new matcher is only the adjacent `n == k+1` case. Equal counts
    // stay with the existing one-instruction fold; a larger gap or a smaller
    // outer count is not guessed at.
    let (defs, equal, use_counts) = lshr_shl_unequal_fixture(IrType::U32, 6, 6);
    assert!(fold_lshr_shl_unequal_counts(&equal, &defs, &use_counts, Value(3)).is_none());
    assert!(fold_lshr_shl_pair_into_mask(&equal, &defs).is_some());
    for (right, left) in [(7, 6), (5, 7)] {
        let (defs, inst, use_counts) = lshr_shl_unequal_fixture(IrType::U32, right, left);
        assert!(fold_lshr_shl_unequal_counts(&inst, &defs, &use_counts, Value(3)).is_none());
    }

    // Zero, out-of-range counts and a mask outside the common immediate range.
    for (ty, right, left) in [
        (IrType::U32, 0, 2),
        (IrType::U32, 1, 0),
        (IrType::U32, 1, 32),
        (IrType::U64, 10, 12),
    ] {
        let (defs, inst, use_counts) = lshr_shl_unequal_fixture(ty, right, left);
        assert!(fold_lshr_shl_unequal_counts(&inst, &defs, &use_counts, Value(3)).is_none());
    }

    // A second reader means the inner shift remains live; don't add another
    // shift-and sequence beside it.
    let (defs, inst, mut use_counts) = lshr_shl_unequal_fixture(IrType::U32, 6, 7);
    use_counts[1] = 2;
    assert!(fold_lshr_shl_unequal_counts(&inst, &defs, &use_counts, Value(3)).is_none());

    // Only the unsigned logical-shift shape is admitted. Arithmetic shifts,
    // signed carriers, width changes and a Copy around the producer all decline.
    let (mut defs, inst, use_counts) = lshr_shl_unequal_fixture(IrType::U32, 6, 7);
    if let Some(Instruction::BinOp { op, .. }) = defs[1].as_mut() {
        *op = IrBinOp::AShr;
    }
    assert!(fold_lshr_shl_unequal_counts(&inst, &defs, &use_counts, Value(3)).is_none());
    let (defs, inst, use_counts) = lshr_shl_unequal_fixture(IrType::I32, 6, 7);
    assert!(fold_lshr_shl_unequal_counts(&inst, &defs, &use_counts, Value(3)).is_none());

    let (mut defs, inst, use_counts) = lshr_shl_unequal_fixture(IrType::U32, 6, 7);
    defs[1] = Some(Instruction::BinOp {
        dest: Value(1),
        op: IrBinOp::LShr,
        lhs: v(0),
        rhs: Operand::Const(IrConst::from_i64(6, IrType::U16)),
        ty: IrType::U16,
    });
    assert!(fold_lshr_shl_unequal_counts(&inst, &defs, &use_counts, Value(3)).is_none());

    let (defs, mut inst, use_counts) = lshr_shl_unequal_fixture(IrType::U32, 6, 7);
    if let Instruction::BinOp { lhs, .. } = &mut inst {
        *lhs = v(3);
    }
    let mut defs = defs;
    defs[3] = Some(Instruction::Copy {
        dest: Value(3),
        src: v(1),
    });
    assert!(fold_lshr_shl_unequal_counts(&inst, &defs, &use_counts, Value(4)).is_none());
}

#[test]
fn lshr_shl_unequal_expansion_respects_target_gate() {
    let (mut defs, inst, mut use_counts) = lshr_shl_unequal_fixture(IrType::U32, 6, 7);
    let original_use_counts = use_counts.clone();
    let mut next_value_id = 4;
    let mut expansions = Vec::new();

    assert!(!queue_lshr_shl_unequal_pair(
        0,
        0,
        &inst,
        false,
        &mut defs,
        &mut use_counts,
        &mut next_value_id,
        &mut expansions,
    ));
    assert!(matches!(
        defs[1].as_ref(),
        Some(Instruction::BinOp {
            dest: Value(1),
            op: IrBinOp::LShr,
            ..
        })
    ));
    assert_eq!(use_counts, original_use_counts);
    assert_eq!(next_value_id, 4);
    assert!(expansions.is_empty());
}

// ---------------------------------------------------------------------------
// `(x & top_mask) == sign_bit`  ->  signed compare  (UTF-8 continuation test)
// ---------------------------------------------------------------------------

fn masked_eq_fixture(
    ty: IrType,
    mask: i64,
    constant: i64,
) -> (Vec<Option<Instruction>>, Instruction) {
    let mut defs = vec![None; 4];
    defs[1] = Some(Instruction::BinOp {
        dest: Value(1),
        op: IrBinOp::And,
        lhs: v(0),
        rhs: Operand::Const(IrConst::from_i64(mask, ty)),
        ty,
    });
    let inst = Instruction::Cmp {
        dest: Value(2),
        op: IrCmpOp::Eq,
        lhs: v(1),
        rhs: Operand::Const(IrConst::from_i64(constant, ty)),
        ty,
    };
    (defs, inst)
}

/// Signed interpretation of `x` in the `bits`-wide ring.
fn signed_value(x: u64, bits: u32) -> i128 {
    let narrow = x & ring_mask(bits);
    if bits < 64 && (narrow >> (bits - 1)) & 1 == 1 {
        narrow as i128 - (1i128 << bits)
    } else {
        narrow as i128
    }
}

#[test]
fn masked_eq_sign_bit_matches_the_pair_exhaustively() {
    // Every value of the 8- and 16-bit rings, every leading-run mask that
    // covers its field's sign bit and leaves at least one field bit below the
    // run.  The field is the MASK's own width, which is also what makes the
    // `(w & 192) == 128` shape on a `uint32_t` reachable: its field is 8 bits
    // even though the IR type is 32.
    for (ty, bits) in [
        (IrType::U8, 8u32),
        (IrType::I8, 8),
        (IrType::U16, 16),
        (IrType::I16, 16),
    ] {
        let reach = 1u64 << bits;
        // Only the field widths that have a signed IR type; the pass refuses
        // the rest rather than rounding them to a nearby width.
        for field in [8u32, 16].into_iter().filter(|f| *f <= bits) {
            let sign_bit = 1i64 << (field - 1);
            for n in 1..field {
                let mask = ((1u64 << n) - 1) << (field - n);
                let (defs, inst) = masked_eq_fixture(ty, mask as i64, sign_bit);
                let mut next_id = 100u32;
                let narrowing = fold_masked_eq_sign_bit(&inst, &defs, &mut next_id)
                    .unwrap_or_else(|| panic!("{ty:?} f={field} n={n}: must fold"));
                let (cast, cmp) = narrowing.into_instructions();
                let Instruction::Cast { from_ty, to_ty, .. } = cast else {
                    panic!("{ty:?}: first instruction must be the narrowing cast");
                };
                assert_eq!(
                    from_ty, ty,
                    "{ty:?}: the cast starts from the compared type"
                );
                let Instruction::Cmp {
                    op: IrCmpOp::Slt,
                    rhs: Operand::Const(boundary),
                    ty: cmp_ty,
                    ..
                } = cmp
                else {
                    panic!("{ty:?} f={field} n={n}: replacement must be a signed compare");
                };
                assert_eq!(to_ty, cmp_ty, "the compare must compare the cast's type");
                let boundary = boundary.to_i128().expect("integer constant");
                for x in 0..reach {
                    let original = (x & mask) == (sign_bit as u64);
                    // The rewritten comparison reads the truncated field.
                    let rewritten = signed_value(x, field) < boundary;
                    assert_eq!(original, rewritten, "{ty:?} f={field} n={n} x={x}");
                }
            }
        }
    }
}

#[test]
fn masked_eq_sign_bit_narrows_utf8_at_32() {
    // The exact shape LLVM #249178 reports: `(w & 192) == 128` on a u32 is
    // `(int8_t)w < -64`, one signed compare against an i8 boundary -- the AND
    // disappears and the test narrows to a byte.
    let (defs, inst) = masked_eq_fixture(IrType::U32, 192, 128);
    let mut next_id = 100u32;
    let narrowing = fold_masked_eq_sign_bit(&inst, &defs, &mut next_id).expect("narrows");
    let (cast, cmp) = narrowing.into_instructions();
    let Instruction::Cast { to_ty, .. } = cast else {
        panic!("must emit a cast");
    };
    assert_eq!(to_ty, IrType::I8, "the narrowing must be to a byte");
    let Instruction::Cmp {
        op: IrCmpOp::Slt,
        rhs: Operand::Const(boundary),
        ty: IrType::I8,
        ..
    } = cmp
    else {
        panic!("must be a signed 8-bit compare");
    };
    assert_eq!(boundary.to_i128(), Some(-64));
    // 32-bit ring, field 8: sweep the boundaries and a spread of values.
    let masked = |x: u32| (x & 192) == 128;
    let narrowed = |x: u32| (x as i8) < -64;
    let mut samples = vec![0u32, 1, 63, 64, 127, 128, 129, 191, 192, 255, u32::MAX];
    samples.extend([0x8000_0000, 0x7fff_ffff, 0xffff_ffc0, 0xffff_ffbf]);
    let mut x: u32 = 0x9e37_79b9;
    for _ in 0..4096 {
        x = x.wrapping_mul(1664525).wrapping_add(1013904223);
        samples.push(x);
    }
    for x in samples {
        assert_eq!(masked(x), narrowed(x), "x={x:#x}");
    }
}

#[test]
fn masked_eq_sign_bit_refuses_every_non_member() {
    // A constant that is not the field's sign bit.
    let (defs, inst) = masked_eq_fixture(IrType::U32, 192, 64);
    let mut next_id = 100u32;
    assert!(fold_masked_eq_sign_bit(&inst, &defs, &mut next_id).is_none());
    // The run does not reach the field's top bit (`0b0101_0000`).
    let (defs, inst) = masked_eq_fixture(IrType::U32, 0x50, 64);
    let mut next_id = 100u32;
    assert!(fold_masked_eq_sign_bit(&inst, &defs, &mut next_id).is_none());
    // A mask with a hole (`0b1010_0000`) is not a leading run.
    let (defs, inst) = masked_eq_fixture(IrType::U32, 0b1010_0000, 128);
    let mut next_id = 100u32;
    assert!(fold_masked_eq_sign_bit(&inst, &defs, &mut next_id).is_none());
    // `n == f` is refused: the boundary is the field's minimum and the
    // comparison would have to be `<=`, which is a different predicate.
    let (defs, inst) = masked_eq_fixture(IrType::U32, 0xff, 128);
    let mut next_id = 100u32;
    assert!(fold_masked_eq_sign_bit(&inst, &defs, &mut next_id).is_none());
    // A mask in a field width the signed types cannot express (e.g. 12 bits)
    // is refused rather than rounded to the nearest width.  `f` is the mask's
    // own width, so a 12-bit run is a 12-bit field and has no `int12_t`.
    let (defs, inst) = masked_eq_fixture(IrType::U32, 0xf00, 0x800);
    let mut next_id = 100u32;
    assert!(fold_masked_eq_sign_bit(&inst, &defs, &mut next_id).is_none());
    // `Ne` is a different comparison; this rule folds `Eq` only.
    let (mut defs, inst) = masked_eq_fixture(IrType::U32, 192, 128);
    let mut ne = inst.clone();
    if let Instruction::Cmp { op, .. } = &mut ne {
        *op = IrCmpOp::Ne;
    }
    let mut next_id = 100u32;
    assert!(fold_masked_eq_sign_bit(&ne, &defs, &mut next_id).is_none());
    // A refused fold must not consume a value id.
    assert_eq!(
        next_id, 100,
        "a refused fold must not advance next_value_id"
    );
    let _ = &mut defs;
}
