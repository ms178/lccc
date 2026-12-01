//! i686 (32-bit x86) instruction encoder.
//!
//! Encodes parsed i686 instructions into machine code bytes.
//! Similar to the x86-64 encoder but without REX prefixes and with
//! 32-bit default operand size. Uses R_386_* relocation types.

mod core;
mod gp_integer;
mod registers;
mod sse;
mod system;
mod vex;
mod x87;

pub(crate) use registers::*;

pub(crate) use crate::backend::x86::assembler::encoder::strip_plt_suffix;

use crate::backend::x86::assembler::encoder::learned;
use crate::backend::x86::assembler::encoder::operand_class::{Code, Evex, evex_of};
use crate::backend::x86::assembler::encoder::{
    InstructionEncoder as X86InstructionEncoder, check_lock_prefixes, check_movext_register_sizes,
    debug_reg_num, gp_id, has_vector_prefix, implied_address, is_reg64,
    is_size_matched_accumulator, is_string_port, is_vex_xop_encoding, normalize_bare_label,
    op_decorated, port_behind_index, repeat_prefix, string_op_size, takes_no_data_size_prefix,
    vec_reg_id,
};
use crate::backend::x86::assembler::parser::*;

/// The byte of a prefix word in 32- and 16-bit code. The size words are
/// the byte whichever size they name; the REX words are 64-bit code's.
fn lone_prefix_byte(word: &str) -> Result<u8, String> {
    Ok(match word {
        "lock" => 0xF0,
        "repne" | "repnz" | "xacquire" => 0xF2,
        "rep" | "repe" | "repz" | "xrelease" => 0xF3,
        "es" => 0x26,
        "cs" => 0x2E,
        "ss" => 0x36,
        "ds" | "notrack" => 0x3E,
        "fs" => 0x64,
        "gs" => 0x65,
        "data16" | "data32" => 0x66,
        "addr16" | "addr32" => 0x67,
        _ => return Err(format!("`{word}' is only supported in 64-bit mode")),
    })
}

/// VEX scalar BMI rows whose 32-bit encodings are shared with long mode.
/// Explicit q spellings deliberately do not enter this path.
fn is_i686_bmi_mnemonic(stem: &str) -> bool {
    !stem.ends_with('q') && crate::backend::x86::assembler::encoder::is_bmi_vex_mnemonic(stem)
}

/// The memory operand of an explicit-operand string op, or `None` when the
/// operand is not memory (the register side of an accumulator spelling).
fn string_mem_of(op: &Operand) -> Option<&MemoryOperand> {
    match op {
        Operand::Memory(m) => Some(m),
        _ => None,
    }
}

/// Address-size class of a string-op memory operand: `Ok(Some(true))` is
/// the 16-bit class (bx/bp/si/di), `Ok(Some(false))` the 32-bit class,
/// `Ok(None)` a displacement-only operand with no addressing registers.
/// `Err(())` marks what GAS rejects outright: a 16-bit-class operand with
/// an index component (`movsb (%bx,%si),%es:(%di)` — "expected `(%edi)'")
/// and any operand mixing the two classes (`movsb (%si,%edi),…`).
/// A 32-bit-class index component is tolerated and ignored (2.47:
/// `movsb (%esi,%eax),%es:(%edi)` = a4).
fn i686_string_address_class(mem: &MemoryOperand) -> Result<Option<bool>, ()> {
    let slots = [&mem.base, &mem.index].into_iter().flatten();
    let mut class: Option<bool> = None;
    for slot in slots {
        let n = slot.name.to_ascii_lowercase();
        let is16 = matches!(n.as_str(), "bx" | "bp" | "si" | "di");
        let is32 = matches!(
            n.as_str(),
            "eax" | "ebx" | "ecx" | "edx" | "esi" | "edi" | "ebp" | "esp"
        );
        match (is16, is32) {
            (true, false) if class == Some(false) => return Err(()),
            (true, false) => class = Some(true),
            (false, true) if class == Some(true) => return Err(()),
            (false, true) => class = Some(false),
            _ => return Err(()),
        }
    }
    if class == Some(true) && mem.index.is_some() {
        return Err(());
    }
    Ok(class)
}

/// Validate one string-op ADDRESS operand's spelling (16-bit index /
/// mixed-class rejection). Port operands (`(%dx)`) are exempt — their
/// base register is checked separately.
fn i686_check_string_address_class(mem: &MemoryOperand) -> Result<(), String> {
    i686_string_address_class(mem)
        .map(|_| ())
        .map_err(|()| "operand type mismatch".to_string())
}

/// True for the FMA3 mnemonics that use the VEX 3-operand `0F38` encoding.
/// (Ported from the x86-64 encoder's registers.rs.)
fn is_fma3_vex(m: &str) -> bool {
    fma3_opcode(m).is_some()
}

/// Decode an FMA3 mnemonic into its `0F38` opcode and VEX.W bit.
/// The grid: base(op) + 0x10*(order/100 - 1) + is_scalar, prefix always 66.
fn fma3_opcode(m: &str) -> Option<(u8, u8)> {
    let rest = m
        .strip_prefix("vfm")
        .map(|r| (r, false))
        .or_else(|| m.strip_prefix("vfnm").map(|r| (r, true)))?;
    let (rest, negated) = rest;

    let (rest, ty) = rest.split_at_checked(rest.len().checked_sub(2)?)?;
    let (w, scalar) = match ty {
        "ps" => (0u8, false),
        "pd" => (1, false),
        "ss" => (0, true),
        "sd" => (1, true),
        _ => return None,
    };

    let (op, order) = rest.split_at_checked(rest.len().checked_sub(3)?)?;
    let order_step: u8 = match order {
        "132" => 0,
        "213" => 1,
        "231" => 2,
        _ => return None,
    };

    let base: u8 = match (op, negated) {
        ("add", false) => 0x98,
        ("sub", false) => 0x9A,
        ("add", true) => 0x9C,
        ("sub", true) => 0x9E,
        ("addsub", false) if !scalar => 0x96,
        ("subadd", false) if !scalar => 0x97,
        _ => return None,
    };

    Some((base + 0x10 * order_step + u8::from(scalar), w))
}

/// Split a label string like `"pa_tr_efer + 4"` or `"symbol-8"` into (symbol, addend).
/// Returns the original string with addend 0 if no offset is found.
///
/// GAS evaluates the whole expression around the symbol, so `sym+38+4` is
/// `sym+(38+4)` and `sym-4+2` is `sym+(-4+2)`.  The shared x86 relocation
/// grammar (the one the x86-64 encoder uses) decides first, so both encoders
/// agree with GAS by construction: `vminfo+31+4` -> (`vminfo`, 35) -- the
/// Linux -m16 boot code's 64-bit field copies (arch/x86/boot/video-vesa.c),
/// which used to produce an UNDEFINED symbol literally named `vminfo+31` --
/// and `ca+16+4` -> (`ca`, 20), `4+ca` -> (`ca`, 4), `ca+8-4` -> (`ca`, 4)
/// (i686 `-fno-pie` codegen emits `movl ca+16+4, %edx` for the high half of a
/// 64-bit global load; tests/regression/global_init_pointer_scalar_base_m32.c).
///
/// The scan below stays as the fallback for exactly what the shared grammar
/// declines on purpose: a symbol carrying a relocation modifier
/// (`x@indntpoff+4`).  Without it the base-less caller receives
/// (`x@indntpoff+4`, 0), its `rsplit_once('@')` sees the modifier
/// `indntpoff+4`, which is not a known one, and the object gets an R_386_32
/// against an undefined symbol of that literal name.  With it the caller
/// receives (`x@indntpoff`, 4) and splits the modifier off afterwards.
pub(super) fn split_label_offset(label: &str) -> (&str, i64) {
    if let Some(split) =
        crate::backend::x86::assembler::parser::split_relocation_symbol_addend(label)
    {
        return split;
    }
    // Scan for '+' or '-' that separates the symbol from the offset.
    // Skip the first character to avoid splitting on leading sign/dot.
    for (i, c) in label.char_indices().skip(1) {
        if c == '+' || c == '-' {
            let left = label[..i].trim();
            if left.is_empty() {
                continue;
            }
            // Extract the numeric part (including sign for '-')
            let num_str = if c == '+' {
                label[i + 1..].trim()
            } else {
                // Keep the '-' sign
                label[i..].trim()
            };
            if let Ok(offset) = num_str.parse::<i64>() {
                return (left, offset);
            }
        }
    }
    (label, 0)
}

/// Relocation entry for the linker to resolve.
#[derive(Debug, Clone)]
pub struct Relocation {
    /// Offset within the section where the relocation applies.
    pub offset: u64,
    /// Symbol name to resolve.
    pub symbol: String,
    /// Relocation type (ELF R_386_* constants).
    pub reloc_type: u32,
    /// Addend for the relocation (used in RELA; for REL format, embedded in instruction).
    pub addend: i64,
    /// For symbol difference expressions (A - B): the subtracted symbol.
    pub diff_symbol: Option<String>,
}

// ELF i386 relocation types
pub const R_386_32: u32 = 1;
pub const R_386_PC32: u32 = 2;
pub const R_386_GOT32: u32 = 3;
pub const R_386_PLT32: u32 = 4;
/// 1-byte absolute field (`addb $sym,%al` = 04 + R_386_8).
pub const R_386_8: u32 = 22;
/// 1-byte PC-relative field (`jecxz undef` = e3 ff + R_386_PC8).
pub const R_386_PC8: u32 = 23;
/// Relaxable 32-bit GOT offset (`movl sym@GOT(%reg), %reg` against a
/// PIC-compiled local symbol; binutils 2.47 `include/elf/i386.h`).  The
/// encoder does not select it yet, but the GOT-base symbol classifier is
/// written at the ABI-type level, so the constant is declared with the
/// rest of the family rather than spelled numerically in one consumer.
pub const R_386_GOT32X: u32 = 43;
/// 16-bit absolute (word16). Kernel realmode code stores 16-bit segment
/// values (`.word (to), real_mode_seg` in realmode.h LJMPW_RM); the kernel's
/// relocs tool distinguishes R_386_16-against-segment-symbol (legal, recorded
/// in relocs16) from R_386_32 (rejected as "Invalid absolute relocation").
pub const R_386_16: u32 = 20;
/// 16-bit PC-relative (rel16 branch fields in real-mode code).
pub const R_386_PC16: u32 = 21;
pub const R_386_GOTOFF: u32 = 9;
pub const R_386_GOTPC: u32 = 10;
// Measured against GAS, not recalled: `@NTPOFF` assembles to R_386_TLS_LE (17)
// and `@TPOFF` to R_386_TLS_LE_32 (34). This constant used to be 37, which is
// R_386_TLS_TPOFF32 -- a different type, so objects written by this assembler
// disagreed with the i686 linker's own table (linker/types.rs has 34) and with
// every other tool reading the file.
pub const R_386_TLS_LE: u32 = 17;
pub const R_386_TLS_LE_32: u32 = 34;
pub const R_386_TLS_IE: u32 = 15;
pub const R_386_TLS_GD: u32 = 18;
pub const R_386_TLS_LDM: u32 = 19;
pub const R_386_TLS_LDO_32: u32 = 32;
pub const R_386_TLS_GOTIE: u32 = 16;
/// `leal x@tlsdesc(%ebx), %eax`: GOT offset of the symbol's TLS descriptor
/// (GAS 2.47 `--32`: `8d 83` + R_386_TLS_GOTDESC on the disp32).
pub const R_386_TLS_GOTDESC: u32 = 39;
/// `call *x@tlscall(%eax)`: marks the descriptor call for linker relaxation.
/// It owns no field: GAS emits plain `ff 10` with the relocation on the
/// instruction's first byte.
pub const R_386_TLS_DESC_CALL: u32 = 40;
// There is no R_386_32S in the i386 ABI -- that is an x86-64 type. This constant
// held 38, which <elf.h> defines as R_386_SIZE32 (a symbol-size relocation), and
// the `@TPOFF` modifier was emitted as it: an i386 object asking for a TLS offset
// that every other linker reads as "the size of this symbol". Deleted rather than
// renumbered, because a name that does not exist in the ABI will be wrong again
// the moment somebody trusts it.

/// Instruction encoding context for i686.
pub struct InstructionEncoder {
    /// Output bytes.
    pub bytes: Vec<u8>,
    /// Relocations generated during encoding.
    pub relocations: Vec<Relocation>,
    /// Current offset within the section.
    pub offset: u64,
    /// Whether we are in .code16gcc mode (16-bit real mode with 32-bit instructions).
    /// Currently .code16gcc is handled at the assembly text level (prepended to asm output);
    /// this field is infrastructure for future per-instruction operand size overrides.
    #[allow(dead_code)]
    pub code16gcc: bool,
    /// True while assembling a `.code16` region (real mode).
    ///
    /// In 16-bit mode the DEFAULT operand and address size is 16, so the
    /// meaning of the 0x66/0x67 override prefixes is exactly inverted relative
    /// to 32-bit mode: a 16-bit operation needs NO prefix and a 32-bit
    /// operation needs 0x66. Addressing likewise switches to the 16-bit
    /// ModR/M table with disp16 and no SIB byte.
    pub code16: bool,
    /// Set by `encode_modrm_mem` when a `.code16` operand had to fall back to
    /// 32-bit addressing and therefore needs a 0x67 override.
    pub(super) pending_addr32: bool,
    /// Set by an encoder that chose an operand WIDTH for this instruction
    /// (i.e. one where 16- vs 32-bit operands are distinguishable). Only such
    /// instructions take part in the `.code16` operand-size inversion.
    pub(super) sized_op: bool,
    /// Per-instruction VEX selector, needed by local GP-touching VEX forms.
    vex_hint: Option<VexHint>,
    /// `.s` store/swap-direction request stripped from the mnemonic
    /// (same law as the x86-64 encoder: honored by the direction-bit
    /// reg-reg encoders, ignored where the direction is forced).
    pub(super) s_flip: bool,
    /// The `callw` spelling was used: the near call takes the 16-bit
    /// form (66 E8 rel16 / 66 FF /2) in every mode.
    pub(super) sized_op_callw: bool,
    /// The address-size word that names the other size than the code's was
    /// written: `addr16` in 32-bit code, `addr32` in 16-bit code (the word
    /// that names the code's own size is refused as redundant). It forces
    /// one 0x67 unless the body already emitted one (`addr16 mov
    /// %ax,(%bx,%si)' keeps the single 67 the 16-bit addressing itself
    /// produced), makes an address without a register as wide as the word
    /// says, and takes no register of the code's own address size.
    pub(super) explicit_addr: bool,
    /// The data-size word that names the other size than the code's was
    /// written: `data16` in 32-bit code, `data32` in 16-bit code. It forces
    /// one 0x66; a body that already carries 0x66 is a GAS error. The
    /// offset of a direct branch is as wide as the word says.
    pub(super) explicit_data: bool,
    /// `xacquire` or `xrelease` stands in front of the instruction under
    /// way.  The store of the accumulator to an absolute address then
    /// takes the ModRM form (`xrelease movl %eax, counter` = F3 89 05, GNU
    /// as 2.47): the one-byte-shorter `A2`/`A3` form is not an instruction
    /// the hint may stand in front of, and a processor without TSX would
    /// read `F3 A3` as a repeated store.
    pub(super) hle_word: bool,
    /// The instruction under way was written from a row learned from GNU
    /// as (the 64-bit encoder's `learned`): the row said which registers
    /// and which decorations it takes, and the checks that go by the
    /// opcode have nothing to add.
    learned_row: bool,
}

/// The part of the 64-bit encoder a delegated instruction is written by.
#[derive(Clone, Copy)]
enum SharedCore {
    /// Its arms.
    Arms,
    /// Its rows learned from GNU as, for code of this kind.
    Learned(Code),
}

impl crate::backend::x86::assembler::encoder::optimize::Atomic for InstructionEncoder {
    fn mark(&self) -> (usize, usize, u64) {
        (self.bytes.len(), self.relocations.len(), self.offset)
    }

    fn rewind(&mut self, (bytes, relocations, offset): (usize, usize, u64)) {
        self.bytes.truncate(bytes);
        self.relocations.truncate(relocations);
        self.offset = offset;
    }

    fn written(&mut self, instr: &Instruction) -> Result<(), String> {
        self.encode_as_written(instr)
    }
}

impl InstructionEncoder {
    pub fn new() -> Self {
        InstructionEncoder {
            bytes: Vec::new(),
            relocations: Vec::new(),
            offset: 0,
            code16gcc: false,
            code16: false,
            pending_addr32: false,
            sized_op: false,
            vex_hint: None,
            s_flip: false,
            sized_op_callw: false,
            explicit_addr: false,
            explicit_data: false,
            hle_word: false,
            learned_row: false,
        }
    }

    /// Encode one instruction atomically: as written, or as the cheaper
    /// instruction that has the same effect, for a statement that may be
    /// replaced (`Instruction::optimize`; see the 64-bit encoder's
    /// `optimize`). Not in 16-bit code, where every size prefix is the
    /// other way round and nothing the compiler writes is at stake.
    pub fn encode(&mut self, instr: &Instruction) -> Result<(), String> {
        self.encode_choosing(instr).map(|_| ())
    }

    /// [`Self::encode`], returning the instruction that replaced `instr`
    /// if one did.
    pub(crate) fn encode_choosing(
        &mut self,
        instr: &Instruction,
    ) -> Result<Option<Instruction>, String> {
        if self.code16 {
            return self.encode_as_written(instr).map(|()| None);
        }
        crate::backend::x86::assembler::encoder::optimize::encode(self, instr, false)
    }

    /// The kind of code under way.
    fn code(&self) -> Code {
        if self.code16 {
            Code::Bits16
        } else {
            Code::Bits32
        }
    }

    /// Encode one instruction atomically: callers may reuse this encoder
    /// after an error without exposing an emitted prefix, a stale relocation
    /// or a shifted location counter to the next instruction.
    ///
    /// A bare symbol in operand position is memory at the symbol's address
    /// (`incl counter`), except where it is where a branch goes.  The
    /// 64-bit encoder spells every one out as such before it looks at the
    /// instruction; here each instruction reads the bare symbol itself, and
    /// those that never learned to refused it: `xchgl %eax, counter`,
    /// `shll $1, counter`, `imull counter, %eax`, `sete counter`, `cmovel
    /// counter, %eax`, `bsfl counter, %eax`, `fldcw counter`, `movw %ds,
    /// counter`, `prefetcht0 counter`, `ldmxcsr counter` and twenty more
    /// were "unsupported operands" or "requires memory operand" at -m32 and
    /// assembled at -m64.  An instruction that is refused with a bare
    /// symbol is encoded with the symbol spelled out as the memory it is;
    /// the ones that read it themselves are as they were.
    fn encode_as_written(&mut self, instr: &Instruction) -> Result<(), String> {
        use crate::backend::x86::assembler::encoder::mnemonic_takes_label;
        let refused = match self.encode_atomically(instr) {
            Ok(()) => return Ok(()),
            Err(refused) => refused,
        };
        let bare_symbol = |op: &Operand| matches!(op, Operand::Label(s) if !s.starts_with('{'));
        if mnemonic_takes_label(&instr.mnemonic) || !instr.operands.iter().any(bare_symbol) {
            return Err(refused);
        }
        let mut spelled_out = instr.clone();
        spelled_out
            .operands
            .iter_mut()
            .for_each(normalize_bare_label);
        self.encode_atomically(&spelled_out).map_err(|_| refused)
    }

    /// [`Self::encode_as_written`] for the operands as they stand.
    fn encode_atomically(&mut self, instr: &Instruction) -> Result<(), String> {
        let bytes = self.bytes.len();
        let relocations = self.relocations.len();
        let offset = self.offset;
        let pending_addr32 = self.pending_addr32;
        let sized_op = self.sized_op;
        let vex_hint = self.vex_hint;
        let s_flip = self.s_flip;
        let sized_op_callw = self.sized_op_callw;
        // The encoders go by a register's number; what kind of register
        // the statement named is held against the encoding afterwards.
        self.learned_row = false;
        let result = self.encode_checked(instr).and_then(|()| {
            use crate::backend::x86::assembler::encoder::operand_class::check;
            if self.learned_row {
                return Ok(());
            }
            check(instr, self.bytes.get(bytes..).unwrap_or(&[]), self.code())
        });
        if result.is_ok() {
            self.relax_got32(bytes, relocations);
        }
        if result.is_err() {
            self.bytes.truncate(bytes);
            self.relocations.truncate(relocations);
            self.offset = offset;
            self.pending_addr32 = pending_addr32;
            self.sized_op = sized_op;
            self.vex_hint = vex_hint;
            self.s_flip = s_flip;
            self.sized_op_callw = sized_op_callw;
        }
        result
    }

    /// Read the prefix words in front of `instr`: write the bytes of the
    /// lock and repeat words, note the size words (`explicit_addr`,
    /// `explicit_data`), and return how many bytes were written and the
    /// byte of the segment a word names.
    fn write_prefix_words(&mut self, instr: &Instruction) -> Result<(usize, Option<u8>), String> {
        // Handle prefixes. Stacked HLE pairs (`lock xacquire addl ...`)
        // arrive in source order; F0 sinks past any F2/F3 byte so both
        // spellings emit the canonical F2/F3 F0 run (GAS 2.47).
        let mut pfx: Vec<u8> = Vec::new();
        self.explicit_addr = false;
        self.explicit_data = false;
        self.hle_word = false;
        let (mut has_lock, mut has_xacquire, mut has_xrelease) = (false, false, false);
        // The segment a prefix word names (`cs nop`, `es movsb`, and
        // `notrack`, which is `ds`'s byte). One to an instruction: GNU as
        // refuses `cs ds nop` and `notrack cs jmp *%eax`.
        let mut segment_word: Option<u8> = None;
        for prefix in &instr.prefixes {
            match prefix.as_str() {
                // A segment word is its byte in front of any instruction
                // (GNU as 2.47: `cs nop` = 2e 90, `es movsb` = 26 a4, `ss
                // mov %eax, (%ebp)` = 36 89 45 00, the default segment
                // written out). Real-mode code is full of them; they were
                // all "unknown prefix".
                word @ ("cs" | "ds" | "es" | "ss" | "fs" | "gs" | "notrack") => {
                    if word == "notrack" {
                        // `notrack` stands in front of an indirect near
                        // branch and of nothing else. GCC writes it in
                        // front of the jump through a switch table under
                        // `-fcf-protection`.
                        let indirect = matches!(instr.operands.as_slice(), [Operand::Indirect(_)])
                            && matches!(
                                instr.mnemonic.to_ascii_lowercase().as_str(),
                                "jmp" | "jmpl" | "jmpw" | "call" | "calll" | "callw"
                            );
                        if !indirect {
                            return Err(
                                "expecting indirect branch instruction after `notrack'".to_string()
                            );
                        }
                    }
                    if segment_word.is_some() {
                        return Err("same type of prefix used twice".to_string());
                    }
                    segment_word = Some(lone_prefix_byte(word)?);
                }
                "lock" => {
                    has_lock = true;
                    pfx.push(0xF0);
                }
                // A repeat prefix stands in front of a string instruction
                // and little else (`rep addl %eax, %ebx` was `F3 01 C3`,
                // `rep xcryptecb` had the `F3` twice).
                word @ ("rep" | "repz" | "repe") => {
                    if repeat_prefix(word, instr)? {
                        pfx.push(0xF3);
                    }
                }
                word @ ("repnz" | "repne") => {
                    if repeat_prefix(word, instr)? {
                        pfx.push(0xF2);
                    }
                }
                "xacquire" => {
                    has_xacquire = true;
                    pfx.push(0xF2);
                }
                "xrelease" => {
                    has_xrelease = true;
                    pfx.push(0xF3);
                }
                // GAS address-/operand-size override words. The word that
                // names the code's own size is refused ("redundant addr32
                // prefix" in 32-bit code, "redundant addr16 prefix" in
                // 16-bit code); the other one forces one 0x67 (`addr16
                // nop' = 67 90 in 32-bit code, `addr32 nop' = 67 90 in
                // 16-bit code) or one 0x66. In 16-bit code the words were
                // read as in 32-bit code: `addr32` and `data32` were
                // refused, which real-mode code is full of, and `data16
                // addw %ax, %bx` was `66 01 c3`, an `addl`. The legacy REX
                // words are 64-bit-only.
                word @ ("addr16" | "addr32") => {
                    if (word == "addr16") == self.code16 {
                        return Err(format!("redundant {word} prefix"));
                    }
                    if self.explicit_addr {
                        return Err("same type of prefix used twice".to_string());
                    }
                    self.explicit_addr = true;
                }
                word @ ("data16" | "data32") => {
                    if (word == "data16") == self.code16 {
                        return Err(format!("redundant {word} prefix"));
                    }
                    if self.explicit_data {
                        return Err("same type of prefix used twice".to_string());
                    }
                    self.explicit_data = true;
                }
                word if rex_prefix_word(word).is_some() => {
                    return Err(format!("`{word}' is only supported in 64-bit mode"));
                }
                _ => return Err(format!("unknown prefix: {}", prefix)),
            }
        }
        // `lock` and the HLE hints stand in front of a lockable
        // instruction on memory (`lock addl %eax, %ebx` was `F0 01 C3`,
        // which no processor runs).
        check_lock_prefixes(instr, has_lock, has_xacquire, has_xrelease)?;
        self.hle_word = has_xacquire || has_xrelease;
        pfx.sort_by_key(|&b| b == 0xF0);
        let body_prefix_count = pfx.len();
        for b in &pfx {
            self.bytes.push(*b);
        }
        // The address-size word is STRICT in GAS 2.47: a base or an index
        // of the other width is rejected outright (`addr16 mov
        // %eax,(%eax)' in 32-bit code and `addr32 movw %ax,(%bx)' in
        // 16-bit code -> "(%eax)' is not a valid base/index expression"),
        // even though the address would only differ by the 0x67. Bare
        // absolute displacements stay legal and take the word's width
        // (moffs16: `addr16 mov %eax,0x0898` = 67 a3 98 08).
        if self.explicit_addr {
            for op in &instr.operands {
                if let Some(mem) = op.memory() {
                    for slot in [&mem.base, &mem.index].into_iter().flatten() {
                        let sixteen = matches!(
                            slot.name.to_ascii_lowercase().as_str(),
                            "bx" | "bp" | "si" | "di"
                        );
                        // 16-bit registers under `addr16`, which is the
                        // word of 32-bit code; the others under `addr32`.
                        if sixteen == self.code16 {
                            return Err(format!(
                                "`(%{})' is not a valid base/index expression",
                                slot.name
                            ));
                        }
                    }
                }
            }
        }
        Ok((body_prefix_count, segment_word))
    }

    /// GAS's `-mrelax-relocations=yes` (the default) spelling of `@GOT`:
    /// R_386_GOT32X when the instruction is one a linker may rewrite once
    /// the symbol is known local — a 32-bit `mov` load (8B), `test` (85),
    /// a reg<-mem ALU op (03/0B/13/1B/23/2B/33/3B) or `call`/`jmp`/`push`
    /// (FF /2, /4, /6); R_386_GOT32 otherwise (stores, memory-destination
    /// ALU, `test $imm`, 16/8-bit and 0F-map forms, `lea`, immediates).
    /// Measured form by form against the pinned GAS 2.47 `--32` (tc-i386.c
    /// keys on the same opcode/ModR/M facts; GAS 2.44 still gave `push`
    /// R_386_GOT32, 2.47 matches ld 2.47's `push $x` conversion). Without it no linker relaxes a GOT load in
    /// an lccc-assembled object (GNU ld and lccc-ld: `movl $x, %r` in an
    /// executable, GNU ld `leal x@GOTOFF(%b), %r` in a PIE or DSO).
    fn relax_got32(&mut self, start: usize, reloc_start: usize) {
        if self.relocations.len() != reloc_start + 1
            || self.relocations[reloc_start].reloc_type != R_386_GOT32
        {
            return;
        }
        let mut i = start;
        while let Some(&b) = self.bytes.get(i) {
            match b {
                0xF0 | 0xF2 | 0xF3 | 0x2E | 0x36 | 0x3E | 0x26 | 0x64 | 0x65 => i += 1,
                0x66 | 0x67 => return,
                _ => break,
            }
        }
        let (Some(&op), Some(&modrm)) = (self.bytes.get(i), self.bytes.get(i + 1)) else {
            return;
        };
        let relaxable = matches!(
            op,
            0x8B | 0x85 | 0x03 | 0x0B | 0x13 | 0x1B | 0x23 | 0x2B | 0x33 | 0x3B
        ) || (op == 0xFF && matches!((modrm >> 3) & 7, 2 | 4 | 6));
        if relaxable && modrm >> 6 != 3 {
            self.relocations[reloc_start].reloc_type = R_386_GOT32X;
        }
    }

    fn encode_checked(&mut self, instr: &Instruction) -> Result<(), String> {
        // Shared x86-64 VEX/EVEX/XOP encoding cannot decide which register
        // *names* exist in this mode. Validate every data/base/index operand
        // before either the local or delegated path can alias r8d to eax or
        // encode a 64-bit-only extension bit in a 32-bit object. EVEX and
        // zmm0..7 remain legal in .code32 and .code16.
        for op in &instr.operands {
            validate_i686_operand_registers(op)?;
        }
        // TLS descriptor/IE protocols constrain the consuming opcode. A
        // vector instruction cannot stand in for their LEA/MOV/ADD sequence,
        // whether encoded locally (legacy SSE/MMX) or by the shared core.
        if instr.operands.iter().any(|op| {
            matches!(op, Operand::Memory(m) if matches!(m.displacement,
                Displacement::SymbolMod(..) | Displacement::SymbolModAddend(..)))
        }) && instr.operands.iter().any(|op| {
            matches!(op, Operand::Register(r) if vec_reg_id(&r.name).is_some()
                || matches!(r.name.as_str(), "mm0" | "mm1" | "mm2" | "mm3" | "mm4" | "mm5" | "mm6" | "mm7"
                    | "k0" | "k1" | "k2" | "k3" | "k4" | "k5" | "k6" | "k7"))
        }) {
            for op in &instr.operands {
                validate_i686_vector_memory_modifier(op)?;
            }
        }
        // APX modifiers are not supported in 32-bit mode even if the
        // instruction would otherwise have a legal VEX/EVEX row. GAS 2.47
        // rejects them before testing the selected vector encoding.
        if instr.nf {
            return Err("`{nf}' is only supported in 64-bit mode".to_string());
        }
        if instr.force_rex2 {
            return Err("`{rex2}' is only supported in 64-bit mode".to_string());
        }
        self.vex_hint = instr.vex_hint;
        let start_len = self.bytes.len();
        let reloc_base = self.relocations.len();

        let (body_prefix_count, segment_word) = self.write_prefix_words(instr)?;

        // String ops carry their ESI/EDI addressing in the OPERANDS but
        // emit no ModR/M, so `encode_modrm_mem`'s detection never runs for
        // them: flag any NON-DEFAULT address size exactly like the ModR/M
        // path would. In .code32 that is 16-bit addressing (`cmpsb
        // (%di),(%si)` = 67 a6); in .code16 it is INVERTED — the 32-bit
        // spellings are the override (`movsb (%esi),%es:(%edi)` = 67 a4)
        // while the 16-bit ones are the mode default (`movsb
        // (%bx),%es:(%di)` = a4, no prefix).
        {
            let stem = instr
                .mnemonic
                .to_ascii_lowercase()
                .trim_end_matches(".s")
                .trim_end_matches(['b', 'w', 'l', 'd', 'q'])
                .to_string();
            if matches!(
                stem.as_str(),
                "movs" | "cmps" | "lods" | "scas" | "stos" | "ins" | "outs" | "xlat"
            ) {
                for op in &instr.operands {
                    if let Operand::Memory(mem) = op {
                        for slot in [&mem.base, &mem.index].into_iter().flatten() {
                            let n = slot.name.to_ascii_lowercase();
                            let is16 = matches!(n.as_str(), "bx" | "bp" | "si" | "di");
                            let is32 = matches!(
                                n.as_str(),
                                "eax" | "ebx" | "ecx" | "edx" | "esi" | "edi" | "ebp" | "esp"
                            );
                            if (is16 && !self.code16) || (is32 && self.code16) {
                                self.pending_addr32 = true;
                            }
                        }
                    }
                }
            }
        }

        // A number that is one byte of the instruction, in the range GNU
        // as takes it in (`pextrw $256, %xmm1, %edx` extracted word 0).
        learned::check_number(&instr.mnemonic, &instr.operands, self.code())?;
        let mut result = self.encode_mnemonic(instr);
        // What the arms refuse may be a plain instruction of the shared
        // table: a spelling or a form no arm was written for.
        if let Err(refusal) = &result {
            let body = start_len + body_prefix_count;
            let unhandled = refusal.starts_with("unhandled i686 instruction");
            if let Some(from_table) = self.encode_from_table(instr, body, reloc_base, unhandled) {
                result = from_table;
            }
        }
        // `{evex}` asks for an EVEX encoding, and one this code has: APX's
        // are 64-bit code's. The arms that write VEX wrote VEX (`{evex}
        // vmovhlps` was `C5 ..`), and the 64-bit encoder behind them wrote
        // APX's (`{evex} crc32l %eax, %ebx` was `62 F4 ..`, which 32-bit
        // code does not decode).
        let lacks_evex = |encoder: &Self| {
            instr.force_evex
                && evex_of(&encoder.bytes[start_len + body_prefix_count..], false) != Evex::Vector
        };
        if result.is_ok() && lacks_evex(self) {
            result = Err(format!(
                "no EVEX encoding for `{}'",
                instr.mnemonic.to_ascii_lowercase().trim_end_matches(".s")
            ));
        }
        // Or an instruction GNU as was asked about: the rows the 64-bit
        // encoder has learned from it (`learned`) say which of them 32-bit
        // and 16-bit code have.
        if let (Err(refusal), true) = (&result, learned::stands_behind(&instr.prefixes)) {
            let name = instr.mnemonic.to_ascii_lowercase();
            if learned::knows(&name) {
                let unhandled = refusal.starts_with("unhandled");
                let body = start_len + body_prefix_count;
                let pending_addr32 = self.pending_addr32;
                self.bytes.truncate(body);
                self.relocations.truncate(reloc_base);
                let mut x64 = X86InstructionEncoder::new();
                let core = SharedCore::Learned(self.code());
                match self.encode_via_x64_encoder(instr, &mut x64, core) {
                    Ok(sized) => {
                        // 16-bit code inverts the operand-size prefix of
                        // an instruction that chose its operand size.
                        self.sized_op = sized;
                        self.learned_row = true;
                        result = Ok(());
                    }
                    Err(mismatch) => {
                        self.bytes.truncate(body);
                        self.relocations.truncate(reloc_base);
                        self.pending_addr32 = pending_addr32;
                        if unhandled {
                            result = Err(mismatch);
                        }
                    }
                }
            }
        }
        // Or a vector instruction: one on `%xmm`/`%mm` registers or on mask
        // registers reads the same in 32-bit and in 64-bit code, and the
        // 64-bit encoder knows the SSE, MMX and mask families whole where
        // the arms above know the forms the code generator writes. Its
        // encoding stands unless it needed a REX prefix, which 32-bit code
        // does not have (`cvtsi2sdq`, `pextrq`).
        if result.is_err() && shares_x64_vector_encoding(instr) {
            let body = start_len + body_prefix_count;
            let pending_addr32 = self.pending_addr32;
            self.bytes.truncate(body);
            self.relocations.truncate(reloc_base);
            match self.encode_via_x64(instr) {
                Ok(()) if !starts_with_rex(&self.bytes[body..]) && !lacks_evex(self) => {
                    result = Ok(());
                }
                _ => {
                    self.bytes.truncate(body);
                    self.relocations.truncate(reloc_base);
                    self.pending_addr32 = pending_addr32;
                }
            }
        }
        // The x86-64 encoder cannot provide the entire 32-bit wrapper:
        // prefix order, `.code16` and address-size splicing differ. Check
        // the emitted encoding and decorators HERE instead of asking the
        // x86-64 core to rewrite 32-bit addresses as 64-bit instructions.
        if result.is_ok()
            && self.vex_hint.is_some()
            && !is_vex_xop_encoding(&self.bytes[start_len..])
        {
            self.bytes.truncate(start_len);
            self.relocations.truncate(reloc_base);
            result = Err(format!(
                "no VEX/XOP encoding for `{}'",
                instr.mnemonic.to_ascii_lowercase().trim_end_matches(".s")
            ));
        }
        if result.is_ok() && !self.learned_row && instr.operands.iter().any(op_decorated) {
            result = X86InstructionEncoder::check_decorators(
                &self.bytes[start_len..],
                &instr.mnemonic,
                &instr.operands,
            );
        }

        // Canonical legacy-prefix order (GAS 2.47, byte-verified):
        // `lock xacquire adcw $100,(%ecx)` -> `66 f2 f0 83 11 64` — the
        // body's 0x66 size override comes FIRST, before the F2/F3/F0 run.
        // The run was pushed before the body (which then pushed 0x66 for
        // 16-bit operands), so hoist the body's leading 0x66/0x67 bytes in
        // front of the group-1 run, shifting body relocations. (The x86-64
        // wrapper instead splices group1 after the body; this wrapper
        // pre-pushes because .code16 inversion below rewrites the whole
        // run — same canonical result, different mechanism.)
        if result.is_ok() && body_prefix_count > 0 {
            let mut at = start_len + body_prefix_count;
            while at < self.bytes.len() && matches!(self.bytes[at], 0x66 | 0x67) {
                at += 1;
            }
            if at > start_len + body_prefix_count {
                let moved: Vec<u8> = self.bytes[start_len + body_prefix_count..at].to_vec();
                self.bytes.drain(start_len + body_prefix_count..at);
                for (i, b) in moved.iter().enumerate() {
                    self.bytes.insert(start_len + i, *b);
                }
                // The hoist permutes bytes WITHIN one instruction: total
                // length and every displacement/immediate offset are
                // unchanged, so relocation offsets need no adjustment.
            }
        }

        // ── Operand segment override, spliced ONCE at the single choke
        // point. ───────────────────────────────────────────────────────────
        //
        // The historical per-arm `emit_segment_prefix` calls left the same
        // open defect class as the 64-bit encoder (any arm that forgot the
        // call silently dropped the override). Emission now lives HERE:
        // after the body (so the x87 FWAIT byte 0x9B the body may have
        // pushed stays ahead of it, GAS: `9b 26 67 d9 7f 08`), spliced in
        // front of the 0x66/0x67 size overrides the body pushed, and after
        // the group-1 (lock/rep) run this function pushed before the body.
        // GNU as 2.44-verified positions:
        //   `mov %es:8(%bx), %ax` (.code32) -> 26 67 66 8b 47 08
        //   `fstcw %es:8(%bx)`    (.code32) -> 9b 26 67 d9 7f 08
        // The i686 default-segment rule (GAS-parity: SS default for
        // ebp/esp/bp-based forms, DS otherwise) drops redundant overrides
        // (`mov %ds:8(%eax),%ebx` -> 8b 58 08).
        //
        // The splice happens BEFORE the .code16/.code32-addr16 fixups below
        // so those passes see the complete legacy-prefix run and re-order
        // it as a whole.
        if result.is_ok() {
            self.splice_segment_overrides(instr, start_len, segment_word)?;
        }

        // `.code16`: invert the operand-size prefix.
        //
        // Every encoder below is written for 32-bit mode, where the default
        // operand size is 32 and a 16-bit operation is marked with 0x66. In
        // real mode the default is 16, so the SAME instruction needs the
        // opposite marking: 16-bit gets no prefix, 32-bit gets 0x66. Rewriting
        // it once here keeps the ~30 individual emit sites free of mode
        // knowledge and impossible to get individually wrong.
        //
        // The address-size prefix follows the same inversion and is added by
        // `encode_modrm_mem`, which falls back to the 32-bit ModR/M table when
        // an operand is not expressible in 16-bit form. GAS orders the pair as
        // 0x67 before 0x66 (verified against binutils 2.47:
        // `movl %eax,(%eax)` in .code16 assembles to `67 66 89 00`).
        if result.is_ok() {
            let addr32 = std::mem::take(&mut self.pending_addr32);
            if self.code16 {
                // The `addr32` word asks for the same one 0x67 a 32-bit
                // address does (`addr32 movw %ax, (%ebx)` = 67 89 03,
                // `addr32 nop` = 67 90).
                result = self.fixup_code16_prefixes(start_len, addr32 || self.explicit_addr);
            } else if addr32 {
                // `.code32` with a 16-bit addressing form: splice the 0x67
                // address-size override in after the group-1/segment prefix
                // run (GAS: `mov %es:8(%bx), %ax` assembles to
                // `26 67 66 8b 47 08`).
                result = self.fixup_code32_addr16_prefix(start_len);
            } else if self.explicit_addr {
                // The `addr16` prefix word on a body that encoded 32-bit
                // addressing (redundant-but-accepted spellings: GAS
                // `addr16 nop` = 67 90, `addr16 mov %eax,0x0898` =
                // 67 a3 98 08 via the moffs16 path). A body that already
                // produced its own 0x67 through pending_addr32 took the
                // branch above, so exactly one override is ever emitted
                // (`addr16 mov %ax,(%bx,%si)' = 67 66 89 00). A body whose
                // 0x67 is TEMPLATE-FORCED (the monitor/umonitor 16-bit
                // hint spellings push their own byte) makes the splice a
                // duplicate: GAS rejects the whole form with "same type of
                // prefix used twice" (`addr16 monitor %ax,%ecx,%edx`).
                result = self.fixup_code32_addr16_prefix(start_len);
            }
            if result.is_ok() && self.explicit_data {
                // The word stands in front of no VEX, EVEX or XOP encoding
                // and of no instruction on vector, `%mm` or mask registers
                // (`data16 vprotw` was `66 8F ..`).
                result = if takes_no_data_size_prefix(instr)
                    || has_vector_prefix(&self.bytes[start_len..], false)
                {
                    Err(format!(
                        "data size prefix invalid with `{}'",
                        instr.mnemonic.to_ascii_lowercase()
                    ))
                } else {
                    self.fixup_forced_data16(start_len)
                };
            }
        } else {
            self.pending_addr32 = false;
        }
        self.sized_op = false;

        // R_386_GOTPC addend finalization (GAS 2.47, byte-probed): the
        // field addend is USER_ADDEND + FIELD_OFFSET, so the linked value
        // is GOT + USER_ADDEND minus the INSTRUCTION start — exactly what
        // the `call 1f; 1: pop %reg' PIC prologue idiom needs. Bare uses:
        // `mov $_GLOBAL_OFFSET_TABLE_,%eax' = b8 01000000 (+1),
        // `lea _GLOBAL_OFFSET_TABLE_(%eax),%eax' = 8d 80 02000000 (+2),
        // moffs form = +1, `mov %fs:_GLOBAL_OFFSET_TABLE_(%eax),%eax` =
        // 64 8b 80 03000000 (+3). User addends ride on top (all
        // byte-probed field contents): `leal
        // _GLOBAL_OFFSET_TABLE_+4(%eax),%eax' = 8d 80 06000000 (+4 +2),
        // `leal _GLOBAL_OFFSET_TABLE_-2(%eax),%eax' = 8d 80 00000000
        // (-2 +2), `addl $_GLOBAL_OFFSET_TABLE_+2,%ebx' = 81 c3 04000000
        // (+2 +2), `movl $_GLOBAL_OFFSET_TABLE_+2,%eax' = b8 03000000
        // (+2 +1). Recomputing here (after every prefix splice has
        // shifted the offsets) covers all forms uniformly; reloc offsets
        // are stream-absolute and start_len is this instruction's stream
        // position.
        // `$_GLOBAL_OFFSET_TABLE_+[.-1b]` (musl's i386 PIC idiom, also
        // spelled with parentheses): GAS folds the assemble-time constant
        // `. - 1b` into the R_386_GOTPC addend, `(. - 1b) + FIELD_OFFSET`
        // = `P - 1b` (GAS 2.47: `call 1f; 1: pop %ebx; addl
        // $_GLOBAL_OFFSET_TABLE_+[.-1b],%ebx` = 81 c3 03000000). That is
        // the object writer's `external - local label` rule (addend +=
        // P - addr(1b), relaxation-exact), so the relocation becomes a
        // GOTPC difference against the label and takes no field offset
        // here. The parser has already turned `.` into this instruction's
        // `.Ldotpos_` label; any other `_GLOBAL_OFFSET_TABLE_` expression is
        // rejected instead of becoming an undefined symbol of that name.
        if result.is_ok() {
            for relocation in &mut self.relocations[reloc_base..] {
                let Some(rest) = relocation.symbol.strip_prefix("_GLOBAL_OFFSET_TABLE_") else {
                    continue;
                };
                if rest.is_empty() || relocation.diff_symbol.is_some() {
                    continue;
                }
                if !matches!(relocation.reloc_type, R_386_32 | R_386_GOTPC) {
                    continue;
                }
                match gotpc_dot_difference(rest) {
                    Some((label, extra)) => {
                        relocation.diff_symbol = Some(label.to_string());
                        relocation.symbol = "_GLOBAL_OFFSET_TABLE_".to_string();
                        relocation.reloc_type = R_386_GOTPC;
                        relocation.addend += extra;
                    }
                    None => {
                        result = Err(format!(
                            "unsupported _GLOBAL_OFFSET_TABLE_ expression `{}' (GOTPC takes \
                             `_GLOBAL_OFFSET_TABLE_[+N]' or `_GLOBAL_OFFSET_TABLE_+[.-label][+N]')",
                            relocation.symbol
                        ));
                        break;
                    }
                }
            }
        }
        if result.is_ok() {
            for relocation in &mut self.relocations[reloc_base..] {
                // The `_GLOBAL_OFFSET_TABLE_` name is special in GAS: any
                // bare use in an immediate or displacement position takes
                // R_386_GOTPC (not R_386_32), whatever the operand shape.
                if relocation.diff_symbol.is_some() {
                    continue;
                }
                if relocation.reloc_type == R_386_GOTPC
                    || (relocation.reloc_type == R_386_32
                        && relocation.symbol == "_GLOBAL_OFFSET_TABLE_"
                        && relocation.diff_symbol.is_none())
                {
                    relocation.reloc_type = R_386_GOTPC;
                    relocation.addend += (relocation.offset - start_len as u64) as i64;
                }
            }
        }

        if result.is_ok() {
            self.offset += (self.bytes.len() - start_len) as u64;
        }

        result
    }

    /// String operations (MOVS/STOS/LODS/SCAS/CMPS/INS/OUTS), all spellings.
    ///
    /// Slot-based port of the x86-64 encoder's `encode_string_op` (which is
    /// the byte-probed reference for the segment law: ES is the default of
    /// the EDI-side operand and an explicit `%es` is DROPPED there, a
    /// non-ES segment on that operand is REJECTED as
    /// "`{stem}' operand N must use `%es' segment" with N the 1-based
    /// source position, `%ds` is dropped on the ESI side and any other
    /// segment is kept; reversed operand orders route the `%es` through the
    /// kept side exactly like GAS). The i686 adds what 16-bit addressing
    /// makes possible:
    ///
    ///  * `sized_op` is recorded for every operand-size choice so the
    ///    `.code16` inverter adds/strips 0x66 (`movsl (%esi),%es:(%edi)` in
    ///    .code16 = `67 66 a5`, not the 16-bit `a5`);
    ///  * address-size splicing stays with the pre-scan + central fixup
    ///    (0x67 is NOT pushed here), and this method validates what the
    ///    pre-scan cannot: GAS rejects explicit string operands whose
    ///    address-size classes DISAGREE (`movsb (%si),%es:(%edi)`) and
    ///    16-bit-class operands with an index component
    ///    (`movsb (%bx,%si),%es:(%di)`), while 32-bit-class index
    ///    components are tolerated and ignored
    ///    (`movsb (%esi,%eax),%es:(%edi)` = a4);
    ///  * INS/OUTS require both operands and an exact `(%dx)` port
    ///    (`insb (%eax),…` rejected); accumulator spellings exist for
    ///    STOS/LODS only, in the canonical order with the size-matched
    ///    register (`stosl %eax,%es:(%edi)` = 67 66 ab in .code16).
    ///
    /// `esi_idx`/`edi_idx` name the operand INDEX playing each role
    /// (`None` when the family has no such operand). All error returns
    /// happen BEFORE any byte is pushed, so a rejected form leaves
    /// `self.bytes` untouched.
    fn encode_string_op(
        &mut self,
        ops: &[Operand],
        opcode: u8,
        size: u8,
        esi_idx: Option<usize>,
        edi_idx: Option<usize>,
        stem: &str,
    ) -> Result<(), String> {
        // Every 2/4-byte form made an operand-size choice: the .code16
        // inverter keys on this to emit (`movsl`) or strip (`movsw`) 0x66.
        self.sized_op = size != 1;
        let size_prefix = size == 2;
        let push_op = |enc: &mut Self| {
            enc.bytes.push(if size == 1 { opcode } else { opcode + 1 });
        };
        if ops.is_empty() {
            if size_prefix {
                self.bytes.push(0x66);
            }
            push_op(self);
            return Ok(());
        }
        // INS/OUTS carry their port operand explicitly in GAS's templates:
        // the one-operand spellings are rejected outright (2.47:
        // `insb (%dx)' / `outsb (%rsi)' → "number of operands mismatch for
        // `ins'/`outs'"), unlike the accumulator-implicit stos/scas/lods.
        if ops.len() == 1 && matches!(stem, "ins" | "outs") {
            return Err(format!("number of operands mismatch for `{stem}'"));
        }
        // Single explicit operand: the stos/scas EDI side, the lods ESI
        // side (`scasb %es:(%edi)` = ae, `lodsb %fs:(%esi)` = 64 ac).
        if ops.len() == 1 && edi_idx.is_some() && esi_idx.is_none() {
            let mem =
                string_mem_of(&ops[0]).ok_or(format!("operand type mismatch for `{stem}'"))?;
            i686_check_string_address_class(mem)?;
            match mem.segment.as_deref() {
                None | Some("es") => {}
                Some(_) => {
                    return Err(format!("`{stem}' operand 1 must use `%es' segment"));
                }
            }
            if size_prefix {
                self.bytes.push(0x66);
            }
            push_op(self);
            return Ok(());
        }
        if ops.len() == 1 && esi_idx.is_some() && edi_idx.is_none() {
            let mem =
                string_mem_of(&ops[0]).ok_or(format!("operand type mismatch for `{stem}'"))?;
            implied_address(stem, mem)?;
            i686_check_string_address_class(mem)?;
            let seg_byte = match mem.segment.as_deref() {
                None | Some("ds") => None,
                Some("es") => Some(0x26),
                Some("cs") => Some(0x2E),
                Some("ss") => Some(0x36),
                Some("fs") => Some(0x64),
                Some("gs") => Some(0x65),
                Some(other) => {
                    return Err(format!("unsupported segment override: %{other}"));
                }
            };
            if let Some(b) = seg_byte {
                self.bytes.push(b);
            }
            if size_prefix {
                self.bytes.push(0x66);
            }
            push_op(self);
            return Ok(());
        }
        if ops.len() != 2 {
            return Err(format!("number of operands mismatch for `{stem}'"));
        }
        // Accumulator-carrying spellings: STOS leads with the accumulator
        // (`stosb %al,(%edi)` = aa, `stosq %rax,(%rdi)` on x86-64 = 48 ab)
        // and LODS trails with it (`lodsw (%si),%ax` = 66 ad). The register
        // must be the size-matched accumulator and the order is fixed;
        // SCAS/CMPS/MOVS have no register spelling and fall through to the
        // memory-only path, whose slot extraction rejects a register
        // operand exactly like GAS.
        if edi_idx.is_some() && esi_idx.is_none() && stem == "stos" {
            if !is_size_matched_accumulator(&ops[0], size) {
                return Err(format!("operand type mismatch for `{stem}'"));
            }
            let mem =
                string_mem_of(&ops[1]).ok_or(format!("operand type mismatch for `{stem}'"))?;
            i686_check_string_address_class(mem)?;
            match mem.segment.as_deref() {
                None | Some("es") => {}
                Some(_) => {
                    return Err(format!("`{stem}' operand 2 must use `%es' segment"));
                }
            }
            if size_prefix {
                self.bytes.push(0x66);
            }
            push_op(self);
            return Ok(());
        }
        if esi_idx.is_some() && edi_idx.is_none() && stem == "lods" {
            let mem =
                string_mem_of(&ops[0]).ok_or(format!("operand type mismatch for `{stem}'"))?;
            if !is_size_matched_accumulator(&ops[1], size) {
                return Err(format!("operand type mismatch for `{stem}'"));
            }
            implied_address(stem, mem)?;
            i686_check_string_address_class(mem)?;
            let seg_byte = match mem.segment.as_deref() {
                None | Some("ds") => None,
                Some("es") => Some(0x26),
                Some("cs") => Some(0x2E),
                Some("ss") => Some(0x36),
                Some("fs") => Some(0x64),
                Some("gs") => Some(0x65),
                Some(other) => {
                    return Err(format!("unsupported segment override: %{other}"));
                }
            };
            if let Some(b) = seg_byte {
                self.bytes.push(b);
            }
            if size_prefix {
                self.bytes.push(0x66);
            }
            push_op(self);
            return Ok(());
        }
        // Two-operand INS/OUTS (decided here because the port may be the
        // `%dx` REGISTER, which the memory-only extraction would reject):
        // the port is `(%dx)` or `%dx`, the address operand follows the
        // family's slot law — INS addresses EDI (reject non-%es), OUTS
        // addresses ESI (keep every non-%ds override, 2.47:
        // `outsb %es:(%rsi),%dx` = 26 6e) — and the order is fixed
        // (`outsb %dx,(%esi)` is "operand type mismatch for `outs'").
        if matches!(stem, "ins" | "outs") {
            let port_idx = if stem == "ins" { 0 } else { 1 };
            let addr_idx = 1 - port_idx;
            if !is_string_port(&ops[port_idx]) {
                return Err(format!("operand type mismatch for `{stem}'"));
            }
            let mem = string_mem_of(&ops[addr_idx])
                .ok_or(format!("operand type mismatch for `{stem}'"))?;
            if stem == "outs" {
                implied_address(stem, mem)?;
                port_behind_index(mem, &ops[port_idx])?;
            }
            i686_check_string_address_class(mem)?;
            match (stem, mem.segment.as_deref()) {
                ("ins", None | Some("es")) => {}
                ("ins", Some(_)) => {
                    return Err(format!(
                        "`{stem}' operand {} must use `%es' segment",
                        addr_idx + 1
                    ));
                }
                ("outs", None | Some("ds")) => {}
                ("outs", Some(other)) => {
                    let byte = match other {
                        "es" => 0x26,
                        "cs" => 0x2E,
                        "ss" => 0x36,
                        "fs" => 0x64,
                        "gs" => 0x65,
                        _ => return Err(format!("unsupported segment override: %{other}")),
                    };
                    self.bytes.push(byte);
                }
                _ => unreachable!("stem is ins or outs"),
            }
            if size_prefix {
                self.bytes.push(0x66);
            }
            push_op(self);
            return Ok(());
        }
        let m0 = string_mem_of(&ops[0]).ok_or(format!("operand type mismatch for `{stem}'"))?;
        let m1 = string_mem_of(&ops[1]).ok_or(format!("operand type mismatch for `{stem}'"))?;
        let mems = [m0, m1];

        // Address-spelling agreement + 16-bit index rejection (doc comment
        // above), on the two ADDRESS operands. Both checks run before any
        // byte is emitted.
        let mut addr_class: Option<bool> = None;
        for mem in mems.iter() {
            let class = i686_string_address_class(mem)
                .map_err(|()| format!("operand type mismatch for `{stem}'"))?;
            if let Some(c) = class {
                if let Some(prev) = addr_class {
                    if prev != c {
                        return Err(format!("operand type mismatch for `{stem}'"));
                    }
                }
                addr_class = Some(c);
            }
        }

        // EDI side: %es or nothing.
        if let Some(i) = edi_idx {
            match mems[i].segment.as_deref() {
                None | Some("es") => {}
                Some(_) => {
                    return Err(format!("`{stem}' operand {} must use `%es' segment", i + 1));
                }
            }
        }
        // ESI side: any segment; %ds is the default and dropped.
        let seg_byte = match esi_idx.and_then(|i| mems[i].segment.as_deref()) {
            None | Some("ds") => None,
            Some("es") => Some(0x26),
            Some("cs") => Some(0x2E),
            Some("ss") => Some(0x36),
            Some("fs") => Some(0x64),
            Some("gs") => Some(0x65),
            Some(other) => {
                return Err(format!("unsupported segment override: %{other}"));
            }
        };

        if let Some(b) = seg_byte {
            self.bytes.push(b);
        }
        if size_prefix {
            self.bytes.push(0x66);
        }
        push_op(self);
        Ok(())
    }

    /// Splice the 0x67 address-size override for a 16-bit addressing form in
    /// 32-bit mode. The byte goes after the group-1 (lock/rep) and segment
    /// overrides and before any operand-size prefix and the opcode. Every
    /// relocation recorded at or after the splice point shifts by one.
    /// A body that ALREADY carries its own 0x67 in prefix position makes
    /// the splice a duplicate-prefix form, which GAS rejects ("same type
    /// of prefix used twice", 2.47: `addr16 monitor %ax,%ecx,%edx`,
    /// `addr16 umonitor %ax`).
    fn fixup_code32_addr16_prefix(&mut self, start: usize) -> Result<(), String> {
        // The FWAIT byte of the x87 waiting forms stays ahead of the
        // override (GAS: `9b 26 67 d9 7f 08` for `fstcw %es:8(%bx)` in
        // .code32).
        let mut i = start;
        if self.waits(i) {
            i += 1;
        }
        // GAS 2.47 orders 0x67 immediately after any segment override and
        // BEFORE every other prefix: 67 f2 0f 2a 07 (`cvtsi2sd (%bx),…`),
        // 67 f3 0f 10 07 (`movss (%bx),…`), 65 67 f0 01 07 (`lock add
        // %eax,%gs:(%bx)` — the override lands between the segment and
        // F0).  Scanning therefore skips only the segment-override bytes.
        while i < self.bytes.len()
            && matches!(self.bytes[i], 0x2E | 0x36 | 0x3E | 0x26 | 0x64 | 0x65)
        {
            i += 1;
        }
        if self.bytes.get(i) == Some(&0x67) {
            return Err("same type of prefix used twice".to_string());
        }
        self.bytes.insert(i, 0x67);
        for relocation in self.relocations.iter_mut() {
            if relocation.offset >= i as u64 {
                relocation.offset += 1;
            }
        }
        Ok(())
    }

    /// Put the segment override of the instruction that starts at `start`
    /// in front of its body (see the choke point in `encode_checked`): the
    /// one an operand needs, or the one a segment word in front of the
    /// statement asks for (`word`).
    ///
    /// One prefix when both name the same segment (GNU as 2.47: `fs mov
    /// %eax, %fs:(%ebx)` = 64 89 03) or the operand names the default one,
    /// which is not written (`cs mov %eax, %ds:(%ebx)` = 2e 89 03); two
    /// different ones are "same type of prefix used twice".
    fn splice_segment_overrides(
        &mut self,
        instr: &Instruction,
        start_len: usize,
        word: Option<u8>,
    ) -> Result<(), String> {
        // String-op default-segment law (GAS 2.47, byte-probed): ES is
        // the architectural default of the EDI side and DS of the ESI
        // side, so overrides naming them are DROPPED (`cmpsb
        // %es:(%edi),(%esi)' = a6, `insb (%dx),%es:(%edi)' = 6c,
        // `outsb (%esi),%dx' = 6e) while any other segment is kept
        // (`movsb %fs:(%esi),%es:(%edi)' = 64 a4, `outsb
        // %es:(%esi),%dx' = 26 6e).  The EDI side of the
        // store-class ops additionally REJECTS a non-ES override
        // (GAS: "`cmps' operand 1 must use `%es' segment").
        let stem_raw = instr.mnemonic.to_ascii_lowercase();
        let stem_raw = stem_raw.strip_suffix(".s").unwrap_or(&stem_raw);
        let stem = stem_raw
            .strip_suffix(['b', 'w', 'l', 'd', 'q'])
            .unwrap_or(stem_raw);
        // Stem alone is a TRAP twice over, so classify by operand SHAPE
        // (the same rule the x86-64 encoder's is_explicit_string_op
        // uses):
        //  * the SSE moves/compares `movsd`, `cmpsd`, `movsq`, `cmpsq`
        //    stem-strip to `movs`/`cmps` but take XMM operands and
        //    follow the GENERIC segment law (GAS 2.47:
        //    `movsd %es:(%edi),%xmm0` = 26 f2 0f 10 07 — ES KEPT;
        //    `movsd %fs:(%edi),%xmm0` = 64 f2 0f 10 07 — accepted);
        //  * the GP `movsb`/`movsw` spellings with a register operand
        //    are the MOVSX aliases (`movsb %es:(%edi),%eax` = movsbl,
        //    dispatched to encode_movsx_infer_dst) — the string law
        //    would silently DROP the `%es` (DS is the architectural
        //    default of a data access, not ES) or falsely reject a
        //    non-default segment. `movs`/`cmps` are string ops only
        //    when EVERY operand is memory; the families without an SSE
        //    or MOVSX collision (lods/stos/scas/ins/outs) are string
        //    ops whenever no vector register appears, including the
        //    accumulator spellings (`stosb %al,%es:(%edi)`), whose
        //    segment law is decided by encode_string_op.
        let has_vector_reg = instr.operands.iter().any(|op| {
            matches!(op, Operand::Register(r) if {
                let n = r.name.to_ascii_lowercase();
                n.starts_with("xmm") || n.starts_with("ymm")
                    || n.starts_with("zmm") || n.starts_with("mm")
            })
        });
        let all_memory = !instr.operands.is_empty()
            && instr
                .operands
                .iter()
                .all(|op| matches!(op, Operand::Memory(_)));
        let acc_shape = instr.operands.len() == 2
            && instr
                .operands
                .iter()
                .any(|op| matches!(op, Operand::Memory(_)))
            && instr
                .operands
                .iter()
                .any(|op| matches!(op, Operand::Register(_)));
        let is_string_op = match stem {
            "movs" | "cmps" => all_memory,
            "lods" | "scas" | "stos" | "ins" | "outs" => {
                !has_vector_reg && (all_memory || acc_shape)
            }
            _ => false,
        };
        // How many memory operands carry an explicit segment: the
        // non-string dual-override reject below keys on it.
        let seg_mem_count = instr
            .operands
            .iter()
            .filter(|op| op.memory().is_some_and(|mem| mem.segment.is_some()))
            .count();
        // (`Operand::memory`: the target of an indirect branch is a
        // memory operand too. Scanning for `Operand::Memory` alone
        // dropped its override: `call *%gs:0x10` called through
        // `*0x10`.)
        // The override an operand needs: one that is not its default.
        let mut operand: Option<u8> = None;
        for op in &instr.operands {
            let Some(mem) = op.memory() else { continue };
            let Some(seg) = &mem.segment else { continue };
            let prefix = match seg.as_str() {
                "es" => 0x26u8,
                "cs" => 0x2E,
                "ss" => 0x36,
                "ds" => 0x3E,
                "fs" => 0x64,
                "gs" => 0x65,
                other => return Err(format!("unsupported segment override: %{}", other)),
            };
            let base = mem
                .base
                .as_ref()
                .map(|reg| reg.name.to_ascii_lowercase())
                .unwrap_or_default();
            let base_is_edi = matches!(base.as_str(), "edi" | "di");
            let base_is_esi = matches!(base.as_str(), "esi" | "si");
            if is_string_op {
                if base_is_edi {
                    if prefix != 0x26 {
                        return Err(format!("`{}' operand 1 must use `%es' segment", stem));
                    }
                    // ES on the EDI side: default, dropped — but KEEP
                    // scanning: a second operand can still carry its
                    // own override (GAS 2.47: `cmpsb
                    // %es:(%edi),%fs:(%esi)` = 64 a6; a `break` here
                    // dropped the FS byte).
                    continue;
                }
                if base_is_esi && prefix == 0x3E {
                    continue; // DS on the ESI side: default, dropped.
                }
            } else if seg_mem_count > 1 {
                // A NON-string instruction with overrides on two
                // memory operands is rejected by GAS outright — even
                // when one of them is the redundant default (2.47:
                // `movl %fs:(%eax),%gs:(%ebx)` and
                // `movl %ds:(%eax),%fs:(%ebx)` both error; only one
                // segment override can exist per instruction).
                return Err("operand type mismatch".to_string());
            }
            let default = self::core::i686_default_segment(
                mem.base.as_ref().map(|reg| reg.name.as_str()),
                mem.index.as_ref().map(|reg| reg.name.as_str()),
            );
            if prefix == default {
                // Redundant override: GAS drops it. Keep scanning:
                // a later operand may still need its byte.
                continue;
            }
            // (At most one operand gets here: of a string instruction
            // the `%esi` side alone, of any other the only one with a
            // segment.)
            if operand.is_some_and(|other| other != prefix) {
                return Err("operand type mismatch".to_string());
            }
            operand = Some(prefix);
        }
        let prefix = match (word, operand) {
            (Some(word), Some(operand)) if word != operand => {
                return Err("same type of prefix used twice".to_string());
            }
            (Some(byte), _) | (None, Some(byte)) => byte,
            (None, None) => return Ok(()),
        };
        // Insertion point: past the FWAIT byte of an x87 instruction (GAS
        // keeps 0x9B ahead of every prefix: `9b 26 67 d9 7f 08`; `cs
        // fwait`, where the byte is the instruction, is 2e 9b), then IN
        // FRONT of the group-1 (lock/rep) run this function pushed before
        // the body — GAS orders the segment override outermost (`65 f0 ff
        // 00` for `lock incl %gs:(%eax)`, GNU as 2.44-verified) and in
        // front of any 0x66/0x67 the body pushed (`26 67 66 8b 47 08`).
        let mut at = start_len;
        if self.waits(at) {
            at += 1;
        }
        // A body that wrote the override itself keeps the one it has (no
        // arm does; the byte is no opcode, so the guard costs nothing).
        if self.bytes.get(at) == Some(&prefix) {
            return Ok(());
        }
        self.bytes.insert(at, prefix);
        for relocation in self.relocations.iter_mut() {
            if relocation.offset >= at as u64 {
                relocation.offset += 1;
            }
        }
        Ok(())
    }

    /// Splice the `data16` prefix word's 0x66 operand-size override. The
    /// byte lands after any FWAIT/segment/0x67 run and before the opcode,
    /// REX-position bytes and VEX/EVEX prefixes (GAS 2.47:
    /// `data16 mov %eax,(%eax)' = 66 89 00, `data16 nop' = 66 90). A body
    /// that already carries its own 0x66 is the GAS "same type of prefix
    /// used twice" error (`data16 mov %ax,(%eax)'); the same rejection
    /// covers vector encodings, where a legacy 0x66 ahead of VEX/EVEX is
    /// either ignored or a #UD sequence depending on the prefix class.
    fn fixup_forced_data16(&mut self, start: usize) -> Result<(), String> {
        let mut i = start;
        if self.waits(i) {
            i += 1;
        }
        while i < self.bytes.len()
            && matches!(
                self.bytes[i],
                0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65 | 0x67
            )
        {
            i += 1;
        }
        match self.bytes.get(i) {
            Some(0x66) => Err("same type of prefix used twice".to_string()),
            // 0x62/0xC4/0xC5/0xD5 at the splice point are BOUND/LES/LDS/
            // AAD OPCODES in 32-bit mode, not prefixes: GAS splices the
            // 0x66 in front of them like any opcode (`data16 bound
            // %eax,(%ebx)` = 66 62 03, `data16 aad` = 66 d5 0a — 2.47
            // probed). Only a body-carried 0x66 is a duplicate.
            _ => {
                self.bytes.insert(i, 0x66);
                for relocation in self.relocations.iter_mut() {
                    if relocation.offset >= i as u64 {
                        relocation.offset += 1;
                    }
                }
                Ok(())
            }
        }
    }

    /// Rewrite the operand/address-size prefixes of the instruction that
    /// starts at `start` for 16-bit mode.
    ///
    /// Fails for a 0x67 the instruction has for itself under the `addr32`
    /// word (GAS: "same type of prefix used twice" for `addr32 jecxz`,
    /// `addr32 monitor %eax, %ecx, %edx`); the 0x67 of a 32-bit address is
    /// asked for through `addr32` and is the word's own.
    fn fixup_code16_prefixes(&mut self, start: usize, addr32: bool) -> Result<(), String> {
        // The FWAIT byte (0x9B) of the x87 waiting forms heads the whole
        // prefix run (GAS: `9b 26 67 d9 78 08` for `fstcw %es:8(%eax)` in
        // .code16) and is re-emitted first. `fwait` itself is that byte
        // and nothing else, and its prefixes stand in front of it.
        let mut i = start;
        let mut fwait = false;
        if self.waits(i) {
            fwait = true;
            i += 1;
        }

        // Locate the legacy-prefix run: group-1 (lock/rep), segment overrides,
        // and the size overrides may appear in any order before the opcode.
        // GROUP-1 is collected SEPARATELY from the segment overrides: GAS
        // re-emits the run in ITS canonical order regardless of the source
        // spelling — FWAIT, segments, 0x67, 0x66, group-1 (2.47-probed:
        // `lock addl %eax,%gs:(%ebx)' in .code16 = 65 67 66 f0 01 03,
        // `rep movsb (%esi),%es:(%edi)' = 67 f3 a4, `umonitor %eax' =
        // 67 f3 0f ae f0 — the lock/rep byte always comes last).
        let mut had_66 = false;
        let mut had_67 = false;
        let mut segments: Vec<u8> = Vec::new();
        let mut group1: Vec<u8> = Vec::new();
        while i < self.bytes.len() {
            match self.bytes[i] {
                0x66 => {
                    had_66 = true;
                    i += 1;
                }
                0x67 => {
                    had_67 = true;
                    i += 1;
                }
                b @ (0xF0 | 0xF2 | 0xF3) => {
                    group1.push(b);
                    i += 1;
                }
                b @ (0x2E | 0x36 | 0x3E | 0x26 | 0x64 | 0x65) => {
                    segments.push(b);
                    i += 1;
                }
                _ => break,
            }
        }
        if had_67 && self.explicit_addr {
            return Err("same type of prefix used twice".to_string());
        }
        let body: Vec<u8> = self.bytes[i..].to_vec();

        // Invert -- but ONLY for instructions that actually have an
        // operand-size variant.
        //
        // A 0x66 emitted by the 32-bit encoders meant "16-bit operand", which
        // is the default in real mode, so it disappears. Its ABSENCE meant
        // "32-bit operand" and therefore needs the prefix added -- but that
        // inference is only valid if the encoder made a size choice at all.
        // `ret`, `nop`, `cli`, `int`, `leave`, `iret`, the string primitives
        // and friends have exactly one encoding; blanket-adding 0x66 turned
        // `ret` (c3) into `retl` (66 c3), silently changing the instruction.
        //
        // `sized_op` is set by the encoders that genuinely selected an operand
        // width, so the inversion applies exactly where it is meaningful.
        let want_66 = if self.sized_op { !had_66 } else { had_66 };
        let want_67 = had_67 || addr32;

        let mut out = Vec::with_capacity(self.bytes.len() - start + 3);
        // GAS byte order: FWAIT, segment overrides, then address-size,
        // then operand-size, then group-1 (verified: `mov %ss:8(%eax),
        // %ebx' in .code16 assembles to `36 67 66 8b 58 08`; `lock addl
        // %eax,%gs:(%ebx)' to `65 67 66 f0 01 03`).
        if fwait {
            out.push(0x9B);
        }
        out.extend_from_slice(&segments);
        if want_67 {
            out.push(0x67);
        }
        if want_66 {
            out.push(0x66);
        }
        out.extend_from_slice(&group1);
        out.extend_from_slice(&body);

        // Adding or removing a prefix MOVES every byte after it, so any
        // relocation already recorded for this instruction must move with it.
        // Missing this left the displacement relocation pointing one byte past
        // its field (offset 3 where GAS says 2), so the linker patched the
        // instruction's own bytes instead of the address.
        let old_len = self.bytes.len() - start;
        let new_len = out.len();
        if new_len != old_len {
            let delta = new_len as i64 - old_len as i64;
            let start64 = start as u64;
            for r in self.relocations.iter_mut() {
                if r.offset >= start64 {
                    r.offset = (r.offset as i64 + delta) as u64;
                }
            }
        }

        self.bytes.truncate(start);
        self.bytes.extend_from_slice(&out);
        Ok(())
    }

    /// Whether the byte at `at` is the FWAIT in front of an x87 instruction
    /// (`fstcw` is `9B D9 /7`), which every prefix follows -- and not the
    /// whole of `fwait`, which its prefixes precede (GAS: `data16 fwait` =
    /// 66 9b, `addr16 fwait` = 67 9b; they came out as `9b 66` and `9b 67`,
    /// a prefix on whatever instruction is next).
    fn waits(&self, at: usize) -> bool {
        self.bytes.get(at) == Some(&0x9B) && self.bytes.len() > at + 1
    }

    /// Main mnemonic dispatch.
    fn encode_mnemonic(&mut self, instr: &Instruction) -> Result<(), String> {
        // ── Shared VEX/EVEX/XOP encoding core ────────────────────────────
        //
        // The 32-bit and 64-bit vector instruction sets are byte-identical
        // except for the GP-register model (no REX, no r8–r15) and the
        // relocation classes. Vector-only instructions (no GP register
        // operand) therefore have ONE correct encoding, and keeping a
        // second copy of the VEX/EVEX dispatch here is how the S07–S14
        // families (EVEX converts, vpcmov/LWP XOP, masked shuffles, …)
        // drifted out of the i686 assembler in the first place.
        //
        // Delegation rule: mnemonic starts with `v` (every VEX/EVEX/XOP/LWP
        // ISA), the mnemonic is not in the GP-touching set below, and no
        // operand names a GP register. Memory operands are fine: i686
        // addressing (eax..edi bases, SIB) is encoded identically by the
        // x86-64 core — its REX logic never fires for register ids < 8.
        // Relocations translate R_X86_64_* → R_386_* with identical
        // semantics (PC32→PC32, PLT32→PLT32, ABS 32/32S→32); the RIP-based
        // GOT classes cannot occur in 32-bit code and are rejected loudly.
        if self.vex_hint.is_some() {
            let raw = instr.mnemonic.to_ascii_lowercase();
            let stem = raw.strip_suffix(".s").unwrap_or(&raw);
            if !stem.starts_with('v')
                && !X86InstructionEncoder::is_xop_mnemonic(stem)
                && !is_i686_bmi_mnemonic(stem)
            {
                return Err(format!("no VEX/XOP encoding for `{stem}'"));
            }
        }
        if let Some(result) = self.delegate_vector_to_x64(instr) {
            return result;
        }

        // GAS mnemonics are case-insensitive (`Mov $foo,%eAx` assembles
        // like `mov $foo,%eax`); the shared parser preserves source case,
        // so normalize once here — before the `.s` strip and the dispatch
        // match — exactly like the x86-64 encoder. Without this, every
        // upper/mixed-case spelling dies as "unhandled i686 instruction".
        //
        // GAS accepts (and ignores) a `.s` suffix on any instruction
        // mnemonic, in 32-bit mode too — except on standalone prefixes,
        // which it rejects. Same rule as the x86-64 encoder.
        let mnemonic_owned;
        let mnemonic = {
            let lower = instr.mnemonic.to_ascii_lowercase();
            match lower.strip_suffix(".s") {
                Some(base)
                    if !matches!(
                        base,
                        "lock"
                            | "rep"
                            | "repz"
                            | "repe"
                            | "repnz"
                            | "repne"
                            | "notrack"
                            | "cs"
                            | "ss"
                            | "ds"
                            | "es"
                            | "fs"
                            | "gs"
                    ) =>
                {
                    self.s_flip = true;
                    mnemonic_owned = base.to_string();
                    mnemonic_owned.as_str()
                }
                _ => {
                    self.s_flip = false;
                    mnemonic_owned = lower;
                    mnemonic_owned.as_str()
                }
            }
        };
        let ops = &instr.operands;
        crate::backend::x86::assembler::encoder::check_sse34_operands(mnemonic, ops, false)?;

        // Malformed GP data operands do not delegate to the shared vector
        // encoder. Apply the same role check before the local VEX path can
        // reinterpret eax..edi as vector register numbers.
        crate::backend::x86::assembler::encoder::check_packed_shift_shape(mnemonic, ops)?;

        match mnemonic {
            // Data movement
            "movl" => self.encode_mov(ops, 4),
            "movw" => self.encode_mov(ops, 2),
            "movb" => self.encode_mov(ops, 1),
            // Unsuffixed mov from inline asm - infer size from operands
            "mov" => self.encode_mov_infer_size(ops),
            "movsbl" => self.encode_movsx(ops, 1, 4),
            "movswl" => self.encode_movsx(ops, 2, 4),
            "movsbw" => self.encode_movsx(ops, 1, 2),
            "movzbl" => self.encode_movzx(ops, 1, 4),
            "movzwl" => self.encode_movzx(ops, 2, 4),
            "movzbw" => self.encode_movzx(ops, 1, 2),
            "movzb" => self.encode_movzx_infer_dst(ops, 1),
            "movzw" => self.encode_movzx_infer_dst(ops, 2),
            // String operations, bare and explicit-operand (GAS 2.47 slot
            // law — see `encode_string_op`): `movsb (%esi),%es:(%edi)` = a4,
            // `cmpsb %es:(%edi),%fs:(%esi)` = 64 a6, `stosl
            // %eax,%es:(%edi)` in .code16 = 67 66 ab. A GP REGISTER operand
            // selects a different instruction entirely — the MOVSX aliases
            // (`movsb %es:(%edi),%eax` = movsbl) fall through to the arms
            // below, and the SSE moves/compares (`movsd %xmm0,(%edi)`) fall
            // through to their SSE arms; only all-memory or operand-less
            // shapes are string ops here.
            // `movsd`/`cmpsd` are string ops ONLY bare (a5/a7): GAS rejects
            // every operand-carrying movsd/cmpsd spelling (one memory
            // operand via the string count check, two via the SSE shape
            // check), so operand-carrying forms fall through to the SSE
            // arms. `movsw`/`movsl`/`cmpsw`/`cmpsl` keep their explicit
            // forms (2.47: `movsw (%esi),%es:(%edi)` = 66 a5).
            "movsb" | "movsw" | "movsl"
                if ops.is_empty() || ops.iter().all(|o| matches!(o, Operand::Memory(_))) =>
            {
                self.encode_string_op(
                    ops,
                    0xA4,
                    string_op_size(mnemonic)?,
                    Some(0),
                    Some(1),
                    "movs",
                )
            }
            "cmpsb" | "cmpsw" | "cmpsl"
                if ops.is_empty() || ops.iter().all(|o| matches!(o, Operand::Memory(_))) =>
            {
                self.encode_string_op(
                    ops,
                    0xA6,
                    string_op_size(mnemonic)?,
                    Some(1),
                    Some(0),
                    "cmps",
                )
            }
            "movsd" if ops.is_empty() => {
                self.sized_op = true;
                self.bytes.push(0xA5);
                Ok(())
            }
            "cmpsd" if ops.is_empty() => {
                self.sized_op = true;
                self.bytes.push(0xA7);
                Ok(())
            }
            // STOS/LODS also own the accumulator spellings — one memory
            // operand plus one register (`stosb %al,%es:(%edi)`,
            // `lodsw (%si),%ax`); the register must be the size-matched
            // accumulator in the canonical slot, validated in the arm.
            "stosb" | "stosw" | "stosl"
                if ops.is_empty()
                    || ops.iter().all(|o| matches!(o, Operand::Memory(_)))
                    || (ops.len() == 2
                        && ops.iter().any(|o| matches!(o, Operand::Memory(_)))
                        && ops.iter().any(|o| matches!(o, Operand::Register(_)))) =>
            {
                self.encode_string_op(ops, 0xAA, string_op_size(mnemonic)?, None, Some(0), "stos")
            }
            "lodsb" | "lodsw" | "lodsl"
                if ops.is_empty()
                    || ops.iter().all(|o| matches!(o, Operand::Memory(_)))
                    || (ops.len() == 2
                        && ops.iter().any(|o| matches!(o, Operand::Memory(_)))
                        && ops.iter().any(|o| matches!(o, Operand::Register(_)))) =>
            {
                self.encode_string_op(ops, 0xAC, string_op_size(mnemonic)?, Some(0), None, "lods")
            }
            "scasb" | "scasw" | "scasl"
                if ops.is_empty() || ops.iter().all(|o| matches!(o, Operand::Memory(_))) =>
            {
                self.encode_string_op(ops, 0xAE, string_op_size(mnemonic)?, None, Some(0), "scas")
            }
            // INS/OUTS also route the `%dx` register spelling of the port
            // (2.47: `insb %dx,(%edi)` = 6c, `outsb (%esi),%dx` = 6e);
            // the arm validates the exact port shape and order.
            "insb" | "insw" | "insl"
                if ops.is_empty()
                    || ops.iter().all(|o| matches!(o, Operand::Memory(_)))
                    || (ops.len() == 2 && ops.iter().any(|o| matches!(o, Operand::Memory(_)))) =>
            {
                self.encode_string_op(ops, 0x6C, string_op_size(mnemonic)?, None, Some(1), "ins")
            }
            "outsb" | "outsw" | "outsl"
                if ops.is_empty()
                    || ops.iter().all(|o| matches!(o, Operand::Memory(_)))
                    || (ops.len() == 2 && ops.iter().any(|o| matches!(o, Operand::Memory(_)))) =>
            {
                self.encode_string_op(ops, 0x6E, string_op_size(mnemonic)?, Some(0), None, "outs")
            }
            "movsb" if !ops.is_empty() => self.encode_movsx_infer_dst(ops, 1),
            "movsw" if !ops.is_empty() => self.encode_movsx_infer_dst(ops, 2),

            // Far-pointer loads select the offset width from the destination;
            // the segment selector is always the following 16-bit field.
            "les" | "lesw" | "lesl" | "lds" | "ldsw" | "ldsl" | "lfs" | "lfsw" | "lfsl" | "lgs"
            | "lgsw" | "lgsl" | "lss" | "lssw" | "lssl" => {
                self.encode_load_far_pointer(ops, mnemonic)
            }

            // LEA. The operand-size override participates in the .code16
            // inversion like any size choice: `leal` is 32-bit (66 8d, with
            // 67 when the address needs 32 bits — GAS: `67 66 8d`), `leaw`
            // is 16-bit (no 66 in .code16, 66 8d in .code32). Dropping the
            // 66 for leal silently truncated %esp-relative address
            // computations to 16 bits and left stale high register halves —
            // the boot CPUID probe then stored cpuid(1).eax through a garbage
            // pointer (kernel died at validate_cpu with "detected an i086").
            "leal" => {
                self.sized_op = true;
                self.encode_lea(ops, 4)
            }
            "leaw" => {
                self.sized_op = true;
                self.bytes.push(0x66);
                self.encode_lea(ops, 2)
            }
            "lea" => {
                // GAS: the unsuffixed form takes its operand size from the
                // destination register.
                let is_word = matches!(
                    ops.get(1),
                    Some(Operand::Register(r))
                        if matches!(
                            r.name.as_str(),
                            "ax" | "bx" | "cx" | "dx" | "si" | "di" | "bp" | "sp"
                        )
                );
                if is_word {
                    self.sized_op = true;
                    self.bytes.push(0x66);
                    self.encode_lea(ops, 2)
                } else {
                    self.sized_op = true;
                    self.encode_lea(ops, 4)
                }
            }

            // Stack ops.  A general register says how much is pushed, in
            // every mode: `push %cx` is `66 51` in 32-bit code (it used to
            // be `51`, which pushes `%ecx`) and `51` in 16-bit code; `push
            // %ecx` is `66 51` in 16-bit code (it used to be `51`, which
            // pushes `%cx`).
            "push" if is_reg16_operand(ops) => self.encode_push16(ops),
            "pop" if is_reg16_operand(ops) => self.encode_pop16(ops),
            "push" if is_reg32_operand(ops) => self.encode_push(ops),
            "pop" if is_reg32_operand(ops) => self.encode_pop(ops),
            // Anything else unsuffixed follows the current operand-size
            // default: 16 bits in `.code16`, 32 bits in `.code16gcc` and
            // `.code32`.  The explicit `l` spelling always selects the
            // 32-bit form; `w` always selects the 16-bit form.  This
            // distinction is architectural, not cosmetic: `push $0` in the
            // real-mode trampoline must decrement SP by two, while a
            // mistaken 32-bit encoding leaves the return address stranded
            // and sends the AP back into the BIOS reset vector.
            "push" if self.code16 && !self.code16gcc => self.encode_push16(ops),
            "pop" if self.code16 && !self.code16gcc => self.encode_pop16(ops),
            "pushl" | "push" => self.encode_push(ops),
            "popl" | "pop" => self.encode_pop(ops),
            // Also handle explicit 16-bit variants.
            "pushw" => self.encode_push16(ops),
            "popw" => self.encode_pop16(ops),

            // Arithmetic
            "addl" | "addw" | "addb" | "add" => self.encode_alu(ops, mnemonic, 0),
            "orl" | "orw" | "orb" | "or" => self.encode_alu(ops, mnemonic, 1),
            "adcl" | "adcw" | "adcb" | "adc" => self.encode_alu(ops, mnemonic, 2),
            "sbbl" | "sbbw" | "sbbb" | "sbb" => self.encode_alu(ops, mnemonic, 3),
            "andl" | "andw" | "andb" | "and" => self.encode_alu(ops, mnemonic, 4),
            "subl" | "subw" | "subb" | "sub" => self.encode_alu(ops, mnemonic, 5),
            "xorl" | "xorw" | "xorb" | "xor" => self.encode_alu(ops, mnemonic, 6),
            "cmpl" | "cmpw" | "cmpb" | "cmp" => self.encode_alu(ops, mnemonic, 7),
            "testl" | "testw" | "testb" | "test" => self.encode_test(ops, mnemonic),

            // Multiply/divide. Unsuffixed spellings infer the width from
            // the register operand (GAS 2.47: `imul $0x9090,(%eax),%dx`
            // takes the imm16 66-69 row; the old fixed 4 widened it — a
            // wrong-width encoding).
            "imull" | "imul" => {
                let size = self.operand_size(mnemonic, ops)?;
                self.encode_imul(ops, size)
            }
            "mull" | "mul" => {
                let size = self.operand_size(mnemonic, ops)?;
                self.encode_unary_rm(ops, 4, size)
            }
            "divl" | "div" => {
                let size = self.operand_size(mnemonic, ops)?;
                self.encode_unary_rm(ops, 6, size)
            }
            "idivl" | "idiv" => {
                let size = self.operand_size(mnemonic, ops)?;
                self.encode_unary_rm(ops, 7, size)
            }

            // Unary
            "negl" | "neg" => {
                let size = self.operand_size(mnemonic, ops)?;
                self.encode_unary_rm(ops, 3, size)
            }
            "negw" => self.encode_unary_rm(ops, 3, 2),
            "negb" => self.encode_unary_rm(ops, 3, 1),
            "notl" | "not" => {
                let size = self.operand_size(mnemonic, ops)?;
                self.encode_unary_rm(ops, 2, size)
            }
            "notw" => self.encode_unary_rm(ops, 2, 2),
            "notb" => self.encode_unary_rm(ops, 2, 1),
            "incl" | "inc" => {
                let size = self.operand_size(mnemonic, ops)?;
                self.encode_inc_dec(ops, 0, size)
            }
            "incw" => self.encode_inc_dec(ops, 0, 2),
            "incb" => self.encode_inc_dec(ops, 0, 1),
            "decl" | "dec" => {
                let size = self.operand_size(mnemonic, ops)?;
                self.encode_inc_dec(ops, 1, size)
            }
            "decw" => self.encode_inc_dec(ops, 1, 2),
            "decb" => self.encode_inc_dec(ops, 1, 1),

            // Shifts
            // (`sal` is `shl` under its other name; it had no arm at all.)
            "shll" | "shlw" | "shlb" | "shl" | "sall" | "salw" | "salb" | "sal" => {
                self.encode_shift(ops, mnemonic, 4)
            }
            "shrl" | "shrw" | "shrb" | "shr" => self.encode_shift(ops, mnemonic, 5),
            "sarl" | "sarw" | "sarb" | "sar" => self.encode_shift(ops, mnemonic, 7),
            "roll" | "rolw" | "rolb" | "rol" => self.encode_shift(ops, mnemonic, 0),
            "rorl" | "rorw" | "rorb" | "ror" => self.encode_shift(ops, mnemonic, 1),

            // (The double-precision shifts are rows of the shared table,
            // with their 16-bit and memory forms.)

            // Sign extension. Each name is one width, whatever the code
            // segment's: in 16-bit code `cbw` is `98` and `cwde` is `66
            // 98`. (They were written as 32-bit code has them and left at
            // that, so real-mode `cbw` extended `%ax` into `%eax` and
            // `cwd` did what `cdq` does.)
            "cltd" | "cdq" => {
                self.sized_op = true;
                self.bytes.push(0x99);
                Ok(())
            }
            "cwtl" | "cwde" => {
                self.sized_op = true;
                self.bytes.push(0x98);
                Ok(())
            }
            "cbtw" | "cbw" => {
                self.sized_op = true;
                self.bytes.extend_from_slice(&[0x66, 0x98]);
                Ok(())
            }
            "cwtd" | "cwd" => {
                self.sized_op = true;
                self.bytes.extend_from_slice(&[0x66, 0x99]);
                Ok(())
            }

            // Byte swap
            "bswapl" | "bswap" => self.encode_bswap(ops),

            // Bit operations
            "lzcntl" | "tzcntl" => self.encode_bit_count(ops, mnemonic),
            "popcnt" | "popcntw" | "popcntl" => {
                self.sized_op = true;
                self.encode_via_x64(instr)
            }
            "bsrl" | "bsfl" | "bsr" | "bsf" => self.encode_bsr_bsf(ops, mnemonic),
            "bsrw" | "bsfw" => self.encode_bsr_bsf_16(ops, mnemonic),
            "bt" | "bts" | "btr" | "btc" | "btw" | "btsw" | "btrw" | "btcw" | "btl" | "btsl"
            | "btrl" | "btcl" => self.encode_bt(ops, mnemonic),

            // Conditional set
            "sete" | "setz" | "setne" | "setnz" | "setl" | "setle" | "setg" | "setge" | "setb"
            | "setc" | "setbe" | "seta" | "setae" | "setnc" | "setnp" | "setp" | "sets"
            | "setns" | "seto" | "setno" => self.encode_setcc(ops, mnemonic),

            // Conditional move. Route every `cmov*` spelling to encode_cmovcc,
            // which validates the condition through cc_from_mnemonic (the single
            // source of truth shared with jCC/setCC) and strips/infers the width
            // suffix. GAS accepts all 30 condition aliases with any suffix
            // (cmovpel, cmovnael, cmovngl, ...) plus the bare ambiguous cmovl
            // (less) and cmovnl (not-less). The old explicit dispatch list omitted
            // the aliases and cmovnl, so they failed to assemble even though the
            // x86-64 backend and cc_from_mnemonic accept them; the i686 select-
            // diamond cmov fold can emit any condition the codegen's jCC uses.
            // encode_cmovcc's suffix guard only strips a trailing w/l when the
            // remaining stem is a valid condition, so cmovl/cmovnl keep their `l`
            // as the condition and infer width from the destination. A prefix
            // guard keeps i686 at GAS parity and still fails closed on a typo
            // (cc_from_mnemonic returns Err for an unknown condition).
            m if m.starts_with("cmov") => self.encode_cmovcc(ops, m),

            // Jumps
            // `jmpl` is the explicit 32-bit-operand spelling; in 32-bit
            // mode it is the SAME encoding as `jmp` (pmjump.S: `jmpl *%eax`
            // = ff e0). GAS accepts both spellings interchangeably here.
            // `jmp $segment, $offset` and `call $segment, $offset` are the
            // far branches under their other names (GNU as).
            "jmp" | "jmpw" | "jmpl"
                if matches!(
                    ops.as_slice(),
                    [Operand::Immediate(_), Operand::Immediate(_)]
                ) =>
            {
                self.encode_far_branch(ops, mnemonic, "jmp")
            }
            "call" | "callw" | "calll"
                if matches!(
                    ops.as_slice(),
                    [Operand::Immediate(_), Operand::Immediate(_)]
                ) =>
            {
                self.encode_far_branch(ops, mnemonic, "call")
            }
            // `jmpl` says 32 bits, which 16-bit code has to be told: `jmpl
            // *(%bx)` is `66 ff 27` there. (It came out as plain `jmp`.)
            "jmp" | "jmpl" => {
                if mnemonic == "jmpl" {
                    gp_integer::check_long_branch(ops, "jmp")?;
                    self.sized_op = true;
                }
                self.encode_jmp(ops)
            }
            // `jmpw` with an indirect target: `66 FF /4`. (With a label it
            // would be a 16-bit direct jump, which nothing here relaxes.)
            "jmpw" if !matches!(ops.as_slice(), [Operand::Label(_)]) => {
                self.sized_op_callw = true;
                let result = self.encode_jmp(ops);
                self.sized_op_callw = false;
                result
            }
            "je" | "jz" | "jne" | "jnz" | "jl" | "jle" | "jg" | "jge" | "jb" | "jbe" | "ja"
            | "jae" | "js" | "jns" | "jo" | "jno" | "jp" | "jnp" | "jc" | "jnc" => {
                self.encode_jcc(ops, mnemonic)
            }
            // GAS accepts every canonical and negated condition-code alias:
            // jna/jnbe, jng/jnle, jnge/jnl, jpe/jpo, etc.  Keep this guarded
            // fallback next to the explicit hot set so future aliases are handled
            // without routing non-Jcc mnemonics such as jmp/jecxz/loop here.
            _ if mnemonic.starts_with('j')
                && mnemonic.len() > 1
                && cc_from_mnemonic(&mnemonic[1..]).is_ok() =>
            {
                self.encode_jcc(ops, mnemonic)
            }
            // jecxz/jcxz - short jump only (no long form)
            "jecxz" | "jcxz" => {
                if ops.len() != 1 {
                    return Err("jecxz requires 1 operand".to_string());
                }
                match &ops[0] {
                    Operand::Label(_) => {
                        // The short-jump patch pass resolves the target
                        // (R_386_PC8 for undefined targets, a folded
                        // displacement for locals), including the prefix.
                        // E3 selects CX or ECX through the address-size
                        // attribute, not the operand-size attribute.
                        if (mnemonic == "jcxz") != self.code16 {
                            self.bytes.push(0x67);
                        }
                        self.bytes.extend_from_slice(&[0xE3, 0x00]);
                        Ok(())
                    }
                    _ => Err("jecxz requires label operand".to_string()),
                }
            }
            // `loop`, `loope`/`loopz`, `loopne`/`loopnz`: short jump only
            // (the same patch-pass law as jecxz above). The count is `%ecx`
            // or `%cx` as the address size has it; a letter that names the
            // other one is the address-size prefix (`loopw` in 32-bit code,
            // `loopl` in 16-bit code: `67 e2`).
            m if crate::backend::x86::assembler::parser::loop_opcode(m)
                .is_some_and(|(_, size)| size != Some(b'q')) =>
            {
                let (opcode, size) =
                    crate::backend::x86::assembler::parser::loop_opcode(m).unwrap_or((0xE2, None));
                let [Operand::Label(_)] = ops.as_slice() else {
                    return Err(format!("{m} requires label operand"));
                };
                let other = if self.code16 { b'l' } else { b'w' };
                if size == Some(other) {
                    self.bytes.push(0x67);
                }
                self.bytes.extend_from_slice(&[opcode, 0x00]);
                Ok(())
            }

            // Call/return
            // `calll` is the explicit 32-bit-operand-size spelling; in
            // 32-bit mode it is the plain CALL encoding (kernel realmode
            // wakeup_asm.S/copy.S use it from .code16 files to force a
            // 4-byte return address).
            "call" | "calll" | "callw" => {
                self.sized_op_callw = mnemonic == "callw";
                // `calll` in .code16 selects the 32-bit form: 66 E8 rel32
                // (wakeup_asm.S uses it to force a 4-byte return address).
                // Plain `call` is the mode-default width: rel16 in .code16,
                // but in `.code16gcc` GCC's -m16 convention makes the
                // unsuffixed call 32-bit (66 E8 rel32, 4-byte return slot) —
                // the boot asm's retl/calll and bioscall.S's esp-relative
                // argument reads depend on it. `callw` is the explicit
                // 16-bit spelling everywhere (e8 rel16). sized_op routes the
                // width through encode_call + the prefix inversion.
                if mnemonic == "calll" {
                    gp_integer::check_long_branch(ops, "call")?;
                }
                if mnemonic == "calll" || (self.code16 && self.code16gcc && mnemonic == "call") {
                    self.sized_op = true;
                }
                self.encode_call(ops)
            }
            // `retl` = explicit 32-bit near return (same C3 byte in 32-bit
            // mode); `retw` = 16-bit near return (66 C3).
            "ret" | "retl" | "retw" => {
                // Width follows the suffix. .code32: retw = 66 C3, ret/retl
                // = C3. .code16 (via the prefix inversion): retl marks
                // sized_op -> 66 C3 (retl); ret/retw stay C3. GAS verified.
                // .code16gcc: the UNSUFFIXED ret is 32-bit (66 C3) — GCC's
                // -m16 ABI, matching the calll-sized return slot; a plain C3
                // there pops only 2 of the 4 pushed bytes and destroys the
                // stack (observed: boot died at the first function return).
                if mnemonic == "retw" {
                    self.sized_op = true;
                    self.bytes.push(0x66);
                }
                if mnemonic == "retl" || (self.code16 && self.code16gcc && mnemonic == "ret") {
                    self.sized_op = true;
                }
                if ops.is_empty() {
                    self.bytes.push(0xC3);
                } else if let [Operand::Immediate(ImmediateValue::Integer(val))] = ops.as_slice() {
                    // GAS accepts the union of signed and unsigned 16-bit
                    // values; truncating anything else changes stack cleanup.
                    // In 32-bit GAS, hexadecimal 32-bit sign extensions
                    // such as 0xffffffff are also accepted as signed imm16.
                    let signed_32_alias = (0xffff_8000..=0xffff_ffff).contains(val);
                    if !(-32768..=65535).contains(val) && !signed_32_alias {
                        return Err("ret immediate out of range".to_string());
                    }
                    self.bytes.push(0xC2);
                    self.bytes.extend_from_slice(&(*val as u16).to_le_bytes());
                } else {
                    return Err("unsupported ret operand".to_string());
                }
                Ok(())
            }
            // Far branches.
            "ljmp" | "ljmpw" | "ljmpl" => self.encode_ljmp(ops, mnemonic),
            "lcall" | "lcallw" | "lcalll" => self.encode_lcall(ops, mnemonic),
            // Far return
            // IRET / IRETD. Real-mode boot code returns from BIOS interrupts
            // with these (arch/x86/boot/*.S). `iretw` is the explicit 16-bit
            // spelling and equals the default in .code16; `iretl` forces the
            // 32-bit form, which in 16-bit mode needs the 0x66 override --
            // supplied by the `.code16` prefix inversion, so only the size
            // choice is recorded here.
            "iret" => {
                if !ops.is_empty() {
                    return Err("iret takes no operands".to_string());
                }
                // The unsuffixed form returns through a frame of the code
                // segment's own size: plain CF in 32-bit code (IRET32) and
                // in 16-bit code (IRET16) alike. No size is chosen, so the
                // 16-bit inversion leaves it alone -- marked as sized, a
                // real-mode `iret` came out as `66 cf`, which pops a
                // 32-bit frame.
                self.bytes.push(0xCF);
                Ok(())
            }
            "iretw" => {
                if !ops.is_empty() {
                    return Err("iretw takes no operands".to_string());
                }
                self.sized_op = true;
                self.bytes.push(0x66); // "16-bit operand" in 32-bit terms
                self.bytes.push(0xCF);
                Ok(())
            }
            "iretl" | "iretd" => {
                if !ops.is_empty() {
                    return Err("iretl takes no operands".to_string());
                }
                self.sized_op = true;
                self.bytes.push(0xCF);
                Ok(())
            }
            "lretw" => {
                self.sized_op = true;
                self.bytes.push(0x66);
                if ops.is_empty() {
                    self.bytes.push(0xCB);
                } else if let Some(Operand::Immediate(ImmediateValue::Integer(val))) = ops.first() {
                    self.bytes.push(0xCA);
                    self.bytes.extend_from_slice(&(*val as u16).to_le_bytes());
                } else {
                    return Err("unsupported lretw operand".to_string());
                }
                Ok(())
            }
            "lret" | "lretl" => {
                // `lret` follows the current mode's default width, `lretl`
                // forces 32-bit; both are the no-prefix form in 32-bit terms.
                // Under `.code16gcc` the bare one is 32 bits wide too.
                if mnemonic == "lretl" || self.code16gcc {
                    self.sized_op = true;
                }
                if ops.is_empty() {
                    self.bytes.push(0xCB);
                } else if let Some(Operand::Immediate(ImmediateValue::Integer(val))) = ops.first() {
                    self.bytes.push(0xCA);
                    self.bytes.extend_from_slice(&(*val as u16).to_le_bytes());
                } else {
                    return Err("unsupported lret operand".to_string());
                }
                Ok(())
            }
            // 64-bit far return (in .code64 sections, encoded with REX.W prefix)
            "lretq" => {
                self.bytes.extend_from_slice(&[0x48, 0xCB]); // REX.W + lret
                Ok(())
            }

            // No-ops and misc
            "nop" => {
                if ops.is_empty() {
                    self.bytes.push(0x90);
                    return Ok(());
                }
                // `nop r/m32` is the multi-byte NOP (0F 1F /0) — a bare 0x90
                // silently dropped the operand the caller asked to encode.
                match &ops[0] {
                    Operand::Register(reg) => {
                        let num = reg_num(&reg.name).ok_or("bad register")?;
                        // Width from the register itself (GAS 2.47:
                        // `nop %ax` = 66 0f 1f c0, `nop %eax` = 0f 1f c0;
                        // in 16-bit code the other way round).
                        self.sized_op = true;
                        if matches!(
                            reg.name.as_str(),
                            "ax" | "bx" | "cx" | "dx" | "sp" | "bp" | "si" | "di"
                        ) {
                            self.bytes.push(0x66);
                        }
                        self.bytes.extend_from_slice(&[0x0F, 0x1F]);
                        self.bytes.push(self.modrm(3, 0, num));
                        Ok(())
                    }
                    Operand::Memory(mem) => {
                        self.bytes.extend_from_slice(&[0x0F, 0x1F]);
                        self.encode_modrm_mem(0, mem)
                    }
                    _ => Err("unsupported nop operand".to_string()),
                }
            }
            "ud2" => {
                self.bytes.extend_from_slice(&[0x0F, 0x0B]);
                Ok(())
            }
            "pause" => {
                self.bytes.extend_from_slice(&[0xF3, 0x90]);
                Ok(())
            }
            "mfence" => {
                self.bytes.extend_from_slice(&[0x0F, 0xAE, 0xF0]);
                Ok(())
            }
            "lfence" => {
                self.bytes.extend_from_slice(&[0x0F, 0xAE, 0xE8]);
                Ok(())
            }
            "sfence" => {
                self.bytes.extend_from_slice(&[0x0F, 0xAE, 0xF8]);
                Ok(())
            }
            "clflush" => self.encode_clflush(ops),
            "ldmxcsr" => self.encode_sse_mem_only(ops, 2),
            "stmxcsr" => self.encode_sse_mem_only(ops, 3),
            "int" => self.encode_int(ops),
            "cpuid" => {
                self.bytes.extend_from_slice(&[0x0F, 0xA2]);
                Ok(())
            }
            "rdtsc" => {
                self.bytes.extend_from_slice(&[0x0F, 0x31]);
                Ok(())
            }
            "rdtscp" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xF9]);
                Ok(())
            }
            // RDPID: F3 0F C7 /7 — operand is r32 in 32-bit mode (kernel
            // vdso32 vgetcpu uses `rdpid %ecx`).
            "rdpid" => match ops.as_slice() {
                [Operand::Register(r)] => {
                    let num = reg_num(&r.name).ok_or("rdpid: bad register")?;
                    self.bytes.push(0xF3);
                    self.bytes.extend_from_slice(&[0x0F, 0xC7]);
                    self.bytes.push(0xC0 | (7 << 3) | num);
                    Ok(())
                }
                _ => Err("rdpid requires one register operand".to_string()),
            },
            "xgetbv" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xD0]);
                Ok(())
            }
            "syscall" => {
                self.bytes.extend_from_slice(&[0x0F, 0x05]);
                Ok(())
            }
            "sysenter" => {
                self.bytes.extend_from_slice(&[0x0F, 0x34]);
                Ok(())
            }
            "hlt" => {
                self.bytes.push(0xF4);
                Ok(())
            }
            "emms" => {
                self.bytes.extend_from_slice(&[0x0F, 0x77]);
                Ok(())
            }
            "cmpxchg8b" => self.encode_cmpxchg8b(ops),
            "rdmsr" => {
                self.bytes.extend_from_slice(&[0x0F, 0x32]);
                Ok(())
            }
            "wrmsr" => {
                self.bytes.extend_from_slice(&[0x0F, 0x30]);
                Ok(())
            }
            "rdpmc" => {
                self.bytes.extend_from_slice(&[0x0F, 0x33]);
                Ok(())
            }
            "wbinvd" => {
                self.bytes.extend_from_slice(&[0x0F, 0x09]);
                Ok(())
            }
            // VMX/SEV hypercalls: the kernel's .code32 compressed-boot and
            // SEV-ES paths issue `vmcall` (0F 01 C1) / `vmmcall`
            // (0F 01 D9) — fixed no-operand opcodes, identical encoding in
            // 32- and 64-bit modes.
            "vmcall" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xC1]);
                Ok(())
            }
            "vmmcall" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xD9]);
                Ok(())
            }
            // SMAP (kernel uaccess), UAO/SEV dispatchers, PKRU, SERIALIZE,
            // WBNOINVD — fixed no-operand `0F 01 xx` / `F3 0F 09` forms,
            // identical bytes in 32-bit mode (GAS 2.47 byte-probed:
            // `clac` = 0f01ca, `stac` = 0f01cb, `serialize` = 0f01e8,
            // `rdpkru` = 0f01ee, `wrpkru` = 0f01ef, `enclu` = 0f01d7,
            // `encls` = 0f01cf, `enclv` = 0f01c0, `wbnoinvd` = f30f09).
            // The UINTR forms (clui/stui/testui) do NOT exist in 32-bit
            // mode — GAS rejects them, so this match intentionally falls
            // through to "unhandled" for those.
            "clac" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xCA]);
                Ok(())
            }
            "stac" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xCB]);
                Ok(())
            }
            "serialize" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xE8]);
                Ok(())
            }
            "rdpkru" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xEE]);
                Ok(())
            }
            "wrpkru" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xEF]);
                Ok(())
            }
            "enclu" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xD7]);
                Ok(())
            }
            "encls" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xCF]);
                Ok(())
            }
            "enclv" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xC0]);
                Ok(())
            }
            "wbnoinvd" => {
                self.bytes.extend_from_slice(&[0xF3, 0x0F, 0x09]);
                Ok(())
            }
            // MONITOR/MONITORX/MWAIT/MWAITX (implicit operands).  The
            // 32-bit address-size law is the INVERSE of the 64-bit one:
            // the mode default is already 32 bits, so a 32-bit hint emits
            // NO 0x67 and a 16-bit hint emits 0x67 (GAS 2.47:
            // `monitor' = 0f01c8, `monitor %eax,%ecx,%edx' = 0f01c8,
            // `monitor %ax,%ecx,%edx' = 670f01c8; `monitorx' family =
            // 0f01fa/0f01fb with the same hint rule).  Only %eax/%ax are
            // accepted as the monitor-family hint (GAS rejects %ebx/%ecx
            // first operands with "operand type mismatch"); MWAIT/MWAITX
            // tolerate 32-bit-class hint spellings but their bytes never
            // change and a 16-bit spelling is rejected.
            "monitor" | "monitorx" => {
                let ext = if mnemonic == "monitor" { 0xC8 } else { 0xFA };
                // GAS 2.47 --32 matrix (byte-probed): either the bare form
                // or EXACTLY three register operands whose FIRST is %eax/%ax
                // (32-bit hint: no 0x67; 16-bit hint: 0x67) and whose
                // trailing two are 32-bit-class spellings (`monitor
                // %ax,%cx,%dx' is rejected — only %ecx/%edx-class names).
                // Partial hints (1 or 2 operands) are rejected.
                match ops.len() {
                    0 => {
                        self.bytes.extend_from_slice(&[0x0F, 0x01, ext]);
                        Ok(())
                    }
                    3 => {
                        let names: Vec<String> = ops
                            .iter()
                            .filter_map(|op| match op {
                                Operand::Register(r) => Some(r.name.to_ascii_lowercase()),
                                _ => None,
                            })
                            .collect();
                        // The implicit register NUMBERS are exact per
                        // template (GAS 2.47 matrix probes): slots are
                        // (eax|ax, ecx, edx) — `monitor %eax,%ecx,%ebx`
                        // and `monitor %eax,%ebx,%ecx` are "operand type
                        // mismatch" (slot 2 must be register 2), and the
                        // trailing slots have no 16-bit spellings in
                        // 32-bit mode (`monitor %eax,%cx,%edx` rejected).
                        if names.len() != 3
                            || !matches!(names[0].as_str(), "eax" | "ax")
                            || names[1] != "ecx"
                            || names[2] != "edx"
                        {
                            return Err(format!("operand type mismatch for `{mnemonic}'"));
                        }
                        // The 0x67 encodes the 16-bit hint register's
                        // address size, which is only NON-default in
                        // 32-bit mode: `monitor %ax,%ecx,%edx` = 67 0f 01
                        // c8 in .code32 but 0f 01 c8 in .code16, while the
                        // 32-bit spelling needs the byte in .code16 (67 0f
                        // 01 c8, probed) and none in .code32. The byte is
                        // template-forced and pushed here in either code:
                        // the address-size word on top of it then rejects
                        // (`addr16 monitor %ax, ..` in 32-bit code,
                        // `addr32 monitor %eax, ..` in 16-bit code), and
                        // the 16-bit fixup puts it in canonical position.
                        if (names[0] == "ax") != self.code16 {
                            self.bytes.push(0x67);
                        }
                        self.bytes.extend_from_slice(&[0x0F, 0x01, ext]);
                        Ok(())
                    }
                    _ => Err(format!("operand type mismatch for `{mnemonic}'")),
                }
            }
            "mwait" | "mwaitx" => {
                let ext = if mnemonic == "mwait" { 0xC9 } else { 0xFB };
                // Pinned implicit spellings (GAS 2.47 --32): MWAIT takes
                // exactly (%eax,%ecx), MWAITX exactly (%eax,%ecx,%ebx);
                // other registers, 16-bit spellings and partial hints are
                // rejected.
                let expected: &[&str] = if mnemonic == "mwait" {
                    &["eax", "ecx"]
                } else {
                    &["eax", "ecx", "ebx"]
                };
                match ops.len() {
                    0 => {
                        self.bytes.extend_from_slice(&[0x0F, 0x01, ext]);
                        Ok(())
                    }
                    n if n == expected.len() => {
                        let names: Vec<String> = ops
                            .iter()
                            .filter_map(|op| match op {
                                Operand::Register(r) => Some(r.name.to_ascii_lowercase()),
                                _ => None,
                            })
                            .collect();
                        if names.len() == expected.len()
                            && names.iter().zip(expected).all(|(a, b)| a == b)
                        {
                            self.bytes.extend_from_slice(&[0x0F, 0x01, ext]);
                            Ok(())
                        } else {
                            Err(format!("register type mismatch for `{mnemonic}'"))
                        }
                    }
                    _ => Err(format!("operand type mismatch for `{mnemonic}'")),
                }
            }
            // WAIT-aware UAO extensions (GAS 2.47 byte-probed in 32-bit
            // mode): `umonitor %eax' = f30faef0 (modrm /r with the GPR),
            // 16-bit hints take 0x67 (`umonitor %ax' = 67f30faef0);
            // `tpause %eax' = 660faef0 and `umwait %eax' = f20faef0 take
            // 32-bit registers only (a 16-bit spelling is rejected).
            "umonitor" => {
                let reg = match ops.first() {
                    Some(Operand::Register(r)) => r,
                    _ => return Err("umonitor requires a register operand".to_string()),
                };
                let n = reg.name.to_ascii_lowercase();
                let num = reg_num(&n).ok_or("umonitor: bad register")?;
                let is_16 = matches!(
                    n.as_str(),
                    "ax" | "bx" | "cx" | "dx" | "si" | "di" | "bp" | "sp"
                );
                let is_32 = matches!(
                    n.as_str(),
                    "eax" | "ebx" | "ecx" | "edx" | "esi" | "edi" | "ebp" | "esp"
                );
                if !is_16 && !is_32 {
                    return Err(format!("operand type mismatch for `umonitor'"));
                }
                // Address-size law mirrors the monitor family above: the
                // 16-bit spelling's 0x67 is non-default only in .code32
                // (67 f3 0f ae f0), the 32-bit spelling's only in .code16.
                if is_16 != self.code16 {
                    self.bytes.push(0x67);
                }
                self.bytes.extend_from_slice(&[0xF3, 0x0F, 0xAE]);
                self.bytes.push(self.modrm(3, 6, num));
                Ok(())
            }
            // (`tpause` and `umwait` are rows of the shared table, with the
            // form that names the deadline's registers: `tpause %ecx, %edx,
            // %eax`. An arm here took the first operand of any three, and
            // `tpause %ecx, %ecx, %eax` with it.)
            // RDRAND/RDSEED (0F C7 /6, /7): the SEV boot path draws
            // randomness in .code32.  Register form only (the only form
            // the ISA defines); %ax sizes take the 66 prefix, 32-bit
            // register names encode bare — no REX in i686.
            "rdrand" | "rdrandl" => self.encode_rdrand_rdseed(ops, 6),
            "rdrandw" => self.encode_rdrand_rdseed(ops, 6),
            "rdseed" | "rdseedl" => self.encode_rdrand_rdseed(ops, 7),
            "rdseedw" => self.encode_rdrand_rdseed(ops, 7),
            "invlpg" => self.encode_invlpg(ops),
            "sgdt" | "sgdtl" | "sidt" | "sidtl" | "lgdt" | "lgdtl" | "lidt" | "lidtl" => {
                self.encode_system_table(ops, mnemonic)
            }
            // (The 0F 00 and 0F 01 words -- `sldt`, `str`, `lldt`, `ltr`,
            // `verr`, `verw`, `smsw`, `lmsw` -- and `lar`/`lsl` are rows of
            // the shared table: head_64.S runs `lldt %ax` / `ltr %ax` in its
            // .code32 startup path, which is `0f 00 d0` / `0f 00 d8`, with no
            // operand-size prefix whatever the register is called.)

            // A prefix word that is the whole statement is its byte (e.g.
            // from "rep; nop" split on semicolon). Every prefix word, as in
            // GNU as: `lock` and the `rep`s were, the others were "no such
            // instruction". The size words are a 0x66 or a 0x67 whichever
            // size they name and whatever the code's own is.
            word if ops.is_empty() && is_prefix_word(word) => {
                let byte = lone_prefix_byte(word)?;
                self.bytes.push(byte);
                Ok(())
            }

            // (Port input and output are rows of the shared table.)

            // Atomic exchange
            "xchgb" | "xchgw" | "xchgl" | "xchg" => self.encode_xchg(ops, mnemonic),

            // Lock-prefixed atomics
            "cmpxchgb" | "cmpxchgw" | "cmpxchgl" | "cmpxchg" => self.encode_cmpxchg(ops, mnemonic),
            "xaddb" | "xaddw" | "xaddl" | "xadd" => self.encode_xadd(ops, mnemonic),

            // SSE/SSE2 floating-point
            "movss" => self.encode_sse_rr_rm(ops, &[0xF3, 0x0F, 0x10], &[0xF3, 0x0F, 0x11]),
            "movsd" => self.encode_sse_rr_rm(ops, &[0xF2, 0x0F, 0x10], &[0xF2, 0x0F, 0x11]),
            "movd" => self.encode_movd(ops),
            "movq" => self.encode_movq(ops),
            "movdqu" => self.encode_sse_rr_rm(ops, &[0xF3, 0x0F, 0x6F], &[0xF3, 0x0F, 0x7F]),
            "movupd" => self.encode_sse_rr_rm(ops, &[0x66, 0x0F, 0x10], &[0x66, 0x0F, 0x11]),
            "movups" => self.encode_sse_rr_rm(ops, &[0x0F, 0x10], &[0x0F, 0x11]),
            "movaps" => self.encode_sse_rr_rm(ops, &[0x0F, 0x28], &[0x0F, 0x29]),
            "movdqa" => self.encode_sse_rr_rm(ops, &[0x66, 0x0F, 0x6F], &[0x66, 0x0F, 0x7F]),
            // Half-width moves have a DISTINCT store row (0F 13/17, and the
            // 66-prefixed SSE2 pair), not a flipped load row: the store keeps
            // the register in ModRM.reg and the memory operand in ModRM.r/m.
            // Routing them through the single-opcode `encode_sse_op` left
            // `movlps %xmm0, (%eax)` (valid GAS) unassemblable.
            // Between two registers the opcodes of `movlps` and `movhps` are
            // `movhlps` and `movlhps` (which `movhps %xmm1, %xmm2` was
            // assembled to); the half moves are to or from memory.
            "movlps" | "movhps" | "movlpd" | "movhpd"
                if matches!(&ops[..], [Operand::Register(_), Operand::Register(_)]) =>
            {
                Err(format!("operand type mismatch for `{mnemonic}'"))
            }
            "movlps" => self.encode_sse_rr_rm(ops, &[0x0F, 0x12], &[0x0F, 0x13]),
            "movhps" => self.encode_sse_rr_rm(ops, &[0x0F, 0x16], &[0x0F, 0x17]),
            "movlpd" => self.encode_sse_rr_rm(ops, &[0x66, 0x0F, 0x12], &[0x66, 0x0F, 0x13]),
            "movhpd" => self.encode_sse_rr_rm(ops, &[0x66, 0x0F, 0x16], &[0x66, 0x0F, 0x17]),

            // Non-temporal stores
            "movnti" | "movntil" => self.encode_movnti(ops),
            "movntq" => self.encode_sse_store_only(ops, &[0x0F, 0xE7]),
            "movntdq" => self.encode_sse_store_only(ops, &[0x66, 0x0F, 0xE7]),

            "addsd" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0x58]),
            "subsd" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0x5C]),
            "mulsd" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0x59]),
            "divsd" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0x5E]),
            "addss" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0x58]),
            "subss" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0x5C]),
            "mulss" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0x59]),
            "divss" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0x5E]),
            "sqrtsd" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0x51]),
            "sqrtss" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0x51]),
            "sqrtps" => self.encode_sse_op(ops, &[0x0F, 0x51]),
            "sqrtpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x51]),
            "rsqrtss" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0x52]),
            "rsqrtps" => self.encode_sse_op(ops, &[0x0F, 0x52]),
            "rcpss" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0x53]),
            "rcpps" => self.encode_sse_op(ops, &[0x0F, 0x53]),
            "maxsd" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0x5F]),
            "maxss" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0x5F]),
            "minsd" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0x5D]),
            "minss" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0x5D]),
            "maxps" => self.encode_sse_op(ops, &[0x0F, 0x5F]),
            "minps" => self.encode_sse_op(ops, &[0x0F, 0x5D]),
            "maxpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x5F]),
            "minpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x5D]),
            "cvttpd2dq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xE6]),
            "ucomisd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x2E]),
            "ucomiss" => self.encode_sse_op(ops, &[0x0F, 0x2E]),
            "comisd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x2F]),
            "comiss" => self.encode_sse_op(ops, &[0x0F, 0x2F]),
            "xorpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x57]),
            "xorps" => self.encode_sse_op(ops, &[0x0F, 0x57]),
            "andpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x54]),
            "andps" => self.encode_sse_op(ops, &[0x0F, 0x54]),
            "andnpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x55]),
            "andnps" => self.encode_sse_op(ops, &[0x0F, 0x55]),
            "orpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x56]),
            "orps" => self.encode_sse_op(ops, &[0x0F, 0x56]),
            "unpcklps" => self.encode_sse_op(ops, &[0x0F, 0x14]),
            "unpckhps" => self.encode_sse_op(ops, &[0x0F, 0x15]),
            "unpcklpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x14]),
            "unpckhpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x15]),
            "shufps" => self.encode_sse_op_imm8(ops, &[0x0F, 0xC6]),
            "shufpd" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0xC6]),
            "cmpsd" => self.encode_sse_op_imm8(ops, &[0xF2, 0x0F, 0xC2]),
            "cmpss" => self.encode_sse_op_imm8(ops, &[0xF3, 0x0F, 0xC2]),
            "cmppd" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0xC2]),
            "cmpps" => self.encode_sse_op_imm8(ops, &[0x0F, 0xC2]),
            "pclmulqdq" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x44]),

            // AES-NI
            "aesenc" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0xDC]),
            "aesenclast" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0xDD]),
            "aesdec" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0xDE]),
            "aesdeclast" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0xDF]),
            // SSE4.2 CRC32 (F2 0F 38 F0/F1): dst = the accumulating CRC
            // register (reg field), src = r/m. AT&T operand order matches the
            // SSE convention used here: ops = [src, dst]. Byte form F0 takes
            // r/m8; word form prefixes 66+F2; the 64-bit form (crc32q) needs
            // REX.W and is unavailable on i686.
            // The source says how wide the operation is, and a word or a
            // doubleword is a choice 16-bit code inverts: `crc32w (%bx),
            // %ebp` has no prefix there and `crc32l` has one (they had it
            // the other way round). Where nothing says it -- no suffix, a
            // source in memory -- it is the mode's own width, as in GNU as:
            // `crc32 (%bx), %ebp` has no prefix in either mode.
            "crc32b" | "crc32w" | "crc32l" | "crc32" => {
                self.sized_op = match ops.first() {
                    Some(Operand::Register(r)) => reg_size(&r.name) != 1,
                    _ => matches!(mnemonic, "crc32w" | "crc32l"),
                };
                self.encode_via_x64(instr)
            }
            "aesimc" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0xDB]),
            "aeskeygenassist" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0xDF]),

            // SSE conversions (32-bit integer operand size for i686).
            // 0x2D converts with the current rounding mode, 0x2C
            // TRUNCATES — cvtsd2si/cvtss2si are distinct instructions
            // from cvttsd2si/cvttss2si and must never share the 0x2C row
            // (the old lumped arm miscompiled every round-to-nearest
            // convert as a truncation; _mm_cvtsd_si32 etc.).
            "cvtsd2ss" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0x5A]),
            "cvtss2sd" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0x5A]),
            "cvtsi2sdl" | "cvtsi2sd" => self.encode_sse_cvt_gp_to_xmm(ops, &[0xF2, 0x0F, 0x2A]),
            "cvtsi2ssl" | "cvtsi2ss" => self.encode_sse_cvt_gp_to_xmm(ops, &[0xF3, 0x0F, 0x2A]),
            "cvttsd2sil" | "cvttsd2si" => self.encode_sse_cvt_xmm_to_gp(ops, &[0xF2, 0x0F, 0x2C]),
            "cvtsd2sil" | "cvtsd2si" => self.encode_sse_cvt_xmm_to_gp(ops, &[0xF2, 0x0F, 0x2D]),
            "cvttss2sil" | "cvttss2si" => self.encode_sse_cvt_xmm_to_gp(ops, &[0xF3, 0x0F, 0x2C]),
            "cvtss2sil" | "cvtss2si" => self.encode_sse_cvt_xmm_to_gp(ops, &[0xF3, 0x0F, 0x2D]),
            "cvtps2pd" => self.encode_sse_op(ops, &[0x0F, 0x5A]),
            "cvtpd2ps" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x5A]),
            "cvtdq2ps" => self.encode_sse_op(ops, &[0x0F, 0x5B]),
            "cvtps2dq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x5B]),
            "cvttps2dq" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0x5B]),
            "cvtdq2pd" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0xE6]),
            "cvtpd2dq" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0xE6]),

            // SSE packed integer
            // SHA-NI (same encodings as the x86-64 table; all NP, no 0x66).
            // sha256rnds2 has an implicit third operand, %xmm0: accept the
            // 2-operand spelling and the explicit leading %xmm0 form that the
            // i686 codegen emits, exactly as the x86-64 encoder does.
            "sha1rnds4" => self.encode_sse_op_imm8(ops, &[0x0F, 0x3A, 0xCC]),
            "sha1nexte" => self.encode_sse_op(ops, &[0x0F, 0x38, 0xC8]),
            "sha1msg1" => self.encode_sse_op(ops, &[0x0F, 0x38, 0xC9]),
            "sha1msg2" => self.encode_sse_op(ops, &[0x0F, 0x38, 0xCA]),
            "sha256rnds2" => {
                use crate::backend::x86::assembler::encoder::sha256rnds2_operands;
                self.encode_sse_op(sha256rnds2_operands(ops)?, &[0x0F, 0x38, 0xCB])
            }
            "sha256msg1" => self.encode_sse_op(ops, &[0x0F, 0x38, 0xCC]),
            "sha256msg2" => self.encode_sse_op(ops, &[0x0F, 0x38, 0xCD]),
            "mpsadbw" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x42]),
            "gf2p8affineqb" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0xCE]),
            "gf2p8affineinvqb" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0xCF]),
            "pshufw" => self.encode_sse_op_imm8(ops, &[0x0F, 0x70]),
            "pshufd" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x70]),
            "pshuflw" => self.encode_sse_op_imm8(ops, &[0xF2, 0x0F, 0x70]),
            "pshufhw" => self.encode_sse_op_imm8(ops, &[0xF3, 0x0F, 0x70]),
            "pxor" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xEF]),
            "pand" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xDB]),
            "por" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xEB]),
            "pandn" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xDF]),
            "pcmpeqb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x74]),
            "pcmpeqd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x76]),
            "pcmpeqw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x75]),
            "pcmpgtb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x64]),
            "pcmpgtd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x66]),
            "pcmpgtw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x65]),
            // MMX source takes the plain 0F D7 row (GAS 2.47:
            // `pmovmskb %mm5,%eax` = 0f d7 c5); the 66 selects the SSE2 row.
            "pmovmskb"
                if matches!(
                    ops.first(),
                    Some(Operand::Register(r)) if is_mm(&r.name)
                ) =>
            {
                self.encode_sse_cvt_xmm_to_gp(ops, &[0x0F, 0xD7])
            }
            "pmovmskb" => self.encode_sse_cvt_xmm_to_gp(ops, &[0x66, 0x0F, 0xD7]),
            "movmskps" => self.encode_sse_cvt_xmm_to_gp(ops, &[0x0F, 0x50]),
            "movmskpd" => self.encode_sse_cvt_xmm_to_gp(ops, &[0x66, 0x0F, 0x50]),

            // SSE packed arithmetic
            "paddb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xFC]),
            "paddw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xFD]),
            "paddd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xFE]),
            "paddq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xD4]),
            "psubb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xF8]),
            "psubw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xF9]),
            "psubd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xFA]),
            "psubq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xFB]),
            "pmullw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xD5]),
            "pmulld" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x40]),
            "pmulhw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xE5]),
            "pmulhuw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xE4]),
            "pmuludq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xF4]),
            "pmuldq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x28]),
            "pmaddubsw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x04]),
            "paddusb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xDC]),
            "paddusw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xDD]),
            "psubusb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xD8]),
            "psubusw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xD9]),
            "paddsb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xEC]),
            "paddsw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xED]),
            "psubsb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xE8]),
            "psubsw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xE9]),
            "pmaxub" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xDE]),
            "pmaxsw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xEE]),
            "pminub" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xDA]),
            "pminsw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xEA]),
            "pavgb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xE0]),
            "pavgw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xE3]),
            "psadbw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xF6]),
            "pmaddwd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xF5]),
            "psignb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x08]),
            "psignw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x09]),
            "psignd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x0A]),
            "pabsb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x1C]),
            "pabsw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x1D]),
            "pabsd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x1E]),

            // SSE pack/unpack
            "punpcklbw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x60]),
            "punpcklwd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x61]),
            "punpckldq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x62]),
            "punpcklqdq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x6C]),
            "punpckhbw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x68]),
            "punpckhwd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x69]),
            "punpckhdq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x6A]),
            "punpckhqdq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x6D]),
            "packsswb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x63]),
            "packssdw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x6B]),
            "packuswb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x67]),
            "packusdw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x2B]),

            // SSE insert/extract
            "pextrw" => self.encode_pextrw(ops),
            "pinsrw" => self.encode_pinsrw(ops),

            // SSE shifts
            "pslld" => self.encode_sse_shift(ops, &[0x66, 0x0F, 0xF2], 6, &[0x66, 0x0F, 0x72]),
            "psrld" => self.encode_sse_shift(ops, &[0x66, 0x0F, 0xD2], 2, &[0x66, 0x0F, 0x72]),
            "psrad" => self.encode_sse_shift(ops, &[0x66, 0x0F, 0xE2], 4, &[0x66, 0x0F, 0x72]),
            "psllq" => self.encode_sse_shift(ops, &[0x66, 0x0F, 0xF3], 6, &[0x66, 0x0F, 0x73]),
            "psrlq" => self.encode_sse_shift(ops, &[0x66, 0x0F, 0xD3], 2, &[0x66, 0x0F, 0x73]),
            "psllw" => self.encode_sse_shift(ops, &[0x66, 0x0F, 0xF1], 6, &[0x66, 0x0F, 0x71]),
            "psrlw" => self.encode_sse_shift(ops, &[0x66, 0x0F, 0xD1], 2, &[0x66, 0x0F, 0x71]),
            "psraw" => self.encode_sse_shift(ops, &[0x66, 0x0F, 0xE1], 4, &[0x66, 0x0F, 0x71]),
            // pslldq/psrldq: byte shifts (only immediate form)
            "pslldq" => self.encode_sse_byte_shift(ops, 7),
            "psrldq" => self.encode_sse_byte_shift(ops, 3),

            // x87 FPU
            "fldt" => self.encode_x87_mem(ops, &[0xDB], 5),
            "fstpt" => self.encode_x87_mem(ops, &[0xDB], 7),
            "fldl" => self.encode_x87_mem(ops, &[0xDD], 0),
            "flds" => self.encode_x87_mem(ops, &[0xD9], 0),
            "fstpl" => self.encode_x87_mem(ops, &[0xDD], 3),
            "fstps" => self.encode_x87_mem(ops, &[0xD9], 3),
            "fstl" => self.encode_x87_mem(ops, &[0xDD], 2),
            "fsts" => self.encode_x87_mem(ops, &[0xD9], 2),
            "fildl" => self.encode_x87_mem(ops, &[0xDB], 0),
            "fildq" => self.encode_x87_mem(ops, &[0xDF], 5),
            "filds" => self.encode_x87_mem(ops, &[0xDF], 0),
            "fistpl" => self.encode_x87_mem(ops, &[0xDB], 3),
            "fistpq" => self.encode_x87_mem(ops, &[0xDF], 7),
            "fisttpq" => self.encode_x87_mem(ops, &[0xDD], 1),
            "fisttpl" => self.encode_x87_mem(ops, &[0xDB], 1),
            // Note: AT&T syntax swaps the meaning of fsub/fsubr and fdiv/fdivr
            // relative to Intel mnemonics for the *p (pop) forms.
            // GAS: fsubp = DE E1, fsubrp = DE E9, fdivp = DE F1, fdivrp = DE F9
            "faddp" => self.encode_x87_pop_reg(ops, "faddp", 0xC0),
            "fsubp" => self.encode_x87_pop_reg(ops, "fsubp", 0xE0),
            "fsubrp" => self.encode_x87_pop_reg(ops, "fsubrp", 0xE8),
            "fmulp" => self.encode_x87_pop_reg(ops, "fmulp", 0xC8),
            "fdivp" => self.encode_x87_pop_reg(ops, "fdivp", 0xF0),
            "fdivrp" => self.encode_x87_pop_reg(ops, "fdivrp", 0xF8),
            "fchs" => {
                self.bytes.extend_from_slice(&[0xD9, 0xE0]);
                Ok(())
            }
            "fabs" => {
                self.bytes.extend_from_slice(&[0xD9, 0xE1]);
                Ok(())
            }
            "fsqrt" => {
                self.bytes.extend_from_slice(&[0xD9, 0xFA]);
                Ok(())
            }
            "fsin" => {
                self.bytes.extend_from_slice(&[0xD9, 0xFE]);
                Ok(())
            }
            "fcos" => {
                self.bytes.extend_from_slice(&[0xD9, 0xFF]);
                Ok(())
            }
            "fpatan" => {
                self.bytes.extend_from_slice(&[0xD9, 0xF3]);
                Ok(())
            }
            "fptan" => {
                self.bytes.extend_from_slice(&[0xD9, 0xF2]);
                Ok(())
            }
            "fprem" => {
                self.bytes.extend_from_slice(&[0xD9, 0xF8]);
                Ok(())
            }
            "fprem1" => {
                self.bytes.extend_from_slice(&[0xD9, 0xF5]);
                Ok(())
            }
            "frndint" => {
                self.bytes.extend_from_slice(&[0xD9, 0xFC]);
                Ok(())
            }
            "fscale" => {
                self.bytes.extend_from_slice(&[0xD9, 0xFD]);
                Ok(())
            }
            "f2xm1" => {
                self.bytes.extend_from_slice(&[0xD9, 0xF0]);
                Ok(())
            }
            "fyl2x" => {
                self.bytes.extend_from_slice(&[0xD9, 0xF1]);
                Ok(())
            }
            "fyl2xp1" => {
                self.bytes.extend_from_slice(&[0xD9, 0xF9]);
                Ok(())
            }
            "fld1" => {
                self.bytes.extend_from_slice(&[0xD9, 0xE8]);
                Ok(())
            }
            "fldl2e" => {
                self.bytes.extend_from_slice(&[0xD9, 0xEA]);
                Ok(())
            }
            "fldl2t" => {
                self.bytes.extend_from_slice(&[0xD9, 0xE9]);
                Ok(())
            }
            "fldlg2" => {
                self.bytes.extend_from_slice(&[0xD9, 0xEC]);
                Ok(())
            }
            "fldln2" => {
                self.bytes.extend_from_slice(&[0xD9, 0xED]);
                Ok(())
            }
            "fldpi" => {
                self.bytes.extend_from_slice(&[0xD9, 0xEB]);
                Ok(())
            }
            "fldz" => {
                self.bytes.extend_from_slice(&[0xD9, 0xEE]);
                Ok(())
            }
            "fnstsw" => self.encode_fnstsw(ops),
            "fstsw" => self.encode_fstsw(ops),
            "fnstcw" => self.encode_x87_mem(ops, &[0xD9], 7),
            "fstcw" => self.encode_x87_wait_mem(ops, &[0xD9], 7),
            "fldcw" => self.encode_x87_mem(ops, &[0xD9], 5),
            "fwait" | "wait" => {
                self.bytes.push(0x9B);
                Ok(())
            }
            "fnclex" => {
                self.bytes.extend_from_slice(&[0xDB, 0xE2]);
                Ok(())
            }
            "fclex" => {
                self.bytes.push(0x9B);
                self.bytes.extend_from_slice(&[0xDB, 0xE2]);
                Ok(())
            }
            "fninit" => {
                self.bytes.extend_from_slice(&[0xDB, 0xE3]);
                Ok(())
            }
            "finit" => {
                self.bytes.push(0x9B);
                self.bytes.extend_from_slice(&[0xDB, 0xE3]);
                Ok(())
            }
            "ftst" => {
                self.bytes.extend_from_slice(&[0xD9, 0xE4]);
                Ok(())
            }
            "fxam" => {
                self.bytes.extend_from_slice(&[0xD9, 0xE5]);
                Ok(())
            }
            "fnop" => {
                self.bytes.extend_from_slice(&[0xD9, 0xD0]);
                Ok(())
            }
            "fincstp" => {
                self.bytes.extend_from_slice(&[0xD9, 0xF7]);
                Ok(())
            }
            "fdecstp" => {
                self.bytes.extend_from_slice(&[0xD9, 0xF6]);
                Ok(())
            }
            "fcomip" => self.encode_x87_st0_sti(ops, 0xDF, 0xF0, Some(1), "fcomip"),
            "fucomip" => self.encode_x87_st0_sti(ops, 0xDF, 0xE8, Some(1), "fucomip"),
            "fucomi" => self.encode_x87_st0_sti(ops, 0xDB, 0xE8, Some(1), "fucomi"),
            "fucomp" => self.encode_fucomp(ops),
            "fucom" => self.encode_fucom(ops),
            "fld" => self.encode_fld_st(ops),
            "fstp" => self.encode_fstp_st(ops),
            "fxch" => self.encode_fxch(ops),
            "faddl" => self.encode_x87_mem(ops, &[0xDC], 0),
            "fadds" => self.encode_x87_mem(ops, &[0xD8], 0),
            "fsubl" => self.encode_x87_mem(ops, &[0xDC], 4),
            "fsubs" => self.encode_x87_mem(ops, &[0xD8], 4),
            "fmull" => self.encode_x87_mem(ops, &[0xDC], 1),
            "fmuls" => self.encode_x87_mem(ops, &[0xD8], 1),
            "fdivl" => self.encode_x87_mem(ops, &[0xDC], 6),
            "fdivs" => self.encode_x87_mem(ops, &[0xD8], 6),
            "fsubrl" => self.encode_x87_mem(ops, &[0xDC], 5),
            "fdivrl" => self.encode_x87_mem(ops, &[0xDC], 7),
            "fsubrs" => self.encode_x87_mem(ops, &[0xD8], 5),
            "fdivrs" => self.encode_x87_mem(ops, &[0xD8], 7),

            // x87 register-register arithmetic (fadd/fmul/fsub/fdiv with st(i) operands)
            "fadd" => self.encode_x87_arith_reg(ops, 0xD8, 0xDC, 0xC0),
            "fmul" => self.encode_x87_arith_reg(ops, 0xD8, 0xDC, 0xC8),
            "fsub" => self.encode_x87_arith_reg(ops, 0xD8, 0xDC, 0xE0),
            "fdiv" => self.encode_x87_arith_reg(ops, 0xD8, 0xDC, 0xF0),
            // Reversed non-popping forms (D8 /5, D8 /7): st(0) = st(i) op st(0).
            // Required by the x87 top-of-stack binop consumer when the cached
            // value plays the lhs role (st(1) op st(0) computed in st(0)).
            "fsubr" => self.encode_x87_arith_reg(ops, 0xD8, 0xDC, 0xE8),
            "fdivr" => self.encode_x87_arith_reg(ops, 0xD8, 0xDC, 0xF8),

            // x87 additional
            "fxtract" => {
                self.bytes.extend_from_slice(&[0xD9, 0xF4]);
                Ok(())
            }
            "fnstenv" => self.encode_x87_mem(ops, &[0xD9], 6),
            "fstenv" => self.encode_x87_wait_mem(ops, &[0xD9], 6),
            "fldenv" => self.encode_x87_mem(ops, &[0xD9], 4),
            "fnsave" => self.encode_x87_mem(ops, &[0xDD], 6),
            "fsave" => self.encode_x87_wait_mem(ops, &[0xDD], 6),
            "frstor" => self.encode_x87_mem(ops, &[0xDD], 4),
            "ffree" => self.encode_x87_st_i(ops, &[0xDD], 0xC0, "ffree"),
            "fcom" => self.encode_fcom(ops),
            "fcomp" => self.encode_fcomp(ops),
            "fcompp" => {
                self.bytes.extend_from_slice(&[0xDE, 0xD9]);
                Ok(())
            }
            "fucompp" => {
                self.bytes.extend_from_slice(&[0xDA, 0xE9]);
                Ok(())
            }
            "fsincos" => {
                self.bytes.extend_from_slice(&[0xD9, 0xFB]);
                Ok(())
            }
            "fistl" => self.encode_x87_mem(ops, &[0xDB], 2),
            "fists" => self.encode_x87_mem(ops, &[0xDF], 2),
            "fistps" => self.encode_x87_mem(ops, &[0xDF], 3),
            // x87 integer arithmetic and comparison on integer memory
            // operands.  The 16-bit form is the DE /digit block, the 32-bit
            // form the DA /digit block (SDM Vol. 2A, Table 3-8); the digit is
            // the same for both, which is why the two rows differ only in the
            // opcode byte.
            "fiadds" => self.encode_x87_mem(ops, &[0xDE], 0),
            "fiaddl" => self.encode_x87_mem(ops, &[0xDA], 0),
            "fimuls" => self.encode_x87_mem(ops, &[0xDE], 1),
            "fimull" => self.encode_x87_mem(ops, &[0xDA], 1),
            "ficoms" => self.encode_x87_mem(ops, &[0xDE], 2),
            "ficoml" => self.encode_x87_mem(ops, &[0xDA], 2),
            "ficomps" => self.encode_x87_mem(ops, &[0xDE], 3),
            "ficompl" => self.encode_x87_mem(ops, &[0xDA], 3),
            "fisubs" => self.encode_x87_mem(ops, &[0xDE], 4),
            "fisubl" => self.encode_x87_mem(ops, &[0xDA], 4),
            "fisubrs" => self.encode_x87_mem(ops, &[0xDE], 5),
            "fisubrl" => self.encode_x87_mem(ops, &[0xDA], 5),
            "fidivs" => self.encode_x87_mem(ops, &[0xDE], 6),
            "fidivl" => self.encode_x87_mem(ops, &[0xDA], 6),
            "fidivrs" => self.encode_x87_mem(ops, &[0xDE], 7),
            "fidivrl" => self.encode_x87_mem(ops, &[0xDA], 7),
            // x87 conditional moves and the SSE-era compare-into-flags forms.
            "fcmovb" => self.encode_x87_st0_sti(ops, 0xDA, 0xC0, None, "fcmovb"),
            "fcmovnae" => self.encode_x87_st0_sti(ops, 0xDA, 0xC0, None, "fcmovnae"),
            "fcmove" => self.encode_x87_st0_sti(ops, 0xDA, 0xC8, None, "fcmove"),
            "fcmovbe" => self.encode_x87_st0_sti(ops, 0xDA, 0xD0, None, "fcmovbe"),
            "fcmovna" => self.encode_x87_st0_sti(ops, 0xDA, 0xD0, None, "fcmovna"),
            "fcmovu" => self.encode_x87_st0_sti(ops, 0xDA, 0xD8, None, "fcmovu"),
            "fcmovnb" => self.encode_x87_st0_sti(ops, 0xDB, 0xC0, None, "fcmovnb"),
            "fcmovae" => self.encode_x87_st0_sti(ops, 0xDB, 0xC0, None, "fcmovae"),
            "fcmovne" => self.encode_x87_st0_sti(ops, 0xDB, 0xC8, None, "fcmovne"),
            "fcmovnbe" => self.encode_x87_st0_sti(ops, 0xDB, 0xD0, None, "fcmovnbe"),
            "fcmova" => self.encode_x87_st0_sti(ops, 0xDB, 0xD0, None, "fcmova"),
            "fcmovnu" => self.encode_x87_st0_sti(ops, 0xDB, 0xD8, None, "fcmovnu"),
            "fcomi" => self.encode_x87_st0_sti(ops, 0xDB, 0xF0, Some(1), "fcomi"),
            "ffreep" => self.encode_x87_st0_sti(ops, 0xDF, 0xC0, None, "ffreep"),
            // (`fisttp` without a suffix is the 16-bit form, like every
            // x87 integer operand GAS has to guess the size of: `df /1`.
            // It is a row of the shared table.)
            "fisttps" => self.encode_x87_mem(ops, &[0xDF], 1),
            "fildll" => self.encode_x87_mem(ops, &[0xDF], 5),
            "fisttpll" => self.encode_x87_mem(ops, &[0xDD], 1),
            "fistpll" => self.encode_x87_mem(ops, &[0xDF], 7),

            // Flag manipulation
            "cld" => {
                self.bytes.push(0xFC);
                Ok(())
            }
            "std" => {
                self.bytes.push(0xFD);
                Ok(())
            }
            "clc" => {
                self.bytes.push(0xF8);
                Ok(())
            }
            "stc" => {
                self.bytes.push(0xF9);
                Ok(())
            }
            "cmc" => {
                self.bytes.push(0xF5);
                Ok(())
            }
            "cli" => {
                self.bytes.push(0xFA);
                Ok(())
            }
            "sti" => {
                self.bytes.push(0xFB);
                Ok(())
            }
            "sahf" => {
                self.bytes.push(0x9E);
                Ok(())
            }
            "lahf" => {
                self.bytes.push(0x9F);
                Ok(())
            }
            "pushf" | "pushfl" => {
                // The 'l' spelling selects the 32-bit form — a real size
                // choice, so it participates in the .code16 inversion
                // (wakeup_asm.S pushfl = 66 9c in real mode). So does the
                // bare one under `.code16gcc`, where a stack operation is
                // 32 bits wide unless it says otherwise.
                self.sized_op = mnemonic == "pushfl" || self.code16gcc;
                self.bytes.push(0x9C);
                Ok(())
            }
            "popf" | "popfl" => {
                self.sized_op = mnemonic == "popfl" || self.code16gcc;
                self.bytes.push(0x9D);
                Ok(())
            }
            // PUSHA/POPA (60/61): push/pop all eight GP registers. 32-bit
            // only (invalid in 64-bit mode — correctly absent from the x86-64
            // encoder). Kernel realmode BIOS trampolines save the full
            // register file around INT calls (arch/x86/boot/bioscall.S).
            // `pushaw`/`popaw` are the 16-bit-operand forms: `66 60` in
            // 32-bit code, `60` in 16-bit code (where they came out as
            // `66 60`, which is `pushal` there).
            "pusha" | "pushal" => {
                self.sized_op = mnemonic == "pushal" || self.code16gcc;
                self.bytes.push(0x60);
                Ok(())
            }
            "popa" | "popal" => {
                self.sized_op = mnemonic == "popal" || self.code16gcc;
                self.bytes.push(0x61);
                Ok(())
            }
            "pushaw" => {
                self.sized_op = true;
                self.bytes.extend_from_slice(&[0x66, 0x60]);
                Ok(())
            }
            "popaw" => {
                self.sized_op = true;
                self.bytes.extend_from_slice(&[0x66, 0x61]);
                Ok(())
            }

            // Leave (stack frame teardown): a stack operation, 32 bits
            // wide under `.code16gcc`.
            "leave" => {
                self.sized_op = self.code16gcc;
                self.bytes.push(0xC9);
                Ok(())
            }

            // int3 (explicit breakpoint mnemonic)
            "int3" => {
                self.bytes.push(0xCC);
                Ok(())
            }

            // Endbr32 (CET)
            "endbr32" => {
                self.bytes.extend_from_slice(&[0xF3, 0x0F, 0x1E, 0xFB]);
                Ok(())
            }

            // SSE packed float arithmetic
            "addpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x58]),
            "subpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x5C]),
            "mulpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x59]),
            "divpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x5E]),
            "addps" => self.encode_sse_op(ops, &[0x0F, 0x58]),
            "subps" => self.encode_sse_op(ops, &[0x0F, 0x5C]),
            "mulps" => self.encode_sse_op(ops, &[0x0F, 0x59]),
            "divps" => self.encode_sse_op(ops, &[0x0F, 0x5E]),

            "phaddsw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x03]),
            "phsubsw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x07]),
            "pcmpestrm" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x60]),
            "pcmpestri" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x61]),
            "pcmpistrm" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x62]),
            "pcmpistri" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x63]),
            "lddqu" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0xF0]),
            "movntdqa" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x2A]),
            "extrq" | "insertq" => self.encode_via_x64(instr),
            "movntsd" => self.encode_sse_store_only(ops, &[0xF2, 0x0F, 0x2B]),
            "movntss" => self.encode_sse_store_only(ops, &[0xF3, 0x0F, 0x2B]),

            // SSE3 horizontal operations
            "haddpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x7C]),
            "hsubpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x7D]),
            "haddps" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0x7C]),
            "hsubps" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0x7D]),
            "addsubpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xD0]),
            "addsubps" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0xD0]),

            // SSSE3
            "palignr" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x0F]),
            "pshufb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x00]),
            "phaddw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x01]),
            "phaddd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x02]),
            "phsubw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x05]),
            "phsubd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x06]),
            "pmulhrsw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x0B]),

            // SSE4.1 blend
            "blendvpd" => {
                let ops2 = if ops.len() == 3 { &ops[1..] } else { ops };
                self.encode_sse_op(ops2, &[0x66, 0x0F, 0x38, 0x15])
            }
            "blendvps" => {
                let ops2 = if ops.len() == 3 { &ops[1..] } else { ops };
                self.encode_sse_op(ops2, &[0x66, 0x0F, 0x38, 0x14])
            }
            "pblendvb" => {
                let ops2 = if ops.len() == 3 { &ops[1..] } else { ops };
                self.encode_sse_op(ops2, &[0x66, 0x0F, 0x38, 0x10])
            }
            "roundsd" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x0B]),
            "roundss" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x0A]),
            "roundpd" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x09]),
            "roundps" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x08]),
            "pblendw" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x0E]),
            "blendpd" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x0D]),
            "blendps" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x0C]),
            "dpps" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x40]),
            "dppd" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x41]),
            "insertps" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x21]),
            "extractps" => self.encode_extractps(ops),

            // SSE4.1 test / min-max
            "ptest" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x17]),
            "pminsb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x38]),
            "pmaxsb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x3C]),
            "pminuw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x3A]),
            "pmaxuw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x3E]),
            "pminud" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x3B]),
            "pmaxud" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x3F]),
            "pminsd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x39]),
            "pmaxsd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x3D]),
            "phminposuw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x41]),

            // SSE4.1 insert/extract (32-bit and byte)
            "pinsrd" => self.encode_sse_insert(ops, &[0x66, 0x0F, 0x3A, 0x22]),
            "pextrd" => self.encode_sse_extract(ops, &[0x66, 0x0F, 0x3A, 0x16]),
            "pinsrb" => self.encode_sse_insert(ops, &[0x66, 0x0F, 0x3A, 0x20]),
            "pextrb" => self.encode_sse_extract(ops, &[0x66, 0x0F, 0x3A, 0x14]),

            // SSE4.1/SSE4.2 packed integer extensions
            "pcmpeqq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x29]),
            "pcmpgtq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x37]),

            // SSE4.1 zero/sign extend
            "pmovzxbw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x30]),
            "pmovzxbd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x31]),
            "pmovzxbq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x32]),
            "pmovzxwd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x33]),
            "pmovzxwq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x34]),
            "pmovzxdq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x35]),
            "pmovsxbw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x20]),
            "pmovsxbd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x21]),
            "pmovsxbq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x22]),
            "pmovsxwd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x23]),
            "pmovsxwq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x24]),
            "pmovsxdq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x25]),

            // SSE data movement (missing from i686)
            "movapd" => self.encode_sse_rr_rm(ops, &[0x66, 0x0F, 0x28], &[0x66, 0x0F, 0x29]),
            "movhlps" => self.encode_sse_op(ops, &[0x0F, 0x12]),
            "movlhps" => self.encode_sse_op(ops, &[0x0F, 0x16]),
            "movddup" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0x12]),
            "movshdup" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0x16]),
            "movsldup" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0x12]),
            "movntps" => self.encode_sse_store_only(ops, &[0x0F, 0x2B]),
            "movntpd" => self.encode_sse_store_only(ops, &[0x66, 0x0F, 0x2B]),

            // Prefetch instructions
            "prefetcht0" => self.encode_prefetch(ops, 1),
            "prefetcht1" => self.encode_prefetch(ops, 2),
            "prefetcht2" => self.encode_prefetch(ops, 3),
            "prefetchnta" => self.encode_prefetch(ops, 0),
            "prefetchw" => self.encode_prefetch_0f0d(ops, 1),

            // Rotate through carry
            "rclb" | "rclw" | "rcll" | "rcl" => self.encode_shift(ops, mnemonic, 2),
            "rcrb" | "rcrw" | "rcrl" | "rcr" => self.encode_shift(ops, mnemonic, 3),

            // Additional multiply/divide sizes
            "mulb" => self.encode_unary_rm(ops, 4, 1),
            "mulw" => self.encode_unary_rm(ops, 4, 2),
            "divw" => self.encode_unary_rm(ops, 6, 2),
            "divb" => self.encode_unary_rm(ops, 6, 1),
            "idivw" => self.encode_unary_rm(ops, 7, 2),
            "idivb" => self.encode_unary_rm(ops, 7, 1),
            "imulw" => self.encode_imul(ops, 2),

            // ---- AVX/AVX2 (VEX-encoded) ----
            "vzeroupper" => {
                self.bytes.extend_from_slice(&[0xC5, 0xF8, 0x77]);
                Ok(())
            }
            "vmovdqa" => self.encode_avx_mov(ops, 0x6F, 0x7F, true),
            "vmovdqu" => self.encode_avx_mov(ops, 0x6F, 0x7F, false),
            "vmovaps" => self.encode_avx_mov_np(ops, 0x28, 0x29, false),
            "vmovapd" => self.encode_avx_mov_np(ops, 0x28, 0x29, true),
            "vmovups" => self.encode_avx_mov_np(ops, 0x10, 0x11, false),
            "vmovupd" => self.encode_avx_mov_np(ops, 0x10, 0x11, true),
            "vmovss" => self.encode_avx_scalar_mov(ops, 0x10, 0x11, 2),
            "vmovsd" => self.encode_avx_scalar_mov(ops, 0x10, 0x11, 3),
            "vmovd" => self.encode_avx_movd(ops),
            "vmovntdqa" => self.encode_avx_2op_38(ops, 0x2A, true),
            "vmaskmovps" => self.encode_avx_maskmov(ops, 0x2C, 0x2E, 0),
            "vmaskmovpd" => self.encode_avx_maskmov(ops, 0x2D, 0x2F, 0),
            "vpmaskmovd" => self.encode_avx_maskmov(ops, 0x8C, 0x8E, 0),
            "vpmaskmovq" => self.encode_avx_maskmov(ops, 0x8C, 0x8E, 1),
            "vmovntps" => self.encode_avx_store(ops, 0x2B, false),
            "vmovntpd" => self.encode_avx_store(ops, 0x2B, true),
            "vmovntdq" => self.encode_avx_store(ops, 0xE7, true),
            "vbroadcastss" => self.encode_avx_broadcast(ops, &[0x18]),
            "vbroadcastsd" => self.encode_avx_broadcast(ops, &[0x19]),
            "vbroadcastf128" => self.encode_avx_broadcast(ops, &[0x1A]),
            "vbroadcasti128" => self.encode_avx_broadcast(ops, &[0x5A]),
            "vpand" => self.encode_avx_3op_commutative(ops, 0xDB, true, true),
            "vpandn" => self.encode_avx_3op(ops, 0xDF, true),
            "vpor" => self.encode_avx_3op_commutative(ops, 0xEB, true, true),
            "vpxor" => self.encode_avx_3op_commutative(ops, 0xEF, true, true),
            "vpaddd" => self.encode_avx_3op_commutative(ops, 0xFE, true, true),
            "vpaddb" => self.encode_avx_3op_commutative(ops, 0xFC, true, true),
            "vpaddw" => self.encode_avx_3op_commutative(ops, 0xFD, true, true),
            "vpaddq" => self.encode_avx_3op_commutative(ops, 0xD4, true, true),
            "vpsubb" => self.encode_avx_3op(ops, 0xF8, true),
            "vpsubw" => self.encode_avx_3op(ops, 0xF9, true),
            "vpsubd" => self.encode_avx_3op(ops, 0xFA, true),
            "vpsubq" => self.encode_avx_3op(ops, 0xFB, true),
            "vpaddusb" => self.encode_avx_3op_commutative(ops, 0xDC, true, true),
            "vpaddusw" => self.encode_avx_3op_commutative(ops, 0xDD, true, true),
            "vpaddsb" => self.encode_avx_3op_commutative(ops, 0xEC, true, true),
            "vpaddsw" => self.encode_avx_3op_commutative(ops, 0xED, true, true),
            "vpsubusb" => self.encode_avx_3op(ops, 0xD8, true),
            "vpsubusw" => self.encode_avx_3op(ops, 0xD9, true),
            "vpsubsb" => self.encode_avx_3op(ops, 0xE8, true),
            "vpsubsw" => self.encode_avx_3op(ops, 0xE9, true),
            "vpcmpeqb" => self.encode_avx_3op_commutative(ops, 0x74, true, true),
            "vpcmpeqw" => self.encode_avx_3op_commutative(ops, 0x75, true, true),
            "vpcmpeqd" => self.encode_avx_3op_commutative(ops, 0x76, true, true),
            "vpcmpeqq" => self.encode_avx_3op_38(ops, 0x29, true),
            "vpcmpgtb" => self.encode_avx_3op(ops, 0x64, true),
            "vpcmpgtw" => self.encode_avx_3op(ops, 0x65, true),
            "vpcmpgtd" => self.encode_avx_3op(ops, 0x66, true),
            "vpcmpgtq" => self.encode_avx_3op_38(ops, 0x37, true),
            "vpmullw" => self.encode_avx_3op_commutative(ops, 0xD5, true, true),
            "vpmulhw" => self.encode_avx_3op_commutative(ops, 0xE5, true, true),
            "vpmulhuw" => self.encode_avx_3op_commutative(ops, 0xE4, true, true),
            "vpmuludq" => self.encode_avx_3op_commutative(ops, 0xF4, true, true),
            "vpmuldq" => self.encode_avx_3op_38(ops, 0x28, true),
            "vpmulld" => self.encode_avx_3op_38(ops, 0x40, true),
            "vpavgb" => self.encode_avx_3op_commutative(ops, 0xE0, true, true),
            "vpavgw" => self.encode_avx_3op_commutative(ops, 0xE3, true, true),
            "vpsadbw" => self.encode_avx_3op_commutative(ops, 0xF6, true, true),
            "vpmaddwd" => self.encode_avx_3op_commutative(ops, 0xF5, true, true),
            "vpmaddubsw" => self.encode_avx_3op_38(ops, 0x04, true),
            "vpackssdw" => self.encode_avx_3op(ops, 0x6B, true),
            "vpacksswb" => self.encode_avx_3op(ops, 0x63, true),
            "vpackuswb" => self.encode_avx_3op(ops, 0x67, true),
            "vpackusdw" => self.encode_avx_3op_38(ops, 0x2B, true),
            "vpminub" => self.encode_avx_3op_commutative(ops, 0xDA, true, true),
            "vpmaxub" => self.encode_avx_3op_commutative(ops, 0xDE, true, true),
            "vpminsw" => self.encode_avx_3op_commutative(ops, 0xEA, true, true),
            "vpmaxsw" => self.encode_avx_3op_commutative(ops, 0xEE, true, true),
            "vpminsd" => self.encode_avx_3op_38(ops, 0x39, true),
            "vpmaxsd" => self.encode_avx_3op_38(ops, 0x3D, true),
            "vpminuw" => self.encode_avx_3op_38(ops, 0x3A, true),
            "vpmaxuw" => self.encode_avx_3op_38(ops, 0x3E, true),
            "vpminud" => self.encode_avx_3op_38(ops, 0x3B, true),
            "vpmaxud" => self.encode_avx_3op_38(ops, 0x3F, true),
            "vphaddw" => self.encode_avx_3op_38(ops, 0x01, true),
            "vphaddd" => self.encode_avx_3op_38(ops, 0x02, true),
            "vphaddsw" => self.encode_avx_3op_38(ops, 0x03, true),
            "vphsubw" => self.encode_avx_3op_38(ops, 0x05, true),
            "vphsubd" => self.encode_avx_3op_38(ops, 0x06, true),
            "vphsubsw" => self.encode_avx_3op_38(ops, 0x07, true),
            "vpmulhrsw" => self.encode_avx_3op_38(ops, 0x0B, true),
            "vphminposuw" => {
                if ops
                    .iter()
                    .any(|op| matches!(op, Operand::Register(r) if r.name.starts_with("ymm")))
                {
                    Err("vphminposuw is 128-bit only".to_string())
                } else {
                    self.encode_avx_2op_38(ops, 0x41, true)
                }
            }
            "vmpsadbw" => self.encode_avx_3op_3a_imm8(ops, 0x42, true),
            "vpalignr" => self.encode_avx_3op_3a_imm8(ops, 0x0F, true),
            "vpblendw" => self.encode_avx_3op_3a_imm8(ops, 0x0E, true),
            "vpblendd" => self.encode_avx_3op_3a_imm8(ops, 0x02, true),
            "vpblendvb" => self.encode_avx_4op_3a(ops, 0x4C, true),
            "vblendvps" => self.encode_avx_4op_3a(ops, 0x4A, true),
            "vblendvpd" => self.encode_avx_4op_3a(ops, 0x4B, true),
            "vblendps" => self.encode_avx_3op_3a_imm8(ops, 0x0C, true),
            "vblendpd" => self.encode_avx_3op_3a_imm8(ops, 0x0D, true),
            "vpshufb" => self.encode_avx_3op_38(ops, 0x00, true),
            "vpshufd" => self.encode_avx_2op_0f_imm8(ops, 0x70, 1),
            "vpshufhw" => self.encode_avx_2op_0f_imm8(ops, 0x70, 2),
            "vpshuflw" => self.encode_avx_2op_0f_imm8(ops, 0x70, 3),
            // Scalar VEX sqrt (VEX.LIG.F3/F2.0F.WIG 51), 3-operand NDS form
            // only — gas rejects the 2-operand AT&T form for these.
            "vsqrtsd" => self.encode_avx_3op_pp(ops, 0x51, 3),
            "vsqrtss" => self.encode_avx_3op_pp(ops, 0x51, 2),
            "vpermilps" => {
                if matches!(ops.first(), Some(Operand::Immediate(_))) {
                    self.encode_avx_shuffle_3a(ops, 0x04, true)
                } else {
                    self.encode_avx_3op_38(ops, 0x0C, true)
                }
            }
            "vpermilpd" => {
                if matches!(ops.first(), Some(Operand::Immediate(_))) {
                    self.encode_avx_shuffle_3a(ops, 0x05, true)
                } else {
                    self.encode_avx_3op_38(ops, 0x0D, true)
                }
            }
            "vpermd" => self.encode_avx_3op_38(ops, 0x36, true),
            "vpermps" => self.encode_avx_3op_38(ops, 0x16, true),
            "vpermq" => self.encode_avx_shuffle_3a_w1(ops, 0x00, true),
            "vpermpd" => self.encode_avx_shuffle_3a_w1(ops, 0x01, true),
            "vperm2i128" => self.encode_avx_3op_3a_imm8(ops, 0x46, true),
            "vperm2f128" => self.encode_avx_3op_3a_imm8(ops, 0x06, true),
            "vinserti128" => self.encode_avx_3op_3a_imm8(ops, 0x38, true),
            "vextracti128" => self.encode_avx_extract_imm8(ops, 0x39, true),
            "vinsertf128" => self.encode_avx_3op_3a_imm8(ops, 0x18, true),
            "vextractf128" => self.encode_avx_extract_imm8(ops, 0x19, true),
            "vpabsb" => self.encode_avx_2op_38(ops, 0x1C, true),
            "vpabsw" => self.encode_avx_2op_38(ops, 0x1D, true),
            "vpabsd" => self.encode_avx_2op_38(ops, 0x1E, true),
            "vpmovzxbw" => self.encode_avx_2op_38(ops, 0x30, true),
            "vpmovzxbd" => self.encode_avx_2op_38(ops, 0x31, true),
            "vpmovzxwq" => self.encode_avx_2op_38(ops, 0x34, true),
            "vpmovzxdq" => self.encode_avx_2op_38(ops, 0x35, true),
            "vpmovzxwd" => self.encode_avx_2op_38(ops, 0x33, true),
            "vpmovzxbq" => self.encode_avx_2op_38(ops, 0x32, true),
            "vpmovsxbw" => self.encode_avx_2op_38(ops, 0x20, true),
            "vpmovsxbd" => self.encode_avx_2op_38(ops, 0x21, true),
            "vpmovsxbq" => self.encode_avx_2op_38(ops, 0x22, true),
            "vpmovsxwd" => self.encode_avx_2op_38(ops, 0x23, true),
            "vpmovsxwq" => self.encode_avx_2op_38(ops, 0x24, true),
            "vpmovsxdq" => self.encode_avx_2op_38(ops, 0x25, true),
            "vpmovmskb" => self.encode_avx_extract_gp(ops, 0xD7, true),
            "vtestps" => self.encode_avx_2op_38(ops, 0x0E, true),
            "vtestpd" => self.encode_avx_2op_38(ops, 0x0F, true),
            "vpsllw" => self.encode_avx_shift(ops, 0xF1, 6, 0x71, true),
            "vpslld" => self.encode_avx_shift(ops, 0xF2, 6, 0x72, true),
            "vpsllq" => self.encode_avx_shift(ops, 0xF3, 6, 0x73, true),
            "vpsrlw" => self.encode_avx_shift(ops, 0xD1, 2, 0x71, true),
            "vpsrld" => self.encode_avx_shift(ops, 0xD2, 2, 0x72, true),
            "vpsrlq" => self.encode_avx_shift(ops, 0xD3, 2, 0x73, true),
            "vpsraw" => self.encode_avx_shift(ops, 0xE1, 4, 0x71, true),
            "vpsrad" => self.encode_avx_shift(ops, 0xE2, 4, 0x72, true),
            "vpslldq" => self.encode_avx_3op_0f_imm8_shift(ops, 0x73, 7),
            "vpsrldq" => self.encode_avx_3op_0f_imm8_shift(ops, 0x73, 3),
            "vaddps" => self.encode_avx_3op_np(ops, 0x58),
            "vsubps" => self.encode_avx_3op_np(ops, 0x5C),
            "vmulps" => self.encode_avx_3op_np(ops, 0x59),
            "vdivps" => self.encode_avx_3op_np(ops, 0x5E),
            "vaddpd" => self.encode_avx_3op(ops, 0x58, true),
            "vsubpd" => self.encode_avx_3op(ops, 0x5C, true),
            "vmulpd" => self.encode_avx_3op(ops, 0x59, true),
            "vdivpd" => self.encode_avx_3op(ops, 0x5E, true),
            "vminps" => self.encode_avx_3op_np(ops, 0x5D),
            "vmaxps" => self.encode_avx_3op_np(ops, 0x5F),
            "vminpd" => self.encode_avx_3op(ops, 0x5D, true),
            "vmaxpd" => self.encode_avx_3op(ops, 0x5F, true),
            "vandps" => self.encode_avx_3op_commutative(ops, 0x54, false, true),
            "vandpd" => self.encode_avx_3op_commutative(ops, 0x54, true, true),
            "vandnps" => self.encode_avx_3op_np(ops, 0x55),
            "vandnpd" => self.encode_avx_3op(ops, 0x55, true),
            "vorps" => self.encode_avx_3op_commutative(ops, 0x56, false, true),
            "vorpd" => self.encode_avx_3op_commutative(ops, 0x56, true, true),
            "vxorps" => self.encode_avx_3op_commutative(ops, 0x57, false, true),
            "vxorpd" => self.encode_avx_3op_commutative(ops, 0x57, true, true),
            "vsqrtps" => self.encode_avx_2op_0f(ops, 0x51, 0),
            "vsqrtpd" => self.encode_avx_2op_0f(ops, 0x51, 1),
            "vrcpps" => self.encode_avx_2op_0f(ops, 0x53, 0),
            "vrsqrtps" => self.encode_avx_2op_0f(ops, 0x52, 0),
            "vmovddup" => self.encode_avx_2op_0f(ops, 0x12, 3),
            "vmovshdup" => self.encode_avx_2op_0f(ops, 0x16, 2),
            "vmovsldup" => self.encode_avx_2op_0f(ops, 0x12, 2),
            "vcvtps2pd" => self.encode_avx_2op_0f(ops, 0x5A, 0),
            "vcvtpd2ps" => self.encode_avx_2op_0f(ops, 0x5A, 1),
            "vcvtdq2pd" => self.encode_avx_2op_0f(ops, 0xE6, 2),
            "vcvtdq2ps" => self.encode_avx_2op_0f(ops, 0x5B, 0),
            "vcvtpd2dq" => self.encode_avx_2op_0f(ops, 0xE6, 3),
            "vcvttpd2dq" => self.encode_avx_2op_0f(ops, 0xE6, 1),
            "vcvtps2dq" => self.encode_avx_2op_0f(ops, 0x5B, 1),
            "vcvttps2dq" => self.encode_avx_2op_0f(ops, 0x5B, 2),
            "vhaddps" => self.encode_avx_3op_pp(ops, 0x7C, 3),
            "vhaddpd" => self.encode_avx_3op_pp(ops, 0x7C, 1),
            "vhsubps" => self.encode_avx_3op_pp(ops, 0x7D, 3),
            "vhsubpd" => self.encode_avx_3op_pp(ops, 0x7D, 1),
            "vaddsubps" => self.encode_avx_3op_pp(ops, 0xD0, 3),
            "vaddsubpd" => self.encode_avx_3op_pp(ops, 0xD0, 1),
            "vcmpps" => self.encode_avx_3op_0f_imm8(ops, 0xC2, false),
            "vcmppd" => self.encode_avx_3op_0f_imm8(ops, 0xC2, true),
            "vcmpss" => self.encode_avx_cmp_scalar(ops, 0xC2, 2), // F3
            "vcmpsd" => self.encode_avx_cmp_scalar(ops, 0xC2, 3), // F2
            "vshufps" => self.encode_avx_3op_0f_imm8(ops, 0xC6, false),
            "vshufpd" => self.encode_avx_3op_0f_imm8(ops, 0xC6, true),
            "vunpcklps" => self.encode_avx_3op_np(ops, 0x14),
            "vunpckhps" => self.encode_avx_3op_np(ops, 0x15),
            "vunpcklpd" => self.encode_avx_3op(ops, 0x14, true),
            "vunpckhpd" => self.encode_avx_3op(ops, 0x15, true),
            "vcvtsd2ss" => self.encode_avx_scalar_3op(ops, 0x5A, 3),
            "vcvtss2sd" => self.encode_avx_scalar_3op(ops, 0x5A, 2),
            "vcvtsd2si" => self.encode_avx_cvt_to_gp(ops, 0x2D, 3),
            "vcvtss2si" => self.encode_avx_cvt_to_gp(ops, 0x2D, 2),
            "vcvttsd2si" => self.encode_avx_cvt_to_gp(ops, 0x2C, 3),
            "vcvttss2si" => self.encode_avx_cvt_to_gp(ops, 0x2C, 2),
            "vcvtsi2sdl" => self.encode_avx_cvt_from_gp(ops, 0x2A, 3, 0),
            "vcvtsi2ssl" => self.encode_avx_cvt_from_gp(ops, 0x2A, 2, 0),
            "vmovmskps" => self.encode_avx_extract_gp(ops, 0x50, false),
            "vmovmskpd" => self.encode_avx_extract_gp(ops, 0x50, true),
            "vroundps" => self.encode_avx_2op_3a_pp_imm8(ops, 0x08, 1),
            "vroundpd" => self.encode_avx_2op_3a_pp_imm8(ops, 0x09, 1),
            "vdpps" => self.encode_avx_3op_3a_imm8(ops, 0x40, true),
            "vdppd" => self.encode_avx_3op_3a_imm8(ops, 0x41, true),
            "vinsertps" => self.encode_avx_3op_3a_imm8(ops, 0x21, true),
            "vextractps" => self.encode_avx_extract_gpr_imm8(ops, 0x17, true),
            "vaesenc" => self.encode_avx_3op_38(ops, 0xDC, true),
            "vaesenclast" => self.encode_avx_3op_38(ops, 0xDD, true),
            "vaesdec" => self.encode_avx_3op_38(ops, 0xDE, true),
            "vaesdeclast" => self.encode_avx_3op_38(ops, 0xDF, true),
            "vaesimc" => self.encode_avx_2op_38(ops, 0xDB, true),
            "vpclmulqdq" => self.encode_avx_3op_3a_pp_imm8(ops, 0x44, 1, 0),
            // VEX GFNI (affine forms are W1: `c4 e3 d1 ce ...`).
            "vgf2p8mulb" => self.encode_avx_3op_38(ops, 0xCF, true),
            "vgf2p8affineqb" => self.encode_avx_3op_3a_pp_imm8(ops, 0xCE, 1, 1),
            "vgf2p8affineinvqb" => self.encode_avx_3op_3a_pp_imm8(ops, 0xCF, 1, 1),
            m if is_fma3_vex(m) => self.encode_fma3_vex(ops, m),
            // AVX comparison pseudo-ops: vcmpXXps/pd/ss/sd -> numbered form.
            m if m.starts_with("vcmp") => self.encode_i686_cmp_pseudo(ops, m),

            _ => Err(format!(
                "unhandled i686 instruction: {} {:?}",
                mnemonic, ops
            )),
        }
    }

    /// AVX comparison pseudo-op: rewrite `vcmpXXps/pd/ss/sd src,vvvv,dst`
    /// to the numbered form and reuse the numbered encoders (which carry the
    /// symmetric-predicate 2-byte-VEX swap). The predicate table is shared
    /// with x86-64 (`X86InstructionEncoder::parse_avx_cmp_pseudo`).
    fn encode_i686_cmp_pseudo(&mut self, ops: &[Operand], mnemonic: &str) -> Result<(), String> {
        let (pred, suffix) = match X86InstructionEncoder::parse_avx_cmp_pseudo(mnemonic) {
            Some(v) => v,
            None => {
                return Err(format!(
                    "unhandled i686 instruction: {} {:?}",
                    mnemonic, ops
                ));
            }
        };
        if ops.len() != 3 {
            return Err(format!("{} requires 3 operands", mnemonic));
        }
        let full = [
            Operand::Immediate(ImmediateValue::Integer(pred as i64)),
            ops[0].clone(),
            ops[1].clone(),
            ops[2].clone(),
        ];
        match suffix {
            "ps" => self.encode_avx_3op_0f_imm8(&full, 0xC2, false),
            "pd" => self.encode_avx_3op_0f_imm8(&full, 0xC2, true),
            "ss" => self.encode_avx_cmp_scalar(&full, 0xC2, 2),
            "sd" => self.encode_avx_cmp_scalar(&full, 0xC2, 3),
            _ => Err(format!(
                "unhandled i686 instruction: {} {:?}",
                mnemonic, ops
            )),
        }
    }

    /// Vector-only mnemonics that READ or WRITE a GP register. Their i686
    /// spellings use the 32-bit register file with no REX, so they keep the
    /// local REX-free encoders; everything else `v*` delegates to the
    /// shared x86-64 VEX/EVEX/XOP core. (vmovd/vmovq are NOT here, despite
    /// an earlier revision listing them: keeping them blocked the
    /// delegation of their VECTOR-only spellings (`vmovd %xmm4,%xmm6` =
    /// 62 f1 7e 08 7e f4, `vmovq %xmm1,%xmm2` = c5 fa 7e d1 — both legal
    /// in 32-bit mode and rejected as "unsupported/unhandled" while the
    /// list held them). Their GP spellings are caught by the operand check
    /// below, and the shared core emits byte-identical encodings for the
    /// vector forms since every i686 register id is < 8.)
    const GP_VECTOR_MNEMONICS: [&str; 18] = [
        "vpinsrb",
        "vpinsrw",
        "vpinsrd",
        "vpinsrq",
        "vpextrb",
        "vpextrw",
        "vpextrd",
        "vpextrq",
        "vextractps",
        "vmovmskps",
        "vmovmskpd",
        "vpmovmskb",
        "vcvtsi2ss",
        "vcvtsi2sd",
        "vcvttss2si",
        "vcvttsd2si",
        "vcvtss2si",
        "vcvtsd2si",
    ];

    /// Delegate a vector-only instruction to the shared x86-64 VEX/EVEX/
    /// XOP encoding core. `None` = keep the local i686 path.
    fn delegate_vector_to_x64(&mut self, instr: &Instruction) -> Option<Result<(), String>> {
        // Case-insensitive matching: the x86-64 core normalizes mnemonic
        // case (`VPCMOV`, `vPcMoV` spellings all encode identically, per
        // the GAS 2.47 uppercase testsuite lines), so the delegation
        // gate must decide on the lowercased form too. The ORIGINAL
        // spelling is passed through to the x64 core untouched.
        let lower = instr.mnemonic.to_ascii_lowercase();
        let stem = lower.strip_suffix(".s").unwrap_or(&lower);
        // XOP/LWP (vpcmov, vpperm, vprot*, vph*, vpmac*, lwpins/lwpval)
        // delegate unconditionally: the 0x8F encoding carries its own
        // extension bits (no REX anywhere), so the GP register model is
        // irrelevant and lwpins' GP destination encodes identically for
        // eax..edi (ids < 8). LWP on i686 would otherwise find no local
        // arm at all. (Note lwpins/lwpval do not carry the `v` prefix.)
        if X86InstructionEncoder::is_xop_mnemonic(stem) {
            return Some(self.encode_via_x64(instr));
        }
        // The outer mode validator has already rejected 64-bit/extended GP
        // registers. Reuse the established VEX W=0 rows and the same i686
        // memory/relocation adaptation as vector delegation; never emit REX.
        if is_i686_bmi_mnemonic(stem) {
            return Some(self.encode_via_x64(instr));
        }
        if !stem.starts_with('v') {
            return None;
        }
        // `{evex} vmovq` from and to memory: the 64-bit encoder writes the
        // opcode that moves a 64-bit general register (`6E` and `7E` under
        // `W`), which is the same instruction there. 32-bit code has no
        // such register and no `W`: the opcode moves 32 bits (`{evex}
        // vmovq (%ebx), %xmm1` loaded half of what it names). The rows GNU
        // as answered have the opcodes that move 64 bits between a vector
        // register and memory.
        if instr.force_evex
            && stem == "vmovq"
            && instr
                .operands
                .iter()
                .any(|op| !matches!(op, Operand::Register(_)))
        {
            let mut x64 = X86InstructionEncoder::new();
            let core = SharedCore::Learned(self.code());
            return Some(
                self.encode_via_x64_encoder(instr, &mut x64, core)
                    .map(|_| ()),
            );
        }
        // The four packed broadcasts have both VEX vector-source rows and
        // EVEX GPR-source rows, even in 32-bit mode. The local i686 encoder
        // incorrectly used a non-existent VEX GPR row (and rejected zmm),
        // whereas the shared encoder already validates source width and
        // chooses the right opcode. `%eax` and the other i686 GPRs have the
        // same ModRM id in both encoders, so this family can share both rows.
        if matches!(
            stem,
            "vpbroadcastb" | "vpbroadcastw" | "vpbroadcastd" | "vpbroadcastq"
        ) {
            return Some(self.encode_via_x64(instr));
        }
        // EVEX-only unsigned GP->scalar conversions have no local i686
        // encoder arm. Their 32-bit rows use only GP ids 0..7, so the shared
        // EVEX encoder is byte-identical for both register and memory sources.
        // Keep the explicit *q spellings mode-gated here: GAS rejects them
        // before operand validation in .code32, while the shared x86-64
        // encoder would otherwise be willing to select the W=1 row.
        if matches!(stem, "vcvtusi2ssq" | "vcvtusi2sdq") {
            return Some(Err(format!("`{stem}' is only supported in 64-bit mode")));
        }
        if matches!(
            stem,
            "vcvtusi2ss" | "vcvtusi2ssl" | "vcvtusi2sd" | "vcvtusi2sdl"
        ) {
            return Some(self.encode_via_x64(instr));
        }
        // Suffixed GP-touching spellings (vcvtsi2ssl, vcvtsd2siq, …): the
        // stem before the size suffix decides.  EXCEPTION: an explicit
        // `{evex}` hint forces the EVEX-promoted rows, which only the
        // shared core implements (GAS 2.47: `{evex} vmovd %eax,%xmm0` =
        // 62 f1 7d 08 6e c0 — the local i686 path silently dropped the
        // hint and emitted the VEX form).  The i686 GPRs all have ids < 8,
        // so the shared encoder's REX logic never fires on them.
        let stem_base = stem.strip_suffix(".s").unwrap_or(stem);
        let stem_base = stem_base.trim_end_matches(['b', 'w', 'l', 'q']);
        if instr.force_evex
            && (Self::GP_VECTOR_MNEMONICS.contains(&stem)
                || Self::GP_VECTOR_MNEMONICS.contains(&stem_base))
        {
            return Some(self.encode_via_x64(instr));
        }
        if Self::GP_VECTOR_MNEMONICS.contains(&stem)
            || Self::GP_VECTOR_MNEMONICS.contains(&stem_base)
        {
            return None;
        }
        // Defense in depth: a GP register DATA operand keeps the REX-free
        // local encoders even if the mnemonic list above misses a spelling
        // — a wrongly-delegated GP operand would silently encode through
        // the x86-64 register table. Memory BASE/INDEX registers do NOT
        // qualify: i686 addressing (eax..edi, all ids < 8) is encoded
        // byte-identically by the shared core (no REX ever fires).
        if instr
            .operands
            .iter()
            .any(|op| matches!(op, Operand::Register(r) if is_gp_reg_name(&r.name)))
        {
            return None;
        }

        let mut x64 = X86InstructionEncoder::new();
        Some(
            self.encode_via_x64_encoder(instr, &mut x64, SharedCore::Arms)
                .map(|_| ()),
        )
    }

    /// Encode `instr` with a fresh x86-64 core and splice the bytes and
    /// translated relocations into this encoder.
    fn encode_via_x64(&mut self, instr: &Instruction) -> Result<(), String> {
        let mut x64 = X86InstructionEncoder::new();
        self.encode_via_x64_encoder(instr, &mut x64, SharedCore::Arms)
            .map(|_| ())
    }

    /// Encode `instr` with `core` of `x64` and splice what comes out into
    /// this encoder, with the address this mode writes. Whether the
    /// instruction chose its operand size, which a learned row says.
    fn encode_via_x64_encoder(
        &mut self,
        instr: &Instruction,
        x64: &mut X86InstructionEncoder,
        core: SharedCore,
    ) -> Result<bool, String> {
        // x86-64's public encode() normalizes a bare symbol to absolute
        // memory before reaching encode_mnemonic(). i686 must make the same
        // canonical operands when calling that core directly; otherwise a
        // legal vector load from `sym` is rejected before its 16/32-bit
        // absolute address and relocation can reach the i686 planner.
        let owned;
        let instr = if instr
            .operands
            .iter()
            .any(|op| matches!(op, Operand::Label(s) if !s.starts_with('{')))
        {
            let mut normalized = instr.clone();
            for op in &mut normalized.operands {
                normalize_bare_label(op);
            }
            owned = normalized;
            &owned
        } else {
            instr
        };
        // So is an alias the public `encode()` spells out first
        // (`pclmullqlqdq`).
        let spelled_out = crate::backend::x86::assembler::encoder::carryless_multiply_alias(instr);
        let instr = spelled_out.as_ref().unwrap_or(instr);
        for op in &instr.operands {
            validate_i686_vector_memory_modifier(op)?;
        }
        x64.configure_encoding_hints(instr)?;
        // Record the actual address span and EVEX tuple scale in the shared
        // *emitter*. Parsing opcode bytes here would be fragile across VEX2,
        // VEX3, XOP and AVX-512 instruction families.
        x64.track_memory_emission = true;
        let sized = match core {
            SharedCore::Arms => {
                x64.encode_mnemonic(instr)?;
                false
            }
            SharedCore::Learned(code) => {
                let name = instr.mnemonic.to_ascii_lowercase();
                let asked = learned::Asked {
                    code,
                    evex: instr.force_evex,
                    vex: instr.vex_hint.is_some(),
                    rex2: false,
                };
                x64.encode_learned(&name, &instr.operands, asked)
                    .unwrap_or_else(|| Err(format!("no such instruction: `{name}'")))?
            }
        };
        // The i686 wrapper runs the shared post-encode decorator check once
        // after it has the real 32-bit prefixes. Do not recheck here.
        let memories: Vec<&MemoryOperand> =
            instr.operands.iter().filter_map(Operand::memory).collect();
        // .code16 uses a 0x67 prefix for 32-bit addresses even when the
        // shared x86-64 core produced identical ModR/M+SIB bytes. The
        // 16-bit BX/BP/SI/DI address table differs in *both* .code16 and
        // .code32; bare absolute addresses are mode-specific as well.
        let address16 = memories.iter().any(|m| {
            m.base
                .as_ref()
                .is_some_and(|r| matches!(r.name.as_str(), "bx" | "bp" | "si" | "di"))
                || m.index
                    .as_ref()
                    .is_some_and(|r| matches!(r.name.as_str(), "bx" | "bp" | "si" | "di"))
        });
        let absolute = memories
            .iter()
            .any(|m| m.base.is_none() && m.index.is_none());
        let rewrite = address16 || absolute;
        if self.code16 && !memories.is_empty() && !rewrite {
            self.pending_addr32 = true;
        }
        let append_start = self.bytes.len() as u64;
        let mut replaced = None;
        if rewrite {
            if memories.len() != 1 {
                return Err("internal error: expected one delegated memory operand".to_string());
            }
            let emission = x64
                .memory_emission
                .ok_or_else(|| "unsupported delegated 16-bit vector memory encoding".to_string())?;
            if emission.start >= emission.end || emission.end > x64.bytes.len() {
                return Err("internal error: invalid shared memory emission span".to_string());
            }
            let modrm = x64.bytes[emission.start];
            if modrm >> 6 == 3 {
                return Err("internal error: register ModR/M for memory operand".to_string());
            }
            self.bytes.extend_from_slice(&x64.bytes[..emission.start]);
            let new_start = self.bytes.len();
            self.encode_modrm_mem_scaled((modrm >> 3) & 7, memories[0], emission.disp8_scale)?;
            let new_len = self.bytes.len() - new_start;
            self.bytes.extend_from_slice(&x64.bytes[emission.end..]);
            let delta = new_len as i64 - (emission.end - emission.start) as i64;
            replaced = Some((emission.start as u64, emission.end as u64, delta));
        } else {
            self.bytes.extend_from_slice(&x64.bytes);
        }

        // The shared emitter's relocation positions are relative to its own
        // zero-based bytes. The ELF writer adds the section base offset; doing
        // that here *again* used to put every post-NOP delegated relocation
        // too late. The local i686 address planner owns any relocation inside
        // the replaced span (and chooses R_386_16 for disp16).
        for r in &x64.relocations {
            let offset = match replaced {
                Some((start, end, _)) if r.offset >= start && r.offset < end => continue,
                Some((_, end, delta)) if r.offset >= end => (r.offset as i64 + delta) as u64,
                _ => r.offset,
            };
            // Base/index and VSIB address bytes already match this mode,
            // but GOT/TLS modifiers do not share the x86-64 relocation ABI.
            // Rebuild only the relocation, preserving the shared emitter's
            // actual address field and any trailing immediate/register byte.
            if let Some(emission) = x64.memory_emission {
                if r.offset >= emission.start as u64 && r.offset < emission.end as u64 {
                    if let Some(memory) = memories.first() {
                        if matches!(
                            memory.displacement,
                            Displacement::SymbolMod(..) | Displacement::SymbolModAddend(..)
                        ) {
                            self.relocations.push(core::i686_vector_memory_relocation(
                                &memory.displacement,
                                (append_start + offset) as usize,
                            )?);
                            continue;
                        }
                    }
                }
            }
            let reloc_type = translate_x64_reloc(r.reloc_type)?;
            self.relocations.push(Relocation {
                offset: append_start + offset,
                symbol: r.symbol.clone(),
                reloc_type,
                addend: r.addend,
                diff_symbol: r.diff_symbol.clone(),
            });
        }
        Ok(sized)
    }
}

/// Translate an x86-64 relocation class produced by the shared vector core
/// into its identical-semantics R_386_* class. The RIP-relative GOT/TLS
/// families have no 32-bit spelling (there is no `%rip` addressing in
/// .code32), so reaching them here is an invariant violation, not something
/// to silently downgrade. Constants are spelled numerically with their ABI
/// names because the 64-bit constants live in the x86-64 encoder module and
/// `match` patterns would read bare identifiers as bindings.
fn translate_x64_reloc(t: u32) -> Result<u32, String> {
    match t {
        // R_X86_64_PC32 = 2, R_X86_64_PLT32 = 4 — same numbers in R_386.
        2 | 4 => Ok(t),
        // R_X86_64_32 = 10, R_X86_64_32S = 11 → R_386_32.
        10 | 11 => Ok(R_386_32),
        // R_X86_64_16 = 12 → R_386_16.
        12 => Ok(R_386_16),
        other => Err(format!(
            "internal error: vector instruction produced 64-bit-only relocation type {other}"
        )),
    }
}

/// Register *availability* is a property of the selected CPU mode, not of
/// whether the x86-64 encoder happens to have an encoding for a name. The
/// eight low vector registers and k0..k7 are legal under i686 EVEX; XMM/YMM/
/// ZMM 8..31, x86-64 GPRs (including their low-byte aliases), and RIP are
/// not. Apply this before either vector delegation or local encoding so a
/// future dispatch change cannot reintroduce a mode-boundary bypass.
fn i686_unavailable_register(name: &str) -> bool {
    is_reg64(name)
        || name == "rip"
        || matches!(name, "spl" | "bpl" | "sil" | "dil")
        // `%dr8`-`%dr15`: debug registers have no LOCK encoding like the
        // control registers' to be numbered past seven with.
        || debug_reg_num(name).is_some_and(|number| number >= 8)
        || gp_id(name).is_some_and(|id| id >= 8)
        || vec_reg_id(name).is_some_and(|id| id >= 8)
}

/// Plain GOT offsets and local TLS offsets are ordinary memory values.
/// TLS protocol relocations require specific non-vector instruction shapes;
/// they must not be accepted just because the address field has four bytes.
fn validate_i686_vector_memory_modifier(op: &Operand) -> Result<(), String> {
    match op {
        Operand::Memory(m) => {
            if let Displacement::SymbolMod(_, modifier)
            | Displacement::SymbolModAddend(_, modifier, _) = &m.displacement
            {
                if !["GOT", "GOTOFF", "PLT", "NTPOFF", "TPOFF", "DTPOFF"]
                    .iter()
                    .any(|allowed| modifier.eq_ignore_ascii_case(allowed))
                {
                    return Err(format!(
                        "@{modifier} operator cannot be used with a vector instruction"
                    ));
                }
            }
            Ok(())
        }
        Operand::Indirect(inner) => validate_i686_vector_memory_modifier(inner),
        _ => Ok(()),
    }
}

fn validate_i686_operand_registers(op: &Operand) -> Result<(), String> {
    match op {
        Operand::Register(r) if i686_unavailable_register(&r.name) => {
            Err(format!("bad register name `%{}'", r.name))
        }
        Operand::Memory(m) => {
            for (reg, is_last) in [
                (m.base.as_ref(), m.index.is_none() && m.scale.is_none()),
                (m.index.as_ref(), m.scale.is_none()),
            ] {
                if let Some(reg) = reg {
                    if i686_unavailable_register(&reg.name) {
                        return Err(format!(
                            "bad register name `%{}{}'",
                            reg.name,
                            if is_last { ")" } else { "" }
                        ));
                    }
                }
            }
            Ok(())
        }
        Operand::Indirect(inner) => validate_i686_operand_registers(inner),
        _ => Ok(()),
    }
}

/// (GP data operands, not base/index registers, take the local REX-free path.
/// 16-bit memory addresses are handled separately below.)
/// A legacy-encoded instruction on `%xmm`/`%mm` registers, or a mask
/// instruction: the forms `encode_checked` hands to the 64-bit encoder
/// when no arm takes them. (`v*` mnemonics have their own rules,
/// `delegate_vector_to_x64`.)
fn shares_x64_vector_encoding(instr: &Instruction) -> bool {
    let first = instr
        .mnemonic
        .as_bytes()
        .first()
        .map(u8::to_ascii_lowercase);
    let register = |test: fn(&str) -> bool| {
        instr
            .operands
            .iter()
            .any(|op| matches!(op, Operand::Register(r) if test(&r.name)))
    };
    match first {
        Some(b'v') | None => false,
        Some(b'k') => register(crate::backend::x86::assembler::encoder::is_kreg),
        Some(_) => register(|name| {
            name.starts_with("xmm")
                || name
                    .strip_prefix("mm")
                    .is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
        }),
    }
}

/// Whether the instruction in `body` has a REX prefix where 64-bit code
/// would have one: behind the legacy prefixes.
fn starts_with_rex(body: &[u8]) -> bool {
    let opcode = X86InstructionEncoder::prefix_start_of(body);
    body.get(opcode).is_some_and(|b| (0x40..=0x4F).contains(b))
}

fn is_gp_reg_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    matches!(
        n.as_str(),
        "eax"
            | "ebx"
            | "ecx"
            | "edx"
            | "esi"
            | "edi"
            | "esp"
            | "ebp"
            | "ax"
            | "bx"
            | "cx"
            | "dx"
            | "si"
            | "di"
            | "sp"
            | "bp"
            | "al"
            | "bl"
            | "cl"
            | "dl"
            | "ah"
            | "bh"
            | "ch"
            | "dh"
    )
}

/// Split the tail of a `_GLOBAL_OFFSET_TABLE_` operand of the form
/// `+[.Ldotpos_*-LABEL]` / `+(.Ldotpos_*-LABEL)` with an optional integer
/// `+N`/`-N` after the group into `(LABEL, N)`. `.Ldotpos_*` is the parser's
/// spelling of `.` (this instruction's start, which is what GAS's `.`
/// denotes in an operand); anything else is not a GOTPC expression GAS
/// folds to one relocation.
fn gotpc_dot_difference(rest: &str) -> Option<(&str, i64)> {
    let rest = rest.trim_start().strip_prefix('+')?.trim_start();
    let (open, close) = match rest.chars().next()? {
        '[' => ('[', ']'),
        '(' => ('(', ')'),
        _ => return None,
    };
    let body_end = rest.find(close)?;
    let body = &rest[open.len_utf8()..body_end];
    let (dot, label) = body.split_once('-')?;
    let (dot, label) = (dot.trim(), label.trim());
    if !dot.starts_with(".Ldotpos_")
        || label.is_empty()
        || label.contains(|c: char| c.is_whitespace() || "+-()[]".contains(c))
    {
        return None;
    }
    let tail: String = rest[body_end + 1..]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let extra = match tail.as_str() {
        "" => 0,
        t => {
            let (neg, digits) = match t.as_bytes()[0] {
                b'+' => (false, &t[1..]),
                b'-' => (true, &t[1..]),
                _ => return None,
            };
            let v = if let Some(h) = digits
                .strip_prefix("0x")
                .or_else(|| digits.strip_prefix("0X"))
            {
                i64::from_str_radix(h, 16).ok()?
            } else {
                digits.parse::<i64>().ok()?
            };
            if neg { -v } else { v }
        }
    };
    Some((label, extra))
}

#[cfg(test)]
mod stack_width_tests {
    use super::*;

    fn instruction(mnemonic: &str, operand: Operand) -> Instruction {
        Instruction {
            prefixes: Vec::new(),
            mnemonic: mnemonic.to_owned(),
            operands: vec![operand],
            nf: false,
            force_evex: false,
            vex_hint: None,
            force_rex2: false,
            dfv: 0,
            optimize: Default::default(),
        }
    }

    fn immediate(value: i64) -> Operand {
        Operand::Immediate(ImmediateValue::Integer(value))
    }

    fn reg(name: &str) -> Operand {
        Operand::Register(Register {
            name: name.to_owned(),
            mask: None,
            zeroing: false,
            broadcast: None,
        })
    }

    #[test]
    fn unsuffixed_stack_immediates_follow_code16_default() {
        let mut encoder = InstructionEncoder::new();
        encoder.code16 = true;
        encoder.encode(&instruction("push", immediate(0))).unwrap();
        assert_eq!(encoder.bytes, [0x6a, 0x00]);

        let mut encoder = InstructionEncoder::new();
        encoder.code16 = true;
        encoder.encode(&instruction("pop", reg("ax"))).unwrap();
        assert_eq!(encoder.bytes, [0x58]);
    }

    #[test]
    fn code16gcc_unsuffixed_stack_ops_remain_32_bit() {
        let mut encoder = InstructionEncoder::new();
        encoder.code16 = true;
        encoder.code16gcc = true;
        encoder.encode(&instruction("push", immediate(0))).unwrap();
        assert_eq!(encoder.bytes, [0x66, 0x6a, 0x00]);
    }

    #[test]
    fn segment_register_stack_ops_match_gas() {
        // .code32: `push %ds` = 1e, `pop %es` = 07 (binutils: no prefix).
        let mut encoder = InstructionEncoder::new();
        encoder.encode(&instruction("push", reg("ds"))).unwrap();
        assert_eq!(encoder.bytes, [0x1e]);
        let mut encoder = InstructionEncoder::new();
        encoder.encode(&instruction("pop", reg("es"))).unwrap();
        assert_eq!(encoder.bytes, [0x07]);
        // .code32: the two-byte fs/gs forms.
        let mut encoder = InstructionEncoder::new();
        encoder.encode(&instruction("push", reg("fs"))).unwrap();
        assert_eq!(encoder.bytes, [0x0f, 0xa0]);
        let mut encoder = InstructionEncoder::new();
        encoder.encode(&instruction("pop", reg("gs"))).unwrap();
        assert_eq!(encoder.bytes, [0x0f, 0xa9]);

        // .code16gcc: the unsuffixed 32-bit default adds the inert 0x66
        // that binutils 2.44 emits for `push %ds` (66 1e) in this mode.
        let mut encoder = InstructionEncoder::new();
        encoder.code16 = true;
        encoder.code16gcc = true;
        encoder.encode(&instruction("push", reg("ds"))).unwrap();
        assert_eq!(encoder.bytes, [0x66, 0x1e]);

        // .code16 unsuffixed: no prefix (encode_push16's own segment arms).
        let mut encoder = InstructionEncoder::new();
        encoder.code16 = true;
        encoder.encode(&instruction("push", reg("ds"))).unwrap();
        assert_eq!(encoder.bytes, [0x1e]);
        // .code16 explicit `pushl %ds`: GAS assembles 66 1e here too.
        let mut encoder = InstructionEncoder::new();
        encoder.code16 = true;
        encoder.encode(&instruction("pushl", reg("ds"))).unwrap();
        assert_eq!(encoder.bytes, [0x66, 0x1e]);
    }
}

#[cfg(test)]
mod merged_pr629_followup_tests {
    use super::*;

    fn assemble(line: &str) -> Result<String, String> {
        let mut encoder = InstructionEncoder::new();
        for item in parse_asm(line)? {
            if let AsmItem::Instruction(instr) = item {
                encoder.encode(&instr)?;
            }
        }
        Ok(encoder
            .bytes
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(" "))
    }

    #[test]
    fn x87_integer_memory_forms_match_gnu_as() {
        // Reference bytes: GNU as --32 + objdump. The 16-bit stores were
        // missing, so the i686 cast path's `fisttps` failed to assemble.
        for (line, hex) in [
            ("fists (%esp)", "df 14 24"),
            ("fistps 4(%esp)", "df 5c 24 04"),
            ("fisttps (%esp)", "df 0c 24"),
            ("fisttpl 8(%esp)", "db 4c 24 08"),
            ("filds 2(%esp)", "df 44 24 02"),
            ("fistl (%esp)", "db 14 24"),
        ] {
            assert_eq!(assemble(line).as_deref(), Ok(hex), "{line}");
        }
    }

    #[test]
    fn delegated_hints_preserve_i686_vector_rows_and_local_vex3() {
        assert_eq!(
            assemble("vpdpbusd %ymm3,%ymm1,%ymm2").unwrap(),
            "62 f2 75 28 50 d3"
        );
        assert_eq!(
            assemble("{vex} vpdpbusd %ymm3,%ymm1,%ymm2").unwrap(),
            "c4 e2 75 50 d3"
        );
        assert_eq!(
            assemble("{vex2} vpdpbusd %ymm3,%ymm1,%ymm2").unwrap(),
            "c4 e2 75 50 d3"
        );
        assert_eq!(
            assemble("{vex3} vaddps %xmm1,%xmm2,%xmm3").unwrap(),
            "c4 e1 68 58 d9"
        );
        // GP data operands use the local i686 VEX encoder, not x86-64
        // addressing. Its C4/C5 choice must honor the same typed selector.
        assert_eq!(
            assemble("{vex3} vcvtsi2ssl %eax,%xmm1,%xmm2").unwrap(),
            "c4 e1 72 2a d0"
        );
        assert_eq!(
            assemble("{vex3} vmovd %eax,%xmm2").unwrap(),
            "c4 e1 79 6e d0"
        );
        assert_eq!(
            assemble("{vex} vpcmov %xmm1,%xmm2,%xmm3,%xmm4").unwrap(),
            "8f e8 60 a2 e2 10"
        );
        assert!(assemble("{vex} vmovdqu8 %ymm1,%ymm2").is_err());
        assert_eq!(
            assemble("{vex} vmcall").unwrap_err(),
            "no VEX/XOP encoding for `vmcall'"
        );
        assert_eq!(assemble("vmcall").unwrap(), "0f 01 c1");
    }

    #[test]
    fn unsigned_scalar_evex_conversions_delegate_for_i686_gprs() {
        // GAS 2.47 --32: these default/W0 and explicit-L spellings all use
        // the same EVEX row.  The legacy i686 dispatcher previously rejected
        // every one because it blocked all GP-data operands before its local
        // mnemonic match (which has no EVEX unsigned-conversion arms).
        for (source, bytes) in [
            ("vcvtusi2ss %eax,%xmm1,%xmm2", "62 f1 76 08 7b d0"),
            ("vcvtusi2ss (%eax),%xmm1,%xmm2", "62 f1 76 08 7b 10"),
            ("vcvtusi2ssl %eax,%xmm1,%xmm2", "62 f1 76 08 7b d0"),
            ("vcvtusi2ssl (%eax),%xmm1,%xmm2", "62 f1 76 08 7b 10"),
            ("vcvtusi2sd %eax,%xmm1,%xmm2", "62 f1 77 08 7b d0"),
            ("vcvtusi2sd (%eax),%xmm1,%xmm2", "62 f1 77 08 7b 10"),
            ("vcvtusi2sdl %eax,%xmm1,%xmm2", "62 f1 77 08 7b d0"),
            ("vcvtusi2sdl (%eax),%xmm1,%xmm2", "62 f1 77 08 7b 10"),
            ("{evex} vcvtusi2ss %eax,%xmm1,%xmm2", "62 f1 76 08 7b d0"),
            ("VCVTUSI2SDL (%eax),%xmm1,%xmm2", "62 f1 77 08 7b 10"),
        ] {
            assert_eq!(assemble(source).unwrap(), bytes, "{source}");
        }
    }

    #[test]
    fn unsigned_qword_evex_conversions_keep_the_64_bit_mode_error() {
        for source in [
            "vcvtusi2ssq %eax,%xmm1,%xmm2",
            "vcvtusi2ssq (%eax),%xmm1,%xmm2",
            "vcvtusi2sdq %eax,%xmm1,%xmm2",
            "vcvtusi2sdq (%eax),%xmm1,%xmm2",
        ] {
            assert_eq!(
                assemble(source).unwrap_err(),
                format!(
                    "`{}' is only supported in 64-bit mode",
                    source.split_whitespace().next().unwrap()
                ),
                "{source}"
            );
        }
    }

    #[test]
    fn evex_only_unsigned_conversions_reject_forced_vex() {
        for prefix in ["{vex}", "{vex3}"] {
            let source = format!("{prefix} vcvtusi2ssl %eax,%xmm1,%xmm2");
            assert_eq!(
                assemble(&source).unwrap_err(),
                "no VEX/XOP encoding for `vcvtusi2ss'",
                "{source}"
            );
        }
    }

    #[test]
    fn unavailable_registers_never_cross_the_i686_delegation_boundary() {
        // The shared width check knows that r8d is a 32-bit GPR, but it
        // cannot make r8d *available* in 32-bit mode. The formerly local
        // broadcast path rejected this; unconditional delegation did not.
        for source in [
            "vpbroadcastb %r8d,%xmm1",
            "vpbroadcastw %r8d,%xmm1",
            "vpbroadcastd %r8d,%xmm1",
            "vpbroadcastq %r8,%xmm1",
        ] {
            assert_eq!(
                assemble(source).unwrap_err(),
                format!(
                    "bad register name `%{}'",
                    if source.contains("r8d") { "r8d" } else { "r8" }
                )
            );
        }
        // These were pre-existing, broader delegated-vector defects: the
        // x86-64 core also accepted vector registers 8..31 in .code32.
        for source in [
            "vpbroadcastq %rax,%xmm1",
            "vpbroadcastb %eax,%xmm8",
            "vpbroadcastd %edi,%zmm31",
            "vpabsq %xmm8,%xmm1",
            "{vex} vaddps %xmm8,%xmm0,%xmm1",
            "vpcmov %xmm1,%xmm8,%xmm2,%xmm3",
            "lwpins $1,%r8d,%edx",
            "vmovdqu8 8(%r8d),%zmm1",
            "vaddps %xmm1,%xmm2,%xmm8",
        ] {
            assert!(assemble(source).is_err(), "{source}");
        }
        assert_eq!(
            assemble("vpbroadcastb %eax,%xmm1").unwrap(),
            "62 f2 7d 08 7a c8"
        );
        assert_eq!(
            assemble("vpbroadcastb %edi,%xmm7").unwrap(),
            "62 f2 7d 08 7a ff"
        );
        assert_eq!(
            assemble("vpbroadcastw %edi,%ymm7").unwrap(),
            "62 f2 7d 28 7b ff"
        );
        assert_eq!(
            assemble("vpbroadcastd %edi,%zmm7").unwrap(),
            "62 f2 7d 48 7c ff"
        );
        assert_eq!(assemble("vpabsq %zmm7,%zmm1").unwrap(), "62 f2 fd 48 1f cf");
        assert_eq!(
            assemble("vpcmov %xmm7,%xmm6,%xmm5,%xmm4").unwrap(),
            "8f e8 50 a2 e6 70"
        );
    }

    fn parsed_instruction(line: &str) -> Instruction {
        parse_asm(line)
            .unwrap()
            .into_iter()
            .find_map(|item| match item {
                AsmItem::Instruction(instr) => Some(instr),
                _ => None,
            })
            .expect("expected one instruction")
    }

    #[test]
    fn delegated_code16_address_plan_and_symbol_relocation_are_mode_correct() {
        let mut encoder = InstructionEncoder::new();
        encoder.code16 = true;
        encoder
            .encode(&parsed_instruction("vmovdqu8 64(%bx),%zmm1"))
            .unwrap();
        assert_eq!(encoder.bytes, [0x62, 0xf1, 0x7f, 0x48, 0x6f, 0x4f, 0x01]);
        encoder
            .encode(&parsed_instruction("{vex3} vaddps 8(%eax),%xmm2,%xmm1"))
            .unwrap();
        assert_eq!(
            &encoder.bytes[7..],
            &[0x67, 0xc4, 0xe1, 0x68, 0x58, 0x48, 0x08]
        );
        encoder
            .encode(&parsed_instruction("vpaddd sym(%bx),%zmm1,%zmm2"))
            .unwrap();
        let reloc = encoder.relocations.last().unwrap();
        assert_eq!(reloc.reloc_type, R_386_16);
        assert_eq!(reloc.offset, 20); // 7 + 7 + (EVEX4 + opcode1 + ModR/M1)
        assert_eq!(reloc.symbol, "sym");

        let mut absolute = InstructionEncoder::new();
        absolute.code16 = true;
        absolute
            .encode(&parsed_instruction("vpaddd sym,%zmm1,%zmm2"))
            .unwrap();
        assert_eq!(absolute.bytes, [0x62, 0xf1, 0x75, 0x48, 0xfe, 0x16, 0, 0]);
        assert_eq!(absolute.relocations[0].offset, 6);
        assert_eq!(absolute.relocations[0].reloc_type, R_386_16);
    }

    #[test]
    fn encode_failure_is_transactional_for_bytes_relocations_and_offset() {
        let first = parsed_instruction("vaddps %xmm1,%xmm2,%xmm3");
        let invalid = parsed_instruction("vmovddup bad(%eax){1to2},%xmm1");
        let last = parsed_instruction("vaddps good(%eax),%xmm2,%xmm1");
        let mut candidate = InstructionEncoder::new();
        candidate.encode(&first).unwrap();
        let bytes = candidate.bytes.clone();
        let offset = candidate.offset;
        let relocations = candidate.relocations.len();
        assert!(candidate.encode(&invalid).is_err());
        assert_eq!(candidate.bytes, bytes);
        assert_eq!(candidate.offset, offset);
        assert_eq!(candidate.relocations.len(), relocations);
        candidate.encode(&last).unwrap();

        let mut expected = InstructionEncoder::new();
        expected.encode(&first).unwrap();
        expected.encode(&last).unwrap();
        assert_eq!(candidate.bytes, expected.bytes);
        assert_eq!(candidate.offset, expected.offset);
        assert_eq!(candidate.relocations.len(), expected.relocations.len());
        for (a, b) in candidate.relocations.iter().zip(&expected.relocations) {
            assert_eq!(
                (&a.symbol, a.offset, a.reloc_type),
                (&b.symbol, b.offset, b.reloc_type)
            );
        }
        assert_eq!(candidate.relocations[0].offset, 8); // 4-byte first insn + VEX/op/modrm
    }

    #[test]
    fn decorators_apx_32bit_and_gpr_broadcasts_cannot_silently_fall_back() {
        // A vector-only instruction delegated to x86-64 used to ignore
        // `force_vex`, plus the x86-64 wrapper's decorator check.
        assert!(assemble("{vex} vpaddd %ymm1,%ymm2,%ymm3{%k1}").is_err());
        assert!(assemble("vmovddup (%eax){1to2},%xmm1").is_err());
        assert!(assemble("vmovddup (%eax){1to4},%ymm1").is_err());
        assert_eq!(
            assemble("vmovddup -1024(%eax),%xmm1").unwrap(),
            "c5 fb 12 88 00 fc ff ff"
        );
        // The GPR-source row is EVEX even in 32-bit mode, NEVER VEX 7A.
        assert_eq!(
            assemble("vpbroadcastb %eax,%xmm1").unwrap(),
            "62 f2 7d 08 7a c8"
        );
        assert_eq!(
            assemble("vpbroadcastb %eax,%zmm1").unwrap(),
            "62 f2 7d 48 7a c8"
        );
        assert!(assemble("vpbroadcastb %ah,%xmm1").is_err());
        assert!(assemble("vpbroadcastq %eax,%xmm1").is_err());
        assert!(assemble("{vex} vpbroadcastb %eax,%xmm1").is_err());
        assert_eq!(
            assemble("{nf} {vex} vpaddd %xmm1,%xmm2,%xmm3").unwrap_err(),
            "`{nf}' is only supported in 64-bit mode"
        );
        assert_eq!(
            assemble("{rex2} {vex} vpaddd %xmm1,%xmm2,%xmm3").unwrap_err(),
            "`{rex2}' is only supported in 64-bit mode"
        );
    }
}

#[cfg(test)]
mod split_label_offset_tests {
    use super::split_label_offset;

    #[test]
    fn constant_chains_fold_like_gas() {
        assert_eq!(split_label_offset("ca+16+4"), ("ca", 20));
        assert_eq!(split_label_offset("4+ca"), ("ca", 4));
        assert_eq!(split_label_offset("ca+8-4"), ("ca", 4));
        assert_eq!(split_label_offset("ca-8"), ("ca", -8));
        assert_eq!(split_label_offset("pa_tr_efer + 4"), ("pa_tr_efer", 4));
        assert_eq!(split_label_offset(".Lstr0+1"), (".Lstr0", 1));
        assert_eq!(split_label_offset("plain"), ("plain", 0));
    }

    #[test]
    fn modifier_symbols_keep_the_scan_fallback() {
        // The caller splits a known `@MOD` off the returned symbol.
        assert_eq!(split_label_offset("x@indntpoff+4"), ("x@indntpoff", 4));
        assert_eq!(split_label_offset("x@indntpoff"), ("x@indntpoff", 0));
    }

    /// End to end through the i686 assembler: every base-less spelling
    /// relocates against `ca` with the folded addend, which REL keeps in the
    /// displacement bytes (GAS 2.47 -32: `.data+0x14`, `+0x4`, `+0x4`).
    #[test]
    fn base_less_operands_relocate_against_the_symbol() {
        let dir = std::env::temp_dir().join(format!("lccc-i686-split-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let obj = dir.join("t.o");
        let asm = "    .data\nca: .long 1,2,3,4,5,6,7,8\n    .text\nf:\n    movl ca+16+4, %edx\n    movl 4+ca, %eax\n    movl ca+8-4, %ecx\n    ret\n";
        crate::backend::i686::assembler::assemble(asm, obj.to_str().unwrap(), None).unwrap();
        let bytes = std::fs::read(&obj).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        // No symbol name may carry the arithmetic.
        for bad in [&b"ca+16"[..], b"4+ca", b"ca+8"] {
            assert!(
                !bytes.windows(bad.len()).any(|w| w == bad),
                "symbol named {:?} in the object",
                String::from_utf8_lossy(bad)
            );
        }
        // movl disp32,%edx = 8b 15 <20>; movl moffs,%eax = a1 <4>;
        // movl disp32,%ecx = 8b 0d <4>  (ca is at .data+0).
        for enc in [
            &[0x8b, 0x15, 20, 0, 0, 0][..],
            &[0xa1, 4, 0, 0, 0],
            &[0x8b, 0x0d, 4, 0, 0, 0],
        ] {
            assert!(
                bytes.windows(enc.len()).any(|w| w == enc),
                "missing encoding {enc:02x?}"
            );
        }
    }
}

#[cfg(test)]
mod gotpc_expression_tests {
    use super::gotpc_dot_difference;

    #[test]
    fn dot_minus_label_with_optional_integer_tail() {
        assert_eq!(
            gotpc_dot_difference("+[.Ldotpos_0_7-.Lnum_1_0]"),
            Some((".Lnum_1_0", 0))
        );
        assert_eq!(
            gotpc_dot_difference("+(.Ldotpos_0_7 - .Lx)"),
            Some((".Lx", 0))
        );
        assert_eq!(
            gotpc_dot_difference("+[.Ldotpos_0_7-.Lx]+4"),
            Some((".Lx", 4))
        );
        assert_eq!(
            gotpc_dot_difference("+(.Ldotpos_0_7-.Lx)-0x10"),
            Some((".Lx", -16))
        );
    }

    #[test]
    fn other_expressions_are_not_gotpc_differences() {
        // Not `.` on the left, a compound right side, a symbolic tail, or a
        // subtraction of the whole group: GAS does not fold these into one
        // GOTPC relocation, so the encoder must reject them.
        assert_eq!(gotpc_dot_difference("+[a-.Lx]"), None);
        assert_eq!(gotpc_dot_difference("+[.Ldotpos_0_7-.Lx+4]"), None);
        assert_eq!(gotpc_dot_difference("+[.Ldotpos_0_7-.Lx]+y"), None);
        assert_eq!(gotpc_dot_difference("-[.Ldotpos_0_7-.Lx]"), None);
        assert_eq!(gotpc_dot_difference("+[.Ldotpos_0_7-.Lx"), None);
        assert_eq!(gotpc_dot_difference("+4"), None);
    }
}

#[cfg(test)]
mod vector_modifier_relocation_tests {
    use super::*;

    #[test]
    fn vector_addresses_keep_i686_relocation_semantics() {
        for template in [
            "vpbroadcastd MEM, %zmm1",
            "vpslld $3, MEM, %xmm1",
            "vpshufd $3, MEM, %ymm1",
            "vextracti32x4 $1, %zmm1, MEM",
            "vpcmov MEM, %xmm1, %xmm2, %xmm3",
            "pshufd $3, MEM, %xmm1",
            "vgatherdps %xmm1, MEM, %xmm3",
            "vgatherdps MEM, %zmm3{%k1}",
        ] {
            let base = if template.starts_with("vgather") {
                if template.contains("%zmm3") {
                    "(%eax,%zmm2,4)"
                } else {
                    "(%eax,%xmm2,4)"
                }
            } else {
                "(%eax)"
            };
            for base in [base, ""] {
                if template.starts_with("vgather") && base.is_empty() {
                    continue;
                }
                for (modifier, expected_type) in [
                    ("GOT", R_386_GOT32),
                    ("GOTOFF", R_386_GOTOFF),
                    ("PLT", R_386_PLT32),
                    ("NTPOFF", R_386_TLS_LE),
                    ("TPOFF", R_386_TLS_LE_32),
                    ("DTPOFF", R_386_TLS_LDO_32),
                ] {
                    for addend in [0, 17, -17] {
                        let line =
                            template.replace("MEM", &format!("anchor@{modifier}{addend:+}{base}"));
                        let mut encoder = InstructionEncoder::new();
                        for item in parse_asm(&line).unwrap() {
                            if let AsmItem::Instruction(instr) = item {
                                encoder
                                    .encode(&instr)
                                    .unwrap_or_else(|e| panic!("{line}: {e}"));
                            }
                        }
                        assert_eq!(encoder.relocations.len(), 1, "{line}");
                        let reloc = &encoder.relocations[0];
                        assert_eq!(reloc.symbol, "anchor", "{line}");
                        assert_eq!(reloc.reloc_type, expected_type, "{line}");
                        assert_eq!(reloc.addend, addend, "{line}");
                    }
                }
                for modifier in ["TLSGD", "TLSLDM", "GOTNTPOFF", "INDNTPOFF", "TLSDESC"] {
                    let line = template.replace("MEM", &format!("anchor@{modifier}{base}"));
                    let mut encoder = InstructionEncoder::new();
                    for item in parse_asm(&line).unwrap() {
                        if let AsmItem::Instruction(instr) = item {
                            assert!(encoder.encode(&instr).is_err(), "{line}");
                        }
                    }
                }
            }
        }
    }
}

/// Encoding minimality, pinned at the boundaries where the choice flips.
///
/// The Intel SDM defines more than one legal encoding for these families, so
/// an assembler can be *correct* and still wasteful. `scripts/
/// sdm_choice_families.py` holds the complete family list as data and checks
/// it against the SDM; this module checks that the encoder actually picks the
/// short side at the value where it stops being legal.
///
/// The accumulator forms are a genuine crossover, not a fixed preference:
/// `addl $1,%eax` is 3 bytes as `83 c0 01` and 5 as `05 01 00 00 00`, while
/// `addl $1000,%eax` is 5 bytes as `05 e8 03 00 00` and 6 as `81 c0 e8 03 00
/// 00`. An encoder that always prefers either one is wrong on half the range.
#[cfg(test)]
mod encoding_choice_minimality_tests {
    use super::*;

    fn assemble(line: &str) -> Result<String, String> {
        let mut encoder = InstructionEncoder::new();
        for item in parse_asm(line)? {
            if let AsmItem::Instruction(instr) = item {
                encoder.encode(&instr)?;
            }
        }
        Ok(encoder
            .bytes
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(" "))
    }

    /// Every family, on both sides of its sign-extension edge. Bytes are GNU
    /// as 2.47's for the same line.
    #[test]
    fn shortest_encoding_is_chosen_across_every_choice_family() {
        for (line, hex) in [
            // imm8 sign-extended (0x83) beats imm32 (0x81) up to 127.
            ("addl $1, %eax", "83 c0 01"),
            ("addl $-1, %eax", "83 c0 ff"),
            ("addl $127, %ecx", "83 c1 7f"),
            ("addl $-128, %ecx", "83 c1 80"),
            // ... and stops being legal at 128 / -129.
            ("addl $128, %ecx", "81 c1 80 00 00 00"),
            ("addl $-129, %ecx", "81 c1 7f ff ff ff"),
            // The accumulator form skips ModR/M but is wider than imm8, so it
            // only wins once the immediate no longer fits a signed byte.
            ("addl $1000, %eax", "05 e8 03 00 00"),
            ("addl $2147483647, %eax", "05 ff ff ff 7f"),
            ("addl $1000, %ecx", "81 c1 e8 03 00 00"),
            // A memory destination takes the same imm8 row.
            ("addl $1, (%esp)", "83 04 24 01"),
            // 16-bit: the imm8 still sign-extends, so the unsigned spelling of
            // -1 takes the short form.
            ("addw $65535, %ax", "66 83 c0 ff"),
            // Byte operands have no imm8 choice: one immediate width only.
            ("addb $-1, %al", "04 ff"),
            ("addb $1, %cl", "80 c1 01"),
            // imul: 0x6B is the same instruction with the immediate narrowed.
            ("imull $5, %ecx", "6b c9 05"),
            ("imull $-1, %ecx", "6b c9 ff"),
            ("imull $0xffffffff, %ecx", "6b c9 ff"),
            ("imull $1, %eax", "6b c0 01"),
            ("imull $1000, %ecx", "69 c9 e8 03 00 00"),
            ("imull $5, (%edi), %ecx", "6b 0f 05"),
            // test: the accumulator form drops ModR/M.
            ("testl $1, %eax", "a9 01 00 00 00"),
            ("testl $1, %ecx", "f7 c1 01 00 00 00"),
            // push: imm8 vs imm32.
            ("pushl $1", "6a 01"),
            ("pushl $1000", "68 e8 03 00 00"),
            // 32-bit-mode register short forms; 0x40-0x4F is not REX here.
            ("incl %eax", "40"),
            ("decl %ecx", "49"),
            // xchg with the accumulator: one byte, and 0x90 is the NOP.
            ("xchgl %eax, %edx", "92"),
            // Shift by one has no immediate field at all.
            ("shll $1, %eax", "d1 e0"),
            // mov: the register form needs no ModR/M for any register.
            ("movl $1, %eax", "b8 01 00 00 00"),
            ("movl $1, %ecx", "b9 01 00 00 00"),
        ] {
            assert_eq!(assemble(line).as_deref(), Ok(hex), "{line}");
        }
    }

    /// The short form must never be taken when it would change the value: an
    /// unsigned immediate above the signed range that is NOT the truncated
    /// spelling of a negative stays wide.
    #[test]
    fn imm8_is_only_taken_when_it_sign_extends_back() {
        // 0x80 is +128 as an unsigned byte but -128 sign-extended, so the
        // byte form cannot represent it.
        assert_eq!(
            assemble("addl $128, %ecx").as_deref(),
            Ok("81 c1 80 00 00 00")
        );
        // 0xffffff80 IS -128 truncated, so it takes the short form.
        assert_eq!(
            assemble("addl $0xffffff80, %ecx").as_deref(),
            Ok("83 c1 80")
        );
    }
}

#[cfg(test)]
mod x87_integer_and_conditional_tests {
    use super::*;

    fn assemble(line: &str) -> Result<String, String> {
        let mut encoder = InstructionEncoder::new();
        for item in parse_asm(line)? {
            if let AsmItem::Instruction(instr) = item {
                encoder.encode(&instr)?;
            }
        }
        Ok(encoder
            .bytes
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(" "))
    }

    /// Golden bytes for the integer arithmetic forms come from GNU as 2.47's
    /// own encoding test: `gas/testsuite/gas/i386/float.s`, whose expected
    /// listing `float.l` records `fiadds (%ebx)` as `DE 03` and `fiaddl
    /// (%ebx)` as `DA 03`, with the same `/digit` in both blocks.
    #[test]
    fn x87_integer_arithmetic_matches_gnu_as_2_47() {
        for (line, hex) in [
            ("fiadds (%ebx)", "de 03"),
            ("fiaddl (%ebx)", "da 03"),
            ("fimuls (%ebx)", "de 0b"),
            ("fimull (%ebx)", "da 0b"),
            ("fisubs (%ebx)", "de 23"),
            ("fisubl (%ebx)", "da 23"),
            ("fisubrs (%ebx)", "de 2b"),
            ("fisubrl (%ebx)", "da 2b"),
            ("fidivs (%ebx)", "de 33"),
            ("fidivl (%ebx)", "da 33"),
            ("fidivrs (%ebx)", "de 3b"),
            ("fidivrl (%ebx)", "da 3b"),
        ] {
            assert_eq!(assemble(line).as_deref(), Ok(hex), "{line}");
        }
    }

    /// `ficom`/`ficomp` follow the same two-block layout at `/2` and `/3`
    /// (SDM Vol. 2A `FICOM`/`FICOMP`: `DE /2`, `DE /3` for m16int and `DA /2`,
    /// `DA /3` for m32int).
    #[test]
    fn x87_integer_compare_uses_the_sdm_digits() {
        for (line, hex) in [
            ("ficoms (%ebx)", "de 13"),
            ("ficoml (%ebx)", "da 13"),
            ("ficomps (%ebx)", "de 1b"),
            ("ficompl (%ebx)", "da 1b"),
        ] {
            assert_eq!(assemble(line).as_deref(), Ok(hex), "{line}");
        }
    }

    #[test]
    fn x87_compare_into_flags_matches_gnu_as_2_47() {
        // `float.l`: `fcomi %st(2)` = DB F2, `fcomip %st(3)` = DF F3,
        // `fucomi %st(4)` = DB EC, `fucomip %st(5)` = DF ED.
        for (line, hex) in [
            ("fcomi %st(2)", "db f2"),
            ("fcomi %st(2),%st", "db f2"),
            ("fcomi", "db f1"),
            ("fcomip %st(3)", "df f3"),
            ("fcomip %st(3),%st", "df f3"),
            ("fucomi %st(4)", "db ec"),
            ("fucomip %st(5)", "df ed"),
            // The i686 cast path emits this spelling for x87 -> u64; it has to
            // keep assembling to the same two bytes.
            ("fucomip %st(1), %st", "df e9"),
        ] {
            assert_eq!(assemble(line).as_deref(), Ok(hex), "{line}");
        }
        // The implicit `st(0)` is the *second* operand; this order names a
        // different comparison and must not be encoded as `fcomi %st(2)`.
        assert!(assemble("fcomi %st,%st(2)").is_err());
    }

    /// `FCMOVcc`/`FFREEP` take `ST(0)` as their implicit first operand and the
    /// register number in ModR/M.r/m, with the condition in the reg field
    /// (SDM Vol. 2A: `DA C0+i`, `DA C8+i`, `DA D0+i`, `DA D8+i`, `DB C0+i`,
    /// `DB C8+i`, `DB D0+i`, `DB D8+i`; `FFREEP` is `DF C0+i`).
    #[test]
    fn x87_conditional_moves_and_ffreep() {
        for (line, hex) in [
            ("fcmovb %st(1)", "da c1"),
            ("fcmove %st(2)", "da ca"),
            ("fcmovbe %st(3)", "da d3"),
            ("fcmovu %st(4)", "da dc"),
            ("fcmovnb %st(5)", "db c5"),
            ("fcmovne %st(6)", "db ce"),
            ("fcmovnbe %st(7)", "db d7"),
            ("fcmovnu %st(1)", "db d9"),
            ("fcmovb %st(1),%st", "da c1"),
            // `a`/`ae`/`na`/`nae` are the integer names of the same four
            // status-word tests (above = not below-or-equal), so they decode
            // onto the B/NB/BE/NBE encodings instead of inventing new ones.
            ("fcmovnae %st(1)", "da c1"),
            ("fcmovna %st(3)", "da d3"),
            ("fcmovae %st(5)", "db c5"),
            ("fcmova %st(7)", "db d7"),
            ("ffreep %st(3)", "df c3"),
            ("ffreep %st", "df c0"),
        ] {
            assert_eq!(assemble(line).as_deref(), Ok(hex), "{line}");
        }
        // The condition is part of the mnemonic, not of the register: the
        // implicit `st(0)` has to be last, as the table's `{ FloatReg, FloatAcc }`
        // operand order says.
        assert!(assemble("fcmovb %st,%st(1)").is_err());
    }

    #[test]
    fn bare_fisttp_is_the_word_form() {
        // GAS 2.47 assembles an x87 integer operand without a suffix as
        // 16 bits (`fild`, `fist`, `fistp` and `fisttp` alike), and spells
        // the 64-bit store `fisttpll` or `fisttpq`. The bare mnemonic used to
        // be taken for the 64-bit form here, which stores eight bytes where
        // GAS stores two.
        assert_eq!(assemble("fisttp 8(%esp)").as_deref(), Ok("df 4c 24 08"));
        assert_eq!(assemble("fisttps 8(%esp)").as_deref(), Ok("df 4c 24 08"));
        assert_eq!(assemble("fisttpq 8(%esp)").as_deref(), Ok("dd 4c 24 08"));
        assert_eq!(assemble("fisttpll 8(%esp)").as_deref(), Ok("dd 4c 24 08"));
    }
}

#[cfg(test)]
mod symbol_offset_tests {
    use super::split_label_offset;

    #[test]
    fn chained_addends_fold_like_gas() {
        // `as` on `movl vminfo+31+4, %eax` emits R_386_32 against `vminfo`
        // with 0x23 in the field (verified with binutils 2.47); the boot code
        // relies on it for 64-bit field copies.
        assert_eq!(split_label_offset("boot_params+38+4"), ("boot_params", 42));
        assert_eq!(split_label_offset("vminfo+31+4"), ("vminfo", 35));
        assert_eq!(split_label_offset("sym-4+2"), ("sym", -2));
        assert_eq!(split_label_offset("sym+8-10"), ("sym", -2));
    }

    #[test]
    fn hexadecimal_addends_are_numbers_not_symbol_text() {
        // The old `parse::<i64>()` refused `0x10` and then returned a "symbol"
        // named `sym+0x10`.  GAS reads it as the number it is.
        assert_eq!(split_label_offset("sym+0x10"), ("sym", 16));
        assert_eq!(split_label_offset("sym-0x10"), ("sym", -16));
    }

    #[test]
    fn a_plain_symbol_and_a_symbol_difference_are_untouched() {
        assert_eq!(split_label_offset("plain"), ("plain", 0));
        // `a-b` is a symbol difference, not a symbol plus a constant: the tail
        // is not a constant expression, so nothing may be split off.
        assert_eq!(split_label_offset("a-b"), ("a-b", 0));
        // Whitespace around the sign is allowed, as in `pa_tr_efer + 4`.
        assert_eq!(split_label_offset("pa_tr_efer + 4"), ("pa_tr_efer", 4));
    }
}

#[cfg(test)]
mod sse34_completeness_tests {
    use super::*;
    #[test]
    fn missing_legacy_forms_have_mode_correct_bytes() {
        for (source, expected) in [
            ("phaddsw %mm1,%mm2", "0f3803d1"),
            ("pcmpeqq %xmm1,%xmm2", "660f3829d1"),
            ("pcmpestri $255,%xmm1,%xmm2", "660f3a61d1ff"),
            ("lddqu (%eax),%xmm2", "f20ff010"),
            ("movntdqa (%eax),%xmm2", "660f382a10"),
            ("extrq $7,$9,%xmm2", "660f78c20907"),
            ("crc32w 128(%eax),%edx", "66f20f38f19080000000"),
            ("popcntw (%eax),%dx", "66f30fb810"),
        ] {
            let mut e = InstructionEncoder::new();
            for item in parse_asm(source).unwrap() {
                if let AsmItem::Instruction(i) = item {
                    e.encode(&i).unwrap();
                }
            }
            assert_eq!(
                e.bytes
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>(),
                expected,
                "{source}"
            );
        }
    }
}

#[cfg(test)]
mod cmov_condition_alias_tests {
    use super::*;

    /// Encode one instruction to lowercase hex (no separators), mirroring GAS.
    fn enc(line: &str) -> Result<String, String> {
        let mut e = InstructionEncoder::new();
        for item in parse_asm(line)? {
            if let AsmItem::Instruction(i) = item {
                e.encode(&i)?;
            }
        }
        Ok(e.bytes
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>())
    }

    /// Every GAS condition-code alias must encode with an explicit `l` suffix.
    /// Reference bytes: GNU as --32 + objdump (`cmov{cc}l %ebx,%eax` =
    /// `0f (40+cc) c3`). The i686 dispatch historically listed only the canonical
    /// spellings, so aliases like `cmovpel`/`cmovnael`/`cmovngel` failed to
    /// assemble even though `cc_from_mnemonic` and the x86-64 backend accept
    /// them. This pins GAS parity for all 30 spellings.
    #[test]
    fn cmov_l_aliases_match_gas() {
        for (line, expected) in [
            ("cmovol %ebx,%eax", "0f40c3"),
            ("cmovnol %ebx,%eax", "0f41c3"),
            ("cmovbl %ebx,%eax", "0f42c3"),
            ("cmovcl %ebx,%eax", "0f42c3"),
            ("cmovnael %ebx,%eax", "0f42c3"),
            ("cmovael %ebx,%eax", "0f43c3"),
            ("cmovnbl %ebx,%eax", "0f43c3"),
            ("cmovncl %ebx,%eax", "0f43c3"),
            ("cmovel %ebx,%eax", "0f44c3"),
            ("cmovzl %ebx,%eax", "0f44c3"),
            ("cmovnel %ebx,%eax", "0f45c3"),
            ("cmovnzl %ebx,%eax", "0f45c3"),
            ("cmovbel %ebx,%eax", "0f46c3"),
            ("cmovnal %ebx,%eax", "0f46c3"),
            ("cmoval %ebx,%eax", "0f47c3"),
            ("cmovnbel %ebx,%eax", "0f47c3"),
            ("cmovsl %ebx,%eax", "0f48c3"),
            ("cmovnsl %ebx,%eax", "0f49c3"),
            ("cmovpl %ebx,%eax", "0f4ac3"),
            ("cmovpel %ebx,%eax", "0f4ac3"),
            ("cmovnpl %ebx,%eax", "0f4bc3"),
            ("cmovpol %ebx,%eax", "0f4bc3"),
            ("cmovll %ebx,%eax", "0f4cc3"),
            ("cmovngel %ebx,%eax", "0f4cc3"),
            ("cmovgel %ebx,%eax", "0f4dc3"),
            ("cmovnll %ebx,%eax", "0f4dc3"),
            ("cmovlel %ebx,%eax", "0f4ec3"),
            ("cmovngl %ebx,%eax", "0f4ec3"),
            ("cmovgl %ebx,%eax", "0f4fc3"),
            ("cmovnlel %ebx,%eax", "0f4fc3"),
        ] {
            assert_eq!(enc(line).unwrap(), expected, "{line}");
        }
    }

    /// Same parity for the 16-bit `w` suffix (`66 0f (40+cc) c3`).
    #[test]
    fn cmov_w_aliases_match_gas() {
        for (line, expected) in [
            ("cmovow %bx,%ax", "660f40c3"),
            ("cmovnow %bx,%ax", "660f41c3"),
            ("cmovbw %bx,%ax", "660f42c3"),
            ("cmovcw %bx,%ax", "660f42c3"),
            ("cmovnaew %bx,%ax", "660f42c3"),
            ("cmovaew %bx,%ax", "660f43c3"),
            ("cmovnbw %bx,%ax", "660f43c3"),
            ("cmovncw %bx,%ax", "660f43c3"),
            ("cmovew %bx,%ax", "660f44c3"),
            ("cmovzw %bx,%ax", "660f44c3"),
            ("cmovnew %bx,%ax", "660f45c3"),
            ("cmovnzw %bx,%ax", "660f45c3"),
            ("cmovbew %bx,%ax", "660f46c3"),
            ("cmovnaw %bx,%ax", "660f46c3"),
            ("cmovaw %bx,%ax", "660f47c3"),
            ("cmovnbew %bx,%ax", "660f47c3"),
            ("cmovsw %bx,%ax", "660f48c3"),
            ("cmovnsw %bx,%ax", "660f49c3"),
            ("cmovpw %bx,%ax", "660f4ac3"),
            ("cmovpew %bx,%ax", "660f4ac3"),
            ("cmovnpw %bx,%ax", "660f4bc3"),
            ("cmovpow %bx,%ax", "660f4bc3"),
            ("cmovlw %bx,%ax", "660f4cc3"),
            ("cmovngew %bx,%ax", "660f4cc3"),
            ("cmovgew %bx,%ax", "660f4dc3"),
            ("cmovnlw %bx,%ax", "660f4dc3"),
            ("cmovlew %bx,%ax", "660f4ec3"),
            ("cmovngw %bx,%ax", "660f4ec3"),
            ("cmovgw %bx,%ax", "660f4fc3"),
            ("cmovnlew %bx,%ax", "660f4fc3"),
        ] {
            assert_eq!(enc(line).unwrap(), expected, "{line}");
        }
    }

    /// The bare spellings `cmovl` (less) and `cmovnl` (not-less = ge) are
    /// ambiguous: the trailing `l` is the condition, not a width suffix. The
    /// encoder must infer width from the destination and NOT strip the `l`.
    #[test]
    fn cmov_suffixless_l_and_nl_infer_width() {
        // 32-bit destinations: no 66 prefix.
        assert_eq!(enc("cmovl %ebx,%eax").unwrap(), "0f4cc3");
        assert_eq!(enc("cmovnl %ebx,%eax").unwrap(), "0f4dc3");
        // 16-bit destinations: 66 prefix, same condition opcodes.
        assert_eq!(enc("cmovl %bx,%ax").unwrap(), "660f4cc3");
        assert_eq!(enc("cmovnl %bx,%ax").unwrap(), "660f4dc3");
        // Explicit width suffix on the same conditions still works.
        assert_eq!(enc("cmovll %ebx,%eax").unwrap(), "0f4cc3");
        assert_eq!(enc("cmovnll %ebx,%eax").unwrap(), "0f4dc3");
    }

    /// An unknown condition must still be a hard error (fail-closed), so the
    /// generic dispatch cannot silently accept a typo.
    #[test]
    fn cmov_rejects_unknown_condition() {
        assert!(enc("cmovfool %ebx,%eax").is_err());
        assert!(enc("cmovq %ebx,%eax").is_err());
    }
}

/// The width of a general register against the width of the operation, in
/// 32- and 16-bit code. Bytes of GNU as 2.47 (`--32`, and behind `.code16`);
/// it refuses every statement that is refused here.
#[cfg(test)]
mod operand_width_tests {
    use super::*;

    fn enc(line: &str, code16: bool) -> Result<String, String> {
        let mut e = InstructionEncoder::new();
        e.code16 = code16;
        for item in parse_asm(line)? {
            if let AsmItem::Instruction(i) = item {
                e.encode(&i)?;
            }
        }
        Ok(e.bytes
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>())
    }

    /// The encoders took the operand size from the suffix and a register
    /// by its number: `addw $-3, %ecx` added to `%cx`, `movb $0x90, %cx`
    /// wrote `%cl`, `sall %cl` shifted `%ecx` by one and `mulb %ecx`
    /// multiplied by `%cl`.
    #[test]
    fn a_suffix_holds_the_registers_to_its_width() {
        for statement in [
            "adcb %ebp, (%esp)",
            "adcl (%edx), %cx",
            "addl $0x1234, %al",
            "addw $-3, %ecx",
            "andl %dh, %dh",
            "cmpl %cl, %cl",
            "bsfw (%ebp), %ecx",
            "bsfl 0x1000, %cx",
            "bsrl %cx, %cx",
            "decw %ebp",
            "divl %cl",
            "imull %cx, %cx",
            "imulw $7, (%ebp), %ecx",
            "leal (%edx), %cx",
            "leaw (%edx), %ebp",
            "movb $0x90, %cx",
            "movw %cl, %cl",
            "mulb %ecx",
            "pushw %ecx",
            "rcll %cl, %cx",
            "rcll %cx",
            "rclw $1, %dh",
            "sall %cl",
            "sall %dh",
            "shrb %ebp",
            "testl %cx, %cx",
            "xchgw %ebp, %eax",
            "xchgw %eax, %eax",
            "xchgl %ax, %ax",
            "xaddb %cx, (%edx)",
            "cmpxchgl %cx, 0x12(%ebx,%esi,4)",
            "xorb $5, %ax",
            "callw *%ebp",
            "calll *%cx",
            "calll %cx",
            "jmpl *%cx",
            "jmpw *%ecx",
        ] {
            for code16 in [false, true] {
                assert!(
                    enc(statement, code16).is_err(),
                    "`{statement}` was assembled (16-bit code: {code16})"
                );
            }
        }
    }

    #[test]
    fn what_agrees_is_assembled_in_either_code() {
        for (statement, in_32, in_16) in [
            ("addw $-3, %cx", "6683c1fd", "83c1fd"),
            ("addl $0x1234, %eax", "0534120000", "660534120000"),
            ("addb $5, %al", "0405", "0405"),
            ("movb $0x90, %cl", "b190", "b190"),
            ("movw %cx, %dx", "6689ca", "89ca"),
            ("lea (%edx), %cx", "668d0a", "678d0a"),
            ("leal (%edx), %ecx", "8d0a", "67668d0a"),
            ("imulw $7, (%ebp), %cx", "666b4d0007", "676b4d0007"),
            ("shll %cl, %edx", "d3e2", "66d3e2"),
            ("shlw %cl, %dx", "66d3e2", "d3e2"),
            ("shrb %cl, %dh", "d2ee", "d2ee"),
            ("shld %cl, %eax, %ebx", "0fa5c3", "660fa5c3"),
            ("shld %cl, %ax, %bx", "660fa5c3", "0fa5c3"),
            ("rcll %ecx", "d1d1", "66d1d1"),
            ("xchgw %bp, %ax", "6695", "95"),
            ("xchg %eax, %ebp", "95", "6695"),
            ("xchg %eax, %eax", "90", "6690"),
            ("xchgw %ax, %ax", "6690", "90"),
            ("pushw %cx", "6651", "51"),
            ("pushl %ecx", "51", "6651"),
            ("decw %bp", "664d", "4d"),
            ("incl %ebp", "45", "6645"),
            ("calll *%ecx", "ffd1", "66ffd1"),
            ("callw *%cx", "66ffd1", "ffd1"),
            ("jmpl *%ecx", "ffe1", "66ffe1"),
            ("jmpw *%cx", "66ffe1", "ffe1"),
            ("call *%cx", "66ffd1", "ffd1"),
            ("bsfw (%ebp), %cx", "660fbc4d00", "670fbc4d00"),
            ("testl %ecx, %ecx", "85c9", "6685c9"),
            (
                "cmpxchgl %ecx, 0x12(%ebx,%esi,4)",
                "0fb14cb312",
                "67660fb14cb312",
            ),
            ("xaddb %cl, (%edx)", "0fc00a", "670fc00a"),
            ("popcntw %cx, %dx", "66f30fb8d1", "f30fb8d1"),
            ("crc32w %cx, %ecx", "66f20f38f1c9", "f20f38f1c9"),
            ("cmova %cx, %dx", "660f47d1", "0f47d1"),
            ("cmova %ecx, %edx", "0f47d1", "660f47d1"),
            ("cmova (%bx), %edx", "670f4717", "660f4717"),
        ] {
            assert_eq!(enc(statement, false).as_deref(), Ok(in_32), "{statement}");
            assert_eq!(
                enc(statement, true).as_deref(),
                Ok(in_16),
                "{statement} in 16-bit code"
            );
        }
        // `data16` sets the size of a statement whose registers have the
        // other one.
        assert_eq!(
            enc("data16 addl %eax, %ebx", false).as_deref(),
            Ok("6601c3")
        );
        assert_eq!(enc("data16 pushl %eax", false).as_deref(), Ok("6650"));
        assert_eq!(enc("data16 call *%eax", false).as_deref(), Ok("66ffd0"));
    }

    /// A direct jump has no sized spelling (`jmpl label` was assembled,
    /// and in 16-bit code to `66 e9` and a 32-bit displacement); a direct
    /// call has both.
    #[test]
    fn a_direct_jump_has_no_sized_spelling() {
        for code16 in [false, true] {
            for statement in ["jmpl sym", "jmpw sym", "jmpl 1f\n1:"] {
                assert!(
                    enc(statement, code16).is_err(),
                    "`{statement}` was assembled (16-bit code: {code16})"
                );
            }
        }
        assert_eq!(enc("jmp sym", false).as_deref(), Ok("e900000000"));
        assert_eq!(enc("jmp sym", true).as_deref(), Ok("e90000"));
        assert_eq!(enc("calll sym", false).as_deref(), Ok("e800000000"));
        assert_eq!(enc("calll sym", true).as_deref(), Ok("66e800000000"));
        assert_eq!(enc("callw sym", false).as_deref(), Ok("66e80000"));
        assert_eq!(enc("callw sym", true).as_deref(), Ok("e80000"));
        assert_eq!(enc("jmpl *sym", false).as_deref(), Ok("ff2500000000"));
        assert_eq!(enc("jmpl *sym", true).as_deref(), Ok("66ff260000"));
    }

    /// A 16-bit offset has to be one, and so has the selector beside a
    /// 32-bit offset; beside a 16-bit offset GNU as cuts the selector.
    #[test]
    fn a_far_branch_s_numbers_fit_their_fields() {
        for statement in [
            "ljmpw $0x1234, $0x10000",
            "ljmpw $0x1234, $0x12345678",
            "ljmpw $0x1234, $-0x8001",
            "ljmpw $0x1234, $0xffff7fff",
            "lcallw $0x1234, $0x10000",
            "jmpw $0x1234, $0x12345678",
            "callw $0x1234, $0x12345678",
            "ljmpl $0x10000, $0",
            "ljmpl $-0x8001, $0",
            "ljmpl $0xffff7fff, $0",
            "lcalll $0x10000, $0",
        ] {
            for code16 in [false, true] {
                assert!(
                    enc(statement, code16).is_err(),
                    "`{statement}` was assembled (16-bit code: {code16})"
                );
            }
        }
        // The size without a suffix is the code's.
        assert!(enc("ljmp $0x10000, $0", false).is_err());
        assert!(enc("lcall $0x10000, $0", false).is_err());
        assert!(enc("ljmp $0x1234, $0x10000", true).is_err());
        assert_eq!(enc("ljmp $0x10000, $0", true).as_deref(), Ok("ea00000000"));
        for (statement, in_32, in_16) in [
            ("ljmpw $0x1234, $0xffff", "66eaffff3412", "eaffff3412"),
            ("ljmpw $0x1234, $-0x8000", "66ea00803412", "ea00803412"),
            ("ljmpw $0x1234, $0xffff8000", "66ea00803412", "ea00803412"),
            ("ljmpw $0x10000, $0", "66ea00000000", "ea00000000"),
            ("ljmpw $-0x8001, $0", "66ea0000ff7f", "ea0000ff7f"),
            ("ljmpl $0xffff, $0", "ea00000000ffff", "66ea00000000ffff"),
            ("ljmpl $-0x8000, $0", "ea000000000080", "66ea000000000080"),
            (
                "ljmpl $0xffffffff, $0",
                "ea00000000ffff",
                "66ea00000000ffff",
            ),
            (
                "ljmpl $0x1234, $0x100000000",
                "ea000000003412",
                "66ea000000003412",
            ),
            (
                "ljmpl $0x1234, $-0x80000001",
                "eaffffff7f3412",
                "66eaffffff7f3412",
            ),
            ("lcallw $0x10000, $0", "669a00000000", "9a00000000"),
        ] {
            assert_eq!(enc(statement, false).as_deref(), Ok(in_32), "{statement}");
            assert_eq!(
                enc(statement, true).as_deref(),
                Ok(in_16),
                "{statement} in 16-bit code"
            );
        }
    }

    /// What `lods` and `outs` read is written through a register.
    #[test]
    fn an_implied_address_names_a_register() {
        for statement in [
            "lodsb 0x1000",
            "lodsl 0x1000",
            "lodsw 0x1000, %ax",
            "outsb 0x1000, (%dx)",
            "outsw 0x1000, %dx",
        ] {
            for code16 in [false, true] {
                assert!(
                    enc(statement, code16).is_err(),
                    "`{statement}` was assembled (16-bit code: {code16})"
                );
            }
        }
        assert_eq!(enc("lodsb (%esi)", false).as_deref(), Ok("ac"));
        assert_eq!(enc("lodsb (%esi,%eax)", false).as_deref(), Ok("ac"));
        assert_eq!(enc("outsb (%esi), %dx", false).as_deref(), Ok("6e"));
        assert_eq!(
            enc("outsb 0x1234(,%edi,2), %dx", false).as_deref(),
            Ok("6e")
        );
        assert_eq!(enc("outsb 4(%eax), (%dx)", false).as_deref(), Ok("6e"));
        assert_eq!(enc("outsb %es:(%esi), %dx", false).as_deref(), Ok("266e"));
        assert_eq!(enc("insb (%dx), 4(%edi,%eax)", false).as_deref(), Ok("6c"));
        // `(%dx)` is the port while no index register has been named,
        // and with nothing beside the register.
        for statement in [
            "outsb 0x1234(,%edi,2), (%dx)",
            "outsb (%esi,%eax), (%dx)",
            "outsb (%esi), 4(%dx)",
            "outsb (%esi), %es:(%dx)",
            "insb 4(%dx), (%edi)",
            "insb %es:(%dx), (%edi)",
        ] {
            assert!(
                enc(statement, false).is_err(),
                "`{statement}` was assembled"
            );
        }
    }
}

/// Prefix words in 32-bit code. The bytes are GNU as 2.47's (`as --32`).
#[cfg(test)]
mod prefix_word_tests {
    use super::*;

    fn assemble(line: &str) -> Result<String, String> {
        let mut encoder = InstructionEncoder::new();
        for item in parse_asm(line)? {
            if let AsmItem::Instruction(instruction) = item {
                encoder.encode(&instruction)?;
            }
        }
        Ok(encoder
            .bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .join(" "))
    }

    fn hex(line: &str) -> String {
        assemble(line).unwrap_or_else(|error| panic!("`{line}`: {error}"))
    }

    fn fail_msg(line: &str) -> String {
        match assemble(line) {
            Ok(bytes) => panic!("`{line}` was assembled: {bytes}"),
            Err(error) => error,
        }
    }

    /// `lock` and the HLE hints in front of an instruction whose memory
    /// operand is a bare symbol: memory, at the symbol's address.  Every
    /// `lock` row was "expecting lockable instruction after `lock'", and
    /// the `xrelease mov` "memory destination needed".  The check ran on
    /// the operands as they are parsed, where a bare symbol is still a
    /// label; the x86-64 encoder makes it memory first.
    #[test]
    fn a_bare_symbol_is_memory_to_lock() {
        for (line, bytes) in [
            ("lock incl counter", "f0 ff 05 00 00 00 00"),
            ("lock decl counter", "f0 ff 0d 00 00 00 00"),
            ("lock addl $1, counter", "f0 83 05 00 00 00 00 01"),
            ("lock xaddl %eax, counter", "f0 0f c1 05 00 00 00 00"),
            ("lock cmpxchgl %ecx, counter", "f0 0f b1 0d 00 00 00 00"),
            ("lock incw counter", "66 f0 ff 05 00 00 00 00"),
            ("lock incb counter", "f0 fe 05 00 00 00 00"),
            ("lock btsl $1, counter", "f0 0f ba 2d 00 00 00 00 01"),
            ("lock xchgl %eax, counter", "f0 87 05 00 00 00 00"),
            ("lock negl counter", "f0 f7 1d 00 00 00 00"),
            ("lock orl %eax, counter", "f0 09 05 00 00 00 00"),
            ("xacquire lock incl counter", "f2 f0 ff 05 00 00 00 00"),
            ("xrelease movl %eax, counter", "f3 89 05 00 00 00 00"),
            ("xrelease movb %al, counter", "f3 88 05 00 00 00 00"),
            ("xrelease movl %ebx, counter", "f3 89 1d 00 00 00 00"),
            // Without the hint the accumulator has its short store.
            ("movl %eax, counter", "a3 00 00 00 00"),
            ("movb %al, counter", "a2 00 00 00 00"),
        ] {
            assert_eq!(hex(line), bytes, "{line}");
        }
        // What is not memory stays refused.
        for line in [
            "lock incl %eax",
            "lock addl $1, %ebx",
            "lock movl %eax, counter",
        ] {
            assert_eq!(
                fail_msg(line),
                "expecting lockable instruction after `lock'",
                "{line}"
            );
        }
    }

    /// A bare symbol is memory to every instruction that takes memory, not
    /// only to the ones whose encoder spells the case out: each row was
    /// "unsupported operands" or "requires memory operand" here and
    /// assembled at -m64.  The bytes are GNU as 2.47's.
    #[test]
    fn a_bare_symbol_is_memory_to_every_instruction() {
        for (line, bytes) in [
            ("xchgl %eax, counter", "87 05 00 00 00 00"),
            ("xchgl counter, %ebx", "87 1d 00 00 00 00"),
            ("xchgw %ax, counter", "66 87 05 00 00 00 00"),
            ("xchgb %al, counter", "86 05 00 00 00 00"),
            ("imull counter, %eax", "0f af 05 00 00 00 00"),
            ("imull $3, counter, %eax", "6b 05 00 00 00 00 03"),
            ("shll $1, counter", "d1 25 00 00 00 00"),
            ("shll counter", "d1 25 00 00 00 00"),
            ("shrl %cl, counter", "d3 2d 00 00 00 00"),
            ("sarl $3, counter", "c1 3d 00 00 00 00 03"),
            ("roll $1, counter", "d1 05 00 00 00 00"),
            ("sete counter", "0f 94 05 00 00 00 00"),
            ("setne counter", "0f 95 05 00 00 00 00"),
            ("cmovel counter, %eax", "0f 44 05 00 00 00 00"),
            ("bsfl counter, %eax", "0f bc 05 00 00 00 00"),
            ("bsrl counter, %eax", "0f bd 05 00 00 00 00"),
            ("fldcw counter", "d9 2d 00 00 00 00"),
            ("fnstcw counter", "d9 3d 00 00 00 00"),
            ("fnstsw counter", "dd 3d 00 00 00 00"),
            ("invlpg counter", "0f 01 3d 00 00 00 00"),
            ("prefetcht0 counter", "0f 18 0d 00 00 00 00"),
            ("clflush counter", "0f ae 3d 00 00 00 00"),
            ("ldmxcsr counter", "0f ae 15 00 00 00 00"),
            ("stmxcsr counter", "0f ae 1d 00 00 00 00"),
            ("movw %ds, counter", "8c 1d 00 00 00 00"),
            ("movw counter, %ds", "8e 1d 00 00 00 00"),
            ("movntil %eax, counter", "0f c3 05 00 00 00 00"),
        ] {
            assert_eq!(hex(line), bytes, "{line}");
        }
        // Where a branch goes is not memory, and what an instruction
        // cannot take it still cannot.
        assert!(hex("jmp counter").starts_with("e9 "));
        assert!(hex("call counter").starts_with("e8 "));
        assert!(fail_msg("xchgl counter, counter").contains("xchg"));
    }

    /// A segment word is its byte in front of any instruction, first of
    /// the prefixes (behind the FWAIT of an x87 instruction), and
    /// `notrack` is `ds`'s in front of an indirect near branch. One
    /// prefix with an operand that names the same segment or its default
    /// one. Every one of these was "unknown prefix".
    #[test]
    fn segment_words_and_notrack() {
        for (line, bytes) in [
            ("cs nop", "2e 90"),
            ("ds nop", "3e 90"),
            ("es nop", "26 90"),
            ("ss nop", "36 90"),
            ("fs nop", "64 90"),
            ("gs nop", "65 90"),
            ("cs mov %eax, (%ebx)", "2e 89 03"),
            ("cs mov %eax, %ds:(%ebx)", "2e 89 03"),
            ("cs mov %eax, %ss:(%ebp)", "2e 89 45 00"),
            ("ss mov %eax, (%ebp)", "36 89 45 00"),
            ("ds mov %eax, (%ebx)", "3e 89 03"),
            ("ss mov %eax, %ss:(%ebx)", "36 89 03"),
            ("cs mov %eax, %cs:(%ebx)", "2e 89 03"),
            ("fs mov %eax, %fs:(%ebx)", "64 89 03"),
            ("es movsb", "26 a4"),
            ("cs rep movsb", "2e f3 a4"),
            ("rep cs movsb", "2e f3 a4"),
            ("fs movsb %ds:(%esi), %es:(%edi)", "64 a4"),
            ("fs movsb %fs:(%esi), %es:(%edi)", "64 a4"),
            ("es stosb", "26 aa"),
            ("cs lodsb", "2e ac"),
            ("cs scasb", "2e ae"),
            ("es cmpsb", "26 a6"),
            ("cs xlat", "2e d7"),
            ("lock cs addl $1, (%eax)", "2e f0 83 00 01"),
            ("cs lock addl $1, (%eax)", "2e f0 83 00 01"),
            ("xacquire lock cs addl $1, (%eax)", "2e f2 f0 83 00 01"),
            ("cs data16 nop", "2e 66 90"),
            ("data16 cs nop", "2e 66 90"),
            ("cs addr16 nop", "2e 67 90"),
            ("addr16 cs mov %eax, (%bx)", "2e 67 89 07"),
            (
                "cs addr16 data16 lock addl $1, (%bx)",
                "2e 67 66 f0 83 07 01",
            ),
            ("cs fwait", "2e 9b"),
            ("cs fstcw (%eax)", "9b 2e d9 38"),
            ("cs fnstcw (%eax)", "2e d9 38"),
            ("cs fsave (%eax)", "9b 2e dd 30"),
            ("cs vaddps (%eax), %xmm1, %xmm2", "2e c5 f0 58 10"),
            (
                "cs {evex} vaddps (%eax), %xmm1, %xmm2",
                "2e 62 f1 74 08 58 10",
            ),
            ("cs movaps (%eax), %xmm1", "2e 0f 28 08"),
            ("cs ret", "2e c3"),
            ("cs push %eax", "2e 50"),
            ("cs jmp *%eax", "2e ff e0"),
            ("cs jmp *(%eax)", "2e ff 20"),
            ("cs ljmp *(%eax)", "2e ff 28"),
            ("cs lgdt (%eax)", "2e 0f 01 10"),
            ("cs pushl (%eax)", "2e ff 30"),
            ("notrack jmp *%eax", "3e ff e0"),
            ("notrack call *%eax", "3e ff d0"),
            ("notrack jmp *(%eax)", "3e ff 20"),
            ("notrack call *(%eax)", "3e ff 10"),
            ("notrack jmp *%ds:(%eax)", "3e ff 20"),
            ("notrack jmpl *%eax", "3e ff e0"),
            ("notrack jmpw *%ax", "3e 66 ff e0"),
            ("notrack calll *%eax", "3e ff d0"),
            ("notrack callw *%ax", "3e 66 ff d0"),
            ("gs mov %eax, 0x1234", "65 a3 34 12 00 00"),
            ("gs mov 0x1234, %eax", "65 a1 34 12 00 00"),
            ("es in $5, %al", "26 e4 05"),
            ("es out %al, $5", "26 e6 05"),
            ("es int $3", "26 cc"),
            ("es leave", "26 c9"),
            ("es pushf", "26 9c"),
            ("cs cpuid", "2e 0f a2"),
            ("cs syscall", "2e 0f 05"),
            ("cs mov %cr0, %eax", "2e 0f 20 c0"),
            ("cs bswap %eax", "2e 0f c8"),
            ("cs lea (%eax), %ebx", "2e 8d 18"),
        ] {
            assert_eq!(hex(line), bytes, "{line}");
        }
    }

    /// One segment prefix to an instruction, and `notrack` in front of
    /// nothing but an indirect near branch.
    #[test]
    fn what_segment_words_do_not_stand_in_front_of() {
        for line in [
            "cs cs nop",
            "cs ds nop",
            "cs mov %eax, %fs:(%ebx)",
            "cs movsb %fs:(%esi), %es:(%edi)",
            "notrack jmp *%fs:(%eax)",
            "ds notrack jmp *%eax",
            "notrack ds jmp *%eax",
            "notrack cs jmp *%eax",
        ] {
            assert_eq!(fail_msg(line), "same type of prefix used twice", "{line}");
        }
        for line in [
            "notrack nop",
            "notrack ret",
            "notrack jmp foo",
            "notrack ljmp *(%eax)",
            "notrack lcall *(%eax)",
        ] {
            assert_eq!(
                fail_msg(line),
                "expecting indirect branch instruction after `notrack'",
                "{line}"
            );
        }
    }

    /// A prefix word that is the whole statement is its byte: the size
    /// words whichever size they name. The REX words are 64-bit code's.
    #[test]
    fn a_prefix_word_alone_is_its_byte() {
        for (line, bytes) in [
            ("lock", "f0"),
            ("rep", "f3"),
            ("repne", "f2"),
            ("data16", "66"),
            ("addr16", "67"),
            ("data32", "66"),
            ("addr32", "67"),
            ("cs", "2e"),
            ("ds", "3e"),
            ("es", "26"),
            ("ss", "36"),
            ("fs", "64"),
            ("gs", "65"),
            ("notrack", "3e"),
            ("xacquire", "f2"),
            ("xrelease", "f3"),
            ("repz", "f3"),
            ("repe", "f3"),
            ("repnz", "f2"),
            ("wait", "9b"),
            ("fwait", "9b"),
        ] {
            assert_eq!(hex(line), bytes, "{line}");
        }
        for word in ["rex", "rex64", "rex.w", "rexz"] {
            assert_eq!(
                fail_msg(word),
                format!("`{word}' is only supported in 64-bit mode")
            );
            assert_eq!(
                fail_msg(&format!("{word} nop")),
                format!("`{word}' is only supported in 64-bit mode")
            );
        }
    }

    /// Requests and prefix words in either order.
    #[test]
    fn a_prefix_word_behind_a_request() {
        for (line, bytes) in [
            ("{nooptimize} lock addl $1, (%eax)", "f0 83 00 01"),
            (
                "{evex} cs vaddps (%eax), %xmm1, %xmm2",
                "2e 62 f1 74 08 58 10",
            ),
            (
                "cs {evex} vaddps (%eax), %xmm1, %xmm2",
                "2e 62 f1 74 08 58 10",
            ),
            ("{vex3} es vaddps (%eax), %xmm1, %xmm2", "26 c4 e1 70 58 10"),
        ] {
            assert_eq!(hex(line), bytes, "{line}");
        }
    }
}

/// `mov` on control, debug and test registers.  The bytes and the refusals
/// are GNU as 2.47's (`as --32`, and the same under `.code16`).
#[cfg(test)]
mod system_register_tests {
    use super::*;

    fn assemble(line: &str, code16: bool) -> Result<String, String> {
        let mut encoder = InstructionEncoder::new();
        encoder.code16 = code16;
        for item in parse_asm(line)? {
            if let AsmItem::Instruction(instruction) = item {
                encoder.encode(&instruction)?;
            }
        }
        Ok(encoder
            .bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .join(" "))
    }

    /// Only `%cr0` and `%cr2`-`%cr4` were known; every debug-register row
    /// was "bad register".  The move has one size, so 16-bit code writes
    /// the same bytes with no 0x66.
    #[test]
    fn every_system_register_encodes_in_either_code_size() {
        for (line, bytes) in [
            ("mov %cr0, %eax", "0f 20 c0"),
            ("mov %cr1, %ecx", "0f 20 c9"),
            ("mov %cr7, %edi", "0f 20 ff"),
            ("movl %eax, %cr4", "0f 22 e0"),
            // `%cr8`-`%cr15` are `%cr0`-`%cr7` behind LOCK outside 64-bit
            // code.
            ("mov %cr8, %eax", "f0 0f 20 c0"),
            ("mov %cr15, %ebx", "f0 0f 20 fb"),
            ("mov %edx, %cr9", "f0 0f 22 ca"),
            ("mov %dr0, %eax", "0f 21 c0"),
            ("mov %db7, %eax", "0f 21 f8"),
            ("movl %eax, %dr3", "0f 23 d8"),
            ("mov %esi, %db6", "0f 23 f6"),
            ("mov %dr6, %esp", "0f 21 f4"),
            ("mov %tr0, %eax", "0f 24 c0"),
            ("mov %tr6, %ebx", "0f 24 f3"),
            ("movl %eax, %tr7", "0f 26 f8"),
            ("mov %edi, %tr5", "0f 26 ef"),
        ] {
            for code16 in [false, true] {
                assert_eq!(
                    assemble(line, code16).as_deref(),
                    Ok(bytes),
                    "{line} (code16: {code16})"
                );
            }
        }
    }

    /// `mov %cr0, %ax` was assembled, as the 32-bit move.
    #[test]
    fn a_system_register_moves_to_a_32_bit_register_only() {
        for line in [
            "mov %cr0, %ax",
            "movw %cr0, %ax",
            "mov %ax, %dr0",
            "mov %tr6, %ax",
            "mov %cr0, %cr3",
            "mov %cr0, %dr0",
            "mov %cr0, (%eax)",
            "mov $1, %cr0",
        ] {
            assert_eq!(
                assemble(line, false).unwrap_err(),
                "operand type mismatch for `mov'",
                "{line}"
            );
        }
        // Debug registers stop at seven here, and so do test registers.
        for line in ["mov %dr8, %eax", "mov %db15, %eax"] {
            let refusal = assemble(line, false).unwrap_err();
            assert!(
                refusal.starts_with("bad register name"),
                "{line}: {refusal}"
            );
        }
        for line in ["mov %tr8, %eax", "mov %cr16, %eax", "mov %cr01, %eax"] {
            assert!(assemble(line, false).is_err(), "{line}");
        }
    }
}

/// Prefix words in 16-bit code (`.code16`). The bytes are GNU as 2.47's.
#[cfg(test)]
mod prefix_word_tests_code16 {
    use super::*;

    fn assemble(line: &str) -> Result<String, String> {
        let mut encoder = InstructionEncoder::new();
        encoder.code16 = true;
        for item in parse_asm(line)? {
            if let AsmItem::Instruction(instruction) = item {
                encoder.encode(&instruction)?;
            }
        }
        Ok(encoder
            .bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .join(" "))
    }

    fn hex(line: &str) -> String {
        assemble(line).unwrap_or_else(|error| panic!("`{line}`: {error}"))
    }

    fn fail_msg(line: &str) -> String {
        match assemble(line) {
            Ok(bytes) => panic!("`{line}` was assembled: {bytes}"),
            Err(error) => error,
        }
    }

    /// Here `addr32` and `data32` are the 0x67 and the 0x66. `addr32` and
    /// a 32-bit address share the one 0x67 (`addr32 movw %ax, (%ebx)` is
    /// 67 89 03), `addr32` sizes the absolute address of a bare number,
    /// and what a far branch or return takes behind `data32` is 32 bits
    /// wide. Both words were read as the 16-bit ones of 32-bit code, and
    /// every one of these was refused.
    #[test]
    fn the_size_words_of_16_bit_code() {
        for (line, bytes) in [
            ("addr32 nop", "67 90"),
            ("data32 nop", "66 90"),
            ("data32 addw %ax, %bx", "66 01 c3"),
            ("addr32 movw %ax, 0x1234", "67 a3 34 12 00 00"),
            ("addr32 movw %ax, (%ebx)", "67 89 03"),
            ("data32 ret", "66 c3"),
            ("data32 lret", "66 cb"),
            ("data32 push %ax", "66 50"),
            ("data32 pushw %ax", "66 50"),
            ("addr32 rep movsb", "67 f3 a4"),
            ("addr32 stosw", "67 ab"),
            ("addr32 lodsb", "67 ac"),
            ("data32 ljmp $0x10, $0x1234", "66 ea 34 12 00 00 10 00"),
            ("data32 lcall $0x10, $0x1234", "66 9a 34 12 00 00 10 00"),
            ("addr32 lgdtl 0x1234", "67 66 0f 01 15 34 12 00 00"),
            ("data32 lidt 0x1234", "66 0f 01 1e 34 12"),
            ("addr32 xlat", "67 d7"),
            ("data32 iret", "66 cf"),
            ("data32 pushf", "66 9c"),
            ("data32 popf", "66 9d"),
            ("data32 pusha", "66 60"),
            ("data32 leave", "66 c9"),
            ("data32 cbw", "66 98"),
            ("data32 cwd", "66 99"),
            ("addr32 mov 0x12345678, %al", "67 a0 78 56 34 12"),
            ("addr32 mov %eax, 0x12345678", "67 66 a3 78 56 34 12"),
            ("addr32 jmp *0x1234", "67 ff 25 34 12 00 00"),
            ("data32 movw $0x1234, %ax", "66 b8 34 12"),
            ("data32 fstcw (%bx)", "9b 66 d9 3f"),
            ("data32 fwait", "66 9b"),
            ("data32 fsave (%bx)", "9b 66 dd 37"),
            ("data32 fnsave (%bx)", "66 dd 37"),
            ("addr32 fstcw (%ebx)", "9b 67 d9 3b"),
            ("addr32 fwait", "67 9b"),
            ("addr32 monitor %ax, %ecx, %edx", "67 0f 01 c8"),
            ("addr32 umonitor %ax", "67 f3 0f ae f0"),
            ("data32 lea (%bx), %ax", "66 8d 07"),
            ("addr32 lea 0x1234, %ax", "67 8d 05 34 12 00 00"),
            ("addr32 lea (%ebx), %ax", "67 8d 03"),
            ("data32 in $5, %ax", "66 e5 05"),
            ("data32 movsw", "66 a5"),
            ("data32 rep movsw", "66 f3 a5"),
            ("data32 enter $8, $0", "66 c8 08 00 00"),
            ("data32 lock addw %ax, (%bx)", "66 f0 01 07"),
            ("lock data32 addw %ax, (%bx)", "66 f0 01 07"),
            ("data32 addr32 addw %ax, (%ebx)", "67 66 01 03"),
            ("addr32 data32 addw %ax, 0x1234", "67 66 01 05 34 12 00 00"),
            ("addr32 incw 0x1234", "67 ff 05 34 12 00 00"),
            ("addr32 ljmp *0x1234", "67 ff 2d 34 12 00 00"),
            ("data32 ljmp *0x1234", "66 ff 2e 34 12"),
            ("data32 lgdt 0x1234", "66 0f 01 16 34 12"),
            ("addr32 movw %ax, %es:0x1234", "26 67 a3 34 12 00 00"),
            ("addr32 movw %ax, %fs:(%ebx)", "64 67 89 03"),
            ("addr32 movw %ax, 4(%ebx,%esi,2)", "67 89 44 73 04"),
            ("addr32 movw %ax, (,%esi,2)", "67 89 04 75 00 00 00 00"),
            ("addr32 cmpsb", "67 a6"),
            ("addr32 cmpsb (%edi), (%esi)", "67 a6"),
            ("addr32 scasb", "67 ae"),
            ("addr32 insb", "67 6c"),
            ("addr32 outsw", "67 6f"),
            ("addr32 movsl", "67 66 a5"),
            ("data32 push $5", "66 6a 05"),
            ("data32 pushw $5", "66 6a 05"),
            ("data32 pop %ax", "66 58"),
            ("data32 popw %ax", "66 58"),
            ("data32 inc %ax", "66 40"),
            ("data32 int $0x10", "66 cd 10"),
            ("data32 hlt", "66 f4"),
            ("data32 mov %ax, %ds", "66 8e d8"),
            ("data32 mov %ds, %ax", "66 8c d8"),
            ("data32 movzbw %al, %ax", "66 0f b6 c0"),
            ("data32 test $0x1234, %ax", "66 a9 34 12"),
            ("data32 imul $5, %ax, %bx", "66 6b d8 05"),
            ("data32 xchg %ax, %bx", "66 93"),
            ("data32 cmpxchg %ax, (%bx)", "66 0f b1 07"),
            ("data32 ljmpw $0x10, $0x1234", "66 ea 34 12 00 00 10 00"),
            ("data32 lcallw $0x10, $0x1234", "66 9a 34 12 00 00 10 00"),
            ("data32 jmp *%ax", "66 ff e0"),
            ("data32 jmp *(%bx)", "66 ff 27"),
            ("data32 call *%ax", "66 ff d0"),
            ("data32 retw", "66 c3"),
            ("data32 lretw", "66 cb"),
            ("data32 iretw", "66 cf"),
            ("addr32 vmovss 0x1234, %xmm0", "67 c5 fa 10 05 34 12 00 00"),
            ("addr32 stosb %al, %es:(%edi)", "67 aa"),
            ("data32 rep stosw", "66 f3 ab"),
            ("data32 repe cmpsw", "66 f3 a7"),
            ("addr32 data32 rep movsw", "67 66 f3 a5"),
            ("data32 addr32 lock xchg %ax, (%ebx)", "67 66 f0 87 03"),
            ("data32 xlat", "66 d7"),
            ("addr32 pushf", "67 9c"),
            ("addr32 ret", "67 c3"),
            ("data32 mov $0x1234, %ax", "66 b8 34 12"),
            ("addr32 mov $0x1234, %ax", "67 b8 34 12"),
            ("data32 cli", "66 fa"),
            ("addr32 int3", "67 cc"),
        ] {
            assert_eq!(hex(line), bytes, "{line}");
        }
    }

    /// The words that name the code's own size are "redundant", a prefix
    /// an instruction has for itself is not written twice, and `addr32`
    /// takes no 16-bit base.
    #[test]
    fn what_the_size_words_do_not_stand_in_front_of() {
        for (line, message) in [
            ("addr16 nop", "redundant addr16 prefix"),
            ("data16 nop", "redundant data16 prefix"),
            ("data16 addw %ax, %bx", "redundant data16 prefix"),
            ("addr16 movw %ax, (%bx)", "redundant addr16 prefix"),
            ("addr32 addr32 nop", "same type of prefix used twice"),
            ("data32 data32 nop", "same type of prefix used twice"),
            ("addr32 jecxz foo", "same type of prefix used twice"),
            (
                "addr32 monitor %eax, %ecx, %edx",
                "same type of prefix used twice",
            ),
            ("addr32 umonitor %eax", "same type of prefix used twice"),
            (
                "addr32 movw %ax, (%bx)",
                "`(%bx)' is not a valid base/index expression",
            ),
            (
                "addr32 movw %ax, (%bx,%si)",
                "`(%bx)' is not a valid base/index expression",
            ),
        ] {
            assert_eq!(fail_msg(line), message, "{line}");
        }
    }

    /// Segment words, `notrack` and the prefix words that are a
    /// statement, as in 32-bit code.
    #[test]
    fn segment_words_and_lone_prefix_words() {
        for (line, bytes) in [
            ("cs nop", "2e 90"),
            ("ds nop", "3e 90"),
            ("es nop", "26 90"),
            ("ss nop", "36 90"),
            ("fs nop", "64 90"),
            ("gs nop", "65 90"),
            ("cs mov %eax, (%ebx)", "2e 67 66 89 03"),
            ("cs mov %eax, %ds:(%ebx)", "2e 67 66 89 03"),
            ("cs mov %eax, %ss:(%ebp)", "2e 67 66 89 45 00"),
            ("ss mov %eax, (%ebp)", "36 67 66 89 45 00"),
            ("ds mov %eax, (%ebx)", "3e 67 66 89 03"),
            ("ss mov %eax, %ss:(%ebx)", "36 67 66 89 03"),
            ("cs mov %eax, %cs:(%ebx)", "2e 67 66 89 03"),
            ("fs mov %eax, %fs:(%ebx)", "64 67 66 89 03"),
            ("es movsb", "26 a4"),
            ("cs rep movsb", "2e f3 a4"),
            ("rep cs movsb", "2e f3 a4"),
            ("fs movsb %ds:(%esi), %es:(%edi)", "64 67 a4"),
            ("fs movsb %fs:(%esi), %es:(%edi)", "64 67 a4"),
            ("es stosb", "26 aa"),
            ("cs lodsb", "2e ac"),
            ("cs scasb", "2e ae"),
            ("es cmpsb", "26 a6"),
            ("cs xlat", "2e d7"),
            ("lock cs addl $1, (%eax)", "2e 67 66 f0 83 00 01"),
            ("cs lock addl $1, (%eax)", "2e 67 66 f0 83 00 01"),
            (
                "xacquire lock cs addl $1, (%eax)",
                "2e 67 66 f2 f0 83 00 01",
            ),
            ("cs fwait", "2e 9b"),
            ("cs fstcw (%eax)", "9b 2e 67 d9 38"),
            ("cs fnstcw (%eax)", "2e 67 d9 38"),
            ("cs fsave (%eax)", "9b 2e 67 dd 30"),
            ("cs vaddps (%eax), %xmm1, %xmm2", "2e 67 c5 f0 58 10"),
            (
                "cs {evex} vaddps (%eax), %xmm1, %xmm2",
                "2e 67 62 f1 74 08 58 10",
            ),
            ("cs movaps (%eax), %xmm1", "2e 67 0f 28 08"),
            ("cs ret", "2e c3"),
            ("cs push %eax", "2e 66 50"),
            ("cs jmp *%eax", "2e 66 ff e0"),
            ("cs jmp *(%eax)", "2e 67 ff 20"),
            ("cs ljmp *(%eax)", "2e 67 ff 28"),
            ("cs lgdt (%eax)", "2e 67 0f 01 10"),
            ("cs pushl (%eax)", "2e 67 66 ff 30"),
            ("notrack jmp *%eax", "3e 66 ff e0"),
            ("notrack call *%eax", "3e 66 ff d0"),
            ("notrack jmp *(%eax)", "3e 67 ff 20"),
            ("notrack call *(%eax)", "3e 67 ff 10"),
            ("notrack jmp *%ds:(%eax)", "3e 67 ff 20"),
            ("notrack jmpl *%eax", "3e 66 ff e0"),
            ("notrack jmpw *%ax", "3e ff e0"),
            ("notrack calll *%eax", "3e 66 ff d0"),
            ("notrack callw *%ax", "3e ff d0"),
            ("gs mov %eax, 0x1234", "65 66 a3 34 12"),
            ("gs mov 0x1234, %eax", "65 66 a1 34 12"),
            ("es in $5, %al", "26 e4 05"),
            ("es out %al, $5", "26 e6 05"),
            ("es int $3", "26 cc"),
            ("es leave", "26 c9"),
            ("es pushf", "26 9c"),
            ("cs cpuid", "2e 0f a2"),
            ("cs syscall", "2e 0f 05"),
            ("cs mov %cr0, %eax", "2e 0f 20 c0"),
            ("cs bswap %eax", "2e 66 0f c8"),
            ("cs lea (%eax), %ebx", "2e 67 66 8d 18"),
            ("lock", "f0"),
            ("rep", "f3"),
            ("repne", "f2"),
            ("data16", "66"),
            ("data32", "66"),
            ("cs", "2e"),
            ("ds", "3e"),
            ("es", "26"),
            ("ss", "36"),
            ("fs", "64"),
            ("gs", "65"),
            ("notrack", "3e"),
            ("xacquire", "f2"),
            ("xrelease", "f3"),
            ("repz", "f3"),
            ("repe", "f3"),
            ("repnz", "f2"),
            ("wait", "9b"),
            ("fwait", "9b"),
        ] {
            assert_eq!(hex(line), bytes, "{line}");
        }
    }
}
