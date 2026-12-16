//! I686Codegen: ALU operations (integer arithmetic, bitwise, shifts).
//!
//! Size-first 32-bit integer isel (the kernel boot code is -Os and bounded by
//! the 32 KiB setup gate, so every pattern is chosen for BOTH size and speed):
//! - Direct-to-dest (no %eax round-trip) when the dest is register-allocated
//! - LEA 3-operand add for reg+reg / reg+imm (shorter than mov+op)
//! - Multiply-by-constant strength reduction for the single-instruction LEA/
//!   shift/add forms ({0,1,-1,2,3,5,9} and *4/*8 in place) — same size as
//!   `imull`, one cycle instead of three
//! - Narrow-width correctness for clz/ctz/popcount/bswap (defensive; C never
//!   reaches them, but they must be right if the IR does)
//! - Shift counts are masked to 5 bits so `x << 300` encodes (GAS interop)
//!
//! Deliberately NOT done here (documented, measured):
//! - Memory-operand folds (`addl mem,%eax`, `addl %reg,mem`): unsound in
//!   codegen — a value's `get_slot` is not guaranteed to hold the value at
//!   emission time (copy-alias/coalesced slots), and the peephole's store
//!   forwarding eliminates the materializing store when the read is folded
//!   early (fuzz seeds 11/34/140/215/236). The peephole folds slots correctly
//!   post-materialization; registers are folded here because they are
//!   authoritative.
//! - Constant division/remainder (magic numbers, signed pow-of-2 bias): every
//!   one of those sequences is LONGER than `idivl`/`divl` at -Os (magic udiv
//!   ~10 insns vs 3; signed /2^k bias 5 insns vs 3). Unsigned pow-of-2 div/rem
//!   is already lowered to shrl/andl in the IR. A speed-only build would want
//!   them behind a size-vs-speed switch.
//! - Long LEA chains for *6/*7/*10/... (two insns vs one `imull`).
//! - ALU identities (+0/|0/^0/&-1/<<0) and commutative-immediate
//!   canonicalisation: the IR already folds/canonicalises these (verified).

use super::emit::{I686Codegen, alu_mnemonic, shift_mnemonic};
use super::magic_div::{magic_s32, magic_u32};
use crate::backend::regalloc::PhysReg;
use crate::common::types::IrType;
use crate::emit;
use crate::ir::reexports::{IrBinOp, Operand, Value};

/// Location of a 32-bit binop operand for the direct-to-dest path.
enum BinopLoc {
    Reg(&'static str),
    Slot(String),
    Imm(i64),
}

impl I686Codegen {
    pub(super) fn emit_float_neg_impl(&mut self, ty: IrType) {
        // Only F32 reaches this hook: F64/F128 negation is handled by the x87
        // `fchs` path in emit_unaryop before this is called. An f32 lives in
        // %eax as its IEEE-754 bit pattern, whose sign is bit 31 — a single
        // xor flips it. The previous SSE round-trip (movd/movd/xorps/movd plus
        // the two movl copies) was 5+ instructions for the identical result.
        let _ = ty;
        self.state.emit("    xorl $0x80000000, %eax");
    }

    pub(super) fn emit_int_neg_impl(&mut self, _ty: IrType) {
        self.state.emit("    negl %eax");
    }

    pub(super) fn emit_int_not_impl(&mut self, _ty: IrType) {
        self.state.emit("    notl %eax");
    }

    pub(super) fn emit_int_clz_impl(&mut self, ty: IrType) {
        if self.lzcnt_enabled {
            match ty {
                IrType::I8 | IrType::U8 => {
                    // clz8(x) = lzcnt32(x & 0xff) - 24. The mask kills dirty high
                    // bits so the count is width-correct.
                    self.state.emit("    andl $0xff, %eax");
                    self.state.emit("    lzcntl %eax, %eax");
                    self.state.emit("    subl $24, %eax");
                }
                IrType::I16 | IrType::U16 => {
                    self.state.emit("    lzcntw %ax, %ax");
                    // lzcntw leaves %eax[31:16] unchanged — zero-extend so the
                    // stored 32-bit result is width-correct.
                    self.state.emit("    movzwl %ax, %eax");
                }
                _ => {
                    self.state.emit("    lzcntl %eax, %eax");
                }
            }
            return;
        }
        // Baseline i686/x86-64-v1 has no LZCNT: F3 0F BD decodes as BSR on
        // such CPUs and silently returns the MSB *index* instead of the
        // leading-zero *count*. The BSR+XOR fallback keeps the IR's defined
        // Clz(0) == width semantics (constant folding matches).
        match ty {
            IrType::I8 | IrType::U8 => {
                self.state.emit("    andl $0xff, %eax");
                self.emit_clz32_baseline("eax", "eax");
                self.state.emit("    subl $24, %eax");
            }
            IrType::I16 | IrType::U16 => {
                // clz16(x) = clz32(zext16(x)) - 16 == 15 - msb16(x);
                // clz32(zext(0)) - 16 = 32 - 16 = 16 == lzcntw(0) ✓
                self.state.emit("    movzwl %ax, %eax");
                self.emit_clz32_baseline("eax", "eax");
                self.state.emit("    subl $16, %eax");
            }
            _ => {
                self.emit_clz32_baseline("eax", "eax");
            }
        }
    }

    /// CLZ for a value whose nonzero precondition is explicit in IR.
    pub(super) fn emit_int_clz_nonzero_impl(&mut self, ty: IrType) {
        if self.lzcnt_enabled {
            self.emit_int_clz_impl(ty);
            return;
        }
        match ty {
            IrType::I8 | IrType::U8 => {
                self.state.emit("    andl $0xff, %eax");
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
            _ => {
                self.state.emit("    bsrl %eax, %eax");
                self.state.emit("    xorl $31, %eax");
            }
        }
    }

    /// Ctz with the IR's defined-zero semantics (`Ctz(0)` = width). TZCNT's
    /// defined-zero result is a BMI1 guarantee; without BMI1 the F3 0F BC
    /// bytes decode as BSF, equal for every nonzero input, so a 32-bit scan
    /// that can see zero takes the preloaded `emit_ctz32_baseline` pair.
    /// Narrow widths OR a stop bit just above the operand, so the scanned
    /// value is never zero: a zero operand yields 8 / 16 on both decodings
    /// without a branch, bits above the stop bit can never be the lowest
    /// set bit (no zero-extension needed), and the proven-nonzero scan is
    /// always spelled `tzcnt` -- pre-BMI1 CPUs execute it as BSF with the
    /// same result, AMD cores run it fast (see `emit_ctz32_baseline`).
    pub(super) fn emit_int_ctz_impl(&mut self, ty: IrType) {
        match ty {
            IrType::I8 | IrType::U8 => {
                self.state.emit("    orl $0x100, %eax");
                self.state.emit("    tzcntl %eax, %eax");
            }
            IrType::I16 | IrType::U16 => {
                self.state.emit("    orl $0x10000, %eax");
                self.state.emit("    tzcntl %eax, %eax");
            }
            _ if self.bmi1_enabled => self.state.emit("    tzcntl %eax, %eax"),
            _ => self.emit_ctz32_baseline("eax", "eax", Some("ecx")),
        }
    }

    /// CTZ for a value whose nonzero precondition is explicit in IR. On
    /// that domain BSF and TZCNT return the same index, so the scan is
    /// always spelled `tzcnt` (F3 0F BC = `rep bsf`; pre-BMI1 CPUs ignore
    /// the prefix and execute BSF). A narrow operand's lowest set bit lies
    /// in its low lane, so the bits above it never matter and no
    /// zero-extension is emitted.
    pub(super) fn emit_int_ctz_nonzero_impl(&mut self, _ty: IrType) {
        self.state.emit("    tzcntl %eax, %eax");
    }

    pub(super) fn emit_int_bswap_impl(&mut self, ty: IrType) {
        match ty {
            IrType::I8 | IrType::U8 => {
                // Byte-swap of a single byte is a no-op.
            }
            IrType::I16 | IrType::U16 => {
                self.state.emit("    rolw $8, %ax");
                // rolw leaves %eax[31:16] unchanged (stale sign bits on a
                // sign-extended I16) — clear them for a correct 32-bit result.
                self.state.emit("    movzwl %ax, %eax");
            }
            IrType::I32 | IrType::U32 | IrType::Ptr => self.state.emit("    bswapl %eax"),
            _ => self.state.emit("    bswapl %eax"),
        }
    }

    pub(super) fn emit_int_popcount_impl(&mut self, ty: IrType) {
        match ty {
            IrType::I8 | IrType::U8 => {
                // The value may be sign-extended; mask to the width so the
                // sign bits are not counted.
                self.state.emit("    andl $0xff, %eax");
            }
            IrType::I16 | IrType::U16 => {
                self.state.emit("    andl $0xffff, %eax");
            }
            _ => {}
        }
        if self.popcnt_enabled {
            self.state.emit("    popcntl %eax, %eax");
            return;
        }
        // A byte needs no 24-bit scan and no scratch: `x * 0x08040201` spreads
        // the eight bits into separate nibbles, `>> 3` aligns them,
        // `& 0x11111111` isolates one per nibble, and the second multiplier
        // sums them into the top nibble.  Five instructions, exact for every
        // byte, no push/pop of %ecx (see the x86-64 backend for the same
        // shape).
        if matches!(ty, IrType::I8 | IrType::U8) {
            self.state.emit("    imull $0x08040201, %eax, %eax");
            self.state.emit("    shrl $3, %eax");
            self.state.emit("    andl $0x11111111, %eax");
            self.state.emit("    imull $0x11111111, %eax, %eax");
            self.state.emit("    shrl $28, %eax");
            return;
        }
        // POPCNT (0F B8) is #UD on CPUs without the feature (Nehalem/
        // Barcelona era). Baseline fallback: the classic O(1) SWAR
        // Hamming-weight sequence (what GCC emits for `__builtin_popcount`
        // on a baseline target), replacing the previous per-bit `shr/adc`
        // loop that iterated once per set bit (up to 32 trips). The SWAR
        // form is straight-line and data-independent (~1 round trip for any
        // input), and matches the x86-64 backend's baseline popcount.
        //
        // Result in %eax, scratch %ecx only. %ecx is NOT free: -mregparm=3
        // passes the third integer argument in it and the emitter may stage
        // live values there. Preserve it with a push/pop pair; the sequence
        // contains no call, so the transient stack excursion is safe.
        self.state.emit("    pushl %ecx");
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
        self.state.emit("    popl %ecx");
    }

    /// PARITY: the XOR of every bit, as 0 or 1.
    ///
    /// The population count is not needed -- only the low bit of it -- and the
    /// 8086 already pins that bit down: PF reports the parity of the low byte
    /// of the last result.  Folding the operand down to one byte with XOR
    /// preserves parity, so `xor %ah, %al; setnp` finishes the reduction and
    /// the 32-bit form needs no more than a shift and a XOR before it.  Both
    /// oracles emit this shape; the count-and-`and` form this replaces was
    /// eighteen instructions.
    pub(super) fn emit_int_parity_impl(&mut self, ty: IrType) {
        let narrow = matches!(ty, IrType::I8 | IrType::U8 | IrType::I16 | IrType::U16);
        let byte = matches!(ty, IrType::I8 | IrType::U8);
        if self.popcnt_enabled {
            // The count is over the whole register, so it needs the mask the
            // load's extension may not have given it.
            if narrow {
                if byte {
                    self.state.emit("    andl $0xff, %eax");
                } else {
                    self.state.emit("    andl $0xffff, %eax");
                }
            }
            self.state.emit("    popcntl %eax, %eax");
            self.state.emit("    andl $1, %eax");
            return;
        }
        if narrow {
            // PF is the parity of the low byte of the flag-setting result, and
            // both forms read only bits 0-15 of %eax -- which the load's
            // extension (zero for unsigned, all-ones for signed) cannot reach
            // -- so neither needs a mask.  A byte has nothing to fold.
            if byte {
                self.state.emit("    testb %al, %al");
            } else {
                self.state.emit("    xorb %ah, %al");
            }
            self.state.emit("    setnp %al");
            self.state.emit("    movzbl %al, %eax");
            return;
        }
        // %ecx is staged the same way the SWAR count above stages it:
        // -mregparm=3 may hold a live argument there, so the pair brackets the
        // sequence and the dead-scratch peephole removes it when the register is
        // free.  (The 8086 backend has no such peephole -- see the follow-up
        // note in `alu.rs` of the x86 backend -- so the pair stays here.  A
        // scratch-free form exists on paper, folding with `xorb %ah, %al` and
        // `roll`s, but it counts one byte twice: the fold lands in bits 24-31
        // after the rotate, not in the byte the next XOR reads.)
        self.state.emit("    pushl %ecx");
        self.state.emit("    movl %eax, %ecx");
        self.state.emit("    shrl $16, %ecx");
        self.state.emit("    xorl %ecx, %eax");
        self.state.emit("    xorb %ah, %al");
        self.state.emit("    setnp %al");
        self.state.emit("    movzbl %al, %eax");
        self.state.emit("    popl %ecx");
    }

    /// PARITY of a 64-bit value held in %eax:%edx.
    ///
    /// The high half XORs into the low half first -- parity of the concatenation
    /// is the XOR of the halves' parities -- and the 32-bit sequence above then
    /// finishes it, so the whole 64-bit reduction is one instruction longer than
    /// the 32-bit one and still shorter than half of the 64-bit count.
    pub(super) fn emit_i64_parity_impl(&mut self) {
        if self.popcnt_enabled {
            self.state.emit("    popcntl %eax, %eax");
            self.state.emit("    popcntl %edx, %edx");
            self.state.emit("    addl %edx, %eax");
            self.state.emit("    andl $1, %eax");
            return;
        }
        self.state.emit("    xorl %edx, %eax");
        self.state.emit("    pushl %ecx");
        self.state.emit("    movl %eax, %ecx");
        self.state.emit("    shrl $16, %ecx");
        self.state.emit("    xorl %ecx, %eax");
        self.state.emit("    xorb %ah, %al");
        self.state.emit("    setnp %al");
        self.state.emit("    movzbl %al, %eax");
        self.state.emit("    popl %ecx");
    }

    /// Operand location for the direct-to-dest ALU path.
    fn binop_loc(&self, op: &Operand) -> Option<BinopLoc> {
        match op {
            Operand::Const(_) => Self::const_as_imm32(op).map(BinopLoc::Imm),
            Operand::Value(v) => {
                if self.state.wide_values.contains(&v.0)
                    || self.state.is_alloca(v.0)
                    || self.state.f128_direct_slots.contains(&v.0)
                {
                    // Alloca "values" are addresses (leal), wide values are
                    // pairs — neither fits a single 32-bit operand.
                    return None;
                }
                if let Some(&phys) = self.reg_assignments.get(&v.0) {
                    return Some(BinopLoc::Reg(super::emit::require_gp_home(phys)));
                }
                self.state
                    .get_slot(v.0)
                    .map(|slot| BinopLoc::Slot(self.slot_ref(slot)))
            }
        }
    }

    /// Multiply `dest = src * imm` (bare register names; they may alias)
    /// without `imull` when a chain of 1-cycle LEA/shift/add/sub steps is
    /// cheaper. No scratch register is ever used, so the direct path's
    /// "%eax/%ecx/%edx untouched" invariant holds. Returns false when
    /// `imull $imm` is the right choice; the caller emits it.
    ///
    /// Policy (measured, see docs/I686_ALU_AUDIT.md):
    /// * -Os/-Oz: only single instructions that are ≤ the 3-byte
    ///   `imull $imm8,%r,%r` (xor / mov / leal (n,n,k) / addl d,d / shll /
    ///   negl); the 7-byte `leal (,%n,k)` form is excluded.
    /// * speed: up to two dependent 1c steps (2c latency, 2 µops) beat the
    ///   3c `imull`; a third step is admitted only when the chain starts with
    ///   a `movl` (eliminated at rename on every P-core since Ivy Bridge, so
    ///   the dependent latency stays 2c). This is the same admission rule as
    ///   GCC's synth_mult and LLVM's `combineMulSpecial` (11 = x+2·5x,
    ///   7 = 8x−x, 17 = 16x+x, 24 = 3x·8, −3 = −(3x), ...), derived here by a
    ///   bounded search instead of a hand-maintained table so every constant
    ///   in the admissible space is covered and the byte-cheapest form wins.
    fn try_emit_mul_imm_reg(&mut self, src: &str, dest: &str, imm: i64) -> bool {
        let same = src == dest;
        let imm = imm as i32;
        if imm == 0 {
            emit!(self.state, "    xorl %{}, %{}", dest, dest);
            return true;
        }
        let budget = if self.optimize_for_size {
            1
        } else if same {
            2
        } else {
            3
        };
        let Some(chain) = synth_mul(imm as u32, same, budget, !self.optimize_for_size) else {
            return false;
        };
        for step in chain {
            match step {
                MulStep::Mov => emit!(self.state, "    movl %{}, %{}", src, dest),
                MulStep::LeaSrcSrc(k) => {
                    if k == 1 {
                        emit!(self.state, "    leal (%{}, %{}), %{}", src, src, dest)
                    } else {
                        emit!(
                            self.state,
                            "    leal (%{}, %{}, {}), %{}",
                            src,
                            src,
                            k,
                            dest
                        )
                    }
                }
                MulStep::LeaScaleSrc(k) => {
                    emit!(self.state, "    leal (, %{}, {}), %{}", src, k, dest)
                }
                MulStep::LeaSelf(k) => emit!(
                    self.state,
                    "    leal (%{}, %{}, {}), %{}",
                    dest,
                    dest,
                    k,
                    dest
                ),
                MulStep::LeaSrcPlus(k) => {
                    if k == 1 {
                        emit!(self.state, "    leal (%{}, %{}), %{}", src, dest, dest)
                    } else {
                        emit!(
                            self.state,
                            "    leal (%{}, %{}, {}), %{}",
                            src,
                            dest,
                            k,
                            dest
                        )
                    }
                }
                MulStep::Shl(k) => emit!(self.state, "    shll ${}, %{}", k, dest),
                MulStep::AddSelf => emit!(self.state, "    addl %{}, %{}", dest, dest),
                MulStep::AddSrc => emit!(self.state, "    addl %{}, %{}", src, dest),
                MulStep::SubSrc => emit!(self.state, "    subl %{}, %{}", src, dest),
                MulStep::Neg => emit!(self.state, "    negl %{}", dest),
            }
        }
        true
    }

    // ── Constant division / remainder strength reduction ──────────────────
    // The IR-level div_by_const pass is disabled on i686 (it emits 64-bit
    // mulhi sequences), so the codegen folds constant division itself with
    // 32-bit `mull`/`imull` mulhi — the exact sequences GCC/Clang/ICX emit
    // (verified against the godbolt oracle). Gated by !optimize_for_size:
    // `idiv` is shorter, so -Os/-Oz keep it. n is in %eax on entry; q/r is
    // left in %eax. Clobbers %ecx/%edx and NOTHING else; in particular no
    // stack traffic (a push/pop round trip costs ~5 cycles of store-forward
    // latency on the critical path, which is why the remainder forms keep
    // the dividend in %ecx instead).

    /// `q = n / d` (unsigned), n in %eax, d >= 2.
    fn emit_udiv_const_in_eax(&mut self, d: u32) {
        if d == 1 {
            return; // n / 1 == n
        }
        if d.is_power_of_two() {
            let k = d.trailing_zeros();
            if k != 0 {
                emit!(self.state, "    shrl ${}, %eax", k);
            }
            return;
        }
        let (m, s, add) = magic_u32(d);
        if add {
            // q = ((n - mulhi) >> 1 + mulhi) >> (s-1)
            self.state.emit("    movl %eax, %ecx"); // n
            emit!(self.state, "    movl ${}, %eax", m as i32);
            self.state.emit("    mull %ecx"); // edx = mulhi
            self.state.emit("    subl %edx, %ecx"); // n - q
            self.state.emit("    shrl $1, %ecx");
            emit!(self.state, "    leal (%edx, %ecx), %eax"); // q + t
            if s > 1 {
                emit!(self.state, "    shrl ${}, %eax", s - 1);
            }
        } else {
            emit!(self.state, "    movl ${}, %ecx", m as i32);
            self.state.emit("    mull %ecx"); // edx = mulhi
            self.state.emit("    movl %edx, %eax");
            if s > 0 {
                emit!(self.state, "    shrl ${}, %eax", s);
            }
        }
    }

    /// Unsigned magic quotient that PRESERVES the dividend: n in %eax on
    /// entry; on exit q is in %eax and n in %ecx (%edx clobbered). This is
    /// the shape every remainder / div+rem form needs (r = n - q*d), one
    /// `movl` longer than `emit_udiv_const_in_eax` but with no stack traffic.
    /// d must be a non-power-of-two >= 3.
    fn emit_udiv_magic_keep_n(&mut self, d: u32) {
        debug_assert!(d >= 3 && !d.is_power_of_two());
        let (m, s, add) = magic_u32(d);
        self.state.emit("    movl %eax, %ecx"); // n
        emit!(self.state, "    movl ${}, %eax", m as i32);
        self.state.emit("    mull %ecx"); // edx = mulhi(n, m)
        if add {
            // q = (((n - hi) >> 1) + hi) >> (s - 1), computed in %eax so
            // %ecx keeps n.
            self.state.emit("    movl %ecx, %eax");
            self.state.emit("    subl %edx, %eax");
            self.state.emit("    shrl $1, %eax");
            self.state.emit("    addl %edx, %eax");
            if s > 1 {
                emit!(self.state, "    shrl ${}, %eax", s - 1);
            }
        } else {
            self.state.emit("    movl %edx, %eax");
            if s > 0 {
                emit!(self.state, "    shrl ${}, %eax", s);
            }
        }
    }

    /// `r = n % d` (unsigned), n in %eax, d >= 2.
    fn emit_urem_const_in_eax(&mut self, d: u32) {
        if d == 1 {
            self.state.emit("    xorl %eax, %eax");
            return;
        }
        if d.is_power_of_two() {
            emit!(self.state, "    andl ${}, %eax", (d - 1) as i32);
            return;
        }
        // r = n - q*d with n kept in %ecx; q*d < 2^32 (q <= n/d), so the
        // product cannot overflow. The multiply-back reuses the LEA/shift
        // synthesiser (%eax -> %edx never aliases), e.g. `*7` = 8q - q.
        self.emit_udiv_magic_keep_n(d);
        if !self.try_emit_mul_imm_reg("eax", "edx", d as i64) {
            emit!(self.state, "    imull ${}, %eax, %edx", d as i32);
        }
        self.state.emit("    movl %ecx, %eax");
        self.state.emit("    subl %edx, %eax");
    }

    /// Signed magic quotient core for |d| >= 3 non-power-of-two: n in %eax
    /// on entry; on exit q = trunc(n / |d|) is in %edx, n is preserved in
    /// %ecx and %eax holds the sign mask of n (0 / -1). Callers finish the
    /// job (move to %eax, negate for negative divisors, or fold the
    /// remainder).
    fn emit_sdiv_magic_core(&mut self, ad: u32) {
        debug_assert!(ad >= 3 && !ad.is_power_of_two());
        let (m, s) = magic_s32(ad as i32);
        // q = mulhs(n, m) [+ n if m < 0] >> s - sign(n).
        self.state.emit("    movl %eax, %ecx"); // save n
        emit!(self.state, "    movl ${}, %eax", m);
        self.state.emit("    imull %ecx"); // edx = mulhs
        if m < 0 {
            self.state.emit("    addl %ecx, %edx"); // q += n
        }
        if s > 0 {
            emit!(self.state, "    sarl ${}, %edx", s);
        }
        self.state.emit("    movl %ecx, %eax");
        // Arithmetic shift: 0 for n >= 0, -1 for n < 0. The sign correction
        // subtracts this mask, so a LOGICAL shift (0/1) here would make every
        // negative dividend come out one low (sd3(-9) == -5 instead of -3).
        self.state.emit("    sarl $31, %eax"); // sign mask
        self.state.emit("    subl %eax, %edx"); // q -= sign
    }

    /// `q = n / d` (signed, trunc toward zero), n in %eax, d != 0, ±1.
    fn emit_sdiv_const_in_eax(&mut self, d: i32) {
        debug_assert!(d != 0 && d != 1 && d != -1);
        let ad = d.unsigned_abs();
        if ad.is_power_of_two() {
            let k = ad.trailing_zeros();
            // Sign-splat bias (shorter than the cmov form GCC uses):
            //   q = sar(n + (n<0 ? 2^k-1 : 0), k)
            self.state.emit("    cltd"); // edx = sign(n)
            emit!(self.state, "    shrl ${}, %edx", 32 - k);
            self.state.emit("    addl %edx, %eax");
            emit!(self.state, "    sarl ${}, %eax", k);
            if d < 0 {
                self.state.emit("    negl %eax");
            }
            return;
        }
        self.emit_sdiv_magic_core(ad);
        self.state.emit("    movl %edx, %eax");
        if d < 0 {
            self.state.emit("    negl %eax");
        }
    }

    /// `r = n % d` (signed), n in %eax, d != 0, ±1. Remainder sign follows
    /// the dividend, so `n % -d == n % d` and |d| is used throughout.
    fn emit_srem_const_in_eax(&mut self, d: i32) {
        debug_assert!(d != 0 && d != 1 && d != -1);
        let ad = d.unsigned_abs();
        if ad.is_power_of_two() {
            let k = ad.trailing_zeros();
            // Sign-splat trick (matches GCC): r = (n + bias) & mask - bias.
            self.state.emit("    cltd");
            emit!(self.state, "    shrl ${}, %edx", 32 - k);
            self.state.emit("    addl %edx, %eax");
            emit!(self.state, "    andl ${}, %eax", (ad - 1) as i32);
            self.state.emit("    subl %edx, %eax");
            return;
        }
        // r = n - q*|d|; q in %edx, n in %ecx after the core. The product
        // fits in 32 bits (|q*|d|| <= |n|).
        self.emit_sdiv_magic_core(ad);
        if !self.try_emit_mul_imm_reg("edx", "eax", ad as i64) {
            emit!(self.state, "    imull ${}, %edx, %eax", ad as i32);
        }
        self.state.emit("    subl %eax, %ecx");
        self.state.emit("    movl %ecx, %eax");
    }

    /// Fused constant div+rem: n in %eax on entry; on exit q in %eax and r
    /// in %edx — the register split the div/rem pair store logic expects
    /// (quotient from %eax, remainder from %edx, exactly like `divl`).
    /// Clobbers %ecx. d != 0 (unsigned d is passed as a positive i64).
    /// Returns false for shapes it does not fold (the caller then emits the
    /// plain `divl`/`idivl` pair head).
    fn emit_divrem_const_in_eax_edx(&mut self, signed: bool, d: i64) -> bool {
        if !signed {
            let Ok(d) = u32::try_from(d) else {
                return false;
            };
            match d {
                0 => return false,
                1 => {
                    self.state.emit("    xorl %edx, %edx");
                    return true;
                }
                _ if d.is_power_of_two() => {
                    let k = d.trailing_zeros();
                    self.state.emit("    movl %eax, %edx");
                    emit!(self.state, "    andl ${}, %edx", (d - 1) as i32);
                    emit!(self.state, "    shrl ${}, %eax", k);
                    return true;
                }
                _ => {
                    self.emit_udiv_magic_keep_n(d);
                    if !self.try_emit_mul_imm_reg("eax", "edx", d as i64) {
                        emit!(self.state, "    imull ${}, %eax, %edx", d as i32);
                    }
                    // r = n - q*d, landing in %edx.
                    self.state.emit("    subl %edx, %ecx");
                    self.state.emit("    movl %ecx, %edx");
                    return true;
                }
            }
        }
        let Ok(d) = i32::try_from(d) else {
            return false;
        };
        match d {
            0 => false,
            1 | -1 => {
                if d < 0 {
                    self.state.emit("    negl %eax");
                }
                self.state.emit("    xorl %edx, %edx");
                true
            }
            _ if d.unsigned_abs().is_power_of_two() => {
                let ad = d.unsigned_abs();
                let k = ad.trailing_zeros();
                // bias = n < 0 ? 2^k - 1 : 0 ; q = (n + bias) >> k ;
                // r = ((n + bias) & (2^k - 1)) - bias.
                self.state.emit("    cltd");
                emit!(self.state, "    shrl ${}, %edx", 32 - k);
                self.state.emit("    addl %edx, %eax");
                self.state.emit("    movl %eax, %ecx");
                emit!(self.state, "    andl ${}, %ecx", (ad - 1) as i32);
                self.state.emit("    subl %edx, %ecx");
                emit!(self.state, "    sarl ${}, %eax", k);
                if d < 0 {
                    self.state.emit("    negl %eax");
                }
                self.state.emit("    movl %ecx, %edx");
                true
            }
            _ => {
                let ad = d.unsigned_abs();
                self.emit_sdiv_magic_core(ad);
                // q in %edx, n in %ecx. r = n - q*|d|.
                if !self.try_emit_mul_imm_reg("edx", "eax", ad as i64) {
                    emit!(self.state, "    imull ${}, %edx, %eax", ad as i32);
                }
                self.state.emit("    subl %eax, %ecx");
                self.state.emit("    movl %edx, %eax");
                if d < 0 {
                    self.state.emit("    negl %eax");
                }
                self.state.emit("    movl %ecx, %edx");
                true
            }
        }
    }

    /// Compute a 32-bit int binop straight into the destination's register,
    /// bypassing the %eax round-trip (movl src,%eax; op ...; movl %eax,%dst
    /// -> op src,%dst). Returns false when the shape doesn't fit; the caller
    /// falls back to the accumulator path.
    ///
    /// The only register written besides the home is %ecx (a variable shift
    /// count), so the accumulator cache stays true unless the home IS %eax —
    /// which [`Self::note_home_written`] accounts for.
    fn try_emit_int_binop_direct(
        &mut self,
        dest: &Value,
        op: IrBinOp,
        lhs: &Operand,
        rhs: &Operand,
    ) -> bool {
        let Some(home) = self.dest_reg(dest) else {
            return false;
        };
        if !self.emit_int_binop_into_home(home, op, lhs, rhs) {
            return false;
        }
        self.note_home_written(dest, home);
        true
    }

    /// The body of [`Self::try_emit_int_binop_direct`]: `home = lhs op rhs`,
    /// or false with nothing emitted. Leaves the register caches alone; the
    /// caller owns them.
    fn emit_int_binop_into_home(
        &mut self,
        dphys: PhysReg,
        op: IrBinOp,
        lhs: &Operand,
        rhs: &Operand,
    ) -> bool {
        use BinopLoc::*;
        // Only simple two-address ALU ops, shifts, and mul.
        let is_alu = matches!(
            op,
            IrBinOp::Add | IrBinOp::Sub | IrBinOp::And | IrBinOp::Or | IrBinOp::Xor
        );
        let is_mul = op == IrBinOp::Mul;
        let is_shift = matches!(op, IrBinOp::Shl | IrBinOp::AShr | IrBinOp::LShr);
        if !is_alu && !is_mul && !is_shift {
            return false;
        }
        let d = super::emit::require_gp_home(dphys);
        let Some(l) = self.binop_loc(lhs) else {
            return false;
        };
        let Some(r) = self.binop_loc(rhs) else {
            return false;
        };

        let commutative = matches!(
            op,
            IrBinOp::Add | IrBinOp::And | IrBinOp::Or | IrBinOp::Xor | IrBinOp::Mul
        );
        let lhs_is_d = matches!(&l, Reg(n) if *n == d);
        let rhs_is_d = matches!(&r, Reg(n) if *n == d);

        // ── 3-operand LEA add: dest = reg + reg / reg + imm ──
        // `leal (%a,%b),%d` (3 bytes) beats `movl %a,%d; addl %b,%d` (4+),
        // and `leal imm(%a),%d` (3 bytes) beats `movl %a,%d; addl $imm,%d`.
        //
        // `Sub` is the same instruction here. `addl $-k, %d` and `subl $k, %d`
        // write the same bits (mod 2^32) and set every flag identically, so a
        // constant-subtract IS a constant-add: `leal -k(%a), %d` is a 3-byte
        // non-destructive form with no borrow chain to model. Without this arm
        // `x - 5` first moved x into the destination (`movl %edx,%eax;
        // subl $5,%eax`) while `x + 5` did not (`leal 5(%eax),%eax`) -- the
        // SAME arithmetic cost 3 instructions one way and 2 the other purely
        // because of the operator spelling. RISC-V already canonicalises this
        // way (`(Sub, k) if fits(-k) => ("addi", -k)`); this is the i686
        // equivalent.
        //
        // The negation is `wrapping_neg`, not `checked_neg`: `Sub` is
        // subtraction mod 2^32, so `x - i64::MIN` negates to `i64::MIN` again
        // and must not be rejected. The `-128..=127` displacement test below
        // still decides encodability, so a constant whose negation is only
        // representable as a full 32-bit immediate misses this arm and falls
        // through to `subl $imm`, exactly as before. Deliberately NOT extended
        // to the reg-reg case: `leal (%d,%a),%d` is not legal LEA (the
        // destination must differ from the base of a scaled term), and
        // commutativity does not apply to subtraction.
        let r_add = match (&op, &r) {
            (IrBinOp::Sub, Imm(i)) => Some(Imm(i.wrapping_neg())),
            _ => None,
        };
        if matches!(op, IrBinOp::Add | IrBinOp::Sub) {
            let r = match (&r_add, op) {
                (Some(neg), _) => neg,
                _ => &r,
            };
            // REG+REG is `Add`-ONLY, and that is a CORRECTNESS gate, not a
            // heuristic. `leal (%a,%b), %d` computes `a + b`; under a `Sub`
            // this arm would consume `l` and `r` while ignoring the negation
            // that `r_add` computed above, so it would silently drop the sign
            // and emit `a + b` for `a - b`. That exact shape miscompiled
            // `check_prefix_scan`'s constant-folded `reference()` from
            // `movl %edi,%edx; subl %esi,%edx` into `leal (%edi,%esi),%edx`,
            // turning every prefix-scan subtraction into an addition on i686.
            //
            // Reachability, stated exactly rather than assumed: for `Sub`,
            // `r` is an `Imm` (a register right operand keeps `r_add` at
            // `None`, which is the case this arm would have to handle), so
            // the `(Reg, Reg)` pattern below cannot match a `Sub` at all.
            // The `Add` guard therefore does not restate the match -- it
            // makes the invariant LOCAL and self-evident, so a future change
            // to `r_add` cannot silently re-open the hole the way it did once
            // already. The behavioural proof that `Sub` never folds reg+reg is
            // `check_i686_sub_immediate.sh`'s `k`-style shapes plus the whole
            // i686 corpus, which emit `movl; subl` for every subtraction.
            if matches!(op, IrBinOp::Add) {
                if let (Reg(a), Reg(b)) = (&l, &r) {
                    if *a != d && *b != d {
                        emit!(self.state, "    leal (%{}, %{}), %{}", a, b, d);
                        return true;
                    }
                }
            }
            if let (Reg(a), Imm(i)) = (&l, &r) {
                if *a != d && (-128..=127).contains(i) {
                    emit!(self.state, "    leal {}(%{}), %{}", i, a, d);
                    return true;
                }
            }
            // `Imm - Reg` is NOT a LEA. `leal i(%b), %d` computes `i + b`,
            // so under the `Sub` arm -- where `r` already holds the NEGATED
            // register -- this would emit `i + (-b)` for `i - b`, i.e. it
            // would ADD the subtrahend. That is the mirror image of the
            // reg+reg bug this commit fixes, and it miscompiled
            // `wrapv_byte_address.c`'s `ptr_sub` (`*(p - (3 - i*4))`):
            //
            //     before: movl $3,%edi ; subl %edx,%edi     (3 - i*4)
            //     after : leal 3(%edx),%edi                 (3 + i*4)  WRONG
            //
            // x86 has no negate-and-add addressing mode, so this shape must
            // fall through to `movl $i,%d; subl %b,%d`. Restricted to `Add`
            // for the same reason the reg+reg arm is: only then is `r` the
            // operand the LEA actually adds.
            if matches!(op, IrBinOp::Add) {
                if let (Imm(i), Reg(b)) = (&l, &r) {
                    if *b != d && (-128..=127).contains(i) {
                        emit!(self.state, "    leal {}(%{}), %{}", i, b, d);
                        return true;
                    }
                }
            }
        }

        // ── Immediate multiply: LEA / shift / addl strength reduction ──
        if is_mul {
            if let Imm(i) = r {
                match &l {
                    Reg(n) => {
                        if self.try_emit_mul_imm_reg(n, d, i) {
                            return true;
                        }
                        emit!(self.state, "    imull ${}, %{}, %{}", i, n, d);
                    }
                    Slot(sr) => match i {
                        0 => emit!(self.state, "    xorl %{}, %{}", d, d),
                        1 => emit!(self.state, "    movl {}, %{}", sr, d),
                        -1 => {
                            emit!(self.state, "    movl {}, %{}", sr, d);
                            emit!(self.state, "    negl %{}", d);
                        }
                        _ => emit!(self.state, "    imull ${}, {}, %{}", i, sr, d),
                    },
                    Imm(li) => {
                        let prod = li.wrapping_mul(i);
                        if prod == 0 {
                            emit!(self.state, "    xorl %{}, %{}", d, d);
                        } else {
                            emit!(self.state, "    movl ${}, %{}", prod, d);
                        }
                    }
                }
                return true;
            }
        }

        // ── Variable shifts: count in %cl, value in d. %ecx is clobbered, so
        // refuse when d == %ecx (the count would overwrite the value). The
        // scratch-hazard analysis already treats variable shifts as %ecx
        // hazards, so no other live value may sit in %ecx across this point.
        if is_shift {
            if let Imm(i) = r {
                let sh = (i as u32) & 31;
                let mnem = shift_mnemonic(op);
                if sh == 0 {
                    // x << 0 == x: copy lhs into dest if needed.
                    if !lhs_is_d {
                        match &l {
                            Reg(n) => emit!(self.state, "    movl %{}, %{}", n, d),
                            Slot(sr) => emit!(self.state, "    movl {}, %{}", sr, d),
                            Imm(v) => emit!(self.state, "    movl ${}, %{}", v, d),
                        }
                    }
                    return true;
                }
                if lhs_is_d {
                    emit!(self.state, "    {} ${}, %{}", mnem, sh, d);
                    return true;
                }
                if rhs_is_d {
                    return false; // count is dest: needs a temp; let the acc path handle it
                }
                match &l {
                    Reg(n) => emit!(self.state, "    movl %{}, %{}", n, d),
                    Slot(sr) => emit!(self.state, "    movl {}, %{}", sr, d),
                    Imm(v) => emit!(self.state, "    movl ${}, %{}", v, d),
                }
                emit!(self.state, "    {} ${}, %{}", mnem, sh, d);
                return true;
            }
            // Variable count.
            if d == "ecx" {
                return false;
            }
            if rhs_is_d {
                return false; // value == count in dest: needs a temp
            }
            // Copy lhs into d first (may read %ecx), then load the count.
            if !lhs_is_d {
                match &l {
                    Reg(n) => emit!(self.state, "    movl %{}, %{}", n, d),
                    Slot(sr) => emit!(self.state, "    movl {}, %{}", sr, d),
                    Imm(v) => emit!(self.state, "    movl ${}, %{}", v, d),
                }
            }
            match &r {
                Reg(n) => emit!(self.state, "    movl %{}, %ecx", n),
                Slot(sr) => emit!(self.state, "    movl {}, %ecx", sr),
                Imm(_) => unreachable!("imm handled above"),
            }
            let mnem = shift_mnemonic(op);
            emit!(self.state, "    {} %cl, %{}", mnem, d);
            // The count went through %ecx, the secondary staging register.
            self.state.reg_cache.invalidate_sec();
            return true;
        }

        let mnem: String = if is_mul {
            "imull".to_string()
        } else {
            format!("{}l", alu_mnemonic(op))
        };
        let rhs_str = |loc: &BinopLoc| -> String {
            match loc {
                Reg(n) => format!("%{}", n),
                Slot(sr) => sr.clone(),
                Imm(i) => format!("${}", i),
            }
        };

        if lhs_is_d {
            // dest op= rhs. rhs may be d itself (fine: d op= d).
            emit!(self.state, "    {} {}, %{}", mnem, rhs_str(&r), d);
            return true;
        }
        if rhs_is_d {
            if !commutative {
                // `x - d` with the destination holding the SUBTRAHEND really
                // needs a temp, so decline. (The constant case never reaches
                // here: `rhs_is_d` means `r` is `Reg(d)`, and a constant `Sub`
                // was already canonicalised to `Add` by its caller.)
                return false;
            }
            // dest op= lhs (commutative).
            emit!(self.state, "    {} {}, %{}", mnem, rhs_str(&l), d);
            return true;
        }
        // dest gets a fresh copy of lhs, then op rhs. rhs proven != d above.
        match &l {
            Reg(n) => emit!(self.state, "    movl %{}, %{}", n, d),
            Slot(sr) => emit!(self.state, "    movl {}, %{}", sr, d),
            Imm(i) => emit!(self.state, "    movl ${}, %{}", i, d),
        }
        emit!(self.state, "    {} {}, %{}", mnem, rhs_str(&r), d);
        true
    }

    /// 32-bit `BitTest` whose base has a register home: `btl idx, %base;
    /// setc %al; movzbl %al,%eax` reads the base in place, where the generic
    /// path stages it into the accumulator first (`movl %base,%eax; btl
    /// idx,%eax; ...`).  No zero idiom ahead of the test: %eax stays free
    /// until `setc`, so when the base's producer could have written %eax
    /// directly the peephole still renames the base's home into it (ICU's
    /// `U8_IS_VALID_LEAD4_AND_T1`, `movsbl (..),%eax; btl %ebx,%eax`), which
    /// a pre-zeroed %eax would block and cost a callee-saved register.  The
    /// index is an immediate (reduced modulo 32), its own register home, or
    /// staged through %ecx.  Declined for an %eax base (the result register),
    /// an %ecx base (possibly the index staging register), and a base the
    /// accumulator still holds: the generic path then stages nothing either,
    /// and keeping the test on %eax leaves the home's copy dead, so the
    /// peephole drops the home and with it a callee-saved push/pop pair (ICU
    /// `U8_IS_VALID_LEAD4_AND_T1` at -m32: 16 instructions, 18 in place).
    fn try_emit_bit_test_reg_base(
        &mut self,
        dest: &Value,
        base: &Operand,
        index: &Operand,
        ty: IrType,
    ) -> bool {
        let (Operand::Value(bv), IrType::I32 | IrType::U32) = (base, ty) else {
            return false;
        };
        if self.state.reg_cache.acc_has(bv.0, false) {
            return false;
        }
        let Some(base_ref) = self.direct_reg_src_ref(bv) else {
            return false;
        };
        if base_ref == "%eax" || base_ref == "%ecx" {
            return false;
        }
        let own_reg = match index {
            Operand::Value(iv) => self.direct_reg_src_ref(iv),
            Operand::Const(_) => None,
        };
        let idx = match (Self::const_as_imm32(index), own_reg) {
            (Some(imm), _) => format!("${}", (imm as u32) % 32),
            (None, Some(r)) => r,
            (None, None) => {
                self.operand_to_ecx(index);
                "%ecx".to_string()
            }
        };
        emit!(self.state, "    btl {}, {}", idx, base_ref);
        self.state.emit("    setc %al");
        self.state.emit("    movzbl %al, %eax");
        self.state.reg_cache.invalidate_acc();
        self.store_eax_to(dest);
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
        // Same-block div/rem pair fusion (compute_i686_divrem_pairs). The
        // TAIL of a pair emits nothing — its result was stored by the HEAD's
        // dual-store emission further up in this block. The HEAD emits one
        // divl/idivl and stores its own result AND the partner's.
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
                // claim about this dest (it was never staged through %eax),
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
                let fused =
                    self.emit_divrem_pair_head(dest, op, lhs, rhs, partner_dest, partner_from_eax);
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
        // Direct-to-dest path: skip the accumulator entirely when the dest
        // has a register and both operands are register/slot/imm-resident.
        if self.try_emit_int_binop_direct(dest, op, lhs, rhs) {
            return;
        }
        if op == IrBinOp::BitTest && self.try_emit_bit_test_reg_base(dest, lhs, rhs, ty) {
            return;
        }
        // Immediate optimization for ALU ops
        if matches!(
            op,
            IrBinOp::Add | IrBinOp::Sub | IrBinOp::And | IrBinOp::Or | IrBinOp::Xor
        ) {
            if let Some(imm) = Self::const_as_imm32(rhs) {
                self.operand_to_eax(lhs);
                // ── `Sub` by a constant IS `Add` by its negation ──
                // `addl $-k, %eax` and `subl $k, %eax` write the same bits
                // (mod 2^32) and set every flag identically, so emitting the
                // negated immediate is exact, not an approximation. It buys
                // the commutative operand forms below: the memory-source `c`
                // operand of `x - c` and the LEA fold both key off `Add`, and
                // the same canonicalisation is what RISC-V already does at
                // its immediate-select (`(Sub, k) if fits(-k) => ("addi",
                // -k)`).
                //
                // `wrapping_neg` is required: `Sub` is subtraction mod 2^32,
                // so `x - i64::MIN` negates back to `i64::MIN` and must not
                // be rejected. Encodability is still `const_as_imm32`'s call
                // on the RESULT, so a constant whose negation is not a
                // valid 32-bit immediate simply misses the fast path and
                // falls through unchanged.
                // No re-check on the negated value is needed: `imm` already
                // passed `const_as_imm32` as a 32-bit pattern, and negation
                // is a bit operation on that same 32-bit pattern
                // (`wrapping_neg` of a value in `i32::MIN..=u32::MAX`
                // truncated to 32 bits stays inside it), so the result is
                // encodable exactly when the original was.
                //
                // The one value that leaves the i32 print range is
                // `i32::MIN`, whose negation is `+2147483648`. Re-normalise
                // through `u32` so the assembly says `$-2147483648` like
                // every other site: same 4-byte immediate field (0x80000000),
                // just the conventional spelling instead of an unsigned
                // literal that reads like it overflowed.
                let (op, imm) = match op {
                    IrBinOp::Sub => (IrBinOp::Add, (imm.wrapping_neg() as u32 as i32) as i64),
                    o => (o, imm),
                };
                let mnem = alu_mnemonic(op);
                emit!(self.state, "    {}l ${}, %eax", mnem, imm);
                self.state.reg_cache.invalidate_acc();
                self.store_eax_to(dest);
                return;
            }
        }

        // Immediate multiply. A register-homed lhs is read in place (the
        // linear scan guarantees the register holds the value, exactly as
        // direct_reg_src_ref relies on), which turns `movl %r,%eax; imull
        // $c,%eax,%eax` into a src != dest LEA chain from %r into %eax.
        if op == IrBinOp::Mul {
            if let Some(imm) = Self::const_as_imm32(rhs) {
                if let Some(BinopLoc::Reg(src)) = self.binop_loc(lhs) {
                    if !self.try_emit_mul_imm_reg(src, "eax", imm) {
                        emit!(self.state, "    imull ${}, %{}, %eax", imm, src);
                    }
                    self.state.reg_cache.invalidate_acc();
                    self.store_eax_to(dest);
                    return;
                }
                self.operand_to_eax(lhs);
                if !self.try_emit_mul_imm_reg("eax", "eax", imm) {
                    emit!(self.state, "    imull ${}, %eax, %eax", imm);
                }
                self.state.reg_cache.invalidate_acc();
                self.store_eax_to(dest);
                return;
            }
        }

        // Immediate shift
        if matches!(op, IrBinOp::Shl | IrBinOp::AShr | IrBinOp::LShr) {
            if let Some(imm) = Self::const_as_imm32(rhs) {
                self.operand_to_eax(lhs);
                let mnem = shift_mnemonic(op);
                let shift_amount = (imm as u32) & 31;
                if shift_amount != 0 {
                    emit!(self.state, "    {} ${}, %eax", mnem, shift_amount);
                }
                self.state.reg_cache.invalidate_acc();
                self.store_eax_to(dest);
                return;
            }
        }

        // Constant division/remainder strength reduction (magic numbers and
        // signed power-of-two bias) — the sequences GCC/Clang/ICX emit, and
        // far faster than idiv/div. Skipped at -Os/-Oz where idiv is shorter.
        if !self.optimize_for_size
            && matches!(
                op,
                IrBinOp::UDiv | IrBinOp::SDiv | IrBinOp::URem | IrBinOp::SRem
            )
        {
            if let Some(imm) = Self::const_as_imm32(rhs) {
                // imm == 0 is UB for both div and rem: fall through so the
                // general path emits `divl $0` (traps, matching C semantics).
                let handled = match op {
                    IrBinOp::UDiv if imm > 0 => {
                        self.operand_to_eax(lhs);
                        self.emit_udiv_const_in_eax(imm as u32);
                        true
                    }
                    IrBinOp::URem if imm > 0 => {
                        self.operand_to_eax(lhs);
                        self.emit_urem_const_in_eax(imm as u32);
                        true
                    }
                    IrBinOp::SDiv if imm != 0 => {
                        self.operand_to_eax(lhs);
                        match imm {
                            1 => {} // x/1 == x
                            -1 => self.state.emit("    negl %eax"),
                            d => self.emit_sdiv_const_in_eax(d as i32),
                        }
                        true
                    }
                    IrBinOp::SRem if imm != 0 => {
                        self.operand_to_eax(lhs);
                        match imm {
                            1 | -1 => self.state.emit("    xorl %eax, %eax"),
                            d => self.emit_srem_const_in_eax(d as i32),
                        }
                        true
                    }
                    _ => false,
                };
                if handled {
                    self.state.reg_cache.invalidate_acc();
                    self.store_eax_to(dest);
                    return;
                }
            }
        }

        // General case: load lhs to eax; a REGISTER-resident rhs is used in
        // place (`op %reg,%eax` — the read is identical to the `movl
        // %reg,%ecx` staging it replaces), anything else stages through %ecx.
        // Variable shifts need the count in %cl, and div/idiv must not take
        // its divisor from %edx (the high half of the dividend), so those two
        // shapes always stage. Slot values deliberately stage too: their slots
        // are finalized lazily (see direct_reg_src_ref); the peephole folds
        // them after materialization.
        self.operand_to_eax(lhs);
        // `rol`/`ror` take their variable count from %cl exactly like the
        // shifts, so they share the staging that pins the rhs there.
        let var_shift = matches!(
            op,
            IrBinOp::Shl
                | IrBinOp::AShr
                | IrBinOp::LShr
                | IrBinOp::RotateLeft
                | IrBinOp::RotateRight
        );
        let div_like = matches!(
            op,
            IrBinOp::SDiv | IrBinOp::UDiv | IrBinOp::SRem | IrBinOp::URem
        );
        let rhs_ref: String = if let Operand::Value(rv) = rhs {
            // div/idiv: register-homed ALLOCAS also qualify as direct
            // divisors. operand_to_ecx reads exactly `movl %home,%ecx` for
            // them (the register holds the value), so `divl %home` is the
            // identical read without the %ecx relay — which in turn keeps
            // %ecx clean across the div for the register allocator's hazard
            // model. %edx (dividend high half) and %eax (just clobbered by
            // operand_to_eax(lhs)) stay excluded and stage through %ecx.
            let direct = if div_like {
                self.div_rhs_direct_ref(rv)
            } else {
                self.direct_reg_src_ref(rv)
            };
            if var_shift || (div_like && matches!(&direct, Some(r) if r == "%edx")) {
                self.operand_to_ecx(rhs);
                "%ecx".to_string()
            } else {
                match direct {
                    Some(r) => r,
                    None => {
                        self.operand_to_ecx(rhs);
                        "%ecx".to_string()
                    }
                }
            }
        } else if !div_like
            && !matches!(
                op,
                IrBinOp::Shl
                    | IrBinOp::AShr
                    | IrBinOp::LShr
                    | IrBinOp::RotateLeft
                    | IrBinOp::RotateRight
            )
        {
            // An immediate is an immediate in the encoding -- but only for the
            // instructions that HAVE an immediate form. `div`/`idiv` take a
            // register or memory operand and nothing else, so a constant
            // divisor must still be staged into `%ecx`; the shift and rotate
            // counts are pinned in `%cl` above for the same reason.
            //
            // This arm used to fall into the `else` below, which staged EVERY
            // non-value rhs through `%ecx`, so `return x & -13u;` opened with a
            // dead `movl $-13, %ecx` that nothing read (the `andl` beside it
            // takes the immediate directly). That was a pure decoder-slot and
            // register waste in every constant-ALU body, and it kept `%ecx`
            // occupied as a live-range obstacle for no reason.
            match Self::const_as_imm32(rhs) {
                Some(imm) => format!("${}", imm),
                None => {
                    self.operand_to_ecx(rhs);
                    "%ecx".to_string()
                }
            }
        } else {
            self.operand_to_ecx(rhs);
            "%ecx".to_string()
        };

        match op {
            IrBinOp::Add => emit!(self.state, "    addl {}, %eax", rhs_ref),
            IrBinOp::Sub => emit!(self.state, "    subl {}, %eax", rhs_ref),
            IrBinOp::Mul => emit!(self.state, "    imull {}, %eax", rhs_ref),
            IrBinOp::And => emit!(self.state, "    andl {}, %eax", rhs_ref),
            IrBinOp::Or => emit!(self.state, "    orl {}, %eax", rhs_ref),
            IrBinOp::Xor => emit!(self.state, "    xorl {}, %eax", rhs_ref),
            IrBinOp::Shl => self.state.emit("    shll %cl, %eax"),
            IrBinOp::AShr => self.state.emit("    sarl %cl, %eax"),
            IrBinOp::LShr => self.state.emit("    shrl %cl, %eax"),
            IrBinOp::RotateLeft | IrBinOp::RotateRight => {
                // i386 `rol`/`ror` are baseline ISA (no feature gate, unlike
                // BMI2's `rorx`), and the hardware count mask is mod 32 — the
                // same reduction the IR's rotate semantics define for a
                // 32-bit operand.  This is the single-instruction form of the
                // `ROTL32`/`ROTR` triple that every hash and the kernel's
                // preboot decompressor spell out portably.
                // Width-aware: the truncation-aware `bit_idioms` pattern
                // produces sub-word rotates for this target
                // (`target_min_rotate_bits(I686) == 8`), and `rolb`/`rolw`
                // rotate at the operand width with an effective count of
                // `(count & 31) mod width` — exact at every sub-word width,
                // the same lowering x86-64 uses. An unconditional `roll`
                // would drag the zeroed upper bits through the value and
                // miscompile every I8/I16 rotate.
                //
                // Sub-word values stage into %eax with NO zero-extension
                // guarantee (register homes and slots carry full 32-bit
                // histories), so normalize with movzbl/movzwl first: unlike
                // add/shift, a rotate feeds the upper bits back into the
                // result, and garbage there corrupts even the low byte.
                let left = op == IrBinOp::RotateLeft;
                let (mnem, acc, width): (&str, &str, i64) = match ty {
                    IrType::I8 | IrType::U8 => {
                        self.state.emit("    movzbl %al, %eax");
                        (if left { "rolb" } else { "rorb" }, "al", 8)
                    }
                    IrType::I16 | IrType::U16 => {
                        self.state.emit("    movzwl %ax, %eax");
                        (if left { "rolw" } else { "rorw" }, "ax", 16)
                    }
                    _ => (if left { "roll" } else { "rorl" }, "eax", 32),
                };
                match Self::const_as_imm32(rhs) {
                    Some(imm) => {
                        let amount = (imm as i64).rem_euclid(width);
                        if amount != 0 {
                            self.state
                                .out
                                .emit_instr_imm_reg(&format!("    {mnem}"), amount, acc);
                        }
                    }
                    None => self.state.emit(&format!("    {mnem} %cl, %{acc}")),
                }
            }
            IrBinOp::Bzhi => crate::ir::ops::bzhi_outside_x86_64(),
            IrBinOp::UMulHigh | IrBinOp::SMulHigh => crate::ir::ops::mul_high_unsupported_here(),
            IrBinOp::BitSet | IrBinOp::BitClear | IrBinOp::BitToggle => {
                // `bts`/`btr`/`btc` write the base back into %eax and read the
                // index modulo the operand width, exactly the operation's
                // contract.
                // The 32-bit form is the one this target creates (a 64-bit
                // operation never reaches a 32-bit target: the wide-int pair
                // path has no bit-modify lowering, so the producing pass
                // refuses it -- see `IrBinOp::BitSet`).
                let mnem = match op {
                    IrBinOp::BitSet => "bts",
                    IrBinOp::BitClear => "btr",
                    _ => "btc",
                };
                match ty {
                    IrType::I32 | IrType::U32 | IrType::Ptr => match Self::const_as_imm32(rhs) {
                        Some(imm) => {
                            let bit = (imm as u32) % 32;
                            self.state.out.emit_instr_imm_reg(
                                &format!("    {mnem}l"),
                                bit as i64,
                                "eax",
                            );
                        }
                        None => emit!(self.state, "    {mnem}l {}, %eax", rhs_ref),
                    },
                    // Sub-word widths have no i386 bit-modify form (and
                    // `btsw` would need the index's 16-bit name); reduce the
                    // index explicitly, which is the same modulo the
                    // operation defines, and let consumers truncate.  The
                    // index is re-staged through %ecx so the reduction cannot
                    // clobber a register home.
                    _ => {
                        self.operand_to_ecx(rhs);
                        let bits = (ty.size() * 8) as u32;
                        self.state.emit(&format!("    andl ${}, %ecx", bits - 1));
                        self.state.emit(&format!("    {mnem}l %ecx, %eax"));
                    }
                }
            }
            IrBinOp::BitTest => {
                // i686 BT stores the selected bit directly in CF. The 32-bit
                // form masks the index modulo 32; subword operations must
                // reduce modulo their own width first or an index of 8/16
                // would select a live bit outside the IR value.
                let bits = (ty.size() * 8) as u32;
                debug_assert!(matches!(bits, 8 | 16 | 32));
                if let Some(imm) = Self::const_as_imm32(rhs) {
                    let bit = (imm as u32) % bits;
                    self.state
                        .out
                        .emit_instr_imm_reg("    btl", bit as i64, "eax");
                } else if bits < 32 {
                    self.operand_to_ecx(rhs);
                    self.state.emit(&format!("    andl ${}, %ecx", bits - 1));
                    self.state.emit("    btl %ecx, %eax");
                } else {
                    // The index is wherever the shared staging above put it:
                    // a direct register home or %ecx. The old hardcoded
                    // `btl %ecx,%eax` read a STALE %ecx whenever the index
                    // had a register home (set_membership at -m32: byte '/'
                    // classified as an XML name char).
                    emit!(self.state, "    btl {}, %eax", rhs_ref);
                }
                self.state.emit("    setc %al");
                self.state.emit("    movzbl %al, %eax");
            }
            IrBinOp::SDiv => {
                self.state.emit("    cltd");
                emit!(self.state, "    idivl {}", rhs_ref);
            }
            IrBinOp::UDiv => {
                self.state.emit("    xorl %edx, %edx");
                emit!(self.state, "    divl {}", rhs_ref);
            }
            IrBinOp::SRem => {
                self.state.emit("    cltd");
                emit!(self.state, "    idivl {}", rhs_ref);
                // Remainder born in %edx: when the dest is HOMED in %edx the
                // relay through %eax (movl %edx,%eax; movl %eax,%edx) is a
                // pure no-op pair — the result is already home.
                if self.dest_reg(dest) == Some(PhysReg(5)) {
                    self.state.reg_cache.invalidate_acc();
                    return;
                }
                self.state.emit("    movl %edx, %eax");
            }
            IrBinOp::URem => {
                self.state.emit("    xorl %edx, %edx");
                emit!(self.state, "    divl {}", rhs_ref);
                if self.dest_reg(dest) == Some(PhysReg(5)) {
                    self.state.reg_cache.invalidate_acc();
                    return;
                }
                self.state.emit("    movl %edx, %eax");
            }
        }
        self.state.reg_cache.invalidate_acc();
        self.store_eax_to(dest);
    }

    /// Emit the HEAD of a fused same-block div/rem pair: one divl/idivl
    /// computes both results; store the head's own result from its natural
    /// output register (%edx for rem, %eax for div) and the partner's from
    /// the register its flavour demands. Mirrors the general-path staging
    /// (direct register-homed divisor incl. register-homed allocas, %ecx
    /// staging otherwise).
    ///
    /// STORE ORDER IS LOAD-BEARING. The two results live in %eax (quotient)
    /// and %edx (remainder) until stored. Storing the %eax side into a home
    /// of %edx (`movl %eax,%edx`) destroys the remainder before it is
    /// stored; symmetrically, storing the %edx side into an %eax home
    /// destroys the quotient. The order below stores the %edx side first
    /// unless that side's store writes %eax — and when BOTH conflict
    /// (quotient homed %edx AND remainder homed %eax) no order works, so
    /// the pair is BROKEN: this returns false, the caller falls through to
    /// the standalone path, and the tail (marked in divrem_broken_tails)
    /// emits its own division. The head is always emitted before the tail
    /// (same block, earlier position), so the marker is set in time.
    ///
    /// Returns true when the fused emission completed.
    fn emit_divrem_pair_head(
        &mut self,
        dest: &Value,
        op: IrBinOp,
        lhs: &Operand,
        rhs: &Operand,
        partner_dest: u32,
        partner_from_eax: bool,
    ) -> bool {
        let signed = matches!(op, IrBinOp::SDiv | IrBinOp::SRem);
        let self_is_div = matches!(op, IrBinOp::UDiv | IrBinOp::SDiv);
        self.operand_to_eax(lhs);
        // Constant divisor (speed builds): ONE magic-number sequence yields
        // q in %eax and r = n - q*d in %edx — the same register split as
        // `divl`, so the store logic below is shared. Unsigned divisors
        // >= 2^31 come through as negative imm32 and take the `divl` path
        // (imm == 0 is UB and traps there too, matching C).
        // The magic-number sequence is only valid for the divisors it was
        // built for: a signed division by any non-zero immedate, or an
        // UNSIGNED division by a positive one. An unsigned divisor >= 2^31 is
        // a negative `i32`; it must NOT be folded (the sequence would treat it
        // as signed) and must NOT reach `divl $imm` either -- `div` has no
        // immediate form -- so it stages through `%ecx` like any other
        // register operand. `const_as_imm32` reports the encodable 32-bit
        // pattern, which is a wider question than "is this divisor foldable",
        // so the divisor test is stated here instead of leaning on the
        // helper's range check.
        let divisor = Self::const_as_imm32(rhs);
        let folded = if !self.optimize_for_size {
            match divisor {
                Some(d) if d != 0 && (signed || d > 0) => {
                    self.emit_divrem_const_in_eax_edx(signed, d)
                }
                _ => false,
            }
        } else {
            false
        };
        if !folded {
            let rhs_ref: String = if let Operand::Value(rv) = rhs {
                match self.div_rhs_direct_ref(rv) {
                    Some(r) => r,
                    None => {
                        self.operand_to_ecx(rhs);
                        "%ecx".to_string()
                    }
                }
            } else {
                self.operand_to_ecx(rhs);
                "%ecx".to_string()
            };
            if signed {
                self.state.emit("    cltd");
                emit!(self.state, "    idivl {}", rhs_ref);
            } else {
                self.state.emit("    xorl %edx, %edx");
                emit!(self.state, "    divl {}", rhs_ref);
            }
        }
        self.state.reg_cache.invalidate_acc();

        // Which value takes which output register:
        //   div-flavoured dest -> %eax, rem-flavoured dest -> %edx.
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
        // `compute_i686_divrem_pairs` only pairs OPPOSITE flavours, so the
        // partner's half is exactly the complement of the head's. Assert the
        // invariant rather than silently trusting it: when it was violated
        // (two `SRem`s of the same operands) the tail's dest was stored from
        // %eax and received the QUOTIENT.
        debug_assert_eq!(
            partner_from_eax, !self_is_div,
            "divrem pair must have opposite flavours (head self_is_div={self_is_div})"
        );

        let rem_home = self.dest_reg(&rem_dest).map(|p| p.0);
        let div_home = self.dest_reg(&div_dest).map(|p| p.0);
        // Immediately-consumed (accumulator-flow) values have neither a home
        // nor a slot: their consumer reads %eax directly (see operand_to_eax's
        // no-home fallback). The pair tail can never be one (the accumulator
        // analysis excludes tails), so at most the HEAD's own dest is
        // slotless — it must be materialised into %eax with a cache entry.
        let rem_slotless = rem_home.is_none() && self.state.get_slot(rem_dest.0).is_none();
        let div_slotless = div_home.is_none() && self.state.get_slot(div_dest.0).is_none();
        // store_edx(rem) writes %eax iff rem is HOMED in %eax (PhysReg 6);
        // store_eax(div) writes %edx iff div is HOMED in %edx (PhysReg 5).
        let edx_side_writes_eax = rem_home == Some(6);
        let eax_side_writes_edx = div_home == Some(5);

        // Deadlock screening: combinations where NO store order preserves
        // both results (each side's only copy sits in the register the other
        // side's store must overwrite). Break the pair — both sides then
        // emit standalone divisions, which is always correct.
        if (edx_side_writes_eax && eax_side_writes_edx)
            || (rem_slotless && eax_side_writes_edx)
            || (div_slotless && edx_side_writes_eax)
        {
            self.divrem_broken_tails.insert(partner_dest);
            return false;
        }
        if rem_slotless {
            // Quotient out first (its store cannot touch %edx here); then
            // move the remainder into %eax for its acc-flow consumer.
            self.store_eax_to(&div_dest);
            self.state.emit("    movl %edx, %eax");
            self.state.park_acc(rem_dest.0, false);
        } else if div_slotless {
            // Remainder out first (its store cannot touch %eax here); the
            // quotient is already in %eax — just claim the cache entry its
            // consumer will read.
            self.store_edx_to(&rem_dest);
            self.state.park_acc(div_dest.0, false);
        } else if edx_side_writes_eax {
            // Quotient first (its store cannot touch %edx here); then the
            // remainder store rewrites %eax — invalidate the acc claim the
            // quotient store just made.
            self.store_eax_to(&div_dest);
            self.store_edx_to(&rem_dest);
            self.state.reg_cache.invalidate_acc();
        } else {
            // Canonical order: remainder out of %edx first (homed there it
            // is a no-op, leaving %edx free for the quotient's store).
            self.store_edx_to(&rem_dest);
            self.store_eax_to(&div_dest);
        }
        true
    }
}

// ── Multiply-by-constant synthesis ───────────────────────────────────────────

/// One step of a synthesised `dest = src * imm` chain. `src` is never
/// written; `dest` is the accumulator. Steps that read `src` are only
/// generated when `src != dest` (see `synth_mul`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum MulStep {
    /// `movl %src, %dest`                  dest = src            (init)
    Mov,
    /// `leal (%src,%src,k), %dest`        dest = src * (k+1)    (init)
    LeaSrcSrc(u8),
    /// `leal (,%src,k), %dest`            dest = src * k        (init, 7 bytes)
    LeaScaleSrc(u8),
    /// `leal (%dest,%dest,k), %dest`      dest *= (k+1)
    LeaSelf(u8),
    /// `leal (%src,%dest,k), %dest`       dest = src + dest * k
    LeaSrcPlus(u8),
    /// `shll $k, %dest`                   dest <<= k
    Shl(u8),
    /// `addl %dest, %dest`                dest *= 2
    AddSelf,
    /// `addl %src, %dest`                 dest += src
    AddSrc,
    /// `subl %src, %dest`                 dest -= src
    SubSrc,
    /// `negl %dest`                       dest = -dest
    Neg,
}

impl MulStep {
    /// Encoded size in bytes for 32-bit operands without REX (what the
    /// tie-break minimises once the instruction count is minimal).
    fn bytes(self) -> u32 {
        match self {
            MulStep::Mov | MulStep::AddSelf | MulStep::AddSrc | MulStep::SubSrc | MulStep::Neg => 2,
            MulStep::LeaSrcSrc(_)
            | MulStep::LeaSelf(_)
            | MulStep::LeaSrcPlus(_)
            | MulStep::Shl(_) => 3,
            MulStep::LeaScaleSrc(_) => 7,
        }
    }
}

/// Find the cheapest chain of ≤ `budget` single-cycle steps computing
/// `dest = src * imm` (mod 2^32), or `None` when `imull` should be used.
///
/// * `same`: src and dest are the same register — only in-place steps
///   (LeaSelf / Shl / AddSelf / Neg) are admissible and the chain starts
///   from dest == src.
/// * `allow_scale_lea`: admit the 7-byte `leal (,%src,k)` form (speed
///   builds only; at -Os `imull` is smaller).
///
/// Cost model: primary = instruction count (each step is 1c latency and one
/// µop; `imull r32,imm` is 3c/1 µop, so a 2-step chain wins on latency and a
/// 3-step chain is admitted only when it starts with a rename-eliminated
/// `movl`), secondary = encoded bytes. Iterative deepening keeps the search
/// tiny (≤ ~20k nodes for budget 3) and results are memoised per
/// (imm, same, budget, allow_scale_lea), so the cost per multiply is a hash
/// lookup after the first occurrence.
pub(super) fn synth_mul(
    imm: u32,
    same: bool,
    budget: usize,
    allow_scale_lea: bool,
) -> Option<Vec<MulStep>> {
    use std::cell::RefCell;
    use std::collections::HashMap;
    thread_local! {
        static MEMO: RefCell<HashMap<(u32, bool, usize, bool), Option<Vec<MulStep>>>> =
            RefCell::new(HashMap::new());
    }
    let key = (imm, same, budget, allow_scale_lea);
    if let Some(hit) = MEMO.with(|m| m.borrow().get(&key).cloned()) {
        return hit;
    }
    let result = synth_mul_uncached(imm, same, budget, allow_scale_lea);
    MEMO.with(|m| m.borrow_mut().insert(key, result.clone()));
    result
}

fn synth_mul_uncached(
    imm: u32,
    same: bool,
    budget: usize,
    allow_scale_lea: bool,
) -> Option<Vec<MulStep>> {
    if imm == 0 {
        return None; // caller emits xorl
    }
    if same && imm == 1 {
        return Some(Vec::new());
    }
    struct Search {
        target: u32,
        same: bool,
        allow_scale_lea: bool,
        best: Option<(u32, Vec<MulStep>)>,
        path: Vec<MulStep>,
    }
    impl Search {
        fn consider(&mut self) {
            let bytes: u32 = self.path.iter().map(|s| s.bytes()).sum();
            if self.best.as_ref().is_none_or(|(b, _)| bytes < *b) {
                self.best = Some((bytes, self.path.clone()));
            }
        }
        fn go(&mut self, cur: Option<u32>, depth: usize) {
            if cur == Some(self.target) {
                // A 3-step chain must start with a rename-eliminated mov so
                // its dependent latency stays at two cycles.
                if self.path.len() < 3 || self.path.first() == Some(&MulStep::Mov) {
                    self.consider();
                }
                return;
            }
            if depth == 0 {
                return;
            }
            let step = |s: &mut Search, st: MulStep, next: u32| {
                s.path.push(st);
                s.go(Some(next), depth - 1);
                s.path.pop();
            };
            match cur {
                None => {
                    step(self, MulStep::Mov, 1);
                    for k in [1u8, 2, 4, 8] {
                        step(self, MulStep::LeaSrcSrc(k), 1 + k as u32);
                    }
                    if self.allow_scale_lea {
                        for k in [2u8, 4, 8] {
                            step(self, MulStep::LeaScaleSrc(k), k as u32);
                        }
                    }
                }
                Some(c) => {
                    for k in [2u8, 4, 8] {
                        step(self, MulStep::LeaSelf(k), c.wrapping_mul(1 + k as u32));
                    }
                    step(self, MulStep::AddSelf, c.wrapping_mul(2));
                    // Shifts that do not overflow past the 32-bit target
                    // magnitude; k = 1 is `addl d,d` (shorter).
                    let lz = c.leading_zeros();
                    for k in 2..=lz.min(31) as u8 {
                        step(self, MulStep::Shl(k), c << k);
                    }
                    step(self, MulStep::Neg, c.wrapping_neg());
                    if !self.same {
                        for k in [1u8, 2, 4, 8] {
                            step(
                                self,
                                MulStep::LeaSrcPlus(k),
                                c.wrapping_mul(k as u32).wrapping_add(1),
                            );
                        }
                        step(self, MulStep::AddSrc, c.wrapping_add(1));
                        step(self, MulStep::SubSrc, c.wrapping_sub(1));
                    }
                }
            }
        }
    }
    let mut s = Search {
        target: imm,
        same,
        allow_scale_lea,
        best: None,
        path: Vec::new(),
    };
    for depth in 1..=budget {
        s.go(if same { Some(1) } else { None }, depth);
        if let Some((_, chain)) = s.best.take() {
            return Some(chain);
        }
    }
    None
}

#[cfg(test)]
mod synth_mul_tests {
    use super::{MulStep, synth_mul};

    /// Interpret a chain symbolically: returns the multiple of `src` held in
    /// `dest` (mod 2^32), and checks the src/dest aliasing contract.
    fn eval(chain: &[MulStep], same: bool) -> u32 {
        let mut d: Option<u32> = if same { Some(1) } else { None };
        for &st in chain {
            d = Some(match (st, d) {
                (MulStep::Mov, None) => 1,
                (MulStep::LeaSrcSrc(k), None) => 1 + k as u32,
                (MulStep::LeaScaleSrc(k), None) => k as u32,
                (MulStep::LeaSelf(k), Some(c)) => c.wrapping_mul(1 + k as u32),
                (MulStep::LeaSrcPlus(k), Some(c)) => {
                    assert!(!same, "LeaSrcPlus reads src after dest was written");
                    c.wrapping_mul(k as u32).wrapping_add(1)
                }
                (MulStep::Shl(k), Some(c)) => c << k,
                (MulStep::AddSelf, Some(c)) => c.wrapping_mul(2),
                (MulStep::AddSrc, Some(c)) => {
                    assert!(!same);
                    c.wrapping_add(1)
                }
                (MulStep::SubSrc, Some(c)) => {
                    assert!(!same);
                    c.wrapping_sub(1)
                }
                (MulStep::Neg, Some(c)) => c.wrapping_neg(),
                other => panic!("ill-formed chain step {:?}", other),
            });
        }
        d.expect("empty chain only legal for same && imm == 1")
    }

    #[test]
    fn every_admitted_chain_is_correct_and_within_budget() {
        let mut consts: Vec<i64> = (-300..=1100).collect();
        consts.extend([
            0x7FFF_FFFF,
            -0x8000_0000,
            0x1_0000,
            0x1_0001,
            0xFFFF,
            0x0101_0101,
            16777619,
        ]);
        for &c in &consts {
            let imm = c as u32;
            for same in [false, true] {
                for budget in 1..=3 {
                    for scale in [false, true] {
                        if let Some(chain) = synth_mul(imm, same, budget, scale) {
                            assert!(chain.len() <= budget, "{c}: {chain:?}");
                            if chain.len() == 3 {
                                assert_eq!(
                                    chain[0],
                                    MulStep::Mov,
                                    "{c}: 3-step chain must start with mov"
                                );
                            }
                            if !scale {
                                assert!(
                                    !chain.iter().any(|s| matches!(s, MulStep::LeaScaleSrc(_)))
                                );
                            }
                            assert_eq!(eval(&chain, same), imm, "{c} same={same} chain={chain:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn matches_gcc_and_llvm_canonical_forms() {
        // Speed, src != dest, budget 3 (direct-to-dest path).
        let f = |c: i64| synth_mul(c as u32, false, 3, true).unwrap();
        assert_eq!(f(3), vec![MulStep::LeaSrcSrc(2)]);
        assert_eq!(f(5), vec![MulStep::LeaSrcSrc(4)]);
        assert_eq!(f(9), vec![MulStep::LeaSrcSrc(8)]);
        assert_eq!(f(4), vec![MulStep::LeaScaleSrc(4)]);
        // 7 = x + 2*(3x): two fast LEAs (6 bytes) — GCC's `leal (,x,8); subl` is 9 bytes.
        assert_eq!(f(7), vec![MulStep::LeaSrcSrc(2), MulStep::LeaSrcPlus(2)]);
        assert_eq!(f(11), vec![MulStep::LeaSrcSrc(4), MulStep::LeaSrcPlus(2)]);
        assert_eq!(f(13), vec![MulStep::LeaSrcSrc(2), MulStep::LeaSrcPlus(4)]);
        assert_eq!(f(15), vec![MulStep::LeaSrcSrc(2), MulStep::LeaSelf(4)]);
        // 17 = x + 8*(2x): two LEAs beat GCC's mov/sal/add.
        assert_eq!(f(17), vec![MulStep::LeaSrcSrc(1), MulStep::LeaSrcPlus(8)]);
        // 33 = x + 8*(4x): two fast LEAs (2 µops, 2c dependent latency) beat
        // GCC's mov/shl/add (3 µops, 2c) under the speed policy; the scaled
        // LEA `leal (,%src,4)` is a two-component (index*scale + disp) form,
        // 1c on every Intel/AMD core since Sandy Bridge. Without the scale
        // LEA (size policy) the canonical GCC form is the only 2c chain.
        assert_eq!(f(33), vec![MulStep::LeaScaleSrc(4), MulStep::LeaSrcPlus(8)]);
        assert_eq!(
            synth_mul(33, false, 3, false).unwrap(),
            vec![MulStep::Mov, MulStep::Shl(5), MulStep::AddSrc]
        );
        assert_eq!(f(31), vec![MulStep::Mov, MulStep::Shl(5), MulStep::SubSrc]);
        assert_eq!(f(24), vec![MulStep::LeaSrcSrc(2), MulStep::Shl(3)]);
        assert_eq!(f(-3), vec![MulStep::LeaSrcSrc(2), MulStep::Neg]);
        assert_eq!(f(45), vec![MulStep::LeaSrcSrc(4), MulStep::LeaSelf(8)]);
        assert_eq!(f(73), vec![MulStep::LeaSrcSrc(8), MulStep::LeaSrcPlus(8)]);
        assert_eq!(f(-1), vec![MulStep::Mov, MulStep::Neg]);
        // No cheap chain: imull stays (23 = 24x - x would be three dependent
        // non-mov steps = imull latency with 3x the µops).
        assert!(synth_mul(23, false, 3, true).is_none());
        assert!(synth_mul(0x9E37_79B9, false, 3, true).is_none());
        assert!(synth_mul(1000, false, 3, true).is_none());
    }

    #[test]
    fn in_place_and_size_policies() {
        // In place (same register): no src reads, budget 2.
        let g = |c: i64| synth_mul(c as u32, true, 2, true);
        assert_eq!(g(1), Some(vec![]));
        assert_eq!(g(2), Some(vec![MulStep::AddSelf]));
        assert_eq!(g(4), Some(vec![MulStep::Shl(2)]));
        assert_eq!(g(16), Some(vec![MulStep::Shl(4)]));
        assert_eq!(g(6), Some(vec![MulStep::LeaSelf(2), MulStep::AddSelf]));
        assert_eq!(g(10), Some(vec![MulStep::LeaSelf(4), MulStep::AddSelf]));
        assert_eq!(g(12), Some(vec![MulStep::LeaSelf(2), MulStep::Shl(2)]));
        assert_eq!(g(25), Some(vec![MulStep::LeaSelf(4), MulStep::LeaSelf(4)]));
        assert_eq!(g(-1), Some(vec![MulStep::Neg]));
        assert_eq!(g(7), None);
        assert_eq!(g(11), None);
        // -Os: single instruction, no 7-byte LEA.
        assert_eq!(synth_mul(4, false, 1, false), None);
        assert_eq!(synth_mul(4, true, 1, false), Some(vec![MulStep::Shl(2)]));
        assert_eq!(
            synth_mul(3, false, 1, false),
            Some(vec![MulStep::LeaSrcSrc(2)])
        );
        assert_eq!(synth_mul(6, true, 1, false), None);
    }
}

#[cfg(test)]
mod bit_test_width_tests {
    use super::*;
    use crate::ir::reexports::IrConst;

    fn emit_var(ty: IrType) -> String {
        let mut cg = I686Codegen::new();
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
        let mut cg = I686Codegen::new();
        cg.emit_int_binop_impl(
            &Value(3),
            IrBinOp::BitTest,
            &Operand::Value(Value(1)),
            &Operand::Const(IrConst::I32(17)),
            IrType::U16,
        );
        let asm = cg.state.out.buf;
        assert!(asm.contains("btl $1, %eax"), "17 mod 16 is 1:\n{asm}");
    }
}

#[cfg(test)]
mod direct_home_cache_tests {
    use super::*;
    use crate::ir::reexports::IrConst;

    fn lines(cg: &I686Codegen) -> Vec<String> {
        cg.state
            .out
            .buf
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// v10 in %ebp, v30 in %edx and still named by the accumulator cache
    /// (as after `store_eax_to(v30)`), v20 homed in `home`.
    fn codegen(home: u8) -> I686Codegen {
        let mut cg = I686Codegen::new();
        cg.apply_options(&crate::backend::CodegenOptions::default());
        cg.reg_assignments.insert(10, PhysReg(3));
        cg.reg_assignments.insert(20, PhysReg(home));
        cg.reg_assignments.insert(30, PhysReg(5));
        cg.state.park_acc(30, false);
        cg
    }

    fn add_constant(cg: &mut I686Codegen) {
        cg.emit_int_binop_impl(
            &Value(20),
            IrBinOp::Add,
            &Operand::Value(Value(10)),
            &Operand::Const(IrConst::I64(42007)),
            IrType::U32,
        );
    }

    /// `acc = acc * K + (v[3] + v[1])`: the product (v30) is parked in %eax,
    /// then half of the sum (v20) is computed straight into its %eax home.
    /// From there on %eax is v20, and the add that consumes the product has
    /// to fetch it from the product's own home. With the entry left on v30
    /// that add read v20 for both terms.
    #[test]
    fn a_binop_computed_into_an_eax_home_replaces_the_accumulator_entry() {
        let mut cg = codegen(6);
        add_constant(&mut cg);
        assert_eq!(lines(&cg), ["movl %ebp, %eax", "addl $42007, %eax"]);
        assert!(!cg.state.reg_cache.acc_has(30, false));
        assert!(cg.state.reg_cache.acc_has(20, false));
        cg.operand_to_eax(&Operand::Value(Value(30)));
        assert_eq!(
            lines(&cg).last().map(String::as_str),
            Some("movl %edx, %eax")
        );
    }

    /// Any other home leaves %eax alone, so what the cache says about it is
    /// still true and the next read of v30 costs nothing.
    #[test]
    fn a_binop_computed_into_another_home_keeps_the_accumulator_entry() {
        for home in [0u8, 1, 2, 4] {
            let mut cg = codegen(home);
            add_constant(&mut cg);
            let before = lines(&cg);
            assert_eq!(before.len(), 2, "{before:?}");
            assert!(cg.state.reg_cache.acc_has(30, false), "home {home}");
            cg.operand_to_eax(&Operand::Value(Value(30)));
            assert_eq!(lines(&cg), before, "home {home}: no reload");
        }
    }

    /// A variable shift count is staged through %ecx, the secondary staging
    /// register: its cache entry ends there. An %ecx home ends it as well.
    #[test]
    fn direct_binops_that_write_ecx_drop_the_secondary_entry() {
        let mut cg = codegen(0);
        cg.reg_assignments.insert(11, PhysReg(1));
        cg.state.park_sec(40, false);
        cg.emit_int_binop_impl(
            &Value(20),
            IrBinOp::Shl,
            &Operand::Value(Value(10)),
            &Operand::Value(Value(11)),
            IrType::U32,
        );
        assert_eq!(
            lines(&cg),
            ["movl %ebp, %ebx", "movl %esi, %ecx", "shll %cl, %ebx"]
        );
        assert!(!cg.state.reg_cache.sec_has(40, false));
        assert!(cg.state.reg_cache.acc_has(30, false));

        let mut cg = codegen(4);
        cg.state.park_sec(40, false);
        add_constant(&mut cg);
        assert_eq!(lines(&cg), ["movl %ebp, %ecx", "addl $42007, %ecx"]);
        assert!(!cg.state.reg_cache.sec_has(40, false));
    }
}
