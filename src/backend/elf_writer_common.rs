//! Shared ELF relocatable object file writer for x86-64 and i686.
//!
//! Both x86-64 and i686 assemblers share ~90% of their ELF writer logic:
//! section management, label tracking, symbol attributes, jump relaxation,
//! relocation resolution, and ELF emission. This module extracts that
//! shared code into a generic `ElfWriterCore<A>`, parameterized by an
//! `X86Arch` trait that provides the architecture-specific pieces:
//!
//! - Relocation type constants (R_X86_64_* vs R_386_*)
//! - ELF class and machine type (ELFCLASS64/EM_X86_64 vs ELFCLASS32/EM_386)
//! - Instruction encoding dispatch
//! - REL vs RELA format handling
//!
//! Both x86-64 and i686 support deferred `.skip` expressions and deferred
//! byte-sized symbol diffs (needed by the Linux kernel's alternatives
//! framework). These are handled as optional extensions controlled by
//! the `supports_deferred_skips()` trait method.

use crate::backend::elf::{
    self as elf_mod, ELFCLASS32, ElfConfig, ObjReloc, ObjSection, ObjSymbol, SHF_ALLOC,
    SHF_EXECINSTR, SHF_MERGE, SHF_WRITE, SHT_NOBITS, SHT_PROGBITS, STB_GLOBAL, STB_LOCAL, STB_WEAK,
    STT_FUNC, STT_GNU_IFUNC, STT_NOTYPE, STT_OBJECT, STT_TLS, STV_DEFAULT, STV_HIDDEN,
    STV_INTERNAL, STV_PROTECTED, SymbolTableInput, parse_section_flags, resolve_numeric_labels,
};
use crate::backend::x86::assembler::parser::*;
use crate::common::fx_hash::{FxHashMap, FxHashSet};

mod relax_layout;

/// The names of a comma-separated symbol-list directive (`.weak a, b`).
fn symbol_names(list: &str) -> impl Iterator<Item = String> + '_ {
    list.split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
}

// ─── Architecture trait ───────────────────────────────────────────────

/// Architecture-specific behavior for x86-family ELF writers.
///
/// Implemented by x86-64 and i686 to provide relocation types,
/// ELF constants, and instruction encoding.
pub trait X86Arch {
    /// Encode an instruction, returning (bytes, relocations, optional jump info).
    /// The `section_data_len` parameter is the current offset in the section.
    fn encode_instruction(
        instr: &Instruction,
        section_data_len: u64,
    ) -> Result<EncodeResult, String>;

    /// ELF machine type (EM_X86_64 or EM_386).
    fn elf_machine() -> u16;
    /// ELF class (ELFCLASS64 or ELFCLASS32).
    fn elf_class() -> u8;
    /// ELF flags (typically 0 for both).
    fn elf_flags() -> u32 {
        0
    }

    /// Absolute relocation type for data (R_X86_64_32/R_X86_64_64 or R_386_32).
    fn reloc_abs(size: usize) -> u32;
    /// 64-bit absolute relocation (R_X86_64_64). Only meaningful for x86-64.
    fn reloc_abs64() -> u32;

    /// PC-relative relocation type (R_X86_64_PC32 or R_386_PC32).
    fn reloc_pc32() -> u32;

    /// 64-bit PC-relative relocation type (S + A - P, 8-byte patch).
    /// GAS emits this for `.quad sym - .`; the kernel's __jump_table and
    /// static_call sites rely on the full-width delta: patching an 8-byte
    /// slot with a 4-byte PC32 leaves the upper half zero instead of
    /// sign-extending, corrupting the address whenever the delta is negative.
    /// Architectures without a PC64 type (ELF32) fall back to PC32.
    fn reloc_pc64() -> u32 {
        Self::reloc_pc32()
    }
    /// PLT relocation type (R_X86_64_PLT32 or R_386_PLT32).
    fn reloc_plt32() -> u32;

    /// Whether this architecture uses REL format (i686) vs RELA (x86-64).
    /// When true, addends are patched into section data instead of being
    /// stored in the relocation entry.
    fn uses_rel_format() -> bool;

    /// True for relocations whose field is a GOT *slot* reference
    /// (R_386_GOT32/GOT32X, R_X86_64_GOTPCREL/GOTPCRELX family).
    ///
    /// These are excluded from local-label folding for an ABI reason, not a
    /// stylistic one: a GOT-slot relocation resolves through the *symbol's
    /// own* GOT entry (`G + GOT + A - P` on x86-64, `GOT_slot(S) - GOT_base`
    /// on i386) and the ABI fixes the addend to the instruction's PC
    /// correction (-4 on x86-64, 0 on i386).  Folding rewrites the reference
    /// into (section symbol, addend + symbol offset), so the linker computes
    /// the slot from the *section* while the symbol offset is added a second
    /// time by the field.  Measured on both targets with a two-symbol object
    /// (q1 at offset 0, q2 at offset 8), the folded form is silently wrong:
    /// x86-64 `movq q2@GOTPCREL(%rip),%rdx` linked to 145 instead of 25 and
    /// faulted, i686 `movl q1@GOT(%ebx),%ecx` faulted, while the unfolded
    /// object links correctly with GNU ld, lld and lccc's own linker.  GAS
    /// 2.47 keeps the symbol for every GOT-slot operator — `q1@GOTPCRELX`,
    /// `q1@GOT32X` — including `.L` labels; the fold below stays limited to
    /// the classes whose addend covers the whole `S + A` computation
    /// (R_32/R_PC32/R_GOTOFF/...).
    fn is_got_slot_reloc(reloc_type: u32) -> bool {
        let _ = reloc_type;
        false
    }

    /// True for the GOT-base PC-relative type (R_386_GOTPC /
    /// R_X86_64_GOTPC32): `GOT + A - P`. A difference `_GLOBAL_OFFSET_TABLE_
    /// - label` resolved by the `external - local label` rule keeps it,
    /// where a plain absolute field becomes PC-relative.
    fn is_got_pc_reloc(reloc_type: u32) -> bool {
        let _ = reloc_type;
        false
    }

    /// True for TLS relocation types (R_386_TLS_* / R_X86_64_*TLS*).
    ///
    /// TLS relocs are excluded from local-label folding: the fold rewrites a
    /// relocation against a local symbol into (section symbol,
    /// addend+offset), which is value-identical for plain/PC relocs but WRONG
    /// for TLS ones.  A GOT-style TLS reloc (R_386_TLS_GOTIE, the i386
    /// encoding of `@GOTNTPOFF`) is a pure GOT-slot reference — its addend
    /// must stay 0 — and the linker computes the slot's contents from the
    /// STT_TLS symbol's position in the TLS block, not from a section symbol.
    /// Folding also destroys the offset for REL-format i686, where the
    /// addend is baked into the instruction bytes and then clobbered by the
    /// linker's write.  (Measured: lccc-i686 `movl lv@GOTNTPOFF(%ebx)`
    /// folded to `.tdata@GOTIE` linked a zero into the displacement and
    /// segfaulted on the first TLS touch; GAS keeps the STT_TLS symbol in
    /// the reloc.)
    fn is_tls_reloc(reloc_type: u32) -> bool {
        let _ = reloc_type;
        false
    }

    /// True when this relocation class makes GNU as record the
    /// `_GLOBAL_OFFSET_TABLE_` reference (a GLOBAL UND NOTYPE symbol) in
    /// the object's symbol table.
    ///
    /// Measured against GAS 2.47 (`--64`/`--32`, one operator per object):
    /// every operator-emitted relocation whose computation reads the GOT
    /// base adds the symbol — @GOTPCREL/@TLSDESC/@GOTTPOFF/@TLSGD/@TLSLD/
    /// @GOT/@TPOFF/@DTPOFF/@GOTNTPOFF and their APX CODE_4/5/6 cousins.
    /// Deliberately excluded: plain PC/ABS (no GOT), @PLT (a PLT-slot
    /// reference, not a GOT-base one — probed nogot), the
    /// TLSDESC_CALL/TLSDESC marker pair and the GOT64/GOTPCREL64/GOTPC64/
    /// GOTPC32/GOTOFF64 classes (reachable on x86-64 only through `.reloc`,
    /// which GAS runs past the operator machinery and does NOT attach the
    /// GOT symbol to), and the linker-reserved IRELATIVE/RELATIVE/SIZE
    /// groups.
    fn needs_got_base_symbol(reloc_type: u32) -> bool {
        let _ = reloc_type;
        false
    }

    /// Optional: PC8 internal relocation type for loop/jrcxz instructions.
    /// Only x86-64 has this; i686 returns None.
    fn reloc_pc8_internal() -> Option<u32> {
        None
    }
    /// 16-bit PC-relative type (R_386_PC16 / R_X86_64_PC16) for rel16
    /// branch fields in real-mode (.code16) code. None = never emitted.
    fn reloc_pc16() -> Option<u32> {
        None
    }
    /// Real 8-bit PC-relative ELF type (R_X86_64_PC8=15 / R_386_PC8=23) for
    /// cross-section `.byte a - b` (header.S short-jump displacement).
    fn reloc_pc8() -> Option<u32> {
        None
    }
    /// Patch width for a relocation type: 16-bit reloc types own 2-byte
    /// fields; writing 4 bytes would clobber the neighbors.
    fn reloc_patch_size(_reloc_type: u32) -> u8 {
        4
    }

    /// Whether `.skip` expressions with label arithmetic are supported.
    /// Both x86-64 and i686 enable this for the Linux kernel's ALTERNATIVES macros.
    fn supports_deferred_skips() -> bool {
        false
    }

    /// Default code mode for this architecture (64 for x86-64, 32 for i686).
    fn default_code_mode() -> u8 {
        64
    }

    /// Encode an instruction in 64-bit mode. Used by the i686 assembler when
    /// encountering `.code64` sections (e.g. kernel realmode trampoline code).
    /// Default implementation delegates to the normal encode_instruction.
    fn encode_instruction_code64(
        instr: &Instruction,
        section_data_len: u64,
    ) -> Result<EncodeResult, String> {
        Self::encode_instruction(instr, section_data_len)
    }

    /// Encode an instruction in 32-bit mode. Used by the x86-64 assembler when
    /// it encounters `.code32` (mirror of `encode_instruction_code64`). The
    /// kernel's EFI mixed-mode and realmode entry code is 32-bit assembly
    /// living inside a 64-bit object; without this the 64-bit encoder rejects
    /// legal `pushl %ecx` / `popl %ecx`.
    /// Encode an instruction in 16-bit (real) mode.
    ///
    /// Only the i686 backend implements this; the default keeps the normal
    /// encoder so other architectures are unaffected.
    fn encode_instruction_code16(
        instr: &Instruction,
        section_data_len: u64,
    ) -> Result<EncodeResult, String> {
        Self::encode_instruction(instr, section_data_len)
    }

    /// Encode an instruction in `.code16gcc` mode: 16-bit real mode where
    /// UNSUFFIXED call/ret take 32-bit operands (GCC's -m16 ABI; the boot
    /// hand asm uses calll/retl and esp-relative reads that expect 4-byte
    /// return slots). Default falls back to the plain code16 encoder; the
    /// i686 backend overrides it with the true GCC semantics.
    fn encode_instruction_code16_gcc(
        instr: &Instruction,
        section_data_len: u64,
    ) -> Result<EncodeResult, String> {
        Self::encode_instruction_code16(instr, section_data_len)
    }

    fn encode_instruction_code32(
        instr: &Instruction,
        section_data_len: u64,
    ) -> Result<EncodeResult, String> {
        Self::encode_instruction(instr, section_data_len)
    }
}

/// Result of encoding a single instruction.
pub struct EncodeResult {
    pub bytes: Vec<u8>,
    pub relocations: Vec<EncoderReloc>,
    pub jump: Option<JumpDetection>,
}

/// A relocation produced by the instruction encoder.
pub struct EncoderReloc {
    pub offset: u64,
    pub symbol: String,
    pub reloc_type: u32,
    pub addend: i64,
    pub diff_symbol: Option<String>,
}

/// Jump instruction detected during encoding, eligible for relaxation.
pub struct JumpDetection {
    pub is_conditional: bool,
    /// Whether this is already in short form (e.g., jecxz, loop).
    pub already_short: bool,
    /// How many prefix bytes stand in front of the opcode: a segment word
    /// (`cs jne 1f`, the branch hints), a REX word, the data-size word.
    /// They ride along: the row underneath is chosen exactly as for the
    /// un-prefixed branch (short when disp8-reachable, near otherwise),
    /// and every length and byte offset the relaxer touches shifts by
    /// their number. (This was one bit, for the dead 0x66 of `data16` in
    /// 64-bit code; a jump behind any other prefix was not seen to be one
    /// and kept its near form: `cs jmp 1f; 1:` was six bytes, GNU as:
    /// `2e eb 00`.)
    pub prefixes: u8,
}

impl JumpDetection {
    /// What the relaxer is to know of `instr`, which the encoder wrote as
    /// `bytes`: a `jmp` or `jcc` to a label in its near form, or -- in
    /// 16- and 32-bit code -- a branch that has a one-byte displacement
    /// and no other (`loop`, `jecxz`), whose displacement the relaxer
    /// fills in. (64-bit code resolves those through a relocation of the
    /// encoder's own.) `None` for any other statement.
    ///
    /// One reading for every mode: the five places that encode an
    /// instruction each had their own, by the length of the encoding, and
    /// disagreed (a `data16 jmp` in `.code32` of a 64-bit object was not
    /// relaxed, in a 32-bit object it was).
    pub fn of(instr: &Instruction, bytes: &[u8], long: bool) -> Option<Self> {
        if !matches!(instr.operands.as_slice(), [Operand::Label(_)]) {
            return None;
        }
        // GAS accepts `.s` on any mnemonic (`jmp.s` relaxes exactly like
        // `jmp`) and is case-insensitive.
        let lower = instr.mnemonic.to_ascii_lowercase();
        let mnemonic = lower.strip_suffix(".s").unwrap_or(&lower);
        if is_short_only_branch(mnemonic) {
            return (!long && is_short_only_encoding(bytes)).then_some(JumpDetection {
                is_conditional: true,
                already_short: true,
                prefixes: 0,
            });
        }
        if mnemonic.starts_with('j') && mnemonic.len() >= 2 {
            Self::near(bytes, long)
        } else {
            None
        }
    }

    /// The near `jmp` or `jcc` to a label that `bytes` are: prefix bytes,
    /// `E9` or `0F 8x`, and a displacement field of two or four bytes.
    /// `None` for anything else the encoder wrote for such a statement (a
    /// form with a one-byte displacement, a refusal's leftovers).
    ///
    /// `long` is 64-bit code, where `40`..`4F` in front of the opcode are
    /// REX prefixes; elsewhere no prefix word writes them.
    fn near(bytes: &[u8], long: bool) -> Option<Self> {
        let prefixes = bytes
            .iter()
            .take_while(|&&byte| {
                matches!(byte, 0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65 | 0x66 | 0x67)
                    || (long && (0x40..=0x4F).contains(&byte))
            })
            .count();
        let (is_conditional, field) = match &bytes[prefixes..] {
            [0xE9, field @ ..] => (false, field),
            [0x0F, 0x80..=0x8F, field @ ..] => (true, field),
            _ => return None,
        };
        (matches!(field.len(), 2 | 4)).then_some(JumpDetection {
            is_conditional,
            already_short: false,
            prefixes: u8::try_from(prefixes).ok()?,
        })
    }
}

// ─── Internal types ───────────────────────────────────────────────────

/// One queued padding rewrite of `fixup_alignment_markers`, in the
/// coordinates of the section before the sweep's first flush.
struct PadEdit {
    /// Start of the marker's padding run.
    start: usize,
    /// Current length of the run (replaced by `bytes`).
    old_len: usize,
    bytes: Vec<u8>,
    /// `shift_after` anchor: the run's end ...
    at: u64,
    /// ... and the marker's source position (tie rule).
    seq: u64,
}

/// Queued padding rewrites with a prefix-sum position map.
#[derive(Default)]
struct PadQueue {
    edits: Vec<PadEdit>,
    /// `cum[i]`: total size change of `edits[..=i]`.
    cum: Vec<i64>,
}

impl PadQueue {
    /// Whether `edit` keeps the anchors sorted, which `map`'s prefix
    /// search requires.
    fn accepts(&self, edit: &PadEdit) -> bool {
        self.edits.last().is_none_or(|last| {
            (last.at, last.seq) <= (edit.at, edit.seq) && last.start + last.old_len <= edit.start
        })
    }

    fn push(&mut self, edit: PadEdit) {
        let delta = edit.bytes.len() as i64 - edit.old_len as i64;
        self.cum.push(self.cum.last().copied().unwrap_or(0) + delta);
        self.edits.push(edit);
    }

    /// Where the record at `off` (source position `seq`, `None` for
    /// byte-bearing records) sits once every queued edit is applied:
    /// `shift_after(at, delta, Some(edit.seq))` moves it iff
    /// `off > at`, or `off == at` and it is byte-bearing or later in the
    /// source -- exactly `(at, edit.seq) < (off, seq)` with `None` = +inf.
    fn map(&self, off: u64, seq: Option<u64>) -> u64 {
        // In front of the first edit nothing moves: most records, when a
        // sweep re-pads only the tail of a section.
        if self.edits.first().is_none_or(|first| off < first.at) {
            return off;
        }
        let passed = match seq {
            Some(s) => self.edits.partition_point(|e| (e.at, e.seq) < (off, s)),
            None => self.edits.partition_point(|e| e.at <= off),
        };
        match passed {
            0 => off,
            n => off.wrapping_add_signed(self.cum[n - 1]),
        }
    }

    /// Whether an edit is anchored at `off`, i.e. whether `map` asks for
    /// the source position of a zero-width record there.
    fn ties_at(&self, off: u64) -> bool {
        let first = self.edits.partition_point(|e| e.at < off);
        self.edits.get(first).is_some_and(|e| e.at == off)
    }

    /// Section length once every queued edit is applied.
    fn len_after(&self, len: usize) -> usize {
        (len as i64 + self.cum.last().copied().unwrap_or(0)) as usize
    }
}

#[cfg(test)]
thread_local! {
    /// Test-only switch: apply every jump transition and every padding
    /// rewrite on its own, through an in-place splice and `shift_after`, as
    /// the assembler did before the edits were batched, and take every
    /// relaxation sweep over the whole section instead of from the first
    /// change of the pass before.  The sequential algorithm is the
    /// specification the batched `apply_jump_transitions` and
    /// `flush_padding_edits` and the shortened sweeps of `relax_jumps` must
    /// reproduce byte for byte; the differential tests
    /// (`batched_edit_differential_tests`) assemble the same source both
    /// ways and compare the objects.
    static SEQUENTIAL_EDITS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Test-only count of `PadQueue` flush fallbacks (an edit whose anchor
    /// the queue could not accept), so the tests can prove they exercise it.
    static PAD_QUEUE_FALLBACKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Test-only fault injection: treat every edit after the first of a
    /// sweep as unacceptable, so the flush-and-requeue fallback runs on
    /// every rewrite.  No known source reaches that fallback naturally
    /// (markers are visited in offset order and their runs are disjoint,
    /// so anchors arrive sorted), which is exactly why it needs forcing.
    static PAD_QUEUE_FORCE_FALLBACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A base of a finalised `.set` value: a section (by index) or a name that
/// stays a symbol (an undefined external, or a global/weak label).
#[derive(Clone, Debug, PartialEq, Eq)]
enum SetBase {
    Sec(usize),
    Sym(String),
}

/// Where `relax_jumps` starts from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Relax {
    /// Every relaxable jump short; the ones that do not reach grow back.
    FromShortest,
    /// The sizes reached so far; the short jumps that no longer reach grow.
    GrowOnly,
}

/// One relaxation-pass transition of a jump (see `relax_jumps`).
enum JumpAction {
    /// Long form -> 2-byte short form (first, optimistic pass only).
    Shrink,
    /// Short form -> the jump's `long_len` near form.
    Grow,
}

/// Tracks a jump instruction for relaxation (long <-> short).
#[derive(Clone, Debug)]
struct JumpInfo {
    offset: usize,
    /// Current encoded length (2 after relaxation).
    len: usize,
    /// Architecture/mode-specific near form length.  This is 6/5 bytes for
    /// jcc/jmp with rel32, but 4/3 bytes in `.code16` with rel16.  Retaining
    /// it is essential: an optimistically shortened branch may later need to
    /// grow after alignment reaches its fixed point.
    long_len: usize,
    /// Base label and constant source addend are kept separately.  Short-only
    /// branches are patched by the relaxation engine rather than an ELF
    /// relocation, so retaining a spelling such as `.Lloop+1` as the literal
    /// label would leave its displacement at zero (the label does not exist).
    target: String,
    target_addend: i64,
    is_conditional: bool,
    /// Whether the jump currently uses its short form.
    relaxed: bool,
    /// Whether this writer shortened the jump and can restore its long form.
    /// Short-only instructions remain false.
    can_grow: bool,
    /// The prefix bytes in front of the opcode (`data16` on a 64-bit near
    /// branch, a segment or REX word): under one the short form is `66
    /// eb/7x rel8` (3 bytes) and the near form is `66 e9/0f 8x rel32` (6/7
    /// bytes) — one byte and one displacement position longer than the
    /// plain rows.
    prefixes: usize,
    /// The operand was written `sym@PLT`.
    via_plt: bool,
    /// 64-bit code of a 64-bit object, the one place a branch that is left
    /// to the linker is marked `PLT32` without being asked (GAS
    /// `need_plt32_p`).
    plt32_native: bool,
    /// The target is not the layout's to resolve: it is undefined, in
    /// another section, or a definition the linker may replace. Set by
    /// `bind_jumps` once the whole input is read; such a jump keeps its near
    /// form and its relocation, and a short-only one gets a `PC8`.
    linker_bound: bool,
    /// Where the target label stands, and its source position, for a jump
    /// the layout resolves: `(offset, seq)`, without `target_addend`.
    ///
    /// Found once, by `bind_jumps`, and moved by `remap_offsets` with the
    /// label it mirrors -- same offset, same source position, so the same
    /// answer from every remapping function. Relaxation reads a jump's
    /// target once per jump per pass; looked up by name each time, in a map
    /// of the section's labels rebuilt for every pass, that was the whole
    /// cost of assembling a large file (3000 functions: 140 s, GNU as 2 s).
    target_at: Option<(u64, u64)>,
}

/// [`JumpInfo::rel16`], from the near form's length, kind and prefixes.
fn near_field_is_rel16(long_len: usize, is_conditional: bool, prefixes: usize) -> bool {
    long_len == (if is_conditional { 4 } else { 3 }) + prefixes
}

impl JumpInfo {
    /// Offset of the near form's displacement field, where its relocation
    /// sits: behind the prefixes and the opcode (two bytes for a `jcc`).
    fn field_offset(&self) -> u64 {
        (self.offset + if self.is_conditional { 2 } else { 1 } + self.prefixes) as u64
    }

    /// `loop` / `jrcxz` and their kin: one encoding, a rel8.
    fn is_short_only(&self) -> bool {
        self.relaxed && !self.can_grow && self.long_len == self.len
    }

    /// Whether the near form's displacement field is two bytes wide: what
    /// is left of the near form behind its prefixes and its opcode.
    ///
    /// Sixteen bits in 16-bit code (`e9 rel16`) and under `data16` in
    /// 32-bit code (`66 e9 rel16`); thirty-two in 32- and 64-bit code,
    /// under `data32` in 16-bit code (`66 e9 rel32`) and under the dead
    /// 0x66 of 64-bit code. The width used to be read off the near form's
    /// length alone, which a 0x66 in front of a 16-bit field makes the
    /// length of a 32-bit one: a jump that grew back was given a 32-bit
    /// relocation in a two-byte field.
    fn rel16(&self) -> bool {
        near_field_is_rel16(self.long_len, self.is_conditional, self.prefixes)
    }

    /// The offset this jump goes to, when the layout resolves it.
    fn target_offset(&self) -> Option<usize> {
        jump_target_with_addend(
            self.target_at.map(|(offset, _)| offset as usize),
            self.target_addend,
        )
    }
}

/// Apply a source-level branch addend. Negative effective targets are
/// legal (`ja lbl-0x70`, `ja .+2-0x70`) and are kept as wrapped usize so
/// the signed displacement math in `relax_jumps` sees their true value;
/// a genuine i64 overflow still returns `None` and leaves the
/// unresolved-target path in control.
fn jump_target_with_addend(offset: Option<usize>, addend: i64) -> Option<usize> {
    let offset = i64::try_from(offset?).ok()?;
    // Wrapping, not checked: a NEGATIVE effective target is legal GAS
    // input (`ja lbl-0x70` with lbl at 0, or `ja .+2-0x70` after the
    // dot-rewrite — target offset -0x6e). The displacement arithmetic
    // below is signed and wraps correctly; checked_add returned None and
    // the jump was left in its long form forever (GAS: `77 88`).
    usize::try_from(offset.wrapping_add(addend))
        .ok()
        .or_else(|| {
            // Negative values: keep them addressable as wrapped usize so the
            // i64 displacement math in relax_jumps still sees the true value.
            Some(offset.wrapping_add(addend) as usize)
        })
}

/// Tracks an alignment or .org marker within a section.
/// Used to recalculate padding after jump relaxation.
#[derive(Clone, Debug)]
struct AlignMarker {
    offset: usize,
    padding: usize,
    kind: AlignMarkerKind,
    /// Whether the item immediately preceding this padding was a complete
    /// instruction. When it was not (a `.byte`, a lone prefix, raw data),
    /// GAS emits one plain `0x90` before the long-NOP run; we match that so
    /// padding is byte-identical and equally decoder-safe.
    after_insn: bool,
    /// NOP table for the code mode in force at the directive (a later
    /// `.code16`/`.code32`/`.code64` must not change how this gap is
    /// re-padded after relaxation).
    nops: NopTable,
    /// The tight-loop bucket (16/32/64) resolved by the LAST fixup sweep,
    /// or `None` when the marker finally rejected (or has not resolved
    /// yet). It feeds the post-fixed-point section-alignment reconciliation
    /// so an accept -> reject flip cannot leave a stale 64-byte section
    /// alignment behind (`AlignMarkerKind::Align` records its fixed
    /// alignment textually and needs no field here).
    tight_resolved_align: Option<u64>,
    /// Source position of the directive (see `ElfWriterCore::shift_after`):
    /// a label at the marker's own offset precedes the padding iff it was
    /// defined earlier in the source.
    seq: u64,
}

#[derive(Clone, Debug)]
enum AlignMarkerKind {
    /// .balign N — pad to N-byte boundary. `fill`/`max_skip` mirror the
    /// `AsmItem::Align` fields: an explicit non-`0x90` fill byte pads
    /// verbatim, and a max-skip that the recomputed padding would exceed
    /// suppresses the padding entirely (GAS `.p2align N,,M`). Both must be
    /// re-evaluated here because jump relaxation shifts the offset this
    /// marker lands on.
    Align {
        align: u64,
        fill: Option<u8>,
        max_skip: Option<u64>,
    },
    /// .org label + offset — advance to a fixed position, filling with `fill`.
    ///
    /// `fill` is load-bearing: GAS pads `.org` with its fill byte (default 0)
    /// even in an executable section. Regenerating the run with multi-byte
    /// NOPs would change the bytes the kernel's IDT stub `.fill …, 1, 0xcc`
    /// (lowered to `.org`) depends on.
    Org {
        label: String,
        addend: i64,
        fill: u8,
    },
    /// lccc-internal tight-loop marker (`.lccc_tight_loop HEADER`).
    /// Resolved during the alignment fixed point: the header is padded
    /// to `2^ceil(log2(encoded body span))`, clamped to 8..=64 bytes,
    /// but only when the body — from the header to its first backward
    /// branch — fits one instruction-cache line (`TIGHT_LOOP_MAX_BYTES`).
    /// Mirrors GCC's `align_tight_loops` RTL pass using lccc's exact
    /// post-relaxation encoded lengths instead of RTL estimates.
    TightLoop { header: String },
}

/// A data field whose expression must fold to a constant once labels are
/// placed (`.long (e - s) >> 1`), see [`DataValue::Expr`].
struct DataExpr {
    sec_idx: usize,
    offset: usize,
    /// The expression, `.` already bound to the field's position.
    expr: String,
    /// The local `.set` symbols it names, with their values at this use
    /// (a later redefinition does not change them).
    captured: Vec<(String, crate::backend::asm_expr::SectionExpr<String>)>,
    size: usize,
}

/// A section being built during assembly.
struct Section {
    name: String,
    section_type: u32,
    flags: u64,
    data: Vec<u8>,
    /// Zero bytes not materialised in `data`, held only for NOBITS sections.
    ///
    /// A NOBITS section's contents never appear in the object file, so its
    /// zero bytes do not have to exist in memory either: GCC assembles
    /// `int a[1000000000];` in constant memory, while materialising the fill
    /// cost this compiler 4 GiB of RAM and then a SIGKILL. The tail keeps
    /// "how large is the section" (`cursor`) and "which bytes exist"
    /// (`data`) separate, and nothing but the ELF header's `sh_size` and the
    /// offsets derived from `cursor` ever needs the former.
    ///
    /// Invariant: `zero_tail == 0` for every non-NOBITS section, so `data`
    /// alone is the section's content for PROGBITS/EXEC sections at all
    /// times -- every `data` reader in this file keeps its exact meaning
    /// there.
    ///
    /// What a NOBITS section holds is decided by what GAS 2.47 accepts in one
    /// (measured): zero stores (`.long 0`, `.uleb128 0`, `.fill N,4,0`),
    /// position padding with ANY fill byte (`.skip 3,1`, `.org 64,7`,
    /// `.p2align 4,0x90` -- none of it is stored), and instructions, whose
    /// bytes are accepted and discarded. Every zero run and every pad goes to
    /// the tail ([`Self::hold_zeros`]); only non-zero instruction bytes are
    /// materialised (jump relaxation patches them), so a gigabyte gap
    /// followed by `.long 0` costs a counter, not a gigabyte.
    zero_tail: u64,
    alignment: u64,
    relocations: Vec<ElfRelocation>,
    jumps: Vec<JumpInfo>,
    align_markers: Vec<AlignMarker>,
    comdat_group: Option<String>,
    /// Size of one entry, for a section declared with one
    /// (`"aM",@progbits,16`); 0 when the source stated none.
    entsize: u64,
    /// The jumps of the section by the name of their target, for the
    /// tight-loop markers (`fixup_alignment_markers` looks for the branch
    /// back to a loop header). Built when first asked for and kept: a jump
    /// keeps its index and its target through every edit of the layout.
    /// `None` after a jump was added or renamed.
    jumps_by_target: Option<FxHashMap<String, Vec<usize>>>,
    /// Whether the most recent byte-emitting item in THIS section was a
    /// complete instruction (GAS keeps `last_insn` per segment in
    /// `tc_segment_info_data`). Drives the leading plain-NOP rule for
    /// executable alignment padding. Starts `true`: GNU as 2.47 pads a fresh
    /// `.text` after `.org 3` with `0f 1f 44 00 00`, no leading `0x90`.
    last_item_was_insn: bool,
    /// Where the section holds something whose size is not final yet --
    /// a relaxable branch, alignment or `.org` padding, a deferred `.skip`,
    /// a LEB128 or CFA advance of a label difference -- as (offset, source
    /// position), in the order they were emitted, which is ascending.
    ///
    /// Read while the section is still being written, to tell whether the
    /// distance between two labels can still change
    /// (`ElfWriterCore::fixed_difference`). It is not kept up to date once
    /// the layout starts moving things.
    resizable: Vec<(u64, u64)>,
}

impl Section {
    /// Offset just past the section's contents, held-back zeros included.
    ///
    /// Every offset, label position and layout decision must use this, never
    /// `data.len()`: for a NOBITS section the two differ by the tail.
    #[inline]
    fn cursor(&self) -> u64 {
        self.data.len() as u64 + self.zero_tail
    }

    /// [`Self::cursor`] as a `usize`, for the callers that index with it.
    #[inline]
    fn cursor_usize(&self) -> usize {
        self.data.len() + self.zero_tail as usize
    }

    /// Turn every held-back zero into real bytes.
    ///
    /// Only the paths that need the bytes (a later write into the tail, or an
    /// output stage that cannot express the size) call this, and the memory
    /// guard decides whether it can be done at all.
    fn materialize_tail(&mut self) -> Result<(), String> {
        if self.zero_tail == 0 {
            return Ok(());
        }
        let n = usize::try_from(self.zero_tail).map_err(|_| {
            format!(
                "section '{}' is too large to materialise ({} held-back bytes)",
                self.name, self.zero_tail
            )
        })?;
        check_fill_fits(n, &self.name)?;
        self.data
            .try_reserve(n)
            .map_err(|_| dense_fill_error(n, &self.name))?;
        self.data.resize(self.data.len() + n, 0);
        self.zero_tail = 0;
        Ok(())
    }

    /// Grow a NOBITS section by `n` bytes that never reach the object file.
    fn hold_zeros(&mut self, n: u64) -> Result<(), String> {
        debug_assert_eq!(self.section_type, SHT_NOBITS, "only NOBITS holds a tail");
        self.zero_tail = self
            .zero_tail
            .checked_add(n)
            .ok_or_else(|| format!("section '{}' exceeds the addressable size", self.name))?;
        Ok(())
    }

    /// Resize the run of `fill` bytes at `start..start + old` to `new` bytes.
    ///
    /// The run is a deferred `.skip`'s gap: every byte of it is the same, so
    /// the edit happens at its end. In a NOBITS section the gap is zeros
    /// wherever it lies, and the part past `data` is held-back tail -- a
    /// size, with no ceiling.
    fn resize_fill_run(
        &mut self,
        start: usize,
        old: usize,
        new: usize,
        fill: u8,
    ) -> Result<(), String> {
        let end = start + old;
        debug_assert!(end <= self.cursor_usize(), "the gap lies in the section");
        if new < old {
            let keep = start + new;
            let stored = end.min(self.data.len());
            if keep < stored {
                self.data.drain(keep..stored);
            }
            self.zero_tail = self
                .zero_tail
                .saturating_sub((end - keep.max(stored)) as u64);
            return Ok(());
        }
        let grow = new - old;
        let nobits = self.section_type == SHT_NOBITS;
        if nobits && end >= self.data.len() {
            return self.hold_zeros(grow as u64);
        }
        // The size is computed from the layout and can be anything (`.skip
        // (b - a) << 30`); refuse before the allocation, as GAS dies on a
        // runaway pad as well.
        if new > crate::backend::elf::MAX_DIRECTIVE_FILL {
            return Err(format!(
                ".skip: {new} bytes exceed the {}-byte directive limit",
                crate::backend::elf::MAX_DIRECTIVE_FILL
            ));
        }
        check_fill_fits(grow, &self.name)?;
        // A NOBITS gap between instruction bytes stores nothing, so its fill
        // byte is unobservable; zeros keep `data` honest.
        let fill = if nobits { 0 } else { fill };
        self.data.splice(end..end, std::iter::repeat_n(fill, grow));
        Ok(())
    }

    /// Append `n` bytes of position padding filled with `fill`.
    ///
    /// In a NOBITS section the run is a size whatever `fill` is: GAS 2.47
    /// accepts a non-zero pad byte there (`.skip 3,1`, `.org 64,7`) and
    /// stores nothing, so the byte is unobservable.
    fn pad_fill(&mut self, n: u64, fill: u8) -> Result<(), String> {
        if self.section_type == SHT_NOBITS {
            return self.hold_zeros(n);
        }
        let n = usize::try_from(n)
            .map_err(|_| format!("fill of {} bytes does not fit this target", n))?;
        extend_fill(self, n, fill)
    }

    /// Patch `bytes` into the section at `offset`.
    ///
    /// A patch needs real bytes where it writes, so a held-back NOBITS tail is
    /// materialised first if (and only if) the patch reaches into it; for
    /// every other section this is exactly `data[offset..].copy_from_slice`.
    /// The bounds check turns a logic error into a diagnostic instead of a
    /// panic, because the callers derive offsets from label positions and from
    /// jump-relaxation state.
    fn write_bytes_at(&mut self, offset: usize, bytes: &[u8]) -> Result<(), String> {
        let end = offset + bytes.len();
        if end > self.data.len() {
            self.materialize_tail()?;
        }
        if end > self.data.len() {
            return Err(format!(
                "patch of {} bytes at offset {} exceeds section '{}' ({} bytes)",
                bytes.len(),
                offset,
                self.name,
                self.data.len()
            ));
        }
        self.data[offset..end].copy_from_slice(bytes);
        Ok(())
    }

    /// Append bytes. Zero bytes in a NOBITS section join the tail; anything
    /// else materialises the tail first so `data` stays a prefix of the
    /// section's true content.
    fn push_bytes(&mut self, bytes: &[u8]) -> Result<(), String> {
        if self.section_type == SHT_NOBITS && bytes.iter().all(|&b| b == 0) {
            return self.hold_zeros(bytes.len() as u64);
        }
        self.materialize_tail()?;
        self.data
            .try_reserve(bytes.len())
            .map_err(|_| dense_fill_error(self.cursor_usize(), &self.name))?;
        self.data.extend_from_slice(bytes);
        Ok(())
    }
}

/// Memory available to this process for one dense fill, in bytes.
///
/// `MemAvailable + SwapFree` from `/proc/meminfo` is the kernel's own estimate
/// of what can still be touched without entering reclaim, which is exactly what
/// the next sentence needs to know. `None` on targets without `/proc` (the
/// guard is then skipped and the fallible reservation is the only protection).
fn available_memory_bytes() -> Option<u64> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let mut mem_available = None;
    let mut swap_free = None;
    for line in info.lines() {
        let (key, rest) = line.split_once(':')?;
        let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
        match key {
            "MemAvailable" => mem_available = Some(kb),
            "SwapFree" => swap_free = Some(kb),
            _ => {}
        }
    }
    Some(
        mem_available?
            .saturating_add(swap_free.unwrap_or(0))
            .saturating_mul(1024),
    )
}

/// The one diagnostic every guarded dense allocation reports.
fn dense_fill_error(n: usize, section: &str) -> String {
    format!(
        "cannot assemble {} bytes of data in section '{}': this compiler \
         materialises section contents, so the object does not fit in memory \
         (GCC emits .bss as NOBITS and needs no memory for it)",
        n, section
    )
}

/// Dense fills at least this large are checked against available memory
/// *before* their pages are touched.
///
/// Touching pages the kernel cannot back is what makes the process die with
/// SIGKILL, which neither a diagnostic nor `try_reserve` can intercept:
/// measured with a 16 GiB `.bss` object, RSS climbed to 1.8 GiB and the OOM
/// killer removed the compiler before the reservation's error path was reached.
const MEMORY_GUARD_MIN_FILL: usize = 64 << 20;

/// Refuse a dense fill that cannot be backed by memory, *before* allocating it.
fn check_fill_fits(n: usize, section: &str) -> Result<(), String> {
    if n < MEMORY_GUARD_MIN_FILL {
        return Ok(());
    }
    if let Some(available) = available_memory_bytes()
        && n as u64 > available / 2
    {
        return Err(dense_fill_error(n, section));
    }
    Ok(())
}

/// Clone a section's byte image fallibly.
///
/// The byte image of a section is as large as the objects in it, so this is
/// the second size-proportional allocation on the path that turned a legal
/// `int a[1000000000];` into a SIGKILL (the first is the fill itself, see
/// [`extend_fill`]). Both are reports instead of aborts now; the follow-up is
/// to stop materialising `.bss` contents at all.
fn clone_bytes(data: &[u8], section: &str) -> Result<Vec<u8>, String> {
    let mut out: Vec<u8> = Vec::new();
    check_fill_fits(data.len(), section)?;
    out.try_reserve_exact(data.len())
        .map_err(|_| dense_fill_error(data.len(), section))?;
    out.extend_from_slice(data);
    Ok(out)
}

/// Append `n` copies of `fill` to `section`, reserving fallibly first.
///
/// Dense fills are the one place where the assembler allocates memory
/// proportional to a *source-level object's* size: a zero-initialised global
/// reaches the assembler as `.zero <object size>` (`GlobalInit::Zero`), and
/// explicit `.skip` padding as a fill run. `int a[1000000000];` is legal C that
/// GCC assembles in O(1) memory (`.bss` is NOBITS, its contents never exist in
/// the object), but here the bytes are materialised, so the compiler used to
/// take twice the object's size in RAM and die with SIGKILL when that did not
/// fit (measured: 777 MiB peak for a 400 MiB array, SIGKILL at 4 GiB).
/// `try_reserve` turns "cannot fit" into one assembler diagnostic; `reserve`
/// would abort the process.
fn extend_fill(section: &mut Section, n: usize, fill: u8) -> Result<(), String> {
    check_fill_fits(n, &section.name)?;
    section
        .data
        .try_reserve(n)
        .map_err(|_| dense_fill_error(n, &section.name))?;
    section.data.extend(std::iter::repeat_n(fill, n));
    Ok(())
}

#[derive(Clone)]
struct ElfRelocation {
    offset: u64,
    symbol: String,
    reloc_type: u32,
    addend: i64,
    diff_symbol: Option<String>,
    /// Size of the data to patch (1, 2, 4, or 8 bytes).
    patch_size: u8,
}

/// Symbol info collected during assembly.
struct SymbolInfo {
    name: String,
    binding: u8,
    sym_type: u8,
    visibility: u8,
    section: Option<String>,
    value: u64,
    size: u64,
    is_common: bool,
    common_align: u32,
}

// ─── Executable padding (multi-byte NOPs) ─────────────────────────────

/// Long-NOP patterns for 64-bit code, indexed by (length - 1).
///
/// These are the canonical `0F 1F /0` multi-byte NOP forms recommended by
/// both the Intel SDM (Vol. 2B, "NOP") and the AMD optimization guides, and
/// are exactly the patterns GNU as emits for `.p2align` in executable
/// sections (`alt_patt` in gas/config/tc-i386.c).
///
/// WHY THIS MATTERS FOR CODE QUALITY, not just byte-exactness: padding a
/// 15-byte gap with fifteen `0x90` bytes makes the front end decode, allocate
/// and retire *fifteen* uops. One `nopw %cs:0(%rax,%rax,1)` plus one shorter
/// NOP is two uops for the same 15 bytes. On Raptor Lake a long NOP retires
/// as a single uop, so the long forms cost ~7x less front-end bandwidth.
/// PGO block alignment deliberately inserts padding on *hot* paths — often
/// immediately before a loop header executed millions of times — so
/// single-byte fill burns issue slots in the hottest code in the program.
const NOP_PATTERNS: [&[u8]; 11] = [
    &[0x90],                                                       // nop
    &[0x66, 0x90],                                                 // xchg %ax,%ax
    &[0x0F, 0x1F, 0x00],                                           // nopl (%rax)
    &[0x0F, 0x1F, 0x40, 0x00],                                     // nopl 0(%rax)
    &[0x0F, 0x1F, 0x44, 0x00, 0x00],                               // nopl 0(%rax,%rax,1)
    &[0x66, 0x0F, 0x1F, 0x44, 0x00, 0x00],                         // nopw 0(%rax,%rax,1)
    &[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00],                   // nopl 0L(%rax)
    &[0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],             // nopl 0L(%rax,%rax,1)
    &[0x66, 0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],       // nopw 0L(%rax,%rax,1)
    &[0x66, 0x2E, 0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00], // nopw %cs:0L(...)
    &[
        0x66, 0x66, 0x2E, 0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
];

/// Above this many maximum-size NOPs, jumping over the padding is cheaper
/// than executing it. Matches GAS's `max_number_of_nops` empirically: with
/// the 11-byte long-NOP table, GNU as 2.4x emits a jump only once the gap
/// exceeds EIGHT max-size NOPs (count/11 > 8 — an 88-byte pad is still all
/// NOPs, 99 bytes becomes `jmp` + NOPs), where a predicted-taken branch
/// clearly beats decoding more NOP µops.
const MAX_NOP_RUN: usize = 7; // GAS 2.47: jump-over at count/11 > 7 (2.44 used > 8)

// The tight-loop size bucket is owned by `passes::loop_align` (the
// structural audit) and imported here so the assembler-side size decision
// can never silently drift from the IR-side policy: a promoted tight loop
// whose encoded body fits one instruction-cache line is aligned to
// `2^ceil(log2(span))`, exponent clamped to 8..=64; larger bodies fail
// closed (no extra padding, ordinary cascade only).
use crate::passes::loop_align::tight_bucket_log2;

/// Build `count` bytes of executable padding.
///
/// The layout mirrors GAS byte-exactly (asmdiff.py oracle): a run of
/// maximum-size NOPs FIRST, then one remainder NOP sized `count % MAX_NOP`
/// LAST — GNU as's i386_output_nops fills from the largest pattern down and
/// places the odd-size tail at the end. (The previous remainder-FIRST order
/// produced identical total length but 270/746 byte-differential failures
/// across the branch/padding corpora, masking real layout regressions.)
/// When the run would exceed `MAX_NOP_RUN` NOPs the whole gap is skipped
/// with a single branch instead, so a large alignment gap costs one
/// predicted-taken jump rather than dozens of decoded NOPs.
pub(crate) fn exec_padding(count: usize, after_insn: bool, table: NopTable) -> Vec<u8> {
    let mut out = Vec::with_capacity(count);
    if count == 0 {
        return out;
    }
    let mut count = count;

    // GAS's `last_insn_normal` rule: when the preceding bytes were not a
    // complete instruction, lead with a single-byte NOP so a decoder that
    // walked in from data does not mis-parse the multi-byte NOP.
    if !after_insn {
        out.push(0x90);
        count -= 1;
        if count == 0 {
            return out;
        }
    }

    let patterns = table.patterns();
    let max_nop = patterns.len();
    if count / max_nop > table.max_run() {
        let disp = count - 2;
        if disp <= 0x7F {
            out.push(0xEB);
            out.push(disp as u8);
            count = disp;
        } else {
            // In 16-bit code a bare `e9` takes a rel16: GAS writes the
            // operand-size-prefixed rel32 form (`66 e9 rel32`, 6 bytes).
            let len = if table == NopTable::Lea16 { 6 } else { 5 };
            let rel = count - len;
            if table == NopTable::Lea16 {
                out.push(0x66);
            }
            out.push(0xE9);
            out.extend_from_slice(&(rel as u32).to_le_bytes());
            count = rel;
        }
    }

    // GAS 2.47 NOP layout (binutils flipped this relative to 2.44): the
    // REMAINDER-size NOP comes FIRST, followed by the run of max-size
    // (11-byte `66 66 2e 0f 1f 84 00 ...`) NOPs. Byte-count and
    // instruction-count are identical either way — this is pure oracle
    // parity with the only binutils generation we certify against (2.47).
    if count % max_nop != 0 {
        out.extend_from_slice(patterns[count % max_nop - 1]);
        count -= count % max_nop;
    }
    while count >= max_nop {
        out.extend_from_slice(patterns[max_nop - 1]);
        count -= max_nop;
    }
    out
}

/// The GNU as NOP table that pads an executable alignment gap.
///
/// GAS 2.47 (`i386_generate_nops`) selects it from the tuning -- which,
/// with no `-mtune` and no `.arch`, follows the object class -- and the
/// code mode in force at the directive. Measured against `as --64`/`--32`
/// for every gap of 1..200 bytes in each mode:
///
/// | object | code mode | table | jump over the gap when |
/// |--------|-----------|-------|------------------------|
/// | ELF64  | 64, 32    | `Long`  (max 11) | count / 11 > 7 |
/// | ELF32  | 32        | `Lea32` (max 8)  | count / 8 > 2  |
/// | ELF32  | 64        | `Lea64` (max 9)  | count / 9 > 2  |
/// | either | 16        | `Lea16` (max 5)  | count / 5 > 2  |
///
/// The ELF32 tables never use NOPL (`0f 1f /0`): binutils' generic32
/// target (and its `i686`, which lacks `CpuNop`) must run on i686-class
/// cores that do not implement it (AMD Geode LX, VIA C3), and alignment
/// padding is routinely executed. An `.arch` naming a NOPL-capable CPU
/// (`pentiumpro`, `corei7`, ...) switches GAS to `Long`; lccc does not
/// model `.arch` and keeps GAS's default -- the table every GCC-built
/// object uses, since GCC passes neither `-march` nor `.arch` to `as`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NopTable {
    /// Long NOPs (`NOP_PATTERNS`): 64-bit objects, 64- and 32-bit code.
    Long,
    /// `lea`-based NOPs: 32-bit objects, 32-bit code.
    Lea32,
    /// The `Lea32` forms with REX.W: `.code64` in a 32-bit object.
    Lea64,
    /// 16-bit `lea`/`mov` NOPs: `.code16` and `.code16gcc`.
    Lea16,
}

impl NopTable {
    /// The table for an object whose native mode is `object_bits`
    /// (`X86Arch::default_code_mode`) while assembling in `code_mode`
    /// (16, 17 = `.code16gcc`, 32 or 64).
    pub(crate) fn for_mode(object_bits: u8, code_mode: u8) -> Self {
        match code_mode {
            16 | 17 => NopTable::Lea16,
            _ if object_bits == 64 => NopTable::Long,
            64 => NopTable::Lea64,
            _ => NopTable::Lea32,
        }
    }

    /// NOP encodings by length; entry `n - 1` is `n` bytes long.
    fn patterns(self) -> &'static [&'static [u8]] {
        match self {
            NopTable::Long => &NOP_PATTERNS,
            NopTable::Lea32 => &LEA32_NOP_PATTERNS,
            NopTable::Lea64 => &LEA64_NOP_PATTERNS,
            NopTable::Lea16 => &LEA16_NOP_PATTERNS,
        }
    }

    /// Maximum-size NOPs GAS will execute before jumping over the gap.
    fn max_run(self) -> usize {
        match self {
            NopTable::Long => MAX_NOP_RUN,
            NopTable::Lea32 | NopTable::Lea64 | NopTable::Lea16 => 2,
        }
    }
}

/// GAS 2.47 `--32` NOPs for 32-bit code (tc-i386.c `f32_patt`).
const LEA32_NOP_PATTERNS: [&[u8]; 8] = [
    &[0x90],                                           // nop
    &[0x66, 0x90],                                     // xchg %ax,%ax
    &[0x8D, 0x76, 0x00],                               // lea 0(%esi),%esi
    &[0x8D, 0x74, 0x26, 0x00],                         // lea 0(%esi,%eiz),%esi
    &[0x2E, 0x8D, 0x74, 0x26, 0x00],                   // lea %cs:0(%esi,%eiz),%esi
    &[0x8D, 0xB6, 0x00, 0x00, 0x00, 0x00],             // lea 0L(%esi),%esi
    &[0x8D, 0xB4, 0x26, 0x00, 0x00, 0x00, 0x00],       // lea 0L(%esi,%eiz),%esi
    &[0x2E, 0x8D, 0xB4, 0x26, 0x00, 0x00, 0x00, 0x00], // lea %cs:0L(%esi,%eiz),%esi
];

/// GAS 2.47 `--32` NOPs under `.code64`: 64-bit-safe (REX.W) `lea`/`mov`.
const LEA64_NOP_PATTERNS: [&[u8]; 9] = [
    &[0x90],                                                 // nop
    &[0x66, 0x90],                                           // xchg %ax,%ax
    &[0x48, 0x89, 0xF6],                                     // mov %rsi,%rsi
    &[0x48, 0x8D, 0x76, 0x00],                               // lea 0(%rsi),%rsi
    &[0x48, 0x8D, 0x74, 0x26, 0x00],                         // lea 0(%rsi,%riz),%rsi
    &[0x2E, 0x48, 0x8D, 0x74, 0x26, 0x00],                   // lea %cs:0(%rsi,%riz),%rsi
    &[0x48, 0x8D, 0xB6, 0x00, 0x00, 0x00, 0x00],             // lea 0L(%rsi),%rsi
    &[0x48, 0x8D, 0xB4, 0x26, 0x00, 0x00, 0x00, 0x00],       // lea 0L(%rsi,%riz),%rsi
    &[0x2E, 0x48, 0x8D, 0xB4, 0x26, 0x00, 0x00, 0x00, 0x00], // lea %cs:0L(%rsi,%riz),%rsi
];

/// GAS 2.47 NOPs for 16-bit code (tc-i386.c `f16_patt`).
const LEA16_NOP_PATTERNS: [&[u8]; 5] = [
    &[0x90],                         // nop
    &[0x89, 0xF6],                   // mov %si,%si
    &[0x8D, 0x74, 0x00],             // lea 0(%si),%si
    &[0x8D, 0xB4, 0x00, 0x00],       // lea 0W(%si),%si
    &[0x2E, 0x8D, 0xB4, 0x00, 0x00], // lea %cs:0W(%si),%si
];

/// `.fill LABEL + N - ., 1, FILL` (and the equivalent `.skip`) is a
/// location-counter *target*, not a one-shot gap.
///
/// Jump relaxation changes instruction sizes after a deferred skip is
/// first measured. Sizing `LABEL + N - .` against the pre-growth layout
/// leaves extra fill bytes once a nearby `jmp` grows from rel8 back to
/// rel32 — observed as Linux `early_idt_handler_array` slots overflowing
/// `EARLY_IDT_HANDLER_SIZE` (13 with IBT) from vector 9 onwards, so the
/// IDT entry for #GP pointed into `int3` padding and the kernel halted
/// in `early_fixup_exception`.
///
/// Lowering the shape to `.org LABEL+N` reuses the post-relaxation org
/// fixup, matching GAS. Numeric local labels (`0b + 16 - .`, the
/// ALTERNATIVE pad) stay on the deferred-skip path: their skip/relax
/// order is already tuned and they are not named-symbol targets.
pub(crate) fn parse_org_style_skip(expr: &str) -> Option<(String, i64)> {
    let s = expr.trim();
    let without_dot = {
        let t = s.trim_end();
        if let Some(rest) = t.strip_suffix("-.") {
            rest
        } else if let Some(rest) = t.strip_suffix('.') {
            let rest = rest.trim_end();
            rest.strip_suffix('-')?
        } else {
            return None;
        }
    };
    let without_dot = without_dot.trim();
    if without_dot.is_empty() {
        return None;
    }
    let bytes = without_dot.as_bytes();
    // Numeric local labels (`0b`, `1f`) keep the deferred-skip path.
    if bytes[0].is_ascii_digit() {
        return None;
    }
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_' || bytes[0] == b'.') {
        return None;
    }
    let mut i = 1;
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
    {
        i += 1;
    }
    let ident = &without_dot[..i];
    let rest = without_dot[i..].trim();
    if rest.is_empty() {
        return Some((ident.to_string(), 0));
    }
    if !(rest.starts_with('+') || rest.starts_with('-')) {
        return None;
    }
    if rest.bytes().any(|b| b.is_ascii_alphabetic() || b == b'_') {
        return None;
    }
    let addend = crate::backend::asm_expr::parse_integer_expr(rest).ok()?;
    Some((ident.to_string(), addend))
}

/// Parse a `.skip`/`.space` size that is a self-contained constant.
///
/// Returns `None` for anything referencing a symbol, so genuinely
/// forward-referencing sizes keep the deferred-resolution path.
pub(crate) fn parse_const_skip(expr: &str) -> Option<usize> {
    let s = expr.trim();
    if s.is_empty() {
        return None;
    }
    let v = if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        i64::from_str_radix(hex, 16).ok()?
    } else {
        s.parse::<i64>().ok()?
    };
    Some(if v < 0 { 0 } else { v as usize })
}

/// Padding bytes for a section: multi-byte NOPs when executable, zeros
/// otherwise.
pub(crate) fn section_padding(
    count: usize,
    is_exec: bool,
    after_insn: bool,
    table: NopTable,
    section: &str,
) -> Result<Vec<u8>, String> {
    // Padding that has to exist as bytes is refused when the memory for it is
    // not there. `vec![fill; n]` aborts the process when the allocation fails
    // (Rust's allocation-error handler), and `.section .text` + `.p2align 40`
    // is exactly that call: measured SIGABRT, "memory allocation of
    // 1099511628408 bytes failed", where GAS at least reports its own
    // allocation failure. Padding in a NOBITS section never reaches this
    // function -- it is held as a size (see `Section::pad_fill`).
    check_fill_fits(count, section)?;
    if is_exec {
        // The NOP run itself (exec_padding) allocates directly, so the guard
        // above is what keeps it inside what this process can hold; the run is
        // capped at 2^32-1 bytes by the alignment handler before this point.
        Ok(exec_padding(count, after_insn, table))
    } else {
        fill_run(count, 0, section)
    }
}

/// A padding run of `n` bytes of `fill`, allocated fallibly.
fn fill_run(n: usize, fill: u8, section: &str) -> Result<Vec<u8>, String> {
    check_fill_fits(n, section)?;
    let mut out: Vec<u8> = Vec::new();
    out.try_reserve_exact(n)
        .map_err(|_| dense_fill_error(n, section))?;
    out.extend(std::iter::repeat_n(fill, n));
    Ok(out)
}

// ─── Expression evaluator ─────────────────────────────────────────────

/// Token in a deferred expression (for `.skip` with label arithmetic).
#[derive(Debug, Clone, PartialEq)]
enum ExprToken {
    Number(i64),
    Symbol(String),
    Plus,
    Minus,
    Star,
    LParen,
    RParen,
    Lt,
    Gt,
    And,
    Or,
    Xor,
    Not,
}

fn tokenize_expr(expr: &str) -> Result<Vec<ExprToken>, String> {
    let mut tokens = Vec::new();
    let bytes = expr.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' => {
                i += 1;
            }
            b'+' => {
                tokens.push(ExprToken::Plus);
                i += 1;
            }
            b'-' => {
                tokens.push(ExprToken::Minus);
                i += 1;
            }
            b'*' => {
                tokens.push(ExprToken::Star);
                i += 1;
            }
            b'(' => {
                tokens.push(ExprToken::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(ExprToken::RParen);
                i += 1;
            }
            b'<' => {
                tokens.push(ExprToken::Lt);
                i += 1;
            }
            b'>' => {
                tokens.push(ExprToken::Gt);
                i += 1;
            }
            b'&' => {
                tokens.push(ExprToken::And);
                i += 1;
            }
            b'|' => {
                tokens.push(ExprToken::Or);
                i += 1;
            }
            b'^' => {
                tokens.push(ExprToken::Xor);
                i += 1;
            }
            b'~' => {
                tokens.push(ExprToken::Not);
                i += 1;
            }
            b'0'..=b'9' => {
                let start = i;
                if i + 1 < bytes.len()
                    && bytes[i] == b'0'
                    && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X')
                {
                    i += 2;
                    while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
                        i += 1;
                    }
                } else {
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                // Check for numeric label references: digits followed by 'b' or 'f'
                // (e.g., "0b" = backward ref to label 0, "1f" = forward ref to label 1)
                if i < bytes.len()
                    && (bytes[i] == b'b' || bytes[i] == b'f')
                    && (i + 1 >= bytes.len() || !bytes[i + 1].is_ascii_alphanumeric())
                {
                    i += 1; // include the 'b' or 'f' suffix
                    tokens.push(ExprToken::Symbol(expr[start..i].to_string()));
                } else {
                    let num_str = &expr[start..i];
                    let val = if num_str.starts_with("0x") || num_str.starts_with("0X") {
                        i64::from_str_radix(&num_str[2..], 16)
                            .map_err(|_| format!("bad hex number: {}", num_str))?
                    } else {
                        num_str
                            .parse::<i64>()
                            .map_err(|_| format!("bad number: {}", num_str))?
                    };
                    tokens.push(ExprToken::Number(val));
                }
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' | b'.' => {
                let start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
                {
                    i += 1;
                }
                tokens.push(ExprToken::Symbol(expr[start..i].to_string()));
            }
            c => {
                return Err(format!(
                    "unexpected character in expression: '{}' (0x{:02x})",
                    c as char, c
                ));
            }
        }
    }

    Ok(tokens)
}

// ─── Core ELF writer ──────────────────────────────────────────────────

/// Shared ELF writer for x86-family architectures.
///
/// Contains all the common logic for building ELF relocatable objects
/// from parsed assembly items. Architecture-specific behavior is
/// provided through the `X86Arch` trait parameter.
/// A `.skip` whose size is not a compile-time constant at emission time
/// (it references labels that are not yet resolved). Its gap starts empty
/// and is resized by `size_deferred_skips` until its length is the value
/// of its expression in the final layout.
#[derive(Clone, Debug)]
pub struct DeferredSkip {
    /// Section the `.skip` was emitted into.
    pub sec_idx: usize,
    /// Section offset the gap starts at (== section length at emission time).
    pub offset: usize,
    /// Fill bytes the gap holds so far, at `offset..offset + size`.
    pub size: usize,
    /// Unresolved size expression.
    pub expr: String,
    /// Fill byte (the `.skip size, fill` second operand; 0 when omitted).
    pub fill: u8,
    /// Source position of the `.skip`.
    ///
    /// A label defined immediately BEFORE the skip and one defined
    /// immediately AFTER it both record the very same offset, because the
    /// gap has no length yet. The fill bytes go *after* the former and
    /// *before* the latter; `shift_after` tells them apart by source order.
    /// Shifting both dragged a preceding label forward by the gap and
    /// collapsed any difference against it: the kernel's `.byte 773b-771b`
    /// (total source length of an ALTERNATIVE with an empty old
    /// instruction) assembled as 0 instead of the padded length, which
    /// objtool reports as "empty alternative entry" and which makes
    /// boot-time alternative patching a no-op.
    pub seq: u64,
}

/// A `DW_CFA_advance_loc*` whose operand is the distance between two code
/// labels (`AsmItem::CfaAdvance`). It occupies `CFA_ADVANCE_MAX` bytes
/// until the code layout is final, then shrinks to the smallest encoding.
#[derive(Clone, Debug)]
struct CfaAdvance {
    sec_idx: usize,
    offset: usize,
    from: String,
    to: String,
}

/// Placeholder size of a deferred CFA advance: `DW_CFA_advance_loc4`.
const CFA_ADVANCE_MAX: usize = 5;

/// Smallest DWARF encoding of a location advance of `delta` bytes (code
/// alignment factor 1), as GNU as picks it: nothing for 0,
/// `DW_CFA_advance_loc` with the delta in the opcode below 64, then
/// `DW_CFA_advance_loc1`/`2`/`4`.
fn encode_cfa_advance(delta: u64) -> Result<Vec<u8>, String> {
    Ok(match delta {
        0 => Vec::new(),
        1..=0x3f => vec![0x40 | delta as u8],
        0x40..=0xff => vec![0x02, delta as u8],
        0x100..=0xffff => {
            let [lo, hi] = (delta as u16).to_le_bytes();
            vec![0x03, lo, hi]
        }
        0x1_0000..=0xffff_ffff => {
            let mut v = vec![0x04];
            v.extend_from_slice(&(delta as u32).to_le_bytes());
            v
        }
        _ => {
            return Err(format!(
                "CFA location advance of {delta} bytes exceeds 32 bits"
            ));
        }
    })
}

pub struct ElfWriterCore<A: X86Arch> {
    sections: Vec<Section>,
    symbols: Vec<SymbolInfo>,
    section_map: FxHashMap<String, usize>,
    symbol_map: FxHashMap<String, usize>,
    current_section: Option<usize>,
    previous_section: Option<usize>,
    label_positions: FxHashMap<String, (usize, u64)>,
    numeric_label_positions: FxHashMap<String, Vec<(usize, u64)>>,
    /// Names made external by `.globl` (and `.comm`), less the ones a later
    /// `.local` took back. A set: every definition and every reference asks
    /// whether a name is in it, and a list made each of those questions a
    /// scan of all the file's globals.
    pending_globals: FxHashSet<String>,
    /// Names made weak by `.weak`; weak wins over `.globl` in either order
    /// (GAS `S_SET_EXTERNAL` leaves a weak symbol weak).
    pending_weaks: FxHashSet<String>,
    /// Symbols named by `.local` (GAS's sticky `local` flag): a later
    /// `.comm` allocates them in `.bss` as LOCAL objects.
    local_flagged: FxHashSet<String>,
    /// `.bss` allocations from `.lcomm` and `.local`+`.comm`, as
    /// (name, size, alignment) in source order.  GAS places them in `.bss`
    /// subsection 1, i.e. after every ordinary `.bss` byte of the file;
    /// `build` appends them once all items are processed.
    local_commons: Vec<(String, u64, u32)>,
    pending_types: FxHashMap<String, SymbolKind>,
    pending_sizes: FxHashMap<String, SizeExpr>,
    /// `.hidden` / `.protected` / `.internal`: the ELF visibility of each
    /// name they mention (`set_visibility`: the most restrictive one given).
    pending_visibility: FxHashMap<String, u8>,
    aliases: FxHashMap<String, String>,
    /// `.set NAME, expr` where expr evaluates to a CONSTANT (possibly using
    /// `.` and same-section labels, e.g. header.S
    /// `.set section_count, (. - section_table) / 40`). Relocations against
    /// these names patch the constant value directly -- GAS gives such
    /// symbols an absolute value; they never become undefined references.
    set_values: FxHashMap<String, i64>,
    /// Position-dependent `.set` expressions with forward label refs:
    /// (alias, expr with `.` already substituted, sec_idx). Re-evaluated
    /// after all labels are placed.
    pending_set_exprs: Vec<(String, String, usize)>,
    /// The names in `pending_set_exprs`: a `.set` that redefines none of
    /// them has nothing to look for there.
    pending_set_names: FxHashSet<String>,
    /// The operand expressions given a symbol so far (`expression_symbol`):
    /// number `i` is `.Lccc_expr_i`.
    expression_symbols: Vec<String>,
    /// `.set NAME, expr` with a symbolic linear value, captured where the
    /// directive stands: `.` is a relaxation-tracked `.Ldotpos_` label,
    /// constant and symbolic `.set` operands are substituted by the value
    /// they had THEN, and every other name stays a named term resolved after
    /// layout (`resolve_set_constants`).  GAS semantics: `.set baz, foo+4` is
    /// foo's section plus 4, never the ABS section offset 5.
    set_exprs: FxHashMap<String, crate::backend::asm_expr::SectionExpr<String>>,
    /// `.symver real, name@VER` where `real` is NOT defined in this object:
    /// GNU-as semantics — every reference to `real` becomes a versioned
    /// reference `name@VER` (glibc compat_symbol_reference; needed because
    /// GNU ld 2.47 does not bind unversioned refs to foo@VER under
    /// --whole-archive). Applied to relocations after all items are parsed.
    symver_refs: FxHashMap<String, String>,
    /// Three-operand `.symver real, name@VER, {local|hidden|remove}` records
    /// the visibility flag here (real -> (versioned name, flag)); applied to
    /// the DEFINED plain symbol at emit time (GAS 2.35+ semantics, verified
    /// against binutils: local demotes to STB_LOCAL, hidden sets STV_HIDDEN,
    /// remove drops the plain symbol and rebinds intra-object references to
    /// the versioned alias).
    symver_flags: FxHashMap<String, (String, crate::backend::x86::assembler::parser::SymverFlag)>,
    /// The DWARF dialect the `.loc` rows are written in, and the language the
    /// compile units declare (`-gdwarf-<N>`, `-std=`).
    debug_config: elf_mod::DwarfConfig,
    /// The types and file-scope objects the compiler analysed, for `.debug_info`
    /// (see `elf::dwarf_spec`).  `None` for text that carries only `.loc` rows.
    debug_unit: Option<std::sync::Arc<elf_mod::DwarfUnitSpec>>,
    debug_path_map: std::sync::Arc<crate::common::path_map::PathPrefixMap>,
    /// Source files and `.loc` rows for the generated DWARF line table.
    debug_files: Vec<(u32, String)>,
    debug_line_locations: Vec<elf_mod::DwarfLineLocation>,
    section_stack: Vec<(Option<usize>, Option<usize>)>,
    /// Directive-generated fill materialized so far (bytes) — bounded by
    /// [`crate::backend::elf::MAX_TOTAL_DIRECTIVE_FILL`] (see there).
    fill_budget_used: usize,
    /// Deferred `.skip` expressions with symbolic sizes (see `DeferredSkip`).
    deferred_skips: Vec<DeferredSkip>,
    /// The gaps a `.skip` sizing sweep has resized and not yet written, by
    /// section. Empty outside `size_deferred_skips`, where every label is
    /// read through it (`label_in_sweep`).
    skip_edits: FxHashMap<usize, PadQueue>,
    /// Deferred byte-sized symbol diffs: (section_index, offset, sym_a, sym_b, size, addend).
    deferred_byte_diffs: Vec<(usize, usize, String, String, usize, i64)>,
    /// Deferred ULEB/SLEB128 symbol diffs: (section, offset, sym_a, sym_b, addend, signed).
    /// GNU as folds same-section local-label differences to constants at
    /// assembly time; we defer until label positions are known (glibc .eh_frame).
    deferred_leb_diffs: Vec<(usize, usize, String, String, i64, bool)>,
    /// Current code mode (16, 32, or 64). Affects instruction encoding.
    /// Set by `.code16`, `.code32`, `.code64` directives.
    code_mode: u8,
    /// Scaled symbol differences awaiting label resolution.
    deferred_data_exprs: Vec<DataExpr>,
    /// CFA location advances awaiting the final code layout.
    deferred_cfa_advances: Vec<CfaAdvance>,
    /// Source position of the item being processed. Zero-width records
    /// (labels, alignment/org markers, deferred skips) carry the value of
    /// their defining item so that an insertion at their exact offset can
    /// tell which of them precede it (`shift_after`).
    seq: u64,
    /// Source position of each named label's definition.
    label_seq: FxHashMap<String, u64>,
    /// Same for numeric labels, parallel to `numeric_label_positions`.
    numeric_label_seq: FxHashMap<String, Vec<u64>>,
    _arch: std::marker::PhantomData<A>,
}

impl<A: X86Arch> ElfWriterCore<A> {
    pub fn new() -> Self {
        ElfWriterCore {
            sections: Vec::new(),
            symbols: Vec::new(),
            section_map: FxHashMap::default(),
            symbol_map: FxHashMap::default(),
            current_section: None,
            previous_section: None,
            label_positions: FxHashMap::default(),
            numeric_label_positions: FxHashMap::default(),
            pending_globals: FxHashSet::default(),
            pending_weaks: FxHashSet::default(),
            local_flagged: Default::default(),
            local_commons: Vec::new(),
            pending_types: FxHashMap::default(),
            pending_sizes: FxHashMap::default(),
            pending_visibility: FxHashMap::default(),
            aliases: FxHashMap::default(),
            set_values: FxHashMap::default(),
            pending_set_exprs: Vec::new(),
            pending_set_names: FxHashSet::default(),
            expression_symbols: Vec::new(),
            set_exprs: FxHashMap::default(),
            symver_refs: FxHashMap::default(),
            symver_flags: FxHashMap::default(),
            debug_config: elf_mod::DwarfConfig::assembler(elf_mod::DWARF_DEFAULT_VERSION),
            debug_unit: None,
            debug_path_map: Default::default(),
            debug_files: Vec::new(),
            debug_line_locations: Vec::new(),
            section_stack: Vec::new(),
            fill_budget_used: 0,
            deferred_skips: Vec::new(),
            skip_edits: FxHashMap::default(),
            deferred_byte_diffs: Vec::new(),
            deferred_leb_diffs: Vec::new(),
            code_mode: A::default_code_mode(),
            deferred_data_exprs: Vec::new(),
            deferred_cfa_advances: Vec::new(),
            seq: 0,
            label_seq: FxHashMap::default(),
            numeric_label_seq: FxHashMap::default(),
            _arch: std::marker::PhantomData,
        }
    }

    /// Select the DWARF dialect for the `.loc` rows this writer will emit
    /// (`-gdwarf-<N>` and the language `-std=` implies).
    pub fn set_debug_config(&mut self, config: elf_mod::DwarfConfig) {
        self.debug_config = config;
    }

    /// Attach the types and objects a compiler analysed (see `elf::dwarf_spec`),
    /// so this object's `.debug_info` names them.
    pub fn set_debug_unit(&mut self, unit: std::sync::Arc<elf_mod::DwarfUnitSpec>) {
        self.debug_unit = Some(unit);
    }

    pub fn set_debug_path_map(
        &mut self,
        map: std::sync::Arc<crate::common::path_map::PathPrefixMap>,
    ) {
        self.debug_path_map = map;
    }

    /// Build the ELF object file from parsed assembly items.
    pub fn build(mut self, items: &[AsmItem]) -> Result<Vec<u8>, String> {
        let items = resolve_numeric_labels(items);
        for item in items.iter() {
            self.seq += 1;
            self.process_item(item)?;
        }
        self.allocate_local_commons()?;
        // GNU-as .symver references: if `real` was never DEFINED in this
        // object, rewrite relocations against it to the versioned name
        // (foo@VER). `@@` in a reference selects the default version ->
        // single @.
        //
        // "Defined" must include `.set`/`.equiv` aliases and absolute .set
        // symbols, not just labels: glibc's libm builds `.set
        // __ieee754_j0f,__j0f` + `.symver __ieee754_j0f,__j0f_finite@...`,
        // and treating the alias as undefined would wrongly versionize
        // intra-object references that GAS binds to the local definition.
        let symbol_is_defined = |writer: &Self, name: &String| {
            writer.label_positions.contains_key(name)
                || writer.aliases.contains_key(name)
                || writer.set_values.contains_key(name)
        };
        if !self.symver_refs.is_empty() {
            let mut rewrites: Vec<(String, String)> = Vec::new();
            for (name, ver) in &self.symver_refs {
                if !symbol_is_defined(&self, name) {
                    rewrites.push((name.clone(), ver.replace("@@", "@")));
                }
            }
            // Three-operand `remove` on a DEFINED symbol: GAS drops the
            // plain name from the symbol table and rebinds intra-object
            // references to the versioned symbol (verified against
            // binutils GAS: `call foo` relocates against foo@VERS after
            // `.symver foo, foo@VERS, remove`). The versioned name is
            // used EXACTLY as written (no @@ folding: a defined default
            // version keeps its two-@ symbol).
            for (name, (ver, flag)) in &self.symver_flags {
                if *flag == SymverFlag::Remove && symbol_is_defined(&self, name) {
                    rewrites.push((name.clone(), ver.clone()));
                }
            }
            if !rewrites.is_empty() {
                let map: FxHashMap<String, String> = rewrites.into_iter().collect();
                for sec in self.sections.iter_mut() {
                    for reloc in sec.relocations.iter_mut() {
                        if let Some(new_name) = map.get(&reloc.symbol) {
                            reloc.symbol = new_name.clone();
                        }
                    }
                }
            }
        }
        self.emit_elf()
    }

    /// GAS creates `.text`, `.data` and `.bss` at assembler startup, so even
    /// an object that only ever uses `.text` carries empty `.data`/`.bss`
    /// sections right after it. Recreate that layout on first section use so
    /// emitted objects are byte-identical to GAS (byte-exact regression
    /// diffs and tooling that expects the trio depend on it).
    fn ensure_default_sections(&mut self) {
        if !self.sections.is_empty() {
            return;
        }
        // Push the trio directly (not through get_or_create_section) to
        // avoid recursing through this hook.
        for (name, ty, fl) in [
            (".text", SHT_PROGBITS, SHF_ALLOC | SHF_EXECINSTR),
            (".data", SHT_PROGBITS, SHF_ALLOC | SHF_WRITE),
            (".bss", SHT_NOBITS, SHF_ALLOC | SHF_WRITE),
        ] {
            let idx = self.sections.len();
            self.sections.push(Section {
                name: name.to_string(),
                section_type: ty,
                flags: fl,
                data: Vec::new(),
                zero_tail: 0,
                alignment: 1,
                relocations: Vec::new(),
                jumps: Vec::new(),
                align_markers: Vec::new(),
                comdat_group: None,
                entsize: 0,
                jumps_by_target: None,
                last_item_was_insn: true,
                resizable: Vec::new(),
            });
            self.section_map.insert(name.to_string(), idx);
        }
    }

    fn get_or_create_section(
        &mut self,
        name: &str,
        section_type: u32,
        flags: u64,
        comdat_group: Option<String>,
    ) -> Result<usize, String> {
        self.ensure_default_sections();
        if let Some(&idx) = self.section_map.get(name) {
            let existing = &self.sections[idx];
            // GNU as errors on a re-declaration with different attributes:
            // silently merging would change the meaning of already-emitted
            // content.
            if existing.flags != flags {
                return Err(format!("changed section attributes for {name}"));
            }
            if existing.section_type != section_type {
                // Well-known section names have a fixed type in GNU as: a
                // contradicting @type suffix is ignored with a warning (`.data`
                // is always PROGBITS). For custom sections the type change is
                // an error — mixing e.g. @nobits and @progbits content in one
                // section would silently drop one of them.
                if let Some(well_known) = crate::backend::elf::well_known_section_type(name) {
                    lccc::cli::stderr_line(format_args!(
                        "warning: ignoring incorrect section type for {name} (@{} requested)",
                        if well_known == SHT_NOBITS {
                            "nobits"
                        } else {
                            "progbits"
                        }
                    ));
                    return Ok(idx);
                }
                return Err(format!("changed section type for {name}"));
            }
            return Ok(idx);
        }
        // New section: for well-known names the type is fixed regardless of
        // what the directive requested (GNU as warns and keeps the known type).
        let section_type =
            crate::backend::elf::well_known_section_type(name).unwrap_or(section_type);
        let idx = self.sections.len();
        self.sections.push(Section {
            name: name.to_string(),
            section_type,
            flags,
            data: Vec::new(),
            zero_tail: 0,
            // Section alignment starts at 1 and is raised by the `.p2align` /
            // `.align` directives the section actually contains (see the
            // AsmItem::Align arm), mirroring GNU as exactly.
            //
            // Forcing 16 for every executable section was wrong: sections made
            // with `.pushsection ...,"ax"` that carry no alignment directive
            // must stay at 1. The kernel's alternatives machinery depends on
            // it -- `.altinstr_replacement` entries are addressed by exact byte
            // offsets recorded in `.altinstructions`, so padding the section
            // start to 16 shifts every later replacement away from the offset
            // its entry points at.
            alignment: 1,
            relocations: Vec::new(),
            jumps: Vec::new(),
            align_markers: Vec::new(),
            comdat_group,
            entsize: 0,
            jumps_by_target: None,
            last_item_was_insn: true,
            resizable: Vec::new(),
        });
        self.section_map.insert(name.to_string(), idx);
        Ok(idx)
    }

    fn current_section_mut(&mut self) -> Result<&mut Section, String> {
        let idx = self.current_section.ok_or("no active section")?;
        Ok(&mut self.sections[idx])
    }

    fn switch_section(&mut self, dir: &SectionDirective) -> Result<(), String> {
        let (mut section_type, mut flags) =
            parse_section_flags(&dir.name, dir.flags.as_deref(), dir.section_type.as_deref());
        // GNU as checks only the attributes a directive states: `.section
        // NAME` -- or empty flags, `.section NAME,""` -- for an existing
        // section switches to it with its attributes unchanged. GCC re-enters
        // `.gcc_except_table` that way after each function's LSDA; comparing
        // the name's defaults against the section's real flags rejected every
        // GCC -fexceptions object ("changed section attributes").
        if let Some(&idx) = self.section_map.get(&dir.name) {
            if dir.flags.as_deref().is_none_or(str::is_empty) {
                // GAS treats a bare or empty-flags directive as the non-R
                // variant, not as a re-entry into a retained section. Our
                // writer cannot yet represent same-named R/non-R sections;
                // reject instead of silently retaining the wrong content.
                if self.sections[idx].flags & elf_mod::SHF_GNU_RETAIN != 0 {
                    return Err(format!(
                        "same-named retained and non-retained sections are not yet supported: {}",
                        dir.name
                    ));
                }
                flags = self.sections[idx].flags;
            }
            if dir.section_type.is_none() {
                // With explicit nonempty R flags GAS applies the name's
                // default type. A custom NOBITS section re-entered without
                // `@nobits` is an error, not a switch to its old type.
                if self.sections[idx].flags & elf_mod::SHF_GNU_RETAIN != 0
                    && dir.flags.as_deref().is_some_and(|f| !f.is_empty())
                    && section_type != self.sections[idx].section_type
                {
                    return Err(format!("changed section attributes for {}", dir.name));
                }
                section_type = self.sections[idx].section_type;
            }
        }
        // A mergeable section states the size of its entries; one that
        // does not is an ordinary section, with GNU as's warning.
        let entsize = if dir.flags.as_deref().is_some_and(|f| !f.is_empty()) {
            match elf_mod::section_entity_size(dir.flags.as_deref(), dir.extra.as_deref()) {
                Ok(size) => size,
                Err(warning) => {
                    lccc::cli::stderr_line(format_args!("warning: {warning}"));
                    flags &= !(SHF_MERGE | elf_mod::SHF_STRINGS);
                    0
                }
            }
        } else {
            0
        };
        let idx =
            self.get_or_create_section(&dir.name, section_type, flags, dir.comdat_group.clone())?;
        if entsize != 0 {
            let section = &mut self.sections[idx];
            if section.entsize != 0 && section.entsize != entsize {
                return Err(format!("changed section entity size for {}", dir.name));
            }
            section.entsize = entsize;
        }
        self.previous_section = self.current_section;
        self.current_section = Some(idx);
        Ok(())
    }

    /// The current section's "last item was a complete instruction" state
    /// (`true` before any section exists: GAS's fresh-segment default).
    fn last_item_was_insn(&self) -> bool {
        self.current_section
            .is_none_or(|idx| self.sections[idx].last_item_was_insn)
    }

    fn process_item(&mut self, item: &AsmItem) -> Result<(), String> {
        let result = self.process_item_inner(item);
        // Maintain the per-section "previous item was a real instruction"
        // state that executable alignment padding depends on. Labels, pure
        // metadata and section switches are transparent: they emit no bytes,
        // so they must not clear a preceding instruction's status — neither
        // in the section left nor in the one entered (a `.rodata` constant
        // pool between two functions must not change `.text`'s padding).
        let Some(idx) = self.current_section else {
            return result;
        };
        let state = &mut self.sections[idx].last_item_was_insn;
        match item {
            AsmItem::Instruction(_) => *state = true,
            AsmItem::Section(_)
            | AsmItem::PushSection(_)
            | AsmItem::PopSection
            | AsmItem::Previous
            | AsmItem::Label(_)
            | AsmItem::Global(_)
            | AsmItem::Weak(_)
            | AsmItem::Hidden(_)
            | AsmItem::Protected(_)
            | AsmItem::Internal(_)
            | AsmItem::SymbolType(_, _)
            | AsmItem::Size(_, _)
            | AsmItem::Cfi(_)
            | AsmItem::File(_, _)
            | AsmItem::Loc(..)
            | AsmItem::OptionDirective(_)
            | AsmItem::Symver(_, _, _)
            | AsmItem::Empty
            | AsmItem::Align { .. }
            | AsmItem::Org(_, _, _)
            // Symbol assignments and common symbols put no byte into this
            // section either, and a mode switch only re-reads what follows.
            // GNU as 2.47 pads `ret; .set s, .-f; .p2align 4` with ONE long
            // NOP; counting `.set` as data put a plain `nop` in front of it.
            // The kernel's `SYM_FUNC_END` is a `.set`, so every function
            // entry of every `.S` file was padded with two NOPs for one.
            | AsmItem::Set(_, _)
            | AsmItem::Local(_)
            | AsmItem::Comm(_, _, _)
            | AsmItem::Lcomm(_, _, _)
            | AsmItem::CodeMode(_) => {}
            _ => *state = false,
        }
        result
    }

    fn process_item_inner(&mut self, item: &AsmItem) -> Result<(), String> {
        match item {
            AsmItem::Section(dir) => {
                self.switch_section(dir)?;
            }
            AsmItem::PushSection(dir) => {
                self.section_stack
                    .push((self.current_section, self.previous_section));
                self.switch_section(dir)?;
            }
            AsmItem::PopSection => {
                if let Some((saved_current, saved_previous)) = self.section_stack.pop() {
                    self.current_section = saved_current;
                    self.previous_section = saved_previous;
                }
            }
            AsmItem::Previous => {
                if self.previous_section.is_some() {
                    std::mem::swap(&mut self.current_section, &mut self.previous_section);
                }
            }
            AsmItem::Global(name) => {
                // `.globl a, b` declares EVERY comma-separated name global
                // (GAS semantics). mkpiggy emits `.globl input_data,
                // input_data_end`; storing the whole string as one symbol
                // name silently made BOTH stay local and the compressed
                // vmlinux link failed with "hidden symbol `input_data'
                // isn't defined".
                for part in name.split(',') {
                    let sym = part.trim();
                    if !sym.is_empty() {
                        self.pending_globals.insert(sym.to_string());
                    }
                }
            }
            // Like `.globl`, each of these takes a comma-separated list in
            // GAS; `.weak a, b` used to create one symbol named "a, b".
            AsmItem::Weak(name) => self.pending_weaks.extend(symbol_names(name)),
            AsmItem::Hidden(name) => self.set_visibility(name, STV_HIDDEN),
            AsmItem::Protected(name) => self.set_visibility(name, STV_PROTECTED),
            AsmItem::Internal(name) => self.set_visibility(name, STV_INTERNAL),
            AsmItem::Local(names) => {
                // GAS clears external binding; a later `.globl` restores it
                // for a defined symbol (last one wins), but not for a
                // `.local`-flagged `.comm` (see the Comm arm).
                for name in names {
                    self.pending_globals.remove(name);
                    self.local_flagged.insert(name.clone());
                }
            }
            AsmItem::SymbolType(name, kind) => {
                self.pending_types.insert(name.clone(), *kind);
            }
            AsmItem::Size(name, expr) => {
                let resolved = match expr {
                    SizeExpr::CurrentMinusSymbol(start_sym) => {
                        if let Some(sec_idx) = self.current_section {
                            let current_off = self.sections[sec_idx].cursor();
                            let end_label = format!(".Lsize_end_{}", name);
                            self.place_label(&end_label, sec_idx, current_off);
                            SizeExpr::SymbolDiff(end_label, start_sym.clone())
                        } else {
                            expr.clone()
                        }
                    }
                    other => other.clone(),
                };
                self.pending_sizes.insert(name.clone(), resolved);
            }
            AsmItem::Label(name) => {
                // GAS refuses to define a symbol twice (numeric labels are
                // the exception by design); silently moving it re-bound
                // every earlier reference.  A `.lcomm`/`.local`+`.comm`
                // allocation is a definition too.
                if !name.bytes().all(|c| c.is_ascii_digit()) && self.is_allocated_here(name) {
                    return Err(format!("symbol `{name}' is already defined"));
                }
                self.ensure_section()?;
                let sec_idx = self.current_section.unwrap();
                let offset = self.sections[sec_idx].cursor();
                self.place_label(name, sec_idx, offset);

                if name.chars().all(|c| c.is_ascii_digit()) {
                    self.numeric_label_positions
                        .entry(name.clone())
                        .or_default()
                        .push((sec_idx, offset));
                    self.numeric_label_seq
                        .entry(name.clone())
                        .or_default()
                        .push(self.seq);
                }

                self.ensure_symbol(name, sec_idx, offset);
            }
            AsmItem::TightLoopAlign { header } => {
                // Recorded at the pre-header position with zero initial
                // padding; the actual size-bucketed alignment is chosen
                // inside `fixup_alignment_markers` once the branch
                // relaxation fixed point knows every encoded length and
                // label offset. No bytes are emitted here.
                let after_insn = self.last_item_was_insn();
                let seq = self.seq;
                if let Some(sec_idx) = self.current_section {
                    let is_exec = self.sections[sec_idx].flags & SHF_EXECINSTR != 0;
                    if is_exec {
                        let current = self.sections[sec_idx].cursor_usize();
                        self.sections[sec_idx].resizable.push((current as u64, seq));
                        self.sections[sec_idx].align_markers.push(AlignMarker {
                            offset: current,
                            padding: 0,
                            kind: AlignMarkerKind::TightLoop {
                                header: header.clone(),
                            },
                            after_insn,
                            nops: NopTable::for_mode(A::default_code_mode(), self.code_mode),
                            tight_resolved_align: None,
                            seq,
                        });
                    }
                }
            }
            AsmItem::Align {
                align,
                fill,
                max_skip,
            } => {
                let after_insn = self.last_item_was_insn();
                let seq = self.seq;
                // GAS: a bare `.p2align` creates the default `.text` and
                // records the alignment (measured: bare `.p2align 4` ->
                // `.text` sh_addralign 16, size 0) — the marker path
                // needs a section to exist even without prior content.
                self.ensure_section()?;
                if let Some(sec_idx) = self.current_section {
                    let align = (*align).max(1);
                    // GAS 2.47 signed-shift bucket (`align >= 1 << 63`, what
                    // `.p2align 63/64/-1` clamp into): the alignment is never
                    // recorded (padding keeps addralign at 1), and the pad
                    // decision runs on the ordinary flow.  Remeasured on both
                    // pinned targets and BOTH section kinds — the PR768
                    // review's ".text rejects a capped skip" claim came from
                    // binutils 2.40 and does not reproduce on the pinned
                    // oracle (GAS 2.47 / llvm-mc 23.1.2):
                    //   @0, any cap      -> no-op, addralign 1, every kind;
                    //   @1, positive cap -> SKIP: 2 bytes out (`.byte 1` +
                    //     `.byte 2`), addralign 1, in `.text`, `.data` and
                    //     custom `ax`/`w` sections alike; llvm-mc rejects
                    //     the exponent outright in every section (dialect
                    //     fork: it has no max-skip operand — documented in
                    //     the FOLLOWUP deviation log);
                    //   @1, no cap / unlimited `, ,0` -> a pad that cannot
                    //     be materialized: x86-64 executable sections get
                    //     the semantic "jump over nop padding out of range"
                    //     (tc-i386.c), data sections and aarch64 run into
                    //     the output-size limit (free-disk state).  The
                    //     deterministic error below is the pinned stand-in
                    //     for that free-state half.
                    // Testing the skip BEFORE the error is what keeps
                    // fail-closed parity with GAS: inputs GAS accepts stay
                    // accepted, in every section kind.
                    //
                    // Phase 1 (shared borrow): decide the pad.  All offsets
                    // use `cursor()`, never `data.len()`: a NOBITS section
                    // holds its zero bytes back (`zero_tail`) and the two
                    // differ by that tail.
                    let absurd = align >= 1u64 << 63;
                    let (current, padding, nobits) = {
                        let section = &self.sections[sec_idx];
                        let nobits = section.section_type == SHT_NOBITS;
                        let current = section.cursor();
                        let aligned = current.div_ceil(align) * align;
                        let mut padding = (aligned - current) as usize;
                        if let Some(skip) = max_skip {
                            if padding as u64 > *skip {
                                padding = 0;
                            }
                        }
                        if absurd {
                            if padding != 0 {
                                return Err(format!(
                                    "jump over nop padding out of range (align {align})"
                                ));
                            }
                            return Ok(());
                        }
                        // GAS refuses pathological alignment padding instead
                        // of materializing it, but only where its verdict is
                        // deterministic: x86-64 executable sections cap at the
                        // jump-over-NOP reach ("jump over nop padding out of
                        // range" from tc-i386.c), while data sections and
                        // aarch64 (exec or not) simply run into the output
                        // size — free-disk state.  The directive-fill cap is
                        // the deterministic stand-in for that half (beyond
                        // 256 MiB GAS's own answer depends on the machine)
                        // and bounds the allocation the way the old 4 GiB
                        // check nominally did.  A NOBITS gap is a size, not
                        // bytes (GAS: `.section .bss` + `.p2align 40`
                        // assembles with rc 0, binutils 2.47), so the cap
                        // does not apply there.
                        if !nobits && padding > crate::backend::elf::MAX_DIRECTIVE_FILL {
                            return Err(format!(
                                "alignment padding of {padding} bytes too large (align {align})"
                            ));
                        }
                        (current, padding, nobits)
                    };
                    // Phase 2: budget BEFORE the raise, the marker, or any
                    // byte is touched — an over-budget pad leaves no trace.
                    // A held-back NOBITS gap allocates nothing and writes
                    // nothing, so it is not charged.
                    if !nobits {
                        self.charge_fill(padding)?;
                    }
                    // Phase 3: raise (GAS records the alignment even when the
                    // max-skip test then refuses to pad — binutils 2.44:
                    // `.byte 1; .p2align 4,,1` -> no padding, addralign 16),
                    // record the marker, materialize.
                    let section = &mut self.sections[sec_idx];
                    if !absurd && align > section.alignment {
                        section.alignment = align;
                    }
                    // Record an alignment marker for post-relaxation fixup
                    // whenever an alignment is requested — INCLUDING the
                    // padding == 0 case. Jump relaxation only ever shrinks
                    // code, which moves this offset DOWN and can turn a
                    // satisfied alignment into one that needs padding; a
                    // marker recorded only for material padding would leave
                    // the label unaligned after relaxation (the same hazard
                    // the `.org` path already documents at its recording
                    // site). The fixup re-evaluates the max-skip decision
                    // against the relaxed offset.
                    if align > 1 {
                        section.resizable.push((current, seq));
                        section.align_markers.push(AlignMarker {
                            offset: current as usize,
                            padding,
                            kind: AlignMarkerKind::Align {
                                align,
                                fill: *fill,
                                max_skip: *max_skip,
                            },
                            after_insn,
                            nops: NopTable::for_mode(A::default_code_mode(), self.code_mode),
                            tight_resolved_align: None,
                            seq,
                        });
                    }
                    if nobits {
                        // The gap is a size, not bytes; the post-relaxation
                        // sweep skips NOBITS sections, so nothing re-applies
                        // it as bytes.
                        if padding > 0 {
                            section.pad_fill(padding as u64, 0)?;
                        }
                        return Ok(());
                    }
                    let is_exec = section.flags & SHF_EXECINSTR != 0;
                    let pad_bytes = match fill {
                        // 0x90 in an executable section keeps GAS's optimal
                        // multi-byte NOP padding (tc-i386 treats the default
                        // fill specially); any other byte pads verbatim.
                        Some(f) if is_exec && *f != 0x90 => fill_run(padding, *f, &section.name)?,
                        Some(f) if !is_exec => fill_run(padding, *f, &section.name)?,
                        _ => section_padding(
                            padding,
                            is_exec,
                            after_insn,
                            NopTable::for_mode(A::default_code_mode(), self.code_mode),
                            &section.name,
                        )?,
                    };
                    section.push_bytes(&pad_bytes)?;
                }
            }
            AsmItem::Byte(vals) => {
                self.emit_data_values(vals, 1)?;
            }
            AsmItem::Short(vals) => {
                self.emit_data_values(vals, 2)?;
            }
            AsmItem::Long(vals) => {
                self.emit_data_values(vals, 4)?;
            }
            AsmItem::Quad(vals) => {
                self.emit_data_values(vals, 8)?;
            }
            AsmItem::Addr(vals) => {
                let size = if A::elf_class() == ELFCLASS32 { 4 } else { 8 };
                self.emit_data_values(vals, size)?;
            }
            AsmItem::Uleb128(vals) => {
                self.emit_leb_values(vals, false)?;
            }
            AsmItem::CfaAdvance { from, to } => {
                self.ensure_section()?;
                let sec_idx = self.current_section.unwrap();
                let offset = self.sections[sec_idx].cursor_usize();
                let seq = self.seq;
                self.sections[sec_idx].resizable.push((offset as u64, seq));
                self.deferred_cfa_advances.push(CfaAdvance {
                    sec_idx,
                    offset,
                    from: from.clone(),
                    to: to.clone(),
                });
                self.sections[sec_idx].pad_fill(CFA_ADVANCE_MAX as u64, 0)?;
            }
            AsmItem::Sleb128(vals) => {
                self.emit_leb_values(vals, true)?;
            }
            AsmItem::Fill { total, elem, value } => {
                // Mirrors `ElfWriterBase::emit_fill_pattern` (the x86 core
                // does not share that struct). NOBITS first: GAS's raw-value
                // law (a non-zero pattern is an error whatever its width),
                // and a zero run is a size -- no cap, no budget, no bytes.
                // PROGBITS: per-directive ceiling, assembly-wide budget, one
                // allocation, tight copies.
                debug_assert!((1..=8).contains(elem), "parser clamps elem to 1..=8");
                self.ensure_section()?;
                let section = self.current_section_mut()?;
                if section.section_type == SHT_NOBITS {
                    if *value != 0 {
                        return Err(format!(
                            "attempt to fill section `{}` with non-zero value",
                            section.name
                        ));
                    }
                    section.hold_zeros(*total as u64)?;
                    return Ok(());
                }
                if *total > crate::backend::elf::MAX_DIRECTIVE_FILL {
                    return Err(format!(
                        "fill directive of {total} bytes exceeds the {}-byte directive limit",
                        crate::backend::elf::MAX_DIRECTIVE_FILL
                    ));
                }
                self.charge_fill(*total)?;
                if *total > 0 {
                    let pattern = value.to_le_bytes();
                    let section = self.current_section_mut()?;
                    let start = section.data.len();
                    section.data.resize(start + total, 0);
                    for off in (0..*total).step_by(*elem) {
                        section.data[start + off..start + off + elem]
                            .copy_from_slice(&pattern[..*elem]);
                    }
                }
            }
            AsmItem::Zero(n) => {
                self.ensure_section()?;
                let n = *n;
                let section = self.current_section_mut()?;
                // A NOBITS zero run is a size, not bytes: it is held back
                // (`zero_tail`), costs no memory and no file bytes, so the
                // GAS-parity directive cap and the fill budget do not apply
                // (GCC assembles `int a[1000000000];` in O(1) memory).
                if section.section_type == SHT_NOBITS {
                    section.pad_fill(n as u64, 0)?;
                } else {
                    if n > crate::backend::elf::MAX_DIRECTIVE_FILL {
                        return Err(format!(
                            ".zero: {n} bytes exceed the {}-byte directive limit",
                            crate::backend::elf::MAX_DIRECTIVE_FILL
                        ));
                    }
                    self.charge_fill(n)?;
                    let section = self.current_section_mut()?;
                    section.pad_fill(n as u64, 0)?;
                }
            }
            AsmItem::Org(sym, offset, fill) => {
                self.process_org(sym, *offset, *fill)?;
            }
            AsmItem::SkipExpr(expr, fill) => {
                self.ensure_section()?;
                if A::supports_deferred_skips() {
                    let sec_idx = self.current_section.ok_or("no active section for .skip")?;
                    // CORRECTNESS: a `.skip` whose size is a plain constant
                    // must occupy its bytes IMMEDIATELY. Deferring it leaves
                    // the section cursor short, so a following `.p2align`
                    // computes padding from the wrong offset and the requested
                    // alignment is silently not achieved (observed:
                    // `.skip 11,0xcc` + `.p2align 4` produced ZERO padding
                    // instead of five bytes). Only genuinely symbolic sizes —
                    // the kernel-alternatives case deferral exists for — still
                    // need to wait for label resolution.
                    // So must one whose size is a label difference that
                    // can no longer change: GNU as takes it for a number
                    // (a negative one is no gap).
                    let fixed = || {
                        let size = self.fixed_expression(expr)?;
                        Some(usize::try_from(size).unwrap_or(0))
                    };
                    if let Some(n) = parse_const_skip(expr).or_else(fixed) {
                        let fill_byte = *fill;
                        // A NOBITS run is a size whatever its fill byte
                        // (`pad_fill`), so it bypasses the cap and budget;
                        // everything else keeps the GAS-parity limits.
                        let nobits = self.current_section_mut()?.section_type == SHT_NOBITS;
                        if !nobits {
                            if n > crate::backend::elf::MAX_DIRECTIVE_FILL {
                                return Err(format!(
                                    ".skip: {n} bytes exceed the {}-byte directive limit",
                                    crate::backend::elf::MAX_DIRECTIVE_FILL
                                ));
                            }
                            self.charge_fill(n)?;
                        }
                        let section = self.current_section_mut()?;
                        section.pad_fill(n as u64, fill_byte)?;
                    } else if let Some((sym, addend)) = parse_org_style_skip(expr) {
                        // `LABEL + N - .` is a location-counter target. Emit
                        // it as `.org` so jump relaxation can restretch the
                        // padding (early_idt_handler_array).
                        self.process_org(&sym, addend, *fill)?;
                    } else {
                        let offset = self.sections[sec_idx].cursor_usize();
                        let seq = self.seq;
                        self.sections[sec_idx].resizable.push((offset as u64, seq));
                        self.deferred_skips.push(DeferredSkip {
                            sec_idx,
                            offset,
                            size: 0,
                            expr: expr.clone(),
                            fill: *fill,
                            seq: self.seq,
                        });
                    }
                } else {
                    // Simple integer parse for architectures without deferred skip support
                    let val: i64 = expr
                        .trim()
                        .parse()
                        .map_err(|_| format!("unsupported .skip expression: {}", expr))?;
                    // Negative counts emit nothing (GAS `.skip -1` no-op);
                    // runaway positives are refused before materialization.
                    let val = val.max(0) as u64;
                    let fill_byte = *fill;
                    let nobits = self.current_section_mut()?.section_type == SHT_NOBITS;
                    if !nobits {
                        if val > crate::backend::elf::MAX_DIRECTIVE_FILL as u64 {
                            return Err(format!(
                                ".skip: {val} bytes exceed the {}-byte directive limit",
                                crate::backend::elf::MAX_DIRECTIVE_FILL
                            ));
                        }
                        self.charge_fill(val as usize)?;
                    }
                    let section = self.current_section_mut()?;
                    section.pad_fill(val, fill_byte)?;
                }
            }
            AsmItem::Asciz(bytes) | AsmItem::Ascii(bytes) => {
                self.ensure_section()?;
                self.nobits_string_guard(bytes)?;
                let section = self.current_section_mut()?;
                section.push_bytes(bytes)?;
            }
            AsmItem::Comm(name, size, align) => {
                if self.is_allocated_here(name) {
                    return Err(format!("symbol `{name}' is already defined"));
                }
                if self.local_flagged.contains(name) {
                    // `.local x` then `.comm x`: a LOCAL object in `.bss`,
                    // even if a `.globl x` came in between (GAS 2.47).
                    let align = (*align).max(1);
                    if !align.is_power_of_two() {
                        return Err(format!(".comm {name}: alignment {align} not a power of 2"));
                    }
                    self.pending_globals.remove(name);
                    self.local_commons.push((name.clone(), *size, align));
                } else if let Some(&i) = self
                    .symbol_map
                    .get(name)
                    .filter(|&&i| self.symbols[i].is_common)
                {
                    // A repeated `.comm` keeps the first size (GAS warns if
                    // they differ) and takes the new alignment, an omitted
                    // one by the size law of the KEPT size (GAS 2.47:
                    // `.comm x,4,8` then `.comm x,100` -> 4).  Pushing a
                    // second symbol emitted two COMMON entries of one name.
                    let sym = &mut self.symbols[i];
                    let align = if *align == 0 {
                        elf_mod::default_comm_align(sym.size)
                    } else {
                        *align
                    };
                    sym.common_align = align;
                    sym.value = u64::from(align);
                } else {
                    let align = if *align == 0 {
                        elf_mod::default_comm_align(*size)
                    } else {
                        *align
                    };
                    // A common is an external OBJECT; a definition that
                    // later replaces it stays GLOBAL and, unless `.type`
                    // says otherwise, an OBJECT (GAS).
                    self.pending_globals.insert(name.clone());
                    self.pending_types
                        .entry(name.clone())
                        .or_insert(SymbolKind::Object);
                    let sym_idx = self.symbols.len();
                    self.symbols.push(SymbolInfo {
                        name: name.clone(),
                        binding: STB_GLOBAL,
                        sym_type: STT_OBJECT,
                        visibility: STV_DEFAULT,
                        section: None,
                        value: align as u64,
                        size: *size,
                        is_common: true,
                        common_align: align,
                    });
                    self.symbol_map.insert(name.clone(), sym_idx);
                }
            }
            AsmItem::Lcomm(name, size, align) => {
                if self.is_allocated_here(name)
                    || self
                        .symbol_map
                        .get(name)
                        .is_some_and(|&i| self.symbols[i].is_common)
                {
                    return Err(format!("symbol `{name}' is already defined"));
                }
                self.local_commons.push((name.clone(), *size, *align));
            }
            AsmItem::Set(alias, target) => self.define_set(alias, target)?,
            AsmItem::Symver(name, ver_string, flag) => {
                // GNU as semantics (verified against binutils 2.47):
                //   .symver real, name@@V  -> symbols `real` AND `name@@V`
                //   .symver real, name@V   -> symbols `real` AND `name@V`
                // The FULL version string (including @ / @@) is the alias
                // symbol; `name` itself is never renamed. Truncating at '@'
                // produced self-aliases for `local == symbol` cases and
                // duplicate definitions in one object; dropping the @@ alias
                // for base == name broke glibc default_symbol_version
                // (no __libc_start_main@@GLIBC_2.34 in the object).
                if ver_string.contains('@') {
                    if !ver_string.is_empty() {
                        self.aliases.insert(ver_string.clone(), name.clone());
                        // Candidate versioned REFERENCE: applied only when
                        // `name` is never defined in this object (checked in
                        // build() after all items are parsed).
                        self.symver_refs.insert(name.clone(), ver_string.clone());
                        if let Some(f) = flag {
                            self.symver_flags
                                .insert(name.clone(), (ver_string.clone(), *f));
                        }
                    }
                }
            }
            AsmItem::Incbin { path, skip, count } => {
                let data = std::fs::read(path)
                    .map_err(|e| format!(".incbin: failed to read '{}': {}", path, e))?;
                let skip = *skip as usize;
                let data = if skip < data.len() {
                    &data[skip..]
                } else {
                    &[]
                };
                let data = match count {
                    Some(c) => {
                        let c = *c as usize;
                        if c < data.len() { &data[..c] } else { data }
                    }
                    None => data,
                };
                let section = self.current_section_mut()?;
                section.push_bytes(data)?;
            }
            AsmItem::Instruction(instr) => {
                self.encode_instruction(instr)?;
            }
            AsmItem::CodeMode(bits) => {
                // Code mode is global state that persists across section switches,
                // matching GNU as behavior (e.g. kernel trampoline_64.S uses
                // .code16gcc/.code32/.code64 across .text/.text32/.text64 sections).
                self.code_mode = *bits;
            }
            AsmItem::File(number, filename) => {
                if let Some((_, existing)) = self
                    .debug_files
                    .iter_mut()
                    .find(|(existing_number, _)| existing_number == number)
                {
                    *existing = filename.clone();
                } else {
                    self.debug_files.push((*number, filename.clone()));
                }
            }
            AsmItem::Loc(file_number, line, column, options) => {
                // GNU as refuses a row for a file number no `.file` declared
                // and so does this writer: a dropped row would silently
                // attribute the statements after it to the previous file, and
                // a row set that is dropped entirely leaves a `-g` compile with
                // no debug information at all.
                if !self
                    .debug_files
                    .iter()
                    .any(|(number, _)| number == file_number)
                {
                    return Err(format!(
                        "unassigned file number {file_number} in .loc \
                         (no `.file {file_number}` before it)"
                    ));
                }
                self.ensure_section()?;
                let section_index = self.current_section.ok_or("no active section for .loc")?;
                let offset = self.sections[section_index].cursor();
                self.debug_line_locations.push(elf_mod::DwarfLineLocation {
                    section_index,
                    offset,
                    file_number: *file_number,
                    line: *line,
                    column: *column,
                    options: *options,
                    sequence: self.seq,
                });
            }
            AsmItem::Cfi(_) | AsmItem::OptionDirective(_) | AsmItem::Empty => {}
        }
        Ok(())
    }

    /// Resolve a `.org` operand to its base position inside `sec_idx`.
    ///
    /// GAS accepts four spellings: an omitted operand (base 0), `.` (base is
    /// here), a named label, and a local numeric label (`1b`). A *forward*
    /// target is not one of them -- GAS 2.47 dies with "Infinite loop
    /// encountered whilst attempting to compute the addresses of symbols"
    /// because the addresses cannot converge -- so refusing an unresolvable
    /// symbol is parity, not strictness.
    ///
    /// Three places have to agree on the three accepted spellings: emission,
    /// the relaxation fixup and the final no-backwards verdict. They used to
    /// carry different subsets. `process_org` and the verdict handled named and
    /// numeric labels, but the fixup looked the marker's label up in
    /// `label_positions`, which holds *named* labels only: every numeric
    /// `.org` target therefore fell into its `continue` arm and kept the
    /// provisional padding it was given before relaxation. Measured on
    /// `1: nop; jmp 2f; .org 1b + 12, 0x77; .space 200; 2: ret`, the jump grows
    /// from two bytes to five, so the pad must shrink from nine bytes to six;
    /// the fixup left nine and every following byte moved. One resolver, three
    /// callers, and the regression is pinned in
    /// tests/regression/check_asm_directive_contract.py (`org_relax_local`).
    ///
    /// `current` is the position the operand is evaluated at: it is the base for
    /// `.` and it selects the nearest numeric label. An undefined symbol is an
    /// error rather than GAS's "symbol undefined; zero assumed" warning, because
    /// assuming zero silently discards the padding and misplaces every
    /// following byte.
    fn resolve_org_base(&self, sym: &str, current: u64, sec_idx: usize) -> Result<u64, String> {
        match sym {
            "" => return Ok(0),
            "." => return Ok(current),
            _ => {}
        }
        if let Some(&(label_sec, label_off)) = self.label_positions.get(sym) {
            if label_sec != sec_idx {
                return Err(format!(".org symbol {sym} not in current section"));
            }
            return Ok(label_off);
        }
        // `resolve_numeric_label` only ever returns positions in `sec_idx`.
        if let Some((_, label_off)) = self.resolve_numeric_label(sym, current, sec_idx) {
            return Ok(label_off);
        }
        Err(format!(".org: unknown symbol {sym}"))
    }

    fn process_org(&mut self, sym: &str, offset: i64, fill: u8) -> Result<(), String> {
        let after_insn = self.last_item_was_insn();
        // GAS: `.org` before any section directive positions within `.text`;
        // returning early here dropped it and shifted everything after it.
        self.ensure_section()?;
        let sec_idx = self.current_section.ok_or("no active section for .org")?;
        let current = self.sections[sec_idx].cursor();
        // A relative position must advance; unlike a label target it cannot
        // become valid after jump relaxation.
        if sym == "." && offset < 0 {
            return Err("attempt to move .org backwards".into());
        }
        let base = self.resolve_org_base(sym, current, sec_idx)?;
        let target = u64::try_from(i128::from(base) + i128::from(offset))
            .map_err(|_| ".org: target outside section range".to_string())?;
        let padding = if target > current {
            (target - current) as usize
        } else {
            0
        };
        // `.org` pads with a constant fill from a possibly tiny source —
        // the same unbounded-output amplifier as `.zero`; refuse before
        // materializing (GAS dies writing runaway pads too). A NOBITS pad
        // is a size (`pad_fill`), so it needs neither ceiling nor budget.
        if self.sections[sec_idx].section_type != SHT_NOBITS {
            if padding > crate::backend::elf::MAX_DIRECTIVE_FILL {
                return Err(format!(
                    ".org: {padding} bytes of fill exceed the {}-byte directive limit",
                    crate::backend::elf::MAX_DIRECTIVE_FILL
                ));
            }
            self.charge_fill(padding)?;
        }
        // Absolute and label-based targets must be rechecked after relaxation:
        // an initially backwards target may become valid when jumps shrink,
        // and a target still backwards in the final layout is an error. A
        // dot-relative target instead moves with its own position and its
        // padding is already final.
        if sym != "." {
            let seq = self.seq;
            self.sections[sec_idx].resizable.push((current, seq));
            self.sections[sec_idx].align_markers.push(AlignMarker {
                offset: current as usize,
                padding,
                kind: AlignMarkerKind::Org {
                    label: sym.to_string(),
                    addend: offset,
                    fill,
                },
                after_insn,
                nops: NopTable::for_mode(A::default_code_mode(), self.code_mode),
                tight_resolved_align: None,
                seq: self.seq,
            });
        }
        if padding > 0 {
            // `.org` pads with its fill byte, which defaults to ZERO -- even in
            // an executable section.  This differs from `.p2align`, where GAS
            // emits multi-byte NOPs so the padding stays executable; `.org` is a
            // positioning directive, not an alignment one.  Verified against
            // GAS 2.47: `nop; .org .+16; ret` -> 90 00*15 c3, while
            // `.org .+16, 0x90` fills with 0x90.
            // `pad_fill` and not a raw resize: it holds a zero run in a
            // NOBITS section as a size (so `.org` with a far target cannot
            // allocate the gap) and checks every materialised run against
            // available memory before `Vec::resize` can abort on it.
            self.sections[sec_idx].pad_fill(padding as u64, fill)?;
        }
        Ok(())
    }

    fn ensure_section(&mut self) -> Result<(), String> {
        if self.current_section.is_none() {
            let idx =
                self.get_or_create_section(".text", SHT_PROGBITS, SHF_ALLOC | SHF_EXECINSTR, None)?;
            self.current_section = Some(idx);
        }
        Ok(())
    }

    fn ensure_symbol(&mut self, name: &str, sec_idx: usize, offset: u64) {
        let sec_name = self.sections[sec_idx].name.clone();

        if let Some(&sym_idx) = self.symbol_map.get(name) {
            let sym = &mut self.symbols[sym_idx];
            sym.section = Some(sec_name);
            sym.value = offset;
        } else {
            // Weak wins over global, as in the symbol table (see
            // `pending_weaks`).
            let binding = if self.pending_weaks.contains(name) {
                STB_WEAK
            } else if self.pending_globals.contains(name) {
                STB_GLOBAL
            } else {
                STB_LOCAL
            };

            let sym_type = match self.pending_types.get(name) {
                Some(SymbolKind::Function) => STT_FUNC,
                Some(SymbolKind::Object) => STT_OBJECT,
                Some(SymbolKind::TlsObject) => STT_TLS,
                Some(SymbolKind::GnuIndirectFunction) => STT_GNU_IFUNC,
                Some(SymbolKind::NoType) | None => STT_NOTYPE,
            };

            let visibility = self
                .pending_visibility
                .get(name)
                .copied()
                .unwrap_or(STV_DEFAULT);

            let sym_idx = self.symbols.len();
            self.symbols.push(SymbolInfo {
                name: name.to_string(),
                binding,
                sym_type,
                visibility,
                section: Some(sec_name),
                value: offset,
                size: 0,
                is_common: false,
                common_align: 0,
            });
            self.symbol_map.insert(name.to_string(), sym_idx);
        }
    }

    /// Charge `n` bytes against the assembly-wide directive-fill budget.
    /// Mirrors `ElfWriterBase::charge_fill` — every materializing path
    /// calls this before touching memory.
    fn charge_fill(&mut self, n: usize) -> Result<(), String> {
        let Some(total) = self.fill_budget_used.checked_add(n) else {
            return Err(format!(
                "directive fill budget of {} bytes exceeded ({n} more requested)",
                crate::backend::elf::MAX_TOTAL_DIRECTIVE_FILL
            ));
        };
        if total > crate::backend::elf::MAX_TOTAL_DIRECTIVE_FILL {
            return Err(format!(
                "directive fill budget of {} bytes exceeded ({total} total, {n} more requested)",
                crate::backend::elf::MAX_TOTAL_DIRECTIVE_FILL
            ));
        }
        self.fill_budget_used = total;
        Ok(())
    }

    /// NOBITS guard for x86 store paths — same GAS 2.47 law as
    /// `ElfWriterBase::nobits_guard` (non-zero stored content in a
    /// `SHT_NOBITS` section is a hard error).
    fn nobits_guard(&self, raw_nonzero: bool) -> Result<(), String> {
        if raw_nonzero {
            if let Some(sec_idx) = self.current_section {
                let section = &self.sections[sec_idx];
                if section.section_type == SHT_NOBITS {
                    return Err(format!(
                        "attempt to store non-zero value in section `{}`",
                        section.name
                    ));
                }
            }
        }
        Ok(())
    }

    /// NOBITS guard for string stores (GAS: "attempt to store non-empty
    /// string in section `X'"); empty and all-zero strings stay legal.
    fn nobits_string_guard(&self, bytes: &[u8]) -> Result<(), String> {
        // GAS gives string stores their own wording: "attempt to store
        // non-empty string in section `X'" — empty and all-zero strings
        // remain legal.
        if bytes.iter().any(|&b| b != 0)
            && let Some(sec_idx) = self.current_section
        {
            let section = &self.sections[sec_idx];
            if section.section_type == SHT_NOBITS {
                return Err(format!(
                    "attempt to store non-empty string in section `{}`",
                    section.name
                ));
            }
        }
        Ok(())
    }

    fn emit_data_values(&mut self, vals: &[DataValue], size: usize) -> Result<(), String> {
        // Leading content before any section directive lands in `.text`
        // (GAS default section), and NOBITS rejects any non-zero stored
        // value — checked on the RAW value before truncation
        // (`.long 1<<32` stores zeros but is still rejected).
        self.ensure_section()?;
        let any_nonzero = vals.iter().any(|dv| match dv {
            DataValue::Integer(v) => *v != 0,
            _ => true,
        });
        self.nobits_guard(any_nonzero)?;
        let sec_idx = self.current_section.ok_or("no active section")?;

        for val in vals {
            match val {
                DataValue::Integer(v) => {
                    let section = &mut self.sections[sec_idx];
                    match size {
                        1 => section.push_bytes(&[*v as u8])?,
                        2 => section.push_bytes(&(*v as i16).to_le_bytes())?,
                        4 => section.push_bytes(&(*v as i32).to_le_bytes())?,
                        _ => section.push_bytes(&v.to_le_bytes())?,
                    }
                }
                DataValue::Symbol(sym) => self.emit_symbol_ref(sec_idx, sym, 0, size)?,
                DataValue::SymbolOffset(sym, addend) => {
                    self.emit_symbol_ref(sec_idx, sym, *addend, size)?;
                }
                DataValue::SymbolDiff(a, b) => {
                    self.emit_symbol_diff(sec_idx, a, b, size, 0)?;
                }
                DataValue::SymbolDiffAddend(a, b, addend) => {
                    self.emit_symbol_diff(sec_idx, a, b, size, *addend)?;
                }
                DataValue::Expr(expr) => {
                    self.defer_data_expr(sec_idx, expr, size)?;
                }
            }
        }
        Ok(())
    }

    /// A label at the current position of `sec_idx`: the value of `.` in a
    /// data field, kept current by relaxation like any label.
    fn dot_label(&mut self, sec_idx: usize) -> String {
        let offset = self.sections[sec_idx].cursor();
        let name = format!(".Ldot_{sec_idx}_{offset}");
        self.place_label(&name, sec_idx, offset);
        name
    }

    /// `sym + addend` in a `size`-byte data field: an absolute relocation
    /// (`.` is this field's position), unless `sym` is a `.set` symbol
    /// whose value is known here ([`Self::emit_set_operand`]).
    fn emit_symbol_ref(
        &mut self,
        sec_idx: usize,
        sym: &str,
        addend: i64,
        size: usize,
    ) -> Result<(), String> {
        if self.emit_set_operand(sec_idx, sym, addend, size)? {
            return Ok(());
        }
        let symbol = if sym == "." {
            self.dot_label(sec_idx)
        } else {
            sym.to_string()
        };
        let offset = self.sections[sec_idx].cursor();
        self.sections[sec_idx].relocations.push(ElfRelocation {
            offset,
            symbol,
            reloc_type: A::reloc_abs(size),
            addend,
            diff_symbol: None,
            patch_size: size as u8,
        });
        self.sections[sec_idx].pad_fill(size as u64, 0)
    }

    /// Reserve a `size`-byte field for `expr`, folded by
    /// [`Self::resolve_data_exprs`] after layout. `.` is this field's
    /// position, a synthetic label that moves with relaxation.
    fn defer_data_expr(&mut self, sec_idx: usize, expr: &str, size: usize) -> Result<(), String> {
        let (_, text) = self.substitute_dot(expr).ok_or("no active section")?;
        let mut captured = Vec::new();
        for name in crate::backend::asm_expr::expr_symbols(&text)? {
            let is_set = self.set_values.contains_key(&name)
                || self.set_exprs.contains_key(&name)
                || self.aliases.contains_key(&name);
            if is_set && !captured.iter().any(|(n, _)| *n == name) {
                let v = self.capture_set_operand(&name, 0);
                captured.push((name, v));
            }
        }
        let offset = self.sections[sec_idx].cursor_usize();
        self.deferred_data_exprs.push(DataExpr {
            sec_idx,
            offset,
            expr: text,
            captured,
            size,
        });
        self.sections[sec_idx].pad_fill(size as u64, 0)
    }

    /// `sym + addend` in a `size`-byte data field when `sym` is a `.set`
    /// symbol with a value at this point: a constant is stored, a local
    /// symbolic value substituted ([`Self::set_operand_at_use`]). `false`
    /// leaves `sym` to the ordinary relocation path.
    fn emit_set_operand(
        &mut self,
        sec_idx: usize,
        sym: &str,
        addend: i64,
        size: usize,
    ) -> Result<bool, String> {
        if let Some(&v) = self.set_values.get(sym) {
            let v = v.wrapping_add(addend);
            self.sections[sec_idx].push_bytes(&v.to_le_bytes()[..size])?;
            return Ok(true);
        }
        let Some((a, b, k)) = self.set_operand_at_use(sym) else {
            return Ok(false);
        };
        let k = k.wrapping_add(addend);
        match b {
            Some(b) => self.emit_symbol_diff(sec_idx, &a, &b, size, k)?,
            None => {
                let offset = self.sections[sec_idx].cursor();
                self.sections[sec_idx].relocations.push(ElfRelocation {
                    offset,
                    symbol: a,
                    reloc_type: A::reloc_abs(size),
                    addend: k,
                    diff_symbol: None,
                    patch_size: size as u8,
                });
                self.sections[sec_idx].pad_fill(size as u64, 0)?;
            }
        }
        Ok(true)
    }

    /// GAS's PC-relative data relocation for a `size`-byte field, if the
    /// target has one (ELF32 has no PC64).
    /// The relocation computes `S + A - P`.
    fn is_pc_relative(reloc_type: u32) -> bool {
        reloc_type == A::reloc_pc32()
            || reloc_type == A::reloc_plt32()
            || reloc_type == A::reloc_pc64()
            || A::reloc_pc16() == Some(reloc_type)
            || A::reloc_pc8() == Some(reloc_type)
            || A::reloc_pc8_internal() == Some(reloc_type)
    }

    fn data_pc_reloc(size: usize) -> Option<u32> {
        match size {
            8 => (A::reloc_pc64() != A::reloc_pc32()).then(A::reloc_pc64),
            4 => Some(A::reloc_pc32()),
            2 => A::reloc_pc16(),
            1 => A::reloc_pc8(),
            _ => None,
        }
    }

    fn emit_symbol_diff(
        &mut self,
        sec_idx: usize,
        a: &str,
        b: &str,
        size: usize,
        addend: i64,
    ) -> Result<(), String> {
        /// `123b` / `7f` -- a GAS numeric local-label reference. Unlike a
        /// named symbol, this never becomes an ELF symbol table entry, so a
        /// relocation naming it can never be resolved by anything downstream
        /// (linker or otherwise). It must be folded to a constant here,
        /// which is sound because a same-object label difference is a
        /// link-time invariant once this object's own layout is final.
        fn is_numeric_label(s: &str) -> bool {
            let n = s.len();
            n >= 2
                && matches!(s.as_bytes()[n - 1], b'b' | b'f')
                && s[..n - 1].bytes().all(|c| c.is_ascii_digit())
        }

        let offset = self.sections[sec_idx].cursor();
        let a_resolved = self
            .aliases
            .get(a)
            .cloned()
            .unwrap_or_else(|| a.to_string());
        let b_resolved = self
            .aliases
            .get(b)
            .cloned()
            .unwrap_or_else(|| b.to_string());

        // A literal minuend (`5 - .`) is a PC-relative value with no symbol:
        // GAS writes a symbol-less R_*_PC32. Refused rather than emitted as
        // a relocation against a "symbol" named `5`.
        if crate::backend::asm_expr::parse_integer_expr(&a_resolved).is_ok() {
            return Err(format!(
                "`{a} - {b}`: a PC-relative value without a symbol is not supported"
            ));
        }
        // A difference that can no longer change is a number, here as in
        // an instruction operand (`fixed_difference`): written now, it
        // needs no record to be resolved later, and it is what GNU as
        // writes for a symbol that is declared an indirect function only
        // further down (see `resolve_internal_relocations`). The field
        // takes the low bytes, as the later resolution would give it.
        if let Some(value) = self.fixed_difference(&a_resolved, &b_resolved) {
            let bytes = value.wrapping_add(addend).to_le_bytes();
            let field = bytes
                .get(..size)
                .ok_or("internal: data field wider than 8 bytes")?;
            return self.sections[sec_idx].push_bytes(field);
        }
        // `.` as the minuend is THIS directive's position: a synthetic label
        // here, which relaxation keeps current (`. - .data` is the offset).
        let a_resolved = if a_resolved == "." {
            self.dot_label(sec_idx)
        } else {
            a_resolved
        };
        if b_resolved == "." {
            // `sym - .` means PC-relative. The relocation WIDTH must match
            // the data directive width (GAS: PC8/PC16/PC32/PC64): `.quad
            // sym - .` patched with a 4-byte PC32 leaves the upper half zero
            // and overflows silently past ±2 GiB (the kernel's __jump_table
            // `.quad key - .`), and a PC32 on a `.byte`/`.2byte` field
            // overwrites the bytes after it.
            let reloc_type = Self::data_pc_reloc(size).ok_or_else(|| {
                format!(
                    "cannot represent relocation type BFD_RELOC_{}_PCREL",
                    size * 8
                )
            })?;
            self.sections[sec_idx].relocations.push(ElfRelocation {
                offset,
                symbol: a_resolved,
                reloc_type,
                addend,
                diff_symbol: None,
                patch_size: size as u8,
            });
            let section = &mut self.sections[sec_idx];
            section.pad_fill(size as u64, 0)?;
        } else if is_numeric_label(&a_resolved) || is_numeric_label(&b_resolved) {
            // A numeric label on EITHER side forces the deferred/positional
            // path regardless of `size`: the `size <= 2` branch below only
            // covers byte/word diffs, but the kernel's la57 trampoline uses
            // exactly this shape at 4-byte width --
            //     .pushsection .data ; .long 770b + 1 - 760b ; .popsection
            // -- to record the offset of the immediate field inside a far
            // jump. Falling through to the final `else` would try to build
            // an ELF relocation with symbol name "770", which was never
            // written to the symbol table and can never be resolved: the
            // .long field silently stayed zero. Resolution happens later,
            // after jump relaxation and `.skip` sizing have settled the
            // final layout, exactly like the existing `size <= 2` path.
            let offset_usize = self.sections[sec_idx].cursor_usize();
            self.deferred_byte_diffs.push((
                sec_idx,
                offset_usize,
                a_resolved,
                b_resolved,
                size,
                addend,
            ));
            let section = &mut self.sections[sec_idx];
            section.pad_fill(size as u64, 0)?;
        } else if size <= 2 && A::supports_deferred_skips() {
            // For byte/short-sized diffs, defer resolution until after
            // deferred skips are inserted (skip insertion shifts offsets).
            let offset_usize = self.sections[sec_idx].cursor_usize();
            self.deferred_byte_diffs.push((
                sec_idx,
                offset_usize,
                a_resolved,
                b_resolved,
                size,
                addend,
            ));
            let section = &mut self.sections[sec_idx];
            section.pad_fill(size as u64, 0)?;
        } else {
            self.sections[sec_idx].relocations.push(ElfRelocation {
                offset,
                symbol: a_resolved,
                reloc_type: if size == 4 {
                    A::reloc_pc32()
                } else {
                    A::reloc_abs64()
                },
                addend,
                diff_symbol: Some(b_resolved),
                patch_size: size as u8,
            });
            let section = &mut self.sections[sec_idx];
            section.pad_fill(size as u64, 0)?;
        }
        Ok(())
    }

    /// Emit ULEB128/SLEB128 data values. Integer values are encoded directly;
    /// symbol differences are deferred and folded once label positions are known.
    fn emit_leb_values(&mut self, vals: &[DataValue], signed: bool) -> Result<(), String> {
        self.ensure_section()?;
        // NOBITS: `.uleb128 0` stores a zero byte (legal); any other
        // value encodes non-zero content (GAS rejects), and a symbolic
        // value cannot be proven zero here — fail closed.
        let any_nonzero = vals.iter().any(|dv| match dv {
            DataValue::Integer(v) => *v != 0,
            _ => true,
        });
        self.nobits_guard(any_nonzero)?;
        let sec_idx = self.current_section.ok_or("no active section")?;
        for val in vals {
            match val {
                DataValue::Integer(v) => {
                    // Through `push_bytes`, never straight into `data`: in a
                    // NOBITS section the (guard-proven zero) byte is a size.
                    let mut enc = Vec::with_capacity(10);
                    if signed {
                        encode_sleb128(&mut enc, *v);
                    } else {
                        encode_uleb128(&mut enc, *v as u64);
                    }
                    self.sections[sec_idx].push_bytes(&enc)?;
                }
                DataValue::SymbolDiff(a, b) => {
                    self.defer_leb_diff(sec_idx, a, b, 0, signed)?;
                }
                DataValue::SymbolDiffAddend(a, b, addend) => {
                    self.defer_leb_diff(sec_idx, a, b, *addend, signed)?;
                }
                DataValue::Expr(expr) => {
                    return Err(format!(
                        "unsupported expression {expr} in .uleb128/.sleb128"
                    ));
                }
                DataValue::Symbol(sym) | DataValue::SymbolOffset(sym, _) => {
                    return Err(format!(
                        "unsupported symbol reference {} in .uleb128/.sleb128",
                        sym
                    ));
                }
            }
        }
        Ok(())
    }

    fn defer_leb_diff(
        &mut self,
        sec_idx: usize,
        a: &str,
        b: &str,
        addend: i64,
        signed: bool,
    ) -> Result<(), String> {
        let a_resolved = self
            .aliases
            .get(a)
            .cloned()
            .unwrap_or_else(|| a.to_string());
        let b_resolved = self
            .aliases
            .get(b)
            .cloned()
            .unwrap_or_else(|| b.to_string());
        let offset = self.sections[sec_idx].cursor_usize();
        if b_resolved == "." {
            return Err("symbol minus current position in .uleb128 is unsupported".to_string());
        }
        // Forward references are fine: resolution happens after all items
        // are processed and every label position is known. Reserve the
        // maximum LEB128 width (10 bytes for u64); resolve shrinks to fit.
        let seq = self.seq;
        self.sections[sec_idx].resizable.push((offset as u64, seq));
        self.deferred_leb_diffs
            .push((sec_idx, offset, a_resolved, b_resolved, addend, signed));
        self.sections[sec_idx]
            .data
            .extend(std::iter::repeat_n(0, 10));
        Ok(())
    }

    fn encode_instruction(&mut self, instr: &Instruction) -> Result<(), String> {
        self.ensure_section()?;
        let sec_idx = self.current_section.unwrap();
        let base_offset = self.sections[sec_idx].cursor();

        // GAS `.` in an operand expression is the position of THIS
        // instruction's start (statement position). Rewrite every
        // standalone `.` into a synthetic label pinned at base_offset so
        // the whole existing label machinery handles it: branch targets
        // (`jmp .` = eb fe, `ja .+2-0x70` = 77 90 — the short form becomes
        // reachable through relaxation), immediate deltas (`mov
        // $target-., %rax` = 48 c7 c0 <imm32> — GAS folds the both-sides-
        // local difference instead of emitting a 10-byte movabs) and
        // displacement forms alike. Before this, `jmp .` emitted a
        // relocation against a literal symbol named `.` that resolved to
        // garbage, and `.+N` never folded.
        let owned;
        let instr = if instr_operands_mention_dot(instr) {
            owned = self.rewrite_dot_operands(instr, sec_idx)?;
            &owned
        } else {
            instr
        };
        // An expression that is a number already is encoded as one, and
        // any other is put in terms the encoders know
        // (`lower_operand_expressions`).
        let lowered;
        let instr = match self.lower_operand_expressions(instr)? {
            Some(with_values) => {
                lowered = with_values;
                &lowered
            }
            None => instr,
        };

        // Use the appropriate encoder based on current code mode.
        // When the i686 assembler is in .code64 mode, it delegates to
        // the x86-64 encoder for 64-bit instruction encoding.
        let encoded = if self.code_mode == 64 && A::default_code_mode() != 64 {
            A::encode_instruction_code64(instr, base_offset)
        } else if self.code_mode == 32 && A::default_code_mode() == 64 {
            A::encode_instruction_code32(instr, base_offset)
        } else if self.code_mode == 17 {
            // `.code16gcc`: like .code16, but unsuffixed call/ret take
            // 32-bit operands (GCC's -m16 calling convention). In a 64-bit
            // object as in a 32-bit one: the architecture hands real-mode
            // code to the encoder that models its operand sizes.
            A::encode_instruction_code16_gcc(instr, base_offset)
        } else if self.code_mode == 16 {
            A::encode_instruction_code16(instr, base_offset)
        } else {
            A::encode_instruction(instr, base_offset)
        };
        // An error that names no instruction gets the statement it is about.
        // Messages that already quote one (GAS's own wordings do) are kept
        // verbatim. A mnemonic no encoder has is refused in GNU as's words
        // and with the statement: what the encoders say of it among
        // themselves ("unhandled", and the operands as Rust prints them) is
        // how their fallbacks tell it from a known one, not a diagnostic.
        let result = encoded.map_err(|e| {
            if e.starts_with("unhandled ") {
                format!("no such instruction: `{}'", instr.source_text())
            } else if e.contains('`') || e.contains(instr.mnemonic.as_str()) {
                e
            } else {
                format!("{e}: `{}'", instr.source_text())
            }
        })?;
        let instr_len = result.bytes.len();
        self.sections[sec_idx].push_bytes(&result.bytes)?;

        // Register jump for relaxation if detected
        if let Some(jump_det) = result.jump {
            self.sections[sec_idx].jumps_by_target = None;
            if let Some((label, target_addend, via_plt)) = self.get_jump_target_label(instr) {
                let plt32_native = self.code_mode == 64 && A::default_code_mode() == 64;
                // `.` targets the current instruction: anchor it so the
                // relaxation engine resolves (and shrinks) the jump.
                let label = if label == "." {
                    self.dot_anchor(sec_idx, base_offset)
                } else {
                    label
                };
                if jump_det.already_short {
                    // Short-only jumps (jecxz/jcxz/loop) - already short, just need displacement patched
                    self.sections[sec_idx].jumps.push(JumpInfo {
                        offset: base_offset as usize,
                        len: instr_len,
                        long_len: instr_len,
                        target: label,
                        target_addend,
                        is_conditional: jump_det.is_conditional,
                        relaxed: true,
                        can_grow: false,
                        prefixes: usize::from(jump_det.prefixes),
                        via_plt,
                        plt32_native,
                        linker_bound: false,
                        target_at: None,
                    });
                } else if instr_len > 2 {
                    // The architecture has already identified this as a near
                    // branch. Do not re-impose x86 rel32 lengths here:
                    // `.code16` jcc/jmp are 4/3-byte rel16 instructions.
                    let seq = self.seq;
                    self.sections[sec_idx].resizable.push((base_offset, seq));
                    self.sections[sec_idx].jumps.push(JumpInfo {
                        offset: base_offset as usize,
                        len: instr_len,
                        long_len: instr_len,
                        target: label,
                        target_addend,
                        is_conditional: jump_det.is_conditional,
                        relaxed: false,
                        can_grow: false,
                        prefixes: usize::from(jump_det.prefixes),
                        via_plt,
                        plt32_native,
                        linker_bound: false,
                        target_at: None,
                    });
                }
            }
        }

        // Copy relocations
        for reloc in result.relocations {
            // `.` (either side of a diff, e.g. `movq $(xtrn - .)`) names
            // this instruction's start: anchor it, else the reference
            // escapes as an external relocation against ".".
            let symbol = if reloc.symbol == "." {
                self.dot_anchor(sec_idx, base_offset)
            } else {
                reloc.symbol
            };
            let diff_symbol = match reloc.diff_symbol {
                Some(d) if d == "." => Some(self.dot_anchor(sec_idx, base_offset)),
                other => other,
            };
            self.sections[sec_idx].relocations.push(ElfRelocation {
                offset: base_offset + reloc.offset,
                symbol,
                reloc_type: reloc.reloc_type,
                addend: reloc.addend,
                diff_symbol,
                patch_size: A::reloc_patch_size(reloc.reloc_type),
            });
        }

        Ok(())
    }

    /// The stretch of bytes `name` stands in whose sizes are final -- its
    /// section and the number of `Section::resizable` records in front of
    /// it -- and its offset. Two labels of one stretch are at a distance
    /// that can no longer change.
    ///
    /// `name` is a label or what a `.set` equates to one, and it has to be
    /// defined already. A record at the label's own offset is in front of
    /// it if it was written first (the label behind an empty padding run or
    /// an empty gap moves with it) and behind it otherwise (a label in
    /// front of the directive, or at the first byte of a branch, stays):
    /// the order is by offset, then by source position.
    ///
    /// An indirect function has no such place: what the symbol stands for
    /// is decided when the program is loaded. What has been said of the
    /// symbol so far decides, as in GNU as: a `.type ...,
    /// @gnu_indirect_function` further down comes too late to take a
    /// constant back.
    fn fixed_stretch(&self, name: &str) -> Option<((usize, usize), u64)> {
        let label = match self.label_positions.contains_key(name) {
            true => name,
            false => self.alias_label(name)?,
        };
        let &(section, offset) = self.label_positions.get(label)?;
        let seq = self.label_seq.get(label).copied()?;
        if self.is_ifunc(name) {
            return None;
        }
        Some((self.stretch_at(section, offset, seq), offset))
    }

    /// The stretch (`fixed_stretch`) a record written at `offset` of
    /// `section`, at source position `seq`, stands in.
    fn stretch_at(&self, section: usize, offset: u64, seq: u64) -> (usize, usize) {
        let in_front = self.sections[section]
            .resizable
            .partition_point(|&record| record < (offset, seq));
        (section, in_front)
    }

    /// The value of `a - b`, when it can no longer change: both labels are
    /// already defined, in one section, and nothing between them is still
    /// to be sized.
    ///
    /// This is when GNU as takes the difference for a constant on reading
    /// it (`expr.c`: both symbols defined in the same section, neither one
    /// an ifunc -- `S_FORCE_RELOC` in its lenient reading, which lets a
    /// weak or global definition through -- and `frag_offset_fixed_p`,
    /// i.e. only fixed frags between them; or one symbol minus itself). A
    /// relaxable branch, alignment or `.org` padding, a `.skip` of an
    /// expression that is no constant yet, a LEB128 or CFA advance of a
    /// label difference all end a fixed frag, and all are in
    /// `Section::resizable`. A `loop`/`jrcxz` and a `call` are fixed there
    /// and here.
    fn fixed_difference(&self, a: &str, b: &str) -> Option<i64> {
        if a == b {
            return Some(0);
        }
        let (stretch_a, offset_a) = self.fixed_stretch(a)?;
        let (stretch_b, offset_b) = self.fixed_stretch(b)?;
        // Section offsets: far below 2^63, each.
        (stretch_a == stretch_b).then(|| offset_a as i64 - offset_b as i64)
    }

    /// The value of `expr`, when it is a number already: an expression over
    /// constants and label differences that can no longer change
    /// (`fixed_difference`), the location counter among the labels.
    /// `.skip b - a`, `.skip (b - a) / 2 + 1`, `.skip SIZE - (. - start)`:
    /// GNU as reads each as a number and fills on the spot, which also
    /// keeps the labels on either side of the gap at a fixed distance.
    ///
    /// Every label is its offset in its stretch (`fixed_stretch`), so that
    /// two of one stretch cancel and nothing else does; a `.set` symbol is
    /// the value it has now.
    fn fixed_expression(&self, expr: &str) -> Option<i64> {
        use crate::backend::asm_expr::{SectionExpr, eval_section_expr};
        type Form = SectionExpr<(usize, usize)>;
        let here = self.current_section.map(|section| {
            let offset = self.sections[section].cursor();
            (self.stretch_at(section, offset, self.seq), offset)
        });
        // A name without a place is a term of its own, which only itself
        // cancels.
        let mut unplaced: Vec<String> = Vec::new();
        let mut label = |name: &str| -> Form {
            let place = match name {
                "." => here,
                _ => self.fixed_stretch(name),
            };
            match place {
                Some((stretch, offset)) => Form::at(stretch, offset as i64),
                None => {
                    let known = unplaced.iter().position(|other| other == name);
                    let index = known.unwrap_or_else(|| {
                        unplaced.push(name.to_string());
                        unplaced.len() - 1
                    });
                    Form::term((usize::MAX, index), 1)
                }
            }
        };
        let form = eval_section_expr(expr, |name| {
            if let Some(&value) = self.set_values.get(name) {
                return Ok(Form::absolute(value));
            }
            // `.set len, end - start`: captured as a sum of labels.
            match self.set_exprs.get(name) {
                Some(sum) if !self.is_nonfoldable_symbol(name) => Ok(sum
                    .terms()
                    .iter()
                    .fold(Form::absolute(sum.constant), |form, (term, scale)| {
                        form.add_scaled(label(term), *scale)
                    })),
                _ => Ok(label(name)),
            }
        })
        .ok()?;
        form.is_absolute().then_some(form.constant)
    }

    /// `instr` with every operand expression in the form the encoders take:
    /// a number where it is one already, else a symbol and a constant, a
    /// difference of two symbols, or a symbol that stands for the
    /// expression. `None` when the operands are in that form as written.
    ///
    /// The encoders reserve a 32-bit field for whatever is not a number,
    /// which the layout fills in at the end. GNU as does the same for an
    /// expression it cannot evaluate yet, but folds the one it can and then
    /// picks the encoding of the constant: `subl $(1b - pvh_start_xen),
    /// %ebp` is `83 ed 0b` in `arch/x86/platform/pvh/head.S`, not `81 ed 0b
    /// 00 00 00`. With the number in the operand every form gets it: the
    /// imm8 of an ALU instruction, `push` and `imul`, the disp8 of a memory
    /// operand, the accumulator and shift-by-one forms, and the operands
    /// that can only be numbers (`shl`, `bt`, `ret`, `pshufd`, ...).
    fn lower_operand_expressions(
        &mut self,
        instr: &Instruction,
    ) -> Result<Option<Instruction>, String> {
        let mut out: Option<Instruction> = None;
        for (i, operand) in instr.operands.iter().enumerate() {
            let lowered = match operand {
                Operand::Immediate(imm) => self.lower_immediate(imm)?.map(Operand::Immediate),
                Operand::Memory(mem) => self.lower_displacement(mem)?.map(Operand::Memory),
                Operand::Indirect(inner) => match inner.as_ref() {
                    Operand::Memory(mem) => self
                        .lower_displacement(mem)?
                        .map(|mem| Operand::Indirect(Box::new(Operand::Memory(mem)))),
                    _ => None,
                },
                _ => None,
            };
            if let Some(operand) = lowered {
                out.get_or_insert_with(|| instr.clone()).operands[i] = operand;
            }
        }
        Ok(out)
    }

    /// An immediate that is no number yet is one symbol and a constant,
    /// which the encoders relocate, or a symbol that stands for the whole
    /// expression (`expression_symbol`): a difference too, whatever the
    /// parser made of it. The encoders take a symbol in every immediate
    /// they can relocate, where they knew a difference in four places
    /// (`movl $(b - a), (%rdi)`, `push $(b - a)`, `cmpl $(ext - b), (%rdi)`
    /// were refused, and `add $(b - a), %al` got a four-byte field).
    fn lower_immediate(&mut self, imm: &ImmediateValue) -> Result<Option<ImmediateValue>, String> {
        Ok(match imm {
            // (The encoders read `_GLOBAL_OFFSET_TABLE_` off the operand:
            // it stands for a relocation type, not for a place.)
            ImmediateValue::SymbolDiff(a, b)
                if a != "_GLOBAL_OFFSET_TABLE_" && b != "_GLOBAL_OFFSET_TABLE_" =>
            {
                Some(match self.fixed_difference(a, b) {
                    Some(value) => ImmediateValue::Integer(value),
                    None => ImmediateValue::Symbol(self.expression_symbol(&format!("{a} - {b}"))?),
                })
            }
            ImmediateValue::Symbol(text) if is_operand_expression(text) => {
                Some(match self.operand_expression(text) {
                    OperandValue::Number(value) => ImmediateValue::Integer(value),
                    OperandValue::Symbol(name, 0) => ImmediateValue::Symbol(name),
                    OperandValue::Symbol(name, addend) => {
                        ImmediateValue::SymbolPlusOffset(name, addend)
                    }
                    OperandValue::Difference(..) | OperandValue::Other => {
                        ImmediateValue::Symbol(self.expression_symbol(text)?)
                    }
                })
            }
            _ => None,
        })
    }

    fn lower_displacement(&mut self, mem: &MemoryOperand) -> Result<Option<MemoryOperand>, String> {
        let displacement = match &mem.displacement {
            Displacement::SymbolDiff(a, b) => {
                self.fixed_difference(a, b).map(Displacement::Integer)
            }
            Displacement::SymbolDiffAddend(a, b, addend) => self
                .fixed_difference(a, b)
                .map(|value| Displacement::Integer(value.wrapping_add(*addend))),
            Displacement::Symbol(text) if is_operand_expression(text) => {
                Some(match self.operand_expression(text) {
                    OperandValue::Number(value) => Displacement::Integer(value),
                    OperandValue::Symbol(name, 0) => Displacement::Symbol(name),
                    OperandValue::Symbol(name, addend) => {
                        Displacement::SymbolPlusOffset(name, addend)
                    }
                    OperandValue::Difference(a, b, 0) => Displacement::SymbolDiff(a, b),
                    OperandValue::Difference(a, b, addend) => {
                        Displacement::SymbolDiffAddend(a, b, addend)
                    }
                    OperandValue::Other => {
                        // The value is a number only once the layout is
                        // final, and a number is no place `%rip` can be
                        // relative to (GNU as leaves a `PC32` against no
                        // symbol, which no linker takes in a PIE).
                        let pc_relative = mem
                            .base
                            .as_ref()
                            .is_some_and(|base| matches!(base.name.as_str(), "rip" | "eip"));
                        if pc_relative {
                            return Err(format!(
                                "displacement `{text}` is not valid with RIP-relative addressing"
                            ));
                        }
                        Displacement::Symbol(self.expression_symbol(text)?)
                    }
                })
            }
            _ => None,
        };
        Ok(displacement.map(|displacement| MemoryOperand {
            displacement,
            ..mem.clone()
        }))
    }

    /// What the operand expression `text` comes to as the instruction is
    /// read.
    fn operand_expression(&self, text: &str) -> OperandValue {
        if let Some(value) = self.fixed_expression(text) {
            return OperandValue::Number(value);
        }
        let captured = crate::backend::asm_expr::eval_section_expr(text, |name| {
            Ok(self.capture_set_operand(name, 0))
        });
        match captured.as_ref().map(|sum| (sum.constant, sum.terms())) {
            Ok((constant, [])) => OperandValue::Number(constant),
            Ok((constant, [(name, 1)])) => OperandValue::Symbol(name.clone(), constant),
            Ok((constant, [(a, 1), (b, -1)] | [(b, -1), (a, 1)])) => {
                OperandValue::Difference(a.clone(), b.clone(), constant)
            }
            // More symbols than a relocation holds, or an operator that
            // needs their values.
            _ => OperandValue::Other,
        }
    }

    /// A symbol that stands for the operand expression `text`, as `.set`
    /// would define it here: resolved when the layout is final
    /// (`publish_final_set`), and never written to the symbol table.
    fn expression_symbol(&mut self, text: &str) -> Result<String, String> {
        let name = format!("{EXPRESSION_SYMBOL}{}", self.expression_symbols.len());
        self.expression_symbols.push(text.to_string());
        self.define_set_value(&name, text)?;
        Ok(name)
    }

    /// What to call the `.set` symbol `alias` in a diagnostic: the operand
    /// expression it stands for, if it is one of `expression_symbol`'s.
    fn set_symbol_spelling<'a>(&'a self, alias: &'a str) -> &'a str {
        alias
            .strip_prefix(EXPRESSION_SYMBOL)
            .and_then(|number| number.parse::<usize>().ok())
            .and_then(|number| self.expression_symbols.get(number))
            .map_or(alias, String::as_str)
    }

    /// Rewrite every standalone `.` in an instruction's operand expressions
    /// to a synthetic `.Ldotpos_{sec}_{off}` label placed at the CURRENT
    /// section offset (the instruction's own start). Returns the rewritten
    /// instruction (operands cloned; mnemonic/prefixes/hints preserved).
    fn rewrite_dot_operands(
        &mut self,
        instr: &Instruction,
        sec_idx: usize,
    ) -> Result<Instruction, String> {
        let mut out = instr.clone();
        let sub = |w: &mut Self, s: &mut String| -> Result<(), String> {
            if s.contains('.') {
                if let Some((_, rewritten)) = w.substitute_dot(s) {
                    *s = rewritten;
                }
            }
            Ok(())
        };
        for op in &mut out.operands {
            match op {
                Operand::Label(s) => sub(self, s)?,
                Operand::Indirect(inner) => {
                    if let Operand::Label(s) = inner.as_mut() {
                        sub(self, s)?;
                    }
                }
                Operand::Immediate(imm) => match imm {
                    ImmediateValue::Symbol(s)
                    | ImmediateValue::SymbolPlusOffset(s, _)
                    | ImmediateValue::SymbolMod(s, _) => sub(self, s)?,
                    ImmediateValue::SymbolDiff(a, b) => {
                        sub(self, a)?;
                        sub(self, b)?;
                    }
                    ImmediateValue::Integer(_) => {}
                },
                Operand::Memory(mem) => match &mut mem.displacement {
                    Displacement::Symbol(s)
                    | Displacement::SymbolPlusOffset(s, _)
                    | Displacement::SymbolAddend(s, _)
                    | Displacement::SymbolMod(s, _)
                    | Displacement::SymbolModAddend(s, _, _) => sub(self, s)?,
                    Displacement::SymbolDiff(a, b) | Displacement::SymbolDiffAddend(a, b, _) => {
                        sub(self, a)?;
                        sub(self, b)?;
                    }
                    Displacement::Integer(_) | Displacement::None => {}
                },
                Operand::Register(_) => {}
            }
        }
        let _ = sec_idx; // substitute_dot uses the CURRENT section already
        Ok(out)
    }

    // Post-encode safety net under `rewrite_dot_operands`: the pre-encode
    // rewrite handles every gated spelling, so these anchors only fire if
    // a `.` ever survives to the encoder -- turning a silent external
    // relocation against "." into the correct local anchor. Cheap (one
    // string compare per reloc/jump), so it stays as anti-miscompile
    // defense even though it is unreachable today.
    /// Anchor `.` (the location counter) for the instruction starting at
    /// `base_offset`: place (idempotently -- one instruction anchors once)
    /// and return the synthetic label naming it.
    ///
    /// In instruction operands `.` is the CURRENT instruction's start
    /// (GAS). The encoder records `.`-rooted references with symbol "."
    /// and any `+/-N` folded into the addend, but "." is not a label, so
    /// the raw spelling used to fall through to an external relocation
    /// against a symbol literally named "." (`jrcxz .` grew a bogus
    /// R_X86_64_64 on its disp8, `call .` a PLT32). The synthetic label
    /// rides `shift_after` like any label, so relaxation and dispersed
    /// `.`-arithmetic (`ja .+0x10` shrinking to short) stay correct, and
    /// it never reaches the symbol table (`place_label` does not intern).
    fn dot_anchor(&mut self, sec_idx: usize, base_offset: u64) -> String {
        let name = format!(".Linsndot_{sec_idx}_{base_offset}");
        self.place_label(&name, sec_idx, base_offset);
        name
    }

    /// The symbol a `jmp`/`jcc`/`loop` names, the constant added to it, and
    /// whether it was written `sym@PLT`.
    fn get_jump_target_label(&self, instr: &Instruction) -> Option<(String, i64, bool)> {
        // Same normalization as the encoder and the arch jump detectors:
        // GAS is case-insensitive and accepts `.s` on any mnemonic, so
        // `JMP` and `jmp.s` must register for relaxation exactly like `jmp`.
        let mnem_lower = instr.mnemonic.to_ascii_lowercase();
        let mnem: &str = mnem_lower.strip_suffix(".s").unwrap_or(&mnem_lower);
        let is_jump =
            mnem == "jmp" || mnem.starts_with("loop") || (mnem.starts_with('j') && mnem.len() >= 2);
        if !is_jump || instr.operands.len() != 1 {
            return None;
        }
        let Operand::Label(label) = &instr.operands[0] else {
            return None;
        };

        // The parser deliberately leaves bare control-flow operands
        // context-neutral.  Split the same symbol-plus-constant grammar used
        // by relocation emission here: a short-only loop/jecxz branch to a
        // LOCAL label is patched by the relaxation engine directly, but one
        // to an EXTERNAL symbol is emitted as a real PC8 relocation (by the
        // encoder on x86-64, by `patch_short_jumps` where the encoder
        // records none), and both consumers need the base symbol and the
        // constant separately.  Applying the addend exactly once avoids
        // looking up a non-existent literal label named `.Ltarget+1`.
        //
        // `sym@PLT` names `sym`: the suffix asks for the relocation type and
        // decides who resolves a global target (`jump_resolves_in_section`).
        // Kept as the label, it named a symbol that does not exist, so GAS's
        // two-byte `jmp local@PLT` stayed five bytes long.
        let bare = crate::backend::x86::assembler::encoder::strip_plt_suffix(label);
        let via_plt = bare.len() != label.len();
        if let Some((base, addend)) =
            crate::backend::x86::assembler::parser::split_relocation_symbol_addend(bare)
        {
            Some((base.to_string(), addend, via_plt))
        } else {
            Some((bare.to_string(), 0, via_plt))
        }
    }

    // ─── Layout edits ─────────────────────────────────────────────────

    /// Define (or redefine) label `name` at `offset` in `sec_idx`, stamped
    /// with the current source position for `shift_after`.
    /// `name` is already defined by a label or reserved by a pending
    /// `.lcomm` / `.local`+`.comm` allocation.
    fn is_allocated_here(&self, name: &str) -> bool {
        self.label_positions.contains_key(name)
            || self.local_commons.iter().any(|(n, _, _)| n == name)
    }

    /// Lay out the `.lcomm` / `.local`+`.comm` allocations at the end of
    /// `.bss` (GAS's subsection 1), through the ordinary item path so the
    /// alignment, NOBITS size-only growth and symbol creation are the ones
    /// every other `.bss` object gets.  Each becomes an OBJECT of its size
    /// unless the source said otherwise with `.type`/`.size`.
    fn allocate_local_commons(&mut self) -> Result<(), String> {
        let commons = std::mem::take(&mut self.local_commons);
        if commons.is_empty() {
            return Ok(());
        }
        let (saved_current, saved_previous) = (self.current_section, self.previous_section);
        self.process_item(&AsmItem::Section(SectionDirective {
            name: ".bss".to_string(),
            flags: None,
            section_type: None,
            extra: None,
            comdat_group: None,
        }))?;
        for (name, size, align) in commons {
            let zeros = usize::try_from(size)
                .map_err(|_| format!("{name}: size {size} exceeds the host address space"))?;
            for item in [
                AsmItem::Align {
                    align: u64::from(align),
                    fill: None,
                    max_skip: None,
                },
                AsmItem::Label(name.clone()),
                AsmItem::Zero(zeros),
            ] {
                self.seq += 1;
                self.process_item(&item)?;
            }
            self.pending_types
                .entry(name.clone())
                .or_insert(SymbolKind::Object);
            self.pending_sizes
                .entry(name)
                .or_insert(SizeExpr::Constant(size));
        }
        self.current_section = saved_current;
        self.previous_section = saved_previous;
        Ok(())
    }

    fn place_label(&mut self, name: &str, sec_idx: usize, offset: u64) {
        self.label_positions
            .insert(name.to_string(), (sec_idx, offset));
        self.label_seq.insert(name.to_string(), self.seq);
    }

    /// Apply `f` to the offset of every record that locates something in
    /// section `sec_idx`.
    ///
    /// This is the one list of offset-bearing records; every edit of a
    /// section's bytes after emission (relaxation, alignment padding,
    /// deferred `.skip` fill, LEB128 and CFA-advance sizing) goes through
    /// it. Keeping a hand-written copy of the list per edit let them drift
    /// apart: scaled differences never moved, so `.long (b-a)*2` behind a
    /// relaxed jump was written at its pre-relaxation offset, over the data
    /// that followed it.
    ///
    /// `f` receives the offset and, for zero-width records (labels,
    /// alignment/org markers, deferred skips), their source position;
    /// byte-bearing records (relocations, jumps, deferred data fields) get
    /// `None`.
    ///
    /// `tied` says at which offsets `f` reads that source position: the
    /// ones an edit is anchored at, where a zero-width record can sit on
    /// either side of it. Everywhere else a label is moved without looking
    /// its position up -- a second map lookup by name per label per edit,
    /// and relaxation edits a large section thousands of times.
    fn remap_offsets(
        &mut self,
        sec_idx: usize,
        tied: impl Fn(u64) -> bool,
        f: impl Fn(u64, Option<u64>) -> u64,
    ) {
        for (name, pos) in self.label_positions.iter_mut() {
            if pos.0 == sec_idx {
                let seq = if tied(pos.1) {
                    self.label_seq.get(name).copied().unwrap_or(0)
                } else {
                    0
                };
                pos.1 = f(pos.1, Some(seq));
            }
        }
        for (num, positions) in self.numeric_label_positions.iter_mut() {
            let seqs = self.numeric_label_seq.get(num);
            for (i, pos) in positions.iter_mut().enumerate() {
                if pos.0 == sec_idx {
                    let seq = seqs.and_then(|v| v.get(i)).copied().unwrap_or(0);
                    pos.1 = f(pos.1, Some(seq));
                }
            }
        }
        for location in self.debug_line_locations.iter_mut() {
            if location.section_index == sec_idx {
                location.offset = f(location.offset, Some(location.sequence));
            }
        }
        let map = |off: usize, seq: Option<u64>| f(off as u64, seq) as usize;
        let sec = &mut self.sections[sec_idx];
        for reloc in sec.relocations.iter_mut() {
            reloc.offset = f(reloc.offset, None);
        }
        for jump in sec.jumps.iter_mut() {
            jump.offset = map(jump.offset, None);
            if let Some((offset, seq)) = &mut jump.target_at {
                *offset = f(*offset, Some(*seq));
            }
        }
        for marker in sec.align_markers.iter_mut() {
            marker.offset = map(marker.offset, Some(marker.seq));
        }
        for skip in self.deferred_skips.iter_mut() {
            if skip.sec_idx == sec_idx {
                skip.offset = map(skip.offset, Some(skip.seq));
            }
        }
        for (bsec, boff, ..) in self.deferred_byte_diffs.iter_mut() {
            if *bsec == sec_idx {
                *boff = map(*boff, None);
            }
        }
        for (lsec, loff, ..) in self.deferred_leb_diffs.iter_mut() {
            if *lsec == sec_idx {
                *loff = map(*loff, None);
            }
        }
        for d in self.deferred_data_exprs.iter_mut() {
            if d.sec_idx == sec_idx {
                d.offset = map(d.offset, None);
            }
        }
        for a in self.deferred_cfa_advances.iter_mut() {
            if a.sec_idx == sec_idx {
                a.offset = map(a.offset, None);
            }
        }
    }

    /// Move everything in `sec_idx` that lies after an insertion
    /// (`delta > 0`) or removal (`delta < 0`) at offset `at`.
    ///
    /// Byte-bearing records at or beyond `at` start at or after the edit
    /// and always move. A zero-width record can sit exactly at `at` on
    /// either side of it: `tie_seq` is the source position of the edited
    /// item (an alignment directive, a `.skip`), and such a record moves
    /// only when it came later in the source. A label written just before
    /// `.p2align` stays in front of the padding however much padding
    /// relaxation later makes necessary -- `.size f, .-f` and `end - start`
    /// measurements otherwise absorbed the next function's alignment.
    /// `None` for edits inside a byte-bearing item (a jump, a LEB128 field),
    /// where nothing zero-width can tie.
    fn shift_after(&mut self, sec_idx: usize, at: usize, delta: i64, tie_seq: Option<u64>) {
        if delta == 0 {
            return;
        }
        let at = at as u64;
        self.remap_offsets(
            sec_idx,
            |off| off == at,
            |off, seq| {
                let after = off > at
                    || (off == at
                        && match (seq, tie_seq) {
                            (Some(s), Some(t)) => s > t,
                            _ => true,
                        });
                if after {
                    off.wrapping_add_signed(delta)
                } else {
                    off
                }
            },
        );
    }

    // ─── Deferred skip resolution (x86-64 and i686) ──────────────────

    /// Give every deferred `.skip` the size its expression has in the
    /// current layout. Returns the section of the last gap that changed,
    /// `None` when every gap already had its size.
    ///
    /// One sweep in source order, each resize in force for the expressions
    /// behind it: the padding of a nested ALTERNATIVE measures the code
    /// *and the padding* of the one inside it (`741b-740b` spans the inner
    /// `.skip`). Sizing every expression against the layout the sweep
    /// started from padded the kernel's ALTERNATIVE_2 twice --
    /// `__switch_to_asm` came out 13 bytes of NOPs longer than GNU as's,
    /// and `.skip (b - a) * 2` behind another deferred `.skip` took the gap
    /// between `a` and `b` for empty.
    ///
    /// A gap is resized at its END, under `shift_after`'s tie rule: an
    /// empty gap shares its offset with the labels on both sides of the
    /// directive and with any other empty gap there, and source order says
    /// which of them the fill bytes precede. Two gaps at one offset
    /// therefore fill in source order whichever grows first.
    ///
    /// The resizes are not written one by one. Each used to be a rebuild
    /// of the section's tail and a move of every record of the section
    /// (`shift_after`), which made a sweep gaps x records: 16,000 gaps
    /// (8000 nested ALTERNATIVEs) took 9.6 s where GNU as takes 0.44 s.
    /// They are queued per section instead (`skip_edits`), every label an
    /// expression names is read through the queue (`label_in_sweep`), which
    /// gives the offset it has once the queued gaps are written, and one
    /// rebuild and one move per section apply them at the end of the
    /// sweep -- the batching `fixup_alignment_markers_behind` uses for
    /// padding, under the same tie rule.
    ///
    /// A negative size is no gap, as in GNU as (which says so in a
    /// warning).
    fn size_deferred_skips(&mut self) -> Result<Option<usize>, String> {
        let swept = self.sweep_deferred_skips();
        // Written whatever the sweep's outcome, so that no label is read
        // through a stale queue afterwards.
        for (sec_idx, mut queue) in std::mem::take(&mut self.skip_edits) {
            self.flush_padding_edits(sec_idx, &mut queue);
        }
        self.label_positions.remove(".");
        swept
    }

    /// `size_deferred_skips`' sweep; leaves the resizes in `skip_edits`.
    fn sweep_deferred_skips(&mut self) -> Result<Option<usize>, String> {
        let mut resized = None;
        for i in 0..self.deferred_skips.len() {
            let (sec_idx, offset, old, seq) = {
                let skip = &self.deferred_skips[i];
                (skip.sec_idx, skip.offset, skip.size, skip.seq)
            };
            // "." is the directive's own position (`0b + 16 - .`), behind
            // the gaps resized so far, and numeric references the renaming
            // pass left alone (`0b`, `1f`) resolve from there.
            let here = match self.skip_edits.get(&sec_idx) {
                Some(queue) => queue.map(offset as u64, Some(seq)),
                None => offset as u64,
            };
            self.label_positions
                .insert(".".to_string(), (sec_idx, here));
            let expr =
                self.resolve_numeric_labels_in_expr(&self.deferred_skips[i].expr, here, sec_idx);
            let value = self.evaluate_expr(&expr)?;
            let new = usize::try_from(value).unwrap_or(0);
            if new == old {
                continue;
            }
            self.resize_deferred_skip(i, new)?;
            self.deferred_skips[i].size = new;
            resized = Some(sec_idx);
        }
        Ok(resized)
    }

    /// Give the gap of deferred skip `i` the size `new`: queued for the
    /// end of the sweep, or on the spot where the bytes are a size only
    /// (NOBITS) and in the tests' sequential reference.
    fn resize_deferred_skip(&mut self, i: usize, new: usize) -> Result<(), String> {
        let (sec_idx, offset, old, fill, seq) = {
            let skip = &self.deferred_skips[i];
            (skip.sec_idx, skip.offset, skip.size, skip.fill, skip.seq)
        };
        #[cfg(test)]
        let on_the_spot = SEQUENTIAL_EDITS.get();
        #[cfg(not(test))]
        let on_the_spot = false;
        if on_the_spot || self.sections[sec_idx].section_type == SHT_NOBITS {
            self.sections[sec_idx].resize_fill_run(offset, old, new, fill)?;
            self.shift_after(sec_idx, offset + old, new as i64 - old as i64, Some(seq));
            return Ok(());
        }
        // `Section::resize_fill_run`'s refusals: the size is computed from
        // the layout and can be anything (`.skip (b - a) << 30`).
        if new > old && new > crate::backend::elf::MAX_DIRECTIVE_FILL {
            return Err(format!(
                ".skip: {new} bytes exceed the {}-byte directive limit",
                crate::backend::elf::MAX_DIRECTIVE_FILL
            ));
        }
        let bytes = fill_run(new, fill, &self.sections[sec_idx].name)?;
        let mut edit = PadEdit {
            start: offset,
            old_len: old,
            bytes,
            at: (offset + old) as u64,
            seq,
        };
        // Gaps come in source order, which is the order of their offsets
        // unless the section was written out of order; the queue's map
        // needs the latter. Write what is queued first, then: this gap's
        // offset is current after that.
        if self
            .skip_edits
            .get(&sec_idx)
            .is_some_and(|queue| !queue.accepts(&edit))
        {
            let mut queue = self.skip_edits.remove(&sec_idx).unwrap_or_default();
            self.flush_padding_edits(sec_idx, &mut queue);
            let offset = self.deferred_skips[i].offset;
            (edit.start, edit.at) = (offset, (offset + old) as u64);
        }
        self.skip_edits.entry(sec_idx).or_default().push(edit);
        Ok(())
    }

    /// Where `name` stands once the gaps a `.skip` sizing sweep has resized
    /// so far are written: the offset an expression of the sweep is to
    /// read. Outside a sweep, simply where it stands.
    fn label_in_sweep(&self, name: &str) -> Option<(usize, u64)> {
        let &(sec, off) = self.label_positions.get(name)?;
        match self.skip_edits.get(&sec) {
            // "." was put in at its position in the sweep.
            Some(queue) if name != "." => {
                let seq = if queue.ties_at(off) {
                    self.label_seq.get(name).copied().unwrap_or(0)
                } else {
                    0
                };
                Some((sec, queue.map(off, Some(seq))))
            }
            _ => Some((sec, off)),
        }
    }

    /// Tell the jumps the layout resolves from the ones it leaves to the
    /// linker, now that every directive has been read.
    ///
    /// A jump was registered when its instruction was assembled, and its
    /// target was then whatever the source had said so far. Relaxation used
    /// to take every label of the jump's section for its own, so
    ///
    /// ```text
    ///         .weak   hook
    ///         jmp     hook            # eb 00: bound to this definition
    /// hook:   ret
    /// ```
    ///
    /// could not be overridden by a strong `hook` at link time, a jump to
    /// an ifunc went to its resolver, and a `.weak`/`.globl` written after
    /// the label was not seen at all. GAS decides when it lays the section
    /// out (`md_estimate_size_before_relax`), from the symbol's final
    /// attributes; so does this, by the same rules:
    ///
    /// * `jmp`/`jcc`: `jump_resolves_in_section`;
    /// * `loop`/`jrcxz`, which have no near form to fall back on: only a
    ///   local definition, like any other PC-relative field
    ///   (`is_local_symbol`); the rest get a `PC8` relocation;
    /// * a `.set` alias is bound by the same rules, read for the alias, at
    ///   the place of its label (`alias_label`).
    ///
    /// A near jump that is the linker's keeps the relocation it was
    /// assembled with, under the type GAS gives it: `PLT32` when written
    /// `sym@PLT`, or in 64-bit code when the target is undefined, weak or
    /// global and has no offset; else `PC32` (a `PLT32` plus an offset
    /// would name a place inside a PLT entry).
    fn bind_jumps(&mut self) {
        for sec_idx in 0..self.sections.len() {
            let mut bound = Vec::new();
            let mut renamed: Vec<(usize, String)> = Vec::new();
            let mut located: Vec<(usize, (u64, u64))> = Vec::new();
            let mut retype: FxHashMap<u64, u32> = FxHashMap::default();
            for (j, jump) in self.sections[sec_idx].jumps.iter().enumerate() {
                // An alias is bound by its own attributes, at the place of
                // the label it stands at.
                let alias = self.alias_label(&jump.target);
                let at = self.locate_jump_target(
                    alias.unwrap_or(&jump.target),
                    jump.offset as u64,
                    sec_idx,
                );
                let short_only = jump.is_short_only();
                let ours = at.is_some()
                    && if short_only {
                        self.is_local_symbol(&jump.target)
                    } else {
                        self.jump_resolves_in_section(&jump.target, jump.via_plt)
                    };
                if let (true, Some(at)) = (ours, at) {
                    if let Some(label) = alias {
                        renamed.push((j, label.to_string()));
                    }
                    located.push((j, at));
                    continue;
                }
                bound.push(j);
                if !short_only {
                    let plt32 = jump.via_plt
                        || (jump.plt32_native
                            && jump.target_addend == 0
                            && self.branch_wants_plt32(&jump.target));
                    retype.insert(
                        jump.field_offset(),
                        if plt32 {
                            A::reloc_plt32()
                        } else {
                            A::reloc_pc32()
                        },
                    );
                }
            }
            let section = &mut self.sections[sec_idx];
            for jump in &mut section.jumps {
                (jump.linker_bound, jump.target_at) = (false, None);
            }
            for j in bound {
                section.jumps[j].linker_bound = true;
            }
            if !renamed.is_empty() {
                section.jumps_by_target = None;
            }
            for (j, label) in renamed {
                section.jumps[j].target = label;
            }
            for (j, at) in located {
                section.jumps[j].target_at = Some(at);
            }
            if retype.is_empty() {
                continue;
            }
            // A rel16 field (`.code16`) keeps its `PC16`.
            let (pc32, plt32) = (A::reloc_pc32(), A::reloc_plt32());
            for reloc in &mut section.relocations {
                if reloc.reloc_type == pc32 || reloc.reloc_type == plt32 {
                    if let Some(&ty) = retype.get(&reloc.offset) {
                        reloc.reloc_type = ty;
                    }
                }
            }
        }
    }

    /// Settle the layout: the jumps relaxed, the alignment padding fitted
    /// and every deferred `.skip` sized, each against the others' final
    /// state.
    ///
    /// The three depend on one another. A `.skip` measures code that
    /// relaxation resizes; its fill moves alignment boundaries and pushes
    /// branch targets out of reach; and another `.skip` may measure it.
    /// GNU as relaxes all of them in one loop (`relax_segment`: `rs_space`
    /// beside the branch and alignment frags) from the smallest state --
    /// branches short, gaps empty -- until a pass changes nothing. Here:
    ///
    ///  1. every relaxable branch takes the shortest encoding that reaches
    ///     while no gap exists yet (retpoline.S FILL_RETURN_BUFFER: the
    ///     padded region holds a `jmp`, and sizing against its long form
    ///     over-pads; objtool: "weirdly overlapping alternative!
    ///     33 != 35");
    ///  2. the gaps are sized against that layout;
    ///  3. alignment is re-fitted and the branches are relaxed again, the
    ///     first time from their short forms once more: the fill pushed
    ///     some targets out of reach (sev.o: a `jmp` across two paddings
    ///     whose displacement was patched before they existed landed
    ///     inside an instruction; objtool: "can't find jump dest
    ///     instruction"), and it can bring one back into reach by taking
    ///     the place of alignment padding. From then on branches only
    ///     grow, as in GNU as: a size that depends on a branch which
    ///     depends on that size (a 130-byte replacement for a `jmp` over
    ///     its own padding) would otherwise alternate for ever;
    ///  4. back to 2 until no gap changes. The pass that changes none has
    ///     read every expression against the layout the object is written
    ///     from.
    ///
    /// Steps 1 to 3 once were the whole procedure, which is right when no
    /// gap depends on another gap or on a branch that step 3 resizes. When
    /// one does, its size described a layout that no longer existed: the
    /// outer padding of the kernel's ALTERNATIVE_2 measured the inner one
    /// as empty and padded a second time.
    ///
    /// Each further round is caused by a gap that changed. A layout that
    /// only grows settles within one round per gap for each branch that
    /// grows, and one whose gaps measure alignment padding can overshoot a
    /// few times before it does. One that never settles
    /// (`0: .skip 5 - (1f - 0b); 1:`) is refused, in GNU as's words and by
    /// GNU as's rule -- the square of the number of things that can change
    /// size -- instead of being written half-sized.
    fn settle_layout(&mut self) -> Result<(), String> {
        self.bind_jumps();
        self.relax_jumps(Relax::FromShortest)?;
        self.fit_alignment()?;
        let resizable = self.deferred_skips.len()
            + self
                .sections
                .iter()
                .map(|s| s.jumps.len() + s.align_markers.len())
                .sum::<usize>()
            + 2;
        let mut rounds_left = resizable.saturating_mul(resizable);
        let mut relax = Relax::FromShortest;
        loop {
            let resized = if A::supports_deferred_skips() {
                self.size_deferred_skips()?
            } else {
                None
            };
            match resized {
                None if relax == Relax::GrowOnly => return Ok(()),
                Some(sec_idx) if rounds_left == 0 => {
                    return Err(format!(
                        "Infinite loop encountered whilst attempting to compute the \
                         addresses of symbols in section {}",
                        self.sections[sec_idx].name
                    ));
                }
                Some(_) => rounds_left -= 1,
                // No gap, or none that needs a byte: the second relaxation
                // still runs.
                None => {}
            }
            // Relaxation is the last to touch a section. Its final pass
            // reads the layout it then patches the short displacements
            // from, and a padding sweep after it can move a label without
            // moving the branch that names it: a tight-loop marker decides
            // from a span that holds the padding of the markers behind it,
            // which the same sweep re-pads only afterwards, so one more
            // sweep is not always the identity. With a `.p2align 4` in a
            // tight loop of 50 bytes the marker was accepted and rejected
            // in turn, and the sweep that used to follow this call took
            // the header's padding away after `jmp` and `je` had been
            // patched across it.
            self.fit_alignment()?;
            self.relax_jumps(relax)?;
            relax = Relax::GrowOnly;
        }
    }

    /// Re-pad the alignment markers of every section against the current
    /// layout -- every section, not only the ones relaxation visits: it
    /// keeps the markers of a section current only while it resizes that
    /// section's branches (`.eh_frame` has none), and a gap moves markers
    /// wherever it is.
    fn fit_alignment(&mut self) -> Result<(), String> {
        for sec_idx in 0..self.sections.len() {
            self.fixup_alignment_markers(sec_idx)?;
        }
        Ok(())
    }

    /// Give every deferred CFA advance its smallest encoding.
    ///
    /// The operands are code labels, whose positions are final once
    /// relaxation, alignment and `.skip` sizing are done; resizing the
    /// section that holds the advances (`.eh_frame`, which contains no code
    /// the operands could live in) cannot move them. So each advance is
    /// sized exactly once, like GNU as's relaxed `rs_cfa` fragments, instead
    /// of always taking `DW_CFA_advance_loc4`, which made lccc's `.eh_frame`
    /// 69% larger than GNU as's for the same input (sqlite shell.c: 42160
    /// vs 24944 bytes).
    ///
    /// All advances of one section are rewritten in a single sweep and the
    /// section's records are remapped through the resulting shift table, so
    /// the cost stays linear in the number of advances; the section's
    /// alignment padding (the `DW_CFA_nop` fill ending each CIE/FDE) is then
    /// recomputed, and the FDE lengths -- label differences resolved later
    /// -- follow.
    fn resolve_cfa_advances(&mut self) -> Result<(), String> {
        let mut advances = std::mem::take(&mut self.deferred_cfa_advances);
        advances.sort_by_key(|a| (a.sec_idx, a.offset));
        let mut rest = advances.as_slice();
        while let Some(first) = rest.first() {
            let sec_idx = first.sec_idx;
            let n = rest.iter().take_while(|a| a.sec_idx == sec_idx).count();
            let (group, tail) = rest.split_at(n);
            rest = tail;

            let mut encoded: Vec<(usize, Vec<u8>)> = Vec::with_capacity(group.len());
            for a in group {
                let pos = |name: &str| {
                    self.label_positions
                        .get(name)
                        .copied()
                        .ok_or_else(|| format!("undefined label in CFA advance: {}", name))
                };
                let (from_sec, from_off) = pos(&a.from)?;
                let (to_sec, to_off) = pos(&a.to)?;
                if from_sec != to_sec || from_sec == sec_idx {
                    return Err(format!(
                        "internal: CFA advance {} - {} does not measure one code section",
                        a.to, a.from
                    ));
                }
                let delta = to_off.checked_sub(from_off).ok_or_else(|| {
                    format!("CFA advance goes backwards: {} precedes {}", a.to, a.from)
                })?;
                encoded.push((a.offset, encode_cfa_advance(delta)?));
            }

            // Rebuild the section, recording for each placeholder its old
            // end and the bytes removed up to there.
            let old = std::mem::take(&mut self.sections[sec_idx].data);
            let mut data = Vec::with_capacity(old.len());
            let mut shifts: Vec<(u64, u64)> = Vec::with_capacity(encoded.len());
            let (mut cursor, mut removed) = (0usize, 0u64);
            for (offset, bytes) in &encoded {
                data.extend_from_slice(&old[cursor..*offset]);
                data.extend_from_slice(bytes);
                cursor = offset + CFA_ADVANCE_MAX;
                removed += (CFA_ADVANCE_MAX - bytes.len()) as u64;
                shifts.push((cursor as u64, removed));
            }
            data.extend_from_slice(&old[cursor..]);
            self.sections[sec_idx].data = data;
            // Nothing points into a placeholder: a record at or after a
            // placeholder's end moves back by everything removed up to it.
            self.remap_offsets(
                sec_idx,
                |_| false,
                |off, _| match shifts.partition_point(|&(end, _)| end <= off) {
                    0 => off,
                    k => off - shifts[k - 1].1,
                },
            );
            self.fixup_alignment_markers(sec_idx)?;
        }
        Ok(())
    }

    fn resolve_deferred_byte_diffs(&mut self) -> Result<(), String> {
        // Fold deferred LEB128 diffs once label positions are known.
        // Resolve from the END of each section backwards so shrinking the
        // 10-byte placeholder does not invalidate earlier offsets.
        let mut leb_diffs = std::mem::take(&mut self.deferred_leb_diffs);
        leb_diffs.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        for (sec_idx, offset, sym_a, sym_b, addend, signed) in &leb_diffs {
            let pos_a = self
                .label_positions
                .get(sym_a)
                .ok_or_else(|| format!("undefined label in .uleb128 diff: {}", sym_a))?;
            let pos_b = self
                .label_positions
                .get(sym_b)
                .ok_or_else(|| format!("undefined label in .uleb128 diff: {}", sym_b))?;
            let diff = (pos_a.1 as i64) - (pos_b.1 as i64) + addend;
            let mut encoded: Vec<u8> = Vec::new();
            if *signed {
                encode_sleb128(&mut encoded, diff);
            } else {
                encode_uleb128(&mut encoded, diff as u64);
            }
            const PLACE: usize = 10;
            if *offset + PLACE > self.sections[*sec_idx].cursor_usize() {
                return Err("internal: .uleb128 diff placeholder overflow".to_string());
            }
            self.sections[*sec_idx]
                .data
                .splice(*offset..*offset + PLACE, encoded.iter().copied());
            let delta = PLACE - encoded.len();
            // The placeholder's tail is gone: whatever followed it moves.
            self.shift_after(*sec_idx, *offset + encoded.len(), -(delta as i64), None);
        }
        // Shrinking only removed bytes, so every short jump across a
        // placeholder still reaches its target; its disp8 must follow.
        let mut shrunk: Vec<usize> = leb_diffs.iter().map(|d| d.0).collect();
        shrunk.dedup();
        for sec_idx in shrunk {
            if !self.sections[sec_idx].jumps.is_empty() {
                self.patch_short_jumps(sec_idx)?;
            }
        }
        // Taken only now: the placeholder shrinking above moves them.
        let diffs = std::mem::take(&mut self.deferred_byte_diffs);
        for (sec_idx, offset, sym_a, sym_b, size, addend) in &diffs {
            // NUMERIC labels (`770b`, `1f`) must go through the direction-
            // aware resolver: `label_positions` only holds NAMED labels, and
            // a numeric one is ambiguous without a reference point (the same
            // digits can be reused many times in one file). A plain lookup
            // failed outright on
            //     .word 770b + 1 - 760b
            // -- the shape the kernel's la57 trampoline uses to locate the
            // immediate field inside a far jump ("undefined label in .byte
            // diff: 770b"). `resolve_numeric_label` handles the common,
            // same-section case; the loop below is the fallback for a
            // numeric label defined in a DIFFERENT section than the one
            // holding the diff directive itself -- `.pushsection .data`
            // puts the `.word` in `.data` while `770b`/`760b` stay back in
            // `.text`. There is no positional reference to compare against
            // across sections, so this prefers the LAST definition for a
            // `b`-suffixed reference and the FIRST for an `f`-suffixed one,
            // on the assumption (true for every kernel shape seen so far)
            // that a `.pushsection` data block referencing back into `.text`
            // is emitted lexically after the code it describes.
            let resolve = |me: &Self, sym: &String| -> Option<(usize, u64)> {
                // `.` is the location counter at THIS directive (GAS
                // data-directive semantics; the SymbolDiffScaled path
                // materializes the same anchor as a synthetic .Ldot label).
                // The compressed boot's IDT limit uses it:
                // `.word . - boot32_idt - 1`.
                if sym == "." {
                    return Some((*sec_idx, *offset as u64));
                }
                if let Some(p) = me.label_positions.get(sym).copied() {
                    return Some(p);
                }
                if let Some(p) = me.resolve_numeric_label(sym, *offset as u64, *sec_idx) {
                    return Some(p);
                }
                let len = sym.len();
                if len >= 2 {
                    let suffix = sym.as_bytes()[len - 1];
                    let num = &sym[..len - 1];
                    if (suffix == b'b' || suffix == b'f') && num.bytes().all(|c| c.is_ascii_digit())
                    {
                        if let Some(list) = me.numeric_label_positions.get(num) {
                            return if suffix == b'b' {
                                list.iter().copied().max_by_key(|&(_, off)| off)
                            } else {
                                list.iter().copied().min_by_key(|&(_, off)| off)
                            };
                        }
                    }
                }
                None
            };
            let pos_a = resolve(self, sym_a)
                .ok_or_else(|| format!("undefined label in .byte diff: {}", sym_a))?;
            let pos_b = resolve(self, sym_b)
                .ok_or_else(|| format!("undefined label in .byte diff: {}", sym_b))?;
            let (pos_a, pos_b) = (&pos_a, &pos_b);

            // An indirect function is no place to take a difference from
            // (see `resolve_internal_relocations`): as the subtrahend it
            // cannot be resolved, as the minuend it is a symbol defined
            // elsewhere.
            if self.is_ifunc(sym_b) {
                return Err(self.unresolved_difference(sym_a, sym_b));
            }
            if pos_a.0 != pos_b.0 || self.is_ifunc(sym_a) {
                // Cross-section byte diff (header.S: `.byte start_of_setup-1f`,
                // start_of_setup in .entrytext, 1f in .header). GAS emits a
                // PC8 relocation: S + A - P with P = the byte's own offset,
                // so A = addend + byte_off - b_off computes a - b when the
                // subtrahend is in the byte's OWN section (its distance to
                // the byte is a link-time constant). The same holds for a
                // `.2byte`: PC16.
                if pos_b.0 == *sec_idx
                    && let Some(pc) = Self::data_pc_reloc(*size)
                {
                    let addend = *addend + (*offset as i64) - (pos_b.1 as i64);
                    self.sections[*sec_idx].relocations.push(ElfRelocation {
                        offset: *offset as u64,
                        symbol: sym_a.clone(),
                        reloc_type: pc,
                        addend,
                        diff_symbol: None,
                        patch_size: *size as u8,
                    });
                    continue;
                }
                return Err(format!("cross-section .byte diff: {} - {}", sym_a, sym_b));
            }

            let diff = (pos_a.1 as i64) - (pos_b.1 as i64) + addend;
            match size {
                1 => {
                    self.sections[*sec_idx].write_bytes_at(*offset, &[diff as u8])?;
                }
                2 => {
                    let bytes = (diff as i16).to_le_bytes();
                    self.sections[*sec_idx].write_bytes_at(*offset, &bytes[..1])?;
                    self.sections[*sec_idx].write_bytes_at(*offset + 1, &bytes[1..2])?;
                }
                4 => {
                    let bytes = (diff as i32).to_le_bytes();
                    for (k, b) in bytes.iter().enumerate() {
                        self.sections[*sec_idx]
                            .write_bytes_at(*offset + k, std::slice::from_ref(b))?;
                    }
                }
                8 => {
                    let bytes = diff.to_le_bytes();
                    for (k, b) in bytes.iter().enumerate() {
                        self.sections[*sec_idx]
                            .write_bytes_at(*offset + k, std::slice::from_ref(b))?;
                    }
                }
                _ => unreachable!(),
            }
        }
        Ok(())
    }

    /// Pre-resolve numeric label references (e.g. `0b`, `1f`) in an expression string.
    ///
    /// GNU as numeric labels like `0:` can be referenced as `0b` (backward) or `0f`
    /// (forward). The expression tokenizer doesn't handle these, so we substitute
    /// them with their resolved byte offsets before evaluation.
    fn resolve_numeric_labels_in_expr(&self, expr: &str, offset: u64, sec_idx: usize) -> String {
        let bytes = expr.as_bytes();
        let mut result = String::with_capacity(expr.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i].is_ascii_digit() {
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i < bytes.len()
                    && (bytes[i] == b'b' || bytes[i] == b'f')
                    && (i + 1 >= bytes.len() || !bytes[i + 1].is_ascii_alphanumeric())
                {
                    // This is a numeric label reference like "0b" or "1f"
                    let label_ref = &expr[start..=i];
                    i += 1;
                    if let Some(label_off) = self.numeric_label_in_sweep(label_ref, offset, sec_idx)
                    {
                        result.push_str(&label_off.to_string());
                    } else {
                        // Can't resolve - keep the original text (will error during eval)
                        result.push_str(label_ref);
                    }
                } else {
                    // Regular number
                    result.push_str(&expr[start..i]);
                }
            } else {
                crate::backend::asm_preprocess::push_char_at(&mut result, expr, &mut i);
            }
        }
        result
    }

    /// `resolve_numeric_label` for an expression of a `.skip` sizing
    /// sweep: `here` and the label offsets compared with it are the ones
    /// the gaps resized so far lead to (`label_in_sweep`).
    fn numeric_label_in_sweep(&self, symbol: &str, here: u64, sec_idx: usize) -> Option<u64> {
        let Some(queue) = self.skip_edits.get(&sec_idx) else {
            return self
                .resolve_numeric_label(symbol, here, sec_idx)
                .map(|(_, off)| off);
        };
        let (num, direction) = symbol.split_at(symbol.len().checked_sub(1)?);
        if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let seqs = self.numeric_label_seq.get(num);
        let offsets = self
            .numeric_label_positions
            .get(num)?
            .iter()
            .enumerate()
            .filter(|&(_, &(sec, _))| sec == sec_idx)
            .map(|(i, &(_, off))| {
                let seq = seqs.and_then(|v| v.get(i)).copied().unwrap_or(0);
                queue.map(off, Some(seq))
            });
        match direction {
            "b" => offsets.filter(|&off| off <= here).max(),
            "f" => offsets.filter(|&off| off > here).min(),
            _ => None,
        }
    }

    // ─── Expression evaluator ─────────────────────────────────────────

    fn evaluate_expr(&self, expr: &str) -> Result<i64, String> {
        let expr = expr.trim();
        let tokens = tokenize_expr(expr)?;
        let mut pos = 0;
        let result = self.parse_expr_or(&tokens, &mut pos)?;
        if pos < tokens.len() {
            return Err(format!(
                "unexpected token in expression at position {}: {:?}",
                pos,
                tokens.get(pos)
            ));
        }
        Ok(result)
    }

    fn parse_expr_or(&self, tokens: &[ExprToken], pos: &mut usize) -> Result<i64, String> {
        let mut val = self.parse_expr_xor(tokens, pos)?;
        while *pos < tokens.len() {
            match tokens[*pos] {
                ExprToken::Or => {
                    *pos += 1;
                    val |= self.parse_expr_xor(tokens, pos)?;
                }
                _ => break,
            }
        }
        Ok(val)
    }

    fn parse_expr_xor(&self, tokens: &[ExprToken], pos: &mut usize) -> Result<i64, String> {
        let mut val = self.parse_expr_and(tokens, pos)?;
        while *pos < tokens.len() {
            match tokens[*pos] {
                ExprToken::Xor => {
                    *pos += 1;
                    val ^= self.parse_expr_and(tokens, pos)?;
                }
                _ => break,
            }
        }
        Ok(val)
    }

    fn parse_expr_and(&self, tokens: &[ExprToken], pos: &mut usize) -> Result<i64, String> {
        let mut val = self.parse_expr_cmp(tokens, pos)?;
        while *pos < tokens.len() {
            match tokens[*pos] {
                ExprToken::And => {
                    *pos += 1;
                    val &= self.parse_expr_cmp(tokens, pos)?;
                }
                _ => break,
            }
        }
        Ok(val)
    }

    fn parse_expr_cmp(&self, tokens: &[ExprToken], pos: &mut usize) -> Result<i64, String> {
        let mut val = self.parse_expr_add(tokens, pos)?;
        while *pos < tokens.len() {
            match tokens[*pos] {
                ExprToken::Lt => {
                    *pos += 1;
                    let rhs = self.parse_expr_add(tokens, pos)?;
                    val = if val < rhs { -1 } else { 0 };
                }
                ExprToken::Gt => {
                    *pos += 1;
                    let rhs = self.parse_expr_add(tokens, pos)?;
                    val = if val > rhs { -1 } else { 0 };
                }
                _ => break,
            }
        }
        Ok(val)
    }

    fn parse_expr_add(&self, tokens: &[ExprToken], pos: &mut usize) -> Result<i64, String> {
        let mut val = self.parse_expr_mul(tokens, pos)?;
        while *pos < tokens.len() {
            match tokens[*pos] {
                ExprToken::Plus => {
                    *pos += 1;
                    val = val.wrapping_add(self.parse_expr_mul(tokens, pos)?);
                }
                ExprToken::Minus => {
                    *pos += 1;
                    val = val.wrapping_sub(self.parse_expr_mul(tokens, pos)?);
                }
                _ => break,
            }
        }
        Ok(val)
    }

    fn parse_expr_mul(&self, tokens: &[ExprToken], pos: &mut usize) -> Result<i64, String> {
        let mut val = self.parse_expr_unary(tokens, pos)?;
        while *pos < tokens.len() {
            match tokens[*pos] {
                ExprToken::Star => {
                    *pos += 1;
                    val = val.wrapping_mul(self.parse_expr_unary(tokens, pos)?);
                }
                _ => break,
            }
        }
        Ok(val)
    }

    fn parse_expr_unary(&self, tokens: &[ExprToken], pos: &mut usize) -> Result<i64, String> {
        if *pos < tokens.len() {
            match tokens[*pos] {
                ExprToken::Minus => {
                    *pos += 1;
                    let val = self.parse_expr_unary(tokens, pos)?;
                    Ok(-val)
                }
                ExprToken::Plus => {
                    *pos += 1;
                    self.parse_expr_unary(tokens, pos)
                }
                ExprToken::Not => {
                    *pos += 1;
                    let val = self.parse_expr_unary(tokens, pos)?;
                    Ok(!val)
                }
                _ => self.parse_expr_primary(tokens, pos),
            }
        } else {
            Err("unexpected end of expression".to_string())
        }
    }

    fn parse_expr_primary(&self, tokens: &[ExprToken], pos: &mut usize) -> Result<i64, String> {
        if *pos >= tokens.len() {
            return Err("unexpected end of expression".to_string());
        }
        match &tokens[*pos] {
            ExprToken::Number(n) => {
                *pos += 1;
                Ok(*n)
            }
            ExprToken::Symbol(name) => {
                *pos += 1;
                if let Some((_, offset)) = self.label_in_sweep(name.as_str()) {
                    Ok(offset as i64)
                } else {
                    Err(format!("undefined symbol in expression: {}", name))
                }
            }
            ExprToken::LParen => {
                *pos += 1;
                let val = self.parse_expr_or(tokens, pos)?;
                if *pos < tokens.len() && tokens[*pos] == ExprToken::RParen {
                    *pos += 1;
                } else {
                    return Err("missing closing parenthesis".to_string());
                }
                Ok(val)
            }
            other => Err(format!("unexpected token: {:?}", other)),
        }
    }

    /// Fold every deferred data expression to its constant. Its value is
    /// computed in section algebra -- every label, global or not, is its
    /// section plus offset -- so a difference of labels in one section
    /// cancels to a number and anything else is refused, as GAS does.
    fn resolve_data_exprs(&mut self) -> Result<(), String> {
        use crate::backend::asm_expr::eval_section_expr;
        let pending = std::mem::take(&mut self.deferred_data_exprs);
        for d in &pending {
            let v = eval_section_expr(&d.expr, |n| {
                let v = match d.captured.iter().find(|(c, _)| c == n) {
                    Some((_, v)) => self.final_set_value(v, 0)?,
                    None => self.final_set_name(n, 0)?,
                };
                Ok(self.fold_label_terms(v))
            })
            .map_err(|e| format!("can't resolve `{}': {e}", d.expr))?;
            if !v.is_absolute() {
                return Err(format!(
                    "can't resolve `{}': not an assembly-time constant",
                    d.expr
                ));
            }
            let sec = &mut self.sections[d.sec_idx];
            if d.offset + d.size > sec.cursor_usize() {
                return Err("internal: data expression placeholder overflow".to_string());
            }
            sec.write_bytes_at(d.offset, &v.constant.to_le_bytes()[..d.size])?;
        }
        Ok(())
    }

    // ─── ELF emission ─────────────────────────────────────────────────

    fn emit_elf(mut self) -> Result<Vec<u8>, String> {
        // GAS always carries the .text/.data/.bss trio, even for empty input.
        self.ensure_default_sections();
        // Branch relaxation, alignment padding and deferred `.skip` sizing
        // decide one another's inputs; `settle_layout` runs them to their
        // common fixed point.
        self.settle_layout()?;

        // Enforce GAS's no-backwards rule on the *final* layout. Checking
        // during initial emission rejects valid fixed-size vector entries
        // whose jumps have yet to relax; silently clamping at the end instead
        // emits corrupt tables when an entry really does overrun its slot.
        for (sec_idx, section) in self.sections.iter().enumerate() {
            for marker in &section.align_markers {
                if let AlignMarkerKind::Org { label, addend, .. } = &marker.kind {
                    let base = self.resolve_org_base(label, marker.offset as u64, sec_idx)?;
                    let target = i128::from(base) + i128::from(*addend);
                    if target < marker.offset as i128 {
                        return Err("attempt to move .org backwards".into());
                    }
                }
            }
        }

        // Now that the tight buckets are final, recompute section header
        // alignments: an ordinary `.p2align` records its (fixed) alignment at
        // parse time, but a tight marker's bucket can flip accept -> reject
        // when a deferred skip grows the body past one cache line, and the
        // section-alignment raise of an earlier sweep must be revoked along
        // with its padding (a stale sh_addralign of 64 is not a correctness
        // bug, but it over-promises the section placement and diverges from
        // GAS's 16 after the rejection).
        self.reconcile_section_alignments();

        // Fold symbol differences LAST, once the layout is frozen.
        //
        // `.byte`/`.word` label differences MEASURE code that jump relaxation
        // and alignment padding can still resize. Resolving them earlier
        // records pre-shrink sizes: the kernel's ALTERNATIVE entry stored
        // `origlen = 773b-771b = 35` for a region relaxation had shortened to
        // 31, and objtool rejected the object with
        // "weirdly overlapping alternative! 33 != 35". GNU as likewise emits
        // these only after the section layout is final.
        if A::supports_deferred_skips() {
            self.resolve_deferred_byte_diffs()?;
        }

        // Scaled symbol differences: same reasoning.
        // CFA advances measure code, so they are sized only after the LAST
        // step that can resize a code section: `resolve_deferred_byte_diffs`
        // shrinks every `.uleb128`/`.sleb128` placeholder, including one in
        // `.text`. Sized before it, an advance across such a field kept the
        // 10-byte placeholder's length and put the CFI rule past the FDE end.
        // The reverse dependency does not exist: the CFI lowering writes every
        // `.eh_frame` length/pointer as `.long a - b` or `sym - .`, which are
        // relocations folded by `resolve_internal_relocations` below, so no
        // deferred difference measures the `.eh_frame` this step shrinks.
        self.resolve_cfa_advances()?;

        self.resolve_data_exprs()?;

        // Absolute .set constants (incl. forward `.`-position expressions)
        // fold before internal relocation resolution: relocs against them
        // patch constants and never reach the symbol table.
        self.resolve_set_constants()?;

        // Resolve internal relocations (unresolvable differences and
        // out-of-range short branches are hard assembler errors, as in GAS).
        self.resolve_internal_relocations()?;

        // Convert to shared ObjSection/ObjSymbol format
        let mut section_names: Vec<String> = self.sections.iter().map(|s| s.name.clone()).collect();

        let mut shared_sections: FxHashMap<String, ObjSection> = FxHashMap::default();
        for sec in &self.sections {
            let mut data = clone_bytes(&sec.data, &sec.name)?;
            let mut relocs = Vec::new();

            for reloc in &sec.relocations {
                // `name@SIZE` pseudo-relocations fold to a constant when
                // the section is local: the value is that section's final
                // size plus the addend (GAS: `movl $.data@SIZE + 4, %eax`
                // with a local empty .data = b8 04 00 00 00, no reloc
                // emitted). Patch the 4-byte field in place and drop the
                // relocation entirely.
                if let Some(base) = reloc.symbol.strip_suffix("@SIZE")
                    && let Some(target) = self
                        .sections
                        .iter()
                        .find(|s| s.name.eq_ignore_ascii_case(base))
                {
                    let value = (target.cursor_usize() as i64 + reloc.addend) as u32;
                    let off = reloc.offset as usize;
                    if off + 4 <= data.len() {
                        data[off..off + 4].copy_from_slice(&value.to_le_bytes());
                        continue;
                    }
                }
                // GAS converts a relocation against ANY local defined symbol
                // into section-symbol + offset — not only `.L` labels. The
                // kernel relies on this: objtool reads
                // .rela.discard.func_stack_frame_non_standard and accepts
                // STT_SECTION or STT_FUNC reloc symbols, but a local label
                // like optprobe_template_func stays STT_NOTYPE in our output
                // and objtool fails with "unexpected relocation symbol type".
                // Match GAS: fold every local defined label into its section.
                // Exception: symbols with an explicit .type directive keep
                // their own symbol table entry ONLY if the reloc is
                // PC-relative to a different section (identical to section+
                // offset anyway), so folding is always safe here.
                // TLS relocs are NOT foldable (see X86Arch::is_tls_reloc):
                // the linker resolves them through the STT_TLS symbol, and a
                // GOT-style TLS reloc's addend must remain 0.  GOT-slot relocs
                // are NOT foldable either (see X86Arch::is_got_slot_reloc):
                // they resolve through the symbol's own GOT entry, and the
                // fold's (section, addend+offset) form makes linker and
                // dynamic loader compute the wrong slot -- measured as a
                // miscompile on both targets.
                //
                // A reference into a MERGEABLE section is foldable only when
                // the folded addend is the address of the datum itself: the
                // linker reads `section + addend` there as "the entry at
                // this offset", finds where merging put that entry, and
                // relocates to it. A displacement that is not the entry's
                // offset names another entry, or none:
                //
                //     .section .rodata.cst16.k,"aM",@progbits,16
                //     .Lk1: .quad 1, 1
                //     .Lk2: .quad 2, 2
                //     .text
                //     movq .Lk2(%rip), %rax    # PC32  section + 0x10 - 4
                //
                // is the entry at 0xc, i.e. `.Lk1`, plus 12 -- twelve bytes
                // into wherever the linker put `.Lk1`, which is `.Lk2` only
                // while nothing was merged away in between. mold loaded the
                // wrong constant; lld refuses the entry at -4 of the first
                // one. So, as GAS does (`tc_i386_fix_adjustable`: no
                // PC-relative reference to a merge section is adjusted;
                // `adjust_reloc_syms`: none with an addend or a subtrahend),
                // such a reference stays on its symbol, and only an absolute
                // one to the symbol itself moves to the section. The
                // kernel's crypto code keeps every constant it loads
                // RIP-relative in sections like these.
                let pinned_to_entry = (reloc.addend != 0
                    || reloc.diff_symbol.is_some()
                    || Self::is_pc_relative(reloc.reloc_type))
                    && self
                        .label_positions
                        .get(&reloc.symbol)
                        .is_some_and(|&(sec, _)| self.sections[sec].flags & SHF_MERGE != 0);
                let is_foldable_local = self.label_positions.contains_key(&reloc.symbol)
                    && !self.pending_globals.contains(&reloc.symbol)
                    && !self.pending_weaks.contains(&reloc.symbol)
                    && !matches!(
                        self.pending_types.get(&reloc.symbol),
                        Some(SymbolKind::GnuIndirectFunction)
                    )
                    && !A::is_tls_reloc(reloc.reloc_type)
                    && !A::is_got_slot_reloc(reloc.reloc_type)
                    && !pinned_to_entry;
                let (sym_name, mut addend) = if is_foldable_local {
                    let &(target_sec, target_off) =
                        self.label_positions.get(&reloc.symbol).unwrap();
                    (
                        section_names[target_sec].clone(),
                        reloc.addend + target_off as i64,
                    )
                } else {
                    (reloc.symbol.clone(), reloc.addend)
                };
                // A section symbol has no PLT entry: GAS rewrites a PLT32
                // (implicit on an x86-64 branch, or an explicit `@PLT`)
                // against a symbol it folds into its section to PC32. The
                // value computed is identical, the relocation now says so
                // (GAS 2.47, `--64` and `--32`, cross-section local target).
                let reloc_type = if is_foldable_local && reloc.reloc_type == A::reloc_plt32() {
                    A::reloc_pc32()
                } else {
                    reloc.reloc_type
                };

                // Handle symbol-difference relocations (.long a - b)
                if let Some(ref diff_sym) = reloc.diff_symbol {
                    if let Some(&(_b_sec, b_off)) = self.label_positions.get(diff_sym.as_str()) {
                        addend += reloc.offset as i64 - b_off as i64;
                    }
                }

                // For REL format (i686): patch addend into section data.
                // The patch width must match the relocation width: R_386_8 /
                // R_386_PC8 (`.byte sym` fields) own a 1-byte slot, R_386_16
                // (`.word sym` — kernel realmode segment words) a 2-byte
                // slot, and a wider write would clobber the field after it.
                if A::uses_rel_format() {
                    let off = reloc.offset as usize;
                    let patch1 = reloc.patch_size == 1;
                    let patch16 = reloc.patch_size == 2;
                    if patch1 && off + 1 <= data.len() {
                        let existing = data[off] as i8;
                        let patched = existing.wrapping_add(addend as i8);
                        data[off] = patched as u8;
                    } else if patch16 && off + 2 <= data.len() {
                        let existing = i16::from_le_bytes([data[off], data[off + 1]]);
                        let patched = existing.wrapping_add(addend as i16);
                        data[off..off + 2].copy_from_slice(&patched.to_le_bytes());
                    } else if !patch1 && !patch16 && reloc.patch_size != 0 && off + 4 <= data.len()
                    {
                        let existing = i32::from_le_bytes([
                            data[off],
                            data[off + 1],
                            data[off + 2],
                            data[off + 3],
                        ]);
                        let patched = existing.wrapping_add(addend as i32);
                        data[off..off + 4].copy_from_slice(&patched.to_le_bytes());
                    }
                    relocs.push(ObjReloc {
                        offset: reloc.offset,
                        reloc_type,
                        symbol_name: sym_name,
                        addend: 0,
                    });
                } else {
                    relocs.push(ObjReloc {
                        offset: reloc.offset,
                        reloc_type,
                        symbol_name: sym_name,
                        addend,
                    });
                }
            }

            shared_sections.insert(
                sec.name.clone(),
                ObjSection {
                    name: sec.name.clone(),
                    sh_type: sec.section_type,
                    sh_flags: sec.flags,
                    data,
                    // A held-back NOBITS tail is a size, not bytes.
                    sh_size: (sec.zero_tail != 0).then_some(sec.cursor()),
                    sh_addralign: sec.alignment,
                    sh_entsize: sec.entsize,
                    relocs,
                    comdat_group: sec.comdat_group.clone(),
                },
            );
        }

        // Materialize the `.file`/`.loc` records emitted by `-g` as a
        // relocatable DWARF v4 line table. The section/offset relocations are
        // resolved by the final linker, after code layout is fixed.
        // The code sections the single line program describes, in sequence order.
        let mut debug_line_units: Vec<usize> = Vec::new();
        let mapped_files: Vec<(u32, String)> = self
            .debug_files
            .iter()
            .map(|(n, p)| (*n, self.debug_path_map.apply(p).into_owned()))
            .collect();
        // Two string tables per object, as DWARF 5 splits them: paths in
        // `.debug_line_str`, names in `.debug_str` (see `elf::dwarf`).
        // An input may already have begun the debug sections: `gcc -S -g`
        // writes `.debug_info` itself and leaves `.debug_line` empty for the
        // assembler to fill, exactly as GAS does.  The generated program is
        // appended to those bytes and the string tables continue the input's
        // sections, so a `DW_FORM_strp` offset stays inside one section.
        let line_prefix = shared_sections
            .get(".debug_line")
            .map_or_else(Vec::new, |section| section.data.clone());
        let str_prefix = shared_sections
            .get(".debug_str")
            .map_or_else(Vec::new, |section| section.data.clone());
        let line_str_prefix = shared_sections
            .get(".debug_line_str")
            .map_or_else(Vec::new, |section| section.data.clone());
        let mut debug_strings = elf_mod::DwarfStrings::continuing(&str_prefix);
        let mut debug_line_strings = elf_mod::DwarfStrings::continuing(&line_str_prefix);
        // `DW_AT_stmt_list` binds the input's unit to the program generated
        // here, so the program speaks the unit's dialect unless the command
        // line pinned one (see `DwarfConfig::continuing_unit`).
        let config = self.debug_config.continuing_unit(
            shared_sections
                .get(".debug_info")
                .and_then(|section| elf_mod::unit_version(&section.data)),
        );
        let mut stmt_list = 0u64;
        {
            let section_info: Vec<elf_mod::DwarfSectionInfo<'_>> = self
                .sections
                .iter()
                .map(|sec| elf_mod::DwarfSectionInfo {
                    name: &sec.name,
                    size: sec.cursor(),
                    is_executable: sec.flags & SHF_EXECINSTR != 0,
                })
                .collect();
            let address_size = if A::elf_class() == ELFCLASS32 { 4 } else { 8 };
            let comp_dir = std::env::current_dir()
                .map(|dir| {
                    self.debug_path_map
                        .apply(&dir.to_string_lossy())
                        .into_owned()
                })
                .unwrap_or_default();
            let built = elf_mod::build_dwarf_line_section(
                &mapped_files,
                &self.debug_line_locations,
                &section_info,
                address_size,
                A::reloc_abs(address_size),
                A::reloc_abs(4),
                &comp_dir,
                config,
                &mut debug_line_strings,
                None,
            )?;
            if let Some(mut built) = built {
                stmt_list = elf_mod::place_line_build(&mut built, &line_prefix)?;
                let elf_mod::DwarfLineBuild {
                    mut line,
                    code_sections: units,
                } = built;
                if A::uses_rel_format() {
                    fold_rel_addends(&mut line)?;
                }
                debug_line_units = units;
                // The input may already have listed the section (see the
                // `.debug_line` prefix above); replacing the entry keeps one
                // header per name, and listing it again would emit the section
                // twice.
                let listed = shared_sections.contains_key(&line.name);
                shared_sections.insert(line.name.clone(), line);
                if !listed {
                    section_names.push(String::from(".debug_line"));
                }
            }
        }

        // Convert label positions
        let labels: FxHashMap<String, (String, u64)> = self
            .label_positions
            .iter()
            .map(|(name, &(sec_idx, offset))| {
                (name.clone(), (section_names[sec_idx].clone(), offset))
            })
            .collect();

        let global_symbols: FxHashMap<String, bool> = self
            .pending_globals
            .iter()
            .map(|s| (s.clone(), true))
            .collect();
        let weak_symbols: FxHashMap<String, bool> = self
            .pending_weaks
            .iter()
            .map(|s| (s.clone(), true))
            .collect();

        let symbol_types: FxHashMap<String, u8> = self
            .pending_types
            .iter()
            .map(|(name, kind)| {
                let stt = match kind {
                    SymbolKind::Function => STT_FUNC,
                    SymbolKind::Object => STT_OBJECT,
                    SymbolKind::TlsObject => STT_TLS,
                    SymbolKind::GnuIndirectFunction => STT_GNU_IFUNC,
                    SymbolKind::NoType => STT_NOTYPE,
                };
                (name.clone(), stt)
            })
            .collect();

        // Resolve pending_sizes to concrete u64 values
        let symbol_sizes: FxHashMap<String, u64> = self
            .pending_sizes
            .iter()
            .map(|(name, expr)| {
                let size = match expr {
                    SizeExpr::Constant(v) => *v,
                    SizeExpr::CurrentMinusSymbol(start_sym) => {
                        if let Some(&(sec_idx, start_off)) = self.label_positions.get(start_sym) {
                            let end = self.sections[sec_idx].cursor();
                            end - start_off
                        } else {
                            0
                        }
                    }
                    SizeExpr::SymbolDiff(end_label, start_label) => {
                        let end_off = self
                            .label_positions
                            .get(end_label)
                            .map(|p| p.1)
                            .unwrap_or(0);
                        let start_off = self
                            .label_positions
                            .get(start_label)
                            .map(|p| p.1)
                            .unwrap_or(0);
                        end_off.wrapping_sub(start_off)
                    }
                    SizeExpr::SymbolRef(sym_ref) => {
                        // The kernel's SYM_FUNC_END expands to
                        //   .set .L__sym_size_X, .-X ; .size X, .L__sym_size_X
                        // The new absolute-.set fold evaluates that .set to a
                        // CONSTANT in set_values (the `.` position is the
                        // set-directive's own offset — exactly GAS
                        // semantics), so consult it FIRST; without this the
                        // sizes silently became 0 and objtool mis-decoded
                        // retpoline.o ("can't find jump dest instruction").
                        if let Some(&v) = self.set_values.get(sym_ref) {
                            return (name.clone(), v as u64);
                        }
                        if let Some(alias_target) = self.aliases.get(sym_ref) {
                            let normalized = alias_target.replace(' ', "");
                            if let Some(rest) = normalized.strip_prefix(".-") {
                                if let Some(&(sec_idx, start_off)) = self.label_positions.get(rest)
                                {
                                    let end = self.sections[sec_idx].cursor();
                                    end - start_off
                                } else {
                                    0
                                }
                            } else {
                                0
                            }
                        } else {
                            0
                        }
                    }
                };
                (name.clone(), size)
            })
            .collect();

        let mut symbol_visibility: FxHashMap<String, u8> = self.pending_visibility.clone();

        // Three-operand `.symver` visibility flags on DEFINED plain symbols
        // (GAS 2.35+ semantics, verified against binutils):
        //   local  — plain name demoted to STB_LOCAL (references keep binding
        //            to it inside the object),
        //   hidden — plain name stays STB_GLOBAL but gets STV_HIDDEN,
        //   remove — plain name is dropped from the symbol table entirely
        //            (its relocations were already rebound to the versioned
        //            alias in build()).
        let mut symver_removed: FxHashSet<String> = FxHashSet::default();
        let mut global_symbols = global_symbols;
        for (name, (ver, flag)) in &self.symver_flags {
            let defined = self.label_positions.contains_key(name)
                || self.aliases.contains_key(name)
                || self.set_values.contains_key(name);
            if !defined {
                // Undefined plain name: GAS silently applies plain reference
                // versioning (verified: `.symver und, und@V, remove` produces
                // `U und@V` with no diagnostic); nothing to do here.
                continue;
            }
            match flag {
                SymverFlag::Local => {
                    global_symbols.remove(name);
                    // The demotion applies ONLY to the plain name: the
                    // versioned alias stays STB_GLOBAL (GAS parity — that is
                    // the whole point of `local`: keep the versioned export,
                    // hide the unversioned name).
                    global_symbols.insert(ver.clone(), true);
                }
                SymverFlag::Hidden => {
                    symbol_visibility.insert(name.clone(), STV_HIDDEN);
                }
                SymverFlag::Remove => {
                    symver_removed.insert(name.clone());
                }
            }
        }

        // GAS `dwarf2_finish` parity: a synthesized line table without a
        // source-provided `.debug_info` gets compile units, or no debugger
        // ever reads it (see `elf::dwarf`).
        // A compiler's unit may hold only data, in which case there are no code
        // sections but the objects still need a unit to live in.
        let unit_present = self
            .debug_unit
            .as_ref()
            .is_some_and(|unit| !unit.is_empty());
        if (!debug_line_units.is_empty() || unit_present)
            && !shared_sections.contains_key(".debug_info")
            && !shared_sections.contains_key(".debug_abbrev")
        {
            let section_info: Vec<elf_mod::DwarfSectionInfo<'_>> = self
                .sections
                .iter()
                .map(|sec| elf_mod::DwarfSectionInfo {
                    name: &sec.name,
                    size: sec.cursor(),
                    is_executable: sec.flags & SHF_EXECINSTR != 0,
                })
                .collect();
            let functions: Vec<elf_mod::DwarfFunction<'_>> = self
                .pending_types
                .iter()
                .filter(|(_, kind)| {
                    matches!(kind, SymbolKind::Function | SymbolKind::GnuIndirectFunction)
                })
                .filter_map(|(name, _)| {
                    let &(section_index, offset) = self.label_positions.get(name)?;
                    Some(elf_mod::DwarfFunction {
                        name,
                        section_index,
                        offset,
                        size: symbol_sizes.get(name).copied().unwrap_or(0),
                        external: global_symbols.contains_key(name)
                            || weak_symbols.contains_key(name),
                    })
                })
                .collect();
            let mut inline_markers = Vec::new();
            for (name, &(section_index, offset)) in &self.label_positions {
                if let Some(marker) = elf_mod::DwarfInlineMarker::parse(name, section_index, offset)
                {
                    inline_markers.push(marker);
                }
            }
            inline_markers.sort_by(|a, b| {
                (a.section_index, a.offset, &a.label).cmp(&(b.section_index, b.offset, &b.label))
            });
            let primary_file = mapped_files
                .iter()
                .find(|(number, _)| *number == 1)
                .or_else(|| mapped_files.first())
                .map_or("", |(_, name)| name.as_str());
            let comp_dir = std::env::current_dir()
                .map(|dir| {
                    self.debug_path_map
                        .apply(&dir.to_string_lossy())
                        .into_owned()
                })
                .unwrap_or_default();
            let address_size = if A::elf_class() == ELFCLASS32 { 4 } else { 8 };
            // An empty unit is the honest answer for text with no analysed
            // types: the writer emits nothing for it.
            let empty_unit = std::sync::Arc::new(elf_mod::DwarfUnitSpec::default());
            let unit = self.debug_unit.as_ref().unwrap_or(&empty_unit);
            // The objects this file defines: a variable DIE may only state an
            // address for one of them (an object the optimizer removed has no
            // symbol, and a relocation against it would fail to link).
            // A declaration DIE is worth its bytes only when this object's code
            // or data names the symbol; see `DwarfUnitSpec::with_referenced`.
            let mut referenced: crate::common::fx_hash::FxHashMap<String, ()> =
                crate::common::fx_hash::FxHashMap::default();
            for section in &self.sections {
                for reloc in &section.relocations {
                    referenced.insert(reloc.symbol.clone(), ());
                    if let Some(diff) = &reloc.diff_symbol {
                        referenced.insert(diff.clone(), ());
                    }
                }
            }
            let mapped_unit = unit.map_paths(&self.debug_path_map);
            let unit_spec = mapped_unit.with_referenced(&referenced);
            let unit_spec = &unit_spec;
            let defined_objects: crate::common::fx_hash::FxHashMap<String, ()> = self
                .pending_types
                .iter()
                .filter(|(name, kind)| {
                    matches!(kind, SymbolKind::Object | SymbolKind::TlsObject)
                        && self.label_positions.contains_key(name.as_str())
                })
                .map(|(name, _)| (name.clone(), ()))
                .collect();
            let built = elf_mod::build_dwarf_info_sections(
                &debug_line_units,
                Some(stmt_list),
                &mapped_files,
                &self.debug_line_locations,
                &section_info,
                &functions,
                &inline_markers,
                primary_file,
                &comp_dir,
                concat!("LCCC ", env!("CARGO_PKG_VERSION")),
                address_size,
                A::reloc_abs(4),
                A::reloc_abs(address_size),
                config,
                &mut debug_strings,
                &mut debug_line_strings,
                unit_spec,
                &defined_objects,
                None,
            )?;
            let mut sections = Vec::new();
            if let Some(info) = built {
                sections.extend([info.info, info.abbrev]);
                sections.extend(info.aranges);
                sections.extend(info.ranges);
                sections.extend(info.loc);
                sections.extend(info.loclists);
                sections.extend(info.pubnames);
                sections.extend(info.pubtypes);
                sections.extend(debug_strings.into_section(".debug_str"));
            }
            for mut section in sections {
                // GAS folds a local label referenced by debug data into a
                // section-relative relocation; the shared symbol table omits
                // unreferenced `.L` labels.  Inline markers are compiler-private
                // local labels referenced only by `.debug_*`, so fold them here
                // against their FINAL post-relaxation offsets, before REL
                // addends are patched into the section bytes (i686).
                if section.name.starts_with(".debug_") {
                    for reloc in &mut section.relocs {
                        if reloc.symbol_name.starts_with(".L")
                            || reloc.symbol_name.starts_with(".l")
                        {
                            if let Some((label_section, offset)) = labels.get(&reloc.symbol_name) {
                                reloc.addend += *offset as i64;
                                reloc.symbol_name = label_section.clone();
                            }
                        }
                    }
                }
                if A::uses_rel_format() {
                    fold_rel_addends(&mut section)?;
                }
                let listed = shared_sections.contains_key(&section.name);
                let name = section.name.clone();
                shared_sections.insert(name.clone(), section);
                if !listed {
                    section_names.push(name);
                }
            }
        }
        // The program names its files through `.debug_line_str` in a dialect
        // that has that table, and that is independent of whether a unit is
        // built here: `-c` on an input that brings its own `.debug_info`, or
        // `-gdwarf-5` on a version-2 one, still points into the table, and a
        // section that is missing makes every file name in it unreadable.
        if let Some(section) = debug_line_strings.into_section(".debug_line_str") {
            let listed = shared_sections.contains_key(&section.name);
            let name = section.name.clone();
            shared_sections.insert(name.clone(), section);
            if !listed {
                section_names.push(name);
            }
        }

        let symtab_input = SymbolTableInput {
            labels: &labels,
            global_symbols: &global_symbols,
            weak_symbols: &weak_symbols,
            symbol_types: &symbol_types,
            symbol_sizes: &symbol_sizes,
            symbol_visibility: &symbol_visibility,
            aliases: &self.aliases,
            sections: &shared_sections,
            // Every relocation against a local label was folded into its
            // section above, except the ones that must name the symbol (a
            // reference into a mergeable section, a TLS or GOT-slot
            // reference). Those symbols belong in the table, `.L` or not:
            // left out, the relocation named nothing.
            include_referenced_locals: true,
        };

        let mut shared_symbols = elf_mod::build_elf_symbol_table(&symtab_input);
        if !symver_removed.is_empty() {
            shared_symbols.retain(|s| !symver_removed.contains(&s.name));
        }

        // GAS symbol-table parity for GOT-base computing relocations:
        // every `@GOTPCREL`-family / `@GOTTPOFF` / `@TLSDESC` / `@TLSGD` /
        // `@TLSLD` / `@GOT` / `@GOTOFF` / `@GOTPC` / `@TPOFF` / `@DTPOFF` /
        // `@GOTNTPOFF` operator makes GNU as record an undefined
        // `_GLOBAL_OFFSET_TABLE_` reference (GLOBAL, UND, NOTYPE) in the
        // symbol table — that is how GNU ld resolves the GOT base for
        // these computations, and how tools that inspect the object
        // (unwinder tables, `.eh_frame` checkers) expect to see it.
        // One occurrence per object, deduplicated against an explicit
        // definition or reference elsewhere in the assembly. The class
        // set lives in `X86Arch::needs_got_base_symbol` (measured against
        // GAS 2.47 per operator).
        if !shared_symbols
            .iter()
            .any(|s| s.name == "_GLOBAL_OFFSET_TABLE_")
            && self.sections.iter().any(|sec| {
                sec.relocations
                    .iter()
                    .any(|r| A::needs_got_base_symbol(r.reloc_type))
            })
        {
            shared_symbols.push(ObjSymbol {
                name: "_GLOBAL_OFFSET_TABLE_".to_string(),
                value: 0,
                size: 0,
                binding: STB_GLOBAL,
                sym_type: STT_NOTYPE,
                visibility: STV_DEFAULT,
                section_name: "*UND*".to_string(),
            });
        }

        // Add COMMON symbols
        for sym in &self.symbols {
            // `.comm x` followed by a definition of `x`: the definition
            // replaces the common (GAS), it must not be emitted twice.
            if sym.is_common && !self.label_positions.contains_key(&sym.name) {
                shared_symbols.retain(|s| !(s.name == sym.name && s.section_name == "*UND*"));
                shared_symbols.push(ObjSymbol {
                    name: sym.name.clone(),
                    value: sym.common_align as u64,
                    size: sym.size,
                    binding: sym.binding,
                    sym_type: sym.sym_type,
                    visibility: sym.visibility,
                    section_name: "*COM*".to_string(),
                });
            }
        }

        let config = ElfConfig {
            e_machine: A::elf_machine(),
            e_flags: A::elf_flags(),
            elf_class: A::elf_class(),
            force_rela: false,
        };

        elf_mod::write_relocatable_object(
            &config,
            &section_names,
            &shared_sections,
            &shared_symbols,
        )
    }

    // ─── Numeric label resolution ─────────────────────────────────────

    fn resolve_numeric_label(
        &self,
        symbol: &str,
        reloc_offset: u64,
        sec_idx: usize,
    ) -> Option<(usize, u64)> {
        let len = symbol.len();
        if len < 2 {
            return None;
        }
        let suffix = symbol.as_bytes()[len - 1];
        if suffix != b'b' && suffix != b'f' {
            return None;
        }
        let label_num = &symbol[..len - 1];
        if !label_num.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }

        let positions = self.numeric_label_positions.get(label_num)?;
        if suffix == b'b' {
            let mut best: Option<(usize, u64)> = None;
            for &(s_idx, off) in positions {
                if s_idx == sec_idx
                    && off <= reloc_offset
                    && (best.is_none() || off > best.unwrap().1)
                {
                    best = Some((s_idx, off));
                }
            }
            best
        } else {
            let mut best: Option<(usize, u64)> = None;
            for &(s_idx, off) in positions {
                if s_idx == sec_idx
                    && off > reloc_offset
                    && (best.is_none() || off < best.unwrap().1)
                {
                    best = Some((s_idx, off));
                }
            }
            best
        }
    }

    // ─── Jump relaxation ──────────────────────────────────────────────

    /// Relax the branches of every section.
    ///
    /// The passes are computed on the section's resizable items alone
    /// (`relax_layout`) and the section is edited once, when their sizes
    /// have settled; a section whose records that layout does not model is
    /// relaxed in place, pass by pass, as every section used to be.
    fn relax_jumps(&mut self, from: Relax) -> Result<(), String> {
        for sec_idx in 0..self.sections.len() {
            if self.sections[sec_idx].jumps.is_empty() {
                continue;
            }
            if !self.relax_section_in_layout(sec_idx, from)? {
                self.relax_section_in_place(sec_idx, from)?;
            }
            self.patch_short_jumps(sec_idx)?;
        }
        Ok(())
    }

    /// Relax the branches of `sec_idx` on a layout of its resizable items
    /// and apply the result in one edit. `false` when the section has to
    /// be relaxed in place instead:
    ///
    /// * it holds an `.org`, whose padding follows a label that can be
    ///   anywhere and is resolved against the offsets of the moment;
    /// * it is NOBITS (its padding is a size, and nothing in it moves);
    /// * its records do not have the shape `Layout::build` relies on;
    /// * `CCC_DEBUG_RELAX` asks for the pass-by-pass trace.
    fn relax_section_in_layout(&mut self, sec_idx: usize, from: Relax) -> Result<bool, String> {
        use relax_layout::{JumpSpec, Latch, LatchLen, Layout, MarkerSpec, MarkerSpecAt, Point};

        #[cfg(test)]
        if SEQUENTIAL_EDITS.get() {
            return Ok(false);
        }
        if self.sections[sec_idx].section_type == SHT_NOBITS
            || self.sections[sec_idx]
                .align_markers
                .iter()
                .any(|m| matches!(m.kind, AlignMarkerKind::Org { .. }))
            || std::env::var_os("CCC_DEBUG_RELAX").is_some()
        {
            return Ok(false);
        }
        // Front to back, as every padding sweep takes them.
        self.sections[sec_idx]
            .align_markers
            .sort_by_key(|m| m.offset);

        // The branches a pass may resize: the ones the layout resolves that
        // can be shortened (first pass only) or have been.
        let from_shortest = from == Relax::FromShortest;
        let mut specs: Vec<JumpSpec> = Vec::new();
        let mut spec_jump: Vec<usize> = Vec::new();
        let mut spec_of_jump: FxHashMap<usize, usize> = FxHashMap::default();
        for (j, jump) in self.sections[sec_idx].jumps.iter().enumerate() {
            let Some((target_off, target_seq)) = jump.target_at else {
                continue;
            };
            let shortened = jump.relaxed && jump.can_grow;
            let shortens = from_shortest && !jump.relaxed && jump.target_offset().is_some();
            if !shortened && !shortens {
                continue;
            }
            spec_of_jump.insert(j, specs.len());
            spec_jump.push(j);
            specs.push(JumpSpec {
                off: jump.offset as u64,
                short_len: 2 + jump.prefixes as u64,
                long_len: jump.long_len as u64,
                short: shortened,
                target: Point {
                    off: target_off,
                    seq: Some(target_seq),
                },
                addend: jump.target_addend,
            });
        }

        // Back-edge candidates per tight-loop header (see
        // `fixup_alignment_markers_behind`, which keeps the same index).
        let has_tight = self.sections[sec_idx]
            .align_markers
            .iter()
            .any(|m| matches!(m.kind, AlignMarkerKind::TightLoop { .. }));
        let mut jumps_by_target = self.sections[sec_idx]
            .jumps_by_target
            .take()
            .unwrap_or_default();
        if jumps_by_target.is_empty() && has_tight {
            for (j, jump) in self.sections[sec_idx].jumps.iter().enumerate() {
                jumps_by_target
                    .entry(jump.target.clone())
                    .or_default()
                    .push(j);
            }
        }
        let section = &self.sections[sec_idx];
        let markers: Vec<MarkerSpecAt> = section
            .align_markers
            .iter()
            .map(|m| {
                let spec = match &m.kind {
                    AlignMarkerKind::Align {
                        align, max_skip, ..
                    } => MarkerSpec::Align {
                        align: *align,
                        max_skip: *max_skip,
                    },
                    AlignMarkerKind::TightLoop { header } => {
                        let at = match self.label_positions.get(header.as_str()) {
                            None => Err("unresolved-header"),
                            Some(&(h_sec, _)) if h_sec != sec_idx => Err("cross-section"),
                            Some(&(_, h_off)) => Ok(Point {
                                off: h_off,
                                seq: Some(
                                    self.label_seq.get(header.as_str()).copied().unwrap_or(0),
                                ),
                            }),
                        };
                        // The latch: the first branch at or behind the
                        // header that goes back to it. Edits never reorder
                        // records, so the choice holds for every pass.
                        let latch = at.ok().and_then(|h| {
                            jumps_by_target
                                .get(header.as_str())
                                .into_iter()
                                .flatten()
                                .map(|&j| (section.jumps[j].offset as u64, j))
                                .filter(|&(off, _)| off >= h.off)
                                .min()
                                .map(|(off, j)| Latch {
                                    at: off,
                                    len: match spec_of_jump.get(&j) {
                                        Some(&spec) => LatchLen::Jump(spec),
                                        None => LatchLen::Fixed(section.jumps[j].len as u64),
                                    },
                                })
                        });
                        MarkerSpec::Tight { header: at, latch }
                    }
                    // Excluded above.
                    AlignMarkerKind::Org { .. } => MarkerSpec::Align {
                        align: 1,
                        max_skip: None,
                    },
                };
                MarkerSpecAt {
                    off: m.offset as u64,
                    padding: m.padding as u64,
                    seq: m.seq,
                    spec,
                }
            })
            .collect();
        let layout = Layout::build(&specs, &markers);
        self.sections[sec_idx].jumps_by_target = Some(jumps_by_target);
        let Some(mut layout) = layout else {
            return Ok(false);
        };

        let debug_tight = std::env::var_os("CCC_DEBUG_TIGHT").is_some();
        let headers: Vec<String> = if debug_tight {
            self.sections[sec_idx]
                .align_markers
                .iter()
                .map(|m| match &m.kind {
                    AlignMarkerKind::TightLoop { header } => header.clone(),
                    _ => String::new(),
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut budget = self.fill_budget_used;
        let settled = layout.settle(
            from_shortest,
            &mut |grow| {
                let total = usize::try_from(grow)
                    .ok()
                    .and_then(|grow| budget.checked_add(grow).map(|total| (total, grow)));
                match total {
                    Some((total, _)) if total <= crate::backend::elf::MAX_TOTAL_DIRECTIVE_FILL => {
                        budget = total;
                        Ok(())
                    }
                    Some((total, grow)) => Err(format!(
                        "directive fill budget of {} bytes exceeded ({total} total, {grow} more requested)",
                        crate::backend::elf::MAX_TOTAL_DIRECTIVE_FILL
                    )),
                    None => Err(format!(
                        "directive fill budget of {} bytes exceeded ({grow} more requested)",
                        crate::backend::elf::MAX_TOTAL_DIRECTIVE_FILL
                    )),
                }
            },
            &mut |m, verdict| {
                if debug_tight {
                    let header = &headers[m];
                    match verdict {
                        Ok((size, log2, align)) => {
                            // The 15-byte max-skip cap applies here too:
                            // the tight tier asks for an unconditional
                            // alignment and the padding is executed on the
                            // fall-through path.  When the padding exceeds
                            // the cap, report the refusal so the dump
                            // matches the main-loop decision.
                            let off = markers[m].off;
                            let needed = off.div_ceil(align) * align - off;
                            if needed > crate::passes::loop_align::TIGHT_LOOP_MAX_SKIP_BYTES {
                                lccc::cli::stderr_line(format_args!(
                                    "[TIGHT] sec{sec_idx} header={header} reject=max_skip"
                                ));
                            } else {
                                lccc::cli::stderr_line(format_args!(
                                    "[TIGHT] sec{sec_idx} header={header} span={size} log2={log2} align={align}"
                                ));
                            }
                        }
                        Err(why) => lccc::cli::stderr_line(format_args!(
                            "[TIGHT] sec{sec_idx} header={header} reject={why}"
                        )),
                    }
                }
            },
        );
        self.fill_budget_used = budget;
        settled?;

        // One edit of the section for all the passes. Every jump first
        // takes the short form the first pass gave it, then the ones that
        // grew take their near form: the bytes and relocations of a jump
        // that went both ways are the ones the two transitions leave.
        let shrink: Vec<(usize, JumpAction)> = (0..specs.len())
            .filter(|&spec| layout.jump_outcome(spec).shrunk)
            .map(|spec| (spec_jump[spec], JumpAction::Shrink))
            .collect();
        if !shrink.is_empty() {
            self.apply_jump_transitions(sec_idx, &shrink);
        }
        let grown: Vec<(usize, u32)> = (0..specs.len())
            .filter_map(|spec| Some((spec_jump[spec], layout.jump_outcome(spec).grown?)))
            .collect();
        if !grown.is_empty() {
            let grow: Vec<(usize, JumpAction)> =
                grown.iter().map(|&(j, _)| (j, JumpAction::Grow)).collect();
            let kept = self.sections[sec_idx].relocations.len();
            self.apply_jump_transitions(sec_idx, &grow);
            // The relocations of the near forms, in the order the passes
            // append them: pass by pass, each from the back of the section.
            let section = &mut self.sections[sec_idx];
            let pass_of: FxHashMap<u64, u32> = grown
                .iter()
                .map(|&(j, pass)| (section.jumps[j].field_offset(), pass))
                .collect();
            section.relocations[kept..].sort_by_key(|reloc| {
                (
                    pass_of.get(&reloc.offset).copied().unwrap_or(u32::MAX),
                    std::cmp::Reverse(reloc.offset),
                )
            });
        }

        // The padding, each run written for its final size.
        let mut queue = PadQueue::default();
        for m in 0..markers.len() {
            let outcome = layout.marker_outcome(m);
            let existing = self.sections[sec_idx].align_markers[m].padding;
            if outcome.repadded {
                let new_bytes = self.padding_run(sec_idx, m, outcome.padding as usize)?;
                let marker = &self.sections[sec_idx].align_markers[m];
                let edit = PadEdit {
                    start: marker.offset,
                    old_len: existing,
                    bytes: new_bytes,
                    at: (marker.offset + existing) as u64,
                    seq: marker.seq,
                };
                self.enqueue_padding_edit(sec_idx, m, existing, &mut queue, edit);
            }
            let marker = &mut self.sections[sec_idx].align_markers[m];
            marker.padding = outcome.padding as usize;
            if let Some(bucket) = outcome.tight {
                marker.tight_resolved_align = bucket;
            }
        }
        self.flush_padding_edits(sec_idx, &mut queue);
        Ok(true)
    }

    /// The bytes of marker `marker_idx`'s padding run at `len` bytes.
    ///
    /// The ENTIRE run is generated rather than spliced: executable padding
    /// is a sequence of multi-byte NOP *instructions*, so inserting or
    /// deleting bytes in the middle of it would corrupt an instruction.
    fn padding_run(
        &self,
        sec_idx: usize,
        marker_idx: usize,
        len: usize,
    ) -> Result<Vec<u8>, String> {
        let section = &self.sections[sec_idx];
        let marker = &section.align_markers[marker_idx];
        let is_exec = section.flags & SHF_EXECINSTR != 0;
        match &marker.kind {
            // `.org` / org-style `.fill LABEL+N-.` pad with the fill byte,
            // not multi-byte NOPs, even in an executable section.
            AlignMarkerKind::Org { fill, .. } => fill_run(len, *fill, &section.name),
            // An `.align` with an explicit non-`0x90` fill byte pads
            // verbatim (GAS tc-i386 keeps multi-byte NOPs only for the
            // default/0x90 fill in executable sections).
            AlignMarkerKind::Align {
                fill: Some(fill), ..
            } if !is_exec || *fill != 0x90 => fill_run(len, *fill, &section.name),
            // Tight-loop padding is unconditional max-skip-0 style
            // alignment and always uses optimal multi-byte NOPs.
            AlignMarkerKind::Align { .. } | AlignMarkerKind::TightLoop { .. } => {
                section_padding(len, is_exec, marker.after_insn, marker.nops, &section.name)
            }
        }
    }

    /// Relax the branches of `sec_idx` pass by pass, editing the section
    /// after each: the algorithm `relax_layout` transcribes, and the one
    /// its results are held to (`batched_edit_differential_tests`).
    fn relax_section_in_place(&mut self, sec_idx: usize, from: Relax) -> Result<(), String> {
        // Branch relaxation is a fixed-point problem with MORE THAN ONE
        // solution, and the two obvious search directions do not find the
        // same one.
        //
        // Starting pessimistic (every jump long) and only shrinking gets
        // stuck: with a long jump in front of it, `.p2align 16` has to
        // insert more padding, which pushes the target out of disp8 range,
        // which "justifies" keeping the jump long.  That is self-consistent
        // but 16 bytes worse than necessary.  A 124-nop test case came out
        // 145 bytes against GAS's 129.
        //
        // Starting optimistic (every relaxable jump short) and only growing
        // converges on the SMALLEST fixed point instead, and terminates for
        // the same reason: every step strictly increases the section size,
        // which is bounded.  That is also what GAS does, so byte-for-byte
        // agreement comes for free.
        //
        // The first iteration therefore shrinks unconditionally; afterwards
        // only growth is considered. A `GrowOnly` call has no shrinking
        // iteration at all: it continues a relaxation whose deferred
        // `.skip` gaps have since been resized, and a jump that grew
        // stays long, as it does in GAS, whose relaxation loop never
        // shortens a branch (see `settle_layout`).
        let mut first_pass = from == Relax::FromShortest;
        // Nothing in front of this offset has changed since a growth
        // sweep last passed it (see `plan_jump_growth`).
        let mut settled_before = 0usize;
        loop {
            let any_change;

            // The first pass shortens every relaxable jump the layout
            // resolves, even one that does not currently fit: the
            // growth passes restore exactly those that still do not fit
            // once the layout has settled.
            let mut actions: Vec<(usize, JumpAction)> = Vec::new();
            let dbg = std::env::var("CCC_DEBUG_RELAX").is_ok();
            if first_pass || dbg {
                for (j_idx, jump) in self.sections[sec_idx].jumps.iter().enumerate() {
                    let target_off_opt = jump.target_offset();
                    if dbg {
                        lccc::cli::stderr_line(format_args!(
                            "[RELAX] sec{} j{} off={} len={} cond={} target={:?} target_off={:?} relaxed={} growable={}",
                            sec_idx,
                            j_idx,
                            jump.offset,
                            jump.len,
                            jump.is_conditional,
                            jump.target,
                            target_off_opt,
                            jump.relaxed,
                            jump.can_grow
                        ));
                    }
                    if first_pass && target_off_opt.is_some() && !jump.relaxed {
                        actions.push((j_idx, JumpAction::Shrink));
                    }
                }
            }
            // Growth passes decide in one sequential sweep, as GAS does
            // (see `plan_jump_growth`), not against the pass's snapshot.
            // A first pass that shrinks nothing is a growth pass too
            // (every jump may be short already). A pass that does shrink
            // leaves growth to the next pass, which it always forces.
            let growing = !first_pass || actions.is_empty();
            if growing {
                for j_idx in self.plan_jump_growth(sec_idx, settled_before) {
                    actions.push((j_idx, JumpAction::Grow));
                }
            }

            if actions.is_empty() {
                break;
            }

            // Where this pass first touches the section: in front of it
            // every record keeps its offset. A pass that shortens jumps
            // touches all of it. (The tests' reference run takes every
            // sweep over the whole section, so that the differential
            // tests hold the shortened sweeps to the full ones.)
            #[cfg(test)]
            let whole_sweeps = SEQUENTIAL_EDITS.get();
            #[cfg(not(test))]
            let whole_sweeps = false;
            let first_edit = if growing && !whole_sweeps {
                let jumps = &self.sections[sec_idx].jumps;
                actions
                    .iter()
                    .map(|&(j, _)| jumps[j].offset)
                    .min()
                    .unwrap_or(0)
            } else {
                0
            };
            self.apply_jump_transitions(sec_idx, &actions);
            any_change = true;

            // Recompute alignment padding after the size changes.
            let first_repad = self.fixup_alignment_markers_behind(sec_idx, first_edit)?;
            settled_before = first_repad.map_or(first_edit, |at| at.min(first_edit));
            first_pass = false;

            if !any_change {
                break;
            }
        }
        Ok(())
    }

    /// Apply one relaxation pass's jump transitions in a single rebuild of
    /// the section.
    ///
    /// Each transition used to be applied on its own, back to front: a
    /// `drain`/`splice` of the section bytes, a `retain` over every
    /// relocation and a full `shift_after` remap (every label, relocation,
    /// jump, marker and deferred record, plus a string-keyed `label_seq`
    /// lookup per label).  That is O(jumps x records) per pass: the -O0
    /// torture source memclr.c (2049 functions, 9 MB of assembly, 41k
    /// labels) spent ~150 s here, where GNU as needs under a second.
    ///
    /// The batched edit is the same edit.  Processed back to front, every
    /// transition's `shift_after(offset + 1, delta)` saw ORIGINAL
    /// coordinates, so the composite remap is `off + sum(delta)` over the
    /// transitions with `offset + 1 <= off` -- a prefix sum, looked up by
    /// binary search.  The bytes written, the relocations dropped and the
    /// relocations appended (still in descending offset order) are exactly
    /// the sequential ones, so the object file is byte-identical.
    fn apply_jump_transitions(&mut self, sec_idx: usize, actions: &[(usize, JumpAction)]) {
        #[cfg(test)]
        if SEQUENTIAL_EDITS.get() {
            self.apply_jump_transitions_sequential(sec_idx, actions);
            return;
        }
        let mut edits: Vec<(usize, bool)> = actions
            .iter()
            .map(|(j, a)| (*j, matches!(a, JumpAction::Shrink)))
            .collect();
        edits.sort_unstable_by_key(|&(j, _)| self.sections[sec_idx].jumps[j].offset);

        // The long form's displacement relocation of every shrunk jump goes
        // (the short form is resolved internally by `patch_short_jumps`).
        let mut dropped: Vec<u64> = edits
            .iter()
            .filter(|&&(_, shrink)| shrink)
            .map(|&(j, _)| self.sections[sec_idx].jumps[j].field_offset())
            .collect();
        if !dropped.is_empty() {
            dropped.sort_unstable();
            self.sections[sec_idx]
                .relocations
                .retain(|reloc| dropped.binary_search(&reloc.offset).is_err());
        }

        // Rebuild the bytes and the shift table in one front-to-back sweep.
        let old = std::mem::take(&mut self.sections[sec_idx].data);
        let mut data = Vec::with_capacity(old.len() + 4 * edits.len());
        let mut shifts: Vec<(u64, i64)> = Vec::with_capacity(edits.len());
        let (mut cursor, mut total) = (0usize, 0i64);
        for &(j, shrink) in &edits {
            let jump = &self.sections[sec_idx].jumps[j];
            let (offset, old_len) = (jump.offset, jump.len);
            data.extend_from_slice(&old[cursor..offset]);
            // The prefix bytes ride along (a dead 0x66 under `data16` in
            // 64-bit code, a segment or REX word), and every source index
            // shifts by their number.
            let op = jump.prefixes;
            data.extend_from_slice(&old[offset..offset + op]);
            let new_len = if shrink {
                // near jcc 0x0f 0x8x rel / jmp 0xe9 rel -> short 0x7x / 0xeb disp8.
                if jump.is_conditional {
                    data.push(0x70 + (old[offset + op + 1] - 0x80));
                } else {
                    data.push(0xEB);
                }
                data.push(0);
                2 + op
            } else {
                // short 0x7x / 0xeb disp8 -> near 0x0f 0x8x / 0xe9 rel16/32;
                // the unconditional form keeps its old second byte as the
                // first displacement byte, as the in-place splice did.
                let grow = jump.long_len - old_len;
                if jump.is_conditional {
                    data.push(0x0f);
                    data.push(0x80 + (old[offset + op] - 0x70));
                } else {
                    data.push(0xE9);
                    data.push(old[offset + op + 1]);
                }
                data.resize(data.len() + grow, 0);
                jump.long_len
            };
            total += new_len as i64 - old_len as i64;
            shifts.push(((offset + 1) as u64, total));
            cursor = offset + old_len;
        }
        data.extend_from_slice(&old[cursor..]);
        self.sections[sec_idx].data = data;

        let first_shift = shifts.first().map_or(u64::MAX, |&(at, _)| at);
        self.remap_offsets(
            sec_idx,
            |_| false,
            |off, _| {
                // In front of the first transition nothing moves.
                if off < first_shift {
                    return off;
                }
                match shifts.partition_point(|&(at, _)| at <= off) {
                    0 => off,
                    i => off.wrapping_add_signed(shifts[i - 1].1),
                }
            },
        );

        // Jump state, and the grown jumps' displacement relocations -- added
        // after the remap so they are not moved with it, in the descending
        // offset order the sequential edit appended them in.  The
        // source-level addend (`jmp lbl+8` surviving as long form) rides
        // along; a `.code16` near branch owns a two-byte rel16 field.
        for &(j, shrink) in edits.iter().rev() {
            let sec = &mut self.sections[sec_idx];
            let jump = &mut sec.jumps[j];
            if shrink {
                jump.relaxed = true;
                jump.can_grow = true;
                jump.len = 2 + jump.prefixes;
                continue;
            }
            jump.relaxed = false;
            jump.len = jump.long_len;
            let rel16 = jump.rel16();
            let reloc = ElfRelocation {
                offset: jump.field_offset(),
                symbol: jump.target.clone(),
                reloc_type: if rel16 {
                    A::reloc_pc16().expect("rel16 branch without architecture relocation")
                } else {
                    A::reloc_pc32()
                },
                addend: if rel16 { -2 } else { -4 } + jump.target_addend,
                diff_symbol: None,
                patch_size: if rel16 { 2 } else { 4 },
            };
            sec.relocations.push(reloc);
        }
    }

    /// Test-only reference for `apply_jump_transitions`: the pre-batching
    /// algorithm, one transition at a time from the back of the section
    /// (so every transition sees original coordinates for everything in
    /// front of it), each an in-place splice plus a full `shift_after`.
    #[cfg(test)]
    fn apply_jump_transitions_sequential(
        &mut self,
        sec_idx: usize,
        actions: &[(usize, JumpAction)],
    ) {
        let mut order: Vec<(usize, bool)> = actions
            .iter()
            .map(|(j, a)| (*j, matches!(a, JumpAction::Shrink)))
            .collect();
        order.sort_unstable_by_key(|&(j, _)| {
            std::cmp::Reverse(self.sections[sec_idx].jumps[j].offset)
        });
        for (j, shrink) in order {
            let jump = &self.sections[sec_idx].jumps[j];
            let (offset, old_len, long_len, is_conditional, op) = (
                jump.offset,
                jump.len,
                jump.long_len,
                jump.is_conditional,
                jump.prefixes,
            );
            let (target, target_addend) = (jump.target.clone(), jump.target_addend);
            let reloc_pos = (if is_conditional {
                offset + 2
            } else {
                offset + 1
            } + op) as u64;
            let data = &mut self.sections[sec_idx].data;
            if shrink {
                if is_conditional {
                    data[offset + op] = 0x70 + (data[offset + op + 1] - 0x80);
                } else {
                    data[offset + op] = 0xEB;
                }
                data[offset + op + 1] = 0;
                data.drain(offset + op + 2..offset + old_len);
                self.sections[sec_idx]
                    .relocations
                    .retain(|r| r.offset != reloc_pos);
                self.shift_after(sec_idx, offset + 1, 2 + op as i64 - old_len as i64, None);
                let jump = &mut self.sections[sec_idx].jumps[j];
                jump.relaxed = true;
                jump.can_grow = true;
                jump.len = 2 + op;
            } else {
                let grow = long_len - old_len;
                if is_conditional {
                    let cc = data[offset + op] - 0x70;
                    data.splice(
                        offset + op + 2..offset + op + 2,
                        std::iter::repeat_n(0u8, grow),
                    );
                    data[offset + op] = 0x0f;
                    data[offset + op + 1] = 0x80 + cc;
                } else {
                    data.splice(
                        offset + op + 2..offset + op + 2,
                        std::iter::repeat_n(0u8, grow),
                    );
                    data[offset + op] = 0xE9;
                }
                self.shift_after(sec_idx, offset + 1, grow as i64, None);
                let rel16 = near_field_is_rel16(long_len, is_conditional, op);
                self.sections[sec_idx].relocations.push(ElfRelocation {
                    offset: reloc_pos,
                    symbol: target,
                    reloc_type: if rel16 {
                        A::reloc_pc16().expect("rel16 branch without architecture relocation")
                    } else {
                        A::reloc_pc32()
                    },
                    addend: if rel16 { -2 } else { -4 } + target_addend,
                    diff_symbol: None,
                    patch_size: if rel16 { 2 } else { 4 },
                });
                let jump = &mut self.sections[sec_idx].jumps[j];
                jump.relaxed = false;
                jump.len = long_len;
            }
        }
    }

    /// Offset and source position of label `target` if it is defined in
    /// `sec_idx`: a named label, or a numeric `Nb`/`Nf` reference resolved
    /// from `from`, the offset of the jump that names it. Asked once per
    /// jump, by `bind_jumps`; the answer then moves with the label
    /// (`JumpInfo::target_at`).
    ///
    /// A numeric reference names one definition for good: `Nb` the last one
    /// written in front of the jump, `Nf` the first one behind it. Of
    /// several at one offset that is the last, or the first, in the source
    /// -- not any of them: padding that later grows between two `1:` moves
    /// them apart, and the jump has to follow the one it named. Edits never
    /// reorder records, so the choice made here stays the right one.
    fn locate_jump_target(&self, target: &str, from: u64, sec_idx: usize) -> Option<(u64, u64)> {
        if let Some(&(sec, off)) = self.label_positions.get(target) {
            let seq = self.label_seq.get(target).copied().unwrap_or(0);
            return (sec == sec_idx).then_some((off, seq));
        }
        let (num, direction) = target.split_at(target.len().checked_sub(1)?);
        if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let here = self
            .numeric_label_positions
            .get(num)?
            .iter()
            .enumerate()
            .filter(|&(_, &(sec, _))| sec == sec_idx);
        // Definitions are recorded in source order: the index breaks ties.
        let (index, off) = match direction {
            "b" => here
                .filter(|&(_, &(_, off))| off <= from)
                .map(|(i, &(_, off))| (i, off))
                .max_by_key(|&(i, off)| (off, i))?,
            "f" => here
                .filter(|&(_, &(_, off))| off > from)
                .map(|(i, &(_, off))| (i, off))
                .min_by_key(|&(i, off)| (off, i))?,
            _ => return None,
        };
        let seq = self
            .numeric_label_seq
            .get(num)
            .and_then(|seqs| seqs.get(index))
            .copied()
            .unwrap_or(0);
        Some((off, seq))
    }

    /// Decide which short jumps in `sec_idx` must grow, in one sequential
    /// sweep over the current layout -- GNU as's `relax_segment` order.
    ///
    /// GAS visits frags in address order carrying the growth so far
    /// (`stretch`): an item's address is updated before it is sized, so a
    /// BACKWARD target (and every alignment in between) already reflects
    /// this pass's growth, while a FORWARD target is its old address plus
    /// `stretch` -- without the stretch when it is positive and an
    /// alignment or `.org` lies in between (`relax_frag`'s relax regions:
    /// the padding may absorb it, so the reach is not overestimated). Deciding every jump against the pass's starting snapshot
    /// instead sees stale padding: a loop back-edge across a `.p2align N,,M`
    /// whose padding shrinks once an earlier jump grows was grown on the
    /// snapshot's larger distance and, jumps never shrinking again, kept
    /// long -- a larger fixed point than GAS's (RX-1: sqlite shell.c
    /// `do_meta_command` +16 bytes, `qrfEqpRender` +8).
    ///
    /// The sweep is virtual (the section is edited once per pass, by the
    /// caller). An item's value in this pass is its offset plus the growth
    /// of the items visited before it that precede it -- by offset, and at
    /// equal offsets by source position, the `shift_after` tie rule.
    /// Alignment markers are re-padded at their new offset (max-skip
    /// included), `.org` markers against their label's new position; a
    /// tight-loop marker (an lccc policy with no GAS counterpart, sized from
    /// the very spans being decided) keeps its padding here and is
    /// re-derived by the physical fixup after the pass.
    ///
    /// Sound and terminating: jumps only grow, so passes are bounded; the
    /// pass that grows nothing starts from markers the fixup made
    /// consistent, keeps a zero stretch, and therefore checks every short
    /// jump against the true layout.
    ///
    /// `settled_before`: nothing in front of this offset has changed since
    /// a sweep last passed it without growing anything there (0 = sweep the
    /// whole section). The sweep then starts `SHORT_REACH` in front of it,
    /// with no growth so far, and decides exactly what the whole sweep
    /// would: an item it skips sees no stretch (nothing in front of it
    /// changes either), and
    ///
    /// * a short jump reaches at most 130 bytes forward, so its target lies
    ///   in front of the first change and has not moved -- unless the jump
    ///   carries an addend, whose label can be anywhere;
    /// * an alignment in front of the first change stands where the last
    ///   fixup padded it;
    /// * an `.org` is padded up to a label that can be anywhere.
    ///
    /// So the sweep also starts no later than the first short jump with an
    /// addend and the first `.org`. Relaxation settles a section front to
    /// back; without this every pass walked the settled front again.
    fn plan_jump_growth(&self, sec_idx: usize, settled_before: usize) -> Vec<usize> {
        /// More than a rel8 displacement spans, either way, with the
        /// longest short form in front of it.
        const SHORT_REACH: usize = 256;
        enum Item {
            Marker(usize),
            Jump(usize),
        }
        let sec = &self.sections[sec_idx];
        let mut from = settled_before.saturating_sub(SHORT_REACH);
        if from > 0 {
            let far_jumps = sec
                .jumps
                .iter()
                .filter(|j| j.relaxed && j.can_grow && j.target_addend != 0)
                .map(|j| j.offset);
            let orgs = sec
                .align_markers
                .iter()
                .filter(|m| matches!(m.kind, AlignMarkerKind::Org { .. }))
                .map(|m| m.offset);
            from = far_jumps.chain(orgs).fold(from, usize::min);
        }
        let mut items: Vec<(usize, u8, u64, Item)> = Vec::new();
        for (i, m) in sec.align_markers.iter().enumerate() {
            if m.offset >= from {
                items.push((m.offset, 0, m.seq, Item::Marker(i)));
            }
        }
        for (i, j) in sec.jumps.iter().enumerate() {
            if j.relaxed && j.can_grow && j.offset >= from {
                items.push((j.offset, 1, 0, Item::Jump(i)));
            }
        }
        // A marker at a jump's offset is its (empty) leading padding.
        items.sort_by_key(|&(off, rank, seq, _)| (off, rank, seq));
        // Every marker opens a GAS relax region (`rs_align*`/`rs_org` frag;
        // the tight-loop marker stands for a `.p2align`). Only the regions
        // behind a jump are asked for, and the jumps come in offset order,
        // so `next_region` walks the list once.
        let mut regions: Vec<(usize, u64)> = sec
            .align_markers
            .iter()
            .filter(|m| m.offset >= from)
            .map(|m| (m.offset, m.seq))
            .collect();
        regions.sort_unstable();
        let mut next_region = 0;

        // Visited growth, in visiting order: (offset, marker seq or None for
        // a jump) and the running total of the deltas up to each entry.
        // Visiting order is (offset, markers-before-jump, seq), so the
        // entries preceding any label form a PREFIX: binary-searchable.
        let mut visited: Vec<(usize, Option<u64>)> = Vec::new();
        let mut cumulative: Vec<i64> = Vec::new();
        let mut stretch: i64 = 0;
        // New position of a label at `off` defined at source position `seq`:
        // growth inside a jump moves only what follows its opcode byte; a
        // marker's padding moves a label at its own offset only when the
        // label came later in the source.
        let moved = |visited: &[(usize, Option<u64>)], cumulative: &[i64], off: usize, seq: u64| {
            let before = visited.partition_point(|&(at, marker_seq)| {
                at < off || (at == off && marker_seq.is_some_and(|ms| ms < seq))
            });
            off as i64 + before.checked_sub(1).map_or(0, |i| cumulative[i])
        };
        let mut grow = Vec::new();
        for &(off, _, _, ref item) in &items {
            let here = off as i64 + stretch;
            match *item {
                Item::Jump(j_idx) => {
                    let jump = &sec.jumps[j_idx];
                    let Some((label_off, label_seq)) =
                        jump.target_at.map(|(at, seq)| (at as usize, seq))
                    else {
                        continue;
                    };
                    let target = if label_off > off {
                        // Not reached yet: GAS `relax_frag` assumes it moves
                        // by `stretch` too -- unless the stretch is positive
                        // and an alignment/`.org` (a new relax region) lies
                        // in between, which may absorb it; then it keeps its
                        // old position, and a jump whose target would fall
                        // behind its displacement byte does not grow.
                        let old = label_off as i64 + jump.target_addend;
                        while regions.get(next_region).is_some_and(|&(m, _)| m <= off) {
                            next_region += 1;
                        }
                        let crosses = regions.get(next_region).is_some_and(|&(m, ms)| {
                            m < label_off || (m == label_off && label_seq > ms)
                        });
                        if stretch < 0 || !crosses {
                            old + stretch
                        } else if old < here + jump.len as i64 - 1 {
                            continue;
                        } else {
                            old
                        }
                    } else {
                        moved(&visited, &cumulative, label_off, label_seq) + jump.target_addend
                    };
                    let disp = target - (here + 2 + jump.prefixes as i64);
                    if !(-128..=127).contains(&disp) {
                        let delta = (jump.long_len - jump.len) as i64;
                        stretch += delta;
                        visited.push((off, None));
                        cumulative.push(stretch);
                        grow.push(j_idx);
                    }
                }
                Item::Marker(m_idx) => {
                    let marker = &sec.align_markers[m_idx];
                    let needed = match &marker.kind {
                        AlignMarkerKind::Align {
                            align, max_skip, ..
                        } => {
                            if *align <= 1 {
                                continue;
                            }
                            let pad =
                                ((here as u64).div_ceil(*align) * *align - here as u64) as usize;
                            match max_skip {
                                Some(skip) if pad as u64 > *skip => 0,
                                _ => pad,
                            }
                        }
                        AlignMarkerKind::Org { label, addend, .. } => {
                            // GAS `rs_org`: the label's value is updated once
                            // reached this pass, else its old position (no
                            // stretch); a backwards `.org` keeps its padding.
                            // A numeric reference resolves through the same
                            // helper, so `1f` stretches like a named label
                            // instead of keeping its provisional padding. An
                            // unresolvable label keeps its padding here and is
                            // judged by the final verdict, which reports it.
                            let end = if label.is_empty() {
                                *addend
                            } else {
                                let Ok(label_off) =
                                    self.resolve_org_base(label, off as u64, sec_idx)
                                else {
                                    continue;
                                };
                                let l_seq =
                                    self.label_seq.get(label.as_str()).copied().unwrap_or(0);
                                let l_off = label_off as usize;
                                let reached = l_off < off || (l_off == off && l_seq < marker.seq);
                                if reached {
                                    moved(&visited, &cumulative, l_off, l_seq) + *addend
                                } else {
                                    l_off as i64 + *addend
                                }
                            };
                            if end < here {
                                continue;
                            }
                            (end - here) as usize
                        }
                        AlignMarkerKind::TightLoop { .. } => continue,
                    };
                    let delta = needed as i64 - marker.padding as i64;
                    if delta != 0 {
                        stretch += delta;
                        visited.push((off, Some(marker.seq)));
                        cumulative.push(stretch);
                    }
                }
            }
        }
        grow
    }

    /// Write the disp8 of every short jump in `sec_idx` from the current
    /// layout. Runs once relaxation is stable, and again after anything
    /// later removes bytes from a code section (a shrinking `.uleb128`),
    /// which moves targets without touching the jumps.
    fn patch_short_jumps(&mut self, sec_idx: usize) -> Result<(), String> {
        // No tail materialisation: a jump is an instruction, and instruction
        // bytes are always materialised when pushed (see `push_bytes`), so
        // every patch below lands inside `data`.
        //
        // Two phases: resolve every relaxed jump under a shared borrow,
        // then apply patches and push relocations mutably.
        let mut patches: Vec<(usize, u8)> = Vec::new();
        let mut push_pc8: Vec<ElfRelocation> = Vec::new();
        for jump in self.sections[sec_idx].jumps.iter() {
            if !jump.relaxed {
                continue;
            }
            // A target the linker binds (`bind_jumps`) is no target here,
            // wherever its label stands.
            let target = jump.target_offset();
            // The mirrored position is the label's: every edit moved both.
            debug_assert_eq!(
                jump.target_at,
                jump.target_at.and_then(|_| self.locate_jump_target(
                    &jump.target,
                    jump.offset as u64,
                    sec_idx
                )),
                "target of the jump at {:#x} to `{}` was not moved with its label",
                jump.offset,
                jump.target
            );
            // Every relaxed/short-only jump ends with its rel8 field.
            // Use the recorded final instruction length rather than guessing
            // from the first prefix: multiple legacy prefixes are possible.
            let disp_at = jump.offset + jump.len - 1;
            let Some(target_off) = target else {
                // Unresolvable target (undefined/external). A short-only
                // branch (jecxz/loop: never relaxed BY the engine, hence
                // `can_grow == false`) has no long form to fall back on,
                // so GAS emits a real R_386_PC8/R_X86_64_PC8 relocation
                // (`jecxz undef32` -> disp 0xFF baked for REL, addend -1
                // for RELA). Encoders that already recorded one (x86-64
                // native jrcxz/loop carry a PC8_INTERNAL reloc, rewritten
                // to PC8 downstream) must not get a second: this pass runs
                // twice per assembly, so the scan doubles as the
                // already-pushed guard. Letting the jump fall through
                // instead would leave disp 0 with no reloc: a silent jump
                // into the next instruction.
                // `disp_at` (computed above, before the target split):
                // the same prefix-adjusted displacement position.
                if !jump.can_grow
                    && !self.sections[sec_idx]
                        .relocations
                        .iter()
                        .any(|r| r.offset == disp_at as u64)
                {
                    let Some(pc8) = A::reloc_pc8() else {
                        return Err(format!(
                            "cannot resolve short jump to undefined symbol {}",
                            jump.target
                        ));
                    };
                    push_pc8.push(ElfRelocation {
                        offset: disp_at as u64,
                        symbol: jump.target.clone(),
                        reloc_type: pc8,
                        // Wrapping: a source addend of i64::MIN is not a
                        // legal ELF addend, but it must truncate through
                        // emission like any other out-of-field value, never
                        // panic the assembler (the encoder's `add_relocation`
                        // treats its own addend fold with the same care).
                        addend: jump.target_addend.wrapping_sub(1),
                        diff_symbol: None,
                        patch_size: 1,
                    });
                }
                continue;
            };
            // The displacement is relative to the end of the instruction.
            let end_of_instr = disp_at as i64 + 1;
            let disp = target_off as i64 - end_of_instr as i64;
            // A surviving short jump must be representable exactly. Out
            // of range, a short-only branch is unencodable and GAS errors
            // (`value of N too large for field of 1 byte`); panicking
            // the assembler instead is never acceptable.
            if !(-128..=127).contains(&disp) {
                return Err(Self::pc8_range_error(disp, disp_at as u64));
            }
            patches.push((disp_at, disp as u8));
        }
        for (off, byte) in patches {
            self.sections[sec_idx].write_bytes_at(off, &[byte])?;
        }
        self.sections[sec_idx].relocations.extend(push_pc8);
        Ok(())
    }

    /// Recompute each section's header alignment from the FINAL marker
    /// decisions. Ordinary `.p2align`/`.balign` carry fixed textual
    /// alignments (matching GAS, including the 2^63 non-recording case);
    /// tight markers contribute the bucket their last fixup sweep
    /// resolved (`tight_resolved_align`), or nothing after a reject.
    fn reconcile_section_alignments(&mut self) {
        for section in &mut self.sections {
            let mut alignment = 1u64;
            for marker in &section.align_markers {
                match &marker.kind {
                    AlignMarkerKind::Align { align, .. } => {
                        if *align > alignment && *align < 1u64 << 63 {
                            alignment = *align;
                        }
                    }
                    AlignMarkerKind::TightLoop { .. } => {
                        if let Some(a) = marker.tight_resolved_align {
                            alignment = alignment.max(a);
                        }
                    }
                    AlignMarkerKind::Org { .. } => {}
                }
            }
            section.alignment = alignment;
        }
    }

    /// Re-pad every alignment/`.org`/tight-loop marker of `sec_idx` against
    /// the current layout, front to back.
    ///
    /// Each marker's decision depends on its offset AFTER the markers before
    /// it were re-padded, so the sweep is sequential -- but applying each
    /// padding change on the spot (`splice` + a full `shift_after` remap of
    /// every label, relocation, jump, marker and deferred record, with a
    /// string-keyed `label_seq` lookup per label) made one sweep
    /// O(markers x records).  At -O2 the torture source memclr.c spends
    /// ~80 s here.  The edits are instead queued (`PadEdit`, in ORIGINAL
    /// coordinates) and every position the sweep needs is read through the
    /// queue's prefix-sum map; one rebuild + one remap applies them.
    ///
    /// Why that is the same edit: re-padding moves exactly the records
    /// after the run's end under `shift_after`'s tie rule, i.e. the up-set
    /// `(offset, seq) > (end, marker.seq)` (byte-bearing records -- `seq`
    /// `None` -- move at equality).  Such shifts preserve the relative order
    /// of all records, so "after edit k" can be decided in original
    /// coordinates, and because the markers are visited in that same order
    /// the queued anchors are sorted: the edits a position has passed form
    /// a prefix.  A queue whose next anchor would break the sort (not
    /// produced by any known input) is flushed first, so the result stays
    /// exact regardless.
    fn fixup_alignment_markers(&mut self, sec_idx: usize) -> Result<(), String> {
        self.fixup_alignment_markers_behind(sec_idx, 0).map(drop)
    }

    /// `fixup_alignment_markers` for a section whose records in front of
    /// `unchanged_before` stand where the last sweep left them. Returns the
    /// offset of the first marker it re-pads.
    ///
    /// An alignment's padding is a function of its offset alone, so one
    /// that has not moved and has no re-padded marker in front of it in
    /// this sweep keeps what it has, and is passed over. `.org` and
    /// tight-loop markers are always decided: theirs depends on labels and
    /// jumps that can be anywhere.
    fn fixup_alignment_markers_behind(
        &mut self,
        sec_idx: usize,
        unchanged_before: usize,
    ) -> Result<Option<usize>, String> {
        if self.sections[sec_idx].align_markers.is_empty() {
            return Ok(None);
        }
        // A NOBITS section never needs this sweep: its padding is held as a
        // size (`pad_fill`), and nothing in it can move, because jump
        // relaxation only rewrites executable sections. Rebuilding a run here
        // would turn a held size into bytes -- 2^40 of them for a `.p2align 40`
        // in `.bss`, which is legal and free.
        if self.sections[sec_idx].section_type == SHT_NOBITS {
            return Ok(None);
        }

        // Sort by offset to ensure front-to-back processing
        self.sections[sec_idx]
            .align_markers
            .sort_by_key(|m| m.offset);

        // Back-edge candidates per tight-loop header (jump indices).  Jumps
        // are only moved by this sweep, never added or resized, so the
        // index is built once and kept on the section; building it for
        // every sweep cloned and hashed every target name once per
        // relaxation pass.
        let mut jumps_by_target = self.sections[sec_idx]
            .jumps_by_target
            .take()
            .unwrap_or_default();
        if jumps_by_target.is_empty()
            && self.sections[sec_idx]
                .align_markers
                .iter()
                .any(|m| matches!(m.kind, AlignMarkerKind::TightLoop { .. }))
        {
            for (j, jump) in self.sections[sec_idx].jumps.iter().enumerate() {
                jumps_by_target
                    .entry(jump.target.clone())
                    .or_default()
                    .push(j);
            }
        }

        let mut queue = PadQueue::default();
        // Offset of the first marker this sweep re-pads.
        let mut first_repad: Option<usize> = None;
        let mut marker_idx = 0;
        loop {
            if marker_idx >= self.sections[sec_idx].align_markers.len() {
                break;
            }
            let (orig_offset, marker_seq) = {
                let m = &self.sections[sec_idx].align_markers[marker_idx];
                (m.offset, m.seq)
            };
            if first_repad.is_none()
                && orig_offset < unchanged_before
                && matches!(
                    self.sections[sec_idx].align_markers[marker_idx].kind,
                    AlignMarkerKind::Align { .. }
                )
            {
                marker_idx += 1;
                continue;
            }
            let current_offset = queue.map(orig_offset as u64, Some(marker_seq)) as usize;
            let kind = self.sections[sec_idx].align_markers[marker_idx]
                .kind
                .clone();
            // Set by the tight arm below; persisted on the marker AFTER the
            // padding run is rebuilt so the last sweep's decision (which may
            // flip accept -> reject when a deferred skip grows the body) is
            // the only one that reaches the section-alignment reconciliation.
            let mut tight_resolved_align: Option<u64> =
                self.sections[sec_idx].align_markers[marker_idx].tight_resolved_align;

            let needed_end = match &kind {
                AlignMarkerKind::Align { align, .. } => {
                    let a = *align;
                    if a <= 1 {
                        marker_idx += 1;
                        continue;
                    }
                    // Overflow-safe round-up (an alignment of 2^63 from a
                    // GAS-clamped exponent makes the mask form wrap).
                    (current_offset as u64).div_ceil(a) * a
                }
                AlignMarkerKind::Org {
                    label,
                    addend,
                    fill: _,
                } => {
                    if label.is_empty() {
                        *addend as u64
                    } else if let Some(&(l_sec, l_off)) = self.label_positions.get(label.as_str()) {
                        if l_sec == sec_idx {
                            let l_seq = self.label_seq.get(label.as_str()).copied().unwrap_or(0);
                            let l_off = queue.map(l_off, Some(l_seq));
                            (l_off as i64 + *addend) as u64
                        } else {
                            marker_idx += 1;
                            continue;
                        }
                    } else {
                        marker_idx += 1;
                        continue;
                    }
                }
                AlignMarkerKind::TightLoop { header } => {
                    // The decision is re-derived on EVERY fixup sweep
                    // (deferred `.skip` resolution can grow a span that
                    // was measured earlier), so a rejection must collapse
                    // any padding a previous sweep inserted: it yields the
                    // marker's own offset (needed padding 0) and the common
                    // splice path below then removes the stale NOP run.
                    let bucket =
                        match self.tight_loop_bucket(sec_idx, header, &queue, &jumps_by_target) {
                            Ok(align) => Some(align),
                            Err(why) => {
                                if std::env::var("CCC_DEBUG_TIGHT").is_ok() {
                                    lccc::cli::stderr_line(format_args!(
                                        "[TIGHT] sec{sec_idx} header={header} reject={why}"
                                    ));
                                }
                                None
                            }
                        };
                    // The tight-loop tier asks for an UNCONDITIONAL alignment,
                    // so without a bound it may insert up to `align - 1` bytes
                    // of NOP padding — and that padding sits in the
                    // FALL-THROUGH path of the aligned block, so it is
                    // EXECUTED, not merely fetched.
                    //
                    // Measured (glibc_strstr, x86-64-v3, 2026-12-30): the
                    // inner Horspool loop header needed 56 bytes of 64-byte
                    // alignment, and the enclosing loop header falls through
                    // into it, so the 56 NOP bytes ran once per outer
                    // iteration — 5.1 G of the program's 21.9 G instructions
                    // (23%) for nothing.  GCC 16.2 caps every alignment at
                    // `ASM_OUTPUT_MAX_SKIP_ALIGN` (15 bytes) for exactly this
                    // reason; Clang aligns to 16.
                    //
                    // The same bound applies here, so the tight tier aligns
                    // only when the padding is cheap.  The ordinary scalar
                    // cascade markers that follow this one still apply, so a
                    // skipped tight alignment degrades to GCC's 16/8 cascade
                    // instead of to no alignment at all.
                    //
                    // The cap is checked HERE, before the `[TIGHT]` dump, so
                    // the dump reports the FINAL decision (reject=max_skip
                    // when the padding is too large, align=N when it is not)
                    // — the test and the section-header reconciliation both
                    // read this value.
                    let capped_bucket = bucket.and_then(|align| {
                        let needed = (current_offset as u64).div_ceil(align) * align
                            - current_offset as u64;
                        if needed > crate::passes::loop_align::TIGHT_LOOP_MAX_SKIP_BYTES {
                            if std::env::var("CCC_DEBUG_TIGHT").is_ok() {
                                lccc::cli::stderr_line(format_args!(
                                    "[TIGHT] sec{sec_idx} header={header} reject=max_skip"
                                ));
                            }
                            None
                        } else {
                            Some(align)
                        }
                    });
                    // Record this sweep's bucket (None on reject); the
                    // section header alignment is reconciled after the
                    // fixed point so a later reject revokes the raise.
                    tight_resolved_align = capped_bucket;
                    // None: keep/restore zero padding; the ordinary scalar
                    // cascade markers following this one still apply.
                    capped_bucket.map_or(current_offset as u64, |align| {
                        (current_offset as u64).div_ceil(align) * align
                    })
                }
            };

            let mut needed_padding = needed_end.saturating_sub(current_offset as u64) as usize;
            // Re-evaluate the max-skip against the RELAXED offset: the skip
            // decision is a function of the padding actually required at the
            // final layout, not the pre-relaxation one.
            if let AlignMarkerKind::Align {
                max_skip: Some(skip),
                ..
            } = &kind
            {
                if needed_padding as u64 > *skip {
                    needed_padding = 0;
                }
            }
            // The tight-loop tier asks for an UNCONDITIONAL alignment, so
            // without a bound it may insert up to `align - 1` bytes of NOP
            // padding — and that padding sits in the FALL-THROUGH path of
            // the aligned block, so it is EXECUTED, not merely fetched.
            //
            // Relaxation only ever shrinks code, so the regenerated run can
            // grow past the original apply-time check (a `.p2align 29` in
            // .text whose offset moves down wants up to 512 MiB of NOPs).
            // Refuse before `vec![..]` materializes it — same deterministic
            // ceiling as the initial apply.  The message names the actual
            // directive kind (an `.org` marker regenerates the same way).
            if needed_padding > crate::backend::elf::MAX_DIRECTIVE_FILL {
                let what = match &kind {
                    AlignMarkerKind::Org { .. } => ".org",
                    AlignMarkerKind::Align { .. } => ".align",
                    AlignMarkerKind::TightLoop { .. } => ".lccc_tight_loop",
                };
                return Err(format!(
                    "{what}: regenerating {needed_padding} bytes of padding exceeds the {}-byte directive limit",
                    crate::backend::elf::MAX_DIRECTIVE_FILL
                ));
            }
            let existing_padding = self.sections[sec_idx].align_markers[marker_idx].padding;
            // Budget: charge only the NET growth — the original run was
            // charged at apply time, and shrink-then-regrow cycles in the
            // relaxation fixed point must not pay twice for one final run.
            self.charge_fill(needed_padding.saturating_sub(existing_padding))?;

            if needed_padding != existing_padding {
                first_repad.get_or_insert(current_offset);
                // The whole run is written again (`padding_run`).
                let new_bytes = self.padding_run(sec_idx, marker_idx, needed_padding)?;
                debug_assert_eq!(new_bytes.len(), needed_padding);
                let current_len = queue.len_after(self.sections[sec_idx].cursor_usize());
                if current_offset + existing_padding <= current_len {
                    // Anchor the shift at the run's END. When the run was
                    // empty, END is the marker itself, and source order
                    // decides which labels precede the padding.
                    let edit = PadEdit {
                        start: orig_offset,
                        old_len: existing_padding,
                        bytes: new_bytes,
                        at: (orig_offset + existing_padding) as u64,
                        seq: marker_seq,
                    };
                    // Reference mode (tests): the queue stays empty, so its
                    // map is the identity, and every rewrite lands at once.
                    #[cfg(test)]
                    if SEQUENTIAL_EDITS.get() {
                        self.apply_padding_edit_sequential(sec_idx, edit);
                    } else {
                        self.enqueue_padding_edit(
                            sec_idx,
                            marker_idx,
                            existing_padding,
                            &mut queue,
                            edit,
                        );
                    }
                    #[cfg(not(test))]
                    self.enqueue_padding_edit(
                        sec_idx,
                        marker_idx,
                        existing_padding,
                        &mut queue,
                        edit,
                    );
                }
            }
            // Persist the adjusted size so repeated fixup passes are idempotent.
            self.sections[sec_idx].align_markers[marker_idx].padding = needed_padding;
            if matches!(kind, AlignMarkerKind::TightLoop { .. }) {
                self.sections[sec_idx].align_markers[marker_idx].tight_resolved_align =
                    tight_resolved_align;
            }

            marker_idx += 1;
        }
        self.flush_padding_edits(sec_idx, &mut queue);
        self.sections[sec_idx].jumps_by_target = Some(jumps_by_target);
        Ok(first_repad)
    }

    /// The alignment a tight-loop marker asks for in the layout the queued
    /// edits lead to, or why it asks for none.
    ///
    /// It is the bucket of the loop's exact encoded span: header label to
    /// the end of the first branch jumping back to it (the latch), which is
    /// precisely the body GCC's `align_tight_loops` measures with
    /// `ix86_min_insn_size`.
    fn tight_loop_bucket(
        &self,
        sec_idx: usize,
        header: &str,
        queue: &PadQueue,
        jumps_by_target: &FxHashMap<String, Vec<usize>>,
    ) -> Result<u64, &'static str> {
        let Some(&(h_sec, h_off)) = self.label_positions.get(header) else {
            return Err("unresolved-header");
        };
        if h_sec != sec_idx {
            return Err("cross-section");
        }
        let h_seq = self.label_seq.get(header).copied().unwrap_or(0);
        let h_off = queue.map(h_off, Some(h_seq));
        let jumps = &self.sections[sec_idx].jumps;
        let Some((jump_off, jump_len)) = jumps_by_target
            .get(header)
            .into_iter()
            .flatten()
            .map(|&j| (queue.map(jumps[j].offset as u64, None), jumps[j].len))
            .filter(|&(off, _)| off >= h_off)
            .min_by_key(|&(off, _)| off)
        else {
            return Err("no-backedge");
        };
        let size = (jump_off as usize + jump_len).saturating_sub(h_off as usize);
        let Some(log2) = tight_bucket_log2(size as u64) else {
            return Err(if size == 0 { "empty" } else { "span>64" });
        };
        let align = 1u64 << log2;
        // The `[TIGHT]` dump is emitted by the callers, which apply the
        // max-skip cap before reporting — this function only computes the
        // raw bucket.
        Ok(align)
    }

    /// Queue one padding rewrite of `fixup_alignment_markers`, flushing
    /// first when its anchor would break the queue's sort order.
    fn enqueue_padding_edit(
        &mut self,
        sec_idx: usize,
        marker_idx: usize,
        existing_padding: usize,
        queue: &mut PadQueue,
        edit: PadEdit,
    ) {
        #[cfg(test)]
        let forced = PAD_QUEUE_FORCE_FALLBACK.get() && !queue.edits.is_empty();
        #[cfg(not(test))]
        let forced = false;
        if !forced && queue.accepts(&edit) {
            queue.push(edit);
            return;
        }
        #[cfg(test)]
        PAD_QUEUE_FALLBACKS.set(PAD_QUEUE_FALLBACKS.get() + 1);
        self.flush_padding_edits(sec_idx, queue);
        // The flush remapped this marker like every other record, so its
        // offset is now the one `fixup_alignment_markers` computed through
        // the queue, which the empty queue maps to itself.
        let m = &self.sections[sec_idx].align_markers[marker_idx];
        let edit = PadEdit {
            start: m.offset,
            at: (m.offset + existing_padding) as u64,
            ..edit
        };
        queue.push(edit);
    }

    /// Test-only reference for the queued padding rewrite: splice the run
    /// in place and `shift_after` its END with the marker's source position
    /// as the tie, exactly the pre-batching edit.
    #[cfg(test)]
    fn apply_padding_edit_sequential(&mut self, sec_idx: usize, edit: PadEdit) {
        let delta = edit.bytes.len() as i64 - edit.old_len as i64;
        self.sections[sec_idx]
            .data
            .splice(edit.start..edit.start + edit.old_len, edit.bytes);
        self.shift_after(sec_idx, edit.at as usize, delta, Some(edit.seq));
    }

    /// Apply the queued padding rewrites of `fixup_alignment_markers` in one
    /// rebuild of the section bytes and one remap of its records.
    fn flush_padding_edits(&mut self, sec_idx: usize, queue: &mut PadQueue) {
        if queue.edits.is_empty() {
            return;
        }
        let q = std::mem::take(queue);
        let old = std::mem::take(&mut self.sections[sec_idx].data);
        let grown = q.cum.last().copied().unwrap_or(0).max(0) as usize;
        let mut data = Vec::with_capacity(old.len() + grown);
        let mut cursor = 0usize;
        for e in &q.edits {
            data.extend_from_slice(&old[cursor..e.start]);
            data.extend_from_slice(&e.bytes);
            cursor = e.start + e.old_len;
        }
        data.extend_from_slice(&old[cursor..]);
        self.sections[sec_idx].data = data;
        self.remap_offsets(sec_idx, |off| q.ties_at(off), |off, seq| q.map(off, seq));
    }

    // ─── What the whole input made of a symbol ────────────────────────
    //
    // GAS binds references after it has read the file, so a `.globl`,
    // `.weak`, `.type` or visibility directive counts wherever it stands:
    // before the label, after it, or after the last reference. Every
    // decision that keeps or drops a relocation therefore asks these
    // predicates, at layout time, and none looks at the binding a symbol
    // had when its label was defined.

    /// `.hidden a, b` and its siblings. A symbol's visibility only ever
    /// narrows: GAS (`obj_elf_visibility`) applies a directive when the
    /// symbol has none yet or the new one is at least as restrictive --
    /// internal, then hidden, then protected, which is their numeric order
    /// -- and warns otherwise. The directives used to be ranked hidden,
    /// protected, internal where the binding was decided and the other way
    /// round where the symbol was written, so `.hidden f` + `.protected f`
    /// came out protected: visible to other components after all.
    fn set_visibility(&mut self, names: &str, visibility: u8) {
        for name in symbol_names(names) {
            match self.pending_visibility.get(&name).copied() {
                Some(current) if current != STV_DEFAULT && visibility > current => {
                    lccc::cli::stderr_line(format_args!(
                        "warning: visibility of `{name}' is already `{}'",
                        if current == STV_HIDDEN {
                            "hidden"
                        } else {
                            "internal"
                        }
                    ));
                }
                _ => {
                    self.pending_visibility.insert(name, visibility);
                }
            }
        }
    }

    /// A numeric reference (`1b`, `23f`): always a local label.
    fn is_numeric_label_ref(name: &str) -> bool {
        match name.as_bytes() {
            [digits @ .., b'b' | b'f'] => {
                !digits.is_empty() && digits.iter().all(u8::is_ascii_digit)
            }
            _ => false,
        }
    }

    /// The name whose directives say how `name` is bound: itself, or, for
    /// the versioned name a `.symver` creates (`foo@VERS_1`, `foo@@VERS_2`),
    /// the symbol it versions. Such a name is that symbol under another
    /// spelling and inherits its binding (the symbol table writes it so);
    /// a `.set` alias is a symbol of its own and answers for itself.
    /// Without this `call foo` behind `.symver foo, foo@VERS_1, remove`,
    /// which is retargeted at `foo@VERS_1`, was resolved in place although
    /// `foo` is global.
    fn binding_owner<'a>(&'a self, name: &'a str) -> &'a str {
        if name.contains('@')
            && let Some(versioned) = self.aliases.get(name)
        {
            return versioned;
        }
        name
    }

    /// The symbol is `STT_GNU_IFUNC`: its address is its resolver's, so no
    /// reference to it may be resolved here, not even a local one. The
    /// linker sends each through the PLT entry that calls the resolver.
    fn is_ifunc(&self, name: &str) -> bool {
        matches!(
            self.pending_types.get(self.binding_owner(name)),
            Some(SymbolKind::GnuIndirectFunction)
        )
    }

    /// A definition the linker cannot replace and need not see: neither
    /// `.globl` nor `.weak`, and not an ifunc. A PC-relative reference to it
    /// from its own section is a constant (GAS `S_FORCE_RELOC`).
    fn is_local_symbol(&self, name: &str) -> bool {
        Self::is_numeric_label_ref(name) || !self.is_nonfoldable_symbol(self.binding_owner(name))
    }

    /// Whether a `jmp`/`jcc` to `target`, a label of the jump's own section,
    /// is the layout's to resolve and to shorten, or the linker's.
    ///
    /// GAS `elf_symbol_resolved_in_segment_p` (tc-i386.c), which is asked
    /// when the section is laid out:
    ///
    /// * an ifunc goes through the PLT, always;
    /// * a weak symbol may be replaced by a strong definition at link time;
    /// * a global one may be preempted only through the PLT, so a jump
    ///   written `sym@PLT` is left to the linker unless the symbol's
    ///   visibility already rules preemption out, and a plain `jmp sym` is
    ///   resolved here (GAS does so unless it assembles with `-shared`);
    /// * anything else is local.
    fn jump_resolves_in_section(&self, target: &str, via_plt: bool) -> bool {
        if Self::is_numeric_label_ref(target) {
            return true;
        }
        let target = self.binding_owner(target);
        if self.is_ifunc(target) || self.pending_weaks.contains(target) {
            return false;
        }
        if !self.pending_globals.contains(target) {
            return true;
        }
        !via_plt
            || self
                .pending_visibility
                .get(target)
                .is_some_and(|&v| v != STV_DEFAULT)
    }

    /// The label a `.set name, label` stands at.
    ///
    /// GAS makes an equated symbol a symbol of its own at the place of what
    /// it is equated to, with its own binding: local unless a directive
    /// names *it*, whatever the original is. So a reference to the alias
    /// follows the rules for the alias, at the label's position -- the
    /// kernel's `SYM_FUNC_START_LOCAL_ALIAS(_key_expansion_128)` is a local
    /// one, and `call _key_expansion_128` from its own section a constant;
    /// `jmp` to a local alias of a weak function stays in this file.
    fn alias_label(&self, name: &str) -> Option<&str> {
        if self.label_positions.contains_key(name) {
            return None;
        }
        let mut current = self.aliases.get(name)?;
        for _ in 0..64 {
            if self.label_positions.contains_key(current.as_str()) {
                return Some(current);
            }
            current = self.aliases.get(current.as_str())?;
        }
        None
    }

    /// GAS `need_plt32_p`: on x86-64 a branch the linker resolves is marked
    /// `R_X86_64_PLT32` when its target is weak, undefined or global, and
    /// `PC32` when it is a local definition (an ifunc, or a label of another
    /// section).
    fn branch_wants_plt32(&self, target: &str) -> bool {
        let target = self.binding_owner(target);
        self.pending_weaks.contains(target)
            || self.pending_globals.contains(target)
            || !(self.label_positions.contains_key(target)
                || self.aliases.contains_key(target)
                || self.set_values.contains_key(target)
                || Self::is_numeric_label_ref(target))
    }

    // ─── Internal relocation resolution ───────────────────────────────

    /// Substitute a standalone `.` (current position) in a .set expression
    /// with a SYNTHETIC LABEL registered at the current offset. A frozen
    /// integer would be wrong: jump relaxation shrinks code AFTER this
    /// directive is seen, and GAS treats `.` as a label-valued expression
    /// that moves with the layout (verify_cpu measured 315 pre-relaxation
    /// vs GAS's 249 -- objtool then rejected head_64.o). Labels are kept
    /// consistent by relax_jumps/fixup_alignment_markers, so evaluating
    /// after layout yields the exact GAS value.
    fn substitute_dot(&mut self, expr: &str) -> Option<(usize, String)> {
        let sec_idx = self.current_section?;
        let offset = self.sections[sec_idx].cursor();
        let bytes = expr.as_bytes();
        let mut out = String::with_capacity(expr.len() + 24);
        let mut label_made = false;
        let mut label_name = String::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'.' {
                let prev_ok = i == 0
                    || !(bytes[i - 1].is_ascii_alphanumeric()
                        || bytes[i - 1] == b'_'
                        || bytes[i - 1] == b'.');
                let next_ok = i + 1 >= bytes.len()
                    || !(bytes[i + 1].is_ascii_alphanumeric()
                        || bytes[i + 1] == b'_'
                        || bytes[i + 1] == b'.');
                if prev_ok && next_ok {
                    if !label_made {
                        label_name = format!(".Ldotpos_{}_{}", sec_idx, offset);
                        self.place_label(&label_name, sec_idx, offset);
                        label_made = true;
                    }
                    out.push_str(&label_name);
                    i += 1;
                    continue;
                }
            }
            // Whole-character copy: a byte pushed as `char` would re-encode a
            // non-ASCII symbol name (`café`) as Latin-1 mojibake.
            crate::backend::asm_preprocess::push_char_at(&mut out, expr, &mut i);
        }
        Some((sec_idx, out))
    }

    /// `.set NAME, expr` / `.equ NAME, expr` (GAS `pseudo_set`).
    ///
    /// A constant is an ABS symbol; a bare symbol stays a textual alias
    /// (GAS copies the target's attributes, and folding `.set foo_alias,
    /// bar_fn` to an offset redirected calls to an absolute address -- the
    /// asm_label_alias regression); any other linear expression is captured
    /// here with [`Self::capture_set_operand`] (`set_exprs`) and finalised
    /// after layout. An expression whose operators need values that are
    /// still unknown (`(e - s) >> 1` with forward labels) is evaluated after
    /// layout in GAS's section algebra (`pending_set_exprs`).
    fn define_set(&mut self, alias: &str, target: &str) -> Result<(), String> {
        self.set_values.remove(alias);
        self.set_exprs.remove(alias);
        if self.pending_set_names.remove(alias) {
            self.pending_set_exprs.retain(|(a, _, _)| a != alias);
        }
        self.aliases.remove(alias);
        self.define_set_value(alias, target)
    }

    /// `define_set` for a name that has no value yet.
    fn define_set_value(&mut self, alias: &str, target: &str) -> Result<(), String> {
        use crate::backend::asm_expr::{SectionExpr, eval_section_expr, is_bare_symbol};
        let target = target.trim();
        if let Ok(val) = crate::backend::asm_expr::parse_integer_expr(target) {
            // A constant, with or without operators (`.set salign, 0x1000`,
            // `.equ N, 3*4+1`): an absolute symbol, whether or not a section
            // has been selected yet.
            self.set_values.insert(alias.to_string(), val);
            return Ok(());
        }
        if is_bare_symbol(target) {
            self.aliases.insert(alias.to_string(), target.to_string());
            return Ok(());
        }
        // `.` is this position: GAS defines `.set` before any section in
        // `.text`, and the synthetic label moves with relaxation.
        self.ensure_section()?;
        let (sec_idx, substituted) = self.substitute_dot(target).ok_or("no active section")?;
        match eval_section_expr(&substituted, |n| Ok(self.capture_set_operand(n, 0))) {
            Ok(v) if v.is_absolute() => {
                self.set_values.insert(alias.to_string(), v.constant);
            }
            Ok(v) => {
                self.set_exprs.insert(alias.to_string(), v);
            }
            Err(e) => {
                // Well-formed once every symbol is a number: only the values
                // are unknown yet, so evaluate after layout.
                eval_section_expr::<()>(&substituted, |_| Ok(SectionExpr::absolute(0)))
                    .map_err(|_| format!(".set {alias}, {target}: {e}"))?;
                self.pending_set_names.insert(alias.to_string());
                self.pending_set_exprs
                    .push((alias.to_string(), substituted, sec_idx));
            }
        }
        Ok(())
    }

    /// The value a `.set` operand has at this point: a constant or symbolic
    /// `.set` contributes its value as of now (a later redefinition does not
    /// change what was captured), a local textual alias its target, and
    /// every other name -- a label, which relaxation may still move, a
    /// global/weak symbol, or an external -- stays a named term.
    fn capture_set_operand(
        &self,
        name: &str,
        depth: u32,
    ) -> crate::backend::asm_expr::SectionExpr<String> {
        use crate::backend::asm_expr::SectionExpr;
        if let Some(&v) = self.set_values.get(name) {
            return SectionExpr::absolute(v);
        }
        if !self.is_nonfoldable_symbol(name) {
            if let Some(v) = self.set_exprs.get(name) {
                return v.clone();
            }
            if let Some(target) = self.aliases.get(name)
                && depth < 64
            {
                return self.capture_set_operand(target, depth + 1);
            }
        }
        SectionExpr::term(name.to_string(), 1)
    }

    fn is_global_or_weak(&self, name: &str) -> bool {
        self.pending_globals.contains(name) || self.pending_weaks.contains(name)
    }

    fn is_nonfoldable_symbol(&self, name: &str) -> bool {
        self.is_global_or_weak(name)
            || matches!(
                self.pending_types.get(name),
                Some(SymbolKind::GnuIndirectFunction)
            )
    }

    /// The final value of a captured `.set` value after layout, in terms of
    /// section indices (`Ok`) and the names that stay symbols: undefined
    /// externals and global/weak labels (GAS relocates against those by
    /// name). `Err` on a definition cycle.
    fn final_set_value(
        &self,
        v: &crate::backend::asm_expr::SectionExpr<String>,
        depth: u32,
    ) -> Result<crate::backend::asm_expr::SectionExpr<SetBase>, String> {
        use crate::backend::asm_expr::SectionExpr;
        let mut out = SectionExpr::absolute(v.constant);
        for (name, coeff) in v.terms() {
            let t = self.final_set_name(name, depth)?;
            out = out.add_scaled(t, *coeff);
        }
        Ok(out)
    }

    fn final_set_name(
        &self,
        name: &str,
        depth: u32,
    ) -> Result<crate::backend::asm_expr::SectionExpr<SetBase>, String> {
        use crate::backend::asm_expr::SectionExpr;
        if depth > 64 {
            return Err(format!("symbol `{name}' is defined in terms of itself"));
        }
        if let Some(&v) = self.set_values.get(name) {
            return Ok(SectionExpr::absolute(v));
        }
        if let Some(v) = self.set_exprs.get(name) {
            return self.final_set_value(v, depth + 1);
        }
        if let Some(target) = self.aliases.get(name) {
            return self.final_set_name(target, depth + 1);
        }
        if let Some(&(sec, off)) = self.label_positions.get(name) {
            return Ok(if self.is_nonfoldable_symbol(name) {
                SectionExpr::term(SetBase::Sym(name.to_string()), 1)
            } else {
                SectionExpr::at(SetBase::Sec(sec), off as i64)
            });
        }
        if let Some(&sec) = self.section_map.get(name) {
            return Ok(SectionExpr::at(SetBase::Sec(sec), 0));
        }
        Ok(SectionExpr::term(SetBase::Sym(name.to_string()), 1))
    }

    /// A data directive naming a LOCAL symbolic `.set` assembles the value
    /// the symbol has at this point (GAS: `.set v, v0; .long v; .set v, 7`
    /// relocates the first `.long` against v0), so substitute it here:
    /// `Some((symbol, minus-symbol, addend))`, or `None` for anything else.
    fn set_operand_at_use(&self, sym: &str) -> Option<(String, Option<String>, i64)> {
        if self.is_nonfoldable_symbol(sym) {
            return None;
        }
        let v = match (self.set_exprs.get(sym), self.aliases.get(sym)) {
            (Some(v), _) => v.clone(),
            (None, Some(t)) if crate::backend::asm_expr::is_bare_symbol(t) => {
                self.capture_set_operand(sym, 0)
            }
            _ => return None,
        };
        match v.terms() {
            [(a, 1)] => Some((a.clone(), None, v.constant)),
            [(a, 1), (b, -1)] | [(b, -1), (a, 1)] => Some((a.clone(), Some(b.clone()), v.constant)),
            _ => None,
        }
    }

    /// Late resolution: pending `.`-position .set expressions, then convert
    /// relocations against constant .set names into direct data patches.
    /// GAS semantics for `.set NAME, <constant>`: NAME becomes an ABSOLUTE
    /// symbol (st_shndx = SHN_ABS) with the constant as its value. It stays
    /// in the symbol table -- mkpiggy's `z_input_len = N` plus `.globl
    /// z_input_len` is scraped by the boot Makefile's ZOFFSET rule via nm,
    /// which broke when the constant fold swallowed the symbol entirely
    /// ("undefined reference to ZO_z_input_len" in header.S).
    /// The writer consumes abs_symbols in build_symbol_table.
    fn resolve_set_constants(&mut self) -> Result<(), String> {
        let pending = std::mem::take(&mut self.pending_set_exprs);
        self.pending_set_names.clear();
        for (alias, expr, _sec_idx) in pending {
            let v =
                crate::backend::asm_expr::eval_section_expr(&expr, |n| self.final_set_name(n, 0))
                    .map_err(|e| format!(".set {alias}: {e}"))?;
            self.publish_final_set(&alias, v)?;
        }
        let mut names: Vec<String> = self.set_exprs.keys().cloned().collect();
        names.sort_unstable();
        for alias in names {
            let captured = self.set_exprs[&alias].clone();
            let v = self
                .final_set_value(&captured, 0)
                .map_err(|e| format!(".set {alias}: {e}"))?;
            self.publish_final_set(&alias, v)?;
        }
        if self.set_values.is_empty() {
            return Ok(());
        }
        for sec_idx in 0..self.sections.len() {
            let mut remaining = Vec::new();
            let relocs = std::mem::take(&mut self.sections[sec_idx].relocations);
            for reloc in relocs {
                if reloc.diff_symbol.is_none() {
                    if let Some(&val) = self.set_values.get(&reloc.symbol) {
                        let v = val + reloc.addend;
                        let off = reloc.offset as usize;
                        let data = &mut self.sections[sec_idx].data;
                        match reloc.patch_size {
                            // A field-less marker (R_386_TLS_DESC_CALL).
                            0 => {}
                            1 => {
                                data[off] = v as u8;
                            }
                            2 => {
                                data[off..off + 2].copy_from_slice(&(v as i16).to_le_bytes());
                            }
                            8 => {
                                data[off..off + 8].copy_from_slice(&v.to_le_bytes());
                            }
                            _ => {
                                data[off..off + 4].copy_from_slice(&(v as i32).to_le_bytes());
                            }
                        }
                        continue;
                    }
                }
                remaining.push(reloc);
            }
            self.sections[sec_idx].relocations = remaining;
        }

        // GAS keeps `.set NAME, <constant>` in the symbol table as an
        // SHN_ABS symbol. Re-export every folded constant as a decimal
        // alias so the symbol-table builder's integer-alias branch emits
        // it; mkpiggy's `z_input_len = N` + `.globl z_input_len` is
        // scraped from nm output by the boot Makefile's ZOFFSET rule, and
        // swallowing it produced "undefined reference to ZO_z_input_len"
        // in header.S.
        // (An assembler-local name is no symbol of the object, constant
        // or not: `.set .Llen, end - start` used to leave an ABS `.Llen`.)
        for (name, val) in &self.set_values {
            if !name.starts_with(".L") && !self.aliases.contains_key(name) {
                self.aliases.insert(name.clone(), val.to_string());
            }
        }
        Ok(())
    }

    /// `v` with every defined label among its symbol terms (the global and
    /// weak ones [`Self::final_set_name`] keeps by name) replaced by its
    /// section plus offset: the value's position, independent of binding.
    /// An indirect function stays a symbol: what it stands for is decided
    /// when the program is loaded, so it is no place in its section
    /// (`ifunc - label` is relative to the symbol, `label - ifunc` cannot
    /// be resolved; see `resolve_internal_relocations`).
    fn fold_label_terms(
        &self,
        v: crate::backend::asm_expr::SectionExpr<SetBase>,
    ) -> crate::backend::asm_expr::SectionExpr<SetBase> {
        use crate::backend::asm_expr::SectionExpr;
        let mut folded = SectionExpr::absolute(v.constant);
        for (base, coeff) in v.terms() {
            let t = match base {
                SetBase::Sym(n) => match self.label_positions.get(n) {
                    Some(&(sec, off)) if !self.is_ifunc(n) => {
                        SectionExpr::at(SetBase::Sec(sec), off as i64)
                    }
                    _ => SectionExpr::term(base.clone(), 1),
                },
                SetBase::Sec(_) => SectionExpr::term(base.clone(), 1),
            };
            folded = folded.add_scaled(t, *coeff);
        }
        folded
    }

    /// Give a `.set` symbol its final value: a constant is an ABS symbol
    /// (relocations against it are patched by the caller), `section +
    /// offset` a symbol defined there like a label (LOCAL unless `.globl`),
    /// and `external + k` for a local symbol rewrites every relocation
    /// against it to the external (GAS emits no symbol for it).
    fn publish_final_set(
        &mut self,
        alias: &str,
        v: crate::backend::asm_expr::SectionExpr<SetBase>,
    ) -> Result<(), String> {
        let folded = self.fold_label_terms(v);
        self.set_exprs.remove(alias);
        let c = folded.constant;
        match folded.terms() {
            [] => {
                self.set_values.insert(alias.to_string(), c);
            }
            [(SetBase::Sec(sec), 1)] if c >= 0 => {
                let sec = *sec;
                self.place_label(alias, sec, c as u64);
            }
            [(SetBase::Sym(ext), 1)] if !self.is_global_or_weak(alias) => {
                let ext = ext.clone();
                for sec in &mut self.sections {
                    for r in &mut sec.relocations {
                        if r.symbol == alias {
                            r.symbol = ext.clone();
                            r.addend = r.addend.wrapping_add(c);
                        }
                    }
                }
            }
            // `X - (a place in section s)`, X an external symbol or a place
            // in another section: a field of `s` that holds it is relative
            // to its own place (GNU as `fixup_segment`: a subtrahend defined
            // in the fixup's section makes the fixup PC-relative --
            // `mov $(ext - here + 2), %eax` is `R_X86_64_PC32 ext+N`), and a
            // field anywhere else cannot hold it. Both are what
            // `resolve_internal_relocations` does with a difference, so the
            // relocations become differences: X minus the start of `s`.
            [(minuend, 1), (SetBase::Sec(sub), -1)] | [(SetBase::Sec(sub), -1), (minuend, 1)]
                if !self.is_global_or_weak(alias) =>
            {
                let minuend = match minuend {
                    SetBase::Sym(name) => name.clone(),
                    SetBase::Sec(sec) => self.sections[*sec].name.clone(),
                };
                let subtrahend = self.sections[*sub].name.clone();
                for sec in &mut self.sections {
                    for r in &mut sec.relocations {
                        if r.symbol == alias && r.diff_symbol.is_none() {
                            r.symbol = minuend.clone();
                            r.diff_symbol = Some(subtrahend.clone());
                            r.addend = r.addend.wrapping_add(c);
                        }
                    }
                }
            }
            _ => {
                let used = self.sections.iter().any(|s| {
                    s.relocations
                        .iter()
                        .any(|r| r.symbol == alias || r.diff_symbol.as_deref() == Some(alias))
                });
                if used {
                    // GNU as's wording for a difference: a place by its
                    // section, a symbol by its name (`can't resolve .text -
                    // xtrn`).
                    let name = |base: &SetBase| match base {
                        SetBase::Sym(symbol) => symbol.clone(),
                        SetBase::Sec(section) => self.sections[*section].name.clone(),
                    };
                    return Err(match folded.terms() {
                        [(a, 1), (b, -1)] | [(b, -1), (a, 1)] => {
                            format!("can't resolve {} - {}", name(a), name(b))
                        }
                        _ => format!(
                            "can't resolve `{}': its value is not a link-time address",
                            self.set_symbol_spelling(alias)
                        ),
                    });
                }
            }
        }
        Ok(())
    }

    /// Format a PC8 range failure exactly like GAS: positive values
    /// print decimal (`value of 300 ...`), negative ones as hex of the
    /// target address cell, and the offset as hex of the target address
    /// width (16 digits on 64-bit targets, 8 on 32-bit ones -- GAS 2.47
    /// `--32` says `at 0000012e` where `--64` says `at
    /// 000000000000012e`).
    fn pc8_range_error(rel: i64, offset: u64) -> String {
        if A::elf_class() == ELFCLASS32 {
            let val = if rel < 0 {
                format!("{:08x}", rel as u32)
            } else {
                format!("{rel}")
            };
            format!("value of {val} too large for field of 1 byte at {offset:08x}")
        } else {
            let val = if rel < 0 {
                format!("{:016x}", rel as u64)
            } else {
                format!("{rel}")
            };
            format!("value of {val} too large for field of 1 byte at {offset:016x}")
        }
    }

    /// The rel16 sibling of `pc8_range_error`: a folded 16-bit branch
    /// displacement that does not fit in ±32 KiB (GAS: "value of ... too
    /// large for field of 2 bytes"). Same printing conventions as the
    /// 8-bit version — negative values as hex of the target cell, the
    /// offset in the architecture's address width.
    fn pc16_range_error(rel: i64, offset: u64) -> String {
        if A::elf_class() == ELFCLASS32 {
            let val = if rel < 0 {
                format!("{:08x}", rel as u32)
            } else {
                format!("{rel}")
            };
            format!("value of {val} too large for field of 2 bytes at {offset:08x}")
        } else {
            let val = if rel < 0 {
                format!("{:016x}", rel as u64)
            } else {
                format!("{rel}")
            };
            format!("value of {val} too large for field of 2 bytes at {offset:016x}")
        }
    }

    /// A surviving 8-byte relocation the target cannot represent. ELF32
    /// has neither a 64-bit PC-relative nor a 64-bit absolute type
    /// (both trait fallbacks alias the 32-bit ones); GAS rejects every
    /// shape that needs one -- `.quad ext` with BFD_RELOC_64, `.quad ext
    /// - .` and cross-section `.quad other - .` with BFD_RELOC_64_PCREL
    /// -- instead of emitting a truncated 4-byte patch in an 8-byte
    /// slot. Returns the GAS error text, or None when representable.
    fn unrepresentable_quad_error(reloc: &ElfRelocation) -> Option<String> {
        if reloc.patch_size != 8 {
            return None;
        }
        if reloc.reloc_type == A::reloc_pc32() && A::reloc_pc64() == A::reloc_pc32() {
            return Some("cannot represent relocation type BFD_RELOC_64_PCREL".to_string());
        }
        if reloc.reloc_type == A::reloc_abs64() && A::reloc_abs64() == A::reloc_abs(4) {
            return Some("cannot represent relocation type BFD_RELOC_64".to_string());
        }
        None
    }

    /// Rewrite an internal-only PC8 relocation that survived internal
    /// resolution to the real ELF PC8 type. The survivor names an
    /// external (or cross-section) target: GAS emits R_X86_64_PC8 /
    /// R_386_PC8 for it (`jrcxz undefined` assembles; bfd/lld range-check
    /// at link time). The INTERNAL number must never reach the object --
    /// it truncated to R_X86_64_64, an 8-byte patch over a 1-byte field.
    fn externalize_pc8_reloc(reloc: &ElfRelocation) -> ElfRelocation {
        let mut out = reloc.clone();
        if let Some(internal) = A::reloc_pc8_internal() {
            if out.reloc_type == internal {
                // An arch that records PC8_INTERNAL must define the real
                // PC8 type it rewrites to: without one the INTERNAL number
                // would reach the object and truncate to an 8-byte patch
                // over the 1-byte field. Loud in debug, free in release.
                debug_assert!(
                    A::reloc_pc8().is_some(),
                    "arch with PC8_INTERNAL must define a real PC8 type"
                );
                if let Some(pc8) = A::reloc_pc8() {
                    out.reloc_type = pc8;
                }
            }
        }
        out
    }

    /// GNU as's wording for a difference that is no link-time constant:
    /// the minuend by its section if it is a label the assembler resolves
    /// (`can't resolve .text - xtrn`), by name otherwise.
    fn unresolved_difference(&self, a: &str, b: &str) -> String {
        let a_name = match self.label_positions.get(a) {
            Some(&(section, _)) if !self.is_ifunc(a) => self.sections[section].name.as_str(),
            _ => a,
        };
        format!("can't resolve {a_name} - {b}")
    }

    fn resolve_internal_relocations(&mut self) -> Result<(), String> {
        for sec_idx in 0..self.sections.len() {
            let mut resolved: Vec<(usize, i64, usize)> = Vec::new(); // (offset, value, patch_size)
            let mut pc8_patches: Vec<(usize, u8)> = Vec::new();
            let mut unresolved = Vec::new();
            // The displacement fields of the near jumps the layout resolved
            // (`bind_jumps`). Such a jump may name a global label: it is a
            // constant all the same, where a `call` to that label is not.
            // A long `jmp` to a global label of its own section used to
            // leave the object as a `PC32` against it, which a linker
            // refuses in a shared object and GAS never emits.
            let jump_fields: FxHashSet<u64> = self.sections[sec_idx]
                .jumps
                .iter()
                .filter(|jump| !jump.relaxed && !jump.linker_bound)
                .map(JumpInfo::field_offset)
                .collect();

            for reloc in &self.sections[sec_idx].relocations {
                // Handle SymbolDiff relocations
                if reloc.diff_symbol.is_some() {
                    if let Some(ref diff_sym) = reloc.diff_symbol {
                        // Either side may be a NUMERIC local label (`0b` in
                        // relocate_kernel_64.S `$identity_mapped - 0b`);
                        // label_positions only holds named labels.
                        // And either side may be a `.set` alias of a
                        // label, which stands where the label stands
                        // (`lb - al` after `.set al, la` used to end in
                        // "can't resolve .text - al").
                        // A symbol minus itself is 0 whatever it is.
                        if reloc.symbol == *diff_sym {
                            resolved.push((
                                reloc.offset as usize,
                                reloc.addend,
                                reloc.patch_size as usize,
                            ));
                            continue;
                        }
                        // An indirect function has no place to take a
                        // difference from: what the symbol stands for is
                        // decided when the program is loaded. GNU as treats
                        // it like a symbol defined elsewhere -- `ifunc -
                        // label` is PC-relative to it, `label - ifunc` is
                        // "can't resolve .text - ifunc" -- unless the
                        // difference was a number when it was read, and
                        // then it was written as one (`fixed_difference`).
                        let position = |name: &str| {
                            if self.is_ifunc(name) {
                                return None;
                            }
                            self.label_positions
                                .get(name)
                                .copied()
                                .or_else(|| self.resolve_numeric_label(name, reloc.offset, sec_idx))
                                .or_else(|| {
                                    self.alias_label(name)
                                        .and_then(|label| self.label_positions.get(label).copied())
                                })
                        };
                        let a_pos = position(&reloc.symbol);
                        let b_pos = position(diff_sym);
                        // A SECTION symbol in a difference: in GAS a section
                        // name used as a symbol is offset 0 of THAT section,
                        // wherever the expression is placed.  So `X - S`
                        // with X in S is a constant (the a_sec == b_sec rule
                        // below), and with S the place section -- the kernel
                        // vDSO extable's `.long (from) - __ex_table` -- a
                        // PC-relative reloc against X (the b_sec == sec_idx
                        // rule).  (From PR #845, which resolved only the
                        // place section, so `.long lbl - .text` placed in
                        // `.data` still failed where GAS gives lbl's offset.)
                        let b_pos = b_pos
                            .or_else(|| self.section_map.get(diff_sym.as_str()).map(|&i| (i, 0)));
                        if let (Some((a_sec, a_off)), Some((b_sec, b_off))) = (a_pos, b_pos) {
                            if a_sec == b_sec {
                                let val = a_off as i64 - b_off as i64 + reloc.addend;
                                resolved.push((
                                    reloc.offset as usize,
                                    val,
                                    reloc.patch_size as usize,
                                ));
                                continue;
                            }
                        }
                        // `$sym - 0b` where sym is EXTERNAL (or in another
                        // section) but the subtrahend is a local label in
                        // THIS section: GAS emits R_X86_64_PC32 against sym
                        // with addend = reloc_offset - addr(0b), so the link
                        // computes S + (P - addr(0b)) - P = S - addr(0b).
                        // relocate_kernel_64.S relies on this for computing
                        // `identity_mapped - 0b` where identity_mapped lives
                        // in a different section of the same object.
                        if a_pos.is_none() || a_pos.map(|(s, _)| s) != Some(sec_idx) {
                            // Every width (GAS 2.47: PC8/PC16/PC32/PC64 --
                            // `.2byte t - d` with t in another section is a
                            // PC16). The old 8-byte path let the ABS64
                            // diff-reloc survive to emission (S+A instead of
                            // S+A-P); an ELF32 target has no PC64 at all and
                            // GAS errors.
                            if let Some((b_sec, b_off)) = b_pos
                                && b_sec == sec_idx
                            {
                                let Some(pc) = Self::data_pc_reloc(reloc.patch_size as usize)
                                else {
                                    return Err(
                                        "cannot represent relocation type BFD_RELOC_64_PCREL"
                                            .to_string(),
                                    );
                                };
                                let mut conv = reloc.clone();
                                if !A::is_got_pc_reloc(reloc.reloc_type) {
                                    conv.reloc_type = pc;
                                }
                                conv.addend += reloc.offset as i64 - b_off as i64;
                                conv.diff_symbol = None;
                                unresolved.push(conv);
                                continue;
                            }
                        }
                    }
                    // No rule consumed the difference: it is not a link-time
                    // constant (`local - external`, two externals, or a
                    // cross-section pair). GAS rejects every such shape with
                    // `can't resolve A - B`, folding a local A to its section
                    // (`.text - xtrn`); silently emitting a one-sided reloc
                    // miscomputes the field.
                    let b_name = reloc.diff_symbol.as_deref().unwrap_or_default();
                    return Err(self.unresolved_difference(&reloc.symbol, b_name));
                }

                let label_pos = self
                    .label_positions
                    .get(&reloc.symbol)
                    .copied()
                    .or_else(|| self.resolve_numeric_label(&reloc.symbol, reloc.offset, sec_idx))
                    // An alias is at its label's place: a PC-relative
                    // reference to a local one from its own section is a
                    // constant (`call _key_expansion_128` in
                    // aesni-intel_asm.S used to keep a relocation GNU as
                    // does not write).
                    .or_else(|| {
                        self.alias_label(&reloc.symbol)
                            .and_then(|label| self.label_positions.get(label).copied())
                    });

                if let Some((target_sec, target_off)) = label_pos {
                    let is_local =
                        self.is_local_symbol(&reloc.symbol) || jump_fields.contains(&reloc.offset);

                    // Same-section rel16 branches (.code16, and x86-64
                    // `data16 jmp/jcc/call`): patch the 2-byte field
                    // directly — GAS never emits a reloc for a local
                    // 16-bit branch. Out of ±32 KiB range the branch is
                    // unencodable: error like the 8-bit fold does instead
                    // of silently truncating the displacement.
                    if let Some(pc16) = A::reloc_pc16() {
                        if reloc.reloc_type == pc16 && target_sec == sec_idx && is_local {
                            let rel = (target_off as i64) + reloc.addend - (reloc.offset as i64);
                            if !(-(1i64 << 15)..=(1i64 << 15) - 1).contains(&rel) {
                                return Err(Self::pc16_range_error(rel, reloc.offset));
                            }
                            resolved.push((reloc.offset as usize, rel, 2));
                            continue;
                        }
                    }

                    // Handle PC8 internal relocations (x86-64 loop/jrcxz).
                    // Out of range, the short-only branch is unencodable:
                    // GAS errors (`value of N too large for field of 1
                    // byte`); silently keeping disp 0 jumps into the next
                    // instruction instead.
                    if let Some(pc8_type) = A::reloc_pc8_internal() {
                        if reloc.reloc_type == pc8_type && target_sec == sec_idx && is_local {
                            let rel = (target_off as i64) + reloc.addend - (reloc.offset as i64);
                            if !(-128..=127).contains(&rel) {
                                return Err(Self::pc8_range_error(rel, reloc.offset));
                            }
                            pc8_patches.push((reloc.offset as usize, rel as u8));
                            continue;
                        }
                    }

                    // `.byte f - .` with f a local label of this section:
                    // a constant (GAS), range-checked like a short branch.
                    if A::reloc_pc8() == Some(reloc.reloc_type) && target_sec == sec_idx && is_local
                    {
                        let rel = (target_off as i64) + reloc.addend - (reloc.offset as i64);
                        if !(-128..=127).contains(&rel) {
                            return Err(Self::pc8_range_error(rel, reloc.offset));
                        }
                        pc8_patches.push((reloc.offset as usize, rel as u8));
                        continue;
                    }

                    if target_sec == sec_idx
                        && is_local
                        && (reloc.reloc_type == A::reloc_pc32()
                            || reloc.reloc_type == A::reloc_plt32()
                            || (reloc.reloc_type == A::reloc_pc64() && reloc.patch_size == 8))
                    {
                        let rel = (target_off as i64) + reloc.addend - (reloc.offset as i64);
                        resolved.push((reloc.offset as usize, rel, reloc.patch_size as usize));
                    } else {
                        // An absolute reference stays a relocation even to a
                        // label of its own section: its value is the link-time
                        // address, not the section offset (GAS).
                        if let Some(msg) = Self::unrepresentable_quad_error(reloc) {
                            return Err(msg);
                        }
                        unresolved.push(Self::externalize_pc8_reloc(reloc));
                    }
                } else {
                    if let Some(msg) = Self::unrepresentable_quad_error(reloc) {
                        return Err(msg);
                    }
                    unresolved.push(Self::externalize_pc8_reloc(reloc));
                }
            }

            // Patch resolved relocations into section data
            for (offset, value, psz) in resolved {
                if psz == 1 {
                    self.sections[sec_idx].write_bytes_at(offset, &[value as u8])?;
                } else if psz == 2 {
                    let bytes = (value as i16).to_le_bytes();
                    self.sections[sec_idx].write_bytes_at(offset, &bytes)?;
                } else if psz == 8 {
                    // .quad a - b: full 64-bit patch. The old catch-all wrote
                    // only 4 bytes, silently truncating negative or >4GiB
                    // differences (e.g. `.quad a - b` with a < b kept its
                    // upper half zero instead of sign-extending).
                    let bytes = value.to_le_bytes();
                    self.sections[sec_idx].write_bytes_at(offset, &bytes)?;
                } else {
                    let bytes = (value as i32).to_le_bytes();
                    self.sections[sec_idx].write_bytes_at(offset, &bytes)?;
                }
            }
            for (offset, value) in pc8_patches {
                self.sections[sec_idx].write_bytes_at(offset, &[value])?;
            }

            // A numeric label reference that found no label (`jmp 1f` with
            // no `1:` behind it) is no symbol a linker could ever define.
            // GNU as: "local label `"1" (instance number 1 of a fb label)'
            // is not defined"; it used to leave the object as a relocation
            // against a symbol named `1f`.
            if let Some(dangling) = unresolved
                .iter()
                .find(|reloc| Self::is_numeric_label_ref(&reloc.symbol))
            {
                return Err(format!("local label `{}' is not defined", dangling.symbol));
            }
            self.sections[sec_idx].relocations = unresolved;
        }
        Ok(())
    }
}

/// The names of the symbols that stand for operand expressions
/// (`ElfWriterCore::expression_symbol`), in front of their number.
const EXPRESSION_SYMBOL: &str = ".Lccc_expr_";

/// What an operand expression comes to as its instruction is read
/// (`ElfWriterCore::operand_expression`).
enum OperandValue {
    Number(i64),
    /// One symbol and a constant.
    Symbol(String, i64),
    /// `a - b` and a constant, with the distance still open.
    Difference(String, String, i64),
    /// Anything else: resolved when the layout is final.
    Other,
}

/// Whether the symbolic operand `text` is an expression rather than one
/// name: it has operators, and it is well formed once every name in it is a
/// number. (Anything else is left to be what it was: a name the tokenizer
/// has no word for.)
///
/// An expression on `_GLOBAL_OFFSET_TABLE_` is not one to evaluate: the
/// name stands for a relocation type (`addl $_GLOBAL_OFFSET_TABLE_+(.-1b),
/// %ebx` is `R_386_GOTPC`), which the encoders read off the operand as it
/// was written.
fn is_operand_expression(text: &str) -> bool {
    use crate::backend::asm_expr::{SectionExpr, eval_section_expr, is_bare_symbol};
    !is_bare_symbol(text)
        && !text.contains("_GLOBAL_OFFSET_TABLE_")
        && eval_section_expr::<()>(text, |_| Ok(SectionExpr::absolute(0))).is_ok()
}

/// ULEB128 encode (used by .uleb128 data emission).
pub(crate) fn encode_uleb128(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut byte = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

/// SLEB128 encode (used by .sleb128 data emission).
pub(crate) fn encode_sleb128(out: &mut Vec<u8>, mut val: i64) {
    loop {
        let mut byte = (val & 0x7F) as u8;
        val >>= 7;
        let sign = byte & 0x40 != 0;
        if (val == 0 && !sign) || (val == -1 && sign) {
            out.push(byte);
            break;
        }
        byte |= 0x80;
        out.push(byte);
    }
}

/// `v` as an unsigned LEB128 of exactly `width` bytes (continuation bits on
/// all but the last, the form a linker's in-place rewrite keeps), or `None`
/// when it needs more. A deferred `.uleb128` reserves its width before its
/// value is known; at convergence the width is the canonical length.
pub(crate) fn uleb128_fixed(mut v: u64, width: usize) -> Option<Vec<u8>> {
    if width == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(width);
    for i in 0..width {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        out.push(if i + 1 < width { byte | 0x80 } else { byte });
    }
    (v == 0).then_some(out)
}

/// Bytes in the canonical unsigned LEB128 of `v`.
pub(crate) fn uleb128_len(v: u64) -> usize {
    (64 - v.leading_zeros() as usize).div_ceil(7).max(1)
}

/// Signed twin of [`uleb128_fixed`]: `v` as a signed LEB128 of exactly
/// `width` bytes, the padding bytes carrying the sign (`0x80`/`0xff` with
/// continuation, so a decoder sign-extends from the final byte as usual),
/// or `None` when it needs more.
pub(crate) fn sleb128_fixed(mut v: i64, width: usize) -> Option<Vec<u8>> {
    if width == 0 || sleb128_len(v) > width {
        return None;
    }
    let mut out = Vec::with_capacity(width);
    for i in 0..width {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        out.push(if i + 1 < width { byte | 0x80 } else { byte });
    }
    Some(out)
}

/// Bytes in the canonical signed LEB128 of `v`.
pub(crate) fn sleb128_len(v: i64) -> usize {
    // Significant bits plus the sign bit, seven per byte.
    let bits = 65
        - if v < 0 {
            v.leading_ones()
        } else {
            v.leading_zeros()
        } as usize;
    bits.div_ceil(7).max(1)
}

/// Cheap gate for the `.`-rewrite in `encode_instruction`: true when any
/// operand expression string contains a STANDALONE '.' (the location
/// counter — bordered by non-identifier characters). Label names like
/// `.Lfoo` contain dots but never match, so they skip the rewrite path
/// entirely (this runs for every instruction; the precision matters).
fn instr_operands_mention_dot(instr: &Instruction) -> bool {
    fn standalone_dot(s: &str) -> bool {
        let b = s.as_bytes();
        b.iter().enumerate().any(|(i, &c)| {
            c == b'.' && {
                let prev_ok = i == 0
                    || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_' || b[i - 1] == b'.');
                let next_ok = i + 1 >= b.len()
                    || !(b[i + 1].is_ascii_alphanumeric() || b[i + 1] == b'_' || b[i + 1] == b'.');
                prev_ok && next_ok
            }
        })
    }
    instr.operands.iter().any(|op| match op {
        Operand::Label(s) => standalone_dot(s),
        Operand::Indirect(inner) => {
            matches!(inner.as_ref(), Operand::Label(s) if standalone_dot(s))
        }
        Operand::Immediate(imm) => match imm {
            ImmediateValue::Symbol(s)
            | ImmediateValue::SymbolPlusOffset(s, _)
            | ImmediateValue::SymbolMod(s, _) => standalone_dot(s),
            ImmediateValue::SymbolDiff(a, b) => standalone_dot(a) || standalone_dot(b),
            ImmediateValue::Integer(_) => false,
        },
        Operand::Memory(mem) => match &mem.displacement {
            Displacement::Symbol(s)
            | Displacement::SymbolPlusOffset(s, _)
            | Displacement::SymbolAddend(s, _)
            | Displacement::SymbolMod(s, _)
            | Displacement::SymbolModAddend(s, _, _) => standalone_dot(s),
            Displacement::SymbolDiff(a, b) | Displacement::SymbolDiffAddend(a, b, _) => {
                standalone_dot(a) || standalone_dot(b)
            }
            Displacement::Integer(_) | Displacement::None => false,
        },
        Operand::Register(_) => false,
    })
}

/// REL targets (i386) carry a relocation's addend in the field it
/// relocates. The DWARF builders produce RELA-style relocations, so fold
/// each addend into its field and clear it -- otherwise every code address
/// past a section's first byte (a `.loc` after the prologue, a second
/// function's `DW_AT_low_pc`) and every second unit's `DW_AT_stmt_list`
/// pointed at offset 0. All of these relocations are 32-bit on ELF32.
fn fold_rel_addends(section: &mut ObjSection) -> Result<(), String> {
    for reloc in &mut section.relocs {
        let at = usize::try_from(reloc.offset).map_err(|_| "DWARF relocation offset overflow")?;
        let field = section.data.get_mut(at..at + 4).ok_or_else(|| {
            format!(
                "{}: relocation at {at:#x} is outside the section",
                section.name
            )
        })?;
        let addend = i32::try_from(reloc.addend).map_err(|_| {
            format!(
                "{}: REL addend {} exceeds 32 bits",
                section.name, reloc.addend
            )
        })?;
        let value =
            i32::from_le_bytes([field[0], field[1], field[2], field[3]]).wrapping_add(addend);
        field.copy_from_slice(&value.to_le_bytes());
        reloc.addend = 0;
    }
    Ok(())
}

#[cfg(test)]
mod pad_queue_tests {
    use super::{PadEdit, PadQueue};

    fn edit(start: usize, old_len: usize, new_len: usize, seq: u64) -> PadEdit {
        PadEdit {
            start,
            old_len,
            bytes: vec![0x90; new_len],
            at: (start + old_len) as u64,
            seq,
        }
    }

    /// `PadQueue::map` must reproduce `shift_after`'s tie rule exactly:
    /// records strictly after a run's end move; at the end itself a
    /// byte-bearing record (`None`) moves, a zero-width one only when it is
    /// later in the source than the marker.
    #[test]
    fn map_matches_shift_after_tie_rule() {
        let mut q = PadQueue::default();
        q.push(edit(10, 0, 6, 5)); // empty run at 10 grows by 6
        q.push(edit(32, 4, 1, 9)); // run 32..36 shrinks by 3
        assert_eq!(q.map(9, None), 9);
        assert_eq!(
            q.map(10, Some(4)),
            10,
            "label before the directive stays in front"
        );
        assert_eq!(
            q.map(10, Some(6)),
            16,
            "label after the directive follows the padding"
        );
        assert_eq!(q.map(10, None), 16, "an instruction at the run end moves");
        assert_eq!(q.map(20, Some(0)), 26);
        assert_eq!(
            q.map(32, Some(9)),
            38,
            "the second marker itself moves by the first run only"
        );
        assert_eq!(q.map(36, Some(8)), 42);
        assert_eq!(q.map(36, Some(10)), 39);
        assert_eq!(q.map(36, None), 39);
        assert_eq!(q.len_after(100), 103);
    }

    #[test]
    fn out_of_order_anchor_is_refused() {
        let mut q = PadQueue::default();
        q.push(edit(32, 4, 0, 9));
        assert!(!q.accepts(&edit(10, 0, 6, 5)));
        assert!(!q.accepts(&edit(34, 0, 2, 12)), "overlaps the queued run");
        assert!(q.accepts(&edit(36, 0, 2, 12)));
    }
}

#[cfg(test)]
mod tests {
    use crate::backend::x86::assembler::assemble;

    #[test]
    fn fixed_width_leb128_round_trips_and_canonical_lengths() {
        use super::{
            encode_sleb128, encode_uleb128, sleb128_fixed, sleb128_len, uleb128_fixed, uleb128_len,
        };
        fn uleb_decode(b: &[u8]) -> u64 {
            b.iter()
                .enumerate()
                .fold(0, |a, (i, &x)| a | (u64::from(x & 0x7f) << (7 * i)))
        }
        fn sleb_decode(b: &[u8]) -> i64 {
            let mut v: i64 = 0;
            for (i, &x) in b.iter().enumerate() {
                v |= i64::from(x & 0x7f) << (7 * i);
            }
            let bits = 7 * b.len();
            if bits < 64 && b[b.len() - 1] & 0x40 != 0 {
                v |= -1i64 << bits;
            }
            v
        }
        for v in [0u64, 1, 63, 64, 127, 128, 16383, 16384, 1 << 35, u64::MAX] {
            let mut canon = Vec::new();
            encode_uleb128(&mut canon, v);
            assert_eq!(uleb128_len(v), canon.len(), "{v}");
            assert_eq!(uleb128_fixed(v, canon.len()), Some(canon.clone()), "{v}");
            assert_eq!(uleb128_fixed(v, canon.len() - 1), None, "{v}");
            if canon.len() < 10 {
                let padded = uleb128_fixed(v, canon.len() + 1).unwrap();
                assert_eq!(uleb_decode(&padded), v, "{v}");
            }
        }
        for v in [
            0i64,
            1,
            -1,
            63,
            64,
            -64,
            -65,
            8191,
            -8192,
            8192,
            i64::MAX,
            i64::MIN,
        ] {
            let mut canon = Vec::new();
            encode_sleb128(&mut canon, v);
            assert_eq!(sleb128_len(v), canon.len(), "{v}");
            assert_eq!(sleb128_fixed(v, canon.len()), Some(canon.clone()), "{v}");
            assert_eq!(sleb128_fixed(v, canon.len() - 1), None, "{v}");
            if canon.len() < 10 {
                let padded = sleb128_fixed(v, canon.len() + 1).unwrap();
                assert_eq!(sleb_decode(&padded), v, "{v}");
            }
        }
    }

    fn sec_type_of(obj: &[u8], name: &str) -> Option<u32> {
        // Minimal ELF64 section-header walk (test-only).
        let e_shoff = u64::from_le_bytes(obj[40..48].try_into().unwrap()) as usize;
        let e_shentsize = u16::from_le_bytes(obj[58..60].try_into().unwrap()) as usize;
        let e_shnum = u16::from_le_bytes(obj[60..62].try_into().unwrap()) as usize;
        let shstr = {
            let shstr_idx = u16::from_le_bytes(obj[62..64].try_into().unwrap()) as usize;
            let off = e_shoff + shstr_idx * e_shentsize;
            let sh_offset =
                u64::from_le_bytes(obj[off + 24..off + 32].try_into().unwrap()) as usize;
            let sh_size = u64::from_le_bytes(obj[off + 32..off + 40].try_into().unwrap()) as usize;
            &obj[sh_offset..sh_offset + sh_size]
        };
        for i in 0..e_shnum {
            let off = e_shoff + i * e_shentsize;
            let name_off = u32::from_le_bytes(obj[off..off + 4].try_into().unwrap()) as usize;
            let mut end = name_off;
            while shstr[end] != 0 {
                end += 1;
            }
            if &shstr[name_off..end] == name.as_bytes() {
                return Some(u32::from_le_bytes(
                    obj[off + 4..off + 8].try_into().unwrap(),
                ));
            }
        }
        None
    }

    /// GNU as assigns well-known section names a fixed type: `.section
    /// .data,"aw",@nobits` must still produce a PROGBITS .data, or every later
    /// `.section .data` in the file loses its contents (kernel compressed
    /// misc.c boot hang: `static int lines __section(".data")` preceded the
    /// relocatable pointer data).
    #[test]
    fn well_known_section_type_is_fixed() {
        let dir = std::env::temp_dir().join(format!(
            "lccc_sectype_{}_{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("t")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("m.o");
        let asm = concat!(
            ".section .data,\"aw\",@nobits\n",
            "lines:\n",
            "    .zero 4\n",
            ".section .data\n",
            ".globl ptr\n",
            "ptr:\n",
            "    .quad .Lstr0\n",
            ".section .rodata\n",
            ".Lstr0:\n",
            "    .byte 65, 0\n",
        );
        assemble(asm, out.to_str().unwrap(), None).unwrap();
        let data = std::fs::read(&out).unwrap();
        assert_eq!(sec_type_of(&data, ".data"), Some(1 /* SHT_PROGBITS */));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The file bytes of section `name` in an ELF32 or ELF64 object.
    fn section_bytes(obj: &[u8], name: &str) -> Option<Vec<u8>> {
        let wide = obj[4] == 2;
        let half = |at: usize| u16::from_le_bytes(obj[at..at + 2].try_into().unwrap()) as usize;
        let word = |at: usize| u32::from_le_bytes(obj[at..at + 4].try_into().unwrap()) as usize;
        // An address-sized field: 8 bytes in ELF64, 4 in ELF32.
        let addr = |at: usize| {
            if wide {
                u64::from_le_bytes(obj[at..at + 8].try_into().unwrap()) as usize
            } else {
                word(at)
            }
        };
        // e_shoff, e_shentsize, e_shnum, e_shstrndx; then sh_offset and
        // sh_size within a section header.
        let (shoff, entsize, shnum, shstrndx, sh_offset, sh_size) = if wide {
            (addr(40), half(58), half(60), half(62), 24, 32)
        } else {
            (addr(32), half(46), half(48), half(50), 16, 20)
        };
        let header = |i: usize| shoff + i * entsize;
        let names = addr(header(shstrndx) + sh_offset);
        for i in 0..shnum {
            let start = names + word(header(i));
            let len = obj[start..].iter().position(|&b| b == 0)?;
            if &obj[start..start + len] == name.as_bytes() {
                let offset = addr(header(i) + sh_offset);
                let size = addr(header(i) + sh_size);
                return Some(obj[offset..offset + size].to_vec());
            }
        }
        None
    }

    /// Linux `early_idt_handler_array` (head_64.S): each stub is
    /// `endbr64; [push $0;] push $n; jmp common` padded with
    /// `.fill array + (i+1)*SIZE - ., 1, 0xcc` to exactly SIZE bytes.
    /// The jmp is far, so it stays rel32 (5 bytes). No-error body is 13
    /// bytes; error-code body is 11 + 2×cc. Slots must not grow when
    /// jump relaxation runs.
    #[test]
    fn early_idt_handler_fill_slots_are_exact() {
        let dir = std::env::temp_dir().join(format!(
            "lccc_idt_{}_{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("t")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("idt.o");
        let asm = concat!(
            ".text\n",
            ".globl array\n",
            "array:\n",
            "i = 0\n",
            ".rept 12\n",
            "    endbr64\n",
            "    .if (i == 8) || (i == 10)\n",
            "        pushq $i\n",
            "    .else\n",
            "        pushq $0\n",
            "        pushq $i\n",
            "    .endif\n",
            "    jmp common\n",
            "    .fill array + (i + 1) * 13 - ., 1, 0xcc\n",
            "    i = i + 1\n",
            ".endr\n",
            ".skip 400, 0x90\n",
            "common:\n",
            "    ret\n",
        );
        assemble(asm, out.to_str().unwrap(), None).expect("assemble early_idt shape");
        let obj = std::fs::read(&out).unwrap();
        let text = section_bytes(&obj, ".text").expect(".text");
        const SIZE: usize = 13;
        for n in 0..12 {
            let off = n * SIZE;
            assert_eq!(
                &text[off..off + 4],
                &[0xf3, 0x0f, 0x1e, 0xfa],
                "vector {n} does not start at {off}: next 8 = {:02x?}",
                &text[off..off + 8.min(text.len() - off)]
            );
        }
        assert_ne!(text[10 * SIZE], 0xcc, "vector 10 drifted into padding");
        for n in [8usize, 10] {
            let off = n * SIZE;
            assert_eq!(text[off + 11], 0xcc, "vec {n} missing fill");
            assert_eq!(text[off + 12], 0xcc, "vec {n} missing fill");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_org_style_skip_recognizes_named_label_dot_diff() {
        use super::parse_org_style_skip;
        assert_eq!(
            parse_org_style_skip("early_idt_handler_array + 9 * 13 - ."),
            Some(("early_idt_handler_array".into(), 117))
        );
        assert_eq!(
            parse_org_style_skip("array+13-."),
            Some(("array".into(), 13))
        );
        assert_eq!(parse_org_style_skip("array - ."), Some(("array".into(), 0)));
        assert_eq!(parse_org_style_skip("0b + 16 - ."), None);
        assert_eq!(parse_org_style_skip("16"), None);
    }

    /// Scratch directory that removes itself on drop, panic path included.
    ///
    /// The tail-call cleanup this replaces (`let _ = remove_dir_all(&dir)` after
    /// the reads) only ran when every preceding `unwrap` succeeded -- so it never
    /// ran for the tests whose whole subject is a REFUSAL, and those are exactly
    /// the ones that panic inside `assemble_object`.  The leak is not cosmetic:
    /// `fill_budget_bounds_resident_fill` writes a 512 MiB resident object to
    /// probe the budget boundary, so one leaked run costs ~438 MB of scratch.
    /// Two leaked runs were found on this host (688 MB), and during a full
    /// `ci_local.sh --fast` the accumulated scratch exhausted the disk and
    /// cascaded into 25 spurious libtest failures and 4 spurious gate failures
    /// (902 regression-corpus-link failures on an earlier run), every one of
    /// them reporting `No space left on device (os error 28)` rather than
    /// anything about the code under test.  A guard makes the cost of a failing
    /// test one directory, not the whole suite's verdict.
    struct ScratchDir(std::path::PathBuf);

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Assemble a text blob and return the raw `.text` bytes (test-only).
    /// `.loc` names its file by number, so a number no `.file` assigned has no
    /// name to put in the line table's file column.  Refusing it is what GAS
    /// does (`Error: unassigned file number 2`, binutils 2.47) and what keeps
    /// the failure visible: a skipped row hands every following statement the
    /// previous row's file and line, and when *every* row names an undeclared
    /// file a `-g` compile yields an object with no line information at all.
    /// `.file 0` names the primary file (the DWARF 5 file table's entry 0) and
    /// does not assign number 1.
    #[test]
    fn a_loc_naming_an_undeclared_file_is_refused() {
        let dir = std::env::temp_dir().join(format!("lccc_loc_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _scratch = ScratchDir(dir.clone());
        let out = dir.join("loc.o");
        let out = out.to_str().unwrap();
        for asm in [
            "f:\n.loc 1 1 1\n ret\n",
            ".file 0 \"d\" \"a.c\"\nf:\n.loc 1 1 1\n ret\n",
        ] {
            let err = assemble(asm, out, None).expect_err("no `.file 1` was declared");
            assert!(
                err.contains("unassigned file number 1"),
                "{err:?} from {asm:?}"
            );
        }
        // With the number declared the same row is accepted.
        assemble(".file 1 \"a.c\"\nf:\n.loc 1 1 1\n ret\n", out, None).unwrap();
        // And `.loc 0` is the primary file, which always exists.
        assemble(".file 0 \"d\" \"a.c\"\nf:\n.loc 0 1 1\n ret\n", out, None).unwrap();
    }

    fn assemble_object(asm: &str) -> Vec<u8> {
        let dir = std::env::temp_dir().join(format!(
            "lccc_tight_{}_{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("t")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let _scratch = ScratchDir(dir.clone());
        let out = dir.join("m.o");
        assemble(asm, out.to_str().unwrap(), None).unwrap();
        std::fs::read(&out).unwrap()
    }

    fn assemble_text(asm: &str) -> Vec<u8> {
        let data = assemble_object(asm);
        section_bytes(&data, ".text").expect(".text present")
    }

    /// GAS keeps the "last insn was normal" padding state per segment. Each
    /// expected `.text` image was produced by GNU as 2.47 from the same
    /// source: a data-only `.rodata` excursion between two functions (the
    /// per-function vector-constant pool) must not turn `.text`'s 3-byte
    /// inter-function pad into `nop` + `xchg %ax,%ax`, while data emitted
    /// IN `.text` still forces the leading plain NOP.
    #[test]
    fn alignment_padding_state_is_tracked_per_section_like_gas() {
        let tail = [0x66, 0x66, 0x2e, 0x0f, 0x1f, 0x84, 0, 0, 0, 0, 0, 0xc3];
        let with = |head: &[u8]| [head, &tail[..]].concat();
        for (src, want) in [
            (
                "f:\n jmp f\n.section .rodata\n.long 1\n.text\n.p2align 4\ng:\n ret\n",
                with(&[0xeb, 0xfe, 0x0f, 0x1f, 0x00]),
            ),
            (
                "f:\n jmp f\n.pushsection .rodata\n.long 1\n.popsection\n.p2align 4\ng:\n ret\n",
                with(&[0xeb, 0xfe, 0x0f, 0x1f, 0x00]),
            ),
            (
                "f:\n jmp f\n.byte 0x90\n.p2align 4\ng:\n ret\n",
                with(&[0xeb, 0xfe, 0x90, 0x90, 0x90]),
            ),
            (
                ".org 3\n.p2align 3\nret\n",
                vec![0, 0, 0, 0x0f, 0x1f, 0x44, 0, 0, 0xc3],
            ),
        ] {
            assert_eq!(assemble_text(&format!(".text\n{src}")), want, "{src}");
        }
    }

    /// A directive that puts no byte into the section leaves the padding
    /// state alone (each row measured on GNU as 2.47: `ret`, the directive,
    /// `.p2align 4` pads 15 bytes as `0f 1f 40 00` + the 11-byte NOP, with no
    /// plain `nop` in front). `.set` is the kernel's `SYM_FUNC_END`, so every
    /// function entry of a `.S` file sits behind one.
    #[test]
    fn symbol_assignments_do_not_split_the_alignment_padding() {
        let want = [
            &[0xc3u8, 0x0f, 0x1f, 0x40, 0x00][..],
            &[0x66, 0x66, 0x2e, 0x0f, 0x1f, 0x84, 0, 0, 0, 0, 0, 0xc3][..],
        ]
        .concat();
        for directive in [
            ".set size_of_f, .-f",
            ".set one, 1",
            "one = 1",
            ".equ two, 2",
            ".local hidden_one",
            ".comm common_one,8,8",
            ".lcomm local_common,8",
            ".code64",
            ".type f, @function",
            ".size f, .-f",
            ".globl g",
        ] {
            let src = format!(".text\nf:\n ret\n{directive}\n.p2align 4\ng:\n ret\n");
            assert_eq!(assemble_text(&src), want, "{directive}");
        }
        // Data in the section still gets the plain NOP in front.
        let src = ".text\nf:\n ret\n.byte 1\n.p2align 4\ng:\n ret\n";
        assert_eq!(&assemble_text(src)[..4], [0xc3, 0x01, 0x90, 0x66]);
    }

    /// `sh_addralign` of `name` from an ELF64 object written by this module.
    fn section_addralign(obj: &[u8], name: &str) -> Option<u64> {
        let e_shoff = u64::from_le_bytes(obj[40..48].try_into().unwrap()) as usize;
        let e_shentsize = u16::from_le_bytes(obj[58..60].try_into().unwrap()) as usize;
        let e_shnum = u16::from_le_bytes(obj[60..62].try_into().unwrap()) as usize;
        let shstr = {
            let shstr_idx = u16::from_le_bytes(obj[62..64].try_into().unwrap()) as usize;
            let off = e_shoff + shstr_idx * e_shentsize;
            let sh_offset =
                u64::from_le_bytes(obj[off + 24..off + 32].try_into().unwrap()) as usize;
            let sh_size = u64::from_le_bytes(obj[off + 32..off + 40].try_into().unwrap()) as usize;
            &obj[sh_offset..sh_offset + sh_size]
        };
        for i in 0..e_shnum {
            let off = e_shoff + i * e_shentsize;
            let name_off = u32::from_le_bytes(obj[off..off + 4].try_into().unwrap()) as usize;
            let mut end = name_off;
            while shstr[end] != 0 {
                end += 1;
            }
            if &shstr[name_off..end] == name.as_bytes() {
                return Some(u64::from_le_bytes(
                    obj[off + 48..off + 56].try_into().unwrap(),
                ));
            }
        }
        None
    }

    /// `sh_offset` of `name` from an ELF64 object written by this module.
    fn section_offset(obj: &[u8], name: &str) -> Option<u64> {
        let e_shoff = u64::from_le_bytes(obj[40..48].try_into().unwrap()) as usize;
        let e_shentsize = u16::from_le_bytes(obj[58..60].try_into().unwrap()) as usize;
        let e_shnum = u16::from_le_bytes(obj[60..62].try_into().unwrap()) as usize;
        let shstr = {
            let shstr_idx = u16::from_le_bytes(obj[62..64].try_into().unwrap()) as usize;
            let off = e_shoff + shstr_idx * e_shentsize;
            let sh_offset =
                u64::from_le_bytes(obj[off + 24..off + 32].try_into().unwrap()) as usize;
            let sh_size = u64::from_le_bytes(obj[off + 32..off + 40].try_into().unwrap()) as usize;
            &obj[sh_offset..sh_offset + sh_size]
        };
        for i in 0..e_shnum {
            let off = e_shoff + i * e_shentsize;
            let name_off = u32::from_le_bytes(obj[off..off + 4].try_into().unwrap()) as usize;
            let mut end = name_off;
            while shstr[end] != 0 {
                end += 1;
            }
            if &shstr[name_off..end] == name.as_bytes() {
                return Some(u64::from_le_bytes(
                    obj[off + 24..off + 32].try_into().unwrap(),
                ));
            }
        }
        None
    }

    #[test]
    fn gas247_sh_offset_never_padded_to_addralign() {
        // GNU as 2.47 (measured): `sh_offset` is padded up to at most
        // min(sh_addralign, 8) -- never the FULL alignment.  A capped-
        // skip absurd raise leaves sh_addralign 2^62 with sh_offset at
        // the file cursor (0x40) in a 552-byte object; a materialized
        // pad (`.p2align 20`, bare) grows the SECTION (size 2^20+1), not
        // the gap before it.  Padding the offset to 2^62 here aborted
        // the writer inside `Vec::with_capacity` (SIGABRT with no
        // diagnostic).  The exact capped-cursor rule (incl. the
        // misaligned-cursor corners) is pinned by
        // `gas247_sh_offset_is_capped_cursor_alignment`.
        let src = ".data\n.byte 1\n.p2align 62,,5\n.byte 2\n";
        let obj = assemble_object(src);
        assert_eq!(section_addralign(&obj, ".data"), Some(1u64 << 62));
        let off = section_offset(&obj, ".data").expect(".data present");
        assert!(off < 4096, "sh_offset {off} must stay at the file cursor");
        assert_eq!(
            section_bytes(&obj, ".data").map(|b| b.len()),
            Some(2),
            "payload intact: no 2^62 gap materialized"
        );
    }

    #[test]
    fn gas247_sh_offset_is_capped_cursor_alignment() {
        // GNU as 2.47 (measured, nine probes): sh_offset = the running
        // file cursor aligned up to min(sh_addralign, 8).  Three shapes
        // pin the three corners of the law; asserts are relative to
        // .data's own offset so section ordering cannot mask a bug.
        // PROGBITS align 16 after 3 dirty bytes: 0x48, not raw 0x43,
        // not full-align 0x50, not the 2^62 materialization that used
        // to abort the writer.
        let obj = assemble_object(
            ".data\n.byte 1\n.byte 2\n.byte 3\n\
             .section .foo,\"a\",@progbits\n.p2align 4\n.byte 9\n",
        );
        let data = section_offset(&obj, ".data").expect(".data");
        let foo = section_offset(&obj, ".foo").expect(".foo");
        assert_eq!(foo, (data + 3 + 7) & !7, "cap-8 cursor alignment");
        // NOBITS stamps the same capped cursor (align 16 -> 0x48 shape)
        // while consuming no file bytes...
        let obj2 = assemble_object(".data\n.byte 1\n.byte 2\n.byte 3\n.bss\n.align 16\n.zero 32\n");
        let data2 = section_offset(&obj2, ".data").expect(".data");
        let bss2 = section_offset(&obj2, ".bss").expect(".bss");
        assert_eq!(bss2, (data2 + 3 + 7) & !7, "NOBITS cap-8 stamp");
        // ...and an align-1 NOBITS lands on the exact cursor.
        let obj3 = assemble_object(".data\n.byte 1\n.byte 2\n.byte 3\n.bss\n.zero 32\n");
        let data3 = section_offset(&obj3, ".data").expect(".data");
        let bss3 = section_offset(&obj3, ".bss").expect(".bss");
        assert_eq!(bss3, data3 + 3, "align-1 NOBITS = exact cursor");
    }

    #[test]
    fn no_nobits_padding_shifts_later_sections_or_shstrtab() {
        // Write-path law: a SHT_NOBITS section stamps `sh_offset` at the
        // capped cursor but pads NO file bytes (GAS consumes nothing for
        // .bss), so the write loop must skip it entirely.  Padding to the
        // NOBITS stamp used to inject orphan NULs: every later section
        // landed +N bytes in the file while the section headers kept the
        // layout numbers, the shstrtab slot picked up `.strtab`'s tail
        // (names read back as `ntf`/`tf`/`ata`), and the integrated
        // linker's parser rejected the result with `section '' data out
        // of bounds` / `relocation ... outside the section it patches`.
        // The layout-only asserts above cannot see this class: they read
        // header numbers, never file bytes.
        let obj = assemble_object(
            ".text\n.globl f\nf:\n\txor %eax,%eax\n\tret\n\
             .data\n.byte 1\n.byte 2\n.byte 3\n\
             .bss\n.align 16\n.zero 32\n\
             .section .foo,\"a\",@progbits\n.p2align 4\n.byte 9\n.byte 8\n.byte 7\n",
        );
        // (1) Every name resolves: a shifted shstrtab makes these None.
        let data = section_offset(&obj, ".data").expect(".data");
        let bss = section_offset(&obj, ".bss").expect(".bss");
        let foo = section_offset(&obj, ".foo").expect(".foo");
        section_offset(&obj, ".text").expect(".text");
        section_offset(&obj, ".symtab").expect(".symtab");
        section_offset(&obj, ".strtab").expect(".strtab");
        section_offset(&obj, ".shstrtab").expect(".shstrtab");
        // (2) Layout law: both .bss and the following .foo stamp from the
        // raw post-.data cursor (capped to 8), the NOBITS consuming 0.
        assert_eq!(bss, (data + 3 + 7) & !7, ".bss stamps the capped cursor");
        assert_eq!(
            foo,
            (data + 3 + 7) & !7,
            ".foo stamps the raw cursor; the .bss stamp must not shift it"
        );
        // (3) Byte-position truth: the payload each header points at IS
        // the payload that was written (this is what the orphan pad broke).
        assert_eq!(section_bytes(&obj, ".data"), Some(vec![1, 2, 3]));
        assert_eq!(section_bytes(&obj, ".foo"), Some(vec![9, 8, 7]));
        let text = section_bytes(&obj, ".text").expect(".text payload");
        assert_eq!(&text[..2], &[0x31, 0xc0], "xor sentinel at .text start");
        // (4) Round-trip through the integrated linker's own parser — the
        // check that actually caught the +N shift in CI.
        crate::backend::linker_common::parse_elf64_object(
            &obj,
            "nobits_pad_test.o",
            crate::backend::elf::EM_X86_64,
        )
        .expect("writer output parses through the linker's object parser");
    }

    /// A synthetic tight loop: one odd preamble byte, the marker, a body
    /// whose exact encoded span is `body_nops + 4` bytes
    /// (`xor %eax,%eax` = 2, `jmp .L1` relaxed to 2 short), and the latch.
    fn tight_loop_text(body_nops: usize) -> String {
        format!(
            ".text\n\
             .globl f\n\
             f:\n\
             \tnop\n\
             \t.lccc_tight_loop .L1\n\
             .L1:\n\
             \txor %eax,%eax\n\
             \t.rept {n}\n\
             \tnop\n\
             \t.endr\n\
             \tjmp .L1\n",
            n = body_nops
        )
    }

    /// Offset of the 2-byte `xor %eax,%eax` (31 c0) marker sentinel — the
    /// loop header's first body instruction.
    fn body_offset(text: &[u8]) -> usize {
        text.windows(2)
            .position(|w| w == [0x31, 0xc0])
            .expect("xor body sentinel present")
    }

    #[test]
    fn tight_loop_marker_buckets_match_encoded_span() {
        // span = body_nops + 4: buckets 3/4/5/6 at the inclusive 8/16/32/64
        // cache-line bucket edges.
        //
        // The 15-byte max-skip cap (TIGHT_LOOP_MAX_SKIP_BYTES) refuses an
        // alignment whose padding would exceed 15 bytes: the 8- and 16-byte
        // buckets fit (the 16-byte bucket needs exactly 15 bytes of padding
        // from offset 1), but the 32- and 64-byte buckets would need 31 and
        // 63 bytes and are refused — the body follows the preamble directly
        // and the section alignment is not raised.
        for (n, align, applied) in [
            (4usize, 8usize, true),
            (12, 16, true),
            (28, 32, false),
            (60, 64, false),
        ] {
            let obj = assemble_object(&tight_loop_text(n));
            let text = section_bytes(&obj, ".text").unwrap();
            let off = body_offset(&text);
            if applied {
                assert_eq!(
                    off % align,
                    0,
                    "span={} body must start at a {align}-byte boundary, got {off}",
                    n + 4
                );
                // The accepted marker raises sh_addralign to its bucket.
                assert_eq!(
                    section_addralign(&obj, ".text"),
                    Some(align as u64),
                    "span={} must record {align}-byte section alignment",
                    n + 4
                );
            } else {
                // The refused alignment inserts zero padding: the body
                // follows the preamble directly and the section alignment
                // is not raised to the refused bucket.
                assert_ne!(
                    section_addralign(&obj, ".text"),
                    Some(align as u64),
                    "span={} must NOT record the refused {align}-byte alignment",
                    n + 4
                );
            }
        }
    }

    #[test]
    fn tight_loop_marker_rejects_oversize_body() {
        // span 65 (61 + 4): one byte past a cache line -> fail closed, the
        // marker contributes ZERO padding (header follows the 1-byte
        // preamble directly).
        let text = assemble_text(&tight_loop_text(61));
        let off = body_offset(&text);
        assert_eq!(off, 1, "oversize span must not pad, header at {off}");
    }

    #[test]
    fn tight_loop_marker_rejects_without_backedge() {
        // No branch jumps back to the marker's header: no padding.
        let asm = ".text\n\
                   .globl f\n\
                   f:\n\
                   \tnop\n\
                   \t.lccc_tight_loop .L1\n\
                   .L1:\n\
                   \txor %eax,%eax\n\
                   \tnop\n";
        let text = assemble_text(asm);
        assert_eq!(body_offset(&text), 1);

        // An unresolved header label is skipped, not an error: the private
        // marker must never break the assembly by itself.
        let asm2 = ".text\n\
                    .globl g\n\
                    g:\n\
                    \t.lccc_tight_loop .Lghost\n\
                    \txor %eax,%eax\n";
        let text2 = assemble_text(asm2);
        assert_eq!(body_offset(&text2), 0);
    }

    #[test]
    fn tight_loop_rejected_after_skip_growth_removes_its_padding() {
        // A genuinely symbolic (deferred) `.skip Lz - Lb` inside the body
        // only resolves AFTER the first fixup sweep: the marker first
        // accepts a 44-byte span (bucket 64) and pads the pre-header byte
        // up to the 64 boundary (63 NOPs), then the 90-byte skip splices
        // into the body, growing the span well past one cache line. The
        // later reject must COLLAPSE that already-inserted tight padding
        // — no stale NOP run may survive an accepted -> rejected flip
        // (verified via CCC_DEBUG_TIGHT: accept, accept, reject x3).
        let asm = ".text\n\
                   .globl f\n\
                   f:\n\
                   \tnop\n\
                   \t.lccc_tight_loop .L1\n\
                   .L1:\n\
                   \txor %eax,%eax\n\
                   \t.rept 40\n\
                   \tnop\n\
                   \t.endr\n\
                   \t.skip .Lz - .Lb\n\
                   \tjmp .L1\n\
                   .Lb:\n\
                   \t.rept 90\n\
                   \tnop\n\
                   \t.endr\n\
                   .Lz:\n\
                   \tret\n";
        let obj = assemble_object(asm);
        let text = section_bytes(&obj, ".text").unwrap();
        // No scalar cascade exists in this hand-written text, so the
        // collapsed marker leaves the header one byte after f.
        assert_eq!(
            body_offset(&text),
            1,
            "stale tight padding survived an accept -> reject flip"
        );
        // The rejected marker must also REVOKE its section-alignment raise:
        // this text requests no other alignment, so sh_addralign returns to
        // its 1-byte default rather than staying at 64 from an early sweep.
        assert_eq!(
            section_addralign(&obj, ".text"),
            Some(1),
            "stale 64-byte sh_addralign survived an accept -> reject flip"
        );
    }

    #[test]
    fn tight_loop_padding_and_relaxation_reach_fixed_point() {
        // The tight marker can insert up to 63 bytes. An OUTER loop whose
        // backedge jumps over the aligned inner loop must be re-grown from
        // its relaxed short form when the padding pushes it past disp8
        // range. Here the outer backedge spans 126 bytes without padding
        // (short `eb` fits at disp -126) and 130 once the marker pads the
        // inner header to 64 (must become a near `e9` rel32). The relax ->
        // pad -> grow -> pad fixed point must converge; the inner header
        // still lands on its 64-byte bucket boundary.
        let asm = ".text\n\
                   .globl f\n\
                   f:\n\
                   .Louter:\n\
                   \t.rept 58\n\
                   \tnop\n\
                   \t.endr\n\
                   \ttest %ecx,%ecx\n\
                   \t.lccc_tight_loop .Lin\n\
                   .Lin:\n\
                   \txor %eax,%eax\n\
                   \t.rept 60\n\
                   \tnop\n\
                   \t.endr\n\
                   \tjmp .Lin\n\
                   \tjmp .Louter\n";
        let text = assemble_text(asm);
        let off = body_offset(&text);
        assert_eq!(off, 64, "64-byte inner body header must align to 64");
        // The inner infinite loop is 64 bytes (2 xor + 60 nop + 2 jmp).
        let outer_jmp = 64 + 64;
        assert_eq!(
            text[outer_jmp], 0xe9,
            "outer backedge at {outer_jmp} must be near jmp rel32 after padding, got {:02x}",
            text[outer_jmp]
        );
    }

    /// The kernel's ALTERNATIVE padding around `old`, measured against a
    /// replacement of `new_len` bytes in `.altinstr_replacement`.
    fn alternative(old: &str, new_len: usize) -> String {
        format!(
            "740:\n{old}741:\n\
             \t.skip -(((744f-743f)-(741b-740b)) > 0) * ((744f-743f)-(741b-740b)),0x90\n\
             742:\n\
             \t.pushsection .altinstr_replacement,\"ax\"\n\
             743:\n\t.fill {new_len},1,0xcc\n744:\n\
             \t.popsection\n"
        )
    }

    /// `n` copies of `byte` between a head and a tail.
    fn run(head: &[u8], byte: u8, n: usize, tail: &[u8]) -> Vec<u8> {
        [head, &vec![byte; n][..], tail].concat()
    }

    /// A nested ALTERNATIVE pads once. The outer `.skip` measures the inner
    /// one (`741b-740b` spans it), so it is sized against the inner gap, not
    /// beside it: `__switch_to_asm` (FILL_RETURN_BUFFER is an ALTERNATIVE_2)
    /// carried 13 more bytes of NOPs than GNU as 2.47 gives it. Every image
    /// here is GNU as's.
    #[test]
    fn a_nested_alternative_pads_once() {
        // ALTERNATIVE_2: a 2-byte `jmp` against 31 and 13 bytes.
        let inner = alternative("\tjmp .Lskip\n", 31);
        let two = format!(".text\n{}.Lskip:\n\tret\n", alternative(&inner, 13));
        assert_eq!(assemble_text(&two), run(&[0xeb, 0x1d], 0x90, 29, &[0xc3]));
        // ALTERNATIVE_3: 7, then 13, then 9 bytes; the length the entry
        // records (`742b-740b`) is the padded one.
        let inner = alternative("\tjmp .Lskip\n", 7);
        let middle = alternative(&inner, 13);
        let three = format!(
            ".text\n{}\t.byte 742b-740b\n.Lskip:\n\tret\n",
            alternative(&middle, 9)
        );
        assert_eq!(
            assemble_text(&three),
            run(&[0xeb, 0x0c], 0x90, 11, &[13, 0xc3])
        );
        // The same on i686.
        let dir = std::env::temp_dir().join(format!("lccc_alt32_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _scratch = ScratchDir(dir.clone());
        let out = dir.join("m.o");
        assemble32(&two, out.to_str().unwrap(), None).unwrap();
        assert_eq!(
            section_bytes(&std::fs::read(&out).unwrap(), ".text").unwrap(),
            run(&[0xeb, 0x1d], 0x90, 29, &[0xc3])
        );
    }

    /// A deferred `.skip` is the value of its expression in the layout the
    /// object is written from -- whatever else that layout made it wait
    /// for. Every image is GNU as 2.47's.
    #[test]
    fn deferred_skips_settle_with_the_layout_they_measure() {
        // A gap behind another gap measures it.
        assert_eq!(
            assemble_text(
                ".text\n0:\n\tnop\n1:\n\t.skip (1b-0b)*5, 0x90\n2:\n\
                 \t.skip (2b-0b)*2, 0xcc\n3:\n\t.byte 3b-0b\n\tret\n"
            ),
            [&[0x90; 6][..], &[0xcc; 12][..], &[18, 0xc3][..]].concat()
        );
        // So does a gap in front of the one it measures.
        assert_eq!(
            assemble_text(
                ".text\n0:\n\tnop\n1:\n\t.skip (3f-2f), 0x90\n2:\n\
                 \t.skip (4f-3f)*3, 0xcc\n3:\n\tnop\n\tnop\n4:\n\
                 \t.byte 4b-0b\n\tret\n"
            ),
            [&[0x90; 7][..], &[0xcc; 6][..], &[0x90, 0x90, 15, 0xc3][..]].concat()
        );
        // Two gaps at one offset fill in source order.
        assert_eq!(
            assemble_text(
                ".text\n0:\n\tnop\n1:\n\t.skip (1b-0b)*3, 0xaa\n\
                 \t.skip (1b-0b)*2, 0xbb\n2:\n\t.byte 2b-1b\n\tret\n"
            ),
            [0x90, 0xaa, 0xaa, 0xaa, 0xbb, 0xbb, 5, 0xc3]
        );
        // The padded region holds a `jmp` that its own padding pushes out
        // of reach: the branch grows, and the gap gives the three bytes
        // back (`742b-740b` is 200, the replacement's length).
        let far = format!(
            ".text\n{}\t.byte 742b-740b\n.Lskip:\n\tret\n",
            alternative("\tjmp .Lskip\n", 200)
        );
        assert_eq!(
            assemble_text(&far),
            run(&[0xe9, 0xc4, 0, 0, 0], 0x90, 195, &[200, 0xc3])
        );
        // A gap grows a branch, and the branch grows a second gap.
        let chain = |fill: usize| {
            format!(
                ".text\n0:\n\tjmp 2f\n1:\n\t.skip (4f-3f), 0x90\n2:\n\tret\n\
                 5:\n\t.skip (1b-0b)*4, 0xcc\n6:\n\t.byte 6b-5b\n\
                 \t.section .rodata\n3:\n\t.fill {fill}\n4:\n"
            )
        };
        assert_eq!(
            assemble_text(&chain(126)),
            [
                run(&[0xeb, 0x7e], 0x90, 126, &[0xc3]),
                run(&[], 0xcc, 8, &[8])
            ]
            .concat()
        );
        assert_eq!(
            assemble_text(&chain(130)),
            [
                run(&[0xe9, 0x82, 0, 0, 0], 0x90, 130, &[0xc3]),
                run(&[], 0xcc, 20, &[20])
            ]
            .concat()
        );
        // A gap that measures alignment padding it moves: 2 * (1 + pad)
        // bytes in front of a `.p2align 4` settles at ten.
        assert_eq!(
            assemble_text(
                ".text\n0:\n\tnop\n1:\n\t.skip (3f-2f)*2, 0xcc\n2:\n\tnop\n\
                 \t.p2align 4\n3:\n\t.byte 3b-0b\n\tret\n"
            ),
            [
                run(&[0x90], 0xcc, 10, &[0x90]),
                vec![0x0f, 0x1f, 0x40, 0x00, 16, 0xc3]
            ]
            .concat()
        );
    }

    /// The short displacements are patched from the layout the object is
    /// written from. A tight-loop marker whose span holds a `.p2align` is
    /// accepted with the padding that the previous sweep left there and
    /// rejected with the padding its own acceptance causes, so every sweep
    /// moves the header and the join; the sweep that ran after the last
    /// relaxation left `je` 15 bytes past its label and `jmp` 15 bytes
    /// short of the header.
    #[test]
    fn no_padding_sweep_follows_the_last_displacement_patch() {
        let text = assemble_text(
            ".text\n.globl f\nf:\n\t.fill 15, 1, 0x90\n\
             \t.lccc_tight_loop .L1\n.L1:\n\thlt\n\t.fill 14, 1, 0x90\n\
             \tje .Lj\n\t.p2align 4\n.Lj:\n\tint3\n\t.fill 30, 1, 0x90\n\
             \tjmp .L1\n\tret\n",
        );
        // No NOP of any length holds an opcode byte of the two branches.
        let target = |opcode: u8| {
            let at = text.iter().position(|&b| b == opcode).expect("branch");
            (at as i64 + 2 + i64::from(text[at + 1] as i8)) as usize
        };
        assert_eq!(text[target(0x74)], 0xcc, "je reaches the join: {text:02x?}");
        assert_eq!(
            text[target(0xeb)],
            0xf4,
            "jmp reaches the header: {text:02x?}"
        );
    }

    /// The second relaxation starts from the short forms again: fill in
    /// front of a branch can take the place of alignment padding behind it
    /// and bring the target into reach. 60 bytes of gap put this `jmp` 120
    /// bytes from the boundary it was 180 bytes from (GNU as 2.47: `eb 78`,
    /// 193 bytes).
    #[test]
    fn a_gap_can_bring_a_branch_target_back_into_reach() {
        let text = assemble_text(
            ".text\n0:\n\t.fill 10, 1, 0x90\n1:\n\t.skip (1b-0b)*6, 0xcc\n\
             \tjmp 9f\n\t.fill 120, 1, 0x90\n\t.p2align 6, 0x11\n9:\n\tret\n",
        );
        assert_eq!(
            text,
            [
                run(&[], 0x90, 10, &[]),
                run(&[], 0xcc, 60, &[0xeb, 0x78]),
                run(&[], 0x90, 120, &[0xc3])
            ]
            .concat()
        );
    }

    /// The gaps of a NOBITS section are sizes: they grow, and shrink again,
    /// without a byte being stored, also around an instruction.
    #[test]
    fn deferred_skips_in_nobits_grow_and_shrink() {
        let data = |asm: &str| section_bytes(&assemble_object(asm), ".data").unwrap();
        let words = |v: &[u32]| -> Vec<u8> { v.iter().flat_map(|w| w.to_le_bytes()).collect() };
        // The second gap measures the first.
        assert_eq!(
            data(
                ".text\n0:\n\tnop\n\tnop\n1:\n\t.bss\nb0:\n\t.skip (1b-0b)*8\nb1:\n\
                 \t.skip (b1-b0)*2\nb2:\n\t.zero 4\n\t.data\n\t.long b2-b0\n"
            ),
            words(&[48])
        );
        // 100 bytes less a `jmp` that a later gap makes long: 98, then 95.
        let shrinking = |tail: &str| {
            format!(
                ".text\n0:\n\tjmp 2f\n1:\n\t.skip (4f-3f), 0x90\n2:\n\tret\n\
                 \t.section .rodata\n3:\n\t.fill 200\n4:\n\
                 \t.bss\nb0:\n\t.skip 100 - (1b-0b)\nb1:\n{tail}"
            )
        };
        assert_eq!(
            data(&shrinking("\t.zero 1\n\t.data\n\t.long b1-b0\n")),
            words(&[95])
        );
        assert_eq!(
            data(&shrinking("\tnop\nb2:\n\t.data\n\t.long b1-b0, b2-b0\n")),
            words(&[95, 96])
        );
    }

    /// A size with no fixed point is refused, in GNU as's words, where it
    /// used to be written as whatever the one evaluation gave.
    #[test]
    fn a_skip_that_never_settles_is_refused() {
        for asm in [
            // 5 and 0 in turn.
            ".text\n0:\n\t.skip 5 - (1f - 0b), 0x90\n1:\n\tret\n",
            // One more byte every time.
            ".text\n0:\n\t.skip (1f - 0b) + 1, 0x90\n1:\n\tret\n",
        ] {
            for arch32 in [false, true] {
                assert_eq!(
                    assemble_err(asm, arch32),
                    "Infinite loop encountered whilst attempting to compute the \
                     addresses of symbols in section .text",
                    "{asm}"
                );
            }
        }
    }

    /// Assemble x86-64 `asm` and return the contents of section `name`.
    fn assembled_section(asm: &str, name: &str) -> Vec<u8> {
        let dir = std::env::temp_dir().join(format!(
            "lccc_layout_{}_{}",
            std::process::id(),
            std::thread::current()
                .name()
                .unwrap_or("t")
                .replace("::", "_")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("t.o");
        assemble(asm, out.to_str().unwrap(), None).unwrap();
        let data = std::fs::read(&out).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        section_bytes(&data, name).expect("section present")
    }

    // The layout-edit tests below pin GNU as 2.47's bytes for the same
    // input. Each shape broke because one edit path did not move one kind
    // of record (see `remap_offsets`).

    /// A scaled difference behind a jump that relaxes to its short form is
    /// folded into its own field, not three bytes later over the data.
    /// GNU as re-enters an existing section on a bare `.section NAME` (or
    /// empty flags) with its attributes unchanged -- GCC writes exactly that
    /// for `.gcc_except_table` in every `-fexceptions` function after the
    /// first -- and rejects only explicitly contradicting flags.
    #[test]
    fn section_reentry_checks_only_stated_attributes() {
        let text = assembled_section(
            concat!(
                ".section .foo,\"a\",@progbits\n.byte 1\n.text\nnop\n",
                ".section .foo\n.byte 2\n.section .foo,\"\"\n.byte 3\n",
                ".section .foo,\"\",@progbits\n.byte 4\n",
            ),
            ".foo",
        );
        assert_eq!(text, [1, 2, 3, 4]);
        let dir = std::env::temp_dir().join(format!(
            "lccc_secre_{}_{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("t")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("e.o");
        let err = assemble(
            ".section .foo,\"a\",@progbits\n.byte 1\n.section .foo,\"aw\",@progbits\n",
            out.to_str().unwrap(),
            None,
        )
        .expect_err("contradicting flags must be rejected");
        assert!(err.contains("changed section attributes"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `(r_offset, r_type)` of every entry in an ELF64 RELA section.
    fn rela_types(obj: &[u8], name: &str) -> Vec<(u64, u32)> {
        section_bytes(obj, name)
            .expect("relocation section present")
            .chunks_exact(24)
            .map(|e| {
                let off = u64::from_le_bytes(e[0..8].try_into().unwrap());
                let info = u64::from_le_bytes(e[8..16].try_into().unwrap());
                (off, info as u32)
            })
            .collect()
    }

    /// A section symbol has no PLT entry: a PLT32 -- implicit on a branch or
    /// an explicit `@PLT` -- against a local symbol that folds into its
    /// section is written as PC32; global targets keep PLT32 (GAS 2.47).
    #[test]
    fn plt32_against_folded_local_becomes_pc32() {
        let obj = assemble_object(concat!(
            ".text\njmp lcold\ncall lcold@PLT\ncall ext\ncall ext@PLT\n",
            ".section .text.unlikely,\"ax\",@progbits\nlcold: ret\n",
        ));
        let mut rel = rela_types(&obj, ".rela.text");
        rel.sort();
        // R_X86_64_PC32 = 2, R_X86_64_PLT32 = 4.
        assert_eq!(rel, [(1, 2), (6, 2), (11, 4), (16, 4)]);
    }

    /// Byte-pin the far-local `data16` grow path (audit F1/T1).
    ///
    /// The 64-bit `data16` branch law (hardware-proven, SDM-backed) removed
    /// the far-local `.space 200` rows from the byte-equality casefile --
    /// GAS's bytes there are the truncated `66 e9/0f 8x rel16` form, which
    /// mis-executes -- and nothing replaced the gate: the .insn corpus rows
    /// return ORACLE-INVALID before any comparison (encdiff partitions the
    /// invalid oracle bytes out by design), and the encoder unit tests pin
    /// only the external forms. The grow path this test pins is therefore
    /// the newest, riskiest code of that change with zero coverage:
    ///
    ///   * the speculative first pass shrinks every relaxable jump to
    ///     `66 eb/7x rel8` even when it does not fit, then the growth pass
    ///     must restore `66 e9/0f 8x rel32` through the prefix plumbing:
    ///     `grow = long_len - old_len` (long_len INCLUDES the 0x66), the
    ///     op-offset byte surgery at `offset + prefixes`, the +1/+2
    ///     `reloc_pos` shift, and the PC32-with-addend--4 bookkeeping;
    ///   * `data16 call` never registers (no short row) -- if the relaxer
    ///     ever shrank it to `eb`, this test would catch the corruption;
    ///   * an off-by-one anywhere in the length arithmetic lands as a wrong
    ///     displacement value or a wrong instruction boundary, both of
    ///     which the full-vector assert below rejects.
    ///
    /// Distances are derived, not asserted: the displacement must equal
    /// target - end-of-instruction for the emitted layout, so an off-by-one
    /// in `grow` fails here (jmp disp 463 = 469-6, jcc 306 = 469-163,
    /// call 150 = 469-319).
    #[test]
    fn data16_far_local_grow_path_is_byte_pinned() {
        let asm = relax_asm(&[
            ("data16 jmp .Lfar\n", 150),
            ("data16 je .Lfar2\n", 150),
            ("data16 call .Lfar3\n", 150),
            (".Lfar:\n.Lfar2:\n.Lfar3:\nret\n", 0),
        ]);
        let obj = assemble_object(&asm);
        let text = section_bytes(&obj, ".text").expect(".text present");
        let nops = |n: usize| vec![0x90u8; n];
        let expected = [
            // 66 e9 rel32: disp 463 = .Lfar(469) - end(6)
            &[0x66u8, 0xe9, 0xcf, 0x01, 0x00, 0x00][..],
            &nops(150)[..],
            // 66 0f 84 rel32: disp 306 = .Lfar2(469) - end(163)
            &[0x66, 0x0f, 0x84, 0x32, 0x01, 0x00, 0x00][..],
            &nops(150)[..],
            // 66 e8 rel32: disp 150 = .Lfar3(469) - end(319)
            &[0x66, 0xe8, 0x96, 0x00, 0x00, 0x00][..],
            &nops(150)[..],
            &[0xc3][..],
        ]
        .concat();
        assert_eq!(text.len(), 470);
        assert_eq!(text, expected);
        // Same-section local targets resolve in place: no relocation may
        // survive in .rela.text. A leftover R_X86_64_PC16 would be the
        // truncated-form bug; a leftover PC32/PLT32 the addend-fold class
        // (the numeric-label addend bug shape). Neither may ever ship.
        match section_bytes(&obj, ".rela.text") {
            None => {}
            Some(rel) => {
                let leftovers = rel
                    .chunks_exact(24)
                    .map(|e| {
                        (
                            u64::from_le_bytes(e[0..8].try_into().unwrap()),
                            u32::from_le_bytes(e[8..12].try_into().unwrap()),
                        )
                    })
                    .collect::<Vec<_>>();
                assert!(
                    leftovers.is_empty(),
                    "leftover .text relocations: {leftovers:?}"
                );
            }
        }
    }

    /// The shrink direction of the same prefix plumbing, at writer level:
    /// NEAR-local `data16` branches relax to `66 eb/7x rel8`, byte-identical
    /// to GAS 2.47 (pinned casefile-level in prefix-words.casefile; this is
    /// the writer-level twin, so both directions of the relaxer are gated
    /// in one place). disp8 is measured from the SHORT form's end.
    #[test]
    fn data16_near_local_relaxes_to_gas_short_rows() {
        let text = relax_case(&[
            ("data16 jmp .Ln\n", 1),
            ("data16 jne .Ln2\n", 1),
            (".Ln:\n.Ln2:\nret\n", 0),
        ]);
        // jmp at 0: `66 eb 05` (disp8 5 = .Ln(8) - end(3));
        // jne at 4: `66 75 01` (disp8 1 = .Ln2(8) - end(7)).
        assert_eq!(
            text,
            [0x66u8, 0xeb, 0x05, 0x90, 0x66, 0x75, 0x01, 0x90, 0xc3]
        );
    }

    /// Far-BACKWARD local `data16`: the short-form fit is measured from the
    /// SHORT form's end (`offset + 2 + prefixes`), not the long form's --
    /// the backward arm of the S04 branch-verdict fix. At -133 the branch
    /// cannot fit disp8 and must settle long: `66 0f 85 rel32` with
    /// disp32 = -137 = .Lb(0) - end(137).
    #[test]
    fn data16_far_backward_local_settles_long() {
        let text = relax_case(&[(".Lb:\n", 130), ("data16 jne .Lb\n", 0), ("ret\n", 0)]);
        let expected = [
            &vec![0x90u8; 130][..],
            &[0x66, 0x0f, 0x85, 0x77, 0xff, 0xff, 0xff][..],
            &[0xc3][..],
        ]
        .concat();
        assert_eq!(text.len(), 138);
        assert_eq!(text, expected);
    }

    /// Executable padding reproduces GNU as 2.47 byte for byte in every NOP
    /// table: each entry, the last all-NOP gap, the first jump-over, the
    /// rel32 jump-over (with the operand-size prefix in 16-bit code) and
    /// the leading `nop` after data.
    #[test]
    fn exec_padding_tables_match_gas() {
        use super::{NopTable, exec_padding};
        let pad = |n, t| exec_padding(n, true, t);
        let l32_8: &[u8] = &[0x2e, 0x8d, 0xb4, 0x26, 0, 0, 0, 0];
        assert_eq!(pad(3, NopTable::Lea32), [0x8d, 0x76, 0x00]);
        assert_eq!(pad(8, NopTable::Lea32), l32_8);
        assert_eq!(
            pad(11, NopTable::Lea32),
            [&[0x8d, 0x76, 0x00], l32_8].concat()
        );
        assert_eq!(pad(23, NopTable::Lea32)[..3], [0x8d, 0xb4, 0x26]);
        assert_eq!(
            pad(24, NopTable::Lea32),
            [&[0xeb, 0x16, 0x8d, 0xb6, 0, 0, 0, 0], l32_8, l32_8].concat()
        );
        assert_eq!(
            pad(130, NopTable::Lea32)[..10],
            [0xe9, 0x7d, 0, 0, 0, 0x2e, 0x8d, 0x74, 0x26, 0]
        );
        assert_eq!(pad(3, NopTable::Lea64), [0x48, 0x89, 0xf6]);
        assert_eq!(pad(26, NopTable::Lea64)[..4], [0x48, 0x8d, 0xb4, 0x26]);
        assert_eq!(
            pad(27, NopTable::Lea64)[..5],
            [0xeb, 0x19, 0x48, 0x8d, 0xb6]
        );
        assert_eq!(pad(2, NopTable::Lea16), [0x89, 0xf6]);
        assert_eq!(pad(14, NopTable::Lea16)[..4], [0x8d, 0xb4, 0, 0]);
        assert_eq!(pad(15, NopTable::Lea16)[..5], [0xeb, 0x0d, 0x8d, 0x74, 0]);
        assert_eq!(
            pad(130, NopTable::Lea16)[..10],
            [0x66, 0xe9, 0x7c, 0, 0, 0, 0x8d, 0xb4, 0, 0]
        );
        assert_eq!(pad(3, NopTable::Long), [0x0f, 0x1f, 0x00]);
        assert_eq!(pad(88, NopTable::Long)[..2], [0xeb, 0x56]);
        assert_eq!(
            exec_padding(4, false, NopTable::Lea32),
            [0x90, 0x8d, 0x76, 0x00]
        );
        for t in [
            NopTable::Long,
            NopTable::Lea32,
            NopTable::Lea64,
            NopTable::Lea16,
        ] {
            for n in 0..300 {
                assert_eq!(pad(n, t).len(), n, "{t:?} {n}");
            }
        }
        assert_eq!(NopTable::for_mode(64, 64), NopTable::Long);
        assert_eq!(NopTable::for_mode(64, 32), NopTable::Long);
        assert_eq!(NopTable::for_mode(32, 32), NopTable::Lea32);
        assert_eq!(NopTable::for_mode(32, 64), NopTable::Lea64);
        assert_eq!(NopTable::for_mode(32, 16), NopTable::Lea16);
        assert_eq!(NopTable::for_mode(32, 17), NopTable::Lea16);
    }

    /// `.text` of `head`, `n` single-byte NOPs, `tail` -- the relaxation
    /// sweep cases below need long straight runs between their branches.
    fn relax_case(parts: &[(&str, usize)]) -> Vec<u8> {
        let mut asm = String::from(".text\nf:\n");
        for &(text, nops) in parts {
            asm.push_str(text);
            asm.push_str(&"nop\n".repeat(nops));
        }
        assemble_text(&asm)
    }

    /// The same assembly `relax_case` builds, as source text: for tests
    /// that need the OBJECT (relocation checks), not just the .text bytes.
    fn relax_asm(parts: &[(&str, usize)]) -> String {
        let mut asm = String::from(".text\nf:\n");
        for &(text, nops) in parts {
            asm.push_str(text);
            asm.push_str(&"nop\n".repeat(nops));
        }
        asm
    }

    /// Growth decisions follow GAS's in-order sweep: once the far `jmp`
    /// grows (+3), the `.p2align 4,,10` between the loop head and its
    /// back-edge re-pads 10 -> 7 BEFORE the back-edge is sized, so the
    /// back-edge still fits disp8 (-127). Judged against the pass's
    /// starting layout it saw -130 and grew for good (RX-1).
    #[test]
    fn backedge_across_shrinking_maxskip_align_stays_short() {
        let text = relax_case(&[
            ("jmp .Lfar\n.Lb:\n", 4),
            (".p2align 4,,10\n", 114),
            ("jne .Lb\n", 130),
            (".Lfar:\nret\n", 0),
        ]);
        assert_eq!(text.len(), 263);
        assert_eq!(text[0], 0xe9);
        assert_eq!(text[0x82..0x84], [0x75, 0x81]);
    }

    /// Same, with the back-edge target exactly at the alignment's offset
    /// but defined before the directive: the re-padding moves the branch,
    /// not the target (the source-order tie rule of `shift_after`).
    #[test]
    fn backedge_target_before_align_at_same_offset_stays_short() {
        let text = relax_case(&[
            ("jmp .Lfar\n", 4),
            (".Lb:\n.p2align 4,,10\n", 118),
            ("jne .Lb\n", 130),
            (".Lfar:\nret\n", 0),
        ]);
        assert_eq!(text.len(), 267);
        assert_eq!(text[134..136], [0x75, 0x81]);
    }

    /// GAS relax regions: a positive stretch is not pushed onto a not yet
    /// visited target behind an alignment (the padding may absorb it), so
    /// the forward `jne` is sized against its target's old position
    /// (+125, short) rather than old + stretch (+128, long) (RX-2).
    #[test]
    fn forward_target_behind_align_keeps_old_position() {
        let text = relax_case(&[
            ("jmp .Lfar\n", 4),
            ("jne .Lt\n", 112),
            (".p2align 4,,10\n", 8),
            (".Lt:\nret\n", 130),
            (".Lfar:\nret\n", 0),
        ]);
        assert_eq!(text.len(), 268);
        assert_eq!(text[9..11], [0x75, 0x7d]);
    }

    /// An `.org` anchored before the growing `jmp` loses fill as the jump
    /// grows, which the back-edge across it must see in the same sweep.
    #[test]
    fn backedge_across_org_anchored_before_growth_stays_short() {
        let text = relax_case(&[
            (".Lbase:\njmp .Lfar\n.Lb:\nnop\n.org .Lbase+20\n", 110),
            ("jne .Lb\n", 130),
            (".Lfar:\nret\n", 0),
        ]);
        assert_eq!(text.len(), 263);
        assert_eq!(text[0x82..0x84], [0x75, 0x81]);
    }

    #[test]
    fn scaled_difference_moves_with_relaxation() {
        let asm = "\
.text
f:
jmp .Lx
.long (.Lb-.La)*2
.byte 0xaa, 0xbb, 0xcc, 0xdd
.La:
nop
nop
.Lb:
.Lx:
ret
";
        assert_eq!(
            assembled_section(asm, ".text"),
            [
                0xeb, 0x0a, 0x04, 0, 0, 0, 0xaa, 0xbb, 0xcc, 0xdd, 0x90, 0x90, 0xc3
            ]
        );
    }

    /// A label written before `.p2align` stays in front of padding that
    /// only relaxation makes necessary (the alignment was satisfied when the
    /// directive was read); the label after it moves.
    #[test]
    fn label_before_alignment_stays_before_grown_padding() {
        let asm = "\
.text
f:
jmp .Lt
.byte 0,0,0,0,0,0,0,0,0,0,0
.Lend:
.p2align 4
.Lt:
ret
.data
.long .Lend - f
.long .Lt - f
";
        assert_eq!(
            assembled_section(asm, ".data"),
            [0x0d, 0, 0, 0, 0x10, 0, 0, 0]
        );
    }

    /// GNU as 2.47's `.eh_frame` for a `.uleb128` in `.text` between two CFI
    /// rules: the advance measures the shrunk 2-byte field (`02 d2`: 210),
    /// not the 10-byte placeholder (218).
    #[test]
    fn cfa_advance_measures_code_after_leb_shrink() {
        let asm = "\
.text
.globl f
.type f, @function
f:
.cfi_startproc
pushq %rbp
.cfi_def_cfa_offset 16
jmp .Lover
.La:
.rept 200
nop
.endr
.Lb:
.uleb128 .Lb - .La
.Lover:
movq %rsp, %rbp
.cfi_def_cfa_register %rbp
popq %rbp
.cfi_def_cfa %rsp, 8
ret
.cfi_endproc
.size f, .-f
";
        assert_eq!(
            assembled_section(asm, ".eh_frame"),
            [
                0x14, 0, 0, 0, 0, 0, 0, 0, 0x01, 0x7a, 0x52, 0, 0x01, 0x78, 0x10, 0x01, //
                0x1b, 0x0c, 0x07, 0x08, 0x90, 0x01, 0, 0, 0x1c, 0, 0, 0, 0x1c, 0, 0, 0, //
                0, 0, 0, 0, 0xd5, 0, 0, 0, 0, 0x41, 0x0e, 0x10, 0x02, 0xd2, 0x0d, 0x06, //
                0x41, 0x0c, 0x07, 0x08, 0, 0, 0, 0,
            ]
        );
    }

    /// A `.uleb128` label difference behind a relaxed jump lands in its own
    /// field, and the jump across it still reaches its target once the
    /// placeholder shrinks.
    #[test]
    fn uleb_difference_moves_with_relaxation_and_jumps_follow_it() {
        let asm = "\
.text
f:
jmp .Lx
.uleb128 .Lb - .La
.byte 0xaa, 0xbb
.La:
nop
nop
nop
.Lb:
.Lx:
ret
";
        assert_eq!(
            assembled_section(asm, ".text"),
            [0xeb, 0x06, 0x03, 0xaa, 0xbb, 0x90, 0x90, 0x90, 0xc3]
        );
    }

    use crate::backend::i686::assembler::assemble as assemble32;

    /// Assemble `asm`, expecting success. The relocation TYPE the
    /// external-PC8 path emits (R_X86_64_PC8/R_386_PC8, addend -1) is pinned
    /// by the `pc8_external` asmdiff rows; this test pins ACCEPTANCE under
    /// the assertions-on test harness, which is what executes the
    /// `externalize_pc8_reloc` INTERNAL-implies-real-PC8 debug_assert that
    /// the release-like fastbuild binary compiles out.
    fn assemble_ok(asm: &str, arch32: bool) {
        let dir = std::env::temp_dir().join(format!(
            "lccc_acc_{}_{}_{}",
            std::process::id(),
            if arch32 { "32" } else { "64" },
            std::thread::current()
                .name()
                .unwrap_or("t")
                .replace("::", "_")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("t.o");
        let res = if arch32 {
            assemble32(asm, out.to_str().unwrap(), None)
        } else {
            assemble(asm, out.to_str().unwrap(), None)
        };
        let _ = std::fs::remove_dir_all(&dir);
        res.unwrap_or_else(|e| panic!("input must assemble: {e}"));
    }

    /// Assemble `asm`, expecting failure, and return the error text.
    fn assemble_err(asm: &str, arch32: bool) -> String {
        let dir = std::env::temp_dir().join(format!(
            "lccc_rej_{}_{}_{}",
            std::process::id(),
            if arch32 { "32" } else { "64" },
            std::thread::current()
                .name()
                .unwrap_or("t")
                .replace("::", "_")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("t.o");
        let res = if arch32 {
            assemble32(asm, out.to_str().unwrap(), None)
        } else {
            assemble(asm, out.to_str().unwrap(), None)
        };
        let _ = std::fs::remove_dir_all(&dir);
        res.expect_err("input must be rejected")
    }

    #[test]
    fn i686_prefixed_short_branches_patch_the_last_byte() {
        let dir = std::env::temp_dir().join(format!("lccc_pc8_prefix_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _scratch = ScratchDir(dir.clone());
        let out = dir.join("m.o");
        assemble32(
            ".text\ndata16 jcxz 1f\ndata16 jcxz ext\nnop\n1: data16 jcxz 1b\n",
            out.to_str().unwrap(),
            None,
        )
        .unwrap();
        let obj = std::fs::read(out).unwrap();
        // Legacy prefixes precede E3; displacement bytes are 05, FF, FC.
        assert!(obj.windows(13).any(|w| w
            == [
                0x67, 0x66, 0xe3, 0x05, 0x67, 0x66, 0xe3, 0xff, 0x90, 0x67, 0x66, 0xe3, 0xfc,
            ]));
    }

    /// Short-only branches to externals assemble (GAS emits a real PC8
    /// relocation and range-checks at link time); the x86-64 arm routes
    /// through the PC8_INTERNAL rewrite whose debug_assert this harness
    /// executes.
    #[test]
    fn pc8_external_assembles() {
        assemble_ok(".text\njrcxz ext_a\nloop ext_b\n", false);
        assemble_ok(".text\njecxz ext_a\nloop ext_b\n", true);
    }

    /// Every string below is GAS 2.47's exact text (`--64` and `--32`);
    /// the `pc8.casefile` `reject` groups assert the refusal itself.
    #[test]
    fn pc8_range_error_matches_gas() {
        let fwd = ".text\njrcxz far\n.fill 300,1,0x90\nfar: ret\n";
        assert_eq!(
            assemble_err(fwd, false),
            "value of 300 too large for field of 1 byte at 0000000000000001"
        );
        let bwd = ".text\nfar: nop\n.fill 300,1,0x90\njrcxz far\n";
        assert_eq!(
            assemble_err(bwd, false),
            "value of fffffffffffffed1 too large for field of 1 byte at 000000000000012e"
        );
        let fwd32 = ".text\njecxz far\n.fill 300,1,0x90\nfar: ret\n";
        assert_eq!(
            assemble_err(fwd32, true),
            "value of 300 too large for field of 1 byte at 00000001"
        );
        let bwd32 = ".text\nfar: nop\n.fill 300,1,0x90\njecxz far\n";
        assert_eq!(
            assemble_err(bwd32, true),
            "value of fffffed1 too large for field of 1 byte at 0000012e"
        );
    }

    #[test]
    fn cant_resolve_names_match_gas() {
        // A local minuend folds to its section; externals stay verbatim.
        assert_eq!(
            assemble_err(".text\nl1: nop\nmovq $(l1-xtrnA), %rax\n", false),
            "can't resolve .text - xtrnA"
        );
        assert_eq!(
            assemble_err(".text\nmovq $(xtrn1-xtrn2), %rax\n", false),
            "can't resolve xtrn1 - xtrn2"
        );
        assert_eq!(
            assemble_err(".text\nl1: nop\nmovl $(l1-xtrnA), %eax\n", true),
            "can't resolve .text - xtrnA"
        );
    }

    #[test]
    fn i686_quad_extern_diff_is_unrepresentable() {
        assert_eq!(
            assemble_err(".data\nqloc: .quad 0\n.quad xtrn_q - qloc\n", true),
            "cannot represent relocation type BFD_RELOC_64_PCREL"
        );
        assert_eq!(
            assemble_err(".data\n.quad plainExt\n", true),
            "cannot represent relocation type BFD_RELOC_64"
        );
        assert_eq!(
            assemble_err(".data\n.quad extdot - .\n", true),
            "cannot represent relocation type BFD_RELOC_64_PCREL"
        );
        assert_eq!(
            assemble_err(".text\nt1: nop\n.data\n.quad t1 - .\n", true),
            "cannot represent relocation type BFD_RELOC_64_PCREL"
        );
    }

    /// GNU as 2.47 ordering inside the align-apply: a positive max-skip
    /// may SKIP even the signed-shift bucket (align >= 1<<63), the bucket
    /// itself never raises sh_addralign, and only a pad that survives the
    /// skip test errors.
    #[test]
    fn gas247_absurd_align_skip_before_error() {
        // @0: no-op, no raise (GAS records nothing for this bucket).
        let obj = assemble_object(".data\n.p2align 63\n.byte 3\n");
        assert_eq!(section_bytes(&obj, ".data").unwrap(), vec![3u8]);
        assert_eq!(
            section_addralign(&obj, ".data"),
            Some(1),
            "bucket never raises"
        );
        // @1 with a positive cap: SKIP — GAS accepts, align stays 1.
        let obj = assemble_object(".data\n.byte 1\n.p2align 63,,5\n.byte 2\n");
        assert_eq!(
            section_bytes(&obj, ".data").unwrap().len(),
            2,
            "p2align 63,,5 @1 must skip the pad (GAS assembles it)"
        );
        assert_eq!(section_addralign(&obj, ".data"), Some(1));
        // @1 without a cap: error (GAS "jump over nop padding out of range").
        let err = assemble_err(".data\n.byte 1\n.p2align 63\n", false);
        assert!(
            err.contains("63") || err.contains("out of range"),
            "got: {err}"
        );
        // Clamp family behaves like 63.
        assemble_object(".data\n.p2align 64\n.byte 3\n");
        assemble_object(".data\n.p2align -1\n.byte 3\n");
        assert!(assemble_err(".data\n.byte 1\n.p2align 64\n", false).len() > 0);
        assert!(assemble_err(".data\n.byte 1\n.p2align -1\n", false).len() > 0);
        // Raise-on-skip stays intact for representable alignments.
        let obj = assemble_object(".data\n.byte 1\n.p2align 4,,0\n.byte 2\n");
        assert_eq!(
            section_bytes(&obj, ".data").unwrap().len(),
            17,
            "max-skip 0 is unlimited: full 15-byte pad"
        );
        assert_eq!(section_addralign(&obj, ".data"), Some(16));
        // Section-kind axis (PR768 H1): the bucket verdict is section-kind
        // independent on GAS 2.47 — `.text` and custom `ax`/`w` sections
        // skip under a positive cap and reject uncapped exactly like
        // `.data`.  (The review's ".text rejects caps 0/1/5/100" came from
        // binutils 2.40, not the pinned oracle.)
        for (sec, sname) in [
            (".text", ".text"),
            (".section .cax,\"ax\"", ".cax"),
            (".section .cw,\"w\"", ".cw"),
        ] {
            let obj = assemble_object(&format!("{sec}\n.byte 1\n.p2align 63,,5\n.byte 2\n"));
            assert_eq!(
                section_bytes(&obj, sname).unwrap().len(),
                2,
                "{sec} p2align 63,,5 @1 must skip the pad (GAS 2.47 accepts)"
            );
            assert_eq!(
                section_addralign(&obj, sname),
                Some(1),
                "{sec} bucket never raises, even when skipped"
            );
            let err = assemble_err(&format!("{sec}\n.byte 1\n.p2align 63\n"), false);
            assert!(
                err.contains("63") || err.contains("out of range") || err.contains("padding"),
                "{sec} uncapped p2align 63 @1 must fail, got: {err}"
            );
            let obj = assemble_object(&format!("{sec}\n.p2align 63,,5\n.byte 3\n"));
            assert_eq!(
                section_bytes(&obj, sname).unwrap(),
                vec![3u8],
                "{sec} @0 is a no-op with no raise"
            );
            assert_eq!(section_addralign(&obj, sname), Some(1), "{sec} @0 no raise");
        }
    }

    /// `sh_size` of `name` from an ELF64 object (NOBITS sections have no
    /// file bytes, so `section_bytes` cannot see their positions).
    fn section_size(obj: &[u8], name: &str) -> Option<u64> {
        let e_shoff = u64::from_le_bytes(obj[40..48].try_into().unwrap()) as usize;
        let e_shentsize = u16::from_le_bytes(obj[58..60].try_into().unwrap()) as usize;
        let e_shnum = u16::from_le_bytes(obj[60..62].try_into().unwrap()) as usize;
        let e_shstrndx = u16::from_le_bytes(obj[62..64].try_into().unwrap()) as usize;
        let sh = e_shoff + e_shstrndx * e_shentsize;
        let sh_off = u64::from_le_bytes(obj[sh + 24..sh + 32].try_into().unwrap()) as usize;
        let sh_sz = u64::from_le_bytes(obj[sh + 32..sh + 40].try_into().unwrap()) as usize;
        let names = &obj[sh_off..sh_off + sh_sz];
        for i in 0..e_shnum {
            let o = e_shoff + i * e_shentsize;
            let nm = u32::from_le_bytes(obj[o..o + 4].try_into().unwrap()) as usize;
            let end = names[nm..]
                .iter()
                .position(|&b| b == 0)
                .map(|p| nm + p)
                .unwrap_or(names.len());
            if &names[nm..end] == name.as_bytes() {
                return Some(u64::from_le_bytes(obj[o + 32..o + 40].try_into().unwrap()));
            }
        }
        None
    }

    /// GNU as 2.47 NOBITS verdict law (measured on both targets): stores
    /// of non-zero content are errors (numeric checks use the RAW value
    /// before truncation — `.long 1<<32` stores zeros and is STILL an
    /// error), non-empty non-zero strings error with the string wording,
    /// `.fill` errors with the fill wording (also on the raw value:
    /// `.fill 4,1,256` truncates to zeros and is still rejected), while
    /// zero stores, all-zero strings, and POSITION directives (`.zero`,
    /// `.space` — even with a non-zero fill byte — `.org`, `.p2align`
    /// with any fill) are legal and only advance the location.
    #[test]
    fn gas247_nobits_store_and_position_laws() {
        for (src, needle) in [
            (".bss\n.byte 1\n", "non-zero value"),
            (".bss\n.short 256\n", "non-zero value"),
            (".bss\n.long 4294967296\n", "non-zero value"),
            (".bss\n.quad 1\n", "non-zero value"),
            (".bss\n.uleb128 1\n", "non-zero value"),
            (".bss\n.sleb128 -1\n", "non-zero value"),
            (".bss\n.ascii \"ab\"\n", "non-empty string"),
            (".bss\n.asciz \"a\"\n", "non-empty string"),
            (".bss\n.fill 4,1,7\n", "fill section"),
            (".bss\n.fill 4,1,256\n", "fill section"),
            (".section .foo,\"aw\",@nobits\n.byte 1\n", "non-zero value"),
            (".bss\n.byte 1\n.p2align 4\n", "non-zero value"),
        ] {
            let err = assemble_err(src, false);
            assert!(
                err.contains(needle),
                "{src:?}: expected {needle:?} in error, got: {err}"
            );
        }

        // Zero stores + all-zero strings: accepted, location advances.
        let obj = assemble_object(
            ".bss\n.byte 0\n.short 0\n.long 0\n.quad 0\n.uleb128 0\n.sleb128 0\n.ascii \"\"\n.ascii \"\\000\"\n.fill 4,1,0\n",
        );
        // .byte0 + .short0 + .long0 + .quad0 + .uleb128 0 + .sleb128 0
        // + .ascii "" (nothing) + .ascii "\000" (one zero byte) + .fill 4,1,0
        assert_eq!(
            section_size(&obj, ".bss"),
            Some(1 + 2 + 4 + 8 + 1 + 1 + 1 + 4)
        );

        // Position directives: never rejected, even with non-zero fill
        // bytes — a NOBITS section stores nothing, so the fill value is
        // irrelevant (measured: `.space 4,1` and `.p2align 4,0xff` are
        // accepted in `.bss` by GAS 2.47).
        let obj =
            assemble_object(".bss\n.org 8,0xff\n.zero 4\n.space 4,1\n.p2align 4,0xff\n.byte 0\n");
        assert_eq!(section_size(&obj, ".bss"), Some(17));

        // PROGBITS content is untouched by the rule.
        assemble_object(".data\n.byte 1\n.short 256\n.fill 4,1,7\n");
    }

    /// Sparse NOBITS at scale (GAS 2.47 measured with `.byte 0; FORM;
    /// after: .long 0` in `.bss`): zero content and position padding with
    /// ANY fill byte are a size, so a gigabyte gap followed by more zeros
    /// costs a counter -- the old writer refused or materialised it. Only
    /// non-zero instruction bytes are materialised, and only from where they
    /// start. PROGBITS keeps the per-directive ceiling.
    #[test]
    fn sparse_nobits_holds_zero_content_as_a_size() {
        const G: u64 = 1 << 30;
        for (src, size) in [
            (format!(".bss\n.byte 0\n.zero {G}\n.long 0\n"), G + 5),
            (format!(".bss\n.byte 0\n.fill {G},1,0\n.long 0\n"), G + 5),
            (
                format!(".bss\n.byte 0\n.fill {G},4,0\n.long 0\n"),
                4 * G + 5,
            ),
            (format!(".bss\n.byte 0\n.skip {G},7\n.long 0\n"), G + 5),
            (format!(".bss\n.byte 0\n.org {G},7\n.long 0\n"), G + 4),
            (
                format!(".bss\n.byte 0\n.zero {G}\n.uleb128 0\n.sleb128 0\n"),
                G + 3,
            ),
            (
                format!(".bss\n.byte 0\n.zero {G}\n.p2align 4,0x90\n"),
                G + 16,
            ),
            (format!(".bss\nnop\n.zero {G}\n.long 0\n"), G + 5),
        ] {
            let obj = assemble_object(&src);
            assert_eq!(section_size(&obj, ".bss"), Some(size), "{src:?}");
            assert!(obj.len() < 1 << 16, "{src:?}: {} object bytes", obj.len());
        }
        // A symbolic `.skip` resolved after a held tail (GAS: 0x1c); the
        // #844 tail made this an out-of-range splice (internal error).
        let obj = assemble_object(".bss\n.zero 16\n.skip 2f-1f\n1:\n.zero 4\n2:\n.long 0\n");
        assert_eq!(section_size(&obj, ".bss"), Some(0x1c));
        // An instruction after a held tail sits at the right offset.
        let obj = assemble_object(".bss\n.zero 16\nnop\nafter:\n.long 0\n");
        assert_eq!(section_size(&obj, ".bss"), Some(21));
        // PROGBITS: the ceiling still refuses a runaway fill, zero or not.
        for src in [
            ".data\n.fill 268435457,1,1\n",
            ".data\n.fill 268435457,1,0\n",
        ] {
            let err = assemble_err(src, false);
            assert!(err.contains("directive limit"), "{src:?}: {err}");
        }
        // NOBITS raw-value law survives the size path.
        let err = assemble_err(&format!(".bss\n.fill {G},1,1\n"), false);
        assert!(err.contains("fill section"), "{err}");
    }

    /// P1 bare-input law (GAS 2.47 measured, both targets): content
    /// before any section directive lands in the default `.text`, and a
    /// section-only `.p2align` still creates the section and records the
    /// alignment (bare `.p2align 4` -> `.text` sh_addralign 16, size 0).
    #[test]
    fn gas247_bare_input_default_section() {
        let obj = assemble_object(".byte 1\n");
        assert_eq!(section_bytes(&obj, ".text"), Some(vec![1]));
        let obj = assemble_object(".zero 4\n");
        assert_eq!(section_size(&obj, ".text"), Some(4));
        let obj = assemble_object(".ascii \"ab\"\n");
        assert_eq!(section_bytes(&obj, ".text"), Some(b"ab".to_vec()));
        let obj = assemble_object(".fill 2,1,7\n");
        assert_eq!(section_bytes(&obj, ".text"), Some(vec![7, 7]));
        let obj = assemble_object(".p2align 4\n");
        assert_eq!(section_size(&obj, ".text"), Some(0));
        assert_eq!(section_addralign(&obj, ".text"), Some(16));
        let obj = assemble_object(".byte 1\n.p2align 4\n");
        assert_eq!(section_size(&obj, ".text"), Some(16));
        assert_eq!(section_addralign(&obj, ".text"), Some(16));
    }

    /// The assembly-wide directive-fill budget: one maximum-size fill is
    /// materialized (exactly at the per-directive ceiling), two fill the
    /// whole budget, and the NEXT request — however small — is refused
    /// BEFORE its allocation.  This is the N×256 MiB amplification hole
    /// the per-directive cap alone cannot close.
    #[test]
    fn fill_budget_bounds_resident_fill() {
        // Exactly at MAX_TOTAL_DIRECTIVE_FILL: still accepted.
        let obj = assemble_object(".data\n.zero 268435456\n.zero 268435456\n");
        assert_eq!(section_size(&obj, ".data"), Some(2 * 268435456));
        // One byte more, anywhere, trips the budget.
        let err = assemble_err(".data\n.zero 268435456\n.zero 268435456\n.zero 1\n", false);
        assert!(err.contains("budget"), "got: {err}");
    }

    /// The directive-fill ceiling refuses `.zero` / `.skip` / `.org` and
    /// align padding at 256 MiB + 1, BEFORE any allocation — the old
    /// 4 GiB threshold let `.p2align 29,,4294967295` materialize 512 MiB
    /// and `.zero -1` reach for 4 GiB - 1.
    #[test]
    fn gas247_fill_ceiling_refuses_before_alloc() {
        // Negatives stay no-ops (GAS-accepted) instead of wrapping.
        let obj = assemble_object(".data\n.zero -1\n.space -5,0x90\n");
        assert_eq!(section_bytes(&obj, ".data").unwrap().len(), 0);
        // 256 MiB + 1: refused.
        let err = assemble_err(".data\n.zero 268435457\n", false);
        assert!(
            err.contains("268435457") || err.contains("limit"),
            "got: {err}"
        );
        // Same ceiling through the SkipExpr path.
        let err = assemble_err(".data\n.space 268435457,0x90\n", false);
        assert!(
            err.contains("limit") || err.contains("268435457"),
            "got: {err}"
        );
        // Align padding above the ceiling but below the old 4 GiB cap.
        let err = assemble_err(".data\n.byte 1\n.p2align 29,,4294967295\n", false);
        assert!(
            err.contains("too large") || err.contains("limit"),
            "got: {err}"
        );
        // .org past the ceiling.
        let err = assemble_err(".data\n.org 268435457\n", false);
        assert!(
            err.contains("268435457") || err.contains("limit"),
            "got: {err}"
        );
        // Accepted: exactly at the ceiling is allowed; fill law stays GAS.
        assemble_object(".data\n.fill -1,1,255\n.fill 4611686018427387904,4\n.fill 1,9\n");
        // The overflow wrap is a zero-BYTE accept, not just a non-error:
        // `repeat * size` = 2^64 wraps mod 2^64 to 0, which is what GAS
        // 2.47 emits (sh_size 0, measured on both pinned targets) and what
        // llvm-mc 23.1.2 emits — triple-oracle unanimous (PR768 M1).
        let obj = assemble_object(".data\n.fill 4611686018427387904,4\n");
        assert_eq!(
            section_bytes(&obj, ".data").unwrap().len(),
            0,
            "fill 2^62,4 must materialize exactly 0 bytes (GAS 2.47 + llvm-mc 23.1.2)"
        );
        // A literal above u64::MAX must surface as an error somewhere in
        // the pipeline (GAS: expression error); x86 defers the repeat to
        // the writer, which evaluates it when the gap is resolved.
        let err = assemble_err(".data\n.fill 18446744073709551616,1,0\n", false);
        assert!(
            err.contains("18446744073709551616") || err.contains("integer") || err.contains("bad"),
            "got: {err}"
        );
        let obj = assemble_object(".data\n.zero 64\n");
        assert_eq!(section_bytes(&obj, ".data").unwrap().len(), 64);
    }

    /// `(name, sh_flags, sh_entsize)` of every section of an ELF64 object,
    /// in index order.
    fn section_headers(obj: &[u8]) -> Vec<(String, u64, u64)> {
        let field = |at: usize, width: usize| {
            obj[at..at + width]
                .iter()
                .rev()
                .fold(0u64, |v, &b| v << 8 | u64::from(b))
        };
        let (shoff, shentsize) = (field(40, 8) as usize, field(58, 2) as usize);
        let (shnum, shstrndx) = (field(60, 2) as usize, field(62, 2) as usize);
        let names = field(shoff + shstrndx * shentsize + 24, 8) as usize;
        (0..shnum)
            .map(|i| {
                let header = shoff + i * shentsize;
                let start = names + field(header, 4) as usize;
                let len = obj[start..].iter().position(|&b| b == 0).unwrap();
                let name = String::from_utf8_lossy(&obj[start..start + len]).into_owned();
                (name, field(header + 8, 8), field(header + 56, 8))
            })
            .collect()
    }

    /// `(name, st_info, st_other, st_shndx)` of every symbol of an ELF64
    /// object, in index order.
    fn symbols(obj: &[u8]) -> Vec<(String, u8, u8, u16)> {
        let symtab = section_bytes(obj, ".symtab").expect("symbol table");
        let strtab = section_bytes(obj, ".strtab").expect("string table");
        symtab
            .chunks_exact(24)
            .map(|sym| {
                let start = u32::from_le_bytes(sym[0..4].try_into().unwrap()) as usize;
                let len = strtab[start..].iter().position(|&b| b == 0).unwrap();
                let name = String::from_utf8_lossy(&strtab[start..start + len]).into_owned();
                (name, sym[4], sym[5], u16::from_le_bytes([sym[6], sym[7]]))
            })
            .collect()
    }

    /// `(r_offset, r_type, symbol, r_addend)` of every entry of an ELF64
    /// RELA section, by offset; a section symbol goes by its section's
    /// name. Empty when the object has no such section.
    fn rela_entries(obj: &[u8], name: &str) -> Vec<(u64, u32, String, i64)> {
        let Some(rela) = section_bytes(obj, name) else {
            return Vec::new();
        };
        let (symbols, sections) = (symbols(obj), section_headers(obj));
        let mut entries: Vec<_> = rela
            .chunks_exact(24)
            .map(|entry| {
                let info = u64::from_le_bytes(entry[8..16].try_into().unwrap());
                let (name, st_info, _, shndx) = &symbols[(info >> 32) as usize];
                let symbol = if st_info & 0xf == 3 {
                    sections[usize::from(*shndx)].0.clone()
                } else {
                    name.clone()
                };
                (
                    u64::from_le_bytes(entry[0..8].try_into().unwrap()),
                    info as u32,
                    symbol,
                    i64::from_le_bytes(entry[16..24].try_into().unwrap()),
                )
            })
            .collect();
        entries.sort();
        entries
    }

    /// The same entries with the symbol borrowed, for comparison with
    /// literals.
    fn relocations(entries: &[(u64, u32, String, i64)]) -> Vec<(u64, u32, &str, i64)> {
        entries
            .iter()
            .map(|(offset, kind, symbol, addend)| (*offset, *kind, symbol.as_str(), *addend))
            .collect()
    }

    // x86-64 relocation types.
    const R_64: u32 = 1;
    const R_PC32: u32 = 2;
    const R_PLT32: u32 = 4;
    const R_32: u32 = 10;
    const R_32S: u32 = 11;
    const R_PC8: u32 = 15;

    /// A label of the branch's own section is not always the assembler's to
    /// resolve. A weak definition can be replaced at link time; an ifunc is
    /// reached through the PLT entry that calls its resolver; `sym@PLT` on a
    /// global asks for the linker. Every such branch used to be resolved
    /// here, and shortened: `jmp w` was `eb 1b`, bound to this file's `w`
    /// whatever the link provided. Bytes and relocations are GNU as 2.47's.
    #[test]
    fn a_branch_the_linker_may_rebind_keeps_its_relocation() {
        let obj = assemble_object(concat!(
            ".text\n.weak w\n.globl g\n.type res, @gnu_indirect_function\n",
            "jmp w\njne w\njmp g\njmp g@PLT\njmp res\n",
            "loop w\nloop g\nloop l\njrcxz res\ncall l\n",
            "w: ret\ng: ret\nres: ret\nl: ret\n",
        ));
        assert_eq!(
            section_bytes(&obj, ".text").unwrap(),
            [
                0xe9, 0, 0, 0, 0, // jmp w: the linker's
                0x0f, 0x85, 0, 0, 0, 0, // jne w
                0xeb, 0x18, // jmp g: a plain jump to a global is resolved
                0xe9, 0, 0, 0, 0, // jmp g@PLT: asked for the linker
                0xe9, 0, 0, 0, 0, // jmp res: an ifunc, even a local one
                0xe2, 0x00, // loop w
                0xe2, 0x00, // loop g: no near form, so only a local resolves
                0xe2, 0x0a, // loop l
                0xe3, 0x00, // jrcxz res
                0xe8, 0x03, 0, 0, 0, // call l
                0xc3, 0xc3, 0xc3, 0xc3,
            ]
        );
        assert_eq!(
            relocations(&rela_entries(&obj, ".rela.text")),
            [
                (1, R_PLT32, "w", -4),
                (7, R_PLT32, "w", -4),
                (14, R_PLT32, "g", -4),
                (19, R_PC32, "res", -4),
                (24, R_PC8, "w", -1),
                (26, R_PC8, "g", -1),
                (30, R_PC8, "res", -1),
            ]
        );
    }

    /// GNU as binds once it has read the file, so `.weak`, `.globl`,
    /// `.hidden` and `.type` count wherever they stand. The layout used to
    /// read the binding a symbol had when its label was defined: with the
    /// directives last, `jmp w` and `loop w` were resolved and `jmp res`
    /// went to the resolver.
    #[test]
    fn binding_directives_count_wherever_they_stand() {
        let obj = assemble_object(concat!(
            ".text\njmp w\njne g\njmp res\nloop w\nw: ret\ng: ret\nres: ret\n",
            ".weak w\n.globl g\n.hidden g\n.type res, @gnu_indirect_function\n",
        ));
        assert_eq!(
            section_bytes(&obj, ".text").unwrap(),
            [
                0xe9, 0, 0, 0, 0, 0x75, 0x08, 0xe9, 0, 0, 0, 0, 0xe2, 0x00, 0xc3, 0xc3, 0xc3
            ]
        );
        assert_eq!(
            relocations(&rela_entries(&obj, ".rela.text")),
            [
                (1, R_PLT32, "w", -4),
                (8, R_PC32, "res", -4),
                (13, R_PC8, "w", -1)
            ]
        );
    }

    /// `sym@PLT` names `sym`. When nothing can preempt it -- a local label,
    /// or a global with a visibility that rules it out -- the jump is
    /// resolved and takes its short form; it used to stay five bytes long,
    /// under a label spelled `l@PLT` that relaxation could not find.
    #[test]
    fn a_plt_branch_is_resolved_when_nothing_can_preempt_its_target() {
        let obj = assemble_object(concat!(
            ".text\n.globl gh, gp, gd\n.hidden gh\n.protected gp\n",
            "jmp l@PLT\njne l@PLT\njmp gh@PLT\njmp gp@PLT\njmp gd@PLT\n",
            "l: ret\ngh: ret\ngp: ret\ngd: ret\n",
        ));
        assert_eq!(
            section_bytes(&obj, ".text").unwrap(),
            [
                0xeb, 0x0b, 0x75, 0x09, 0xeb, 0x08, 0xeb, 0x07, 0xe9, 0, 0, 0, 0, 0xc3, 0xc3, 0xc3,
                0xc3
            ]
        );
        assert_eq!(
            relocations(&rela_entries(&obj, ".rela.text")),
            [(9, R_PLT32, "gd", -4)]
        );
    }

    /// Out of rel8 reach a jump to a global label of its own section is
    /// still the assembler's: the near form with its displacement, no
    /// relocation. It used to leave as `R_X86_64_PC32 g-4`, which a linker
    /// refuses in a shared object and GNU as never writes.
    #[test]
    fn a_far_branch_to_a_global_label_is_resolved_in_place() {
        let obj =
            assemble_object(".text\n.globl g\njmp g\njne g\njmp g+1\n.fill 300, 1, 0x90\ng: ret\n");
        assert_eq!(
            section_bytes(&obj, ".text").unwrap(),
            run(
                &[
                    0xe9, 0x37, 0x01, 0, 0, 0x0f, 0x85, 0x31, 0x01, 0, 0, 0xe9, 0x2d, 0x01, 0, 0
                ],
                0x90,
                300,
                &[0xc3]
            )
        );
        assert_eq!(rela_entries(&obj, ".rela.text"), []);
    }

    /// `sym+N` is not `sym`: through a PLT entry the branch would land N
    /// bytes into the entry. GNU as marks a branch PLT32 only when it names
    /// the symbol itself.
    #[test]
    fn a_branch_to_a_symbol_plus_offset_asks_for_no_plt_entry() {
        let obj = assemble_object(".text\njmp ext+1\njne ext+1\ncall ext+2\ncall ext\njmp ext\n");
        assert_eq!(
            relocations(&rela_entries(&obj, ".rela.text")),
            [
                (1, R_PC32, "ext", -3),
                (7, R_PC32, "ext", -3),
                (12, R_PC32, "ext", -2),
                (17, R_PLT32, "ext", -4),
                (22, R_PLT32, "ext", -4),
            ]
        );
    }

    /// The i686 rules are the same ones (GNU as 2.47 `--32`); with REL
    /// relocations a branch left to the linker shows as its in-place
    /// addend, -4 or -1.
    #[test]
    fn i686_branches_follow_the_same_binding_rules() {
        let dir = std::env::temp_dir().join(format!("lccc_bind32_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _scratch = ScratchDir(dir.clone());
        let out = dir.join("m.o");
        assemble32(
            concat!(
                ".text\n.weak w\n.globl g\njmp w\njne w\njmp g\nloop w\njecxz g\ncall l\njmp l\n",
                "w: ret\ng: ret\nl: ret\n",
            ),
            out.to_str().unwrap(),
            None,
        )
        .unwrap();
        assert_eq!(
            section_bytes(&std::fs::read(&out).unwrap(), ".text").unwrap(),
            [
                0xe9, 0xfc, 0xff, 0xff, 0xff, // jmp w
                0x0f, 0x85, 0xfc, 0xff, 0xff, 0xff, // jne w
                0xeb, 0x0c, // jmp g
                0xe2, 0xff, // loop w
                0xe3, 0xff, // jecxz g
                0xe8, 0x04, 0, 0, 0, // call l
                0xeb, 0x02, // jmp l
                0xc3, 0xc3, 0xc3,
            ]
        );
    }

    /// A visibility only narrows (GNU as 2.47): `.protected` after
    /// `.hidden` is refused, `.hidden` after `.protected` applies.
    #[test]
    fn a_visibility_only_narrows() {
        let obj = assemble_object(concat!(
            ".text\n.globl a, b, c\n.hidden a\n.protected a\n.protected b\n.hidden b\n",
            ".hidden c\n.internal c\na: ret\nb: ret\nc: ret\n",
        ));
        let visibility = |name: &str| {
            symbols(&obj)
                .into_iter()
                .find(|(n, ..)| n == name)
                .map(|(_, _, other, _)| other & 3)
        };
        // STV_INTERNAL = 1, STV_HIDDEN = 2.
        assert_eq!(visibility("a"), Some(2));
        assert_eq!(visibility("b"), Some(2));
        assert_eq!(visibility("c"), Some(1));
    }

    /// A constant in a mergeable section is named by its symbol. The linker
    /// reads `section + addend` there as the address of an entry, finds
    /// where merging put that entry and relocates to it -- and the -4 of a
    /// RIP-relative reference, or the `+2` of `.Ls1+2`, is not part of an
    /// entry's address. Folded into the section, `movdqa .Lm1(%rip)` named
    /// "twelve bytes into `.Lm0`": mold loaded another constant once the
    /// pool was merged with another object's, and lld refuses the entry at
    /// -4 of the first one. The kernel's crypto code keeps every constant
    /// it loads in sections like these. Relocations are GNU as 2.47's
    /// (`tc_i386_fix_adjustable`, `adjust_reloc_syms`): only an absolute
    /// reference to the symbol itself moves to the section.
    #[test]
    fn references_into_a_mergeable_section_name_the_symbol() {
        let obj = assemble_object(concat!(
            ".section .rodata.cst16.m,\"aM\",@progbits,16\n",
            ".Lm0: .quad 1, 2\n.Lm1: .quad 3, 4\n",
            ".section .rodata.str1.1,\"aMS\",@progbits,1\n",
            ".Ls0: .string \"abc\"\n.Ls1: .string \"defg\"\n",
            ".text\nmovdqa .Lm0(%rip), %xmm0\nmovdqa .Lm1(%rip), %xmm1\n",
            "lea .Ls1(%rip), %rax\nlea .Ls1+1(%rip), %rax\n",
            "movl $.Ls1, %edi\nmovl $.Ls1+2, %edi\nmovq $.Lm1, %rdi\nret\n",
            ".data\n.quad .Lm1, .Ls1, .Ls1+2\n.long .Ls1 - .\n",
        ));
        assert_eq!(
            relocations(&rela_entries(&obj, ".rela.text")),
            [
                (0x04, R_PC32, ".Lm0", -4),
                (0x0c, R_PC32, ".Lm1", -4),
                (0x13, R_PC32, ".Ls1", -4),
                (0x1a, R_PC32, ".Ls1", -3),
                (0x1f, R_32, ".rodata.str1.1", 4),
                (0x24, R_32, ".Ls1", 2),
                (0x2b, R_32S, ".rodata.cst16.m", 16),
            ]
        );
        assert_eq!(
            relocations(&rela_entries(&obj, ".rela.data")),
            [
                (0x00, R_64, ".rodata.cst16.m", 16),
                (0x08, R_64, ".rodata.str1.1", 4),
                (0x10, R_64, ".Ls1", 2),
                (0x18, R_PC32, ".Ls1", 0),
            ]
        );
        // The symbols the relocations name are in the table, local and
        // defined; the one nothing names (`.Ls0`) is not.
        let table = symbols(&obj);
        for name in [".Lm0", ".Lm1", ".Ls1"] {
            let (_, info, _, shndx) = table
                .iter()
                .find(|(n, ..)| n == name)
                .unwrap_or_else(|| panic!("{name} is not in the symbol table"));
            assert_eq!((info >> 4, *shndx != 0), (0, true), "{name}");
        }
        assert!(!table.iter().any(|(n, ..)| n == ".Ls0"));
    }

    /// The header of a mergeable section states the size of its entries,
    /// the argument after the type. It used to be 0 for a constant pool and
    /// 1 for every string pool: bfd and lld leave a pool with entity size 0
    /// alone, mold merged it byte by byte, and a pool of 4-byte characters
    /// was split at its first zero byte.
    #[test]
    fn a_mergeable_section_states_its_entity_size() {
        let obj = assemble_object(concat!(
            ".section .rodata.cst16.k,\"aM\",@progbits,16\n.quad 1, 2\n",
            ".section .rodata.str4.4,\"aMS\",@progbits,4\n.long 97, 0\n",
            ".section .rodata.str1.1,\"aMS\",@progbits,1\n.string \"a\"\n",
            ".section .pool,\"aMG\",@progbits,8,sig,comdat\nsig: .quad 7\n",
            // No size: not mergeable (GNU as warns and drops the flags).
            ".section .unsized,\"aM\",@progbits\n.quad 9\n",
            // Re-entered by name alone: the same section, the same size.
            ".section .rodata.cst16.k\n.quad 3, 4\n",
        ));
        const MERGE: u64 = 0x10;
        const STRINGS: u64 = 0x20;
        let headers = section_headers(&obj);
        let header = |name: &str| {
            headers
                .iter()
                .find(|(n, ..)| n == name)
                .map(|&(_, flags, entsize)| (flags & (MERGE | STRINGS), entsize))
        };
        assert_eq!(header(".rodata.cst16.k"), Some((MERGE, 16)));
        assert_eq!(header(".rodata.str4.4"), Some((MERGE | STRINGS, 4)));
        assert_eq!(header(".rodata.str1.1"), Some((MERGE | STRINGS, 1)));
        assert_eq!(header(".pool"), Some((MERGE, 8)));
        assert_eq!(header(".unsized"), Some((0, 0)));
        assert_eq!(section_bytes(&obj, ".rodata.cst16.k").unwrap().len(), 32);
        // The group is named by the argument after the entity size, not
        // by the size: its signature is `sig`.
        assert!(headers.iter().any(|(n, ..)| n == ".group"));
        assert!(!symbols(&obj).iter().any(|(n, ..)| n == "8"));
        assert_eq!(
            assemble_err(
                ".section .p,\"aM\",@progbits,8\n.section .p,\"aM\",@progbits,16\n",
                false
            ),
            "changed section entity size for .p"
        );
    }

    /// A `.set` alias is a symbol of its own at the place of its label,
    /// bound by its own attributes (GNU as 2.47). A local one is resolved
    /// like a local label -- `call al`, `jmp al`, an alias of an alias, even
    /// an alias of a weak function -- and a global one like a global label:
    /// `jmp gal` is resolved, `call gal` is the linker's. Every reference
    /// used to keep a relocation and its near form; the kernel's
    /// `SYM_FUNC_START_LOCAL_ALIAS` functions are called this way.
    #[test]
    fn an_alias_is_bound_by_its_own_attributes_at_its_label() {
        let obj = assemble_object(concat!(
            ".text\nf1: ret\n.set al, f1\n.set al2, al\n.globl gal\n.set gal, f1\n",
            ".weak w\nw: ret\n.set alw, w\n",
            "call al\njmp al\njne al2\ncall gal\njmp gal\njmp alw\nloop al\ncall alw\n",
        ));
        assert_eq!(
            section_bytes(&obj, ".text").unwrap(),
            [
                0xc3, 0xc3, // f1, w
                0xe8, 0xf9, 0xff, 0xff, 0xff, // call al
                0xeb, 0xf7, // jmp al
                0x75, 0xf5, // jne al2
                0xe8, 0, 0, 0, 0, // call gal
                0xeb, 0xee, // jmp gal
                0xeb, 0xed, // jmp alw
                0xe2, 0xea, // loop al
                0xe8, 0xe6, 0xff, 0xff, 0xff, // call alw
            ]
        );
        assert_eq!(
            relocations(&rela_entries(&obj, ".rela.text")),
            [(12, R_PLT32, "gal", -4)]
        );
    }

    /// The versioned name of a `.symver` is its symbol under another
    /// spelling, with that symbol's binding. `remove` drops the plain name
    /// from the table and the call is retargeted at `foo@VERS_1`: still a
    /// call to a global function, so still the linker's (GNU as 2.47 keeps
    /// a `PLT32`). Read as an alias of its own, local by default, it was
    /// resolved in place.
    #[test]
    fn a_versioned_name_is_bound_like_the_symbol_it_versions() {
        let obj = assemble_object(concat!(
            ".text\n.globl foo\nfoo: ret\n.symver foo, foo@VERS_1, remove\n",
            ".globl bar\nbar: call foo\njmp foo@PLT\nret\n",
        ));
        assert_eq!(
            section_bytes(&obj, ".text").unwrap(),
            [0xc3, 0xe8, 0, 0, 0, 0, 0xe9, 0, 0, 0, 0, 0xc3]
        );
        assert_eq!(
            relocations(&rela_entries(&obj, ".rela.text")),
            [
                (2, R_PLT32, "foo@VERS_1", -4),
                (7, R_PLT32, "foo@VERS_1", -4)
            ]
        );
    }

    /// One symbol plus a constant is that, however it is grouped.
    /// des3_ede-asm_64.S addresses its S-boxes as
    /// `#define s2 ((s1) + (64*8))`, `#define s3 ((s2) + (64*8))`, ... and
    /// loads `s8(%rip)`; the text between the parentheses became the name of
    /// an undefined symbol, seven of them, and the object could not be
    /// linked. Relocations are GNU as 2.47's.
    #[test]
    fn a_grouped_symbol_expression_is_one_symbol_plus_a_constant() {
        let obj = assemble_object(concat!(
            ".section .rodata\n.Ls: .fill 64\n.text\n",
            "leaq ((.Ls) + (4*8))(%rip), %rax\n",
            "leaq (((.Ls) + (4*8)) + (4*8))(%rip), %rbx\n",
            "movq ((.Ls) + 8)(%rip), %rsi\n",
            "leaq ((.Ls)+(4*8))(,%rax,8), %rdi\n",
        ));
        assert_eq!(
            relocations(&rela_entries(&obj, ".rela.text")),
            [
                (3, R_PC32, ".rodata", 28),
                (10, R_PC32, ".rodata", 60),
                (17, R_PC32, ".rodata", 4),
                (25, R_32S, ".rodata", 32),
            ]
        );
        // Nothing undefined: every name the object mentions is its own.
        assert!(
            symbols(&obj)
                .iter()
                .skip(1)
                .all(|(_, _, _, shndx)| *shndx != 0),
            "{:?}",
            symbols(&obj)
        );
        // A branch target is an expression too: a macro that expands to
        // `(name)` names `name`. These were refused as memory operands.
        assert_eq!(
            assemble_text(concat!(
                ".text\nf: ret\njmp (f)\ncall (f)\ncall (f)+0\njne (f)\n",
                "jmp ((f)+1)\nloop (f)\nret\n",
            )),
            [
                0xc3, // f
                0xeb, 0xfd, // jmp (f)
                0xe8, 0xf8, 0xff, 0xff, 0xff, // call (f)
                0xe8, 0xf3, 0xff, 0xff, 0xff, // call (f)+0
                0x75, 0xf1, // jne (f)
                0xeb, 0xf0, // jmp ((f)+1)
                0xe2, 0xed, // loop (f)
                0xc3,
            ]
        );
    }
}

/// Differential tests of the batched section edits (`apply_jump_transitions`,
/// `PadQueue` + `flush_padding_edits`) against the sequential reference
/// (`SEQUENTIAL_EDITS`): the same source is assembled both ways and the
/// complete objects — section bytes, relocations, symbol values — must be
/// identical, or both runs must fail with the same diagnostic.
#[cfg(test)]
mod batched_edit_differential_tests {
    use super::{PAD_QUEUE_FALLBACKS, PAD_QUEUE_FORCE_FALLBACK, SEQUENTIAL_EDITS};
    use crate::backend::i686::assembler::assemble as assemble32;
    use crate::backend::x86::assembler::assemble as assemble64;
    use std::fmt::Write as _;

    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        Batched,
        /// Batched, with the queue's flush-and-requeue fallback forced on
        /// every rewrite after a sweep's first.
        BatchedForcedFallback,
        Sequential,
    }

    fn object(asm: &str, arch32: bool, mode: Mode) -> Result<Vec<u8>, String> {
        let dir = std::env::temp_dir().join(format!(
            "lccc_batch_{}_{}_{}_{}",
            std::process::id(),
            if arch32 { 32 } else { 64 },
            mode as u8,
            std::thread::current()
                .name()
                .unwrap_or("t")
                .replace("::", "_")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("t.o");
        SEQUENTIAL_EDITS.set(mode == Mode::Sequential);
        PAD_QUEUE_FORCE_FALLBACK.set(mode == Mode::BatchedForcedFallback);
        let res = if arch32 {
            assemble32(asm, out.to_str().unwrap(), None)
        } else {
            assemble64(asm, out.to_str().unwrap(), None)
        };
        SEQUENTIAL_EDITS.set(false);
        PAD_QUEUE_FORCE_FALLBACK.set(false);
        let res = res.map(|()| std::fs::read(&out).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
        res
    }

    /// Assemble `asm` sequentially and in both batched modes; panic on any
    /// difference.  Returns the (common) result.
    fn same(asm: &str, arch32: bool, what: &str) -> Result<Vec<u8>, String> {
        let sequential = object(asm, arch32, Mode::Sequential);
        for mode in [Mode::Batched, Mode::BatchedForcedFallback] {
            check_same(
                &object(asm, arch32, mode),
                &sequential,
                asm,
                arch32,
                what,
                mode,
            );
        }
        sequential
    }

    fn check_same(
        batched: &Result<Vec<u8>, String>,
        sequential: &Result<Vec<u8>, String>,
        asm: &str,
        arch32: bool,
        what: &str,
        mode: Mode,
    ) {
        if batched != sequential {
            let detail = match (batched, sequential) {
                (Ok(b), Ok(s)) => {
                    let at = b
                        .iter()
                        .zip(s)
                        .position(|(x, y)| x != y)
                        .unwrap_or(b.len().min(s.len()));
                    format!(
                        "objects differ at byte {at} (sizes {} vs {})",
                        b.len(),
                        s.len()
                    )
                }
                (b, s) => format!(
                    "results differ: batched {:?} vs sequential {:?}",
                    b.as_ref().err(),
                    s.as_ref().err()
                ),
            };
            let forced = if mode == Mode::BatchedForcedFallback {
                ", forced fallback"
            } else {
                ""
            };
            panic!("{what} (arch32={arch32}{forced}): {detail}\n--- source ---\n{asm}");
        }
    }

    /// Both architectures, both algorithms, and the source must assemble.
    fn same_ok(asm: &str, what: &str) -> Vec<u8> {
        let mut text64 = Vec::new();
        for arch32 in [false, true] {
            match same(asm, arch32, what) {
                Ok(obj) if !arch32 => text64 = obj,
                Ok(_) => {}
                Err(e) => panic!("{what} (arch32={arch32}) must assemble: {e}\n{asm}"),
            }
        }
        text64
    }

    fn nops(n: usize) -> String {
        "nop\n".repeat(n)
    }

    #[test]
    fn padding_runs_at_the_same_offset() {
        // An empty run, a max-skip run and a plain run stacked at one
        // offset, re-sized when the leading jump shrinks and grows back.
        let asm = format!(
            ".text\nf:\njmp .Lfar\n{}.p2align 3\n.p2align 4,,5\n.balign 2\n.La:\n{}jne .La\n{}.Lfar:\nret\n",
            nops(9),
            nops(40),
            nops(140)
        );
        same_ok(&asm, "stacked padding");
    }

    #[test]
    fn padding_shrinks_to_zero_then_grows() {
        // 5-byte jmp + 14 nops = 19 -> pad 13; the optimistic shrink to 2
        // bytes gives 16 -> pad 0; the far target forces rel32 again -> 13.
        let asm = format!(
            ".text\nf:\njmp .Lfar\n{}.p2align 4\n.Lh:\n{}.Lfar:\nret\n",
            nops(14),
            nops(140)
        );
        same_ok(&asm, "shrink to zero then grow");
    }

    #[test]
    fn labels_on_both_sides_of_padding() {
        let asm = format!(
            ".text\nf:\njmp .Lfar\n{}.Lbefore:\n.p2align 4\n.Lafter:\n{}jne .Lbefore\njne .Lafter\n\
             .long .Lafter-.Lbefore\n.uleb128 .Lafter-.Lbefore\n{}.Lfar:\nret\n",
            nops(3),
            nops(100),
            nops(150)
        );
        same_ok(&asm, "labels on both sides");
    }

    #[test]
    fn org_between_growing_jump_and_back_edge() {
        let asm = format!(
            ".text\nf:\n.Lbase:\njmp .Lfar\n.Lb:\nnop\n.org .Lbase+20\n{}jne .Lb\n{}.Lfar:\nret\n",
            nops(110),
            nops(130)
        );
        same_ok(&asm, "org");
    }

    #[test]
    fn max_skip_alignment_flips() {
        let asm = format!(
            ".text\nf:\njmp .Lfar\n.Lb:\n{}.p2align 4,,10\n{}jne .Lb\n{}.p2align 5,,3\n.Lc:\n{}jmp .Lc\n.Lfar:\nret\n",
            nops(4),
            nops(114),
            nops(7),
            nops(120)
        );
        same_ok(&asm, "max-skip");
    }

    #[test]
    fn branches_with_addends_rel8_and_rel32() {
        let asm = format!(
            ".text\nf:\n.Lt:\nnop\nnop\nnop\njmp .Lt+2\njne .Lt+1\njmp .Lfar+1\njne .Lfar+3\n{}\
             jmp .Lnear+1\n.Lnear:\nnop\nnop\njmp ext+4\njne ext\n{}.Lfar:\nret\nnop\nnop\nnop\njmp .Lt+2\n",
            nops(60),
            nops(130)
        );
        same_ok(&asm, "addends");
    }

    #[test]
    fn numeric_labels() {
        let asm = format!(
            ".text\nf:\n1:\n{}jne 1b\njmp 1f\n{}1:\n.p2align 4\n2:\n{}jne 2b\njmp 2f\n{}2:\nret\n",
            nops(20),
            nops(126),
            nops(100),
            nops(3)
        );
        same_ok(&asm, "numeric labels");
    }

    // ---- randomized programs -------------------------------------------

    struct Rng(u64);

    impl Rng {
        /// xorshift64*: deterministic, so a failing seed reproduces.
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
            xs[self.below(xs.len() as u64) as usize]
        }
    }

    /// A random program over the constructs whose sizes the batched edits
    /// move: relaxable branches (conditional/unconditional, forward/back,
    /// named/numeric, with addends), alignment in every form (stacked,
    /// max-skip, fill, labels on either side), `.org`, deferred `.skip`,
    /// label differences in data, and external branches.
    fn program(rng: &mut Rng) -> String {
        const JCC: &[&str] = &["jmp", "jne", "je", "jl", "jg", "jb", "jae"];
        let labels = 4 + rng.below(12);
        let mut defined = vec![false; labels as usize];
        // (Every numeric label is defined in front too: a backward
        // reference that finds none is an error.)
        let mut asm = String::from(".text\nf:\n1:\n2:\n3:\n");
        let mut aux = 0u32;
        for _ in 0..10 + rng.below(50) {
            match rng.below(16) {
                0..=2 => {
                    let n = match rng.below(4) {
                        0 => rng.below(8),
                        1 => 100 + rng.below(40),
                        _ => rng.below(64),
                    };
                    asm.push_str(&nops(n as usize));
                }
                3 | 4 => {
                    let l = rng.below(labels) as usize;
                    if !defined[l] {
                        defined[l] = true;
                        let _ = writeln!(asm, ".L{l}:");
                    }
                }
                5..=7 => {
                    let l = rng.below(labels);
                    let add = if rng.below(6) == 0 {
                        format!("+{}", 1 + rng.below(3))
                    } else {
                        String::new()
                    };
                    let _ = writeln!(asm, "{} .L{l}{add}", rng.pick(JCC));
                }
                8 => {
                    let _ = match rng.below(5) {
                        0 => writeln!(asm, ".p2align {}", 1 + rng.below(5)),
                        1 => writeln!(asm, ".p2align {},,{}", 2 + rng.below(4), rng.below(16)),
                        2 => writeln!(asm, ".balign {}", 1u32 << (1 + rng.below(5))),
                        3 => writeln!(asm, ".p2align {},0xcc", 1 + rng.below(4)),
                        _ => writeln!(asm, ".p2align 3\n.p2align 4,,{}\n.balign 2", rng.below(12)),
                    };
                }
                9 => {
                    let _ = writeln!(
                        asm,
                        ".LA{aux}:\n.p2align {}\n.LB{aux}:\n.long .LB{aux}-.LA{aux}",
                        2 + rng.below(4)
                    );
                    aux += 1;
                }
                10 => {
                    let d = 1 + rng.below(3);
                    let _ = match rng.below(3) {
                        0 => writeln!(asm, "{d}:"),
                        1 => writeln!(asm, "{} {d}b", rng.pick(JCC)),
                        _ => writeln!(asm, "{} {d}f", rng.pick(JCC)),
                    };
                }
                11 => {
                    // A deferred `.skip` whose size follows relaxation (it
                    // can shrink to zero and grow again).
                    let _ = writeln!(
                        asm,
                        ".LS{aux}:\n{}{} .L{}\n.LE{aux}:\n.skip .LE{aux}-.LS{aux}",
                        nops(rng.below(4) as usize),
                        rng.pick(JCC),
                        rng.below(labels)
                    );
                    aux += 1;
                }
                12 => {
                    let _ = writeln!(
                        asm,
                        ".LO{aux}:\n{} .L{}\n.org .LO{aux}+{}",
                        rng.pick(JCC),
                        rng.below(labels),
                        6 + rng.below(20)
                    );
                    aux += 1;
                }
                13 => {
                    let (a, b) = (rng.below(labels), rng.below(labels));
                    let _ = if rng.below(2) == 0 {
                        writeln!(asm, ".long .L{a}-.L{b}")
                    } else {
                        writeln!(asm, ".uleb128 .L{a}-.L{b}")
                    };
                }
                14 => {
                    let _ = writeln!(
                        asm,
                        "{} ext{}{}",
                        rng.pick(&["call", "jmp", "jne"]),
                        rng.below(3),
                        rng.pick(&["", "+4"])
                    );
                }
                _ => {
                    let _ = writeln!(asm, ".skip {}", rng.below(40));
                }
            }
        }
        // Every referenced label exists: an undefined named label would
        // become an external symbol and stop being a relaxation target.
        for (l, d) in defined.iter().enumerate() {
            if !d {
                let _ = writeln!(asm, "{}.L{l}:", nops(rng.below(3) as usize));
            }
        }
        asm.push_str("1:\n2:\n3:\nret\n");
        asm
    }

    /// Functions whose first branch sits at the edge of rel8 reach, so that
    /// relaxation needs one pass after another and each pass changes the
    /// section a little further back: the shape in which a sweep that
    /// starts at the previous pass's first change could go wrong. Around
    /// them, what such a sweep may not skip: a branch with an addend whose
    /// label is at the far end, an `.org`, tight-loop markers, alignment
    /// with a maximum skip.
    fn cascade(rng: &mut Rng) -> String {
        let functions = 24 + rng.below(40) as usize;
        let mut s = String::from(".text\n");
        if rng.below(3) == 0 {
            // Reaches a label near the far end through a negative addend.
            let back = 4 + rng.below(120);
            let _ = writeln!(s, "jmp .Lend - {back}\njne .Lend - {back}");
        }
        for f in 0..functions {
            let _ = writeln!(
                s,
                "{}\nf{f}:",
                rng.pick(&[".p2align 4", ".p2align 4,,10", ".p2align 3"])
            );
            // 127 is the last forward displacement a short branch spans.
            let (head, tail) = (60 + rng.below(8) as usize, 56 + rng.below(18) as usize);
            let _ = writeln!(s, "{} .Lf{f}_far", rng.pick(&["jne", "jmp", "je"]));
            s.push_str(&nops(head));
            match rng.below(6) {
                0 => s.push_str(".p2align 3\n"),
                1 => s.push_str(".p2align 4,,7\n"),
                2 => {
                    // A loop the tight-loop marker may or may not accept.
                    let body = 8 + rng.below(60) as usize;
                    let _ = writeln!(
                        s,
                        ".lccc_tight_loop .Lh{f}\n.Lh{f}:\n{}jne .Lh{f}",
                        nops(body)
                    );
                }
                3 => {
                    let _ = writeln!(s, ".Lo{f}:\nnop\n.org .Lo{f} + {}", 2 + rng.below(30));
                }
                _ => {}
            }
            s.push_str(&nops(tail));
            let _ = writeln!(s, ".Lf{f}_far:");
            if rng.below(4) == 0 {
                let _ = writeln!(s, "jne f{f}");
            }
            if rng.below(8) == 0 {
                let _ = writeln!(s, "jmp .Lf{f}_far + {}", rng.below(3));
            }
            s.push_str("ret\n");
        }
        s.push_str(".p2align 6\n.Lend:\nret\n");
        s
    }

    /// The shortened relaxation sweeps and the alignment fast path against
    /// whole sweeps (the sequential reference takes those), on sections
    /// that need many passes.
    #[test]
    fn relaxation_cascades_match_whole_sweeps() {
        let mut ok = 0usize;
        for seed in 1..=80u64 {
            let mut rng = Rng(seed.wrapping_mul(0xd6e8_feb8_6659_fd93) | 1);
            let asm = cascade(&mut rng);
            if same(&asm, false, &format!("cascade seed {seed}")).is_ok() {
                ok += 1;
            }
        }
        assert!(ok >= 60, "only {ok}/80 cascades assembled");
    }

    #[test]
    fn random_programs_match_sequential_edits() {
        let (mut ok, mut total) = (0usize, 0usize);
        let fallbacks_before = PAD_QUEUE_FALLBACKS.get();
        for seed in 1..=300u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            let asm = program(&mut rng);
            for arch32 in [false, true] {
                total += 1;
                if same(&asm, arch32, &format!("random program seed {seed}")).is_ok() {
                    ok += 1;
                }
            }
        }
        // The comparison must mostly be between objects, not diagnostics,
        // and the forced mode must actually have driven the fallback.
        assert!(
            ok * 10 >= total * 8,
            "only {ok}/{total} random programs assembled"
        );
        let fallbacks = PAD_QUEUE_FALLBACKS.get() - fallbacks_before;
        assert!(
            fallbacks >= total,
            "only {fallbacks} queue fallbacks over {total} programs"
        );
    }

    /// The kernel's ALTERNATIVE and ALTERNATIVE_2: padding sized from label
    /// differences that span other such padding and relaxable branches, in
    /// two sections written in turns, on numeric labels defined over and
    /// over. Between them the things a sizing sweep has to keep apart:
    /// several gaps at one offset, a gap that shrinks again, alignment.
    fn alternatives(rng: &mut Rng) -> String {
        const OLD: &[&str] = &["nop", "call ext", "jmp .Lout", "jne .Lout", "ret", ""];
        const NEW: &[&str] = &[
            "lfence\ncall ext",
            "jmp .Lout",
            "nop\nnop\nnop\nnop\nnop\nnop\nnop",
            "jne .Lout\njmp .Lout",
            "",
            "ud2",
        ];
        const PAD: &str = ".skip -(((144f-143f)-(141b-140b)) > 0) * ((144f-143f)-(141b-140b)),0x90";
        let mut s = String::from(".text\nf:\n");
        for _ in 0..4 + rng.below(40) {
            match rng.below(8) {
                0 => s.push_str(&nops(rng.below(70) as usize)),
                1 => {
                    let _ = writeln!(s, ".p2align {}", 1 + rng.below(4));
                }
                2 => {
                    // Two gaps at one offset, the second sized from the
                    // first; and one that follows a branch's size.
                    let _ = writeln!(
                        s,
                        "1:\n{} .Lout\n2:\n.skip 2b - 1b\n3:\n.skip (3b - 2b) * 2, 0xcc\n.skip 3b - 2b",
                        rng.pick(&["jmp", "jne"])
                    );
                }
                3..=5 => {
                    // ALTERNATIVE old, new.
                    let _ = writeln!(
                        s,
                        "140:\n{}\n141:\n{PAD}\n142:\n.pushsection .altinstr_replacement,\"ax\"\n143:\n{}\n144:\n.popsection",
                        rng.pick(OLD),
                        rng.pick(NEW)
                    );
                }
                _ => {
                    // ALTERNATIVE_2 old, new1, new2: the outer padding
                    // measures the inner one.
                    let _ = writeln!(
                        s,
                        "140:\n740:\n{}\n741:\n.skip -(((744f-743f)-(741b-740b)) > 0) * ((744f-743f)-(741b-740b)),0x90\n742:\n\
                         .pushsection .altinstr_replacement,\"ax\"\n743:\n{}\n744:\n.popsection\n141:\n{PAD}\n142:\n\
                         .pushsection .altinstr_replacement,\"ax\"\n143:\n{}\n144:\n.popsection",
                        rng.pick(OLD),
                        rng.pick(NEW),
                        rng.pick(NEW)
                    );
                }
            }
        }
        s.push_str(&nops(rng.below(200) as usize));
        s.push_str(".Lout:\nret\n");
        s
    }

    /// One sizing sweep that queues its resizes against one that writes
    /// each on the spot.
    #[test]
    fn deferred_skips_sized_in_one_sweep_match_sequential_edits() {
        let mut ok = 0usize;
        for seed in 1..=200u64 {
            let mut rng = Rng(seed.wrapping_mul(0xa076_1d64_78bd_642f) | 1);
            let asm = alternatives(&mut rng);
            for arch32 in [false, true] {
                if same(&asm, arch32, &format!("alternatives seed {seed}")).is_ok() {
                    ok += 1;
                }
            }
        }
        assert!(ok >= 360, "only {ok}/400 alternative programs assembled");
    }
}

#[cfg(test)]
mod rel_addend_tests {
    use super::fold_rel_addends;
    use crate::backend::elf::{ObjReloc, ObjSection};

    fn section(data: Vec<u8>, relocs: Vec<ObjReloc>) -> ObjSection {
        ObjSection {
            name: ".debug_line".into(),
            sh_type: 1,
            sh_flags: 0,
            data,
            sh_size: None,
            sh_addralign: 1,
            sh_entsize: 0,
            relocs,
            comdat_group: None,
        }
    }

    fn reloc(offset: u64, addend: i64) -> ObjReloc {
        ObjReloc {
            offset,
            reloc_type: 1,
            symbol_name: ".text".into(),
            addend,
        }
    }

    /// i386 REL: the addend lives in the field. `DW_LNE_set_address` to a
    /// `.loc` 0xa bytes into `.text` must read `.text + 0xa`, not `.text`.
    #[test]
    fn addends_move_into_their_fields() {
        let mut sec = section(
            vec![0xaa, 0, 0, 0, 0, 0xbb, 0, 0, 0, 0],
            vec![reloc(1, 0xa), reloc(5, 0)],
        );
        fold_rel_addends(&mut sec).unwrap();
        assert_eq!(sec.data, [0xaa, 0x0a, 0, 0, 0, 0xbb, 0, 0, 0, 0]);
        assert!(sec.relocs.iter().all(|r| r.addend == 0));
    }

    #[test]
    fn out_of_range_fields_and_addends_are_errors() {
        assert!(fold_rel_addends(&mut section(vec![0; 6], vec![reloc(3, 1)])).is_err());
        assert!(fold_rel_addends(&mut section(vec![0; 4], vec![reloc(0, 1 << 33)])).is_err());
    }
}
