//! Emit AT&T x86-64 assembly from allocated MachInst sequences.
//!
//! After register allocation rewrites all MachReg::Vreg to MachReg::Phys,
//! this module pattern-matches each MachInst to produce text assembly.

use super::emit::{EGPR8, EGPR16, EGPR32, EGPR64};
use super::machinst::*;
use crate::backend::common::AsmOutput;
use crate::backend::regalloc::PhysReg;

/// Public accessor for register name (used by resolve_stack_vregs for AllocaAddr).
pub fn reg_name_pub(r: MachReg) -> &'static str {
    match r {
        MachReg::Phys(p) => reg_name(p),
        // Reaching here means register allocation left a virtual register
        // behind. Emitting a placeholder would hand the assembler
        // `%VREG_UNRESOLVED` and blame it on the wrong component; fail here,
        // where the invariant actually broke.
        MachReg::Vreg(id) => unreachable!("vreg{} reached assembly emission unallocated", id),
    }
}

/// Map a PhysReg to its 64-bit register name.
/// Extends the existing phys_reg_name to also handle rax(0) and rcx(7).
fn reg_name(reg: PhysReg) -> &'static str {
    match reg.0 {
        0 => "rax",
        1 => "rbx",
        2 => "r12",
        3 => "r13",
        4 => "r14",
        5 => "r15",
        6 => "rbp",
        7 => "rcx",
        10 => "r11",
        11 => "r10",
        12 => "r8",
        13 => "r9",
        14 => "rdi",
        15 => "rsi",
        16 => "rdx",
        n if (40..=55).contains(&n) => EGPR64[(n - 40) as usize],
        // XMM registers for F64 allocation
        18 => "xmm0",
        19 => "xmm1",
        20 => "xmm2",
        21 => "xmm3",
        22 => "xmm4",
        23 => "xmm5",
        24 => "xmm6",
        25 => "xmm7",
        // xmm8-xmm15: additional caller-saved float homes (same convention
        // as emit.rs phys_reg_name). Reachable now that FMov lowers float
        // moves through MachInst.
        26 => "xmm8",
        27 => "xmm9",
        28 => "xmm10",
        29 => "xmm11",
        30 => "xmm12",
        31 => "xmm13",
        32 => "xmm14",
        33 => "xmm15",
        // NO SILENT FALLBACK. This arm used to return "rax", so an unexpected
        // register index produced a syntactically valid instruction naming the
        // WRONG register -- a silent miscompile, in the most frequently used
        // of the four size tables (the 32/16/8-bit ones have always trapped
        // here). A compiler crash is strictly preferable to wrong code, and
        // the whole 559-test corpus passes with this arm live, which is the
        // evidence that the fallback was masking nothing.
        _ => unreachable!("invalid machinst register index {}", reg.0),
    }
}

/// Map a PhysReg to its 32-bit sub-register name.
fn reg_name_32(reg: PhysReg) -> &'static str {
    match reg.0 {
        0 => "eax",
        1 => "ebx",
        2 => "r12d",
        3 => "r13d",
        4 => "r14d",
        5 => "r15d",
        6 => "ebp",
        7 => "ecx",
        10 => "r11d",
        11 => "r10d",
        12 => "r8d",
        13 => "r9d",
        14 => "edi",
        15 => "esi",
        16 => "edx",
        n if (40..=55).contains(&n) => EGPR32[(n - 40) as usize],
        _ => unreachable!("invalid machinst register index {}", reg.0),
    }
}

/// Map a PhysReg to its 16-bit sub-register name.
fn reg_name_16(reg: PhysReg) -> &'static str {
    match reg.0 {
        0 => "ax",
        1 => "bx",
        2 => "r12w",
        3 => "r13w",
        4 => "r14w",
        5 => "r15w",
        6 => "bp",
        7 => "cx",
        10 => "r11w",
        11 => "r10w",
        12 => "r8w",
        13 => "r9w",
        14 => "di",
        15 => "si",
        16 => "dx",
        n if (40..=55).contains(&n) => EGPR16[(n - 40) as usize],
        _ => unreachable!("invalid machinst register index {}", reg.0),
    }
}

/// Map a PhysReg to its 8-bit sub-register name.
fn reg_name_8(reg: PhysReg) -> &'static str {
    match reg.0 {
        0 => "al",
        1 => "bl",
        2 => "r12b",
        3 => "r13b",
        4 => "r14b",
        5 => "r15b",
        6 => "bpl",
        7 => "cl",
        10 => "r11b",
        11 => "r10b",
        12 => "r8b",
        13 => "r9b",
        14 => "dil",
        15 => "sil",
        16 => "dl",
        n if (40..=55).contains(&n) => EGPR8[(n - 40) as usize],
        _ => unreachable!("invalid machinst register index {}", reg.0),
    }
}

/// Get the register name at a given operand size.
fn sized_reg_name(reg: PhysReg, size: OpSize) -> &'static str {
    match size {
        OpSize::S8 => reg_name_8(reg),
        OpSize::S16 => reg_name_16(reg),
        OpSize::S32 => reg_name_32(reg),
        OpSize::S64 => reg_name(reg),
    }
}

/// Format a MachReg as an AT&T register operand (%name).
fn fmt_reg(reg: &MachReg, size: OpSize) -> String {
    match reg {
        MachReg::Phys(r) => format!("%{}", sized_reg_name(*r, size)),
        MachReg::Vreg(id) => format!("%vreg{}", id), // shouldn't appear after allocation
    }
}

/// Format a MachOperand as AT&T assembly.
fn fmt_operand(op: &MachOperand, size: OpSize, out: &AsmOutput) -> String {
    match op {
        MachOperand::Reg(r) => fmt_reg(r, size),
        MachOperand::Imm(v) => format!("${}", v),
        MachOperand::Mem { base, offset } => {
            let base_name = fmt_reg(base, OpSize::S64);
            if *offset == 0 {
                format!("({})", base_name)
            } else {
                format!("{}({})", offset, base_name)
            }
        }
        MachOperand::MemIndex {
            base,
            index,
            scale,
            offset,
        } => {
            let base_name = fmt_reg(base, OpSize::S64);
            let index_name = fmt_reg(index, OpSize::S64);
            if *offset == 0 {
                format!("({}, {}, {})", base_name, index_name, scale)
            } else {
                format!("{}({}, {}, {})", offset, base_name, index_name, scale)
            }
        }
        MachOperand::StackSlot(slot_offset) => {
            // A MachInst embeds the displacement, so the frame mode must be able
            // to encode it. `flush_machinst` refuses far slots through
            // `machinst_needs_text_fallback` before any of this text is
            // produced; reaching here would mean the guard missed an
            // instruction shape, and emitting the operand anyway is exactly the
            // "assembler rejects a legal frame, or worse encodes it relative to
            // the wrong anchor" failure mode. Fail loudly instead.
            match out.slot_operand_parts_opt(*slot_offset) {
                Some((disp, base)) => format!("{}{}", disp, base.spelling()),
                None => unreachable!(
                    "MachInst stack slot {slot_offset} has no imm32 displacement; \
                     flush_machinst must replay this window through the accumulator path"
                ),
            }
        }
        MachOperand::RipRel(sym) => format!("{}(%rip)", sym),
        MachOperand::AllocaAddr(_) => {
            // AllocaAddr should have been resolved before emission.
            // If we reach here, emit a placeholder that will cause an assembler error.
            "%ALLOCA_ADDR_UNRESOLVED".to_string()
        }
    }
}

/// Scratch-register selection for staging a wide immediate at emission
/// time. `rax` is the conventional scratch; `rcx` — equally reserved in the
/// MachInst model (not allocatable, not a main-RA home, only ever holding
/// single-instruction staging) — takes over whenever `rax` is an operand of
/// the very instruction being staged for. This is the release-sound
/// replacement for what `assert_scratch_free` used to only *debug*-assert:
/// staging a wide immediate through a register the instruction also reads
/// silently computes the wrong result while still assembling cleanly.
fn imm_scratch(other: &MachOperand) -> PhysReg {
    if matches!(other, MachOperand::Reg(MachReg::Phys(RAX))) {
        RCX
    } else {
        RAX
    }
}

/// Materialize a wide immediate into a chosen scratch register.
fn materialize_large_imm_into(v: i64, scratch: PhysReg, out: &mut AsmOutput) -> MachOperand {
    out.emit_fmt(format_args!("    movabsq ${}, %{}", v, reg_name(scratch)));
    MachOperand::Reg(MachReg::Phys(scratch))
}

/// True when `op` is a wide immediate needing register staging.
fn needs_scratch(op: &MachOperand) -> bool {
    matches!(op, MachOperand::Imm(v) if *v < i32::MIN as i64 || *v > i32::MAX as i64)
}

/// Stage both operands' wide immediates in one shot, rax for the lhs and rcx
/// for the rhs. Both operands are immediates here, so neither scratch can
/// collide with a register operand of this instruction. (Staging both through
/// rax — the historical behavior — compared `%rax` with itself: an
/// always-equal compare that assembles perfectly. Unreachable from the isel
/// today, one defensive caller away from a silent miscompile tomorrow.)
fn stage_both_imms(
    lhs: &MachOperand,
    rhs: &MachOperand,
    out: &mut AsmOutput,
) -> (MachOperand, MachOperand) {
    let l = materialize_large_imm_into(imm_value(lhs), RAX, out);
    let r = materialize_large_imm_into(imm_value(rhs), RCX, out);
    (l, r)
}

fn imm_value(op: &MachOperand) -> i64 {
    match op {
        MachOperand::Imm(v) => *v,
        _ => unreachable!("stage_both_imms on a non-immediate"),
    }
}

/// True when `op` is a memory operand whose base register is `r`.
fn mem_base_is(op: &MachOperand, r: PhysReg) -> bool {
    let base = match op {
        MachOperand::Mem { base, .. } => Some(base),
        MachOperand::MemIndex { base, .. } => Some(base),
        _ => None,
    };
    base.is_some_and(|b| matches!(b, MachReg::Phys(p) if *p == r))
}

/// Map an XMM-allocated PhysReg to its scalar SSE register name.
///
/// FMov register operands live in the XMM domain by construction (the
/// lowering only routes values whose allocator home is xmm2..xmm15). A GPR
/// or unallocated register here is a lowering defect, not an input to paper
/// over: name it loudly rather than emit an instruction that assembles with
/// the wrong operand class.
fn freg_name(reg: PhysReg) -> &'static str {
    match reg.0 {
        18 => "xmm0",
        19 => "xmm1",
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
        _ => unreachable!("invalid machinst XMM register index {}", reg.0),
    }
}

/// ALU operation mnemonic.
fn alu_mnemonic(op: AluOp) -> &'static str {
    match op {
        AluOp::Add => "add",
        AluOp::Sub => "sub",
        AluOp::And => "and",
        AluOp::Or => "or",
        AluOp::Xor => "xor",
        AluOp::Imul => "imul",
    }
}

/// Shift operation mnemonic.
/// AT&T shift mnemonic for every operand width.
///
/// The table used to read `(Shl, S32) => "shll", (Shl, _) => "shlq"`, which
/// silently folded S8 and S16 into the 64-bit mnemonic. A byte shift then
/// emitted `shlq %dl` and a word shift `shlq %cx` -- both rejected outright by
/// the assembler ("`%dl' not allowed with `shlq'"). It had not fired only
/// because instruction selection did not yet route narrow shifts through
/// MachInst; the moment it did, the build would break. Found by the
/// assembler-differential test, which is exactly the class of defect a golden
/// test cannot catch, because the author would have written the same wrong
/// expectation.
fn shift_mnemonic(op: ShiftOp, size: OpSize) -> &'static str {
    match (op, size) {
        (ShiftOp::Shl, OpSize::S8) => "shlb",
        (ShiftOp::Shl, OpSize::S16) => "shlw",
        (ShiftOp::Shl, OpSize::S32) => "shll",
        (ShiftOp::Shl, OpSize::S64) => "shlq",
        (ShiftOp::Shr, OpSize::S8) => "shrb",
        (ShiftOp::Shr, OpSize::S16) => "shrw",
        (ShiftOp::Shr, OpSize::S32) => "shrl",
        (ShiftOp::Shr, OpSize::S64) => "shrq",
        (ShiftOp::Sar, OpSize::S8) => "sarb",
        (ShiftOp::Sar, OpSize::S16) => "sarw",
        (ShiftOp::Sar, OpSize::S32) => "sarl",
        (ShiftOp::Sar, OpSize::S64) => "sarq",
        // `rol`/`ror` exist at every operand size.  The narrow forms are only
        // ever reachable if a producer other than `bit_idioms` creates one:
        // x86 masks the count mod 32 below 64 bits, so an 8- or 16-bit rotate
        // would wrap at the wrong width.  `bit_idioms` recognizes 32- and
        // 64-bit rotates only, which keeps IR and hardware semantics equal.
        (ShiftOp::Rol, OpSize::S8) => "rolb",
        (ShiftOp::Rol, OpSize::S16) => "rolw",
        (ShiftOp::Rol, OpSize::S32) => "roll",
        (ShiftOp::Rol, OpSize::S64) => "rolq",
        (ShiftOp::Ror, OpSize::S8) => "rorb",
        (ShiftOp::Ror, OpSize::S16) => "rorw",
        (ShiftOp::Ror, OpSize::S32) => "rorl",
        (ShiftOp::Ror, OpSize::S64) => "rorq",
    }
}

/// Condition code suffix for Jcc/SetCC/CMov.
fn cc_suffix(cc: CondCode) -> &'static str {
    match cc {
        CondCode::E => "e",
        CondCode::Ne => "ne",
        CondCode::L => "l",
        CondCode::Le => "le",
        CondCode::G => "g",
        CondCode::Ge => "ge",
        CondCode::B => "b",
        CondCode::Be => "be",
        CondCode::A => "a",
        CondCode::Ae => "ae",
    }
}

/// Emit a single allocated MachInst as AT&T assembly text.
///
/// Uses the active tuning row and the process-wide knobs; the
/// (row, knob)-explicit form is [`emit_machinst_with_tune`].
pub fn emit_machinst(inst: &MachInst, out: &mut AsmOutput) {
    emit_machinst_with_tune(
        inst,
        out,
        &crate::backend::x86::cpu_model::active(),
        crate::backend::x86::cpu_model::div64_bypass_killed(),
    );
}

/// [`emit_machinst`] with the tuning row and the `CCC_NO_DIV64_BYPASS` kill
/// switch passed in: the codegen decision is a function of its inputs, so it
/// can be unit-tested on any row without mutating process-global state.
pub fn emit_machinst_with_tune(
    inst: &MachInst,
    out: &mut AsmOutput,
    tune: &crate::backend::x86::cpu_model::X86Tune,
    div64_bypass_killed: bool,
) {
    emit_machinst_with_tune_and_isa(
        inst,
        out,
        tune,
        div64_bypass_killed,
        crate::backend::x86::isa::current(),
    );
}

/// The fully explicit form of [`emit_machinst`]: tuning row, kill switch and
/// ISA permission are all supplied by the caller, so emission does not read
/// process-global state and cannot race a parallel test that republishes it.
pub fn emit_machinst_with_tune_and_isa(
    inst: &MachInst,
    out: &mut AsmOutput,
    tune: &crate::backend::x86::cpu_model::X86Tune,
    div64_bypass_killed: bool,
    isa: crate::backend::x86::isa::X86Isa,
) {
    let bypass_div64 =
        crate::backend::x86::cpu_model::bypass_div64_enabled_for(tune, div64_bypass_killed);
    match inst {
        MachInst::Mov { src, dst, size } => {
            // Skip self-moves (same register or same stack slot)
            // AllocaAddr → Reg: emit leaq instead of mov
            if let MachOperand::AllocaAddr(id) = src {
                if let MachOperand::Reg(_r) = dst {
                    // This should have been resolved to a StackSlot-based leaq.
                    // If we reach here, the alloca wasn't resolved — emit placeholder.
                    out.emit_fmt(format_args!("    # ERROR: unresolved AllocaAddr({})", id));
                    return;
                }
            }
            match (src, dst) {
                (MachOperand::Reg(a), MachOperand::Reg(b)) if a == b => return,
                (MachOperand::StackSlot(a), MachOperand::StackSlot(b)) if a == b => return,
                // x86 can't do mem-to-mem moves. Use rax as relay. The relay
                // register must be named at the INSTRUCTION's operand size:
                // `movb …, %rax` / `movw …, %rax` are unencodable (mnemonic
                // size suffix must match the register operand width) — narrow
                // sizes reach this relay for 8/16-bit loads/stores, so name
                // the sub-register (%al/%ax) via the canonical size table.
                (MachOperand::StackSlot(_), MachOperand::StackSlot(_)) => {
                    let src_str = fmt_operand(src, *size, out);
                    let dst_str = fmt_operand(dst, *size, out);
                    let suffix = size.suffix();
                    let rax = sized_reg_name(RAX, *size);
                    out.emit_fmt(format_args!("    mov{} {}, %{}", suffix, src_str, rax));
                    out.emit_fmt(format_args!("    mov{} %{}, {}", suffix, rax, dst_str));
                    return;
                }
                (MachOperand::Mem { .. }, MachOperand::Mem { .. })
                | (MachOperand::Mem { .. }, MachOperand::StackSlot(_))
                | (MachOperand::StackSlot(_), MachOperand::Mem { .. }) => {
                    // Also mem-to-mem: use rax relay (size-correct name, see above)
                    let src_str = fmt_operand(src, *size, out);
                    let dst_str = fmt_operand(dst, *size, out);
                    let suffix = size.suffix();
                    let rax = sized_reg_name(RAX, *size);
                    out.emit_fmt(format_args!("    mov{} {}, %{}", suffix, src_str, rax));
                    out.emit_fmt(format_args!("    mov{} %{}, {}", suffix, rax, dst_str));
                    return;
                }
                _ => {}
            }
            let suffix = size.suffix();
            let src_str = fmt_operand(src, *size, out);
            let dst_str = fmt_operand(dst, *size, out);
            // Special case: movq $0 → xorl (shorter encoding)
            if let MachOperand::Imm(0) = src {
                if let MachOperand::Reg(MachReg::Phys(r)) = dst {
                    let r32 = reg_name_32(*r);
                    out.emit_fmt(format_args!("    xorl %{}, %{}", r32, r32));
                    return;
                }
            }
            // WIDTH CONTRACT (2026-09-03, VLA fill-store corruption; found
            // independently here and upstream as PR #363): a store whose
            // immediate lies outside the sign-extended imm32 window must
            // still write exactly `size` bytes. The IR that reaches here is
            // e.g. `Store { val: Const(I64(3041712678)), ty: U32 }` (an
            // unsigned 32-bit value held in an i64 constant); the store
            // semantics are "write the low `size` bits". Emitting `movq %rax`
            // for such a store writes 8 bytes, so the last element of a
            // 4-byte-strided VLA overran its allocation and clobbered the
            // adjacent frame slot (a[0]'s low word in the o2_vla_fill.c repro;
            // the saved VLA base pointer → SIGSEGV in the minimal case), or —
            // on the float side — an S32 hi-half store with the sign bit set
            // (0xE0000000) clobbered the 4 bytes after its destination.
            //
            // Two layered defenses, cheapest first:
            //   * NARROW FAST PATH (S8/S16/S32): mov{b,w,l} immediate fields
            //     are RAW {8,16,32}-bit values — they encode the full unsigned
            //     range, unlike the sign-extended imm32 form of the ALU ops —
            //     so the constant truncates to the destination width and a
            //     single sized move stores it directly, with no %rax staging:
            //         movl $3041712678, (%rax)      (mem / stack-slot dest)
            //         movl $3041712678, %eax        (reg dest: movl
            //                                        zero-extends into the
            //                                        full register)
            //     This is one instruction and touches no temporary register,
            //     where the relay below needs two instructions and clobbers
            //     %rax.  (Upstream PR #363 fixed the same defect with the
            //     relay alone; the direct form is strictly shorter.)
            //   * WIDE RELAY (S64 >i32, and any residual path): a 64-bit
            //     destination cannot take a direct imm, so stage through rax
            //     and store at the operand's OWN width (`sized_reg_name`) —
            //     never the 8-byte default. This is the emitter defining the
            //     behavior instead of trusting typed IR never to produce a
            //     wide store, and stays as defense in depth beneath the fast
            //     path.
            if let MachOperand::Imm(v) = src {
                if *v < i32::MIN as i64 || *v > i32::MAX as i64 {
                    if matches!(size, OpSize::S8 | OpSize::S16 | OpSize::S32) {
                        // Truncate to the destination width and emit the
                        // single sized move (raw imm field encodes all bits).
                        let mask: i64 = match size {
                            OpSize::S8 => 0xff,
                            OpSize::S16 => 0xffff,
                            _ => 0xffff_ffff,
                        };
                        let t = *v & mask;
                        match dst {
                            // A register dest takes the sized immediate
                            // directly: movl zero-extends the result into the
                            // full register (imm32 is a raw field, not the
                            // sign-extended ALU form), so the value is exact
                            // and the instruction count stays at one.
                            MachOperand::Reg(MachReg::Phys(r)) => {
                                let reg = sized_reg_name(*r, *size);
                                out.emit_fmt(format_args!("    mov{} ${}, %{}", suffix, t, reg));
                            }
                            _ => {
                                out.emit_fmt(format_args!("    mov{} ${}, {}", suffix, t, dst_str));
                            }
                        }
                        return;
                    }
                    if let MachOperand::Reg(MachReg::Phys(r)) = dst {
                        out.emit_fmt(format_args!("    movabsq ${}, %{}", v, reg_name(*r)));
                    } else {
                        out.emit_fmt(format_args!("    movabsq ${}, %rax", v));
                        let rax = sized_reg_name(RAX, *size);
                        out.emit_fmt(format_args!("    mov{} %{}, {}", suffix, rax, dst_str));
                    }
                    return;
                }
            }
            out.emit_fmt(format_args!("    mov{} {}, {}", suffix, src_str, dst_str));
        }

        MachInst::FMov { src, dst, size } => {
            let mnem = match size {
                OpSize::S32 => "movss",
                OpSize::S64 => "movsd",
                // 8/16-bit scalar SSE moves do not exist; the lowering only
                // produces F32/F64 (and the D32/D64 bit-carriers).
                _ => unreachable!("FMov with non-float size {size:?}"),
            };
            // Register operands format at their XMM name regardless of the
            // size suffix; memory operands reuse the S64 GPR formatting.
            let fmt = |op: &MachOperand| -> String {
                match op {
                    MachOperand::Reg(MachReg::Phys(r)) => format!("%{}", freg_name(*r)),
                    // A Vreg reaching emission means allocation was skipped
                    // (reg_name_pub traps on the same invariant).
                    MachOperand::Reg(MachReg::Vreg(id)) => {
                        unreachable!("vreg{id} reached FMov emission unallocated")
                    }
                    // Mem/Slot/RipRel bases are GPRs named at 64-bit width.
                    other => fmt_operand(other, OpSize::S64, out),
                }
            };
            match (src, dst) {
                // Self-move: nothing to do (same xmm home).
                (MachOperand::Reg(a), MachOperand::Reg(b)) if a == b => return,
                // Register-to-register copies use the VEX PACKED move
                // (`vmovapd`/`vmovaps`): full-register semantics, so no
                // MERGING false dependence on the destination's upper lane
                // (the nbody 3.1x serialization the legacy 2-operand
                // `movsd %src, %dst` caused), and the form every modern
                // core eliminates at rename — zero-latency, no execution
                // port — where the scalar 3-operand `vmovsd s, s, d` form
                // this used to emit is not reliably eliminated (2026-09-06
                // mandelbrot A/B: the scalar form cost ~7% in the float
                // loop; `vmovapd` matches the mature text path's movapd
                // exactly). GCC's register-copy form for doubles is the
                // same vmovapd.
                (MachOperand::Reg(_), MachOperand::Reg(_)) => {
                    // Legacy SSE (`-mno-avx`): `movaps`/`movapd` has the same
                    // full-register, rename-eliminated semantics; only the
                    // VEX prefix differs.
                    let avx = isa.avx;
                    let packed = match (size, avx) {
                        (OpSize::S32, true) => "vmovaps",
                        (OpSize::S32, false) => "movaps",
                        (_, true) => "vmovapd",
                        (_, false) => "movapd",
                    };
                    let src_str = fmt(src);
                    let dst_str = fmt(dst);
                    out.emit_fmt(format_args!("    {} {}, {}", packed, src_str, dst_str));
                    return;
                }
                // x86 has no mem-to-mem SSE move; the lowering gate refuses
                // those shapes (the relay needs an xmm scratch the text path
                // owns). Trap rather than emit a broken relay through a
                // possibly-live register.
                (
                    MachOperand::Mem { .. } | MachOperand::StackSlot(_),
                    MachOperand::Mem { .. } | MachOperand::StackSlot(_),
                ) => {
                    unreachable!("FMov mem-to-mem is unencodable; the lowering must reject it")
                }
                // Immediates have no scalar-SSE form (constants materialize
                // through .rodata on the text path).
                (MachOperand::Imm(v), _) => {
                    unreachable!("FMov from immediate {v} is unencodable")
                }
                _ => {}
            }
            let src_str = fmt(src);
            let dst_str = fmt(dst);
            out.emit_fmt(format_args!("    {mnem} {src_str}, {dst_str}"));
        }

        MachInst::FAlu {
            op,
            src2,
            src1,
            dst,
            size,
        } => {
            let avx = isa.avx;
            let base = match (op, avx) {
                (FAluOp::Add, true) => "vadd",
                (FAluOp::Sub, true) => "vsub",
                (FAluOp::Mul, true) => "vmul",
                (FAluOp::Div, true) => "vdiv",
                (FAluOp::Add, false) => "add",
                (FAluOp::Sub, false) => "sub",
                (FAluOp::Mul, false) => "mul",
                (FAluOp::Div, false) => "div",
            };
            let mnem = match size {
                OpSize::S32 => format!("{base}ss"),
                OpSize::S64 => format!("{base}sd"),
                _ => unreachable!("FAlu with non-float size {size:?}"),
            };
            let src2_str = match src2 {
                MachOperand::Reg(MachReg::Phys(r)) => format!("%{}", freg_name(*r)),
                MachOperand::Reg(MachReg::Vreg(id)) => {
                    unreachable!("vreg{id} reached FAlu emission unallocated")
                }
                MachOperand::Imm(v) => {
                    unreachable!(
                        "FAlu from immediate {v} is unencodable; constants materialize via .rodata on the text path"
                    )
                }
                other => fmt_operand(other, OpSize::S64, out),
            };
            let src1_str = match src1 {
                MachReg::Phys(r) => freg_name(*r),
                MachReg::Vreg(id) => {
                    unreachable!("vreg{id} reached FAlu emission unallocated (src1)")
                }
            };
            let dst_str = match dst {
                MachReg::Phys(r) => freg_name(*r),
                MachReg::Vreg(id) => {
                    unreachable!("vreg{id} reached FAlu emission unallocated (dst)")
                }
            };
            if avx {
                out.emit_fmt(format_args!(
                    "    {mnem} {src2_str}, %{src1_str}, %{dst_str}"
                ));
                return;
            }
            // Legacy two-operand SSE: `op src2, %dst` is destructive, so the
            // 3-operand shape is legalised exactly like the text path's
            // `emit_fp_op3`.  `dst` is an allocator register (xmm2..xmm15),
            // never the xmm0 scratch used for the non-commutative relay.
            let commutative = matches!(op, FAluOp::Add | FAluOp::Mul);
            let movap = match size {
                OpSize::S32 => "movaps",
                _ => "movapd",
            };
            let src2_is_dst = src2_str.strip_prefix('%') == Some(dst_str);
            if src1_str == dst_str {
                out.emit_fmt(format_args!("    {mnem} {src2_str}, %{dst_str}"));
            } else if src2_is_dst && commutative {
                out.emit_fmt(format_args!("    {mnem} %{src1_str}, %{dst_str}"));
            } else if src2_is_dst {
                debug_assert!(dst_str != "xmm0" && src1_str != "xmm0");
                out.emit_fmt(format_args!("    {movap} %{src1_str}, %xmm0"));
                out.emit_fmt(format_args!("    {mnem} %{dst_str}, %xmm0"));
                out.emit_fmt(format_args!("    {movap} %xmm0, %{dst_str}"));
            } else {
                out.emit_fmt(format_args!("    {movap} %{src1_str}, %{dst_str}"));
                out.emit_fmt(format_args!("    {mnem} {src2_str}, %{dst_str}"));
            }
        }

        MachInst::Alu { op, src, dst, size } => {
            let mnem = alu_mnemonic(*op);
            // THERE IS NO TWO-OPERAND 8-BIT `imul`. x86 offers only the
            // one-operand `imul r/m8` (AX = AL * r/m8); `imulb %al, %bl` is
            // rejected outright ("invalid instruction suffix for `imul'").
            //
            // The 32-bit form computes the identical low 8 bits, which is all
            // an S8 multiply is defined to produce, and is what every other
            // compiler emits for `char * char`. Widening the operands is
            // therefore exact for the bits that matter; it additionally writes
            // bits 8..31, which are dead for a value the IR typed as I8.
            //
            // Found by the randomized MachInst stress test -- an (op, width)
            // pair no hand-written case had instantiated.
            let size = &if matches!(op, AluOp::Imul) && matches!(size, OpSize::S8) {
                OpSize::S32
            } else {
                *size
            };
            let suffix = size.suffix();
            // A wide immediate cannot be an ALU operand; stage it first —
            // through rcx when dst is rax, so the staging can never clobber
            // the very register the operation accumulates into.
            let src = if needs_scratch(src) {
                let scratch = if matches!(dst, MachReg::Phys(RAX)) {
                    RCX
                } else {
                    RAX
                };
                materialize_large_imm_into(imm_value(src), scratch, out)
            } else {
                src.clone()
            };
            let src_str = fmt_operand(&src, *size, out);
            let dst_str = fmt_reg(dst, *size);
            out.emit_fmt(format_args!(
                "    {}{} {}, {}",
                mnem, suffix, src_str, dst_str
            ));
        }

        MachInst::Imul3 {
            imm,
            src,
            dst,
            size,
        } => {
            // THERE IS NO 8-BIT THREE-OPERAND IMUL (`imulb $i, %r, %r' is
            // rejected outright), and the 16-bit form's immediate field is
            // imm16 — an imm32-range constant is unencodable at S16. Widen
            // to S32 in both cases (the low 8/16 bits of the product are
            // identical, and a narrow-typed value's consumers only observe
            // those). Same discipline as the two-address Alu arm. Found by
            // the extended randomized corpus.
            let size = &if matches!(size, OpSize::S8)
                || (matches!(size, OpSize::S16)
                    && (*imm < i16::MIN as i64 || *imm > i16::MAX as i64))
            {
                OpSize::S32
            } else {
                *size
            };
            let suffix = size.suffix();
            // `imul $imm, src, dst` takes a sign-extended imm32 like the ALU
            // forms. A wider multiplier must go through a register, and there
            // is no three-operand register form -- fall back to the
            // two-address sequence.
            if *imm < i32::MIN as i64 || *imm > i32::MAX as i64 {
                // Stage the wide multiplier through a scratch that is never
                // the destination (rax→rcx), then run the two-address form.
                let scratch = if matches!(dst, MachReg::Phys(RAX)) {
                    RCX
                } else {
                    RAX
                };
                let staged = materialize_large_imm_into(*imm, scratch, out);
                let src_str = fmt_reg(src, *size);
                let dst_str = fmt_reg(dst, *size);
                let staged_str = fmt_operand(&staged, *size, out);
                if staged_str != dst_str {
                    out.emit_fmt(format_args!("    mov{} {}, {}", suffix, src_str, dst_str));
                }
                out.emit_fmt(format_args!(
                    "    imul{} {}, {}",
                    suffix, staged_str, dst_str
                ));
                return;
            }
            let src_str = fmt_reg(src, *size);
            let dst_str = fmt_reg(dst, *size);
            out.emit_fmt(format_args!(
                "    imul{} ${}, {}, {}",
                suffix, imm, src_str, dst_str
            ));
        }

        MachInst::Neg { dst, size } => {
            let suffix = size.suffix();
            let dst_str = fmt_reg(dst, *size);
            out.emit_fmt(format_args!("    neg{} {}", suffix, dst_str));
        }

        MachInst::Not { dst, size } => {
            let suffix = size.suffix();
            let dst_str = fmt_reg(dst, *size);
            out.emit_fmt(format_args!("    not{} {}", suffix, dst_str));
        }

        MachInst::Shift {
            op,
            amount,
            dst,
            size,
        } => {
            let mnem = shift_mnemonic(*op, *size);
            let dst_str = fmt_reg(dst, *size);
            match amount {
                MachOperand::Imm(v) => {
                    out.emit_fmt(format_args!("    {} ${}, {}", mnem, v, dst_str));
                }
                _ => {
                    // Variable shift: amount must be in %cl
                    out.emit_fmt(format_args!("    {} %cl, {}", mnem, dst_str));
                }
            }
        }

        MachInst::ShiftX {
            op,
            count,
            src,
            dst,
            size,
        } => {
            let mnem = match (op, size) {
                (ShiftOp::Shl, OpSize::S64) => "shlxq",
                (ShiftOp::Shr, OpSize::S64) => "shrxq",
                (ShiftOp::Sar, OpSize::S64) => "sarxq",
                (ShiftOp::Shl, _) => "shlxl",
                (ShiftOp::Shr, _) => "shrxl",
                (ShiftOp::Sar, _) => "sarxl",
                // BMI2 has no left rotate and no register-count rotate at all
                // (`rorx` is immediate-only, right-only).  `try_lower_shiftx`
                // rejects both rotate ops, so a ShiftX never carries one.
                (ShiftOp::Rol, _) | (ShiftOp::Ror, _) => {
                    unreachable!("ShiftX has no rotate form; isel must not select one")
                }
            };
            // shlx has no 8/16-bit form; isel only selects S32/S64.
            let sz = if *size == OpSize::S64 {
                OpSize::S64
            } else {
                OpSize::S32
            };
            out.emit_fmt(format_args!(
                "    {} {}, {}, {}",
                mnem,
                fmt_reg(count, sz),
                fmt_reg(src, sz),
                fmt_reg(dst, sz)
            ));
        }

        MachInst::Rorx {
            amount,
            src,
            dst,
            size,
        } => {
            let mnem = match size {
                OpSize::S32 => "rorxl",
                OpSize::S64 => "rorxq",
                _ => unreachable!("rorx only for S32/S64"),
            };
            out.emit_fmt(format_args!(
                "    {} ${}, {}, {}",
                mnem,
                amount,
                fmt_reg(src, *size),
                fmt_reg(dst, *size)
            ));
        }

        MachInst::Lea {
            base,
            index,
            offset,
            dst,
            size,
        } => {
            // Address registers are always 64-bit; only the destination
            // (and the mnemonic) carry the operation width. `leal` computes
            // the full sum and writes its low 32 bits zero-extended.
            let w32 = *size != OpSize::S64;
            let (lea, mov, dsz) = if w32 {
                ("leal", "movl", OpSize::S32)
            } else {
                ("leaq", "movq", OpSize::S64)
            };
            let base_str = fmt_reg(base, OpSize::S64);
            let dst_str = fmt_reg(dst, dsz);
            if let Some((idx, scale)) = index {
                let idx_str = fmt_reg(idx, OpSize::S64);
                if *offset == 0 {
                    out.emit_fmt(format_args!(
                        "    {} ({}, {}, {}), {}",
                        lea, base_str, idx_str, scale, dst_str
                    ));
                } else {
                    out.emit_fmt(format_args!(
                        "    {} {}({}, {}, {}), {}",
                        lea, offset, base_str, idx_str, scale, dst_str
                    ));
                }
            } else if *offset == 0 {
                // lea (%base), %dst — just a (zero-extending, for S32) mov
                out.emit_fmt(format_args!(
                    "    {} {}, {}",
                    mov,
                    fmt_reg(base, dsz),
                    dst_str
                ));
            } else {
                out.emit_fmt(format_args!(
                    "    {} {}({}), {}",
                    lea, offset, base_str, dst_str
                ));
            }
        }

        MachInst::Cqto { size } => {
            if *size == OpSize::S32 {
                out.emit("    cltd");
            } else {
                out.emit("    cqto");
            }
        }

        MachInst::XorRdx => {
            out.emit("    xorl %edx, %edx");
        }

        MachInst::Div {
            divisor,
            signed,
            size,
        } => {
            // A narrow divide is lowered as a 32-bit divide by `isel`
            // (`emit_narrow_dividend` + `div_size`): the narrow forms take
            // their dividend in AX and need `cbw`, and a `divb` with a
            // zero-extended %al mis-signed-values. Reaching this arm with a
            // narrow size means the selector stopped widening the sequence,
            // which no unit test could distinguish from correct code --
            // `idivb %cl` assembles and computes a plausible-looking wrong
            // quotient -- so state the invariant where it is relied on.
            debug_assert!(
                !matches!(size, OpSize::S8 | OpSize::S16),
                "narrow Div must be widened to S32 by isel, got {size:?}"
            );
            let mnem = if *signed { "idiv" } else { "div" };
            let suffix = size.suffix();
            let div_str = fmt_operand(divisor, *size, out);
            if *size == OpSize::S64 && bypass_div64 {
                // 64-bit divide width bypass (see `X86Tune::bypass_div64` and
                // `alu.rs::emit_div64`).  The preceding `XorRdx`/`Cqto` set up
                // %rdx for the full-width divide; the fast path may clobber it
                // (the slow path redoes it), so the guard needs no free
                // register beyond %rdx, which the divide defines anyway:
                //     movq %rax,%rdx; orq <div>,%rdx; shrq $32,%rdx
                //     jnz .Ldiv64_slow_n ; divl <div32> ; jmp .Ldiv64_done_n
                //  slow: xorl %edx,%edx | cqto ; [i]divq <div>
                //  done:
                let div32 = fmt_operand(divisor, OpSize::S32, out);
                // Named labels from the emitter's single allocator, the same
                // mechanism `alu.rs` uses.  Numeric `1:`/`2:` labels happen to
                // work while the sequence is contiguous, but any future
                // text-level insertion between the branch and its target
                // silently retargets it; a named label cannot be retargeted by
                // accident.
                let slow = out.fresh_label("div64_slow");
                let done = out.fresh_label("div64_done");
                out.emit("    movq %rax, %rdx");
                out.emit_fmt(format_args!("    orq {}, %rdx", div_str));
                out.emit("    shrq $32, %rdx");
                out.emit_jcc_label("    jnz", &slow);
                out.emit_fmt(format_args!("    divl {}", div32));
                out.emit_jmp_label(&done);
                out.emit_named_label(&slow);
                out.emit(if *signed {
                    "    cqto"
                } else {
                    "    xorl %edx, %edx"
                });
                out.emit_fmt(format_args!("    {}{} {}", mnem, suffix, div_str));
                out.emit_named_label(&done);
            } else {
                out.emit_fmt(format_args!("    {}{} {}", mnem, suffix, div_str));
            }
        }

        MachInst::Cmp { lhs, rhs, size } => {
            let suffix = size.suffix();
            // 64-bit immediates don't fit in the imm32 of cmp; materialize.
            // RELEASE-SOUND staging: a single wide immediate stages through
            // rax unless the other operand IS rax (then rcx); two wide
            // immediates stage into rax and rcx — never both into rax, which
            // compared the register with itself.
            let (lhs, rhs) = if needs_scratch(lhs) && needs_scratch(rhs) {
                stage_both_imms(lhs, rhs, out)
            } else if needs_scratch(lhs) {
                (
                    materialize_large_imm_into(imm_value(lhs), imm_scratch(rhs), out),
                    rhs.clone(),
                )
            } else if needs_scratch(rhs) {
                (
                    lhs.clone(),
                    materialize_large_imm_into(imm_value(rhs), imm_scratch(lhs), out),
                )
            } else {
                (lhs.clone(), rhs.clone())
            };
            // x86 cmp can't have two memory operands — relay one through a
            // scratch. The relay load reads the source before writeback, so
            // the relay register may share the SOURCE's base; it must not
            // share the DESTINATION operand's base (the relay value has to
            // still address it afterwards).
            let both_mem = matches!(
                (&lhs, &rhs),
                (MachOperand::StackSlot(_), MachOperand::StackSlot(_))
                    | (MachOperand::Mem { .. }, MachOperand::Mem { .. })
                    | (MachOperand::StackSlot(_), MachOperand::Mem { .. })
                    | (MachOperand::Mem { .. }, MachOperand::StackSlot(_))
            );
            if both_mem {
                let relay = if mem_base_is(&lhs, RAX) { RCX } else { RAX };
                let rhs_str = fmt_operand(&rhs, *size, out);
                // Relay register named at operand size (%al/%ax/%eax/%rax):
                // a `movb …, %rax` relay load is unencodable.
                let relay_name = sized_reg_name(relay, *size);
                out.emit_fmt(format_args!(
                    "    mov{} {}, %{}",
                    suffix, rhs_str, relay_name
                ));
                let lhs_str = fmt_operand(&lhs, *size, out);
                // AT&T: cmp rhs, lhs
                out.emit_fmt(format_args!(
                    "    cmp{} %{}, {}",
                    suffix, relay_name, lhs_str
                ));
            } else {
                let rhs_str = fmt_operand(&rhs, *size, out);
                let lhs_str = fmt_operand(&lhs, *size, out);
                out.emit_fmt(format_args!("    cmp{} {}, {}", suffix, rhs_str, lhs_str));
            }
        }

        MachInst::Test { lhs, rhs, size } => {
            let suffix = size.suffix();
            // Same release-sound staging discipline as Cmp (see there).
            let (lhs, rhs) = if needs_scratch(lhs) && needs_scratch(rhs) {
                stage_both_imms(lhs, rhs, out)
            } else if needs_scratch(lhs) {
                (
                    materialize_large_imm_into(imm_value(lhs), imm_scratch(rhs), out),
                    rhs.clone(),
                )
            } else if needs_scratch(rhs) {
                (
                    lhs.clone(),
                    materialize_large_imm_into(imm_value(rhs), imm_scratch(lhs), out),
                )
            } else {
                (lhs.clone(), rhs.clone())
            };
            // x86 test can't have two memory operands — relay one through a
            // scratch (destination-base-safe, see Cmp).
            let both_mem = matches!(
                (&lhs, &rhs),
                (MachOperand::StackSlot(_), MachOperand::StackSlot(_))
                    | (MachOperand::Mem { .. }, MachOperand::Mem { .. })
                    | (MachOperand::StackSlot(_), MachOperand::Mem { .. })
                    | (MachOperand::Mem { .. }, MachOperand::StackSlot(_))
            );
            if both_mem {
                let relay = if mem_base_is(&lhs, RAX) { RCX } else { RAX };
                let rhs_str = fmt_operand(&rhs, *size, out);
                let relay_name = sized_reg_name(relay, *size);
                out.emit_fmt(format_args!(
                    "    mov{} {}, %{}",
                    suffix, rhs_str, relay_name
                ));
                let lhs_str = fmt_operand(&lhs, *size, out);
                out.emit_fmt(format_args!(
                    "    test{} %{}, {}",
                    suffix, relay_name, lhs_str
                ));
            } else {
                let rhs_str = fmt_operand(&rhs, *size, out);
                let lhs_str = fmt_operand(&lhs, *size, out);
                out.emit_fmt(format_args!("    test{} {}, {}", suffix, rhs_str, lhs_str));
            }
        }

        MachInst::SetCC { cc, dst } => {
            let cc_str = cc_suffix(*cc);
            let dst_str = fmt_reg(dst, OpSize::S8);
            out.emit_fmt(format_args!("    set{} {}", cc_str, dst_str));
        }

        MachInst::Mov128 { src, dst } => {
            // The atomic 16-byte transfer: load the whole source region into
            // the pre-colored xmm0 scratch, then store it to the destination.
            // The pair is data-dependent, so overlapping source/destination
            // regions stay correct. The isel refuses this instruction when
            // the scratch is live, so the clobber is conflict-free here.
            // Under `-mno-sse2 -msse` (`!isa.simd`), `movdqu` is illegal SSE2;
            // `movups` transfers the identical 16 raw bytes using SSE1.
            let src_str = fmt_operand(src, OpSize::S64, out);
            let dst_str = fmt_operand(dst, OpSize::S64, out);
            let scratch = freg_name(XMM0_SCRATCH);
            let mv = if isa.simd { "movdqu" } else { "movups" };
            out.emit_fmt(format_args!("    {} {}, %{}", mv, src_str, scratch));
            out.emit_fmt(format_args!("    {} %{}, {}", mv, scratch, dst_str));
        }
        MachInst::Movzx {
            src,
            dst,
            from_size,
            to_size,
        } => {
            let src_str = fmt_operand(src, *from_size, out);
            // movzbl/movzwl always use 32-bit dest (implicit zero-extend to 64-bit).
            // A 32->64 zero-extension is a plain movl: writing a 32-bit
            // register zero-extends to the full 64-bit register on x86-64.
            // (The previous `_ => movzbl` fallback TRUNCATED 32-bit values to
            // 8 bits — miscompiling every U32->U64 zero-extending cast, e.g.
            // gzip's send_bits bit packing: wrong values -> corrupt output.)
            //
            // WIDTH RULE (2026-09-06, found by the extended randomized
            // corpus): the destination register of every movz* form is named
            // at 32 bits REGARDLESS of to_size — `movzbl %al, %bl` (the old
            // to_size-based naming for to_size=S8) is rejected by every
            // assembler, and the machine's zero-extension always fills the
            // full register anyway, so the 32-bit spelling is exact for
            // every to_size.
            if *from_size > *to_size {
                unreachable!(
                    "zero-extension into a narrower type ({from_size:?} -> {to_size:?}) \
                     is not a representable movzx"
                );
            }
            let (mnem, dst_width) = match from_size {
                OpSize::S8 => ("movzbl", OpSize::S32),
                OpSize::S16 => ("movzwl", OpSize::S32),
                // S32 -> wider: a 32-bit write zero-extends into the full
                // register, so the 32-bit spelling is exact.
                OpSize::S32 => ("movl", OpSize::S32),
                // S64 -> S64 is identity: a full-width move. The old table
                // emitted `movl %rax, %ebp` here — an operand-size mismatch
                // every assembler rejects. Found by the extended randomized
                // corpus (an (op, width) pair no hand-written goldens had
                // instantiated).
                OpSize::S64 => ("movq", OpSize::S64),
            };
            let dst_str = fmt_reg(dst, dst_width);
            out.emit_fmt(format_args!("    {} {}, {}", mnem, src_str, dst_str));
        }

        MachInst::Movsx {
            src,
            dst,
            from_size,
            to_size,
        } => {
            let src_str = fmt_operand(src, *from_size, out);
            // WIDTH RULE (2026-09-06, found by the extended randomized
            // corpus): the (from, to) pair must be a STRICT widening — the
            // old `_ => "movslq"` fallback emitted `movslq src, %eax`
            // (operand size mismatch) for every pair it did not enumerate,
            // and sign-extension into a narrower type is not a representable
            // operation at all. Identity (from == to) degenerates to a
            // plain move at the shared width.
            let mnem = match (from_size, to_size) {
                (OpSize::S8, OpSize::S16) => "movsbw",
                (OpSize::S8, OpSize::S32) => "movsbl",
                (OpSize::S8, OpSize::S64) => "movsbq",
                (OpSize::S16, OpSize::S32) => "movswl",
                (OpSize::S16, OpSize::S64) => "movswq",
                (OpSize::S32, OpSize::S64) => "movslq",
                (OpSize::S32, OpSize::S32) => "movl",
                (OpSize::S64, OpSize::S64) => "movq",
                (a, b) if a > b => unreachable!(
                    "sign-extension into a narrower type ({a:?} -> {b:?}) is unencodable"
                ),
                (a, a2) if a == a2 => unreachable!("unhandled identity movsx {a:?}"),
                _ => unreachable!("unhandled movsx pair {from_size:?} -> {to_size:?}"),
            };
            let dst_str = fmt_reg(dst, *to_size);
            out.emit_fmt(format_args!("    {} {}, {}", mnem, src_str, dst_str));
        }

        MachInst::Cmov { cc, src, dst, size } => {
            // THERE IS NO 8-BIT CMOV (and the isel never selects one: byte
            // selects are rejected at the gate). x86-64 CMOVcc starts at 16
            // bits; promoting an S8/S16 request to the 32-bit form writes
            // the identical low bits and zero-extends the rest, which a
            // narrow-typed value's consumers never observe. Found by the
            // extended randomized corpus.
            let size = if matches!(size, OpSize::S8 | OpSize::S16) {
                &OpSize::S32
            } else {
                size
            };
            let cc_str = cc_suffix(*cc);
            let suffix = size.suffix();
            let src_str = fmt_operand(src, *size, out);
            let dst_str = fmt_reg(dst, *size);
            out.emit_fmt(format_args!(
                "    cmov{}{} {}, {}",
                cc_str, suffix, src_str, dst_str
            ));
        }

        MachInst::Jcc { cc, target } => {
            let cc_str = cc_suffix(*cc);
            out.emit_fmt(format_args!("    j{} {}", cc_str, target));
        }

        MachInst::Jmp { target } => {
            out.emit_fmt(format_args!("    jmp {}", target));
        }

        MachInst::Label(name) => {
            out.emit_fmt(format_args!("{}:", name));
        }

        MachInst::Call { target } => {
            out.emit_fmt(format_args!("    call {}", target));
        }

        MachInst::CallTyped {
            caller_saves,
            args,
            target,
            ret,
            gp_arg_count,
            ipa_keep,
        } => {
            // Phase 1: caller-save spills (Phase 2b of the mature path,
            // typed). Same slot addressing as every other MachOperand —
            // the StackSlot formatter applies the rsp/rbp frame mode.
            for (reg, slot) in caller_saves {
                out.emit_fmt(format_args!(
                    "    movq {}, {}",
                    fmt_reg(&MachReg::Phys(*reg), OpSize::S64),
                    fmt_operand(&MachOperand::StackSlot(*slot), OpSize::S64, out)
                ));
            }
            // Phase 2: argument moves in the lowering's execution order.
            // Immediate-width contract: 0 → xorl (3 bytes, full-register
            // zero, the GCC/Clang/ICC form); inside the sign-extended imm32
            // window → the regular mov; outside it → movabsq into the
            // destination register itself. A 64-bit constant cannot be
            // named by an inline mov operand (GAS: "operand type mismatch")
            // and truncating it would be a silent miscompile — staging it
            // through the destination register is both he shortest and the
            // only sound form. The move reads nothing, so it is a pure
            // writer in the lowering's topological order: every move that
            // reads this argument register executes before it.
            for m in args {
                match &m.src {
                    // Zero immediate: `xorl` zeroes the full register
                    // (32-bit destination zero-extends) in 3 bytes vs 7
                    // for `movq $0` — the GCC/Clang/ICC form.
                    MachOperand::Imm(0) => {
                        let r = fmt_reg(&MachReg::Phys(m.dst_reg), OpSize::S32);
                        out.emit_fmt(format_args!("    xorl {}, {}", r, r));
                    }
                    MachOperand::Imm(v) if *v < i32::MIN as i64 || *v > i32::MAX as i64 => {
                        out.emit_fmt(format_args!("    movabsq ${}, %{}", v, reg_name(m.dst_reg)));
                    }
                    _ => out.emit_fmt(format_args!(
                        "    mov{} {}, {}",
                        m.size.suffix(),
                        fmt_operand(&m.src, m.size, out),
                        fmt_reg(&MachReg::Phys(m.dst_reg), m.size)
                    )),
                }
            }
            // Phase 3: the call itself.
            match target {
                CallTarget::Direct(sym) => out.emit_fmt(format_args!("    call {}", sym)),
                CallTarget::Indirect(reg) => {
                    out.emit_fmt(format_args!("    call *%{}", reg_name(*reg)))
                }
            }
            // Same markers, same order, as emit_call_instruction_impl: the
            // GP oracle scans a tight window after the call text, so they
            // precede the return move. The typed subset is non-variadic (no
            // `# LCCC_VA_CALL`), never a static-chain call, and passes no
            // floating-point argument.
            if let Some(n) = gp_arg_count {
                out.emit_fmt(format_args!("    # LCCC_CALL_ARGS {}", (*n).min(6)));
                out.emit("    # LCCC_CALL_FP 0");
            }
            if *ipa_keep != 0 {
                out.emit_fmt(format_args!("    # LCCC_IPA_KEEP {:#06x}", ipa_keep));
            }
            // Phase 4: return home.
            if let Some(r) = ret {
                out.emit_fmt(format_args!(
                    "    mov{} %{}, {}",
                    r.size.suffix(),
                    sized_reg_name(RAX, r.size),
                    fmt_operand(&r.dst, r.size, out)
                ));
            }
            // Phase 5: caller-save restores.
            for (reg, slot) in caller_saves.iter().rev() {
                out.emit_fmt(format_args!(
                    "    movq {}, {}",
                    fmt_operand(&MachOperand::StackSlot(*slot), OpSize::S64, out),
                    fmt_reg(&MachReg::Phys(*reg), OpSize::S64)
                ));
            }
        }

        MachInst::LeaSym { sym, dst } => {
            // Always 64-bit: an address.
            out.emit_fmt(format_args!(
                "    leaq {}(%rip), {}",
                sym,
                fmt_reg(dst, OpSize::S64)
            ));
        }

        MachInst::LeaSlot { slot, dst } => {
            // The address of a frame slot, in the emitter's frame mode — the
            // same addressing every StackSlot operand formatting applies, so
            // rsp-mode functions stay self-consistent. `LeaSlot` is also the
            // one MachInst that can name a slot no anchor reaches, because it
            // owns a destination register: `movq $disp, %dst` + `leaq
            // (%base,%dst), %dst` forms the address with no scratch register
            // (`lea` is defined not to write flags, so the pair is
            // flag-neutral for a pending fused-Cmp handshake).
            match out.slot_operand_parts_opt(*slot) {
                Some((disp, base)) => out.emit_fmt(format_args!(
                    "    leaq {}{}, {}",
                    disp,
                    base.spelling(),
                    fmt_reg(dst, OpSize::S64)
                )),
                None => {
                    // A slot no anchor can name is materialised here, and the
                    // materialised form takes the displacement the anchor would
                    // have used, unfiltered: `movq $disp, %reg` has no imm32
                    // limit, which is the whole reason this arm exists.
                    //
                    // The sum cannot overflow i64: it is the slot's distance
                    // from the live `%rsp`, and both endpoints are inside one
                    // process's stack, which is far below isize::MAX. So the
                    // plain add is exact and the invariant is stated rather
                    // than paid for -- a checked add plus `expect` on this path
                    // would be a contract check masquerading as error handling.
                    let disp = if out.use_rsp_addressing {
                        debug_assert!(out.rsp_frame_size.checked_add(*slot).is_some());
                        out.rsp_frame_size + *slot
                    } else {
                        *slot
                    };
                    let base = if out.use_rsp_addressing { "rsp" } else { "rbp" };
                    let d = fmt_reg(dst, OpSize::S64);
                    out.emit_fmt(format_args!("    movq ${}, {}", disp, d));
                    out.emit_fmt(format_args!("    leaq (%{},{}), {}", base, d, d));
                }
            }
        }

        MachInst::Ret => {
            out.emit("    ret");
        }

        MachInst::Raw(text) => {
            out.emit(text);
        }
    }
}

/// Emit a sequence of allocated MachInsts as AT&T assembly.
pub fn emit_machinsts(insts: &[MachInst], out: &mut AsmOutput) {
    emit_machinsts_with_tune(
        insts,
        out,
        &crate::backend::x86::cpu_model::active(),
        crate::backend::x86::cpu_model::div64_bypass_killed(),
    );
}

/// [`emit_machinsts`] with the tuning row and kill switch passed in (see
/// [`emit_machinst_with_tune`]).
pub fn emit_machinsts_with_tune(
    insts: &[MachInst],
    out: &mut AsmOutput,
    tune: &crate::backend::x86::cpu_model::X86Tune,
    div64_bypass_killed: bool,
) {
    let bypass_div64 =
        crate::backend::x86::cpu_model::bypass_div64_enabled_for(tune, div64_bypass_killed);
    // Loop-header alignment is NOT done here. MachInst windows are
    // straight-line sequences flushed before calls and at block ends, and
    // `MachInst::Label` is never constructed by any lowering, so the
    // backward-branch scan this function used to run could never fire.
    // Loop alignment is owned by `passes::loop_align`, which decides on the
    // final block layout (hotness-gated, flag-controlled, GAS max-skip
    // aware) and is consumed by the block-label emitter in generation.rs.
    let apx = super::isel::apx_enabled();
    let mut i = 0;
    while i < insts.len() {
        // `shl $k, %base; add $disp, %base; mov %base, %dst` is one LEA
        // when the shifted home dies here and the final flags are dead. This
        // is a strict three-instruction window; no intervening instruction is
        // skipped and the displaced source register is not live afterward.
        if i + 2 < insts.len()
            && try_emit_shift_add_mov_lea(
                &insts[i],
                &insts[i + 1],
                &insts[i + 2],
                &insts[i + 3..],
                out,
            )
        {
            i += 3;
            continue;
        }
        if i + 1 < insts.len()
            && try_emit_shift_add_lea(&insts[i], &insts[i + 1], &insts[i + 2..], out)
        {
            i += 2;
            continue;
        }
        // 64/32-bit `mov %src1, %dst; add %src, %dst` → LEA. One µop, no
        // flags, 4 bytes vs NDD EVEX 6 or mov+add 6. Legal on every x86-64
        // (the 14700KF default path included) — dest ≠ src1 is the only
        // shape LEA wins, and isel already prefers two-address ADD when
        // dest coalesced with the base.
        if i + 1 < insts.len() && try_emit_lea_add_pair(&insts[i], &insts[i + 1], out) {
            i += 2;
            continue;
        }
        if apx
            && i + 1 < insts.len()
            && try_emit_ndd_pair(&insts[i], &insts[i + 1], &insts[i + 2..], out)
        {
            i += 2;
            continue;
        }
        // `xorl %edx,%edx` / `cqto` immediately before a width-bypassed 64-bit
        // divide is dead: the guard overwrites %rdx and the slow path redoes
        // the set-up itself (see the `MachInst::Div` arm).
        if matches!(
            insts[i],
            MachInst::XorRdx | MachInst::Cqto { size: OpSize::S64 }
        ) && matches!(
            insts.get(i + 1),
            Some(MachInst::Div {
                size: OpSize::S64,
                ..
            })
        ) && bypass_div64
        {
            i += 1;
            continue;
        }
        emit_machinst_with_tune(&insts[i], out, tune, div64_bypass_killed);
        i += 1;
    }
}

/// True when a later MachInst can still consume EFLAGS produced here.
/// Flag-neutral instructions are skipped. A flag writer kills the old value,
/// except a zero-count shift/rotate, which preserves it. Unknown Raw text and
/// register-count shifts fail closed because they may read/preserve EFLAGS.
fn flags_live_after(rest: &[MachInst]) -> bool {
    for inst in rest {
        match inst {
            MachInst::Cmov { .. } | MachInst::SetCC { .. } | MachInst::Jcc { .. } => return true,
            MachInst::Alu { .. }
            | MachInst::Imul3 { .. }
            | MachInst::Neg { .. }
            | MachInst::Cmp { .. }
            | MachInst::Test { .. }
            | MachInst::Div { .. }
            | MachInst::XorRdx
            | MachInst::Call { .. }
            | MachInst::CallTyped { .. } => return false,
            MachInst::Shift {
                op, amount, size, ..
            } => {
                let MachOperand::Imm(amount) = amount else {
                    return true;
                };
                let count_mask = if *size == OpSize::S64 { 0x3f } else { 0x1f };
                let count = (*amount as u64) & count_mask;
                let width_bits = match *size {
                    OpSize::S8 => 8,
                    OpSize::S16 => 16,
                    OpSize::S32 => 32,
                    OpSize::S64 => 64,
                };
                let effective = match op {
                    ShiftOp::Rol | ShiftOp::Ror => count % width_bits,
                    _ => count,
                };
                if effective == 0 {
                    return true;
                }
                return false;
            }
            MachInst::Raw(_) => return true,
            // `not` and `cqto` (like moves, LEAs, and BMI2 shifts) preserve
            // flags; continue looking for a later consumer or writer.
            _ => {}
        }
    }
    false
}

/// Fuse `shl $k, %base; add $disp, %base` into an indexed LEA in the same
/// destination home. The final Add flags must be dead; unlike the three-op
/// form this preserves the shifted home for later uses.
fn try_emit_shift_add_lea(
    shift: &MachInst,
    add: &MachInst,
    rest: &[MachInst],
    out: &mut AsmOutput,
) -> bool {
    let MachInst::Shift {
        op: ShiftOp::Shl,
        amount: MachOperand::Imm(amount),
        dst: base,
        size,
    } = shift
    else {
        return false;
    };
    let MachInst::Alu {
        op: AluOp::Add,
        src: MachOperand::Imm(offset),
        dst,
        size: add_size,
    } = add
    else {
        return false;
    };
    if !matches!(*size, OpSize::S32 | OpSize::S64)
        || add_size != size
        || dst != base
        || !(0..=3).contains(amount)
        || *offset < i32::MIN as i64
        || *offset > i32::MAX as i64
        || flags_live_after(rest)
    {
        return false;
    }
    let MachReg::Phys(_) = base else {
        return false;
    };
    let scale = 1u8 << (*amount as u32);
    let (mnem, dst_size) = if *size == OpSize::S32 {
        ("leal", OpSize::S32)
    } else {
        ("leaq", OpSize::S64)
    };
    let base_name = fmt_reg(base, OpSize::S64);
    let dst_name = fmt_reg(dst, dst_size);
    out.emit_fmt(format_args!(
        "    {mnem} {offset}(, {base_name}, {scale}), {dst_name}"
    ));
    true
}

/// Fuse a dead `shl; add-imm; mov` chain into an indexed LEA.
///
/// The LEA writes the final move destination directly. This is sound only
/// when the shifted home has no later read (a pure later overwrite is safe)
/// and no consumer observes the Add flags.
fn try_emit_shift_add_mov_lea(
    shift: &MachInst,
    add: &MachInst,
    mov: &MachInst,
    rest: &[MachInst],
    out: &mut AsmOutput,
) -> bool {
    let MachInst::Shift {
        op: ShiftOp::Shl,
        amount: MachOperand::Imm(amount),
        dst: base,
        size,
    } = shift
    else {
        return false;
    };
    let MachInst::Alu {
        op: AluOp::Add,
        src: MachOperand::Imm(offset),
        dst: add_dst,
        size: add_size,
    } = add
    else {
        return false;
    };
    let MachInst::Mov {
        src: MachOperand::Reg(mov_src),
        dst: MachOperand::Reg(dst),
        size: mov_size,
    } = mov
    else {
        return false;
    };
    if !matches!(*size, OpSize::S32 | OpSize::S64)
        || add_size != size
        || mov_size != size
        || add_dst != base
        || mov_src != base
        || !(0..=3).contains(amount)
        || *offset < i32::MIN as i64
        || *offset > i32::MAX as i64
        || flags_live_after(rest)
    {
        return false;
    }
    let MachReg::Phys(base_phys) = base else {
        return false;
    };
    if rest
        .iter()
        .any(|inst| super::machinst_alloc::reads_phys_regs(inst).contains(&base_phys.0))
    {
        return false;
    }
    let scale = 1u8 << (*amount as u32);
    let (mnem, dst_size) = if *size == OpSize::S32 {
        ("leal", OpSize::S32)
    } else {
        ("leaq", OpSize::S64)
    };
    let base_name = fmt_reg(base, OpSize::S64);
    let dst_name = fmt_reg(dst, dst_size);
    out.emit_fmt(format_args!(
        "    {mnem} {offset}(, {base_name}, {scale}), {dst_name}"
    ));
    true
}

/// Fuse `mov %src1, %dst; add %src, %dst` into `lea (src1, src), dst`.
fn try_emit_lea_add_pair(a: &MachInst, b: &MachInst, out: &mut AsmOutput) -> bool {
    let MachInst::Mov {
        src: MachOperand::Reg(src1),
        dst: MachOperand::Reg(dst_m),
        size: sz_mov,
    } = a
    else {
        return false;
    };
    let MachInst::Alu {
        op: AluOp::Add,
        src,
        dst,
        size: sz_alu,
    } = b
    else {
        return false;
    };
    if !matches!(*sz_alu, OpSize::S32 | OpSize::S64)
        || sz_mov != sz_alu
        || dst_m != dst
        || src1 == dst
    {
        return false;
    }
    if matches!(src, MachOperand::Reg(r) if r == dst) {
        return false;
    }
    let suffix = sz_alu.suffix();
    let dst_str = fmt_reg(dst, *sz_alu);
    let base = fmt_reg(src1, OpSize::S64);
    match src {
        MachOperand::Reg(idx) => {
            let index = fmt_reg(idx, OpSize::S64);
            out.emit_fmt(format_args!("    lea{suffix} ({base}, {index}), {dst_str}"));
            true
        }
        MachOperand::Imm(v) if *v >= i32::MIN as i64 && *v <= i32::MAX as i64 => {
            out.emit_fmt(format_args!("    lea{suffix} {v}({base}), {dst_str}"));
            true
        }
        _ => false,
    }
}

/// Fuse `mov %src1, %dst; op %src, %dst` into APX NDD `op %src, %src1, %dst`
/// when dest ≠ src1. Off unless `-mapx` (the encodings are #UD otherwise).
/// `{nf}` is set when no later insn in this window reads the flags — NDD is
/// already EVEX, so the NF bit is free and skips the APX flag-merge uop.
/// Returns true if both instructions were consumed.
fn try_emit_ndd_pair(a: &MachInst, b: &MachInst, rest: &[MachInst], out: &mut AsmOutput) -> bool {
    let MachInst::Mov {
        src: MachOperand::Reg(src1),
        dst: MachOperand::Reg(dst_m),
        size: sz_mov,
    } = a
    else {
        return false;
    };
    let MachInst::Alu {
        op,
        src,
        dst,
        size: sz_alu,
    } = b
    else {
        return false;
    };
    if sz_mov != sz_alu || dst_m != dst || src1 == dst {
        return false;
    }
    // Dest holding the ALU source is the two-address hazard; the isel
    // already swapped commutative ops, so refuse rather than emit
    // `op %dst, %src1, %dst`.
    if matches!(src, MachOperand::Reg(r) if r == dst) {
        return false;
    }
    // Wide immediates cannot be an ALU operand; leave the pair to the
    // existing scratch-staging path.
    if let MachOperand::Imm(v) = src {
        if *v < i32::MIN as i64 || *v > i32::MAX as i64 {
            return false;
        }
    }
    let mnem = alu_mnemonic(*op);
    let suffix = sz_alu.suffix();
    let src_str = fmt_operand(src, *sz_alu, out);
    let src1_str = fmt_reg(src1, *sz_alu);
    let dst_str = fmt_reg(dst, *sz_alu);
    let nf = if flags_live_after(rest) { "" } else { "{nf} " };
    out.emit_fmt(format_args!(
        "    {nf}{mnem}{suffix} {src_str}, {src1_str}, {dst_str}"
    ));
    true
}
