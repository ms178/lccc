//! x86-64 instruction encoder.
//!
//! Encodes parsed x86-64 instructions into machine code bytes.
//! Handles REX prefixes, ModR/M, SIB, and displacement encoding.

mod apx;
mod avx;
pub(crate) use avx::check_packed_shift_shape;
mod core;

pub(crate) use self::core::{fold_index_into_base, folded_base, mem_vex_xb_bits};
mod gp_integer;
pub(crate) mod learned;
mod learned_rows;
pub(crate) mod operand_class;
pub(crate) mod optimize;
mod promoted;
mod registers;
mod sse;
mod sse34;
pub(crate) use sse34::check_sse34_operands;
mod system;
pub(crate) mod table;
mod vector_widths;
mod x87_misc;
mod xop;

pub(crate) use gp_integer::{
    addr_hint_is32, check_monitor_family, has_reg_operand, implied_address, is_explicit_string_op,
    is_size_matched_accumulator, is_star_less_target, is_string_port, port_behind_index,
    string_op_size,
};
pub(crate) use registers::*;

pub(crate) use super::parser::*;

/// Relocation entry for the linker to resolve.
#[derive(Debug, Clone)]
pub struct Relocation {
    /// Offset within the section where the relocation applies.
    pub offset: u64,
    /// Symbol name to resolve.
    pub symbol: String,
    /// Relocation type (ELF R_X86_64_* constants).
    pub reloc_type: u32,
    /// Addend for the relocation.
    pub addend: i64,
    /// Symbol-difference immediates (`addq $identity_mapped - 0b, %rsi` in
    /// relocate_kernel_64.S): the patched value is `symbol - diff_symbol +
    /// addend`. Same-section pairs resolve to a constant after layout;
    /// an external `symbol` degrades to a PC32 against it with the addend
    /// adjusted by the label position — both identical to GAS.
    pub diff_symbol: Option<String>,
}

// ELF x86-64 relocation types (standard constants; not all emitted by assembler yet)
// ELF standard constant, defined for reference/future use.
pub const R_X86_64_NONE: u32 = 0;
pub const R_X86_64_64: u32 = 1;
pub const R_X86_64_PC32: u32 = 2;
/// 64-bit PC-relative (S + A - P, 8-byte patch). GAS emits this for
/// `.quad sym - .`; the kernel's __jump_table and static_call sites rely
/// on the full-width delta (no ±2 GiB truncation like PC32).
pub const R_X86_64_PC64: u32 = 24;
// ELF standard constant, defined for reference/future use; the crate allows
// `dead_code`, so no per-item expectation is asserted (it would be unfulfilled
// in any build that reads it).
pub const R_X86_64_GOT32: u32 = 3;
pub const R_X86_64_PLT32: u32 = 4;
/// 16-bit PC-relative (S + A - P, 2-byte patch). The `data16` branch law
/// (GAS 2.47: `data16 jmp foo` = 66 e9 0000 + R_X86_64_PC16) and the
/// linker's own patch table (linker/elf.rs, same number 13) agree.
pub const R_X86_64_PC16: u32 = 13;
/// 8-bit absolute (S + A, 1-byte patch; x86-64 psABI type 14). GAS emits
/// this for the 8-bit symbol-immediate forms (`add $sym,%al` = `04 00`
/// with R_X86_64_8, `addb $sym,(%rax)` likewise).
pub const R_X86_64_8: u32 = 14;
/// 8-bit PC-relative (S + A - P, 1-byte patch; x86-64 psABI type 15) —
/// the cross-section `.byte a - b` branch-displacement class the
/// writer's `reloc_pc8` exposes numerically today.
pub const R_X86_64_PC8: u32 = 15;

/// Case-insensitive `@PLT` suffix strip. GAS matches the suffix whatever
/// its case — `call foo@plt` promotes to PLT32 and `data16 jmp foo@plt`
/// is rejected exactly like `foo@PLT` (2.47-probed) — so a lowercase
/// spelling must neither leak into the symbol name nor skip the PLT32
/// promotion.
pub(crate) fn strip_plt_suffix(label: &str) -> &str {
    if label.len() >= 4 && label[label.len() - 4..].eq_ignore_ascii_case("@plt") {
        &label[..label.len() - 4]
    } else {
        label
    }
}
pub const R_X86_64_32: u32 = 10;
pub const R_X86_64_32S: u32 = 11;
pub const R_X86_64_16: u32 = 12;
pub const R_X86_64_GOTPCREL: u32 = 9;
// Relaxable GOT-load relocations.  The linker may rewrite the instruction into
// a direct LEA when the target resolves locally; the REX_ variant records that
// the instruction has a REX prefix, so the rewrite must preserve its length.
pub const R_X86_64_GOTPCRELX: u32 = 41;
pub const R_X86_64_REX_GOTPCRELX: u32 = 42;
/// Relaxable GOT load whose instruction starts 4 bytes before the
/// displacement (REX2 `0xD5`). ELF `R_X86_64_CODE_4_GOTPCRELX`.
pub const R_X86_64_CODE_4_GOTPCRELX: u32 = 43;
/// REX2 TLS Initial-Exec. Linker looks 4 bytes before the disp32 for `0xD5`.
pub const R_X86_64_CODE_4_GOTTPOFF: u32 = 44;
/// REX2 TLSDESC. Linker looks 4 bytes before the disp32 for `0xD5`.
pub const R_X86_64_CODE_4_GOTPC32_TLSDESC: u32 = 45;
/// Relaxable GOT load whose instruction starts 6 bytes before the
/// displacement (APX EVEX `0x62` + opcode + ModRM). ELF `R_X86_64_CODE_6_GOTPCRELX`.
/// Not used for AVX-512 EVEX (those stay `R_X86_64_GOTPCREL`).
pub const R_X86_64_CODE_6_GOTPCRELX: u32 = 49;
/// APX EVEX TLS Initial-Exec. Linker looks 6 bytes before the disp32 for `0x62`.
pub const R_X86_64_CODE_6_GOTTPOFF: u32 = 50;
/// APX EVEX TLSDESC. Linker looks 6 bytes before the disp32 for `0x62`.
/// GAS 2.47 rejects `{evex} lea …@TLSDESC`; the constant is kept so the
/// encoder can classify a forced-EVEX form if one is ever accepted.
pub const R_X86_64_CODE_6_GOTPC32_TLSDESC: u32 = 51;
/// GOT-relative TLS descriptor load (`lea sym@TLSDESC(%rip), %reg`).
pub const R_X86_64_GOTPC32_TLSDESC: u32 = 34;
/// TLS descriptor CALL marker: `call *sym@tlscall(%reg)` emits the plain
/// register-indirect FF /2 with NO displacement and this relocation on the
/// instruction's first byte (GAS 2.47 byte-probed: `call *x@tlscall(%rax)`
/// = ff 10 + TLSDESC_CALL; `(%eax)` = 67 ff 10).
pub const R_X86_64_TLSDESC_CALL: u32 = 35;
pub const R_X86_64_TPOFF32: u32 = 23;
pub const R_X86_64_GOTTPOFF: u32 = 22;
#[expect(dead_code)] // ELF standard constant, defined for reference/future use
pub const R_X86_64_TPOFF64: u32 = 18;
/// Operator-emitted TLS general-dynamic / local-dynamic GOT-base classes
/// (`@TLSGD` / `@TLSLD` / `@DTPOFF`). No encoder arm produces them yet,
/// but the GOT-base symbol classifier (X86_64Arch::needs_got_base_symbol)
/// is written at the ABI-type level so a future emitter inherits correct
/// GAS symbol-table parity for free.
pub const R_X86_64_TLSGD: u32 = 19;
pub const R_X86_64_TLSLD: u32 = 20;
pub const R_X86_64_DTPOFF32: u32 = 21;
/// CODE_5 (VEX3-EVEX hybrid `0x62`+F2, R_X86_64_CODE_5_*) relaxable-GOT
/// family. Same status as CODE_6 before its emitter existed: the symbol
/// classifier and the linker's type table must know the class before the
/// first encoder arm does.
pub const R_X86_64_CODE_5_GOTPCRELX: u32 = 46;
pub const R_X86_64_CODE_5_GOTTPOFF: u32 = 47;
pub const R_X86_64_CODE_5_GOTPC32_TLSDESC: u32 = 48;
// Internal-only: 8-bit PC-relative relocation for jrcxz/loop (never emitted to ELF)
pub const R_X86_64_PC8_INTERNAL: u32 = 0x8000_0001;

/// The precise ModR/M+SIB+displacement span emitted by the shared vector
/// core. An i686 caller can substitute its address-mode-specific encoding
/// without parsing an arbitrary opcode stream or guessing where the ModR/M
/// byte is. EVEX disp8*N is an instruction-specific part of that contract.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MemoryEmission {
    pub start: usize,
    pub end: usize,
    pub disp8_scale: u32,
}

/// Instruction encoding context.
pub struct InstructionEncoder {
    /// Output bytes.
    pub bytes: Vec<u8>,
    /// Relocations generated during encoding.
    pub relocations: Vec<Relocation>,
    /// Current offset within the section.
    pub offset: u64,
    /// The i686 delegation boundary requests one address emission record;
    /// ordinary x86-64 instructions never capture an unnecessary trace.
    pub(crate) track_memory_emission: bool,
    pub(crate) memory_emission: Option<MemoryEmission>,
    /// APX `{nf}`: emit EVEX.NF (no EFLAGS update).
    apx_nf: bool,
    /// GAS `.s` mnemonic suffix: for REGISTER-REGISTER direction-bit
    /// moves (`movl.s %eax,%ebx`, `vmovdqa32.s %xmm29,%xmm30`, 3-operand
    /// `vmovss.s %xmm28,%xmm29,%xmm30`) select the STORE-direction
    /// opcode with the source in ModRM.reg — the alternate encoding of
    /// the same instruction (GAS 2.47 byte-probed: `movl.s` → 8b d8,
    /// `vmovapd.s` → opcode 29 with swapped reg/rm, `vmovss.s` 3-op → 11).
    /// Memory forms ignore it (the direction is fixed by which side is
    /// memory), and every non-direction instruction ignores it too.
    s_flip: bool,
    /// The `data16` prefix word (x86-64): the central 0x66 splice prepends
    /// the prefix byte to the encoded body. On direct near branches the
    /// byte is architecturally DEAD in 64-bit mode (Intel SDM: the
    /// operand-size prefix has no effect on near branches in 64-bit mode;
    /// hardware-proven: `66 e9`/`66 e8`/`66 0f 8x` still consume a full
    /// 4-byte displacement), so the branch encoders keep the normal rel32
    /// rows and only the splice carries the request (`data16 jmp foo` =
    /// 66 e9 00000000 + R_X86_64_PLT32). GAS 2.47 truncates the field to
    /// rel16 instead — a GAS bug that desynchronises the decoder stream —
    /// and `foo@PLT` is rejected under either scheme ("4-byte relocation
    /// cannot be applied to 2-byte field", kept for accept-set parity).
    /// In 32-bit mode (i686 encoder) the same prefix IS honored: 66
    /// selects the 16-bit field there, and that encoder has its own
    /// rel16 arms.
    explicit_data16: bool,
    /// APX `{evex}`: force the map-4 EVEX encoding of a legacy insn.
    apx_evex: bool,
    /// Select a VEX/XOP row, including `{vex3}`'s forced C4 prefix.
    vex_hint: Option<VexHint>,
    /// APX `{rex2}`: force a REX2 prefix even without an EGPR.
    apx_rex2: bool,
    /// APX `{dfv=}` bitmap for CCMP/CTEST (P1.vvvv, not inverted).
    apx_dfv: u8,
    /// The RIP-relative displacement of the instruction under way, if its
    /// field carries a relocation (`settle_rip_field`).
    rip_field: Option<RipField>,
    /// The displacements of the instruction under way are 32-bit numbers
    /// without a sign (`unsigned_displacement`): a symbol in one takes
    /// `R_X86_64_32`, not the sign-extended relocation.
    pub(crate) disp32_unsigned: bool,
    /// The instruction under way was written from a row learned from GNU
    /// as (`learned`): the row said which registers and which decorations
    /// it takes, and the checks that go by the opcode have nothing to add.
    learned_row: bool,
}

/// A RIP-relative displacement field with a relocation.
///
/// `%rip` is the address of the *next* instruction, so the relocation's
/// addend has to take off every byte from the field to the end of the
/// instruction: the four of the field itself and whatever follows it (an
/// immediate, a VEX `is4` byte). How many follow is known only when the
/// instruction is complete, so it is settled there, in one place; an encoder
/// that forgets to count them cannot get the address wrong. (`vpinsrw $1,
/// sym(%rip), %xmm17, %xmm9`, `adc $-3, sym(%rip), %r9d`, `ccmpb $7,
/// sym(%rip)`, `lwpval $1, sym(%rip), %rcx` and `vpmacsdd` did: each left an
/// address off by the bytes of its immediate.)
#[derive(Clone, Copy)]
struct RipField {
    /// Index of the relocation in `InstructionEncoder::relocations`.
    reloc: usize,
    /// `bytes.len()` right behind the field.
    end: usize,
    /// Bytes behind the field the addend has been lowered by so far
    /// (`adjust_rip_reloc_addend`).
    counted: i64,
}

/// Mnemonic stems that accept `lock` (with a memory operand): the classic
/// read-modify-write set plus the bit-testers and the atomic exchanges.
const LOCKABLE_STEMS: [&str; 19] = [
    "add",
    "adc",
    "sub",
    "sbb",
    "and",
    "or",
    "xor",
    "inc",
    "dec",
    "neg",
    "not",
    "btc",
    "btr",
    "bts",
    "cmpxchg",
    "cmpxchg8b",
    "cmpxchg16b",
    "xadd",
    "xchg",
];

/// Scalar BMI instructions use VEX despite lacking the `v` mnemonic prefix.
pub(crate) fn is_bmi_vex_mnemonic(stem: &str) -> bool {
    let base = stem
        .strip_suffix('l')
        .or_else(|| stem.strip_suffix('q'))
        .unwrap_or(stem);
    matches!(
        base,
        "andn"
            | "blsi"
            | "blsr"
            | "blsmsk"
            | "bextr"
            | "bzhi"
            | "pdep"
            | "pext"
            | "mulx"
            | "shlx"
            | "shrx"
            | "sarx"
            | "rorx"
    )
}

/// A `{vex*}` request must produce an actual VEX (C4/C5) or XOP (8F,
/// map >= 8) instruction. A leading 8F with map < 8 is the legacy POP
/// opcode, not XOP; checking the emitted prefix instead of a `v*` name
/// list also covers legacy VMX mnemonics and future opcode table additions.
/// 0x67 and segment overrides are the only legacy prefixes legal here.
pub(crate) fn is_vex_xop_encoding(bytes: &[u8]) -> bool {
    let mut i = 0;
    while bytes
        .get(i)
        .is_some_and(|b| matches!(*b, 0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65 | 0x67))
    {
        i += 1;
    }
    match bytes.get(i).copied() {
        Some(0xC5) => bytes.len() >= i + 3,
        Some(0xC4) => bytes.len() >= i + 4,
        Some(0x8F) => bytes.len() >= i + 4 && bytes[i + 1] & 0x1f >= 8,
        _ => false,
    }
}

/// Mnemonic stem for prefix validation: a trailing size letter and any `.s`
/// length suffix are stripped (`movb` -> `mov`, `addl.s` -> `add`).
/// Full-stem match wins so `sbb` never mis-strips to `sb`; anything else
/// passes through for the error message (`nop` stays `nop`).
fn prefix_stem(mnemonic: &str) -> String {
    let m = mnemonic.strip_suffix(".s").unwrap_or(mnemonic);
    if m == "mov" || LOCKABLE_STEMS.contains(&m) {
        return m.to_string();
    }
    if let Some(base) = m.strip_suffix(['b', 'w', 'l', 'q']) {
        if base == "mov" || LOCKABLE_STEMS.contains(&base) {
            return base.to_string();
        }
    }
    m.to_string()
}

/// The instructions a repeat prefix stands in front of, without their size
/// suffix: the string instructions and their `s`-first aliases.
const REPEATED_STEMS: [&str; 12] = [
    "cmps", "ins", "lods", "movs", "outs", "scas", "scmp", "slod", "smov", "ssca", "ssto", "stos",
];

/// The VIA PadLock instructions: `F3` is part of their encoding, and `rep`
/// in front of one says nothing more.
const PADLOCK: [&str; 15] = [
    "montmul",
    "montmul2",
    "xcryptcbc",
    "xcryptcfb",
    "xcryptctr",
    "xcryptecb",
    "xcryptofb",
    "xmodexp",
    "xrng2",
    "xsha1",
    "xsha256",
    "xsha384",
    "xsha512",
    "xstore",
    "xstorerng",
];

/// Whether the repeat prefix `word` (`rep`, `repe`, `repz`, `repne`,
/// `repnz`) in front of `instr` is a byte of its own.
///
/// GNU as takes a repeat prefix in front of a string instruction, of
/// `bsf`/`bsr` (`rep bsf` is how `tzcnt` is written for an assembler that
/// does not know it), of `ret` (`rep ret`) and of `nop` (`rep nop` is
/// `pause`), and refuses it in front of everything else: "invalid
/// instruction `add' after `rep'". The byte was written in front of any
/// instruction -- `rep vaddps` was `F3` and a VEX prefix, which no
/// processor decodes, and `rep xcryptecb` had the `F3` twice.
pub(crate) fn repeat_prefix(word: &str, instr: &Instruction) -> Result<bool, String> {
    let lower = instr.mnemonic.to_ascii_lowercase();
    let name = lower.as_str();
    if PADLOCK.contains(&name) {
        return if matches!(word, "repne" | "repnz") {
            Err(format!("invalid instruction `{name}' after `{word}'"))
        } else {
            Ok(false)
        };
    }
    let stem = name.strip_suffix(['b', 'w', 'l', 'q']).unwrap_or(name);
    let repeated = |name: &str| REPEATED_STEMS.contains(&name);
    // `movsd` and `cmpsd` are string instructions unless an operand is a
    // vector register.
    let vector = instr
        .operands
        .iter()
        .any(|op| matches!(op, Operand::Register(reg) if vec_reg_id(&reg.name).is_some()));
    let string = repeated(name)
        || repeated(stem)
        || (!vector && name.strip_suffix('d').is_some_and(repeated));
    if string
        || matches!(stem, "bsf" | "bsr" | "ret")
        || matches!(name, "bsf" | "bsr" | "ret")
        || (name == "nop" && instr.operands.is_empty())
    {
        Ok(true)
    } else {
        Err(format!("invalid instruction `{stem}' after `{word}'"))
    }
}

/// Hold `lock` and the HLE hints against the instruction they stand in
/// front of, as GNU as 2.47 does.
///
/// `lock` demands a lockable instruction with a memory operand; the HLE
/// hints demand `lock` alongside, except `xchg` (implicitly locked) and
/// `xrelease` on a `mov` store. The `lock` check comes first.
pub(crate) fn check_lock_prefixes(
    instr: &Instruction,
    has_lock: bool,
    has_xacquire: bool,
    has_xrelease: bool,
) -> Result<(), String> {
    if !(has_lock || has_xacquire || has_xrelease) {
        return Ok(());
    }
    let lower = instr.mnemonic.to_ascii_lowercase();
    let stem = prefix_stem(&lower);
    // A bare symbol is memory too, at its absolute address
    // (`normalize_bare_label`).  The x86-64 encoder has spelled it out as
    // such by now; the IA-32 one comes here first, and `lock incl counter`
    // -- the commonest way to count something in 32-bit assembly -- was
    // refused there as not lockable.
    let is_mem = |op: &Operand| match op {
        Operand::Memory(_) => true,
        Operand::Label(symbol) => !symbol.starts_with('{'),
        _ => false,
    };
    let has_mem = instr.operands.iter().any(is_mem);
    let lockable = (stem == "xchg" || LOCKABLE_STEMS.contains(&stem.as_str())) && has_mem;
    if has_lock && !lockable {
        return Err("expecting lockable instruction after `lock'".to_string());
    }
    if has_xacquire {
        if stem == "mov" {
            return Err("instruction `mov' after `xacquire' not allowed".to_string());
        } else if stem == "xchg" && !has_mem {
            return Err("invalid instruction `xchg' after `xacquire'".to_string());
        } else if stem != "xchg" && !lockable {
            return Err(format!("invalid instruction `{stem}' after `xacquire'"));
        } else if !has_lock && stem != "xchg" {
            return Err("missing `lock' with `xacquire'".to_string());
        }
    }
    if has_xrelease {
        if stem == "mov" {
            let mem_dst = instr.operands.last().is_some_and(is_mem);
            if !mem_dst {
                return Err(
                    "memory destination needed for instruction `mov' after `xrelease'".to_string(),
                );
            }
        } else if stem == "xchg" && !has_mem {
            return Err("invalid instruction `xchg' after `xrelease'".to_string());
        } else if stem != "xchg" && !lockable {
            return Err(format!("invalid instruction `{stem}' after `xrelease'"));
        } else if !has_lock && stem != "xchg" {
            return Err("missing `lock' with `xrelease'".to_string());
        }
    }
    Ok(())
}

/// The byte of a prefix word that is a statement of its own, in 64-bit
/// code. GNU as has no `es`, `ss`, `addr16` or `data32` word there.
pub(crate) fn lone_prefix_byte(word: &str) -> Result<u8, String> {
    Ok(match word {
        "lock" => 0xF0,
        "repne" | "repnz" | "xacquire" => 0xF2,
        "rep" | "repe" | "repz" | "xrelease" => 0xF3,
        "cs" => 0x2E,
        "ds" | "notrack" => 0x3E,
        "fs" => 0x64,
        "gs" => 0x65,
        "data16" => 0x66,
        "addr32" => 0x67,
        "es" | "ss" | "addr16" | "data32" => {
            return Err(format!("`{word}' is not supported in 64-bit mode"));
        }
        _ => rex_prefix_word(word).ok_or_else(|| format!("no such instruction: `{word}'"))?,
    })
}

/// The byte the opcode of `body` begins with, behind the legacy prefixes:
/// a REX2 (`D5`), VEX (`C4`, `C5`), EVEX (`62`) or XOP (`8F`) prefix, a REX
/// prefix, or the opcode itself. With the byte behind it.
pub(crate) fn opcode_start(body: &[u8]) -> Option<(u8, Option<u8>)> {
    let at = body.iter().position(|byte| {
        !matches!(
            byte,
            0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65 | 0x66 | 0x67 | 0x9B | 0xF0 | 0xF2 | 0xF3
        )
    })?;
    Some((body[at], body.get(at + 1).copied()))
}

/// Whether GNU as refuses the operand-size prefix word in front of `instr`
/// whatever its encoding ("data size prefix invalid with"): an instruction
/// on `%mm`, vector, mask or bound registers, or a PadLock one.
pub(crate) fn takes_no_data_size_prefix(instr: &Instruction) -> bool {
    PADLOCK.contains(&instr.mnemonic.to_ascii_lowercase().as_str())
        || operand_class::names_simd_register(&instr.operands)
}

/// Whether `body` is an instruction behind a VEX, EVEX or XOP prefix. In
/// 32-bit code `C4`, `C5` and `62` with a memory operand are `les`, `lds`
/// and `bound`; `8F` with a map below 8 is `pop`.
pub(crate) fn has_vector_prefix(body: &[u8], long: bool) -> bool {
    match opcode_start(body) {
        Some((0xC4 | 0xC5 | 0x62, next)) => long || next.is_some_and(|byte| byte >= 0xC0),
        Some((0x8F, Some(next))) => next & 0x1F >= 8,
        _ => false,
    }
}

/// True when the mnemonic takes a bare label as a branch target (`jmp
/// foo`, `call foo@PLT`, `loop 1b`). Those labels must survive
/// [`normalize_bare_label`] untouched; every other mnemonic treats a
/// bare label in operand position as a memory reference. (`*`-indirect
/// forms are `Operand::Indirect`, never bare labels, so they are
/// unaffected either way.)
pub(crate) fn mnemonic_takes_label(mnemonic: &str) -> bool {
    // GAS mnemonics are case-insensitive (`CALL foo` == `call foo`); the
    // kernel's assembly uses both spellings.  Normalize before matching or
    // `CALL`/`JMP` lose their label classification and the bare label
    // falls through to the generic-expression path.
    let m = mnemonic
        .strip_suffix(".s")
        .unwrap_or(mnemonic)
        .to_ascii_lowercase();
    m == "xbegin"
        || m.starts_with('j') // jmp/jcc/jecxz/jrcxz/jcxz (all branches)
        || m.starts_with("loop") // loop/loope/loopne/loopz/loopnz
        || m.starts_with("call") // call/callq
        || m.starts_with("lcall")
        || m.starts_with("ljmp")
}

/// Displacement for a bare label in memory position: `foo` -> Symbol,
/// `foo@GOTPCREL` -> SymbolMod, `foo+8`/`foo-8` -> SymbolPlusOffset,
/// `a-b` (both label-like) -> SymbolDiff. Anything else stays a Symbol
/// (a bogus name fails loudly at link time).
fn label_to_disp(s: &str) -> Displacement {
    if let Some(at) = s.find('@') {
        // `sym@MOD+N` / `sym@MOD-N`: the addend belongs to the relocation, not
        // to the symbol name — splitting it here the way GNU as does keeps a
        // TLS/GOT relocation from degrading into an absolute one.
        //
        // ONLY a KNOWN modifier may take the addend. A versioned symbol
        // (`sym@VER+8`) keeps its `@` in the NAME, so an unknown modifier
        // falls through and the ordinary `symbol+offset` split below handles
        // the addend (`sym@VER` as the symbol). Splitting blindly would emit a
        // relocation against `sym` instead of `sym@VER` — a different symbol.
        let tail = &s[at + 1..];
        if let Some(cut) = tail
            .char_indices()
            .skip(1)
            .find(|(_, c)| *c == '+' || *c == '-')
            .map(|(i, _)| i)
        {
            let modifier = &tail[..cut];
            if is_known_reloc_modifier(modifier) {
                if let Ok(addend) = crate::backend::asm_expr::parse_integer_expr(&tail[cut..]) {
                    return Displacement::SymbolModAddend(
                        s[..at].to_string(),
                        modifier.to_string(),
                        addend,
                    );
                }
            }
        }
        return Displacement::SymbolMod(s[..at].to_string(), s[at + 1..].to_string());
    }
    if let Some(i) = s
        .char_indices()
        .rev()
        .find_map(|(i, c)| ((c == '+' || c == '-') && i > 0).then_some(i))
    {
        let (lhs, rhs) = (&s[..i], &s[i + 1..]);
        if !lhs.is_empty() && !rhs.is_empty() {
            if let Ok(off) = crate::backend::asm_expr::parse_integer_expr(rhs) {
                let off = if s.as_bytes()[i] == b'-' {
                    off.wrapping_neg()
                } else {
                    off
                };
                return Displacement::SymbolPlusOffset(lhs.to_string(), off);
            }
            if s.as_bytes()[i] == b'-' && is_label_like(lhs) && is_label_like(rhs) {
                return Displacement::SymbolDiff(lhs.to_string(), rhs.to_string());
            }
        }
    }
    Displacement::Symbol(s.to_string())
}

/// Mnemonics with NO VEX encoding (EVEX is the only form). Shared by
/// the EVEX routing and the {vex} rejection gate.
fn evex_only_mnemonic(mnemonic: &str) -> bool {
    // VFPCLASS has no VEX encoding, including the AVX10.2 BF16 form and
    // X/Y/Z-pinned packed aliases; route even low-register XMM forms here.
    if avx::vfpclass_params(mnemonic).is_some() {
        return true;
    }
    // EVEX-only convert aliases need low-register routing too. Do not
    // classify the AVX VEX aliases or VCVTNEPS2BF16's explicit {vex} form as
    // EVEX-only; its ordinary/default route is handled by prefer_evex.
    if avx::vcvt_params(mnemonic)
        .is_some_and(|params| params.pinned_ll.is_some() && params.vex.is_none())
    {
        return true;
    }
    // AVX512-FP16 is EVEX-only (GAS 2.47.20260726: every ph/sh row encodes
    // through map5/map6 or map3 — no VEX spelling exists). Listed via the
    // shared suffix rule instead of 80 literal arms.
    if (mnemonic.ends_with("ph") || mnemonic.ends_with("sh"))
        && mnemonic.starts_with('v')
        && mnemonic.len() > 3
        && mnemonic[1..]
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && mnemonic != "vcvtps2ph"
    // F16C: has short VEX forms
    {
        return true;
    }
    // AVX512-FP16/BF16 converts: EVEX-only rows whose register-only forms
    // carry no zmm/k signal (GAS 2.47 has no VEX spelling for any of them).
    if matches!(
        mnemonic,
        "vcvtph2w"
            | "vcvtph2uw"
            | "vcvtdq2ph"
            | "vcvtudq2ph"
            | "vcvtps2phx"
            | "vcvtqq2ph"
            | "vcvtuqq2ph"
            | "vcvtpd2ph"
            | "vcvtph2dq"
            | "vcvtph2udq"
            | "vcvtph2pd"
            | "vcvtph2psx"
            | "vcvtph2qq"
            | "vcvtph2uqq"
            | "vcvttph2dq"
            | "vcvttph2udq"
            | "vcvttph2qq"
            | "vcvttph2uqq"
            | "vcvttph2w"
            | "vcvttph2uw"
            // AVX10.2 vminmax: EVEX-only (no VEX row; plain xmm/ymm forms
            // must route here, not fall through to the VEX table).
            | "vminmaxps"
            | "vminmaxpd"
            | "vminmaxph"
            | "vminmaxbf16"
    ) {
        return true;
    }
    matches!(
        mnemonic,
        "vpternlogd"
            | "vpternlogq"
            | "vpcmpb"
            | "vpcmpub"
            | "vpcmpw"
            | "vpcmpuw"
            | "vpcmpd"
            | "vpcmpud"
            | "vpcmpq"
            | "vpcmpuq"
            | "vpshufbitqmb"
            | "vdpbf16ps"
            | "vcvtne2ps2bf16"
            | "vpopcntb"
            | "vpopcntw"
            | "vpopcntd"
            | "vpopcntq"
            // AVX-512DQ/BW-only rows also have xmm/ymm spellings. Without
            // routing them here, low-register forms fall through to the
            // VEX table and fail, while their zmm forms assemble normally.
            // All twelve low-register shapes were independently byte-probed
            // against GAS 2.47 on x86-64 AND i686.
            | "vpabsq"
            | "vpandnd"
            | "vpandnq"
            | "vpconflictd"
            | "vpconflictq"
            | "vpmaxsq"
            | "vpmaxuq"
            | "vpminsq"
            | "vpminuq"
            | "vpmullq"
            | "vpsraq"
            | "vpsravq"
            | "vpcompressb"
            | "vpcompressw"
            | "vpcompressd"
            | "vpcompressq"
            | "vpexpandb"
            | "vpexpandw"
            | "vpexpandd"
            | "vpexpandq"
            | "vpshldw"
            | "vpshrdw"
            | "vpshldd"
            | "vpshrdd"
            | "vpshldq"
            | "vpshrdq"
            | "vpshldvw"
            | "vpshrdvw"
            | "vpshldvd"
            | "vpshrdvd"
            | "vpshldvq"
            | "vpshrdvq"
            // AVX512DQ/F scalar-control family (EVEX-only per SDM).
            | "valignd"
            | "valignq"
            | "vblendmps"
            | "vblendmpd"
            | "vpblendmd"
            | "vpblendmq"
            | "vgetexpps"
            | "vgetexppd"
            | "vgetexpss"
            | "vgetexpsd"
            | "vplzcntd"
            | "vplzcntq"
            | "vpmultishiftqb"
            | "vprolvd"
            | "vprolvq"
            | "vprorvd"
            | "vprorvq"
            | "vgetmantps"
            | "vgetmantpd"
            | "vgetmantss"
            | "vgetmantsd"
            | "vfixupimmps"
            | "vfixupimmpd"
            | "vfixupimmss"
            | "vfixupimmsd"
            | "vrangeps"
            | "vrangepd"
            | "vrangess"
            | "vrangesd"
            | "vreduceps"
            | "vreducepd"
            | "vreducess"
            | "vreducesd"
            | "vrndscaleps"
            | "vrndscalepd"
            | "vrndscaless"
            | "vrndscalesd"
            | "vscalefps"
            | "vscalefpd"
            | "vscalefss"
            | "vscalefsd"
            // AVX512F reciprocal/sqrt-14 + expand/compress (EVEX-only).
            | "vrcp14ps"
            | "vrcp14pd"
            | "vrsqrt14ps"
            | "vrsqrt14pd"
            | "vexpandps"
            | "vexpandpd"
            | "vcompressps"
            | "vcompresspd"
            // AVX512F/DQ/BW vptestm* + vpmov* (EVEX-only).
            | "vptestmd"
            | "vptestmq"
            | "vptestnmd"
            | "vptestnmq"
            | "vptestmb"
            | "vptestmw"
            | "vptestnmb"
            | "vptestnmw"
            // AVX512F 3src+imm shuffles + vdbpsadbw (EVEX-only).
            | "vshuff32x4"
            | "vshuff64x2"
            | "vshufi32x4"
            | "vshufi64x2"
            | "vdbpsadbw"
            // Variable vpermq/vpermpd EVEX forms + AVX512BW blends/
            // shifts + EVEX dup forms (EVEX-only spellings).
            | "vpblendmb"
            | "vpblendmw"
            | "vpsllvw"
            | "vpsrlvw"
            | "vpsravw"
            | "vbroadcasti32x2"
            | "vbroadcastf32x2"
            // Unsigned packed converts (EVEX-only per SDM+GAS 2.47).
            | "vcvtps2uqq"
            | "vcvttps2uqq"
            | "vcvtpd2uqq"
            | "vcvttpd2uqq"
            | "vcvtps2udq"
            | "vcvttps2udq"
            | "vcvtpd2udq"
            | "vcvttpd2udq"
            | "vcvtudq2ps"
            | "vcvtuqq2ps"
            | "vcvtudq2pd"
            | "vcvtuqq2pd"
            | "vpermi2d"
            | "vpermt2d"
            | "vpermi2q"
            | "vpermt2q"
            | "vpermi2ps"
            | "vpermt2ps"
            | "vpermi2pd"
            | "vpermt2pd"
            | "vpermi2b"
            | "vpermt2b"
            | "vpermi2w"
            | "vpermt2w"
            | "vpermb"
            | "vpermw"
            | "vprold"
            | "vprord"
            | "vprolq"
            | "vprorq"
            | "vpmovusdb"
            | "vpmovdb"
            | "vpmovdw"
            | "vpmovwb"
            | "vpmovusdw"
            | "vpmovusqb"
            | "vpmovusqw"
            | "vpmovsqb"
            | "vpmovsqw"
            | "vpmovqb"
            | "vpmovqw"
            | "vpmovqd"
            | "vpmovsdb"
            | "vpmovswb"
            | "vpmovuswb"
            | "vpmovsdw"
            | "vpmovsqd"
            | "vpmovusqd"
            | "vinserti32x4"
            | "vinserti64x2"
            | "vinserti32x8"
            | "vinserti64x4"
            | "vinsertf32x4"
            | "vinsertf64x2"
            | "vinsertf32x8"
            | "vinsertf64x4"
            | "vextracti32x4"
            | "vextracti64x2"
            | "vextracti32x8"
            | "vextracti64x4"
            | "vextractf32x4"
            | "vextractf64x2"
            | "vextractf32x8"
            | "vextractf64x4"
            | "vbroadcasti32x4"
            | "vbroadcasti64x2"
            | "vbroadcasti32x8"
            | "vbroadcasti64x4"
            | "vbroadcastf32x4"
            | "vbroadcastf32x8"
            | "vbroadcastf64x2"
            | "vbroadcastf64x4"
            | "vmovdqu8"
            | "vmovdqu16"
            | "vmovdqu32"
            | "vmovdqu64"
            | "vmovdqa64"
            | "vmovdqa32"
            | "vcvtsd2usi"
            | "vcvtss2usi"
            | "vcvttsd2usi"
            | "vcvttss2usi"
            | "vcvtusi2sd"
            | "vcvtusi2ss"
            | "vcvtusi2sdl"
            | "vcvtusi2sdq"
            | "vcvtusi2ssl"
            | "vcvtusi2ssq"
            | "vcvtps2qq"
            | "vcvttps2qq"
            | "vcvtpd2qq"
            | "vcvttpd2qq"
            | "vcvtqq2pd"
            | "vcvtqq2ps"
    )
}

/// Whether the displacements of `instr` are 32-bit numbers without a sign
/// (GNU as's `want_disp32`): under an address-size prefix, where the
/// address is 32 bits wide, and in a `lea` into a register narrower than
/// 64 bits, which keeps no more of it. A symbol there takes `R_X86_64_32`
/// (`lea sym(%rcx), %eax`, `mov sym(%ecx), %eax`): the sign-extended
/// relocation refuses an address in the upper half of the 32 bits.
fn unsigned_displacement(instr: &Instruction) -> bool {
    let mut memory = instr.operands.iter().filter_map(Operand::memory);
    if memory.clone().any(core::mem_needs_addr32) || instr.prefixes.iter().any(|p| p == "addr32") {
        return memory.next().is_some();
    }
    let lea = matches!(
        instr.mnemonic.to_ascii_lowercase().as_str(),
        "lea" | "leaw" | "leal"
    );
    lea && matches!(instr.operands.last(), Some(Operand::Register(to)) if !is_reg64(&to.name))
}

/// The operand size of a `shld` or `shrd` without a suffix: its last
/// register's, the destination's or (shifting into memory) the source's.
fn double_shift_size(ops: &[Operand]) -> u8 {
    ops.iter()
        .rev()
        .find_map(|op| match op {
            Operand::Register(r) if r.name != "cl" => Some(infer_reg_size(&r.name)),
            _ => None,
        })
        .unwrap_or(8)
}

/// Whether `mnemonic` (lower case) has an APX form that writes no flags:
/// the instructions GNU as 2.47's table marks `NF`, with or without a
/// size suffix. `adc`, `sbb`, `rcl` and `rcr` are not among them (they
/// read the carry they would not write), nor is anything that writes no
/// flags to begin with.
fn takes_nf(mnemonic: &str) -> bool {
    const NF: [&str; 31] = [
        "add", "and", "andn", "bextr", "blsi", "blsmsk", "blsr", "bzhi", "clr", "dec", "div",
        "idiv", "imul", "imulzu", "inc", "lzcnt", "mul", "neg", "or", "popcnt", "rol", "ror",
        "sal", "sar", "shl", "shld", "shr", "shrd", "sub", "tzcnt", "xor",
    ];
    NF.iter().any(|name| {
        mnemonic
            .strip_prefix(name)
            .is_some_and(|suffix| matches!(suffix, "" | "b" | "w" | "l" | "q"))
    })
}

/// Mnemonic as GAS names it in decorator diagnostics: one size suffix
/// stripped (`addl` -> `add`, `movl` -> `mov`, `leal` -> `lea`).
/// EVEX mnemonics are never suffixed, so this is the identity there.
fn decor_stem(mnemonic: &str) -> &str {
    let m = mnemonic.strip_suffix(".s").unwrap_or(mnemonic);
    // `*blendvb` ends in a mnemonic `b` (variable-blend), not a width
    // suffix: GAS keeps it (`vblendvb`, never `vblendv`). (`movb` ends
    // in `vb` too, so match the full `blendvb`, not the tail.)
    if m.ends_with("blendvb") {
        return m;
    }
    m.strip_suffix(['b', 'w', 'l', 'q']).unwrap_or(m)
}

/// Stem printed by the `{vex*}` EVEX-only rejection. Most EVEX mnemonics
/// carry no AT&T width suffix (`vpabsq` is the full name, not `vpabs`), but
/// the unsigned GPR-to-scalar conversions use `l`/`q` to select source width
/// and GAS prints their unsuffixed mnemonic in the diagnostic.
fn vex_error_stem(mnemonic: &str) -> &str {
    match mnemonic {
        "vcvtusi2ssl" | "vcvtusi2ssq" => "vcvtusi2ss",
        "vcvtusi2sdl" | "vcvtusi2sdq" => "vcvtusi2sd",
        _ if evex_only_mnemonic(mnemonic) => mnemonic,
        _ => decor_stem(mnemonic),
    }
}

/// `vblendvb` rejection echo: register operands join with commas and
/// no spaces, exactly as GAS normalizes them (`` `vblendvb
/// %xmm14,%xmm6,%xmm2,%xmm3' ``). Anything else reports the mnemonic
/// only (memory/imm echo normalization is unverified).
fn vblendvb_echo(ops: &[Operand]) -> String {
    if !ops.is_empty() && ops.iter().all(|op| matches!(op, Operand::Register(_))) {
        let mut line = String::from("vblendvb ");
        for (i, op) in ops.iter().enumerate() {
            if i > 0 {
                line.push(',');
            }
            if let Operand::Register(r) = op {
                line.push('%');
                line.push_str(&r.name);
            }
        }
        return format!("no such instruction: `{line}'");
    }
    "no such instruction: `vblendvb'".to_string()
}

/// Moffs-shape gate: a bare absolute address outside disp32 is only
/// encodable via the accumulator-only moffs forms (A0-A3 + moffs64),
/// so `mov`-family + exactly 2 operands + an accumulator partner whose
/// width matches the suffix redirects to the moffs encoder; anything
/// else with such an address is `operand type mismatch for \`<stem>'`
/// (GAS 2.47: `movl 0x80000000,%ebx`, `addq 0x80000000,%rbx`,
/// `vmovaps 0x80000000,%xmm0` all report the stemmed form). `movabs`
/// takes the same path (its width comes from the register, like the
/// unsuffixed `mov`).
fn is_moffs_shape(mnemonic: &str, ops: &[Operand]) -> bool {
    if ops.len() != 2 {
        return false;
    }
    let acc_ok = |reg: &str| -> bool {
        if !registers::is_accum(reg) {
            return false;
        }
        let size = registers::infer_reg_size(reg);
        match mnemonic {
            "mov" | "movabs" => matches!(size, 1 | 2 | 4 | 8),
            "movb" | "movabsb" => size == 1,
            "movw" | "movabsw" => size == 2,
            "movl" | "movabsl" => size == 4,
            "movq" | "movabsq" => size == 8,
            _ => false,
        }
    };
    match (&ops[0], &ops[1]) {
        (Operand::Memory(_), Operand::Register(dst)) => acc_ok(&dst.name),
        (Operand::Register(src), Operand::Memory(_)) => acc_ok(&src.name),
        _ => false,
    }
}

/// `mov`-family width check for the moffs gate: a GPR partner whose
/// width disagrees with a `b`/`w`/`l`/`q` suffix fails before any
/// range error. Returns the GAS diagnostic, or `None` when the width
/// agrees (or is inferred: unsuffixed `mov`/`movabs`, non-GPR partner,
/// or a non-`mov` mnemonic).
fn moffs_width_error(mnemonic: &str, ops: &[Operand]) -> Option<String> {
    let (suffix, expect): (char, u8) = match mnemonic {
        "movb" => ('b', 1),
        "movw" => ('w', 2),
        "movl" => ('l', 4),
        "movq" => ('q', 8),
        _ => return None,
    };
    let mut partner: Option<&str> = None;
    for op in ops {
        if let Operand::Register(r) = op {
            if !matches!(registers::reg_class(&r.name), registers::RegClass::Gp(_)) {
                return None;
            }
            if partner.is_some() {
                return None;
            }
            partner = Some(r.name.as_str());
        }
    }
    let reg = partner?;
    if registers::infer_reg_size(reg) == expect {
        return None;
    }
    if suffix == 'b' {
        return Some(format!("`%{reg}' not allowed with `movb'"));
    }
    Some(format!(
        "incorrect register `%{reg}' used with `{suffix}' suffix"
    ))
}

/// Decorator presence on one operand (unwrapping `*`-indirect once):
/// `(masked, zeroing_without_mask, broadcast, sae_token)`.
fn op_decor(op: &Operand) -> (bool, bool, bool, Option<&str>) {
    let op = unwrap_indirect(op);
    match op {
        Operand::Register(r) => (
            r.mask.is_some(),
            r.zeroing && r.mask.is_none(),
            r.broadcast.is_some(),
            None,
        ),
        Operand::Memory(m) => (
            m.mask.is_some(),
            m.zeroing && m.mask.is_none(),
            m.broadcast.is_some(),
            None,
        ),
        Operand::Label(s) if registers::is_evex_sae_token(s) => (false, false, false, Some(s)),
        _ => (false, false, false, None),
    }
}

/// Unwrap one `*`-indirect layer (for decorator checks).
fn unwrap_indirect(op: &Operand) -> &Operand {
    match op {
        Operand::Indirect(inner) => inner.as_ref(),
        _ => op,
    }
}

/// True when the operand carries any EVEX decorator (mask/zeroing,
/// broadcast, SAE/rounding, standalone SAE token).
pub(crate) fn op_decorated(op: &Operand) -> bool {
    let op = unwrap_indirect(op);
    match op {
        Operand::Register(r) => r.mask.is_some() || r.zeroing || r.broadcast.is_some(),
        Operand::Memory(m) => m.mask.is_some() || m.zeroing || m.broadcast.is_some(),
        Operand::Label(s) => registers::is_evex_sae_token(s),
        _ => false,
    }
}

/// Rewrite one operand: a bare label becomes the SIB-absolute memory
/// reference GAS assembles (`vmovaps foo,%xmm0` -> disp32 + R_X86_64_32S,
/// never RIP-relative). Standalone `{...}` decorators are labels too
/// and must be preserved for the EVEX SAE peel.
pub(crate) fn normalize_bare_label(op: &mut Operand) {
    if let Operand::Label(s) = op {
        if s.starts_with('{') {
            return;
        }
        *op = Operand::Memory(MemoryOperand {
            segment: None,
            displacement: label_to_disp(s),
            base: None,
            index: None,
            scale: None,
            mask: None,
            zeroing: false,
            broadcast: None,
        });
    }
}

/// A carry-less multiply alias spelled out: `pclmul{l,h}q{l,h}qdq`, and the
/// same with a leading `v`, are `[v]pclmulqdq` with the quadword selector as
/// the immediate, in every form the base instruction has. The first `l`/`h`
/// picks the quadword of the first source (immediate bit 0), the second the
/// quadword of the second (bit 4); GNU as 2.47 assembles `lqlq`, `hqlq`,
/// `lqhq`, `hqhq` with 0x00, 0x01, 0x10, 0x11. The kernel's AES-XTS, AES-GCM
/// and CRC code spell every multiply this way. `None` for anything else.
pub(crate) fn carryless_multiply_alias(instr: &Instruction) -> Option<Instruction> {
    let (base, pair) = match instr.mnemonic.strip_prefix("vpclmul") {
        Some(pair) => ("vpclmulqdq", pair),
        None => ("pclmulqdq", instr.mnemonic.strip_prefix("pclmul")?),
    };
    let selector = match pair {
        "lqlqdq" => 0x00,
        "hqlqdq" => 0x01,
        "lqhqdq" => 0x10,
        "hqhqdq" => 0x11,
        _ => return None,
    };
    let mut spelled_out = instr.clone();
    spelled_out.mnemonic = base.to_string();
    spelled_out
        .operands
        .insert(0, Operand::Immediate(ImmediateValue::Integer(selector)));
    Some(spelled_out)
}

/// Operands of `sha256rnds2`, with the implicit round-key register dropped.
///
/// GNU as accepts the three-operand spelling `sha256rnds2 %xmm0, src, dst`,
/// where the first operand is the implicit `%xmm0` the instruction reads. The
/// two-operand form is the encoding itself. Any other first operand is an
/// error, so the explicit form cannot silently encode a different instruction.
pub(crate) fn sha256rnds2_operands(ops: &[Operand]) -> Result<&[Operand], String> {
    if ops.len() != 3 {
        return Ok(ops);
    }
    match &ops[0] {
        Operand::Register(r) if r.name == "xmm0" => Ok(&ops[1..]),
        _ => Err("sha256rnds2: explicit first operand must be %xmm0".to_string()),
    }
}

impl optimize::Atomic for InstructionEncoder {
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
            track_memory_emission: false,
            memory_emission: None,
            apx_nf: false,
            s_flip: false,
            explicit_data16: false,
            apx_evex: false,
            vex_hint: None,
            apx_rex2: false,
            apx_dfv: 0,
            rip_field: None,
            disp32_unsigned: false,
            learned_row: false,
        }
    }

    /// Set the instruction's encoding selectors for BOTH normal x86-64
    /// encoding and i686's shared VEX/EVEX/XOP dispatch. The latter calls
    /// `encode_mnemonic` directly (32-bit addressing has a different wrapper),
    /// so leaving these assignments solely in `encode` silently ignores hints.
    pub(crate) fn configure_encoding_hints(&mut self, instr: &Instruction) -> Result<(), String> {
        self.apx_nf = instr.nf;
        self.apx_evex = instr.force_evex;
        self.vex_hint = instr.vex_hint;
        self.apx_rex2 = instr.force_rex2;
        self.apx_dfv = instr.dfv;
        if (self.apx_nf || self.apx_evex) && self.apx_rex2 {
            return Err("{rex2} cannot be combined with {evex} or {nf}".to_string());
        }
        if self.apx_nf && self.vex_hint.is_some() {
            return Err("{nf} cannot be combined with {vex}/{vex3}".to_string());
        }
        if self.apx_rex2 && self.vex_hint.is_some() {
            let lower = instr.mnemonic.to_ascii_lowercase();
            let stem = decor_stem(&lower);
            return Err(format!("rex2 pseudo prefix cannot be used for `{stem}'"));
        }
        // GAS 2.47 drops a `{rex2}` request when honoring it would CHANGE
        // the instruction: under REX2 the %ah/%ch/%dh/%bh encodings denote
        // %spl/%bpl/%sil/%dil, so `mov %al,%ah` with the prefix would move
        // into a different register. GAS assembles the plain form
        // (`88 c4`); matching that here keeps the request from mutating
        // meaning silently.
        if self.apx_rex2
            && instr.operands.iter().any(|op| {
                matches!(op, Operand::Register(r) if matches!(
                    r.name.to_ascii_lowercase().as_str(),
                    "ah" | "bh" | "ch" | "dh"
                ))
            })
        {
            self.apx_rex2 = false;
        }
        Ok(())
    }

    /// Encode one instruction atomically: as written, or as the cheaper
    /// instruction that has the same effect, for a statement that may be
    /// replaced (`Instruction::optimize`; see [`optimize`]).
    pub fn encode(&mut self, instr: &Instruction) -> Result<(), String> {
        self.encode_choosing(instr).map(|_| ())
    }

    /// [`Self::encode`], returning the instruction that replaced `instr`
    /// if one did.
    pub(crate) fn encode_choosing(
        &mut self,
        instr: &Instruction,
    ) -> Result<Option<Instruction>, String> {
        optimize::encode(self, instr, true)
    }

    /// Hold the instruction written from `start` on to `{rex2}`: give it
    /// the prefix if it has none, and refuse it where the prefix cannot
    /// stand.
    ///
    /// REX2 stands in front of the one-byte opcodes and of the `0F` map,
    /// and there not in front of the rows `7x`, `Ax` and `Ex` of the first
    /// (the short conditional jumps; the accumulator moves and the string
    /// instructions; `loop`, `in`, `out` and the near jumps and calls) nor
    /// `3x` and `8x` of the second (`wrmsr` to `getsec` and the escapes to
    /// the longer maps; the long conditional jumps), nor in front of the
    /// `xsave` family. GNU as 2.47 refuses the same (`rex2_disallowed` of
    /// its table generator, and the table's `NoEgpr`).
    fn apply_rex2_request(
        &mut self,
        instr: &Instruction,
        start: usize,
        relocations: usize,
    ) -> Result<(), String> {
        let name = instr.mnemonic.to_ascii_lowercase();
        let cannot = || {
            format!(
                "rex2 pseudo prefix cannot be used for `{}'",
                decor_stem(&name)
            )
        };
        // GNU as writes none in front of `xbegin`, and says nothing.
        if name == "xbegin" {
            return Ok(());
        }
        let body = &self.bytes[start..];
        // The first byte that is no prefix. `9B` is one in front of an x87
        // instruction and the instruction where nothing follows it
        // (`{rex2} fwait` is `d5 00 9b`; it was refused).
        let Some(at) = body
            .iter()
            .enumerate()
            .position(|(index, byte)| match byte {
                0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65 | 0x66 | 0x67 | 0xF0 | 0xF2 | 0xF3 => false,
                0x9B => index + 1 == body.len(),
                _ => true,
            })
        else {
            return Err(cannot());
        };
        // `66`, `F3` or `F2` in front makes another instruction of an
        // opcode (`clwb` of `xsaveopt`'s).
        let plain = !body[..at]
            .iter()
            .any(|byte| matches!(byte, 0x66 | 0xF2 | 0xF3));
        if has_vector_prefix(&body[at..], true) {
            return Err(format!(
                "{{rex2}} prefix invalid with `{}'",
                decor_stem(&name)
            ));
        }
        let at = start + at;
        // The map and the opcode, with the prefix in place.
        let (second_map, opcode_at) = match self.bytes[at..] {
            [0xD5, payload, ..] => (payload & 0x80 != 0, at + 2),
            // A REX prefix the arm wrote itself: the same bits, in REX2's
            // payload.
            [rex @ 0x40..=0x4F, ..] => {
                self.bytes[at] = 0xD5;
                self.bytes.insert(at + 1, rex & 0x0F);
                self.shift_relocations(relocations, at, 1);
                match self.bytes.get(at + 2) {
                    Some(0x0F) => {
                        self.bytes.remove(at + 2);
                        self.bytes[at + 1] |= 0x80;
                        self.shift_relocations(relocations, at + 2, -1);
                        (true, at + 2)
                    }
                    _ => (false, at + 2),
                }
            }
            [0x0F, ..] => {
                self.bytes[at] = 0xD5;
                self.bytes.insert(at + 1, 0x80);
                self.shift_relocations(relocations, at, 1);
                (true, at + 2)
            }
            _ => {
                self.bytes.splice(at..at, [0xD5, 0x00]);
                self.shift_relocations(relocations, at, 2);
                (false, at + 2)
            }
        };
        let Some(&opcode) = self.bytes.get(opcode_at) else {
            return Err(cannot());
        };
        let extension = self
            .bytes
            .get(opcode_at + 1)
            .map_or(0, |modrm| (modrm >> 3) & 7);
        let register_form = self
            .bytes
            .get(opcode_at + 1)
            .is_some_and(|modrm| *modrm >= 0xC0);
        let refused = if second_map {
            matches!(opcode, 0x30..=0x3F | 0x80..=0x8F)
                // `xsave`, `xrstor`, `xsaveopt`; `xrstors`, `xsavec`,
                // `xsaves`.
                || (plain && opcode == 0xAE && !register_form && matches!(extension, 4..=6))
                || (plain && opcode == 0xC7 && !register_form && matches!(extension, 3..=5))
        } else {
            matches!(opcode, 0x70..=0x7F | 0xA0..=0xAF | 0xE0..=0xEF)
        };
        if refused {
            return Err(cannot());
        }
        Ok(())
    }

    /// Move the relocations of the instruction under way that stand at
    /// `from` or behind it by `by` bytes.
    fn shift_relocations(&mut self, first: usize, from: usize, by: i64) {
        for relocation in self.relocations.iter_mut().skip(first) {
            if relocation.offset >= from as u64 {
                relocation.offset = relocation.offset.wrapping_add_signed(by);
            }
        }
    }

    /// What the encoding written from `body` on lacks of what the statement
    /// asks for: EVEX under `{evex}`, VEX or XOP under `{vex}`, a prefix
    /// that names the registers beyond `%r15` the operands have. In GNU
    /// as's words; `None` when nothing is missing.
    fn unmet_request(&self, name: &str, has_egpr: bool, body: usize) -> Option<String> {
        let bytes = self.bytes.get(body..)?;
        let start = opcode_start(bytes);
        let evex = matches!(start, Some((0x62, _)));
        if self.apx_evex && !evex {
            return Some(format!("no EVEX encoding for `{name}'"));
        }
        if self.vex_hint.is_some() && !is_vex_xop_encoding(bytes) {
            return Some(format!("no VEX/XOP encoding for `{name}'"));
        }
        if has_egpr && !evex {
            // REX2 says them, but not in front of the `0F 38` and `0F 3A`
            // maps (`fixup_rex2_map1`).
            let rex2 = bytes.iter().position(|&byte| byte == 0xD5).filter(|&at| {
                matches!(start, Some((0xD5, _)))
                    && !matches!(bytes.get(at + 2..at + 4), Some([0x0F, 0x38 | 0x3A]))
            });
            if rex2.is_none() {
                return Some(format!("no EVEX encoding for `{name}'"));
            }
        }
        None
    }

    /// Encode one instruction atomically. Post-encode decorator validation
    /// may fail *after* emitting bytes, relocations and advancing `offset`;
    /// callers that reuse an encoder must never retain that partial state.
    fn encode_as_written(&mut self, instr: &Instruction) -> Result<(), String> {
        let bytes = self.bytes.len();
        let relocations = self.relocations.len();
        let offset = self.offset;
        let hints = (
            self.apx_nf,
            self.apx_evex,
            self.vex_hint,
            self.apx_rex2,
            self.apx_dfv,
            self.s_flip,
        );
        let trace = (self.track_memory_emission, self.memory_emission);
        // The encoders go by a register's number; what kind of register
        // the statement named is held against the encoding afterwards.
        self.learned_row = false;
        let result = self.encode_checked(instr).and_then(|()| {
            if self.learned_row {
                return Ok(());
            }
            operand_class::check(
                instr,
                self.bytes.get(bytes..).unwrap_or(&[]),
                operand_class::Code::Bits64,
            )
        });
        if result.is_err() {
            self.bytes.truncate(bytes);
            self.relocations.truncate(relocations);
            self.offset = offset;
            (
                self.apx_nf,
                self.apx_evex,
                self.vex_hint,
                self.apx_rex2,
                self.apx_dfv,
                self.s_flip,
            ) = hints;
            (self.track_memory_emission, self.memory_emission) = trace;
        }
        result
    }

    fn encode_checked(&mut self, instr: &Instruction) -> Result<(), String> {
        // An alias that names its immediate becomes the base instruction
        // before any encoder looks.
        let spelled_out = carryless_multiply_alias(instr);
        let instr = spelled_out.as_ref().unwrap_or(instr);
        // Bare labels in memory position (`vmovaps foo,%xmm0`) and `%eiz`
        // are rewritten centrally so every encoder sees canonical
        // operands. The clone runs only when a rewrite applies (branches
        // and plain register/immediate instructions borrow as before).
        let owned;
        let instr = if !mnemonic_takes_label(&instr.mnemonic)
            && instr
                .operands
                .iter()
                .any(|op| matches!(op, Operand::Label(s) if !s.starts_with('{')))
        {
            let mut o = instr.clone();
            for op in &mut o.operands {
                normalize_bare_label(op);
            }
            owned = o;
            &owned
        } else {
            instr
        };
        // Where an address is 32 bits wide, its displacement is a number
        // modulo 2^32: `lea 0xfffffff0(%rcx), %eax` is `lea -16(%rcx),
        // %eax`, and was refused as out of range.
        self.disp32_unsigned = unsigned_displacement(instr);
        let wraps = |op: &Operand| {
            op.memory().is_some_and(|mem| {
                matches!(mem.displacement, Displacement::Integer(v)
                    if (0x8000_0000..=0xFFFF_FFFF_i64).contains(&v))
                    && (mem.base.is_some() || mem.index.is_some())
            })
        };
        let wrapped;
        let instr = if self.disp32_unsigned && instr.operands.iter().any(wraps) {
            let mut o = instr.clone();
            for op in &mut o.operands {
                if !wraps(op) {
                    continue;
                }
                let mem = match op {
                    Operand::Memory(mem) => Some(mem),
                    Operand::Indirect(inner) => match inner.as_mut() {
                        Operand::Memory(mem) => Some(mem),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(mem) = mem {
                    if let Displacement::Integer(v) = mem.displacement {
                        mem.displacement = Displacement::Integer(i64::from(v as u32 as i32));
                    }
                }
            }
            wrapped = o;
            &wrapped
        } else {
            instr
        };
        let start_len = self.bytes.len();
        // Structural memory validation + 0x67 accounting, before
        // dispatch: GAS reports operand-shape errors before prefix /
        // template errors, and every mnemonic shares the verdict.
        // Indirect branch targets (`call *(%eax)`, `jmp *table(,%rax)`)
        // wrap the memory operand in `Operand::Indirect`
        // (`Operand::memory` looks through it) — they used to skip BOTH
        // the structural validation and the 0x67 address-size splice,
        // silently encoding `call *(%eax)` with 64-bit addressing (GAS:
        // `67 ff 10`).
        let mut need67 = false;
        for op in &instr.operands {
            if let Some(mem) = op.memory() {
                core::validate_mem_operand(&instr.mnemonic, mem)?;
                need67 |= core::mem_needs_addr32(mem);
            }
        }
        // Moffs gate (operand-level, so before the decorator checks): a
        // bare absolute address outside disp32 either redirects to the
        // moffs encoder (`mov`-family + accumulator, see is_moffs_shape)
        // or fails here — no SIB-abs truncation may reach dispatch.
        // A `mov`-family width mismatch beats the range error (`movl
        // huge,%rax` is `incorrect register ... used with `l' suffix'`;
        // `movb` instead reports `` `%eax' not allowed with `movb' ``).
        // The range error itself is stemmed, except that `movq` keeps
        // its name (GAS opcode-entry quirk, verified 2.47).
        //
        // Pre-scan the prefix stack for the GAS override words and the
        // explicit-REX floor BEFORE the moffs gate: `addr32` makes the
        // accumulator-absolute moves take the 32-bit moffs rows (GAS:
        // `addr32 mov %eax,0x600898` = `67 a3 98 08 60 00`). GAS 2.47
        // rejects `addr16`/`data32` outright in 64-bit mode, accepts a
        // single `addr32`/`data16` word (even when redundant on
        // register-only forms: `addr32 nop` = `67 90`), and provides
        // the REX words (`rex_prefix_word`) as the explicit legacy-REX
        // spellings whose bits OR-merge with the body's REX (`rex.x mov
        // %r8d,%ebx` = `46 89 c3`). Several of them merge too (`rex.w
        // rex.b nop` = `49 90`), unless two set the same bit.
        let mut explicit_addr32 = false;
        self.explicit_data16 = false;
        let mut rex_floor: u8 = 0;
        for p in &instr.prefixes {
            match p.as_str() {
                "addr16" => return Err("`addr16' is not supported in 64-bit mode".to_string()),
                "addr32" => {
                    if explicit_addr32 {
                        return Err("same type of prefix used twice".to_string());
                    }
                    explicit_addr32 = true;
                }
                "data16" => {
                    if self.explicit_data16 {
                        return Err("same type of prefix used twice".to_string());
                    }
                    self.explicit_data16 = true;
                }
                "data32" => return Err("`data32' is not supported in 64-bit mode".to_string()),
                word => {
                    if let Some(byte) = rex_prefix_word(word) {
                        if rex_floor & byte & 0x0F != 0 {
                            return Err("same type of prefix used twice".to_string());
                        }
                        rex_floor |= byte;
                    }
                }
            }
        }
        // `jmpabs` takes no size and no address override: `66`, `67` and
        // `W` in front of it are undefined opcodes (they were written;
        // GNU as refuses them in these words).
        if instr.mnemonic.eq_ignore_ascii_case("jmpabs") {
            if self.explicit_data16 || rex_floor & 0x08 != 0 {
                return Err("size override not allowed with `jmpabs'".to_string());
            }
            if explicit_addr32 {
                return Err("address override not allowed with `jmpabs'".to_string());
            }
        }
        // AH/BH/CH/DH do not exist under any REX prefix. Never silently
        // change a named high-byte operand into SPL/BPL/SIL/DIL.
        if rex_floor != 0 && instr.operands.iter().any(|o| {
            matches!(o, Operand::Register(r) if matches!(r.name.as_str(), "ah" | "bh" | "ch" | "dh"))
        }) {
            return Err("high-byte register cannot be encoded with a REX prefix".into());
        }
        // The `addr32` word COALESCES with the body's address-size
        // override: GAS `addr32 mov %eax,(%eax)' = 67 89 00 (one byte,
        // not two — the 0x67 the 32-bit base itself needs IS the
        // addr32 request). The seg_pre 0x67 emitted below covers it,
        // so the central splice must not add a second one. Mnemonic-
        // implicit overrides (jecxz's counter-size 67) keep firing and
        // are rejected by the duplicate scan below, exactly like GAS.
        let need67 = need67 && !explicit_addr32;
        let mut moffs_redirect = false;
        for op in &instr.operands {
            if let Operand::Memory(mem) = op {
                if mem.base.is_none() && mem.index.is_none() {
                    if let Displacement::Integer(v) = mem.displacement {
                        if v < i32::MIN as i64 || v > i32::MAX as i64 {
                            if let Some(err) = moffs_width_error(&instr.mnemonic, &instr.operands) {
                                return Err(err);
                            }
                            moffs_redirect = is_moffs_shape(&instr.mnemonic, &instr.operands);
                            if !moffs_redirect {
                                let name = if instr.mnemonic == "movq" {
                                    "movq"
                                } else {
                                    decor_stem(&instr.mnemonic)
                                };
                                return Err(format!("operand type mismatch for `{name}'"));
                            }
                            break;
                        }
                        // `addr32` moves the accumulator-absolute forms to
                        // the 32-bit moffs rows even when the address fits
                        // disp32 (GAS: `addr32 mov %rax,0x600898` =
                        // `67 48 a1 98 08 60 00`). Non-accumulator shapes
                        // keep the SIB body; the 0x67 prefix covers them.
                        if explicit_addr32 && is_moffs_shape(&instr.mnemonic, &instr.operands) {
                            moffs_redirect = true;
                            break;
                        }
                    }
                }
            }
        }
        // `{z}` without a write mask on the same operand: a bare `{z}`
        // with no mask anywhere is `zeroing-masking only allowed ...`,
        // but with a mask on another operand it is `invalid
        // zeroing-masking `{z}'`. Decorator-level, so it precedes the
        // mnemonic checks below (and the post-encode support checks).
        if instr.operands.iter().any(|op| op_decor(op).1) {
            if instr.operands.iter().any(|op| op_decor(op).0) {
                return Err("invalid zeroing-masking `{z}'".to_string());
            }
            return Err("zeroing-masking only allowed with write mask".to_string());
        }
        // Branches never have EVEX forms; any decorator on their operands
        // (`jmp foo{1to16}`) is `no EVEX encoding for `jmp''.
        if mnemonic_takes_label(&instr.mnemonic) && instr.operands.iter().any(op_decorated) {
            return Err(format!("no EVEX encoding for `{}'", instr.mnemonic));
        }
        self.configure_encoding_hints(instr)?;

        // PREFIX ORDER. x86 legacy prefixes come from four groups and, while
        // the hardware accepts any order, the canonical encoding used by GAS,
        // LLVM and every disassembler is:
        //
        //     [segment override] [0x66 operand-size] [F0/F2/F3 group-1] [REX]
        //
        // Prefixes stack (`lock xacquire addl ...` needs two bytes), so the
        // leading words are partitioned here:
        // - seg_pre: standalone segment overrides plus `notrack` (0x3E).
        //   Pushed BEFORE the body: GAS orders them outermost (`gs addw` is
        //   `65 66 ...`, and `notrack callw` is `3e 66 ff 10` — notrack sits
        //   with the segment group, ahead of 0x66).
        // - group1: the F0/F2/F3 bytes. The body is encoded first, then the
        //   run is spliced in after any segment/0x66/0x67 bytes (a group-1
        //   byte pushed up front would land before 0x66: `f0 66 01 07`
        //   where GAS produces `66 f0 01 07`).
        // Canonical group-1 order is the F2/F3 byte first, F0 second:
        // `lock xacquire` and `xacquire lock` both emit F2 F0 (GAS 2.47).
        let mut seg_pre: Vec<u8> = Vec::new();
        let mut group1: Vec<u8> = Vec::new();
        let mut has_lock = false;
        let mut has_xacquire = false;
        let mut has_xrelease = false;
        for p in &instr.prefixes {
            match p.as_str() {
                "lock" => {
                    has_lock = true;
                    group1.push(0xF0);
                }
                "xacquire" => {
                    has_xacquire = true;
                    group1.push(0xF2);
                }
                "xrelease" => {
                    has_xrelease = true;
                    group1.push(0xF3);
                }
                word @ ("rep" | "repz" | "repe") => {
                    if repeat_prefix(word, instr)? {
                        group1.push(0xF3);
                    }
                }
                word @ ("repnz" | "repne") => {
                    if repeat_prefix(word, instr)? {
                        group1.push(0xF2);
                    }
                }
                // `notrack` is `ds`'s byte in front of an indirect near
                // branch, and nothing in front of anything else.
                "notrack" => {
                    let indirect = matches!(instr.operands.as_slice(), [Operand::Indirect(_)])
                        && matches!(
                            instr.mnemonic.to_ascii_lowercase().as_str(),
                            "jmp" | "jmpq" | "jmpw" | "call" | "callq" | "callw"
                        );
                    if !indirect {
                        return Err(
                            "expecting indirect branch instruction after `notrack'".to_string()
                        );
                    }
                    seg_pre.push(0x3E);
                }
                // The override words classified in the pre-scan; the
                // addr32 0x67 byte is appended to seg_pre AFTER the loop
                // so segment overrides always precede it (GAS:
                // `fs addr32 mov %eax,(%ebx)' = 64 67 89 03).
                "addr32" | "data16" => {}
                word if rex_prefix_word(word).is_some() => {}
                // Segment overrides used as standalone prefixes. The kernel's
                // `ds wrmsr` relies on the byte being emitted so an
                // ALTERNATIVE can patch the instruction in place.
                "cs" => seg_pre.push(0x2E),
                "ds" => seg_pre.push(0x3E),
                "fs" => seg_pre.push(0x64),
                "gs" => seg_pre.push(0x65),
                // GNU as has no such prefix word in 64-bit code, where the
                // two segments do nothing (`%es:` in an operand is still an
                // override byte).
                word @ ("es" | "ss") => {
                    return Err(format!("`{word}' is not supported in 64-bit mode"));
                }
                other => return Err(format!("unknown prefix: {}", other)),
            }
        }
        // One segment prefix to an instruction, whatever it is called
        // (GNU as: `cs ds nop`, `notrack gs jmp *%rax`, `fs fs nop`).
        if seg_pre.len() > 1 {
            return Err("same type of prefix used twice".to_string());
        }
        // F0 sinks past any F2/F3 byte (stable: singletons keep position).
        group1.sort_by_key(|&b| b == 0xF0);
        // The same byte twice (`lock lock`, `rep repe`) is rejected by GAS.
        if group1.windows(2).any(|w| w[0] == w[1]) {
            return Err("same type of prefix used twice".to_string());
        }
        // Prefix/instruction agreement (GNU as diagnostics, verified 2.47).
        check_lock_prefixes(instr, has_lock, has_xacquire, has_xrelease)?;

        let reloc_base = self.relocations.len();

        // ── Operand segment override: emitted ONCE, here, at the single
        // choke point every instruction passes through. ────────────────────
        //
        // GAS places the segment override as the OUTERMOST legacy prefix
        // (verified against GNU as 2.47 byte-for-byte across the whole
        // memory-operand instruction matrix: `65 66 0f 6e 00` movd,
        // `65 f2 0f 58 08` addsd, `65 f0 48 ff 00` lock incq, `65 c5 fd 6f
        // 00` vmovdqa, `65 67 41 8b 40 40` addr32+REX — the override always
        // precedes 0x66/0x67, F0/F2/F3, REX, and the VEX/EVEX prefix).
        //
        // Historically each encoder arm called `emit_segment_prefix` itself
        // — and the class of "arm forgets the call" defects was OPEN for
        // years (the kernel's per-CPU RMW family, every SSE load/store, all
        // VEX memory forms, and the regular cmpxchg dropped %gs: silently;
        // 6.18.50 died at PID 1 with "corrupted preempt_count"). Scanning
        // the instruction's operands here is TOTAL: `mem.segment` is set by
        // the parser only, no encoder synthesizes a segmented memory
        // operand, and the byte is pushed before the body starts, so no
        // body emission can precede it and no relocation fixup is needed.
        // (Total with `Operand::memory`: the target of an indirect branch
        // is a memory operand too, and the scan that did not look through
        // `Operand::Indirect` dropped its override -- `call *%gs:16` and
        // `jmp *%fs:(%rax)` went through the address without the segment.)
        // A standalone segment prefix (`gs movl ...`) deduplicates against
        // the same override byte on the operand below.
        //
        // `%ds` is dropped exactly like GAS 64-bit (the default segment, a
        // pure no-op override); ES/CS/SS remain encodable like GAS emits
        // them (canonical long NOPs carry %cs).
        //
        // EXCEPTION — explicit string ops (`movsb %fs:(%esi),%es:(%edi)`):
        // their segment law is different (ES is the default for the EDI
        // side and an explicit %es is DROPPED there, %ds is the ESI-side
        // default), so encode_string_op decides the byte itself and this
        // choke point must not pre-emit one.
        let mut operand_seg: Option<u8> = None;
        if !is_explicit_string_op(&instr.mnemonic, &instr.operands) {
            for op in &instr.operands {
                if let Some(mem) = op.memory() {
                    if let Some(seg) = &mem.segment {
                        // GAS 2.47 drops an override equal to the DEFAULT
                        // segment of the addressing form: %ss is the default
                        // when the base register is rbp/ebp/rsp/esp (mod != 00
                        // or SIB base), %ds otherwise (`ss:(%rbp)` -> no 0x36,
                        // `ds:(%rsp)` -> 0x3e KEPT, `ds:(%rax)` -> dropped,
                        // `ss:(%rax)` -> 0x36 kept — all byte-probed). The
                        // class is decided on the FOLDED view (see
                        // [`folded_base`]): an index that folds into the base
                        // slot changes the default segment exactly like a
                        // literal base register, so `ss:4(,%rbp,1)` elides
                        // its no-op override and `ds:4(,%rbp,1)` keeps the
                        // 0x3e — matching what this emitter does for the
                        // same operand written as `4(%rbp)`.
                        let base_is_ss_default = folded_base(mem).is_some_and(|b| {
                            matches!(
                                b.name.to_ascii_lowercase().as_str(),
                                "rbp" | "ebp" | "rsp" | "esp"
                            )
                        });
                        operand_seg = match seg.as_str() {
                            "es" => Some(0x26),
                            "cs" => Some(0x2E),
                            // %fs/%gs/%es/%cs are never a default segment: an
                            // explicit override is always emitted.
                            "fs" => Some(0x64),
                            "gs" => Some(0x65),
                            "ds" if base_is_ss_default => Some(0x3E),
                            "ss" if !base_is_ss_default => Some(0x36),
                            // %ds is the default for non-rbp/rsp addressing and
                            // %ss for rbp/rsp addressing: an explicit override
                            // naming the default is a pure no-op and GAS drops
                            // it (`mov %ds:8(%rax),%rbx` -> 48 8b 58 08).
                            "ds" | "ss" => None,
                            other => {
                                return Err(format!("unsupported segment override: %{}", other));
                            }
                        };
                        break;
                    }
                }
            }
        }
        if let Some(b) = operand_seg {
            // Deduplicate the standalone form: an operand-less
            // `gs movl (%eax),%eax` and an operand-carrying
            // `movl %gs:(%eax),%eax` must both encode exactly one 0x65.
            // Any other standalone segment prefix beside an override the
            // operand needs is one prefix too many, `ds` and `notrack`
            // (the byte 3E) included: GNU as refuses `ds mov %fs:(%rax),
            // %eax` and `notrack jmp *%fs:(%rax)` as it refuses `gs mov
            // %fs:(%rax), %eax`. (An override that is the addressing form's
            // default is dropped above and collides with nothing.)
            if let Some(pos) = seg_pre.iter().position(|&g| g == b) {
                seg_pre.remove(pos);
            }
            if seg_pre
                .iter()
                .any(|&g| matches!(g, 0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65))
            {
                return Err("same type of prefix used twice".to_string());
            }
            self.bytes.push(b);
        }
        // Canonical position of the address-size override from the `addr32`
        // prefix word: after every segment override, before 0x66/group-1/
        // REX/VEX. Emitted even when redundant (GAS: `addr32 nop` = 67 90,
        // `addr32 mov %eax,%ebx` = 67 89 c3).
        if explicit_addr32 {
            seg_pre.push(0x67);
        }
        for &b in &seg_pre {
            self.bytes.push(b);
        }

        // 32-bit addressing rejects 64-bit-only base/index registers
        // (GAS: `addr32 mov %eax,(%rax)' → "(%rax)' is not a valid
        // base/index expression"). Vector (VSIB) indexes stay legal.
        if explicit_addr32 {
            for op in &instr.operands {
                if let Some(mem) = op.memory() {
                    for slot in [&mem.base, &mem.index].into_iter().flatten() {
                        let n = slot.name.to_ascii_lowercase();
                        if !matches!(
                            n.as_str(),
                            "eax" | "ebx" | "ecx" | "edx" | "esi" | "edi" | "ebp" | "esp"
                        ) && !n.starts_with("xmm")
                            && !n.starts_with("ymm")
                            && !n.starts_with("zmm")
                        {
                            return Err(format!(
                                "`(%{})' is not a valid base/index expression",
                                slot.name
                            ));
                        }
                    }
                }
            }
        }

        // A number that is one byte of the instruction, in the range GNU
        // as takes it in.
        learned::check_number(
            &instr.mnemonic,
            &instr.operands,
            operand_class::Code::Bits64,
        )?;
        self.rip_field = None;
        let (body, body_relocations) = (self.bytes.len(), self.relocations.len());
        let mut result = if moffs_redirect {
            if explicit_addr32 {
                self.encode_addr32_moffs(&instr.operands)
            } else {
                self.encode_movabs(&instr.operands)
            }
        } else {
            self.encode_mnemonic(instr)
        };
        // What the arms refuse may be a plain instruction of the table
        // (`table`): a form or a spelling no arm was written for.
        if let (Err(refusal), false) = (&result, moffs_redirect) {
            let name = instr.mnemonic.to_ascii_lowercase();
            let unhandled = refusal.starts_with("unhandled instruction");
            match table::plan(&name, &instr.operands, true) {
                Some(Ok(plan)) => {
                    self.bytes.truncate(body);
                    self.relocations.truncate(body_relocations);
                    self.rip_field = None;
                    result = self.emit_plan(&plan);
                }
                // The table knows the name and has a better word for what
                // is wrong than "unhandled".
                Some(Err(mismatch)) if unhandled => result = Err(mismatch),
                _ => {}
            }
        }
        // Or an instruction GNU as was asked about (`learned`): one the
        // arms and the table refuse, or one they wrote in an encoding that
        // cannot say the statement -- not EVEX where `{evex}` asks for it
        // or a register beyond `%r15` needs it, not VEX under `{vex}`.
        // `{nf}` and `{dfv=}` are for the arms; the rows say nothing about
        // them.
        let has_egpr = operands_have_egpr(&instr.operands);
        let asks = self.apx_evex || self.vex_hint.is_some() || has_egpr;
        if (result.is_err() || asks) && !moffs_redirect && !(self.apx_nf || self.apx_dfv != 0) {
            let name = instr.mnemonic.to_ascii_lowercase();
            if learned::knows(&name) && learned::stands_behind(&instr.prefixes) {
                if result.is_ok() {
                    if let Some(unmet) = self.unmet_request(&name, has_egpr, body) {
                        result = Err(unmet);
                    }
                }
                if let Err(refusal) = &result {
                    let unhandled = refusal.starts_with("unhandled instruction");
                    self.bytes.truncate(body);
                    self.relocations.truncate(body_relocations);
                    self.rip_field = None;
                    let asked = learned::Asked {
                        code: operand_class::Code::Bits64,
                        evex: self.apx_evex,
                        vex: self.vex_hint.is_some(),
                        rex2: self.apx_rex2,
                    };
                    match self.encode_learned(&name, &instr.operands, asked) {
                        Some(Ok(_)) => {
                            self.learned_row = true;
                            result = Ok(());
                        }
                        Some(Err(mismatch)) => {
                            self.bytes.truncate(body);
                            self.relocations.truncate(body_relocations);
                            self.rip_field = None;
                            if unhandled {
                                result = Err(mismatch);
                            }
                        }
                        None => {}
                    }
                }
            }
        }
        if result.is_ok() {
            self.settle_rip_field();
        }
        // `{evex}` post-check: the instruction must have taken an EVEX
        // (0x62) arm. Per the SDM the only legacy prefixes that may
        // precede EVEX are segment overrides and the 0x67 address-size
        // prefix — a 66/F2/F3/F0 byte in front of 0x62 is a #UD sequence
        // (`{nf} divw %cx` used to leak `66 62 …` this way; the 16-bit
        // paths now guard their 0x66 with `encode_unary_rm_66`). REX2
        // (0xD5) is likewise not an EVEX encoding — a body shaped
        // `prefix* D5` under `{evex}` is a silent fallback, exactly
        // GAS 2.47's `no EVEX encoding for `<m>'' reject. Checking the
        // byte SHAPE rather than only the first byte keeps
        // segment/0x67 splices working while still catching
        // `push`/`ret`-style false positives where a 0x62 immediate
        // could appear mid-body.
        if result.is_ok() && self.apx_evex {
            let body = &self.bytes[start_len..];
            let is_prefix = |b: u8| matches!(b, 0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65 | 0x67);
            let mut k = 0;
            while k < body.len() && is_prefix(body[k]) {
                k += 1;
            }
            if k >= body.len() || body[k] != 0x62 {
                self.bytes.truncate(start_len);
                self.relocations.truncate(reloc_base);
                result = Err(format!(
                    "no EVEX encoding for `{}'",
                    instr.mnemonic.to_ascii_lowercase()
                ));
            }
        }
        // `{nf}` post-check: what was asked for is an instruction that
        // writes no flags, which is EVEX with its NF bit set and exists
        // for the instructions of `takes_nf` alone. An arm that knows no
        // such form, and the table, which knows none, write the plain
        // instruction, flags and all (`{nf} shld $5, %ecx, (%rdx)` was
        // `0f a4 0a 05`; `{nf} bsf`, `{nf} xadd`, `{nf} mov` and twelve
        // thousand more of the statements GNU as refuses were assembled
        // as if nothing had been asked); `{nf} adc` was written with the
        // bit set, which no processor decodes.
        if result.is_ok() && self.apx_nf {
            let body = &self.bytes[start_len..];
            let is_prefix = |b: u8| matches!(b, 0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65 | 0x67);
            let at = body
                .iter()
                .position(|&b| !is_prefix(b))
                .unwrap_or(body.len());
            let no_flags =
                body.get(at) == Some(&0x62) && body.get(at + 3).is_some_and(|p2| p2 & 0x04 != 0);
            let lower = instr.mnemonic.to_ascii_lowercase();
            if !no_flags || !takes_nf(&lower) {
                self.bytes.truncate(start_len);
                self.relocations.truncate(reloc_base);
                result = Err(format!("{{nf}} unsupported for `{}'", decor_stem(&lower)));
            }
        }
        // Behind an EVEX prefix, as behind REX, the byte registers 4 to 7
        // are `%spl` to `%dil`: `add %dh, %cl, %al` was assembled as `add
        // %sil, %cl, %al`.
        if result.is_ok() {
            let body = &self.bytes[start_len..];
            let is_prefix = |b: u8| matches!(b, 0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65 | 0x67);
            let at = body
                .iter()
                .position(|&b| !is_prefix(b))
                .unwrap_or(body.len());
            if body.get(at) == Some(&0x62) {
                let high = instr.operands.iter().find_map(|op| match op {
                    Operand::Register(r)
                        if matches!(r.name.as_str(), "ah" | "ch" | "dh" | "bh") =>
                    {
                        Some(r.name.as_str())
                    }
                    _ => None,
                });
                if let Some(name) = high {
                    self.bytes.truncate(start_len);
                    self.relocations.truncate(reloc_base);
                    result = Err(format!(
                        "can't encode register '%{name}' in an instruction requiring EVEX prefix"
                    ));
                }
            }
        }
        // Reject any path that silently ignored a VEX selector, including
        // early APX CCMP/CTEST/CFCMOV/IMULZU and legacy VMX `v*` mnemonics.
        // XOP/LWP (8F map >= 8) is legal under `{vex}`. This postcondition
        // deliberately avoids duplicating the mnemonic dispatch tables.
        if result.is_ok()
            && self.vex_hint.is_some()
            && !is_vex_xop_encoding(&self.bytes[start_len..])
        {
            self.bytes.truncate(start_len);
            self.relocations.truncate(reloc_base);
            // GAS reports a size-stripped CCMP name (`ccmpeq` -> `ccmpe`)
            // but keeps VMX `vmcall`/`vmmcall` intact. Blindly calling
            // `decor_stem` here would misname those VMX instructions.
            let lower = instr.mnemonic.to_ascii_lowercase();
            let name = lower.strip_suffix(".s").unwrap_or(&lower);
            let name = if name.starts_with("ccmp") {
                decor_stem(name)
            } else {
                name
            };
            result = Err(format!("no VEX/XOP encoding for `{name}'"));
        }
        if result.is_ok() {
            result = self.fixup_rex2_map1(start_len);
        }
        // `{rex2}` asks for a REX2 prefix whatever the registers are. The
        // arms that write a REX prefix write the REX2 one; the others --
        // an instruction without operands, x87, a table row -- wrote
        // theirs without (`{rex2} nop` was `90`, GNU as: `D5 00 90`), and
        // one on an opcode REX2 cannot stand in front of was written all
        // the same (`{rex2} xsave (%rax)` was `D5 80 AE 20`, which no
        // processor decodes).
        if result.is_ok() && self.apx_rex2 {
            result = self.apply_rex2_request(instr, start_len, reloc_base);
        }
        // (The prefix itself: a `D5` or a `62` anywhere in the instruction
        // passed for one, and `kmovb %r21d, %k2`, whose ModRM byte is
        // `D5`, was assembled as `kmovb %ebp, %k2`.)
        if result.is_ok() && has_egpr {
            let has_apx = matches!(
                opcode_start(&self.bytes[start_len..]),
                Some((0xD5 | 0x62, _))
            );
            if !has_apx {
                result = Err(format!(
                    "internal: EGPR operand without REX2/EVEX prefix ({})",
                    instr.mnemonic
                ));
            }
        }

        // A string instruction with operands decides its own segment byte
        // (the exception at the choke point above), behind the one a
        // segment word in front of it has already written: the same
        // segment is one prefix (`fs movsb %fs:(%rsi), %es:(%rdi)` was
        // `64 64 a4`) and another one is one too many (`cs movsb
        // %fs:(%rsi), %es:(%rdi)` was `2e 64 a4`; GNU as refuses it).
        if result.is_ok() && is_explicit_string_op(&instr.mnemonic, &instr.operands) {
            let is_segment = |byte: u8| matches!(byte, 0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65);
            let word = seg_pre.iter().copied().find(|&byte| is_segment(byte));
            let own = self
                .bytes
                .get(body)
                .copied()
                .filter(|&byte| is_segment(byte));
            match (word, own) {
                (Some(word), Some(own)) if word == own => {
                    self.bytes.remove(body);
                    self.shift_relocations(reloc_base, body, -1);
                }
                (Some(_), Some(_)) => {
                    result = Err("same type of prefix used twice".to_string());
                }
                _ => {}
            }
        }

        // Central 0x67 splice: after any segment bytes, before 0x66 /
        // group-1 / REX / VEX / EVEX (`65 67 66 8b`, `64 67 c5 ..`).
        // Runs before the group-1 splice, whose skipper already steps
        // over 0x67.  Leading 0x9B (the x87 WAIT half of the fstenv/fsave
        // family) also precedes 0x67: GAS 2.47 emits `9b 67 d9 ...' for
        // `fstenv (%ebp)' — the WAIT prefix is a separate instruction, so
        // the address-size prefix lands on the x87 body, not on it.
        //
        // Normalize a [segment][9b] head to [9b][segment] first: the
        // operand-segment chokepoint above runs before the encoder body
        // pushed the WAIT byte, and a prefix in front of WAIT is WAIT's,
        // so the x87 instruction behind it addressed the default segment
        // (`fsave %fs:(%rdx)' was `64 9b dd 32'; GAS: `9b 64 dd 32', and
        // `fstenv %fs:(%ebp)' = 9b 64 67 d9 75 00). Only where an x87
        // instruction follows: `fs wait' is a prefix on WAIT itself.
        if result.is_ok() {
            if let [a, 0x9B, rest @ ..] = &self.bytes[start_len..] {
                let x87 = rest
                    .iter()
                    .find(|b| !matches!(b, 0x40..=0x4F | 0x66))
                    .is_some_and(|b| matches!(b, 0xD8..=0xDF));
                if matches!(a, 0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65) && x87 {
                    self.bytes.swap(start_len, start_len + 1);
                }
            }
        }
        if result.is_ok() && need67 {
            let mut at = start_len;
            while at < self.bytes.len() {
                if matches!(
                    self.bytes[at],
                    0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65 | 0x9B
                ) {
                    at += 1;
                } else {
                    break;
                }
            }
            self.bytes.insert(at, 0x67);
            for r in &mut self.relocations[reloc_base..] {
                r.offset += 1;
            }
        }

        // Explicit `addr32` word + a body that carries its OWN 0x67
        // (`jecxz` under 64-bit) is the GAS "same type of prefix used
        // twice" error. `jrcxz` normalizes to the 32-bit-counter spelling
        // with the single override from seg_pre (67 e3).
        if result.is_ok() && explicit_addr32 {
            let mut at = start_len;
            let mut count67 = 0usize;
            while at < self.bytes.len() {
                if self.bytes[at] == 0x67 {
                    count67 += 1;
                    at += 1;
                } else if matches!(
                    self.bytes[at],
                    0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65 | 0x9B
                ) {
                    at += 1;
                } else {
                    break;
                }
            }
            if count67 >= 2 {
                result = Err("same type of prefix used twice".to_string());
            }
        }

        // `data16` word: splice the forced 0x66 after any segment/0x67 run
        // and before group-1/REX/REX2/opcode (GAS: `data16 mov %eax,(%eax)`
        // = 66 89 00, `data16 nop` = 66 90, `data16 addl %r16d, %ebx` =
        // 66 d5 40 01 c3: a REX2 prefix is a REX prefix here, and the
        // word in front of one used to be "same type of prefix used
        // twice"). A body that already carries 0x66, or a VEX/EVEX body
        // (a legacy 0x66 ahead of VEX/EVEX is ignored or #UD depending on
        // class), is rejected — matching the GAS duplicate-prefix
        // diagnostic.
        if result.is_ok() && self.explicit_data16 {
            let mut at = start_len;
            while at < self.bytes.len()
                && matches!(
                    self.bytes[at],
                    0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65 | 0x67 | 0x9B
                )
            {
                at += 1;
            }
            // (An XOP prefix among them: `data16 vprotw` was `66 8F ..`.)
            // Nor does the word stand in front of an instruction on
            // vector, `%mm` or mask registers, where `66` selects another
            // instruction (`data16 addps %xmm1, %xmm2` was `addpd`), or of
            // a PadLock one.
            let vector =
                has_vector_prefix(&self.bytes[at..], true) || takes_no_data_size_prefix(instr);
            match self.bytes.get(at) {
                Some(0x66) => {
                    result = Err("same type of prefix used twice".to_string());
                }
                _ if vector => {
                    result = Err(format!(
                        "data size prefix invalid with `{}'",
                        instr.mnemonic.to_ascii_lowercase()
                    ));
                }
                _ => {
                    self.bytes.insert(at, 0x66);
                    for r in &mut self.relocations[reloc_base..] {
                        r.offset += 1;
                    }
                }
            }
        }

        // The REX words: OR-merge into a body-carried REX byte, or splice
        // a standalone one before the opcode (GAS 2.47: `rex mov
        // %eax,%ebx` = 40 89 c3, `rex.x mov %r8d,%ebx` = 46 89 c3, `rex
        // mov %rax,%rbx` = 48 89 c3 — the bare 0x40 is absorbed by the
        // body's REX.W). A bit the word sets and the instruction sets
        // itself is "same type of prefix used twice" (`rex64 mov %rax,
        // %rbx`, `rex.b mov %eax, %r8d`; they were assembled). A REX2
        // prefix carries the same four bits in the low half of its
        // second byte and takes them the same way (`rex64 addl %r16d,
        // %ebx` = d5 48 01 c3); a VEX or EVEX prefix takes none. The
        // group-1 splice below lands F0/F2/F3 in front of the
        // merged/inserted REX byte, so the canonical
        // [seg][67][66][F0/F2/F3][REX] order holds.
        if result.is_ok() && rex_floor != 0 {
            let mut at = start_len;
            while at < self.bytes.len()
                && matches!(
                    self.bytes[at],
                    0x26 | 0x2E
                        | 0x36
                        | 0x3E
                        | 0x64
                        | 0x65
                        | 0x67
                        | 0x66
                        | 0x9B
                        | 0xF0
                        | 0xF2
                        | 0xF3
                )
            {
                at += 1;
            }
            // Where the instruction keeps its W, R, X and B bits.
            let bits_at = match self.bytes.get(at) {
                Some(0x40..=0x4F) => Some(at),
                Some(0xD5) => Some(at + 1),
                _ => None,
            };
            if has_vector_prefix(&self.bytes[at..], true) {
                result = Err(format!(
                    "REX prefix invalid with `{}'",
                    instr.mnemonic.to_ascii_lowercase()
                ));
            } else if let Some(bits_at) = bits_at {
                if self.bytes[bits_at] & rex_floor & 0x0F != 0 {
                    result = Err("same type of prefix used twice".to_string());
                } else {
                    self.bytes[bits_at] |= rex_floor & 0x0F;
                }
            } else {
                self.bytes.insert(at, rex_floor);
                for r in &mut self.relocations[reloc_base..] {
                    r.offset += 1;
                }
            }
        }

        // `lock` is a prefix of the legacy encodings: behind it a VEX,
        // EVEX or XOP prefix is an undefined opcode. The APX forms of the
        // lockable instructions are such (`lock {nf} addl $1, (%rax)`,
        // `lock addl %ecx, (%rax), %ebx`, `lock {evex} negl (%rax)` were
        // written `f0 62 ..`; GNU as refuses them in these words). The
        // HLE hints stand beside `lock` or in front of `xchg` and `mov`,
        // which have no such form.
        if result.is_ok() && has_lock && has_vector_prefix(&self.bytes[start_len..], true) {
            result = Err("expecting lockable instruction after `lock'".to_string());
        }

        if result.is_ok() && !group1.is_empty() {
            let mut at = start_len;
            while at < self.bytes.len() {
                let b = self.bytes[at];
                if matches!(b, 0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65) || b == 0x66 || b == 0x67 {
                    at += 1;
                } else {
                    break;
                }
            }
            for (i, pfx) in group1.iter().enumerate() {
                self.bytes.insert(at + i, *pfx);
            }
            // Relocation offsets recorded by the body are instruction-relative;
            // the inserted prefix run moves all of them.
            let shift = group1.len() as u64;
            for r in &mut self.relocations[reloc_base..] {
                r.offset += shift;
            }
        }

        if result.is_ok() {
            self.offset += (self.bytes.len() - start_len) as u64;
        }

        // Decorator support/placement, with knowledge of the emitted
        // prefix: GAS checks support against the selected encoding, so
        // a mask on `addl` is `unsupported masking for `add'' rather
        // than `mask not on destination'. Runs only when the body
        // succeeded; body errors (bad operands) take precedence.
        if result.is_ok() && !self.learned_row {
            Self::check_decorators(&self.bytes[start_len..], &instr.mnemonic, &instr.operands)?;
        }

        result
    }

    /// Post-encode EVEX-decorator checks on *one instruction*'s bytes,
    /// shared with i686 without copying the emitted byte vector. A reused
    /// x86-64 encoder also must not mistake the previous instruction's
    /// prefix for this one's (or vice versa).
    pub(crate) fn check_decorators(
        bytes: &[u8],
        mnemonic: &str,
        ops: &[Operand],
    ) -> Result<(), String> {
        let stem = decor_stem(mnemonic);
        let pi = Self::prefix_start_of(bytes);
        let evex = bytes.get(pi).copied() == Some(0x62);
        if !evex {
            // No EVEX form selected: every decorator is unsupported.
            // Operand order (a misplaced `{sae}` at op[0] beats a mask
            // at op[2]); broadcast beats masking within one operand.
            for op in ops {
                let (masked, zeroing, bcst, sae_tok) = op_decor(op);
                if let Some(tok) = sae_tok {
                    return Err(format!("`{stem}': misplaced `{tok}'"));
                }
                if bcst {
                    return Err(format!("unsupported broadcast for `{stem}'"));
                }
                if masked || zeroing {
                    return Err(format!("unsupported masking for `{stem}'"));
                }
            }
            return Ok(());
        }
        // EVEX selected. (A suffixed `{sae}` never reaches here: the
        // parser rejects it with `unknown vector operation` on every
        // operand kind, byte-probed against GAS 2.47.)
        // Broadcast on a register is never valid, and a write mask
        // anywhere but the destination (last operand) is misplaced.
        // Scalar-Tuple1 memory broadcast is tuple-impossible (no scalar
        // instruction has a `{1toN}` form), rejected centrally from the
        // emitted (map, pp, W, opcode) — every present and future scalar
        // caller is covered with no per-arm chaining. Packed memory
        // broadcast is validated against the SAME emitted key through
        // the oracle-distilled element table (`evex_packed_bcst_elem`):
        // `{1toN}` requires `count * elem == VL_bytes`, and a row with
        // no table entry has no broadcast form at all. Before that
        // check, `vaddpd (%rcx){1to4}, %zmm30, %zmm31` silently encoded
        // as `{1to8}` — a false accept of an instruction GAS rejects.
        // Byte 1 low nibble is B4 (APX EGPR base, NOT inverted) ++ mmm:
        // the map is exactly the low 3 bits. A `& 0xF` here folds B4 into
        // the map key, so every `{1toN}` broadcast whose memory base is
        // r16-r31 missed the packed-broadcast element table and was
        // rejected as `unsupported broadcast` even though the emitted
        // encoding was correct (`vaddps 508(%r16){1to16}, %zmm5, %zmm6` =
        // `62 f9 54 58 58 70 7f`). The scalar branch masked `& 7` at its
        // call site; extracting the pure map here fixes both branches and
        // keeps the EGPR index path (X4 lives in byte 2, outside the pp
        // mask) untouched.
        let (b_map, b_pp, b_w, b_op, vl_bytes) = if bytes.len() >= pi + 5 {
            (
                bytes[pi + 1] & 0x7,
                bytes[pi + 2] & 3,
                (bytes[pi + 2] >> 7) & 1,
                bytes[pi + 4],
                Self::evex_vl_bytes((bytes[pi + 3] >> 5) & 3),
            )
        } else {
            (0u8, 0u8, 0u8, 0u8, 0u32)
        };
        let scalar_class = Self::evex_scalar_bcst_class(b_map, b_pp, b_w, b_op);
        let packed_elem = Self::evex_packed_bcst_elem(b_map, b_pp, b_w, b_op);
        for op in ops {
            let (_, _, bcst, _) = op_decor(op);
            if !bcst {
                continue;
            }
            match (unwrap_indirect(op), scalar_class) {
                (Operand::Register(_), _) => {
                    return Err(format!("unsupported broadcast for `{mnemonic}'"));
                }
                (Operand::Memory(_), Some(class)) => {
                    return Err(format!("{} for `{stem}'", class));
                }
                (Operand::Memory(mem), None) => {
                    // Packed row: enforce the count law. `mem.broadcast`
                    // carries the syntax count (`{1to8}` -> 8); a count
                    // of 0 is the incomplete `{1to}` spelling, rejected
                    // with the same GAS message.
                    let count = mem.broadcast.unwrap_or(0);
                    let legal = packed_elem
                        .is_some_and(|elem| count > 0 && u32::from(count) * elem == vl_bytes);
                    if !legal {
                        return Err(format!("unsupported broadcast for `{stem}'"));
                    }
                }
                _ => {}
            }
        }
        if let Some(last) = ops.len().checked_sub(1) {
            for (i, op) in ops.iter().enumerate() {
                if i != last {
                    let (masked, zeroing, _, _) = op_decor(op);
                    if masked || zeroing {
                        return Err(format!("mask not on destination operand for `{mnemonic}'"));
                    }
                }
            }
        }
        Ok(())
    }

    /// AVX-512 (EVEX) mnemonic dispatch. Returns None for mnemonics that are
    /// not handled here so the caller can fall through to the VEX/legacy table.
    /// All encodings verified byte-for-byte against GNU as 2.42 (2026-08-12).
    fn try_encode_evex(&mut self, mnemonic: &str, ops: &[Operand]) -> Option<Result<(), String>> {
        let r = |res: Result<(), String>| {
            Some(res.map_err(|e| {
                if e == avx::SAE_UNSUPPORTED {
                    format!("{e} for `{mnemonic}'")
                } else if e == avx::SAE_AFTER_IMM {
                    // GAS 2.47 positional diagnostic for RC/SAE tokens on
                    // imm8-first forms: backtick-quoted mnemonic + colon.
                    format!("`{mnemonic}': {e}")
                } else if e == avx::REG_TYPE_MISMATCH {
                    // Mixed-width vector registers on a packed form.
                    format!("{e} for `{mnemonic}'")
                } else if e == avx::CMP_ARITY_MISMATCH
                    || e == avx::CMP_TYPE_MISMATCH
                    || e == avx::CMP_SIZE_MISMATCH
                {
                    // Compare-to-mask family: GAS stems every one of
                    // these with ` for `mnemonic'` (byte-probed).
                    format!("{e} for `{mnemonic}'")
                } else {
                    e
                }
            }))
        };
        // Packed/scalar VFPCLASS (including the AVX10.2 BF16 row and
        // x/y/z-pinned packed memory aliases) is EVEX-only and writes K.
        if let Some(params) = avx::vfpclass_params(mnemonic) {
            return r(self.encode_evex_vfpclass(ops, mnemonic, params));
        }
        // Packed-convert base names and their explicitly supported pinned
        // x/y/z aliases share the shape, EVEX length, tuple and SAE rules.
        if avx::vcvt_params(mnemonic).is_some() {
            return r(self.encode_evex_vcvt(ops, mnemonic));
        }
        // ---- AVX/AVX512 compare pseudo-ops (vcmpeqpd, vcmpneq_uqsd, ...) ----
        // Every k-dest compare alias routes here first: the predicate is
        // distilled from the mnemonic (GAS's alias table incl. the 12
        // explicit-suffix spellings), prepended as the imm8, and encoded
        // through the shared cmp-mask path. ph/sh (AVX512-FP16) are
        // EVEX-only and arrive with a k register by construction. The
        // legacy VEX vector-dest aliases (`vcmpeqps %xmm1, %xmm2, %xmm3`)
        // never reach this table (no k operand) and stay on the VEX path.
        if let Some((pred, suffix)) = Self::parse_avx_cmp_pseudo(mnemonic) {
            let (map, pp, w, scalar_tuple) = match suffix {
                "ps" => (1u8, 0u8, 0u8, 0u8),
                "pd" => (1, 1, 1, 0),
                "ss" => (1, 2, 0, 4),
                "sd" => (1, 3, 1, 8),
                // AVX512-FP16: packed ph is EVEX map3 pp0 W0 (oracle:
                // `62 f3 4c .. c2`); scalar sh is map3 F3 (pp2) with a
                // 2-byte memory tuple (oracle: `62 f3 4e .. c2`).
                "ph" => (3, 0, 0, 0),
                "sh" => (3, 2, 0, 2),
                _ => return None,
            };
            let mut full: Vec<Operand> = Vec::with_capacity(ops.len() + 1);
            full.push(Operand::Immediate(ImmediateValue::Integer(i64::from(pred))));
            full.extend_from_slice(ops);
            return r(self.encode_evex_cmp_mask(
                &full,
                mnemonic,
                map,
                pp,
                w,
                0xC2,
                avx::EvexSae::Sae,
                scalar_tuple,
            ));
        }
        match mnemonic {
            // ---- EVEX.NDS.512.66.0F: packed integer binary (W0=32-bit, W1=64-bit) ----
            "vpaddd" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xFE)),
            "vpaddq" => r(self.encode_evex_binary(ops, 1, 1, 1, 0xD4)),
            "vpaddb" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xFC)),
            "vpaddw" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xFD)),
            "vpaddsb" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xEC)),
            "vpaddsw" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xED)),
            "vpaddusb" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xDC)),
            "vpaddusw" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xDD)),
            "vpsubb" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xF8)),
            "vpsubw" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xF9)),
            "vpsubd" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xFA)),
            "vpsubq" => r(self.encode_evex_binary(ops, 1, 1, 1, 0xFB)),
            "vpsubsb" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xE8)),
            "vpsubsw" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xE9)),
            "vpsubusb" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xD8)),
            "vpsubusw" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xD9)),
            "vpavgb" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xE0)),
            "vpavgw" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xE3)),
            "vpsadbw" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xF6)),
            "vpmaddwd" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xF5)),
            "vpmullw" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xD5)),
            "vpmulhw" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xE5)),
            "vpmulhuw" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xE4)),
            "vpmuludq" => r(self.encode_evex_binary(ops, 1, 1, 1, 0xF4)),
            "vpmulld" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x40)),
            "vpmullq" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x40)),
            // vpcmpeq*/vpcmpgt* are NOT encoded here: their mask-dest forms are
            // dispatched by the dedicated alias arm further down (which also
            // rejects zmm vector-dest compares like GAS), and their xmm/ymm
            // vector-dest forms never reach this table (no k/zmm operand) and
            // are handled by the VEX table instead. The old arms here shadowed
            // that alias arm, so `vpcmpeqw %k1, %zmm2, %zmm3` was mis-encoded
            // as a vector-dest compare.
            "vpmaxub" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xDE)),
            "vpminub" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xDA)),
            "vpmaxuw" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x3E)),
            "vpminuw" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x3A)),
            "vpmaxsb" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x3C)),
            "vpminsb" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x38)),
            "vpmaxsw" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xEE)),
            "vpminsw" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xEA)),
            "vpmaxsd" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x3D)),
            "vpminsd" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x39)),
            "vpmaxud" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x3F)),
            "vpminud" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x3B)),
            "vpmaxsq" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x3D)),
            "vpminsq" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x39)),
            "vpmaxuq" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x3F)),
            "vpminuq" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x3B)),
            "vpxord" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xEF)),
            "vpxorq" => r(self.encode_evex_binary(ops, 1, 1, 1, 0xEF)),
            "vpandd" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xDB)),
            "vpandq" => r(self.encode_evex_binary(ops, 1, 1, 1, 0xDB)),
            "vpandnd" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xDF)),
            "vpandnq" => r(self.encode_evex_binary(ops, 1, 1, 1, 0xDF)),
            "vpord" => r(self.encode_evex_binary(ops, 1, 1, 0, 0xEB)),
            "vporq" => r(self.encode_evex_binary(ops, 1, 1, 1, 0xEB)),
            "vpunpcklbw" => r(self.encode_evex_binary(ops, 1, 1, 0, 0x60)),
            "vpunpcklwd" => r(self.encode_evex_binary(ops, 1, 1, 0, 0x61)),
            "vpunpckldq" => r(self.encode_evex_binary(ops, 1, 1, 0, 0x62)),
            "vpunpcklqdq" => r(self.encode_evex_binary(ops, 1, 1, 1, 0x6C)),
            "vpunpckhbw" => r(self.encode_evex_binary(ops, 1, 1, 0, 0x68)),
            "vpunpckhwd" => r(self.encode_evex_binary(ops, 1, 1, 0, 0x69)),
            "vpunpckhdq" => r(self.encode_evex_binary(ops, 1, 1, 0, 0x6A)),
            "vpunpckhqdq" => r(self.encode_evex_binary(ops, 1, 1, 1, 0x6D)),
            "vpacksswb" => r(self.encode_evex_binary(ops, 1, 1, 0, 0x63)),
            "vpackuswb" => r(self.encode_evex_binary(ops, 1, 1, 0, 0x67)),
            "vpackssdw" => r(self.encode_evex_binary(ops, 1, 1, 0, 0x6B)),
            "vpackusdw" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x2B)),
            "vpmaddubsw" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x04)),
            "vpshufb" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x00)),
            "vpmulhrsw" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x0B)),
            // AVX-VNNI / AVX-VNNI-INT8 (EVEX.NDS.512.66.0F38)
            "vpdpbusd" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x50)),
            "vpdpbusds" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x51)),
            "vpdpwusd" => r(self.encode_evex_binary(ops, 2, 1, 0, 0xD2)),
            "vpdpwusds" => r(self.encode_evex_binary(ops, 2, 1, 0, 0xD3)),
            "vpdpwsud" => r(self.encode_evex_binary(ops, 2, 2, 0, 0xD2)),
            "vpdpwsuds" => r(self.encode_evex_binary(ops, 2, 2, 0, 0xD3)),
            "vpdpbssd" => r(self.encode_evex_binary(ops, 2, 3, 0, 0x50)),
            "vpdpbssds" => r(self.encode_evex_binary(ops, 2, 3, 0, 0x51)),
            "vpdpbsud" => r(self.encode_evex_binary(ops, 2, 2, 0, 0x50)),
            "vpdpbsuds" => r(self.encode_evex_binary(ops, 2, 2, 0, 0x51)),
            "vpdpbuud" => r(self.encode_evex_binary(ops, 2, 0, 0, 0x50)),
            "vpdpbuuds" => r(self.encode_evex_binary(ops, 2, 0, 0, 0x51)),
            "vpdpwuud" => r(self.encode_evex_binary(ops, 2, 0, 0, 0xD2)),
            "vpdpwuuds" => r(self.encode_evex_binary(ops, 2, 0, 0, 0xD3)),
            "vpdpwssd" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x52)),
            "vpdpwssds" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x53)),
            // AVX512-BF16 packed dot/pack rows. VDPBF16PS uses F3/52;
            // VCVTNE2PS2BF16 uses F2/72 (different PP despite adjacent maps).
            "vdpbf16ps" => r(self.encode_evex_binary(ops, 2, 2, 0, 0x52)),
            "vcvtne2ps2bf16" => r(self.encode_evex_binary(ops, 2, 3, 0, 0x72)),
            // AVX10.2 SM4 (EVEX.128/256/512.{F3,F2}.0F38.W0 DA): the EVEX
            // rows are part of the AVX10.2 conformance set (the older
            // "VEX.128/256 only" note in the SDM predates AVX10.2), and
            // GAS 2.47 encodes them — zmm (`vsm4key4 %zmm1,%zmm2,%zmm3` =
            // `62 f2 6e 48 da d9`), EGPR bases and xmm16+ spellings all
            // need them. No decorator is defined for these rows; GAS
            // rejects each with its own message (byte-probed):
            //   `{k}`/`{z}`     -> `unsupported masking for `vsm4key4''
            //   `{1toN}`        -> `unsupported broadcast for `vsm4key4''
            //   `{sae}`/`{r*-sae}` -> `unsupported static rounding/sae for
            //                          `vsm4rnds4'' (evex_sae_class has no
            //                          DA row, so apply_evex_sae rejects).
            // Width mismatches keep `register type mismatch` from the
            // shared packed gate. Low-register xmm/ymm spellings never
            // reach this arm: without zmm/EGPR/high-vector operands the
            // dispatcher prefers the shorter VEX.128/256 rows in the main
            // table (GAS emits VEX there too).
            "vsm4key4" => r(Self::evex_forbid_mask_bcst(mnemonic, ops)
                .and_then(|_| self.encode_evex_binary(ops, 2, 2, 0, 0xDA))),
            "vsm4rnds4" => r(Self::evex_forbid_mask_bcst(mnemonic, ops)
                .and_then(|_| self.encode_evex_binary(ops, 2, 3, 0, 0xDA))),
            // permutes (EVEX.NDS.66.0F38)
            "vpermd" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x36)),
            "vpermps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x16)),
            "vpermi2d" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x76)),
            "vpermt2d" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x7E)),
            "vpermi2q" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x76)),
            "vpermt2q" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x7E)),
            "vpermi2ps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x77)),
            "vpermt2ps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x7F)),
            "vpermi2pd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x77)),
            "vpermt2pd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x7F)),
            "vpermi2b" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x75)),
            // EVEX VSIB gathers: 2-operand (vsib-mem, dst {%k1-7}). The
            // 3-operand (mask, mem, dst) spellings stay on the VEX helper.
            "vgatherdps" => r(self.encode_evex_gather(ops, 0x92, 0)),
            "vgatherdpd" => r(self.encode_evex_gather(ops, 0x92, 1)),
            "vgatherqps" => r(self.encode_evex_gather(ops, 0x93, 0)),
            "vgatherqpd" => r(self.encode_evex_gather(ops, 0x93, 1)),
            "vpgatherdd" => r(self.encode_evex_gather(ops, 0x90, 0)),
            "vpgatherdq" => r(self.encode_evex_gather(ops, 0x90, 1)),
            "vpgatherqd" => r(self.encode_evex_gather(ops, 0x91, 0)),
            "vpgatherqq" => r(self.encode_evex_gather(ops, 0x91, 1)),
            "vpermt2b" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x7D)),
            "vpermi2w" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x75)),
            "vpermt2w" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x7D)),
            "vpermb" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x8D)),
            "vpermw" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x8D)),
            // EVEX.NDS.512.F3.0F38 (AVX-512BITALG/VPOPCNTDQ, unary)
            "vpopcntb" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x54)),
            "vpopcntw" => r(self.encode_evex_unary(ops, 2, 1, 1, 0x54)),
            "vpopcntd" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x55)),
            "vpopcntq" => r(self.encode_evex_unary(ops, 2, 1, 1, 0x55)),
            // FMA (EVEX.NDS.66.0F38, W1 for pd)
            "vfmadd132ps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x98)),
            "vfmadd132pd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x98)),
            "vfmadd213ps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0xA8)),
            "vfmadd213pd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0xA8)),
            "vfmadd231ps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0xB8)),
            "vfmadd231pd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0xB8)),
            "vfmsub132ps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x9A)),
            "vfmsub132pd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x9A)),
            "vfmsub213ps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0xAA)),
            "vfmsub213pd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0xAA)),
            "vfmsub231ps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0xBA)),
            "vfmsub231pd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0xBA)),
            "vfnmadd132ps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x9C)),
            "vfnmadd132pd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x9C)),
            "vfnmadd213ps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0xAC)),
            "vfnmadd213pd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0xAC)),
            "vfnmadd231ps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0xBC)),
            "vfnmadd231pd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0xBC)),
            "vfnmsub132ps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x9E)),
            "vfnmsub132pd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x9E)),
            "vfnmsub213ps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0xAE)),
            "vfnmsub213pd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0xAE)),
            "vfnmsub231ps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0xBE)),
            "vfnmsub231pd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0xBE)),
            "vfmaddsub132ps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x96)),
            "vfmaddsub132pd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x96)),
            "vfmaddsub213ps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0xA6)),
            "vfmaddsub213pd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0xA6)),
            "vfmaddsub231ps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0xB6)),
            "vfmaddsub231pd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0xB6)),
            "vfmsubadd132ps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x97)),
            "vfmsubadd132pd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x97)),
            "vfmsubadd213ps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0xA7)),
            "vfmsubadd213pd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0xA7)),
            "vfmsubadd231ps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0xB7)),
            "vfmsubadd231pd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0xB7)),
            // Scalar FMA rows (ss = packed opcode +1 with W0, sd = +1 with
            // W1; GAS 2.47: `vfmadd132ss %xmm1,%xmm2,%xmm3{%k7}` =
            // `62 f2 6d 0f 99 d9`, `{rn-sae}` accepted — Er class from
            // evex_sae_class; memory tuple is the ELEMENT (N=4 ss / 8 sd);
            // XMM-only via the shared scalar gate). Reached for masked,
            // `{r*-sae}`, and xmm16+ spellings; plain forms keep the VEX row.
            "vfmadd132ss" => r(self.encode_evex_binary_scalar(ops, 2, 1, 0, 0x99)),
            "vfmadd132sd" => r(self.encode_evex_binary_scalar(ops, 2, 1, 1, 0x99)),
            "vfmadd213ss" => r(self.encode_evex_binary_scalar(ops, 2, 1, 0, 0xA9)),
            "vfmadd213sd" => r(self.encode_evex_binary_scalar(ops, 2, 1, 1, 0xA9)),
            "vfmadd231ss" => r(self.encode_evex_binary_scalar(ops, 2, 1, 0, 0xB9)),
            "vfmadd231sd" => r(self.encode_evex_binary_scalar(ops, 2, 1, 1, 0xB9)),
            "vfmsub132ss" => r(self.encode_evex_binary_scalar(ops, 2, 1, 0, 0x9B)),
            "vfmsub132sd" => r(self.encode_evex_binary_scalar(ops, 2, 1, 1, 0x9B)),
            "vfmsub213ss" => r(self.encode_evex_binary_scalar(ops, 2, 1, 0, 0xAB)),
            "vfmsub213sd" => r(self.encode_evex_binary_scalar(ops, 2, 1, 1, 0xAB)),
            "vfmsub231ss" => r(self.encode_evex_binary_scalar(ops, 2, 1, 0, 0xBB)),
            "vfmsub231sd" => r(self.encode_evex_binary_scalar(ops, 2, 1, 1, 0xBB)),
            "vfnmadd132ss" => r(self.encode_evex_binary_scalar(ops, 2, 1, 0, 0x9D)),
            "vfnmadd132sd" => r(self.encode_evex_binary_scalar(ops, 2, 1, 1, 0x9D)),
            "vfnmadd213ss" => r(self.encode_evex_binary_scalar(ops, 2, 1, 0, 0xAD)),
            "vfnmadd213sd" => r(self.encode_evex_binary_scalar(ops, 2, 1, 1, 0xAD)),
            "vfnmadd231ss" => r(self.encode_evex_binary_scalar(ops, 2, 1, 0, 0xBD)),
            "vfnmadd231sd" => r(self.encode_evex_binary_scalar(ops, 2, 1, 1, 0xBD)),
            "vfnmsub132ss" => r(self.encode_evex_binary_scalar(ops, 2, 1, 0, 0x9F)),
            "vfnmsub132sd" => r(self.encode_evex_binary_scalar(ops, 2, 1, 1, 0x9F)),
            "vfnmsub213ss" => r(self.encode_evex_binary_scalar(ops, 2, 1, 0, 0xAF)),
            "vfnmsub213sd" => r(self.encode_evex_binary_scalar(ops, 2, 1, 1, 0xAF)),
            "vfnmsub231ss" => r(self.encode_evex_binary_scalar(ops, 2, 1, 0, 0xBF)),
            "vfnmsub231sd" => r(self.encode_evex_binary_scalar(ops, 2, 1, 1, 0xBF)),
            // FP binary (EVEX.NDS.66.0F, W1 for pd)
            "vaddpd" => r(self.encode_evex_binary(ops, 1, 1, 1, 0x58)),
            "vaddps" => r(self.encode_evex_binary(ops, 1, 0, 0, 0x58)),
            "vsubpd" => r(self.encode_evex_binary(ops, 1, 1, 1, 0x5C)),
            "vsubps" => r(self.encode_evex_binary(ops, 1, 0, 0, 0x5C)),
            "vmulpd" => r(self.encode_evex_binary(ops, 1, 1, 1, 0x59)),
            "vmulps" => r(self.encode_evex_binary(ops, 1, 0, 0, 0x59)),
            "vdivpd" => r(self.encode_evex_binary(ops, 1, 1, 1, 0x5E)),
            "vdivps" => r(self.encode_evex_binary(ops, 1, 0, 0, 0x5E)),
            "vminpd" => r(self.encode_evex_binary(ops, 1, 1, 1, 0x5D)),
            "vminps" => r(self.encode_evex_binary(ops, 1, 0, 0, 0x5D)),
            "vmaxpd" => r(self.encode_evex_binary(ops, 1, 1, 1, 0x5F)),
            "vmaxps" => r(self.encode_evex_binary(ops, 1, 0, 0, 0x5F)),
            "vandps" => r(self.encode_evex_binary(ops, 1, 0, 0, 0x54)),
            "vandpd" => r(self.encode_evex_binary(ops, 1, 1, 1, 0x54)),
            "vandnps" => r(self.encode_evex_binary(ops, 1, 0, 0, 0x55)),
            "vandnpd" => r(self.encode_evex_binary(ops, 1, 1, 1, 0x55)),
            "vorps" => r(self.encode_evex_binary(ops, 1, 0, 0, 0x56)),
            "vorpd" => r(self.encode_evex_binary(ops, 1, 1, 1, 0x56)),
            "vxorps" => r(self.encode_evex_binary(ops, 1, 0, 0, 0x57)),
            "vxorpd" => r(self.encode_evex_binary(ops, 1, 1, 1, 0x57)),
            // Scalar-FP binary rows take the ELEMENT-sized memory tuple
            // (N=4 for ss/W0, N=8 for sd/W1): EVEX compressed disp8 divides
            // the displacement by the element size, not the full vector VL
            // (`vsubss -512(%eax),...{k7}` disp8=-128, not -32 — GAS 2.47
            // byte-verified). The packed rows above keep the Full tuple.
            "vaddss" => r(self.encode_evex_binary_scalar(ops, 1, 2, 0, 0x58)),
            "vaddsd" => r(self.encode_evex_binary_scalar(ops, 1, 3, 1, 0x58)),
            "vsubss" => r(self.encode_evex_binary_scalar(ops, 1, 2, 0, 0x5C)),
            "vsubsd" => r(self.encode_evex_binary_scalar(ops, 1, 3, 1, 0x5C)),
            "vmulss" => r(self.encode_evex_binary_scalar(ops, 1, 2, 0, 0x59)),
            "vmulsd" => r(self.encode_evex_binary_scalar(ops, 1, 3, 1, 0x59)),
            "vdivss" => r(self.encode_evex_binary_scalar(ops, 1, 2, 0, 0x5E)),
            "vdivsd" => r(self.encode_evex_binary_scalar(ops, 1, 3, 1, 0x5E)),
            "vminss" => r(self.encode_evex_binary_scalar(ops, 1, 2, 0, 0x5D)),
            "vminsd" => r(self.encode_evex_binary_scalar(ops, 1, 3, 1, 0x5D)),
            "vmaxss" => r(self.encode_evex_binary_scalar(ops, 1, 2, 0, 0x5F)),
            "vmaxsd" => r(self.encode_evex_binary_scalar(ops, 1, 3, 1, 0x5F)),
            // Scalar sqrt and precision-convert EVEX rows: reached for
            // `{r*-sae}`/`{sae}`, xmm16+ and masked spellings (GAS 2.47:
            // vsqrtss {rn-sae} -> `62 f1 6e 18 51 d9`; vcvtsd2ss is
            // ER-capable (double->single rounds), vcvtss2sd takes bare
            // `{sae}` only (single->double is exact) — the classes live
            // in evex_sae_class keyed on (map, pp, opcode)).
            "vsqrtss" => r(self.encode_evex_binary_scalar(ops, 1, 2, 0, 0x51)),
            "vsqrtsd" => r(self.encode_evex_binary_scalar(ops, 1, 3, 1, 0x51)),
            "vcvtss2sd" => r(self.encode_evex_binary_scalar(ops, 1, 2, 0, 0x5A)),
            "vcvtsd2ss" => r(self.encode_evex_binary_scalar(ops, 1, 3, 1, 0x5A)),
            "vmovaps" => r(self.encode_evex_vmov(ops, 0, 0, 0x28, 0x29)),
            "vmovapd" => r(self.encode_evex_vmov(ops, 1, 1, 0x28, 0x29)),
            "vmovups" => r(self.encode_evex_vmov(ops, 0, 0, 0x10, 0x11)),
            "vmovupd" => r(self.encode_evex_vmov(ops, 1, 1, 0x10, 0x11)),
            // unary
            "vpabsb" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x1C)),
            "vpabsw" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x1D)),
            "vpabsd" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x1E)),
            "vpabsq" => r(self.encode_evex_unary(ops, 2, 1, 1, 0x1F)),
            "vsqrtpd" => r(self.encode_evex_unary(ops, 1, 1, 1, 0x51)),
            "vsqrtps" => r(self.encode_evex_unary(ops, 1, 0, 0, 0x51)),
            // AVX512ER approximate arithmetic (map2 0xC8/0xCA/0xCC):
            // ZMM-ONLY (no VL extension — every xmm/ymm spelling is
            // `operand size mismatch`), masks/z legal, memory Full or
            // {1toN} broadcast (count law via the distilled table), and
            // bare `{sae}` on the register form (rounding tokens rejected
            // — class from evex_sae_class). GAS 2.47 byte-probed.
            "vexp2ps" => r(Self::check_zmm_only("vexp2ps", ops)
                .and_then(|()| self.encode_evex_unary(ops, 2, 1, 0, 0xC8))),
            "vexp2pd" => r(Self::check_zmm_only("vexp2pd", ops)
                .and_then(|()| self.encode_evex_unary(ops, 2, 1, 1, 0xC8))),
            "vrcp28ps" => r(Self::check_zmm_only("vrcp28ps", ops)
                .and_then(|()| self.encode_evex_unary(ops, 2, 1, 0, 0xCA))),
            "vrcp28pd" => r(Self::check_zmm_only("vrcp28pd", ops)
                .and_then(|()| self.encode_evex_unary(ops, 2, 1, 1, 0xCA))),
            "vrsqrt28ps" => r(Self::check_zmm_only("vrsqrt28ps", ops)
                .and_then(|()| self.encode_evex_unary(ops, 2, 1, 0, 0xCC))),
            "vrsqrt28pd" => r(Self::check_zmm_only("vrsqrt28pd", ops)
                .and_then(|()| self.encode_evex_unary(ops, 2, 1, 1, 0xCC))),
            "vpmovzxbw" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x30)),
            "vpmovzxbd" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x31)),
            "vpmovzxbq" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x32)),
            "vpmovzxwd" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x33)),
            "vpmovzxwq" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x34)),
            "vpmovzxdq" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x35)),
            "vpmovsxbw" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x20)),
            "vpmovsxbd" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x21)),
            "vpmovsxbq" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x22)),
            "vpmovsxwd" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x23)),
            "vpmovsxwq" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x24)),
            "vpmovsxdq" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x25)),
            // imm8 shuffles (vvvv=1 fixed, GAS convention)
            "vpshufd" => r(self.encode_evex_imm2(ops, 1, 1, 0, 0x70)),
            "vpshuflw" => r(self.encode_evex_imm2(ops, 1, 3, 0, 0x70)),
            "vpshufhw" => r(self.encode_evex_imm2(ops, 1, 2, 0, 0x70)),
            // vpermq/vpermpd: the $imm form is EVEX.66.0F3A (map3, NDD
            // 0x00/0x01); the register-source VARIABLE form is
            // EVEX.66.0F38.W1 (0x36/0x16) and has NO memory spelling
            // (GAS: `operand type mismatch for 'vpermq'` — the shared
            // binary path rejects mem with that wording).
            "vpermq" => r(if matches!(ops.first(), Some(Operand::Immediate(_))) {
                self.encode_evex_imm2_ndd(ops, 3, 1, 1, 0x00)
            } else {
                self.encode_evex_binary(ops, 2, 1, 1, 0x36)
            }),
            "vpermpd" => r(if matches!(ops.first(), Some(Operand::Immediate(_))) {
                self.encode_evex_imm2_ndd(ops, 3, 1, 1, 0x01)
            } else {
                self.encode_evex_binary(ops, 2, 1, 1, 0x16)
            }),
            // AVX512BW byte/word blends + variable shifts (EVEX-only).
            // Word-granularity forms take no {1toN} broadcast.
            "vpblendmb" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x66)),
            "vpblendmw" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x66)),
            "vpsllvw" => r(Self::evex_forbid_broadcast("vpsllvw", ops)
                .and_then(|()| self.encode_evex_binary(ops, 2, 1, 1, 0x12))),
            "vpsrlvw" => r(Self::evex_forbid_broadcast("vpsrlvw", ops)
                .and_then(|()| self.encode_evex_binary(ops, 2, 1, 1, 0x10))),
            "vpsravw" => r(Self::evex_forbid_broadcast("vpsravw", ops)
                .and_then(|()| self.encode_evex_binary(ops, 2, 1, 1, 0x11))),
            // vmovss/vmovsd masked spellings (k-signal routes here; the
            // unmasked VEX forms stay on the VEX path, shorter): the
            // merge/load/store EVEX shapes with full opmask support.
            "vmovss" => r(self.encode_evex_scalarmov(ops, 1, 2, 0, 4, "vmovss")),
            "vmovsd" => r(self.encode_evex_scalarmov(ops, 1, 3, 1, 8, "vmovsd")),
            // AVX512-FP16 scalar move (EVEX.map5.F3.W0 10/11, Tuple1 N=2:
            // `vmovsh -256(%rdx), %xmm5` is disp8*2, byte-probed).
            "vmovsh" => r(self.encode_evex_scalarmov(ops, 5, 2, 0, 2, "vmovsh")),
            // VEX-native AVX2 dup/shuffles with EVEX.0F forms (EVEX.F2/F3.
            // 0F.W 12/16): full unary machinery (mem, {k}{z}; no broadcast).
            // vmovddup's memory tuple is length-dependent (GAS 2.47, Intel
            // SDM: the xmm form's operand is m64 — Tuple1, N=8 — while the
            // ymm/zmm forms read the full vector, N=32/64):
            //   `vmovddup -1024(%rdx),%xmm30` = disp8 0x80  (-128*8)
            //   `vmovddup -1024(%rdx),%ymm30` = disp8 0xe0  (-32*32)
            //   `vmovddup 128(%rdx),%xmm1{%k7}` = disp8 0x10 (16*8)
            "vmovddup" => {
                let n = if ops.iter().any(|op| {
                    matches!(op, Operand::Register(r) if r.name.to_lowercase().starts_with("zmm"))
                }) {
                    64
                } else if ops.iter().any(|op| {
                    matches!(op, Operand::Register(r) if r.name.to_lowercase().starts_with("ymm"))
                }) {
                    32
                } else {
                    8
                };
                r(self.encode_evex_unary_tuple1(ops, 1, 3, 1, 0x12, n))
            }
            "vmovshdup" => r(self.encode_evex_unary(ops, 1, 2, 0, 0x16)),
            "vmovsldup" => r(self.encode_evex_unary(ops, 1, 2, 0, 0x12)),
            // AVX512DQ vbroadcasti32x2 (EVEX.66.0F38.W0 59): register
            // sources broadcast an xmm pair; memory loads a fixed N=8
            // tuple (handled by the extended broadcast-mem table).
            "vbroadcasti32x2" => {
                let (_, sae) = Self::peel_evex_sae(ops);
                if let Err(e) = Self::apply_evex_sae(sae, avx::EvexSae::None, 0) {
                    return r(Err(e));
                }
                if let Err(e) = Self::evex_forbid_broadcast("vbroadcasti32x2", ops) {
                    return Some(Err(e));
                }
                if let Err(e) = avx::check_broadcast_shape("vbroadcasti32x2", ops, true) {
                    return Some(Err(e));
                }
                match &ops[0] {
                    Operand::Register(_) => r(self.encode_evex_unary(ops, 2, 1, 0, 0x59)),
                    _ => r(self.encode_evex_broadcast_mem(ops, 0x59, 0)),
                }
            }
            "vbroadcastf32x2" => {
                let (_, sae) = Self::peel_evex_sae(ops);
                if let Err(e) = Self::apply_evex_sae(sae, avx::EvexSae::None, 0) {
                    return r(Err(e));
                }
                if let Err(e) = Self::evex_forbid_broadcast("vbroadcastf32x2", ops) {
                    return Some(Err(e));
                }
                if let Err(e) = avx::check_broadcast_shape("vbroadcastf32x2", ops, true) {
                    return Some(Err(e));
                }
                match &ops[0] {
                    Operand::Register(_) => r(self.encode_evex_unary(ops, 2, 1, 0, 0x19)),
                    _ => r(self.encode_evex_broadcast_mem(ops, 0x19, 0)),
                }
            }
            // AVX512F reciprocal/sqrt-14 (EVEX.0F38.W 4C/4E; opcodes
            // shared by ps/pd — W selects). Full unary machinery: mem,
            // {1toN} broadcast, {k}{z}.
            "vrcp14ps" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x4C)),
            "vrcp14pd" => r(self.encode_evex_unary(ops, 2, 1, 1, 0x4C)),
            "vrsqrt14ps" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x4E)),
            "vrsqrt14pd" => r(self.encode_evex_unary(ops, 2, 1, 1, 0x4E)),
            // AVX512F expand/compress (EVEX.66.0F 88/8A): the register
            // stays in ModRM.reg for both directions; half-mem tuples.
            "vexpandps" => r(self.encode_evex_expandcompress(ops, 0, 0x88, false)),
            "vexpandpd" => r(self.encode_evex_expandcompress(ops, 1, 0x88, false)),
            "vcompressps" => r(self.encode_evex_expandcompress(ops, 0, 0x8A, true)),
            "vcompresspd" => r(self.encode_evex_expandcompress(ops, 1, 0x8A, true)),
            // AVX512F/DQ/BW vptestm* → k-destination compares. pp 66 for
            // the m{d,q,b,w} set, F3 for the nm{d,q,b,w} set; opcodes
            // 27 (d/q) / 26 (b/w), W selects q/w.
            "vptestmd" => r(self.encode_evex_ktest(ops, 1, 0, 0x27)),
            "vptestmq" => r(self.encode_evex_ktest(ops, 1, 1, 0x27)),
            "vptestnmd" => r(self.encode_evex_ktest(ops, 2, 0, 0x27)),
            "vptestnmq" => r(self.encode_evex_ktest(ops, 2, 1, 0x27)),
            "vptestmb" => r(self.encode_evex_ktest(ops, 1, 0, 0x26)),
            "vptestmw" => r(self.encode_evex_ktest(ops, 1, 1, 0x26)),
            "vptestnmb" => r(self.encode_evex_ktest(ops, 2, 0, 0x26)),
            "vptestnmw" => r(self.encode_evex_ktest(ops, 2, 1, 0x26)),
            // AVX512F/DQ/BW vpmov* down-conversions (EVEX.F3.0F38.W0
            // 10-35, distill-verified): ModRM.reg = wide source, r/m =
            // narrow destination, LL from the source, N = lanes*elem.
            "vpmovwb" => r(self.encode_evex_narrow(ops, 0x30, 2, false)),
            "vpmovswb" => r(self.encode_evex_narrow(ops, 0x20, 2, false)),
            "vpmovuswb" => r(self.encode_evex_narrow(ops, 0x10, 2, false)),
            "vpmovdb" => r(self.encode_evex_narrow(ops, 0x31, 1, false)),
            "vpmovsdb" => r(self.encode_evex_narrow(ops, 0x21, 1, false)),
            "vpmovusdb" => r(self.encode_evex_narrow(ops, 0x11, 1, false)),
            "vpmovqb" => r(self.encode_evex_narrow(ops, 0x32, 1, true)),
            "vpmovsqb" => r(self.encode_evex_narrow(ops, 0x22, 1, true)),
            "vpmovusqb" => r(self.encode_evex_narrow(ops, 0x12, 1, true)),
            "vpmovqw" => r(self.encode_evex_narrow(ops, 0x34, 2, true)),
            "vpmovsqw" => r(self.encode_evex_narrow(ops, 0x24, 2, true)),
            "vpmovusqw" => r(self.encode_evex_narrow(ops, 0x14, 2, true)),
            "vpmovdw" => r(self.encode_evex_narrow(ops, 0x33, 2, false)),
            "vpmovsdw" => r(self.encode_evex_narrow(ops, 0x23, 2, false)),
            "vpmovusdw" => r(self.encode_evex_narrow(ops, 0x13, 2, false)),
            "vpmovqd" => r(self.encode_evex_narrow(ops, 0x35, 4, true)),
            "vpmovsqd" => r(self.encode_evex_narrow(ops, 0x25, 4, true)),
            "vpmovusqd" => r(self.encode_evex_narrow(ops, 0x15, 4, true)),
            // AVX512F 3src+imm shuffles (map3): no broadcast, no xmm
            // forms (AVX512F-only — the 128-bit VL forms must reject to
            // keep the GAS-standalone line parity; imm out of range or
            // xmm width is GAS's `operand size mismatch`).
            // vshuff32x4/f64x2/shufi* (map3 23/43): mem {1toN} IS legal in
            // GAS 2.47 (byte-probed: `vshuff32x4 $123, (%rcx){1to8},
            // %ymm29, %ymm30` assembles with the broadcast bit set, elem
            // = 4/8 by row). The old blanket `evex_forbid_broadcast` was a
            // false reject of every testsuite broadcast row; the count is
            // now validated centrally against the distilled elem table.
            "vshuff32x4" => r(self.encode_evex_shuffle32x4(ops, 0, 0x23, "vshuff32x4")),
            "vshuff64x2" => r(self.encode_evex_shuffle32x4(ops, 1, 0x23, "vshuff64x2")),
            "vshufi32x4" => r(self.encode_evex_shuffle32x4(ops, 0, 0x43, "vshufi32x4")),
            "vshufi64x2" => r(self.encode_evex_shuffle32x4(ops, 1, 0x43, "vshufi64x2")),
            // AVX512BW vdbpsadbw (map3 W0 42): same rm-first placement as
            // the 3src+imm family, broadcast-free.
            "vdbpsadbw" => r(Self::evex_forbid_broadcast("vdbpsadbw", ops)
                .and_then(|()| self.encode_evex_3src_imm(ops, 3, 1, 0, 0x42, false))),
            // AVX512F vcvtps2ph: the imm8-first convert (EVEX + VEX).
            "vcvtps2ph" => r(self.encode_evex_vcvtps2ph(ops)),
            // vpermilp*: the $imm form is EVEX.66.0F3A (map3, 0x05/0x04,
            // vvvv=1 — no variable-count form), the register-source form is
            // EVEX.66.0F38 (map2, 0x0D/0x0C) — same shape split as the VEX
            // arms. Dispatch on the FIRST operand: an imm8 first means the
            // AT&T 3-op spelling `$imm, src, dst`.
            "vpermilpd" => r(if matches!(ops.first(), Some(Operand::Immediate(_))) {
                self.encode_evex_imm2(ops, 3, 1, 1, 0x05)
            } else {
                self.encode_evex_binary(ops, 2, 1, 1, 0x0D)
            }),
            "vpermilps" => r(if matches!(ops.first(), Some(Operand::Immediate(_))) {
                self.encode_evex_imm2(ops, 3, 1, 0, 0x04)
            } else {
                self.encode_evex_binary(ops, 2, 1, 0, 0x0C)
            }),
            // AVX512CD conflict detection (unary, vvvv=1; W selects d/q).
            "vpconflictd" => r(self.encode_evex_unary(ops, 2, 1, 0, 0xC4)),
            "vpconflictq" => r(self.encode_evex_unary(ops, 2, 1, 1, 0xC4)),
            // shifts: $imm takes the imm8 group path (ModRM.reg = /2 /4 /6),
            // otherwise the count sits in an xmm/m128 r/m (ModRM.reg = dst).
            "vpsllw" => r(self.encode_evex_shift(mnemonic, ops, 0, 0xF1, 0x71, 6)),
            "vpslld" => r(self.encode_evex_shift(mnemonic, ops, 0, 0xF2, 0x72, 6)),
            "vpsllq" => r(self.encode_evex_shift(mnemonic, ops, 1, 0xF3, 0x73, 6)),
            "vpsrlw" => r(self.encode_evex_shift(mnemonic, ops, 0, 0xD1, 0x71, 2)),
            "vpsrld" => r(self.encode_evex_shift(mnemonic, ops, 0, 0xD2, 0x72, 2)),
            "vpsrlq" => r(self.encode_evex_shift(mnemonic, ops, 1, 0xD3, 0x73, 2)),
            "vpsraw" => r(self.encode_evex_shift(mnemonic, ops, 0, 0xE1, 0x71, 4)),
            "vpsrad" => r(self.encode_evex_shift(mnemonic, ops, 0, 0xE2, 0x72, 4)),
            "vpsraq" => r(self.encode_evex_shift(mnemonic, ops, 1, 0xE2, 0x72, 4)),
            // Whole-vector byte shifts share the 0F.73 shift group:
            // VPSLLDQ is /7, VPSRLDQ is /3 (W0; no opmask/broadcast).
            "vpslldq" => r(Self::evex_forbid_mask_bcst(mnemonic, ops)
                .and_then(|_| self.encode_evex_shift_imm(ops, 0, 0x73, 7))),
            "vpsrldq" => r(Self::evex_forbid_mask_bcst(mnemonic, ops)
                .and_then(|_| self.encode_evex_shift_imm(ops, 0, 0x73, 3))),
            // 3-source + imm8 (AT&T: $imm, src2, src1, dst)
            "vpternlogd" => r(self.encode_evex_3src_imm(ops, 3, 1, 0, 0x25, false)),
            "vpternlogq" => r(self.encode_evex_3src_imm(ops, 3, 1, 1, 0x25, false)),
            "vpalignr" => r(self.encode_evex_3src_imm(ops, 3, 1, 0, 0x0F, false)),
            "vpclmulqdq" => r(self.encode_evex_3src_imm(ops, 3, 1, 0, 0x44, false)),
            // GFNI at 512 bits, on the upper registers, masked, or with a
            // broadcast matrix: EVEX.66.0F3A.W1 CE/CF ib for the affine
            // transforms (`{1to8}`: the matrix is a qword), EVEX.66.0F38.W0
            // CF for the byte multiply. The VEX rows below serve the rest.
            "vgf2p8affineqb" => r(self.encode_evex_3src_imm(ops, 3, 1, 1, 0xCE, false)),
            "vgf2p8affineinvqb" => r(self.encode_evex_3src_imm(ops, 3, 1, 1, 0xCF, false)),
            "vgf2p8mulb" => r(self.encode_evex_binary(ops, 2, 1, 0, 0xCF)),
            // VAES rounds: EVEX.128/256/512.66.0F38.W0 DC..DF. xmm/ymm0-15
            // without masking take the shorter VEX encoding in the table
            // below; zmm, ymm16-31, and masked forms land here. The ISA has
            // no opmask/broadcast forms for VAES (GNU as rejects them).
            "vaesenc" => r(Self::evex_forbid_mask_bcst(mnemonic, ops)
                .and_then(|_| self.encode_evex_binary(ops, 2, 1, 0, 0xDC))),
            "vaesenclast" => r(Self::evex_forbid_mask_bcst(mnemonic, ops)
                .and_then(|_| self.encode_evex_binary(ops, 2, 1, 0, 0xDD))),
            "vaesdec" => r(Self::evex_forbid_mask_bcst(mnemonic, ops)
                .and_then(|_| self.encode_evex_binary(ops, 2, 1, 0, 0xDE))),
            "vaesdeclast" => r(Self::evex_forbid_mask_bcst(mnemonic, ops)
                .and_then(|_| self.encode_evex_binary(ops, 2, 1, 0, 0xDF))),
            "vinserti32x4" => r(self.encode_evex_insert_lane(ops, mnemonic, 0, 0x38)),
            "vinserti64x2" => r(self.encode_evex_insert_lane(ops, mnemonic, 1, 0x38)),
            "vinserti32x8" => r(self.encode_evex_insert_lane(ops, mnemonic, 0, 0x3A)),
            "vinserti64x4" => r(self.encode_evex_insert_lane(ops, mnemonic, 1, 0x3A)),
            "vinsertf32x4" => r(self.encode_evex_insert_lane(ops, mnemonic, 0, 0x18)),
            "vinsertf64x2" => r(self.encode_evex_insert_lane(ops, mnemonic, 1, 0x18)),
            "vinsertf32x8" => r(self.encode_evex_insert_lane(ops, mnemonic, 0, 0x1A)),
            "vinsertf64x4" => r(self.encode_evex_insert_lane(ops, mnemonic, 1, 0x1A)),
            "vpshldw" => r(self.encode_evex_3src_imm(ops, 3, 1, 1, 0x70, false)),
            "vpshrdw" => r(self.encode_evex_3src_imm(ops, 3, 1, 1, 0x72, false)),
            "vpshldd" => r(self.encode_evex_3src_imm(ops, 3, 1, 0, 0x71, false)),
            "vpshrdd" => r(self.encode_evex_3src_imm(ops, 3, 1, 0, 0x73, false)),
            "vpshldq" => r(self.encode_evex_3src_imm(ops, 3, 1, 1, 0x71, false)),
            "vpshrdq" => r(self.encode_evex_3src_imm(ops, 3, 1, 1, 0x73, false)),
            // AVX512VBMI2 variable funnel shifts (0F38, pp=66):
            // AT&T (r/m source, vvvv source, destination), with D/Q
            // broadcasts permitted and the word forms full-vector only.
            "vpshldvw" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x70)),
            "vpshrdvw" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x72)),
            "vpshldvd" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x71)),
            "vpshrdvd" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x73)),
            "vpshldvq" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x71)),
            "vpshrdvq" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x73)),
            // extract with imm8 (GAS: ModRM.reg=src, r/m=dst)
            "vextracti32x4" => r(self.encode_evex_extract_lane(ops, mnemonic, 0, 0x39)),
            "vextracti64x2" => r(self.encode_evex_extract_lane(ops, mnemonic, 1, 0x39)),
            "vextracti32x8" => r(self.encode_evex_extract_lane(ops, mnemonic, 0, 0x3B)),
            "vextracti64x4" => r(self.encode_evex_extract_lane(ops, mnemonic, 1, 0x3B)),
            "vextractf32x4" => r(self.encode_evex_extract_lane(ops, mnemonic, 0, 0x19)),
            "vextractf64x2" => r(self.encode_evex_extract_lane(ops, mnemonic, 1, 0x19)),
            "vextractf32x8" => r(self.encode_evex_extract_lane(ops, mnemonic, 0, 0x1B)),
            "vextractf64x4" => r(self.encode_evex_extract_lane(ops, mnemonic, 1, 0x1B)),
            // compare-to-mask (ModRM.reg = k-dest). The scalar rows and the
            // FP16/BF16 compares are byte-probed against GAS 2.47:
            //   ss: EVEX.128.F3.0F.W0 C2 (tuple 4)   sd: EVEX.128.F2.0F.W1 C2 (tuple 8)
            //   ph: EVEX.map3.pp0.W0 C2 (packed, {sae} at 512-bit only)
            //   sh: EVEX.map3.F3.W0  C2 (scalar, tuple 2, no {1toN})
            //   bf16: EVEX.map3.F2.W0 C2 (packed, no {sae}; {1toN} IS legal)
            "vpcmpb" => {
                r(self.encode_evex_cmp_mask(ops, mnemonic, 3, 1, 0, 0x3F, avx::EvexSae::None, 0))
            }
            "vpcmpub" => {
                r(self.encode_evex_cmp_mask(ops, mnemonic, 3, 1, 0, 0x3E, avx::EvexSae::None, 0))
            }
            "vpcmpw" => {
                r(self.encode_evex_cmp_mask(ops, mnemonic, 3, 1, 1, 0x3F, avx::EvexSae::None, 0))
            }
            "vpcmpuw" => {
                r(self.encode_evex_cmp_mask(ops, mnemonic, 3, 1, 1, 0x3E, avx::EvexSae::None, 0))
            }
            "vpcmpd" => {
                r(self.encode_evex_cmp_mask(ops, mnemonic, 3, 1, 0, 0x1F, avx::EvexSae::None, 0))
            }
            "vpcmpud" => {
                r(self.encode_evex_cmp_mask(ops, mnemonic, 3, 1, 0, 0x1E, avx::EvexSae::None, 0))
            }
            "vpcmpq" => {
                r(self.encode_evex_cmp_mask(ops, mnemonic, 3, 1, 1, 0x1F, avx::EvexSae::None, 0))
            }
            "vpcmpuq" => {
                r(self.encode_evex_cmp_mask(ops, mnemonic, 3, 1, 1, 0x1E, avx::EvexSae::None, 0))
            }
            "vpshufbitqmb" => r(self.encode_evex_cmp_mask_nimm(ops, 2, 1, 0, 0x8F)),
            // EVEX packed/scalar compare-to-mask (same layout, opcode C2).
            "vcmpps" => {
                r(self.encode_evex_cmp_mask(ops, mnemonic, 1, 0, 0, 0xC2, avx::EvexSae::Sae, 0))
            }
            "vcmppd" => {
                r(self.encode_evex_cmp_mask(ops, mnemonic, 1, 1, 1, 0xC2, avx::EvexSae::Sae, 0))
            }
            "vcmpss" => {
                r(self.encode_evex_cmp_mask(ops, mnemonic, 1, 2, 0, 0xC2, avx::EvexSae::Sae, 4))
            }
            "vcmpsd" => {
                r(self.encode_evex_cmp_mask(ops, mnemonic, 1, 3, 1, 0xC2, avx::EvexSae::Sae, 8))
            }
            "vcmpph" => {
                r(self.encode_evex_cmp_mask(ops, mnemonic, 3, 0, 0, 0xC2, avx::EvexSae::Sae, 0))
            }
            "vcmpsh" => {
                r(self.encode_evex_cmp_mask(ops, mnemonic, 3, 2, 0, 0xC2, avx::EvexSae::Sae, 2))
            }
            "vcmpbf16" => {
                r(self.encode_evex_cmp_mask(ops, mnemonic, 3, 3, 0, 0xC2, avx::EvexSae::None, 0))
            }
            "vcvtps2dq" => r(self.encode_evex_vcvt(ops, "vcvtps2dq")),
            // AVX512-FP16/BF16 converts: register forms + unambiguous memory
            // forms (Narrow mem->ymm m512, Wide/Wide4/Same full grammar).
            // The x/y/z-pinned memory spellings and the scalar sh rows are
            // the documented follow-up.
            "vcvtw2ph" | "vcvtuw2ph" | "vcvtph2w" | "vcvtph2uw" | "vcvtdq2ph" | "vcvtudq2ph"
            | "vcvtps2phx" | "vcvtneps2bf16" | "vcvtqq2ph" | "vcvtuqq2ph" | "vcvtpd2ph"
            | "vcvtph2dq" | "vcvtph2udq" | "vcvtph2pd" | "vcvtph2psx" | "vcvtph2qq"
            | "vcvtph2uqq" | "vcvttph2dq" | "vcvttph2udq" | "vcvttph2qq" | "vcvttph2uqq"
            | "vcvttph2w" | "vcvttph2uw" => r(self.encode_evex_vcvt(ops, mnemonic)),
            // ---- AVX512DQ/F scalar-control family + the VEX-native
            // shuffles/unpacks with EVEX forms. Opcode tables distilled
            // from GAS 2.47 via scripts/distill_evex_opcodes.py; the
            // decorator matrix (SAE placement classes, broadcast
            // (non-)support per family) was probed per form.
            // vshufp* (EVEX.66.0F.W0/W1 C6 /r ib) and vunpck* (EVEX.66.0F
            // 14/15 /r): mem {1toN} IS legal in GAS 2.47 (byte-probed:
            // `vshufpd $123, (%rcx){1to2}, %xmm29, %xmm30` assembles with
            // the broadcast bit set, elem = 8; same for vunpcklps {1to4}).
            // The count is validated centrally against the distilled elem
            // table; the old blanket forbid was a false reject of every
            // broadcast row. No SAE on any of these rows.
            "vshufpd" => r(self.encode_evex_3src_imm(ops, 1, 1, 1, 0xC6, false)),
            "vshufps" => r(self.encode_evex_3src_imm(ops, 1, 0, 0, 0xC6, false)),
            "vunpcklpd" => r(self.encode_evex_binary(ops, 1, 1, 1, 0x14)),
            "vunpckhpd" => r(self.encode_evex_binary(ops, 1, 1, 1, 0x15)),
            "vunpcklps" => r(self.encode_evex_binary(ops, 1, 0, 0, 0x14)),
            "vunpckhps" => r(self.encode_evex_binary(ops, 1, 0, 0, 0x15)),
            // valign* (EVEX.66.0F3A.W0/W1 03 /r ib — NDS 3src+imm8): mem
            // {1toN} is legal (testsuite avx512f_vl.s); handled by the
            // shared 3src path.
            "valignd" => r(self.encode_evex_3src_imm(ops, 3, 1, 0, 0x03, false)),
            "valignq" => r(self.encode_evex_3src_imm(ops, 3, 1, 1, 0x03, false)),
            // vgetmant (EVEX.66.0F3A.W0/W1 26 /r ib; scalar 27 LIG): no SAE
            // (the imm8 fully controls the operation), mem {1toN} allowed.
            "vgetmantps" => r(self.encode_evex_imm2_sae(ops, 3, 1, 0, 0x26)),
            "vgetmantpd" => r(self.encode_evex_imm2_sae(ops, 3, 1, 1, 0x26)),
            "vgetmantss" => r(self.encode_evex_3src_imm_sae(ops, 3, 1, 0, 0x27, false, true)),
            "vgetmantsd" => r(self.encode_evex_3src_imm_sae(ops, 3, 1, 1, 0x27, false, true)),
            // vfixupimm (0F3A 54 packed / 55 scalar): bare `{sae}` after
            // the imm8, zmm-only packed / xmm-only scalar (GAS-probed:
            // `vfixupimmpd $0xab,{sae},%zmm28,..` = 62 03 95 10 54 f4 ab;
            // RC tokens are "unsupported static rounding/sae").
            "vfixupimmps" => r(self.encode_evex_3src_imm_sae(ops, 3, 1, 0, 0x54, false, false)),
            "vfixupimmpd" => r(self.encode_evex_3src_imm_sae(ops, 3, 1, 1, 0x54, false, false)),
            "vfixupimmss" => r(self.encode_evex_3src_imm_sae(ops, 3, 1, 0, 0x55, false, true)),
            "vfixupimmsd" => r(self.encode_evex_3src_imm_sae(ops, 3, 1, 1, 0x55, false, true)),
            // vrange (0F3A 50 packed 3src / 51 scalar): same SAE law as
            // vfixupimm (bare {sae} only; the imm8 low bits carry RC).
            "vrangeps" => r(self.encode_evex_3src_imm_sae(ops, 3, 1, 0, 0x50, false, false)),
            "vrangepd" => r(self.encode_evex_3src_imm_sae(ops, 3, 1, 1, 0x50, false, false)),
            "vrangess" => r(self.encode_evex_3src_imm_sae(ops, 3, 1, 0, 0x51, false, true)),
            "vrangesd" => r(self.encode_evex_3src_imm_sae(ops, 3, 1, 1, 0x51, false, true)),
            // AVX10.2 vminmax (map3 0x52; pp/W per element type: ps=pp1/W0,
            // pd=pp1/W1, ph=pp0/W0, bf16=pp3/W0). Same ($imm8, vvvv, rm, dst)
            // shape as vrange; masks/z/memory legal; bcst {1toN} legal with
            // the count law from the distilled table; NO SAE (positional
            // reject handled by the 3src path); imm8 is UNSIGNED 0..=255 —
            // GAS rejects `$-1` here, unlike the signed-tolerant vpternlog/
            // vrange rows (byte-probed).
            "vminmaxps" => r(Self::check_imm8_unsigned("vminmaxps", ops)
                .and_then(|()| self.encode_evex_3src_imm(ops, 3, 1, 0, 0x52, false))),
            "vminmaxpd" => r(Self::check_imm8_unsigned("vminmaxpd", ops)
                .and_then(|()| self.encode_evex_3src_imm(ops, 3, 1, 1, 0x52, false))),
            "vminmaxph" => r(Self::check_imm8_unsigned("vminmaxph", ops)
                .and_then(|()| self.encode_evex_3src_imm(ops, 3, 0, 0, 0x52, false))),
            "vminmaxbf16" => r(Self::check_imm8_unsigned("vminmaxbf16", ops)
                .and_then(|()| self.encode_evex_3src_imm(ops, 3, 3, 0, 0x52, false))),
            // vreduce (0F3A 56 packed 2src / 57 scalar 3src).
            "vreduceps" => r(self.encode_evex_imm2_sae(ops, 3, 1, 0, 0x56)),
            "vreducepd" => r(self.encode_evex_imm2_sae(ops, 3, 1, 1, 0x56)),
            "vreducess" => r(self.encode_evex_3src_imm_sae(ops, 3, 1, 0, 0x57, false, true)),
            "vreducesd" => r(self.encode_evex_3src_imm_sae(ops, 3, 1, 1, 0x57, false, true)),
            // vrndscale (0F3A 08/09 packed 2src / 0A/0B scalar 3src).
            "vrndscaleps" => r(self.encode_evex_imm2_sae(ops, 3, 1, 0, 0x08)),
            "vrndscalepd" => r(self.encode_evex_imm2_sae(ops, 3, 1, 1, 0x09)),
            // ---- AVX512-FP16 (GAS 2.47.20260726; the 2026 binutils places
            // packed arithmetic in EVEX map 5 and FMA/specials in map 6 —
            // every (map,pp,W,opcode) below is byte-distilled from the
            // oracle, none from the SDM). Packed ph is map5.pp0; scalar sh
            // is map5.pp2 (F3) with a 2-byte Tuple1 memory form. ----
            "vaddph" => r(self.encode_evex_binary(ops, 5, 0, 0, 0x58)),
            "vmulph" => r(self.encode_evex_binary(ops, 5, 0, 0, 0x59)),
            "vsubph" => r(self.encode_evex_binary(ops, 5, 0, 0, 0x5C)),
            "vminph" => r(self.encode_evex_binary(ops, 5, 0, 0, 0x5D)),
            "vdivph" => r(self.encode_evex_binary(ops, 5, 0, 0, 0x5E)),
            "vmaxph" => r(self.encode_evex_binary(ops, 5, 0, 0, 0x5F)),
            // vsqrtph: Er-class at zmm exactly like vsqrtps — `{rn-sae}..
            // {rz-sae}` accepted at 512-bit (L'L=RC, b'=1), bare `{sae}`
            // and every sub-512 spelling rejected (GAS 2.47 byte-probed,
            // stable on 2.44).
            "vsqrtph" => r(self.encode_evex_unary(ops, 5, 0, 0, 0x51)),
            "vaddsh" => r(self.encode_evex_binary_scalar_elem(ops, 5, 2, 0, 0x58, 2)),
            "vmulsh" => r(self.encode_evex_binary_scalar_elem(ops, 5, 2, 0, 0x59, 2)),
            "vsubsh" => r(self.encode_evex_binary_scalar_elem(ops, 5, 2, 0, 0x5C, 2)),
            "vminsh" => r(self.encode_evex_binary_scalar_elem(ops, 5, 2, 0, 0x5D, 2)),
            "vdivsh" => r(self.encode_evex_binary_scalar_elem(ops, 5, 2, 0, 0x5E, 2)),
            "vmaxsh" => r(self.encode_evex_binary_scalar_elem(ops, 5, 2, 0, 0x5F, 2)),
            "vsqrtsh" => r(self.encode_evex_binary_scalar_elem(ops, 5, 2, 0, 0x51, 2)),
            // FP16 FMA (map6.pp1; ph = even opcodes, sh = odd). NOTE:
            // vfmaddsub/vfmsubadd have NO scalar sh form (GAS-probed;
            // same as AVX's packed-only fmaddsub) — a `vfmaddsub132sh`
            // arm would silently encode vfnmsub132sh's opcode.
            "vfmaddsub132ph" => r(self.encode_evex_binary(ops, 6, 1, 0, 0x96)),
            "vfmsubadd132ph" => r(self.encode_evex_binary(ops, 6, 1, 0, 0x97)),
            "vfmadd132ph" => r(self.encode_evex_binary(ops, 6, 1, 0, 0x98)),
            "vfmsub132ph" => r(self.encode_evex_binary(ops, 6, 1, 0, 0x9A)),
            "vfnmadd132ph" => r(self.encode_evex_binary(ops, 6, 1, 0, 0x9C)),
            "vfnmsub132ph" => r(self.encode_evex_binary(ops, 6, 1, 0, 0x9E)),
            "vfmaddsub213ph" => r(self.encode_evex_binary(ops, 6, 1, 0, 0xA6)),
            "vfmsubadd213ph" => r(self.encode_evex_binary(ops, 6, 1, 0, 0xA7)),
            "vfmadd213ph" => r(self.encode_evex_binary(ops, 6, 1, 0, 0xA8)),
            "vfmsub213ph" => r(self.encode_evex_binary(ops, 6, 1, 0, 0xAA)),
            "vfnmadd213ph" => r(self.encode_evex_binary(ops, 6, 1, 0, 0xAC)),
            "vfnmsub213ph" => r(self.encode_evex_binary(ops, 6, 1, 0, 0xAE)),
            "vfmaddsub231ph" => r(self.encode_evex_binary(ops, 6, 1, 0, 0xB6)),
            "vfmsubadd231ph" => r(self.encode_evex_binary(ops, 6, 1, 0, 0xB7)),
            "vfmadd231ph" => r(self.encode_evex_binary(ops, 6, 1, 0, 0xB8)),
            "vfmsub231ph" => r(self.encode_evex_binary(ops, 6, 1, 0, 0xBA)),
            "vfnmadd231ph" => r(self.encode_evex_binary(ops, 6, 1, 0, 0xBC)),
            "vfnmsub231ph" => r(self.encode_evex_binary(ops, 6, 1, 0, 0xBE)),
            "vfmadd132sh" => r(self.encode_evex_binary_scalar_elem(ops, 6, 1, 0, 0x99, 2)),
            "vfmsub132sh" => r(self.encode_evex_binary_scalar_elem(ops, 6, 1, 0, 0x9B, 2)),
            "vfnmadd132sh" => r(self.encode_evex_binary_scalar_elem(ops, 6, 1, 0, 0x9D, 2)),
            "vfnmsub132sh" => r(self.encode_evex_binary_scalar_elem(ops, 6, 1, 0, 0x9F, 2)),
            "vfmadd213sh" => r(self.encode_evex_binary_scalar_elem(ops, 6, 1, 0, 0xA9, 2)),
            "vfmsub213sh" => r(self.encode_evex_binary_scalar_elem(ops, 6, 1, 0, 0xAB, 2)),
            "vfnmadd213sh" => r(self.encode_evex_binary_scalar_elem(ops, 6, 1, 0, 0xAD, 2)),
            "vfnmsub213sh" => r(self.encode_evex_binary_scalar_elem(ops, 6, 1, 0, 0xAF, 2)),
            "vfmadd231sh" => r(self.encode_evex_binary_scalar_elem(ops, 6, 1, 0, 0xB9, 2)),
            "vfmsub231sh" => r(self.encode_evex_binary_scalar_elem(ops, 6, 1, 0, 0xBB, 2)),
            "vfnmadd231sh" => r(self.encode_evex_binary_scalar_elem(ops, 6, 1, 0, 0xBD, 2)),
            "vfnmsub231sh" => r(self.encode_evex_binary_scalar_elem(ops, 6, 1, 0, 0xBF, 2)),
            // Complex multiply/FMA (map6 pp2/pp3): packed ph (even) has no
            // SAE; scalar sh (odd) is full ER (probed).
            "vfmaddcph" => r(self.encode_evex_binary(ops, 6, 2, 0, 0x56)),
            "vfmulcph" => r(self.encode_evex_binary(ops, 6, 2, 0, 0xD6)),
            "vfcmaddcph" => r(self.encode_evex_binary(ops, 6, 3, 0, 0x56)),
            "vfcmulcph" => r(self.encode_evex_binary(ops, 6, 3, 0, 0xD6)),
            "vfmaddcsh" => r(self.encode_evex_binary_scalar_elem(ops, 6, 2, 0, 0x57, 4)),
            "vfmulcsh" => r(self.encode_evex_binary_scalar_elem(ops, 6, 2, 0, 0xD7, 4)),
            "vfcmaddcsh" => r(self.encode_evex_binary_scalar_elem(ops, 6, 3, 0, 0x57, 4)),
            "vfcmulcsh" => r(self.encode_evex_binary_scalar_elem(ops, 6, 3, 0, 0xD7, 4)),
            // FP16 specials (map6.pp1): unary packed getexp/rcp/rsqrt;
            // 3-op scalar forms; vscalef both; and the map3.pp0 imm2 rows
            // (vgetmantph/vreduceph/vrndscaleph — bare `{sae}` accepted
            // on the zmm register form, exactly like their ps/pd
            // siblings; sub-512 and memory+`{sae}` rejected; probed).
            "vgetexpph" => r(self.encode_evex_unary(ops, 6, 1, 0, 0x42)),
            "vgetexpsh" => r(self.encode_evex_binary_scalar_elem(ops, 6, 1, 0, 0x43, 2)),
            "vrcpph" => r(self.encode_evex_unary(ops, 6, 1, 0, 0x4C)),
            "vrcpsh" => r(self.encode_evex_binary_scalar_elem(ops, 6, 1, 0, 0x4D, 2)),
            "vrsqrtph" => r(self.encode_evex_unary(ops, 6, 1, 0, 0x4E)),
            "vrsqrtsh" => r(self.encode_evex_binary_scalar_elem(ops, 6, 1, 0, 0x4F, 2)),
            "vscalefph" => r(self.encode_evex_binary(ops, 6, 1, 0, 0x2C)),
            "vscalefsh" => r(self.encode_evex_binary_scalar_elem(ops, 6, 1, 0, 0x2D, 2)),
            "vgetmantph" => r(self.encode_evex_imm2_sae(ops, 3, 0, 0, 0x26)),
            "vreduceph" => r(self.encode_evex_imm2_sae(ops, 3, 0, 0, 0x56)),
            "vrndscaleph" => r(self.encode_evex_imm2_sae(ops, 3, 0, 0, 0x08)),
            // Compare-to-EFLAGS family. The FP16 rows (map5.pp0 2F/2E)
            // are EVEX-only; the ss/d rows (map1) share the dedicated
            // encoder for their `{sae}` / xmm16+ / masked / broadcast
            // spellings while their plain low-register forms keep the
            // shorter VEX row below. All six: xmm-only, no mask, no
            // broadcast, Tuple1 memory (N = 2/4/8), bare `{sae}` on the
            // register form only (GAS 2.47 byte-probed).
            "vcomish" => r(self.encode_evex_comis(ops, 5, 0, 0, 0x2F, 2, "vcomish")),
            "vucomish" => r(self.encode_evex_comis(ops, 5, 0, 0, 0x2E, 2, "vucomish")),
            "vcomiss" => r(self.encode_evex_comis(ops, 1, 0, 0, 0x2F, 4, "vcomiss")),
            "vucomiss" => r(self.encode_evex_comis(ops, 1, 0, 0, 0x2E, 4, "vucomiss")),
            "vcomisd" => r(self.encode_evex_comis(ops, 1, 1, 1, 0x2F, 8, "vcomisd")),
            "vucomisd" => r(self.encode_evex_comis(ops, 1, 1, 1, 0x2E, 8, "vucomisd")),
            // vrndscale scalar (0F3A 0A/0B): xmm-only LIG, bare `{sae}`
            // legal (same family law as vfixupimm's scalar forms).
            "vrndscaless" => r(self.encode_evex_3src_imm_sae(ops, 3, 1, 0, 0x0A, false, true)),
            "vrndscalesd" => r(self.encode_evex_3src_imm_sae(ops, 3, 1, 1, 0x0B, false, true)),
            // vscalef (0F38 2C packed / 2D scalar): the one SAE-capable
            // member ({r*-sae} head form; class comes from evex_sae_class).
            "vscalefps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x2C)),
            "vscalefpd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x2C)),
            "vscalefss" => r(self.encode_evex_binary_scalar(ops, 2, 1, 0, 0x2D)),
            "vscalefsd" => r(self.encode_evex_binary_scalar(ops, 2, 1, 1, 0x2D)),
            // vpmadd52* (AVX512IFMA, EVEX.0F38.W1 B4/B5): no SAE.
            "vpmadd52luq" => r(self.encode_evex_binary(ops, 2, 1, 1, 0xB4)),
            "vpmadd52huq" => r(self.encode_evex_binary(ops, 2, 1, 1, 0xB5)),
            // Unsigned packed converts (AVX512DQ/F + VL; EVEX-only).
            "vcvtps2uqq" => r(self.encode_evex_vcvt(ops, "vcvtps2uqq")),
            "vcvttps2uqq" => r(self.encode_evex_vcvt(ops, "vcvttps2uqq")),
            "vcvtpd2uqq" => r(self.encode_evex_vcvt(ops, "vcvtpd2uqq")),
            "vcvttpd2uqq" => r(self.encode_evex_vcvt(ops, "vcvttpd2uqq")),
            "vcvtps2udq" => r(self.encode_evex_vcvt(ops, "vcvtps2udq")),
            "vcvttps2udq" => r(self.encode_evex_vcvt(ops, "vcvttps2udq")),
            "vcvtpd2udq" => r(self.encode_evex_vcvt(ops, "vcvtpd2udq")),
            "vcvttpd2udq" => r(self.encode_evex_vcvt(ops, "vcvttpd2udq")),
            "vcvtudq2ps" => r(self.encode_evex_vcvt(ops, "vcvtudq2ps")),
            "vcvtuqq2ps" => r(self.encode_evex_vcvt(ops, "vcvtuqq2ps")),
            "vcvtudq2pd" => r(self.encode_evex_vcvt(ops, "vcvtudq2pd")),
            "vcvtph2ps" => r(self.encode_evex_vcvt(ops, "vcvtph2ps")),
            "vcvtuqq2pd" => r(self.encode_evex_vcvt(ops, "vcvtuqq2pd")),
            // Variable-shift/rotate + blend + AVX512CD/VBMI cluster
            // (EVEX.0F38 pp1). The VEX arms own the unmasked low-register
            // spellings; masked / EGPR / zmm forms route here.
            "vpsllvd" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x47)),
            "vpsllvq" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x47)),
            "vpsrlvd" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x45)),
            "vpsrlvq" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x45)),
            "vpsravd" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x46)),
            "vpsravq" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x46)),
            "vprolvd" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x15)),
            "vprolvq" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x15)),
            "vprorvd" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x14)),
            "vprorvq" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x14)),
            "vpmuldq" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x28)),
            "vpblendmd" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x64)),
            "vpblendmq" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x64)),
            "vblendmps" => r(self.encode_evex_binary(ops, 2, 1, 0, 0x65)),
            "vblendmpd" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x65)),
            "vpmultishiftqb" => r(self.encode_evex_binary(ops, 2, 1, 1, 0x83)),
            "vgetexpps" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x42)),
            "vgetexppd" => r(self.encode_evex_unary(ops, 2, 1, 1, 0x42)),
            "vgetexpss" => r(self.encode_evex_binary_scalar(ops, 2, 1, 0, 0x43)),
            // ---- EVEX-promoted SSE/SSE2 forms ({evex} hint; xmm-only,
            // LIG, no mask/broadcast). Rows byte-probed against GAS 2.47;
            // see encoder/promoted.rs for the shape contracts. ----
            "vmovd" => r(self.encode_evex_vmovd_vmovq(ops, 1, 0, "vmovd")),
            "vmovq" => r(self.encode_evex_vmovd_vmovq(ops, 1, 1, "vmovq")),
            "vextractps" => r(self.encode_evex_promoted_extract(
                ops,
                3,
                1,
                0,
                0x17,
                None,
                None,
                4,
                false,
                "vextractps",
            )),
            "vpextrb" => r(self
                .encode_evex_promoted_extract(ops, 3, 1, 0, 0x14, None, None, 1, false, "vpextrb")),
            // vpextrw: register dest = map1 C5 with the GP register in
            // ModRM.reg (opposite the other extracts — GAS 2.47
            // `62 f1 7d 08 c5 c1 01`); memory dest = map3 op 15.
            "vpextrw" => r(self.encode_evex_promoted_extract(
                ops,
                1,
                1,
                0,
                0xC5,
                Some(3),
                Some(0x15),
                2,
                true,
                "vpextrw",
            )),
            "vpextrd" => r(self
                .encode_evex_promoted_extract(ops, 3, 1, 0, 0x16, None, None, 4, false, "vpextrd")),
            "vpextrq" => r(self
                .encode_evex_promoted_extract(ops, 3, 1, 1, 0x16, None, None, 8, false, "vpextrq")),
            "vpinsrb" => r(self.encode_evex_promoted_insert(ops, 3, 1, 0, 0x20, 1, "vpinsrb")),
            "vpinsrw" => r(self.encode_evex_promoted_insert(ops, 1, 1, 0, 0xC4, 2, "vpinsrw")),
            "vpinsrd" => r(self.encode_evex_promoted_insert(ops, 3, 1, 0, 0x22, 4, "vpinsrd")),
            "vpinsrq" => r(self.encode_evex_promoted_insert(ops, 3, 1, 1, 0x22, 8, "vpinsrq")),
            "vinsertps" => r(self.encode_evex_promoted_insert(ops, 3, 1, 0, 0x21, 4, "vinsertps")),
            // GAS 2.47 promotes VMPSADBW with the F3 prefix (pp=2), not the
            // legacy 66 — byte-probed ({evex} vmpsadbw $2, %xmm0, %xmm1, %xmm2
            // = 62 f3 76 08 42 d0 02). AVX10.2 adds ymm/zmm rows with full
            // L'L + masking and N=1 memory; {evex} on an ymm spelling takes
            // the EVEX row, not the legacy VEX one.
            "vmpsadbw" => {
                let has_wide = ops.iter().any(
                    |op| matches!(op, Operand::Register(r) if is_ymm(&r.name) || is_zmm(&r.name)),
                );
                if has_wide {
                    r(self.encode_evex_vmpsadbw_avx10(ops))
                } else {
                    r(self.encode_evex_promoted_insert(ops, 3, 2, 0, 0x42, 16, "vmpsadbw"))
                }
            }
            // Size-suffixed spellings reach the promoted rows too (GAS
            // 2.47 accepts vcvtsi2sdl/q, vcvtsi2ssl/q and vcvts*2sil/q
            // under {evex} and for xmm16+; the suffix fixes W and must
            // AGREE with any GP register's width). Every other promoted
            // mnemonic rejects suffixes ("invalid instruction suffix").
            "vcvtsd2si" => {
                r(self.encode_evex_promoted_cvt_to_gp(ops, 3, 0x2D, true, None, "vcvtsd2si"))
            }
            "vcvtsd2sil" => {
                r(self.encode_evex_promoted_cvt_to_gp(ops, 3, 0x2D, true, Some(0), "vcvtsd2sil"))
            }
            "vcvtsd2siq" => {
                r(self.encode_evex_promoted_cvt_to_gp(ops, 3, 0x2D, true, Some(1), "vcvtsd2siq"))
            }
            "vcvtss2si" => {
                r(self.encode_evex_promoted_cvt_to_gp(ops, 2, 0x2D, false, None, "vcvtss2si"))
            }
            "vcvtss2sil" => {
                r(self.encode_evex_promoted_cvt_to_gp(ops, 2, 0x2D, false, Some(0), "vcvtss2sil"))
            }
            "vcvtss2siq" => {
                r(self.encode_evex_promoted_cvt_to_gp(ops, 2, 0x2D, false, Some(1), "vcvtss2siq"))
            }
            "vcvttsd2si" => {
                r(self.encode_evex_promoted_cvt_to_gp(ops, 3, 0x2C, true, None, "vcvttsd2si"))
            }
            "vcvttsd2sil" => {
                r(self.encode_evex_promoted_cvt_to_gp(ops, 3, 0x2C, true, Some(0), "vcvttsd2sil"))
            }
            "vcvttsd2siq" => {
                r(self.encode_evex_promoted_cvt_to_gp(ops, 3, 0x2C, true, Some(1), "vcvttsd2siq"))
            }
            "vcvttss2si" => {
                r(self.encode_evex_promoted_cvt_to_gp(ops, 2, 0x2C, false, None, "vcvttss2si"))
            }
            "vcvttss2sil" => r(self.encode_evex_promoted_cvt_to_gp(
                ops,
                2,
                0x2C,
                false,
                Some(0),
                "vcvttss2sil",
            )),
            "vcvttss2siq" => r(self.encode_evex_promoted_cvt_to_gp(
                ops,
                2,
                0x2C,
                false,
                Some(1),
                "vcvttss2siq",
            )),
            "vcvtsi2sd" => {
                r(self.encode_evex_promoted_cvt_from_gp(ops, 3, true, None, "vcvtsi2sd"))
            }
            "vcvtsi2sdl" => {
                r(self.encode_evex_promoted_cvt_from_gp(ops, 3, true, Some(0), "vcvtsi2sdl"))
            }
            "vcvtsi2sdq" => {
                r(self.encode_evex_promoted_cvt_from_gp(ops, 3, true, Some(1), "vcvtsi2sdq"))
            }
            "vcvtsi2ss" => {
                r(self.encode_evex_promoted_cvt_from_gp(ops, 2, false, None, "vcvtsi2ss"))
            }
            "vcvtsi2ssl" => {
                r(self.encode_evex_promoted_cvt_from_gp(ops, 2, false, Some(0), "vcvtsi2ssl"))
            }
            "vcvtsi2ssq" => {
                r(self.encode_evex_promoted_cvt_from_gp(ops, 2, false, Some(1), "vcvtsi2ssq"))
            }
            // APX map-4 promotions of the CET/system stores ({evex} only;
            // the legacy paths below keep the 66-0F38 forms).
            "wrssd" => r(self.encode_evex_wrss(ops, false, 0, 0x66, "wrssd")),
            "wrssq" => r(self.encode_evex_wrss(ops, true, 0, 0x66, "wrssq")),
            "wrussd" => r(self.encode_evex_wrss(ops, false, 1, 0x65, "wrussd")),
            "wrussq" => r(self.encode_evex_wrss(ops, true, 1, 0x65, "wrussq")),
            "invpcid" => r(self.encode_evex_invpcid(ops, "invpcid")),
            "vgetexpsd" => r(self.encode_evex_binary_scalar(ops, 2, 1, 1, 0x43)),
            "vplzcntd" => r(self.encode_evex_unary(ops, 2, 1, 0, 0x44)),
            "vplzcntq" => r(self.encode_evex_unary(ops, 2, 1, 1, 0x44)),
            "vcvttps2dq" => r(self.encode_evex_vcvt(ops, "vcvttps2dq")),
            "vcvtdq2ps" => r(self.encode_evex_vcvt(ops, "vcvtdq2ps")),
            "vcvtps2pd" => r(self.encode_evex_vcvt(ops, "vcvtps2pd")),
            "vcvtdq2pd" => r(self.encode_evex_vcvt(ops, "vcvtdq2pd")),
            "vcvtpd2ps" => r(self.encode_evex_vcvt(ops, "vcvtpd2ps")),
            "vcvtpd2dq" => r(self.encode_evex_vcvt(ops, "vcvtpd2dq")),
            "vcvttpd2dq" => r(self.encode_evex_vcvt(ops, "vcvttpd2dq")),
            "vcvtps2qq" => r(self.encode_evex_vcvt(ops, "vcvtps2qq")),
            "vcvttps2qq" => r(self.encode_evex_vcvt(ops, "vcvttps2qq")),
            "vcvtpd2qq" => r(self.encode_evex_vcvt(ops, "vcvtpd2qq")),
            "vcvttpd2qq" => r(self.encode_evex_vcvt(ops, "vcvttpd2qq")),
            "vcvtqq2pd" => r(self.encode_evex_vcvt(ops, "vcvtqq2pd")),
            "vcvtqq2ps" => r(self.encode_evex_vcvt(ops, "vcvtqq2ps")),
            // EVEX scalar unsigned converts (AVX512F-only: GAS 2.47 emits
            // EVEX even unadorned — `vcvtsd2usi %xmm0,%eax` = 62 f1 7f 08
            // 79 c0). No masking/broadcast/SAE on any of them.
            "vcvtsd2usi" => r(Self::evex_forbid_mask_bcst(mnemonic, ops)
                .and_then(|_| self.encode_evex_cvt_to_gp(ops, 3, 0x79, 8))),
            "vcvtss2usi" => r(Self::evex_forbid_mask_bcst(mnemonic, ops)
                .and_then(|_| self.encode_evex_cvt_to_gp(ops, 2, 0x79, 4))),
            "vcvttsd2usi" => r(Self::evex_forbid_mask_bcst(mnemonic, ops)
                .and_then(|_| self.encode_evex_cvt_to_gp(ops, 3, 0x78, 8))),
            "vcvttss2usi" => r(Self::evex_forbid_mask_bcst(mnemonic, ops)
                .and_then(|_| self.encode_evex_cvt_to_gp(ops, 2, 0x78, 4))),
            "vcvtusi2sdl" => r(Self::evex_forbid_mask_bcst(mnemonic, ops)
                .and_then(|_| self.encode_evex_cvt_from_gp(ops, 3, 0))),
            "vcvtusi2sdq" => r(Self::evex_forbid_mask_bcst(mnemonic, ops)
                .and_then(|_| self.encode_evex_cvt_from_gp(ops, 3, 1))),
            "vcvtusi2ssl" => r(Self::evex_forbid_mask_bcst(mnemonic, ops)
                .and_then(|_| self.encode_evex_cvt_from_gp(ops, 2, 0))),
            "vcvtusi2ssq" => r(Self::evex_forbid_mask_bcst(mnemonic, ops)
                .and_then(|_| self.encode_evex_cvt_from_gp(ops, 2, 1))),
            // Unsuffixed spellings are legal GAS: a 64-bit register source
            // selects W1, a 32-bit register or memory source W0.
            "vcvtusi2sd" => {
                let w = u8::from(matches!(&ops.first(), Some(Operand::Register(r))
                    if is_reg64(&r.name)));
                r(Self::evex_forbid_mask_bcst(mnemonic, ops)
                    .and_then(|_| self.encode_evex_cvt_from_gp(ops, 3, w)))
            }
            "vcvtusi2ss" => {
                let w = u8::from(matches!(&ops.first(), Some(Operand::Register(r))
                    if is_reg64(&r.name)));
                r(Self::evex_forbid_mask_bcst(mnemonic, ops)
                    .and_then(|_| self.encode_evex_cvt_from_gp(ops, 2, w)))
            }
            // vpcmpeq*/vpcmpgt* aliases: mask-dest forms use the original opcodes;
            // vector-dest forms are VEX-only (512-bit vector-dest compares do not
            // exist — reject like GAS).
            "vpcmpeqb" | "vpcmpeqw" | "vpcmpeqd" | "vpcmpeqq" | "vpcmpgtb" | "vpcmpgtw"
            | "vpcmpgtd" | "vpcmpgtq" => {
                let dst_is_k = matches!(ops.last(), Some(Operand::Register(r)) if is_kreg(&r.name));
                let dst_masked_vec = matches!(ops.last(), Some(Operand::Register(r))
                    if !is_kreg(&r.name) && (r.mask.is_some() || r.zeroing));
                if dst_is_k {
                    let (map, w, opcode) = match mnemonic {
                        "vpcmpeqb" => (1u8, 0u8, 0x74u8),
                        "vpcmpeqw" => (1, 0, 0x75),
                        "vpcmpeqd" => (1, 0, 0x76),
                        "vpcmpeqq" => (2, 1, 0x29),
                        "vpcmpgtb" => (1, 0, 0x64),
                        "vpcmpgtw" => (1, 0, 0x65),
                        "vpcmpgtd" => (1, 0, 0x66),
                        "vpcmpgtq" => (2, 1, 0x37),
                        _ => unreachable!(),
                    };
                    r(self.encode_evex_cmp_mask_nimm(ops, map, 1, w, opcode))
                } else if dst_masked_vec {
                    r(Err(format!(
                        "{}: unsupported masking (masked vector compare)",
                        mnemonic
                    )))
                } else if ops
                    .iter()
                    .any(|op| matches!(op, Operand::Register(r) if is_zmm(&r.name)))
                {
                    r(Err(format!(
                        "{}: 512-bit compares require a mask destination",
                        mnemonic
                    )))
                } else {
                    None // VEX vector-dest form (128/256-bit)
                }
            }
            // vector moves (F3=8/16, F2=32/64; W distinguishes within pair)
            "vmovdqu8" => r(self.encode_evex_vmov(ops, 3, 0, 0x6F, 0x7F)),
            "vmovdqu16" => r(self.encode_evex_vmov(ops, 3, 1, 0x6F, 0x7F)),
            "vmovdqu32" => r(self.encode_evex_vmov(ops, 2, 0, 0x6F, 0x7F)),
            "vmovdqu64" => r(self.encode_evex_vmov(ops, 2, 1, 0x6F, 0x7F)),
            "vmovdqa64" => r(self.encode_evex_vmov(ops, 1, 1, 0x6F, 0x7F)),
            "vmovdqa32" => r(self.encode_evex_vmov(ops, 1, 0, 0x6F, 0x7F)),
            // broadcast
            "vpbroadcastb" => {
                // SAE/rounding beats arity/shape: GAS reports the decorator
                // error first, and broadcast never takes SAE. (`r` maps the
                // bare diagnostic to `.. for `vpbroadcastb'`.)
                let (_, sae) = Self::peel_evex_sae(ops);
                if let Err(e) = Self::apply_evex_sae(sae, avx::EvexSae::None, 0) {
                    return r(Err(e));
                }
                if let Err(e) = Self::evex_forbid_broadcast("vpbroadcastb", ops) {
                    return Some(Err(e));
                }
                if let Err(e) = avx::check_broadcast_shape("vpbroadcastb", ops, true) {
                    return Some(Err(e));
                }
                let from_gpr =
                    matches!(ops.first(), Some(Operand::Register(r)) if !is_xmm_or_ymm(&r.name));
                if from_gpr {
                    r(self.encode_evex_broadcast_gpr(ops, 0x7A, 0))
                } else {
                    r(self.encode_evex_broadcast_gpr(ops, 0x78, 0))
                }
            }
            "vpbroadcastw" => {
                // SAE/rounding beats arity/shape: GAS reports the decorator
                // error first, and broadcast never takes SAE. (`r` maps the
                // bare diagnostic to `.. for `vpbroadcastw'`.)
                let (_, sae) = Self::peel_evex_sae(ops);
                if let Err(e) = Self::apply_evex_sae(sae, avx::EvexSae::None, 0) {
                    return r(Err(e));
                }
                if let Err(e) = Self::evex_forbid_broadcast("vpbroadcastw", ops) {
                    return Some(Err(e));
                }
                if let Err(e) = avx::check_broadcast_shape("vpbroadcastw", ops, true) {
                    return Some(Err(e));
                }
                let from_gpr =
                    matches!(ops.first(), Some(Operand::Register(r)) if !is_xmm_or_ymm(&r.name));
                if from_gpr {
                    r(self.encode_evex_broadcast_gpr(ops, 0x7B, 0))
                } else {
                    r(self.encode_evex_broadcast_gpr(ops, 0x79, 0))
                }
            }
            "vpbroadcastd" => {
                // SAE/rounding beats arity/shape: GAS reports the decorator
                // error first, and broadcast never takes SAE. (`r` maps the
                // bare diagnostic to `.. for `vpbroadcastd'`.)
                let (_, sae) = Self::peel_evex_sae(ops);
                if let Err(e) = Self::apply_evex_sae(sae, avx::EvexSae::None, 0) {
                    return r(Err(e));
                }
                if let Err(e) = Self::evex_forbid_broadcast("vpbroadcastd", ops) {
                    return Some(Err(e));
                }
                if let Err(e) = avx::check_broadcast_shape("vpbroadcastd", ops, true) {
                    return Some(Err(e));
                }
                let from_gpr =
                    matches!(ops.first(), Some(Operand::Register(r)) if !is_xmm_or_ymm(&r.name));
                if from_gpr {
                    r(self.encode_evex_broadcast_gpr(ops, 0x7C, 0))
                } else {
                    r(self.encode_evex_broadcast_gpr(ops, 0x58, 0))
                }
            }
            "vpbroadcastq" => {
                // SAE/rounding beats arity/shape: GAS reports the decorator
                // error first, and broadcast never takes SAE. (`r` maps the
                // bare diagnostic to `.. for `vpbroadcastq'`.)
                let (_, sae) = Self::peel_evex_sae(ops);
                if let Err(e) = Self::apply_evex_sae(sae, avx::EvexSae::None, 0) {
                    return r(Err(e));
                }
                if let Err(e) = Self::evex_forbid_broadcast("vpbroadcastq", ops) {
                    return Some(Err(e));
                }
                if let Err(e) = avx::check_broadcast_shape("vpbroadcastq", ops, true) {
                    return Some(Err(e));
                }
                let from_gpr =
                    matches!(ops.first(), Some(Operand::Register(r)) if !is_xmm_or_ymm(&r.name));
                if from_gpr {
                    r(self.encode_evex_broadcast_gpr(ops, 0x7C, 1))
                } else {
                    r(self.encode_evex_broadcast_gpr(ops, 0x59, 1))
                }
            }
            "vbroadcasti32x4" => {
                // SAE/rounding beats arity/shape: GAS reports the decorator
                // error first, and broadcast never takes SAE. (`r` maps the
                // bare diagnostic to `.. for `vbroadcasti32x4'`.)
                let (_, sae) = Self::peel_evex_sae(ops);
                if let Err(e) = Self::apply_evex_sae(sae, avx::EvexSae::None, 0) {
                    return r(Err(e));
                }
                if let Err(e) = Self::evex_forbid_broadcast("vbroadcasti32x4", ops) {
                    return Some(Err(e));
                }
                if let Err(e) = avx::check_broadcast_shape("vbroadcasti32x4", ops, true) {
                    return Some(Err(e));
                }
                r(self.encode_evex_broadcast_mem(ops, 0x5A, 0))
            }
            "vbroadcasti64x2" => {
                // SAE/rounding beats arity/shape: GAS reports the decorator
                // error first, and broadcast never takes SAE. (`r` maps the
                // bare diagnostic to `.. for `vbroadcasti64x2'`.)
                let (_, sae) = Self::peel_evex_sae(ops);
                if let Err(e) = Self::apply_evex_sae(sae, avx::EvexSae::None, 0) {
                    return r(Err(e));
                }
                if let Err(e) = Self::evex_forbid_broadcast("vbroadcasti64x2", ops) {
                    return Some(Err(e));
                }
                if let Err(e) = avx::check_broadcast_shape("vbroadcasti64x2", ops, true) {
                    return Some(Err(e));
                }
                r(self.encode_evex_broadcast_mem(ops, 0x5A, 1))
            }
            "vbroadcasti32x8" => {
                // SAE/rounding beats arity/shape: GAS reports the decorator
                // error first, and broadcast never takes SAE. (`r` maps the
                // bare diagnostic to `.. for `vbroadcasti32x8'`.)
                let (_, sae) = Self::peel_evex_sae(ops);
                if let Err(e) = Self::apply_evex_sae(sae, avx::EvexSae::None, 0) {
                    return r(Err(e));
                }
                if let Err(e) = Self::evex_forbid_broadcast("vbroadcasti32x8", ops) {
                    return Some(Err(e));
                }
                if let Err(e) = avx::check_broadcast_shape("vbroadcasti32x8", ops, true) {
                    return Some(Err(e));
                }
                r(self.encode_evex_broadcast_mem(ops, 0x5B, 0))
            }
            "vbroadcasti64x4" => {
                // SAE/rounding beats arity/shape: GAS reports the decorator
                // error first, and broadcast never takes SAE. (`r` maps the
                // bare diagnostic to `.. for `vbroadcasti64x4'`.)
                let (_, sae) = Self::peel_evex_sae(ops);
                if let Err(e) = Self::apply_evex_sae(sae, avx::EvexSae::None, 0) {
                    return r(Err(e));
                }
                if let Err(e) = Self::evex_forbid_broadcast("vbroadcasti64x4", ops) {
                    return Some(Err(e));
                }
                if let Err(e) = avx::check_broadcast_shape("vbroadcasti64x4", ops, true) {
                    return Some(Err(e));
                }
                r(self.encode_evex_broadcast_mem(ops, 0x5B, 1))
            }
            "vbroadcastss" => {
                // SAE/rounding beats arity/shape: GAS reports the decorator
                // error first, and broadcast never takes SAE. (`r` maps the
                // bare diagnostic to `.. for `vbroadcastss'`.)
                let (_, sae) = Self::peel_evex_sae(ops);
                if let Err(e) = Self::apply_evex_sae(sae, avx::EvexSae::None, 0) {
                    return r(Err(e));
                }
                if let Err(e) = Self::evex_forbid_broadcast("vbroadcastss", ops) {
                    return Some(Err(e));
                }
                if let Err(e) = avx::check_broadcast_shape("vbroadcastss", ops, true) {
                    return Some(Err(e));
                }
                r(self.encode_evex_broadcast_gpr(ops, 0x18, 0))
            }
            "vbroadcastsd" => {
                // SAE/rounding beats arity/shape: GAS reports the decorator
                // error first, and broadcast never takes SAE. (`r` maps the
                // bare diagnostic to `.. for `vbroadcastsd'`.)
                let (_, sae) = Self::peel_evex_sae(ops);
                if let Err(e) = Self::apply_evex_sae(sae, avx::EvexSae::None, 0) {
                    return r(Err(e));
                }
                if let Err(e) = Self::evex_forbid_broadcast("vbroadcastsd", ops) {
                    return Some(Err(e));
                }
                if let Err(e) = avx::check_broadcast_shape("vbroadcastsd", ops, true) {
                    return Some(Err(e));
                }
                r(self.encode_evex_broadcast_gpr(ops, 0x19, 1))
            }
            "vbroadcastf32x4" => {
                // SAE/rounding beats arity/shape: GAS reports the decorator
                // error first, and broadcast never takes SAE. (`r` maps the
                // bare diagnostic to `.. for `vbroadcastf32x4'`.)
                let (_, sae) = Self::peel_evex_sae(ops);
                if let Err(e) = Self::apply_evex_sae(sae, avx::EvexSae::None, 0) {
                    return r(Err(e));
                }
                if let Err(e) = Self::evex_forbid_broadcast("vbroadcastf32x4", ops) {
                    return Some(Err(e));
                }
                if let Err(e) = avx::check_broadcast_shape("vbroadcastf32x4", ops, true) {
                    return Some(Err(e));
                }
                r(self.encode_evex_broadcast_mem(ops, 0x1A, 0))
            }
            "vbroadcastf32x8" => {
                // SAE/rounding beats arity/shape: GAS reports the decorator
                // error first, and broadcast never takes SAE. (`r` maps the
                // bare diagnostic to `.. for `vbroadcastf32x8'`.)
                let (_, sae) = Self::peel_evex_sae(ops);
                if let Err(e) = Self::apply_evex_sae(sae, avx::EvexSae::None, 0) {
                    return r(Err(e));
                }
                if let Err(e) = Self::evex_forbid_broadcast("vbroadcastf32x8", ops) {
                    return Some(Err(e));
                }
                if let Err(e) = avx::check_broadcast_shape("vbroadcastf32x8", ops, true) {
                    return Some(Err(e));
                }
                r(self.encode_evex_broadcast_mem(ops, 0x1B, 0))
            }
            "vbroadcastf64x2" => {
                // SAE/rounding beats arity/shape: GAS reports the decorator
                // error first, and broadcast never takes SAE. (`r` maps the
                // bare diagnostic to `.. for `vbroadcastf64x2'`.)
                let (_, sae) = Self::peel_evex_sae(ops);
                if let Err(e) = Self::apply_evex_sae(sae, avx::EvexSae::None, 0) {
                    return r(Err(e));
                }
                if let Err(e) = Self::evex_forbid_broadcast("vbroadcastf64x2", ops) {
                    return Some(Err(e));
                }
                if let Err(e) = avx::check_broadcast_shape("vbroadcastf64x2", ops, true) {
                    return Some(Err(e));
                }
                r(self.encode_evex_broadcast_mem(ops, 0x1A, 1))
            }
            "vbroadcastf64x4" => {
                // SAE/rounding beats arity/shape: GAS reports the decorator
                // error first, and broadcast never takes SAE. (`r` maps the
                // bare diagnostic to `.. for `vbroadcastf64x4'`.)
                let (_, sae) = Self::peel_evex_sae(ops);
                if let Err(e) = Self::apply_evex_sae(sae, avx::EvexSae::None, 0) {
                    return r(Err(e));
                }
                if let Err(e) = Self::evex_forbid_broadcast("vbroadcastf64x4", ops) {
                    return Some(Err(e));
                }
                if let Err(e) = avx::check_broadcast_shape("vbroadcastf64x4", ops, true) {
                    return Some(Err(e));
                }
                r(self.encode_evex_broadcast_mem(ops, 0x1B, 1))
            }
            "vpcompressb" => {
                if let Err(e) = Self::evex_forbid_broadcast("vpcompressb", ops) {
                    return Some(Err(e));
                }
                r(self.encode_evex_compress_expand(ops, "vpcompressb", 0x63, 0, 1, true))
            }
            "vpcompressw" => {
                if let Err(e) = Self::evex_forbid_broadcast("vpcompressw", ops) {
                    return Some(Err(e));
                }
                r(self.encode_evex_compress_expand(ops, "vpcompressw", 0x63, 1, 2, true))
            }
            "vpcompressd" => {
                if let Err(e) = Self::evex_forbid_broadcast("vpcompressd", ops) {
                    return Some(Err(e));
                }
                r(self.encode_evex_compress_expand(ops, "vpcompressd", 0x8B, 0, 4, true))
            }
            "vpcompressq" => {
                if let Err(e) = Self::evex_forbid_broadcast("vpcompressq", ops) {
                    return Some(Err(e));
                }
                r(self.encode_evex_compress_expand(ops, "vpcompressq", 0x8B, 1, 8, true))
            }
            "vpexpandb" => {
                if let Err(e) = Self::evex_forbid_broadcast("vpexpandb", ops) {
                    return Some(Err(e));
                }
                r(self.encode_evex_compress_expand(ops, "vpexpandb", 0x62, 0, 1, false))
            }
            "vpexpandw" => {
                if let Err(e) = Self::evex_forbid_broadcast("vpexpandw", ops) {
                    return Some(Err(e));
                }
                r(self.encode_evex_compress_expand(ops, "vpexpandw", 0x62, 1, 2, false))
            }
            "vpexpandd" => {
                if let Err(e) = Self::evex_forbid_broadcast("vpexpandd", ops) {
                    return Some(Err(e));
                }
                r(self.encode_evex_compress_expand(ops, "vpexpandd", 0x89, 0, 4, false))
            }
            "vpexpandq" => {
                if let Err(e) = Self::evex_forbid_broadcast("vpexpandq", ops) {
                    return Some(Err(e));
                }
                r(self.encode_evex_compress_expand(ops, "vpexpandq", 0x89, 1, 8, false))
            }
            // opmask moves (VEX-encoded, dispatched here because of k operands)
            "kmovq" => r(self.encode_kmov(ops, 8)),
            "kmovd" => r(self.encode_kmov(ops, 4)),
            "kmovw" => r(self.encode_kmov(ops, 2)),
            "kmovb" => r(self.encode_kmov(ops, 1)),
            // opmask logic, test, unpack (VEX.NDS.0F; pp/W per size class:
            // b=(66,W0) w=(NP,W0) d=(66,W1) q=(NP,W1) — GAS 2.47 oracle).
            "kaddb" => r(self.encode_kopmask_3op(ops, 0x4A, 1)),
            "kaddw" => r(self.encode_kopmask_3op(ops, 0x4A, 2)),
            "kaddd" => r(self.encode_kopmask_3op(ops, 0x4A, 4)),
            "kaddq" => r(self.encode_kopmask_3op(ops, 0x4A, 8)),
            "kandb" => r(self.encode_kopmask_3op(ops, 0x41, 1)),
            "kandw" => r(self.encode_kopmask_3op(ops, 0x41, 2)),
            "kandd" => r(self.encode_kopmask_3op(ops, 0x41, 4)),
            "kandq" => r(self.encode_kopmask_3op(ops, 0x41, 8)),
            "kandnb" => r(self.encode_kopmask_3op(ops, 0x42, 1)),
            "kandnw" => r(self.encode_kopmask_3op(ops, 0x42, 2)),
            "kandnd" => r(self.encode_kopmask_3op(ops, 0x42, 4)),
            "kandnq" => r(self.encode_kopmask_3op(ops, 0x42, 8)),
            "korb" => r(self.encode_kopmask_3op(ops, 0x45, 1)),
            "korw" => r(self.encode_kopmask_3op(ops, 0x45, 2)),
            "kord" => r(self.encode_kopmask_3op(ops, 0x45, 4)),
            "korq" => r(self.encode_kopmask_3op(ops, 0x45, 8)),
            "kxnorb" => r(self.encode_kopmask_3op(ops, 0x46, 1)),
            "kxnorw" => r(self.encode_kopmask_3op(ops, 0x46, 2)),
            "kxnord" => r(self.encode_kopmask_3op(ops, 0x46, 4)),
            "kxnorq" => r(self.encode_kopmask_3op(ops, 0x46, 8)),
            "kxorb" => r(self.encode_kopmask_3op(ops, 0x47, 1)),
            "kxorw" => r(self.encode_kopmask_3op(ops, 0x47, 2)),
            "kxord" => r(self.encode_kopmask_3op(ops, 0x47, 4)),
            "kxorq" => r(self.encode_kopmask_3op(ops, 0x47, 8)),
            "kunpckbw" => r(self.encode_kopmask_3op(ops, 0x4B, 1)),
            "kunpckwd" => r(self.encode_kopmask_3op(ops, 0x4B, 2)),
            "kunpckdq" => r(self.encode_kopmask_3op(ops, 0x4B, 8)),
            "knotb" => r(self.encode_kopmask_2op(ops, 0x44, 1)),
            "knotw" => r(self.encode_kopmask_2op(ops, 0x44, 2)),
            "knotd" => r(self.encode_kopmask_2op(ops, 0x44, 4)),
            "knotq" => r(self.encode_kopmask_2op(ops, 0x44, 8)),
            "kortestb" => r(self.encode_kopmask_2op(ops, 0x98, 1)),
            "kortestw" => r(self.encode_kopmask_2op(ops, 0x98, 2)),
            "kortestd" => r(self.encode_kopmask_2op(ops, 0x98, 4)),
            "kortestq" => r(self.encode_kopmask_2op(ops, 0x98, 8)),
            "ktestb" => r(self.encode_kopmask_2op(ops, 0x99, 1)),
            "ktestw" => r(self.encode_kopmask_2op(ops, 0x99, 2)),
            "ktestd" => r(self.encode_kopmask_2op(ops, 0x99, 4)),
            "ktestq" => r(self.encode_kopmask_2op(ops, 0x99, 8)),
            // opmask shifts (0F3A map, hence VEX3-only; pp=66, W picks
            // the width pair).
            "kshiftlb" => r(self.encode_kshift(ops, 0x32, 0)),
            "kshiftlw" => r(self.encode_kshift(ops, 0x32, 1)),
            "kshiftld" => r(self.encode_kshift(ops, 0x33, 0)),
            "kshiftlq" => r(self.encode_kshift(ops, 0x33, 1)),
            "kshiftrb" => r(self.encode_kshift(ops, 0x30, 0)),
            "kshiftrw" => r(self.encode_kshift(ops, 0x30, 1)),
            "kshiftrd" => r(self.encode_kshift(ops, 0x31, 0)),
            "kshiftrq" => r(self.encode_kshift(ops, 0x31, 1)),
            // EVEX rotates (existing encoder, mask support via emit_evex)
            "vprold" => r(self.encode_evex_rotate_imm(ops, 0x72, 1, 0)),
            "vprolq" => r(self.encode_evex_rotate_imm(ops, 0x72, 1, 1)),
            "vprord" => r(self.encode_evex_rotate_imm(ops, 0x72, 0, 0)),
            "vprorq" => r(self.encode_evex_rotate_imm(ops, 0x72, 0, 1)),
            _ => None,
        }
    }

    /// Encode opmask register moves: kmovb/w/d/q (VEX-encoded, no EVEX).
    /// GPR forms — kmovq k<->r64: VEX.L0.F2.0F.W1 92/93 /r (92: r64->k,
    /// 93: k->r64); kmovd k<->r32: VEX.L0.F2.0F.W0 92/93 /r; kmovw k<->r32:
    /// VEX.L0.0F.W0 92/93 /r; kmovb k<->r32: VEX.L0.66.0F.W0 92/93 /r.
    /// k/mem forms use opcodes 90/91 with a different pp/W per size class:
    /// b=(66,W0) w=(NP,W0) d=(66,W1) q=(NP,W1) — GAS 2.47 oracle.
    /// Opmask registers are k0-k7 (never need R/B extension); the GPR and
    /// memory sides do (`kmovq %r8, %k1` = `c4 c1 fb 92 c8`).
    fn encode_kmov(&mut self, ops: &[Operand], size: u8) -> Result<(), String> {
        if ops.len() != 2 {
            return Err("kmov requires 2 operands".to_string());
        }
        let (pp_gpr, w_gpr) = match size {
            8 => (3u8, 1u8), // F2, W1
            4 => (3u8, 0u8), // F2, W0
            2 => (0u8, 0u8), // none, W0
            1 => (1u8, 0u8), // 66, W0
            _ => return Err("bad kmov size".to_string()),
        };
        let (pp_k, w_k) = match size {
            8 => (0u8, 1u8), // none, W1
            4 => (1u8, 1u8), // 66, W1
            2 => (0u8, 0u8), // none, W0
            1 => (1u8, 0u8), // 66, W0
            _ => return Err("bad kmov size".to_string()),
        };
        // GAS rejects anything but r32 (kmovb/w/d) or r64 (kmovq) on the
        // GPR side — vector registers are an "operand type mismatch".
        let gpr_ok = |name: &str| {
            if size == 8 {
                is_reg64(name)
            } else {
                is_reg32(name)
            }
        };
        match (&ops[0], &ops[1]) {
            // k -> GPR (93): ModRM.reg = GPR (dest), r/m = k (src)
            (Operand::Register(src), Operand::Register(dst))
                if is_kreg(&src.name) && gpr_ok(&dst.name) =>
            {
                let k_num = reg_num(&src.name).ok_or("bad k register")?;
                let gpr_num = reg_num(&dst.name).ok_or("bad gpr register")?;
                let r = needs_vex_ext(&dst.name);
                self.emit_vex(r, false, false, 1, w_gpr, 0, 0, pp_gpr);
                self.bytes.push(0x93);
                self.bytes.push(self.modrm(3, gpr_num, k_num));
                Ok(())
            }
            // GPR -> k (92): ModRM.reg = k (dest), r/m = GPR (src)
            (Operand::Register(src), Operand::Register(dst))
                if gpr_ok(&src.name) && is_kreg(&dst.name) =>
            {
                let gpr_num = reg_num(&src.name).ok_or("bad gpr register")?;
                let k_num = reg_num(&dst.name).ok_or("bad k register")?;
                let b = needs_vex_ext(&src.name);
                self.emit_vex(false, false, b, 1, w_gpr, 0, 0, pp_gpr);
                self.bytes.push(0x92);
                self.bytes.push(self.modrm(3, k_num, gpr_num));
                Ok(())
            }
            // k -> k (90): ModRM.reg = dst, r/m = src
            (Operand::Register(src), Operand::Register(dst))
                if is_kreg(&src.name) && is_kreg(&dst.name) =>
            {
                let src_num = reg_num(&src.name).ok_or("bad k register")?;
                let dst_num = reg_num(&dst.name).ok_or("bad k register")?;
                self.emit_vex(false, false, false, 1, w_k, 0, 0, pp_k);
                self.bytes.push(0x90);
                self.bytes.push(self.modrm(3, dst_num, src_num));
                Ok(())
            }
            // k -> mem (91): ModRM.reg = k (src), r/m = mem (dst)
            (Operand::Register(src), Operand::Memory(mem)) if is_kreg(&src.name) => {
                let src_num = reg_num(&src.name).ok_or("bad k register")?;
                let (x, b_ext) = mem_vex_xb_bits(mem);
                self.emit_vex(false, x, b_ext, 1, w_k, 0, 0, pp_k);
                self.bytes.push(0x91);
                self.encode_modrm_mem(src_num, mem)
            }
            // mem -> k (90): ModRM.reg = k (dst), r/m = mem (src)
            (Operand::Memory(mem), Operand::Register(dst)) if is_kreg(&dst.name) => {
                let dst_num = reg_num(&dst.name).ok_or("bad k register")?;
                let (x, b_ext) = mem_vex_xb_bits(mem);
                self.emit_vex(false, x, b_ext, 1, w_k, 0, 0, pp_k);
                self.bytes.push(0x90);
                self.encode_modrm_mem(dst_num, mem)
            }
            _ => Err("kmov requires k<->GPR, k<->k or k<->mem operands".to_string()),
        }
    }

    /// VEX.NDS opmask logic: kadd/kand/kandn/kor/kxnor/kxor/kunpck.
    /// AT&T (k1, k2, k0): r/m = k1, vvvv = k2, reg = k0. pp/W follow the
    /// size class — b=(66,W0) w=(NP,W0) d=(66,W1) q=(NP,W1) — verified
    /// against GAS 2.47 for every size (`kaddb %k1,%k2,%k0` = `c5 ed 4a c1`,
    /// `kaddq ...` = `c4 e1 ec 4a c1`). VEX.L is *set* (unlike every other
    /// k-instruction, which uses L=0): with L=0 objdump reports `(bad)`,
    /// so the length bit is mandatory here, not cosmetic.
    fn encode_kopmask_3op(&mut self, ops: &[Operand], opcode: u8, size: u8) -> Result<(), String> {
        if ops.len() != 3 {
            return Err("kopmask 3-op requires 3 operands".to_string());
        }
        let (pp, w) = match size {
            8 => (0u8, 1u8),
            4 => (1u8, 1u8),
            2 => (0u8, 0u8),
            1 => (1u8, 0u8),
            _ => return Err("bad kopmask size".to_string()),
        };
        match (&ops[0], &ops[1], &ops[2]) {
            (Operand::Register(a), Operand::Register(b), Operand::Register(d))
                if is_kreg(&a.name) && is_kreg(&b.name) && is_kreg(&d.name) =>
            {
                let a_num = reg_num(&a.name).ok_or("bad k register")?;
                let b_num = reg_num(&b.name).ok_or("bad k register")?;
                let d_num = reg_num(&d.name).ok_or("bad k register")?;
                self.emit_vex(false, false, false, 1, w, b_num, 1, pp);
                self.bytes.push(opcode);
                self.bytes.push(self.modrm(3, d_num, a_num));
                Ok(())
            }
            _ => Err("kopmask 3-op requires k registers".to_string()),
        }
    }

    /// 2-operand opmask: knot/ktest/kortest. AT&T (k1, k2): r/m = k1,
    /// reg = k2, vvvv unused. Same pp/W size classes as the 3-op forms.
    fn encode_kopmask_2op(&mut self, ops: &[Operand], opcode: u8, size: u8) -> Result<(), String> {
        if ops.len() != 2 {
            return Err("kopmask 2-op requires 2 operands".to_string());
        }
        let (pp, w) = match size {
            8 => (0u8, 1u8),
            4 => (1u8, 1u8),
            2 => (0u8, 0u8),
            1 => (1u8, 0u8),
            _ => return Err("bad kopmask size".to_string()),
        };
        match (&ops[0], &ops[1]) {
            (Operand::Register(a), Operand::Register(b))
                if is_kreg(&a.name) && is_kreg(&b.name) =>
            {
                let a_num = reg_num(&a.name).ok_or("bad k register")?;
                let b_num = reg_num(&b.name).ok_or("bad k register")?;
                self.emit_vex(false, false, false, 1, w, 0, 0, pp);
                self.bytes.push(opcode);
                self.bytes.push(self.modrm(3, b_num, a_num));
                Ok(())
            }
            _ => Err("kopmask 2-op requires k registers".to_string()),
        }
    }

    /// Opmask shift by imm8: kshiftl/r. AT&T ($imm, ksrc, kdst): r/m = src,
    /// reg = dst, vvvv unused. Unlike every other k-instruction these live
    /// in the 0F3A map (GAS 2.47: `kshiftrb $3, %k6, %k5` = `c4 e3 79 30 ee
    /// 03`), which is why GAS ignores `{vex2}` on them — VEX2 cannot encode
    /// mm=3. pp is always 66; W picks the width pair (b/w share one opcode,
    /// d/q another): b=W0 w=W1 d=W0 q=W1.
    fn encode_kshift(&mut self, ops: &[Operand], opcode: u8, w: u8) -> Result<(), String> {
        if ops.len() != 3 {
            return Err("kshift requires 3 operands".to_string());
        }
        match (&ops[0], &ops[1], &ops[2]) {
            (
                Operand::Immediate(ImmediateValue::Integer(imm)),
                Operand::Register(src),
                Operand::Register(dst),
            ) if is_kreg(&src.name) && is_kreg(&dst.name) => {
                let src_num = reg_num(&src.name).ok_or("bad k register")?;
                let dst_num = reg_num(&dst.name).ok_or("bad k register")?;
                self.emit_vex(false, false, false, 3, w, 0, 0, 1);
                self.bytes.push(opcode);
                self.bytes.push(self.modrm(3, dst_num, src_num));
                self.bytes.push(*imm as u8);
                Ok(())
            }
            _ => Err("kshift requires $imm, k, k operands".to_string()),
        }
    }

    /// Main mnemonic dispatch.
    fn encode_evex_insert_lane(
        &mut self,
        ops: &[Operand],
        mnemonic: &str,
        w: u8,
        opcode: u8,
    ) -> Result<(), String> {
        let (lane_width, vector_min_width) = if matches!(opcode, 0x18 | 0x38) {
            (0, 1)
        } else {
            (1, 2)
        };
        avx::check_evex_lane_insert_shape(mnemonic, ops, lane_width, vector_min_width)?;
        Self::check_imm8_unsigned(mnemonic, ops)?;
        self.encode_evex_3src_imm(ops, 3, 1, w, opcode, true)
    }

    fn encode_evex_extract_lane(
        &mut self,
        ops: &[Operand],
        mnemonic: &str,
        w: u8,
        opcode: u8,
    ) -> Result<(), String> {
        let (lane_width, source_min_width) = if matches!(opcode, 0x19 | 0x39) {
            (0, 1)
        } else {
            (1, 2)
        };
        avx::check_evex_lane_extract_shape(mnemonic, ops, lane_width, source_min_width)?;
        Self::check_imm8_unsigned(mnemonic, ops)?;
        self.encode_evex_extract_imm(ops, 3, 1, w, opcode)
    }

    fn encode_vnni_int16_vex(
        &mut self,
        ops: &[Operand],
        mnemonic: &str,
        opcode: u8,
    ) -> Result<(), String> {
        avx::check_vex_same_vector_width(mnemonic, ops)?;
        self.encode_avx_3op_38_pp(ops, opcode, 2)
    }

    pub(crate) fn encode_mnemonic(&mut self, instr: &Instruction) -> Result<(), String> {
        // GNU as treats mnemonics case-insensitively (glibc .S files use
        // uppercase `LOCK`); normalize before dispatch.
        let mnemonic_raw = instr.mnemonic.to_ascii_lowercase();
        // GAS 2.47 accepts a `.s` suffix on any instruction mnemonic. It is
        // ignored wherever the encoding is unambiguous (`addl.s (%rax),%ecx`
        // == `addl`, `vpaddd.s` == `vpaddd`, `nop.s` == `nop`; on branches
        // `.s` forces the short form, which is already LCCC's default). The
        // one exception: when both operands are registers of a direction-bit
        // instruction, GAS flips to the alternate encoding (`movl.s %eax,%ebx`
        // is `8b d8`, not `89 c3`; `vmovdqa32.s %zmm5,%zmm6` is `7f ee`, not
        // `6f f5`) — same instruction, same operands, other direction bit.
        // The `s_flip` flag carries that request to the direction-bit
        // encoders (mov-rr, the EVEX/VEX/SSE vmov families, the scalar
        // movss/movsd paths); memory forms and non-direction instructions
        // ignore it, exactly as GAS does (`addl.s` == `addl`).
        // Standalone prefixes (`lock.s`) are NOT stripped: GAS rejects them,
        // and stripping would silently drop their operands.
        let mut stripped_s = false;
        let mnemonic_raw = match mnemonic_raw.strip_suffix(".s") {
            Some(base)
                if !matches!(
                    base,
                    "lock"
                        | "xacquire"
                        | "xrelease"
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
                stripped_s = true;
                base.to_string()
            }
            _ => mnemonic_raw,
        };
        self.s_flip = stripped_s;
        // Infer suffix for unsuffixed mnemonics (e.g., push -> pushq, mov -> movl)
        // This enables assembling hand-written .s files that omit AT&T size suffixes.
        let suffixed = infer_suffix(&mnemonic_raw, &instr.operands);
        let mnemonic = suffixed.as_str();
        let ops = &instr.operands;
        check_sse34_operands(mnemonic, ops, true)?;

        // Validate role-specific widths before either forced or automatic
        // EVEX dispatch can reinterpret malformed register names.
        let evex_shift_memory = check_packed_shift_shape(mnemonic, ops)?;

        // `{evex}` forces the EVEX encoding (GAS 2.47 semantics, byte-probed
        // over the whole promoted set): AVX/EVEX-native instructions take
        // their EVEX arm via try_encode_evex; `cmp`/`test` promote to
        // CCMP/CTEST with the always-true condition (SCC = 0xA, the APX
        // replacement for the parity codes); everything else falls through
        // — arms with internal APX handling (ALU, unary, shifts, BMI2,
        // crc32, ...) emit the map-4 promotion, and the post-check in
        // `encode()` turns any silent legacy fallback into GAS's exact
        // `no EVEX encoding for `<m>'' reject.
        if self.apx_evex {
            if let Some(result) = self.try_encode_evex(mnemonic, ops) {
                return result;
            }
            if let Some((stem, size)) = promoted::promoted_stem_size(mnemonic) {
                let is_test = stem == "test";
                let size = if size == 0 {
                    apx::infer_ccmp_size(ops)
                } else {
                    size
                };
                return self.encode_ccmp_test(ops, size, apx::APX_CC_T, is_test);
            }
        }

        // SOUNDNESS GATE. Reject malformed operands BEFORE dispatch.
        //
        // Every encoder below derives the operand size from ONE operand (a
        // suffix, or the first register it finds) and encodes the others with
        // that size. When the operands disagree the result is not an error but
        // a DIFFERENT, silently wrong instruction: `mov %rax,%eax` encoded as
        // `mov %rax,%rax`, `movq %xmm0,%ymm1` as `movq %xmm0,%rcx`,
        // `mov (%rax,%rsp,4),%rbx` as an index-less address. GAS rejects all
        // of these; accepting them turns a typo in hand-written assembly into
        // a miscompile with no diagnostic.
        validate_operands(mnemonic, ops)?;

        if mnemonic.starts_with("ccmp") {
            return self.encode_ccmp(ops, mnemonic);
        }
        if mnemonic.starts_with("ctest") {
            return self.encode_ctest(ops, mnemonic);
        }
        if mnemonic.starts_with("cfcmov") {
            return self.encode_cfcmovcc(ops, mnemonic);
        }
        if mnemonic.starts_with("imulzu") {
            return self.encode_imulzu(ops, mnemonic);
        }

        // XOP / LWP (AMD 0x8F escape): mnemonic-disjoint from every VEX/
        // EVEX family, so a first-hit dispatch here is unambiguous and the
        // legacy tables never see these spellings.
        if Self::is_xop_mnemonic(mnemonic) {
            return self.try_encode_xop(mnemonic, ops).unwrap();
        }

        // AVX-512: zmm, k, masking, and xmm/ymm16–31 all require EVEX.
        // xmm/ymm0–15 stay on the VEX path (shorter). Without the high-reg
        // check, xmm16 would wrap into the 3-bit VEX/ModRM fields as xmm0.
        let has_zmm_or_k = ops.iter().any(operand_needs_evex);
        // Dual-encoded VEX/EVEX mnemonics (AVX-VNNI ∩ AVX512-VNNI, all four
        // including the saturating `s` forms, plus the AVX-IFMA ∩
        // AVX512-IFMA pair): GAS emits the EVEX row by default even when the
        // VEX form is shorter (`vpdpbusds %ymm2,%ymm1,%ymm0` =
        // `62 f2 75 28 51 c2`; GAS 2.44 and llvm-mc 23 byte-probed, both
        // modes). The INT8/INT16 variants (vpdpbssd, vpdpwusd, ...) have no
        // EVEX form and stay VEX. The {vex} hint (handled below) forces the
        // VEX row (`{vex} vpmadd52huq %ymm3,%ymm1,%ymm2` = `c4 e2 f5 b5 d3`).
        let prefer_evex = matches!(
            mnemonic,
            "vpdpbusd" | "vpdpbusds" | "vpdpwssd" | "vpdpwssds" | "vpmadd52luq" | "vpmadd52huq"
        ) || avx::vcvt_params(mnemonic).is_some_and(|params| params.prefer_evex)
            || evex_shift_memory;
        // {vex}/{vex2}/{vex3} (GAS 2.47): the EVEX encoding is forbidden.
        // Anything only EVEX can express is rejected, in GAS's order:
        //   zmm / EGPR memory / xmm-ymm 16-31  -> `unsupported instruction'
        //   write mask or {z} (without zmm)   -> `unsupported masking'
        //   broadcast {1toN}                  -> `unknown vector operation'
        //   EVEX-only mnemonic, VEX-fitting regs -> `no VEX/XOP encoding'
        //   non-`v' mnemonic (no VEX row at all) -> `no VEX/XOP encoding'
        // Dual-encoded and plain VEX mnemonics fall through to their VEX
        // rows (`{vex} vpdpbusd %ymm3,%ymm1,%ymm2` = `c4 e2 75 50 d3`).
        if self.vex_hint.is_some() {
            // Keep genuine mnemonic endings (`vpabsq`, not `vpabs`) while
            // dropping the scalar unsigned-conversion source-width suffixes
            // that GAS omits from this diagnostic.
            let stem = vex_error_stem(mnemonic);
            let egpr_mem = ops.iter().any(|op| {
                matches!(op, Operand::Memory(m) if
                    m.base.as_ref().is_some_and(|b| gp_id(&b.name).is_some_and(|id| id >= 16))
                    || m.index.as_ref().is_some_and(|i| gp_id(&i.name).is_some_and(|id| id >= 16)))
            });
            let has_zmm = ops
                .iter()
                .any(|op| matches!(op, Operand::Register(r) if is_zmm(&r.name)));
            let high_vec = ops
                .iter()
                .any(|op| matches!(op, Operand::Register(r) if needs_evex_rprime(&r.name)));
            let vex_family = (mnemonic.starts_with('v') && !matches!(mnemonic, "verr" | "verw"))
                || is_bmi_vex_mnemonic(mnemonic);
            let egpr_data = ops.iter().any(|op| {
                matches!(op,
                Operand::Register(r) if gp_id(&r.name).is_some_and(|id| id >= 16))
            });
            if has_zmm || egpr_mem || egpr_data || high_vec {
                return Err(format!("unsupported instruction `{stem}'"));
            }
            let masked = ops.iter().any(|op| op_decor(op).0 || op_decor(op).1);
            if masked {
                return Err(format!("unsupported masking for `{stem}'"));
            }
            let membcst = ops
                .iter()
                .any(|op| matches!(op, Operand::Memory(m) if m.broadcast.is_some()));
            if membcst {
                // GAS reports the raw decorator token.
                let tok = ops
                    .iter()
                    .find_map(|op| match op {
                        Operand::Memory(m) => m.broadcast.map(|n| format!("{{1to{n}}}")),
                        _ => None,
                    })
                    .unwrap_or_else(|| "{1toN}".to_string());
                return Err(format!("unknown vector operation: `{tok}'"));
            }
            if evex_only_mnemonic(mnemonic) || !vex_family {
                return Err(format!("no VEX/XOP encoding for `{stem}'"));
            }
        }
        // An EGPR feature — a memory address (r16-r31 base/index) OR a GPR
        // data operand >= r16 — is only encodable with an EVEX or REX2
        // prefix. AVX mnemonics must take the EVEX arm so the B4/X4 bits
        // are emitted (`vcvtsd2si 8(%r20),%rax`, `vpinsrd $1,%r22d,...`);
        // non-AVX mnemonics fall through to their APX/REX2 arms below
        // (try_encode_evex returns None for them), and the encode() EGPR
        // gate rejects anything that silently dropped the EGPR.
        if !has_zmm_or_k
            && self.vex_hint.is_none()
            && ops.iter().any(|op| {
                matches!(op, Operand::Memory(m) if
                    m.base.as_ref().is_some_and(|b| gp_id(&b.name).is_some_and(|id| id >= 16))
                    || m.index.as_ref().is_some_and(|i| gp_id(&i.name).is_some_and(|id| id >= 16)))
                    || matches!(op, Operand::Register(r) if
                        gp_id(&r.name).is_some_and(|id| id >= 16))
            })
        {
            if let Some(result) = self.try_encode_evex(mnemonic, ops) {
                return result;
            }
        }
        // Mnemonics with NO VEX encoding (EVEX is the only form): must be
        // routed to the EVEX table even for 128/256-bit (xmm/ymm) operands.
        // NOTE the order inside `matches!` is grouping, not semantics; every
        // AVX512DQ/F scalar-control mnemonic and the whole unsigned-convert
        // family (probed: GAS 2.47 has no VEX spelling for any of them)
        // must be listed here or their xmm/ymm-only forms never reach the
        // EVEX table and die as `unhandled instruction`.
        let evex_only = evex_only_mnemonic(mnemonic);
        if (has_zmm_or_k || evex_only || prefer_evex) && self.vex_hint.is_none() {
            if let Some(result) = self.try_encode_evex(mnemonic, ops) {
                return result;
            }
            // No EVEX form: instructions without a 512-bit/masked encoding
            // (vphaddw, vpsignb, vpslldq, vperm2i128, ...) must be REJECTED,
            // never silently encoded as 128-bit VEX. GAS orders the
            // diagnostic by cause: an impossible zmm operand is `operand
            // type mismatch', a write mask is `unsupported masking', an
            // explicit broadcast is `no EVEX encoding' (all stemmed).
            let stem = decor_stem(mnemonic);
            let has_zmm = ops
                .iter()
                .any(|op| matches!(op, Operand::Register(r) if is_zmm(&r.name)));
            if has_zmm {
                return Err(format!("operand type mismatch for `{stem}'"));
            }
            let masked = ops.iter().any(|op| op_decor(op).0 || op_decor(op).1);
            if masked {
                return Err(format!("unsupported masking for `{stem}'"));
            }
            let membcst = ops
                .iter()
                .any(|op| matches!(op, Operand::Memory(m) if m.broadcast.is_some()));
            if membcst {
                return Err(format!("no EVEX encoding for `{stem}'"));
            }
            return Err(format!(
                "{}: no AVX-512/EVEX form for these operands (zmm/k/masked)",
                mnemonic
            ));
        }

        // Pinned VEX aliases need the source-width LL even for a memory
        // source and XMM destination. VCVTNEPS2BF16 also reaches its VEX row
        // only under an explicit {vex} selector; its default remains EVEX.
        if avx::vcvt_params(mnemonic).is_some_and(|params| {
            params.vex.is_some() && (params.pinned_ll.is_some() || params.prefer_evex)
        }) {
            return self.encode_vcvt(ops, mnemonic);
        }

        match mnemonic {
            // Data movement
            "movq" => {
                // Check if any operand is an XMM register - route to SSE movq
                let has_xmm = ops
                    .iter()
                    .any(|op| matches!(op, Operand::Register(r) if is_xmm(&r.name)));
                let has_mmx = ops
                    .iter()
                    .any(|op| matches!(op, Operand::Register(r) if is_mmx(&r.name)));
                let has_seg = ops
                    .iter()
                    .any(|op| matches!(op, Operand::Register(r) if is_segment_reg(&r.name)));
                let has_cr = ops
                    .iter()
                    .any(|op| matches!(op, Operand::Register(r) if is_control_reg(&r.name)));
                let has_dr = ops
                    .iter()
                    .any(|op| matches!(op, Operand::Register(r) if is_debug_reg(&r.name)));
                if has_xmm {
                    self.encode_movq_xmm(ops)
                } else if has_mmx {
                    self.encode_mmx_movq(ops)
                } else if has_seg {
                    self.encode_mov_seg(ops, Some(8))
                } else if has_cr {
                    self.encode_mov_cr(ops)
                } else if has_dr {
                    self.encode_mov_dr(ops)
                } else {
                    self.encode_mov(ops, 8)
                }
            }
            "movl" => {
                if ops
                    .iter()
                    .any(|op| matches!(op, Operand::Register(r) if is_segment_reg(&r.name)))
                {
                    self.encode_mov_seg(ops, Some(4))
                } else if ops
                    .iter()
                    .any(|op| matches!(op, Operand::Register(r) if is_control_reg(&r.name)))
                {
                    self.encode_mov_cr(ops)
                } else if ops
                    .iter()
                    .any(|op| matches!(op, Operand::Register(r) if is_debug_reg(&r.name)))
                {
                    self.encode_mov_dr(ops)
                } else {
                    self.encode_mov(ops, 4)
                }
            }
            "movw" => {
                if ops
                    .iter()
                    .any(|op| matches!(op, Operand::Register(r) if is_segment_reg(&r.name)))
                {
                    self.encode_mov_seg(ops, Some(2))
                } else {
                    self.encode_mov(ops, 2)
                }
            }
            // A segment register is no byte: without this, its number was
            // taken for a byte register's (`movb %fs,(%rax)` came out as
            // `mov %ah,(%rax)`).
            "movb"
                if ops
                    .iter()
                    .any(|op| matches!(op, Operand::Register(r) if is_segment_reg(&r.name))) =>
            {
                Err("operand type mismatch for `mov'".to_string())
            }
            "movb" => self.encode_mov(ops, 1),
            "movabs" => self.encode_movabs(ops),
            "movabsq" | "movabsl" => self.encode_movabs_sized(ops, mnemonic),
            "movabsw" | "movabsb" => self.encode_movabs_sized(ops, mnemonic),
            "movslq" => self.encode_movsx(ops, 4, 8),
            "movsbq" => self.encode_movsx(ops, 1, 8),
            "movswq" => self.encode_movsx(ops, 2, 8),
            "movsbl" => self.encode_movsx(ops, 1, 4),
            "movswl" => self.encode_movsx(ops, 2, 4),
            "movzbq" | "movzbl" => {
                self.encode_movzx(ops, 1, if mnemonic == "movzbq" { 8 } else { 4 })
            }
            "movzwq" | "movzwl" => {
                self.encode_movzx(ops, 2, if mnemonic == "movzwq" { 8 } else { 4 })
            }
            "movzb" => self.encode_movzx_infer_dst(ops, 1),
            "movzw" => self.encode_movzx_infer_dst(ops, 2),
            "movzx" => self.encode_movzx_infer_both(ops),
            "movsx" => self.encode_movsx_infer_both(ops),
            // `movs{b,w,l}` with OPERANDS: register (or memory+register)
            // operands are the MOVSX spellings (`movsl %eax,%rax` =
            // movsxd — GAS 2.47 byte-probed: 48 63 c0; `movsl %eax,%ecx`
            // is REJECTED, movsl requires a 64-bit destination). Two
            // MEMORY operands are the string form and fall through to the
            // string-op dispatcher below (`movsl (%esi),(%edi)` = 67 a5).
            "movsb" if has_reg_operand(ops) => self.encode_movsx_infer_dst(ops, 1),
            "movsw" if has_reg_operand(ops) => self.encode_movsx_infer_dst(ops, 2),
            "movsl" if has_reg_operand(ops) => self.encode_movsx(ops, 4, 8),
            // movsq has NO movsx spelling: registers are an error
            // (`movsq %eax,%rax` — GAS: "operand type mismatch for `movs'").

            // LEA
            "leaq" => self.encode_lea(ops, 8),
            "leal" => self.encode_lea(ops, 4),
            // 16-bit LEA is a legal GAS form (66 8d 08 for
            // `leaw (%rax),%cx`); routing it through the same encoder
            // covers the kernel's mixed-width address arithmetic.
            "leaw" => self.encode_lea(ops, 2),

            // Stack ops
            "pushq" => self.encode_push(ops, 8),
            "popq" => self.encode_pop(ops),
            // There is no 32-bit push, pop or descriptor-table access in
            // 64-bit code, and GNU as has no `l` form of them there.  Each
            // was assembled as the 64-bit instruction: `pushl counter`
            // pushed eight bytes where four were written.  (A `.code32`
            // stretch goes to the IA-32 encoder and has them.)
            "pushl" | "popl" | "pushfl" | "popfl" | "sgdtl" | "sidtl" | "lgdtl" | "lidtl" => {
                Err(format!(
                    "invalid instruction suffix for `{}'",
                    &mnemonic[..mnemonic.len() - 1]
                ))
            }
            "pushp" => self.encode_pushp(ops, false),
            "popp" => self.encode_pushp(ops, true),
            "push2" => self.encode_push2(ops, false),
            "push2p" => self.encode_push2(ops, true),
            "pop2" => self.encode_pop2(ops, false),
            "pop2p" => self.encode_pop2(ops, true),
            "jmpabs" => self.encode_jmpabs(ops),

            // Arithmetic
            "addq" | "addl" | "addw" | "addb" => self.encode_alu(ops, mnemonic, 0),
            "orq" | "orl" | "orw" | "orb" => self.encode_alu(ops, mnemonic, 1),
            "adcq" | "adcl" => self.encode_alu(ops, mnemonic, 2),
            "sbbq" | "sbbl" => self.encode_alu(ops, mnemonic, 3),
            "andq" | "andl" | "andw" | "andb" => self.encode_alu(ops, mnemonic, 4),
            "subq" | "subl" | "subw" | "subb" => self.encode_alu(ops, mnemonic, 5),
            "xorq" | "xorl" | "xorw" | "xorb" => self.encode_alu(ops, mnemonic, 6),
            "cmpq" | "cmpl" | "cmpw" | "cmpb" => self.encode_alu(ops, mnemonic, 7),
            "testq" | "testl" | "testw" | "testb" => self.encode_test(ops, mnemonic),

            // Multiply/divide
            "imulq" => self.encode_imul(ops, 8),
            "imull" => self.encode_imul(ops, 4),
            "mulq" => self.encode_unary_rm(ops, 4, 8),
            "divq" => self.encode_div_idiv(ops, 6, 8, "div"),
            "divl" => self.encode_div_idiv(ops, 6, 4, "div"),
            "idivq" => self.encode_div_idiv(ops, 7, 8, "idiv"),
            "idivl" => self.encode_div_idiv(ops, 7, 4, "idiv"),

            // Unary
            "negq" => self.encode_unary_rm(ops, 3, 8),
            "negl" => self.encode_unary_rm(ops, 3, 4),
            "notq" => self.encode_unary_rm(ops, 2, 8),
            "notl" => self.encode_unary_rm(ops, 2, 4),
            "incq" => self.encode_inc_dec(ops, 0, 8),
            "incl" => self.encode_inc_dec(ops, 0, 4),
            "incw" => self.encode_inc_dec(ops, 0, 2),
            "incb" => self.encode_inc_dec(ops, 0, 1),
            "decq" => self.encode_inc_dec(ops, 1, 8),
            "decl" => self.encode_inc_dec(ops, 1, 4),
            "decw" => self.encode_inc_dec(ops, 1, 2),
            "decb" => self.encode_inc_dec(ops, 1, 1),

            // Shifts
            // GNU as aliases: sal* == shl* (same opcode 4)
            "shlq" | "shll" | "shlw" | "shlb" | "salq" | "sall" | "salw" | "salb" => {
                self.encode_shift(ops, mnemonic, 4)
            }
            "shrq" | "shrl" | "shrw" | "shrb" => self.encode_shift(ops, mnemonic, 5),
            "sarq" | "sarl" | "sarw" | "sarb" => self.encode_shift(ops, mnemonic, 7),
            "rolq" | "roll" | "rolw" | "rolb" => self.encode_shift(ops, mnemonic, 0),
            "rorq" | "rorl" | "rorw" | "rorb" => self.encode_shift(ops, mnemonic, 1),

            // Double-precision shifts
            "shldq" => self.encode_double_shift(ops, 0xA4, 8),
            "shrdq" => self.encode_double_shift(ops, 0xAC, 8),
            "shldw" => self.encode_double_shift(ops, 0xA4, 2),
            "shrdw" => self.encode_double_shift(ops, 0xAC, 2),

            // Sign extension.  Both the AT&T spellings and the Intel aliases GAS
            // accepts map onto the same three opcodes, distinguished only by the
            // operand-size prefix: 0x98 widens AL/AX/EAX into AX/EAX/RAX, 0x99
            // widens AX/EAX/RAX into DX:AX/EDX:EAX/RDX:RAX.
            "cbtw" | "cbw" => {
                self.bytes.extend_from_slice(&[0x66, 0x98]);
                Ok(())
            }
            "cwtl" | "cwde" => {
                self.bytes.push(0x98);
                Ok(())
            }
            "cltq" | "cdqe" => {
                self.bytes.extend_from_slice(&[0x48, 0x98]);
                Ok(())
            }
            "cwtd" | "cwd" => {
                self.bytes.extend_from_slice(&[0x66, 0x99]);
                Ok(())
            }
            "cltd" | "cdq" => {
                self.bytes.push(0x99);
                Ok(())
            }
            "cqto" | "cqo" => {
                self.bytes.extend_from_slice(&[0x48, 0x99]);
                Ok(())
            }

            // Byte swap
            "bswapl" => self.encode_bswap(ops, 4),
            "bswapq" => self.encode_bswap(ops, 8),

            // Bit operations
            "lzcntl" | "lzcntq" | "lzcntw" | "tzcntl" | "tzcntq" | "tzcntw" | "popcntl"
            | "popcntq" | "popcntw" => self.encode_bit_count(ops, mnemonic),
            // Suffix-less spellings. GCC and hand-written kernel assembly write
            // `tzcnt %rcx,%rax` (arch/x86/include/asm/bitops.h); the operand
            // size is implied by the registers, exactly as for `bsf`/`bswap`.
            "tzcnt" | "lzcnt" | "popcnt" => {
                let size = ops
                    .iter()
                    .find_map(|o| match o {
                        Operand::Register(r) => Some(infer_reg_size(&r.name)),
                        _ => None,
                    })
                    .unwrap_or(8);
                // No byte form (`{evex} lzcnt (%rbx), %cl` was assembled
                // as `lzcnt (%rbx), %rcx`).
                if size == 1 {
                    return Err(format!("operand size mismatch for `{mnemonic}'"));
                }
                let suffixed = match (mnemonic, size) {
                    (m, 2) => format!("{}w", m),
                    (m, 4) => format!("{}l", m),
                    (m, _) => format!("{}q", m),
                };
                self.encode_bit_count(ops, &suffixed)
            }
            "bsfl" | "bsfq" | "bsrl" | "bsrq" => self.encode_bsf_bsr(ops, mnemonic),
            "btq" | "btl" | "btsq" | "btsl" | "btrq" | "btrl" | "btcq" | "btcl" => {
                self.encode_bt(ops, mnemonic)
            }

            // Conditional set
            "sete" | "setz" | "setne" | "setnz" | "setl" | "setle" | "setg" | "setge" | "setb"
            | "setc" | "setbe" | "seta" | "setae" | "setnc" | "setnb" | "setnp" | "setp"
            | "sets" | "setns" | "seto" | "setno" | "setnae" | "setnbe" | "setnge" | "setng"
            | "setnle" | "setnl" | "setpe" | "setpo" => self.encode_setcc(ops, mnemonic),

            // Conditional move
            "cmoveq" | "cmovneq" | "cmovlq" | "cmovleq" | "cmovgq" | "cmovgeq" | "cmovbq"
            | "cmovbeq" | "cmovaq" | "cmovaeq" | "cmovel" | "cmovnel" | "cmovll" | "cmovlel"
            | "cmovgl" | "cmovgel" | "cmovbl" | "cmovbel" | "cmoval" | "cmovael" | "cmovew"
            | "cmovnew" | "cmovlw" | "cmovlew" | "cmovgw" | "cmovgew" | "cmovbw" | "cmovbew"
            | "cmovaw" | "cmovaew" => self.encode_cmovcc(ops, mnemonic),

            // Jumps (jmpq is a common AT&T alias for jmp on x86-64)
            "jmp" | "jmpq" | "jmpw" => self.encode_jmp(ops, mnemonic),
            "ljmpl" | "ljmpq" | "ljmp" | "ljmpw" => self.encode_ljmp(ops, mnemonic),
            "lcalll" | "lcallq" | "lcall" | "lcallw" => self.encode_lcall(ops, mnemonic),
            "je" | "jz" | "jne" | "jnz" | "jl" | "jle" | "jg" | "jge" | "jb" | "jbe" | "ja"
            | "jae" | "js" | "jns" | "jo" | "jno" | "jp" | "jnp" | "jc" | "jnc" => {
                self.encode_jcc(ops, mnemonic)
            }
            // GAS accepts every canonical and negated condition-code alias:
            // jna/jnbe, jng/jnle, jnge/jnl, jpe/jpo, etc.  Keep this guarded
            // fallback next to the explicit hot set so future aliases are handled
            // without routing non-Jcc mnemonics such as jmp/jrcxz/loop here.
            _ if mnemonic.starts_with('j')
                && mnemonic.len() > 1
                && cc_from_mnemonic(&mnemonic[1..]).is_ok() =>
            {
                self.encode_jcc(ops, mnemonic)
            }

            // Call/return (callq/retq are common AT&T aliases on x86-64)
            "call" | "callq" | "callw" => self.encode_call(ops, mnemonic),
            "ret" | "retq" => {
                if ops.is_empty() {
                    self.bytes.push(0xC3);
                } else if let [Operand::Immediate(ImmediateValue::Integer(val))] = ops.as_slice() {
                    // GAS accepts the union of signed and unsigned 16-bit
                    // values; truncating anything else changes stack cleanup.
                    if !(-32768..=65535).contains(val) {
                        return Err("ret immediate out of range".to_string());
                    }
                    self.bytes.push(0xC2);
                    self.bytes.extend_from_slice(&(*val as u16).to_le_bytes());
                } else {
                    return Err("unsupported ret operand".to_string());
                }
                Ok(())
            }

            // A prefix word that is the whole statement is its byte (used
            // when prefix and instruction are on separate lines or
            // separated by ; in inline asm, e.g., "lock ; cmpxchg %r, %m",
            // "rep; nop"; GCC writes `rex64` on the line in front of the
            // `call` of its TLS sequence). Every prefix word, as in GNU as:
            // `lock` and the `rep`s were, and `data16`, `addr32`, the
            // segments, `notrack`, the HLE hints and the REX words were "no
            // such instruction".
            //
            // `ops.is_empty()` is LOAD-BEARING: without it a line the parser
            // mis-shaped (`REP MOVSQ` pre-case-fix, or `rep; zzz` typos)
            // reached this arm and emitted a BARE 0xF3 while silently
            // dropping the operands. GAS rejects `rep` with operands it
            // cannot attach ("suffix or operands invalid"), so does this.
            word if ops.is_empty() && is_prefix_word(word) => {
                let byte = lone_prefix_byte(word)?;
                self.bytes.push(byte);
                Ok(())
            }

            // System instructions
            "syscall" => {
                self.bytes.extend_from_slice(&[0x0F, 0x05]);
                Ok(())
            }
            "sysretq" => {
                self.bytes.extend_from_slice(&[0x48, 0x0F, 0x07]);
                Ok(())
            }
            "sysret" | "sysretl" => {
                self.bytes.extend_from_slice(&[0x0F, 0x07]);
                Ok(())
            }
            "sysenter" => {
                self.bytes.extend_from_slice(&[0x0F, 0x34]);
                Ok(())
            }
            "sysexitq" => {
                self.bytes.extend_from_slice(&[0x48, 0x0F, 0x35]);
                Ok(())
            }
            "sysexit" => {
                self.bytes.extend_from_slice(&[0x0F, 0x35]);
                Ok(())
            }
            "iretq" | "iretl" => {
                if mnemonic == "iretq" {
                    self.bytes.extend_from_slice(&[0x48, 0xCF]); // REX.W + IRET
                } else {
                    self.bytes.push(0xCF); // IRET (32-bit)
                }
                Ok(())
            }
            "lretq" | "lret" | "lretl" => {
                let is_64 = mnemonic == "lretq";
                if ops.is_empty() {
                    if is_64 {
                        self.bytes.extend_from_slice(&[0x48, 0xCB]); // REX.W + RETF
                    } else {
                        self.bytes.push(0xCB); // RETF
                    }
                } else if let Some(Operand::Immediate(ImmediateValue::Integer(val))) = ops.first() {
                    if is_64 {
                        self.bytes.push(0x48); // REX.W
                    }
                    self.bytes.push(0xCA); // RETF imm16
                    self.bytes.extend_from_slice(&(*val as u16).to_le_bytes());
                } else {
                    return Err("unsupported lret operand".to_string());
                }
                Ok(())
            }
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
            "wbinvd" => {
                self.bytes.extend_from_slice(&[0x0F, 0x09]);
                Ok(())
            }
            "invd" => {
                self.bytes.extend_from_slice(&[0x0F, 0x08]);
                Ok(())
            }

            // VMX instructions
            "vmcall" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xC1]);
                Ok(())
            }
            "vmlaunch" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xC2]);
                Ok(())
            }
            "vmresume" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xC3]);
                Ok(())
            }
            "vmxoff" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xC4]);
                Ok(())
            }
            "vmmcall" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xD9]);
                Ok(())
            }
            "vmfunc" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xD4]);
                Ok(())
            }
            "vmread" | "vmwrite" => self.encode_vmread_vmwrite(ops, mnemonic),
            "vmptrld" => self.encode_vmx_pointer(ops, mnemonic, None, 6),
            "vmptrst" => self.encode_vmx_pointer(ops, mnemonic, None, 7),
            "vmclear" => self.encode_vmx_pointer(ops, mnemonic, Some(0x66), 6),
            "vmxon" => self.encode_vmx_pointer(ops, mnemonic, Some(0xF3), 6),
            "invept" => self.encode_invept_invvpid(ops, mnemonic, 0x80),
            "invvpid" => self.encode_invept_invvpid(ops, mnemonic, 0x81),

            // No-ops and misc
            "nop" if ops.is_empty() => {
                self.bytes.push(0x90);
                Ok(())
            }
            // `nop r/m16` and `nop r/m32` (0F 1F /0) are the multi-byte NOPs.
            // Compilers and hand-written asm emit them explicitly to pad hot
            // code, so the assembler must accept the operand form.
            "nop" => self.encode_nop_rm(ops, None),
            "nopl" => self.encode_nop_rm(ops, Some(4)),
            "nopw" => self.encode_nop_rm(ops, Some(2)),
            "nopq" => self.encode_nop_rm(ops, Some(8)),
            "hlt" => {
                self.bytes.push(0xF4);
                Ok(())
            }
            "leave" | "leaveq" => {
                self.bytes.push(0xC9);
                Ok(())
            }
            "ud2" => {
                self.bytes.extend_from_slice(&[0x0F, 0x0B]);
                Ok(())
            }
            "endbr64" => {
                self.bytes.extend_from_slice(&[0xF3, 0x0F, 0x1E, 0xFA]);
                Ok(())
            }
            "endbr32" => {
                self.bytes.extend_from_slice(&[0xF3, 0x0F, 0x1E, 0xFB]);
                Ok(())
            }
            // CET shadow stack: rdsspq %r64, rdsspd %r32
            "rdsspq" => {
                if let [Operand::Register(reg)] = ops.as_slice()
                    && is_reg64(&reg.name)
                {
                    let rm = reg_num(&reg.name)
                        .ok_or_else(|| format!("unknown register: {}", reg.name))?;
                    self.bytes.push(0xF3);
                    // REX.W prefix (with REX.B if needed for r8-r15)
                    let rex_b = if needs_rex_ext(&reg.name) { 1 } else { 0 };
                    self.bytes.push(0x48 | rex_b);
                    self.bytes.extend_from_slice(&[0x0F, 0x1E]);
                    self.bytes.push(0xC8 | rm);
                    Ok(())
                } else {
                    Err("rdsspq requires a 64-bit register operand".to_string())
                }
            }
            "rdsspd" => {
                if let [Operand::Register(reg)] = ops.as_slice()
                    && is_reg32(&reg.name)
                {
                    let rm = reg_num(&reg.name)
                        .ok_or_else(|| format!("unknown register: {}", reg.name))?;
                    self.bytes.push(0xF3);
                    if needs_rex_ext(&reg.name) {
                        self.bytes.push(0x41);
                    }
                    self.bytes.extend_from_slice(&[0x0F, 0x1E]);
                    self.bytes.push(0xC8 | rm);
                    Ok(())
                } else {
                    Err("rdsspd requires a 32-bit register operand".to_string())
                }
            }
            // CET shadow stack increment: incsspq %r64 / incsspd %r32
            // (F3 [REX.W] 0F AE /6 — same family as rdssp with reg field 6).
            "incsspq" => {
                if let [Operand::Register(reg)] = ops.as_slice()
                    && is_reg64(&reg.name)
                {
                    let rm = reg_num(&reg.name)
                        .ok_or_else(|| format!("unknown register: {}", reg.name))?;
                    self.bytes.push(0xF3);
                    let rex_b = if needs_rex_ext(&reg.name) { 1 } else { 0 };
                    self.bytes.push(0x48 | rex_b);
                    self.bytes.extend_from_slice(&[0x0F, 0xAE]);
                    self.bytes.push(0xE8 | rm);
                    Ok(())
                } else {
                    Err("incsspq requires a 64-bit register operand".to_string())
                }
            }
            "incsspd" => {
                if let [Operand::Register(reg)] = ops.as_slice()
                    && is_reg32(&reg.name)
                {
                    let rm = reg_num(&reg.name)
                        .ok_or_else(|| format!("unknown register: {}", reg.name))?;
                    self.bytes.push(0xF3);
                    if needs_rex_ext(&reg.name) {
                        self.bytes.push(0x41);
                    }
                    self.bytes.extend_from_slice(&[0x0F, 0xAE]);
                    self.bytes.push(0xE8 | rm);
                    Ok(())
                } else {
                    Err("incsspd requires a 32-bit register operand".to_string())
                }
            }
            // CET shadow-stack family (encodings verified against GNU as
            // 2.47, re-probed with the 2.47 oracle)
            "rstorssp" => self.encode_rstorssp(ops),
            "clrssbsy" => self.encode_clrssbsy(ops),
            "saveprevssp" => {
                if ops.is_empty() {
                    self.bytes.extend_from_slice(&[0xF3, 0x0F, 0x01, 0xEA]);
                    Ok(())
                } else {
                    Err("saveprevssp takes no operands".to_string())
                }
            }
            "setssbsy" => {
                if ops.is_empty() {
                    self.bytes.extend_from_slice(&[0xF3, 0x0F, 0x01, 0xE8]);
                    Ok(())
                } else {
                    Err("setssbsy takes no operands".to_string())
                }
            }
            "wrssd" => self.encode_wrss(ops, 4, false),
            "wrssq" => self.encode_wrss(ops, 8, false),
            "wrussd" => self.encode_wrss(ops, 4, true),
            "wrussq" => self.encode_wrss(ops, 8, true),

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
            // AMD Zen / cache-line / processor-register helpers omitted by
            // PR #462. Encodings match GAS 2.47: clzero 0F 01 FC, rdpru
            // 0F 01 FD, mcommit F3 0F 01 FA.
            "clflush" => self.encode_clflush(ops),
            // clflushopt is clflush with a 66 prefix; clwb reuses the opcode
            // with ModRM.reg = 6.
            "clflushopt" => {
                self.bytes.push(0x66);
                self.encode_sse_mem_only(ops, &[0x0F, 0xAE], 7)
            }
            "clwb" => {
                self.bytes.push(0x66);
                self.encode_sse_mem_only(ops, &[0x0F, 0xAE], 6)
            }
            // ADX: adcx is 66.0F38.F6, adox is F3.0F38.F6.
            "adcxl" => self.encode_adx(ops, 0x66, 4),
            "adcxq" => self.encode_adx(ops, 0x66, 8),
            "adoxl" => self.encode_adx(ops, 0xF3, 4),
            "adoxq" => self.encode_adx(ops, 0xF3, 8),
            "adcx" | "adox" => {
                // Suffixless: infer from the first register operand. ADX has
                // no 16/8-bit forms — GAS rejects those outright.
                let prefix = if mnemonic == "adcx" { 0x66 } else { 0xF3 };
                match ops.iter().find_map(|o| match o {
                    Operand::Register(r) => Some(infer_reg_size(&r.name)),
                    _ => None,
                }) {
                    Some(4) => self.encode_adx(ops, prefix, 4),
                    Some(8) => self.encode_adx(ops, prefix, 8),
                    _ => Err(format!("operand size mismatch for `{mnemonic}'")),
                }
            }

            // Direction flag
            "cld" => {
                self.bytes.push(0xFC);
                Ok(())
            }
            "std" => {
                self.bytes.push(0xFD);
                Ok(())
            }

            // String ops — bare and explicit-operand forms. The explicit
            // form carries the full GAS segment law (byte-probed 2.47):
            // the EDI-side operand must use %es (or none — ES is the
            // architectural default and an explicit %es is DROPPED, never
            // emitted as a redundant 0x26); the ESI side may use any
            // segment (%ds is dropped as its default). Prefix order is
            // segment, 0x67, 0x66/REX.W, opcode (`cmpsb %es:(%edi),%fs:(%esi)`
            // = 64 67 a6). `movsd`/`cmpsd` with operands stay SSE — only
            // their operand-LESS spellings are string ops here.
            "movsb" | "movsw" | "movsl" | "movsq" => self.encode_string_op(
                ops,
                0xA4,
                string_op_size(mnemonic)?,
                Some(0),
                Some(1),
                "movs",
            ),
            // Bare `movsd` is the string op (a5). EXPLICIT-operand movsd is
            // rejected by GAS on both readings — one memory operand hits
            // the string count check ("number of operands mismatch for
            // `movs'"), two memory operands fail the SSE shape check
            // ("operand type mismatch for `movsd'") — so only the bare
            // spelling routes here and every operand-carrying form falls
            // through to the SSE arm's validation.
            "movsd" if ops.is_empty() => {
                self.bytes.push(0xA5);
                Ok(())
            }
            "stosb" | "stosw" | "stosd" | "stosl" | "stosq" => {
                self.encode_string_op(ops, 0xAA, string_op_size(mnemonic)?, None, Some(0), "stos")
            }
            "lodsb" | "lodsw" | "lodsd" | "lodsl" | "lodsq" => {
                self.encode_string_op(ops, 0xAC, string_op_size(mnemonic)?, Some(0), None, "lods")
            }
            "scasb" | "scasw" | "scasd" | "scasl" | "scasq" => {
                self.encode_string_op(ops, 0xAE, string_op_size(mnemonic)?, None, Some(0), "scas")
            }
            "cmpsb" | "cmpsw" | "cmpsl" | "cmpsq" => self.encode_string_op(
                ops,
                0xA6,
                string_op_size(mnemonic)?,
                Some(1),
                Some(0),
                "cmps",
            ),
            // Same law as `movsd` above: only the bare spelling is the
            // string compare (a7); operand-carrying forms are SSE-shaped
            // and rejected by the SSE arm exactly like GAS.
            "cmpsd" if ops.is_empty() => {
                self.bytes.push(0xA7);
                Ok(())
            }

            // I/O string ops. The (%dx) side takes no segment; the EDI side
            // must be %es-or-none (`insb (%dx),%fs:(%edi)` — GAS: "`ins'
            // operand 2 must use `%es' segment").
            "insb" | "insw" | "insd" | "insl" => {
                self.encode_string_op(ops, 0x6C, string_op_size(mnemonic)?, None, Some(1), "ins")
            }
            "outsb" | "outsw" | "outsd" | "outsl" => {
                self.encode_string_op(ops, 0x6E, string_op_size(mnemonic)?, Some(0), None, "outs")
            }

            // Port I/O instructions

            // Atomic exchange
            "xchgb" | "xchgw" | "xchgl" | "xchgq" => self.encode_xchg(ops, mnemonic),

            // Lock-prefixed atomics (already have the lock prefix from the prefix handling)
            "cmpxchgb" | "cmpxchgw" | "cmpxchgl" | "cmpxchgq" => self.encode_cmpxchg(ops, mnemonic),
            "xaddb" | "xaddw" | "xaddl" | "xaddq" => self.encode_xadd(ops, mnemonic),

            // SSE/SSE2 floating-point
            "movss" => self.encode_sse_rr_rm(ops, &[0xF3, 0x0F, 0x10], &[0xF3, 0x0F, 0x11]),
            "movsd" => self.encode_sse_rr_rm(ops, &[0xF2, 0x0F, 0x10], &[0xF2, 0x0F, 0x11]),
            "movd" => self.encode_movd(ops),
            "movdqu" => self.encode_sse_rr_rm(ops, &[0xF3, 0x0F, 0x6F], &[0xF3, 0x0F, 0x7F]),
            "movupd" => self.encode_sse_rr_rm(ops, &[0x66, 0x0F, 0x10], &[0x66, 0x0F, 0x11]),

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
            "ucomisd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x2E]),
            "ucomiss" => self.encode_sse_op(ops, &[0x0F, 0x2E]),
            "xorpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x57]),
            "xorps" => self.encode_sse_op(ops, &[0x0F, 0x57]),
            "andpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x54]),
            "andps" => self.encode_sse_op(ops, &[0x0F, 0x54]),

            // SSE conversions
            "cvtsd2ss" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0x5A]),
            "cvtss2sd" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0x5A]),
            "cvtsi2sdq" => self.encode_sse_cvt_gp_to_xmm(ops, &[0xF2, 0x0F, 0x2A], 8),
            "cvtsi2ssq" => self.encode_sse_cvt_gp_to_xmm(ops, &[0xF3, 0x0F, 0x2A], 8),
            "cvtsd2siq" | "cvtsd2si" | "cvtss2siq" | "cvtss2si" | "cvttsd2siq" | "cvttsd2si"
            | "cvttss2siq" | "cvttss2si" => {
                // 0x2D converts with rounding, 0x2C truncates; F2 selects the
                // double source, F3 the single.  REX.W comes from the actual
                // destination register width, not from the mnemonic: an
                // unsuffixed `cvtsd2si %xmm0,%eax` is a 32-bit convert.
                let truncating = mnemonic.starts_with("cvtt");
                let is_sd = mnemonic.contains("sd2si");
                let prefix = if is_sd { 0xF2u8 } else { 0xF3 };
                let opcode = if truncating { 0x2Cu8 } else { 0x2D };
                let size = if mnemonic.ends_with('q') {
                    8
                } else {
                    match ops.get(1) {
                        Some(Operand::Register(d)) if is_reg64(&d.name) => 8,
                        _ => 4,
                    }
                };
                self.encode_sse_cvt_xmm_to_gp(ops, &[prefix, 0x0F, opcode], size)
            }
            "cvtsd2sil" => self.encode_sse_cvt_xmm_to_gp(ops, &[0xF2, 0x0F, 0x2D], 4),
            "cvtss2sil" => self.encode_sse_cvt_xmm_to_gp(ops, &[0xF3, 0x0F, 0x2D], 4),
            "cvttsd2sil" => self.encode_sse_cvt_xmm_to_gp(ops, &[0xF2, 0x0F, 0x2C], 4),
            "cvttss2sil" => self.encode_sse_cvt_xmm_to_gp(ops, &[0xF3, 0x0F, 0x2C], 4),
            "cvtsi2sdl" => self.encode_sse_cvt_gp_to_xmm(ops, &[0xF2, 0x0F, 0x2A], 4),
            "cvtsi2ssl" => self.encode_sse_cvt_gp_to_xmm(ops, &[0xF3, 0x0F, 0x2A], 4),

            // SSE2 integer SIMD
            "paddw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xFD]),
            "psubw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xF9]),
            "paddd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xFE]),
            "psubd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xFA]),
            "pmulhw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xE5]),
            "pmaddwd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xF5]),
            "pcmpgtw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x65]),
            "pcmpgtb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x64]),
            "packssdw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x6B]),
            "packuswb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x67]),
            "punpcklbw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x60]),
            "punpckhbw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x68]),
            "punpcklwd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x61]),
            "punpckhwd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x69]),
            "pmovmskb" => self.encode_sse_cvt_xmm_to_gp(ops, &[0x66, 0x0F, 0xD7], 4),

            // Additional SSE2 packed integer operations
            "pcmpeqb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x74]),
            "pcmpeqd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x76]),
            "pcmpeqw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x75]),
            "pand" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xDB]),
            "pandn" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xDF]),
            "por" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xEB]),
            "pxor" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xEF]),
            "psubusb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xD8]),
            "psubusw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xD9]),
            "psubsb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xE8]),
            "psubsw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xE9]),
            "paddusb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xDC]),
            "paddusw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xDD]),
            "paddsb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xEC]),
            "paddsw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xED]),
            "pmuludq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xF4]),
            // SSE4.1 signed 32x32->64 multiply (66 0F 38 28 /r).
            "pmuldq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x28]),
            "pmullw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xD5]),
            "paddb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xFC]),
            "psubb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xF8]),
            "psadbw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xF6]),
            "pmaddubsw" => self.encode_sse_op_38(ops, 0x04),
            "phaddw" => self.encode_sse_op_38(ops, 0x01),
            "phaddd" => self.encode_sse_op_38(ops, 0x02),
            "pabsb" => self.encode_sse_op_38(ops, 0x1C),
            "pabsw" => self.encode_sse_op_38(ops, 0x1D),
            "pabsd" => self.encode_sse_op_38(ops, 0x1E),
            "pmovzxbw" => self.encode_sse_op_38(ops, 0x30),
            "pmovzxwd" => self.encode_sse_op_38(ops, 0x33),
            "palignr" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x0F]),
            "pmulld" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x40]),
            "pminub" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xDA]),
            "pmaxub" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xDE]),
            "pminsd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x39]),
            "pmaxsd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x3D]),
            "pavgb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xE0]),
            "pavgw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xE3]),
            "paddq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xD4]),
            "psubq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xFB]),
            "punpcklqdq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x6C]),
            "punpckhqdq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x6D]),
            "punpckldq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x62]),
            "punpckhdq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x6A]),

            // SSE packed float operations
            "addpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x58]),
            "subpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x5C]),
            "mulpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x59]),
            "divpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x5E]),
            "addps" => self.encode_sse_op(ops, &[0x0F, 0x58]),
            "subps" => self.encode_sse_op(ops, &[0x0F, 0x5C]),
            "mulps" => self.encode_sse_op(ops, &[0x0F, 0x59]),
            "divps" => self.encode_sse_op(ops, &[0x0F, 0x5E]),
            "orpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x56]),
            "orps" => self.encode_sse_op(ops, &[0x0F, 0x56]),
            "andnpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x55]),
            "andnps" => self.encode_sse_op(ops, &[0x0F, 0x55]),
            "haddpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x7C]),
            "hsubpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x7D]),
            "haddps" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0x7C]),
            "hsubps" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0x7D]),
            "addsubpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xD0]),
            "addsubps" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0xD0]),
            "minsd" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0x5D]),
            "maxsd" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0x5F]),
            "minss" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0x5D]),
            "maxss" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0x5F]),

            // Additional SSE data movement
            "movaps" => self.encode_sse_rr_rm(ops, &[0x0F, 0x28], &[0x0F, 0x29]),
            "movdqa" => self.encode_sse_rr_rm(ops, &[0x66, 0x0F, 0x6F], &[0x66, 0x0F, 0x7F]),
            // The half moves are to or from memory. Between two registers
            // the opcodes of `movlps` and `movhps` are `movhlps` and
            // `movlhps`, which is what `movhps %xmm1, %xmm2` was assembled
            // to.
            "movlps" | "movhps" | "movlpd" | "movhpd"
                if matches!(&ops[..], [Operand::Register(_), Operand::Register(_)]) =>
            {
                Err(format!("operand type mismatch for `{mnemonic}'"))
            }
            "movlpd" => self.encode_sse_rr_rm(ops, &[0x66, 0x0F, 0x12], &[0x66, 0x0F, 0x13]),
            "movhpd" => self.encode_sse_rr_rm(ops, &[0x66, 0x0F, 0x16], &[0x66, 0x0F, 0x17]),
            "movlps" => self.encode_sse_rr_rm(ops, &[0x0F, 0x12], &[0x0F, 0x13]),
            "movhps" => self.encode_sse_rr_rm(ops, &[0x0F, 0x16], &[0x0F, 0x17]),

            // SSE shifts with immediate
            "psllw" => self.encode_sse_shift(ops, &[0x66, 0x0F, 0xF1], 6, &[0x66, 0x0F, 0x71]),
            "psrlw" => self.encode_sse_shift(ops, &[0x66, 0x0F, 0xD1], 2, &[0x66, 0x0F, 0x71]),
            "psraw" => self.encode_sse_shift(ops, &[0x66, 0x0F, 0xE1], 4, &[0x66, 0x0F, 0x71]),
            "pslld" => self.encode_sse_shift(ops, &[0x66, 0x0F, 0xF2], 6, &[0x66, 0x0F, 0x72]),
            "psrld" => self.encode_sse_shift(ops, &[0x66, 0x0F, 0xD2], 2, &[0x66, 0x0F, 0x72]),
            "psrad" => self.encode_sse_shift(ops, &[0x66, 0x0F, 0xE2], 4, &[0x66, 0x0F, 0x72]),
            "psllq" => self.encode_sse_shift(ops, &[0x66, 0x0F, 0xF3], 6, &[0x66, 0x0F, 0x73]),
            "psrlq" => self.encode_sse_shift(ops, &[0x66, 0x0F, 0xD3], 2, &[0x66, 0x0F, 0x73]),
            "pslldq" => self.encode_sse_shift_imm_only(ops, 7, &[0x66, 0x0F, 0x73]),
            "psrldq" => self.encode_sse_shift_imm_only(ops, 3, &[0x66, 0x0F, 0x73]),

            // SSE shuffles
            "pshufw" => self.encode_sse_op_imm8(ops, &[0x0F, 0x70]),
            "pshufd" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x70]),
            "pshuflw" => self.encode_sse_op_imm8(ops, &[0xF2, 0x0F, 0x70]),
            "pshufhw" => self.encode_sse_op_imm8(ops, &[0xF3, 0x0F, 0x70]),

            // SSE insert/extract
            "pinsrw" => self.encode_sse_insert(ops, &[0x66, 0x0F, 0xC4], false),
            // Legacy pextrw (66 0F C5): GP reg is in the ModRM "reg" field,
            // XMM src is in the "r/m" field. This is inverted vs SSE4.1 extracts.
            // Memory-destination form auto-switches to SSE4.1 66 0F 3A 15 in encode_sse_extract.
            "pextrw" => self.encode_sse_extract(ops, &[0x66, 0x0F, 0xC5], false, true),
            "pinsrd" => self.encode_sse_insert(ops, &[0x66, 0x0F, 0x3A, 0x22], false),
            "pextrd" => self.encode_sse_extract(ops, &[0x66, 0x0F, 0x3A, 0x16], false, false),
            "pinsrb" => self.encode_sse_insert(ops, &[0x66, 0x0F, 0x3A, 0x20], false),
            "pextrb" => self.encode_sse_extract(ops, &[0x66, 0x0F, 0x3A, 0x14], false, false),
            "pinsrq" => self.encode_sse_insert(ops, &[0x66, 0x0F, 0x3A, 0x22], true),
            "pextrq" => self.encode_sse_extract(ops, &[0x66, 0x0F, 0x3A, 0x16], true, false),

            // AES-NI
            // SHA-NI (kernel lib/crypto/x86/sha{1,256}-ni-asm.S). All NP
            // encodings — NO 0x66 prefix, unlike most 0F38/0F3A SSE ops.
            // sha1rnds4 additionally carries an imm8 round selector.
            "sha1rnds4" => self.encode_sse_op_imm8(ops, &[0x0F, 0x3A, 0xCC]),
            "sha1nexte" => self.encode_sse_op(ops, &[0x0F, 0x38, 0xC8]),
            "sha1msg1" => self.encode_sse_op(ops, &[0x0F, 0x38, 0xC9]),
            "sha1msg2" => self.encode_sse_op(ops, &[0x0F, 0x38, 0xCA]),
            // sha256rnds2 has an IMPLICIT third operand (%xmm0); GAS accepts
            // both the 2-op spelling and an explicit leading %xmm0.
            "sha256rnds2" => self.encode_sse_op(sha256rnds2_operands(ops)?, &[0x0F, 0x38, 0xCB]),
            "sha256msg1" => self.encode_sse_op(ops, &[0x0F, 0x38, 0xCC]),
            "sha256msg2" => self.encode_sse_op(ops, &[0x0F, 0x38, 0xCD]),
            "aesenc" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0xDC]),
            "aesenclast" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0xDD]),
            "aesdec" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0xDE]),
            "aesdeclast" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0xDF]),
            "aesimc" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0xDB]),
            "aeskeygenassist" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0xDF]),

            // PCLMULQDQ
            "pclmulqdq" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x44]),

            // Non-temporal stores and loads
            "movnti" | "movntil" => self.encode_movnti(ops),
            "movntiq" => self.encode_movnti_q(ops),
            "movntq" => self.encode_sse_store(ops, &[0x0F, 0xE7]),
            "movntdq" => self.encode_sse_store(ops, &[0x66, 0x0F, 0xE7]),
            "movntdqa" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x2A]),
            "movntpd" => self.encode_sse_store(ops, &[0x66, 0x0F, 0x2B]),

            // CRC32
            "crc32b" => self.encode_crc32(ops, 1),
            "crc32w" => self.encode_crc32(ops, 2),
            "crc32l" => self.encode_crc32(ops, 4),
            "crc32q" => self.encode_crc32(ops, 8),
            // Suffix-less crc32: source register width decides the form
            // (kernel crc32c-3way.S writes `crc32 %rax, %rdi`).
            "crc32" => {
                let size = match ops.first() {
                    Some(Operand::Register(r)) => infer_reg_size(&r.name),
                    _ => 8,
                };
                self.encode_crc32(ops, size)
            }
            // AMD MONITORX/MWAITX (kernel delay_mwaitx; implicit operands):
            // 0F 01 FA / 0F 01 FB.  MWAITX pins all three spellings to
            // eax/ecx/ebx exactly (GAS 2.47 rejects `mwaitx %rax,...' with
            // "register type mismatch").
            "monitorx" => {
                // Bare form first (GAS: `monitorx` = 0f01fa); the hint
                // spellings are exactly 3 operands (GAS rejects partial
                // hints with "operand type mismatch") and keep the 0x67
                // address-size law via the first operand.
                if ops.is_empty() {
                    self.bytes.extend_from_slice(&[0x0F, 0x01, 0xFA]);
                    return Ok(());
                }
                if ops.len() != 3 {
                    return Err("operand type mismatch for `monitorx'".to_string());
                }
                if check_monitor_family("monitorx", ops)? {
                    self.bytes.push(0x67);
                }
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xFA]);
                Ok(())
            }
            "mwaitx" => {
                // Bare spelling first (GAS: `mwaitx` = 0f01fb); the
                // explicit form is the monitor_family law: slots
                // (eax|rax, ecx|rcx, ebx|rbx) in ONE width class, never a
                // 0x67 (GAS 2.47: `mwaitx %eax,%ecx,%ebx` = 0f 01 fb,
                // `mwaitx %rax,%rcx,%rbx` = 0f 01 fb, `mwaitx %ax,%cx,%bx`
                // and `mwaitx %eax,%ecx,%edx` rejected).
                if ops.is_empty() {
                    self.bytes.extend_from_slice(&[0x0F, 0x01, 0xFB]);
                    return Ok(());
                }
                check_monitor_family("mwaitx", ops)?;
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xFB]);
                Ok(())
            }

            // x87 FPU
            "fldt" => self.encode_x87_mem(ops, &[0xDB], 5),
            "fstpt" => self.encode_x87_mem(ops, &[0xDB], 7),
            "fldl" => self.encode_x87_mem(ops, &[0xDD], 0),
            "flds" => self.encode_x87_mem(ops, &[0xD9], 0),
            "fstpl" => self.encode_x87_mem(ops, &[0xDD], 3),
            "fstps" => self.encode_x87_mem(ops, &[0xD9], 3),
            "fildq" | "fildll" => self.encode_x87_mem(ops, &[0xDF], 5),
            "fisttpq" | "fisttpll" => self.encode_x87_mem(ops, &[0xDD], 1),
            "fistpq" | "fistpll" => self.encode_x87_mem(ops, &[0xDF], 7),
            // Integer-memory x87 arithmetic.  The `s`/`l` suffix names the
            // *memory* width (m16int = DE, m32int = DA), never a register
            // width, and the `/digit` in the ModR/M reg field selects the
            // operation, so both byte tables carry the same operation list
            // (SDM Vol. 2B, "x87 FPU Instructions"; as 2.47 `float.l` pins
            // `fiadds (%ebx)` = de 03 and `fiaddl (%ebx)` = da 03).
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
            // Note: AT&T syntax swaps the meaning of fsub/fsubr and fdiv/fdivr
            // relative to Intel mnemonics for the *p (pop) forms.
            // GAS: fsubp = DE E1, fsubrp = DE E9, fdivp = DE F1, fdivrp = DE F9
            // (Rebase note: upstream `encode_x87_pop_arith` silently
            // accepted reversed non-commutative pairs that GAS rejects
            // with "operand type mismatch" -- probed this session -- so the
            // mnemonic-aware helper stays; see `x87_pop_reversed_reject`.)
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
            "fcomi" => self.encode_fcomi(ops, 0xF0),
            "fcomip" => self.encode_fcomip(ops),
            "fucomi" => self.encode_fcomi(ops, 0xE8),
            "fucomip" => self.encode_fucomip(ops),
            "fucom" => self.encode_fucom(ops),
            "fucomp" => self.encode_fucomp(ops),
            // FCMOVcc tests the C0-C3 bits of the x87 status word, which is
            // exactly the integer condition encoding, so AT&T accepts the
            // `a`/`ae`/`na`/`nae` spellings as aliases of `nb`/`nbe`/`be`/`b`
            // (SDM Vol. 2B: FCMOVB..FCMOVNU are DA /0-3 and DB /0-3).
            "fcmovb" => self.encode_x87_st0_sti(ops, 0xDA, 0xC0, None, "fcmovb"),
            "fcmove" => self.encode_x87_st0_sti(ops, 0xDA, 0xC8, None, "fcmove"),
            "fcmovbe" => self.encode_x87_st0_sti(ops, 0xDA, 0xD0, None, "fcmovbe"),
            "fcmovna" => self.encode_x87_st0_sti(ops, 0xDA, 0xD0, None, "fcmovna"),
            "fcmovnae" => self.encode_x87_st0_sti(ops, 0xDA, 0xC0, None, "fcmovnae"),
            "fcmovu" => self.encode_x87_st0_sti(ops, 0xDA, 0xD8, None, "fcmovu"),
            "fcmovnb" => self.encode_x87_st0_sti(ops, 0xDB, 0xC0, None, "fcmovnb"),
            "fcmovae" => self.encode_x87_st0_sti(ops, 0xDB, 0xC0, None, "fcmovae"),
            "fcmovne" => self.encode_x87_st0_sti(ops, 0xDB, 0xC8, None, "fcmovne"),
            "fcmovnbe" => self.encode_x87_st0_sti(ops, 0xDB, 0xD0, None, "fcmovnbe"),
            "fcmova" => self.encode_x87_st0_sti(ops, 0xDB, 0xD0, None, "fcmova"),
            "fcmovnu" => self.encode_x87_st0_sti(ops, 0xDB, 0xD8, None, "fcmovnu"),
            "fld" => self.encode_fld_st(ops),
            "fstp" => self.encode_fstp_st(ops),
            // `fst %st(N)` -> DD D0+N (the non-popping sibling of fstp).
            "fst" if matches!(ops.first(), Some(Operand::Register(_))) => {
                self.encode_x87_st_reg(ops, "fst", 0xDD, 0xD0)
            }

            // ---- Flag manipulation ----
            // SMAP (Supervisor Mode Access Prevention). The kernel wraps every
            // user-memory access in stac/clac via ALTERNATIVE, so essentially
            // no uaccess-using object assembles without them.
            "stac" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xCB]);
                Ok(())
            }
            "clac" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xCA]);
                Ok(())
            }
            // AMD Secure Encrypted Virtualization (SEV) instructions.
            // ES/VMPL/SNP command dispatchers; all are `0F 01 XX` with no
            // operands. arch/x86/coco/sev/ uses `enclu` in the #VC handler
            // and the runtime SEV-ES/SNP assist path, so any kernel with
            // CONFIG_AMD_MEM_ENCRYPT=y (default on x86) needs these.
            "enclu" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xD7]);
                Ok(())
            }
            "encls" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xCF]);
                Ok(())
            }
            "enclv" => {
                // ENCLV is 0F 01 C0 (Intel SDM Table 4-1; GAS 2.47:
                // `enclv` = 0f01c0). 0F 01 E0 would decode as SMSW %eax.
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xC0]);
                Ok(())
            }
            // User interrupts (UINTR).
            "clui" => {
                self.bytes.extend_from_slice(&[0xF3, 0x0F, 0x01, 0xEE]);
                Ok(())
            }
            "stui" => {
                self.bytes.extend_from_slice(&[0xF3, 0x0F, 0x01, 0xEF]);
                Ok(())
            }
            // Architectural serialization (SERIALIZE, Ice Lake+).
            "serialize" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xE8]);
                Ok(())
            }
            // Protection keys.
            "rdpkru" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xEE]);
                Ok(())
            }
            "wrpkru" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xEF]);
                Ok(())
            }
            // MONITOR/MWAIT (implicit operands rax/ecx/edx, eax/ecx).
            // GAS 2.47 law (byte-probed on the full spelling matrix): the
            // FIRST operand alone is the ADDRESS-SIZE hint — `monitor
            // %eax,%rcx,%rdx' = 67 0f 01 c8 but `monitor %rax,%ecx,%edx' =
            // 0f 01 c8 (the trailing 32-bit spellings are ignored).  Only
            // the canonical 8 GPRs are accepted as the hint; EGPR spellings
            // are rejected ("operand type mismatch").
            "monitor" => {
                // Bare form first (GAS: `monitor` = 0f01c8); the hint
                // spellings are exactly 3 operands (GAS rejects partial
                // hints: `monitor %eax` and `monitor %eax,%ecx` are
                // "operand type mismatch").
                if ops.is_empty() {
                    self.bytes.extend_from_slice(&[0x0F, 0x01, 0xC8]);
                    return Ok(());
                }
                if ops.len() != 3 {
                    return Err("operand type mismatch for `monitor'".to_string());
                }
                if check_monitor_family("monitor", ops)? {
                    self.bytes.push(0x67);
                }
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xC8]);
                Ok(())
            }
            "mwait" => {
                // 0 or the monitor_family law: slots (eax|rax, ecx|rcx) in
                // ONE width class (GAS 2.47: `mwait %eax,%ecx` and
                // `mwait %rax,%rcx` = 0f 01 c9, `mwait %eax,%rcx` and
                // `mwait %ax,%cx` rejected); never a 0x67.
                match ops.len() {
                    0 => {
                        self.bytes.extend_from_slice(&[0x0F, 0x01, 0xC9]);
                        Ok(())
                    }
                    2 => {
                        check_monitor_family("mwait", ops)?;
                        self.bytes.extend_from_slice(&[0x0F, 0x01, 0xC9]);
                        Ok(())
                    }
                    _ => Err("operand type mismatch for `mwait'".to_string()),
                }
            }
            // Cache maintenance.
            "wbnoinvd" => {
                self.bytes.extend_from_slice(&[0xF3, 0x0F, 0x09]);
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
            "cli" => {
                self.bytes.push(0xFA);
                Ok(())
            }
            "sti" => {
                self.bytes.push(0xFB);
                Ok(())
            }
            "cmc" => {
                self.bytes.push(0xF5);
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
            "pushf" | "pushfq" => {
                self.bytes.push(0x9C);
                Ok(())
            }
            "popf" | "popfq" => {
                self.bytes.push(0x9D);
                Ok(())
            }

            // ---- System instructions ----
            "int3" => {
                self.bytes.push(0xCC);
                Ok(())
            }
            "int" => {
                if let Some(Operand::Immediate(ImmediateValue::Integer(n))) = ops.first() {
                    if *n == 3 {
                        self.bytes.push(0xCC);
                    } else {
                        self.bytes.push(0xCD);
                        self.bytes.push(*n as u8);
                    }
                    Ok(())
                } else {
                    Err("int requires immediate operand".to_string())
                }
            }
            "fninit" => {
                self.bytes.extend_from_slice(&[0xDB, 0xE3]);
                Ok(())
            }
            "fwait" | "wait" => {
                self.bytes.push(0x9B);
                Ok(())
            }
            "fnstcw" | "fstcw" => {
                // fstcw = fwait + fnstcw (wait prefix before the instruction)
                if mnemonic == "fstcw" {
                    self.bytes.push(0x9B); // FWAIT
                }
                self.encode_x87_mem(ops, &[0xD9], 7)
            }
            "fldcw" => self.encode_x87_mem(ops, &[0xD9], 5),

            // (The w/l-size string ops moved to the unified segment-aware
            // encode_string_op dispatcher above; these arms were shadowed
            // dead code since then.)

            // ---- Bit scan (16-bit) ----
            "bsfw" => self.encode_bit_scan(ops, mnemonic, 0xBC),
            "bsrw" => self.encode_bit_scan(ops, mnemonic, 0xBD),

            // ---- Unsigned multiply (single-operand) ----
            "mull" => self.encode_unary_rm(ops, 4, 4),
            "mulw" => self.encode_unary_rm_66(ops, 4, 2),

            // ---- Rotate through carry ----
            "rclq" | "rcll" | "rclw" | "rclb" => self.encode_shift(ops, mnemonic, 2),
            "rcrq" | "rcrl" | "rcrw" | "rcrb" => self.encode_shift(ops, mnemonic, 3),

            // ---- Bit test operations (16-bit) ----
            "btw" => self.encode_bt(ops, mnemonic),
            "btsw" => self.encode_bt(ops, mnemonic),
            "btrw" => self.encode_bt(ops, mnemonic),
            "btcw" => self.encode_bt(ops, mnemonic),

            // ---- 32-bit double shifts ----
            "shldl" => self.encode_double_shift(ops, 0xA4, 4),
            "shrdl" => self.encode_double_shift(ops, 0xAC, 4),

            // ---- Additional unary sizes ----
            "notb" => self.encode_unary_rm(ops, 2, 1),
            "notw" => self.encode_unary_rm_66(ops, 2, 2),
            "negb" => self.encode_unary_rm(ops, 3, 1),
            "negw" => self.encode_unary_rm_66(ops, 3, 2),

            // ---- Additional conditional branches ----
            "jrcxz" => {
                if ops.len() != 1 {
                    return Err("jrcxz requires 1 operand".to_string());
                }
                match &ops[0] {
                    Operand::Label(label) => {
                        // jrcxz uses short jump only (E3 rel8)
                        self.bytes.push(0xE3);
                        self.add_relocation(label, R_X86_64_PC8_INTERNAL, -1);
                        self.bytes.push(0); // placeholder for rel8
                        Ok(())
                    }
                    _ => Err("jrcxz requires label".to_string()),
                }
            }
            // `loop` and its conditional forms count in `%rcx`; the `l`
            // spellings count in `%ecx`, which is the address-size prefix
            // (GAS 2.47: `loopl 1f` = 67 e2, `loopq 1f` = e2).
            m if loop_opcode(m).is_some_and(|(_, size)| size != Some(b'w')) => {
                let (opcode, size) = loop_opcode(m).unwrap_or((0xE2, None));
                self.encode_counter_branch(ops, opcode, size == Some(b'l'), m)
            }
            // Short-only counter branches (no long form; GAS 2.47 oracle:
            // `jecxz there` = `67 e3 fd`, `loope` = `e1`, `loopne` = `e0`).
            // `jcxz` is correctly rejected: GAS refuses 16-bit addresses here.
            "jecxz" => {
                if ops.len() != 1 {
                    return Err("jecxz requires 1 operand".to_string());
                }
                match &ops[0] {
                    Operand::Label(label) => {
                        self.bytes.push(0x67);
                        self.bytes.push(0xE3);
                        self.add_relocation(label, R_X86_64_PC8_INTERNAL, -1);
                        self.bytes.push(0); // placeholder for rel8
                        Ok(())
                    }
                    _ => Err("jecxz requires label".to_string()),
                }
            }

            // ---- cmpxchg16b ----
            "cmpxchg16b" => {
                if ops.len() != 1 {
                    return Err("cmpxchg16b requires 1 operand".to_string());
                }
                match &ops[0] {
                    Operand::Memory(mem) => {
                        // Segment override before REX (legacy prefixes
                        // precede REX; `cmpxchg16b %gs:(%r8)` must encode
                        // 65 49 0f c7 08). The kernel's per-CPU freelist
                        // cmpxchg is exactly this form; dropping the 0x65
                        // made the ALTERNATIVE-patched instruction address
                        // raw low memory instead of the per-CPU area, the
                        // cmpxchg never matched, and the SLUB fastpath
                        // spun forever (boot stalled after pid_max).
                        self.emit_rex_rm(8, "", mem); // REX.W
                        self.bytes.extend_from_slice(&[0x0F, 0xC7]);
                        self.encode_modrm_mem(1, mem)
                    }
                    _ => Err("cmpxchg16b requires memory operand".to_string()),
                }
            }

            // ---- MMX instructions ----
            "emms" => {
                self.bytes.extend_from_slice(&[0x0F, 0x77]);
                Ok(())
            }

            // ---- SSE: palignr, pshufb ----
            "pshufb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x00]),

            // ---- SSE: shufps, shufpd, movapd, unpcklpd, unpckhpd, movups ----
            "shufps" => self.encode_sse_op_imm8(ops, &[0x0F, 0xC6]),
            "shufpd" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0xC6]),
            "movapd" => self.encode_sse_rr_rm(ops, &[0x66, 0x0F, 0x28], &[0x66, 0x0F, 0x29]),
            "movups" => self.encode_sse_rr_rm(ops, &[0x0F, 0x10], &[0x0F, 0x11]),
            "unpcklpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x14]),
            "unpckhpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x15]),
            "unpcklps" => self.encode_sse_op(ops, &[0x0F, 0x14]),
            "unpckhps" => self.encode_sse_op(ops, &[0x0F, 0x15]),
            "movmskpd" => self.encode_sse_cvt_xmm_to_gp(ops, &[0x66, 0x0F, 0x50], 4),
            "movmskps" => self.encode_sse_cvt_xmm_to_gp(ops, &[0x0F, 0x50], 4),
            "movntps" => self.encode_sse_store(ops, &[0x0F, 0x2B]),

            "phaddsw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x03]),
            "phsubsw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x07]),
            "pcmpestrm" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x60]),
            "pcmpestri" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x61]),
            "pcmpistrm" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x62]),
            "pcmpistri" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x63]),
            "extrq" => self.encode_sse4a_bits(ops, false),
            "insertq" => self.encode_sse4a_bits(ops, true),
            "movntsd" => self.encode_sse_store(ops, &[0xF2, 0x0F, 0x2B]),
            "movntss" => self.encode_sse_store(ops, &[0xF3, 0x0F, 0x2B]),

            // ---- SSE4.1 ----
            // blendv instructions use xmm0 as implicit mask; 3-op form names it explicitly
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
            "ptest" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x17]),
            "pminsb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x38]),
            "pminuw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x3A]),
            "pmaxsb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x3C]),
            "pmaxuw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x3E]),
            "pminud" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x3B]),
            "pmaxud" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x3F]),
            "pminsw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xEA]),
            "pmaxsw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xEE]),
            "phminposuw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x41]),
            // SSE FP min/max
            "minps" => self.encode_sse_op(ops, &[0x0F, 0x5D]),
            "maxps" => self.encode_sse_op(ops, &[0x0F, 0x5F]),
            "minpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x5D]),
            "maxpd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x5F]),
            "insertps" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x21]),
            "extractps" => self.encode_sse_extract_gpr_imm8(ops, &[0x66, 0x0F, 0x3A, 0x17]),
            "cvtsi2ss" => self.encode_cvtsi2x(ops, 0x2A, 2),
            "cvtsi2sd" => self.encode_cvtsi2x(ops, 0x2A, 3),
            // Plain cvtss2si/cvtsd2si are handled by the q-suffixed arms above
            // (which select the REX.W width); these duplicates were dead.
            "packusdw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x2B]),
            "packsswb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x63]),
            "movhlps" => self.encode_sse_op(ops, &[0x0F, 0x12]),
            "movlhps" => self.encode_sse_op(ops, &[0x0F, 0x16]),
            "movddup" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0x12]),
            "lddqu" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0xF0]),
            "movshdup" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0x16]),
            "movsldup" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0x12]),
            "cvtps2pd" => self.encode_sse_op(ops, &[0x0F, 0x5A]),
            "cvtpd2ps" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x5A]),
            "cvtdq2ps" => self.encode_sse_op(ops, &[0x0F, 0x5B]),
            "cvtps2dq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x5B]),
            "cvttps2dq" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0x5B]),
            "cvtdq2pd" => self.encode_sse_op(ops, &[0xF3, 0x0F, 0xE6]),
            "cvtpd2dq" => self.encode_sse_op(ops, &[0xF2, 0x0F, 0xE6]),
            "cvttpd2dq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xE6]),
            "mpsadbw" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0x42]),

            // SSE4.1 zero/sign extension
            "pmovzxbd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x31]),
            "pmovzxbq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x32]),
            "pmovzxwq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x34]),
            "pmovzxdq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x35]),
            "pmovsxbw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x20]),
            "pmovsxbd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x21]),
            "pmovsxbq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x22]),
            "pmovsxwd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x23]),
            "pmovsxwq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x24]),
            "pmovsxdq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x25]),
            "pcmpgtq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x37]),
            "pcmpeqq" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x29]),

            // SSSE3 instructions
            "psignb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x08]),
            "psignw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x09]),
            "psignd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x0A]),
            "phsubw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x05]),
            "phsubd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x06]),
            "pmulhrsw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0x0B]),

            // ---- AVX instructions (VEX-encoded) ----
            "vmovdqa" => self.encode_avx_mov(ops, 0x6F, 0x7F, true),
            // EVEX (AVX-512): glibc's dl-trampoline saves zmm regs with these
            "vmovdqa64" => self.encode_evex_vmovdqa(ops, true),
            "vmovdqa32" => self.encode_evex_vmovdqa(ops, false),
            "vmovdqu" => self.encode_avx_mov(ops, 0x6F, 0x7F, false),
            "vmovaps" => self.encode_avx_mov_np(ops, 0x28, 0x29, false),
            "vmovapd" => self.encode_avx_mov_np(ops, 0x28, 0x29, true),
            "vmovups" => self.encode_avx_mov_np(ops, 0x10, 0x11, false),
            "vmovupd" => self.encode_avx_mov_np(ops, 0x10, 0x11, true),
            "vbroadcastss" => {
                avx::check_broadcast_shape("vbroadcastss", ops, false)?;
                self.encode_avx_broadcast(ops, &[0x18])
            }
            "vbroadcastsd" => {
                avx::check_broadcast_shape("vbroadcastsd", ops, false)?;
                self.encode_avx_broadcast(ops, &[0x19])
            }
            "vpand" => self.encode_avx_3op_commutative(ops, 0xDB, true, true),
            "vpandn" => self.encode_avx_3op(ops, 0xDF, true),
            "vpor" => self.encode_avx_3op_commutative(ops, 0xEB, true, true),
            "vpxor" => self.encode_avx_3op_commutative(ops, 0xEF, true, true),
            "vpaddd" => self.encode_avx_3op_commutative(ops, 0xFE, true, true),
            "vpsubd" => self.encode_avx_3op(ops, 0xFA, true),
            "vpcmpeqd" => self.encode_avx_3op_commutative(ops, 0x76, true, true),
            "vpcmpeqb" => self.encode_avx_3op_commutative(ops, 0x74, true, true),
            "vpcmpeqw" => self.encode_avx_3op_commutative(ops, 0x75, true, true),
            "vpcmpgtb" => self.encode_avx_3op(ops, 0x64, true),
            "vpcmpgtw" => self.encode_avx_3op(ops, 0x65, true),
            "vpcmpgtd" => self.encode_avx_3op(ops, 0x66, true),
            "vpaddb" => self.encode_avx_3op_commutative(ops, 0xFC, true, true),
            "vpaddw" => self.encode_avx_3op_commutative(ops, 0xFD, true, true),
            "vpsubb" => self.encode_avx_3op(ops, 0xF8, true),
            "vpsubw" => self.encode_avx_3op(ops, 0xF9, true),
            "vaddpd" => self.encode_avx_3op(ops, 0x58, true),
            "vsubpd" => self.encode_avx_3op(ops, 0x5C, true),
            "vmulpd" => self.encode_avx_3op(ops, 0x59, true),
            "vdivpd" => self.encode_avx_3op(ops, 0x5E, true),
            // FMA3 (0F38 map, W=1 for F64, pp=66)
            "vsqrtps" => self.encode_avx_2op_0f(ops, 0x51, 0),
            "vrsqrtps" => self.encode_avx_2op_0f(ops, 0x52, 0),
            "vrcpps" => self.encode_avx_2op_0f(ops, 0x53, 0),
            // Unordered/ordered scalar compares: NP.0F for the ss forms,
            // 66.0F for the sd forms.  Two operands, no NDS source.
            // XMM-only even on the VEX row (`vcomiss %ymm1,%xmm2` has no
            // 128-bit repair in GAS 2.47/2.44 — `operand size mismatch`).
            "vcomiss" => self.encode_vex_comis(ops, 0x2F, 0, "vcomiss"),
            "vucomiss" => self.encode_vex_comis(ops, 0x2E, 0, "vucomiss"),
            "vcomisd" => self.encode_vex_comis(ops, 0x2F, 1, "vcomisd"),
            "vucomisd" => self.encode_vex_comis(ops, 0x2E, 1, "vucomisd"),
            // Scalar precision conversions keep the NDS operand: the prefix
            // names the SOURCE type (F2 = from double, F3 = from single).
            "vcvtsd2ss" => self.encode_avx_scalar_3op(ops, 0x5A, 3, "vcvtsd2ss"),
            // VEX scalar converts to/from general-purpose registers.
            // pp: 2 = F3 (single), 3 = F2 (double).  0x2D rounds, 0x2C truncates.
            "vcvtsd2si" => self.encode_avx_cvt_to_gp(ops, 0x2D, 3),
            "vcvtss2si" => self.encode_avx_cvt_to_gp(ops, 0x2D, 2),
            "vcvttsd2si" => self.encode_avx_cvt_to_gp(ops, 0x2C, 3),
            "vcvttss2si" => self.encode_avx_cvt_to_gp(ops, 0x2C, 2),
            "vcvtsi2sdl" => self.encode_avx_cvt_from_gp(ops, 0x2A, 3, 0),
            "vcvtsi2sdq" => self.encode_avx_cvt_from_gp(ops, 0x2A, 3, 1),
            "vcvtsi2ssl" => self.encode_avx_cvt_from_gp(ops, 0x2A, 2, 0),
            "vcvtsi2ssq" => self.encode_avx_cvt_from_gp(ops, 0x2A, 2, 1),
            // Unsuffixed spellings are legal GAS: VEX.W comes from the
            // actual source — a 64-bit register selects W1, a 32-bit
            // register or a memory operand (no width of its own) selects
            // the 32-bit W0 form (GAS: `vcvtsi2sd (%rax),%xmm1,%xmm2`
            // -> c5 f3 2a 10).
            "vcvtsi2sd" => {
                let w = u8::from(matches!(&ops.first(), Some(Operand::Register(r))
                    if is_reg64(&r.name)));
                self.encode_avx_cvt_from_gp(ops, 0x2A, 3, w)
            }
            "vcvtsi2ss" => {
                let w = u8::from(matches!(&ops.first(), Some(Operand::Register(r))
                    if is_reg64(&r.name)));
                self.encode_avx_cvt_from_gp(ops, 0x2A, 2, w)
            }
            // Conditional vector load/store.
            "vmaskmovps" => self.encode_avx_maskmov(ops, 0x2C, 0x2E, 0),
            "vmaskmovpd" => self.encode_avx_maskmov(ops, 0x2D, 0x2F, 0),
            // Integer forms share the opcode pair; W selects the element width.
            "vpmaskmovd" => self.encode_avx_maskmov(ops, 0x8C, 0x8E, 0),
            "vpmaskmovq" => self.encode_avx_maskmov(ops, 0x8C, 0x8E, 1),
            // AVX2 gathers (VSIB).  W selects the element width, the opcode the
            // index width: 0x92/0x90 = dword index, 0x93/0x91 = qword index.
            "vgatherdps" => self.encode_avx_gather(ops, 0x92, 0),
            "vgatherdpd" => self.encode_avx_gather(ops, 0x92, 1),
            "vgatherqps" => self.encode_avx_gather(ops, 0x93, 0),
            "vgatherqpd" => self.encode_avx_gather(ops, 0x93, 1),
            "vpgatherdd" => self.encode_avx_gather(ops, 0x90, 0),
            "vpgatherdq" => self.encode_avx_gather(ops, 0x90, 1),
            "vpgatherqd" => self.encode_avx_gather(ops, 0x91, 0),
            "vpgatherqq" => self.encode_avx_gather(ops, 0x91, 1),
            "vcvtss2sd" => self.encode_avx_scalar_3op(ops, 0x5A, 2, "vcvtss2sd"),
            "vsqrtpd" => self.encode_avx_2op_0f(ops, 0x51, 1),
            // Scalar sqrt (VEX.NDS.LIG.F2/F3.0F 51): three operands only —
            // dst = sqrt(src2), upper lanes from vvvv (src1).  The scalar
            // VEX form has NO two-operand spelling (SDM Vol.2B SQRTSD: only
            // `VSQRTSD xmm1, xmm2, xmm3/m64`); GAS rejects `vsqrtsd %a, %d`
            // ("number of operands mismatch").  The former compat arm
            // encoded that spelling with vvvv=0, i.e. `vsqrtsd %a, %xmm0,
            // %d` — a hidden upper-lane dependency on %xmm0 in every sqrt
            // loop (and a divergence from every external assembler).
            // Rejecting it here keeps the builtin assembler an honest oracle.
            "vsqrtsd" => self.encode_avx_scalar_3op(ops, 0x51, 3, "vsqrtsd"), // F2
            "vsqrtss" => self.encode_avx_scalar_3op(ops, 0x51, 2, "vsqrtss"), // F3
            "vaddps" => self.encode_avx_3op_np(ops, 0x58),
            "vsubps" => self.encode_avx_3op_np(ops, 0x5C),
            "vmulps" => self.encode_avx_3op_np(ops, 0x59),
            "vdivps" => self.encode_avx_3op_np(ops, 0x5E),
            "vxorpd" => self.encode_avx_3op_commutative(ops, 0x57, true, true),
            "vxorps" => self.encode_avx_3op_commutative(ops, 0x57, false, true),
            "vandpd" => self.encode_avx_3op_commutative(ops, 0x54, true, true),
            "vandps" => self.encode_avx_3op_commutative(ops, 0x54, false, true),
            "vandnpd" => self.encode_avx_3op(ops, 0x55, true),
            "vandnps" => self.encode_avx_3op_np(ops, 0x55),
            "vorpd" => self.encode_avx_3op_commutative(ops, 0x56, true, true),
            "vorps" => self.encode_avx_3op_commutative(ops, 0x56, false, true),
            "vpshufd" => self.encode_avx_shuffle(ops, 0x70, 1),
            "vpshuflw" => self.encode_avx_shuffle(ops, 0x70, 3),
            "vpshufhw" => self.encode_avx_shuffle(ops, 0x70, 2),
            "vpshufb" => self.encode_avx_3op_38(ops, 0x00, true),
            // F16C: vcvtph2ps (F3.0F38 13) and vcvtps2ph (66.0F3A 1D ib,
            // mem-destination form puts the register in ModRM.reg).
            "vcvtph2ps" => self.encode_avx_2op_38_pp(ops, 0x13, 1),
            "vcvtps2ph" => self.encode_avx_vcvtps2ph(ops),
            // FMA4-era five-operand VEX shuffles (VEX.NDS.66.0F3A 48/49):
            // $sel, src1, src2, src3, dst — imm8 packs the slotless source
            // register and the lane selector. No EVEX form exists.
            "vpermil2ps" => self.encode_vpermil2(ops, 0x48, "vpermil2ps"),
            "vpermil2pd" => self.encode_vpermil2(ops, 0x49, "vpermil2pd"),
            "vpalignr" => self.encode_avx_3op_3a_imm8(ops, 0x0F, true),
            "vblendps" => self.encode_avx_3op_3a_imm8(ops, 0x0C, true),
            "vblendpd" => self.encode_avx_3op_3a_imm8(ops, 0x0D, true),
            "vinserti128" => {
                Self::check_vex_half_width("vinserti128", ops, avx::VexHalfKind::Insert)
                    .and_then(|()| self.encode_avx_3op_3a_imm8(ops, 0x38, true))
            }
            "vextracti128" => {
                Self::check_vex_half_width("vextracti128", ops, avx::VexHalfKind::Extract)
                    .and_then(|()| self.encode_avx_extract_imm8(ops, 0x39, true))
            }
            "vinsertf128" => {
                Self::check_vex_half_width("vinsertf128", ops, avx::VexHalfKind::Insert)
                    .and_then(|()| self.encode_avx_3op_3a_imm8(ops, 0x18, true))
            }
            "vextractf128" => {
                Self::check_vex_half_width("vextractf128", ops, avx::VexHalfKind::Extract)
                    .and_then(|()| self.encode_avx_extract_imm8(ops, 0x19, true))
            }
            "vpsignb" => self.encode_avx_3op_38(ops, 0x08, true),
            "vpsignw" => self.encode_avx_3op_38(ops, 0x09, true),
            "vpsignd" => self.encode_avx_3op_38(ops, 0x0A, true),
            "vpabsb" => self.encode_avx_2op_38(ops, 0x1C, true),
            "vpabsw" => self.encode_avx_2op_38(ops, 0x1D, true),
            "vpabsd" => self.encode_avx_2op_38(ops, 0x1E, true),
            "vpmovzxbw" => self.encode_avx_2op_38(ops, 0x30, true),
            "vpmovzxbd" => self.encode_avx_2op_38(ops, 0x31, true),
            "vpmovzxbq" => self.encode_avx_2op_38(ops, 0x32, true),
            "vpmovzxwd" => self.encode_avx_2op_38(ops, 0x33, true),
            "vpmovzxwq" => self.encode_avx_2op_38(ops, 0x34, true),
            "vpmovzxdq" => self.encode_avx_2op_38(ops, 0x35, true),
            "vpmovsxbw" => self.encode_avx_2op_38(ops, 0x20, true),
            "vpmovsxbd" => self.encode_avx_2op_38(ops, 0x21, true),
            "vpmovsxbq" => self.encode_avx_2op_38(ops, 0x22, true),
            "vpmovsxwd" => self.encode_avx_2op_38(ops, 0x23, true),
            "vpmovsxwq" => self.encode_avx_2op_38(ops, 0x24, true),
            // VEX sign-extend dword→qword (opcode 0x25, the sxdq sibling of
            // sxwd's 0x23 in the 0F38 family). Needed by the widening
            // I32→I64 reduction (VecWidenAddI32x4ToI64x4).
            "vpmovsxdq" => self.encode_avx_2op_38(ops, 0x25, true),
            "vpsllvd" => self.encode_avx_3op_38(ops, 0x47, true),
            "vpsllvq" => self.encode_avx_3op_38_w1(ops, 0x47, true),
            "vpsrlvd" => self.encode_avx_3op_38(ops, 0x45, true),
            "vpsrlvq" => self.encode_avx_3op_38_w1(ops, 0x45, true),
            "vpsravd" => self.encode_avx_3op_38(ops, 0x46, true),
            "vmovntdqa" => self.encode_avx_2op_38(ops, 0x2A, true),
            "vpmovmskb" => self.encode_avx_extract_gp(ops, 0xD7, true),
            "vmovd" => {
                // xmm -> xmm (any width): GAS 2.47 encodes the register
                // pair through the EVEX-promoted row even for low xmm
                // (`vmovd %xmm4,%xmm6' = 62 f1 7e 08 7e f4, plain F3/7E
                // load row; `.s` flips to D6).  The VEX path below covers
                // the GP/mem sides only.
                if ops.len() == 2
                    && ops
                        .iter()
                        .all(|op| matches!(op, Operand::Register(r) if is_xmm(&r.name)))
                {
                    return self.encode_evex_vmovd_vmovq(ops, 1, 0, "vmovd");
                }
                self.encode_avx_movd(ops)
            }
            "vmovq" => self.encode_avx_movq(ops),
            "vpunpcklbw" => self.encode_avx_3op(ops, 0x60, true),
            "vpunpckhbw" => self.encode_avx_3op(ops, 0x68, true),
            "vpunpcklwd" => self.encode_avx_3op(ops, 0x61, true),
            "vpunpckhwd" => self.encode_avx_3op(ops, 0x69, true),
            "vpunpckldq" => self.encode_avx_3op(ops, 0x62, true),
            "vpunpckhdq" => self.encode_avx_3op(ops, 0x6A, true),
            "vpunpcklqdq" => self.encode_avx_3op(ops, 0x6C, true),
            "vpunpckhqdq" => self.encode_avx_3op(ops, 0x6D, true),
            "vpmullw" => self.encode_avx_3op_commutative(ops, 0xD5, true, true),
            "vpmulld" => self.encode_avx_3op_38(ops, 0x40, true),
            "vpmuludq" => self.encode_avx_3op_commutative(ops, 0xF4, true, true),
            "vpmulhuw" => self.encode_avx_3op_commutative(ops, 0xE4, true, true),
            "vpmuldq" => self.encode_avx_3op_38(ops, 0x28, true),
            "vpsllw" => self.encode_avx_shift(ops, 0xF1, 6, 0x71, true),
            "vpslld" => self.encode_avx_shift(ops, 0xF2, 6, 0x72, true),
            "vpsllq" => self.encode_avx_shift(ops, 0xF3, 6, 0x73, true),
            "vpsrlw" => self.encode_avx_shift(ops, 0xD1, 2, 0x71, true),
            "vpsrld" => self.encode_avx_shift(ops, 0xD2, 2, 0x72, true),
            "vpsrlq" => self.encode_avx_shift(ops, 0xD3, 2, 0x73, true),
            "vpsraw" => self.encode_avx_shift(ops, 0xE1, 4, 0x71, true),
            "vpsrad" => self.encode_avx_shift(ops, 0xE2, 4, 0x72, true),

            // AVX2 integer comparisons (additional)
            "vpcmpeqq" => self.encode_avx_3op_38(ops, 0x29, true),
            "vpcmpgtq" => self.encode_avx_3op_38(ops, 0x37, true),

            // AVX2 broadcast
            "vpbroadcastb" => {
                avx::check_broadcast_shape("vpbroadcastb", ops, false)?;
                if matches!(&ops[0], Operand::Register(r) if !is_xmm_or_ymm(&r.name)) {
                    self.encode_avx_broadcast_evex_gpr(ops, 0x7A, 0)
                } else {
                    self.encode_avx_broadcast(ops, &[0x78])
                }
            }
            "vpbroadcastw" => {
                avx::check_broadcast_shape("vpbroadcastw", ops, false)?;
                if matches!(&ops[0], Operand::Register(r) if !is_xmm_or_ymm(&r.name)) {
                    self.encode_avx_broadcast_evex_gpr(ops, 0x7B, 0)
                } else {
                    self.encode_avx_broadcast(ops, &[0x79])
                }
            }
            "vpbroadcastd" => {
                avx::check_broadcast_shape("vpbroadcastd", ops, false)?;
                if matches!(&ops[0], Operand::Register(r) if !is_xmm_or_ymm(&r.name)) {
                    self.encode_avx_broadcast_evex_gpr(ops, 0x7C, 0)
                } else {
                    self.encode_avx_broadcast(ops, &[0x58])
                }
            }
            "vpbroadcastq" => {
                avx::check_broadcast_shape("vpbroadcastq", ops, false)?;
                if matches!(&ops[0], Operand::Register(r) if !is_xmm_or_ymm(&r.name)) {
                    self.encode_avx_broadcast_evex_gpr(ops, 0x7C, 1)
                } else {
                    self.encode_avx_broadcast(ops, &[0x59])
                }
            }

            // AVX2 permute
            "vperm2i128" => Self::check_vex_half_width("vperm2i128", ops, avx::VexHalfKind::Perm2)
                .and_then(|()| self.encode_avx_3op_3a_imm8(ops, 0x46, true)),
            "vperm2f128" => Self::check_vex_half_width("vperm2f128", ops, avx::VexHalfKind::Perm2)
                .and_then(|()| self.encode_avx_3op_3a_imm8(ops, 0x06, true)),
            "vpermd" => self.encode_avx_3op_38(ops, 0x36, true),
            "vpermps" => self.encode_avx_3op_38(ops, 0x16, true),
            // vpermq/vpermpd: the $imm form is VEX (0F3A 00/01 ib); the
            // register-source VARIABLE form is EVEX-only (0F38.W1
            // 0x36/0x16, no memory spelling) — dispatch on the first
            // operand, byte-verified against GAS 2.47.
            "vpermq" => {
                if matches!(ops.first(), Some(Operand::Immediate(_))) {
                    self.encode_avx_shuffle_3a_w1(ops, 0x00, true)
                } else {
                    self.encode_evex_binary(ops, 2, 1, 1, 0x36)
                }
            }
            "vpermpd" => {
                if matches!(ops.first(), Some(Operand::Immediate(_))) {
                    self.encode_avx_shuffle_3a_w1(ops, 0x01, true)
                } else {
                    self.encode_evex_binary(ops, 2, 1, 1, 0x16)
                }
            }

            // AVX blend (additional)
            "vpblendd" => self.encode_avx_3op_3a_imm8(ops, 0x02, true),
            // GAS 2.47 accepts no `vblendvb` operand order at all (every
            // mask position verified): byte variable-blend is AVX2-only
            // (`vpblendvb`, below). Always reject with the GAS echo.
            "vblendvb" => Err(vblendvb_echo(ops)),
            "vblendvps" => self.encode_avx_4op_3a(ops, 0x4A, true),
            "vblendvpd" => self.encode_avx_4op_3a(ops, 0x4B, true),
            "vpblendvb" => self.encode_avx_4op_3a(ops, 0x4C, true),
            // VEX.128/256.66.0F3A.W0 0E /r ib — packed word blend by imm8.
            "vpblendw" => self.encode_avx_3op_3a_imm8(ops, 0x0E, true),
            // VEX.256.66.0F38.W0 1A /r — broadcast 128 bits of FP data.
            "vbroadcastf128" => {
                avx::check_broadcast_shape("vbroadcastf128", ops, false)?;
                self.encode_avx_broadcast(ops, &[0x1A])
            }
            // Non-temporal stores: VEX.0F.WIG 2B (ps) / 66.0F.WIG 2B (pd)
            // and VEX.66.0F.WIG E7 (integer). Store-only forms.
            "vmovntps" => self.encode_avx_store(ops, 0x2B, false),
            "vmovntpd" => self.encode_avx_store(ops, 0x2B, true),
            "vmovntdq" => self.encode_avx_store(ops, 0xE7, true),

            // AVX2 broadcast from 128-bit memory
            "vbroadcasti128" => {
                avx::check_broadcast_shape("vbroadcasti128", ops, false)?;
                self.encode_avx_broadcast(ops, &[0x5A])
            }

            // AVX AES-NI

            // AVX PCLMULQDQ

            // Additional AVX packed integer
            "vpminub" => self.encode_avx_3op_commutative(ops, 0xDA, true, true),
            "vpmaxub" => self.encode_avx_3op_commutative(ops, 0xDE, true, true),
            "vpminsd" => self.encode_avx_3op_38(ops, 0x39, true),
            "vpmaxsd" => self.encode_avx_3op_38(ops, 0x3D, true),
            "vpminsb" => self.encode_avx_3op_38(ops, 0x38, true),
            "vpmaxsb" => self.encode_avx_3op_38(ops, 0x3C, true),
            "vpminuw" => self.encode_avx_3op_38(ops, 0x3A, true),
            "vpmaxuw" => self.encode_avx_3op_38(ops, 0x3E, true),
            "vpminsw" => self.encode_avx_3op_commutative(ops, 0xEA, true, true),
            "vpmaxsw" => self.encode_avx_3op_commutative(ops, 0xEE, true, true),
            "vpminud" => self.encode_avx_3op_38(ops, 0x3B, true),
            "vpmaxud" => self.encode_avx_3op_38(ops, 0x3F, true),
            "vpavgb" => self.encode_avx_3op_commutative(ops, 0xE0, true, true),
            "vpavgw" => self.encode_avx_3op_commutative(ops, 0xE3, true, true),
            "vpsadbw" => self.encode_avx_3op_commutative(ops, 0xF6, true, true),
            "vpmaddubsw" => self.encode_avx_3op_38(ops, 0x04, true),
            // AVX-VNNI (66 pp) — Raptor Lake+
            "vpdpbusd" => self.encode_avx_3op_38_pp(ops, 0x50, 1),
            "vpdpbusds" => self.encode_avx_3op_38_pp(ops, 0x51, 1),
            "vpdpwusd" => self.encode_avx_3op_38_pp(ops, 0xD2, 1),
            "vpdpwusds" => self.encode_avx_3op_38_pp(ops, 0xD3, 1),
            // AVX-VNNI-INT8 (F2/F3/none pp)
            "vpdpbssd" => self.encode_avx_3op_38_pp(ops, 0x50, 3),
            "vpdpbssds" => self.encode_avx_3op_38_pp(ops, 0x51, 3),
            "vpdpbsud" => self.encode_avx_3op_38_pp(ops, 0x50, 2),
            "vpdpbsuds" => self.encode_avx_3op_38_pp(ops, 0x51, 2),
            "vpdpbuud" => self.encode_avx_3op_38_pp(ops, 0x50, 0),
            "vpdpbuuds" => self.encode_avx_3op_38_pp(ops, 0x51, 0),
            // AVX-VNNI-INT16
            "vpdpwuud" => self.encode_avx_3op_38_pp(ops, 0xD2, 0),
            "vpdpwuuds" => self.encode_avx_3op_38_pp(ops, 0xD3, 0),
            "vpdpwssd" => self.encode_avx_3op_38_pp(ops, 0x52, 1),
            "vpdpwssds" => self.encode_avx_3op_38_pp(ops, 0x53, 1),
            "vpdpwsud" => self.encode_vnni_int16_vex(ops, mnemonic, 0xD2),
            "vpdpwsuds" => self.encode_vnni_int16_vex(ops, mnemonic, 0xD3),
            // Intel SDM v093 documents these VSM4 VEX.128/256 rows.
            "vsm4key4" => self.encode_avx_3op_38_pp(ops, 0xDA, 2),
            "vsm4rnds4" => self.encode_avx_3op_38_pp(ops, 0xDA, 3),
            // AVX-IFMA VEX rows (VEX.128/256.66.0F38.W1 B4/B5): reachable
            // via the {vex} hint — the default prefers the AVX512-IFMA EVEX
            // row (GAS 2.47: `{vex} vpmadd52huq %ymm3,%ymm1,%ymm2` =
            // `c4 e2 f5 b5 d3`, plain = `62 f2 f5 28 b5 d3`).
            "vpmadd52luq" => self.encode_avx_3op_38_pp_w1(ops, 0xB4, 1),
            "vpmadd52huq" => self.encode_avx_3op_38_pp_w1(ops, 0xB5, 1),
            // GFNI: binutils/GCC emit the legacy SSE forms for 128-bit
            // (66 0F38/0F3A; byte-verified against GAS 2.47, re-probed);
            // VEX forms exist in the ISA but binutils 2.44 neither
            // assembled nor disassembled them. Match GNU as exactly.
            "gf2p8mulb" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x38, 0xCF]),
            "gf2p8affineqb" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0xCE]),
            "gf2p8affineinvqb" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0x3A, 0xCF]),
            // VEX GFNI (GAS 2.47 oracle: `vgf2p8mulb %xmm1,%xmm2,%xmm3` =
            // `c4 e2 69 cf d9`; affine forms are ($imm, src2, src1, dst)).
            "vgf2p8mulb" => self.encode_avx_3op_38(ops, 0xCF, true),
            "vgf2p8affineqb" => self.encode_avx_3op_3a_pp_imm8(ops, 0xCE, 1, 1),
            "vgf2p8affineinvqb" => self.encode_avx_3op_3a_pp_imm8(ops, 0xCF, 1, 1),
            "vaesimc" => self.encode_avx_2op_38(ops, 0xDB, true),
            "vaeskeygenassist" => self.encode_avx_2op_3a_pp_imm8(ops, 0xDF, 1),
            // VAES 256 + VPCLMULQDQ 256
            "vaesenc" => self.encode_avx_3op_38(ops, 0xDC, true),
            // VEX.256 SHA-512 (0F38, pp=F2, W0); see `encode_sha512_vex`.
            "vsha512msg1" => self.encode_sha512_vex(ops, 0xCC, &[false, true], mnemonic),
            "vsha512msg2" => self.encode_sha512_vex(ops, 0xCD, &[true, true], mnemonic),
            "vsha512rnds2" => self.encode_sha512_vex(ops, 0xCB, &[false, true, true], mnemonic),
            "vaesenclast" => self.encode_avx_3op_38(ops, 0xDD, true),
            "vaesdec" => self.encode_avx_3op_38(ops, 0xDE, true),
            "vaesdeclast" => self.encode_avx_3op_38(ops, 0xDF, true),
            "vpclmulqdq" => self.encode_avx_3op_3a_pp_imm8(ops, 0x44, 1, 0),
            "vphaddw" => self.encode_avx_3op_38(ops, 0x01, true),
            "vphaddd" => self.encode_avx_3op_38(ops, 0x02, true),
            "vphaddsw" => self.encode_avx_3op_38(ops, 0x03, true),
            "vphsubw" => self.encode_avx_3op_38(ops, 0x05, true),
            "vphsubd" => self.encode_avx_3op_38(ops, 0x06, true),
            "vphsubsw" => self.encode_avx_3op_38(ops, 0x07, true),
            "vpmulhrsw" => self.encode_avx_3op_38(ops, 0x0B, true),
            "vphminposuw" => {
                // SSE4.1 / AVX: 128-bit only. VEX.L=1 is #UD.
                if ops.iter().any(
                    |op| matches!(op, Operand::Register(r) if is_ymm(&r.name) || is_zmm(&r.name)),
                ) {
                    Err("vphminposuw is 128-bit only".to_string())
                } else {
                    self.encode_avx_2op_38(ops, 0x41, true)
                }
            }
            "vmpsadbw" => self.encode_avx_3op_3a_imm8(ops, 0x42, true),
            "vpmaddwd" => self.encode_avx_3op_commutative(ops, 0xF5, true, true),
            "vpmulhw" => self.encode_avx_3op_commutative(ops, 0xE5, true, true),
            "vpsubusb" => self.encode_avx_3op(ops, 0xD8, true),
            "vpsubusw" => self.encode_avx_3op(ops, 0xD9, true),
            "vpackuswb" => self.encode_avx_3op(ops, 0x67, true),
            "vpackssdw" => self.encode_avx_3op(ops, 0x6B, true),
            "vpackusdw" => self.encode_avx_3op_38(ops, 0x2B, true),
            "vpacksswb" => self.encode_avx_3op(ops, 0x63, true),
            "vpaddusb" => self.encode_avx_3op_commutative(ops, 0xDC, true, true),
            "vpaddusw" => self.encode_avx_3op_commutative(ops, 0xDD, true, true),
            "vpaddsb" => self.encode_avx_3op_commutative(ops, 0xEC, true, true),
            "vpaddsw" => self.encode_avx_3op_commutative(ops, 0xED, true, true),
            "vpsubsb" => self.encode_avx_3op(ops, 0xE8, true),
            "vpsubsw" => self.encode_avx_3op(ops, 0xE9, true),

            // AVX float misc (vshufps/vshufpd are in 0F map, not 0F3A)
            "vshufps" => self.encode_avx_3op_0f_imm8(ops, 0xC6, false),
            "vshufpd" => self.encode_avx_3op_0f_imm8(ops, 0xC6, true),
            "vunpcklpd" => self.encode_avx_3op(ops, 0x14, true),
            "vunpckhpd" => self.encode_avx_3op(ops, 0x15, true),
            "vunpcklps" => self.encode_avx_3op_np(ops, 0x14),
            "vunpckhps" => self.encode_avx_3op_np(ops, 0x15),
            "vmovlhps" => self.encode_avx_3op_np(ops, 0x16),
            "vmovhlps" => self.encode_avx_3op_np(ops, 0x12),
            "vmovddup" => self.encode_avx_2op_0f(ops, 0x12, 3), // VEX.F2.0F 12 /r
            "vlddqu" => self.encode_avx_2op_0f(ops, 0xF0, 3),   // VEX.F2.0F F0 /r
            "vmovshdup" => self.encode_avx_2op_0f(ops, 0x16, 2), // VEX.F3.0F 16 /r
            "vmovsldup" => self.encode_avx_2op_0f(ops, 0x12, 2), // VEX.F3.0F 12 /r
            // AVX FP min/max + horizontal + converts (pp: 0=none,1=66,2=F3,3=F2)
            "vminps" => self.encode_avx_3op_np(ops, 0x5D),
            "vmaxps" => self.encode_avx_3op_np(ops, 0x5F),
            "vminpd" => self.encode_avx_3op(ops, 0x5D, true),
            "vmaxpd" => self.encode_avx_3op(ops, 0x5F, true),
            // vhaddps/vhsubps/vaddsubps use the F2 prefix (VEX pp=3); the old
            // code passed pp=2 (F3), encoding an illegal instruction that
            // SIGILLs on hardware (reproduced by _mm256_hadd_ps).
            "vhaddps" => self.encode_avx_3op_pp(ops, 0x7C, 3),
            "vhaddpd" => self.encode_avx_3op_pp(ops, 0x7C, 1),
            "vhsubps" => self.encode_avx_3op_pp(ops, 0x7D, 3),
            "vhsubpd" => self.encode_avx_3op_pp(ops, 0x7D, 1),
            "vaddsubps" => self.encode_avx_3op_pp(ops, 0xD0, 3),
            "vaddsubpd" => self.encode_avx_3op_pp(ops, 0xD0, 1),
            "vcvtps2pd" => self.encode_vcvt(ops, "vcvtps2pd"),
            "vcvtpd2ps" => self.encode_vcvt(ops, "vcvtpd2ps"),
            "vcvtdq2pd" => self.encode_vcvt(ops, "vcvtdq2pd"),
            "vcvtpd2dq" => self.encode_vcvt(ops, "vcvtpd2dq"),
            "vcvttpd2dq" => self.encode_vcvt(ops, "vcvttpd2dq"),
            "vtestps" => self.encode_avx_2op_38(ops, 0x0E, true),
            "vtestpd" => self.encode_avx_2op_38(ops, 0x0F, true),
            "vmovmskps" => self.encode_avx_extract_gp(ops, 0x50, false),
            "vmovmskpd" => self.encode_avx_extract_gp(ops, 0x50, true),
            "vroundps" => self.encode_avx_2op_3a_pp_imm8(ops, 0x08, 1),
            "vroundpd" => self.encode_avx_2op_3a_pp_imm8(ops, 0x09, 1),
            "vroundss" => Self::check_avx_scalar_xmm("vroundss", ops)
                .and_then(|()| self.encode_avx_3op_3a_imm8(ops, 0x0A, true)),
            "vroundsd" => Self::check_avx_scalar_xmm("vroundsd", ops)
                .and_then(|()| self.encode_avx_3op_3a_imm8(ops, 0x0B, true)),
            // VINSERTPS imm8 is unsigned 0..255 (GAS 2.47: `$-2` is
            // `operand type mismatch` — byte-probed; the EVEX-promoted
            // row checks the same range in encoder/promoted.rs).
            "vinsertps" => {
                if let Some(Operand::Immediate(ImmediateValue::Integer(v))) = ops.first() {
                    if !(0..=255).contains(v) {
                        return Err("operand type mismatch for `vinsertps'".to_string());
                    }
                }
                self.encode_avx_3op_3a_imm8(ops, 0x21, true)
            }
            "vextractps" => self.encode_avx_extract_gpr_imm8(ops, 0x17, true),
            "vdpps" => self.encode_avx_3op_3a_imm8(ops, 0x40, true),
            "vdppd" => self.encode_avx_3op_3a_imm8(ops, 0x41, true),

            // FMA3: all 48 VEX forms in one rule.  The encoding is completely
            // regular, so a table beats 48 hand-written arms that each risked a
            // transcription error (the previous scalar arms did in fact select
            // F3/F2 prefixes, which encode illegal instructions).
            //
            //   VEX.66.0F38.W0 for the ps/ss element types, W1 for pd/sd.
            //   The mandatory prefix is ALWAYS 66; the scalar-vs-packed choice
            //   is carried by the opcode's low bit, not by the prefix.
            //   opcode = base(operation) + 0x10 * (order/100 - 1) + is_scalar
            // Verified against GAS 2.47, e.g.
            //   vfmadd132sd %xmm1,%xmm2,%xmm3 -> c4 e2 e9 99 d9
            //   vfnmsub231ps %ymm1,%ymm2,%ymm3 -> c4 e2 6d be d9
            m if is_fma3_vex(m) => {
                let (opcode, w) = fma3_opcode(m).ok_or("bad FMA3 mnemonic")?;
                // Scalar rows (the ss/sd element types) are XMM-only like
                // every VEX scalar FP family (GAS 2.47: `vfmadd231sd
                // %ymm1,%xmm2,%xmm3` -> `operand size mismatch`; the
                // packed ps/pd rows keep ymm/zmm). NOTE the opcode low
                // bit is NOT the scalar test: vfmaddsub/vfmsubadd own
                // the odd opcodes 0x96/0x97/... while being packed-only.
                if m.ends_with("ss") || m.ends_with("sd") {
                    Self::check_avx_scalar_xmm(m, ops)?;
                }
                if w == 1 {
                    self.encode_avx_3op_38_w1(ops, opcode, true)
                } else {
                    self.encode_avx_3op_38(ops, opcode, true)
                }
            }

            // AVX comparison with immediate (vcmpps/vcmppd/vcmpss/vcmpsd)
            "vcmpps" => self.encode_avx_3op_0f_imm8(ops, 0xC2, false),
            "vcmppd" => self.encode_avx_3op_0f_imm8(ops, 0xC2, true),
            "vcmpss" => self.encode_avx_cmp_scalar(ops, 0xC2, 2, "vcmpss"), // VEX.NDS.LIG.F3.0F C2 /r ib
            "vcmpsd" => self.encode_avx_cmp_scalar(ops, 0xC2, 3, "vcmpsd"), // VEX.NDS.LIG.F2.0F C2 /r ib

            // AVX scalar float operations (VEX.NDS.LIG.F3/F2.0F)
            "vmovss" => self.encode_avx_scalar_mov(ops, 0x10, 0x11, 2, "vmovss"), // F3 prefix
            "vmovsd" if !ops.is_empty() => self.encode_avx_scalar_mov(ops, 0x10, 0x11, 3, "vmovsd"), // F2 prefix
            "vaddss" => self.encode_avx_scalar_3op(ops, 0x58, 2, "vaddss"), // VEX.NDS.LIG.F3.0F 58
            "vsubss" => self.encode_avx_scalar_3op(ops, 0x5C, 2, "vsubss"), // VEX.NDS.LIG.F3.0F 5C
            "vmulss" => self.encode_avx_scalar_3op(ops, 0x59, 2, "vmulss"), // VEX.NDS.LIG.F3.0F 59
            "vdivss" => self.encode_avx_scalar_3op(ops, 0x5E, 2, "vdivss"), // VEX.NDS.LIG.F3.0F 5E
            "vaddsd" => self.encode_avx_scalar_3op(ops, 0x58, 3, "vaddsd"), // VEX.NDS.LIG.F2.0F 58
            "vsubsd" => self.encode_avx_scalar_3op(ops, 0x5C, 3, "vsubsd"), // VEX.NDS.LIG.F2.0F 5C
            "vmulsd" => self.encode_avx_scalar_3op(ops, 0x59, 3, "vmulsd"), // VEX.NDS.LIG.F2.0F 59
            "vdivsd" => self.encode_avx_scalar_3op(ops, 0x5E, 3, "vdivsd"), // VEX.NDS.LIG.F2.0F 5E
            "vmaxss" => self.encode_avx_scalar_3op(ops, 0x5F, 2, "vmaxss"),
            "vminss" => self.encode_avx_scalar_3op(ops, 0x5D, 2, "vminss"),
            "vmaxsd" => self.encode_avx_scalar_3op(ops, 0x5F, 3, "vmaxsd"),
            "vminsd" => self.encode_avx_scalar_3op(ops, 0x5D, 3, "vminsd"),

            // AVX extract/permute
            // vpermilps/vpermilpd have two forms: immediate (0F3A 04/05) and
            // variable-index (0F38 0C/0D, first operand = index register/mem).
            "vpermilps" => {
                if matches!(ops.first(), Some(Operand::Immediate(_))) {
                    self.encode_avx_shuffle_3a(ops, 0x04, true) // VEX.256.66.0F3A 04 /r ib (imm form)
                } else {
                    self.encode_avx_3op_38(ops, 0x0C, true) // VEX.256.66.0F38 0C /r (var form)
                }
            }
            "vpermilpd" => {
                if matches!(ops.first(), Some(Operand::Immediate(_))) {
                    self.encode_avx_shuffle_3a(ops, 0x05, true) // VEX.256.66.0F3A 05 /r ib (imm form)
                } else {
                    self.encode_avx_3op_38(ops, 0x0D, true) // VEX.256.66.0F38 0D /r (var form)
                }
            }

            // AVX conversions
            "vcvtps2dq" => self.encode_vcvt(ops, "vcvtps2dq"),
            "vcvtdq2ps" => self.encode_vcvt(ops, "vcvtdq2ps"),
            "vcvttps2dq" => self.encode_vcvt(ops, "vcvttps2dq"),

            // AVX insert/extract
            "vpinsrb" => self.encode_avx_insert_gp(ops, 0x20, true),
            "vpinsrw" => self.encode_avx_insert_gp_0f(ops, 0xC4, true),
            "vpinsrd" => self.encode_avx_insert_gp(ops, 0x22, true),
            "vpinsrq" if ops.len() == 4 => {
                // Already handled above, but catch the 4-op form
                self.encode_avx_insert_gp_w1(ops, 0x22, true)
            }
            "vpextrb" => self.encode_avx_extract_byte(ops, 0x14, true),
            "vpextrd" => self.encode_avx_extract_byte(ops, 0x16, true),
            "vpextrw" => self.encode_avx_extract_w(ops),

            // ---- AVX-512 (EVEX-encoded) ----
            "vpxord" => self.encode_evex_3op(ops, 0xEF, 1, 0), // EVEX.NDS.{128,256,512}.66.0F.W0 EF /r
            "vpxorq" => self.encode_evex_3op(ops, 0xEF, 1, 1), // EVEX.NDS.{128,256,512}.66.0F.W1 EF /r
            "vpandd" => self.encode_evex_3op(ops, 0xDB, 1, 0), // EVEX.NDS.66.0F.W0 DB /r
            "vpandq" => self.encode_evex_3op(ops, 0xDB, 1, 1), // EVEX.NDS.66.0F.W1 DB /r
            "vpord" => self.encode_evex_3op(ops, 0xEB, 1, 0),  // EVEX.NDS.66.0F.W0 EB /r
            "vporq" => self.encode_evex_3op(ops, 0xEB, 1, 1),  // EVEX.NDS.66.0F.W1 EB /r
            // AVX-512 packed rotate by immediate
            "vprold" => self.encode_evex_rotate_imm(ops, 0x72, 1, 0), // EVEX.NDS.66.0F.W0 72 /1 ib
            "vprolq" => self.encode_evex_rotate_imm(ops, 0x72, 1, 1), // EVEX.NDS.66.0F.W1 72 /1 ib
            "vprord" => self.encode_evex_rotate_imm(ops, 0x72, 0, 0), // EVEX.NDS.66.0F.W0 72 /0 ib
            "vprorq" => self.encode_evex_rotate_imm(ops, 0x72, 0, 1), // EVEX.NDS.66.0F.W1 72 /0 ib

            // ---- BMI2 instructions (VEX-encoded, GPR) ----
            "shrxq" => self.encode_bmi2_shift(ops, 0xF7, 3, 1), // F2.0F38.W1
            "shrxl" => self.encode_bmi2_shift(ops, 0xF7, 3, 0), // F2.0F38.W0
            "shlxq" => self.encode_bmi2_shift(ops, 0xF7, 1, 1), // 66.0F38.W1
            "shlxl" => self.encode_bmi2_shift(ops, 0xF7, 1, 0), // 66.0F38.W0
            "sarxq" => self.encode_bmi2_shift(ops, 0xF7, 2, 1), // F3.0F38.W1
            "sarxl" => self.encode_bmi2_shift(ops, 0xF7, 2, 0), // F3.0F38.W0
            "rorxq" => self.encode_bmi2_rorx(ops, 1),           // F2.0F3A.W1 F0 /r imm8
            "rorxl" => self.encode_bmi2_rorx(ops, 0),           // F2.0F3A.W0 F0 /r imm8
            "bzhiq" => self.encode_bmi2_shift(ops, 0xF5, 0, 1), // NP.0F38.W1
            "bzhil" => self.encode_bmi2_shift(ops, 0xF5, 0, 0), // NP.0F38.W0
            "pextq" => self.encode_bmi2_shift(ops, 0xF5, 2, 1), // F3.0F38.W1
            "pextl" => self.encode_bmi2_shift(ops, 0xF5, 2, 0), // F3.0F38.W0
            "pdepq" => self.encode_bmi2_shift(ops, 0xF5, 3, 1), // F2.0F38.W1
            "pdepl" => self.encode_bmi2_shift(ops, 0xF5, 3, 0), // F2.0F38.W0
            "mulxq" => self.encode_bmi2_shift(ops, 0xF6, 3, 1), // F2.0F38.W1
            "mulxl" => self.encode_bmi2_shift(ops, 0xF6, 3, 0), // F2.0F38.W0
            "andnq" => self.encode_bmi_andn(ops, 1),            // NP.0F38.W1
            "andnl" => self.encode_bmi_andn(ops, 0),            // NP.0F38.W0
            // BMI1 blsi/blsr/blsmsk share opcode F3; ModRM.reg selects which:
            //   /3 = blsi, /1 = blsr, /2 = blsmsk.  Destination goes in vvvv.
            "blsil" => self.encode_bmi_blsx(ops, 3, 0),
            "blsiq" => self.encode_bmi_blsx(ops, 3, 1),
            "blsrl" => self.encode_bmi_blsx(ops, 1, 0),
            "blsrq" => self.encode_bmi_blsx(ops, 1, 1),
            "blsmskl" => self.encode_bmi_blsx(ops, 2, 0),
            "blsmskq" => self.encode_bmi_blsx(ops, 2, 1),
            "bextrl" | "bextrq" => {
                let w = if mnemonic == "bextrq" { 1 } else { 0 };
                self.encode_bmi2_shift(ops, 0xF7, 0, w) // NP.0F38.Wx
            }
            // BMI2 suffix-less forms: infer 32/64-bit from destination register
            "shrx" => {
                let w = self.bmi2_infer_w(ops);
                self.encode_bmi2_shift(ops, 0xF7, 3, w)
            }
            "shlx" => {
                let w = self.bmi2_infer_w(ops);
                self.encode_bmi2_shift(ops, 0xF7, 1, w)
            }
            "sarx" => {
                let w = self.bmi2_infer_w(ops);
                self.encode_bmi2_shift(ops, 0xF7, 2, w)
            }
            "rorx" => {
                let w = self.bmi2_infer_w(ops);
                self.encode_bmi2_rorx(ops, w)
            }
            "bzhi" => {
                let w = self.bmi2_infer_w(ops);
                self.encode_bmi2_shift(ops, 0xF5, 0, w)
            }
            "pext" => {
                let w = self.bmi2_infer_w(ops);
                self.encode_bmi2_shift(ops, 0xF5, 2, w)
            }
            "pdep" => {
                let w = self.bmi2_infer_w(ops);
                self.encode_bmi2_shift(ops, 0xF5, 3, w)
            }
            "mulx" => {
                let w = self.bmi2_infer_w(ops);
                self.encode_bmi2_shift(ops, 0xF6, 3, w)
            }
            "andn" => {
                let w = self.bmi2_infer_w(ops);
                self.encode_bmi_andn(ops, w)
            }
            "bextr" => {
                let w = self.bmi2_infer_w(ops);
                self.encode_bmi2_shift(ops, 0xF7, 0, w)
            }
            "blsi" => {
                let w = self.bmi2_infer_w(ops);
                self.encode_bmi_blsx(ops, 3, w)
            }
            "blsr" => {
                let w = self.bmi2_infer_w(ops);
                self.encode_bmi_blsx(ops, 1, w)
            }
            "blsmsk" => {
                let w = self.bmi2_infer_w(ops);
                self.encode_bmi_blsx(ops, 2, w)
            }

            // ---- Suffix-less forms (infer size from operands) ----
            // These are commonly emitted by inline asm
            "push" => self.encode_push(ops, 8),
            // 16-bit push/pop: 0x66 operand-size prefix + the normal form.
            "pushw" => self.encode_push(ops, 2),
            "popw" => {
                self.bytes.push(0x66);
                self.encode_pop(ops)
            }
            "pop" => self.encode_pop(ops),
            "mov" => self.encode_suffixless_mov(ops),
            "add" => self.encode_suffixless_alu(ops, 0),
            "sub" => self.encode_suffixless_alu(ops, 5),
            "xor" => self.encode_suffixless_alu(ops, 6),
            "and" => self.encode_suffixless_alu(ops, 4),
            "or" => self.encode_suffixless_alu(ops, 1),
            "cmp" => self.encode_suffixless_alu(ops, 7),
            "test" => self.encode_suffixless_test(ops),
            "shr" => self.encode_suffixless_shift(ops, 5),
            "shl" | "sal" => self.encode_suffixless_shift(ops, 4),
            "sar" => self.encode_suffixless_shift(ops, 7),
            "inc" => self.encode_suffixless_unary(ops, 0),
            "dec" => self.encode_suffixless_unary(ops, 1),
            "neg" => self.encode_suffixless_unary(ops, 3),
            "not" => self.encode_suffixless_unary(ops, 2),
            "lea" => {
                // Infer size from destination register
                if ops.len() == 2 {
                    if let Operand::Register(dst) = &ops[1] {
                        let size = infer_reg_size(&dst.name);
                        return self.encode_lea(ops, size);
                    }
                }
                Err("unsupported lea operands".to_string())
            }
            "xchg" => {
                if ops.len() == 2 {
                    let size = infer_operand_size_from_pair(&ops[0], &ops[1]);
                    let suffix_mnemonic = match size {
                        1 => "xchgb",
                        2 => "xchgw",
                        4 => "xchgl",
                        _ => "xchgq",
                    };
                    self.encode_xchg(ops, suffix_mnemonic)
                } else {
                    Err("xchg requires 2 operands".to_string())
                }
            }
            "imul" => {
                // GAS 2.47 size law: the register operand decides;
                // memory-only defaults to 32 bits (`imul (%rax)` = f7 28,
                // byte-verified), matching mul/div/idiv above.
                let size = match ops.last() {
                    Some(Operand::Register(r)) => infer_reg_size(&r.name),
                    _ => 4,
                };
                self.encode_imul(ops, size)
            }
            "mul" => {
                // GAS 2.47 size law (see encode_suffixless_unary): the
                // register operand decides; memory-only defaults to 32-bit.
                // Unlike div/idiv, mul accepts NO accumulator-hint second
                // operand (`mul %cx,%ax` — GAS: "number of operands
                // mismatch for `mul'"; div/idiv are special in its tables).
                if ops.len() != 1 {
                    return Err("number of operands mismatch for `mul'".to_string());
                }
                let size = match ops.last() {
                    Some(Operand::Register(r)) => infer_reg_size(&r.name),
                    _ => 4,
                };
                self.encode_unary_rm_66(ops, 4, size)
            }
            // div/idiv: every spelling (suffixless, b/w/l/q) funnels here —
            // the accumulator-hint 2-op law and the size live in one place.
            "div" => {
                let size = match ops.first() {
                    Some(Operand::Register(r)) => infer_reg_size(&r.name),
                    _ => 4,
                };
                self.encode_div_idiv(ops, 6, size, "div")
            }
            "idiv" => {
                let size = match ops.first() {
                    Some(Operand::Register(r)) => infer_reg_size(&r.name),
                    _ => 4,
                };
                self.encode_div_idiv(ops, 7, size, "idiv")
            }
            "bswap" => {
                let size = if let Some(Operand::Register(r)) = ops.first() {
                    infer_reg_size(&r.name)
                } else {
                    8
                };
                self.encode_bswap(ops, size)
            }
            "bsf" => self.encode_bit_scan(ops, "bsfq", 0xBC),
            "bsr" => self.encode_bit_scan(ops, "bsrq", 0xBD),
            "cmovzq" | "cmovnzq" | "cmovsq" | "cmovnsq" | "cmovpq" | "cmovnpq" => {
                self.encode_cmovcc(ops, mnemonic)
            }
            "cmovzl" | "cmovnzl" | "cmovsl" | "cmovnsl" | "cmovpl" | "cmovnpl" => {
                self.encode_cmovcc(ops, mnemonic)
            }
            "cmovzw" | "cmovnzw" | "cmovsw" | "cmovnsw" | "cmovpw" | "cmovnpw" => {
                self.encode_cmovcc(ops, mnemonic)
            }

            // Suffix-less cmov (infer from operand size)
            "cmovz" | "cmovnz" | "cmovs" | "cmovns" | "cmovp" | "cmovnp" | "cmove" | "cmovne"
            | "cmovl" | "cmovle" | "cmovg" | "cmovge" | "cmovb" | "cmovbe" | "cmova" | "cmovae"
            | "cmovc" | "cmovnc" | "cmovno" | "cmovo" | "cmovna" | "cmovnb" | "cmovnbe"
            | "cmovnge" | "cmovng" | "cmovnle" | "cmovnl" | "cmovpe" | "cmovpo" | "cmovnae" => {
                if ops.len() == 2 || ops.len() == 3 {
                    let size = infer_operand_size_from_pair(&ops[0], ops.last().unwrap());
                    let suffix = match size {
                        8 => "q",
                        4 => "l",
                        2 => "w",
                        _ => "l",
                    };
                    let new_mnemonic = format!("{}{}", mnemonic, suffix);
                    self.encode_cmovcc(ops, &new_mnemonic)
                } else {
                    Err("cmov requires 2 or 3 operands".to_string())
                }
            }

            // Additional cmov variants with size suffix
            "cmovcq" | "cmovncq" | "cmovnaq" | "cmovnbeq" | "cmovngeq" | "cmovngq" | "cmovnleq"
            | "cmovnlq" | "cmovnoq" | "cmovnaeq" | "cmovnbq" | "cmovoq" | "cmovpeq" | "cmovpoq"
            | "cmovcl" | "cmovncl" | "cmovnal" | "cmovnbel" | "cmovngel" | "cmovngl"
            | "cmovnlel" | "cmovnll" | "cmovnol" | "cmovnael" | "cmovnbl" | "cmovol"
            | "cmovpel" | "cmovpol" | "cmovcw" | "cmovncw" | "cmovnaw" | "cmovnbew"
            | "cmovngew" | "cmovngw" | "cmovnlew" | "cmovnlw" | "cmovnow" | "cmovnaew"
            | "cmovnbw" | "cmovow" | "cmovpew" | "cmovpow" => self.encode_cmovcc(ops, mnemonic),

            // Additional set instructions
            "setcc" => self.encode_setcc(ops, "setc"),

            // ---- imul with suffix forms we haven't caught ----
            "imulw" => self.encode_imul(ops, 2),
            "imulb" => self.encode_imul(ops, 1),

            // ---- Additional ADC/SBB sizes ----
            "adcw" | "adcb" => self.encode_alu(ops, mnemonic, 2),
            "sbbw" | "sbbb" => self.encode_alu(ops, mnemonic, 3),

            // ---- divw, divb, idivw, idivb, mulb ----
            "divw" => self.encode_div_idiv(ops, 6, 2, "div"),
            "divb" => self.encode_div_idiv(ops, 6, 1, "div"),
            "idivw" => self.encode_div_idiv(ops, 7, 2, "idiv"),
            "idivb" => self.encode_div_idiv(ops, 7, 1, "idiv"),
            "mulb" => self.encode_unary_rm(ops, 4, 1),

            // ---- AVX: vzeroupper ----
            "vzeroupper" => {
                // VEX.128.0F.WIG 77
                self.emit_vex(false, false, false, 1, 0, 0, 0, 0);
                self.bytes.push(0x77);
                Ok(())
            }
            "vzeroall" => {
                // VEX.256.0F.WIG 77
                self.emit_vex(false, false, false, 1, 0, 0, 1, 0);
                self.bytes.push(0x77);
                Ok(())
            }

            // Additional AVX operations
            "vpaddq" => self.encode_avx_3op_commutative(ops, 0xD4, true, true),
            "vpsubq" => self.encode_avx_3op(ops, 0xFB, true),
            "vpsrldq" => {
                // VEX.NDD.128/256.66.0F 73 /3 ib
                if ops.len() != 3 {
                    return Err("vpsrldq requires 3 operands".to_string());
                }
                match (&ops[0], &ops[1], &ops[2]) {
                    (
                        Operand::Immediate(ImmediateValue::Integer(imm)),
                        Operand::Register(src),
                        Operand::Register(dst),
                    ) => {
                        let src_num = reg_num(&src.name).ok_or("bad register")?;
                        let l = if is_ymm(&src.name) || is_ymm(&dst.name) {
                            1
                        } else {
                            0
                        };
                        let b = needs_vex_ext(&src.name);
                        let dst_num_full = reg_num(&dst.name).ok_or("bad register")?
                            | (if needs_vex_ext(&dst.name) { 8 } else { 0 });
                        self.emit_vex(false, false, b, 1, 0, dst_num_full, l, 1);
                        self.bytes.push(0x73);
                        self.bytes.push(self.modrm(3, 3, src_num));
                        self.bytes.push(*imm as u8);
                        Ok(())
                    }
                    _ => Err("unsupported vpsrldq operands".to_string()),
                }
            }
            "vpslldq" => {
                if ops.len() != 3 {
                    return Err("vpslldq requires 3 operands".to_string());
                }
                match (&ops[0], &ops[1], &ops[2]) {
                    (
                        Operand::Immediate(ImmediateValue::Integer(imm)),
                        Operand::Register(src),
                        Operand::Register(dst),
                    ) => {
                        let src_num = reg_num(&src.name).ok_or("bad register")?;
                        let l = if is_ymm(&src.name) || is_ymm(&dst.name) {
                            1
                        } else {
                            0
                        };
                        let b = needs_vex_ext(&src.name);
                        let dst_num_full = reg_num(&dst.name).ok_or("bad register")?
                            | (if needs_vex_ext(&dst.name) { 8 } else { 0 });
                        self.emit_vex(false, false, b, 1, 0, dst_num_full, l, 1);
                        self.bytes.push(0x73);
                        self.bytes.push(self.modrm(3, 7, src_num));
                        self.bytes.push(*imm as u8);
                        Ok(())
                    }
                    _ => Err("unsupported vpslldq operands".to_string()),
                }
            }
            "vptest" => {
                // VEX.NDS.128/256.66.0F38 17 /r. Both the register and the
                // memory form are load-bearing: the kernel's
                // aes-gcm-aesni-x86_64.S tests unaligned memory operands
                // directly (`vptest \mem, \reg` in its _test_mem macro),
                // and a fresh tree assembles that file with lccc as the
                // integrated assembler.
                if ops.len() != 2 {
                    return Err("vptest requires 2 operands".to_string());
                }
                match (&ops[0], &ops[1]) {
                    (Operand::Register(src), Operand::Register(dst)) => {
                        let src_num = reg_num(&src.name).ok_or("bad register")?;
                        let dst_num = reg_num(&dst.name).ok_or("bad register")?;
                        let l = if is_ymm(&src.name) || is_ymm(&dst.name) {
                            1
                        } else {
                            0
                        };
                        let r = needs_vex_ext(&dst.name);
                        let b = needs_vex_ext(&src.name);
                        self.emit_vex(r, false, b, 2, 0, 0, l, 1);
                        self.bytes.push(0x17);
                        self.bytes.push(self.modrm(3, dst_num, src_num));
                        Ok(())
                    }
                    // mem source (GAS 2.47: `vptest (%rdi), %xmm4`
                    // -> `c4 e2 7d 17 20`).  The modrm.reg field holds the
                    // (Intel) destination register, modrm.rm the memory
                    // operand; L follows the register width; VEX.B/X come
                    // from the memory base/index.
                    (Operand::Memory(mem), Operand::Register(dst)) => {
                        let dst_num = reg_num(&dst.name).ok_or("bad register")?;
                        let l = if is_ymm(&dst.name) { 1 } else { 0 };
                        let r = needs_vex_ext(&dst.name);
                        let (x, b_ext) = mem_vex_xb_bits(mem);
                        self.emit_vex(r, x, b_ext, 2, 0, 0, l, 1);
                        self.bytes.push(0x17);
                        self.encode_modrm_mem(dst_num, mem)
                    }
                    _ => Err("unsupported vptest operands".to_string()),
                }
            }
            "vpextrq" => {
                // VEX.128.66.0F3A.W1 16 /r ib
                if ops.len() != 3 {
                    return Err("vpextrq requires 3 operands".to_string());
                }
                match (&ops[0], &ops[1], &ops[2]) {
                    (
                        Operand::Immediate(ImmediateValue::Integer(imm)),
                        Operand::Register(src),
                        Operand::Register(dst),
                    ) => {
                        let src_num = reg_num(&src.name).ok_or("bad register")?;
                        let dst_num = reg_num(&dst.name).ok_or("bad register")?;
                        let r = needs_vex_ext(&src.name);
                        let b = needs_vex_ext(&dst.name);
                        self.emit_vex(r, false, b, 3, 1, 0, 0, 1);
                        self.bytes.push(0x16);
                        self.bytes.push(self.modrm(3, src_num, dst_num));
                        self.bytes.push(*imm as u8);
                        Ok(())
                    }
                    // mem64 dest (GAS 2.47: `vpextrq $7, %xmm8, (%rdi)`
                    // -> `c4 e3 f9 16 21 07`).
                    (
                        Operand::Immediate(ImmediateValue::Integer(imm)),
                        Operand::Register(src),
                        Operand::Memory(mem),
                    ) => {
                        let src_num = reg_num(&src.name).ok_or("bad register")?;
                        let r = needs_vex_ext(&src.name);
                        let (x, b_ext) = mem_vex_xb_bits(mem);
                        self.emit_vex(r, x, b_ext, 3, 1, 0, 0, 1);
                        self.bytes.push(0x16);
                        let rc = self.relocations.len();
                        self.encode_modrm_mem(src_num, mem)?;
                        self.bytes.push(*imm as u8);
                        self.adjust_rip_reloc_addend(rc, 1);
                        Ok(())
                    }
                    _ => Err("unsupported vpextrq operands".to_string()),
                }
            }
            // The 4-op form routes to the guarded `"vpinsrq"` arm above
            // (`encode_avx_insert_gp_w1`); anything else is an arity error.
            "vpinsrq" => Err("vpinsrq requires 4 operands".to_string()),

            // ---- Suffix-less shrd/shld ----
            "shrd" => {
                if ops.len() == 3 || ops.len() == 4 {
                    self.encode_double_shift(ops, 0xAC, double_shift_size(ops))
                } else {
                    Err("shrd requires 3 or 4 operands".to_string())
                }
            }
            "shld" => {
                if ops.len() == 3 || ops.len() == 4 {
                    self.encode_double_shift(ops, 0xA4, double_shift_size(ops))
                } else {
                    Err("shld requires 3 or 4 operands".to_string())
                }
            }

            // ---- Suffix-less adc/sbb ----
            "adc" => self.encode_suffixless_alu(ops, 2),
            "sbb" => self.encode_suffixless_alu(ops, 3),

            // ---- Additional x87 ----
            "fistpl" => self.encode_x87_mem(ops, &[0xDB], 3),
            "fistl" => self.encode_x87_mem(ops, &[0xDB], 2),
            // `s` suffix = 16-bit integer operand (DF opcode group).
            "fists" => self.encode_x87_mem(ops, &[0xDF], 2),
            "fistps" => self.encode_x87_mem(ops, &[0xDF], 3),
            "fisttps" => self.encode_x87_mem(ops, &[0xDF], 1),
            "fildl" => self.encode_x87_mem(ops, &[0xDB], 0),
            "filds" => self.encode_x87_mem(ops, &[0xDF], 0),
            "fisttpl" => self.encode_x87_mem(ops, &[0xDB], 1),
            "fdivl" => self.encode_x87_mem(ops, &[0xDC], 6),
            "fdivs" => self.encode_x87_mem(ops, &[0xD8], 6),
            "fmull" => self.encode_x87_mem(ops, &[0xDC], 1),
            "fmuls" => self.encode_x87_mem(ops, &[0xD8], 1),
            "fsubl" => self.encode_x87_mem(ops, &[0xDC], 4),
            "fsubs" => self.encode_x87_mem(ops, &[0xD8], 4),
            "faddl" => self.encode_x87_mem(ops, &[0xDC], 0),
            "fadds" => self.encode_x87_mem(ops, &[0xD8], 0),
            // fdivrp with 2 operands is handled by the no-operand form above

            // ---- lock cmpxchg8b ----
            "cmpxchg8b" => {
                if ops.len() != 1 {
                    return Err("cmpxchg8b requires 1 operand".to_string());
                }
                match &ops[0] {
                    Operand::Memory(mem) => {
                        self.emit_rex_rm(0, "", mem);
                        self.bytes.extend_from_slice(&[0x0F, 0xC7]);
                        self.encode_modrm_mem(1, mem)
                    }
                    _ => Err("cmpxchg8b requires memory operand".to_string()),
                }
            }

            // ---- Additional suffixless forms ----
            // Unsuffixed bt/bts/btr/btc take their width from the operand, the
            // same way GAS does.  Hard-coding the `q` form put a REX.W on
            // `bt $7,%eax`, making it 5 bytes where every other assembler
            // (GAS, clang, gcc, icc, icx) emits 4.  The bit-offset semantics
            // are unchanged for an in-range immediate, so the REX.W was pure
            // waste.  Memory operands with no register to inspect keep the
            // 32-bit default, which is what GAS picks (with a warning).
            "bt" | "bts" | "btr" | "btc" => {
                let width = ops
                    .iter()
                    .find_map(|op| match op {
                        Operand::Register(r) => match reg_class(&r.name) {
                            RegClass::Gp(w) => Some(w),
                            _ => None,
                        },
                        _ => None,
                    })
                    .unwrap_or(4);
                let suffixed = match width {
                    8 => format!("{}q", mnemonic),
                    2 => format!("{}w", mnemonic),
                    _ => format!("{}l", mnemonic),
                };
                self.encode_bt(ops, &suffixed)
            }
            "rcl" => self.encode_suffixless_shift(ops, 2),
            "rcr" => self.encode_suffixless_shift(ops, 3),
            "rol" => self.encode_suffixless_shift(ops, 0),
            "ror" => self.encode_suffixless_shift(ops, 1),

            // 1-operand shift forms are now handled in encode_shift directly

            // ---- Additional x87 forms from upstream ----
            "fsts" => self.encode_x87_mem(ops, &[0xD9], 2),

            // x87 constants
            "fld1" => {
                self.bytes.extend_from_slice(&[0xD9, 0xE8]);
                Ok(())
            }
            "fldl2e" => {
                self.bytes.extend_from_slice(&[0xD9, 0xEA]);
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
            "fldz" => {
                self.bytes.extend_from_slice(&[0xD9, 0xEE]);
                Ok(())
            }
            "fldpi" => {
                self.bytes.extend_from_slice(&[0xD9, 0xEB]);
                Ok(())
            }
            "fldl2t" => {
                self.bytes.extend_from_slice(&[0xD9, 0xE9]);
                Ok(())
            }

            // x87 arithmetic (zero-operand forms operate on st(0),st(1))
            "fabs" => {
                self.bytes.extend_from_slice(&[0xD9, 0xE1]);
                Ok(())
            }
            "fsqrt" => {
                self.bytes.extend_from_slice(&[0xD9, 0xFA]);
                Ok(())
            }
            "frndint" => {
                self.bytes.extend_from_slice(&[0xD9, 0xFC]);
                Ok(())
            }
            "f2xm1" => {
                self.bytes.extend_from_slice(&[0xD9, 0xF0]);
                Ok(())
            }
            "fscale" => {
                self.bytes.extend_from_slice(&[0xD9, 0xFD]);
                Ok(())
            }
            "fpatan" => {
                self.bytes.extend_from_slice(&[0xD9, 0xF3]);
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
            "fyl2x" => {
                self.bytes.extend_from_slice(&[0xD9, 0xF1]);
                Ok(())
            }
            "fyl2xp1" => {
                self.bytes.extend_from_slice(&[0xD9, 0xF9]);
                Ok(())
            }
            "fptan" => {
                self.bytes.extend_from_slice(&[0xD9, 0xF2]);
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
            "fxtract" => {
                self.bytes.extend_from_slice(&[0xD9, 0xF4]);
                Ok(())
            }

            // x87 register-register operations
            "fadd" => self.encode_x87_arith_reg(ops, 0xD8, 0xDC, 0xC0),
            "fmul" => self.encode_x87_arith_reg(ops, 0xD8, 0xDC, 0xC8),
            "fsub" => self.encode_x87_arith_reg(ops, 0xD8, 0xDC, 0xE0),
            "fsubr" => self.encode_x87_arith_reg(ops, 0xD8, 0xDC, 0xE8),
            "fdiv" => self.encode_x87_arith_reg(ops, 0xD8, 0xDC, 0xF0),
            "fdivr" => self.encode_x87_arith_reg(ops, 0xD8, 0xDC, 0xF8),

            // x87 exchange
            "fxch" => self.encode_fxch(ops),

            // x87 control word / environment
            "fnclex" => {
                self.bytes.extend_from_slice(&[0xDB, 0xE2]);
                Ok(())
            }
            "fclex" => {
                self.bytes.push(0x9B);
                self.bytes.extend_from_slice(&[0xDB, 0xE2]);
                Ok(())
            }
            "finit" => {
                self.bytes.push(0x9B);
                self.bytes.extend_from_slice(&[0xDB, 0xE3]);
                Ok(())
            }
            "fnstenv" => self.encode_x87_mem(ops, &[0xD9], 6),
            "fstenv" => self.encode_x87_wait_mem(ops, &[0xD9], 6),
            "fldenv" => self.encode_x87_mem(ops, &[0xD9], 4),
            "fnsave" => self.encode_x87_mem(ops, &[0xDD], 6),
            "fsave" => self.encode_x87_wait_mem(ops, &[0xDD], 6),
            "frstor" => self.encode_x87_mem(ops, &[0xDD], 4),
            "fnstsw" => self.encode_fnstsw(ops),
            "fstsw" => self.encode_fstsw(ops),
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
            "ffree" => self.encode_x87_st_i(ops, &[0xDD], 0xC0, "ffree"),
            "fcom" => self.encode_fcom(ops),
            "fcoms" => self.encode_fcom_mem(ops, 0xD8, 2),
            "fcoml" => self.encode_fcom_mem(ops, 0xDC, 2),
            "fcomp" => self.encode_fcomp(ops),
            "fcomps" => self.encode_fcom_mem(ops, 0xD8, 3),
            "fcompl" => self.encode_fcom_mem(ops, 0xDC, 3),
            "fcompp" => {
                self.bytes.extend_from_slice(&[0xDE, 0xD9]);
                Ok(())
            }
            // ffreep %st(i): undocumented AMD/Intel encoding DF /0 (pop without
            // compare; glibc e_powl.S uses it to drop x87 stack entries).
            "ffreep" => {
                let n = match ops.first() {
                    Some(Operand::Register(reg)) => parse_st_num(&reg.name)?,
                    _ => 0,
                };
                self.bytes.extend_from_slice(&[0xDF, 0xC0 + n]);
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

            // SSE MXCSR control register
            "ldmxcsr" => self.encode_sse_mem_only(ops, &[0x0F, 0xAE], 2),
            "stmxcsr" => self.encode_sse_mem_only(ops, &[0x0F, 0xAE], 3),
            // VEX.128.0F.WIG 0F AE /2 /3 (AVX forms; glibc math uses vstmxcsr)
            "vldmxcsr" => self.encode_vex_mem_only(ops, &[0x0F, 0xAE], 2),
            "vstmxcsr" => self.encode_vex_mem_only(ops, &[0x0F, 0xAE], 3),

            // Prefetch instructions (0F 18 /0-3)
            "prefetcht0" => self.encode_sse_mem_only(ops, &[0x0F, 0x18], 1),
            // MOVBE: 0F38 F0 loads (mem -> reg), F1 stores (reg -> mem).
            "movbew" => self.encode_movbe(ops, 2),
            "movbel" => self.encode_movbe(ops, 4),
            "movbeq" => self.encode_movbe(ops, 8),
            "movbe" => {
                let size = ops
                    .iter()
                    .find_map(|o| match o {
                        Operand::Register(r) => Some(infer_reg_size(&r.name)),
                        _ => None,
                    })
                    .unwrap_or(4);
                let size = match size {
                    2 => 2,
                    8 => 8,
                    _ => 4,
                };
                self.encode_movbe(ops, size)
            }
            "prefetcht1" => self.encode_sse_mem_only(ops, &[0x0F, 0x18], 2),
            "prefetcht2" => self.encode_sse_mem_only(ops, &[0x0F, 0x18], 3),
            "prefetchnta" => self.encode_sse_mem_only(ops, &[0x0F, 0x18], 0),
            "prefetchw" => self.encode_sse_mem_only(ops, &[0x0F, 0x0D], 1),

            // RDRAND/RDSEED
            // RDPID (read processor ID from IA32_TSC_AUX): F3 0F C7 /7.
            // In 64-bit mode the operand is always r64 — no REX.W needed
            // (kernel vDSO vgetcpu uses `rdpid %rcx`).
            "rdpid" => match ops.as_slice() {
                [Operand::Register(r)] => {
                    let num = reg_num(&r.name).ok_or("rdpid: bad register")?;
                    self.bytes.push(0xF3);
                    // W=0 even for r64 (vDSO uses `rdpid %rcx`). EGPR → REX2.
                    self.emit_rex_unary(4, &r.name);
                    self.bytes.extend_from_slice(&[0x0F, 0xC7]);
                    self.bytes.push(self.modrm(3, 7, num));
                    Ok(())
                }
                _ => Err("rdpid requires one register operand".to_string()),
            },
            "rdrand" | "rdrandl" | "rdrandq" => self.encode_rdrand(ops, mnemonic, 0xC7, 6),
            "rdseed" | "rdseedl" | "rdseedq" => self.encode_rdrand(ops, mnemonic, 0xC7, 7),

            // ---- Instructions from i686 encoder for cohesion ----

            // SSE ordered compare (comisd/comiss)
            "comisd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x2F]),
            "comiss" => self.encode_sse_op(ops, &[0x0F, 0x2F]),

            // SSE compare with immediate (cmpsd/cmpss/cmppd/cmpps as SSE ops)
            "cmpsd" => self.encode_sse_op_imm8(ops, &[0xF2, 0x0F, 0xC2]),
            "cmpss" => self.encode_sse_op_imm8(ops, &[0xF3, 0x0F, 0xC2]),
            "cmppd" => self.encode_sse_op_imm8(ops, &[0x66, 0x0F, 0xC2]),
            "cmpps" => self.encode_sse_op_imm8(ops, &[0x0F, 0xC2]),

            // x87 additional from i686
            "ftst" => {
                self.bytes.extend_from_slice(&[0xD9, 0xE4]);
                Ok(())
            }
            "fxam" => {
                self.bytes.extend_from_slice(&[0xD9, 0xE5]);
                Ok(())
            }
            "fstl" => self.encode_x87_mem(ops, &[0xDD], 2),

            // x87 reverse memory arithmetic
            "fsubrl" => self.encode_x87_mem(ops, &[0xDC], 5),
            "fdivrl" => self.encode_x87_mem(ops, &[0xDC], 7),
            "fsubrs" => self.encode_x87_mem(ops, &[0xD8], 5),
            "fdivrs" => self.encode_x87_mem(ops, &[0xD8], 7),

            // Data movement: byte-to-word extensions
            "movsbw" => self.encode_movsx(ops, 1, 2),
            "movzbw" => self.encode_movzx(ops, 1, 2),

            // SSE packed integer (missing from x86)
            "pcmpgtd" => self.encode_sse_op(ops, &[0x66, 0x0F, 0x66]),
            "pmulhuw" => self.encode_sse_op(ops, &[0x66, 0x0F, 0xE4]),

            // System instructions
            // rdmsr: the APX immediate form (`rdmsr $imm32, %r64` —
            // VEX/EVEX map 7 F6, GAS 2.47 x86-64-msr_imm.d) routes to the
            // UMSR encoder; the legacy register form is 0F 32.
            "rdmsr" if !ops.is_empty() => self.encode_user_msr(ops, "rdmsr"),
            "rdmsr" => {
                self.bytes.extend_from_slice(&[0x0F, 0x32]);
                Ok(())
            }
            // wrmsrns: write-MSR-no-side-effects, always the immediate form.
            // (Without operands it is the plain instruction of the table.)
            "wrmsrns" if !ops.is_empty() => self.encode_user_msr(ops, "wrmsrns"),
            // USER_MSR: urdmsr/uwrmsr 2-register + immediate spellings.
            "urdmsr" | "uwrmsr" => self.encode_user_msr(ops, mnemonic),
            "wrmsr" => {
                self.bytes.extend_from_slice(&[0x0F, 0x30]);
                Ok(())
            }
            "xgetbv" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xD0]);
                Ok(())
            }
            "xsetbv" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xD1]);
                Ok(())
            }
            "rdpmc" => {
                self.bytes.extend_from_slice(&[0x0F, 0x33]);
                Ok(())
            }
            "swapgs" => {
                self.bytes.extend_from_slice(&[0x0F, 0x01, 0xF8]);
                Ok(())
            }
            "clts" => {
                self.bytes.extend_from_slice(&[0x0F, 0x06]);
                Ok(())
            }
            "lsl" => self.encode_lsl(ops),
            "lar" => self.encode_lar(ops),
            "invlpg" => self.encode_mem_only(ops, &[0x0F, 0x01], 7), // 0F 01 /7
            "invpcid" => self.encode_invpcid(ops),
            "rdgsbase" | "wrgsbase" | "rdfsbase" | "wrfsbase" => {
                self.encode_fsgsbase(ops, mnemonic)
            }
            "fxsave" => self.encode_mem_only(ops, &[0x0F, 0xAE], 0), // 0F AE /0
            "fxrstor" => self.encode_mem_only(ops, &[0x0F, 0xAE], 1), // 0F AE /1
            "fxsaveq" | "fxsave64" => self.encode_fxsaveq(ops),      // REX.W + 0F AE /0
            "fxrstorq" | "fxrstor64" => self.encode_fxrstorq(ops),   // REX.W + 0F AE /1
            // XSAVE family (encodings verified against GNU as 2.47;
            // the /5-vs-/3 xsaves/xrstors note below rides the same probe)
            "xsave" => self.encode_xsave_family(ops, &[0x0F, 0xAE], 4, false),
            "xsave64" => self.encode_xsave_family(ops, &[0x0F, 0xAE], 4, true),
            "xrstor" => self.encode_xsave_family(ops, &[0x0F, 0xAE], 5, false),
            "xrstor64" => self.encode_xsave_family(ops, &[0x0F, 0xAE], 5, true),
            "xsaveopt" => self.encode_xsave_family(ops, &[0x0F, 0xAE], 6, false),
            "xsaveopt64" => self.encode_xsave_family(ops, &[0x0F, 0xAE], 6, true),
            "xsavec" => self.encode_xsave_family(ops, &[0x0F, 0xC7], 4, false),
            "xsavec64" => self.encode_xsave_family(ops, &[0x0F, 0xC7], 4, true),
            // Note: binutils encodes xsaves with ModRM /5 and xrstors with
            // /3 (verified against GNU as 2.47) — byte-identical.
            "xsaves" => self.encode_xsave_family(ops, &[0x0F, 0xC7], 5, false),
            "xsaves64" => self.encode_xsave_family(ops, &[0x0F, 0xC7], 5, true),
            "xrstors" => self.encode_xsave_family(ops, &[0x0F, 0xC7], 3, false),
            "xrstors64" => self.encode_xsave_family(ops, &[0x0F, 0xC7], 3, true),

            // System table instructions
            // Two rows and not one: the pattern and the call do not fit on a
            // line together, and the block rustfmt then makes of the arm is one
            // `check_sdm_isa_crossref.py` does not read.
            "sgdt" | "sidt" | "lgdt" | "lidt" => self.encode_system_table(ops, mnemonic),
            "sgdtq" | "sidtq" | "lgdtq" | "lidtq" => self.encode_system_table(ops, mnemonic),

            _ if mnemonic.starts_with("set") => {
                // Handle setXXb forms (e.g., setcb = setc with byte suffix)
                self.encode_setcc(ops, mnemonic)
            }

            // SSE comparison pseudo-ops: cmpXXps/pd/ss/sd -> cmpps/pd/ss/sd $imm
            _ if self.try_encode_sse_cmp_pseudo(ops, mnemonic)?.is_some() => Ok(()),

            // AVX comparison pseudo-ops: vcmpXXps/pd/ss/sd -> vcmpps/pd/ss/sd $imm
            _ if self.try_encode_avx_cmp_pseudo(ops, mnemonic)?.is_some() => Ok(()),

            _ => Err(format!("unhandled instruction: {} {:?}", mnemonic, ops)),
        }
    }
}

#[cfg(test)]
mod apx_tests {
    use super::*;

    pub(super) fn hex(line: &str) -> String {
        let items = parse_asm(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
        let mut enc = InstructionEncoder::new();
        for it in items {
            if let AsmItem::Instruction(i) = it {
                enc.encode(&i)
                    .unwrap_or_else(|e| panic!("encode `{line}`: {e}"));
            }
        }
        enc.bytes
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub(super) fn fails(line: &str) -> bool {
        let items = match parse_asm(line) {
            Ok(i) => i,
            Err(_) => return true,
        };
        let mut enc = InstructionEncoder::new();
        items.into_iter().any(|it| {
            if let AsmItem::Instruction(i) = it {
                enc.encode(&i).is_err()
            } else {
                false
            }
        })
    }

    /// Exact rejection text (stronger than `fails`): panics if `line`
    /// parses AND encodes, else returns the first error string — from
    /// the parser (decorator diagnostics fire there) or the encoder.
    pub(super) fn fail_msg(line: &str) -> String {
        if let Err(e) = parse_asm(line) {
            return e;
        }
        let items = parse_asm(line).unwrap();
        let mut enc = InstructionEncoder::new();
        for it in items {
            if let AsmItem::Instruction(i) = it {
                if let Err(e) = enc.encode(&i) {
                    return e;
                }
            }
        }
        panic!("expected `{line}` to fail encoding")
    }

    pub(super) fn hex_relocs(line: &str) -> (String, Vec<u32>) {
        let items = parse_asm(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
        let mut enc = InstructionEncoder::new();
        for it in items {
            if let AsmItem::Instruction(i) = it {
                enc.encode(&i)
                    .unwrap_or_else(|e| panic!("encode `{line}`: {e}"));
            }
        }
        let h = enc
            .bytes
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(" ");
        let rels = enc.relocations.iter().map(|r| r.reloc_type).collect();
        (h, rels)
    }

    #[test]
    fn rex2_two_op_egpr() {
        assert_eq!(hex("addq %rax, %r16"), "d5 18 01 c0");
        assert_eq!(hex("addq %r16, %rax"), "d5 48 01 c0");
        assert_eq!(hex("addq %r16, %r17"), "d5 58 01 c1");
        assert_eq!(hex("addq %r24, %rax"), "d5 4c 01 c0");
        assert_eq!(hex("addq (%r16), %rax"), "d5 18 03 00");
        assert_eq!(hex("addq %rax, (%r16)"), "d5 18 01 00");
        assert_eq!(hex("leaq (%rax), %r16"), "d5 48 8d 00");
        assert_eq!(hex("leaq (%r16,%r17,4), %r18"), "d5 78 8d 14 88");
        assert_eq!(hex("pushq %r16"), "d5 10 50");
        assert_eq!(hex("popq %r16"), "d5 10 58");
        assert_eq!(hex("jmp *%r16"), "d5 10 ff e0");
        assert_eq!(hex("call *%r16"), "d5 10 ff d0");
        assert_eq!(hex("incq %r16"), "d5 18 ff c0");
        assert_eq!(hex("addq $1, %r16"), "d5 18 83 c0 01");
    }

    #[test]
    fn rex2_map1_skips_0f() {
        assert_eq!(hex("imulq %r16, %rax"), "d5 98 af c0");
        assert_eq!(hex("cmovzq %rax, %r16"), "d5 c8 44 c0");
        assert_eq!(hex("setzb %r16b"), "d5 90 94 c0");
        assert_eq!(hex("bswapq %r16"), "d5 98 c8");
    }

    #[test]
    fn movq_imm_zero_extends_not_movabs() {
        // Size win vs GAS 2.47, which emits 11-byte REX2-movabs.
        assert_eq!(hex("movq $0xffffffff, %r16"), "d5 10 b8 ff ff ff ff");
        assert_eq!(hex("movl $0xffffffff, %r16d"), "d5 10 b8 ff ff ff ff");
        assert_eq!(hex("movq $0, %r16"), "d5 18 c7 c0 00 00 00 00");
        assert_eq!(hex("movq $-1, %r16"), "d5 18 c7 c0 ff ff ff ff");
    }

    #[test]
    fn r16_is_not_the_accumulator() {
        // Must not emit the 05/A9/90 rax short forms for %r16.
        assert_ne!(hex("addq $0x1000, %r16"), hex("addq $0x1000, %rax"));
        assert_eq!(hex("xchgq %r16, %rax"), "d5 18 90");
    }

    #[test]
    fn force_rex2_and_hints() {
        assert_eq!(hex("{rex2} addq %rax, %rbx"), "d5 08 01 c3");
        assert_eq!(hex("{evex} addq %rax, %rbx"), "62 f4 fc 08 01 c3");
        assert_eq!(hex("{nf} addq %rax, %rbx"), "62 f4 fc 0c 01 c3");
        assert_eq!(hex("{nf}{evex} addq %rax, %rbx"), "62 f4 fc 0c 01 c3");
        assert!(fails("{nf}{rex2} addq %rax, %rbx"));
        assert!(fails("{nf} cmpq %rax, %rbx"));
        assert!(fails("leaq (%rax), %rbx, %r16"));
        assert!(fails("{nf} leaq (%rax), %rbx"));
    }

    #[test]
    fn apx_ndd_alu() {
        assert_eq!(hex("addq %rcx, %rdx, %r16"), "62 f4 fc 10 01 ca");
        assert_eq!(hex("addq %rcx, %rdx, %r17"), "62 f4 f4 10 01 ca");
        assert_eq!(hex("addq %rcx, %rdx, %r8"), "62 f4 bc 18 01 ca");
        assert_eq!(hex("addq %rcx, %rdx, %r24"), "62 f4 bc 10 01 ca");
        assert_eq!(hex("subq %rcx, %rdx, %r16"), "62 f4 fc 10 29 ca");
        assert_eq!(hex("addl %ecx, %edx, %r16d"), "62 f4 7c 10 01 ca");
        assert_eq!(hex("addq %rcx, (%rax), %r16"), "62 f4 fc 10 01 08");
        assert_eq!(hex("addq (%rax), %rcx, %r16"), "62 f4 fc 10 03 08");
        assert_eq!(hex("addq $1, %rax, %r16"), "62 f4 fc 10 83 c0 01");
        assert_eq!(hex("{nf} addq %rcx, %rdx, %r16"), "62 f4 fc 14 01 ca");
        assert_eq!(hex("{evex} addq %r16, %rax"), "62 e4 fc 08 01 c0");
        assert_eq!(hex("{evex} addq %rax, %r16"), "62 fc fc 08 01 c0");
        assert_eq!(hex("{evex} addq %r24, %rax"), "62 64 fc 08 01 c0");
        assert_eq!(hex("{evex} addq %rax, %r24"), "62 dc fc 08 01 c0");
        assert_eq!(hex("{evex} addl %eax, %ebx"), "62 f4 7c 08 01 c3");
        assert_eq!(hex("{evex} addw %ax, %bx"), "62 f4 7d 08 01 c3");
        assert_eq!(hex("{nf} addq $1, %rax"), "62 f4 fc 0c 83 c0 01");
        assert_eq!(hex("{nf} xorq %rax, %rax"), "62 f4 fc 0c 31 c0");
    }

    #[test]
    fn apx_ndd_unary_shift_cmov_imul() {
        assert_eq!(hex("incq %rax, %r16"), "62 f4 fc 10 ff c0");
        assert_eq!(hex("{nf} incq %rax"), "62 f4 fc 0c ff c0");
        assert_eq!(hex("notq %rax, %r16"), "62 f4 fc 10 f7 d0");
        assert_eq!(hex("shlq $1, %rax, %r16"), "62 f4 fc 10 d1 e0");
        assert_eq!(hex("shlq %cl, %rax, %r16"), "62 f4 fc 10 d3 e0");
        assert_eq!(hex("cmovzq %rax, %rbx, %r16"), "62 f4 fc 10 44 d8");
        assert_eq!(hex("imulq %rcx, %rdx, %r16"), "62 f4 fc 10 af d1");
    }

    /// The NDD product with its multiplier in memory (GAS 2.47 bytes).  The
    /// arm was missing: `-O2 -mapxf` could not assemble a multiply whose
    /// multiplier lived in a spill slot.
    #[test]
    fn apx_ndd_imul_takes_a_memory_multiplier() {
        assert_eq!(
            hex("{nf} imulq 192(%rsp), %r15, %rbx"),
            "62 74 e4 1c af bc 24 c0 00 00 00"
        );
        assert_eq!(
            hex("{nf} imulq (%r16,%r17,4), %r18, %r19"),
            "62 ec e0 14 af 14 88"
        );
        assert_eq!(hex("imulq 8(%rdi), %rsi, %rax"), "62 f4 fc 18 af 77 08");
        assert_eq!(
            hex("{nf} imull 4(%rbp), %ecx, %edx"),
            "62 f4 6c 1c af 4d 04"
        );
        assert_eq!(hex("{nf} imulw 4(%rbp), %cx, %dx"), "62 f4 6d 1c af 4d 04");
        assert_eq!(hex("{nf} imulq %rbx, %r16, %r14"), "62 e4 8c 1c af c3");
    }

    #[test]
    fn lock_splices_before_rex2() {
        assert_eq!(hex("lock addq %rax, (%r16)"), "f0 d5 18 01 00");
    }

    #[test]
    fn apx_map4_crc32_adx_movbe() {
        assert_eq!(hex("crc32q %rax, %r16"), "62 e4 fc 08 f1 c0");
        assert_eq!(hex("crc32q %r16, %rax"), "62 fc fc 08 f1 c0");
        assert_eq!(hex("crc32l %eax, %r16d"), "62 e4 7c 08 f1 c0");
        assert_eq!(hex("crc32b %al, %r16d"), "62 e4 7c 08 f0 c0");
        assert_eq!(hex("crc32b %al, %r16"), "62 e4 fc 08 f0 c0");
        assert_eq!(hex("crc32w %ax, %r16d"), "62 e4 7d 08 f1 c0");
        assert_eq!(hex("crc32q (%r16), %rax"), "62 fc fc 08 f1 00");
        assert_eq!(hex("{evex} crc32q %rax, %rbx"), "62 f4 fc 08 f1 d8");
        assert_eq!(hex("adcxq %r16, %rax"), "62 fc fd 08 66 c0");
        assert_eq!(hex("adcxq %rax, %r16"), "62 e4 fd 08 66 c0");
        assert_eq!(hex("adoxq %r16, %rax"), "62 fc fe 08 66 c0");
        assert_eq!(hex("adoxq %rax, %r16"), "62 e4 fe 08 66 c0");
        assert_eq!(hex("adcxl %eax, %r16d"), "62 e4 7d 08 66 c0");
        assert_eq!(hex("movbeq (%r16), %rax"), "62 fc fc 08 60 00");
        assert_eq!(hex("movbeq %rax, (%r16)"), "62 fc fc 08 61 00");
        assert_eq!(hex("movbel (%r16), %eax"), "62 fc 7c 08 60 00");
        assert_eq!(hex("movbew (%r16), %ax"), "62 fc 7d 08 60 00");
        assert_eq!(hex("{evex} adcxq %rax, %rbx"), "62 f4 fd 08 66 d8");
        assert_eq!(hex("{evex} movbeq (%rax), %rbx"), "62 f4 fc 08 60 18");
        assert!(fails("{nf} crc32q %rax, %rbx"));
        assert!(fails("{nf} adcxq %rax, %rbx"));
        assert!(fails("{nf} movbeq (%rax), %rbx"));
        // W follows dest: crc32b into %rax is REX.W, matching GAS 2.47.
        assert_eq!(hex("crc32b %al, %rax"), "f2 48 0f 38 f0 c0");
    }

    #[test]
    fn apx_bmi2_evex() {
        // No EGPR: keep the shorter VEX form.
        assert_eq!(hex("andnq %rcx, %rdx, %rax"), "c4 e2 e8 f2 c1");
        assert_eq!(hex("shlxq %rcx, %rdx, %rax"), "c4 e2 f1 f7 c2");
        assert_eq!(hex("rorxq $1, %rax, %r16"), "62 e3 ff 08 f0 c0 01");
        assert_eq!(hex("{evex} rorxq $1, %rax, %rcx"), "62 f3 ff 08 f0 c8 01");
        // EGPR / {nf} / {evex} → EVEX mmm=2.
        assert_eq!(hex("shlxq %rcx, %rdx, %r16"), "62 e2 f5 08 f7 c2");
        assert_eq!(hex("{evex} shlxq %rcx, %rdx, %rax"), "62 f2 f5 08 f7 c2");
        assert_eq!(hex("{nf} andnq %rcx, %rdx, %rax"), "62 f2 ec 0c f2 c1");
        assert_eq!(hex("{nf} andnq %rcx, %rdx, %r16"), "62 e2 ec 0c f2 c1");
        assert_eq!(hex("{nf} bextrq %rcx, %rdx, %rax"), "62 f2 f4 0c f7 c2");
        assert_eq!(hex("{nf} bzhiq %rcx, %rdx, %rax"), "62 f2 f4 0c f5 c2");
        assert_eq!(hex("{nf} blsmskq %rax, %rcx"), "62 f2 f4 0c f3 d0");
        assert_eq!(hex("{nf} blsiq %rax, %r16"), "62 f2 fc 04 f3 d8");
        assert!(fails("{nf} shlxq %rcx, %rdx, %rax"));
        assert!(fails("{nf} mulxq %rcx, %rdx, %rax"));
        assert!(fails("{nf} rorxq $1, %rax, %rcx"));
        assert!(fails("{nf} pdepq %rcx, %rdx, %rax"));
    }

    #[test]
    fn apx_push2_pushp_jmpabs() {
        assert_eq!(hex("pushw %r16w"), "66 d5 10 50");
        assert_eq!(hex("pushp %rax"), "d5 08 50");
        assert_eq!(hex("pushp %r16"), "d5 18 50");
        assert_eq!(hex("pushp %rsp"), "d5 08 54");
        assert_eq!(hex("popp %rax"), "d5 08 58");
        assert_eq!(hex("push2p %rax, %rcx"), "62 f4 f4 18 ff f0");
        assert_eq!(hex("pop2p %rax, %rcx"), "62 f4 f4 18 8f c0");
        assert_eq!(hex("push2 %rax, %rcx"), "62 f4 74 18 ff f0");
        assert_eq!(hex("push2 %r16, %rax"), "62 fc 7c 18 ff f0");
        assert_eq!(hex("push2 %rax, %r16"), "62 f4 7c 10 ff f0");
        assert_eq!(hex("push2 %r16, %r16"), "62 fc 7c 10 ff f0");
        assert_eq!(hex("pop2 %rax, %rcx"), "62 f4 74 18 8f c0");
        assert_eq!(
            hex("jmpabs $0x123456789abcdef0"),
            "d5 00 a1 f0 de bc 9a 78 56 34 12"
        );
        assert!(fails("push2 %rsp, %rax"));
        assert!(fails("pop2 %rax, %rax"));
        assert!(fails("{nf} push2 %rax, %rcx"));
        assert!(fails("{evex} pushq %rax"));
        // GAS 2.47: PUSH2/POP2 are register-only.
        assert!(fails("push2 (%rax), %rcx"));
        assert!(fails("pop2 %rax, (%rcx)"));
        assert!(fails("push2p (%rax), %rcx"));
    }

    #[test]
    fn apx_ccmp_ctest() {
        assert_eq!(hex("ccmpneq %rax, %rbx"), "62 f4 84 05 39 c3");
        assert_eq!(hex("ccmpne %rax, %rbx"), "62 f4 84 05 39 c3");
        assert_eq!(hex("ccmpneq {dfv=cf} %rax, %rbx"), "62 f4 8c 05 39 c3");
        assert_eq!(
            hex("ccmpneq {dfv=of,sf,zf,cf} %rax, %rbx"),
            "62 f4 fc 05 39 c3"
        );
        assert_eq!(hex("ctestneq %rax, %rbx"), "62 f4 84 05 85 c3");
        assert_eq!(hex("ctesteb $0x80, %al"), "62 f4 04 04 f6 c0 80");
        assert_eq!(hex("ctesteq $0, %rax"), "62 f4 84 04 f7 c0 00 00 00 00");
        assert_eq!(hex("ccmpneq (%r16), %rax"), "62 fc 84 05 3b 00");
        assert_eq!(hex("ccmpneq %rax, (%r16)"), "62 fc 84 05 39 00");
        assert_eq!(hex("ccmpneq $1, (%r16)"), "62 fc 84 05 83 38 01");
        assert_eq!(hex("ctestneb %al, %bl"), "62 f4 04 05 84 c3");
        assert!(fails("ccmpneq {dfv=pf} %rax, %rbx"));
        assert!(fails("ccmpp %rax, %rbx"));
    }

    #[test]
    fn apx_evex_setcc_nf_bitcount_shld() {
        assert_eq!(hex("{evex} setzb %al"), "62 f4 7f 08 44 c0");
        assert_eq!(hex("{evex} setzb %r16b"), "62 fc 7f 08 44 c0");
        assert_eq!(hex("setzb %r16b"), "d5 90 94 c0");
        assert_eq!(hex("{nf} lzcntq %rax, %rcx"), "62 f4 fc 0c f5 c8");
        assert_eq!(hex("{nf} tzcntq %rax, %rcx"), "62 f4 fc 0c f4 c8");
        assert_eq!(hex("{nf} popcntq %rax, %rcx"), "62 f4 fc 0c 88 c8");
        assert_eq!(hex("{nf} shldq $1, %rax, %rcx"), "62 f4 fc 0c 24 c1 01");
        assert_eq!(hex("{nf} shrdq $1, %rax, %rcx"), "62 f4 fc 0c 2c c1 01");
        assert_eq!(hex("{nf} shldq %cl, %rax, %rcx"), "62 f4 fc 0c a5 c1");
        assert_eq!(hex("{nf} imulq %rcx, %rax"), "62 f4 fc 0c af c1");
        assert_eq!(hex("{nf} mulq %rax"), "62 f4 fc 0c f7 e0");
        assert_eq!(hex("{nf} divq %rax"), "62 f4 fc 0c f7 f0");
        assert_eq!(hex("{nf} idivq %rax"), "62 f4 fc 0c f7 f8");
        assert_eq!(hex("negq %rax, %r16"), "62 f4 fc 10 f7 d8");
        assert_eq!(hex("{nf} negq %rax, %r16"), "62 f4 fc 14 f7 d8");
        assert_eq!(hex("addq $1, %rax, %rcx"), "62 f4 f4 18 83 c0 01");
        assert_eq!(hex("imulq $2, %rax, %r16"), "d5 48 6b c0 02");
        assert_eq!(hex("{evex} imulq %rcx, %rax"), "62 f4 fc 08 af c1");
        assert_eq!(hex("{evex} cmovzq %rax, %rbx, %r16"), "62 f4 fc 10 44 d8");
        assert!(fails("{nf} notq %rax"));
        assert!(fails("{nf} notq %rax, %r16"));
        assert!(fails("{nf} cmovzq %rax, %rbx"));
        assert!(fails("{nf} cmovzq %rax, %rbx, %r16"));
        assert!(fails("{evex} cmovzq %rax, %rbx"));
        assert!(fails("{evex} pushq %rax"));
    }

    /// The encoders of these took a general register by its number and the
    /// operand size from a suffix, or from another operand.
    #[test]
    fn a_general_register_is_as_wide_as_the_operation() {
        for statement in [
            "cmovaq (%rsp), %r9w",
            "cmoval (%rdx), %r13",
            "cmovaw %rcx, %r9, %rcx",
            "cfcmovaq %cx, %cx",
            "cvttss2siq %xmm1, %ecx",
            "cvtss2sil %xmm1, %r13",
            "vcvtsi2ssl %rcx, %xmm1, %xmm9",
            "rorxq $3, %ecx, %ecx",
            "shrxl %r9, (%rsp), %rcx",
            "sarxq %r9d, (%rsp), %ecx",
            "vmovd %r13, %xmm17",
            "movabsq 0x1122334455667788, %eax",
            "movabsl %rax, 0x1122334455667788",
            "movabsl $1, %eax",
            "lar %ebp, %r9w",
            "lsl %rbp, %r9d",
        ] {
            assert!(fails(statement), "`{statement}` was assembled");
        }
        assert_eq!(hex("cmovaq (%rsp), %r9"), "4c 0f 47 0c 24");
        assert_eq!(hex("cmovaw %cx, %dx"), "66 0f 47 d1");
        assert_eq!(hex("cvttss2siq %xmm1, %rcx"), "f3 48 0f 2c c9");
        assert_eq!(hex("cvttss2si %xmm1, %ecx"), "f3 0f 2c c9");
        assert_eq!(hex("rorxq $3, %rcx, %rcx"), "c4 e3 fb f0 c9 03");
        assert_eq!(hex("vmovd %xmm17, %ecx"), "62 e1 7d 08 7e c9");
        assert_eq!(
            hex("movabsl 0x1122334455667788, %eax"),
            "a1 88 77 66 55 44 33 22 11"
        );
        assert_eq!(
            hex("movabsw %ax, 0x1122334455667788"),
            "66 a3 88 77 66 55 44 33 22 11"
        );
        assert_eq!(hex("lar %bp, %r9d"), "44 0f 02 cd");
        assert_eq!(hex("lar %ebp, %r9d"), "44 0f 02 cd");
    }

    /// The width of the integer instructions is read off the encoding
    /// too; what it has to leave alone, in 64-bit code (bytes of GNU as
    /// 2.47).
    #[test]
    fn the_integer_width_check_takes_what_gnu_as_takes() {
        // A prefix written as a word sets the size, not the registers.
        assert_eq!(hex("data16 addl %eax, %ebx"), "66 01 c3");
        assert_eq!(hex("data16 push %rax"), "66 50");
        assert_eq!(hex("data16 call *%rax"), "66 ff d0");
        assert_eq!(hex("rex64 movl %eax, %ebx"), "48 89 c3");
        assert_eq!(hex("rex64 cmova %eax, %ebx"), "48 0f 47 d8");
        assert_eq!(hex("rex64 shl %cl, %eax"), "48 d3 e0");
        // The stack is 64 bits wide without a `W`.
        assert_eq!(hex("push %rax"), "50");
        assert_eq!(hex("pop %r9"), "41 59");
        assert_eq!(hex("pushw %cx"), "66 51");
        assert_eq!(hex("callq *%rax"), "ff d0");
        assert_eq!(hex("jmpq *%r9"), "41 ff e1");
        assert_eq!(hex("callw *%ax"), "66 ff d0");
        // A count in `%cl` beside what is shifted.
        assert_eq!(hex("shlq %cl, %rdx"), "48 d3 e2");
        assert_eq!(hex("shrw %cl, %dx"), "66 d3 ea");
        assert_eq!(hex("shrb %cl, %cl"), "d2 e9");
        assert_eq!(hex("shld %cl, %rax, %rbx"), "48 0f a5 c3");
        // `xchg` with the accumulator, with and without REX.
        assert_eq!(hex("xchg %r8, %rax"), "49 90");
        assert_eq!(hex("xchg %ax, %bp"), "66 95");
        assert_eq!(hex("xchg %rax, %rax"), "90");
        assert_eq!(hex("xchg %eax, %eax"), "87 c0");
        // A number that fits 32 bits unsigned goes into the 64-bit
        // register through its lower half.
        assert_eq!(hex("movq $0xffffffff, %rax"), "b8 ff ff ff ff");
        assert_eq!(hex("mov $0x80000000, %r9"), "41 b9 00 00 00 80");
        for statement in [
            "pushq %cx",
            "pushw %rcx",
            "callq *%ecx",
            "callw *%rcx",
            "jmpq *%cx",
            "shlq %cl, %edx",
            "shll %cl",
            "addw $-3, %ecx",
            "movb $0x90, %cx",
            "leal (%rdx), %cx",
            "xchgw %ebp, %eax",
        ] {
            assert!(fails(statement), "`{statement}` was assembled");
        }
    }

    /// `vperm2f128` and `vperm2i128` take their first source from memory
    /// (they were refused there, as a wrong width). Bytes of GNU as 2.47.
    #[test]
    fn a_two_source_permute_reads_a_source_from_memory() {
        assert_eq!(
            hex("vperm2f128 $0x20, (%rdi), %ymm1, %ymm0"),
            "c4 e3 75 06 07 20"
        );
        assert_eq!(
            hex("vperm2f128 $0x90, 0x12(%rbx,%rsi,4), %ymm2, %ymm2"),
            "c4 e3 6d 06 54 b3 12 90"
        );
        assert_eq!(
            hex("vperm2i128 $0x20, (%rdi), %ymm1, %ymm0"),
            "c4 e3 75 46 07 20"
        );
        assert_eq!(
            hex("vperm2i128 $-3, 0x1000, %ymm10, %ymm10"),
            "c4 63 2d 46 14 25 00 10 00 00 fd"
        );
        assert_eq!(
            hex("vperm2f128 $0x90, %ymm3, %ymm2, %ymm2"),
            "c4 e3 6d 06 d3 90"
        );
        for statement in [
            "vperm2f128 $1, (%rdi), %xmm1, %xmm0",
            "vperm2f128 $1, (%rdi), %ymm1, %xmm0",
            "vperm2i128 $1, %xmm2, %ymm1, %ymm0",
        ] {
            assert!(fails(statement), "`{statement}` was assembled");
        }
    }

    /// A number that does not fit the byte is refused under the name of the
    /// statement's instruction (every one said `vmpsadbw`).
    #[test]
    fn an_immediate_out_of_range_names_its_instruction() {
        for (statement, mnemonic) in [
            ("vperm2f128 $0x1234, (%rdi), %ymm1, %ymm0", "vperm2f128"),
            ("vperm2i128 $300, %ymm2, %ymm1, %ymm0", "vperm2i128"),
            ("vpalignr $300, %xmm2, %xmm1, %xmm0", "vpalignr"),
            ("vblendps $300, %xmm2, %xmm1, %xmm0", "vblendps"),
            ("vblendpd $300, %xmm2, %xmm1, %xmm0", "vblendpd"),
            ("vpblendd $300, %xmm2, %xmm1, %xmm0", "vpblendd"),
            ("vpblendw $300, %xmm2, %xmm1, %xmm0", "vpblendw"),
            ("vinsertf128 $300, %xmm2, %ymm1, %ymm0", "vinsertf128"),
            ("vinserti128 $300, %xmm2, %ymm1, %ymm0", "vinserti128"),
            ("vinsertps $300, %xmm2, %xmm1, %xmm0", "vinsertps"),
            ("vroundss $300, %xmm2, %xmm1, %xmm0", "vroundss"),
            ("vroundsd $300, %xmm2, %xmm1, %xmm0", "vroundsd"),
            ("vdpps $300, %xmm2, %xmm1, %xmm0", "vdpps"),
            ("vdppd $300, %xmm2, %xmm1, %xmm0", "vdppd"),
            ("vmpsadbw $300, %xmm2, %xmm1, %xmm0", "vmpsadbw"),
        ] {
            assert_eq!(
                fail_msg(statement),
                format!("operand type mismatch for `{mnemonic}'"),
                "{statement}"
            );
        }
    }

    /// GNU as has no sized spelling of a direct jump, in any code.
    #[test]
    fn a_direct_jump_has_no_sized_spelling() {
        for statement in ["jmpq sym", "jmpw sym", "jmpl sym", "jmpq 1f\n1:"] {
            assert!(fails(statement), "`{statement}` was assembled");
        }
        assert_eq!(hex("jmp sym"), "e9 00 00 00 00");
        assert_eq!(hex("jmpq *sym(%rip)"), "ff 25 00 00 00 00");
        assert_eq!(hex("callq sym"), "e8 00 00 00 00");
    }

    /// `%xmm16` and up are EVEX's, and an address an instruction implies
    /// is written through its register.
    #[test]
    fn what_an_encoding_cannot_address_is_refused() {
        for statement in [
            "vfrczpd %xmm17, %xmm17",
            "vphaddbd %xmm18, %xmm1",
            "xlat 0x1000",
            "xlat sym",
            "outsb 0x1000, (%dx)",
            "outsb sym, %dx",
            "lodsb 0x1000",
            "lodsb sym",
            "lodsl sym, %eax",
            "rmpupdate 0x1000, %rax",
        ] {
            assert!(fails(statement), "`{statement}` was assembled");
        }
        assert_eq!(hex("vfrczpd %xmm7, %xmm1"), "8f e9 78 81 cf");
        assert_eq!(hex("xlat (%rbx)"), "d7");
        assert_eq!(hex("xlat %es:(%rbx)"), "26 d7");
        assert_eq!(hex("outsb %fs:(%rsi), (%dx)"), "64 6e");
        // Any register will do for GNU as, which warns and assembles the
        // instruction; so will the instruction pointer.
        assert_eq!(hex("outsb (%rsi,%rcx), %dx"), "6e");
        assert_eq!(hex("outsb 0x1234(%r9,%r10,2), %dx"), "6e");
        assert_eq!(hex("outsb (,%rax,4), %dx"), "6e");
        assert_eq!(hex("outsb 4(%rax), (%dx)"), "6e");
        // `(%dx)` is the port while no index register has been named,
        // and with nothing beside the register.
        for statement in [
            "outsb (%rsi,%rcx), (%dx)",
            "outsb (,%rsi), (%dx)",
            "outsb (%rsi), 4(%dx)",
            "outsb (%rsi), %es:(%dx)",
            "insb 4(%dx), (%rdi)",
        ] {
            assert!(fails(statement), "`{statement}` was assembled");
        }
        assert_eq!(hex("insb (%dx), 4(%rdi,%rax)"), "6c");
        assert_eq!(hex("xlat (,%rbx)"), "d7");
        assert_eq!(hex("lodsb (%rax,%rbx)"), "ac");
        assert_eq!(hex("lodsb sym(%rip)"), "ac");
        // What the other string instructions address may be a bare
        // displacement.
        assert_eq!(hex("scasb sym"), "ae");
        assert_eq!(hex("stosb %al, sym"), "aa");
        assert_eq!(hex("movsb sym, (%rdi)"), "a4");
        assert_eq!(hex("insb %dx, sym"), "6c");
    }

    /// Bytes and relocations of GNU as 2.47.
    #[test]
    fn apx_shifts_and_rotates_take_memory() {
        assert_eq!(hex("{nf} rol %cl, (%rsp)"), "62 f4 7c 0c d3 04 24");
        assert_eq!(hex("{nf} rol $1, (%rsp)"), "62 f4 7c 0c d1 04 24");
        assert_eq!(hex("{nf} rolw $5, (%rsp), %cx"), "62 f4 75 1c c1 04 24 05");
        assert_eq!(
            hex("{nf} sar %cl, 0x12(%rbx,%rsi,4), %ecx"),
            "62 f4 74 1c d3 7c b3 12"
        );
        assert_eq!(
            hex("{nf} shl $5, 0x1000, %sil"),
            "62 f4 4c 1c c0 24 25 00 10 00 00 05"
        );
        assert_eq!(hex("shl $5, (%rdx), %ecx"), "62 f4 74 18 c1 22 05");
        assert_eq!(hex("rcl $5, (%rdx), %ecx"), "62 f4 74 18 c1 12 05");
        assert_eq!(hex("{evex} rcl $5, (%rdx)"), "62 f4 7c 08 c1 12 05");
        // The immediate behind a RIP-relative address: its byte is between
        // the displacement and the end of the instruction.
        let (bytes, relocations) = hex_relocs("{nf} shlq $0x90, sym(%rip)");
        assert_eq!(bytes, "62 f4 fc 0c c1 25 00 00 00 00 90");
        assert_eq!(relocations, [2]);
        // No flags to leave alone for the rotations through carry.
        assert!(fails("{nf} rcl $1, (%rsp)"));
    }

    /// A shift, a double shift and `inc` take the operand size from the
    /// mnemonic and a register by its number: each of these was assembled
    /// into the instruction on a register of the mnemonic's size.
    #[test]
    fn a_register_of_another_size_than_the_mnemonics_is_refused() {
        for statement in [
            "sarl $1, %r9b",
            "rolb $7, %cx",
            "shl %cl, %ecx, %sil",
            "sal %cl, %r9w, %r13",
            "shrd %cl, %ebp, %r13",
            "shrdl $0x90, %r9, (%rbp)",
            "{nf} shldl $5, %cx, %cx, %cx",
            "incw %cl",
            "incb %cx",
            "incl %r9w",
            "incb (%rbp), %r9d",
            "incw %cl, %cl",
            "{nf} incq (%rbp), %r9d",
            "{nf} rol %cl, %cx, %rcx",
        ] {
            assert!(fails(statement), "`{statement}` was assembled");
        }
        // The count is `%cl` whatever is shifted.
        assert_eq!(hex("sall %cl, %ecx"), "d3 e1");
        assert_eq!(hex("shld %cl, %ebx, %ecx"), "0f a5 d9");
        assert_eq!(hex("shlb %cl"), "d0 e1");
        assert_eq!(hex("incw %cx"), "66 ff c1");
        assert_eq!(hex("in %dx, %al"), "ec");
    }

    /// `movdir64b` and `enqcmd` name their destination by a register that
    /// holds its address: as wide as the address of the source is, which
    /// decides the address-size prefix for both.
    #[test]
    fn a_register_that_names_an_address_is_as_wide_as_the_other_address() {
        for statement in [
            "movdir64b (%rdx), %ecx",
            "movdir64b (%edx), %rcx",
            "movdir64b sym(%rip), %ecx",
            "movdir64b (,%rdx,2), %ecx",
            "enqcmd 8(%rsp), %ecx",
        ] {
            assert!(fails(statement), "`{statement}` was assembled");
        }
        assert_eq!(hex("movdir64b (%ecx), %ecx"), "67 66 0f 38 f8 09");
        assert_eq!(hex("movdir64b (%rdx,%rcx), %rax"), "66 0f 38 f8 04 0a");
        // Under the prefix an address has 32 bits and no sign.
        let (bytes, relocations) = hex_relocs("movdir64b sym, %ecx");
        assert_eq!(bytes, "67 66 0f 38 f8 0c 25 00 00 00 00");
        assert_eq!(relocations, [R_X86_64_32]);
        let (bytes, relocations) = hex_relocs("movdir64b sym, %rcx");
        assert_eq!(bytes, "66 0f 38 f8 0c 25 00 00 00 00");
        assert_eq!(relocations, [R_X86_64_32S]);
    }

    #[test]
    fn apx_imulzu_cfcmov_ndd_shld_rex2_leftovers() {
        // IMULZU: 16-bit ZU (ND=1, vvvv=0). 32/64-bit forms are not encodable.
        assert_eq!(hex("imulzuw $2, %ax, %cx"), "62 f4 7d 18 6b c8 02");
        assert_eq!(hex("imulzu $2, %ax, %cx"), "62 f4 7d 18 6b c8 02");
        assert_eq!(hex("imulzuw $0x100, %ax, %cx"), "62 f4 7d 18 69 c8 00 01");
        assert_eq!(hex("imulzuw $2, %ax"), "62 f4 7d 18 6b c0 02");
        assert_eq!(hex("imulzuw $2, (%rax), %cx"), "62 f4 7d 18 6b 08 02");
        assert_eq!(hex("imulzuw $2, %ax, %r16w"), "62 e4 7d 18 6b c0 02");
        assert_eq!(hex("{nf} imulzuw $2, %ax, %cx"), "62 f4 7d 1c 6b c8 02");
        assert!(fails("imulzuq $2, %rax, %rcx"));
        assert!(fails("imulzul $2, %eax, %ecx"));

        // SETZU: ND=1 zeros the upper bits of the GP dest. `{evex} setcc` stays ND=0.
        assert_eq!(hex("setzuz %al"), "62 f4 7f 18 44 c0");
        assert_eq!(hex("setzue %al"), "62 f4 7f 18 44 c0");
        assert_eq!(hex("setzub %al"), "62 f4 7f 18 42 c0");
        assert_eq!(hex("setzune %al"), "62 f4 7f 18 45 c0");
        assert_eq!(hex("setzua %al"), "62 f4 7f 18 47 c0");
        assert_eq!(hex("setzuz %r16b"), "62 fc 7f 18 44 c0");
        assert!(fails("setzub (%rax)"));

        // CFCMOV: 2-op ND=0 NF=0 (load / reg); store NF=1; 3-op NDD NF=1.
        assert_eq!(hex("cfcmovzq %rax, %rbx"), "62 f4 fc 08 44 d8");
        assert_eq!(hex("cfcmovz %rax, %rbx"), "62 f4 fc 08 44 d8");
        assert_eq!(hex("cfcmovzw %ax, %bx"), "62 f4 7d 08 44 d8");
        assert_eq!(hex("cfcmovzl %eax, %ebx"), "62 f4 7c 08 44 d8");
        assert_eq!(hex("cfcmovzq (%rax), %rbx"), "62 f4 fc 08 44 18");
        assert_eq!(hex("cfcmovzq %rax, (%rbx)"), "62 f4 fc 0c 44 03");
        assert_eq!(hex("cfcmovzq %rax, %rbx, %r16"), "62 f4 fc 14 44 d8");
        assert_eq!(hex("cfcmovneq %rcx, %rdx, %r8"), "62 f4 bc 1c 45 d1");
        assert_eq!(hex("cfcmovaeq %rax, %rbx"), "62 f4 fc 08 43 d8");
        assert_eq!(hex("cfcmovzq %r16, %rax"), "62 fc fc 08 44 c0");
        assert_eq!(hex("cfcmovzq %rax, %r16"), "62 e4 fc 08 44 c0");

        // Four-operand NDD SHLD/SHRD. Imm remaps to 24/2C; CL keeps A5/AD.
        assert_eq!(hex("shldq $1, %rax, %rcx, %r16"), "62 f4 fc 10 24 c1 01");
        assert_eq!(hex("shldq %cl, %rax, %rcx, %r16"), "62 f4 fc 10 a5 c1");
        assert_eq!(
            hex("{nf} shldq $1, %rax, %rcx, %r16"),
            "62 f4 fc 14 24 c1 01"
        );
        assert_eq!(hex("shrdq $1, %rax, %rcx, %r16"), "62 f4 fc 10 2c c1 01");
        assert_eq!(hex("{nf} shrdq %cl, %rax, %rcx, %r16"), "62 f4 fc 14 ad c1");
        assert_eq!(hex("shldq $1, %rax, (%rcx), %r16"), "62 f4 fc 10 24 01 01");
        assert_eq!(hex("shldq $1, %rax, %rcx, %rdx"), "62 f4 ec 18 24 c1 01");
        assert_eq!(hex("shldw $1, %ax, %cx, %r16w"), "62 f4 7d 10 24 c1 01");
        assert_eq!(hex("shldl $1, %eax, %ecx, %r16d"), "62 f4 7c 10 24 c1 01");
        assert_eq!(hex("shldw $1, %ax, %cx"), "66 0f a4 c1 01");

        // Leftover `self.rex` paths now emit REX2 for EGPR.
        assert_eq!(hex("rdpid %r16"), "f3 d5 90 c7 f8");
        assert_eq!(hex("wrfsbase %r16"), "f3 d5 98 ae d0");
        assert_eq!(hex("rdfsbase %r16"), "f3 d5 98 ae c0");
        assert_eq!(hex("rdgsbase %r31"), "f3 d5 99 ae cf");
        assert_eq!(hex("wrfsbase %r16d"), "f3 d5 90 ae d0");
        assert_eq!(hex("sldt %r16"), "d5 90 00 c0");
        assert_eq!(hex("smsw %r16"), "d5 98 01 e0");
        assert_eq!(hex("smsw %rax"), "48 0f 01 e0");
        assert_eq!(hex("lmsw %r16w"), "d5 90 01 f0");
        assert_eq!(hex("fxsaveq (%r16)"), "d5 98 ae 00");
        assert_eq!(hex("fxrstorq (%r16)"), "d5 98 ae 08");
        assert_eq!(hex("movq %r16, %xmm0"), "66 d5 98 6e c0");
        assert_eq!(hex("movq %xmm0, %r16"), "66 d5 98 7e c0");
        assert_eq!(hex("cvtsi2sdq %r16, %xmm0"), "f2 d5 98 2a c0");
        assert_eq!(hex("movq %fs, %r16"), "d5 10 8c e0");
        assert_eq!(hex("movq %r16, %fs"), "d5 10 8e e0");
        assert_eq!(hex("movq %mm0, %r16"), "d5 98 7e c0");
        assert_eq!(hex("mov %cr0, %r16"), "d5 90 20 c0");
        assert!(fails("xsave64 (%r16)"));

        // xadd/cmpxchg register-register, including EGPR.
        assert_eq!(hex("xaddq %rax, %rbx"), "48 0f c1 c3");
        assert_eq!(hex("xaddq %rax, %r16"), "d5 98 c1 c0");
        assert_eq!(hex("cmpxchgq %rax, %r16"), "d5 98 b1 c0");
        assert_eq!(hex("lock xaddq %rax, (%r16)"), "f0 d5 98 c1 00");

        // CCMP 16-bit / byte / X4 index coverage.
        assert_eq!(hex("ccmpnew %ax, %bx"), "62 f4 05 05 39 c3");
        assert_eq!(hex("ccmpnew %ax, %r16w"), "62 fc 05 05 39 c0");
        assert_eq!(hex("ccmpnel %eax, %r16d"), "62 fc 04 05 39 c0");
        assert_eq!(hex("ccmpneb %al, %r16b"), "62 fc 04 05 38 c0");
        assert_eq!(hex("ccmpneq %rax, (%rax,%r16,4)"), "62 f4 80 05 39 04 80");
        assert_eq!(hex("addq %rcx, (%rax,%r16), %r17"), "62 f4 f0 10 01 0c 00");

        // REX2 GOTPCRELX (CODE_4 = 43) vs REX GOTPCRELX (42).
        let (h, rels) = hex_relocs("movq foo@GOTPCREL(%rip), %r16");
        assert_eq!(h, "d5 48 8b 05 00 00 00 00");
        assert_eq!(rels, vec![R_X86_64_CODE_4_GOTPCRELX]);
        let (h, rels) = hex_relocs("movq foo@GOTPCREL(%rip), %rax");
        assert_eq!(h, "48 8b 05 00 00 00 00");
        assert_eq!(rels, vec![R_X86_64_REX_GOTPCRELX]);
        let (h, rels) = hex_relocs("{rex2} movq foo@GOTPCREL(%rip), %rax");
        assert_eq!(h, "d5 08 8b 05 00 00 00 00");
        assert_eq!(rels, vec![R_X86_64_CODE_4_GOTPCRELX]);
        let (h, rels) = hex_relocs("addq foo@GOTPCREL(%rip), %r16");
        assert_eq!(h, "d5 48 03 05 00 00 00 00");
        assert_eq!(rels, vec![R_X86_64_CODE_4_GOTPCRELX]);

        // GAS 2.47: APX EVEX of a *relaxable* legacy ALU is CODE_6 (49).
        let (h, rels) = hex_relocs("{evex} addq foo@GOTPCREL(%rip), %rax");
        assert_eq!(h, "62 f4 fc 08 03 05 00 00 00 00");
        assert_eq!(rels, vec![R_X86_64_CODE_6_GOTPCRELX]);
        let (h, rels) = hex_relocs("{nf} addq foo@GOTPCREL(%rip), %rax");
        assert_eq!(h, "62 f4 fc 0c 03 05 00 00 00 00");
        assert_eq!(rels, vec![R_X86_64_CODE_6_GOTPCRELX]);
        let (h, rels) = hex_relocs("addq foo@GOTPCREL(%rip), %rax, %r16");
        assert_eq!(h, "62 f4 fc 10 03 05 00 00 00 00");
        assert_eq!(rels, vec![R_X86_64_CODE_6_GOTPCRELX]);
        let (h, rels) = hex_relocs("{rex2} addq foo@GOTPCREL(%rip), %rax");
        assert_eq!(h, "d5 08 03 05 00 00 00 00");
        assert_eq!(rels, vec![R_X86_64_CODE_4_GOTPCRELX]);

        // AVX-512 EVEX and APX map-4 BMI/crc32 are not relaxable: type 9.
        let (h, rels) = hex_relocs("vmovdqa64 foo@GOTPCREL(%rip), %zmm0");
        assert_eq!(h, "62 f1 fd 48 6f 05 00 00 00 00");
        assert_eq!(rels, vec![R_X86_64_GOTPCREL]);
        let (h, rels) = hex_relocs("{evex} crc32q foo@GOTPCREL(%rip), %rax");
        assert_eq!(h, "62 f4 fc 08 f1 05 00 00 00 00");
        assert_eq!(rels, vec![R_X86_64_GOTPCREL]);
        let (h, rels) = hex_relocs("{evex} andnq foo@GOTPCREL(%rip), %rax, %rcx");
        assert_eq!(h, "62 f2 fc 08 f2 0d 00 00 00 00");
        assert_eq!(rels, vec![R_X86_64_GOTPCREL]);

        // GOTTPOFF / TLSDESC: REX2 → CODE_4, APX EVEX ALU → CODE_6, else classic.
        let (h, rels) = hex_relocs("movq foo@GOTTPOFF(%rip), %r16");
        assert_eq!(h, "d5 48 8b 05 00 00 00 00");
        assert_eq!(rels, vec![R_X86_64_CODE_4_GOTTPOFF]);
        let (h, rels) = hex_relocs("{evex} addq foo@GOTTPOFF(%rip), %rax");
        assert_eq!(h, "62 f4 fc 08 03 05 00 00 00 00");
        assert_eq!(rels, vec![R_X86_64_CODE_6_GOTTPOFF]);
        let (h, rels) = hex_relocs("leaq foo@TLSDESC(%rip), %rax");
        assert_eq!(h, "48 8d 05 00 00 00 00");
        assert_eq!(rels, vec![R_X86_64_GOTPC32_TLSDESC]);
        let (h, rels) = hex_relocs("{rex2} leaq foo@TLSDESC(%rip), %rax");
        assert_eq!(h, "d5 08 8d 05 00 00 00 00");
        assert_eq!(rels, vec![R_X86_64_CODE_4_GOTPC32_TLSDESC]);

        // GAS 2.47: GOTPCREL without %rip stays un-relaxable type 9, even REX2.
        let (h, rels) = hex_relocs("addq foo@GOTPCREL(%rax), %r16");
        assert_eq!(h, "d5 48 03 80 00 00 00 00");
        assert_eq!(rels, vec![R_X86_64_GOTPCREL]);
    }

    #[test]
    fn gp_id_table() {
        assert_eq!(gp_id("rax"), Some(0));
        assert_eq!(gp_id("r8"), Some(8));
        assert_eq!(gp_id("r16"), Some(16));
        assert_eq!(gp_id("r16d"), Some(16));
        assert_eq!(gp_id("r31b"), Some(31));
        assert!(!is_accum("r16"));
        assert!(is_accum("eax"));
        assert!(is_egpr("r16"));
        assert!(!is_egpr("r15"));
        assert!(!needs_rex_ext("r16"));
        assert!(needs_rex_ext("r24"));
        assert!(is_reg64("r16"));
        assert!(is_reg32("r16d"));
    }
}

#[cfg(test)]
mod encoding_opt_tests {
    use super::apx_tests::{fail_msg, fails, hex, hex_relocs};
    use super::*;

    #[test]
    fn vex2_commutative_integer_source_swap() {
        // High r/m + low vvvv collapses C4 to C5. GAS keeps C4; we take the byte.
        assert_eq!(hex("vpmuludq %xmm8, %xmm1, %xmm0"), "c5 b9 f4 c1");
        assert_eq!(hex("vpmulhuw %xmm8, %xmm1, %xmm0"), "c5 b9 e4 c1");
        assert_eq!(hex("vpsadbw %xmm8, %xmm1, %xmm0"), "c5 b9 f6 c1");
        assert_eq!(hex("vpmaddwd %xmm8, %xmm1, %xmm0"), "c5 b9 f5 c1");
        // Unswapped (low r/m) stays C5 already.
        assert_eq!(hex("vpmuludq %xmm1, %xmm8, %xmm0"), "c5 b9 f4 c1");
    }

    #[test]
    fn ssse3_vex_arms() {
        // SDM PHSUBW/PHSUBD and PSIGNB/W/D list no EVEX form. Reject
        // ZMM/high-register/masked requests instead of inventing opcodes.
        for m in [
            "vphaddw", "vphaddd", "vphsubw", "vphsubd", "vpsignb", "vpsignw", "vpsignd",
        ] {
            for operands in [
                "%zmm1,%zmm2,%zmm3",
                "%xmm16,%xmm2,%xmm3",
                "%xmm1,%xmm2,%xmm3 {%k1}",
            ] {
                assert!(fails(&format!("{m} {operands}")), "{m} {operands}");
            }
        }

        assert_eq!(hex("vphaddsw %xmm1, %xmm2, %xmm3"), "c4 e2 69 03 d9");
        assert_eq!(hex("vphsubw %xmm1, %xmm2, %xmm3"), "c4 e2 69 05 d9");
        assert_eq!(hex("vphsubd %xmm1, %xmm2, %xmm3"), "c4 e2 69 06 d9");
        assert_eq!(hex("vphsubsw %xmm1, %xmm2, %xmm3"), "c4 e2 69 07 d9");
        assert_eq!(hex("vpmulhrsw %xmm1, %xmm2, %xmm3"), "c4 e2 69 0b d9");
        assert_eq!(hex("vpmuldq %xmm1, %xmm2, %xmm3"), "c4 e2 69 28 d9");
        assert_eq!(hex("vphminposuw %xmm1, %xmm0"), "c4 e2 79 41 c1");
        assert!(fails("vphminposuw %ymm1, %ymm0"));
        assert_eq!(hex("vmpsadbw $1, %xmm1, %xmm2, %xmm3"), "c4 e3 69 42 d9 01");
    }

    #[test]
    fn evex_high_vector_regs() {
        assert_eq!(hex("vpaddd %xmm16, %xmm0, %xmm1"), "62 b1 7d 08 fe c8");
        assert_eq!(hex("vandps %xmm16, %xmm0, %xmm1"), "62 b1 7c 08 54 c8");
        assert_eq!(hex("vmovaps %xmm16, %xmm1"), "62 b1 7c 08 28 c8");
        assert_eq!(hex("vaddss %xmm16, %xmm0, %xmm1"), "62 b1 7e 08 58 c8");
        assert_eq!(hex("vpermq $0x44, %zmm1, %zmm2"), "62 f3 fd 48 00 d1 44");
    }

    #[test]
    fn sse_rex_cvtsi_extractps() {
        assert_eq!(hex("extractps $0, %xmm8, %eax"), "66 44 0f 3a 17 c0 00");
        assert_eq!(hex("extractps $0, %xmm0, %r8d"), "66 41 0f 3a 17 c0 00");
        assert_eq!(hex("cvtsi2ss %r8d, %xmm0"), "f3 41 0f 2a c0");
        assert_eq!(hex("cvtsi2ss %r8, %xmm8"), "f3 4d 0f 2a c0");
    }

    #[test]
    fn vex_pshuf_lw_hw() {
        // VEX.128/256.F2/F3.0F.WIG 70 /r ib — byte-exact vs GAS 2.47.
        assert_eq!(hex("vpshuflw $7, %xmm4, %xmm6"), "c5 fb 70 f4 07");
        assert_eq!(hex("vpshuflw $7, (%rax), %xmm6"), "c5 fb 70 30 07");
        assert_eq!(hex("vpshuflw $7, %ymm4, %ymm6"), "c5 ff 70 f4 07");
        assert_eq!(hex("vpshufhw $7, %xmm4, %xmm6"), "c5 fa 70 f4 07");
        assert_eq!(hex("vpshufhw $7, (%rax), %xmm6"), "c5 fa 70 30 07");
        assert_eq!(hex("vpshufhw $7, %ymm4, %ymm6"), "c5 fe 70 f4 07");
        // High registers force VEX3 (VEX2 has no X/B bits).
        assert_eq!(hex("vpshuflw $7, %xmm12, %xmm9"), "c4 41 7b 70 cc 07");
        // vpshufd (66) is unchanged by the pp generalization.
        assert_eq!(hex("vpshufd $7, %xmm4, %xmm6"), "c5 f9 70 f4 07");
    }

    #[test]
    fn vex_mem_source_forms() {
        // Encoding gap sweep: every byte verified against GAS 2.47.
        // Dual-encoded VNNI rows (vpdpbusd/vpdpbusds/vpdpwssd/vpdpwssds)
        // default to the EVEX encoding like GAS on BOTH x86-64 and i686
        // (byte-probed with GAS 2.44 and llvm-mc 23); the {vex} hint forces
        // the VEX row. The INT8 variants (vpdpbssd) have no EVEX form.
        assert_eq!(hex("vpdpbusd (%rax), %xmm1, %xmm2"), "62 f2 75 08 50 10");
        assert_eq!(
            hex("vpdpbusd 0x20(%rax), %ymm1, %ymm2"),
            "62 f2 75 28 50 50 01"
        );
        assert_eq!(hex("{vex} vpdpbusd (%rax), %xmm1, %xmm2"), "c4 e2 71 50 10");
        assert_eq!(hex("vpdpbusds (%rax), %xmm1, %xmm2"), "62 f2 75 08 51 10");
        assert_eq!(
            hex("{vex} vpdpbusds (%rax), %xmm1, %xmm2"),
            "c4 e2 71 51 10"
        );
        assert_eq!(hex("vpdpwssds %xmm2, %xmm1, %xmm0"), "62 f2 75 08 53 c2");
        assert_eq!(hex("{vex} vpdpwssds %xmm2, %xmm1, %xmm0"), "c4 e2 71 53 c2");
        assert_eq!(hex("vpdpbssd %ymm2, %ymm1, %ymm0"), "c4 e2 77 50 c2");
        // Variable-shift count from memory (r/m = count, vvvv = data).
        assert_eq!(hex("vpslld (%rax), %xmm6, %xmm7"), "c5 c9 f2 38");
        assert_eq!(
            hex("vpslld 8(%rdi,%rsi,4), %ymm1, %ymm2"),
            "c5 f5 f2 54 b7 08"
        );
        assert_eq!(hex("vpsrlq (%rax), %xmm0, %xmm1"), "c5 f9 d3 08");
        assert_eq!(hex("vptest (%rdi), %xmm4"), "c4 e2 79 17 27");
        assert_eq!(hex("vptest 16(%rax), %ymm3"), "c4 e2 7d 17 58 10");
        assert_eq!(hex("vpextrq $7, %xmm8, (%rdi)"), "c4 63 f9 16 07 07");
        assert_eq!(hex("vpinsrq $7, (%rax), %xmm8, %xmm9"), "c4 63 b9 22 08 07");
        assert_eq!(hex("vpinsrw $1, (%rax), %xmm1, %xmm2"), "c5 f1 c4 10 01");
        assert_eq!(
            hex("vpclmulqdq $0, (%rax), %xmm1, %xmm2"),
            "c4 e3 71 44 10 00"
        );
        assert_eq!(
            hex("vpclmulqdq $16, 32(%rdi), %xmm3, %xmm4"),
            "c4 e3 61 44 67 20 10"
        );
    }

    #[test]
    fn vex_sha512_register_forms_match_gas_247() {
        // Bytes from GNU as 2.47 (`as` in ~/.cache/lccc/binutils-2.47).
        // VEX.256 0F38 pp=F2 W0: msg1 CC, msg2 CD, rnds2 CB (`C4 E2 6F CB`:
        // mmmmm=00010 is map 0F38 for all three).
        assert_eq!(hex("vsha512msg1 %xmm2, %ymm0"), "c4 e2 7f cc c2");
        assert_eq!(hex("vsha512msg1 %xmm9, %ymm15"), "c4 42 7f cc f9");
        assert_eq!(hex("vsha512msg2 %ymm2, %ymm0"), "c4 e2 7f cd c2");
        assert_eq!(hex("vsha512msg2 %ymm10, %ymm7"), "c4 c2 7f cd fa");
        assert_eq!(hex("vsha512rnds2 %xmm3, %ymm2, %ymm1"), "c4 e2 6f cb cb");
        assert_eq!(hex("vsha512rnds2 %xmm12, %ymm13, %ymm8"), "c4 42 17 cb c4");
    }

    #[test]
    fn vex_sha512_rejects_what_gas_247_rejects() {
        // GAS 2.47 rejects every memory form and every width/count/type
        // mismatch. Each rejection must come with GAS's wording.
        assert_eq!(
            fail_msg("vsha512msg1 (%rax), %ymm0"),
            "operand type mismatch for `vsha512msg1'"
        );
        assert_eq!(
            fail_msg("vsha512msg2 (%rax), %ymm0"),
            "operand type mismatch for `vsha512msg2'"
        );
        assert_eq!(
            fail_msg("vsha512rnds2 (%rax), %ymm1, %ymm0"),
            "operand type mismatch for `vsha512rnds2'"
        );
        assert_eq!(
            fail_msg("vsha512msg1 %ymm1, %ymm0"),
            "operand size mismatch for `vsha512msg1'"
        );
        assert_eq!(
            fail_msg("vsha512msg2 %xmm1, %ymm0"),
            "operand size mismatch for `vsha512msg2'"
        );
        assert_eq!(
            fail_msg("vsha512rnds2 %ymm3, %ymm1, %ymm0"),
            "operand size mismatch for `vsha512rnds2'"
        );
        assert_eq!(
            fail_msg("vsha512msg1 %xmm1, %xmm0"),
            "operand size mismatch for `vsha512msg1'"
        );
        assert_eq!(
            fail_msg("vsha512msg1 %xmm1"),
            "number of operands mismatch for `vsha512msg1'"
        );
        assert_eq!(
            fail_msg("vsha512msg2 %ymm1, %ymm0, %ymm2"),
            "number of operands mismatch for `vsha512msg2'"
        );
        assert_eq!(
            fail_msg("vsha512rnds2 %xmm3, %ymm1"),
            "number of operands mismatch for `vsha512rnds2'"
        );
        assert_eq!(
            fail_msg("vsha512msg1 %rax, %ymm0"),
            "operand type mismatch for `vsha512msg1'"
        );
        assert_eq!(
            fail_msg("vsha512msg2 $1, %ymm0"),
            "operand type mismatch for `vsha512msg2'"
        );
    }

    #[test]
    fn vex_kmov_all_forms() {
        // k<->k / k<->mem (90/91); pp/W per size class — GAS 2.47 oracle.
        assert_eq!(hex("kmovb %k1, %k2"), "c5 f9 90 d1");
        assert_eq!(hex("kmovw %k1, %k2"), "c5 f8 90 d1");
        assert_eq!(hex("kmovd %k1, %k2"), "c4 e1 f9 90 d1");
        assert_eq!(hex("kmovq %k1, %k2"), "c4 e1 f8 90 d1");
        assert_eq!(hex("kmovb %k1, (%rax)"), "c5 f9 91 08");
        assert_eq!(hex("kmovw %k1, (%rax)"), "c5 f8 91 08");
        assert_eq!(hex("kmovd %k1, (%rax)"), "c4 e1 f9 91 08");
        assert_eq!(hex("kmovq %k1, (%rax)"), "c4 e1 f8 91 08");
        assert_eq!(hex("kmovb (%rax), %k2"), "c5 f9 90 10");
        assert_eq!(hex("kmovd (%rax), %k2"), "c4 e1 f9 90 10");
        assert_eq!(hex("kmovq (%rax), %k2"), "c4 e1 f8 90 10");
        // GPR forms with high registers (R/B extension bits).
        assert_eq!(hex("kmovq %r8, %k1"), "c4 c1 fb 92 c8");
        assert_eq!(hex("kmovq %k1, %r15"), "c4 61 fb 93 f9");
        assert_eq!(hex("kmovd %r8d, %k1"), "c4 c1 7b 92 c8");
        assert_eq!(hex("kmovd %k1, %r15d"), "c5 7b 93 f9");
        assert_eq!(hex("kmovw %r8d, %k1"), "c4 c1 78 92 c8");
        assert_eq!(hex("kmovb %k1, %r15d"), "c5 79 93 f9");
        assert!(fails("kmovb %k1"));
        assert!(fails("kmovb %k1, %xmm2"));
    }

    #[test]
    fn vex_kopmask() {
        // NDS logic: VEX.L=1 is mandatory (L=0 decodes as `(bad)`).
        assert_eq!(hex("kaddb %k1, %k2, %k0"), "c5 ed 4a c1");
        assert_eq!(hex("kaddw %k1, %k2, %k0"), "c5 ec 4a c1");
        assert_eq!(hex("kaddd %k1, %k2, %k0"), "c4 e1 ed 4a c1");
        assert_eq!(hex("kaddq %k1, %k2, %k0"), "c4 e1 ec 4a c1");
        assert_eq!(hex("kandb %k1, %k2, %k0"), "c5 ed 41 c1");
        assert_eq!(hex("kandnb %k1, %k2, %k0"), "c5 ed 42 c1");
        assert_eq!(hex("korb %k1, %k2, %k0"), "c5 ed 45 c1");
        assert_eq!(hex("kxnorb %k1, %k2, %k0"), "c5 ed 46 c1");
        assert_eq!(hex("kxorb %k1, %k2, %k0"), "c5 ed 47 c1");
        assert_eq!(hex("kxorq %k1, %k2, %k0"), "c4 e1 ec 47 c1");
        assert_eq!(hex("kunpckbw %k1, %k2, %k0"), "c5 ed 4b c1");
        assert_eq!(hex("kunpckwd %k1, %k2, %k0"), "c5 ec 4b c1");
        assert_eq!(hex("kunpckdq %k1, %k2, %k0"), "c4 e1 ec 4b c1");
        // 2-op: L=0, vvvv unused.
        assert_eq!(hex("knotb %k1, %k2"), "c5 f9 44 d1");
        assert_eq!(hex("knotq %k1, %k2"), "c4 e1 f8 44 d1");
        assert_eq!(hex("kortestb %k1, %k2"), "c5 f9 98 d1");
        assert_eq!(hex("kortestw %k1, %k2"), "c5 f8 98 d1");
        assert_eq!(hex("ktestb %k1, %k2"), "c5 f9 99 d1");
        assert_eq!(hex("ktestd %k1, %k2"), "c4 e1 f9 99 d1");
        // Shifts: 0F3A map (VEX3-only), pp=66, W=b:W0 w:W1 d:W0 q:W1.
        assert_eq!(hex("kshiftlb $3, %k6, %k5"), "c4 e3 79 32 ee 03");
        assert_eq!(hex("kshiftrb $3, %k6, %k5"), "c4 e3 79 30 ee 03");
        assert_eq!(hex("kshiftlw $3, %k6, %k5"), "c4 e3 f9 32 ee 03");
        assert_eq!(hex("kshiftrw $3, %k6, %k5"), "c4 e3 f9 30 ee 03");
        assert_eq!(hex("kshiftld $3, %k6, %k5"), "c4 e3 79 33 ee 03");
        assert_eq!(hex("kshiftrd $3, %k6, %k5"), "c4 e3 79 31 ee 03");
        assert_eq!(hex("kshiftlq $3, %k6, %k5"), "c4 e3 f9 33 ee 03");
        assert_eq!(hex("kshiftrq $3, %k6, %k5"), "c4 e3 f9 31 ee 03");
        assert!(fails("kaddb %k1, %k2"));
        assert!(fails("kaddb %eax, %k2, %k0"));
        assert!(fails("knotb %k1, %xmm2"));
    }

    #[test]
    fn legacy_movbe_adx_suffixless() {
        // Legacy mem<->reg, all sizes — GAS 2.47 oracle.
        assert_eq!(hex("movbew (%rax), %cx"), "66 0f 38 f0 08");
        assert_eq!(hex("movbew %cx, (%rax)"), "66 0f 38 f1 08");
        assert_eq!(hex("movbel (%rax), %ecx"), "0f 38 f0 08");
        assert_eq!(hex("movbel %ecx, (%rax)"), "0f 38 f1 08");
        assert_eq!(hex("movbeq (%rax), %rcx"), "48 0f 38 f0 08");
        assert_eq!(hex("movbeq %rcx, (%rax)"), "48 0f 38 f1 08");
        // Suffixless size inference from the register operand.
        assert_eq!(hex("movbe (%rax), %ecx"), "0f 38 f0 08");
        assert_eq!(hex("movbe %r8, (%rdi)"), "4c 0f 38 f1 07");
        assert_eq!(hex("movbe (%rax), %cx"), "66 0f 38 f0 08");
        // reg-reg exists only as APX EVEX (GAS emits it unconditionally).
        assert_eq!(hex("movbe %ax, %bx"), "62 f4 7d 08 60 d8");
        assert_eq!(hex("movbe %eax, %ebx"), "62 f4 7c 08 60 d8");
        assert_eq!(hex("movbe %rax, %rbx"), "62 f4 fc 08 60 d8");
        assert_eq!(hex("movbe %r8w, %r9w"), "62 54 7d 08 60 c8");
        // Suffixless ADX inference (no 16/8-bit forms — GAS rejects those).
        assert_eq!(hex("adcx %edx, %ecx"), "66 0f 38 f6 ca");
        assert_eq!(hex("adcx %rdx, %rcx"), "66 48 0f 38 f6 ca");
        assert_eq!(hex("adcx (%rax), %r8"), "66 4c 0f 38 f6 00");
        assert_eq!(hex("adox %edx, %ecx"), "f3 0f 38 f6 ca");
        assert_eq!(hex("adox (%rax), %rcx"), "f3 48 0f 38 f6 08");
        assert!(fails("adcx %ax, %bx"));
        assert!(fails("adox %al, %bl"));
        assert!(fails("movbe $1, %eax"));
        assert!(fails("movbe (%rax), %xmm0"));
        assert!(fails("movbe (%rax), (%rbx)"));
    }

    #[test]
    fn dot_s_suffix_ignored() {
        // GAS 2.47 accepts `.s` on any instruction mnemonic (case-insensitive).
        assert_eq!(hex("nop.s"), "90");
        assert_eq!(hex("nop.s"), hex("nop"));
        assert_eq!(hex("adcb.s %dl, (%rax)"), hex("adcb %dl, (%rax)"));
        assert_eq!(hex("adcl.s (%rax), %ecx"), "13 08");
        assert_eq!(hex("vpcmpeqb.s %xmm1, %xmm2, %xmm3"), "c5 e9 74 d9");
        assert_eq!(hex("ADDQ.S %rax, (%rbx)"), hex("addq %rax, (%rbx)"));
        // ... except on standalone prefixes, which GAS rejects.
        assert!(fails("lock.s addl %eax, %ebx"));
    }

    #[test]
    fn evex_fma_addsub_subadd() {
        // EVEX + VEX packed addsub/subadd — GAS 2.47 oracle.
        assert_eq!(
            hex("vfmaddsub132pd %zmm4, %zmm5, %zmm6"),
            "62 f2 d5 48 96 f4"
        );
        assert_eq!(
            hex("vfmaddsub132ps %zmm4, %zmm5, %zmm6"),
            "62 f2 55 48 96 f4"
        );
        assert_eq!(
            hex("vfmaddsub213pd %zmm4, %zmm5, %zmm6"),
            "62 f2 d5 48 a6 f4"
        );
        assert_eq!(
            hex("vfmaddsub231ps %zmm4, %zmm5, %zmm6"),
            "62 f2 55 48 b6 f4"
        );
        assert_eq!(
            hex("vfmsubadd132pd %zmm4, %zmm5, %zmm6"),
            "62 f2 d5 48 97 f4"
        );
        assert_eq!(
            hex("vfmsubadd213ps %zmm4, %zmm5, %zmm6"),
            "62 f2 55 48 a7 f4"
        );
        assert_eq!(
            hex("vfmsubadd231pd %zmm4, %zmm5, %zmm6"),
            "62 f2 d5 48 b7 f4"
        );
        assert_eq!(hex("vfmaddsub132pd %ymm4, %ymm5, %ymm6"), "c4 e2 d5 96 f4");
        assert_eq!(hex("vfmsubadd231ps %xmm4, %xmm5, %xmm6"), "c4 e2 51 b7 f4");
    }

    #[test]
    fn vex_pmovzx_sx_qword() {
        // The missing *bq/*wq quadword-dest VEX forms — GAS 2.47 oracle.
        assert_eq!(hex("vpmovzxbq %xmm4, %xmm6"), "c4 e2 79 32 f4");
        assert_eq!(hex("vpmovzxbq (%rax), %xmm6"), "c4 e2 79 32 30");
        assert_eq!(hex("vpmovzxbq %xmm4, %ymm6"), "c4 e2 7d 32 f4");
        assert_eq!(hex("vpmovzxwq %xmm4, %xmm6"), "c4 e2 79 34 f4");
        assert_eq!(hex("vpmovzxwq %xmm4, %ymm6"), "c4 e2 7d 34 f4");
        assert_eq!(hex("vpmovsxbq %xmm4, %xmm6"), "c4 e2 79 22 f4");
        assert_eq!(hex("vpmovsxbq (%rax), %xmm6"), "c4 e2 79 22 30");
        assert_eq!(hex("vpmovsxbq %xmm4, %ymm6"), "c4 e2 7d 22 f4");
        assert_eq!(hex("vpmovsxwq %xmm4, %xmm6"), "c4 e2 79 24 f4");
        assert_eq!(hex("vpmovsxwq %xmm4, %ymm6"), "c4 e2 7d 24 f4");
    }

    #[test]
    fn vex_gfni() {
        // VEX GFNI (affine forms are W1) — GAS 2.47 oracle.
        assert_eq!(hex("vgf2p8mulb %xmm1, %xmm2, %xmm3"), "c4 e2 69 cf d9");
        assert_eq!(hex("vgf2p8mulb (%rax), %xmm2, %xmm3"), "c4 e2 69 cf 18");
        assert_eq!(hex("vgf2p8mulb %ymm1, %ymm2, %ymm3"), "c4 e2 6d cf d9");
        assert_eq!(
            hex("vgf2p8affineqb $0xab, %xmm4, %xmm5, %xmm6"),
            "c4 e3 d1 ce f4 ab"
        );
        assert_eq!(
            hex("vgf2p8affineqb $0xab, (%rax), %xmm5, %xmm6"),
            "c4 e3 d1 ce 30 ab"
        );
        assert_eq!(
            hex("vgf2p8affineqb $0xab, %ymm4, %ymm5, %ymm6"),
            "c4 e3 d5 ce f4 ab"
        );
        assert_eq!(
            hex("vgf2p8affineinvqb $0xab, %xmm4, %xmm5, %xmm6"),
            "c4 e3 d1 cf f4 ab"
        );
        assert_eq!(
            hex("vgf2p8affineinvqb $0xab, (%rax), %xmm5, %xmm6"),
            "c4 e3 d1 cf 30 ab"
        );
        assert_eq!(
            hex("vgf2p8affineinvqb $0xab, %ymm4, %ymm5, %ymm6"),
            "c4 e3 d5 cf f4 ab"
        );
    }

    #[test]
    fn evex_cvt_usi() {
        // EVEX scalar unsigned converts are AVX512F-only: GAS 2.47 emits
        // EVEX unadorned (vvvv=1, LIG, no mask/broadcast/SAE).
        assert_eq!(hex("vcvtsd2usi %xmm0, %eax"), "62 f1 7f 08 79 c0");
        assert_eq!(hex("vcvtsd2usi %xmm0, %rax"), "62 f1 ff 08 79 c0");
        assert_eq!(hex("vcvtss2usi (%rax), %eax"), "62 f1 7e 08 79 00");
        assert_eq!(hex("vcvttsd2usi %xmm0, %rax"), "62 f1 ff 08 78 c0");
        assert_eq!(hex("vcvttss2usi (%rax), %rax"), "62 f1 fe 08 78 00");
        assert_eq!(hex("vcvtusi2sdl %eax, %xmm1, %xmm2"), "62 f1 77 08 7b d0");
        assert_eq!(hex("vcvtusi2sdq %rax, %xmm1, %xmm2"), "62 f1 f7 08 7b d0");
        assert_eq!(hex("vcvtusi2ss (%rax), %xmm1, %xmm2"), "62 f1 76 08 7b 10");
    }

    #[test]
    fn prefix_hle_stacking() {
        // HLE prefix pairs canonicalize to F2/F3 F0 regardless of source
        // order; xchg/xrelease-mov-store need no `lock` (GAS 2.47 oracle).
        assert_eq!(hex("lock adcb $1, (%rax)"), "f0 80 10 01");
        assert_eq!(hex("lock xacquire adcb $1, (%rax)"), "f2 f0 80 10 01");
        assert_eq!(hex("xacquire lock adcb $1, (%rax)"), "f2 f0 80 10 01");
        assert_eq!(hex("lock xrelease adcb $1, (%rax)"), "f3 f0 80 10 01");
        assert_eq!(hex("lock xacquire addw $1, (%rax)"), "66 f2 f0 83 00 01");
        assert_eq!(hex("xrelease movb %al, (%rbx)"), "f3 88 03");
        assert_eq!(hex("xacquire xchg %eax, (%rbx)"), "f2 87 03");
        assert_eq!(hex("xrelease xchg %rax, (%rbx)"), "f3 48 87 03");
        // Standalone segment overrides ride ahead of the body (`gs addw`
        // is 65 66, not 66 65).
        assert_eq!(hex("gs addw $1, (%rax)"), "65 66 83 00 01");
        assert_eq!(hex("gs rep movsb"), "65 f3 a4");
    }

    #[test]
    fn evex_vpermil() {
        // EVEX.66.0F3A $imm forms — GAS 2.47 oracle.
        assert_eq!(hex("vpermilpd $0xab, %zmm5, %zmm6"), "62 f3 fd 48 05 f5 ab");
        assert_eq!(
            hex("vpermilpd $0xab, (%rax), %zmm6"),
            "62 f3 fd 48 05 30 ab"
        );
        assert_eq!(
            hex("vpermilpd $0xab, %zmm5, %zmm6{%k7}{z}"),
            "62 f3 fd cf 05 f5 ab"
        );
        assert_eq!(hex("vpermilps $0xab, %zmm5, %zmm6"), "62 f3 7d 48 04 f5 ab");
        assert_eq!(
            hex("vpermilps $0xab, %zmm5, %zmm6{%k7}"),
            "62 f3 7d 4f 04 f5 ab"
        );
    }

    #[test]
    fn evex_vpconflict() {
        // AVX512CD conflict detection — GAS 2.47 oracle.
        assert_eq!(hex("vpconflictd %zmm5, %zmm6"), "62 f2 7d 48 c4 f5");
        assert_eq!(hex("vpconflictd (%rax), %zmm6"), "62 f2 7d 48 c4 30");
        assert_eq!(hex("vpconflictd %zmm5, %zmm6{%k7}{z}"), "62 f2 7d cf c4 f5");
        assert_eq!(hex("vpconflictq %zmm5, %zmm6"), "62 f2 fd 48 c4 f5");
        assert_eq!(hex("vpconflictq (%rax){1to8}, %zmm6"), "62 f2 fd 58 c4 30");
    }

    #[test]
    fn evex_shift_count() {
        // EVEX shifts by xmm/m128 count (ModRM.reg = dst) — GAS 2.47 oracle.
        assert_eq!(hex("vpsllw %xmm4, %zmm5, %zmm6"), "62 f1 55 48 f1 f4");
        assert_eq!(hex("vpsllw (%rax), %zmm5, %zmm6"), "62 f1 55 48 f1 30");
        assert_eq!(hex("vpsllq %xmm4, %zmm5, %zmm6"), "62 f1 d5 48 f3 f4");
        assert_eq!(hex("vpsraq (%rax), %zmm5, %zmm6"), "62 f1 d5 48 e2 30");
        assert_eq!(hex("vpsrlq %xmm4, %zmm5, %zmm6"), "62 f1 d5 48 d3 f4");
        assert_eq!(
            hex("vpsllw %xmm4, %zmm5, %zmm6{%k7}{z}"),
            "62 f1 55 cf f1 f4"
        );
    }

    #[test]
    fn suffixless_bmi_and_amd_system() {
        assert_eq!(hex("blsi %rax, %rcx"), "c4 e2 f0 f3 d8");
        assert_eq!(hex("blsr %eax, %ecx"), "c4 e2 70 f3 c8");
        assert_eq!(hex("blsmsk %rdx, %rax"), "c4 e2 f8 f3 d2");
        assert_eq!(hex("clzero"), "0f 01 fc");
        assert_eq!(hex("rdpru"), "0f 01 fd");
        assert_eq!(hex("mcommit"), "f3 0f 01 fa");
        // The address may be spelled out; `%eax` is the address-size prefix
        // (GAS 2.47: 0f 01 fc and 67 0f 01 fc).
        assert_eq!(hex("clzero %rax"), "0f 01 fc");
        assert_eq!(hex("clzero %eax"), "67 0f 01 fc");
        assert!(fails("clzero %rcx"));
    }

    #[test]
    fn evex_dest_modrm_reg_and_tuple_disp8() {
        // GAS 2.47 (and 2.44 before it): dest lives in ModRM.reg, not
        // hard-wired 0.
        assert_eq!(hex("vpshufd $1, %zmm2, %zmm3"), "62 f1 7d 48 70 da 01");
        assert_eq!(
            hex("vpternlogd $0xaa, %zmm2, %zmm1, %zmm3"),
            "62 f3 75 48 25 da aa"
        );
        assert_eq!(hex("vpbroadcastd %eax, %zmm3"), "62 f2 7d 48 7c d8");
        assert_eq!(
            hex("vinserti32x4 $1, %xmm2, %zmm1, %zmm3"),
            "62 f3 75 48 38 da 01"
        );
        assert_eq!(hex("vpslld $4, %zmm2, %zmm3"), "62 f1 65 48 72 f2 04");
        // Compressed disp8*N: pmovzx Half/Quarter/Eighth.
        assert_eq!(hex("vpmovzxbw 32(%rdi), %zmm1"), "62 f2 7d 48 30 4f 01");
        assert_eq!(hex("vpmovzxbd 16(%rdi), %zmm1"), "62 f2 7d 48 31 4f 01");
        assert_eq!(hex("vpmovzxbq 8(%rdi), %zmm1"), "62 f2 7d 48 32 4f 01");
        assert_eq!(
            hex("vextracti32x4 $1, %zmm1, 16(%rdi)"),
            "62 f3 7d 48 39 4f 01 01"
        );
        assert_eq!(hex("vprold $1, (%rdi), %zmm1"), "62 f1 75 48 72 0f 01");
        // xmm vpxord (EVEX-only mnemonic, dest != 0).
        assert_eq!(hex("vpxord %xmm2, %xmm1, %xmm3"), "62 f1 75 08 ef da");
    }

    #[test]
    fn evex_egpr_base_broadcast_map_key() {
        // S02 red-team regression: the central broadcast-count check read
        // EVEX byte 1 with & 0xF, folding the APX B4 bit (EGPR base,
        // NOT inverted) into the map key — every {1toN} load with an
        // r16-r31 base was rejected as `unsupported broadcast' even
        // though the emitted encoding was correct. Byte 1 low nibble is
        // B4 ++ mmm; the map is exactly & 0x7. Byte-probed against
        // GAS 2.47 (map 0F rows here; 0F38/0F3A rows in the casefile
        // corpus — evex-redteam-s02.casefile).
        assert_eq!(
            hex("vaddps 508(%r16){1to16}, %zmm5, %zmm6"),
            "62 f9 54 58 58 70 7f"
        );
        assert_eq!(
            hex("vaddps (%r16){1to8}, %ymm5, %ymm6"),
            "62 f9 54 38 58 30"
        );
        // EGPR INDEX (X4 in byte 2, outside the pp mask) worked before
        // and must keep working. The index lives in SIB.index = 000 with
        // X4 (byte 2 bit 2, inverted: 0 = +16) selecting r16; the 508
        // displacement compresses to disp8 0x7f (N=4), so the full
        // encoding is 8 bytes: 62 f1 50 58 | 58 74 80 | 7f — modrm 74 is
        // mod=01 (SIB + disp8), SIB 80 = scale 4 / index 000 / base rax.
        // Byte-probed against GAS 2.47, which emits the identical octet.
        assert_eq!(
            hex("vaddps 508(%rax,%r16,4){1to16}, %zmm5, %zmm6"),
            "62 f1 50 58 58 74 80 7f"
        );
    }

    #[test]
    fn evex_sm4_avx10_conformance() {
        // AVX10.2 adds EVEX.128/256/512 rows for VSM4KEY4/VSM4RNDS4
        // (no masking, no broadcast; low-register xmm/ymm spellings keep
        // the shorter VEX.128/256 rows). Byte-probed against GAS 2.47:
        // zmm key = 62 f2 6e 48 da d9, EGPR base sets B4 (bit 3 of
        // byte 1, not inverted), xmm20+ needs R'/V'.
        assert_eq!(hex("vsm4key4 %zmm1, %zmm2, %zmm3"), "62 f2 6e 48 da d9");
        assert_eq!(hex("vsm4rnds4 %zmm1, %zmm2, %zmm3"), "62 f2 6f 48 da d9");
        assert_eq!(hex("vsm4key4 (%r16), %xmm5, %xmm6"), "62 fa 56 08 da 30");
        assert_eq!(hex("vsm4rnds4 %xmm20, %xmm5, %xmm6"), "62 b2 57 08 da f4");
        // VEX preference for low-register spellings (GAS emits VEX there).
        assert_eq!(hex("vsm4key4 %xmm4, %xmm5, %xmm6"), "c4 e2 52 da f4");
        assert_eq!(hex("vsm4rnds4 %ymm4, %ymm5, %ymm6"), "c4 e2 57 da f4");
    }

    #[test]
    fn data16_branch_dead_prefix_64bit() {
        // In 64-bit mode the 0x66 the central splice prepends to a direct
        // near branch is architecturally DEAD (Intel SDM: operand-size
        // prefixes have no effect on near branches in 64-bit mode) — the
        // decoder consumes the FULL 4-byte displacement after 66 e9/e8/
        // 0f 8x regardless. Hardware-verified on a Xeon: a 2-byte rel16
        // field makes the decoder read two bytes past the instruction and
        // jump through whatever follows (SIGSEGV probes in the S03
        // session log). GAS 2.47 emits those truncated rows with
        // R_X86_64_PC16; lccc keeps the normal rel32 row and carries the
        // prefix as a dead byte — the shortest VALID encoding:
        //   data16 jmp  = 66 e9 rel32 + PLT32   (GAS: 66 e9 rel16 + PC16)
        //   data16 jcc  = 66 0f 8x rel32 + PLT32 (GAS: 66 0f 8x rel16 + PC16)
        //   data16 call = 66 e8 rel32 + PLT32   (GAS: 66 e8 rel16 + PC16)
        // Near-local targets relax to `66 eb/7x rel8` (byte-identical to
        // GAS — pinned in prefix-words.casefile, writer level).
        let (h, r) = hex_relocs("data16 jmp foo");
        assert_eq!(h, "66 e9 00 00 00 00");
        assert_eq!(r, vec![R_X86_64_PLT32]);
        let (h, r) = hex_relocs("data16 je foo");
        assert_eq!(h, "66 0f 84 00 00 00 00");
        assert_eq!(r, vec![R_X86_64_PLT32]);
        let (h, r) = hex_relocs("data16 call foo");
        assert_eq!(h, "66 e8 00 00 00 00");
        assert_eq!(r, vec![R_X86_64_PLT32]);
        // Un-prefixed branches must be untouched by the change.
        assert_eq!(hex("jmp foo"), "e9 00 00 00 00");
        assert_eq!(hex("je foo"), "0f 84 00 00 00 00");
        assert_eq!(hex("call foo"), "e8 00 00 00 00");
        // The @PLT spellings stay rejected for GAS accept-set parity
        // ("4-byte relocation cannot be applied to 2-byte field" is
        // GAS's own diagnostic for the combination).
        assert!(fails("data16 jmp foo@PLT"));
        assert!(fails("data16 je foo@PLT"));
        assert!(fails("data16 call foo@PLT"));
    }

    #[test]
    fn evex_vfpclass_packed_scalar_and_bf16() {
        // GAS 2.47 byte probes: packed opcode 66, scalar opcode 67,
        // map=3; W/pp select PS/PD/PH/BF16 or SS/SD/SH. VFPCLASS has no
        // vvvv source (encoded 1111b) and writes a K destination.
        assert_eq!(hex("vfpclassps $123, %xmm1, %k2"), "62 f3 7d 08 66 d1 7b");
        assert_eq!(hex("vfpclasspsy $123, %ymm1, %k2"), "62 f3 7d 28 66 d1 7b");
        assert_eq!(hex("vfpclasspsz $123, %zmm1, %k2"), "62 f3 7d 48 66 d1 7b");
        assert_eq!(hex("vfpclasspsx $123, (%rax), %k2"), "62 f3 7d 08 66 10 7b");
        assert_eq!(hex("vfpclasspdy $123, (%rax), %k2"), "62 f3 fd 28 66 10 7b");
        assert_eq!(hex("vfpclassphz $123, (%rax), %k2"), "62 f3 7c 48 66 10 7b");
        assert_eq!(
            hex("vfpclassbf16x $123, (%rax), %k2"),
            "62 f3 7f 08 66 10 7b"
        );
        assert_eq!(
            hex("vfpclassps $123, (%rax){1to16}, %k2{%k4}"),
            "62 f3 7d 5c 66 10 7b"
        );
        assert_eq!(
            hex("vfpclasspd $123, (%rax){1to8}, %k2"),
            "62 f3 fd 58 66 10 7b"
        );
        assert_eq!(
            hex("vfpclassph $123, (%rax){1to32}, %k2"),
            "62 f3 7c 58 66 10 7b"
        );
        assert_eq!(
            hex("vfpclassbf16 $123, (%rax){1to32}, %k2"),
            "62 f3 7f 58 66 10 7b"
        );
        assert_eq!(hex("vfpclassss $123, %xmm1, %k2"), "62 f3 7d 08 67 d1 7b");
        assert_eq!(hex("vfpclasssd $123, (%rax), %k2"), "62 f3 fd 08 67 10 7b");
        assert_eq!(hex("vfpclasssh $123, %xmm1, %k2"), "62 f3 7c 08 67 d1 7b");
        assert_eq!(hex("vfpclasssh $123, (%rax), %k2"), "62 f3 7c 08 67 10 7b");
        // Imm8 is signed -128..=255; the K-destination mask is merge-only.
        assert_eq!(
            hex("vfpclassps $-1, %xmm1, %k2{%k4}"),
            "62 f3 7d 0c 66 d1 ff"
        );
        assert_eq!(hex("vfpclassps $255, %xmm1, %k2"), "62 f3 7d 08 66 d1 ff");

        assert!(fails("vfpclassps $123, (%rax), %k2")); // unpinned, non-broadcast mem is ambiguous
        assert!(fails("vfpclasspsx $123, %ymm1, %k2"));
        assert!(fails("vfpclasspsz $123, %xmm1, %k2"));
        assert!(fails("vfpclassss $123, %ymm1, %k2"));
        assert!(fails("vfpclassss $123, (%rax){1to4}, %k2"));
        assert!(fails("vfpclasssh $123, (%rax){1to2}, %k2"));
        assert!(fails("vfpclassps $123, %xmm1{%k3}, %k2"));
        assert!(fails("vfpclassps $123, %xmm1, %xmm2"));
        assert!(fails("vfpclassps $256, %xmm1, %k2"));
        assert!(fails("vfpclassps $-129, %xmm1, %k2"));
        assert!(fails("vfpclasspsx $123, (%rax){1to8}, %k2"));
        assert!(fails("vfpclassps $123, %xmm1, %k2{%k4}{z}"));
    }

    #[test]
    fn evex_bf16_lane_broadcast_vnni_int16_and_sm4() {
        // Byte-exact GNU as 2.47 probes for the i686 differential additions;
        // these forms share the x86 encoder and must also stay correct here.
        assert_eq!(hex("vdpbf16ps %xmm1, %xmm2, %xmm3"), "62 f2 6e 08 52 d9");
        assert_eq!(
            hex("vcvtne2ps2bf16 %xmm1, %xmm2, %xmm3"),
            "62 f2 6f 08 72 d9"
        );
        assert_eq!(hex("vbroadcastf32x2 %xmm7, %ymm6"), "62 f2 7d 28 19 f7");
        assert_eq!(
            hex("vinsertf32x4 $0xab, %xmm4, %ymm5, %ymm6{%k7}{z}"),
            "62 f3 55 af 18 f4 ab"
        );
        assert_eq!(
            hex("vextractf32x4 $123, %zmm5, %xmm6{%k7}"),
            "62 f3 7d 4f 19 ee 7b"
        );
        assert_eq!(
            hex("vinsertf32x8 $123, 4064(%rax), %zmm5, %zmm6{%k7}"),
            "62 f3 55 4f 1a 70 7f 7b"
        );
        assert_eq!(hex("vpdpwsud %xmm4, %xmm5, %xmm6"), "c4 e2 52 d2 f4");
        assert_eq!(hex("vpdpwsud %zmm4, %zmm5, %zmm6"), "62 f2 56 48 d2 f4");
        assert_eq!(hex("vsm4key4 %xmm4, %xmm5, %xmm6"), "c4 e2 52 da f4");
        assert_eq!(hex("vsm4rnds4 %xmm4, %xmm5, %xmm6"), "c4 e2 53 da f4");

        assert!(fails("vinsertf32x4 $-1, %xmm1, %ymm2, %ymm3"));
        assert!(fails("vinsertf32x4 $1, %xmm1, %zmm2, %ymm3"));
        assert!(fails("vextractf32x4 $256, %zmm1, %xmm3"));
        assert!(fails("vpdpwsud %xmm1, %ymm2, %ymm3"));
        assert!(fails("vbroadcastf32x2 %xmm1, %xmm2"));
    }

    #[test]
    fn vcvt_pinned_x_y_z_aliases_and_vex_dual_form() {
        // GAS 2.47 x/y aliases pin the source width even when a VEX memory
        // source has only an XMM destination. EVEX narrow memory tuples use
        // that pinned source VL for disp8 scaling.
        assert_eq!(hex("vcvtpd2psx (%rax), %xmm2"), "c5 f9 5a 10");
        assert_eq!(hex("vcvtpd2psy (%rax), %xmm2"), "c5 fd 5a 10");
        assert_eq!(hex("vcvtpd2psx %xmm1, %xmm2"), "c5 f9 5a d1");
        assert_eq!(hex("vcvtpd2psy %ymm1, %xmm2"), "c5 fd 5a d1");
        assert_eq!(hex("vcvtdq2phx (%rax), %xmm2"), "62 f5 7c 08 5b 10");
        assert_eq!(hex("vcvtdq2phy (%rax), %xmm2"), "62 f5 7c 28 5b 10");
        assert_eq!(hex("vcvtpd2phx 2032(%rax), %xmm2"), "62 f5 fd 08 5a 50 7f");
        assert_eq!(hex("vcvtpd2phy 4064(%rax), %xmm2"), "62 f5 fd 28 5a 50 7f");
        assert_eq!(hex("vcvtpd2phz 8128(%rax), %xmm2"), "62 f5 fd 48 5a 50 7f");
        assert_eq!(hex("vcvtpd2phx (%rax){1to2}, %xmm2"), "62 f5 fd 18 5a 10");
        assert_eq!(hex("vcvtpd2phy (%rax){1to4}, %xmm2"), "62 f5 fd 38 5a 10");
        assert_eq!(hex("vcvtpd2phz (%rax){1to8}, %xmm2"), "62 f5 fd 58 5a 10");
        // Exact native names ending in x are not stripped as aliases; the
        // doubled x/y spellings append a separate pin to VCVTPS2PHX.
        assert_eq!(hex("vcvtps2phx %xmm1, %xmm2"), "62 f5 7d 08 1d d1");
        assert_eq!(hex("vcvtps2phxy %ymm1, %xmm2"), "62 f5 7d 28 1d d1");
        assert_eq!(hex("vcvtph2psx %xmm1, %xmm2"), "62 f6 7d 08 13 d1");
        // F16C VEX vcvtps2ph MR encoding with high XMM/YMM registers:
        // VEX.R extends ModRM.reg (src) and VEX.B extends ModRM.rm (dst).
        assert_eq!(hex("vcvtps2ph $4, %xmm9, %xmm0"), "c4 63 79 1d c8 04");
        assert_eq!(hex("vcvtps2ph $4, %xmm0, %xmm9"), "c4 c3 79 1d c1 04");
        assert_eq!(hex("vcvtps2ph $4, %ymm15, %xmm14"), "c4 43 7d 1d fe 04");

        // GAS defaults BF16 to EVEX, while {vex} selects its VEX.0F38 row.
        assert_eq!(hex("vcvtneps2bf16 %ymm1, %xmm2"), "62 f2 7e 28 72 d1");
        assert_eq!(hex("vcvtneps2bf16x (%rax), %xmm2"), "62 f2 7e 08 72 10");
        assert_eq!(hex("vcvtneps2bf16y (%rax), %xmm2"), "62 f2 7e 28 72 10");
        assert_eq!(hex("{vex} vcvtneps2bf16x %xmm1, %xmm2"), "c4 e2 7a 72 d1");
        assert_eq!(hex("{vex} vcvtneps2bf16y (%rax), %xmm2"), "c4 e2 7e 72 10");

        assert!(fails("vcvtpd2ps (%rax), %xmm2"));
        assert!(fails("vcvtpd2psx %ymm1, %xmm2"));
        assert!(fails("vcvtpd2psy %xmm1, %xmm2"));
        assert!(fails("vcvtpd2phz (%rax), %ymm2"));
        assert!(fails("vcvtpd2phx (%rax){1to4}, %xmm2"));
        assert!(fails("vcvtneps2bf16z (%rax), %ymm2"));
        assert!(fails("vcvtph2psxx %xmm1, %xmm2"));
    }

    #[test]
    fn evex_sae_broadcast_and_cmp_cvt() {
        assert_eq!(
            hex("vaddps {rn-sae}, %zmm1, %zmm2, %zmm3"),
            "62 f1 6c 18 58 d9"
        );
        assert_eq!(
            hex("vmaxps {sae}, %zmm1, %zmm2, %zmm3"),
            "62 f1 6c 18 5f d9"
        );
        assert_eq!(
            hex("vaddps (%rdi){1to16}, %zmm1, %zmm2"),
            "62 f1 74 58 58 17"
        );
        assert_eq!(
            hex("vaddps 4(%rdi){1to16}, %zmm1, %zmm2"),
            "62 f1 74 58 58 57 01"
        );
        assert_eq!(
            hex("vpternlogd $0xaa, 4(%rdi){1to16}, %zmm1, %zmm3"),
            "62 f3 75 58 25 5f 01 aa"
        );
        assert_eq!(
            hex("vcmpps $0, {sae}, %zmm1, %zmm2, %k1"),
            "62 f1 6c 18 c2 c9 00"
        );
        assert_eq!(hex("vcvtps2dq {rz-sae}, %zmm1, %zmm2"), "62 f1 7d 78 5b d1");
        // Convert ER can-round rule (GAS 2.47): the 8 rounding converts
        // accept {r*-sae}; truncating and exact-widening converts reject.
        assert_eq!(hex("vcvtdq2ps {rz-sae}, %zmm1, %zmm2"), "62 f1 7c 78 5b d1");
        assert_eq!(hex("vcvtpd2qq {rz-sae}, %zmm1, %zmm2"), "62 f1 fd 78 7b d1");
        assert_eq!(hex("vcvtqq2pd {rz-sae}, %zmm1, %zmm2"), "62 f1 fe 78 e6 d1");
        assert_eq!(hex("vcvtps2qq {rz-sae}, %ymm1, %zmm2"), "62 f1 7d 78 7b d1");
        assert_eq!(hex("vcvtpd2ps {rz-sae}, %zmm1, %ymm2"), "62 f1 fd 78 5a d1");
        assert_eq!(hex("vcvtpd2dq {rz-sae}, %zmm1, %ymm2"), "62 f1 ff 78 e6 d1");
        assert_eq!(hex("vcvtqq2ps {rz-sae}, %zmm1, %ymm2"), "62 f1 fc 78 5b d1");
        assert!(fails("vcvttps2dq {rz-sae}, %zmm1, %zmm2"));
        assert!(fails("vcvttps2qq {rz-sae}, %ymm1, %zmm2"));
        assert!(fails("vcvttpd2dq {rz-sae}, %zmm1, %ymm2"));
        assert!(fails("vcvttpd2qq {rz-sae}, %zmm1, %zmm2"));
        assert!(fails("vcvtps2pd {rz-sae}, %ymm1, %zmm2"));
        assert!(fails("vcvtdq2pd {rz-sae}, %ymm1, %zmm2"));
        assert!(fails("vcvtps2dq {sae}, %zmm1, %zmm2"));
        assert!(fails("vcvtps2dq {rz-sae}, (%rax), %zmm1"));
        // GAS 2.47: EGPR as AVX-512 memory base (P0.B4, P1.!X4).
        assert_eq!(hex("vaddps (%r16), %zmm1, %zmm2"), "62 f9 74 48 58 10");
        assert_eq!(hex("vaddps (%r20), %zmm1, %zmm2"), "62 f9 74 48 58 14 24");
        assert_eq!(
            hex("vaddps (%r16,%r17,4), %zmm1, %zmm2"),
            "62 f9 70 48 58 14 88"
        );
        assert_eq!(hex("vaddps 64(%r16), %zmm1, %zmm2"), "62 f9 74 48 58 50 01");
        // SAE vs ER are not interchangeable (Intel SDM {sae} vs {er}).
        assert!(fails("vaddps {sae}, %zmm1, %zmm2, %zmm3"));
        assert!(fails("vmaxps {rn-sae}, %zmm1, %zmm2, %zmm3"));
        assert!(fails("vpaddd {sae}, %zmm1, %zmm2, %zmm3"));
        assert!(fails("vcmpps $0, {rn-sae}, %zmm1, %zmm2, %k1"));
        // APX NDD ALU-imm memory; {evex} test; FALSE-ACCEPT guards.
        assert_eq!(hex("addq $1, (%rax), %rcx"), "62 f4 f4 18 83 00 01");
        assert_eq!(hex("{evex} addq $1, (%rax)"), "62 f4 fc 08 83 00 01");
        assert_eq!(hex("{evex} testq %rcx, %rax"), "62 f4 84 0a 85 c8");
        assert!(fails("{nf} testq %rax, %rax"));
        assert!(fails("{nf} rclq $1, %rax"));
        assert!(fails("{nf} rcrq $1, %rax"));
        assert!(fails("{nf} bswapq %rax"));
        assert!(fails("{evex} movq %rcx, %rax"));
        assert!(fails("{nf}{rex2} addq %rcx, %rax"));
    }
    /// Scalar-Tuple1 sniff table pins (map, pp, W, opcode) -> N. Packed
    /// neighbors that must NOT match: map-1 pp0/1, the even packed-FMA
    /// opcodes, the odd-but-packed vfmsubadd 97/A7/B7, the VNNI pp-tricks
    /// in map 2, and the packed vmovsldup (pp2 12).
    #[test]
    fn evex_scalar_tuple_n_table() {
        let n = |map: u8, pp: u8, w: u8, op: u8| {
            InstructionEncoder::evex_scalar_tuple_n(map, pp, w, op)
        };
        assert_eq!(n(1, 2, 0, 0x58), Some(4));
        assert_eq!(n(1, 3, 1, 0x58), Some(8));
        assert_eq!(n(1, 2, 0, 0x51), Some(4));
        assert_eq!(n(1, 3, 1, 0x5A), Some(8));
        assert_eq!(n(1, 2, 0, 0xC2), Some(4));
        assert_eq!(n(1, 3, 0, 0x2A), Some(8));
        assert_eq!(n(1, 2, 0, 0x2D), Some(4));
        assert_eq!(n(1, 3, 0, 0x10), Some(8));
        assert_eq!(n(1, 3, 0, 0x12), Some(8));
        assert_eq!(n(1, 2, 0, 0x12), None); // packed vmovsldup
        assert_eq!(n(1, 0, 0, 0x58), None);
        assert_eq!(n(1, 1, 1, 0x58), None);
        assert_eq!(n(2, 1, 0, 0x99), Some(4));
        assert_eq!(n(2, 1, 1, 0x99), Some(8));
        assert_eq!(n(2, 1, 1, 0xBF), Some(8));
        assert_eq!(n(2, 1, 0, 0x2D), Some(4));
        assert_eq!(n(2, 1, 1, 0x43), Some(8));
        assert_eq!(n(2, 1, 0, 0x98), None);
        assert_eq!(n(2, 1, 1, 0xBE), None);
        assert_eq!(n(2, 1, 0, 0x97), None);
        assert_eq!(n(2, 1, 1, 0xA7), None);
        assert_eq!(n(2, 3, 0, 0x50), None);
        assert_eq!(n(2, 2, 0, 0x51), None);
        assert_eq!(n(3, 1, 0, 0x27), Some(4));
        assert_eq!(n(3, 1, 1, 0x27), Some(8));
        assert_eq!(n(3, 1, 0, 0x51), Some(4));
        assert_eq!(n(3, 1, 0, 0x67), Some(4)); // vfpclassss
        assert_eq!(n(3, 1, 1, 0x67), Some(8)); // vfpclasssd
        assert_eq!(n(3, 0, 0, 0x67), Some(2)); // vfpclasssh
        assert_eq!(n(3, 0, 1, 0x67), None); // undefined W=1 neighbor
        assert_eq!(n(3, 1, 0, 0x26), None); // packed vgetmantpd
    }

    /// Scalar Tuple1 disp8-N (GAS 2.47 refs): disp8 covers N*127
    /// (ss: 508, sd: 1016); past-boundary and misaligned displacements
    /// fall back to disp32 exactly like GAS; EVEX.b stays 0 on scalar.
    #[test]
    fn evex_scalar_tuple1() {
        assert_eq!(
            hex("vaddss 508(%rdx), %xmm5, %xmm6{%k7}"),
            "62 f1 56 0f 58 72 7f"
        );
        assert_eq!(
            hex("vaddsd 1016(%rdx), %xmm5, %xmm6{%k7}"),
            "62 f1 d7 0f 58 72 7f"
        );
        assert_eq!(
            hex("vaddss 512(%rdx), %xmm5, %xmm6{%k7}"),
            "62 f1 56 0f 58 b2 00 02 00 00"
        );
        assert_eq!(
            hex("vaddsd 508(%rdx), %xmm5, %xmm6{%k7}"),
            "62 f1 d7 0f 58 b2 fc 01 00 00"
        );
        assert_eq!(hex("vaddss %xmm1, %xmm5, %xmm6{%k7}"), "62 f1 56 0f 58 f1");
        assert_eq!(hex("vaddsd %xmm1, %xmm5, %xmm6{%k7}"), "62 f1 d7 0f 58 f1");
    }

    /// The audit's silent-wrong-code fixes, pinned at the byte level
    /// (GAS 2.47 references from the red-team probe log).
    #[test]
    fn promoted_cvt_and_extract_field_law() {
        // H1: GP destination in ModRM.reg, xmm in r/m — the swapped
        // spelling used to encode `%xmm0,%ecx` silently.
        assert_eq!(hex("{evex} vcvtsd2si %xmm1, %eax"), "62 f1 7f 08 2d c1");
        assert_eq!(hex("{evex} vcvtsd2si %xmm1, %rax"), "62 f1 ff 08 2d c1");
        // The xmm16 r/m rides the EVEX X bit (P0 0xb1), not B.
        assert_eq!(hex("{evex} vcvtsd2si %xmm16, %eax"), "62 b1 7f 08 2d c0");
        assert_eq!(
            hex("{evex} vcvtsd2si 8(%rax), %eax"),
            "62 f1 7f 08 2d 40 01"
        );
        // H2: vpextrw's C5 row has the GP destination in ModRM.reg.
        assert_eq!(
            hex("{evex} vpextrw $1, %xmm1, %eax"),
            "62 f1 7d 08 c5 c1 01"
        );
        assert_eq!(
            hex("{evex} vpextrw $1, %xmm16, %r9d"),
            "62 31 7d 08 c5 c8 01"
        );
        // vcvtsi2s* memory N = 4 << W (m64 sources were mis-scaled by 4).
        assert_eq!(
            hex("{evex} vcvtsi2sdl 508(%r20), %xmm1, %xmm2"),
            "62 f9 77 08 2a 54 24 7f"
        );
        assert_eq!(
            hex("{evex} vcvtsi2sdq 1016(%r20), %xmm1, %xmm2"),
            "62 f9 f7 08 2a 54 24 7f"
        );
        // Suffix/GP-width agreement (GAS text).
        assert_eq!(
            fail_msg("{evex} vcvtsd2sil %xmm16, %rax"),
            "incorrect register `%rax' used with `l' suffix"
        );
    }

    #[test]
    fn apx_unary_two_operand_law() {
        // mul/imul have no two-operand unary form in any mode.
        assert_eq!(
            fail_msg("mul %ecx, %eax"),
            "number of operands mismatch for `mul'"
        );
        assert_eq!(
            fail_msg("{evex} mul %ecx, %eax"),
            "number of operands mismatch for `mul'"
        );
        assert!(fails("imul %ecx, %eax").then_some(0).is_none()); // 2-op imul is the 0F AF family
        // div/idiv: the accumulator, in every mode; vvvv mirrors it.
        assert_eq!(hex("{nf} idiv %ecx, %eax"), "62 f4 7c 0c f7 f9");
        assert_eq!(hex("{nf} div %rcx, %rax"), "62 f4 fc 0c f7 f1");
        assert_eq!(hex("{evex} idiv %ecx, %eax"), "62 f4 7c 08 f7 f9");
        assert!(fails("{nf} idiv %ecx, %edx"));
        assert!(fails("{evex} idiv %r9, %r8"));
        // 16-bit: the 66-ness rides the EVEX pp field, never a legacy 66.
        assert_eq!(hex("{nf} idivw %cx, %ax"), "62 f4 7d 0c f7 f9");
        assert_eq!(hex("{nf} divw %cx"), "62 f4 7d 0c f7 f1");
        assert!(fails("{evex} push %rax"));
    }

    #[test]
    fn shift_suffix_destination_law() {
        // %cl as DESTINATION decides the suffix; a %cl COUNT never does.
        assert_eq!(hex("shl %cl"), "d0 e1");
        assert_eq!(hex("shr $4, %cl"), "c0 e9 04");
        assert_eq!(hex("sar %cl, %cl"), "d2 f9");
        assert_eq!(hex("sal %cl, (%rax)"), "d3 20");
        // The APX NDD 3-op form (count in rm, src in vvvv) — GAS 2.47
        // emits the same bytes without any decorator hint.
        assert_eq!(hex("shl %cl, %ecx, %edx"), "62 f4 6c 18 d3 e1");
    }

    #[test]
    fn symbol_immediate_size_law() {
        // Relocation classes pinned: R_8/R_16/R_32/R_32S by operand size.
        let (bytes, relocs) = hex_relocs("add $sym, %al");
        assert_eq!(bytes, "04 00");
        assert_eq!(relocs, vec![R_X86_64_8]);
        let (bytes, relocs) = hex_relocs("add $sym, %eax");
        assert_eq!(bytes, "05 00 00 00 00");
        assert_eq!(relocs, vec![R_X86_64_32]);
        let (bytes, relocs) = hex_relocs("add $sym, %rax");
        assert_eq!(bytes, "48 05 00 00 00 00");
        assert_eq!(relocs, vec![R_X86_64_32S]);
        let (bytes, relocs) = hex_relocs("add $sym, %bl");
        assert_eq!(bytes, "80 c3 00");
        assert_eq!(relocs, vec![R_X86_64_8]);
    }

    #[test]
    fn decorator_diagnostics() {
        // Cross-operand duplicate detection (per-instruction slots).
        assert_eq!(
            fail_msg("vaddps %zmm0{%k1}, %zmm1, %zmm2{%k1}"),
            "duplicated `{%k1}'"
        );
        assert_eq!(
            fail_msg("vaddps %zmm0{%k1}, %zmm1, %zmm2{%k1}{z}"),
            "duplicated `{%k1}{z}'"
        );
        assert_eq!(
            fail_msg("vaddps %zmm0{z}{z}, %zmm1, %zmm2"),
            "duplicated `{z}'"
        );
        // Case-insensitive masks parse; {%K1} reaches the placement check.
        assert!(fails("vaddps %zmm0{%K1}, %zmm1, %zmm2"));
        // Scalar memory broadcast: tuple-impossible, per-family text.
        assert_eq!(
            fail_msg("vaddss 8(%rax){1to4}, %xmm1, %xmm2"),
            "unsupported broadcast for `vaddss'"
        );
        assert_eq!(
            fail_msg("vmovss 8(%rax){1to4}, %xmm1, %xmm2"),
            "operand type mismatch for `vmovss'"
        );
        // Suffixed {sae} never parses; the standalone spelling does.
        assert!(fails("vaddss %xmm0, %xmm1, %xmm2{sae}"));
        assert!(fails("vmaxss %xmm0, %xmm1, %xmm2{sae}"));
    }
}

#[cfg(test)]
mod evex_egpr_rm_tests {
    use super::apx_tests::{fails, hex};

    /// GPR r/m >= r16 in EVEX mod=3 extends through rex2.B (P0 bit 3,
    /// SET, non-inverted) — never the vector X bit (P0 bit 6, inverted).
    /// The vector bit silently mis-encodes %r21 as %rbp (both probe as
    /// 0x21 vs GAS's 0x69 in P0). Every byte below is GAS 2.47-probed.
    #[test]
    fn evex_gpr_rm_high_uses_rex2_b() {
        assert_eq!(hex("vcvtsi2sdq %r21, %xmm29, %xmm30"), "62 69 97 00 2a f5");
        assert_eq!(hex("vcvtsi2sdq %r29, %xmm29, %xmm30"), "62 49 97 00 2a f5");
        assert_eq!(hex("vextractps $1, %xmm16, %r20d"), "62 eb 7d 08 17 c4 01");
        assert_eq!(hex("vpextrd $1, %xmm20, %r21d"), "62 eb 7d 08 16 e5 01");
        assert_eq!(
            hex("vpinsrq $1, %r22, %xmm3, %xmm4"),
            "62 fb e5 08 22 e6 01"
        );
        assert_eq!(hex("vmovq %r20, %xmm21"), "62 e9 fd 08 6e ec");
        assert_eq!(hex("vpbroadcastq %r31, %zmm5"), "62 da fd 48 7c ef");
        assert_eq!(hex("vcvtsd2si %xmm29, %r21"), "62 81 ff 08 2d ed");
    }

    /// Control: GPR r/m r8-r15 uses only B3 (P0 bit 5, inverted); these
    /// were always correct and must stay byte-identical.
    #[test]
    fn evex_gpr_rm_r8_15_uses_b3_only() {
        assert_eq!(hex("vcvtsi2sdq %r9, %xmm1, %xmm2"), "c4 c1 f3 2a d1");
        assert_eq!(hex("vcvtsi2sd %r13d, %xmm1, %xmm2"), "c4 c1 73 2a d5");
        assert_eq!(hex("vpextrq $1, %xmm3, %r15"), "c4 c3 f9 16 df 01");
    }

    /// vmovddup's memory tuple: xmm = Tuple1 m64 (N=8), ymm/zmm = Full
    /// (N=32/64). GAS 2.47: `vmovddup -1024(%rdx),%xmm30` = disp8 0x80.
    #[test]
    fn evex_vmovddup_tuple_lengths() {
        assert_eq!(hex("vmovddup -1024(%rdx), %xmm30"), "62 61 ff 08 12 72 80");
        assert_eq!(hex("vmovddup -1024(%rdx), %ymm30"), "62 61 ff 28 12 72 e0");
        assert_eq!(
            hex("vmovddup 128(%rdx), %xmm1{%k7}"),
            "62 f1 ff 0f 12 4a 10"
        );
        assert_eq!(
            hex("vmovddup 16(%rdx), %ymm1{%k7}"),
            "62 f1 ff 2f 12 8a 10 00 00 00"
        );
        assert_eq!(hex("vmovddup 64(%rdx), %zmm1"), "62 f1 ff 48 12 4a 01");
    }

    /// {vex}/{vex2}/{vex3} forbid the EVEX encoding (GAS 2.47): dual
    /// mnemonics fall to their VEX rows; EVEX-only shapes are rejected
    /// with GAS's diagnostics.
    #[test]
    fn vex_hint_forces_vex_and_rejects_evex_only() {
        assert_eq!(hex("{vex} vpdpbusd %ymm3, %ymm1, %ymm2"), "c4 e2 75 50 d3");
        assert_eq!(
            hex("{vex} vpmadd52huq %ymm3, %ymm1, %ymm2"),
            "c4 e2 f5 b5 d3"
        );
        assert_eq!(hex("vpdpbusd %ymm3, %ymm1, %ymm2"), "62 f2 75 28 50 d3");
        assert_eq!(hex("vpmadd52huq %ymm3, %ymm1, %ymm2"), "62 f2 f5 28 b5 d3");
        assert!(fails("{vex} vpdpbusd %zmm3, %zmm1, %zmm2"));
        assert!(fails("{vex} vpdpbusd %ymm3, %ymm1, %ymm2{%k7}"));
        assert!(fails("{vex} vpdpbusd %ymm20, %ymm1, %ymm2"));
        assert!(fails("{vex} vpdpbusd 8(%r20), %ymm1, %ymm2"));
        assert!(fails("{vex} vmovdqu8 %ymm1, %ymm2"));
        assert!(fails("{vex} movl %eax, %ebx"));
        assert!(fails("{vex} addl $1, %eax"));
    }

    /// VEX move direction: swap to the mirrored opcode (0F 11 store /
    /// 66-D6) when only that keeps VEX.B clear, reaching 2-byte C5.
    #[test]
    fn vex_move_direction_prefers_c5() {
        assert_eq!(hex("vmovss %xmm15, %xmm6, %xmm2"), "c5 4a 11 fa");
        assert_eq!(hex("vmovss %xmm2, %xmm6, %xmm15"), "c5 4a 10 fa");
        assert_eq!(hex("vmovss %xmm15, %xmm6, %xmm8"), "c4 41 4a 10 c7");
        assert_eq!(hex("vmovsd %xmm15, %xmm6, %xmm2"), "c5 4b 11 fa");
        assert_eq!(hex("vmovq %xmm15, %xmm6"), "c5 79 d6 fe");
        assert_eq!(hex("vmovq %xmm2, %xmm8"), "c5 7a 7e c2");
        assert_eq!(hex("vmovq %xmm6, %xmm15"), "c5 7a 7e fe");
        assert_eq!(hex("vmovq %xmm15, %xmm8"), "c4 41 7a 7e c7");
    }
}

#[cfg(test)]
mod merged_pr629_followup_tests {
    use super::apx_tests::{fail_msg, fails, hex};

    #[test]
    fn vex_selector_chooses_prefix_and_requires_a_real_vex_or_xop_row() {
        // GAS 2.47: only {vex3} forces the extra C4 byte when C5 is legal.
        assert_eq!(hex("vaddps %xmm1, %xmm2, %xmm3"), "c5 e8 58 d9");
        assert_eq!(hex("{vex2} vaddps %xmm1, %xmm2, %xmm3"), "c5 e8 58 d9");
        assert_eq!(hex("{vex3} vaddps %xmm1, %xmm2, %xmm3"), "c4 e1 68 58 d9");
        // 0F38 always needs C4, even with {vex2}.
        assert_eq!(hex("{vex2} vpdpbusd %ymm3,%ymm1,%ymm2"), "c4 e2 75 50 d3");
        assert_eq!(hex("{vex3} vaddps (%eax),%xmm1,%xmm2"), "67 c4 e1 70 58 10");
        // XOP (8F map >= 8) is genuinely permitted by GAS's VEX selector.
        assert_eq!(
            hex("{vex} vpcmov %xmm1,%xmm2,%xmm3,%xmm4"),
            "8f e8 60 a2 e2 10"
        );
        // The VMX instructions with operands, against GNU as 2.47 (`as
        // --64`, objdump): KVM's VMCS accessors and its invalidations.
        for (line, bytes) in [
            ("vmread %rdx, %rcx", "0f 78 d1"),
            ("vmread %rax, (%rdi)", "0f 78 07"),
            ("vmread %r11, %r9", "45 0f 78 d9"),
            ("vmread %rdx, 8(%rsp,%r12,2)", "42 0f 78 54 64 08"),
            ("vmwrite %rsi, %rcx", "0f 79 ce"),
            ("vmwrite %r11, %rcx", "41 0f 79 cb"),
            ("vmwrite (%rdi), %rax", "0f 79 07"),
            ("vmwrite %rsp, %rdi", "0f 79 fc"),
            ("vmwrite 16(%r13), %r10", "45 0f 79 55 10"),
            ("vmptrld (%rdi)", "0f c7 37"),
            ("vmptrld 8(%rsp)", "0f c7 74 24 08"),
            ("vmptrst (%rdi)", "0f c7 3f"),
            ("vmclear (%rdi)", "66 0f c7 37"),
            ("vmclear -8(%rbp,%r9,4)", "66 42 0f c7 74 8d f8"),
            ("vmxon (%rdi)", "f3 0f c7 37"),
            ("vmxon 24(%r8)", "f3 41 0f c7 70 18"),
            ("invept (%rsi), %rdi", "66 0f 38 80 3e"),
            ("invept 8(%rsp), %r9", "66 44 0f 38 80 4c 24 08"),
            ("invvpid (%rsi), %rdi", "66 0f 38 81 3e"),
            ("invvpid (%r10), %r8", "66 45 0f 38 81 02"),
        ] {
            assert_eq!(hex(line), bytes, "{line}");
        }
        for line in [
            "vmread (%rdi), %rax",
            "vmwrite %rax, (%rdi)",
            "vmread $1, %rax",
            "vmptrld %rax",
            "vmclear",
            "invept %rax, %rdi",
            "invvpid (%rsi)",
        ] {
            assert!(fails(line), "{line} has no encoding");
        }
        for name in [
            "vmcall", "vmmcall", "vmlaunch", "vmresume", "vmxoff", "vmfunc",
        ] {
            assert_eq!(
                fail_msg(&format!("{{vex}} {name}")),
                format!("no VEX/XOP encoding for `{name}'")
            );
        }
        assert_eq!(
            fail_msg("{vex} ccmpeq %rcx,%rax"),
            "no VEX/XOP encoding for `ccmpe'"
        );
        assert_eq!(
            fail_msg("{vex} imulzu $2,%ax,%cx"),
            "no VEX/XOP encoding for `imulzu'"
        );
        assert_eq!(
            fail_msg("{nf} {vex} vpaddd %xmm1,%xmm2,%xmm3"),
            "{nf} cannot be combined with {vex}/{vex3}"
        );
        assert_eq!(
            fail_msg("{rex2} {vex3} vaddps %xmm1,%xmm2,%xmm3"),
            "rex2 pseudo prefix cannot be used for `vaddps'"
        );
        assert!(fails("{vex} vpbroadcastb %eax,%xmm1")); // EVEX-only GPR row.
    }

    /// The carry-less multiply aliases against GNU as 2.47: legacy SSE, VEX
    /// at 128 and 256 bits, EVEX at 512 bits and for the upper registers,
    /// register and memory sources. Each is the base instruction's bytes
    /// with the selector as the trailing immediate.
    #[test]
    fn carryless_multiply_aliases_are_the_base_instruction_with_a_selector() {
        for (line, bytes) in [
            ("pclmullqlqdq %xmm1, %xmm2", "66 0f 3a 44 d1 00"),
            ("pclmulhqlqdq %xmm1, %xmm2", "66 0f 3a 44 d1 01"),
            ("pclmullqhqdq %xmm1, %xmm2", "66 0f 3a 44 d1 10"),
            ("pclmulhqhqdq (%rax), %xmm2", "66 0f 3a 44 10 11"),
            ("vpclmullqlqdq %xmm1, %xmm2, %xmm3", "c4 e3 69 44 d9 00"),
            ("vpclmulhqlqdq %xmm1, %xmm2, %xmm3", "c4 e3 69 44 d9 01"),
            ("vpclmullqhqdq %xmm1, %xmm2, %xmm3", "c4 e3 69 44 d9 10"),
            ("vpclmulhqhqdq %xmm1, %xmm2, %xmm3", "c4 e3 69 44 d9 11"),
            ("vpclmullqlqdq %ymm1, %ymm2, %ymm3", "c4 e3 6d 44 d9 00"),
            ("vpclmulhqlqdq (%rdi), %ymm2, %ymm3", "c4 e3 6d 44 1f 01"),
            ("vpclmullqhqdq %zmm1, %zmm2, %zmm3", "62 f3 6d 48 44 d9 10"),
            (
                "vpclmulhqhqdq 64(%rdi), %zmm2, %zmm3",
                "62 f3 6d 48 44 5f 01 11",
            ),
            (
                "vpclmulhqlqdq %xmm17, %xmm18, %xmm19",
                "62 a3 6d 00 44 d9 01",
            ),
            (
                "vpclmullqlqdq %ymm20, %ymm2, %ymm30",
                "62 23 6d 28 44 f4 00",
            ),
        ] {
            assert_eq!(hex(line), bytes, "{line}");
        }
        // The alias and the spelled-out immediate are one encoding.
        assert_eq!(
            hex("vpclmulhqhqdq %zmm1, %zmm2, %zmm3"),
            hex("vpclmulqdq $0x11, %zmm1, %zmm2, %zmm3")
        );
        // An alias takes no immediate of its own, and nothing else is one.
        for line in [
            "pclmullqlqdq $1, %xmm1, %xmm2",
            "vpclmulhqlqdq $0, %xmm1, %xmm2, %xmm3",
            "pclmulxqlqdq %xmm1, %xmm2",
            "vpclmullqlq %xmm1, %xmm2, %xmm3",
        ] {
            assert!(fails(line), "{line}");
        }
    }

    /// GFNI in its EVEX forms against GNU as 2.47 (the kernel's
    /// aria-gfni-avx512-asm_64.S): 512-bit registers, a register above 15,
    /// a memory matrix and a broadcast one. The 128- and 256-bit forms on
    /// the low registers keep their VEX bytes.
    #[test]
    fn gfni_has_its_evex_forms() {
        for (line, bytes) in [
            (
                "vgf2p8affineinvqb $0, %zmm1, %zmm2, %zmm3",
                "62 f3 ed 48 cf d9 00",
            ),
            (
                "vgf2p8affineqb $(0xc5), %zmm1, %zmm2, %zmm3",
                "62 f3 ed 48 ce d9 c5",
            ),
            (
                "vgf2p8affineinvqb $5, (%rax), %zmm2, %zmm3",
                "62 f3 ed 48 cf 18 05",
            ),
            (
                "vgf2p8affineinvqb $5, (%rax){1to8}, %zmm2, %zmm3",
                "62 f3 ed 58 cf 18 05",
            ),
            (
                "vgf2p8affineinvqb $5, %zmm17, %zmm2, %zmm30",
                "62 23 ed 48 cf f1 05",
            ),
            ("vgf2p8mulb %zmm1, %zmm2, %zmm3", "62 f2 6d 48 cf d9"),
            (
                "vgf2p8affineinvqb $5, %ymm1, %ymm2, %ymm3",
                "c4 e3 ed cf d9 05",
            ),
            (
                "vgf2p8affineinvqb $5, %xmm1, %xmm2, %xmm3",
                "c4 e3 e9 cf d9 05",
            ),
            ("gf2p8affineinvqb $5, %xmm1, %xmm2", "66 0f 3a cf d1 05"),
        ] {
            assert_eq!(hex(line), bytes, "{line}");
        }
    }

    #[test]
    fn vex_rejection_stems_normalize_unsigned_conversion_source_widths() {
        for (mnemonic, source, expected_stem) in [
            ("vcvtusi2ss", "%eax", "vcvtusi2ss"),
            ("vcvtusi2ssl", "%eax", "vcvtusi2ss"),
            ("vcvtusi2ssq", "%rax", "vcvtusi2ss"),
            ("vcvtusi2sd", "%eax", "vcvtusi2sd"),
            ("vcvtusi2sdl", "%eax", "vcvtusi2sd"),
            ("vcvtusi2sdq", "%rax", "vcvtusi2sd"),
        ] {
            let source = format!("{{vex}} {mnemonic} {source},%xmm1,%xmm2");
            assert_eq!(
                fail_msg(&source),
                format!("no VEX/XOP encoding for `{expected_stem}'"),
                "{source}"
            );
        }
    }

    #[test]
    fn decorators_inspect_only_the_current_instruction() {
        use super::InstructionEncoder;
        use crate::backend::x86::assembler::parser::{AsmItem, parse_asm};
        let mut encoder = InstructionEncoder::new();
        for line in [
            "vaddps %xmm1,%xmm2,%xmm3",      // C5 VEX prefix
            "vpaddd %zmm1,%zmm2,%zmm3{%k1}", // EVEX masking
        ] {
            let items = parse_asm(line).unwrap();
            for item in items {
                if let AsmItem::Instruction(instr) = item {
                    encoder.encode(&instr).unwrap();
                }
            }
        }
        assert_eq!(
            encoder
                .bytes
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .join(" "),
            format!(
                "{} {}",
                hex("vaddps %xmm1,%xmm2,%xmm3"),
                hex("vpaddd %zmm1,%zmm2,%zmm3{%k1}")
            )
        );
    }

    #[test]
    fn rejected_decorators_rollback_bytes_relocations_and_offset() {
        use super::InstructionEncoder;
        use crate::backend::x86::assembler::parser::{AsmItem, Instruction, parse_asm};
        let parse = |line: &str| -> Instruction {
            parse_asm(line)
                .unwrap()
                .into_iter()
                .find_map(|item| match item {
                    AsmItem::Instruction(instr) => Some(instr),
                    _ => None,
                })
                .unwrap()
        };
        let first = parse("vaddps %xmm1,%xmm2,%xmm3");
        let bad = parse("vmovddup bad(%rax){1to2},%xmm1");
        let last = parse("vmovdqu8 good(%rax),%zmm1");
        let mut candidate = InstructionEncoder::new();
        candidate.encode(&first).unwrap();
        let bytes = candidate.bytes.clone();
        let offset = candidate.offset;
        let relocations = candidate.relocations.len();
        assert!(candidate.encode(&bad).is_err());
        assert_eq!(candidate.bytes, bytes);
        assert_eq!(candidate.offset, offset);
        assert_eq!(candidate.relocations.len(), relocations);
        candidate.encode(&last).unwrap();
        let mut expected = InstructionEncoder::new();
        expected.encode(&first).unwrap();
        expected.encode(&last).unwrap();
        assert_eq!(candidate.bytes, expected.bytes);
        assert_eq!(candidate.offset, expected.offset);
        let reloc = |encoder: &InstructionEncoder| {
            encoder
                .relocations
                .iter()
                .map(|r| (r.symbol.clone(), r.offset, r.reloc_type, r.addend))
                .collect::<Vec<_>>()
        };
        assert_eq!(reloc(&candidate), reloc(&expected));
    }

    #[test]
    fn packed_broadcast_gpr_widths_are_not_interchangeable() {
        // GAS 2.47: b/w/d take r32 (despite broadcasting fewer bits),
        // q takes r64. An 8-bit source would otherwise silently encode
        // another GPR; all four high-byte registers must reject as well.
        for stem in ["vpbroadcastb", "vpbroadcastw", "vpbroadcastd"] {
            assert_eq!(
                fail_msg(&format!("{stem} %ah,%xmm5")),
                format!("operand type mismatch for `{stem}'")
            );
            assert!(fails(&format!("{stem} %al,%xmm5")));
            assert!(fails(&format!("{stem} %ax,%xmm5")));
            assert!(fails(&format!("{stem} %rax,%xmm5")));
        }
        assert_eq!(hex("vpbroadcastb %eax,%xmm5"), "62 f2 7d 08 7a e8");
        assert_eq!(hex("vpbroadcastb %r8d,%xmm5"), "62 d2 7d 08 7a e8");
        assert_eq!(hex("vpbroadcastq %rax,%xmm1"), "62 f2 fd 08 7c c8");
        assert!(fails("vpbroadcastq %eax,%xmm1"));
    }

    #[test]
    fn evex_only_low_register_rows_do_not_fall_through_to_vex() {
        // EVEX-only opcodes were already implemented for zmm, but the
        // low-register xmm/ymm spellings did not reach their EVEX table.
        // Every row's opcode was compared to GAS 2.47 in both modes.
        let forms = [
            ("vpabsq %xmm1,%xmm2", "62 f2 fd 08 1f d1"),
            ("vpandnd %xmm3,%xmm1,%xmm2", "62 f1 75 08 df d3"),
            ("vpandnq %xmm3,%xmm1,%xmm2", "62 f1 f5 08 df d3"),
            ("vpconflictd %xmm1,%xmm2", "62 f2 7d 08 c4 d1"),
            ("vpconflictq %xmm1,%xmm2", "62 f2 fd 08 c4 d1"),
            ("vpmaxsq %xmm3,%xmm1,%xmm2", "62 f2 f5 08 3d d3"),
            ("vpmaxuq %xmm3,%xmm1,%xmm2", "62 f2 f5 08 3f d3"),
            ("vpminsq %xmm3,%xmm1,%xmm2", "62 f2 f5 08 39 d3"),
            ("vpminuq %xmm3,%xmm1,%xmm2", "62 f2 f5 08 3b d3"),
            ("vpmullq %xmm3,%xmm1,%xmm2", "62 f2 f5 08 40 d3"),
            ("vpsraq $1,%xmm1,%xmm2", "62 f1 ed 08 72 e1 01"),
            ("vpsravq %xmm3,%xmm1,%xmm2", "62 f2 f5 08 46 d3"),
        ];
        for (source, bytes) in forms {
            assert_eq!(hex(source), bytes, "{source}");
            assert!(fails(&format!("{{vex}} {source}")), "{source}");
        }
        assert_eq!(
            fail_msg("{vex} vpabsq %xmm1,%xmm2"),
            "no VEX/XOP encoding for `vpabsq'"
        );
        // B4/X4 belong in the emitter, not a post-emission byte patch.
        assert_eq!(hex("vmovdqu8 (%r16),%zmm1"), "62 f9 7f 48 6f 08");
        assert_eq!(hex("vmovdqu8 (%rax,%r17,4),%zmm1"), "62 f1 7b 48 6f 0c 88");
        assert_eq!(
            hex("vmovdqu8 64(%r16,%r17,2),%zmm1"),
            "62 f9 7b 48 6f 4c 48 01"
        );
    }
}

#[cfg(test)]
mod x87_pop_tests {
    use super::apx_tests::{fail_msg, fails, hex};

    #[test]
    fn pop_forms_encode_their_register() {
        // Bare pops default to st(1); an explicit register encodes its
        // own index (GAS 2.47). The old arms ignored operands (DE C1...).
        assert_eq!(hex("faddp"), "de c1");
        assert_eq!(hex("fsubp"), "de e1");
        assert_eq!(hex("fsubrp"), "de e9");
        assert_eq!(hex("fmulp"), "de c9");
        assert_eq!(hex("fdivp"), "de f1");
        assert_eq!(hex("fdivrp"), "de f9");
        assert_eq!(hex("faddp %st(0)"), "de c0");
        assert_eq!(hex("faddp %st(3)"), "de c3");
        assert_eq!(hex("faddp %st(7)"), "de c7");
        assert_eq!(hex("fsubp %st(4)"), "de e4");
        assert_eq!(hex("fsubrp %st(6)"), "de ee");
        assert_eq!(hex("fmulp %st(5)"), "de cd");
        assert_eq!(hex("fdivp %st(2)"), "de f2");
        assert_eq!(hex("fdivrp %st(7)"), "de ff");
        // Two registers: the nonzero one from either side.
        assert_eq!(hex("faddp %st, %st(2)"), "de c2");
        assert_eq!(hex("faddp %st(2), %st"), "de c2");
        assert_eq!(hex("fsubp %st, %st(0)"), "de e0");
        assert_eq!(hex("fdivrp %st, %st(5)"), "de fd");
    }

    #[test]
    fn bare_arith_is_the_popping_form() {
        // Bare `fadd` is `faddp %st, %st(1)` (GAS warns "translating to
        // `faddp'"; bytes are DE C1). D8 C1 would be the non-popping
        // `fadd %st(1), %st`.
        assert_eq!(hex("fadd"), "de c1");
        assert_eq!(hex("fsub"), "de e1");
        assert_eq!(hex("fsubr"), "de e9");
        assert_eq!(hex("fmul"), "de c9");
        assert_eq!(hex("fdiv"), "de f1");
        assert_eq!(hex("fdivr"), "de f9");
    }

    #[test]
    fn dc_two_operand_forms_keep_their_own_base() {
        // `fsub %st, %st(N)` is DC E0+N, NOT the swapped DC E8+N
        // (which is fsubr). Same for the fdiv pair.
        assert_eq!(hex("fadd %st, %st(4)"), "dc c4");
        assert_eq!(hex("fmul %st, %st(4)"), "dc cc");
        assert_eq!(hex("fsub %st, %st(4)"), "dc e4");
        assert_eq!(hex("fsubr %st, %st(4)"), "dc ec");
        assert_eq!(hex("fdiv %st, %st(4)"), "dc f4");
        assert_eq!(hex("fdivr %st, %st(4)"), "dc fc");
        assert_eq!(hex("fsub %st(2)"), "d8 e2");
        assert_eq!(hex("fsubr %st(2)"), "d8 ea");
    }

    #[test]
    fn pop_forms_reject_non_st_operands() {
        assert!(fails("faddp %st(2), %st(3)"));
        assert!(fails("faddp %eax"));
        assert!(fails("faddp %st(8)"));
        assert_eq!(
            fail_msg("faddp %st(2), %st(3)"),
            "x87 pop arith: one operand must be st(0)"
        );
        // Reversed pairs only survive for faddp/fmulp (commutative);
        // GAS rejects the rest as a type mismatch.
        assert_eq!(
            fail_msg("fsubp %st(5), %st"),
            "operand type mismatch for `fsubp'"
        );
        assert_eq!(
            fail_msg("fdivrp %st(2), %st"),
            "operand type mismatch for `fdivrp'"
        );
        assert_eq!(hex("fmulp %st(4), %st"), "de cc");
    }
}

/// Byte-pins for the index-only scale-1 -> base fold (x86-64), distilled
/// from the remote-oracle encdiff run: ICC's encoder folds these; GAS 2.47,
/// clang, gcc and icx all emit the longer SIB form. lccc now matches ICC and
/// beats the other four by 3-5 bytes per row (102 rows on the migrated
/// index-fold-64.insn corpus, -419 bytes vs GAS; lccc ties ICC at 387).
/// The fold is guarded to scale==1, no base, INTEGER displacement (any
/// width: the disp8 range folds to the mod=01 base form, wider integers to
/// mod=10); every guard edge is pinned below, and the extension-bit
/// invariant (the register moves X->X4 into B->B4 with the slot) is pinned
/// per prefix family. All expected bytes were probed against the built
/// encoder, not derived.
#[cfg(test)]
mod x87_integer_and_conditional_tests {
    use super::apx_tests::{fail_msg, fails, hex};

    #[test]
    fn integer_memory_arithmetic_uses_the_suffix_byte_table() {
        // m16int lives in the DE table and m32int in the DA table; the
        // `/digit` in the ModR/M reg field selects the operation and the two
        // tables carry the same list (SDM Vol. 2B). `fiadds`/`fiaddl` are
        // pinned by the as 2.47 golden `gas/testsuite/gas/i386/float.l`.
        assert_eq!(hex("fiadds (%rbx)"), "de 03");
        assert_eq!(hex("fiaddl (%rbx)"), "da 03");
        assert_eq!(hex("fimuls (%rbx)"), "de 0b");
        assert_eq!(hex("ficoms (%rbx)"), "de 13");
        assert_eq!(hex("ficomps (%rbx)"), "de 1b");
        assert_eq!(hex("fisubs (%rbx)"), "de 23");
        assert_eq!(hex("fisubrs (%rbx)"), "de 2b");
        assert_eq!(hex("fidivs (%rbx)"), "de 33");
        assert_eq!(hex("fidivrs (%rbx)"), "de 3b");
        assert_eq!(hex("fidivrl (%rbx)"), "da 3b");
        // The suffix picks the table; the ModR/M reg field carries the
        // operation, not the index, so `/1` on `(%rax)` is `da 08`.
        assert_eq!(hex("fimull (%rax)"), "da 08");
        // A 32-bit address register is an address-size override, as with every
        // other memory form: the 0x67 goes in front of the same DE /0.
        assert_eq!(hex("fiaddl (%ebx)"), "67 da 03");
        // A register operand is not an integer-memory form.
        assert!(fails("fiadds %eax"), "{}", fail_msg("fiadds %eax"));
    }

    #[test]
    fn fcmov_encodes_the_condition_and_register() {
        // DA /0-3 and DB /0-3 with the register in the low three bits.
        assert_eq!(hex("fcmovb %st(3)"), "da c3");
        assert_eq!(hex("fcmove %st(2)"), "da ca");
        assert_eq!(hex("fcmovbe %st(1)"), "da d1");
        assert_eq!(hex("fcmovu %st(0)"), "da d8");
        assert_eq!(hex("fcmovnb %st(3)"), "db c3");
        assert_eq!(hex("fcmovne %st(2)"), "db ca");
        assert_eq!(hex("fcmovnbe %st(1)"), "db d1");
        assert_eq!(hex("fcmovnu %st(0)"), "db d8");
        // `a`/`ae`/`na`/`nae` name the same four status-word tests, so they
        // decode to the NB/NBE/BE/B encodings rather than inventing new ones.
        assert_eq!(hex("fcmova %st(3)"), "db d3");
        assert_eq!(hex("fcmovae %st(3)"), "db c3");
        assert_eq!(hex("fcmovna %st(3)"), "da d3");
        assert_eq!(hex("fcmovnae %st(3)"), "da c3");
        // AT&T operand order: source first, ST(0) implicit or explicit.
        assert_eq!(hex("fcmovb %st(2), %st"), "da c2");
        // The condition alone never determines the source register.
        assert!(fails("fcmovb"), "{}", fail_msg("fcmovb"));
        assert!(
            fails("fcmovb %st(1), %st(2)"),
            "{}",
            fail_msg("fcmovb %st(1), %st(2)")
        );
    }

    #[test]
    fn unordered_compare_forms() {
        // Bare `fucom`/`fucomp` compare against ST(1) (SDM Vol. 2B).
        assert_eq!(hex("fucom"), "dd e1");
        assert_eq!(hex("fucomp"), "dd e9");
        assert_eq!(hex("fucom %st(2)"), "dd e2");
        assert_eq!(hex("fucomp %st(2)"), "dd ea");
        assert_eq!(hex("fucom %st(0)"), "dd e0");
        assert_eq!(hex("fucomp %st(7)"), "dd ef");
        assert_eq!(hex("fucom %st(3), %st"), "dd e3");
        assert!(
            fails("fucom %st(1), %st(2)"),
            "{}",
            fail_msg("fucom %st(1), %st(2)")
        );
    }
}

#[cfg(test)]
mod index_fold_tests {
    use super::apx_tests::{fails, hex, hex_relocs};

    #[test]
    fn fold_matches_icc_and_beats_the_sib_oracles() {
        // Every GPR class folds; the based forms are the ones the ModR/M
        // emitter already emits for explicit based operands (byte-probed):
        assert_eq!(hex("mov (,%rbx,1), %rcx"), "48 8b 0b"); // 3B (GAS: 8)
        assert_eq!(hex("mov 0(,%rax,1), %rcx"), "48 8b 08");
        assert_eq!(hex("leaq (,%rbx,1), %rdx"), "48 8d 13");
        assert_eq!(hex("mov -1(,%r10,1), %rcx"), "49 8b 4a ff"); // reg 2 class
        // reg 5 class folds through mod=01 + disp8 (mod=00 r/m=101 is
        // no-base + disp32, so [rbp]/[r13] always needs the disp8 slot):
        assert_eq!(hex("mov (,%rbp,1), %rcx"), "48 8b 4d 00");
        assert_eq!(hex("mov (,%r13,1), %rcx"), "49 8b 4d 00");
        // reg 4 class folds through the SIB-base form:
        assert_eq!(hex("mov -1(,%r12,1), %rcx"), "49 8b 4c 24 ff");
        // EGPR: the extension bit moves X -> B with the register (REX2).
        assert_eq!(hex("mov (,%r16,1), %rcx"), "d5 18 8b 08");
        // The int8 boundaries fold; the 0x67 pre-scan verdict is unchanged
        // (a 32-bit component either way), so `leal` folds with the
        // address-size override:
        assert_eq!(hex("mov -128(,%rbx,1), %rcx"), "48 8b 4b 80");
        assert_eq!(hex("leal (,%ecx,1), %edx"), "67 8d 11");
    }

    #[test]
    fn fold_guards_keep_the_gas_parity_form() {
        // Scale != 1: the index is real, the fold would change the address.
        assert_eq!(hex("mov (,%rbx,2), %rcx"), "48 8b 0c 5d 00 00 00 00");
        // Wider integers still fold -- to the mod=10 base form (no SIB
        // byte; ICC's exact encodings, byte-probed). 7B where the SIB
        // index form is 8B; neutral (8B) on the rsp/r12 class whose base
        // form needs a SIB anyway:
        assert_eq!(hex("mov 128(,%rbx,1), %rcx"), "48 8b 8b 80 00 00 00");
        assert_eq!(hex("mov 1000(,%rbx,1), %rcx"), "48 8b 8b e8 03 00 00");
        assert_eq!(hex("mov 65536(,%rcx,1), %rdx"), "48 8b 91 00 00 01 00");
        assert_eq!(hex("mov 128(,%r10,1), %rcx"), "49 8b 8a 80 00 00 00");
        assert_eq!(hex("mov -129(,%rbx,1), %rcx"), "48 8b 8b 7f ff ff ff");
        assert_eq!(hex("mov 128(,%r12,1), %rcx"), "49 8b 8c 24 80 00 00 00");
        // Symbol displacements keep the SIB + reloc shape (folding them is
        // unevidenced and would change the relocation class).
        let (h, r) = hex_relocs("mov sym(,%rbx,1), %rcx");
        assert_eq!(h, "48 8b 0c 1d 00 00 00 00");
        assert_eq!(r.len(), 1); // the SIB-form relocation, R_X86_64_32S
        // Explicitly based operands are untouched by the fold machinery:
        assert_eq!(hex("mov 4(%rbx), %rcx"), "48 8b 4b 04");
    }

    #[test]
    fn fold_moves_the_extension_bit_into_the_prefix_b_field() {
        // The fold moves an r8-r31 index into the base slot, so its
        // extension bit must travel X -> B in EVERY prefix family paired
        // with encode_modrm_mem. These are the original reproducers: with
        // the bits taken from the raw operand the
        // VEX/XOP prefix carried X=0/B=1 while the folded ModR/M encoded
        // the base, and these rows executed as (%rdx)/(%rcx)/(%rax).
        // All bytes objdump-verified post-fix, GAS SIB form cross-checked.
        // VEX load / load+disp8 / 3-op family:
        assert_eq!(hex("vmovups (,%r10,1), %xmm0"), "c4 c1 78 10 02");
        assert_eq!(hex("vmovups -4(,%r8,1), %xmm1"), "c4 c1 78 10 48 fc");
        assert_eq!(hex("vaddps -4(,%r8,1), %ymm1, %ymm2"), "c4 c1 74 58 50 fc");
        // BMI (VEX map-2 memory source):
        assert_eq!(hex("andnq (,%r9,1), %rax, %rcx"), "c4 c2 f8 f2 09");
        // XOP memory operand:
        assert_eq!(
            hex("vpcmov %xmm1, (,%r10,1), %xmm2, %xmm3"),
            "8f c8 68 a2 1a 10"
        );
        // k-register moves, both directions:
        assert_eq!(hex("kmovq (,%r10,1), %k1"), "c4 c1 f8 90 0a");
        assert_eq!(hex("kmovq %k1, (,%r11,1)"), "c4 c1 f8 91 0b");
        // VEX mem-only (vldmxcsr/vstmxcsr; the r12 class takes the
        // SIB-base form for its folded base):
        assert_eq!(hex("vldmxcsr (,%r10,1)"), "c4 c1 78 ae 12");
        assert_eq!(hex("vstmxcsr (,%r12,1)"), "c4 c1 78 ae 1c 24");
        // Wide-integer fold through the same invariant (mod=10 base form):
        assert_eq!(
            hex("vmovups 128(,%r10,1), %ymm0"),
            "c4 c1 7c 10 82 80 00 00 00"
        );
    }

    #[test]
    fn fold_moves_the_extension_bit_in_apx_evex_prefixes() {
        // APX NDD: the index's extension bit must move with the register
        // into the base slot (r8-r15 -> EVEX.B inverted, r16-r31 -> the
        // EGPR B4 bit), matching what the five APX-EVEX memory helpers now
        // fold before extracting (b, b4)/(x, x4):
        assert_eq!(hex("addq (,%r10,1), %rax, %rcx"), "62 d4 f4 18 03 02");
        assert_eq!(hex("addq (,%r16,1), %rax, %rcx"), "62 fc f4 18 03 00");
        // CCMP memory form:
        assert_eq!(hex("ccmpneq (,%r10,1), %rax"), "62 d4 84 05 3b 02");
    }

    #[test]
    fn fold_moves_the_extension_bit_in_avx512_evex_prefixes() {
        // The AVX-512 EVEX path folds too (red-team evidence: classic
        // ICC folds the whole AVX-512 load family -- `vmovdqu8
        // (,%r10,1),%xmm0` -> `62 d1 7f 08 6f 02`, X->B moved in the EVEX
        // P0 byte, 6 bytes vs the 11-byte SIB+disp32 every other oracle
        // emits). The prefix (`evex_addr_bits`) and the ModR/M
        // (`encode_evex_mem`) share the one folded view. Bytes probed,
        // not derived. The displacement rows are FVM (N=16): a
        // non-multiple stays mod=10+disp32 (byte-identical to ICC's fold
        // and to GAS's own base form), a multiple compresses to
        // disp8*N -- the fold twin encodes EXACTLY like the base form.
        assert_eq!(hex("{evex} vmovq (,%r10,1), %xmm0"), "62 d1 fd 08 6e 02");
        assert_eq!(hex("vmovdqu8 (,%r10,1), %xmm0"), "62 d1 7f 08 6f 02");
        assert_eq!(
            hex("vmovdqu8 -1(,%r10,1), %xmm0"),
            "62 d1 7f 08 6f 82 ff ff ff ff"
        );
        assert_eq!(hex("vmovdqu8 -16(,%r10,1), %xmm0"), "62 d1 7f 08 6f 42 ff");
        assert_eq!(hex("vmovdqu8 -16(%r10), %xmm0"), "62 d1 7f 08 6f 42 ff");
        assert_eq!(hex("vmovdqu8 16(,%r13,1), %xmm0"), "62 d1 7f 08 6f 45 01");
        // VSIB gathers never fold (vector index): SIB+disp32, GAS-parity.
        assert_eq!(
            hex("vgatherdpd %ymm5, 0x298(,%xmm4,1), %ymm6"),
            "c4 e2 d5 92 34 25 98 02 00 00"
        );
    }

    #[test]
    fn fold_decides_segment_elision_on_the_folded_view() {
        // The default-SEGMENT class follows the FOLDED view (folded_base):
        // the fold moves the index into the base slot, and %rbp in the
        // base slot makes %ss the default -- so both spellings of one
        // operand must elide/keep overrides identically:
        //   `ss:(,%rbp,1)` elides 0x36 exactly like `ss:(%rbp)`,
        //   `ds:(,%rbp,1)` keeps 0x3e exactly like `ds:(%rbp)` (an rbp
        //   base makes SS default, so the DS override is architecturally
        //   meaningful text even though 64-bit flat mode ignores the byte).
        // The earlier law -- decide on the RAW operand because "GAS decides
        // on the source" -- produced `ds:(,%rbp,1)` -> `8b 45 00` (override
        // silently swapped to the SS default) next to `ds:(%rbp)` ->
        // `3e 8b 45 00`: one operand, two encodings, and the executed
        // segment no longer the one the source named. GAS itself cannot
        // fold (its bytes are the SIB form), so byte-parity-with-GAS is
        // unreachable on this family; parity with the equivalent base-form
        // encoding is the invariant that survives (probed: GAS
        // `mov %ds:(,%rbp,1),%eax` -> 8b 04 2d .. and
        // `mov %ss:(,%rbp,1),%eax` -> 36 8b 04 2d .., the raw-view pair).
        assert_eq!(hex("movl %ss:(,%rbp,1), %eax"), "8b 45 00");
        assert_eq!(hex("movl %ss:0(%rbp), %eax"), "8b 45 00");
        assert_eq!(hex("movl %ds:(,%rbp,1), %eax"), "3e 8b 45 00");
        assert_eq!(hex("movl %ds:0(%rbp), %eax"), "3e 8b 45 00");
        // A fold whose base stays DS-default keeps eliding `ds` and keeps
        // an explicit `ss` -- both views agree there, and the bytes match
        // the base-form twins (including the 0x67 pair: a 32-bit GPR in
        // the base slot switches to 32-bit addressing, where (%eax) is
        // the mod=00 direct form):
        assert_eq!(hex("movl %ds:(,%rax,1), %eax"), "8b 00");
        assert_eq!(hex("movl %ds:0(%rax), %eax"), "8b 00");
        assert_eq!(hex("movl %ss:(,%rax,1), %eax"), "36 8b 00");
        assert_eq!(hex("movl %ss:0(%rax), %eax"), "36 8b 00");
        assert_eq!(hex("movl %ss:(,%eax,1), %eax"), "36 67 8b 00");
        assert_eq!(hex("movl %ss:0(%eax), %eax"), "36 67 8b 00");
        // The 64-bit twins of the encdiff corpus segment rows (REX.W; the
        // corpus's exact displacements). On the two rbp-index flip rows
        // (`ss:4(,%rbp,1)', `ds:4(,%rbp,1)') these pins were historically
        // the only byte-level guard: the corpus gate cannot see the dead
        // prefix byte there through a VERDICT — its canonicaliser must
        // unify lccc's folded view with GAS's raw view on exactly those
        // rows (encdiff `_ROW_SEG_FOLD`), because both views are the same
        // 64-bit flat-mode program. The corpus
        // flip rows now carry `# byte-exact <hex>` annotations checked before
        // any law or round-trip, so these Rust pins and the corpus gate
        // are two INDEPENDENT byte-level guards of one law (the corpus
        // ones run against the pinned as+objdump 2.47 pair in CI; these
        // run without any oracle at all). The base-form twins
        // (`ss:4(%rbp)', `ds:4(%rbp)', `ds:4(%rax)', `ss:8(%r10)', the
        // fs/gs rows) are additionally byte-identical to GAS 2.47's own
        // encodings of the same source (probed; see the engineering
        // record).
        assert_eq!(hex("mov %ss:4(,%rbp,1), %rax"), "48 8b 45 04");
        assert_eq!(hex("mov %ss:4(%rbp), %rax"), "48 8b 45 04");
        assert_eq!(hex("mov %ds:4(,%rbp,1), %rax"), "3e 48 8b 45 04");
        assert_eq!(hex("mov %ds:4(%rbp), %rax"), "3e 48 8b 45 04");
        assert_eq!(hex("mov %ds:4(,%rax,1), %rax"), "48 8b 40 04");
        assert_eq!(hex("mov %ds:4(%rax), %rax"), "48 8b 40 04");
        // ss on a DS-default base stays KEPT in both views (never a
        // default segment), fold or not:
        assert_eq!(hex("mov %ss:4(,%rax,1), %rax"), "36 48 8b 40 04");
        assert_eq!(hex("mov %ss:4(%rax), %rax"), "36 48 8b 40 04");
        // The never-a-default class through an extended base (r10/r11):
        // DS default, so an explicit ss/fs/gs is kept, with the fold
        // moving REX.X -> REX.B exactly like the non-segment rows:
        assert_eq!(hex("mov %ss:8(,%r10,1), %rax"), "36 49 8b 42 08");
        assert_eq!(hex("mov %ss:8(%r10), %rax"), "36 49 8b 42 08");
        assert_eq!(hex("mov %fs:4(,%r10,1), %rax"), "64 49 8b 42 04");
        assert_eq!(hex("mov %fs:4(%r10), %rax"), "64 49 8b 42 04");
        assert_eq!(hex("mov %gs:8(,%r11,1), %rax"), "65 49 8b 43 08");
        assert_eq!(hex("mov %gs:8(%r11), %rax"), "65 49 8b 43 08");
        // The ebp half of the flip set (the law once
        // claimed {rbp, ebp} but only rbp was pinned, in either mode): a
        // 32-bit index in 64-bit mode rides the 0x67 addr32 form, the fold
        // moves ebp into the base slot, and the class flips DS -> SS —
        // `ss:4(,%ebp,1)' elides the 0x36 exactly like `ss:4(%ebp)' while
        // GAS's raw SIB view keeps it, `ds:4(,%ebp,1)' keeps the 0x3e
        // exactly like `ds:4(%ebp)' while GAS's raw view elides it. The
        // corpus twins of these four rows are the flip-law rows of
        // index-fold-64.insn: their BEATS verdicts prove the addressing
        // fold and the disp economy against GAS's 9-10-byte SIB forms,
        // and their `# byte-exact' annotations prove the segment byte
        // itself (the verdict cannot).
        assert_eq!(hex("mov %ss:4(,%ebp,1), %rax"), "67 48 8b 45 04");
        assert_eq!(hex("mov %ss:4(%ebp), %rax"), "67 48 8b 45 04");
        assert_eq!(hex("mov %ds:4(,%ebp,1), %rax"), "3e 67 48 8b 45 04");
        assert_eq!(hex("mov %ds:4(%ebp), %rax"), "3e 67 48 8b 45 04");
    }

    #[test]
    fn fold_moves_the_egpr_index_through_avx512_evex() {
        // The APX x AVX-512 combination: `gp_id` accepts
        // r16-r31, so the fold fires for EGPR indexes through
        // `encode_evex_mem`/`evex_addr_bits` -- an unpinned behaviour
        // expansion until these pins. The evidence basis (recorded here
        // honestly, widened from one-time probes to a CI
        // oracle record):
        // classic ICC (the folding oracle) predates APX, so no oracle
        // both knows EGPR and folds. The justification is (a) the same
        // effective-address equivalence -- the index contributes *1 and
        // moves into the base slot -- plus (b) byte-identity with the
        // BASE-FORM spelling that GAS 2.47 itself accepts and emits,
        // and (c) the corpus rows themselves: `vmovdqu8
        // (,%r16,1), %xmm0' and its siblings run against the pinned
        // as+objdump 2.47 pair in the encdiff-corpus gate on every
        // push, landing BEATS over GAS's 11-byte SIB+disp32 form with
        // round-trip verification -- the evidence is oracle-recorded, not
        // merely probed. ALL TEN pins below
        // have corpus twins carrying `# byte-exact' annotations with
        // these exact bytes, so step (b) -- the byte-identity argument
        // itself -- is part of the CI record too (7 of 10 before — the
        // (%r20)/(%r24) SIB-escape base twins and the positive
        // compressed-disp8 `16(,%%r16,1)' sign case were the gaps), and
        // test_encdiff.py enforces the 10/10 coverage as a contract.
        // The extension bits move X4 -> B4 with the slot:
        // byte1 bit3 (B4) SET for an r16+ base, byte2 bit2 (X4, inverted)
        // back to 1 with no index left -- the EGPR twin of the classic
        // X -> B law pinned above.
        assert_eq!(hex("vmovdqu8 (,%r16,1), %xmm0"), "62 f9 7f 08 6f 00");
        assert_eq!(hex("vmovdqu8 (%r16), %xmm0"), "62 f9 7f 08 6f 00");
        // r20: low3=100, the rsp-class -- the folded base takes the
        // SIB-base form exactly like the classic r12 fold:
        assert_eq!(hex("vmovdqu8 (,%r20,1), %xmm0"), "62 f9 7f 08 6f 04 24");
        assert_eq!(hex("vmovdqu8 (%r20), %xmm0"), "62 f9 7f 08 6f 04 24");
        // r24 = 16+8: BOTH the classic B bit (reg bit 3) and the EGPR B4
        // bit are set in byte1 -- 0xd9, not 0xf9:
        assert_eq!(hex("vmovdqu8 (,%r24,1), %xmm0"), "62 d9 7f 08 6f 00");
        assert_eq!(hex("vmovdqu8 (%r24), %xmm0"), "62 d9 7f 08 6f 00");
        // Displacements ride the FVM (N=16) law through the fold exactly
        // like the base form: multiples compress to disp8*N, so -16/16
        // are disp8 rows (0xff/0x01):
        assert_eq!(hex("vmovdqu8 -16(,%r16,1), %xmm0"), "62 f9 7f 08 6f 40 ff");
        assert_eq!(hex("vmovdqu8 16(,%r16,1), %xmm0"), "62 f9 7f 08 6f 40 01");
        // A W=1 row (vmovdqu64) and the {evex}-promoted scalar row ride
        // the same path:
        assert_eq!(hex("vmovdqu64 (,%r18,1), %xmm0"), "62 f9 fe 08 6f 02");
        assert_eq!(hex("{evex} vmovq (,%r16,1), %xmm0"), "62 f9 fd 08 6e 00");
    }

    #[test]
    fn fold_never_fires_for_vsib_vector_index() {
        // VSIB gathers take vector indices: the gp_id guard keeps them on
        // the SIB path (byte-parity with GAS, pinned in avx.casefile).
        // Bytes probed, not derived.
        assert_eq!(
            hex("vgatherdpd %ymm5, 0x298(,%xmm4,1), %ymm6"),
            "c4 e2 d5 92 34 25 98 02 00 00"
        );
    }
}

#[cfg(test)]
mod packed_shift_audit_tests {
    use super::*;

    fn check_both_modes(line: &str, accepted: bool) {
        let items = parse_asm(line).unwrap();
        let mut x64 = InstructionEncoder::new();
        let mut x32 = crate::backend::i686::assembler::encoder::InstructionEncoder::new();
        for item in items {
            if let AsmItem::Instruction(instr) = item {
                assert_eq!(x64.encode(&instr).is_ok(), accepted, "x86-64: {line}");
                assert_eq!(x32.encode(&instr).is_ok(), accepted, "i686: {line}");
            }
        }
    }

    #[test]
    fn packed_shift_audit_register_role_matrix() {
        let banks = ["xmm", "ymm", "zmm"];
        for (mnemonic, variable) in [
            ("vpsllw", false),
            ("vpslld", false),
            ("vpsllq", false),
            ("vpsrlw", false),
            ("vpsrld", false),
            ("vpsrlq", false),
            ("vpsraw", false),
            ("vpsrad", false),
            ("vpsraq", false),
            ("vpsllvw", true),
            ("vpsllvd", true),
            ("vpsllvq", true),
            ("vpsrlvw", true),
            ("vpsrlvd", true),
            ("vpsrlvq", true),
            ("vpsravw", true),
            ("vpsravd", true),
            ("vpsravq", true),
        ] {
            for count in banks {
                for src in banks {
                    for dst in banks {
                        let valid = src == dst && count == if variable { dst } else { "xmm" };
                        check_both_modes(&format!("{mnemonic} %{count}1, %{src}2, %{dst}3"), valid);
                    }
                }
            }
            for bank in banks {
                check_both_modes(&format!("{mnemonic} $3, %{bank}2, %{bank}3"), !variable);
                check_both_modes(&format!("{mnemonic} %eax, %{bank}2, %{bank}3"), false);
                check_both_modes(&format!("{mnemonic} %xmm1, %eax, %{bank}3"), false);
            }
        }
        for mnemonic in ["vpslldq", "vpsrldq"] {
            for src in banks {
                for dst in banks {
                    check_both_modes(&format!("{mnemonic} $3, %{src}2, %{dst}3"), src == dst);
                    check_both_modes(&format!("{mnemonic} %xmm1, %{src}2, %{dst}3"), false);
                }
            }
        }
    }

    #[test]
    fn packed_shift_audit_legacy_bytes_require_xmm() {
        for mnemonic in ["pslldq", "psrldq"] {
            for reg in ["xmm0", "xmm7", "mm0", "eax", "ax", "al", "ymm0", "zmm0"] {
                check_both_modes(&format!("{mnemonic} $3, %{reg}"), reg.starts_with("xmm"));
            }
        }
    }

    /// Exact GAS diagnostic texts, byte-probed on binutils 2.40 (both
    /// modes; identical on 2.47 for these rows): a wrong-width VECTOR
    /// register in a data slot is a `register type mismatch`, a GP
    /// register in a vector slot is an `operand type mismatch`, a uniform
    /// (XMM-only) count given YMM/ZMM is an `operand type mismatch`
    /// (unlike the data slots, which accept any vector width), and the
    /// legacy 2-operand forms distinguish a same-family wrong size
    /// (`operand size mismatch`) from a wrong family.
    #[test]
    fn packed_shift_audit_gas_diagnostic_texts() {
        let x64_err = |line: &str| -> String {
            for item in parse_asm(line).unwrap() {
                if let AsmItem::Instruction(instr) = item {
                    return InstructionEncoder::new().encode(&instr).unwrap_err();
                }
            }
            panic!("no instruction: {line}");
        };
        let cases = [
            (
                "vpslld $3, %xmm1, %ymm2",
                "register type mismatch for `vpslld'",
            ),
            (
                "vpslld $3, %zmm1, %ymm3",
                "register type mismatch for `vpslld'",
            ),
            (
                "vpslld $3, %rax, %xmm2",
                "operand type mismatch for `vpslld'",
            ),
            (
                "vpslld $3, %xmm1, %rax",
                "operand type mismatch for `vpslld'",
            ),
            (
                "vpsllvd %xmm2, %ymm1, %ymm3",
                "register type mismatch for `vpsllvd'",
            ),
            (
                "vpsllvd %zmm1, %xmm2, %zmm3",
                "register type mismatch for `vpsllvd'",
            ),
            (
                "vpsllvd %rax, %xmm1, %xmm2",
                "operand type mismatch for `vpsllvd'",
            ),
            (
                "vpsllvd %xmm1, %rax, %xmm2",
                "operand type mismatch for `vpsllvd'",
            ),
            (
                "vpslld %ymm1, %xmm2, %xmm3",
                "operand type mismatch for `vpslld'",
            ),
            (
                "vpsllq %ymm1, %xmm2, %xmm3",
                "operand type mismatch for `vpsllq'",
            ),
            (
                "vpslldq $3, %ymm1, %xmm2",
                "register type mismatch for `vpslldq'",
            ),
            (
                "vpslldq $3, %rax, %xmm3",
                "operand type mismatch for `vpslldq'",
            ),
            (
                "vpslldq %xmm1, %ymm2, %ymm3",
                "operand type mismatch for `vpslldq'",
            ),
            ("pslldq $3, %ymm0", "operand size mismatch for `pslldq'"),
            ("psrldq $3, %zmm0", "operand size mismatch for `psrldq'"),
            ("pslldq $3, %mm0", "operand type mismatch for `pslldq'"),
            ("pslldq $3, %rax", "operand type mismatch for `pslldq'"),
        ];
        for (line, expected) in cases {
            assert_eq!(x64_err(line), expected, "{line}");
        }
        // The i686 encoder reaches the same shared gate; the
        // vector-register-only texts are mode-invariant in GAS (probed
        // with --32). GP-name diagnostics are mode-specific there and are
        // covered by the i686 register-availability tests.
        let i686_cases = [
            (
                "vpslld $3, %xmm1, %ymm2",
                "register type mismatch for `vpslld'",
            ),
            (
                "vpsllvd %xmm2, %ymm1, %ymm3",
                "register type mismatch for `vpsllvd'",
            ),
            ("pslldq $3, %ymm0", "operand size mismatch for `pslldq'"),
        ];
        for (line, expected) in i686_cases {
            for item in parse_asm(line).unwrap() {
                if let AsmItem::Instruction(instr) = item {
                    let mut enc =
                        crate::backend::i686::assembler::encoder::InstructionEncoder::new();
                    assert_eq!(enc.encode(&instr).unwrap_err(), expected, "i686: {line}");
                }
            }
        }
    }

    #[test]
    fn packed_shift_audit_memory_roles_and_forced_evex() {
        for prefix in ["", "{evex} "] {
            for bank in ["xmm", "ymm", "zmm"] {
                check_both_modes(&format!("{prefix}vpslld (%eax), %{bank}2, %{bank}3"), true);
                check_both_modes(&format!("{prefix}vpslld $3, (%eax), %{bank}3"), true);
                check_both_modes(&format!("{prefix}vpsllvd (%eax), %{bank}2, %{bank}3"), true);
                check_both_modes(&format!("{prefix}vpsllvd %xmm1, (%eax), %{bank}3"), false);
                check_both_modes(&format!("{prefix}vpslld %ymm1, %{bank}2, %{bank}3"), false);
                check_both_modes(
                    &format!("{prefix}vpslld %xmm1, %xmm2, %{bank}3"),
                    bank == "xmm",
                );
            }
        }
    }
}

#[cfg(test)]
mod immediate_memory_relocation_tests {
    use super::*;

    // Every legacy immediate-memory mnemonic and representatives of all EVEX
    // immediate-memory encoding families, including
    // memory destinations, scalar tuples, broadcast tuples and AVX10.2.
    const FAMILIES: &[&str] = &[
        "vpshufd $3, MEM, %zmm1",
        "vrndscaleps $3, MEM, %zmm1",
        "vpslld $3, MEM, %xmm1",
        "vpslld $3, MEM, %ymm1",
        "vpslld $3, MEM, %zmm1",
        "vshufps $3, MEM, %zmm1, %zmm2",
        "vcmpps $3, MEM, %zmm1, %k2",
        "vextracti32x4 $3, %zmm1, MEM",
        "vprold $3, MEM, %zmm1",
        "vmpsadbw $3, MEM, %zmm1, %zmm2",
        "vfpclassps $3, MEM{1to16}, %k2",
        "vfpclassss $3, MEM, %k2",
        "vcvtps2ph $3, %zmm1, MEM",
        "vpternlogd $3, MEM, %zmm1, %zmm2",
        "vinsertf32x4 $3, MEM, %zmm1, %zmm2",
        "palignr $3, MEM, %xmm1",
        "pshufw $3, MEM, %mm1",
        "pshufd $3, MEM, %xmm1",
        "pshuflw $3, MEM, %xmm1",
        "pshufhw $3, MEM, %xmm1",
        "sha1rnds4 $3, MEM, %xmm1",
        "aeskeygenassist $3, MEM, %xmm1",
        "pclmulqdq $3, MEM, %xmm1",
        "shufps $3, MEM, %xmm1",
        "shufpd $3, MEM, %xmm1",
        "roundsd $3, MEM, %xmm1",
        "roundss $3, MEM, %xmm1",
        "roundpd $3, MEM, %xmm1",
        "roundps $3, MEM, %xmm1",
        "pblendw $3, MEM, %xmm1",
        "blendpd $3, MEM, %xmm1",
        "blendps $3, MEM, %xmm1",
        "dpps $3, MEM, %xmm1",
        "dppd $3, MEM, %xmm1",
        "insertps $3, MEM, %xmm1",
        "mpsadbw $3, MEM, %xmm1",
        "gf2p8affineqb $3, MEM, %xmm1",
        "gf2p8affineinvqb $3, MEM, %xmm1",
        "cmpsd $3, MEM, %xmm1",
        "cmpss $3, MEM, %xmm1",
        "cmppd $3, MEM, %xmm1",
        "cmpps $3, MEM, %xmm1",
        "palignr $3, MEM, %mm1",
    ];

    #[test]
    fn immediate_memory_relocations_include_trailing_byte() {
        let mut encoder = InstructionEncoder::new();
        for family in FAMILIES {
            for (memory, reloc_type, addend) in [
                ("anchor(%rip)", R_X86_64_PC32, -5),
                ("anchor+17(%rip)", R_X86_64_PC32, 12),
                ("anchor-17(%rip)", R_X86_64_PC32, -22),
                ("anchor@GOTPCREL(%rip)", R_X86_64_GOTPCREL, -5),
                ("anchor@GOTPCREL+17(%rip)", R_X86_64_GOTPCREL, 12),
                ("anchor+17", R_X86_64_32S, 17),
            ] {
                let line = family.replace("MEM", memory);
                let before = encoder.relocations.len();
                let previous: Vec<_> = encoder.relocations.iter().map(|r| r.addend).collect();
                let mut instructions = 0;
                for item in parse_asm(&line).unwrap() {
                    if let AsmItem::Instruction(instr) = item {
                        encoder
                            .encode(&instr)
                            .unwrap_or_else(|e| panic!("{line}: {e}"));
                        instructions += 1;
                    }
                }
                assert_eq!(instructions, 1, "{line}");
                assert_eq!(encoder.relocations.len(), before + 1, "{line}");
                let reloc = &encoder.relocations[before];
                assert_eq!(reloc.symbol, "anchor", "{line}");
                assert_eq!(reloc.reloc_type, reloc_type, "{line}");
                assert_eq!(reloc.addend, addend, "{line}");
                assert_eq!(encoder.bytes.last(), Some(&3), "{line}");
                for (reloc, original) in encoder.relocations[..before].iter().zip(previous) {
                    assert_eq!(
                        reloc.addend, original,
                        "previous relocation changed: {line}"
                    );
                }
            }
        }
    }

    #[test]
    fn i686_decorated_absolute_symbol_addends() {
        for offset in [0, 17, -17] {
            for (base, reloc_type) in [("", 1), ("(%eax)", 1), ("(%bx)", 20)] {
                let line = format!("vfpclassps $3, anchor{offset:+}{base}{{1to16}}, %k2");
                let mut encoder =
                    crate::backend::i686::assembler::encoder::InstructionEncoder::new();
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
                assert_eq!(reloc.reloc_type, reloc_type, "{line}");
                assert_eq!(reloc.addend, offset, "{line}");
            }
        }
    }
}

#[cfg(test)]
mod legacy_simd_immediate_shape_tests {
    use super::*;

    #[test]
    fn legacy_simd_immediate_register_files_and_field_boundaries() {
        let source = include_str!(
            "../../../../../engineering/evidence/instruction-audit-2026-10-24/legacy-immediate-mnemonics.txt"
        );
        assert_eq!(source.lines().count(), 27);
        for mnemonic in source.lines() {
            let min_imm = if matches!(
                mnemonic,
                "palignr"
                    | "aeskeygenassist"
                    | "roundsd"
                    | "roundss"
                    | "roundpd"
                    | "roundps"
                    | "insertps"
                    | "gf2p8affineqb"
                    | "gf2p8affineinvqb"
                    | "cmpsd"
                    | "cmpss"
                    | "cmppd"
                    | "cmpps"
            ) {
                0
            } else {
                -128
            };
            for src in [
                "mm1", "xmm1", "ymm1", "zmm1", "eax", "ax", "al", "k1", "st(0)", "xmm16",
            ] {
                for dst in [
                    "mm1", "xmm1", "ymm1", "zmm1", "eax", "ax", "al", "k1", "st(0)", "xmm16",
                ] {
                    let valid = match mnemonic {
                        "pshufw" => src == "mm1" && dst == "mm1",
                        "palignr" => (src == "mm1" || src == "xmm1") && src == dst,
                        _ => src == "xmm1" && dst == "xmm1",
                    };
                    check_modes(&format!("{mnemonic} $3, %{src}, %{dst}"), valid);
                }
            }
            let reg = if mnemonic == "pshufw" { "mm1" } else { "xmm1" };
            for imm in [-129, -128, -1, 0, 1, 127, 128, 255, 256, i64::MAX, i64::MIN] {
                check_modes(
                    &format!("{mnemonic} ${imm}, %{reg}, %{reg}"),
                    (min_imm..=255).contains(&imm),
                );
                check_modes(
                    &format!("{mnemonic} ${imm}, (%eax), %{reg}"),
                    (min_imm..=255).contains(&imm),
                );
            }
        }
    }

    fn check_modes(line: &str, valid: bool) {
        let mut x64 = InstructionEncoder::new();
        let mut x32 = crate::backend::i686::assembler::encoder::InstructionEncoder::new();
        let mut count = 0;
        for item in parse_asm(line).unwrap() {
            if let AsmItem::Instruction(instr) = item {
                assert_eq!(x64.encode(&instr).is_ok(), valid, "x86-64: {line}");
                assert_eq!(x32.encode(&instr).is_ok(), valid, "i686: {line}");
                count += 1;
            }
        }
        assert_eq!(count, 1, "{line}");
    }
}

/// Prefix words and encoding requests in front of an instruction. The
/// bytes are GNU as 2.47's (`as --64`) unless a test says otherwise.
#[cfg(test)]
mod prefix_word_tests {
    use super::apx_tests::{fail_msg, hex};

    /// Every REX word is a REX prefix whose bits merge with the ones the
    /// instruction needs. Of the thirty-one, `rex`, `rex.x` and `rex64`
    /// were known.
    #[test]
    fn rex_words_merge_with_the_instruction() {
        for (line, bytes) in [
            ("rex mov %eax, %ebx", "40 89 c3"),
            ("rexz mov %eax, %ebx", "41 89 c3"),
            ("rexy mov %eax, %ebx", "42 89 c3"),
            ("rexxyz mov %eax, %ebx", "47 89 c3"),
            ("rex64 mov %eax, %ebx", "48 89 c3"),
            ("rex64xyz mov %eax, %ebx", "4f 89 c3"),
            ("rex.b mov %eax, %ebx", "41 89 c3"),
            ("rex.r mov %eax, %ebx", "44 89 c3"),
            ("rex.w mov %eax, %ebx", "48 89 c3"),
            ("rex.wrxb mov (%rax,%rcx), %edx", "4f 8b 14 08"),
            ("rex.b mov %r8d, %ebx", "45 89 c3"),
            ("rex.x mov %r8d, %ebx", "46 89 c3"),
            ("rex mov %rax, %rbx", "48 89 c3"),
            ("rex.w nop", "48 90"),
            ("rex.b push %rax", "41 50"),
            ("rex.w jmp *%rax", "48 ff e0"),
            ("rex.wb ret", "49 c3"),
            ("rex.w movaps %xmm0, %xmm1", "48 0f 28 c8"),
            ("rex.w movd %xmm0, %eax", "66 48 0f 7e c0"),
            ("rex.w fnop", "48 d9 d0"),
            ("rex.w cmova %eax, %ebx", "48 0f 47 d8"),
            ("rex.wb mov $5, %al", "49 b0 05"),
            (
                "rex mov $0x1122334455667788, %rax",
                "48 b8 88 77 66 55 44 33 22 11",
            ),
            // Among the other prefixes, in their order.
            ("rex.w lock addl $1, (%rax)", "f0 48 83 00 01"),
            ("lock rex.w addl $1, (%rax)", "f0 48 83 00 01"),
            ("rex.w rep movsb", "f3 48 a4"),
            ("rex.w data16 nop", "66 48 90"),
            ("data16 rex.w nop", "66 48 90"),
            ("rex.w addr32 nop", "67 48 90"),
            ("rex.w cs nop", "2e 48 90"),
            // Several words are one prefix.
            ("rex.w rex.b nop", "49 90"),
            ("rex rex nop", "40 90"),
            ("rex rex64 nop", "48 90"),
            ("rex.b rex.x rex.r rex.w nop", "4f 90"),
            // A row learned from GNU as takes the word too.
            ("rex.w pfadd %mm1, %mm2", "48 0f 0f d1 9e"),
        ] {
            assert_eq!(hex(line), bytes, "{line}");
        }
    }

    /// A bit that two words set, or a word and the instruction itself, is
    /// refused: the statement asks for it twice. (`rex64 mov %rax, %rbx`
    /// and `rex.b mov %eax, %r8d` were assembled.)
    #[test]
    fn a_rex_bit_set_twice_is_refused() {
        for line in [
            "rex64 mov %rax, %rbx",
            "rex.w mov %rax, %rbx",
            "rex64 movq %rax, %rbx",
            "rex.b mov %eax, %r8d",
            "rex.r mov %r8d, %eax",
            "rex.x mov (%rax,%r9), %eax",
            "rex.b lea (%r8), %ebx",
            "rex64 mov $0x1122334455667788, %rax",
            "rex.w rex64 nop",
            "rex.wb rex.b nop",
            "rex.w rex.w nop",
            // The same bits in a REX2 prefix.
            "rex.x addl %eax, (%rax,%r9)",
        ] {
            assert_eq!(fail_msg(line), "same type of prefix used twice", "{line}");
        }
    }

    /// A REX2 prefix carries the four bits of a REX prefix and takes a
    /// REX word's as a REX prefix does; a VEX or EVEX prefix takes none.
    #[test]
    fn rex_words_in_front_of_the_other_prefixes() {
        for (line, bytes) in [
            ("rex64 {rex2} nop", "d5 08 90"),
            ("rex {rex2} nop", "d5 00 90"),
            ("rex.w {rex2} mov %eax, %ebx", "d5 08 89 c3"),
            ("rex.b {rex2} push %rax", "d5 01 50"),
            ("rex.b push %r16", "d5 11 50"),
            ("rex64 addl %r16d, %ebx", "d5 48 01 c3"),
            ("rex.b addl %r16d, %ebx", "d5 41 01 c3"),
            ("rex.r addl %r16d, %ebx", "d5 44 01 c3"),
            ("rex.x addl %eax, (%r16,%rcx)", "d5 12 01 04 08"),
            ("rex.x addl %eax, (%rax,%r17)", "d5 22 01 04 08"),
        ] {
            assert_eq!(hex(line), bytes, "{line}");
        }
        assert_eq!(
            fail_msg("rex.w vmovaps %xmm0, %xmm1"),
            "REX prefix invalid with `vmovaps'"
        );
        assert_eq!(
            fail_msg("rex.w kmovw %k1, %k2"),
            "REX prefix invalid with `kmovw'"
        );
        assert_eq!(
            fail_msg("rex.w andn %eax, %ebx, %ecx"),
            "REX prefix invalid with `andn'"
        );
        // GNU as sets the `W` of the EVEX prefix here, which makes an
        // `addq` of the `addl` written. Refused, like `data16` in front
        // of an EVEX prefix.
        assert_eq!(
            fail_msg("rex64 {evex} addl %eax, %ebx"),
            "REX prefix invalid with `addl'"
        );
        assert_eq!(
            fail_msg("rex64 addl %eax, %ebx, %ecx"),
            "REX prefix invalid with `addl'"
        );
    }

    /// The accumulator exchanged with itself is `nop`, behind a prefix
    /// that makes no other register of it too.
    #[test]
    fn nop_spelled_as_an_exchange_behind_a_prefix() {
        assert_eq!(hex("xchg %rax, %rax"), "90");
        assert_eq!(hex("rex xchg %rax, %rax"), "40 90");
        assert_eq!(hex("rex64 xchg %rax, %rax"), "48 90");
        assert_eq!(hex("{rex2} xchg %rax, %rax"), "d5 00 90");
        assert_eq!(hex("{rex2} xchgq %rax, %rax"), "d5 00 90");
        assert_eq!(hex("{rex2} xchg %ax, %ax"), "66 d5 00 90");
        // Not the 32-bit one, which clears the upper half.
        assert_eq!(hex("rex xchg %eax, %eax"), "40 87 c0");
        assert_eq!(hex("{rex2} xchg %eax, %eax"), "d5 00 87 c0");
        assert_eq!(hex("rex.b xchg %eax, %eax"), "41 87 c0");
        assert_eq!(hex("{rex2} xchg %r8, %rax"), "d5 09 90");
    }

    /// A prefix word that is the whole statement is its byte. `lock` and
    /// the `rep`s were; the others were "no such instruction", `rex64`
    /// among them, which GCC writes on the line in front of the `call` of
    /// a TLS sequence.
    #[test]
    fn a_prefix_word_alone_is_its_byte() {
        for (word, byte) in [
            ("lock", "f0"),
            ("rep", "f3"),
            ("repe", "f3"),
            ("repz", "f3"),
            ("repne", "f2"),
            ("repnz", "f2"),
            ("xacquire", "f2"),
            ("xrelease", "f3"),
            ("cs", "2e"),
            ("ds", "3e"),
            ("notrack", "3e"),
            ("fs", "64"),
            ("gs", "65"),
            ("data16", "66"),
            ("addr32", "67"),
            ("rex", "40"),
            ("rexx", "44"),
            ("rex.x", "42"),
            ("rex64", "48"),
            ("rex.w", "48"),
            ("rex.wrxb", "4f"),
        ] {
            assert_eq!(hex(word), byte, "{word}");
            assert_eq!(hex(&word.to_ascii_uppercase()), byte, "{word}");
        }
        for word in ["es", "ss", "addr16", "data32"] {
            assert_eq!(
                fail_msg(word),
                format!("`{word}' is not supported in 64-bit mode")
            );
        }
        assert_eq!(hex("rex64\ncall *%rax"), "48 ff d0");
    }

    /// `lock` is a prefix of the legacy encodings. In front of the EVEX
    /// forms APX gives the lockable instructions it is an undefined
    /// opcode; lccc wrote it (`f0 62 f4 7c 08 83 00 01`).
    #[test]
    fn lock_stands_in_front_of_no_evex_encoding() {
        for line in [
            "lock {evex} addl $1, (%rax)",
            "{evex} lock addl $1, (%rax)",
            "lock {nf} addl $1, (%rax)",
            "{nf} lock addl $1, (%rax)",
            "lock addl $1, (%rax), %ebx",
            "lock addl %ecx, (%rax), %ebx",
            "lock {evex} incl (%rax)",
            "lock incl (%rax), %ebx",
            "lock {nf} decl (%rax)",
            "lock {evex} negl (%rax)",
            "lock negl (%rax), %ebx",
            "lock notl (%rax), %ebx",
            "lock {evex} andl %eax, (%rbx)",
            "lock {evex} subl $1, (%rax)",
            "lock {evex} adcl $1, (%rax)",
            "lock {evex} sbbl $1, (%rax)",
            "lock {evex} orl $1, (%rax)",
            "lock {evex} xorl $1, (%rax)",
            "xacquire lock {nf} addl $1, (%rax)",
        ] {
            assert_eq!(
                fail_msg(line),
                "expecting lockable instruction after `lock'",
                "{line}"
            );
        }
        // A REX2 prefix is a legacy encoding's.
        for (line, bytes) in [
            ("lock addl $1, (%r16)", "f0 d5 10 83 00 01"),
            ("lock addl %r16d, (%rax)", "f0 d5 40 01 00"),
            ("lock {rex2} addl $1, (%rax)", "f0 d5 00 83 00 01"),
            ("{rex2} lock addl $1, (%rax)", "f0 d5 00 83 00 01"),
            (
                "{rex2} xacquire lock addl $1, (%rax)",
                "f2 f0 d5 00 83 00 01",
            ),
            ("lock {rex2} xchg %eax, (%rbx)", "f0 d5 00 87 03"),
            ("lock {rex2} cmpxchg16b (%rax)", "f0 d5 88 c7 08"),
            ("lock {rex2} btsl $1, (%rax)", "f0 d5 80 ba 28 01"),
            ("lock xaddl %r17d, (%rbx)", "f0 d5 c0 c1 0b"),
            ("lock btsl $1, (%r20)", "f0 d5 90 ba 2c 24 01"),
        ] {
            assert_eq!(hex(line), bytes, "{line}");
        }
    }

    /// A REX2 prefix is a REX prefix to `data16` too: the 0x66 goes in
    /// front of it. (It was "same type of prefix used twice".)
    #[test]
    fn data16_in_front_of_a_rex2_prefix() {
        for (line, bytes) in [
            ("data16 {rex2} nop", "66 d5 00 90"),
            ("{rex2} data16 nop", "66 d5 00 90"),
            ("data16 {rex2} mov %eax, %ebx", "66 d5 00 89 c3"),
            ("data16 {rex2} addl %eax, %ebx", "66 d5 00 01 c3"),
            ("data16 {rex2} push %rax", "66 d5 00 50"),
            ("data16 addl %r16d, %ebx", "66 d5 40 01 c3"),
            ("data16 addl %eax, (%r16)", "66 d5 10 01 00"),
        ] {
            assert_eq!(hex(line), bytes, "{line}");
        }
        assert_eq!(
            fail_msg("data16 {rex2} addw %ax, %bx"),
            "same type of prefix used twice"
        );
        assert_eq!(
            fail_msg("data16 {rex2} movaps %xmm0, %xmm1"),
            "data size prefix invalid with `movaps'"
        );
    }

    /// Requests and prefix words in either order in front of the
    /// instruction. (A prefix word behind a request was "no such
    /// instruction".)
    #[test]
    fn a_prefix_word_behind_a_request() {
        for (line, bytes) in [
            ("{rex2} lock addl $1, (%rax)", "f0 d5 00 83 00 01"),
            ("{nooptimize} lock addl $1, (%rax)", "f0 83 00 01"),
            ("{nooptimize} rep movsb", "f3 a4"),
            ("{nooptimize} rep stosq", "f3 48 ab"),
            ("{nooptimize} cs mov $1, %rax", "2e 48 c7 c0 01 00 00 00"),
            ("{nooptimize} data16 nop", "66 90"),
            ("{rex2} data16 nop", "66 d5 00 90"),
            ("{rex2} addr32 nop", "67 d5 00 90"),
            ("{rex2} cs nop", "2e d5 00 90"),
            ("{rex2} notrack jmp *%rax", "3e d5 00 ff e0"),
            ("{rex2} rex nop", "d5 00 90"),
            ("{rex2} rex.w nop", "d5 08 90"),
            ("{vex3} cs vaddps (%rax), %xmm1, %xmm2", "2e c4 e1 70 58 10"),
            (
                "{evex} cs vaddps (%rax), %xmm1, %xmm2",
                "2e 62 f1 74 08 58 10",
            ),
            (
                "{evex} addr32 vaddps (%eax), %xmm1, %xmm2",
                "67 62 f1 74 08 58 10",
            ),
            ("{vex} addr32 vaddps (%eax), %xmm1, %xmm2", "67 c5 f0 58 10"),
        ] {
            assert_eq!(hex(line), bytes, "{line}");
        }
    }

    /// `{rex2}` in front of `fwait`, which is the byte 9B: a prefix in
    /// front of an x87 instruction and the instruction on its own.
    #[test]
    fn rex2_in_front_of_fwait() {
        assert_eq!(hex("{rex2} wait"), "d5 00 9b");
        assert_eq!(hex("{rex2} fwait"), "d5 00 9b");
        assert_eq!(hex("{rex2} fsave (%rax)"), "9b d5 00 dd 30");
        assert_eq!(hex("{rex2} fnop"), "d5 00 d9 d0");
    }

    /// With one of `%ah`, `%ch`, `%dh`, `%bh`, which no instruction behind
    /// a REX prefix can name, the request is dropped and the statement is
    /// assembled as written. That is GNU as's rule, and what it does where
    /// it sees the register; behind a number it does not look
    /// (`establish_rex` in tc-i386.c counts its last operand from the
    /// wrong end) and writes `d5 00 b6 05` for the first of these, which
    /// is `mov $5, %sil`. Clang 23.1.5 refuses all of them.
    #[test]
    fn rex2_request_with_a_high_byte_register() {
        for (line, bytes) in [
            ("{rex2} mov $5, %dh", "b6 05"),
            ("{rex2} test $5, %dh", "f6 c6 05"),
            ("{rex2} add $5, %dh", "80 c6 05"),
            ("{rex2} shl $3, %dh", "c0 e6 03"),
            ("{rex2} cmp $5, %ah", "80 fc 05"),
            ("{rex2} or $1, %bh", "80 cf 01"),
            // As GNU as has them.
            ("{rex2} mov %ah, %al", "88 e0"),
            ("{rex2} mov %dh, (%rax)", "88 30"),
            ("{rex2} mov (%rax), %dh", "8a 30"),
            ("{rex2} inc %dh", "fe c6"),
            ("{rex2} shl %cl, %dh", "d2 e6"),
            ("{rex2} movzbl %dh, %eax", "0f b6 c6"),
            ("{rex2} xchg %dh, %al", "86 f0"),
            ("{rex2} setc %dh", "0f 92 c6"),
            ("{rex2} neg %dh", "f6 de"),
        ] {
            assert_eq!(hex(line), bytes, "{line}");
        }
        assert_eq!(
            fail_msg("{rex2} mov %dh, %r16b"),
            "can't encode register '%dh' in an instruction requiring REX/REX2 prefix"
        );
    }

    /// A segment word and the segment of a string instruction's operand
    /// are one prefix when they agree. (`fs movsb %fs:(%rsi), %es:(%rdi)`
    /// was `64 64 a4`, and `cs movsb %fs:(%rsi), %es:(%rdi)` `2e 64 a4`.)
    #[test]
    fn a_segment_word_and_a_string_operand_s_segment() {
        assert_eq!(hex("fs movsb %fs:(%rsi), %es:(%rdi)"), "64 a4");
        assert_eq!(hex("fs movsb %ds:(%rsi), %es:(%rdi)"), "64 a4");
        assert_eq!(hex("fs movsb"), "64 a4");
        assert_eq!(hex("cs rep movsb"), "2e f3 a4");
        assert_eq!(hex("movsb %fs:(%rsi), %es:(%rdi)"), "64 a4");
        assert_eq!(
            fail_msg("cs movsb %fs:(%rsi), %es:(%rdi)"),
            "same type of prefix used twice"
        );
    }

    /// `jmpabs` takes no size and no address override: the prefixes are
    /// undefined opcodes in front of it. They were written.
    #[test]
    fn jmpabs_takes_no_override() {
        assert_eq!(
            hex("jmpabs $0x1122334455667788"),
            "d5 00 a1 88 77 66 55 44 33 22 11"
        );
        assert_eq!(
            hex("rex.b jmpabs $0x1122334455667788"),
            "d5 01 a1 88 77 66 55 44 33 22 11"
        );
        assert_eq!(
            hex("cs jmpabs $0x1122334455667788"),
            "2e d5 00 a1 88 77 66 55 44 33 22 11"
        );
        for line in [
            "rex.w jmpabs $0x1122334455667788",
            "rex64 jmpabs $0x1122334455667788",
            "data16 jmpabs $0x1122334455667788",
        ] {
            assert_eq!(
                fail_msg(line),
                "size override not allowed with `jmpabs'",
                "{line}"
            );
        }
        assert_eq!(
            fail_msg("addr32 jmpabs $0x1122334455667788"),
            "address override not allowed with `jmpabs'"
        );
    }

    /// A prefix word in front of a direct branch is written. GNU as 2.47
    /// leaves out all of these but the `cs` and `ds` of a jump ("skipping
    /// prefixes on `call'", a warning); Clang 23.1.5 writes them, and so
    /// does lccc: what the statement says is what is assembled.
    #[test]
    fn prefix_words_on_direct_branches_are_kept() {
        for (line, bytes) in [
            ("cs call foo", "2e e8 00 00 00 00"),
            ("ds call foo", "3e e8 00 00 00 00"),
            ("fs call foo", "64 e8 00 00 00 00"),
            ("fs jmp foo", "64 e9 00 00 00 00"),
            ("fs jne foo", "64 0f 85 00 00 00 00"),
            ("addr32 jmp foo", "67 e9 00 00 00 00"),
            ("addr32 call foo", "67 e8 00 00 00 00"),
            // As GNU as has them.
            ("cs jmp foo", "2e e9 00 00 00 00"),
            ("cs jne foo", "2e 0f 85 00 00 00 00"),
            ("rex64 jmp foo", "48 e9 00 00 00 00"),
            ("rex64 call foo", "48 e8 00 00 00 00"),
        ] {
            assert_eq!(hex(line), bytes, "{line}");
        }
    }
}
