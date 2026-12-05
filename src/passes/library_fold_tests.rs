use super::*;
use crate::common::types::AddressSpace;
use crate::ir::reexports::{BasicBlock, BlockId, Terminator};

// Existing width/shape tests explicitly cover the scalar fallback. Vector
// rules below pass the resolved permission instead of relying on host state.
fn run(module: &mut IrModule, target: Target, size: bool) -> usize {
    super::run(module, target, size, X86Isa::NONE)
}

fn value(n: u32) -> Operand {
    Operand::Value(Value(n))
}
fn number(n: i64) -> Operand {
    Operand::Const(IrConst::I64(n))
}

fn call(name: &str, args: Vec<Operand>, types: Vec<IrType>, result: IrType) -> Instruction {
    let n = args.len();
    Instruction::Call {
        func: name.into(),
        info: CallInfo {
            calling_convention: Default::default(),
            dest: Some(Value(20)),
            args,
            arg_types: types,
            return_type: result,
            is_variadic: false,
            num_fixed_args: n,
            struct_arg_sizes: vec![None; n],
            struct_arg_aligns: vec![None; n],
            struct_arg_classes: vec![Vec::new(); n],
            struct_arg_fp_agg_classes: vec![None; n],
            struct_arg_is_f128_sse: vec![false; n],
            ret_is_f128_sse: false,
            ret_is_vector128: false,
            is_sret: false,
            is_fastcall: false,
            regparm: None,
            is_pure: false,
            is_const: false,
            memory: Default::default(),
            ret_eightbyte_classes: vec![],
            assume_library: true,
            cold: false,
        },
    }
}

fn module(strings: &[&str], mut instructions: Vec<Instruction>) -> IrModule {
    let mut prefix: Vec<_> = strings
        .iter()
        .enumerate()
        .map(|(i, _)| Instruction::GlobalAddr {
            dest: Value(i as u32),
            name: format!(".S{i}"),
        })
        .collect();
    prefix.append(&mut instructions);
    let mut f = IrFunction::new("probe".into(), IrType::I32, vec![], false);
    f.next_value_id = 32;
    f.blocks.push(BasicBlock {
        label: BlockId(0),
        instructions: prefix,
        terminator: Terminator::Return(Some(value(20))),
        source_spans: vec![],
        source_inline_ids: vec![],
    });
    IrModule {
        functions: vec![f],
        string_literals: strings
            .iter()
            .enumerate()
            .map(|(i, s)| (format!(".S{i}"), (*s).to_string()))
            .collect(),
        ..IrModule::default()
    }
}

fn copy_module(module: &IrModule) -> IrModule {
    IrModule {
        functions: module.functions.clone(),
        string_literals: module.string_literals.clone(),
        ..IrModule::default()
    }
}

fn last(module: &IrModule) -> &Instruction {
    module.functions[0].blocks[0].instructions.last().unwrap()
}

fn assert_constant(module: &IrModule, want: i64) {
    assert!(
        matches!(last(module), Instruction::Copy { src: Operand::Const(c), .. }
        if c.to_i64() == Some(want)),
        "expected {want}: {:?}",
        last(module)
    );
}

fn assert_pointer(module: &IrModule, base: u32, offset: i64) {
    match last(module) {
        Instruction::Copy { src, .. } if offset == 0 => assert_eq!(*src, value(base)),
        Instruction::GetElementPtr {
            base: actual,
            offset: Operand::Const(c),
            ..
        } => {
            assert_eq!(*actual, Value(base));
            assert_eq!(c.to_i64(), Some(offset));
        }
        other => panic!("expected pointer {base}+{offset}: {other:?}"),
    }
}

#[test]
fn all_search_characters_are_unsigned_and_nul_is_searchable() {
    let text = "a\u{80}b\u{ff}a\0b";
    for name in ["strchr", "strrchr"] {
        for c in -256..512 {
            let mut m = module(
                &[text],
                vec![call(
                    name,
                    vec![value(0), number(c)],
                    vec![IrType::Ptr, IrType::I32],
                    IrType::Ptr,
                )],
            );
            assert_eq!(run(&mut m, Target::X86_64, false), 1);
            let bytes = [97, 128, 98, 255, 97, 0];
            let positions: Vec<_> = bytes
                .iter()
                .enumerate()
                .filter(|(_, byte)| **byte == c as u8)
                .map(|(i, _)| i)
                .collect();
            let want = if name == "strchr" {
                positions.first()
            } else {
                positions.last()
            };
            match want {
                Some(&offset) => assert_pointer(&m, 0, offset as i64),
                None => assert_constant(&m, 0),
            }
        }
    }
}

#[test]
fn memchr_sees_embedded_nuls_but_never_leaves_known_storage() {
    for n in 0..7 {
        for c in [0, 97, 98, 255, 120] {
            let mut m = module(
                &["a\0b\u{ff}"],
                vec![call(
                    "memchr",
                    vec![value(0), number(c), number(n)],
                    vec![IrType::Ptr, IrType::I32, IrType::U64],
                    IrType::Ptr,
                )],
            );
            // An oversized bound is safe to fold only if a first occurrence
            // is known before storage ends. The dynamic-bound rule guards it
            // with an unsigned comparison; an absent byte must retain libc.
            assert_eq!(
                run(&mut m, Target::X86_64, false),
                usize::from(n <= 5 || c != 120)
            );
            if n > 5 && c != 120 {
                assert!(matches!(
                    last(&m),
                    Instruction::Select {
                        ty: IrType::Ptr,
                        ..
                    }
                ));
                assert!(
                    !m.functions[0].blocks[0]
                        .instructions
                        .iter()
                        .any(|i| matches!(i, Instruction::Load { .. }))
                );
            }
            if n <= 5 {
                let bytes = [97, 0, 98, 255, 0];
                let index = bytes[..n as usize].iter().position(|&v| v == c as u8);
                match index {
                    Some(i) => assert_pointer(&m, 0, i as i64),
                    None => assert_constant(&m, 0),
                }
            }
        }
    }
}

#[test]
fn literal_length_is_bounded_in_both_size_t_models() {
    for narrow in [false, true] {
        let ty = if narrow { IrType::U32 } else { IrType::U64 };
        for n in 0..9 {
            let mut m = module(
                &["abc\0unused"],
                vec![call(
                    "strnlen",
                    vec![value(0), number(n)],
                    vec![IrType::Ptr, ty],
                    ty,
                )],
            );
            assert_eq!(
                run(
                    &mut m,
                    if narrow { Target::I686 } else { Target::X86_64 },
                    false
                ),
                1
            );
            assert_constant(&m, n.min(3));
        }
    }
}

#[test]
fn substring_spans_and_set_search_handle_empty_and_high_bytes() {
    for text in ["", "a", "aba", "\u{80}a\u{ff}", "ab\0cd"] {
        for pattern in ["", "a", "b", "ba", "xx", "\u{80}\u{ff}"] {
            let t: Vec<_> = text
                .chars()
                .take_while(|&c| c != '\0')
                .map(|c| c as u8)
                .collect();
            let p: Vec<_> = pattern.bytes().collect();
            // Convert using the same C-byte representation, not UTF-8.
            let p = if pattern.is_ascii() {
                p
            } else {
                vec![128, 255]
            };
            for name in ["strstr", "strpbrk", "strspn", "strcspn"] {
                let ret = if name == "strstr" || name == "strpbrk" {
                    IrType::Ptr
                } else {
                    IrType::U64
                };
                let mut m = module(
                    &[text, pattern],
                    vec![call(
                        name,
                        vec![value(0), value(1)],
                        vec![IrType::Ptr, IrType::Ptr],
                        ret,
                    )],
                );
                assert_eq!(run(&mut m, Target::X86_64, false), 1);
                match name {
                    "strstr" => {
                        let pos = if p.is_empty() {
                            Some(0)
                        } else {
                            (0..=t.len()).find(|&i| t[i..].starts_with(&p))
                        };
                        match pos {
                            Some(i) => assert_pointer(&m, 0, i as i64),
                            None => assert_constant(&m, 0),
                        }
                    }
                    "strpbrk" => match t.iter().position(|c| p.iter().any(|b| b == c)) {
                        Some(i) => assert_pointer(&m, 0, i as i64),
                        None => assert_constant(&m, 0),
                    },
                    _ => {
                        let mut n = 0;
                        for c in &t {
                            if p.contains(c) != (name == "strspn") {
                                break;
                            }
                            n += 1;
                        }
                        assert_constant(&m, n);
                    }
                }
            }
        }
    }
}

#[test]
fn policy_arity_and_type_negatives_keep_the_call() {
    let original = call(
        "strnlen",
        vec![value(0), number(2)],
        vec![IrType::Ptr, IrType::U64],
        IrType::U64,
    );
    for mutation in 0..8 {
        let mut inst = original.clone();
        let Instruction::Call { info, .. } = &mut inst else {
            unreachable!()
        };
        match mutation {
            0 => info.assume_library = false,
            1 => info.arg_types[1] = IrType::U32,
            2 => info.return_type = IrType::I32,
            3 => info.args.pop().map(|_| ()).unwrap(),
            4 => info.is_variadic = true,
            5 => info.num_fixed_args = 1,
            6 => info.is_sret = true,
            7 => info.ret_is_vector128 = true,
            _ => unreachable!(),
        }
        let mut m = module(&["abc"], vec![inst]);
        assert_eq!(run(&mut m, Target::X86_64, false), 0);
        assert!(matches!(last(&m), Instruction::Call { .. }));
    }
}

#[test]
fn facts_do_not_cross_unknown_duplicate_or_narrowing_definitions() {
    let unknown = Instruction::Load {
        dest: Value(0),
        ptr: Value(31),
        ty: IrType::Ptr,
        seg_override: AddressSpace::Default,
        volatile: true,
    };
    let narrowing = Instruction::Cast {
        dest: Value(3),
        src: value(0),
        from_ty: IrType::Ptr,
        to_ty: IrType::U32,
    };
    let query = |p| call("strlen", vec![value(p)], vec![IrType::Ptr], IrType::U64);
    for instructions in [
        vec![unknown.clone(), query(0)],
        vec![
            unknown,
            Instruction::GlobalAddr {
                dest: Value(0),
                name: ".S0".into(),
            },
            query(0),
        ],
        vec![
            narrowing,
            Instruction::Cast {
                dest: Value(4),
                src: value(3),
                from_ty: IrType::U32,
                to_ty: IrType::Ptr,
            },
            query(4),
        ],
    ] {
        let mut m = module(&["abc"], instructions);
        assert_eq!(run(&mut m, Target::X86_64, false), 0);
    }
    let mut m = module(
        &[],
        vec![
            Instruction::Copy {
                dest: Value(0),
                src: value(1),
            },
            Instruction::Copy {
                dest: Value(1),
                src: value(0),
            },
            query(0),
        ],
    );
    assert_eq!(run(&mut m, Target::X86_64, false), 0);
}

#[test]
fn provenance_checks_each_intermediate_offset_not_only_the_final_sum() {
    for (first, second, folded, length) in [
        (3, -2, true, 2),
        (4, -1, true, 0),
        (-1, 2, false, 0),
        (5, -3, false, 0),
        (i64::MAX, 1, false, 0),
        (4, 0, false, 0),
    ] {
        let mut m = module(
            &["abc"],
            vec![
                Instruction::GetElementPtr {
                    dest: Value(3),
                    base: Value(0),
                    offset: number(first),
                    ty: IrType::I8,
                },
                Instruction::GetElementPtr {
                    dest: Value(4),
                    base: Value(3),
                    offset: number(second),
                    ty: IrType::I8,
                },
                call("strlen", vec![value(4)], vec![IrType::Ptr], IrType::U64),
            ],
        );
        assert_eq!(
            run(&mut m, Target::X86_64, false),
            usize::from(folded),
            "{first}, {second}"
        );
        if folded {
            assert_constant(&m, length);
        }
    }
}

#[test]
fn unknown_values_do_not_prevent_zero_length_or_reflexive_identities() {
    for name in ["strcmp", "strncmp", "memcmp", "bcmp"] {
        let mut args = vec![value(10), value(10)];
        let mut types = vec![IrType::Ptr, IrType::Ptr];
        if name != "strcmp" {
            args.push(value(11));
            types.push(IrType::U64);
        }
        let mut m = module(&[], vec![call(name, args, types, IrType::I32)]);
        assert_eq!(run(&mut m, Target::X86_64, false), 1);
        assert_constant(&m, 0);
    }
    for name in ["mempcpy", "memmove", "strncpy", "stpncpy", "strncat"] {
        let mut m = module(
            &[],
            vec![call(
                name,
                vec![value(10), value(11), number(0)],
                vec![IrType::Ptr, IrType::Ptr, IrType::U64],
                IrType::Ptr,
            )],
        );
        assert_eq!(run(&mut m, Target::X86_64, false), 1);
        assert_pointer(&m, 10, 0);
    }
}

#[test]
fn strcmp_memcmp_sign_and_strncmp_magnitude_policy_remain_separate() {
    for name in ["strcmp", "strncmp", "memcmp", "bcmp"] {
        for (a, b, want) in [("\u{ff}", "\u{80}", 1), ("a", "b", -1), ("a", "a", 0)] {
            let mut args = vec![value(0), value(1)];
            let mut types = vec![IrType::Ptr, IrType::Ptr];
            if name != "strcmp" {
                args.push(number(1));
                types.push(IrType::U64);
            }
            let mut m = module(&[a, b], vec![call(name, args, types, IrType::I32)]);
            let should_fold = name != "strncmp" || want == 0;
            assert_eq!(run(&mut m, Target::X86_64, false), usize::from(should_fold));
            if should_fold {
                assert_constant(&m, want);
            }
        }
    }
}

#[test]
fn malformed_size_operands_and_mutable_globals_stay() {
    for size in [
        Operand::Const(IrConst::I128(1i128 << 96)),
        Operand::Const(IrConst::F64(0.0)),
    ] {
        let mut m = module(
            &["abc"],
            vec![call(
                "strnlen",
                vec![value(0), size],
                vec![IrType::Ptr, IrType::U64],
                IrType::U64,
            )],
        );
        assert_eq!(run(&mut m, Target::X86_64, false), 0);
    }
    // Runtime and high-bit unsigned size_t bounds are now legitimate clamps.
    for target in [
        Target::X86_64,
        Target::I686,
        Target::Aarch64,
        Target::Riscv64,
    ] {
        let ty = if target.is_32bit() {
            IrType::U32
        } else {
            IrType::U64
        };
        for bound in [number(-1), value(10)] {
            let mut m = module(
                &["abc"],
                vec![call(
                    "strnlen",
                    vec![value(0), bound],
                    vec![IrType::Ptr, ty],
                    ty,
                )],
            );
            assert_eq!(run(&mut m, target, false), 1);
            assert!(matches!(last(&m), Instruction::Select { ty: result, .. } if *result == ty));
        }
    }
    let mut m = module(
        &[],
        vec![
            Instruction::GlobalAddr {
                dest: Value(0),
                name: "mutable".into(),
            },
            call("strlen", vec![value(0)], vec![IrType::Ptr], IrType::U64),
        ],
    );
    assert_eq!(run(&mut m, Target::X86_64, false), 0);
}

#[test]
fn linear_substring_search_matches_exhaustive_small_words_and_repeated_prefixes() {
    fn words(len: usize) -> Vec<Vec<u8>> {
        (0..1usize << len)
            .map(|bits| (0..len).map(|i| b'a' + ((bits >> i) & 1) as u8).collect())
            .collect()
    }
    for n in 0..8 {
        for text in words(n) {
            for m in 0..6 {
                for needle in words(m) {
                    let expected = (0..=text.len()).find(|&i| text[i..].starts_with(&needle));
                    assert_eq!(substring(&text, &needle), expected);
                }
            }
        }
    }
    let mut text = vec![b'a'; 131_072];
    let mut needle = vec![b'a'; 65_536];
    *needle.last_mut().unwrap() = b'b';
    assert_eq!(substring(&text, &needle), None);
    *text.last_mut().unwrap() = b'b';
    assert_eq!(substring(&text, &needle), Some(65_536));
}

#[test]
fn native_width_pointer_arithmetic_rejects_other_widths_and_wrapping_offsets() {
    for target in [
        Target::X86_64,
        Target::I686,
        Target::Aarch64,
        Target::Riscv64,
    ] {
        let size_ty = if target.is_32bit() {
            IrType::U32
        } else {
            IrType::U64
        };
        for ty in [
            IrType::I16,
            IrType::I32,
            IrType::I64,
            IrType::I128,
            IrType::F64,
        ] {
            let mut m = module(
                &["abcdef"],
                vec![
                    Instruction::BinOp {
                        dest: Value(3),
                        op: IrBinOp::Add,
                        lhs: value(0),
                        rhs: number(2),
                        ty,
                    },
                    call("strlen", vec![value(3)], vec![IrType::Ptr], size_ty),
                ],
            );
            let permitted = ty.is_integer() && ty.size() == size_ty.size();
            assert_eq!(run(&mut m, target, false), usize::from(permitted));
            if permitted {
                assert_constant(&m, 4);
            }
        }
    }
    for (op, n) in [
        (IrBinOp::Add, i64::MAX),
        (IrBinOp::Sub, i64::MIN),
        (IrBinOp::Sub, 1),
    ] {
        let mut m = module(
            &["abc"],
            vec![
                Instruction::BinOp {
                    dest: Value(3),
                    op,
                    lhs: value(0),
                    rhs: number(n),
                    ty: IrType::I64,
                },
                call("strlen", vec![value(3)], vec![IrType::Ptr], IrType::U64),
            ],
        );
        assert_eq!(run(&mut m, Target::X86_64, false), 0);
    }
}

fn stored_bytes(m: &IrModule, root: Value) -> Vec<Option<u8>> {
    let mut offsets = FxHashMap::default();
    offsets.insert(root, 0usize);
    let mut bytes = vec![None; 32];
    for inst in &m.functions[0].blocks[0].instructions {
        match inst {
            Instruction::GetElementPtr {
                dest,
                base,
                offset: Operand::Const(c),
                ..
            } => {
                if let Some(&offset) = offsets.get(base) {
                    offsets.insert(*dest, offset + c.to_i64().unwrap() as usize);
                }
            }
            Instruction::Store {
                ptr,
                val: Operand::Const(c),
                ty,
                volatile,
                ..
            } => {
                assert!(!volatile);
                let offset = offsets[ptr];
                let payload = (c.to_i64().unwrap() as u64).to_le_bytes();
                for (i, &byte) in payload[..ty.size()].iter().enumerate() {
                    assert!(
                        bytes[offset + i].replace(byte).is_none(),
                        "overlapping synthesized stores"
                    );
                }
            }
            _ => {}
        }
    }
    bytes
}

#[test]
fn bounded_copies_write_exactly_the_requested_padding_and_return_the_end() {
    for target in [
        Target::X86_64,
        Target::I686,
        Target::Aarch64,
        Target::Riscv64,
    ] {
        let size_ty = if target.is_32bit() {
            IrType::U32
        } else {
            IrType::U64
        };
        for n in 1..=17 {
            for name in ["strncpy", "stpncpy"] {
                let mut m = module(
                    &["a\u{ff}c"],
                    vec![call(
                        name,
                        vec![value(10), value(0), number(n)],
                        vec![IrType::Ptr, IrType::Ptr, size_ty],
                        IrType::Ptr,
                    )],
                );
                let old_next = m.functions[0].next_value_id;
                assert_eq!(run(&mut m, target, false), usize::from(n <= 16));
                if n > 16 {
                    assert_eq!(old_next, m.functions[0].next_value_id);
                    continue;
                }
                let bytes = stored_bytes(&m, Value(10));
                for (i, actual) in bytes.into_iter().enumerate() {
                    let expected = if i < n as usize {
                        Some(if i < 3 { [97, 255, 99][i] } else { 0 })
                    } else {
                        None
                    };
                    assert_eq!(actual, expected, "{name}/{target:?}/{n}/{i}");
                }
                assert_pointer(&m, 10, if name == "stpncpy" { n.min(3) } else { 0 });
                assert!(m.functions[0].next_value_id >= old_next);
                if matches!(target, Target::Aarch64 | Target::Riscv64) {
                    assert!(
                        m.functions[0].blocks[0]
                            .instructions
                            .iter()
                            .all(|i| !matches!(i, Instruction::Store { ty, .. } if ty.size() != 1))
                    );
                }
            }
        }
    }
}

#[test]
fn copy_expansion_budget_is_a_negative_control_in_size_modes() {
    for n in 1..=17 {
        let mut m = module(
            &["abcdefgh"],
            vec![call(
                "strncpy",
                vec![value(10), value(0), number(n)],
                vec![IrType::Ptr, IrType::Ptr, IrType::U64],
                IrType::Ptr,
            )],
        );
        assert_eq!(run(&mut m, Target::X86_64, true), usize::from(n <= 4));
    }
}

fn zero_test_module(name: &str, length: Option<i64>) -> IrModule {
    let mut args = vec![value(10)];
    let mut types = vec![IrType::Ptr];
    let (result, cmp_ty) = if name == "memcmp" {
        args.push(value(11));
        args.push(number(length.unwrap()));
        types.extend([IrType::Ptr, IrType::U64]);
        (IrType::I32, IrType::I32)
    } else {
        (IrType::U64, IrType::U64)
    };
    let mut m = module(
        &[],
        vec![
            call(name, args, types, result),
            Instruction::Cmp {
                dest: Value(21),
                op: crate::ir::reexports::IrCmpOp::Eq,
                lhs: value(20),
                rhs: number(0),
                ty: cmp_ty,
            },
        ],
    );
    m.functions[0].blocks[0].terminator = Terminator::Return(Some(value(21)));
    m
}

#[test]
fn zero_only_observation_refuses_every_surviving_full_value_use() {
    for name in ["strlen", "memcmp"] {
        let m = zero_test_module(name, Some(16));
        let mut yes = copy_module(&m);
        assert_eq!(run(&mut yes, Target::X86_64, false), 1);
        for extra in [
            Instruction::Copy {
                dest: Value(22),
                src: value(20),
            },
            Instruction::BinOp {
                dest: Value(22),
                op: IrBinOp::Add,
                lhs: value(20),
                rhs: number(3),
                ty: IrType::I64,
            },
            Instruction::Store {
                ptr: Value(12),
                val: value(20),
                ty: IrType::I64,
                volatile: false,
                seg_override: AddressSpace::Default,
            },
            Instruction::Cmp {
                dest: Value(22),
                op: crate::ir::reexports::IrCmpOp::Slt,
                lhs: value(20),
                rhs: number(0),
                ty: IrType::I32,
            },
        ] {
            let mut no = copy_module(&m);
            no.functions[0].blocks[0].instructions.push(extra);
            assert_eq!(run(&mut no, Target::X86_64, false), 0, "{name}");
        }
        let mut returned = m;
        returned.functions[0].blocks[0].terminator = Terminator::Return(Some(value(20)));
        assert_eq!(run(&mut returned, Target::X86_64, false), 0);
    }
}

#[test]
fn equality_loads_cover_only_the_exact_range_and_respect_target_budgets() {
    for target in [Target::X86_64, Target::Aarch64, Target::Riscv64] {
        for size_mode in [false, true] {
            let limit = if size_mode {
                4
            } else if target == Target::X86_64 {
                32
            } else {
                16
            };
            for n in 2..=65 {
                let mut m = zero_test_module("memcmp", Some(n));
                assert_eq!(run(&mut m, target, size_mode), usize::from(n <= limit));
                let mut addresses =
                    FxHashMap::from_iter([(Value(10), (0, 0)), (Value(11), (1, 0))]);
                let mut covered = vec![vec![false; n as usize]; 2];
                let mut loads = 0;
                for inst in &m.functions[0].blocks[0].instructions {
                    match inst {
                        Instruction::GetElementPtr {
                            dest,
                            base,
                            offset: Operand::Const(c),
                            ..
                        } => {
                            let (side, offset) = addresses[base];
                            addresses.insert(*dest, (side, offset + c.to_i64().unwrap() as usize));
                        }
                        Instruction::Load { ptr, ty, .. } => {
                            let (side, offset) = addresses[ptr];
                            assert!(
                                offset + ty.size() <= n as usize,
                                "{target:?}/{n}/{offset}/{ty:?}"
                            );
                            covered[side][offset..offset + ty.size()].fill(true);
                            loads += 1;
                            if target != Target::X86_64 {
                                assert_eq!(*ty, IrType::U8);
                            }
                        }
                        _ => {}
                    }
                }
                if n <= limit {
                    assert!(covered.iter().flatten().all(|byte| *byte));
                    if target == Target::X86_64 && !size_mode && n == 15 {
                        assert_eq!(loads, 4);
                    }
                } else {
                    assert_eq!(loads, 0);
                }
            }
        }
    }
}

#[test]
fn replacement_names_need_separate_synthesis_permission() {
    use crate::common::pass_policy::Libcall;
    for (name, new_name, withdrawn) in [
        ("strstr", "strchr", Libcall::Strchr),
        ("strpbrk", "strchr", Libcall::Strchr),
        ("strcspn", "strlen", Libcall::Strlen),
    ] {
        let text = if name == "strcspn" { "" } else { "x" };
        let ret = if name == "strcspn" {
            IrType::U64
        } else {
            IrType::Ptr
        };
        let original = module(
            &[text],
            vec![call(
                name,
                vec![value(10), value(0)],
                vec![IrType::Ptr, IrType::Ptr],
                ret,
            )],
        );
        let mut yes = copy_module(&original);
        assert_eq!(run(&mut yes, Target::X86_64, false), 1);
        assert!(matches!(last(&yes), Instruction::Call { func, .. } if func == new_name));
        let mut no = original;
        no.functions[0]
            .pass_policy
            .builtins
            .withdraw_libcall(withdrawn);
        assert_eq!(run(&mut no, Target::X86_64, false), 0);
        assert!(matches!(last(&no), Instruction::Call { func, .. } if func == name));
    }
}

#[test]
fn transitive_public_strlen_definition_also_blocks_strchr_synthesis() {
    let mut m = module(
        &["x"],
        vec![call(
            "strstr",
            vec![value(10), value(0)],
            vec![IrType::Ptr, IrType::Ptr],
            IrType::Ptr,
        )],
    );
    let mut defined = m.functions[0].clone();
    defined.name = "strlen".into();
    m.functions.push(defined);
    crate::passes::builtin_policy::apply(&mut m, &Default::default());
    assert_eq!(run(&mut m, Target::X86_64, false), 0);
}

#[test]
fn void_free_dummy_dest_is_erased_only_when_it_is_unused() {
    let mut inst = call("free", vec![number(0)], vec![IrType::Ptr], IrType::Void);
    let original = module(&[], vec![inst.clone()]);
    let mut used = copy_module(&original);
    assert_eq!(run(&mut used, Target::X86_64, false), 0);
    let mut unused = original;
    unused.functions[0].blocks[0].terminator = Terminator::Return(None);
    assert_eq!(run(&mut unused, Target::X86_64, false), 1);
    assert!(unused.functions[0].blocks[0].instructions.is_empty());
    if let Instruction::Call { info, .. } = &mut inst {
        info.dest = None;
    }
    let mut absent = module(&[], vec![inst]);
    absent.functions[0].blocks[0].terminator = Terminator::Return(None);
    assert_eq!(run(&mut absent, Target::X86_64, false), 1);
}

#[test]
fn expansion_rejects_non_scalar_abi_and_exhausted_allocator_transactionally() {
    let original = module(
        &["abcdefgh"],
        vec![call(
            "strcpy",
            vec![value(10), value(0)],
            vec![IrType::Ptr, IrType::Ptr],
            IrType::Ptr,
        )],
    );
    for mutation in 0..8 {
        let mut m = copy_module(&original);
        let Instruction::Call { info, .. } =
            m.functions[0].blocks[0].instructions.last_mut().unwrap()
        else {
            unreachable!()
        };
        match mutation {
            0 => info.is_fastcall = true,
            1 => info.regparm = Some(1),
            2 => info.struct_arg_sizes[0] = Some(8),
            3 => info.struct_arg_aligns[0] = Some(8),
            4 => info.struct_arg_is_f128_sse[0] = true,
            5 => info.ret_is_f128_sse = true,
            6 => info.ret_is_vector128 = true,
            7 => m.functions[0].next_value_id = u32::MAX - 8,
            _ => unreachable!(),
        }
        let before = format!("{:?}", m.functions[0]);
        assert_eq!(run(&mut m, Target::X86_64, false), 0);
        assert_eq!(format!("{:?}", m.functions[0]), before);
    }
}

#[test]
fn reverse_splices_keep_per_call_spans_inline_ids_and_fresh_value_ids() {
    use crate::common::source::Span;
    let mut first = call(
        "strcpy",
        vec![value(10), value(0)],
        vec![IrType::Ptr, IrType::Ptr],
        IrType::Ptr,
    );
    if let Instruction::Call { info, .. } = &mut first {
        info.dest = Some(Value(20));
    }
    let mut removed = call("free", vec![number(0)], vec![IrType::Ptr], IrType::Void);
    if let Instruction::Call { info, .. } = &mut removed {
        info.dest = Some(Value(21));
    }
    let mut second = call(
        "stpcpy",
        vec![value(11), value(0)],
        vec![IrType::Ptr, IrType::Ptr],
        IrType::Ptr,
    );
    if let Instruction::Call { info, .. } = &mut second {
        info.dest = Some(Value(22));
    }
    let mut m = module(&["abcdefgh"], vec![first, removed, second]);
    m.functions[0].next_value_id = 1; // Deliberately stale allocator must be repaired.
    let block = &mut m.functions[0].blocks[0];
    block.terminator = Terminator::Return(Some(value(22)));
    block.source_spans = (0..4).map(|i| Span::new(10 * i, 10 * i + 5, 1)).collect();
    block.source_inline_ids = vec![1, 2, 3, 4];
    assert_eq!(run(&mut m, Target::X86_64, false), 3);
    let block = &m.functions[0].blocks[0];
    assert!(block.spans_parallel() && block.inline_ids_parallel());
    let mut definitions = FxHashSet::default();
    let mut groups = vec![];
    for (i, inst) in block.instructions.iter().enumerate() {
        let id = block.source_inline_ids[i];
        assert!([1, 2, 4].contains(&id)); // Removed call's provenance is gone.
        assert_eq!(
            block.source_spans[i],
            Span::new(10 * (id - 1), 10 * (id - 1) + 5, 1)
        );
        if groups.last() != Some(&id) {
            groups.push(id);
        }
        if let Some(dest) = inst.dest() {
            assert!(definitions.insert(dest));
            assert!(dest.0 < m.functions[0].next_value_id);
            assert!(dest.0 == 0 || dest.0 == 20 || dest.0 == 22 || dest.0 >= 23);
        }
    }
    assert_eq!(groups, [1, 2, 4]);
    assert_eq!(run(&mut m, Target::X86_64, false), 0); // Idempotent.
}

#[test]
fn sparse_ids_and_asm_definitions_do_not_resurrect_literal_facts() {
    let asm = |dest| Instruction::InlineAsm {
        template: String::new(),
        outputs: vec![("=r".into(), dest, None)],
        inputs: vec![],
        clobbers: vec![],
        operand_types: vec![IrType::Ptr],
        goto_labels: vec![],
        input_symbols: vec![],
        seg_overrides: vec![AddressSpace::Default],
    };
    let mut m = module(
        &["abc"],
        vec![
            asm(Value(0)),
            call("strlen", vec![value(0)], vec![IrType::Ptr], IrType::U64),
        ],
    );
    assert_eq!(run(&mut m, Target::X86_64, false), 0);
    let sparse = u32::MAX - 1024;
    let mut m = module(
        &["abcd"],
        vec![
            asm(Value(sparse)),
            call(
                "strcpy",
                vec![value(sparse), value(0)],
                vec![IrType::Ptr, IrType::Ptr],
                IrType::Ptr,
            ),
        ],
    );
    m.functions[0].next_value_id = 1;
    assert_eq!(run(&mut m, Target::Aarch64, false), 1);
    assert!(m.functions[0].next_value_id > sparse);
    for inst in &m.functions[0].blocks[0].instructions {
        if let Some(dest) = inst.dest() {
            assert!(dest.0 == 0 || dest.0 == 20 || dest.0 > sparse);
        }
    }
}

fn head_test_module() -> IrModule {
    let mut m = module(
        &[],
        vec![
            call(
                "memchr",
                vec![value(10), value(11), number(1024)],
                vec![IrType::Ptr, IrType::I32, IrType::U64],
                IrType::Ptr,
            ),
            Instruction::Cmp {
                dest: Value(21),
                op: crate::ir::reexports::IrCmpOp::Eq,
                lhs: value(20),
                rhs: value(10),
                ty: IrType::Ptr,
            },
        ],
    );
    m.functions[0].blocks[0].terminator = Terminator::Return(Some(value(21)));
    m
}

#[test]
fn source_observation_requires_every_use_and_one_definition() {
    let original = head_test_module();
    let mut positive = copy_module(&original);
    assert_eq!(run(&mut positive, Target::X86_64, false), 1);
    let instructions: Vec<_> = positive.functions[0]
        .blocks
        .iter()
        .flat_map(|block| &block.instructions)
        .collect();
    assert_eq!(
        instructions
            .iter()
            .filter(|i| matches!(i, Instruction::Load { ty: IrType::U8, .. }))
            .count(),
        1
    );
    assert_eq!(
        instructions
            .iter()
            .filter(|i| matches!(i,
        Instruction::Call { info, .. } if info.cold && !info.assume_library))
            .count(),
        1
    );
    assert!(
        !positive.functions[0].blocks[0]
            .instructions
            .iter()
            .any(|i| matches!(i, Instruction::Load { .. }))
    );
    assert!(matches!(
        positive.functions[0].blocks[0].terminator,
        Terminator::CondBranch { .. }
    ));
    assert!(instructions.iter().any(|i| matches!(
        i,
        Instruction::Phi {
            dest: Value(20),
            ty: IrType::I32,
            ..
        }
    )));
    assert!(instructions.iter().any(|i| matches!(
        i,
        Instruction::Copy {
            dest: Value(21),
            src: Operand::Value(Value(20))
        }
    )));
    for extra in [
        Instruction::Copy {
            dest: Value(22),
            src: value(20),
        },
        Instruction::Store {
            ptr: Value(12),
            val: value(20),
            ty: IrType::Ptr,
            volatile: false,
            seg_override: AddressSpace::Default,
        },
        Instruction::Cmp {
            dest: Value(22),
            op: crate::ir::reexports::IrCmpOp::Eq,
            lhs: value(20),
            rhs: number(0),
            ty: IrType::Ptr,
        },
        Instruction::Cmp {
            dest: Value(22),
            op: crate::ir::reexports::IrCmpOp::Ult,
            lhs: value(20),
            rhs: value(10),
            ty: IrType::Ptr,
        },
        Instruction::Copy {
            dest: Value(20),
            src: value(10),
        },
    ] {
        let mut negative = copy_module(&original);
        negative.functions[0].blocks[0].instructions.push(extra);
        assert_eq!(run(&mut negative, Target::X86_64, false), 0);
    }
    let mut returned = copy_module(&original);
    returned.functions[0].blocks[0].terminator = Terminator::Return(Some(value(20)));
    assert_eq!(run(&mut returned, Target::X86_64, false), 0);
    let mut dynamic = copy_module(&original);
    if let Instruction::Call { info, .. } = &mut dynamic.functions[0].blocks[0].instructions[0] {
        info.args[2] = value(12);
    }
    assert_eq!(run(&mut dynamic, Target::X86_64, false), 0);
}

#[test]
fn source_observation_preserves_pointer_width_and_rejects_source_redefinitions() {
    for target in [
        Target::X86_64,
        Target::I686,
        Target::Aarch64,
        Target::Riscv64,
    ] {
        let size_ty = if target.is_32bit() {
            IrType::U32
        } else {
            IrType::U64
        };
        for compare_ty in [
            IrType::Ptr,
            IrType::I32,
            IrType::U32,
            IrType::I64,
            IrType::U64,
            IrType::I16,
            IrType::I128,
            IrType::F64,
        ] {
            let mut m = head_test_module();
            let instructions = &mut m.functions[0].blocks[0].instructions;
            if let Instruction::Call { info, .. } = &mut instructions[0] {
                info.arg_types[2] = size_ty;
            }
            if let Instruction::Cmp { ty, .. } = &mut instructions[1] {
                *ty = compare_ty;
            }
            let expected = matches!(target, Target::X86_64 | Target::I686)
                && (compare_ty == IrType::Ptr
                    || (compare_ty.is_integer() && compare_ty.size() == size_ty.size()));
            assert_eq!(run(&mut m, target, false), usize::from(expected));
        }
    }
    for redefined in [Value(10), Value(20)] {
        let mut m = head_test_module();
        m.functions[0].blocks[0].instructions.insert(
            0,
            Instruction::Copy {
                dest: redefined,
                src: value(30),
            },
        );
        m.functions[0].blocks[0]
            .instructions
            .push(Instruction::InlineAsm {
                template: String::new(),
                outputs: vec![("=r".into(), redefined, None)],
                inputs: vec![],
                clobbers: vec![],
                operand_types: vec![IrType::Ptr],
                goto_labels: vec![],
                input_symbols: vec![],
                seg_overrides: vec![AddressSpace::Default],
            });
        assert_eq!(run(&mut m, Target::X86_64, false), 0);
    }
    let mut m = head_test_module();
    m.functions[0].blocks[0]
        .instructions
        .push(Instruction::Cmp {
            dest: Value(22),
            op: crate::ir::reexports::IrCmpOp::Ne,
            lhs: value(10),
            rhs: value(20),
            ty: IrType::Ptr,
        });
    assert_eq!(run(&mut m, Target::X86_64, false), 1);
}

#[test]
fn full_ordering_is_measured_x86_eight_bytes_not_generic_equality() {
    for target in [Target::X86_64, Target::Aarch64, Target::Riscv64] {
        for size_mode in [false, true] {
            for n in [2, 4, 8, 16, 32, 64] {
                let mut m = module(
                    &[],
                    vec![call(
                        "memcmp",
                        vec![value(10), value(11), number(n)],
                        vec![IrType::Ptr, IrType::Ptr, IrType::U64],
                        IrType::I32,
                    )],
                );
                let expected = target == Target::X86_64 && !size_mode && n == 8;
                assert_eq!(run(&mut m, target, size_mode), usize::from(expected));
                assert_eq!(
                    m.functions[0].blocks[0]
                        .instructions
                        .iter()
                        .filter(|i| matches!(
                            i,
                            Instruction::UnaryOp {
                                op: crate::ir::reexports::IrUnaryOp::Bswap,
                                ..
                            }
                        ))
                        .count(),
                    if expected { 2 } else { 0 }
                );
            }
        }
    }
}

#[test]
fn dynamic_literal_bounds_use_unsigned_comparisons_and_no_loads() {
    for (name, args, types, ret, comparison) in [
        (
            "strnlen",
            vec![value(0), value(10)],
            vec![IrType::Ptr, IrType::U64],
            IrType::U64,
            crate::ir::reexports::IrCmpOp::Ult,
        ),
        (
            "memchr",
            vec![value(0), number(100), value(10)],
            vec![IrType::Ptr, IrType::I32, IrType::U64],
            IrType::Ptr,
            crate::ir::reexports::IrCmpOp::Ugt,
        ),
    ] {
        let mut m = module(&["ab\0cd"], vec![call(name, args, types, ret)]);
        assert_eq!(run(&mut m, Target::X86_64, false), 1);
        let instructions = &m.functions[0].blocks[0].instructions;
        assert!(
            instructions
                .iter()
                .any(|i| matches!(i,Instruction::Cmp {op,ty:IrType::U64,..} if *op==comparison))
        );
        assert!(
            !instructions
                .iter()
                .any(|i| matches!(i, Instruction::Load { .. } | Instruction::Call { .. }))
        );
    }
    let mut absent = module(
        &["abc"],
        vec![call(
            "memchr",
            vec![value(0), number(120), value(10)],
            vec![IrType::Ptr, IrType::I32, IrType::U64],
            IrType::Ptr,
        )],
    );
    assert_eq!(run(&mut absent, Target::X86_64, false), 0);
}

#[test]
fn dynamic_needle_requires_bounded_immutable_storage_and_first_positions() {
    for (text, n, expected) in [
        ("abac\u{80}", 5, true),
        ("abcdx", 5, false),
        ("ab", 9, false),
        ("ab", 3, true),
    ] {
        let mut m = module(
            &[text],
            vec![call(
                "memchr",
                vec![value(0), value(10), number(n)],
                vec![IrType::Ptr, IrType::I32, IrType::U64],
                IrType::Ptr,
            )],
        );
        let mut small = copy_module(&m);
        assert_eq!(run(&mut m, Target::X86_64, false), usize::from(expected));
        assert_eq!(run(&mut small, Target::X86_64, true), 0);
        if expected {
            let offsets: Vec<_> = m.functions[0].blocks[0]
                .instructions
                .iter()
                .filter_map(|i| match i {
                    Instruction::GetElementPtr {
                        offset: Operand::Const(c),
                        ..
                    } => c.to_i64(),
                    _ => None,
                })
                .collect();
            assert!(
                !offsets.contains(&2) || text == "ab",
                "a duplicate byte must not displace the first match"
            );
            assert!(
                !m.functions[0].blocks[0]
                    .instructions
                    .iter()
                    .any(|i| matches!(i, Instruction::Load { .. }))
            );
        }
    }
}

#[test]
fn generated_vector_requirements_constrain_late_and_transitive_inlining() {
    use crate::common::types::{set_target_elf_machine, target_elf_machine};
    struct RestoreMachine(u16);
    impl Drop for RestoreMachine {
        fn drop(&mut self) {
            set_target_elf_machine(self.0);
        }
    }
    let _restore = RestoreMachine(target_elf_machine());
    set_target_elf_machine(62);
    let caller = |name: &str, callee: &str, attrs: &[&str]| {
        let mut f = module(&[], vec![call(callee, vec![], vec![], IrType::I32)])
            .functions
            .remove(0);
        f.name = name.into();
        f.target_features = attrs.iter().map(|s| (*s).to_string()).collect();
        f.next_label = 1;
        f
    };
    let has_vectors = |m: &IrModule, name: &str| {
        m.functions
            .iter()
            .find(|f| f.name == name)
            .unwrap()
            .blocks
            .iter()
            .flat_map(|b| &b.instructions)
            .any(|i| matches!(i, Instruction::Intrinsic { op, .. } if op.is_vector_op()))
    };
    for (isa, denied, granted) in [
        (X86Isa::SSE2, "no-sse2", "sse2"),
        (X86Isa::V3, "no-avx2", "avx2"),
        (X86Isa::V3, "no-avx", "avx2"),
        (X86Isa::V3, "arch=x86-64", "avx2"),
    ] {
        for transitive in [false, true] {
            let mut m = zero_test_module("memcmp", Some(64));
            let f = &mut m.functions[0];
            f.is_static = true;
            f.is_inline = true;
            f.is_always_inline = true;
            f.next_label = 1;
            for (id, name) in [(10, "left"), (11, "right")] {
                f.blocks[0].instructions.insert(
                    0,
                    Instruction::GlobalAddr {
                        dest: Value(id),
                        name: name.into(),
                    },
                );
            }
            assert_eq!(super::run(&mut m, Target::X86_64, false, isa), 1);
            let needs = m.functions[0].x86_isa_needs.relied;
            assert_ne!(needs, 0);
            let callee = if transitive {
                let mut wrapper = caller("wrapper", "probe", &[]);
                wrapper.is_static = true;
                wrapper.is_inline = true;
                wrapper.is_always_inline = true;
                m.functions.push(wrapper);
                "wrapper"
            } else {
                "probe"
            };
            m.functions.push(caller("narrow", callee, &[denied]));
            m.functions.push(caller("wide", callee, &[granted]));
            let mut erased = copy_module(&m);
            erased.functions[0].x86_isa_needs.relied = 0;
            crate::passes::inline::run(&mut m);
            assert!(
                !has_vectors(&m, "narrow"),
                "{denied}, transitive={transitive}"
            );
            assert!(has_vectors(&m, "wide"));
            assert_eq!(
                m.functions
                    .iter()
                    .find(|f| f.name == "wide")
                    .unwrap()
                    .x86_isa_needs
                    .relied
                    & needs,
                needs
            );
            if isa.ymm {
                // Without the generated AVX2 dependency, uses_fp_or_simd
                // alone permits these vectors in the SSE2-only caller.
                crate::passes::inline::run(&mut erased);
                assert!(
                    has_vectors(&erased, "narrow"),
                    "missing-dependency mutation was not exposed"
                );
            }
        }
    }
}

#[test]
fn packed_equality_is_exact_range_and_requires_the_resolved_function_isa() {
    use crate::ir::reexports::IntrinsicOp;
    for isa in [X86Isa::SSE2, X86Isa::V3] {
        for n in 17..=65 {
            let mut m = zero_test_module("memcmp", Some(n));
            assert_eq!(
                super::run(&mut m, Target::X86_64, false, isa),
                usize::from(n <= 64)
            );
            let wide = isa.ymm && matches!(n, 32 | 64);
            use crate::common::x86_features::X86Feature as F;
            let expected_need = if n > 64 {
                0
            } else {
                1 << if wide { F::Avx2 } else { F::Sse2 } as u8
            };
            assert_eq!(
                m.functions[0].x86_isa_needs.relied, expected_need,
                "generated vectors must not inline into a caller without their ISA"
            );
            let mut coverage = [0u8; 65];
            let mut loads = 0;
            for inst in &m.functions[0].blocks[0].instructions {
                if let Instruction::Intrinsic { op, args, .. } = inst {
                    let width = match op {
                        IntrinsicOp::VecLoadI8x16 => 16,
                        IntrinsicOp::VecLoadI8x32 => 32,
                        _ => continue,
                    };
                    assert_eq!(width, if wide { 32 } else { 16 });
                    let Operand::Const(offset) = args[1] else {
                        panic!("variable packet")
                    };
                    let offset = offset.to_i64().unwrap() as usize;
                    assert!(offset + width <= n as usize);
                    for byte in &mut coverage[offset..offset + width] {
                        *byte += 1;
                    }
                    loads += 1;
                }
            }
            if n <= 64 {
                if wide {
                    assert_eq!(loads, 2 * n as usize / 32);
                } else {
                    assert!((4..=8).contains(&loads));
                }
                assert!(coverage[..n as usize].iter().all(|&c| c >= 2));
            } else {
                assert_eq!(loads, 0);
            }
        }
    }
    for (isa, attrs, wide) in [
        (X86Isa::V3, vec![], true),
        (X86Isa::SSE2, vec![], false),
        (X86Isa::V3, vec!["no-avx2"], false),
        (X86Isa::V3, vec!["no-avx"], false),
        (X86Isa::NONE, vec!["avx2"], true),
        (X86Isa::V3, vec!["arch=x86-64"], false),
        (X86Isa::V3, vec!["avx2", "no-avx2"], false),
        (X86Isa::SSE2, vec!["no-avx2", "avx2"], true),
    ] {
        let mut m = zero_test_module("memcmp", Some(64));
        m.functions[0].target_features = attrs.into_iter().map(String::from).collect();
        assert_eq!(super::run(&mut m, Target::X86_64, false, isa), 1);
        assert_eq!(
            m.functions[0].blocks[0]
                .instructions
                .iter()
                .any(|i| matches!(
                    i,
                    Instruction::Intrinsic {
                        op: IntrinsicOp::VecLoadI8x32,
                        ..
                    }
                )),
            wide
        );
    }
    for (target, isa, attrs, size, expected) in [
        (Target::X86_64, X86Isa::SSE2, vec![], false, true),
        (Target::X86_64, X86Isa::SSE2, vec!["no-sse2"], false, false),
        (Target::X86_64, X86Isa::V3, vec!["no-sse"], false, false),
        (Target::X86_64, X86Isa::NONE, vec![], false, false),
        (Target::X86_64, X86Isa::NONE, vec!["sse2"], false, true),
        (Target::X86_64, X86Isa::V3, vec!["arch=x86-64"], false, true),
        (Target::X86_64, X86Isa::SSE2, vec![], true, false),
        (Target::I686, X86Isa::SSE2, vec![], false, false),
        (Target::Aarch64, X86Isa::SSE2, vec![], false, false),
        (Target::Riscv64, X86Isa::SSE2, vec![], false, false),
    ] {
        let mut m = zero_test_module("memcmp", Some(64));
        m.functions[0].target_features = attrs.into_iter().map(String::from).collect();
        assert_eq!(super::run(&mut m, target, size, isa), usize::from(expected));
    }
    for full_value_use in [false, true] {
        let mut m = zero_test_module("memcmp", Some(64));
        if full_value_use {
            m.functions[0].blocks[0].terminator = Terminator::Return(Some(value(20)));
        }
        assert_eq!(
            super::run(&mut m, Target::X86_64, false, X86Isa::SSE2),
            usize::from(!full_value_use)
        );
    }
}

#[test]
fn source_observation_of_proven_literal_needs_no_load_or_null_elision_fact() {
    let mut m = module(
        &["abac"],
        vec![
            call(
                "memchr",
                vec![value(0), value(11), number(4)],
                vec![IrType::Ptr, IrType::I32, IrType::U64],
                IrType::Ptr,
            ),
            Instruction::Cmp {
                dest: Value(21),
                op: crate::ir::reexports::IrCmpOp::Eq,
                lhs: value(20),
                rhs: value(0),
                ty: IrType::Ptr,
            },
        ],
    );
    m.functions[0].blocks[0].terminator = Terminator::Return(Some(value(21)));
    assert_eq!(run(&mut m, Target::X86_64, false), 1);
    assert!(
        !m.functions[0].blocks[0]
            .instructions
            .iter()
            .any(|i| matches!(
                i,
                Instruction::Load { .. } | Instruction::Select { .. } | Instruction::Call { .. }
            ))
    );
    assert!(matches!(
        last(&m),
        Instruction::Copy {
            dest: Value(21),
            src: Operand::Value(Value(20))
        }
    ));
}

#[test]
fn guarded_head_refuses_size_label_exhaustion_and_ambiguous_edges() {
    let mut m = head_test_module();
    assert_eq!(run(&mut m, Target::X86_64, true), 0);
    let mut m = head_test_module();
    m.functions[0].next_label = u32::MAX - 2;
    assert_eq!(run(&mut m, Target::X86_64, false), 0);
    assert_eq!(m.functions[0].next_label, u32::MAX - 2);
    let mut m = head_test_module();
    m.functions[0].blocks[0].source_spans = vec![crate::common::source::Span::dummy()];
    assert_eq!(run(&mut m, Target::X86_64, false), 0);
    assert_eq!(m.functions[0].blocks[0].source_spans.len(), 1);
    let mut m = head_test_module();
    m.functions[0].blocks[0]
        .instructions
        .push(Instruction::InlineAsm {
            template: String::new(),
            outputs: vec![],
            inputs: vec![],
            clobbers: vec![],
            operand_types: vec![],
            goto_labels: vec![("out".into(), BlockId(1))],
            input_symbols: vec![],
            seg_overrides: vec![],
        });
    assert_eq!(run(&mut m, Target::X86_64, false), 0);
    let mut m = head_test_module();
    m.functions[0].blocks[0].terminator = Terminator::IndirectBranch {
        target: value(30),
        possible_targets: vec![BlockId(0)],
    };
    assert_eq!(run(&mut m, Target::X86_64, false), 0);
}

#[test]
fn guarded_head_rehomes_successor_phi_and_preserves_instruction_provenance() {
    let mut m = head_test_module();
    let span = crate::common::source::Span::dummy();
    m.functions[0].blocks[0].source_spans = vec![span; 2];
    m.functions[0].blocks[0].source_inline_ids =
        vec![crate::ir::instruction::NO_INLINE_INSTANCE; 2];
    m.functions[0].blocks[0].terminator = Terminator::Branch(BlockId(1));
    m.functions[0].blocks.push(BasicBlock {
        label: BlockId(1),
        instructions: vec![Instruction::Phi {
            dest: Value(22),
            ty: IrType::I32,
            incoming: vec![(value(21), BlockId(0))],
        }],
        terminator: Terminator::Return(Some(value(22))),
        source_spans: vec![],
        source_inline_ids: vec![],
    });
    assert_eq!(run(&mut m, Target::X86_64, false), 1);
    let f = &m.functions[0];
    let join = f
        .blocks
        .iter()
        .find(|b| {
            b.instructions.iter().any(|i| {
                matches!(
                    i,
                    Instruction::Phi {
                        dest: Value(20),
                        ..
                    }
                )
            })
        })
        .unwrap();
    let successor = f.blocks.iter().find(|b| b.label == BlockId(1)).unwrap();
    assert!(
        matches!(&successor.instructions[0], Instruction::Phi { incoming, .. }
        if incoming == &vec![(value(21), join.label)])
    );
    for block in &f.blocks {
        assert!(block.source_spans.is_empty() || block.spans_parallel());
        assert!(block.inline_ids_consistent());
    }
    assert!(f.next_label > f.blocks.iter().map(|b| b.label.0).max().unwrap());
    assert_eq!(
        run(&mut m, Target::X86_64, false),
        0,
        "cold fallback cannot refold"
    );
}

#[test]
fn guarded_head_budget_survives_a_second_pass_and_multiple_calls_in_one_block() {
    let mut m = head_test_module();
    let call_template = m.functions[0].blocks[0].instructions[0].clone();
    m.functions[0].blocks[0].instructions.clear();
    for n in 0..5 {
        let mut call = call_template.clone();
        if let Instruction::Call { info, .. } = &mut call {
            info.dest = Some(Value(40 + 2 * n));
        }
        m.functions[0].blocks[0].instructions.extend([
            call,
            Instruction::Cmp {
                dest: Value(41 + 2 * n),
                op: crate::ir::reexports::IrCmpOp::Eq,
                lhs: value(40 + 2 * n),
                rhs: value(10),
                ty: IrType::Ptr,
            },
        ]);
    }
    m.functions[0].blocks[0].terminator = Terminator::Return(Some(value(49)));
    assert_eq!(run(&mut m, Target::X86_64, false), 4);
    assert_eq!(m.functions[0].blocks.len(), 13);
    assert_eq!(run(&mut m, Target::X86_64, false), 0);
    let calls: Vec<_> = m.functions[0]
        .blocks
        .iter()
        .flat_map(|b| &b.instructions)
        .filter_map(|i| {
            if let Instruction::Call { info, .. } = i {
                Some(info)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(calls.len(), 5);
    assert_eq!(calls.iter().filter(|info| info.assume_library).count(), 1);
}

#[test]
fn non_x86_64_equality_reduces_before_the_next_pair_of_loads() {
    for target in [Target::I686, Target::Aarch64, Target::Riscv64] {
        let size_ty = if target.is_32bit() {
            IrType::U32
        } else {
            IrType::U64
        };
        let mut m = module(
            &[],
            vec![
                call(
                    "memcmp",
                    vec![value(10), value(11), number(15)],
                    vec![IrType::Ptr, IrType::Ptr, size_ty],
                    IrType::I32,
                ),
                Instruction::Cmp {
                    dest: Value(21),
                    op: crate::ir::reexports::IrCmpOp::Eq,
                    lhs: value(20),
                    rhs: number(0),
                    ty: IrType::I32,
                },
            ],
        );
        m.functions[0].blocks[0].terminator = Terminator::Return(Some(value(21)));
        assert_eq!(run(&mut m, target, false), 1);
        let before_first_or = m.functions[0].blocks[0]
            .instructions
            .iter()
            .take_while(|i| {
                !matches!(
                    i,
                    Instruction::BinOp {
                        op: crate::ir::reexports::IrBinOp::Or,
                        ..
                    }
                )
            });
        assert_eq!(
            before_first_or
                .filter(|i| matches!(i, Instruction::Load { .. }))
                .count(),
            4
        );
    }
}
