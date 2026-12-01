use super::*;
fn v(n: u32) -> Operand {
    Operand::Value(Value(n))
}
fn context(insts: &[Instruction], f: impl FnOnce(&Context<'_>)) {
    let mut defs = vec![None; 32];
    for i in insts {
        defs[i.dest().unwrap().0 as usize] = Some(i.clone());
    }
    // Deliberately shared: these are consumer observations, not producer edits.
    f(&Context {
        defs: &defs,
        uses: &[3; 32],
        visits: std::cell::Cell::new(512),
        disable_logic: false,
        wrap_signed_overflow: true,
    });
}
fn unary(op: IrUnaryOp, ty: IrType) -> Instruction {
    Instruction::UnaryOp {
        dest: Value(1),
        op,
        src: v(0),
        ty,
    }
}
fn actual(op: IrUnaryOp, x: u64, width: usize) -> u64 {
    match op {
        IrUnaryOp::Popcount => u64::from(x.count_ones()),
        IrUnaryOp::Clz => u64::from(x.leading_zeros()) - (64 - width) as u64,
        IrUnaryOp::Ctz => u64::from(x.trailing_zeros()).min(width as u64),
        _ => unreachable!(),
    }
}
#[test]
fn byte_count_bounds_exhaust_all_words_and_partial_bit_facts() {
    for op in [IrUnaryOp::Popcount, IrUnaryOp::Clz, IrUnaryOp::Ctz] {
        context(&[unary(op, IrType::U8)], |cx| {
            for x in 0..256u64 {
                for known in 0..256u64 {
                    cx.visits.set(512);
                    let facts = Facts(vec![(v(0), 8, (!x & known), x & known)]);
                    let (lo, hi) = bounds(cx, v(1), IrType::U8, &facts).unwrap();
                    assert!(lo <= actual(op, x, 8) && actual(op, x, 8) <= hi);
                }
            }
        });
    }
}
#[test]
fn comparison_bounds_cover_all_scalar_carriers_and_predicates() {
    let predicates = [
        IrCmpOp::Eq,
        IrCmpOp::Ne,
        IrCmpOp::Ult,
        IrCmpOp::Ule,
        IrCmpOp::Ugt,
        IrCmpOp::Uge,
        IrCmpOp::Slt,
        IrCmpOp::Sle,
        IrCmpOp::Sgt,
        IrCmpOp::Sge,
    ];
    for ty in [
        IrType::U8,
        IrType::I8,
        IrType::U16,
        IrType::I16,
        IrType::U32,
        IrType::I32,
        IrType::U64,
        IrType::I64,
    ] {
        let width = ty.size() * 8;
        let mask = u64::MAX >> (64 - width);
        for kind in [IrUnaryOp::Popcount, IrUnaryOp::Clz, IrUnaryOp::Ctz] {
            context(&[unary(kind, ty)], |cx| {
                let facts = Facts(vec![(v(0), width, mask & !255, 0)]);
                for op in predicates {
                    for k in [0, 1, 7, 8, 9, 63, 64, 65, 127, 128, mask] {
                        for swapped in [false, true] {
                            cx.visits.set(512);
                            let c = constant(k, ty);
                            let (a, b) = if swapped { (c, v(1)) } else { (v(1), c) };
                            if let Some(result) = comparison(cx, op, a, b, ty, &facts) {
                                for x in 0..=255u64 {
                                    let n = actual(kind, x, width);
                                    assert_eq!(
                                        result,
                                        if swapped {
                                            compare(op, k, n, width)
                                        } else {
                                            compare(op, n, k, width)
                                        }
                                    );
                                }
                            }
                        }
                    }
                }
            });
        }
    }
}
#[test]
fn count_output_casts_preserve_full_width_source_facts() {
    for to_ty in [IrType::I8, IrType::U16, IrType::I32, IrType::U64] {
        let insts = [
            unary(IrUnaryOp::Popcount, IrType::U64),
            Instruction::Cast {
                dest: Value(2),
                src: v(1),
                from_ty: IrType::U64,
                to_ty,
            },
        ];
        context(&insts, |cx| {
            let facts = Facts(vec![(v(0), 64, u64::MAX ^ 255, 0)]);
            assert_eq!(
                comparison(cx, IrCmpOp::Ule, v(2), constant(8, to_ty), to_ty, &facts),
                Some(true)
            );
        });
    }
}
#[test]
fn population_count_zero_preimage_requires_matching_source_and_word() {
    let insts = [
        unary(IrUnaryOp::Popcount, IrType::U64),
        Instruction::Cast {
            dest: Value(2),
            src: v(1),
            from_ty: IrType::U64,
            to_ty: IrType::I32,
        },
    ];
    context(&insts, |cx| {
        for n in [0, 1, 2, 64] {
            let facts = Facts(vec![(v(2), 32, (!n) & 0xffffffff, n)]);
            assert_eq!(
                comparison(
                    cx,
                    IrCmpOp::Eq,
                    v(0),
                    constant(0, IrType::U64),
                    IrType::U64,
                    &facts
                ),
                Some(n == 0)
            );
            cx.visits.set(512);
            assert_eq!(
                comparison(
                    cx,
                    IrCmpOp::Ne,
                    constant(0, IrType::U64),
                    v(0),
                    IrType::U64,
                    &facts
                ),
                Some(n != 0)
            );
            cx.visits.set(512);
            assert_eq!(source_zero(cx, v(3), IrType::U64, &facts), None);
            assert_eq!(source_zero(cx, v(0), IrType::U32, &facts), None);
        }
    });
}
#[test]
fn nonzero_scans_contradictions_and_fp_casts_refuse() {
    for kind in [IrUnaryOp::ClzNonZero, IrUnaryOp::CtzNonZero] {
        context(&[unary(kind, IrType::U32)], |cx| {
            assert_eq!(bounds(cx, v(1), IrType::U32, &Facts(vec![])), None);
            assert!(bounds(cx, v(1), IrType::U32, &Facts(vec![(v(0), 32, 0, 1)])).is_some());
            assert_eq!(
                bounds(cx, v(1), IrType::U32, &Facts(vec![(v(0), 32, 1, 1)])),
                None
            );
            assert_eq!(
                source_zero(cx, v(0), IrType::U32, &Facts(vec![(v(1), 32, 0, 1)])),
                None
            );
        });
    }
    context(
        &[
            unary(IrUnaryOp::Popcount, IrType::U32),
            Instruction::Cast {
                dest: Value(2),
                src: v(1),
                from_ty: IrType::U32,
                to_ty: IrType::F32,
            },
        ],
        |cx| {
            assert_eq!(bounds(cx, v(2), IrType::F32, &Facts(vec![])), None);
        },
    );
}
#[test]
fn conditional_unsigned_bounds_validate_both_edges_and_operand_orders() {
    for op in [
        IrCmpOp::Ult,
        IrCmpOp::Ule,
        IrCmpOp::Ugt,
        IrCmpOp::Uge,
        IrCmpOp::Slt,
        IrCmpOp::Sge,
    ] {
        for k in [0, 1, 127, 128, 255] {
            for swapped in [false, true] {
                let c = constant(k, IrType::U8);
                let (lhs, rhs) = if swapped { (c, v(0)) } else { (v(0), c) };
                context(
                    &[Instruction::Cmp {
                        dest: Value(1),
                        op,
                        lhs,
                        rhs,
                        ty: IrType::U8,
                    }],
                    |cx| {
                        for truth in [false, true] {
                            cx.visits.set(512);
                            let mut facts = Facts(vec![]);
                            cx.facts(v(1), truth, &mut facts, 8);
                            for x in 0..256u64 {
                                let matches = if swapped {
                                    compare(op, k, x, 8)
                                } else {
                                    compare(op, x, k, 8)
                                };
                                if matches == truth {
                                    for &(input, _, zero, one) in &facts.0 {
                                        if input == v(0) {
                                            assert_eq!(x & zero, 0);
                                            assert_eq!(x & one, one);
                                        }
                                    }
                                }
                            }
                        }
                    },
                );
            }
        }
    }
}
#[test]
fn integrated_select_replaces_only_the_observation_and_keeps_shared_scan() {
    let insts = [
        unary(IrUnaryOp::Popcount, IrType::U32),
        Instruction::Cmp {
            dest: Value(2),
            op: IrCmpOp::Ult,
            lhs: v(0),
            rhs: constant(256, IrType::U32),
            ty: IrType::U32,
        },
        Instruction::Cmp {
            dest: Value(3),
            op: IrCmpOp::Ule,
            lhs: v(1),
            rhs: constant(8, IrType::U32),
            ty: IrType::U32,
        },
        Instruction::Select {
            dest: Value(4),
            cond: v(2),
            true_val: v(3),
            false_val: constant(1, IrType::I32),
            ty: IrType::I32,
        },
    ];
    context(&insts, |cx| {
        let before = format!("{:?}", cx.defs);
        let result =
            super::super::select_facts::fold(&insts[3], cx, &Facts(vec![]), Value(5)).unwrap();
        assert!(
            matches!(result.as_slice(), [Instruction::Copy {dest: Value(4), src}]
            if *src == constant(1, IrType::I32))
        );
        assert_eq!(before, format!("{:?}", cx.defs));
    });
}

#[test]
fn frontend_count_result_carrier_is_not_the_input_word_width() {
    context(&[unary(IrUnaryOp::Popcount, IrType::U64)], |cx| {
        let facts = Facts(vec![(v(0), 64, u64::MAX ^ 255, 0)]);
        assert_eq!(
            comparison(
                cx,
                IrCmpOp::Sle,
                v(1),
                constant(8, IrType::I32),
                IrType::I32,
                &facts
            ),
            Some(true)
        );
        let facts = Facts(vec![(v(1), 32, 0xfffffffe, 1)]);
        assert_eq!(source_zero(cx, v(0), IrType::U64, &facts), Some(false));
    });
}

#[test]
fn private_exact_observations_bridge_word_and_result_types() {
    for word in [IrType::U8, IrType::U16, IrType::U32, IrType::U64] {
        let width = word.size() * 8;
        for kind in [IrUnaryOp::Popcount, IrUnaryOp::Clz, IrUnaryOp::Ctz] {
            context(&[unary(kind, word)], |shared| {
                let private = Context {
                    uses: &[1; 32],
                    defs: shared.defs,
                    visits: std::cell::Cell::new(512),
                    disable_logic: false,
                    wrap_signed_overflow: true,
                };
                for op in [IrCmpOp::Eq, IrCmpOp::Ne] {
                    for k in [0, width as u64] {
                        private.visits.set(512);
                        let inst = Instruction::Cmp {
                            dest: Value(2),
                            op,
                            lhs: v(1),
                            rhs: constant(k, IrType::I32),
                            ty: IrType::I32,
                        };
                        assert!(fold(&inst, shared).is_none());
                        let result = fold(&inst, &private);
                        if kind != IrUnaryOp::Popcount && k == 0 {
                            assert!(result.is_none());
                            continue;
                        }
                        let result = result.unwrap();
                        let [
                            Instruction::Cmp {
                                lhs,
                                rhs,
                                ty,
                                op: got,
                                ..
                            },
                        ] = result.as_slice()
                        else {
                            panic!("unexpected replacement")
                        };
                        assert_eq!((*lhs, *ty, *got), (v(0), word, op));
                        let wanted = const_in_ring(*rhs, width).unwrap();
                        for x in (0..256).chain([u64::MAX >> (64 - width)]) {
                            assert_eq!(
                                compare(op, actual(kind, x, width), k, 32),
                                compare(op, x, wanted, width)
                            );
                        }
                    }
                }
            });
        }
    }
}
#[test]
fn exhausted_budget_and_copy_cycles_fail_closed() {
    let insts = [
        Instruction::Copy {
            dest: Value(1),
            src: v(2),
        },
        Instruction::Copy {
            dest: Value(2),
            src: v(1),
        },
    ];
    context(&insts, |cx| {
        assert_eq!(bounds(cx, v(1), IrType::U64, &Facts(vec![])), None);
    });
    context(&[unary(IrUnaryOp::Popcount, IrType::U64)], |cx| {
        cx.visits.set(0);
        assert_eq!(bounds(cx, v(1), IrType::I32, &Facts(vec![])), None);
    });
}

#[test]
fn terminal_source_observations_require_real_source_type_and_identity() {
    for word in [IrType::U32, IrType::U64] {
        let insts = [
            Instruction::ParamRef {
                dest: Value(0),
                param_idx: 0,
                ty: word,
            },
            unary(IrUnaryOp::Popcount, word),
        ];
        context(&insts, |cx| {
            for n in [0, 1, 2, 64] {
                cx.visits.set(512);
                assert_eq!(
                    branch(v(0), cx, &Facts(vec![(v(1), 32, (!n) & 0xffffffff, n)]), 8),
                    Some(n != 0)
                );
            }
            assert_eq!(
                branch(v(3), cx, &Facts(vec![(v(1), 32, 0xfffffffe, 1)]), 8),
                None
            );
        });
    }
    context(
        &[
            Instruction::ParamRef {
                dest: Value(0),
                param_idx: 0,
                ty: IrType::U64,
            },
            unary(IrUnaryOp::Popcount, IrType::U32),
        ],
        |cx| {
            assert_eq!(
                branch(v(0), cx, &Facts(vec![(v(1), 32, 0xffffffff, 0)]), 8),
                None
            );
        },
    );
}

#[test]
fn terminal_rewrite_keeps_edges_and_refuses_joins_or_identical_successors() {
    use crate::ir::reexports::{BasicBlock, BlockId, Terminator};
    let block = |n, instructions, terminator| BasicBlock {
        label: BlockId(n),
        instructions,
        source_spans: vec![],
        source_inline_ids: Vec::new(),
        terminator,
    };
    for mode in 0..3 {
        let mut f = IrFunction::new("count_edge".into(), IrType::I32, vec![], false);
        f.blocks = vec![
            block(
                0,
                vec![
                    Instruction::ParamRef {
                        dest: Value(0),
                        param_idx: 0,
                        ty: IrType::U64,
                    },
                    unary(IrUnaryOp::Popcount, IrType::U64),
                    Instruction::Cmp {
                        dest: Value(2),
                        op: IrCmpOp::Eq,
                        lhs: v(1),
                        rhs: constant(1, IrType::I32),
                        ty: IrType::I32,
                    },
                ],
                Terminator::CondBranch {
                    cond: v(2),
                    true_label: BlockId(1),
                    false_label: BlockId(if mode == 1 {
                        4
                    } else if mode == 2 {
                        1
                    } else {
                        2
                    }),
                },
            ),
            block(
                1,
                vec![],
                Terminator::CondBranch {
                    cond: v(0),
                    true_label: BlockId(2),
                    false_label: BlockId(3),
                },
            ),
            block(
                2,
                vec![],
                Terminator::Return(Some(constant(0, IrType::I32))),
            ),
            block(
                3,
                vec![],
                Terminator::Return(Some(constant(u32::MAX as u64, IrType::I32))),
            ),
        ];
        if mode == 1 {
            f.blocks
                .push(block(4, vec![], Terminator::Branch(BlockId(1))));
        }
        let changes = super::super::run(&mut f);
        let Terminator::CondBranch {
            cond,
            true_label,
            false_label,
        } = &f.blocks[1].terminator
        else {
            panic!("edges changed before CFG cleanup")
        };
        assert_eq!((*true_label, *false_label), (BlockId(2), BlockId(3)));
        if mode == 0 {
            assert_eq!(*cond, constant(1, IrType::I32));
            assert!(changes > 0);
        } else {
            assert_eq!(*cond, v(0));
        }
    }
}

/// What the scan computes for a word it is defined on.
fn counted(op: IrUnaryOp, x: u64, width: usize) -> u64 {
    match op {
        IrUnaryOp::ClzNonZero => actual(IrUnaryOp::Clz, x, width),
        IrUnaryOp::CtzNonZero => actual(IrUnaryOp::Ctz, x, width),
        _ => actual(op, x, width),
    }
}

/// Every fact about a byte (3^8 of them: each bit known zero, known one or
/// unknown) under every scan. Where `exact` answers, every word the fact
/// allows has that count; where it does not, two of them differ, or the scan
/// is undefined at zero and no one bit is known (the contract is not a
/// fact).
#[test]
fn an_exact_count_is_the_count_of_every_word_the_fact_allows() {
    for op in [
        IrUnaryOp::Popcount,
        IrUnaryOp::Clz,
        IrUnaryOp::Ctz,
        IrUnaryOp::ClzNonZero,
        IrUnaryOp::CtzNonZero,
    ] {
        let scan = unary(op, IrType::U8);
        context(std::slice::from_ref(&scan), |cx| {
            let (mut answered, mut asked) = (0, 0);
            for known in 0..256u64 {
                // Every subset of `known` as the bits known to be one.
                let mut one = known;
                loop {
                    cx.visits.set(512);
                    asked += 1;
                    let facts = Facts(vec![(v(0), 8, known & !one, one)]);
                    let allowed: Vec<u64> = (0..256).filter(|x| x & known == one).collect();
                    let nonzero_scan = matches!(op, IrUnaryOp::ClzNonZero | IrUnaryOp::CtzNonZero);
                    let first = counted(op, allowed[0], 8);
                    let constant_count = allowed.iter().all(|&x| counted(op, x, 8) == first);
                    match exact(&scan, cx, &facts) {
                        Some(insts) => {
                            answered += 1;
                            assert!(
                                matches!(insts.as_slice(), [Instruction::Copy { dest: Value(1), src }]
                                    if *src == constant(first, IrType::U8)),
                                "{op:?} known {known:#x} one {one:#x}: {insts:?}"
                            );
                            assert!(constant_count, "{op:?} known {known:#x} one {one:#x}");
                            assert!(!nonzero_scan || one != 0);
                        }
                        None => assert!(
                            !constant_count || (nonzero_scan && one == 0),
                            "{op:?} known {known:#x} one {one:#x}: a constant count kept as a scan"
                        ),
                    }
                    if one == 0 {
                        break;
                    }
                    one = (one - 1) & known;
                }
            }
            assert_eq!(asked, 6561);
            assert!(answered > 0);
        });
    }
}

/// The spellings a program writes: `ctz(x | 1)`, `clz(x | MSB)`,
/// `ctz(x << 3 | 8)`. And the one the front end writes for a zero-defined
/// byte scan, `ctz(x | 0x100)`, which is not a constant.
#[test]
fn an_exact_count_reads_the_structure_of_its_operand() {
    let or = |dest: u32, lhs: Operand, k: u64, ty: IrType| Instruction::BinOp {
        dest: Value(dest),
        op: IrBinOp::Or,
        lhs,
        rhs: constant(k, ty),
        ty,
    };
    let scan = |dest: u32, op: IrUnaryOp, src: u32, ty: IrType| Instruction::UnaryOp {
        dest: Value(dest),
        op,
        src: v(src),
        ty,
    };
    let folds_to = |insts: &[Instruction], want: Option<u64>| {
        context(insts, |cx| {
            let last = insts.last().unwrap();
            let got = exact(last, cx, &Facts(vec![]));
            match want {
                Some(n) => {
                    let ty = last.result_type().unwrap();
                    assert!(
                        matches!(got.as_deref(), Some([Instruction::Copy { src, .. }])
                            if *src == constant(n, ty)),
                        "{insts:?}: {got:?}"
                    );
                }
                None => assert!(got.is_none(), "{insts:?}: {got:?}"),
            }
        });
    };
    for ty in [IrType::U32, IrType::U64] {
        let msb = 1u64 << (ty.size() * 8 - 1);
        for op in [IrUnaryOp::Ctz, IrUnaryOp::CtzNonZero] {
            folds_to(&[or(1, v(0), 1, ty), scan(2, op, 1, ty)], Some(0));
            folds_to(&[or(1, v(0), 0x100, ty), scan(2, op, 1, ty)], None);
            folds_to(
                &[
                    Instruction::BinOp {
                        dest: Value(1),
                        op: IrBinOp::Shl,
                        lhs: v(0),
                        rhs: constant(3, ty),
                        ty,
                    },
                    or(2, v(1), 8, ty),
                    scan(3, op, 2, ty),
                ],
                Some(3),
            );
            folds_to(&[scan(1, op, 0, ty)], None);
        }
        for op in [IrUnaryOp::Clz, IrUnaryOp::ClzNonZero] {
            folds_to(&[or(1, v(0), msb, ty), scan(2, op, 1, ty)], Some(0));
            folds_to(&[or(1, v(0), 1, ty), scan(2, op, 1, ty)], None);
        }
        folds_to(
            &[or(1, v(0), 1, ty), scan(2, IrUnaryOp::Popcount, 1, ty)],
            None,
        );
    }
    // Through the conversions C puts in front of a scan: `ctz((int)(x | 1))`
    // (what `__builtin_ffs(x | 1)` scans), a widening and a narrowing.
    let cast = |dest: u32, src: u32, from_ty: IrType, to_ty: IrType| Instruction::Cast {
        dest: Value(dest),
        src: v(src),
        from_ty,
        to_ty,
    };
    for (from, to, bit, want) in [
        (IrType::U32, IrType::I32, 1, Some(0)),
        (IrType::U32, IrType::U64, 4, Some(2)),
        (IrType::I32, IrType::I64, 4, Some(2)),
        (IrType::U64, IrType::U32, 8, Some(3)),
        (IrType::U64, IrType::U32, 1 << 40, None),
    ] {
        let shift = want.unwrap_or(0);
        folds_to(
            &[
                Instruction::BinOp {
                    dest: Value(1),
                    op: IrBinOp::Shl,
                    lhs: v(0),
                    rhs: constant(shift, from),
                    ty: from,
                },
                or(2, v(1), bit, from),
                cast(3, 2, from, to),
                scan(4, IrUnaryOp::Ctz, 3, to),
            ],
            want,
        );
    }
    // A leading count across a widening: `clz((unsigned long)(unsigned char)x
    // | 0x80)` is 56, and across the sign extension of a negative value 0.
    folds_to(
        &[
            or(1, v(0), 0x80, IrType::U8),
            cast(2, 1, IrType::U8, IrType::U64),
            scan(3, IrUnaryOp::Clz, 2, IrType::U64),
        ],
        Some(56),
    );
    folds_to(
        &[
            or(1, v(0), 0x80, IrType::I8),
            cast(2, 1, IrType::I8, IrType::I64),
            scan(3, IrUnaryOp::Clz, 2, IrType::I64),
        ],
        Some(0),
    );
    // Not a count.
    folds_to(
        &[Instruction::UnaryOp {
            dest: Value(1),
            op: IrUnaryOp::Neg,
            src: constant(4, IrType::I32),
            ty: IrType::I32,
        }],
        None,
    );
}

#[test]
fn clz_threshold_and_exact_shift_folds_match_all_byte_values() {
    let preds = [
        IrCmpOp::Ult,
        IrCmpOp::Ule,
        IrCmpOp::Ugt,
        IrCmpOp::Uge,
        IrCmpOp::Slt,
        IrCmpOp::Sle,
        IrCmpOp::Sgt,
        IrCmpOp::Sge,
    ];
    // 1. Exhaustive 8-bit truth table for `clz(x) <pred> k` (`k in 1..=8`).
    for pred in preds {
        for k in 1..=8u64 {
            let mut defs = vec![None; 8];
            defs[1] = Some(Instruction::UnaryOp {
                dest: Value(1),
                op: IrUnaryOp::Clz,
                src: v(0),
                ty: IrType::U8,
            });
            defs[2] = Some(Instruction::Cast {
                dest: Value(2),
                src: v(1),
                from_ty: IrType::U8,
                to_ty: IrType::I32,
            });
            let uses = [1u32; 8];
            let cx = Context {
                defs: &defs,
                uses: &uses,
                visits: std::cell::Cell::new(512),
                disable_logic: false,
                wrap_signed_overflow: true,
            };
            let cmp_inst = Instruction::Cmp {
                dest: Value(3),
                op: pred,
                lhs: v(2),
                rhs: constant(k, IrType::I32),
                ty: IrType::I32,
            };
            let folded = fold_with_facts(&cmp_inst, &cx, &Facts(vec![]));
            if k == 8
                && matches!(
                    pred,
                    IrCmpOp::Ule | IrCmpOp::Sle | IrCmpOp::Ugt | IrCmpOp::Sgt
                )
            {
                assert!(
                    folded.is_none(),
                    "tautological bound handled by comparison()"
                );
                continue;
            }
            let Some(
                [
                    Instruction::Cmp {
                        op: got_op,
                        lhs: got_lhs,
                        rhs: got_rhs,
                        ty: IrType::U8,
                        ..
                    },
                ],
            ) = folded.as_deref()
            else {
                panic!("expected Clz threshold fold for {pred:?} {k}");
            };
            assert_eq!(*got_lhs, v(0));
            let bound = const_in_ring(*got_rhs, 8).expect("const bound");
            for x in 0..256u64 {
                let clz_x = actual(IrUnaryOp::Clz, x, 8);
                let want = compare(pred, clz_x, k, 32);
                let got = compare(*got_op, x, bound, 8);
                assert_eq!(got, want, "pred={pred:?} k={k} x={x:#x}");
            }
        }
    }

    // 2. `(x >> ctz(x)) != 0` -> `x != 0` and `(x << clz(x)) == 0` -> `x == 0`.
    for (shift_op, scan_op, cmp_op) in [
        (IrBinOp::LShr, IrUnaryOp::CtzNonZero, IrCmpOp::Ne),
        (IrBinOp::Shl, IrUnaryOp::Clz, IrCmpOp::Eq),
    ] {
        let mut defs = vec![None; 8];
        defs[1] = Some(Instruction::UnaryOp {
            dest: Value(1),
            op: scan_op,
            src: v(0),
            ty: IrType::U32,
        });
        defs[2] = Some(Instruction::BinOp {
            dest: Value(2),
            op: shift_op,
            lhs: v(0),
            rhs: v(1),
            ty: IrType::U32,
        });
        let uses = [2, 1, 1, 0, 0, 0, 0, 0];
        let cx = Context {
            defs: &defs,
            uses: &uses,
            visits: std::cell::Cell::new(512),
            disable_logic: false,
            wrap_signed_overflow: true,
        };
        let inst = Instruction::Cmp {
            dest: Value(3),
            op: cmp_op,
            lhs: v(2),
            rhs: constant(0, IrType::U32),
            ty: IrType::U32,
        };
        let out = fold(&inst, &cx).expect("exact shift zero cmp fold");
        assert!(matches!(
            out.as_slice(),
            [Instruction::Cmp {
                op,
                lhs,
                rhs,
                ty: IrType::U32,
                ..
            }] if *op == cmp_op && *lhs == v(0) && *rhs == constant(0, IrType::U32)
        ));
    }
}
