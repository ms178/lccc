//! Assignment-dependent i686 scratch proofs must survive later evictions.
//!
//! A pointer or load-result home lets emission bypass %ecx. Losing either
//! home (hot-web steal, overlap repair, or CCC_RA_DROP) restores the scratch
//! write. Revalidate after the LAST eviction, not just when granting a home.
use super::*;

/// A pointer is clean only when EVERY scalar load through it dereferences a
/// register directly. A slot destination still takes the %ecx staging path.
pub(super) fn clean_load_pointers(
    func: &IrFunction,
    assignments: &FxHashMap<u32, PhysReg>,
    never_materialized: &FxHashSet<u32>,
) -> FxHashSet<u32> {
    let allocas: FxHashSet<u32> = func
        .blocks
        .iter()
        .flat_map(|b| &b.instructions)
        .filter_map(|i| match i {
            Instruction::Alloca { dest, .. } => Some(dest.0),
            _ => None,
        })
        .collect();
    let mut all_clean: FxHashMap<u32, bool> = FxHashMap::default();
    for inst in func.blocks.iter().flat_map(|b| &b.instructions) {
        if let Instruction::Load { ptr, dest, ty, .. } = inst {
            if !matches!(
                ty,
                IrType::I8
                    | IrType::U8
                    | IrType::I16
                    | IrType::U16
                    | IrType::I32
                    | IrType::U32
                    | IrType::Ptr
            ) {
                continue;
            }
            let clean = assignments.contains_key(&ptr.0)
                && !allocas.contains(&ptr.0)
                && assignments.contains_key(&dest.0);
            *all_clean.entry(ptr.0).or_insert(true) &= clean;
        }
    }
    let mut clean: FxHashSet<u32> = all_clean
        .into_iter()
        .filter_map(|(p, yes)| yes.then_some(p))
        .collect();
    clean.extend(never_materialized.iter().copied());
    clean
}

/// Demote whole copy/phi classes whose FINAL homes cross an emitter scratch
/// write. Removing one home can change another load/divisor's emission, so
/// iterate to a monotone fixpoint. Every nonterminal round removes at least
/// one assigned class; no new homes or overlaps are introduced.
///
/// Check the existing liveness intervals (including hidden/folded uses), not
/// instruction adjacency or just the first member of a coalesced class. The
/// ordinary allocator's birth exemption also applies here: a value already
/// live at a block-entry coordinate cannot skip its first instruction.
pub(super) fn repair(
    func: &IrFunction,
    config: &RegAllocConfig,
    liveness: &LivenessResult,
    wide: &FxHashSet<u32>,
    members: &FxHashMap<u32, u32>,
    phi_pairs: &[PhiCoalesceCandidate],
    assignments: &mut FxHashMap<u32, PhysReg>,
) -> usize {
    if !i686_scratch_pool(config) || !assignments.values().any(|r| matches!(r.0, 4 | 5)) {
        return 0;
    }
    let before = assignments.len();
    let mut parent: FxHashMap<u32, u32> = assignments.keys().map(|&v| (v, v)).collect();
    for (&member, &leader) in members {
        unite_map(&mut parent, member, leader);
    }
    for pair in phi_pairs {
        unite_map(&mut parent, pair.phi_dest, pair.backedge_src);
    }
    flatten_allocation_classes(&mut parent);
    let intervals: FxHashMap<u32, &LiveInterval> = liveness
        .intervals
        .iter()
        .map(|iv| (iv.value_id, iv))
        .collect();
    loop {
        let clean = clean_load_pointers(func, assignments, &config.never_materialized);
        let (ecx, edx) = collect_i686_scratch_hazard_points_refined(
            func,
            wide,
            &clean,
            Some(assignments),
            &config.ra_config,
        );
        let mut evict = FxHashSet::default();
        for (&value, reg) in assignments.iter() {
            let hazards = match reg.0 {
                4 => &ecx,
                5 => &edx,
                _ => continue,
            };
            if intervals.get(&value).is_none_or(|iv| {
                overlaps_inclusive_skip_birth_liveness(liveness, None, iv, hazards)
            }) {
                evict.insert(parent[&value]);
            }
        }
        if evict.is_empty() {
            break;
        }
        assignments.retain(|v, _| !evict.contains(&parent[v]));
        if !assignments.values().any(|r| matches!(r.0, 4 | 5)) {
            break;
        }
    }
    let removed = before - assignments.len();
    if removed != 0 && config.ra_config.debug_ra_repair {
        lccc::cli::stderr_line(format_args!(
            "[RA-SCRATCH-REPAIR] fn={} demoted={} after final home changes",
            func.name, removed
        ));
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::types::AddressSpace;
    use crate::ir::reexports::{BasicBlock, BlockId, Value};

    fn load(dest: u32, ptr: u32, ty: IrType) -> Instruction {
        Instruction::Load {
            dest: Value(dest),
            ptr: Value(ptr),
            ty,
            volatile: false,
            seg_override: AddressSpace::Default,
        }
    }

    fn fixture() -> IrFunction {
        // Two loads followed by a use of BOTH. If v0 loses its pointer home,
        // load v2 stages the address through %ecx, destroying a v1 %ecx home.
        let mut f = IrFunction::new("scratch".into(), IrType::U32, vec![], false);
        f.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::ParamRef {
                    dest: Value(0),
                    param_idx: 0,
                    ty: IrType::Ptr,
                },
                load(1, 0, IrType::U16),
                load(2, 0, IrType::U16),
                Instruction::Cast {
                    dest: Value(3),
                    src: Operand::Value(Value(1)),
                    from_ty: IrType::U16,
                    to_ty: IrType::U32,
                },
                Instruction::Cast {
                    dest: Value(4),
                    src: Operand::Value(Value(2)),
                    from_ty: IrType::U16,
                    to_ty: IrType::U32,
                },
                Instruction::BinOp {
                    dest: Value(5),
                    op: IrBinOp::Xor,
                    lhs: Operand::Value(Value(3)),
                    rhs: Operand::Value(Value(4)),
                    ty: IrType::U32,
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(5)))),
            source_spans: vec![],
            source_inline_ids: vec![],
        });
        f.next_value_id = 6;
        f
    }

    fn config() -> RegAllocConfig {
        RegAllocConfig {
            ipa_regs: vec![],
            available_regs: (0..4).map(PhysReg).collect(),
            caller_saved_regs: vec![PhysReg(4), PhysReg(5)],
            call_arg_regs: vec![],
            indirect_target_regs: vec![],
            accumulator_policy: AccumulatorPolicy {
                operand_order: AccumulatorOperandOrder::LhsFirst,
                return_consumes_accumulator: false,
            },
            allow_inline_asm_regalloc: false,
            leaf_caller_saved_homes: false,
            param_volatile_pool: vec![],
            param_arrival_regs: vec![],
            xmm_regs: vec![],
            xmm_vector_only: false,
            never_materialized: FxHashSet::default(),
            folded_index_uses: FxHashMap::default(),
            hidden_point_reads: FxHashMap::default(),
            fold_base_regs: vec![],
            fold_readmit: FxHashSet::default(),
            reg_hints: FxHashMap::default(),
            reg_prefs: FxHashMap::default(),
            ra_config: Arc::new(RaConfig::default()),
        }
    }

    // Target properties are thread-local, as in the adjacent allocator tests.
    fn with_machine(machine: u16, f: impl FnOnce()) {
        let saved = crate::common::types::target_elf_machine();
        crate::common::types::set_target_elf_machine(machine);
        f();
        crate::common::types::set_target_elf_machine(saved);
    }

    #[test]
    fn late_pointer_or_destination_eviction_invalidates_scratch_proof() {
        with_machine(3, || {
            let f = fixture();
            let live = compute_live_intervals(&f);
            let homes: FxHashMap<_, _> = [(0, PhysReg(0)), (1, PhysReg(4)), (2, PhysReg(5))]
                .into_iter()
                .collect();
            for lost in [0, 2] {
                let mut changed = homes.clone();
                assert_eq!(
                    repair(
                        &f,
                        &config(),
                        &live,
                        &FxHashSet::default(),
                        &FxHashMap::default(),
                        &[],
                        &mut changed
                    ),
                    0
                );
                changed.remove(&lost);
                assert!(
                    repair(
                        &f,
                        &config(),
                        &live,
                        &FxHashSet::default(),
                        &FxHashMap::default(),
                        &[],
                        &mut changed
                    ) > 0
                );
                assert!(
                    !changed.contains_key(&1),
                    "v1 crosses the new %ecx staging write"
                );
                assert_eq!(
                    repair(
                        &f,
                        &config(),
                        &live,
                        &FxHashSet::default(),
                        &FxHashMap::default(),
                        &[],
                        &mut changed
                    ),
                    0,
                    "fixpoint is idempotent"
                );
            }
        });
    }

    #[test]
    fn stale_scratch_home_demotes_the_whole_copy_class() {
        with_machine(3, || {
            let f = fixture();
            let live = compute_live_intervals(&f);
            let mut homes = [(1, PhysReg(4)), (2, PhysReg(5)), (3, PhysReg(4))]
                .into_iter()
                .collect();
            let members = [(3, 1)].into_iter().collect();
            assert_eq!(
                repair(
                    &f,
                    &config(),
                    &live,
                    &FxHashSet::default(),
                    &members,
                    &[],
                    &mut homes
                ),
                2
            );
            assert_eq!(
                homes.get(&2),
                Some(&PhysReg(5)),
                "an unrelated legal home survives"
            );
        });
    }

    #[test]
    fn final_i686_repair_does_not_reinterpret_other_targets_register_numbers() {
        for machine in [62, 183, 243] {
            with_machine(machine, || {
                let f = fixture();
                let mut homes = [(1, PhysReg(4)), (2, PhysReg(5))].into_iter().collect();
                assert_eq!(
                    repair(
                        &f,
                        &config(),
                        &compute_live_intervals(&f),
                        &FxHashSet::default(),
                        &FxHashMap::default(),
                        &[],
                        &mut homes
                    ),
                    0
                );
                assert_eq!(homes.len(), 2);
            });
        }
    }

    #[test]
    fn final_scratch_repair_includes_applied_phi_classes() {
        with_machine(3, || {
            let f = fixture();
            let mut homes = [(1, PhysReg(4)), (2, PhysReg(5)), (3, PhysReg(4))]
                .into_iter()
                .collect();
            // The caller supplies only already-applied classes. The final
            // proof must treat this relation exactly like a copy-web union.
            let pairs = [PhiCoalesceCandidate {
                phi_dest: 3,
                backedge_src: 1,
                block_idx: 0,
                source_block_idx: 0,
                source_def_idx: 1,
                copy_idx: 3,
            }];
            assert_eq!(
                repair(
                    &f,
                    &config(),
                    &compute_live_intervals(&f),
                    &FxHashSet::default(),
                    &FxHashMap::default(),
                    &pairs,
                    &mut homes
                ),
                2
            );
            assert_eq!(homes.get(&2), Some(&PhysReg(5)));
            assert!(!homes.contains_key(&1) && !homes.contains_key(&3));
        });
    }

    #[test]
    fn final_scratch_repair_reaches_cascading_load_destination_fixpoint() {
        with_machine(3, || {
            let mut f = fixture();
            f.blocks[0].instructions.insert(
                1,
                Instruction::ParamRef {
                    dest: Value(6),
                    param_idx: 1,
                    ty: IrType::U32,
                },
            );
            f.blocks[0].instructions.insert(
                4,
                Instruction::BinOp {
                    dest: Value(7),
                    op: IrBinOp::UDiv,
                    lhs: Operand::Const(IrConst::I32(17)),
                    rhs: Operand::Value(Value(6)),
                    ty: IrType::U32,
                },
            );
            f.blocks[0].instructions.push(Instruction::BinOp {
                dest: Value(8),
                op: IrBinOp::Xor,
                lhs: Operand::Value(Value(5)),
                rhs: Operand::Value(Value(7)),
                ty: IrType::U32,
            });
            f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(8))));
            f.next_value_id = 9;
            let live = compute_live_intervals(&f);
            let config = config();
            let mut homes = [
                (0, PhysReg(0)),
                (6, PhysReg(1)),
                (1, PhysReg(4)),
                (2, PhysReg(5)),
            ]
            .into_iter()
            .collect();
            let clean = clean_load_pointers(&f, &homes, &config.never_materialized);
            let (ecx, edx) = collect_i686_scratch_hazard_points_refined(
                &f,
                &FxHashSet::default(),
                &clean,
                Some(&homes),
                &config.ra_config,
            );
            let first = live.intervals.iter().find(|iv| iv.value_id == 1).unwrap();
            let second = live.intervals.iter().find(|iv| iv.value_id == 2).unwrap();
            assert!(!overlaps_inclusive_skip_birth_liveness(
                &live, None, first, &ecx
            ));
            assert!(overlaps_inclusive_skip_birth_liveness(
                &live, None, second, &edx
            ));
            // Round one demotes the EDX load destination across division.
            // That restores ECX staging at the second load; only round two
            // can discover the newly unsafe first load's ECX home.
            assert_eq!(
                repair(
                    &f,
                    &config,
                    &live,
                    &FxHashSet::default(),
                    &FxHashMap::default(),
                    &[],
                    &mut homes
                ),
                2
            );
            assert_eq!(homes.len(), 2);
            assert!(homes.contains_key(&0) && homes.contains_key(&6));
        });
    }

    #[test]
    fn final_scratch_birth_exemption_never_skips_a_block_entry_live_in() {
        with_machine(3, || {
            let mut f = IrFunction::new("live_in_scratch".into(), IrType::U32, vec![], false);
            // Execution order is entry -> definition -> consumer, deliberately
            // different from block storage order. The first consumer point
            // is live-in, NOT the value's birth, despite its interval start.
            f.blocks = vec![
                BasicBlock {
                    label: BlockId(0),
                    instructions: vec![],
                    terminator: Terminator::Branch(BlockId(2)),
                    source_spans: vec![],
                    source_inline_ids: vec![],
                },
                BasicBlock {
                    label: BlockId(1),
                    instructions: vec![
                        load(2, 0, IrType::U16),
                        Instruction::Cast {
                            dest: Value(3),
                            src: Operand::Value(Value(1)),
                            from_ty: IrType::U16,
                            to_ty: IrType::U32,
                        },
                    ],
                    terminator: Terminator::Return(Some(Operand::Value(Value(3)))),
                    source_spans: vec![],
                    source_inline_ids: vec![],
                },
                BasicBlock {
                    label: BlockId(2),
                    instructions: vec![
                        Instruction::ParamRef {
                            dest: Value(0),
                            param_idx: 0,
                            ty: IrType::Ptr,
                        },
                        load(1, 0, IrType::U16),
                    ],
                    terminator: Terminator::Branch(BlockId(1)),
                    source_spans: vec![],
                    source_inline_ids: vec![],
                },
            ];
            f.next_value_id = 4;
            let live = compute_live_intervals(&f);
            let iv = live.intervals.iter().find(|iv| iv.value_id == 1).unwrap();
            assert!(live.is_live_in_at_point(1, iv.start));
            let mut homes = [(1, PhysReg(4))].into_iter().collect();
            assert_eq!(
                repair(
                    &f,
                    &config(),
                    &live,
                    &FxHashSet::default(),
                    &FxHashMap::default(),
                    &[],
                    &mut homes
                ),
                1
            );
            assert!(homes.is_empty());
            // A genuine load birth may still use ECX after pointer staging.
            let mut f = fixture();
            f.return_type = IrType::U16;
            f.blocks[0].instructions.truncate(2);
            f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(1))));
            let mut homes = [(1, PhysReg(4))].into_iter().collect();
            assert_eq!(
                repair(
                    &f,
                    &config(),
                    &compute_live_intervals(&f),
                    &FxHashSet::default(),
                    &FxHashMap::default(),
                    &[],
                    &mut homes
                ),
                0
            );
            assert_eq!(homes.get(&1), Some(&PhysReg(4)));
        });
    }
}
