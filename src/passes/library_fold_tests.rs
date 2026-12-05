use super::*;
use crate::common::types::AddressSpace;
use crate::ir::reexports::{BasicBlock, BlockId, Terminator};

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
            assert_eq!(run(&mut m, false), 1);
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
        for c in [0, 97, 98, 255] {
            let mut m = module(
                &["a\0b\u{ff}"],
                vec![call(
                    "memchr",
                    vec![value(0), number(c), number(n)],
                    vec![IrType::Ptr, IrType::I32, IrType::U64],
                    IrType::Ptr,
                )],
            );
            assert_eq!(run(&mut m, false), usize::from(n <= 5));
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
            assert_eq!(run(&mut m, narrow), 1);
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
                assert_eq!(run(&mut m, false), 1);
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
        assert_eq!(run(&mut m, false), 0);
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
        assert_eq!(run(&mut m, false), 0);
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
    assert_eq!(run(&mut m, false), 0);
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
        assert_eq!(run(&mut m, false), usize::from(folded), "{first}, {second}");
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
        assert_eq!(run(&mut m, false), 1);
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
        assert_eq!(run(&mut m, false), 1);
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
            assert_eq!(run(&mut m, false), usize::from(should_fold));
            if should_fold {
                assert_constant(&m, want);
            }
        }
    }
}

#[test]
fn unknown_nonzero_sizes_mutable_globals_and_negative_lengths_stay() {
    for size in [
        number(-1),
        value(10),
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
        assert_eq!(run(&mut m, false), 0);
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
    assert_eq!(run(&mut m, false), 0);
}
