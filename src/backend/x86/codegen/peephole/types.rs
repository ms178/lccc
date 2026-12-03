//! x86-64 peephole optimizer: types, line classification, and utility functions.
//!
//! Contains the core data structures (LineInfo, LineKind, LineStore) and the
//! classify_line function that pre-parses assembly lines into compact metadata
//! for fast pattern matching in the optimization passes.

// ── Pre-parsed line metadata ─────────────────────────────────────────────────

/// Register identifier (0..=15 for GPRs, 255 = unknown/none).
/// Matches the x86 register family numbering.
pub(super) type RegId = u8;
pub(super) const REG_NONE: RegId = 255;
/// Maximum register family ID for general-purpose registers (rax..r15 = 0..15).
/// MMX (16..23) and XMM (24..39) families are recognized by register_family_fast
/// but are not tracked by the global store forwarding pass (which only handles GP
/// register-to-register moves via reg_id_to_name).
pub(super) const REG_GP_MAX: RegId = 15;
/// Family id of `%rax` (GPR integer return register #1).
pub(super) const REG_RAX: RegId = 0;
/// Family id of `%rcx`.
pub(super) const REG_RCX: RegId = 1;
/// Family id of `%rdx` (GPR integer return register #2).
pub(super) const REG_RDX: RegId = 2;
/// Family id of `%rsp`.  Peephole rewrites must never rename, fuse into, or
/// otherwise repurpose the stack pointer, so every such refusal names this
/// constant instead of spelling the literal `4`.
pub(super) const REG_RSP: RegId = 4;
/// Family id of `%rbp`.  Whether it is a frame pointer or a free GPR is a
/// per-function fact (see `rbp_is_gpr_*`); passes that must refuse it outright
/// name this constant instead of the literal `5`.
pub(super) const REG_RBP: RegId = 5;

/// Family id of `%xmm0`/`%ymm0`/`%zmm0`.  Vector register N of any width is
/// family `VEC_FAMILY_BASE + N`, so the sixteen tracked vector registers occupy
/// 24..39.  They are families rather than a separate namespace because the
/// question every pass asks is the same one — "does this line touch this
/// physical register" — and `%ymm2` touching `%xmm2`'s bits is exactly the
/// `%ah`/`%rax` aliasing the GP families already model.
pub(super) const VEC_FAMILY_BASE: RegId = 24;

/// Sentinel value for `rbp_offset` meaning "no %rbp reference" or "multiple/complex references".
pub(super) const RBP_OFFSET_NONE: i32 = i32::MIN;

/// Pre-decoded function-boundary marker for `LineKind::Directive` lines.
///
/// `.cfi_startproc` / `.cfi_endproc` delimit every function the peephole
/// reasons about, and more than forty scan sites (function discovery in
/// `FileLiveness::new`, `function_range`, `CfiIndex::build`, the prologue
/// walkers, ...) used to re-derive the answer with
/// `trimmed(store.get(n)).starts_with(".cfi_startproc")` — a text fetch, a
/// slice and a `memcmp` per line per pass per iteration.  Callgrind on a
/// 40-function mixed TU attributed 1.77 M `starts_with` calls to
/// `FileLiveness::new` alone.  Decoding the mark once in `classify_line`
/// turns every one of those probes into a one-byte integer compare.
///
/// The decode uses the same predicate the scan sites used
/// (`starts_with(".cfi_startproc")` on the comment-free trimmed text), so a
/// directive with arguments (`.cfi_startproc simple`) classifies exactly as
/// before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum CfiMark {
    /// Not a `.cfi_*` directive (including every non-directive line).
    None,
    /// `.cfi_startproc`
    Start,
    /// `.cfi_endproc`
    End,
    /// Any other `.cfi_*` directive (`.cfi_def_cfa_offset`, `.cfi_offset`,
    /// ...): the unwind-bookkeeping lines several passes must step over or
    /// refuse, previously re-identified with `starts_with(".cfi_")`.
    Other,
}

/// Compact classification of a single assembly line.
/// Stored in a parallel array alongside the raw text, so hot loops
/// can check integer fields instead of re-parsing strings.
#[derive(Clone, Copy, Hash, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
pub(super) struct LineInfo {
    pub(super) kind: LineKind,
    /// Pre-parsed extension classification for redundant extension elimination.
    /// Avoids repeated `starts_with`/`ends_with` string comparisons in the hot
    /// `combined_local_pass` loop.
    pub(super) ext_kind: ExtKind,
    /// Byte offset of the first non-space character in the raw line.
    /// Caches `trim_asm` so passes don't repeatedly scan leading whitespace.
    pub(super) trim_start: u16,
    /// Cached result of `has_indirect_memory_access` for `Other` lines.
    /// `false` for all non-`Other` kinds. This avoids repeated byte scans in
    /// `eliminate_dead_stores` and `global_store_forwarding`.
    pub(super) has_indirect_mem: bool,
    /// Pre-parsed %rbp offset for `Other` lines that reference a stack slot
    /// (e.g., `leaq -24(%rbp), %rax`). `RBP_OFFSET_NONE` if no rbp reference,
    /// multiple references, or non-Other kind. This eliminates expensive
    /// `str::contains` checks in `eliminate_dead_stores`.
    pub(super) rbp_offset: i32,
    /// Bitmask of register families referenced in this line.
    /// Bit N set means register family N (0=rax, 1=rcx, ..., 15=r15) appears
    /// somewhere in the line text. Pre-computed during classify_line to eliminate
    /// O(n * patterns) `str::contains` calls in `eliminate_unused_callee_saves`.
    pub(super) reg_refs: u16,
    /// When true, this instruction must not be removed or modified by any
    /// peephole pass. Used for parameter pre-stores (movq %arg_reg, %callee_saved)
    /// that must survive across function calls.
    pub(super) pinned: bool,
    /// Cached answer to the liveness pass's structural-line predicate, derived
    /// from `kind` and the trimmed text. It is maintained by `classify_line`,
    /// `replace_line`, `mark_nop` and [`LineInfo::set_kind`]; any other kind
    /// mutation must use `set_kind` to keep it correct.
    pub(super) structural: bool,
    /// For `LineKind::Directive` only: whether a window may step over this line
    /// (see [`crate::backend::peephole_common::inert_directive`]). Computed once
    /// at classification so the barrier test in the hot loop stays integer-only
    /// and no pass can re-derive the law -- or mis-derive it.
    pub(super) inert_dir: bool,
    /// True when this line is (part of) a C `volatile` access, marked by
    /// `pin_volatile_access_regions`. The line stays `pinned` (no pass may
    /// delete, reuse, reorder or rewrite it), but the flag lets
    /// `fold_memory_rmw` recognize a volatile load/op/store sequence and
    /// fuse it into the single memory RMW instruction that performs
    /// exactly the one read and one write the abstract machine requires --
    /// the form GCC emits for `h += 3` on a volatile object. The adjacent
    /// direct load-to-ALU fold may also transfer this protection to its single
    /// surviving read after proving equal width and a dead load temporary.
    pub(super) volatile_access: bool,
    /// For `LineKind::Directive` only: whether this line is a
    /// `.cfi_startproc` / `.cfi_endproc` function boundary.  Decoded once at
    /// classification so function discovery is an integer scan (see
    /// [`CfiMark`]).
    pub(super) cfi: CfiMark,
}

// Every pass streams `LineInfo` through its inner loop and the liveness solver
// copies it by value. The record must stay within one 24-byte word: the fields
// fit in the existing padding (`LineKind` is 8 bytes, `RegId` is `u8`), and a
// growth past that is a build failure rather than a silent bandwidth loss.
const _: () = assert!(std::mem::size_of::<LineInfo>() <= 24);

/// What kind of assembly line this is, with pre-extracted fields for the
/// patterns we care about.
///
/// `PartialEq`/`Hash` stay DERIVED on purpose: an attempt to route `eq`
/// through [`LineKind::pack`] (one integer compare, injectivity-proven)
/// measured 16x WORSE under the fastbuild profile — opt-level 1 does not
/// inline the packing match, while the derived `eq`'s discriminant
/// short-circuit is nearly free (Callgrind big40 -O1: 30M → 498M Ir on
/// `eq` alone).  `pack` exists for [`LineInfo::digest_words`], where the
/// whole word is wanted anyway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum LineKind {
    Nop,   // Deleted line (marked via LineInfo only)
    Empty, // Blank line

    /// `movX %reg, offset(%rbp)` – store register to stack slot
    StoreRbp {
        reg: RegId,
        offset: i32,
        size: MoveSize,
    },
    /// `movX offset(%rbp), %reg` or `movslq offset(%rbp), %reg` – load from stack slot
    LoadRbp {
        reg: RegId,
        offset: i32,
        size: MoveSize,
    },
    /// Scalar-FP / SSE stack store (`movsd|movss|movq|movd %xmmN, slot`) —
    /// same slot semantics as StoreRbp; kept separate because the XMM
    /// family ids (24-39) do not fit the GP reg_refs bitmask and the
    /// GP-oriented passes must not treat an XMM store as a GP def/use.
    StoreXmmRbp {
        offset: i32,
        size: MoveSize,
    },
    /// Scalar-FP / SSE stack load (`movsd|movss|movq|movd slot, %xmmN`).
    LoadXmmRbp {
        offset: i32,
        size: MoveSize,
    },

    /// `movq %reg, %reg` – self-move (pre-classified to avoid string ops in hot loop)
    SelfMove,

    Label,       // `name:`
    Jmp,         // `jmp label`
    JmpIndirect, // `jmpq *%rax` or `jmp __x86_indirect_thunk_rax`
    CondJmp,     // `je`/`jne`/`jl`/... label
    Call,        // `call ...`
    Ret,         // `ret`
    Push {
        reg: RegId,
    }, // `pushq %reg`
    Pop {
        reg: RegId,
    }, // `popq %reg`
    SetCC {
        reg: RegId,
    }, // `setCC %reg` (byte register; reg is family ID)
    Cmp,         // `cmpX`/`testX`/`ucomis*`
    Directive,   // Lines starting with `.`

    /// Everything else (regular instructions).
    /// `dest_reg` is the pre-parsed destination register family (REG_NONE if unknown).
    /// This allows fast register-modification checks without re-parsing.
    Other {
        dest_reg: RegId,
    },

    /// A line inside a `#APP`/`#NO_APP` inline-asm region. User-authored
    /// assembly is OPAQUE: it may be a deliberate length template (kernel
    /// ALTERNATIVE()), a patch site (jump labels, static_call), or have any
    /// side effect. No pass may remove, rewrite, or reason about it. Marked
    /// pinned with all reg_refs set and has_indirect_mem=true so every
    /// conservative fallback path treats it as clobbering everything.
    InlineAsm,
}

impl LineKind {
    /// Injective 64-bit packing: discriminant in bits 56..64, variant
    /// payload (register family, move size, frame offset) below.  Every
    /// payload fits 48 bits (`reg: u8`, `size: u8`, `offset: i32`), so
    /// distinct values pack to distinct words and equal values pack
    /// equally — the lossless-key property the liveness memo digest
    /// ([`LineInfo::digest_words`]) relies on, oracle-tested in
    /// `pack_is_injective_and_eq`.
    ///
    /// The match is exhaustive WITHOUT a wildcard on purpose: adding a
    /// variant (or a payload field — the braces destructure fully) fails
    /// compilation here instead of silently packing lossily.
    #[inline]
    pub(super) fn pack(self) -> u64 {
        #[inline]
        fn rbp(d: u64, reg: RegId, offset: i32, size: MoveSize) -> u64 {
            (d << 56) | (reg as u64) | ((size as u64) << 8) | ((offset as u32 as u64) << 16)
        }
        match self {
            LineKind::Nop => 0 << 56,
            LineKind::Empty => 1 << 56,
            LineKind::StoreRbp { reg, offset, size } => rbp(2, reg, offset, size),
            LineKind::LoadRbp { reg, offset, size } => rbp(3, reg, offset, size),
            LineKind::StoreXmmRbp { offset, size } => rbp(4, 0, offset, size),
            LineKind::LoadXmmRbp { offset, size } => rbp(5, 0, offset, size),
            LineKind::SelfMove => 6 << 56,
            LineKind::Label => 7 << 56,
            LineKind::Jmp => 8 << 56,
            LineKind::JmpIndirect => 9 << 56,
            LineKind::CondJmp => 10 << 56,
            LineKind::Call => 11 << 56,
            LineKind::Ret => 12 << 56,
            LineKind::Push { reg } => (13 << 56) | reg as u64,
            LineKind::Pop { reg } => (14 << 56) | reg as u64,
            LineKind::SetCC { reg } => (15 << 56) | reg as u64,
            LineKind::Cmp => 16 << 56,
            LineKind::Directive => 17 << 56,
            LineKind::Other { dest_reg } => (18 << 56) | dest_reg as u64,
            LineKind::InlineAsm => 19 << 56,
        }
    }
}

/// Pre-parsed classification of what kind of extension/operation an instruction performs.
/// Used by the redundant extension elimination pass to avoid repeated string comparisons
/// in the hot combined_local_pass loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ExtKind {
    /// Not an extension or producer recognized for the extension elimination pass
    None,
    /// movzbq %al, %rax (or similar zero-extend of %al to %rax)
    MovzbqAlRax,
    /// movzwq %ax, %rax
    MovzwqAxRax,
    /// movsbq %al, %rax
    MovsbqAlRax,
    /// movslq %eax, %rax
    MovslqEaxRax,
    /// movl %eax, %eax (zero-extend of lower 32 bits)
    MovlEaxEax,
    /// cltq instruction
    Cltq,
    /// Producer that writes to %rax with movzbq
    ProducerMovzbqToRax,
    /// Producer that writes to %rax with movzwq
    ProducerMovzwqToRax,
    /// Producer that writes to %rax with movsbq
    ProducerMovsbqToRax,
    /// Producer that writes to %rax with movswq
    ProducerMovswqToRax,
    /// Producer that writes to %rax with movslq
    ProducerMovslqToRax,
    /// Producer: movq $const, %rax
    ProducerMovqConstRax,
    /// Producer: 32-bit arithmetic op (addl, subl, imull, andl, orl, xorl, shll, shrl)
    ProducerArith32,
    /// Producer: movl to %eax
    ProducerMovlToEax,
    /// Producer: movzbl to %eax or movzbq to %rax
    ProducerMovzbToEax,
    /// Producer: movzwl to %eax or movzwq to %rax
    ProducerMovzwToEax,
    /// Producer: divl or idivl %ecx
    ProducerDiv32,
    /// Producer: movq %REG, %rax (64-bit register-to-rax copy, REG != rax).
    /// Used for fusion: `movq %REG, %rax; movl %eax, %eax` -> `movl %REGd, %eax`.
    ProducerMovqRegToRax,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[expect(clippy::upper_case_acronyms)] // x86 mnemonic suffix conventions (SLQ = movslq)
pub(super) enum MoveSize {
    Q,   // movq  (64-bit)
    L,   // movl  (32-bit)
    W,   // movw  (16-bit)
    B,   // movb  (8-bit)
    SLQ, // movslq (sign-extend 32->64)
    SD,  // movsd (scalar double, 8 bytes)
    SS,  // movss (scalar single, 4 bytes)
    /// A 16-byte vector move between an XMM register and a frame slot:
    /// `movdqu`, `movups` or `movdqa` (and their VEX `v`-forms). Modeled
    /// because a 16-byte slot store followed by a 16-byte slot load is the
    /// dominant SSE round trip that codegen emits for an `__m128` that
    /// briefly leaves its register, and forwarding it is the difference
    /// between two instructions and five.
    DQ,
    /// A 32-byte vector move between a YMM register and a frame slot (the
    /// VEX packed spellings with a `%ymm` operand). Modeled so the
    /// byte-range passes see the true 32-byte extent — as `Other` lines
    /// these moves registered a conservative READ of their own slot and
    /// the never-read elimination could never delete a dead `%ymm`
    /// return-buffer or argument-home store. Store forwarding maps a QQ
    /// slot to the register that filled it and serves a 32-byte reload
    /// with the 256-bit register move, which zeroes bits 256..MAXVL as the
    /// load does (`gsf_forward_ymm_reload`); the pair-fusion relays stay
    /// at 16 bytes and below (`xmm_mnemonic` has no QQ arm).
    QQ,
}

impl MoveSize {
    pub(super) fn mnemonic(self) -> &'static str {
        match self {
            MoveSize::Q => "movq",
            MoveSize::L => "movl",
            MoveSize::W => "movw",
            MoveSize::B => "movb",
            MoveSize::SLQ => "movslq",
            MoveSize::SD => "movsd",
            MoveSize::SS => "movss",
            MoveSize::DQ => "movdqu",
            // Only the VEX spelling can encode a 32-byte move.
            MoveSize::QQ => "vmovdqu",
        }
    }

    /// Return the number of bytes this move size covers.
    pub(super) fn byte_size(self) -> i32 {
        match self {
            MoveSize::Q | MoveSize::SD => 8,
            MoveSize::L | MoveSize::SLQ | MoveSize::SS => 4,
            MoveSize::W => 2,
            MoveSize::B => 1,
            MoveSize::DQ => 16,
            MoveSize::QQ => 32,
        }
    }
}

pub(super) use crate::backend::peephole_common::is_debug_marker_directive;

impl LineInfo {
    #[inline]
    pub(super) fn is_nop(self) -> bool {
        self.kind == LineKind::Nop
    }

    /// The original liveness structural-line predicate, evaluated once while
    /// classifying a line instead of re-reading its text in every solve.
    #[inline]
    fn structural_for(self, text: &str) -> bool {
        if self.is_nop() {
            return false;
        }
        match self.kind {
            LineKind::Label
            | LineKind::Jmp
            | LineKind::CondJmp
            | LineKind::JmpIndirect
            | LineKind::Call
            | LineKind::Ret
            | LineKind::InlineAsm => true,
            LineKind::Directive => ![".cfi_", ".loc ", ".p2align ", ".balign ", ".align "]
                .iter()
                .any(|prefix| text.starts_with(prefix)),
            _ => text.starts_with('#'),
        }
    }

    /// Change this line's kind in place and keep the cached `structural` bit
    /// consistent with it.  Every in-place kind mutation must go through here:
    /// a bare `info.kind = ...` leaves `structural` describing the old kind,
    /// and a stale `true` silently turns a non-barrier into a liveness barrier
    /// (or a stale `false` hides one).  `trimmed` must be
    /// `self.trimmed(line)` for the line this info describes.
    #[inline]
    pub(super) fn set_kind(&mut self, kind: LineKind, trimmed: &str) {
        self.kind = kind;
        self.structural = self.structural_for(trimmed);
    }

    /// True for a live (non-nop) `.cfi_startproc` line.  The nop check is
    /// folded in because every converted scan site paired the two tests; a
    /// deleted line must never open a function.
    #[inline]
    pub(super) fn is_cfi_start(self) -> bool {
        self.cfi == CfiMark::Start && self.kind != LineKind::Nop
    }

    /// True for a live (non-nop) `.cfi_endproc` line (see [`is_cfi_start`]).
    ///
    /// [`is_cfi_start`]: LineInfo::is_cfi_start
    #[inline]
    pub(super) fn is_cfi_end(self) -> bool {
        self.cfi == CfiMark::End && self.kind != LineKind::Nop
    }

    /// True for a live line of the `.cfi_*` directive family (the integer
    /// form of `trimmed(..).starts_with(".cfi_")`).
    #[inline]
    pub(super) fn is_cfi_dir(self) -> bool {
        self.cfi != CfiMark::None && self.kind != LineKind::Nop
    }
    /// True when a locality window may step over this line entirely: a nop or an
    /// inert directive. The "next real instruction" walkers use it, so a line a
    /// window may not span is also a line they may not skip on the way to the
    /// one after it -- the two laws cannot drift again.
    #[inline]
    pub(super) fn is_steppable(self) -> bool {
        self.is_nop() || (self.kind == LineKind::Directive && self.inert_dir)
    }

    /// An inert directive that carries no unwind state: debug attribution
    /// (`.loc`/`.file`/`.line`), symbol bookkeeping (`.size`/`.type`/`.globl`)
    /// and fill-less alignment hints.
    ///
    /// The push/pop scans use this to find the `.cfi_` adjustment that
    /// annotates a `pop`: the adjustment may sit one *debug* line further down,
    /// and stopping at the `.loc` instead would hide it. Every `.cfi_*`
    /// directive is excluded, because those are exactly what the scan is
    /// looking for.
    #[inline]
    pub(super) fn is_unwind_inert_directive(self, text: &str) -> bool {
        self.kind == LineKind::Directive && self.inert_dir && !text.starts_with(".cfi_")
    }

    #[inline]
    pub(super) fn is_barrier(self) -> bool {
        // A directive blocks a window unless it emits and references nothing
        // (see `is_steppable`). An unconditional arm would be sound, but it would
        // cost every `-g` window its locality at the first `.loc`. The reciprocal
        // error (no directive blocks at all) is unsound across `.long .L1-.` jump
        // tables and `.p2align ,0xcc`.
        (self.kind == LineKind::Directive && !self.inert_dir)
            || matches!(
                self.kind,
                LineKind::Label | LineKind::Call | LineKind::Jmp | LineKind::JmpIndirect |
            LineKind::CondJmp | LineKind::Ret |
            // ms178: push/pop (incl. pushfq/popfq with REG_NONE) read/write the
            // stack and adjust %rsp. Treating them as barriers keeps every
            // offset-tracking pass sound in their presence. The codegen keeps
            // logical slot offsets consistent across pushfq/popfq, but the
            // barrier only costs a little optimization locality, never
            // correctness.
            LineKind::Push { .. } | LineKind::Pop { .. } |
            // Inline asm is opaque (outputs/clobbers may redefine any register,
            // memory may be written through any pointer).  Making it a barrier
            // keeps every copy/slot/flag-tracking pass sound without each pass
            // having to know the kind (three of them did not: store_forwarding,
            // copy_propagation and `writes_family`).
            LineKind::InlineAsm
            )
    }
    #[inline]
    pub(super) fn is_push(self) -> bool {
        matches!(self.kind, LineKind::Push { .. })
    }

    /// The instruction text of `line`: leading indentation removed via the
    /// cached offset, trailing blanks already gone because the store removed
    /// them.
    ///
    /// The trailing-blank story is load-bearing, not cosmetic.  Passes derive
    /// operands by slicing this text (`&t[dest_token.len()..]`,
    /// `split_once(", ")`, `ends_with(reg_name)`), and a line that carries
    /// trailing blanks shifts every one of those boundaries: with four blanks
    /// after `movq (%rcx), %rax` the address-copy fold stopped firing, and a
    /// label spelled `f: ` stopped classifying as a label because the classifier
    /// reads the LAST byte to find the colon.  Trailing whitespace is
    /// semantically neutral in every assembly syntax GAS accepts, so no pass may
    /// observe it.
    ///
    /// It is removed once, where text enters the store: `LineStore::new`
    /// shortens every span past its trailing blanks and `LineStore::replace`
    /// truncates them from the replacement (both calling
    /// `peephole_common::line_len_without_trailing_blanks`), and those two are
    /// the store's only writers — its whole API is `new`, `get`, `len`,
    /// `replace`.  Every `&str` a pass can hold therefore came through one of
    /// them, and all 473 call sites of this accessor pass `store.get(..)`,
    /// directly or through a local bound to it.
    ///
    /// Trimming a second time per access is unreachable work in the peephole's
    /// innermost loop, and it measured: on `mm/page_alloc.c` (7764 lines, kernel
    /// flags, order-rotated interleaved medians) `str::trim_end` here cost 7.8 s
    /// of a 33 s compile (+24%), because it decodes UTF-8 backwards through a
    /// `char::is_whitespace` predicate; the ASCII byte-scan replacement still
    /// cost 1.9 s (+6%).  With the trim at the store only, the compile is back
    /// to baseline (33.3 s) and the emitted object is byte-identical, down to
    /// the boot image's sha256.
    ///
    /// Two things keep that argument honest rather than hopeful.
    /// `peephole_common`'s `the_store_never_hands_a_pass_trailing_whitespace`
    /// pins the store side under all seven paddings, CRLF included, across
    /// `new`, `get`, `build_result` and `replace`; and the `debug_assert` below
    /// names the store as the only legal source, so a future caller handing this
    /// accessor text from anywhere else fails instead of silently reintroducing
    /// the sensitivity `passes/whitespace_invariance.rs` exists to forbid.
    /// (`fastbuild` inherits `release`, so `debug_assertions` are off in the
    /// shipped profile and the test, not the assert, is the load-bearing guard.)
    #[inline]
    pub(super) fn trimmed<'a>(&self, line: &'a str) -> &'a str {
        debug_assert!(
            crate::backend::peephole_common::line_len_without_trailing_blanks(line.as_bytes())
                == line.len(),
            "trimmed() got text with trailing blanks {line:?}: line text must come from \
             LineStore, which strips them at new()/replace()"
        );
        let start = self.trim_start as usize;
        if start >= line.len() {
            // Line was replaced with shorter/empty text after classification
            line.trim_ascii()
        } else {
            &line[start..]
        }
    }
}

impl LineInfo {
    /// The complete semantic state of this line as three words, for the
    /// liveness memo key (`passes::liveness::hash_function`).  The
    /// previous key hashed the struct field-by-field through `FxHasher`
    /// (a non-inlined derive walk: 1.57% of all compile instructions on
    /// the 40-function mixed TU); these words are a LOSSLESS packing —
    /// strictly more separating than any hash of the same fields — at the
    /// cost of three inlined shifts-and-ors.
    ///
    /// The destructuring is exhaustive on purpose: a new `LineInfo` field
    /// fails compilation here instead of silently escaping the memo key
    /// (a field the key misses would let two semantically different
    /// functions share one cached liveness answer — a miscompile, not a
    /// slowdown).
    #[inline]
    pub(super) fn digest_words(&self) -> [u64; 3] {
        let LineInfo {
            kind,
            ext_kind,
            trim_start,
            has_indirect_mem,
            rbp_offset,
            reg_refs,
            pinned,
            structural,
            inert_dir,
            volatile_access,
            cfi,
        } = *self;
        [
            kind.pack(),
            (ext_kind as u64)
                | ((cfi as u64) << 8)
                | ((trim_start as u64) << 16)
                | ((reg_refs as u64) << 32)
                | ((has_indirect_mem as u64) << 48)
                | ((pinned as u64) << 49)
                | ((inert_dir as u64) << 50)
                | ((volatile_access as u64) << 51)
                | ((structural as u64) << 52),
            rbp_offset as u32 as u64,
        ]
    }
}

// ── Line parsing ─────────────────────────────────────────────────────────────

/// Helper to construct a LineInfo with default ext_kind and has_indirect_mem.
#[inline]
pub(super) fn line_info(kind: LineKind, ts: u16) -> LineInfo {
    LineInfo {
        kind,
        ext_kind: ExtKind::None,
        trim_start: ts,
        has_indirect_mem: false,
        rbp_offset: RBP_OFFSET_NONE,
        reg_refs: 0,
        pinned: false,
        structural: false,
        inert_dir: false,
        volatile_access: false,
        cfi: CfiMark::None,
    }
}

/// Build a `LineInfo` for a `Cmp`/`test`/`ucomis` line, populating the
/// memory-operand caches (`has_indirect_mem`, `rbp_offset`) that the other
/// `line_info*` constructors fill for `Other` lines. Without these, a compare
/// with a stack operand such as `cmpl 40(%rsp), %eax` would be invisible to the
/// dead-store pass, which would then wrongly delete the store feeding it.
#[inline]
pub(super) fn cmp_line_info(ts: u16, s: &str, sb: &[u8]) -> LineInfo {
    let has_indirect = has_indirect_memory_access(s);
    let rbp_off = if has_indirect {
        RBP_OFFSET_NONE
    } else {
        parse_rbp_offset(s)
    };
    let reg_refs = scan_register_refs(sb);
    LineInfo {
        kind: LineKind::Cmp,
        ext_kind: ExtKind::None,
        trim_start: ts,
        has_indirect_mem: has_indirect,
        rbp_offset: rbp_off,
        reg_refs,
        pinned: false,
        structural: false,
        inert_dir: false,
        volatile_access: false,
        cfi: CfiMark::None,
    }
}

/// Build a `LineInfo` for a scalar-FP / SSE frame-slot move
/// (`StoreXmmRbp` / `LoadXmmRbp`).
///
/// These lines used to be classified as `Other`, which populated the
/// memory-operand caches (`rbp_offset`, `has_indirect_mem`) and the GP
/// `reg_refs` bitmask (the `%rbp`/`%rsp` base). Every slot-tracking pass that
/// reaches an XMM slot move through a generic `_ =>` arm — windowed
/// dead-store elimination, frame compaction, store forwarding's range
/// invalidation, the `%rbp`-as-data-register escape checks — depends on
/// those caches. Constructing the new kinds with the bare `line_info` helper
/// left them empty, so a GP store feeding `movss slot, %xmmN` was deleted as
/// dead (gcc.c-torture 20000605-1.c, pr47538.c, pr59229.c, pr109938.c,
/// pr109986.c, 20021120-1.c at -O0; 920428-2.c/pr37573.c at -O1;
/// 20060420-1.c at -O2/-O3). Same contract as `cmp_line_info`.
#[inline]
pub(super) fn xmm_slot_line_info(kind: LineKind, ts: u16, s: &str, sb: &[u8]) -> LineInfo {
    debug_assert!(matches!(
        kind,
        LineKind::StoreXmmRbp { .. } | LineKind::LoadXmmRbp { .. }
    ));
    let has_indirect = has_indirect_memory_access(s);
    let rbp_off = if has_indirect {
        RBP_OFFSET_NONE
    } else {
        parse_rbp_offset(s)
    };
    LineInfo {
        kind,
        ext_kind: ExtKind::None,
        trim_start: ts,
        has_indirect_mem: has_indirect,
        rbp_offset: rbp_off,
        reg_refs: scan_register_refs(sb),
        pinned: false,
        structural: false,
        inert_dir: false,
        volatile_access: false,
        cfi: CfiMark::None,
    }
}

/// `lccc_tls_call x`: the call half of a TLS-descriptor access, an opaque
/// pseudo that `lower_tls_call_markers` turns into `call *x@TLSCALL(%rax)`
/// after the peephole. It is classified as a %rax-only `Other` (register
/// effects), but it executes a real `call`, so every pass that reasons about
/// the frame's call-site alignment must count it as a call (see
/// `remove_dead_leaf_frame`).
pub(super) fn is_tls_descriptor_call(text: &str) -> bool {
    text.starts_with("lccc_tls_call ")
}

/// The base-register bit of a GP stack-slot move's memory operand.
///
/// `parse_store_to_rbp_str`/`parse_load_from_rbp_str` accept exactly two
/// operand shapes, `disp(%rbp)` and `disp(%rsp)` (the frameless layout), so
/// the base is whichever of the two the line spells. Hard-coding the rbp bit
/// for both — the historical behaviour — made every `%rsp`-slot spill and
/// reload "mention" `%rbp`: in a frameless function where `%rbp` is an
/// allocated GPR, liveness then saw a phantom read of it at every spill,
/// pinned the value live across whole loops, and blocked every fold and
/// dead-write retirement on it (`zlib_ng_adler32_combine` kept a
/// `movzbl %r15b, %ebp; movb %bpl, …` pair that the same code folds when
/// the value lands in `%r13`). The over-approximation was never unsound,
/// only blinding; the `%rsp` bit is what the generic scanner reports for
/// the same operand (`leaq 8(%rsp), %rbp` → rsp|rbp).
#[inline]
fn slot_base_bit(s: &str) -> u16 {
    if s.contains("(%rsp)") {
        1u16 << 4
    } else {
        1u16 << 5
    }
}

/// Helper to construct a LineInfo with default ext_kind but pre-scanned reg_refs.
#[inline]
pub(super) fn line_info_with_regs(kind: LineKind, ts: u16, reg_refs: u16) -> LineInfo {
    LineInfo {
        kind,
        ext_kind: ExtKind::None,
        trim_start: ts,
        has_indirect_mem: false,
        rbp_offset: RBP_OFFSET_NONE,
        reg_refs,
        pinned: false,
        structural: false,
        inert_dir: false,
        volatile_access: false,
        cfi: CfiMark::None,
    }
}

/// Helper to construct a LineInfo with a specific ext_kind.
#[inline]
pub(super) fn line_info_ext(kind: LineKind, ext: ExtKind, ts: u16) -> LineInfo {
    LineInfo {
        kind,
        ext_kind: ext,
        trim_start: ts,
        has_indirect_mem: false,
        rbp_offset: RBP_OFFSET_NONE,
        reg_refs: 0,
        pinned: false,
        structural: false,
        inert_dir: false,
        volatile_access: false,
        cfi: CfiMark::None,
    }
}

/// A directive line, with the shared steppability verdict cached.
fn directive_line_info(text: &str, ts: u16) -> LineInfo {
    let mut info = line_info(LineKind::Directive, ts);
    info.inert_dir = crate::backend::peephole_common::inert_directive(text);
    // Same predicate the per-pass scans used before the mark existed: a
    // prefix match on the comment-free trimmed text, so `.cfi_startproc
    // simple` still opens a function.  `.cfi_endproc` has no argument form,
    // but the prefix match keeps the conversion observationally exact.
    info.cfi = if let Some(rest) = text.strip_prefix(".cfi_") {
        if rest.starts_with("startproc") {
            CfiMark::Start
        } else if rest.starts_with("endproc") {
            CfiMark::End
        } else {
            CfiMark::Other
        }
    } else {
        CfiMark::None
    };
    info
}

/// Instruction prefixes GAS accepts as separate words before a mnemonic.
const INSN_PREFIXES: &[&str] = &[
    "lock", "rep", "repe", "repz", "repne", "repnz", "notrack", "bnd", "xacquire", "xrelease",
    "cs", "ds", "es", "fs", "gs", "ss", "data16", "data32", "addr16", "addr32", "rex32", "rex64",
];

fn is_insn_prefix(word: &str) -> bool {
    (2..=8).contains(&word.len()) && INSN_PREFIXES.iter().any(|p| word.eq_ignore_ascii_case(p))
}

/// Split comment-free, leading-trimmed `text` into "had prefix words" and
/// the mnemonic after them (`None`: nothing follows the prefixes). `;`
/// separates like whitespace, as in `lock; addl ...`.
pub(super) fn mnemonic_after_prefixes(text: &str) -> (bool, Option<&str>) {
    let mut words = text
        .split(|c: char| c.is_ascii_whitespace() || c == ';')
        .filter(|w| !w.is_empty());
    let mut had_prefix = false;
    loop {
        match words.next() {
            None => return (had_prefix, None),
            Some(w) if is_insn_prefix(w) => had_prefix = true,
            Some(w) => return (had_prefix, Some(w)),
        }
    }
}

pub(super) use crate::backend::x86_common::RETURN_THUNK_JUMP;

/// Whether the trimmed line `t` returns to the caller and pops nothing but
/// the return address: `ret`, or the jump to the thunk that does it
/// ([`RETURN_THUNK_JUMP`], classified [`LineKind::Ret`] like the `ret`).
#[inline]
pub(super) fn is_plain_return(t: &str) -> bool {
    matches!(t, "ret" | "retq") || t == RETURN_THUNK_JUMP
}

/// True for a mnemonic that transfers control or traps: after it, a linear
/// scan of the following lines no longer follows execution.
pub(super) fn is_control_transfer_mnemonic(mnemonic: &str) -> bool {
    const HEADS: &[&str] = &[
        "j", "loop", "call", "ret", "lret", "lcall", "ljmp", "iret", "int", "syscall", "sysenter",
        "sysexit", "sysret", "xbegin", "xabort", "ud0", "ud1", "ud2", "hlt", "icebp", "rsm",
        "bound", "vmcall", "vmmcall", "vmlaunch", "vmresume",
    ];
    HEADS.iter().any(|head| {
        mnemonic
            .get(..head.len())
            .is_some_and(|word| word.eq_ignore_ascii_case(head))
    })
}

/// True for comment-free, leading-trimmed `s` that is a control transfer
/// behind prefix words (`notrack jmp *%rax`, `bnd ret`, `rep ret`).
///
/// Such a line starts with the prefix, so none of `classify_line`'s
/// recognisers sees its `j`/`call`/`ret`: as `Other` it would be a non-branch
/// that every pass assumes falls through, hiding the edge it takes. LCCC's
/// codegen emits none outside `#APP` regions, but hand-written and future
/// emitter text can. It is classified exactly as opaque as inline asm:
/// pinned, so no rewrite can drop a CET `notrack`, and reading every
/// register, which keeps backward liveness sound for any hidden successor
/// (everything is live before it, whatever its edge reaches). The first-word
/// test keeps the common, unprefixed line to one short scan.
fn is_prefixed_control_transfer(s: &str) -> bool {
    let sb = s.as_bytes();
    let word_end = sb
        .iter()
        .position(|&c| c == b' ' || c == b'\t' || c == b';')
        .unwrap_or(sb.len());
    word_end < sb.len()
        && is_insn_prefix(&s[..word_end])
        && matches!(mnemonic_after_prefixes(s), (true, Some(m)) if is_control_transfer_mnemonic(m))
}

/// The classification of a line no pass may rewrite or reason through:
/// inline asm (`#APP` regions) and a prefixed control transfer. It reads
/// every register and memory and is pinned.
pub(super) fn opaque_line_info(ts: u16) -> LineInfo {
    LineInfo {
        kind: LineKind::InlineAsm,
        ext_kind: ExtKind::None,
        trim_start: ts,
        has_indirect_mem: true,
        rbp_offset: RBP_OFFSET_NONE,
        reg_refs: u16::MAX,
        pinned: true,
        structural: true,
        // Not a directive line; the field is only read for
        // `LineKind::Directive`, and false is the fail-closed value.
        inert_dir: false,
        volatile_access: false,
        cfi: CfiMark::None,
    }
}

/// Parse one assembly line into a `LineInfo`, including its structural bit.
/// All parser fast paths stay in `classify_line_inner`; this wrapper computes
/// the extra derived property exactly once from the same trimmed line text.
pub(super) fn classify_line(raw: &str) -> LineInfo {
    let mut info = classify_line_inner(raw);
    let text = raw.get(info.trim_start as usize..).unwrap_or(raw);
    info.structural = info.structural_for(text);
    info
}

fn classify_line_inner(raw: &str) -> LineInfo {
    let b = raw.as_bytes();

    // Compute trim offset once and cache it
    let trim_start = compute_trim_offset(b);
    debug_assert!(
        trim_start <= u16::MAX as usize,
        "assembly line with >65535 leading spaces"
    );
    // Parse the trailing-trimmed text: every recognizer below reads the END of
    // the line (the label colon, the destination operand, the instruction
    // suffix), so a trailing blank or a CRLF file's `\r` would otherwise decide
    // the classification.  `LineStore` strips trailing blanks from the text it
    // hands out and `LineInfo::trimmed` slices that text unchanged, so this uses
    // the same helper: a pass sees exactly the text that was classified, even
    // when what is being classified did not come from the store.
    let lead = &raw[trim_start..];
    let s =
        &lead[..crate::backend::peephole_common::line_len_without_trailing_blanks(lead.as_bytes())];
    let ts = trim_start as u16;

    // A trailing comment is not part of the line's syntax, but the decisions
    // below read the last byte: without cutting it, `.long 4  # note:` ends in
    // ':' and is classified as a *label* -- wrong for every pass that keys off
    // `LineKind`, and wrong in the other direction too (labels always block a
    // window, inert directives need not).
    let s = &s[..crate::backend::peephole_common::line_len_without_trailing_comment(s.as_bytes())];
    let sb = s.as_bytes();

    if sb.is_empty() {
        return line_info(LineKind::Empty, ts);
    }

    let first = sb[0];
    let last = sb[sb.len() - 1];

    // Label: ends with ':'
    if last == b':' {
        return line_info(LineKind::Label, ts);
    }

    // Directive: starts with '.'
    if first == b'.' {
        return directive_line_info(s, ts);
    }

    // `lccc_tls_call x`, the TLS-descriptor call of a dynamic TLS access
    // (codegen globals.rs). By the TLSDESC ABI it reads and writes %rax
    // (descriptor in, offset out) and preserves EVERY other register, so it
    // must not be a `Call`: the passes model a call as clobbering the
    // caller-saved set, and dead-write elimination once deleted
    // `imull $10,%r10d,%r10d` whose result the codegen correctly kept in %r10
    // across the descriptor call (static TLS `sl*10+gl` returned 11, not 56).
    // Nor may it be an operand-less unknown: %rax must be visible as its
    // input and output to every pass, not only inside the volatile region.
    // Pinned: the linker relaxes only the exact `leaq x@tlsdesc(%rip),%rax` /
    // `call *x@tlscall(%rax)` pair, and %rax is the ABI argument.
    if first == b'l' && is_tls_descriptor_call(s) {
        let mut info = line_info_with_regs(LineKind::Other { dest_reg: 0 }, ts, 1u16 << 0);
        info.pinned = true;
        info.has_indirect_mem = true;
        return info;
    }

    // Before the recognisers below, which never see a prefixed `j`/`ret`.
    if is_prefixed_control_transfer(s) {
        return opaque_line_info(ts);
    }

    // Scalar-FP / SSE XMM stack moves: classified precisely (offset + byte
    // size) so eliminate_never_read_stores can delete unread FP slots and
    // the read census is exact instead of a conservative 32-byte block.
    // Handled BEFORE the mov fast path (movsd/movss/movd are not 'mov' + a
    // GP-sized suffix) and also for the VEX memory forms (vmovsd/vmovss).
    if first == b'v' && sb.len() >= 7 && sb[1] == b'm' && sb[2] == b'o' && sb[3] == b'v' {
        if let Some((store, offset_str, size)) = parse_fp_slot_move(s) {
            let offset = fast_parse_i32(offset_str);
            return xmm_slot_line_info(
                if store {
                    LineKind::StoreXmmRbp { offset, size }
                } else {
                    LineKind::LoadXmmRbp { offset, size }
                },
                ts,
                s,
                sb,
            );
        }
    }

    // Fast path: only try store/load/self-move/extension parsing if line starts with 'mov' or 'movs'
    if first == b'm' && sb.len() >= 4 && sb[1] == b'o' && sb[2] == b'v' {
        if let Some((store, offset_str, size)) = parse_fp_slot_move(s) {
            let offset = fast_parse_i32(offset_str);
            return xmm_slot_line_info(
                if store {
                    LineKind::StoreXmmRbp { offset, size }
                } else {
                    LineKind::LoadXmmRbp { offset, size }
                },
                ts,
                s,
                sb,
            );
        }
        if let Some((reg_str, offset_str, size)) = parse_store_to_rbp_str(s) {
            let reg = register_family_fast(reg_str);
            // GP stores keep the historical StoreRbp classification.
            // XMM stores (movq %xmmN, slot) get the XMM slot kind — the
            // XMM family ids cannot be represented in the GP reg_refs
            // bitmask, and the GP consumers must not see them as GP.
            if reg <= REG_GP_MAX {
                let offset = fast_parse_i32(offset_str);
                let rr = (1u16 << reg) | slot_base_bit(s);
                return line_info_with_regs(LineKind::StoreRbp { reg, offset, size }, ts, rr);
            }
            if is_xmm_family(reg) {
                let offset = fast_parse_i32(offset_str);
                return xmm_slot_line_info(LineKind::StoreXmmRbp { offset, size }, ts, s, sb);
            }
        }
        if let Some((offset_str, reg_str, size)) = parse_load_from_rbp_str(s) {
            let reg = register_family_fast(reg_str);
            if reg <= REG_GP_MAX {
                let offset = fast_parse_i32(offset_str);
                let ext = if reg == 0 {
                    match size {
                        MoveSize::SLQ => ExtKind::ProducerMovslqToRax,
                        MoveSize::L => ExtKind::ProducerMovlToEax,
                        _ => ExtKind::None,
                    }
                } else {
                    ExtKind::None
                };
                let rr = (1u16 << reg) | slot_base_bit(s);
                let mut info = line_info_ext(LineKind::LoadRbp { reg, offset, size }, ext, ts);
                info.reg_refs = rr;
                return info;
            }
            if is_xmm_family(reg) {
                let offset = fast_parse_i32(offset_str);
                return xmm_slot_line_info(LineKind::LoadXmmRbp { offset, size }, ts, s, sb);
            }
        }
        // Check for self-move: movq %reg, %reg (same src and dst)
        if sb[3] == b'q' && sb.len() >= 6 && sb[4] == b' ' && is_self_move_fast(sb) {
            return line_info(LineKind::SelfMove, ts);
        }
        // Pre-classify extension-related instructions
        let ext = classify_mov_ext(s, sb);
        if ext != ExtKind::None {
            let dest_reg = parse_dest_reg_fast(s);
            let has_indirect = has_indirect_memory_access(s);
            let rbp_off = if has_indirect {
                RBP_OFFSET_NONE
            } else {
                parse_rbp_offset(s)
            };
            let mut info = line_info(LineKind::Other { dest_reg }, ts);
            info.ext_kind = ext;
            info.has_indirect_mem = has_indirect;
            info.rbp_offset = rbp_off;
            info.reg_refs = scan_register_refs(sb);
            return info;
        }
    }

    // Control flow: dispatch on first byte
    if first == b'j' {
        if sb.len() >= 4 && sb[1] == b'm' && sb[2] == b'p' {
            if sb[3] == b' ' {
                // `jmp label` or `jmp __x86_indirect_thunk_rax` or `jmp *%reg`
                if s.contains("indirect_thunk") {
                    // The thunk reads the suffix register through the symbol
                    // name — decode it into the line's reg_refs so every
                    // reg_refs consumer (FileLiveness, dead-write scans,
                    // relay gates) sees the same instruction the CPU does.
                    return line_info_with_regs(
                        LineKind::JmpIndirect,
                        ts,
                        scan_register_refs(sb) | indirect_thunk_refs(s),
                    );
                }
                // `jmp *%rcx` / `jmp *%rax` – indirect jump through register
                if sb.len() > 4 && sb[4] == b'*' {
                    return line_info_with_regs(LineKind::JmpIndirect, ts, scan_register_refs(sb));
                }
                // `-mfunction-return=thunk-extern`: this jump is the return
                // ([`RETURN_THUNK_JUMP`]), not a transfer out of the function.
                if s == RETURN_THUNK_JUMP {
                    return line_info(LineKind::Ret, ts);
                }
                return line_info(LineKind::Jmp, ts);
            }
            if sb[3] == b'q' && sb.len() >= 5 && sb[4] == b' ' {
                // `jmpq *%rax` – computed goto indirect jump
                return line_info_with_regs(LineKind::JmpIndirect, ts, scan_register_refs(sb));
            }
        }
        if is_conditional_jump(s) {
            return line_info(LineKind::CondJmp, ts);
        }
    }

    if first == b'c' {
        if sb.len() >= 4 && sb[1] == b'a' && sb[2] == b'l' && sb[3] == b'l' {
            // `call __x86_indirect_thunk_<reg>` (thunk-extern retpoline):
            // the callee reads the register named by the symbol suffix, not
            // by any %-token of this line.
            let extra = if s.contains("__x86_indirect_thunk_") {
                indirect_thunk_refs(s)
            } else {
                0
            };
            return line_info_with_regs(LineKind::Call, ts, scan_register_refs(sb) | extra);
        }
        // Compare: cmpX
        if sb.len() >= 5 && sb[1] == b'm' && sb[2] == b'p' {
            return cmp_line_info(ts, s, sb);
        }
        // cltq - classify as extension producer
        if s == "cltq" {
            let mut info = line_info_ext(LineKind::Other { dest_reg: 0 }, ExtKind::Cltq, ts);
            info.reg_refs = 1u16 << 0; // implicitly references rax
            return info;
        }
    }

    if first == b'r' && s == "ret" {
        return line_info(LineKind::Ret, ts);
    }

    // Test instructions
    if first == b't' && sb.len() >= 5 && sb[1] == b'e' && sb[2] == b's' && sb[3] == b't' {
        return cmp_line_info(ts, s, sb);
    }

    // ucomis* instructions
    if first == b'u' && (s.starts_with("ucomisd ") || s.starts_with("ucomiss ")) {
        return cmp_line_info(ts, s, sb);
    }

    // Push / Pop (extract register for fast checks)
    if first == b'p' {
        if let Some(rest) = s.strip_prefix("pushq ") {
            let reg = register_family_fast(rest.trim_ascii());
            // Only use reg for bitmask if it's a GP register; otherwise use full scan
            let rr = if reg <= REG_GP_MAX {
                1u16 << reg
            } else {
                scan_register_refs(sb)
            };
            return line_info_with_regs(LineKind::Push { reg }, ts, rr);
        }
        if let Some(rest) = s.strip_prefix("popq ") {
            let reg = register_family_fast(rest.trim_ascii());
            let rr = if reg <= REG_GP_MAX {
                1u16 << reg
            } else {
                scan_register_refs(sb)
            };
            return line_info_with_regs(LineKind::Pop { reg }, ts, rr);
        }
        // ms178: pushfq/popfq (and 32-bit pushfl/popfl) are classified with
        // REG_NONE so they are distinguishable from real register pushes.
        // Codegen accounts for the %rsp shift by adjusting its logical frame
        // offsets, so the peephole's slot offsets stay consistent across them;
        // the passes treat them as barriers (see is_barrier) to be safe.
        // Previously they fell through to `Other`, which made every pass that
        // tracks stack offsets unsound in their presence — forcing Phase 2/3
        // to be skipped globally whenever ANY function used a Select (the
        // origin of pushfq), which disabled the whole global peephole for
        // files like gzip's deflate.c.
        if s.starts_with("pushf") || s.starts_with("pushfl") {
            return line_info(LineKind::Push { reg: REG_NONE }, ts);
        }
        if s.starts_with("popf") || s.starts_with("popfl") {
            return line_info(LineKind::Pop { reg: REG_NONE }, ts);
        }
    }

    // SetCC: extract the actual destination register (not always %al).
    // Inline asm can emit setCC to any byte register (e.g., sete %cl, seta %dl).
    if first == b's' && sb.len() >= 4 && sb[1] == b'e' && sb[2] == b't' && parse_setcc(s).is_some()
    {
        let setcc_reg = if let Some(space_pos) = s.rfind(' ') {
            register_family_fast(s[space_pos + 1..].trim_ascii())
        } else {
            0
        };
        return line_info_with_regs(
            LineKind::SetCC { reg: setcc_reg },
            ts,
            scan_register_refs(sb),
        );
    }

    classify_other_line_info(s, sb, first, ts)
}

#[inline]
fn classify_other_line_info(s: &str, sb: &[u8], first: u8, ts: u16) -> LineInfo {
    let ext = classify_arith_ext(s, sb, first);
    let dest_reg = parse_dest_reg_fast(s);
    let has_indirect = has_indirect_memory_access(s);
    let rbp_off = if has_indirect {
        RBP_OFFSET_NONE
    } else {
        parse_rbp_offset(s)
    };
    let reg_refs = scan_register_refs(sb);
    LineInfo {
        kind: LineKind::Other { dest_reg },
        ext_kind: ext,
        trim_start: ts,
        has_indirect_mem: has_indirect,
        rbp_offset: rbp_off,
        reg_refs,
        // The descriptor-address half of a TLSDESC pair (see the `call`
        // branch above): its form and its %rax destination are what the
        // linker's relaxation and the descriptor ABI require.
        pinned: first == b'l'
            && s.starts_with("leaq ")
            && (s.contains("@TLSDESC") || s.contains("@tlsdesc")),
        structural: false,
        inert_dir: false,
        volatile_access: false,
        cfi: CfiMark::None,
    }
}

/// Fast check for self-move: `movq %REG, %REG` where both register names match.
/// Works on the raw bytes after trimming. The caller ensures sb starts with "movq "
/// and has length >= 6.
#[inline]
pub(super) fn is_self_move_fast(sb: &[u8]) -> bool {
    // sb = "movq %REG, %REG" - find the comma
    let len = sb.len();
    // The source starts at byte 5 (after "movq ")
    if len < 10 || sb[5] != b'%' {
        return false;
    }
    // Find comma
    let mut comma = 6;
    while comma < len {
        if sb[comma] == b',' {
            break;
        }
        comma += 1;
    }
    if comma >= len {
        return false;
    }
    // Source = sb[5..comma], skip whitespace after comma
    let src = &sb[5..comma];
    let mut dst_start = comma + 1;
    while dst_start < len && sb[dst_start] == b' ' {
        dst_start += 1;
    }
    let dst = &sb[dst_start..];
    // Trim trailing whitespace from dst
    let mut dst_end = dst.len();
    while dst_end > 0 && dst[dst_end - 1] == b' ' {
        dst_end -= 1;
    }
    let dst = &dst[..dst_end];
    // Only GP MOVQ is an identity. XMM MOVQ zeros bits 127:64, even
    // for identical source/destination, so it must remain an instruction.
    src == dst
        && src.starts_with(b"%r")
        && std::str::from_utf8(src).is_ok_and(|name| register_family_fast(name) <= REG_GP_MAX)
}

/// Classify mov-family instructions for extension elimination.
/// Called only when the line starts with "mov".
#[inline]
pub(super) fn classify_mov_ext(s: &str, sb: &[u8]) -> ExtKind {
    let len = sb.len();
    // Check specific extension patterns that the combined_local_pass cares about.
    // Note: movslq %eax, %rax serves dual roles: it IS a consumer (can be eliminated
    // after another movslq to %rax) and is also a producer for cltq elimination.
    // We classify it as ProducerMovslqToRax so cltq elimination works, and add
    // MovslqEaxRax to the consumer matching so it can also be eliminated.
    if s == "movzbq %al, %rax" {
        return ExtKind::MovzbqAlRax;
    }
    if s == "movzwq %ax, %rax" {
        return ExtKind::MovzwqAxRax;
    }
    if s == "movsbq %al, %rax" {
        return ExtKind::MovsbqAlRax;
    }
    if s == "movslq %eax, %rax" {
        return ExtKind::MovslqEaxRax;
    }
    if s == "movl %eax, %eax" {
        return ExtKind::MovlEaxEax;
    }

    // Producers: movslq ... %rax
    if len >= 7 && sb[3] == b's' && sb[4] == b'l' && sb[5] == b'q' && sb[6] == b' ' {
        // movslq - check if destination is %rax
        if s.ends_with("%rax") {
            return ExtKind::ProducerMovslqToRax;
        }
    }

    // Producers: movq $const, %rax
    if len >= 6 && sb[3] == b'q' && sb[4] == b' ' && sb[5] == b'$' && s.ends_with("%rax") {
        // GAS accepts wide immediates under the movq spelling too. Only a
        // signed-i32 constant proves that a following cltq is redundant.
        // Unparsed expressions/hex spellings conservatively retain it.
        if s[6..]
            .rsplit_once(',')
            .is_some_and(|(imm, _)| imm.trim_ascii().parse::<i32>().is_ok())
        {
            return ExtKind::ProducerMovqConstRax;
        }
    }

    // Producers: movq %REG, %rax (register-to-rax copy, REG != rax)
    // Used for fusion: `movq %REG, %rax; movl %eax, %eax` -> `movl %REGd, %eax`
    if len >= 6 && sb[3] == b'q' && sb[4] == b' ' && sb[5] == b'%' && s.ends_with(", %rax") {
        // Extract source register and verify it's not %rax itself
        let src = &s[5..s.len() - 6]; // between "movq " and ", %rax"
        if src.starts_with('%') && src != "%rax" && !src.contains('(') {
            return ExtKind::ProducerMovqRegToRax;
        }
    }

    // Producers: movzbq ... %rax
    if s.starts_with("movzbq ") && s.ends_with("%rax") {
        return ExtKind::ProducerMovzbqToRax;
    }
    if s.starts_with("movzwq ") && s.ends_with("%rax") {
        return ExtKind::ProducerMovzwqToRax;
    }
    if s.starts_with("movsbq ") && s.ends_with("%rax") {
        return ExtKind::ProducerMovsbqToRax;
    }
    if s.starts_with("movswq ") && s.ends_with("%rax") {
        return ExtKind::ProducerMovswqToRax;
    }

    // Producers: movl ... %eax
    if len >= 6 && sb[3] == b'l' && sb[4] == b' ' && s.ends_with("%eax") {
        return ExtKind::ProducerMovlToEax;
    }

    // Producers: movzbl ... %eax
    if s.starts_with("movzbl ") && s.ends_with("%eax") {
        return ExtKind::ProducerMovzbToEax;
    }
    // movzbq ... %rax is already handled above as ProducerMovzbqToRax
    // which also counts as ProducerMovzbToEax for movl %eax,%eax elimination

    // Producers: movzwl ... %eax
    if s.starts_with("movzwl ") && s.ends_with("%eax") {
        return ExtKind::ProducerMovzwToEax;
    }
    // movzwq ... %rax is already handled above

    ExtKind::None
}

/// Classify arithmetic instructions that produce 32-bit results for extension elimination.
#[inline]
pub(super) fn classify_arith_ext(s: &str, _sb: &[u8], first: u8) -> ExtKind {
    match first {
        b'a' => {
            if s.starts_with("addl ") || s.starts_with("andl ") {
                ExtKind::ProducerArith32
            } else {
                ExtKind::None
            }
        }
        b's' => {
            if s.starts_with("subl ") || s.starts_with("shll ") || s.starts_with("shrl ") {
                ExtKind::ProducerArith32
            } else {
                ExtKind::None
            }
        }
        b'i' => {
            if s.starts_with("imull ") {
                ExtKind::ProducerArith32
            } else if s == "idivl %ecx" {
                ExtKind::ProducerDiv32
            } else {
                ExtKind::None
            }
        }
        b'o' => {
            if s.starts_with("orl ") {
                ExtKind::ProducerArith32
            } else {
                ExtKind::None
            }
        }
        b'x' => {
            if s.starts_with("xorl ") {
                ExtKind::ProducerArith32
            } else {
                ExtKind::None
            }
        }
        b'd' => {
            if s == "divl %ecx" {
                ExtKind::ProducerDiv32
            } else {
                ExtKind::None
            }
        }
        _ => ExtKind::None,
    }
}

/// Compute byte offset to first non-space character.
#[inline]
pub(super) fn compute_trim_offset(b: &[u8]) -> usize {
    let mut i = 0;
    while i < b.len() && matches!(b[i], b' ' | b'\t') {
        i += 1;
    }
    i
}

/// Fast extraction of the destination register family from a generic instruction.
/// Handles the AT&T syntax convention where the last operand is the destination.
/// Also handles implicit writes (cltq, cqto, div, mul, etc.).
#[inline]
pub(super) fn parse_dest_reg_fast(s: &str) -> RegId {
    let b = s.as_bytes();
    // Implicit rax writers
    if b.len() >= 4 && b[0] == b'c' && (s == "cltq" || s == "cqto" || s == "cdq" || s == "cqo") {
        return 0; // rax family
    }
    // Single-operand div/idiv/mul implicitly write rax:rdx.
    // Note: imul is not listed because the codegen only emits two/three-operand
    // forms (imulq %rcx, %rax / imulq $imm, %rax, %rax) which write to the
    // explicit destination, handled by the comma-based dest extraction below.
    //
    // EXACT mnemonic match, never a prefix test: the scalar/packed SSE
    // forms `mulss`/`mulsd`/`mulps`/`mulpd`/`divss`/`divsd`/`divps`/`divpd`
    // share the prefix and write only their explicit `%xmm` destination. The
    // former `starts_with("mul")` made every legacy-SSE multiply a phantom
    // `%rax` KILL in the liveness solution, so a `%rax`-based address
    // computed before `mulss` and dereferenced after it
    // (`leaq 16(%rsp),%rax; addq $63,%rax; andq $-64,%rax; ...; mulss
    // %xmm2,%xmm3; movss %xmm3,(%r10,%rax)`) lost its `addq`/`andq` to
    // dead-flag-write elimination -- a wrong-address store in every `-mno-avx`
    // / x86-64-v2 build that realigns an over-aligned vector alloca.
    {
        let m = s.split([' ', '\t']).next().unwrap_or("");
        if matches!(
            m,
            "div"
                | "divb"
                | "divw"
                | "divl"
                | "divq"
                | "idiv"
                | "idivb"
                | "idivw"
                | "idivl"
                | "idivq"
                | "mul"
                | "mulb"
                | "mulw"
                | "mull"
                | "mulq"
        ) {
            return 0; // rax family (also rdx, but we track rax as primary)
        }
    }
    // For AT&T syntax the final *top-level* operand is the destination.  A
    // raw last-comma search is unsound for SIB memory operands such as
    // `movb $0, (%rdx,%r8)`: it mistakes `%r8)` for a destination register.
    // That corrupts dead-register analysis after a LEA→SIB rewrite and can
    // remove the live index producer.  Ignore commas nested in parentheses.
    if let Some(comma_pos) = last_top_level_comma(b) {
        let after_comma = &s[comma_pos + 1..];
        let trimmed = after_comma.trim_ascii();
        if !trimmed.starts_with('%') {
            return REG_NONE;
        }
        return register_family_fast(trimmed);
    }
    // Single-operand instructions that modify their operand in-place:
    //   inc, dec, not, neg    (arithmetic/logic)
    //   bswapl, bswapq        (byte swap)
    //   shr, shl, sar, ror, rol (shift/rotate by 1 with no immediate)
    //   popcntl, popcntq      (popcount, though these usually have 2 operands with comma)
    if b.len() >= 4 {
        let is_single_op_modifier = (b[0] == b'i' || b[0] == b'd' || b[0] == b'n')
            && (s.starts_with("inc")
                || s.starts_with("dec")
                || s.starts_with("not")
                || s.starts_with("neg"))
            || b[0] == b'b' && (s.starts_with("bswapl") || s.starts_with("bswapq"))
            || b[0] == b's'
                && (s.starts_with("shr") || s.starts_with("shl") || s.starts_with("sar"))
            || b[0] == b'r'
                && (s.starts_with("ror")
                    || s.starts_with("rol")
                    || s.starts_with("rcr")
                    || s.starts_with("rcl"));
        if is_single_op_modifier {
            if let Some(space_pos) = s.find(' ') {
                let operand = s[space_pos + 1..].trim_ascii();
                return register_family(operand).unwrap_or(REG_NONE);
            }
        }
    }
    REG_NONE
}

/// Find the last occurrence of byte `needle` in `haystack`.
#[inline]
pub(super) fn memrchr(needle: u8, haystack: &[u8]) -> Option<usize> {
    let mut i = haystack.len();
    while i > 0 {
        i -= 1;
        if haystack[i] == needle {
            return Some(i);
        }
    }
    None
}

/// Find the last comma that separates operands rather than SIB address fields.
///
/// Canonical implementation lives in [`crate::backend::peephole_common`] so
/// every AT&T backend shares one splitter; re-exported here because the x86
/// peephole passes reach it through the `types::*` glob. See the shared
/// definition for the indexed-store mis-parse that motivated centralizing it.
pub(super) use crate::backend::peephole_common::last_top_level_comma;

/// Fast i32 parse for stack offsets like "-8", "-24", "0", etc.
/// Falls back to 0 on unparseable inputs (should not happen with valid asm).
#[inline]
pub(super) fn fast_parse_i32(s: &str) -> i32 {
    let b = s.as_bytes();
    if b.is_empty() {
        return 0;
    }
    let (neg, start) = if b[0] == b'-' { (true, 1) } else { (false, 0) };
    let mut v: i32 = 0;
    for &c in &b[start..] {
        if c.is_ascii_digit() {
            v = v.wrapping_mul(10).wrapping_add((c - b'0') as i32);
        } else {
            break;
        }
    }
    if neg {
        // wrapping_neg: the one edge case is a genuine INT32_MIN
        // operand (e.g. `addq $-2147483648, %rax` from kernel constant
        // folding), whose magnitude overflows i32; wrapping_neg maps it
        // to exactly INT32_MIN, which is the correct parsed value.
        v.wrapping_neg()
    } else {
        v
    }
}

// ── Existing string-level parsers (used once during classify and for mutations) ──

/// Strip a `mov*` prefix from an instruction, returning the remainder and size.
/// Handles movq, movl, movw, movb, and optionally movslq (for load parsing).
pub(super) fn strip_mov_prefix(s: &str, allow_slq: bool) -> Option<(&str, MoveSize)> {
    if let Some(r) = s.strip_prefix("movq ") {
        Some((r, MoveSize::Q))
    } else if let Some(r) = s.strip_prefix("movl ") {
        Some((r, MoveSize::L))
    } else if let Some(r) = s.strip_prefix("movw ") {
        Some((r, MoveSize::W))
    } else if let Some(r) = s.strip_prefix("movb ") {
        Some((r, MoveSize::B))
    } else if allow_slq {
        s.strip_prefix("movslq ").map(|r| (r, MoveSize::SLQ))
    } else {
        None
    }
}

/// A direct frame slot uses a canonical signed decimal displacement in the
/// encodable i32 range. Segment, symbolic, indexed and octal spellings are not
/// stack-slot facts that later passes may use to remove a memory operation.
#[inline]
pub(super) fn is_direct_frame_slot(mem: &str) -> bool {
    let Some(disp) = mem
        .strip_suffix("(%rbp)")
        .or_else(|| mem.strip_suffix("(%rsp)"))
    else {
        return false;
    };
    canonical_frame_displacement(disp).is_some()
}

fn canonical_frame_displacement(disp: &str) -> Option<i32> {
    if disp.is_empty() || disp == "0" {
        return Some(0);
    }
    let digits = disp.strip_prefix('-').unwrap_or(disp).as_bytes();
    if !matches!(digits.first(), Some(b'1'..=b'9')) {
        return None;
    }
    disp.parse::<i32>().ok()
}

#[inline]
fn frame_operand_start(prefix: &[u8]) -> usize {
    prefix
        .iter()
        .rposition(|&byte| byte == b',' || byte.is_ascii_whitespace())
        .map_or(0, |at| at + 1)
}

/// Parse a scalar-FP / SSE stack move: `movsd`, `movss`, `movd` (or AVX
/// `vmovsd`/`vmovss`), or one of the six packed moves (`movdqu`, `movdqa`,
/// `movups`, `movaps`, `movupd`, `movapd`, each with or without `v`),
/// between an XMM register and a frame slot. Returns
/// (is_store, offset_str, size). The string-op and reg-reg forms are
/// rejected by construction (the slot operand, not `%ds:/%es:` or an XMM,
/// must be one of the two ends), and `is_direct_frame_slot` is what enforces
/// the "not `%ds:/%es:`" half: a segment-qualified operand addresses arbitrary
/// memory, so it is no slot at all.
pub(super) fn parse_fp_slot_move(s: &str) -> Option<(bool, &str, MoveSize)> {
    let body = if let Some(r) = s.strip_prefix("vmovdqu ") {
        (r, MoveSize::DQ)
    } else if let Some(r) = s.strip_prefix("vmovups ") {
        (r, MoveSize::DQ)
    } else if let Some(r) = s.strip_prefix("vmovdqa ") {
        (r, MoveSize::DQ)
    } else if let Some(r) = s.strip_prefix("movdqu ") {
        (r, MoveSize::DQ)
    } else if let Some(r) = s.strip_prefix("movups ") {
        (r, MoveSize::DQ)
    } else if let Some(r) = s.strip_prefix("movdqa ") {
        (r, MoveSize::DQ)
    } else if let Some(r) = s.strip_prefix("movaps ") {
        (r, MoveSize::DQ)
    } else if let Some(r) = s.strip_prefix("movapd ") {
        (r, MoveSize::DQ)
    } else if let Some(r) = s.strip_prefix("movupd ") {
        (r, MoveSize::DQ)
    } else if let Some(r) = s.strip_prefix("vmovaps ") {
        (r, MoveSize::DQ)
    } else if let Some(r) = s.strip_prefix("vmovapd ") {
        (r, MoveSize::DQ)
    } else if let Some(r) = s.strip_prefix("vmovupd ") {
        (r, MoveSize::DQ)
    } else if let Some(r) = s.strip_prefix("vmovsd ") {
        (r, MoveSize::SD)
    } else if let Some(r) = s.strip_prefix("vmovss ") {
        (r, MoveSize::SS)
    } else if let Some(r) = s.strip_prefix("movsd ") {
        (r, MoveSize::SD)
    } else if let Some(r) = s.strip_prefix("movss ") {
        (r, MoveSize::SS)
    } else if let Some(r) = s.strip_prefix("movd ") {
        (r, MoveSize::L)
    } else if let Some(r) = s.strip_prefix("vmovd ") {
        (r, MoveSize::L)
    } else {
        return None;
    };
    // EVEX writemasks change scalar-lane reads/writes. These are not plain
    // full-load/store facts: leave them to conservative instruction effects.
    if body.0.contains('{') {
        return None;
    }
    let (src, dst) = body.0.split_once(',')?;
    let src = src.trim_ascii();
    let dst = dst.trim_ascii();
    let store = src.starts_with('%') && is_direct_frame_slot(dst);
    let load = dst.starts_with('%') && is_direct_frame_slot(src);
    if !store && !load {
        return None;
    }
    // The packed mnemonics are width-polymorphic: the SAME spelling moves
    // 16 bytes with an XMM register, 32 with YMM, 64 with ZMM.  `DQ` models
    // exactly 16 and `QQ` exactly 32, so the size must be chosen by the
    // register operand or every consumer of the classification (store
    // forwarding, write-region liveness) would model a wider slot access
    // as 16 bytes -- the liveness half then proves the upper chunk-stores
    // of a 32-byte parameter copy dead and deletes them, leaving the
    // vector's upper lanes uninitialised.  A `%ymm` operand upgrades the
    // size to `QQ`; `%zmm` (and anything else) is rejected, keeping the
    // conservative `Other` classification 64-byte slot moves have always
    // had.  (Only the VEX spellings can encode a `%ymm` operand, so a
    // legacy-SSE mnemonic never reaches the `QQ` arm with valid input.)
    let reg = if store { src } else { dst };
    let body = if body.1 == MoveSize::DQ && !reg.starts_with("%xmm") {
        if reg.starts_with("%ymm") {
            (body.0, MoveSize::QQ)
        } else {
            return None;
        }
    } else {
        body
    };
    let mem = if store { dst } else { src };
    if mem.ends_with("(%rbp)") {
        Some((store, &mem[..mem.len() - 6], body.1))
    } else if mem.ends_with("(%rsp)") {
        Some((store, &mem[..mem.len() - 6], body.1))
    } else {
        None
    }
}

/// True when `reg_id` is an XMM family id (24..39), which cannot be
/// represented in the GP reg_refs bitmask and must not be handled by the
/// GP-oriented StoreRbp/LoadRbp consumers.
pub(super) fn is_xmm_family(reg_id: RegId) -> bool {
    (VEC_FAMILY_BASE..VEC_FAMILY_BASE + 16).contains(&reg_id)
}

/// Parse `movX %reg, offset(%rbp)` (store to rbp-relative slot).
/// Returns (register_str, offset_str, size).
pub(super) fn parse_store_to_rbp_str(s: &str) -> Option<(&str, &str, MoveSize)> {
    let (rest, size) = strip_mov_prefix(s, false)?;

    let (src, dst) = rest.split_once(',')?;
    let src = src.trim_ascii();
    let dst = dst.trim_ascii();

    if !src.starts_with('%') {
        return None;
    }
    // Accept both (%rbp) and (%rsp) for frame pointer / frame-pointer-less
    // modes.  `is_direct_frame_slot` is what keeps a segment-qualified operand
    // (`movq %rax, %gs:(%rbp)`, a write through the pointer in %rbp) out of the
    // slot model: it is arbitrary memory, and classifying it as slot 0 made it a
    // dead-store candidate.
    if is_direct_frame_slot(dst) {
        let offset = &dst[..dst.len() - 6];
        return Some((src, offset, size));
    }
    None
}

/// Parse `movX offset(%rbp), %reg` or `movX offset(%rsp), %reg`
/// or `movslq offset(%rbp), %reg` (load from stack frame).
/// Returns (offset_str, register_str, size).
pub(super) fn parse_load_from_rbp_str(s: &str) -> Option<(&str, &str, MoveSize)> {
    let (rest, size) = strip_mov_prefix(s, true)?;

    let (src, dst) = rest.split_once(',')?;
    let src = src.trim_ascii();
    let dst = dst.trim_ascii();

    if !dst.starts_with('%') {
        return None;
    }

    // Accept both (%rbp) and (%rsp) for frame pointer / frame-pointer-less
    // modes, and reject a segment-qualified operand: `movdqu %gs:16(%rbp),
    // %xmm0` reads through the pointer held in %rbp, not a frame slot, and the
    // bare suffix test parsed its displacement `"%gs:16"` as 0.  A load claimed
    // at the wrong offset is not merely conservative -- store forwarding may
    // then satisfy it from a register instead of performing the segment read.
    if is_direct_frame_slot(src) {
        let offset = &src[..src.len() - 6];
        return Some((offset, dst, size));
    }
    None
}

// Re-export the shared LineStore: zero-allocation line storage that keeps
// one contiguous String plus (start, len) byte offsets per line.
// See backend/peephole_common.rs for the implementation.
pub(super) use crate::backend::peephole_common::LineStore;

// ── NOP / replace helpers ────────────────────────────────────────────────────

#[inline]
pub(super) fn mark_nop(info: &mut LineInfo) {
    if info.pinned {
        return;
    } // Never remove pinned instructions
    *info = LineInfo {
        kind: LineKind::Nop,
        ext_kind: ExtKind::None,
        trim_start: 0,
        has_indirect_mem: false,
        rbp_offset: RBP_OFFSET_NONE,
        reg_refs: 0,
        pinned: false,
        structural: false,
        inert_dir: false,
        volatile_access: false,
        cfi: CfiMark::None,
    };
}

/// Replace a line's text and re-classify it.
#[inline]
pub(super) fn replace_line(
    store: &mut LineStore,
    info: &mut LineInfo,
    idx: usize,
    new_text: String,
) {
    store.replace(idx, new_text);
    *info = classify_line(store.get(idx));
}

/// Commit gate for multi-line rewrites: true when every line in `lines` may
/// be edited or deleted.
///
/// `mark_nop` silently keeps a pinned line (parameter pre-stores, inline-asm
/// regions, volatile/address-taken slot accesses, ABI parameter reads), and
/// `replace_line` re-classifies a line — dropping its pin.  A fold that
/// rewrites one line and deletes another is therefore only sound when
/// neither is pinned; otherwise the deletion is refused AFTER the rewrite
/// already happened and the pair is left half-applied.  Observed:
/// `fold_movslq_relay` turned `movslq %edi, %r9; movq %r9, %rbx` (the copy
/// pinned as a presumed parameter pre-store) into `movslq %edi, %rbx;
/// movq %r9, %rbx`, reading an undefined %r9 (gcc.c-torture postmod-1.c
/// at -O1, SIGSEGV).  Check this BEFORE the first edit of a multi-line fold.
#[inline]
pub(super) fn all_editable(infos: &[LineInfo], lines: &[usize]) -> bool {
    lines.iter().all(|&l| !infos[l].pinned)
}

/// Local instruction adjacency ignores only deleted lines and unpinned inert
/// debug attribution. Unlike is_steppable, this does NOT cross CFI/alignment:
/// moving a definition across those can change unwind or code-layout semantics.
#[inline]
pub(super) fn debug_transparent(store: &LineStore, info: LineInfo, i: usize) -> bool {
    info.is_nop()
        || (!info.pinned
            && info.is_steppable()
            && is_debug_marker_directive(info.trimmed(store.get(i))))
        || (!info.pinned
            && info.kind == LineKind::Label
            && is_inline_marker_label(info.trimmed(store.get(i))))
}

/// D6 inline-range endpoints are zero-width, compiler-private labels.  They
/// are never branch targets; only `.debug_*` relocations name them.  The
/// shared parser is exact so lookalikes and compound statements stay opaque.
/// `hide_debug_rows` removes endpoints from every pass's view; this predicate
/// remains for callers that inspect pre-hiding text.
pub(super) use crate::backend::peephole_common::is_inline_range_marker as is_inline_marker_label;

pub(super) fn next_non_debug(
    store: &LineStore,
    infos: &[LineInfo],
    start: usize,
    limit: usize,
) -> usize {
    let mut i = start;
    while i < limit && debug_transparent(store, infos[i], i) {
        i += 1;
    }
    i
}

/// Find the next non-NOP line at or after `start`, returning its index.
/// Returns `len` (infos.len()) if no non-NOP line is found before `limit`.
#[inline]
pub(super) fn next_non_nop(infos: &[LineInfo], start: usize, limit: usize) -> usize {
    let mut j = start;
    while j < limit && infos[j].is_nop() {
        j += 1;
    }
    j
}

/// Collect up to `N` non-NOP line indices starting after `start`.
/// Returns the number of indices found (may be < N if we hit the end).
#[inline]
pub(super) fn collect_non_nop_indices<const N: usize>(
    infos: &[LineInfo],
    start: usize,
    limit: usize,
    out: &mut [usize; N],
) -> usize {
    let mut count = 0;
    let mut j = start + 1;
    while j < limit && count < N {
        if !infos[j].is_nop() {
            out[count] = j;
            count += 1;
        }
        j += 1;
    }
    count
}

/// Check if two nonempty byte ranges `[a, a+a_size)` and `[b, b+b_size)` overlap.
/// Displacements fit i32, but a valid access's exclusive endpoint need not.
/// Widen before addition: wrapping can hide a live read, while checked i32
/// addition would reject representable addresses in the 64-bit address space.
#[inline]
pub(super) fn ranges_overlap(a: i32, a_size: i32, b: i32, b_size: i32) -> bool {
    a_size > 0
        && b_size > 0
        && i64::from(a) < i64::from(b) + i64::from(b_size)
        && i64::from(b) < i64::from(a) + i64::from(a_size)
}

// ── Helper functions ─────────────────────────────────────────────────────────

pub(super) fn has_indirect_memory_access(s: &str) -> bool {
    // rep movsb/movsd/stosb/stosd etc. use implicit memory operands through
    // %rdi (dest) and %rsi (source) that aren't visible in the instruction text.
    // They also modify %rdi, %rsi, and %rcx. Treat them as indirect memory access
    // to ensure store forwarding and dead store elimination are conservative.
    let trimmed = s.trim_ascii_start();
    use crate::backend::peephole_common::{first8, pfx};
    // One packed load serves every mnemonic probe below.
    let f8 = first8(trimmed);
    if pfx!(f8, "rep ") || pfx!(f8, "rep\t") {
        return true;
    }

    // Multi-instruction lines (containing ';' statement separator) commonly come
    // from inline asm templates. The peephole optimizer cannot safely analyze
    // which registers are clobbered by the first instruction(s) in such lines
    // (e.g., "1: rdmsr ; xor %esi,%esi" where rdmsr implicitly clobbers eax/edx
    // but the parser only sees the xor destination). Treat these conservatively
    // to prevent incorrect store forwarding across inline asm boundaries.
    if s.contains(';') {
        return true;
    }

    // Privileged/special x86 instructions that implicitly clobber multiple
    // registers not visible in the instruction text:
    //   rdmsr   -> reads ecx, writes eax:edx
    //   wrmsr   -> reads ecx:eax:edx (all inputs, but may affect state)
    //   cpuid   -> reads eax, writes eax:ebx:ecx:edx
    //   rdtsc   -> writes eax:edx
    //   rdtscp  -> writes eax:edx:ecx
    //   xgetbv  -> reads ecx, writes eax:edx
    //   syscall -> writes rcx (return RIP) and r11 (saved RFLAGS)
    //   sysenter -> modifies rsp, writes rip (OS-dependent register effects)
    //   int     -> software interrupt; clobbers varies by handler (treat conservatively)
    //   iret    -> restores rip, cs, rflags, rsp, ss from stack
    // Treat these as barriers for store forwarding since parse_dest_reg_fast
    // cannot detect their implicit register writes.
    if pfx!(f8, "rdmsr")
        || pfx!(f8, "wrmsr")
        || pfx!(f8, "cpuid")
        || pfx!(f8, "rdtsc")
        || pfx!(f8, "xgetbv")
        || pfx!(f8, "syscall")
        || pfx!(f8, "sysenter")
        || pfx!(f8, "int ")
        || pfx!(f8, "int\t")
        || pfx!(f8, "iret")
    {
        return true;
    }

    // Also handle numeric-label-prefixed instructions (common in inline asm).
    // Pattern: "N: instruction" where N is a digit. The instruction after the
    // label may have implicit clobbers that parse_dest_reg_fast can't detect.
    if !trimmed.is_empty() {
        let fb = trimmed.as_bytes()[0];
        if fb.is_ascii_digit() && trimmed.contains(": ") {
            return true;
        }
    }

    // Look for patterns like "(%r" where the register is not rbp or rsp
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        if bytes[i] == b'%' && bytes.get(i + 3) == Some(&b':') {
            let seg = (
                bytes[i + 1].to_ascii_lowercase(),
                bytes[i + 2].to_ascii_lowercase(),
            );
            if matches!(seg, (b'c' | b'd' | b'e' | b'f' | b'g' | b's', b's')) {
                return true;
            }
        }
        if bytes[i] == b'(' && bytes.get(i + 1) == Some(&b'%') {
            let rest = &s[i..];
            if rest.starts_with("(%rip)") {
                // RIP-relative, with no segment override: a fixed address.
            } else if rest.starts_with("(%rbp)") || rest.starts_with("(%rsp)") {
                let start = frame_operand_start(&bytes[..i]);
                if !is_direct_frame_slot(&s[start..i + 6]) {
                    return true;
                }
            } else {
                return true;
            }
        } else if bytes[i] == b'(' && bytes.get(i + 1) == Some(&b',') {
            // SIB with no base: (,%rcx,8).
            return true;
        }
        i += 1;
    }
    false
}

/// Vector-move frame access extent: `Some(bytes)` when the line is an
/// SSE/AVX PACKED vector load/store with a frame-base memory operand
/// (`(%rbp` / `(%rsp`), in which case the access spans
/// `[rbp_offset, rbp_offset + bytes)`. `None` for every other line.
///
/// The scalar slot tracker models one offset per line with an implicit
/// 8-byte point (`parse_rbp_offset`), which is exact for scalar integer
/// moves and for the scalar-FP forms (`movsd` = 8 bytes, `movss` = 4,
/// SSE `movq` = 8) — the FP memory-operand folds DEPEND on those lines
/// staying precisely modelled, so they must never become opaque. The packed
/// 16/32-byte family is where the point model goes anti-conservative: a
/// `movdqu 96(%rsp), %xmm0` reads `[96, 112)`, but the cached offset 96
/// only credits reads of `[96, 104)` — the high half at 104 is invisible.
/// `eliminate_dead_stores` elided an i128 parameter's high-half home store
/// on exactly that miss (its only reader inside the window was the `movdqu`
/// copy, and the wide condition test then read stale frame bytes). This is
/// the same range-vs-point disease store_forwarding fixed with its
/// 16-byte invalidate ("16 bytes covers every x86 access width") — here as
/// a returned extent so the caller can overlap-check precisely instead of
/// going opaque (which would kill the FP folds).
pub(super) fn vector_frame_move_extent(s: &str) -> Option<i32> {
    // Frame-base memory operand present at all? Cheap text gate first.
    if !s.contains("(%rbp") && !s.contains("(%rsp") {
        return None;
    }
    // Optional AVX `v` prefix, then the SSE packed family. Scalar forms
    // (`movsd`, `movss`) and the SSE integer `movq`/`movd` with xmm regs are
    // point-accurate (4/8 bytes) and deliberately absent — the existing
    // single-offset model already covers them. String-op spellings that
    // collide (`movsq`, `movsl`, `movsb`, `movsw`) use %rsi/%rdi bases,
    // never the frame base, so the gate above already excludes them.
    const PACKED_MNEMONICS: &[&str] = &[
        "movdqu", "movdqa", "movups", "movaps", "movupd", "movapd", "lddqu",
    ];
    let body = s.strip_prefix('v').unwrap_or(s);
    for m in PACKED_MNEMONICS {
        if body.starts_with(m) {
            // %ymm forms move 32 bytes; %xmm (and %st implicit) 16.
            let extent = if s.contains("%ymm") { 32 } else { 16 };
            return Some(extent);
        }
    }
    None
}

/// Pre-parse an `Other` line for a %rbp offset reference.
/// Looks for patterns like `N(%rbp)` and returns the offset N.
/// Returns `RBP_OFFSET_NONE` if no rbp reference or multiple references found.
/// This is called once during classify_line and cached in LineInfo.rbp_offset,
/// eliminating the expensive `str::contains` in eliminate_dead_stores.
/// A parsed frame-base memory operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FrameMem {
    /// Base register: `b'b'` for `%rbp`, `b's'` for `%rsp`.
    pub base: u8,
    /// Displacement immediately before `(`.
    pub disp: i32,
    /// True for the SIB form `disp(%base,%index,scale)` (array-style access),
    /// false for the plain form `disp(%base)`.
    pub sib: bool,
}

/// Parse the frame-base memory operand of an assembly line, if any:
/// `disp(%rsp)` / `disp(%rbp)` (plain) or `disp(%rsp,%idx,scale)` (SIB).
///
/// x86 encodings allow at most one memory operand per instruction, so the
/// first frame-base match is the only one. A `%rsp`/`%rbp` appearing as an
/// INDEX (`(%rax,%rsp,s)`) is rejected via the preceding-comma guard.
pub(super) fn parse_frame_mem(s: &str) -> Option<FrameMem> {
    let s = s.split('#').next()?;
    let b = s.as_bytes();
    let mut i = 1;
    while i + 5 < b.len() {
        if b[i] == b'('
            && b[i + 1] == b'%'
            && b[i + 2] == b'r'
            && (b[i + 3] == b's' || b[i + 3] == b'b')
            && b[i + 4] == b'p'
            // Base component: either ')' (plain) or ',' (SIB base slot).
            && (b[i + 5] == b')' || b[i + 5] == b',')
            // An index/segment component would be preceded by ','.
            && b[i - 1] != b','
        {
            let sib = b[i + 5] == b',';
            if sib && !b[i + 6..].contains(&b')') {
                return None;
            }
            let start = frame_operand_start(&b[..i]);
            let disp = canonical_frame_displacement(&s[start..i])?;
            return Some(FrameMem {
                base: b[i + 3],
                disp,
                sib,
            });
        }
        i += 1;
    }
    None
}

pub(super) fn parse_rbp_offset(s: &str) -> i32 {
    let bytes = s.as_bytes();
    let len = bytes.len();
    // Search for "(%rbp)" or "(%rsp)" pattern (both used for stack frame refs)
    let mut found_offset = RBP_OFFSET_NONE;
    let mut i = 0;
    while i + 5 < len {
        if bytes[i] == b'('
            && bytes[i + 1] == b'%'
            && bytes[i + 2] == b'r'
            && ((bytes[i + 3] == b'b' && bytes[i + 4] == b'p')
                || (bytes[i + 3] == b's' && bytes[i + 4] == b'p'))
            && bytes[i + 5] == b')'
        {
            let start = frame_operand_start(&bytes[..i]);
            if !is_direct_frame_slot(&s[start..i + 6]) {
                return RBP_OFFSET_NONE;
            }
            let offset = fast_parse_i32(&s[start..i]);
            if found_offset == RBP_OFFSET_NONE {
                found_offset = offset;
            } else if found_offset != offset {
                // Multiple different rbp offsets - can't pre-classify
                return RBP_OFFSET_NONE;
            }
            i += 6;
            continue;
        }
        i += 1;
    }
    found_offset
}

/// Check if a line is a conditional jump instruction.
/// Uses byte-level dispatch on the second character to avoid 18 `starts_with` calls.
pub(super) fn is_conditional_jump(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 3 || b[0] != b'j' {
        return false;
    }
    // Dispatch on second byte to narrow candidates quickly
    match b[1] {
        b'e' => b[2] == b' ',                                                   // je
        b'l' => b[2] == b' ' || (b.len() >= 4 && b[2] == b'e' && b[3] == b' '), // jl, jle
        b'g' => b[2] == b' ' || (b.len() >= 4 && b[2] == b'e' && b[3] == b' '), // jg, jge
        b'b' => b[2] == b' ' || (b.len() >= 4 && b[2] == b'e' && b[3] == b' '), // jb, jbe
        b'a' => b[2] == b' ' || (b.len() >= 4 && b[2] == b'e' && b[3] == b' '), // ja, jae
        // GAS aliases: `jc` = jb, `jnc` = jae. The kernel's bit-test idiom
        // (`bt $bit,%r; jc .Lx`) relies on these; missing them here left the
        // lines unclassified as CondJmp, the identical_blocks predecessor
        // analysis saw no incoming edge, and the pass merged live blocks
        // away (kernel/events/core.c is_sb_event lost its return-false block,
        // dangling `jnc` relocation -> sym index 0 -> link failure).
        b'c' => b[2] == b' ', // jc (`jnc` starts with `n`: the arm below)
        b's' => b[2] == b' ', // js
        b'o' => b[2] == b' ', // jo
        b'p' => b[2] == b' ', // jp
        b'z' => b[2] == b' ', // jz
        b'n' => {
            // jne, jns, jno, jnp, jnz, jnc (jnc = jae alias; must live here —
            // the `n` arm runs before the `c` arm in this dispatch)
            if b.len() >= 4 {
                match b[2] {
                    b'e' | b's' | b'o' | b'p' | b'z' | b'c' => b[3] == b' ',
                    _ => false,
                }
            } else {
                false
            }
        }
        _ => false,
    }
}

/// Parse `movq %src, %dst` and return %dst if %src matches expected_src.
pub(super) fn parse_reg_to_reg_move<'a>(line: &'a str, expected_src: &str) -> Option<&'a str> {
    for prefix in &["movq ", "movl "] {
        if let Some(rest) = line.strip_prefix(prefix) {
            if let Some((src, dst)) = rest.split_once(',') {
                let src = src.trim_ascii();
                let dst = dst.trim_ascii();
                if src == expected_src && dst.starts_with('%') {
                    return Some(dst);
                }
            }
        }
    }
    None
}

/// Check if an instruction writes to a specific register as its destination.
pub(super) fn instruction_writes_to(inst: &str, reg: &str) -> bool {
    if let Some((_op, operands)) = inst.split_once(' ') {
        if let Some((_src, dst)) = operands.rsplit_once(',') {
            let dst = dst.trim_ascii();
            if dst == reg || register_overlaps(dst, reg) {
                return true;
            }
        }
    }
    false
}

/// Check if an instruction can have its destination register replaced safely.
pub(super) fn can_redirect_instruction(inst: &str) -> bool {
    if inst.starts_with("movabsq ") {
        return false;
    }
    if inst.starts_with(".") || inst.ends_with(":") {
        return false;
    }
    true
}

/// Replace the destination register in an instruction.
pub(super) fn replace_dest_register(inst: &str, old_reg: &str, new_reg: &str) -> Option<String> {
    if !old_reg.starts_with("%r") || !new_reg.starts_with("%r") {
        return None;
    }

    // Handle `xorq %reg, %reg` or `xorl %ereg, %ereg` (zero idiom)
    if let Some(rest) = inst.strip_prefix("xorq ") {
        if let Some((src, dst)) = rest.split_once(',') {
            let src = src.trim_ascii();
            let dst = dst.trim_ascii();
            if src == old_reg && dst == old_reg {
                return Some(format!("xorq {}, {}", new_reg, new_reg));
            }
        }
    }
    if let Some(rest) = inst.strip_prefix("xorl ") {
        if let Some((src, dst)) = rest.split_once(',') {
            let src = src.trim_ascii();
            let dst = dst.trim_ascii();
            // Check if this is a zero idiom (same 32-bit reg) and the old_reg matches
            if src == dst {
                // Map old_reg (64-bit) to its 32-bit name to check if it matches
                let old_32 = match old_reg {
                    "%rax" => "%eax",
                    "%rbx" => "%ebx",
                    "%rcx" => "%ecx",
                    "%rdx" => "%edx",
                    "%rsi" => "%esi",
                    "%rdi" => "%edi",
                    "%rsp" => "%esp",
                    "%rbp" => "%ebp",
                    "%r8" => "%r8d",
                    "%r9" => "%r9d",
                    "%r10" => "%r10d",
                    "%r11" => "%r11d",
                    "%r12" => "%r12d",
                    "%r13" => "%r13d",
                    "%r14" => "%r14d",
                    "%r15" => "%r15d",
                    _ => "",
                };
                if src == old_32 {
                    let new_32 = match new_reg {
                        "%rax" => "%eax",
                        "%rbx" => "%ebx",
                        "%rcx" => "%ecx",
                        "%rdx" => "%edx",
                        "%rsi" => "%esi",
                        "%rdi" => "%edi",
                        "%rsp" => "%esp",
                        "%rbp" => "%ebp",
                        "%r8" => "%r8d",
                        "%r9" => "%r9d",
                        "%r10" => "%r10d",
                        "%r11" => "%r11d",
                        "%r12" => "%r12d",
                        "%r13" => "%r13d",
                        "%r14" => "%r14d",
                        "%r15" => "%r15d",
                        _ => new_reg,
                    };
                    return Some(format!("xorl {}, {}", new_32, new_32));
                }
            }
        }
    }

    for prefix in &["movq ", "movslq ", "leaq ", "movzbq "] {
        if let Some(rest) = inst.strip_prefix(prefix) {
            if let Some((src, dst)) = rest.rsplit_once(',') {
                let src = src.trim_ascii();
                let dst = dst.trim_ascii();
                if dst == old_reg && !src.contains(old_reg) {
                    return Some(format!("{}{}, {}", prefix, src, new_reg));
                }
            }
        }
    }

    None
}

/// Parse a setCC instruction and return the condition code string.
pub(super) fn parse_setcc(s: &str) -> Option<&str> {
    if !s.starts_with("set") {
        return None;
    }
    let rest = &s[3..];
    let space_idx = rest.find(' ')?;
    let cc = &rest[..space_idx];
    match cc {
        "e" | "ne" | "l" | "le" | "g" | "ge" | "b" | "be" | "a" | "ae" | "c" | "nc" | "s"
        | "ns" | "o" | "no" | "p" | "np" | "z" | "nz" => Some(cc),
        _ => None,
    }
}

/// Invert a condition code (e.g., "e" -> "ne", "l" -> "ge")
pub(super) fn invert_cc(cc: &str) -> &str {
    match cc {
        "e" | "z" => "ne",
        "ne" | "nz" => "e",
        "l" => "ge",
        "ge" => "l",
        "le" => "g",
        "g" => "le",
        "b" | "c" => "ae",
        "ae" | "nc" => "b",
        "be" => "a",
        "a" => "be",
        "s" => "ns",
        "ns" => "s",
        "o" => "no",
        "no" => "o",
        "p" => "np",
        "np" => "p",
        _ => cc,
    }
}

/// Check if two register names overlap (e.g., %eax overlaps with %rax).
pub(super) fn register_overlaps(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let a_family = register_family(a);
    let b_family = register_family(b);
    a_family.is_some() && a_family == b_family
}

/// Get the register family (0-15) for an x86 register name.
pub(super) fn register_family(reg: &str) -> Option<u8> {
    let id = register_family_fast(reg);
    if id == REG_NONE { None } else { Some(id) }
}

/// Fast register family lookup using byte-level dispatch.
/// Returns REG_NONE if the register is not recognized.
///
/// Handles all x86-64 GP register aliases:
///   64-bit: %rax..%rdi, %r8..%r15
///   32-bit: %eax..%edi, %r8d..%r15d
///   16-bit: %ax..%di,   %r8w..%r15w
///    8-bit: %al..%dil,  %r8b..%r15b, %ah/%bh/%ch/%dh
/// Also handles MMX (%mm0..%mm7) and SSE (%xmm0..%xmm15) registers:
///   GP families: 0-15, MMX families: 16-23, XMM families: 24-39.
#[inline]
pub(super) fn register_family_fast(reg: &str) -> RegId {
    let b = reg.as_bytes();
    let len = b.len();
    if len < 3 || b[0] != b'%' {
        return REG_NONE;
    }
    // Dispatch on the prefix character after '%' to find the family.
    // 64-bit (%r..) and 32-bit (%e..) prefixes use a shared lookup on b[2..],
    // since %rax/%eax, %rcx/%ecx, etc. share the same suffix→family mapping.
    match b[1] {
        b'r' | b'e' => {
            if len < 4 {
                // len==3: only %r8, %r9 are valid
                return if b[1] == b'r' {
                    reg_digit_to_id(b[2])
                } else {
                    REG_NONE
                };
            }
            // For len>=4, map (b[2], b[3]) to family id.
            // This covers %rax/%eax, %rcx/%ecx, etc. and %r10..%r15.
            match (b[2], b[3]) {
                (b'a', b'x') => 0, // %rax / %eax
                (b'c', b'x') => 1, // %rcx / %ecx
                (b'd', b'x') => 2, // %rdx / %edx
                (b'd', b'i') => 7, // %rdi / %edi
                (b'b', b'x') => 3, // %rbx / %ebx
                (b'b', b'p') => 5, // %rbp / %ebp
                (b's', b'p') => 4, // %rsp / %esp
                (b's', b'i') => 6, // %rsi / %esi
                (b'8', _) => 8,    // %r8d / %r8w / %r8b
                (b'9', _) => 9,    // %r9d / %r9w / %r9b
                (b'1', b'0') => 10,
                (b'1', b'1') => 11,
                (b'1', b'2') => 12,
                (b'1', b'3') => 13,
                (b'1', b'4') => 14,
                (b'1', b'5') => 15,
                _ => REG_NONE,
            }
        }
        // 16-bit / 8-bit short forms: %ax, %al, %ah, %cx, %cl, etc.
        b'a' => {
            if matches!(b[2], b'x' | b'l' | b'h') {
                0
            } else {
                REG_NONE
            }
        }
        b'c' => {
            if matches!(b[2], b'x' | b'l' | b'h') {
                1
            } else {
                REG_NONE
            }
        }
        b'd' => match b[2] {
            b'i' => 7,
            b'x' | b'l' | b'h' => 2,
            _ => REG_NONE,
        },
        b'b' => match b[2] {
            b'p' => 5,
            b'x' | b'l' | b'h' => 3,
            _ => REG_NONE,
        },
        b's' => match b[2] {
            b'p' => 4,
            b'i' => 6,
            _ => REG_NONE,
        },
        // MMX registers: %mm0..%mm7 → families 16..23
        b'm' if len == 4 && b[2] == b'm' && b[3] >= b'0' && b[3] <= b'7' => 16 + (b[3] - b'0'),
        // Vector registers: %xmm0..%xmm15 → families 24..39, and the %ymm/%zmm
        // spellings of the same number join them.  All three name one physical
        // register at three widths, so a pass asking whether a line touches
        // family 26 gets the same answer for `%xmm2`, `%ymm2` and `%zmm2` — the
        // vector counterpart of %rax/%eax/%ax/%ah sharing family 0.  Numbers
        // above 15 exist only under AVX-512 and are untracked: they are distinct
        // physical registers, so declining them cannot hide a tracked one.
        b'x' | b'y' | b'z' if len >= 5 && b[2] == b'm' && b[3] == b'm' => {
            if len == 5 && b[4].is_ascii_digit() {
                VEC_FAMILY_BASE + (b[4] - b'0')
            } else if len == 6 && b[4] == b'1' && b[5] >= b'0' && b[5] <= b'5' {
                VEC_FAMILY_BASE + 10 + (b[5] - b'0') // 10..15
            } else {
                REG_NONE
            }
        }
        _ => REG_NONE,
    }
}

/// Map a single ASCII digit byte to a register family id (8 or 9), or REG_NONE.
#[inline]
pub(super) fn reg_digit_to_id(digit: u8) -> RegId {
    match digit {
        b'8' => 8,
        b'9' => 9,
        _ => REG_NONE,
    }
}

/// Register name table indexed by [size][family_id].
/// Sizes: 0=Q/SLQ(64-bit), 1=L(32-bit), 2=W(16-bit), 3=B(8-bit).
pub(super) const REG_NAMES: [[&str; 16]; 4] = [
    // Q / SLQ (64-bit)
    [
        "%rax", "%rcx", "%rdx", "%rbx", "%rsp", "%rbp", "%rsi", "%rdi", "%r8", "%r9", "%r10",
        "%r11", "%r12", "%r13", "%r14", "%r15",
    ],
    // L (32-bit)
    [
        "%eax", "%ecx", "%edx", "%ebx", "%esp", "%ebp", "%esi", "%edi", "%r8d", "%r9d", "%r10d",
        "%r11d", "%r12d", "%r13d", "%r14d", "%r15d",
    ],
    // W (16-bit)
    [
        "%ax", "%cx", "%dx", "%bx", "%sp", "%bp", "%si", "%di", "%r8w", "%r9w", "%r10w", "%r11w",
        "%r12w", "%r13w", "%r14w", "%r15w",
    ],
    // B (8-bit)
    [
        "%al", "%cl", "%dl", "%bl", "%spl", "%bpl", "%sil", "%dil", "%r8b", "%r9b", "%r10b",
        "%r11b", "%r12b", "%r13b", "%r14b", "%r15b",
    ],
];

/// The GP family a kernel retpoline thunk name encodes in its suffix.
///
/// `__x86_indirect_thunk_<reg>` (thunk-extern retpoline, objtool --retpoline
/// ABI) reads EXACTLY the register named by the suffix — a read invisible to
/// %-token scanning because the register appears inside a SYMBOL name.
/// The kernel emits one thunk per register (`_rax`..`_rdi`, `_r8`..`_r15`),
/// always by the bare 64-bit name. `None` for any other spelling: the caller
/// must stay fail-closed (the historical model read `%r10` for every thunk).
pub(super) fn indirect_thunk_family(name: &str) -> Option<u8> {
    Some(match name {
        "rax" => 0,
        "rcx" => 1,
        "rdx" => 2,
        "rbx" => 3,
        "rsp" => 4,
        "rbp" => 5,
        "rsi" => 6,
        "rdi" => 7,
        "r8" => 8,
        "r9" => 9,
        "r10" => 10,
        "r11" => 11,
        "r12" => 12,
        "r13" => 13,
        "r14" => 14,
        "r15" => 15,
        _ => return None,
    })
}

/// Families named by a `__x86_indirect_thunk_<reg>` token inside `s`, for
/// `call`/`jmp` lines whose target register is read through the thunk
/// symbol. Returns 0 when `s` names no thunk.
pub(super) fn indirect_thunk_refs(s: &str) -> u16 {
    let mut refs = 0u16;
    // Scan the CODE text only: everything from '#' is a comment and can
    // never name an executed thunk (the historical phantom: a comment or
    // .ascii payload mentioning the symbol kept a register alive for no
    // reason). Labels keep their conservative treatment — a label whose
    // text contains the substring still yields a (safe, conservative)
    // fail-closed read rather than a missed one.
    let code = match s.find('#') {
        Some(pos) => &s[..pos],
        None => s,
    };
    let mut rest = code;
    while let Some(pos) = rest.find("__x86_indirect_thunk_") {
        rest = &rest[pos + "__x86_indirect_thunk_".len()..];
        let name: &str = rest
            .split(|c: char| c.is_whitespace() || c == ',')
            .next()
            .unwrap_or("");
        match indirect_thunk_family(name) {
            Some(f) => refs |= 1u16 << f,
            None => {
                // Unrecognised thunk: fail-closed, model the historical
                // %r10 read (the register the call-site lowering stages
                // indirect targets in).
                refs |= 1 << 10;
            }
        }
    }
    refs
}

/// Scan assembly line bytes for register references and return a bitmask.
/// Bit N set means register family N is referenced somewhere in the line.
/// This is O(n) in line length and is called once per line during classify_line.
/// The bitmask eliminates O(n * patterns) `str::contains` calls in passes like
/// `eliminate_unused_callee_saves`.
#[inline]
pub(super) fn scan_register_refs(b: &[u8]) -> u16 {
    // Architectural implicit operands (`cqto`, `idivq %r11`, `cpuid`, string
    // primitives, ...) are invisible to the textual scan; every consumer of
    // `reg_refs` must see the same instruction as the CPU executes it.
    scan_register_refs_explicit(b) | implicit_reg_refs(b)
}

/// The SPELLING half of [`scan_register_refs`]: the families named by `%`-prefixed
/// register tokens in `b`, and nothing else.
///
/// Split out so the agreement with [`mentions_family`] is a statable property
/// rather than an argument — the implicit half is architectural knowledge, not
/// spelling, and mixing the two would make every comparison against
/// `mentions_family` need a caveat about `cqto`.
pub(super) fn scan_register_refs_explicit(b: &[u8]) -> u16 {
    let mut refs: u16 = 0;
    let len = b.len();
    let mut i = 0;
    while i < len {
        if b[i] == b'%' && i + 2 < len {
            if let Some(id) = register_family_at(b, i + 1) {
                refs |= 1u16 << id;
            }
            i += 2; // skip past '%X'
        } else {
            i += 1;
        }
    }
    refs
}

/// The GP family named by the register identifier starting at `b[j]` — the byte
/// AFTER a `%`.  `None` when it names no GP family: a segment (`%cs`), a
/// control register (`%cr0`), a vector register (`%xmm1` — see
/// [`vector_family_at`], the other half of [`mentions_family`]), or a truncated
/// tail.
///
/// ONE spelling oracle for the whole text pipeline.  `scan_register_refs`
/// accumulates it into the per-line bitmask and `mentions_family` answers the
/// single-family question with it, so the two cannot disagree about what a
/// spelling means.  That disagreement is not hypothetical: the address-copy
/// kill test kept a private exact-spelling scan beside the bitmask, the two
/// differed on the high-byte forms, and the difference deleted a defining copy
/// that a later `movzbl %ch, %ecx` still read.
///
/// The spellings are AT&T's.  The 64/32-bit names carry a width prefix
/// (`%rcx`, `%ecx`, `%r8d`); the 16/8-bit names do not (`%cx`, `%cl`); and the
/// high-byte forms (`%ah`/`%bh`/`%ch`/`%dh`) exist only for families 0-3 but
/// alias their family exactly as the low byte does — they are bits 8..15 of the
/// SAME architectural register, so a line naming one mentions the family.
#[inline]
fn register_family_at(b: &[u8], j: usize) -> Option<RegId> {
    let len = b.len();
    if j + 1 >= len {
        // A lone trailing `%` names nothing.  The byte-wise caller
        // (`mentions_family`) can land here; the bitmask scan cannot, because
        // it only enters on `i + 2 < len`.
        return None;
    }
    match b[j] {
        b'r' => {
            if j + 2 < len {
                match (b[j + 1], b[j + 2]) {
                    (b'a', b'x') => Some(0u8),
                    (b'c', b'x') => Some(1),
                    (b'd', b'x') => Some(2),
                    (b'b', b'x') => Some(3),
                    (b's', b'p') => Some(4),
                    (b'b', b'p') => Some(5),
                    (b's', b'i') => Some(6),
                    (b'd', b'i') => Some(7),
                    (b'8', _) => Some(8),
                    (b'9', _) => Some(9),
                    (b'1', b'0') => Some(10),
                    (b'1', b'1') => Some(11),
                    (b'1', b'2') => Some(12),
                    (b'1', b'3') => Some(13),
                    (b'1', b'4') => Some(14),
                    (b'1', b'5') => Some(15),
                    _ => None,
                }
            } else {
                // Short: %r8, %r9
                match b[j + 1] {
                    b'8' => Some(8),
                    b'9' => Some(9),
                    _ => None,
                }
            }
        }
        b'e' => {
            if j + 2 < len {
                match (b[j + 1], b[j + 2]) {
                    (b'a', b'x') => Some(0),
                    (b'c', b'x') => Some(1),
                    (b'd', b'x') => Some(2),
                    (b'b', b'x') => Some(3),
                    (b's', b'p') => Some(4),
                    (b'b', b'p') => Some(5),
                    (b's', b'i') => Some(6),
                    (b'd', b'i') => Some(7),
                    _ => None,
                }
            } else {
                None
            }
        }
        // 16-bit / 8-bit, including the high-byte aliases: %ax, %al, %ah, %cx,
        // %cl, %ch, ...  `%cs` also lands here and over-reports family 1; for a
        // mention oracle that is the conservative direction, and a segment
        // register never appears in an operand the codegen emits.
        b'a' => Some(0),
        b'c' => Some(1),
        b'd' => {
            if b[j + 1] == b'i' {
                Some(7)
            } else {
                Some(2)
            }
        }
        b'b' => {
            if b[j + 1] == b'p' {
                Some(5)
            } else {
                Some(3)
            }
        }
        b's' => match b[j + 1] {
            b'p' => Some(4),
            b'i' => Some(6),
            _ => None,
        },
        _ => None,
    }
}

/// True when `b` mentions GP family `fam` anywhere in its text.
///
/// The single-family question behind the liveness kill vetoes: a line whose
/// SOURCE operand names the family reads the value being retired — through an
/// address (`movq 8(%rcx), %rcx`) or through an alias (`movzbl %ch, %ecx`) —
/// and so cannot be the redefinition that retires it.
///
/// One left-to-right scan with an early exit over the shared spelling oracle.
/// This is the walk's first and most selective test, so it must also be its
/// cheapest: no allocation, no second pass, and it stops at the first hit.
///
/// Deliberately MORE inclusive than the per-line bitmask: it steps one byte
/// past a `%` where `scan_register_refs` steps two, so the escaped `%%rcx` of
/// inline-asm template text is a hit here and a miss there.  For a veto,
/// over-approximation is the safe direction; `mentions_family_never_misses_
/// what_the_bitmask_sees` pins the agreement on every unescaped spelling.
#[inline]
pub(super) fn mentions_family(b: &[u8], fam: RegId) -> bool {
    let mut i = 0;
    while i + 1 < b.len() {
        if b[i] == b'%'
            && (register_family_at(b, i + 1) == Some(fam)
                || vector_family_at(b, i + 1) == Some(fam))
        {
            return true;
        }
        i += 1;
    }
    false
}

/// The VECTOR family named by the register identifier starting at `b[j]` — the
/// byte AFTER a `%`.  `None` when it names no tracked vector register.
///
/// [`register_family_at`] is the GP half of this query and stays GP-only on
/// purpose: it feeds `scan_register_refs_explicit`, whose `u16` bitmask has no
/// room for families above 15 (`1u16 << 24` is a shift overflow, not a bit).
/// Splitting the two spellings behind one `mentions_family` keeps the property
/// that made the shared oracle worth having — no pass can hold a private
/// register scanner that disagrees with the veto everyone else consults — while
/// the bitmask keeps exactly the GP meaning its consumers assume.
///
/// `%xmmN`, `%ymmN` and `%zmmN` all report `VEC_FAMILY_BASE + N` for N <= 15;
/// N >= 16 reports `None` for the reason given on [`register_family_fast`].
fn vector_family_at(b: &[u8], j: usize) -> Option<RegId> {
    // Shortest tracked spelling is "%xmm0" → four bytes from j.
    if j + 4 > b.len()
        || !matches!(b[j], b'x' | b'y' | b'z')
        || b[j + 1] != b'm'
        || b[j + 2] != b'm'
    {
        return None;
    }
    let mut k = j + 3;
    let mut n = 0u16;
    let mut digits = 0;
    while k < b.len() && b[k].is_ascii_digit() && digits < 2 {
        n = n * 10 + u16::from(b[k] - b'0');
        k += 1;
        digits += 1;
    }
    // No digits, or a number the model does not track, or a third digit that
    // makes this an identifier rather than a register name.
    if digits == 0 || n > 15 || (k < b.len() && b[k].is_ascii_digit()) {
        return None;
    }
    Some(VEC_FAMILY_BASE + n as RegId)
}

// ── Implicit register operands ───────────────────────────────────────────────

/// Register families an instruction reads or writes WITHOUT naming them in
/// its operand text.
///
/// `reg_refs` is the "does this line mention family F at all" oracle for
/// every text pass (copy coalescing, copy propagation, relay folding, dead
/// write elimination, loop trampolines, ...).  A purely textual scan misses
/// the architectural implicit operands, so `cqto` / `idivq %r11` looked like
/// lines that never touch `%rdx`, and `coalesce_register_copies` happily
/// renamed a parameter home `movq %rdx, %r8` back onto `%rdx` across a
/// division — the reload of the parameter (`movzbl %dl, ...`) then read the
/// remainder (stress lab `intexpr` seed 1, `-O1`).  `load_op_fuse` used to
/// add `RAX | RDX | RCX | string regs` privately; folding the knowledge into
/// the classifier makes every consumer see the same truth.
///
/// The table records the implicit READS and the implicit WRITES separately:
/// [`implicit_reg_refs`] unions both (the "mentions" oracle — a set bit only
/// makes a pass more conservative), while [`implicit_write_refs`] and
/// [`implicit_read_refs`] project the exact halves for callers that must not
/// conflate reading with writing (redefinition checks vs. observation
/// checks).
///
/// Prefixes (`lock`, `rep`, `repe`, `repz`, `repne`, `repnz`) are skipped so
/// the mnemonic that follows is classified; the `rep` family additionally
/// contributes `%rcx` (count) — and `rep ret` / `rep nop` (pause) contribute
/// nothing.
///
/// Mnemonics are matched EXACTLY, never by prefix: `divsd`/`mulsd`/`mulpd`
/// are SSE instructions with fully explicit operands and must not inherit
/// the integer `div`/`mul` accumulator pair (the local liveness model's
/// prefix match over-approximates this; the oracle is exact).  The emitter
/// today only produces a subset of the table, but the oracle is written
/// against the ISA, so the next new emitter site is covered for free.
#[inline]
pub(super) fn implicit_reg_refs(b: &[u8]) -> u16 {
    let (reads, writes) = classify_implicit_operands(b);
    reads | writes
}

/// Families an instruction implicitly READS without naming them in its
/// operand text.  An implicit read observes the register's current value:
/// acceptance-style checks ("this use observes the full 64-bit value") must
/// consult this projection, not [`implicit_reg_refs`], or a pure writer such
/// as `cqto` would be mistaken for a reader of the `%rax` family it merely
/// consumes as input... and conversely a redefinition check that used the
/// combined set would freeze coalescing across `cqto` for `%rax` copies that
/// are architecturally untouched.
#[inline]
pub(super) fn implicit_read_refs(b: &[u8]) -> u16 {
    classify_implicit_operands(b).0
}

/// Families an instruction implicitly WRITES without naming them in its
/// operand text.  This is the exact write half of [`implicit_reg_refs`] —
/// the counterpart of the classified destination for instructions whose
/// second (or only) destination is architectural: `cqto` → `%rdx`,
/// `idivq %r11` → `%rax:%rdx`, `rep stosq` → `%rdi:%rcx`, `syscall` →
/// `%rax:%rcx:%r11`, ...
#[inline]
pub(super) fn implicit_write_refs(b: &[u8]) -> u16 {
    classify_implicit_operands(b).1
}

/// The mnemonic of a line with any `lock`/`rep` prefix removed.
///
/// Mirrors the prefix skipping in [`classify_implicit_operands`] so the two
/// agree about which word is the instruction.
#[inline]
pub(super) fn unadorned_mnemonic(text: &str) -> &str {
    let mut rest = text;
    loop {
        let (head, tail) = match rest.split_once([' ', '\t']) {
            Some((head, tail)) => (head, tail.trim_ascii_start()),
            None => (rest, ""),
        };
        match head {
            "lock" | "rep" | "repe" | "repz" | "repne" | "repnz" => rest = tail,
            _ => return head,
        }
    }
}

/// Two-operand read-modify-write forms that write *both* named operands, so the
/// AT&T "the last operand is the destination" rule under-reports them.
///
/// `xchgl %eax, %ebx` swaps, `xaddl %eax, %ebx` leaves the old value in the
/// register operand, and `cmpxchg` writes its explicit operand on success (its
/// accumulator half is in the table). Both operands are named in the text, so a
/// mention of the family in `reg_refs` — the union of explicit and
/// architectural mentions — is the precise test for the *other* destination.
#[inline]
pub(super) fn names_a_second_destination(text: &str, info: &LineInfo, fam: RegId) -> bool {
    if fam > REG_GP_MAX {
        return false;
    }
    let mnemonic = unadorned_mnemonic(text);
    let multi_destination = matches!(
        mnemonic,
        "xchg"
            | "xchgb"
            | "xchgw"
            | "xchgl"
            | "xchgq"
            | "xadd"
            | "xaddb"
            | "xaddw"
            | "xaddl"
            | "xaddq"
            | "cmpxchg"
            | "cmpxchgb"
            | "cmpxchgw"
            | "cmpxchgl"
            | "cmpxchgq"
    );
    multi_destination && (info.reg_refs >> fam) & 1 != 0
}

/// Does this line write register family `fam` — by its classified destination,
/// by an architectural implicit write, or through a two-destination form?
///
/// This is the exact "modifies the register" oracle every push/pop and
/// flag-window pass needs. Reading the family is deliberately *not* a write:
/// the coarse `has_implicit_reg_usage` veto answers "yes" for `cqto` (writes
/// `%rdx` only), `mulx` (reads `%rdx`), `shld` (reads `%cl`) and `rep` (writes
/// `%rcx`), which loses fold opportunities that name a different family.
#[inline]
pub(super) fn line_writes_gp_family(info: &LineInfo, text: &str, fam: RegId) -> bool {
    if fam > REG_GP_MAX || info.is_nop() {
        return false;
    }
    let bit = 1u16 << fam;
    // Both exact halves come from ONE classification of the mnemonic: the
    // oracle is a table lookup plus a prefix walk, and this predicate is called
    // once per line of every push/pop span, so asking it twice for the two
    // halves would double the work of the hottest query in the file.
    let (implicit_reads, implicit_writes) = classify_implicit_operands(text.as_bytes());
    // The architectural write set is exact and wins over everything else: an
    // instruction that both reads and writes a family implicitly (`idivq` on
    // `%rax`, `cltq`) is decided here.
    if implicit_writes & bit != 0 {
        return true;
    }
    // The classified destination is only trusted when the line does not
    // implicitly READ the same family. `parse_dest_reg_fast` names `%rax` as the
    // primary destination of `cqto`/`cdq`/`cqo`/`cltd`, but `%rax` is those
    // instructions' implicit INPUT — their only output is `%rdx`, which the
    // write set above already reported. This is the same suppression
    // `passes::helpers::writes_family` applies, and the two are cross-checked by
    // `helpers::writes_family_tests::agrees_with_the_shared_oracle`.
    let dest_is_a_write = matches!(info.kind, LineKind::Other { dest_reg } if dest_reg == fam)
        && implicit_reads & bit == 0;
    match info.kind {
        LineKind::Other { .. } => dest_is_a_write || names_a_second_destination(text, info, fam),
        LineKind::LoadRbp { reg, .. } => reg == fam,
        LineKind::SetCC { reg } => reg == fam,
        LineKind::Pop { reg } => reg == fam,
        // Calls, inline asm, indirect jumps and every other barrier kind are
        // deliberately NOT answered here: their clobber sets belong to the
        // caller's window proof, which is stricter than "this family".
        _ => false,
    }
}

/// Combined `(reads, writes, full_writes)` query so `liveness::straight_effect`
/// classifies each instruction once instead of three times.
#[inline]
pub(super) fn implicit_r_w_full(b: &[u8]) -> (u16, u16, u16) {
    let (ir, iw) = classify_implicit_operands(b);
    if iw == 0 {
        return (ir, 0, 0);
    }
    (ir, iw, implicit_full_write_refs_from_write_mask(b, iw))
}

/// One instruction's implicit (reads, writes) over the GP family numbering
/// (0 = %rax .. 15 = %r15), derived from its mnemonic.  Both halves are
/// EXACT for every instruction listed; unknown mnemonics yield (0, 0) —
/// callers that need a MAY model must add their own conservative fallback
/// (that is what `load_op_fuse::may_write_families` layers on top).
pub(super) fn classify_implicit_operands(b: &[u8]) -> (u16, u16) {
    const RAX: u16 = 1 << 0;
    const RCX: u16 = 1 << 1;
    const RDX: u16 = 1 << 2;
    const RBX: u16 = 1 << 3;
    const RSP: u16 = 1 << 4;
    const RBP: u16 = 1 << 5;
    const RSI: u16 = 1 << 6;
    const RDI: u16 = 1 << 7;
    const R8: u16 = 1 << 8;
    const R9: u16 = 1 << 9;
    const R10: u16 = 1 << 10;
    const R11: u16 = 1 << 11;

    // Split "mnemonic [operands]" on the first blank.  Lines are already
    // trimmed on the left by the caller.
    fn mnemonic(b: &[u8]) -> (&[u8], &[u8]) {
        let mut i = 0;
        while i < b.len() && b[i] != b' ' && b[i] != b'\t' {
            i += 1;
        }
        let m = &b[..i];
        while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
            i += 1;
        }
        (m, &b[i..])
    }

    let (mut m, mut rest) = mnemonic(b);
    if m.is_empty() || m[0] == b'.' || m[m.len() - 1] == b':' || m[0] == b'#' {
        // Labels, directives and comments name no instruction.
        return (0, 0);
    }
    let mut reads: u16 = 0;
    let mut writes: u16 = 0;
    // Prefixes.
    loop {
        match m {
            b"lock" => {}
            b"rep" | b"repe" | b"repz" | b"repne" | b"repnz" => {
                // `rep ret` / `rep nop` (pause) are branch-hint idioms, not
                // counted loops: they touch no register at all.
                let (m2, _) = mnemonic(rest);
                if m2 != b"ret" && m2 != b"retq" && m2 != b"nop" {
                    reads |= RCX; // count tested for zero
                    writes |= RCX; // count decremented
                }
            }
            _ => break,
        }
        let (m2, r2) = mnemonic(rest);
        if m2.is_empty() {
            return (reads, writes);
        }
        m = m2;
        rest = r2;
    }
    let table: (u16, u16) = match m {
        // Fast path for the most frequent instructions that have no implicit
        // GP registers.
        b"movq" | b"movl" | b"movw" | b"movb" | b"movslq" | b"movzbl" | b"movzwl" | b"movsbl"
        | b"movswl" | b"movabsq" | b"movsd" | b"movss" | b"movaps" | b"movups" | b"movapd"
        | b"movupd" | b"movdqa" | b"movdqu" | b"leaq" | b"leal" | b"addq" | b"addl" | b"subq"
        | b"subl" | b"andq" | b"andl" | b"orq" | b"orl" | b"xorq" | b"xorl" | b"cmpq" | b"cmpl"
        | b"cmpw" | b"cmpb" | b"testq" | b"testl" | b"testw" | b"testb" | b"jmp" | b"je"
        | b"jne" | b"jl" | b"jle" | b"jg" | b"jge" | b"ja" | b"jae" | b"jb" | b"jbe" | b"js"
        | b"jns" | b"pushq" | b"popq" | b"call" | b"callq" | b"ret" | b"retq" | b"nop" => {
            return (reads, writes);
        }
        // Sign-extension of the accumulator in place.
        b"cbtw" | b"cwtl" | b"cltq" | b"cbw" | b"cwde" | b"cdqe" => (RAX, RAX),
        // Sign-extension into the data register: %rax is the INPUT.
        b"cwtd" | b"cltd" | b"cqto" | b"cwd" | b"cdq" | b"cqo" => (RAX, RDX),
        // Single-operand multiply/divide: rax:rdx implicit.  The byte forms
        // divide/multiply AX by r/m8 (quotient AL, remainder AH, product AX)
        // and never touch the %rdx family.
        b"divb" | b"idivb" | b"mulb" | b"imulb" => (RAX, RAX),
        // A divide consumes the double-width dividend %rdx:%rax.
        b"div" | b"divw" | b"divl" | b"divq" | b"idiv" | b"idivw" | b"idivl" | b"idivq" => {
            (RAX | RDX, RAX | RDX)
        }
        // A multiply does not: `mul r/m` is %rdx:%rax <- %rax * r/m, so %rdx
        // is an output only (SDM vol. 2, MUL).  Filing it with the divides
        // made every value left in %rdx look live up to the next `mulq`,
        // which kept a carry materialised in %rdx (`setb %dl; movzbl %dl,
        // %edx; leaq (%r14,%rdx), %r11`) from folding into `adcq` in the
        // one loop shape that multiplies every iteration: a bignum row.
        // The word form writes only %dx; `implicit_r_w_full` keeps the
        // family live there, exactly as for `imulw`.
        b"mul" | b"mulw" | b"mull" | b"mulq" => (RAX, RAX | RDX),
        // imul with a single operand is the widening form (rax:rdx); the
        // two/three-operand forms name every register they touch.
        b"imul" | b"imulw" | b"imull" | b"imulq"
            if crate::backend::peephole_common::last_top_level_comma(rest).is_none() =>
        {
            (RAX, RAX | RDX)
        }
        // BMI2 mulx reads %rdx implicitly; both destinations are explicit.
        b"mulx" | b"mulxl" | b"mulxq" => (RDX, 0),
        // String instructions: %rsi source, %rdi destination, %rax data.  The
        // pointer registers are post-incremented, i.e. also written.
        b"movsb" | b"movsw" | b"movsl" | b"movsq" | b"cmpsb" | b"cmpsw" | b"cmpsl" | b"cmpsq" => {
            (RSI | RDI, RSI | RDI)
        }
        b"stosb" | b"stosw" | b"stosl" | b"stosq" | b"scasb" | b"scasw" | b"scasl" | b"scasq" => {
            (RAX | RDI, RDI)
        }
        b"lodsb" | b"lodsw" | b"lodsl" | b"lodsq" => (RSI, RAX | RSI),
        // SSE4.2 string compares return their index in %ecx; the explicit-length
        // form takes both lengths from %eax and %edx. PCMPISTRI derives the
        // lengths from the strings themselves, but over-declaring the read is
        // the safe direction for every consumer of this table.
        b"pcmpistri" | b"pcmpestri" => (RAX | RDX, RCX),
        // Suffix-less ATT spellings default to the attribute/operand width.
        b"movs" => (RSI | RDI, RSI | RDI),
        b"stos" => (RAX | RDI, RDI),
        b"lods" => (RSI, RAX | RSI),
        b"cmps" => (RSI | RDI, RSI | RDI),
        b"scas" => (RAX | RDI, RDI),
        b"ins" | b"insb" | b"insw" | b"insl" => (RDX | RDI, RDI),
        b"outs" | b"outsb" | b"outsw" | b"outsl" => (RDX | RSI, RSI),
        b"in" | b"inb" | b"inw" | b"inl" => (RDX, RAX),
        b"out" | b"outb" | b"outw" | b"outl" => (RAX | RDX, 0),
        // Legacy i386 BCD/accumulator adjust ops (invalid in 64-bit mode):
        // all rewrite AL/AH from the accumulator.
        b"aaa" | b"aas" | b"aam" | b"aad" | b"daa" | b"das" => (RAX, RAX),
        // pusha/popa save/restore the eight legacy GPRs via %esp; POPAD
        // deliberately does NOT restore ESP from the saved word (it skips it).
        // GAS AT&T spellings: `pushaw`/`popaw` (16-bit), `pushal`/`popal`.
        b"pusha" | b"pushaw" | b"pushal" => (RAX | RCX | RDX | RBX | RSP | RBP | RSI | RDI, RSP),
        b"popa" | b"popaw" | b"popal" => (RSP, RAX | RCX | RDX | RBX | RSP | RBP | RSI | RDI),
        // Serialising / system instructions with fixed register interfaces.
        // cpuid takes the leaf in %eax AND the subleaf in %ecx — the subleaf
        // read was missing, so a definition of %rcx feeding cpuid could be
        // retired as dead.
        b"cpuid" => (RAX | RCX, RAX | RBX | RCX | RDX),
        b"rdtsc" => (0, RAX | RDX),
        b"rdtscp" => (0, RAX | RCX | RDX),
        b"rdpmc" | b"rdmsr" | b"xgetbv" | b"rdpru" => (RCX, RAX | RDX),
        b"wrmsr" | b"xsetbv" => (RAX | RDX | RCX, 0),
        b"monitor" | b"mwait" => (RAX | RCX | RDX, 0),
        // The xsave family passes its feature mask in %edx:%eax; state goes
        // to/from memory, never to a GP register.
        b"xsave" | b"xsaveopt" | b"xsavec" | b"xsaves" | b"xrstor" | b"xrstors" | b"xsave64"
        | b"xsaveopt64" | b"xsavec64" | b"xsaves64" | b"xrstor64" | b"xrstors64" => (RAX | RDX, 0),
        // syscall: number/return in %rax, arguments in rdi/rsi/rdx/r10/r8/r9,
        // and the kernel clobbers %rcx/%r11.
        b"syscall" => (RAX | RDX | RSI | RDI | R8 | R9 | R10, RAX | RCX | R11),
        // SYSENTER loads RSP from its MSR; SYSEXIT loads RSP from RCX
        // and RIP from RDX. SYSRET consumes RCX/R11 without changing RSP.  (The old shared row claimed all three wrote
        // %rax:%rcx:%rdx — a fabricated clobber that an acceptance-style
        // redefinition check could use to retire a live value, e.g. a cltq
        // before a sysret whose %rax IS the syscall return value.)
        b"sysenter" => (0, RSP),
        b"sysexit" => (RCX | RDX, RSP),
        b"sysret" | b"sysretl" | b"sysretq" => (RCX | R11, 0),
        // Flags saved/restored through the stack: both forms implicitly
        // read and write %rsp (8 bytes per instruction).
        b"pushf" | b"pushfq" | b"pushfw" | b"pushfl" => (RSP, RSP),
        b"popf" | b"popfq" | b"popfw" | b"popfl" => (RSP, RSP),
        // Interrupt return pops through %rsp.
        b"iret" | b"iretq" | b"iretw" | b"iretl" => (RSP, RSP),
        // User-interrupt return (CET user-IPI) likewise restores RIP/RSP/RFLAGS.
        b"uiret" => (RSP, RSP),
        // int1/int3 traps and INTO may return (a debugger advances past them),
        // so their handler contract is unknown like `int`; the conservative
        // union vetoes every family either way.
        b"int1" | b"int3" | b"into" => (
            RAX | RBX | RCX | RDX | RSI | RDI | RBP,
            RAX | RBX | RCX | RDX | RSI | RDI | RBP,
        ),
        // SYSEXIT carries an l/q width suffix in 64-bit mode.
        b"sysexitl" | b"sysexitq" => (RCX | RDX, RSP),
        // RSM returns from SMM by reloading the whole register state.
        b"rsm" => (
            0,
            RAX | RCX
                | RDX
                | RBX
                | RSP
                | RBP
                | RSI
                | RDI
                | R8
                | R9
                | R10
                | R11
                | (1 << 12)
                | (1 << 13)
                | (1 << 14)
                | (1 << 15),
        ),
        // PCONFIG: leaf in EAX, payload/result across EBX/ECX/EDX.
        b"pconfig" => (RAX | RBX | RCX | RDX, RAX | RBX | RCX | RDX),
        // PKRU read: ECX must be zero, EAX receives PKRU and EDX is zeroed.
        b"rdpkru" => (RCX, RAX | RDX),
        b"wrpkru" | b"wrmsrns" => (RAX | RCX | RDX, 0),
        // Hypervisor calls follow an unknown ABI like SYSCALL: leaf in RAX,
        // caller-saved GPRs may be clobbered.
        b"vmcall" | b"vmmcall" | b"tdcall" | b"seamcall" => (
            RAX | RCX | RDX | RSI | RDI | R8 | R9 | R10,
            RAX | RCX | RDX | RSI | RDI | R8 | R9 | R10 | R11,
        ),
        // SMX/SGX leaf calls: leaf in EAX, per-leaf payload in RBX/RCX/RDX.
        b"getsec" | b"encls" | b"enclu" | b"enclv" => {
            (RAX | RBX | RCX | RDX, RAX | RBX | RCX | RDX)
        }
        // MONITORX/MWAITX mirror MONITOR/MWAIT on EAX/ECX(/EDX); INVLPGA
        // addresses by RAX with ASID in ECX; SKINIT jumps through EAX.
        b"monitorx" => (RAX | RCX | RDX, 0),
        b"mwaitx" => (RAX | RBX | RCX, 0), // EBX is the optional timeout
        b"invlpga" => (RAX | RCX, 0),
        b"skinit" | b"clzero" => (RAX, 0),
        // RTM: the abort status lands in %eax (only on the abort path — the
        // union keeps the family conservative; the exact full-write oracle
        // deliberately excludes this conditional write).
        b"xbegin" => (0, RAX),
        // Software interrupt: the handler's register contract is unknown
        // (i386 `int $0x80` passes ebx/ecx/edx/esi/edi/ebp and returns eax).
        b"int" => (
            RAX | RBX | RCX | RDX | RSI | RDI | RBP,
            RAX | RBX | RCX | RDX | RSI | RDI | RBP,
        ),
        // Atomics with an implicit accumulator: %rax holds the compare value
        // and is reloaded when the exchange fails.
        b"cmpxchg" | b"cmpxchgb" | b"cmpxchgw" | b"cmpxchgl" | b"cmpxchgq" => (RAX, RAX),
        // CMPXCHG8B/16B compares %edx:%eax (reloaded on failure) against
        // memory; %ecx:%ebx are the store payload, read-only.
        b"cmpxchg8b" | b"cmpxchg16b" => (RAX | RBX | RCX | RDX, RAX | RDX),
        // Misc legacy: table lookup (AL index + %rbx base), flags <-> %ah,
        // counted loops.
        b"xlat" | b"xlatb" => (RAX | RBX, RAX),
        b"lahf" => (0, RAX),
        b"sahf" => (RAX, 0),
        // Bare `fnstsw` (no operand) writes the status word into %ax without
        // naming it; the explicit `fnstsw %ax` form is a textual mention.
        b"fnstsw" => (0, RAX),
        b"loop" | b"loope" | b"loopz" | b"loopne" | b"loopnz" => (RCX, RCX),
        b"jrcxz" | b"jecxz" => (RCX, 0),
        // Frame instructions.
        b"enter" => (RSP | RBP, RSP | RBP),
        b"leave" | b"leaveq" => (RBP, RSP | RBP),
        _ => (0, 0),
    };
    (reads | table.0, writes | table.1)
}

/// The exact ≥32-bit subset of the implicit WRITE set ([`classify_implicit_operands`].1):
/// families whose architectural value is FULLY redefined by the instruction
/// (a 32-bit write zero-extends to the whole 64-bit family).  This is the
/// acceptance-grade counterpart of [`implicit_write_refs`]: a bit here proves
/// the old value unobservable, so redefinition checks that DELETE a
/// definition may trust it.
///
/// Excluded by design:
/// * byte/word partial writes — `lahf` (AH), `xlat` (AL), `cbtw` (AX),
///   `cwtd` (DX), `divb`/`idivb`/`mulb`/`imulb` (AL/AH), `lodsb`/`lodsw`
///   (AL/AX), `in`/`inb`/`inw` (AL/AX), `fnstsw` (AX);
/// * conditional writes — `cmpxchg*` accumulator reloads (write only on the
///   failure path) and `xbegin` (abort status only);
/// * over-approximate rows — `int` (the handler's contract is unknown).
pub(super) fn implicit_full_write_refs(b: &[u8]) -> u16 {
    let iw = classify_implicit_operands(b).1;
    if iw == 0 {
        return 0;
    }
    implicit_full_write_refs_from_write_mask(b, iw)
}

fn implicit_full_write_refs_from_write_mask(b: &[u8], iw: u16) -> u16 {
    const RAX: u16 = 1 << 0;
    const RDX: u16 = 1 << 2;
    // Skip `lock`/`rep*` prefixes exactly like classify_implicit_operands
    // does, so the partial mask keys on the real mnemonic (`rep lodsb`).
    let mut m = b;
    loop {
        let mut i = 0;
        while i < m.len() && m[i] != b' ' && m[i] != b'\t' {
            i += 1;
        }
        match &m[..i] {
            b"lock" | b"rep" | b"repe" | b"repz" | b"repne" | b"repnz" => {
                while i < m.len() && (m[i] == b' ' || m[i] == b'\t') {
                    i += 1;
                }
                m = &m[i..];
            }
            _ => {
                m = &m[..i];
                break;
            }
        }
    }
    let partial = match m {
        b"cbtw" | b"cbw" => RAX,
        b"cwd" | b"cwtd" => RDX,
        b"divb" | b"idivb" | b"mulb" | b"imulb" => RAX,
        b"divw" | b"idivw" | b"mulw" | b"imulw" => RAX | RDX,
        // POPAW restores only the low word of each data register; its
        // stack-pointer update remains full-width for the active mode.
        b"popaw" => 0xff & !(1 << 4),
        b"lodsb" | b"lodsw" => RAX,
        b"in" | b"inb" | b"inw" => RAX,
        b"xlat" | b"xlatb" | b"lahf" | b"fnstsw" => RAX,
        b"cmpxchg" | b"cmpxchgb" | b"cmpxchgw" | b"cmpxchgl" | b"cmpxchgq" => RAX,
        b"cmpxchg8b" | b"cmpxchg16b" => RAX | RDX,
        b"xbegin" => RAX,
        b"int" => u16::MAX,
        _ => 0,
    };
    iw & !partial
}

/// Write an integer and the "(%rbp)" suffix into a buffer without using core::fmt.
/// This avoids the overhead of format_args!/write! which was measured at ~2.45%
/// of total compilation time for large files. Returns the number of bytes written.
#[inline]
pub(super) fn write_rbp_pattern(buf: &mut [u8; 24], offset: i32) -> usize {
    let mut pos = 0;
    // Write the integer part
    if offset < 0 {
        buf[pos] = b'-';
        pos += 1;
        // Handle i32::MIN carefully
        let abs = if offset == i32::MIN {
            (i32::MIN as i64).unsigned_abs() as u32
        } else {
            (-offset) as u32
        };
        pos += write_u32_digits(&mut buf[pos..], abs);
    } else if offset > 0 {
        pos += write_u32_digits(&mut buf[pos..], offset as u32);
    } else {
        // offset == 0: just write "(%rbp)"
    }
    // Write "(%rbp)"
    buf[pos..pos + 6].copy_from_slice(b"(%rbp)");
    pos + 6
}

/// Write decimal digits of a u32 into a buffer. Returns the number of bytes written.
#[inline]
fn write_u32_digits(buf: &mut [u8], mut v: u32) -> usize {
    if v == 0 {
        buf[0] = b'0';
        return 1;
    }
    // Write digits in reverse order
    let mut tmp = [0u8; 10];
    let mut len = 0;
    while v > 0 {
        tmp[len] = b'0' + (v % 10) as u8;
        v /= 10;
        len += 1;
    }
    // Reverse into output buffer
    for i in 0..len {
        buf[i] = tmp[len - 1 - i];
    }
    len
}

/// Convert a register family ID and move size to the register name string.
#[inline]
pub(super) fn reg_id_to_name(id: RegId, size: MoveSize) -> &'static str {
    debug_assert!(id <= 15, "invalid register family id: {}", id);
    let row = match size {
        MoveSize::Q | MoveSize::SLQ | MoveSize::SD => 0,
        MoveSize::L | MoveSize::SS => 1,
        MoveSize::W => 2,
        MoveSize::B => 3,
        // A `DQ` move is XMM-only: it is produced by `parse_fp_slot_move`
        // and consumed exclusively by the XMM forwarding paths, which name
        // their operands with `%xmmN` text. No caller can reach this row
        // with a GP register, so the 64-bit row is inert here; the
        // `id <= 15` assertion above still holds. `QQ` is likewise
        // vector-only (produced by `parse_fp_slot_move` for `%ymm`
        // operands) and can never name a GP register here.
        MoveSize::DQ | MoveSize::QQ => 0,
    };
    REG_NAMES[row][id as usize]
}

// ── tests: the implicit-operand oracle ───────────────────────────────────────

#[cfg(test)]
mod implicit_oracle_tests {
    use super::*;

    const RAX: u16 = 1 << 0;
    const RCX: u16 = 1 << 1;
    const RDX: u16 = 1 << 2;
    const RBX: u16 = 1 << 3;
    const RSI: u16 = 1 << 6;
    const RDI: u16 = 1 << 7;
    const R8: u16 = 1 << 8;
    const R9: u16 = 1 << 9;
    const R10: u16 = 1 << 10;
    const R11: u16 = 1 << 11;

    fn reads(line: &str) -> u16 {
        implicit_read_refs(line.trim_ascii().as_bytes())
    }
    fn writes(line: &str) -> u16 {
        implicit_write_refs(line.trim_ascii().as_bytes())
    }
    fn touches(line: &str) -> u16 {
        implicit_reg_refs(line.trim_ascii().as_bytes())
    }

    #[test]
    fn movq_extension_producer_class_excludes_wrong_operand_shapes() {
        assert_eq!(
            classify_line("    movq %xmm2, %rax").ext_kind,
            ExtKind::ProducerMovqRegToRax,
            "the fusion itself must reject non-GPR register families"
        );
        for line in ["    movq %rax, %xmm2", "    movq 8(%rsp), %rax"] {
            assert_ne!(
                classify_line(line).ext_kind,
                ExtKind::ProducerMovqRegToRax,
                "{line} must not enter the register-to-RAX fusion"
            );
        }
    }

    #[test]
    fn the_widening_branch_writes_rdx_and_only_reads_rax() {
        // The heart of the stress-lab `intexpr` seed 1 miscompile: `cqto`
        // rewrote %rdx while being invisible to every textual scan.
        assert_eq!(touches("    cqto"), RAX | RDX);
        assert_eq!(reads("    cqto"), RAX);
        assert_eq!(writes("    cqto"), RDX);
        for m in ["cwtd", "cltd", "cqto", "cwd", "cdq", "cqo"] {
            assert_eq!(writes(m), RDX, "{m}");
            assert_eq!(reads(m), RAX, "{m}");
        }
    }

    #[test]
    fn in_place_extensions_read_and_write_the_accumulator() {
        for m in ["cbtw", "cwtl", "cltq", "cbw", "cwde", "cdqe"] {
            assert_eq!(touches(m), RAX, "{m}");
        }
    }

    #[test]
    fn integer_division_names_its_implicit_pair_exactly() {
        assert_eq!(writes("    idivq %r11"), RAX | RDX);
        assert_eq!(reads("    idivq %r11"), RAX | RDX);
        assert_eq!(writes("    divl %ecx"), RAX | RDX);
        // SSE divides/multiplies have fully explicit operands: a prefix
        // match against "div"/"mul" would tax every FP loop with a
        // phantom accumulator pair.
        assert_eq!(touches("    divsd %xmm0, %xmm1"), 0);
        assert_eq!(touches("    mulsd %xmm0, %xmm1"), 0);
        assert_eq!(touches("    mulpd %xmm0, %xmm1"), 0);
        // The byte forms divide/multiply AX: quotient AL, remainder AH,
        // product AX — the %rdx family is never touched.
        assert_eq!(writes("    idivb %r11b"), RAX);
        assert_eq!(writes("    mulb %cl"), RAX);
    }

    #[test]
    fn unsigned_multiply_reads_the_accumulator_only() {
        // %rdx:%rax <- %rax * r/m: %rdx is written, never read.
        for line in ["    mulq %rcx", "    mull %ecx", "    mulq 8(%rsp)"] {
            assert_eq!(writes(line), RAX | RDX, "{line}");
            assert_eq!(reads(line), RAX, "{line}");
        }
        // The word form writes %dx alone, so the family stays observable:
        // not a full write, and therefore not a kill.
        let (reads, writes, full) = implicit_r_w_full(b"mulw %cx");
        assert_eq!((reads, writes), (RAX, RAX | RDX));
        assert_eq!(full & RDX, 0, "a 16-bit write must not kill %rdx");
        let (_, _, full) = implicit_r_w_full(b"mulq %rcx");
        assert_eq!(full, RAX | RDX, "the 64-bit form redefines both halves");
    }

    #[test]
    fn single_operand_imul_is_the_widening_form() {
        assert_eq!(writes("    imulq %r11"), RAX | RDX);
        assert_eq!(reads("    imulq %r11"), RAX);
        // The two/three-operand forms name every register they touch.
        assert_eq!(touches("    imulq %rcx, %rax"), 0);
        assert_eq!(touches("    imulq $5, %rcx, %rax"), 0);
    }

    #[test]
    fn indexed_imul_does_not_hide_its_implicit_pair() {
        for (mn, dst) in [("imulw", "%cx"), ("imull", "%ecx"), ("imulq", "%rcx")] {
            for address in ["(%rsi)", "8(%rsi,%rdi,4)", "8(,%rdi,4)"] {
                let one = format!("{mn} {address}");
                assert_eq!(reads(&one), RAX, "{one}");
                assert_eq!(writes(&one), RAX | RDX, "{one}");
                let full = if mn == "imulw" { 0 } else { RAX | RDX };
                assert_eq!(implicit_r_w_full(one.as_bytes()).2, full, "{one}");
                for other in [
                    format!("{mn} {address}, {dst}"),
                    format!("{mn} $7, {address}, {dst}"),
                ] {
                    assert_eq!(touches(&other), 0, "{other}");
                }
            }
        }
    }

    #[test]
    fn system_instructions_have_their_contract() {
        // The kernel returns in %rax and destroys %rcx/%r11; the argument
        // registers are read-only inputs.
        assert_eq!(writes("    syscall"), RAX | RCX | R11);
        assert_eq!(reads("    syscall") & RDI, RDI);
        assert_eq!(reads("    syscall") & (R8 | R9 | R10), R8 | R9 | R10);
        assert_eq!(writes("    cpuid"), RAX | RBX | RCX | RDX);
        assert_eq!(writes("    rdtsc"), RAX | RDX);
        // rdtscp additionally returns the TSC_AUX in %rcx; rdtsc does not.
        assert_eq!(writes("    rdtscp"), RAX | RCX | RDX);
    }

    #[test]
    fn rep_prefixes_contribute_the_count_register() {
        assert_eq!(touches("    rep stosq"), RCX | RAX | RDI);
        assert_eq!(writes("    rep stosq"), RCX | RDI);
        assert_eq!(writes("    repne scasq"), RCX | RDI);
        // `rep ret` / `rep nop` (pause) are branch-hint idioms, not
        // counted loops: they touch no register at all.
        assert_eq!(touches("    rep ret"), 0);
        assert_eq!(touches("    rep nop"), 0);
    }

    #[test]
    fn string_primitives_post_increment_their_pointers() {
        assert_eq!(writes("    movsq"), RSI | RDI);
        assert_eq!(writes("    movsl"), RSI | RDI);
        assert_eq!(writes("    lodsq"), RAX | RSI);
        assert_eq!(reads("    lodsq"), RSI);
        // movslq is a sign-extending move, not a string primitive — the
        // two differ by exactly one letter and one semantic universe.
        assert_eq!(touches("    movslq %eax, %rax"), 0);
    }

    #[test]
    fn cmpxchg8b_reads_the_payload_and_reloads_the_compare() {
        assert_eq!(reads("    cmpxchg8b (%rdi)"), RAX | RBX | RCX | RDX);
        assert_eq!(writes("    cmpxchg8b (%rdi)"), RAX | RDX);
    }

    #[test]
    fn non_instructions_name_nothing() {
        assert_eq!(touches(".LBB1:"), 0);
        assert_eq!(touches(".cfi_startproc"), 0);
        assert_eq!(touches("#APP"), 0);
        assert_eq!(touches(""), 0);
        assert_eq!(touches("frobnicate"), 0);
        // lock alone contributes nothing; the prefixed mnemonic decides.
        assert_eq!(touches("    lock"), 0);
    }

    #[test]
    fn the_union_reaches_scan_register_refs() {
        // The classified `reg_refs` of a bare `cqto` used to be 0 — the
        // exact hole behind the stress-lab intexpr miscompile.
        let info = classify_line("    cqto");
        assert_eq!(info.reg_refs & RDX, RDX);
        assert_eq!(info.reg_refs & RAX, RAX);
        let info = classify_line("    idivq %r11");
        assert_eq!(info.reg_refs & RDX, RDX);
        assert_eq!(info.reg_refs & R11, R11);
        let info = classify_line("    syscall");
        assert_eq!(info.reg_refs & R11, R11);
        // The Cmp kind funnels through the same scan (cmpxchg lives there).
        let info = classify_line("    cmpxchgq %rbx, (%rdi)");
        assert_eq!(info.reg_refs & RAX, RAX);
    }
}

// ── tests: the register-spelling oracle ──────────────────────────────────────

#[cfg(test)]
mod register_spelling_oracle_tests {
    use super::{
        REG_NAMES, REG_NONE, VEC_FAMILY_BASE, is_xmm_family, mentions_family, register_family_fast,
        scan_register_refs, scan_register_refs_explicit,
    };

    /// GP families are 0..=15; `RegId` is private to the parent, so the bound is
    /// restated here rather than imported.
    const REG_GP_MAX_LOCAL: u16 = 15;

    /// Every spelling the codegen can emit, the high-byte aliases it cannot,
    /// and the look-alikes that must not be mistaken for either.  The oracle's
    /// answer is a property of the TEXT, so the text is what gets enumerated.
    const NAMES: [&str; 33] = [
        // 64-bit, 32-bit, 16-bit, 8-bit — a sample of every row, including the
        // two-digit extended registers whose spelling rules differ.
        "%rax", "%ecx", "%rdx", "%bl", "%rsp", "%bpl", "%rsi", "%dil", "%r8", "%r9d", "%r10w",
        "%r15b", "%cx", "%cl", "%al", "%dx",
        // High-byte aliases: families 0-3 only, and invisible to REG_NAMES.
        "%ah", "%bh", "%ch", "%dh",
        // Vector spellings: all three widths of one tracked number, the
        // two-digit boundary, and the AVX-512 numbers this model does not track.
        // Without these the corpus is GP-only and every vector property below
        // passes over text containing no vector register — the vacuous-pass
        // failure mode the crate's other gates explicitly guard against.
        "%xmm1", "%xmm0", "%xmm15", "%ymm2", "%ymm15", "%zmm7", "%ymm16", "%zmm20",
        // Look-alikes: a segment, a control register, the PC-relative base, and
        // truncated or doubled spellings.
        "%cs", "%cr0", "%rip", "%r", "%c",
    ];

    /// Operand shapes the passes actually hand the oracle: a bare name, a
    /// destination, a source, a SIB base/index, a displacement, an escaped
    /// inline-asm template token.
    const SHAPES: [&str; 8] = [
        "{n}",
        "movq {n}, %rax",
        "movq %rdi, {n}",
        "-8({n})",
        "(%rbp,{n},4)",
        "{n},",
        "movzbl {n}, %ecx",
        "%%{n:#}",
    ];

    fn corpus() -> Vec<String> {
        let mut out = Vec::with_capacity(NAMES.len() * SHAPES.len() + 8);
        for name in NAMES {
            for shape in SHAPES {
                // `{n:#}` is the escaped spelling's marker: `%%%rcx` would be
                // nonsense, so the escaped shape drops the name's own `%`.
                let text = if shape.contains("{n:#}") {
                    shape.replace("{n:#}", &name[1..])
                } else {
                    shape.replace("{n}", name)
                };
                out.push(text);
            }
        }
        // Whole-line shapes: several mentions, no mention, and the empty text.
        out.extend([
            "".to_string(),
            " ".to_string(),
            "%".to_string(),
            "%%".to_string(),
            "movq (%rcx,%rdx,4), %rax".to_string(),
            "movq %rdi, %rcx".to_string(),
            "rep movsq".to_string(),
            "cqto".to_string(),
            ".LBB12:".to_string(),
            "ret".to_string(),
        ]);
        out
    }

    #[test]
    fn every_emittable_spelling_maps_to_its_own_family() {
        // REG_NAMES is the emitter's table: whatever it can print, the oracle
        // must map back to the family it came from, in every operand shape.
        for (row, width) in ["64-bit", "32-bit", "16-bit", "8-bit"]
            .into_iter()
            .enumerate()
        {
            for fam in 0..16u8 {
                let name = REG_NAMES[row][fam as usize];
                for shape in SHAPES
                    .iter()
                    .filter(|s| !s.contains('{') || s.contains("{n}"))
                {
                    let text = shape.replace("{n}", name);
                    let bit = 1u16 << fam;
                    assert_eq!(
                        scan_register_refs_explicit(text.as_bytes()) & bit,
                        bit,
                        "{width} {name} in {text:?} must mention family {fam}"
                    );
                    assert!(
                        mentions_family(text.as_bytes(), fam),
                        "{width} {name} in {text:?} must mention family {fam}"
                    );
                }
            }
        }
    }

    #[test]
    fn high_byte_aliases_mention_their_family() {
        // The hole this oracle exists to close: `%ch` is bits 8..15 of `%rcx`,
        // so a line reading it reads the copied value.
        for (name, fam) in [("%ah", 0u8), ("%ch", 1), ("%dh", 2), ("%bh", 3)] {
            let bit = 1u16 << fam;
            assert_ne!(
                scan_register_refs_explicit(name.as_bytes()) & bit,
                0,
                "{name} is an alias of family {fam}"
            );
            assert!(
                mentions_family(name.as_bytes(), fam),
                "{name} is an alias of family {fam}"
            );
            // And it must not be mistaken for a NEIGHBOUR family.
            for other in 0..16u8 {
                if other != fam {
                    assert!(
                        !mentions_family(name.as_bytes(), other),
                        "{name} does not mention family {other}"
                    );
                }
            }
        }
    }

    #[test]
    fn vector_spellings_share_one_family() {
        // One physical register, three widths, one family — the vector
        // counterpart of %rax/%eax/%ax/%ah all reporting family 0.
        for n in 0u8..16 {
            let fam = VEC_FAMILY_BASE + n;
            assert_eq!(register_family_fast(&format!("%xmm{n}")), fam);
            assert_eq!(register_family_fast(&format!("%ymm{n}")), fam);
            assert_eq!(register_family_fast(&format!("%zmm{n}")), fam);
            assert!(is_xmm_family(fam));
            let line = format!("vaddpd %ymm{n}, %ymm1, %ymm2");
            assert!(
                mentions_family(line.as_bytes(), fam),
                "mentions_family must see %ymm{n} as family {fam}"
            );
        }
        // Untracked numbers are distinct physical registers, so declining them
        // is correct rather than conservative-by-accident.
        for spelling in ["%xmm16", "%ymm16", "%zmm20", "%zmm31"] {
            assert_eq!(register_family_fast(spelling), REG_NONE, "{spelling}");
        }
        assert!(!mentions_family(
            b"vaddpd %zmm20, %zmm21, %zmm4",
            VEC_FAMILY_BASE + 5
        ));
        // A vector spelling is not a GP family and vice versa.
        assert!(!mentions_family(b"vaddpd %ymm2, %ymm3, %ymm4", 2));
        assert!(!mentions_family(b"movq %rdx, %rax", VEC_FAMILY_BASE + 2));
        // Identifiers that merely START like a register name are over-reported,
        // exactly as the GP half over-reports `%raxfoo`: a mention oracle feeds
        // vetoes, and a veto that fires too often only blocks a fold, while one
        // that misses deletes live code.
        assert!(mentions_family(
            b"vaddpd %ymm2foo, %ymm3",
            VEC_FAMILY_BASE + 2
        ));
        // The digit boundary, by contrast, must be strict: reading `%xmm1` out
        // of `%xmm15` would aim a rewrite at the wrong register.
        assert!(!mentions_family(
            b"vaddpd %xmm15, %ymm3",
            VEC_FAMILY_BASE + 1
        ));
        assert!(!mentions_family(
            b"vaddpd %xmm155, %ymm3",
            VEC_FAMILY_BASE + 15
        ));
        assert_eq!(register_family_fast("%ymm"), REG_NONE);
        assert_eq!(register_family_fast("%xmm155"), REG_NONE);
    }

    #[test]
    fn the_gp_bitmask_stays_gp_only() {
        // `reg_refs` is a u16 GP bitmask: vector families have no bit in it, and
        // accumulating one would be `1u16 << 24` — a shift overflow in debug
        // builds and a corrupted veto in release.  The two halves of
        // `mentions_family` exist so this stays true while the query is complete.
        assert_eq!(
            scan_register_refs_explicit(b"vaddpd %ymm2, %ymm3, %ymm4"),
            0
        );
        assert_eq!(
            scan_register_refs_explicit(b"vfmadd231sd %xmm1, %rax, %xmm0"),
            1 << 0,
            "the GP operand still contributes its bit"
        );
        assert_eq!(
            scan_register_refs_explicit(b"vmovdqu %zmm7, (%rdi,%rcx,4)"),
            (1 << 7) | (1 << 1)
        );
        // Systematically, rather than over the corpus: the leak this test is
        // named for is a vector mention setting a GP bit, so enumerate the vector
        // spellings against every register number and both operand shapes.  A
        // corpus loop asserting `x & 0xF000 == 0 | (x & 0xF000)` lived here once;
        // it was a tautology and caught nothing, and 0xF000 is inside the u16
        // anyway, so it was not even testing overflow.  The corpus differential
        // that IS worth running -- does the mention oracle agree with an
        // independent scan, in both directions -- is the next test, where the
        // vector side is the thing being decided.
        for prefix in ["xmm", "ymm", "zmm"] {
            for n in 0..16u8 {
                let only_vector = format!("vaddpd %{prefix}{n}, %{prefix}{n}, %{prefix}{n}");
                assert_eq!(
                    scan_register_refs_explicit(only_vector.as_bytes()),
                    0,
                    "{only_vector} must contribute no GP bit"
                );
                let with_gp_index = format!("vmovdqu %{prefix}{n}, (%rdi,%rcx,4)");
                assert_eq!(
                    scan_register_refs_explicit(with_gp_index.as_bytes()),
                    (1 << 7) | (1 << 1),
                    "{with_gp_index} must set exactly the two GP index bits"
                );
                // The digit-boundary case: %xmm15 must not be read as %xmm1 plus
                // a stray 5, and neither reading may reach the GP mask.
                let fifteen = format!("vaddpd %{prefix}15, %{prefix}1{n}, %{prefix}{n}");
                assert_eq!(
                    scan_register_refs_explicit(fifteen.as_bytes()),
                    0,
                    "{fifteen} must contribute no GP bit"
                );
            }
        }
    }

    #[test]
    fn vector_mentions_agree_with_an_independent_scan() {
        // The oracle against a deliberately naive scanner over the committed
        // assembly corpus, in BOTH directions.  Under-reporting a mention is the
        // unsound one — it is a veto that fails to fire — but a false positive
        // here would mean the digit parser stopped early and read `%xmm1` out of
        // `%xmm15`, which would silently aim a rewrite at the wrong register.
        for text in corpus() {
            for n in 0u8..16 {
                let fam = VEC_FAMILY_BASE + n;
                let spelled = ["xmm", "ymm", "zmm"].iter().any(|prefix| {
                    let needle = format!("%{prefix}{n}");
                    text.match_indices(&needle).any(|(i, _)| {
                        text[i + needle.len()..]
                            .chars()
                            .next()
                            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
                    })
                });
                let got = mentions_family(text.as_bytes(), fam);
                assert_eq!(
                    got, spelled,
                    "family {fam} (%xmm/%ymm/%zmm{n}): oracle={got} spelled={spelled} in {text:?}"
                );
            }
        }
    }

    #[test]
    fn mentions_family_never_misses_what_the_bitmask_sees() {
        // The direction that matters for soundness: a kill veto may be too
        // eager (it only blocks a fold), never too lax.  So every family the
        // spelling scan reports must also be reported by the single-family
        // query, on every text in the corpus.
        for text in corpus() {
            let bits = scan_register_refs_explicit(text.as_bytes());
            for fam in 0..16u8 {
                if bits & (1u16 << fam) != 0 {
                    assert!(
                        mentions_family(text.as_bytes(), fam),
                        "bitmask sees family {fam} in {text:?} but mentions_family does not"
                    );
                }
            }
        }
    }

    #[test]
    fn the_two_scans_agree_except_on_escaped_spellings() {
        // The converse, and the ONE documented divergence: `mentions_family`
        // steps a byte past `%` where the bitmask steps two, so the escaped
        // `%%rcx` of inline-asm template text is a hit for the veto and a miss
        // for the bitmask.  Over-approximation is the safe side for a veto;
        // anything else that disagrees is a bug in one of the two scans.
        for text in corpus() {
            let escaped = text.contains("%%");
            for fam in 0..16u8 {
                let by_query = mentions_family(text.as_bytes(), fam);
                let by_mask = scan_register_refs_explicit(text.as_bytes()) & (1u16 << fam) != 0;
                if by_query && !by_mask {
                    assert!(
                        escaped,
                        "mentions_family sees family {fam} in {text:?} but the bitmask does not,                          and the text carries no escaped `%%` spelling"
                    );
                }
                if by_mask {
                    assert!(
                        by_query,
                        "bitmask sees family {fam} in {text:?}, the query does not"
                    );
                }
            }
        }
    }

    /// GP stack-slot moves report the base register they actually use: an
    /// `%rsp` slot reads `%rsp`, never `%rbp` (a phantom `%rbp` read kept an
    /// allocated-`%rbp` value live across every spill of a frameless
    /// function), while an `%rbp` slot still names `%rbp`.
    #[test]
    fn gp_slot_moves_name_their_real_base_register() {
        use super::{LineKind, classify_line};
        const RAX: u16 = 1;
        const RSP: u16 = 1 << 4;
        const RBP: u16 = 1 << 5;
        for (text, want) in [
            ("    movq %rax, 64(%rsp)", RAX | RSP),
            ("    movl %eax, 68(%rsp)", RAX | RSP),
            ("    movq 64(%rsp), %rax", RAX | RSP),
            ("    movq 64(%rsp), %rbp", RBP | RSP),
            ("    movq %rax, -8(%rbp)", RAX | RBP),
            ("    movl -12(%rbp), %eax", RAX | RBP),
        ] {
            let info = classify_line(text);
            assert!(
                matches!(
                    info.kind,
                    LineKind::StoreRbp { .. } | LineKind::LoadRbp { .. }
                ),
                "{text:?} must classify as a slot move, got {:?}",
                info.kind
            );
            assert_eq!(info.reg_refs, want, "reg_refs of {text:?}");
        }
    }

    #[test]
    fn golden_bitmasks_pin_the_helper_extraction() {
        // The refactor that produced `register_family_at` must not have moved a
        // bit.  These are the values the inlined match produced, spelled out so
        // a future edit to the table fails here rather than in a miscompile.
        for (text, want) in [
            ("movq %rdi, %rcx", (1u16 << 7) | (1 << 1)),
            ("movq (%rcx), %rax", (1u16 << 1) | (1 << 0)),
            ("movzbl %ch, %ecx", 1u16 << 1),
            ("movzbl %ah, %eax", 1u16 << 0),
            (
                "movq (%rbp,%rdx,4), %rax",
                (1u16 << 5) | (1 << 2) | (1 << 0),
            ),
            ("movl %r10d, %r11d", (1u16 << 10) | (1 << 11)),
            ("movw %r8w, %cx", (1u16 << 8) | (1 << 1)),
            ("movb %r15b, %cl", (1u16 << 15) | (1 << 1)),
            ("leaq 8(%rsp), %rbp", (1u16 << 4) | (1 << 5)),
            ("movq %xmm1, %rax", 1u16 << 0),
            ("movq -4(%rip), %rax", 1u16 << 0),
            ("movq %cs, %rax", (1u16 << 1) | (1 << 0)),
            ("", 0u16),
            ("ret", 0u16),
            ("movq %r, %rax", 1u16 << 0),
            ("movq %r8, %rax", (1u16 << 8) | (1 << 0)),
            ("movq %r9, %rax", (1u16 << 9) | (1 << 0)),
        ] {
            assert_eq!(
                scan_register_refs_explicit(text.as_bytes()),
                want,
                "explicit spelling bitmask for {text:?}"
            );
        }
        // The implicit half is what `scan_register_refs` adds on top: `cqto`
        // writes %rdx without naming it, `rep movsq` reads the %rcx count.
        assert_ne!(
            scan_register_refs(b"cqto") & (1u16 << 2),
            0,
            "cqto writes %rdx"
        );
        assert_eq!(
            scan_register_refs_explicit(b"cqto"),
            0,
            "cqto names nothing"
        );
        assert_ne!(
            scan_register_refs(b"rep movsq") & (1u16 << 1),
            0,
            "rep movsq reads the %rcx count"
        );
    }
}

#[cfg(test)]
mod thunk_comment_tests {
    use super::{indirect_thunk_family, indirect_thunk_refs};

    #[test]
    fn comments_cannot_conjure_a_thunk_read() {
        // A comment mentioning the symbol must not model a read: the code
        // text before '#' carries the only executed reference.
        assert_eq!(indirect_thunk_refs("call __x86_indirect_thunk_rax"), 1 << 0);
        assert_eq!(
            indirect_thunk_refs("call __x86_indirect_thunk_rax # thunk no longer used here"),
            1 << 0
        );
        assert_eq!(
            indirect_thunk_refs("    # comment only: __x86_indirect_thunk_rax"),
            0,
            "a comment mentioning the symbol is not a read"
        );
        assert_eq!(
            indirect_thunk_refs("jmp __x86_indirect_thunk_r10 # real thunk above this text? no"),
            1 << 10,
            "only the code text is consulted"
        );
        // Unknown suffixes stay fail-closed (the %r10 staging convention).
        assert_eq!(
            indirect_thunk_refs("call __x86_indirect_thunk_zzz"),
            1 << 10
        );
        // The family oracle itself is unaffected by comment text.
        assert_eq!(indirect_thunk_family("rax"), Some(0));
        assert_eq!(indirect_thunk_family("r10"), Some(10));
    }
}

#[cfg(test)]
mod classify_directive_tests {
    use super::*;

    #[test]
    fn a_trailing_comment_cannot_turn_data_into_a_label() {
        // `.long 4  # note:` must not end in ':' and classify as a *label*, so the
        // data stopped being opaque to a window and every pass that keys off
        // `LineKind` read the wrong kind.
        let i = classify_line("    .long 4  # note:");
        assert_eq!(i.kind, LineKind::Directive);
        assert!(!i.inert_dir, "a data directive must stay opaque");
        // A label keeps its meaning with a comment, a blank or a CRLF after it,
        // and a local label is still a label although it starts with '.'.
        assert_eq!(classify_line("foo:  # c").kind, LineKind::Label);
        assert_eq!(classify_line("  .LBB3: ").kind, LineKind::Label);
        assert_eq!(classify_line("bar:\r").kind, LineKind::Label);
        // `#` inside quotes is data, not a comment.
        assert_eq!(
            classify_line("    .string \"a#b:\"").kind,
            LineKind::Directive
        );
    }

    #[test]
    fn a_prefixed_control_transfer_is_opaque_and_prefixed_data_ops_are_not() {
        for text in [
            "    notrack jmp *%rax",
            "    bnd jmp .L3",
            "    bnd ret",
            "    rep ret",
            "    notrack call *%rcx",
            "    NOTRACK JMP *%rax",
            "    notrack; jmp *%rax",
            "    bnd jne .L4",
        ] {
            let i = classify_line(text);
            assert_eq!(i.kind, LineKind::InlineAsm, "{text}");
            assert!(i.pinned && i.reg_refs == u16::MAX, "{text}");
        }
        for text in [
            "    rep movsb",
            "    lock addl $1, (%rdi)",
            "    jmp *%rax",
            "    ret",
        ] {
            assert_ne!(classify_line(text).kind, LineKind::InlineAsm, "{text}");
        }
    }

    #[test]
    fn only_opacity_free_directives_are_steppable() {
        for (text, want) in [
            ("    .cfi_startproc", true),
            ("    .cfi_def_cfa_offset 16", true),
            ("    .cfi_sections .debug_frame", false),
            ("    .loc 1 12 4", true),
            ("    .p2align 4", true),
            ("    .p2align 4,0xcc", false),
            ("    .long .L1-.", false),
            ("    .section .rodata", false),
        ] {
            let i = classify_line(text);
            assert_eq!(i.kind, LineKind::Directive, "{text}");
            assert_eq!(i.inert_dir, want, "inert flag for {text}");
            assert_eq!(i.is_steppable(), want, "steppable for {text}");
            assert_eq!(i.is_barrier(), !want, "barrier for {text}");
        }
    }

    #[test]
    fn inline_marker_labels_are_local_adjacency_transparent() {
        for text in [
            ".Llccc_inline_b_0_0_main:",
            "  .Llccc_inline_e_12_34_pq_frame:  # endpoint",
        ] {
            let info = classify_line(text);
            assert_eq!(info.kind, LineKind::Label, "{text}");
            assert!(is_inline_marker_label(info.trimmed(text)), "{text}");
        }
        for text in [
            "main:",
            ".LBB6:",
            ".Llccc_inline_not_a_label",
            ".long .Llccc_inline_b_0_0_main:",
        ] {
            assert!(
                !is_inline_marker_label(classify_line(text).trimmed(text)),
                "{text}"
            );
        }
    }

    #[test]
    fn vector_copy_shares_the_law_instead_of_keeping_its_own() {
        // The predicate this module's `is_barrier` uses is the one
        // `vector_copy` was first written against; the two must not drift.
        for text in [
            "    .cfi_startproc",
            "    .loc 1 12 4",
            "    .p2align 4",
            "    .p2align 4,0xcc",
            "    .long .L1-.",
        ] {
            let i = classify_line(text);
            assert_eq!(
                i.is_steppable(),
                crate::backend::peephole_common::inert_directive(text.trim_ascii()),
                "{text}"
            );
        }
    }
}

#[cfg(test)]
mod fp_slot_move_width_tests {
    use super::{MoveSize, parse_fp_slot_move};

    #[test]
    fn xmm_packed_slot_moves_are_dq() {
        assert_eq!(
            parse_fp_slot_move("movdqu %xmm6, 72(%rsp)"),
            Some((true, "72", MoveSize::DQ))
        );
        assert_eq!(
            parse_fp_slot_move("vmovups 136(%rsp), %xmm10"),
            Some((false, "136", MoveSize::DQ))
        );
        assert_eq!(
            parse_fp_slot_move("movapd %xmm0, -16(%rbp)"),
            Some((true, "-16", MoveSize::DQ))
        );
        // All six packed spellings, legacy and VEX, in both directions: the
        // unaligned double-precision one was the only one left to the
        // unclassified path, and with it every `__m128d`/`__m256d` home.
        for stem in ["movdqu", "movdqa", "movups", "movaps", "movupd", "movapd"] {
            for vex in ["", "v"] {
                assert_eq!(
                    parse_fp_slot_move(&format!("{vex}{stem} %xmm3, 40(%rsp)")),
                    Some((true, "40", MoveSize::DQ)),
                    "{vex}{stem}"
                );
                assert_eq!(
                    parse_fp_slot_move(&format!("{vex}{stem} -48(%rbp), %xmm12")),
                    Some((false, "-48", MoveSize::DQ)),
                    "{vex}{stem}"
                );
            }
        }
    }

    /// The packed mnemonics are width-polymorphic in the register operand:
    /// a YMM operand moves 32 bytes and must parse as `QQ`, never as `DQ`
    /// (a 16-byte model proves the upper chunk-stores of a wide parameter
    /// copy dead -- the miscompile behind the `vector-abi-wide` failure:
    /// upper lanes of stack-passed `__m256` arguments read back
    /// uninitialised).  ZMM (64 bytes) stays rejected: no `MoveSize`
    /// models it, so those moves keep the conservative unclassified path.
    #[test]
    fn ymm_packed_slot_moves_are_qq_and_zmm_stays_unclassified() {
        assert_eq!(
            parse_fp_slot_move("vmovups 136(%rsp), %ymm10"),
            Some((false, "136", MoveSize::QQ))
        );
        assert_eq!(
            parse_fp_slot_move("vmovups %ymm10, 136(%rsp)"),
            Some((true, "136", MoveSize::QQ))
        );
        assert_eq!(
            parse_fp_slot_move("vmovdqu %ymm0, -32(%rbp)"),
            Some((true, "-32", MoveSize::QQ))
        );
        for stem in [
            "vmovdqu", "vmovdqa", "vmovups", "vmovaps", "vmovupd", "vmovapd",
        ] {
            assert_eq!(
                parse_fp_slot_move(&format!("{stem} %ymm5, 64(%rsp)")),
                Some((true, "64", MoveSize::QQ)),
                "{stem}"
            );
            assert_eq!(
                parse_fp_slot_move(&format!("{stem} 64(%rsp), %ymm5")),
                Some((false, "64", MoveSize::QQ)),
                "{stem}"
            );
        }
        for line in [
            "vmovaps 64(%rsp), %zmm3",
            "vmovapd %zmm3, 64(%rsp)",
            "vmovupd %zmm3, 64(%rsp)",
        ] {
            assert_eq!(parse_fp_slot_move(line), None, "{line}");
        }
    }

    #[test]
    fn scalar_fp_slot_moves_keep_their_sizes() {
        assert_eq!(
            parse_fp_slot_move("vmovsd 96(%rsp), %xmm9"),
            Some((false, "96", MoveSize::SD))
        );
        assert_eq!(
            parse_fp_slot_move("movss %xmm1, 8(%rsp)"),
            Some((true, "8", MoveSize::SS))
        );
    }
}

#[cfg(test)]
mod range_overlap_boundary_tests {
    use super::ranges_overlap;

    #[test]
    fn range_overlap_boundary_crosses_signed_displacement_end() {
        assert!(ranges_overlap(i32::MAX - 7, 16, i32::MAX - 3, 4));
        assert!(ranges_overlap(i32::MAX - 3, 4, i32::MAX - 7, 16));
        assert!(!ranges_overlap(i32::MIN, 16, i32::MAX - 7, 16));
    }

    #[test]
    fn range_overlap_boundary_matrix_matches_wide_interval_oracle() {
        let offsets = [
            i32::MIN,
            i32::MIN + 1,
            -64,
            -1,
            0,
            1,
            i32::MAX - 64,
            i32::MAX - 16,
            i32::MAX - 1,
            i32::MAX,
        ];
        let sizes = [0, 1, 2, 4, 8, 16, 32, 64, i32::MAX];
        for a in offsets {
            for b in offsets {
                for na in sizes {
                    for nb in sizes {
                        let start = i128::from(a).max(i128::from(b));
                        let end =
                            (i128::from(a) + i128::from(na)).min(i128::from(b) + i128::from(nb));
                        let expected = na > 0 && nb > 0 && start < end;
                        assert_eq!(
                            ranges_overlap(a, na, b, nb),
                            expected,
                            "a={a}, size={na}, b={b}, size={nb}"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod indentation_tests {
    use super::*;

    #[test]
    fn horizontal_indentation_does_not_change_instruction_or_barrier_classification() {
        for text in [
            "movq %rax, %r11",
            "andq $255, %r8",
            "call *%r11",
            "ret",
            ".Lentry:",
            ".byte 0x90",
            ".p2align 4",
            ".cfi_startproc",
            ".cfi_endproc",
            "#APP",
            "#NO_APP",
            "syscall",
        ] {
            let reference = classify_line(text);
            for indent in [" ", "\t", " \t ", "\t \t"] {
                let line = format!("{indent}{text}");
                let actual = classify_line(&line);
                assert_eq!(actual.kind, reference.kind, "{line:?}");
                assert_eq!(actual.reg_refs, reference.reg_refs, "{line:?}");
                assert_eq!(actual.inert_dir, reference.inert_dir, "{line:?}");
                assert_eq!(actual.trimmed(&line), text);
            }
        }
    }
}

#[cfg(test)]
mod combined_implicit_effect_tests {
    use super::*;

    #[test]
    fn combined_query_matches_separate_read_write_and_full_write_contracts() {
        for mnemonic in [
            "movq %rax, %rbx",
            "addl %eax, %r8d",
            "imulq %rbx",
            "imulq %rbx, %rax",
            "idivb %bl",
            "mulxq %rbx, %r8, %r9",
            "movsb",
            "stosq",
            "lodsb",
            "scasq",
            "cpuid",
            "rdtscp",
            "syscall",
            "lahf",
            "sahf",
            "cltq",
            "cqto",
            "int $0x80",
            "xbegin .Lfail",
            "cmpxchgq %rbx, (%rdi)",
            "xsave64 (%rdi)",
            "ret",
            "nop",
        ] {
            for prefix in ["", "lock ", "rep ", "repne "] {
                let text = format!("{prefix}{mnemonic}");
                let b = text.as_bytes();
                let combined = implicit_r_w_full(b);
                assert_eq!(
                    combined,
                    (
                        implicit_read_refs(b),
                        implicit_write_refs(b),
                        implicit_full_write_refs(b)
                    ),
                    "{text}"
                );
                assert_eq!(
                    combined.2 & !combined.1,
                    0,
                    "full writes must be writes: {text}"
                );
            }
        }
        assert_eq!(implicit_r_w_full(b"cltq"), (1, 1, 1));
        assert_eq!(implicit_r_w_full(b"lahf").2, 0);
        assert_eq!(implicit_r_w_full(b"rep movsb"), (0xc2, 0xc2, 0xc2));
    }
}

#[cfg(test)]
mod tls_descriptor_tests {
    use super::*;

    /// The TLSDESC call reads/writes only %rax (every other register is
    /// preserved by the descriptor ABI) and, like the descriptor-address
    /// `leaq`, is pinned: no pass may treat it as a caller-saved clobber,
    /// rewrite its operand or move it away from its pair.
    #[test]
    fn descriptor_pair_is_a_pinned_rax_only_access() {
        let call = classify_line("    lccc_tls_call sl");
        assert!(matches!(call.kind, LineKind::Other { dest_reg: 0 }));
        assert_eq!(call.reg_refs, 1 << 0);
        assert!(call.pinned && call.has_indirect_mem);
        let lea = classify_line("    leaq sl@TLSDESC(%rip), %rax");
        assert!(matches!(lea.kind, LineKind::Other { dest_reg: 0 }));
        assert!(lea.pinned);
        // Ordinary calls and leas keep their classification; the lowered
        // call never reaches the peephole, and would be a full `Call`.
        assert!(matches!(
            classify_line("    call foo@PLT").kind,
            LineKind::Call
        ));
        assert!(!classify_line("    leaq sl(%rip), %rax").pinned);
    }
}

/// A segment-qualified `%rbp`/`%rsp` operand addresses arbitrary memory, not a
/// frame slot.  The suffix test the slot parsers used (`ends_with("(%rbp)")`)
/// accepted `%gs:(%rbp)`, and `fast_parse_i32` answered 0 for the displacement
/// `"%gs:16"` because its first byte is not a digit -- so a `__seg_gs` write
/// classified as a store to slot 0 and became a dead-store candidate.  These
/// pin the guard and the classification it restores.
#[cfg(test)]
mod segment_override_slot_tests {
    use super::{
        LineKind, MoveSize, RBP_OFFSET_NONE, classify_line, has_indirect_memory_access,
        is_direct_frame_slot, parse_fp_slot_move, parse_load_from_rbp_str, parse_rbp_offset,
        parse_store_to_rbp_str,
    };

    /// True when `line` was filed as a frame-slot access of any family.
    fn is_slot_kind(line: &str) -> bool {
        matches!(
            classify_line(line).kind,
            LineKind::StoreRbp { .. }
                | LineKind::LoadRbp { .. }
                | LineKind::StoreXmmRbp { .. }
                | LineKind::LoadXmmRbp { .. }
        )
    }

    #[test]
    fn direct_frame_slots_are_accepted() {
        for mem in [
            "16(%rsp)",
            "(%rbp)",
            "(%rsp)",
            "-8(%rbp)",
            "0(%rsp)",
            "232(%rsp)",
            "2147483647(%rbp)",
            "-2147483648(%rsp)",
        ] {
            assert!(is_direct_frame_slot(mem), "{mem} is a frame slot");
        }
    }

    #[test]
    fn segment_overrides_are_not_frame_slots() {
        // Every segment override, and both a bare and a displaced form: these
        // dereference the pointer in %rbp/%rsp through a segment base.
        for mem in [
            "%gs:(%rbp)",
            "%gs:16(%rbp)",
            "%gs:48(%rbp)",
            "%fs:8(%rsp)",
            "%ds:(%rbp)",
            "%es:16(%rsp)",
            "%cs:(%rbp)",
            "%ss:0(%rsp)",
        ] {
            assert!(!is_direct_frame_slot(mem), "{mem} is not a frame slot");
        }
    }

    #[test]
    fn foreign_bases_and_malformed_displacements_are_not_frame_slots() {
        for mem in [
            "16(%r15)",        // another base register
            "(%rax)",          //
            "16(%rbp,%rax,4)", // indexed: does not even end with (%rbp)
            "16(%rip)",        // PC-relative
            "%gs:",            // segment with no memory operand
            "",                //
            "abc(%rbp)",       // non-numeric displacement
            "0x10(%rbp)",      // hexadecimal is not what the emitter writes
            "010(%rbp)",       // assembler interprets this as octal
            "2147483648(%rsp)",
            "-2147483649(%rbp)",
            "-(%rsp)",   // sign with no digits
            "1 6(%rsp)", // embedded space
        ] {
            assert!(!is_direct_frame_slot(mem), "{mem:?} must be rejected");
        }
    }

    #[test]
    fn the_three_slot_parsers_reject_segment_qualified_operands() {
        // The store form that made a `__seg_gs` write a dead-store candidate.
        assert_eq!(parse_store_to_rbp_str("movq %rax, %gs:(%rbp)"), None);
        assert_eq!(parse_fp_slot_move("movdqu %xmm0, %gs:(%rbp)"), None);
        // The load form: a wrong offset here is not merely conservative, store
        // forwarding may satisfy the load from a register instead of reading
        // through the segment.
        assert_eq!(parse_load_from_rbp_str("movq %gs:(%rbp), %rax"), None);
        assert_eq!(parse_fp_slot_move("movdqu %gs:16(%rbp), %xmm0"), None);
        assert_eq!(parse_fp_slot_move("movsd %gs:8(%rbp), %xmm0"), None);
    }

    #[test]
    fn the_three_slot_parsers_still_accept_plain_slots() {
        assert_eq!(
            parse_store_to_rbp_str("movq %rax, -8(%rbp)"),
            Some(("%rax", "-8", MoveSize::Q))
        );
        assert_eq!(
            parse_load_from_rbp_str("movslq -24(%rbp), %rax"),
            Some(("-24", "%rax", MoveSize::SLQ))
        );
        assert_eq!(
            parse_fp_slot_move("movdqu %xmm6, 72(%rsp)"),
            Some((true, "72", MoveSize::DQ))
        );
        assert_eq!(
            parse_fp_slot_move("vmovdqu %ymm0, 16(%rsp)"),
            Some((true, "16", MoveSize::QQ))
        );
        assert_eq!(
            parse_fp_slot_move("movsd 16(%rsp), %xmm0"),
            Some((false, "16", MoveSize::SD))
        );
        // A bare `(%rsp)` is slot 0, with an empty displacement.
        assert_eq!(
            parse_fp_slot_move("movdqu %xmm0, (%rsp)"),
            Some((true, "", MoveSize::DQ))
        );
        // Same for the GP arms, so the guard costs no existing optimization.
        assert_eq!(
            parse_store_to_rbp_str("movq %rax, (%rsp)"),
            Some(("%rax", "", MoveSize::Q))
        );
        assert_eq!(
            parse_load_from_rbp_str("movq (%rbp), %rax"),
            Some(("", "%rax", MoveSize::Q))
        );
    }

    #[test]
    fn segment_qualified_accesses_classify_outside_the_slot_model() {
        // Shapes measured in tests/bench/k_seg_gs_copy.c at -O2.
        for line in [
            "    movdqu %xmm0, %gs:(%rbp)",
            "    movdqu %gs:(%rbp), %xmm0",
            "    movdqu %gs:16(%rbp), %xmm0",
            "    movdqu %gs:48(%rbp), %xmm0",
            "    movq %rax, %gs:(%rbp)",
            "    movsd %xmm0, %gs:8(%rbp)",
        ] {
            assert!(!is_slot_kind(line), "{line} must not be a slot access");
        }
        // The plain slot forms keep their precise classification, so the guard
        // costs nothing where the operand really is a slot.
        assert_eq!(
            classify_line("    movdqu %xmm0, 16(%rsp)").kind,
            LineKind::StoreXmmRbp {
                offset: 16,
                size: MoveSize::DQ
            }
        );
        assert_eq!(
            classify_line("    movdqu 16(%rsp), %xmm2").kind,
            LineKind::LoadXmmRbp {
                offset: 16,
                size: MoveSize::DQ
            }
        );
        assert!(matches!(
            classify_line("    movq %rax, -8(%rbp)").kind,
            LineKind::StoreRbp { offset: -8, .. }
        ));
    }
    /// The marker that makes every slot pass conservative about a segment
    /// access.  Classification alone is not enough: the line still reports an
    /// `rbp_offset`, and a pass that reasons about that offset must be told the
    /// address is opaque.
    #[test]
    fn a_segment_override_is_an_indirect_memory_access() {
        for line in [
            "    movdqu %xmm0, %gs:(%rbp)",
            "    movdqu %gs:(%rbp), %xmm0",
            "    movdqu %gs:16(%rbp), %xmm0",
            "    movq %rax, %fs:8(%rbp)",
            "    movl %eax, %gs:16(%rsp)",
            "    movsd %xmm0, %gs:8(%rbp)",
        ] {
            assert!(
                has_indirect_memory_access(line),
                "{line} addresses arbitrary memory"
            );
            assert!(
                classify_line(line).has_indirect_mem,
                "{line} must carry the marker into LineInfo"
            );
        }
        // The plain frame forms must stay precise: marking them indirect would
        // cost every slot optimization in ordinary code.
        for line in [
            "    movdqu %xmm0, 16(%rsp)",
            "    movq %rax, -8(%rbp)",
            "    movdqu 16(%rsp), %xmm2",
        ] {
            assert!(
                !has_indirect_memory_access(line),
                "{line} is a plain frame slot"
            );
        }
        // RIP-relative stays a fixed global address, not indirect.
        assert!(!has_indirect_memory_access(
            "    movq x@GOTTPOFF(%rip), %rax"
        ));
    }
    /// `rbp_offset` is what every offset-tracking pass reads, so a segment-
    /// qualified operand must report NONE rather than 0.  All four current
    /// callers gate on `has_indirect_mem` first, which the override also sets,
    /// so this pins the defence-in-depth guard in `parse_rbp_offset` itself.
    #[test]
    fn parse_rbp_offset_reports_none_for_a_segment_override() {
        for line in [
            "movdqu %xmm0, %gs:(%rbp)",
            "movdqu %gs:16(%rbp), %xmm0",
            "movq %rax, %fs:8(%rsp)",
        ] {
            assert_eq!(
                parse_rbp_offset(line),
                RBP_OFFSET_NONE,
                "{line} has no frame offset"
            );
        }
        // Plain slots keep their exact offsets, including the negative and the
        // bare form, so the guard costs nothing where it does not apply.
        assert_eq!(parse_rbp_offset("movdqu %xmm0, 16(%rsp)"), 16);
        assert_eq!(parse_rbp_offset("movq %rax, -24(%rbp)"), -24);
        assert_eq!(parse_rbp_offset("movq %rax, (%rsp)"), 0);
        // RIP-relative addressing is a fixed address, not a segment override.
        assert_eq!(
            parse_rbp_offset("movq x@GOTTPOFF(%rip), %rax"),
            RBP_OFFSET_NONE
        );
        // The marker reaches LineInfo through the classifier, which is the path
        // every pass actually consults.
        let info = classify_line("    movdqu %xmm0, %gs:(%rbp)");
        assert!(info.has_indirect_mem);
        assert_eq!(info.rbp_offset, RBP_OFFSET_NONE);
    }
}

#[cfg(test)]
mod pack_digest_tests {
    use super::*;

    /// Every variant shape at payload extremes.  Kept exhaustive by hand;
    /// the `match` in `pack` itself is the compile-time exhaustiveness
    /// guard for NEW variants, this list is the behavioural oracle for
    /// the EXISTING ones.
    fn kind_samples() -> Vec<LineKind> {
        let mut v = vec![
            LineKind::Nop,
            LineKind::Empty,
            LineKind::SelfMove,
            LineKind::Label,
            LineKind::Jmp,
            LineKind::JmpIndirect,
            LineKind::CondJmp,
            LineKind::Call,
            LineKind::Ret,
            LineKind::Cmp,
            LineKind::Directive,
            LineKind::InlineAsm,
        ];
        let sizes = [
            MoveSize::Q,
            MoveSize::L,
            MoveSize::W,
            MoveSize::B,
            MoveSize::SLQ,
            MoveSize::SD,
            MoveSize::SS,
            MoveSize::DQ,
            MoveSize::QQ,
        ];
        let offsets = [i32::MIN, -24, -1, 0, 1, 8, i32::MAX];
        let regs = [0u8, 1, 15, 31, REG_NONE];
        for &offset in &offsets {
            for &size in &sizes {
                for &reg in &regs {
                    v.push(LineKind::StoreRbp { reg, offset, size });
                    v.push(LineKind::LoadRbp { reg, offset, size });
                }
                v.push(LineKind::StoreXmmRbp { offset, size });
                v.push(LineKind::LoadXmmRbp { offset, size });
            }
        }
        for &reg in &regs {
            v.push(LineKind::Push { reg });
            v.push(LineKind::Pop { reg });
            v.push(LineKind::SetCC { reg });
            v.push(LineKind::Other { dest_reg: reg });
        }
        v
    }

    /// `pack` must be injective and `eq` must be exactly structural
    /// equality: for every pair in the sample cross product, packed-word
    /// equality, `PartialEq`, and field-wise structural identity (via the
    /// derived `Hash`-feeding `Debug` representation) must agree.
    #[test]
    fn pack_is_injective_and_eq() {
        let samples = kind_samples();
        for (i, a) in samples.iter().enumerate() {
            for (j, b) in samples.iter().enumerate() {
                let structurally_equal = format!("{a:?}") == format!("{b:?}");
                assert_eq!(
                    a.pack() == b.pack(),
                    structurally_equal,
                    "pack() equality must match structural equality: {a:?} vs {b:?} (i={i}, j={j})"
                );
                assert_eq!(
                    a == b,
                    structurally_equal,
                    "PartialEq must be structural equality: {a:?} vs {b:?}"
                );
            }
        }
    }

    /// Negative frame offsets (the common case: locals live below %rbp)
    /// must not smear sign bits across the discriminant or register
    /// fields of the packed word.
    #[test]
    fn pack_isolates_negative_offsets() {
        let a = LineKind::StoreRbp {
            reg: 0,
            offset: -8,
            size: MoveSize::Q,
        };
        let b = LineKind::LoadRbp {
            reg: 0,
            offset: -8,
            size: MoveSize::Q,
        };
        assert_ne!(a.pack(), b.pack(), "discriminant survives offset sign bits");
        assert_eq!(a.pack() >> 56, 2, "StoreRbp discriminant intact");
        assert_eq!(b.pack() >> 56, 3, "LoadRbp discriminant intact");
        assert_eq!(a.pack() & 0xff, 0, "reg field intact under negative offset");
    }

    /// Hand-written truth table for the structural predicate.  The expected
    /// bits are stated per line from the specification (control transfers,
    /// labels, calls, inline asm, comment markers and every directive except
    /// the byte-neutral annotation/alignment ones are structural), NOT re-derived
    /// from the production predicate: a re-derivation would only prove the code
    /// equals a copy of itself.
    #[test]
    fn structural_metadata_matches_truth_table() {
        let table: &[(&str, bool)] = &[
            ("", false),
            ("f:", true),
            ("    jmp .L1", true),
            ("    jne .L1", true),
            ("    jmpq *%rax", true),
            ("    call foo", true),
            ("    ret", true),
            ("# LCCC_CALL_ARGS 2", true),
            ("    movq %rax, %rbx", false),
            ("    nop", false),
            ("    .long .L1 - .Lbase", true),
            ("    .section .rodata", true),
            ("    .cfi_startproc", false),
            ("    .cfi_endproc", false),
            ("    .cfi_def_cfa_offset 16", false),
            ("    .loc 1 4 0", false),
            ("    .p2align 4", false),
            ("    .balign 16", false),
            ("    .align 8", false),
        ];
        for &(raw, expected) in table {
            assert_eq!(classify_line(raw).structural, expected, "{raw:?}");
        }
        assert!(
            opaque_line_info(0).structural,
            "the fail-closed inline-asm constructor is structural"
        );
    }

    #[test]
    fn set_kind_keeps_structural_bit_in_sync() {
        let call_text = "    call foo";
        let mut info = classify_line(call_text);
        assert!(info.structural, "a call is structural");
        let plain = classify_line("    movq %rax, %rbx");
        let trimmed = info.trimmed(call_text);
        info.set_kind(plain.kind, trimmed);
        assert_eq!(info.kind, plain.kind);
        assert!(
            !info.structural,
            "a call reclassified as an ordinary instruction must drop the barrier bit"
        );
        let mov_text = "    movq %rax, %rbx";
        let mut relabel = classify_line(mov_text);
        assert!(!relabel.structural);
        let mov_trimmed = relabel.trimmed(mov_text);
        relabel.set_kind(LineKind::Label, mov_trimmed);
        assert!(relabel.structural, "a label kind is structural");
    }

    #[test]
    fn structural_metadata_tracks_replace_and_nop_helpers() {
        let mut store = LineStore::new("    movq %rax, %rbx\n".to_string());
        let mut info = classify_line(store.get(0));
        assert!(!info.structural, "ordinary instruction is non-structural");

        replace_line(&mut store, &mut info, 0, ".Lfresh:".to_string());
        assert!(info.structural, "replacement label is structural");
        replace_line(&mut store, &mut info, 0, "    movq %rax, %rbx".to_string());
        assert!(
            !info.structural,
            "reclassified instruction is non-structural"
        );

        mark_nop(&mut info);
        assert!(!info.structural, "a deleted line is non-structural");
    }

    /// `digest_words` must separate every single-field change: two
    /// `LineInfo`s that differ in exactly one field must produce different
    /// word triples (this is the lossless-key property the liveness memo
    /// relies on -- a collision here would be a cache-correctness bug, not
    /// a performance bug).
    #[test]
    fn digest_words_separate_every_field() {
        let base = classify_line("    movq %rax, -8(%rbp)");
        let mut variants: Vec<(&str, LineInfo)> = Vec::new();
        let mut v = base;
        v.kind = LineKind::Cmp;
        variants.push(("kind", v));
        let mut v = base;
        v.ext_kind = ExtKind::Cltq;
        variants.push(("ext_kind", v));
        let mut v = base;
        v.trim_start = base.trim_start + 1;
        variants.push(("trim_start", v));
        let mut v = base;
        v.has_indirect_mem = !base.has_indirect_mem;
        variants.push(("has_indirect_mem", v));
        let mut v = base;
        v.rbp_offset = base.rbp_offset.wrapping_add(8);
        variants.push(("rbp_offset", v));
        let mut v = base;
        v.reg_refs = base.reg_refs ^ 0x8000;
        variants.push(("reg_refs", v));
        let mut v = base;
        v.pinned = !base.pinned;
        variants.push(("pinned", v));
        let mut v = base;
        v.structural = !base.structural;
        variants.push(("structural", v));
        let mut v = base;
        v.inert_dir = !base.inert_dir;
        variants.push(("inert_dir", v));
        let mut v = base;
        v.volatile_access = !base.volatile_access;
        variants.push(("volatile_access", v));
        let mut v = base;
        v.cfi = CfiMark::Start;
        variants.push(("cfi", v));
        let bw = base.digest_words();
        for (field, variant) in &variants {
            assert_ne!(
                variant.digest_words(),
                bw,
                "digest_words must separate a change in `{field}`"
            );
        }
        // And identical state must digest identically (determinism).
        assert_eq!(
            base.digest_words(),
            classify_line("    movq %rax, -8(%rbp)").digest_words()
        );
    }
}
