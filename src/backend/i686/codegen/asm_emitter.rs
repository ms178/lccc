//! i686 InlineAsmEmitter implementation: constraint classification, register
//! allocation, operand loading/storing, and template substitution for inline asm.
//!
//! Handles 32-bit x86 registers (eax, ebx, ecx, edx, esi, edi) and i686
//! calling conventions (cdecl, ILP32).

use super::emit::I686Codegen;
use crate::backend::inline_asm::{AsmOperand, AsmOperandKind, InlineAsmEmitter, RegView};
use crate::backend::state::CodegenState;
use crate::common::types::IrType;
use crate::emit;
use crate::ir::reexports::{BlockId, IrConst, Operand, Value};
use std::borrow::Cow;

/// i686 scratch XMM registers (SSE available on most i686 targets).
const I686_XMM_SCRATCH: &[&str] = &[
    "xmm0", "xmm1", "xmm2", "xmm3", "xmm4", "xmm5", "xmm6", "xmm7",
];

/// The AVX-512 opmask file a `"k"`/`"Yk"` operand is allocated from:
/// `k1`-`k7`, in the order the allocator hands them out. `k0` is excluded
/// because it is the "no mask" encoding -- using it as a data operand is
/// legal but wastes the only register an instruction cannot mask with, and
/// GCC's own allocator avoids it for exactly that reason.
const I686_MASK_SCRATCH: &[&str] = &["k1", "k2", "k3", "k4", "k5", "k6", "k7"];

/// The general register a mask operand's bits are carried through when the
/// value has to cross between the mask file and memory or an integer home.
/// `eax` is the accumulator and several emitters treat it as an implicit
/// operand, so it goes last; `ebx` is reserved under `-fPIC`.
const I686_MASK_BRIDGE_GP: &[&str] = &["ecx", "edx", "esi", "edi", "eax", "ebx"];

impl InlineAsmEmitter for I686Codegen {
    /// The register that currently HOLDS `value`.
    ///
    /// i686 allocates the same way x86-64 does — ebx/esi/edi/ebp plus the
    /// caller-saved ecx/edx/eax (see the pool in `prologue.rs`) — and inline
    /// asm reaches phase 1f/phase 2 through the same `emit_inline_asm_common`,
    /// so an address staged into a homed input's register destroys that input
    /// before the body runs. Unlike x86-64 this backend tracks no per-value
    /// home FRESHNESS, so it reports every assigned home: the over-approximation
    /// is fail-closed, since the only consequence is that the staging picks a
    /// different scratch register.
    fn home_reg_name(&self, value: u32) -> Option<String> {
        self.reg_assignments
            .get(&value)
            .map(|&reg| super::emit::phys_reg_name(reg).to_string())
    }

    fn asm_state(&mut self) -> &mut CodegenState {
        &mut self.state
    }

    fn classify_constraint(&self, constraint: &str) -> AsmOperandKind {
        let c = constraint.trim_start_matches(['=', '+', '&', '%']);
        // A `#` starts a GCC constraint comment: its letters are ignored when
        // choosing an alternative, so they must not leak a register/memory
        // class into this classification (`"i#*X"` is an immediate operand,
        // not a general-register operand).
        let c = c.split('#').next().unwrap_or(c);
        // Explicit register constraint: {regname}
        if c.starts_with('{') && c.ends_with('}') {
            let reg_name = &c[1..c.len() - 1];
            return AsmOperandKind::Specific(reg_name.to_string());
        }
        // GCC condition code output: =@cc<cond>
        if let Some(cond) = c.strip_prefix("@cc") {
            return AsmOperandKind::ConditionCode(cond.to_string());
        }
        // Tied operand (all digits)
        if !c.is_empty() && c.chars().all(|ch| ch.is_ascii_digit()) {
            if let Ok(n) = c.parse::<usize>() {
                return AsmOperandKind::Tied(n);
            }
        }
        // x87 FPU register class: "f" is GCC's "any 387 register"; the
        // allocator picks st(0) for the first free slot, which is what the
        // x87 stack machinery in `inline_asm.rs` preloads and stores from.
        // Without this arm `"f"` fell through the catch-all below and was
        // classified as a general-purpose register, so an x87 statement got a
        // GPR substituted for an `st(...)` operand: silent wrong code.
        if c == "f" {
            return AsmOperandKind::X87St0;
        }
        // x87 FPU stack constraints: "t" = st(0), "u" = st(1)
        if c == "t" {
            return AsmOperandKind::X87St0;
        }
        if c == "u" {
            return AsmOperandKind::X87St1;
        }

        // AVX-512 opmask register class: `"k"` (and its `"Yk"` spelling) is
        // GCC's mask file, not a general register. Without this arm the
        // letters fell through the multi-alternative loop below and the
        // operand became an ordinary `GpReg`: the six-register i386 general
        // pool then collided once a statement asked for more mask operands
        // than it has registers (see `AsmOperandKind::MaskReg`).
        if c == "k" || c == "Yk" {
            return AsmOperandKind::MaskReg;
        }

        // Multi-alternative constraint parsing (same logic as x86-64 but with 32-bit registers)
        let mut has_gp = false;
        let mut has_qreg = false;
        let mut has_fp = false;
        let mut has_mem = false;
        let mut has_imm = false;
        let mut specific: Option<String> = None;

        for ch in c.chars() {
            match ch {
                'r' | 'q' | 'R' | 'l' => has_gp = true,
                // `"Q"` is NOT an ordinary general register: only `eax`,
                // `ebx`, `ecx` and `edx` have a high-byte form, and `esi`
                // and `edi` must never be chosen for one. Classifying it as
                // `GpReg` used to hand a `"Q"` operand `%esi`, whose `%h`
                // spelling does not exist -- the template printed `%esi`
                // where the two-byte form was meant. Same rule as x86-64.
                'Q' => has_qreg = true,
                'g' => {
                    has_gp = true;
                    has_mem = true;
                    has_imm = true;
                }
                'x' | 'v' | 'Y' => has_fp = true,
                'm' | 'o' | 'V' | 'p' => has_mem = true,
                'i' | 'I' | 'n' | 'N' | 'e' | 'E' | 'K' | 'M' | 'G' | 'H' | 'J' | 'L' | 'O'
                | 's' => has_imm = true,
                // A `k` inside a set (`"Yk"` already matched above) still
                // means the mask file, never the general one.
                'k' => return AsmOperandKind::MaskReg,
                'a' if specific.is_none() => specific = Some("eax".to_string()),
                'b' if specific.is_none() => specific = Some("ebx".to_string()),
                'c' if specific.is_none() => specific = Some("ecx".to_string()),
                'd' if specific.is_none() => specific = Some("edx".to_string()),
                'S' if specific.is_none() => specific = Some("esi".to_string()),
                'D' if specific.is_none() => specific = Some("edi".to_string()),
                // GCC "A" constraint on x86-32: edx:eax register pair (`reg` = eax, `reg_hi` = edx).
                'A' if specific.is_none() => specific = Some("eax".to_string()),
                _ => {}
            }
        }

        if let Some(reg) = specific {
            AsmOperandKind::Specific(reg)
        } else if has_gp {
            AsmOperandKind::GpReg
        } else if has_qreg {
            AsmOperandKind::QReg
        } else if has_fp {
            AsmOperandKind::FpReg
        } else if has_mem {
            AsmOperandKind::Memory
        } else if has_imm {
            AsmOperandKind::Immediate
        } else {
            AsmOperandKind::GpReg
        }
    }

    fn can_store_condition_code_output_direct(&self, ptr: &Value, ty: IrType) -> bool {
        matches!(ty, IrType::I8 | IrType::U8)
            && self.state.is_alloca(ptr.0)
            && self.state.get_slot(ptr.0).is_some()
    }

    /// A statement that takes `%ebx` in a function that keeps the GOT
    /// pointer there: the pointer is reloaded from its frame home behind
    /// the statement (`allocate_got_home`).
    fn begin_inline_asm(
        &mut self,
        outputs: &[(String, Value, Option<String>)],
        inputs: &[(String, Operand, Option<String>)],
        clobbers: &[String],
    ) -> Option<String> {
        self.asm_takes_ebx = self.asm_statement_takes_ebx(outputs, inputs, clobbers);
        let home = self.got_home_slot.filter(|_| self.asm_takes_ebx)?;
        Some(format!("movl {}, %ebx", self.slot_ref(home)))
    }

    fn setup_operand_metadata(&self, op: &mut AsmOperand, val: &Operand, _is_output: bool) {
        if op
            .constraint
            .trim_start_matches(['=', '+', '&', '%'])
            .contains('A')
        {
            op.reg_hi = "edx".to_string();
        }
        if matches!(op.kind, AsmOperandKind::Memory) {
            if let Operand::Value(v) = val {
                if let Some(slot) = self.state.get_slot(v.0) {
                    if self.state.is_alloca(v.0) {
                        if self.state.alloca_over_align(v.0).is_some() {
                            op.mem_addr = String::new();
                        } else {
                            op.mem_addr = self.slot_ref(slot);
                        }
                    } else {
                        op.mem_addr = String::new();
                    }
                }
            }
        }
        if matches!(op.kind, AsmOperandKind::Immediate) {
            if let Operand::Const(c) = val {
                op.imm_value = c.to_i64();
            }
        }
    }

    fn fallback_scratch_reg(&mut self, kind: &AsmOperandKind) -> String {
        match kind {
            AsmOperandKind::FpReg => "xmm0".to_string(),
            _ => "ecx".to_string(),
        }
    }

    fn resolve_memory_operand(
        &mut self,
        op: &mut AsmOperand,
        val: &Operand,
        excluded: &[String],
    ) -> Option<String> {
        if !op.mem_addr.is_empty() {
            return None;
        }
        let alloc_gp_tmp = |this: &mut Self| -> String {
            let mut r = this.assign_scratch_reg(&AsmOperandKind::GpReg, excluded);
            if r.is_empty() {
                r = this.fallback_scratch_reg(&AsmOperandKind::GpReg);
            }
            if r == "eax" {
                this.state.reg_cache.invalidate_acc();
            }
            r
        };
        let symbol = op.imm_symbol.clone().filter(|sym| {
            // A thread-local object is no address the linker knows: `incl
            // tls_var` incremented the initialisation image every later
            // thread is copied from. The operand is the object itself where
            // the offset is known when the program starts, as GCC writes
            // it; the dynamic models call for the address, and the pointer
            // the operand carries is that address (the path below).
            use crate::common::tls::TlsModel;
            let (name, _) = crate::backend::inline_asm::split_symbol_addend(sym);
            !(self.state.tls_symbols.contains(name)
                && matches!(
                    self.state.tls_model(name),
                    TlsModel::GlobalDynamic | TlsModel::LocalDynamic
                ))
        });
        if let Some(sym) = symbol {
            let (name, addend) = crate::backend::inline_asm::split_symbol_addend(&sym);
            if self.state.tls_symbols.contains(name) {
                if self.state.tls_model(name) == crate::common::tls::TlsModel::LocalExec {
                    op.mem_addr = format!("%gs:{}@NTPOFF{}", name, addend);
                    return None;
                }
                // Initial-exec: the offset is read from the GOT.
                let tmp = alloc_gp_tmp(self);
                if self.state.pic_mode {
                    emit!(self.state, "    movl {}@GOTNTPOFF(%ebx), %{}", name, tmp);
                } else {
                    emit!(self.state, "    movl {}@INDNTPOFF, %{}", name, tmp);
                }
                op.mem_addr = format!("%gs:{}(%{})", addend.trim_start_matches('+'), tmp);
                return Some(tmp);
            }
            if !self.state.pic_mode {
                // The address is a link-time constant.
                op.mem_addr = sym;
                return None;
            }
            debug_assert!(
                self.pic_got_live,
                "a PIC function with an assembler statement keeps the GOT pointer"
            );
            // Position-independent code has no absolute address to print.
            // `movl counter, %eax` put an `R_386_32` into the text of a
            // shared object (a text relocation: "creating DT_TEXTREL"), where
            // GCC addresses the symbol through the GOT pointer.
            if self.state.needs_got(name) {
                // Preemptible: the address is in the GOT, and the operand is
                // what it points at.
                let tmp = alloc_gp_tmp(self);
                emit!(self.state, "    movl {}@GOT(%ebx), %{}", name, tmp);
                op.mem_addr = format!("{}(%{})", addend.trim_start_matches('+'), tmp);
                return Some(tmp);
            }
            if self.asm_takes_ebx {
                // Local, but the statement takes the GOT pointer's register
                // before the template runs: the address goes to a register
                // of its own while the pointer is still there.
                let tmp = alloc_gp_tmp(self);
                emit!(
                    self.state,
                    "    leal {}@GOTOFF{}(%ebx), %{}",
                    name,
                    addend,
                    tmp
                );
                op.mem_addr = format!("(%{})", tmp);
                return Some(tmp);
            }
            op.mem_addr = format!("{}@GOTOFF{}(%ebx)", name, addend);
            return None;
        }
        match val {
            Operand::Value(v) => {
                if let Some(slot) = self.state.get_slot(v.0) {
                    let tmp_reg = alloc_gp_tmp(self);
                    if self.state.is_alloca(v.0) {
                        let sr = self.slot_ref(slot);
                        if let Some(align) = self.state.alloca_over_align(v.0) {
                            emit!(self.state, "    leal {}, %{}", sr, tmp_reg);
                            emit!(self.state, "    addl ${}, %{}", align - 1, tmp_reg);
                            emit!(self.state, "    andl ${}, %{}", -(align as i32), tmp_reg);
                        } else {
                            emit!(self.state, "    leal {}, %{}", sr, tmp_reg);
                        }
                    } else if let Some(&phys) = self.reg_assignments.get(&v.0) {
                        let src = super::emit::phys_reg_name(phys);
                        if src != tmp_reg {
                            emit!(self.state, "    movl %{}, %{}", src, tmp_reg);
                        }
                    } else {
                        let sr = self.slot_ref(slot);
                        emit!(self.state, "    movl {}, %{}", sr, tmp_reg);
                    }
                    op.mem_addr = format!("(%{})", tmp_reg);
                    return Some(tmp_reg);
                } else if let Some(&phys) = self.reg_assignments.get(&v.0) {
                    let tmp_reg = alloc_gp_tmp(self);
                    let src = super::emit::phys_reg_name(phys);
                    if src != tmp_reg {
                        emit!(self.state, "    movl %{}, %{}", src, tmp_reg);
                    }
                    op.mem_addr = format!("(%{})", tmp_reg);
                    return Some(tmp_reg);
                } else if self.state.reg_cache.acc_has(v.0, false) {
                    let tmp_reg = alloc_gp_tmp(self);
                    if tmp_reg != "eax" {
                        emit!(self.state, "    movl %eax, %{}", tmp_reg);
                    }
                    op.mem_addr = format!("(%{})", tmp_reg);
                    return Some(tmp_reg);
                } else {
                    assert!(
                        !op.mem_addr.is_empty(),
                        "i686 codegen: inline-asm memory operand value {} has neither \
                         stack slot nor register assignment",
                        v.0
                    );
                }
            }
            Operand::Const(c) => {
                if let Some(addr) = c.to_i64() {
                    let tmp_reg = alloc_gp_tmp(self);
                    emit!(self.state, "    movl ${}, %{}", addr as i32, tmp_reg);
                    op.mem_addr = format!("(%{})", tmp_reg);
                    return Some(tmp_reg);
                }
            }
        }
        None
    }

    fn assign_scratch_reg(&mut self, kind: &AsmOperandKind, excluded: &[String]) -> String {
        if matches!(kind, AsmOperandKind::MaskReg) {
            // The mask file is independent of the general pool: seven
            // registers, no RA home ever holds one, and the GOT reservation
            // is a GP question. Picking round-robin from where the previous
            // mask operand left off is what keeps two operands of one
            // statement apart -- returning a taken register is exactly the
            // collision this arm exists to remove.
            for step in 0..I686_MASK_SCRATCH.len() {
                let idx = (self.asm_mask_scratch_idx + step) % I686_MASK_SCRATCH.len();
                let reg = I686_MASK_SCRATCH[idx];
                if !excluded.iter().any(|e| e == reg) {
                    self.asm_mask_scratch_idx = idx + 1;
                    return reg.to_string();
                }
            }
            // All seven are excluded (or already handed out): the statement
            // asks for more mask operands than x86-64 has registers. An
            // empty answer makes the caller's memory fallback fire where the
            // constraint allows it; `"k"` does not, so the caller reports the
            // overflow at the constraint instead of emitting a wrong one.
            return String::new();
        }
        if matches!(kind, AsmOperandKind::FpReg) {
            // i686 only has xmm0-xmm7 (no xmm8-xmm15 without 64-bit mode).
            // Skip excluded registers but cap at 8.
            loop {
                let idx = self.asm_xmm_scratch_idx;
                self.asm_xmm_scratch_idx += 1;
                if idx >= I686_XMM_SCRATCH.len() {
                    for r in I686_XMM_SCRATCH {
                        if !excluded.iter().any(|e| e == *r) {
                            return r.to_string();
                        }
                    }
                    return String::new();
                }
                let reg = I686_XMM_SCRATCH[idx].to_string();
                if !excluded.iter().any(|e| e == &reg) {
                    return reg;
                }
            }
        } else if matches!(kind, AsmOperandKind::QReg) {
            // "Q" on IA-32: `eax`, `ebx`, `ecx`, `edx` and nothing else --
            // those are the four byte-addressable registers, and `%h` names
            // exist only for them. Walk the caller-saved members first so a
            // statement that needs one high-byte register does not pay for
            // `%ebx`, exactly as the x86-64 arm does.
            for &reg_name in &["ecx", "edx", "eax", "ebx"] {
                // `-fPIC` keeps the GOT pointer in `%ebx`; the same
                // reservation the general walk honours applies here.
                if reg_name == "ebx" && self.pic_got_live {
                    continue;
                }
                if excluded.iter().any(|e| e == reg_name) {
                    continue;
                }
                return reg_name.to_string();
            }
            String::new()
        } else {
            // The pool is caller-saved first (`ecx`, `edx`, `eax`) and then
            // callee-saved (`esi`, `edi`, `ebx`), so a statement that fits in
            // three registers obliges the prologue to save nothing.
            //
            // Within each half the walk prefers a register that is NOT a live
            // RA home, and only touches an RA-assigned callee-saved register
            // on a second pass if every unallocated candidate is excluded
            // (note that `collect_inline_asm_callee_saved_i686` already
            // withholds the callee-saved half from RA whenever the scratch
            // demand exceeds the caller-saved prefix).
            // The pool is shared with the two functions that predict this
            // walk for the prologue (`stack_layout::inline_asm`): which
            // callee-saved register has to be saved depends on its order.
            const ALL_GP: &[&str] = crate::backend::stack_layout::I686_ASM_SCRATCH_POOL;
            while self.asm_scratch_idx < ALL_GP.len() * 2 {
                let idx = self.asm_scratch_idx;
                self.asm_scratch_idx += 1;
                let allow_ra_home = idx >= ALL_GP.len();
                let reg_name = ALL_GP[idx % ALL_GP.len()];
                // The GOT is a backend-owned live value, not an SSA RA home.
                // Generic asm scratch must honor the same reservation as RA;
                // otherwise an input silently destroys later GOTOFF/PLT uses.
                if self.pic_got_live && reg_name == "ebx" {
                    continue;
                }
                if excluded.iter().any(|e| e == reg_name) {
                    continue;
                }
                let in_ra = self
                    .reg_assignments
                    .values()
                    .any(|&p| super::emit::phys_reg_name(p) == reg_name);
                if in_ra != allow_ra_home {
                    continue;
                }
                return reg_name.to_string();
            }
            // All registers excluded — return empty to signal spill-to-memory.
            String::new()
        }
    }

    /// Allocate for an operand the template prints through a byte view, or for
    /// a byte-typed operand (which i686 prints in its byte form by default), or
    /// for a `=@cc` output (which `setCC` must write through an 8-bit name).
    ///
    /// IA-32 has four byte-addressable registers and nothing else: `sil`,
    /// `dil`, `bpl` and `r8b`-`r15b` are REX encodings that exist only in
    /// 64-bit mode, so `esi`, `edi` and `ebp` have no 8-bit view under any
    /// name. The general pool is `["ecx", "edx", "esi", "edi", "eax", "ebx"]`,
    /// so the third byte-printed operand used to be handed `esi`: `reg_to_8l`
    /// has no 32-bit byte name for it and passes the name through unchanged,
    /// the template printed `%esi`, and the assembler rejected the line
    /// outright. GCC's i386 port never makes that choice -- it restricts a
    /// byte operand to `eax`/`ebx`/`ecx`/`edx` up front, which is what this
    /// does.
    ///
    /// The order inside the four mirrors the general pool's policy: `ecx`/`edx`
    /// are pure caller-saved scratch, `eax` is the accumulator that several
    /// emitters use as an implicit operand, and `ebx` is `-fPIC`-reserved.
    fn assign_scratch_reg_for_view(
        &mut self,
        kind: &AsmOperandKind,
        operand_type: IrType,
        view: RegView,
        excluded: &[String],
    ) -> String {
        const BYTE_GP: &[&str] = crate::backend::stack_layout::I686_ASM_BYTE_SCRATCH_POOL;
        // FP/SIMD, x87 and mask operands have their own register files: the
        // byte question does not apply to them. A mask register is named
        // `%k<n>` whatever the operand's C type, so a `k(int8_t)` operand is
        // not printed through a byte view and must not be routed to the
        // four-register byte pool (`kmovw %ecx, %ecx` was the result).
        let uniform_file = matches!(
            kind,
            AsmOperandKind::FpReg
                | AsmOperandKind::X87St0
                | AsmOperandKind::X87St1
                | AsmOperandKind::MaskReg
        );
        let needs_byte = view != RegView::Full
            || matches!(operand_type, IrType::I8 | IrType::U8)
            || matches!(kind, AsmOperandKind::ConditionCode(_));
        if uniform_file || !needs_byte {
            return self.assign_scratch_reg(kind, excluded);
        }
        // Two passes, like `assign_scratch_reg`: registers that are not RA homes
        // first, RA homes only when every candidate is taken -- taking a home
        // forces the value to be spilled around the asm.
        for allow_ra_home in [false, true] {
            for &reg_name in BYTE_GP {
                // The GOT is a backend-owned live value, not an SSA RA home;
                // generic asm scratch honours the same reservation as RA.
                if self.pic_got_live && reg_name == "ebx" {
                    continue;
                }
                if excluded.iter().any(|e| e == reg_name) {
                    continue;
                }
                let in_ra = self
                    .reg_assignments
                    .values()
                    .any(|&p| super::emit::phys_reg_name(p) == reg_name);
                if in_ra != allow_ra_home {
                    continue;
                }
                return reg_name.to_string();
            }
        }
        // More byte-printed operands than IA-32 has byte-addressable registers.
        // GCC rejects such a program with `impossible constraint in 'asm'`;
        // this layer has no diagnostic channel, so the general allocator is the
        // best remaining answer -- whatever it returns, the assembler rejects
        // the unaddressable name, so the outcome is a build error rather than
        // silently wrong code. IA-32 encodes at most four byte operands, so no
        // valid program reaches this.
        self.assign_scratch_reg(kind, excluded)
    }

    /// A register home is only reusable for an operand printed through a byte
    /// view -- explicitly, or by the type default -- when it has a byte view of
    /// its own.
    fn home_reg_usable_for_view(&self, home: &str, view: RegView, operand_type: IrType) -> bool {
        const BYTE_GP: &[&str] = &["ecx", "edx", "eax", "ebx"];
        let needs_byte = view != RegView::Full || matches!(operand_type, IrType::I8 | IrType::U8);
        !needs_byte || BYTE_GP.contains(&home)
    }

    fn load_input_to_reg(
        &mut self,
        op: &AsmOperand,
        val: &Operand,
        _constraint: &str,
        _operands: &[AsmOperand],
    ) {
        let reg = &op.reg;
        let ty = op.operand_type;

        // x87 FPU stack: load value from memory onto the x87 stack with fld
        if matches!(op.kind, AsmOperandKind::X87St0 | AsmOperandKind::X87St1) {
            match val {
                Operand::Value(v) => {
                    if let Some(slot) = self.state.get_slot(v.0) {
                        let fld_instr = match ty {
                            IrType::F32 => "flds",
                            IrType::F128 => "fldt",
                            _ => "fldl", // F64 and default
                        };
                        let sr = self.slot_ref(slot);
                        self.state
                            .emit_fmt(format_args!("    {} {}", fld_instr, sr));
                    }
                }
                Operand::Const(c) => {
                    // Materialize float constant via stack scratch space
                    let bits = match ty {
                        IrType::F32 => {
                            let f = c.to_f64().unwrap_or(0.0) as f32;
                            f.to_bits() as u64
                        }
                        _ => {
                            let f = c.to_f64().unwrap_or(0.0);
                            f.to_bits()
                        }
                    };
                    if ty == IrType::F32 {
                        self.state.emit("    subl $4, %esp");
                        self.state
                            .emit_fmt(format_args!("    movl ${}, (%esp)", bits as u32));
                        self.state.emit("    flds (%esp)");
                        self.state.emit("    addl $4, %esp");
                    } else {
                        let lo = bits as u32;
                        let hi = (bits >> 32) as u32;
                        self.state.emit("    subl $8, %esp");
                        self.state
                            .emit_fmt(format_args!("    movl ${}, (%esp)", lo));
                        self.state
                            .emit_fmt(format_args!("    movl ${}, 4(%esp)", hi));
                        self.state.emit("    fldl (%esp)");
                        self.state.emit("    addl $8, %esp");
                    }
                }
            }
            return;
        }

        if matches!(op.kind, AsmOperandKind::MaskReg) {
            self.load_mask_input(&op.reg, op.operand_type, val);
            return;
        }

        let is_xmm = reg.starts_with("xmm");

        if is_xmm {
            match val {
                Operand::Value(v) => {
                    if let Some(slot) = self.state.get_slot(v.0) {
                        let sr = self.slot_ref(slot);
                        // Scalars move their own width: a 16-byte `movdqu`
                        // read past a 1-, 2-, 4- or 8-byte home.
                        let load_instr = match Self::xmm_scalar_move(ty) {
                            Some(mv) => mv,
                            None if ty.size() <= 4 => "movd",
                            None => "movdqu",
                        };
                        self.state
                            .emit_fmt(format_args!("    {} {}, %{}", load_instr, sr, reg));
                    } else if let Some(&phys) = self.reg_assignments.get(&v.0) {
                        // A register home holds a 32-bit value (the i686
                        // allocator homes nothing wider): move its bits.
                        // Nothing was emitted here before, so the asm read
                        // whatever the XMM register held.
                        let home = super::emit::phys_reg_name(phys);
                        self.state.emit_fmt(format_args!(
                            "    movd %{}, %{}",
                            Self::reg_to_32(home),
                            reg
                        ));
                    }
                }
                Operand::Const(c) => {
                    // The constant's bits, not zero: `xorpd` here made every
                    // `"x"(2.5)` operand 0.0.
                    let bits = match (ty, c) {
                        (_, IrConst::D64(v)) => *v,
                        (_, IrConst::D32(v)) => *v as u64,
                        (IrType::F32, _) => (c.to_f64().unwrap_or(0.0) as f32).to_bits() as u64,
                        (IrType::F64, _) => c.to_f64().unwrap_or(0.0).to_bits(),
                        _ => c.to_i64().unwrap_or(0) as u64,
                    };
                    let wide = ty.size() > 4;
                    let bits = if wide { bits } else { bits & 0xffff_ffff };
                    if bits == 0 {
                        self.state
                            .emit_fmt(format_args!("    pxor %{}, %{}", reg, reg));
                    } else {
                        // Through scratch stack space: nothing inside the
                        // window addresses a frame slot.
                        self.state.emit("    subl $8, %esp");
                        self.state
                            .emit_fmt(format_args!("    movl ${}, (%esp)", bits as u32 as i32));
                        self.state.emit_fmt(format_args!(
                            "    movl ${}, 4(%esp)",
                            (bits >> 32) as u32 as i32
                        ));
                        self.state.emit_fmt(format_args!(
                            "    {} (%esp), %{}",
                            if wide { "movq" } else { "movd" },
                            reg
                        ));
                        self.state.emit("    addl $8, %esp");
                    }
                }
            }
            return;
        }

        // GP register - check for 64-bit register pair
        let reg_hi = &op.reg_hi;
        let is_pair = !reg_hi.is_empty() && Self::is_gp_pair_type(ty);

        match val {
            Operand::Const(c) => {
                let imm = match c {
                    IrConst::F32(v) => v.to_bits() as i64,
                    IrConst::F64(v) => v.to_bits() as i64,
                    _ => c.to_i64().unwrap_or(0),
                };
                if is_pair {
                    let lo = imm as u32;
                    let hi = (imm as u64 >> 32) as u32;
                    if lo == 0 {
                        self.state
                            .emit_fmt(format_args!("    xorl %{}, %{}", reg, reg));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    movl ${}, %{}", lo as i32, reg));
                    }
                    if hi == 0 {
                        self.state
                            .emit_fmt(format_args!("    xorl %{}, %{}", reg_hi, reg_hi));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    movl ${}, %{}", hi as i32, reg_hi));
                    }
                } else {
                    let imm32 = imm as i32;
                    if imm32 == 0 {
                        self.state.emit_fmt(format_args!(
                            "    xorl %{}, %{}",
                            Self::reg_to_32(reg),
                            Self::reg_to_32(reg)
                        ));
                    } else {
                        self.state.emit_fmt(format_args!(
                            "    movl ${}, %{}",
                            imm32,
                            Self::reg_to_32(reg)
                        ));
                    }
                }
            }
            Operand::Value(v) => {
                if let Some(slot) = self.state.get_slot(v.0) {
                    let sr = self.slot_ref(slot);
                    if self.state.is_alloca(v.0) {
                        if let Some(align) = self.state.alloca_over_align(v.0) {
                            self.state
                                .emit_fmt(format_args!("    leal {}, %{}", sr, reg));
                            self.state
                                .emit_fmt(format_args!("    addl ${}, %{}", align - 1, reg));
                            self.state.emit_fmt(format_args!(
                                "    andl ${}, %{}",
                                -(align as i32),
                                reg
                            ));
                        } else {
                            self.state
                                .emit_fmt(format_args!("    leal {}, %{}", sr, reg));
                        }
                    } else if is_pair {
                        let sr4 = self.slot_ref_offset(slot, 4);
                        self.state
                            .emit_fmt(format_args!("    movl {}, %{}", sr, reg));
                        self.state
                            .emit_fmt(format_args!("    movl {}, %{}", sr4, reg_hi));
                    } else {
                        let load_instr = Self::i686_mov_load_for_type(ty);
                        let dest = if Self::is_extending_load(load_instr) {
                            Self::reg_to_32(reg)
                        } else {
                            Self::dest_reg_for_type(reg, ty)
                        };
                        self.state
                            .emit_fmt(format_args!("    {} {}, %{}", load_instr, sr, dest));
                    }
                } else if let Some(&phys) = self.reg_assignments.get(&v.0) {
                    // No stack slot, but register-allocated: the i686 linear
                    // scan is authoritative (the register holds the value
                    // throughout its range — see direct_reg_src_ref), so a
                    // direct mov materialises the asm input. Register pairs
                    // have no single home; refuse loudly rather than load
                    // half the value.
                    if is_pair {
                        panic!(
                            "i686 codegen: inline-asm input value {} (64-bit pair) has \
                             no stack slot — cannot materialise from a single home",
                            v.0
                        );
                    }
                    let src = super::emit::phys_reg_name(phys);
                    self.state
                        .emit_fmt(format_args!("    movl %{}, %{}", src, reg));
                } else {
                    // Neither slot nor register: silently skipping the load
                    // feeds the asm whatever the scratch register held (the
                    // x86-64 OPTIMIZER_HIDE_VAR bug class). Fail loudly.
                    panic!(
                        "i686 codegen: inline-asm input value {} has no stack slot or \
                         register assignment",
                        v.0
                    );
                }
            }
        }
    }

    fn preload_readwrite_output(&mut self, op: &AsmOperand, ptr: &Value) {
        // x87 FPU stack
        if matches!(op.kind, AsmOperandKind::X87St0 | AsmOperandKind::X87St1) {
            let ty = op.operand_type;
            if let Some(slot) = self.state.get_slot(ptr.0) {
                let fld_instr = match ty {
                    IrType::F32 => "flds",
                    IrType::F128 => "fldt",
                    _ => "fldl",
                };
                if self.state.is_direct_slot(ptr.0) {
                    let sr = self.slot_ref(slot);
                    self.state
                        .emit_fmt(format_args!("    {} {}", fld_instr, sr));
                } else {
                    self.state.emit("    pushl %ecx");
                    self.esp_adjust += 4;
                    let sr = self.slot_ref(slot);
                    self.state.emit_fmt(format_args!("    movl {}, %ecx", sr));
                    self.state
                        .emit_fmt(format_args!("    {} (%ecx)", fld_instr));
                    self.state.emit("    popl %ecx");
                    self.esp_adjust -= 4;
                }
            }
            return;
        }
        let reg = &op.reg;
        let ty = op.operand_type;
        let reg_hi = &op.reg_hi;
        let is_pair = !reg_hi.is_empty() && Self::is_gp_pair_type(ty);
        let is_xmm = reg.starts_with("xmm");
        if matches!(op.kind, AsmOperandKind::MaskReg) {
            // `"+k"`: the body reads the old value, so it has to be in the
            // mask register before the template runs -- by the same single
            // `kmov` every other mask input uses.
            self.load_mask_input(reg, ty, &Operand::Value(*ptr));
            return;
        }
        if let Some(slot) = self.state.get_slot(ptr.0) {
            let sr = self.slot_ref(slot);
            if self.state.is_direct_slot(ptr.0) {
                if is_xmm {
                    let load_instr = match ty {
                        IrType::F32 => "movss",
                        IrType::F64 => "movsd",
                        _ => "movdqu",
                    };
                    self.state
                        .emit_fmt(format_args!("    {} {}, %{}", load_instr, sr, reg));
                } else if is_pair {
                    let sr4 = self.slot_ref_offset(slot, 4);
                    self.state
                        .emit_fmt(format_args!("    movl {}, %{}", sr, reg));
                    self.state
                        .emit_fmt(format_args!("    movl {}, %{}", sr4, reg_hi));
                } else {
                    let load_instr = Self::i686_mov_load_for_type(ty);
                    let dest = if Self::is_extending_load(load_instr) {
                        Self::reg_to_32(reg)
                    } else {
                        Self::dest_reg_for_type(reg, ty)
                    };
                    self.state
                        .emit_fmt(format_args!("    {} {}, %{}", load_instr, sr, dest));
                }
            } else {
                // Indirect slot: the slot contains a pointer to the live storage.
                if is_pair {
                    self.state
                        .emit_fmt(format_args!("    movl {}, %{}", sr, reg));
                    self.state
                        .emit_fmt(format_args!("    movl 4(%{}), %{}", reg, reg_hi));
                    self.state
                        .emit_fmt(format_args!("    movl (%{}), %{}", reg, reg));
                } else if is_xmm {
                    let load_instr = match ty {
                        IrType::F32 => "movss",
                        IrType::F64 => "movsd",
                        _ => "movdqu",
                    };
                    self.state.emit("    pushl %ecx");
                    self.esp_adjust += 4;
                    self.state.emit_fmt(format_args!("    movl {}, %ecx", sr));
                    self.state
                        .emit_fmt(format_args!("    {} (%ecx), %{}", load_instr, reg));
                    self.state.emit("    popl %ecx");
                    self.esp_adjust -= 4;
                } else {
                    self.state
                        .emit_fmt(format_args!("    movl {}, %{}", sr, reg));
                    let load_instr = Self::i686_mov_load_for_type(ty);
                    let dest = if Self::is_extending_load(load_instr) {
                        Self::reg_to_32(reg)
                    } else {
                        Self::dest_reg_for_type(reg, ty)
                    };
                    self.state
                        .emit_fmt(format_args!("    {} (%{}), %{}", load_instr, reg, dest));
                }
            }
        }
    }

    fn substitute_template_line(
        &self,
        line: &str,
        operands: &[AsmOperand],
        gcc_to_internal: &[usize],
        operand_types: &[IrType],
        goto_labels: &[(String, BlockId)],
    ) -> String {
        crate::backend::x86_common::assert_memory_operands_resolved(operands, "i686");
        let op_regs: Vec<String> = operands.iter().map(|o| o.reg.clone()).collect();
        let op_names: Vec<Option<String>> = operands.iter().map(|o| o.name.clone()).collect();
        let op_is_memory: Vec<bool> = operands
            .iter()
            .map(|o| matches!(o.kind, AsmOperandKind::Memory))
            .collect();
        let op_mem_addrs: Vec<String> = operands
            .iter()
            .map(|o| {
                if o.seg_prefix.is_empty() {
                    o.mem_addr.clone()
                } else {
                    format!("{}{}", o.seg_prefix, o.mem_addr)
                }
            })
            .collect();
        let op_imm_values: Vec<Option<i64>> = operands.iter().map(|o| o.imm_value).collect();
        let op_imm_symbols: Vec<Option<String>> =
            operands.iter().map(|o| o.imm_symbol.clone()).collect();

        let total = operands.len();
        let mut op_types: Vec<IrType> = vec![IrType::I32; total];
        for (i, ty) in operand_types.iter().enumerate() {
            if i < total {
                op_types[i] = *ty;
            }
        }
        for (i, op) in operands.iter().enumerate() {
            if let AsmOperandKind::Tied(tied_to) = &op.kind {
                if *tied_to < op_types.len() && i < op_types.len() {
                    op_types[i] = op_types[*tied_to];
                }
            }
        }

        // i686 code is never compiled with AVX in lccc: GCC's `%dN`
        // duplicate modifier is the plain operand here. `contains` is a
        // superset of the rewrite condition, so the guard can only skip work
        // that would have been a no-op -- and it removes one allocation per
        // template line, which is every asm line in a kernel TU.
        let line_owned;
        let line = if line.contains("%d") {
            line_owned = crate::backend::x86::codegen::strip_duplicate_modifier(line);
            line_owned.as_str()
        } else {
            line
        };
        Self::substitute_i686_asm_operands(
            line,
            &op_regs,
            &op_names,
            &op_is_memory,
            &op_mem_addrs,
            &op_types,
            gcc_to_internal,
            goto_labels,
            &op_imm_values,
            &op_imm_symbols,
        )
    }

    fn store_output_from_reg(
        &mut self,
        op: &AsmOperand,
        ptr: &Value,
        _constraint: &str,
        all_output_regs: &[&str],
    ) {
        if matches!(op.kind, AsmOperandKind::Memory) {
            return;
        }
        // x87 FPU stack outputs
        if matches!(op.kind, AsmOperandKind::X87St0 | AsmOperandKind::X87St1) {
            if let Some(slot) = self.state.get_slot(ptr.0) {
                let ty = op.operand_type;
                let fstp_instr = match ty {
                    IrType::F32 => "fstps",
                    IrType::F128 => "fstpt",
                    _ => "fstpl",
                };
                if self.state.is_direct_slot(ptr.0) {
                    let sr = self.slot_ref(slot);
                    self.state
                        .emit_fmt(format_args!("    {} {}", fstp_instr, sr));
                } else {
                    self.state.emit("    pushl %ecx");
                    self.esp_adjust += 4;
                    let sr = self.slot_ref(slot);
                    self.state.emit_fmt(format_args!("    movl {}, %ecx", sr));
                    self.state
                        .emit_fmt(format_args!("    {} (%ecx)", fstp_instr));
                    self.state.emit("    popl %ecx");
                    self.esp_adjust -= 4;
                }
            }
            return;
        }
        // AVX-512 opmask output.
        //
        // The mask file has a memory form at every width, so the destination
        // is written by ONE `kmov` straight from the mask register --
        // `kmovw %k1, -24(%ebp)`, `kmovq %k1, (%eax)` -- with no general
        // register carrying the value and no staging of its own. A slot is
        // addressed directly; a promoted value whose storage the allocator
        // parked behind a pointer slot loads that pointer FIRST (a store can
        // move the frame; a load cannot), then stores through it. Only a
        // register home, which has no address, uses the transfer buffer.
        if matches!(op.kind, AsmOperandKind::MaskReg) {
            self.store_mask_output(op, ptr);
            return;
        }
        // =@cc<cond> condition code outputs
        if let AsmOperandKind::ConditionCode(ref cond) = op.kind {
            let ty = op.operand_type;
            if matches!(ty, IrType::I8 | IrType::U8)
                && self.state.is_alloca(ptr.0)
                && let Some(slot) = self.state.get_slot(ptr.0)
            {
                let sr = self.slot_ref(slot);
                let x86_cond = Self::gcc_cc_to_x86(cond);
                self.state
                    .emit_fmt(format_args!("    set{} {}", x86_cond, sr));
                return;
            }
            let reg = &op.reg;
            let reg8 = Self::reg_to_8l(reg);
            let x86_cond = Self::gcc_cc_to_x86(cond);
            self.state
                .emit_fmt(format_args!("    set{} %{}", x86_cond, reg8));
            let ty = op.operand_type;
            if self.output_is_value_home(ptr) || !matches!(ty, IrType::I8 | IrType::U8) {
                self.state.emit_fmt(format_args!(
                    "    movzbl %{}, %{}",
                    reg8,
                    Self::reg_to_32(reg)
                ));
            }
            if let Some(slot) = self.state.get_slot(ptr.0) {
                if self.state.is_direct_slot(ptr.0) {
                    let sr = self.slot_ref(slot);
                    if self.output_is_value_home(ptr) {
                        // Promoted value: the full zero-extended dword.
                        self.state.emit_fmt(format_args!(
                            "    movl %{}, {}",
                            Self::reg_to_32(reg),
                            sr
                        ));
                    } else {
                        let store_instr = Self::i686_mov_store_for_type(ty);
                        let src = Self::src_reg_for_type(reg, ty);
                        self.state
                            .emit_fmt(format_args!("    {} %{}, {}", store_instr, src, sr));
                    }
                } else {
                    let scratch = if reg != "ecx" { "ecx" } else { "edx" };
                    self.state.emit_fmt(format_args!("    pushl %{}", scratch));
                    self.esp_adjust += 4;
                    let sr = self.slot_ref(slot);
                    self.state
                        .emit_fmt(format_args!("    movl {}, %{}", sr, scratch));
                    let store_instr = Self::i686_mov_store_for_type(ty);
                    let src = Self::src_reg_for_type(reg, ty);
                    self.state
                        .emit_fmt(format_args!("    {} %{}, (%{})", store_instr, src, scratch));
                    self.state.emit_fmt(format_args!("    popl %{}", scratch));
                    self.esp_adjust -= 4;
                }
            }
            return;
        }

        let reg = &op.reg;
        let ty = op.operand_type;
        let reg_hi = &op.reg_hi;
        let is_pair = !reg_hi.is_empty() && Self::is_gp_pair_type(ty);
        let is_xmm = reg.starts_with("xmm");
        if let Some(slot) = self.state.get_slot(ptr.0) {
            if is_xmm && Self::xmm_scalar_move(ty).is_none() && ty.size() < 4 {
                // A 1- or 2-byte integer in an SSE register: SSE2 stores no
                // narrower than 4 bytes, so bridge it to a general register
                // and store it as the `"=r"` output of that type (exact width
                // into a one-byte `char` object or through a pointer,
                // zero-extended into a promoted value's dword).  `movdqu`
                // wrote 16 bytes over its neighbours.
                let mut gp = op.clone();
                gp.kind = AsmOperandKind::GpReg;
                // Not the GOT pointer's register: with every other one an
                // output, `%ecx` is taken and preserved around the bridge.
                gp.reg = ["ecx", "edx", "esi", "edi", "eax", "ebx"]
                    .into_iter()
                    .find(|r| !all_output_regs.contains(r) && !(self.pic_got_live && *r == "ebx"))
                    .unwrap_or("ecx")
                    .to_string();
                let preserve = all_output_regs.contains(&gp.reg.as_str());
                if preserve {
                    self.state.emit_fmt(format_args!("    pushl %{}", gp.reg));
                    self.esp_adjust += 4;
                }
                self.state
                    .emit_fmt(format_args!("    movd %{}, %{}", reg, gp.reg));
                let mut taken: Vec<&str> = all_output_regs.to_vec();
                taken.push(gp.reg.as_str());
                self.store_output_from_reg(&gp, ptr, _constraint, &taken);
                if preserve {
                    self.state.emit_fmt(format_args!("    popl %{}", gp.reg));
                    self.esp_adjust -= 4;
                }
                return;
            }
            if is_xmm {
                // Scalars store their own width; vectors the whole register.
                let store_instr = Self::xmm_scalar_move(ty).unwrap_or("movdqu");
                if self.state.is_direct_slot(ptr.0) {
                    let sr = self.slot_ref(slot);
                    self.state
                        .emit_fmt(format_args!("    {} %{}, {}", store_instr, reg, sr));
                } else {
                    self.state.emit("    pushl %ecx");
                    self.esp_adjust += 4;
                    let sr = self.slot_ref(slot);
                    self.state.emit_fmt(format_args!("    movl {}, %ecx", sr));
                    self.state
                        .emit_fmt(format_args!("    {} %{}, (%ecx)", store_instr, reg));
                    self.state.emit("    popl %ecx");
                    self.esp_adjust -= 4;
                }
            } else if is_pair {
                if self.state.is_direct_slot(ptr.0) {
                    let sr = self.slot_ref(slot);
                    let sr4 = self.slot_ref_offset(slot, 4);
                    self.state
                        .emit_fmt(format_args!("    movl %{}, {}", reg, sr));
                    self.state
                        .emit_fmt(format_args!("    movl %{}, {}", reg_hi, sr4));
                } else {
                    let scratch = if reg != "ecx" && reg_hi != "ecx" {
                        "ecx"
                    } else if reg != "edx" && reg_hi != "edx" {
                        "edx"
                    } else {
                        "esi"
                    };
                    self.state.emit_fmt(format_args!("    pushl %{}", scratch));
                    self.esp_adjust += 4;
                    let sr = self.slot_ref(slot);
                    self.state
                        .emit_fmt(format_args!("    movl {}, %{}", sr, scratch));
                    self.state
                        .emit_fmt(format_args!("    movl %{}, (%{})", reg, scratch));
                    self.state
                        .emit_fmt(format_args!("    movl %{}, 4(%{})", reg_hi, scratch));
                    self.state.emit_fmt(format_args!("    popl %{}", scratch));
                    self.esp_adjust -= 4;
                }
            } else if self.state.is_direct_slot(ptr.0) {
                let sr = self.slot_ref(slot);
                let src = Self::src_reg_for_type(reg, ty);
                let extend = Self::i686_mov_load_for_type(ty);
                if Self::is_extending_load(extend) && self.output_is_value_home(ptr) {
                    // A promoted narrow VALUE's home is a 4-byte slot that
                    // every 32-bit reader (`cmpl $0, S` for a typeless
                    // CondBranch, `movl S` reloads) reads whole: store the
                    // extension by the IR type, as a narrow Load would.  The
                    // output register is this operand's own and was already
                    // clobbered by the asm.
                    let r32 = Self::reg_to_32(reg);
                    self.state
                        .emit_fmt(format_args!("    {} %{}, %{}", extend, src, r32));
                    self.state
                        .emit_fmt(format_args!("    movl %{}, {}", r32, sr));
                } else {
                    let store_instr = Self::i686_mov_store_for_type(ty);
                    self.state
                        .emit_fmt(format_args!("    {} %{}, {}", store_instr, src, sr));
                }
            } else {
                let scratch = if reg != "ecx" { "ecx" } else { "edx" };
                self.state.emit_fmt(format_args!("    pushl %{}", scratch));
                self.esp_adjust += 4;
                let sr = self.slot_ref(slot);
                self.state
                    .emit_fmt(format_args!("    movl {}, %{}", sr, scratch));
                let store_instr = Self::i686_mov_store_for_type(ty);
                let src = Self::src_reg_for_type(reg, ty);
                self.state
                    .emit_fmt(format_args!("    {} %{}, (%{})", store_instr, src, scratch));
                self.state.emit_fmt(format_args!("    popl %{}", scratch));
                self.esp_adjust -= 4;
            }
        }
    }

    fn setup_memory_fallback(&self, op: &mut AsmOperand, val: &Operand) {
        // When all GP registers are exhausted (only 6 on i686) and the constraint
        // allows memory (e.g., "g"), fall back to referencing the value's stack slot
        // directly. Unlike setup_operand_metadata for Memory (which handles "m"
        // constraints where the value is an address), here we want the VALUE itself,
        // which lives directly in the stack slot at offset(%ebp) or offset(%esp).
        match val {
            Operand::Value(v) => {
                if let Some(slot) = self.state.get_slot(v.0) {
                    op.mem_addr = self.slot_ref(slot);
                }
            }
            Operand::Const(c) => {
                // Constant value — promote to immediate instead of memory.
                op.kind = AsmOperandKind::Immediate;
                op.imm_value = c.to_i64();
            }
        }
    }

    fn needs_register_pair(&self, ty: IrType) -> bool {
        Self::is_gp_pair_type(ty)
    }

    fn reset_scratch_state(&mut self) {
        self.asm_scratch_idx = 0;
        self.asm_xmm_scratch_idx = 0;
        self.asm_mask_scratch_idx = 0;
    }
}

// Helper methods for i686 inline asm register formatting.
// Register conversion and condition code mapping delegate to the shared
// `x86_common` module to avoid duplication with the x86-64 backend.
impl I686Codegen {
    /// Write `op`'s mask register back to `ptr`'s destination.
    ///
    /// A destination with an address is written by ONE `kmov` straight from
    /// the mask register (`kmovw %k1, -24(%ebp)`, `kmovq %k1, (%eax)`): the
    /// mask file has a memory form at every width, so no general register
    /// carries the value and nothing is staged. Slots are addressed directly;
    /// a promoted value parked behind a pointer slot loads that pointer
    /// FIRST (a store can move the frame; a load cannot), then stores through
    /// it. Only a register home, which has no address, needs the transfer
    /// buffer.
    ///
    /// A one-byte operand is different. IA-32 here keeps no AVX512DQ
    /// permission, and `kmovb` needs it, so there is no exact-size mask move
    /// for a byte: the value leaves the mask file into a general register and
    /// one byte of that register is stored. A `kmovw` store would write the
    /// neighbouring byte of the object.
    fn store_mask_output(&mut self, op: &AsmOperand, ptr: &Value) {
        let (move_instr, move_bytes) = Self::mask_move_for_type(op.operand_type);
        let byte_store = move_bytes == 1;
        if let Some(&phys) = self.reg_assignments.get(&ptr.0) {
            let home = super::emit::phys_reg_name(phys);
            let dest = Self::reg_to_32(home).into_owned();
            self.state
                .emit_fmt(format_args!("    {} %{}, %{}", move_instr, op.reg, dest));
            if byte_store {
                // The register form hands back sixteen bits; trim the value
                // to the byte the operand actually is.
                self.state.emit_fmt(format_args!(
                    "    movzbl %{}, %{}",
                    Self::reg_to_8l(&dest),
                    dest
                ));
            }
            return;
        }
        if let Some(slot) = self.state.get_slot(ptr.0) {
            if self.state.is_direct_slot(ptr.0) {
                let sr = self.slot_ref(slot);
                if byte_store {
                    let bridge = self.mask_byte_carrier(Self::strip_pct(&self.mask_bridge_reg()));
                    self.store_mask_byte(&op.reg, &bridge, &sr);
                } else {
                    self.state
                        .emit_fmt(format_args!("    {} %{}, {}", move_instr, op.reg, sr));
                }
            } else {
                let ptrreg = Self::reg_to_32(&self.mask_bridge_reg()).into_owned();
                let sr = self.slot_ref(slot);
                self.state
                    .emit_fmt(format_args!("    movl {}, %{}", sr, ptrreg));
                if byte_store {
                    let bridge = self.mask_byte_carrier(&ptrreg);
                    let mem = format!("(%{})", ptrreg);
                    self.store_mask_byte(&op.reg, &bridge, &mem);
                } else {
                    self.state.emit_fmt(format_args!(
                        "    {} %{}, (%{})",
                        move_instr, op.reg, ptrreg
                    ));
                }
            }
            return;
        }
        let mem = self.mask_stage_mem().unwrap_or_else(|| "(%esp)".into());
        self.state
            .emit_fmt(format_args!("    {} %{}, {}", move_instr, op.reg, mem));
        if let Some(&phys) = self.reg_assignments.get(&ptr.0) {
            let home = super::emit::phys_reg_name(phys);
            self.state
                .emit_fmt(format_args!("    movl {}, %{}", mem, Self::reg_to_32(home)));
        }
    }

    /// Move `mask_reg` into `carrier` and store one byte of it at `dst`.
    ///
    /// Both halves are exact: `kmovw`'s register form reads the mask file's
    /// low sixteen bits without touching memory, and `movb` writes one byte.
    fn store_mask_byte(&mut self, mask_reg: &str, carrier: &str, dst: &str) {
        self.state
            .emit_fmt(format_args!("    kmovw %{}, %{}", mask_reg, carrier));
        self.state.emit_fmt(format_args!(
            "    movb %{}, {}",
            Self::reg_to_8l(carrier),
            dst
        ));
    }
    /// Does the statement write `%ebx`: an operand the emitter puts there
    /// (`"b"`, a register variable), or a clobber of it in any spelling?
    ///
    /// The classifier that assigns the registers answers, so that this and
    /// the assignment cannot disagree. Scratch registers are no part of the
    /// question: the allocator does not hand out `%ebx` in a function that
    /// keeps the GOT pointer there.
    pub(super) fn asm_statement_takes_ebx(
        &self,
        outputs: &[(String, Value, Option<String>)],
        inputs: &[(String, Operand, Option<String>)],
        clobbers: &[String],
    ) -> bool {
        let is_ebx =
            |name: &str| crate::backend::inline_asm::x86_gpr32_of_name(name) == Some("ebx");
        clobbers.iter().any(|clobber| is_ebx(clobber))
            || outputs
                .iter()
                .map(|(constraint, ..)| constraint)
                .chain(inputs.iter().map(|(constraint, ..)| constraint))
                .any(|constraint| {
                    matches!(self.classify_constraint(constraint),
                        AsmOperandKind::Specific(register) if is_ebx(&register))
                })
    }

    /// Write the two halves of a 64-bit mask output to `ptr`'s destination.
    ///
    /// Three destinations are possible and all three are covered here: a
    /// direct slot holds the value itself (two `movl`s), an indirect slot
    /// holds a POINTER to the live storage (`movl` it into a third register
    /// first, because a spill-slot store pushes and would move the frame),
    /// and a register home takes the low half through the ordinary
    /// single-width path.
    fn store_mask_pair(&mut self, ptr: &Value, lo: &str, hi: &str, taken: &[&str]) {
        let Some(slot) = self.state.get_slot(ptr.0) else {
            return;
        };
        if self.state.is_direct_slot(ptr.0) {
            let sr = self.slot_ref(slot);
            let sr4 = self.slot_ref_offset(slot, 4);
            self.state
                .emit_fmt(format_args!("    movl %{}, {}", lo, sr));
            self.state
                .emit_fmt(format_args!("    movl %{}, {}", hi, sr4));
            return;
        }
        let mut used: Vec<&str> = taken.to_vec();
        used.push(lo);
        used.push(hi);
        let ptrreg = Self::reg_to_32(&self.mask_bridge_reg_except(&used)).into_owned();
        let sr = self.slot_ref(slot);
        self.state
            .emit_fmt(format_args!("    movl {}, %{}", sr, ptrreg));
        self.state
            .emit_fmt(format_args!("    movl %{}, (%{})", lo, ptrreg));
        self.state
            .emit_fmt(format_args!("    movl %{}, 4(%{})", hi, ptrreg));
    }

    /// The general register a mask operand's bits travel through on their
    /// way between the mask file and a slot or an integer home.
    ///
    /// It must be a register no output of this statement will be stored
    /// from: the bridge is written and read INSIDE the window, before any
    /// output is stored, so clobbering a scratch is free but clobbering an
    /// output value (or the GOT pointer) is not.
    fn mask_bridge_reg(&self) -> String {
        self.mask_bridge_reg_except(&[])
    }

    /// The same, skipping every register in `used`: a 64-bit mask output
    /// needs two distinct carriers for its two halves.
    fn mask_bridge_reg_except(&self, used: &[&str]) -> String {
        for reg in I686_MASK_BRIDGE_GP {
            if self.pic_got_live && *reg == "ebx" {
                continue;
            }
            if used.contains(reg) {
                continue;
            }
            if self
                .reg_assignments
                .values()
                .any(|&p| super::emit::phys_reg_name(p) == *reg)
            {
                // An RA home: the bridge would destroy a live value.
                continue;
            }
            return (*reg).to_string();
        }
        "ecx".to_string()
    }

    /// The `kmov` that carries exactly `ty`'s width, and how many bytes of
    /// the bridge register that move reads or writes.
    ///
    /// `kmovb` needs AVX512DQ as well as AVX512F; every level from AVX-512F
    /// on has `kmovw`/`kmovd`/`kmovq`, so the byte and word cases both use
    /// the word move and the caller masks the value to its own width. The
    /// mask register then holds the operand's bits in its low lanes, which
    /// is all a `"k"` template may assume.
    /// A scratch IA-32 general register that can carry one byte out of the
    /// mask file, never `avoid` -- the register holding the address the store
    /// is about to write through.
    ///
    /// Only `%eax`, `%ecx`, `%edx` and `%ebx` have byte forms (`%al`..`%bl`);
    /// `%esi` and `%edi` name no low byte on IA-32 (the `%sil`/`%dil` names
    /// are x86-64-only), so a carrier is never one of those two.
    fn strip_pct(reg: &str) -> &str {
        reg.strip_prefix('%').unwrap_or(reg)
    }

    fn mask_byte_carrier(&self, avoid: &str) -> String {
        const CANDIDATES: [&str; 4] = ["ecx", "edx", "eax", "ebx"];
        for cand in CANDIDATES {
            if cand == avoid {
                continue;
            }
            if cand == "ebx" && self.pic_got_live {
                continue;
            }
            if self
                .reg_assignments
                .values()
                .any(|&p| super::emit::phys_reg_name(p) == cand)
            {
                continue;
            }
            return cand.to_string();
        }
        // `%edx` is the last candidate and is never `avoid` in practice (the
        // address register comes from the bridge list, and this fallback is
        // only reached when every byte-capable register is spoken for).
        "edx".to_string()
    }

    fn mask_move_for_type(ty: IrType) -> (&'static str, u32) {
        match ty {
            IrType::I64 | IrType::U64 | IrType::F64 | IrType::D64 => ("kmovq", 8),
            IrType::F32 | IrType::D32 | IrType::I32 | IrType::U32 | IrType::Ptr => ("kmovd", 4),
            IrType::I16 | IrType::U16 => ("kmovw", 2),
            // One byte is one byte. A `kmovw` memory operand would read or
            // write the neighbouring byte; the caller routes a byte through
            // a byte register instead. Reported width 1 so it can tell.
            _ => ("kmovb", 1),
        }
    }

    /// Bytes of the mask register a `kmov` of this type's width touches.
    fn mask_width_bytes(ty: IrType) -> u32 {
        match ty {
            IrType::I64 | IrType::U64 | IrType::F64 | IrType::D64 => 8,
            IrType::I32 | IrType::U32 | IrType::Ptr | IrType::F32 | IrType::D32 => 4,
            IrType::I16 | IrType::U16 => 2,
            _ => 1,
        }
    }

    /// The transfer buffer as a frame operand, in whatever spelling the
    /// function's own frame discipline uses (`%ebp`- or `%esp`-relative).
    ///
    /// `None` only if a masked statement reached the back end without the
    /// prologue reserving the slot, which cannot happen for any function
    /// produced by this driver; the caller then falls back to the red zone.
    fn mask_stage_mem(&self) -> Option<String> {
        self.asm_mask_scratch_dump.map(|slot| self.slot_ref(slot))
    }

    /// Byte `extra` of the same buffer.
    fn mask_stage_mem_at(&self, extra: i64) -> Option<String> {
        self.asm_mask_scratch_dump
            .map(|slot| self.slot_ref_offset(slot, extra))
    }

    fn load_mask_input(&mut self, reg: &str, ty: IrType, val: &Operand) {
        let (mv, move_bytes) = Self::mask_move_for_type(ty);
        match val {
            Operand::Value(v) => {
                if let Some(slot) = self.state.get_slot(v.0) {
                    let sr = self.slot_ref(slot);
                    if move_bytes == 1 {
                        // One byte without a byte mask-move: `movzbl` reads
                        // exactly that byte (a `kmovw` would take the
                        // neighbour too), then the register form carries it.
                        let bridge = Self::reg_to_32(&self.mask_bridge_reg()).into_owned();
                        self.state
                            .emit_fmt(format_args!("    movzbl {}, %{}", sr, bridge));
                        let src = Self::reg_to_32(&self.mask_bridge_reg()).into_owned();
                        self.state
                            .emit_fmt(format_args!("    kmovw %{}, %{}", src, reg));
                    } else {
                        // The slot holds the value itself, so the mask file's
                        // own memory form reads it in ONE instruction --
                        // `kmovw -24(%ebp), %k1`. No general register, no
                        // staging, nothing to unwind: this is the shape GCC
                        // 16.2 emits for the same operand.
                        self.state
                            .emit_fmt(format_args!("    {} {}, %{}", mv, sr, reg));
                    }
                } else if let Some(&phys) = self.reg_assignments.get(&v.0) {
                    // A register home has no memory address of its own. One
                    // store into the transfer buffer and one `kmov` out of
                    // it is the shortest path the ISA offers here; both are
                    // in the mask file's own memory form.
                    let home = super::emit::phys_reg_name(phys);
                    let mem = self.mask_stage_mem().unwrap_or_else(|| "(%esp)".into());
                    self.state.emit_fmt(format_args!(
                        "    movl %{}, {}",
                        Self::reg_to_32(home),
                        mem
                    ));
                    // The transfer buffer is eight bytes wide, so reading a
                    // byte out of it with the word form cannot overrun: it
                    // reads buffer bytes the statement owns.
                    let src = if move_bytes == 1 { "kmovw" } else { mv };
                    self.state
                        .emit_fmt(format_args!("    {} {}, %{}", src, mem, reg));
                }
            }
            Operand::Const(c) => {
                // A constant has no memory operand, so it is materialized
                // into the transfer buffer once and read from there --
                // two `movl`s plus the `kmov`, which is GCC 16.2's shape
                // for the same program (`movl $-16657, %eax; kmovw
                // %eax, %k1`) one instruction shorter and without burning
                // a general register.
                let bits = c.to_i64().unwrap_or(0) as u64;
                let lo = self.mask_stage_mem_at(0).unwrap_or_else(|| "(%esp)".into());
                let hi = self
                    .mask_stage_mem_at(4)
                    .unwrap_or_else(|| "4(%esp)".into());
                self.state
                    .emit_fmt(format_args!("    movl ${}, {}", bits as u32 as i32, lo));
                self.state.emit_fmt(format_args!(
                    "    movl ${}, {}",
                    (bits >> 32) as u32 as i32,
                    hi
                ));
                let mv_src = self.mask_stage_mem_at(0).unwrap_or_else(|| "(%esp)".into());
                self.state
                    .emit_fmt(format_args!("    {} {}, %{}", mv, mv_src, reg));
            }
        }
    }

    /// 8-byte types a general-register operand carries in a register pair
    /// (`reg` = low half, `reg_hi` = high half), as GCC does on IA-32: the
    /// 64-bit integers and the 8-byte floating types.  `"r"(double)` used to
    /// get one register: the low half went in, only the low half came back,
    /// and the high half of the output was never written.
    fn is_gp_pair_type(ty: IrType) -> bool {
        matches!(ty, IrType::I64 | IrType::U64 | IrType::F64 | IrType::D64)
    }

    /// The SSE move that transfers exactly a scalar `"x"` operand's bytes
    /// (GCC accepts `"x"` on 2-, 4- and 8-byte integers and on floats), or
    /// `None` for vectors and for the 1- and 2-byte integers no SSE2 store
    /// can write exactly.
    fn xmm_scalar_move(ty: IrType) -> Option<&'static str> {
        match ty {
            IrType::F32 | IrType::D32 => Some("movss"),
            IrType::F64 | IrType::D64 => Some("movsd"),
            IrType::I32 | IrType::U32 | IrType::Ptr => Some("movd"),
            IrType::I64 | IrType::U64 => Some("movq"),
            _ => None,
        }
    }

    /// Whether an output's destination is a promoted SSA value's own home
    /// (a full 4-byte scalar slot) rather than user memory: an `Alloca` is
    /// the C object itself (a `char` variable is ONE byte — a wider store
    /// would clobber its neighbours), so only non-alloca direct slots may
    /// take a widened store.
    fn output_is_value_home(&self, ptr: &Value) -> bool {
        !self.state.is_alloca(ptr.0)
            && !self.state.wide_values.contains(&ptr.0)
            && !self.state.f128_direct_slots.contains(&ptr.0)
    }

    /// Return the i686 store mnemonic for a given IR type.
    /// Uses movb/movw for sub-32-bit types, movl for everything else.
    fn i686_mov_store_for_type(ty: IrType) -> &'static str {
        match ty {
            IrType::I8 | IrType::U8 => "movb",
            IrType::I16 | IrType::U16 => "movw",
            _ => "movl",
        }
    }

    /// Return the i686 load mnemonic for a given IR type.
    /// Uses sign/zero-extending loads for sub-32-bit types, movl for everything else.
    fn i686_mov_load_for_type(ty: IrType) -> &'static str {
        match ty {
            IrType::I8 => "movsbl",
            IrType::U8 => "movzbl",
            IrType::I16 => "movswl",
            IrType::U16 => "movzwl",
            _ => "movl",
        }
    }

    /// Convert register to 32-bit variant. Delegates to shared x86_common.
    pub(super) fn reg_to_32<'a>(reg: &'a str) -> Cow<'a, str> {
        crate::backend::x86_common::reg_to_32(reg)
    }

    /// Convert register to 16-bit variant. Delegates to shared x86_common.
    pub(super) fn reg_to_16<'a>(reg: &'a str) -> Cow<'a, str> {
        crate::backend::x86_common::reg_to_16(reg)
    }

    /// Convert register to 8-bit low variant. Delegates to shared x86_common.
    pub(super) fn reg_to_8l<'a>(reg: &'a str) -> Cow<'a, str> {
        crate::backend::x86_common::reg_to_8l(reg)
    }

    /// Map GCC condition code suffix to x86 SETcc suffix. Delegates to shared x86_common.
    pub(super) fn gcc_cc_to_x86(cond: &str) -> &'static str {
        crate::backend::x86_common::gcc_cc_to_x86(cond)
    }

    /// Get the appropriately-sized source register name for a type.
    fn src_reg_for_type<'a>(reg: &'a str, ty: IrType) -> Cow<'a, str> {
        match ty {
            IrType::I8 | IrType::U8 => Self::reg_to_8l(reg),
            IrType::I16 | IrType::U16 => Self::reg_to_16(reg),
            _ => Self::reg_to_32(reg),
        }
    }

    /// Check if a load instruction is a zero/sign-extending load.
    /// These instructions always require a 32-bit destination register.
    fn is_extending_load(instr: &str) -> bool {
        matches!(instr, "movzbl" | "movzwl" | "movsbl" | "movswl")
    }

    /// Get the appropriately-sized destination register name for a type.
    fn dest_reg_for_type<'a>(reg: &'a str, ty: IrType) -> Cow<'a, str> {
        match ty {
            IrType::I8 | IrType::U8 => Self::reg_to_8l(reg),
            IrType::I16 | IrType::U16 => Self::reg_to_16(reg),
            _ => Self::reg_to_32(reg),
        }
    }
}

#[cfg(test)]
mod got_pointer_tests {
    use super::*;
    use crate::backend::state::StackSlot;

    fn statement(
        cg: &mut I686Codegen,
        outputs: &[&str],
        inputs: &[&str],
        clobbers: &[&str],
    ) -> (bool, Option<String>) {
        let outputs: Vec<_> = outputs
            .iter()
            .map(|c| (c.to_string(), Value(0), None))
            .collect();
        let inputs: Vec<_> = inputs
            .iter()
            .map(|c| (c.to_string(), Operand::Const(IrConst::I64(0)), None))
            .collect();
        let clobbers: Vec<String> = clobbers.iter().map(|c| c.to_string()).collect();
        let takes = cg.asm_statement_takes_ebx(&outputs, &inputs, &clobbers);
        let repair = cg.begin_inline_asm(&outputs, &inputs, &clobbers);
        assert_eq!(
            cg.asm_takes_ebx, takes,
            "the statement's flag is its answer"
        );
        (takes, repair)
    }

    /// Which statements take `%ebx`: an operand the classifier puts there,
    /// or a clobber of it in any spelling.
    #[test]
    fn statements_that_take_ebx() {
        let mut cg = I686Codegen::new();
        for (outputs, inputs, clobbers, takes) in [
            (&[][..], &["b"][..], &[][..], true),
            (&["=b"], &[], &[], true),
            (&["+b"], &[], &[], true),
            (&["=&b"], &["r"], &[], true),
            (&["=a", "=b", "=c", "=d"], &["a", "c"], &[], true),
            (&["={ebx}"], &[], &[], true),
            (&[], &["{bl}"], &[], true),
            (&[], &[], &["ebx"], true),
            (&[], &[], &["%ebx"], true),
            (&[], &[], &["bx"], true),
            (&[], &[], &["bl"], true),
            (&[], &[], &["bh"], true),
            (&[], &[], &["rbx"], true),
            (&["=r"], &["r", "m"], &["cc", "memory"], false),
            (&["=a", "=c", "=d"], &["S", "D"], &["esi"], false),
            (&["=A"], &["0"], &[], false),
            (&[], &[], &[], false),
        ] {
            let (got, _) = statement(&mut cg, outputs, inputs, clobbers);
            assert_eq!(got, takes, "{outputs:?} {inputs:?} {clobbers:?}");
        }
    }

    /// The reload exists exactly where the function has a home for the GOT
    /// pointer and the statement took the register.
    #[test]
    fn the_reload_needs_a_home_and_a_statement_that_took_the_register() {
        let mut cg = I686Codegen::new();
        cg.omit_frame_pointer = false;
        // No home: the function does not keep the GOT pointer in %ebx.
        assert_eq!(statement(&mut cg, &[], &["b"], &[]), (true, None));
        cg.got_home_slot = Some(StackSlot(-12));
        assert_eq!(
            statement(&mut cg, &[], &["b"], &[]),
            (true, Some("movl -12(%ebp), %ebx".to_string()))
        );
        assert_eq!(
            statement(&mut cg, &[], &[], &["bl"]),
            (true, Some("movl -12(%ebp), %ebx".to_string()))
        );
        // A statement that leaves the register alone needs nothing.
        assert_eq!(statement(&mut cg, &["=r"], &["r"], &["cc"]), (false, None));
    }
}

#[cfg(test)]
mod reg_view_tests {
    use super::*;

    /// The only IA-32 registers that have an 8-bit name: `al`, `bl`, `cl` and
    /// `dl`. `esi`/`edi`/`ebp` never do -- `sil`/`dil`/`bpl` are REX encodings
    /// that exist in 64-bit mode only.
    const BYTE_GP: &[&str] = &["ecx", "edx", "eax", "ebx"];

    /// Allocate for four operands in a row, excluding each register before
    /// asking for the next one -- the maximum IA-32 can serve.
    fn allocate_four(
        cg: &mut I686Codegen,
        kind: &AsmOperandKind,
        ty: IrType,
        view: RegView,
    ) -> Vec<String> {
        let mut excluded: Vec<String> = Vec::new();
        for _ in 0..BYTE_GP.len() {
            let reg = cg.assign_scratch_reg_for_view(kind, ty, view, &excluded);
            excluded.push(reg);
        }
        excluded
    }

    #[test]
    fn byte_viewed_operands_stay_inside_the_byte_register_file() {
        for ty in [IrType::I8, IrType::U8, IrType::I32, IrType::I64] {
            for view in [RegView::Byte, RegView::HighByte] {
                let mut cg = I686Codegen::new();
                for reg in allocate_four(&mut cg, &AsmOperandKind::GpReg, ty, view) {
                    assert!(BYTE_GP.contains(&reg.as_str()), "{ty:?} {view:?}: {reg}");
                }
            }
        }
    }

    #[test]
    fn byte_typed_operands_stay_inside_the_byte_register_file() {
        // `i686_default_modifier_for_type` prints an `I8`/`U8` operand through
        // its byte name, so the type alone demands a byte-addressable register.
        for ty in [IrType::I8, IrType::U8] {
            let mut cg = I686Codegen::new();
            for reg in allocate_four(&mut cg, &AsmOperandKind::GpReg, ty, RegView::Full) {
                assert!(BYTE_GP.contains(&reg.as_str()), "{ty:?}: {reg}");
            }
        }
    }

    #[test]
    fn condition_code_outputs_stay_inside_the_byte_register_file() {
        // `store_condition_code_output` writes the boolean with `setCC` through
        // the register's byte name.
        let mut cg = I686Codegen::new();
        let kind = AsmOperandKind::ConditionCode("e".to_string());
        for reg in allocate_four(&mut cg, &kind, IrType::I8, RegView::Full) {
            assert!(BYTE_GP.contains(&reg.as_str()), "cc output: {reg}");
        }
    }

    #[test]
    fn full_width_operands_still_reach_the_whole_register_file() {
        let mut cg = I686Codegen::new();
        let mut seen: Vec<String> = Vec::new();
        for _ in 0..6 {
            let reg = cg.assign_scratch_reg_for_view(
                &AsmOperandKind::GpReg,
                IrType::I32,
                RegView::Full,
                &[],
            );
            seen.push(reg);
        }
        for reg in ["eax", "esi", "edi", "ebx"] {
            assert!(seen.iter().any(|s| s == reg), "{reg} missing from {seen:?}");
        }
    }

    #[test]
    fn only_byte_addressable_homes_serve_byte_operands() {
        let cg = I686Codegen::new();
        for &home in BYTE_GP {
            assert!(cg.home_reg_usable_for_view(home, RegView::Byte, IrType::I32));
            assert!(cg.home_reg_usable_for_view(home, RegView::HighByte, IrType::I32));
        }
        for home in ["esi", "edi", "ebp"] {
            assert!(!cg.home_reg_usable_for_view(home, RegView::Byte, IrType::I32));
            assert!(!cg.home_reg_usable_for_view(home, RegView::HighByte, IrType::I32));
            assert!(!cg.home_reg_usable_for_view(home, RegView::Full, IrType::U8));
            assert!(cg.home_reg_usable_for_view(home, RegView::Full, IrType::I32));
        }
    }
}
