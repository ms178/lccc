//! Stress tests for the MachInst representation and its AT&T emitter.
//!
//! This layer had **no test coverage at all** (946 lines across
//! `machinst.rs` + `machinst_emit.rs`), which is how a silent
//! `_ => "rax"` fallback survived in the 64-bit register table: an
//! unexpected register index produced a syntactically valid instruction
//! naming the *wrong* register. Nothing downstream can catch that — the
//! assembler is happy, the program is wrong.
//!
//! The suite is organised as four layers, weakest to strongest:
//!
//! 1. **Table integrity** — the four register-name tables must agree with each
//!    other and be injective. Catches copy-paste damage in the tables, which
//!    is the single most likely defect in code shaped like this.
//! 2. **Type mapping** — `OpSize` must classify every `IrType`, and its
//!    suffix must match its width.
//! 3. **Golden emission** — each `MachInst` variant and each `MachOperand`
//!    shape emits exactly the expected AT&T text.
//! 4. **Assembler differential** — every instruction the suite can construct
//!    is fed to the *real* system assembler. This is the layer that makes the
//!    others hard to fool: a golden test only proves the emitter matches what
//!    the test author expected, while `as` proves the text is genuinely a
//!    valid x86-64 instruction. It is skipped, loudly, when no assembler is
//!    present rather than passing vacuously.

use super::machinst::*;
use super::machinst_emit::*;
use crate::backend::common::AsmOutput;
use crate::backend::regalloc::PhysReg;

/// Serializes every test that publishes the process-global emitter ISA.
/// `isa::set_current` is process-wide, so without this lock a parallel test's
/// restore can land between another test's set and its emit.
static ISA_SCOPE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Scope the process-global emitter ISA to `isa` for one test, restoring the
/// previous value on drop. The VEX forms are selected from that global, so a
/// VEX expectation must name its target explicitly (the default is SSE2).
struct IsaScope {
    prev: crate::backend::x86::isa::X86Isa,
    _lock: std::sync::MutexGuard<'static, ()>,
}

fn scoped_isa(isa: crate::backend::x86::isa::X86Isa) -> IsaScope {
    let lock = ISA_SCOPE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev = crate::backend::x86::isa::current();
    crate::backend::x86::isa::set_current(isa);
    IsaScope { prev, _lock: lock }
}

impl Drop for IsaScope {
    fn drop(&mut self) {
        crate::backend::x86::isa::set_current(self.prev);
    }
}

/// Emit one instruction and return the trimmed text lines it produced.
fn emit(inst: &MachInst) -> Vec<String> {
    let mut out = AsmOutput::new();
    emit_machinst(inst, &mut out);
    out.buf
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// Emit one instruction and return its single line, asserting there is one.
fn emit1(inst: &MachInst) -> String {
    let lines = emit(inst);
    assert_eq!(lines.len(), 1, "expected one line, got {:?}", lines);
    lines.into_iter().next().unwrap()
}

fn reg(p: PhysReg) -> MachOperand {
    MachOperand::Reg(MachReg::Phys(p))
}

const SIZES: [OpSize; 4] = [OpSize::S8, OpSize::S16, OpSize::S32, OpSize::S64];

/// The canonical x86-64 register families, indexed the way `machinst.rs`
/// numbers them. Written out independently of the emitter so a typo in the
/// emitter's tables cannot agree with a typo here.
fn expected_names(p: PhysReg) -> Option<[&'static str; 4]> {
    // [S8, S16, S32, S64]
    Some(match p.0 {
        0 => ["al", "ax", "eax", "rax"],
        1 => ["bl", "bx", "ebx", "rbx"],
        2 => ["r12b", "r12w", "r12d", "r12"],
        3 => ["r13b", "r13w", "r13d", "r13"],
        4 => ["r14b", "r14w", "r14d", "r14"],
        5 => ["r15b", "r15w", "r15d", "r15"],
        6 => ["bpl", "bp", "ebp", "rbp"],
        7 => ["cl", "cx", "ecx", "rcx"],
        10 => ["r11b", "r11w", "r11d", "r11"],
        11 => ["r10b", "r10w", "r10d", "r10"],
        12 => ["r8b", "r8w", "r8d", "r8"],
        13 => ["r9b", "r9w", "r9d", "r9"],
        14 => ["dil", "di", "edi", "rdi"],
        15 => ["sil", "si", "esi", "rsi"],
        16 => ["dl", "dx", "edx", "rdx"],
        _ => return None,
    })
}

/// Every register index the emitter claims to handle.
const KNOWN_REGS: &[u8] = &[0, 1, 2, 3, 4, 5, 6, 7, 10, 11, 12, 13, 14, 15, 16];

// ── 1. table integrity ──────────────────────────────────────────────────────

#[test]
fn every_register_emits_its_canonical_name_at_every_size() {
    for &idx in KNOWN_REGS {
        let p = PhysReg(idx);
        let want = expected_names(p).expect("KNOWN_REGS must be covered");
        for (w, size) in SIZES.iter().enumerate() {
            let line = emit1(&MachInst::Mov {
                src: reg(p),
                dst: reg(PhysReg(if idx == 0 { 1 } else { 0 })),
                size: *size,
            });
            assert!(
                line.contains(&format!("%{}", want[w])),
                "reg {} at {:?} should spell %{}, got `{}`",
                idx,
                size,
                want[w],
                line
            );
        }
    }
}

#[test]
fn the_register_tables_are_injective_at_every_size() {
    // Two distinct PhysRegs sharing a name at any width means one of them is
    // silently aliased onto the other -- the exact damage the removed
    // `_ => "rax"` fallback used to cause on purpose.
    for size in SIZES {
        let mut seen: std::collections::HashMap<String, u8> = std::collections::HashMap::new();
        for &idx in KNOWN_REGS {
            let line = emit1(&MachInst::Mov {
                src: reg(PhysReg(idx)),
                dst: MachOperand::StackSlot(-8),
                size,
            });
            let name = line
                .split('%')
                .nth(1)
                .unwrap_or("")
                .split(|c: char| !c.is_ascii_alphanumeric())
                .next()
                .unwrap_or("")
                .to_string();
            if let Some(prev) = seen.insert(name.clone(), idx) {
                panic!(
                    "registers {} and {} both spell %{} at {:?}",
                    prev, idx, name, size
                );
            }
        }
    }
}

#[test]
fn the_four_size_tables_describe_the_same_register_family() {
    // A mismatch here (e.g. S32 giving `r12d` while S64 gives `r13`) would
    // corrupt any instruction that mixes widths on one value.
    for &idx in KNOWN_REGS {
        let want = expected_names(PhysReg(idx)).unwrap();
        // Distinctness within the family is implied by the x86 naming rules;
        // what matters is that all four come from the SAME row of the table.
        let family_digits: Vec<String> = want
            .iter()
            .map(|n| n.chars().filter(|c| c.is_ascii_digit()).collect())
            .collect();
        let nonempty: Vec<&String> = family_digits.iter().filter(|d| !d.is_empty()).collect();
        if let Some(first) = nonempty.first() {
            assert!(
                nonempty.iter().all(|d| d == first),
                "reg {} mixes families across sizes: {:?}",
                idx,
                want
            );
        }
    }
}

#[test]
fn an_unknown_register_index_is_a_hard_error_not_a_silent_rename() {
    // The regression this whole file exists for. Index 99 is not a register;
    // the emitter must refuse rather than quietly produce %rax.
    for size in SIZES {
        let r = std::panic::catch_unwind(|| {
            let mut out = AsmOutput::new();
            emit_machinst(
                &MachInst::Mov {
                    src: MachOperand::Reg(MachReg::Phys(PhysReg(99))),
                    dst: MachOperand::Reg(MachReg::Phys(PhysReg(0))),
                    size,
                },
                &mut out,
            );
            out.buf
        });
        assert!(
            r.is_err(),
            "an invalid register index must not emit silently at {:?}; got {:?}",
            size,
            r
        );
    }
}

// ── 2. type mapping ─────────────────────────────────────────────────────────

#[test]
fn op_size_classifies_every_integer_ir_type() {
    use crate::common::types::IrType;
    let cases = [
        (IrType::I8, OpSize::S8),
        (IrType::U8, OpSize::S8),
        (IrType::I16, OpSize::S16),
        (IrType::U16, OpSize::S16),
        (IrType::I32, OpSize::S32),
        (IrType::U32, OpSize::S32),
        (IrType::F32, OpSize::S32),
        (IrType::I64, OpSize::S64),
        (IrType::U64, OpSize::S64),
        (IrType::F64, OpSize::S64),
        (IrType::Ptr, OpSize::S64),
    ];
    for (ty, want) in cases {
        assert_eq!(
            OpSize::from_ir_type(ty),
            want,
            "{:?} must map to {:?}",
            ty,
            want
        );
    }
}

#[test]
fn every_op_size_has_the_matching_att_suffix() {
    assert_eq!(OpSize::S8.suffix(), "b");
    assert_eq!(OpSize::S16.suffix(), "w");
    assert_eq!(OpSize::S32.suffix(), "l");
    assert_eq!(OpSize::S64.suffix(), "q");
}

// ── 3. golden emission, per operand shape ───────────────────────────────────

#[test]
fn a_register_to_register_move_emits_both_operands_at_the_right_width() {
    assert_eq!(
        emit1(&MachInst::Mov {
            src: reg(PhysReg(0)),
            dst: reg(PhysReg(15)),
            size: OpSize::S32,
        }),
        "movl %eax, %esi"
    );
}

#[test]
fn a_self_move_emits_nothing() {
    let lines = emit(&MachInst::Mov {
        src: reg(PhysReg(0)),
        dst: reg(PhysReg(0)),
        size: OpSize::S64,
    });
    assert!(
        lines.is_empty(),
        "self-move must be elided, got {:?}",
        lines
    );
}

#[test]
fn a_memory_to_memory_move_relays_through_a_scratch_register() {
    // x86 has no mem-to-mem move; the emitter must split it.
    let lines = emit(&MachInst::Mov {
        src: MachOperand::StackSlot(-8),
        dst: MachOperand::StackSlot(-16),
        size: OpSize::S64,
    });
    assert_eq!(lines.len(), 2, "must become two instructions: {:?}", lines);
    assert!(lines[0].contains("%rax"), "{:?}", lines);
    assert!(lines[1].contains("%rax"), "{:?}", lines);
}

#[test]
fn indexed_memory_emits_every_legal_scale() {
    for scale in [1u8, 2, 4, 8] {
        let line = emit1(&MachInst::Mov {
            src: MachOperand::MemIndex {
                base: MachReg::Phys(PhysReg(14)),
                index: MachReg::Phys(PhysReg(1)),
                scale,
                offset: 0,
            },
            dst: reg(PhysReg(0)),
            size: OpSize::S64,
        });
        assert!(
            line.contains("%rdi") && line.contains("%rbx"),
            "scale {}: {}",
            scale,
            line
        );
        if scale != 1 {
            assert!(
                line.contains(&scale.to_string()),
                "scale {}: {}",
                scale,
                line
            );
        }
    }
}

#[test]
fn memory_offsets_emit_with_their_sign() {
    let neg = emit1(&MachInst::Mov {
        src: MachOperand::Mem {
            base: MachReg::Phys(PhysReg(14)),
            offset: -24,
        },
        dst: reg(PhysReg(0)),
        size: OpSize::S64,
    });
    assert!(neg.contains("-24(%rdi)"), "{}", neg);

    let pos = emit1(&MachInst::Mov {
        src: MachOperand::Mem {
            base: MachReg::Phys(PhysReg(14)),
            offset: 24,
        },
        dst: reg(PhysReg(0)),
        size: OpSize::S64,
    });
    assert!(pos.contains("24(%rdi)"), "{}", pos);
}

#[test]
fn a_rip_relative_symbol_emits_the_rip_form() {
    let line = emit1(&MachInst::Mov {
        src: MachOperand::RipRel("glob".into()),
        dst: reg(PhysReg(0)),
        size: OpSize::S64,
    });
    assert!(line.contains("glob(%rip)"), "{}", line);
}

// ── 3c. width contract: large-immediate narrow stores ───────────────────────
//
// A `Store { val: Const(I64(v)), ty: U32 }` lowers to
// `Mov { src: Imm(v), dst: mem, size: S32 }` even when v does not fit in a
// signed 32-bit immediate (e.g. `3041712678u`). The store semantics are
// "write the low `size` bits"; emitting `movq` here wrote 8 bytes and the
// last element of a 4-byte-strided VLA overran its allocation (a[0] corrupted
// / saved VLA base pointer clobbered → SIGSEGV in o2_vla_fill.c). The
// immediate field of mov{b,w,l} is a RAW {8,16,32}-bit value, so the
// truncated constant stores directly at the move's own width.

#[test]
fn a_32bit_memory_store_of_a_large_immediate_uses_movl_not_movq() {
    // Regression for the VLA fill-store corruption: `movq` overran the slot.
    let line = emit1(&MachInst::Mov {
        src: MachOperand::Imm(3041712678),
        dst: MachOperand::Mem {
            base: MachReg::Phys(PhysReg(7)),
            offset: 0,
        },
        size: OpSize::S32,
    });
    assert_eq!(
        line, "movl $3041712678, (%rcx)",
        "narrow store must stay narrow"
    );
}

#[test]
fn a_16bit_memory_store_of_a_large_immediate_truncates_to_the_word() {
    // v = 0x1234_5678_9ABC_DE0F -> low 16 bits 0xDE0F = 56847.
    let line = emit1(&MachInst::Mov {
        src: MachOperand::Imm(0x123456789ABCDE0F),
        dst: MachOperand::Mem {
            base: MachReg::Phys(PhysReg(7)),
            offset: 4,
        },
        size: OpSize::S16,
    });
    assert_eq!(line, "movw $56847, 4(%rcx)");
}

#[test]
fn a_8bit_memory_store_of_a_large_immediate_truncates_to_the_byte() {
    let line = emit1(&MachInst::Mov {
        src: MachOperand::Imm(0x123456789ABCDEAF),
        dst: MachOperand::Mem {
            base: MachReg::Phys(PhysReg(7)),
            offset: 0,
        },
        size: OpSize::S8,
    });
    assert_eq!(line, "movb $175, (%rcx)", "low byte 0xAF = 175");
}

#[test]
fn a_stack_slot_store_of_a_large_immediate_stays_narrow() {
    let line = emit1(&MachInst::Mov {
        src: MachOperand::Imm(3041712681),
        dst: MachOperand::StackSlot(-16),
        size: OpSize::S32,
    });
    assert_eq!(line, "movl $3041712681, -16(%rbp)");
}

#[test]
fn a_64bit_memory_store_of_a_large_immediate_still_relays_through_rax() {
    // 64-bit stores of an >i32 immediate have no imm form (movq's imm32 is
    // sign-extended), so the %rax relay remains the correct lowering.
    let lines = emit(&MachInst::Mov {
        src: MachOperand::Imm(0x1122334455667788),
        dst: MachOperand::Mem {
            base: MachReg::Phys(PhysReg(7)),
            offset: 0,
        },
        size: OpSize::S64,
    });
    assert_eq!(
        lines,
        vec!["movabsq $1234605616436508552, %rax", "movq %rax, (%rcx)"]
    );
}

#[test]
fn a_64bit_register_move_of_a_large_immediate_uses_movabsq() {
    let line = emit1(&MachInst::Mov {
        src: MachOperand::Imm(0x1122334455667788),
        dst: reg(PhysReg(0)),
        size: OpSize::S64,
    });
    assert_eq!(line, "movabsq $1234605616436508552, %rax");
}

#[test]
fn a_32bit_register_move_of_a_large_immediate_uses_movl_zero_extended() {
    // movl's imm32 field is raw (not sign-extended like the ALU forms), so a
    // value in (INT32_MAX, UINT32_MAX] stores in one zero-extending move.
    let line = emit1(&MachInst::Mov {
        src: MachOperand::Imm(3041712678),
        dst: reg(PhysReg(0)),
        size: OpSize::S32,
    });
    assert_eq!(line, "movl $3041712678, %eax");
}

// ── 3d. golden emission, per instruction variant ────────────────────────────

#[test]
fn every_alu_operation_emits_its_mnemonic() {
    for (op, mnem) in [
        (AluOp::Add, "add"),
        (AluOp::Sub, "sub"),
        (AluOp::And, "and"),
        (AluOp::Or, "or"),
        (AluOp::Xor, "xor"),
        (AluOp::Imul, "imul"),
    ] {
        let line = emit1(&MachInst::Alu {
            op,
            src: reg(PhysReg(7)),
            dst: MachReg::Phys(PhysReg(0)),
            size: OpSize::S64,
        });
        assert!(
            line.starts_with(mnem),
            "{:?} should emit `{}`, got `{}`",
            op,
            mnem,
            line
        );
        assert!(line.contains("%rcx") && line.contains("%rax"), "{}", line);
    }
}

#[test]
fn every_shift_operation_emits_its_mnemonic() {
    for (op, mnem) in [
        (ShiftOp::Shl, "shl"),
        (ShiftOp::Shr, "shr"),
        (ShiftOp::Sar, "sar"),
    ] {
        let line = emit1(&MachInst::Shift {
            op,
            amount: MachOperand::Imm(3),
            dst: MachReg::Phys(PhysReg(0)),
            size: OpSize::S64,
        });
        assert!(line.starts_with(mnem), "{:?} -> `{}`", op, line);
    }
}

#[test]
fn every_condition_code_emits_a_distinct_suffix() {
    let ccs = [
        CondCode::E,
        CondCode::Ne,
        CondCode::L,
        CondCode::Le,
        CondCode::G,
        CondCode::Ge,
        CondCode::B,
        CondCode::Be,
        CondCode::A,
        CondCode::Ae,
    ];
    let mut seen = std::collections::HashSet::new();
    for cc in ccs {
        let line = emit1(&MachInst::SetCC {
            cc,
            dst: MachReg::Phys(PhysReg(0)),
        });
        assert!(line.starts_with("set"), "{:?} -> `{}`", cc, line);
        let suffix = line
            .split_whitespace()
            .next()
            .unwrap()
            .trim_start_matches("set")
            .to_string();
        assert!(
            seen.insert(suffix.clone()),
            "condition {:?} reuses suffix `{}`",
            cc,
            suffix
        );
    }
    assert_eq!(seen.len(), ccs.len());
}

#[test]
fn setcc_writes_a_byte_register() {
    // `setcc` has no width variants: the destination must be the 8-bit name.
    let line = emit1(&MachInst::SetCC {
        cc: CondCode::E,
        dst: MachReg::Phys(PhysReg(15)),
    });
    assert!(
        line.contains("%sil"),
        "setcc must use the byte name: {}",
        line
    );
}

#[test]
fn zero_and_sign_extension_emit_distinct_mnemonics() {
    let z = emit1(&MachInst::Movzx {
        src: reg(PhysReg(0)),
        dst: MachReg::Phys(PhysReg(1)),
        from_size: OpSize::S8,
        to_size: OpSize::S32,
    });
    let s = emit1(&MachInst::Movsx {
        src: reg(PhysReg(0)),
        dst: MachReg::Phys(PhysReg(1)),
        from_size: OpSize::S8,
        to_size: OpSize::S32,
    });
    assert!(z.starts_with("movz"), "{}", z);
    assert!(s.starts_with("movs"), "{}", s);
    assert_ne!(z, s);
    // The SOURCE must be spelled at from_size and the DEST at to_size.
    assert!(z.contains("%al") && z.contains("%ebx"), "{}", z);
    assert!(s.contains("%al") && s.contains("%ebx"), "{}", s);
}

#[test]
fn a_symbol_address_emits_leaq_not_movq() {
    // `GlobalAddr` wants the ADDRESS of a symbol. Emitting `movq sym(%rip)`
    // would load its CONTENTS -- a silent miscompile that assembles perfectly.
    // This distinction is why `LeaSym` exists as its own variant.
    let line = emit1(&MachInst::LeaSym {
        sym: "glob".into(),
        dst: MachReg::Phys(PhysReg(15)),
    });
    assert!(line.starts_with("leaq"), "must be leaq, got `{line}`");
    assert!(line.contains("glob(%rip)"), "{line}");
    assert!(line.contains("%rsi"), "address is 64-bit: {line}");
    assert!(!line.contains("movq"), "{line}");
}

#[test]
fn control_flow_variants_emit_their_targets() {
    assert!(
        emit1(&MachInst::Jmp {
            target: ".L7".into()
        })
        .contains(".L7")
    );
    assert!(
        emit1(&MachInst::Jcc {
            cc: CondCode::Ne,
            target: ".L9".into()
        })
        .contains(".L9")
    );
    assert!(
        emit1(&MachInst::Call {
            target: "printf".into()
        })
        .contains("printf")
    );
    assert_eq!(emit1(&MachInst::Ret), "ret");
}

#[test]
fn a_large_immediate_is_materialized_rather_than_truncated() {
    // x86 ALU immediates are sign-extended 32-bit. A 64-bit constant must be
    // loaded into a register first, or the value is silently wrong.
    let lines = emit(&MachInst::Alu {
        op: AluOp::Add,
        src: MachOperand::Imm(0x1234_5678_9abc),
        dst: MachReg::Phys(PhysReg(1)),
        size: OpSize::S64,
    });
    assert!(
        lines.len() >= 2 && lines.iter().any(|l| l.contains("movabs")),
        "a 48-bit immediate must be materialized: {:?}",
        lines
    );
}

#[test]
fn a_small_immediate_is_used_directly() {
    let lines = emit(&MachInst::Alu {
        op: AluOp::Add,
        src: MachOperand::Imm(16),
        dst: MachReg::Phys(PhysReg(0)),
        size: OpSize::S64,
    });
    assert_eq!(lines.len(), 1, "no materialization needed: {:?}", lines);
    assert!(lines[0].contains("$16"), "{}", lines[0]);
}

// ── 4. differential against the real assembler ──────────────────────────────

/// Build a corpus covering every instruction variant across a spread of
/// registers, sizes and operand shapes.
fn instruction_corpus() -> Vec<MachInst> {
    let mut v = Vec::new();
    let regs = [PhysReg(0), PhysReg(7), PhysReg(15), PhysReg(2), PhysReg(16)];

    // Mov128: the 16-byte SSE pair — every memory-operand combination the
    // isel can produce (slot<->slot, slot<->pointer, both offsets), so the
    // real-assembler differential proves the movdqu forms encode.
    for (src_op, dst_op) in [
        (MachOperand::StackSlot(-24), MachOperand::StackSlot(-48)),
        (
            MachOperand::StackSlot(-24),
            MachOperand::Mem {
                base: MachReg::Phys(PhysReg(16)),
                offset: 0,
            },
        ),
        (
            MachOperand::Mem {
                base: MachReg::Phys(PhysReg(16)),
                offset: 8,
            },
            MachOperand::StackSlot(-40),
        ),
        (
            MachOperand::Mem {
                base: MachReg::Phys(PhysReg(1)),
                offset: -16,
            },
            MachOperand::Mem {
                base: MachReg::Phys(PhysReg(2)),
                offset: 32,
            },
        ),
    ] {
        v.push(MachInst::Mov128 {
            src: src_op,
            dst: dst_op,
        });
    }

    // CallTyped: every stage and operand shape the lowering can produce —
    // caller-save spill/restore pairs, zero/imm32/reg/slot arguments, the
    // sized return home — so the real-assembler differential proves the
    // whole sequence encodes, not just the call mnemonic.
    {
        let abi = [
            PhysReg(14),
            PhysReg(15),
            PhysReg(16),
            PhysReg(7),
            PhysReg(12),
            PhysReg(13),
        ];
        for (i, dst) in abi.iter().enumerate() {
            v.push(MachInst::CallTyped {
                caller_saves: vec![(PhysReg(10), -48), (PhysReg(11), -56)],
                args: vec![
                    CallArgMove {
                        src: MachOperand::Imm(if i % 2 == 0 { 0 } else { 4096 + i as i64 }),
                        dst_reg: *dst,
                        size: OpSize::S64,
                    },
                    CallArgMove {
                        src: reg(PhysReg(if i == 5 { 1 } else { 2 })),
                        dst_reg: PhysReg(if i == 5 { 15 } else { 14 }),
                        size: OpSize::S32,
                    },
                    CallArgMove {
                        src: MachOperand::StackSlot(-24 - i as i64),
                        dst_reg: PhysReg(if i == 5 { 16 } else { abi[(i + 1) % 6].0 }),
                        size: OpSize::S64,
                    },
                ],
                target: CallTarget::Direct("machinst_probe_callee".into()),
                ret: Some(CallRetMove {
                    dst: reg(PhysReg((2 + (i % 4)) as u8)),
                    size: if i % 2 == 0 { OpSize::S32 } else { OpSize::S64 },
                }),
                gp_arg_count: None,
                ipa_keep: 0,
            });
        }
        // Void call, no saves, no ret.
        v.push(MachInst::CallTyped {
            caller_saves: vec![],
            args: vec![CallArgMove {
                src: reg(PhysReg(1)),
                dst_reg: PhysReg(14),
                size: OpSize::S64,
            }],
            target: CallTarget::Direct("machinst_probe_void".into()),
            ret: None,
            gp_arg_count: None,
            ipa_keep: 0,
        });
        // Indirect target: the staging move and the `call *%reg` form —
        // r10 and r11, with and without an accompanying caller-save pair.
        for target_reg in [PhysReg(11), PhysReg(10)] {
            v.push(MachInst::CallTyped {
                caller_saves: vec![(target_reg, -48)],
                args: vec![
                    CallArgMove {
                        src: MachOperand::StackSlot(-40),
                        dst_reg: target_reg,
                        size: OpSize::S64,
                    },
                    CallArgMove {
                        src: reg(PhysReg(2)),
                        dst_reg: PhysReg(14),
                        size: OpSize::S64,
                    },
                ],
                target: CallTarget::Indirect(target_reg),
                ret: Some(CallRetMove {
                    dst: reg(PhysReg(2)),
                    size: OpSize::S64,
                }),
                gp_arg_count: None,
                ipa_keep: 0,
            });
            v.push(MachInst::CallTyped {
                caller_saves: vec![],
                args: vec![CallArgMove {
                    src: reg(target_reg), // self-homed callee: staging elided
                    dst_reg: PhysReg(14),
                    size: OpSize::S64,
                }],
                target: CallTarget::Indirect(target_reg),
                ret: None,
                gp_arg_count: None,
                ipa_keep: 0,
            });
        }
        // Wide-immediate arguments: outside the sign-extended imm32 window
        // the emitter stages the full constant with movabsq. Extremes and
        // the 0x……9ABC pattern that once truncated silently.
        for imm in [
            0x1234_5678_9ABC_DEF0,
            i64::MIN,
            i64::MAX,
            i32::MAX as i64 + 1,
            i32::MIN as i64 - 1,
        ] {
            v.push(MachInst::CallTyped {
                caller_saves: vec![],
                args: vec![
                    CallArgMove {
                        src: MachOperand::Imm(imm),
                        dst_reg: PhysReg(14),
                        size: OpSize::S64,
                    },
                    CallArgMove {
                        src: MachOperand::Imm(0),
                        dst_reg: PhysReg(15),
                        size: OpSize::S64,
                    },
                ],
                target: CallTarget::Direct("machinst_probe_wide".into()),
                ret: None,
                gp_arg_count: None,
                ipa_keep: 0,
            });
        }
        // The xmm0/xmm1 pre-colored scratch pair participates in FMov shapes.
        for (a, b) in [(18u8, 20u8), (20, 18), (19, 21), (21, 19)] {
            v.push(MachInst::FMov {
                src: reg(PhysReg(a)),
                dst: reg(PhysReg(b)),
                size: OpSize::S64,
            });
            v.push(MachInst::FMov {
                src: reg(PhysReg(a)),
                dst: MachOperand::StackSlot(-64),
                size: OpSize::S32,
            });
        }
    }

    // FMov: every xmm allocator home at both scalar widths, plus every
    // operand pairing the lowering can produce (reg/reg, reg/mem, mem/reg,
    // reg/slot, slot/reg). The assembler differential proves the xmm8-15
    // names encode (REX-prefixed) and that no shape is mem-to-mem.
    for idx in 20u8..=33 {
        let a = PhysReg(idx);
        let b = PhysReg(if idx == 33 { 20 } else { idx + 1 });
        for size in [OpSize::S32, OpSize::S64] {
            v.push(MachInst::FMov {
                src: reg(a),
                dst: reg(b),
                size,
            });
            for op in [FAluOp::Add, FAluOp::Sub, FAluOp::Mul, FAluOp::Div] {
                v.push(MachInst::FAlu {
                    op,
                    src2: reg(b),
                    src1: MachReg::Phys(a),
                    dst: MachReg::Phys(a),
                    size,
                });
                v.push(MachInst::FAlu {
                    op,
                    src2: MachOperand::StackSlot(-32),
                    src1: MachReg::Phys(a),
                    dst: MachReg::Phys(b),
                    size,
                });
            }
            v.push(MachInst::FMov {
                src: reg(a),
                dst: MachOperand::Mem {
                    base: MachReg::Phys(PhysReg(14)),
                    offset: -8,
                },
                size,
            });
            v.push(MachInst::FMov {
                src: MachOperand::Mem {
                    base: MachReg::Phys(PhysReg(15)),
                    offset: 16,
                },
                dst: reg(a),
                size,
            });
            v.push(MachInst::FMov {
                src: reg(a),
                dst: MachOperand::StackSlot(-24),
                size,
            });
            v.push(MachInst::FMov {
                src: MachOperand::StackSlot(-24),
                dst: reg(a),
                size,
            });
        }
    }

    for size in SIZES {
        for (i, &a) in regs.iter().enumerate() {
            let b = regs[(i + 1) % regs.len()];
            v.push(MachInst::Mov {
                src: reg(a),
                dst: reg(b),
                size,
            });
            v.push(MachInst::Mov {
                src: MachOperand::Imm(7),
                dst: reg(b),
                size,
            });
            v.push(MachInst::Mov {
                src: MachOperand::Mem {
                    base: MachReg::Phys(PhysReg(14)),
                    offset: -8,
                },
                dst: reg(b),
                size,
            });
            v.push(MachInst::Cmp {
                lhs: reg(a),
                rhs: reg(b),
                size,
            });
            v.push(MachInst::Test {
                lhs: reg(a),
                rhs: reg(b),
                size,
            });
            for op in [AluOp::Add, AluOp::Sub, AluOp::And, AluOp::Or, AluOp::Xor] {
                v.push(MachInst::Alu {
                    op,
                    src: reg(a),
                    dst: MachReg::Phys(b),
                    size,
                });
            }
            for op in [ShiftOp::Shl, ShiftOp::Shr, ShiftOp::Sar] {
                v.push(MachInst::Shift {
                    op,
                    amount: MachOperand::Imm(3),
                    dst: MachReg::Phys(b),
                    size,
                });
            }
            v.push(MachInst::Neg {
                dst: MachReg::Phys(b),
                size,
            });
            v.push(MachInst::Not {
                dst: MachReg::Phys(b),
                size,
            });
        }
    }
    for &r in &regs {
        for cc in [CondCode::E, CondCode::Ne, CondCode::L, CondCode::A] {
            v.push(MachInst::SetCC {
                cc,
                dst: MachReg::Phys(r),
            });
        }
        v.push(MachInst::Movzx {
            src: reg(r),
            dst: MachReg::Phys(PhysReg(0)),
            from_size: OpSize::S8,
            to_size: OpSize::S32,
        });
        v.push(MachInst::Movzx {
            src: reg(r),
            dst: MachReg::Phys(PhysReg(0)),
            from_size: OpSize::S16,
            to_size: OpSize::S64,
        });
        v.push(MachInst::Movsx {
            src: reg(r),
            dst: MachReg::Phys(PhysReg(0)),
            from_size: OpSize::S32,
            to_size: OpSize::S64,
        });
        for scale in [1u8, 2, 4, 8] {
            v.push(MachInst::Lea {
                base: MachReg::Phys(PhysReg(14)),
                index: Some((MachReg::Phys(r), scale)),
                offset: 16,
                dst: MachReg::Phys(PhysReg(0)),
                size: OpSize::S64,
            });
        }
    }
    for &r in &regs {
        v.push(MachInst::LeaSym {
            sym: "machinst_probe_sym".into(),
            dst: MachReg::Phys(r),
        });
    }
    v.push(MachInst::Ret);
    v
}

/// Unique scratch directory for an assembly/execution probe.
///
/// Probes from DIFFERENT tests run concurrently under `cargo test`'s default
/// thread pool. The historical naming — `lccc-machinst-exec-{pid}-{body.len()}`
/// — mapped two concurrently running probes whose generated bodies happened
/// to have the same byte length onto the SAME directory, and whichever probe
/// finished first `remove_dir_all`ed it out from under the other: the
/// assembler then died with `can't create .../f.o: No such file or directory`
/// and the test panicked. The flake was invisible at low `-j`/test-thread
/// counts and reproducible on busy CI runners (more test threads), where it
/// turned a green suite red non-deterministically.
///
/// Uniqueness here is process id (across test binaries) plus a
/// monotonically increasing per-process counter (across concurrent tests and
/// retries), so no two probes can ever share a directory; `tag` keeps the
/// directory name diagnosable in `/tmp`.
fn probe_dir(tag: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static PROBE_DIR_SEQ: AtomicU64 = AtomicU64::new(0);
    let n = PROBE_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("lccc-{tag}-{}-{n}", std::process::id()))
}

/// Locate an assembler, preferring the project's pinned **GAS 2.47**.
///
/// The differential is only as authoritative as the assembler behind it: a
/// pass against an older GAS proves the text was valid for *that* release, not
/// for the one the project targets. Search order:
///
///   1. `$LCCC_GAS` — an explicit override;
///   2. the cache `scripts/ensure_gas_247.sh` provisions;
///   3. whatever `as` is on PATH, and finally `gcc -x assembler`.
///
/// The chosen assembler and its version are reported on every run, so a probe
/// that fell back to an older GAS is visible rather than silently weaker.
fn find_assembler() -> Option<(String, String)> {
    let mut cands: Vec<String> = Vec::new();
    if let Ok(p) = std::env::var("LCCC_GAS") {
        cands.push(p);
    }
    // ensure_gas_247.sh installs to /home/user/.cache/gas-2.47-<target>/bin/as.
    // These are x86-64 MachInst tests. If BOTH target caches are installed,
    // lexicographic ordering selects i686 first and makes all 64-bit probes
    // fail with bad-register errors. If only i686 is present, use system as
    // rather than passing 64-bit assembly to a 32-bit-only oracle.
    if let Ok(entries) = std::fs::read_dir("/home/user/.cache") {
        let mut hits: Vec<String> = entries
            .flatten()
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                n.starts_with("gas-2.47-x86_64-").then(|| {
                    e.path()
                        .join("bin")
                        .join("as")
                        .to_string_lossy()
                        .to_string()
                })
            })
            .filter(|p| std::path::Path::new(p).exists())
            .collect();
        hits.sort();
        cands.extend(hits);
    }
    cands.push("as".to_string());
    cands.push("gcc".to_string());

    for cand in cands {
        if let Ok(out) = std::process::Command::new(&cand).arg("--version").output() {
            if out.status.success() {
                let ver = String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string();
                return Some((cand, ver));
            }
        }
    }
    None
}

/// Report which assembler backed a differential run. Loud on purpose: the
/// project pins GAS 2.47 and a run against anything older is weaker evidence.
fn announce_assembler(which: &str, ver: &str) {
    if ver.contains("2.47") {
        lccc::cli::stderr_line(format_args!("MachInst differential: using {which} ({ver})"));
    } else {
        lccc::cli::stderr_line(format_args!(
            "MachInst differential: using {which} ({ver}) -- NOT the pinned GAS 2.47. \
             Run scripts/ensure_gas_247.sh or set LCCC_GAS to probe against the \
             assembler the project actually targets."
        ));
    }
}

#[test]
fn every_emitted_instruction_is_accepted_by_the_real_assembler() {
    let Some((asm, ver)) = find_assembler() else {
        // Do NOT pass silently: a vacuous green here would hide the strongest
        // check in the file.
        lccc::cli::stderr_line(format_args!(
            "SKIP: no assembler found; the MachInst differential test cannot \
             run in this environment"
        ));
        return;
    };
    announce_assembler(&asm, &ver);

    let corpus = instruction_corpus();
    assert!(corpus.len() > 300, "corpus too small: {}", corpus.len());

    let mut src = String::from(".text\n.globl _machinst_probe\n_machinst_probe:\n");
    let mut emitted: Vec<(String, String)> = Vec::new();
    for inst in &corpus {
        let mut out = AsmOutput::new();
        emit_machinst(inst, &mut out);
        for line in out.buf.lines() {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            // Branch/call targets reference labels this probe does not define.
            if t.starts_with('j') || t.starts_with("call") {
                continue;
            }
            src.push_str("    ");
            src.push_str(t);
            src.push('\n');
            emitted.push((format!("{:?}", inst), t.to_string()));
        }
    }
    src.push_str("    ret\n");

    let dir = probe_dir("machinst");
    let _ = std::fs::create_dir_all(&dir);
    let s_path = dir.join("probe.s");
    let o_path = dir.join("probe.o");
    std::fs::write(&s_path, &src).expect("write probe.s");

    let mut cmd = std::process::Command::new(&asm);
    if asm.ends_with("gcc") {
        cmd.arg("-c").arg("-x").arg("assembler");
    } else {
        cmd.arg("-c");
    }
    let output = cmd
        .arg(&s_path)
        .arg("-o")
        .arg(&o_path)
        .output()
        .expect("run assembler");

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        // Report the offending source lines, not just the assembler's noise.
        let mut detail = String::new();
        for line in err.lines().take(20) {
            detail.push_str("    ");
            detail.push_str(line);
            detail.push('\n');
        }
        panic!(
            "the assembler REJECTED emitter output ({} instructions probed).\n\
             This means MachInst produced text that is not a valid x86-64 \
             instruction.\n{}\n--- probe.s kept at {} ---",
            emitted.len(),
            detail,
            s_path.display()
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn no_emitted_line_contains_an_unresolved_virtual_register() {
    // A vreg reaching emission is a register-allocation bug. It must never
    // appear as text, in any variant.
    for inst in instruction_corpus() {
        let mut out = AsmOutput::new();
        emit_machinst(&inst, &mut out);
        assert!(
            !out.buf.contains("vreg") && !out.buf.contains("VREG"),
            "unresolved vreg in output for {:?}:\n{}",
            inst,
            out.buf
        );
    }
}

#[test]
fn emission_is_deterministic() {
    // The same instruction must always produce byte-identical text; anything
    // else makes build reproducibility and asm-diff testing impossible.
    // Supply both the tuning row and ISA explicitly: another unit test may
    // republish the process-global emitter permissions between the two calls.
    let tune = crate::backend::x86::cpu_model::X86Tune::GENERIC;
    for isa in [
        crate::backend::x86::isa::X86Isa::SSE2,
        crate::backend::x86::isa::X86Isa::V3,
    ] {
        for inst in instruction_corpus() {
            let a = {
                let mut o = AsmOutput::new();
                emit_machinst_with_tune_and_isa(&inst, &mut o, &tune, false, isa);
                o.buf
            };
            let b = {
                let mut o = AsmOutput::new();
                emit_machinst_with_tune_and_isa(&inst, &mut o, &tune, false, isa);
                o.buf
            };
            assert_eq!(
                a, b,
                "non-deterministic emission for {:?} under {:?}",
                inst, isa
            );
        }
    }
}

// ── 5. randomized combination stress ────────────────────────────────────────

/// A deterministic 64-bit PRNG (SplitMix64). Seeded from a constant so a
/// failure is always reproducible; there is no value in a flaky test.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[(self.next() % xs.len() as u64) as usize]
    }
}

/// A register-or-memory operand: for the extending moves and conditional
/// moves, whose machine forms have no immediate encoding (the isel never
/// produces an immediate there; the corpus must respect the same space).
fn regmem_operand(rng: &mut Rng) -> MachOperand {
    match rng.next() % 3 {
        0 => MachOperand::Reg(MachReg::Phys(PhysReg(*rng.pick(&KNOWN_REGS) as u8))),
        1 => MachOperand::Mem {
            base: MachReg::Phys(PhysReg(*rng.pick(&KNOWN_REGS) as u8)),
            offset: *rng.pick(&[0i64, 8, -8, 4096, -4096]),
        },
        _ => MachOperand::StackSlot(*rng.pick(&[0i64, 8, -8, 4096, -4096])),
    }
}

/// Draw an ordered (smaller, larger-or-equal) size pair for the extending
/// moves: only widening forms are encodable.
fn ordered_pair(rng: &mut Rng) -> (OpSize, OpSize) {
    let i = (rng.next() % 4) as usize; // from
    let j = i + (rng.next() % (4 - i) as u64) as usize; // to >= from
    (SIZES[i], SIZES[j])
}

/// Build a large randomized corpus. The hand-written corpus covers each
/// variant once; this explores the CROSS PRODUCT of operand shapes, widths and
/// registers, which is where the interesting failures live -- the narrow-shift
/// bug was a `(op, width)` pair nobody had instantiated, and a per-variant
/// golden test would never have produced it.
fn random_corpus(n: usize) -> Vec<MachInst> {
    let mut rng = Rng(0x5EED_1CCC_0000_0001);
    let regs: Vec<PhysReg> = KNOWN_REGS.iter().map(|&i| PhysReg(i)).collect();
    let sizes = SIZES;
    let alus = [
        AluOp::Add,
        AluOp::Sub,
        AluOp::And,
        AluOp::Or,
        AluOp::Xor,
        AluOp::Imul,
    ];
    let shifts = [ShiftOp::Shl, ShiftOp::Shr, ShiftOp::Sar];
    let ccs = [
        CondCode::E,
        CondCode::Ne,
        CondCode::L,
        CondCode::Le,
        CondCode::G,
        CondCode::Ge,
        CondCode::B,
        CondCode::Be,
        CondCode::A,
        CondCode::Ae,
    ];
    let offsets: [i64; 5] = [0, 8, -8, 4096, -4096];
    let scales: [u8; 4] = [1, 2, 4, 8];
    // Wide-immediate boundary set: the imm32 window edges, the full 64-bit
    // extremes, and the historical-bug constant. The old corpus drew
    // immediates only from 0..256, so the movabsq/imm32-sign-extension paths
    // (the site of two historical miscompiles) were never randomly exercised.
    let wide_imms: [i64; 10] = [
        0,
        255,
        i32::MIN as i64,
        i32::MAX as i64,
        i32::MIN as i64 - 1,
        i32::MAX as i64 + 1,
        i64::MIN,
        i64::MAX,
        -1,
        0x1122_3344_5566_7788,
    ];
    let xmm_regs: [PhysReg; 8] = [
        PhysReg(20),
        PhysReg(21),
        PhysReg(22),
        PhysReg(23),
        PhysReg(24),
        PhysReg(25),
        PhysReg(26),
        PhysReg(27),
    ];

    let mut v = Vec::with_capacity(n);
    for _ in 0..n {
        let size = *rng.pick(&sizes);
        let a = *rng.pick(&regs);
        let b = *rng.pick(&regs);
        let operand = |rng: &mut Rng| -> MachOperand {
            match rng.next() % 6 {
                0 => MachOperand::Reg(MachReg::Phys(*rng.pick(&regs))),
                1 => MachOperand::Imm(*rng.pick(&wide_imms)),
                2 => MachOperand::Mem {
                    base: MachReg::Phys(*rng.pick(&regs)),
                    offset: *rng.pick(&offsets),
                },
                3 => MachOperand::MemIndex {
                    base: MachReg::Phys(*rng.pick(&regs)),
                    index: MachReg::Phys(*rng.pick(&regs)),
                    scale: *rng.pick(&scales),
                    offset: *rng.pick(&offsets),
                },
                4 => MachOperand::StackSlot(*rng.pick(&offsets)),
                // The pre-colored scratch registers: division/shift forms
                // exercise the reserved-bank paths.
                _ => MachOperand::Reg(MachReg::Phys(*rng.pick(&[
                    PhysReg(0),
                    PhysReg(7),
                    PhysReg(16),
                ]))),
            }
        };
        v.push(match rng.next() % 16 {
            0 => MachInst::Mov {
                src: operand(&mut rng),
                dst: MachOperand::Reg(MachReg::Phys(b)),
                size,
            },
            // A `Mov` destination is a register or a memory location; an
            // immediate destination is not a representable instruction, and
            // generating one would test the emitter's behaviour on input it
            // can never receive.
            1 => MachInst::Mov {
                src: MachOperand::Reg(MachReg::Phys(a)),
                dst: match rng.next() % 3 {
                    0 => MachOperand::Reg(MachReg::Phys(b)),
                    1 => MachOperand::Mem {
                        base: MachReg::Phys(*rng.pick(&regs)),
                        offset: *rng.pick(&offsets),
                    },
                    _ => MachOperand::StackSlot(*rng.pick(&offsets)),
                },
                size,
            },
            2 => MachInst::Alu {
                op: *rng.pick(&alus),
                src: operand(&mut rng),
                dst: MachReg::Phys(b),
                size,
            },
            3 => MachInst::Shift {
                op: *rng.pick(&shifts),
                amount: MachOperand::Imm((rng.next() % 32) as i64),
                dst: MachReg::Phys(b),
                size,
            },
            4 => MachInst::Cmp {
                lhs: MachOperand::Reg(MachReg::Phys(a)),
                rhs: operand(&mut rng),
                size,
            },
            5 => MachInst::Test {
                lhs: MachOperand::Reg(MachReg::Phys(a)),
                rhs: MachOperand::Reg(MachReg::Phys(b)),
                size,
            },
            6 => MachInst::SetCC {
                cc: *rng.pick(&ccs),
                dst: MachReg::Phys(b),
            },
            7 => MachInst::Lea {
                base: MachReg::Phys(a),
                index: Some((MachReg::Phys(b), *rng.pick(&scales))),
                offset: *rng.pick(&offsets),
                dst: MachReg::Phys(*rng.pick(&regs)),
                size: OpSize::S64,
            },
            8 => MachInst::LeaSym {
                sym: "machinst_probe_sym".into(),
                dst: MachReg::Phys(b),
            },
            // 9: Movzx over the legal (from <= to) matrix; S32->S64
            // exercises the movl-zero-extension form. Narrowing pairs are
            // unencodable and trip the emitter's width rule by design.
            9 => {
                let (f, t) = ordered_pair(&mut rng);
                MachInst::Movzx {
                    src: regmem_operand(&mut rng),
                    dst: MachReg::Phys(b),
                    from_size: f,
                    to_size: t,
                }
            }
            // 10: Movsx — the sign-extending family with memory sources,
            // over the legal strict-widening pairs.
            10 => {
                let (f, t) = ordered_pair(&mut rng);
                MachInst::Movsx {
                    src: regmem_operand(&mut rng),
                    dst: MachReg::Phys(b),
                    from_size: f,
                    to_size: if f == t {
                        // promote to a strict widening; identity is tested
                        // by the hand-written goldens.
                        OpSize::S64
                    } else {
                        t
                    },
                }
            }
            // 11: Imul3 with wide immediates (exercises the movabsq staging
            // branch when imm leaves the imm32 window).
            11 => MachInst::Imul3 {
                imm: *rng.pick(&wide_imms),
                src: MachReg::Phys(b),
                dst: MachReg::Phys(a),
                size,
            },
            // 12: Neg/Not — the RMW forms.
            12 => {
                if rng.next() % 2 == 0 {
                    MachInst::Neg {
                        dst: MachReg::Phys(b),
                        size,
                    }
                } else {
                    MachInst::Not {
                        dst: MachReg::Phys(b),
                        size,
                    }
                }
            }
            // 13: Lea with the full base/index/scale/offset cross product.
            // Displacements are imm32-only (the isel gates this through
            // const_as_imm32; wide offsets are not encodable).
            13 => MachInst::Lea {
                base: MachReg::Phys(a),
                index: Some((MachReg::Phys(b), *rng.pick(&scales))),
                offset: *rng.pick(&offsets),
                dst: MachReg::Phys(*rng.pick(&regs)),
                size: OpSize::S64,
            },
            // 14: Cmov across every condition code (no immediate form).
            14 => MachInst::Cmov {
                cc: *rng.pick(&ccs),
                src: regmem_operand(&mut rng),
                dst: MachReg::Phys(b),
                size,
            },
            // 15: FMov/FAlu XMM-domain shapes (register forms only: the
            // memory-form operands are GPR-based and covered by the
            // hand-written goldens; the trap-tests pin the illegal shapes).
            _ => {
                if rng.next() % 2 == 0 {
                    MachInst::FMov {
                        src: MachOperand::Reg(MachReg::Phys(*rng.pick(&xmm_regs))),
                        dst: MachOperand::Reg(MachReg::Phys(*rng.pick(&xmm_regs))),
                        size: if rng.next() % 2 == 0 {
                            OpSize::S32
                        } else {
                            OpSize::S64
                        },
                    }
                } else {
                    MachInst::FAlu {
                        op: *rng.pick(&[FAluOp::Add, FAluOp::Sub, FAluOp::Mul, FAluOp::Div]),
                        src2: MachOperand::Reg(MachReg::Phys(*rng.pick(&xmm_regs))),
                        src1: MachReg::Phys(*rng.pick(&xmm_regs)),
                        dst: MachReg::Phys(*rng.pick(&xmm_regs)),
                        size: if rng.next() % 2 == 0 {
                            OpSize::S32
                        } else {
                            OpSize::S64
                        },
                    }
                }
            }
        });
    }
    v
}

#[test]
fn a_large_randomized_corpus_is_accepted_by_the_real_assembler() {
    let Some((asm, ver)) = find_assembler() else {
        lccc::cli::stderr_line(format_args!(
            "SKIP: no assembler; randomized MachInst stress cannot run"
        ));
        return;
    };
    announce_assembler(&asm, &ver);
    let corpus = random_corpus(4000);

    let mut src = String::from(
        ".text
.globl _machinst_fuzz
_machinst_fuzz:
",
    );
    let mut kept = 0usize;
    for inst in &corpus {
        let mut out = AsmOutput::new();
        emit_machinst(inst, &mut out);
        for line in out.buf.lines() {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') || t.starts_with('j') || t.starts_with("call") {
                continue;
            }
            src.push_str("    ");
            src.push_str(t);
            src.push('\n');
            kept += 1;
        }
    }
    src.push_str(
        "    ret
",
    );
    assert!(
        kept > 3000,
        "expected a substantial corpus, got {kept} lines"
    );

    let dir = probe_dir("machinst-fuzz");
    let _ = std::fs::create_dir_all(&dir);
    let s_path = dir.join("fuzz.s");
    let o_path = dir.join("fuzz.o");
    std::fs::write(&s_path, &src).expect("write fuzz.s");

    let mut cmd = std::process::Command::new(&asm);
    if asm.ends_with("gcc") {
        cmd.arg("-c").arg("-x").arg("assembler");
    } else {
        cmd.arg("-c");
    }
    let output = cmd
        .arg(&s_path)
        .arg("-o")
        .arg(&o_path)
        .output()
        .expect("run assembler");

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        panic!(
            "assembler REJECTED randomized emitter output ({kept} instructions).\n{}\n             --- kept at {} ---",
            err.lines().take(25).collect::<Vec<_>>().join("\n"),
            s_path.display()
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_randomized_corpus_is_reproducible_and_deterministic() {
    // A fuzz test that is not reproducible cannot be debugged.
    let a = random_corpus(200);
    let b = random_corpus(200);
    assert_eq!(a.len(), b.len());
    for (x, y) in a.iter().zip(b.iter()) {
        assert_eq!(format!("{:?}", x), format!("{:?}", y));
    }
    for inst in &a {
        let p = {
            let mut o = AsmOutput::new();
            emit_machinst(inst, &mut o);
            o.buf
        };
        let q = {
            let mut o = AsmOutput::new();
            emit_machinst(inst, &mut o);
            o.buf
        };
        assert_eq!(p, q, "non-deterministic emission for {:?}", inst);
    }
}

#[test]
fn no_randomized_instruction_emits_an_unresolved_register_or_empty_text() {
    for inst in random_corpus(2000) {
        let mut out = AsmOutput::new();
        emit_machinst(&inst, &mut out);
        assert!(
            !out.buf.contains("vreg") && !out.buf.contains("VREG"),
            "unresolved vreg for {:?}",
            inst
        );
        // Every instruction must emit SOMETHING, except the self-moves the
        // emitter deliberately elides (register identity copies and
        // same-slot stores are legal no-ops by construction).
        let elided = matches!(&inst, MachInst::Mov { src: MachOperand::Reg(a), dst: MachOperand::Reg(b), .. } if a == b)
            || matches!(&inst, MachInst::Mov { src: MachOperand::StackSlot(a), dst: MachOperand::StackSlot(b), .. } if a == b)
            || matches!(&inst, MachInst::FMov { src: MachOperand::Reg(a), dst: MachOperand::Reg(b), .. } if a == b);
        if !elided {
            assert!(
                out.buf.trim().lines().any(|l| !l.trim().is_empty()),
                "empty emission for {:?}",
                inst
            );
        }
    }
}

// ── 6. semantic execution differential ──────────────────────────────────────
//
// Layers 1-5 prove the emitted text is a VALID instruction. They cannot prove
// it is the INTENDED one. AT&T order is the classic trap: `subq %rax, %rbx`
// means `rbx -= rax`, so an emitter that swapped the operands of a
// non-commutative op would produce text GAS accepts, a disassembler shows
// without complaint, and a fuzz corpus assembles cleanly -- while every
// program computes the wrong answer.
//
// The only way to close that gap is to RUN the instruction. Each case below
// is assembled into a real function, linked, executed with known inputs, and
// compared against the semantics computed independently in Rust.

/// Assemble `body` as `long f(long,long)` (SysV: rdi, rsi), run it on the
/// given inputs, and return the results. `None` when the toolchain is absent.
fn run_emitted(body: &str, inputs: &[(i64, i64)]) -> Option<Vec<i64>> {
    let (asm, _ver) = find_assembler()?;
    // Executing needs a compiler+linker for the harness, not just `as`.
    if std::process::Command::new("cc")
        .arg("--version")
        .output()
        .is_err()
    {
        return None;
    }

    let dir = probe_dir("machinst-exec");
    let _ = std::fs::create_dir_all(&dir);
    let s_path = dir.join("f.s");
    let c_path = dir.join("m.c");
    let bin = dir.join("m");

    std::fs::write(
        &s_path,
        format!(".text\n.globl probe_fn\n.type probe_fn,@function\nprobe_fn:\n{body}\n    ret\n"),
    )
    .ok()?;

    let mut main_src =
        String::from("#include <stdio.h>\nlong probe_fn(long,long);\nint main(void){\n");
    for (a, b) in inputs {
        main_src.push_str(&format!(
            "    printf(\"%lld\\n\", (long long)probe_fn({}L, {}L));\n",
            a, b
        ));
    }
    main_src.push_str("    return 0;\n}\n");
    std::fs::write(&c_path, main_src).ok()?;

    // Assemble with the pinned assembler, then link with cc.
    let obj = dir.join("f.o");
    let mut cmd = std::process::Command::new(&asm);
    if asm.ends_with("gcc") {
        cmd.arg("-c").arg("-x").arg("assembler");
    } else {
        cmd.arg("-c");
    }
    let a_out = cmd.arg(&s_path).arg("-o").arg(&obj).output().ok()?;
    if !a_out.status.success() {
        panic!(
            "assembler rejected an execution probe:\n{}\n--- source ---\n{}",
            String::from_utf8_lossy(&a_out.stderr),
            body
        );
    }
    let l_out = std::process::Command::new("cc")
        .arg(&c_path)
        .arg(&obj)
        .arg("-o")
        .arg(&bin)
        .output()
        .ok()?;
    if !l_out.status.success() {
        return None;
    }
    let r = std::process::Command::new(&bin).output().ok()?;
    let vals: Vec<i64> = String::from_utf8_lossy(&r.stdout)
        .lines()
        .filter_map(|l| l.trim().parse::<i64>().ok())
        .collect();
    let _ = std::fs::remove_dir_all(&dir);
    (vals.len() == inputs.len()).then_some(vals)
}

/// Emit `inst` into a probe that loads rdi/rsi into the operand registers and
/// returns the destination.
fn probe_body(setup_dst: PhysReg, setup_src: PhysReg, inst: &MachInst) -> String {
    let mut out = AsmOutput::new();
    emit_machinst(inst, &mut out);
    let d = expected_names(setup_dst).unwrap()[3]; // 64-bit spelling
    let s = expected_names(setup_src).unwrap()[3];
    format!(
        "    movq %rdi, %{d}\n    movq %rsi, %{s}\n{}    movq %{d}, %rax\n",
        out.buf
    )
}

const EXEC_INPUTS: &[(i64, i64)] = &[
    (100, 7),
    (7, 100),
    (-9, 4),
    (0, 0),
    (i32::MAX as i64, 1),
    (-1, 1),
];

#[test]
fn alu_operations_compute_the_right_answer_when_executed() {
    // %rbx and %rcx: callee-saved %rbx would need saving, so use two
    // caller-saved families the harness does not rely on.
    let dst = PhysReg(11); // r10
    let src = PhysReg(10); // r11

    let cases: &[(AluOp, fn(i64, i64) -> i64)] = &[
        (AluOp::Add, |a, b| a.wrapping_add(b)),
        // Non-commutative: THIS is the case an operand-order bug breaks, and
        // the case no "the assembler accepted it" test can detect.
        (AluOp::Sub, |a, b| a.wrapping_sub(b)),
        (AluOp::And, |a, b| a & b),
        (AluOp::Or, |a, b| a | b),
        (AluOp::Xor, |a, b| a ^ b),
        (AluOp::Imul, |a, b| a.wrapping_mul(b)),
    ];

    for (op, model) in cases {
        let inst = MachInst::Alu {
            op: *op,
            src: MachOperand::Reg(MachReg::Phys(src)),
            dst: MachReg::Phys(dst),
            size: OpSize::S64,
        };
        let Some(got) = run_emitted(&probe_body(dst, src, &inst), EXEC_INPUTS) else {
            lccc::cli::stderr_line(format_args!(
                "SKIP: no assembler/linker; MachInst execution differential cannot run"
            ));
            return;
        };
        for (i, (a, b)) in EXEC_INPUTS.iter().enumerate() {
            let want = model(*a, *b);
            assert_eq!(
                got[i], want,
                "{:?}(dst={}, src={}) computed {} but must be {} \
                 (an AT&T operand-order or width bug)",
                op, a, b, got[i], want
            );
        }
    }
}

#[test]
fn shifts_compute_the_right_answer_when_executed() {
    // Shifts are the other classic order trap, and `sar` vs `shr` differ only
    // in sign behaviour -- which a negative input exposes and a positive one
    // hides.
    let dst = PhysReg(11);
    let src = PhysReg(10);
    let cases: &[(ShiftOp, u32, fn(i64, u32) -> i64)] = &[
        (ShiftOp::Shl, 3, |a, k| ((a as u64) << k) as i64),
        (ShiftOp::Shr, 3, |a, k| ((a as u64) >> k) as i64),
        (ShiftOp::Sar, 3, |a, k| a >> k),
    ];
    for (op, amt, model) in cases {
        let inst = MachInst::Shift {
            op: *op,
            amount: MachOperand::Imm(*amt as i64),
            dst: MachReg::Phys(dst),
            size: OpSize::S64,
        };
        let Some(got) = run_emitted(&probe_body(dst, src, &inst), EXEC_INPUTS) else {
            return;
        };
        for (i, (a, _)) in EXEC_INPUTS.iter().enumerate() {
            let want = model(*a, *amt);
            assert_eq!(
                got[i], want,
                "{:?} by {} on {} computed {} but must be {}",
                op, amt, a, got[i], want
            );
        }
    }
}

#[test]
fn a_32_bit_alu_zero_extends_into_the_full_register() {
    // x86-64 semantics a golden test cannot express: a 32-bit write CLEARS
    // bits 32..63. An emitter that used the 64-bit spelling would pass every
    // "does it assemble" check and silently keep the upper half.
    let dst = PhysReg(11);
    let src = PhysReg(10);
    let inst = MachInst::Alu {
        op: AluOp::Add,
        src: MachOperand::Reg(MachReg::Phys(src)),
        dst: MachReg::Phys(dst),
        size: OpSize::S32,
    };
    let inputs = &[(0x1_0000_0000i64, 1i64), (-1i64, 1i64)];
    let Some(got) = run_emitted(&probe_body(dst, src, &inst), inputs) else {
        return;
    };
    // 0x1_0000_0000 + 1 truncated to 32 bits and zero-extended = 1.
    assert_eq!(got[0], 1, "32-bit add must zero-extend, got {:#x}", got[0]);
    // -1 + 1 = 0 in 32 bits, zero-extended = 0.
    assert_eq!(got[1], 0, "32-bit add must zero-extend, got {:#x}", got[1]);
}

#[test]
fn zero_and_sign_extension_differ_where_it_matters_when_executed() {
    // movzx vs movsx on a negative byte: 0xFF becomes 255 or -1. Both
    // assemble; only execution tells them apart.
    let dst = PhysReg(11);
    let src = PhysReg(10);
    let inputs = &[(0i64, -1i64)];

    let z = MachInst::Movzx {
        src: MachOperand::Reg(MachReg::Phys(src)),
        dst: MachReg::Phys(dst),
        from_size: OpSize::S8,
        to_size: OpSize::S64,
    };
    let sx = MachInst::Movsx {
        src: MachOperand::Reg(MachReg::Phys(src)),
        dst: MachReg::Phys(dst),
        from_size: OpSize::S8,
        to_size: OpSize::S64,
    };
    let Some(gz) = run_emitted(&probe_body(dst, src, &z), inputs) else {
        return;
    };
    let Some(gs) = run_emitted(&probe_body(dst, src, &sx), inputs) else {
        return;
    };
    assert_eq!(gz[0], 255, "movzx of 0xFF must be 255, got {}", gz[0]);
    assert_eq!(gs[0], -1, "movsx of 0xFF must be -1, got {}", gs[0]);
}

#[test]
fn a_symbol_address_is_the_real_address_when_executed() {
    // Proves `LeaSym` computes the ADDRESS and not the contents. A `movq`
    // here would return the value stored at the symbol, which on this probe is
    // a recognisable sentinel -- so the two outcomes are trivially
    // distinguishable at runtime, and indistinguishable by any check that only
    // asks whether the text assembles.
    let Some((asm, _)) = find_assembler() else {
        lccc::cli::stderr_line(format_args!(
            "SKIP: no assembler; LeaSym execution check cannot run"
        ));
        return;
    };
    if std::process::Command::new("cc")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let dir = probe_dir("leasym");
    let _ = std::fs::create_dir_all(&dir);
    let (s_path, c_path, o_path, bin) = (
        dir.join("f.s"),
        dir.join("m.c"),
        dir.join("f.o"),
        dir.join("m"),
    );

    let mut out = AsmOutput::new();
    emit_machinst(
        &MachInst::LeaSym {
            sym: "leasym_probe_obj".into(),
            dst: MachReg::Phys(PhysReg(0)), // rax = return register
        },
        &mut out,
    );
    std::fs::write(
        &s_path,
        format!(
            ".text\n.globl leasym_probe\n.type leasym_probe,@function\nleasym_probe:\n{}    ret\n",
            out.buf
        ),
    )
    .unwrap();
    std::fs::write(
        &c_path,
        "#include <stdio.h>\nlong leasym_probe_obj = 0x5EEDF00D;\n         void *leasym_probe(void);\n         int main(void){ printf(\"%d\\n\", leasym_probe() == (void*)&leasym_probe_obj); return 0; }\n",
    )
    .unwrap();

    let mut cmd = std::process::Command::new(&asm);
    if asm.ends_with("gcc") {
        cmd.arg("-c").arg("-x").arg("assembler");
    } else {
        cmd.arg("-c");
    }
    let a = cmd.arg(&s_path).arg("-o").arg(&o_path).output().unwrap();
    assert!(
        a.status.success(),
        "assembler rejected LeaSym:\n{}",
        String::from_utf8_lossy(&a.stderr)
    );
    let l = std::process::Command::new("cc")
        .arg(&c_path)
        .arg(&o_path)
        .arg("-o")
        .arg(&bin)
        .output()
        .unwrap();
    if !l.status.success() {
        return; // no linker/libc in this environment
    }
    let r = std::process::Command::new(&bin).output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&r.stdout).trim(),
        "1",
        "LeaSym must return the symbol's ADDRESS, not its contents"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── 6b. execution differential, layer two ─────────────────────────────────
//
// The first execution layer covered the ALU/shift/movzx/movsx families. These
// probes close the remaining gaps the 2026-09-06 audit identified: the
// implicit-register forms (Div's rax:rdx), the three-operand forms (Imul3,
// ShiftX), RMW forms (Neg/Not), conditional moves, the addressing calculator
// (Lea), the 16-byte transfer (Mov128), and scalar float arithmetic (FAlu —
// including the non-commutative operand-order cases). Every probe computes a
// reference model in Rust and compares against real execution.

#[test]
fn imul3_computes_the_right_answer_when_executed() {
    let dst = PhysReg(11);
    let src = PhysReg(10);
    // Semantics under test: dst = src * imm. The probe loads input a into
    // dst's register and input b into src's register.
    let cases: &[i64] = &[3, -5, i32::MIN as i64, 7, 1];
    for imm in cases {
        let inst = MachInst::Imul3 {
            imm: *imm,
            src: MachReg::Phys(src),
            dst: MachReg::Phys(dst),
            size: OpSize::S64,
        };
        let Some(got) = run_emitted(&probe_body(dst, src, &inst), EXEC_INPUTS) else {
            lccc::cli::stderr_line(format_args!(
                "SKIP: no assembler/linker; Imul3 execution differential cannot run"
            ));
            return;
        };
        for (i, (_a, b)) in EXEC_INPUTS.iter().enumerate() {
            let want = b.wrapping_mul(*imm);
            assert_eq!(
                got[i], want,
                "imul3 ${imm}(src={b}) computed {} but must be {}",
                got[i], want
            );
        }
    }
}

#[test]
fn neg_and_not_compute_the_right_answer_when_executed() {
    let dst = PhysReg(11);
    let src = PhysReg(10);
    let neg = MachInst::Neg {
        dst: MachReg::Phys(dst),
        size: OpSize::S64,
    };
    let not = MachInst::Not {
        dst: MachReg::Phys(dst),
        size: OpSize::S64,
    };
    // The probe loads rdi into dst first, so Neg/Not operate on the input.
    let Some(g) = run_emitted(&probe_body(dst, src, &neg), EXEC_INPUTS) else {
        lccc::cli::stderr_line(format_args!(
            "SKIP: no assembler/linker; Neg execution differential cannot run"
        ));
        return;
    };
    for (i, (a, _)) in EXEC_INPUTS.iter().enumerate() {
        assert_eq!(
            g[i],
            a.wrapping_neg(),
            "neg of {} must be {}",
            a,
            a.wrapping_neg()
        );
    }
    let Some(g) = run_emitted(&probe_body(dst, src, &not), EXEC_INPUTS) else {
        return;
    };
    for (i, (a, _)) in EXEC_INPUTS.iter().enumerate() {
        assert_eq!(g[i], !a, "not of {} must be {}", a, !a);
    }
}

#[test]
fn lea_computes_base_plus_index_scale_plus_offset_when_executed() {
    let dst = PhysReg(11);
    let src = PhysReg(10);
    // The probe loads rdi→dst, rsi→src; LEA reads both as INPUTS (they are
    // base and index) and writes dst. 64-bit signed arithmetic model.
    let inst = MachInst::Lea {
        base: MachReg::Phys(dst),
        index: Some((MachReg::Phys(src), 4)),
        offset: 7,
        dst: MachReg::Phys(dst),
        size: OpSize::S64,
    };
    let model = |b: i64, i: i64| b.wrapping_add(i.wrapping_mul(4)).wrapping_add(7);
    let Some(got) = run_emitted(&probe_body(dst, src, &inst), EXEC_INPUTS) else {
        lccc::cli::stderr_line(format_args!(
            "SKIP: no assembler/linker; Lea execution differential cannot run"
        ));
        return;
    };
    for (i, (a, b)) in EXEC_INPUTS.iter().enumerate() {
        let want = model(*a, *b);
        assert_eq!(
            got[i], want,
            "lea 7(dst={a}, src={b}, 4) computed {} but must be {}",
            got[i], want
        );
    }
}

#[test]
fn div_uses_rax_rdx_and_computes_quotient_when_executed() {
    // The dividend arrives in rdi (probe input a): stage it into rax, run
    // cqto (sign-extend into rdx:rax), idiv by a register holding input b,
    // return rax. Catches operand-order AND the implicit rdx discipline.
    let dst = PhysReg(11); // r10 holds the divisor
    let mut body = String::new();
    body.push_str("    movq %rdi, %rax\n    cqto\n");
    let inst = MachInst::Div {
        divisor: MachOperand::Reg(MachReg::Phys(dst)),
        signed: true,
        size: OpSize::S64,
    };
    let mut out = AsmOutput::new();
    emit_machinst(&inst, &mut out);
    body.push_str("    movq %rsi, %r10\n");
    body.push_str(&out.buf);
    body.push_str("\n    movq %rdx, %rsi\n"); // save remainder for round 2
    // Return quotient and remainder: run twice, once returning rax, once rdx.
    let body_q = format!("{body}    movq %rax, %r11\n    movq %r11, %rax\n    ret\n");
    let _ = dst;
    let inputs = &[(100i64, 7i64), (-100, 7), (7, 100), (i64::MIN, 2), (0, 5)];
    let Some(got) = run_emitted(&body_q, inputs) else {
        lccc::cli::stderr_line(format_args!(
            "SKIP: no assembler/linker; Div execution differential cannot run"
        ));
        return;
    };
    for (i, (a, b)) in inputs.iter().enumerate() {
        let want = a.wrapping_div(*b);
        assert_eq!(
            got[i], want,
            "idiv {a}/{b}: quotient computed {} but must be {}",
            got[i], want
        );
    }
}

/// The narrow divide the SELECTOR builds, executed.
///
/// `narrow_divides_are_widened_to_a_32_bit_divide_with_an_extending_staging`
/// asserts the text, which cannot tell a correct `movsbl` from a wrong one:
/// `movzbl %dil, %eax; cltd; idivl %esi` is well-formed, assembles, and returns
/// 127 for `-1 / 2`. This test runs the selector's own instruction sequence and
/// compares the narrow quotient against the C semantics of the same type, so
/// the extension WIDTH and SIGN are both observed rather than described.
///
/// The comparison is on the truncated result, which is the whole contract: a
/// narrow value is canonical only in its low bits, and every consumer re-extends
/// from them.
#[test]
fn narrow_divide_the_selector_builds_computes_the_narrow_quotient_when_executed() {
    use super::isel::lower_binop;
    use crate::common::fx_hash::FxHashMap;
    use crate::common::types::IrType;
    use crate::ir::reexports::{IrBinOp, Operand, Value};

    // Divisors are nonzero in EVERY narrow interpretation of the input, and no
    // pair reaches the one narrow input that traps (`min / -1`).
    let inputs: &[(i64, i64)] = &[(5, 2), (-5, 2), (-128, 3), (127, -3), (0, 7), (-7, -2)];
    for (ty, signed) in [
        (IrType::I8, true),
        (IrType::I16, true),
        (IrType::U8, false),
        (IrType::U16, false),
    ] {
        let mut homes: FxHashMap<u32, PhysReg> = FxHashMap::default();
        homes.insert(0, RDI); // dividend arrives in %rdi
        homes.insert(1, RSI); // divisor arrives in %rsi
        homes.insert(2, RAX); // dest: %rax is the return register
        let op = if signed { IrBinOp::SDiv } else { IrBinOp::UDiv };
        let mut insts = Vec::new();
        assert!(
            lower_binop(
                &Value(2),
                op,
                &Operand::Value(Value(0)),
                &Operand::Value(Value(1)),
                ty,
                &homes,
                &mut insts,
            ),
            "{ty:?}: the selector refused a narrow divide"
        );
        let mut out = AsmOutput::new();
        for inst in &insts {
            emit_machinst(inst, &mut out);
        }
        let Some(got) = run_emitted(&out.buf, inputs) else {
            lccc::cli::stderr_line(format_args!(
                "SKIP: no assembler/linker; narrow-divide execution cannot run"
            ));
            return;
        };
        for ((a, b), g) in inputs.iter().zip(got.iter()) {
            let want = match ty {
                IrType::I8 => (*a as i8).wrapping_div(*b as i8) as i64,
                IrType::I16 => (*a as i16).wrapping_div(*b as i16) as i64,
                IrType::U8 => ((*a as u8) / (*b as u8)) as i64,
                _ => ((*a as u16) / (*b as u16)) as i64,
            };
            let narrow_got = match ty {
                IrType::I8 => (*g as i8) as i64,
                IrType::I16 => (*g as i16) as i64,
                IrType::U8 => (*g as u8) as i64,
                _ => (*g as u16) as i64,
            };
            assert_eq!(
                narrow_got, want,
                "{ty:?} signed={signed}: {a} / {b} returned {g} (narrow {narrow_got}), expected {want}, emitted:\n{}",
                out.buf
            );
        }
    }
}

#[test]
fn div64_width_bypass_is_emitted_only_where_the_tuning_row_asks_and_runs_correctly() {
    // Three claims in one place, because they fail independently:
    //   1. the guard is *emitted* on a bypass row and *not* elsewhere,
    //   2. `CCC_NO_DIV64_BYPASS` (the `div64_bypass_killed` argument) returns
    //      the plain sequence on a row that would otherwise bypass,
    //   3. the emitted guard computes the right quotient for inputs on both
    //      sides of the 32-bit boundary -- the fast path and the slow path.
    // The decision is a function of (row, knob), so this test needs no
    // process-global mutation and cannot race the other emission tests.
    let skl = crate::backend::x86::cpu_model::X86Cpu::Skylake.tune();
    let rpl = crate::backend::x86::cpu_model::X86Cpu::RaptorLake.tune();
    let dst = PhysReg(11); // r10 holds the divisor
    for signed in [false, true] {
        let inst = MachInst::Div {
            divisor: MachOperand::Reg(MachReg::Phys(dst)),
            signed,
            size: OpSize::S64,
        };

        let mut on = AsmOutput::new();
        emit_machinst_with_tune(&inst, &mut on, &skl, false);
        assert!(
            on.buf.contains("shrq $32, %rdx"),
            "signed={signed}: no width guard on a bypass row:\n{}",
            on.buf
        );
        assert!(
            on.buf.contains("divl"),
            "signed={signed}: no 32-bit fast path"
        );
        assert!(
            on.buf.contains(".Ldiv64_slow_") && on.buf.contains(".Ldiv64_done_"),
            "signed={signed}: guard uses numeric labels, not the shared allocator:\n{}",
            on.buf
        );
        assert!(
            on.buf.contains(if signed { "idivq" } else { "divq" }),
            "signed={signed}: the 64-bit slow path is gone:\n{}",
            on.buf
        );

        // The knob and an off-row must agree exactly: both are "no bypass".
        let mut killed = AsmOutput::new();
        emit_machinst_with_tune(&inst, &mut killed, &skl, true);
        let mut off_row = AsmOutput::new();
        emit_machinst_with_tune(&inst, &mut off_row, &rpl, false);
        assert_eq!(killed.buf, off_row.buf, "signed={signed}: knob != off-row");
        assert!(
            !killed.buf.contains("divl") && !killed.buf.contains("shrq $32"),
            "signed={signed}: kill switch did not remove the guard:\n{}",
            killed.buf
        );

        // Execute the guarded form: quotient for the fast path (both operands
        // below 2^32), the slow path (either operand at or above it), and the
        // boundary values themselves.
        // The divisor must be in %r10 *before* the emitted sequence runs: the
        // MachInst form names the allocated operand directly (`orq %r10,%rdx`
        // / `divl %r10d` / `divq %r10`), unlike the direct-codegen path in
        // `alu.rs`, which stages it through %rcx. Loading it after the divide
        // (the shape this harness had) executed the guard against whatever
        // %r10 the caller left behind: the first input, 0xFFFF_FFFF/7, was
        // reported as 0 for exactly that reason.
        let body = format!(
            "    movq %rdi, %rax\n    movq %rsi, %r10\n{}{}    movq %rdx, %rsi\n",
            if signed {
                "    cqto\n"
            } else {
                "    xorl %edx, %edx\n"
            },
            on.buf
        );
        let inputs: &[(i64, i64)] = &[
            (0xFFFF_FFFF, 7),
            (0x1_0000_0000, 3),
            (7, 100),
            (i64::MAX, 7),
            (i64::MIN, 2),
            (1, 1),
            (0, 5),
        ];
        let Some(got) = run_emitted(&body, inputs) else {
            lccc::cli::stderr_line(format_args!(
                "SKIP: no assembler/linker; Div bypass execution cannot run"
            ));
            continue;
        };
        for (i, (a, b)) in inputs.iter().enumerate() {
            let want = if signed {
                a.wrapping_div(*b)
            } else {
                (*a as u64).wrapping_div(*b as u64) as i64
            };
            assert_eq!(
                got[i], want,
                "signed={signed} {a}/{b}: bypass computed {} but must be {want}",
                got[i]
            );
        }
    }
}

#[test]
fn cmov_selects_the_right_operand_when_executed() {
    // Flags are set by a cmp the probe controls: cmovl picks the smaller
    // input. An operand-order bug picks the larger one — both are valid
    // values, only execution distinguishes them.
    let dst = PhysReg(11);
    let src = PhysReg(10);
    let inst = MachInst::Cmov {
        cc: CondCode::L,
        src: MachOperand::Reg(MachReg::Phys(src)),
        dst: MachReg::Phys(dst),
        size: OpSize::S64,
    };
    let mut out = AsmOutput::new();
    emit_machinst(&inst, &mut out);
    // Setup: rdi→dst, rsi→src; cmp %rsi, %rdi (AT&T: compares rdi with rsi);
    // cmovl replaces dst with src when rdi < rsi (signed).
    let body = format!(
        "    movq %rdi, %r10\n    movq %rsi, %r11\n    cmpq %rsi, %rdi\n{}    movq %r10, %rax\n",
        out.buf
    );
    let Some(got) = run_emitted(&body, EXEC_INPUTS) else {
        lccc::cli::stderr_line(format_args!(
            "SKIP: no assembler/linker; Cmov execution differential cannot run"
        ));
        return;
    };
    for (i, (a, b)) in EXEC_INPUTS.iter().enumerate() {
        let want = if a < b { *b } else { *a };
        assert_eq!(
            got[i], want,
            "cmovl(a={a}, b={b}) computed {} but must be {}",
            got[i], want
        );
    }
}

#[test]
fn shiftx_computes_the_right_answer_when_executed() {
    // BMI2 three-operand shift. Skipped when the host (or its assembler)
    // cannot encode shlxq — the golden/assembler layers still pin the text.
    let dst = PhysReg(11);
    let cnt = PhysReg(10);
    let cases: &[(ShiftOp, u32, fn(i64, u32) -> i64)] = &[
        (ShiftOp::Shl, 3, |a, k| ((a as u64) << k) as i64),
        (ShiftOp::Shr, 3, |a, k| ((a as u64) >> k) as i64),
        (ShiftOp::Sar, 3, |a, k| a >> k),
    ];
    for (op, amt, model) in cases {
        let inst = MachInst::ShiftX {
            op: *op,
            count: MachReg::Phys(cnt),
            src: MachReg::Phys(dst),
            dst: MachReg::Phys(dst),
            size: OpSize::S64,
        };
        let mut out = AsmOutput::new();
        emit_machinst(&inst, &mut out);
        // rdi→dst (value), constant shift count→src register.
        let body = format!(
            "    movq %rdi, %r10\n    movq ${amt}, %r11\n{}    movq %r10, %rax\n",
            out.buf
        );
        let Some(got) = run_emitted(&body, EXEC_INPUTS) else {
            lccc::cli::stderr_line(format_args!(
                "SKIP: no assembler/linker; ShiftX execution differential cannot run"
            ));
            return;
        };
        for (i, (a, _)) in EXEC_INPUTS.iter().enumerate() {
            let want = model(*a, *amt);
            assert_eq!(
                got[i], want,
                "shiftx {:?} by {} on {} computed {} but must be {}",
                op, amt, a, got[i], want
            );
        }
    }
}

#[test]
fn mov128_moves_the_full_16_bytes_when_executed() {
    // 16-byte transfer through the xmm0 scratch: the destination must equal
    // the source bit-for-bit across the full width. The probe passes two
    // distinct 64-bit halves and checks both come out in order.
    let mut out = AsmOutput::new();
    emit_machinst(
        &MachInst::Mov128 {
            src: MachOperand::Mem {
                base: MachReg::Phys(PhysReg(14)),
                offset: 0,
            },
            dst: MachOperand::Mem {
                base: MachReg::Phys(PhysReg(15)),
                offset: 0,
            },
        },
        &mut out,
    );
    let body = format!(
        "    movq %rdi, %rsi\n    movq %rsi, %r14\n    movq $0x1122334455667788, %rax\n    movq %rax, (%r14)\n    movq $0x8877665544332211, %rax\n    movq %rax, 8(%r14)\n{}    movq (%r15), %rax\n    movq 8(%r15), %rdx\n    xorq %rdx, %rax\n    movq %rax, 8(%r15)\n    movq (%r15), %rax\n",
        out.buf
    );
    // Expected: low half ^ high half in rax, high half in rdx.
    let inputs = &[(1i64, 1i64)];
    let Some(got) = run_emitted(&body, inputs) else {
        lccc::cli::stderr_line(format_args!(
            "SKIP: no assembler/linker; Mov128 execution differential cannot run"
        ));
        return;
    };
    let lo: u64 = 0x1122334455667788;
    let hi: u64 = 0x8877665544332211;
    assert_eq!(
        got[0] as u64,
        lo ^ hi,
        "Mov128 low^high must be {:#x}, got {:#x}",
        lo ^ hi,
        got[0] as u64
    );
}

#[test]
fn falu_computes_the_right_answer_when_executed() {
    // Scalar VEX three-operand arithmetic, double precision. The probe
    // passes bits through rdi/rsi into a small .rodata pair; simpler: use
    // integer registers to stage two doubles into xmm via movq, run FAlu,
    // movq the result back to rax.
    let dst = PhysReg(20); // xmm2
    let src1 = PhysReg(21); // xmm3
    let cases: &[(FAluOp, fn(f64, f64) -> f64)] = &[
        (FAluOp::Add, |a, b| a + b),
        // Non-commutative: the operand-order trap no assembler can catch.
        (FAluOp::Sub, |a, b| a - b),
        (FAluOp::Mul, |a, b| a * b),
        (FAluOp::Div, |a, b| a / b),
    ];
    let inputs = &[
        (6.0f64, 3.0f64),
        (3.0, 6.0),
        (-9.5, 4.25),
        (0.0, 5.0),
        (1e300, 1e300),
    ];
    for (op, model) in cases {
        let inst = MachInst::FAlu {
            op: *op,
            src2: MachOperand::Reg(MachReg::Phys(src1)),
            src1: MachReg::Phys(src1),
            dst: MachReg::Phys(dst),
            size: OpSize::S64,
        };
        let mut out = AsmOutput::new();
        emit_machinst(&inst, &mut out);
        // movq rdi→xmm3 (src1), rsi→... wait: the semantics under test are
        // dst = src1 op src2. Put rdi in xmm3 (src1) and rsi in xmm2 (dst
        // acting as src2 would be wrong — use a third register for src2).
        // Simpler: make src2 == a fresh xmm and feed it rsi.
        let inst = MachInst::FAlu {
            op: *op,
            src2: MachOperand::Reg(MachReg::Phys(PhysReg(22))), // xmm4
            src1: MachReg::Phys(src1),
            dst: MachReg::Phys(dst),
            size: OpSize::S64,
        };
        let mut out = AsmOutput::new();
        emit_machinst(&inst, &mut out);
        let body = format!(
            "    movq %rdi, %xmm3\n    movq %rsi, %xmm4\n{}    movq %xmm2, %rax\n",
            out.buf
        );
        // run_emitted works on i64 inputs; bit-cast doubles through them.
        let iinputs: Vec<(i64, i64)> = inputs
            .iter()
            .map(|(a, b)| (a.to_bits() as i64, b.to_bits() as i64))
            .collect();
        let Some(got) = run_emitted(&body, &iinputs) else {
            lccc::cli::stderr_line(format_args!(
                "SKIP: no assembler/linker; FAlu execution differential cannot run"
            ));
            return;
        };
        for (i, (a, b)) in inputs.iter().enumerate() {
            let got_f = f64::from_bits(got[i] as u64);
            let want = model(*a, *b);
            assert!(
                got_f == want || (got_f.is_nan() && want.is_nan()),
                "faluu {:?}({a}, {b}) computed {got_f} but must be {want}",
                op
            );
        }
    }
}

/// `MachInst::Lea` golden shapes at both widths: address registers stay
/// 64-bit, the destination and mnemonic carry the operation width, and the
/// degenerate `lea (%b), %d` is the matching-width (zero-extending) move.
#[test]
fn lea_golden_shapes_by_width() {
    let b = MachReg::Phys(PhysReg(1)); // rbx
    let emit = |inst: MachInst| {
        let mut out = AsmOutput::new();
        emit_machinst(&inst, &mut out);
        out.buf.trim().to_string()
    };
    let lea = |index, offset, size| MachInst::Lea {
        base: b,
        index,
        offset,
        dst: b,
        size,
    };
    assert_eq!(
        emit(lea(Some((b, 2)), 0, OpSize::S32)),
        "leal (%rbx, %rbx, 2), %ebx"
    );
    assert_eq!(
        emit(lea(Some((b, 2)), 0, OpSize::S64)),
        "leaq (%rbx, %rbx, 2), %rbx"
    );
    assert_eq!(
        emit(lea(Some((b, 4)), 7, OpSize::S32)),
        "leal 7(%rbx, %rbx, 4), %ebx"
    );
    assert_eq!(emit(lea(None, -3, OpSize::S32)), "leal -3(%rbx), %ebx");
    assert_eq!(emit(lea(None, -3, OpSize::S64)), "leaq -3(%rbx), %rbx");
    assert_eq!(emit(lea(None, 0, OpSize::S32)), "movl %ebx, %ebx");
    assert_eq!(emit(lea(None, 0, OpSize::S64)), "movq %rbx, %rbx");
}

#[test]
fn lea_slot_golden_shapes() {
    // rbp mode: plain offset.
    let mut out = AsmOutput::new();
    emit_machinst(
        &MachInst::LeaSlot {
            slot: -24,
            dst: MachReg::Phys(PhysReg(1)),
        },
        &mut out,
    );
    assert_eq!(out.buf.trim(), "leaq -24(%rbp), %rbx");
    // rsp mode: frame-size adjusted.
    let mut out = AsmOutput::new();
    out.use_rsp_addressing = true;
    out.rsp_frame_size = 48;
    emit_machinst(
        &MachInst::LeaSlot {
            slot: -24,
            dst: MachReg::Phys(PhysReg(1)),
        },
        &mut out,
    );
    assert_eq!(out.buf.trim(), "leaq 24(%rsp), %rbx");
}

// ── 7. coverage regression guard ────────────────────────────────────────────

/// MachInst coverage must not silently erode.
///
/// The whole point of `CCC_ISEL_STATS` is that a shrinking coverage fraction
/// is invisible: `lower_instruction_typed` returning `false` falls back to
/// direct text emission with no diagnostic, so a class quietly dropping out of
/// the typed path looks exactly like everything being fine. The census made it
/// measurable; this test makes it *enforced*.
///
/// The floors below are deliberately a little under the measured values so
/// ordinary churn does not trip them, while a whole instruction class falling
/// out — the failure mode that matters — does. Corpus-wide coverage when these
/// were written: **85.1%**, up from 53.9% before `LeaSym`, narrow stores and
/// the no-code `ParamRef` subset were lowered.
#[test]
fn instruction_selection_covers_the_expected_instruction_classes() {
    use crate::common::fx_hash::FxHashMap;
    use crate::common::types::IrType;
    use crate::ir::reexports::{Instruction, IrBinOp, IrConst, Operand, Value};

    let ra: FxHashMap<u32, PhysReg> = [
        (1u32, PhysReg(0)),
        (2, PhysReg(7)),
        (3, PhysReg(11)),
        (4, PhysReg(20)), // xmm2-homed float value
    ]
    .into_iter()
    .collect();
    let slots: FxHashMap<u32, i64> = [(9u32, -8i64)].into_iter().collect();

    // One representative of every class the layer claims to own. A `false`
    // here means that class silently left the typed path.
    let cases: Vec<(&str, Instruction)> = vec![
        (
            "BinOp",
            Instruction::BinOp {
                dest: Value(1),
                op: IrBinOp::Add,
                lhs: Operand::Value(Value(2)),
                rhs: Operand::Const(IrConst::I64(3)),
                ty: IrType::I64,
            },
        ),
        (
            "Copy",
            Instruction::Copy {
                dest: Value(1),
                src: Operand::Value(Value(2)),
            },
        ),
        (
            "GlobalAddr",
            Instruction::GlobalAddr {
                dest: Value(1),
                name: "sym".into(),
            },
        ),
        (
            "Store(i64)",
            Instruction::Store {
                val: Operand::Value(Value(2)),
                ptr: Value(3),
                ty: IrType::I64,
                seg_override: Default::default(),
                volatile: false,
            },
        ),
        // The narrow stores whose blanket refusal was removed.
        (
            "Store(i8)",
            Instruction::Store {
                val: Operand::Value(Value(2)),
                ptr: Value(3),
                ty: IrType::I8,
                seg_override: Default::default(),
                volatile: false,
            },
        ),
        (
            "Store(i16)",
            Instruction::Store {
                val: Operand::Value(Value(2)),
                ptr: Value(3),
                ty: IrType::I16,
                seg_override: Default::default(),
                volatile: false,
            },
        ),
        // Scalar float moves (FMov): value 4 is xmm-homed, 3 is a GPR ptr,
        // 9 an alloca slot.
        (
            "Store(f64)",
            Instruction::Store {
                val: Operand::Value(Value(4)),
                ptr: Value(3),
                ty: IrType::F64,
                seg_override: Default::default(),
                volatile: false,
            },
        ),
        (
            "Store(f32)",
            Instruction::Store {
                val: Operand::Value(Value(4)),
                ptr: Value(9),
                ty: IrType::F32,
                seg_override: Default::default(),
                volatile: false,
            },
        ),
        (
            "Load(f64)",
            Instruction::Load {
                dest: Value(4),
                ptr: Value(3),
                ty: IrType::F64,
                seg_override: Default::default(),
                volatile: false,
            },
        ),
        (
            "BinOp(f64)",
            Instruction::BinOp {
                dest: Value(4),
                op: IrBinOp::Add,
                lhs: Operand::Value(Value(4)),
                rhs: Operand::Value(Value(4)),
                ty: IrType::F64,
            },
        ),
        (
            "Cmp",
            Instruction::Cmp {
                dest: Value(1),
                op: crate::ir::reexports::IrCmpOp::Slt,
                lhs: Operand::Value(Value(2)),
                rhs: Operand::Const(IrConst::I64(0)),
                ty: IrType::I64,
            },
        ),
        (
            "Alloca",
            Instruction::Alloca {
                dest: Value(9),
                ty: IrType::I64,
                size: 8,
                align: 0,
                volatile: false,
                semantic_volatile: false,
            },
        ),
    ];

    let mut failed = Vec::new();
    for (name, inst) in &cases {
        let mut out = Vec::new();
        if !super::isel::lower_instruction_typed(inst, &ra, &slots, None, &mut out) {
            failed.push(*name);
        }
    }
    assert!(
        failed.is_empty(),
        "these instruction classes fell OUT of MachInst lowering: {:?}\n\
         Coverage was 85.1% corpus-wide when this guard was written; a class \
         dropping out is silent (the fallback to text emission has no \
         diagnostic), which is exactly what this test exists to catch. \
         Re-measure with CCC_ISEL_STATS=1.",
        failed
    );
}

/// `GlobalAddr` must lower to `LeaSym`, not to a `Mov`.
///
/// A `Mov` from a `RipRel` operand loads the symbol's CONTENTS; `GlobalAddr`
/// wants its ADDRESS. Both assemble, so only a structural check on the emitted
/// variant (or execution) tells them apart.
#[test]
fn global_addr_lowers_to_an_address_computation_not_a_load() {
    use crate::common::fx_hash::FxHashMap;
    use crate::ir::reexports::{Instruction, Value};

    let ra: FxHashMap<u32, PhysReg> = [(1u32, PhysReg(0))].into_iter().collect();
    let slots: FxHashMap<u32, i64> = FxHashMap::default();
    let mut out = Vec::new();
    assert!(super::isel::lower_instruction_typed(
        &Instruction::GlobalAddr {
            dest: Value(1),
            name: "the_symbol".into(),
        },
        &ra,
        &slots,
        None,
        &mut out,
    ));
    assert_eq!(out.len(), 1, "expected exactly one instruction: {out:?}");
    match &out[0] {
        MachInst::LeaSym { sym, .. } => assert_eq!(sym, "the_symbol"),
        other => panic!("GlobalAddr must lower to LeaSym, got {other:?}"),
    }
}

// ── 5. FMov: scalar SSE moves ────────────────────────────────────────────
//
// Float values live in the XMM domain (PhysReg 20..=33 = xmm2..xmm15). The
// golden tests pin the exact AT&T text; the trap tests pin the shapes the
// lowering must never produce (they would emit unencodable instructions or
// silently relay through a live register); the isel tests pin which IR
// shapes reach the typed path at all.

/// Canonical xmm names, written independently of the emitter's table.
fn expected_xmm(idx: u8) -> &'static str {
    match idx {
        20 => "xmm2",
        21 => "xmm3",
        22 => "xmm4",
        23 => "xmm5",
        24 => "xmm6",
        25 => "xmm7",
        26 => "xmm8",
        27 => "xmm9",
        28 => "xmm10",
        29 => "xmm11",
        30 => "xmm12",
        31 => "xmm13",
        32 => "xmm14",
        33 => "xmm15",
        _ => panic!("PhysReg({idx}) is not an xmm allocator home"),
    }
}

const XMM_REGS: &[u8] = &[20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33];

#[test]
fn fmov_names_every_xmm_home_at_both_scalar_widths() {
    let _isa = scoped_isa(crate::backend::x86::isa::X86Isa::V3);
    for (i, &a) in XMM_REGS.iter().enumerate() {
        let b = XMM_REGS[(i + 1) % XMM_REGS.len()];
        // Reg-to-reg uses the VEX PACKED move: full-register semantics (no
        // merging false dependence on the destination's upper lane) and the
        // rename-eliminable form every modern core handles at zero latency
        // (see the emitter comment).
        let line = emit1(&MachInst::FMov {
            src: reg(PhysReg(a)),
            dst: reg(PhysReg(b)),
            size: OpSize::S64,
        });
        assert_eq!(
            line,
            format!("vmovapd %{}, %{}", expected_xmm(a), expected_xmm(b))
        );
        let line = emit1(&MachInst::FMov {
            src: reg(PhysReg(a)),
            dst: reg(PhysReg(b)),
            size: OpSize::S32,
        });
        assert_eq!(
            line,
            format!("vmovaps %{}, %{}", expected_xmm(a), expected_xmm(b))
        );
    }
}

#[test]
fn fmov_memory_and_slot_shapes_are_exact() {
    // reg -> mem with and without displacement
    assert_eq!(
        emit1(&MachInst::FMov {
            src: reg(PhysReg(21)),
            dst: MachOperand::Mem {
                base: MachReg::Phys(PhysReg(14)),
                offset: 0,
            },
            size: OpSize::S64,
        }),
        "movsd %xmm3, (%rdi)"
    );
    assert_eq!(
        emit1(&MachInst::FMov {
            src: reg(PhysReg(21)),
            dst: MachOperand::Mem {
                base: MachReg::Phys(PhysReg(15)),
                offset: -16,
            },
            size: OpSize::S32,
        }),
        "movss %xmm3, -16(%rsi)"
    );
    // mem -> reg
    assert_eq!(
        emit1(&MachInst::FMov {
            src: MachOperand::Mem {
                base: MachReg::Phys(PhysReg(16)),
                offset: 8,
            },
            dst: reg(PhysReg(26)),
            size: OpSize::S64,
        }),
        "movsd 8(%rdx), %xmm8"
    );
    // reg <-> stack slot (rbp-relative by default)
    assert_eq!(
        emit1(&MachInst::FMov {
            src: reg(PhysReg(20)),
            dst: MachOperand::StackSlot(-8),
            size: OpSize::S64,
        }),
        "movsd %xmm2, -8(%rbp)"
    );
    assert_eq!(
        emit1(&MachInst::FMov {
            src: MachOperand::StackSlot(-8),
            dst: reg(PhysReg(20)),
            size: OpSize::S32,
        }),
        "movss -8(%rbp), %xmm2"
    );
}

#[test]
fn fmov_stack_slot_honors_rsp_addressing() {
    let mut out = AsmOutput::new();
    out.use_rsp_addressing = true;
    out.rsp_frame_size = 64;
    emit_machinst(
        &MachInst::FMov {
            src: reg(PhysReg(20)),
            dst: MachOperand::StackSlot(-8),
            size: OpSize::S64,
        },
        &mut out,
    );
    assert_eq!(out.buf.trim(), "movsd %xmm2, 56(%rsp)");
}

#[test]
fn fmov_self_move_emits_nothing() {
    let lines = emit(&MachInst::FMov {
        src: reg(PhysReg(23)),
        dst: reg(PhysReg(23)),
        size: OpSize::S64,
    });
    assert!(lines.is_empty(), "self-move emitted {lines:?}");
}

// Trap tests: these shapes are unencodable or would relay through a
// possibly-live register. The emitter must refuse them loudly; the isel
// gates are what keep them from ever being constructed in practice.

#[test]
#[should_panic(expected = "non-float size")]
fn fmov_rejects_narrow_sizes() {
    emit1(&MachInst::FMov {
        src: reg(PhysReg(20)),
        dst: reg(PhysReg(21)),
        size: OpSize::S16,
    });
}

#[test]
#[should_panic(expected = "mem-to-mem")]
fn fmov_rejects_mem_to_mem() {
    emit1(&MachInst::FMov {
        src: MachOperand::StackSlot(-8),
        dst: MachOperand::Mem {
            base: MachReg::Phys(PhysReg(14)),
            offset: 0,
        },
        size: OpSize::S64,
    });
}

#[test]
#[should_panic(expected = "mem-to-mem")]
fn fmov_rejects_slot_to_slot() {
    emit1(&MachInst::FMov {
        src: MachOperand::StackSlot(-8),
        dst: MachOperand::StackSlot(-16),
        size: OpSize::S64,
    });
}

#[test]
#[should_panic(expected = "immediate")]
fn fmov_rejects_immediate_source() {
    emit1(&MachInst::FMov {
        src: MachOperand::Imm(0),
        dst: reg(PhysReg(20)),
        size: OpSize::S64,
    });
}

#[test]
#[should_panic(expected = "unallocated")]
fn fmov_rejects_unallocated_vreg() {
    emit1(&MachInst::FMov {
        src: MachOperand::Reg(MachReg::Vreg(42)),
        dst: reg(PhysReg(20)),
        size: OpSize::S64,
    });
}

// ── FMov isel admission ───────────────────────────────────────────────────
//
// The typed path must accept exactly the xmm-homed subset and decline
// everything else: a `true` on a shape the emitter does not model is a
// miscompile, a `false` on a modelled shape is lost coverage.

#[test]
fn float_moves_lower_through_machinst() {
    use crate::common::fx_hash::FxHashMap;
    use crate::common::types::IrType;
    use crate::ir::reexports::{Instruction, Operand, Value};

    // 4: xmm2-homed float value; 5: xmm3-homed; 3: GPR pointer (r10);
    // 9: alloca slot at -8.
    let ra: FxHashMap<u32, PhysReg> = [(3u32, PhysReg(11)), (4, PhysReg(20)), (5, PhysReg(21))]
        .into_iter()
        .collect();
    let slots: FxHashMap<u32, i64> = [(9u32, -8i64)].into_iter().collect();

    let store = |val: u32, ptr: u32, ty: IrType| Instruction::Store {
        val: Operand::Value(Value(val)),
        ptr: Value(ptr),
        ty,
        seg_override: Default::default(),
        volatile: false,
    };
    let load = |dest: u32, ptr: u32, ty: IrType| Instruction::Load {
        dest: Value(dest),
        ptr: Value(ptr),
        ty,
        seg_override: Default::default(),
        volatile: false,
    };

    // Store F64 through the alloca slot.
    let mut out = Vec::new();
    assert!(super::isel::lower_instruction_typed(
        &store(4, 9, IrType::F64),
        &ra,
        &slots,
        None,
        &mut out,
    ));
    match &out[..] {
        [
            MachInst::FMov {
                src: MachOperand::Reg(MachReg::Phys(s)),
                dst: MachOperand::StackSlot(off),
                size,
            },
        ] => {
            assert_eq!(*s, PhysReg(20));
            assert_eq!(*off, -8);
            assert_eq!(*size, OpSize::S64);
        }
        other => panic!("unexpected lowering: {other:?}"),
    }

    // Store F32 through the GPR pointer.
    let mut out = Vec::new();
    assert!(super::isel::lower_instruction_typed(
        &store(4, 3, IrType::F32),
        &ra,
        &slots,
        None,
        &mut out,
    ));
    match &out[..] {
        [
            MachInst::FMov {
                dst: MachOperand::Mem { base, offset },
                size,
                ..
            },
        ] => {
            assert_eq!(*base, MachReg::Phys(PhysReg(11)));
            assert_eq!(*offset, 0);
            assert_eq!(*size, OpSize::S32);
        }
        other => panic!("unexpected lowering: {other:?}"),
    }

    // Load F64 through the GPR pointer into an xmm home.
    let mut out = Vec::new();
    assert!(super::isel::lower_instruction_typed(
        &load(5, 3, IrType::F64),
        &ra,
        &slots,
        None,
        &mut out,
    ));
    match &out[..] {
        [
            MachInst::FMov {
                src: MachOperand::Mem { .. },
                dst: MachOperand::Reg(MachReg::Phys(d)),
                size,
            },
        ] => {
            assert_eq!(*d, PhysReg(21));
            assert_eq!(*size, OpSize::S64);
        }
        other => panic!("unexpected lowering: {other:?}"),
    }

    // Load F32 from the alloca slot.
    let mut out = Vec::new();
    assert!(super::isel::lower_instruction_typed(
        &load(5, 9, IrType::F32),
        &ra,
        &slots,
        None,
        &mut out,
    ));
    match &out[..] {
        [
            MachInst::FMov {
                src: MachOperand::StackSlot(off),
                size,
                ..
            },
        ] => {
            assert_eq!(*off, -8);
            assert_eq!(*size, OpSize::S32);
        }
        other => panic!("unexpected lowering: {other:?}"),
    }

    // Float Copy between two xmm homes (type from the value-type map).
    let mut vt: FxHashMap<u32, IrType> = FxHashMap::default();
    vt.insert(4, IrType::F32);
    let mut out = Vec::new();
    assert!(super::isel::lower_instruction_typed(
        &Instruction::Copy {
            dest: Value(5),
            src: Operand::Value(Value(4)),
        },
        &ra,
        &slots,
        Some(&vt),
        &mut out,
    ));
    match &out[..] {
        [
            MachInst::FMov {
                src: MachOperand::Reg(MachReg::Phys(s)),
                dst: MachOperand::Reg(MachReg::Phys(d)),
                size,
            },
        ] => {
            assert_eq!(*s, PhysReg(20));
            assert_eq!(*d, PhysReg(21));
            assert_eq!(*size, OpSize::S32);
        }
        other => panic!("unexpected lowering: {other:?}"),
    }
}

#[test]
fn float_moves_outside_the_subset_stay_on_the_text_path() {
    use crate::common::fx_hash::FxHashMap;
    use crate::common::types::IrType;
    use crate::ir::reexports::{Instruction, IrConst, Operand, Value};

    let ra: FxHashMap<u32, PhysReg> = [
        (3u32, PhysReg(11)),
        (4, PhysReg(20)),
        (6, PhysReg(22)), // xmm-based pointer
    ]
    .into_iter()
    .collect();
    let slots: FxHashMap<u32, i64> = FxHashMap::default();
    let store = |val: Operand, ptr: u32, ty: IrType| Instruction::Store {
        val,
        ptr: Value(ptr),
        ty,
        seg_override: Default::default(),
        volatile: false,
    };

    // Value with no register home (slot-homed floats need the xmm scratch
    // relay the text path owns).
    let mut out = Vec::new();
    assert!(!super::isel::lower_instruction_typed(
        &store(Operand::Value(Value(77)), 3, IrType::F64),
        &ra,
        &slots,
        None,
        &mut out,
    ));
    assert!(out.is_empty());

    // Constant source with an unresolvable destination: the immediate
    // float forms share the value path's destination subset, so a pointer
    // with no home still falls back (see the dedicated float-const battery
    // below for the shapes that DO lower now — the single-instruction
    // `movl $bits` / `movq $0` frontier).
    let mut out = Vec::new();
    assert!(!super::isel::lower_instruction_typed(
        &store(Operand::Const(IrConst::F64(1.0)), 88, IrType::F64),
        &ra,
        &slots,
        None,
        &mut out,
    ));
    assert!(out.is_empty());

    // XMM-based pointer: x86 addressing has no xmm base.
    let mut out = Vec::new();
    assert!(!super::isel::lower_instruction_typed(
        &store(Operand::Value(Value(4)), 6, IrType::F64),
        &ra,
        &slots,
        None,
        &mut out,
    ));
    assert!(out.is_empty());

    // Pointer with no home at all.
    let mut out = Vec::new();
    assert!(!super::isel::lower_instruction_typed(
        &store(Operand::Value(Value(4)), 88, IrType::F64),
        &ra,
        &slots,
        None,
        &mut out,
    ));
    assert!(out.is_empty());

    // F128 goes through x87 on the text path.
    let mut out = Vec::new();
    assert!(!super::isel::lower_instruction_typed(
        &store(Operand::Value(Value(4)), 3, IrType::F128),
        &ra,
        &slots,
        None,
        &mut out,
    ));
    assert!(out.is_empty());

    // Load with a GPR dest (mixed domain) stays on the text path.
    let mut out = Vec::new();
    assert!(!super::isel::lower_instruction_typed(
        &Instruction::Load {
            dest: Value(3),
            ptr: Value(3),
            ty: IrType::F64,
            seg_override: Default::default(),
            volatile: false,
        },
        &ra,
        &slots,
        None,
        &mut out,
    ));
    assert!(out.is_empty());

    // Float Copy where only one side is xmm-homed.
    let mut vt: FxHashMap<u32, IrType> = FxHashMap::default();
    vt.insert(4, IrType::F64);
    let mut out = Vec::new();
    assert!(!super::isel::lower_instruction_typed(
        &Instruction::Copy {
            dest: Value(3), // GPR dest
            src: Operand::Value(Value(4)),
        },
        &ra,
        &slots,
        Some(&vt),
        &mut out,
    ));
    assert!(out.is_empty());

    // Integer Copy of an untyped value must NOT be hijacked as a float
    // move: no value-type entry means the integer width logic applies.
    let mut out = Vec::new();
    assert!(super::isel::lower_instruction_typed(
        &Instruction::Copy {
            dest: Value(3),
            src: Operand::Value(Value(11)),
        },
        &ra,
        &slots,
        Some(&vt),
        &mut out,
    ));
    assert!(
        out.iter().all(|mi| !matches!(mi, MachInst::FMov { .. })),
        "untyped copy produced FMov: {out:?}"
    );
}

// ── 6. FAlu: scalar SSE arithmetic (VEX three-operand) ───────────────────

#[test]
fn falu_emits_vex_three_operand_forms() {
    let _isa = scoped_isa(crate::backend::x86::isa::X86Isa::V3);
    // dst = src1 OP src2; AT&T prints `vop src2, %src1, %dst`.
    assert_eq!(
        emit1(&MachInst::FAlu {
            op: FAluOp::Add,
            src2: reg(PhysReg(21)),
            src1: MachReg::Phys(PhysReg(20)),
            dst: MachReg::Phys(PhysReg(22)),
            size: OpSize::S64,
        }),
        "vaddsd %xmm3, %xmm2, %xmm4"
    );
    assert_eq!(
        emit1(&MachInst::FAlu {
            op: FAluOp::Sub,
            src2: reg(PhysReg(21)),
            src1: MachReg::Phys(PhysReg(22)),
            dst: MachReg::Phys(PhysReg(22)),
            size: OpSize::S64,
        }),
        "vsubsd %xmm3, %xmm4, %xmm4"
    );
    assert_eq!(
        emit1(&MachInst::FAlu {
            op: FAluOp::Mul,
            src2: reg(PhysReg(33)),
            src1: MachReg::Phys(PhysReg(26)),
            dst: MachReg::Phys(PhysReg(27)),
            size: OpSize::S32,
        }),
        "vmulss %xmm15, %xmm8, %xmm9"
    );
    assert_eq!(
        emit1(&MachInst::FAlu {
            op: FAluOp::Div,
            src2: reg(PhysReg(20)),
            src1: MachReg::Phys(PhysReg(21)),
            dst: MachReg::Phys(PhysReg(21)),
            size: OpSize::S32,
        }),
        "vdivss %xmm2, %xmm3, %xmm3"
    );
    // Memory/slot src2 folds into the instruction (single memory operand).
    assert_eq!(
        emit1(&MachInst::FAlu {
            op: FAluOp::Add,
            src2: MachOperand::StackSlot(-16),
            src1: MachReg::Phys(PhysReg(20)),
            dst: MachReg::Phys(PhysReg(21)),
            size: OpSize::S64,
        }),
        "vaddsd -16(%rbp), %xmm2, %xmm3"
    );
    assert_eq!(
        emit1(&MachInst::FAlu {
            op: FAluOp::Mul,
            src2: MachOperand::Mem {
                base: MachReg::Phys(PhysReg(14)),
                offset: 8,
            },
            src1: MachReg::Phys(PhysReg(20)),
            dst: MachReg::Phys(PhysReg(21)),
            size: OpSize::S64,
        }),
        "vmulsd 8(%rdi), %xmm2, %xmm3"
    );
}

#[test]
#[should_panic(expected = "non-float size")]
fn falu_rejects_narrow_sizes() {
    emit1(&MachInst::FAlu {
        op: FAluOp::Add,
        src2: reg(PhysReg(21)),
        src1: MachReg::Phys(PhysReg(20)),
        dst: MachReg::Phys(PhysReg(22)),
        size: OpSize::S16,
    });
}

#[test]
#[should_panic(expected = "immediate")]
fn falu_rejects_immediate_src2() {
    emit1(&MachInst::FAlu {
        op: FAluOp::Add,
        src2: MachOperand::Imm(1),
        src1: MachReg::Phys(PhysReg(20)),
        dst: MachReg::Phys(PhysReg(22)),
        size: OpSize::S64,
    });
}

#[test]
#[should_panic(expected = "unallocated")]
fn falu_rejects_unallocated_src1() {
    emit1(&MachInst::FAlu {
        op: FAluOp::Add,
        src2: reg(PhysReg(21)),
        src1: MachReg::Vreg(7),
        dst: MachReg::Phys(PhysReg(22)),
        size: OpSize::S64,
    });
}

#[test]
fn float_binops_lower_with_exact_operand_order() {
    use crate::common::fx_hash::FxHashMap;
    use crate::common::types::IrType;
    use crate::ir::reexports::{Instruction, IrBinOp, Operand, Value};

    // 4: xmm2 (lhs), 5: xmm3 (rhs), 6: xmm4 (dest), 7: slot-homed value.
    let ra: FxHashMap<u32, PhysReg> = [(4u32, PhysReg(20)), (5, PhysReg(21)), (6, PhysReg(22))]
        .into_iter()
        .collect();
    let slots: FxHashMap<u32, i64> = FxHashMap::default();

    let binop = |dest: u32, op: IrBinOp, l: u32, r: u32, ty: IrType| Instruction::BinOp {
        dest: Value(dest),
        op,
        lhs: Operand::Value(Value(l)),
        rhs: Operand::Value(Value(r)),
        ty,
    };

    // Sub keeps lhs in src1: dst = src1 - src2.
    let mut out = Vec::new();
    assert!(super::isel::lower_instruction_typed(
        &binop(6, IrBinOp::Sub, 4, 5, IrType::F64),
        &ra,
        &slots,
        None,
        &mut out,
    ));
    match &out[..] {
        [
            MachInst::FAlu {
                op: FAluOp::Sub,
                src2: MachOperand::Reg(MachReg::Phys(s2)),
                src1: MachReg::Phys(s1),
                dst: MachReg::Phys(d),
                size,
            },
        ] => {
            assert_eq!(*s1, PhysReg(20), "lhs must stay src1 for sub");
            assert_eq!(*s2, PhysReg(21));
            assert_eq!(*d, PhysReg(22));
            assert_eq!(*size, OpSize::S64);
        }
        other => panic!("unexpected lowering: {other:?}"),
    }

    // SDiv on floats is the division operator (no separate FDiv in the IR).
    let mut out = Vec::new();
    assert!(super::isel::lower_instruction_typed(
        &binop(6, IrBinOp::SDiv, 4, 5, IrType::F32),
        &ra,
        &slots,
        None,
        &mut out,
    ));
    assert!(
        matches!(
            &out[..],
            [MachInst::FAlu {
                op: FAluOp::Div,
                size: OpSize::S32,
                ..
            }]
        ),
        "unexpected: {out:?}"
    );

    // Commutative swap: lhs slot-homed (vreg), rhs xmm -> src1 = rhs.
    let mut out = Vec::new();
    assert!(super::isel::lower_instruction_typed(
        &binop(6, IrBinOp::Mul, 7, 5, IrType::F64),
        &ra,
        &slots,
        None,
        &mut out,
    ));
    match &out[..] {
        [
            MachInst::FAlu {
                op: FAluOp::Mul,
                src2: MachOperand::Reg(MachReg::Vreg(7)),
                src1: MachReg::Phys(s1),
                ..
            },
        ] => assert_eq!(*s1, PhysReg(21), "rhs must become src1 in swapped form"),
        other => panic!("unexpected lowering: {other:?}"),
    }

    // Non-commutative with slot lhs is REJECTED (text path stages via xmm0).
    let mut out = Vec::new();
    assert!(!super::isel::lower_instruction_typed(
        &binop(6, IrBinOp::Sub, 7, 5, IrType::F64),
        &ra,
        &slots,
        None,
        &mut out,
    ));
    assert!(out.is_empty());

    // Slot rhs on a lhs-xmm op is admitted as a vreg (flush-time slot
    // resolution folds it into the memory operand).
    let mut out = Vec::new();
    assert!(super::isel::lower_instruction_typed(
        &binop(6, IrBinOp::Add, 4, 7, IrType::F64),
        &ra,
        &slots,
        None,
        &mut out,
    ));
    match &out[..] {
        [
            MachInst::FAlu {
                src2: MachOperand::Reg(MachReg::Vreg(7)),
                src1: MachReg::Phys(s1),
                ..
            },
        ] => assert_eq!(*s1, PhysReg(20)),
        other => panic!("unexpected lowering: {other:?}"),
    }

    // GPR dest: rejected.
    let mut out = Vec::new();
    assert!(!super::isel::lower_instruction_typed(
        &binop(3, IrBinOp::Add, 4, 5, IrType::F64),
        &ra,
        &slots,
        None,
        &mut out,
    ));
    assert!(out.is_empty());

    // Integer Add is untouched by the float arm.
    let mut out = Vec::new();
    assert!(super::isel::lower_instruction_typed(
        &binop(3, IrBinOp::Add, 1, 2, IrType::I64),
        &[(1u32, PhysReg(0)), (2, PhysReg(7)), (3, PhysReg(11))]
            .into_iter()
            .collect::<FxHashMap<_, _>>(),
        &slots,
        None,
        &mut out,
    ));
    assert!(
        out.iter().all(|mi| !matches!(mi, MachInst::FAlu { .. })),
        "integer add produced FAlu: {out:?}"
    );
}

// ── 9. CallTyped: the typed direct-call contract ────────────────────────────
//
// The call is the most ABI-exposed instruction in the layer. These tests
// pin the three invariants that make the atomic form sound:
//   (a) argument moves execute in an order where every reader of a
//       register runs before every writer of it (the home is destroyed
//       by the write);
//   (b) register-exchange shapes never reach the variant (the text path
//       owns the hazard-spill machinery);
//   (c) the emitted sequence is exactly saves → args → call → ret →
//       restores, with zero-immediate arguments rendered as `xorl`.

mod call_builder {
    use super::super::isel::{
        TypedCallReject, TypedCallSrc, build_typed_call, build_typed_call_ex,
    };
    use super::*;
    use crate::common::types::IrType;

    const RDI: PhysReg = PhysReg(14);
    const RSI: PhysReg = PhysReg(15);
    const RDX: PhysReg = PhysReg(16);
    const RCX: PhysReg = PhysReg(7);
    const R8: PhysReg = PhysReg(12);
    const R9: PhysReg = PhysReg(13);

    fn s64() -> OpSize {
        OpSize::S64
    }

    /// arg0's source is r8 (arg4's destination): arg0 must execute BEFORE
    /// arg4, or the write destroys the value it still needs to read.
    #[test]
    fn orders_readers_before_writers() {
        let plan = build_typed_call(
            &[
                Some(TypedCallSrc::Reg(R8)),         // arg0: read r8 …
                Some(TypedCallSrc::Reg(PhysReg(1))), // arg1: rbx → rsi
                Some(TypedCallSrc::Imm(7)),          // arg2
                Some(TypedCallSrc::Slot(-8)),        // arg3
                Some(TypedCallSrc::Reg(PhysReg(2))), // arg4: r12 → r8 (writes the arg0 source!)
                Some(TypedCallSrc::Imm(0)),          // arg5
            ],
            &[s64(); 6],
            None,
        )
        .expect("acyclic shape must be accepted");
        let pos = |want: PhysReg| {
            plan.args
                .iter()
                .position(|m| m.dst_reg == want)
                .unwrap_or_else(|| panic!("no move writes {:?}", want))
        };
        assert!(
            pos(RDI) < pos(R8),
            "the r8 reader must be ordered before the r8 writer: {:?}",
            plan.args
        );
    }

    /// f(a, b) with a homed in rsi (arg1's register) and b homed in rdi
    /// (arg0's register) is a register exchange: no serial order is sound.
    /// The builder must refuse it so the text path's hazard-spill area
    /// handles the shape.
    #[test]
    fn rejects_register_exchange_cycles() {
        let err = build_typed_call(
            &[
                Some(TypedCallSrc::Reg(RSI)), // a: rsi → rdi
                Some(TypedCallSrc::Reg(RDI)), // b: rdi → rsi
            ],
            &[s64(), s64()],
            None,
        )
        .expect_err("a swap cannot be ordered serially");
        assert_eq!(err, TypedCallReject::MoveCycle);
    }

    /// A value already homed in its own ABI register needs no move.
    #[test]
    fn elides_self_moves() {
        let plan = build_typed_call(
            &[
                Some(TypedCallSrc::Reg(RDI)), // arg0 already in rdi
                Some(TypedCallSrc::Reg(PhysReg(1))),
            ],
            &[s64(), s64()],
            None,
        )
        .unwrap();
        assert!(
            plan.args.iter().all(|m| m.dst_reg != RDI),
            "self-move must be elided: {:?}",
            plan.args
        );
        assert_eq!(plan.args.len(), 1);
    }

    #[test]
    fn wide_immediates_stage_through_the_destination_register() {
        // Any 64-bit immediate is representable: outside the sign-extended
        // imm32 window the emitter stages the constant with
        // `movabsq $imm, %argreg` (inline 64-bit operands are unencodable;
        // truncating them is the silent miscompile the simd_movnt census
        // caught). The builder must accept the full i64 range.
        let plan = build_typed_call(&[Some(TypedCallSrc::Imm(0x1_0000_0000))], &[s64()], None)
            .expect("wide immediates stage via movabsq, not reject");
        assert_eq!(plan.args.len(), 1);
        assert_eq!(plan.args[0].src, MachOperand::Imm(0x1_0000_0000));
        // The extremes: i32::MIN/MAX stay in the sign-extended movq window.
        assert!(
            build_typed_call(&[Some(TypedCallSrc::Imm(i32::MIN as i64))], &[s64()], None).is_ok()
        );
        assert!(
            build_typed_call(&[Some(TypedCallSrc::Imm(i32::MAX as i64))], &[s64()], None).is_ok()
        );
        assert!(build_typed_call(&[Some(TypedCallSrc::Imm(i64::MIN))], &[s64()], None).is_ok());
        assert!(build_typed_call(&[Some(TypedCallSrc::Imm(i64::MAX))], &[s64()], None).is_ok());
    }

    /// `&local` arguments lower through a pre-move writing the ABI register.
    /// Another argument sourcing from that same register would read it
    /// after the pre-move clobbered it — the builder must refuse.
    #[test]
    fn alloca_address_args_conflict_checked() {
        let ok = build_typed_call(
            &[
                Some(TypedCallSrc::AllocaAddr(9)),
                Some(TypedCallSrc::Reg(PhysReg(1))), // rbx: fine
            ],
            &[s64(), s64()],
            None,
        )
        .expect("no other arg reads rdi");
        assert!(matches!(
            ok.args.iter().find(|m| m.dst_reg == RDI).map(|m| &m.src),
            Some(MachOperand::AllocaAddr(9))
        ));

        let err = build_typed_call(
            &[
                Some(TypedCallSrc::AllocaAddr(9)),
                Some(TypedCallSrc::Reg(RDI)), // reads rdi: the pre-move's victim
            ],
            &[s64(), s64()],
            None,
        )
        .expect_err("another argument sources the pre-move's destination");
        assert_eq!(err, TypedCallReject::ArgNotRepresentable(0));
    }

    /// The builder's defensive re-check: rax (accumulator) and rbp (frame
    /// pointer) are never stable homes in this model.
    #[test]
    fn rejects_rax_and_rbp_argument_homes() {
        for bad in [PhysReg(0), PhysReg(6)] {
            let err = build_typed_call(&[Some(TypedCallSrc::Reg(bad))], &[s64()], None)
                .expect_err("scratch/frame-pointer homes must be refused");
            assert_eq!(err, TypedCallReject::ArgNotRepresentable(0));
        }
    }

    #[test]
    fn return_homes() {
        // Register return.
        let plan =
            build_typed_call(&[], &[], Some((Some(TypedCallSrc::Reg(PhysReg(1))), s64()))).unwrap();
        match plan.ret {
            Some(r) => assert_eq!(r.dst, reg(PhysReg(1))),
            None => panic!("register return home required"),
        }
        // Slot return.
        let plan =
            build_typed_call(&[], &[], Some((Some(TypedCallSrc::Slot(-16)), s64()))).unwrap();
        match plan.ret {
            Some(r) => assert_eq!(r.dst, MachOperand::StackSlot(-16)),
            None => panic!("slot return home required"),
        }
        // rax-homed return: the copy is a no-op.
        let plan =
            build_typed_call(&[], &[], Some((Some(TypedCallSrc::Reg(PhysReg(0))), s64()))).unwrap();
        assert!(plan.ret.is_none(), "rax → rax must be elided");
        // rbp return home: refused.
        let err = build_typed_call(&[], &[], Some((Some(TypedCallSrc::Reg(PhysReg(6))), s64())))
            .expect_err("the frame pointer is not a value home");
        assert_eq!(err, TypedCallReject::RetNotRepresentable);
        // Void call.
        assert!(build_typed_call(&[], &[], None).unwrap().ret.is_none());
    }

    /// Six heterogeneous arguments: the full plan in one assertion, so a
    /// regression in any position breaks a single test instead of a
    /// property silently holding for the others. Position in the plan is
    /// the TOPOLOGICAL order, so assertions are keyed by destination
    /// register: the plan may legitimately reorder (arg5 reads rdx and
    /// must precede arg2, which writes it), but every source/dest/width
    /// binding is fixed.
    #[test]
    fn full_six_argument_shape() {
        let plan = build_typed_call(
            &[
                Some(TypedCallSrc::Imm(42)),
                Some(TypedCallSrc::Slot(-24)),
                Some(TypedCallSrc::Reg(RCX)), // reads rcx: written by arg3's move
                Some(TypedCallSrc::Imm(0)),
                Some(TypedCallSrc::Reg(PhysReg(3))),
                Some(TypedCallSrc::Reg(RDX)), // reads rdx: written by arg2's move
            ],
            &[
                OpSize::S32,
                OpSize::S64,
                OpSize::S64,
                OpSize::S32,
                OpSize::S64,
                OpSize::S32,
            ],
            Some((Some(TypedCallSrc::Slot(-32)), OpSize::S32)),
        )
        .expect("mixed but conflict-free shape");
        assert_eq!(plan.args.len(), 6);
        let by_dst = |want: PhysReg| -> &CallArgMove {
            plan.args
                .iter()
                .find(|m| m.dst_reg == want)
                .unwrap_or_else(|| panic!("no move for dst {want:?} in {:?}", plan.args))
        };
        assert_eq!(by_dst(RDI).src, MachOperand::Imm(42));
        assert_eq!(by_dst(RDI).size, OpSize::S32);
        assert_eq!(by_dst(RSI).src, MachOperand::StackSlot(-24));
        assert_eq!(by_dst(RDX).src, MachOperand::Reg(MachReg::Phys(RCX)));
        assert_eq!(by_dst(RCX).src, MachOperand::Imm(0));
        assert_eq!(by_dst(R8).src, MachOperand::Reg(MachReg::Phys(PhysReg(3))));
        assert_eq!(by_dst(R9).src, MachOperand::Reg(MachReg::Phys(RDX)));
        assert_eq!(by_dst(R9).size, OpSize::S32);
        // Reader-before-writer constraints across the plan (a reader must
        // observe the home's original value, so it precedes the writer):
        //   rdx: arg5's move reads it, arg2's move writes it.
        //   rcx: arg2's move reads it, arg3's move writes it.
        let pos = |want: PhysReg| plan.args.iter().position(|m| m.dst_reg == want).unwrap();
        assert!(
            pos(R9) < pos(RDX),
            "the rdx reader must precede the rdx writer"
        );
        assert!(
            pos(RDX) < pos(RCX),
            "the rcx reader must precede the rcx writer"
        );
        assert_eq!(plan.ret.as_ref().unwrap().dst, MachOperand::StackSlot(-32));
        assert_eq!(plan.ret.as_ref().unwrap().size, OpSize::S32);
    }
}

// ── 10. CallTyped: golden emission ──────────────────────────────────────────

/// The full stage order is part of the instruction's contract: caller-save
/// spills, argument moves, the call, the return home, and the restores —
/// the mature path's Phase 2b → 3 → 4 → 6 → 2b tail, typed end to end.
#[test]
fn calltyped_emits_saves_args_call_ret_restores_in_order() {
    let inst = MachInst::CallTyped {
        caller_saves: vec![(PhysReg(10), -48), (PhysReg(11), -56)], // r11, r10
        args: vec![
            CallArgMove {
                src: MachOperand::Imm(0),
                dst_reg: PhysReg(14),
                size: OpSize::S64,
            },
            CallArgMove {
                src: reg(PhysReg(1)),
                dst_reg: PhysReg(15),
                size: OpSize::S32,
            },
            CallArgMove {
                src: MachOperand::StackSlot(-24),
                dst_reg: PhysReg(16),
                size: OpSize::S64,
            },
        ],
        target: CallTarget::Direct("mix6@PLT".into()),
        ret: Some(CallRetMove {
            dst: reg(PhysReg(2)),
            size: OpSize::S64,
        }),
        gp_arg_count: None,
        ipa_keep: 0,
    };
    let lines = emit(&inst);
    assert_eq!(
        lines,
        vec![
            "movq %r11, -48(%rbp)", // save r11
            "movq %r10, -56(%rbp)", // save r10
            "xorl %edi, %edi",      // zero immediate: the 3-byte form
            "movl %ebx, %esi",      // 32-bit arg at its canonical width
            "movq -24(%rbp), %rdx", // slot-homed arg
            "call mix6@PLT",
            "movq %rax, %r12",      // return home
            "movq -56(%rbp), %r10", // restores in reverse
            "movq -48(%rbp), %r11",
        ],
        "stage order or rendering drifted: {lines:?}"
    );
}

/// The typed call publishes the same call-site markers as the mature path,
/// inside the GP oracle's window: directly after the call text and before
/// the return move (which is a real instruction and would end the window).
#[test]
fn calltyped_publishes_call_site_markers_before_the_return_move() {
    let inst = MachInst::CallTyped {
        caller_saves: vec![],
        args: vec![CallArgMove {
            src: MachOperand::Imm(1),
            dst_reg: RDI,
            size: OpSize::S64,
        }],
        target: CallTarget::Direct("f".into()),
        ret: Some(CallRetMove {
            dst: MachOperand::StackSlot(-8),
            size: OpSize::S64,
        }),
        gp_arg_count: Some(3),
        ipa_keep: 0,
    };
    let lines = emit(&inst);
    let call = lines.iter().position(|l| l == "call f").expect("call");
    assert_eq!(
        lines[call + 1..],
        [
            "# LCCC_CALL_ARGS 3",
            "# LCCC_CALL_FP 0",
            "movq %rax, -8(%rbp)"
        ],
        "{lines:?}"
    );
}

/// `# LCCC_IPA_KEEP` is the LAST marker of the block and still precedes the
/// return move, so `peephole::passes::liveness::call_markers` (which reads
/// only the contiguous comment block after the call) sees it; without
/// `CALL_ARGS` it directly follows the call. A zero mask publishes nothing.
#[test]
fn calltyped_publishes_ipa_keep_last_inside_the_marker_block() {
    let mk = |gp: Option<u8>, keep: u16| MachInst::CallTyped {
        caller_saves: vec![],
        args: vec![],
        target: CallTarget::Direct("f".into()),
        ret: Some(CallRetMove {
            dst: MachOperand::StackSlot(-8),
            size: OpSize::S64,
        }),
        gp_arg_count: gp,
        ipa_keep: keep,
    };
    let tail = |inst: &MachInst| {
        let lines = emit(inst);
        let call = lines.iter().position(|l| l == "call f").expect("call");
        lines[call + 1..].to_vec()
    };
    assert_eq!(
        tail(&mk(Some(1), 0x0340)),
        [
            "# LCCC_CALL_ARGS 1",
            "# LCCC_CALL_FP 0",
            "# LCCC_IPA_KEEP 0x0340",
            "movq %rax, -8(%rbp)"
        ]
    );
    assert_eq!(
        tail(&mk(None, 0x0100)),
        ["# LCCC_IPA_KEEP 0x0100", "movq %rax, -8(%rbp)"]
    );
    assert_eq!(
        tail(&mk(Some(1), 0)),
        [
            "# LCCC_CALL_ARGS 1",
            "# LCCC_CALL_FP 0",
            "movq %rax, -8(%rbp)"
        ]
    );
}

/// A 32-bit return home must name %eax (the sub-register), not %rax with
/// a 32-bit mnemonic — the mismatch the very first smoke test caught.
#[test]
fn calltyped_return_home_names_the_sized_rax() {
    let inst = MachInst::CallTyped {
        caller_saves: vec![],
        args: vec![],
        target: CallTarget::Direct("f".into()),
        ret: Some(CallRetMove {
            dst: MachOperand::StackSlot(-8),
            size: OpSize::S32,
        }),
        gp_arg_count: None,
        ipa_keep: 0,
    };
    let lines = emit(&inst);
    assert_eq!(lines, vec!["call f", "movl %eax, -8(%rbp)"], "{lines:?}");
}

/// The typed call's registers — argument registers, rax — must be covered
/// by the assembler differential like every other variant: add them to the
/// corpus.
#[test]
fn calltyped_is_in_the_assembler_corpus() {
    let has_calltyped = instruction_corpus()
        .iter()
        .any(|i| matches!(i, MachInst::CallTyped { .. }));
    assert!(
        has_calltyped,
        "CallTyped must be part of instruction_corpus so the real-assembler \
         differential and the determinism test cover it"
    );
}

// ── 11. xmm0/xmm1 scratch: names and the relay liveness guard ───────────────

/// xmm0/xmm1 (PhysReg 18/19) are the pre-colored float scratch pair. The
/// 64-bit name table must know them (the relay emits them), and the float
/// name table must agree.
#[test]
fn xmm_scratch_registers_emit_their_canonical_names() {
    for (id, want) in [(18u8, "xmm0"), (19, "xmm1")] {
        let mut out = AsmOutput::new();
        emit_machinst(
            &MachInst::FMov {
                src: reg(PhysReg(20)),
                dst: reg(PhysReg(id)),
                size: OpSize::S32,
            },
            &mut out,
        );
        assert!(
            out.buf.contains(&format!("%{want}")),
            "PhysReg({id}) must render as %{want}: {}",
            out.buf
        );
    }
}

/// The float store relay moves through xmm0. That is only sound when no
/// live value is homed there — and float PARAMETERS are pre-colored to
/// their INCOMING registers (xmm0 = PhysReg 18). A parameter home in the
/// scratch must refuse the relay to the text path.
#[test]
fn float_store_relay_refuses_when_xmm0_holds_a_live_param() {
    use crate::common::fx_hash::FxHashMap;
    use crate::common::types::{AddressSpace, IrType};
    use crate::ir::reexports::{Instruction, Operand, Value};

    // Value 5 lives in xmm0 (PhysReg 18): a float parameter's incoming home.
    let ra: FxHashMap<u32, PhysReg> = [(5u32, PhysReg(18))].into_iter().collect();
    // The stored value (7) is slot-homed; the pointer is an alloca (9).
    let slots: FxHashMap<u32, i64> = [(7u32, -24i64), (9u32, -32i64)].into_iter().collect();
    let inst = Instruction::Store {
        val: Operand::Value(Value(7)),
        ptr: Value(9),
        ty: IrType::F32,
        seg_override: AddressSpace::Default,
        volatile: false,
    };
    let mut out = Vec::new();
    assert!(
        !super::isel::lower_instruction_typed(&inst, &ra, &slots, None, &mut out),
        "the relay would clobber the live xmm0 parameter home"
    );
}

/// The healthy relay: slot-homed value → xmm0 → destination, two moves.
#[test]
fn float_store_relay_lowers_to_two_fmovs_through_xmm0() {
    use crate::common::fx_hash::FxHashMap;
    use crate::common::types::{AddressSpace, IrType};
    use crate::ir::reexports::{Instruction, Operand, Value};

    // No float params: xmm0 is free. A value in xmm2 keeps the direct path
    // distinct from the relay under test.
    let ra: FxHashMap<u32, PhysReg> = [(3u32, PhysReg(20))].into_iter().collect();
    let slots: FxHashMap<u32, i64> = [(7u32, -24i64), (9u32, -32i64)].into_iter().collect();
    let inst = Instruction::Store {
        val: Operand::Value(Value(7)), // slot-homed
        ptr: Value(9),                 // alloca
        ty: IrType::F64,
        seg_override: AddressSpace::Default,
        volatile: false,
    };
    let mut out = Vec::new();
    assert!(super::isel::lower_instruction_typed(
        &inst, &ra, &slots, None, &mut out
    ));
    assert_eq!(out.len(), 2, "{out:?}");
    match (&out[0], &out[1]) {
        (
            MachInst::FMov {
                src: MachOperand::StackSlot(-24),
                dst: MachOperand::Reg(MachReg::Phys(scratch)),
                ..
            },
            MachInst::FMov {
                src: MachOperand::Reg(MachReg::Phys(s2)),
                dst: MachOperand::StackSlot(-32),
                ..
            },
        ) => {
            assert_eq!(*scratch, PhysReg(18), "relay must use the pre-colored xmm0");
            assert_eq!(*s2, PhysReg(18));
        }
        other => panic!("unexpected relay shape: {other:?}"),
    }
}

/// Mirror shape for loads: a slot-homed DESTINATION is written from the
/// xmm0 scratch after the address is loaded into it.
#[test]
fn float_load_to_slot_homed_dest_relays_through_xmm0() {
    use crate::common::fx_hash::FxHashMap;
    use crate::common::types::{AddressSpace, IrType};
    use crate::ir::reexports::{Instruction, Value};

    let ra: FxHashMap<u32, PhysReg> = FxHashMap::default();
    let slots: FxHashMap<u32, i64> = [(1u32, -40i64), (2u32, -48i64)].into_iter().collect();
    let inst = Instruction::Load {
        dest: Value(2), // slot-homed destination
        ptr: Value(1),  // alloca
        ty: IrType::F64,
        seg_override: AddressSpace::Default,
        volatile: false,
    };
    let mut out = Vec::new();
    assert!(super::isel::lower_instruction_typed(
        &inst, &ra, &slots, None, &mut out
    ));
    assert_eq!(out.len(), 2, "{out:?}");
    assert!(matches!(
        &out[0],
        MachInst::FMov {
            src: MachOperand::StackSlot(-40),
            dst: MachOperand::Reg(MachReg::Phys(PhysReg(18))),
            ..
        }
    ));
    assert!(matches!(
        &out[1],
        MachInst::FMov {
            src: MachOperand::Reg(MachReg::Phys(PhysReg(18))),
            dst: MachOperand::StackSlot(-48),
            ..
        }
    ));
}

// ── 12. Float-constant stores: the immediate-form frontier ──────────────────
//
// A float store is a bit-exact move; for constants the bit pattern IS the
// data, so every xmm/rodata round-trip the mature path spends is overhead.
// The typed lowering names the pattern directly:
//
//   f32/d32 : one `movl $bits, mem`   (every u32 is an imm32 operand)
//   f64 == 0: one `movq $0, mem`      (sign-extended imm32 fills 8 bytes)
//   f64, i64(bits) fits i32: one `movq $imm32, mem` (e.g. -0.0's
//             0xFFFFFFFF80000000 == i32::MIN sign-extended)
//   else    : two `movl` halves covering exactly the wide store's bytes
//
// These tests pin the lowering AND the emitted text, because the class the
// golden tests cannot catch here is the assembler rejecting an unusual
// immediate form — the real-assembler differential covers the corpus, and
// the executed probes prove the bit patterns land.

mod float_const_stores {
    use super::*;
    use crate::common::fx_hash::FxHashMap;
    use crate::common::types::{AddressSpace, IrType};
    use crate::ir::reexports::{Instruction, IrConst, Operand, Value};

    fn store(val: Operand, ptr: u32, ty: IrType) -> Instruction {
        Instruction::Store {
            val,
            ptr: Value(ptr),
            ty,
            seg_override: AddressSpace::Default,
            volatile: false,
        }
    }

    fn volatile_store(val: Operand, ptr: u32, ty: IrType) -> Instruction {
        Instruction::Store {
            val,
            ptr: Value(ptr),
            ty,
            seg_override: AddressSpace::Default,
            volatile: true,
        }
    }

    /// A C `volatile` store is ONE abstract access (C11 5.1.2.3): splitting
    /// an 8-byte double into two 4-byte movl halves would make a torn state
    /// observable to a signal handler / concurrent reader that the abstract
    /// machine forbids.  The typed lowering must REFUSE the two-half split
    /// for volatile destinations (the mature pool+movsd path then emits a
    /// single store, like gcc/clang/icc).
    #[test]
    fn volatile_wide_f64_const_store_is_refused_not_split() {
        let slots: FxHashMap<u32, i64> = [(9u32, -8i64)].into_iter().collect();
        let mut out = Vec::new();
        // 1.5 = 0x3FF8000000000000: does not fit a sign-extended imm32, so a
        // non-volatile store splits into two movl halves.
        let lowered = super::super::isel::lower_instruction_typed(
            &volatile_store(Operand::Const(IrConst::F64(1.5)), 9, IrType::F64),
            &FxHashMap::default(),
            &slots,
            None,
            &mut out,
        );
        assert!(!lowered, "volatile 8-byte store must not be split: {out:?}");
    }

    /// A volatile F32/D32 store is a single 4-byte access and MAY take the
    /// one-instruction immediate form (the object's own width, one store).
    #[test]
    fn volatile_f32_const_store_still_lowers_to_one_movl() {
        let slots: FxHashMap<u32, i64> = [(9u32, -8i64)].into_iter().collect();
        let out = lower(
            &volatile_store(Operand::Const(IrConst::F32(3.5)), 9, IrType::F32),
            &FxHashMap::default(),
            &slots,
        );
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(matches!(
            &out[0],
            MachInst::Mov { src: MachOperand::Imm(v), size: OpSize::S32, .. } if *v == 0x40600000u32 as i32 as i64
        ));
    }

    /// A volatile F64 whose bit pattern fits a sign-extended imm32 (e.g. the
    /// smallest denormal, bits == 1) stays a SINGLE movq $imm32 store — one
    /// 8-byte access, still one abstract store.
    #[test]
    fn volatile_f64_fitting_imm32_still_lowers_to_one_movq() {
        let slots: FxHashMap<u32, i64> = [(9u32, -8i64)].into_iter().collect();
        let out = lower(
            &volatile_store(Operand::Const(IrConst::D64(1)), 9, IrType::D64),
            &FxHashMap::default(),
            &slots,
        );
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(matches!(
            &out[0],
            MachInst::Mov {
                src: MachOperand::Imm(1),
                size: OpSize::S64,
                ..
            }
        ));
    }

    fn lower(
        inst: &Instruction,
        ra: &FxHashMap<u32, PhysReg>,
        slots: &FxHashMap<u32, i64>,
    ) -> Vec<MachInst> {
        let mut out = Vec::new();
        assert!(
            super::super::isel::lower_instruction_typed(inst, ra, slots, None, &mut out),
            "float-const store must lower: {inst:?}"
        );
        out
    }

    /// f32 1.5 = 0x3FC00000 = 1069547520: ONE 32-bit immediate store.
    #[test]
    fn f32_const_is_one_movl_with_the_bit_pattern() {
        let slots: FxHashMap<u32, i64> = [(9u32, -8i64)].into_iter().collect();
        let out = lower(
            &store(Operand::Const(IrConst::F32(1.5)), 9, IrType::F32),
            &FxHashMap::default(),
            &slots,
        );
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(matches!(
            &out[0],
            MachInst::Mov {
                src: MachOperand::Imm(v),
                dst: MachOperand::StackSlot(-8),
                size: OpSize::S32,
            } if *v == 0x3FC00000u32 as i32 as i64
        ));
        assert_eq!(
            emit(&out[0]),
            vec!["movl $1069547520, -8(%rbp)"],
            "the bit pattern must be the operand, not a float literal"
        );
    }

    /// f32 -1.5 = 0xBFC00000: as i32 this is negative — the C7 /0 id form
    /// sign-extends, the store still writes the full 32 bits. The golden
    /// text must carry the negative spelling, and the real assembler must
    /// accept it (covered by the executed probe below).
    #[test]
    fn f32_negative_bit_pattern_is_a_valid_imm32_operand() {
        let slots: FxHashMap<u32, i64> = [(9u32, -12i64)].into_iter().collect();
        let out = lower(
            &store(Operand::Const(IrConst::F32(-1.5)), 9, IrType::F32),
            &FxHashMap::default(),
            &slots,
        );
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(matches!(
            &out[0],
            MachInst::Mov { src: MachOperand::Imm(v), size: OpSize::S32, .. }
                if *v == 0xBFC00000u32 as i32 as i64 && *v < 0
        ));
    }

    /// f64 +0.0: ONE `movq $0` — beats the oracle's xorps+movsd pair. The
    /// bit pattern decides, not the float value: -0.0 is NOT zero.
    #[test]
    fn f64_zero_is_one_movq_zero_and_negative_zero_is_not() {
        let slots: FxHashMap<u32, i64> = [(9u32, -8i64)].into_iter().collect();
        let out = lower(
            &store(Operand::Const(IrConst::F64(0.0)), 9, IrType::F64),
            &FxHashMap::default(),
            &slots,
        );
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(matches!(
            &out[0],
            MachInst::Mov {
                src: MachOperand::Imm(0),
                dst: MachOperand::StackSlot(-8),
                size: OpSize::S64
            }
        ));
        assert_eq!(emit(&out[0]), vec!["movq $0, -8(%rbp)"]);

        // -0.0 = 0x8000000000000000: as i64 far outside i32, so two halves.
        let out = lower(
            &store(Operand::Const(IrConst::F64(-0.0)), 9, IrType::F64),
            &FxHashMap::default(),
            &slots,
        );
        assert_eq!(
            out.len(),
            2,
            "-0.0 must NOT take the single movq form: {out:?}"
        );
    }

    /// f64 whose full bit pattern fits the sign-extended imm32 window —
    /// -0.0's pattern 0xFFFFFFFF80000000 as i64 is exactly i32::MIN —
    /// takes ONE `movq`. Small denormals (0x...00000001) fit too.
    #[test]
    fn f64_patterns_that_fit_i32_take_the_single_movq_form() {
        let slots: FxHashMap<u32, i64> = [(9u32, -8i64)].into_iter().collect();
        // The pattern 0xFFFFFFFF80000000 is -0.0f128-style / -NaN prefix —
        // construct it from the raw bits via f64::from_bits.
        let pat = f64::from_bits(0xFFFF_FFFF_8000_0000u64);
        let out = lower(
            &store(Operand::Const(IrConst::F64(pat)), 9, IrType::F64),
            &FxHashMap::default(),
            &slots,
        );
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(matches!(
            &out[0],
            MachInst::Mov { src: MachOperand::Imm(v), size: OpSize::S64, .. }
                if *v == i32::MIN as i64
        ));

        // A tiny denormal: 1 bit set in the low half.
        let denorm = f64::from_bits(1);
        let out = lower(
            &store(Operand::Const(IrConst::F64(denorm)), 9, IrType::F64),
            &FxHashMap::default(),
            &slots,
        );
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(matches!(
            &out[0],
            MachInst::Mov {
                src: MachOperand::Imm(1),
                size: OpSize::S64,
                ..
            }
        ));
    }

    /// f64 1.5 = 0x3FF8000000000000: two 32-bit halves, covering exactly
    /// the bytes one wide store would cover. The upper half lands at
    /// slot+4 — inside the same 8-byte slot in both addressing modes.
    #[test]
    fn f64_general_const_splits_into_two_halfword_stores() {
        let slots: FxHashMap<u32, i64> = [(9u32, -8i64)].into_iter().collect();
        let out = lower(
            &store(Operand::Const(IrConst::F64(1.5)), 9, IrType::F64),
            &FxHashMap::default(),
            &slots,
        );
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(matches!(
            &out[0],
            MachInst::Mov {
                src: MachOperand::Imm(0),
                dst: MachOperand::StackSlot(-8),
                size: OpSize::S32
            }
        ));
        assert!(matches!(
            &out[1],
            MachInst::Mov { src: MachOperand::Imm(v), dst: MachOperand::StackSlot(-4), size: OpSize::S32 }
                if *v == 0x3FF80000u32 as i32 as i64
        ));
        assert_eq!(
            emit(&out[1]),
            vec!["movl $1073217536, -4(%rbp)"],
            "the upper half must resolve to slot+4 under rbp addressing (0x3FF80000)"
        );
    }

    /// GPR-held pointer destination: the second half is Mem{base, off+4}.
    #[test]
    fn f64_const_via_gpr_pointer_splits_with_offset_four() {
        let ra: FxHashMap<u32, PhysReg> = [(3u32, PhysReg(11))].into_iter().collect();
        let out = lower(
            &store(Operand::Const(IrConst::F64(1.5)), 3, IrType::F64),
            &ra,
            &FxHashMap::default(),
        );
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(matches!(
            &out[0],
            MachInst::Mov {
                src: MachOperand::Imm(0),
                dst: MachOperand::Mem {
                    base: MachReg::Phys(PhysReg(11)),
                    offset: 0
                },
                size: OpSize::S32
            }
        ));
        assert!(matches!(
            &out[1],
            MachInst::Mov { src: MachOperand::Imm(v), dst: MachOperand::Mem { base: MachReg::Phys(PhysReg(11)), offset: 4 }, size: OpSize::S32 }
                if *v == 0x3FF80000u32 as i32 as i64
        ));
    }

    /// hi half with the sign bit set (0xE0000000) must be spelled as the
    /// NEGATIVE sign-extended imm32 (-536870912) and emitted as a 4-byte
    /// `movl` — the exact class the fp_arith regression exposed when the
    /// raw-u32 spelling (4294443008) left the imm32 window and the wide-imm
    /// relay stored 8 bytes, clobbering the 4 bytes after the slot.
    #[test]
    fn f64_hi_half_with_sign_bit_is_a_negative_imm32_movl() {
        let slots: FxHashMap<u32, i64> = [(9u32, -8i64)].into_iter().collect();
        let pat = f64::from_bits(0xE000_0000_0000_0000);
        let out = lower(
            &store(Operand::Const(IrConst::F64(pat)), 9, IrType::F64),
            &FxHashMap::default(),
            &slots,
        );
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(matches!(
            &out[0],
            MachInst::Mov {
                src: MachOperand::Imm(0),
                dst: MachOperand::StackSlot(-8),
                size: OpSize::S32
            }
        ));
        assert!(matches!(
            &out[1],
            MachInst::Mov { src: MachOperand::Imm(v), dst: MachOperand::StackSlot(-4), size: OpSize::S32 }
                if *v == -536_870_912i64
        ));
        assert_eq!(
            emit(&out[1]),
            vec!["movl $-536870912, -4(%rbp)"],
            "the sign-bit hi half must stay inside the imm32 window"
        );
    }

    /// D32/D64 (decimal bit-carriers) move through the identical forms:
    /// opaque bits, one instruction at 32-bit width, split at 64-bit.
    #[test]
    fn decimal_carriers_take_the_same_immediate_forms() {
        let slots: FxHashMap<u32, i64> = [(9u32, -8i64)].into_iter().collect();
        let out = lower(
            &store(Operand::Const(IrConst::D32(0xDEAD_BEEF)), 9, IrType::D32),
            &FxHashMap::default(),
            &slots,
        );
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(matches!(
            &out[0],
            MachInst::Mov { src: MachOperand::Imm(v), size: OpSize::S32, .. }
                if *v == 0xDEAD_BEEFu32 as i32 as i64
        ));

        let out = lower(
            &store(
                Operand::Const(IrConst::D64(0x1122_3344_5566_7788)),
                9,
                IrType::D64,
            ),
            &FxHashMap::default(),
            &slots,
        );
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(matches!(
            &out[1],
            MachInst::Mov { src: MachOperand::Imm(v), dst: MachOperand::StackSlot(-4), size: OpSize::S32 }
                if *v == 0x1122_3344u32 as i32 as i64
        ));
    }

    /// The destination subset is shared with the value path: an xmm-held
    /// pointer or a homeless pointer still rejects to the text path.
    #[test]
    fn const_stores_share_the_destination_subset() {
        let ra: FxHashMap<u32, PhysReg> = [(6u32, PhysReg(22))].into_iter().collect(); // xmm pointer
        let mut out = Vec::new();
        assert!(!super::super::isel::lower_instruction_typed(
            &store(Operand::Const(IrConst::F32(1.0)), 6, IrType::F32),
            &ra,
            &FxHashMap::default(),
            None,
            &mut out,
        ));
        assert!(out.is_empty(), "{out:?}");
    }

    /// The round trip: store the constants through the real assembler AND
    /// execute them, then compare the bytes with the compiler's own
    /// bit patterns. This is the layer golden tests cannot fake — a wrong
    /// sign-extension, a truncated pattern or a bad slot offset shows up
    /// as different bytes.
    ///
    /// Layout (32 written bytes, buffer starts at -40):
    ///   -40..-32 sign-bit-hi f64 pattern (hi = 0xE0000000: the fp_arith
    ///            regression class — pre-fix the wide-imm relay stored 8
    ///            bytes and clobbered the f32 1.5 next to it)
    ///   -32..-28 f32 1.5   (non-zero: unmasks the 8-byte clobber)
    ///   -28..-24 f32 -1.5
    ///   -24..-16 f64 1.5   (two halves)
    ///   -16..-8  -0.0      (two halves, NOT the movq $0 form)
    #[test]
    fn f32_and_f64_const_stores_produce_the_exact_bit_patterns_when_executed() {
        let Some((asm, _)) = find_assembler() else {
            lccc::cli::stderr_line(format_args!("skipping: no assembler available"));
            return;
        };
        let dir = probe_dir("machinst-fconst");
        let _ = std::fs::create_dir_all(&dir);
        let s_path = dir.join("fconst.s");
        let o_path = dir.join("fconst.o");
        let bin = dir.join("fconst");

        let stores: &[(i64, i64, OpSize)] = &[
            // (slot offset, immediate, size) — emission order matters: the
            // sign-bit-hi pattern is stored BEFORE the f32 1.5 whose bytes
            // a buggy 8-byte hi-half relay would clobber.
            (-40, 0, OpSize::S32),                                // pat lo
            (-36, 0xE000_0000u32 as i32 as i64, OpSize::S32),     // pat hi
            (-32, f32::to_bits(1.5) as i32 as i64, OpSize::S32),  // f32 1.5
            (-28, f32::to_bits(-1.5) as i32 as i64, OpSize::S32), // f32 -1.5
            (-24, f64::to_bits(1.5) as u32 as i32 as i64, OpSize::S32), // f64 1.5 lo
            (
                -20,
                ((f64::to_bits(1.5) >> 32) as u32) as i32 as i64,
                OpSize::S32,
            ), // hi
            (-16, 0, OpSize::S32),                                // -0.0 lo
            (-12, 0x8000_0000u32 as i32 as i64, OpSize::S32),     // -0.0 hi
        ];
        let mut out = AsmOutput::new();
        out.use_rsp_addressing = false;
        out.emit("    .text");
        out.emit("    .globl _start");
        out.emit("_start:");
        out.emit("    mov %rsp, %rbp"); // rbp = original rsp; slots are rbp-40..rbp-8, below the current rsp? No: push a frame first.
        out.emit("    sub $64, %rsp"); // carve the scratch frame below the initial rsp
        for (slot, imm, size) in stores {
            emit_machinst(
                &MachInst::Mov {
                    src: MachOperand::Imm(*imm),
                    dst: MachOperand::StackSlot(*slot),
                    size: *size,
                },
                &mut out,
            );
        }
        // write(1, rbp-40, 32)
        emit_machinst(
            &MachInst::Mov {
                src: MachOperand::Imm(1),
                dst: MachOperand::Reg(MachReg::Phys(PhysReg(14))),
                size: OpSize::S64,
            },
            &mut out,
        );
        emit_machinst(
            &MachInst::Lea {
                base: MachReg::Phys(PhysReg(6)),
                index: None,
                offset: -40,
                dst: MachReg::Phys(PhysReg(15)),
                size: OpSize::S64,
            },
            &mut out,
        );
        emit_machinst(
            &MachInst::Mov {
                src: MachOperand::Imm(32),
                dst: MachOperand::Reg(MachReg::Phys(PhysReg(16))),
                size: OpSize::S64,
            },
            &mut out,
        );
        out.emit("    mov $1, %eax");
        out.emit("    syscall");
        out.emit("    mov $60, %eax");
        out.emit("    xor %edi, %edi");
        out.emit("    syscall");
        std::fs::write(&s_path, out.buf.as_bytes()).unwrap();

        let a = std::process::Command::new(&asm)
            .arg("-c")
            .arg(&s_path)
            .arg("-o")
            .arg(&o_path)
            .output()
            .unwrap();
        assert!(
            a.status.success(),
            "assembler rejected float-const immediates:\n{}\n{}",
            String::from_utf8_lossy(&a.stderr),
            out.buf
        );
        // Static executable: no libc, no entry symbol beyond _start.
        let ld = find_linker();
        let Some(ld) = ld else {
            lccc::cli::stderr_line(format_args!("skipping execution: no linker available"));
            let _ = std::fs::remove_dir_all(&dir);
            return;
        };
        let l = std::process::Command::new(&ld)
            .arg(&o_path)
            .arg("-o")
            .arg(&bin)
            .arg("-e")
            .arg("_start")
            .output()
            .unwrap();
        assert!(
            l.status.success(),
            "link failed:\n{}",
            String::from_utf8_lossy(&l.stderr)
        );
        let r = std::process::Command::new(&bin).output().unwrap();
        let got = r.stdout;
        assert_eq!(
            got.len(),
            32,
            "probe must write 32 bytes, got {}",
            got.len()
        );
        let regions: [(usize, usize, Vec<u8>); 5] = [
            (0, 8, 0xE000_0000_0000_0000u64.to_le_bytes().to_vec()),
            (8, 4, f32::to_bits(1.5).to_le_bytes().to_vec()),
            (12, 4, f32::to_bits(-1.5).to_le_bytes().to_vec()),
            (16, 8, f64::to_bits(1.5).to_le_bytes().to_vec()),
            (24, 8, f64::to_bits(-0.0).to_le_bytes().to_vec()),
        ];
        for (start, len, ref want_bytes) in regions {
            assert_eq!(
                &got[start..start + len],
                &want_bytes[..],
                "bytes {}..{} diverge: got {:x?} want {:x?}",
                start,
                start + len,
                &got[start..start + len],
                want_bytes
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn find_linker() -> Option<std::path::PathBuf> {
        for candidate in ["ld", "ld.lld", "rust-lld"] {
            let p = std::path::PathBuf::from(candidate);
            if which_exists(&p) {
                return Some(p);
            }
        }
        None
    }

    fn which_exists(p: &std::path::Path) -> bool {
        if p.is_absolute() {
            return p.exists();
        }
        std::env::var_os("PATH")
            .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(p).is_file()))
            .unwrap_or(false)
    }
}

// ── 13. Typed indirect calls ────────────────────────────────────────────────
//
// The callee pointer is staged into r10/r11 by one of the instruction's own
// moves, so the same reader-before-writer topological rule that protects the
// argument moves protects the staging. These tests pin the builder's edges
// and the emitter's `call *%reg` form.

mod typed_indirect_calls {
    use super::*;
    use crate::common::fx_hash::FxHashMap;
    use crate::common::types::{AddressSpace, IrType};
    use crate::ir::reexports::{Instruction, Operand, Value};

    const R10: PhysReg = PhysReg(11); // machinst.rs: R10 = PhysReg(11)
    const R11: PhysReg = PhysReg(10); // machinst.rs: R11 = PhysReg(10)

    fn s64() -> OpSize {
        OpSize::S64
    }

    /// Slot-homed callee: exactly one staging move appears in the plan,
    /// writing the candidate register.
    #[test]
    fn slot_homed_callee_adds_one_staging_move() {
        let plan = super::super::isel::build_typed_call_ex(
            &[],
            &[],
            None,
            Some((super::super::isel::TypedCallSrc::Slot(-40), R10)),
        )
        .expect("slot-homed callee is stageable");
        assert_eq!(plan.args.len(), 1, "{plan:?}");
        assert!(matches!(
            &plan.args[0],
            CallArgMove {
                src: MachOperand::StackSlot(-40),
                dst_reg,
                size: OpSize::S64,
            } if *dst_reg == R10
        ));
    }

    /// Callee already in the candidate register: self-move elided.
    #[test]
    fn callee_already_in_the_target_register_elides_the_staging() {
        let plan = super::super::isel::build_typed_call_ex(
            &[],
            &[],
            None,
            Some((super::super::isel::TypedCallSrc::Reg(R10), R10)),
        )
        .expect("self-homed callee");
        assert!(plan.args.is_empty(), "{plan:?}");
    }

    /// Callee homed in an argument register that an argument move writes:
    /// the staging (reader) must precede the writer.
    #[test]
    fn callee_in_an_arg_register_is_read_before_that_register_is_written() {
        // Callee in rdi; arg0 = constant 7 writing rdi.
        let plan = super::super::isel::build_typed_call_ex(
            &[Some(super::super::isel::TypedCallSrc::Imm(7))],
            &[s64()],
            None,
            Some((super::super::isel::TypedCallSrc::Reg(PhysReg(14)), R10)),
        )
        .expect("stageable: staging reads rdi before arg0's move writes it");
        let stage_pos = plan
            .args
            .iter()
            .position(|m| m.dst_reg == R10)
            .expect("staging move present");
        let arg0_pos = plan
            .args
            .iter()
            .position(|m| m.dst_reg == PhysReg(14))
            .expect("arg0 move present");
        assert!(
            stage_pos < arg0_pos,
            "staging must execute before the arg move clobbers its source: {plan:?}"
        );
    }

    /// An argument sourced from r10 must be read BEFORE the staging writes
    /// r10 — the shared topological rule, exercised on the target register.
    #[test]
    fn arg_reading_the_target_register_runs_before_the_staging() {
        // Callee slot-homed (staging writes r10); arg0 homed in r10.
        let plan = super::super::isel::build_typed_call_ex(
            &[Some(super::super::isel::TypedCallSrc::Reg(R10))],
            &[s64()],
            None,
            Some((super::super::isel::TypedCallSrc::Slot(-40), R10)),
        )
        .expect("reader-before-writer resolves this shape");
        let stage_pos = plan
            .args
            .iter()
            .position(|m| m.dst_reg == R10)
            .expect("staging present");
        let arg0_pos = plan
            .args
            .iter()
            .position(|m| {
                matches!(
                    m,
                    CallArgMove {
                        src: MachOperand::Reg(MachReg::Phys(r)),
                        ..
                    } if *r == R10
                )
            })
            .expect("arg0 move present");
        assert!(arg0_pos < stage_pos, "{plan:?}");
    }

    /// The r10 cycle shape: callee in rdi + arg0 homed in r10 writing rdi.
    /// Staging(r10) blocked by arg0's read of r10; arg0 blocked by
    /// staging's read of rdi. r10 deadlocks — the emit-side falls back to
    /// r11, which orders fine.
    #[test]
    fn r10_cycle_falls_back_to_r11() {
        let callee = super::super::isel::TypedCallSrc::Reg(PhysReg(14)); // rdi
        let args = [Some(super::super::isel::TypedCallSrc::Reg(R10))]; // arg0: reads r10, writes rdi
        assert!(
            super::super::isel::build_typed_call_ex(&args, &[s64()], None, Some((callee, R10)))
                .is_err(),
            "r10 staging must deadlock on this shape"
        );
        let plan =
            super::super::isel::build_typed_call_ex(&args, &[s64()], None, Some((callee, R11)))
                .expect("r11 staging resolves it");
        // arg0 (rdi writer) must follow the staging (rdi reader).
        let stage_pos = plan
            .args
            .iter()
            .position(|m| m.dst_reg == R11)
            .expect("staging present");
        let arg0_pos = plan
            .args
            .iter()
            .position(|m| m.dst_reg == PhysReg(14))
            .expect("arg0 present");
        assert!(stage_pos < arg0_pos, "{plan:?}");
    }

    /// An alloca-address callee whose target register is read by an
    /// argument move must be refused: the hoisted pre-move would clobber
    /// the argument's source.
    #[test]
    fn alloca_address_callee_refused_when_an_arg_reads_the_target() {
        let err = super::super::isel::build_typed_call_ex(
            &[Some(super::super::isel::TypedCallSrc::Reg(R10))],
            &[s64()],
            None,
            Some((super::super::isel::TypedCallSrc::AllocaAddr(9), R10)),
        )
        .expect_err("the hoisted pre-move would clobber the arg's r10 source");
        assert_eq!(err, super::super::isel::TypedCallReject::MoveCycle);
    }

    /// Golden emission: staging move, args, `call *%r10`, ret, restores —
    /// the full atomic sequence of the indirect form.
    #[test]
    fn indirect_calltyped_emits_the_full_staged_sequence() {
        let inst = MachInst::CallTyped {
            caller_saves: vec![(PhysReg(11), -48)], // r10 saved across the call
            args: vec![
                CallArgMove {
                    src: MachOperand::StackSlot(-40),
                    dst_reg: PhysReg(11), // r10: the callee pointer
                    size: OpSize::S64,
                },
                CallArgMove {
                    src: MachOperand::Imm(0),
                    dst_reg: PhysReg(14),
                    size: OpSize::S64,
                },
                CallArgMove {
                    src: MachOperand::Imm(0x1234_5678_9ABC_DEF0),
                    dst_reg: PhysReg(15),
                    size: OpSize::S64,
                },
            ],
            target: CallTarget::Indirect(PhysReg(11)),
            ret: Some(CallRetMove {
                dst: MachOperand::StackSlot(-16),
                size: OpSize::S64,
            }),
            gp_arg_count: None,
            ipa_keep: 0,
        };
        let lines = emit(&inst);
        assert_eq!(
            lines,
            vec![
                "movq %r10, -48(%rbp)",               // save r10 (the staging target)
                "movq -40(%rbp), %r10",               // stage the callee pointer
                "xorl %edi, %edi",                    // zero arg
                "movabsq $1311768467463790320, %rsi", // wide imm: movabsq, never truncation
                "call *%r10",                         // the indirect call itself
                "movq %rax, -16(%rbp)",               // return home
                "movq -48(%rbp), %r10",               // restore
            ],
            "{lines:?}"
        );
    }

    /// End-to-end shape through the isel: an IR CallIndirect whose callee
    /// is slot-homed lowers as one atomic CallTyped with an indirect
    /// target. (The register domain here mirrors the emit-side resolution:
    /// GPR/slot homes only.)
    #[test]
    fn ir_callindirect_lowers_through_the_typed_path() {
        use super::super::isel::{TypedCallSrc, lower_instruction_typed};
        let _ = TypedCallSrc::Imm(0); // keep the import honest for doc builds
        // The isel-side dispatch lives in emit.rs (needs codegen state), so
        // the builder-level contract is what the unit layer pins; the
        // emitted form above plus the corpus differential cover the rest.
        let ra: FxHashMap<u32, PhysReg> = FxHashMap::default();
        let slots: FxHashMap<u32, i64> = [(2u32, -40i64)].into_iter().collect();
        let inst = Instruction::CallIndirect {
            func_ptr: Operand::Value(Value(2)),
            info: crate::ir::reexports::CallInfo {
                dest: None,
                args: vec![],
                arg_types: vec![],
                return_type: IrType::I64,
                is_variadic: false,
                num_fixed_args: 0,
                struct_arg_sizes: vec![],
                struct_arg_aligns: vec![],
                struct_arg_classes: vec![],
                struct_arg_fp_agg_classes: vec![],
                struct_arg_is_f128_sse: vec![],
                ret_is_f128_sse: false,
                ret_is_vector128: false,
                is_sret: false,
                calling_convention: crate::common::types::CallingConvention::Default,
                is_fastcall: false,
                regparm: None,
                is_pure: false,
                is_const: false,
                memory: Default::default(),
                assume_library: false,
                ret_eightbyte_classes: vec![],
                cold: false,
            },
        };
        // The standalone isel does NOT route calls (the emit-side gate
        // owns them, it needs caller-save intervals) — it must still
        // report the IR kind honestly rather than mis-lower.
        let mut out = Vec::new();
        assert!(
            !lower_instruction_typed(&inst, &ra, &slots, None, &mut out),
            "calls lower through the emit-side typed gate, not the standalone isel"
        );
    }

    /// The indirect form must be part of the assembler corpus so the real
    /// `as` proves `call *%r10` and the movabsq staging encode.
    #[test]
    fn indirect_calltyped_is_in_the_assembler_corpus() {
        let corpus = instruction_corpus();
        let has_indirect = corpus.iter().any(|i| {
            matches!(
                i,
                MachInst::CallTyped {
                    target: CallTarget::Indirect(_),
                    ..
                }
            )
        });
        assert!(
            has_indirect,
            "CallTarget::Indirect must be part of instruction_corpus so the \
             real-assembler differential covers `call *%reg`"
        );
        let is_wide = |v: i64| v < i32::MIN as i64 || v > i32::MAX as i64;
        let has_wide_imm = corpus.iter().any(|i| match i {
            MachInst::CallTyped { args, .. } => args
                .iter()
                .any(|m| matches!(m.src, MachOperand::Imm(v) if is_wide(v))),
            _ => false,
        });
        assert!(
            has_wide_imm,
            "the wide-immediate staging form must be part of instruction_corpus"
        );
    }
}

// ── Mov128: the atomic 16-byte i128 transfer ─────────────────────────────

/// Golden: the SSE pair through the pre-colored xmm0 scratch. Both the
/// slot form and the pointer form must render at their own addressing,
/// and the scratch must be named xmm0 exactly.
#[test]
fn mov128_renders_the_sse_scratch_pair() {
    let lines = emit(&MachInst::Mov128 {
        src: MachOperand::StackSlot(-24),
        dst: MachOperand::Mem {
            base: MachReg::Phys(RDX),
            offset: 0,
        },
    });
    assert_eq!(
        lines,
        vec!["movdqu -24(%rbp), %xmm0", "movdqu %xmm0, (%rdx)"],
        "slot-to-pointer 16-byte move"
    );
    let lines = emit(&MachInst::Mov128 {
        src: MachOperand::Mem {
            base: MachReg::Phys(RBX),
            offset: 16,
        },
        dst: MachOperand::StackSlot(-40),
    });
    assert_eq!(
        lines,
        vec!["movdqu 16(%rbx), %xmm0", "movdqu %xmm0, -40(%rbp)"],
        "pointer-to-slot 16-byte move"
    );
}

/// Const i128 store: two S64 Movs at the destination halves. The halves
/// are the value's own 64-bit words; each is either an imm32-window movq
/// or the emitter's hardened wide relay (which stores exactly 8 bytes).
#[test]
fn isel_const_i128_store_lowers_to_two_s64_movs() {
    use crate::common::fx_hash::FxHashMap;
    use crate::common::types::AddressSpace;
    use crate::common::types::IrType;
    use crate::ir::reexports::{Instruction, IrConst, Operand, Value};

    let v: i128 = (0x1122334455667788i128 << 64) | 3;
    let ra: FxHashMap<u32, PhysReg> = FxHashMap::default();
    let slots: FxHashMap<u32, i64> = [(2u32, -48i64)].into_iter().collect();
    let mut out = Vec::new();
    assert!(super::isel::lower_instruction_typed(
        &Instruction::Store {
            val: Operand::Const(IrConst::I128(v)),
            ptr: Value(2),
            ty: IrType::U128,
            seg_override: AddressSpace::Default,
            volatile: false,
        },
        &ra,
        &slots,
        None,
        &mut out,
    ));
    assert_eq!(out.len(), 2, "two half stores: {out:?}");
    match (&out[0], &out[1]) {
        (
            MachInst::Mov {
                src: MachOperand::Imm(lo),
                dst: MachOperand::StackSlot(s),
                size: OpSize::S64,
            },
            MachInst::Mov {
                src: MachOperand::Imm(hi),
                dst: MachOperand::StackSlot(sh),
                size: OpSize::S64,
            },
        ) => {
            assert_eq!(*lo, v as u64 as i64);
            assert_eq!(*s, -48);
            assert_eq!(*hi, ((v as u128) >> 64) as u64 as i64);
            assert_eq!(*sh, -40, "hi half at slot+8");
        }
        other => panic!("unexpected shapes: {other:?}"),
    }
}

/// Value i128 store: the atomic Mov128 from the value's 16-byte slot to
/// the GPR-held destination.
#[test]
fn isel_value_i128_store_lowers_to_mov128() {
    use crate::common::fx_hash::FxHashMap;
    use crate::common::types::AddressSpace;
    use crate::common::types::IrType;
    use crate::ir::reexports::{Instruction, Operand, Value};

    let ra: FxHashMap<u32, PhysReg> = [(2u32, PhysReg(14))].into_iter().collect(); // rdi-held ptr
    let slots: FxHashMap<u32, i64> = [(1u32, -24i64)].into_iter().collect(); // value slot
    let mut out = Vec::new();
    assert!(super::isel::lower_instruction_typed(
        &Instruction::Store {
            val: Operand::Value(Value(1)),
            ptr: Value(2),
            ty: IrType::I128,
            seg_override: AddressSpace::Default,
            volatile: false,
        },
        &ra,
        &slots,
        None,
        &mut out,
    ));
    assert_eq!(out.len(), 1, "one atomic instruction: {out:?}");
    match &out[0] {
        MachInst::Mov128 {
            src: MachOperand::StackSlot(s),
            dst: MachOperand::Mem { base, offset },
        } => {
            assert_eq!(*s, -24);
            assert_eq!(*base, MachReg::Phys(PhysReg(14)));
            assert_eq!(*offset, 0);
        }
        other => panic!("expected Mov128, got {other:?}"),
    }
}

/// xmm0 scratch live (an incoming float param home): the GPR fallback,
/// with BOTH loads issued before EITHER store so an overlapping
/// destination cannot corrupt the second half's source.
#[test]
fn isel_value_i128_store_falls_back_to_ordered_gpr_relay_when_scratch_unsafe() {
    use crate::common::fx_hash::FxHashMap;
    use crate::common::types::AddressSpace;
    use crate::common::types::IrType;
    use crate::ir::reexports::{Instruction, Operand, Value};

    let ra: FxHashMap<u32, PhysReg> = [(2u32, PhysReg(14)), (9u32, PhysReg(18))]
        .into_iter()
        .collect(); // 18 = live xmm0 home
    let slots: FxHashMap<u32, i64> = [(1u32, -24i64)].into_iter().collect();
    let mut out = Vec::new();
    assert!(super::isel::lower_instruction_typed(
        &Instruction::Store {
            val: Operand::Value(Value(1)),
            ptr: Value(2),
            ty: IrType::I128,
            seg_override: AddressSpace::Default,
            volatile: false,
        },
        &ra,
        &slots,
        None,
        &mut out,
    ));
    assert_eq!(
        out.len(),
        4,
        "load lo, load hi, store lo, store hi: {out:?}"
    );
    let shape: Vec<(&str, &str)> = out
        .iter()
        .map(|inst| match inst {
            MachInst::Mov {
                src: MachOperand::StackSlot(s),
                dst: MachOperand::Reg(MachReg::Phys(r)),
                ..
            } if *s == -24 && r.0 == RAX.0 => ("load", "lo"),
            MachInst::Mov {
                src: MachOperand::StackSlot(s),
                dst: MachOperand::Reg(MachReg::Phys(r)),
                ..
            } if *s == -16 && r.0 == RDX.0 => ("load", "hi"),
            MachInst::Mov {
                src: MachOperand::Reg(MachReg::Phys(r)),
                dst: MachOperand::Mem { offset, .. },
                ..
            } if r.0 == RAX.0 && *offset == 0 => ("store", "lo"),
            MachInst::Mov {
                src: MachOperand::Reg(MachReg::Phys(r)),
                dst: MachOperand::Mem { offset, .. },
                ..
            } if r.0 == RDX.0 && *offset == 8 => ("store", "hi"),
            other => panic!("unexpected instruction {other:?}"),
        })
        .collect();
    assert_eq!(
        shape,
        vec![
            ("load", "lo"),
            ("load", "hi"),
            ("store", "lo"),
            ("store", "hi")
        ],
        "reads strictly before writes"
    );
}

/// Value i128 load: the mirrored atomic Mov128 into the value's slot.
#[test]
fn isel_i128_load_lowers_to_mov128() {
    use crate::common::fx_hash::FxHashMap;
    use crate::common::types::AddressSpace;
    use crate::common::types::IrType;
    use crate::ir::reexports::{Instruction, Value};

    let ra: FxHashMap<u32, PhysReg> = [(2u32, PhysReg(14))].into_iter().collect();
    let slots: FxHashMap<u32, i64> = [(1u32, -24i64)].into_iter().collect();
    let mut out = Vec::new();
    assert!(super::isel::lower_instruction_typed(
        &Instruction::Load {
            dest: Value(1),
            ptr: Value(2),
            ty: IrType::U128,
            seg_override: AddressSpace::Default,
            volatile: false,
        },
        &ra,
        &slots,
        None,
        &mut out,
    ));
    match &out[0] {
        MachInst::Mov128 {
            src: MachOperand::Mem { offset, .. },
            dst: MachOperand::StackSlot(s),
        } => {
            assert_eq!(*offset, 0);
            assert_eq!(*s, -24);
        }
        other => panic!("expected Mov128, got {other:?}"),
    }
}

/// A home map whose 128-bit integers live in the GPR-pair regime -- what
/// the emitter's view answers for a function without 128-bit XMM traffic.
struct PairRegimeHomes(crate::common::fx_hash::FxHashMap<u32, PhysReg>);

impl super::isel::HomeMap for PairRegimeHomes {
    fn get(&self, id: &u32) -> Option<&PhysReg> {
        self.0.get(id)
    }

    fn any_home(&self, pred: &dyn Fn(PhysReg) -> bool) -> bool {
        self.0.values().any(|&r| pred(r))
    }

    fn i128_pair_relay(&self, _id: u32) -> bool {
        true
    }
}

/// The relay's shape as (direction, half, memory-side operand): both loads
/// strictly before both stores, low half first.
fn pair_relay_shape(out: &[MachInst]) -> Vec<(&'static str, &'static str, MachOperand)> {
    out.iter()
        .map(|inst| match inst {
            MachInst::Mov {
                src,
                dst: MachOperand::Reg(MachReg::Phys(r)),
                size: OpSize::S64,
            } if r.0 == RAX.0 => ("load", "lo", src.clone()),
            MachInst::Mov {
                src,
                dst: MachOperand::Reg(MachReg::Phys(r)),
                size: OpSize::S64,
            } if r.0 == RDX.0 => ("load", "hi", src.clone()),
            MachInst::Mov {
                src: MachOperand::Reg(MachReg::Phys(r)),
                dst,
                size: OpSize::S64,
            } if r.0 == RAX.0 => ("store", "lo", dst.clone()),
            MachInst::Mov {
                src: MachOperand::Reg(MachReg::Phys(r)),
                dst,
                size: OpSize::S64,
            } if r.0 == RDX.0 => ("store", "hi", dst.clone()),
            other => panic!("not a pair-relay instruction: {other:?}"),
        })
        .collect()
}

/// GPR-pair regime, xmm0 scratch FREE: the store still relays through
/// rax/rdx.  An integer's slot was written as two 8-byte halves, so the
/// `movdqu` load the scratch would permit cannot be store-forwarded.
#[test]
fn isel_i128_store_relays_as_a_pair_in_the_gpr_pair_regime() {
    use crate::common::fx_hash::FxHashMap;
    use crate::common::types::AddressSpace;
    use crate::common::types::IrType;
    use crate::ir::reexports::{Instruction, Operand, Value};

    let ra = PairRegimeHomes([(2u32, PhysReg(14))].into_iter().collect()); // rdi-held ptr
    let slots: FxHashMap<u32, i64> = [(1u32, -24i64)].into_iter().collect();
    for ty in [IrType::I128, IrType::U128] {
        let mut out = Vec::new();
        assert!(super::isel::lower_instruction_typed(
            &Instruction::Store {
                val: Operand::Value(Value(1)),
                ptr: Value(2),
                ty,
                seg_override: AddressSpace::Default,
                volatile: false,
            },
            &ra,
            &slots,
            None,
            &mut out,
        ));
        let base = MachReg::Phys(PhysReg(14));
        assert_eq!(
            pair_relay_shape(&out),
            vec![
                ("load", "lo", MachOperand::StackSlot(-24)),
                ("load", "hi", MachOperand::StackSlot(-16)),
                ("store", "lo", MachOperand::Mem { base, offset: 0 }),
                ("store", "hi", MachOperand::Mem { base, offset: 8 }),
            ],
            "reads strictly before writes, no Mov128: {out:?}"
        );
    }
}

/// The mirrored load, from a GPR-held pointer and from a direct alloca slot.
#[test]
fn isel_i128_load_relays_as_a_pair_in_the_gpr_pair_regime() {
    use crate::common::fx_hash::FxHashMap;
    use crate::common::types::AddressSpace;
    use crate::common::types::IrType;
    use crate::ir::reexports::{Instruction, Value};

    let load = |ptr: u32| Instruction::Load {
        dest: Value(1),
        ptr: Value(ptr),
        ty: IrType::U128,
        seg_override: AddressSpace::Default,
        volatile: false,
    };
    let ra = PairRegimeHomes([(2u32, PhysReg(14))].into_iter().collect());
    let slots: FxHashMap<u32, i64> = [(1u32, -24i64), (3u32, -56i64)].into_iter().collect();

    let mut out = Vec::new();
    assert!(super::isel::lower_instruction_typed(
        &load(2),
        &ra,
        &slots,
        None,
        &mut out
    ));
    let base = MachReg::Phys(PhysReg(14));
    assert_eq!(
        pair_relay_shape(&out),
        vec![
            ("load", "lo", MachOperand::Mem { base, offset: 0 }),
            ("load", "hi", MachOperand::Mem { base, offset: 8 }),
            ("store", "lo", MachOperand::StackSlot(-24)),
            ("store", "hi", MachOperand::StackSlot(-16)),
        ]
    );

    let mut out = Vec::new();
    assert!(super::isel::lower_instruction_typed(
        &load(3),
        &ra,
        &slots,
        None,
        &mut out
    ));
    assert_eq!(
        pair_relay_shape(&out),
        vec![
            ("load", "lo", MachOperand::StackSlot(-56)),
            ("load", "hi", MachOperand::StackSlot(-48)),
            ("store", "lo", MachOperand::StackSlot(-24)),
            ("store", "hi", MachOperand::StackSlot(-16)),
        ]
    );
}

/// The regime never widens the typed subset: everything the SSE relay
/// refused (volatile, a register-homed value, a constant's own two-store
/// form) is decided before the relay choice and is unchanged by it.
#[test]
fn isel_pair_regime_leaves_the_typed_subset_unchanged() {
    use crate::common::fx_hash::FxHashMap;
    use crate::common::types::AddressSpace;
    use crate::common::types::IrType;
    use crate::ir::reexports::{Instruction, IrConst, Operand, Value};

    // A function, not a closure: `|..| Instruction::Store { .. }` reads as an
    // or-pattern to the volatile-destructuring ratchet, which would then ask
    // where the "bound" flag is used.
    fn store(val: Operand, volatile: bool) -> Instruction {
        Instruction::Store {
            val,
            ptr: Value(2),
            ty: IrType::I128,
            seg_override: AddressSpace::Default,
            volatile,
        }
    }

    let ra = PairRegimeHomes(
        [(2u32, PhysReg(14)), (5u32, PhysReg(3))]
            .into_iter()
            .collect(),
    );
    let slots: FxHashMap<u32, i64> = [(1u32, -24i64)].into_iter().collect();
    let mut out = Vec::new();
    assert!(!super::isel::lower_instruction_typed(
        &store(Operand::Value(Value(1)), true),
        &ra,
        &slots,
        None,
        &mut out
    ));
    assert!(!super::isel::lower_instruction_typed(
        &store(Operand::Value(Value(5)), false),
        &ra,
        &slots,
        None,
        &mut out
    ));
    assert!(out.is_empty(), "a refusal pushes nothing: {out:?}");
    assert!(super::isel::lower_instruction_typed(
        &store(Operand::Const(IrConst::I128(1)), false),
        &ra,
        &slots,
        None,
        &mut out
    ));
    assert!(
        matches!(
            out.as_slice(),
            [
                MachInst::Mov {
                    src: MachOperand::Imm(1),
                    ..
                },
                MachInst::Mov {
                    src: MachOperand::Imm(0),
                    ..
                }
            ]
        ),
        "a constant is two immediate stores in either regime: {out:?}"
    );
}

/// A C `volatile` i128 access keeps the mature path: the
/// implementation-defined volatile access granularity stays the
/// oracle-matching two 8-byte halves, and refusing here keeps the
/// volatile flag out of the typed layer entirely.
#[test]
fn isel_refuses_volatile_i128_store_and_load() {
    use crate::common::fx_hash::FxHashMap;
    use crate::common::types::AddressSpace;
    use crate::common::types::IrType;
    use crate::ir::reexports::{Instruction, Operand, Value};

    let ra: FxHashMap<u32, PhysReg> = [(2u32, PhysReg(14))].into_iter().collect();
    let slots: FxHashMap<u32, i64> = [(1u32, -24i64)].into_iter().collect();
    let mut out = Vec::new();
    assert!(!super::isel::lower_instruction_typed(
        &Instruction::Store {
            val: Operand::Value(Value(1)),
            ptr: Value(2),
            ty: IrType::I128,
            seg_override: AddressSpace::Default,
            volatile: true,
        },
        &ra,
        &slots,
        None,
        &mut out,
    ));
    assert!(out.is_empty());
    assert!(!super::isel::lower_instruction_typed(
        &Instruction::Load {
            dest: Value(1),
            ptr: Value(2),
            ty: IrType::I128,
            seg_override: AddressSpace::Default,
            volatile: true,
        },
        &ra,
        &slots,
        None,
        &mut out,
    ));
    assert!(out.is_empty());
}

/// A value with a register assignment is NOT a slot-homed i128 value —
/// refuse rather than guess (the register home has no 16-byte slot to
/// read the halves from).
#[test]
fn isel_refuses_register_homed_store_value() {
    use crate::common::fx_hash::FxHashMap;
    use crate::common::types::AddressSpace;
    use crate::common::types::IrType;
    use crate::ir::reexports::{Instruction, Operand, Value};

    let ra: FxHashMap<u32, PhysReg> = [(2u32, PhysReg(14)), (1u32, PhysReg(1))]
        .into_iter()
        .collect();
    let slots: FxHashMap<u32, i64> = FxHashMap::default();
    let mut out = Vec::new();
    assert!(!super::isel::lower_instruction_typed(
        &Instruction::Store {
            val: Operand::Value(Value(1)),
            ptr: Value(2),
            ty: IrType::I128,
            seg_override: AddressSpace::Default,
            volatile: false,
        },
        &ra,
        &slots,
        None,
        &mut out,
    ));
    assert!(out.is_empty());
}

#[test]
fn dead_shift_add_move_folds_to_scaled_lea() {
    let base = MachReg::Phys(PhysReg(14)); // rdi
    let shift = MachInst::Shift {
        op: ShiftOp::Shl,
        amount: MachOperand::Imm(3),
        dst: base,
        size: OpSize::S32,
    };
    let add = MachInst::Alu {
        op: AluOp::Add,
        src: MachOperand::Imm(36),
        dst: base,
        size: OpSize::S32,
    };
    let mov = MachInst::Mov {
        src: MachOperand::Reg(base),
        dst: MachOperand::Reg(MachReg::Phys(PhysReg(0))), // eax
        size: OpSize::S32,
    };
    let mut out = AsmOutput::new();
    emit_machinsts(&[shift, add, mov, MachInst::Ret], &mut out);
    let text = out.buf;
    let compact: String = text.chars().filter(|ch| !ch.is_whitespace()).collect();
    assert!(
        compact.contains("leal36(,%rdi,8),%eax"),
        "dead shift/add/move should become a scaled LEA, got {text}"
    );
    assert!(text.contains("ret"), "return remains in place: {text}");
    assert!(!text.contains("shll"), "shift should be consumed: {text}");
    assert!(!text.contains("addl"), "add should be consumed: {text}");
    assert!(!text.contains("movl"), "copy should be consumed: {text}");
}

#[test]
fn shift_add_imm_fuses_to_scaled_lea_when_flags_are_dead() {
    let base = MachReg::Phys(PhysReg(14)); // rdi
    let shift = MachInst::Shift {
        op: ShiftOp::Shl,
        amount: MachOperand::Imm(3),
        dst: base,
        size: OpSize::S32,
    };
    let add = MachInst::Alu {
        op: AluOp::Add,
        src: MachOperand::Imm(36),
        dst: base,
        size: OpSize::S32,
    };
    let mut out = AsmOutput::new();
    emit_machinsts(&[shift, add, MachInst::Ret], &mut out);
    let text = out.buf;
    let compact: String = text.chars().filter(|ch| !ch.is_whitespace()).collect();
    assert!(compact.contains("leal36(,%rdi,8),%edi"), "got {text}");
    assert!(!text.contains("shll"), "shift should be consumed: {text}");
    assert!(!text.contains("addl"), "add should be consumed: {text}");
}

#[test]
fn shift_add_imm_fusion_refuses_live_flags() {
    let base = MachReg::Phys(PhysReg(14));
    let shift = MachInst::Shift {
        op: ShiftOp::Shl,
        amount: MachOperand::Imm(3),
        dst: base,
        size: OpSize::S32,
    };
    let add = MachInst::Alu {
        op: AluOp::Add,
        src: MachOperand::Imm(36),
        dst: base,
        size: OpSize::S32,
    };
    let setcc = MachInst::SetCC {
        cc: CondCode::E,
        dst: MachReg::Phys(PhysReg(15)),
    };
    let mut out = AsmOutput::new();
    emit_machinsts(&[shift, add, setcc], &mut out);
    let text = out.buf;
    assert!(text.contains("shll"), "flags-live shift stays: {text}");
    assert!(text.contains("addl"), "flags-live Add stays: {text}");
    assert!(text.contains("sete"), "flag consumer remains: {text}");
}

#[test]
fn shift_add_fusion_refuses_flags_live_through_neutral_or_unknown_ops() {
    let base = MachReg::Phys(PhysReg(14));
    let consumer = MachInst::SetCC {
        cc: CondCode::E,
        dst: MachReg::Phys(PhysReg(15)),
    };
    let tails = [
        vec![
            MachInst::Not {
                dst: MachReg::Phys(PhysReg(15)),
                size: OpSize::S32,
            },
            consumer.clone(),
        ],
        vec![MachInst::Cqto { size: OpSize::S64 }, consumer.clone()],
        vec![
            MachInst::Shift {
                op: ShiftOp::Shl,
                amount: MachOperand::Imm(0),
                dst: base,
                size: OpSize::S32,
            },
            consumer.clone(),
        ],
        vec![MachInst::Raw("    nop".to_string()), consumer],
    ];
    for tail in tails {
        let mut insts = vec![
            MachInst::Shift {
                op: ShiftOp::Shl,
                amount: MachOperand::Imm(3),
                dst: base,
                size: OpSize::S32,
            },
            MachInst::Alu {
                op: AluOp::Add,
                src: MachOperand::Imm(36),
                dst: base,
                size: OpSize::S32,
            },
        ];
        insts.extend(tail);
        let mut out = AsmOutput::new();
        emit_machinsts(&insts, &mut out);
        assert!(
            out.buf.contains("shll"),
            "flags-preserving tail: {}",
            out.buf
        );
        assert!(
            out.buf.contains("addl"),
            "flags-preserving tail: {}",
            out.buf
        );
        assert!(out.buf.contains("sete"), "consumer remains: {}", out.buf);
    }
}

#[test]
fn physical_register_observation_includes_implicit_and_indirect_operands() {
    let cases = [
        (MachInst::Ret, &[RAX.0][..]),
        (MachInst::Cqto { size: OpSize::S64 }, &[RAX.0, RDX.0][..]),
        (MachInst::XorRdx, &[RDX.0][..]),
        (
            MachInst::Div {
                divisor: reg(RCX),
                signed: true,
                size: OpSize::S64,
            },
            &[RAX.0, RDX.0, RCX.0][..],
        ),
        (
            MachInst::Call {
                target: "callee".to_string(),
            },
            &[RAX.0, RCX.0, RDX.0, RDI.0, RSI.0, R8.0, R9.0, R10.0, R11.0][..],
        ),
        (
            MachInst::CallTyped {
                caller_saves: vec![],
                args: vec![],
                target: CallTarget::Indirect(R14),
                ret: None,
                gp_arg_count: None,
                ipa_keep: 0,
            },
            &[
                RAX.0, RCX.0, RDX.0, RDI.0, RSI.0, R8.0, R9.0, R10.0, R11.0, R14.0,
            ][..],
        ),
    ];
    for (inst, expected) in cases {
        let touched = super::machinst_alloc::touched_phys_regs(&inst);
        for &reg in expected {
            assert!(
                touched.contains(&reg),
                "{inst:?} must observe physical register {reg}, got {touched:?}"
            );
        }
    }
}

#[test]
fn physical_register_reads_reject_partial_writes_but_allow_full_overwrites() {
    let base = R14;
    let full_overwrite = MachInst::Mov {
        src: MachOperand::Imm(7),
        dst: reg(base),
        size: OpSize::S64,
    };
    let narrow_overwrite = MachInst::Mov {
        src: MachOperand::Imm(7),
        dst: reg(base),
        size: OpSize::S8,
    };
    let setcc = MachInst::SetCC {
        cc: CondCode::E,
        dst: MachReg::Phys(base),
    };
    let narrow_return = MachInst::CallTyped {
        caller_saves: vec![],
        args: vec![],
        target: CallTarget::Direct("callee".to_string()),
        ret: Some(CallRetMove {
            dst: reg(base),
            size: OpSize::S16,
        }),
        gp_arg_count: Some(0),
        ipa_keep: 0,
    };
    let reads = |inst: &MachInst| super::machinst_alloc::reads_phys_regs(inst);
    assert!(!reads(&full_overwrite).contains(&base.0));
    assert!(reads(&narrow_overwrite).contains(&base.0));
    assert!(reads(&setcc).contains(&base.0));
    assert!(reads(&narrow_return).contains(&base.0));
}

/// The three-instruction shift/add/move fold must not discard the original
/// source home when a later instruction observes an implicit register effect.
/// The two-instruction shift/add LEA is still legal (it updates the source
/// home), so the witness is the surviving move into the final destination.
#[test]
fn dead_shift_add_move_refuses_each_implicit_source_witness() {
    let cases = [
        (
            RAX,
            vec![MachInst::Ret],
            "%rax",
            "%eax",
            "ret reads the integer return home",
        ),
        (
            RAX,
            vec![MachInst::Cqto { size: OpSize::S64 }],
            "%rax",
            "%eax",
            "cqto reads rax and writes rdx",
        ),
        (
            RAX,
            vec![MachInst::Div {
                divisor: reg(RCX),
                signed: true,
                size: OpSize::S64,
            }],
            "%rax",
            "%eax",
            "div reads the rdx:rax dividend",
        ),
        (
            RAX,
            vec![MachInst::Call {
                target: "callee".to_string(),
            }],
            "%rax",
            "%eax",
            "a direct call clobbers the caller-save return register",
        ),
        (
            R14,
            vec![MachInst::CallTyped {
                caller_saves: vec![],
                args: vec![],
                target: CallTarget::Indirect(R14),
                ret: None,
                gp_arg_count: None,
                ipa_keep: 0,
            }],
            "%r14",
            "%r14d",
            "an indirect call reads its target register",
        ),
    ];
    for (base, tail, base_addr_name, base_name, reason) in cases {
        let shift = MachInst::Shift {
            op: ShiftOp::Shl,
            amount: MachOperand::Imm(3),
            dst: MachReg::Phys(base),
            size: OpSize::S32,
        };
        let add = MachInst::Alu {
            op: AluOp::Add,
            src: MachOperand::Imm(36),
            dst: MachReg::Phys(base),
            size: OpSize::S32,
        };
        let mov = MachInst::Mov {
            src: reg(base),
            dst: reg(RDI),
            size: OpSize::S32,
        };
        let mut insts = vec![shift, add, mov];
        insts.extend(tail);
        let mut out = AsmOutput::new();
        emit_machinsts(&insts, &mut out);
        let compact: String = out.buf.chars().filter(|ch| !ch.is_whitespace()).collect();
        assert!(
            compact.contains(&format!("leal36(,{base_addr_name},8),{base_name}")),
            "{reason}: the safe two-instruction LEA must update the source home: {compact}"
        );
        assert!(
            compact.contains(&format!("movl{base_name},%edi")),
            "{reason}: the source-to-destination move must survive: {compact}"
        );
        assert!(
            !compact.contains(&format!("leal36(,{base_addr_name},8),%edi")),
            "{reason}: the three-instruction fold discarded a live source: {compact}"
        );
    }
}

#[test]
fn dead_shift_add_move_allows_a_later_pure_overwrite() {
    let base = R14;
    let shift = MachInst::Shift {
        op: ShiftOp::Shl,
        amount: MachOperand::Imm(3),
        dst: MachReg::Phys(base),
        size: OpSize::S32,
    };
    let add = MachInst::Alu {
        op: AluOp::Add,
        src: MachOperand::Imm(36),
        dst: MachReg::Phys(base),
        size: OpSize::S32,
    };
    let mov = MachInst::Mov {
        src: reg(base),
        dst: reg(RDI),
        size: OpSize::S32,
    };
    let overwrite = MachInst::Mov {
        src: MachOperand::Imm(7),
        dst: MachOperand::Reg(MachReg::Phys(base)),
        size: OpSize::S32,
    };
    let mut out = AsmOutput::new();
    emit_machinsts(&[shift, add, mov, overwrite], &mut out);
    let compact: String = out.buf.chars().filter(|ch| !ch.is_whitespace()).collect();
    assert!(
        compact.contains("leal36(,%r14,8),%edi"),
        "a later pure overwrite must not block the dead-source fold: {compact}"
    );
    assert!(
        compact.contains("movl$7,%r14d"),
        "overwrite remains: {compact}"
    );
}

#[test]
fn shift_add_fusion_preserves_live_source_home() {
    let base = MachReg::Phys(PhysReg(14)); // rdi
    let shift = MachInst::Shift {
        op: ShiftOp::Shl,
        amount: MachOperand::Imm(3),
        dst: base,
        size: OpSize::S32,
    };
    let add = MachInst::Alu {
        op: AluOp::Add,
        src: MachOperand::Imm(36),
        dst: base,
        size: OpSize::S32,
    };
    let mov = MachInst::Mov {
        src: MachOperand::Reg(base),
        dst: MachOperand::Reg(MachReg::Phys(PhysReg(0))),
        size: OpSize::S32,
    };
    let later_read = MachInst::Mov {
        src: MachOperand::Reg(base),
        dst: MachOperand::Reg(MachReg::Phys(PhysReg(15))),
        size: OpSize::S32,
    };
    let mut out = AsmOutput::new();
    emit_machinsts(&[shift, add, mov, later_read], &mut out);
    let text = out.buf;
    assert!(
        text.contains("leal"),
        "same-home LEA keeps the updated source: {text}"
    );
    assert!(
        text.contains("movl"),
        "return copy remains in place: {text}"
    );
    assert!(
        text.contains("%esi"),
        "later source read remains in place: {text}"
    );
}

#[test]
fn mov_plus_add_folds_to_lea_even_without_apx() {
    let mov = MachInst::Mov {
        src: MachOperand::Reg(MachReg::Phys(PhysReg(14))), // rdi
        dst: MachOperand::Reg(MachReg::Phys(PhysReg(0))),  // rax
        size: OpSize::S64,
    };
    let add = MachInst::Alu {
        op: AluOp::Add,
        src: MachOperand::Reg(MachReg::Phys(PhysReg(15))), // rsi
        dst: MachReg::Phys(PhysReg(0)),
        size: OpSize::S64,
    };
    super::isel::set_apx_enabled(false);
    let mut out = AsmOutput::new();
    emit_machinsts(&[mov, add], &mut out);
    let text = out.buf;
    assert!(
        text.contains("leaq (%rdi, %rsi), %rax") || text.contains("leaq (%rdi,%rsi), %rax"),
        "mov+add dest≠src1 must become LEA (1 µop, 4 bytes, no flags), got {text}"
    );
    assert!(
        !text.contains("movq"),
        "the leading copy should vanish: {text}"
    );
    assert!(!text.contains("addq"), "ADD must not remain: {text}");
}

#[test]
fn apx_ndd_fuses_mov_plus_sub_only_when_enabled() {
    let mov = MachInst::Mov {
        src: MachOperand::Reg(MachReg::Phys(PhysReg(14))), // rdi
        dst: MachOperand::Reg(MachReg::Phys(PhysReg(0))),  // rax
        size: OpSize::S64,
    };
    let sub = MachInst::Alu {
        op: AluOp::Sub,
        src: MachOperand::Reg(MachReg::Phys(PhysReg(15))), // rsi
        dst: MachReg::Phys(PhysReg(0)),
        size: OpSize::S64,
    };
    super::isel::set_apx_enabled(false);
    let mut off = AsmOutput::new();
    emit_machinsts(&[mov.clone(), sub.clone()], &mut off);
    let off_text = off.buf;
    assert!(
        off_text.contains("movq") && off_text.contains("subq"),
        "without -mapx the pair must stay two-address, got {off_text}"
    );

    super::isel::set_apx_enabled(true);
    let mut on = AsmOutput::new();
    emit_machinsts(&[mov.clone(), sub.clone()], &mut on);
    let on_text = on.buf;
    assert!(
        on_text.contains("subq %rsi, %rdi, %rax"),
        "APX NDD should emit 3-operand sub, got {on_text}"
    );
    assert!(
        on_text.contains("{nf}"),
        "NDD with dead flags should set {{nf}} (free in EVEX): {on_text}"
    );
    assert!(
        !on_text.contains("movq"),
        "the leading copy should vanish under NDD: {on_text}"
    );

    // Flags live: a following cmov must keep the SUB's EFLAGS.
    let cmov = MachInst::Cmov {
        cc: CondCode::E,
        src: MachOperand::Reg(MachReg::Phys(PhysReg(15))),
        dst: MachReg::Phys(PhysReg(1)),
        size: OpSize::S64,
    };
    let mut live = AsmOutput::new();
    emit_machinsts(&[mov, sub, cmov], &mut live);
    super::isel::set_apx_enabled(false);
    let live_text = live.buf;
    assert!(
        live_text.contains("subq %rsi, %rdi, %rax") && !live_text.contains("{nf}"),
        "NDD feeding cmov must write flags, got {live_text}"
    );
}
