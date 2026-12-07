//! Tests for [`super::predicate::fold_predicate_select`].
//!
//! The fold answers `select(c, 1, 0)` with `c != 0` and `select(c, 0, 1)`
//! with `c == 0`.  Every semantic check evaluates the ORIGINAL instruction
//! stream and the REPLACEMENT over the whole input domain of the narrow
//! widths (and over an edge set for 32/64 bits), because the one thing that
//! must never drift is which arm a given condition selects: the arms are the
//! only place the boolean value is spelled out.
//!
//! The negative tests pin the refusals.  Each of them exists for a different
//! reason -- unequal/equal arms are not comparisons at all, a narrower
//! condition would need a widening value, a float result has no `setcc`, and
//! an inverted comparison may only be created when the original comparison
//! has no other reader -- so a later relaxation of one must not silently
//! widen another.

use super::*;

fn v(n: u32) -> Operand {
    Operand::Value(Value(n))
}

/// `Instruction` has no `PartialEq`; the debug form names every field, which
/// is exactly what a shape assertion has to pin.
fn shape(found: Option<Instruction>) -> Option<String> {
    found.map(|inst| format!("{inst:?}"))
}

fn expect_shape(found: Option<Instruction>, want: Instruction) -> bool {
    shape(found).as_deref() == Some(format!("{want:?}").as_str())
}

fn cmp(d: u32, op: IrCmpOp, a: Operand, b: Operand, ty: IrType) -> Instruction {
    Instruction::Cmp {
        dest: Value(d),
        op,
        lhs: a,
        rhs: b,
        ty,
    }
}

fn sel(d: u32, c: Operand, a: Operand, b: Operand, ty: IrType) -> Instruction {
    Instruction::Select {
        dest: Value(d),
        cond: c,
        true_val: a,
        false_val: b,
        ty,
    }
}

fn signed(x: u64, w: usize) -> i64 {
    if w == 64 {
        x as i64
    } else {
        let shift = 64 - w;
        ((x << shift) as i64) >> shift
    }
}

fn compare_bits(op: IrCmpOp, a: u64, b: u64, w: usize) -> bool {
    match op {
        IrCmpOp::Eq => a == b,
        IrCmpOp::Ne => a != b,
        IrCmpOp::Ult => a < b,
        IrCmpOp::Ule => a <= b,
        IrCmpOp::Ugt => a > b,
        IrCmpOp::Uge => a >= b,
        IrCmpOp::Slt => signed(a, w) < signed(b, w),
        IrCmpOp::Sle => signed(a, w) <= signed(b, w),
        IrCmpOp::Sgt => signed(a, w) > signed(b, w),
        IrCmpOp::Sge => signed(a, w) >= signed(b, w),
    }
}

/// Evaluate a straight-line stream.  `Value(n)` for `n < inputs.len()` is the
/// `n`-th input; `Select` tests its condition for zero-ness the way the IR
/// contract does (a condition is a truthiness, not a `0`/`1` carrier).
fn evaluate(code: &[Instruction], inputs: &[u64], result: Value) -> u64 {
    let max_dest = code
        .iter()
        .filter_map(Instruction::dest)
        .map(|value| value.0 as usize)
        .max()
        .unwrap_or(0);
    let last_input = inputs.len().saturating_sub(1);
    let table_len = max_dest.max(result.0 as usize).max(last_input) + 1;
    let mut values = vec![0u64; table_len];
    values[..inputs.len()].copy_from_slice(inputs);
    let get = |op: Operand, w: usize, values: &[u64]| match op {
        Operand::Value(value) => {
            let mask = if w == 64 { u64::MAX } else { (1u64 << w) - 1 };
            values[value.0 as usize] & mask
        }
        Operand::Const(_) => const_in_ring(op, w).expect("constant in ring"),
    };
    for inst in code {
        let (dest, value) = match inst {
            Instruction::ParamRef {
                dest,
                param_idx,
                ty,
            } => {
                let mask = if ty.size() * 8 == 64 {
                    u64::MAX
                } else {
                    (1u64 << (ty.size() * 8)) - 1
                };
                (*dest, inputs[*param_idx] & mask)
            }
            Instruction::Copy { dest, src } => (*dest, get(*src, 64, &values)),
            Instruction::Cmp {
                dest,
                op,
                lhs,
                rhs,
                ty,
            } => {
                let w = ty.size() * 8;
                (
                    *dest,
                    u64::from(compare_bits(
                        *op,
                        get(*lhs, w, &values),
                        get(*rhs, w, &values),
                        w,
                    )),
                )
            }
            Instruction::BinOp {
                dest,
                op,
                lhs,
                rhs,
                ty,
            } => {
                let w = ty.size() * 8;
                let mask = if w == 64 { u64::MAX } else { (1u64 << w) - 1 };
                let a = get(*lhs, w, &values);
                let b = get(*rhs, w, &values);
                let value = match op {
                    IrBinOp::Or => a | b,
                    IrBinOp::And => a & b,
                    // Wrapping subtraction at the operand width: the range fold
                    // emits `x - c` for an unsigned carrier, whose underflow is
                    // the wrap that makes the unsigned range test correct.
                    IrBinOp::Sub => a.wrapping_sub(b),
                    _ => panic!("unsupported evaluator operation: {op:?}"),
                };
                (*dest, value & mask)
            }
            Instruction::Select {
                dest,
                cond,
                true_val,
                false_val,
                ty,
            } => {
                let w = ty.size() * 8;
                let chosen = if get(*cond, w, &values) != 0 {
                    *true_val
                } else {
                    *false_val
                };
                (*dest, get(chosen, w, &values))
            }
            Instruction::Cast {
                dest,
                src,
                from_ty,
                to_ty,
            } => {
                // The merge cast re-tags a `0`/`1` carrier from `from_ty` to
                // `to_ty`; a `0`/`1` value is bit-identical at every integer
                // width, so the evaluator reads it at the source width and
                // masks to the destination width (identity for `0`/`1`).
                let w = from_ty.size() * 8;
                let tw = to_ty.size() * 8;
                let mask = if tw == 64 { u64::MAX } else { (1u64 << tw) - 1 };
                (*dest, get(*src, w, &values) & mask)
            }
            _ => panic!("unsupported evaluator instruction: {inst:?}"),
        };
        values[dest.0 as usize] = value;
    }
    values[result.0 as usize]
}

/// Run the fold against a definition table derived from `code`.
fn fold_last(code: &[Instruction], uses: &[(u32, u32)]) -> Option<Instruction> {
    let mut defs = vec![None; 32];
    let mut counted = vec![0u32; 32];
    for inst in code {
        if let Some(dest) = inst.dest() {
            defs[dest.0 as usize] = Some(inst.clone());
        }
        crate::backend::liveness::for_each_operand_in_instruction(inst, |op| {
            if let Operand::Value(value) = op {
                counted[value.0 as usize] += 1;
            }
        });
    }
    // Callers override the reader count of the comparison they want to guard.
    for (value, count) in uses {
        counted[*value as usize] = *count;
    }
    super::predicate::fold_predicate_select(code.last().unwrap(), &defs, &counted)
}

fn types() -> [IrType; 8] {
    [
        IrType::U8,
        IrType::I8,
        IrType::U16,
        IrType::I16,
        IrType::U32,
        IrType::I32,
        IrType::U64,
        IrType::I64,
    ]
}

/// Values worth testing for a width: the whole ring at 8 bits (where every
/// condition/operand pair is enumerable) and an edge set everywhere else.
fn inputs(w: usize) -> Vec<u64> {
    if w <= 8 {
        return (0..(1u64 << w)).collect();
    }
    let mut set = vec![
        0,
        1,
        2,
        0x7f,
        0x80,
        0xff,
        0x100,
        0x7fff,
        0x8000,
        0xffff,
        0x10000,
        0x7fff_ffff,
        0x8000_0000,
        0xffff_ffff,
    ];
    if w == 64 {
        set.extend([
            0x1_0000_0000,
            0x7fff_ffff_ffff_ffff,
            0x8000_0000_0000_0000,
            0xffff_ffff_ffff_ffff,
        ]);
    }
    set.into_iter()
        .map(|x| if w == 64 { x } else { x & ((1u64 << w) - 1) })
        .collect()
}

/// Shapes of a condition worth folding, as (code prefix, condition operand).
fn condition_shapes(ty: IrType) -> Vec<(Vec<Instruction>, Operand)> {
    let zero = Operand::Const(IrConst::from_i64(0, ty));
    let params = vec![
        Instruction::ParamRef {
            dest: Value(0),
            param_idx: 0,
            ty,
        },
        Instruction::ParamRef {
            dest: Value(1),
            param_idx: 1,
            ty,
        },
    ];
    let mut shapes = vec![(params.clone(), v(1))];
    let mut compared = params.clone();
    compared.push(cmp(2, IrCmpOp::Slt, v(1), zero, ty));
    shapes.push((compared, v(2)));
    let mut copied = params;
    copied.push(cmp(2, IrCmpOp::Ne, v(1), v(0), ty));
    copied.push(Instruction::Copy {
        dest: Value(3),
        src: v(2),
    });
    shapes.push((copied, v(3)));
    shapes
}

#[test]
fn materialization_agrees_with_the_select_it_replaces() {
    for ty in types() {
        let w = ty.size() * 8;
        let cases = inputs(w);
        for positive in [true, false] {
            let (yes, no) = if positive { (1, 0) } else { (0, 1) };
            for (prefix, cond) in condition_shapes(ty) {
                let mut code = prefix.clone();
                code.push(sel(
                    9,
                    cond,
                    Operand::Const(IrConst::from_i64(yes, ty)),
                    Operand::Const(IrConst::from_i64(no, ty)),
                    ty,
                ));
                let replacement = fold_last(&code, &[]).unwrap_or_else(|| {
                    panic!("no fold for {ty:?} positive={positive} cond={cond:?}")
                });
                let mut folded_code = prefix.clone();
                folded_code.push(replacement.clone());
                for &x in &cases {
                    for &y in &cases {
                        let original = evaluate(&code, &[x, y], Value(9));
                        let folded = evaluate(&folded_code, &[x, y], Value(9));
                        assert_eq!(
                            original, folded,
                            "{ty:?} positive={positive} cond={cond:?} x={x:#x} y={y:#x}"
                        );
                    }
                }
            }
        }
    }
}

/// Run the merge fold against a definition table derived from `code`, with
/// explicit reader counts for the two comparisons.
fn fold_merge(
    code: &[Instruction],
    uses: &[(u32, u32)],
    fresh: u32,
) -> Option<(Vec<Instruction>, Instruction)> {
    let mut defs = vec![None; 32];
    let mut counted = vec![0u32; 32];
    for inst in code {
        if let Some(dest) = inst.dest() {
            defs[dest.0 as usize] = Some(inst.clone());
        }
        crate::backend::liveness::for_each_operand_in_instruction(inst, |op| {
            if let Operand::Value(value) = op {
                counted[value.0 as usize] += 1;
            }
        });
    }
    for (value, count) in uses {
        counted[*value as usize] = *count;
    }
    super::predicate::fold_predicate_merge(
        code.last().unwrap(),
        &defs,
        &counted,
        Value(fresh),
        Value(fresh + 1),
    )
}

/// The two-comparison merge fixture: `(a op 0) <binop> (b op 0)`.
fn merge_fixture(ty: IrType, cmp_op: IrCmpOp, binop: IrBinOp) -> Vec<Instruction> {
    let zero = Operand::Const(IrConst::from_i64(0, ty));
    vec![
        Instruction::ParamRef {
            dest: Value(0),
            param_idx: 0,
            ty,
        },
        Instruction::ParamRef {
            dest: Value(1),
            param_idx: 1,
            ty,
        },
        cmp(2, cmp_op, v(0), zero, ty),
        cmp(3, cmp_op, v(1), zero, ty),
        Instruction::BinOp {
            dest: Value(4),
            op: binop,
            lhs: v(2),
            rhs: v(3),
            ty,
        },
    ]
}

#[test]
fn disjunction_merge_agrees_with_the_selector_it_replaces() {
    for ty in types() {
        let w = ty.size() * 8;
        for (cmp_op, binop) in [(IrCmpOp::Ne, IrBinOp::Or), (IrCmpOp::Eq, IrBinOp::And)] {
            let code = merge_fixture(ty, cmp_op, binop);
            let (prelude, result) = fold_merge(&code, &[(2, 1), (3, 1)], 20)
                .unwrap_or_else(|| panic!("no merge for {ty:?} {cmp_op:?} {binop:?}"));
            let mut folded = code[..2].to_vec();
            folded.extend(prelude);
            folded.push(result);
            for &x in &inputs(w) {
                for &y in &inputs(w) {
                    let original = evaluate(&code, &[x, y], Value(4));
                    let merged = evaluate(&folded, &[x, y], Value(4));
                    assert_eq!(
                        original, merged,
                        "{ty:?} {cmp_op:?} {binop:?} x={x:#x} y={y:#x}"
                    );
                }
            }
        }
    }
}

/// `(a != 0) | (b != 0)` where `a`,`b` are `u32` but the boolean carrier is the
/// function's `int` return (`I32`).  The two zero tests live at `U32` while the
/// disjunction is typed at `I32`; the merge must still fire, type the merged
/// `a | b` and its comparison at the operand type (`U32`), and re-tag the
/// `0`/`1` result to the `I32` carrier with a value-preserving cast.  This is
/// the real-world shape of an `unsigned`-argument, `int`-returning predicate
/// (e.g. `return (a != 0) | (b != 0);` with `unsigned` parameters).
#[test]
fn mixed_signedness_carrier_merge_casts_the_result() {
    let op_ty = IrType::U32;
    let carrier = IrType::I32;
    let zero_u = Operand::Const(IrConst::from_i64(0, op_ty));
    let code = vec![
        Instruction::ParamRef {
            dest: Value(0),
            param_idx: 0,
            ty: op_ty,
        },
        Instruction::ParamRef {
            dest: Value(1),
            param_idx: 1,
            ty: op_ty,
        },
        cmp(2, IrCmpOp::Ne, v(0), zero_u, op_ty),
        cmp(3, IrCmpOp::Ne, v(1), zero_u, op_ty),
        Instruction::BinOp {
            dest: Value(4),
            op: IrBinOp::Or,
            lhs: v(2),
            rhs: v(3),
            ty: carrier,
        },
    ];
    let (prelude, result) =
        fold_merge(&code, &[(2, 1), (3, 1)], 20).expect("merge must fire across signedness");
    // The merged Or and the comparison are at the operand type; the result is a
    // Cast from the operand type to the carrier.
    assert!(
        matches!(&prelude[0], Instruction::BinOp { ty, .. } if *ty == op_ty),
        "merged Or must be at the operand type"
    );
    assert!(
        matches!(&prelude[1], Instruction::Cmp { ty, .. } if *ty == op_ty),
        "merged comparison must be at the operand type"
    );
    assert!(
        matches!(&result, Instruction::Cast { from_ty, to_ty, .. }
            if *from_ty == op_ty && *to_ty == carrier),
        "result must cast the operand-type comparison to the carrier"
    );
    let mut folded = code[..2].to_vec();
    folded.extend(prelude);
    folded.push(result);
    let w = op_ty.size() * 8;
    for &x in &inputs(w) {
        for &y in &inputs(w) {
            let original = evaluate(&code, &[x, y], Value(4));
            let merged = evaluate(&folded, &[x, y], Value(4));
            assert_eq!(
                original, merged,
                "u32 operand / i32 carrier x={x:#x} y={y:#x}"
            );
        }
    }
}

#[test]
fn the_two_mixed_and_conjunctive_forms_are_refused() {
    // `(a != 0) & (b != 0)` is NOT `(a & b) != 0` (a = 1, b = 2 is the
    // counter-example), and `(a == 0) | (b == 0)` is not a zero test of any
    // conjunction either.  Both must be refused, not approximated.
    for (cmp_op, binop) in [
        (IrCmpOp::Ne, IrBinOp::And),
        (IrCmpOp::Eq, IrBinOp::Or),
        (IrCmpOp::Ne, IrBinOp::Xor),
        (IrCmpOp::Eq, IrBinOp::Xor),
    ] {
        let code = merge_fixture(IrType::I32, cmp_op, binop);
        assert!(
            fold_merge(&code, &[(2, 1), (3, 1)], 20).is_none(),
            "{cmp_op:?} {binop:?}"
        );
    }
}

#[test]
fn shared_or_nonzero_comparisons_are_refused() {
    let code = merge_fixture(IrType::I32, IrCmpOp::Ne, IrBinOp::Or);
    for uses in [(2, 1), (1, 2), (2, 2)] {
        assert!(
            fold_merge(&code, &[(2, uses.0), (3, uses.1)], 20).is_none(),
            "uses {uses:?}"
        );
    }
}

#[test]
fn non_zero_comparisons_are_refused() {
    // `(a != 4) | (b != 0)` carries no zero test for the left half.
    let ty = IrType::I32;
    let code = vec![
        Instruction::ParamRef {
            dest: Value(0),
            param_idx: 0,
            ty,
        },
        Instruction::ParamRef {
            dest: Value(1),
            param_idx: 1,
            ty,
        },
        cmp(
            2,
            IrCmpOp::Ne,
            v(0),
            Operand::Const(IrConst::from_i64(4, ty)),
            ty,
        ),
        cmp(
            3,
            IrCmpOp::Ne,
            v(1),
            Operand::Const(IrConst::from_i64(0, ty)),
            ty,
        ),
        Instruction::BinOp {
            dest: Value(4),
            op: IrBinOp::Or,
            lhs: v(2),
            rhs: v(3),
            ty,
        },
    ];
    assert!(fold_merge(&code, &[(2, 1), (3, 1)], 20).is_none());
}

#[test]
fn selector_width_must_match_the_disjunction() {
    // 8-bit comparisons feeding a 32-bit OR: the merge would change the
    // width of the disjunction and the meaning of "zero" with it.
    let code = vec![
        Instruction::ParamRef {
            dest: Value(0),
            param_idx: 0,
            ty: IrType::I8,
        },
        Instruction::ParamRef {
            dest: Value(1),
            param_idx: 1,
            ty: IrType::I8,
        },
        cmp(
            2,
            IrCmpOp::Ne,
            v(0),
            Operand::Const(IrConst::from_i64(0, IrType::I8)),
            IrType::I8,
        ),
        cmp(
            3,
            IrCmpOp::Ne,
            v(1),
            Operand::Const(IrConst::from_i64(0, IrType::I8)),
            IrType::I8,
        ),
        Instruction::BinOp {
            dest: Value(4),
            op: IrBinOp::Or,
            lhs: v(2),
            rhs: v(3),
            ty: IrType::U32,
        },
    ];
    assert!(fold_merge(&code, &[(2, 1), (3, 1)], 20).is_none());
}

#[test]
fn positive_select_copies_the_comparison() {
    let ty = IrType::I32;
    let zero = Operand::Const(IrConst::from_i64(0, ty));
    let code = vec![
        cmp(2, IrCmpOp::Sgt, v(0), v(1), ty),
        sel(
            3,
            v(2),
            Operand::Const(IrConst::from_i64(1, ty)),
            Operand::Const(IrConst::from_i64(0, ty)),
            ty,
        ),
    ];
    let _ = zero;
    assert!(expect_shape(
        fold_last(&code, &[]),
        Instruction::Copy {
            dest: Value(3),
            src: v(2)
        }
    ));
}

#[test]
fn single_use_negative_select_inverts_the_comparison() {
    let ty = IrType::I32;
    let code = vec![
        cmp(2, IrCmpOp::Slt, v(0), v(1), ty),
        sel(
            3,
            v(2),
            Operand::Const(IrConst::from_i64(0, ty)),
            Operand::Const(IrConst::from_i64(1, ty)),
            ty,
        ),
    ];
    assert!(expect_shape(
        fold_last(&code, &[(2, 1)]),
        Instruction::Cmp {
            dest: Value(3),
            op: IrCmpOp::Sge,
            lhs: v(0),
            rhs: v(1),
            ty,
        }
    ));
}

#[test]
fn shared_negative_select_keeps_the_select() {
    let ty = IrType::I32;
    let code = vec![
        cmp(2, IrCmpOp::Slt, v(0), v(1), ty),
        sel(
            3,
            v(2),
            Operand::Const(IrConst::from_i64(0, ty)),
            Operand::Const(IrConst::from_i64(1, ty)),
            ty,
        ),
    ];
    // Two readers: the comparison stays live for the other one, so inverting
    // it here would emit a second compare.  The condition is already a
    // boolean, so a zero test on top of it would pay for a `setcc` it does
    // not need either -- the select's `cmov` form is kept.
    assert!(fold_last(&code, &[(2, 2)]).is_none());
}

#[test]
fn foreign_constant_carriers_are_read_in_the_select_ring() {
    // `c ? 1u : 0u` lowers with I64 arm constants on a U32 select; the fold
    // must read them in the select's ring, not refuse the mismatch.
    let ty = IrType::U32;
    let code = vec![
        Instruction::ParamRef {
            dest: Value(1),
            param_idx: 0,
            ty: IrType::I32,
        },
        sel(
            3,
            v(1),
            Operand::Const(IrConst::I64(1)),
            Operand::Const(IrConst::I64(0)),
            ty,
        ),
    ];
    // The zero test is typed by the value it tests (the I32 parameter).
    assert!(expect_shape(
        fold_last(&code, &[]),
        Instruction::Cmp {
            dest: Value(3),
            op: IrCmpOp::Ne,
            lhs: v(1),
            rhs: Operand::Const(IrConst::from_i64(0, IrType::I32)),
            ty: IrType::I32,
        }
    ));
}

#[test]
fn cast_carried_boolean_is_restated_not_retested() {
    // `(int)t` for a `_Bool`-shaped `t`: the condition is already `0`/`1`, so
    // the positive polarity only restates its carrier and the negative one
    // keeps the select (inverting would materialize a second boolean).
    let narrow = IrType::I8;
    let ty = IrType::I32;
    let mut prefix = vec![
        Instruction::ParamRef {
            dest: Value(0),
            param_idx: 0,
            ty,
        },
        cmp(
            1,
            IrCmpOp::Slt,
            v(0),
            Operand::Const(IrConst::from_i64(0, ty)),
            ty,
        ),
        Instruction::Cast {
            dest: Value(2),
            src: v(1),
            from_ty: narrow,
            to_ty: IrType::U8,
        },
        Instruction::Copy {
            dest: Value(3),
            src: v(2),
        },
    ];
    let mut positive = prefix.clone();
    positive.push(sel(
        4,
        v(3),
        Operand::Const(IrConst::from_i64(1, ty)),
        Operand::Const(IrConst::from_i64(0, ty)),
        ty,
    ));
    assert!(expect_shape(
        fold_last(&positive, &[]),
        Instruction::Cast {
            dest: Value(4),
            src: v(3),
            from_ty: IrType::U8,
            to_ty: ty,
        }
    ));
    prefix.push(sel(
        4,
        v(3),
        Operand::Const(IrConst::from_i64(0, ty)),
        Operand::Const(IrConst::from_i64(1, ty)),
        ty,
    ));
    assert!(fold_last(&prefix, &[]).is_none());
}

#[test]
fn same_width_signedness_alone_does_not_block_the_inversion() {
    // `a <=u b ? 0 : 1` returns an `int` from a `u32` comparison: the `0`/`1`
    // value is bit-identical at the same width, so the inverted comparison is
    // still the exact answer.
    let code = vec![
        cmp(2, IrCmpOp::Ule, v(0), v(1), IrType::U32),
        sel(
            3,
            v(2),
            Operand::Const(IrConst::from_i64(0, IrType::I32)),
            Operand::Const(IrConst::from_i64(1, IrType::I32)),
            IrType::I32,
        ),
    ];
    // The comparison keeps its OPERANDS' type: backends extend the operands
    // by it.
    assert!(expect_shape(
        fold_last(&code, &[(2, 1)]),
        Instruction::Cmp {
            dest: Value(3),
            op: IrCmpOp::Ugt,
            lhs: v(0),
            rhs: v(1),
            ty: IrType::U32,
        }
    ));
}

#[test]
fn inverted_signed_comparison_keeps_its_signed_operand_type() {
    // `x < 0 ? 0u : 1u`: restating the comparison at the select's U32 made
    // RISC-V zero-extend x before a signed compare, so every negative x
    // answered 1.
    let code = vec![
        cmp(
            2,
            IrCmpOp::Slt,
            v(0),
            Operand::Const(IrConst::from_i64(0, IrType::I32)),
            IrType::I32,
        ),
        sel(
            3,
            v(2),
            Operand::Const(IrConst::from_i64(0, IrType::U32)),
            Operand::Const(IrConst::from_i64(1, IrType::U32)),
            IrType::U32,
        ),
    ];
    assert!(expect_shape(
        fold_last(&code, &[(2, 1)]),
        Instruction::Cmp {
            dest: Value(3),
            op: IrCmpOp::Sge,
            lhs: v(0),
            rhs: Operand::Const(IrConst::from_i64(0, IrType::I32)),
            ty: IrType::I32,
        }
    ));
}

#[test]
fn equal_arms_are_not_a_comparison() {
    for arms in [(1, 1), (0, 0)] {
        let ty = IrType::I32;
        let code = vec![sel(
            3,
            v(1),
            Operand::Const(IrConst::from_i64(arms.0, ty)),
            Operand::Const(IrConst::from_i64(arms.1, ty)),
            ty,
        )];
        assert!(fold_last(&code, &[]).is_none(), "arms {arms:?}");
    }
}

#[test]
fn non_boolean_arms_are_refused() {
    let ty = IrType::I32;
    for arms in [(5, 3), (1, 2), (2, 1), (-1, 0), (1, -1)] {
        let code = vec![sel(
            3,
            v(1),
            Operand::Const(IrConst::from_i64(arms.0, ty)),
            Operand::Const(IrConst::from_i64(arms.1, ty)),
            ty,
        )];
        assert!(fold_last(&code, &[]).is_none(), "arms {arms:?}");
    }
}

#[test]
fn narrow_condition_is_refused() {
    // A condition narrower than the result would have to be widened first;
    // the fold has no value to widen into.
    let code = vec![
        Instruction::ParamRef {
            dest: Value(1),
            param_idx: 0,
            ty: IrType::I8,
        },
        sel(
            3,
            v(1),
            Operand::Const(IrConst::from_i64(1, IrType::I32)),
            Operand::Const(IrConst::from_i64(0, IrType::I32)),
            IrType::I32,
        ),
    ];
    assert!(fold_last(&code, &[]).is_none());
}

#[test]
fn float_result_is_refused() {
    for ty in [IrType::F32, IrType::F64] {
        let code = vec![sel(
            3,
            v(1),
            Operand::Const(IrConst::I64(1)),
            Operand::Const(IrConst::I64(0)),
            ty,
        )];
        assert!(fold_last(&code, &[]).is_none(), "{ty:?}");
    }
}

#[test]
fn constant_condition_is_refused() {
    let ty = IrType::I32;
    let code = vec![sel(
        3,
        Operand::Const(IrConst::from_i64(7, ty)),
        Operand::Const(IrConst::from_i64(1, ty)),
        Operand::Const(IrConst::from_i64(0, ty)),
        ty,
    )];
    // A constant condition is a constant fold, not a comparison.
    assert!(fold_last(&code, &[]).is_none());
}

#[test]
fn unknown_producers_fail_closed() {
    // The condition is produced by something whose carrier type the fold
    // cannot see; it must refuse rather than guess a width.
    let ty = IrType::I32;
    let code = vec![
        Instruction::GlobalAddr {
            dest: Value(1),
            name: "g".into(),
        },
        sel(
            3,
            v(1),
            Operand::Const(IrConst::from_i64(1, ty)),
            Operand::Const(IrConst::from_i64(0, ty)),
            ty,
        ),
    ];
    assert!(fold_last(&code, &[]).is_none());
}

// ── Consecutive-equality range merge ───────────────────────────────────────
//
// `(x == c) | (x == c+1) | ...` over a maximal run of consecutive constants
// is the single unsigned range test `(unsigned)(x - c) <= k`.

/// Run the range fold against a definition table derived from `code`.
fn fold_consecutive(code: &[Instruction], fresh: u32) -> Option<(Vec<Instruction>, Instruction)> {
    let max_dest = code
        .iter()
        .filter_map(Instruction::dest)
        .map(|value| value.0)
        .max()
        .unwrap_or(0);
    let table_len = max_dest.max(fresh.saturating_add(1)) as usize + 1;
    let mut defs = vec![None; table_len];
    let mut counted = vec![0u32; table_len];
    for inst in code {
        if let Some(dest) = inst.dest() {
            defs[dest.0 as usize] = Some(inst.clone());
        }
        crate::backend::liveness::for_each_operand_in_instruction(inst, |op| {
            if let Operand::Value(value) = op {
                counted[value.0 as usize] += 1;
            }
        });
    }
    super::predicate::fold_consecutive_eq_or(
        code.last().unwrap(),
        &defs,
        &counted,
        Value(fresh),
        Value(fresh + 1),
    )
}

/// The stream the fold leaves behind: the original parameters and comparisons
/// (a singleton comparison the result reuses stays defined), the prelude, and
/// the result. The original `Or` nodes are dropped -- the result replaces the
/// top one, and the inner ones are dead once their consumers are gone.
fn folded_stream(
    code: &[Instruction],
    prelude: &[Instruction],
    result: &Instruction,
) -> Vec<Instruction> {
    let mut out: Vec<Instruction> = code
        .iter()
        .filter(|i| matches!(i, Instruction::ParamRef { .. } | Instruction::Cmp { .. }))
        .cloned()
        .collect();
    out.extend(prelude.iter().cloned());
    out.push(result.clone());
    out
}

/// Build the left-associated `(...((x==c0)|(x==c1))|...|(x==cn))` tree the
/// front end emits, with the comparisons at `op_ty` and the disjunctions at
/// `carrier`. Returns the instruction stream (the last instruction is the top
/// `Or`) and its result value.
fn eq_or_fixture(op_ty: IrType, carrier: IrType, consts: &[u64]) -> (Vec<Instruction>, Value) {
    let mut code = vec![Instruction::ParamRef {
        dest: Value(0),
        param_idx: 0,
        ty: op_ty,
    }];
    let mut next = 1u32;
    let mut acc: Option<(u32, Operand)> = None;
    for &c in consts {
        let cmp_dest = next;
        next += 1;
        code.push(cmp(
            cmp_dest,
            IrCmpOp::Eq,
            v(0),
            Operand::Const(IrConst::from_i64(c as i64, op_ty)),
            op_ty,
        ));
        let cur = Operand::Value(Value(cmp_dest));
        acc = match acc {
            Some((_, a)) => {
                let or_dest = next;
                next += 1;
                code.push(Instruction::BinOp {
                    dest: Value(or_dest),
                    op: IrBinOp::Or,
                    lhs: a,
                    rhs: cur,
                    ty: carrier,
                });
                Some((or_dest, Operand::Value(Value(or_dest))))
            }
            None => Some((cmp_dest, cur)),
        };
    }
    let result = acc.expect("at least one constant").0;
    (code, Value(result))
}

/// The mirror of `eq_or_fixture`: builds the left-associated
/// `(...((x!=c0)&(x!=c1))&...&(x!=cn))` tree with `Ne` comparisons at
/// `op_ty` and `And` conjunctions at `carrier`.
fn ne_and_fixture(op_ty: IrType, carrier: IrType, consts: &[u64]) -> (Vec<Instruction>, Value) {
    let mut code = vec![Instruction::ParamRef {
        dest: Value(0),
        param_idx: 0,
        ty: op_ty,
    }];
    let mut next = 1u32;
    let mut acc: Option<(u32, Operand)> = None;
    for &c in consts {
        let cmp_dest = next;
        next += 1;
        code.push(cmp(
            cmp_dest,
            IrCmpOp::Ne,
            v(0),
            Operand::Const(IrConst::from_i64(c as i64, op_ty)),
            op_ty,
        ));
        let cur = Operand::Value(Value(cmp_dest));
        acc = match acc {
            Some((_, a)) => {
                let and_dest = next;
                next += 1;
                code.push(Instruction::BinOp {
                    dest: Value(and_dest),
                    op: IrBinOp::And,
                    lhs: a,
                    rhs: cur,
                    ty: carrier,
                });
                Some((and_dest, Operand::Value(Value(and_dest))))
            }
            None => Some((cmp_dest, cur)),
        };
    }
    let result = acc.expect("at least one constant").0;
    (code, Value(result))
}

#[test]
fn consecutive_eq_or_collapses_a_run_to_one_range_test() {
    // `(x==1)|(x==2)` (op_ty U32, carrier U32: same type, no cast) folds to
    // `(unsigned)(x-1) <= 1`, a single comparison.
    let (code, result) = eq_or_fixture(IrType::U32, IrType::U32, &[1, 2]);
    let (prelude, folded) =
        fold_consecutive(&code, 20).expect("a two-element consecutive run folds");
    // Prelude is the subtraction; the result is the range comparison in place.
    assert_eq!(prelude.len(), 1, "one subtraction in the prelude");
    assert!(matches!(
        folded,
        Instruction::Cmp {
            dest,
            op: IrCmpOp::Ule,
            lhs: _,
            rhs,
            ty,
        } if dest == result && ty == IrType::U32 && matches!(rhs, Operand::Const(_))
    ));
    // The range comparison reads the subtraction's fresh value.
    let sub_dest = prelude[0].dest().unwrap();
    assert!(matches!(folded, Instruction::Cmp { lhs, .. } if lhs == Operand::Value(sub_dest)));
    // Exhaustive over the 32-bit edge set: the fold equals the original.
    for &x in &inputs(32) {
        let original = evaluate(&code, &[x], result);
        let folded_code = folded_stream(&code, &prelude, &folded);
        assert_eq!(original, evaluate(&folded_code, &[x], result), "x={x:#x}");
    }
}

#[test]
fn consecutive_eq_or_composes_an_already_folded_child_range() {
    // The pass visits the left-associated front-end tree from the leaves up.
    // Model the first rewrite of `(x == 0) | (x == 1)` as a same-width
    // signedness cast of its U32 range result, then ask the parent to absorb
    // `x == 2` and extend that range to `[0, 2]`.
    let (original, result) = eq_or_fixture(IrType::U32, IrType::I32, &[0, 1, 2]);
    let (child, child_result) = eq_or_fixture(IrType::U32, IrType::I32, &[0, 1]);
    let (child_prelude, child_folded) =
        fold_consecutive(&child, 20).expect("the child pair folds first");
    assert!(matches!(
        child_folded,
        Instruction::Cast {
            dest,
            from_ty: IrType::U32,
            to_ty: IrType::I32,
            ..
        } if dest == child_result
    ));

    // Replace the child's Or with the emitted Sub/Cmp/Cast, then retain the
    // parent's original equality and Or. This is the def table the main pass
    // sees after it queued the first expansion.
    let mut after_child = child[..child.len() - 1].to_vec();
    after_child.extend(child_prelude.iter().cloned());
    after_child.push(child_folded.clone());
    after_child.push(cmp(
        4,
        IrCmpOp::Eq,
        v(0),
        Operand::Const(IrConst::I32(2)),
        IrType::U32,
    ));
    after_child.push(Instruction::BinOp {
        dest: result,
        op: IrBinOp::Or,
        lhs: Operand::Value(child_result),
        rhs: v(4),
        ty: IrType::I32,
    });

    let (parent_prelude, parent_folded) =
        fold_consecutive(&after_child, 30).expect("the parent absorbs the child range");
    assert_eq!(parent_prelude.len(), 2, "subtraction + range comparison");
    assert!(matches!(
        parent_folded,
        Instruction::Cast {
            dest,
            from_ty: IrType::U32,
            to_ty: IrType::I32,
            ..
        } if dest == result
    ));

    let mut composed = after_child[..after_child.len() - 1].to_vec();
    composed.extend(parent_prelude);
    composed.push(parent_folded);
    for &x in &inputs(32) {
        assert_eq!(
            evaluate(&original, &[x], result),
            evaluate(&composed, &[x], result),
            "x={x:#x}"
        );
    }

    // The generated range form also carries nonzero lower bounds: `(x - 1)
    // <= 1` is `[1, 2]`, which a parent equality at 3 can extend to `[1, 3]`.
    let (original_nonzero, result_nonzero) = eq_or_fixture(IrType::U32, IrType::I32, &[1, 2, 3]);
    let (child_nonzero, child_nonzero_result) = eq_or_fixture(IrType::U32, IrType::I32, &[1, 2]);
    let (nonzero_prelude, nonzero_folded) =
        fold_consecutive(&child_nonzero, 20).expect("the nonzero child pair folds first");
    let mut after_nonzero_child = child_nonzero[..child_nonzero.len() - 1].to_vec();
    after_nonzero_child.extend(nonzero_prelude.iter().cloned());
    after_nonzero_child.push(nonzero_folded);
    after_nonzero_child.push(cmp(
        4,
        IrCmpOp::Eq,
        v(0),
        Operand::Const(IrConst::I32(3)),
        IrType::U32,
    ));
    after_nonzero_child.push(Instruction::BinOp {
        dest: result_nonzero,
        op: IrBinOp::Or,
        lhs: Operand::Value(child_nonzero_result),
        rhs: v(4),
        ty: IrType::I32,
    });
    let (nonzero_parent_prelude, nonzero_parent_folded) =
        fold_consecutive(&after_nonzero_child, 30).expect("the parent extends the nonzero range");
    let mut nonzero_composed = after_nonzero_child[..after_nonzero_child.len() - 1].to_vec();
    nonzero_composed.extend(nonzero_parent_prelude);
    nonzero_composed.push(nonzero_parent_folded);
    for &x in &inputs(32) {
        assert_eq!(
            evaluate(&original_nonzero, &[x], result_nonzero),
            evaluate(&nonzero_composed, &[x], result_nonzero),
            "nonzero range x={x:#x}"
        );
    }

    // A later simplification removes `x - 0`, leaving the child as the direct
    // unsigned predicate `x <= 1`. The parent must still recognize that as
    // `[0, 1]` and merge its adjacent equality.
    let zero_sub = child_prelude[0].dest().unwrap();
    let mut after_zero_sub = child[..child.len() - 1].to_vec();
    for inst in child_prelude.iter().skip(1) {
        let mut inst = inst.clone();
        if let Instruction::Cmp { lhs, .. } = &mut inst {
            assert_eq!(*lhs, Operand::Value(zero_sub));
            *lhs = v(0);
        }
        after_zero_sub.push(inst);
    }
    after_zero_sub.push(child_folded.clone());
    after_zero_sub.push(cmp(
        4,
        IrCmpOp::Eq,
        v(0),
        Operand::Const(IrConst::I32(2)),
        IrType::U32,
    ));
    after_zero_sub.push(Instruction::BinOp {
        dest: result,
        op: IrBinOp::Or,
        lhs: Operand::Value(child_result),
        rhs: v(4),
        ty: IrType::I32,
    });
    let (simplified_prelude, simplified_folded) =
        fold_consecutive(&after_zero_sub, 40).expect("the parent absorbs a simplified range");
    assert!(matches!(
        simplified_folded,
        Instruction::Cast {
            dest,
            from_ty: IrType::U32,
            to_ty: IrType::I32,
            ..
        } if dest == result
    ));
    let mut simplified_composed = after_zero_sub[..after_zero_sub.len() - 1].to_vec();
    simplified_composed.extend(simplified_prelude);
    simplified_composed.push(simplified_folded);
    for &x in &inputs(32) {
        assert_eq!(
            evaluate(&original, &[x], result),
            evaluate(&simplified_composed, &[x], result),
            "simplified range x={x:#x}"
        );
    }

    // A child range plus an unrelated singleton is already in the supported
    // one-range-plus-one-singleton form; with no overlap/adjacency, another
    // pass must leave it alone instead of rebuilding the same tree forever.
    let (range_child, range_result) = eq_or_fixture(IrType::U32, IrType::I32, &[1, 2]);
    let (range_prelude, range_folded) = fold_consecutive(&range_child, 40).unwrap();
    let mut disjoint = range_child[..range_child.len() - 1].to_vec();
    disjoint.extend(range_prelude);
    disjoint.push(range_folded);
    disjoint.push(cmp(
        4,
        IrCmpOp::Eq,
        v(0),
        Operand::Const(IrConst::I32(10)),
        IrType::U32,
    ));
    disjoint.push(Instruction::BinOp {
        dest: Value(5),
        op: IrBinOp::Or,
        lhs: Operand::Value(range_result),
        rhs: v(4),
        ty: IrType::I32,
    });
    assert!(fold_consecutive(&disjoint, 50).is_none());
}

#[test]
fn consecutive_eq_or_partitions_mixed_runs_and_reuses_singletons() {
    // The real-world `p_65720` shape: `(x==10)|(x==1)|(x==2)`. The constants
    // sort to {1,2,10}: {1,2} is a consecutive run (collapses to a range) and
    // {10} is a lone singleton (its comparison is reused). The result is the
    // disjunction of the range result and the reused comparison.
    let (code, result) = eq_or_fixture(IrType::U32, IrType::I32, &[10, 1, 2]);
    let (prelude, folded) = fold_consecutive(&code, 20).expect("a run plus a singleton folds");
    // Prelude: subtraction + range comparison (the singleton comparison is not
    // re-emitted, so it is absent from the prelude).
    assert_eq!(prelude.len(), 2, "subtraction + range comparison");
    assert!(matches!(
        folded,
        Instruction::BinOp {
            op: IrBinOp::Or,
            ..
        }
    ));
    // Exhaustive over the 32-bit edge set: the fold equals the original.
    for &x in &inputs(32) {
        let original = evaluate(&code, &[x], result);
        let folded_code = folded_stream(&code, &prelude, &folded);
        assert_eq!(original, evaluate(&folded_code, &[x], result), "x={x:#x}");
    }
}

#[test]
fn consecutive_eq_or_declines_non_consecutive_and_signed() {
    // Two constants that are not consecutive cannot form a range.
    let (code, _) = eq_or_fixture(IrType::U32, IrType::U32, &[1, 3]);
    assert!(fold_consecutive(&code, 20).is_none());

    // A single constant is not a disjunction at all (no `Or` to fold).
    let (code1, _) = eq_or_fixture(IrType::U32, IrType::U32, &[5]);
    assert!(fold_consecutive(&code1, 20).is_none());

    // Signed operands are refused: `x - c` would be a signed overflow (UB in
    // C) for `x < c`, so the unsigned range test does not apply.
    let (signed, _) = eq_or_fixture(IrType::I32, IrType::I32, &[1, 2]);
    assert!(fold_consecutive(&signed, 20).is_none());
}

#[test]
fn consecutive_eq_or_casts_when_carrier_differs_in_signedness() {
    // Op type U32, carrier I32 (same width, different signedness): the single
    // range result is re-tagged at the carrier with a value-preserving cast.
    let (code, result) = eq_or_fixture(IrType::U32, IrType::I32, &[4, 5]);
    let (prelude, folded) =
        fold_consecutive(&code, 20).expect("a consecutive run with a cast folds");
    assert_eq!(prelude.len(), 2, "subtraction + range comparison");
    assert!(matches!(folded, Instruction::Cast { dest, .. } if dest == result));
    for &x in &inputs(32) {
        let original = evaluate(&code, &[x], result);
        let folded_code = folded_stream(&code, &prelude, &folded);
        assert_eq!(original, evaluate(&folded_code, &[x], result), "x={x:#x}");
    }
}

#[test]
fn consecutive_eq_or_mixed_run_keeps_the_range_result_for_same_type_carriers() {
    // With an identical operand and carrier type, the range comparison still
    // needs a fresh result when a singleton is ORed with it. In particular,
    // it must not overwrite the original destination and then read an
    // uninitialized temporary in the final `Or`.
    let (code, result) = eq_or_fixture(IrType::U32, IrType::U32, &[10, 1, 2]);
    let (prelude, folded) = fold_consecutive(&code, 20).expect("a run plus singleton folds");
    assert_eq!(prelude.len(), 2, "subtraction + range comparison");
    let range_dest = prelude[1].dest().expect("range comparison result");
    assert_eq!(
        range_dest,
        Value(21),
        "range boolean uses the second fresh value"
    );
    assert!(matches!(
        folded,
        Instruction::BinOp {
            dest,
            op: IrBinOp::Or,
            lhs: Operand::Value(lhs),
            rhs: Operand::Value(Value(1)),
            ty: IrType::U32,
        } if dest == result && lhs == range_dest
    ));
    let folded_code = folded_stream(&code, &prelude, &folded);
    for x in [0, 1, 2, 9, 10, 11, u32::MAX as u64] {
        assert_eq!(
            evaluate(&code, &[x], result),
            evaluate(&folded_code, &[x], result),
            "x={x:#x}"
        );
    }
}

#[test]
fn consecutive_eq_or_rejects_singleton_with_signedness_mismatch() {
    // A range run plus a singleton where the comparison type (U32) differs in
    // signedness from the disjunction carrier (I32) must be declined. The
    // `[sing]` arm has no cast fallback: mixing a U32 range comparison into an
    // `Or` at I32 would produce a type-inconsistent instruction. The `[]` arm
    // (range only) is fine because it inserts a cast; the `[sing]` arm is not.
    let (code, result) = eq_or_fixture(IrType::U32, IrType::I32, &[10, 1, 2]);
    let folded = fold_consecutive(&code, 20);
    assert!(
        folded.is_none(),
        "range+singleton with signedness mismatch must not fold; got {:?}",
        folded.map(|(_, inst)| inst)
    );
    // The original code is still valid and must evaluate correctly — the fold
    // simply declines, leaving the disjunction intact.
    for &x in &inputs(32) {
        let v = evaluate(&code, &[x], result);
        assert!(v == 0 || v == 1, "x={x:#x} must be 0 or 1, got {v}");
    }
}

#[test]
fn predicate_merge_chains_through_ternary_disjunction() {
    // `(a != 0) | (b != 0) | (c != 0)` should fold through successive binary
    // merges: the inner `(a|b) != 0` is replaced by a Cmp, which the outer
    // `Or` then sees as a zero test and merges with `c != 0`. This test
    // verifies the chaining by performing both merges in sequence and
    // checking the final result against the original over the full domain.
    let ty = IrType::U32;
    let zero = Operand::Const(IrConst::from_i64(0, ty));
    let code = vec![
        Instruction::ParamRef {
            dest: Value(0),
            param_idx: 0,
            ty,
        },
        Instruction::ParamRef {
            dest: Value(1),
            param_idx: 1,
            ty,
        },
        Instruction::ParamRef {
            dest: Value(2),
            param_idx: 2,
            ty,
        },
        cmp(3, IrCmpOp::Ne, v(0), zero, ty),
        cmp(4, IrCmpOp::Ne, v(1), zero, ty),
        Instruction::BinOp {
            dest: Value(5),
            op: IrBinOp::Or,
            lhs: v(3),
            rhs: v(4),
            ty,
        },
        cmp(6, IrCmpOp::Ne, v(2), zero, ty),
        Instruction::BinOp {
            dest: Value(7),
            op: IrBinOp::Or,
            lhs: v(5),
            rhs: v(6),
            ty,
        },
    ];
    // Step 1: merge the inner Or (instruction 5) into a single comparison.
    let inner_code = &code[..6];
    let (prelude1, result1) =
        fold_merge(inner_code, &[(3, 1), (4, 1)], 20).expect("inner binary merge must fire");
    let result1_dest = result1.dest().expect("inner merge result has a dest");
    // Step 2: build the post-inner-merge stream. The inner Or is replaced by
    // the prelude + result. The outer Or (dest 7) now reads result1_dest and
    // cmp(6).
    let mut mid: Vec<Instruction> = vec![
        Instruction::ParamRef {
            dest: Value(0),
            param_idx: 0,
            ty,
        },
        Instruction::ParamRef {
            dest: Value(1),
            param_idx: 1,
            ty,
        },
        Instruction::ParamRef {
            dest: Value(2),
            param_idx: 2,
            ty,
        },
        cmp(6, IrCmpOp::Ne, v(2), zero, ty),
    ];
    mid.extend(prelude1.iter().cloned());
    mid.push(result1.clone());
    let outer_or = Instruction::BinOp {
        dest: Value(7),
        op: IrBinOp::Or,
        lhs: v(result1_dest.0),
        rhs: v(6),
        ty,
    };
    mid.push(outer_or);
    // Step 3: merge the outer Or. Both operands are zero tests (result1 is a
    // Cmp, cmp(6) is a Cmp), both with use count 1.
    let (prelude2, result2) = fold_merge(&mid, &[(result1_dest.0, 1), (6, 1)], 30)
        .expect("outer merge must chain after the inner merge");
    // Build the fully folded stream: params + cmp(6) + prelude1 + result1 +
    // prelude2 + result2. The outer Or is dropped (replaced by result2).
    let mut folded = vec![
        Instruction::ParamRef {
            dest: Value(0),
            param_idx: 0,
            ty,
        },
        Instruction::ParamRef {
            dest: Value(1),
            param_idx: 1,
            ty,
        },
        Instruction::ParamRef {
            dest: Value(2),
            param_idx: 2,
            ty,
        },
        cmp(6, IrCmpOp::Ne, v(2), zero, ty),
    ];
    folded.extend(prelude1.iter().cloned());
    folded.push(result1.clone());
    folded.extend(prelude2.iter().cloned());
    folded.push(result2);
    for &x in &inputs(32) {
        for &y in &inputs(32) {
            for &z in &inputs(32) {
                let orig = evaluate(&code, &[x, y, z], Value(7));
                let merged = evaluate(&folded, &[x, y, z], Value(7));
                assert_eq!(orig, merged, "x={x:#x} y={y:#x} z={z:#x}");
            }
        }
    }
}

#[test]
fn predicate_merge_declines_mismatched_operand_types() {
    // `(u32_a != 0) | (i32_b != 0)` — the two zero tests have different operand
    // types, so the merged `a | b` cannot be typed. The fold must decline.
    let code = vec![
        Instruction::ParamRef {
            dest: Value(0),
            param_idx: 0,
            ty: IrType::U32,
        },
        Instruction::ParamRef {
            dest: Value(1),
            param_idx: 1,
            ty: IrType::I32,
        },
        cmp(
            2,
            IrCmpOp::Ne,
            v(0),
            Operand::Const(IrConst::from_i64(0, IrType::U32)),
            IrType::U32,
        ),
        cmp(
            3,
            IrCmpOp::Ne,
            v(1),
            Operand::Const(IrConst::from_i64(0, IrType::I32)),
            IrType::I32,
        ),
        Instruction::BinOp {
            dest: Value(4),
            op: IrBinOp::Or,
            lhs: v(2),
            rhs: v(3),
            ty: IrType::I32,
        },
    ];
    let result = fold_merge(&code, &[(2, 1), (3, 1)], 20);
    assert!(result.is_none(), "mismatched operand types must decline");
}

#[test]
fn predicate_merge_declines_non_zero_constant() {
    // `(a != 5) | (b != 5)` — the comparisons are not against zero, so they
    // are not zero tests and the merge cannot fire.
    let ty = IrType::U32;
    let code = vec![
        Instruction::ParamRef {
            dest: Value(0),
            param_idx: 0,
            ty,
        },
        Instruction::ParamRef {
            dest: Value(1),
            param_idx: 1,
            ty,
        },
        cmp(
            2,
            IrCmpOp::Ne,
            v(0),
            Operand::Const(IrConst::from_i64(5, ty)),
            ty,
        ),
        cmp(
            3,
            IrCmpOp::Ne,
            v(1),
            Operand::Const(IrConst::from_i64(5, ty)),
            ty,
        ),
        Instruction::BinOp {
            dest: Value(4),
            op: IrBinOp::Or,
            lhs: v(2),
            rhs: v(3),
            ty,
        },
    ];
    let result = fold_merge(&code, &[(2, 1), (3, 1)], 20);
    assert!(
        result.is_none(),
        "non-zero-constant comparisons must decline"
    );
}

#[test]
fn consecutive_eq_or_merges_touching_ranges_into_one() {
    // `(x==1)|(x==2)|(x==3)` — three consecutive constants form a single
    // range [1,3], collapsing to `(x-1) <= 2`.
    let (code, result) = eq_or_fixture(IrType::U32, IrType::U32, &[1, 2, 3]);
    let (prelude, folded) = fold_consecutive(&code, 20)
        .unwrap_or_else(|| panic!("three consecutive constants must fold to one range"));
    assert_eq!(prelude.len(), 2, "subtraction + range comparison only");
    assert!(matches!(
        &folded,
        Instruction::Cmp {
            op: IrCmpOp::Ule,
            ..
        }
    ));
    let folded_code = folded_stream(&code, &prelude, &folded);
    for &x in &inputs(32) {
        assert_eq!(
            evaluate(&code, &[x], result),
            evaluate(&folded_code, &[x], result),
            "x={x:#x}"
        );
    }
}

#[test]
fn consecutive_eq_or_deduplicates_repeated_constants() {
    // `(x==2)|(x==1)|(x==2)` — the repeated constant is deduplicated, then
    // [1,2] merges into a range. The result must equal the original.
    let (code, result) = eq_or_fixture(IrType::U32, IrType::U32, &[2, 1, 2]);
    let (prelude, folded) = fold_consecutive(&code, 20)
        .unwrap_or_else(|| panic!("duplicate constants must dedup and fold"));
    let folded_code = folded_stream(&code, &prelude, &folded);
    for &x in &inputs(32) {
        assert_eq!(
            evaluate(&code, &[x], result),
            evaluate(&folded_code, &[x], result),
            "x={x:#x}"
        );
    }
}

#[test]
fn consecutive_eq_or_handles_u8_narrow_width() {
    // U8 range [250, 255] — the wrap boundary of the narrowest unsigned type.
    let (code, result) = eq_or_fixture(IrType::U8, IrType::U8, &[250, 251, 252, 253, 254, 255]);
    let (prelude, folded) =
        fold_consecutive(&code, 20).unwrap_or_else(|| panic!("U8 max-range must fold"));
    let folded_code = folded_stream(&code, &prelude, &folded);
    for x in 0..=255u64 {
        assert_eq!(
            evaluate(&code, &[x], result),
            evaluate(&folded_code, &[x], result),
            "U8 x={x}"
        );
    }
}

#[test]
fn consecutive_eq_or_handles_u16_wrap_boundary() {
    // U16 range [65530, 65535] — wraps at the 16-bit boundary.
    let (code, result) = eq_or_fixture(
        IrType::U16,
        IrType::U16,
        &[65530, 65531, 65532, 65533, 65534, 65535],
    );
    let (prelude, folded) =
        fold_consecutive(&code, 20).unwrap_or_else(|| panic!("U16 max-range must fold"));
    let folded_code = folded_stream(&code, &prelude, &folded);
    for x in [0u64, 1, 65529, 65530, 65531, 65535, 65536] {
        assert_eq!(
            evaluate(&code, &[x], result),
            evaluate(&folded_code, &[x], result),
            "U16 x={x}"
        );
    }
}

#[test]
fn consecutive_eq_or_accepts_u64_high_bit_constants() {
    // U64 constants with the high bit set: 0x8000000000000000 and
    // 0x8000000000000001 are consecutive in the unsigned ring.
    let (code, result) = eq_or_fixture(
        IrType::U64,
        IrType::U64,
        &[0x8000_0000_0000_0000, 0x8000_0000_0000_0001],
    );
    let (prelude, folded) = fold_consecutive(&code, 20)
        .unwrap_or_else(|| panic!("U64 high-bit consecutive pair must fold"));
    let folded_code = folded_stream(&code, &prelude, &folded);
    for &x in &[
        0u64,
        1,
        0x7FFF_FFFF_FFFF_FFFF,
        0x8000_0000_0000_0000,
        0x8000_0000_0000_0001,
        0x8000_0000_0000_0002,
        u64::MAX,
    ] {
        assert_eq!(
            evaluate(&code, &[x], result),
            evaluate(&folded_code, &[x], result),
            "U64 x={x:#x}"
        );
    }
}

/// Test helper: call `fold_eq_or_mask` on the last instruction of `code`.
fn fold_mask(code: &[Instruction], fresh: u32) -> Option<(Vec<Instruction>, Instruction)> {
    let max_dest = code
        .iter()
        .filter_map(Instruction::dest)
        .map(|value| value.0)
        .max()
        .unwrap_or(0);
    let table_len = max_dest.max(fresh.saturating_add(1)) as usize + 1;
    let mut defs = vec![None; table_len];
    let mut counted = vec![0u32; table_len];
    for inst in code {
        if let Some(dest) = inst.dest() {
            defs[dest.0 as usize] = Some(inst.clone());
        }
        crate::backend::liveness::for_each_operand_in_instruction(inst, |op| {
            if let Operand::Value(value) = op {
                counted[value.0 as usize] += 1;
            }
        });
    }
    super::predicate::fold_eq_or_mask(
        code.last().unwrap(),
        &defs,
        &counted,
        Value(fresh),
        Value(fresh + 1),
    )
}

#[test]
fn eq_or_mask_folds_complete_subset_lattice() {
    // `(x == 0) | (x == 4) | (x == 8) | (x == 12)` — the constants are all
    // subsets of mask 12 (bits 2 and 3). The fold emits `(x & ~12) == 0`.
    let (code, result) = eq_or_fixture(IrType::U32, IrType::U32, &[0, 4, 8, 12]);
    let (prelude, folded) = fold_mask(&code, 20)
        .unwrap_or_else(|| panic!("complete subset lattice must fold to a mask test"));
    assert_eq!(prelude.len(), 2, "and + comparison only");
    assert!(matches!(
        &prelude[0],
        Instruction::BinOp {
            op: IrBinOp::And,
            ..
        }
    ));
    assert!(matches!(
        &folded,
        Instruction::Cmp {
            op: IrCmpOp::Eq,
            ..
        }
    ));
    let folded_code = folded_stream(&code, &prelude, &folded);
    for &x in &inputs(32) {
        assert_eq!(
            evaluate(&code, &[x], result),
            evaluate(&folded_code, &[x], result),
            "x={x:#x}"
        );
    }
}

#[test]
fn eq_or_mask_folds_two_element_lattice() {
    // `(x == 0) | (x == 1)` — mask 1, all subsets {0, 1}.
    let (code, result) = eq_or_fixture(IrType::U32, IrType::U32, &[0, 1]);
    let (prelude, folded) =
        fold_mask(&code, 20).unwrap_or_else(|| panic!("two-element lattice must fold"));
    let folded_code = folded_stream(&code, &prelude, &folded);
    for &x in &inputs(32) {
        assert_eq!(
            evaluate(&code, &[x], result),
            evaluate(&folded_code, &[x], result),
            "x={x:#x}"
        );
    }
}

#[test]
fn eq_or_mask_folds_three_bit_lattice() {
    // `(x==0)|(x==1)|(x==2)|(x==4)|(x==3)|(x==5)|(x==6)|(x==7)` — all 8
    // subsets of mask 7 (bits 0, 1, 2).
    let consts = [0, 1, 2, 3, 4, 5, 6, 7];
    let (code, result) = eq_or_fixture(IrType::U32, IrType::U32, &consts);
    let (prelude, folded) =
        fold_mask(&code, 20).unwrap_or_else(|| panic!("three-bit lattice must fold"));
    let folded_code = folded_stream(&code, &prelude, &folded);
    for &x in &inputs(32) {
        assert_eq!(
            evaluate(&code, &[x], result),
            evaluate(&folded_code, &[x], result),
            "x={x:#x}"
        );
    }
}

#[test]
fn eq_or_mask_declines_incomplete_lattice() {
    // `(x == 0) | (x == 4)` — only 2 of the 4 subsets of mask 4. The fold
    // must decline because the lattice is incomplete.
    let (code, _) = eq_or_fixture(IrType::U32, IrType::U32, &[0, 4]);
    let result = fold_mask(&code, 20);
    assert!(result.is_none(), "incomplete lattice must decline");
}

#[test]
fn eq_or_mask_declines_non_subset_constants() {
    // `(x == 1) | (x == 2)` — constant 1 and 2 are not subsets of a common
    // mask that also produces a complete lattice. The fold must decline.
    let (code, _) = eq_or_fixture(IrType::U32, IrType::U32, &[1, 2]);
    let result = fold_mask(&code, 20);
    assert!(result.is_none(), "non-subset constants must decline");
}

#[test]
fn eq_or_mask_handles_u8_width() {
    // U8: `(x==0)|(x==1)` — mask 1, all subsets.
    let (code, result) = eq_or_fixture(IrType::U8, IrType::U8, &[0, 1]);
    let (prelude, folded) =
        fold_mask(&code, 20).unwrap_or_else(|| panic!("U8 two-element lattice must fold"));
    let folded_code = folded_stream(&code, &prelude, &folded);
    for x in 0..=255u64 {
        assert_eq!(
            evaluate(&code, &[x], result),
            evaluate(&folded_code, &[x], result),
            "U8 x={x}"
        );
    }
}

#[test]
fn eq_or_mask_handles_u64_high_bits() {
    // U64: `(x==0)|(x==0x8000_0000_0000_0000)` — mask with the high bit.
    let (code, result) = eq_or_fixture(IrType::U64, IrType::U64, &[0, 0x8000_0000_0000_0000]);
    let (prelude, folded) =
        fold_mask(&code, 20).unwrap_or_else(|| panic!("U64 high-bit lattice must fold"));
    let folded_code = folded_stream(&code, &prelude, &folded);
    for &x in &[
        0u64,
        1,
        0x7FFF_FFFF_FFFF_FFFF,
        0x8000_0000_0000_0000,
        0x8000_0000_0000_0001,
        u64::MAX,
    ] {
        assert_eq!(
            evaluate(&code, &[x], result),
            evaluate(&folded_code, &[x], result),
            "U64 x={x:#x}"
        );
    }
}

#[test]
fn eq_or_mask_casts_when_carrier_differs_in_signedness() {
    // U32 operands, I32 carrier: the mask test is at U32, the result is
    // re-tagged at I32 with a value-preserving cast.
    let (code, result) = eq_or_fixture(IrType::U32, IrType::I32, &[0, 4, 8, 12]);
    let (prelude, folded) = fold_mask(&code, 20)
        .unwrap_or_else(|| panic!("mask fold with signedness mismatch must fire"));
    assert!(matches!(&folded, Instruction::Cast { dest, .. } if dest == &result));
    let folded_code = folded_stream(&code, &prelude, &folded);
    for &x in &inputs(32) {
        assert_eq!(
            evaluate(&code, &[x], result),
            evaluate(&folded_code, &[x], result),
            "x={x:#x}"
        );
    }
}

#[test]
fn eq_and_ne_mask_folds_complete_subset_lattice() {
    // `(x != 0) & (x != 4) & (x != 8) & (x != 12)` — De Morgan dual of the
    // Eq/Or mask fold. The constants are all subsets of mask 12; the fold
    // emits `(x & ~12) != 0`.
    let (code, result) = ne_and_fixture(IrType::U32, IrType::U32, &[0, 4, 8, 12]);
    let (prelude, folded) =
        fold_mask(&code, 20).unwrap_or_else(|| panic!("And/Ne complete subset lattice must fold"));
    assert_eq!(prelude.len(), 2, "and + comparison only");
    assert!(matches!(
        &prelude[0],
        Instruction::BinOp {
            op: IrBinOp::And,
            ..
        }
    ));
    assert!(matches!(
        &folded,
        Instruction::Cmp {
            op: IrCmpOp::Ne,
            ..
        }
    ));
    // Build the folded stream: keep params + Ne comparisons, add prelude + result.
    let mut folded_code: Vec<Instruction> = code
        .iter()
        .filter(|i| matches!(i, Instruction::ParamRef { .. } | Instruction::Cmp { .. }))
        .cloned()
        .collect();
    folded_code.extend(prelude.iter().cloned());
    folded_code.push(folded);
    for &x in &inputs(32) {
        assert_eq!(
            evaluate(&code, &[x], result),
            evaluate(&folded_code, &[x], result),
            "x={x:#x}"
        );
    }
}

#[test]
fn eq_and_ne_mask_declines_incomplete_lattice() {
    // `(x != 0) & (x != 4)` — only 2 of the 4 subsets of mask 4. Must decline.
    let (code, _) = ne_and_fixture(IrType::U32, IrType::U32, &[0, 4]);
    let result = fold_mask(&code, 20);
    assert!(result.is_none(), "incomplete And/Ne lattice must decline");
}

#[test]
fn eq_and_ne_mask_handles_u8_width() {
    // U8: `(x != 0) & (x != 1)` — mask 1, all subsets.
    let (code, result) = ne_and_fixture(IrType::U8, IrType::U8, &[0, 1]);
    let (prelude, folded) =
        fold_mask(&code, 20).unwrap_or_else(|| panic!("U8 And/Ne two-element lattice must fold"));
    let mut folded_code: Vec<Instruction> = code
        .iter()
        .filter(|i| matches!(i, Instruction::ParamRef { .. } | Instruction::Cmp { .. }))
        .cloned()
        .collect();
    folded_code.extend(prelude.iter().cloned());
    folded_code.push(folded);
    for x in 0..=255u64 {
        assert_eq!(
            evaluate(&code, &[x], result),
            evaluate(&folded_code, &[x], result),
            "U8 x={x}"
        );
    }
}

#[test]
fn eq_and_ne_mask_casts_when_carrier_differs_in_signedness() {
    // U32 operands, I32 carrier: the mask test is at U32, the result is
    // re-tagged at I32 with a value-preserving cast.
    let (code, result) = ne_and_fixture(IrType::U32, IrType::I32, &[0, 4, 8, 12]);
    let (prelude, folded) = fold_mask(&code, 20)
        .unwrap_or_else(|| panic!("And/Ne mask fold with signedness mismatch must fire"));
    assert!(matches!(&folded, Instruction::Cast { dest, .. } if dest == &result));
    let mut folded_code: Vec<Instruction> = code
        .iter()
        .filter(|i| matches!(i, Instruction::ParamRef { .. } | Instruction::Cmp { .. }))
        .cloned()
        .collect();
    folded_code.extend(prelude.iter().cloned());
    folded_code.push(folded);
    for &x in &inputs(32) {
        assert_eq!(
            evaluate(&code, &[x], result),
            evaluate(&folded_code, &[x], result),
            "x={x:#x}"
        );
    }
}

#[test]
fn consecutive_eq_or_is_exhaustive_at_u8_and_u16_wrap_boundaries() {
    for (ty, maximum) in [(IrType::U8, u8::MAX as u64), (IrType::U16, u16::MAX as u64)] {
        let constants = [maximum - 1, maximum];
        let (code, result) = eq_or_fixture(ty, ty, &constants);
        let (prelude, folded) = fold_consecutive(&code, 20)
            .unwrap_or_else(|| panic!("{ty:?} consecutive max values must fold"));
        let folded_code = folded_stream(&code, &prelude, &folded);
        for x in 0..=maximum {
            assert_eq!(
                evaluate(&code, &[x], result),
                evaluate(&folded_code, &[x], result),
                "{ty:?} x={x:#x}"
            );
        }
    }
}

#[test]
fn consecutive_eq_or_accepts_high_unsigned_u64_constants() {
    // U64 constants with their high bit set use a signed I64 storage carrier;
    // interpretation must use the U64 ring rather than reject negative
    // `to_i128()` values.
    let constants = [u64::MAX - 1, u64::MAX];
    let (code, result) = eq_or_fixture(IrType::U64, IrType::U64, &constants);
    let (prelude, folded) = fold_consecutive(&code, 20).expect("adjacent high U64 values fold");
    assert_eq!(
        prelude.len(),
        1,
        "one subtraction before the range comparison"
    );
    assert!(matches!(
        folded,
        Instruction::Cmp {
            dest,
            op: IrCmpOp::Ule,
            ty: IrType::U64,
            ..
        } if dest == result
    ));
    let folded_code = folded_stream(&code, &prelude, &folded);
    for x in [0, 1, 1u64 << 63, u64::MAX - 2, u64::MAX - 1, u64::MAX] {
        assert_eq!(
            evaluate(&code, &[x], result),
            evaluate(&folded_code, &[x], result),
            "x={x:#x}"
        );
    }
}

#[test]
fn consecutive_eq_or_walks_deep_trees_iteratively_and_fails_closed_at_the_limit() {
    // This left-associated 2,049-leaf chain puts 4,095 definitions in the
    // larger child of the outer Or and one leaf in the other child. It is just
    // inside the per-walk node budget and must fold without recursive descent.
    let in_budget: Vec<u64> = (1..=2_049).collect();
    let (code, result) = eq_or_fixture(IrType::U32, IrType::U32, &in_budget);
    let fresh = code.len() as u32;
    let (prelude, folded) = fold_consecutive(&code, fresh)
        .expect("a deep but bounded equality tree remains optimizable");
    assert!(matches!(folded, Instruction::Cmp { dest, .. } if dest == result));
    let folded_code = folded_stream(&code, &prelude, &folded);
    for x in [0, 1, 2, 2_048, 2_049, 2_050, u32::MAX as u64] {
        assert_eq!(
            evaluate(&code, &[x], result),
            evaluate(&folded_code, &[x], result),
            "x={x:#x}"
        );
    }

    // The next leaf adds two definitions to that child (a comparison and an
    // Or), taking it beyond the cap. Refuse rather than spending unbounded
    // compile time or recursing through attacker-sized source expressions.
    let over_budget: Vec<u64> = (1..=2_050).collect();
    let (code, _) = eq_or_fixture(IrType::U32, IrType::U32, &over_budget);
    assert!(
        fold_consecutive(&code, code.len() as u32).is_none(),
        "oversized equality trees must fail closed"
    );
}

fn equal_guard_fixture(ty: IrType, constant: u64) -> Vec<Instruction> {
    let c = Operand::Const(IrConst::from_i64(constant as i64, ty));
    vec![
        Instruction::ParamRef {
            dest: Value(0),
            param_idx: 0,
            ty,
        },
        Instruction::ParamRef {
            dest: Value(1),
            param_idx: 1,
            ty,
        },
        cmp(2, IrCmpOp::Eq, v(0), c, ty),
        cmp(3, IrCmpOp::Ne, v(1), c, ty),
        sel(4, v(3), v(1), v(0), ty),
        sel(5, v(2), v(4), v(0), ty),
    ]
}

fn fold_equal_guard_last(code: &[Instruction]) -> Option<Instruction> {
    let mut defs = vec![None; 6];
    for inst in code {
        if let Some(dest) = inst.dest() {
            defs[dest.0 as usize] = Some(inst.clone());
        }
    }
    super::fold_redundant_equal_guard_select(code.last()?, &defs)
}

#[test]
fn redundant_equal_guard_select_matches_exhaustive_narrow_values_and_wide_edges() {
    for ty in types() {
        let bits = ty.size() * 8;
        let mask = if bits == 64 {
            u64::MAX
        } else {
            (1u64 << bits) - 1
        };
        let values = inputs(bits);
        let constants = if bits == 8 {
            vec![0, 1, 5, 0x7f, 0x80, 0xff]
        } else {
            vec![0, 1, 5, 1u64 << (bits - 1), mask]
        };
        for constant in constants {
            let code = equal_guard_fixture(ty, constant);
            let folded = fold_equal_guard_last(&code).expect("equality guard must fold");
            assert!(expect_shape(
                Some(folded.clone()),
                sel(5, v(2), v(1), v(0), ty)
            ));
            let mut folded_code = code[..code.len() - 1].to_vec();
            folded_code.push(folded);
            for &x in &values {
                for &y in &values {
                    assert_eq!(
                        evaluate(&code, &[x, y], Value(5)),
                        evaluate(&folded_code, &[x, y], Value(5)),
                        "{ty:?} c={constant:#x} x={x:#x} y={y:#x}"
                    );
                }
            }
        }
    }
}

#[test]
fn redundant_equal_guard_select_declines_nonmembers() {
    let mut code = equal_guard_fixture(IrType::U32, 5);
    code[2] = cmp(
        2,
        IrCmpOp::Ne,
        v(0),
        Operand::Const(IrConst::from_i64(5, IrType::U32)),
        IrType::U32,
    );
    assert!(fold_equal_guard_last(&code).is_none());

    let mut code = equal_guard_fixture(IrType::U32, 5);
    code[3] = cmp(
        3,
        IrCmpOp::Eq,
        v(1),
        Operand::Const(IrConst::from_i64(5, IrType::U32)),
        IrType::U32,
    );
    assert!(fold_equal_guard_last(&code).is_none());

    let mut code = equal_guard_fixture(IrType::U32, 5);
    code[3] = cmp(
        3,
        IrCmpOp::Ne,
        v(1),
        Operand::Const(IrConst::from_i64(6, IrType::U32)),
        IrType::U32,
    );
    assert!(fold_equal_guard_last(&code).is_none());

    let mut code = equal_guard_fixture(IrType::U32, 5);
    code[4] = sel(
        4,
        v(3),
        v(1),
        Operand::Const(IrConst::from_i64(0, IrType::U32)),
        IrType::U32,
    );
    assert!(fold_equal_guard_last(&code).is_none());
}
