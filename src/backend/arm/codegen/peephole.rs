//! AArch64 peephole optimizer for assembly text.
//!
//! Operates on generated assembly text to eliminate redundant patterns from the
//! stack-based codegen. Lines are pre-parsed into `LineKind` enums so hot-path
//! pattern matching uses integer/enum comparisons instead of string parsing.
//!
//! ## Pass structure
//!
//! **Local passes** (iterative, up to 8 rounds): store/load elimination,
//! redundant branch removal, self-move elimination, move chain optimization,
//! branch-over-branch fusion, and move-immediate chain optimization.
//!
//! ## Optimizations
//!
//! 1. **Adjacent store/load elimination**: `str xN, [sp, #off]` followed by
//!    `ldr xN, [sp, #off]` — the load is redundant since the value is
//!    already in the register.
//!
//! 2. **Redundant branch elimination**: `b .LBBN` where `.LBBN:` is the
//!    immediately next non-empty line — falls through naturally.
//!
//! 3. **Self-move elimination**: `mov xN, xN` (64-bit) is a no-op.
//!    Note: `mov wN, wN` (32-bit) zeros upper 32 bits and is NOT eliminated.
//!
//! 4. **Move chain optimization**: `mov A, B; mov C, A` → `mov C, B`,
//!    enabling the first mov to become dead if A is unused.
//!
//! 5. **Branch-over-branch fusion**: `b.cc .Lskip; b .target; .Lskip:`
//!    → `b.!cc .target` (invert condition, eliminate skip label).  The same
//!    fold applies to the compare-and-branch heads `cbz`/`cbnz` and the
//!    bit-test heads `tbz`/`tbnz`, which invert into each other
//!    (`cbnz x0, .Lskip; b .target; .Lskip:` → `cbz x0, .target`).
//!
//! 6. **Move-immediate chain**: `mov xN, #imm; mov xM, xN` where xN is a
//!    scratch register (x0-x15) → `mov xM, #imm` when safe.

// ── Line classification types ────────────────────────────────────────────────

// AUDITED ADOPTION of levkropp ARM peephole passes (session 30, commits
// aadab341/e20cdf6e/de451e57/b712c79c/89111a1f/8a052b9a/339cdb8b/69bbce24):
// forward_fp_slot_loads, fuse_fp_adjacent_pairs, eliminate_repeated_slot_loads,
// eliminate_overwritten_moves, fold_zext_move_chains, eliminate_redundant_sxtb,
// eliminate_overwritten_stores, sink_loop_carried_stores, and the GDSE rewrite
// (escape analysis for sp-derived bases + loop-variant base -> whole-frame
// reads, which also fixes the e03da2f iteration-0-offset unsoundness class).
// Every pass individually audited: movk excluded from MoveWide overwrites,
// store/branch/compare excluded from register-write helpers, gap hazards in
// ldp/stp fusion checked (partner-reg mention, dest write, base write), and
// store sinking requires call-free single-exit label-free regions with the
// stored register surviving to the backedge. Per-pass env gates retained for
// bisection: CCC_NO_FP_PAIR, CCC_NO_SLOT_LOAD_DEDUP, CCC_NO_FP_SLOT_FWD,
// CCC_NO_STORE_DSE, CCC_NO_STORE_SINK, CCC_NO_GDSE, CCC_NO_REUSE_STACK_LOADS.
use crate::common::fx_hash::{FxHashMap, FxHashSet};

#[path = "peephole_late.rs"]
pub(super) mod late;

/// Compact classification of an assembly line.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LineKind {
    /// Deleted / blank
    Nop,
    /// `str xN/wN, [sp, #off]` — store to stack (via sp)
    StoreSp { reg: u8, offset: i32, is_word: bool },
    /// `ldr xN/wN, [sp, #off]` — load from stack (via sp)
    LoadSp { reg: u8, offset: i32, is_word: bool },
    /// `ldrsw xN, [sp, #off]` — load signed word from stack
    LoadswSp { reg: u8, offset: i32 },
    /// `ldrsb xN, [xM]` — load signed byte (general)
    LoadsbReg,
    /// `stp xN, xM, [sp, #off]` — store pair to stack
    StorePairSp,
    /// `ldp xN, xM, [sp, #off]` — load pair from stack
    LoadPairSp,
    /// `mov xN, xM` — register-to-register move.
    /// `is_32bit` indicates whether this is a w-register (32-bit) move.
    /// On AArch64, `mov wN, wM` zeros the upper 32 bits of the destination,
    /// so it is NOT equivalent to `mov xN, xM`.
    Move { dst: u8, src: u8, is_32bit: bool },
    /// `mov xN, #imm` — move immediate to register
    MoveImm { dst: u8 },
    /// `movz/movn xN, #imm` — move wide immediate
    MoveWide { dst: u8 },
    /// `sxtw xN, wM` — sign-extend word to doubleword
    Sxtw { dst: u8, src: u8 },
    /// `b .label` — unconditional branch
    Branch,
    /// `b.cc .label` — conditional branch
    CondBranch,
    /// `cbz/cbnz xN, .label` — compare and branch on (non-)zero
    CmpBranch,
    /// Label (`.LBBx:` etc.)
    Label,
    /// `ret`
    Ret,
    /// `bl func` — branch with link (function call)
    Call,
    /// `cmp` or `cmn` instruction
    Compare,
    /// `add`, `sub`, or other ALU instruction
    Alu,
    /// `str`/`ldr` to non-sp addresses (e.g., `str w1, [x9]`)
    MemOther,
    /// Assembler directive (`.section`, `.globl`, etc.)
    Directive,
    /// Any other instruction
    Other,
}

/// AArch64 register IDs for pattern matching.
/// We map x0-x30, sp, and w0-w30 to the same set (register number).
const REG_NONE: u8 = 255;

/// Parse an AArch64 register name to an internal ID (0-30, or special).
/// x0/w0 → 0, x1/w1 → 1, ..., x30/w30 → 30, sp → 31, xzr/wzr → 32.
fn parse_reg(name: &str) -> u8 {
    let name = name.trim();
    if let Some(n) = name.strip_prefix('x').or_else(|| name.strip_prefix('w')) {
        if let Ok(num) = n.parse::<u8>() {
            if num <= 30 {
                return num;
            }
        }
        if n == "zr" {
            return 32; // zero register
        }
    }
    if name == "sp" {
        return 31;
    }
    REG_NONE
}

// ── Implicit register operands (central oracle) ─────────────────────────────

/// One A64 instruction's implicit (reads, writes) over the family numbering
/// of `parse_reg` (0..=30 = x0..x30, 31 = sp).
///
/// AArch64 names almost every register it touches; exactly three effects are
/// invisible to a textual scan:
///   * `bl sym` links through x30 — a WRITE of family 30 with no `x30`
///     token anywhere in the text (`blr xN` likewise links x30, while
///     reading the branch-target register xN it names).
///   * `ret` returns through x30 — an implicit READ of family 30 (or of the
///     register the `ret xN` form names explicitly).
///   * pre-indexed (`[xN, #imm]!`) and post-indexed (`[xN], #imm`) memory
///     forms WRITE their base register after the access — the emitter
///     produces them (`strb w12, [x9], #1` in the byte-copy loops,
///     `ldp x29, x30, [sp], #frame` in every epilogue), but the base token
///     sits inside the address operand where every destination-oriented
///     scan ignores it.  The base read (addressing) is already visible as
///     an explicit mention; the WRITE is what passes miss.
/// Everything else (`svc`/`dmb`/`dsb`/`isb`/`msr`/`nop`/hint) touches no GP
/// register.  Unknown mnemonics yield (0, 0) — callers keep their own
/// conservative fallbacks for those, exactly as the x86-64 oracle's
/// consumers do.
fn classify_implicit_operands_a64(line: &str) -> (u64, u64) {
    const X30: u64 = 1 << 30;
    let t = line.trim();
    if t.is_empty() {
        return (0, 0);
    }
    let (mnem, rest) = match t.split_once(char::is_whitespace) {
        Some((m, r)) => (m, r.trim()),
        None => (t, ""),
    };
    if mnem.starts_with('.') || mnem.starts_with('#') || mnem.starts_with('/') {
        // Directives, comments and labels name no instruction.
        return (0, 0);
    }
    match mnem {
        "bl" => (0, X30),
        "blr" => {
            let r = parse_reg(rest);
            let reads = if r <= 30 { 1u64 << r } else { 0 };
            (reads, X30)
        }
        "br" => {
            let r = parse_reg(rest);
            (if r <= 30 { 1u64 << r } else { 0 }, 0)
        }
        "ret" => {
            // Bare `ret` returns through the link register; `ret xN` names
            // its target explicitly (and is then not an implicit read).
            if rest.is_empty() { (X30, 0) } else { (0, 0) }
        }
        _ => {
            let writes = match writeback_base(rest) {
                Some(b) if b <= 31 => 1u64 << b,
                _ => 0,
            };
            (0, writes)
        }
    }
}

/// The base register of a pre-indexed (`…]!`) or post-indexed (`…], #imm`)
/// memory operand in the operand text `rest`, if any.
///
/// The closing bracket decides the form: `!` right after it is a pre-index,
/// a `,` right after it is a post-index; anything else leaves the base
/// untouched.  Only the FIRST bracketed address is examined — A64 addressing
/// modes never contain a second bracket pair, and `.cfi`/data directives do
/// not reach this parser (their lines are filtered by mnemonic above).
fn writeback_base(rest: &str) -> Option<u8> {
    let open = rest.find('[')?;
    let close = open + rest[open..].find(']')?;
    let after = rest[close + 1..].trim_start();
    if !(after.starts_with('!') || after.starts_with(',')) {
        return None;
    }
    let inner = &rest[open + 1..close];
    let base = inner.split(',').next()?.trim();
    match parse_reg(base) {
        REG_NONE => None,
        r => Some(r),
    }
}

/// True when the line implicitly writes family `num` (the write half of
/// [`classify_implicit_operands_a64`]).
fn implicitly_writes_a64(line: &str, num: u8) -> bool {
    num <= 31 && (classify_implicit_operands_a64(line).1 >> num) & 1 != 0
}

/// Return the x-register name for a given ID.
fn xreg_name(id: u8) -> &'static str {
    match id {
        0 => "x0",
        1 => "x1",
        2 => "x2",
        3 => "x3",
        4 => "x4",
        5 => "x5",
        6 => "x6",
        7 => "x7",
        8 => "x8",
        9 => "x9",
        10 => "x10",
        11 => "x11",
        12 => "x12",
        13 => "x13",
        14 => "x14",
        15 => "x15",
        16 => "x16",
        17 => "x17",
        18 => "x18",
        19 => "x19",
        20 => "x20",
        21 => "x21",
        22 => "x22",
        23 => "x23",
        24 => "x24",
        25 => "x25",
        26 => "x26",
        27 => "x27",
        28 => "x28",
        29 => "x29",
        30 => "x30",
        31 => "sp",
        32 => "xzr",
        _ => "??",
    }
}

/// Return the w-register name for a given ID.
fn wreg_name(id: u8) -> &'static str {
    match id {
        0 => "w0",
        1 => "w1",
        2 => "w2",
        3 => "w3",
        4 => "w4",
        5 => "w5",
        6 => "w6",
        7 => "w7",
        8 => "w8",
        9 => "w9",
        10 => "w10",
        11 => "w11",
        12 => "w12",
        13 => "w13",
        14 => "w14",
        15 => "w15",
        16 => "w16",
        17 => "w17",
        18 => "w18",
        19 => "w19",
        20 => "w20",
        21 => "w21",
        22 => "w22",
        23 => "w23",
        24 => "w24",
        25 => "w25",
        26 => "w26",
        27 => "w27",
        28 => "w28",
        29 => "w29",
        30 => "w30",
        32 => "wzr",
        _ => "??",
    }
}

// ── Line classification ──────────────────────────────────────────────────────

/// Classify a single assembly line into a LineKind.
fn classify_line(line: &str) -> LineKind {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || trimmed.starts_with(RET_BITS_MARKER)
        || trimmed.starts_with(TAIL_READS_MARKER)
    {
        return LineKind::Nop;
    }

    // Labels end with ':'
    if trimmed.ends_with(':') {
        return LineKind::Label;
    }

    // Directives start with '.'
    if trimmed.starts_with('.') {
        return LineKind::Directive;
    }

    // str xN/wN, [sp, #off]
    if let Some(rest) = trimmed.strip_prefix("str ") {
        if let Some(info) = parse_sp_mem_op(rest) {
            return LineKind::StoreSp {
                reg: info.0,
                offset: info.1,
                is_word: info.2,
            };
        }
        return LineKind::MemOther;
    }

    // strb wN, [xM]  — byte store
    if trimmed.starts_with("strb ") || trimmed.starts_with("strh ") {
        return LineKind::MemOther;
    }

    // ldr xN/wN, [sp, #off]
    if let Some(rest) = trimmed.strip_prefix("ldr ") {
        if let Some(info) = parse_sp_mem_op(rest) {
            return LineKind::LoadSp {
                reg: info.0,
                offset: info.1,
                is_word: info.2,
            };
        }
        return LineKind::MemOther;
    }

    // ldrsw xN, [sp, #off]
    if let Some(rest) = trimmed.strip_prefix("ldrsw ") {
        if let Some((reg_str, addr)) = rest.split_once(", ") {
            let reg = parse_reg(reg_str.trim());
            if reg != REG_NONE {
                if let Some(offset) = parse_sp_offset(addr.trim()) {
                    return LineKind::LoadswSp { reg, offset };
                }
            }
        }
        return LineKind::MemOther;
    }

    // ldrsb
    if trimmed.starts_with("ldrsb ")
        || trimmed.starts_with("ldrsh ")
        || trimmed.starts_with("ldrb ")
        || trimmed.starts_with("ldrh ")
    {
        return LineKind::LoadsbReg;
    }

    // stp (store pair)
    if trimmed.starts_with("stp ") {
        if trimmed.contains("[sp") {
            return LineKind::StorePairSp;
        }
        return LineKind::MemOther;
    }

    // ldp (load pair)
    if trimmed.starts_with("ldp ") {
        if trimmed.contains("[sp") {
            return LineKind::LoadPairSp;
        }
        return LineKind::MemOther;
    }

    // mov xN, xM  or  mov xN, #imm  or  mov xN, :lo12:sym etc.
    if let Some(rest) = trimmed.strip_prefix("mov ") {
        // Avoid matching movz, movn, movk
        if !trimmed.starts_with("movz")
            && !trimmed.starts_with("movn")
            && !trimmed.starts_with("movk")
        {
            if let Some((dst_str, src_str)) = rest.split_once(", ") {
                let dst_trimmed = dst_str.trim();
                let dst = parse_reg(dst_trimmed);
                if dst != REG_NONE {
                    let src_trimmed = src_str.trim();
                    if src_trimmed.starts_with('#') || src_trimmed.starts_with('-') {
                        return LineKind::MoveImm { dst };
                    }
                    let src = parse_reg(src_trimmed);
                    if src != REG_NONE {
                        let is_32bit = dst_trimmed.starts_with('w');
                        return LineKind::Move { dst, src, is_32bit };
                    }
                    // mov xN, :lo12:symbol etc.
                    return LineKind::MoveImm { dst };
                }
            }
        }
    }

    // movz / movn / movk
    if trimmed.starts_with("movz ") || trimmed.starts_with("movn ") {
        if let Some((_, rest)) = trimmed.split_once(' ') {
            if let Some((dst_str, _)) = rest.split_once(", ") {
                let dst = parse_reg(dst_str.trim());
                if dst != REG_NONE {
                    return LineKind::MoveWide { dst };
                }
            }
        }
        return LineKind::Other;
    }

    // movk is an update, not a fresh definition
    if trimmed.starts_with("movk ") {
        return LineKind::Other;
    }

    // sxtw xN, wM
    if let Some(rest) = trimmed.strip_prefix("sxtw ") {
        if let Some((dst_str, src_str)) = rest.split_once(", ") {
            let dst = parse_reg(dst_str.trim());
            let src = parse_reg(src_str.trim());
            if dst != REG_NONE && src != REG_NONE {
                return LineKind::Sxtw { dst, src };
            }
        }
    }

    // Unconditional branch: b .label (but not bl, b.cc)
    if trimmed.starts_with("b ") && !trimmed.starts_with("bl ") && !trimmed.starts_with("b.") {
        return LineKind::Branch;
    }

    // Conditional branch: b.eq, b.ne, b.lt, b.ge, b.gt, b.le, b.hi, b.ls, b.cs, b.cc, etc.
    if trimmed.starts_with("b.") {
        return LineKind::CondBranch;
    }

    // cbz/cbnz/tbz/tbnz
    if trimmed.starts_with("cbz ")
        || trimmed.starts_with("cbnz ")
        || trimmed.starts_with("tbz ")
        || trimmed.starts_with("tbnz ")
    {
        return LineKind::CmpBranch;
    }

    // ret
    if trimmed == "ret" {
        return LineKind::Ret;
    }

    // bl (branch and link = call)
    if trimmed.starts_with("bl ") || trimmed.starts_with("blr ") {
        return LineKind::Call;
    }

    // br xN (indirect branch = control flow barrier)
    if trimmed.starts_with("br ") {
        return LineKind::Branch;
    }

    // cmp/cmn
    if trimmed.starts_with("cmp ") || trimmed.starts_with("cmn ") {
        return LineKind::Compare;
    }

    // ALU: add, sub, and, orr, eor, lsl, lsr, asr, mul, etc.
    if trimmed.starts_with("add ")
        || trimmed.starts_with("sub ")
        || trimmed.starts_with("and ")
        || trimmed.starts_with("orr ")
        || trimmed.starts_with("eor ")
        || trimmed.starts_with("mul ")
        || trimmed.starts_with("neg ")
        || trimmed.starts_with("mvn ")
        || trimmed.starts_with("lsl ")
        || trimmed.starts_with("lsr ")
        || trimmed.starts_with("asr ")
        || trimmed.starts_with("madd ")
        || trimmed.starts_with("msub ")
        || trimmed.starts_with("sdiv ")
        || trimmed.starts_with("udiv ")
        || trimmed.starts_with("adds ")
        || trimmed.starts_with("subs ")
    {
        return LineKind::Alu;
    }

    LineKind::Other
}

/// Parse `xN/wN, [sp, #off]` and return (reg_id, offset, is_word).
fn parse_sp_mem_op(rest: &str) -> Option<(u8, i32, bool)> {
    let (reg_str, addr) = rest.split_once(", ")?;
    let reg_str = reg_str.trim();
    let is_word = reg_str.starts_with('w');
    let reg = parse_reg(reg_str);
    if reg == REG_NONE {
        return None;
    }
    let offset = parse_sp_offset(addr.trim())?;
    Some((reg, offset, is_word))
}

/// Parse `[sp, #off]` or `[sp]` and return the offset.
fn parse_sp_offset(addr: &str) -> Option<i32> {
    // [sp] — zero offset
    if addr == "[sp]" {
        return Some(0);
    }
    // [sp, #N] or [sp, #-N]
    if addr.starts_with("[sp, #") && addr.ends_with(']') {
        let inner = &addr[6..addr.len() - 1]; // strip "[sp, #" and "]"
        return inner.parse::<i32>().ok();
    }
    // [sp, #N]! (pre-index) — not a simple stack slot access
    None
}

/// The symbol of a tail branch `b sym`: a direct branch whose target is not
/// a local label (`.L*`) or a numeric local label (`1f`/`1b`) -- a sibling
/// call leaving the function.
fn tail_branch_target(line: &str) -> Option<&str> {
    let target = line.trim().strip_prefix("b ")?.trim();
    let numeric_local = target.len() > 1
        && target.ends_with(['f', 'b'])
        && target[..target.len() - 1]
            .bytes()
            .all(|b| b.is_ascii_digit());
    (!target.is_empty()
        && !target.starts_with('.')
        && !numeric_local
        && !target.contains(char::is_whitespace))
    .then_some(target)
}

/// What a tail branch reads: the argument registers the sibling call takes
/// (exactly, from its `TAIL_READS_MARKER` row, else all of x0-x8), the
/// static chain, the callee-saved registers our caller expects back, and
/// the link register the callee returns through.
fn tail_branch_reads(marker: Option<&str>) -> u64 {
    let args = marker
        .and_then(|m| m.trim_start().strip_prefix(TAIL_READS_MARKER))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|mask| mask.parse::<u64>().ok())
        .map_or(A64_ARG_GP, |mask| mask & A64_ARG_GP);
    args | A64_CHAIN_GP | A64_CALLEE_SAVED_GP | (1u64 << 29) | (1u64 << 30)
}

/// The `TAIL_READS_MARKER` row of the tail branch on line `at`.  The emitter
/// writes it immediately before the branch; passes delete lines by marking
/// them `Nop` (their text stays) and hide directives, so the walk skips
/// those -- but stops at any real line, and at a deleted label or control
/// transfer, which would pair the branch with another branch's row.  `None`
/// then: the reader falls back to every argument register.
fn tail_marker_before<'a>(lines: &'a [String], kinds: &[LineKind], at: usize) -> Option<&'a str> {
    for j in (0..at.min(lines.len())).rev() {
        let t = lines[j].trim_start();
        if t.starts_with(TAIL_READS_MARKER) {
            return Some(t);
        }
        if !matches!(kinds[j], LineKind::Nop | LineKind::Directive) {
            return None;
        }
        if matches!(
            classify_line(t),
            LineKind::Label
                | LineKind::Branch
                | LineKind::CondBranch
                | LineKind::CmpBranch
                | LineKind::Ret
                | LineKind::Call
        ) {
            return None;
        }
    }
    None
}

/// The target register of an indirect sibling call's `br xN`: a `br` with
/// a `TAIL_READS_MARKER` row before it.  A `br` without one is a jump-table
/// or computed-goto branch inside the function, whose successors are
/// unknown.
fn sibling_br_target(lines: &[String], kinds: &[LineKind], k: usize) -> Option<u8> {
    let reg = lines[k].trim().strip_prefix("br ")?.trim();
    let r = parse_reg(reg);
    (kinds[k] == LineKind::Branch && r <= 30 && tail_marker_before(lines, kinds, k).is_some())
        .then_some(r)
}

/// Whether line `k` is a sibling call's tail -- `b sym`
/// (`tail_branch_target`) or an indirect one's `br xN`
/// (`sibling_br_target`) -- an exit of the function with no successor.
fn is_sibling_exit(lines: &[String], kinds: &[LineKind], k: usize) -> bool {
    kinds[k] == LineKind::Branch
        && (tail_branch_target(&lines[k]).is_some() || sibling_br_target(lines, kinds, k).is_some())
}

/// What line `k` reads as a sibling call's tail (`is_sibling_exit`):
/// `tail_branch_reads` over its marker row, and an indirect branch's target
/// register.  0 for every other line.  The single source of these reads for
/// every liveness model that treats the tail as an exit (`Liveness::build`,
/// the X-view model, `abi_liveness`).
fn tail_exit_reads(lines: &[String], kinds: &[LineKind], k: usize) -> u64 {
    if kinds[k] != LineKind::Branch {
        return 0;
    }
    if tail_branch_target(&lines[k]).is_some() {
        return tail_branch_reads(tail_marker_before(lines, kinds, k));
    }
    match sibling_br_target(lines, kinds, k) {
        Some(r) => tail_branch_reads(tail_marker_before(lines, kinds, k)) | 1u64 << r,
        None => 0,
    }
}

/// Extract branch target from `b .label` or `b label`.
fn branch_target(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    // Match "b .label" but not "br xN" (indirect branch)
    if let Some(rest) = trimmed.strip_prefix("b ") {
        let target = rest.trim();
        // Must start with '.' (a label), not a register
        if target.starts_with('.') {
            return Some(target);
        }
    }
    None
}

/// Extract the condition code and target from a conditional branch.
/// `b.eq .label` → Some(("eq", ".label"))
fn cond_branch_parts(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix("b.") {
        if let Some((cc, target)) = rest.split_once(' ') {
            return Some((cc, target.trim()));
        }
    }
    None
}

/// Extract the mnemonic, the operands that precede the branch target, and the
/// target from a compare-and-branch.
///
/// `cbz x0, .Lskip` → `Some(("cbz", "x0", ".Lskip"))`
/// `tbz w1, #3, .Lskip` → `Some(("tbz", "w1, #3", ".Lskip"))`
fn cmp_branch_parts(line: &str) -> Option<(&str, &str, &str)> {
    let trimmed = line.trim();
    let (mnemonic, args) = trimmed.split_once(' ')?;
    match mnemonic {
        "cbz" | "cbnz" | "tbz" | "tbnz" => {}
        _ => return None,
    }
    let comma = args.rfind(',')?;
    let operands = args[..comma].trim_end();
    let target = args[comma + 1..].trim();
    if operands.is_empty() || target.is_empty() {
        return None;
    }
    Some((mnemonic, operands, target))
}

/// Invert a compare-and-branch mnemonic (`cbz` ↔ `cbnz`, `tbz` ↔ `tbnz`).
fn invert_cmp_branch(mnemonic: &str) -> Option<&'static str> {
    match mnemonic {
        "cbz" => Some("cbnz"),
        "cbnz" => Some("cbz"),
        "tbz" => Some("tbnz"),
        "tbnz" => Some("tbz"),
        _ => None,
    }
}

/// Invert a condition code.
fn invert_condition(cc: &str) -> Option<&'static str> {
    match cc {
        "eq" => Some("ne"),
        "ne" => Some("eq"),
        "lt" => Some("ge"),
        "ge" => Some("lt"),
        "gt" => Some("le"),
        "le" => Some("gt"),
        "hi" => Some("ls"),
        "ls" => Some("hi"),
        "hs" | "cs" => Some("lo"),
        "lo" | "cc" => Some("hs"),
        "mi" => Some("pl"),
        "pl" => Some("mi"),
        "vs" => Some("vc"),
        "vc" => Some("vs"),
        _ => None,
    }
}

/// Extract label name from a label line (strip trailing `:`)
fn label_name(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    trimmed.strip_suffix(':')
}

// ── Main entry point ─────────────────────────────────────────────────────────

/// Stand-in text for a protected line while the passes run: it names no
/// register and matches no pattern.  Never emitted.
const OPAQUE_LINE: &str = "# lccc_a64_inline_asm_opaque";

/// Separator of the call-argument annotation `bl f // lccc-call-reads M`:
/// `M` is the decimal mask of the GP registers (bit N = xN, N <= 8) the
/// callee takes values in, from the emitter's authoritative argument
/// classification (`calls::call_gp_arg_reads`).  It replaces the blanket
/// "every call reads x0-x8" (`a64_call_reads`), which kept every dead
/// argument-register move in front of a call and stopped the entry-copy
/// coalescer at every call.  Only direct calls carry it -- `bl` takes no
/// register operand, so no operand parser sees the comment -- and
/// `peephole_optimize` strips it from every line it returns.
pub(super) const CALL_READS_TAG: &str = " // lccc-call-reads ";

/// The prologue's narrow-result annotation `// lccc-ret-bits N`: the
/// function returns an N-bit integer (8, 16 or 32), whose bits above N in x0
/// AAPCS64 leaves unspecified.  Classified `Nop`, so no pass sees it and the
/// output never carries it.
pub(super) const RET_BITS_MARKER: &str = "// lccc-ret-bits ";
/// The row a sibling call's tail branch carries just before it: the
/// suppressed call's `CALL_READS_TAG` mask and narrow-argument widths, so the
/// late passes treat `b target` like the call it replaced.  Classified as a
/// deleted line, never emitted.
pub(super) const TAIL_READS_MARKER: &str = "// lccc-tail-reads ";

/// `asm` without call annotations (`CALL_READS_TAG`), for the paths that
/// return the text unoptimized.  Inline-assembly bodies (`#APP` ..
/// `#NO_APP`) are user text and pass through untouched.
fn strip_call_annotations(asm: String) -> String {
    if !asm.contains(CALL_READS_TAG)
        && !asm.contains(RET_BITS_MARKER)
        && !asm.contains(TAIL_READS_MARKER)
    {
        return asm;
    }
    let mut out = String::with_capacity(asm.len());
    let mut user_text = false;
    for line in asm.lines() {
        match line.trim() {
            "#APP" => user_text = true,
            "#NO_APP" => user_text = false,
            _ => {}
        }
        if !user_text
            && (line.trim_start().starts_with(RET_BITS_MARKER)
                || line.trim_start().starts_with(TAIL_READS_MARKER))
        {
            continue;
        }
        let code = match line.split_once(CALL_READS_TAG) {
            Some((code, _)) if !user_text => code,
            _ => line,
        };
        out.push_str(code);
        out.push('\n');
    }
    out
}

/// Run peephole optimization on AArch64 assembly text.
/// Returns the optimized assembly string.
pub fn peephole_optimize(asm: String) -> String {
    if std::env::var("CCC_NO_PEEPHOLE").is_ok() {
        return strip_call_annotations(asm);
    }
    let mut lines: Vec<String> = asm.lines().map(String::from).collect();
    let mut kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
    let mut n = lines.len();

    if n == 0 {
        return asm;
    }
    // Functions holding inline assembly stay byte-for-byte as emitted (see
    // `peephole_common::inline_asm_protected_ranges`); labels and CFI bounds
    // stay visible as the boundaries the passes segment by.  The originals go
    // back in order at the end: passes may insert lines (`n` is re-read
    // below), so the placeholders, not their indices, are the bookmarks.
    // Either marker: a stray `#NO_APP` is malformed input, not plain text.
    let protected_ranges = if asm.contains("#APP") || asm.contains("#NO_APP") {
        match inline_asm_protected_ranges(&lines) {
            Some(ranges) => ranges,
            None => return strip_call_annotations(asm),
        }
    } else {
        Vec::new()
    };
    let has_opaque = !protected_ranges.is_empty();
    let mut protected: Vec<String> = Vec::new();
    for range in protected_ranges {
        for i in range {
            let t = lines[i].trim();
            if kinds[i] == LineKind::Label || t == ".cfi_startproc" || t == ".cfi_endproc" {
                continue;
            }
            protected.push(std::mem::replace(&mut lines[i], OPAQUE_LINE.to_string()));
            kinds[i] = LineKind::Other;
        }
    }
    crate::backend::peephole_common::hide_debug_rows(&lines, &mut kinds, LineKind::Nop);

    // Phase 1: Iterative local passes (up to 8 rounds)
    let rotate = std::env::var("CCC_NO_LOOP_ROTATE").is_err();
    // Block merging is off beside an opaque function: branches inside it are
    // hidden, so its labels look unreferenced to the merge's CFG.
    let merge_blocks = !has_opaque && std::env::var("CCC_NO_IDENTICAL_BLOCK_MERGE").is_err();
    let coalesce_entry = std::env::var("CCC_NO_ENTRY_COPY_COALESCE").is_err();
    let mut changed = true;
    let mut rounds = 0;
    while changed && rounds < 8 {
        changed = false;
        changed |= eliminate_adjacent_store_load(&mut lines, &mut kinds, n);
        changed |= eliminate_redundant_branches(&lines, &mut kinds, n);
        changed |= eliminate_self_moves(&lines, &mut kinds, n);
        changed |= eliminate_redundant_sxtw(&mut lines, &mut kinds, n);
        changed |= eliminate_redundant_sxtb(&mut lines, &mut kinds, n);
        changed |= fold_narrow_sign_tests(&mut lines, &mut kinds, n);
        changed |= fold_extensions_into_loads(&mut lines, &mut kinds, n);
        changed |= eliminate_redundant_zext_and(&mut lines, &mut kinds, n);
        changed |= fuse_and_cmp_zero(&mut lines, &mut kinds, n);
        changed |= fold_sign_mask_abs_to_cneg(&mut lines, &mut kinds, n);
        changed |= eliminate_dead_pre_ret_moves(&mut lines, &mut kinds, n);
        changed |= drop_unobservable_return_extensions(&mut lines, &mut kinds, n);
        changed |= eliminate_move_chains(&mut lines, &mut kinds, n);
        changed |= fold_zext_move_chains(&mut lines, &mut kinds, n);
        changed |= per_function(&mut lines, &mut kinds, n, propagate_address_aliases);
        if merge_blocks {
            changed |= merge_identical_blocks(&mut lines, &mut kinds, n);
        }
        changed |= forward_fp_slot_loads(&mut lines, &mut kinds, n);
        changed |= fuse_fp_adjacent_pairs(&mut lines, &mut kinds, n);
        changed |= eliminate_repeated_slot_loads(&mut lines, &mut kinds, n);
        changed |= thread_spill_slots(&mut lines, &mut kinds, n);
        changed |= hoist_loop_invariant_remats(&mut lines, &mut kinds, n);
        n = lines.len();
        changed |= cse_adrp_remat_pairs(&mut lines, &mut kinds, n);
        changed |= fold_destructive_pointer_updates(&mut lines, &mut kinds, n);
        changed |= fold_zero_stores(&mut lines, &mut kinds, n);
        changed |= fuse_branch_over_branch(&mut lines, &mut kinds, n);
        changed |= thread_trampolines(&mut lines, &mut kinds, n);
        // After the folds: dead staging movs (their patterns must win first).
        changed |= eliminate_overwritten_moves(&lines, &mut kinds, n);
        changed |= eliminate_overwritten_stores(&lines, &mut kinds, n);
        // Last: every pattern pass above (chain folds, remat CSE, slot
        // threading) matches the accumulator shapes these two rewrite.
        changed |= per_function(&mut lines, &mut kinds, n, retarget_defs_into_copies);
        changed |= per_function(&mut lines, &mut kinds, n, fold_cset_add_to_cinc);
        changed |= per_function(&mut lines, &mut kinds, n, eliminate_dead_moves);
        changed |= per_function(
            &mut lines,
            &mut kinds,
            n,
            late::drop_narrow_call_arg_extensions,
        );
        if rotate && per_function(&mut lines, &mut kinds, n, rotate_simple_loops) {
            changed = true;
            n = split_multiline_slots(&mut lines, &mut kinds);
        }
        rounds += 1;
    }

    // Phase 2: Global passes
    //
    // Global store forwarding is disabled: same-register NOP elimination has a
    // remaining correctness bug in complex float-array code (test 0036_0041).
    // The root cause is not yet identified — it appears correct within a basic
    // block but produces wrong output. Until this is fixed, GSF is skipped.
    //
    // Copy propagation and dead store elimination are independent and safe.
    propagate_register_copies(&mut lines, &mut kinds, n);
    reuse_stack_loads_within_blocks(&mut lines, &mut kinds, n);
    propagate_register_copies(&mut lines, &mut kinds, n);
    eliminate_dead_call_staging_moves(&lines, &mut kinds, n);
    if std::env::var("CCC_NO_GDSE").is_err() {
        global_dead_store_elimination(&lines, &mut kinds, n);
    }
    // After rotation (phase 1) and dead-store cleanup: sink loop-carried
    // slot-home stores out of bottom-tested loops.
    if sink_loop_carried_stores(&mut lines, &mut kinds, n) {
        n = split_multiline_slots(&mut lines, &mut kinds);
    }

    // Phase 3: Local cleanup after global passes (up to 4 rounds)
    {
        let mut changed2 = true;
        let mut rounds2 = 0;
        while changed2 && rounds2 < 4 {
            changed2 = false;
            changed2 |= eliminate_adjacent_store_load(&mut lines, &mut kinds, n);
            changed2 |= eliminate_redundant_branches(&lines, &mut kinds, n);
            changed2 |= eliminate_self_moves(&lines, &mut kinds, n);
            changed2 |= eliminate_redundant_sxtw(&mut lines, &mut kinds, n);
            changed2 |= eliminate_redundant_sxtb(&mut lines, &mut kinds, n);
            changed2 |= fold_narrow_sign_tests(&mut lines, &mut kinds, n);
            changed2 |= fold_extensions_into_loads(&mut lines, &mut kinds, n);
            changed2 |= eliminate_redundant_zext_and(&mut lines, &mut kinds, n);
            changed2 |= fuse_and_cmp_zero(&mut lines, &mut kinds, n);
            changed2 |= fold_sign_mask_abs_to_cneg(&mut lines, &mut kinds, n);
            changed2 |= eliminate_dead_pre_ret_moves(&mut lines, &mut kinds, n);
            changed2 |= drop_unobservable_return_extensions(&mut lines, &mut kinds, n);
            changed2 |= eliminate_move_chains(&mut lines, &mut kinds, n);
            changed2 |= fold_zext_move_chains(&mut lines, &mut kinds, n);
            changed2 |= per_function(&mut lines, &mut kinds, n, propagate_address_aliases);
            if merge_blocks {
                changed2 |= merge_identical_blocks(&mut lines, &mut kinds, n);
            }
            if coalesce_entry {
                changed2 |= coalesce_entry_copies(&mut lines, &mut kinds, n);
            }
            changed2 |= forward_fp_slot_loads(&mut lines, &mut kinds, n);
            changed2 |= fuse_fp_adjacent_pairs(&mut lines, &mut kinds, n);
            changed2 |= eliminate_repeated_slot_loads(&mut lines, &mut kinds, n);
            changed2 |= thread_spill_slots(&mut lines, &mut kinds, n);
            changed2 |= hoist_loop_invariant_remats(&mut lines, &mut kinds, n);
            n = lines.len();
            changed2 |= cse_adrp_remat_pairs(&mut lines, &mut kinds, n);
            changed2 |= fold_destructive_pointer_updates(&mut lines, &mut kinds, n);
            changed2 |= fold_zero_stores(&mut lines, &mut kinds, n);
            changed2 |= eliminate_overwritten_moves(&lines, &mut kinds, n);
            changed2 |= eliminate_overwritten_stores(&lines, &mut kinds, n);
            changed2 |= per_function(&mut lines, &mut kinds, n, retarget_defs_into_copies);
            changed2 |= fuse_fp_mul_neg(&mut lines, &mut kinds, n);
            changed2 |= retarget_fp_return_copies(&mut lines, &mut kinds, n);
            changed2 |= forward_fp_copies_to_return(&mut lines, &mut kinds, n);
            changed2 |= per_function(&mut lines, &mut kinds, n, fold_cset_add_to_cinc);
            changed2 |= per_function(&mut lines, &mut kinds, n, eliminate_dead_moves);
            changed2 |= per_function(&mut lines, &mut kinds, n, invert_loop_latches);
            changed2 |= per_function(
                &mut lines,
                &mut kinds,
                n,
                late::drop_narrow_call_arg_extensions,
            );
            rounds2 += 1;
        }
    }

    // Pass 3e once the cleanup rounds settle: every narrow sign test Pass 3c
    // can fold is folded by then (a dead copy of the extension, retired only
    // at a round's end, no longer hides one from it), `cset; add` is `cinc`,
    // and a W-copied parameter is read where it arrives -- a shift reading
    // its X view (`sbfx x0, x6, #31, #1` after `mov w6, w0`) would keep the
    // copy alive.
    if per_function(&mut lines, &mut kinds, n, fold_sign_bit_tests) {
        per_function(&mut lines, &mut kinds, n, eliminate_dead_moves);
    }

    // The late passes (`late`), once, on the settled assignments: copies
    // first (a `csel` then reads the copy's source), then the flag folds and
    // the shift fusion, which consume what the copies freed, and writeback
    // addressing last -- no pass before it needs to see a writeback form.
    let mut late_changed = per_function(&mut lines, &mut kinds, n, late::rename_clobbering_defs);
    late_changed |= per_function(&mut lines, &mut kinds, n, late::forward_block_copies);
    late_changed |= per_function(&mut lines, &mut kinds, n, late::fold_cset_retests);
    late_changed |= per_function(&mut lines, &mut kinds, n, late::fold_csel_constants);
    late_changed |= per_function(&mut lines, &mut kinds, n, late::fuse_shift_into_alu);
    if late_changed {
        // A copy forwarded into its own source's copy-back leaves a W
        // self-move (`mov w19, w0; mov w0, w19` -> `mov w0, w0`), a real
        // zero extension unless nothing observes x0's upper half.
        eliminate_self_moves(&lines, &mut kinds, n);
        per_function(&mut lines, &mut kinds, n, eliminate_dead_moves);
        per_function(&mut lines, &mut kinds, n, late::eliminate_dead_pure_defs);
    }
    // Homes the copy propagation left unread go with their frame rows; the
    // copies that fed them die in turn.
    if per_function(
        &mut lines,
        &mut kinds,
        n,
        late::drop_unread_callee_saved_homes,
    ) {
        per_function(&mut lines, &mut kinds, n, eliminate_dead_moves);
        per_function(&mut lines, &mut kinds, n, late::eliminate_dead_pure_defs);
    }
    per_function(&mut lines, &mut kinds, n, late::form_writeback_addressing);

    drop_orphaned_save_rows(&lines, &mut kinds, n);

    // The call annotations end with the passes that read them.  Every line
    // is checked, whatever a pass made of it; the protected user text is
    // still behind its placeholders here and cannot be touched.
    for line in lines.iter_mut() {
        if let Some(at) = line.find(CALL_READS_TAG) {
            line.truncate(at);
        }
    }

    // Put the protected lines back, in order, and keep every one of them: no
    // pass may delete or duplicate opaque code.  A placeholder count that no
    // longer matches means a pass did exactly that, and the only safe answer
    // is the unoptimized text.
    if !protected.is_empty() {
        let mut originals = protected.into_iter();
        for i in 0..lines.len() {
            if lines[i] == OPAQUE_LINE {
                let Some(original) = originals.next() else {
                    return strip_call_annotations(asm);
                };
                kinds[i] = if original.trim_start().starts_with(RET_BITS_MARKER)
                    || original.trim_start().starts_with(TAIL_READS_MARKER)
                {
                    LineKind::Nop
                } else {
                    LineKind::Other
                };
                lines[i] = original;
            }
        }
        if originals.next().is_some() {
            return strip_call_annotations(asm);
        }
    }

    // Build result: kept lines, with the hidden `-g` rows put back.
    debug_assert_eq!(lines.len(), kinds.len());
    crate::backend::peephole_common::join_with_debug_rows(&lines, |i| kinds[i] != LineKind::Nop)
}

/// Give every line of a multi-line slot a slot of its own; returns the new
/// line count.
///
/// `rotate_simple_loops` writes the rotated latch (`cmp; b.cc .Lbody;
/// b .Lexit`) into the one slot of the backedge it replaces, and
/// `sink_loop_carried_stores` splices sunk stores into a backedge slot the
/// same way.  Such a slot classifies as a single `Other` instruction: every
/// pass that builds a CFG saw a block falling through where the latch
/// branches, and `abi_liveness` let the rotated latch of gcc.c-torture
/// pr24716 run into the exit block -- the loop-carried `mov x7, #1` that
/// ends the loop looked dead, was deleted, and `f` never returned (-O1).
/// Splitting right after the two producers keeps the text every other pass
/// reads truthful.  A deleted slot stays one deleted slot.
fn split_multiline_slots(lines: &mut Vec<String>, kinds: &mut Vec<LineKind>) -> usize {
    debug_assert_eq!(lines.len(), kinds.len());
    if !lines
        .iter()
        .zip(kinds.iter())
        .any(|(l, k)| *k != LineKind::Nop && l.contains('\n'))
    {
        return lines.len();
    }
    let mut out_lines = Vec::with_capacity(lines.len() + 16);
    let mut out_kinds = Vec::with_capacity(lines.len() + 16);
    for (line, kind) in std::mem::take(lines).into_iter().zip(std::mem::take(kinds)) {
        if kind == LineKind::Nop || !line.contains('\n') {
            out_lines.push(line);
            out_kinds.push(kind);
            continue;
        }
        for sub in line.split('\n') {
            out_kinds.push(classify_line(sub));
            out_lines.push(sub.to_string());
        }
    }
    *lines = out_lines;
    *kinds = out_kinds;
    lines.len()
}

/// Drop each callee-saved `.cfi_offset` row whose save the passes deleted.
///
/// `emit_prologue_impl` emits `.cfi_offset REG, OFF` right after the store
/// that saves REG. A pass that proves such a save dead (its restore renamed
/// into a dead load by the entry coalescer and deleted, then the slot store
/// removed) must take the row along: REG then keeps the caller's value for
/// the whole function, the right unwind rule is "same value", and a stale row
/// would make the unwinder load REG from a slot nothing wrote. A row survives
/// exactly when the nearest preceding live instruction is a store naming REG.
fn drop_orphaned_save_rows(lines: &[String], kinds: &mut [LineKind], n: usize) {
    fn callee_saved(reg: &str) -> bool {
        let num = |p: char| {
            reg.strip_prefix(p)
                .and_then(|d| d.parse::<u8>().ok().filter(|v| v.to_string() == d))
        };
        num('x').is_some_and(|r| (19..=28).contains(&r))
            || num('d').is_some_and(|r| (8..=15).contains(&r))
    }
    let mut last: Option<usize> = None;
    for i in 0..n {
        match kinds[i] {
            LineKind::Nop => {}
            LineKind::Directive => {
                let Some(rest) = lines[i].trim().strip_prefix(".cfi_offset") else {
                    continue;
                };
                let reg = rest.split(',').next().unwrap_or("").trim();
                if !callee_saved(reg) {
                    continue;
                }
                let saved = last.is_some_and(|j| {
                    let t = lines[j].trim();
                    matches!(t.split_whitespace().next(), Some("str" | "stp" | "stur"))
                        && t.split('[')
                            .next()
                            .unwrap_or("")
                            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                            .any(|tok| tok == reg)
                });
                if !saved {
                    kinds[i] = LineKind::Nop;
                }
            }
            LineKind::Label => last = None,
            _ => last = Some(i),
        }
    }
}

/// Propagate a register copy used only as a memory-address alias within one
/// basic block. This handles vector intrinsics where an SSA Copy gives the C
/// pointer a short-lived register solely for `[xN]` loads/stores.
///
/// Soundness: the defining `mov` may only be deleted when the copy's value is
/// provably dead after the rewritten window — every mention of `dst` from here
/// to the end of the function's text must be accounted for. An earlier version
/// stopped the scan at the first block boundary and deleted the mov anyway,
/// which silently dropped the initializer of any alias used in a later block
/// (exposed when global-address CSE made such aliases multi-use). We therefore
/// scan to the end of the function and commit only on proof of death:
/// overwrite of `dst` by an instruction that does not read it, or the end of
/// the function's text. Anything unrecognized (other memory ops, unknown
/// instruction kinds, calls) blocks the transform.
/// Column-0 identifier label: the next function or data object, i.e. the
/// end of the current function's text. Block labels start with '.', and
/// inline-asm numeric local labels (`1:`) start with a digit — neither
/// terminates the function's text.
fn is_function_boundary(line: &str) -> bool {
    line.ends_with(':') && line.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
}

/// Minimal control-flow graph over one function's linear instruction list.
///
/// `propagate_address_aliases` deletes `mov xD, xS` only when no path can read
/// `xD` before the instruction that overwrites it.  Textually that is
/// undecidable — a redefinition in another block may or may not dominate the
/// readers — which is why the earlier rule "never cross a label" was both
/// wrong to remove and costly to keep: it discarded every legal fold that
/// spans a block, ~0.3% of instructions corpus-wide.
///
/// This CFG answers the question exactly, so the fold fires in every case where
/// it is legal (notably loop-carried redefinitions, where the redefinition sits
/// in the loop body and dominates all readers) and is rejected everywhere it is
/// not (a reader on a path that never ran the redefinition).
struct Cfg {
    /// Block of every line.
    block_of: Vec<usize>,
    succs: Vec<Vec<usize>>,
}

impl Cfg {
    /// Build the CFG.  `None` when the function contains control flow that
    /// cannot be resolved statically (an indirect `br xN`, or a branch whose
    /// label is not in this function): callers must then fall back to the
    /// conservative answer.  The query walks successors only; the dominator
    /// bitsets once computed here had no reader, and cost O(blocks^2) time and
    /// memory per build.
    fn build(lines: &[String], kinds: &[LineKind], n: usize) -> Option<Cfg> {
        if n == 0 {
            return None;
        }
        let mut block_of = vec![0usize; n];
        let mut starts = vec![0usize];
        for i in 0..n {
            // A block also ends after any control transfer, not just before a
            // label: earlier peephole passes can leave a branch in the middle
            // of a label-delimited run, and an edge that is not in `succs` is
            // an edge the query cannot see — it would answer "no read" for
            // blocks that are in fact reachable, and delete a live copy.
            let after_transfer = i != 0
                && matches!(
                    kinds[i - 1],
                    LineKind::Branch | LineKind::CondBranch | LineKind::CmpBranch | LineKind::Ret
                );
            if i != 0 && (kinds[i] == LineKind::Label || after_transfer) {
                starts.push(i);
            }
            block_of[i] = starts.len() - 1;
        }
        let nb = starts.len();
        let mut label_block: FxHashMap<&str, usize> = FxHashMap::default();
        for i in 0..n {
            if kinds[i] == LineKind::Label {
                let name = lines[i].trim().trim_end_matches(':');
                label_block.insert(name, block_of[i]);
            }
        }
        let end = |b: usize| -> usize { if b + 1 < nb { starts[b + 1] } else { n } };
        let mut succs: Vec<Vec<usize>> = vec![Vec::new(); nb];
        for b in 0..nb {
            let e = end(b);
            let mut t = e;
            while t > starts[b] && kinds[t - 1] == LineKind::Nop {
                t -= 1;
            }
            if t == starts[b] {
                if b + 1 < nb {
                    succs[b].push(b + 1);
                }
                continue;
            }
            let last = t - 1;
            // A label inside the block body cannot happen (labels start
            // blocks), so `last` is the block's only control transfer.
            let target_of = |text: &str| -> Option<usize> {
                let name = text.split_whitespace().next_back()?;
                label_block.get(name).copied()
            };
            match kinds[last] {
                LineKind::Ret => {}
                LineKind::Branch => {
                    let text = lines[last].trim();
                    if text.starts_with("br ") {
                        return None; // indirect branch: unknown target
                    }
                    match target_of(text) {
                        Some(tb) => succs[b].push(tb),
                        None => return None,
                    }
                }
                LineKind::CondBranch | LineKind::CmpBranch => {
                    match target_of(lines[last].trim()) {
                        Some(tb) => succs[b].push(tb),
                        None => return None,
                    }
                    if b + 1 < nb {
                        succs[b].push(b + 1);
                    }
                }
                _ => {
                    if b + 1 < nb {
                        succs[b].push(b + 1);
                    }
                }
            }
        }
        Some(Cfg { block_of, succs })
    }

    /// True when the instruction at `redef` — a pure overwrite of `reg` — runs
    /// before every read of `reg` that the `mov` at `mov_idx` could have fed.
    /// Reads listed in `rewritten` are renamed onto the alias source, so they
    /// need no dominance; reads in blocks the mov cannot reach cannot observe
    /// its value at all.
    /// True when every read of `reg` that can execute after the `mov` at
    /// `mov_idx` *without passing the redefinition at `redef`* is listed in
    /// `rewritten` (and is therefore renamed onto the alias source).
    ///
    /// Reads that are only reachable by going through the redefinition see the
    /// redefined value, not the mov's, so they are irrelevant.  That is what
    /// makes this exact instead of conservative: a loop-carried redefinition
    /// lets the fold fire even though the loop body also contains earlier
    /// reads, while `glibc_memcmp`'s .LBB37 — reachable without running the
    /// redefinition — still rejects it.
    fn redef_covers_all_reads(
        &self,
        lines: &[String],
        kinds: &[LineKind],
        reg: u8,
        mov_idx: usize,
        redef: usize,
        rewritten: &[usize],
    ) -> bool {
        let nb = self.succs.len();
        let start_block = self.block_of[mov_idx];
        let def_block = self.block_of[redef];
        // Blocks executable after the mov without running the redefinition.
        // Traversal stops at the redefinition's block: any path leaving it has
        // executed `redef` first, so everything beyond is fed by the new value.
        let mut seen = vec![false; nb];
        seen[start_block] = true;
        let mut stack = vec![start_block];
        while let Some(b) = stack.pop() {
            // The redefinition's own block IS entered by paths fed by the mov:
            // execution can run the lines *before* the redefinition, which read
            // the mov's value.  (`mov x19, x20` before a loop whose body ends
            // in `mov x19, x5` — the first iteration reads x20 through x19.
            // Skipping this block deleted that copy and broke
            // zlib_ng_adler32.)  It is walked, but not propagated out of: every
            // path leaving it has executed the redefinition.
            if b == def_block {
                continue;
            }
            for &s in &self.succs[b] {
                if seen[s] {
                    continue;
                }
                seen[s] = true;
                stack.push(s);
            }
        }
        // Is the mov's block part of a cycle?  Then it is re-entered at its
        // top and its lines before the mov can be fed by it.
        let mut in_loop = false;
        {
            let mut vis = vec![false; nb];
            let mut work: Vec<usize> = Vec::new();
            for &s in &self.succs[start_block] {
                if s == start_block {
                    in_loop = true;
                }
                if !vis[s] {
                    vis[s] = true;
                    work.push(s);
                }
            }
            while !in_loop {
                let Some(b) = work.pop() else { break };
                for &s in &self.succs[b] {
                    if s == start_block {
                        in_loop = true;
                        break;
                    }
                    if !vis[s] {
                        vis[s] = true;
                        work.push(s);
                    }
                }
            }
        }
        for k in 0..lines.len() {
            if !reads_gp_register(&lines[k], kinds[k], reg) {
                continue;
            }
            let b = self.block_of[k];
            // In a loop the back edge re-enters the block at its TOP, so the
            // lines before the mov are fed by it on the next iteration —
            // `mov x19, x5` inside a loop body reads as dead to a linear scan
            // while the loop back edge feeds `add x5, x19, #1` at the top from
            // it.  Without this, that copy was deleted and zlib_ng_adler32
            // produced no output at all.
            let feeds_mov = if b == def_block {
                k < redef && (b != start_block || in_loop || k > mov_idx)
            } else if b == start_block {
                in_loop || k > mov_idx
            } else {
                seen[b]
            };
            if !feeds_mov {
                continue;
            }
            if rewritten.binary_search(&k).is_ok() {
                continue; // renamed onto the alias source
            }
            return false;
        }
        true
    }
}

/// Does `line` read `reg`?  A single-mention overwrite of `reg` is a write,
/// not a read; everything else that mentions the register reads it.
fn reads_gp_register(line: &str, kind: LineKind, reg: u8) -> bool {
    fn mentions(line: &str, reg: u8) -> bool {
        line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|tok| tok == xreg_name(reg) || tok == wreg_name(reg))
    }
    fn mention_count(line: &str, reg: u8) -> usize {
        line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|tok| *tok == xreg_name(reg) || *tok == wreg_name(reg))
            .count()
    }
    if !mentions(line, reg) {
        return false;
    }
    let trusted = matches!(
        kind,
        LineKind::Move { .. }
            | LineKind::MoveImm { .. }
            | LineKind::MoveWide { .. }
            | LineKind::Sxtw { .. }
            | LineKind::LoadSp { .. }
            | LineKind::LoadswSp { .. }
            | LineKind::Alu
            | LineKind::Compare
            | LineKind::Branch
            | LineKind::CondBranch
            | LineKind::CmpBranch
            | LineKind::StoreSp { .. }
    );
    !(trusted && written_gp_register(line, kind) == Some(reg) && mention_count(line, reg) == 1)
}

/// Whole-function register-copy coalescing for the entry shuffle.
///
/// The x86 backend has this pass (`peephole/passes/copy_coalesce.rs`); ARM did
/// not, which is why every ARM function paid for a shuffle the x86 backend
/// deletes.  The register allocator hands parameters homes that do not match
/// the ABI registers they arrive in, so functions open with `mov xD, xS`
/// copies whose destination IS live for the rest of the function — no local
/// pass can delete those, because dst really is read later.  Coalescing renames
/// the destination family onto the source family everywhere after the copy and
/// deletes the copy.
///
/// Legality, all four required:
///  1. The copy sits in the straight-line entry run: no label, branch, call or
///     return before it, so every earlier line runs exactly once and cannot be
///     re-entered through a back edge.
///  2. `src` is mentioned nowhere else in the function.  Then no later write
///     clobbers the coalesced value, and no other live range of `src` is
///     disturbed.  (A parameter's arrival in `src` is implicit, not a mention.)
///  3. After the copy, `dst` has no unrenamable reader or writer: no implicit
///     operand, no `ret` (x0-x7 carry the return value) and no call at all
///     while the value lives in a caller-saved register (x0-x17 are clobbered).
///  4. No unmodelled instruction after the copy (`Other` / `MemOther`); the
///     implicit-operand oracle cannot vouch for what it touches.
/// The GP registers a line reads and writes, as bitmasks.
///
/// A register that appears exactly once and is the line's destination is a
/// definition, not a read; a register that appears twice (`add x0, x0, x1`)
/// is both. Implicit operands — the argument registers a `bl` reads, the
/// caller-saved registers it clobbers, the return-value registers a `ret`
/// reads — come from `classify_implicit_operands_a64` and are part of both
/// sets, because a rename cannot reach them either.
fn gp_operands(line: &str, kind: LineKind, ret_value: bool) -> (u64, u64) {
    let (ireads, iwrites) = classify_implicit_operands_a64(line);
    let (mut uses, mut defs) = (ireads, iwrites);
    let out = written_gp_register(line, kind);
    let sole_mention = match out {
        Some(r) => {
            let (xn, wn) = (xreg_name(r), wreg_name(r));
            line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .filter(|t| *t == xn || *t == wn)
                .count()
                == 1
        }
        None => false,
    };
    for tok in line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        let reg = if let Some(rest) = tok.strip_prefix('x') {
            rest.parse::<u8>().ok()
        } else if let Some(rest) = tok.strip_prefix('w') {
            rest.parse::<u8>().ok()
        } else {
            None
        };
        let Some(r) = reg else { continue };
        if r > 30 {
            continue;
        }
        if sole_mention && out == Some(r) {
            defs |= 1u64 << r;
        } else {
            uses |= 1u64 << r;
        }
    }
    // `classify_implicit_operands_a64` models a `ret` as reading only x30 --
    // the link register it returns through -- but a return also consumes
    // x0-x7. Whether to model that is a caller's choice: a rename that
    // CLOBBERS a return-value register must see the read (or it will destroy
    // the result), while a rename that merely asks "is this source dead?"
    // must not, or every copy whose source is an argument register looks live
    // at the `ret` and is rejected for no reason.
    // A return also hands x19-x28 back to the caller (AAPCS64): the caller
    // reads them after the `ret` as surely as it reads the result, so a
    // rename that would leave a callee-saved register holding anything but
    // the caller's value must see that read too. The result itself is x0/x1
    // (`A64_RET_GP`, the model `abi_liveness` uses as well).
    if ret_value && line.trim().starts_with("ret") {
        uses |= A64_RET_GP;
    }
    // A sibling call's tail branch names no register: what it reads
    // (`tail_exit_reads`) is charged by the liveness models, never here --
    // a rename pass that took this set for the line's operands would
    // "rewrite" reads no text holds.
    (uses, defs)
}

/// Backward liveness of the GP registers over one function.
///
/// `live_before[i]` is the set live immediately **before** line `i`, so the
/// set live after line `i` is `live_before[i + 1]`. Ported from the x86
/// backend, whose copy coalescer asks the dataflow question
/// (`live_after(i, src) == Some(false)`) instead of the syntactic one ("is
/// `src` mentioned anywhere else?"): only an exact answer says anything about
/// paths that re-enter this code.
///
/// `None` when the function contains control flow the analysis cannot resolve
/// — an indirect `br xN`, which is what a switch's jump table is. Callers must
/// then keep the conservative answer rather than assume the best one.
struct Liveness {
    live_before: Vec<u64>,
    /// What is live after each block-closing branch: the union of its
    /// successors' live-ins.  The next line's set is only the fall-through
    /// successor's -- and an unconditional branch's textual successor is no
    /// successor at all -- so it would miss what the taken edge reads.
    /// Sorted by line.
    transfer_out: Vec<(usize, u64)>,
    end: usize,
}

impl Liveness {
    fn build(
        lines: &[String],
        kinds: &[LineKind],
        start: usize,
        end: usize,
        ret_value: bool,
    ) -> Option<Self> {
        Self::build_with(lines, kinds, start, end, |k| {
            let (uses, defs) = gp_operands(&lines[k], kinds[k], ret_value);
            (uses | tail_exit_reads(lines, kinds, k), defs)
        })
    }

    /// `build` over the (uses, defs) model `operands(k)` of line `k`: the
    /// liveness of whatever property of a register those sets track.
    ///
    /// A sibling call's tail (`is_sibling_exit`) is an exit with no
    /// successor, like a `ret`: what it reads is the model's to charge in
    /// `operands` (`tail_exit_reads` for a register model; nothing for NZCV,
    /// which AAPCS64 leaves undefined at a public interface).
    fn build_with(
        lines: &[String],
        kinds: &[LineKind],
        start: usize,
        end: usize,
        operands: impl Fn(usize) -> (u64, u64),
    ) -> Option<Self> {
        if start >= end {
            return None;
        }
        let mut starts: Vec<usize> = vec![start];
        for k in start..end {
            if k > start && kinds[k] == LineKind::Label {
                starts.push(k);
            }
            if k + 1 < end
                && matches!(
                    kinds[k],
                    LineKind::Branch | LineKind::CondBranch | LineKind::CmpBranch | LineKind::Ret
                )
            {
                // A leader must name a row that survives into the code.
                // `hide_debug_rows` marks `.loc` rows and D6 inline endpoints
                // `Nop`, and an endpoint routinely sits immediately after a
                // transfer. Pushing it verbatim opens a spurious empty block
                // and splits the real one, which changes the dataflow the
                // passes compute -- so `-g` would change the code. Measured on
                // i686 (120 -> 122 blocks, a lost join forward); the same
                // construction applies to every backend that hides these rows.
                if let Some(lead) =
                    crate::backend::peephole_common::first_live_row(k + 1, end, |i| {
                        kinds[i] == LineKind::Nop
                    })
                {
                    starts.push(lead);
                }
            }
        }
        starts.sort_unstable();
        starts.dedup();
        let nb = starts.len();
        let bend = |b: usize| -> usize { if b + 1 < nb { starts[b + 1] } else { end } };
        let mut label_block: std::collections::HashMap<&str, usize> =
            std::collections::HashMap::default();
        for b in 0..nb {
            if kinds[starts[b]] == LineKind::Label {
                label_block.insert(lines[starts[b]].trim().trim_end_matches(':'), b);
            }
        }
        let mut succs: Vec<Vec<usize>> = Vec::with_capacity(nb);
        for b in 0..nb {
            let e = bend(b);
            let mut t = e;
            while t > starts[b] && kinds[t - 1] == LineKind::Nop {
                t -= 1;
            }
            if t == starts[b] {
                succs.push(if b + 1 < nb { vec![b + 1] } else { Vec::new() });
                continue;
            }
            let last = t - 1;
            let mut s = Vec::new();
            match kinds[last] {
                LineKind::Ret => {}
                // A sibling call's tail leaves the function; its reads come
                // from `operands` (see the doc comment).
                LineKind::Branch if is_sibling_exit(lines, kinds, last) => {}
                LineKind::Branch => {
                    let tgt = lines[last].trim().split_whitespace().next_back();
                    match tgt.and_then(|t| label_block.get(t).copied()) {
                        Some(tb) => s.push(tb),
                        None => return None, // indirect: no exact answer
                    }
                }
                LineKind::CondBranch | LineKind::CmpBranch => {
                    let tgt = lines[last].trim().split_whitespace().next_back();
                    match tgt.and_then(|t| label_block.get(t).copied()) {
                        Some(tb) => s.push(tb),
                        None => return None,
                    }
                    if b + 1 < nb {
                        s.push(b + 1);
                    }
                }
                _ => {
                    if b + 1 < nb {
                        s.push(b + 1);
                    }
                }
            }
            succs.push(s);
        }
        let mut live_in = vec![0u64; nb];
        let mut live_before = vec![0u64; end];
        // Iterate to the fixed point, and judge it by the live-in sets: the
        // first sweep moves every block's live-in off zero without changing
        // any live-out a later block already read, so watching live-outs
        // alone could stop after one sweep with a loop-carried read still
        // missing from the latch (a function with no `ret` to seed a
        // change).  The sets only grow, so the loop terminates.
        loop {
            let mut changed = false;
            for b in (0..nb).rev() {
                let mut live = 0u64;
                for &sc in &succs[b] {
                    live |= live_in[sc];
                }
                for k in (starts[b]..bend(b)).rev() {
                    if matches!(
                        kinds[k],
                        LineKind::Nop | LineKind::Directive | LineKind::Label
                    ) {
                        live_before[k] = live;
                        continue;
                    }
                    let (u, d) = operands(k);
                    live = (live & !d) | u;
                    live_before[k] = live;
                }
                if live != live_in[b] {
                    live_in[b] = live;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let mut transfer_out = Vec::new();
        for b in 0..nb {
            let mut t = bend(b);
            while t > starts[b] && kinds[t - 1] == LineKind::Nop {
                t -= 1;
            }
            if t > starts[b]
                && matches!(
                    kinds[t - 1],
                    LineKind::Branch | LineKind::CondBranch | LineKind::CmpBranch
                )
            {
                let out = succs[b].iter().fold(0u64, |set, &sc| set | live_in[sc]);
                transfer_out.push((t - 1, out));
            }
        }
        Some(Liveness {
            live_before,
            transfer_out,
            end,
        })
    }

    /// Is `reg` live immediately after line `i` -- after a branch, on either
    /// edge? `None` at the end of the function, where the answer depends on
    /// the caller.
    fn live_after(&self, i: usize, reg: u8) -> Option<bool> {
        if reg > 30 || i + 1 >= self.end {
            return None;
        }
        let out = &self.transfer_out;
        let set = match out.binary_search_by_key(&i, |&(line, _)| line) {
            Ok(at) => out[at].1,
            Err(_) => self.live_before[i + 1],
        };
        Some(set & (1u64 << reg) != 0)
    }
}

/// AAPCS64 callee-saved general registers x19-x28.
const A64_CALLEE_SAVED_GP: u64 = 0x1ff8_0000;

/// General registers `line` MAY write: an over-approximation for clobber
/// checks.
///
/// `gp_operands`' definition set is a must-def -- the kill set liveness needs
/// -- and names only the sole-mention destination of a classified move, ALU or
/// `[sp]` load. Every other load (`ldr x0, [x1]`, both `ldp` destinations), a
/// pre/post-index base and a store-exclusive status register are missing from
/// it, so a transformation whose safety rests on "nothing writes this
/// register" must ask this question instead.
fn may_write_gp(line: &str) -> u64 {
    fn gp(tok: &str) -> Option<u8> {
        let r = tok
            .strip_prefix('x')
            .or_else(|| tok.strip_prefix('w'))?
            .parse::<u8>()
            .ok()?;
        (r <= 30).then_some(r)
    }
    let t = line.trim();
    let Some((m, ops)) = t.split_once(|c: char| c.is_ascii_whitespace()) else {
        // `ret`, `nop`, barriers. A bare `svc #0` has an operand.
        return 0;
    };
    if m.starts_with('.') {
        return 0; // directive
    }
    let operand = |k: usize| {
        ops.split(',')
            .nth(k)
            .and_then(|o| gp(o.trim()))
            .map_or(0u64, |r| 1u64 << r)
    };
    let mentioned = ops
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter_map(gp)
        .fold(0u64, |acc, r| acc | 1u64 << r);
    // Pre-index `[xN, #i]!` and post-index `[xN], #i` write the base.
    let mut writeback = 0u64;
    if let Some(open) = ops.find('[') {
        let inner = &ops[open + 1..];
        let base = inner
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .next()
            .and_then(gp);
        if let (Some(b), Some(close)) = (base, inner.find(']')) {
            let rest = inner[close + 1..].trim_start();
            if rest.starts_with('!') || rest.starts_with(',') {
                writeback = 1u64 << b;
            }
        }
    }
    const LSE_LOADS: [&str; 8] = [
        "ldadd", "ldclr", "ldeor", "ldset", "ldsmax", "ldsmin", "ldumax", "ldumin",
    ];
    if m.starts_with("cas") || m.starts_with("swp") || LSE_LOADS.iter().any(|p| m.starts_with(p)) {
        return mentioned; // compare/old-value registers: name them all
    }
    if m == "svc" {
        return 1; // the kernel's result
    }
    if ["stxr", "stlxr", "stxp", "stlxp"]
        .iter()
        .any(|p| m.starts_with(p))
    {
        return operand(0) | writeback; // status register
    }
    if m.starts_with("st") {
        return writeback; // plain and LSE stores write memory only
    }
    if ["ldp", "ldnp", "ldxp", "ldaxp"]
        .iter()
        .any(|p| m.starts_with(p))
    {
        return operand(0) | operand(1) | writeback;
    }
    const NO_GP_DEST: [&str; 21] = [
        "cmp", "cmn", "tst", "ccmp", "ccmn", "fcmp", "fcmpe", "fccmp", "fccmpe", "cbz", "cbnz",
        "tbz", "tbnz", "b", "br", "bl", "blr", "prfm", "prfum", "msr", "hint",
    ];
    if NO_GP_DEST.contains(&m) || m.starts_with("b.") {
        return 0;
    }
    operand(0) | writeback
}

fn coalesce_entry_copies(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    if n == 0 {
        return false;
    }
    let mut starts: Vec<usize> = (0..n)
        .filter(|&i| is_function_boundary(&lines[i]))
        .collect();
    if starts.is_empty() {
        return false;
    }
    starts.push(n);
    let mut changed = false;
    for w in 0..starts.len() - 1 {
        let (fstart, fend) = (starts[w], starts[w + 1]);
        // One rename per scan (it changes the liveness every later candidate
        // is judged by), repeated until the entry run has nothing left: an
        // entry with six parameter copies used to keep two of them because
        // the phase-3 driver runs this pass at most four times.
        while coalesce_one_entry_copy(lines, kinds, fstart, fend) {
            changed = true;
        }
    }
    changed
}

/// One `coalesce_entry_copies` rename in the function `[fstart, fend)`.
fn coalesce_one_entry_copy(
    lines: &mut [String],
    kinds: &mut [LineKind],
    fstart: usize,
    fend: usize,
) -> bool {
    let eend = (fstart + 1..fend)
        .find(|&k| {
            matches!(
                kinds[k],
                LineKind::Label
                    | LineKind::Branch
                    | LineKind::CondBranch
                    | LineKind::CmpBranch
                    | LineKind::Call
                    | LineKind::Ret
            )
        })
        .unwrap_or(fend);
    // Built once per function invocation: every candidate in the entry run
    // sees the same text (a successful rename ends the scan), so nothing
    // here needs recomputing per copy.
    let Some(lv) = Liveness::build(lines, kinds, fstart, fend, false) else {
        return false;
    };
    let mut lv_ret: Option<Liveness> = None;
    let mut lv_x: Option<Option<Liveness>> = None;
    for i in fstart + 1..eend {
        let LineKind::Move { dst, src, is_32bit } = kinds[i] else {
            continue;
        };
        if dst == src || dst >= 29 || src >= 29 {
            continue;
        }
        // A 32-bit copy (`mov w5, w0`, the entry copy of an `int`
        // parameter) leaves dst = zext(src<31:0>), while src keeps
        // whatever upper half the caller left (AAPCS64 leaves it
        // unspecified). The two agree on every 32-bit view, so the rename
        // is exact only when no later line reads or writes the 64-bit view
        // of dst.
        //
        // One X-view reader is harmless: a copy `mov xD, xdst` whose
        // destination's upper half nothing observes (`x_view_liveness`:
        // the call staging's `mov x0, x5` for an `int` argument, which
        // the callee reads through w0) produces every observable bit as
        // `mov wD, wdst` -- the form it takes with the rename.
        let narrowed = if is_32bit {
            match narrowable_x_view_readers(lines, kinds, i, dst, fstart, fend, &mut lv_x) {
                Some(narrowed) => narrowed,
                None => continue,
            }
        } else {
            Vec::new()
        };
        if !entry_copy_rename_is_safe(
            lines,
            kinds,
            i,
            (dst, src),
            (fstart, fend),
            &lv,
            &mut lv_ret,
        ) {
            continue;
        }
        apply_entry_copy_rename(lines, kinds, i, (dst, src), fend, &narrowed);
        return true;
    }
    false
}

/// The later X-view readers of `dst` (a 32-bit entry copy's destination)
/// that take the W form with the rename, or `None` when another line reads
/// or writes the 64-bit view of `dst`.
fn narrowable_x_view_readers(
    lines: &[String],
    kinds: &[LineKind],
    i: usize,
    dst: u8,
    fstart: usize,
    fend: usize,
    lv_x: &mut Option<Option<Liveness>>,
) -> Option<Vec<usize>> {
    let dx = xreg_name(dst);
    let mut narrowed: Vec<usize> = Vec::new();
    for k in i + 1..fend {
        if matches!(
            kinds[k],
            LineKind::Nop | LineKind::Directive | LineKind::Label
        ) || !lines[k]
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|tok| tok == dx)
        {
            continue;
        }
        if let LineKind::Move {
            dst: d2,
            src: s2,
            is_32bit: false,
        } = kinds[k]
            && s2 == dst
            && d2 != dst
            && d2 < 29
        {
            let xv = lv_x.get_or_insert_with(|| x_view_liveness(lines, kinds, fstart, fend));
            if xv.as_ref().and_then(|l| l.live_after(k, d2)) == Some(false) {
                narrowed.push(k);
                continue;
            }
        }
        return None;
    }
    Some(narrowed)
}

/// Rules 1-4 of `coalesce_one_entry_copy` for the copy `dst <- src` at
/// line `i`: whether renaming every later mention of `dst` to `src` keeps
/// every observable value.
fn entry_copy_rename_is_safe(
    lines: &[String],
    kinds: &[LineKind],
    i: usize,
    (dst, src): (u8, u8),
    (fstart, fend): (usize, usize),
    lv: &Liveness,
    lv_ret: &mut Option<Liveness>,
) -> bool {
    // Rule 1 (ported from x86) once required the source to be DEAD
    // immediately after the copy.  The rules below make a live source
    // safe: after the copy `src` and `dst` hold one value, and the
    // rename keeps it in `src` -- rule 2 refuses a write of `src`
    // while `dst` is live, rule 3 a write of `dst` (now of `src`)
    // while `src` is live, the call arm a caller-saved `src` across a
    // call `dst` lives past; a read of `src` sees the value it always
    // did.  Requiring a dead source kept `mov w6, w1` in `if (a > b)
    // return f(a, b); return b - a;`, whose compare reads w1 after
    // the copy.  Early mentions are harmless: the copy sits in the
    // straight-line entry run, so every line before it executes
    // exactly once.
    //
    // Rule 4: the rename rewrites every later mention of `dst` --
    // including the epilogue restore of a callee-saved `dst` -- so
    // `dst` is never written again and the caller gets back whatever
    // it held just before the copy. That is the caller's own value
    // exactly when nothing in the entry run wrote it first (the run is
    // straight-line from the entry, so the textual scan is exact):
    // `mov x21, x0 ... mov x21, x22` would otherwise return the
    // parameter in x21.
    if A64_CALLEE_SAVED_GP & (1u64 << dst) != 0
        && (fstart + 1..i).any(|k| {
            !matches!(
                kinds[k],
                LineKind::Nop | LineKind::Directive | LineKind::Label
            ) && (gp_operands(&lines[k], kinds[k], false).1 | may_write_gp(&lines[k]))
                & (1u64 << dst)
                != 0
        })
    {
        return false;
    }
    for k in i + 1..fend {
        match kinds[k] {
            // Deleted lines keep their text: they must not vote.
            LineKind::Nop | LineKind::Directive | LineKind::Label => continue,
            // `MemOther` names every register it touches (a
            // pre/post-indexed base is written explicitly), so the
            // rename covers it. So does an `Other` line -- a
            // `csel`, `cset`, `ucvtf s16, w4`, `fmov d0, x5`:
            // AArch64 hides only the link register, a `ret`'s
            // target and a writeback base, which
            // `classify_implicit_operands_a64` reports below,
            // and `may_write_gp` answers rules 2 and 3 for any
            // mnemonic. The exceptions read registers they do not
            // name: an opaque inline-asm body and a supervisor
            // call (x0-x8). Refusing every `Other` line kept the
            // entry copies of any function with a select or an
            // FP conversion: `mov w4, w0; ucvtf s16, w4`.
            LineKind::Other => {
                let t = lines[k].trim();
                if t == OPAQUE_LINE || a64_traps_to_handler(t) {
                    return false;
                }
            }
            // x0/x1 carry the result (a GP result never needs
            // more, see `A64_RET_GP`): an implicit read the
            // rename cannot reach.
            LineKind::Ret => {
                if A64_RET_GP & (1u64 << dst) != 0 {
                    return false;
                }
            }
            // A sibling call's tail branch is a call and a
            // return at once: the callee reads its argument
            // registers, and our caller the callee-saved ones,
            // through a line that names neither -- the rename
            // cannot reach those reads.  (`mov x10, x0` coalesced
            // in `mov x0, x1; mov x1, x10; b take_two` became
            // `mov x0, x1; mov x1, x0`: both arguments b.)
            LineKind::Branch if tail_exit_reads(lines, kinds, k) & (1u64 << dst) != 0 => {
                return false;
            }
            // A call is the one hazard the operand classifier
            // cannot describe: `classify_implicit_operands_a64`
            // reports a `bl` as writing only x30, but the callee
            // also clobbers x0-x17 and reads x0-x7 as its
            // arguments. Liveness answers both, where the old
            // test -- "is `dst` mentioned anywhere later?" --
            // rejected far more than it had to.
            LineKind::Call => {
                // After the rename the coalesced value lives in
                // `src`, and a caller-saved `src` is destroyed by
                // the call: safe only when `dst` is dead after it.
                if src < 19 && lv.live_after(k, dst) != Some(false) {
                    return false;
                }
                // The callee may read any argument register
                // x0-x8 (x8: the indirect result location), and
                // that read cannot be renamed. Whatever `dst`
                // holds at the call -- the coalesced value, or an
                // argument a later line stages in it -- moves to
                // `src` with the rename, so the callee would read
                // a stale `dst`: `mov w5, w0; ...; mov w5, w20;
                // bl f` became `...; mov w0, w20; bl f` with f's
                // sixth argument never written. Without the
                // emitter's annotation every argument register
                // counts as read (`a64_call_reads`).
                if a64_call_reads(&lines[k]) & (1u64 << dst) != 0 {
                    return false;
                }
            }
            _ => {}
        }
        let (ireads, iwrites) = classify_implicit_operands_a64(&lines[k]);
        // An implicit WRITE to `dst` -- the caller-saved registers
        // a `bl` clobbers -- destroys the coalesced value, so it
        // is harmless exactly when `dst` is dead afterwards. The
        // old test rejected such a line unconditionally, which
        // cost every function that contains a call.
        if iwrites & (1u64 << dst) != 0 {
            return false;
        }
        // An implicit READ of `dst` -- the argument registers a
        // `bl` consumes -- cannot be rewritten, so it must not
        // happen while the value is still live: after the rename
        // the value lives in `src`, not in `dst`.
        if ireads & (1u64 << dst) != 0 {
            return false;
        }
        // May-write, not the liveness kill set: a load or an
        // `ldp` restore writes registers `gp_operands` does not
        // define.
        let defs_k = gp_operands(&lines[k], kinds[k], false).1 | may_write_gp(&lines[k]);
        // A line writing both would write `src` twice after the
        // rename -- `ldp x21, x22` becoming `ldp x21, x21` is
        // CONSTRAINED UNPREDICTABLE -- and one of the two values
        // is lost either way.
        if defs_k & (1u64 << dst) != 0 && defs_k & (1u64 << src) != 0 {
            return false;
        }
        // Rule 2: an explicit WRITE to `src` clobbers the value
        // that now lives there -- harmless exactly when `dst` is
        // dead immediately afterwards. A read of `src` sees the
        // shared value (rule 1).
        if defs_k & (1u64 << src) != 0 && lv.live_after(k, dst) != Some(false) {
            return false;
        }
        // Rule 3: the rename rewrites every later mention of
        // `dst`, so a line that WRITES `dst` becomes a write to
        // `src` -- and it must not destroy a value that is still
        // live in `src` itself. The epilogue restore of a
        // callee-saved register is the case that bites: renaming
        // `ldr x21, [sp, #32]` to `ldr x0, [sp, #32]` overwrote
        // the return value sitting in x0.
        if defs_k & (1u64 << dst) != 0 {
            // Only reached for the handful of candidates that
            // survive rules 1 and 2, so the second analysis --
            // which models `ret` as reading x0-x7 -- is built
            // lazily.
            if lv_ret.is_none() {
                *lv_ret = Liveness::build(lines, kinds, fstart, fend, true);
            }
            let live_here = lv_ret.as_ref().and_then(|l| l.live_before.get(k));
            match live_here {
                Some(m) if m & (1u64 << src) == 0 => {}
                // Unresolvable control flow, or `src` is still
                // live here: either way the write is unsafe.
                _ => {
                    return false;
                }
            }
        }
    }
    true
}

/// Apply an entry-copy rename: narrow the X-view readers, rename every
/// later mention of `dst` to `src` and delete the copy at line `i`.
fn apply_entry_copy_rename(
    lines: &mut [String],
    kinds: &mut [LineKind],
    i: usize,
    (dst, src): (u8, u8),
    fend: usize,
    narrowed: &[usize],
) {
    for &k in narrowed {
        if let LineKind::Move { dst: d2, .. } = kinds[k] {
            let indent = &lines[k][..lines[k].len() - lines[k].trim_start().len()];
            lines[k] = format!("{indent}mov {}, {}", wreg_name(d2), wreg_name(dst));
            kinds[k] = classify_line(&lines[k]);
        }
    }
    let dx = xreg_name(dst).to_string();
    let sx = xreg_name(src).to_string();
    let dw = wreg_name(dst).to_string();
    let sw = wreg_name(src).to_string();
    for k in i + 1..fend {
        if kinds[k] == LineKind::Nop {
            continue;
        }
        let new = rename_register_operand(&rename_register_operand(&lines[k], &dx, &sx), &dw, &sw);
        if new != lines[k] {
            lines[k] = new;
            kinds[k] = classify_line(&lines[k]);
        }
    }
    kinds[i] = LineKind::Nop;
}

/// Merge identical basic blocks.
///
/// Ported from the x86 backend's `identical_blocks` pass — the most polished of
/// the four.  Two blocks with the same instruction text and the same set of
/// predecessor blocks are interchangeable: the predecessors are single basic
/// blocks, so their register state on every outgoing edge is identical, and
/// equal predecessor sets therefore imply equal live-in state.  Keeping one
/// copy and retargeting the rest is then semantics-preserving.
///
/// AArch64 needs less than x86 here: there are no EFLAGS, so the x86 pass's
/// "not flag-dependent at entry" condition has no counterpart.  What remains
/// is enforced:
///   * the deleted block must be entered **only by explicit branches** — a
///     fall-through edge cannot be retargeted by renaming a label, and after
///     deletion the preceding block would fall into whatever now follows it;
///   * a function's entry block is never deleted (its label is the symbol);
///   * both blocks must be in the same function.
///
/// The x86 pass also records the trap that empty predecessor sets must not be
/// treated as equal: a block can look orphaned only because its fall-through
/// edge was missed, and merging two such "orphans" deleted a live block.  Here
/// the predecessor sets come from the CFG that already models fall-through, and
/// empty sets are rejected outright.
///
/// One merge per call: rewriting the text invalidates the CFG, so the pass
/// returns and the driver's fixpoint loop re-runs it.
/// True when a block defines every register it reads before the read, so its
/// result cannot depend on the state it is entered with.  Two identical blocks
/// that are both live-in independent are interchangeable **regardless of their
/// predecessors** — the predecessor-set equality that `merge_identical_blocks`
/// otherwise requires exists only to guarantee equal live-in state, which is
/// vacuous here.  Blocks containing a call or a return are excluded: a call
/// reads the argument registers implicitly and a return reads x0-x7, and
/// neither can be proven defined at the block's entry.
fn block_is_live_in_independent(
    lines: &[String],
    kinds: &[LineKind],
    start: usize,
    end: usize,
) -> bool {
    let mut defined: u64 = 0;
    for k in start..end {
        match kinds[k] {
            LineKind::Nop | LineKind::Directive | LineKind::Label => {}
            LineKind::Call | LineKind::Ret => return false,
            _ => {}
        }
        let line = &lines[k];
        let (ireads, iwrites) = classify_implicit_operands_a64(line);
        if ireads & !defined != 0 {
            return false;
        }
        let out = written_gp_register(line, kinds[k]);
        let mentions_dst_once = match out {
            Some(r) => {
                let xn = xreg_name(r);
                let wn = wreg_name(r);
                line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .filter(|t| *t == xn || *t == wn)
                    .count()
                    == 1
            }
            None => false,
        };
        for tok in line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
            let reg = if let Some(rest) = tok.strip_prefix('x') {
                rest.parse::<u8>().ok()
            } else if let Some(rest) = tok.strip_prefix('w') {
                rest.parse::<u8>().ok()
            } else {
                None
            };
            let Some(r) = reg else { continue };
            if r > 30 {
                continue;
            }
            if mentions_dst_once && out == Some(r) {
                continue; // sole mention is the definition
            }
            if defined & (1u64 << r) == 0 {
                return false;
            }
        }
        if let Some(r) = out {
            defined |= 1u64 << r;
        }
        defined |= iwrites;
    }
    true
}

fn merge_identical_blocks(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    // A block model that never fails.  `Cfg::build` bails out for the whole
    // file on an indirect `br xN` — which is exactly what a switch's jump table
    // is — and merging must still work in the rest of such a function.  Blocks
    // with an unresolvable out-edge (and everything they reach) are simply
    // marked unusable instead of poisoning the file.
    let mut starts: Vec<usize> = vec![0];
    for i in 0..n {
        let after_transfer = i != 0
            && matches!(
                kinds[i - 1],
                LineKind::Branch | LineKind::CondBranch | LineKind::CmpBranch | LineKind::Ret
            );
        if i != 0 && (kinds[i] == LineKind::Label || after_transfer) {
            starts.push(i);
        }
    }
    let nb = starts.len();
    if nb < 2 {
        return false;
    }
    let end = |b: usize| -> usize { if b + 1 < nb { starts[b + 1] } else { n } };
    let mut block_of = vec![0usize; n];
    for b in 0..nb {
        for k in starts[b]..end(b) {
            block_of[k] = b;
        }
    }
    let mut labels: Vec<String> = vec![String::new(); nb];
    let mut label_block: FxHashMap<&str, usize> = FxHashMap::default();
    for i in 0..n {
        if kinds[i] == LineKind::Label {
            let name = lines[i].trim().trim_end_matches(':');
            label_block.insert(name, block_of[i]);
            labels[block_of[i]] = (*name).to_string();
        }
    }
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); nb];
    let mut falls_through = vec![false; nb];
    let mut unknown_out = vec![false; nb];
    for b in 0..nb {
        let e = end(b);
        let mut t = e;
        while t > starts[b] && kinds[t - 1] == LineKind::Nop {
            t -= 1;
        }
        if t == starts[b] {
            if b + 1 < nb {
                succs[b].push(b + 1);
                falls_through[b] = true;
            }
            continue;
        }
        let last = t - 1;
        match kinds[last] {
            LineKind::Ret => {}
            // A sibling call's tail leaves the function like a `ret`.
            LineKind::Branch if is_sibling_exit(lines, kinds, last) => {}
            LineKind::Branch => {
                let text = lines[last].trim();
                let tgt = text.split_whitespace().next_back();
                match tgt.and_then(|t| label_block.get(t).copied()) {
                    Some(tb) => succs[b].push(tb),
                    None => unknown_out[b] = true, // `br xN`: jump table
                }
            }
            LineKind::CondBranch | LineKind::CmpBranch => {
                let tgt = lines[last].trim().split_whitespace().next_back();
                match tgt.and_then(|t| label_block.get(t).copied()) {
                    Some(tb) => succs[b].push(tb),
                    None => unknown_out[b] = true,
                }
                if b + 1 < nb {
                    succs[b].push(b + 1);
                    falls_through[b] = true;
                }
            }
            _ => {
                if b + 1 < nb {
                    succs[b].push(b + 1);
                    falls_through[b] = true;
                }
            }
        }
    }
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); nb];
    for b in 0..nb {
        for &s in &succs[b] {
            preds[s].push(b);
        }
    }
    // A block reached from an unresolvable edge has an incomplete predecessor
    // set, so it must not take part in a merge.
    let mut unusable = vec![false; nb];
    for b in 0..nb {
        if unknown_out[b] {
            unusable[b] = true;
        }
    }
    for b in 0..nb {
        if preds[b].iter().any(|&p| unknown_out[p]) {
            unusable[b] = true;
        }
    }
    // Jump-table case labels have incoming edges from DATA, not from a
    // Branch line: `.word .Lcase - .Ljt`. Such references never contribute to
    // succs/preds above. Deleting the case block would therefore leave an
    // undefined relocation even when its body is textually identical to
    // another return arm. Treat every directive reference to a known label as
    // an unresolved incoming edge; this also covers `.set`/address aliases.
    for i in 0..n {
        if kinds[i] != LineKind::Directive {
            continue;
        }
        for token in lines[i]
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '$'))
        {
            if let Some(&b) = label_block.get(token) {
                unusable[b] = true;
            }
        }
    }
    // Body text: instructions only, so labels, directives and alignment are
    // transparent (an alignment directive must not make two blocks differ).
    // A tail branch's marker row is part of what the branch reads, so it
    // votes: two `b f` whose calls read different argument sets differ.
    let mut body: Vec<String> = Vec::with_capacity(nb);
    for b in 0..nb {
        let mut t = String::new();
        for k in starts[b]..end(b) {
            if matches!(
                kinds[k],
                LineKind::Nop | LineKind::Directive | LineKind::Label
            ) && !lines[k].trim_start().starts_with(TAIL_READS_MARKER)
            {
                continue;
            }
            t.push_str(lines[k].trim());
            t.push('\n');
        }
        body.push(t);
    }
    let mut func_of = vec![0usize; nb];
    {
        let mut f = 0usize;
        for b in 0..nb {
            let st = starts[b];
            if kinds[st] == LineKind::Label && is_function_boundary(&lines[st]) {
                f += 1;
            }
            func_of[b] = f;
        }
    }
    // Grouped per function: blocks only merge within one, and grouping the
    // unit made the pairwise search quadratic in a large file (memclr.c's
    // 2,816 functions all end in the same blocks).
    let mut groups: FxHashMap<(usize, &str), Vec<usize>> = FxHashMap::default();
    for b in 0..nb {
        if unusable[b] || body[b].trim().is_empty() {
            continue;
        }
        groups
            .entry((func_of[b], body[b].as_str()))
            .or_default()
            .push(b);
    }
    for members in groups.values() {
        if members.len() < 2 {
            continue;
        }
        for (i, &keep) in members.iter().enumerate() {
            for &dup in members.iter().skip(i + 1) {
                let from = labels[dup].clone();
                let to = labels[keep].clone();
                if from.is_empty() || to.is_empty() || keep == dup {
                    continue;
                }
                if is_function_boundary(&lines[starts[dup]]) {
                    continue;
                }
                // Equal instruction text is not enough when execution falls
                // through: the label following each body is part of that
                // block's behaviour.  Redirecting `.Ldup` to `.Lkeep` would
                // otherwise execute keep's successor (the expat O0 failure
                // merged two identical `ptr++` blocks whose continuations
                // were different).  Explicitly terminated equal bodies name
                // their successor in the body text and need no extra check.
                if (falls_through[keep] || falls_through[dup]) && succs[keep] != succs[dup] {
                    continue;
                }
                let same_preds = {
                    let mut a = preds[keep].clone();
                    let mut b = preds[dup].clone();
                    a.sort_unstable();
                    a.dedup();
                    b.sort_unstable();
                    b.dedup();
                    !a.is_empty() && a == b // never trust two empty sets
                };
                if !same_preds
                    && !(block_is_live_in_independent(lines, kinds, starts[keep], end(keep))
                        && block_is_live_in_independent(lines, kinds, starts[dup], end(dup)))
                {
                    continue;
                }
                // `dup` must not be entered by fall-through: that edge cannot
                // be retargeted by renaming a label.
                let mut fallthrough_in = false;
                for &p in &preds[dup] {
                    let e = end(p);
                    let mut t = e;
                    while t > starts[p] && kinds[t - 1] == LineKind::Nop {
                        t -= 1;
                    }
                    let term = if t > starts[p] {
                        kinds[t - 1]
                    } else {
                        LineKind::Nop
                    };
                    if !matches!(term, LineKind::Branch | LineKind::Ret) && p + 1 == dup {
                        fallthrough_in = true;
                        break;
                    }
                }
                if fallthrough_in {
                    continue;
                }
                for k in 0..n {
                    if !matches!(
                        kinds[k],
                        LineKind::Branch | LineKind::CondBranch | LineKind::CmpBranch
                    ) {
                        continue;
                    }
                    let mut parts: Vec<&str> = lines[k].split_whitespace().collect();
                    let last = parts.len() - 1;
                    if parts[last] == from {
                        parts[last] = to.as_str();
                        // Keep the instruction indented: a column-0 line
                        // reads as a symbol boundary to every census that
                        // delimits functions by their first column.
                        lines[k] = format!("    {}", parts.join(" "));
                        kinds[k] = classify_line(&lines[k]);
                    }
                }
                for k in starts[dup]..end(dup) {
                    kinds[k] = LineKind::Nop;
                }
                return true;
            }
        }
    }
    false
}

fn propagate_address_aliases(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    fn mentions(line: &str, reg: u8) -> bool {
        line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|tok| tok == xreg_name(reg) || tok == wreg_name(reg))
    }
    fn mention_count(line: &str, reg: u8) -> usize {
        line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|tok| *tok == xreg_name(reg) || *tok == wreg_name(reg))
            .count()
    }
    // Labels that some branch in this function actually targets.  A label no
    // branch targets is not a control-flow entry point: the only way to reach
    // the code after it is to fall in from the instruction above, so crossing
    // such a label does NOT leave the mov's linear region and does not break
    // the "every path out of the mov runs the redefinition" argument.  Treating
    // every label as a boundary (the previous, conservative rule) threw away
    // every alias fold that spans an unreferenced label, which cost ~0.3% of
    // instructions across the benchmark corpus.
    // Lazily built CFG: only candidates that the cheap textual rule rejects
    // pay for it, so the common single-block fold stays as fast as before.
    let mut cfg: Option<Cfg> = None;
    let mut cfg_resolvable = true;
    let mut changed = false;
    // Labels some line other than their own definition names: the entry
    // points of their blocks from elsewhere.
    // Owned: the rewrites below change register operands, never labels.
    let referenced: FxHashSet<String> = (0..n)
        .filter(|&k| kinds[k] != LineKind::Label && kinds[k] != LineKind::Nop)
        .flat_map(|k| {
            lines[k]
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
                .filter(|tok| tok.starts_with(".L"))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect();
    for i in 0..n {
        let LineKind::Move {
            dst,
            src,
            is_32bit: false,
        } = kinds[i]
        else {
            continue;
        };
        if dst == src || dst >= 29 || src >= 29 {
            continue;
        }
        let mut uses = Vec::new();
        let mut valid = true;
        let mut provably_dead = false;
        let mut dead_by_redef = false;
        let mut src_alive = true;
        // Still on a straight path from the mov: no label another path can
        // enter through, no unconditional transfer or return passed.  Only
        // there is `dst == src` a fact at a read.  Past that point another
        // path can reach the read with dst holding a different value (or
        // src redefined further down a loop), so renaming it onto src is a
        // miscompile: gcc.c-torture pr39100 at -O2 stored through x13 --
        // the pointer of the other list -- because `mov x8, x13` ended one
        // arm of a diamond and `str xzr, [x8]` sat after the join.
        let mut straight = true;
        // Has the scan left the basic block that holds `mov dst, src`?  Only a
        // redefinition in that SAME block dominates every path leaving the mov,
        // so only there does an overwrite prove the mov's value dead.
        let mut j = i + 1;
        while j < n {
            if is_function_boundary(&lines[j]) {
                provably_dead = true;
                break;
            }
            match kinds[j] {
                // No runtime effect. A return ends this path; textually later
                // lines belong to other paths, so keep scanning.
                //
                // Note: an epilogue's `ldp xD, ...` callee-save restore is NOT
                // treated as proof of death here — it ends the value only on
                // that return path, and textually later blocks (other paths)
                // may still use it, so it falls through to the plain-mention
                // handling and blocks the transform.
                LineKind::Nop | LineKind::Directive => {}
                // A `ret` ends this path, and dst can be LIVE-OUT there: x0-x7 carry
                // the return value.  A redefinition found after a ret therefore does
                // not prove the mov's value dead — the path that returned it handed
                // the value to the caller.  `glibc_memcmp` died exactly this way:
                // `mov x0, x5` (return staging) was deleted because a later block
                // redefined x0, and the function returned garbage (exit 2).
                // x8+ cannot be live-out: x8-x17 are caller-saved and x19-x28 are
                // restored by the epilogue before the ret, which is a redefinition.
                LineKind::Ret => {
                    if dst < 8 {
                        valid = false;
                        break;
                    }
                    straight = false;
                }
                LineKind::Label => {
                    if referenced.contains(lines[j].trim().trim_end_matches(':')) {
                        straight = false;
                    }
                }
                // Calls clobber src (x0) and all caller-saved registers. Rather
                // than reason about save/restore pairs, stop without committing.
                LineKind::Call => {
                    valid = false;
                    break;
                }
                _ => {
                    // Kinds whose destination register written_gp_register
                    // models precisely.
                    let trusted = matches!(
                        kinds[j],
                        LineKind::Move { .. }
                            | LineKind::MoveImm { .. }
                            | LineKind::MoveWide { .. }
                            | LineKind::Sxtw { .. }
                            | LineKind::LoadSp { .. }
                            | LineKind::LoadswSp { .. }
                            | LineKind::Alu
                            | LineKind::Compare
                            | LineKind::Branch
                            | LineKind::CondBranch
                            | LineKind::CmpBranch
                            | LineKind::StoreSp { .. }
                    );
                    let written = written_gp_register(&lines[j], kinds[j]);
                    if (trusted && written == Some(src)) || (!trusted && mentions(&lines[j], src)) {
                        src_alive = false;
                    }
                    if mentions(&lines[j], dst) {
                        if trusted && written == Some(dst) && mention_count(&lines[j], dst) == 1 {
                            // The redefinition is outside the mov's block,
                            // or a conditional transfer can divert around
                            // it, so the textual argument no longer holds.
                            // Ask the CFG the exact question instead of
                            // giving up: fire only when the redefinition
                            // dominates every read of dst the mov could
                            // have fed.  `glibc_memcmp` at -Os is rejected
                            // here — .LBB37 reads x19 on a path that never
                            // ran the redefinition — while a loop-carried
                            // redefinition, which dominates all of its
                            // readers, is accepted and the fold fires.
                            let dominated = if !cfg_resolvable {
                                false
                            } else {
                                if cfg.is_none() {
                                    let built = Cfg::build(&lines[..], &kinds[..], n);
                                    cfg_resolvable = built.is_some();
                                    cfg = built;
                                }
                                match &cfg {
                                    Some(c) => c.redef_covers_all_reads(
                                        &lines[..],
                                        &kinds[..],
                                        dst,
                                        i,
                                        j,
                                        &uses,
                                    ),
                                    None => false,
                                }
                            };
                            if !dominated {
                                valid = false;
                                break;
                            }
                            // dst overwritten without being read: the mov's
                            // value is dead past this instruction (register
                            // assignments are per-value with disjoint live
                            // intervals, so no later text can use the old
                            // value).  Reached here the redefinition is in the
                            // mov's own block, or the CFG proved it dominates
                            // every read of dst.
                            provably_dead = true;
                            dead_by_redef = true;
                            break;
                        }
                        // A pre/post-indexed writeback WRITES the base:
                        // renaming this address use onto src would redirect
                        // the post-increment onto the alias source and
                        // corrupt it (`mov x1,x5; str x9,[x1],#8` must not
                        // become `str x9,[x5],#8`).
                        if implicitly_writes_a64(&lines[j], dst) {
                            valid = false;
                            break;
                        }
                        let address = format!("[{}", xreg_name(dst));
                        if straight
                            && src_alive
                            && mention_count(&lines[j], dst) == 1
                            && lines[j].contains(&address)
                        {
                            // dst used purely as the address base of a
                            // load/store while src is alive: rewritable.
                            uses.push(j);
                        } else {
                            // Non-address use, an unmodelled effect, or an
                            // address use after src died: the mov must stay.
                            valid = false;
                            break;
                        }
                    }
                }
            }
            // Code after an unconditional branch is reached only through a
            // label, i.e. from some other path.
            if kinds[j] == LineKind::Branch {
                straight = false;
            }
            j += 1;
        }
        if j == n {
            provably_dead = true; // scanned to the end of the file
        }
        // A copy killed by a redefinition is deleted whether or not it had
        // address uses to rewrite: it feeds nothing.  Gating this on
        // `!uses.is_empty()` left every dead copy without rewritable uses in
        // the output.  Copies that merely survive to the end of the function
        // still need their uses rewritten, since dst may be live-out there.
        if valid && provably_dead && (!uses.is_empty() || dead_by_redef) {
            for use_idx in uses {
                lines[use_idx] =
                    rename_register_operand(&lines[use_idx], xreg_name(dst), xreg_name(src));
                kinds[use_idx] = classify_line(&lines[use_idx]);
            }
            kinds[i] = LineKind::Nop;
            changed = true;
        }
    }
    changed
}

/// Fold an SSA pointer update that is copied back to its loop-carried register:
/// `mov x0,xS; add x0,xS,#K; mov xT,x0; ...; mov xS,xT` → `add xS,xS,#K`.
/// The scan proves neither xS nor xT is referenced in the intervening region.
fn fold_destructive_pointer_updates(
    lines: &mut [String],
    kinds: &mut [LineKind],
    n: usize,
) -> bool {
    fn mentions(line: &str, reg: u8) -> bool {
        line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|tok| tok == xreg_name(reg) || tok == wreg_name(reg))
    }
    let mut changed = false;
    for i in 0..n.saturating_sub(3) {
        let LineKind::Move {
            dst: 0,
            src,
            is_32bit: false,
        } = kinds[i]
        else {
            continue;
        };
        if src == 0 || src >= 29 {
            continue;
        }
        let mut j = i + 1;
        while j < n && kinds[j] == LineKind::Nop {
            j += 1;
        }
        if j >= n || kinds[j] != LineKind::Alu {
            continue;
        }
        let expected = format!("add x0, {}, #", xreg_name(src));
        let trimmed = lines[j].trim();
        if !trimmed.starts_with(&expected) {
            continue;
        }
        let immediate = match trimmed
            .rsplit_once('#')
            .and_then(|(_, v)| v.parse::<i64>().ok())
        {
            Some(v) if (0..=4095).contains(&v) => v,
            _ => continue,
        };
        let mut k = j + 1;
        while k < n && kinds[k] == LineKind::Nop {
            k += 1;
        }
        let temp = match kinds.get(k).copied() {
            Some(LineKind::Move {
                dst,
                src: 0,
                is_32bit: false,
            }) if dst != src => dst,
            _ => continue,
        };
        let mut end = k + 1;
        let mut valid = true;
        let mut found = None;
        while end < n && end <= k + 16 {
            if matches!(
                kinds[end],
                LineKind::Label
                    | LineKind::Branch
                    | LineKind::CondBranch
                    | LineKind::CmpBranch
                    | LineKind::Call
                    | LineKind::Ret
            ) {
                break;
            }
            if let LineKind::Move {
                dst,
                src: move_src,
                is_32bit: false,
            } = kinds[end]
            {
                if dst == src && move_src == temp {
                    found = Some(end);
                    break;
                }
            }
            if mentions(&lines[end], src) || mentions(&lines[end], temp) {
                valid = false;
                break;
            }
            end += 1;
        }
        let Some(end) = found else { continue };
        if !valid {
            continue;
        }
        lines[i] = format!(
            "    add {}, {}, #{}",
            xreg_name(src),
            xreg_name(src),
            immediate
        );
        kinds[i] = LineKind::Alu;
        kinds[j] = LineKind::Nop;
        kinds[k] = LineKind::Nop;
        kinds[end] = LineKind::Nop;
        changed = true;
    }
    changed
}

/// Reuse a value already copied out of a stack slot inside one basic block.
///
/// Register-pressure-heavy code commonly contains
/// `ldr x0, [sp,#N]; mov wD,w0` several times for the same spill.  Once the
/// first copy is in a register, later reloads can source that register until
/// either it or the slot is overwritten.  Keep this deliberately local and
/// clear state for instruction classes whose register effects are ambiguous.
fn reuse_stack_loads_within_blocks(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    if std::env::var("CCC_NO_REUSE_STACK_LOADS").is_ok() {
        return false;
    }
    let mut cached: Vec<(i32, bool, u8, bool)> = Vec::new();
    let mut changed = false;
    let mut i = 0;
    let mut block_safe = false;

    while i < n {
        if kinds[i] == LineKind::Label {
            let mut j = i + 1;
            block_safe = true;
            while j < n && kinds[j] != LineKind::Label {
                if matches!(
                    kinds[j],
                    LineKind::MemOther
                        | LineKind::Other
                        | LineKind::StorePairSp
                        | LineKind::LoadPairSp
                        | LineKind::LoadsbReg
                        | LineKind::Call
                ) {
                    block_safe = false;
                    break;
                }
                j += 1;
            }
        }
        match kinds[i] {
            LineKind::Label
            | LineKind::Branch
            | LineKind::CondBranch
            | LineKind::CmpBranch
            | LineKind::Call
            | LineKind::Ret
            | LineKind::MemOther
            | LineKind::Other
            | LineKind::StorePairSp
            | LineKind::LoadPairSp
            | LineKind::LoadsbReg => cached.clear(),
            LineKind::StoreSp {
                offset, is_word, ..
            } => {
                let lo = offset;
                let hi = lo + if is_word { 4 } else { 8 };
                cached.retain(|&(off, word, _, _)| {
                    let hi2 = off + if word { 4 } else { 8 };
                    hi2 <= lo || off >= hi
                });
            }
            _ if a64_writes_sp(&lines[i]) => cached.clear(),
            _ => {}
        }

        if !block_safe {
            i += 1;
            continue;
        }

        let (load_reg, offset, is_word) = match kinds[i] {
            LineKind::LoadSp {
                reg,
                offset,
                is_word,
            } => (reg, offset, is_word),
            _ => {
                if let Some(dst) = written_gp_register(&lines[i], kinds[i]) {
                    cached.retain(|(_, _, reg, _)| *reg != dst);
                }
                i += 1;
                continue;
            }
        };

        let old = cached
            .iter()
            .find(|(off, word, reg, _)| *off == offset && *word == is_word && *reg != load_reg)
            .copied();
        cached.retain(|(_, _, reg, _)| *reg != load_reg);

        let mut j = i + 1;
        while j < n && kinds[j] == LineKind::Nop {
            j += 1;
        }
        if j < n {
            if let LineKind::Move { dst, src, is_32bit } = kinds[j] {
                if src == load_reg {
                    if let Some((_, _, source, source_word)) =
                        old.filter(|entry| entry.3 == is_32bit)
                    {
                        // NOPing the load is only sound if its register has no
                        // other readers before it is next fully overwritten —
                        // copy propagation (which runs BEFORE this pass) can
                        // move an instruction's reference onto the load's own
                        // register (rewriting `add x1, x5, x2` to read the
                        // copy source), and deleting the load would leave
                        // that read with stale contents. Audited adoption of
                        // levkropp f958b6a fix (e) (strlen_bench segfault on
                        // his tree; same pass order hazard exists here).
                        if !load_reg_is_dead_after(lines, kinds, j + 1, load_reg) {
                            i += 1;
                            continue;
                        }
                        kinds[i] = LineKind::Nop;
                        lines[j] = format!(
                            "    mov {}, {}",
                            if is_32bit {
                                wreg_name(dst)
                            } else {
                                xreg_name(dst)
                            },
                            if source_word {
                                wreg_name(source)
                            } else {
                                xreg_name(source)
                            }
                        );
                        kinds[j] = LineKind::Move {
                            dst,
                            src: source,
                            is_32bit,
                        };
                        changed = true;
                    }
                    cached.retain(|(_, _, reg, _)| *reg != dst);
                    cached.retain(|(off, word, _, _)| *off != offset || *word != is_word);
                    cached.push((offset, is_word, dst, is_32bit));
                    i = j + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
    changed
}

/// True when `load_reg` (`xN`/`wN`) is provably overwritten before any read on
/// the straight-line block starting at `start`.
fn load_reg_is_dead_after(
    lines: &[String],
    kinds: &[LineKind],
    start: usize,
    load_reg: u8,
) -> bool {
    let xn = xreg_name(load_reg);
    let wn = wreg_name(load_reg);
    let mut k = start;
    while k < lines.len() {
        if kinds[k] == LineKind::Nop {
            k += 1;
            continue;
        }
        let mentions = lines[k]
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|tok| tok == xn || tok == wn);
        if mentions {
            return match kinds[k] {
                LineKind::Move { dst, src, .. } => dst == load_reg && src != load_reg,
                LineKind::MoveImm { dst } | LineKind::MoveWide { dst } => dst == load_reg,
                LineKind::LoadSp { reg, .. } | LineKind::LoadswSp { reg, .. } => reg == load_reg,
                _ => false,
            };
        }
        match kinds[k] {
            LineKind::Label
            | LineKind::Branch
            | LineKind::CondBranch
            | LineKind::CmpBranch
            | LineKind::Call
            | LineKind::Ret
            | LineKind::Directive => return false,
            _ => {}
        }
        k += 1;
    }
    false
}

/// Return the GP register written by instruction classes whose first operand
/// is unambiguously a destination. Unknown classes are handled by clearing the
/// cache in the caller.
fn written_gp_register(line: &str, kind: LineKind) -> Option<u8> {
    match kind {
        LineKind::Move { dst, .. }
        | LineKind::MoveImm { dst }
        | LineKind::MoveWide { dst }
        | LineKind::Sxtw { dst, .. }
        | LineKind::LoadSp { reg: dst, .. }
        | LineKind::LoadswSp { reg: dst, .. } => Some(dst),
        LineKind::Alu => {
            let operands = line.trim().split_once(' ')?.1;
            let dst = operands.split(',').next()?;
            let reg = parse_reg(dst);
            (reg != REG_NONE).then_some(reg)
        }
        // Loads, `adrp`, `cset`, `csel`, bitfield moves, GP transfers out
        // of FP registers...: single-destination producers whose first
        // operand is their only write (no writeback form qualifies).  Left
        // unknown, the liveness counted their destination as a READ and kept
        // a dead accumulator alive across every one of them.
        LineKind::MemOther | LineKind::Other | LineKind::LoadsbReg => {
            renamable_def_dest(line).map(|(reg, _)| reg)
        }
        _ => None,
    }
}

/// Delete a register move or constant materialization (`mov`, `movz`,
/// `movn`) whose destination no path reads before redefining it.
///
/// The question is pure dataflow, answered by `abi_liveness` over the whole
/// function: a call reads x0-x8, a return x0/x1 and x19-x30, a tail call
/// all of them, and control flow it cannot resolve (a jump table) keeps
/// every move.  The pass this replaces deleted `mov x9, xN` when a
/// straight-line scan reached a label, branch, call or return before any
/// mention of x9 -- sound only while x9 held a block-local address, which
/// stopped being true once pure scalar-ALU functions allocate x9-x15 as
/// ordinary registers (`mov x9, x3; .Lloop: ... add x0, x0, x9` lost its
/// loop-carried operand).  Writes to x29, x30 and sp are frame bookkeeping
/// and stay.
fn eliminate_dead_moves(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    let candidate = |k: LineKind| match k {
        LineKind::Move { dst, .. } | LineKind::MoveImm { dst } | LineKind::MoveWide { dst } => {
            (dst < 29).then_some(dst)
        }
        _ => None,
    };
    if !kinds[..n].iter().any(|&k| candidate(k).is_some()) {
        return false;
    }
    let Some(live) = abi_liveness(lines, kinds, n) else {
        return false;
    };
    let mut changed = false;
    for i in 0..n {
        let Some(dst) = candidate(kinds[i]) else {
            continue;
        };
        // Live after line i = live before line i + 1 (Nop/Directive/Label
        // lines carry the set through unchanged); the end of the text is an
        // open exit where everything is live.
        let live_after = live.get(i + 1).copied().unwrap_or(A64_ALL_GP);
        if live_after & (1u64 << dst) == 0 {
            kinds[i] = LineKind::Nop;
            changed = true;
        }
    }
    changed
}

/// Give a loop latch the conditional back edge.
///
/// A latch ending `b.cc .Lexit; b .Lhead` runs two branches per iteration
/// (the exit test falls through into the back edge); `b.!cc .Lhead; b
/// .Lexit` runs one, and the exit branch runs once.  GCC and Clang always
/// close a loop with the conditional branch.  When `.Lexit` directly
/// follows, `fuse_branch_over_branch` already deletes the second branch;
/// this is the layout where the exit block lives elsewhere.
///
/// The rewrite only swaps which edge is conditional, so it is exact.  It
/// applies when:
/// * `.Lhead` is defined above the pair in this function (a back edge);
/// * `.Lexit` is not inside `[.Lhead, latch]`: a target inside the loop is
///   no exit, and the rewritten pair would match again with the roles
///   swapped;
/// * the conditional is `b.cc` (`al`/`nv` have no inverse) or `cbz`/`cbnz`
///   -- `tbz`/`tbnz` reach only +-32 KB;
/// * nothing but deleted lines and inert directives separate the two
///   branches (a label there would make `b .Lhead` a block of its own);
/// * the header is within reach of the conditional (`BranchCensus`).
fn invert_loop_latches(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    let mut census: Option<BranchCensus> = None;
    let mut changed = false;
    for i in 0..n {
        let kind = kinds[i];
        if !matches!(kind, LineKind::CondBranch | LineKind::CmpBranch) {
            continue;
        }
        if kind == LineKind::CmpBranch
            && cmp_branch_parts(&lines[i]).is_none_or(|(m, _, _)| m != "cbz" && m != "cbnz")
        {
            continue;
        }
        let Some(j) = (i + 1..n).find(|&k| {
            !(kinds[k] == LineKind::Nop
                || (kinds[k] == LineKind::Directive && inert_directive(&lines[k])))
        }) else {
            continue;
        };
        if kinds[j] != LineKind::Branch {
            continue;
        }
        let (Some(exit), Some(head)) = (
            range_limited_branch_target(&lines[i], kind),
            branch_target(&lines[j]),
        ) else {
            continue;
        };
        // Labels are never rewritten here, so one census serves the walk.
        let census = census.get_or_insert_with(|| BranchCensus::new(lines, kinds));
        let Some(h) = census.labels.get(head).copied().filter(|&h| h < i) else {
            continue;
        };
        // An exit label defined in this function must lie outside the
        // loop; one defined elsewhere (a tail call) is outside by nature.
        if census.labels.get(exit).is_some_and(|e| (h..=j).contains(e)) {
            continue;
        }
        if census
            .distance(i, head)
            .is_none_or(|d| d >= COND_BRANCH_SAFE_DISTANCE)
        {
            continue;
        }
        let Some(cond) = retarget_branch_over_branch(&lines[i], kind, head) else {
            continue;
        };
        let back = format!("    b {exit}");
        lines[i] = cond;
        kinds[i] = classify_line(&lines[i]);
        lines[j] = back;
        kinds[j] = classify_line(&lines[j]);
        changed = true;
    }
    changed
}

/// Remove a move into an AArch64 caller-saved staging register when the value
/// is never referenced before the next call clobbers it. Copy propagation
/// commonly turns
/// `mov x9, x24; mov x0, x9; bl f` into
/// `mov x9, x24; mov x0, x24; bl f`, leaving the first move dead.
fn eliminate_dead_call_staging_moves(lines: &[String], kinds: &mut [LineKind], n: usize) -> bool {
    fn mentions_reg(line: &str, reg: u8) -> bool {
        line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|token| token == xreg_name(reg) || token == wreg_name(reg))
    }

    let mut changed = false;
    for i in 0..n {
        let dst = match kinds[i] {
            LineKind::Move { dst, .. } if (9..=15).contains(&dst) => dst,
            _ => continue,
        };
        let mut j = i + 1;
        let mut used = false;
        let mut reaches_call = false;
        while j < n {
            match kinds[j] {
                LineKind::Nop | LineKind::Directive => {}
                LineKind::Call => {
                    reaches_call = true;
                    break;
                }
                LineKind::Label
                | LineKind::Branch
                | LineKind::CondBranch
                | LineKind::CmpBranch
                | LineKind::Ret => break,
                _ => {
                    if mentions_reg(&lines[j], dst) {
                        used = true;
                        break;
                    }
                }
            }
            j += 1;
        }
        if reaches_call && !used {
            kinds[i] = LineKind::Nop;
            changed = true;
        }
    }
    changed
}

// ── Pass 1: Adjacent store/load elimination ──────────────────────────────────
//
// Pattern: str xN, [sp, #off]  →  ldr xN, [sp, #off]  (same reg, same offset)
// The load is redundant since the value is already in the register.
// Also: str xN, [sp, #off]  →  ldr xM, [sp, #off]  → replace load with mov xM, xN
// Also handles: str wN, [sp, #off]  →  ldrsw xN, [sp, #off]

// ── FP spill slot load forwarding ────────────────────────────────────────────
//
// Pattern: `str dS, [sp, #off]` (or via a materialized `sp`-derived base
// register) followed by `ldr dD, [sp, #off]` in the same block. The slot-home
// emission produces these store/reload round-trips for unallocated FP
// temporaries; the load is replaceable with `fmov dD, dS` (or deleted when
// dD == dS) as long as neither the slot nor dS is clobbered in between.
//
// Tracking is deliberately conservative: any store through an unknown base,
// any call, and any control-flow boundary drops all state, and any write of
// a source register drops the entries that forward from it.

/// Parse an FP register name token (`d7`, `s3`, `q16`, `v2`, `v2.2d`) to its
/// register number.
fn fp_token_reg(tok: &str) -> Option<u8> {
    let tok = tok.trim();
    let digits = match tok.as_bytes().first() {
        Some(b'd') | Some(b's') | Some(b'q') | Some(b'v') => {
            let mut end = 1;
            while end < tok.len() && tok.as_bytes()[end].is_ascii_digit() {
                end += 1;
            }
            if end == 1 {
                return None;
            }
            &tok[1..end]
        }
        _ => return None,
    };
    digits.parse::<u8>().ok().filter(|&r| r <= 31)
}

/// An FP memory operand location: direct `[sp, #off]` slot, or a register
/// base with a byte offset (`[xN]` / `[xN, #k]`).
#[derive(Clone, Copy)]
enum FpAddr {
    Sp(i32),
    Base(u8, i32),
}

/// Parse `str dS, ...` / `ldr dD, ...` (d/s/q widths) into (reg, FpAddr).
fn parse_fp_mem(line: &str) -> Option<(bool, u8, FpAddr, u8)> {
    let t = line.trim();
    let (is_store, rest) = if let Some(r) = t.strip_prefix("str ") {
        (true, r)
    } else if let Some(r) = t.strip_prefix("ldr ") {
        (false, r)
    } else {
        return None;
    };
    let (reg_str, addr) = rest.split_once(", ")?;
    let reg_str = reg_str.trim();
    let width = reg_str.as_bytes().first().copied()?;
    if !matches!(width, b'd' | b's' | b'q') {
        return None;
    }
    let reg = fp_token_reg(reg_str)?;
    let addr = addr.trim();
    if let Some(off) = parse_sp_offset(addr) {
        return Some((is_store, reg, FpAddr::Sp(off), width));
    }
    if addr.starts_with("[x") && addr.ends_with(']') && !addr.contains('!') {
        let inner = &addr[1..addr.len() - 1];
        let (base, off) = match inner.split_once(", ") {
            Some((b, o)) => (b.trim(), o.trim().strip_prefix('#')?.parse::<i32>().ok()?),
            None => (inner.trim(), 0),
        };
        let base_reg = parse_reg(base);
        if base_reg < 29 {
            return Some((is_store, reg, FpAddr::Base(base_reg, off), width));
        }
    }
    None
}

/// Width in bytes of an FP spill slot access kind.
fn fp_access_width(width: u8) -> i32 {
    match width {
        b's' => 4,
        b'q' => 16,
        _ => 8, // d
    }
}

/// Does this line write FP register `num` (any d/s/q/v name form) as its
/// destination? Store/branch/compare mnemonics never write a register.
fn fp_reg_written(line: &str, num: u8) -> bool {
    let t = line.trim();
    let Some((mnem, rest)) = t.split_once(' ') else {
        return false;
    };
    if matches!(
        mnem,
        "str"
            | "stp"
            | "strb"
            | "strh"
            | "stur"
            | "sturb"
            | "sturh"
            | "stlr"
            | "stlrb"
            | "stlrh"
            | "fcmp"
            | "fcmpe"
            | "b"
            | "ret"
            | "cbz"
            | "cbnz"
            | "tbz"
            | "tbnz"
            | "cmp"
            | "cmn"
    ) || mnem.starts_with("b.")
    {
        return false;
    }
    rest.split(',')
        .next()
        .is_some_and(|first| fp_token_reg(first) == Some(num))
        // Writeback bases are GP registers, but the family numbering is
        // shared with the v-registers: a false positive here only drops
        // forwarding state (the documented, sound direction).
        || implicitly_writes_a64(t, num)
}

/// Does this line write GP register `num` (x or w form)? Checks the first two
/// operand positions (pair loads write the second). False positives are fine
/// (callers only use this to drop tracking state, never to enable a rewrite);
/// false negatives are not, so store/branch/compare mnemonics are excluded and
/// anything unrecognized counts as a write when the register appears early.
fn gp_reg_written_broad(line: &str, num: u8) -> bool {
    let t = line.trim();
    let Some((mnem, rest)) = t.split_once(' ') else {
        return false;
    };
    if matches!(
        mnem,
        "str"
            | "stp"
            | "strb"
            | "strh"
            | "stur"
            | "sturb"
            | "sturh"
            | "stlr"
            | "stlrb"
            | "stlrh"
            | "fcmp"
            | "fcmpe"
            | "b"
            | "ret"
            | "cbz"
            | "cbnz"
            | "tbz"
            | "tbnz"
            | "cmp"
            | "cmn"
    ) || mnem.starts_with("b.")
    {
        return false;
    }
    rest.split(',').take(2).any(|op| {
        let op = op.trim();
        op == xreg_name(num) || op == wreg_name(num)
    }) || implicitly_writes_a64(t, num)
}

// ── Adjacent FP field pair fusion (ldp/stp) ─────────────────────────────────
//
// `ldr dA, [xB]` + `ldr dC, [xB, #8]` (within a small window) → `ldp dA, dC,
// [xB]`, and likewise `str` pairs → `stp`. Struct-of-double loops (nbody,
// spectral_norm, struct_copy) load/store adjacent fields in pairs; fusing
// halves the memory-op issue slots. Bit-identical: ldp/stp move the same
// bytes as the two scalar accesses. CCC_NO_FP_PAIR disables.
//
// Soundness: the second access moves up to the first's position, so nothing
// in the gap may write memory (for loads), touch memory at all (for stores),
// or mention either destination register or the base.
fn fuse_fp_adjacent_pairs(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    if std::env::var("CCC_NO_FP_PAIR").is_ok() {
        return false;
    }
    let mention = |line: &str, reg: u8, is_fp: bool| {
        let (a, b) = if is_fp {
            (format!("d{}", reg), format!("q{}", reg))
        } else {
            (xreg_name(reg).to_string(), wreg_name(reg).to_string())
        };
        line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|tok| tok == a || tok == b)
    };
    let mut changed = false;
    for i in 0..n {
        // Skip lines already Nop'd by earlier fusions/passes: their text is
        // stale and must not be re-paired.
        if kinds[i] == LineKind::Nop {
            continue;
        }
        let Some((is_store, ra, addra, b'd')) = parse_fp_mem(&lines[i]) else {
            continue;
        };
        let base_reg = match addra {
            FpAddr::Sp(_) => u8::MAX, // sp is never rewritten mid-body
            FpAddr::Base(b, _) => b,
        };
        // Find a mergeable partner within a 4-instruction window.
        let mut partner = None;
        let mut j = i + 1;
        while j < n && j <= i + 4 {
            if kinds[j] == LineKind::Nop {
                j += 1;
                continue;
            }
            match kinds[j] {
                LineKind::Label
                | LineKind::Branch
                | LineKind::CondBranch
                | LineKind::CmpBranch
                | LineKind::Call
                | LineKind::Ret
                | LineKind::Directive => break,
                _ => {}
            }
            let tj = lines[j].trim();
            // A valid merge partner is not a hazard to itself — check for it
            // before the generic memory-hazard break.
            if let Some((is_store2, rc, addrc, b'd')) = parse_fp_mem(&lines[j]) {
                if is_store2 == is_store && rc != ra {
                    let same_base = match (addra, addrc) {
                        (FpAddr::Sp(a), FpAddr::Sp(b)) => Some((a, b)),
                        (FpAddr::Base(x, a), FpAddr::Base(y, b)) if x == y => Some((a, b)),
                        _ => None,
                    };
                    if let Some((oa, ob)) = same_base {
                        if (oa - ob).abs() == 8 {
                            // The partner's load/store moves up to position i:
                            // no gap line may mention rc (its physical register
                            // could carry a live older value), write ra, or
                            // write the base.
                            let mut ok = true;
                            for k in (i + 1)..j {
                                if kinds[k] == LineKind::Nop {
                                    continue;
                                }
                                if mention(&lines[k], rc, true)
                                    || fp_reg_written(&lines[k], ra)
                                    || (base_reg != u8::MAX
                                        && gp_reg_written_broad(&lines[k], base_reg))
                                {
                                    ok = false;
                                    break;
                                }
                            }
                            if ok {
                                partner = Some((j, rc, ob));
                            }
                            break;
                        }
                    }
                }
            }
            let is_mem = parse_fp_mem(&lines[j]).is_some()
                || matches!(
                    kinds[j],
                    LineKind::StoreSp { .. }
                        | LineKind::LoadSp { .. }
                        | LineKind::LoadswSp { .. }
                        | LineKind::MemOther
                        | LineKind::StorePairSp
                        | LineKind::LoadPairSp
                        | LineKind::LoadsbReg
                );
            // A store in the gap could alias the pending load; for store
            // fusion any memory access is a hazard.
            if is_mem && (is_store || tj.starts_with("st")) {
                break;
            }
            j += 1;
        }
        let Some((pj, rc, ob)) = partner else {
            continue;
        };
        let oa = match addra {
            FpAddr::Sp(o) => o,
            FpAddr::Base(_, o) => o,
        };
        let (lo_reg, hi_reg, lo) = if oa <= ob { (ra, rc, oa) } else { (rc, ra, ob) };
        // LDP/STP immediate offset must be in [-512, 504] and multiple of 8.
        // Outside that range gas 2.47 rejects the encoding.
        if !(-512..=504).contains(&lo) || lo % 8 != 0 {
            continue;
        }
        let base_str = match addra {
            FpAddr::Sp(_) => "sp".to_string(),
            FpAddr::Base(b, _) => xreg_name(b).to_string(),
        };
        let mnem = if is_store { "stp" } else { "ldp" };
        lines[i] = if lo == 0 {
            format!("    {} d{}, d{}, [{}]", mnem, lo_reg, hi_reg, base_str)
        } else {
            format!(
                "    {} d{}, d{}, [{}, #{}]",
                mnem, lo_reg, hi_reg, base_str, lo
            )
        };
        kinds[i] = classify_line(&lines[i]);
        kinds[pj] = LineKind::Nop;
        changed = true;
    }
    changed
}

// ── Repeated GP slot load elimination ───────────────────────────────────────
//
// `ldr x9, [sp, #off]` ... `ldr x9, [sp, #off]` (same slot, no clobber):
// spill-heavy code reloads slot-homed pointers once per field access. The
// second load is redundant (or becomes a `mov` when the destination differs).
// Same tracking discipline as forward_fp_slot_loads: stores through unknown
// bases, calls, and control-flow boundaries drop all state; a write of the
// cached register drops the entry.
fn eliminate_repeated_slot_loads(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    if std::env::var("CCC_NO_SLOT_LOAD_DEDUP").is_ok() {
        return false;
    }
    // (frame byte, is_word) -> register holding the slot's content.
    // Keys are ENTRY-sp-relative frame bytes (raw offset + sp displacement):
    // inside a `sub sp` staging window the same raw offset names a different
    // byte, and forwarding across that boundary would alias call arguments
    // with frame slots (see sp_displacements).
    let disps = sp_displacements(lines, kinds, n);
    let mut cached: FxHashMap<(i64, bool), u8> = FxHashMap::default();
    let mut changed = false;
    for i in 0..n {
        match kinds[i] {
            LineKind::Label
            | LineKind::Branch
            | LineKind::CondBranch
            | LineKind::CmpBranch
            | LineKind::Call
            | LineKind::Ret => {
                cached.clear();
                continue;
            }
            LineKind::Directive | LineKind::Nop => continue,
            LineKind::StoreSp {
                offset, is_word, ..
            } => {
                let Some(disp) = disps[i] else {
                    cached.clear();
                    continue;
                };
                // Invalidate entries overlapping the stored range.
                let lo = offset as i64 + disp;
                let hi = lo + if is_word { 4 } else { 8 };
                cached.retain(|&(off, word), _| {
                    let (l2, h2) = (off, off + if word { 4 } else { 8 });
                    h2 <= lo || l2 >= hi
                });
                continue;
            }
            LineKind::LoadSp {
                reg,
                offset,
                is_word,
            } => {
                let Some(disp) = disps[i] else {
                    cached.clear();
                    continue;
                };
                let key = (offset as i64 + disp, is_word);
                if let Some(&prev) = cached.get(&key) {
                    if prev == reg {
                        kinds[i] = LineKind::Nop;
                        changed = true;
                        continue;
                    }
                    lines[i] = format!(
                        "    mov {}, {}",
                        if is_word {
                            wreg_name(reg)
                        } else {
                            xreg_name(reg)
                        },
                        if is_word {
                            wreg_name(prev)
                        } else {
                            xreg_name(prev)
                        }
                    );
                    kinds[i] = LineKind::Move {
                        dst: reg,
                        src: prev,
                        is_32bit: is_word,
                    };
                    changed = true;
                }
                // The load (or its mov replacement) writes `reg`: any entry
                // cached under it is stale. Then record the new mapping.
                cached.retain(|_, &mut r| r != reg);
                cached.insert(key, reg);
                continue;
            }
            _ => {}
        }
        let t = lines[i].trim();
        // Stores and atomic RMWs through untracked bases may hit the frame: drop everything.
        if t.starts_with("st")
            || t.starts_with("cas")
            || t.starts_with("swp")
            || t.starts_with("ldadd")
            || t.starts_with("ldclr")
            || t.starts_with("ldeor")
            || t.starts_with("ldset")
        {
            cached.clear();
            continue;
        }
        // Loads and other instructions only invalidate via their destination.
        if let Some(w) = written_gp_register(&lines[i], kinds[i]) {
            cached.retain(|_, &mut r| r != w);
        } else {
            // Unrecognized kinds: check destination-position mentions broadly.
            let mut dead = Vec::new();
            for &r in cached.values() {
                if gp_reg_written_broad(&lines[i], r) {
                    dead.push(r);
                }
            }
            for r in dead {
                cached.retain(|_, &mut v| v != r);
            }
        }
    }
    changed
}

/// Strict single-destination form: only the first operand position, and only
/// when it is the line's sole mention of the register (a read-write like
/// `add x0, x0, #1` is NOT a pure overwrite).
fn gp_reg_write_only(line: &str, num: u8) -> bool {
    let t = line.trim();
    let Some((mnem, rest)) = t.split_once(' ') else {
        return false;
    };
    if matches!(
        mnem,
        "str"
            | "stp"
            | "strb"
            | "strh"
            | "stur"
            | "sturb"
            | "sturh"
            | "stlr"
            | "stlrb"
            | "stlrh"
            | "fcmp"
            | "fcmpe"
            | "b"
            | "bl"
            | "ret"
            | "cbz"
            | "cbnz"
            | "tbz"
            | "tbnz"
            | "cmp"
            | "cmn"
    ) || mnem.starts_with("b.")
    {
        return false;
    }
    let (xa, wa) = (xreg_name(num), wreg_name(num));
    let first = rest.split(',').next().map(str::trim);
    if first != Some(xa) && first != Some(wa) {
        return false;
    }
    t.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|tok| *tok == xa || *tok == wa)
        .count()
        == 1
}

fn forward_fp_slot_loads(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    if std::env::var("CCC_NO_FP_SLOT_FWD").is_ok() {
        return false;
    }
    // slot (offset, width) -> source FP register number
    let mut slot_src: FxHashMap<(i32, u8), u8> = FxHashMap::default();
    // sp-derived base register -> sp offset (`add xN, sp, #off` / `mov xN, sp`)
    let mut base_off: FxHashMap<u8, i32> = FxHashMap::default();
    let mut changed = false;

    let mut i = 0;
    while i < n {
        match kinds[i] {
            LineKind::Label
            | LineKind::Branch
            | LineKind::CondBranch
            | LineKind::CmpBranch
            | LineKind::Call
            | LineKind::Ret => {
                slot_src.clear();
                base_off.clear();
                i += 1;
                continue;
            }
            LineKind::Directive | LineKind::Nop => {
                i += 1;
                continue;
            }
            _ => {}
        }

        let t = lines[i].trim().to_string();
        if a64_writes_sp(&t) {
            slot_src.clear();
            base_off.clear();
            i += 1;
            continue;
        }

        // Track sp-derived base registers: `add xN, sp, #off`, `mov xN, sp`.
        if let Some(rest) = t.strip_prefix("add ") {
            if let Some((dst_s, srcs)) = rest.split_once(", ") {
                if let Some((src_s, imm_s)) = srcs.split_once(", ") {
                    if src_s.trim() == "sp" {
                        let dst = parse_reg(dst_s.trim());
                        if dst < 29 {
                            if let Some(imm) = imm_s
                                .trim()
                                .strip_prefix('#')
                                .and_then(|v| v.parse::<i32>().ok())
                            {
                                base_off.insert(dst, imm);
                                i += 1;
                                continue;
                            }
                        }
                    }
                }
            }
        } else if let Some(rest) = t.strip_prefix("mov ") {
            if let Some((dst_s, src_s)) = rest.split_once(", ") {
                if src_s.trim() == "sp" {
                    let dst = parse_reg(dst_s.trim());
                    if dst < 29 {
                        base_off.insert(dst, 0);
                        i += 1;
                        continue;
                    }
                }
            }
        }

        // Any write of a tracked base register invalidates its mapping.
        // (Broad check: loads through untracked bases and pair loads can also
        // rewrite the register; over-dropping only loses optimization.)
        {
            let mut dead_bases = Vec::new();
            for &b in base_off.keys() {
                if written_gp_register(&lines[i], kinds[i]) == Some(b)
                    || gp_reg_written_broad(&lines[i], b)
                {
                    dead_bases.push(b);
                }
            }
            for b in dead_bases {
                base_off.remove(&b);
            }
        }

        if let Some((is_store, reg, addr, width)) = parse_fp_mem(&lines[i]) {
            let slot_off = match addr {
                FpAddr::Sp(off) => Some(off),
                FpAddr::Base(b, k) => base_off.get(&b).map(|&base| base + k),
            };
            let Some(slot_off) = slot_off else {
                // Unknown base: a store through it may alias anything tracked.
                if is_store {
                    slot_src.clear();
                    base_off.clear();
                } else {
                    // Unknown-base load still clobbers its destination.
                    let mut to_drop = Vec::new();
                    for (&key, &s) in slot_src.iter() {
                        if s == reg {
                            to_drop.push(key);
                        }
                    }
                    for key in to_drop {
                        slot_src.remove(&key);
                    }
                }
                i += 1;
                continue;
            };
            if is_store {
                let (lo, hi) = (slot_off, slot_off + fp_access_width(width));
                slot_src.retain(|&(off, w), _| {
                    let (l2, h2) = (off, off + fp_access_width(w));
                    h2 <= lo || l2 >= hi
                });
                slot_src.insert((slot_off, width), reg);
            } else {
                if let Some(&src) = slot_src.get(&(slot_off, width)) {
                    if src == reg {
                        // Loading a slot into the register that already holds
                        // its content: redundant.
                        kinds[i] = LineKind::Nop;
                        changed = true;
                        i += 1;
                        continue;
                    }
                    lines[i] = if width == b'q' {
                        format!("    mov v{}.16b, v{}.16b", reg, src)
                    } else {
                        format!(
                            "    fmov {}{}, {}{}",
                            width as char, reg, width as char, src
                        )
                    };
                    kinds[i] = classify_line(&lines[i]);
                    changed = true;
                }
                // The load writes its destination register, whether or not a
                // forward happened: entries forwarding FROM that register are
                // now stale. (Missing this clobbered a still-tracked entry
                // whose source was silently reloaded between store and use.)
                slot_src.retain(|_, &mut s| s != reg);
            }
            i += 1;
            continue;
        }

        // GP stack stores invalidate overlapping FP entries.
        if let LineKind::StoreSp {
            offset, is_word, ..
        } = kinds[i]
        {
            let (lo, hi) = (offset, offset + if is_word { 4 } else { 8 });
            slot_src.retain(|&(off, w), _| {
                let (l2, h2) = (off, off + fp_access_width(w));
                h2 <= lo || l2 >= hi
            });
            i += 1;
            continue;
        }

        match kinds[i] {
            // Untracked store / atomic RMW forms may write anywhere: drop all state.
            LineKind::MemOther | LineKind::StorePairSp | LineKind::Other
                if t.starts_with("st")
                    || t.starts_with("cas")
                    || t.starts_with("swp")
                    || t.starts_with("ldadd")
                    || t.starts_with("ldclr")
                    || t.starts_with("ldeor")
                    || t.starts_with("ldset") =>
            {
                slot_src.clear();
                base_off.clear();
            }
            // Pair loads write two registers: drop entries sourcing either.
            LineKind::LoadPairSp => {
                let mut ops = t
                    .trim_start_matches("ldp ")
                    .split(',')
                    .take(2)
                    .filter_map(|tok| fp_token_reg(tok));
                let (a, b) = (ops.next(), ops.next());
                slot_src.retain(|_, &mut s| Some(s) != a && Some(s) != b);
            }
            // Other instructions: drop entries whose source register they write.
            _ => {
                let mut to_drop = Vec::new();
                for (&key, &s) in slot_src.iter() {
                    if fp_reg_written(&lines[i], s) {
                        to_drop.push(key);
                    }
                }
                for key in to_drop {
                    slot_src.remove(&key);
                }
            }
        }
        i += 1;
    }
    changed
}

fn eliminate_adjacent_store_load(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    // Pair store→load by FRAME BYTE (raw offset + sp displacement): the
    // outgoing-args staging window reuses raw offsets for different bytes
    // (see sp_displacements).
    let disps = sp_displacements(lines, kinds, n);
    let mut changed = false;
    let mut i = 0;
    while i + 1 < n {
        if let LineKind::StoreSp {
            reg: store_reg,
            offset: store_off,
            is_word: store_word,
        } = kinds[i]
        {
            let Some(disp_i) = disps[i] else {
                i += 1;
                continue;
            };
            // Look ahead for the matching load (skip Nops)
            let mut j = i + 1;
            while j < n && kinds[j] == LineKind::Nop {
                j += 1;
            }
            if j < n {
                if let Some(disp_j) = disps[j] {
                    match kinds[j] {
                        LineKind::LoadSp {
                            reg: load_reg,
                            offset: load_off,
                            is_word: load_word,
                        } if store_off as i64 + disp_i == load_off as i64 + disp_j
                            && store_word == load_word =>
                        {
                            if store_reg == load_reg {
                                // Same register: eliminate the load entirely
                                kinds[j] = LineKind::Nop;
                                changed = true;
                            } else {
                                // Different register: replace load with mov
                                let reg_fmt = if store_word { wreg_name } else { xreg_name };
                                lines[j] = format!(
                                    "    mov {}, {}",
                                    reg_fmt(load_reg),
                                    reg_fmt(store_reg)
                                );
                                kinds[j] = LineKind::Move {
                                    dst: load_reg,
                                    src: store_reg,
                                    is_32bit: store_word,
                                };
                                changed = true;
                            }
                        }
                        // str wN, [sp, #off] followed by ldrsw xM, [sp, #off]
                        // The value was just stored as a word; sign-extending load can be replaced
                        // with sxtw xM, wN (or eliminated if same reg).
                        LineKind::LoadswSp {
                            reg: load_reg,
                            offset: load_off,
                        } if store_off as i64 + disp_i == load_off as i64 + disp_j
                            && store_word =>
                        {
                            lines[j] = format!(
                                "    sxtw {}, {}",
                                xreg_name(load_reg),
                                wreg_name(store_reg)
                            );
                            kinds[j] = LineKind::Sxtw {
                                dst: load_reg,
                                src: store_reg,
                            };
                            changed = true;
                        }
                        _ => {}
                    }
                }
            }
        }
        i += 1;
    }
    changed
}

// ── Pass 2: Redundant branch elimination ─────────────────────────────────────
//
// Pattern: b .LBBN  ;  .LBBN:  (branch to immediately next label)
// Falls through naturally, so the branch is redundant.

fn eliminate_redundant_branches(lines: &[String], kinds: &mut [LineKind], n: usize) -> bool {
    let mut changed = false;
    for i in 0..n {
        // `b .Lnext`, `b.cc .Lnext`, `cbz .Lnext` and `tbz .Lnext` are all dead
        // when `.Lnext` is the label that immediately follows: taken or not,
        // control reaches the same instruction. The compare-and-branch forms
        // only read their operands, so dropping the line cannot lose a write.
        let target = match kinds[i] {
            LineKind::Branch => branch_target(&lines[i]),
            LineKind::CondBranch | LineKind::CmpBranch => {
                range_limited_branch_target(&lines[i], kinds[i])
            }
            _ => continue,
        };
        let Some(target) = target else { continue };
        let Some(j) = next_insn(kinds, i + 1, n) else {
            continue;
        };
        if kinds[j] == LineKind::Label && label_name(&lines[j]) == Some(target) {
            kinds[i] = LineKind::Nop;
            changed = true;
        }
    }
    changed
}

// ── Pass 3: Self-move elimination ────────────────────────────────────────────
//
// Pattern: mov xN, xN — no-op

fn eliminate_self_moves(lines: &[String], kinds: &mut [LineKind], n: usize) -> bool {
    let mut changed = false;
    // Function starts, and the X-view liveness of the function holding the
    // current candidate: built at most once per function and pass, because
    // deleting an unobservable `mov wN, wN` changes no register's X-view
    // liveness (the line killed N, and N was not X-live after it).
    let mut starts: Option<Vec<usize>> = None;
    let mut x_view: Option<(usize, Option<Liveness>)> = None;
    for i in 0..n {
        let LineKind::Move { dst, src, is_32bit } = kinds[i] else {
            continue;
        };
        if dst != src {
            continue;
        }
        // `mov xN, xN` is a no-op. `mov wN, wN` clears bits 63:32 of xN, so
        // it stays unless that is unobservable. The straight-line proof
        // (`zext_self_move_unobservable`) is cheap: N is read, if at all,
        // only through its W view until a W write of N zeroes the upper half
        // again -- `mov w0, w0; and w0, w0, #0xff`, left behind when a
        // parameter's entry copy folds into the narrow-count mask -- or
        // until a `ret` that does not read N. Otherwise the CFG-wide one:
        // N is not X-view live after the line on any path
        // (`x_view_operands`) -- `mov w4, w4; cbz w4, .L1` for a 32-bit
        // argument zero-extended in place and tested before two returns.
        let removable = !is_32bit || zext_self_move_unobservable(lines, kinds, i, n, dst) || {
            let starts = starts.get_or_insert_with(|| {
                (0..n)
                    .filter(|&k| is_function_boundary(&lines[k]))
                    .collect()
            });
            let f = starts.partition_point(|&s| s <= i);
            let fstart = f.checked_sub(1).map_or(0, |p| starts[p]);
            let fend = starts.get(f).copied().unwrap_or(n);
            if x_view.as_ref().is_none_or(|(s, _)| *s != fstart) {
                x_view = Some((fstart, x_view_liveness(lines, kinds, fstart, fend)));
            }
            x_view
                .as_ref()
                .and_then(|(_, lv)| lv.as_ref())
                .is_some_and(|lv| lv.live_after(i, dst) == Some(false))
        };
        if removable {
            kinds[i] = LineKind::Nop;
            changed = true;
        }
    }
    changed
}

/// The (uses, defs) of `line` for "can bits 63:32 of xN be observed?" (see
/// `Liveness::build_with`). A use reads the X view: an explicit one
/// (`explicit_x_view_reads`) or an implicit one -- the argument, indirect
/// result and static-chain registers of a call (`a64_call_reads`), a
/// return's result and callee-saved registers
/// (`A64_RET_GP`) and link register, and everything for an opaque
/// inline-asm body or a supervisor call (`svc` reads x0-x8 unnamed). A
/// W-view read is no use. The defs are `gp_operands`' must-defs: a W write
/// zeroes bits 63:32 again, an X write replaces them.
///
/// `ret_reads` is what a `ret` of the enclosing function reads (`ret_gp_reads`
/// of its `RET_BITS_MARKER`); x0 drops out of it for a narrow result, whose
/// upper bits AAPCS64 leaves unspecified.  A call's narrow arguments
/// (`late::call_narrow_widths`) are read through their W views alone
/// (AAPCS64 C.16: the bits above a narrow argument are unspecified).
fn x_view_operands(line: &str, kind: LineKind, ret_reads: u64) -> (u64, u64) {
    let t = line.trim();
    if t == OPAQUE_LINE || a64_traps_to_handler(t) {
        return (u64::MAX, 0);
    }
    let mut uses = explicit_x_view_reads(t, kind);
    match kind {
        LineKind::Call => {
            uses |= a64_call_reads(t) & !narrow_arg_mask(&late::call_narrow_widths(t));
        }
        LineKind::Ret => uses |= ret_reads | 1 << 30,
        _ => {}
    }
    (uses, gp_operands(line, kind, false).1)
}

/// The argument registers `widths` marks narrow (8, 16 or 32 bits): a
/// callee reads only their W views.
fn narrow_arg_mask(widths: &[u8; 8]) -> u64 {
    widths
        .iter()
        .enumerate()
        .filter(|(_, w)| matches!(**w, 8 | 16 | 32))
        .fold(0u64, |mask, (r, _)| mask | 1u64 << r)
}

/// The X views a sibling call's tail branch on line `k` reads (0 for any
/// other line): `tail_exit_reads` without the narrow arguments of its
/// marker row.
fn x_view_exit_reads(lines: &[String], kinds: &[LineKind], k: usize) -> u64 {
    let reads = tail_exit_reads(lines, kinds, k);
    if reads == 0 {
        return 0;
    }
    let narrow =
        tail_marker_before(lines, kinds, k).map_or(0, |m| narrow_arg_mask(&late::narrow_widths(m)));
    reads & !narrow
}

/// The `RET_BITS_MARKER` width of the function `[start, end)`, if it
/// publishes one.
fn function_ret_bits(lines: &[String], start: usize, end: usize) -> Option<u32> {
    lines[start..end]
        .iter()
        .find_map(|l| l.trim_start().strip_prefix(RET_BITS_MARKER))
        .and_then(|b| b.trim().parse().ok())
}

/// "Can bits 63:32 of xN be observed?" over the function `[start, end)`:
/// `x_view_operands` with the function's own `ret` reads, and every tail
/// branch an exit reading `x_view_exit_reads`.
fn x_view_liveness(
    lines: &[String],
    kinds: &[LineKind],
    start: usize,
    end: usize,
) -> Option<Liveness> {
    let ret_reads = match function_ret_bits(lines, start, end) {
        // A narrow result: the caller reads w0 at most.
        Some(8 | 16 | 32) => ret_gp_reads(Some(0)),
        bits => ret_gp_reads(bits),
    };
    Liveness::build_with(lines, kinds, start, end, |k| {
        let (uses, defs) = x_view_operands(&lines[k], kinds[k], ret_reads);
        (uses | x_view_exit_reads(lines, kinds, k), defs)
    })
}

/// The registers whose X view `line` names other than as its written
/// destination: every `xN` token, except the destination of a
/// single-destination producer that names it nowhere else -- `sxtw x0, w0`
/// reads w0 and redefines all of x0, `add x0, x0, #1` reads x0.
fn explicit_x_view_reads(line: &str, kind: LineKind) -> u64 {
    let mut named = 0u64;
    let mut twice = 0u64;
    for r in line
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter_map(|tok| tok.strip_prefix('x')?.parse::<u8>().ok())
        .filter(|&r| r <= 30)
    {
        twice |= named & 1u64 << r;
        named |= 1u64 << r;
    }
    let dest = written_gp_register(line, kind).filter(|&r| {
        r <= 30
            && twice & 1u64 << r == 0
            && line
                .trim()
                .split_once(|c: char| c.is_ascii_whitespace())
                .and_then(|(_, ops)| ops.split(',').next())
                .is_some_and(|first| first.trim() == xreg_name(r))
    });
    match dest {
        Some(r) => named & !(1u64 << r),
        None => named,
    }
}

/// After line `i` (`mov wN, wN`), the straight-line code redefines N, or
/// returns with N dead, before anything can see bits 63:32 of xN: every line
/// up to that point reads N, if at all, only through its W view
/// (`explicit_x_view_reads`), and the redefinition is a single-destination
/// write of N (see `eliminate_self_moves`). `mov w0, w0; fmov s0, w0; cnt
/// v0.8b, v0.8b; uaddlv h0, v0.8b; fmov w0, s0` qualifies, and so do `mov w0,
/// w0; sxtw x0, w0` and `mov w4, w4; madd w0, w4, w5, w7; ret`.
fn zext_self_move_unobservable(
    lines: &[String],
    kinds: &[LineKind],
    i: usize,
    n: usize,
    reg: u8,
) -> bool {
    let (xn, wn) = (xreg_name(reg), wreg_name(reg));
    for j in i + 1..n {
        match kinds[j] {
            LineKind::Nop => continue,
            LineKind::Directive if inert_directive(&lines[j]) => continue,
            // `ret` reads x0/x1 (the GP result registers) and needs every
            // callee-saved register intact; any other caller-saved register
            // is dead there, so its upper half is unobservable -- the
            // in-place zero-extension of a 32-bit argument kept in its
            // arrival register (`mov w4, w4`) before a straight-line return.
            LineKind::Ret => return (2..=17).contains(&reg),
            // Control flow ends the straight line; a raw `.inst`/`.word` is
            // anything. An unclassified (`Other`) mnemonic is fine: only a
            // call, a return or a trap reads a GP register it does not name,
            // and naming wN reads the W view by definition.
            LineKind::Label
            | LineKind::Branch
            | LineKind::CondBranch
            | LineKind::CmpBranch
            | LineKind::Call
            | LineKind::Directive => return false,
            _ => {}
        }
        let line = lines[j].trim();
        if line == OPAQUE_LINE
            || a64_traps_to_handler(line)
            || explicit_x_view_reads(line, kinds[j]) & (1u64 << reg) != 0
        {
            return false;
        }
        let writes_n = may_write_gp(line) & (1u64 << reg) != 0;
        if !writes_n {
            // Reads wN at most: the upper half is invisible to it.
            continue;
        }
        let first = line
            .split_once(|c: char| c.is_ascii_whitespace())
            .map(|(_, ops)| ops.split(',').next().unwrap_or("").trim());
        return written_gp_register(&lines[j], kinds[j]) == Some(reg)
            && (first == Some(wn) || first == Some(xn));
    }
    false
}

// ── Pass 3b: Redundant sign-extension elimination ───────────────────────────
//
// Pattern: `sxtw xD, wS` where xS already holds a sign-extended value (written
// by `ldrsw`, an earlier `sxtw`, or a 64-bit mov of an extended register).
// The sxtw recomputes what is already true — replace with `mov xD, xS`
// (or drop entirely when D == S). Common after `ldrsw x0, [..]; mov xR, x0`
// feeding an I32→I64 cast (e.g. dot_product's per-load sxtw).
//
// A register stops being known-extended on any write: w-writes zero the upper
// bits, x-writes of unknown provenance clobber conservatively. All tracking is
// cleared at labels, branches, and calls.

fn eliminate_redundant_sxtw(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    let mut extended = [false; 33];
    extended[32] = true; // xzr is always "extended" (sxtw xD, wzr ≡ mov xD, xzr)
    let mut changed = false;
    for i in 0..n {
        match kinds[i] {
            // Control-flow barriers: nothing is known across them.
            LineKind::Label
            | LineKind::Branch
            | LineKind::CondBranch
            | LineKind::CmpBranch
            | LineKind::Call
            | LineKind::Ret => {
                extended = [false; 33];
                extended[32] = true;
            }
            // Memory and unclassified kinds: when the line's register writes
            // are known exactly (a single-destination producer, a store or a
            // compare, plus any writeback base), only those registers change
            // -- and some producers CREATE a sign-extended value: `ldrsw`,
            // the 64-bit `ldrsb`/`ldrsh`/`sxtb`/`sxth`, any `ldrb`/`ldrh`/
            // `uxtb`/`uxth` (at most 16 significant bits), `cset` (0 or 1)
            // and the 64-bit `csetm` (0 or -1).  Anything else may clobber
            // every register.
            LineKind::MemOther | LineKind::Other | LineKind::LoadsbReg | LineKind::LoadPairSp => {
                let t = lines[i].trim();
                let writeback = classify_implicit_operands_a64(t).1;
                let mnem = t.split_whitespace().next().unwrap_or("");
                let known = if t == OPAQUE_LINE || t.starts_with('#') {
                    None
                } else if let Some((dst, narrow)) = renamable_def_dest(t) {
                    let sext64 = match mnem {
                        "ldrsw" | "ldursw" | "ldrb" | "ldrh" | "ldurb" | "ldurh" | "uxtb"
                        | "uxth" | "cset" => true,
                        "ldrsb" | "ldrsh" | "ldursb" | "ldursh" | "sxtb" | "sxth" | "csetm" => {
                            !narrow
                        }
                        _ => false,
                    };
                    Some((Some((dst, sext64)), writeback))
                } else if A64_GP_READ_ONLY.contains(&mnem) {
                    Some((None, writeback))
                } else {
                    None
                };
                match known {
                    Some((def, writes)) => {
                        for r in 0..32usize {
                            if writes >> r & 1 != 0 {
                                extended[r] = false;
                            }
                        }
                        if let Some((dst, sext64)) = def {
                            extended[dst as usize] = sext64;
                        }
                    }
                    None => {
                        extended = [false; 33];
                        extended[32] = true;
                    }
                }
            }
            LineKind::LoadswSp { reg, .. } => {
                if reg < 32 {
                    extended[reg as usize] = true;
                }
            }
            LineKind::Sxtw { dst, src } => {
                if extended[src as usize] {
                    if dst == src {
                        kinds[i] = LineKind::Nop;
                    } else {
                        lines[i] = format!("    mov {}, {}", xreg_name(dst), xreg_name(src));
                        kinds[i] = LineKind::Move {
                            dst,
                            src,
                            is_32bit: false,
                        };
                    }
                    changed = true;
                }
                // Whether redundant or not, the sxtw result is sign-extended.
                if dst < 32 {
                    extended[dst as usize] = true;
                }
            }
            LineKind::Move { dst, src, is_32bit } => {
                if is_32bit {
                    // mov wN, wM zero-extends into xN — NOT a sign extension.
                    if dst < 32 {
                        extended[dst as usize] = false;
                    }
                } else if dst < 32 {
                    extended[dst as usize] = extended[src as usize];
                }
            }
            _ => {
                if let Some(dst) = written_gp_register(&lines[i], kinds[i]) {
                    if dst < 32 {
                        extended[dst as usize] = false;
                    }
                }
            }
        }
    }
    changed
}

// ── Pass 3b: Redundant byte/halfword sign-extension elimination ──────────────
//
// Mirror of eliminate_redundant_sxtw for byte and halfword extensions.  Per
// register, two facts: the narrowest k such that the 64-bit value is the sign
// extension of its low k bits (`ldrsb x`/`sxtb x` give 8, `ldrsh x`/`sxth x`
// 16, `ldrsw` 32), and the same k for the low 32 bits alone -- a W-form
// `ldrsb w`/`sxtb w` gives 8 there but zero-fills bits 63:32, so it states
// nothing about the X view.  An `sxtb`/`sxth` of a value already that narrow
// in the view it writes is a move: the char-byte loops (`ldrsb x0, [p]` then
// `sxtb` before the zero test, sieve's count loop) and the `short` compare
// (`ldrsh x8, [x0]; sxth w1, w8; cmp w1, #7`), where copy propagation then
// retires the move.  Labels, branches, calls and returns forget everything;
// any other line forgets every register it may write (`may_write_gp`: the
// writeback bases and LSE registers too).

fn eliminate_redundant_sxtb(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    /// No fact: the X view is a 64-bit value, the W view a 32-bit one.
    const UNKNOWN: [u8; 2] = [64, 32];
    fn fresh() -> [[u8; 2]; 33] {
        let mut width = [UNKNOWN; 33];
        width[32] = [1, 1]; // the zero register
        width
    }
    let mut width = fresh();
    let mut changed = false;
    for i in 0..n {
        match kinds[i] {
            LineKind::Label
            | LineKind::Branch
            | LineKind::CondBranch
            | LineKind::CmpBranch
            | LineKind::Call
            | LineKind::Ret => {
                width = fresh();
                continue;
            }
            LineKind::Nop | LineKind::Directive => continue,
            LineKind::Move { dst, src, is_32bit } => {
                if dst < 32 {
                    let from = width.get(src as usize).copied().unwrap_or(UNKNOWN);
                    // A W move copies the low word and zero-fills the rest.
                    width[dst as usize] = if is_32bit { [64, from[1]] } else { from };
                }
                continue;
            }
            _ => {}
        }
        let t = lines[i].trim().to_owned();
        let (mnemonic, rest) = t.split_once(' ').unwrap_or((t.as_str(), ""));
        let ops: Vec<&str> = rest.split(',').map(str::trim).collect();
        let dst = ops.first().map_or(REG_NONE, |o| parse_reg(o));
        let x_form = ops.first().is_some_and(|o| o.starts_with('x'));
        let extension = match mnemonic {
            "sxtb" => Some(8u8),
            "sxth" => Some(16),
            _ => None,
        };
        if let Some(bits) = extension
            && dst < 32
            && ops.len() == 2
            && ops[1].starts_with('w')
        {
            let src = parse_reg(ops[1]);
            if let Some(from) = width.get(src as usize).copied() {
                if from[usize::from(!x_form)] <= bits {
                    if dst == src {
                        kinds[i] = LineKind::Nop;
                    } else if x_form {
                        lines[i] = format!("    mov {}, {}", xreg_name(dst), xreg_name(src));
                        kinds[i] = LineKind::Move {
                            dst,
                            src,
                            is_32bit: false,
                        };
                    } else {
                        lines[i] = format!("    mov {}, {}", wreg_name(dst), wreg_name(src));
                        kinds[i] = LineKind::Move {
                            dst,
                            src,
                            is_32bit: true,
                        };
                    }
                    changed = true;
                }
                width[dst as usize] = if x_form { [bits, bits] } else { [64, bits] };
                continue;
            }
        }
        let written = may_write_gp(&t);
        for (r, slot) in width.iter_mut().enumerate().take(31) {
            if written & (1u64 << r) != 0 {
                *slot = UNKNOWN;
            }
        }
        let load = match mnemonic {
            "ldrsb" | "ldursb" => Some(8u8),
            "ldrsh" | "ldursh" => Some(16),
            "ldrsw" | "ldursw" => Some(32),
            _ => None,
        };
        // A writeback base equal to the destination is UNPREDICTABLE: only
        // a load that writes nothing but its destination states a fact.
        if let Some(bits) = load
            && dst < 31
            && written == 1u64 << dst
        {
            width[dst as usize] = if x_form {
                [bits, bits.min(32)]
            } else {
                [64, bits.min(32)]
            };
        }
    }
    changed
}

// ── Redundant zero-extension mask elimination ────────────────────────────────
//
// The cast emitters stage through x0 and mask every widening/narrowing cast
// (`and x0, x0, #0xff` for U8, #0xffff for U16), even when the value already
// satisfies the mask because it came from an `ldrb`/`ldrh` (zero-extending
// loads), a narrower mask, or a small immediate. AArch64 has no need for the
// re-mask; GCC drops it (zext_chain/load_cmp compile the mask away entirely).
//
// Forward knowledge tracking, one pass per basic-block-shaped region: for
// every x-register we track a WIDTH bound w meaning value(x-reg) < 2^w
// (all bits at index >= w are zero). Producers: zero-extending loads
// (w=8/16), 32-bit writes (w=32), a previous mask (its width), small
// immediates, ubfx #0,#w, uxtb/uxth, xzr (w=0), and register moves (the
// bound transfers; a w-form move clamps to 32). Everything else that
// writes a register widens the bound to its form (32 for w-form writes,
// 64 = no information for x-form writes): precisely for the classified
// kinds, and CONSERVATIVELY (full reset to 64) for the unclassified
// Other/MemOther kinds -- matching the soundness stance of
// eliminate_redundant_sxtw above. Labels, branches, calls and returns are
// barriers (no cross-block knowledge).
//
// Fire condition: value(s) < 2^mask_width, i.e. bound(s) <= mask_width.
// Note the direction -- a 32-bit bound says NOTHING about bits 31:8, so a
// generic w-form write never fires an #0xff mask; a tight 8-bit bound from
// ldrb fires both #0xff and #0xffff masks.
//
// Rewrite: `and d, s, #mask` with knowledge(s) >= mask width becomes
// `mov d, s` — value-identical — and the existing move-chain/self-move
// passes clean the copy up. `and` does not read flags and the rewrite does
// not write any, so no flag state is disturbed.
//
// Example (zext_chain, per iteration):
//   ldrb w5, [x19, x1]     ldrb w5, [x19, x1]
//   and  w4, w5, #0xff  →  mov  w4, w5     (then propagated away)
//   mov  x0, x4            mov  x0, x5

fn zext_mask_bits(imm: &str) -> Option<u8> {
    match imm.trim() {
        "#0xff" => Some(8),
        "#0xffff" => Some(16),
        _ => None,
    }
}

/// Width bound contributed by a destination's REGISTER FORM: a w-form
/// write produces a value < 2^32 (bits 63:32 zeroed); an x-form write
/// carries no bound. Used as the base rule for classified writes.
const ZEXT_NO_INFO: u8 = 64;

fn form_zero_width(op: &str) -> u8 {
    if op.starts_with('w') {
        32
    } else {
        ZEXT_NO_INFO
    }
}

/// Destination register of an instruction whose first comma-operand is the
/// written register (all AArch64 ALU/move/load forms), or REG_NONE.
fn first_operand_reg(line: &str) -> u8 {
    let Some(rest) = line.trim().split_once(' ').map(|(_, r)| r) else {
        return REG_NONE;
    };
    let Some((d, _)) = rest.split_once(',') else {
        return REG_NONE;
    };
    parse_reg(d.trim())
}

/// Kill knowledge for a post-indexed writeback base (`..., [xN], #imm`).
fn kill_writeback_base(line: &str, zext: &mut [u8; 33]) {
    let t = line.trim();
    let Some(bracket) = t.find('[') else { return };
    let Some(close) = t[bracket..].find(']') else {
        return;
    };
    let inner = &t[bracket + 1..bracket + close];
    // Post-index (`[xN], #imm`) or pre-index (`[xN, #imm]!`) writeback both
    // redefine the base register.
    if let Some((_, after)) = t.split_once(']') {
        let after = after.trim_start();
        if after.starts_with('!') || after.starts_with('#') || after.starts_with(", #") {
            // Writeback base becomes base+imm: arbitrary 64-bit.
            if let Some((base, _)) = inner.split_once(',') {
                let r = parse_reg(base.trim());
                if r < 31 {
                    zext[r as usize] = ZEXT_NO_INFO;
                }
            } else if !inner.is_empty() {
                let r = parse_reg(inner.trim());
                if r < 31 {
                    zext[r as usize] = ZEXT_NO_INFO;
                }
            }
        }
    }
}

// ── Pass 3c: Sign test of a narrow sign extension ───────────────────────────
//
// `sxtb t, s; cmp t, #0` read only by a sign condition -- `lt`/`ge`, or
// `mi`/`pl` -- tests bit 7 of `s` (bit 15 for `sxth`): after `cmp t, #0`,
// N = t<31> = s<7> and V = 0 (ARM ARM, SUBS with a zero operand), so `lt` is
// s<7> = 1 and `ge` is s<7> = 0.  `tst s, #0x80` leaves s<7> = 0 in Z, so the
// condition becomes `ne`/`eq` and the extension goes: `(signed char)c < 0`,
// an ASCII fast path's test, in two instructions instead of three.  A `cset`
// of `lt` is the bit itself, `ubfx d, s, #7, #1`, and a `csetm` of it is
// `sbfx`, with no flags at all (Clang 23.1.5 spells `(signed char)x < 0` as
// that `ubfx`).
//
// Legality: the reader is the first line after the compare that touches
// NZCV, past at most eight flag-neutral lines of its block
// (`first_flag_access`: a select's constant operands are staged there), and
// the compare follows the extension in its block past lines that neither
// read `t` nor may write `t` or `s` (`narrow_sign_compare`); `t` is dead
// after the compare and NZCV after the reader, on every path (the global
// liveness: `tst` clears C where `cmp #0` set it, and Z/N differ too, so no
// later flag reader may exist); a function with an indirect branch keeps
// its code.  `s` is read where `t` was written, so `t == s` is fine.

/// NZCV as one bit of a `Liveness::build_with` model: a reader uses it, a
/// writer and a call define it (AAPCS64 does not preserve the flags across a
/// call), and a line the model does not know reads it.
fn flag_operands(line: &str, kind: LineKind) -> (u64, u64) {
    match kind {
        LineKind::Call => return (0, 1),
        LineKind::Ret => return (0, 0),
        _ => {}
    }
    let t = line.trim();
    let mnemonic = t.split_whitespace().next().unwrap_or("");
    let uses = u64::from(t.starts_with('#') || reads_flags_a64(mnemonic));
    let defs = u64::from(writes_flags_any_a64(mnemonic));
    (uses, defs)
}

/// A flag reader whose condition is a sign condition: whether it asks for
/// a negative value (`lt`/`mi`) or not (`ge`/`pl`), and the line's text
/// before and after the condition (`b.lt L`, `cset d, ge`, `csel d, a, b,
/// mi`, `cinc d, a, pl`...).
fn sign_condition_reader(line: &str) -> Option<(bool, String, String)> {
    let t = line.trim();
    let negative = |cc: &str| match cc {
        "lt" | "mi" => Some(true),
        "ge" | "pl" => Some(false),
        _ => None,
    };
    if let Some(rest) = t.strip_prefix("b.") {
        let (cc, target) = rest.split_once(' ')?;
        return Some((
            negative(cc)?,
            "    b.".into(),
            format!(" {}", target.trim()),
        ));
    }
    let (mnemonic, ops) = t.split_once(' ')?;
    if !matches!(
        mnemonic,
        "cset" | "csetm" | "csel" | "csinc" | "csinv" | "csneg" | "cinc" | "cinv" | "cneg"
    ) {
        return None;
    }
    let (head, cc) = ops.rsplit_once(',')?;
    Some((
        negative(cc.trim())?,
        format!("    {mnemonic} {}, ", head.trim()),
        String::new(),
    ))
}

/// The `cmp t, #0` of a narrow sign extension at line `at`: the next line
/// that names `t`, past at most eight lines of the same block that neither
/// read `t` nor may write `t` or `s` (a flag reader there reads older
/// flags, and a flag writer's result the compare replaces either way --
/// `br_lt(signed char x, ...)` stages its other arguments in between).  A
/// W-form extension zeroes bits 63:32, so only a W-form compare tests its
/// sign; an X-form one leaves bit 7 (bit 15) in bits 31 and 63 alike.
fn narrow_sign_compare(
    lines: &[String],
    kinds: &[LineKind],
    at: usize,
    n: usize,
    (t_reg, t_is_w): (u8, bool),
    s_reg: u8,
) -> Option<usize> {
    let (tbit, sbit) = (1u64 << t_reg, 1u64 << s_reg);
    let mut seen = 0;
    for b in at + 1..n {
        match kinds[b] {
            LineKind::Nop => continue,
            LineKind::Directive if inert_directive(&lines[b]) => continue,
            LineKind::Label
            | LineKind::Branch
            | LineKind::CondBranch
            | LineKind::CmpBranch
            | LineKind::Call
            | LineKind::Ret
            | LineKind::Directive => return None,
            _ => {}
        }
        let text = lines[b].trim();
        if let Some((creg, cimm)) = text.strip_prefix("cmp ").and_then(|o| o.split_once(','))
            && kinds[b] == LineKind::Compare
            && parse_reg(creg) == t_reg
        {
            let full_view = creg.trim().starts_with('x');
            return (matches!(cimm.trim(), "#0" | "wzr" | "xzr") && !(t_is_w && full_view))
                .then_some(b);
        }
        let (uses, _) = gp_operands(&lines[b], kinds[b], true);
        seen += 1;
        if seen > 8
            || text.starts_with('#')
            || uses & tbit != 0
            || may_write_gp(&lines[b]) & (tbit | sbit) != 0
        {
            return None;
        }
    }
    None
}

/// The first line after line `b` of its block that reads or writes NZCV,
/// past at most eight lines that do neither; `None` at a label, a transfer,
/// a call or a directive that may hide an instruction.
fn first_flag_access(lines: &[String], kinds: &[LineKind], b: usize, n: usize) -> Option<usize> {
    let mut seen = 0;
    for c in b + 1..n {
        match kinds[c] {
            LineKind::Nop => continue,
            LineKind::Directive if inert_directive(&lines[c]) => continue,
            LineKind::CondBranch => return Some(c),
            LineKind::Label
            | LineKind::Branch
            | LineKind::CmpBranch
            | LineKind::Call
            | LineKind::Ret
            | LineKind::Directive => return None,
            _ => {}
        }
        if flag_operands(&lines[c], kinds[c]) != (0, 0) {
            return Some(c);
        }
        seen += 1;
        if seen > 8 {
            return None;
        }
    }
    None
}

fn fold_narrow_sign_tests(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    per_function(lines, kinds, n, fold_narrow_sign_tests_in)
}

/// `fold_narrow_sign_tests` over one function's lines.
fn fold_narrow_sign_tests_in(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    let mut changed = false;
    // (GP liveness with every ABI read, NZCV liveness), built on the first
    // candidate and dropped by every rewrite.
    let mut live: Option<Option<(Vec<u64>, Liveness)>> = None;
    let mut i = 0;
    while i < n {
        let at = i;
        i += 1;
        let t = lines[at].trim();
        let (bit, ops) = if let Some(ops) = t.strip_prefix("sxtb ") {
            (7, ops)
        } else if let Some(ops) = t.strip_prefix("sxth ") {
            (15, ops)
        } else {
            continue;
        };
        let Some((dst, src)) = ops.split_once(',') else {
            continue;
        };
        let (dst, src) = (dst.trim(), src.trim());
        let (t_reg, s_reg) = (parse_reg(dst), parse_reg(src));
        if t_reg > 30 || s_reg > 30 || !src.starts_with('w') {
            continue;
        }
        let t_view = (t_reg, dst.starts_with('w'));
        let Some(b) = narrow_sign_compare(lines, kinds, at, n, t_view, s_reg) else {
            continue;
        };
        let Some(c) = first_flag_access(lines, kinds, b, n) else {
            continue;
        };
        let Some((negative, before_cc, after_cc)) = sign_condition_reader(&lines[c]) else {
            continue;
        };
        let built = live.get_or_insert_with(|| {
            let gp = abi_liveness(lines, kinds, n)?;
            let flags =
                Liveness::build_with(lines, kinds, 0, n, |k| flag_operands(&lines[k], kinds[k]))?;
            Some((gp, flags))
        });
        let Some((gp, flags)) = built.as_ref() else {
            return changed;
        };
        // After a conditional branch the flags must be dead on both edges.
        let t_dead = gp.get(b + 1).is_some_and(|set| set & (1u64 << t_reg) == 0);
        if !t_dead || flags.live_after(c, 0) != Some(false) {
            continue;
        }
        let reader = lines[c].trim().to_string();
        let cset = reader
            .split_once(' ')
            .map(|(m, o)| (m, o.split(',').next().unwrap_or("").trim()));
        let (new_b, new_c) = match cset {
            Some((m @ ("cset" | "csetm"), d)) if negative => {
                let extract = if m == "cset" { "ubfx" } else { "sbfx" };
                let view = if d.starts_with('x') { 'x' } else { 'w' };
                (
                    None,
                    format!("    {extract} {d}, {view}{s_reg}, #{bit}, #1"),
                )
            }
            _ => (
                Some(format!("    tst w{s_reg}, #{:#x}", 1u32 << bit)),
                format!(
                    "{before_cc}{}{after_cc}",
                    if negative { "ne" } else { "eq" }
                ),
            ),
        };
        kinds[at] = LineKind::Nop;
        match new_b {
            Some(tst) => {
                lines[b] = tst;
                kinds[b] = classify_line(&lines[b]);
            }
            None => kinds[b] = LineKind::Nop,
        }
        lines[c] = new_c;
        kinds[c] = classify_line(&lines[c]);
        live = None;
        changed = true;
        i = c + 1;
    }
    changed
}

// ── Pass 3d: Extension of a narrow load folded into the load ────────────────
//
// `ldrb wT, [M]; sxtb xD, wT` zero-extends a byte only to sign-extend it
// next: `ldrsb xD, [M]` reads the same byte with the extension built in
// (GCC and Clang load `(signed char)p[i]` that way).  Likewise `ldrh` then
// `sxth` is `ldrsh`, `ldr w` then `sxtw x` is `ldrsw x`, and the other way
// round `ldrsb`/`ldrsh` then `uxtb`/`uxth` (or `and #0xff`/`#0xffff`) is
// `ldrb`/`ldrh`, and `ldrsw x` then `mov w` is `ldr w`.  The unscaled
// `ldur*` forms map the same way; each pair accesses the same size, so every
// addressing form, offset scale and relocation class of the original is one
// of the new load.
//
// Legality: the extension is the load's next live line and reads T's W
// view, and T dies there unless it is D (`abi_liveness`, built once: a fold
// only removes a read, so the sets stay sound for later folds).  A literal
// load has no byte form, and a writeback form keeps its code when D is its
// base (`ldrsb x1, [x1], #1` is UNPREDICTABLE).

/// The load an extension `ext` of a `load_m` load of `t` (a register of
/// that load's width) folds into: the new mnemonic and destination.
fn load_with_extension(load_m: &str, t: &str, ext: &str) -> Option<(&'static str, String)> {
    let (em, ops) = ext.trim().split_once(' ')?;
    let ops: Vec<&str> = ops.split(',').map(str::trim).collect();
    let t_reg = parse_reg(t);
    let w_view = |op: &str| op.starts_with('w') && parse_reg(op) == t_reg;
    let any_view = |op: &str| parse_reg(op) == t_reg;
    let w_dest = |d: &str| d.starts_with('w').then(|| d.to_string());
    let new_m = match (load_m, em, ops.as_slice()) {
        ("ldrb", "sxtb", [d, s]) if w_view(s) => return Some(("ldrsb", d.to_string())),
        // An extension that repeats the load's own: `ldrsb w8, [M]; sxtb x7,
        // w8` is `ldrsb x7, [M]` (the byte sign-extended into D's view),
        // `ldrh w8; uxth w7, w8` is `ldrh w7`.
        ("ldrsb" | "ldursb", "sxtb", [d, s]) if w_view(s) => {
            return Some((load_with_static_name(load_m), d.to_string()));
        }
        ("ldrsh" | "ldursh", "sxth", [d, s]) if w_view(s) => {
            return Some((load_with_static_name(load_m), d.to_string()));
        }
        ("ldrsw" | "ldursw", "sxtw", [d, s]) if w_view(s) && d.starts_with('x') => {
            return Some((load_with_static_name(load_m), d.to_string()));
        }
        ("ldrb" | "ldurb", "uxtb", [d, s]) if w_view(s) => {
            (load_with_static_name(load_m), w_dest(d)?)
        }
        ("ldrb" | "ldurb", "and", [d, s, m]) if any_view(s) && is_imm(m, 0xff) => {
            (load_with_static_name(load_m), d.to_string())
        }
        ("ldrh" | "ldurh", "uxth", [d, s]) if w_view(s) => {
            (load_with_static_name(load_m), w_dest(d)?)
        }
        ("ldrh" | "ldurh", "and", [d, s, m]) if any_view(s) && is_imm(m, 0xffff) => {
            (load_with_static_name(load_m), d.to_string())
        }
        ("ldurb", "sxtb", [d, s]) if w_view(s) => return Some(("ldursb", d.to_string())),
        ("ldrh", "sxth", [d, s]) if w_view(s) => return Some(("ldrsh", d.to_string())),
        ("ldurh", "sxth", [d, s]) if w_view(s) => return Some(("ldursh", d.to_string())),
        ("ldr", "sxtw", [d, s]) if t.starts_with('w') && w_view(s) => {
            return Some(("ldrsw", d.to_string()));
        }
        ("ldur", "sxtw", [d, s]) if t.starts_with('w') && w_view(s) => {
            return Some(("ldursw", d.to_string()));
        }
        ("ldrsb" | "ldursb", "uxtb", [d, s]) if w_view(s) => {
            (if load_m == "ldrsb" { "ldrb" } else { "ldurb" }, w_dest(d)?)
        }
        ("ldrsb" | "ldursb", "and", [d, s, m]) if any_view(s) && is_imm(m, 0xff) => (
            if load_m == "ldrsb" { "ldrb" } else { "ldurb" },
            d.to_string(),
        ),
        ("ldrsh" | "ldursh", "uxth", [d, s]) if w_view(s) => {
            (if load_m == "ldrsh" { "ldrh" } else { "ldurh" }, w_dest(d)?)
        }
        ("ldrsh" | "ldursh", "and", [d, s, m]) if any_view(s) && is_imm(m, 0xffff) => (
            if load_m == "ldrsh" { "ldrh" } else { "ldurh" },
            d.to_string(),
        ),
        ("ldrsw" | "ldursw", "mov", [d, s]) if w_view(s) => {
            (if load_m == "ldrsw" { "ldr" } else { "ldur" }, w_dest(d)?)
        }
        _ => return None,
    };
    // A zero-extending load writes the W view and clears bits 63:32.
    let (m, d) = new_m;
    Some((m, format!("w{}", parse_reg(&d))))
}

/// The `'static` spelling of one of the narrow load mnemonics Pass 3d
/// rewrites (the extension then folds into the same load).
fn load_with_static_name(load_m: &str) -> &'static str {
    match load_m {
        "ldrsb" => "ldrsb",
        "ldursb" => "ldursb",
        "ldrsh" => "ldrsh",
        "ldursh" => "ldursh",
        "ldrsw" => "ldrsw",
        "ldursw" => "ldursw",
        "ldrb" => "ldrb",
        "ldurb" => "ldurb",
        "ldrh" => "ldrh",
        _ => "ldurh",
    }
}

/// Whether operand `op` is the immediate `value` (`#255`, `#0xff`).
fn is_imm(op: &str, value: u64) -> bool {
    op.strip_prefix('#').is_some_and(|v| {
        v.strip_prefix("0x")
            .map_or_else(|| v.parse().ok(), |hex| u64::from_str_radix(hex, 16).ok())
            == Some(value)
    })
}

fn fold_extensions_into_loads(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    const LOADS: &[&str] = &[
        "ldrb", "ldurb", "ldrh", "ldurh", "ldr", "ldur", "ldrsb", "ldursb", "ldrsh", "ldursh",
        "ldrsw", "ldursw",
    ];
    let mut live: Option<Option<Vec<u64>>> = None;
    let mut changed = false;
    for i in 0..n {
        let Some((m, ops)) = lines[i].trim().split_once(' ') else {
            continue;
        };
        if !LOADS.contains(&m) || kinds[i] == LineKind::Nop {
            continue;
        }
        let Some((t, mem)) = ops.split_once(',') else {
            continue;
        };
        let (t, mem) = (t.trim(), mem.trim());
        let t_reg = parse_reg(t);
        if t_reg > 30 || !mem.starts_with('[') {
            continue;
        }
        let Some(e) = next_live(kinds, i + 1, n) else {
            continue;
        };
        let Some((new_m, d)) = load_with_extension(m, t, &lines[e]) else {
            continue;
        };
        let d_reg = parse_reg(&d);
        if d_reg > 30 {
            continue;
        }
        let writeback = mem.ends_with('!') || !mem.ends_with(']');
        let base = parse_reg(mem[1..].split([',', ']']).next().unwrap_or(""));
        if writeback && base == d_reg {
            continue;
        }
        if d_reg != t_reg {
            let Some(set) = live
                .get_or_insert_with(|| abi_liveness(lines, kinds, n))
                .as_ref()
            else {
                return changed;
            };
            if set.get(e + 1).is_none_or(|set| set & (1u64 << t_reg) != 0) {
                continue;
            }
        }
        lines[i] = format!("    {new_m} {d}, {mem}");
        kinds[i] = classify_line(&lines[i]);
        kinds[e] = LineKind::Nop;
        changed = true;
    }
    changed
}

// ── Pass 3e: Sign bit of a full register ────────────────────────────────────
//
// `cmp x, #0` read only by `cset d, lt` is the sign bit of `x` moved to bit
// 0: `lsr d, x, #31` (#63 for an X compare) -- after a compare with zero
// N = x<31> (x<63>) and V = 0, so `lt`, like `mi`, is that bit.  `csetm d,
// lt` is the bit broadcast, `asr d, x, #31` (`sbfx d, x, #31, #1` into an X
// register from a W compare), and `cinc d, s, lt` adds the bit, `add d, s,
// x, lsr #31`.  One instruction instead of two, and no flags: Clang 23.1.5
// spells `x < 0`, `-(x < 0)` and `c + (x < 0)` this way under every tuning
// tried (generic, neoverse-n1, neoverse-v2, cortex-a55, apple-m1).  The
// emitter's `-(x < 0)` is `cset d, lt; neg d, d`, which is `csetm d, lt` in
// the negation's view (0 - 1 is all ones in either width), and a sign bit
// already shifted down and negated in place, `lsr d, x, #31; neg d, d`, is
// the same broadcast.  A `ge`
// reader has no one-instruction form (`mvn` first) and keeps its pair.  The
// pass runs once, after the cleanup rounds: a narrow sign test is Pass 3c's
// (`ubfx d, s, #7, #1` also drops the extension), `cset; add` has become
// `cinc`, and a W-copied parameter is read where it arrives.
//
// Legality: the reader is the compare's first flag access in its block
// (`first_flag_access`), and no line between may write `x`, which the
// reader now reads; NZCV is dead after the reader on every path (the global
// flag liveness); a view the shift cannot produce -- a W `csetm` or `cinc`
// of an X compare, an X `cinc` of a W one, a zero register -- keeps the
// pair.

/// The one-instruction form of the sign-test reader `reader` of `cmp x, #0`
/// (`x` register number `x`, an X compare when `wide`), if it has one.
fn sign_bit_reader(reader: &str, x: u8, wide: bool) -> Option<String> {
    let (m, ops) = reader.trim().split_once(' ')?;
    sign_bit_form(m, ops, x, wide)
}

/// `cset d, lt` (or `mi`) negated in place by `neg`: the `csetm` in the
/// negation's view, as a reader `sign_bit_form` takes.
fn negated_cset(reader: &str, negation: &str) -> Option<String> {
    let (d, cc) = reader.trim().strip_prefix("cset ")?.split_once(',')?;
    let (e, f) = negation.trim().strip_prefix("neg ")?.split_once(',')?;
    let (d, e) = (parse_reg(d), e.trim());
    (matches!(cc.trim(), "lt" | "mi") && d <= 30 && parse_reg(e) == d && parse_reg(f) == d)
        .then(|| format!("{e}, {}", cc.trim()))
}

/// `sign_bit_reader` of the reader mnemonic `m` with operands `ops`.
fn sign_bit_form(m: &str, ops: &str, x: u8, wide: bool) -> Option<String> {
    let ops: Vec<&str> = ops.split(',').map(str::trim).collect();
    let gp = |r: &str| parse_reg(r) <= 30;
    let (v, top) = if wide { ('x', 63) } else { ('w', 31) };
    Some(match (m, ops.as_slice()) {
        ("cset", [d, "lt" | "mi"]) if gp(d) => {
            format!("    lsr {v}{}, {v}{x}, #{top}", parse_reg(d))
        }
        ("csetm", [d, "lt" | "mi"]) if gp(d) => match (wide, d.starts_with('x')) {
            (false, false) => format!("    asr {d}, w{x}, #31"),
            (false, true) => format!("    sbfx {d}, x{x}, #31, #1"),
            (true, true) => format!("    asr {d}, x{x}, #63"),
            (true, false) => return None,
        },
        ("cinc", [d, a, "lt" | "mi"]) if gp(d) && gp(a) && d.starts_with(v) && a.starts_with(v) => {
            format!("    add {d}, {a}, {v}{x}, lsr #{top}")
        }
        _ => return None,
    })
}

/// A sign bit moved to bit 0 and negated in place, `lsr d, x, #31` (`#63`)
/// or `ubfx d, s, #k, #1` then `neg d, d`: the bit broadcast, `asr` or
/// `sbfx`, in the negation's view (Pass 3c's `ubfx` of a narrow sign test
/// reaches here when the emitter negates it for `-(x < 0)`).
fn negated_sign_shift(shift: &str, negation: &str) -> Option<String> {
    let (m, ops) = shift.trim().split_once(' ')?;
    let ops: Vec<&str> = ops.split(',').map(str::trim).collect();
    let (e, f) = negation.trim().strip_prefix("neg ")?.split_once(',')?;
    let e = e.trim();
    let (d, x) = match ops.as_slice() {
        [d, x, _] | [d, x, _, _] => (*d, *x),
        _ => return None,
    };
    let (dn, xn) = (parse_reg(d), parse_reg(x));
    if dn > 30 || xn > 30 || parse_reg(e) != dn || parse_reg(f) != dn {
        return None;
    }
    let wide_neg = e.starts_with('x');
    Some(match (m, ops.as_slice()) {
        ("lsr", [_, _, top]) if d.starts_with('w') == x.starts_with('w') => {
            match (*top, x.starts_with('x'), wide_neg) {
                ("#31", false, false) => format!("    asr {e}, w{xn}, #31"),
                ("#31", false, true) => format!("    sbfx {e}, x{xn}, #31, #1"),
                ("#63", true, true) => format!("    asr {e}, x{xn}, #63"),
                _ => return None,
            }
        }
        ("ubfx", [_, _, lsb, "#1"]) => {
            let k: u32 = lsb.strip_prefix('#')?.parse().ok()?;
            if k > 63 || (!wide_neg && k > 31) {
                return None;
            }
            let v = if wide_neg { 'x' } else { 'w' };
            format!("    sbfx {e}, {v}{xn}, #{k}, #1")
        }
        _ => return None,
    })
}

/// Pass 3e over one function's lines.
fn fold_sign_bit_tests(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    let mut changed = false;
    // NZCV liveness, built on the first candidate and dropped by a rewrite.
    let mut flags: Option<Option<Liveness>> = None;
    for b in 0..n {
        if kinds[b] == LineKind::Nop {
            continue;
        }
        if let Some(k) = next_live(kinds, b + 1, n)
            && let Some(new) = negated_sign_shift(&lines[b], &lines[k])
        {
            lines[b] = new;
            kinds[b] = classify_line(&lines[b]);
            kinds[k] = LineKind::Nop;
            changed = true;
            continue;
        }
        if kinds[b] != LineKind::Compare {
            continue;
        }
        let Some((x, zero)) = lines[b]
            .trim()
            .strip_prefix("cmp ")
            .and_then(|o| o.split_once(','))
        else {
            continue;
        };
        let (x_reg, wide) = (parse_reg(x), x.trim().starts_with('x'));
        if x_reg > 30 || !matches!(zero.trim(), "#0" | "wzr" | "xzr") {
            continue;
        }
        let Some(c) = first_flag_access(lines, kinds, b, n) else {
            continue;
        };
        // A `cset` negated in place on the next line reads as its `csetm`,
        // where the shift can produce that view.
        let negation = next_live(kinds, c + 1, n).and_then(|k| {
            let ops = negated_cset(&lines[c], &lines[k])?;
            Some((k, sign_bit_form("csetm", &ops, x_reg, wide)?))
        });
        let (new, negation) = match negation {
            Some((k, new)) => (Some(new), Some(k)),
            None => (sign_bit_reader(&lines[c], x_reg, wide), None),
        };
        let Some(new) = new else {
            continue;
        };
        if (b + 1..c)
            .any(|k| kinds[k] != LineKind::Nop && may_write_gp(&lines[k]) & (1u64 << x_reg) != 0)
        {
            continue;
        }
        let built = flags.get_or_insert_with(|| {
            Liveness::build_with(lines, kinds, 0, n, |k| flag_operands(&lines[k], kinds[k]))
        });
        let Some(live) = built.as_ref() else {
            return changed;
        };
        if live.live_after(c, 0) != Some(false) {
            continue;
        }
        kinds[b] = LineKind::Nop;
        lines[c] = new;
        kinds[c] = classify_line(&lines[c]);
        if let Some(k) = negation {
            kinds[k] = LineKind::Nop;
        }
        flags = None;
        changed = true;
    }
    changed
}

fn eliminate_redundant_zext_and(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    if std::env::var("CCC_NO_ZEXT_MASK_FOLD").is_ok() {
        return false;
    }
    let mut zext = [ZEXT_NO_INFO; 33];
    zext[32] = 0; // xzr/wzr is all-zero and unwritable
    let mut changed = false;
    for i in 0..n {
        match kinds[i] {
            LineKind::Label
            | LineKind::Branch
            | LineKind::CondBranch
            | LineKind::CmpBranch
            | LineKind::Call
            | LineKind::Ret => {
                zext = [ZEXT_NO_INFO; 33];
                zext[32] = 0;
                continue;
            }
            LineKind::Directive | LineKind::Nop => continue,
            _ => {}
        }
        let t = lines[i].trim();
        let Some(sp) = t.find(' ') else { continue };
        let mnemonic = &t[..sp];
        let rest = &t[sp + 1..];
        match mnemonic {
            // Zero-extending loads: bits above the access size are zero.
            "ldrb" | "ldurb" | "ldarb" | "ldaprb" | "ldtrb" | "ldrab" => {
                if let Some((d, _)) = rest.split_once(',') {
                    let dst = parse_reg(d.trim());
                    if dst < 32 {
                        zext[dst as usize] = 8;
                    }
                }
                kill_writeback_base(t, &mut zext);
            }
            "ldrh" | "ldurh" | "ldarh" | "ldaprh" | "ldtrh" => {
                if let Some((d, _)) = rest.split_once(',') {
                    let dst = parse_reg(d.trim());
                    if dst < 32 {
                        zext[dst as usize] = 16;
                    }
                }
                kill_writeback_base(t, &mut zext);
            }
            // Masks produce exactly their own width of known zeros. NOTE:
            // `ands` also SETS FLAGS — its value knowledge is tracked, but
            // it is never rewritten (a `mov` replacement would drop the
            // flag definitions).
            "and" | "ands" => {
                let is_ands = mnemonic == "ands";
                let mut ops = rest.split(',');
                let dst = ops.next().map(|o| parse_reg(o.trim())).unwrap_or(REG_NONE);
                let src = ops.next().map(|o| parse_reg(o.trim())).unwrap_or(REG_NONE);
                let third = ops.next();
                // Capture the source bound BEFORE writing the destination:
                // for the in-place form `and x0, x0, #mask` (dst == src) the
                // destination update below would otherwise overwrite the
                // very bound the redundancy check reads — the mask would
                // then validate itself (e.g. an #0xffff truncation after
                // `sxth` saw its own 16-bit result instead of the 64-bit
                // sign-extended input and deleted itself — cast_chain_fold,
                // sqlite_yy_shift miscompiles).
                let src_bound = if src < 32 {
                    zext[src as usize]
                } else {
                    ZEXT_NO_INFO
                };
                if dst < 32 {
                    let w = third.and_then(zext_mask_bits).unwrap_or_else(|| {
                        let dform = rest.split(',').next().unwrap_or("").trim();
                        form_zero_width(dform)
                    });
                    zext[dst as usize] = w;
                }
                // A plain-AND mask whose source is already wider-known is
                // redundant: value-identical `mov`, flags untouched (`and`
                // reads no flags and writes none).
                if !is_ands {
                    if let Some(bits) = third.and_then(zext_mask_bits) {
                        if src < 32 && src_bound <= bits {
                            let dform = rest.split(',').next().unwrap_or("").trim();
                            let sform = rest.split(',').nth(1).unwrap_or("").trim().to_string();
                            let is32 = dform.starts_with('w');
                            let new = format!("    mov {}, {}", dform, sform);
                            kinds[i] = LineKind::Move {
                                dst,
                                src,
                                is_32bit: is32,
                            };
                            lines[i] = new;
                            changed = true;
                        }
                    }
                }
            }
            // ubfx wD, ..., #0, #w yields w known-zero bits when lsb == 0.
            "ubfx" => {
                // Operands: dst, src, #lsb, #width.
                let mut ops = rest.split(',');
                let dst = ops.next().map(|o| parse_reg(o.trim())).unwrap_or(REG_NONE);
                let lsb: Option<u32> = ops
                    .nth(2)
                    .and_then(|o| o.trim().strip_prefix('#'))
                    .and_then(|o| o.trim().parse().ok());
                let width: Option<u32> = ops
                    .next()
                    .and_then(|o| o.trim().strip_prefix('#'))
                    .and_then(|o| o.trim().parse().ok());
                if dst < 32 {
                    zext[dst as usize] = if lsb == Some(0) {
                        width.map(|w| w.clamp(0, 63) as u8).unwrap_or(0)
                    } else {
                        form_zero_width(rest.split(',').next().unwrap_or("").trim())
                    };
                }
            }
            // `uxtb`/`uxth` of a value already below 2^8 / 2^16 is that
            // value: a W move (bits 63:32 are zero either way) that copy
            // propagation retires -- the byte compare `ldrb w8, [x0, x6];
            // uxtb w1, w8; cmp w1, #32` needs no extension.
            "uxtb" | "uxth" => {
                let bits: u8 = if mnemonic == "uxtb" { 8 } else { 16 };
                let mut ops = rest.split(',').map(str::trim);
                let dst = ops.next().map_or(REG_NONE, parse_reg);
                let src = ops.next().map_or(REG_NONE, parse_reg);
                if dst < 32 && src < 33 && ops.next().is_none() && zext[src as usize] <= bits {
                    if dst == src {
                        kinds[i] = LineKind::Nop;
                    } else {
                        lines[i] = format!("    mov {}, {}", wreg_name(dst), wreg_name(src));
                        kinds[i] = LineKind::Move {
                            dst,
                            src,
                            is_32bit: true,
                        };
                    }
                    changed = true;
                }
                if dst < 32 {
                    zext[dst as usize] = bits;
                }
            }
            // adrp: page-aligned (bits 11:0 zero) is an ALIGNMENT fact,
            // not a width bound -- value(adrp) is generally >= 2^12. No
            // width information here; the x-form base rule applies.
            "adrp" => {}
            "mov" | "movz" => {
                let mut ops = rest.split(',');
                let dform = ops.next().unwrap_or("").trim().to_string();
                let srcop = ops.next().unwrap_or("").trim().to_string();
                let dst = parse_reg(&dform);
                // `movz xD, #imm, lsl #n` shifts — the immediate's width no
                // longer bounds the register's zero bits (e.g. lsl #48 puts
                // non-zero bits high). The register IS written, so the old
                // bound must not survive: fall back to the form rule.
                let shifted = rest.contains(", lsl") || rest.contains(", lsl ");
                if dst < 32 && shifted {
                    zext[dst as usize] = form_zero_width(&dform);
                }
                if dst < 32 && !shifted {
                    if let Some(immv) = srcop.strip_prefix('#') {
                        // mov/movz with a non-negative immediate: the value's
                        // known zero width is the immediate's significant
                        // width rounded up to 8/16/32.
                        if let Ok(v) = u64::from_str_radix(
                            immv.trim_start_matches("0x"),
                            if immv.starts_with("0x") { 16 } else { 10 },
                        ) {
                            zext[dst as usize] = if v <= 0xff {
                                8
                            } else if v <= 0xffff {
                                16
                            } else {
                                32
                            };
                        } else {
                            zext[dst as usize] = form_zero_width(&dform);
                        }
                    } else {
                        let src = parse_reg(&srcop);
                        if src < 32 {
                            // Copy: the written value keeps the source's
                            // width bound; a w-form write additionally
                            // zeroes bits 63:32, clamping the bound at 32.
                            zext[dst as usize] = if dform.starts_with('w') {
                                zext[src as usize].min(32)
                            } else {
                                zext[src as usize]
                            };
                        } else {
                            zext[dst as usize] = form_zero_width(&dform);
                        }
                    }
                }
            }
            // Everything else with a classified single destination: the form
            // of the destination fixes the base knowledge.
            _ => match kinds[i] {
                LineKind::Alu => {
                    let dst = first_operand_reg(t);
                    if dst < 32 {
                        let dform = t
                            .split_once(' ')
                            .and_then(|(_, r)| r.split(',').next())
                            .unwrap_or("")
                            .trim();
                        zext[dst as usize] = form_zero_width(dform);
                    }
                }
                // Move-family mnemonics movn/movk reach here: movn writes a
                // complemented immediate (unknown zeros — form rule), movk
                // patches mid-bits (form rule). Both are captured by the
                // destination-form base rule below.
                LineKind::Move { dst, src, is_32bit } => {
                    if dst < 32 {
                        // Reached only for forms the mov/movz mnemonic arm
                        // does not cover (movn/movk); transfer conservatively.
                        let _ = src;
                        zext[dst as usize] = if is_32bit { 32 } else { ZEXT_NO_INFO };
                    }
                }
                LineKind::MoveImm { dst } | LineKind::MoveWide { dst } => {
                    if dst < 32 {
                        let dform = t
                            .split_once(' ')
                            .and_then(|(_, r)| r.split(',').next())
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        zext[dst as usize] = form_zero_width(&dform);
                    }
                }
                LineKind::LoadSp { reg, is_word, .. } => {
                    if reg < 32 {
                        // w-form: value < 2^32; x-form: arbitrary 64-bit.
                        zext[reg as usize] = if is_word { 32 } else { ZEXT_NO_INFO };
                    }
                }
                LineKind::LoadswSp { reg, .. } => {
                    if reg < 32 {
                        // ldrsw sign-extends: bits 63:32 may be all ones.
                        zext[reg as usize] = ZEXT_NO_INFO;
                    }
                }
                LineKind::LoadPairSp => {
                    // ldp wA, wB / ldp xA, xB — both destinations.
                    let mut ops = rest.split(',');
                    if let Some(a) = ops.next() {
                        let r = parse_reg(a.trim());
                        if r < 32 {
                            zext[r as usize] = form_zero_width(a.trim());
                        }
                    }
                    if let Some(b) = ops.next() {
                        let r = parse_reg(b.trim());
                        if r < 32 {
                            zext[r as usize] = form_zero_width(b.trim());
                        }
                    }
                }
                // cmp/cmn write no GP registers; stores write none (sp-based
                // forms carry no writeback in this backend); sxtw/ldrsb
                // produce sign-extended values (base form rule below).
                LineKind::Compare | LineKind::StoreSp { .. } | LineKind::StorePairSp => {}
                LineKind::Sxtw { dst, .. } => {
                    if dst < 32 {
                        // Sign-extended: bits 63:32 copy bit 31 (may be set).
                        zext[dst as usize] = ZEXT_NO_INFO;
                    }
                }
                LineKind::LoadsbReg => {
                    let d = first_operand_reg(t);
                    if d < 32 {
                        // ldrsb sign-extends: no width bound.
                        zext[d as usize] = ZEXT_NO_INFO;
                    }
                }
                // Unknown shape: reset everything (conservative).
                _ => {
                    zext = [ZEXT_NO_INFO; 33];
                    zext[32] = 0;
                }
            },
        }
    }
    changed
}

// ── AND + CMP #0 fusion (AArch64 TST) ────────────────────────────────────────
//
// `and wA, wB, C` immediately followed by `cmp wA, #0` and an N/Z/V-based
// flag consumer burns an instruction: ANDS computes the same value, writes
// the same destination register, and sets N/Z/V from the identical result.
// Fuse to `ands wA, wB, C` and delete the compare:
//
//   and  w5, w19, w20        ands w5, w19, w20
//   cmp  w5, #0          →   cset x0, ne
//   cset x0, ne
//
// Exactness (ARM ARM): for `cmp x, #0` N = bit31(x), Z = (x == 0), C = 1,
// V = 0. For `ands` N and Z are identical (same value); V = 0 always
// (logical ops). C differs (shifter carry), so C-consuming conditions
// (hs/lo/cs/cc/hi/ls) are excluded. Allowed set uses only N/Z/V:
// eq/ne/mi/pl/ge/lt/gt/le/vs/vc (for ge/lt/gt/le note V is 0 on BOTH sides,
// so N-vs-V relations are identical).
//
// The ANDS keeps writing wA, so no liveness is required; the immediate form
// shares AND's encoder, so any valid `and #imm` is a valid `ands #imm`.

fn nzv_condition(cc: &str) -> bool {
    matches!(
        cc,
        "eq" | "ne" | "mi" | "pl" | "ge" | "lt" | "gt" | "le" | "vs" | "vc"
    )
}

/// First line at or after `from` (below `n`) that is not deleted. Deleted
/// lines -- earlier passes' and the hidden `-g` rows -- emit nothing, so an
/// adjacency pattern must step over them, or `-g` alone would block it.
fn next_live(kinds: &[LineKind], from: usize, n: usize) -> Option<usize> {
    (from..n).find(|&k| kinds[k] != LineKind::Nop)
}

fn fuse_and_cmp_zero(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    if std::env::var("CCC_NO_AND_TST_FUSION").is_ok() {
        return false;
    }
    let mut changed = false;
    for i in 0..n {
        if kinds[i] != LineKind::Alu {
            continue;
        }
        let t = lines[i].trim();
        if !t.starts_with("and ") {
            continue;
        }
        let mut ops = t[4..].splitn(3, ',');
        let dform = ops.next().unwrap_or("").trim().to_string();
        let sform = ops.next().unwrap_or("").trim().to_string();
        // Tail kept VERBATIM (may contain shifted-register operands such as
        // `x2, lsl #3` — ands accepts the identical operand encoding).
        let cform = ops.next().unwrap_or("").trim().to_string();
        let dst = parse_reg(&dform);
        if dst == REG_NONE || dst >= 32 {
            continue;
        }
        // Next live line: cmp <same reg>, #0 (or xzr/wzr)
        let Some(j) = next_live(kinds, i + 1, n) else {
            continue;
        };
        let Some(k) = next_live(kinds, j + 1, n) else {
            continue;
        };
        let t1 = lines[j].trim();
        if kinds[j] != LineKind::Compare || !t1.starts_with("cmp ") {
            continue;
        }
        let mut cops = t1[4..].split(',');
        let creg = cops.next().unwrap_or("").trim();
        let cimm = cops.next().unwrap_or("").trim();
        if creg != dform || !(cimm == "#0" || cimm == "xzr" || cimm == "wzr") {
            continue;
        }
        // The live line after it: an N/Z/V-only flag consumer.
        let t2 = lines[k].trim();
        let cc_ok = if let Some(rest) = t2.strip_prefix("b.") {
            rest.split_once(' ')
                .map(|(cc, _)| nzv_condition(cc))
                .unwrap_or(false)
        } else if t2.starts_with("cset ") || t2.starts_with("csetm ") {
            t2.split_once(' ')
                .and_then(|(_, tail)| tail.split(',').nth(1))
                .map(|cc| nzv_condition(cc.trim()))
                .unwrap_or(false)
        } else {
            false
        };
        if !cc_ok {
            continue;
        }
        lines[i] = format!("    ands {}, {}, {}", dform, sform, cform);
        kinds[i] = LineKind::Alu;
        lines[j] = String::new();
        kinds[j] = LineKind::Nop;
        changed = true;
    }
    changed
}

// ── Sign-mask absolute value as compare + conditional negate ─────────────────
//
// `sign_magnitude` lowers `x < 0 ? -x : x` (and abs/labs/llabs, which the
// frontend expands to that select) to the branch-free identity
// `(x ^ (x >> 31)) - (x >> 31)`, emitted here as
//     asr  wS, wX, #31          ; S = x < 0 ? -1 : 0
//     eor  wT, wX', wS          ; T = x ^ S   (operands in either order)
//     sub  wR, wT, wS           ; R = T - S = |x|
// GCC 16.2 and Clang 23.1.4 emit the conditional negate instead:
//     cmp  wX', #0
//     cneg wR, wX', lt          ; GCC spells it `csneg wR, wX', wX', ge`
// Two instructions instead of three, and a two-step dependency chain instead
// of three.  The values agree for every x: `cmp x, #0` sets N to the sign
// and clears V (subtracting zero cannot overflow), so `lt` is exactly
// `x < 0`; the minimum negates to itself, as the identity's wrap-around
// does.  The 64-bit form (`asr xS, xX, #63`) is the same with x registers.
//
// `X'` is `X` itself or a register the same straight-line run copied from or
// to `X` (`mov x19, x0; asr x4, x0, #63; eor x5, x19, x4`: the allocator's
// parameter home beside the incoming register); either holds x at both
// rewritten lines.  When the result is then copied out (`mov xD, xR`, R dead
// after the copy), the conditional negate writes D directly.
//
// Legality: the three lines are consecutive live instructions of one width;
// S differs from X and X'; S, and T unless it is R, are dead after the
// window; and the flags are dead after it -- the rewrite defines NZCV where
// the identity left it alone.  Both deadness scans run forward in the block
// and fail closed at labels, branches and unmodelled instructions; a `ret`
// reads the return and callee-saved registers but no flag, and a call
// clobbers NZCV (AAPCS64 does not preserve it).  The new `cneg` keeps the
// `Other` kind `classify_line` gives it, so no later pass mistakes it for a
// flag-blind ALU line.
fn reads_flags_a64(mnemonic: &str) -> bool {
    const READERS: &[&str] = &[
        "csel", "csinc", "csinv", "csneg", "cset", "csetm", "cinc", "cinv", "cneg", "ccmp", "ccmn",
        "adc", "adcs", "sbc", "sbcs", "ngc", "ngcs", "fcsel", "fccmp", "fccmpe", "mrs",
    ];
    mnemonic.starts_with("b.") || mnemonic.starts_with("bc.") || READERS.contains(&mnemonic)
}

fn writes_flags_a64(mnemonic: &str) -> bool {
    matches!(
        mnemonic,
        "cmp" | "cmn" | "tst" | "adds" | "subs" | "ands" | "bics" | "negs" | "fcmp" | "fcmpe"
    )
}

/// A directive the deadness scans may step over: unwind and alignment rows
/// emit no instruction.  Anything else in the text section (`.inst`, data
/// words) may encode an instruction the scans cannot see, so it stops them.
fn inert_directive(line: &str) -> bool {
    let t = line.trim();
    t.starts_with(".cfi_") || t.starts_with(".loc") || t.starts_with(".p2align")
}

/// Whether NZCV is dead after line `from - 1`: the forward scan meets a flag
/// writer, a call or a `ret` before any reader, label or branch.
fn flags_dead_from(lines: &[String], kinds: &[LineKind], from: usize, n: usize) -> bool {
    for k in from..n {
        match kinds[k] {
            LineKind::Nop => continue,
            LineKind::Directive if inert_directive(&lines[k]) => continue,
            LineKind::Directive => return false,
            LineKind::Ret | LineKind::Call => return true,
            LineKind::Label | LineKind::Branch | LineKind::CondBranch | LineKind::CmpBranch => {
                return false;
            }
            _ => {}
        }
        let t = lines[k].trim();
        let mnemonic = t.split_whitespace().next().unwrap_or("");
        if t.starts_with('#') || reads_flags_a64(mnemonic) {
            return false;
        }
        if writes_flags_a64(mnemonic) {
            return true;
        }
    }
    false
}

/// Whether general register `reg` is dead after line `from - 1`: the forward
/// scan meets a definition of it before any read, label or branch, or
/// reaches a `ret` that does not read it.  A `ret` reads the AAPCS64 result
/// registers x0/x1 (a composite above 16 bytes returns through memory),
/// hands x19-x28 back to the caller, and needs x29/x30.  A call (and a
/// supervisor call) reads the argument registers x0-x8 without naming them
/// -- `classify_implicit_operands_a64` reports a `bl` as touching only x30
/// -- and a call destroys the other caller-saved registers x9-x17 unread.
/// A line the classifier does not model counts every register it names,
/// and every implicit operand `classify_implicit_operands_a64` knows, as
/// read, and defines nothing -- so it can only keep the register live.
fn gp_dead_from(lines: &[String], kinds: &[LineKind], from: usize, n: usize, reg: u8) -> bool {
    let bit = 1u64 << reg;
    for k in from..n {
        match kinds[k] {
            LineKind::Nop => continue,
            LineKind::Directive if inert_directive(&lines[k]) => continue,
            LineKind::Ret => return !matches!(reg, 0 | 1 | 19..=30),
            LineKind::Directive
            | LineKind::Label
            | LineKind::Branch
            | LineKind::CondBranch
            | LineKind::CmpBranch => return false,
            // The callee reads its arguments and clobbers the rest of
            // x0-x18 unread; x19 and up survive the call.
            LineKind::Call if a64_call_reads(&lines[k]) & bit != 0 => return false,
            LineKind::Call if reg <= 18 => return true,
            _ if A64_ARG_GP & bit != 0 && a64_traps_to_handler(lines[k].trim()) => return false,
            _ => {}
        }
        let (uses, defs) = gp_operands(&lines[k], kinds[k], false);
        if uses & bit != 0 {
            return false;
        }
        if defs & bit != 0 {
            return true;
        }
    }
    false
}

/// `op d, a, b` split into its three operand texts.
fn three_operands<'a>(line: &'a str, op: &str) -> Option<(&'a str, &'a str, &'a str)> {
    let rest = line.trim().strip_prefix(op)?.strip_prefix(' ')?;
    let mut parts = rest.split(',').map(str::trim);
    let (d, a, b) = (parts.next()?, parts.next()?, parts.next()?);
    parts.next().is_none().then_some((d, a, b))
}

/// The register id of a plain `wN` (32-bit) or `xN` (64-bit) operand of the
/// requested width, never sp/xzr.
fn plain_reg_of_width(op: &str, wide: bool) -> Option<u8> {
    let prefix = if wide { 'x' } else { 'w' };
    let n: u8 = op.strip_prefix(prefix)?.parse().ok()?;
    (n <= 30).then_some(n)
}

/// Whether `a` and `b` hold the same value at line `at`: the same register,
/// or one copied from the other by an earlier 64-bit `mov` of the same
/// straight-line run with neither written since.
fn same_value_at(lines: &[String], kinds: &[LineKind], at: usize, a: u8, b: u8) -> bool {
    if a == b {
        return true;
    }
    let mask = (1u64 << a) | (1u64 << b);
    for k in (0..at).rev() {
        match kinds[k] {
            LineKind::Nop => continue,
            LineKind::Directive if inert_directive(&lines[k]) => continue,
            LineKind::Move {
                dst,
                src,
                is_32bit: false,
            } if (dst == a && src == b) || (dst == b && src == a) => return true,
            LineKind::Directive
            | LineKind::Label
            | LineKind::Branch
            | LineKind::CondBranch
            | LineKind::CmpBranch
            | LineKind::Call
            | LineKind::Ret
            | LineKind::Other
            | LineKind::MemOther => return false,
            _ => {}
        }
        if gp_operands(&lines[k], kinds[k], false).1 & mask != 0 {
            return false;
        }
    }
    false
}

fn fold_sign_mask_abs_to_cneg(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    let mut changed = false;
    for i in 0..n {
        if kinds[i] != LineKind::Alu {
            continue;
        }
        let Some((s_op, x_op, amount)) = three_operands(&lines[i], "asr") else {
            continue;
        };
        let wide = match amount {
            "#31" => false,
            "#63" => true,
            _ => continue,
        };
        let (Some(s), Some(x)) = (
            plain_reg_of_width(s_op, wide),
            plain_reg_of_width(x_op, wide),
        ) else {
            continue;
        };
        if s == x {
            continue;
        }
        let Some(j) = next_live(kinds, i + 1, n) else {
            continue;
        };
        let Some(k) = next_live(kinds, j + 1, n) else {
            continue;
        };
        if kinds[j] != LineKind::Alu || kinds[k] != LineKind::Alu {
            continue;
        }
        let Some((t_op, e1, e2)) = three_operands(&lines[j], "eor") else {
            continue;
        };
        let reg = |op: &str| plain_reg_of_width(op, wide);
        let (Some(t), Some(e1), Some(e2)) = (reg(t_op), reg(e1), reg(e2)) else {
            continue;
        };
        let source = if e2 == s && e1 != s {
            e1
        } else if e1 == s && e2 != s {
            e2
        } else {
            continue;
        };
        if t == s || !same_value_at(lines, kinds, i, x, source) {
            continue;
        }
        let Some((r_op, m_op, s2_op)) = three_operands(&lines[k], "sub") else {
            continue;
        };
        let (Some(mut r), Some(m), Some(s2)) = (reg(r_op), reg(m_op), reg(s2_op)) else {
            continue;
        };
        if m != t || s2 != s {
            continue;
        }
        // An immediate copy-out of the result: write its destination instead.
        let mut copy_out = None;
        if let Some(c) = next_live(kinds, k + 1, n) {
            if let LineKind::Move {
                dst,
                src,
                is_32bit: false,
            } = kinds[c]
            {
                if src == r && dst <= 30 && gp_dead_from(lines, kinds, c + 1, n, r) {
                    copy_out = Some(c);
                    r = dst;
                }
            }
        }
        let after = copy_out.unwrap_or(k) + 1;
        let mask_dead = s == r || gp_dead_from(lines, kinds, after, n, s);
        let temp_dead = t == r || gp_dead_from(lines, kinds, after, n, t);
        if !mask_dead || !temp_dead || !flags_dead_from(lines, kinds, after, n) {
            continue;
        }
        let name = |id: u8| if wide { xreg_name(id) } else { wreg_name(id) };
        lines[i] = format!("    cmp {}, #0", name(source));
        kinds[i] = classify_line(&lines[i]);
        lines[j] = format!("    cneg {}, {}, lt", name(r), name(source));
        kinds[j] = classify_line(&lines[j]);
        lines[k] = String::new();
        kinds[k] = LineKind::Nop;
        if let Some(c) = copy_out {
            lines[c] = String::new();
            kinds[c] = LineKind::Nop;
        }
        changed = true;
    }
    changed
}

#[cfg(test)]
mod abs_cneg_tests {
    use super::*;

    fn leaf(name: &str, body: &str) -> String {
        format!(
            ".text\n.globl {name}\n.type {name}, %function\n{name}:\n.cfi_startproc\n{body}.cfi_endproc\n.size {name}, .-{name}\n"
        )
    }

    fn instructions(out: &str) -> Vec<String> {
        out.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('.') && !l.ends_with(':'))
            .map(String::from)
            .collect()
    }

    #[test]
    fn the_narrow_identity_becomes_compare_and_conditional_negate() {
        // `int abs16i(short)` as the backend emits it today.
        let body = concat!(
            "    sxth x4, w0\n",
            "    asr w5, w4, #31\n",
            "    eor w4, w4, w5\n",
            "    sub w4, w4, w5\n",
            "    mov x0, x4\n",
            "    ret\n"
        );
        let out = peephole_optimize(leaf("abs16i", body));
        assert_eq!(
            instructions(&out),
            ["sxth x4, w0", "cmp w4, #0", "cneg w0, w4, lt", "ret"],
            "{out}"
        );
    }

    #[test]
    fn the_wide_identity_reads_the_parameter_home_through_its_copy() {
        // `labs`: the shift reads the incoming x0, the XOR its x19 home.  The
        // compare then reads x0 itself: copy propagation forwards `mov x19,
        // x0` into it (a compare's operands are all sources), which takes
        // the copy off the compare's dependency chain -- and the late
        // forward propagation does the same for the `cneg`.
        let body = concat!(
            "    mov x19, x0\n",
            "    asr x4, x0, #63\n",
            "    eor x5, x19, x4\n",
            "    sub x5, x5, x4\n",
            "    mov x0, x5\n",
            "    ret\n"
        );
        let out = peephole_optimize(leaf("labs_", body));
        let insts = instructions(&out);
        assert!(insts.iter().any(|l| l == "cmp x0, #0"), "{out}");
        assert!(insts.iter().any(|l| l == "cneg x0, x0, lt"), "{out}");
        assert!(
            !insts
                .iter()
                .any(|l| l.starts_with("asr") || l.starts_with("eor")),
            "{out}"
        );
    }

    #[test]
    fn live_flags_a_live_mask_or_a_foreign_shape_keep_the_identity() {
        let cases = [
            // A flag reader after the window: the rewrite would feed it.
            "    asr w5, w4, #31\n    eor w4, w4, w5\n    sub w4, w4, w5\n    cset w0, lt\n    ret\n",
            // The mask is read after the window.
            "    asr w5, w4, #31\n    eor w4, w4, w5\n    sub w4, w4, w5\n    add w0, w4, w5\n    ret\n",
            // The shift overwrites its own source: not the identity.
            "    asr w4, w4, #31\n    eor w6, w4, w4\n    sub w6, w6, w4\n    mov x0, x6\n    ret\n",
            // Not the sign bit.
            "    asr w5, w4, #30\n    eor w4, w4, w5\n    sub w4, w4, w5\n    mov x0, x4\n    ret\n",
            // Mixed widths.
            "    asr w5, w4, #31\n    eor x4, x4, x5\n    sub x4, x4, x5\n    mov x0, x4\n    ret\n",
            // The XOR reads a different value than the shift.
            "    asr w5, w4, #31\n    eor w6, w7, w5\n    sub w6, w6, w5\n    mov x0, x6\n    ret\n",
            // A label inside the window.
            "    asr w5, w4, #31\n.Lmid:\n    eor w4, w4, w5\n    sub w4, w4, w5\n    mov x0, x4\n    ret\n",
            // Flags meet a branch target before any writer: unknown reader.
            "    asr w5, w4, #31\n    eor w4, w4, w5\n    sub w4, w4, w5\n    b .Lnext\n.Lnext:\n    cset w0, ge\n    ret\n",
        ];
        for body in cases {
            let out = peephole_optimize(leaf("keep", body));
            assert!(!out.contains("cneg"), "rewrote:\n{body}\n=>\n{out}");
        }
    }

    #[test]
    fn an_unmodelled_line_after_the_copy_only_keeps_what_it_names() {
        // `short abs16(short)`: the return conversion `sxth x0, w0` names
        // only x0, so the mask and the old result register stay dead.
        let body = concat!(
            "    sxth x4, w19\n",
            "    asr w5, w4, #31\n",
            "    eor w4, w4, w5\n",
            "    sub w4, w4, w5\n",
            "    mov x0, x4\n",
            "    sxth x0, w0\n",
            "    ret\n"
        );
        let out = peephole_optimize(leaf("abs16", body));
        assert_eq!(
            instructions(&out),
            [
                "sxth x4, w19",
                "cmp w4, #0",
                "cneg w0, w4, lt",
                "sxth x0, w0",
                "ret"
            ],
            "{out}"
        );
        // A raw encoding may read anything: it stops the scan.
        let opaque = body.replace("    sxth x0, w0\n", "    .inst 0xd503201f\n");
        let out = peephole_optimize(leaf("abs16_inst", &opaque));
        assert!(!out.contains("cneg"), "{out}");
    }

    #[test]
    fn a_result_register_read_after_the_copy_is_not_retargeted() {
        // x4 stays live after the copy: the negate must still land in x4
        // (the copy itself is forwarded into the add and dies).
        let body = concat!(
            "    asr w5, w4, #31\n",
            "    eor w4, w4, w5\n",
            "    sub w4, w4, w5\n",
            "    mov x0, x4\n",
            "    add w0, w0, w4\n",
            "    ret\n"
        );
        let out = peephole_optimize(leaf("keep_copy", body));
        let insts = instructions(&out);
        assert!(insts.iter().any(|l| l == "cneg w4, w4, lt"), "{out}");
        assert!(insts.iter().any(|l| l == "add w0, w4, w4"), "{out}");
    }

    #[test]
    fn compare_and_negate_equal_the_identity_on_every_boundary() {
        // The two spellings in the ring: `cmp x, #0` sets N to the sign and
        // clears V, so `lt` is `x < 0`; the minimum negates to itself.
        let identity32 = |x: i32| (x ^ (x >> 31)).wrapping_sub(x >> 31);
        let cneg32 = |x: i32| if x < 0 { x.wrapping_neg() } else { x };
        for x in [
            i32::MIN,
            i32::MIN + 1,
            -2,
            -1,
            0,
            1,
            2,
            i32::MAX - 1,
            i32::MAX,
        ] {
            assert_eq!(identity32(x), cneg32(x), "{x}");
        }
        let identity64 = |x: i64| (x ^ (x >> 63)).wrapping_sub(x >> 63);
        let cneg64 = |x: i64| if x < 0 { x.wrapping_neg() } else { x };
        for x in [
            i64::MIN,
            i64::MIN + 1,
            -2,
            -1,
            0,
            1,
            2,
            i64::MAX - 1,
            i64::MAX,
        ] {
            assert_eq!(identity64(x), cneg64(x), "{x}");
        }
    }
}

// ── Unobservable extension of a narrow result ───────────────────────────────
//
// AAPCS64 returns an integer narrower than 64 bits in the low bits of x0 and
// leaves the bits above it unspecified: every caller -- GCC's, Clang's and
// LCCC's own (abi_dirty_upper interop fixture) -- extends what it reads.  The
// emitter keeps a narrow value extended in its X register, so a narrow result
// reached `ret` through `sxtw x0, w0`, `sxth`, `and x0, x0, #0xff` or a
// zero-extending `mov w0, w0`: `int f(long x) { return (int)x; }` was
// `sxtw x0, w0; ret` and `unsigned char f(unsigned x)` three instructions,
// against Clang's bare `ret`.  The prologue publishes the result's width N
// (`RET_BITS_MARKER`); walking back from each `ret` over lines that do not
// name x0 (the epilogue's restores), the last write of x0 -- when it is an
// extension that keeps at least the low N bits of its source -- changes only
// bits no caller reads: it becomes `mov w0, wK`, or nothing when its source
// is w0 itself (and the walk goes on to the write before it).  A 64-bit
// result publishes nothing: there `mov w0, w0` is a real zero extension.

/// A write of x0 that keeps the low `M` bits of `wK` and changes only bits
/// above them: `(M, K)`.
fn x0_extension(line: &str) -> Option<(u32, u8)> {
    let t = line.trim();
    let (m, rest) = t.split_once(char::is_whitespace)?;
    let ops: Vec<&str> = rest.split(',').map(str::trim).collect();
    let dst = |want_w_only: bool| match ops.first() {
        Some(&"w0") => true,
        Some(&"x0") => !want_w_only,
        _ => false,
    };
    let src = |k: usize| ops.get(k).map(|o| parse_reg(o)).filter(|&r| r <= 30);
    let imm = |k: usize| {
        let o = ops.get(k)?.strip_prefix('#')?;
        match o.strip_prefix("0x") {
            Some(hex) => u64::from_str_radix(hex, 16).ok(),
            None => o.parse::<u64>().ok(),
        }
    };
    let width = match (m, ops.len()) {
        ("sxtw", 2) if ops[0] == "x0" && ops[1].starts_with('w') => 32,
        ("sxth", 2) if dst(false) && ops[1].starts_with('w') => 16,
        ("sxtb", 2) if dst(false) && ops[1].starts_with('w') => 8,
        ("uxth", 2) if dst(true) => 16,
        ("uxtb", 2) if dst(true) => 8,
        ("mov", 2) if dst(true) && ops[1].starts_with('w') => 32,
        ("and", 3) if dst(false) && ops[0].get(..1) == ops[1].get(..1) => match imm(2)? {
            0xff => 8,
            0xffff => 16,
            0xffff_ffff if ops[0] == "x0" => 32,
            _ => return None,
        },
        _ => return None,
    };
    Some((width, src(1)?))
}

fn drop_unobservable_return_extensions(
    lines: &mut [String],
    kinds: &mut [LineKind],
    n: usize,
) -> bool {
    let mentions_x0 = |line: &str| {
        line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|tok| tok == "x0" || tok == "w0")
    };
    let mut changed = false;
    let mut bits: Option<u32> = None;
    for i in 0..n {
        let t = lines[i].trim();
        if kinds[i] == LineKind::Label && !t.starts_with('.') {
            bits = None; // a new function
            continue;
        }
        if let Some(b) = t.strip_prefix(RET_BITS_MARKER) {
            bits = b.trim().parse().ok().filter(|b| matches!(b, 8 | 16 | 32));
            continue;
        }
        let (LineKind::Ret, Some(bits)) = (kinds[i], bits) else {
            continue;
        };
        let mut j = i;
        while j > 0 {
            j -= 1;
            match kinds[j] {
                LineKind::Nop | LineKind::Directive => continue,
                LineKind::Label
                | LineKind::Branch
                | LineKind::CondBranch
                | LineKind::CmpBranch
                | LineKind::Call
                | LineKind::Ret => break,
                _ => {}
            }
            let m = lines[j].split_whitespace().next().unwrap_or("");
            let branch = matches!(m, "b" | "bl" | "br" | "blr")
                || m.starts_with("b.")
                || m.starts_with("bc.")
                || m.starts_with("bra")
                || m.starts_with("blra");
            if lines[j] == OPAQUE_LINE
                || branch
                || matches!(
                    m,
                    "cbz" | "cbnz" | "tbz" | "tbnz" | "svc" | "hvc" | "smc" | "brk"
                )
            {
                break;
            }
            if !mentions_x0(&lines[j]) {
                continue;
            }
            let Some((width, src)) = x0_extension(&lines[j]) else {
                break;
            };
            if width < bits {
                break;
            }
            if src == 0 {
                kinds[j] = LineKind::Nop;
                changed = true;
                continue;
            }
            if !lines[j].trim().starts_with("mov ") {
                lines[j] = format!("    mov w0, {}", wreg_name(src));
                kinds[j] = classify_line(&lines[j]);
                changed = true;
            }
            break;
        }
    }
    changed
}

// ── Dead move before return ──────────────────────────────────────────────────
//
// Return staging can leave `mov xD, xS` writes whose destination is the
// value's register-allocation home rather than the ABI return register x0 —
// e.g. bool-gate-shaped functions end
//   cset x0, ne ; sxtw x0, w0 ; mov x5, x0 ; <epilogue restores> ; ret
// where x5 is never read again. `ret` reads no general-purpose register
// except x30 (lr), so a move whose destination is not mentioned again
// before the ret (a later pure redefinition also proves death) is dead.
//
// The scan is the eliminate_dead_call_staging_moves shape, tightened for
// the no-call path: every instruction between the move and the ret must
// either not mention the destination, or provably only WRITE it (Move from
// a different source, MoveImm, LoadSp, Sxtw from a different source, Alu
// writing a different register). Anything ambiguous — unknown kinds, memory
// ops, calls, control flow — aborts the scan (move stays). Destinations
// x29 (fp), x30 (lr: `ret` reads it), sp and xzr are excluded.
fn eliminate_dead_pre_ret_moves(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    if std::env::var("CCC_NO_DEAD_PRE_RET").is_ok() {
        return false;
    }
    fn mentions_reg(line: &str, reg: u8) -> bool {
        line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|token| token == xreg_name(reg) || token == wreg_name(reg))
    }
    /// True when the line writes `reg` and provably does not read it.
    fn pure_write(line: &str, kind: &LineKind, reg: u8) -> bool {
        match kind {
            LineKind::Move { dst, src, .. } => *dst == reg && *src != reg,
            LineKind::MoveImm { dst } | LineKind::MoveWide { dst } => *dst == reg,
            LineKind::LoadSp { reg: d, .. } | LineKind::LoadswSp { reg: d, .. } => *d == reg,
            LineKind::LoadPairSp => {
                // ldp d, other — both destinations; reg must be one and the
                // other must differ.
                let rest = line.trim().split_once(' ').map(|(_, r)| r).unwrap_or("");
                let mut ops = rest.split(',');
                let a = ops.next().map(|o| parse_reg(o.trim())).unwrap_or(REG_NONE);
                let b = ops.next().map(|o| parse_reg(o.trim())).unwrap_or(REG_NONE);
                (a == reg) != (b == reg)
            }
            LineKind::Sxtw { dst, src } => *dst == reg && *src != reg,
            LineKind::Alu => {
                // Alu writes its first operand and reads the rest (for
                // read-modify forms the source operands may name the same
                // register — those are NOT pure writes). Memory operands
                // like `[x19, x1]` never parse to `reg` unless reg is
                // genuinely named, which the all-check treats as a read.
                let d = first_operand_reg(line);
                if d != reg {
                    return false;
                }
                let rest = line.trim().split_once(' ').map(|(_, r)| r).unwrap_or("");
                rest.split(',').skip(1).all(|o| parse_reg(o.trim()) != reg)
            }
            _ => false,
        }
    }
    let mut changed = false;
    for i in 0..n {
        // Destinations: GP registers 1..=28. Excluded: x0 — THE RETURN
        // REGISTER; `ret` hands x0 to the caller, so a late write to it is
        // observable even when nothing in this function reads it (aarch64
        // regression seeds: deleting `mov w0, w0` before ret changed the
        // returned value — the 32-bit form zero-extends x0). Also excluded:
        // x29 (fp), x30 (lr — `ret` reads it), sp, xzr.
        let dst = match kinds[i] {
            LineKind::Move { dst, .. } if (1..=28).contains(&dst) => dst,
            _ => continue,
        };
        let mut j = i + 1;
        let mut dead = false;
        while j < n {
            match kinds[j] {
                LineKind::Nop | LineKind::Directive => {}
                LineKind::Ret => {
                    dead = true;
                    break;
                }
                LineKind::Label
                | LineKind::Branch
                | LineKind::CondBranch
                | LineKind::CmpBranch
                | LineKind::Call => break,
                _ => {
                    if mentions_reg(&lines[j], dst) {
                        if pure_write(&lines[j], &kinds[j], dst) {
                            dead = true; // overwritten unread: move is dead
                        }
                        break;
                    }
                }
            }
            j += 1;
        }
        if dead {
            kinds[i] = LineKind::Nop;
            lines[i] = String::new();
            changed = true;
        }
    }
    changed
}

// ── Pass 4: Move chain optimization ──────────────────────────────────────────
//
// Pattern: mov A, B  ;  mov C, A → mov C, B
// This allows the first mov to potentially be dead-eliminated later.

fn eliminate_move_chains(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    let mut changed = false;
    let mut i = 0;
    while i + 1 < n {
        match kinds[i] {
            LineKind::Move {
                dst: dst1,
                src: src1,
                is_32bit: is_32bit1,
            } => {
                // Find next non-Nop instruction
                let mut j = i + 1;
                while j < n && kinds[j] == LineKind::Nop {
                    j += 1;
                }
                if j < n {
                    if let LineKind::Move {
                        dst: dst2,
                        src: src2,
                        is_32bit: is_32bit2,
                    } = kinds[j]
                    {
                        // mov dst1, src1 ; mov dst2, dst1 → mov dst2, src1
                        // Only safe when both moves use the same width.
                        if src2 == dst1 && dst2 != src1 && is_32bit1 == is_32bit2 {
                            let reg_fmt = if is_32bit2 { wreg_name } else { xreg_name };
                            lines[j] = format!("    mov {}, {}", reg_fmt(dst2), reg_fmt(src1));
                            kinds[j] = LineKind::Move {
                                dst: dst2,
                                src: src1,
                                is_32bit: is_32bit2,
                            };
                            changed = true;
                        }
                    }
                }
            }
            LineKind::MoveImm { dst: dst1 } | LineKind::MoveWide { dst: dst1 } => {
                // mov xN, #imm ; mov xM, xN → mov xM, #imm (copy the immediate)
                // Only when dst1 is a scratch register (x0-x15) not callee-saved
                if dst1 <= 15 {
                    let mut j = i + 1;
                    while j < n && kinds[j] == LineKind::Nop {
                        j += 1;
                    }
                    if j < n {
                        if let LineKind::Move {
                            dst: dst2,
                            src: src2,
                            is_32bit: _,
                        } = kinds[j]
                        {
                            if src2 == dst1 {
                                // Copy the immediate instruction, retargeted to dst2
                                let old_line = lines[i].trim();
                                // Replace the register in the first instruction
                                if let Some(new_line) = retarget_move_imm(old_line, dst2) {
                                    lines[j] = format!("    {}", new_line);
                                    kinds[j] = LineKind::MoveImm { dst: dst2 };
                                    changed = true;
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    changed
}

// ── Overwritten-move elimination ─────────────────────────────────────────────
//
// The accumulator-staging emission leaves dead moves like `mov x0, x22` right
// before `add x0, x1, x22` (the add overwrites x0 without reading it). Delete
// any mov/MoveImm whose destination register is provably overwritten before it
// is read. Same-block, forward scan; any control flow or non-pure-write
// mention keeps the move.
fn eliminate_overwritten_moves(lines: &[String], kinds: &mut [LineKind], n: usize) -> bool {
    let mut changed = false;
    for i in 0..n {
        let dst = match kinds[i] {
            LineKind::Move { dst, .. } => dst,
            LineKind::MoveImm { dst } | LineKind::MoveWide { dst } => dst,
            _ => continue,
        };
        if dst >= 29 {
            continue; // never touch sp/fp-adjacent registers
        }
        let xn = xreg_name(dst);
        let wn = wreg_name(dst);
        let mut dead = false;
        let mut j = i + 1;
        while j < n {
            if kinds[j] == LineKind::Nop {
                j += 1;
                continue;
            }
            match kinds[j] {
                LineKind::Label
                | LineKind::Branch
                | LineKind::CondBranch
                | LineKind::CmpBranch
                | LineKind::Call
                | LineKind::Ret
                | LineKind::Directive => break,
                _ => {}
            }
            let t = &lines[j];
            // A supervisor call reads x0-x7 (and x8) without naming them.
            if a64_traps_to_handler(t) {
                break;
            }
            let mentions = t
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .any(|tok| tok == xn || tok == wn);
            if !mentions {
                j += 1;
                continue;
            }
            // First mention decides: a pure overwrite (dest written, not read)
            // makes the earlier move dead; anything else reads it.
            dead = match kinds[j] {
                LineKind::Move {
                    dst: d2, src: s2, ..
                } => d2 == dst && s2 != dst,
                LineKind::MoveImm { dst: d2 } | LineKind::MoveWide { dst: d2 } => d2 == dst,
                LineKind::LoadSp { reg, .. } | LineKind::LoadswSp { reg, .. } => reg == dst,
                LineKind::Alu => {
                    // Three-operand ALU: first operand is the destination.
                    // Dead only if dst is that dest and not among the sources.
                    let t2 = t.trim();
                    let ops = t2.split_once(' ').map(|x| x.1).unwrap_or("");
                    let mut parts = ops.splitn(2, ',');
                    let first = parts.next().unwrap_or("").trim();
                    let rest = parts.next().unwrap_or("");
                    let first_is_dst = first == xn || first == wn;
                    let rest_reads = rest
                        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                        .any(|tok| tok == xn || tok == wn);
                    first_is_dst && !rest_reads
                }
                _ => false,
            };
            break;
        }
        if dead {
            kinds[i] = LineKind::Nop;
            changed = true;
        }
    }
    changed
}

// ── Zero-extend move-chain folding ───────────────────────────────────────────
//
// `mov xA, xS ; mov wA, wA ; mov xD, xA` — the accumulator-path zero-extension
// idiom (the 32-bit self-move clears the top half; it is NOT a no-op, so
// eliminate_self_moves correctly keeps it). The chain computes xD = zext32(wS),
// exactly `mov wD, wS`. Sound only if A is not read later in the block.
//
// When A stays live (or no third move follows), the first two lines alone are
// `mov wA, wS`: xA = zext32(wS) either way and S is untouched, so that fold
// needs no condition at all -- `mov x0, x4; mov w0, w0`, a switch index
// zero-extended on its way into the dispatch register.
fn fold_zext_move_chains(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    let mut changed = false;
    for i in 0..n {
        let LineKind::Move {
            dst: a,
            src: s,
            is_32bit: false,
        } = kinds[i]
        else {
            continue;
        };
        let Some(m1) = next_live(kinds, i + 1, n) else {
            continue;
        };
        let LineKind::Move {
            dst: a2,
            src: s2,
            is_32bit: true,
        } = kinds[m1]
        else {
            continue;
        };
        if a2 != a || s2 != a || s == a || a > 30 || s == 31 {
            continue; // middle must be mov wA, wA; sp has no plain W move
        }
        match zext_chain_target(lines, kinds, n, a, s, m1) {
            Some((d, m2)) => {
                lines[i] = format!("    mov {}, {}", wreg_name(d), wreg_name(s));
                kinds[i] = LineKind::Move {
                    dst: d,
                    src: s,
                    is_32bit: true,
                };
                kinds[m2] = LineKind::Nop;
            }
            None => {
                lines[i] = format!("    mov {}, {}", wreg_name(a), wreg_name(s));
                kinds[i] = LineKind::Move {
                    dst: a,
                    src: s,
                    is_32bit: true,
                };
            }
        }
        kinds[m1] = LineKind::Nop;
        changed = true;
    }
    changed
}

/// The `mov xD, xA` (destination and line) that completes the chain
/// `mov xA, xS; mov wA, wA` ending at line `m1`, when A is dead after it.
fn zext_chain_target(
    lines: &[String],
    kinds: &[LineKind],
    n: usize,
    a: u8,
    s: u8,
    m1: usize,
) -> Option<(u8, usize)> {
    let m2 = next_live(kinds, m1 + 1, n)?;
    let LineKind::Move {
        dst: d,
        src: s3,
        is_32bit: false,
    } = kinds[m2]
    else {
        return None;
    };
    if s3 != a || d == a || s == a {
        return None;
    }
    // A must be dead after the chain: no later READ before a boundary.
    // A write-only line (e.g. `mov x0, #15`) ends the old value's life.
    let (xa, wa) = (xreg_name(a), wreg_name(a));
    for j in (m2 + 1)..n {
        match kinds[j] {
            // Control-flow boundaries are NOT "value is dead" proofs.
            // levkropp's break-as-dead default folded d2hi()'s return-
            // value chain (`mov x0,x22; mov w0,w0; mov x23,x0` right
            // before the epilogue) into a dead callee-saved register and
            // returned garbage: aarch64_fuzz seeds 0/2/5 at -O1, 40/100
            // mismatches. ABI-precise handling instead:
            // - ret implicitly reads the return-value registers x0/x1
            //   (and x8 for sret); other registers are dead there.
            LineKind::Ret => {
                return (!(a == 0 || a == 1 || a == 8)).then_some((d, m2));
            }
            // - a call reads its arguments and the static chain
            //   (`a64_call_reads`) and clobbers the rest of x0-x18 unread
            //   (dead); callee-saved x19+ survive the call, so the scan
            //   must CONTINUE looking for readers after the call rather
            //   than assume death.
            LineKind::Call => {
                if a64_call_reads(&lines[j]) & (1u64 << a) != 0 {
                    return None;
                }
                if a >= 19 {
                    continue;
                }
                return Some((d, m2)); // clobbered by the call without a read
            }
            // - labels and branches: the value may be read in the
            //   target/fall-through block; this single-block scan cannot
            //   see it, so it must be treated as live.
            LineKind::Label | LineKind::Branch | LineKind::CondBranch | LineKind::CmpBranch => {
                return None;
            }
            LineKind::Nop => continue,
            _ => {}
        }
        let mentions = lines[j]
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|tok| *tok == xa || *tok == wa)
            .count();
        if mentions == 0 {
            continue;
        }
        if gp_reg_write_only(&lines[j], a) {
            return Some((d, m2)); // write-only: the chain's value in A is dead here
        }
        return None;
    }
    Some((d, m2))
}

/// Retarget a move-immediate instruction to a different destination register.
/// E.g., `mov x0, #5` with new dest x14 → `mov x14, #5`
fn retarget_move_imm(line: &str, new_dst: u8) -> Option<String> {
    // Handle: mov xN, #imm  /  mov xN, :lo12:sym  /  movz xN, #imm  /  movn xN, #imm
    for prefix in &["mov ", "movz ", "movn "] {
        if let Some(rest) = line.strip_prefix(prefix) {
            if let Some((_old_reg, imm_part)) = rest.split_once(", ") {
                let new_reg = if line.contains('w') && !imm_part.starts_with('w') {
                    // If original used w-register (e.g., mov w0, #5)
                    // check if the source had 'w' prefix
                    let old_first = rest.chars().next()?;
                    if old_first == 'w' {
                        wreg_name(new_dst)
                    } else {
                        xreg_name(new_dst)
                    }
                } else {
                    xreg_name(new_dst)
                };
                return Some(format!("{}{}, {}", prefix, new_reg, imm_part));
            }
        }
    }
    None
}

// ── Pass 5: Branch-over-branch fusion ────────────────────────────────────────
//
// Pattern:
//   b.cc .Lskip_N        (or cbz/cbnz/tbz/tbnz .Lskip_N)
//   b .target
//   .Lskip_N:
//
// Transform to:
//   b.!cc .target        (or the inverted compare-and-branch)
//
// This is a very common pattern from the codegen: it emits a conditional branch
// to skip over an unconditional branch.  Both heads are folded: the classic
// condition-code form (`b.cc`) and the compare-and-branch forms (`cbz`/`cbnz`
// and the bit-test forms `tbz`/`tbnz`).  The compare-and-branch heads are the
// AArch64 counterpart of the x86 `test`+`jcc` fusion and cover every emitter
// that materialises "branch if non-zero" as `cbz .Lskip; b .Ltarget; .Lskip:`.
//
// `b.cond`, `cbz` and `cbnz` reach ±1 MB (a 19-bit word offset); `tbz` and
// `tbnz` only ±32 KB (14 bits).  The instruction-census range guard measures
// each head against its own window.

/// Where every label of the text is defined, and an upper bound on how many
/// 4-byte instructions precede each line (every line that is neither `Nop`
/// nor a label counts one, alignment padding its maximum): one O(n) census
/// per pass turns every branch-distance query into two lookups.  The old
/// per-query scan of the whole module for the target label made
/// `fuse_branch_over_branch` quadratic in the module.  Lines a pass deletes
/// after the census only shorten real distances, so a census distance never
/// understates one.
struct BranchCensus {
    labels: FxHashMap<String, usize>,
    insns_before: Vec<usize>,
}

impl BranchCensus {
    fn new(lines: &[String], kinds: &[LineKind]) -> Self {
        let mut labels = FxHashMap::default();
        let mut insns_before = Vec::with_capacity(lines.len() + 1);
        let mut count = 0usize;
        for (idx, line) in lines.iter().enumerate() {
            insns_before.push(count);
            match kinds[idx] {
                LineKind::Label => {
                    // The first definition wins, as in a forward search.
                    if let Some(name) = line.trim().strip_suffix(':') {
                        labels.entry(name.to_string()).or_insert(idx);
                    }
                }
                LineKind::Nop => {}
                LineKind::Directive => count += directive_insn_bound(line),
                _ => count += 1,
            }
        }
        insns_before.push(count);
        BranchCensus {
            labels,
            insns_before,
        }
    }

    /// Instructions between line `from` and the definition of `target`
    /// (either direction), or None when the label is not in the text.
    fn distance(&self, from: usize, target: &str) -> Option<usize> {
        let idx = *self.labels.get(target)?;
        let (lo, hi) = if from < idx { (from, idx) } else { (idx, from) };
        Some(self.insns_before[hi] - self.insns_before[lo])
    }
}

/// Upper bound, in 4-byte instructions, on what a directive emits: 2^k bytes
/// for an alignment to 2^k (`.p2align 4` pads at most 12 bytes after an
/// instruction; it is charged four slots), one slot for anything else --
/// the count every directive had before, which over-counts the ones that
/// emit nothing.
fn directive_insn_bound(line: &str) -> usize {
    let t = line.trim();
    let arg = |p: &str| -> Option<u32> {
        let rest = t.strip_prefix(p)?;
        if !rest.starts_with(|c: char| c.is_ascii_whitespace()) {
            return None;
        }
        rest.split(',').next()?.trim().parse().ok()
    };
    if let Some(k) = arg(".p2align").or_else(|| arg(".align")) {
        return ((1usize << k.min(16)) / 4).max(1);
    }
    if let Some(b) = arg(".balign") {
        return (b as usize / 4).max(1);
    }
    1
}

/// Maximum number of instructions a `b.cond` (or `cbz`/`cbnz`) can reach
/// (±1 MB = ±262144 instructions).  Use a conservative threshold of 200,000
/// to leave margin.
const COND_BRANCH_SAFE_DISTANCE: usize = 200_000;

/// The same for `tbz`/`tbnz`: ±32 KB = ±8192 instructions, with the margin
/// of `COND_BRANCH_SAFE_DISTANCE`.
const TEST_BRANCH_SAFE_DISTANCE: usize = 6_000;

/// Does this kind carry a branch target that `fuse_branch_over_branch` can
/// retarget, and reach the same ±1 MB window as `b.cond`?
fn is_range_limited_branch(kind: LineKind) -> bool {
    matches!(kind, LineKind::CondBranch | LineKind::CmpBranch)
}

/// Index of the next non-`Nop` line at or after `from`, bounded by `n`.
fn next_insn(kinds: &[LineKind], from: usize, n: usize) -> Option<usize> {
    (from..n).find(|&pos| kinds[pos] != LineKind::Nop)
}

/// Target label of a range-limited branch head.
fn range_limited_branch_target(head: &str, kind: LineKind) -> Option<&str> {
    if kind == LineKind::CondBranch {
        return cond_branch_parts(head).map(|(_, target)| target);
    }
    cmp_branch_parts(head).map(|(_, _, target)| target)
}

/// Rewrite `head` so that it branches to `real_target` instead of skipping over
/// the unconditional branch that guards `real_target`.
///
/// Returns `None` when the head mnemonic has no invertible counterpart, in
/// which case the caller must leave the sequence untouched.
fn retarget_branch_over_branch(head: &str, kind: LineKind, real_target: &str) -> Option<String> {
    if kind == LineKind::CondBranch {
        let (cc, _) = cond_branch_parts(head)?;
        let inv_cc = invert_condition(cc)?;
        return Some(format!("    b.{} {}", inv_cc, real_target));
    }
    let (mnemonic, operands, _) = cmp_branch_parts(head)?;
    let inv_mnemonic = invert_cmp_branch(mnemonic)?;
    Some(format!(
        "    {} {}, {}",
        inv_mnemonic, operands, real_target
    ))
}

/// A line the branch-over-branch fusion may step over: padding whose size is
/// bounded by its own text (`.p2align N[,,max]`, CFI, `.loc`) or a label no
/// other line names (entered only by falling into it, so no path changes).
/// The far-branch expansion leaves `.Lskip_N:` between a head and its `b`
/// once its own head has been retargeted, and the code generator aligns
/// every loop header, so the loop-entry `b.cc .Lbody; b .Lexit` pair was
/// never fused.
fn fusion_skippable(
    lines: &[String],
    kinds: &[LineKind],
    k: usize,
    referenced: &FxHashSet<String>,
) -> bool {
    match kinds[k] {
        LineKind::Nop => true,
        LineKind::Directive => {
            let t = lines[k].trim();
            t.starts_with(".cfi_")
                || t.starts_with(".loc ")
                || t.starts_with(".p2align ")
                || t.starts_with(".balign ")
                || t.starts_with(".align ")
        }
        LineKind::Label => {
            let name = lines[k].trim().trim_end_matches(':');
            name.starts_with(".L") && !referenced.contains(name)
        }
        _ => false,
    }
}

/// Recognise `head; b .target; .Lskip:` starting at `i` and return the index of
/// the redundant unconditional branch together with the rewritten head.
fn fused_branch_head(
    lines: &[String],
    kinds: &[LineKind],
    n: usize,
    i: usize,
    census: &BranchCensus,
    referenced: &FxHashSet<String>,
) -> Option<(usize, String)> {
    let head_kind = kinds[i];
    if !is_range_limited_branch(head_kind) {
        return None;
    }
    // The head must branch exactly over the unconditional branch.
    let skip_target = range_limited_branch_target(&lines[i], head_kind)?;
    let mut j = i + 1;
    while j < n && fusion_skippable(lines, kinds, j, referenced) {
        j += 1;
    }
    if j >= n || kinds[j] != LineKind::Branch {
        return None;
    }
    let mut k = j + 1;
    while k < n
        && !(kinds[k] == LineKind::Label && label_name(&lines[k]) == Some(skip_target))
        && fusion_skippable(lines, kinds, k, referenced)
    {
        k += 1;
    }
    if k >= n || kinds[k] != LineKind::Label {
        return None;
    }
    if skip_target != label_name(&lines[k])? {
        return None;
    }
    let real_target = branch_target(&lines[j])?;
    let bit_test = cmp_branch_parts(&lines[i]).is_some_and(|(m, _, _)| m == "tbz" || m == "tbnz");
    let reach = if bit_test {
        TEST_BRANCH_SAFE_DISTANCE
    } else {
        COND_BRANCH_SAFE_DISTANCE
    };
    let in_range = match census.distance(i, real_target) {
        Some(distance) => distance < reach,
        // `b.cc` head: keep the historical assumption that an unmeasurable
        // target is reachable, since the unconditional branch already reached
        // it and `b.cond` reaches ±1 MB.
        None if head_kind == LineKind::CondBranch => true,
        // `cbz`/`cbnz` reach ±1 MB, 128x narrower than `b`, and `tbz`/`tbnz`
        // ±32 KB.  Fail closed unless the instruction census proves the
        // distance.
        None => false,
    };
    if !in_range {
        return None;
    }
    let rewritten = retarget_branch_over_branch(&lines[i], head_kind, real_target)?;
    Some((j, rewritten))
}

fn fuse_branch_over_branch(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    let mut changed = false;
    let mut census: Option<BranchCensus> = None;
    // Labels some other line names; a retarget below changes which label a
    // head names, so the set is a superset of the live references -- which
    // only makes the fusion more conservative.
    let referenced: FxHashSet<String> = (0..n)
        .filter(|&k| !matches!(kinds[k], LineKind::Label | LineKind::Nop))
        .flat_map(|k| {
            lines[k]
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
                .filter(|tok| tok.starts_with(".L"))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect();
    let mut i = 0;
    while i + 2 < n {
        if !is_range_limited_branch(kinds[i]) {
            i += 1;
            continue;
        }
        let census = census.get_or_insert_with(|| BranchCensus::new(lines, kinds));
        if let Some((removed, rewritten)) =
            fused_branch_head(lines, kinds, n, i, census, &referenced)
        {
            // Retarget the head, then drop the unconditional branch. The skip
            // label stays: other predecessors may still branch to it.
            lines[i] = rewritten;
            kinds[removed] = LineKind::Nop;
            changed = true;
        }
        i += 1;
    }
    changed
}

// ── Pass 5c: Trampoline threading ────────────────────────────────────────────
//
// A local label whose body is nothing but `b .Lreal` is a trampoline: every
// `b .Ltramp` pays an extra fetch and an extra taken branch to reach `.Lreal`.
// Block shuffling, select lowering and identical-block merging all leave these
// behind.
//
// Only unconditional branches are retargeted, and they stay unconditional, so no
// rewritten branch reaches less far than the one it replaced. The trampoline
// instruction itself is left in place: deleting a block is a control-flow change
// (fall-through entry, `adrp`/`adr` label identity) that the i686 donor pass
// proves with a module-wide census of label references. Keeping the conservative
// half of that pass cannot be wrong, and the unreachable copies are removed by
// the dead-code passes of later rounds anyway.

/// Maximum number of trampoline hops followed before a chain is given up on.
const TRAMPOLINE_CHAIN_LIMIT: usize = 16;

/// Follow trampolines forwards from `start` to the first label whose body is not
/// a trampoline. Returns `None` for a chain that revisits itself.
fn resolve_trampoline<'a>(start: &str, direct: &'a FxHashMap<&'a str, &'a str>) -> Option<&'a str> {
    let mut current: &'a str = direct.get(start).copied()?;
    for _ in 0..TRAMPOLINE_CHAIN_LIMIT {
        if current == start {
            // The chain came back to the label it started from.
            return None;
        }
        match direct.get(current).copied() {
            Some(further) => current = further,
            None => return Some(current),
        }
    }
    None
}

fn thread_trampolines(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    if std::env::var("CCC_NO_TRAMPOLINE_THREAD").is_ok() {
        return false;
    }
    // The analysis only borrows the text; the rewrites are the only mutation.
    let rewrites: Vec<(usize, String)> = {
        // A name that is defined twice cannot be resolved locally.
        let mut definitions: FxHashMap<&str, usize> = FxHashMap::default();
        for i in 0..n {
            if kinds[i] != LineKind::Label {
                continue;
            }
            if let Some(name) = label_name(&lines[i]) {
                *definitions.entry(name).or_insert(0) += 1;
            }
        }
        // Local label -> the target of the single unconditional branch it guards.
        let mut direct: FxHashMap<&str, &str> = FxHashMap::default();
        for i in 0..n {
            if kinds[i] != LineKind::Label {
                continue;
            }
            let Some(name) = label_name(&lines[i]) else {
                continue;
            };
            if !name.starts_with('.') || definitions.get(name) != Some(&1) {
                continue;
            }
            let Some(j) = next_insn(kinds, i + 1, n) else {
                continue;
            };
            if kinds[j] != LineKind::Branch {
                continue;
            }
            let Some(target) = branch_target(&lines[j]) else {
                continue;
            };
            if target != name {
                direct.insert(name, target);
            }
        }
        if direct.is_empty() {
            return false;
        }
        let mut resolved: FxHashMap<&str, &str> = FxHashMap::default();
        for &name in direct.keys() {
            if let Some(final_target) = resolve_trampoline(name, &direct) {
                resolved.insert(name, final_target);
            }
        }
        let mut rewrites = Vec::new();
        let mut census: Option<BranchCensus> = None;
        for i in 0..n {
            let conditional = matches!(kinds[i], LineKind::CondBranch | LineKind::CmpBranch);
            if kinds[i] != LineKind::Branch && !conditional {
                continue;
            }
            let target = if conditional {
                lines[i].split_whitespace().next_back()
            } else {
                branch_target(&lines[i])
            };
            let Some(target) = target else {
                continue;
            };
            let Some(final_target) = resolved.get(target) else {
                continue;
            };
            if !conditional {
                rewrites.push((i, format!("    b {}", final_target)));
                continue;
            }
            // A conditional head reaches +-1 MB (`tbz`/`tbnz` +-32 KB): it
            // is retargeted only when the instruction census proves the new
            // target within that reach, never on an unmeasurable distance.
            let census = census.get_or_insert_with(|| BranchCensus::new(lines, kinds));
            let bit_test = matches!(lines[i].split_whitespace().next(), Some("tbz" | "tbnz"));
            let reach = if bit_test {
                TEST_BRANCH_SAFE_DISTANCE
            } else {
                COND_BRANCH_SAFE_DISTANCE
            };
            if census.distance(i, final_target).is_some_and(|d| d < reach)
                && let Some(at) = lines[i].rfind(target)
            {
                rewrites.push((i, format!("{}{final_target}", &lines[i][..at])));
            }
        }
        rewrites
    };
    let changed = !rewrites.is_empty();
    for (i, text) in rewrites {
        lines[i] = text;
    }
    changed
}

// ── Global register copy propagation ─────────────────────────────────────────
//
// After store forwarding converts loads into register moves, propagate those
// copies into subsequent instructions. For `mov xDST, xSRC`, replace
// references to xDST with xSRC in the immediately following instruction
// (within the same basic block).
//
// A 32-bit `mov wDST, wSRC` zero-extends, so only the W view of its
// destination equals a view of the source (`wSRC`): it forwards into a
// next instruction that names no `xDST`.  Compares (`cmp`, `cmn`, `tst`,
// `ccmp`, `ccmn`) write no register, so every operand is a source there --
// the general rewrite treats operand 0 as a destination and would leave the
// compare reading the copy (`and x8, x0, #0xff; mov w7, w8; cmp w7, #25`
// is a zero-extended byte compared through a dead copy).

fn propagate_register_copies(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    let mut changed = false;

    for i in 0..n {
        let (dst, src, wide) = match kinds[i] {
            LineKind::Move { dst, src, is_32bit } => {
                // Don't propagate sp/fp moves
                if dst >= 29 || src >= 29 {
                    continue;
                }
                (dst, src, !is_32bit)
            }
            _ => continue,
        };

        // Find the next non-Nop instruction
        let mut j = i + 1;
        while j < n && kinds[j] == LineKind::Nop {
            j += 1;
        }
        if j >= n {
            continue;
        }

        // Don't propagate across control flow boundaries or into instructions
        // with multiple destination registers (like ldp which has two dest regs
        // after the mnemonic, but our replace_source_reg_in_instruction only
        // treats the first operand as dest).
        match kinds[j] {
            LineKind::Label
            | LineKind::Branch
            | LineKind::Ret
            | LineKind::Directive
            | LineKind::LoadPairSp
            | LineKind::Call => continue,
            _ => {}
        }
        // Also skip ldp/ldaxr/ldxr/stxr/cas-family by checking instruction
        // text, since these have multiple destination registers or complex
        // operand semantics. `cas` covers the whole CAS/CASP family: for
        // CAS, operand 0 (Rs) receives the loaded old value (in-out), and
        // for CASP BOTH pair members of the compare pair (Xs, Xs+1) are
        // in-out — Xs+1 sits after the first comma, exactly where
        // replace_source_reg_in_instruction rewrites "source" operands.
        let trimmed_j = lines[j].trim();
        if trimmed_j.starts_with("ldp ")
            || trimmed_j.starts_with("ldaxr ")
            || trimmed_j.starts_with("ldxr ")
            || trimmed_j.starts_with("stxr ")
            || trimmed_j.starts_with("ldaxp ")
            || trimmed_j.starts_with("ldxp ")
            || trimmed_j.starts_with("cas")
        {
            continue;
        }
        // A pre/post-indexed writeback rewrites the BASE register after the
        // access.  Renaming the alias into such a line would redirect the
        // increment onto the copy's source (`mov x1, x5; str x9, [x1], #8`
        // → `str x9, [x5], #8` clobbers x5, which the alias promised to
        // preserve) or leave the copy's destination un-incremented for its
        // later readers.  The oracle supplies the base write the
        // destination-oriented operand parse cannot see.
        if implicitly_writes_a64(trimmed_j, src) || implicitly_writes_a64(trimmed_j, dst) {
            continue;
        }

        // The source rewrite below treats operand 0 as the only destination;
        // a line that may write either register anywhere else (an LSE
        // old-value register, a second `ldp` destination) is not renamed.
        let first_dest = trimmed_j
            .split_once(|c: char| c.is_ascii_whitespace())
            .and_then(|(_, ops)| ops.split(',').next())
            .map(|op| parse_reg(op.trim()))
            .filter(|&r| r <= 30)
            .map_or(0u64, |r| 1u64 << r);
        if may_write_gp(trimmed_j) & !first_dest & ((1u64 << dst) | (1u64 << src)) != 0 {
            continue;
        }
        let names_x = |reg: u8| {
            trimmed_j
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .any(|tok| tok == xreg_name(reg))
        };
        if !wide && names_x(dst) {
            continue;
        }
        let mnemonic = trimmed_j.split_whitespace().next().unwrap_or("");
        if matches!(mnemonic, "cmp" | "cmn" | "tst" | "ccmp" | "ccmn") {
            let mut new_line = replace_whole_word(&lines[j], wreg_name(dst), wreg_name(src));
            if wide {
                new_line = replace_whole_word(&new_line, xreg_name(dst), xreg_name(src));
            }
            if new_line != lines[j] {
                lines[j] = new_line;
                kinds[j] = classify_line(&lines[j]);
                changed = true;
            }
            continue;
        }
        if !wide {
            if let Some(new_line) =
                replace_source_reg_in_instruction(&lines[j], wreg_name(dst), wreg_name(src))
            {
                lines[j] = new_line;
                kinds[j] = classify_line(&lines[j]);
                changed = true;
            }
            continue;
        }

        // Try to replace references to dst with src in line j
        let old_line = &lines[j];
        let dst_name = xreg_name(dst);
        if !old_line.contains(dst_name) {
            continue;
        }

        // Don't propagate into instructions that write to the same register
        // as the source (would create a self-reference)
        let src_name = xreg_name(src);

        // For move instructions, replace the source operand
        match kinds[j] {
            LineKind::Move {
                dst: dst2,
                src: src2,
                is_32bit: false,
            } if src2 == dst => {
                // mov X, dst -> mov X, src
                if dst2 != src {
                    lines[j] = format!("    mov {}, {}", xreg_name(dst2), src_name);
                    kinds[j] = LineKind::Move {
                        dst: dst2,
                        src,
                        is_32bit: false,
                    };
                    changed = true;
                }
            }
            _ => {
                // General case: try to replace the register in the instruction text.
                // Only replace in source operand positions (not destination).
                if let Some(new_line) =
                    replace_source_reg_in_instruction(old_line, dst_name, src_name)
                {
                    lines[j] = new_line;
                    kinds[j] = classify_line(&lines[j]);
                    changed = true;
                }
            }
        }
    }
    changed
}

// Shared peephole string utilities -- see backend/peephole_common.rs
use crate::backend::peephole_common::{
    inline_asm_protected_ranges, rename_register_operand, replace_source_reg_in_instruction,
    replace_whole_word,
};

// ── Global dead store elimination ────────────────────────────────────────────
//
// Scans the entire function to find stack slot offsets that are never loaded.
// Stores to such slots are dead and can be eliminated.
// This runs after global store forwarding, which may have converted many loads
// to register moves, leaving the original stores dead.

// REJECTED ADOPTION: levkropp's GDSE escape-analysis rewrite (e03da2f1 /
// e20cdf6e) caused 9 regressions on our tree (volatile_loop, fp_cmp_inf,
// unroll_const4_*, gvn_param_alloca_load, hash_narrow_chain,
// reduction_two_sums, glibc_ld_builtins — all bisected to CCC_NO_GDSE).
// Our codegen emits sp-derived access patterns his tracker misclassifies.
// Keeping the conservative bail-on-address-of-sp version: sound by
// construction, and the loop-variant-base hazard his rewrite fixes cannot
// arise here because we never resolve loads through derived bases at all.
//
// ADOPTED from levkropp 1a432a1a (audited): function-scoped analysis. The
// peephole runs on the WHOLE MODULE text (backend/mod.rs), so the old
// whole-buffer scan had two inter-function bugs:
// (a) one address-of-sp anywhere disabled the pass for EVERY function in
//     the module (missed optimization, module-size dependent), and
// (b) the load scan collected slot ranges across all functions, so a load
//     at [sp, #16] in function A kept a dead store to [sp, #16] alive in
//     function B (different frames — pure missed optimization, but also a
//     latent soundness trap should ranges ever be used for forwarding).
// Split at .cfi_endproc boundaries; each frame is analyzed independently.
fn global_dead_store_elimination(lines: &[String], kinds: &mut [LineKind], n: usize) -> bool {
    let mut changed = false;
    let mut start = 0usize;
    for i in 0..n {
        if lines[i].trim().starts_with(".cfi_endproc") {
            changed |= gdse_one_function(lines, kinds, start, i + 1);
            start = i + 1;
        }
    }
    if start < n {
        changed |= gdse_one_function(lines, kinds, start, n);
    }
    changed
}

fn parse_a64_imm(raw: &str) -> Option<i64> {
    let s = raw.split("//").next().unwrap_or(raw).trim();
    if let Some(hex) = s.strip_prefix("-0x").or_else(|| s.strip_prefix("-0X")) {
        i64::from_str_radix(hex, 16).ok().and_then(i64::checked_neg)
    } else if let Some(hex) = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .or_else(|| s.strip_prefix("+0x"))
        .or_else(|| s.strip_prefix("+0X"))
    {
        i64::from_str_radix(hex, 16).ok()
    } else {
        s.parse::<i64>().ok()
    }
}

/// Model `line`'s effect on `sp` relative to function entry (`disp = cur_sp - entry_sp`).
/// Returns `Some((access_disp, next_disp))` when `sp` stays statically known, or
/// `None` if `line` writes `sp` in an unmodelled way (e.g. `mov sp, x29`,
/// `sub sp, sp, x17`, dynamic alloca, or inline asm).
fn step_sp_disp(line: &str, disp: i64) -> Option<(i64, i64)> {
    let t = line.trim();
    if t == OPAQUE_LINE || t.contains('\n') {
        return None;
    }
    if let Some(open) = t.find('[') {
        let addr = &t[open..];
        if addr.starts_with("[sp") {
            if let Some(rest) = addr.strip_prefix("[sp, #") {
                if let Some(close) = rest.find(']') {
                    let after = rest[close + 1..].trim_start();
                    if after.starts_with('!') {
                        let tail = after[1..].split("//").next().unwrap_or("").trim();
                        if !tail.is_empty() {
                            return None;
                        }
                        let off = parse_a64_imm(&rest[..close])?;
                        let new_disp = disp.checked_add(off)?;
                        return Some((new_disp, new_disp));
                    }
                }
            }
            if let Some(rest) = addr.strip_prefix("[sp], #") {
                let off = parse_a64_imm(rest)?;
                let new_disp = disp.checked_add(off)?;
                return Some((disp, new_disp));
            }
        }
    }
    if let Some(rest) = t.strip_prefix("sub ").or_else(|| t.strip_prefix("add ")) {
        let is_sub = t.starts_with("sub ");
        let body = rest.split("//").next().unwrap_or(rest).trim();
        let parts: Vec<&str> = body.split(',').map(str::trim).collect();
        if (parts.len() == 3 || parts.len() == 4) && parts[0] == "sp" && parts[1] == "sp" {
            if let Some(imm_s) = parts[2].strip_prefix('#') {
                let imm = parse_a64_imm(imm_s)?;
                let shift = if parts.len() == 4 {
                    if let Some(sh_s) = parts[3].strip_prefix("lsl").map(str::trim) {
                        let sh_imm = sh_s.strip_prefix('#').and_then(parse_a64_imm)?;
                        if sh_imm == 0 || sh_imm == 12 {
                            sh_imm as u32
                        } else {
                            return None;
                        }
                    } else {
                        return None;
                    }
                } else {
                    0
                };
                let mag = imm.checked_shl(shift)?;
                let delta = if is_sub { mag.checked_neg()? } else { mag };
                let new_disp = disp.checked_add(delta)?;
                return Some((disp, new_disp));
            }
        }
    }
    if a64_writes_sp(t) {
        return None;
    }
    Some((disp, disp))
}

/// Entry-sp-relative displacement (`cur_sp - entry_sp`) at each line index
/// (`disps[i] = Some(d)` is the displacement in effect FOR line `i`'s own
/// accesses). So an instruction referencing `[sp, #N]` reads/writes entry-sp
/// byte `N + d`. `None` indicates lines that were not reached from function
/// entry or belong to a function with unmodellable/conflicting `sp` writes.
///
/// Call argument staging (`sub sp, sp, #N` / `add sp, sp, #N` around the
/// outgoing-args area) lowers `sp` (`disp -= N`), so `[sp, #0]` after `sub sp,
/// sp, #16` resolves to `-16` rather than aliasing `[sp, #16]` (`+16`) before
/// the adjustment, while `[sp, #32]` after `sub sp, sp, #16` resolves to `+16`.
/// Writeback push/pop pairs (`stp`/`str [sp, #-16]!`, `ldp`/`ldr [sp], #16`)
/// adjust `disp` accordingly, and CFG propagation tracks each function's
/// blocks independently so early-return epilogues cannot desynchronize later
/// blocks.
fn sp_displacements(lines: &[String], kinds: &[LineKind], n: usize) -> Vec<Option<i64>> {
    let mut disps = vec![None; n];
    if n == 0 {
        return disps;
    }

    let has_cfi = (0..n)
        .any(|i| kinds[i] == LineKind::Directive && lines[i].trim().contains(".cfi_startproc"));
    let mut funcs: Vec<(usize, usize)> = Vec::new();
    if has_cfi {
        let mut start = None;
        for i in 0..n {
            let t = lines[i].trim();
            if kinds[i] == LineKind::Directive && t.contains(".cfi_startproc") {
                if let Some(s) = start.replace(i) {
                    funcs.push((s, i));
                }
            } else if kinds[i] == LineKind::Directive && t.contains(".cfi_endproc") {
                if let Some(s) = start.take() {
                    funcs.push((s, i + 1));
                }
            }
        }
        if let Some(s) = start {
            funcs.push((s, n));
        }
    } else {
        let is_fn_label = |i: usize| {
            kinds[i] == LineKind::Label
                && label_name(&lines[i]).is_some_and(|name| {
                    !name.starts_with('.') && !name.bytes().all(|b| b.is_ascii_digit())
                })
        };
        let mut cur_start = 0usize;
        let mut saw_any = false;
        for i in 0..n {
            if is_fn_label(i) {
                if i > cur_start && saw_any {
                    funcs.push((cur_start, i));
                }
                cur_start = i;
                saw_any = true;
            } else if !matches!(kinds[i], LineKind::Nop | LineKind::Directive) {
                saw_any = true;
            }
        }
        if cur_start < n && saw_any {
            funcs.push((cur_start, n));
        }
    }

    for (f_start, f_end) in funcs {
        let mut labels: FxHashMap<&str, usize> = FxHashMap::default();
        for k in f_start..f_end {
            if kinds[k] == LineKind::Label {
                if let Some(name) = label_name(&lines[k]) {
                    labels.insert(name, k);
                }
            }
        }
        let mut entry_disp: Vec<Option<i64>> = vec![None; f_end - f_start];
        let mut worklist: Vec<(usize, i64)> = vec![(f_start, 0)];
        let mut poison = false;

        'walk: while let Some((mut k, mut cur_disp)) = worklist.pop() {
            while k < f_end {
                if matches!(kinds[k], LineKind::Nop | LineKind::Directive) {
                    k += 1;
                    continue;
                }
                if let Some(prev) = entry_disp[k - f_start] {
                    if prev != cur_disp {
                        poison = true;
                        break 'walk;
                    }
                    break;
                }
                entry_disp[k - f_start] = Some(cur_disp);
                if kinds[k] == LineKind::Label {
                    disps[k] = Some(cur_disp);
                    k += 1;
                    continue;
                }
                let Some((line_disp, next_disp)) = step_sp_disp(&lines[k], cur_disp) else {
                    poison = true;
                    break 'walk;
                };
                disps[k] = Some(line_disp);
                cur_disp = next_disp;

                match kinds[k] {
                    LineKind::Ret => break,
                    LineKind::Branch => {
                        let bt = lines[k].trim();
                        if bt.starts_with("br ") {
                            poison = true;
                            break 'walk;
                        }
                        if let Some(tgt) = branch_target(&lines[k]) {
                            if let Some(&t_idx) = labels.get(tgt) {
                                worklist.push((t_idx, cur_disp));
                            } else {
                                poison = true;
                                break 'walk;
                            }
                        }
                        break;
                    }
                    LineKind::CondBranch | LineKind::CmpBranch => {
                        if let Some(tgt) = range_limited_branch_target(&lines[k], kinds[k]) {
                            if let Some(&t_idx) = labels.get(tgt) {
                                worklist.push((t_idx, cur_disp));
                            } else if tgt.starts_with('.') {
                                poison = true;
                                break 'walk;
                            }
                        }
                    }
                    _ => {}
                }
                k += 1;
            }
        }

        if poison {
            disps[f_start..f_end].fill(None);
        }
    }

    disps
}

/// How an instruction that names a `[sp, ...]` slot touches it.
#[derive(Debug, PartialEq, Eq)]
enum FrameAccess {
    /// Reads this many bytes from the slot.
    Load(i32),
    /// Writes the slot and reads nothing from memory.
    Store,
    /// Anything else -- vector structure loads, exclusives, atomics,
    /// prefetches: unsized, so every store stays.
    Unknown,
}

fn frame_access_bytes(line: &str) -> FrameAccess {
    let mut words = line.split_whitespace();
    let mnem = words.next().unwrap_or("");
    let reg_bytes = match words.next().and_then(|r| r.bytes().next()) {
        Some(b'x' | b'd') => 8,
        Some(b'w' | b's') => 4,
        Some(b'q') => 16,
        Some(b'h') => 2,
        Some(b'b') => 1,
        _ => 0,
    };
    match mnem {
        "ldr" | "ldur" if reg_bytes > 0 => FrameAccess::Load(reg_bytes),
        "ldp" | "ldnp" if reg_bytes > 0 => FrameAccess::Load(2 * reg_bytes),
        "ldrb" | "ldurb" | "ldrsb" | "ldursb" => FrameAccess::Load(1),
        "ldrh" | "ldurh" | "ldrsh" | "ldursh" => FrameAccess::Load(2),
        "ldrsw" | "ldursw" => FrameAccess::Load(4),
        "ldpsw" => FrameAccess::Load(8),
        // Plain and release stores only: `stadd`/`stset`... are atomic
        // read-modify-writes despite the prefix.
        "str" | "stur" | "stp" | "stnp" | "strb" | "strh" | "sturb" | "sturh" | "stlr"
        | "stlrb" | "stlrh" => FrameAccess::Store,
        _ => FrameAccess::Unknown,
    }
}

fn gdse_one_function(lines: &[String], kinds: &mut [LineKind], start: usize, end: usize) -> bool {
    let mut changed = false;
    // Safety check: if any instruction takes the address of sp (e.g., `add xN, sp, #off`),
    // stack slots could be accessed through pointers, so we must not eliminate any stores.
    // This is conservative but sound — it prevents miscompilation when arrays or structs
    // are allocated on the stack and passed by pointer to callees.
    for i in start..end {
        if kinds[i] == LineKind::Nop {
            continue;
        }
        let trimmed = lines[i].trim();
        // Check for address-of-sp patterns:
        // - `add xN, sp, #offset` (common for array/struct address)
        // - `mov xN, sp` (copying stack pointer)
        // - `sub xN, sp, #N` (stack address computation)
        if (trimmed.starts_with("add ") || trimmed.starts_with("sub ")) && trimmed.contains(", sp,")
        {
            return false;
        }
        if trimmed.starts_with("mov ") && trimmed.contains(", sp") {
            // Check it's actually "mov xN, sp" not "mov sp, xN"
            if let Some(rest) = trimmed.strip_prefix("mov ") {
                if let Some((_, src)) = rest.split_once(", ") {
                    if src.trim() == "sp" {
                        return false;
                    }
                }
            }
        }
    }

    // Offsets are resolved through the shared sp-displacement model: a
    // `[sp, #N]` access inside an `sub sp` staging window reads frame byte
    // N + disp, not N (see sp_displacements for the miscompile history).
    // Note: pass `start..end` slice if no function boundary precedes `start`,
    // or full `[0..end]` because `sp_displacements` splits functions internally.
    let disps = sp_displacements(lines, kinds, end);
    if (start..end).any(|i| {
        kinds[i] != LineKind::Nop
            && kinds[i] != LineKind::Directive
            && disps[i].is_none()
            && (matches!(
                kinds[i],
                LineKind::LoadSp { .. } | LineKind::LoadswSp { .. } | LineKind::StoreSp { .. }
            ) || lines[i].contains("[sp"))
    }) {
        return false;
    }

    // Phase 1: Collect all (offset, size) byte ranges that are loaded from,
    // in ENTRY-sp-relative frame coordinates (raw offset + current sp disp).
    // We must use byte-range overlap (not exact offset match) because a wide
    // store (e.g. `str x` at offset 16, 8 bytes) can be partially read by a
    // narrower load at a different offset (e.g. `ldr w` at offset 20, 4 bytes).
    let mut loaded_ranges: Vec<(i32, i32)> = Vec::new(); // (offset, size)
    for i in start..end {
        if kinds[i] == LineKind::Nop {
            continue;
        }
        let Some(sp_disp) = disps[i] else {
            continue;
        };
        let push_load = |off: i64, size: i32, out: &mut Vec<(i32, i32)>| {
            if let Ok(off) = i32::try_from(off) {
                out.push((off, size));
            }
        };
        match kinds[i] {
            LineKind::LoadSp {
                offset, is_word, ..
            } => {
                let size = if is_word { 4 } else { 8 };
                push_load(offset as i64 + sp_disp, size, &mut loaded_ranges);
            }
            LineKind::LoadswSp { offset, .. } => {
                push_load(offset as i64 + sp_disp, 4, &mut loaded_ranges);
            }
            _ => {
                // Check for loads in Other instructions (e.g., ldp, ldrb, ldrh, etc.)
                let trimmed = lines[i].trim();
                // Writeback forms move sp themselves (already tracked above);
                // their raw offset is pre/post-adjustment — skip classification.
                if trimmed.contains("]!") || trimmed.contains("], #") {
                    continue;
                }
                if !trimmed.contains("[sp") {
                    continue;
                }
                // The census must be complete -- a store whose only reader
                // it misses is deleted -- so every access is sized by its
                // mnemonic and register class.  `ldr q0` reads 16 bytes (it
                // was counted as 8, so `str x1, [sp, #24]` feeding the high
                // half of a binary128 or vector reload looked dead), and an
                // access it cannot size (ld1, ldxr, ldadd, a register
                // offset, ...) keeps every store of the function.
                let load_size = match frame_access_bytes(trimmed) {
                    FrameAccess::Load(bytes) => bytes,
                    FrameAccess::Store => continue,
                    FrameAccess::Unknown => return false,
                };
                match extract_sp_offset(trimmed) {
                    Some(off) => push_load(off as i64 + sp_disp, load_size, &mut loaded_ranges),
                    None => return false,
                }
            }
        }
    }

    // Phase 2: Remove stores whose byte range does not overlap any load range.
    // Stores use the same displacement-adjusted coordinates as the loads.
    for i in start..end {
        if kinds[i] == LineKind::Nop {
            continue;
        }
        let Some(sp_disp) = disps[i] else {
            continue;
        };
        if let LineKind::StoreSp {
            offset, is_word, ..
        } = kinds[i]
        {
            let store_size = if is_word { 4 } else { 8 };
            if let Ok(store_off) = i32::try_from(offset as i64 + sp_disp) {
                let overlaps_any_load = loaded_ranges.iter().any(|&(load_off, load_sz)| {
                    // Two ranges [a, a+as) and [b, b+bs) overlap iff a < b+bs && b < a+as
                    store_off < load_off + load_sz && load_off < store_off + store_size
                });
                if !overlaps_any_load {
                    kinds[i] = LineKind::Nop;
                    changed = true;
                }
            }
        }
    }
    changed
}

/// Parse `[xN]`, `[xN, #k]` (no writeback) into (base register, offset).
fn parse_base_addr(inner_bracketed: &str) -> Option<(u8, i32)> {
    let inner = inner_bracketed.strip_prefix('[')?;
    let inner = inner.split_once(']').map(|(h, _)| h).unwrap_or(inner);
    let (base, off) = match inner.split_once(", ") {
        Some((b, o)) => (b.trim(), o.trim().strip_prefix('#')?.parse::<i32>().ok()?),
        None => (inner.trim(), 0),
    };
    let b = parse_reg(base);
    (b < 29).then_some((b, off))
}

/// Maintain the sp-derived base-register map for one line of text:
/// `add/sub xN, sp, #k` creates, `mov` copies or ends a lineage, `add/sub`
/// on a base adjusts or derives, calls end caller-saved lineages, and any
/// other write of a tracked register ends its lineage.
fn track_sp_bases(line: &str, kind: LineKind, base_off: &mut FxHashMap<u8, i32>) {
    let t = line.trim();
    if let Some(rest) = t.strip_prefix("add ").or_else(|| t.strip_prefix("sub ")) {
        let neg = t.starts_with("sub ");
        if let Some((dst_s, srcs)) = rest.split_once(", ") {
            if let Some((src_s, imm_s)) = srcs.split_once(", ") {
                let dst = parse_reg(dst_s.trim());
                let src = parse_reg(src_s.trim());
                let imm = imm_s
                    .trim()
                    .strip_prefix('#')
                    .and_then(|v| v.parse::<i32>().ok());
                if let Some(imm) = imm {
                    let signed = if neg { -imm } else { imm };
                    if src_s.trim() == "sp" && dst < 29 {
                        base_off.insert(dst, signed);
                        return;
                    }
                    if let Some(&off) = base_off.get(&src) {
                        if dst < 29 {
                            base_off.insert(dst, off + signed);
                        }
                    }
                }
            }
        }
    } else if let Some(rest) = t.strip_prefix("mov ") {
        if let Some((dst_s, src_s)) = rest.split_once(", ") {
            let (dst_s, src_s) = (dst_s.trim(), src_s.trim());
            let dst = parse_reg(dst_s);
            if src_s == "sp" {
                if dst < 29 {
                    base_off.insert(dst, 0);
                }
                return;
            }
            let src = parse_reg(src_s);
            if let Some(&off) = base_off.get(&src) {
                if dst < 29 {
                    base_off.insert(dst, off);
                }
            } else if dst < 29 {
                // mov xN, <non-base>: clobbered, lineage ends.
                base_off.remove(&dst);
            }
        }
    }
    // Calls clobber caller-saved registers: end those lineages.
    if kind == LineKind::Call {
        base_off.retain(|&r, _| r >= 19);
        return;
    }
    let mut dead = Vec::new();
    for &b in base_off.keys() {
        if gp_reg_written_broad(line, b) || written_gp_register(line, kind) == Some(b) {
            dead.push(b);
        }
    }
    for b in dead {
        base_off.remove(&b);
    }
}

/// Extract the numeric offset from an instruction containing `[sp, #N]` or `[sp]`.
fn extract_sp_offset(line: &str) -> Option<i32> {
    if let Some(start) = line.find("[sp") {
        let rest = &line[start..];
        if rest.starts_with("[sp]") {
            return Some(0);
        }
        if rest.starts_with("[sp, #") {
            let num_start = start + 6; // skip "[sp, #"
            let after = &line[num_start..];
            if let Some(end) = after.find(']') {
                return after[..end].parse::<i32>().ok();
            }
        }
    }
    None
}

/// Loop rotation: convert header-tested loops into bottom-tested loops.
///
/// ```text
/// .Lhdr:                      .Lhdr:                 (guard, runs once)
///     cmp a, b                    cmp a, b
///     b.cc .Lbody                 b.cc .Lbody
/// .Lskip:                       .Lskip:
///     b .Lexit                    b .Lexit
/// .Lbody:            →          .Lbody:
///     <body>                      <body>
///     b .Lhdr                     cmp a, b           (duplicated test)
///                                 b.cc .Lbody        (one branch per iteration)
///                                 b .Lskip           (taken once, on exit)
/// ```
///
/// Saves one unconditional branch per iteration. Sound because every register
/// the header test reads is live throughout the loop (it is read again next
/// iteration), so it is never clobbered by unrelated assignments, and loop
/// phis have already been updated to the next iteration's value at the latch
/// (backedge phi copies are emitted at the end of the latch, before the
/// backedge branch this pass replaces).
fn rotate_simple_loops(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    let mut changed = false;
    for i in 0..n {
        if kinds[i] != LineKind::Branch {
            continue;
        }
        let Some(header_target) = branch_target(lines[i].trim_start()) else {
            continue;
        };
        // Find the header label earlier in the text (a backward branch).
        let header_label = format!("{}:", header_target);
        let mut header_pos = None;
        for l in 0..i {
            if kinds[l] == LineKind::Label && lines[l].trim() == header_label {
                header_pos = Some(l);
                break;
            }
        }
        let Some(h) = header_pos else {
            continue;
        };

        // Single backedge only: this must be the one and only `b .Lhdr`.
        let backedge_count = (0..n)
            .filter(|&j| {
                kinds[j] == LineKind::Branch
                    && branch_target(lines[j].trim_start()) == Some(header_target)
            })
            .count();
        if backedge_count != 1 {
            continue;
        }

        // Collect the header setup: pure instructions after the label (moves,
        // compares, plain loads), ending in a conditional branch -- `b.cc`
        // after a compare, or a `cbz`/`cbnz` of a register.  A load is as
        // duplicable as a move: the copy at the latch runs exactly where the
        // next iteration's header would, after the same body, so it reads
        // the same memory, and the header still runs once per iteration plus
        // once on exit -- the same dynamic access sequence, so even a
        // volatile access keeps its count and order.
        let mut setup: Vec<usize> = Vec::new();
        let mut pos = h + 1;
        let mut cj = None;
        while pos < i {
            if kinds[pos] == LineKind::Nop {
                pos += 1;
                continue;
            }
            match kinds[pos] {
                LineKind::CondBranch => {
                    cj = Some(pos);
                    break;
                }
                LineKind::CmpBranch
                    if matches!(lines[pos].split_whitespace().next(), Some("cbz" | "cbnz")) =>
                {
                    cj = Some(pos);
                    break;
                }
                LineKind::Compare
                | LineKind::Move { .. }
                | LineKind::MoveImm { .. }
                | LineKind::MoveWide { .. }
                | LineKind::Sxtw { .. }
                | LineKind::LoadSp { .. }
                | LineKind::LoadswSp { .. }
                | LineKind::LoadPairSp { .. } => {
                    setup.push(pos);
                    if setup.len() > 3 {
                        break;
                    }
                    pos += 1;
                }
                _ if rotatable_header_load(&lines[pos]) => {
                    setup.push(pos);
                    if setup.len() > 3 {
                        break;
                    }
                    pos += 1;
                }
                _ => break,
            }
        }
        let Some(cj_pos) = cj else { continue };
        let cmp_branch = kinds[cj_pos] == LineKind::CmpBranch;

        // No calls, returns, or indirect branches inside the loop, and no
        // compare-and-branch but the header's own (their reach is the
        // conditional branch's, but the rotated copy is only built for the
        // header).
        let mut bad = false;
        for j in h..=i {
            match kinds[j] {
                LineKind::Ret | LineKind::Call => {
                    bad = true;
                    break;
                }
                LineKind::CmpBranch if j != cj_pos => {
                    bad = true;
                    break;
                }
                _ => {
                    let t = lines[j].trim_start();
                    if t.starts_with("br ") || t.starts_with("blr ") {
                        bad = true;
                        break;
                    }
                }
            }
        }
        if bad || setup.len() > 3 {
            continue;
        }
        if cmp_branch {
            if rotate_cmp_branch_header(lines, kinds, n, (h, cj_pos, i), &setup) {
                changed = true;
            }
            continue;
        }
        if setup.is_empty() {
            continue;
        }
        // The compare must be the last setup instruction: it sets the flags
        // the conditional branch consumes (moves/loads don't touch flags).
        if setup.last().is_none_or(|&s| kinds[s] != LineKind::Compare) {
            continue;
        }

        // The conditional branch gives the loop-back condition and body target.
        let Some((cc, body_target)) = cond_branch_parts(lines[cj_pos].trim_start()) else {
            continue;
        };
        // The body target must be a label inside the loop, after the cond branch.
        let body_label = format!("{}:", body_target);
        let body_found = ((cj_pos + 1)..=i)
            .any(|l| kinds[l] == LineKind::Label && lines[l].trim() == body_label);
        if !body_found {
            continue;
        }

        // The exit target is the first label after the cond branch: the
        // not-taken path of the header guard (typically the .Lskip trampoline
        // or the exit block itself).
        let mut exit_target = None;
        for l in (cj_pos + 1)..n {
            if kinds[l] == LineKind::Nop {
                continue;
            }
            if kinds[l] == LineKind::Label {
                exit_target = label_name(lines[l].trim());
            }
            break;
        }
        let Some(exit_lbl) = exit_target else {
            continue;
        };
        if exit_lbl == body_target || exit_lbl == header_target {
            continue;
        }

        // Build the rotated latch: setup copy + cond branch to body + exit.
        let mut repl = String::new();
        for &s in &setup {
            repl.push_str(&lines[s]);
            repl.push('\n');
        }
        repl.push_str(&format!("    b.{} {}", cc, body_target));
        repl.push('\n');
        repl.push_str(&format!("    b {}", exit_lbl));
        lines[i] = repl;
        // The slot now holds a multi-line sequence; keep branch passes from
        // re-examining it (its embedded branches are final).
        kinds[i] = LineKind::Other;
        changed = true;
    }
    changed
}

/// A load a rotated header may duplicate: a plain single-register load
/// (`ldr`/`ldrb`/`ldrh`/`ldrsb`/`ldrsh`/`ldrsw`) from a bracketed address
/// with no writeback.  Exclusive, acquire and pair loads are not plain.
fn rotatable_header_load(line: &str) -> bool {
    let t = line.trim();
    let Some((m, ops)) = t.split_once(char::is_whitespace) else {
        return false;
    };
    matches!(m, "ldr" | "ldrb" | "ldrh" | "ldrsb" | "ldrsh" | "ldrsw")
        && ops.contains('[')
        && classify_implicit_operands_a64(t).1 == 0
}

/// `rotate_simple_loops` for a header ending in `cbz`/`cbnz r, L` at
/// `cj` (the loop spans `h..=i`, `i` being its only `b .Lhdr`).  Either the
/// branch enters the body (`L` a label inside the loop; the fall-through is
/// the exit) or it leaves (`L` outside; the fall-through, which must start
/// with a label, is the body).  The latch's `b .Lhdr` becomes the setup
/// copy, the branch back into the body (inverted in the second form) and
/// `b <exit>` -- one branch per iteration instead of two.
fn rotate_cmp_branch_header(
    lines: &mut [String],
    kinds: &mut [LineKind],
    n: usize,
    (h, cj, i): (usize, usize, usize),
    setup: &[usize],
) -> bool {
    let Some((m, ops)) = lines[cj].trim().split_once(char::is_whitespace) else {
        return false;
    };
    let Some((reg, target)) = ops.split_once(',') else {
        return false;
    };
    let (m, reg, target) = (
        m.to_string(),
        reg.trim().to_string(),
        target.trim().to_string(),
    );
    let label_at = |name: &str, lo: usize, hi: usize| {
        (lo..hi).any(|l| kinds[l] == LineKind::Label && label_name(lines[l].trim()) == Some(name))
    };
    // The first label after the branch: the fall-through block.
    let fall = ((cj + 1)..n)
        .find(|&l| kinds[l] != LineKind::Nop)
        .filter(|&l| kinds[l] == LineKind::Label)
        .and_then(|l| label_name(lines[l].trim()).map(str::to_string));
    let Some(fall) = fall else {
        return false;
    };
    let header = label_name(lines[h].trim()).map(str::to_string);
    let (back_m, body, exit) = if label_at(&target, cj + 1, i + 1) {
        // Enters the body when taken; the fall-through leaves.
        if label_at(&fall, cj + 1, i + 1) {
            return false;
        }
        (m.clone(), target.clone(), fall)
    } else {
        // Leaves when taken; the fall-through is the body.
        if !label_at(&fall, cj + 1, i + 1) || label_at(&target, h, i + 1) {
            return false;
        }
        let inverse = if m == "cbz" { "cbnz" } else { "cbz" };
        (inverse.to_string(), fall, target.clone())
    };
    if Some(&exit) == header.as_ref() || exit == body {
        return false;
    }
    let mut repl = String::new();
    for &s in setup {
        repl.push_str(&lines[s]);
        repl.push('\n');
    }
    repl.push_str(&format!("    {back_m} {reg}, {body}\n    b {exit}"));
    lines[i] = repl;
    kinds[i] = LineKind::Other;
    true
}

// ── Loop-carried store sinking ───────────────────────────────────────────────
//
// The slot-home discipline gives every SSA value a mandatory stack slot, so a
// loop-carried value is stored to its slot once per iteration even when
// nothing in the loop ever loads the slot back (the value stays live in a
// register; the slot is only read after the loop).  Sink such a store to the
// loop's fall-through exit:
//
//     .Lbody:                       .Lbody:
//       ...                           ...
//       str x0, [sp, #24]   -->       ...            (store removed)
//       ...                           ...
//       b.le .Lbody                   b.le .Lbody
//       b .Lexit                      str x0, [sp, #24]  (stored once)
//                                     b .Lexit
//
// Soundness conditions (all checked below): the slot is not otherwise
// referenced inside the loop, this is the only store to it, every path from
// the loop head to the fall-through exit executes the store (no labels or
// exiting branches between the head and the store, no labels between the
// store and the backedge), the only exit is the fall-through past the
// backedge, and the stored register is not rewritten between the store and
// the backedge.  Then the register holds the last-stored value at the exit,
// so storing it there once produces the same slot contents as the original.

/// Register number of a scalar register operand (`w0`/`x19`/`d24`/`s3` →
/// 0/19/24/3).  The class is ignored: a match on the number alone is a
/// conservative clobber indication.
fn reg_operand_num(op: &str) -> Option<u8> {
    let op = op.trim();
    let rest = op.strip_prefix(|c| matches!(c, 'w' | 'x' | 'd' | 's' | 'q' | 'b' | 'h'))?;
    rest.parse::<u8>().ok().filter(|&n| n <= 30)
}

/// Does this instruction write a register with the given number?
/// Conservative: the first operand (and the second for `ldp`) counts as a
/// destination for everything that is not a store, compare, or branch.
// ── Zero-store via wzr/xzr (levkropp 86b34508, audited port) ────────────────
//
// Storing a literal zero goes through a materialization: `mov x0, #0` then
// `strb w0, [x9]`. The zero register does it for free: `strb wzr, [x9]`.
// The mov is left for dead-move elimination (it may have other readers).
// Audit deltas vs his version: dst < 29 (his `<= 30` admitted the frame
// pointer and link register as tracked zero sources — sound but absurd,
// and x29-relative rewrites deserve no code path); everything else
// verified line-by-line (store-operand-only rewrite keeps a zr_reg BASE
// untouched, movn excluded as -1, multi-line slots skipped, scan stops at
// the first barrier/clobber/load).
fn fold_zero_stores(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    let mut changed = false;
    for i in 0..n {
        let zr_reg = match kinds[i] {
            LineKind::MoveImm { dst } | LineKind::MoveWide { dst } if dst < 29 => {
                let t = lines[i].trim();
                // movn #0 is -1, not zero; symbol operands fail the parse.
                if t.starts_with("movn") || lines[i].contains('\n') {
                    continue;
                }
                let zero = t
                    .rsplit_once(", ")
                    .and_then(|(_, imm)| imm.trim().strip_prefix('#'))
                    .is_some_and(|v| v.parse::<i64>() == Ok(0));
                if zero {
                    dst
                } else {
                    continue;
                }
            }
            _ => continue,
        };
        let (xname, wname) = (xreg_name(zr_reg), wreg_name(zr_reg));
        // Rewrite the value operand of the next store that reads R, stopping
        // at the first barrier, rewrite of R, or other memory op.
        for j in (i + 1)..n {
            match kinds[j] {
                LineKind::Nop => continue,
                LineKind::Move { .. }
                | LineKind::MoveImm { .. }
                | LineKind::MoveWide { .. }
                | LineKind::Alu
                | LineKind::Compare => {
                    if instr_clobbers_reg(lines[j].trim_start(), zr_reg) {
                        break;
                    }
                    continue;
                }
                LineKind::StoreSp { .. } | LineKind::MemOther | LineKind::StorePairSp => {
                    let t = lines[j].trim_start().to_string();
                    if !(t.starts_with("str") || t.starts_with("stp")) {
                        break; // a load under MemOther: stop
                    }
                    if let Some((mnem, rest)) = t.split_once(' ') {
                        if let Some((first, suffix)) = rest.split_once(',') {
                            let first = first.trim();
                            let zr = if first == xname {
                                "xzr"
                            } else if first == wname {
                                "wzr"
                            } else {
                                break;
                            };
                            lines[j] = format!("    {} {},{}", mnem, zr, suffix);
                            kinds[j] = classify_line(&lines[j]);
                            changed = true;
                        }
                    }
                    break;
                }
                _ => break,
            }
        }
    }
    changed
}

fn instr_clobbers_reg(trimmed: &str, num: u8) -> bool {
    let mut it = trimmed.splitn(2, char::is_whitespace);
    let mnem = it.next().unwrap_or("");
    let ops = it.next().unwrap_or("");
    if ops.is_empty() {
        return false; // labels, directives, ret, bare branches
    }
    // Architectural implicit writes decide first: a pre/post-indexed base
    // register is rewritten even by the store/load mnemonics excluded
    // below (`strb w12, [x9], #1` clobbers x9 — the store exclusion is
    // only correct for the DATA operand), and bl/blr link through x30.
    if implicitly_writes_a64(trimmed, num) {
        return true;
    }
    // Stores and comparisons have no register destination (modulo the
    // writeback handled above).
    if mnem.starts_with("st")
        || mnem.starts_with("cmp")
        || mnem.starts_with("cmn")
        || mnem.starts_with("tst")
        || mnem.starts_with("fcmp")
    {
        return false;
    }
    // Branches never write a register — except the linking ones, whose
    // x30 write was reported by the oracle above.
    if mnem == "b"
        || mnem.starts_with("b.")
        || mnem == "br"
        || mnem == "cbz"
        || mnem == "cbnz"
        || mnem == "tbz"
        || mnem == "tbnz"
    {
        return false;
    }
    if mnem == "bl" || mnem == "blr" {
        // The target operand is a pure read (blr) or a symbol (bl).
        return false;
    }
    let mut operands = ops.split(", ");
    if let Some(first) = operands.next() {
        if reg_operand_num(first) == Some(num) {
            return true;
        }
    }
    if mnem == "ldp" {
        if let Some(second) = operands.next() {
            if reg_operand_num(second) == Some(num) {
                return true;
            }
        }
    }
    false
}

/// Parse `str <reg>, [sp, #off]` for scalar regs (w/x/s/d) → (reg_num, offset).
fn parse_sp_store_any(trimmed: &str) -> Option<(u8, i32)> {
    let rest = trimmed.strip_prefix("str ")?;
    let (reg_str, addr) = rest.split_once(", ")?;
    let num = reg_operand_num(reg_str)?;
    let off = parse_sp_offset(addr.trim())?;
    Some((num, off))
}

/// Byte size of a scalar `str` register operand (w/s=4, x/d=8).
fn store_reg_size(trimmed: &str) -> Option<u32> {
    let rest = trimmed.strip_prefix("str ")?;
    let (reg_str, _) = rest.split_once(", ")?;
    let r = reg_str.trim();
    if r.starts_with('w') || r.starts_with('s') {
        Some(4)
    } else if r.starts_with('x') || r.starts_with('d') {
        Some(8)
    } else {
        None
    }
}

// ── Overwritten store elimination ────────────────────────────────────────────
//
// Local dead-store peephole: `str R, [sp, #off]` followed by another store to
// the same slot with no intervening read (and no label, branch, call, or
// unknown memory op between). The first store is dead. This is the store
// analog of eliminate_overwritten_moves and catches cases the global DSE
// misses when it bails on a whole function due to one escaped frame pointer.
fn eliminate_overwritten_stores(lines: &[String], kinds: &mut [LineKind], n: usize) -> bool {
    if std::env::var("CCC_NO_STORE_DSE").is_ok() {
        return false;
    }
    // "Same slot" means the same FRAME BYTE, not the same textual offset: the
    // outgoing-args staging window (`sub sp, sp, #N` ... `add sp, sp, #N`)
    // reuses small offsets for call arguments, and a write there must never
    // retire an entry-frame store at the same raw offset (see
    // sp_displacements for the miscompile history). Unmodellable sp writes
    // disable affected functions via `None` displacements.
    let disps = sp_displacements(lines, kinds, n);
    let mut changed = false;
    for i in 0..n {
        let LineKind::StoreSp {
            offset: off_i,
            is_word: word_i,
            ..
        } = kinds[i]
        else {
            continue;
        };
        let Some(disp_i) = disps[i] else {
            continue;
        };
        let size_i = if word_i { 4u32 } else { 8 };
        let eff_i = off_i as i64 + disp_i;
        let mut j = i + 1;
        let mut steps = 0;
        while j < n && steps < 40 {
            steps += 1;
            if lines[j].contains('\n') {
                break; // multi-line slot may hide memory ops
            }
            match kinds[j] {
                LineKind::Nop => {
                    j += 1;
                    continue;
                }
                LineKind::StoreSp {
                    offset: off_j,
                    is_word: word_j,
                    ..
                } => {
                    let Some(disp_j) = disps[j] else {
                        break;
                    };
                    let size_j = if word_j { 4u32 } else { 8 };
                    let eff_j = off_j as i64 + disp_j;
                    if eff_j == eff_i && size_j >= size_i {
                        // Fully overwritten with no intervening read.
                        kinds[i] = LineKind::Nop;
                        changed = true;
                    }
                    if eff_j < eff_i + size_i as i64 && eff_i < eff_j + size_j as i64 {
                        break; // overlapping store: stop either way
                    }
                    j += 1;
                    continue;
                }
                LineKind::LoadSp {
                    offset: off_j,
                    is_word: word_j,
                    ..
                } => {
                    let Some(disp_j) = disps[j] else {
                        break;
                    };
                    let size_j = if word_j { 4u32 } else { 8 };
                    let eff_j = off_j as i64 + disp_j;
                    if eff_j < eff_i + size_i as i64 && eff_i < eff_j + size_j as i64 {
                        break; // reads our slot (or overlaps it)
                    }
                    j += 1;
                    continue;
                }
                LineKind::LoadswSp { offset: off_j, .. } => {
                    let Some(disp_j) = disps[j] else {
                        break;
                    };
                    let eff_j = off_j as i64 + disp_j;
                    if eff_j < eff_i + size_i as i64 && eff_i < eff_j + 4 {
                        break;
                    }
                    j += 1;
                    continue;
                }
                // Straight-line, non-memory instructions are transparent
                // unless they mutate sp in an unmodellable way.
                LineKind::Move { .. }
                | LineKind::MoveImm { .. }
                | LineKind::MoveWide { .. }
                | LineKind::Sxtw { .. }
                | LineKind::Compare
                | LineKind::Alu => {
                    if disps[j].is_none() {
                        break;
                    }
                    j += 1;
                    continue;
                }
                // Labels, branches, calls, pair/unknown memory ops, anything
                // else: stop. `Other` covers unknown instructions that might
                // touch memory, so it stops the scan too.
                _ => break,
            }
        }
    }
    changed
}

/// Branch target label of a (sub-)line, for plain/conditional/compare branches.
fn any_branch_target(trimmed: &str) -> Option<&str> {
    if let Some(rest) = trimmed.strip_prefix("b ") {
        let t = rest.trim();
        if t.starts_with('.') {
            return Some(t);
        }
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("b.") {
        if let Some((_, t)) = rest.split_once(' ') {
            let t = t.trim();
            if t.starts_with('.') {
                return Some(t);
            }
        }
        return None;
    }
    for p in ["cbz ", "cbnz ", "tbz ", "tbnz "] {
        if trimmed.starts_with(p) {
            if let Some((_, t)) = trimmed.rsplit_once(", ") {
                let t = t.trim();
                if t.starts_with('.') {
                    return Some(t);
                }
            }
        }
    }
    None
}

fn sink_loop_carried_stores(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    if std::env::var("CCC_NO_STORE_SINK").is_ok() {
        return false;
    }
    // Flatten to virtual sub-lines: rotation leaves multi-line slots whose
    // embedded latch branches this pass must still see.
    let mut v: Vec<(usize, usize, String)> = Vec::new(); // (slot, sub_idx, text)
    for i in 0..n {
        if kinds[i] == LineKind::Nop {
            continue;
        }
        for (si, sub) in lines[i].split('\n').enumerate() {
            let t = sub.trim();
            if !t.is_empty() {
                v.push((i, si, t.to_string()));
            }
        }
    }
    let nv = v.len();
    // Label name -> virtual index.
    let mut labels: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for (vi, (_, _, t)) in v.iter().enumerate() {
        if let Some(name) = t.strip_suffix(':') {
            labels.insert(name, vi);
        }
    }
    // Find loop regions: a conditional backward branch ends a bottom-tested
    // loop whose exit is the fall-through past the branch.
    let mut regions: Vec<(usize, usize)> = Vec::new(); // (head vi, backedge vi)
    for vj in 0..nv {
        let t = &v[vj].2;
        let conditional = t.starts_with("b.")
            || t.starts_with("cbz ")
            || t.starts_with("cbnz ")
            || t.starts_with("tbz ")
            || t.starts_with("tbnz ");
        if !conditional {
            continue;
        }
        let Some(target) = any_branch_target(t) else {
            continue;
        };
        let Some(&vi) = labels.get(target) else {
            continue;
        };
        if vi < vj {
            regions.push((vi, vj));
        }
    }
    // Largest regions first: sink each store as far out as possible.
    regions.sort_by_key(|&(h, j)| std::cmp::Reverse(j - h));

    let mut sunk_slot: Vec<bool> = vec![false; n];
    // (store slot, store text, backedge slot, backedge sub_idx)
    let mut edits: Vec<(usize, String, usize, usize)> = Vec::new();
    let mut func_escaped_cache: FxHashMap<usize, bool> = FxHashMap::default();

    for &(h, j) in &regions {
        // Function-wide stack-escape guard: an sp-derived pointer materialized
        // in the preheader BEFORE `h` (e.g. LICM-hoisted `add x10, sp, #280`)
        // can read or write the slot inside `h..=j` via `[x10]` without any
        // textual `[sp, #280]` token inside the loop.  Check the entire
        // enclosing function for unmodeled/escaped `sp` or `x29` uses.
        let func_start_slot = {
            let mut k = v[h].0;
            while k > 0 && !is_function_boundary(&lines[k]) {
                k -= 1;
            }
            k
        };
        let func_escaped = if let Some(&cached) = func_escaped_cache.get(&func_start_slot) {
            cached
        } else {
            let mut func_end_slot = v[j].0 + 1;
            while func_end_slot < n && !is_function_boundary(&lines[func_end_slot]) {
                func_end_slot += 1;
            }
            let escaped = (func_start_slot..func_end_slot).any(|slot_idx| {
                kinds[slot_idx] != LineKind::Nop
                    && sp_byte_ranges_in_line(&lines[slot_idx]).is_none()
            });
            func_escaped_cache.insert(func_start_slot, escaped);
            escaped
        };
        if func_escaped {
            continue;
        }

        // Region-level hazards: calls, returns, computed jumps, SP adjustments,
        // or branches to unknown labels.
        let mut region_bad = false;
        for p in h..=j {
            let t = &v[p].2;
            if a64_writes_sp(t)
                || t.contains("]!")
                || t.contains("], #")
                || t.starts_with("bl ")
                || t.starts_with("blr ")
                || t.starts_with("br ")
                || t == "ret"
                || sp_byte_ranges_in_subline(t).is_none()
            {
                region_bad = true;
                break;
            }
            if let Some(tgt) = any_branch_target(t) {
                if !labels.contains_key(tgt) {
                    region_bad = true;
                    break;
                }
            }
        }
        if region_bad {
            continue;
        }
        // The backedge slot must contain no other backward branch: splicing
        // would shift the second branch's sub-index.
        let bslot = v[j].0;
        let mut other_backedge = false;
        for p in h..j {
            if v[p].0 != bslot {
                continue;
            }
            if let Some(tgt) = any_branch_target(&v[p].2) {
                if let Some(&tp) = labels.get(tgt) {
                    if tp < p {
                        other_backedge = true;
                        break;
                    }
                }
            }
        }
        if other_backedge {
            continue;
        }
        // Exit branches: any branch in the region targeting outside it.
        // (The backedge at j targets the head, which is inside.)
        let mut exits: Vec<usize> = Vec::new();
        for p in h..j {
            if let Some(tgt) = any_branch_target(&v[p].2) {
                let tp = labels[tgt];
                if tp < h || tp > j {
                    exits.push(p);
                }
            }
        }
        // Candidate stores.
        for k in (h + 1)..j {
            let (slot, _, ref text) = v[k];
            if sunk_slot[slot] || lines[slot].contains('\n') {
                continue; // already sunk, or not a standalone line
            }
            if !matches!(kinds[slot], LineKind::StoreSp { .. } | LineKind::MemOther) {
                continue;
            }
            let Some((num, off)) = parse_sp_store_any(text) else {
                continue;
            };
            let Some(store_ranges) = sp_byte_ranges_in_subline(text) else {
                continue;
            };
            let Some(&(_, store_sz)) = store_ranges.first() else {
                continue;
            };
            let debug = std::env::var("CCC_SINK_DEBUG").is_ok();
            let mut bad = false;
            // (a) Nothing else in the region overlaps `[off, off + store_sz)`
            // (covers `[sp]` zero-offset, byte/halfword sub-slot accesses,
            // 16B `ldr q`/`str q`, and 16B/32B `ldp`/`stp` spans).
            for p in h..=j {
                if p == k {
                    continue;
                }
                let t = &v[p].2;
                let Some(ranges) = sp_byte_ranges_in_subline(t) else {
                    bad = true;
                    break;
                };
                if ranges.iter().any(|&(ro, rsz)| {
                    let off64 = off as i64;
                    let ro64 = ro as i64;
                    let rsz64 = rsz as i64;
                    let ssz64 = store_sz as i64;
                    off64 < ro64 + rsz64 && ro64 < off64 + ssz64
                }) {
                    bad = true;
                    break;
                }
            }
            if bad && debug {
                lccc::cli::stderr_line(format_args!(
                    "sink bail: {} (slot re-referenced in region)",
                    text
                ));
            }
            // (b) No exiting branch anywhere (v1: fall-through exit only).
            if !bad && !exits.is_empty() {
                bad = true;
                if debug {
                    lccc::cli::stderr_line(format_args!(
                        "sink bail: {} ({} exit branches)",
                        text,
                        exits.len()
                    ));
                }
            }
            // (c) No labels between the store and the backedge (no way to
            // reach the exit without passing the store), and none before the
            // store either except the head (every path to the exit passes k).
            if !bad {
                for p in (h + 1)..j {
                    if p == k {
                        continue;
                    }
                    if v[p].2.ends_with(':') {
                        bad = true;
                        if debug {
                            lccc::cli::stderr_line(format_args!(
                                "sink bail: {} (label {} in region)",
                                text, v[p].2
                            ));
                        }
                        break;
                    }
                }
            }
            // (d) The stored register survives to the backedge.
            if !bad {
                for p in (k + 1)..=j {
                    if instr_clobbers_reg(&v[p].2, num) {
                        bad = true;
                        if debug {
                            lccc::cli::stderr_line(format_args!(
                                "sink bail: {} (clobbered by {})",
                                text, v[p].2
                            ));
                        }
                        break;
                    }
                }
            }
            if bad {
                continue;
            }
            sunk_slot[slot] = true;
            edits.push((slot, format!("    {}", text), v[j].0, v[j].1));
            if debug {
                lccc::cli::stderr_line(format_args!("sink ok: {}", text));
            }
        }
    }

    if edits.is_empty() {
        return false;
    }
    for (slot, _, _, _) in &edits {
        kinds[*slot] = LineKind::Nop;
    }
    // Splice each sunk store into the backedge slot, right after the branch.
    // Insertions land after the backedge sub-line, so it keeps its original
    // sub-index no matter how many stores are spliced in.
    for (_, text, bj, bsub) in &edits {
        let mut subs: Vec<&str> = lines[*bj].split('\n').collect();
        subs.insert(bsub + 1, text.as_str());
        lines[*bj] = subs.join("\n");
        kinds[*bj] = LineKind::Other;
    }
    true
}

// ── Pass 6: Spill-slot threading through a scratch register ────────────────
//
// Pattern (RA artifact; the ring_fifo / struct_copy class): a value is
// staged through its stack slot even though every reader sits in the same
// straight-line region as the store, and the source register is overwritten
// in between:
//
//     str x0, [sp, #24]        ; spill
//     ... insns that overwrite x0 ...
//     ldr x0, [sp, #24]        ; reload of the spilled value
//
// Pass 1 only rewrites windows whose source register survives; once x0 is
// clobbered the reload must really read memory — unless a caller-saved
// register that nothing else touches threads the value across:
//
//     mov xR, x0               ; replaces (or precedes) the store
//     ...
//     mov x0, xR               ; replaces each reload
//
// Soundness rules, all checked before any rewrite:
//   * window = store+1 .. last paired reload; labels, branches, calls,
//     returns and pair accesses end it; an unclassified store (a possible
//     frame alias through a base register like x19) also ends it;
//   * no intervening store to the same slot offset;
//   * x-form loads pair only with x-form stores (`ldr xD` of a w-stored
//     slot reads the upper half's stale bytes — not reproducible by a move);
//   * the scratch register is mentioned NOWHERE in the window and NOWHERE
//     else in the function outside the rewritten lines, so its live range
//     is exactly the window;
//   * the store is deleted only when a function-wide textual census proves
//     the offset has no other reference at all (pair ops and stur/ldur
//     included); otherwise the store stays and only the reloads become
//     moves (readers across back edges still see the slot).
//
// Kill switch: CCC_NO_SPILL_THREAD.

/// Characteristic memory-operand text of an sp-relative slot reference.
fn sp_slot_token(offset: i32) -> String {
    format!("[sp, #{}]", offset)
}

/// True when `code` mentions the identifier token `sp` outside any `[...]`
/// memory operand, without allocating.
fn has_sp_outside_brackets(code: &str) -> bool {
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let bytes = code.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => depth += 1,
            b']' => depth = depth.saturating_sub(1),
            b's' if depth == 0 && i + 1 < bytes.len() && bytes[i + 1] == b'p' => {
                let prev_ident = i > 0 && is_ident(bytes[i - 1]);
                let next_ident = i + 2 < bytes.len() && is_ident(bytes[i + 2]);
                if !prev_ident && !next_ident {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// Byte ranges `(raw_sp_offset, byte_len)` accessed on `[sp, ...]` by one
/// trimmed assembly sub-line, or `None` if the sub-line escapes `sp`/`x29` into
/// a general-purpose register, uses `x29` outside prologue/epilogue bookkeeping,
/// accesses `[sp, ...]` with a register/unmodeled offset or unsized opcode, or
/// enters inline assembly.
fn sp_byte_ranges_in_subline(sub: &str) -> Option<Vec<(i32, i32)>> {
    let trimmed = sub.trim();
    if trimmed.is_empty() || trimmed.starts_with('.') || trimmed.ends_with(':') {
        return Some(Vec::new());
    }
    if trimmed.starts_with("//APP") || trimmed.starts_with("#APP") {
        return None;
    }
    let code = trimmed.split("//").next().unwrap_or(trimmed).trim();
    if code.is_empty() || code.starts_with('.') || code.ends_with(':') {
        return Some(Vec::new());
    }
    let has_sp_substr = code.contains("sp");
    let has_29_substr = code.contains("29");
    if !has_sp_substr && !has_29_substr {
        return Some(Vec::new());
    }

    // Frame-pointer (`x29`/`w29`) guard: standard prologues emit `mov x29, sp`
    // and save/restore `x29` in `[sp, ...]`, which is harmless iff nothing else
    // reads or derives an address from `x29`/`w29`.
    if has_29_substr && line_mentions_reg(code, 29) {
        let fp_bookkeeping = code == "mov x29, sp"
            || code == "mov sp, x29"
            || ((code.starts_with("stp ")
                || code.starts_with("ldp ")
                || code.starts_with("str ")
                || code.starts_with("ldr "))
                && code.contains("[sp"));
        if !fp_bookkeeping {
            return None;
        }
    }
    if !has_sp_substr {
        return Some(Vec::new());
    }

    if has_sp_outside_brackets(code) {
        let safe_sp_update = code == "mov x29, sp"
            || code == "mov sp, x29"
            || code
                .strip_prefix("add ")
                .or_else(|| code.strip_prefix("sub "))
                .and_then(|ops| ops.split_once(','))
                .and_then(|(dst, rest)| {
                    let (base, imm) = rest.split_once(',')?;
                    Some(dst.trim() == "sp" && base.trim() == "sp" && imm.trim().starts_with('#'))
                })
                .unwrap_or(false);
        if !safe_sp_update {
            return None;
        }
    }

    // Inspect every bracketed `[...]` operand for `sp`.
    let mut out = Vec::new();
    let mut rest_scan = code;
    while let Some(open) = rest_scan.find('[') {
        let after_open = &rest_scan[open + 1..];
        let close = after_open.find(']')?;
        let inside = after_open[..close].trim();
        rest_scan = &after_open[close + 1..];

        let has_sp = inside
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|tok| tok == "sp");
        if !has_sp {
            continue;
        }
        let raw_off = if inside == "sp" {
            0i32
        } else if let Some(off_str) = inside.strip_prefix("sp,") {
            let off_str = off_str.trim().strip_prefix('#')?;
            off_str.parse::<i32>().ok()?
        } else {
            return None;
        };

        let mut words = code.split_whitespace();
        let mnem = words.next()?;
        let op0 = words.next().unwrap_or("").trim_end_matches(',');
        let reg_sz = match op0.as_bytes().first().copied() {
            Some(b'q') => 16,
            Some(b'x' | b'd') => 8,
            Some(b'w' | b's') => 4,
            Some(b'h') => 2,
            Some(b'b') => 1,
            _ => 0,
        };
        let access_sz = match mnem {
            "ldr" | "ldur" | "str" | "stur" | "stlr" | "ldar" if reg_sz > 0 => reg_sz,
            "ldp" | "ldnp" | "stp" | "stnp" if reg_sz >= 4 => 2 * reg_sz,
            "ldpsw" => 8,
            "ldrsw" | "ldursw" => 4,
            "ldrh" | "ldurh" | "ldrsh" | "ldursh" | "strh" | "sturh" | "stlrh" | "ldarh" => 2,
            "ldrb" | "ldurb" | "ldrsb" | "ldursb" | "strb" | "sturb" | "stlrb" | "ldarb" => 1,
            _ => return None,
        };
        let after_bracket = after_open[close + 1..].trim_start();
        let has_preindex = after_bracket.starts_with('!');
        let has_postindex = if let Some(post) = after_bracket.strip_prefix(',') {
            let imm = post.trim().strip_prefix('#')?;
            let _ = imm.parse::<i32>().ok()?;
            true
        } else {
            false
        };
        if has_preindex || has_postindex {
            out.push((0, access_sz));
            if raw_off != 0 {
                out.push((raw_off, access_sz));
            }
        } else {
            out.push((raw_off, access_sz));
        }
    }
    Some(out)
}

/// Multi-line slot wrapper around [`sp_byte_ranges_in_subline`].
fn sp_byte_ranges_in_line(line: &str) -> Option<Vec<(i32, i32)>> {
    let mut out = Vec::new();
    for sub in line.split('\n') {
        let mut sub_ranges = sp_byte_ranges_in_subline(sub)?;
        out.append(&mut sub_ranges);
    }
    Some(out)
}

/// All raw `[sp]` / `[sp, #k]` slot offsets referenced by a line.
fn sp_offsets_in_line(line: &str) -> Vec<i32> {
    sp_byte_ranges_in_line(line)
        .unwrap_or_default()
        .into_iter()
        .map(|(off, _)| off)
        .collect()
}

// ── Definition retargeting into the copy that consumes it ───────────────────
//
// The emitter computes into x0 (the accumulator) and copies the result into
// the value's home, so every homed definition paid a `mov`:
//
//     adrp x0, A                       adrp x0, A
//     add  x0, x0, :lo12:A      ->     add  x19, x0, :lo12:A
//     mov  x19, x0
//
//     ldrsw x0, [x6]            ->     ldrsw x8, [x6]
//     mov   x8, x0
//
// GCC and Clang write the home directly.  The RISC-V backend has the same
// rule (`retarget_dying_accumulator_moves`); this is its AArch64 port, on the
// whole-function ABI liveness instead of a forward scan, so the source may
// die anywhere -- across joins, at a `ret` that does not read it, or at a
// later overwrite.
//
// Legality, for `mov D, S` at line j:
//  1. S is dead after j (`abi_liveness`: every implicit AAPCS64 read, the
//     result registers at `ret` and the arguments of a call included).
//  2. Walking back from j inside the block, the first line that writes S is
//     a renamable single-destination producer (`renamable_def_dest`): its
//     first operand is the only register it writes, with no writeback.
//  3. Every line between the definition and the copy that mentions S only
//     reads it (`reads_gp_only`), and no line there mentions D at all: D's
//     old value is then dead from the definition on, and the readers can be
//     renamed to D.
//  4. A 32-bit copy (`mov wD, wS`, which zero-extends) needs a 32-bit
//     definition, whose upper half is zero already.
// The definition's own reads (`add x0, x0, #1`) keep naming S: they read the
// value S held before it.

/// `svc`/`hvc`/`smc`: exception-generating calls whose handler reads the
/// argument registers and writes x0 with no register named in the text.
fn a64_traps_to_handler(line: &str) -> bool {
    matches!(line.split_whitespace().next(), Some("svc" | "hvc" | "smc"))
}

/// Stores and compares: every general register they name is read (a
/// writeback base aside), none is written.
const A64_GP_READ_ONLY: &[&str] = &[
    "str", "strb", "strh", "stur", "sturb", "sturh", "stp", "stnp", "cmp", "cmn", "tst", "ccmp",
    "ccmn", "fcmp", "fcmpe",
];

/// Mnemonics whose first operand is their only register write.
const A64_SINGLE_DEST_PRODUCERS: &[&str] = &[
    "adrp", "adr", "add", "adds", "sub", "subs", "and", "ands", "orr", "orn", "eor", "eon", "bic",
    "bics", "mul", "madd", "msub", "mneg", "smull", "umull", "smaddl", "umaddl", "smsubl",
    "umsubl", "smulh", "umulh", "sdiv", "udiv", "neg", "negs", "mvn", "lsl", "lsr", "asr", "ror",
    "lslv", "lsrv", "asrv", "rorv", "mov", "movz", "movn", "sxtw", "sxth", "sxtb", "uxth", "uxtb",
    "ubfx", "sbfx", "ubfiz", "sbfiz", "extr", "csel", "csinc", "csinv", "csneg", "cset", "csetm",
    "cinc", "cinv", "cneg", "clz", "cls", "rbit", "rev", "rev16", "rev32", "ldr", "ldrb", "ldrh",
    "ldrsb", "ldrsh", "ldrsw", "ldur", "ldurb", "ldurh", "ldursb", "ldursh", "ldursw", "fmov",
    "fcvtzs", "fcvtzu", "fcvtas", "fcvtau", "fcvtms", "fcvtmu", "fcvtps", "fcvtpu", "fcvtns",
    "fcvtnu", "umov", "smov",
];

/// The general register a single-destination producer writes, and whether
/// it names the 32-bit view: `None` for anything else (a store, a compare, a
/// branch, a pair load, a writeback form, an FP or vector destination).
fn renamable_def_dest(line: &str) -> Option<(u8, bool)> {
    let t = line.trim();
    let (mnem, rest) = t.split_once(char::is_whitespace)?;
    if !A64_SINGLE_DEST_PRODUCERS.contains(&mnem) || classify_implicit_operands_a64(t).1 != 0 {
        return None;
    }
    let first = rest.split(',').next()?.trim();
    let narrow = first.starts_with('w');
    if !(narrow || first.starts_with('x')) {
        return None;
    }
    let reg = parse_reg(first);
    (reg <= 30).then_some((reg, narrow))
}

/// Does `line` name `reg` only as a source, never writing it?  Stores and
/// compares read every register they name (a writeback base excepted), a
/// single-destination producer reads everything after its destination, and
/// a transfer into an FP/vector register reads its general operands.
fn reads_gp_only(line: &str, reg: u8) -> bool {
    let t = line.trim();
    if reg > 30 || classify_implicit_operands_a64(t).1 >> reg & 1 != 0 {
        return false;
    }
    let Some((mnem, rest)) = t.split_once(char::is_whitespace) else {
        return false;
    };
    let first = rest.split(',').next().unwrap_or("").trim();
    match mnem {
        _ if A64_GP_READ_ONLY.contains(&mnem) => true,
        "fmov" | "scvtf" | "ucvtf" | "dup" | "ins" | "mov"
            if first.starts_with(['d', 's', 'h', 'b', 'q', 'v']) =>
        {
            true
        }
        _ => renamable_def_dest(t).is_some_and(|(dest, _)| dest != reg),
    }
}

/// `line` with every x/w mention of register `from` renamed to `to`.
fn rename_gp_tokens(line: &str, from: u8, to: u8) -> String {
    let (fx, fw) = (xreg_name(from), wreg_name(from));
    let (tx, tw) = (xreg_name(to), wreg_name(to));
    let mut out = String::with_capacity(line.len() + 2);
    let mut token = String::new();
    let flush = |token: &mut String, out: &mut String| {
        if token == fx {
            out.push_str(tx);
        } else if token == fw {
            out.push_str(tw);
        } else {
            out.push_str(token);
        }
        token.clear();
    };
    for c in line.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            token.push(c);
        } else {
            flush(&mut token, &mut out);
            out.push(c);
        }
    }
    flush(&mut token, &mut out);
    out
}

/// `line` with its destination (first operand) renamed to `to`, same width.
fn rename_def_dest(line: &str, to: u8) -> Option<String> {
    let indent = &line[..line.len() - line.trim_start().len()];
    let (mnem, rest) = line.trim().split_once(char::is_whitespace)?;
    let rest = rest.trim_start();
    let (first, tail) = match rest.split_once(',') {
        Some((first, tail)) => (first.trim(), Some(tail)),
        None => (rest.trim(), None),
    };
    let name = if first.starts_with('w') {
        wreg_name(to)
    } else {
        xreg_name(to)
    };
    Some(match tail {
        Some(tail) => format!("{indent}{mnem} {name},{tail}"),
        None => format!("{indent}{mnem} {name}"),
    })
}

/// The FP register number of `token` when it names a SIMD&FP register view
/// (`b`/`h`/`s`/`d`/`q`/`v` + 0-31, an arrangement or lane suffix allowed).
fn fp_view_number(token: &str) -> Option<u8> {
    let t = token.split(['.', '[']).next()?;
    let (first, rest) = t.split_at_checked(1)?;
    if !matches!(first, "b" | "h" | "s" | "d" | "q" | "v") || rest.is_empty() || rest.len() > 2 {
        return None;
    }
    if !rest.bytes().all(|b| b.is_ascii_digit()) || (rest.len() == 2 && rest.starts_with('0')) {
        return None;
    }
    rest.parse::<u8>().ok().filter(|n| *n <= 31)
}

/// Whether any operand of `line` names a SIMD&FP register -- including the
/// SVE `z` view of the same file and any register list, whose `{v16-v19}`
/// range form uses registers it never names.
fn mentions_any_fp_reg(line: &str) -> bool {
    let Some((_, rest)) = line.trim().split_once(char::is_whitespace) else {
        return false;
    };
    let z_view = |tok: &str| {
        tok.strip_prefix('z')
            .and_then(|r| r.split('.').next())
            .is_some_and(|r| !r.is_empty() && r.len() <= 2 && r.bytes().all(|b| b.is_ascii_digit()))
    };
    rest.contains('{')
        || rest
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '[' || c == '_'))
            .any(|tok| fp_view_number(tok).is_some() || z_view(tok))
}

/// `op dR, ...` / `fmov d0, dR` / (general-register epilogue) / `ret`
/// becomes `op d0, ...` / ... / `ret`.
///
/// The emitter computes an FP result into its allocated home (d16 and up)
/// and copies it into the return register: one `fmov` per returning path
/// that GCC and Clang never emit.  The rewrite is exact when
/// * the defining instruction immediately precedes the copy (no label, so
///   no other path reaches the copy) and writes all of `dR` from operands
///   it reads first (`fadd d16, d16, d17` becomes `fadd d0, d16, d17`);
/// * `R >= 16`: d16-d31 hold neither a result nor a callee-saved value at
///   `ret`, so `dR` is dead after the copy (d1-d7 may carry the rest of an
///   HFA result and d8-d15 must survive, so those copies stay);
/// * only general-register lines and directives separate the copy from the
///   `ret` -- no label, branch, call or FP operand.
///
/// The copy and the definition must use the same view (`d`/`d` or `s`/`s`).
fn retarget_fp_return_copies(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    const PURE_FP_DEFS: &[&str] = &[
        "fadd", "fsub", "fmul", "fdiv", "fnmul", "fneg", "fabs", "fsqrt", "fmax", "fmin", "fmaxnm",
        "fminnm", "fmadd", "fmsub", "fnmadd", "fnmsub", "fcsel", "frinta", "frinti", "frintm",
        "frintn", "frintp", "frintx", "frintz", "fcvt", "scvtf", "ucvtf",
    ];
    let mut changed = false;
    for ret in 0..n {
        if kinds[ret] != LineKind::Ret {
            continue;
        }
        // The copy: the nearest FP-mentioning instruction above the `ret`,
        // with only general-register lines in between.
        let mut j = ret;
        let copy = loop {
            if j == 0 {
                break None;
            }
            j -= 1;
            match kinds[j] {
                LineKind::Nop | LineKind::Directive => continue,
                LineKind::Label
                | LineKind::Branch
                | LineKind::CondBranch
                | LineKind::CmpBranch
                | LineKind::Call
                | LineKind::Ret => break None,
                _ => {}
            }
            if a64_traps_to_handler(&lines[j]) || lines[j] == OPAQUE_LINE {
                break None;
            }
            if mentions_any_fp_reg(&lines[j]) {
                break Some(j);
            }
        };
        let Some(c) = copy else {
            continue;
        };
        let Some(("fmov", ops)) = lines[c].trim().split_once(char::is_whitespace) else {
            continue;
        };
        let Some((dst, src)) = ops.split_once(',') else {
            continue;
        };
        let (dst, src) = (dst.trim(), src.trim());
        let view = &dst[..1];
        if !matches!(dst, "d0" | "s0") || !src.starts_with(view) {
            continue;
        }
        let Some(r) = fp_view_number(src) else {
            continue;
        };
        if r < 16 || src.len() != view.len() + r.to_string().len() {
            continue;
        }
        // The definition: the previous instruction, adjacent to the copy.
        let mut d = c;
        let def = loop {
            if d == 0 {
                break None;
            }
            d -= 1;
            match kinds[d] {
                LineKind::Nop | LineKind::Directive => continue,
                LineKind::Label => break None,
                _ => break Some(d),
            }
        };
        let Some(d) = def else {
            continue;
        };
        let line = lines[d].trim();
        let Some((mnem, rest)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        if !PURE_FP_DEFS.contains(&mnem) {
            continue;
        }
        let Some((first, tail)) = rest.trim_start().split_once(',') else {
            continue;
        };
        if first.trim() != src {
            continue;
        }
        let indent = &lines[d][..lines[d].len() - lines[d].trim_start().len()];
        lines[d] = format!("{indent}{mnem} {dst},{tail}");
        kinds[c] = LineKind::Nop;
        changed = true;
    }
    changed
}

/// `fmov dN, dA` followed by a straight-line path to `ret`: the reads of
/// `dN` on that path read `dA` instead and the copy goes.
///
/// This is the entry half of the FP home problem: a parameter arrives in
/// d0-d7 and the emitter copies it into its d16+ home before use (`fmov
/// d16, d0; fneg d17, d16; ...`).  The rewrite is exact when
/// * `N >= 16` (dead at `ret`, see `retarget_fp_return_copies`);
/// * the path from the copy to `ret` has no label, branch or call, so the
///   copy reaches every read it feeds and nothing else reaches them;
/// * every line on it that names an FP register is a scalar FP
///   data-processing instruction, an FP -> integer conversion, `fmov`,
///   `fcmp`/`fccmp`, or a scalar FP `ldr`/`str`, whose first operand is its
///   only write (`str`/`fcmp`/`fccmp` write none) -- anything else naming
///   `N` or `A` stops the rewrite;
/// * `N` is not written again, `A` is not written before the last read of
///   `N` (an instruction reads before it writes, so `fneg d0, d16` may
///   become `fneg d0, d0`), and every read of `N` is a `b`/`h`/`s`/`d`
///   view: the copy zeroed bits 127:64 of `vN`, which `vA` need not have.
fn forward_fp_copies_to_return(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    // `fccmp`/`fccmpe` read two FP registers and write only NZCV.
    const READ_ONLY: &[&str] = &["fcmp", "fcmpe", "fccmp", "fccmpe", "str", "stur"];
    // The FP -> integer conversions write a general register first (not an
    // FP view, so the destination scan below ignores it) and read one FP
    // source: `fcvtzs w0, d16` reads `d16` exactly like `fneg d0, d16`.
    const WRITES_FIRST: &[&str] = &[
        "fadd", "fsub", "fmul", "fdiv", "fnmul", "fneg", "fabs", "fsqrt", "fmax", "fmin", "fmaxnm",
        "fminnm", "fmadd", "fmsub", "fnmadd", "fnmsub", "fcsel", "frinta", "frinti", "frintm",
        "frintn", "frintp", "frintx", "frintz", "fcvt", "scvtf", "ucvtf", "fmov", "ldr", "ldur",
        "fcvtzs", "fcvtzu", "fcvtas", "fcvtau", "fcvtms", "fcvtmu", "fcvtns", "fcvtnu", "fcvtps",
        "fcvtpu",
    ];
    // Operand tokens of `line` with their positions: (operand index, token).
    fn operand_tokens(rest: &str) -> Vec<(usize, &str)> {
        let mut out = Vec::new();
        for (idx, op) in rest.split(',').enumerate() {
            for tok in
                op.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '[' || c == '_'))
            {
                if !tok.is_empty() {
                    out.push((idx, tok));
                }
            }
        }
        out
    }
    let mut changed = false;
    for i in 0..n {
        let Some(("fmov", ops)) = lines[i].trim().split_once(char::is_whitespace) else {
            continue;
        };
        let Some((dst, src)) = ops.split_once(',') else {
            continue;
        };
        let (dst, src) = (dst.trim(), src.trim());
        let view = dst.as_bytes().first().copied();
        if !matches!(view, Some(b'd' | b's')) || src.as_bytes().first().copied() != view {
            continue;
        }
        let (Some(nreg), Some(areg)) = (fp_view_number(dst), fp_view_number(src)) else {
            continue;
        };
        if nreg < 16 || nreg == areg || dst.contains('.') || src.contains('.') {
            continue;
        }
        let mut renames: Vec<usize> = Vec::new();
        let mut a_written = false;
        let mut ok = false;
        for (j, kind) in kinds.iter().enumerate().take(n).skip(i + 1) {
            match kind {
                LineKind::Nop | LineKind::Directive => continue,
                LineKind::Ret => {
                    ok = true;
                    break;
                }
                LineKind::Label
                | LineKind::Branch
                | LineKind::CondBranch
                | LineKind::CmpBranch
                | LineKind::Call => break,
                _ => {}
            }
            let line = &lines[j];
            if line == OPAQUE_LINE || a64_traps_to_handler(line) {
                break;
            }
            if !mentions_any_fp_reg(line) {
                continue;
            }
            let Some((mnem, rest)) = line.trim().split_once(char::is_whitespace) else {
                break;
            };
            let toks = operand_tokens(rest);
            let writes_first = WRITES_FIRST.contains(&mnem);
            // A register list may use registers it never names
            // (`ld1 {v16.16b-v19.16b}`): it ends the rewrite.  Any other FP
            // line of an unlisted shape names every register it touches, so
            // it is harmless unless it names `N` or `A` in some view
            // (including SVE's `z`).
            if rest.contains('{') {
                break;
            }
            if !writes_first && !READ_ONLY.contains(&mnem) {
                let names = |r: u8| {
                    toks.iter().any(|(_, t)| {
                        fp_view_number(t) == Some(r)
                            || t.strip_prefix('z')
                                .and_then(|z| z.split('.').next())
                                .and_then(|z| z.parse::<u8>().ok())
                                == Some(r)
                    })
                };
                if names(nreg) || names(areg) {
                    break;
                }
                continue;
            }
            let mut reads_n = false;
            let mut bad = false;
            let mut writes_a = false;
            for (idx, tok) in &toks {
                let Some(r) = fp_view_number(tok) else {
                    continue;
                };
                let is_dest = writes_first && *idx == 0;
                if is_dest {
                    if r == nreg {
                        bad = true;
                    }
                    if r == areg {
                        writes_a = true;
                    }
                } else if r == nreg {
                    // A read no wider than the copy: after `fmov s16, s0`,
                    // bits 63:32 of d16 are zero but those of d0 need not be.
                    let narrow_enough = matches!(
                        (view, tok.as_bytes()[0]),
                        (Some(b'd'), b'b' | b'h' | b's' | b'd') | (Some(b's'), b'b' | b'h' | b's')
                    );
                    if a_written || !narrow_enough || tok.contains('.') {
                        bad = true;
                    }
                    reads_n = true;
                }
            }
            if bad {
                break;
            }
            if reads_n {
                renames.push(j);
            }
            a_written |= writes_a;
        }
        if !ok {
            continue;
        }
        for j in renames {
            let indent = &lines[j][..lines[j].len() - lines[j].trim_start().len()];
            let Some((mnem, rest)) = lines[j].trim().split_once(char::is_whitespace) else {
                continue;
            };
            let (head, tail) = if WRITES_FIRST.contains(&mnem) {
                match rest.split_once(',') {
                    Some((first, tail)) => (format!("{first},"), tail.to_string()),
                    None => (String::new(), rest.to_string()),
                }
            } else {
                (String::new(), rest.to_string())
            };
            let mut renamed = String::with_capacity(tail.len());
            let mut token = String::new();
            let flush = |token: &mut String, out: &mut String| {
                if fp_view_number(token) == Some(nreg) {
                    out.push(char::from(token.as_bytes()[0]));
                    out.push_str(&areg.to_string());
                } else {
                    out.push_str(token);
                }
                token.clear();
            };
            for ch in tail.chars() {
                if ch.is_ascii_alphanumeric() || ch == '_' {
                    token.push(ch);
                } else {
                    flush(&mut token, &mut renamed);
                    renamed.push(ch);
                }
            }
            flush(&mut token, &mut renamed);
            let new_line = format!("{indent}{mnem} {head}{renamed}");
            // `fmov dK, dK` after the rename moves nothing.
            let self_move = mnem == "fmov"
                && new_line
                    .trim()
                    .split_once(char::is_whitespace)
                    .and_then(|(_, o)| o.split_once(','))
                    .is_some_and(|(a, b)| a.trim() == b.trim());
            lines[j] = new_line;
            if self_move {
                kinds[j] = LineKind::Nop;
            }
        }
        kinds[i] = LineKind::Nop;
        changed = true;
    }
    changed
}

/// `fmul dA, dX, dY; fneg dB, dA` becomes `fnmul dB, dX, dY`.
///
/// FNMUL is FMUL followed by FNEG (Arm ARM: `result = FPMul(...); result =
/// FPNeg(result)`), one rounding then an exact sign flip, so the fusion is
/// exact in every rounding mode and for NaNs; GCC and Clang emit it for
/// `-(x * y)`.  The product register must be dead after the negation: it is
/// the negation's own destination, or `A >= 16` and the straight-line path
/// from the negation to `ret` never names it (see
/// `retarget_fp_return_copies` for why d16-d31 are dead at `ret`).
fn fuse_fp_mul_neg(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    let operands = |line: &str| -> Option<(String, Vec<String>)> {
        let (mnem, rest) = line.trim().split_once(char::is_whitespace)?;
        Some((
            mnem.to_string(),
            rest.split(',').map(|o| o.trim().to_string()).collect(),
        ))
    };
    let mut changed = false;
    for i in 0..n {
        let Some((mnem, ops)) = operands(&lines[i]) else {
            continue;
        };
        if mnem != "fmul"
            || ops.len() != 3
            || ops.iter().any(|o| o.contains('.') || o.contains('['))
        {
            continue;
        }
        let view = ops[0].as_bytes()[0];
        if !matches!(view, b'd' | b's') || ops.iter().any(|o| o.as_bytes().first() != Some(&view)) {
            continue;
        }
        let Some(a) = fp_view_number(&ops[0]) else {
            continue;
        };
        let Some(j) =
            (i + 1..n).find(|&j| !matches!(kinds[j], LineKind::Nop | LineKind::Directive))
        else {
            continue;
        };
        let Some((m2, ops2)) = operands(&lines[j]) else {
            continue;
        };
        if m2 != "fneg"
            || ops2.len() != 2
            || ops2[1] != ops[0]
            || ops2[0].as_bytes().first() != Some(&view)
        {
            continue;
        }
        let Some(b) = fp_view_number(&ops2[0]) else {
            continue;
        };
        if ops2[0].contains('.') {
            continue;
        }
        let dead_after = a == b
            || (a >= 16 && {
                let mut ok = false;
                for (k, kind) in kinds.iter().enumerate().take(n).skip(j + 1) {
                    match kind {
                        LineKind::Nop | LineKind::Directive => continue,
                        LineKind::Ret => {
                            ok = true;
                            break;
                        }
                        LineKind::Label
                        | LineKind::Branch
                        | LineKind::CondBranch
                        | LineKind::CmpBranch
                        | LineKind::Call => break,
                        _ => {}
                    }
                    let line = &lines[k];
                    if line == OPAQUE_LINE || a64_traps_to_handler(line) {
                        break;
                    }
                    if !mentions_any_fp_reg(line) {
                        continue;
                    }
                    // Only plain scalar FP lines can be read register by
                    // register; any other FP line may use `a` implicitly.
                    let Some((m, rest)) = line.trim().split_once(char::is_whitespace) else {
                        break;
                    };
                    let scalar_fp = m.starts_with('f')
                        || matches!(m, "ldr" | "str" | "ldur" | "stur" | "scvtf" | "ucvtf");
                    if !scalar_fp
                        || rest.contains('{')
                        || rest
                            .split(|c: char| {
                                !(c.is_ascii_alphanumeric() || c == '.' || c == '[' || c == '_')
                            })
                            .any(|t| fp_view_number(t) == Some(a))
                    {
                        break;
                    }
                }
                ok
            });
        if !dead_after {
            continue;
        }
        let indent = &lines[i][..lines[i].len() - lines[i].trim_start().len()];
        lines[i] = format!("{indent}fnmul {}, {}, {}", ops2[0], ops[1], ops[2]);
        kinds[j] = LineKind::Nop;
        changed = true;
    }
    changed
}

fn retarget_defs_into_copies(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    if n == 0 || lines[..n].iter().any(|l| l == OPAQUE_LINE) {
        return false;
    }
    let Some(live_before) = abi_liveness(lines, kinds, n) else {
        return false;
    };
    // Copies are visited in text order and each rewrite only shortens S's
    // live range or lengthens D's inside (def, copy], so the liveness of the
    // original text stays a sound answer for every later copy's death test.
    let mut changed = false;
    for j in 0..n {
        let LineKind::Move { dst, src, is_32bit } = kinds[j] else {
            continue;
        };
        if dst == src || dst >= 29 || src >= 29 || j + 1 >= n {
            continue;
        }
        if live_before[j + 1] >> src & 1 != 0 {
            continue;
        }
        let mut readers: Vec<usize> = Vec::new();
        let mut def = None;
        let mut k = j;
        while k > 0 {
            k -= 1;
            match kinds[k] {
                LineKind::Nop | LineKind::Directive => continue,
                LineKind::Label
                | LineKind::Branch
                | LineKind::CondBranch
                | LineKind::CmpBranch
                | LineKind::Call
                | LineKind::Ret => break,
                _ => {}
            }
            let line = &lines[k];
            // A supervisor call reads x0-x7 and writes x0 without naming
            // them: neither the source nor the destination may cross it.
            if a64_traps_to_handler(line) {
                break;
            }
            if renamable_def_dest(line).is_some_and(|(dest, _)| dest == src) {
                def = Some(k);
                break;
            }
            if line_mentions_reg(line, dst) {
                break;
            }
            if line_mentions_reg(line, src) {
                if !reads_gp_only(line, src) {
                    break;
                }
                readers.push(k);
            }
        }
        let Some(i) = def else {
            continue;
        };
        let Some((_, narrow)) = renamable_def_dest(&lines[i]) else {
            continue;
        };
        let retargeted = if is_32bit && !narrow {
            // A 32-bit copy of a 64-bit register move reads only the low
            // word of the move's source: `mov xS, xR; mov wD, wS` is
            // `mov wD, wR`.  Any other 64-bit definition keeps its copy.
            // The readers in between saw all 64 bits of S, which D will
            // not hold, so the narrowed form needs there to be none.
            match kinds[i] {
                LineKind::Move {
                    src: r,
                    is_32bit: false,
                    ..
                } if r <= 30 && readers.is_empty() => {
                    let indent = &lines[i][..lines[i].len() - lines[i].trim_start().len()];
                    format!("{indent}mov {}, {}", wreg_name(dst), wreg_name(r))
                }
                _ => continue,
            }
        } else {
            match rename_def_dest(&lines[i], dst) {
                Some(line) => line,
                None => continue,
            }
        };
        lines[i] = retargeted;
        kinds[i] = classify_line(&lines[i]);
        for &k in &readers {
            lines[k] = rename_gp_tokens(&lines[k], src, dst);
            kinds[k] = classify_line(&lines[k]);
        }
        kinds[j] = LineKind::Nop;
        changed = true;
    }
    changed
}

// ── Conditional increment ────────────────────────────────────────────────────
//
// `cset t, cc` followed by `add a, b, t` is `cinc a, b, cc` once t dies at
// the add: one instruction instead of two, and the 0/1 never occupies a
// register (count_if's `c += a[i] < t`; Clang and GCC emit `cinc`).  The
// flags must reach the add unchanged and nothing between may touch t; the
// add may name t on either side.

fn writes_flags_any_a64(mnemonic: &str) -> bool {
    writes_flags_a64(mnemonic)
        || matches!(
            mnemonic,
            "ccmp"
                | "ccmn"
                | "fccmp"
                | "fccmpe"
                | "adcs"
                | "sbcs"
                | "ngcs"
                | "msr"
                | "setf8"
                | "setf16"
                | "rmif"
                | "cfinv"
                | "axflag"
                | "xaflag"
        )
}

fn fold_cset_add_to_cinc(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    if n == 0 || lines[..n].iter().any(|l| l == OPAQUE_LINE) {
        return false;
    }
    let Some(live_before) = abi_liveness(lines, kinds, n) else {
        return false;
    };
    let mut changed = false;
    for i in 0..n {
        let t = lines[i].trim();
        let Some(rest) = t.strip_prefix("cset ") else {
            continue;
        };
        let Some((treg, cc)) = rest.split_once(',') else {
            continue;
        };
        let (treg, cc) = (treg.trim(), cc.trim());
        let tnum = parse_reg(treg);
        if tnum > 28 || invert_condition(cc).is_none() {
            continue;
        }
        let cc = cc.to_string();
        let mut k = i + 1;
        let mut found = None;
        while k < n {
            match kinds[k] {
                LineKind::Nop | LineKind::Directive => {
                    k += 1;
                    continue;
                }
                LineKind::Label
                | LineKind::Branch
                | LineKind::CondBranch
                | LineKind::CmpBranch
                | LineKind::Call
                | LineKind::Ret => break,
                _ => {}
            }
            let line = lines[k].trim();
            let mnem = line.split_whitespace().next().unwrap_or("");
            // A handler call may read the 0/1 as an argument register.
            if a64_traps_to_handler(line) {
                break;
            }
            if line_mentions_reg(line, tnum) {
                found = Some(k);
                break;
            }
            if writes_flags_any_a64(mnem) {
                break;
            }
            k += 1;
        }
        let Some(k) = found else {
            continue;
        };
        let Some((d, a, b)) = three_operands(&lines[k], "add") else {
            continue;
        };
        // The 0/1 must die at the add -- unless the add overwrites t itself.
        if k + 1 >= n || (parse_reg(d) != tnum && live_before[k + 1] >> tnum & 1 != 0) {
            continue;
        }
        let wide = d.starts_with('x');
        let other = if parse_reg(a) == tnum && a.starts_with(['x', 'w']) {
            b
        } else if parse_reg(b) == tnum && b.starts_with(['x', 'w']) {
            a
        } else {
            continue;
        };
        // Both sources plain registers of the add's width; t's 0/1 is the
        // same in either view.  `other` must not be t itself.
        let (Some(dnum), Some(onum)) =
            (plain_reg_of_width(d, wide), plain_reg_of_width(other, wide))
        else {
            continue;
        };
        if onum == tnum || dnum > 30 {
            continue;
        }
        let indent = &lines[k][..lines[k].len() - lines[k].trim_start().len()];
        lines[k] = format!("{indent}cinc {d}, {other}, {cc}");
        kinds[k] = classify_line(&lines[k]);
        kinds[i] = LineKind::Nop;
        changed = true;
    }
    changed
}

/// True when the line's token stream mentions the given register (x or w form).
fn line_mentions_reg(line: &str, reg: u8) -> bool {
    let xn = xreg_name(reg);
    let wn = wreg_name(reg);
    line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|tok| tok == xn || tok == wn)
}

fn thread_spill_slots(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    if std::env::var("CCC_NO_SPILL_THREAD").is_ok() {
        return false;
    }
    // Use SP-displacement-aware effective offsets (raw + disp) like
    // eliminate_adjacent_store_load / eliminate_overwritten_stores.
    // Same raw offset before and after a `sub sp, sp, #N` names different
    // bytes; matching raw offsets across it aliases frame slots with
    // outgoing-arg slots (920501-8.c: f=5 became p=15). Effective offsets
    // distinguish them, fixing the miscompile while still allowing
    // threading inside a single SP region.
    let disps = sp_displacements(lines, kinds, n);
    let mut changed = false;
    let mut cur_func_start = 0usize;
    let mut cur_func_end = 0usize;
    let mut cur_func_sp: Option<Vec<FuncSpLine>> = None;
    let mut i = 0;
    while i < n {
        let (s_reg, offset, s_word) = match kinds[i] {
            LineKind::StoreSp {
                reg,
                offset,
                is_word,
            } => (reg, offset, is_word),
            _ => {
                i += 1;
                continue;
            }
        };
        if i >= cur_func_end {
            let mut fs = i;
            while fs > 0 && !is_function_boundary(&lines[fs]) {
                fs -= 1;
            }
            let mut fe = i + 1;
            while fe < n && !is_function_boundary(&lines[fe]) {
                fe += 1;
            }
            cur_func_start = fs;
            cur_func_end = fe;
            cur_func_sp = analyze_func_sp_accesses(lines, kinds, &disps, fs, fe);
        }
        let Some(ref func_sp) = cur_func_sp else {
            i = cur_func_end;
            continue;
        };
        let Some(disp_i) = disps[i] else {
            i += 1;
            continue;
        };
        let eff_store = offset as i64 + disp_i;
        let s_bytes: i64 = if s_word { 4 } else { 8 };

        // Collect same-effective-offset, width-compatible reloads in the window.
        // (is_word == false is the 64-bit x-form.)
        let mut reloads: Vec<(usize, bool, bool)> = Vec::new(); // (idx, is_word, is_sw)
        let mut j = i + 1;
        let mut other_refs = 0usize; // slot refs in the window we do NOT rewrite
        while j < n {
            if kinds[j] == LineKind::Nop {
                j += 1;
                continue;
            }
            // SP adjustment changes effective meaning — window ends here.
            // (We also rely on effective matching, but breaking keeps the
            // window tight and matches the original pass's call/branch barriers.)
            let t_j = lines[j].trim_start();
            if a64_writes_sp(t_j) {
                break;
            }
            match kinds[j] {
                LineKind::Nop => {}
                LineKind::LoadSp {
                    offset: o,
                    is_word: w,
                    reg: d,
                    ..
                } => {
                    let Some(disp_j) = disps[j] else {
                        break;
                    };
                    let eff = o as i64 + disp_j;
                    let l_bytes: i64 = if w { 4 } else { 8 };
                    if eff == eff_store {
                        if d >= 18 {
                            other_refs += 1;
                        } else if w || !s_word {
                            reloads.push((j, w, false));
                        } else {
                            other_refs += 1;
                        }
                    } else if eff < eff_store + s_bytes && eff_store < eff + l_bytes {
                        other_refs += 1;
                    }
                }
                LineKind::LoadswSp {
                    offset: o, reg: d, ..
                } => {
                    let Some(disp_j) = disps[j] else {
                        break;
                    };
                    let eff = o as i64 + disp_j;
                    if eff == eff_store {
                        if d >= 18 {
                            other_refs += 1;
                        } else {
                            reloads.push((j, true, true));
                        }
                    } else if eff < eff_store + s_bytes && eff_store < eff + 4 {
                        other_refs += 1;
                    }
                }
                LineKind::StoreSp {
                    offset: o,
                    is_word: w,
                    ..
                } => {
                    let Some(disp_j) = disps[j] else {
                        break;
                    };
                    let eff = o as i64 + disp_j;
                    let w_bytes: i64 = if w { 4 } else { 8 };
                    if eff == eff_store {
                        break;
                    }
                    if eff < eff_store + s_bytes && eff_store < eff + w_bytes {
                        other_refs += 1;
                        break;
                    }
                }
                LineKind::Label
                | LineKind::Branch
                | LineKind::CondBranch
                | LineKind::CmpBranch
                | LineKind::Call
                | LineKind::Ret
                | LineKind::StorePairSp
                | LineKind::LoadPairSp
                | LineKind::LoadsbReg => break,
                LineKind::MemOther | LineKind::Other => {
                    let t = lines[j].trim_start();
                    let Some(ranges) = sp_byte_ranges_in_line(t) else {
                        other_refs += 1;
                        break;
                    };
                    if !ranges.is_empty() {
                        let Some(disp_j) = disps[j] else {
                            break;
                        };
                        let mut stored_overlap = false;
                        for &(ro, rsz) in &ranges {
                            let eff_lo = ro as i64 + disp_j;
                            let eff_hi = eff_lo + rsz as i64;
                            if eff_lo < eff_store + s_bytes && eff_store < eff_hi {
                                other_refs += 1;
                                stored_overlap = stored_overlap
                                    || t.starts_with("str")
                                    || t.starts_with("stur")
                                    || t.starts_with("stp")
                                    || t.starts_with("stnp")
                                    || t.starts_with("stl");
                            }
                        }
                        if stored_overlap {
                            break;
                        }
                    }
                    if t.starts_with("st")
                        || t.starts_with("cas")
                        || t.starts_with("swp")
                        || t.starts_with("ldadd")
                        || t.starts_with("ldclr")
                        || t.starts_with("ldeor")
                        || t.starts_with("ldset")
                    {
                        break;
                    }
                }
                _ => {}
            }
            j += 1;
        }
        if reloads.is_empty() {
            i += 1;
            continue;
        }
        let last = reloads.last().map(|&(idx, _, _)| idx).unwrap_or(i);

        // The transform only fires when the slot has no reader this window
        // leaves behind (slices cannot grow; the kept-store variant would
        // need an inserted move), so census-proven total coverage is a
        // precondition, checked below.
        if other_refs != 0 {
            i += 1;
            continue;
        }

        // Overlap-range textual census in effective space (covers `[sp]` #0,
        // byte-lane accesses, 16B `ldr q`/`str q`, and 16B/32B `ldp`/`stp`),
        // using the precomputed per-function SP access table.
        let mut total_refs = 0usize;
        for entry in func_sp {
            if matches!(
                kinds[entry.idx],
                LineKind::Nop | LineKind::Move { .. } | LineKind::Sxtw { .. }
            ) {
                continue;
            }
            for &(eff_lo, eff_hi) in &entry.ranges {
                if eff_lo < eff_store + s_bytes && eff_store < eff_hi {
                    total_refs += 1;
                }
            }
        }
        // 1 (the store) + all reloads must account for every reference.
        if total_refs != 1 + reloads.len() {
            i += 1;
            continue;
        }
        let all_covered = true;

        // Scratch selection: an x2-x17 register mentioned nowhere in the
        // window (excluding the lines being rewritten) and nowhere else in
        // the function.
        let mut scratch: Option<u8> = None;
        'cand: for cand in [2u8, 3, 4, 5, 6, 7, 9, 10, 11, 12, 13, 14, 15, 16, 17] {
            if cand == s_reg {
                continue;
            }
            if reloads
                .iter()
                .any(|&(idx, _, _)| matches!(kinds[idx], LineKind::LoadSp { reg, .. } | LineKind::LoadswSp { reg, .. } if reg == cand))
            {
                continue;
            }
            for k in (i + 1)..=last {
                if kinds[k] == LineKind::Nop || reloads.iter().any(|&(idx, _, _)| idx == k) {
                    continue;
                }
                if line_mentions_reg(&lines[k], cand) {
                    continue 'cand;
                }
            }
            for k in cur_func_start..cur_func_end {
                if kinds[k] == LineKind::Nop
                    || k == i
                    || reloads.iter().any(|&(idx, _, _)| idx == k)
                {
                    continue;
                }
                if line_mentions_reg(&lines[k], cand) {
                    continue 'cand;
                }
            }
            scratch = Some(cand);
            break;
        }
        let Some(r) = scratch else {
            i += 1;
            continue;
        };
        apply_spill_thread_rewrite(lines, kinds, i, r, s_reg, s_word, all_covered, &reloads);
        changed = true;
        i += 1;
    }
    changed
}

struct FuncSpLine {
    idx: usize,
    ranges: Vec<(i64, i64)>,
}

/// Scan `func_start..func_end` once for `thread_spill_slots`: returns `None` if
/// any line escapes `sp`/`x29` or has an unmodeled `[sp, ...]` access or
/// unknown SP displacement, otherwise the list of lines with non-empty
/// effective `(eff_lo, eff_hi)` stack byte ranges.
fn analyze_func_sp_accesses(
    lines: &[String],
    kinds: &[LineKind],
    disps: &[Option<i64>],
    func_start: usize,
    func_end: usize,
) -> Option<Vec<FuncSpLine>> {
    let mut sp_lines = Vec::new();
    for k in func_start..func_end {
        if kinds[k] == LineKind::Nop {
            continue;
        }
        let ranges = sp_byte_ranges_in_line(&lines[k])?;
        if !ranges.is_empty() {
            let disp_k = disps[k]?;
            let eff_ranges = ranges
                .into_iter()
                .map(|(ro, rsz)| {
                    let eff_lo = ro as i64 + disp_k;
                    (eff_lo, eff_lo + rsz as i64)
                })
                .collect();
            sp_lines.push(FuncSpLine {
                idx: k,
                ranges: eff_ranges,
            });
        }
    }
    Some(sp_lines)
}

fn apply_spill_thread_rewrite(
    lines: &mut [String],
    kinds: &mut [LineKind],
    store_idx: usize,
    scratch: u8,
    s_reg: u8,
    s_word: bool,
    all_covered: bool,
    reloads: &[(usize, bool, bool)],
) {
    let rx = xreg_name(scratch);
    let rw = wreg_name(scratch);
    let sx = xreg_name(s_reg);
    let sw = wreg_name(s_reg);

    // Replace the store with a move into the scratch when the slot has no
    // other reader; otherwise keep the store and put the move in front of
    // it (the slot stays intact for its other readers).
    if all_covered {
        lines[store_idx] = if s_word {
            format!("    mov {}, {}", rw, sw)
        } else {
            format!("    mov {}, {}", rx, sx)
        };
        kinds[store_idx] = LineKind::Move {
            dst: scratch,
            src: s_reg,
            is_32bit: s_word,
        };
    }
    for &(idx, w, is_sw) in reloads {
        let dst_reg = match kinds[idx] {
            LineKind::LoadSp { reg, .. } | LineKind::LoadswSp { reg, .. } => reg,
            _ => continue,
        };
        let dx = xreg_name(dst_reg);
        let dw = wreg_name(dst_reg);
        lines[idx] = match (is_sw, w) {
            (true, _) => format!("    sxtw {}, {}", dx, rw),
            (false, false) => format!("    mov {}, {}", dx, rx),
            (false, true) => format!("    mov {}, {}", dw, rw),
        };
        kinds[idx] = if is_sw {
            LineKind::Sxtw {
                dst: dst_reg,
                src: scratch,
            }
        } else {
            LineKind::Move {
                dst: dst_reg,
                src: scratch,
                is_32bit: w,
            }
        };
    }
}

// ── Pass 7: adrp+add rematerialisation CSE ──────────────────────────────────
//
// The RA rematerialises `adrp xA, sym; add xA, xA, :lo12:sym` per use. When
// the identical pair repeats within one block and an earlier pair's register
// still holds the address, the second adrp — and, for the same register, the
// second add — is redundant:
//
//     adrp x0, ring            adrp x0, ring
//     add  x0, x0, :lo12:ring  add  x0, x0, :lo12:ring   <- both deleted
//
// Different registers keep the second `add` but retarget it at the first
// pair's register and drop the second `adrp`. A missed CSE is a missed opt;
// a wrong one a miscompile, so anything unrecognised invalidates every
// tracked entry. Kill switch: CCC_NO_ADRP_CSE.

/// `adrp xA, SYM` (non-empty, non-immediate symbol operand).
fn parse_adrp_only(line: &str) -> Option<(u8, String)> {
    let rest = line.trim().strip_prefix("adrp ")?;
    let mut it = rest.splitn(2, ',');
    let reg = parse_reg(it.next()?.trim());
    if reg == REG_NONE || reg >= 31 {
        return None;
    }
    let sym = it.next()?.trim();
    if sym.is_empty() || sym.starts_with('#') || sym.starts_with(':') {
        return None;
    }
    Some((reg, sym.to_string()))
}

/// `add xA, xB, :lo12:SYM` — an address completion (the paired form has A==B).
fn parse_adrp_pair_add(line: &str) -> Option<(u8, u8, String)> {
    let rest = line.trim().strip_prefix("add ")?;
    let mut it = rest.split(',');
    let dst = parse_reg(it.next()?.trim());
    let src = parse_reg(it.next()?.trim());
    let third = it.next()?.trim();
    if it.next().is_some() {
        return None;
    }
    let sym = third.strip_prefix(":lo12:")?.trim();
    if sym.is_empty() || dst == REG_NONE || dst >= 31 || src == REG_NONE {
        return None;
    }
    Some((dst, src, sym.to_string()))
}

/// Does this line define `reg`? `None` = unrecognised instruction: callers
/// must treat it as "kills every tracked entry".
fn line_defines_gp(line: &str, kind: LineKind, reg: u8) -> Option<bool> {
    if let Some(d) = written_gp_register(line, kind) {
        return Some(d == reg);
    }
    // Architectural implicit writes decide first: a pre/post-indexed base
    // register is redefined even when the mnemonic is a store (`str x0,
    // [x9], #8` writes x9), and `bl`/`blr` redefine x30.
    if implicitly_writes_a64(line, reg) {
        return Some(true);
    }
    match kind {
        // Coarse kinds whose def behaviour the textual allowlist below
        // decides; written_gp_register already handled the precise ones.
        LineKind::Move { .. }
        | LineKind::MoveImm { .. }
        | LineKind::MoveWide { .. }
        | LineKind::Sxtw { .. }
        | LineKind::LoadSp { .. }
        | LineKind::LoadswSp { .. } => return None,
        _ => {}
    }
    const USE_FIRST: &[&str] = &[
        "str", "stur", "stp", "stnp", "cmp", "cmn", "ccmp", "ccmn", "cbz", "cbnz", "tbz", "tbnz",
        "ret", "nop",
    ];
    const DEF_FIRST: &[&str] = &[
        "adrp", "adr", "add", "adds", "sub", "subs", "ldr", "ldur", "ldp", "ldnp", "ldrsw",
        "ldrsh", "ldrsb", "sxtw", "sxtb", "uxth", "uxtb", "lsl", "lsr", "asr", "ror", "madd",
        "msub", "mul", "mneg", "and", "ands", "orr", "orns", "eor", "eon", "bic", "bics", "csel",
        "csinc", "csinv", "csneg", "extr", "sbfm", "ubfm", "sbfx", "ubfx", "bfm", "mvn", "fmov",
        "scvtf", "ucvtf", "mrs",
    ];
    let t = line.trim();
    let (mnem, rest) = t.split_once(' ')?;
    if USE_FIRST.contains(&mnem) {
        return Some(false);
    }
    if DEF_FIRST.contains(&mnem) {
        let mut ops = rest.split(',');
        let first = ops.next()?.trim();
        if parse_reg(first) == reg {
            return Some(true);
        }
        // A pair load defines BOTH registers; checking only the first
        // operand lied `Some(false)` for the second — exactly the lie a
        // hoist/remat must never hear about the register it moves.
        if (mnem == "ldp" || mnem == "ldnp")
            && ops
                .next()
                .is_some_and(|second| parse_reg(second.trim()) == reg)
        {
            return Some(true);
        }
        return Some(false);
    }
    None // unknown: kill all
}

fn cse_adrp_remat_pairs(lines: &mut [String], kinds: &mut [LineKind], n: usize) -> bool {
    if std::env::var("CCC_NO_ADRP_CSE").is_ok() {
        return false;
    }
    // (reg, sym, add_idx) — completed, still-valid canonical pairs.
    let mut done: Vec<(u8, String, usize)> = Vec::new();
    // (reg, sym, adrp_idx, canonical) — adrps awaiting the paired add;
    // `canonical` is set when this adrp is already proven redundant.
    let mut open: Vec<(u8, String, usize, Option<u8>)> = Vec::new();
    let mut changed = false;
    let mut i = 0;
    while i < n {
        match kinds[i] {
            LineKind::Nop => {
                i += 1;
                continue;
            }
            // Block boundaries and calls invalidate everything (adrp results
            // live in caller-saved registers).
            LineKind::Label
            | LineKind::Branch
            | LineKind::CondBranch
            | LineKind::CmpBranch
            | LineKind::Call
            | LineKind::Ret => {
                done.clear();
                open.clear();
                i += 1;
                continue;
            }
            _ => {}
        }

        // adrp lines are decided HERE, before any kill bookkeeping: the pair
        // being deleted would itself redefine the register, so it must not
        // invalidate its own canonical entry.
        if let Some((reg, sym)) = parse_adrp_only(&lines[i]) {
            let mut canonical: Option<u8> = None;
            for &(rr, ref ss, add_idx) in done.iter() {
                if *ss != sym {
                    continue;
                }
                let mut valid = true;
                for k in (add_idx + 1)..i {
                    if kinds[k] == LineKind::Nop {
                        continue;
                    }
                    if line_defines_gp(&lines[k], kinds[k], rr) != Some(false) {
                        valid = false;
                        break;
                    }
                }
                if valid {
                    canonical = Some(rr);
                    break;
                }
            }
            if canonical.is_none() {
                // A fresh remat: its register definition retires same-reg
                // entries.
                done.retain(|&(rr, _, _)| rr != reg);
                open.retain(|&(rr, _, _, _)| rr != reg);
            }
            open.push((reg, sym, i, canonical));
            i += 1;
            continue;
        }

        // Completed pair? `add xA, xA, :lo12:sym` closing an open adrp.
        if let Some((dst, src, sym)) = parse_adrp_pair_add(&lines[i]) {
            if dst == src {
                if let Some(pos) = open
                    .iter()
                    .position(|&(r, ref s, _, _)| r == dst && *s == sym)
                {
                    let (_, _, adrp_idx, canonical) = open[pos];
                    open.remove(pos);
                    let mut creg = canonical;
                    if let Some(c) = creg {
                        // Re-verify between the (deleted) adrp and this add:
                        // only Nops may intervene.
                        for k in (adrp_idx + 1)..i {
                            if kinds[k] == LineKind::Nop {
                                continue;
                            }
                            if line_defines_gp(&lines[k], kinds[k], c) != Some(false) {
                                creg = None;
                                break;
                            }
                        }
                    }
                    if let Some(c) = creg {
                        if c == dst {
                            lines[adrp_idx] = String::new();
                            kinds[adrp_idx] = LineKind::Nop;
                            lines[i] = String::new();
                            kinds[i] = LineKind::Nop;
                        } else {
                            lines[i] = format!(
                                "    add {}, {}, :lo12:{}",
                                xreg_name(dst),
                                xreg_name(c),
                                sym
                            );
                            lines[adrp_idx] = String::new();
                            kinds[adrp_idx] = LineKind::Nop;
                        }
                        changed = true;
                        i += 1;
                        continue;
                    }
                    // No usable canonical: this pair becomes canonical.
                    done.push((dst, sym, i));
                    i += 1;
                    continue;
                }
            }
        }

        // Kill per-register entries on recognised defs...
        let mut recognized = false;
        for r in 0..=30u8 {
            if let Some(defines) = line_defines_gp(&lines[i], kinds[i], r) {
                recognized = true;
                if defines {
                    done.retain(|&(rr, _, _)| rr != r);
                    open.retain(|&(rr, _, _, _)| rr != r);
                }
            }
        }
        // ...or kill everything on unrecognised lines.
        if !recognized {
            done.clear();
            open.clear();
        }
        i += 1;
    }
    changed
}

// ── Pass 8: loop-invariant rematerialisation hoisting ───────────────────────
//
// The RA rematerialises pure values (big constants via movz/movk, global
// addresses via adrp+add, spilled frame addresses via sp-slot loads) AT EACH
// USE. Inside a loop every use is per-iteration, so hot loops re-execute the
// same pure sequence every trip (ring_fifo: `movz x0, #20000` at the header
// AND the latch; the ring base address reloaded from [sp,#16] per push).
// GCC/clang sink the constant into a register before the loop. DECISIONS.md
// [history/session41] blesses exactly this transform for the x86-64 PIE
// `leaq` shape ("hoisting is correct *and* profitable"); this is the AArch64
// twin.
//
// Operative rule for a def-sequence D at position p (loop [T..L], backedge
// at L, loop top label at T), destination xD:
//   * D is pure: `movz xD,#imm` (+ contiguous movk chain on xD),
//     `adrp xD,sym` [+ `add xD,xD,:lo12:sym`], or `ldr xD,[sp,#off]`, and
//     xD is neither x29 nor x30;
//   * the loop is call-free, every branch in it is direct, and control
//     enters it only at T -- by falling in or by a branch from above, both
//     of which receive a copy of D.  A label inside the loop named by a
//     branch from outside it or by anything but a branch (a jump table, an
//     `adr`) is an entry that would bypass the copies;
//   * nothing else in the loop defines xD, no line between T and p names
//     it, and every mention after p is use-first;
//   * every reader of xD in the loop runs after D: it sits in a block T
//     cannot reach without passing D's block (a reader after `if (c) x = K;`
//     saw the pre-loop value on the trips that skipped D);
//   * xD is dead wherever the transform changes it outside the loop: on
//     every exit from a block T reaches without passing D's block, and on
//     the fall-through path of a conditional entry branch.  Liveness models
//     the AAPCS64 implicit reads exactly (a call or `svc` reads x0-x8, a
//     `ret` x0, x1 and x19-x29, a tail call both); a function whose control
//     flow it cannot resolve (a jump table) only admits a scratch xD that
//     no line outside the loop names;
//   * sp-slot loads: nothing in the loop moves sp or may write the slot --
//     an overlapping sp-relative store, or any store whose base can hold a
//     frame address (always the case once one escapes into a register);
//   * transform: copy D before every entry branch and above T, delete D.
//
// Kill switch: CCC_NO_INVAR_HOIST.

/// A maximal contiguous pure def-sequence starting at `idx`: returns the
/// sequence length and its dest register, or None. Sequences: movz [+movk*],
/// adrp [+ paired add], ldr-from-sp (single line).
fn pure_def_sequence(
    lines: &[String],
    kinds: &[LineKind],
    n: usize,
    idx: usize,
) -> Option<(usize, u8)> {
    let t = lines[idx].trim_start();
    // movz + contiguous movk chain
    if let Some(rest) = t.strip_prefix("movz ") {
        let dst = parse_reg(rest.split(',').next()?.trim());
        if dst == REG_NONE || dst >= 31 {
            return None;
        }
        let mut len = 1;
        let mut j = idx + 1;
        while j < n {
            let tj = lines[j].trim_start();
            if let Some(rj) = tj.strip_prefix("movk ") {
                let dj = parse_reg(rj.split(',').next()?.trim());
                if dj == dst {
                    len += 1;
                    j += 1;
                    continue;
                }
            }
            if kinds[j] == LineKind::Nop {
                j += 1;
                continue;
            }
            break;
        }
        return Some((len, dst));
    }
    // adrp [+ paired add]
    if let Some((dst, sym)) = parse_adrp_only(&lines[idx]) {
        let mut len = 1;
        let mut j = idx + 1;
        while j < n && kinds[j] == LineKind::Nop {
            j += 1;
        }
        if j < n {
            if let Some((d2, s2, sym2)) = parse_adrp_pair_add(&lines[j]) {
                if d2 == dst && s2 == dst && sym2 == sym {
                    len = 2;
                }
            }
        }
        return Some((len, dst));
    }
    // sp-slot load
    if let LineKind::LoadSp { reg, offset, .. } = kinds[idx] {
        if sp_offsets_in_line(t).len() == 1 && sp_offsets_in_line(t)[0] == offset {
            return Some((1, reg));
        }
    }
    None
}

/// Is the line a jump/call whose target label equals `label`?
fn branch_targets(line: &str, kind: LineKind, label: &str) -> bool {
    match kind {
        LineKind::Branch | LineKind::CondBranch | LineKind::CmpBranch => {
            line.split_whitespace().any(|tok| tok == label)
        }
        _ => false,
    }
}

/// `[start, end)` of every function delimited by `.cfi_startproc` and
/// `.cfi_endproc` (inclusive) in `lines[..n]`, in order; the whole text as
/// one range when the module carries no CFI delimiters
/// (`-fno-asynchronous-unwind-tables`).
fn function_body_ranges(lines: &[String], n: usize) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = None;
    for (i, line) in lines.iter().enumerate().take(n) {
        match line.trim() {
            ".cfi_startproc" => start = Some(i),
            ".cfi_endproc" => {
                if let Some(s) = start.take() {
                    ranges.push((s, i + 1));
                }
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        ranges.push((s, n));
    }
    if ranges.is_empty() {
        ranges.push((0, n));
    }
    ranges
}

/// Run `pass` -- one that rewrites lines in place, never inserting or
/// removing any -- on each function's own lines.  For a pass whose
/// reasoning is function-local (loops, a function's CFG), a module-wide
/// run only made each query pay for the whole text: `rotate_simple_loops`
/// searched the module for every header label and counted backedges across
/// it, and `propagate_address_aliases` built its "one function" CFG -- with
/// dominator bitsets quadratic in the block count -- over every function
/// at once and scanned every line of the module per query (memclr.c at
/// -O2: 47 of 54 seconds of AArch64 codegen).
fn per_function(
    lines: &mut [String],
    kinds: &mut [LineKind],
    n: usize,
    pass: fn(&mut [String], &mut [LineKind], usize) -> bool,
) -> bool {
    let mut changed = false;
    for (start, end) in function_body_ranges(lines, n) {
        changed |= pass(&mut lines[start..end], &mut kinds[start..end], end - start);
    }
    changed
}

/// Hoist loop-invariant rematerializations (see the rule above), one
/// function at a time.  A loop never spans functions, so every scan of the
/// walk -- the last backedge to a header, the entries above it, the readers
/// after the loop -- is bounded by the function's own lines.  Over the
/// whole module those scans, and the restart from line 0 after each hoist,
/// made the pass quadratic in the number of functions (memclr.c, 2049
/// functions: 400 of the 406 seconds of an AArch64 -O0 compile), and a
/// mention of the register in a LATER function counted as a reader after
/// the loop.
fn hoist_loop_invariant_remats(
    lines: &mut Vec<String>,
    kinds: &mut Vec<LineKind>,
    n: usize,
) -> bool {
    if std::env::var("CCC_NO_INVAR_HOIST").is_ok() {
        return false;
    }
    let ranges = function_body_ranges(lines, n);
    let outside = names_outside_functions(lines, kinds, n, &ranges);
    let has_backedge_candidate = |k: &[LineKind]| {
        k.iter().any(|kind| {
            matches!(
                kind,
                LineKind::Branch | LineKind::CondBranch | LineKind::CmpBranch
            )
        })
    };
    let mut changed = false;
    let mut old_lines = std::mem::take(lines).into_iter();
    let mut old_kinds = std::mem::take(kinds).into_iter();
    let mut pos = 0;
    for (start, end) in ranges {
        lines.extend(old_lines.by_ref().take(start - pos));
        kinds.extend(old_kinds.by_ref().take(start - pos));
        let mut fn_lines: Vec<String> = old_lines.by_ref().take(end - start).collect();
        let mut fn_kinds: Vec<LineKind> = old_kinds.by_ref().take(end - start).collect();
        if has_backedge_candidate(&fn_kinds) {
            changed |= hoist_loop_invariant_remats_in(&mut fn_lines, &mut fn_kinds, &outside);
        }
        lines.extend(fn_lines);
        kinds.extend(fn_kinds);
        pos = end;
    }
    lines.extend(old_lines);
    kinds.extend(old_kinds);
    changed
}

/// Every symbol-like token named on a line outside all function ranges.  A
/// table of label addresses (`static void *t[] = { &&l, ... }`) is emitted in
/// a data section between functions, so the labels it names are entries --
/// targets of the function's indirect branches -- that a scan of the
/// function's own lines never sees.
fn names_outside_functions(
    lines: &[String],
    kinds: &[LineKind],
    n: usize,
    ranges: &[(usize, usize)],
) -> FxHashSet<String> {
    let mut names = FxHashSet::default();
    let mut pos = 0;
    // The ranges are ordered and disjoint; the empty one at `n` closes the
    // text after the last function.
    for &(start, end) in ranges.iter().chain(std::iter::once(&(n, n))) {
        for m in pos..start {
            if matches!(kinds[m], LineKind::Label | LineKind::Nop) {
                continue;
            }
            for tok in lines[m].split(|c: char| !is_symbol_char(c)) {
                if tok.starts_with(|c: char| c == '.' || c == '_' || c.is_ascii_alphabetic()) {
                    names.insert(tok.to_string());
                }
            }
        }
        pos = end;
    }
    names
}

/// Characters of an assembler symbol as the hoist's label scans split them.
fn is_symbol_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '$'
}

/// AAPCS64 registers a control transfer reads without naming them.  A call
/// (`bl`, `blr`) or a system call reads the argument registers x0-x7 and the
/// indirect-result register x8.
const A64_ARG_GP: u64 = 0x1ff;
/// The static chain: GCC's AArch64 convention passes a nested function its
/// frame in x18 (`emit_set_static_chain_impl`), so a call reads it unnamed.
/// LCCC never allocates x18, so charging every call with it costs nothing.
const A64_CHAIN_GP: u64 = 1 << 18;
/// What a call destroys: the caller-saved x0-x18 (AAPCS64 6.1.1; x18 is a
/// temporary on Linux) and the link register.  A value in any of them before
/// the call is dead after it.
const A64_CALL_CLOBBER_GP: u64 = 0x7_ffff | (1u64 << 30);

/// The GP registers the call on `line` reads: the argument registers its
/// callee takes values in plus x8 for a result in memory -- exactly, when the
/// emitter annotated the call (`CALL_READS_TAG`, decimal mask), else all of
/// x0-x8 -- and the static chain x18.
///
/// Calls the emitter does not annotate (runtime helpers, indirect `blr`,
/// hand-written text) keep the full set: an absent annotation can only cost
/// precision, never drop a read.
fn a64_call_reads(line: &str) -> u64 {
    // The mask is the first token after the tag; the narrow-argument widths
    // (`late::CALL_NARROW_KEY`) may follow it.
    let args = line
        .split_once(CALL_READS_TAG)
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .and_then(|mask| mask.parse::<u64>().ok())
        .map_or(A64_ARG_GP, |mask| mask & A64_ARG_GP);
    args | A64_CHAIN_GP
}
/// A return hands the result registers (x0, x1: a GP result never needs
/// more -- a larger one goes to memory through x8) and the callee-saved
/// x19-x29 back to the caller.  The link register x30 is modeled by
/// `classify_implicit_operands_a64`.
const A64_RET_GP: u64 = 0x3 | 0x3ff8_0000;
/// What a `ret` reads under the function's `RET_BITS_MARKER` width: the
/// callee-saved x19-x29 always; x0 alone for a result in one GP register
/// (8 to 64 bits -- `unsigned count(...)` copied a loaded value into the
/// dead argument register w1 every iteration); nothing more for a `void`
/// or FP result (0: it travels in v0, or nowhere); x0 and x1 when the
/// width is unpublished.
fn ret_gp_reads(bits: Option<u32>) -> u64 {
    const CALLEE_SAVED_AND_FP: u64 = 0x3ff8_0000;
    match bits {
        Some(0) => CALLEE_SAVED_AND_FP,
        Some(8 | 16 | 32 | 64) => CALLEE_SAVED_AND_FP | 0x1,
        _ => A64_RET_GP,
    }
}
const A64_ALL_GP: u64 = (1u64 << 31) - 1;

/// Backward liveness of the GP registers over one function with every
/// implicit read of the AAPCS64 modeled exactly: `live_before[i]` is the set
/// live immediately before line `i`.
///
/// `Liveness` answers a different question (it is shared with the copy
/// coalescer, which deliberately leaves a call's arguments out and charges
/// a `ret` with x0-x7): a transformation that CHANGES a register's value on
/// some path must see every reader, so here a call reads `a64_call_reads`
/// and kills `A64_CALL_CLOBBER_GP`, `svc` reads `A64_ARG_GP`, a `ret` reads
/// `A64_RET_GP`, and a direct branch out of the function (a tail call) reads
/// all of them and the link register.  `None` when the
/// control flow cannot be resolved: an indirect `br xN` (a jump table) or a
/// conditional branch to a label this function does not define.
fn abi_liveness(lines: &[String], kinds: &[LineKind], n: usize) -> Option<Vec<u64>> {
    if n == 0 {
        return None;
    }
    let is_transfer = |k: LineKind| {
        matches!(
            k,
            LineKind::Branch | LineKind::CondBranch | LineKind::CmpBranch | LineKind::Ret
        )
    };
    let mut starts = vec![0usize];
    for m in 1..n {
        if kinds[m] == LineKind::Label || is_transfer(kinds[m - 1]) {
            starts.push(m);
        }
    }
    let nb = starts.len();
    let bend = |b: usize| if b + 1 < nb { starts[b + 1] } else { n };
    let mut label_block: FxHashMap<&str, usize> = FxHashMap::default();
    for (b, &s) in starts.iter().enumerate() {
        if kinds[s] == LineKind::Label {
            label_block.insert(lines[s].trim().trim_end_matches(':'), b);
        }
    }
    // Successors; a block that runs off the end of the text keeps every
    // register live (nothing says what follows it).
    let mut succs: Vec<Vec<usize>> = Vec::with_capacity(nb);
    let mut open_end = vec![false; nb];
    for b in 0..nb {
        let mut t = bend(b);
        while t > starts[b] && matches!(kinds[t - 1], LineKind::Nop | LineKind::Directive) {
            t -= 1;
        }
        let fall = |s: &mut Vec<usize>, open: &mut bool| {
            if b + 1 < nb {
                s.push(b + 1);
            } else {
                *open = true;
            }
        };
        let mut s = Vec::new();
        let last = if t > starts[b] { Some(t - 1) } else { None };
        match last.map(|l| kinds[l]) {
            Some(LineKind::Ret) => {}
            Some(LineKind::Branch) => {
                let text = lines[t - 1].trim();
                if text.starts_with("br ") && sibling_br_target(lines, kinds, t - 1).is_none() {
                    return None;
                }
                let tgt = text.split_whitespace().next_back();
                if let Some(&tb) = tgt.and_then(|l| label_block.get(l)) {
                    s.push(tb);
                }
                // Otherwise a tail call: an exit whose reads the transfer
                // function below adds.
            }
            Some(LineKind::CondBranch | LineKind::CmpBranch) => {
                let tgt = lines[t - 1].trim().split_whitespace().next_back();
                s.push(*tgt.and_then(|l| label_block.get(l))?);
                fall(&mut s, &mut open_end[b]);
            }
            _ => fall(&mut s, &mut open_end[b]),
        }
        succs.push(s);
    }
    // Per line: what a `ret` there reads (`ret_gp_reads` of the enclosing
    // function's marker, which follows its label and precedes every `ret`).
    let mut ret_reads = vec![A64_RET_GP; n];
    let mut current = A64_RET_GP;
    for (k, reads) in ret_reads.iter_mut().enumerate() {
        let t = lines[k].trim();
        if is_function_boundary(t) {
            current = A64_RET_GP;
        } else if let Some(b) = t.strip_prefix(RET_BITS_MARKER) {
            current = ret_gp_reads(b.trim().parse::<u32>().ok());
        }
        *reads = current;
    }
    let transfer = |k: usize| -> (u64, u64) {
        let (mut u, mut d) = gp_operands(&lines[k], kinds[k], false);
        let text = lines[k].trim();
        match kinds[k] {
            LineKind::Call => {
                u |= a64_call_reads(text);
                d |= A64_CALL_CLOBBER_GP;
            }
            LineKind::Ret => u |= ret_reads[k],
            LineKind::Branch => {
                let tgt = text.split_whitespace().next_back();
                if !tgt.is_some_and(|l| label_block.contains_key(l)) {
                    if is_sibling_exit(lines, kinds, k) {
                        // Exactly what the suppressed call read: the marker
                        // row the sibling call left just before its branch.
                        u |= tail_exit_reads(lines, kinds, k);
                    } else {
                        u |= A64_ARG_GP | A64_CHAIN_GP | A64_RET_GP | (1u64 << 30);
                    }
                }
            }
            _ => {
                if text == "svc" || text.starts_with("svc ") {
                    u |= A64_ARG_GP;
                }
            }
        }
        (u, d)
    };
    let mut live_in = vec![0u64; nb];
    let mut live_before = vec![0u64; n];
    // Iterate to the fixed point: the sets only grow, so this terminates,
    // and stopping any earlier could report a live register as dead.
    loop {
        let mut changed = false;
        for b in (0..nb).rev() {
            let mut live = if open_end[b] { A64_ALL_GP } else { 0 };
            for &sc in &succs[b] {
                live |= live_in[sc];
            }
            for k in (starts[b]..bend(b)).rev() {
                if !matches!(
                    kinds[k],
                    LineKind::Nop | LineKind::Directive | LineKind::Label
                ) {
                    let (u, d) = transfer(k);
                    live = (live & !d) | u;
                }
                live_before[k] = live;
            }
            if live != live_in[b] {
                live_in[b] = live;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    Some(live_before)
}

/// May `line` write memory?  Every store (`st*`, including the pair, release
/// and exclusive forms), every LSE atomic, the memory-setting/copying MOPS
/// instructions, `dc` and `svc`.  Over-approximate on purpose.
fn a64_may_write_memory(line: &str) -> bool {
    const ATOMICS: [&str; 10] = [
        "ldadd", "ldclr", "ldeor", "ldset", "ldsmax", "ldsmin", "ldumax", "ldumin", "swp", "cas",
    ];
    let m = line.split_whitespace().next().unwrap_or("");
    m.starts_with("st")
        || ATOMICS.iter().any(|p| m.starts_with(p))
        || m.starts_with("cpy")
        || m.starts_with("set")
        || m == "dc"
        || m == "svc"
}

/// The base register token of `line`'s first memory operand (`sp` in
/// `str x0, [sp, #8]`), if it has one.
fn a64_mem_base(line: &str) -> Option<&str> {
    let open = line.find('[')?;
    let inner = &line[open + 1..];
    let base = inner.split([',', ']']).next()?.trim();
    (!base.is_empty()).then_some(base)
}

/// The bytes `[lo, hi)` (sp-relative) that a store through `[sp]` or
/// `[sp, #imm]` without writeback writes.  `None` for any other address or an
/// access size this does not know.
fn a64_sp_store_range(line: &str) -> Option<(i64, i64)> {
    let (m, ops) = line.trim().split_once(char::is_whitespace)?;
    let ops = ops.trim();
    let open = ops.find('[')?;
    let close = open + ops[open..].find(']')?;
    if !ops[close + 1..].trim().is_empty() {
        return None; // `]!` pre-index or `], #imm` post-index
    }
    let inner = ops[open + 1..close].trim();
    let off: i64 = if inner == "sp" {
        0
    } else {
        inner
            .strip_prefix("sp,")?
            .trim()
            .strip_prefix('#')?
            .parse()
            .ok()?
    };
    let first = ops[..open].split(',').next()?.trim();
    let reg_bytes = |r: &str| -> Option<i64> {
        match r.chars().next()? {
            'x' | 'd' => Some(8),
            'w' | 's' => Some(4),
            'h' => Some(2),
            'b' => Some(1),
            'q' => Some(16),
            _ => None,
        }
    };
    let size = match m {
        "strb" | "sturb" => 1,
        "strh" | "sturh" => 2,
        "str" | "stur" => reg_bytes(first)?,
        "stp" | "stnp" => 2 * reg_bytes(first)?,
        _ => return None,
    };
    Some((off, off + size))
}

/// Does `line` change sp?  A pre/post-indexed access through sp, or an
/// instruction naming sp as its destination (`sub sp, sp, #16`,
/// `mov sp, x29`).
fn a64_writes_sp(line: &str) -> bool {
    let Some((m, ops)) = line.trim().split_once(char::is_whitespace) else {
        return false;
    };
    let ops = ops.trim();
    if writeback_base(ops) == Some(31) {
        return true;
    }
    if m.starts_with("st") || m.starts_with("ld") || m.starts_with("prf") {
        return false;
    }
    ops.split(',').next().map(str::trim) == Some("sp")
}

/// Can a register other than sp or the frame pointer hold an address in this
/// function's frame?  True when any instruction computes one from sp or x29
/// (`add x0, sp, #32` for an address-taken local, `add x1, x29, #16` for a
/// va_list, `mov x0, x29` for `__builtin_frame_address`) or stores x29 (once
/// it holds this frame) anywhere but the prologue's push.  When false, a
/// store through any other base register cannot write a stack slot.
fn a64_frame_address_escapes(lines: &[String], kinds: &[LineKind], n: usize) -> bool {
    let frame_tok = |t: &str| t == "sp" || t == "x29" || t == "w29";
    (0..n).any(|m| {
        if matches!(
            kinds[m],
            LineKind::Nop | LineKind::Directive | LineKind::Label
        ) {
            return false;
        }
        let Some((mn, ops)) = lines[m].trim().split_once(char::is_whitespace) else {
            return false;
        };
        let ops = ops.trim();
        // Operands outside the memory operand; the base inside it is an
        // access, not a computed address.
        let regs_text = match ops.find('[') {
            Some(open) => &ops[..open],
            None => ops,
        };
        let mut regs = regs_text
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty());
        if mn.starts_with("st") {
            // Every register named before the address is a stored value; the
            // prologue's `stp x29, x30, [sp, #-N]!` stores the CALLER's x29.
            let push = writeback_base(ops) == Some(31) && ops.contains("]!");
            return !push && regs.any(frame_tok);
        }
        if mn.starts_with("ld") || mn.starts_with("prf") {
            return false; // registers before the address are written
        }
        if matches!(mn, "cmp" | "cmn" | "tst" | "ccmp" | "ccmn") {
            return regs.any(frame_tok);
        }
        // Data processing: the first operand is the destination, and sp or
        // x29 as the destination sets up or restores the frame
        // (`mov x29, sp`, `sub sp, sp, #16`, `mov sp, x29`).
        if regs.next().is_some_and(frame_tok) {
            return false;
        }
        regs.any(frame_tok)
    })
}

/// Can the loop `[top, end]` write the `[lo, hi)` sp-relative bytes a hoisted
/// slot load reads, or move sp under it?
fn loop_may_write_slot(
    lines: &[String],
    kinds: &[LineKind],
    top: usize,
    end: usize,
    (lo, hi): (i64, i64),
    frame_escapes: bool,
) -> bool {
    (top..=end).any(|m| {
        if matches!(
            kinds[m],
            LineKind::Nop | LineKind::Directive | LineKind::Label
        ) {
            return false;
        }
        let line = lines[m].as_str();
        if a64_writes_sp(line) {
            return true;
        }
        if !a64_may_write_memory(line) {
            return false;
        }
        if let Some((slo, shi)) = a64_sp_store_range(line) {
            return slo < hi && lo < shi;
        }
        let m0 = line.split_whitespace().next().unwrap_or("");
        if m0 == "svc" || m0 == "dc" || frame_escapes {
            return true;
        }
        // A store whose base is sp (register offset) or the frame pointer
        // addresses the frame; any other base cannot, the frame not escaping.
        matches!(a64_mem_base(line), Some("sp" | "x29") | None)
    })
}

/// Facts about one function that every loop of the hoist walk shares; rebuilt
/// after each transform, which restarts the walk.
struct HoistFacts {
    /// Line of every label the function defines.
    label_line: FxHashMap<String, usize>,
    /// Lines (other than the definition) naming each label.
    label_refs: FxHashMap<String, Vec<usize>>,
    /// Labels of this function named outside every function (a data table
    /// of label addresses): entries from an indirect branch.
    escaped: FxHashSet<String>,
    frame_escapes: bool,
    /// `abi_liveness`, computed on first use.
    live: Option<Option<Vec<u64>>>,
}

impl HoistFacts {
    fn build(lines: &[String], kinds: &[LineKind], n: usize, outside: &FxHashSet<String>) -> Self {
        let mut label_line: FxHashMap<String, usize> = FxHashMap::default();
        for m in 0..n {
            if kinds[m] == LineKind::Label {
                label_line.insert(lines[m].trim().trim_end_matches(':').to_string(), m);
            }
        }
        // Deleted lines keep their text with a `Nop` kind (a removed branch
        // to the next line still reads `b.lt .L3`): they reference nothing.
        let mut label_refs: FxHashMap<String, Vec<usize>> = FxHashMap::default();
        for m in 0..n {
            if matches!(kinds[m], LineKind::Label | LineKind::Nop) {
                continue;
            }
            for tok in lines[m].split(|c: char| !is_symbol_char(c)) {
                if label_line.contains_key(tok) {
                    label_refs.entry(tok.to_string()).or_default().push(m);
                }
            }
        }
        let escaped = label_line
            .keys()
            .filter(|name| outside.contains(name.as_str()))
            .cloned()
            .collect();
        HoistFacts {
            label_line,
            label_refs,
            escaped,
            frame_escapes: a64_frame_address_escapes(lines, kinds, n),
            live: None,
        }
    }

    fn live(&mut self, lines: &[String], kinds: &[LineKind], n: usize) -> Option<&[u64]> {
        self.live
            .get_or_insert_with(|| abi_liveness(lines, kinds, n))
            .as_deref()
    }
}

/// Where control goes when it leaves a loop: the line whose live-in set
/// must not contain the hoisted register (a label outside the loop, the line
/// after the backedge, or a `ret`/tail call inside it, whose own reads are in
/// its live-in set), or somewhere unknown.
#[derive(Clone, Copy)]
enum LoopExit {
    At(usize),
    Unknown,
}

/// The control flow inside one loop `[top, end]` (`end` is the backedge).
struct LoopShape {
    top: usize,
    block_of: Vec<usize>,
    succs: Vec<Vec<usize>>,
    /// Every way out of the loop, with the block it leaves from.
    exits: Vec<(usize, LoopExit)>,
}

impl LoopShape {
    /// `None` unless control enters the loop only at its top -- by falling
    /// into it or by a branch from above, both of which receive a copy of a
    /// hoisted sequence -- and every branch inside it is direct.  A label in
    /// the loop named by a branch from outside it (a side entry), by a
    /// branch below it, or by anything that is not a branch (a jump table's
    /// `.word`, an `adr`, a label-address table in a data section outside
    /// the function) is an entry that would bypass the copies.
    fn build(
        lines: &[String],
        kinds: &[LineKind],
        n: usize,
        top: usize,
        end: usize,
        facts: &HoistFacts,
    ) -> Option<LoopShape> {
        let is_transfer = |k: LineKind| {
            matches!(
                k,
                LineKind::Branch | LineKind::CondBranch | LineKind::CmpBranch | LineKind::Ret
            )
        };
        let is_branch = |k: LineKind| {
            matches!(
                k,
                LineKind::Branch | LineKind::CondBranch | LineKind::CmpBranch
            )
        };
        let mut block_of = vec![0usize; end - top + 1];
        let mut starts = vec![top];
        let mut region_labels: FxHashMap<&str, usize> = FxHashMap::default();
        for m in top..=end {
            if m > top && (kinds[m] == LineKind::Label || is_transfer(kinds[m - 1])) {
                starts.push(m);
            }
            block_of[m - top] = starts.len() - 1;
            if kinds[m] == LineKind::Label {
                region_labels.insert(lines[m].trim().trim_end_matches(':'), starts.len() - 1);
            }
            if kinds[m] == LineKind::Branch && lines[m].trim_start().starts_with("br ") {
                return None;
            }
        }
        let top_label = lines[top].trim().trim_end_matches(':');
        for &label in region_labels.keys() {
            if facts.escaped.contains(label) {
                return None;
            }
            for &q in facts.label_refs.get(label).map_or(&[][..], |v| &v[..]) {
                let inside = (top..=end).contains(&q);
                let entry = q < top && label == top_label;
                if !(is_branch(kinds[q]) && (inside || entry)) {
                    return None;
                }
            }
        }
        let nb = starts.len();
        let mut succs: Vec<Vec<usize>> = vec![Vec::new(); nb];
        let mut exits = Vec::new();
        let leave = |line: usize| {
            if line < n {
                LoopExit::At(line)
            } else {
                LoopExit::Unknown
            }
        };
        for b in 0..nb {
            let be = if b + 1 < nb { starts[b + 1] } else { end + 1 };
            let mut t = be;
            while t > starts[b] && matches!(kinds[t - 1], LineKind::Nop | LineKind::Directive) {
                t -= 1;
            }
            let last = if t > starts[b] { Some(t - 1) } else { None };
            let target = |l: usize| lines[l].trim().split_whitespace().next_back();
            let mut falls = true;
            match last.map(|l| kinds[l]) {
                Some(LineKind::Ret) => {
                    exits.push((b, LoopExit::At(t - 1)));
                    falls = false;
                }
                Some(k @ (LineKind::Branch | LineKind::CondBranch | LineKind::CmpBranch)) => {
                    let l = t - 1;
                    match target(l) {
                        Some(name) if region_labels.contains_key(name) => {
                            succs[b].push(region_labels[name]);
                        }
                        Some(name) if facts.label_line.contains_key(name) => {
                            exits.push((b, LoopExit::At(facts.label_line[name])));
                        }
                        // A tail call reads what it reads at the branch.
                        _ if k == LineKind::Branch => exits.push((b, LoopExit::At(l))),
                        _ => exits.push((b, LoopExit::Unknown)),
                    }
                    falls = k != LineKind::Branch;
                }
                _ => {}
            }
            if falls {
                if b + 1 < nb {
                    succs[b].push(b + 1);
                } else {
                    exits.push((b, leave(end + 1)));
                }
            }
        }
        Some(LoopShape {
            top,
            block_of,
            succs,
            exits,
        })
    }

    fn block(&self, line: usize) -> usize {
        self.block_of[line - self.top]
    }

    /// Blocks reachable from the loop top without passing through `barrier`.
    fn reachable_avoiding(&self, barrier: usize) -> Vec<bool> {
        let mut seen = vec![false; self.succs.len()];
        if barrier == 0 {
            return seen;
        }
        seen[0] = true;
        let mut stack = vec![0usize];
        while let Some(b) = stack.pop() {
            for &s in &self.succs[b] {
                if s != barrier && !seen[s] {
                    seen[s] = true;
                    stack.push(s);
                }
            }
        }
        seen
    }
}

/// The hoisting walk over one function's `lines`.
fn hoist_loop_invariant_remats_in(
    lines: &mut Vec<String>,
    kinds: &mut Vec<LineKind>,
    outside: &FxHashSet<String>,
) -> bool {
    let mut n = lines.len();
    let mut changed = false;
    let mut facts: Option<HoistFacts> = None;
    // Collect backward branches first (indices stable this pass: no inserts
    // happen until a transform commits, and after a commit we restart).
    let mut i = 0;
    while i < n {
        let is_backedge = matches!(
            kinds[i],
            LineKind::Branch | LineKind::CondBranch | LineKind::CmpBranch
        );
        if !is_backedge {
            i += 1;
            continue;
        }
        // Backedge target: the referenced label defined EARLIER.
        let target: String = {
            let toks: Vec<&str> = lines[i].split_whitespace().collect();
            match toks.into_iter().rev().find(|t| t.starts_with('.')) {
                Some(t) => t.trim_end_matches(':').to_string(),
                None => {
                    i += 1;
                    continue;
                }
            }
        };
        let target = target.as_str();
        // Process the last backedge to this header.  Treating an earlier
        // backedge as the loop end misses later entries that jump straight to
        // the label and therefore bypass the copy inserted immediately before
        // it (nbody -O2 hoisted an sp-slot base for the first of two
        // backedges, leaving the second entry with a stale x1).
        if ((i + 1)..n).any(|m| branch_targets(&lines[m], kinds[m], target)) {
            i += 1;
            continue;
        }
        let Some(top) = (0..i).rev().find(|&k| {
            kinds[k] == LineKind::Label && lines[k].trim().trim_end_matches(':') == target
        }) else {
            i += 1;
            continue;
        };
        // There must be a provable first entry that executes code immediately
        // before the header (fall-through) or an earlier branch we can seed.
        // A header preceded by an unconditional branch can be reached for the
        // first time from a side entry later in the textual region; placing a
        // copy before its label is then dead code (nbody's `.LBB14`).
        let prev_real = (0..top).rev().find(|&m| {
            !matches!(
                kinds[m],
                LineKind::Nop | LineKind::Directive | LineKind::Label
            )
        });
        let has_fallthrough_entry =
            prev_real.is_some_and(|m| !matches!(kinds[m], LineKind::Branch | LineKind::Ret));
        let has_earlier_entry_branch =
            (0..top).any(|m| branch_targets(&lines[m], kinds[m], target));
        if !has_fallthrough_entry && !has_earlier_entry_branch {
            i += 1;
            continue;
        }

        // Call-free loop: a call clobbers the caller-saved registers, and a
        // callee could write a slot through an escaped frame address.
        if (top..=i).any(|k| kinds[k] == LineKind::Call) {
            i += 1;
            continue;
        }
        let fx = facts.get_or_insert_with(|| HoistFacts::build(lines, kinds, n, outside));
        let Some(shape) = LoopShape::build(lines, kinds, n, top, i, fx) else {
            i += 1;
            continue;
        };
        // Candidate scan: every position in the loop, starting at the top.
        let mut transformed = false;
        let mut k = top;
        while k <= i {
            if kinds[k] == LineKind::Nop || lines[k].trim_start().starts_with(".cfi") {
                k += 1;
                continue;
            }
            let Some((seq_len, dest)) = pure_def_sequence(lines, kinds, n, k) else {
                k += 1;
                continue;
            };
            // x29 (the frame pointer) and x30 (the link register) are not
            // values a loop recomputes.
            if dest > 28 {
                k += 1;
                continue;
            }
            let seq_end = k + seq_len;
            // No other def of dest anywhere in the loop: once the sequence has
            // run, dest holds its value until the loop is left.
            let mut other_def = false;
            let mut m = top;
            while m <= i {
                if m >= k && m < seq_end {
                    m = seq_end;
                    continue;
                }
                if kinds[m] != LineKind::Nop
                    && !lines[m].trim_start().starts_with(".cfi")
                    && line_defines_gp(&lines[m], kinds[m], dest) == Some(true)
                {
                    other_def = true;
                    break;
                }
                m += 1;
            }
            if other_def {
                k += 1;
                continue;
            }
            // No mention of dest anywhere in the loop before the sequence.
            if (top..k).any(|m| line_mentions_reg(&lines[m], dest)) {
                k += 1;
                continue;
            }
            // All mentions after the sequence (to the backedge) are
            // use-first readers.
            let mut readers_ok = true;
            let mut m = seq_end;
            while m <= i {
                if line_mentions_reg(&lines[m], dest)
                    && line_defines_gp(&lines[m], kinds[m], dest) != Some(false)
                {
                    readers_ok = false;
                    break;
                }
                m += 1;
            }
            if !readers_ok {
                k += 1;
                continue;
            }
            // Every reader in the loop runs after the sequence: a reader in a
            // block the loop top reaches without passing the sequence's
            // block (a merge after `if (c) x = K;`) saw the value from before
            // the loop on the trips that skipped the definition, and would
            // see K after the hoist.
            let free = shape.reachable_avoiding(shape.block(k));
            if (top..=i).any(|m| {
                (m < k || m >= seq_end)
                    && free[shape.block(m)]
                    && kinds[m] != LineKind::Nop
                    && line_mentions_reg(&lines[m], dest)
            }) {
                k += 1;
                continue;
            }
            // sp-slot loads: nothing in the loop may write the slot or move
            // sp under it.
            if let LineKind::LoadSp {
                offset, is_word, ..
            } = kinds[k]
            {
                let bytes = (offset as i64, offset as i64 + if is_word { 4 } else { 8 });
                if loop_may_write_slot(lines, kinds, top, i, bytes, fx.frame_escapes) {
                    k += 1;
                    continue;
                }
            }
            // Entry edges: fallthrough (handled by inserting before the
            // label) plus every branch from ABOVE the loop that targets the
            // top. Entry branches must not read dest (the copy would change
            // what they see). Branches from inside the loop region to the
            // top are backedges — dest persists across them (nothing in the
            // loop defines it), no copy needed.
            let mut entry_branches: Vec<usize> = Vec::new();
            let mut ok = true;
            for m in 0..top {
                if branch_targets(&lines[m], kinds[m], target) {
                    if line_mentions_reg(&lines[m], dest) {
                        ok = false;
                        break;
                    }
                    entry_branches.push(m);
                }
            }
            if !ok {
                k += 1;
                continue;
            }
            // Where the transform changes dest outside the loop, nothing may
            // read it: on an exit from a block the top reaches without
            // passing the sequence (a trip that left before the sequence ever
            // ran held the older value; an exit after it holds the same value
            // either way), and on the fall-through path of a CONDITIONAL entry
            // branch, where the copy placed before the branch also runs.  The
            // exact liveness lets a later redefinition through; without it (a
            // jump table) dest must be a scratch register no line outside the
            // loop names.
            let bit = 1u64 << dest;
            let early_exits: Vec<LoopExit> = shape
                .exits
                .iter()
                .filter(|&&(b, _)| free[b])
                .map(|&(_, e)| e)
                .collect();
            let cond_entries: Vec<usize> = entry_branches
                .iter()
                .copied()
                .filter(|&m| kinds[m] != LineKind::Branch)
                .collect();
            if !early_exits.is_empty() || !cond_entries.is_empty() {
                let dead_outside = match fx.live(lines, kinds, n) {
                    Some(lb) => {
                        early_exits.iter().all(|e| match *e {
                            LoopExit::At(t) => lb[t] & bit == 0,
                            LoopExit::Unknown => false,
                        }) && cond_entries
                            .iter()
                            .all(|&m| m + 1 < n && lb[m + 1] & bit == 0)
                    }
                    None => {
                        (9..=18).contains(&dest)
                            && !(0..top).chain(i + 1..n).any(|m| {
                                kinds[m] != LineKind::Nop && line_mentions_reg(&lines[m], dest)
                            })
                    }
                };
                if !dead_outside {
                    k += 1;
                    continue;
                }
            }

            // ── transform: delete the in-loop sequence first (indices are
            //    still valid), then insert copies before every entry branch
            //    (descending order keeps earlier indices valid), then insert
            //    the fallthrough copy right before the (relocated) label. ──
            let seq_lines: Vec<String> = (k..seq_end).map(|q| lines[q].clone()).collect();
            let seq_kinds: Vec<LineKind> = (k..seq_end).map(|q| kinds[q]).collect();
            for _ in 0..seq_len {
                lines.remove(k);
                kinds.remove(k);
            }
            for &b in entry_branches.iter().rev() {
                for (off, l) in seq_lines.iter().enumerate() {
                    lines.insert(b + off, l.clone());
                    kinds.insert(b + off, seq_kinds[off]);
                }
            }
            let label_idx = (0..lines.len())
                .find(|&q| {
                    kinds[q] == LineKind::Label && lines[q].trim().trim_end_matches(':') == target
                })
                .unwrap_or(top);
            for (off, l) in seq_lines.iter().enumerate() {
                lines.insert(label_idx + off, l.clone());
                kinds.insert(label_idx + off, seq_kinds[off]);
            }
            transformed = true;
            break;
        }
        if transformed {
            changed = true;
            n = lines.len();
            facts = None; // stale: lines moved
            i = 0; // loop shape changed: rescan
            continue;
        }
        i += 1;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// End-to-end smoke test: `-g` must not change the emitted code, and the
    /// peephole must still optimize (the redundancy assertion).
    ///
    /// This test is deliberately NOT presented as pinning the leader rule. It
    /// was measured to pass with that rule reverted: the phantom block a hidden
    /// leader creates is EMPTY, and `Liveness` is a backward fixpoint that is
    /// compositional along a straight line, so an extra boundary cannot change
    /// its answer here. The rule itself is pinned by
    /// `peephole_common::first_live_row_bounds_and_runs`, by the RISC-V
    /// `hidden_debug_rows_do_not_add_blocks` structural test on the same shared
    /// helper, and by the i686 join test where the split DOES reach a meet.
    #[test]
    fn hidden_debug_rows_do_not_change_the_code() {
        let plain = "f:\n\tstr x1, [sp, #16]\n\tldr x2, [sp, #16]\n\tcmp x0, #0\n\tb.eq .L2\n\tb .L3\n.L2:\n\tmov x2, #1\n.L3:\n\tldr x3, [sp, #16]\n\tret\n";
        let debug = "f:\n.Llccc_inline_b_0_0_f:\n.loc 1 1 0\n\tstr x1, [sp, #16]\n.loc 1 2 0\n\tldr x2, [sp, #16]\n\tcmp x0, #0\n\tb.eq .L2\n.Llccc_inline_e_0_0_f:\n\tb .L3\n.Llccc_inline_e_0_1_f:\n.loc 1 3 0\n.L2:\n.Llccc_inline_b_0_2_f:\n\tmov x2, #1\n.Llccc_inline_e_0_2_f:\n.L3:\n.Llccc_inline_b_0_3_f:\n.loc 1 4 0\n\tldr x3, [sp, #16]\n.Llccc_inline_e_0_3_f:\n\tret\n";
        // Debug rows MUST survive into the assembly -- they are the line
        // table and the inline ranges -- so the two texts can never be equal
        // byte for byte. The property is that the CODE is equal once those
        // rows are removed, which is exactly what the shipped gate compares.
        fn code_rows(asm: &str) -> String {
            asm.lines()
                .filter(|l| {
                    let t = l.trim_start();
                    !(t.starts_with(".loc")
                        || t.starts_with(".file")
                        || t.starts_with(".Llccc_inline_b_")
                        || t.starts_with(".Llccc_inline_e_"))
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        let a = peephole_optimize(plain.to_string());
        let b = peephole_optimize(debug.to_string());
        let (a, b) = (code_rows(&a), code_rows(&b));
        assert_ne!(
            a.trim(),
            code_rows(plain).trim(),
            "peephole did nothing; test is vacuous"
        );
        assert!(
            b.contains(".L3:"),
            "the debug variant lost its join label: {b}"
        );
        assert_eq!(a, b, "-g changed the generated code");
    }

    /// Two system calls with register-variable operands, as nolibc and the
    /// kernel spell them: `svc 0` reads x8 and x0-x2 although no line after
    /// the staging names them before the next call overwrites x8 and x2.
    fn two_syscalls(name: &str) -> String {
        format!(
            concat!(
                ".text\n.globl {n}\n.type {n}, %function\n{n}:\n.cfi_startproc\n",
                "    stp x29, x30, [sp, #-48]!\n    mov x29, sp\n",
                "    add x0, sp, #16\n    str x0, [sp, #24]\n",
                "    movz x0, #1\n    movz x8, #64\n    ldr x1, [sp, #24]\n    movz x2, #17\n",
                "#APP\n    svc 0\n#NO_APP\n",
                "    str x0, [sp, #32]\n",
                "    mov x0, #0\n    movz x8, #93\n    mov x1, #0\n    mov x2, #0\n",
                "#APP\n    svc 0\n#NO_APP\n",
                "    ldp x29, x30, [sp], #48\n    ret\n",
                ".cfi_endproc\n.size {n}, .-{n}\n"
            ),
            n = name
        )
    }

    #[test]
    fn inline_asm_inputs_survive_a_later_overwrite() {
        let asm = two_syscalls("entry");
        let out = peephole_optimize(asm.clone());
        assert_eq!(
            out.trim_end(),
            asm.trim_end(),
            "a function with asm is left as emitted"
        );
        assert!(
            out.contains("movz x8, #64") && out.contains("movz x2, #17"),
            "{out}"
        );
    }

    #[test]
    fn the_quarantine_is_per_function() {
        // The neighbour without asm keeps its optimizations: the dead
        // `mov x0, #0` (overwritten before any read) still goes.
        let plain = concat!(
            ".globl g\n.type g, %function\ng:\n.cfi_startproc\n",
            "    mov x0, #0\n    mov x0, #7\n    ret\n",
            ".cfi_endproc\n.size g, .-g\n"
        );
        let asm = format!("{}{plain}", two_syscalls("entry"));
        let out = peephole_optimize(asm);
        assert!(
            out.contains("movz x8, #64") && out.contains("movz x2, #17"),
            "{out}"
        );
        let g = &out[out.find("g:").unwrap()..];
        assert!(
            !g.contains("mov x0, #0"),
            "the plain function is still optimized:\n{out}"
        );
    }

    #[test]
    fn a_function_without_unwind_tables_is_bounded_by_type_and_size() {
        // -fno-asynchronous-unwind-tables: no CFI, `.type`/`.size` only.
        let asm = two_syscalls("entry")
            .replace(".cfi_startproc\n", "")
            .replace(".cfi_endproc\n", "");
        let out = peephole_optimize(asm.clone());
        assert_eq!(out.trim_end(), asm.trim_end());
    }

    #[test]
    fn top_level_asm_is_left_alone() {
        let asm = concat!(
            "#APP\n#APP\n.globl _start\n_start:\n    mov x29, #0\n    mov x1, x1\n",
            "    bl entry\n1:\n    b 1b\n#NO_APP\n#NO_APP\n"
        );
        let out = peephole_optimize(asm.to_string());
        assert_eq!(out.trim_end(), asm.trim_end());
    }

    #[test]
    fn unbalanced_inline_asm_markers_leave_the_unit_unchanged() {
        let asm = two_syscalls("entry").replacen("#NO_APP\n", "", 1);
        let out = peephole_optimize(asm.clone());
        assert_eq!(out, asm);
    }

    /// `-g` rows are hidden from every pass: a row between a dead `mov` and
    /// its overwrite must not keep it (k_hashmix.c kept `mov x0, #0` at -O0).
    #[test]
    fn debug_rows_change_no_code() {
        let body = [
            "    stp x29, x30, [sp, #-64]!",
            "    mov x29, sp",
            "    mov x0, #0",
            "    str x0, [sp, #16]",
            "    mov x0, #0",
            "    sxtw x0, w0",
            "    str x0, [sp, #24]",
            "    ldp x29, x30, [sp], #64",
            "    ret",
        ];
        let plain = format!("f:\n{}\n", body.join("\n"));
        let rows: Vec<String> = body
            .iter()
            .enumerate()
            .map(|(n, l)| format!(".loc 1 {} 5\n{l}", n + 1))
            .collect();
        let debug = peephole_optimize(format!("f:\n{}\n", rows.join("\n")));
        let plain = peephole_optimize(plain);
        let code = |s: &str| {
            s.lines()
                .filter(|l| !l.starts_with(".loc"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert_eq!(code(&debug), code(&plain));
        assert_eq!(plain.matches("mov x0, #0").count(), 1, "{plain}");
        assert!(debug.contains(".loc 1 9 5\n    ret"), "{debug}");
        // Adjacency patterns step over rows (range_check_fold.c kept
        // `and; cmp #0` under -O2 -g) and over the zext chain's rows.
        for body in [
            [
                "    and w8, w7, #0xff",
                "    cmp w8, #0",
                "    b.eq .L1",
                "    mov x0, #1",
            ],
            [
                "    mov x3, x2",
                "    mov w3, w3",
                "    mov x4, x3",
                "    mov x0, x4",
            ],
        ] {
            let tail = ".L1:\n    ret\n";
            let plain = peephole_optimize(format!("f:\n{}\n{tail}", body.join("\n")));
            let rows: Vec<String> = body
                .iter()
                .enumerate()
                .map(|(n, l)| format!(".loc 1 {} 3\n{l}", n + 1))
                .collect();
            let debug = peephole_optimize(format!("f:\n{}\n{tail}", rows.join("\n")));
            assert_eq!(code(&debug), code(&plain), "{body:?}");
        }
        assert!(
            peephole_optimize("f:\n.loc 1 1 3\n    and w8, w7, #0xff\n.loc 1 2 3\n    cmp w8, #0\n    b.eq .L1\n    mov x0, #1\n.L1:\n    ret\n".into())
                .contains("ands w8, w7, #0xff")
        );
    }

    /// Run `coalesce_entry_copies` to a fixpoint and return the live text.
    fn coalesce_to_fixpoint(asm: &str) -> Vec<String> {
        let mut lines: Vec<String> = asm.lines().map(str::to_owned).collect();
        let mut kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let n = lines.len();
        let mut rounds = 0;
        while coalesce_entry_copies(&mut lines, &mut kinds, n) {
            rounds += 1;
            assert!(rounds < 64, "coalescing does not converge");
        }
        lines
            .into_iter()
            .zip(kinds)
            .filter(|(_, k)| *k != LineKind::Nop)
            .map(|(l, _)| l)
            .collect()
    }

    /// AAPCS64 check for one single-exit function: every callee-saved
    /// register the function writes must finally be reloaded from its own
    /// prologue slot, and no `ldp` may name one destination twice.
    fn callee_saved_contract(lines: &[String]) -> Result<(), String> {
        let slot_of = |l: &str| -> Option<i64> {
            let inner = l.split_once("[sp")?.1;
            let off = inner.split(']').next()?.trim_start_matches(',').trim();
            if off.is_empty() {
                return Some(0);
            }
            off.trim_start_matches('#').parse().ok()
        };
        let regs_of = |l: &str| -> Vec<u8> {
            l.split('[')
                .next()
                .unwrap_or("")
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .filter_map(|t| t.strip_prefix('x').and_then(|r| r.parse::<u8>().ok()))
                .collect()
        };
        let mut home = std::collections::HashMap::new();
        let mut body_start = 0;
        for (k, l) in lines.iter().enumerate() {
            let t = l.trim();
            if t.starts_with("stp x") || t.starts_with("str x") {
                if let Some(o) = slot_of(t) {
                    for (j, r) in regs_of(t).into_iter().enumerate() {
                        home.insert(r, o + 8 * j as i64);
                    }
                    body_start = k + 1;
                    continue;
                }
            }
            if t.starts_with("mov x29, sp") {
                continue;
            }
            if k > 0 && !t.ends_with(':') {
                break;
            }
        }
        let ret = lines
            .iter()
            .rposition(|l| l.trim() == "ret")
            .ok_or("no ret")?;
        let mut epi = ret;
        while epi > body_start {
            let t = lines[epi - 1].trim();
            if (t.starts_with("ldp x") || t.starts_with("ldr x")) && t.contains("[sp") {
                epi -= 1;
            } else {
                break;
            }
        }
        let mut finals: std::collections::HashMap<u8, Option<i64>> = Default::default();
        for l in &lines[epi..ret] {
            let t = l.trim();
            let rs = regs_of(t);
            if rs.len() == 2 && rs[0] == rs[1] {
                return Err(format!("duplicate ldp destination: {t}"));
            }
            let o = slot_of(t).filter(|_| !t.contains("], #"));
            for (j, r) in rs.into_iter().enumerate() {
                finals.insert(r, o.map(|o| o + 8 * j as i64));
            }
        }
        for l in &lines[body_start..ret] {
            let w = may_write_gp(l) | gp_operands(l, classify_line(l), false).1;
            for r in 19u8..=28 {
                if w & (1u64 << r) == 0 {
                    continue;
                }
                let want = home.get(&r).copied();
                let got = finals.get(&r).copied().flatten();
                if want.is_none() || got != want {
                    return Err(format!(
                        "x{r} written but finally restored from {got:?}, saved at {want:?}"
                    ));
                }
            }
        }
        Ok(())
    }

    const MIX_ENTRY: &str = "mix:\n    stp x29, x30, [sp, #-64]!\n    mov x29, sp\n    stp x19, x20, [sp, #16]\n    stp x21, x22, [sp, #32]\n    str x23, [sp, #48]\n    mov x21, x0\n    mov x22, x1\n    mov x23, x2\n    mov x4, #0\n    mov x0, #0\n    mov x19, #0\n    mov x20, x21\n    mov x21, x22\n    mov x22, x23\n.LBB1:\n    cmp x19, #128\n    b.lt .LBB2\n    b .LBB3\n.LBB2:\n    ldrsw x0, [x20]\n    mov x6, x0\n    ldrsw x0, [x21]\n    mov x7, x0\n    add w6, w6, w7\n    ldrsw x0, [x22]\n    mov x8, x0\n    add w6, w6, w8\n    add w4, w4, w6\n    mov x0, x4\n    str w0, [x20]\n    add x19, x19, #1\n    add x20, x20, #4\n    add x21, x21, #4\n    add x22, x22, #4\n    cmp x19, #128\n    b.lt .LBB2\n.LBB3:\n    mov x0, x4\n    ldp x19, x20, [sp, #16]\n    ldp x21, x22, [sp, #32]\n    ldr x23, [sp, #48]\n    ldp x29, x30, [sp], #64\n    ret\n";

    /// global_addr_pressure.c `mix` at -O2 once the generic Phase 2 homed the
    /// accumulator in x4: the entry run rewrites x21/x22 before copying into
    /// them, and composed renames returned x20's saved value in x21.
    #[test]
    fn entry_coalescing_keeps_every_callee_saved_restore() {
        let input: Vec<String> = MIX_ENTRY.lines().map(str::to_owned).collect();
        assert_eq!(callee_saved_contract(&input), Ok(()), "fixture premise");
        let miscompiled = MIX_ENTRY
            .replace("    mov x21, x0\n    mov x22, x1\n", "    mov x21, x0\n")
            .replace("ldp x19, x20, [sp, #16]", "ldp x19, x21, [sp, #16]")
            .replace("ldp x21, x22, [sp, #32]", "ldp x1, x23, [sp, #32]");
        let miscompiled: Vec<String> = miscompiled.lines().map(str::to_owned).collect();
        assert!(
            callee_saved_contract(&miscompiled).is_err(),
            "checker premise: the emitted miscompile must be rejected"
        );
        let out = coalesce_to_fixpoint(MIX_ENTRY);
        assert_eq!(callee_saved_contract(&out), Ok(()), "{}", out.join("\n"));
    }

    /// A renamed restore of `dst` must not overwrite a callee-saved `src`
    /// after that register's own restore: `ret` reads x19-x28.
    #[test]
    fn entry_coalescing_respects_the_return_read_of_callee_saved_sources() {
        let asm = "f:\n    stp x29, x30, [sp, #-32]!\n    mov x29, sp\n    str x19, [sp, #16]\n    str x20, [sp, #24]\n    mov x20, x19\n    add x0, x20, #1\n    ldr x19, [sp, #16]\n    ldr x20, [sp, #24]\n    ldp x29, x30, [sp], #32\n    ret\n";
        let out = coalesce_to_fixpoint(asm);
        assert_eq!(callee_saved_contract(&out), Ok(()), "{}", out.join("\n"));
    }

    /// A callee-saved `dst` already written in the entry run loses the
    /// caller's value when its restore is renamed, even into a dead scratch
    /// register that no liveness question can protect. The earlier write is a
    /// computation on purpose: an earlier *copy* would itself be coalesced
    /// away on the next round and hide the defect.
    #[test]
    fn entry_coalescing_rejects_a_callee_saved_dst_written_before_the_copy() {
        let asm = "f:\n    stp x29, x30, [sp, #-32]!\n    mov x29, sp\n    str x21, [sp, #16]\n    add x21, x0, #5\n    add x9, x21, #3\n    mov x21, x9\n    add x0, x21, #1\n    ldr x21, [sp, #16]\n    ldp x29, x30, [sp], #32\n    ret\n";
        let out = coalesce_to_fixpoint(asm);
        assert_eq!(callee_saved_contract(&out), Ok(()), "{}", out.join("\n"));
    }

    /// The entry copies of `int` parameters are 32-bit: they fold into the
    /// argument register when only W views of the home follow, all of them
    /// in one pass (six copies used to leave two behind), and the copy whose
    /// source the body overwrites while the home is live stays.
    #[test]
    fn entry_coalescing_folds_32_bit_parameter_copies() {
        let asm = "six:\n    mov w7, w0\n    mov w8, w1\n    mov w13, w2\n    mov w14, w3\n    mov w9, w4\n    mov w10, w5\n    madd w5, w8, w13, w7\n    sub w5, w5, w14\n    madd w0, w9, w10, w5\n    ret\n";
        let out = coalesce_to_fixpoint(asm);
        assert_eq!(
            out,
            [
                "six:",
                "    mov w10, w5",
                "    madd w5, w1, w2, w0",
                "    sub w5, w5, w3",
                "    madd w0, w4, w10, w5",
                "    ret",
            ],
            "{}",
            out.join("\n")
        );
        let mut lines: Vec<String> = asm.lines().map(str::to_owned).collect();
        let mut kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let n = lines.len();
        assert!(coalesce_entry_copies(&mut lines, &mut kinds, n));
        assert!(
            !coalesce_entry_copies(&mut lines, &mut kinds, n),
            "one call must reach the fixpoint"
        );
    }

    /// `mov w5, w0` leaves x5 = zext(w0) while x0 keeps the caller's upper
    /// half: a later 64-bit read of x5 forbids the fold.
    #[test]
    fn entry_coalescing_keeps_a_32_bit_copy_read_as_64_bits() {
        for asm in [
            "f:\n    mov w5, w0\n    add x0, x5, #1\n    ret\n",
            "f:\n    mov w5, w0\n    ldr w0, [x1, x5, lsl #2]\n    ret\n",
        ] {
            let out = coalesce_to_fixpoint(asm);
            assert!(
                out.iter().any(|l| l.trim() == "mov w5, w0"),
                "{}",
                out.join("\n")
            );
        }
    }

    /// x0/x1 carry the result to the caller: a copy INTO one of them is never
    /// renamed away, but x2-x7 are no result registers (`A64_RET_GP`).
    #[test]
    fn entry_coalescing_respects_only_the_result_registers_at_ret() {
        let keep = coalesce_to_fixpoint("f:\n    mov x1, x5\n    add x0, x1, #1\n    ret\n");
        assert!(
            keep.iter().any(|l| l.trim() == "mov x1, x5"),
            "{}",
            keep.join("\n")
        );
        let fold = coalesce_to_fixpoint("f:\n    mov x5, x2\n    add x0, x5, #1\n    ret\n");
        assert_eq!(
            fold,
            ["f:", "    add x0, x2, #1", "    ret"],
            "{}",
            fold.join("\n")
        );
    }

    /// `mov wN, wN` clears bits 63:32 of xN: unobservable before a W write of
    /// N that reads N only through its W view, observable otherwise.
    #[test]
    fn zext_self_move_goes_only_before_a_32_bit_overwrite() {
        let gone = peephole_optimize(
            "f:\n    mov w0, w0\n    and w0, w0, #0xff\n    fmov s0, w0\n    ret\n".to_string(),
        );
        assert!(!gone.contains("mov w0, w0"), "{gone}");
        assert!(gone.contains("and w0, w0, #0xff"), "{gone}");
        // W-view readers in between (the 32-bit count) do not see it either.
        let count = peephole_optimize(
            "f:\n    mov w0, w0\n    fmov s0, w0\n    cnt v0.8b, v0.8b\n    uaddlv h0, v0.8b\n    fmov w0, s0\n    ret\n"
                .to_string(),
        );
        assert!(!count.contains("mov w0, w0"), "{count}");
        assert!(count.contains("fmov s0, w0"), "{count}");
        for (body, why) in [
            ("    mov w0, w0\n    add x0, x0, #1\n", "64-bit read"),
            (
                "    mov w0, w0\n    add w1, w0, #1\n    mov x2, x0\n",
                "no overwrite",
            ),
            ("    mov w0, w0\n    str x0, [x1]\n", "64-bit store"),
            (
                "    mov w0, w0\n    fmov s0, w0\n    fmov d1, x0\n    mov w0, #1\n",
                "64-bit read after a W read",
            ),
            (
                "    mov w0, w0\n    svc #0\n    mov w0, #1\n",
                "the kernel reads x0",
            ),
        ] {
            let out = peephole_optimize(format!("f:\n{body}    ret\n"));
            assert!(out.contains("mov w0, w0"), "{why}: {out}");
        }
    }

    /// The in-place zero-extension of a 32-bit argument kept in its arrival
    /// register goes when no path reads bits 63:32 before N is redefined: a
    /// `ret` that does not return N, both arms of a W-view test, a loop that
    /// reads only the W view. Any X-view read on any path keeps it, and so
    /// does control flow the analysis cannot follow.
    #[test]
    fn zext_self_move_goes_when_no_path_reads_the_x_view() {
        let gone = [
            "f:\n    mov w4, w4\n    madd w0, w4, w5, w0\n    ret\n",
            "f:\n    mov w4, w4\n    cbz w4, .L1\n    sub w0, w0, w2\n    ret\n.L1:\n    mul w0, w1, w3\n    ret\n",
            "f:\n    mov w4, w4\n.L1:\n    add w0, w0, w4\n    subs w1, w1, #1\n    b.ne .L1\n    ret\n",
            // An X write that reads only the W view redefines all of x4.
            "f:\n    mov w4, w4\n    sxtw x4, w4\n    bl g\n    ret\n",
        ];
        for asm in gone {
            let out = peephole_optimize(asm.to_string());
            assert!(!out.contains("mov w4, w4"), "{asm}=>{out}");
        }
        let kept = [
            // x0 is the result register.
            "f:\n    mov w0, w0\n    ret\n",
            // One arm reads the X view.
            "f:\n    mov w4, w4\n    cbz w4, .L1\n    ret\n.L1:\n    mov x0, x4\n    ret\n",
            // A loop-carried X-view read.
            "f:\n    mov w4, w4\n.L1:\n    add x0, x0, x4\n    subs w1, w1, #1\n    b.ne .L1\n    ret\n",
            // A call may read its argument registers as 64-bit values.
            "f:\n    mov w5, w5\n    bl g\n    ret\n",
            // An indirect branch: no exact successor set.
            "f:\n    mov w4, w4\n    adr x17, .L1\n    br x17\n.L1:\n    ret\n",
        ];
        for asm in kept {
            let out = peephole_optimize(asm.to_string());
            let zext = asm.lines().nth(1).unwrap_or_default().trim().to_string();
            assert!(out.contains(&zext), "{asm}=>{out}");
        }
    }

    /// `mov xA, xS; mov wA, wA` is `mov wA, wS` whatever follows: xA ends as
    /// zext32(wS) either way and S is not touched.
    #[test]
    fn copy_then_zext_merges_into_one_32_bit_copy() {
        let out = peephole_optimize(
            "f:\n    mov x0, x4\n    mov w0, w0\n    cmp w0, #8\n    b.hs .L1\n    add x0, x0, #1\n.L1:\n    ret\n"
                .to_string(),
        );
        assert!(out.contains("mov w0, w4"), "{out}");
        assert!(
            !out.contains("mov x0, x4") && !out.contains("mov w0, w0"),
            "{out}"
        );
        // sp has no plain 32-bit move.
        let sp = peephole_optimize(
            "f:\n    mov x0, sp\n    mov w0, w0\n    str x0, [x1]\n    ret\n".to_string(),
        );
        assert!(
            sp.contains("mov x0, sp") && sp.contains("mov w0, w0"),
            "{sp}"
        );
    }

    /// An entry copy coalesces across unclassified mnemonics that name every
    /// register they touch (`ucvtf`, `csel`, `fmov`), never across a
    /// supervisor call, which reads x0-x8 unnamed.
    #[test]
    fn entry_copy_coalesces_across_named_operand_mnemonics() {
        let out = coalesce_to_fixpoint(
            "f:\n    mov w4, w0\n    ucvtf s16, w4\n    fmov s0, s16\n    ret\n",
        );
        assert_eq!(
            out,
            ["f:", "    ucvtf s16, w0", "    fmov s0, s16", "    ret"],
            "{}",
            out.join("\n")
        );
        let sel = coalesce_to_fixpoint(
            "f:\n    mov w8, w0\n    mov w9, w1\n    cmp w2, #0\n    csel w0, w8, w9, ne\n    ret\n",
        );
        assert_eq!(
            sel,
            ["f:", "    cmp w2, #0", "    csel w0, w0, w1, ne", "    ret"],
            "{}",
            sel.join("\n")
        );
        let svc = coalesce_to_fixpoint("f:\n    mov x8, x0\n    svc #0\n    mov x0, x8\n    ret\n");
        assert!(
            svc.iter().any(|l| l.trim() == "mov x8, x0"),
            "{}",
            svc.join("\n")
        );
    }

    /// A callee-saved row lives exactly as long as its save: deleting the
    /// save (or the half of a pair that named the register) drops the row,
    /// a surviving save keeps it, and the frame-record rows are not touched.
    #[test]
    fn orphaned_callee_save_rows_follow_their_saves() {
        let asm = "f:\n.cfi_startproc\n    stp x29, x30, [sp, #-48]!\n    .cfi_def_cfa_offset 48\n    .cfi_offset x29, -48\n    .cfi_offset x30, -40\n    mov x29, sp\n    .cfi_def_cfa_register x29\n    stp x19, x20, [sp, #16]\n    .cfi_offset x19, -32\n    .cfi_offset x20, -24\n    str d8, [sp, #32]\n    .cfi_offset d8, -16\n    mov x19, x0\n    ret\n.cfi_endproc\n";
        let mut lines: Vec<String> = asm.lines().map(str::to_owned).collect();
        let mut kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let n = lines.len();
        let live = |kinds: &[LineKind], lines: &[String]| -> Vec<String> {
            lines
                .iter()
                .zip(kinds)
                .filter(|(_, k)| **k != LineKind::Nop)
                .map(|(l, _)| l.trim().to_owned())
                .collect()
        };
        drop_orphaned_save_rows(&lines, &mut kinds, n);
        assert_eq!(
            live(&kinds, &lines).len(),
            n,
            "every save survives: no row goes"
        );
        // The d8 save is deleted; the pair is split down to x20.
        kinds[11] = LineKind::Nop;
        lines[8] = "    str x20, [sp, #24]".to_owned();
        kinds[8] = classify_line(&lines[8]);
        drop_orphaned_save_rows(&lines, &mut kinds, n);
        let out = live(&kinds, &lines);
        assert!(!out.iter().any(|l| l == ".cfi_offset d8, -16"), "{out:#?}");
        assert!(!out.iter().any(|l| l == ".cfi_offset x19, -32"), "{out:#?}");
        assert!(out.iter().any(|l| l == ".cfi_offset x20, -24"), "{out:#?}");
        assert!(out.iter().any(|l| l == ".cfi_offset x29, -48"), "{out:#?}");
        assert!(out.iter().any(|l| l == ".cfi_offset x30, -40"), "{out:#?}");
    }

    /// Coalescing an argument copy into a caller-saved home stays available.
    #[test]
    fn entry_coalescing_still_folds_a_plain_argument_copy() {
        let asm = "f:\n    mov x9, x1\n    add x0, x9, #1\n    ret\n";
        let out = coalesce_to_fixpoint(asm);
        assert!(
            out.iter().any(|l| l.trim() == "add x0, x1, #1"),
            "{}",
            out.join("\n")
        );
    }

    #[test]
    fn may_write_gp_covers_loads_pairs_writeback_and_exclusives() {
        let x = |r: u8| 1u64 << r;
        assert_eq!(may_write_gp("    ldp x21, x22, [sp, #32]"), x(21) | x(22));
        assert_eq!(may_write_gp("    ldrsw x0, [x20]"), x(0));
        assert_eq!(may_write_gp("    ldr x0, [x1], #8"), x(0) | x(1));
        assert_eq!(may_write_gp("    str x3, [x2, #16]!"), x(2));
        assert_eq!(may_write_gp("    str w0, [x20]"), 0);
        assert_eq!(may_write_gp("    stlxr w4, x5, [x6]"), x(4));
        assert_eq!(may_write_gp("    ldaddal x1, x2, [x3]"), x(1) | x(2) | x(3));
        assert_eq!(may_write_gp("    cmp x19, #128"), 0);
        assert_eq!(may_write_gp("    ldp q0, q1, [x0]"), 0);
        assert_eq!(may_write_gp("    fmov x2, d0"), x(2));
        assert_eq!(may_write_gp("    .cfi_offset x19, -48"), 0);
    }

    #[test]
    fn identical_blocks_with_different_fallthroughs_do_not_merge() {
        let asm = "f:\n    cbz x0, .Ldup\n.Lkeep:\n    mov x2, #1\n.Lkeep_next:\n    mov x3, #11\n    ret\n.Ldup:\n    mov x2, #1\n.Ldup_next:\n    mov x3, #22\n    ret\n";
        let mut lines: Vec<String> = asm.lines().map(str::to_owned).collect();
        let mut kinds: Vec<LineKind> = lines.iter().map(|line| classify_line(line)).collect();
        let n = lines.len();
        assert!(!merge_identical_blocks(&mut lines, &mut kinds, n));
        assert_eq!(kinds[7], LineKind::Label, "duplicate block was deleted");
    }

    #[test]
    fn identical_blocks_preserve_jump_table_data_references() {
        let asm = "f:\n    br x9\n.section .rodata\n.Ljt:\n    .word .Lkeep - .Ljt\n    .word .Ldup - .Ljt\n.section .text\n.Lkeep:\n    b .Ldone\n.Ldup:\n    b .Ldone\n.Ldone:\n    mov x0, #42\n    ret\n";
        let mut lines: Vec<String> = asm.lines().map(str::to_owned).collect();
        let mut kinds: Vec<LineKind> = lines.iter().map(|line| classify_line(line)).collect();
        let n = lines.len();
        assert!(!merge_identical_blocks(&mut lines, &mut kinds, n));
        let dup = lines.iter().position(|line| line == ".Ldup:").unwrap();
        assert_eq!(kinds[dup], LineKind::Label, "jump target was deleted");
    }

    #[test]
    fn identical_blocks_still_merge_without_data_references() {
        let asm = "f:\n    br x9\n.Lkeep:\n    b .Ldone\n.Ldup:\n    b .Ldone\n.Ldone:\n    mov x0, #42\n    ret\n";
        let mut lines: Vec<String> = asm.lines().map(str::to_owned).collect();
        let mut kinds: Vec<LineKind> = lines.iter().map(|line| classify_line(line)).collect();
        let n = lines.len();
        assert!(merge_identical_blocks(&mut lines, &mut kinds, n));
        let dup = lines.iter().position(|line| line == ".Ldup:").unwrap();
        assert_eq!(kinds[dup], LineKind::Nop, "plain duplicate was kept");
    }

    #[test]
    fn test_classify_store() {
        assert!(matches!(
            classify_line("    str x0, [sp, #16]"),
            LineKind::StoreSp {
                reg: 0,
                offset: 16,
                is_word: false
            }
        ));
        assert!(matches!(
            classify_line("    str w1, [sp, #24]"),
            LineKind::StoreSp {
                reg: 1,
                offset: 24,
                is_word: true
            }
        ));
    }

    #[test]
    fn test_classify_load() {
        assert!(matches!(
            classify_line("    ldr x0, [sp, #16]"),
            LineKind::LoadSp {
                reg: 0,
                offset: 16,
                is_word: false
            }
        ));
    }

    #[test]
    fn test_classify_loadsw() {
        assert!(matches!(
            classify_line("    ldrsw x0, [sp, #24]"),
            LineKind::LoadswSp { reg: 0, offset: 24 }
        ));
    }

    #[test]
    fn test_classify_move() {
        assert!(matches!(
            classify_line("    mov x14, x0"),
            LineKind::Move {
                dst: 14,
                src: 0,
                is_32bit: false
            }
        ));
    }

    #[test]
    fn test_classify_move_imm() {
        assert!(matches!(
            classify_line("    mov x0, #0"),
            LineKind::MoveImm { dst: 0 }
        ));
        assert!(matches!(
            classify_line("    mov x0, #-1"),
            LineKind::MoveImm { dst: 0 }
        ));
    }

    #[test]
    fn test_classify_branch() {
        assert_eq!(classify_line("    b .LBB1"), LineKind::Branch);
    }

    #[test]
    fn test_classify_cond_branch() {
        assert_eq!(classify_line("    b.ge .Lskip_0"), LineKind::CondBranch);
        assert_eq!(classify_line("    b.eq .LBB3"), LineKind::CondBranch);
    }

    #[test]
    fn test_classify_label() {
        assert_eq!(classify_line(".LBB1:"), LineKind::Label);
        assert_eq!(classify_line("sum_array:"), LineKind::Label);
    }

    #[test]
    fn test_classify_ret() {
        assert_eq!(classify_line("    ret"), LineKind::Ret);
    }

    #[test]
    fn test_classify_sxtw() {
        assert!(matches!(
            classify_line("    sxtw x0, w0"),
            LineKind::Sxtw { dst: 0, src: 0 }
        ));
    }

    #[test]
    fn test_adjacent_store_load_same_reg() {
        let input = "    str x0, [sp, #16]\n    ldr x0, [sp, #16]\n    ret\n";
        let result = peephole_optimize(input.to_string());
        // The load is forwarded to the store's register; with the sole reader
        // gone, GDSE additionally retires the now-dead store (nothing else in
        // the frame reads slot 16). Assert the observable forwarding result.
        assert!(!result.contains("ldr x0, [sp, #16]"));
        assert!(result.contains("ret"));
    }

    #[test]
    fn test_adjacent_store_load_diff_reg() {
        let input = "    str x0, [sp, #16]\n    ldr x1, [sp, #16]\n    add x2, x1, #1\n    ret\n";
        let result = peephole_optimize(input.to_string());
        // The load must never reach the final text: it is replaced by the
        // store's value (mov or propagated copy), and the then-dead store
        // is removed by DSE.
        assert!(
            !result.contains("ldr x1, [sp, #16]"),
            "load kept:\n{}",
            result
        );
        assert!(
            !result.contains("str x0, [sp, #16]"),
            "dead store kept:\n{}",
            result
        );
    }

    #[test]
    fn test_redundant_branch() {
        let input = "    b .LBB1\n.LBB1:\n    ret\n";
        let result = peephole_optimize(input.to_string());
        assert!(!result.contains("b .LBB1"));
        assert!(result.contains(".LBB1:"));
    }

    #[test]
    fn test_self_move() {
        let input = "    mov x0, x0\n    ret\n";
        let result = peephole_optimize(input.to_string());
        assert!(!result.contains("mov x0, x0"));
    }

    #[test]
    fn test_branch_over_branch_fusion() {
        let input = "    b.ge .Lskip_0\n    b .LBB2\n.Lskip_0:\n    b .LBB4\n";
        let result = peephole_optimize(input.to_string());
        // Should become: b.lt .LBB2 (inverted ge → lt)
        assert!(result.contains("b.lt .LBB2"));
        // The unconditional branch to LBB2 should be eliminated
        assert!(!result.contains("    b .LBB2\n"));
    }

    #[test]
    fn test_move_chain() {
        // The copy-of-copy chain must not survive: the fold (or equivalent
        // copy propagation) rewrites the sole read of x13 to its source, so
        // `mov x13, x0` disappears in one form or another.
        let input = "    mov x0, x14\n    mov x13, x0\n    add x15, x13, #1\n    ret\n";
        let result = peephole_optimize(input.to_string());
        assert!(
            !result.contains("mov x13, x0"),
            "chain not folded:\n{}",
            result
        );
        assert!(
            result.contains("add x15, x14, #1"),
            "value flow lost:\n{}",
            result
        );
    }

    #[test]
    fn test_move_imm_chain() {
        let input = "    mov x0, #0\n    mov x14, x0\n    add x15, x14, #1\n    ret\n";
        let result = peephole_optimize(input.to_string());
        assert!(
            !result.contains("mov x14, x0"),
            "chain not folded:\n{}",
            result
        );
        assert!(
            result.contains("mov x14, #0"),
            "immediate not retargeted:\n{}",
            result
        );
    }

    #[test]
    fn test_store_loadsw_fusion() {
        let input = "    str w1, [sp, #24]\n    ldrsw x0, [sp, #24]\n    ret\n";
        let result = peephole_optimize(input.to_string());
        assert!(!result.contains("ldrsw"));
        assert!(result.contains("sxtw x0, w1"));
    }

    // ── Pass 8: loop-invariant remat hoisting tests ────────────────────

    #[test]
    fn test_invar_hoist_slot_load() {
        // The seed load sits in a conditional block inside the loop; the
        // slot is written only before the loop. The load moves above the
        // loop top (and before the entry branch), the loop body loses it.
        let input = concat!(
            "main:\n",
            "    mov w0, #7\n",
            "    str w0, [sp, #40]\n",
            "    b.lt .LBB10\n",
            "    ldr w2, [sp, #40]\n",
            ".LBB10:\n",
            "    ldr w2, [sp, #40]\n",
            "    add w3, w2, #1\n",
            "    add w20, w20, #1\n",
            "    cmp w20, #100\n",
            "    b.lt .LBB10\n",
            "    ret\n",
        );
        let result = peephole_optimize(input.to_string());
        let body = result.split(".LBB10:").nth(1).unwrap_or("");
        let body_end = body.find("    ret").unwrap_or(body.len());
        let loop_body = &body[..body_end];
        assert!(
            !loop_body.contains("[sp, #40]"),
            "load not hoisted from loop body:\n{}",
            result
        );
        // Empirically-verified shape: exactly one hoisted copy directly
        // before the loop-top label (outside the loop text), the entry
        // branch fed by an equivalent pure def (pass 6 may thread it to
        // `mov w2, w0` — value-identical), and w2 defined on every entry.
        let pre = &result[..result.find(".LBB10:").unwrap()];
        assert_eq!(
            pre.matches("ldr w2, [sp, #40]").count(),
            1,
            "label copy missing or duplicated:\n{}",
            result
        );
        assert!(
            pre.contains("mov w2, w0") || pre.contains("ldr w2, [sp, #40]\n    b.lt"),
            "entry path not fed:\n{}",
            result
        );
    }

    /// The hoist walks one CFI-delimited function at a time: a later
    /// function's mention of the register is not a reader after the loop
    /// (it blocked the hoist when the scan ran to the end of the module),
    /// and a hoist in the first function -- which inserts lines -- leaves
    /// the second function's own hoist intact.
    #[test]
    fn test_invar_hoist_is_function_local() {
        let looped = |name: &str| {
            format!(
                concat!(
                    "{n}:\n.cfi_startproc\n",
                    "    mov w0, #7\n",
                    "    str w0, [sp, #40]\n",
                    "    b.lt .L{n}\n",
                    ".L{n}:\n",
                    "    ldr w2, [sp, #40]\n",
                    "    add w3, w2, #1\n",
                    "    add w20, w20, #1\n",
                    "    cmp w20, #100\n",
                    "    b.lt .L{n}\n",
                    "    ret\n",
                    ".cfi_endproc\n",
                ),
                n = name
            )
        };
        let reader = "other:\n.cfi_startproc\n    str w2, [x0]\n    ret\n.cfi_endproc\n";
        let input = format!("{}{}{}", looped("first"), reader, looped("second"));
        let result = peephole_optimize(input);
        for name in ["first", "second"] {
            let body = result.split(&format!(".L{name}:")).nth(1).unwrap_or("");
            let loop_body = &body[..body.find("    ret").unwrap_or(body.len())];
            assert!(
                !loop_body.contains("[sp, #40]"),
                "{name}: load not hoisted from the loop:\n{result}"
            );
        }
        assert!(result.contains("other:\n.cfi_startproc\n    str w2, [x0]\n    ret\n"));
    }

    #[test]
    fn test_invar_hoist_waits_for_last_backedge() {
        let input = concat!(
            "main:\n",
            ".Ltop:\n",
            "    ldr x1, [sp, #32]\n",
            "    add x2, x1, x3\n",
            "    cmp x20, #5\n",
            "    b.lt .Ltop\n",
            "    mov x1, x4\n",
            "    cmp x21, #5\n",
            "    b.lt .Ltop\n",
            "    ret\n",
        );
        let result = peephole_optimize(input.to_string());
        let body = result.split(".Ltop:\n").nth(1).unwrap_or("");
        assert!(
            body.starts_with("    ldr x1, [sp, #32]"),
            "earlier backedge caused a bypassable hoist:\n{result}"
        );
    }

    #[test]
    fn test_invar_hoist_blocked_by_in_loop_store() {
        // The loop stores into the slot: the load must stay.
        let input = concat!(
            "main:\n",
            "    mov w0, #7\n",
            "    str w0, [sp, #40]\n",
            "    b.lt .LBB10\n",
            ".LBB10:\n",
            "    ldr w2, [sp, #40]\n",
            "    add w3, w2, #1\n",
            "    str w3, [sp, #40]\n",
            "    add w20, w20, #1\n",
            "    cmp w20, #100\n",
            "    b.lt .LBB10\n",
            "    ret\n",
        );
        let result = peephole_optimize(input.to_string());
        let after = result
            .split(".LBB10:")
            .nth(1)
            .unwrap_or("")
            .trim_start_matches('\n');
        assert!(
            after.starts_with("    ldr w2, [sp, #40]"),
            "load moved despite in-loop store:\n{}",
            result
        );
    }

    #[test]
    fn test_invar_hoist_blocked_by_post_loop_reader() {
        // w2 is read after the loop, and the load sits in a block the loop
        // top can skip: a run whose every trip skipped it leaves the loop
        // with the older w2, which the hoist would replace.
        let input = concat!(
            "main:\n",
            "    mov w0, #7\n",
            "    str w0, [sp, #40]\n",
            "    b.lt .LBB10\n",
            ".LBB10:\n",
            "    cbz w21, .LBB11\n",
            "    ldr w2, [sp, #40]\n",
            "    str w2, [x22]\n",
            ".LBB11:\n",
            "    add w20, w20, #1\n",
            "    cmp w20, #100\n",
            "    b.lt .LBB10\n",
            "    add w5, w2, #9\n",
            "    ret\n",
        );
        let result = hoist_only(input);
        assert_eq!(result, input, "hoisted despite post-loop reader");
    }

    /// Run the hoist alone over `asm`.
    fn hoist_only(asm: &str) -> String {
        let mut lines: Vec<String> = asm.lines().map(str::to_string).collect();
        let mut kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let n = lines.len();
        hoist_loop_invariant_remats(&mut lines, &mut kinds, n);
        let mut out = lines.join("\n");
        out.push('\n');
        out
    }

    /// The text between `label:` and the last branch back to it.
    fn loop_text<'a>(asm: &'a str, label: &str) -> &'a str {
        let start = asm.find(&format!("{label}:\n")).expect("loop label");
        let tail = &asm[start..];
        let end = tail.rfind(&format!(" {label}\n")).expect("backedge");
        &tail[..end]
    }

    /// A definition in the loop's first block runs on every trip before
    /// anything else, so every exit sees its value whether or not it was
    /// hoisted: a reader after the loop does not block the hoist.
    #[test]
    fn test_invar_hoist_header_def_ignores_post_loop_reader() {
        let input = concat!(
            "f:\n.cfi_startproc\n",
            "    mov w0, #7\n",
            "    str w0, [sp, #40]\n",
            ".LBB10:\n",
            "    ldr w2, [sp, #40]\n",
            "    add w20, w20, w2\n",
            "    cmp w20, #100\n",
            "    b.lt .LBB10\n",
            "    add w0, w2, #9\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        let result = hoist_only(input);
        assert!(!loop_text(&result, ".LBB10").contains("ldr w2"), "{result}");
        assert!(
            result.contains("    ldr w2, [sp, #40]\n.LBB10:\n"),
            "{result}"
        );
    }

    /// `if (c) x = K;` inside the loop, `x` read after the merge: the trips
    /// that skip the definition read the value from before the loop.
    #[test]
    fn test_invar_hoist_needs_the_def_to_dominate_its_readers() {
        let looped = |guard: &str| {
            format!(
                concat!(
                    "f:\n.cfi_startproc\n",
                    "    mov x9, x2\n",
                    "    mov x6, #0\n",
                    ".LBB2:\n",
                    "    ldr x0, [x20]\n",
                    "{}",
                    "    movz x9, #26505\n",
                    "    movk x9, #9029, lsl #16\n",
                    ".LBB4:\n",
                    "    add x6, x6, x9\n",
                    "    add x20, x20, #8\n",
                    "    cmp x20, x21\n",
                    "    b.lt .LBB2\n",
                    "    mov x0, x6\n",
                    "    ret\n",
                    ".cfi_endproc\n",
                ),
                guard
            )
        };
        let conditional = looped("    cbz x0, .LBB4\n");
        assert_eq!(hoist_only(&conditional), conditional);
        // The same definition on every trip moves.
        let straight = looped("    str x0, [x22]\n");
        let result = hoist_only(&straight);
        assert!(!loop_text(&result, ".LBB2").contains("movz"), "{result}");
        assert!(
            result.contains("    movk x9, #9029, lsl #16\n.LBB2:\n"),
            "{result}"
        );
    }

    /// The inner loop defines x9 only on some trips and the outer loop reads
    /// it at its top -- textually BEFORE the inner loop, where a scan of the
    /// lines after the loop never looked.
    #[test]
    fn test_invar_hoist_sees_readers_above_the_loop() {
        let input = concat!(
            "f:\n.cfi_startproc\n",
            "    mov x9, #7\n",
            "    mov x6, #0\n",
            ".LBB13:\n",
            "    add x6, x6, x9\n",
            "    mov x23, #0\n",
            ".LBB16:\n",
            "    ldr x0, [x24]\n",
            "    cbz x0, .LBB18\n",
            "    movz x9, #9029\n",
            "    movk x9, #1, lsl #16\n",
            "    str x23, [x20]\n",
            ".LBB18:\n",
            "    add x23, x23, #1\n",
            "    cmp x23, x19\n",
            "    b.lt .LBB16\n",
            "    add x22, x22, #1\n",
            "    cmp x22, x25\n",
            "    b.lt .LBB13\n",
            "    mov x0, x6\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        assert_eq!(hoist_only(input), input);
    }

    /// A later redefinition is not a reader: exact liveness lets the hoist
    /// through where a textual "no mention after the loop" refused it.
    #[test]
    fn test_invar_hoist_ignores_a_later_redefinition() {
        let input = concat!(
            "f:\n.cfi_startproc\n",
            "    mov x6, #0\n",
            ".Ltop:\n",
            "    cbz x4, .Lskip\n",
            "    adrp x9, tbl\n",
            "    add x9, x9, :lo12:tbl\n",
            "    str x6, [x9]\n",
            ".Lskip:\n",
            "    subs x3, x3, #1\n",
            "    b.ne .Ltop\n",
            "    mov x9, x6\n",
            "    add x0, x9, #1\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        let result = hoist_only(input);
        assert!(!loop_text(&result, ".Ltop").contains("adrp"), "{result}");
        assert!(
            result.contains("    add x9, x9, :lo12:tbl\n.Ltop:\n"),
            "{result}"
        );
    }

    /// A branch from above into the middle of the loop enters it without
    /// passing the copies placed at its top.
    #[test]
    fn test_invar_hoist_refuses_side_entries() {
        let input = concat!(
            "f:\n.cfi_startproc\n",
            "    mov x9, #5\n",
            "    mov x6, #0\n",
            "    cbz x3, .Lmid\n",
            ".Ltop:\n",
            "    movz x9, #77\n",
            "    add x6, x6, x9\n",
            ".Lmid:\n",
            "    add x6, x6, x9\n",
            "    subs x4, x4, #1\n",
            "    b.ne .Ltop\n",
            "    mov x0, x6\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        assert_eq!(hoist_only(input), input);
        // An address-taken label inside the loop is an entry too.
        let taken = input.replace("    cbz x3, .Lmid\n", "    adr x12, .Lmid\n");
        assert_eq!(hoist_only(&taken), taken);
    }

    /// A label-address table (`static void *t[] = { &&mid }`) is emitted in
    /// a data section outside the function: the label it names is an entry
    /// for the function's indirect branch that its own lines never name.
    #[test]
    fn test_invar_hoist_sees_label_tables_outside_the_function() {
        let func = concat!(
            "f:\n.cfi_startproc\n",
            "    mov x9, #5\n",
            "    mov x6, #0\n",
            "    ldr x12, [x13]\n",
            "    cbz x3, .Lgo\n",
            ".Ltop:\n",
            "    movz x9, #77\n",
            "    add x6, x6, x9\n",
            ".Lmid:\n",
            "    add x6, x6, x9\n",
            "    subs x4, x4, #1\n",
            "    b.ne .Ltop\n",
            "    mov x0, x6\n",
            "    ret\n",
            ".Lgo:\n",
            "    br x12\n",
            ".cfi_endproc\n",
        );
        // Nothing names .Lmid: the hoist goes ahead.
        let result = hoist_only(func);
        assert!(!loop_text(&result, ".Ltop").contains("movz"), "{result}");
        for label in [".Lmid", ".Ltop"] {
            for table in [
                format!(".section .data\nt:\n    .xword {label}\n.text\n{func}"),
                format!("{func}.section .data\nt:\n    .xword {label}\n"),
            ] {
                assert_eq!(hoist_only(&table), table);
            }
        }
    }

    /// The copy placed before a conditional entry branch also runs on its
    /// fall-through path, which here returns the older x9.
    #[test]
    fn test_invar_hoist_respects_a_conditional_entry_fallthrough() {
        let input = concat!(
            "f:\n.cfi_startproc\n",
            "    mov x9, #3\n",
            "    cmp x3, #0\n",
            "    b.gt .Ltop\n",
            "    add x0, x9, #1\n",
            "    ret\n",
            ".Ltop:\n",
            "    movz x9, #500\n",
            "    add x6, x6, x9\n",
            "    subs x3, x3, #1\n",
            "    b.ne .Ltop\n",
            "    mov x0, x6\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        assert_eq!(hoist_only(input), input);
        // With the fall-through path redefining x9 first, the copy is dead
        // there and the hoist goes ahead.
        let dead = input.replace(
            "    add x0, x9, #1\n",
            "    mov x9, #1\n    add x0, x9, #1\n",
        );
        let result = hoist_only(&dead);
        assert!(!loop_text(&result, ".Ltop").contains("movz"), "{result}");
        assert!(
            result.contains("    movz x9, #500\n    b.gt .Ltop\n"),
            "{result}"
        );
    }

    /// Implicit readers after the loop: a tail call reads its arguments and
    /// a `ret` reads x0 although neither names the register.
    #[test]
    fn test_invar_hoist_sees_implicit_abi_readers() {
        let looped = |reg: &str, tail: &str| {
            format!(
                concat!(
                    "f:\n.cfi_startproc\n",
                    "    mov x6, #0\n",
                    ".Ltop:\n",
                    "    cbz x4, .Lskip\n",
                    "    movz {r}, #1234\n",
                    "    str {r}, [x5]\n",
                    ".Lskip:\n",
                    "    subs x3, x3, #1\n",
                    "    b.ne .Ltop\n",
                    "{t}",
                    ".cfi_endproc\n",
                ),
                r = reg,
                t = tail
            )
        };
        for (reg, tail) in [
            ("x1", "    mov x0, x6\n    b callee\n"),
            ("x0", "    ret\n"),
            ("x8", "    bl other\n    ret\n"),
        ] {
            let input = looped(reg, tail);
            assert_eq!(hoist_only(&input), input, "{reg} read by `{tail}`");
        }
        // x10 is read by none of them.
        let input = looped("x10", "    mov x0, x6\n    b callee\n");
        let result = hoist_only(&input);
        assert!(!loop_text(&result, ".Ltop").contains("movz"), "{result}");
    }

    /// A slot load stays while the loop can write the slot: through a
    /// pointer once the frame address escapes, with a store pair or a byte
    /// store that overlaps it, or with sp moving under it.
    #[test]
    fn test_invar_hoist_slot_load_needs_an_unwritten_slot() {
        let looped = |pre: &str, store: &str| {
            format!(
                concat!(
                    "f:\n.cfi_startproc\n",
                    "{p}",
                    "    mov x11, #0\n",
                    ".Ltop:\n",
                    "    ldr x9, [sp, #24]\n",
                    "    add x11, x11, x9\n",
                    "{s}",
                    "    subs x3, x3, #1\n",
                    "    b.ne .Ltop\n",
                    "    mov x0, x11\n",
                    "    ret\n",
                    ".cfi_endproc\n",
                ),
                p = pre,
                s = store
            )
        };
        for (pre, store) in [
            ("    add x10, sp, #24\n", "    str x11, [x10]\n"),
            ("    add x10, x29, #8\n", "    str x11, [x10]\n"),
            ("", "    str x11, [x29, #24]\n"),
            ("", "    stp x11, x12, [sp, #16]\n"),
            ("", "    strb w11, [sp, #31]\n"),
            ("", "    str q0, [sp, #16]\n"),
            ("", "    str x11, [sp, #-16]!\n    ldr x11, [sp], #16\n"),
            ("", "    sub sp, sp, #16\n    add sp, sp, #16\n"),
            ("", "    ldadd x11, x12, [x10]\n    add x10, sp, #0\n"),
        ] {
            let input = looped(pre, store);
            assert_eq!(hoist_only(&input), input, "pre `{pre}` store `{store}`");
        }
        // Stores that cannot reach the slot: a disjoint sp slot, and a
        // pointer while no frame address escapes.
        for store in ["    str x11, [sp, #32]\n", "    str x11, [x10]\n"] {
            let input = looped("", store);
            let result = hoist_only(&input);
            assert!(
                !loop_text(&result, ".Ltop").contains("[sp, #24]"),
                "`{store}`: {result}"
            );
        }
    }

    #[test]
    fn branch_census_charges_alignment_padding() {
        assert_eq!(directive_insn_bound("    .p2align 4,,10"), 4);
        assert_eq!(directive_insn_bound(".p2align 3"), 2);
        assert_eq!(directive_insn_bound(".align 2"), 1);
        assert_eq!(directive_insn_bound(".balign 64"), 16);
        assert_eq!(directive_insn_bound(".cfi_startproc"), 1);
        assert_eq!(directive_insn_bound(".p2alignx 4"), 1);
        let lines: Vec<String> = ["    b.eq .L1", ".p2align 5", "    nop", ".L1:"]
            .iter()
            .map(|l| l.to_string())
            .collect();
        let kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let census = BranchCensus::new(&lines, &kinds);
        assert_eq!(census.distance(0, ".L1"), Some(1 + 8 + 1));
        assert_eq!(census.distance(0, ".L2"), None);
    }

    /// A function whose only loop sits at its very start and that never
    /// returns: the first sweep of the dataflow moves the header's live-in
    /// without changing any live-out a block already read, and must not stop
    /// there with the loop-carried read missing from the latch.
    #[test]
    fn liveness_reaches_the_fixed_point_without_a_ret() {
        let lines: Vec<String> = [".Ltop:", "    add x10, x10, x9", ".Lmid:", "    b .Ltop"]
            .iter()
            .map(|l| l.to_string())
            .collect();
        let kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let lv = Liveness::build(&lines, &kinds, 0, lines.len(), false).expect("resolvable");
        assert_eq!(lv.live_after(1, 9), Some(true));
        assert_eq!(lv.live_after(1, 10), Some(true));
        let abi = abi_liveness(&lines, &kinds, lines.len()).expect("resolvable");
        assert_ne!(abi[3] & (1 << 9), 0);
    }

    /// What is live after a branch is what its successors read: the taken
    /// edge's reads as well as the fall-through's after a conditional
    /// branch, and the target's alone after `b` (whose next line is no
    /// successor).
    #[test]
    fn liveness_after_a_branch_is_every_successor_live_in() {
        let lines: Vec<String> = [
            "f:",
            "    cbz x0, .L1",
            "    mov x0, x10",
            "    b .L2",
            ".L1:",
            "    mov x0, x9",
            "    ret",
            ".L2:",
            "    add x0, x0, x11",
            "    ret",
        ]
        .iter()
        .map(|l| l.to_string())
        .collect();
        let kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let lv = Liveness::build(&lines, &kinds, 0, lines.len(), true).expect("resolvable");
        // After `cbz`: x9 on the taken edge, x10 and x11 on the fall-through.
        for reg in [9, 10, 11] {
            assert_eq!(lv.live_after(1, reg), Some(true), "x{reg}");
        }
        assert_eq!(lv.live_after(1, 12), Some(false));
        // After `b .L2`: x11 only -- not x9, which `.L1` (the next line) reads.
        assert_eq!(lv.live_after(3, 11), Some(true));
        assert_eq!(lv.live_after(3, 9), Some(false));
        assert_eq!(lv.live_after(3, 10), Some(false));
        // A flag model over the same text: NZCV set before a `b.lt` and read
        // on its taken edge only is live after the branch.
        let lines: Vec<String> = [
            "f:",
            "    cmp w0, #0",
            "    b.lt .L1",
            "    ret",
            ".L1:",
            "    cset w0, eq",
            "    ret",
        ]
        .iter()
        .map(|l| l.to_string())
        .collect();
        let kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let flags = Liveness::build_with(&lines, &kinds, 0, lines.len(), |k| {
            flag_operands(&lines[k], kinds[k])
        })
        .expect("resolvable");
        assert_eq!(flags.live_after(2, 0), Some(true));
        assert_eq!(flags.live_after(1, 0), Some(true));
        assert_eq!(flags.live_after(5, 0), Some(false));
    }

    #[test]
    fn test_invar_hoist_blocked_by_call() {
        let input = concat!(
            "main:\n",
            "    mov w0, #7\n",
            "    str w0, [sp, #40]\n",
            "    b.lt .LBB10\n",
            ".LBB10:\n",
            "    ldr w2, [sp, #40]\n",
            "    bl helper\n",
            "    add w20, w20, #1\n",
            "    cmp w20, #100\n",
            "    b.lt .LBB10\n",
            "    ret\n",
        );
        let result = peephole_optimize(input.to_string());
        let after = result
            .split(".LBB10:")
            .nth(1)
            .unwrap_or("")
            .trim_start_matches('\n');
        assert!(
            after.starts_with("    ldr w2, [sp, #40]"),
            "hoisted despite call in loop:\n{}",
            result
        );
    }

    // ── Pass 6: spill-slot threading tests ─────────────────────────────

    #[test]
    fn test_spill_thread_basic() {
        // str + clobbered source + reload in one window: both disappear into
        // a scratch-threaded move pair (census: 1 store, 1 load).
        let input = concat!(
            "main:\n",
            "    mov x1, x3\n",
            "    str x0, [sp, #24]\n",
            "    add x0, x1, x3\n",
            "    ldr x0, [sp, #24]\n",
            "    str w0, [x9]\n",
            "    ret\n",
        );
        let result = peephole_optimize(input.to_string());
        assert!(
            !result.contains("[sp, #24]"),
            "slot round-trip survived:\n{}",
            result
        );
        assert!(
            result.contains("mov x2, x0"),
            "scratch move missing:\n{}",
            result
        );
    }

    #[test]
    fn test_spill_thread_keeps_slot_for_other_reader() {
        // A second load in a later block: the store must survive.
        let input = concat!(
            "main:\n",
            "    str x0, [sp, #8]\n",
            "    add x0, x1, x3\n",
            "    ldr x0, [sp, #8]\n",
            "    cbz x0, .LBB1\n",
            ".LBB1:\n",
            "    ldr x5, [sp, #8]\n",
            "    ret\n",
        );
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("str x0, [sp, #8]"),
            "store wrongly deleted:\n{}",
            result
        );
    }

    #[test]
    fn test_spill_thread_word_store_ldrsw() {
        // w-store + ldrsw reload: sxtw from the threaded scratch.
        let input = concat!(
            "main:\n",
            "    str w1, [sp, #12]\n",
            "    add w1, w2, w3\n",
            "    ldrsw x0, [sp, #12]\n",
            "    ret\n",
        );
        let result = peephole_optimize(input.to_string());
        assert!(!result.contains("ldrsw"), "ldrsw survived:\n{}", result);
        assert!(
            result.contains("sxtw x0, w"),
            "sxtw from scratch missing:\n{}",
            result
        );
    }

    #[test]
    fn test_spill_thread_call_blocks() {
        // A call in the window: no rewrite (the scratch could be clobbered
        // by the call and the value is caller-saved).
        let input = concat!(
            "main:\n",
            "    str x0, [sp, #16]\n",
            "    bl helper\n",
            "    ldr x0, [sp, #16]\n",
            "    ret\n",
        );
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("ldr x0, [sp, #16]"),
            "window crossed a call:\n{}",
            result
        );
    }

    // ── Pass 7: adrp remat CSE tests ───────────────────────────────────

    #[test]
    fn test_adrp_cse_same_reg() {
        let input = concat!(
            "main:\n",
            "    adrp x0, ring\n",
            "    add x0, x0, :lo12:ring\n",
            "    mov x19, x0\n",
            "    adrp x0, ring\n",
            "    add x0, x0, :lo12:ring\n",
            "    ret\n",
        );
        let result = peephole_optimize(input.to_string());
        assert_eq!(
            result.matches("adrp x0, ring").count(),
            1,
            "dup adrp:\n{}",
            result
        );
        assert_eq!(
            result.matches("add x0, x0, :lo12:ring").count(),
            1,
            "dup add:\n{}",
            result
        );
    }

    #[test]
    fn test_adrp_cse_killed_by_clobber() {
        let input = concat!(
            "main:\n",
            "    adrp x0, ring\n",
            "    add x0, x0, :lo12:ring\n",
            "    mov x0, x5\n",
            // A reader keeps the clobbering copy live (a dead one is deleted
            // by `eliminate_dead_moves`, and then nothing clobbers the pair).
            "    str x0, [x1]\n",
            "    adrp x0, ring\n",
            "    add x0, x0, :lo12:ring\n",
            "    ret\n",
        );
        let result = peephole_optimize(input.to_string());
        assert_eq!(
            result.matches("adrp x0, ring").count(),
            2,
            "clobbered pair reused:\n{}",
            result
        );
    }

    #[test]
    fn test_adrp_cse_different_symbol() {
        let input = concat!(
            "main:\n",
            "    adrp x0, ring\n",
            "    add x0, x0, :lo12:ring\n",
            "    adrp x0, tail\n",
            "    add x0, x0, :lo12:tail\n",
            "    ret\n",
        );
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("adrp x0, tail"),
            "wrong symbol CSEd:\n{}",
            result
        );
        assert!(
            result.contains("adrp x0, ring"),
            "first pair deleted:\n{}",
            result
        );
    }

    // ── Global store forwarding tests ─────────────────────────────────

    #[test]
    #[ignore = "AUD-ARM-GSF-1: GSF is parked on a complex float-array miscompile"]
    fn test_gsf_same_reg_elimination() {
        // Store x0 then load x0 from same slot (non-adjacent) — load is dead
        let input = "\
    str x0, [sp, #16]\n\
    add x1, x2, x3\n\
    ldr x0, [sp, #16]\n\
    ret\n";
        let result = peephole_optimize(input.to_string());
        assert!(result.contains("str x0, [sp, #16]"));
        assert!(!result.contains("ldr x0, [sp, #16]"));
    }

    #[test]
    #[ignore = "AUD-ARM-GSF-1: GSF is parked on a complex float-array miscompile"]
    fn test_gsf_different_reg_forwarding() {
        // Store x5 then load x10 from same slot — replace load with mov
        let input = "\
    str x5, [sp, #32]\n\
    add x1, x2, x3\n\
    ldr x10, [sp, #32]\n\
    ret\n";
        let result = peephole_optimize(input.to_string());
        assert!(result.contains("str x5, [sp, #32]"));
        assert!(!result.contains("ldr x10, [sp, #32]"));
        assert!(result.contains("mov x10, x5"));
    }

    #[test]
    fn test_gsf_invalidation_on_reg_overwrite() {
        // After x0 is overwritten, the mapping slot 16 → x0 is stale: a
        // forwarding of the STALE register value would be wrong. Pass 6
        // (spill-slot threading) now proves value equality explicitly: the
        // pre-clobber x0 is threaded through a dedicated scratch, so the
        // load disappears while x1 still receives the ORIGINAL x0.
        // (Strictly stronger than the old "the ldr survives" shape: it pins
        // the exact value flow — the wrong forwarding `mov x1, x0` after the
        // overwrite, and a post-overwrite memory reload, are both absent.)
        let input = "\
    str x0, [sp, #16]\n\
    mov x0, #42\n\
    ldr x1, [sp, #16]\n\
    add x3, x1, #1\n\
    ret\n";
        let result = peephole_optimize(input.to_string());
        // The value flow, whatever registers carry it: the original x0 is
        // captured BEFORE the clobber (spill-slot threading, then the
        // definition retarget names the capture after its reader), the add
        // reads the capture AFTER it, and the slot is gone.  A forwarding of
        // the stale register -- `mov xK, x0` after `mov x0, #42` -- fails.
        let rows: Vec<&str> = result.lines().map(str::trim).collect();
        let clobber = rows
            .iter()
            .position(|l| *l == "mov x0, #42")
            .unwrap_or_else(|| panic!("clobber lost:\n{result}"));
        let add = rows
            .iter()
            .position(|l| l.starts_with("add x3, x") && l.ends_with(", #1"))
            .unwrap_or_else(|| panic!("add lost:\n{result}"));
        let k = rows[add]
            .trim_start_matches("add x3, ")
            .trim_end_matches(", #1");
        assert_ne!(k, "x0", "stale forwarding:\n{result}");
        let capture = format!("mov {k}, x0");
        assert!(
            rows[..clobber].contains(&capture.as_str()) && clobber < add,
            "threaded original-value flow missing:\n{result}"
        );
        assert!(
            !rows[clobber..add]
                .iter()
                .any(|l| l.starts_with(&format!("mov {k},"))),
            "capture overwritten:\n{result}"
        );
        assert!(!result.contains("[sp, #16]"));
    }

    #[test]
    fn test_gsf_invalidation_at_jump_target() {
        // Mappings are invalidated at jump target labels
        let input = "\
    str x5, [sp, #16]\n\
    b .LBB1\n\
.LBB1:\n\
    ldr x5, [sp, #16]\n\
    ret\n";
        let result = peephole_optimize(input.to_string());
        // .LBB1 is a jump target, so mappings are invalidated
        assert!(result.contains("ldr x5, [sp, #16]"));
    }

    #[test]
    #[ignore = "AUD-ARM-GSF-1: GSF is parked on a complex float-array miscompile"]
    fn test_gsf_word_forwarding() {
        // Word store forwarded to word load
        let input = "\
    str w3, [sp, #24]\n\
    add x1, x2, x4\n\
    ldr w5, [sp, #24]\n\
    ret\n";
        let result = peephole_optimize(input.to_string());
        assert!(!result.contains("ldr w5, [sp, #24]"));
        assert!(result.contains("mov w5, w3"));
    }

    #[test]
    #[ignore = "AUD-ARM-GSF-1: GSF is parked on a complex float-array miscompile"]
    fn test_gsf_ldrsw_forwarding() {
        // Word store forwarded to sign-extending load
        let input = "\
    str w1, [sp, #24]\n\
    add x2, x3, x4\n\
    ldrsw x5, [sp, #24]\n\
    ret\n";
        let result = peephole_optimize(input.to_string());
        assert!(!result.contains("ldrsw x5, [sp, #24]"));
        assert!(result.contains("sxtw x5, w1"));
    }

    // ── Copy propagation tests ───────────────────────────────────────

    #[test]
    fn test_copy_prop_word_boundary() {
        // Ensure "x1" doesn't match inside "x11"
        assert_eq!(replace_whole_word("x11, x1", "x1", "x5"), "x11, x5");
    }

    #[test]
    fn test_copy_prop_no_false_match() {
        // x10 should not be affected when replacing x1
        assert_eq!(replace_whole_word("x10", "x1", "x5"), "x10");
    }

    #[test]
    fn test_dead_call_staging_move_removed_after_copy_prop() {
        let input = "    mov x9, x24\n    mov x0, x24\n    bl strlen\n";
        let result = peephole_optimize(input.to_string());
        assert!(!result.contains("mov x9, x24"));
        assert!(result.contains("mov x0, x24"));
    }

    #[test]
    fn test_used_call_staging_move_preserved() {
        let input = "    mov x9, x24\n    add x24, x24, #8\n    ldr x0, [x9]\n    bl consume\n";
        let result = peephole_optimize(input.to_string());
        assert!(result.contains("mov x9, x24"));
    }

    #[test]
    fn test_vector_address_alias_propagation() {
        let input = "    mov x4, x5\n    ldr q2, [x4]\n    fmla v2.2d, v1.2d, v15.2d\n    str q2, [x4]\n    add x5, x5, #16\n    b .Lloop\n";
        let result = peephole_optimize(input.to_string());
        assert!(!result.contains("mov x4, x5"));
        assert!(result.contains("ldr q2, [x5]"));
        assert!(result.contains("str q2, [x5]"));
    }

    #[test]
    fn test_destructive_pointer_update_fold() {
        let input = "    mov x0, x6\n    add x0, x6, #16\n    mov x8, x0\n    add w24, w24, #1\n    mov x6, x8\n    b .Lloop\n";
        let result = peephole_optimize(input.to_string());
        assert!(result.contains("add x6, x6, #16"));
        assert!(!result.contains("mov x8, x0"));
        assert!(!result.contains("mov x6, x8"));
    }

    // ── Dead store elimination tests ─────────────────────────────────

    #[test]
    fn test_dse_with_address_taken() {
        // Conservative GDSE: materializing ANY sp-derived address disables
        // store elimination (we do not track whether it is used), so the
        // store stays.
        let input = "\
    str w0, [sp, #16]\n\
    add x1, sp, #16\n\
    ret\n";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("str w0, [sp, #16]"),
            "address-of-sp disables DSE conservatively:\n{}",
            result
        );
    }

    #[test]
    fn test_dse_with_escaping_address() {
        // The derived base is stored into memory here: the address escapes,
        // so no store elimination may happen at all.
        let input = "\
    str w0, [sp, #16]\n\
    add x1, sp, #16\n\
    str x1, [x9]\n\
    ret\n";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("str w0, [sp, #16]"),
            "escaping address must preserve stores:\n{}",
            result
        );
    }

    #[test]
    fn test_dse_dead_fp_store_via_base() {
        // Conservative GDSE: any address-of-sp (`add x23, sp, #112`)
        // disables store elimination for the whole function — the store
        // through the derived base must SURVIVE. (levkropp's escape-
        // analysis rewrite that eliminated it caused 9 regressions on
        // this tree — volatile_loop, unroll_const4_*, fp_cmp_inf et al. —
        // and was rejected; see the REJECTED ADOPTION note at
        // global_dead_store_elimination.)
        let input = "\
f:
    add x23, sp, #112
    fmul d28, d27, d17
    str d28, [x23]
    fadd d0, d1, d1
    ret
g:
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("str d28, [x23]"),
            "store via derived base kept (conservative GDSE):\n{}",
            result
        );
    }

    #[test]
    fn test_dse_live_fp_store_via_base_kept() {
        // Same conservative rule: with address-of-sp present, both the
        // store and the (differently-addressed) load survive untouched.
        let input = "\
f:
    add x23, sp, #112
    fmul d28, d27, d17
    str d28, [x23]
    ldr d0, [sp, #112]
    fadd d0, d0, d0
    ret
g:
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("str d28"),
            "store kept under conservative GDSE:\n{}",
            result
        );
    }

    // ── x9 address-mov dead-value soundness ─────────────────────────────
    //
    // Regression: a 16-byte carrier load stages its address with
    // `mov x9, xN` and issues TWO loads (`ldr x0,[x9]`, `ldr x1,[x9,#8]`).
    // Copy propagation rewrites only the FIRST use to `[xN]`; the old
    // single-instruction lookahead in eliminate_unused_x9_address_moves
    // then believed x9 dead and deleted the mov, leaving the second load
    // reading a stale x9 (SIGSEGV on _Float128 globals).

    #[test]
    fn test_x9_address_mov_survives_second_use() {
        let input = "\
main:
    adrp x0, :got:g
    ldr x0, [x0, :got_lo12:g]
    mov x20, x0
    mov x9, x0
    ldr x0, [x9]
    ldr x1, [x9, #8]
    str x0, [sp, #32]
    str x1, [sp, #40]
    ret
g:
    ret
";
        let result = peephole_optimize(input.to_string());
        // Invariant: a surviving read of x9 must have a live definition.
        // The broken pipeline produced `ldr x0, [x0]; ldr x1, [x9, #8]`
        // with the defining mov deleted — the second half read a stale x9.
        // Any write of x9 before its first read is a definition: the copy,
        // or the GOT load once the definition retarget names x9 directly.
        let rows: Vec<&str> = result.lines().map(str::trim).collect();
        let stale_x9_read = rows
            .iter()
            .position(|l| l.contains("[x9"))
            .is_some_and(|read| {
                !rows[..read].iter().any(|l| {
                    l.split_once(' ')
                        .is_some_and(|(_, ops)| ops.split(',').next() == Some("x9"))
                })
            });
        // Both halves must load the global's 16 bytes: half one from the
        // GOT-resolved base (x0), half two from either a live x9 or the
        // propagated base.
        let second_half_ok = result.contains("ldr x1, [x9, #8]")
            || result.contains("ldr x1, [x0, #8]")
            || result.contains("mov x9,");
        assert!(
            !stale_x9_read,
            "x9 read without a live definition:\n{}",
            result
        );
        assert!(second_half_ok, "second carrier-load half lost:\n{}", result);
    }

    #[test]
    fn test_x9_address_mov_deleted_when_fully_dead() {
        // Positive case: ALL uses rewritten to the source register -> the
        // mov is provably dead and must still be removed.
        let input = "\
f:
    mov x9, x24
    ldr q0, [x24]
    ldr q1, [x24, #16]
    str q0, [sp, #16]
    ret
g:
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(
            !result.contains("mov x9, x24"),
            "dead address mov must be removed:\n{}",
            result
        );
    }

    #[test]
    fn test_x9_address_mov_kept_across_redef_and_use() {
        // x9 redefined (`mov x9, x5`) before its next read: the FIRST mov
        // is dead past the redefinition and may go; the redefining mov must
        // stay because `ldr x2, [x9]` reads it.
        let input = "\
f:
    mov x9, x24
    ldr x0, [x24]
    mov x9, x5
    ldr x2, [x9]
    ret
g:
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(
            !result.contains("mov x9, x24"),
            "mov dead before redefinition must be removed:\n{}",
            result
        );
        // Either the redefining mov survives for the read, or the read was
        // propagated straight to x5 — both keep x2 loading x5's value.
        assert!(
            result.contains("mov x9, x5") || result.contains("ldr x2, [x5]"),
            "x2 must still load x5's value:\n{}",
            result
        );
    }

    // ── Address-alias soundness ────────────────────────────────────────

    #[test]
    fn test_address_alias_mov_survives_cross_block_use() {
        // The mov's register is used as an address in a LATER block (after a
        // call): deleting the initializer must not happen even though the
        // in-window use is a pure address alias.
        let input = "\
f:
    adrp x0, tbl
    add x0, x0, :lo12:tbl
    mov x23, x0
    ldr x4, [x23, x28, lsl #3]
    mov x19, x4
    bl strcmp
.LBB9:
    ldr x19, [x23, x27, lsl #3]
    str x22, [x23, x27, lsl #3]
    ret
g:
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("mov x23, x0"),
            "defining mov must survive:\n{}",
            result
        );
        assert!(
            result.contains("[x23, x27, lsl #3]"),
            "cross-block use must not be rewritten:\n{}",
            result
        );
    }

    #[test]
    fn test_address_alias_folded_when_provably_dead() {
        // The intended optimization: a short-lived address alias whose
        // register is overwritten (without being read) after the uses.
        let input = "\
f:
    mov x9, x26
    ldr x4, [x9]
    str x4, [x9, #8]
    mov x9, x5
    ret
g:
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(
            !result.contains("mov x9, x26"),
            "dead alias mov removed:\n{}",
            result
        );
        assert!(
            result.contains("ldr x4, [x26]"),
            "use rewritten:\n{}",
            result
        );
        assert!(
            result.contains("str x4, [x26, #8]"),
            "use rewritten:\n{}",
            result
        );
    }

    // ── FP spill slot forwarding ─────────────────────────────────────────

    #[test]
    fn test_fp_slot_forward_basic() {
        let input = "\
f:
    fsub d0, d12, d21
    str d0, [sp, #224]
    fmul d3, d0, d0
    ldr d1, [sp, #224]
    fadd d4, d1, d3
    ret
g:
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("fmov d1, d0"),
            "reload forwarded:\n{}",
            result
        );
        assert!(!result.contains("ldr d1, [sp, #224]"));
    }

    #[test]
    fn test_fp_slot_forward_same_reg_deletes() {
        let input = "\
f:
    str d7, [sp, #64]
    ldr d7, [sp, #64]
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(
            !result.contains("ldr d7, [sp, #64]"),
            "redundant reload deleted:\n{}",
            result
        );
    }

    #[test]
    fn test_fp_slot_forward_blocked_by_source_clobber() {
        // d0 is overwritten between the store and the load: no forwarding.
        let input = "\
f:
    str d0, [sp, #224]
    fmul d0, d1, d2
    ldr d1, [sp, #224]
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("ldr d1, [sp, #224]"),
            "clobbered source must not forward:\n{}",
            result
        );
    }

    #[test]
    fn test_fp_slot_forward_blocked_by_unknown_store() {
        // A store through an untracked base may alias the slot: no forwarding.
        let input = "\
f:
    str d0, [sp, #224]
    str d5, [x9]
    ldr d1, [sp, #224]
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("ldr d1, [sp, #224]"),
            "unknown-base store must block:\n{}",
            result
        );
    }

    #[test]
    fn test_fp_slot_forward_via_materialized_base() {
        // Stores through an sp-derived base register are tracked.
        let input = "\
f:
    add x23, sp, #112
    fmul d28, d27, d17
    str d28, [x23]
    fadd d4, d1, d1
    ldr d6, [sp, #112]
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("fmov d6, d28"),
            "base-tracked forward:\n{}",
            result
        );
    }

    #[test]
    fn test_fp_slot_forward_gp_store_overlap_blocks() {
        // A GP word store into the upper half of the double slot must
        // invalidate the double's forward entry.
        let input = "\
f:
    str d0, [sp, #224]
    str w1, [sp, #228]
    ldr d1, [sp, #224]
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("ldr d1, [sp, #224]"),
            "overlapping GP store must block:\n{}",
            result
        );
    }

    #[test]
    fn test_fp_slot_forward_blocked_by_intervening_reload_of_source() {
        // The reload of d0 from a different slot clobbers the tracked source
        // of slot #232's entry: forwarding the second load as `fmov d1, d0`
        // would read the wrong value.
        let input = "\
f:
    str d0, [sp, #232]
    ldr d0, [sp, #224]
    ldr d1, [sp, #232]
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(
            !result.contains("fmov d1, d0"),
            "reload of source must block forward:\n{}",
            result
        );
    }

    // ── FP field pair fusion (ldp/stp) ───────────────────────────────────

    #[test]
    fn test_fp_pair_loads_fused() {
        let input = "\
f:
    ldr d22, [x7]
    ldr d23, [x26]
    fsub d27, d22, d23
    ldr d28, [x7, #8]
    fsub d30, d28, d29
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("ldp d22, d28, [x7]"),
            "loads fused:\n{}",
            result
        );
        assert!(!result.contains("ldr d28, [x7, #8]"));
    }

    #[test]
    fn test_fp_pair_stores_fused() {
        let input = "\
f:
    str d10, [x8]
    str d22, [x8, #8]
    ldr d1, [x8]
    ldr d2, [x8, #8]
    fadd d0, d1, d2
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("stp d10, d22, [x8]"),
            "stores fused:\n{}",
            result
        );
    }

    #[test]
    fn test_fp_pair_loads_blocked_by_store() {
        // A store between the loads may alias the second load's address.
        let input = "\
f:
    ldr d22, [x7]
    str d0, [x9]
    ldr d28, [x7, #8]
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("ldr d28, [x7, #8]"),
            "store must block fusion:\n{}",
            result
        );
        assert!(!result.contains("ldp"));
    }

    #[test]
    fn test_fp_pair_stores_blocked_by_load() {
        // A load between the stores may read the second store's address.
        let input = "\
f:
    str d10, [x7]
    ldr d0, [x9]
    str d22, [x7, #8]
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("str d22, [x7, #8]"),
            "load must block store fusion:\n{}",
            result
        );
    }

    #[test]
    fn test_fp_pair_reversed_offsets() {
        let input = "\
f:
    ldr d28, [x7, #8]
    ldr d22, [x7]
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("ldp d22, d28, [x7]"),
            "reversed pair normalized:\n{}",
            result
        );
    }

    // ── Repeated slot load elimination ───────────────────────────────────

    #[test]
    fn test_repeated_slot_load_same_reg_deleted() {
        let input = "\
f:
    ldr x9, [sp, #392]
    ldr d28, [x9, #80]
    fmul d29, d28, d8
    ldr x9, [sp, #392]
    ldr d30, [x9, #56]
    ret
";
        let result = peephole_optimize(input.to_string());
        assert_eq!(
            result.matches("ldr x9, [sp, #392]").count(),
            1,
            "second load deleted:\n{}",
            result
        );
    }

    #[test]
    fn test_repeated_slot_load_different_reg_mov() {
        // The repeat load becomes a mov, and copy-propagation then folds the
        // mov into the consumer — the second slot load disappears entirely.
        let input = "\
f:
    ldr x9, [sp, #392]
    ldr d28, [x9, #80]
    ldr x10, [sp, #392]
    ldr d30, [x10, #56]
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(
            !result.contains("ldr x10, [sp, #392]"),
            "repeat load gone:\n{}",
            result
        );
        assert!(
            result.contains("ldr d30, [x9, #56]"),
            "consumer uses x9:\n{}",
            result
        );
    }

    #[test]
    fn test_repeated_slot_load_blocked_by_intervening_store() {
        // A store through an unknown base may write the frame slot.
        let input = "\
f:
    ldr x9, [sp, #392]
    str d0, [x26]
    ldr x9, [sp, #392]
    ret
";
        let result = peephole_optimize(input.to_string());
        assert_eq!(
            result.matches("ldr x9, [sp, #392]").count(),
            2,
            "unknown-base store must block:\n{}",
            result
        );
    }

    #[test]
    fn test_repeated_slot_load_blocked_by_reg_clobber() {
        let input = "\
f:
    ldr x9, [sp, #392]
    add x9, x9, #8
    ldr x9, [sp, #392]
    ret
";
        // x9 was overwritten by the add: the second load must stay.
        let result = peephole_optimize(input.to_string());
        assert_eq!(
            result.matches("ldr x9, [sp, #392]").count(),
            2,
            "clobbered register must block:\n{}",
            result
        );
    }

    #[test]
    fn test_fp_pair_latch_stores_no_overlap() {
        // Consecutive latch spill stores fuse pairwise; an already-paired line
        // must not be re-paired into an overlapping stp.
        let input = "\
f:
    add x19, x26, #56
    str d10, [sp, #344]
    str d22, [sp, #352]
    str d30, [sp, #360]
    str d19, [sp, #368]
    str d27, [sp, #376]
    mov x26, x19
    ldr d0, [sp, #344]
    ldr d1, [sp, #352]
    ldr d2, [sp, #360]
    ldr d3, [sp, #368]
    ldr d4, [sp, #376]
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("stp d10, d22, [sp, #344]"),
            "first pair:\n{}",
            result
        );
        assert!(
            result.contains("stp d30, d19, [sp, #360]"),
            "second pair:\n{}",
            result
        );
        assert!(
            !result.contains("stp d22"),
            "no overlapping re-fusion:\n{}",
            result
        );
    }

    // ── Zext move-chain folding ──────────────────────────────────────────

    #[test]
    fn test_zext_move_chain_folded() {
        // x0 is overwritten write-only after the chain, proving the chain
        // value dead in this block: fold is legal. (Without that overwrite
        // the trailing `ret` reads x0 as the return value and MUST block
        // the fold; see test_zext_move_chain_blocked_by_ret.)
        let input = "\
f:
    mov x0, x24
    mov w0, w0
    mov x26, x0
    mov x0, #7
    mul w4, w26, w25
    ret
";
        let result = peephole_optimize(input.to_string());
        assert!(result.contains("mov w26, w24"), "chain folded:\n{}", result);
        assert!(!result.contains("mov w0, w0"));
    }

    #[test]
    fn test_zext_move_chain_blocked_by_ret() {
        // The chain accumulator IS the return-value register: `ret` reads
        // x0, so folding would change the returned value (aarch64_fuzz
        // seeds 0/2/5 at -O1: d2hi return chain, 40/100 mismatches).
        let input = "\
f:
    mov x0, x22
    mov w0, w0
    mov x23, x0
    ret
";
        // The copy and the zero-extension may only merge into the 32-bit
        // copy that leaves the same x0.
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("mov w0, w22") && !result.contains("mov x0, x22"),
            "zext chain into x0 before ret must not fold away x0:\n{}",
            result
        );
    }

    #[test]
    fn test_zext_move_chain_blocked_when_accumulator_live() {
        let input = "\
f:
    mov x0, x24
    mov w0, w0
    mov x26, x0
    mul w4, w26, w25
    add w5, w0, #1
    stp w4, w5, [x2]
    ret
";
        // x0 is read after the chain: folding into x26 alone would lose
        // the zext value, which only the 32-bit copy may produce now.
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("mov w0, w24") && result.contains("add w5, w0, #1"),
            "live accumulator blocks fold:\n{}",
            result
        );
    }

    #[test]
    fn test_sink_loop_carried_store() {
        // Bottom-tested loop: the slot is never read inside, the value stays
        // live in x20; the store can be sunk to the fall-through exit.
        let input = "\
f:
    mov x20, #0
    movz x21, #100
    b .Lguard
.Lbody:
    sxtw x22, w20
    add x0, x22, x20
    str x0, [sp, #24]
    mov x20, x0
    cmp w20, w21
    b.le .Lbody
    b .Lexit
.Lguard:
    cmp w20, w21
    b.le .Lbody
    b .Lexit
.Lexit:
    ldr x0, [sp, #24]
    ret
";
        let result = {
            let mut lines: Vec<String> = input.lines().map(String::from).collect();
            let mut kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
            let n = lines.len();
            let changed = sink_loop_carried_stores(&mut lines, &mut kinds, n);
            let out = lines
                .iter()
                .zip(kinds.iter())
                .filter(|(_, k)| **k != LineKind::Nop)
                .map(|(l, _)| l.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(changed, "store should be sunk:\n{}", out);
            out
        };
        // Exactly one store remains, on the exit path after the backedge.
        assert_eq!(
            result.matches("str x0, [sp, #24]").count(),
            1,
            "\n{}",
            result
        );
        let be = result.find("b.le .Lbody").unwrap();
        let st = result.find("str x0, [sp, #24]").unwrap();
        assert!(st > be, "store after backedge:\n{}", result);
    }

    #[test]
    fn test_sink_blocked_by_sp_derived_alias() {
        let input = "\
f:
.Lbody:
    fmul d16, d16, d1
    str d16, [sp, #280]
    add x10, sp, #280
    ldr d0, [x10]
    cmp w20, w21
    b.le .Lbody
    ret
";
        let mut lines: Vec<String> = input.lines().map(String::from).collect();
        let mut kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let n = lines.len();
        assert!(!sink_loop_carried_stores(&mut lines, &mut kinds, n));
        assert!(matches!(kinds[3], LineKind::MemOther));
    }

    #[test]
    fn test_sink_blocked_when_slot_read_in_loop() {
        let input = "\
f:
    mov x20, #0
.Lbody:
    ldr x0, [sp, #24]
    add x0, x0, x20
    str x0, [sp, #24]
    mov x20, x0
    cmp w20, w21
    b.le .Lbody
    ldr x0, [sp, #24]
    ret
";
        let mut lines: Vec<String> = input.lines().map(String::from).collect();
        let mut kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let n = lines.len();
        assert!(!sink_loop_carried_stores(&mut lines, &mut kinds, n));
    }

    #[test]
    fn test_sink_blocked_by_mid_loop_exit() {
        let input = "\
f:
    mov x20, #0
.Lbody:
    cmp w20, w22
    b.gt .Lexit
    add x0, x20, #1
    str x0, [sp, #24]
    mov x20, x0
    cmp w20, w21
    b.le .Lbody
.Lexit:
    ldr x0, [sp, #24]
    ret
";
        let mut lines: Vec<String> = input.lines().map(String::from).collect();
        let mut kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let n = lines.len();
        assert!(!sink_loop_carried_stores(&mut lines, &mut kinds, n));
    }

    #[test]
    fn test_sink_blocked_by_preheader_sp_escape() {
        // LICM-hoisted stack address in the preheader (`add x10, sp, #280`)
        // aliases `[sp, #280]` inside the loop through `[x10]` with zero
        // textual `sp` mentions inside `.Lbody..b.le`.
        let input = "\
f:
    stp x29, x30, [sp, #-304]!
    mov x29, sp
    add x10, sp, #280
    mov x20, #0
.Lbody:
    add x0, x20, #1
    str x0, [sp, #280]
    ldr x1, [x10]
    add x20, x20, #1
    cmp w20, w21
    b.le .Lbody
    ret
";
        let mut lines: Vec<String> = input.lines().map(String::from).collect();
        let mut kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let n = lines.len();
        assert!(!sink_loop_carried_stores(&mut lines, &mut kinds, n));
    }

    #[test]
    fn test_sink_blocked_by_16b_vector_overlap() {
        // `ldr q0, [sp, #16]` reads bytes [16..32), overlapping `str x0, [sp, #24]`.
        let input = "\
f:
    mov x20, #0
.Lbody:
    add x0, x20, #1
    str x0, [sp, #24]
    ldr q0, [sp, #16]
    mov x20, x0
    cmp w20, w21
    b.le .Lbody
    ret
";
        let mut lines: Vec<String> = input.lines().map(String::from).collect();
        let mut kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let n = lines.len();
        assert!(!sink_loop_carried_stores(&mut lines, &mut kinds, n));
    }

    #[test]
    fn test_spill_thread_blocked_by_escaped_stack_array() {
        // Regression for glibc_memcmp.c on AArch64: `add x0, sp, #16` passes a
        // stack buffer to a callee, so `str x1, [sp, #24]` initializes an
        // escaped array element and must never be replaced with a scratch move.
        let input = "\
main:
    stp x29, x30, [sp, #-64]!
    mov x29, sp
    mov x1, #42
    str x1, [sp, #24]
    mov x1, #99
    ldr x0, [sp, #24]
    mov x8, x0
    add x0, sp, #16
    bl inspect_buf
    mov x0, x8
    ldp x29, x30, [sp], #64
    ret
";
        let mut lines: Vec<String> = input.lines().map(String::from).collect();
        let mut kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let n = lines.len();
        assert!(!thread_spill_slots(&mut lines, &mut kinds, n));
        assert!(lines.iter().any(|l| l.trim() == "str x1, [sp, #24]"));
    }

    #[test]
    fn test_spill_thread_blocked_by_16b_pair_or_q_overlap_and_zero_offset() {
        // `ldp x3, x4, [sp, #16]` reads [16..32), covering `str x1, [sp, #24]`.
        let input_pair = "\
f:
    stp x29, x30, [sp, #-48]!
    mov x29, sp
    str x1, [sp, #24]
    mov x1, #0
    ldr x0, [sp, #24]
    bl step
    ldp x3, x4, [sp, #16]
    add x0, x0, x4
    ldp x29, x30, [sp], #48
    ret
";
        let mut lines: Vec<String> = input_pair.lines().map(String::from).collect();
        let mut kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let n = lines.len();
        assert!(!thread_spill_slots(&mut lines, &mut kinds, n));

        // Zero-offset `[sp]` reader after `sub sp, sp, #32`: `str x1, [sp, #0]`
        // followed later by `ldr x3, [sp]` must count the `[sp]` reader.
        let input_zero = "\
g:
    sub sp, sp, #32
    str x1, [sp, #0]
    mov x1, #0
    ldr x0, [sp, #0]
    cbz x0, .Ldone
    ldr x3, [sp]
    add x0, x0, x3
.Ldone:
    add sp, sp, #32
    ret
";
        let mut lines2: Vec<String> = input_zero.lines().map(String::from).collect();
        let mut kinds2: Vec<LineKind> = lines2.iter().map(|l| classify_line(l)).collect();
        let n2 = lines2.len();
        assert!(!thread_spill_slots(&mut lines2, &mut kinds2, n2));

        // Register post-index `[sp], x3` makes SP adjustments unmodelable.
        assert!(sp_byte_ranges_in_line("    ldr x2, [sp], x3").is_none());
    }

    // ── eliminate_dead_pre_ret_moves ──────────────────────────────────────

    #[test]
    fn test_dead_pre_ret_move_removed() {
        // Staged-to-home move whose destination nothing reads before the
        // ret (bool_gate shape): dead, removed.
        let input = "f:\n    cset x0, ne\n    sxtw x0, w0\n    mov x5, x0\n    ret\n";
        let result = peephole_optimize(input.to_string());
        assert!(
            !result.contains("mov x5, x0"),
            "dead staging mov kept:\n{}",
            result
        );
    }

    #[test]
    fn test_dead_pre_ret_x0_return_reg_kept() {
        // A write to x0 immediately before ret IS the return value: kept.
        let input = "f:\n    mov x0, x5\n    ret\n";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("mov x0, x5"),
            "return-register write deleted:\n{}",
            result
        );
    }

    #[test]
    fn test_dead_pre_ret_w0_zext_semantics_kept() {
        // `mov w0, w0` is a 32-bit write that zero-extends x0's low half --
        // observable through the caller's view of x0. Never drop it; the
        // copy and the zero-extension may only merge into the one 32-bit
        // copy that computes the same x0.
        let input = "f:\n    mov x0, x22\n    mov w0, w0\n    ret\n";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("mov w0, w22") && !result.contains("mov x0, x22"),
            "zext-into-x0 lost or not merged:\n{}",
            result
        );
    }

    #[test]
    fn test_dead_pre_ret_read_blocks_removal() {
        // The move's destination is read by a store through an argument
        // pointer (which DSE cannot prove dead): the move is live, so the
        // pre-`ret` cleanup must not drop it. The entry-copy coalescer may
        // still fold it into its source (x5 is no result register), which
        // stores the very same value.
        let input = "f:\n    mov x5, x0\n    str x5, [x19]\n    ret\n";
        let result = peephole_optimize(input.to_string());
        assert!(
            (result.contains("mov x5, x0") && result.contains("str x5, [x19]"))
                || (!result.contains("x5") && result.contains("str x0, [x19]")),
            "live move or its store lost:\n{}",
            result
        );
    }

    // ── fuse_and_cmp_zero ─────────────────────────────────────────────────

    #[test]
    fn test_and_cmp_fused_to_ands() {
        let input = "f:\n    and w5, w19, w20\n    cmp w5, #0\n    cset x0, ne\n    ret\n";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("ands w5, w19, w20"),
            "fusion missed:\n{}",
            result
        );
        assert!(
            !result.contains("cmp w5, #0"),
            "cmp kept after fusion:\n{}",
            result
        );
    }

    #[test]
    fn test_and_cmp_ccond_not_fused() {
        // b.cs consumes the C flag: cmp #0 sets C=1, ands sets the shifter
        // carry — the flags differ, so no fusion.
        let input =
            "f:\n    and w5, w19, w20\n    cmp w5, #0\n    b.cs .L1\n    ret\n.L1:\n    ret\n";
        let result = peephole_optimize(input.to_string());
        assert!(!result.contains("ands w5"), "C-consumer fused:\n{}", result);
        assert!(
            result.contains("cmp w5, #0"),
            "cmp dropped for C-consumer:\n{}",
            result
        );
    }

    // ── eliminate_redundant_zext_and ──────────────────────────────────────

    #[test]
    fn test_zext_and_after_ldrb_removed() {
        // ldrb already zero-extends: the #0xff re-mask is a no-op.
        let input =
            "f:\n    ldrb w5, [x19, x1]\n    and w4, w5, #0xff\n    add x9, x4, #1\n    ret\n";
        let result = peephole_optimize(input.to_string());
        assert!(
            !result.contains("and w4, w5, #0xff"),
            "redundant mask kept:\n{}",
            result
        );
        // The mask becomes a copy, which the definition retarget then folds
        // into the load itself (w5 dies there).
        assert!(
            result.contains("mov w4, w5") || result.contains("ldrb w4, [x19, x1]"),
            "mask not rewritten to a copy:\n{}",
            result
        );
    }

    #[test]
    fn test_zext_and_unknown_source_kept() {
        // w6's high bits are unknown: the mask is semantically required. (The
        // 32-bit entry copy itself may fold into w6: only W views follow.)
        let input = "f:\n    mov w4, w6\n    and w5, w4, #0xff\n    add x9, x5, #1\n    ret\n";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("and w5, w4, #0xff") || result.contains("and w5, w6, #0xff"),
            "needed mask removed:\n{}",
            result
        );
    }

    #[test]
    fn test_zext_and_never_rewrites_ands() {
        // ands defines flags for the cset: value-redundant or not, it must
        // stay an ands.
        let input =
            "f:\n    ldrb w5, [x19, x1]\n    ands w4, w5, #0xff\n    cset x9, ne\n    ret\n";
        let result = peephole_optimize(input.to_string());
        assert!(
            result.contains("ands w4, w5, #0xff"),
            "flag-setting ands rewritten:\n{}",
            result
        );
    }
    // ── Tests: the implicit-operand oracle ───────────────────────────────

    #[test]
    fn oracle_bl_blr_ret_have_their_link_register_contract() {
        // `bl sym` links through x30 without naming it.
        assert_eq!(classify_implicit_operands_a64("bl printf"), (0, 1u64 << 30));
        // `blr x3` READS the branch target and links through x30.
        assert_eq!(
            classify_implicit_operands_a64("blr x3"),
            (1 << 3, 1u64 << 30)
        );
        // `br x3` reads the target and writes nothing.
        assert_eq!(classify_implicit_operands_a64("br x3"), (1 << 3, 0));
        // Bare `ret` returns through the link register: an implicit read.
        assert_eq!(classify_implicit_operands_a64("ret"), (1u64 << 30, 0));
        // `ret x4` names its target: nothing implicit left.
        assert_eq!(classify_implicit_operands_a64("ret x4"), (0, 0));
    }

    #[test]
    fn oracle_writeback_forms_write_their_base() {
        // The byte-copy loop registers: post-index writes the base the
        // destination-oriented scans never see.
        assert_eq!(
            classify_implicit_operands_a64("strb w12, [x9], #1").1,
            1 << 9
        );
        assert_eq!(
            classify_implicit_operands_a64("ldrb w12, [x10], #1").1,
            1 << 10
        );
        assert_eq!(
            classify_implicit_operands_a64("str x0, [x1, #8]!").1,
            1 << 1
        );
        // Every epilogue: `ldp x29, x30, [sp], #frame` writes sp.
        assert_eq!(
            classify_implicit_operands_a64("ldp x29, x30, [sp], #16").1,
            1 << 31
        );
        assert_eq!(
            classify_implicit_operands_a64("stp x29, x30, [sp, #-16]!").1,
            1 << 31
        );
        // Plain offset forms do NOT write the base.
        assert_eq!(classify_implicit_operands_a64("ldr x0, [x1, #8]").1, 0);
        assert_eq!(classify_implicit_operands_a64("str x0, [sp, #8]").1, 0);
        // The base is the register inside the brackets, not the data reg.
        assert_eq!(classify_implicit_operands_a64("ldr x0, [x5], #8").1, 1 << 5);
        // Scaled register offsets do not confuse the bracket parse.
        assert_eq!(
            classify_implicit_operands_a64("ldr x0, [x1, x2, lsl #3]").1,
            0
        );
    }

    #[test]
    fn oracle_non_instructions_name_nothing() {
        assert_eq!(classify_implicit_operands_a64(".LBB1:"), (0, 0));
        assert_eq!(classify_implicit_operands_a64(".cfi_startproc"), (0, 0));
        assert_eq!(classify_implicit_operands_a64(""), (0, 0));
        // Branches, compares and barriers touch no GP register implicitly.
        assert_eq!(classify_implicit_operands_a64("cmp x0, x1"), (0, 0));
        assert_eq!(classify_implicit_operands_a64("b.ne .LBB2"), (0, 0));
        assert_eq!(classify_implicit_operands_a64("dmb ish"), (0, 0));
        assert_eq!(classify_implicit_operands_a64("svc #0"), (0, 0));
    }

    #[test]
    fn instr_clobbers_reg_sees_the_post_index_base_write() {
        // The store exclusion is correct for the DATA operand but lied
        // about the base: sinking a store past this line with x9 as the
        // data register read the incremented pointer.
        assert!(instr_clobbers_reg("strb w12, [x9], #1", 9));
        assert!(instr_clobbers_reg("ldrb w12, [x10], #1", 10));
        assert!(!instr_clobbers_reg("strb w12, [x9], #1", 12));
        assert!(!instr_clobbers_reg("str x0, [x1, #8]", 1));
        // bl/blr redefine x30.
        assert!(instr_clobbers_reg("bl printf", 30));
        assert!(instr_clobbers_reg("blr x3", 30));
        // blr's operand is a read, not a clobber.
        assert!(!instr_clobbers_reg("blr x3", 3));
    }

    #[test]
    fn line_defines_gp_tells_the_truth_about_pair_loads_and_writeback() {
        // ldp defines BOTH registers — the second one used to be `Some(false)`.
        assert_eq!(
            line_defines_gp("ldp x9, x10, [sp]", LineKind::LoadPairSp, 9),
            Some(true)
        );
        assert_eq!(
            line_defines_gp("ldp x9, x10, [sp]", LineKind::LoadPairSp, 10),
            Some(true)
        );
        assert_eq!(
            line_defines_gp("ldp x9, x10, [sp]", LineKind::LoadPairSp, 11),
            Some(false)
        );
        // A post-index store defines its base despite the store mnemonic.
        assert_eq!(
            line_defines_gp("str x0, [x9], #8", LineKind::MemOther, 9),
            Some(true)
        );
        assert_eq!(
            line_defines_gp("str x0, [x9], #8", LineKind::MemOther, 0),
            Some(false)
        );
    }

    #[test]
    fn copy_propagation_does_not_redirect_writeback_onto_the_alias_source() {
        // `mov x1, x5` + post-index store: renaming [x1] to [x5] would
        // increment x5 and corrupt every later x5 reader.
        let asm = concat!(
            "f:\n",
            "    mov x1, x5\n",
            "    str x9, [x1], #8\n",
            "    add x0, x5, x5\n",
            "    ret\n",
        );
        let result = peephole_optimize(asm.to_string());
        assert!(
            result.contains("str x9, [x1], #8"),
            "the writeback base must keep the copy's destination:\n{result}"
        );
    }

    /// Run one local pass over `asm`; the trimmed lines and kinds after it.
    fn run_local(
        asm: &str,
        pass: fn(&mut [String], &mut [LineKind], usize) -> bool,
    ) -> (bool, Vec<String>, Vec<LineKind>) {
        let mut lines: Vec<String> = asm.lines().map(str::to_owned).collect();
        let mut kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let n = lines.len();
        let changed = pass(&mut lines, &mut kinds, n);
        (
            changed,
            lines.iter().map(|l| l.trim().to_owned()).collect(),
            kinds,
        )
    }

    /// `sxtb`/`sxth` of a value already sign-extended from that width, in
    /// the view the extension writes, is a move; a W-form signed load or
    /// extension says nothing about bits 63:32, and a write ends the fact.
    #[test]
    fn narrow_sign_extensions_of_extended_values_are_moves() {
        for (asm, want) in [
            (
                "f:\n    ldrsh x8, [x0]\n    sxth w1, w8\n    ret\n",
                "mov w1, w8",
            ),
            (
                "f:\n    ldrsb w8, [x0]\n    sxtb w1, w8\n    ret\n",
                "mov w1, w8",
            ),
            (
                "f:\n    ldrsb x8, [x0]\n    sxth x1, w8\n    ret\n",
                "mov x1, x8",
            ),
            (
                "f:\n    ldrsb x8, [x0]\n    sxtb x1, w8\n    ret\n",
                "mov x1, x8",
            ),
            (
                "f:\n    sxth x8, w2\n    mov x9, x8\n    sxth w1, w9\n    ret\n",
                "mov w1, w9",
            ),
            (
                "f:\n    ldrsh w8, [x0, #2]\n    mov w9, w8\n    sxth w1, w9\n    ret\n",
                "mov w1, w9",
            ),
        ] {
            let (changed, out, _) = run_local(asm, eliminate_redundant_sxtb);
            assert!(changed, "{asm}");
            assert!(out.iter().any(|l| l == want), "{asm} => {out:?}");
        }
        let (changed, _, kinds) = run_local(
            "f:\n    ldrsh x8, [x0]\n    sxth w8, w8\n    ret\n",
            eliminate_redundant_sxtb,
        );
        assert!(changed);
        assert_eq!(kinds[2], LineKind::Nop);
        for kept in [
            // A halfword is no byte.
            "f:\n    ldrsh x8, [x0]\n    sxtb w1, w8\n    ret\n",
            // A W-form load zero-fills bits 63:32.
            "f:\n    ldrsh w8, [x0]\n    sxth x1, w8\n    ret\n",
            "f:\n    ldrsb x8, [x0]\n    mov w9, w8\n    sxtb x1, w9\n    ret\n",
            // A write ends the fact; so does a writeback of the base.
            "f:\n    ldrsb x8, [x0]\n    add x8, x8, #1\n    sxtb w1, w8\n    ret\n",
            "f:\n    ldrsb x8, [x0]\n    ldr x9, [x8], #8\n    sxtb w1, w8\n    ret\n",
            // A join forgets everything.
            "f:\n    ldrsb x8, [x0]\n.L1:\n    sxtb w1, w8\n    ret\n",
        ] {
            let (changed, out, _) = run_local(kept, eliminate_redundant_sxtb);
            assert!(!changed, "{kept} => {out:?}");
        }
    }

    /// `uxtb`/`uxth` of a value already below 2^8 / 2^16 is a W move.
    #[test]
    fn narrow_zero_extensions_of_narrow_values_are_moves() {
        for (asm, want) in [
            (
                "f:\n    ldrb w8, [x0, x6]\n    uxtb w1, w8\n    ret\n",
                "mov w1, w8",
            ),
            (
                "f:\n    ldrb w8, [x0]\n    uxth w1, w8\n    ret\n",
                "mov w1, w8",
            ),
            (
                "f:\n    ldrh w8, [x0]\n    uxth w1, w8\n    ret\n",
                "mov w1, w8",
            ),
            (
                "f:\n    and x8, x2, #0xff\n    uxtb w1, w8\n    ret\n",
                "mov w1, w8",
            ),
        ] {
            let (changed, out, _) = run_local(asm, eliminate_redundant_zext_and);
            assert!(changed, "{asm}");
            assert!(out.iter().any(|l| l == want), "{asm} => {out:?}");
        }
        for kept in [
            "f:\n    ldrh w8, [x0]\n    uxtb w1, w8\n    ret\n",
            "f:\n    ldr w8, [x0]\n    uxth w1, w8\n    ret\n",
            "f:\n    ldrb w8, [x0]\n.L1:\n    uxtb w1, w8\n    ret\n",
        ] {
            let (changed, out, _) = run_local(kept, eliminate_redundant_zext_and);
            assert!(!changed, "{kept} => {out:?}");
        }
    }

    /// A function marked as returning a narrow integer returns w0 alone: a
    /// move into x1 before its `ret` is dead.  Without the marker -- and in
    /// the next function of the same text -- x1 may be half of the result.
    #[test]
    fn a_narrow_result_leaves_x1_dead_at_the_return() {
        let marked = format!(
            "f:\n    {RET_BITS_MARKER}32\n    mov w1, w8\n    mov w0, w2\n    ret\ng:\n    mov w1, w8\n    mov w0, w2\n    ret\n"
        );
        let (changed, _, kinds) = run_local(&marked, eliminate_dead_moves);
        assert!(changed);
        assert_eq!(
            kinds[2],
            LineKind::Nop,
            "f: x1 is no part of a 32-bit result"
        );
        assert_ne!(kinds[3], LineKind::Nop, "f: w0 is the result");
        assert_ne!(kinds[6], LineKind::Nop, "g: no marker, x1 may be returned");
        assert_ne!(kinds[7], LineKind::Nop);
    }

    /// Run `propagate_register_copies` alone; the rewritten lines.
    fn copy_prop(asm: &str) -> (bool, Vec<String>) {
        let mut lines: Vec<String> = asm.lines().map(str::to_owned).collect();
        let mut kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let n = lines.len();
        let changed = propagate_register_copies(&mut lines, &mut kinds, n);
        (changed, lines.iter().map(|l| l.trim().to_owned()).collect())
    }

    /// A compare writes no register: every operand is a source, so a copy
    /// forwards into operand 0 too -- through a 32-bit copy for the W view
    /// (the zero-extension is invisible to a W reader), through a 64-bit one
    /// for either view.
    #[test]
    fn copies_forward_into_every_operand_of_a_compare() {
        for (copy, cmp, want) in [
            ("mov w7, w8", "cmp w7, #25", "cmp w8, #25"),
            ("mov w7, w8", "cmp w9, w7", "cmp w9, w8"),
            ("mov w7, w8", "tst w7, #0xff", "tst w8, #0xff"),
            ("mov w7, w8", "ccmp w7, #3, #0, ne", "ccmp w8, #3, #0, ne"),
            ("mov x7, x8", "cmp x7, #25", "cmp x8, #25"),
            ("mov x7, x8", "cmn w7, #1", "cmn w8, #1"),
        ] {
            let (changed, out) = copy_prop(&format!("f:\n    {copy}\n    {cmp}\n    ret\n"));
            assert!(changed, "{copy}; {cmp}");
            assert_eq!(out[2], want, "{copy}; {cmp}");
        }
    }

    /// A 32-bit copy forwards its W view into ordinary sources as well, and
    /// never where the line names the X view (bits 63:32 differ) or may
    /// write a register through an operand other than the first.
    #[test]
    fn a_32_bit_copy_forwards_only_its_w_view() {
        let (changed, out) = copy_prop("f:\n    mov w7, w8\n    add w9, w7, #1\n    ret\n");
        assert!(changed);
        assert_eq!(out[2], "add w9, w8, #1");
        for kept in [
            "f:\n    mov w7, w8\n    cmp x7, #25\n    ret\n",
            "f:\n    mov w7, w8\n    add x9, x7, #1\n    ret\n",
            "f:\n    mov w7, w8\n    ldr w9, [x7]\n    ret\n",
            "f:\n    mov w7, w8\n    swp w9, w7, [x1]\n    ret\n",
            "f:\n    mov x7, x8\n    ldadd x9, x7, [x1]\n    ret\n",
            "f:\n    mov w7, w8\n.L1:\n    cmp w7, #25\n    ret\n",
        ] {
            let (changed, out) = copy_prop(kept);
            assert!(!changed, "{kept} => {out:?}");
        }
    }

    #[test]
    fn loop_hoist_line_insertion_never_truncates_trailing_rodata() {
        // When hoist_loop_invariant_remats duplicates a loop-invariant ADRP+ADD
        // across both a fallthrough preheader and a second entry branch, `lines`
        // grows past its initial length. `peephole_optimize` must refresh `n`
        // so trailing `.rodata` pool constants are never sliced off.
        let asm = concat!(
            "f:\n",
            "    cbz x0, .Lentry2\n",
            "    mov x1, #0\n",
            "    b .Lloop\n",
            ".Lentry2:\n",
            "    mov x1, #1\n",
            ".Lloop:\n",
            "    adrp x9, sym\n",
            "    add x9, x9, :lo12:sym\n",
            "    ldr w2, [x9]\n",
            "    add x1, x1, x2\n",
            "    subs x0, x0, #1\n",
            "    b.ne .Lloop\n",
            "    mov x0, x1\n",
            "    ret\n",
            ".section .rodata\n",
            ".p2align 4\n",
            ".LCFP_2:\n",
            "    .quad 1073741824\n",
            "    .quad 0\n",
        );
        let result = peephole_optimize(asm.to_string());
        assert!(
            result.contains(".LCFP_2:\n    .quad 1073741824\n    .quad 0\n"),
            "trailing .rodata truncated after loop-hoist insertion:\n{result}"
        );
    }

    #[test]
    fn branch_over_branch_folds_compare_and_branch_heads() {
        // `cbnz x0, .Lskip; b .Lfalse; .Lskip:` is how every "branch if
        // non-zero" emitter used to be written. It must collapse to a single
        // inverted compare-and-branch on the real target.
        let asm = concat!(
            "f:\n",
            "    cbnz x0, .Lskip\n",
            "    b .Lfalse\n",
            ".Lskip:\n",
            "    mov x0, #1\n",
            "    ret\n",
            ".Lfalse:\n",
            "    mov x0, #2\n",
            "    ret\n",
        );
        let result = peephole_optimize(asm.to_string());
        assert!(
            result.contains("    cbz x0, .Lfalse\n"),
            "cbnz head was not fused into cbz on the real target:\n{result}"
        );
        assert!(
            !result.contains("    b .Lfalse\n"),
            "the unconditional branch over which cbnz guarded survived:\n{result}"
        );
        assert!(
            result.contains(".Lskip:\n    mov x0, #1\n"),
            "the skip label must stay for other predecessors:\n{result}"
        );
    }

    #[test]
    fn branch_over_branch_folds_bit_test_heads() {
        // tbz/tbnz carry two operands before the target; the fusion must keep
        // them verbatim and only invert the mnemonic.
        let asm = concat!(
            "f:\n",
            "    tbz x2, #63, .Lstack\n",
            "    b .Lreg\n",
            ".Lstack:\n",
            "    mov x0, #1\n",
            "    ret\n",
            ".Lreg:\n",
            "    mov x0, #2\n",
            "    ret\n",
        );
        let result = peephole_optimize(asm.to_string());
        assert!(
            result.contains("    tbnz x2, #63, .Lreg\n"),
            "tbz head was not fused into tbnz on the real target:\n{result}"
        );
        assert!(
            !result.contains("    b .Lreg\n"),
            "the guarded unconditional branch survived:\n{result}"
        );
    }

    /// `tbz`/`tbnz` reach ±32 KB, not the ±1 MB of `cbz`: a target 7000
    /// instructions away keeps its `b` behind a bit-test head, while a `cbz`
    /// head still takes it.
    #[test]
    fn branch_over_branch_measures_bit_test_heads_against_their_reach() {
        let far = |head: &str| {
            let mut asm = format!("f:\n    {head}, .Lskip\n    b .Lfar\n.Lskip:\n");
            for _ in 0..7000 {
                asm.push_str("    .inst 0xd503201f\n");
            }
            asm.push_str("    ret\n.Lfar:\n    mov x0, #2\n    ret\n");
            peephole_optimize(asm)
        };
        let result = far("tbz x2, #63");
        assert!(
            result.contains("    tbz x2, #63, .Lskip\n"),
            "{}",
            &result[..80]
        );
        assert!(result.contains("    b .Lfar\n"), "{}", &result[..80]);
        let result = far("cbz x2");
        assert!(result.contains("    cbnz x2, .Lfar\n"), "{}", &result[..80]);
        assert!(!result.contains("    b .Lfar\n"), "{}", &result[..80]);
    }

    #[test]
    fn branch_over_branch_leaves_compare_and_branch_alone_when_unmeasurable() {
        // `external_fn` is not defined in this unit, so the census cannot prove
        // the ±1 MB compare-and-branch range. The pass must fail closed and keep
        // the unconditional branch (which reaches ±128 MB) in place.
        let asm = concat!(
            "f:\n",
            "    cbnz x0, .Lskip\n",
            "    b external_fn\n",
            ".Lskip:\n",
            "    ret\n",
        );
        let result = peephole_optimize(asm.to_string());
        assert!(
            result.contains("    b external_fn\n"),
            "an unmeasurable compare-and-branch target must not be retargeted:\n{result}"
        );
        assert!(
            result.contains("    cbnz x0, .Lskip\n"),
            "the head must be left untouched:\n{result}"
        );
    }

    #[test]
    fn branch_over_branch_still_folds_condition_code_heads() {
        // Regression guard for the pre-existing b.cc path after the head kinds
        // were unified.
        let asm = concat!(
            "f:\n",
            "    b.eq .Lskip\n",
            "    b .Lne\n",
            ".Lskip:\n",
            "    mov x0, #1\n",
            "    ret\n",
            ".Lne:\n",
            "    mov x0, #2\n",
            "    ret\n",
        );
        let result = peephole_optimize(asm.to_string());
        assert!(
            result.contains("    b.ne .Lne\n"),
            "b.cc head was not fused into its inverse on the real target:\n{result}"
        );
        assert!(
            !result.contains("    b .Lne\n"),
            "the guarded unconditional branch survived:\n{result}"
        );
    }

    #[test]
    fn redundant_conditional_branch_to_its_own_fallthrough_is_removed() {
        // Taken or not, control lands on `.Lnext`; the branch is dead. Sibling
        // of the pre-existing unconditional `b .Lnext` elimination.
        let asm = concat!(
            "f:\n",
            "    cbz x0, .Lnext\n",
            ".Lnext:\n",
            "    mov x0, #1\n",
            "    ret\n",
        );
        let result = peephole_optimize(asm.to_string());
        assert!(
            !result.contains("cbz x0, .Lnext"),
            "a compare-and-branch to its own fall-through label is dead:\n{result}"
        );

        // A conditional branch to a different label is the only instruction
        // that distinguishes the two paths and must be kept.
        let asm = concat!(
            "f:\n",
            "    b.eq .Lother\n",
            ".Lnext:\n",
            "    mov x0, #1\n",
            "    ret\n",
            ".Lother:\n",
            "    mov x0, #2\n",
            "    ret\n",
        );
        let result = peephole_optimize(asm.to_string());
        assert!(
            result.contains("    b.eq .Lother\n"),
            "a live conditional branch was removed:\n{result}"
        );
    }

    #[test]
    fn trampolines_are_threaded_to_the_end_of_the_chain() {
        let asm = concat!(
            "f:\n",
            "    b .Ltramp\n",
            "    ret\n",
            ".Ltramp:\n",
            "    b .Lhop\n",
            ".Lother:\n",
            "    mov x0, #9\n",
            "    ret\n",
            ".Lhop:\n",
            "    b .Lreal\n",
            ".Lrest:\n",
            "    mov x0, #7\n",
            "    ret\n",
            ".Lreal:\n",
            "    mov x0, #3\n",
            "    ret\n",
        );
        let mut lines: Vec<String> = asm.lines().map(str::to_owned).collect();
        let mut kinds: Vec<LineKind> = lines.iter().map(|line| classify_line(line)).collect();
        let n = lines.len();
        assert!(thread_trampolines(&mut lines, &mut kinds, n));
        assert_eq!(lines[1], "    b .Lreal", "entry hop not resolved");
        assert_eq!(lines[3], ".Ltramp:", "the label itself is never removed");
        assert_eq!(
            lines[4], "    b .Lreal",
            "second hop of the chain not folded"
        );
        assert_eq!(lines[11], "    mov x0, #7", "unrelated code is untouched");
    }

    #[test]
    fn trampoline_cycles_are_left_alone() {
        let asm = concat!(
            "f:\n",
            "    b .La\n",
            "    ret\n",
            ".La:\n",
            "    b .Lb\n",
            ".Lmid:\n",
            "    mov x0, #1\n",
            "    ret\n",
            ".Lb:\n",
            "    b .La\n",
            ".Lrest:\n",
            "    mov x0, #2\n",
            "    ret\n",
        );
        let original: Vec<String> = asm.lines().map(str::to_owned).collect();
        let mut lines = original.clone();
        let mut kinds: Vec<LineKind> = lines.iter().map(|line| classify_line(line)).collect();
        let n = lines.len();
        assert!(!thread_trampolines(&mut lines, &mut kinds, n));
        assert_eq!(lines, original);
    }

    #[test]
    fn trampolines_are_threaded_through_the_whole_pipeline() {
        // End-to-end guard: whatever the surrounding passes do, no branch may
        // still hop through the trampoline label.
        let asm = concat!(
            "f:\n",
            "    cmp x0, #0\n",
            "    b.eq .Ltramp\n",
            "    b .Ltramp\n",
            "    ret\n",
            ".Ltramp:\n",
            "    b .Lreal\n",
            ".Lother:\n",
            "    mov x0, #9\n",
            "    ret\n",
            ".Lreal:\n",
            "    mov x0, #3\n",
            "    ret\n",
        );
        let result = peephole_optimize(asm.to_string());
        assert!(
            !result.contains("    b .Ltramp"),
            "the pipeline kept a trampoline hop: {result:?}"
        );
    }
}

#[cfg(test)]
mod frame_store_census_tests {
    use super::*;

    fn leaf(body: &str) -> String {
        format!(
            ".text\n.globl f\n.type f, %function\nf:\n.cfi_startproc\n{body}.cfi_endproc\n.size f, .-f\n"
        )
    }

    fn has(out: &str, line: &str) -> bool {
        out.lines().any(|l| l.trim() == line)
    }

    /// Sizes by mnemonic and register class; unsized forms are `Unknown`.
    #[test]
    fn frame_accesses_are_sized_by_mnemonic_and_register() {
        use FrameAccess::*;
        for (line, want) in [
            ("ldr q0, [sp, #16]", Load(16)),
            ("ldr d1, [sp, #8]", Load(8)),
            ("ldr s2, [sp, #4]", Load(4)),
            ("ldr h3, [sp, #2]", Load(2)),
            ("ldr b4, [sp, #1]", Load(1)),
            ("ldur x5, [sp, #3]", Load(8)),
            ("ldp q0, q1, [sp, #32]", Load(32)),
            ("ldp w0, w1, [sp, #8]", Load(8)),
            ("ldnp x0, x1, [sp, #16]", Load(16)),
            ("ldpsw x0, x1, [sp]", Load(8)),
            ("ldrsh w0, [sp, #6]", Load(2)),
            ("str q0, [sp, #16]", Store),
            ("stlr x0, [sp]", Store),
            ("ld1 {v0.16b}, [sp]", Unknown),
            ("ldxr x0, [sp]", Unknown),
            ("stadd w0, [sp]", Unknown),
            ("prfm pldl1keep, [sp, #64]", Unknown),
        ] {
            assert_eq!(frame_access_bytes(line), want, "{line}");
        }
    }

    /// `ldr q0` reads the high half the integer store wrote.
    #[test]
    fn a_q_register_reload_keeps_the_store_to_its_high_half() {
        let out = peephole_optimize(leaf(
            "    sub sp, sp, #32\n    str x1, [sp, #24]\n    str x2, [sp, #16]\n    ldr q0, [sp, #16]\n    add sp, sp, #32\n    ret\n",
        ));
        assert!(has(&out, "str x1, [sp, #24]"), "{out}");
        assert!(has(&out, "str x2, [sp, #16]"), "{out}");
    }

    /// A frame access the census cannot size keeps every store.
    #[test]
    fn an_unsized_frame_access_disables_the_census() {
        let out = peephole_optimize(leaf(
            "    sub sp, sp, #16\n    str x1, [sp, #8]\n    ld1 {v0.16b}, [sp]\n    add sp, sp, #16\n    ret\n",
        ));
        assert!(has(&out, "str x1, [sp, #8]"), "{out}");
    }
}

#[cfg(test)]
mod def_retarget_tests {
    use super::peephole_optimize;

    fn rows(asm: &str) -> Vec<String> {
        peephole_optimize(asm.to_string())
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    }

    /// The accumulator staging of a homed global address: three lines become
    /// two, the address computed straight into its home.
    #[test]
    fn a_global_address_is_computed_into_its_home() {
        let out = rows(
            "f:\n    adrp x0, A\n    add x0, x0, :lo12:A\n    mov x19, x0\n    mov x0, #0\n    \
             bl g\n    ldr x1, [x19]\n    add x0, x1, #1\n    ret\n",
        );
        assert!(out.contains(&"add x19, x0, :lo12:A".to_string()), "{out:?}");
        assert!(!out.iter().any(|l| l == "mov x19, x0"), "{out:?}");
    }

    /// A load staged through x0 lands in the copy's register, and the
    /// readers in between follow it.
    #[test]
    fn a_staged_load_lands_in_the_copy_and_its_readers_follow() {
        let out = rows(
            ".L1:\n    ldrsw x0, [x6]\n    str x0, [x7]\n    mov x8, x0\n    cmp w8, w21\n    \
             b.lt .L1\n    mov x0, x8\n    ret\n",
        );
        assert!(out.contains(&"ldrsw x8, [x6]".to_string()), "{out:?}");
        assert!(out.contains(&"str x8, [x7]".to_string()), "{out:?}");
        assert!(!out.iter().any(|l| l == "mov x8, x0"), "{out:?}");
    }

    /// The source still read after the copy (here by `ret`, the result
    /// register), the destination touched in between, a call in between,
    /// or a 32-bit copy of a 64-bit load: every copy stays.
    #[test]
    fn the_copy_stays_whenever_the_rename_could_be_observed() {
        let live_after = rows("f:\n    ldr x0, [x1]\n    mov x8, x0\n    str x8, [x2]\n    ret\n");
        assert!(
            live_after.contains(&"ldr x0, [x1]".to_string()),
            "{live_after:?}"
        );
        let dest_read = rows(
            "f:\n    ldr x0, [x1]\n    add x9, x8, #1\n    mov x8, x0\n    str x8, [x9]\n    \
             mov x0, #0\n    ret\n",
        );
        assert!(
            dest_read.contains(&"ldr x0, [x1]".to_string()),
            "{dest_read:?}"
        );
        let across_call = rows(
            "f:\n    ldr x0, [x1]\n    bl g\n    mov x19, x0\n    str x19, [x20]\n    \
             mov x0, #0\n    ret\n",
        );
        assert!(
            across_call.contains(&"mov x19, x0".to_string()),
            "{across_call:?}"
        );
        let narrow = rows(
            "f:\n    ldr x0, [x1]\n    mov w8, w0\n    str x8, [x2]\n    mov x0, #0\n    ret\n",
        );
        assert!(narrow.contains(&"mov w8, w0".to_string()), "{narrow:?}");
    }

    /// A 32-bit copy of a 32-bit definition is renamed like any other.
    #[test]
    fn a_word_copy_of_a_word_definition_is_renamed() {
        let out = rows(
            "f:\n    ldr w0, [x1]\n    mov w8, w0\n    str x8, [x2]\n    mov x0, #0\n    ret\n",
        );
        assert!(out.contains(&"ldr w8, [x1]".to_string()), "{out:?}");
    }

    /// A supervisor call reads x0-x7 without naming them: a definition of
    /// x0 before it is the call's argument, never a copy's source, and a
    /// `cset` into an argument register must keep its 0/1 across it.
    #[test]
    fn nothing_is_renamed_across_a_supervisor_call() {
        let out = rows(
            "f:\n    mov x8, #93\n    mov x0, #7\n    svc #0\n    mov x19, x0\n    \
             str x19, [x20]\n    mov x0, #0\n    ret\n",
        );
        let def = out.iter().position(|l| l == "mov x0, #7");
        let svc = out.iter().position(|l| l == "svc #0");
        assert!(def.is_some() && def < svc, "{out:?}");
        let flag = rows(
            "f:\n    cmp w1, w2\n    cset x0, lt\n    svc #0\n    add x4, x4, x0\n    \
             mov x0, x4\n    ret\n",
        );
        assert!(flag.iter().any(|l| l == "cset x0, lt"), "{flag:?}");
    }

    /// `cset; add` with the 0/1 dying at the add is `cinc` (count_if).
    #[test]
    fn a_counted_comparison_is_a_conditional_increment() {
        let out = rows(
            ".L1:\n    ldrsw x8, [x6]\n    cmp w8, w21\n    cset x0, lt\n    add x4, x4, x0\n    \
             add x6, x6, #4\n    cmp x6, x7\n    b.lt .L1\n    mov x0, x4\n    ret\n",
        );
        assert!(out.contains(&"cinc x4, x4, lt".to_string()), "{out:?}");
        assert!(!out.iter().any(|l| l.starts_with("cset")), "{out:?}");
    }

    /// The flags rewritten between the `cset` and the add, or the 0/1 read
    /// again later: the pair stays.
    #[test]
    fn the_increment_stays_when_flags_or_the_flag_value_survive() {
        let flags = rows(
            "f:\n    cmp w8, w21\n    cset x0, lt\n    cmp x1, x2\n    add x4, x4, x0\n    \
             csel x0, x4, x1, eq\n    ret\n",
        );
        assert!(
            flags.iter().any(|l| l.starts_with("cset x0, lt")),
            "{flags:?}"
        );
        let reused = rows(
            "f:\n    cmp w8, w21\n    cset x3, lt\n    add x4, x4, x3\n    add x0, x4, x3\n    ret\n",
        );
        assert!(
            reused.iter().any(|l| l.starts_with("cset x3, lt")),
            "{reused:?}"
        );
    }
}

/// Calls read the argument registers and destroy the other caller-saved
/// registers without naming any of them, and a move is dead exactly when the
/// function's dataflow says so -- whatever role its register usually plays.
#[cfg(test)]
mod call_liveness_and_dead_move_tests {
    use super::*;

    fn rows(input: &str) -> Vec<String> {
        peephole_optimize(input.to_string())
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    }

    fn classified(text: &[&str]) -> (Vec<String>, Vec<LineKind>) {
        let lines: Vec<String> = text.iter().map(|l| (*l).to_string()).collect();
        let kinds = lines.iter().map(|l| classify_line(l)).collect();
        (lines, kinds)
    }

    /// `mov w5, w0` renamed onto w0 moved the callee's sixth argument out of
    /// x5: the coalescer's liveness does not model the call's argument
    /// reads, so a later write of x0 looked harmless and the call read a
    /// stale x5 (gcc.c-torture va-arg-6, 20040823-1, pr98853-1, ...).
    #[test]
    fn entry_copy_into_argument_register_survives_a_call() {
        let out =
            rows("f:\n    mov w5, w0\n    add w1, w5, #3\n    mov w0, #7\n    bl g\n    ret\n");
        let call = out.iter().position(|l| l == "bl g").expect("call kept");
        assert!(
            out[..call]
                .iter()
                .any(|l| l.starts_with("mov w5, ") || l.starts_with("mov x5, ")),
            "x5 (g's sixth argument) is no longer written before the call: {out:?}"
        );
        // A staged argument renamed with the copy is the same hazard.
        let out = rows(
            "f:\n    mov w5, w0\n    add w20, w5, #3\n    mov w0, #7\n    mov w5, w20\n    \
             bl g\n    mov w0, #0\n    ret\n",
        );
        let call = out.iter().position(|l| l == "bl g").expect("call kept");
        assert!(
            out[..call].iter().any(|l| l.starts_with("mov w5, ")),
            "{out:?}"
        );
    }

    #[test]
    fn gp_dead_from_models_call_reads_and_clobbers() {
        let (lines, kinds) =
            classified(&["    bl g", "    mov x0, #1", "    mov x9, #1", "    ret"]);
        let n = lines.len();
        // x0-x8 are read by the call: live, even though redefined after it.
        for reg in 0..=8 {
            assert!(!gp_dead_from(&lines, &kinds, 0, n, reg), "x{reg}");
        }
        // x9-x17 die at the call unread.
        for reg in 9..=17 {
            assert!(gp_dead_from(&lines, &kinds, 0, n, reg), "x{reg}");
        }
        // The static chain is read by every call.
        assert!(!gp_dead_from(&lines, &kinds, 0, n, 18));
        // Callee-saved registers are handed back by the `ret`.
        assert!(!gp_dead_from(&lines, &kinds, 0, n, 19));
        // Annotated, the call reads exactly its arguments (x0, x2 here) and
        // clobbers the other caller-saved registers unread.
        let call = format!("    bl g{CALL_READS_TAG}5");
        let (lines, kinds) = classified(&[&call, "    mov x0, #1", "    ret"]);
        let n = lines.len();
        for reg in 0..=18 {
            let read = matches!(reg, 0 | 2 | 18);
            assert_eq!(gp_dead_from(&lines, &kinds, 0, n, reg), !read, "x{reg}");
        }
        // A supervisor call reads x0-x8 too (x8 = the syscall number).
        let (lines, kinds) =
            classified(&["    svc #0", "    mov x8, #1", "    mov x0, #0", "    ret"]);
        let n = lines.len();
        assert!(!gp_dead_from(&lines, &kinds, 0, n, 8));
        assert!(!gp_dead_from(&lines, &kinds, 0, n, 2));
    }

    /// `eliminate_unused_x9_address_moves` deleted `mov x9, x3` because the
    /// next line was a label -- but x9 is an ordinary allocatable register in
    /// a pure scalar-ALU function, here a loop-carried operand
    /// (gcc.c-torture pr42833).
    #[test]
    fn dead_moves_follow_liveness_not_register_roles() {
        // x3 changes inside the loop, so x9 must keep its entry value.
        let out = rows(
            "f:\n    mov x9, x3\n.L1:\n    add x0, x0, x9\n    eor x3, x3, x0\n    \
             subs x1, x1, #1\n    b.ne .L1\n    add x0, x0, x3\n    ret\n",
        );
        assert!(out.contains(&"mov x9, x3".to_string()), "{out:?}");
        // A move dead on every path is deleted, across labels and branches.
        let out = rows(
            "g:\n    mov x3, x0\n    cbz x1, .L2\n    mov x3, #1\n    b .L3\n.L2:\n    \
             mov x3, #2\n.L3:\n    add x0, x3, x2\n    ret\n",
        );
        assert!(!out.contains(&"mov x3, x0".to_string()), "{out:?}");
        assert!(out.contains(&"mov x3, #1".to_string()), "{out:?}");
        assert!(out.contains(&"mov x3, #2".to_string()), "{out:?}");
        // Moves the ABI reads stay: an argument before a call, the result
        // before a return, and an indirect-result pointer (x8).
        let out = rows("h:\n    mov x8, x2\n    mov x1, x4\n    bl k\n    mov x0, x5\n    ret\n");
        for kept in ["mov x8, x2", "mov x1, x4", "mov x0, x5"] {
            assert!(out.contains(&kept.to_string()), "{kept}: {out:?}");
        }
        // A jump table hides the successors: every move stays.
        let out = rows("j:\n    mov x3, x0\n    br x2\n.L5:\n    mov x3, #1\n    ret\n");
        assert!(out.contains(&"mov x3, x0".to_string()), "{out:?}");
    }

    /// gcc.c-torture pr24716 at -O1, as the emitter hands it to the
    /// peephole (`f`, with the debug directives removed).  The inner loops
    /// rotate, and the rotated latch used to stay one multi-line slot
    /// (`cmp; b.cc .Lbody; b .Lexit` classified `Other`): every CFG pass
    /// then saw it fall through into the exit block, `eliminate_dead_moves`
    /// deleted the loop-carried `mov x7, #1` (`j = 1`) and the copies feeding
    /// `.LBB1`, and `f` never returned.  Splitting the slot right after
    /// rotation keeps them.
    #[test]
    fn rotated_latches_are_real_branches_to_every_cfg_pass() {
        let out = rows(
            "f:\n\
                 stp x29, x30, [sp, #-32]!\n\
                 mov x29, sp\n\
                 stp x19, x21, [sp, #16]\n\
                 mov w19, w0\n\
                 mov w21, w1\n\
                 mov x4, x19\n\
                 mov x5, x21\n\
                 mov x0, #0\n\
                 mov x21, x0\n\
                 mov x0, #0\n\
                 mov x7, x0\n\
             .LBB1:\n\
                 cmp w21, #2\n\
                 b.le .Lskip_26\n\
                 b .LBB2\n\
             .Lskip_26:\n\
                 b .LBB5\n\
             .LBB2:\n\
                 mov x8, x21\n\
                 mov x6, x7\n\
             .LBB3:\n\
                 sub w6, w6, #1\n\
                 add w8, w8, #1\n\
                 cmp w6, #2\n\
                 b.le .Lskip_27\n\
                 b .LBB3\n\
             .Lskip_27:\n\
                 b .LBB4\n\
             .LBB4:\n\
                 mov x21, x8\n\
                 mov x7, x6\n\
             .LBB5:\n\
                 cmp w7, #1\n\
                 b.ne .Lskip_28\n\
                 b .LBB27\n\
             .Lskip_28:\n\
                 b .LBB6\n\
             .LBB6:\n\
                 mov x13, x21\n\
             .LBB7:\n\
                 cmp w13, w5\n\
                 b.le .Lskip_29\n\
                 b .LBB8\n\
             .Lskip_29:\n\
                 b .LBB11\n\
             .LBB8:\n\
                 cmp w7, w5\n\
                 b.ne .Lskip_30\n\
                 b .LBB9\n\
             .Lskip_30:\n\
                 b .LBB10\n\
             .LBB9:\n\
                 add w13, w13, #1\n\
             .LBB10:\n\
                 cmp w13, w5\n\
                 b.le .Lskip_31\n\
                 b .LBB8\n\
             .Lskip_31:\n\
                 b .LBB11\n\
             .LBB11:\n\
                 adrp x0, :got:W\n\
                 ldr x0, [x0, :got_lo12:W]\n\
                 mov x14, x0\n\
             .LBB12:\n\
                 sxtw x6, w4\n\
                 ldrsw x6, [x14, x6, lsl #2]\n\
             .LBB13:\n\
                 cmp w6, #0\n\
                 b.eq .Lskip_32\n\
                 b .LBB14\n\
             .Lskip_32:\n\
                 b .LBB15\n\
             .LBB14:\n\
                 sxtw x13, w4\n\
                 lsl x6, x13, #2\n\
                 str wzr, [x14, x13, lsl #2]\n\
                 mov x0, #1\n\
                 mov x13, x0\n\
                 mov x0, #0\n\
                 mov x6, x0\n\
             .LBB15:\n\
                 cmp w5, #1\n\
                 b.ge .Lskip_33\n\
                 b .LBB13\n\
             .Lskip_33:\n\
                 b .LBB16\n\
             .LBB16:\n\
                 cmp w4, #0\n\
                 b.le .Lskip_34\n\
                 b .LBB17\n\
             .Lskip_34:\n\
                 b .LBB18\n\
             .LBB17:\n\
                 b .LBB12\n\
             .LBB18:\n\
                 mov x8, x4\n\
             .LBB19:\n\
                 sxtw x14, w8\n\
                 adrp x0, :got:Link\n\
                 ldr x0, [x0, :got_lo12:Link]\n\
                 mov x4, x0\n\
                 ldrsw x6, [x4, x14, lsl #2]\n\
                 mov x0, #0\n\
                 mov x8, x0\n\
             .LBB20:\n\
                 cmp w8, w7\n\
                 b.ge .Lskip_35\n\
                 b .LBB21\n\
             .Lskip_35:\n\
                 b .LBB24\n\
             .LBB21:\n\
                 cmn w6, #1\n\
                 b.eq .Lskip_36\n\
                 b .LBB22\n\
             .Lskip_36:\n\
                 b .LBB23\n\
             .LBB22:\n\
                 add w13, w13, #1\n\
                 add w8, w8, #1\n\
             .LBB23:\n\
                 cmp w8, w7\n\
                 b.ge .Lskip_37\n\
                 b .LBB21\n\
             .Lskip_37:\n\
                 b .LBB24\n\
             .LBB24:\n\
                 cmn w6, #1\n\
                 b.eq .Lskip_38\n\
                 b .LBB25\n\
             .Lskip_38:\n\
                 b .LBB26\n\
             .LBB25:\n\
                 mov x8, x6\n\
                 b .LBB19\n\
             .LBB26:\n\
                 mov x4, x6\n\
                 mov x5, x8\n\
                 mov x21, x13\n\
                 mov x0, #1\n\
                 mov x7, x0\n\
                 b .LBB1\n\
             .LBB27:\n\
                 mov x0, x21\n\
                 ldp x19, x21, [sp, #16]\n\
                 ldp x29, x30, [sp], #32\n\
                 ret\n\
             .size f, .-f\n",
        );
        for kept in ["mov x7, #1", "mov x4, x6", "mov x5, x8"] {
            assert!(out.contains(&kept.to_string()), "{kept} deleted: {out:?}");
        }
        // The split itself: a live multi-line slot becomes one classified row
        // per line, a deleted one stays one deleted row.
        let mut lines = vec![
            "    cmp w6, #2\n    b.gt .LBB3\n    b .Lskip_27".to_string(),
            "    mov x1, x2\n    mov x3, x4".to_string(),
            "    ret".to_string(),
        ];
        let mut kinds = vec![LineKind::Other, LineKind::Nop, LineKind::Ret];
        let n = split_multiline_slots(&mut lines, &mut kinds);
        assert_eq!(n, 5);
        assert_eq!(kinds[0], LineKind::Compare);
        assert_eq!(kinds[1], LineKind::CondBranch);
        assert_eq!(kinds[2], LineKind::Branch);
        assert_eq!(kinds[3], LineKind::Nop);
        assert_eq!(kinds[4], LineKind::Ret);
        assert!(lines.iter().take(3).all(|l| !l.contains('\n')), "{lines:?}");
    }

    /// `-(x * y)` is one `fnmul` when the product dies at the negation.
    #[test]
    fn negated_products_are_fnmul() {
        let out = rows("f:\n    fmov d16, d0\n    fmul d16, d16, d1\n    fneg d0, d16\n    ret\n");
        assert_eq!(out, ["f:", "fnmul d0, d0, d1", "ret"], "{out:?}");
        let out = rows("g:\n    fmul s20, s1, s2\n    fneg s20, s20\n    str s20, [x0]\n    ret\n");
        assert!(out.contains(&"fnmul s20, s1, s2".to_string()), "{out:?}");
        // The product read again, a d8-d15 product, or a branch before
        // `ret`: the multiply and the negation stay apart.
        for asm in [
            "h:\n    fmul d16, d1, d2\n    fneg d0, d16\n    fadd d0, d0, d16\n    ret\n",
            "k:\n    fmul d9, d1, d2\n    fneg d0, d9\n    ret\n",
            "m:\n    fmul d16, d1, d2\n    fneg d0, d16\n    cbz x0, .L1\n.L1:\n    ret\n",
            // A register-list range reads v17 without naming it.
            "n:\n    fmul d17, d1, d2\n    fneg d0, d17\n    st1 {v16.2d-v18.2d}, [x0]\n    ret\n",
        ] {
            let out = rows(asm);
            assert!(
                !out.iter().any(|l| l.starts_with("fnmul")),
                "{asm:?}: {out:?}"
            );
        }
    }

    /// A parameter copied from its argument register into a d16+ home is
    /// read in place on a straight-line path to `ret`; the copy goes.
    #[test]
    fn fp_entry_copies_are_read_in_place() {
        let out = rows("f:\n    fmov d16, d0\n    fneg d17, d16\n    fmov d0, d17\n    ret\n");
        assert_eq!(out, ["f:", "fneg d0, d0", "ret"], "{out:?}");
        let out = rows(
            "g:\n    fmov d16, d0\n    fmov d17, d1\n    fmov d18, d2\n    \
             fmadd d19, d16, d17, d18\n    fmov d0, d19\n    ret\n",
        );
        assert_eq!(out, ["g:", "fmadd d0, d0, d1, d2", "ret"], "{out:?}");
        // FP -> integer conversions read the home like any other source:
        // `(int)d` / `(long)d` leave just the conversion.
        let out = rows("c:\n    fmov d16, d0\n    fcvtzs w0, d16\n    sxtw x0, w0\n    ret\n");
        assert_eq!(
            out,
            ["c:", "fcvtzs w0, d0", "sxtw x0, w0", "ret"],
            "{out:?}"
        );
        let out = rows("u:\n    fmov s16, s0\n    fcvtzu x0, s16\n    ret\n");
        assert_eq!(out, ["u:", "fcvtzu x0, s0", "ret"], "{out:?}");
        // A conditional compare reads both homes and writes only flags.
        let out = rows(
            "q:\n    fmov d16, d0\n    fmov d17, d1\n    cmp x0, #0\n    \
             fccmp d16, d17, #0, ne\n    cset w0, gt\n    ret\n",
        );
        assert!(out.contains(&"fccmp d0, d1, #0, ne".to_string()), "{out:?}");
        assert!(!out.iter().any(|l| l.starts_with("fmov")), "{out:?}");
        // Every shape that needs the copy keeps it: a q/v view of the home
        // (bits 127:64 were zeroed), the source written before the last
        // read, a branch on the path, the home written again.
        for (asm, kept) in [
            (
                "h:\n    fmov d16, d0\n    mov v0.16b, v16.16b\n    ret\n",
                "fmov d16, d0",
            ),
            // A read wider than the copy, and a register list.
            (
                "r:\n    fmov s16, s0\n    fmov x0, d16\n    ret\n",
                "fmov s16, s0",
            ),
            (
                "t:\n    fmov d16, d0\n    st1 {v16.2d}, [x0]\n    ret\n",
                "fmov d16, d0",
            ),
            (
                "k:\n    fmov d16, d0\n    fmov d0, d1\n    fadd d0, d0, d16\n    ret\n",
                "fmov d16, d0",
            ),
            (
                "m:\n    fmov d16, d0\n    cbz x0, .L1\n    fneg d0, d16\n.L1:\n    ret\n",
                "fmov d16, d0",
            ),
            (
                "p:\n    fmov d16, d0\n    fadd d16, d16, d1\n    fmul d17, d16, d16\n    \
                 fmov d0, d17\n    ret\n",
                "fmov d16, d0",
            ),
        ] {
            let out = rows(asm);
            assert!(out.contains(&kept.to_string()), "{asm:?}: {out:?}");
        }
    }

    /// An FP result computed into a d16+ home and copied into d0 before
    /// `ret` is computed into d0 directly; every shape whose copy carries
    /// information keeps it.
    #[test]
    fn fp_results_are_computed_into_the_return_register() {
        let out = rows("f:\n    fadd d18, d16, d17\n    fmov d0, d18\n    ret\n");
        assert_eq!(out, ["f:", "fadd d0, d16, d17", "ret"], "{out:?}");
        // With the entry copies forwarded too, the leaf is GCC's.
        let out = rows(
            "f:\n    fmov d16, d0\n    fmov d17, d1\n    fadd d18, d16, d17\n    fmov d0, d18\n    ret\n",
        );
        assert_eq!(out, ["f:", "fadd d0, d0, d1", "ret"], "{out:?}");
        // General-register epilogue lines may separate the copy from `ret`.
        let out = rows(
            "g:\n    stp x29, x30, [sp, #-16]!\n    mov x29, sp\n    bl h\n    fneg s17, s16\n    \
             fmov s0, s17\n    ldp x29, x30, [sp], #16\n    ret\n",
        );
        assert!(out.contains(&"fneg s0, s16".to_string()), "{out:?}");
        // d1-d15 (HFA members, callee-saved), a label between definition
        // and copy, a view change, a non-arithmetic definition and an FP
        // line after the copy all keep the copy.
        for (asm, kept) in [
            (
                "h:\n    fadd d1, d2, d3\n    fmov d0, d1\n    ret\n",
                "fmov d0, d1",
            ),
            (
                "k:\n    fadd d18, d16, d17\n.L1:\n    fmov d0, d18\n    ret\n",
                "fmov d0, d18",
            ),
            (
                "m:\n    fadd s18, s16, s17\n    fmov d0, d18\n    ret\n",
                "fmov d0, d18",
            ),
            (
                "p:\n    str d18, [x0]\n    fmov d0, d18\n    ret\n",
                "fmov d0, d18",
            ),
            (
                "q:\n    fadd d18, d16, d17\n    fmov d0, d18\n    fmov d1, d16\n    ret\n",
                "fmov d0, d18",
            ),
        ] {
            let out = rows(asm);
            assert!(out.contains(&kept.to_string()), "{asm:?}: {out:?}");
        }
    }

    /// The emitter's annotation names the registers a callee takes values
    /// in: a value left in any other argument register dies at the call, and
    /// the annotation never reaches the output.
    #[test]
    fn annotated_call_reads_only_its_arguments() {
        let tag = CALL_READS_TAG;
        let out = rows(&format!(
            "f:\n    mov x1, #5\n    mov x0, #1\n    bl g{tag}1\n    mov x0, #0\n    ret\n"
        ));
        assert!(!out.contains(&"mov x1, #5".to_string()), "{out:?}");
        assert!(out.contains(&"mov x0, #1".to_string()), "{out:?}");
        assert!(out.contains(&"bl g".to_string()), "{out:?}");
        // Unannotated, the call may read x1.
        let out = rows("f:\n    mov x1, #5\n    mov x0, #1\n    bl g\n    mov x0, #0\n    ret\n");
        assert!(out.contains(&"mov x1, #5".to_string()), "{out:?}");
        // x8 (a memory-result pointer) is read when its bit says so, the
        // static chain x18 always.
        let out = rows(&format!(
            "f:\n    mov x8, x2\n    mov x18, x3\n    mov x7, x4\n    bl g{tag}256\n    \
             mov x0, #0\n    ret\n"
        ));
        assert!(out.contains(&"mov x8, x2".to_string()), "{out:?}");
        assert!(out.contains(&"mov x18, x3".to_string()), "{out:?}");
        assert!(!out.contains(&"mov x7, x4".to_string()), "{out:?}");
        assert!(
            out.iter().all(|l| !l.contains("lccc-call-reads")),
            "{out:?}"
        );
        // The entry-copy coalescer may rename a copy into an argument
        // register the next call does not read (unannotated, the same input
        // keeps the copy: `entry_copy_into_argument_register_survives_a_call`).
        let out = rows(&format!(
            "f:\n    mov w5, w0\n    add w1, w5, #3\n    mov w0, #7\n    bl g{tag}3\n    \
             mov w0, #0\n    ret\n"
        ));
        assert!(out.contains(&"add w1, w0, #3".to_string()), "{out:?}");
        assert!(
            out.iter().all(|l| !l.contains("w5") && !l.contains("x5")),
            "{out:?}"
        );
    }

    /// The unoptimized paths drop the annotation too, but never touch the
    /// text of an inline-assembly body.
    #[test]
    fn call_annotations_are_stripped_outside_user_text() {
        let tag = CALL_READS_TAG;
        let text = format!("f:\n    bl g{tag}3\n#APP\n    nop{tag}9\n#NO_APP\n    ret\n");
        assert_eq!(
            strip_call_annotations(text),
            format!("f:\n    bl g\n#APP\n    nop{tag}9\n#NO_APP\n    ret\n")
        );
        let plain = "f:\n    bl g\n    ret\n".to_string();
        assert_eq!(strip_call_annotations(plain.clone()), plain);
    }

    /// `b.ge .L9; b .L1` closing a loop whose exit block is laid out
    /// elsewhere: the conditional takes the back edge, so an iteration runs
    /// one branch instead of two.
    #[test]
    fn loop_latch_takes_the_conditional_back_edge() {
        let out = rows(
            "f:\n    mov x2, #0\n.L1:\n    add x2, x2, x0\n    subs x1, x1, #1\n    \
             b.eq .L9\n    b .L1\n.L5:\n    mov x0, #5\n    ret\n.L9:\n    mov x0, x2\n    ret\n",
        );
        let latch = out
            .iter()
            .position(|l| l == "b.ne .L1")
            .expect("conditional back edge");
        assert_eq!(out[latch + 1], "b .L9", "{out:?}");
        // cbz/cbnz invert the same way.
        let out = rows(
            "f:\n    mov x2, #0\n.L1:\n    add x2, x2, x0\n    sub x1, x1, #1\n    \
             cbz x1, .L9\n    b .L1\n.L5:\n    mov x0, #5\n    ret\n.L9:\n    mov x0, x2\n    ret\n",
        );
        assert!(out.contains(&"cbnz x1, .L1".to_string()), "{out:?}");
        // An "exit" into the loop body, and tbz (+-32 KB), stay as written.
        let out = rows(
            "f:\n.L1:\n    add x2, x2, x0\n.L2:\n    subs x1, x1, #1\n    b.eq .L2\n    \
             b .L1\n    mov x0, x2\n    ret\n",
        );
        assert!(out.contains(&"b.eq .L2".to_string()), "{out:?}");
        let out = rows(
            "f:\n.L1:\n    add x2, x2, x0\n    sub x1, x1, #1\n    tbz x1, #3, .L9\n    \
             b .L1\n.L5:\n    mov x0, #5\n    ret\n.L9:\n    mov x0, x2\n    ret\n",
        );
        assert!(out.contains(&"tbz x1, #3, .L9".to_string()), "{out:?}");
    }
}

#[cfg(test)]
mod return_extension_tests {
    use super::*;

    fn run(body: &str, bits: u32) -> Vec<String> {
        let asm = format!(
            "f:\n.cfi_startproc\n    {RET_BITS_MARKER}{bits}\n{body}    ret\n.cfi_endproc\n"
        );
        peephole_optimize(asm)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('.') && !l.ends_with(':'))
            .map(str::to_string)
            .collect()
    }

    /// AAPCS64 leaves the bits of x0 above a narrow result unspecified: an
    /// extension that keeps the result's own bits is unobservable at `ret`.
    #[test]
    fn narrow_result_extensions_before_ret_are_unobservable() {
        // int f(long x) { return (int)x; }
        assert_eq!(run("    sxtw x0, w0\n", 32), ["ret"]);
        // unsigned char f(unsigned x): both extensions go.
        assert_eq!(run("    mov w0, w0\n    and x0, x0, #0xff\n", 8), ["ret"]);
        // short f(int a, int b) { return a * b; }
        assert_eq!(
            run("    mul w0, w0, w1\n    sxth x0, w0\n", 16),
            ["mul w0, w0, w1", "ret"]
        );
        // The epilogue's restores sit between the extension and `ret`.
        assert_eq!(
            run(
                "    add x0, x19, x20\n    sxtw x0, w0\n    ldp x19, x20, [sp, #16]\n    ldp x29, x30, [sp], #32\n",
                32
            ),
            [
                "add x0, x19, x20",
                "ldp x19, x20, [sp, #16]",
                "ldp x29, x30, [sp], #32",
                "ret"
            ]
        );
        // An extension of another register leaves a 32-bit move at most.
        let out = run("    fcvtzs w4, d0\n    sxtw x0, w4\n", 32);
        assert!(!out.iter().any(|l| l.starts_with("sxtw")), "{out:?}");
        // Narrower than the result: the extension changes bits the caller
        // reads (`unsigned short f(unsigned x) { return (unsigned char)x; }`).
        assert_eq!(
            run("    and w0, w0, #0xff\n", 16),
            ["and w0, w0, #0xff", "ret"]
        );
        assert_eq!(run("    sxth x0, w0\n", 32), ["sxth x0, w0", "ret"]);
        // x0 read on the way, or a join before the return: kept.
        assert!(
            run("    sxtw x0, w0\n    str x0, [x1]\n", 32).contains(&"sxtw x0, w0".to_string())
        );
        let joined = run("    sxtw x0, w0\n.L1:\n", 32);
        assert!(joined.contains(&"sxtw x0, w0".to_string()), "{joined:?}");
    }

    /// Without the annotation (a 64-bit result) `mov w0, w0` is the zero
    /// extension the caller reads, and the annotation never reaches the
    /// output -- optimized or not.
    #[test]
    fn wide_results_keep_their_extension_and_the_annotation_never_leaks() {
        let asm = "f:\n.cfi_startproc\n    mov w0, w0\n    ret\n.cfi_endproc\n";
        assert!(peephole_optimize(asm.into()).contains("mov w0, w0"));
        // The annotation of one function does not reach the next.
        let two = format!("f:\n    {RET_BITS_MARKER}32\n    ret\ng:\n    mov w0, w0\n    ret\n");
        let out = peephole_optimize(two.clone());
        assert!(out.contains("mov w0, w0"), "{out}");
        assert!(!out.contains("lccc-ret-bits"), "{out}");
        assert!(!strip_call_annotations(two).contains("lccc-ret-bits"));
    }
}

#[cfg(test)]
mod narrow_sign_test_tests {
    use super::*;

    fn fold(body: &str) -> (bool, Vec<String>) {
        let asm = format!("f:\n.cfi_startproc\n{body}.cfi_endproc\n");
        let mut lines: Vec<String> = asm.lines().map(str::to_owned).collect();
        let mut kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let n = lines.len();
        let changed = fold_narrow_sign_tests(&mut lines, &mut kinds, n);
        let kept = lines
            .iter()
            .zip(&kinds)
            .filter(|(l, k)| {
                **k != LineKind::Nop && !l.trim().starts_with(".cfi") && !l.ends_with(':')
            })
            .map(|(l, _)| l.trim().to_string())
            .collect();
        (changed, kept)
    }

    /// `(signed char)c < 0` / `>= 0`: bit 7 of the source, through `tst`
    /// for a branch or a select and `ubfx`/`sbfx` for a materialized `lt`.
    #[test]
    fn a_narrow_sign_test_reads_the_source_bit() {
        let (changed, out) = fold("    sxtb x4, w0\n    cmp w4, #0\n    cset x0, ge\n    ret\n");
        assert!(changed);
        assert_eq!(out, ["tst w0, #0x80", "cset x0, eq", "ret"]);
        let (_, out) = fold("    sxtb w4, w0\n    cmp w4, #0\n    cset w0, lt\n    ret\n");
        assert_eq!(out, ["ubfx w0, w0, #7, #1", "ret"]);
        let (_, out) = fold("    sxth x5, w1\n    cmp x5, #0\n    cset x0, lt\n    ret\n");
        assert_eq!(out, ["ubfx x0, x1, #15, #1", "ret"]);
        let (_, out) = fold("    sxtb w4, w2\n    cmp w4, #0\n    csetm w0, mi\n    ret\n");
        assert_eq!(out, ["sbfx w0, w2, #7, #1", "ret"]);
        let (_, out) = fold(
            "    sxth w4, w2\n    cmp w4, wzr\n    csinc w5, w5, w5, ge\n    mov w0, w5\n    ret\n",
        );
        assert_eq!(
            out,
            [
                "tst w2, #0x8000",
                "csinc w5, w5, w5, eq",
                "mov w0, w5",
                "ret"
            ]
        );
        let (_, out) = fold("    sxtb w9, w9\n    cmp w9, #0\n    csel w0, w2, w3, pl\n    ret\n");
        assert_eq!(out, ["tst w9, #0x80", "csel w0, w2, w3, eq", "ret"]);
        // x1 is part of a full-width result, so a `ret` reads it ...
        let (changed, _) = fold("    sxtb w1, w1\n    cmp w1, #0\n    cset w0, ge\n    ret\n");
        assert!(!changed);
        // ... but not when the prologue marks an `int` result.
        let (changed, out) = fold(&format!(
            "    {RET_BITS_MARKER}32\n    sxtb w1, w1\n    cmp w1, #0\n    cset w0, ge\n    ret\n"
        ));
        assert!(changed);
        assert_eq!(out, ["tst w1, #0x80", "cset w0, eq", "ret"]);
        // Lines between that leave the source and the extension alone.
        let (changed, out) = fold(
            "    sxtb x5, w0\n    mov w6, w1\n    mov w7, w2\n    cmp w5, #0\n    csel w0, w6, w7, ge\n    ret\n",
        );
        assert!(changed);
        assert_eq!(
            out,
            [
                "mov w6, w1",
                "mov w7, w2",
                "tst w0, #0x80",
                "csel w0, w6, w7, eq",
                "ret"
            ]
        );
        // A select whose operands are staged after the compare
        // (`load_sign8`: `(signed char)p[i] < 0 ? 5 : 9`); the staging
        // overwrites the extension.
        let (changed, out) = fold(
            "    sxtb w1, w4\n    cmp w1, #0\n    mov x1, #9\n    mov x2, #5\n    csel w0, w2, w1, lt\n    ret\n",
        );
        assert!(changed);
        assert_eq!(
            out,
            [
                "tst w4, #0x80",
                "mov x1, #9",
                "mov x2, #5",
                "csel w0, w2, w1, ne",
                "ret"
            ]
        );
        // A branch: the flags die on both edges.
        let (changed, out) = fold(
            "    sxtb w7, w6\n    cmp w7, #0\n    b.lt .L1\n    mov w0, #1\n    ret\n.L1:\n    mov w0, #2\n    ret\n",
        );
        assert!(changed);
        assert_eq!(
            out,
            [
                "tst w6, #0x80",
                "b.ne .L1",
                "mov w0, #1",
                "ret",
                "mov w0, #2",
                "ret"
            ]
        );
    }

    #[test]
    fn a_narrow_sign_test_keeps_what_else_reads() {
        for kept in [
            // The extension is read after the compare (here by the select).
            "    sxtb w4, w0\n    cmp w4, #0\n    csel w0, w4, wzr, lt\n    ret\n",
            // ... or returned.
            "    sxtb x0, w0\n    cmp w0, #0\n    cset w1, lt\n    ret\n",
            // Conditions that read Z or C.
            "    sxtb w4, w0\n    cmp w4, #0\n    cset w0, gt\n    ret\n",
            "    sxtb w4, w0\n    cmp w4, #0\n    cset w0, eq\n    ret\n",
            "    sxtb w4, w0\n    cmp w4, #0\n    cset w0, hs\n    ret\n",
            // A second flag reader after the first.
            "    sxtb w4, w0\n    cmp w4, #0\n    cset w0, lt\n    cinc w0, w0, ge\n    ret\n",
            "    sxtb w4, w0\n    cmp w4, #0\n    b.lt .L1\n    b.gt .L2\n    ret\n.L1:\n    ret\n.L2:\n    ret\n",
            // ... on the branch's taken edge.
            "    sxtb w4, w0\n    cmp w4, #0\n    b.lt .L1\n    ret\n.L1:\n    cset w0, eq\n    ret\n",
            // Not a compare with zero, or not in the extension's block.
            "    sxtb w4, w0\n    cmp w4, #1\n    cset w0, lt\n    ret\n",
            "    sxtb w4, w0\n.L0:\n    cmp w4, #0\n    cset w0, lt\n    ret\n",
            "    sxtb w4, w0\n    bl g\n    cmp w4, #0\n    cset w0, lt\n    ret\n",
            // A line between that writes the source or reads the extension.
            "    sxtb w4, w0\n    add w0, w0, #1\n    cmp w4, #0\n    cset w2, lt\n    ret\n",
            "    sxtb w4, w0\n    add w5, w4, #1\n    cmp w4, #0\n    cset w0, lt\n    ret\n",
            // A compare of another register.
            "    sxtb w4, w0\n    cmp w5, #0\n    cset w0, lt\n    ret\n",
            // The first flag access past the compare is a writer, or a
            // reader of the extension; a call or a label comes first.
            "    sxtb w4, w0\n    cmp w4, #0\n    adds w5, w5, #1\n    cset w0, lt\n    ret\n",
            "    sxtb w4, w0\n    cmp w4, #0\n    mov w5, w4\n    cset w0, lt\n    ret\n",
            "    sxtb w4, w0\n    cmp w4, #0\n    bl g\n    cset w0, lt\n    ret\n",
            "    sxtb w4, w0\n    cmp w4, #0\n.L3:\n    cset w0, lt\n    ret\n",
            // A 64-bit compare of a W-form extension: bit 63 is zero, so
            // `lt` never holds -- not bit 7.
            "    sxtb w4, w0\n    cmp x4, #0\n    cset w0, lt\n    ret\n",
            "    sxth w4, w0\n    cmp x4, xzr\n    b.ge .L1\n    ret\n.L1:\n    ret\n",
        ] {
            let (changed, out) = fold(kept);
            assert!(!changed, "{kept} => {out:?}");
        }
    }

    /// The flag semantics the rewrite rests on, for every byte and halfword
    /// pattern with arbitrary bits above: after `cmp sext(s), #0`, `lt`/`mi`
    /// hold exactly when `tst s, #sign` leaves Z clear, and the `ubfx` of the
    /// sign bit is the `cset lt` value.
    #[test]
    fn the_sign_bit_is_the_compare_with_zero() {
        for (bits, sign) in [(8u32, 0x80u32), (16, 0x8000)] {
            for low in (0u32..1 << bits).step_by(if bits == 8 { 1 } else { 7 }) {
                for high in [
                    0u32,
                    0x5a5a_0000 & !((1 << bits) - 1),
                    0xffff_ff00 << (bits - 8),
                ] {
                    let s = low | high;
                    let t = if bits == 8 {
                        i32::from(s as u8 as i8)
                    } else {
                        i32::from(s as u16 as i16)
                    };
                    // cmp t, #0: N = t<31>, V = 0, so lt = N.
                    let lt = t < 0;
                    let z_after_tst = s & sign == 0;
                    assert_eq!(lt, !z_after_tst, "{s:#x}");
                    assert_eq!(u32::from(lt), (s >> (bits - 1)) & 1, "{s:#x}");
                }
            }
        }
    }

    /// End to end: a signed-char sign test in a loop and a `cset` lose the
    /// extension (`ascii_prefix`, `count_hi`).
    #[test]
    fn the_pipeline_folds_narrow_sign_tests() {
        let asm = format!(
            "f:\n.cfi_startproc\n    {RET_BITS_MARKER}32\n.LBB2:\n    ldrb w6, [x0, x5]\n    sxtb w1, w6\n    cmp w1, #0\n    b.lt .L9\n    add x5, x5, #1\n    cmp x5, x4\n    b.lt .LBB2\n.L9:\n    mov x0, x5\n    ret\n.cfi_endproc\n"
        );
        let out = peephole_optimize(asm);
        assert!(out.contains("tst w6, #0x80"), "{out}");
        assert!(out.contains("b.ne .L9"), "{out}");
        assert!(!out.contains("sxtb"), "{out}");
    }
}

#[cfg(test)]
mod extension_load_tests {
    use super::*;

    fn fold(body: &str) -> (bool, Vec<String>) {
        let asm = format!("f:\n.cfi_startproc\n{body}.cfi_endproc\n");
        let mut lines: Vec<String> = asm.lines().map(str::to_owned).collect();
        let mut kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let n = lines.len();
        let changed = fold_extensions_into_loads(&mut lines, &mut kinds, n);
        let kept = lines
            .iter()
            .zip(&kinds)
            .filter(|(l, k)| {
                **k != LineKind::Nop && !l.trim().starts_with(".cfi") && !l.ends_with(':')
            })
            .map(|(l, _)| l.trim().to_string())
            .collect();
        (changed, kept)
    }

    /// Each load and extension pair, in every addressing form the emitter
    /// uses: the narrow load of the extension's signedness.
    #[test]
    fn a_narrow_load_takes_the_extension() {
        for (body, load) in [
            (
                "ldrb w4, [x0, w1, sxtw #0]\n    sxtb x0, w4",
                "ldrsb x0, [x0, w1, sxtw #0]",
            ),
            ("ldrb w6, [x0, x5]\n    sxtb w1, w6", "ldrsb w1, [x0, x5]"),
            (
                "ldrh w4, [x0, w1, sxtw #1]\n    sxth x0, w4",
                "ldrsh x0, [x0, w1, sxtw #1]",
            ),
            (
                "ldr w4, [x0, w1, sxtw #2]\n    sxtw x0, w4",
                "ldrsw x0, [x0, w1, sxtw #2]",
            ),
            (
                "ldr w4, [x9, :lo12:tab]\n    sxtw x2, w4",
                "ldrsw x2, [x9, :lo12:tab]",
            ),
            (
                "ldrsw x6, [x0, w1, sxtw #2]\n    mov w0, w6",
                "ldr w0, [x0, w1, sxtw #2]",
            ),
            (
                "ldurb w4, [x0, #-3]\n    sxtb w0, w4",
                "ldursb w0, [x0, #-3]",
            ),
            (
                "ldurh w4, [x0, #-6]\n    sxth x0, w4",
                "ldursh x0, [x0, #-6]",
            ),
            (
                "ldur w4, [x0, #-12]\n    sxtw x0, w4",
                "ldursw x0, [x0, #-12]",
            ),
            ("ldrsb w4, [x1, #7]\n    uxtb w0, w4", "ldrb w0, [x1, #7]"),
            ("ldrsb x4, [x1]\n    and x0, x4, #0xff", "ldrb w0, [x1]"),
            (
                "ldursb w4, [x1, #-1]\n    and w0, w4, #255",
                "ldurb w0, [x1, #-1]",
            ),
            (
                "ldrsh w4, [x1, #2]\n    and w0, w4, #0xffff",
                "ldrh w0, [x1, #2]",
            ),
            ("ldrsh x4, [x1, #2]\n    uxth w0, w4", "ldrh w0, [x1, #2]"),
            ("ldursw x4, [x1, #-4]\n    mov w0, w4", "ldur w0, [x1, #-4]"),
            // A writeback form whose base is not the destination.
            ("ldrb w4, [x1], #1\n    sxtb x0, w4", "ldrsb x0, [x1], #1"),
            ("ldrh w4, [x1, #2]!\n    sxth x0, w4", "ldrsh x0, [x1, #2]!"),
            // In place.
            ("ldrb w0, [x1]\n    sxtb x0, w0", "ldrsb x0, [x1]"),
        ] {
            let (changed, out) = fold(&format!("    {body}\n    ret\n"));
            assert!(changed, "{body}");
            assert_eq!(out, [load, "ret"], "{body}");
        }
    }

    #[test]
    fn a_narrow_load_keeps_what_needs_it() {
        for kept in [
            // The loaded value is read again.
            "    ldrb w4, [x1]\n    sxtb w5, w4\n    add w0, w5, w4\n    ret\n",
            // ... or returned (x1 is part of a full-width result).
            "    ldrb w1, [x2]\n    sxtb w0, w1\n    ret\n",
            // A writeback base the new load would also write.
            "    ldrb w4, [x1], #1\n    sxtb x1, w4\n    ret\n",
            "    ldrsw x4, [x0, #4]!\n    mov w0, w4\n    ret\n",
            // A literal load, a doubleword load, another view or register.
            "    ldr w4, =0x12345678\n    sxtw x0, w4\n    ret\n",
            "    ldr x4, [x1]\n    sxtw x0, w4\n    ret\n",
            "    ldrsw x6, [x0]\n    mov x0, x6\n    ret\n",
            "    ldrb w4, [x1]\n    sxtb x0, w5\n    ret\n",
            "    ldrsb w4, [x1]\n    and w0, w4, #0x7f\n    ret\n",
            "    ldrb w4, [x1]\n    sxth x0, w4\n    ret\n",
            // Not the next line, or across a label.
            "    ldrb w4, [x1]\n    add x9, x9, #1\n    sxtb x0, w4\n    ret\n",
            "    ldrb w4, [x1]\n.L1:\n    sxtb x0, w4\n    ret\n",
        ] {
            let (changed, out) = fold(kept);
            assert!(!changed, "{kept} => {out:?}");
        }
    }

    /// End to end: `(signed char)p[i]` and `(short)p[i]` returned as `long`
    /// load signed.
    #[test]
    fn the_pipeline_loads_extended_values_signed() {
        let out = peephole_optimize(
            "f:\n.cfi_startproc\n    ldrb w4, [x0, w1, sxtw #0]\n    sxtb x0, w4\n    ret\n.cfi_endproc\n"
                .to_string(),
        );
        assert!(out.contains("ldrsb x0, [x0, w1, sxtw #0]"), "{out}");
        assert!(!out.contains("sxtb"), "{out}");
    }
}

#[cfg(test)]
mod sign_bit_tests {
    use super::*;

    fn fold(body: &str) -> (bool, Vec<String>) {
        let asm = format!("f:\n.cfi_startproc\n{body}.cfi_endproc\n");
        let mut lines: Vec<String> = asm.lines().map(str::to_owned).collect();
        let mut kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let n = lines.len();
        let changed = fold_sign_bit_tests(&mut lines, &mut kinds, n);
        let kept = lines
            .iter()
            .zip(&kinds)
            .filter(|(l, k)| {
                **k != LineKind::Nop && !l.trim().starts_with(".cfi") && !l.ends_with(':')
            })
            .map(|(l, _)| l.trim().to_string())
            .collect();
        (changed, kept)
    }

    /// Each reader with a one-instruction form, from W and X compares.
    #[test]
    fn a_sign_test_of_a_register_is_its_top_bit() {
        for (body, shift) in [
            ("cmp w0, #0\n    cset w0, lt", "lsr w0, w0, #31"),
            ("cmp w1, #0\n    cset x0, lt", "lsr w0, w1, #31"),
            ("cmp x1, #0\n    cset x0, lt", "lsr x0, x1, #63"),
            ("cmp x1, xzr\n    cset w0, mi", "lsr x0, x1, #63"),
            ("cmp w1, wzr\n    cset w0, mi", "lsr w0, w1, #31"),
            ("cmp w1, #0\n    csetm w0, lt", "asr w0, w1, #31"),
            ("cmp w1, #0\n    csetm x0, lt", "sbfx x0, x1, #31, #1"),
            ("cmp x1, #0\n    csetm x0, mi", "asr x0, x1, #63"),
            ("cmp w1, #0\n    cinc w0, w0, lt", "add w0, w0, w1, lsr #31"),
            ("cmp x1, #0\n    cinc x0, x2, mi", "add x0, x2, x1, lsr #63"),
            // `-(x < 0)`: a `cset` negated in place.
            (
                "cmp w0, #0\n    cset w0, lt\n    neg w0, w0",
                "asr w0, w0, #31",
            ),
            (
                "cmp w0, #0\n    cset x0, lt\n    neg x0, x0",
                "sbfx x0, x0, #31, #1",
            ),
            (
                "cmp x1, #0\n    cset x3, lt\n    neg x3, x3",
                "asr x3, x1, #63",
            ),
        ] {
            let (changed, out) = fold(&format!("    {body}\n    ret\n"));
            assert!(changed, "{body}");
            assert_eq!(out, [shift, "ret"], "{body}");
        }
        // Past a line that neither touches the flags nor writes the source.
        let (changed, out) = fold("    cmp w1, #0\n    mov w2, #5\n    cset w0, lt\n    ret\n");
        assert!(changed);
        assert_eq!(out, ["mov w2, #5", "lsr w0, w1, #31", "ret"]);
    }

    #[test]
    fn a_sign_test_keeps_what_needs_the_flags() {
        for kept in [
            // No one-instruction form, or not a sign condition.
            "    cmp w1, #0\n    cset w0, ge\n    ret\n",
            "    cmp w1, #0\n    cinc w0, w0, pl\n    ret\n",
            "    cmp w1, #0\n    cset w0, gt\n    ret\n",
            "    cmp w1, #1\n    cset w0, lt\n    ret\n",
            "    cmp w1, #0\n    csel w0, w2, w3, lt\n    ret\n",
            "    cmp w1, #0\n    b.lt .L1\n    ret\n.L1:\n    ret\n",
            // The source changes before the reader.
            "    cmp w1, #0\n    mov w1, #5\n    cset w0, lt\n    ret\n",
            // The flags are read again, on a path or after a branch.
            "    cmp w1, #0\n    cset w0, lt\n    cset w2, eq\n    add w0, w0, w2\n    ret\n",
            "    cmp w1, #0\n    cset w0, lt\n    b.eq .L1\n    ret\n.L1:\n    ret\n",
            // Views the shift cannot produce.
            "    cmp x1, #0\n    csetm w0, lt\n    ret\n",
            "    cmp w1, #0\n    cinc x0, x0, lt\n    ret\n",
            "    cmp x1, #0\n    cinc w0, w0, lt\n    ret\n",
            "    cmp w1, #0\n    cinc w0, wzr, lt\n    ret\n",
            "    cmp sp, #0\n    cset w0, lt\n    ret\n",
        ] {
            let (changed, out) = fold(kept);
            assert!(!changed, "{kept} => {out:?}");
        }
        // A negation elsewhere, or of an X compare into a W view, leaves the
        // `cset` to its own shift.
        for (body, out) in [
            (
                "    cmp w1, #0\n    cset w0, lt\n    neg w2, w0\n    ret\n",
                ["lsr w0, w1, #31", "neg w2, w0", "ret"],
            ),
            (
                "    cmp x1, #0\n    cset w0, lt\n    neg w0, w0\n    ret\n",
                ["lsr x0, x1, #63", "neg w0, w0", "ret"],
            ),
        ] {
            let (changed, kept) = fold(body);
            assert!(changed, "{body}");
            assert_eq!(kept, out, "{body}");
        }
        // A sign bit already shifted down and negated in place.
        for (body, out) in [
            (
                "    lsr w0, w1, #31\n    neg w0, w0\n    ret\n",
                "asr w0, w1, #31",
            ),
            (
                "    lsr w0, w0, #31\n    neg x0, x0\n    ret\n",
                "sbfx x0, x0, #31, #1",
            ),
            (
                "    lsr x2, x1, #63\n    neg x2, x2\n    ret\n",
                "asr x2, x1, #63",
            ),
            (
                "    ubfx x0, x0, #7, #1\n    neg w0, w0\n    ret\n",
                "sbfx w0, w0, #7, #1",
            ),
            (
                "    ubfx w2, w5, #15, #1\n    neg x2, x2\n    ret\n",
                "sbfx x2, x5, #15, #1",
            ),
            (
                "    ubfx x2, x5, #40, #1\n    neg x2, x2\n    ret\n",
                "sbfx x2, x5, #40, #1",
            ),
        ] {
            let (changed, kept) = fold(body);
            assert!(changed, "{body}");
            assert_eq!(kept, [out, "ret"], "{body}");
        }
        for kept in [
            "    cmp w1, #0\n    cset w0, ge\n    neg w0, w0\n    ret\n",
            // Not the sign bit, not in place, or a W negation of bit 63.
            "    lsr w0, w1, #30\n    neg w0, w0\n    ret\n",
            "    lsr w0, w1, #31\n    neg w2, w0\n    ret\n",
            "    lsr x0, x1, #63\n    neg w0, w0\n    ret\n",
            "    lsr w0, w1, #31\n    add w3, w3, #1\n    neg w0, w0\n    ret\n",
            // More than one bit, or bit 40 into a W view.
            "    ubfx w0, w1, #7, #2\n    neg w0, w0\n    ret\n",
            "    ubfx x0, x1, #40, #1\n    neg w0, w0\n    ret\n",
        ] {
            let (changed, out) = fold(kept);
            assert!(!changed, "{kept} => {out:?}");
        }
    }

    /// End to end, the emitter's `int f(signed char x) { return x < 0; }`:
    /// the redundant second extension becomes a copy that hides the first
    /// from Pass 3c until a round's end retires it, and Pass 3e must not
    /// take the compare meanwhile -- `ubfx` drops the extension too, where
    /// `lsr` would keep it.
    #[test]
    fn a_narrow_sign_test_stays_a_bit_extract() {
        let out = peephole_optimize(
            "f:\n.cfi_startproc\n    sxtb x5, w0\n    sxtb w1, w5\n    cmp w1, #0\n    cset x0, lt\n    mov x4, x0\n    ret\n.cfi_endproc\n"
                .to_string(),
        );
        let code: Vec<&str> = out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('.') && !l.ends_with(':'))
            .collect();
        assert_eq!(code, ["ubfx x0, x0, #7, #1", "ret"], "{out}");
    }

    /// End to end: `c + (x < 0)` is formed as `cinc` first and then becomes
    /// the shifted add.
    #[test]
    fn the_pipeline_counts_negatives_with_a_shift() {
        let out = peephole_optimize(
            "f:\n.cfi_startproc\n    cmp w1, #0\n    cset w2, lt\n    add w0, w0, w2\n    ret\n.cfi_endproc\n"
                .to_string(),
        );
        assert!(out.contains("add w0, w0, w1, lsr #31"), "{out}");
        assert!(!out.contains("cmp") && !out.contains("cinc"), "{out}");
    }

    #[test]
    fn sp_displacements_sign_writeback_cfg_and_poison() {
        let raw = concat!(
            "f:\n",
            ".cfi_startproc\n",
            "    stp x29, x30, [sp, #-32]!\n",
            "    cbz w0, .Lfast\n",
            "    sub sp, sp, #16\n",
            "    str x1, [sp, #0]\n",
            "    add sp, sp, #16\n",
            "    ldp x29, x30, [sp], #32\n",
            "    ret\n",
            ".Lfast:\n",
            "    str x2, [sp, #16]\n",
            "    ldp x29, x30, [sp], #32\n",
            "    ret\n",
            ".cfi_endproc\n",
            "g:\n",
            ".cfi_startproc\n",
            "    sub sp, sp, #16\n",
            "    mov sp, x29\n",
            "    str x0, [sp, #0]\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        let lines: Vec<String> = raw.lines().map(str::to_string).collect();
        let kinds: Vec<LineKind> = lines.iter().map(|l| classify_line(l)).collect();
        let disps = sp_displacements(&lines, &kinds, lines.len());

        let idx = |pat: &str| lines.iter().position(|l| l.contains(pat)).unwrap();
        // Pre-index stp moves sp by -32 before its access.
        assert_eq!(disps[idx("stp x29, x30")], Some(-32));
        // Inside sub sp, sp, #16 window, sp is -48.
        assert_eq!(disps[idx("str x1, [sp, #0]")], Some(-48));
        // Early epilogue post-index ldp reads at -32, then restores to 0 before ret,
        // without corrupting `.Lfast` which is branched to from `cbz` at -32!
        assert_eq!(disps[idx("ldp x29, x30")], Some(-32));
        assert_eq!(disps[idx("str x2, [sp, #16]")], Some(-32));
        // Second function uses unmodellable `mov sp, x29` -> whole function poisoned.
        assert_eq!(disps[idx("str x0, [sp, #0]")], None);
    }

    #[test]
    fn sp_passes_preserve_frame_slots_across_sp_adjustments() {
        // `psabi_byref_interop` regression: after `sub sp, sp, #32`, `str x0, [sp, #16]`
        // writes `entry - 16`; after `sub sp, sp, #16`, `str x1, [sp, #0]` writes `entry - 48`.
        // The previously inverted `sub` sign (`+32` and `+48`) mapped both to `+48` and
        // caused `eliminate_overwritten_stores` to drop `str x0, [sp, #16]`.
        let raw = concat!(
            "caller:\n",
            ".cfi_startproc\n",
            "    sub sp, sp, #32\n",
            "    str x0, [sp, #16]\n",
            "    sub sp, sp, #16\n",
            "    str x1, [sp, #0]\n",
            "    add sp, sp, #16\n",
            "    ldr x0, [sp, #16]\n",
            "    add sp, sp, #32\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        let out = peephole_optimize(raw.to_string());
        assert!(
            out.contains("str x0, [sp, #16]"),
            "dropped frame store:\n{out}"
        );
        assert!(
            out.contains("str x1, [sp, #0]"),
            "dropped arg store:\n{out}"
        );
    }

    #[test]
    fn sp_passes_respect_overlap_and_sp_writes() {
        // reuse_stack_loads_within_blocks must invalidate overlapping store (w at +20 inside x at +16)
        // and must invalidate cached loads across `sub sp, sp, #16`.
        let mut lines1: Vec<String> = concat!(
            "f:\n",
            ".cfi_startproc\n",
            "    ldr x1, [sp, #16]\n",
            "    str w0, [sp, #20]\n",
            "    ldr x2, [sp, #16]\n",
            "    ret\n",
            ".cfi_endproc\n",
        )
        .lines()
        .map(str::to_string)
        .collect();
        let mut kinds1: Vec<LineKind> = lines1.iter().map(|l| classify_line(l)).collect();
        let n1 = lines1.len();
        assert!(!reuse_stack_loads_within_blocks(
            &mut lines1,
            &mut kinds1,
            n1
        ));

        let mut lines2: Vec<String> = concat!(
            "f:\n",
            ".cfi_startproc\n",
            "    ldr x1, [sp, #16]\n",
            "    sub sp, sp, #16\n",
            "    ldr x2, [sp, #16]\n",
            "    ret\n",
            ".cfi_endproc\n",
        )
        .lines()
        .map(str::to_string)
        .collect();
        let mut kinds2: Vec<LineKind> = lines2.iter().map(|l| classify_line(l)).collect();
        let n2 = lines2.len();
        assert!(!reuse_stack_loads_within_blocks(
            &mut lines2,
            &mut kinds2,
            n2
        ));
        assert!(!eliminate_repeated_slot_loads(&mut lines2, &mut kinds2, n2));

        // forward_fp_slot_loads must clear on `sub sp, sp, #16` and on atomic RMW.
        let mut lines3: Vec<String> = concat!(
            "f:\n",
            ".cfi_startproc\n",
            "    str d0, [sp, #16]\n",
            "    sub sp, sp, #16\n",
            "    ldr x1, [sp, #16]\n",
            "    ret\n",
            ".cfi_endproc\n",
        )
        .lines()
        .map(str::to_string)
        .collect();
        let mut kinds3: Vec<LineKind> = lines3.iter().map(|l| classify_line(l)).collect();
        let n3 = lines3.len();
        assert!(!forward_fp_slot_loads(&mut lines3, &mut kinds3, n3));

        let mut lines4: Vec<String> = concat!(
            "f:\n",
            ".cfi_startproc\n",
            "    str d0, [sp, #16]\n",
            "    ldadd x2, x3, [x4]\n",
            "    ldr x1, [sp, #16]\n",
            "    ret\n",
            ".cfi_endproc\n",
        )
        .lines()
        .map(str::to_string)
        .collect();
        let mut kinds4: Vec<LineKind> = lines4.iter().map(|l| classify_line(l)).collect();
        let n4 = lines4.len();
        assert!(!forward_fp_slot_loads(&mut lines4, &mut kinds4, n4));
        assert!(!eliminate_repeated_slot_loads(&mut lines4, &mut kinds4, n4));
    }
}
