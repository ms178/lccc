//! X86Codegen: integer/float arithmetic, unary ops, binop, copy.

use super::emit::{X86Codegen, is_xmm_reg, phys_reg_name, shift_mnemonic};
use crate::backend::regalloc::PhysReg;
use crate::backend::traits::ArchCodegen;
use crate::common::types::IrType;
use crate::ir::intrinsics::CarryOp;
use crate::ir::reexports::{
    BlockId, Instruction, IrBinOp, IrCmpOp, IrConst, IrFunction, IrUnaryOp, Operand, Value,
};

/// Where a full adder finds its carry in ([`X86Codegen::emit_carry_impl`]).
enum CarryIn {
    /// Constant 0: a plain `add` or `sub`.
    Clear,
    /// Constant 1: `stc`.
    Set,
    /// Bit 0 of a register home.
    Reg(PhysReg),
    /// Bit 0 of the stack slot at this frame offset.
    Slot(i64),
    /// To be fetched into `%rcx` by the general loader.
    Staged,
}

/// Where a full adder finds its second operand.
enum Addend {
    /// What `adc` takes as an immediate.
    Immediate(i32),
    /// A register home.
    Reg(PhysReg),
    /// A constant of more than 32 bits: `movabs` into `%rcx`.
    Wide(i64),
    /// To be fetched into `%rcx` by the general loader.
    Staged,
}

impl X86Codegen {
    // ---- Unary ----

    pub(super) fn emit_float_neg_impl(&mut self, ty: IrType) {
        // The value lives in the GPR accumulator as its IEEE-754 bit pattern,
        // so the sign is a single bit flip — no GPR<->XMM domain crossings and
        // no movabsq-to-xmm shuttle. F32: bit 31 of %eax (xorl zero-extends).
        // F64: bit 63 of %rax; xorq has no imm64 form, so the mask is moved
        // through %rcx (the secondary scratch) first.
        if ty == IrType::F32 {
            self.state.emit("    xorl $0x80000000, %eax");
        } else {
            self.state.emit("    movabsq $-9223372036854775808, %rcx");
            self.state.emit("    xorq %rcx, %rax");
            self.state.reg_cache.invalidate_sec();
        }
    }

    pub(super) fn emit_int_neg_impl(&mut self, ty: IrType) {
        // Width-correct: 32-bit forms zero-extend the upper half (the SysV
        // i32-home invariant); negq on a zero-extended U32 would produce
        // 0xFFFFFFFF00000001 instead of 1.
        match ty {
            IrType::I8 | IrType::U8 => self.state.emit("    negb %al"),
            IrType::I16 | IrType::U16 => self.state.emit("    negw %ax"),
            IrType::I32 | IrType::U32 => self.state.emit("    negl %eax"),
            _ => self.state.emit("    negq %rax"),
        }
    }

    pub(super) fn emit_int_not_impl(&mut self, ty: IrType) {
        match ty {
            IrType::I8 | IrType::U8 => self.state.emit("    notb %al"),
            IrType::I16 | IrType::U16 => self.state.emit("    notw %ax"),
            IrType::I32 | IrType::U32 => self.state.emit("    notl %eax"),
            _ => self.state.emit("    notq %rax"),
        }
    }

    pub(super) fn emit_and_not_impl(
        &mut self,
        not_src: &Operand,
        other: &Operand,
        dest: &Value,
        ty: IrType,
        direct_return: bool,
    ) {
        let narrow = matches!(ty, IrType::I32 | IrType::U32);
        let suffix = if narrow { "l" } else { "q" };
        // Fresh-home read: the register must hold the operand's value NOW.
        // Reading unconditionally consumed whatever clobbering write (earlier
        // staging, an in-place compute, a MachInst window) last left in the
        // home — the free_area_init_node class, here reachable through every
        // Not+And consumer once BMI is enabled. `fresh_home_of` applies the
        // same composed freshness law as every other staging site (mark bits
        // narrowed by the exact write-state dataflow).
        let fresh_reg_of = |this: &Self, operand: &Operand| -> Option<String> {
            let Operand::Value(value) = operand else {
                return None;
            };
            let reg = this.fresh_home_of(value.0)?;
            if super::emit::is_xmm_reg(reg) || this.state.is_alloca(value.0) {
                return None;
            }
            Some(if narrow {
                super::emit::phys_reg_name_32(reg).to_string()
            } else {
                super::emit::phys_reg_name(reg).to_string()
            })
        };
        // The non-negated source, resolved in preference order:
        //   1. MEMORY-FORM FOLD (BMI `andn r/m, reg, reg`): no fresh home but
        //      a sound direct slot image — one instruction instead of
        //      load-then-andn, no rcx staging dependency (kernel linux_find_bit:
        //      5 -> 4 insns per scanned word). The image is sound exactly when
        //      the slot is SSA-stable (written at the definition, never aliased
        //      while the value is live — the stack-slot contract) and wide
        //      enough for the instruction width (slot_fits_width: a 4-byte
        //      small slot must not feed a 64-bit andn — it would read 4 bytes
        //      of the neighboring slot into the high half).
        //   2. Fresh home register.
        //   3. Stage through rcx (last resort).
        enum OtherSrc {
            Mem(String),
            Reg(String),
        }
        let other_src: OtherSrc = match other {
            Operand::Value(v) if fresh_reg_of(self, other).is_none() => {
                let width_ok = || {
                    super::emit::slot_fits_width(
                        &self.state,
                        v.0,
                        if narrow {
                            super::machinst::OpSize::S32
                        } else {
                            super::machinst::OpSize::S64
                        },
                    )
                };
                match self.state.resolve_slot_addr(v.0) {
                    Some(crate::backend::state::SlotAddr::Direct(slot)) if width_ok() => {
                        OtherSrc::Mem(self.slot_ref(slot.0))
                    }
                    _ => {
                        self.operand_to_rcx(other);
                        OtherSrc::Reg(if narrow { "ecx".into() } else { "rcx".into() })
                    }
                }
            }
            _ => match fresh_reg_of(self, other) {
                Some(name) => OtherSrc::Reg(name),
                None => {
                    self.operand_to_rcx(other);
                    OtherSrc::Reg(if narrow { "ecx".into() } else { "rcx".into() })
                }
            },
        };
        let not_name = match fresh_reg_of(self, not_src) {
            Some(name) => name,
            None => {
                if narrow {
                    self.operand_to_eax(not_src);
                } else {
                    self.operand_to_rax(not_src);
                }
                if narrow { "eax".into() } else { "rax".into() }
            }
        };
        // The not_src staging cannot invalidate `other_src`: the memory form
        // is rbp/rsp-addressed, and register homes never alias rax/rcx (they
        // are not allocatable), so the freshness computed above still holds.
        match (direct_return, other_src) {
            (true, OtherSrc::Reg(other_name)) => {
                self.state.emit_fmt(format_args!(
                    "    andn{} %{}, %{}, %{}",
                    suffix,
                    other_name,
                    not_name,
                    if narrow { "eax" } else { "rax" }
                ));
                self.state.park_acc(dest.0, false);
            }
            (true, OtherSrc::Mem(mem)) => {
                self.state.emit_fmt(format_args!(
                    "    andn{} {}, %{}, %{}",
                    suffix,
                    mem,
                    not_name,
                    if narrow { "eax" } else { "rax" }
                ));
                self.state.park_acc(dest.0, false);
            }
            (false, OtherSrc::Reg(other_name)) => {
                if let Some(reg) = self.dest_reg(dest).filter(|r| !super::emit::is_xmm_reg(*r)) {
                    let name = if narrow {
                        super::emit::phys_reg_name_32(reg)
                    } else {
                        super::emit::phys_reg_name(reg)
                    };
                    self.state.emit_fmt(format_args!(
                        "    andn{} %{}, %{}, %{}",
                        suffix, other_name, not_name, name
                    ));
                    self.state.reg_cache.invalidate_acc();
                } else {
                    self.state.emit_fmt(format_args!(
                        "    andn{} %{}, %{}, %{}",
                        suffix,
                        other_name,
                        not_name,
                        if narrow { "eax" } else { "rax" }
                    ));
                    self.store_rax_to(dest);
                }
            }
            (false, OtherSrc::Mem(mem)) => {
                if let Some(reg) = self.dest_reg(dest).filter(|r| !super::emit::is_xmm_reg(*r)) {
                    let name = if narrow {
                        super::emit::phys_reg_name_32(reg)
                    } else {
                        super::emit::phys_reg_name(reg)
                    };
                    self.state.emit_fmt(format_args!(
                        "    andn{} {}, %{}, %{}",
                        suffix, mem, not_name, name
                    ));
                    self.state.reg_cache.invalidate_acc();
                } else {
                    self.state.emit_fmt(format_args!(
                        "    andn{} {}, %{}, %{}",
                        suffix,
                        mem,
                        not_name,
                        if narrow { "eax" } else { "rax" }
                    ));
                    self.store_rax_to(dest);
                }
            }
        }
    }

    /// 32-bit leading-zero count of %eax without LZCNT: 31 - BSR(x), with
    /// the IR's Clz(0) == 32 (a defined result; constant folding agrees).
    /// This is the accumulator-only fallback. Register-allocated operands
    /// take `emit_zero_defined_scan_direct`, which preloads 63 into a
    /// distinct destination so the zero source passes it through, branch
    /// free. Here the operand and the result share %eax and no scratch is
    /// free, so the zero case is a branch. The branch-free scratch-less form
    /// (`movl; lea 1(%rax,%rax); bsrq; neg; add $32`) puts five dependent
    /// instructions on every input's critical path; the nonzero path here is
    /// `test; jnz; bsr; xor` with the jump well predicted, so it is kept.
    fn emit_clz32_rax_baseline(&mut self) {
        // `bsr` leaves its destination untouched when its source is zero --
        // the same architectural guarantee `emit_ctz32_rax_baseline` leans on
        // for `bsf`, and what Clang emits for a `clz` that must answer 32 at
        // zero (`mov $63; bsr; xor $31`).  Preloading the result with 63 makes
        // the zero case come out of the same `xor $31` as every other input
        // (63 ^ 31 == 32), so the branch arm this used to carry -- test, jnz,
        // mov $32, jmp -- is gone: four instructions, none of them a branch,
        // where the old form was six with a taken jump.
        //
        // The sentinel has to reach %eax before `bsr` reads the operand, so the
        // operand is staged in %rcx; the dead-scratch peephole removes the
        // bracketing pair whenever nothing live holds that register.
        self.state.emit("    pushq %rcx");
        self.state.emit("    movl %eax, %ecx");
        self.state.emit("    movl $63, %eax");
        self.state.emit("    bsrl %ecx, %eax");
        self.state.emit("    xorl $31, %eax");
        self.state.emit("    popq %rcx");
    }

    /// 32-bit trailing-zero count of %eax without BMI1, defined at zero.
    /// The narrow forms' stop bit, one lane up: with bit 32 set the 64-bit
    /// scan never sees zero, a zero operand yields 32, and whatever sits in
    /// bits 33..63 can never be the lowest set bit, so no zero-extension is
    /// needed. Two instructions, no branch and no scratch register (GCC:
    /// `xor; mov $32; rep bsf; test; cmove`, which needs a second register
    /// the accumulator path does not have free).
    ///
    /// The scan is spelled `tzcnt` (bytes F3 0F BC, i.e. `rep bsf`): the
    /// stop bit proves the operand nonzero, and on that domain BSF and
    /// TZCNT return the same index. CPUs without BMI1 ignore the F3 prefix
    /// and execute BSF; AMD Zen 1-3 run BSF as 6-8 macro-ops where TZCNT
    /// is 2, so the one spelling is optimal everywhere (GCC emits the same
    /// bytes, spelled `rep bsf`, at plain -O2). BSR never gets this
    /// treatment: F3 0F BD is LZCNT, which computes a different function
    /// than BSR, not a faster spelling of it.
    fn emit_ctz32_rax_baseline(&mut self) {
        self.state.emit("    btsq $32, %rax");
        self.state.emit("    tzcntq %rax, %rax");
    }

    pub(super) fn emit_int_clz_impl(&mut self, ty: IrType) {
        if self.lzcnt_enabled {
            match ty {
                IrType::I8 | IrType::U8 => {
                    // clz8(x) = lzcnt32(zext(x)) - 24.
                    self.state.emit("    movzbl %al, %eax");
                    self.state.emit("    lzcntl %eax, %eax");
                    self.state.emit("    subl $24, %eax");
                }
                IrType::I16 | IrType::U16 => {
                    self.state.emit("    movzwl %ax, %eax");
                    self.state.emit("    lzcntl %eax, %eax");
                    self.state.emit("    subl $16, %eax");
                }
                IrType::I32 | IrType::U32 => self.state.emit("    lzcntl %eax, %eax"),
                _ => self.state.emit("    lzcntq %rax, %rax"),
            }
            return;
        }
        // Baseline x86-64 has no LZCNT: the F3 0F BD encoding decodes as BSR
        // on CPUs without ABM and silently yields the MSB *index* instead of
        // the leading-zero *count* (bit-flipped result, no fault). This
        // corrupted the preboot ZSTD decoder's FSE/Huffman table builds when
        // an lccc-built kernel booted on QEMU's default qemu64 TCG CPU.
        match ty {
            IrType::I8 | IrType::U8 => {
                self.state.emit("    movzbl %al, %eax");
                self.emit_clz32_rax_baseline();
                self.state.emit("    subl $24, %eax");
            }
            IrType::I16 | IrType::U16 => {
                self.state.emit("    movzwl %ax, %eax");
                self.emit_clz32_rax_baseline();
                self.state.emit("    subl $16, %eax");
            }
            IrType::I32 | IrType::U32 => self.emit_clz32_rax_baseline(),
            _ => {
                // The same sentinel, one width up: 127 ^ 63 == 64.
                self.state.emit("    pushq %rcx");
                self.state.emit("    movq %rax, %rcx");
                self.state.emit("    movl $127, %eax");
                self.state.emit("    bsrq %rcx, %rax");
                self.state.emit("    xorl $63, %eax");
                self.state.emit("    popq %rcx");
            }
        }
    }

    /// CLZ for a value proven nonzero by the frontend or CVP. Unlike the
    /// defined-zero IR operation, baseline x86 needs only BSR+XOR.
    pub(super) fn emit_int_clz_nonzero_impl(&mut self, ty: IrType) {
        if self.lzcnt_enabled {
            self.emit_int_clz_impl(ty);
            return;
        }
        match ty {
            IrType::I8 | IrType::U8 => {
                self.state.emit("    movzbl %al, %eax");
                self.state.emit("    bsrl %eax, %eax");
                self.state.emit("    xorl $31, %eax");
                self.state.emit("    subl $24, %eax");
            }
            IrType::I16 | IrType::U16 => {
                self.state.emit("    movzwl %ax, %eax");
                self.state.emit("    bsrl %eax, %eax");
                self.state.emit("    xorl $31, %eax");
                self.state.emit("    subl $16, %eax");
            }
            IrType::I32 | IrType::U32 => {
                self.state.emit("    bsrl %eax, %eax");
                self.state.emit("    xorl $31, %eax");
            }
            _ => {
                self.state.emit("    bsrq %rax, %rax");
                self.state.emit("    xorq $63, %rax");
            }
        }
    }

    /// Ctz with the IR's defined-zero semantics: `Ctz(0)` is the operand
    /// width (`src/ir/ops.rs`). TZCNT's defined-zero result is a BMI1
    /// guarantee (GCC gates it on `-mbmi`, not `-mlzcnt`): on LZCNT-only
    /// CPUs (AMD K10, Bobcat, Jaguar) F3 0F BC decodes as BSF and leaves
    /// Ctz(0) undefined, so a 64-bit baseline scan that can see zero still
    /// needs its explicit zero arm.
    ///
    /// Narrow widths OR a stop bit just above the operand (bit 8 or 16):
    /// the scanned value is then never zero, so a zero operand yields the
    /// width, the baseline needs no zero branch, and no zero-extension is
    /// needed -- garbage above the stop bit can never be the lowest set bit.
    /// Every scan whose operand is proven nonzero -- by the stop bit here,
    /// or by the `jnz` guard in the 64-bit fallback -- is spelled `tzcnt`
    /// regardless of `bmi1_enabled`: see `emit_ctz32_rax_baseline` for the
    /// F3-prefix argument.
    pub(super) fn emit_int_ctz_impl(&mut self, ty: IrType) {
        match ty {
            IrType::I8 | IrType::U8 => {
                self.state.emit("    orl $256, %eax");
                self.state.emit("    tzcntl %eax, %eax");
            }
            IrType::I16 | IrType::U16 => {
                self.state.emit("    orl $65536, %eax");
                self.state.emit("    tzcntl %eax, %eax");
            }
            IrType::I32 | IrType::U32 if self.bmi1_enabled => {
                self.state.emit("    tzcntl %eax, %eax")
            }
            IrType::I32 | IrType::U32 => self.emit_ctz32_rax_baseline(),
            _ if self.bmi1_enabled => self.state.emit("    tzcntq %rax, %rax"),
            _ => {
                let nz = self.state.fresh_label("ctz_nz");
                let done = self.state.fresh_label("ctz_done");
                self.state.emit("    testq %rax, %rax");
                self.state.out.emit_jcc_label("    jnz", &nz);
                self.state.emit("    movl $64, %eax");
                self.state.out.emit_jmp_label(&done);
                self.state.out.emit_named_label(&nz);
                self.state.emit("    tzcntq %rax, %rax");
                self.state.out.emit_named_label(&done);
            }
        }
    }

    /// CTZ for a value proven nonzero by the frontend or CVP. On that domain
    /// BSF and TZCNT return the same index, so the scan needs no
    /// test/branch/fallback and is always spelled `tzcnt` (F3 0F BC =
    /// `rep bsf`; pre-BMI1 CPUs ignore the prefix and execute BSF, so
    /// `bmi1_enabled` cannot change the result -- only how fast AMD runs
    /// it: Zen 1-3 execute BSF as 6 macro-ops with latency 3, TZCNT as 2
    /// with latency 2; Intel runs both as 1 uop). A narrow operand's lowest
    /// set bit lies in its low lane, so bits above it never matter and no
    /// zero-extension is emitted.
    pub(super) fn emit_int_ctz_nonzero_impl(&mut self, ty: IrType) {
        let narrow_or_32 = matches!(
            ty,
            IrType::I8 | IrType::U8 | IrType::I16 | IrType::U16 | IrType::I32 | IrType::U32
        );
        self.state.emit(if narrow_or_32 {
            "    tzcntl %eax, %eax"
        } else {
            "    tzcntq %rax, %rax"
        });
    }

    pub(super) fn emit_int_bswap_impl(&mut self, ty: IrType) {
        match ty {
            // Byte-swap of a single byte is the identity.
            IrType::I8 | IrType::U8 => {}
            IrType::I16 | IrType::U16 => self.state.emit("    rolw $8, %ax"),
            IrType::I32 | IrType::U32 => self.state.emit("    bswapl %eax"),
            _ => self.state.emit("    bswapq %rax"),
        }
    }

    pub(super) fn emit_int_popcount_impl(&mut self, ty: IrType) {
        let narrow = matches!(ty, IrType::I8 | IrType::U8 | IrType::I16 | IrType::U16);
        if narrow {
            match ty {
                IrType::I8 | IrType::U8 => self.state.emit("    movzbl %al, %eax"),
                _ => self.state.emit("    movzwl %ax, %eax"),
            }
        }
        if self.popcnt_enabled {
            if narrow {
                self.state.emit("    popcntl %eax, %eax");
            } else if matches!(ty, IrType::I32 | IrType::U32) {
                self.state.emit("    popcntl %eax, %eax");
            } else {
                self.state.emit("    popcntq %rax, %rax");
            }
            return;
        }
        // A byte holds at most eight bits, and a sound count of eight bits
        // needs neither a 24-bit scan nor a scratch register: `x * 0x08040201`
        // spreads the eight bits into separate nibbles (three bits of shift,
        // so `>> 3` aligns them), `& 0x11111111` isolates one bit per nibble,
        // and the second multiplier sums the eight nibbles into the top nibble.
        // Five instructions, exact for every byte (clang's shape).  The
        // operand is already zero-extended by the mask above, so the whole
        // 32-bit SWAR -- including its push/pop of %rcx -- is skipped.
        if matches!(ty, IrType::I8 | IrType::U8) {
            self.state.emit("    imull $0x08040201, %eax, %eax");
            self.state.emit("    shrl $3, %eax");
            self.state.emit("    andl $0x11111111, %eax");
            self.state.emit("    imull $0x11111111, %eax, %eax");
            self.state.emit("    shrl $28, %eax");
            return;
        }
        // POPCNT (0F B8) is #UD on pre-Nehalem/Barcelona x86-64 — it is a
        // v2 feature, not v1. Baseline fallback: the classic O(1) SWAR
        // Hamming-weight sequence (the same code GCC emits for `__builtin_
        // popcount` on a baseline target), replacing the previous per-bit
        // `shr/adc` loop that iterated once per set bit (up to 64 trips —
        // the largest single benchmark gap on this compiler, ~3.85x on the
        // bitops kernel).
        //
        // The SWAR form is straight-line and data-independent, so it costs
        // ~1 round trip regardless of input. It needs scratch registers:
        //  - 32-bit path uses only %eax (in/out) + %ecx.
        //  - 64-bit path uses %rax (in/out) + %rcx + %rdx (the full-width
        //    masks 0x55.., 0x33.., 0x0f.. and 0x0101.. do not fit an imm32,
        //    so they must be loaded with movabsq into a scratch GPR).
        // %rcx (and %rdx on the 64-bit path) are NOT free here: the
        // surrounding accumulator-mode code may have staged live values in
        // them (e.g. a 64-bit multiply constant reused by a later `imulq`).
        // Preserve them with push/pop pairs; the sequence contains no call,
        // so the transient 16-byte stack excursion is safe at any alignment.
        // The peephole `dead_scratch_saves` deletes a pair whose register is
        // provably dead afterwards, so the cost is paid only when it is live.
        if narrow || matches!(ty, IrType::I32 | IrType::U32) {
            self.state.emit("    pushq %rcx");
            self.state.emit("    movl %eax, %ecx"); // c = x
            self.state.emit("    shrl $1, %eax");
            self.state.emit("    andl $0x55555555, %eax"); // (x>>1)&0x55..
            self.state.emit("    subl %eax, %ecx"); // c = x - pairs
            self.state.emit("    movl %ecx, %eax");
            self.state.emit("    shrl $2, %eax");
            self.state.emit("    andl $0x33333333, %eax");
            self.state.emit("    andl $0x33333333, %ecx");
            self.state.emit("    addl %eax, %ecx"); // c = nibble counts
            self.state.emit("    movl %ecx, %eax");
            self.state.emit("    shrl $4, %eax");
            self.state.emit("    addl %ecx, %eax");
            self.state.emit("    andl $0x0f0f0f0f, %eax"); // byte counts
            self.state.emit("    imull $0x01010101, %eax, %eax"); // *0x01010101
            self.state.emit("    shrl $24, %eax"); // top byte = popcount
            self.state.emit("    popq %rcx");
        } else {
            self.state.emit("    pushq %rcx");
            self.state.emit("    pushq %rdx");
            self.state.emit("    movq %rax, %rcx"); // c = x
            self.state.emit("    shrq $1, %rax");
            self.state.emit("    movabsq $0x5555555555555555, %rdx");
            self.state.emit("    andq %rdx, %rax"); // (x>>1)&0x55..
            self.state.emit("    subq %rax, %rcx"); // c = x - pairs
            self.state.emit("    movq %rcx, %rax");
            self.state.emit("    shrq $2, %rax");
            self.state.emit("    movabsq $0x3333333333333333, %rdx");
            self.state.emit("    andq %rdx, %rax");
            self.state.emit("    andq %rdx, %rcx");
            self.state.emit("    addq %rax, %rcx"); // c = nibble counts
            self.state.emit("    movq %rcx, %rax");
            self.state.emit("    shrq $4, %rax");
            self.state.emit("    addq %rcx, %rax");
            self.state.emit("    movabsq $0x0f0f0f0f0f0f0f0f, %rdx");
            self.state.emit("    andq %rdx, %rax"); // byte counts
            self.state.emit("    movabsq $0x0101010101010101, %rdx");
            self.state.emit("    imulq %rdx, %rax"); // *0x0101..0101
            self.state.emit("    shrq $56, %rax"); // top byte = popcount
            self.state.emit("    popq %rdx");
            self.state.emit("    popq %rcx");
        }
    }

    /// PARITY: the XOR of every bit, as 0 or 1.
    ///
    /// Parity is the population count *modulo two*, and that is a different
    /// question from the count: the count has to produce the whole sum, while
    /// parity only needs its low bit, and x86 computes the low bit of any byte
    /// it has just written -- PF is defined on the low byte of a result.  So
    /// the reduction is two XORs and a flag:
    ///
    /// * 32-bit: `x ^ (x >> 16)` puts the parity of all 32 bits in the low
    ///   sixteen, `xor %ah, %al` folds those into one byte, and `setnp` reads
    ///   PF of that byte.  PF is 1 for even parity, `setnp` inverts it to the
    ///   builtin's 1-for-odd, and `movzbl` clears the bits above the answer.
    /// * 64-bit: the same, with an extra shift/XOR pair to fold 64 bits to 32
    ///   first.
    /// * 8- and 16-bit: the operand is already normalized, so the `%ah` fold is
    ///   the whole reduction -- no scratch register at all.
    ///
    /// Both oracles emit this fold (GCC 16.2 and Clang 23.1.4: six instructions
    /// for `parity32`, measured), while LCCC used to lower `__builtin_parity`
    /// as `Popcount(x) & 1` -- the seventeen-instruction SWAR count followed by
    /// `andl $1`.  With POPCNT the count is one instruction and `popcntl;
    /// andl $1` is unbeatable, so that shape is kept for `-mpopcnt` targets.
    ///
    /// `%rcx` is the scratch register here for the same reason as in the SWAR
    /// count above, and it is saved around the sequence so that a live value in
    /// it survives; `dead_scratch_saves` deletes the pair when it is dead.
    pub(super) fn emit_int_parity_impl(&mut self, ty: IrType) {
        let narrow = matches!(ty, IrType::I8 | IrType::U8 | IrType::I16 | IrType::U16);
        let narrow_32 = narrow || matches!(ty, IrType::I32 | IrType::U32);
        let byte = matches!(ty, IrType::I8 | IrType::U8);
        if self.popcnt_enabled {
            // The count is over the whole register, so it needs the mask the
            // load's extension may not have given it.
            if narrow {
                if byte {
                    self.state.emit("    movzbl %al, %eax");
                } else {
                    self.state.emit("    movzwl %ax, %eax");
                }
            }
            if narrow_32 {
                self.state.emit("    popcntl %eax, %eax");
            } else {
                self.state.emit("    popcntq %rax, %rax");
            }
            self.state.emit("    andl $1, %eax");
            return;
        }
        // The fold needs a second register; %rcx is the staging register the
        // SWAR count above uses, and the dead-scratch peephole removes the
        // bracketing pair once it can prove nothing live reads it.
        let mut scratch = false;
        if !narrow_32 {
            self.state.emit("    pushq %rcx");
            self.state.emit("    movq %rax, %rcx");
            self.state.emit("    shrq $32, %rcx");
            self.state.emit("    xorq %rcx, %rax");
            self.state.emit("    movq %rax, %rcx");
            self.state.emit("    shrq $16, %rcx");
            self.state.emit("    xorl %ecx, %eax");
            self.state.emit("    xorb %ah, %al");
            scratch = true;
        } else if narrow {
            // PF is the parity of the low byte of the flag-setting result, and
            // both forms below read only bits 0-15 of %eax -- which the load's
            // extension (zero for unsigned, all-ones for signed) cannot reach
            // -- so neither needs the mask that the count above does.  A byte
            // has nothing to fold: `testb` reads the byte itself.
            if byte {
                self.state.emit("    testb %al, %al");
            } else {
                self.state.emit("    xorb %ah, %al");
            }
        } else {
            self.state.emit("    pushq %rcx");
            self.state.emit("    movl %eax, %ecx");
            self.state.emit("    shrl $16, %ecx");
            self.state.emit("    xorl %ecx, %eax");
            self.state.emit("    xorb %ah, %al");
            scratch = true;
        }
        self.state.emit("    setnp %al");
        self.state.emit("    movzbl %al, %eax");
        if scratch {
            self.state.emit("    popq %rcx");
        }
    }

    /// Register-direct BMI2 `bzhi`: `bzhi %index, %src, %dest`.  Staging is
    /// `emit_shift_reg_direct`'s VEX discipline -- the index from its own
    /// register home or staged in %rcx (staged first when the source must be
    /// loaded into the index's home), the source from its home or loaded into
    /// the destination -- because `bzhi`, like `shlx`, reads both sources
    /// before writing the destination and takes its index in a register.
    /// The 32-bit form zero-extends into the full register, as the
    /// accumulator path's `store_eax_to` discipline expects.
    fn emit_bzhi_reg_direct(
        &mut self,
        src: &Operand,
        index: &Operand,
        dest_phys: PhysReg,
        use_32bit: bool,
        dest_value_id: u32,
    ) {
        let gpr_home = |r: Option<PhysReg>| r.filter(|r| !super::emit::is_xmm_reg(*r));
        let index_home = gpr_home(self.operand_reg(index));
        let src_home = gpr_home(self.operand_reg(src));
        let name = |r: PhysReg| {
            if use_32bit {
                super::emit::phys_reg_name_32(r).to_string()
            } else {
                super::emit::phys_reg_name(r).to_string()
            }
        };
        let index_name = match index_home {
            Some(r) if src_home.is_some() || r.0 != dest_phys.0 => name(r),
            _ => {
                self.operand_to_rcx(index);
                if use_32bit { "ecx" } else { "rcx" }.to_string()
            }
        };
        let src_name = match src_home {
            Some(r) => name(r),
            None => {
                self.operand_to_callee_reg(src, dest_phys);
                name(dest_phys)
            }
        };
        let mnem = if use_32bit { "bzhil" } else { "bzhiq" };
        let dest_name = name(dest_phys);
        self.state.emit_fmt(format_args!(
            "    {mnem} %{index_name}, %{src_name}, %{dest_name}"
        ));
        self.state.reg_cache.invalidate_acc();
        // In-place compute accounting (see note_inplace_compute): the result
        // was written into dest_phys.
        self.note_inplace_compute(dest_phys, dest_value_id);
    }

    /// `UMulHigh`/`SMulHigh` on the accumulator pair: one-operand
    /// `mul`/`imul` leaves %rdx:%rax = %rax * %rcx and the high half is the
    /// result.  %rdx is this point's fixed scratch
    /// (`regalloc::x86_inst_fixed_scratch`), so the position-aware %rdx
    /// wave keeps every value live across it out of %rdx.  The operation is
    /// only ever created at 64 bits (`div_by_const`).
    fn emit_mul_high_acc(&mut self, op: IrBinOp, use_32bit: bool) {
        if use_32bit {
            crate::ir::ops::mul_high_unsupported_here();
        }
        self.state.emit(if op == IrBinOp::UMulHigh {
            "    mulq %rcx"
        } else {
            "    imulq %rcx"
        });
        self.state.emit("    movq %rdx, %rax");
    }

    /// Accumulator `Bzhi`: source in %rax/%eax, index in %rcx.  With BMI2
    /// this is the instruction itself.  Without it (the frontend rejects the
    /// builtins then, so only hand-built IR gets here) the portable form uses
    /// no register beyond the two operands: `k = index & 0xFF`; `k >= W`
    /// keeps the source; otherwise shifting left by `W - k` and back clears
    /// the high bits, spelled as `(W - 1 - k)` plus `1` so that `k == 0`
    /// clears all W bits instead of hitting the count mask.  For
    /// `k <= W - 1`, `(W - 1) ^ k == W - 1 - k`.
    fn emit_bzhi_acc(&mut self, use_32bit: bool) {
        if self.bmi2_enabled {
            self.state.emit(if use_32bit {
                "    bzhil %ecx, %eax, %eax"
            } else {
                "    bzhiq %rcx, %rax, %rax"
            });
            return;
        }
        let (width, sfx) = if use_32bit { (32, 'l') } else { (64, 'q') };
        let acc = if use_32bit { "eax" } else { "rax" };
        let done = self.state.fresh_label("bzhi_keep");
        self.state.emit("    movzbl %cl, %ecx");
        self.state.emit_fmt(format_args!("    cmpl ${width}, %ecx"));
        self.state.out.emit_jcc_label("    jae", &done);
        self.state
            .emit_fmt(format_args!("    xorl ${}, %ecx", width - 1));
        self.state
            .emit_fmt(format_args!("    shl{sfx} %cl, %{acc}"));
        self.state.emit_fmt(format_args!("    shl{sfx} $1, %{acc}"));
        self.state.emit_fmt(format_args!("    shr{sfx} $1, %{acc}"));
        self.state
            .emit_fmt(format_args!("    shr{sfx} %cl, %{acc}"));
        self.state.out.emit_named_label(&done);
    }

    /// Emit `dest = BT(base, index) & 1` directly to a physical register.
    /// Returns false only when the result register is %rcx, which the
    /// operand staging may need; the accumulator fallback handles that shape.
    ///
    /// When the destination is neither the base's nor the index's register,
    /// it is zeroed right before the test (`xorl` writes the flags, so it
    /// cannot follow `bt`; staging happens first, so nothing it reads can be
    /// disturbed) and `setc` completes the boolean: the zero idiom breaks the
    /// dependency on the register's old value that `setc` + `movzbl` carries
    /// through the partial-register merge, and drops the extension (GCC 16.2
    /// and Clang 23.1.4 both emit `xor; bt; setc`).
    fn emit_bit_test_reg_direct(
        &mut self,
        base: &Operand,
        index: &Operand,
        dest_phys: PhysReg,
        use_32bit: bool,
    ) -> bool {
        if super::emit::phys_reg_name(dest_phys) == "rcx" {
            return false;
        }
        let dest8 = super::emit::typed_phys_reg_name(dest_phys, IrType::U8);
        let dest32 = super::emit::phys_reg_name_32(dest_phys);
        let reads_dest =
            self.operand_reg(base) == Some(dest_phys) || self.operand_reg(index) == Some(dest_phys);
        let staged = self.stage_bt_operands(base, index, use_32bit);
        if !reads_dest {
            self.state
                .emit_fmt(format_args!("    xorl %{dest32}, %{dest32}"));
        }
        self.emit_staged_bt("bt", &staged, use_32bit);
        self.state.emit_fmt(format_args!("    setc %{dest8}"));
        if reads_dest {
            // SETcc writes one byte: the rest of the register still holds
            // the input that lived there. A 32-bit MOVZX zero-extends the
            // full 64-bit register on x86-64, so one form covers both widths.
            self.state
                .emit_fmt(format_args!("    movzbl %{dest8}, %{dest32}"));
        }
        true
    }

    /// Stage the operands of a `bt`-family instruction: the base is read in
    /// place from a FRESH GPR home, the index is an immediate (reduced modulo
    /// the width) or a fresh GPR home.  Anything else is staged through a
    /// scratch register: a homeless index through %rcx; a base without a
    /// usable home through %rcx when the index leaves it free -- keeping %rax
    /// available for the caller's result (`movl $7936,%ecx; xorl %eax,%eax;
    /// btl %edi,%ecx; setb %al`, Clang 23.1.4's `b_const_mask`) -- and through
    /// %rax otherwise.  Neither scratch register is an allocatable home, so
    /// staging never clobbers a live value; the base goes first, as the fused
    /// branch always did.
    fn stage_bt_operands(&mut self, base: &Operand, index: &Operand, use_32bit: bool) -> StagedBt {
        let width = if use_32bit { 32u32 } else { 64 };
        let imm = Self::const_as_imm32(index);
        let idx_home = match imm {
            Some(_) => None,
            None => self
                .operand_reg(index)
                .filter(|r| !super::emit::is_xmm_reg(*r)),
        };
        let index_needs_rcx = imm.is_none() && idx_home.is_none();
        let name = |reg: PhysReg| {
            if use_32bit {
                super::emit::phys_reg_name_32(reg)
            } else {
                super::emit::phys_reg_name(reg)
            }
        };
        let (base_name, base_in_rax) = match self
            .operand_reg(base)
            .filter(|r| !super::emit::is_xmm_reg(*r))
        {
            Some(reg) => (name(reg), false),
            None if !index_needs_rcx => {
                self.operand_to_rcx(base);
                (if use_32bit { "ecx" } else { "rcx" }, false)
            }
            None => {
                self.operand_to_rax(base);
                (if use_32bit { "eax" } else { "rax" }, true)
            }
        };
        let index_text = match (imm, idx_home) {
            (Some(imm), _) => format!("${}", (imm as u32) % width),
            (None, Some(reg)) => format!("%{}", name(reg)),
            (None, None) => {
                self.operand_to_rcx(index);
                (if use_32bit { "%ecx" } else { "%rcx" }).to_string()
            }
        };
        StagedBt {
            base: base_name,
            index: index_text,
            base_in_rax,
        }
    }

    /// `{mnemonic}{l,q} index, base` over operands [`Self::stage_bt_operands`]
    /// staged.
    fn emit_staged_bt(&mut self, mnemonic: &str, staged: &StagedBt, use_32bit: bool) {
        let sfx = if use_32bit { 'l' } else { 'q' };
        self.state.emit_fmt(format_args!(
            "    {mnemonic}{sfx} {}, %{}",
            staged.index, staged.base
        ));
    }

    /// `bt{l,q} index, base` for its flags only: CF = bit `index mod W` of
    /// `base`, nothing materialized (operand staging as
    /// [`Self::stage_bt_operands`]).
    pub(super) fn emit_bt_flags(&mut self, base: &Operand, index: &Operand, use_32bit: bool) {
        let staged = self.stage_bt_operands(base, index, use_32bit);
        self.emit_staged_bt("bt", &staged, use_32bit);
    }

    /// Static admission for [`Self::emit_fused_bit_test_modify_impl`] and the
    /// branch form.  A register-homed modify needs a GPR home that is neither
    /// scratch register (%rax/%rcx stage operands) and that does not hold the
    /// index, because the base is copied there before the index is read.  A
    /// modify without a home runs in %rax and is stored from there after CF
    /// was consumed, which only the value form does -- into a GPR home of the
    /// test.  A test homed in the modify's register is impossible for an
    /// interference-correct allocation (both are live after the modify) and
    /// refused defensively.
    pub(super) fn bit_test_modify_fusable_impl(
        &self,
        test_dest: Option<&Value>,
        modify_dest: &Value,
        base: &Operand,
        index: &Operand,
        ty: IrType,
    ) -> bool {
        if std::env::var_os("CCC_NO_BT_MODIFY_FUSION").is_some() {
            return false;
        }
        if !matches!(ty, IrType::I32 | IrType::U32 | IrType::I64 | IrType::U64) {
            return false;
        }
        let test_home = test_dest.and_then(|t| self.dest_reg(t));
        let y = match self.dest_reg(modify_dest) {
            Some(r) if super::emit::is_xmm_reg(r) => return false,
            Some(r) => r,
            None => {
                return test_home.is_some_and(|t| {
                    !super::emit::is_xmm_reg(t) && super::emit::phys_reg_name(t) != "rax"
                }) && self.bit_test_modify_operands_ok(base, index, None);
            }
        };
        if matches!(super::emit::phys_reg_name(y), "rax" | "rcx") {
            return false;
        }
        if !self.bit_test_modify_operands_ok(base, index, Some(y)) {
            return false;
        }
        !test_home.is_some_and(|r| r == y || super::emit::is_xmm_reg(r))
    }

    /// Operand half of the admission: distinct base and index values, no
    /// XMM-homed base, and (for a register-homed modify `y`) no index homed
    /// in `y`.
    fn bit_test_modify_operands_ok(
        &self,
        base: &Operand,
        index: &Operand,
        y: Option<PhysReg>,
    ) -> bool {
        if let (Operand::Value(b), Operand::Value(i)) = (base, index) {
            if b == i {
                return false;
            }
        }
        if let Operand::Value(b) = base {
            if self
                .reg_assignments
                .get(&b.0)
                .is_some_and(|r| super::emit::is_xmm_reg(*r))
            {
                return false;
            }
        }
        if let (Operand::Value(i), Some(y)) = (index, y) {
            if self.reg_assignments.get(&i.0).copied() == Some(y) {
                return false;
            }
        }
        true
    }

    /// Stage a modify: the base into `y` (or, when `y` is `None`, into %rcx
    /// if `homeless_in_rcx`, else %rax), then the index (immediate, fresh GPR
    /// home, or %rcx).  The base goes first, so an index staged through %rcx
    /// cannot be disturbed by it; a caller asking for an %rcx base proved the
    /// index needs no %rcx staging.
    fn stage_bit_modify(
        &mut self,
        base: &Operand,
        index: &Operand,
        y: Option<PhysReg>,
        homeless_in_rcx: bool,
        use_32bit: bool,
    ) -> StagedBt {
        let width = if use_32bit { 32i64 } else { 64 };
        let base_name = match y {
            Some(y) => {
                self.operand_to_callee_reg(base, y);
                if use_32bit {
                    super::emit::phys_reg_name_32(y)
                } else {
                    super::emit::phys_reg_name(y)
                }
            }
            None if homeless_in_rcx => {
                self.operand_to_rcx(base);
                if use_32bit { "ecx" } else { "rcx" }
            }
            None => {
                self.operand_to_rax(base);
                if use_32bit { "eax" } else { "rax" }
            }
        };
        let index_text = match Self::const_as_imm32(index) {
            Some(imm) => format!("${}", i64::from(imm as u32 as i32).rem_euclid(width)),
            None => match self
                .operand_reg(index)
                .filter(|r| !super::emit::is_xmm_reg(*r) && Some(*r) != y)
            {
                Some(reg) if use_32bit => format!("%{}", super::emit::phys_reg_name_32(reg)),
                Some(reg) => format!("%{}", super::emit::phys_reg_name(reg)),
                None => {
                    self.operand_to_rcx(index);
                    (if use_32bit { "%ecx" } else { "%rcx" }).to_string()
                }
            },
        };
        StagedBt {
            base: base_name,
            index: index_text,
            base_in_rax: y.is_none() && !homeless_in_rcx,
        }
    }

    /// `test_dest = BitTest(base, index)` and `modify_dest = op(base, index)`
    /// as ONE `bts`/`btr`/`btc`: the modify leaves the bit's old value in CF,
    /// which is the test's answer.  `btr %esi,%edi; setc %al` instead of
    /// `bt %esi,%edi; setc %al; movzbl; btr %esi,%edi` (Clang 23.1.4 emits
    /// the fused shape for `ff_test_clear`; GCC 16.2 does not).
    ///
    /// The test's register is zeroed after the staging and right before the
    /// modify when it is no input of the modify (the zero idiom writes the
    /// flags, so it cannot follow it); otherwise `setc` is completed with
    /// `movzbl`.
    pub(super) fn emit_fused_bit_test_modify_impl(
        &mut self,
        test_dest: &Value,
        modify_dest: &Value,
        op: IrBinOp,
        base: &Operand,
        index: &Operand,
        ty: IrType,
    ) {
        let use_32bit = matches!(ty, IrType::I32 | IrType::U32);
        // `None`: the modify has no home and runs in %rax (admission proved
        // the test then has a GPR home to take CF first).
        let y = self
            .dest_reg(modify_dest)
            .filter(|r| !super::emit::is_xmm_reg(*r));
        let t = self
            .dest_reg(test_dest)
            .filter(|r| !super::emit::is_xmm_reg(*r));
        let idx_home = self.operand_reg(index);
        // A homeless modify runs in %rcx when the index needs no %rcx
        // staging, leaving %rax untouched until the value is handed over:
        // the test's `xor`/`setc` window then never overlaps %rax, so the
        // return-position retarget can move the test into %eax (Clang's
        // `movl (%rdi),%ecx; xorl %eax,%eax; btrl %esi,%ecx; setb %al;
        // movl %ecx,(%rdi)` for `ff_test_clear`).
        let homeless_in_rcx = y.is_none()
            && (Self::const_as_imm32(index).is_some()
                || idx_home.is_some_and(|r| !super::emit::is_xmm_reg(r)));
        let staged = self.stage_bit_modify(base, index, y, homeless_in_rcx, use_32bit);
        let zero_first = t.is_some_and(|tr| {
            Some(tr) != y
                && !matches!(super::emit::phys_reg_name(tr), "rax" | "rcx")
                && (Self::const_as_imm32(index).is_some() || idx_home != Some(tr))
        });
        if let (true, Some(tr)) = (zero_first, t) {
            let t32 = super::emit::phys_reg_name_32(tr);
            self.state.emit_fmt(format_args!("    xorl %{t32}, %{t32}"));
        }
        self.emit_staged_bt(Self::bit_modify_mnemonic(op), &staged, use_32bit);
        match t {
            Some(tr) => {
                let t8 = super::emit::typed_phys_reg_name(tr, IrType::U8);
                self.state.emit_fmt(format_args!("    setc %{t8}"));
                if !zero_first {
                    let t32 = super::emit::phys_reg_name_32(tr);
                    self.state
                        .emit_fmt(format_args!("    movzbl %{t8}, %{t32}"));
                }
                self.note_inplace_compute(tr, test_dest.0);
            }
            None => {
                self.state.emit("    setc %al");
                self.state.emit("    movzbl %al, %eax");
                self.state.reg_cache.invalidate_acc();
                self.store_rax_to(test_dest);
            }
        }
        match y {
            Some(y) => {
                self.note_inplace_compute(y, modify_dest.0);
                self.state.reg_cache.invalidate_acc();
            }
            None => {
                // Exactly the accumulator path's postlude for this op: the
                // store may park the value in the accumulator cache, which
                // must stay valid for the modify's consumer.
                if homeless_in_rcx {
                    self.state.emit(if use_32bit {
                        "    movl %ecx, %eax"
                    } else {
                        "    movq %rcx, %rax"
                    });
                }
                self.state.reg_cache.invalidate_acc();
                if use_32bit {
                    self.emit_implicit_sext32_for_value(
                        "eax",
                        "rax",
                        ty.is_unsigned(),
                        modify_dest.0,
                    );
                    self.store_eax_to(modify_dest);
                } else {
                    self.store_rax_to(modify_dest);
                }
            }
        }
    }

    /// FLAG FUSION: a bit test whose 0/1 answer only feeds the adjacent
    /// Select or CondBranch (prologue `fused_cmp_dests`; 32/64-bit only)
    /// emits `bt` alone and hands CF to the consumer as `b` (`cmovb`/`jb`).
    fn try_emit_bit_test_flags(
        &mut self,
        dest: &Value,
        lhs: &Operand,
        rhs: &Operand,
        ty: IrType,
    ) -> bool {
        let Some(&chain_end) = self.fused_cmp_dests.get(&dest.0) else {
            return false;
        };
        self.emit_bt_flags(lhs, rhs, matches!(ty, IrType::I32 | IrType::U32));
        self.pending_cmp = Some((chain_end, IrCmpOp::Ult));
        self.state.reg_cache.invalidate_acc();
        true
    }

    /// Branch form of [`Self::emit_fused_bit_test_modify_impl`]: the modify,
    /// then `jc`/`jnc` on the old bit.  `btr %esi,%eax; jnc .L` for
    /// `if (x & m) { x &= ~m; ... }`, where both GCC 16.2 and Clang 23.1.4
    /// test and clear separately.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_fused_bit_test_modify_branch_impl(
        &mut self,
        test_dest: &Value,
        modify_dest: &Value,
        op: IrBinOp,
        base: &Operand,
        index: &Operand,
        ty: IrType,
        true_block: BlockId,
        false_block: BlockId,
    ) {
        let use_32bit = matches!(ty, IrType::I32 | IrType::U32);
        let Some(y) = self
            .dest_reg(modify_dest)
            .filter(|r| !super::emit::is_xmm_reg(*r))
        else {
            // `bit_test_modify_fusable` admits only a GPR-homed modify, so
            // this is unreachable today; the unfused sequence (the trait's
            // default) keeps any future admission drift correct.
            self.emit_binop(test_dest, IrBinOp::BitTest, base, index, ty);
            self.emit_binop(modify_dest, op, base, index, ty);
            self.emit_cond_branch_blocks(&Operand::Value(*test_dest), true_block, false_block);
            return;
        };
        let staged = self.stage_bit_modify(base, index, Some(y), false, use_32bit);
        self.emit_staged_bt(Self::bit_modify_mnemonic(op), &staged, use_32bit);
        self.note_inplace_compute(y, modify_dest.0);
        self.emit_carry_branch(true_block, false_block);
    }

    /// `jc true` / `jnc false` on a live CF, with the fall-through block
    /// elided.
    pub(super) fn emit_carry_branch(&mut self, true_block: BlockId, false_block: BlockId) {
        if self.state.next_block_label == Some(true_block) {
            self.state.out.emit_jcc_block("jnc", false_block.0);
        } else {
            self.state.out.emit_jcc_block("jc", true_block.0);
            if self.state.next_block_label != Some(false_block) {
                self.state.out.emit_jmp_block(false_block.0);
            }
        }
        self.state.reg_cache.invalidate_all();
    }

    /// `dest = BitTest(base, index) == 0` (`bit_clear`) or `!= 0` as `bt`
    /// plus `setnc`/`setc` (or nothing at all when the comparison's own
    /// consumer takes the flags: the pending condition is `ae`/`b`).
    /// Refused when the comparison is a compare-replay or De Morgan
    /// candidate, whose consumers re-read the comparison's operands -- here
    /// the never-materialized test.
    pub(super) fn emit_fused_bit_test_cmp_impl(
        &mut self,
        dest: &Value,
        base: &Operand,
        index: &Operand,
        ty: IrType,
        bit_clear: bool,
    ) -> bool {
        if !matches!(ty, IrType::I32 | IrType::U32 | IrType::I64 | IrType::U64)
            || !super::comparison::bit_test_flag_fusion_enabled()
            || self.cmp_replay.contains_key(&dest.0)
            || self.demorgan_skip.contains(&dest.0)
        {
            return false;
        }
        let use_32bit = matches!(ty, IrType::I32 | IrType::U32);
        let cc_op = if bit_clear {
            IrCmpOp::Uge
        } else {
            IrCmpOp::Ult
        };
        if let Some(&chain_end) = self.fused_cmp_dests.get(&dest.0) {
            self.emit_bt_flags(base, index, use_32bit);
            self.pending_cmp = Some((chain_end, cc_op));
            self.state.reg_cache.invalidate_acc();
            return true;
        }
        let set = if bit_clear { "setnc" } else { "setc" };
        match self.dest_reg(dest).filter(|r| !super::emit::is_xmm_reg(*r)) {
            Some(d) => {
                let d8 = super::emit::typed_phys_reg_name(d, IrType::U8);
                let d32 = super::emit::phys_reg_name_32(d);
                let zero_first = !matches!(super::emit::phys_reg_name(d), "rax" | "rcx")
                    && self.operand_reg(base) != Some(d)
                    && self.operand_reg(index) != Some(d);
                let staged = self.stage_bt_operands(base, index, use_32bit);
                if zero_first {
                    self.state.emit_fmt(format_args!("    xorl %{d32}, %{d32}"));
                }
                self.emit_staged_bt("bt", &staged, use_32bit);
                self.state.emit_fmt(format_args!("    {set} %{d8}"));
                if !zero_first {
                    self.state
                        .emit_fmt(format_args!("    movzbl %{d8}, %{d32}"));
                }
                self.note_inplace_compute(d, dest.0);
                self.state.reg_cache.invalidate_acc();
            }
            None => {
                self.emit_bit_test_into_rax(base, index, use_32bit, set);
                self.store_rax_to(dest);
            }
        }
        true
    }

    /// `dest = addend + BitTest(base, index)` -- `addend - BitTest(...)` when
    /// `sub` -- as `bt` plus `adc $0` / `sbb $0`: CF is the tested bit, so
    /// the carry-in is the test's 0/1 value and nothing is materialized.
    /// With `addend2` (an absorbed inner add `addend + addend2`) the second
    /// addend becomes `adc`'s source operand instead of `$0`: `mov p, d; bt;
    /// adc q, d` for `p + q + bit`, Clang 23.1.4's `btl; adcl %edx,%eax` in
    /// `shared_four`.
    ///
    /// The test is emitted first and the first addend copied into the
    /// destination after it with a flag-preserving `mov`: the destination
    /// may be the register of a test operand, which `bt` must read before it
    /// is overwritten, and no other register is written in between (the
    /// staging scratch %rax/%rcx is never a home).  When the destination
    /// already holds one addend it is the in-place operand (the addends
    /// commute).  Declined -- the instructions then emit normally -- unless
    /// the destination has a GPR home and every addend is an immediate or
    /// sits in a fresh GPR home: any other operand would need a load that may
    /// write the flags.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_fused_bit_test_add_impl(
        &mut self,
        dest: &Value,
        base: &Operand,
        index: &Operand,
        bt_ty: IrType,
        addend: &Operand,
        addend2: Option<&Operand>,
        sub: bool,
        ty: IrType,
    ) -> bool {
        if !matches!(bt_ty, IrType::I32 | IrType::U32 | IrType::I64 | IrType::U64)
            || ty.size() != bt_ty.size()
            || (sub && addend2.is_some())
            || !super::comparison::bit_test_adc_fusion_enabled()
        {
            return false;
        }
        let use_32bit = bt_ty.size() == 4;
        let Some(d) = self.dest_reg(dest).filter(|r| !super::emit::is_xmm_reg(*r)) else {
            return false;
        };
        if matches!(super::emit::phys_reg_name(d), "rax" | "rcx") {
            return false;
        }
        let name = |r: PhysReg| {
            if use_32bit {
                super::emit::phys_reg_name_32(r)
            } else {
                super::emit::phys_reg_name(r)
            }
        };
        // An operand's flag-preserving source text: `%reg` (with its home),
        // `$imm`, or `None` when it cannot be read without a load.
        let operand_text = |this: &Self, op: &Operand| -> Option<(String, Option<PhysReg>)> {
            match op {
                Operand::Const(c) => {
                    let v = c.to_i64()?;
                    if use_32bit {
                        Some((format!("${}", v as i32), None))
                    } else {
                        Some((format!("${v}"), None))
                    }
                }
                Operand::Value(_) => this
                    .operand_reg(op)
                    .filter(|r| !super::emit::is_xmm_reg(*r))
                    .map(|r| (format!("%{}", name(r)), Some(r))),
            }
        };
        let Some(mut first) = operand_text(self, addend) else {
            return false;
        };
        let mut second = match addend2 {
            Some(q) => match operand_text(self, q) {
                Some(text) => Some(text),
                None => return false,
            },
            None => None,
        };
        // The in-place operand first: no copy, and the other operand is read
        // by `adc` before the destination changes.
        if let Some(s) = second.as_mut()
            && s.1 == Some(d)
            && first.1 != Some(d)
        {
            std::mem::swap(&mut first, s);
        }
        // `adc`'s source: `$0`, a register, or an imm32 (64-bit `adc` takes
        // only a sign-extended imm32).
        let src = match &second {
            None => "$0".to_string(),
            Some((text, _)) => {
                if !use_32bit && text.starts_with('$') {
                    let fits = text[1..]
                        .parse::<i64>()
                        .is_ok_and(|v| i32::try_from(v).is_ok());
                    if !fits {
                        return false;
                    }
                }
                text.clone()
            }
        };
        // 64-bit immediates outside imm32 need `movabs` for the copy.
        let copy = if first.1 == Some(d) {
            None
        } else if first.0.starts_with('$') {
            let fits32 = first.0[1..]
                .parse::<i64>()
                .is_ok_and(|v| i32::try_from(v).is_ok());
            Some(match (use_32bit, fits32) {
                (true, _) => "movl",
                (false, true) => "movq",
                (false, false) => "movabsq",
            })
        } else {
            Some(if use_32bit { "movl" } else { "movq" })
        };
        let staged = self.stage_bt_operands(base, index, use_32bit);
        self.emit_staged_bt("bt", &staged, use_32bit);
        let d_name = name(d);
        if let Some(mov) = copy {
            self.state
                .emit_fmt(format_args!("    {mov} {}, %{d_name}", first.0));
        }
        let (op, sfx) = (
            if sub { "sbb" } else { "adc" },
            if use_32bit { 'l' } else { 'q' },
        );
        self.state
            .emit_fmt(format_args!("    {op}{sfx} {src}, %{d_name}"));
        self.note_inplace_compute(d, dest.0);
        self.state.reg_cache.invalidate_acc();
        true
    }

    /// The halves of a full adder ([`CarryOp`]): `word = x + y + c` (or
    /// `x - y - c`) and `out`, its carry (or borrow), from one `adc` (`sbb`)
    /// and one `setc`. Either half may be absent: the word alone is the
    /// `adc`, the carry alone the `adc` into scratch and its `setc`.
    ///
    /// ```text
    ///     movq  x, %rax
    ///     btl   $0, c            ; CF = c   (a constant c: `stc`, or `add`)
    ///     adcq  y, %rax
    ///     setc  %cl
    ///     movq  %rax, word
    ///     movzbl %cl, %eax
    ///     movq  %rax, out
    /// ```
    ///
    /// The flag is set last, behind every load: a load may write flags (a
    /// zero is loaded with `xor`, the address of an over-aligned object is
    /// computed with `and`). So `c` is tested where it lives, a register or
    /// its stack slot, and `y` is read by the `adc` itself from its
    /// register or as an immediate; a 64-bit constant is the one thing
    /// loaded behind the flag, by `movabs`, which writes none. Where `y`
    /// and `c` both have to be fetched by the general loader (neither has a
    /// home of its own) there is one scratch register for the two: the flag
    /// is set first and kept on the stack while `x` and `y` are loaded,
    /// as the select of two over-aligned addresses keeps its condition
    /// (`emit_select_over_aligned_arms`).
    ///
    /// The carry is taken out of the flags before anything is stored, so
    /// that no store has to preserve them, and `x`, `y` and `c` are all
    /// read before the first result is written: the carry's home may be
    /// the home of an operand that dies here.
    pub(super) fn emit_carry_impl(
        &mut self,
        word: Option<&Value>,
        out: Option<&Value>,
        op: CarryOp,
        args: &[Operand],
    ) {
        let (x, y, c) = (&args[0], &args[1], &args[2]);
        let (acc, sfx) = if op.wide { ("rax", 'q') } else { ("eax", 'l') };
        // A home this instruction may name: a fresh general register that
        // is not the scratch pair it computes in.
        let home = |this: &Self, operand: &Operand| {
            this.operand_reg(operand)
                .filter(|r| !is_xmm_reg(*r) && !matches!(phys_reg_name(*r), "rax" | "rcx"))
        };
        let carry = match c {
            Operand::Const(k) if k.to_i64().is_some_and(|k| k & 1 != 0) => CarryIn::Set,
            Operand::Const(_) => CarryIn::Clear,
            Operand::Value(v) => match (home(self, c), self.sole_slot_home(v)) {
                (Some(reg), _) => CarryIn::Reg(reg),
                (None, Some(slot)) => CarryIn::Slot(slot),
                (None, None) => CarryIn::Staged,
            },
        };
        let addend = match y {
            Operand::Const(k) => {
                let k = k.to_i64().unwrap_or(0);
                if !op.wide {
                    // The low 32 bits, as the immediate that has them.
                    Addend::Immediate(k as i32)
                } else if let Ok(imm) = i32::try_from(k) {
                    // `adc` sign-extends its 32-bit immediate at 64 bits.
                    Addend::Immediate(imm)
                } else {
                    Addend::Wide(k)
                }
            }
            Operand::Value(_) => match home(self, y) {
                Some(reg) => Addend::Reg(reg),
                None => Addend::Staged,
            },
        };

        if matches!(addend, Addend::Staged) && matches!(carry, CarryIn::Staged) {
            self.operand_to_reg(c, "rcx");
            self.state.emit("    btl $0, %ecx");
            self.state.emit("    pushfq");
            self.state.out.rsp_frame_size += 8;
            self.operand_to_reg(x, "rax");
            self.operand_to_reg(y, "rcx");
            self.state.emit("    popfq");
            self.state.out.rsp_frame_size -= 8;
        } else {
            self.operand_to_reg(x, "rax");
            if matches!(addend, Addend::Staged) {
                self.operand_to_reg(y, "rcx");
            }
            match carry {
                CarryIn::Clear => {}
                CarryIn::Set => self.state.emit("    stc"),
                CarryIn::Reg(reg) => self.state.emit_fmt(format_args!(
                    "    btl $0, %{}",
                    super::emit::phys_reg_name_32(reg)
                )),
                CarryIn::Slot(slot) => {
                    let slot = self.slot_ref(slot);
                    self.state.emit_fmt(format_args!("    btl $0, {slot}"));
                }
                CarryIn::Staged => {
                    self.operand_to_reg(c, "rcx");
                    self.state.emit("    btl $0, %ecx");
                }
            }
            if let Addend::Wide(k) = addend {
                self.state.reg_cache.invalidate_sec();
                self.state.emit_fmt(format_args!("    movabsq ${k}, %rcx"));
            }
        }
        let mnemonic = match (op.borrow, matches!(carry, CarryIn::Clear)) {
            (false, true) => "add",
            (false, false) => "adc",
            (true, true) => "sub",
            (true, false) => "sbb",
        };
        match addend {
            Addend::Immediate(imm) => self
                .state
                .emit_fmt(format_args!("    {mnemonic}{sfx} ${imm}, %{acc}")),
            Addend::Reg(reg) => {
                let name = if op.wide {
                    phys_reg_name(reg)
                } else {
                    super::emit::phys_reg_name_32(reg)
                };
                self.state
                    .emit_fmt(format_args!("    {mnemonic}{sfx} %{name}, %{acc}"));
            }
            Addend::Wide(_) | Addend::Staged => {
                let name = if op.wide { "rcx" } else { "ecx" };
                self.state
                    .emit_fmt(format_args!("    {mnemonic}{sfx} %{name}, %{acc}"));
            }
        }
        self.state.reg_cache.invalidate_acc();
        match (word, out) {
            (Some(word), Some(out)) => {
                self.state.emit("    setc %cl");
                self.state.reg_cache.invalidate_sec();
                self.store_rax_to(word);
                self.state.emit("    movzbl %cl, %eax");
                self.state.reg_cache.invalidate_acc();
                self.store_rax_to(out);
            }
            (Some(word), None) => self.store_rax_to(word),
            (None, Some(out)) => {
                self.state.emit("    setc %al");
                self.state.emit("    movzbl %al, %eax");
                self.store_rax_to(out);
            }
            (None, None) => {}
        }
    }

    /// The stack slot that is the one home of `v`, holding the value
    /// itself: no register is assigned (an assigned value is stored to its
    /// register only), and the slot is neither the storage of an object
    /// (`v` being its address) nor of a vector.
    fn sole_slot_home(&self, v: &Value) -> Option<i64> {
        if self.reg_assignments.contains_key(&v.0)
            || self.state.is_alloca(v.0)
            || self.state.vector_values.contains(&v.0)
        {
            return None;
        }
        self.state.get_slot(v.0).map(|slot| slot.0)
    }

    /// [`ArchCodegen::emit_carry_pair`]: both halves, always.
    pub(super) fn emit_carry_pair_impl(
        &mut self,
        word: &Value,
        out: &Value,
        op: CarryOp,
        args: &[Operand],
    ) -> bool {
        self.emit_carry_impl(Some(word), Some(out), op, args);
        true
    }

    /// `%rax = BitTest(base, index)` (or its negation with `set == "setnc"`),
    /// zero-extended.  When the staging leaves %rax free the result is built
    /// with the zero idiom (`xorl %eax,%eax; bt; setc %al`); a base staged in
    /// %rax itself keeps `setc %al; movzbl %al,%eax`.
    fn emit_bit_test_into_rax(
        &mut self,
        base: &Operand,
        index: &Operand,
        use_32bit: bool,
        set: &str,
    ) {
        let staged = self.stage_bt_operands(base, index, use_32bit);
        if !staged.base_in_rax {
            self.state.emit("    xorl %eax, %eax");
        }
        self.emit_staged_bt("bt", &staged, use_32bit);
        self.state.emit_fmt(format_args!("    {set} %al"));
        if staged.base_in_rax {
            self.state.emit("    movzbl %al, %eax");
        }
        self.state.reg_cache.invalidate_acc();
    }

    // ---- Binop ----

    /// Store %rdx (division remainder) to a value's location. Mirror of
    /// `store_rax_to` with the source register changed; the accumulator
    /// case cannot arise for remainders (pair tails are excluded from
    /// accumulator chains by the shared RA filter), but a dead remainder
    /// (use count 0) skips the store entirely.
    pub(super) fn store_rdx_to(&mut self, dest: &Value, use_32bit: bool) {
        if self
            .state
            .value_use_counts
            .get(dest.0 as usize)
            .copied()
            .unwrap_or(0)
            == 0
        {
            return;
        }
        let use_small = use_32bit && self.state.is_small_slot(dest.0);
        if let Some(&reg) = self.reg_assignments.get(&dest.0) {
            let reg_name = phys_reg_name(reg);
            if super::emit::is_xmm_reg(reg) {
                // Integer value parked in an XMM home (bit-punned float word).
                self.state
                    .emit_fmt(format_args!("    movq %rdx, %{}", reg_name));
            } else {
                // Always movq for register stores (movl would zero-extend and
                // corrupt negative I32 remainders flowing into 64-bit uses).
                self.state
                    .out
                    .emit_instr_reg_reg("    movq", "rdx", reg_name);
            }
            // Definition-writes-home accounting: the divrem pair head's
            // dual-store wrote the remainder's dest into its home.
            self.note_inplace_compute(reg, dest.0);
        } else if let Some(slot) = self.state.get_slot(dest.0) {
            if use_small {
                self.state
                    .with_out_checked(|o| o.emit_instr_reg_rbp("    movl", "edx", slot.0));
            } else {
                self.state
                    .with_out_checked(|o| o.emit_instr_reg_rbp("    movq", "rdx", slot.0));
            }
        } else if self.state.is_accumulator_location(dest.0) {
            // Accumulator location means %rax residency — a remainder can
            // never claim it directly. Route through %rax: the consumer's
            // operand_to_rax finds it there.
            if use_32bit {
                self.state.emit("    movl %edx, %eax");
            } else {
                self.state.emit("    movq %rdx, %rax");
            }
            self.state.park_acc(dest.0, false);
        } else {
            panic!(
                "x86 codegen: live remainder value {} has no assigned location",
                dest.0
            );
        }
    }

    /// Emit `%rdx:%rax / %rcx` (64-bit) with `%rax` = quotient, `%rdx` =
    /// remainder, prefixed by the width bypass when the tuning row asks for it
    /// ([`crate::backend::x86::cpu_model::X86Tune::bypass_div64`]).
    ///
    /// Bypass form (both operands provably < 2^32 at run time → 32-bit
    /// divide, LLVM `idivq-to-divl`):
    ///
    /// ```text
    ///     movq %rax, %rdx        # %rdx is dead until the divide defines it
    ///     orq  %rcx, %rdx
    ///     shrq $32,  %rdx        # ZF = (dividend | divisor) >> 32 == 0
    ///     jnz  .slow
    ///     divl %ecx              # %edx == 0 here; quotient/remainder
    ///     jmp  .done             #   zero-extend into %rax/%rdx
    /// .slow:
    ///     xorl %edx,%edx | cqto  # unchanged 64-bit path
    ///     divq | idivq %rcx
    /// .done:
    /// ```
    ///
    /// Signed division takes the fast path only for two non-negative
    /// operands (a negative 64-bit value has bits 63..32 set), where the
    /// unsigned 32-bit divide is exact; `INT64_MIN / -1` and divide-by-zero
    /// behave exactly as before (slow path / `#DE` from `divl` with `%ecx == 0`).
    /// Measured on `[uops.info]`: DIV r64 TP 21 vs DIV r32 TP 6 on SKL.
    fn emit_div64(&mut self, signed: bool) {
        let emit_full = |this: &mut Self| {
            if signed {
                this.state.emit("    cqto");
                this.state.emit("    idivq %rcx");
            } else {
                this.state.emit("    xorl %edx, %edx");
                this.state.emit("    divq %rcx");
            }
        };
        if !crate::backend::x86::cpu_model::bypass_div64_enabled_for(
            &self.tune,
            crate::backend::x86::cpu_model::div64_bypass_killed(),
        ) {
            emit_full(self);
            return;
        }
        let slow = self.state.fresh_label("div64_slow");
        let done = self.state.fresh_label("div64_done");
        self.state.emit("    movq %rax, %rdx");
        self.state.emit("    orq %rcx, %rdx");
        self.state.emit("    shrq $32, %rdx");
        self.state.out.emit_jcc_label("    jnz", &slow);
        self.state.emit("    divl %ecx");
        self.state.out.emit_jmp_label(&done);
        self.state.out.emit_named_label(&slow);
        emit_full(self);
        self.state.out.emit_named_label(&done);
    }

    /// Divide for an integer type NARROWER than 32 bits, using the 32-bit form.
    ///
    /// A narrow value's canonical home form is its 8/16-bit value extended to
    /// 32 bits (the backend-wide invariant `value_to_reg_inner` and the
    /// narrow accumulator staging both maintain), so both operands of a narrow
    /// divide already fit in `%eax`/`%ecx` and `idivl`/`divl` produces the
    /// exact quotient and remainder the 64-bit form would -- at `DIV r32`
    /// latency/throughput instead of `DIV r64` (uops.info SKL: 26/6 vs 42/21
    /// for signed, 22/6 vs 36/21 for unsigned).  The quotient cannot trap:
    /// the dividend is bounded by the narrow width, so `INT32_MIN / -1` (the
    /// one `idiv` input that raises `#DE` independently of the divisor being
    /// zero) is unreachable.
    ///
    /// The 32-bit divide leaves `%rax`/`%rdx` in the narrow type's canonical
    /// 32-bit form -- a 32-bit write zero-extends the upper half -- which is
    /// exactly the invariant every narrow consumer already re-extends from.
    /// No extra canonicalization instruction is therefore emitted, and the
    /// pre-existing width-consistency of slot reloads keeps it sufficient.
    /// Divide `%rax` by `%rcx`, selecting the width the operand type needs and
    /// leaving the quotient in `%rax` (remainder moved there when `op` is a
    /// `rem`). Extracted from `emit_int_binop_impl` so that function stays
    /// under the audit-census ceiling; the three arms are the three widths.
    fn emit_divrem_reg(&mut self, op: IrBinOp, ty: IrType, use_32bit: bool) {
        let signed = matches!(op, IrBinOp::SDiv | IrBinOp::SRem);
        let is_rem = matches!(op, IrBinOp::SRem | IrBinOp::URem);
        // Narrow integers are 32-bit canonical, so the 32-bit divide is exact
        // for them (see `emit_div_narrow`). The staging the caller performs
        // has already put the 64-bit canonical form in %rax/%rcx, whose low
        // 32 bits ARE the canonical 32-bit operand.
        if matches!(ty, IrType::I8 | IrType::U8 | IrType::I16 | IrType::U16) {
            self.emit_div_narrow(signed);
            if is_rem {
                self.state.emit("    movl %edx, %eax");
            }
        } else if use_32bit {
            self.state.emit(if signed {
                "    cltd"
            } else {
                "    xorl %edx, %edx"
            });
            self.state.emit(if signed {
                "    idivl %ecx"
            } else {
                "    divl %ecx"
            });
            if is_rem {
                self.state.emit("    movl %edx, %eax");
            }
        } else {
            self.emit_div64(signed);
            if is_rem {
                self.state.emit("    movq %rdx, %rax");
            }
        }
    }

    /// Emit the 32-bit divide that is exact for a NARROW (I8/U8/I16/U16)
    /// dividend and divisor, both already staged in `%rax`/`%rcx` in 64-bit
    /// canonical form -- whose low 32 bits ARE the canonical 32-bit operands.
    ///
    /// `cqto; idivq` would compute with the upper half of a quantity that has
    /// none, and it costs 42/21 latency/throughput against 26/6 for the 32-bit
    /// form (SKL, signed; 36/21 against 22/6 unsigned). It cannot trap: the
    /// dividend is bounded by the narrow width, so the one `idiv` input that
    /// raises `#DE` independently of a zero divisor -- `INT32_MIN / -1` -- is
    /// unreachable. `cltd` / `xorl %edx, %edx` set up `%edx`, and a 32-bit
    /// write leaves `%rax`/`%rdx` in the narrow canonical form every consumer
    /// re-extends from, so no canonicalization instruction is added.
    ///
    /// The MachInst backend mirrors this: `isel::emit_narrow_dividend` stages
    /// the dividend and `isel::lower_divrem` widens the whole sequence.
    fn emit_div_narrow(&mut self, signed: bool) {
        if signed {
            self.state.emit("    cltd");
            self.state.emit("    idivl %ecx");
        } else {
            self.state.emit("    xorl %edx, %edx");
            self.state.emit("    divl %ecx");
        }
    }

    /// Emit one divide serving a same-block div/rem pair and store BOTH
    /// results. Returns false when the home combination is unstoreable
    /// (deadlock) — the caller falls back to standalone divisions for both
    /// sides and the tail is marked broken.
    fn emit_divrem_pair_head(
        &mut self,
        dest: &Value,
        op: IrBinOp,
        lhs: &Operand,
        rhs: &Operand,
        ty: IrType,
        partner_dest: u32,
        _partner_from_eax: bool,
    ) -> bool {
        let signed = matches!(op, IrBinOp::SDiv | IrBinOp::SRem);
        let self_is_div = matches!(op, IrBinOp::UDiv | IrBinOp::SDiv);
        let use_32bit = ty == IrType::I32 || ty == IrType::U32;
        if use_32bit {
            self.operand_to_eax(lhs);
        } else {
            self.operand_to_rax(lhs);
        }
        self.operand_to_rcx(rhs);
        if matches!(ty, IrType::I8 | IrType::U8 | IrType::I16 | IrType::U16) {
            // The 32-bit divide is exact for narrow operands (see
            // `emit_div_narrow`) and leaves both results in the narrow type's
            // canonical 32-bit form, which is what the two stores below keep.
            self.emit_div_narrow(signed);
        } else if !use_32bit {
            self.emit_div64(signed);
        } else if signed {
            self.state.emit("    cltd");
            self.state.emit("    idivl %ecx");
        } else {
            self.state.emit("    xorl %edx, %edx");
            self.state.emit("    divl %ecx");
        }
        self.state.reg_cache.invalidate_acc();

        // Which value takes which output register:
        //   div-flavoured dest -> %rax, rem-flavoured dest -> %rdx.
        let div_dest = if self_is_div {
            *dest
        } else {
            Value(partner_dest)
        };
        let rem_dest = if self_is_div {
            Value(partner_dest)
        } else {
            *dest
        };

        let rem_home = self.dest_reg(&rem_dest);
        let div_home = self.dest_reg(&div_dest);
        // Immediately-consumed (accumulator-flow) values have neither a home
        // nor a slot: their consumer reads %rax directly. The pair tail can
        // never be one (the accumulator analysis excludes tails), so at most
        // the HEAD's own dest is slotless.
        let rem_slotless = rem_home.is_none() && self.state.get_slot(rem_dest.0).is_none();
        let div_slotless = div_home.is_none() && self.state.get_slot(div_dest.0).is_none();
        // store_rdx(rem) writes %rax iff rem is HOMED in %rdx; store_rax(div)
        // writes %rdx iff the quotient is HOMED in %rdx. REACHABLE since the
        // position-aware %rdx admission wave (regalloc Phase 2-x64): a div/rem
        // result born exactly at the clobber point is admitted into %rdx —
        // the natural output register. The deadlock screening below is
        // load-bearing, not defensive: the slotless/rdx combinations and the
        // store-order dependencies must keep refusing to fuse.
        let rdx_phys = crate::backend::regalloc::PhysReg(16);
        let rem_in_rdx = rem_home == Some(rdx_phys);
        let div_in_rdx = div_home == Some(rdx_phys);

        // Deadlock / ordering screening (mirrors the i686 fusion). The
        // rdx-homed combinations are reachable via the Phase-2x64 wave; the
        // slotless ones via accumulator-flow values.
        if (rem_in_rdx && div_in_rdx)
            || (rem_slotless && div_in_rdx)
            || (div_slotless && rem_in_rdx)
        {
            self.divrem_broken_tails.insert(partner_dest);
            return false;
        }
        let div_dead = self
            .state
            .value_use_counts
            .get(div_dest.0 as usize)
            .copied()
            .unwrap_or(0)
            == 0;
        if rem_slotless {
            // Remainder must reach %rax for its acc-flow consumer. Store the
            // quotient first (its store cannot touch %rdx), then move the
            // remainder into %rax.
            self.store_rax_to(&div_dest);
            if use_32bit {
                self.state.emit("    movl %edx, %eax");
            } else {
                self.state.emit("    movq %rdx, %rax");
            }
            self.state.park_acc(rem_dest.0, false);
        } else if div_slotless {
            // Quotient stays in %rax for its acc-flow consumer; store the
            // remainder first (its store cannot touch %rax).
            self.store_rdx_to(&rem_dest, use_32bit);
            self.state.park_acc(div_dest.0, false);
        } else {
            // Canonical order: remainder out of %rdx first (its store cannot
            // touch %rax — see screening), then the quotient store.
            self.store_rdx_to(&rem_dest, use_32bit);
            if !div_dead {
                self.store_rax_to(&div_dest);
            } else {
                self.state.reg_cache.invalidate_acc();
            }
        }
        true
    }

    pub(super) fn emit_int_binop_impl(
        &mut self,
        dest: &Value,
        op: IrBinOp,
        lhs: &Operand,
        rhs: &Operand,
        ty: IrType,
    ) {
        // DE MORGAN SPLIT: an And/Or claimed by the branch split emits
        // NOTHING at its own position — the CondBranch re-emits both
        // recorded comparisons with a short-circuit jump between them.
        // (Only And/Or can be claimed; other BinOps never appear in the
        // skip set, so no opcode check is needed.)
        if self.demorgan_skip.contains(&dest.0) {
            return;
        }
        // The per-function scan only records a uniquely defined unsigned
        // x & Neg(x) pair with a single-use negation. Emit BMI1 BLSI here;
        // the negation itself was suppressed at its earlier definition.
        if op == IrBinOp::And
            && self.bmi1_enabled
            && let Some(source) = self.blsi_fused_and_sources.get(&dest.0).copied()
        {
            assert!(
                self.emit_blsi_direct(dest, &source, ty),
                "a collected BLSI candidate must have BMI1 and a supported unsigned width"
            );
            return;
        }
        if op == IrBinOp::BitTest && self.try_emit_bit_test_flags(dest, lhs, rhs, ty) {
            return;
        }
        let use_32bit = ty == IrType::I32 || ty == IrType::U32;
        let is_unsigned = ty.is_unsigned();
        // The width of a mask applied to a narrow operand. The machine
        // applies the mask at the operand's width, not at the word's: an
        // 8-bit mask spelled in the 64-bit form would leave its bits set
        // above the operand's width, and the AND's zero flag would then
        // answer a different question from the narrow test that follows
        // it. See `emit_alu_reg_direct`.
        let mask_bits = match ty {
            IrType::I8 | IrType::U8 => Some(8),
            IrType::I16 | IrType::U16 => Some(16),
            _ => None,
        };

        // Same-block div/rem pair fusion (compute_i686_divrem_pairs with the
        // X86_64 target). The TAIL of a pair emits nothing — its result was
        // stored by the HEAD's dual-store emission further up in this block
        // (one divq/idivq instead of two: the remainder is free with the
        // quotient on x86). The HEAD emits one divide and stores its own
        // result AND the partner's.
        if matches!(
            op,
            IrBinOp::SDiv | IrBinOp::UDiv | IrBinOp::SRem | IrBinOp::URem
        ) {
            if self.divrem_tail_dests.contains(&dest.0)
                && !self.divrem_broken_tails.contains(&dest.0)
            {
                if std::env::var_os("CCC_DEBUG_DIVREM").is_some() {
                    lccc::cli::stderr_line(format_args!("[DIVREM] tail-skip dest={}", dest.0));
                }
                // Tail: nothing to emit. The accumulator cache makes no
                // claim about this dest (it was never staged through %rax),
                // and its home/slot was written at the head.
                return;
            }
            if self.divrem_broken_tails.contains(&dest.0) {
                // Pair was broken at head-emission time (pathological home
                // combination): both sides emit standalone divisions.
                if std::env::var_os("CCC_DEBUG_DIVREM").is_some() {
                    lccc::cli::stderr_line(format_args!(
                        "[DIVREM] tail-broken dest={} (standalone)",
                        dest.0
                    ));
                }
            } else if let Some(&(partner_dest, partner_from_eax)) =
                self.divrem_head_partners.get(&dest.0)
            {
                if std::env::var_os("CCC_DEBUG_DIVREM").is_some() {
                    lccc::cli::stderr_line(format_args!(
                        "[DIVREM] head-emit dest={} op={:?} partner={} partner_from_eax={}",
                        dest.0, op, partner_dest, partner_from_eax
                    ));
                }
                let fused = self.emit_divrem_pair_head(
                    dest,
                    op,
                    lhs,
                    rhs,
                    ty,
                    partner_dest,
                    partner_from_eax,
                );
                if fused {
                    return;
                }
                // Broken pair: fall through to the standalone path; the
                // partner (tail) was marked broken above.
                if std::env::var_os("CCC_DEBUG_DIVREM").is_some() {
                    lccc::cli::stderr_line(format_args!(
                        "[DIVREM] head-broken dest={} (standalone)",
                        dest.0
                    ));
                }
            }
        }

        // Register-direct path. An XMM-homed dest (integer value the RA
        // parked in an XMM register: bit-punned float words) has no GPR
        // sub-register names — emit_alu_reg_direct would hit
        // phys_reg_name_32's unreachable!(). The accumulator path below
        // handles XMM homes on both loads (operand_to_rax) and the final
        // store (store_rax_to).
        if let Some(dest_phys) = self.dest_reg(dest).filter(|r| !super::emit::is_xmm_reg(*r)) {
            let is_simple_alu = matches!(
                op,
                IrBinOp::Add
                    | IrBinOp::Sub
                    | IrBinOp::And
                    | IrBinOp::Or
                    | IrBinOp::Xor
                    | IrBinOp::Mul
            );
            if is_simple_alu {
                self.emit_alu_reg_direct(
                    op,
                    lhs,
                    rhs,
                    dest_phys,
                    use_32bit,
                    is_unsigned,
                    dest.0,
                    mask_bits,
                );
                return;
            }
            if matches!(op, IrBinOp::Shl | IrBinOp::AShr | IrBinOp::LShr) {
                self.emit_shift_reg_direct(
                    op,
                    lhs,
                    rhs,
                    dest_phys,
                    ty,
                    use_32bit,
                    is_unsigned,
                    dest.0,
                );
                return;
            }
            if matches!(op, IrBinOp::RotateLeft | IrBinOp::RotateRight) {
                // All integer widths lower natively: `rolb`/`rolw`/`roll`/
                // `rolq` rotate at the operand width (the hardware count is
                // `(count & 31) mod width` below 64 bits — measured, and what
                // GCC relies on for bare `rolw %cl`), and the truncation-
                // aware `bit_idioms` pattern produces the sub-word forms.
                if matches!(
                    ty,
                    IrType::I8
                        | IrType::U8
                        | IrType::I16
                        | IrType::U16
                        | IrType::I32
                        | IrType::U32
                        | IrType::I64
                        | IrType::U64
                        | IrType::Ptr
                ) {
                    self.emit_rotate_reg_direct(op, lhs, rhs, dest_phys, ty, dest.0);
                    return;
                }
            }
            if op == IrBinOp::Bzhi && self.bmi2_enabled && is_bzhi_type(ty) {
                self.emit_bzhi_reg_direct(lhs, rhs, dest_phys, use_32bit, dest.0);
                return;
            }
            if op == IrBinOp::BitTest
                && matches!(
                    ty,
                    IrType::I32 | IrType::U32 | IrType::I64 | IrType::U64 | IrType::Ptr
                )
            {
                if self.emit_bit_test_reg_direct(lhs, rhs, dest_phys, use_32bit) {
                    // Definition-writes-home accounting: BT staged the base
                    // into dest_phys and SETC materialised the boolean there.
                    self.note_inplace_compute(dest_phys, dest.0);
                    return;
                }
            }
            if matches!(op, IrBinOp::BitSet | IrBinOp::BitClear | IrBinOp::BitToggle) {
                // BTS/BTR/BTC write the base back, so the register-direct form
                // only claims the cases where staging the base into
                // dest_phys cannot destroy the index (see the emitter); every
                // other shape takes the accumulator path below, which stages
                // through %rax/%rcx and is correct for all widths.
                if self.emit_bit_modify_reg_direct(op, lhs, rhs, dest_phys, ty) {
                    self.note_inplace_compute(dest_phys, dest.0);
                    return;
                }
            }
        }

        if op == IrBinOp::BitTest {
            self.emit_bit_test_acc(dest, lhs, rhs, ty, use_32bit);
            return;
        }

        if matches!(op, IrBinOp::RotateLeft | IrBinOp::RotateRight) {
            // Accumulator rotate for every integer width. The constant form
            // keeps the immediate and never touches %rcx; the variable form
            // needs the count in %cl (staged low-32 by `operand_to_cl`).
            // Sub-word values stage into %eax with their typed load so the
            // zero-extension discipline holds through the rotate, and the
            // 4-byte `store_eax_to` keeps it in the (>=4-byte) slot.
            let width: i64 = match ty {
                IrType::I8 | IrType::U8 => 8,
                IrType::I16 | IrType::U16 => 16,
                IrType::I32 | IrType::U32 => 32,
                IrType::I64 | IrType::U64 | IrType::Ptr => 64,
                _ => 64,
            };
            let acc_typed: &str = match width {
                8 => "al",
                16 => "ax",
                32 => "eax",
                _ => "rax",
            };
            let narrow_load: Option<&str> = match width {
                8 => Some("movzbl"),
                16 => Some("movzwl"),
                _ => None,
            };
            // Stage the lhs into the accumulator at its own width.
            match narrow_load {
                Some(load) => {
                    let staged = match lhs {
                        Operand::Value(v)
                            if self
                                .dest_reg(v)
                                .is_some_and(|r| !super::emit::is_xmm_reg(r)) =>
                        {
                            let src =
                                super::emit::typed_phys_reg_name(self.dest_reg(v).unwrap(), ty);
                            self.state
                                .emit_fmt(format_args!("    {} %{}, %eax", load, src));
                            true
                        }
                        Operand::Value(v)
                            if !self.state.is_alloca(v.0)
                                && self.dest_reg(v).is_none()
                                && self.state.get_slot(v.0).is_some() =>
                        {
                            let slot = self.state.get_slot(v.0).unwrap();
                            let sref = self.slot_ref(slot.0);
                            self.state
                                .emit_fmt(format_args!("    {} {}, %eax", load, sref));
                            true
                        }
                        _ => false,
                    };
                    if !staged {
                        // Constants and exotic sources: generic staging then
                        // re-establish the zero-extension in place.
                        self.operand_to_eax(lhs);
                        self.state
                            .emit_fmt(format_args!("    {} %{}, %eax", load, acc_typed));
                    }
                }
                None => {
                    if width == 32 {
                        self.operand_to_eax(lhs);
                    } else {
                        self.operand_to_rax(lhs);
                    }
                }
            }
            let mnem = super::emit::rotate_mnemonic_width(op, width as u32);
            match Self::const_as_imm32(rhs) {
                Some(imm) => {
                    let amount = (imm as i64).rem_euclid(width);
                    if amount != 0 {
                        if self.bmi2_enabled
                            && super::isel::rorx_allowed()
                            && (width == 32 || width == 64)
                        {
                            let ror_amount = match op {
                                IrBinOp::RotateLeft => (width - amount) % width,
                                IrBinOp::RotateRight => amount,
                                _ => amount,
                            };
                            // amount != 0 above proves ror_amount != 0 (and a
                            // hypothetical 0 is still a correct no-op: the
                            // value is already in acc, `rorx $0` the identity).
                            debug_assert!(ror_amount != 0);
                            let ror_mnem = if width == 32 { "rorxl" } else { "rorxq" };
                            // acc_typed is al/ax/eax/rax, but rorx needs 3-operand form with src==dst
                            // For accumulator path, src and dst are same accumulator.
                            self.state.emit_fmt(format_args!(
                                "    {} ${}, %{}, %{}",
                                ror_mnem, ror_amount, acc_typed, acc_typed
                            ));
                        } else {
                            self.state
                                .emit_fmt(format_args!("    {} ${}, %{}", mnem, amount, acc_typed));
                        }
                    }
                }
                None => {
                    self.operand_to_cl(rhs);
                    self.state
                        .emit_fmt(format_args!("    {} %cl, %{}", mnem, acc_typed));
                }
            }
            self.state.reg_cache.invalidate_acc();
            if width == 64 {
                self.store_rax_to(dest);
            } else {
                if width == 32 {
                    // Normalize the upper half for a signed 32-bit result:
                    // the rotate can place any bit at bit 31. No-op when
                    // unsigned. Sub-word results keep zero-extended homes.
                    self.emit_sext32_for_value("eax", "rax", is_unsigned, dest.0);
                }
                self.store_eax_to(dest);
            }
            return;
        }

        // Accumulator-based fallback: try immediate optimizations first
        if self.try_emit_acc_immediate(dest, op, lhs, rhs, ty, use_32bit, is_unsigned) {
            return;
        }

        // Memory-destination ALU: for in-place updates (a op= expr) where dest/lhs share
        // a stack slot. Emits `op %reg, mem` or `op $imm, mem` which does NOT modify
        // any register — breaks the serial %rax dependency chain for ILP.
        // Works for Add, Sub, And, Or, Xor (all have reg/imm-to-memory forms on x86).
        let mem_dest_mnem = match op {
            IrBinOp::Add => Some("add"),
            IrBinOp::Sub => Some("sub"),
            IrBinOp::And => Some("and"),
            IrBinOp::Or => Some("or"),
            IrBinOp::Xor => Some("xor"),
            _ => None,
        };
        if let Some(mnem) = mem_dest_mnem {
            if let Operand::Value(lhs_val) = lhs {
                if self.dest_reg(dest).is_none() && self.dest_reg(lhs_val).is_none() {
                    if let (Some(dest_slot), Some(lhs_slot)) =
                        (self.state.get_slot(dest.0), self.state.get_slot(lhs_val.0))
                    {
                        if dest_slot.0 == lhs_slot.0 {
                            // Width guard: the 64-bit `opq %reg/$imm, mem`
                            // forms read AND write 8 bytes. A 4-byte small
                            // slot must only be touched by the 32-bit form;
                            // fall through to the register path otherwise
                            // (I8/I16 ALU ops have use_32bit == false).
                            let dest_is_small = self.state.is_small_slot(dest.0);
                            // A 32-bit memory update of an 8-byte signed
                            // home leaves its old upper half untouched. If a
                            // wide consumer needs the canonical sign, use the
                            // accumulator path and its shared extending store.
                            let needs_canonical_store = use_32bit
                                && !is_unsigned
                                && !dest_is_small
                                && self.needs_sext_values.contains(&dest.0);
                            if (!dest_is_small || use_32bit) && !needs_canonical_store {
                                let sref = self.slot_ref(dest_slot.0);
                                // Try register source: op %reg, mem
                                if let Some(rhs_phys) = self
                                    .operand_reg(rhs)
                                    .filter(|r| !super::emit::is_xmm_reg(*r))
                                {
                                    if use_32bit {
                                        let rhs_32 = super::emit::phys_reg_name_32(rhs_phys);
                                        self.state.emit_fmt(format_args!(
                                            "    {}l %{}, {}",
                                            mnem, rhs_32, sref
                                        ));
                                    } else {
                                        let rhs_64 = super::emit::phys_reg_name(rhs_phys);
                                        self.state.emit_fmt(format_args!(
                                            "    {}q %{}, {}",
                                            mnem, rhs_64, sref
                                        ));
                                    }
                                    // The MEMORY holding dest/lhs changed; a prior
                                    // `store_rax_to` may have cached dest/lhs in the
                                    // accumulator, which now holds a stale value.
                                    // The register source is untouched, so only the
                                    // memory-backed ids are invalidated.
                                    self.invalidate_cache_for_values(&[dest.0, lhs_val.0]);
                                    return;
                                }
                                // Try immediate source: op $imm, mem
                                if let Some(imm) = Self::const_as_imm32_typed(rhs, use_32bit) {
                                    if use_32bit {
                                        self.state.emit_fmt(format_args!(
                                            "    {}l ${}, {}",
                                            mnem, imm, sref
                                        ));
                                    } else {
                                        self.state.emit_fmt(format_args!(
                                            "    {}q ${}, {}",
                                            mnem, imm, sref
                                        ));
                                    }
                                    self.invalidate_cache_for_values(&[dest.0, lhs_val.0]);
                                    return;
                                }
                            } // width guard
                        }
                    }
                }
            }
        }

        // Memory-operand optimization: for ALU ops with memory source form,
        // use memory source directly instead of loading rhs into %rcx first.
        // Pattern: addq -N(%rbp), %rax  (saves one movq load instruction)
        // For Mul: imull -N(%rbp), %eax  (2-operand form, does NOT use rdx)
        // Extends to And/Or/Xor which have identical instruction forms.
        let mem_op_mnem = match op {
            IrBinOp::Add => Some("add"),
            IrBinOp::Sub => Some("sub"),
            IrBinOp::Mul => Some("imul"),
            IrBinOp::And => Some("and"),
            IrBinOp::Or => Some("or"),
            IrBinOp::Xor => Some("xor"),
            _ => None,
        };
        if let Some(mnem) = mem_op_mnem {
            if let Operand::Value(rhs_val) = rhs {
                // Check if rhs has a stack slot and is NOT register-allocated.
                // An alloca's stack slot IS its data, but the alloca's VALUE is its
                // ADDRESS (a pointer), so folding an alloca as a memory source here
                // (`opq slot, %rax`) would read the array's first element instead of
                // adding the base address. Skip allocas so the general path below
                // materializes them with `lea` (value_to_reg/operand_to_rax).
                // Width guard: the 64-bit `opq mem, %rax` form reads 8 bytes;
                // a 4-byte small slot may only be folded with the 32-bit form.
                if self.dest_reg(&rhs_val).is_none()
                    && !self.state.is_alloca(rhs_val.0)
                    && (use_32bit || !self.state.is_small_slot(rhs_val.0))
                {
                    // ACC-RESIDENT SOURCE (slot-independent): the accumulator
                    // may already hold rhs_val (its own computation, or a
                    // historical `store_eax_to` park). Folding the slot in
                    // that state is an exposed store-to-load forward
                    // (measured ~5% end-to-end on sha256_transform's MAJ
                    // chain) — and staging lhs into %eax first would destroy
                    // the resident copy. Consume %eax in place instead,
                    // sourcing the OTHER operand without touching the
                    // accumulator: immediate, register home, or %ecx staging.
                    // Sub is excluded: `sub src, %eax` would compute rhs-lhs,
                    // not lhs-rhs (non-commutative).
                    // The check is deliberately UNGATED from the slot lookup
                    // below: an acc-hinted sole-consumer value (the commuted
                    // RHS class, is_safe_sole_consumer) has NO slot — its
                    // slot was the write-only park this arm makes redundant —
                    // and the acc residency is a complete source of truth on
                    // its own (the cache entry was set by the producer's
                    // store, nothing between the adjacent def and this
                    // consumer can have evicted it without the cache knowing).
                    if !matches!(op, IrBinOp::Sub) && self.state.acc_has_verified(rhs_val.0, false)
                    {
                        let suffix = if use_32bit { "l" } else { "q" };
                        let acc = if use_32bit { "eax" } else { "rax" };
                        let src_reg = if let Some(imm) = Self::const_as_imm32_typed(lhs, use_32bit)
                        {
                            self.state.emit_fmt(format_args!(
                                "    {}{} ${}, %{}",
                                mnem, suffix, imm, acc
                            ));
                            if use_32bit {
                                self.emit_implicit_sext32_for_value(
                                    "eax",
                                    "rax",
                                    is_unsigned,
                                    dest.0,
                                );
                                self.store_eax_to(dest);
                            } else {
                                self.store_rax_to(dest);
                            }
                            return;
                        } else if let Some(lreg) = self
                            .operand_reg(lhs)
                            .filter(|r| !super::emit::is_xmm_reg(*r))
                        {
                            let name = if use_32bit {
                                super::emit::phys_reg_name_32(lreg)
                            } else {
                                super::emit::phys_reg_name(lreg)
                            };
                            self.state.emit_fmt(format_args!(
                                "    {}{} %{}, %{}",
                                mnem, suffix, name, acc
                            ));
                            if use_32bit {
                                self.emit_implicit_sext32_for_value(
                                    "eax",
                                    "rax",
                                    is_unsigned,
                                    dest.0,
                                );
                                self.store_eax_to(dest);
                            } else {
                                self.store_rax_to(dest);
                            }
                            return;
                        } else {
                            // %ecx staging: the last resort that still
                            // avoids the exposed forward. The staging
                            // never writes %rax, so the resident copy
                            // survives to be consumed here.
                            self.operand_to_rcx(lhs);
                            "ecx"
                        };
                        let src_name = if use_32bit { src_reg } else { "rcx" };
                        self.state.emit_fmt(format_args!(
                            "    {}{} %{}, %{}",
                            mnem, suffix, src_name, acc
                        ));
                        if use_32bit {
                            self.emit_implicit_sext32_for_value("eax", "rax", is_unsigned, dest.0);
                            self.store_eax_to(dest);
                        } else {
                            self.store_rax_to(dest);
                        }
                        return;
                    }
                    // Slot-homed (and NOT acc-resident): fold the slot as a
                    // memory source — the historical path.
                    if let Some(slot) = self.state.get_slot(rhs_val.0) {
                        if use_32bit {
                            self.operand_to_eax(lhs);
                        } else {
                            self.operand_to_rax(lhs);
                        }
                        let sref = self.slot_ref(slot.0);
                        if use_32bit {
                            self.state
                                .emit_fmt(format_args!("    {}l {}, %eax", mnem, sref));
                            self.emit_implicit_sext32_for_value("eax", "rax", is_unsigned, dest.0);
                            self.store_eax_to(dest);
                        } else {
                            self.state
                                .emit_fmt(format_args!("    {}q {}, %rax", mnem, sref));
                            self.store_rax_to(dest);
                        }
                        return;
                    }
                }
            }
            // Also try memory-operand for lhs (swap: rhs to rax, lhs from memory)
            // for commutative ops: Add, Mul, And, Or, Xor (NOT Sub — non-commutative).
            // Same alloca caveat as above: an alloca lhs is a base-address pointer and
            // must NOT be folded as a memory source (that would read its data, not its
            // address).
            let is_commutative = !matches!(op, IrBinOp::Sub);
            if is_commutative {
                if let Operand::Value(lhs_val) = lhs {
                    // Width guard mirrors the rhs path: the 64-bit form reads
                    // 8 bytes from the slot, which a small slot cannot serve.
                    if self.dest_reg(&lhs_val).is_none()
                        && !self.state.is_alloca(lhs_val.0)
                        && (use_32bit || !self.state.is_small_slot(lhs_val.0))
                    {
                        // ACC-RESIDENT SOURCE (the commutative mirror of the
                        // rhs path above, equally slot-independent): the
                        // accumulator holds lhs_val; consume it in place and
                        // source rhs without touching the accumulator.
                        // `op src, %eax` computes rhs OP lhs — equal to
                        // lhs OP rhs for every commutative op that reaches
                        // here (Sub is excluded above). An acc-hinted
                        // sole-consumer lhs has no slot (the commuted-RHS
                        // class of is_safe_sole_consumer never got one), so
                        // the residency check must not require one.
                        if self.state.acc_has_verified(lhs_val.0, false) {
                            let suffix = if use_32bit { "l" } else { "q" };
                            let acc = if use_32bit { "eax" } else { "rax" };
                            if let Some(imm) = Self::const_as_imm32_typed(rhs, use_32bit) {
                                self.state.emit_fmt(format_args!(
                                    "    {}{} ${}, %{}",
                                    mnem, suffix, imm, acc
                                ));
                                if use_32bit {
                                    self.emit_implicit_sext32_for_value(
                                        "eax",
                                        "rax",
                                        is_unsigned,
                                        dest.0,
                                    );
                                    self.store_eax_to(dest);
                                } else {
                                    self.store_rax_to(dest);
                                }
                                return;
                            }
                            if let Some(rreg) = self
                                .operand_reg(rhs)
                                .filter(|r| !super::emit::is_xmm_reg(*r))
                            {
                                let name = if use_32bit {
                                    super::emit::phys_reg_name_32(rreg)
                                } else {
                                    super::emit::phys_reg_name(rreg)
                                };
                                self.state.emit_fmt(format_args!(
                                    "    {}{} %{}, %{}",
                                    mnem, suffix, name, acc
                                ));
                                if use_32bit {
                                    self.emit_implicit_sext32_for_value(
                                        "eax",
                                        "rax",
                                        is_unsigned,
                                        dest.0,
                                    );
                                    self.store_eax_to(dest);
                                } else {
                                    self.store_rax_to(dest);
                                }
                                return;
                            }
                            // %ecx staging (never writes %rax).
                            self.operand_to_rcx(rhs);
                            let src_name = if use_32bit { "ecx" } else { "rcx" };
                            self.state.emit_fmt(format_args!(
                                "    {}{} %{}, %{}",
                                mnem, suffix, src_name, acc
                            ));
                            if use_32bit {
                                self.emit_implicit_sext32_for_value(
                                    "eax",
                                    "rax",
                                    is_unsigned,
                                    dest.0,
                                );
                                self.store_eax_to(dest);
                            } else {
                                self.store_rax_to(dest);
                            }
                            return;
                        }
                        // Slot-homed (and NOT acc-resident): fold the slot.
                        if let Some(slot) = self.state.get_slot(lhs_val.0) {
                            if use_32bit {
                                self.operand_to_eax(rhs);
                            } else {
                                self.operand_to_rax(rhs);
                            }
                            let sref = self.slot_ref(slot.0);
                            if use_32bit {
                                self.state
                                    .emit_fmt(format_args!("    {}l {}, %eax", mnem, sref));
                                self.emit_implicit_sext32_for_value(
                                    "eax",
                                    "rax",
                                    is_unsigned,
                                    dest.0,
                                );
                                self.store_eax_to(dest);
                            } else {
                                self.state
                                    .emit_fmt(format_args!("    {}q {}, %rax", mnem, sref));
                                self.store_rax_to(dest);
                            }
                            return;
                        }
                    }
                }
            }
        }

        // Immediate multiply: `imull $imm, %eax, %eax` (3-operand immediate
        // form) is one instruction and needs no scratch register, versus the
        // two-instruction `movq $imm, %rcx; imull %ecx, %eax` general path.
        // IMUL with imm32 sign-extends the immediate; for the 32-bit form any
        // 32-bit bit pattern yields the correct low 32 bits (N ≡ -1 mod 2^32),
        // so the typed helper's unsigned extension is sound there. The 64-bit
        // form is restricted to the signed i32 range.
        if op == IrBinOp::Mul {
            let imm = Self::const_as_imm32_typed(rhs, use_32bit);
            if let Some(imm) = imm {
                // A non-scratch register-homed lhs allows both GCC-parity
                // forms with NO accumulator staging: ×(2^k±1) selects LEA
                // (`leal (%r11d,%r11d,2), %eax` for ×3/×5/×9), everything
                // else the three-operand imul (`imull $7, %r11d, %eax`) —
                // the source register and destination may differ. The old
                // path staged the lhs into %eax first (csv main:
                // `movq %r11,%rax; leal (%eax,%eax,2), %eax` = 2 insns
                // where GCC emits 1). LEA scale = imm-1 ∈ {2,4,8}; the
                // 32-bit form's wraparound matches imull exactly.
                let src_home = match lhs {
                    Operand::Value(v) => self
                        .reg_assignments
                        .get(&v.0)
                        .copied()
                        .filter(|&r| {
                            let name = super::emit::phys_reg_name(r);
                            !super::emit::is_xmm_reg(r)
                                && name != "rax"
                                && name != "rcx"
                                && name != "rdx"
                        })
                        .map(|r| {
                            if use_32bit {
                                super::emit::phys_reg_name_32(r).to_string()
                            } else {
                                super::emit::phys_reg_name(r).to_string()
                            }
                        }),
                    _ => None,
                };
                if let Some(src) = src_home {
                    let lea_scale = match imm {
                        3 => Some(2),
                        5 => Some(4),
                        9 => Some(8),
                        _ => None,
                    };
                    if let Some(scale) = lea_scale {
                        if use_32bit {
                            self.state.emit_fmt(format_args!(
                                "    leal (%{s},%{s},{}), %eax",
                                scale,
                                s = src
                            ));
                            self.emit_implicit_sext32_for_value("eax", "rax", is_unsigned, dest.0);
                            self.store_eax_to(dest);
                        } else {
                            self.state.emit_fmt(format_args!(
                                "    leaq (%{s},%{s},{}), %rax",
                                scale,
                                s = src
                            ));
                            self.store_rax_to(dest);
                        }
                        return;
                    }
                    if use_32bit {
                        self.state
                            .emit_fmt(format_args!("    imull ${}, %{}, %eax", imm, src));
                        self.emit_implicit_sext32_for_value("eax", "rax", is_unsigned, dest.0);
                        self.store_eax_to(dest);
                    } else {
                        self.state
                            .emit_fmt(format_args!("    imulq ${}, %{}, %rax", imm, src));
                        self.store_rax_to(dest);
                    }
                    return;
                }
                if use_32bit {
                    self.operand_to_eax(lhs);
                    self.state
                        .emit_fmt(format_args!("    imull ${}, %eax, %eax", imm));
                    self.emit_implicit_sext32_for_value("eax", "rax", is_unsigned, dest.0);
                    self.store_eax_to(dest);
                } else {
                    self.operand_to_rax(lhs);
                    self.state
                        .emit_fmt(format_args!("    imulq ${}, %rax, %rax", imm));
                    self.store_rax_to(dest);
                }
                return;
            }
        }

        // General case: load lhs to rax, rhs to rcx.
        //
        // Two source-direct shortcuts avoid the rcx staging copy entirely:
        //   1. Commutative-eligible immediates (Add/Sub/And/Or/Xor and the
        //      `imull $imm` form above) emit `op $imm, %eax` directly.
        //   2. A register-homed rhs (not rax itself — lhs just landed there)
        //      emits `op %rhs, %eax` straight from its home register.
        // Before this, every scalar add in a loop paid `movl %rN, %ecx`
        // (loop_patterns prefix-sum remainder: 9 → 7 instructions/element).
        // Div/rem keep the rcx contract (idiv reads it); shifts need %cl.
        let alu_reg_direct: Option<String> = match (op, rhs) {
            (
                IrBinOp::Add
                | IrBinOp::Sub
                | IrBinOp::Mul
                | IrBinOp::And
                | IrBinOp::Or
                | IrBinOp::Xor,
                Operand::Value(v),
            ) => self
                .reg_assignments
                .get(&v.0)
                .copied()
                // Only NON-SCRATCH homes qualify: the emitter uses rax/rcx/rdx
                // as internal scratch (Select's `movq $0,%rcx; cmoveq`,
                // accumulator staging), which can clobber a statically-homed
                // value between its def and this use — `reg_assignments` is a
                // point-insensitive map, so trusting a scratch-register home
                // here miscompiled `(h^v)*K` when K was homed %rcx
                // (bitops_builtins: mix() returned garbage). Callee-saved and
                // rsi/rdi/r8-r11 homes are RA-managed end-to-end and safe.
                .filter(|&r| {
                    let name = super::emit::phys_reg_name(r);
                    !super::emit::is_xmm_reg(r) && name != "rax" && name != "rcx" && name != "rdx"
                })
                .map(|r| {
                    if use_32bit {
                        super::emit::phys_reg_name_32(r).to_string()
                    } else {
                        super::emit::phys_reg_name(r).to_string()
                    }
                }),
            _ => None,
        };
        let alu_imm_direct: Option<i64> = match op {
            IrBinOp::Add | IrBinOp::Sub | IrBinOp::And | IrBinOp::Or | IrBinOp::Xor => match rhs {
                Operand::Const(c) => c
                    .to_i64()
                    .filter(|&imm| imm >= i32::MIN as i64 && imm <= i32::MAX as i64),
                _ => None,
            },
            _ => None,
        };
        if let Some(reg_name) = alu_reg_direct {
            if use_32bit {
                self.operand_to_eax(lhs);
            } else {
                self.operand_to_rax(lhs);
            }
            match op {
                IrBinOp::Add | IrBinOp::Sub | IrBinOp::Mul => {
                    let mnem = match op {
                        IrBinOp::Add => "add",
                        IrBinOp::Sub => "sub",
                        IrBinOp::Mul => "imul",
                        _ => unreachable!("unexpected i64 binop: {:?}", op),
                    };
                    if use_32bit {
                        self.state
                            .emit_fmt(format_args!("    {}l %{}, %eax", mnem, reg_name));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    {}q %{}, %rax", mnem, reg_name));
                    }
                }
                IrBinOp::And => {
                    if use_32bit {
                        self.state
                            .emit_fmt(format_args!("    andl %{}, %eax", reg_name));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    andq %{}, %rax", reg_name));
                    }
                }
                IrBinOp::Or => {
                    if use_32bit {
                        self.state
                            .emit_fmt(format_args!("    orl %{}, %eax", reg_name));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    orq %{}, %rax", reg_name));
                    }
                }
                IrBinOp::Xor => {
                    if use_32bit {
                        self.state
                            .emit_fmt(format_args!("    xorl %{}, %eax", reg_name));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    xorq %{}, %rax", reg_name));
                    }
                }
                _ => unreachable!("register-direct path gated to ALU ops"),
            }
            self.state.reg_cache.invalidate_acc();
            if use_32bit {
                self.emit_implicit_sext32_for_value("eax", "rax", is_unsigned, dest.0);
                self.store_eax_to(dest);
            } else {
                self.store_rax_to(dest);
            }
            return;
        }
        if let Some(imm) = alu_imm_direct {
            if use_32bit {
                self.operand_to_eax(lhs);
            } else {
                self.operand_to_rax(lhs);
            }
            let mnem = match op {
                IrBinOp::Add => "add",
                IrBinOp::Sub => "sub",
                IrBinOp::And => "and",
                IrBinOp::Or => "or",
                IrBinOp::Xor => "xor",
                _ => unreachable!("imm-direct path gated to ALU ops"),
            };
            if use_32bit {
                self.state
                    .emit_fmt(format_args!("    {}l ${}, %eax", mnem, imm));
            } else {
                self.state
                    .emit_fmt(format_args!("    {}q ${}, %rax", mnem, imm));
            }
            self.state.reg_cache.invalidate_acc();
            if use_32bit {
                self.emit_implicit_sext32_for_value("eax", "rax", is_unsigned, dest.0);
                self.store_eax_to(dest);
            } else {
                self.store_rax_to(dest);
            }
            return;
        }
        if use_32bit {
            self.operand_to_eax(lhs);
        } else {
            self.operand_to_rax(lhs);
        }
        self.operand_to_rcx(rhs);

        match op {
            IrBinOp::Add
            | IrBinOp::Sub
            | IrBinOp::Mul
            | IrBinOp::And
            | IrBinOp::Or
            | IrBinOp::Xor => {
                let mnem = match op {
                    IrBinOp::Add => "add",
                    IrBinOp::Sub => "sub",
                    IrBinOp::Mul => "imul",
                    IrBinOp::And => "and",
                    IrBinOp::Or => "or",
                    _ => "xor",
                };
                if use_32bit {
                    self.state
                        .emit_fmt(format_args!("    {}l %ecx, %eax", mnem));
                } else {
                    self.state
                        .emit_fmt(format_args!("    {}q %rcx, %rax", mnem));
                }
            }
            IrBinOp::SDiv | IrBinOp::UDiv | IrBinOp::SRem | IrBinOp::URem => {
                self.emit_divrem_reg(op, ty, use_32bit)
            }
            IrBinOp::Shl | IrBinOp::AShr | IrBinOp::LShr => {
                // Subword right shifts (I8/U8/I16/U16) must normalize the low
                // 8/16 bits into 32 bits before shifting right, because prior
                // narrow arithmetic/left shifts may leave dirty upper bits in
                // the backing GPR.
                let subword_rshift = matches!(op, IrBinOp::LShr | IrBinOp::AShr)
                    && matches!(ty, IrType::I8 | IrType::U8 | IrType::I16 | IrType::U16);
                if subword_rshift {
                    self.emit_subword_rshift_extend(super::emit::R_RAX, ty, op);
                }
                let shift_32bit = use_32bit || subword_rshift;
                // Count already in %rcx, lhs in %rax: on Intel the VEX
                // form is 1 µop against 2–3 for `shl %cl` (uops.info
                // SHL_R64_CL vs SHLX_R64_R64_R64); on Zen both are 1 µop and
                // the legacy encoding is shorter (tune row decides).
                if self.tune.prefer_shlx(self.bmi2_enabled) {
                    let (x32, x64) = super::emit::shiftx_mnemonic(op);
                    if shift_32bit {
                        self.state
                            .emit_fmt(format_args!("    {} %ecx, %eax, %eax", x32));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    {} %rcx, %rax, %rax", x64));
                    }
                } else {
                    let (mnem32, mnem64) = shift_mnemonic(op);
                    if shift_32bit {
                        self.state
                            .emit_fmt(format_args!("    {} %cl, %eax", mnem32));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    {} %cl, %rax", mnem64));
                    }
                }
                if subword_rshift && op == IrBinOp::AShr {
                    self.emit_sext32_for_value("eax", "rax", false, dest.0);
                }
            }
            IrBinOp::BitTest => unreachable!("BitTest handled by native BT fallback"),
            IrBinOp::BitSet | IrBinOp::BitClear | IrBinOp::BitToggle => {
                self.emit_bit_modify_acc(op, ty)
            }
            IrBinOp::Bzhi => self.emit_bzhi_acc(use_32bit),
            IrBinOp::UMulHigh | IrBinOp::SMulHigh => self.emit_mul_high_acc(op, use_32bit),
            // Rotates of every integer width are emitted above
            // (register-direct or accumulator, both width-aware); this arm
            // is structurally dead for well-typed IR.
            IrBinOp::RotateLeft | IrBinOp::RotateRight => {
                unreachable!("rotate handled above (register-direct or accumulator)")
            }
        }

        self.state.reg_cache.invalidate_acc();
        if use_32bit {
            self.emit_implicit_sext32_for_value("eax", "rax", is_unsigned, dest.0);
            self.store_eax_to(dest);
        } else {
            self.store_rax_to(dest);
        }
    }

    /// Accumulator-path BitTest. Subword widths have no native BT form, so
    /// the index is reduced modulo the IR width and the 32-bit BT form reads
    /// the base's low 8/16 bits; 32/64-bit widths use their native BT form.
    fn emit_bit_test_acc(
        &mut self,
        dest: &Value,
        lhs: &Operand,
        rhs: &Operand,
        ty: IrType,
        use_32bit: bool,
    ) {
        let bits = (ty.size() * 8) as u32;
        debug_assert!(matches!(bits, 8 | 16 | 32 | 64));
        if bits >= 32 {
            // Native widths: shared staging (fresh homes in place, scratch
            // otherwise) and the zero idiom whenever %rax stays free.
            self.emit_bit_test_into_rax(lhs, rhs, use_32bit, "setc");
            self.store_rax_to(dest);
            return;
        }
        // Subword BT has no native form: the base's low 8/16 bits are the
        // whole IR value, read through the 32-bit form, with the index
        // reduced modulo the IR width (staged through %rcx when variable).
        self.emit_load_operand(lhs);
        if let Some(imm) = Self::const_as_imm32(rhs) {
            let bit = (imm as u32) % bits;
            self.state.emit_fmt(format_args!("    btl ${bit}, %eax"));
        } else {
            self.operand_to_rcx(rhs);
            self.state
                .emit_fmt(format_args!("    andl ${}, %ecx", bits - 1));
            self.state.emit("    btl %ecx, %eax");
        }
        self.state.emit("    setc %al");
        self.state.emit("    movzbl %al, %eax");
        self.store_rax_to(dest);
    }

    /// The x86 mnemonic for one of the three bit-modify operations.  `bts`,
    /// `btr` and `btc` all write the base operand back and all read the index
    /// modulo the operand width, so the only difference between the three
    /// lowerings is this table.
    fn bit_modify_mnemonic(op: IrBinOp) -> &'static str {
        match op {
            IrBinOp::BitSet => "bts",
            IrBinOp::BitClear => "btr",
            _ => "btc",
        }
    }

    /// `BitSet`/`BitClear`/`BitToggle` register-direct: stage the base into `dest_phys`
    /// and let `bts`/`btr` write the modified base there.  Unlike BT — which
    /// only reads its base and writes CF — the bit-modify forms write the
    /// base operand, so the staging move must not destroy the index:
    ///
    /// * an index homed in `dest_phys` itself is refused (the base move would
    ///   overwrite it before the instruction reads it), as is one with no home
    ///   when `dest_phys` is `%rcx` (the homeless index stages through `%rcx`);
    /// * an XMM-homed base is refused, like the ALU register-direct form:
    ///   `phys_reg_name_32` has no name for it.
    ///
    /// Returning `false` lets the caller fall through to the accumulator path,
    /// which stages through `%rax`/`%rcx` and is correct for every width.
    fn emit_bit_modify_reg_direct(
        &mut self,
        op: IrBinOp,
        base: &Operand,
        index: &Operand,
        dest_phys: PhysReg,
        ty: IrType,
    ) -> bool {
        // 8/16-bit operations have no register-direct bit-modify form here:
        // the shared `use_32bit`/sext plumbing is written for 32/64.  The
        // accumulator path owns the narrow widths and reduces the index modulo
        // the operation width (see `IrBinOp::BitSet`).
        let use_32bit = match ty {
            IrType::I32 | IrType::U32 => true,
            IrType::I64 | IrType::U64 | IrType::Ptr => false,
            _ => return false,
        };
        let base_homed_in_xmm = match base {
            Operand::Value(v) => self
                .reg_assignments
                .get(&v.0)
                .is_some_and(|r| super::emit::is_xmm_reg(*r)),
            _ => false,
        };
        if base_homed_in_xmm {
            return false;
        }
        let own_idx_reg = match index {
            Operand::Value(v) => self
                .reg_assignments
                .get(&v.0)
                .copied()
                .filter(|r| !super::emit::is_xmm_reg(*r)),
            _ => None,
        };
        if own_idx_reg == Some(dest_phys) {
            return false;
        }
        let dest64 = super::emit::phys_reg_name(dest_phys);
        if own_idx_reg.is_none() && dest64 == "rcx" {
            return false;
        }
        self.operand_to_callee_reg(base, dest_phys);
        let mnemonic = Self::bit_modify_mnemonic(op);
        if let Some(imm) = Self::const_as_imm32(index) {
            // Reduce explicitly: an index of W or more is defined by the
            // operation's contract, and the emitted immediate then documents
            // the bit instead of leaning on the hardware's count mask.
            let width = if use_32bit { 32i64 } else { 64 };
            let bit = i64::from(imm as u32 as i32).rem_euclid(width);
            let (mnem, dst) = if use_32bit {
                (
                    format!("{mnemonic}l"),
                    super::emit::phys_reg_name_32(dest_phys),
                )
            } else {
                (format!("{mnemonic}q"), dest64)
            };
            self.state
                .emit_fmt(format_args!("    {mnem} ${bit}, %{dst}"));
        } else {
            let idx_name = match own_idx_reg {
                Some(reg) => {
                    if use_32bit {
                        super::emit::phys_reg_name_32(reg)
                    } else {
                        super::emit::phys_reg_name(reg)
                    }
                }
                None => {
                    self.operand_to_rcx(index);
                    if use_32bit { "ecx" } else { "rcx" }
                }
            };
            let (mnem, dst) = if use_32bit {
                (
                    format!("{mnemonic}l"),
                    super::emit::phys_reg_name_32(dest_phys),
                )
            } else {
                (format!("{mnemonic}q"), dest64)
            };
            self.state
                .emit_fmt(format_args!("    {mnem} %{idx_name}, %{dst}"));
        }
        self.state.reg_cache.invalidate_acc();
        true
    }

    /// `BitSet`/`BitClear` on the accumulator path: the base is in `%rax`
    /// (`%eax` for I32/U32) and the index in `%rcx`, both staged by the
    /// shared sequence above, and the shared postlude stores `%rax`.
    ///
    /// `bts`/`btr` exist at 16, 32 and 64 bits and read the index modulo the
    /// operand width, which is exactly the operation's contract.  The 8-bit
    /// width has no `btsb`, so it reduces the index to three bits and uses the
    /// 64-bit form: the extra index reduction is the same modulo-8 the
    /// operation specifies, and the untouched bits above bit 7 are the same
    /// container garbage the pre-existing shift/OR sequence left there (every
    /// consumer of an I8 value reads it through its truncating name).
    fn emit_bit_modify_acc(&mut self, op: IrBinOp, ty: IrType) {
        let mnemonic = Self::bit_modify_mnemonic(op);
        match ty.size() {
            8 => self
                .state
                .emit_fmt(format_args!("    {mnemonic}q %rcx, %rax")),
            4 => self
                .state
                .emit_fmt(format_args!("    {mnemonic}l %ecx, %eax")),
            2 => self
                .state
                .emit_fmt(format_args!("    {mnemonic}w %cx, %ax")),
            _ => {
                self.state.emit("    andl $7, %ecx");
                self.state
                    .emit_fmt(format_args!("    {mnemonic}q %rcx, %rax"));
            }
        }
        self.state.reg_cache.invalidate_acc();
    }

    /// Invalidate acc/sec cache entries that claim to hold one of `ids`. Used
    /// after in-place memory updates (`op %reg/imm, mem`): the registers are
    /// unchanged, but the memory those ids live in is now different, so a
    /// cached register copy of them is stale.
    fn invalidate_cache_for_values(&mut self, ids: &[u32]) {
        if let Some(e) = self.state.reg_cache.acc {
            if ids.contains(&e.value_id) {
                self.state.reg_cache.invalidate_acc();
            }
        }
        if let Some(e) = self.state.reg_cache.sec {
            if ids.contains(&e.value_id) {
                self.state.reg_cache.invalidate_sec();
            }
        }
    }

    /// Fused multiply-add: add_dest = acc + (mul_lhs * mul_rhs).
    ///
    /// Emits a 3-instruction sequence: load one mul operand to %eax, multiply
    /// by the other (memory-source or register-source), then add %eax to the
    /// accumulator (register-dest or memory-dest).
    pub(super) fn emit_fused_mul_add_impl(
        &mut self,
        mul_dest: &Value,
        mul_lhs: &Operand,
        mul_rhs: &Operand,
        acc: &Operand,
        add_dest: &Value,
        ty: IrType,
    ) {
        if matches!(ty, IrType::F32 | IrType::F64) {
            self.emit_scalar_fma231(mul_lhs, mul_rhs, acc, add_dest, ty);
            return;
        }
        let use_32bit = ty == IrType::I32 || ty == IrType::U32;

        // v12 Fix B improvement 1: 3-operand immediate multiply from a
        // register-homed lhs — `imull $imm, %lhs, %eax` — drops the leading
        // `movl %lhs, %eax` entirely. Only fires when lhs is a register-homed
        // GPR (so the 3-operand form reads it in place) and rhs is a constant
        // that fits in imm32. Order matters: try this BEFORE the memory-source
        // and operand_to_eax paths so the register-homed lhs is not staged.
        if let Operand::Value(lhs_val) = mul_lhs {
            // Home-freshness gate (see emit.rs home_fresh): the 3-operand
            // form reads the LHS in place from its home — only sound while
            // the register provably still holds that value. A stale home
            // (the accumulator emitter reuses destination registers in
            // place for derived values) falls through to the general path,
            // which stages the LHS through the reload machinery (kernel
            // 6.18.50 free_area_init_node: the fused mul-add consumed the
            // zone POINTER as the loop index).
            if let Some(lhs_reg) = self
                .fresh_home_of(lhs_val.0)
                .filter(|r| !super::emit::is_xmm_reg(*r))
            {
                if let Some(imm) = Self::const_as_imm32_typed(mul_rhs, use_32bit) {
                    if use_32bit {
                        let lhs_name = super::emit::phys_reg_name_32(lhs_reg);
                        // If lhs and eax coincide, the 2-operand form is fine;
                        // otherwise use the 3-operand form to keep lhs intact.
                        if lhs_name == "eax" {
                            self.state
                                .emit_fmt(format_args!("    imull ${}, %eax, %eax", imm));
                        } else {
                            self.state
                                .emit_fmt(format_args!("    imull ${}, %{}, %eax", imm, lhs_name));
                        }
                    } else {
                        let lhs_name = super::emit::phys_reg_name(lhs_reg);
                        if lhs_name == "rax" {
                            self.state
                                .emit_fmt(format_args!("    imulq ${}, %rax, %rax", imm));
                        } else {
                            self.state
                                .emit_fmt(format_args!("    imulq ${}, %{}, %rax", imm, lhs_name));
                        }
                    }
                    self.emit_fused_add_acc(mul_dest, acc, add_dest, use_32bit);
                    return;
                }
            }
        }

        // Step 1: Compute mul_lhs * mul_rhs into %eax.
        // Strategy: load one operand to %eax, imul the other (prefer memory-source).
        // ACC-RESIDENT RHS (commuted, slot-independent): if the RHS is a
        // Value with no register home that the accumulator cache already
        // holds (a commuted-RHS sole-consumer producer — see
        // is_safe_sole_consumer — has no slot), staging the LHS into %eax
        // first would destroy it. Mul is commutative: keep the resident
        // RHS in %eax and source the LHS instead — immediate, register
        // home, slot, or %rcx staging — exactly the rhs-arm contract of
        // emit_int_binop_impl. Without this arm the fused integer madd
        // (unroll_stride_complete.c: Load; Mul(lhs, load); Add(acc, mul))
        // fell through to operand_to_rcx(load) and hit the loud
        // no-location panic.
        if let Operand::Value(rhs_val) = mul_rhs {
            let acc_rhs = self.dest_reg(rhs_val).is_none()
                && !self.state.is_alloca(rhs_val.0)
                && (use_32bit || !self.state.is_small_slot(rhs_val.0))
                && self.state.acc_has_verified(rhs_val.0, false);
            if acc_rhs {
                let acc_reg = if use_32bit { "eax" } else { "rax" };
                if let Some(imm) = Self::const_as_imm32_typed(mul_lhs, use_32bit) {
                    if use_32bit {
                        self.state
                            .emit_fmt(format_args!("    imull ${}, %{}", imm, acc_reg));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    imulq ${}, %{}", imm, acc_reg));
                    }
                    self.emit_fused_add_acc(mul_dest, acc, add_dest, use_32bit);
                    return;
                }
                if let Some(lreg) = self
                    .operand_reg(mul_lhs)
                    .filter(|r| !super::emit::is_xmm_reg(*r))
                {
                    let name = if use_32bit {
                        super::emit::phys_reg_name_32(lreg)
                    } else {
                        super::emit::phys_reg_name(lreg)
                    };
                    self.state.emit_fmt(format_args!(
                        "    imul{} %{}, %{}",
                        if use_32bit { 'l' } else { 'q' },
                        name,
                        acc_reg
                    ));
                    self.emit_fused_add_acc(mul_dest, acc, add_dest, use_32bit);
                    return;
                }
                if let Operand::Value(lhs_val) = mul_lhs {
                    if self.dest_reg(lhs_val).is_none()
                        && !self.state.is_alloca(lhs_val.0)
                        && (use_32bit || !self.state.is_small_slot(lhs_val.0))
                    {
                        if let Some(slot) = self.state.get_slot(lhs_val.0) {
                            let sref = self.slot_ref(slot.0);
                            self.state.emit_fmt(format_args!(
                                "    imul{} {}, %{}",
                                if use_32bit { 'l' } else { 'q' },
                                sref,
                                acc_reg
                            ));
                            self.emit_fused_add_acc(mul_dest, acc, add_dest, use_32bit);
                            return;
                        }
                    }
                }
                // %rcx staging (never writes %rax): the resident RHS survives.
                self.operand_to_rcx(mul_lhs);
                if use_32bit {
                    self.state.emit("    imull %ecx, %eax");
                } else {
                    self.state.emit("    imulq %rcx, %rax");
                }
                self.emit_fused_add_acc(mul_dest, acc, add_dest, use_32bit);
                return;
            }
        }
        if use_32bit {
            self.operand_to_eax(mul_lhs);
        } else {
            self.operand_to_rax(mul_lhs);
        }

        // Try memory-source multiply for rhs. An alloca's VALUE is its ADDRESS
        // (a pointer), so folding it as a memory source would read the array's
        // first element instead of multiplying by the base address — the same
        // alloca guard the plain binop mem-source path has. Width guard: the
        // 64-bit imulq memory form reads 8 bytes; small slots need the 32-bit
        // form (or no folding at all).
        if let Operand::Value(rhs_val) = mul_rhs {
            if self.dest_reg(rhs_val).is_none()
                && !self.state.is_alloca(rhs_val.0)
                && (use_32bit || !self.state.is_small_slot(rhs_val.0))
            {
                if let Some(slot) = self.state.get_slot(rhs_val.0) {
                    let sref = self.slot_ref(slot.0);
                    if use_32bit {
                        self.state
                            .emit_fmt(format_args!("    imull {}, %eax", sref));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    imulq {}, %rax", sref));
                    }
                    // Fall through to add
                    self.emit_fused_add_acc(mul_dest, acc, add_dest, use_32bit);
                    return;
                }
            }
        }

        // Immediate multiply: fold the constant into the 3-operand immediate
        // form instead of staging it in %rcx first (`imull $imm, %eax, %eax`).
        if let Some(imm) = Self::const_as_imm32_typed(mul_rhs, use_32bit) {
            if use_32bit {
                self.state
                    .emit_fmt(format_args!("    imull ${}, %eax, %eax", imm));
            } else {
                self.state
                    .emit_fmt(format_args!("    imulq ${}, %rax, %rax", imm));
            }
            self.emit_fused_add_acc(mul_dest, acc, add_dest, use_32bit);
            return;
        }

        // Register-source multiply
        self.operand_to_rcx(mul_rhs);
        if use_32bit {
            self.state.emit("    imull %ecx, %eax");
        } else {
            self.state.emit("    imulq %rcx, %rax");
        }

        self.emit_fused_add_acc(mul_dest, acc, add_dest, use_32bit);
    }

    /// True when `operand_to_callee_reg(acc, _)` stages without writing %rax.
    ///
    /// The fused integer madd holds the product live in %rax across acc
    /// staging; any staging shape that relays through %rax would destroy
    /// it, so the caller routes those through the %rcx fallback instead.
    /// Mirrors operand_to_callee_reg's arms exactly:
    /// - integer/zero consts stage inline; every other const (floats, i128,
    ///   decimals) relays via %rax;
    /// - a fresh home or a stack slot stages straight into the target; a
    ///   stale home stages via def-chain remat, whose recursion can relay
    ///   through %rax (Copy-of-remat-GlobalAddr) — refused;
    /// - an acc-cached acc reads %rax (exact: the caller registered the
    ///   product there);
    /// - a rematerialisable GlobalAddr stages `leaq sym,%target` straight
    ///   into the destination (see operand_to_callee_reg).
    fn fused_madd_acc_stages_without_rax(&self, acc: &Operand) -> bool {
        match acc {
            Operand::Const(c) => matches!(
                c,
                IrConst::I8(_)
                    | IrConst::I16(_)
                    | IrConst::I32(_)
                    | IrConst::I64(_)
                    | IrConst::Zero
            ),
            Operand::Value(v) => {
                if self.reg_assignments.contains_key(&v.0) {
                    return self.fresh_home_of(v.0).is_some();
                }
                if self.state.get_slot(v.0).is_some() {
                    return true;
                }
                if self.state.acc_has_verified(v.0, self.state.is_alloca(v.0)) {
                    return true;
                }
                self.get_defining_instruction(v.0).is_some_and(|inst| {
                    matches!(inst, crate::ir::reexports::Instruction::GlobalAddr { .. })
                })
            }
        }
    }

    /// Helper for fused mul-add: add %eax to the accumulator operand and store to dest.
    fn emit_fused_add_acc(
        &mut self,
        mul_dest: &Value,
        acc: &Operand,
        add_dest: &Value,
        use_32bit: bool,
    ) {
        // v12 Fix B improvement 2: constant accumulator with a REGISTER-HOMED
        // dest. Adding the immediate directly to %eax (`addl $imm, %eax`) then
        // moving to the dest register avoids staging the constant through the
        // dest (`movq $imm, %dest`; 7 bytes for i64-sign-extended constants, 10
        // for true imm64) before the add. Restricted to register-dest so the
        // memory-dest / GEP-dest paths keep the original, well-exercised store
        // sequencing — the LCG loop (the hot beneficiary) is register-homed by
        // Fix A's precise-span seed.
        //
        // Ground truth: every mul path above leaves the fresh product in
        // %rax/%eax (= mul_dest's value) but the imul emission itself never
        // updates the cache, so the entry still names the LHS (or older).
        // Register the product before any staging decision consults the
        // cache — a stale entry here silently redirected acc staging into
        // reading the product AS the acc.
        self.state.park_acc(mul_dest.0, false);

        let dest_phys = self
            .dest_reg(add_dest)
            .filter(|r| !super::emit::is_xmm_reg(*r));
        if let Some(dest_phys) = dest_phys {
            if let Some(imm) = Self::const_as_imm32_typed(acc, use_32bit) {
                if use_32bit {
                    self.state.emit_fmt(format_args!("    addl ${}, %eax", imm));
                } else {
                    self.state.emit_fmt(format_args!("    addq ${}, %rax", imm));
                }
                let dest_name = super::emit::phys_reg_name_32(dest_phys);
                let dest_name_64 = super::emit::phys_reg_name(dest_phys);
                if use_32bit {
                    if dest_name != "eax" {
                        self.state
                            .emit_fmt(format_args!("    movl %eax, %{}", dest_name));
                    }
                } else if dest_name_64 != "rax" {
                    self.state
                        .emit_fmt(format_args!("    movq %rax, %{}", dest_name_64));
                }
                self.state.reg_cache.invalidate_acc();
                // Definition-writes-home accounting: the relay wrote the
                // fused add's result into its dest home (PR #487 root cause:
                // fused mul-add chains left the dest permanently stale).
                self.note_inplace_compute(dest_phys, add_dest.0);
                return;
            }

            // Register-dest, non-constant acc: stage acc into dest, then add %eax.
            //
            // SOUNDNESS (torture execute/strlen-4.c @O2): the product is
            // live in %rax across the staging, but operand_to_callee_reg
            // relays some shapes through %rax — a homeless+slotless acc (a
            // rematerialisable GlobalAddr: `leaq sym,%rax; movq %rax,%dest`)
            // destroyed the product, so the trailing `addq %rax,%dest`
            // doubled the base (`strlen(2*&a+2)` SIGSEGV). Only stage what
            // provably avoids %rax; the rest bypasses the memory-dest shape
            // (dest's HOME must be written, not just its slot) and falls
            // into the %rcx fallback below, which never writes %rax.
            if self.fused_madd_acc_stages_without_rax(acc) {
                self.operand_to_callee_reg(acc, dest_phys);
                if use_32bit {
                    self.state.emit_fmt(format_args!(
                        "    addl %eax, %{}",
                        super::emit::phys_reg_name_32(dest_phys)
                    ));
                } else {
                    self.state.emit_fmt(format_args!(
                        "    addq %rax, %{}",
                        super::emit::phys_reg_name(dest_phys)
                    ));
                }
                self.state.reg_cache.invalidate_acc();
                // Definition-writes-home accounting: the staging + in-place add
                // derived the fused add's dest into its home; without this note
                // the acc-staging eviction (mulacc tail's patched segment) stuck
                // and the consumer hit the stale-home refusal (PR #487,
                // crash_synth_20260908: `movq %r10, %rsi; addq %rax, %rsi`).
                self.note_inplace_compute(dest_phys, add_dest.0);
                return;
            }
            // Rax-relaying acc with a register-homed dest: skip the
            // memory-dest shape straight into the %rcx fallback.
        } else if let Operand::Value(acc_val) = acc {
            if self.dest_reg(acc_val).is_none() {
                if let (Some(dest_slot), Some(acc_slot)) = (
                    self.state.get_slot(add_dest.0),
                    self.state.get_slot(acc_val.0),
                ) {
                    if dest_slot.0 == acc_slot.0 {
                        let sref = self.slot_ref(dest_slot.0);
                        if use_32bit {
                            self.state.emit_fmt(format_args!("    addl %eax, {}", sref));
                        } else {
                            self.state.emit_fmt(format_args!("    addq %rax, {}", sref));
                        }
                        self.state.reg_cache.invalidate_acc();
                        return;
                    }
                }
            }
        }

        // Fallback: load acc to %ecx, add to %eax, store result.
        self.operand_to_rcx(acc);
        if use_32bit {
            self.state.emit("    addl %ecx, %eax");
            self.store_eax_to(add_dest);
        } else {
            self.state.emit("    addq %rcx, %rax");
            self.store_rax_to(add_dest);
        }
    }

    pub(super) fn emit_copy_i128_impl(&mut self, dest: &Value, src: &Operand) {
        // A 16-byte value that lives in `%xmm0` (a vector argument or a vector
        // return) copies register-to-register.  `operand_to_rax_rdx` would first
        // spill it to the stack and read it back as two GPR halves, and
        // `store_rax_rdx_to` would then rebuild it from those halves -- four
        // memory operations and two false GPR dependencies to move one `%xmm`.
        //
        // Only the SOURCE decides residency.  The destination is being defined
        // here; asking whether it is resident let a redefinition (a sequenced
        // parallel copy, or simply a stale id) store whatever `%xmm0` held into
        // its home instead of copying `src`.
        // A copy of a vector call result is one too (see
        // `vector_carrier_values`: a hint that selects the fast copy).
        let carrier =
            matches!(src, Operand::Value(v) if self.state.vector_carrier_values.contains(&v.0));
        if carrier {
            self.state.vector_carrier_values.insert(dest.0);
        }
        if matches!(src, Operand::Value(v) if self.state.call_ret_vector_in_xmm0.contains(&v.0)) {
            // A destination homed in an XMM register is read through that
            // register: move the value there. %xmm0 still holds it, so the
            // residency mark stays valid for the destination too.
            if let Some(home) = self
                .reg_assignments
                .get(&dest.0)
                .copied()
                .filter(|r| is_xmm_reg(*r))
            {
                let target = phys_reg_name(home);
                let mov = self.xmm_move(true);
                self.state
                    .emit_fmt(format_args!("    {mov} %xmm0, %{target}"));
                self.state.vec_claim_live_reg(dest.0, target);
                self.state.call_ret_vector_in_xmm0.insert(dest.0);
                self.state.reg_cache.invalidate_all();
                return;
            }
            if let Some(slot) = self.state.get_slot(dest.0) {
                let (mov, reg) = super::calls::vector_reg_move(16, 0);
                self.state
                    .out
                    .emit_instr_reg_rbp(&format!("    {mov}"), &reg, slot.0);
                self.state.i128_values.insert(dest.0);
                self.state.f128_direct_slots.insert(dest.0);
                // The register still holds the value the slot now holds: a
                // rename of the rename reads it too.
                self.state.call_ret_vector_in_xmm0.insert(dest.0);
                self.state.reg_cache.invalidate_all();
                return;
            }
            if !self.reg_assignments.contains_key(&dest.0) {
                // No home at all: the value is only ever read through the
                // residency mark, which is valid until the next block.
                self.state.call_ret_vector_in_xmm0.insert(dest.0);
                self.state.reg_cache.invalidate_all();
                return;
            }
            // A non-XMM register home falls through to the generic copy.
        } else if let Some(held) = match src {
            Operand::Value(v) => self.xmm_home_of_16_byte_value(v.0),
            Operand::Const(_) => None,
        } {
            // The source is homed in an XMM register: all 128 bits of that
            // register are the value, and the copy is one register move or
            // one 16-byte store.  The pair path below is right as well
            // (`operand_to_rax_rdx` extracts both halves from the register),
            // but it is four instructions and two domain crossings for it.
            self.flush_pending_vec_store_impl();
            if let Some(home) = self
                .reg_assignments
                .get(&dest.0)
                .copied()
                .filter(|r| is_xmm_reg(*r))
            {
                let target = phys_reg_name(home);
                if target != held {
                    let mov = self.xmm_move(true);
                    self.state
                        .emit_fmt(format_args!("    {mov} %{held}, %{target}"));
                }
                self.state.vec_claim_live_reg(dest.0, target);
                self.state.reg_cache.invalidate_all();
                return;
            }
            if !self.reg_assignments.contains_key(&dest.0) {
                if let Some(slot) = self.state.get_slot(dest.0) {
                    let mov = self.xmm_move(false);
                    self.state
                        .out
                        .emit_instr_reg_rbp(&format!("    {mov}"), held, slot.0);
                    self.state.i128_values.insert(dest.0);
                    self.state.f128_direct_slots.insert(dest.0);
                    self.state.reg_cache.invalidate_all();
                    return;
                }
            }
            // A destination homed in a general register, or with no home:
            // the pair path.
        } else if let Some(&reg) = self.reg_assignments.get(&dest.0) {
            // NON-resident source into an XMM-homed destination: a source
            // whose 16 bytes sit in a Direct slot (a vector call return
            // already stored to its — possibly coalesced — slot, or any
            // `f128_direct_slots` I128) takes ONE unaligned load into the
            // home. The sink below would read the same slot as two GPR
            // halves and reassemble them (movq+movq+movq+movq+punpcklqdq:
            // five instructions and two GPR→XMM domain crossings) for the
            // same bytes. Measured at -O2 (public_simd_abi, BITS=128): this
            // is the direct-call arm of the `?:` join — the web homed in
            // %xmm2 receives the slot image in one movdqu.
            if super::emit::is_xmm_reg(reg) {
                if let Operand::Value(v) = src {
                    // An alloca's "value" is its ADDRESS (`operand_to_rax_rdx`
                    // emits leaq, not a load); only a data-carrying slot may
                    // take the 16-byte content load. generate_copy intercepts
                    // alloca sources upstream — this guard keeps the arm
                    // locally sound regardless of caller discipline.
                    if !self.state.is_alloca(v.0)
                        && let Some(crate::backend::state::SlotAddr::Direct(slot)) =
                            self.state.resolve_slot_addr(v.0)
                    {
                        let name = phys_reg_name(reg);
                        // The load overwrites `name`: a pending deferred
                        // vector store may occupy it (same discipline as
                        // `store_rax_rdx_to`'s XMM-home arm).
                        self.flush_pending_vec_store_impl();
                        let mem = self.slot_ref(slot.0);
                        self.state.emit_fmt(format_args!(
                            "    {} {}, %{}",
                            self.xmm_move(false),
                            mem,
                            name
                        ));
                        self.state.vec_claim_live_reg(dest.0, name);
                        self.state.reg_cache.invalidate_all();
                        return;
                    }
                }
            }
        }
        // A vector that lives in a slot, copied to a slot: one 16-byte load
        // and one 16-byte store through `%xmm0`, which a `Copy` may use (the
        // driver flushes what is pending there ahead of every one,
        // `instruction_may_clobber_vector_scratch`).  The pair path is right
        // for these bytes too and wrong for the machine: two 8-byte stores
        // that the vector load of the copy cannot be forwarded from.
        if carrier && !self.reg_assignments.contains_key(&dest.0) {
            if let (Operand::Value(v), Some(dest_slot)) = (src, self.state.get_slot(dest.0)) {
                if !self.state.is_alloca(v.0)
                    && let Some(crate::backend::state::SlotAddr::Direct(src_slot)) =
                        self.state.resolve_slot_addr(v.0)
                {
                    self.flush_pending_vec_store_impl();
                    let mov = format!("    {}", self.xmm_move(false));
                    self.state
                        .with_out_checked(|o| o.emit_instr_rbp_reg(&mov, src_slot.0, "xmm0"));
                    self.state
                        .with_out_checked(|o| o.emit_instr_reg_rbp(&mov, "xmm0", dest_slot.0));
                    self.state.i128_values.insert(dest.0);
                    self.state.f128_direct_slots.insert(dest.0);
                    self.state.reg_cache.invalidate_all();
                    self.state.invalidate_vec_peephole();
                    return;
                }
            }
        }
        // Every other source: build the pair, then store_rax_rdx_to writes the
        // destination's home (XMM register or slot).
        self.operand_to_rax_rdx(src);
        self.store_rax_rdx_to(dest);
    }
}

/// Find single-use `Neg(x)` values whose only consumer is `And(x, Neg(x))`.
///
/// The x86-64 emitter can replace each pair with BMI1 `BLSI` when that
/// function's target-feature permission includes BMI1. Keep this scan
/// deliberately strict: it does not look through casts, rejects signed
/// rings and non-32/64-bit widths, requires unambiguous definitions for the
/// source/Neg/And values, and declines any second read of the negated value.
/// Declined shapes retain their original lowering; the canonical pair stays
/// as separate `neg` and `and` instructions.
pub(super) fn collect_blsi_fusions(
    func: &IrFunction,
    use_counts: &crate::common::fx_hash::FxHashMap<u32, u32>,
    bmi1_enabled: bool,
) -> (
    crate::common::fx_hash::FxHashSet<u32>,
    crate::common::fx_hash::FxHashMap<u32, Operand>,
) {
    if !bmi1_enabled {
        return Default::default();
    }
    let mut defs: crate::common::fx_hash::FxHashMap<u32, Option<&Instruction>> =
        crate::common::fx_hash::FxHashMap::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Some(dest) = inst.dest() {
                defs.entry(dest.0)
                    .and_modify(|def| *def = None)
                    .or_insert(Some(inst));
            }
        }
    }

    let mut neg_dests = crate::common::fx_hash::FxHashSet::default();
    let mut and_sources = crate::common::fx_hash::FxHashMap::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            let Instruction::BinOp {
                dest,
                op: IrBinOp::And,
                lhs,
                rhs,
                ty,
            } = inst
            else {
                continue;
            };
            if !matches!(ty, IrType::U32 | IrType::U64)
                || !matches!(defs.get(&dest.0), Some(Some(def)) if std::ptr::eq(*def, inst))
            {
                continue;
            }

            for (maybe_neg, other) in [(*lhs, *rhs), (*rhs, *lhs)] {
                let Operand::Value(neg) = maybe_neg else {
                    continue;
                };
                if use_counts.get(&neg.0) != Some(&1) {
                    continue;
                }
                let Some(Some(def)) = defs.get(&neg.0) else {
                    continue;
                };
                let Instruction::UnaryOp {
                    dest: neg_dest,
                    op: IrUnaryOp::Neg,
                    src,
                    ty: neg_ty,
                } = *def
                else {
                    continue;
                };
                if *neg_dest != neg || *neg_ty != *ty || *src != other {
                    continue;
                }
                if let Operand::Value(source) = *src
                    && !matches!(defs.get(&source.0), Some(Some(_)))
                {
                    continue;
                }
                neg_dests.insert(neg.0);
                and_sources.insert(dest.0, *src);
                break;
            }
        }
    }
    (neg_dests, and_sources)
}

#[cfg(test)]
mod blsi_fusion_tests {
    use super::*;
    use crate::common::fx_hash::FxHashMap;
    use crate::ir::reexports::{BasicBlock, BlockId, IrParam, Terminator};

    fn fixture(ty: IrType, swapped_and: bool) -> IrFunction {
        let mut func = IrFunction::new(
            "isolate_lowest_one".into(),
            ty,
            vec![IrParam {
                ty,
                noalias: false,
                struct_size: None,
                struct_align: None,
                param_align: None,
                struct_eightbyte_classes: Vec::new(),
                fp_agg_class: None,
                is_f128_sse: false,
            }],
            false,
        );
        let (lhs, rhs) = if swapped_and {
            (Operand::Value(Value(1)), Operand::Value(Value(0)))
        } else {
            (Operand::Value(Value(0)), Operand::Value(Value(1)))
        };
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::ParamRef {
                    dest: Value(0),
                    param_idx: 0,
                    ty,
                },
                Instruction::UnaryOp {
                    dest: Value(1),
                    op: IrUnaryOp::Neg,
                    src: Operand::Value(Value(0)),
                    ty,
                },
                Instruction::BinOp {
                    dest: Value(2),
                    op: IrBinOp::And,
                    lhs,
                    rhs,
                    ty,
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(2)))),
            source_spans: vec![],
            source_inline_ids: vec![],
        });
        func
    }

    fn use_counts(func: &IrFunction) -> FxHashMap<u32, u32> {
        let mut uses = FxHashMap::default();
        for block in &func.blocks {
            for inst in &block.instructions {
                inst.for_each_used_value(|value| *uses.entry(value).or_insert(0) += 1);
            }
            block
                .terminator
                .for_each_used_value(|value| *uses.entry(value).or_insert(0) += 1);
        }
        uses
    }

    #[test]
    fn collects_unsigned_32_and_64_bit_isolations_in_either_and_order() {
        for ty in [IrType::U32, IrType::U64] {
            for swapped in [false, true] {
                let func = fixture(ty, swapped);
                let (negs, ands) = collect_blsi_fusions(&func, &use_counts(&func), true);
                assert_eq!(negs.len(), 1);
                assert!(negs.contains(&1));
                assert_eq!(ands.get(&2), Some(&Operand::Value(Value(0))));
            }
        }
    }

    #[test]
    fn refuses_without_bmi1_and_for_signed_or_subword_carriers() {
        for (ty, bmi1) in [
            (IrType::U32, false),
            (IrType::I32, true),
            (IrType::U8, true),
            (IrType::U16, true),
        ] {
            let func = fixture(ty, false);
            let (negs, ands) = collect_blsi_fusions(&func, &use_counts(&func), bmi1);
            assert!(negs.is_empty(), "{ty:?}, bmi1={bmi1}");
            assert!(ands.is_empty(), "{ty:?}, bmi1={bmi1}");
        }
    }

    #[test]
    fn refuses_mismatched_operands_shared_negations_and_duplicate_defs() {
        let mut mismatched = fixture(IrType::U32, false);
        if let Instruction::BinOp { rhs, .. } = &mut mismatched.blocks[0].instructions[2] {
            *rhs = Operand::Value(Value(3));
        }
        assert!(
            collect_blsi_fusions(&mismatched, &use_counts(&mismatched), true)
                .0
                .is_empty()
        );

        let mut casted = fixture(IrType::U32, false);
        casted.blocks[0].instructions.insert(
            1,
            Instruction::Cast {
                dest: Value(3),
                src: Operand::Value(Value(0)),
                from_ty: IrType::U32,
                to_ty: IrType::U32,
            },
        );
        if let Instruction::UnaryOp { src, .. } = &mut casted.blocks[0].instructions[2] {
            *src = Operand::Value(Value(3));
        }
        assert!(
            collect_blsi_fusions(&casted, &use_counts(&casted), true)
                .1
                .is_empty()
        );

        let mut shared = fixture(IrType::U32, false);
        shared.blocks[0].instructions.push(Instruction::Copy {
            dest: Value(3),
            src: Operand::Value(Value(1)),
        });
        assert!(
            collect_blsi_fusions(&shared, &use_counts(&shared), true)
                .0
                .is_empty()
        );

        let mut duplicate_neg = fixture(IrType::U32, false);
        duplicate_neg.blocks[0]
            .instructions
            .push(Instruction::Copy {
                dest: Value(1),
                src: Operand::Value(Value(0)),
            });
        assert!(
            collect_blsi_fusions(&duplicate_neg, &use_counts(&duplicate_neg), true)
                .0
                .is_empty()
        );

        let mut duplicate_and = fixture(IrType::U32, false);
        duplicate_and.blocks[0]
            .instructions
            .push(Instruction::Copy {
                dest: Value(2),
                src: Operand::Value(Value(0)),
            });
        assert!(
            collect_blsi_fusions(&duplicate_and, &use_counts(&duplicate_and), true)
                .1
                .is_empty()
        );

        let mut duplicate_source = fixture(IrType::U32, false);
        duplicate_source.blocks[0]
            .instructions
            .push(Instruction::Copy {
                dest: Value(0),
                src: Operand::Const(IrConst::I32(7)),
            });
        assert!(
            collect_blsi_fusions(&duplicate_source, &use_counts(&duplicate_source), true)
                .1
                .is_empty()
        );
    }

    #[test]
    fn emits_one_blsi_and_skips_the_negation_for_a_collected_pair() {
        use crate::backend::regalloc::PhysReg;

        for (ty, mnemonic, suffix) in [(IrType::U32, "blsi", "l"), (IrType::U64, "blsi", "q")] {
            let mut cg = X86Codegen::new();
            cg.bmi1_enabled = true;
            cg.blsi_fused_neg_dests.insert(1);
            cg.blsi_fused_and_sources
                .insert(2, Operand::Value(Value(0)));
            cg.reg_assignments.insert(0, PhysReg(14)); // %rdi
            cg.reg_assignments.insert(2, PhysReg(12)); // %r8
            cg.emit_unaryop_impl(&Value(1), IrUnaryOp::Neg, &Operand::Value(Value(0)), ty);
            assert!(
                cg.state.out.buf.is_empty(),
                "neg was not skipped: {}",
                cg.state.out.buf
            );
            cg.emit_int_binop_impl(
                &Value(2),
                IrBinOp::And,
                &Operand::Value(Value(0)),
                &Operand::Value(Value(1)),
                ty,
            );
            let text = cg.state.out.buf;
            assert!(text.contains(&format!("{mnemonic}{suffix}")), "{text}");
            assert!(!text.contains("neg"), "{text}");
            assert!(!text.contains(&format!("and{suffix}")), "{text}");
        }
    }

    #[test]
    fn blsi_never_uses_an_apx_egpr_as_a_vex_operand() {
        use crate::backend::regalloc::PhysReg;

        let mut cg = X86Codegen::new();
        cg.bmi1_enabled = true;
        cg.apx_enabled = true;
        cg.blsi_fused_neg_dests.insert(1);
        cg.blsi_fused_and_sources
            .insert(2, Operand::Value(Value(0)));
        cg.reg_assignments.insert(0, PhysReg(40)); // %r16
        cg.reg_assignments.insert(2, PhysReg(41)); // %r17
        cg.emit_unaryop_impl(
            &Value(1),
            IrUnaryOp::Neg,
            &Operand::Value(Value(0)),
            IrType::U32,
        );
        cg.emit_int_binop_impl(
            &Value(2),
            IrBinOp::And,
            &Operand::Value(Value(0)),
            &Operand::Value(Value(1)),
            IrType::U32,
        );
        let text = cg.state.out.buf;
        let blsi = text.lines().find(|line| line.contains("blsi")).unwrap();
        assert!(blsi.contains("%eax, %eax"), "{blsi}");
        assert!(!blsi.contains("r16") && !blsi.contains("r17"), "{blsi}");
    }
}

/// The IR types `Bzhi` is defined on (see `IrBinOp::Bzhi`).
fn is_bzhi_type(ty: IrType) -> bool {
    matches!(ty, IrType::I32 | IrType::U32 | IrType::I64 | IrType::U64)
}

/// The AT&T spellings of a staged `bt`-family instruction's operands.
struct StagedBt {
    base: &'static str,
    index: String,
    /// The base sits in %rax, which the caller therefore cannot pre-zero.
    base_in_rax: bool,
}

#[cfg(test)]
#[path = "alu_carry_tests.rs"]
mod carry_tests;

#[cfg(test)]
mod bit_test_width_tests {
    use super::*;

    fn emit_var(ty: IrType) -> String {
        let mut cg = X86Codegen::new();
        // Give the base/index ordinary GPR homes so the emitter can stage
        // them; subword BitTest still takes the accumulator path because the
        // register-direct path refuses narrow widths.
        cg.reg_assignments.insert(1, super::super::machinst::R12);
        cg.reg_assignments.insert(2, super::super::machinst::R13);
        cg.emit_int_binop_impl(
            &Value(3),
            IrBinOp::BitTest,
            &Operand::Value(Value(1)),
            &Operand::Value(Value(2)),
            ty,
        );
        cg.state.out.buf
    }

    #[test]
    fn narrow_bit_test_reduces_the_index_modulo_the_operation_width() {
        for ty in [IrType::I8, IrType::U8, IrType::I16, IrType::U16] {
            let width = (ty.size() * 8) as u32;
            let asm = emit_var(ty);
            assert!(
                asm.contains(&format!("andl ${}, %ecx", width - 1)),
                "BitTest {ty:?} must reduce the index modulo {width}:\n{asm}"
            );
            assert!(
                asm.contains("btl %ecx, %eax"),
                "BitTest {ty:?} must use the 32-bit BT form after reduction:\n{asm}"
            );
        }
    }

    #[test]
    fn constant_narrow_bit_test_reduces_the_immediate() {
        let mut cg = X86Codegen::new();
        cg.reg_assignments.insert(1, super::super::machinst::R12);
        cg.emit_int_binop_impl(
            &Value(3),
            IrBinOp::BitTest,
            &Operand::Value(Value(1)),
            &Operand::Const(IrConst::I32(9)),
            IrType::U8,
        );
        let asm = cg.state.out.buf;
        assert!(asm.contains("btl $1, %eax"), "9 mod 8 is 1:\n{asm}");
    }
}

/// A 128-bit copy of a value still resident in `%xmm0` (a vector call result)
/// must deliver its bits to the destination's own home. Regression for the
/// `?:` join over two call results: the copy into an XMM-homed web was aliased
/// to `%xmm0` and emitted nothing, so the join read a stale `%xmm2`.
#[cfg(test)]
mod i128_copy_call_carrier_tests {
    use super::*;
    use crate::backend::state::StackSlot;

    /// The first allocatable XMM register (`xmm2`).
    const XMM2: PhysReg = PhysReg(20);

    #[test]
    fn resident_copy_into_xmm_home_moves_the_value() {
        let mut cg = X86Codegen::new();
        cg.state.call_ret_vector_in_xmm0.insert(1);
        cg.reg_assignments.insert(2, XMM2);
        cg.emit_copy_i128_impl(&Value(2), &Operand::Value(Value(1)));
        let expected = format!("    {} %xmm0, %xmm2", cg.xmm_move(true));
        assert!(
            cg.state.out.buf.contains(&expected),
            "missing {expected:?} in {:?}",
            cg.state.out.buf
        );
        assert!(cg.state.call_ret_vector_in_xmm0.contains(&2));
    }

    #[test]
    fn non_resident_copy_into_xmm_home_assembles_both_halves_in_it() {
        // The source is an ordinary constant, not an %xmm0 resident: the GPR
        // pair is built and then placed in the destination's XMM register.
        let mut cg = X86Codegen::new();
        cg.reg_assignments.insert(2, XMM2);
        cg.emit_copy_i128_impl(&Value(2), &Operand::Const(IrConst::I64(5)));
        let out = &cg.state.out.buf;
        assert!(out.contains("movq %rax, %xmm2"), "{out:?}");
        assert!(out.contains("movq %rdx, %xmm1"), "{out:?}");
        assert!(out.contains("punpcklqdq %xmm1, %xmm2"), "{out:?}");
        assert!(!cg.state.call_ret_vector_in_xmm0.contains(&2));
    }

    #[test]
    fn store_rax_rdx_to_writes_an_xmm_home_without_a_slot() {
        // The central sink: a pair built in rax:rdx for a destination whose only
        // home is an XMM register must reach that register (it was dropped before).
        let mut cg = X86Codegen::new();
        cg.reg_assignments.insert(2, XMM2);
        cg.store_rax_rdx_to(&Value(2));
        let out = &cg.state.out.buf;
        assert!(out.contains("movq %rax, %xmm2"), "{out:?}");
        assert!(out.contains("movq %rdx, %xmm1"), "{out:?}");
        assert!(out.contains("punpcklqdq %xmm1, %xmm2"), "{out:?}");
    }

    #[test]
    fn resident_copy_without_any_home_stays_an_xmm0_alias() {
        let mut cg = X86Codegen::new();
        cg.state.call_ret_vector_in_xmm0.insert(1);
        cg.emit_copy_i128_impl(&Value(2), &Operand::Value(Value(1)));
        assert!(cg.state.out.buf.is_empty(), "{:?}", cg.state.out.buf);
        assert!(cg.state.call_ret_vector_in_xmm0.contains(&2));
    }

    /// A NON-resident source whose 16 bytes sit in a Direct slot (the vector
    /// call return already stored to its — possibly coalesced — slot) must
    /// reach an XMM-homed destination as ONE unaligned load, not the sink's
    /// five-instruction GPR reassembly. This is the direct-call arm of the
    /// `?:` join measured in public_simd_abi (BITS=128): the old path read
    /// and rewrote the same slot through `%rax:%rdx` — a no-op the peephole
    /// erased, leaving the home register holding callee garbage.
    #[test]
    fn slot_homed_source_copy_loads_into_the_destinations_xmm_home() {
        let mut cg = X86Codegen::new();
        cg.reg_assignments.insert(2, XMM2);
        cg.state.value_locations.insert(1, StackSlot(-48));
        cg.state.i128_values.insert(1);
        cg.state.f128_direct_slots.insert(1);
        cg.emit_copy_i128_impl(&Value(2), &Operand::Value(Value(1)));
        let out = &cg.state.out.buf;
        assert!(
            out.contains("-48(%rbp), %xmm2"),
            "the copy must load the slot-homed source into the web's home:\n{out}"
        );
        assert!(
            !out.contains("punpcklqdq"),
            "one 16-byte load, not the GPR pair reassembly:\n{out}"
        );
    }

    /// No XMM assignment for the destination: the established shapes keep
    /// their emission (a resident source still takes the one-store slot
    /// path).
    #[test]
    fn resident_copy_into_a_slot_homed_destination_keeps_the_store_shape() {
        let mut cg = X86Codegen::new();
        cg.state.call_ret_vector_in_xmm0.insert(1);
        cg.state.value_locations.insert(2, StackSlot(-32));
        cg.emit_copy_i128_impl(&Value(2), &Operand::Value(Value(1)));
        let out = &cg.state.out.buf;
        assert!(
            out.contains("%xmm0, -32(%rbp)"),
            "a slot-homed destination still takes the store:\n{out}"
        );
    }
}
