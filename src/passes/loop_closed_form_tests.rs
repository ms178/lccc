use super::*;
use crate::ir::reexports::BasicBlock;

#[test]
fn exit_k_math_covers_unsigned_signed_and_wrapping_refusals() {
    // `for (u32 i = 0; i < 134217728; ++i)` -> 134217728 back-edges.
    assert_eq!(
        compute_first_exit_k(IrCmpOp::Ult, 32, 0, 1, 134_217_728),
        Some(134_217_728)
    );
    // Rotated `do { ++r11; } while ((u32)r11 < 134217728)` -> v0=1, 134217727 back-edges.
    assert_eq!(
        compute_first_exit_k(IrCmpOp::Ult, 32, 1, 1, 134_217_728),
        Some(134_217_727)
    );
    // `for (u8 i = 0; i <= 255; ++i)` never exits (wraps u8).
    assert_eq!(compute_first_exit_k(IrCmpOp::Ule, 8, 0, 1, 255), None);
    // `for (u32 i = 0; i != 10; i += 4)` wraps instead of hitting 10 -> refuse.
    assert_eq!(compute_first_exit_k(IrCmpOp::Ne, 32, 0, 4, 10), None);
    // `for (u32 i = 0; i != 12; i += 4)` -> 3 steps.
    assert_eq!(compute_first_exit_k(IrCmpOp::Ne, 32, 0, 4, 12), Some(3));
    // Signed countdown `for (i32 i = 10; i > -5; i -= 3)` -> dist=15, k=5.
    assert_eq!(
        compute_first_exit_k(
            IrCmpOp::Sgt,
            32,
            10,
            (-3i32 as u32) as u64,
            (-5i32 as u32) as u64
        ),
        Some(5)
    );
}

#[test]
fn collapses_rotated_trunc_compare_counting_loop() {
    let mk_block = |id: u32, insts: Vec<Instruction>, term: Terminator| BasicBlock {
        label: BlockId(id),
        instructions: insts,
        terminator: term,
        source_spans: Vec::new(),
        source_inline_ids: Vec::new(),
    };
    let mut func = IrFunction::new("f".to_string(), IrType::U64, vec![], false);
    let b0 = mk_block(0, vec![], Terminator::Branch(BlockId(1)));
    let b1 = mk_block(
        1,
        vec![
            Instruction::Phi {
                dest: Value(0),
                ty: IrType::U64,
                incoming: vec![
                    (Operand::Const(IrConst::I64(0)), BlockId(0)),
                    (Operand::Value(Value(1)), BlockId(1)),
                ],
            },
            Instruction::BinOp {
                dest: Value(1),
                op: IrBinOp::Add,
                lhs: Operand::Value(Value(0)),
                rhs: Operand::Const(IrConst::I64(1)),
                ty: IrType::U64,
            },
            Instruction::Cast {
                dest: Value(2),
                src: Operand::Value(Value(1)),
                from_ty: IrType::U64,
                to_ty: IrType::U32,
            },
            Instruction::Cmp {
                dest: Value(3),
                op: IrCmpOp::Ult,
                lhs: Operand::Value(Value(2)),
                rhs: Operand::Const(IrConst::from_i64(134_217_728, IrType::U32)),
                ty: IrType::U32,
            },
        ],
        Terminator::CondBranch {
            cond: Operand::Value(Value(3)),
            true_label: BlockId(1),
            false_label: BlockId(2),
        },
    );
    let b2 = mk_block(
        2,
        vec![],
        Terminator::Return(Some(Operand::Value(Value(1)))),
    );

    func.blocks = vec![b0, b1, b2];
    func.next_value_id = 4;

    assert_eq!(run_function(&mut func), 1);
    assert!(matches!(
        func.blocks[0].terminator,
        Terminator::Branch(BlockId(2))
    ));
    assert!(matches!(
        func.blocks[0].instructions.as_slice(),
        [Instruction::Copy {
            dest: Value(4),
            src: Operand::Const(IrConst::I64(134_217_728)),
        }]
    ));
    assert!(matches!(
        func.blocks[2].terminator,
        Terminator::Return(Some(Operand::Value(Value(4))))
    ));
}

#[test]
fn equality_exit_is_exact_for_every_byte_start_step_and_bound() {
    // Independent orbit oracle: visit at most the 256 states, recording the
    // FIRST visit, including the zero-step and unreachable-residue cases.
    for start in 0..256u64 {
        for step in 0..256u64 {
            let mut first = [None; 256];
            let mut value = start;
            for k in 0..256 {
                if first[value as usize].is_some() {
                    break;
                }
                first[value as usize] = Some(k);
                value = (value + step) & 255;
            }
            for bound in 0..256u64 {
                assert_eq!(
                    compute_first_exit_k(IrCmpOp::Ne, 8, start, step, bound),
                    first[bound as usize],
                    "start={start} step={step} bound={bound}",
                );
            }
        }
    }
}

fn signed(value: u64, bits: u32) -> i64 {
    ((value << (64 - bits)) as i64) >> (64 - bits)
}

fn compare(op: IrCmpOp, bits: u32, a: u64, b: u64) -> bool {
    let mask = u64::MAX >> (64 - bits);
    let (a, b) = (a & mask, b & mask);
    match op {
        IrCmpOp::Eq => a == b,
        IrCmpOp::Ne => a != b,
        IrCmpOp::Ult => a < b,
        IrCmpOp::Ule => a <= b,
        IrCmpOp::Ugt => a > b,
        IrCmpOp::Uge => a >= b,
        IrCmpOp::Slt => signed(a, bits) < signed(b, bits),
        IrCmpOp::Sle => signed(a, bits) <= signed(b, bits),
        IrCmpOp::Sgt => signed(a, bits) > signed(b, bits),
        IrCmpOp::Sge => signed(a, bits) >= signed(b, bits),
    }
}

#[test]
fn every_accepted_ordered_exit_is_the_first_exit_in_a_small_ring() {
    for op in [
        IrCmpOp::Eq,
        IrCmpOp::Ult,
        IrCmpOp::Ule,
        IrCmpOp::Ugt,
        IrCmpOp::Uge,
        IrCmpOp::Slt,
        IrCmpOp::Sle,
        IrCmpOp::Sgt,
        IrCmpOp::Sge,
    ] {
        for start in 0..16 {
            for step in 0..16 {
                for bound in 0..16 {
                    if let Some(k) = compute_first_exit_k(op, 4, start, step, bound) {
                        let first =
                            (0..16).find(|n| !compare(op, 4, (start + n * step) & 15, bound));
                        assert_eq!(Some(k), first, "{op:?} {start} {step} {bound}");
                    }
                }
            }
        }
    }
}

#[test]
fn full_width_equality_never_overflows_the_trip_count_arithmetic() {
    for bits in [8, 16, 32, 64] {
        let mask = u64::MAX >> (64 - bits);
        for step in [1, 3, 5, 6, 16, 127, 128, mask - 1, mask] {
            let period_mask = mask >> step.trailing_zeros();
            for start in [0, 1, mask / 2, mask] {
                for k in [0, 1, period_mask / 2, period_mask - 1, period_mask] {
                    let bound = start.wrapping_add(step.wrapping_mul(k)) & mask;
                    assert_eq!(
                        compute_first_exit_k(IrCmpOp::Ne, bits, start, step, bound),
                        Some(k),
                        "bits={bits} start={start} step={step} k={k}"
                    );
                }
            }
        }
    }
    assert_eq!(
        compute_first_exit_k(IrCmpOp::Ne, 64, 0, 3, 1),
        Some(0xaaaa_aaaa_aaaa_aaab)
    );
    assert_eq!(compute_first_exit_k(IrCmpOp::Ne, 64, 0, 6, 1), None);
    assert_eq!(
        compute_first_exit_k(IrCmpOp::Ne, 64, 0, 1, u64::MAX),
        Some(u64::MAX)
    );
}

fn v(id: u32) -> Operand {
    Operand::Value(Value(id))
}
fn c(n: u64, ty: IrType) -> Operand {
    Operand::Const(IrConst::from_i64(n as i64, ty))
}
fn block(label: u32, instructions: Vec<Instruction>, terminator: Terminator) -> BasicBlock {
    BasicBlock {
        label: BlockId(label),
        source_spans: vec![Span::dummy(); instructions.len()],
        source_inline_ids: vec![],
        instructions,
        terminator,
    }
}

// Two affine recurrences, a parameter seed, an exit Phi and a truncated live
// out. Both the IV and the accumulator are used outside the removed loop.
fn counting_loop(rotated: bool, start: u64, step: u64, bound: u64, op: IrCmpOp) -> IrFunction {
    let ty = IrType::U32;
    let latch = if rotated { 1 } else { 2 };
    let mut header = vec![
        Instruction::Phi {
            dest: Value(0),
            ty,
            incoming: vec![(c(start, ty), BlockId(0)), (v(1), BlockId(latch))],
        },
        Instruction::Phi {
            dest: Value(2),
            ty,
            incoming: vec![(v(500), BlockId(0)), (v(3), BlockId(latch))],
        },
    ];
    let updates = vec![
        Instruction::BinOp {
            dest: Value(1),
            op: IrBinOp::Add,
            lhs: v(0),
            rhs: c(step, ty),
            ty,
        },
        Instruction::BinOp {
            dest: Value(3),
            op: IrBinOp::Sub,
            lhs: v(2),
            rhs: c(7, ty),
            ty,
        },
    ];
    if rotated {
        header.extend(updates.clone());
    }
    header.push(Instruction::Cmp {
        dest: Value(4),
        op,
        lhs: v(if rotated { 1 } else { 0 }),
        rhs: c(bound, ty),
        ty,
    });
    let mut f = IrFunction::new("count".into(), IrType::U8, vec![], false);
    f.blocks = vec![
        block(
            0,
            vec![Instruction::ParamRef {
                dest: Value(500),
                param_idx: 0,
                ty,
            }],
            Terminator::Branch(BlockId(1)),
        ),
        block(
            1,
            header,
            Terminator::CondBranch {
                cond: v(4),
                true_label: BlockId(latch),
                false_label: BlockId(3),
            },
        ),
    ];
    if !rotated {
        f.blocks
            .push(block(2, updates, Terminator::Branch(BlockId(1))));
    }
    f.blocks.push(block(
        3,
        vec![
            Instruction::Phi {
                dest: Value(5),
                ty,
                incoming: vec![(v(if rotated { 3 } else { 2 }), BlockId(1))],
            },
            Instruction::BinOp {
                dest: Value(6),
                op: IrBinOp::Add,
                lhs: v(5),
                rhs: v(if rotated { 1 } else { 0 }),
                ty,
            },
            Instruction::Cast {
                dest: Value(7),
                src: v(6),
                from_ty: ty,
                to_ty: IrType::U8,
            },
        ],
        Terminator::Return(Some(v(7))),
    ));
    f.next_value_id = 501;
    f.next_label = 4;
    f
}

fn verify(f: &IrFunction) {
    let mut errors = vec![];
    crate::passes::verify::verify_function(f, "closed-form-audit", &mut errors);
    assert!(errors.is_empty(), "{errors:?}");
}

fn evaluate(f: &IrFunction, input: u64) -> u64 {
    let mut values = vec![0; f.sound_next_value_id() as usize];
    let get = |values: &[u64], op: Operand| match op {
        Operand::Value(v) => values[v.0 as usize],
        Operand::Const(c) => c.to_i64().unwrap() as u64,
    };
    let mut label = f.blocks[0].label;
    let mut predecessor = label;
    for _ in 0..2048 {
        let b = f.blocks.iter().find(|b| b.label == label).unwrap();
        let phi_values: Vec<_> = b
            .instructions
            .iter()
            .filter_map(|inst| {
                if let Instruction::Phi { dest, incoming, .. } = inst {
                    Some((
                        *dest,
                        get(
                            &values,
                            incoming
                                .iter()
                                .find(|(_, from)| *from == predecessor)
                                .unwrap()
                                .0,
                        ),
                    ))
                } else {
                    None
                }
            })
            .collect();
        for (dest, result) in phi_values {
            values[dest.0 as usize] = result;
        }
        for inst in &b.instructions {
            let result = match inst {
                Instruction::Phi { .. } => continue,
                Instruction::ParamRef { .. } => input,
                Instruction::Copy { src, .. } => get(&values, *src),
                Instruction::BinOp {
                    op, lhs, rhs, ty, ..
                } => {
                    let (a, b) = (get(&values, *lhs), get(&values, *rhs));
                    let result = match op {
                        IrBinOp::Add => a.wrapping_add(b),
                        IrBinOp::Sub => a.wrapping_sub(b),
                        _ => panic!("unexpected {op:?}"),
                    };
                    result & (u64::MAX >> (64 - ty.size() * 8))
                }
                Instruction::Cast {
                    src,
                    from_ty,
                    to_ty,
                    ..
                } => {
                    let a = get(&values, *src);
                    let result = if from_ty.is_signed() && from_ty.size() < to_ty.size() {
                        signed(a, (from_ty.size() * 8) as u32) as u64
                    } else {
                        a
                    };
                    result & (u64::MAX >> (64 - to_ty.size() * 8))
                }
                Instruction::Cmp {
                    op, lhs, rhs, ty, ..
                } => u64::from(compare(
                    *op,
                    (ty.size() * 8) as u32,
                    get(&values, *lhs),
                    get(&values, *rhs),
                )),
                _ => panic!("unexpected {inst:?}"),
            };
            values[inst.dest().unwrap().0 as usize] = result;
        }
        predecessor = label;
        label = match b.terminator {
            Terminator::Branch(to) => to,
            Terminator::CondBranch {
                cond,
                true_label,
                false_label,
            } => {
                if get(&values, cond) != 0 {
                    true_label
                } else {
                    false_label
                }
            }
            Terminator::Return(Some(op)) => return get(&values, op),
            ref other => panic!("unexpected {other:?}"),
        };
    }
    panic!("reference loop failed to terminate")
}

#[test]
fn both_loop_shapes_preserve_liveouts_phi_edges_spans_and_fresh_ids() {
    for rotated in [false, true] {
        for (start, step, bound, op) in [
            (0, 1, 9, IrCmpOp::Ult),
            (0, 1, 0, IrCmpOp::Ult),
            (0xffff_fff9, 3, 8, IrCmpOp::Ne),
            (4, 0xffff_fffe, 0xffff_fffc, IrCmpOp::Ne),
            (6, 0xffff_fffd, 0xffff_fffa, IrCmpOp::Ne),
            (9, 0xffff_fffe, 0xffff_fffb, IrCmpOp::Sgt),
            (4, 1, 4, IrCmpOp::Eq),
        ] {
            for swapped in [false, true] {
                for inverted in [false, true] {
                    let mut original = counting_loop(rotated, start, step, bound, op);
                    if let Instruction::Cmp { op, lhs, rhs, .. } =
                        original.blocks[1].instructions.last_mut().unwrap()
                    {
                        if swapped {
                            std::mem::swap(lhs, rhs);
                            *op = swap_cmp(*op);
                        }
                        if inverted {
                            *op = negate_cmp(*op);
                        }
                    }
                    if inverted {
                        if let Terminator::CondBranch {
                            true_label,
                            false_label,
                            ..
                        } = &mut original.blocks[1].terminator
                        {
                            std::mem::swap(true_label, false_label);
                        }
                    }
                    verify(&original);
                    let mut reduced = original.clone();
                    reduced.next_value_id = 2; // A stale allocator watermark must not reuse v500.
                    assert_eq!(
                        run_function(&mut reduced),
                        1,
                        "{rotated} {start} {step} {bound} {op:?}"
                    );
                    verify(&reduced);
                    assert!(reduced.next_value_id > 500);
                    for input in [0, 1, 127, 255, 0x7fff_ffff, 0xffff_ffff] {
                        assert_eq!(evaluate(&reduced, input), evaluate(&original, input));
                    }
                    assert_eq!(run_function(&mut reduced), 0, "the bypass must be stable");
                }
            }
        }
    }
}

fn refuses(mut f: IrFunction) {
    let before = format!("{f:?}");
    assert_eq!(run_function(&mut f), 0);
    assert_eq!(
        format!("{f:?}"),
        before,
        "a failed proof must not partially edit IR"
    );
}

#[test]
fn unreachable_bounds_non_affine_recurrences_and_extra_liveouts_are_refused() {
    for rotated in [false, true] {
        refuses(counting_loop(rotated, 0, 6, 3, IrCmpOp::Ne));
        refuses(counting_loop(rotated, 0, 0, 3, IrCmpOp::Ne));
        refuses(counting_loop(rotated, 0, 1, 0xffff_ffff, IrCmpOp::Ule));
        let mut nonlinear = counting_loop(rotated, 0, 1, 9, IrCmpOp::Ult);
        let latch = if rotated { 1 } else { 2 };
        for inst in &mut nonlinear.blocks[latch].instructions {
            if let Instruction::BinOp {
                dest: Value(3),
                lhs,
                ..
            } = inst
            {
                *lhs = v(0);
            }
        }
        refuses(nonlinear);
        let mut condition_liveout = counting_loop(rotated, 0, 1, 9, IrCmpOp::Ult);
        condition_liveout.blocks.last_mut().unwrap().terminator = Terminator::Return(Some(v(4)));
        refuses(condition_liveout);
    }
}

#[test]
fn calls_volatile_operations_and_other_memory_accesses_are_not_discarded() {
    use crate::common::types::AddressSpace;
    use crate::ir::reexports::CallInfo;
    let effects = vec![
        Instruction::Call {
            func: "touch".into(),
            info: CallInfo::default(),
        },
        Instruction::Load {
            dest: Value(20),
            ptr: Value(500),
            ty: IrType::U32,
            seg_override: AddressSpace::Default,
            volatile: false,
        },
        Instruction::Load {
            dest: Value(20),
            ptr: Value(500),
            ty: IrType::U32,
            seg_override: AddressSpace::Default,
            volatile: true,
        },
        Instruction::Store {
            val: v(2),
            ptr: Value(500),
            ty: IrType::U32,
            seg_override: AddressSpace::Default,
            volatile: false,
        },
        Instruction::Store {
            val: v(2),
            ptr: Value(500),
            ty: IrType::U32,
            seg_override: AddressSpace::Default,
            volatile: true,
        },
        Instruction::InlineAsm {
            template: String::new(),
            outputs: vec![],
            inputs: vec![],
            clobbers: vec!["memory".into()],
            operand_types: vec![],
            goto_labels: vec![],
            input_symbols: vec![],
            seg_overrides: vec![],
        },
    ];
    for rotated in [false, true] {
        for effect in &effects {
            let mut f = counting_loop(rotated, 0, 1, 9, IrCmpOp::Ult);
            f.blocks[1].instructions.push(effect.clone());
            f.blocks[1].source_spans.push(Span::dummy());
            refuses(f);
        }
    }
}

#[test]
fn rotated_full_u64_orbit_has_two_to_64_steps_not_zero_backedges() {
    let mut f = counting_loop(true, 0, 1, 0, IrCmpOp::Ne);
    // This rotated recurrence runs 2^64 times: K is u64::MAX, but a live
    // next-value needs K + 1 steps. That addition must stay in u128.
    for b in &mut f.blocks {
        for inst in &mut b.instructions {
            match inst {
                Instruction::Phi { ty, .. }
                | Instruction::BinOp { ty, .. }
                | Instruction::Cmp { ty, .. }
                | Instruction::ParamRef { ty, .. } => *ty = IrType::U64,
                Instruction::Cast { from_ty, .. } => *from_ty = IrType::U64,
                _ => {}
            }
        }
    }
    verify(&f);
    assert_eq!(run_function(&mut f), 1);
    verify(&f);
    // The IV returns to zero and the accumulator's total delta is zero
    // modulo 2^64. The exit then truncates the seed to a byte.
    for input in [0, 1, 255, 256, u64::MAX] {
        assert_eq!(evaluate(&f, input), input & 255);
    }
}

#[test]
fn exhausted_fresh_value_ids_refuse_without_editing() {
    for rotated in [false, true] {
        for watermark in [u32::MAX - 1, u32::MAX] {
            let mut f = counting_loop(rotated, 0, 1, 9, IrCmpOp::Ult);
            f.next_value_id = watermark;
            refuses(f);
        }
        // The cache may be stale: scan actual definitions before deciding
        // that the fresh values will fit, not just the low cached watermark.
        let mut stale = counting_loop(rotated, 0, 1, 9, IrCmpOp::Ult);
        stale.blocks[0].insert_insts(
            0,
            vec![Instruction::Copy {
                dest: Value(u32::MAX),
                src: c(1, IrType::U32),
            }],
            Span::dummy(),
        );
        refuses(stale);

        // Sufficient space near the limit is not itself a reason to refuse.
        let mut fits = counting_loop(rotated, 0, 1, 9, IrCmpOp::Ult);
        fits.next_value_id = u32::MAX - 4;
        assert_eq!(run_function(&mut fits), 1);
        let mut defined = FxHashSet::default();
        for inst in fits.blocks.iter().flat_map(|b| &b.instructions) {
            if let Some(dest) = inst.dest() {
                assert!(defined.insert(dest.0), "fresh ID reused: {dest:?}");
            }
        }
    }
}

#[test]
fn variable_trip_counts_are_not_guessed() {
    let mut start = counting_loop(false, 0, 1, 9, IrCmpOp::Ult);
    if let Instruction::Phi { incoming, .. } = &mut start.blocks[1].instructions[0] {
        incoming[0].0 = v(500);
    }
    refuses(start);
    let mut bound = counting_loop(false, 0, 1, 9, IrCmpOp::Ult);
    if let Instruction::Cmp { rhs, .. } = bound.blocks[1].instructions.last_mut().unwrap() {
        *rhs = v(500);
    }
    refuses(bound);
}

fn guarded_runtime_sum_fixture() -> IrFunction {
    let block = |label, instructions, terminator| BasicBlock {
        label: BlockId(label),
        instructions,
        terminator,
        source_spans: Vec::new(),
        source_inline_ids: Vec::new(),
    };
    let mut func = IrFunction::new("guarded_sum".to_string(), IrType::U32, vec![], false);
    func.blocks = vec![
        block(
            0,
            vec![
                Instruction::GlobalAddr {
                    dest: Value(0),
                    name: "bound".into(),
                },
                Instruction::Load {
                    dest: Value(1),
                    ptr: Value(0),
                    ty: IrType::U32,
                    seg_override: Default::default(),
                    volatile: false,
                },
                Instruction::Cmp {
                    dest: Value(2),
                    op: IrCmpOp::Ne,
                    lhs: Operand::Value(Value(1)),
                    rhs: Operand::Const(IrConst::I64(0)),
                    ty: IrType::U32,
                },
            ],
            Terminator::CondBranch {
                cond: Operand::Value(Value(2)),
                true_label: BlockId(1),
                false_label: BlockId(3),
            },
        ),
        block(
            1,
            vec![Instruction::Copy {
                dest: Value(3),
                src: Operand::Const(IrConst::I64(142_857)),
            }],
            Terminator::Branch(BlockId(2)),
        ),
        block(
            2,
            vec![
                Instruction::Phi {
                    dest: Value(4),
                    ty: IrType::U32,
                    incoming: vec![
                        (Operand::Const(IrConst::I64(0)), BlockId(1)),
                        (Operand::Value(Value(6)), BlockId(2)),
                    ],
                },
                Instruction::Phi {
                    dest: Value(5),
                    ty: IrType::U32,
                    incoming: vec![
                        (Operand::Const(IrConst::I64(0)), BlockId(1)),
                        (Operand::Value(Value(7)), BlockId(2)),
                    ],
                },
                Instruction::BinOp {
                    dest: Value(6),
                    op: IrBinOp::Add,
                    lhs: Operand::Value(Value(4)),
                    rhs: Operand::Value(Value(3)),
                    ty: IrType::U32,
                },
                Instruction::BinOp {
                    dest: Value(7),
                    op: IrBinOp::Add,
                    lhs: Operand::Value(Value(5)),
                    rhs: Operand::Const(IrConst::I64(1)),
                    ty: IrType::U32,
                },
                Instruction::Cmp {
                    dest: Value(8),
                    op: IrCmpOp::Ult,
                    lhs: Operand::Value(Value(7)),
                    rhs: Operand::Value(Value(1)),
                    ty: IrType::U32,
                },
            ],
            Terminator::CondBranch {
                cond: Operand::Value(Value(8)),
                true_label: BlockId(2),
                false_label: BlockId(3),
            },
        ),
        block(
            3,
            vec![Instruction::Phi {
                dest: Value(9),
                ty: IrType::U32,
                incoming: vec![
                    (Operand::Const(IrConst::I64(0)), BlockId(0)),
                    (Operand::Value(Value(6)), BlockId(2)),
                ],
            }],
            Terminator::Return(Some(Operand::Value(Value(9)))),
        ),
    ];
    func.next_value_id = 10;

    func
}

#[test]
fn guarded_runtime_bound_sum_collapses_after_rotation() {
    let mut func = guarded_runtime_sum_fixture();
    assert_eq!(fold_guarded_invariant_sums(&mut func), 1);
    assert!(matches!(
        func.blocks[1].terminator,
        Terminator::Branch(BlockId(3))
    ));
    assert!(matches!(
        func.blocks[1].instructions.last(),
        Some(Instruction::BinOp {
            op: IrBinOp::Mul,
            lhs: Operand::Value(Value(3)),
            rhs: Operand::Value(Value(1)),
            ty: IrType::U32,
            ..
        })
    ));
    assert!(
        matches!(func.blocks[3].instructions[0], Instruction::Phi { ref incoming, .. }
        if incoming[1].0 == Operand::Value(Value(10)) && incoming[1].1 == BlockId(1))
    );
}
