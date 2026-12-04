//! Adversarial scan admission, transactional allocation and lane algebra.
use super::*;

fn fixture(src_ty: IrType, iv_ty: IrType, op: IrBinOp, exclusive: bool) -> IrFunction {
    let mut f = IrFunction::new("scan".into(), IrType::U32, vec![], false);
    let mut b = Builder {
        next: 100,
        insts: vec![],
    };
    b.insts = vec![
        Instruction::GlobalAddr {
            dest: Value(0),
            name: "dst".into(),
        },
        Instruction::GlobalAddr {
            dest: Value(1),
            name: "src".into(),
        },
        Instruction::Copy {
            dest: Value(2),
            src: iv_const(iv_ty, 65),
        },
        Instruction::Copy {
            dest: Value(3),
            src: Operand::Const(IrConst::I32(-17)),
        },
    ];
    f.blocks
        .push(b.block(BlockId(0), Terminator::Branch(BlockId(1))));
    b.insts = vec![
        Instruction::Phi {
            dest: Value(5),
            ty: IrType::U32,
            incoming: vec![
                (Operand::Value(Value(3)), BlockId(0)),
                (Operand::Value(Value(11)), BlockId(2)),
            ],
        },
        Instruction::Phi {
            dest: Value(4),
            ty: iv_ty,
            incoming: vec![
                (iv_const(iv_ty, 0), BlockId(0)),
                (Operand::Value(Value(15)), BlockId(2)),
            ],
        },
        Instruction::Cmp {
            dest: Value(6),
            op: if signed(iv_ty) {
                IrCmpOp::Slt
            } else {
                IrCmpOp::Ult
            },
            lhs: Operand::Value(Value(4)),
            rhs: Operand::Value(Value(2)),
            ty: iv_ty,
        },
    ];
    f.blocks.push(b.block(
        BlockId(1),
        Terminator::CondBranch {
            cond: Operand::Value(Value(6)),
            true_label: BlockId(2),
            false_label: BlockId(3),
        },
    ));
    b.insts = vec![
        Instruction::Cast {
            dest: Value(7),
            src: Operand::Value(Value(4)),
            from_ty: iv_ty,
            to_ty: IrType::I64,
        },
        Instruction::BinOp {
            dest: Value(8),
            op: IrBinOp::Shl,
            lhs: Operand::Value(Value(7)),
            rhs: k(if src_ty.size() == 2 { 1 } else { 2 }),
            ty: IrType::I64,
        },
        Instruction::GetElementPtr {
            dest: Value(9),
            base: Value(1),
            offset: Operand::Value(Value(8)),
            ty: IrType::Ptr,
        },
        Instruction::Load {
            dest: Value(10),
            ptr: Value(9),
            ty: src_ty,
            seg_override: AddressSpace::Default,
            volatile: false,
        },
    ];
    let input = if src_ty != IrType::U32 {
        b.insts.push(Instruction::Cast {
            dest: Value(16),
            src: Operand::Value(Value(10)),
            from_ty: src_ty,
            to_ty: IrType::U32,
        });
        Value(16)
    } else {
        Value(10)
    };
    b.insts.extend([
        Instruction::BinOp {
            dest: Value(11),
            op,
            lhs: Operand::Value(Value(5)),
            rhs: Operand::Value(input),
            ty: IrType::U32,
        },
        Instruction::BinOp {
            dest: Value(12),
            op: IrBinOp::Shl,
            lhs: Operand::Value(Value(7)),
            rhs: k(2),
            ty: IrType::I64,
        },
        Instruction::GetElementPtr {
            dest: Value(13),
            base: Value(0),
            offset: Operand::Value(Value(12)),
            ty: IrType::Ptr,
        },
        Instruction::Store {
            val: Operand::Value(Value(if exclusive { 5 } else { 11 })),
            ptr: Value(13),
            ty: IrType::U32,
            seg_override: AddressSpace::Default,
            volatile: false,
        },
        Instruction::BinOp {
            dest: Value(15),
            op: IrBinOp::Add,
            lhs: Operand::Value(Value(4)),
            rhs: iv_const(iv_ty, 1),
            ty: iv_ty,
        },
    ]);
    f.blocks
        .push(b.block(BlockId(2), Terminator::Branch(BlockId(1))));
    f.blocks.push(b.block(
        BlockId(3),
        Terminator::Return(Some(Operand::Value(Value(5)))),
    ));
    f.next_value_id = 17;
    f.next_label = 4;
    f
}

fn apply(f: &mut IrFunction) -> usize {
    let cfg = CfgAnalysis::build(f);
    let lp = loop_analysis::NaturalLoop {
        header: 1,
        body: [1, 2].into_iter().collect(),
    };
    try_transform(f, &lp, &cfg, &ModuleSymbolFacts::default(), false, false)
}

fn refused(mut f: IrFunction) {
    let before = format!("{f:?}");
    assert_eq!(apply(&mut f), 0);
    assert_eq!(
        format!("{f:?}"),
        before,
        "rejection must preserve all IR and allocation cursors"
    );
}

fn plain() -> IrFunction {
    fixture(IrType::U32, IrType::I32, IrBinOp::Add, false)
}

#[test]
fn scan_admits_integer_families_dynamic_bounds_and_exact_liveouts() {
    for src in [IrType::U32, IrType::I32, IrType::U16, IrType::I16] {
        for iv in [IrType::U32, IrType::I32, IrType::U64, IrType::I64] {
            for op in [
                IrBinOp::Add,
                IrBinOp::Sub,
                IrBinOp::Xor,
                IrBinOp::Or,
                IrBinOp::And,
            ] {
                for exclusive in [false, true] {
                    let mut f = fixture(src, iv, op, exclusive);
                    assert_eq!(apply(&mut f), 1, "{src:?}/{iv:?}/{op:?}/{exclusive}");
                    let mut violations = vec![];
                    crate::passes::verify::verify_function(&f, "scan", &mut violations);
                    assert!(violations.is_empty(), "{violations:?}");
                    let after = format!("{f:?}");
                    assert_eq!(apply(&mut f), 0, "must not vectorize scalar tail again");
                    assert_eq!(format!("{f:?}"), after);
                }
            }
        }
    }
}

#[test]
fn scan_rejects_effects_extra_state_and_escaping_addresses() {
    for extra in [
        Instruction::Store {
            val: k(7),
            ptr: Value(0),
            ty: IrType::U32,
            seg_override: AddressSpace::Default,
            volatile: false,
        },
        Instruction::Load {
            dest: Value(100),
            ptr: Value(0),
            ty: IrType::U32,
            seg_override: AddressSpace::Default,
            volatile: false,
        },
        Instruction::Intrinsic {
            dest: Some(Value(100)),
            op: IntrinsicOp::Rdtsc,
            dest_ptr: None,
            args: vec![],
        },
        Instruction::Copy {
            dest: Value(100),
            src: Operand::Value(Value(5)),
        },
    ] {
        let mut f = plain();
        f.blocks[2].instructions.insert(0, extra);
        refused(f);
    }
    let mut f = plain();
    f.blocks[3].instructions.push(Instruction::Load {
        dest: Value(100),
        ptr: Value(9),
        ty: IrType::U32,
        seg_override: AddressSpace::Default,
        volatile: false,
    });
    refused(f);
    let mut f = plain();
    f.blocks[3].terminator = Terminator::Return(Some(Operand::Value(Value(11))));
    refused(f);
}

#[test]
fn scan_rejects_volatile_named_space_and_guards_store_first() {
    for store in [false, true] {
        for named in [false, true] {
            let mut f = plain();
            for i in &mut f.blocks[2].instructions {
                match i {
                    Instruction::Load {
                        volatile,
                        seg_override,
                        ..
                    } if !store => {
                        if named {
                            *seg_override = AddressSpace::SegGs;
                        } else {
                            *volatile = true;
                        }
                    }
                    Instruction::Store {
                        volatile,
                        seg_override,
                        ..
                    } if store => {
                        if named {
                            *seg_override = AddressSpace::SegGs;
                        } else {
                            *volatile = true;
                        }
                    }
                    _ => {}
                }
            }
            refused(f);
        }
    }
    for same_base in [false, true] {
        let mut f = fixture(IrType::U32, IrType::I32, IrBinOp::Add, true);
        if same_base {
            if let Instruction::GetElementPtr { base, .. } = &mut f.blocks[2].instructions[6] {
                *base = Value(1);
            }
        }
        // Keep the address definition before the store; move only the load
        // and recurrence after it, with no use-before-definition in the IR.
        let load = f.blocks[2].instructions.remove(3);
        let update = f.blocks[2].instructions.remove(3);
        f.blocks[2].instructions.insert(6, load);
        f.blocks[2].instructions.insert(7, update);
        if same_base {
            refused(f);
            continue;
        }
        let cfg = CfgAnalysis::build(&f);
        let lp = loop_analysis::NaturalLoop {
            header: 1,
            body: [1, 2].into_iter().collect(),
        };
        let plan = analyze(&f, &lp, &cfg, &ModuleSymbolFacts::default(), MIN_TRIPS_X86).unwrap();
        assert_eq!(plan.alias, AliasGuard::StoreFirstDistance);
        assert_eq!(apply(&mut f), 1);
        let mut violations = vec![];
        crate::passes::verify::verify_function(&f, "store-first", &mut violations);
        assert!(violations.is_empty(), "{violations:?}");
    }
}

#[test]
fn scan_rejects_truncating_offsets_and_mismatched_extension_types() {
    let mut f = plain();
    if let Instruction::Cast { to_ty, .. } = &mut f.blocks[2].instructions[0] {
        *to_ty = IrType::U16;
    }
    refused(f);
    let mut f = plain();
    if let Instruction::BinOp { ty, .. } = &mut f.blocks[2].instructions[1] {
        *ty = IrType::U32;
    }
    refused(f);
    let mut f = fixture(IrType::U16, IrType::I32, IrBinOp::Add, false);
    if let Instruction::Cast { from_ty, .. } = &mut f.blocks[2].instructions[4] {
        *from_ty = IrType::I16;
    }
    refused(f);
    let mut f = plain();
    if let Instruction::BinOp { rhs, .. } = &mut f.blocks[2].instructions[1] {
        *rhs = k(1);
    }
    refused(f);
}

#[test]
fn scan_rejects_non_associative_or_unsupported_recurrences() {
    for op in [IrBinOp::Mul, IrBinOp::Shl] {
        refused(fixture(IrType::U32, IrType::I32, op, false));
    }
    // input - accumulator is NOT seed - sum(inputs).
    let mut reverse = fixture(IrType::U32, IrType::I32, IrBinOp::Sub, false);
    if let Instruction::BinOp { lhs, rhs, .. } = &mut reverse.blocks[2].instructions[4] {
        std::mem::swap(lhs, rhs);
    }
    refused(reverse);
    let mut f = plain();
    if let Instruction::BinOp { rhs, .. } = &mut f.blocks[2].instructions[4] {
        *rhs = Operand::Value(Value(5));
    }
    refused(f);
}

#[test]
fn scan_rejects_noncanonical_cfg_duplicates_and_bad_bounds() {
    let mut f = plain();
    f.blocks[0].terminator = Terminator::CondBranch {
        cond: k(1),
        true_label: BlockId(1),
        false_label: BlockId(2),
    };
    refused(f);
    let mut f = plain();
    f.blocks[2].terminator = Terminator::CondBranch {
        cond: k(1),
        true_label: BlockId(1),
        false_label: BlockId(3),
    };
    refused(f);
    let mut f = plain();
    f.blocks[3].label = BlockId(2);
    refused(f);
    let mut f = plain();
    f.blocks[0].instructions.push(Instruction::Copy {
        dest: Value(4),
        src: k(0),
    });
    refused(f);
    for c in [
        IrConst::I64(-1),
        IrConst::I64(MIN_TRIPS_X86 - 1),
        IrConst::I64(i64::MAX),
        IrConst::I128((1i128 << 80) + 64),
    ] {
        let mut f = plain();
        if let Instruction::Cmp { rhs, .. } = &mut f.blocks[1].instructions[2] {
            *rhs = Operand::Const(c);
        }
        refused(f);
    }
    let mut f = plain();
    if let Instruction::Cmp { op, .. } = &mut f.blocks[1].instructions[2] {
        *op = IrCmpOp::Sle;
    }
    refused(f);
    let mut f = plain();
    if let Instruction::Cmp { rhs, .. } = &mut f.blocks[1].instructions[2] {
        *rhs = Operand::Value(Value(5));
    }
    refused(f);
}

#[test]
fn scan_fresh_ids_are_checked_and_stale_cursors_are_repaired() {
    for cursor in [u32::MAX, u32::MAX - 32] {
        let mut f = plain();
        f.next_value_id = cursor;
        refused(f);
    }
    for cursor in [u32::MAX, u32::MAX - 2] {
        let mut f = plain();
        f.next_label = cursor;
        refused(f);
    }
    let mut f = plain();
    f.blocks[0].instructions.push(Instruction::Copy {
        dest: Value(u32::MAX),
        src: k(0),
    });
    refused(f);
    let mut f = plain();
    f.next_value_id = 1;
    f.next_label = 0;
    assert_eq!(apply(&mut f), 1);
    let mut violations = vec![];
    crate::passes::verify::verify_function(&f, "stale-cursors", &mut violations);
    assert!(violations.is_empty(), "{violations:?}");
}

#[test]
fn scan_lane_algebra_matches_all_prefixes_and_carry() {
    fn combine(op: IrBinOp, a: u32, b: u32) -> u32 {
        match op {
            IrBinOp::Add => a.wrapping_add(b),
            IrBinOp::Sub => a.wrapping_sub(b),
            IrBinOp::Xor => a ^ b,
            IrBinOp::Or => a | b,
            IrBinOp::And => a & b,
            _ => unreachable!(),
        }
    }
    let mut rng = 0x1279_abcdu32;
    for op in [
        IrBinOp::Add,
        IrBinOp::Sub,
        IrBinOp::Xor,
        IrBinOp::Or,
        IrBinOp::And,
    ] {
        for _ in 0..4096 {
            let mut next = || {
                rng ^= rng << 13;
                rng ^= rng >> 17;
                rng ^= rng << 5;
                rng
            };
            let a = [next(), next(), next(), next()];
            let seed = next();
            let mut p = a;
            for distance in [1, 2] {
                let prev = p;
                for i in 0..4 {
                    let shift = if i >= distance {
                        prev[i - distance]
                    } else if op == IrBinOp::And {
                        prev[0]
                    } else {
                        0
                    };
                    p[i] = combine(
                        if op == IrBinOp::Sub { IrBinOp::Add } else { op },
                        prev[i],
                        shift,
                    );
                }
            }
            let actual = p.map(|v| combine(op, seed, v));
            let mut expected = [0; 4];
            let mut s = seed;
            for i in 0..4 {
                s = combine(op, s, a[i]);
                expected[i] = s;
            }
            assert_eq!(actual, expected, "{op:?}/{a:?}/{seed}");
            {
                let identity = if op == IrBinOp::And { u32::MAX } else { 0 };
                let ex = [
                    combine(op, seed, identity),
                    combine(op, seed, p[0]),
                    combine(op, seed, p[1]),
                    combine(op, seed, p[2]),
                ];
                assert_eq!(ex, [seed, expected[0], expected[1], expected[2]]);
                if matches!(op, IrBinOp::Add | IrBinOp::Sub | IrBinOp::Xor) {
                    let inverse = std::array::from_fn::<_, 4, _>(|i| {
                        if op == IrBinOp::Add {
                            actual[i].wrapping_sub(a[i])
                        } else if op == IrBinOp::Sub {
                            actual[i].wrapping_add(a[i])
                        } else {
                            actual[i] ^ a[i]
                        }
                    });
                    assert_eq!(
                        inverse, ex,
                        "inverse exclusive scan must include the original seed once"
                    );
                }
            }
        }
    }
}

#[test]
fn scan_distance_guard_is_byte_exact_including_in_place() {
    for store_first in [false, true] {
        for distance in -256i64..=256 {
            let allowed = if store_first {
                (distance as u64).wrapping_add(3) >= 19
            } else {
                (distance as u64).wrapping_sub(1) >= 15
            };
            let dependency = (0..4).any(|read| {
                (0..read + i64::from(store_first)).any(|write| {
                    let r = 4 * read;
                    let w = distance + 4 * write;
                    r < w + 4 && w < r + 4
                })
            });
            assert_eq!(
                allowed, !dependency,
                "distance {distance}, store_first={store_first}"
            );
        }
    }
}

#[test]
fn scan_memory_and_register_metadata_distinguish_eight_from_sixteen_bytes() {
    for op in [
        IntrinsicOp::VecLoadWidenI16ToI32x4,
        IntrinsicOp::VecLoadWidenU16ToI32x4,
    ] {
        assert_eq!(op.vector_result_width(), Some(16));
        assert!(op.produces_vector_value() && op.is_pure() && op.may_read_memory());
        assert_eq!(op.vec_mem_offset_arg_index(), Some(1));
        let args = [Operand::Value(Value(1)), k(0)];
        let access =
            crate::passes::alias::vec_intrinsic_access(&op, &args).expect("widened memory access");
        assert!(!access.0);
        assert_eq!(access.1, 8);
    }
    let op = IntrinsicOp::VecShlBytesI32x4;
    assert_eq!(op.vector_result_width(), Some(16));
    assert!(op.produces_vector_value() && op.is_pure() && !op.may_read_memory());
    assert_eq!(op.vec_mem_offset_arg_index(), None);
}

#[test]
fn scan_profitability_thresholds_are_target_specific() {
    for (neon, minimum) in [(false, MIN_TRIPS_X86), (true, MIN_TRIPS_NEON)] {
        for n in [minimum - 1, minimum, minimum + 1] {
            let mut f = plain();
            if let Instruction::Cmp { rhs, .. } = &mut f.blocks[1].instructions[2] {
                *rhs = k(n);
            }
            let before = format!("{f:?}");
            let cfg = CfgAnalysis::build(&f);
            let lp = loop_analysis::NaturalLoop {
                header: 1,
                body: [1, 2].into_iter().collect(),
            };
            let changed = try_transform(
                &mut f,
                &lp,
                &cfg,
                &ModuleSymbolFacts::default(),
                neon,
                false,
            );
            assert_eq!(changed, usize::from(n >= minimum), "neon={neon}, n={n}");
            if changed == 0 {
                assert_eq!(format!("{f:?}"), before);
            }
        }
    }
}

#[test]
fn scan_sibling_loops_refresh_cfg_without_reprocessing_generated_tails() {
    use crate::ir::instruction::{replace_values_in_inst_map, replace_values_in_terminator_map};
    // Twelve loops stress iteration rather than recursive re-entry. Every seed
    // after the first depends on the preceding scan's exact scalar live-out.
    let mut f = IrFunction::new("sibling_scans".into(), IrType::U32, vec![], false);
    for i in 0..12u32 {
        let mut part = plain();
        let values: FxHashMap<u32, u32> = (0..17).map(|v| (v, v + i * 32)).collect();
        for block in &mut part.blocks {
            block.label.0 += i * 4;
            for inst in &mut block.instructions {
                replace_values_in_inst_map(inst, &values);
                crate::passes::loop_unroll::rename_inst_dest(inst, &values);
                if let Instruction::Phi { incoming, .. } = inst {
                    for (_, label) in incoming {
                        label.0 += i * 4;
                    }
                }
            }
            replace_values_in_terminator_map(&mut block.terminator, &values);
            match &mut block.terminator {
                Terminator::Branch(label) => label.0 += i * 4,
                Terminator::CondBranch {
                    true_label,
                    false_label,
                    ..
                } => {
                    true_label.0 += i * 4;
                    false_label.0 += i * 4;
                }
                Terminator::Return(_) => {}
                other => panic!("unexpected fixture terminator: {other:?}"),
            }
        }
        if let Some(last) = f.blocks.last_mut() {
            last.terminator = Terminator::Branch(part.blocks[0].label);
            if let Instruction::Copy { src, .. } = &mut part.blocks[0].instructions[3] {
                *src = Operand::Value(Value((i - 1) * 32 + 5));
            }
        }
        f.blocks.extend(part.blocks);
    }
    f.next_value_id = 12 * 32;
    f.next_label = 12 * 4;
    let cfg = CfgAnalysis::build(&f);
    assert_eq!(
        super::super::vectorize_with_analysis_mode(
            &mut f,
            &cfg,
            true,
            true,
            false,
            FpContract::default(),
            &ModuleSymbolFacts::default()
        ),
        12
    );
    assert_eq!(f.blocks.len(), 12 * 8);
    let mut violations = vec![];
    crate::passes::verify::verify_function(&f, "sibling scans", &mut violations);
    assert!(violations.is_empty(), "{violations:?}");
    let cfg = CfgAnalysis::build(&f);
    let before = format!("{f:?}");
    assert_eq!(
        super::super::vectorize_with_analysis_mode(
            &mut f,
            &cfg,
            true,
            true,
            false,
            FpContract::default(),
            &ModuleSymbolFacts::default()
        ),
        0
    );
    assert_eq!(
        format!("{f:?}"),
        before,
        "packed loops and scalar tails must not be rescheduled"
    );
}

#[test]
fn scan_unrolling_keeps_each_load_store_group_ordered_and_budgeted() {
    for src in [IrType::U32, IrType::U16, IrType::I16] {
        for op in [IrBinOp::Add, IrBinOp::Sub, IrBinOp::And] {
            for exclusive in [false, true] {
                let mut f = fixture(src, IrType::U64, op, exclusive);
                let old_next = f.sound_next_value_id();
                assert_eq!(apply(&mut f), 1);
                assert!(f.next_value_id <= old_next + 64);
                let groups: Vec<_> = f
                    .blocks
                    .iter()
                    .filter_map(|block| {
                        let mem: Vec<_> = block
                            .instructions
                            .iter()
                            .filter_map(|inst| {
                                if let Instruction::Intrinsic { op, args, .. } = inst {
                                    if matches!(
                                        op,
                                        IntrinsicOp::VecLoadI32x4
                                            | IntrinsicOp::VecLoadWidenU16ToI32x4
                                            | IntrinsicOp::VecLoadWidenI16ToI32x4
                                    ) {
                                        return Some((false, args[2].clone()));
                                    }
                                    if *op == IntrinsicOp::VecStoreI32x4 {
                                        return Some((true, args[3].clone()));
                                    }
                                }
                                None
                            })
                            .collect();
                        (!mem.is_empty()).then_some(mem)
                    })
                    .collect();
                assert_eq!(
                    groups,
                    vec![vec![
                        (false, k(0)),
                        (true, k(0)),
                        (false, k(4 * src.size() as i64)),
                        (true, k(16))
                    ]]
                );
            }
        }
    }
}
