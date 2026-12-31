//! Shared inline assembly framework.
//!
//! All four backends use the same 4-phase inline assembly processing:
//! 1. Classify constraints and assign registers (specific first, then scratch)
//! 2. Load input values into registers, pre-load read-write outputs
//! 3. Substitute operand references in template and emit
//! 4. Store output registers back to stack slots
//!
//! Each backend implements `InlineAsmEmitter` to provide arch-specific register
//! classification, loading, and storage. The shared `emit_inline_asm_common`
//! orchestrates the phases.

use super::state::CodegenState;
pub use crate::common::asm_constraints::constraint_is_immediate_only;
use crate::common::types::{AddressSpace, IrType};
use crate::ir::reexports::{BlockId, Operand, Value};
use std::borrow::Cow;

/// Operand classification for inline asm. Each backend classifies its constraints
/// into these categories so the shared framework can orchestrate register
/// assignment, tied operand resolution, and GCC numbering.
#[derive(Debug, Clone, PartialEq)]
pub enum AsmOperandKind {
    /// General-purpose register (e.g., x86 "r", ARM "r", RISC-V "r").
    GpReg,
    /// Floating-point register (RISC-V "f").
    FpReg,
    /// Memory operand (all arches "m").
    Memory,
    /// Specific named register (x86 "a"→"rax", RISC-V "a0", etc.).
    Specific(String),
    /// Tied to another operand by index (e.g., "0", "1").
    Tied(usize),
    /// Immediate value (RISC-V "I", "i", "n").
    Immediate,
    /// Address for atomic ops (RISC-V "A").
    Address,
    /// Zero-or-register (RISC-V "rJ", "J").
    ZeroOrReg,
    /// Condition code output (GCC =@cc<cond>, e.g. =@cce, =@ccne).
    /// The string is the condition suffix (e.g. "e", "ne", "s", "ns").
    ConditionCode(String),
    /// x87 FPU stack top register st(0), selected by "t" constraint.
    X87St0,
    /// x87 FPU stack second register st(1), selected by "u" constraint.
    X87St1,
    /// GP register with accessible high-byte form (x86 "Q" constraint).
    /// On x86-64, only rax/rbx/rcx/rdx have %ah/%bh/%ch/%dh forms.
    /// Used when the asm template uses the %h modifier to access the
    /// second byte (bits 8-15) of the register.
    QReg,
    /// AVX-512 opmask register (x86 "k" / "Yk" constraint).
    ///
    /// The mask file is its own register class: `k0`-`k7` are addressed by a
    /// three-bit field that a general register is not, and the two pools must
    /// not be crossed. The i686 back end used to classify `"k"` as an ordinary
    /// `GpReg`, so a statement with more mask operands than the six-register
    /// i386 general pool silently handed the same GP register to two distinct
    /// operands: measured on a 4-output + 3-input `"k"` statement, the second
    /// and third inputs both received `%ecx` and the first output overwrote
    /// one of them before the body ran, so the `%5`/`%6` references in the
    /// template read a single value (tests/regression/asm_mask_register_
    /// operands_i686.c caught this as `FAIL all_seven: 3a92, expected a56a`).
    /// x86-64 never had the bug only because its general pool is twice as
    /// wide, which is luck, not a guarantee.
    MaskReg,
}

/// The register width an `asm` template prints an operand through.
///
/// Almost every operand is printed in its natural width, and then any register
/// of its class will do. Two x86 modifiers ask for a *narrower* view of the
/// register file, and the set of registers that can answer is target-dependent:
///
/// * `%b<n>` prints the low byte (`al`, `bl`, `cl`, `dl`, `sil`, `dil`, `r8b`,
///   ...). Every x86-64 register has one, because the `sil`/`dil`/`bpl`/`spl`
///   and `r8b`-`r15b` encodings are REX-only. On IA-32 those encodings do not
///   exist: only `al`, `bl`, `cl`, `dl` are byte-addressable, and the other
///   three allocatable registers (`esi`, `edi`, `ebp`) have no 8-bit form at
///   all. Printing `%esi` for `%b3` is not a worse register choice, it is a
///   syntax error in the assembler -- and the operand's byte value is not
///   addressable at any other name either.
/// * `%h<n>` prints the *high* byte (`ah`, `bh`, `ch`, `dh`), which exists only
///   for the four legacy accumulator-family registers on both x86 targets.
///
/// The AArch64 and RISC-V modifiers are size suffixes on the same register
/// (`%w0`/`%x0`), so both targets treat every view as [`RegView::Full`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegView {
    /// Natural width: any register of the operand's class.
    Full,
    /// Low byte, i.e. `%b<n>`.
    Byte,
    /// High byte, i.e. `%h<n>`: the four legacy `a`/`b`/`c`/`d` registers only.
    HighByte,
}

/// Which operands the template prints through a byte view, and which of those
/// need the *high* byte.
///
/// Computed once per `asm` statement from the expanded template, before any
/// register is assigned. The scan is deliberately total and conservative: a
/// reference it fails to recognise leaves the operand at [`RegView::Full`],
/// which is exactly what the back ends did before this existed, and an extra
/// restriction (a false positive) only costs a register choice.
///
/// Why the allocation decision needs this at all: the constraint string says
/// nothing about `%b`/`%h`, so `assign_scratch_reg` used to hand a byte-printed
/// operand any free register -- including, on i686, `esi`/`edi`, which have no
/// byte view. The template is the only place that fact is written down.
pub(crate) fn operand_reg_views(template: &str, operands: &[AsmOperand]) -> Vec<RegView> {
    let mut views = vec![RegView::Full; operands.len()];
    let bytes = template.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'%' {
            i += 1;
            continue;
        }
        i += 1;
        // `%%` is a literal percent sign, not an operand reference.
        if i < bytes.len() && bytes[i] == b'%' {
            i += 1;
            continue;
        }
        let view = match bytes.get(i).copied() {
            Some(b'b') => RegView::Byte,
            Some(b'h') => RegView::HighByte,
            _ => {
                // Any other modifier or a bare operand index: the view is the
                // natural one. Skipping a single byte is safe -- a modifier is
                // exactly one character, and an operand index is not a `%`.
                i += 1;
                continue;
            }
        };
        i += 1;
        let (index, next) = parse_operand_ref(template, i, operands);
        if let Some(slot) = index.and_then(|index| views.get_mut(index)) {
            // A high-byte use dominates a low-byte use of the same operand:
            // `%h3` is the strictest requirement the template can state.
            if *slot != RegView::HighByte {
                *slot = view;
            }
        }
        i = next;
    }
    views
}

/// Parse the operand reference that follows a `%`-modifier: `0`, `10`, or
/// `[name]` (optionally followed by another modifier, which the caller does not
/// care about). Returns the operand index and the position after the reference.
fn parse_operand_ref(
    template: &str,
    start: usize,
    operands: &[AsmOperand],
) -> (Option<usize>, usize) {
    let bytes = template.as_bytes();
    let mut i = start;
    if bytes.get(i) == Some(&b'[') {
        let mut j = i + 1;
        while j < bytes.len() && bytes[j] != b']' {
            j += 1;
        }
        if j >= bytes.len() {
            // Unterminated `[`: the substitution pass diagnoses it; nothing to
            // attribute here.
            return (None, j);
        }
        let name = &template[i + 1..j];
        let index = operands
            .iter()
            .position(|op| op.name.as_deref() == Some(name));
        return (index, j + 1);
    }
    let begin = i;
    let mut value: usize = 0;
    while let Some(digit) = bytes.get(i).and_then(|b| (*b as char).to_digit(10)) {
        // Saturate instead of wrapping: a template this long is nonsense, and
        // an out-of-range index simply attributes no view.
        value = value.saturating_mul(10).saturating_add(digit as usize);
        i += 1;
    }
    ((i > begin).then_some(value), i)
}

/// Per-operand state tracked by the shared inline asm framework.
/// Backends populate arch-specific fields (mem_addr, mem_offset, imm_value)
/// during constraint classification.
#[derive(Debug, Clone)]
pub struct AsmOperand {
    pub kind: AsmOperandKind,
    pub reg: String,
    /// High register for 64-bit register pairs on i686. Empty when not a pair.
    /// On i686, 64-bit values in "r" constraints require two 32-bit GP registers:
    /// `reg` holds the low 32 bits, `reg_hi` holds the high 32 bits.
    pub reg_hi: String,
    pub name: Option<String>,
    /// x86: memory address string like "offset(%rbp)".
    pub mem_addr: String,
    /// RISC-V/ARM: stack offset for memory/address operands.
    pub mem_offset: i64,
    /// Immediate value for "I"/"i" constraints.
    pub imm_value: Option<i64>,
    /// Symbol name for "i" constraint operands that reference global/function addresses.
    /// Used by %P and %a modifiers to emit raw symbol names in inline asm templates.
    pub imm_symbol: Option<String>,
    /// IR type of this operand, used for correctly-sized loads/stores.
    pub operand_type: IrType,
    /// Original constraint string, used for fallback decisions.
    pub constraint: String,
    /// Segment prefix for memory operands (e.g., "%gs:" or "%fs:").
    /// Set from AddressSpace for __seg_gs/__seg_fs pointer dereferences.
    pub seg_prefix: String,
}

impl AsmOperand {
    pub fn new(kind: AsmOperandKind, name: Option<String>) -> Self {
        Self {
            kind,
            reg: String::new(),
            reg_hi: String::new(),
            name,
            mem_addr: String::new(),
            mem_offset: 0,
            imm_value: None,
            imm_symbol: None,
            operand_type: IrType::I64,
            constraint: String::new(),
            seg_prefix: String::new(),
        }
    }

    /// Copy register assignment and operand metadata from another operand.
    /// Used for tied operands and `+` read-write propagation.
    pub fn copy_metadata_from(&mut self, source: &AsmOperand) {
        self.kind = source.kind.clone();
        self.reg = source.reg.clone();
        self.reg_hi = source.reg_hi.clone();
        self.mem_addr = source.mem_addr.clone();
        self.mem_offset = source.mem_offset;
        self.imm_value = source.imm_value;
        self.imm_symbol = source.imm_symbol.clone();
        self.seg_prefix = source.seg_prefix.clone();
    }
}

/// Trait that backends implement to provide architecture-specific inline asm behavior.
/// The shared `emit_inline_asm_common` function calls these methods to handle the
/// architecture-dependent parts of inline assembly processing.
pub trait InlineAsmEmitter {
    /// Mutable access to the codegen state (for emitting instructions).
    fn asm_state(&mut self) -> &mut CodegenState;

    /// Classify a constraint string into an AsmOperandKind, and optionally
    /// return the specific register name for Specific constraints.
    fn classify_constraint(&self, constraint: &str) -> AsmOperandKind;

    /// Set up arch-specific operand metadata after classification.
    /// Called once per operand. For memory/address operands, set mem_addr or mem_offset.
    /// For immediate operands, set imm_value.
    fn setup_operand_metadata(&self, op: &mut AsmOperand, val: &Operand, is_output: bool);

    /// Assign the next available scratch register for the given operand kind.
    /// `excluded` contains register names that are already claimed by specific-register
    /// constraints (e.g., "rcx" from "c" constraint) and must not be reused.
    fn assign_scratch_reg(&mut self, kind: &AsmOperandKind, excluded: &[String]) -> String;

    /// Assign a scratch register for an operand that the template prints
    /// through `view` and whose IR type is `operand_type`.
    ///
    /// The default forwards to [`Self::assign_scratch_reg`], ignoring both extra
    /// arguments: AArch64 and RISC-V have a uniform general register file and
    /// no byte views, so the natural-width answer is always right there. The
    /// x86 back ends override it, because IA-32 cannot print `%esi`/`%edi` as a
    /// byte and only four registers have a high byte.
    ///
    /// `operand_type` matters independently of the template: i686 prints an
    /// `I8`/`U8` operand in its byte form by default (see
    /// `i686_default_modifier_for_type`), so a `char` operand needs a byte view
    /// even when the template says nothing about it.
    fn assign_scratch_reg_for_view(
        &mut self,
        kind: &AsmOperandKind,
        _operand_type: IrType,
        _view: RegView,
        excluded: &[String],
    ) -> String {
        self.assign_scratch_reg(kind, excluded)
    }

    /// Whether the register named `home` -- which already holds an input
    /// operand's value -- can be used for that operand directly, given the view
    /// the template prints it through and the operand's IR type.
    ///
    /// Reusing a fresh home avoids a copy, so it is worth checking rather than
    /// refusing outright; but a home that cannot be printed the way the
    /// template asks is not a saving, it is invalid assembly. When this returns
    /// false the shared code copies the value into a scratch register that
    /// `assign_scratch_reg_for_view` chose.
    fn home_reg_usable_for_view(&self, _home: &str, _view: RegView, _operand_type: IrType) -> bool {
        true
    }

    /// The asm name of the register that currently HOLDS `value`, when this
    /// backend models register homes.
    ///
    /// Phase 1f materialises a memory operand's address BEFORE phase 2 loads
    /// the operands' values into their registers, so a scratch register chosen
    /// for that staging can overwrite a value the asm body is about to read.
    /// The busy set only knows the registers an operand has already CLAIMED; a
    /// register-homed input — a parameter, or a value forwarded from the
    /// surrounding code — is loaded into its home later, in phase 2, and is
    /// therefore invisible to it.
    ///
    /// One name per value, deliberately: the caller feeds each answer through
    /// `push_busy_reg`, which already dedupes and registers the 32-bit alias,
    /// so a `Vec<String>` per operand and a second dedupe pass would be pure
    /// overhead on the hottest part of asm emission.
    ///
    /// A backend whose register file is not home-modelled answers `None`; see
    /// the x86-64 and i686 implementations.
    fn home_reg_name(&self, value: u32) -> Option<String> {
        let _ = value;
        None
    }

    /// Load an input value into its assigned register. Called during Phase 2.
    /// `operands` includes fixed-register operands whose values a temporary
    /// used by input materialization must preserve.
    fn load_input_to_reg(
        &mut self,
        op: &AsmOperand,
        val: &Operand,
        constraint: &str,
        operands: &[AsmOperand],
    );

    /// Pre-load a read-write ("+") output's current value into its register.
    fn preload_readwrite_output(&mut self, op: &AsmOperand, ptr: &Value);

    /// Substitute operand references in a single template line and return the result.
    fn substitute_template_line(
        &self,
        line: &str,
        operands: &[AsmOperand],
        gcc_to_internal: &[usize],
        operand_types: &[IrType],
        goto_labels: &[(String, BlockId)],
    ) -> String;

    /// Store an output register value back to its stack slot after the asm executes.
    /// `all_output_regs` contains the register names of ALL output operands, used to
    /// avoid clobbering other output registers when picking scratch registers.
    fn store_output_from_reg(
        &mut self,
        op: &AsmOperand,
        ptr: &Value,
        constraint: &str,
        all_output_regs: &[&str],
    );

    /// Whether GCC's `%v` mnemonic prefix expands to `v` (the TU may use
    /// VEX encodings) or to nothing.  Only the x86-64 backend with AVX
    /// answers `true`.
    fn asm_vex_prefix_enabled(&self) -> bool {
        false
    }

    /// Whether a condition-code output can be written directly to its byte
    /// stack home, avoiding a temporary GPR for setcc.
    fn can_store_condition_code_output_direct(&self, _ptr: &Value, _ty: IrType) -> bool {
        false
    }

    /// Last-resort scratch register when all non-excluded candidates are
    /// exhausted and the constraint has no usable memory alternative.
    fn fallback_scratch_reg(&mut self, _kind: &AsmOperandKind) -> String {
        String::new()
    }

    /// Resolve memory operand addresses that require indirection (non-alloca pointers).
    /// Returns `Some(reg)` when a scratch register was allocated to hold the address,
    /// so subsequent memory operands in the same inline asm add it to `busy_regs`.
    fn resolve_memory_operand(
        &mut self,
        _op: &mut AsmOperand,
        _val: &Operand,
        _excluded: &[String],
    ) -> Option<String> {
        None
    }

    /// Set up a memory operand for a register-to-memory fallback (e.g., "g" constraint
    /// on i686 when all GP registers are exhausted). Unlike `setup_operand_metadata` for
    /// Memory kind (which expects the value to be an address/pointer for "m" constraints),
    /// this sets up a direct memory reference to the value's stack slot. For non-alloca
    /// values, the slot holds the value directly at `offset(frame_pointer)`.
    /// Constants are promoted to immediates instead.
    fn setup_memory_fallback(&self, _op: &mut AsmOperand, _val: &Operand) {
        // Default: no-op. Only i686 needs this because it's the only backend that
        // can exhaust all GP registers. x86-64/ARM/RISC-V have enough registers.
    }

    /// Returns true if the given type requires a register pair for GP register constraints.
    /// On i686, 64-bit types (I64/U64) need two 32-bit registers to represent a single value.
    /// Defaults to false (most architectures have 64-bit GP registers).
    fn needs_register_pair(&self, _ty: IrType) -> bool {
        false
    }

    /// Reset scratch register allocation state (called at start of each inline asm).
    fn reset_scratch_state(&mut self);

    /// Called once for a statement, before any of it is classified or
    /// staged. Returns the instruction that puts right what the statement
    /// leaves wrong for the code after it, or `None` (the default) when it
    /// leaves nothing.
    ///
    /// A backend may keep a value of its own in a register for the whole
    /// function: i686 keeps the GOT pointer in `%ebx` under `-fPIC`. A
    /// statement that names that register (`"b"`, a `cpuid`'s `"=b"`, a
    /// clobber) overwrites it, and GCC's answer -- the pointer is a pseudo
    /// register that simply lives elsewhere meanwhile -- is not available
    /// to a backend that fixed its home. The instruction returned here is
    /// emitted behind the output stores, on the path that falls out of the
    /// statement and on every `asm goto` edge.
    ///
    /// It is asked this early because whether the edges of an `asm goto`
    /// need blocks of their own depends on the answer; so the answer is a
    /// function of the constraints and the clobbers alone.
    fn begin_inline_asm(
        &mut self,
        _outputs: &[(String, Value, Option<String>)],
        _inputs: &[(String, Operand, Option<String>)],
        _clobbers: &[String],
    ) -> Option<String> {
        None
    }

    /// Check whether a constant value fits the immediate constraint range for a given
    /// constraint string. Backends can override this to provide architecture-specific
    /// immediate ranges. The default implementation uses x86 semantics.
    ///
    /// For example, on RISC-V the 'K' constraint means a 5-bit unsigned CSR immediate
    /// (0-31), while on x86 it means 0-255. Without this override, the shared framework
    /// would incorrectly promote values like 128 to immediates on RISC-V.
    fn constant_fits_immediate(&self, constraint: &str, value: i64) -> bool {
        constant_fits_immediate_constraint(constraint, value)
    }
}

/// Check whether a constraint string contains an immediate alternative character.
/// Used by both IR lowering (to decide whether to try constant evaluation) and
/// the shared inline asm framework (to promote GpReg operands to Immediate when
/// the input is a compile-time constant).
///
/// This covers the architecture-neutral immediate constraint letters ('I', 'i', 'n')
/// and the RISC-V 'K' constraint (5-bit unsigned CSR immediate, used in "rK" for
/// csrw/csrs/csrc instructions). Without recognizing 'K' here, the IR lowering
/// won't attempt constant evaluation for "rK" constraints, causing values like 0
/// to be materialized through stack spills instead of as bare immediates.
/// Other architecture-specific immediate letters (e.g., x86 'N', 'e') are handled
/// separately by each backend's `classify_constraint`.
pub fn constraint_has_immediate_alt(constraint: &str) -> bool {
    let stripped = constraint.trim_start_matches(['=', '+', '&', '%']);
    // Named tied operands ("[name]") don't have immediates
    if stripped.starts_with('[') && stripped.ends_with(']') {
        return false;
    }
    stripped
        .chars()
        .any(|c| matches!(c, 'I' | 'i' | 'n' | 'K' | 'Z'))
}

/// Check whether a constant value fits the immediate constraint range for a given
/// multi-alternative constraint string. For example, x86 "Ir" with value 602 should
/// NOT be promoted to immediate (602 > 31), but "Ir" with value 5 should (5 <= 31).
///
/// x86 immediate constraint ranges (from GCC docs):
///   'i' - any integer constant (always fits)
///   'n' - any integer constant (always fits, same as 'i' for our purposes)
///   'I' - 0..31 (for shift counts / bit positions)
///   'N' - 0..255 (unsigned byte)
///   'e' - -(2^31)..((2^31)-1) (signed 32-bit)
///   'K' - 0..0xFF (same as N for our purposes)
///   'M' - 0..3 (for lea scale)
///   'L' - 0xFF, 0xFFFF (mask constants)
///   'J' - 0..63 (x86-64 64-bit sign-extended immediate)
///   'O' - 0..127 (unsigned 7-bit)
///   'Z' - 0..0x7FFFFFFF (non-negative signed 32-bit)
///
/// If the constraint contains 'i' or 'n', any constant fits. Otherwise, the value
/// must fit the range of at least one uppercase immediate letter present.
pub fn constant_fits_immediate_constraint(constraint: &str, value: i64) -> bool {
    let stripped = constraint.trim_start_matches(['=', '+', '&', '%']);
    // If constraint has 'i' or 'n', any constant value is accepted
    if stripped.contains('i') || stripped.contains('n') {
        return true;
    }
    // Check each uppercase immediate letter to see if value fits its range
    for ch in stripped.chars() {
        let fits = match ch {
            'I' => (0..=31).contains(&value),
            'N' | 'K' => (0..=255).contains(&value),
            'e' | 'E' => (-(1i64 << 31)..=((1i64 << 31) - 1)).contains(&value),
            'M' => (0..=3).contains(&value),
            'J' => (0..=63).contains(&value),
            'Z' => (0..=0x7FFF_FFFF).contains(&value),
            'L' => value == 0xFF || value == 0xFFFF,
            'O' => (0..=127).contains(&value),
            'G' | 'H' => false, // floating-point immediate constraints, not integer
            _ => continue,      // not an immediate constraint letter
        };
        if fits {
            return true;
        }
    }
    false
}

/// Check whether a constraint string contains a memory alternative character.
/// Handles both single-character ("m") and multi-character constraints ("rm", "mq").
/// Also recognizes "Q" which is an AArch64-specific memory constraint meaning
/// "a memory address with a single base register" (used for atomic ops like ldaxr/stlxr).
pub fn constraint_has_memory_alt(constraint: &str) -> bool {
    let stripped = constraint.trim_start_matches(['=', '+', '&', '%']);
    // Named tied operands ("[name]") are not memory constraints
    if stripped.starts_with('[') && stripped.ends_with(']') {
        return false;
    }
    // 'g' means "general operand" (register, memory, or immediate) — includes memory
    stripped.chars().any(|c| c == 'm' || c == 'Q' || c == 'g')
}

/// Check whether a constraint is memory-only (has memory alternative but no register
/// alternative). For constraints like "rm", "qm", "g" that allow both register and
/// memory, returns false — the backend will prefer registers, so the IR lowering
/// should provide a value (not an address). Only pure "m"/"o"/"V"/"Q" constraints need
/// the address for memory operand formatting.
/// Note: "Q" is AArch64-specific meaning "single base register memory address" and is
/// always memory-only (no register alternative), used for atomic ops like ldaxr/stlxr.
/// The `is_arm` flag controls whether 'Q' is treated as a memory constraint:
/// - On AArch64: 'Q' = memory-only (single base register addressing)
/// - On x86/x86-64: 'Q' = legacy byte register (rax/rbx/rcx/rdx with %h form)
/// - On RISC-V: 'Q' is not a standard constraint
pub fn constraint_is_memory_only(constraint: &str, is_arm: bool) -> bool {
    let stripped = constraint.trim_start_matches(['=', '+', '&', '%']);
    // Named tied operands ("[name]") are never memory-only
    if stripped.starts_with('[') && stripped.ends_with(']') {
        return false;
    }
    // 'Q' is memory-only ONLY on AArch64; on x86 it's a register constraint.
    let has_mem = stripped
        .chars()
        .any(|c| matches!(c, 'm' | 'o' | 'V' | 'p') || (c == 'Q' && is_arm));
    if !has_mem {
        return false;
    }
    // Check for any register alternative (GP, FP, or specific register)
    let has_reg = stripped.chars().any(|c| {
        matches!(
            c,
            'r' | 'q' | 'R' | 'l' |           // GP register
        'g' |                              // general (reg + mem + imm)
        'x' | 'v' | 'Y' |                 // FP register
        'a' | 'b' | 'c' | 'd' | 'S' | 'D' // specific register
        )
    });
    // Also check for tied operand (digits) — those get a register
    let has_tied = stripped.chars().any(|c| c.is_ascii_digit());
    !has_reg && !has_tied
}

/// Check whether a constraint requires an address (lvalue) rather than a value (rvalue).
/// This covers both memory-only constraints (m, o, V, Q) and address constraints.
///
/// The `is_riscv` flag controls whether "A" is treated as an address constraint:
/// - On RISC-V, "A" means "address operand for AMO/LR/SC instructions" — the inline
///   asm template receives the address in a register, formatted as "(reg)".
/// - On x86, "A" means the accumulator register (rax/eax:edx), NOT an address.
///
/// This is used by the IR lowering to decide whether to call lower_lvalue() (getting
/// the address) or lower_expr() (loading the value) for inline asm input operands.
pub fn constraint_needs_address(constraint: &str, is_riscv: bool, is_arm: bool) -> bool {
    if constraint_is_memory_only(constraint, is_arm) {
        return true;
    }
    // RISC-V "A" constraint: address for AMO/LR/SC instructions
    if is_riscv {
        let stripped = constraint.trim_start_matches(['=', '+', '&', '%']);
        if stripped == "A" {
            return true;
        }
    }
    false
}

/// Normalize an inline-asm clobber or explicit register name to its bare register token.
///
/// GCC-style inline asm commonly accepts any of these spellings in clobber lists:
/// - `"rcx"`
/// - `"%rcx"`
/// - `"~{rcx}"`
/// - `"{rcx}"`
///
/// Internally, scratch allocation and callee-saved scanning operate on bare
/// register names (`rcx`, `r12`, `ebx`, ...). If `%`/`{}` wrappers are left in
/// place, the allocator can accidentally assign a supposedly-clobbered register
/// to an output or input operand. FFmpeg's CABAC inline asm uses `%rcx` clobbers
/// through `"%" FF_REG_c`, so this normalization is correctness-critical.
#[inline]
pub fn normalize_inline_asm_reg_name(name: &str) -> &str {
    let trimmed = name.trim();
    // `#` is GCC's other register prefix (`"#rax"` in a clobber list).
    let no_percent = trimmed.trim_start_matches(['%', '#']);
    if let Some(inner) = no_percent
        .strip_prefix("~{")
        .and_then(|s| s.strip_suffix('}'))
    {
        inner
    } else if let Some(inner) = no_percent
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
    {
        inner
    } else {
        no_percent
    }
}

/// Does `template` contain an unescaped `%=`? `%%=` is an escaped percent
/// followed by a literal `=`, not a unique-label request.
pub(crate) fn has_unique_label_marker(template: &str) -> bool {
    let b = template.as_bytes();
    let mut i = 0;
    while i + 1 < b.len() {
        if b[i] == b'%' {
            if b[i + 1] == b'%' {
                i += 2;
                continue;
            }
            if b[i + 1] == b'=' {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Replace every unescaped `%=` with `id`, leaving `%%` (and therefore `%%=`)
/// for the per-target substitutor to unescape.
///
/// Text is moved as `&str` slices, never as `byte as char`: the latter decodes
/// each UTF-8 continuation byte as Latin-1 and double-encodes every non-ASCII
/// comment in the template (an inline-asm template is text, not a byte
/// carrier). `find` only ever returns the offset of an ASCII `%`, so every
/// slice boundary is a character boundary by construction, and the run between
/// two markers is one `memcpy` rather than a push per byte.
pub(crate) fn expand_unique_labels(template: &str, id: u32) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(template.len() + 8);
    let mut rest = template;
    while let Some(pos) = rest.find('%') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        if let Some(tail) = after.strip_prefix('%') {
            out.push_str("%%");
            rest = tail;
        } else if let Some(tail) = after.strip_prefix('=') {
            // Writing into a String is infallible.
            let _ = write!(out, "{id}");
            rest = tail;
        } else {
            out.push('%');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Expand GCC assembler-dialect alternatives in an inline-assembly template
/// (the syntax GCC's `<cpuid.h>` uses for i686 CPUID detection).
///
/// The target must have more than one assembler dialect (`ASSEMBLER_DIALECT`
/// in `gcc/final.cc::output_asm_insn`, which only i386 defines) -- see
/// [`target_has_assembler_dialects`]. On AArch64/RISC-V `{`, `}` and `|` are
/// ordinary text, which is what makes `ld1 {v0.4s}, [%0]` work there.
///
/// Every template is expanded.  GCC expands the template of an *extended*
/// statement -- one with a colon, whether or not an operand, a clobber or a
/// label follows it (measured, 16.2: `asm("nop # {a|b}" : )` prints `nop #
/// a`) -- and prints the text of a basic one as written.  The parser hands a
/// basic statement on as the template that prints its text, braces escaped
/// (`common::asm_template`), so the kind is not asked here; it used to be
/// guessed from the operand lists, which kept the braces of an extended
/// statement that has none.
///
/// `{...}` keeps the first (AT&T) alternative and the braces disappear --
/// including the pipeless `{l}` of `mov{l}`, and including AVX-512
/// decorators, which is exactly why GCC documents `%{` / `%}` as the way to
/// write a literal brace. `%|` likewise yields a literal `|`.
///
/// `%%` is deliberately NOT collapsed here: the per-target operand substitutor
/// owns that, and doing it in both places would collapse twice.
///
/// GCC's `do_assembler_dialects` is a *flat* state machine, not a recursive one:
/// a `{` inside a group is a hard error ("nested assembly dialect alternatives")
/// and a group with no `}` is another ("unterminated assembly dialect
/// alternative"). This function owns no diagnostic channel, so for those two
/// malformed shapes it returns the template untouched and lets the assembler
/// report the problem instead of inventing text.
///
/// [`target_has_assembler_dialects`]: crate::common::types::target_has_assembler_dialects
pub fn expand_dialect_alternatives(template: &str) -> Cow<'_, str> {
    if !crate::common::types::target_has_assembler_dialects() {
        return Cow::Borrowed(template);
    }
    // Outside a group `}` and `|` are literal, so only an opener or one of the
    // three escapes can make this pass do anything. Most templates have none.
    if !template.contains('{')
        && !template.contains("%{")
        && !template.contains("%}")
        && !template.contains("%|")
    {
        return Cow::Borrowed(template);
    }

    // Every delimiter is ASCII and a UTF-8 continuation byte is never ASCII, so
    // scanning bytes and copying `&str` slices is correct and keeps multi-byte
    // text intact by construction. One buffer, one memcpy per run.
    let b = template.as_bytes();
    let mut out = String::with_capacity(template.len());
    let mut i = 0;
    let mut in_group = false;
    while i < b.len() {
        let c = b[i];
        if c == b'%' && i + 1 < b.len() {
            match b[i + 1] {
                escaped @ (b'{' | b'}' | b'|') => {
                    out.push(char::from(escaped));
                    i += 2;
                    continue;
                }
                b'%' => {
                    out.push_str("%%");
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        match c {
            b'{' => {
                if in_group {
                    return Cow::Borrowed(template);
                }
                in_group = true;
                i += 1;
            }
            b'}' => {
                if in_group {
                    in_group = false;
                } else {
                    out.push('}');
                }
                i += 1;
            }
            b'|' if in_group => {
                // The first alternative is already emitted; drop the rest.
                i += 1;
                let mut closed = false;
                while i < b.len() {
                    if b[i] == b'%' && i + 1 < b.len() {
                        i += 2;
                        continue;
                    }
                    if b[i] == b'}' {
                        closed = true;
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return Cow::Borrowed(template);
                }
                in_group = false;
            }
            _ => {
                let run_start = i;
                i += 1;
                while i < b.len() && !matches!(b[i], b'%' | b'{' | b'}' | b'|') {
                    i += 1;
                }
                out.push_str(&template[run_start..i]);
            }
        }
    }
    if in_group {
        return Cow::Borrowed(template);
    }
    Cow::Owned(out)
}

/// Shared inline assembly emission logic. All four backends call this from their
/// `emit_inline_asm` implementation, providing an `InlineAsmEmitter` to handle
/// arch-specific details.
pub fn emit_inline_asm_common(
    emitter: &mut dyn InlineAsmEmitter,
    template: &str,
    outputs: &[(String, Value, Option<String>)],
    inputs: &[(String, Operand, Option<String>)],
    clobbers: &[String],
    operand_types: &[IrType],
    goto_labels: &[(String, BlockId)],
    input_symbols: &[Option<String>],
    markers: Option<(&'static str, &'static str)>,
) {
    emit_inline_asm_common_impl(
        emitter,
        template,
        outputs,
        inputs,
        clobbers,
        operand_types,
        goto_labels,
        input_symbols,
        markers,
        &[],
    );
}

/// Whether a constraint writes its operand back (`=`, `=r`, `+r`, `=&m`, ...).
///
/// `+` implies both a read and a write, so it is an output for every purpose
/// that only asks "is this operand stored after the template?".
fn constraint_writes_operand(constraint: &str) -> bool {
    constraint.contains('=') || constraint.contains('+')
}

/// True when an inline asm template assembles to no instructions at all.
///
/// Only whitespace and statement separators count as empty. A comment, a label
/// or a directive keeps the template non-empty, so every conservative answer
/// elsewhere stays in force for anything that is not provably inert.
pub fn inline_asm_template_has_no_instructions(template: &str) -> bool {
    template.chars().all(|c| c.is_whitespace() || c == ';')
}

/// True when an inline asm can neither destroy nor stage a register: no goto
/// labels, a template that assembles to nothing after dialect expansion, and
/// every operand constraint memory-only (`m`/`o`/`V`, modifiers aside) or
/// immediate-only.
///
/// This is the single register-effect contract between liveness
/// (`instruction_is_call_point`) and the emitter: whenever it holds, the
/// emitter returns before staging anything, so liveness may keep values in
/// caller-saved registers across the statement. A register operand is staged
/// even under an empty template -- `asm("" : "+d"(y))` loads `y` into %rdx and
/// `asm("" : "=r"(x) : "0"(x))` (OPTIMIZER_HIDE_VAR) must deliver the tied
/// value -- so any other constraint, a register variable (`{rdx}`), a tie or a
/// mixed class like `rm`, keeps the statement a call point. The list is a
/// whitelist on purpose: a constraint this function does not recognise is
/// treated as a register.
pub fn inline_asm_is_register_inert<'a>(
    template: &str,
    constraints: impl IntoIterator<Item = &'a str>,
    has_goto_labels: bool,
) -> bool {
    fn memory_only(constraint: &str) -> bool {
        let class = constraint.trim_start_matches(['=', '+', '&', '%']);
        !class.is_empty() && class.chars().all(|c| matches!(c, 'm' | 'o' | 'V'))
    }
    // The emitter asks the same question of the same expansion, so liveness
    // and emission cannot disagree about whether the template is empty.
    !has_goto_labels
        && inline_asm_template_has_no_instructions(&expand_dialect_alternatives(template))
        && constraints
            .into_iter()
            .all(|c| memory_only(c) || constraint_is_immediate_only(c))
}

pub fn emit_inline_asm_common_impl(
    emitter: &mut dyn InlineAsmEmitter,
    template: &str,
    outputs: &[(String, Value, Option<String>)],
    inputs: &[(String, Operand, Option<String>)],
    clobbers: &[String],
    operand_types: &[IrType],
    goto_labels: &[(String, BlockId)],
    input_symbols: &[Option<String>],
    markers: Option<(&'static str, &'static str)>,
    seg_overrides: &[AddressSpace],
) {
    // The dialect expansion decides whether any instruction exists at all.
    let dialect_expanded = expand_dialect_alternatives(template);
    let template_is_empty = inline_asm_template_has_no_instructions(&dialect_expanded);

    emitter.reset_scratch_state();

    // An asm-goto branch bypasses the normal post-template output stores.
    // Give each possible target an out-of-line edge block when any output
    // still needs materializing. Branch-only condition outputs have a proven
    // empty store, so they keep the original direct target (and avoid an
    // unnecessary trampoline jump). Asms without outputs also retain their
    // direct labels, preserving static-branch/jump-table shapes.
    let has_materialized_outputs = outputs.iter().any(|(constraint, ptr, _)| {
        (constraint.contains('=') || constraint.contains('+'))
            && !emitter
                .asm_state()
                .asm_cc_branch_output_ptrs
                .contains(&ptr.0)
    });
    // The same holds for what the backend repairs behind the statement: a
    // branch out of the template would leave without it.
    let exit_repair = emitter.begin_inline_asm(outputs, inputs, clobbers);
    let mut emitted_goto_labels = goto_labels.to_vec();
    let mut asm_goto_trampolines = Vec::new();
    if (has_materialized_outputs || exit_repair.is_some()) && !goto_labels.is_empty() {
        emitted_goto_labels.clear();
        for (name, target) in goto_labels {
            let label = emitter.asm_state().fresh_synthetic_block_id();
            emitted_goto_labels.push((name.clone(), label));
            asm_goto_trampolines.push((label, *target));
        }
    }

    // Phase 1: Classify all operands and assign registers
    let (mut operands, input_tied_to) = classify_all_operands(emitter, outputs, inputs);
    // Pre-populate operand types early so assign_scratch_registers can use them
    // for register pair decisions on i686 (64-bit types need two 32-bit registers).
    for (i, ty) in operand_types.iter().enumerate() {
        if i < operands.len() {
            operands[i].operand_type = *ty;
        }
    }
    resolve_symbols_and_immediates(&mut operands, outputs, input_symbols);
    let specific_regs = collect_excluded_registers(&operands, clobbers);
    // Which operands the template prints through a byte view. Computed from the
    // dialect-expanded text, before any register is assigned, because `%b`/`%h`
    // are the only place that requirement is written down -- the constraint
    // string does not carry it.
    let views = operand_reg_views(&dialect_expanded, &operands);
    assign_scratch_registers(
        emitter,
        &mut operands,
        &input_tied_to,
        &specific_regs,
        outputs,
        inputs,
        &views,
    );
    // An empty template assembles to nothing, so it stages nothing either: no
    // operand address to resolve into a scratch register, no input to load, no
    // output to write back. That only holds when no operand names a REGISTER —
    // `asm("" : "=r"(x) : "0"(x))` (the kernel's OPTIMIZER_HIDE_VAR) still has
    // to deliver the tied value into the output register, because the source
    // relies on the output being a fresh location holding that value. Memory
    // and immediate operands name no register at all, so for those the whole
    // staging path is dead work: it reserved a scratch per memory operand and,
    // when the busy set left none free, spilled the address to a frame slot and
    // reloaded it after the block — a store/load pair in the loop body (see
    // `tests/regression/check_asm_barrier_no_spill.sh`).
    //
    // Liveness relies on this return: `inline_asm_is_register_inert` is the
    // condition under which it stops treating the statement as a call point,
    // so the emitter must stage nothing whenever that predicate holds (the
    // second disjunct makes the implication structural, not a property of
    // each target's constraint classifier).
    if template_is_empty
        && goto_labels.is_empty()
        && (operands
            .iter()
            .all(|op| matches!(op.kind, AsmOperandKind::Memory | AsmOperandKind::Immediate))
            || inline_asm_is_register_inert(
                template,
                outputs
                    .iter()
                    .map(|(c, ..)| c.as_str())
                    .chain(inputs.iter().map(|(c, ..)| c.as_str())),
                false,
            ))
    {
        return;
    }
    resolve_tied_and_types(&mut operands, &input_tied_to, outputs, operand_types);
    let (_, gcc_to_internal) = finalize_operands_and_build_gcc_map(
        emitter,
        &mut operands,
        outputs,
        inputs,
        &specific_regs,
        seg_overrides,
    );

    // Phase 2: Load input values into their assigned registers
    load_inputs(emitter, &operands, outputs, inputs);

    // Phase 3: Substitute operand references in template and emit.
    // Reuse the expansion already computed for the emptiness test and the
    // register views: recomputing it here scanned the template a second time
    // and, for any brace-carrying template, allocated a second identical
    // String.
    let expanded = dialect_expanded;
    // GCC's `%=` is a number unique to this instance of the asm statement in
    // the whole compilation, which is how a template defines a local label and
    // refers to it more than once. Expand it here, once, for every target: the
    // per-target substitutors only know about operands. The id comes from the
    // module-wide label counter, so it is deterministic and cannot collide with
    // another statement, another function, or an inlined copy of the same
    // statement (each emitted instance allocates its own). A template without
    // `%=` allocates nothing, so no other label's numbering moves.
    let expanded = if has_unique_label_marker(&expanded) {
        let id = emitter.asm_state().next_label_id();
        Cow::Owned(expand_unique_labels(&expanded, id))
    } else {
        expanded
    };
    let lines: Vec<&str> = expanded.split('\n').collect();
    let body_nonempty = !lines.iter().all(|l| l.trim().is_empty());
    // An empty template gets here only with a register operand staged: the
    // register-inert forms returned above.  With outputs, the write-back
    // consumes what was staged.  Without them no line reads the staged
    // registers, and the text peepholes deleted the staging -- and with it
    // the computation of the operand.  `asm volatile("" :: "r"(v))` is how
    // benchmark harnesses force a value to be computed (Google Benchmark's
    // `DoNotOptimize(const T&)` is `"" : : "r,m"(value) : "memory"`, Folly's
    // `doNotOptimizeAway` alike) and the kernel's `barrier_data()` hands a
    // pointer to "unknown code"; GCC and Clang never look inside a template
    // and always materialise it.  The provenance markers make the empty
    // region what any other asm is to the peepholes: an opaque reader of
    // every register.  Register outputs keep the unmarked form: the
    // kernel's `RELOC_HIDE`/`OPTIMIZER_HIDE_VAR` sit in per-CPU accessors,
    // and their staging moves coalesce away.
    let marks_region = body_nonempty || (outputs.is_empty() && !inputs.is_empty());
    if let Some((open, _)) = markers {
        if marks_region {
            emitter.asm_state().emit_fmt(format_args!("{}", open));
        }
    }
    for line in &lines {
        let line = line.trim().trim_start_matches('\t').trim();
        if line.is_empty() {
            continue;
        }
        let resolved = emitter.substitute_template_line(
            line,
            &operands,
            &gcc_to_internal,
            operand_types,
            &emitted_goto_labels,
        );
        // GCC mnemonic-prefix modifiers (glibc math uses `%vstmxcsr`,
        // `%vldmxcsr`, `%vdivss %1, %d0` and `%xbegin`):
        //   `%v` prints `v` when the TU has AVX and nothing otherwise (i386
        //        `print_operand` case 'v': "print VEX prefix if TARGET_AVX"),
        //        so one template yields `vdivss …` or `divss …`;
        //   `%x` prints nothing on x86 (it is the "print operand in
        //        V4SFmode" hint; a bare `%x` before a mnemonic is a no-op).
        // GAS rejects both spellings in the final .s ("junk after
        // expression").  `%x` is kept when it starts a register (%xmm0..);
        // no register name starts with `%v`.  The `%d` duplicate modifier
        // follows the same AVX switch (see x86_common::emit_operand_common).
        let stripped = if resolved.starts_with("%v") {
            if emitter.asm_vex_prefix_enabled() {
                resolved.replacen("%v", "v", 1)
            } else {
                resolved.replacen("%v", "", 1)
            }
        } else if resolved.starts_with("%x")
            && !resolved.starts_with("%xmm")
            && !resolved.starts_with("%ymm")
        {
            resolved.replacen("%x", "", 1)
        } else {
            resolved
        };
        // setcc instructions require an 8-bit destination register. GCC
        // substitutes the low-8 name for "=r" outputs (glibc's x87 compare
        // idioms: `fnstsw %ax; ...; sete %0` with "=r"); GAS 2.47 rejects a
        // 64-bit name (or, worse, EVEX-encodes it as APX `setzue`).
        let final_line = if is_setcc_line(&stripped) {
            to_8bit_setcc_dest(&stripped)
        } else {
            stripped
        };
        emitter
            .asm_state()
            .emit_fmt(format_args!("    {}", final_line));
    }
    if let Some((_, close)) = markers {
        if marks_region {
            emitter.asm_state().emit_fmt(format_args!("{}", close));
        }
    }

    // Phase 4: Store output register values back to their stack slots
    let all_output_regs: Vec<&str> = outputs
        .iter()
        .enumerate()
        .filter(|(_, (c, _, _))| c.contains('=') || c.contains('+'))
        .map(|(i, _)| operands[i].reg.as_str())
        .collect();
    for (i, (constraint, ptr, _)) in outputs.iter().enumerate() {
        if constraint.contains('=') || constraint.contains('+') {
            emitter.store_output_from_reg(&operands[i], ptr, constraint, &all_output_regs);
        }
    }
    if let Some(repair) = &exit_repair {
        emitter.asm_state().emit_fmt(format_args!("    {repair}"));
    }
    if !asm_goto_trampolines.is_empty() {
        let trampoline_outputs: Vec<_> = outputs
            .iter()
            .enumerate()
            .filter(|(_, (constraint, _, _))| constraint_writes_operand(constraint))
            .map(|(i, (constraint, ptr, _))| (operands[i].clone(), *ptr, constraint.clone()))
            .collect();
        let pending = &mut emitter.asm_state().pending_asm_goto_trampolines;
        pending.extend(asm_goto_trampolines.into_iter().map(|(label, target)| {
            crate::backend::state::PendingAsmGotoTrampoline {
                label,
                target,
                outputs: trampoline_outputs.clone(),
                exit_repair: exit_repair.clone(),
            }
        }));
    }
}

/// Phase 1a: Classify all output and input operands, returning the operand
/// vector and the input-tied-to mapping.
fn classify_all_operands(
    emitter: &mut dyn InlineAsmEmitter,
    outputs: &[(String, Value, Option<String>)],
    inputs: &[(String, Operand, Option<String>)],
) -> (Vec<AsmOperand>, Vec<Option<usize>>) {
    let total_operands = outputs.len() + inputs.len();
    let mut operands: Vec<AsmOperand> = Vec::with_capacity(total_operands);

    // Classify outputs
    for (constraint, ptr, name) in outputs {
        let kind = emitter.classify_constraint(constraint);
        let mut op = AsmOperand::new(kind, name.clone());
        op.constraint = constraint.clone();
        if let AsmOperandKind::Specific(ref reg) = op.kind {
            op.reg = reg.clone();
        }
        let val = Operand::Value(*ptr);
        emitter.setup_operand_metadata(&mut op, &val, true);
        operands.push(op);
    }

    // Track which inputs are tied (to avoid assigning scratch regs)
    let mut input_tied_to: Vec<Option<usize>> = Vec::with_capacity(inputs.len());

    // Classify inputs
    for (constraint, val, name) in inputs {
        // Handle named matching constraints: `[name]` ties this input to the
        // output declared with that name (GCC's matching-constraint syntax).
        // The shared grammar also accepts the measured suffix/repeated forms
        // (`[sum]r`, `[sum][sum]`, `[sum]r[sum]`); treating only the exact
        // `[name]` spelling as a tie let the suffix letters fall through the
        // target classifier and allocate an unrelated register.
        //
        // A named tie is Tied(idx) even when the output's own constraint is
        // something other than a plain register: the input inherits whatever
        // the output was allocated, which is exactly GCC's meaning.
        let named_tie = crate::common::asm_constraints::named_matching_names(constraint)
            .ok()
            .flatten()
            .and_then(|names| {
                names.iter().find_map(|tied_name| {
                    outputs
                        .iter()
                        .position(|(_, _, oname)| oname.as_deref() == Some(*tied_name))
                })
            });
        let kind = match named_tie {
            Some(idx) => AsmOperandKind::Tied(idx),
            // Unreferable or malformed name: keep a register kind so the back
            // end still produces *some* well-formed instruction; the parser
            // has already reported GCC's error, so no code is emitted.
            None => emitter.classify_constraint(constraint),
        };
        let mut op = AsmOperand::new(kind.clone(), name.clone());
        op.constraint = constraint.clone();
        if let AsmOperandKind::Specific(ref reg) = op.kind {
            op.reg = reg.clone();
        }
        if let AsmOperandKind::Tied(idx) = &kind {
            input_tied_to.push(Some(*idx));
        } else {
            input_tied_to.push(None);
        }
        emitter.setup_operand_metadata(&mut op, val, false);

        // For multi-alternative constraints (e.g., "Ir", "ri", "In") that were classified
        // as GpReg but have a constant input value, promote to Immediate so the value
        // is emitted as $value instead of loaded into a register. Only do this when
        // the constraint actually contains an immediate alternative character AND the
        // constant value fits the range of that immediate constraint.
        // A mask operand is never an immediate: `"k"` names the opmask file
        // and nothing else, so the value has to reach it through a register
        // (`kmovw %reg, %k`). `"k"` is not one of the immediate-alternative
        // letters, so `constant_fits_immediate` would refuse the promotion
        // anyway; this spells out the invariant the value kinds rest on.
        if matches!(op.kind, AsmOperandKind::GpReg | AsmOperandKind::QReg) {
            if let Operand::Const(c) = val {
                if let Some(v) = c.to_i64() {
                    if emitter.constant_fits_immediate(constraint, v) {
                        op.imm_value = Some(v);
                        op.kind = AsmOperandKind::Immediate;
                    }
                }
            }
        }

        // For pure immediate constraints ("i", "n", etc.) that were classified directly
        // as Immediate by classify_constraint, populate imm_value from the constant
        // operand. Without this, the imm_value stays None and gets replaced with 0
        // in resolve_symbols_and_immediates, causing incorrect assembly output
        // (e.g., `bic x9, x10, 0` instead of `bic x9, x10, 36028797018963968`).
        if matches!(op.kind, AsmOperandKind::Immediate) && op.imm_value.is_none() {
            if let Operand::Const(c) = val {
                if let Some(v) = c.to_i64() {
                    op.imm_value = Some(v);
                }
            }
        }

        // For pure immediate-only constraints ("i", "n", etc.) that are still GpReg/QReg
        // because the operand is a Value (not a Const), retain the historical
        // placeholder for internal template paths. It is NOT a valid emitted
        // value: an address-taken always_inline body is a real callable
        // definition, not disposable DCE input. The driver therefore rejects
        // every surviving unresolved immediate before this backend is entered.
        // Without the placeholder, targets would load the value into a
        // register and substitute its name into data directives.
        if matches!(op.kind, AsmOperandKind::GpReg | AsmOperandKind::QReg)
            && matches!(val, Operand::Value(_))
            && constraint_is_immediate_only(constraint)
        {
            op.imm_value = Some(0);
            op.kind = AsmOperandKind::Immediate;
        }

        operands.push(op);
    }

    (operands, input_tied_to)
}

/// Phase 1b: Resolve input symbol names and handle unresolved immediates.
fn resolve_symbols_and_immediates(
    operands: &mut [AsmOperand],
    outputs: &[(String, Value, Option<String>)],
    input_symbols: &[Option<String>],
) {
    let num_outputs = outputs.len();

    // Populate symbol names for input operands from input_symbols.
    for (i, sym) in input_symbols.iter().enumerate() {
        let op_idx = num_outputs + i;
        if op_idx < operands.len() {
            if let Some(s) = sym {
                operands[op_idx].imm_symbol = Some(s.clone());
                // Promote to Immediate so the symbol is emitted directly
                if matches!(
                    operands[op_idx].kind,
                    AsmOperandKind::GpReg | AsmOperandKind::QReg
                ) {
                    operands[op_idx].kind = AsmOperandKind::Immediate;
                }
            }
        }
    }

    // For "+" read-write constraints, copy imm_symbol from synthetic inputs to outputs
    {
        let mut plus_idx = 0;
        for (i, (constraint, _, _)) in outputs.iter().enumerate() {
            if constraint.contains('+') {
                let plus_input_idx = num_outputs + plus_idx;
                if plus_input_idx < operands.len() {
                    if let Some(ref sym) = operands[plus_input_idx].imm_symbol.clone() {
                        operands[i].imm_symbol = Some(sym.clone());
                    }
                }
                plus_idx += 1;
            }
        }
    }

    // For Immediate operands that have neither an imm_value nor an imm_symbol,
    // resolve to either a placeholder $0 or fall back to GpReg.
    for op in operands.iter_mut() {
        if matches!(op.kind, AsmOperandKind::Immediate)
            && op.imm_value.is_none()
            && op.imm_symbol.is_none()
        {
            if constraint_is_immediate_only(&op.constraint) {
                op.imm_value = Some(0);
            } else {
                op.kind = AsmOperandKind::GpReg;
            }
        }
    }
}

fn x86_32bit_alias_of_64bit(canonical_64: &str) -> Option<&'static str> {
    match canonical_64 {
        "rax" => Some("eax"),
        "rbx" => Some("ebx"),
        "rcx" => Some("ecx"),
        "rdx" => Some("edx"),
        "rsi" => Some("esi"),
        "rdi" => Some("edi"),
        _ => None,
    }
}

/// Phase 1c: Collect registers excluded from scratch allocation (specific-register
/// constraints and clobber registers).
fn collect_excluded_registers(operands: &[AsmOperand], clobbers: &[String]) -> Vec<String> {
    let mut specific_regs: Vec<String> = Vec::new();
    for op in operands {
        if matches!(op.kind, AsmOperandKind::Specific(_)) {
            for r in [&op.reg, &op.reg_hi] {
                if !r.is_empty() && !specific_regs.iter().any(|s| s == r) {
                    specific_regs.push(r.clone());
                }
                if let Some(canonical) = x86_normalize_reg_to_64bit(r) {
                    if !specific_regs.iter().any(|s| s == canonical.as_ref()) {
                        specific_regs.push(canonical.clone().into_owned());
                    }
                    if let Some(alias32) = x86_32bit_alias_of_64bit(&canonical) {
                        if !specific_regs.iter().any(|s| s == alias32) {
                            specific_regs.push(alias32.to_string());
                        }
                    }
                }
            }
        }
    }

    for clobber in clobbers {
        let clobber = normalize_inline_asm_reg_name(clobber);
        if clobber == "cc" || clobber == "memory" {
            continue;
        }
        if !specific_regs.iter().any(|r| r == clobber) {
            specific_regs.push(clobber.to_string());
        }
        // ARM64: wN and xN are the same physical register
        if let Some(suffix) = clobber.strip_prefix('w') {
            if suffix.chars().all(|c| c.is_ascii_digit()) {
                specific_regs.push(format!("x{}", suffix));
            }
        } else if let Some(suffix) = clobber.strip_prefix('x') {
            if suffix.chars().all(|c| c.is_ascii_digit()) {
                specific_regs.push(format!("w{}", suffix));
            }
        } else if let Some(suffix) = clobber.strip_prefix('r') {
            // GCC treats r0-r30 as aliases for x0-x30 on AArch64.
            if suffix.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(n) = suffix.parse::<u32>() {
                    if n <= 30 {
                        specific_regs.push(format!("x{}", n));
                        specific_regs.push(format!("w{}", n));
                    }
                }
            }
        }
        // ARM64: v/d/s/q registers are all views of the same physical FP/SIMD register.
        // Add all aliases so scratch allocation avoids conflicts.
        let fp_suffix = clobber
            .strip_prefix('v')
            .or_else(|| clobber.strip_prefix('d'))
            .or_else(|| clobber.strip_prefix('s'))
            .or_else(|| clobber.strip_prefix('q'));
        if let Some(suffix) = fp_suffix {
            if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
                for prefix in &["v", "d", "s", "q"] {
                    let alias = format!("{}{}", prefix, suffix);
                    if !specific_regs.contains(&alias) {
                        specific_regs.push(alias);
                    }
                }
            }
        }
        // x86-64 / i686: normalize sub-register names to 64-bit and 32-bit canonical forms
        if let Some(canonical) = x86_normalize_reg_to_64bit(clobber) {
            if let Some(alias32) = x86_32bit_alias_of_64bit(&canonical) {
                if !specific_regs.iter().any(|r| r == alias32) {
                    specific_regs.push(alias32.to_string());
                }
            }
            let canonical = canonical.into_owned();
            if canonical != clobber && !specific_regs.iter().any(|r| r == &canonical) {
                specific_regs.push(canonical);
            }
        }
    }

    specific_regs
}

/// Phase 1d: Assign scratch registers to operands that need them, with
/// memory fallback when registers are exhausted.
fn assign_scratch_registers(
    emitter: &mut dyn InlineAsmEmitter,
    operands: &mut [AsmOperand],
    input_tied_to: &[Option<usize>],
    specific_regs: &[String],
    outputs: &[(String, Value, Option<String>)],
    inputs: &[(String, Operand, Option<String>)],
    views: &[RegView],
) {
    let total_operands = outputs.len() + inputs.len();

    // Count synthetic "+" inputs. These are the first `num_plus` entries in the
    // inputs array, one per output that has a "+" constraint. They will be
    // overwritten by finalize_operands_and_build_gcc_map with the output's
    // register, so we must NOT allocate scratch registers for them (doing so
    // would waste the limited register pool).
    let num_plus = outputs.iter().filter(|(c, _, _)| c.contains('+')).count();

    // First pass: assign registers to output operands only.
    // Build a dynamic exclusion list that grows as registers are assigned,
    // so the wraparound fallback never reuses an already-assigned register.
    let mut output_excluded: Vec<String> = specific_regs.to_vec();
    for i in 0..outputs.len() {
        assign_one_scratch(
            emitter,
            operands,
            input_tied_to,
            &output_excluded,
            outputs,
            inputs,
            views,
            i,
            num_plus,
        );
        // Track the just-assigned register so it won't be reused by the
        // next output operand when the scratch pool wraps around.
        if !operands[i].reg.is_empty() {
            let reg = &operands[i].reg;
            if !output_excluded.contains(reg) {
                output_excluded.push(reg.clone());
            }
            if !operands[i].reg_hi.is_empty() {
                let reg_hi = &operands[i].reg_hi;
                if !output_excluded.contains(reg_hi) {
                    output_excluded.push(reg_hi.clone());
                }
            }
        }
    }

    // Collect registers assigned to early-clobber ("&") and read-write ("+")
    // outputs. Early-clobber means the output is written before all inputs are
    // consumed. Read-write ("+") means the register is pre-loaded with an input
    // value before the asm executes. In both cases, input operands must NOT
    // share a register with the output, or the input loading phase would
    // overwrite the pre-loaded value.
    let mut input_excluded: Vec<String> = specific_regs.to_vec();
    for i in 0..outputs.len() {
        if (outputs[i].0.contains('&') || outputs[i].0.contains('+')) && !operands[i].reg.is_empty()
        {
            let reg = &operands[i].reg;
            // Normalize to 64-bit canonical name for x86 (e.g., "ecx" -> "rcx")
            let canonical = x86_normalize_reg_to_64bit(reg)
                .map(|c| c.into_owned())
                .unwrap_or_else(|| reg.clone());
            if !input_excluded.contains(&canonical) {
                input_excluded.push(canonical);
            }
            // Also exclude the register name as-is in case it's already canonical
            // or a non-x86 target
            if !input_excluded.contains(reg) {
                input_excluded.push(reg.clone());
            }
            // Exclude high register of a register pair if present
            if !operands[i].reg_hi.is_empty() {
                let reg_hi = &operands[i].reg_hi;
                if !input_excluded.contains(reg_hi) {
                    input_excluded.push(reg_hi.clone());
                }
            }
        }
    }

    // Second pass: assign registers to non-synthetic input operands using the
    // extended exclusion list that includes early-clobber output registers.
    // Also track assigned registers to avoid reuse when the pool wraps around.
    for i in outputs.len()..total_operands {
        assign_one_scratch(
            emitter,
            operands,
            input_tied_to,
            &input_excluded,
            outputs,
            inputs,
            views,
            i,
            num_plus,
        );
        if !operands[i].reg.is_empty() {
            let reg = &operands[i].reg;
            if !input_excluded.contains(reg) {
                input_excluded.push(reg.clone());
            }
            if !operands[i].reg_hi.is_empty() {
                let reg_hi = &operands[i].reg_hi;
                if !input_excluded.contains(reg_hi) {
                    input_excluded.push(reg_hi.clone());
                }
            }
        }
    }
}

/// Helper: assign a scratch register to a single operand at index `i`.
fn assign_one_scratch(
    emitter: &mut dyn InlineAsmEmitter,
    operands: &mut [AsmOperand],
    input_tied_to: &[Option<usize>],
    excluded: &[String],
    outputs: &[(String, Value, Option<String>)],
    inputs: &[(String, Operand, Option<String>)],
    views: &[RegView],
    i: usize,
    num_plus: usize,
) {
    if !operands[i].reg.is_empty() {
        return;
    }
    if i < outputs.len() && matches!(operands[i].kind, AsmOperandKind::ConditionCode(_)) {
        let ptr = &outputs[i].1;
        let branch_only = emitter
            .asm_state()
            .asm_cc_branch_output_ptrs
            .contains(&ptr.0);
        if branch_only
            || emitter.can_store_condition_code_output_direct(ptr, operands[i].operand_type)
        {
            // Branch-only outputs have no observable store. Other byte flag
            // outputs can use setcc directly on their stack home. Neither case
            // needs a temporary GPR, leaving the pool available to operands.
            return;
        }
    }
    match &operands[i].kind {
        AsmOperandKind::Memory | AsmOperandKind::Immediate => {}
        AsmOperandKind::Tied(_) => {}
        AsmOperandKind::X87St0 => {
            operands[i].reg = "st(0)".to_string();
        }
        AsmOperandKind::X87St1 => {
            operands[i].reg = "st(1)".to_string();
        }
        kind => {
            if i >= outputs.len() {
                let input_idx = i - outputs.len();
                if input_tied_to[input_idx].is_some() {
                    return;
                }
                // Skip synthetic "+" inputs: they are the first `num_plus` entries
                // in the inputs array and will get their registers from the
                // corresponding output in finalize_operands_and_build_gcc_map.
                if input_idx < num_plus {
                    return;
                }
                if let Operand::Value(value) = &inputs[input_idx].1 {
                    if let Some(home) = emitter.home_reg_name(value.0) {
                        let compatible = match kind {
                            AsmOperandKind::GpReg => {
                                !home.starts_with("xmm") && !home.starts_with("st(")
                            }
                            AsmOperandKind::FpReg => home.starts_with("xmm"),
                            AsmOperandKind::QReg => {
                                matches!(home.as_str(), "rax" | "rcx" | "rdx" | "rbx")
                            }
                            // A general register home can never be the
                            // answer for a mask operand: the file is not
                            // addressable by a GP name, so the value has to
                            // be moved across with `kmov`.
                            AsmOperandKind::MaskReg => false,
                            _ => false,
                        };
                        let home_canonical = x86_normalize_reg_to_64bit(&home);
                        let conflicts = excluded.iter().any(|reg| {
                            reg == &home
                                || match (
                                    home_canonical.as_deref(),
                                    x86_normalize_reg_to_64bit(reg).as_deref(),
                                ) {
                                    (Some(a), Some(b)) => a == b,
                                    _ => false,
                                }
                        });
                        if compatible
                            && !conflicts
                            && emitter.home_reg_usable_for_view(
                                &home,
                                views[i],
                                operands[i].operand_type,
                            )
                        {
                            // An already-fresh home is a valid register input.
                            // Reuse it rather than copying the value to a
                            // second scratch register.
                            operands[i].reg = home;
                            return;
                        }
                    }
                }
            }
            let kind_clone = kind.clone();
            let reg = emitter.assign_scratch_reg_for_view(
                &kind_clone,
                operands[i].operand_type,
                views[i],
                excluded,
            );
            if reg.is_empty() && constraint_has_memory_alt(&operands[i].constraint) {
                if i < outputs.len() {
                    let val = Operand::Value(outputs[i].1);
                    emitter.setup_memory_fallback(&mut operands[i], &val);
                } else {
                    let input_idx = i - outputs.len();
                    let val = inputs[input_idx].1;
                    emitter.setup_memory_fallback(&mut operands[i], &val);
                }
                if !operands[i].mem_addr.is_empty() || operands[i].mem_offset != 0 {
                    operands[i].kind = AsmOperandKind::Memory;
                } else {
                    operands[i].reg = emitter.fallback_scratch_reg(&kind_clone);
                }
            } else {
                let assigned = if reg.is_empty() {
                    // A mask operand has no memory alternative and no second
                    // file to fall back to: `"k"` names exactly one register
                    // class, so a statement with more `k` operands than the
                    // file has registers cannot be given distinct ones.
                    // Substituting a register some other operand already
                    // holds is exactly the collision the mask class exists to
                    // remove (i686 used to print `%ecx` on both sides of a
                    // `kand`), so the extra operand is instead treated as
                    // memory: `setup_memory_fallback` addresses its own
                    // object, which is a valid `k` source at every width, and
                    // the template sees a memory operand where it asked for a
                    // register -- a build error out of the assembler rather
                    // than silent wrong code. The parser rejects such a
                    // statement first with GCC's "impossible constraints"
                    // wording, so a valid program never gets here.
                    if matches!(kind_clone, AsmOperandKind::MaskReg) {
                        let val = if i < outputs.len() {
                            Operand::Value(outputs[i].1)
                        } else {
                            inputs[i - outputs.len()].1
                        };
                        emitter.setup_memory_fallback(&mut operands[i], &val);
                        operands[i].kind = AsmOperandKind::Memory;
                        // The memory form needs no register of its own, so
                        // the assignment below is skipped for it.
                        String::new()
                    } else {
                        emitter.fallback_scratch_reg(&kind_clone)
                    }
                } else {
                    reg
                };
                operands[i].reg = assigned;
                // For 64-bit register pairs on 32-bit architectures (i686),
                // allocate a second GP register for the high 32 bits.
                if matches!(kind_clone, AsmOperandKind::GpReg)
                    && emitter.needs_register_pair(operands[i].operand_type)
                {
                    let mut pair_excluded = excluded.to_vec();
                    if !operands[i].reg.is_empty() && !pair_excluded.contains(&operands[i].reg) {
                        pair_excluded.push(operands[i].reg.clone());
                    }
                    let mut reg_hi = emitter.assign_scratch_reg(&kind_clone, &pair_excluded);
                    if reg_hi.is_empty() {
                        reg_hi = emitter.fallback_scratch_reg(&kind_clone);
                    }
                    operands[i].reg_hi = reg_hi;
                }
            }
        }
    }
}

/// Phase 1e: Resolve tied operands and populate operand types.
fn resolve_tied_and_types(
    operands: &mut [AsmOperand],
    input_tied_to: &[Option<usize>],
    outputs: &[(String, Value, Option<String>)],
    operand_types: &[IrType],
) {
    let total_operands = operands.len();
    for i in 0..total_operands {
        let tied_target = if let AsmOperandKind::Tied(tied_to) = operands[i].kind {
            Some(tied_to)
        } else if i >= outputs.len() {
            let input_idx = i - outputs.len();
            if operands[i].reg.is_empty() {
                input_tied_to[input_idx]
            } else {
                None
            }
        } else {
            None
        };
        if let Some(target) = tied_target {
            if target < operands.len() {
                let source = operands[target].clone();
                operands[i].copy_metadata_from(&source);
            }
        }
    }

    // Populate operand types
    for (i, ty) in operand_types.iter().enumerate() {
        if i < operands.len() {
            operands[i].operand_type = *ty;
        }
    }
}

/// Phase 1f: Resolve memory operands, handle "+" read-write constraints,
/// build GCC operand numbering, and apply segment prefixes.
fn finalize_operands_and_build_gcc_map(
    emitter: &mut dyn InlineAsmEmitter,
    operands: &mut [AsmOperand],
    outputs: &[(String, Value, Option<String>)],
    inputs: &[(String, Operand, Option<String>)],
    specific_regs: &[String],
    seg_overrides: &[AddressSpace],
) -> (usize, Vec<usize>) {
    let total_operands = outputs.len() + inputs.len();

    fn push_busy_reg(busy: &mut Vec<String>, reg: &str) {
        if reg.is_empty() {
            return;
        }
        if !busy.iter().any(|b| b == reg) {
            busy.push(reg.to_string());
        }
        if let Some(canonical) = x86_normalize_reg_to_64bit(reg) {
            if let Some(alias32) = x86_32bit_alias_of_64bit(&canonical) {
                if !busy.iter().any(|b| b == alias32) {
                    busy.push(alias32.to_string());
                }
            }
            if !busy.iter().any(|b| b == canonical.as_ref()) {
                busy.push(canonical.into_owned());
            }
        }
    }

    // Exclude every register already claimed by specific constraints, clobbers,
    // or operand scratch allocations (including `reg_hi` register pairs), and
    // dynamically append each scratch register allocated for `"m"` address staging
    // so multiple memory operands never overwrite one another's base registers.
    let mut busy_regs: Vec<String> = Vec::new();
    for r in specific_regs {
        push_busy_reg(&mut busy_regs, r);
    }
    for op in operands.iter() {
        push_busy_reg(&mut busy_regs, &op.reg);
        push_busy_reg(&mut busy_regs, &op.reg_hi);
    }
    // The operand registers are not the whole answer: an input whose value is
    // REGISTER-HOMED (no explicit constraint, a parameter, or a value forwarded
    // from the surrounding code) is loaded into that home by phase 2, so it is
    // not in `operands[].reg` yet.  Phase 1f materialises the memory-operand
    // ADDRESSES before phase 2 loads the inputs, so without the homes below the
    // address staging can land on top of a live input and destroy it before the
    // asm body runs.
    for (_, val, _) in inputs {
        if let Operand::Value(v) = val {
            if let Some(reg) = emitter.home_reg_name(v.0) {
                push_busy_reg(&mut busy_regs, &reg);
            }
        }
    }
    for (_, ptr, _) in outputs {
        if let Some(reg) = emitter.home_reg_name(ptr.0) {
            push_busy_reg(&mut busy_regs, &reg);
        }
    }

    // Resolve memory operand addresses for outputs
    for (i, (_, ptr, _)) in outputs.iter().enumerate() {
        if matches!(operands[i].kind, AsmOperandKind::Memory) {
            let val = Operand::Value(*ptr);
            if let Some(tmp_reg) =
                emitter.resolve_memory_operand(&mut operands[i], &val, &busy_regs)
            {
                push_busy_reg(&mut busy_regs, &tmp_reg);
            }
            debug_assert!(
                !operands[i].mem_addr.is_empty() || operands[i].mem_offset != 0,
                "inline asm output memory operand {i} left unresolved"
            );
        }
    }

    // Handle "+" read-write constraints: synthetic inputs share the output's register.
    let num_plus = outputs.iter().filter(|(c, _, _)| c.contains('+')).count();
    let mut plus_idx = 0;
    for (i, (constraint, _, _)) in outputs.iter().enumerate() {
        if constraint.contains('+') {
            let plus_input_idx = outputs.len() + plus_idx;
            if plus_input_idx < total_operands {
                let source = operands[i].clone();
                operands[plus_input_idx].copy_metadata_from(&source);
                operands[plus_input_idx].kind = source.kind;
                operands[plus_input_idx].operand_type = source.operand_type;
            }
            plus_idx += 1;
        }
    }

    // Build GCC operand number -> internal index mapping.
    let num_gcc_operands = outputs.len() + inputs.len();
    let mut gcc_to_internal: Vec<usize> = Vec::with_capacity(num_gcc_operands);
    gcc_to_internal.extend(0..outputs.len());
    gcc_to_internal.extend((num_plus..inputs.len()).map(|i| outputs.len() + i));
    for i in 0..num_plus {
        gcc_to_internal.push(outputs.len() + i);
    }

    // Resolve memory operand addresses for non-synthetic input operands
    for (i, (_, val, _)) in inputs.iter().enumerate() {
        if i < num_plus {
            continue;
        }
        let op_idx = outputs.len() + i;
        if matches!(operands[op_idx].kind, AsmOperandKind::Memory) {
            if let Some(tmp_reg) =
                emitter.resolve_memory_operand(&mut operands[op_idx], val, &busy_regs)
            {
                push_busy_reg(&mut busy_regs, &tmp_reg);
            }
            debug_assert!(
                !operands[op_idx].mem_addr.is_empty() || operands[op_idx].mem_offset != 0,
                "inline asm input memory operand {op_idx} left unresolved"
            );
        }
    }

    // Apply segment prefixes to memory operands (for __seg_gs/__seg_fs)
    if !seg_overrides.is_empty() {
        for (i, op) in operands.iter_mut().enumerate() {
            if i < seg_overrides.len() {
                match seg_overrides[i] {
                    AddressSpace::SegGs => op.seg_prefix = "%gs:".to_string(),
                    AddressSpace::SegFs => op.seg_prefix = "%fs:".to_string(),
                    AddressSpace::Default => {}
                }
            }
        }
    }

    (num_plus, gcc_to_internal)
}

/// Phase 2: Load input values into their assigned registers, handling
/// x87 FPU stack ordering (st(1) before st(0) due to LIFO semantics).
fn load_inputs(
    emitter: &mut dyn InlineAsmEmitter,
    operands: &[AsmOperand],
    outputs: &[(String, Value, Option<String>)],
    inputs: &[(String, Operand, Option<String>)],
) {
    // First pass: load non-x87 inputs
    for (i, (constraint, val, _)) in inputs.iter().enumerate() {
        let op_idx = outputs.len() + i;
        match &operands[op_idx].kind {
            AsmOperandKind::Memory | AsmOperandKind::Immediate => continue,
            AsmOperandKind::X87St0 | AsmOperandKind::X87St1 => continue,
            _ => {}
        }
        if operands[op_idx].reg.is_empty() {
            continue;
        }
        emitter.load_input_to_reg(&operands[op_idx], val, constraint, operands);
    }

    // x87 FPU stack inputs must be loaded in reverse stack order: st(1) first, then st(0),
    // because each fld pushes onto the stack (LIFO).
    let mut x87_inputs: Vec<(usize, usize)> = Vec::new();
    for (i, (_, _, _)) in inputs.iter().enumerate() {
        let op_idx = outputs.len() + i;
        match &operands[op_idx].kind {
            AsmOperandKind::X87St0 => x87_inputs.push((i, 0)),
            AsmOperandKind::X87St1 => x87_inputs.push((i, 1)),
            _ => {}
        }
    }
    let mut x87_rw_outputs: Vec<(usize, usize)> = Vec::new();
    for (i, (constraint, _, _)) in outputs.iter().enumerate() {
        if constraint.contains('+') {
            match &operands[i].kind {
                AsmOperandKind::X87St0 => x87_rw_outputs.push((i, 0)),
                AsmOperandKind::X87St1 => x87_rw_outputs.push((i, 1)),
                _ => {}
            }
        }
    }
    // Sort by stack position descending (st(1) loaded first, then st(0))
    x87_inputs.sort_by(|a, b| b.1.cmp(&a.1));
    x87_rw_outputs.sort_by(|a, b| b.1.cmp(&a.1));
    // Load x87 read-write outputs first (preload), then regular x87 inputs
    for (out_idx, _) in &x87_rw_outputs {
        emitter.preload_readwrite_output(&operands[*out_idx], &outputs[*out_idx].1);
    }
    for (inp_idx, _) in &x87_inputs {
        let op_idx = outputs.len() + inp_idx;
        emitter.load_input_to_reg(
            &operands[op_idx],
            &inputs[*inp_idx].1,
            &inputs[*inp_idx].0,
            operands,
        );
    }
}

/// Substitute `%l[name]` and `%lN` goto label references in an already-substituted line.
/// In GCC asm goto, `%l[name]` resolves to the assembly label for the C goto label `name`,
/// and `%lN` resolves to the label at index N (relative to the total number of
/// output+input operands, so label 0 is at GCC operand index = num_operands).
///
/// This is called as a post-processing step after regular operand substitution,
/// to handle any remaining `%l[...]` or `%l<digit>` patterns that weren't consumed.
pub fn substitute_goto_labels(
    line: &str,
    goto_labels: &[(String, BlockId)],
    num_operands: usize,
) -> String {
    if goto_labels.is_empty() {
        return line.to_string();
    }
    let mut result = String::new();
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '%' && i + 1 < chars.len() && chars[i + 1] == 'l' {
            // Check for %l[name] or %l<digit>
            if i + 2 < chars.len() && chars[i + 2] == '[' {
                // %l[name] - named goto label reference
                let mut j = i + 3;
                while j < chars.len() && chars[j] != ']' {
                    j += 1;
                }
                let name: String = chars[i + 3..j].iter().collect();
                if j < chars.len() {
                    j += 1;
                } // skip ]
                // Look up the label name
                if let Some((_, block_id)) = goto_labels.iter().find(|(n, _)| n == &name) {
                    result.push_str(&block_id.to_string());
                    i = j;
                    continue;
                }
                // Not found - emit as-is
                result.push(chars[i]);
                i += 1;
            } else if i + 2 < chars.len() && chars[i + 2].is_ascii_digit() {
                // %l<digit> - positional goto label reference
                // In GCC, %l0 refers to the first goto label (GCC numbers labels after operands)
                let mut j = i + 2;
                let mut num = 0usize;
                while j < chars.len() && chars[j].is_ascii_digit() {
                    num = num * 10 + (chars[j] as usize - '0' as usize);
                    j += 1;
                }
                // GCC numbers goto labels after all output+input operands.
                // %l<N> where N >= num_operands refers to label (N - num_operands).
                // If N < num_operands, this is not a valid label reference.
                let label_idx = num.wrapping_sub(num_operands);
                if label_idx < goto_labels.len() {
                    result.push_str(&goto_labels[label_idx].1.to_string());
                    i = j;
                    continue;
                }
                // Not found - emit as-is
                result.push(chars[i]);
                i += 1;
            } else {
                result.push(chars[i]);
                i += 1;
            }
        } else {
            result.push(chars[i]);
            i += 1;
        }
    }
    result
}

/// Normalize an x86 register name to its 64-bit canonical form.
///
/// x86 registers have multiple aliases for the same physical register
/// (e.g., al/ax/eax/rax all refer to RAX). Inline asm clobbers may use
/// any of these forms, but the scratch register allocator uses 64-bit names.
/// Returns `Some(canonical)` if the name is a recognized x86 register,
/// `None` otherwise (non-x86 clobbers, "cc", "memory", etc.).
pub(crate) fn x86_normalize_reg_to_64bit(name: &str) -> Option<Cow<'static, str>> {
    // Map of all sub-register names to their 64-bit parent.
    // Legacy 8-bit: al/ah/bl/bh/cl/ch/dl/dh
    // Legacy 8-bit (REX): sil/dil/spl/bpl
    // 16-bit: ax/bx/cx/dx/si/di/sp/bp
    // 32-bit: eax/ebx/ecx/edx/esi/edi/esp/ebp
    // 64-bit: rax/rbx/rcx/rdx/rsi/rdi/rsp/rbp (already canonical)
    // Extended: r8-r15, r8d-r15d, r8w-r15w, r8b-r15b
    match name {
        // RAX family
        "al" | "ah" | "ax" | "eax" | "rax" => Some(Cow::Borrowed("rax")),
        // RBX family
        "bl" | "bh" | "bx" | "ebx" | "rbx" => Some(Cow::Borrowed("rbx")),
        // RCX family
        "cl" | "ch" | "cx" | "ecx" | "rcx" => Some(Cow::Borrowed("rcx")),
        // RDX family
        "dl" | "dh" | "dx" | "edx" | "rdx" => Some(Cow::Borrowed("rdx")),
        // RSI family
        "sil" | "si" | "esi" | "rsi" => Some(Cow::Borrowed("rsi")),
        // RDI family
        "dil" | "di" | "edi" | "rdi" => Some(Cow::Borrowed("rdi")),
        // RSP family
        "spl" | "sp" | "esp" | "rsp" => Some(Cow::Borrowed("rsp")),
        // RBP family
        "bpl" | "bp" | "ebp" | "rbp" => Some(Cow::Borrowed("rbp")),
        _ => {
            // Extended registers: r8-r15 and their sub-register forms
            // r8d/r8w/r8b -> r8, r9d/r9w/r9b -> r9, etc.
            let s = name.strip_prefix('r')?;
            // Must start with a digit after 'r'
            if !s.starts_with(|c: char| c.is_ascii_digit()) {
                return None;
            }
            // Extract the number part
            let num_end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
            let num_str = &s[..num_end];
            let num: u32 = num_str.parse().ok()?;
            if (8..=15).contains(&num) {
                Some(Cow::Owned(format!("r{}", num)))
            } else {
                None
            }
        }
    }
}

/// Whether a (prefix-stripped) constraint names the AVX-512 mask file --
/// `"k"` or the `"Yk"` spelling -- rather than the general register file.
///
/// One predicate for all three x86 back ends and for the stack-layout
/// demand scan, so that "does this operand cost a general register?" has a
/// single answer. A mask operand is printed as `%k1`..`%k7`: it consumes no
/// GPR at all, which is why the scan must not charge it one, and why the
/// classifiers must not fall through to `GpReg`.
pub(crate) fn x86_mask_constraint(c: &str) -> bool {
    // A `#` starts a GCC constraint comment; its letters are ignored.
    let c = c.split('#').next().unwrap_or(c);
    c == "k" || c == "Yk" || (!c.is_empty() && c.chars().all(|ch| ch == 'k' || ch == 'Y'))
}

/// The IA-32 general register a name designates, by its 32-bit name: `bl`,
/// `bh`, `bx`, `ebx` and `rbx` are all `ebx`. `None` for anything else,
/// including the registers IA-32 does not have.
///
/// GCC takes every one of these spellings in a clobber list, in 32-bit code
/// too (`"rbx"` included: measured, GCC 16.2 `-m32`), and a backend that
/// knows only some of them keeps a live value in a register the statement
/// said it destroys. One table, so that the register allocator's exclusion,
/// the prologue's save list and the scratch pool cannot disagree.
pub(crate) fn x86_gpr32_of_name(name: &str) -> Option<&'static str> {
    let canonical = x86_normalize_reg_to_64bit(normalize_inline_asm_reg_name(name))?;
    match canonical.as_ref() {
        "rax" => Some("eax"),
        "rbx" => Some("ebx"),
        "rcx" => Some("ecx"),
        "rdx" => Some("edx"),
        "rsi" => Some("esi"),
        "rdi" => Some("edi"),
        "rbp" => Some("ebp"),
        "rsp" => Some("esp"),
        _ => None,
    }
}

/// Does the statement write the x86 frame pointer register: a clobber of it
/// in any spelling (`"rbp"`, `"ebp"`, `"bp"`, `"bpl"`), or an operand that a
/// register variable puts there (`{rbp}`)?
///
/// Such a function cannot address its frame through that register, and GCC
/// says so where it has to keep one ("bp cannot be used in 'asm' here").
pub(crate) fn x86_asm_takes_frame_pointer(
    outputs: &[(String, Value, Option<String>)],
    inputs: &[(String, Operand, Option<String>)],
    clobbers: &[String],
) -> bool {
    let is_bp = |name: &str| x86_gpr32_of_name(name) == Some("ebp");
    clobbers.iter().any(|clobber| is_bp(clobber))
        || outputs
            .iter()
            .map(|(constraint, ..)| constraint)
            .chain(inputs.iter().map(|(constraint, ..)| constraint))
            .any(|constraint| {
                let c = constraint.trim_start_matches(['=', '+', '&', '%']);
                c.starts_with('{') && c.ends_with('}') && is_bp(c)
            })
}

/// Split an operand's symbol (`sym`, `sym+8`, `sym-8`) into the symbol and
/// its signed addend (`""`, `"+8"`, `"-8"`).
pub(crate) fn split_symbol_addend(symbol: &str) -> (&str, &str) {
    match symbol
        .char_indices()
        .skip(1)
        .find(|&(_, ch)| ch == '+' || ch == '-')
    {
        Some((at, _)) => symbol.split_at(at),
        None => (symbol, ""),
    }
}

/// True if the (already-substituted) inline-asm line is a setcc instruction.
fn is_setcc_line(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("sete ")
        || t.starts_with("setne ")
        || t.starts_with("setl ")
        || t.starts_with("setle ")
        || t.starts_with("setg ")
        || t.starts_with("setge ")
        || t.starts_with("seta ")
        || t.starts_with("setae ")
        || t.starts_with("setb ")
        || t.starts_with("setbe ")
        || t.starts_with("sets ")
        || t.starts_with("setns ")
        || t.starts_with("seto ")
        || t.starts_with("setno ")
        || t.starts_with("setp ")
        || t.starts_with("setnp ")
}

/// Rewrite a setcc line's destination register to its 8-bit name
/// (rax→al, rcx→cl, ..., r8→r8b, ...), matching GCC's output for "=r"
/// constraints. setcc has exactly one register operand.
fn to_8bit_setcc_dest(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(pos) = rest.find('%') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        let name_len = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(after.len());
        let reg = &after[..name_len];
        let low8 = match reg {
            "rax" | "eax" | "ax" | "al" => "al",
            "rcx" | "ecx" | "cx" | "cl" => "cl",
            "rdx" | "edx" | "dx" | "dl" => "dl",
            "rbx" | "ebx" | "bx" | "bl" => "bl",
            "rsi" | "esi" | "si" | "sil" => "sil",
            "rdi" | "edi" | "di" | "dil" => "dil",
            "rbp" | "ebp" | "bp" | "bpl" => "bpl",
            "rsp" | "esp" | "sp" | "spl" => "spl",
            "r8" | "r8d" | "r8w" | "r8b" => "r8b",
            "r9" | "r9d" | "r9w" | "r9b" => "r9b",
            "r10" | "r10d" | "r10w" | "r10b" => "r10b",
            "r11" | "r11d" | "r11w" | "r11b" => "r11b",
            "r12" | "r12d" | "r12w" | "r12b" => "r12b",
            "r13" | "r13d" | "r13w" | "r13b" => "r13b",
            "r14" | "r14d" | "r14w" | "r14b" => "r14b",
            "r15" | "r15d" | "r15w" | "r15b" => "r15b",
            _ => reg,
        };
        out.push('%');
        out.push_str(low8);
        rest = &after[name_len..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod unique_label_tests {
    use super::{expand_unique_labels, has_unique_label_marker};

    #[test]
    fn detection_ignores_escaped_percents_and_other_modifiers() {
        for yes in [
            "%=",
            ".Lloop%=:",
            "jmp .Lloop%=",
            "%0 %= %1",
            "%%%%%=", // two escaped percents, then a real marker
            "caf\u{e9} %=",
        ] {
            assert!(has_unique_label_marker(yes), "should detect {yes:?}");
        }
        for no in [
            "",
            "%",
            "%%",
            "%%=",   // escaped percent then a literal '='
            "%%%%=", // still escaped
            "%0 %1 %[x]",
            "%k0 %q1",
            "movl %%eax, %0",
            "x = y",
            "=%%",
        ] {
            assert!(!has_unique_label_marker(no), "should not detect {no:?}");
        }
    }

    #[test]
    fn expansion_replaces_every_marker_with_the_same_id() {
        assert_eq!(
            expand_unique_labels(".La%=:\n\tjmp .La%=", 42),
            ".La42:\n\tjmp .La42"
        );
        assert_eq!(expand_unique_labels("nop", 7), "nop");
        assert_eq!(expand_unique_labels("%=", 0), "0");
        assert_eq!(expand_unique_labels("%=", u32::MAX), "4294967295");
    }

    #[test]
    fn escaped_percents_and_operands_survive_for_the_next_stage() {
        // `%%` must reach the per-target substitutor still escaped, and `%%=`
        // must end up a literal percent followed by '=' rather than an id.
        assert_eq!(expand_unique_labels("movl %%eax, %0", 9), "movl %%eax, %0");
        assert_eq!(expand_unique_labels("%%=", 9), "%%=");
        assert_eq!(expand_unique_labels("%%%%= %=", 9), "%%%%= 9");
        assert_eq!(expand_unique_labels("%k0 %q1 %[val]", 9), "%k0 %q1 %[val]");
    }

    #[test]
    fn multibyte_utf8_is_copied_unchanged() {
        let template = "# caf\u{e9} \u{20ac} \u{1f980}\n\t.Lx%=:";
        let out = expand_unique_labels(template, 1234);
        assert_eq!(out, "# caf\u{e9} \u{20ac} \u{1f980}\n\t.Lx1234:");
        // Byte-wise copying must not split a code point.
        assert_eq!(out.chars().count(), template.chars().count() + 2);
    }

    #[test]
    fn a_trailing_lone_percent_is_not_a_marker_and_is_preserved() {
        assert!(!has_unique_label_marker("nop %"));
        assert_eq!(expand_unique_labels("nop %", 3), "nop %");
    }

    #[test]
    fn detection_and_expansion_agree() {
        // The allocator only runs when detection fires, so a template the
        // expander would change must always be detected.
        for template in [
            "%=", "%%=", "%%%%=", "a%=b%=c", "%0", "%%", "", "%", "x%=y%%=z",
        ] {
            let changed = expand_unique_labels(template, 11) != template;
            assert_eq!(
                changed,
                has_unique_label_marker(template),
                "detection/expansion disagree on {template:?}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_asm_templates_are_recognised() {
        // The barrier forms: no template, no instruction.
        assert!(inline_asm_template_has_no_instructions(""));
        assert!(inline_asm_template_has_no_instructions("\n\t"));
        assert!(inline_asm_template_has_no_instructions(" \t ; \n "));
        // Anything the assembler would see keeps the conservative path.
        assert!(!inline_asm_template_has_no_instructions("nop"));
        assert!(!inline_asm_template_has_no_instructions("\n\tnop\n\t"));
        assert!(!inline_asm_template_has_no_instructions("# comment"));
        assert!(!inline_asm_template_has_no_instructions("1:"));
        assert!(!inline_asm_template_has_no_instructions(".p2align 4"));
    }

    #[test]
    fn normalize_inline_asm_reg_name_strips_gcc_adornments() {
        assert_eq!(normalize_inline_asm_reg_name("rcx"), "rcx");
        assert_eq!(normalize_inline_asm_reg_name("%rcx"), "rcx");
        assert_eq!(normalize_inline_asm_reg_name("~{rcx}"), "rcx");
        assert_eq!(normalize_inline_asm_reg_name(" {r12} "), "r12");
        assert_eq!(normalize_inline_asm_reg_name("#rax"), "rax");
    }

    #[test]
    fn collect_excluded_registers_treats_percent_prefixed_clobbers_as_real_regs() {
        let regs = collect_excluded_registers(&[], &["%rcx".to_string(), "memory".to_string()]);
        assert!(regs.iter().any(|r| r == "rcx"));
        assert!(!regs.iter().any(|r| r == "%rcx"));
    }

    #[test]
    fn resolve_tied_and_types_copies_the_named_outputs_register_home() {
        let mut output = AsmOperand::new(AsmOperandKind::Specific("rcx".to_string()), None);
        output.reg = "rcx".to_string();
        output.operand_type = IrType::I64;
        let mut input = AsmOperand::new(AsmOperandKind::Tied(0), None);
        input.constraint = "[sum]".to_string();
        let mut operands = vec![output, input];
        let outputs = vec![("=r".to_string(), Value(0), Some("sum".to_string()))];
        resolve_tied_and_types(
            &mut operands,
            &[Some(0)],
            &outputs,
            &[IrType::I64, IrType::I64],
        );
        assert!(matches!(operands[1].kind, AsmOperandKind::Specific(_)));
        assert_eq!(operands[1].reg, "rcx");
        assert_eq!(operands[1].operand_type, IrType::I64);
        assert_eq!(operands[1].constraint, "[sum]");
    }

    /// Build the operand list `operand_reg_views` needs: `names` holds one
    /// entry per operand, where the empty string means "unnamed".
    fn views_for(template: &str, names: &[&str]) -> Vec<RegView> {
        let operands: Vec<AsmOperand> = names
            .iter()
            .map(|name| {
                let name = if name.is_empty() {
                    None
                } else {
                    Some(name.to_string())
                };
                AsmOperand::new(AsmOperandKind::GpReg, name)
            })
            .collect();
        operand_reg_views(template, &operands)
    }

    #[test]
    fn reg_views_flag_the_byte_and_high_byte_modifiers() {
        let mv = views_for("movb %b0, %h1", &["", ""]);
        assert_eq!(mv, vec![RegView::Byte, RegView::HighByte]);
        // Unmodified, other-width and non-register modifiers impose nothing:
        // `%w`/`%k`/`%q` are same-register width names, `%c`/`%P`/`%a`/`%n`
        // print constants, and a bare `%0` is the natural width.
        assert_eq!(
            views_for("%0 %w1 %k2 %q3 %c4 %P5 %a6 %n7 %l8", &[""; 9]),
            vec![RegView::Full; 9]
        );
    }

    #[test]
    fn reg_views_ignore_literal_percent_signs() {
        // `%%al` is the text "al", not an operand reference to operand 0.
        assert_eq!(views_for("andb $1, %%al", &[""]), vec![RegView::Full]);
        assert_eq!(views_for("movb %b0, %%b1", &[""]), vec![RegView::Byte]);
    }

    #[test]
    fn reg_views_resolve_named_and_multi_digit_references() {
        assert_eq!(
            views_for("mov %b[byte_in], %0", &["", "byte_in"]),
            vec![RegView::Full, RegView::Byte]
        );
        // Operand 10 is printed by `%b10`; the digits are one index, not
        // operand 1 followed by a stray "0".
        assert_eq!(views_for("%b10", &[""; 11])[10], RegView::Byte);
        assert_eq!(views_for("%h0", &[""]), vec![RegView::HighByte]);
    }

    #[test]
    fn reg_views_take_the_strictest_use_of_an_operand() {
        // `%h` needs one of four legacy registers; `%b` is satisfied by all of
        // them, so a template that uses both must ask for the high byte.
        assert_eq!(views_for("%b0 %h0", &[""]), vec![RegView::HighByte]);
        assert_eq!(views_for("%h0 %b0", &[""]), vec![RegView::HighByte]);
    }

    #[test]
    fn reg_views_are_total_on_malformed_and_out_of_range_input() {
        // No panic and no invented restriction: the substitution pass is what
        // diagnoses these templates.
        assert_eq!(views_for("%b7", &[""]), vec![RegView::Full]);
        assert_eq!(views_for("%b[unterminated", &[""]), vec![RegView::Full]);
        assert_eq!(views_for("%b[unknown]", &[""]), vec![RegView::Full]);
        assert_eq!(views_for("%", &[""]), vec![RegView::Full]);
        assert_eq!(views_for("%b", &[""]), vec![RegView::Full]);
        let saturated = views_for("%b99999999999999999999999", &[""]);
        assert_eq!(saturated, vec![RegView::Full]);
    }

    #[test]
    fn copy_metadata_from_preserves_tied_operand_class_and_immediates() {
        let source = AsmOperand {
            kind: AsmOperandKind::Immediate,
            reg: "rcx".to_string(),
            reg_hi: String::new(),
            name: None,
            mem_addr: String::new(),
            mem_offset: 0,
            imm_value: Some(7),
            imm_symbol: Some("sym".to_string()),
            operand_type: IrType::I64,
            constraint: "i".to_string(),
            seg_prefix: "%gs:".to_string(),
        };
        let mut dest = AsmOperand::new(AsmOperandKind::Tied(0), None);
        dest.copy_metadata_from(&source);
        assert!(matches!(dest.kind, AsmOperandKind::Immediate));
        assert_eq!(dest.reg, "rcx");
        assert_eq!(dest.imm_value, Some(7));
        assert_eq!(dest.imm_symbol.as_deref(), Some("sym"));
        assert_eq!(dest.seg_prefix, "%gs:");
    }
}

#[cfg(test)]
mod register_name_tests {
    use super::*;

    /// GCC 16.2 takes each of these in a clobber list, in 32-bit code too
    /// (measured: `-m32` accepts `"rbx"` and `"sil"`), with or without `%`.
    #[test]
    fn every_spelling_of_a_general_register_is_that_register() {
        for (register, spellings) in [
            ("eax", &["al", "ah", "ax", "eax", "rax"][..]),
            ("ebx", &["bl", "bh", "bx", "ebx", "rbx"]),
            ("ecx", &["cl", "ch", "cx", "ecx", "rcx"]),
            ("edx", &["dl", "dh", "dx", "edx", "rdx"]),
            ("esi", &["sil", "si", "esi", "rsi"]),
            ("edi", &["dil", "di", "edi", "rdi"]),
            ("ebp", &["bpl", "bp", "ebp", "rbp"]),
            ("esp", &["spl", "sp", "esp", "rsp"]),
        ] {
            for spelling in spellings {
                for written in [
                    spelling.to_string(),
                    format!("%{spelling}"),
                    format!("{{{spelling}}}"),
                    format!(" {spelling} "),
                ] {
                    assert_eq!(x86_gpr32_of_name(&written), Some(register), "{written:?}");
                }
            }
        }
    }

    /// What IA-32 does not have, what is no general register, and what is a
    /// constraint letter and no name. Names are case sensitive, as in GCC
    /// ("unknown register name 'EBX' in 'asm'").
    #[test]
    fn other_names_are_no_ia32_general_register() {
        for name in [
            "r8", "r12d", "r15b", "xmm0", "st", "st(1)", "mm2", "k1", "cc", "memory", "flags",
            "EBX", "Ebx", "b", "S", "D", "a", "", "%", "{}", "ebxx", "eb",
        ] {
            assert_eq!(x86_gpr32_of_name(name), None, "{name:?}");
        }
    }

    #[test]
    fn a_symbol_splits_at_its_addend() {
        for (symbol, name, addend) in [
            ("counter", "counter", ""),
            ("counter+8", "counter", "+8"),
            ("counter-12", "counter", "-12"),
            ("_x.1+4", "_x.1", "+4"),
            ("a+0", "a", "+0"),
            ("", "", ""),
            // The first character is the name's, whatever it is.
            ("-x", "-x", ""),
        ] {
            assert_eq!(split_symbol_addend(symbol), (name, addend), "{symbol:?}");
        }
    }

    #[test]
    fn a_statement_takes_the_frame_pointer_by_clobber_or_register_variable() {
        fn takes(outputs: &[&str], inputs: &[&str], clobbers: &[&str]) -> bool {
            let outputs: Vec<_> = outputs
                .iter()
                .map(|c| (c.to_string(), Value(0), None))
                .collect();
            let inputs: Vec<_> = inputs
                .iter()
                .map(|c| {
                    (
                        c.to_string(),
                        Operand::Const(crate::ir::reexports::IrConst::I64(0)),
                        None,
                    )
                })
                .collect();
            let clobbers: Vec<String> = clobbers.iter().map(|c| c.to_string()).collect();
            x86_asm_takes_frame_pointer(&outputs, &inputs, &clobbers)
        }
        for clobber in ["rbp", "ebp", "bp", "bpl", "%rbp", "%ebp"] {
            assert!(takes(&[], &[], &[clobber]), "{clobber}");
        }
        assert!(takes(&["={rbp}"], &[], &[]));
        assert!(takes(&[], &["{ebp}"], &[]));
        assert!(takes(&["+{bp}"], &["r"], &["cc"]));
        // Letters are classes, not names: `b` is %ebx and `p` an address.
        assert!(!takes(&["=bp"], &["bp"], &[]));
        assert!(!takes(
            &["=r"],
            &["b", "m"],
            &["rbx", "cc", "memory", "rsp"]
        ));
        assert!(!takes(&[], &[], &[]));
    }
}

#[cfg(test)]
mod dialect_alternative_tests {
    use super::expand_dialect_alternatives;
    use crate::common::types::{set_target_elf_machine, target_elf_machine};

    /// Restore the ambient target even if an assertion unwinds: the machine id
    /// is a thread-local, but libtest may reuse a thread after a caught panic.
    struct TargetGuard(u16);
    impl TargetGuard {
        fn new(machine: u16) -> Self {
            let old = target_elf_machine();
            set_target_elf_machine(machine);
            Self(old)
        }
    }
    impl Drop for TargetGuard {
        fn drop(&mut self) {
            set_target_elf_machine(self.0);
        }
    }

    /// Outputs measured from `gcc-16 (GCC) 16.2.0`, x86-64, `-O2 -S`, default
    /// `-masm=att`, for extended asm. Not guessed: each row was emitted by GCC
    /// and read back out of the `#APP` region.
    #[test]
    fn gcc_16_2_measured_shapes() {
        let _g = TargetGuard::new(62);
        for (input, want) in [
            ("mov{l} %1, %0", "movl %1, %0"),
            ("xchg{l|} %1, %0", "xchgl %1, %0"),
            ("nop {solo}", "nop solo"),
            ("nop {a|b}", "nop a"),
            ("nop {|}", "nop "),
            ("nop %{lit%}", "nop {lit}"),
            ("# c {x|y} %0", "# c x %0"),
            ("vaddps {rn-sae}, %0", "vaddps rn-sae, %0"),
            ("ld1 {v0.4s}, [%0]", "ld1 v0.4s, [%0]"),
            ("{}", ""),
            ("no_braces", "no_braces"),
            ("pushf{l|d}", "pushfl"),
            ("a | b } c", "a | b } c"),
            ("%%{a|b}", "%%a"),
            ("%|", "|"),
            ("%{a%|b%}", "{a|b}"),
        ] {
            assert_eq!(
                expand_dialect_alternatives(input).as_ref(),
                want,
                "{input:?}"
            );
        }
    }

    /// GCC prints the text of a basic asm (no colon) as written: `nop {solo}`
    /// and `nop {a|b}` survive, while a colon alone turns them into `nop
    /// solo` / `nop a` (measured, 16.2).  The parser hands basic text on as
    /// the template that prints it, and this expansion gives the text back.
    #[test]
    fn basic_text_comes_back_as_written() {
        use crate::common::asm_template::basic_as_extended;
        let _g = TargetGuard::new(62);
        for text in [
            "nop {solo}",
            "nop {a|b}",
            "mov{l} %eax",
            "%{lit%}",
            "{unterminated",
            "a | b } c {",
            "vmovdqa32 %zmm0, %zmm1{%k1}{z}",
            "nop # %k1 %0 %% %= {a|b} %{",
        ] {
            let template = basic_as_extended(text);
            let printed = expand_dialect_alternatives(&template).replace("%%", "%");
            assert_eq!(printed, text, "{template:?}");
        }
    }

    /// `gcc/config/aarch64/aarch64.h` and `gcc/config/riscv/riscv.h` define no
    /// ASSEMBLER_DIALECT, so braces are literal there even for extended asm.
    /// Expanding them destroyed NEON register lists.
    #[test]
    fn single_dialect_targets_keep_braces_literal() {
        for machine in [183u16, 243, 40] {
            let _g = TargetGuard::new(machine);
            for input in ["ld1 {v0.4s}, [%0]", "nop {a|b}", "mov{l} %0", "%{lit%}"] {
                let out = expand_dialect_alternatives(input);
                assert!(matches!(out, std::borrow::Cow::Borrowed(_)), "{input:?}");
                assert_eq!(out.as_ref(), input);
            }
        }
        // i686 is the other dialect-carrying machine (EM_386).
        let _g = TargetGuard::new(3);
        assert_eq!(expand_dialect_alternatives("mov{l} %0").as_ref(), "movl %0");
    }

    /// GCC diagnoses nested and unterminated groups. This pass has no
    /// diagnostic channel, so it must hand the text to the assembler unchanged
    /// rather than fabricate a half-expanded template.
    #[test]
    fn malformed_groups_pass_through_untouched() {
        let _g = TargetGuard::new(62);
        for input in ["{a{b|c}|d}", "{unterminated", "{a|", "{a|b", "{", "x{a|b%"] {
            let out = expand_dialect_alternatives(input);
            assert!(matches!(out, std::borrow::Cow::Borrowed(_)), "{input:?}");
            assert_eq!(out.as_ref(), input);
        }
    }

    /// `%%` belongs to the per-target substitutor. Collapsing it here as well
    /// would turn `%%eax` into `%eax` before operand substitution ever runs.
    #[test]
    fn double_percent_is_left_for_the_substitutor() {
        let _g = TargetGuard::new(62);
        assert_eq!(
            expand_dialect_alternatives("mov{l} %%eax, %%ebx").as_ref(),
            "movl %%eax, %%ebx"
        );
        assert_eq!(expand_dialect_alternatives("%%=").as_ref(), "%%=");
    }

    #[test]
    fn multibyte_text_is_never_split() {
        let _g = TargetGuard::new(62);
        let text = "# caf\u{e9} \u{1f980} {att|intel} \u{20ac}";
        let out = expand_dialect_alternatives(text);
        assert_eq!(out.as_ref(), "# caf\u{e9} \u{1f980} att \u{20ac}");
        assert!(out.chars().all(|c| c != '\u{fffd}'));
        // A multi-byte character inside the dropped alternative must not be
        // sliced through either.
        let inner = "{\u{1f980}\u{20ac}|keep} tail";
        assert_eq!(
            expand_dialect_alternatives(inner).as_ref(),
            "\u{1f980}\u{20ac} tail"
        );
    }

    /// The pass only ever removes characters (`%{` -> `{`, braces dropped) or
    /// copies them, so the output can never exceed the input. That makes the
    /// single `with_capacity(template.len())` allocation exact: no growth, no
    /// reallocation, one buffer for the whole template.
    #[test]
    fn output_never_exceeds_the_input_so_capacity_is_exact() {
        let _g = TargetGuard::new(62);
        const ALPHABET: [&str; 10] = ["%", "{", "}", "|", "a", "\t", "%%", "%{", "%}", "\u{1f980}"];
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..5_000 {
            let len = (next() % 32) as usize;
            let mut text = String::new();
            for _ in 0..len {
                text.push_str(ALPHABET[(next() % ALPHABET.len() as u64) as usize]);
            }
            let out = expand_dialect_alternatives(&text);
            assert!(out.len() <= text.len(), "{text:?} -> {out:?}");
            if let std::borrow::Cow::Owned(ref buf) = out {
                assert_eq!(buf.capacity(), text.len(), "reallocated for {text:?}");
            }
        }
    }

    /// An escaped brace is data, not a group opener: `%{a|b%}` must survive
    /// whole, and the `|` inside it must not select an alternative.
    #[test]
    fn an_escaped_brace_does_not_open_a_group() {
        let _g = TargetGuard::new(62);
        assert_eq!(expand_dialect_alternatives("%{a|b%}").as_ref(), "{a|b}");
        assert_eq!(
            expand_dialect_alternatives("%{a|b%} {c|d}").as_ref(),
            "{a|b} c"
        );
        // A lone trailing percent and a percent before a multi-byte character
        // are copied, never sliced through.
        assert_eq!(expand_dialect_alternatives("nop %").as_ref(), "nop %");
        assert_eq!(
            expand_dialect_alternatives("%\u{1f980}{a|b}").as_ref(),
            "%\u{1f980}a"
        );
    }

    /// An independent, deliberately naive character-at-a-time transcription of
    /// GCC's `do_assembler_dialects` for dialect_number == 0, used only as a
    /// test oracle. Returns None for the shapes GCC diagnoses.
    fn reference(template: &str) -> Option<String> {
        let chars: Vec<char> = template.chars().collect();
        let mut out = String::new();
        let mut i = 0;
        let mut in_group = false;
        while i < chars.len() {
            let c = chars[i];
            if c == '%' && i + 1 < chars.len() {
                let n = chars[i + 1];
                if n == '{' || n == '}' || n == '|' {
                    out.push(n);
                    i += 2;
                    continue;
                }
                if n == '%' {
                    out.push_str("%%");
                    i += 2;
                    continue;
                }
            }
            if c == '{' {
                if in_group {
                    return None;
                }
                in_group = true;
                i += 1;
            } else if c == '}' {
                if !in_group {
                    out.push('}');
                }
                in_group = false;
                i += 1;
            } else if c == '|' && in_group {
                i += 1;
                let mut closed = false;
                while i < chars.len() {
                    if chars[i] == '%' && i + 1 < chars.len() {
                        i += 2;
                        continue;
                    }
                    if chars[i] == '}' {
                        closed = true;
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return None;
                }
                in_group = false;
            } else {
                out.push(c);
                i += 1;
            }
        }
        if in_group { None } else { Some(out) }
    }

    /// 40 000 deterministic cases over an alphabet that mixes every delimiter
    /// and escape with multi-byte code points. The production implementation
    /// scans bytes and copies slices; the oracle walks chars. Agreement is the
    /// proof that the fast version is also the correct one.
    #[test]
    fn matches_the_reference_state_machine() {
        let _g = TargetGuard::new(62);
        const ALPHABET: [&str; 14] = [
            "%",
            "{",
            "}",
            "|",
            "a",
            "0",
            " ",
            "\t",
            "\u{e9}",
            "\u{20ac}",
            "\u{1f980}",
            "%%",
            "%{",
            "%}",
        ];
        let mut state = 0x243F_6A88_85A3_08D3u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for case in 0..40_000 {
            let len = (next() % 25) as usize;
            let mut text = String::new();
            for _ in 0..len {
                text.push_str(ALPHABET[(next() % ALPHABET.len() as u64) as usize]);
            }
            let want = reference(&text).unwrap_or_else(|| text.clone());
            assert_eq!(
                expand_dialect_alternatives(&text).as_ref(),
                want,
                "case {case}: {text:?}"
            );
        }
    }
}
