//! Dead pure-write elimination and redundant-load reuse.
//!
//! Two block-level cleanups that need the deadness proofs from
//! [`super::relay_and_lea`] but are not tied to a particular instruction pair:
//!
//! * [`eliminate_dead_pure_writes`] deletes an instruction whose only effect is
//!   writing a register that is never read again. `dead_code::eliminate_dead_reg_moves`
//!   only recognises register-to-register `movq` inside an 8-instruction window;
//!   the address computations the newer folds leave behind (`leaq 0(,%rbx,4), %rdi`
//!   with the array access folded into a SIB operand) and widened copies
//!   (`movzbl`, `movslq`, `setCC`) survive it.
//! * [`reuse_redundant_loads`] rewrites a second load of the same memory operand
//!   into a register copy. The scan crosses forward conditional branches — the
//!   fall-through of a conditional jump is dominated by the branch — but stops
//!   at labels (join points), at anything that writes memory, and at any write
//!   to a register the address depends on.

use super::super::types::*;
use super::flag_peepholes::flags_dead_after;
use super::helpers::{HIGH_BYTE_NAMES, get_dest_reg, has_implicit_reg_usage, writes_family};
use super::liveness::{DeadWriteRefresh, FileLiveness};
use super::relay_and_lea::{
    RbpRoles, dead_single_write_lv, is_writable_family_gpr, plain_gp_operand, split_two_operands,
};
use crate::common::fx_hash::FxHashMap;

/// Instructions whose ONLY effect is the register they write: no flags, no
/// memory write, no implicit operand. `cmov` is included (it reads flags but
/// does not write them); `setCC` likewise.
const PURE_WRITE_PREFIXES: &[&str] = &[
    "movl ", "movq ", "movb ", "movw ", "movabsq ", "movzbl ", "movzbq ", "movzwl ", "movzwq ",
    "movsbl ", "movsbq ", "movswl ", "movswq ", "movslq ", "leal ", "leaq ", "cmov", "set",
];

/// `PURE_WRITE_PREFIXES` packed for branch-only probing (same list, same
/// order, so the first match is the same prefix `iter().find` returned).
const PURE_WRITE_PFX: &[crate::backend::peephole_common::Pfx] = &[
    crate::backend::peephole_common::Pfx::new("movl "),
    crate::backend::peephole_common::Pfx::new("movq "),
    crate::backend::peephole_common::Pfx::new("movb "),
    crate::backend::peephole_common::Pfx::new("movw "),
    crate::backend::peephole_common::Pfx::new("movabsq "),
    crate::backend::peephole_common::Pfx::new("movzbl "),
    crate::backend::peephole_common::Pfx::new("movzbq "),
    crate::backend::peephole_common::Pfx::new("movzwl "),
    crate::backend::peephole_common::Pfx::new("movzwq "),
    crate::backend::peephole_common::Pfx::new("movsbl "),
    crate::backend::peephole_common::Pfx::new("movsbq "),
    crate::backend::peephole_common::Pfx::new("movswl "),
    crate::backend::peephole_common::Pfx::new("movswq "),
    crate::backend::peephole_common::Pfx::new("movslq "),
    crate::backend::peephole_common::Pfx::new("leal "),
    crate::backend::peephole_common::Pfx::new("leaq "),
    crate::backend::peephole_common::Pfx::new("cmov"),
    crate::backend::peephole_common::Pfx::new("set"),
];

/// True when the operand text is a register (no memory reference).
fn is_register_operand(text: &str) -> bool {
    text.starts_with('%') && !text.contains('(')
}

/// True when `src` is a memory operand this pass may still delete: a plain
/// `%rsp`-relative slot, bare base, displacement within the SysV red zone or
/// above.  Stack memory at `%rsp - 128` and every address above it toward
/// the stack base is mapped by construction (the red zone below the stack
/// pointer, the frame and the callers' frames above it), so the load cannot
/// fault and its only effect is the register write being retired.  Anything
/// else — an indexed form, another base register, a lower displacement —
/// keeps the conservative "loads may fault" rule below.
fn nonfaulting_frame_source(src: &str) -> bool {
    let Some(disp_txt) = src.strip_suffix("(%rsp)") else {
        return false;
    };
    if disp_txt.contains('(') || disp_txt.contains('%') {
        return false;
    }
    if disp_txt.is_empty() {
        return true;
    }
    disp_txt.parse::<i64>().is_ok_and(|d| d >= -128)
}

/// True when `src` is safe to drop: a register, an immediate, or an address
/// computation (`lea` never dereferences). A memory SOURCE is deliberately not
/// accepted — deleting a load can remove a fault the program relied on
/// (volatile / MMIO / a trapping access the surrounding code expects).
fn droppable_source(op: &str, src: &str) -> bool {
    if op.starts_with("lea") {
        return true;
    }
    if op.starts_with("mov") && nonfaulting_frame_source(src) {
        return true;
    }
    is_register_operand(src) || src.starts_with('$')
}

// ── Dead flag-writing arithmetic ────────────────────────────────────────────

/// One-operand forms are accepted for exactly these base mnemonics.  Every
/// other entry needs the explicit `SRC, DST` shape: `imul %rcx` is the
/// implicit `%rdx:%rax` form (its "destination" is not `%rcx`), and
/// `mul`/`div`/`idiv` are absent from the whitelist entirely for the same
/// reason.
const ONE_OPERAND_PURE_ARITH: &[&str] = &["inc", "dec", "neg", "not"];

/// Base mnemonic of `t` (opcode with any `b`/`w`/`l`/`q` width suffix
/// removed), or `None` when the first token is not one of the whitelisted base
/// mnemonics.  The exact token is probed first so a name that merely ends in a
/// width letter (`popcnt`, `bt`) is never truncated.
fn pure_arith_base(t: &str) -> Option<&'static str> {
    use crate::backend::peephole_common::{Tok8, find_tok8};
    /// Base mnemonics of GP integer operations whose only effects are the
    /// destination register and (for all but `not`) the flags: no memory operand,
    /// no implicit register.  The width suffix is stripped before the lookup, so
    /// `shlq`/`shll`/`addw` all resolve here.
    ///
    /// This set is the exact complement of `PURE_WRITE_PREFIXES`: the pure-write
    /// pass cannot retire an instruction that writes flags, so a dead address
    /// computation left behind by a SIB fold survived forever and kept the write
    /// feeding it alive through the deadness proof.
    ///
    /// Measured with `scripts/callgrind_ab.py` (-O2, fast corpus, identical stdout
    /// on every program): bitops -100,000,000 Ir (-3.39%, five dead instructions
    /// per iteration), zstd_count -1.86%, linux_find_bit -0.14%, nothing slower.
    ///
    /// Coverage is bounded by `flags_dead_after`: its walk runs through labels
    /// (the fall-through path), follows forward branches whose condition reads
    /// none of the live flags, and ends with the flags dead at `ret` and at a
    /// codegen-marked sibling call.  A backward branch, or an edge beyond the
    /// walk's window or budget, answers "live", which only costs a deletion.
    /// At a sibling call the destination's own liveness still comes from the
    /// call's argument markers, so a staged argument register is never dead.
    ///
    /// Packed as [`Tok8`] constants for branch-only equality probing:
    /// `pure_arith_base` is the only prober (~1M calls per mixed TU), and
    /// the `&[&str]` form of this table ran up to 54 `memcmp`s per call.
    const TOKS: &[Tok8] = &[
        Tok8::new("shl"),
        Tok8::new("shr"),
        Tok8::new("sar"),
        Tok8::new("sal"),
        Tok8::new("rol"),
        Tok8::new("ror"),
        Tok8::new("shld"),
        Tok8::new("shrd"),
        Tok8::new("add"),
        Tok8::new("sub"),
        Tok8::new("and"),
        Tok8::new("or"),
        Tok8::new("xor"),
        Tok8::new("inc"),
        Tok8::new("dec"),
        Tok8::new("neg"),
        Tok8::new("not"),
        Tok8::new("imul"),
        Tok8::new("bt"),
        Tok8::new("bts"),
        Tok8::new("btr"),
        Tok8::new("btc"),
        Tok8::new("bsf"),
        Tok8::new("bsr"),
        Tok8::new("popcnt"),
        Tok8::new("lzcnt"),
        Tok8::new("tzcnt"),
    ];
    // First token by ASCII-whitespace byte scan: `t` is store-trimmed text,
    // so the token starts at byte 0 (`split_whitespace` only ever skipped
    // leading blanks that cannot be present here).
    let b = t.as_bytes();
    let end = b
        .iter()
        .position(|c| c.is_ascii_whitespace())
        .unwrap_or(b.len());
    let op = &t[..end];
    if op.is_empty() {
        return None;
    }
    if let Some(base) = find_tok8(op, TOKS) {
        return Some(base);
    }
    if !matches!(b[end - 1], b'b' | b'w' | b'l' | b'q') {
        return None;
    }
    find_tok8(&op[..op.len() - 1], TOKS)
}

/// Delete GP integer arithmetic whose destination register AND whose flags are
/// provably dead.
///
/// Soundness rests on four independent guards, each reusing a proof already
/// exercised by the neighbouring passes:
/// 1. no **memory operand** (`(` anywhere in the text): deleting a load removes
///    a fault the program may rely on, and a store is never a pure write;
/// 2. no **implicit register** (`has_implicit_reg_usage`), which is what keeps
///    the `%rdx:%rax` forms of `imul`/`mul` and every `div` out of reach;
/// 3. the destination family is **provably dead** (`provably_dead_lv`: exact
///    CFG liveness with the syntactic proof as fallback, the same predicate
///    `eliminate_dead_pure_writes` trusts);
/// 4. the **flags are dead after it** (`flags_dead_after`: no `setCC`, `cmov`,
///    `adc`/`sbb`, `pushf` or conditional branch reads them before the next
///    writer).
///
/// Retiring the arithmetic is what lets `eliminate_dead_pure_writes` collapse
/// the chain that fed it (both verified by `CCC_PEEPHOLE_TRACE`: this pass
/// removes the `shlq`, the next round removes the `movl`); the two run to a
/// joint fixpoint in `retire_dead_pure_writes`.  `CCC_NO_DEAD_FLAG_WRITES=1` disables this pass
/// alone for bisection; `CCC_PEEPHOLE_SKIP=dead_flag_writes` disables it with
/// the rest of the pipeline.
pub(super) fn eliminate_dead_flag_writes(store: &LineStore, infos: &mut [LineInfo]) -> bool {
    if std::env::var_os("CCC_NO_DEAD_FLAG_WRITES").is_some() {
        return false;
    }
    let len = store.len();
    let mut lv = FileLiveness::new(store, infos);
    let mut upkeep = DeadWriteRefresh::new();
    let mut rbp_roles = RbpRoles::default();
    let mut changed = false;
    let mut i = 0;
    while i < len {
        if infos[i].is_nop() || infos[i].is_barrier() || infos[i].pinned {
            i += 1;
            continue;
        }
        let t = infos[i].trimmed(store.get(i));
        let Some(base) = pure_arith_base(t) else {
            i += 1;
            continue;
        };
        // Guard 1: no memory operand anywhere on the line.
        if t.contains('(') {
            i += 1;
            continue;
        }
        // Guard 2: no implicit register (one-operand imul/mul, div, cdq, ...).
        if has_implicit_reg_usage(t) {
            i += 1;
            continue;
        }
        let rest = t[base.len()..]
            .trim_start_matches(|c: char| matches!(c, 'b' | 'w' | 'l' | 'q' | ' ' | '\t'));
        let (_src, dst) = match split_two_operands(rest) {
            Some((s, d)) => (s, d),
            None if ONE_OPERAND_PURE_ARITH.contains(&base) => ("", rest.trim_ascii()),
            None => {
                i += 1;
                continue;
            }
        };
        let Some(fam) = plain_gp_operand(dst) else {
            i += 1;
            continue;
        };
        // rbp is admitted only when whole-function evidence proves it is an
        // allocator-owned GPR, not the frame/CFA register.  Callee-save
        // push/pop pairs alone do not veto it.  Every other guard, especially
        // the independent flag-deadness proof below, is unchanged.
        let rbp_gpr = fam == REG_RBP && rbp_roles.is_gpr(&lv, store, infos, i);
        if !is_writable_family_gpr(fam, rbp_gpr) {
            i += 1;
            continue;
        }
        // Guard 3: the destination family dies here.
        upkeep.before_query(&mut lv, store, infos, i, fam);
        if !dead_single_write_lv(&lv, store, infos, i, fam) {
            i += 1;
            continue;
        }
        // Guard 4: the flags die here too.
        if !flags_dead_after(store, infos, i + 1) {
            i += 1;
            continue;
        }
        upkeep.delete(&mut lv, store, infos, i);
        rbp_roles.edited(&lv, store, infos, i);
        changed = true;
        i += 1;
    }
    changed
}

/// Delete instructions that only write a register nobody reads afterwards.
pub(super) fn eliminate_dead_pure_writes(store: &LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let mut lv = FileLiveness::new(store, infos);
    let mut upkeep = DeadWriteRefresh::new();
    let mut rbp_roles = RbpRoles::default();
    let mut changed = false;
    let mut i = 0;
    while i < len {
        if infos[i].is_nop() || infos[i].pinned {
            i += 1;
            continue;
        }
        let t = infos[i].trimmed(store.get(i));
        let Some(op) = crate::backend::peephole_common::find_pfx(t, PURE_WRITE_PFX) else {
            i += 1;
            continue;
        };
        // `setCC %al` has a single operand; everything else is `SRC, DST`.
        let (src, dst) = match split_two_operands(&t[op.len()..]) {
            Some((s, d)) => (s, d),
            None if op.starts_with("set") => ("", t[op.len()..].trim_ascii()),
            None => {
                i += 1;
                continue;
            }
        };
        if !is_register_operand(dst) || (!src.is_empty() && !droppable_source(op, src)) {
            i += 1;
            continue;
        }
        let Some(fam) = plain_gp_operand(dst) else {
            i += 1;
            continue;
        };
        // Do not make an allocator decision part of the cleanup's power: rbp
        // is a normal destination only under the same function-wide role proof
        // used by the relay/flag passes.  The value and any source memory still
        // have to pass their independent guards above and below.
        let rbp_gpr = fam == REG_RBP && rbp_roles.is_gpr(&lv, store, infos, i);
        if !is_writable_family_gpr(fam, rbp_gpr) {
            i += 1;
            continue;
        }
        // A self-move is handled elsewhere; a write that also READS the family
        // (`leaq 1(%rax), %rax`) is not dead just because the family dies —
        // it is dead exactly when the family dies, which the proof covers, but
        // the proof scans from the NEXT line, so the self-read is already past.
        upkeep.before_query(&mut lv, store, infos, i, fam);
        if dead_single_write_lv(&lv, store, infos, i, fam) {
            upkeep.delete(&mut lv, store, infos, i);
            rbp_roles.edited(&lv, store, infos, i);
            changed = true;
        }
        i += 1;
    }
    changed
}

/// The assembler symbol alphabet the reference tokenizer splits on.
fn is_symbol_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '$'
}

/// True when `label_idx` (a label line) has no incoming branch: the only way
/// to reach it is to fall through the preceding instruction. Such a label
/// starts a block dominated by its predecessor, so a value cached before it is
/// still valid after it.
///
/// One-shot form (a whole-file scan per call); a pass that asks for many
/// labels builds a [`LabelRefs`] once instead.
#[cfg(test)]
pub(super) fn label_is_fallthrough_only(
    store: &LineStore,
    infos: &[LineInfo],
    label_idx: usize,
) -> bool {
    LabelRefs::build(store, infos).is_fallthrough_only(store, infos, label_idx)
}

/// Which defined labels are named by some line other than their definition.
///
/// A label has a non-fallthrough predecessor when ANY other line names it.
/// Direct `jmp`/`jcc` are the common case, but switch lowering reaches case
/// blocks through an indirect `jmpq *%rdx` whose targets are spelled only in
/// jump-table data (`.long .LBB4 - .Ljt_0`, `.quad .LBBn`): scanning jump
/// mnemonics alone would mislabel every jump-table target as fallthrough-only
/// and let folds/cascades cross into a block entered with different register
/// state. Lines are tokenised on the assembler symbol alphabet so `.L1`
/// cannot match `.L10`; over-matching only ever fails closed.
///
/// Built once per pass invocation: the per-label whole-file scan it replaces
/// ran for every label a forward scan crossed, which made
/// `reuse_redundant_loads` cubic on long compare-and-branch chains
/// (gcc.c-torture/compile 20001226-1).
///
/// Staleness contract: the index reflects the lines at `build` time. A pass
/// that only deletes or rewrites lines without ADDING label references (both
/// current users) can only make a count too high, which answers "targeted"
/// -- the conservative direction.
pub(super) struct LabelRefs {
    /// Defined label name -> number of non-nop lines whose token stream
    /// contains it (the definition line included).
    lines_naming: FxHashMap<String, usize>,
}

#[cfg(test)]
thread_local! {
    pub(super) static LABEL_REF_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl LabelRefs {
    pub(super) fn build(store: &LineStore, infos: &[LineInfo]) -> Self {
        #[cfg(test)]
        LABEL_REF_BUILDS.with(|count| count.set(count.get() + 1));
        let mut lines_naming: FxHashMap<String, usize> = FxHashMap::default();
        for n in 0..store.len() {
            if infos[n].is_nop() || infos[n].kind != LineKind::Label {
                continue;
            }
            if let Some(name) = infos[n].trimmed(store.get(n)).strip_suffix(':') {
                lines_naming.insert(name.trim_ascii().to_string(), 0);
            }
        }
        let mut refs = Self { lines_naming };
        let mut seen = Vec::new();
        for n in 0..store.len() {
            if !infos[n].is_nop() {
                Self::adjust_counts(
                    &mut refs.lines_naming,
                    infos[n].trimmed(store.get(n)),
                    true,
                    &mut seen,
                );
            }
        }
        refs
    }

    /// Count a symbol at most once per line, exactly as in the full scan.
    fn adjust_line(&mut self, text: &str, add: bool) {
        Self::adjust_counts(&mut self.lines_naming, text, add, &mut Vec::new());
    }

    fn adjust_counts<'a>(
        counts: &mut FxHashMap<String, usize>,
        text: &'a str,
        add: bool,
        seen: &mut Vec<&'a str>,
    ) {
        seen.clear();
        for token in text.split(|c: char| !is_symbol_char(c)) {
            if token.is_empty() || seen.contains(&token) {
                continue;
            }
            if let Some(count) = counts.get_mut(token) {
                if add {
                    *count += 1;
                } else {
                    *count -= 1;
                }
                seen.push(token);
            }
        }
    }

    /// True only for a defined, unreferenced symbol.
    pub(super) fn is_fallthrough_only(
        &self,
        store: &LineStore,
        infos: &[LineInfo],
        label_idx: usize,
    ) -> bool {
        let t = infos[label_idx].trimmed(store.get(label_idx));
        let Some(name) = t.strip_suffix(':').map(str::trim_ascii) else {
            return false;
        };
        // A name outside the symbol alphabet (a quoted symbol) can never be
        // matched as a token, so references to it are invisible: refuse.
        if name.is_empty() || !name.chars().all(is_symbol_char) {
            return false;
        }
        // The definition line itself names the label exactly once.
        let own = usize::from(!infos[label_idx].is_nop());
        self.lines_naming
            .get(name)
            .is_some_and(|&count| count <= own)
    }
}

/// Exact, lazily built reference counts for a pass that edits existing lines.
/// Unlike a conservative snapshot, this observes a removed last reference in
/// the same invocation. Retargeting a branch transfers its reference without
/// rescanning the file. Label definitions must not be added, renamed or moved.
#[derive(Default)]
pub(super) struct LazyLabelRefs {
    refs: Option<LabelRefs>,
}

impl LazyLabelRefs {
    pub(super) fn is_fallthrough_only(
        &mut self,
        store: &LineStore,
        infos: &[LineInfo],
        idx: usize,
    ) -> bool {
        self.refs
            .get_or_insert_with(|| LabelRefs::build(store, infos))
            .is_fallthrough_only(store, infos, idx)
    }

    pub(super) fn mark_nop(&mut self, store: &LineStore, info: &mut LineInfo, idx: usize) {
        if !info.pinned
            && !info.is_nop()
            && let Some(refs) = &mut self.refs
        {
            refs.adjust_line(info.trimmed(store.get(idx)), false);
        }
        mark_nop(info);
    }

    pub(super) fn replace_line(
        &mut self,
        store: &mut LineStore,
        info: &mut LineInfo,
        idx: usize,
        text: String,
    ) {
        if !info.is_nop()
            && let Some(refs) = &mut self.refs
        {
            refs.adjust_line(info.trimmed(store.get(idx)), false);
        }
        replace_line(store, info, idx, text);
        if let Some(refs) = &mut self.refs {
            refs.adjust_line(info.trimmed(store.get(idx)), true);
        }
    }
}

/// Memory operand of a simple load `mov* MEM, %reg`, plus the register families
/// the address reads.
fn load_operand(t: &str) -> Option<(&'static str, &str, &str, Vec<RegId>)> {
    const LOADS: &[crate::backend::peephole_common::Pfx] = &[
        crate::backend::peephole_common::Pfx::new("movl "),
        crate::backend::peephole_common::Pfx::new("movq "),
        crate::backend::peephole_common::Pfx::new("movb "),
        crate::backend::peephole_common::Pfx::new("movw "),
        crate::backend::peephole_common::Pfx::new("movzbl "),
        crate::backend::peephole_common::Pfx::new("movzbq "),
        crate::backend::peephole_common::Pfx::new("movzwl "),
        crate::backend::peephole_common::Pfx::new("movzwq "),
        crate::backend::peephole_common::Pfx::new("movsbl "),
        crate::backend::peephole_common::Pfx::new("movsbq "),
        crate::backend::peephole_common::Pfx::new("movswl "),
        crate::backend::peephole_common::Pfx::new("movswq "),
        crate::backend::peephole_common::Pfx::new("movslq "),
    ];
    let op = crate::backend::peephole_common::find_pfx(t, LOADS)?;
    let (src, dst) = split_two_operands(&t[op.len()..])?;
    if !src.contains('(') || !is_register_operand(dst) {
        return None;
    }
    // Only plain `DISP(%base[,%index[,scale]])` operands; no rip-relative
    // (a symbol may be written through another alias) and no segment override.
    if src.contains("%rip") || src.contains(':') {
        return None;
    }
    let open = src.find('(')?;
    let close = src.rfind(')')?;
    if close + 1 != src.len() {
        return None;
    }
    let mut fams = Vec::new();
    for f in src[open + 1..close].split(',') {
        let f = f.trim_ascii();
        if f.is_empty() || matches!(f, "1" | "2" | "4" | "8") {
            continue;
        }
        let fam = register_family_fast(f);
        if fam == REG_NONE || fam > REG_GP_MAX {
            return None;
        }
        fams.push(fam);
    }
    Some((op, src, dst, fams))
}

/// Replace a repeated load of the same address with a register copy.
pub(super) fn reuse_redundant_loads(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    // Bisect switches for the two precisions added here, read once per
    // invocation. Both default ON; each can be disabled independently so a
    // miscompile can be attributed to exactly one of them.
    let policy = ReusePolicy {
        same_dst_reload: std::env::var("CCC_NO_SAME_DST_RELOAD").is_err(),
        frame_slot_aliasing: std::env::var("CCC_NO_FRAME_SLOT_ALIASING").is_err(),
    };
    reuse_redundant_loads_with(store, infos, policy)
}

/// The two precisions this pass can apply, as explicit policy so both arms are
/// unit-testable without mutating the process environment (env mutation in
/// tests is racy: every test in the binary shares one environment).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct ReusePolicy {
    /// Delete a reload of the same operand into the same destination.
    pub(super) same_dst_reload: bool,
    /// Let a store to a different, non-overlapping frame slot survive the scan.
    pub(super) frame_slot_aliasing: bool,
}

impl ReusePolicy {
    /// Both precisions on: the shipping configuration.
    pub(super) const fn full() -> Self {
        Self {
            same_dst_reload: true,
            frame_slot_aliasing: true,
        }
    }
    /// Both off: the historical behaviour, kept testable as a baseline.
    pub(super) const fn legacy() -> Self {
        Self {
            same_dst_reload: false,
            frame_slot_aliasing: false,
        }
    }
}

fn reuse_redundant_loads_with(
    store: &mut LineStore,
    infos: &mut [LineInfo],
    policy: ReusePolicy,
) -> bool {
    let redundant_same_dst_reload = policy.same_dst_reload;
    let frame_slot_aliasing = policy.frame_slot_aliasing;
    let len = store.len();
    // Built once: this pass rewrites loads into copies and deletes reloads,
    // never adding a label reference (the `LabelRefs` staleness contract).
    let label_refs = LabelRefs::build(store, infos);
    let mut changed = false;
    let mut i = 0;
    while i < len {
        if infos[i].is_nop() || infos[i].pinned {
            i += 1;
            continue;
        }
        // MB-20: reject on borrowed text; only candidates need an owned line.
        let first = infos[i].trimmed(store.get(i));
        if load_operand(first).is_none() {
            i += 1;
            continue;
        }
        let first = first.to_string();
        let Some((op, mem, dst, addr_fams)) = load_operand(&first) else {
            i += 1;
            continue;
        };
        let Some(dst_fam) = plain_gp_operand(dst) else {
            i += 1;
            continue;
        };
        let mut addr_mask = 0u16;
        for f in &addr_fams {
            addr_mask |= 1u16 << f;
        }
        // A load whose destination is one of its OWN address registers
        // destroys its address operand: `movq (%r15), %r15` leaves %r15
        // holding the loaded value, not the address. A later load with the
        // same textual memory operand therefore reads a DIFFERENT location
        // (the value loaded here), so this load can never be a reuse source
        // for it. The per-line `addr_mask` invalidation below cannot catch
        // this: it only inspects lines AFTER the load, and the clobber is
        // the load itself.
        //
        // Found by scripts/gen_gep_chain_stress.py (seed 12, -O2): a hash
        // bucket walk emitted
        //     leaq 8(%r11), %r15     # &b->chain
        //     movq (%r15), %r15      # chain   <- dst == addr
        //     movq (%r15), %r12      # chain[0]
        // and the third instruction was rewritten to `movq %r15, %r12`,
        // returning the `char **` instead of the string it points at.
        if addr_fams.contains(&dst_fam) {
            i += 1;
            continue;
        }
        let dst_mask = 1u16 << dst_fam;
        let mem_owned = mem.to_string();
        let dst_owned = dst.to_string();
        // Frame-slot precision for the aliasing test below (see
        // `store_cannot_alias_slot`). `None` for anything that is not a plain
        // `D(%rsp)` / `D(%rbp)` operand, which restores the historical
        // "every store invalidates" behaviour verbatim.
        let cached_slot = if frame_slot_aliasing {
            parse_frame_slot(&mem_owned, mnemonic_mem_width(op))
        } else {
            None
        };

        let mut j = i + 1;
        while j < len {
            if infos[j].is_nop() {
                j += 1;
                continue;
            }
            let t = infos[j].trimmed(store.get(j));
            // i686: `classify_line` only recognizes 64-bit `pushq`/`popq`,
            // so 32-bit pushes classify as `Other` and their implicit
            // `%esp` motion is invisible both here and in `writes_family`
            // (no effects-table row either). Break textually when the
            // cached slot is `%esp`-relative; `%ebp`-relative scans may
            // continue across pushes (ebp is stable). Scoped to this pass
            // on purpose: classifying 32-bit pushes pipeline-wide would
            // hand `pushl` to push/pop consumers that may assume 8-byte
            // frames.
            {
                let mnemonic = t.split_whitespace().next().unwrap_or("");
                if addr_fams.contains(&4)
                    && matches!(
                        mnemonic,
                        "pushl"
                            | "pushw"
                            | "push"
                            | "popl"
                            | "popw"
                            | "pop"
                            | "pushfl"
                            | "pushfw"
                            | "popfl"
                            | "popfw"
                    )
                {
                    break;
                }
            }
            match infos[j].kind {
                // A label is normally a join point: another predecessor may
                // have stored to this address. A label nobody branches to is
                // reached only by falling through, so the cached value holds.
                LineKind::Label => {
                    if !label_refs.is_fallthrough_only(store, infos, j) {
                        break;
                    }
                    j += 1;
                    continue;
                }
                LineKind::Call | LineKind::Ret | LineKind::JmpIndirect => break,
                // An unconditional jump ends the straight-line region; the
                // fall-through of a CONDITIONAL jump is dominated by it, so the
                // scan may continue there.
                LineKind::Jmp => break,
                LineKind::Push { .. } | LineKind::Pop { .. } => break,
                _ => {}
            }
            if infos[j].pinned || has_implicit_reg_usage(t) {
                break;
            }
            // Any write to memory invalidates the cached value: without alias
            // analysis every store is assumed to hit this address. The one
            // exception is a store to a DIFFERENT, non-overlapping frame slot,
            // which is not an aliasing claim but a fact about the static frame
            // layout (see `store_cannot_alias_slot`).
            if line_writes_memory(t) && !store_cannot_alias_slot(cached_slot, t) {
                break;
            }
            // A write to an address register invalidates the operand. The
            // mentions gate keeps the common case O(1); `writes_family`
            // supplies the exact answer for the lines it admits — including
            // implicit writes such as `cqto` overwriting an %rdx address.
            if infos[j].reg_refs & addr_mask != 0
                && addr_fams.iter().any(|&f| writes_family(&infos[j], t, f))
            {
                break;
            }
            // A reload of the SAME operand into the SAME destination is wholly
            // redundant: the address registers are unchanged, no aliasing store
            // intervened, and it writes the destination the value it already
            // holds. Delete it rather than rewriting it. This must be tested
            // BEFORE the destination-write break below, because that break is
            // exactly what otherwise ends the scan on this line -- which is why
            // same-register reloads survived here while different-register ones
            // were already being folded into copies.
            if redundant_same_dst_reload {
                if let Some((op2, mem2, dst2, _)) = load_operand(t) {
                    if op2 == op && mem2 == mem_owned && dst2 == dst_owned {
                        // Keep a reload that the stack-load→ALU memory-operand
                        // fold is about to consume (`movq slot,%rcx; addq
                        // %rcx,%rax` → `addq slot,%rax`). Deleting it here
                        // makes a later consumer read the surviving earlier
                        // load instead, and the fold's register-deadness
                        // proof fails for the EARLIER load, so every member
                        // of a reload chain stays materialized (one extra
                        // instruction per chain). Preserving the redundant
                        // copy costs nothing: the fold deletes it in the
                        // very next phase. See load_would_memfold.
                        if super::memory_fold::load_would_memfold(store, infos, j) {
                            j += 1;
                            continue;
                        }
                        mark_nop(&mut infos[j]);
                        changed = true;
                        j += 1;
                        continue;
                    }
                }
            }
            // The first load's destination must still hold the value.
            if infos[j].reg_refs & dst_mask != 0 && writes_family(&infos[j], t, dst_fam) {
                break;
            }
            if let Some((op2, mem2, dst2, _)) = load_operand(t) {
                if op2 == op && mem2 == mem_owned && dst2 != dst_owned {
                    let dst2_fam = register_family_fast(dst2);
                    if dst2_fam == REG_NONE || dst2_fam > REG_GP_MAX {
                        j += 1;
                        continue;
                    }
                    // Pick the copy width by the load's WIDTH CLASS so the
                    // substitution preserves every observable bit of the
                    // second load's result.
                    //
                    // * `movq MEM, %rX` writes the full 64-bit family. Use
                    //   `movq` to copy all 64 bits.
                    // * Sign-extending-to-64-bit loads (`movsbq`/`movswq`/
                    //   `movslq`) write the full 64-bit family with sign-
                    //   extension. The first load's destination ALREADY
                    //   holds the sign-extended 64-bit value, so a `movq`
                    //   faithfully reproduces it. A `movl` here would zero-
                    //   extend the upper 32 bits and DESTROY the sign
                    //   extension — that was the v6 miscompile.
                    // * 32-bit-class loads (`movl`, `movzbl`, `movzwl`,
                    //   `movsbl`, `movswl`, and the zero-extending-to-64-bit
                    //   `movzbq`/`movzwq` whose result is the zero-extended
                    //   value) all IMPLICITLY zero-extend the upper 32 bits
                    //   of the family. A `movl` copy reproduces that exactly.
                    // * `movb`/`movw` PRESERVE the upper bits of the family
                    //   rather than zero/sign-extending them. A `movl`/`movq`
                    //   copy would clobber those bits, which the second load
                    //   would have kept. REFUSE the substitution.
                    let Some((mov, src_name, dst_name)) = (|| {
                        let wide64 = REG_NAMES[0][dst_fam as usize];
                        let wide64_dst = REG_NAMES[0][dst2_fam as usize];
                        let n32_src = REG_NAMES[1][dst_fam as usize];
                        let n32_dst = REG_NAMES[1][dst2_fam as usize];
                        if op.starts_with("movq")
                            || op.starts_with("movsbq")
                            || op.starts_with("movswq")
                            || op.starts_with("movslq")
                        {
                            Some(("movq", wide64, wide64_dst))
                        } else if op.starts_with("movl")
                            || op.starts_with("movzbl")
                            || op.starts_with("movzwl")
                            || op.starts_with("movzbq")
                            || op.starts_with("movzwq")
                            || op.starts_with("movsbl")
                            || op.starts_with("movswl")
                        {
                            Some(("movl", n32_src, n32_dst))
                        } else {
                            None // movb/movw: refuse, see comment above
                        }
                    })() else {
                        j += 1;
                        continue;
                    };
                    let new_line = format!("    {} {}, {}", mov, src_name, dst_name);
                    replace_line(store, &mut infos[j], j, new_line);
                    changed = true;
                }
            }
            j += 1;
        }
        i += 1;
    }
    changed
}

/// A plain frame-relative operand `D(%rsp)` / `D(%rbp)` and the byte range it
/// accesses. Indexed forms (`D(%rsp,%rax,4)`) and rip-relative forms are
/// rejected: their effective address is not a fixed range, so nothing can be
/// proven disjoint from them.
#[derive(Clone, Copy)]
pub(super) struct FrameSlot {
    /// Register family of the base (`%rsp` = 4, `%rbp` = 5).
    base: RegId,
    disp: i64,
    width: i64,
}

pub(super) fn parse_frame_slot(mem: &str, width: i64) -> Option<FrameSlot> {
    let open = mem.find('(')?;
    if !mem.ends_with(')') {
        return None;
    }
    let inside = &mem[open + 1..mem.len() - 1];
    // Reject SIB (base,index[,scale]) and anything that is not exactly the
    // stack pointer or the frame pointer.
    if inside.contains(',') {
        return None;
    }
    // Reject a segment override (`%fs:360(%rsp)`) EXPLICITLY. It happens to be
    // rejected anyway, because the displacement text then parses as "%fs:360"
    // and `parse::<i64>` fails - but soundness should not rest on a parse
    // failure in a different field. A segmented stack access is a different
    // address space as far as this proof is concerned.
    if mem.contains(':') {
        return None;
    }
    // i686: `%esp`/`%ebp` are the same families 4/5 in `scan_register_refs`
    // (types.rs, the `b'e'` arm), so the "base register cannot move inside
    // the scan" barrier transfers verbatim: `subl $N, %esp` writes family 4
    // and ends the scan exactly like `subq $N, %rsp`. Push/pop/call/ret/Jmp
    // breaks are arch-independent `LineKind`s. The proof never uses the
    // x86-64 red zone (disjoint displacements under a fixed base are disjoint
    // bytes with or without one), so i686's lack of it is irrelevant; and
    // call-arg staging windows always adjust `%esp` first, which breaks the
    // scan before any staged store can be misjudged. Validated by executing
    // every differing TU natively (32-bit ELF runs on the x86-64 host).
    let base = match inside {
        "%rsp" | "%esp" => 4,
        "%rbp" | "%ebp" => 5,
        _ => return None,
    };
    let disp_txt = mem[..open].trim_ascii();
    let disp = if disp_txt.is_empty() {
        0
    } else {
        disp_txt.parse::<i64>().ok()?
    };
    Some(FrameSlot { base, disp, width })
}

/// Bytes an instruction touches in memory.
///
/// Two independent estimates, combined with `max` so the answer is never an
/// underestimate — an underestimate here is a miscompile, because it can make
/// two overlapping accesses look disjoint:
///
/// 1. The FIRST width suffix letter of the mnemonic, which in AT&T names the
///    memory operand's width for both plain (`movl`, `addq`, `incl`) and
///    extending (`movzbl`, `movslq`) forms. Unrecognized mnemonics (string ops,
///    x87 `fstpt`, no suffix) get 16, the widest scalar access.
/// 2. The width of any vector register mentioned on the line. This is the half
///    the suffix cannot supply: `vmovdqu %ymm0, 24(%rsp)` has a `d` in the
///    suffix position, so rule 1 charges it 16 bytes while it really writes 32.
///    Charging only 16 would report a cached load at slot 48 as disjoint from
///    it. `%zmm` (AVX-512) writes 64.
///
/// The register scan is deliberately textual and over-broad: a `%xmm` appearing
/// anywhere on the line forces at least 16 bytes even if it is only a source.
/// Over-estimating merely loses an optimization.
fn mnemonic_mem_width(t: &str) -> i64 {
    let start = if t.starts_with("lock ") { 5 } else { 0 };
    let suffix = match t.as_bytes().get(start + 3) {
        Some(b'b') => 1,
        Some(b'w') => 2,
        Some(b'l') => 4,
        Some(b'q') => 8,
        _ => 16,
    };
    let vector = if t.contains("%zmm") {
        64
    } else if t.contains("%ymm") {
        32
    } else if t.contains("%xmm") {
        16
    } else {
        0
    };
    suffix.max(vector)
}

/// The memory operand a store writes to, or `None`. Mirrors
/// [`line_writes_memory`]'s destination-finding rules (which must use
/// [`last_top_level_comma`], not `rfind`, because an AT&T memory operand
/// carries its own commas) but returns the operand instead of a bool.
fn store_destination(t: &str) -> Option<&str> {
    if t.starts_with("lea") {
        return None;
    }
    if let Some(comma) = last_top_level_comma(t.as_bytes()) {
        let dst = t[comma + 1..].trim_ascii();
        return if dst.contains('(') { Some(dst) } else { None };
    }
    // Single-operand read-modify-write form: `incl 24(%rsp)`, `negq (%rax)`.
    let sp = t.find(' ')?;
    let only = t[sp + 1..].trim_ascii();
    if !t.starts_with('j') && only.contains('(') {
        Some(only)
    } else {
        None
    }
}

/// True when a store on this line provably cannot touch the byte range of
/// `cached`, so it must not invalidate a load cached from that frame slot.
///
/// This is the precision [`reuse_redundant_loads`] lacked: it broke the scan on
/// *every* memory write, on the (sound but blunt) principle that without alias
/// analysis any store may hit the cached address. For a FRAME-SLOT operand that
/// principle gives away too much, because the frame layout is static and known:
/// two distinct, non-overlapping `D(%rsp)` ranges are different bytes, full
/// stop. Spill-heavy code interleaves slot accesses constantly, so this is what
/// lets a cached reload survive the neighbouring spills around it.
///
/// Everything not provably disjoint stays conservative:
///
/// * a store through a register (`movl %eax, (%r8)`) has no parseable frame
///   destination and returns false — no points-to claim is attempted;
/// * a store to a different base (`(%rbp)` vs the cached `(%rsp)`) returns
///   false, since the two bases are not provably a fixed distance apart here;
/// * an indexed or rip-relative destination returns false;
/// * an unrecognized mnemonic returns `None` from the width query (its
///   footprint cannot be bounded from the mnemonic alone), so the store
///   is treated as clashing with everything.
///
/// The base register itself cannot move inside the scan: `%rsp`/`%rbp` are
/// members of the cached load's `addr_fams`, and a write to any address family
/// already ends the scan above. So the displacements compared here are stable.
/// Exact upper bound on the bytes a STORE writes, or `None` when the write
/// footprint cannot be bounded from the mnemonic alone.
///
/// The disjointness proof in [`store_cannot_alias_slot`] must NEVER use an
/// under-estimate: a store charged 16 bytes that really writes 512 makes a
/// live cached load look disjoint and deletes it (miscompile). The
/// over-broad fallback in [`mnemonic_mem_width`] (16 for anything unknown)
/// is fine on the READ/cached side — it only loses optimization — but on
/// the store side it meets a whitelist:
///
/// * ordinary GP/extending/RMW mnemonics with a `b/w/l/q` suffix write
///   exactly 1/2/4/8 bytes, apart from the handful whose suffix lies about
///   their footprint (`fbstpb` stores 18 bytes of packed decimal,
///   `cmpxchg8b` writes 8);
/// * vector stores take the widest vector register named on the line
///   (over-broad is sound because it only enlarges the store's range);
/// * special bounded multi-byte stores are listed explicitly
///   (`cmpxchg8b` 8, `cmpxchg16b`/`movdir64b`/`enqcmd(s)` 16/64/64);
/// * state-save and environment instructions write large or
///   implementation-variable areas and always return `None`
///   (`fxsave[64]` 512, `xsave[c|opt|s][64]` up to 4 KiB+, `fnsave` 108,
///   `fstenv` 28/32, `stmxcsr`/`sgdt`/`sidt`/`sldt`/`smsw` unrecognized
///   suffix anyway, `enter`'s stacked frame).
fn bounded_store_mem_width(t: &str) -> Option<i64> {
    let mut s = t.trim_ascii();
    if let Some(rest) = s.strip_prefix("lock ") {
        s = rest;
    }
    if let Some(rest) = s.strip_prefix('v') {
        // VEX: vector width dominates; strip the v so the suffix checks
        // below see the base op (vmovntdq etc. are always vector stores).
        let vw = if rest.contains("%zmm") {
            64
        } else if rest.contains("%ymm") {
            32
        } else if rest.contains("%xmm") {
            16
        } else {
            // VEX op with no vector reg (e.g. vpinsrw always names xmm) —
            // cannot decide cheaply; fail closed.
            return None;
        };
        // State/string-ish VEX forms with oversized footprints are not
        // known to exist as frame stores; keep the vector bound.
        return Some(vw);
    }
    // Special bounded multi-byte stores (whole-token mnemonic match).
    let mnem = s.split_whitespace().next().unwrap_or("");
    let specials: &[(&str, i64)] = &[
        ("cmpxchg8b", 8),
        ("cmpxchg16b", 16),
        ("movdir64b", 64),
        ("enqcmd", 64),
        ("enqcmds", 64),
        // x87 memory stores — their last letter does NOT follow the GP
        // suffix convention: fstpl is an 8-byte double (not 4), fistpll an
        // 8-byte long-long and fstpt a 10-byte tbyte (charged 16, an
        // over-estimate is safe on the store side).
        ("fstps", 4),
        ("fsts", 4),
        ("fstpl", 8),
        ("fstl", 8),
        ("fstpt", 16),
        ("fistps", 2),
        ("fists", 2),
        ("fistpl", 4),
        ("fistl", 4),
        ("fistpll", 8),
        ("fisttps", 2),
        ("fisttpl", 4),
        ("fisttpll", 8),
        ("fstcw", 2),
        ("fnstcw", 2),
        ("fstsw", 2),
        ("fnstsw", 2),
    ];
    if let Some((_, w)) = specials.iter().find(|(m, _)| *m == mnem) {
        return Some(*w);
    }
    // Unbounded / implementation-variable state saves: never prove
    // disjointness through them. Prefix-matched so 32/64-bit spellings and
    // the `fn` non-waiting variants are all covered (`fxsave`/`fxsave64`,
    // `xsave[c|opt|s][64]`, `fnsave`, `fnstenv`, `fbstpb`=18 bytes …).
    const BULK_PREFIXES: &[&str] = &[
        "fxsave", "xsave", "fsave", "fnsave", "stenv", "fbstp", "sgdt", "sidt", "sldt", "smsw",
    ];
    if BULK_PREFIXES.iter().any(|p| mnem.starts_with(p)) {
        return None;
    }
    // A %xmm/%ymm/%zmm store without VEX prefix (movntdq, movdqa, maskmov…):
    // take the widest register, over-broad on purpose.
    if s.contains("%zmm") {
        return Some(64);
    }
    if s.contains("%ymm") {
        return Some(32);
    }
    if s.contains("%xmm") {
        return Some(16);
    }
    // MMX stores write 8 bytes; maskmovq writes through an indirect
    // destination and never parses as a plain frame slot anyway.
    if s.contains("%mm") && mnem.starts_with("mov") {
        return Some(8);
    }
    // Suffix-exact GP store / RMW.
    match mnem.bytes().last() {
        Some(b'b') | Some(b'w') | Some(b'l') | Some(b'q') => {
            Some(match mnem.bytes().last().unwrap() {
                b'b' => 1,
                b'w' => 2,
                b'l' => 4,
                _ => 8,
            })
        }
        // Anything else (fstps/fstpt, stmxcsr, sgdt, movnti, rep forms,
        // x87 pops, …): the written width is not the suffix width — fail
        // closed.
        _ => None,
    }
}

pub(super) fn store_cannot_alias_slot(cached: Option<FrameSlot>, t: &str) -> bool {
    let Some(slot) = cached else {
        return false;
    };
    let Some(dst) = store_destination(t) else {
        return false;
    };
    // The store side needs an EXACT upper bound; an unrecognizable store
    // footprint invalidates the cache instead of being guessed at.
    let Some(width) = bounded_store_mem_width(t) else {
        return false;
    };
    let Some(other) = parse_frame_slot(dst, width) else {
        return false;
    };
    if other.base != slot.base {
        return false;
    }
    other.disp + other.width <= slot.disp || slot.disp + slot.width <= other.disp
}

/// True when frame slot `slot` (byte range from [`parse_frame_slot`]) is
/// STABLE over `infos[lo..=hi]` and its base register cannot move there:
/// no instruction in the range may write an overlapping byte, and nothing
/// may write the base (`%rsp`/`%rbp`).
///
/// Shared by the loop-hoisting passes, whose hand-rolled writer scans each
/// missed a clobber family and miscompiled loop-carried struct copies:
/// `hoist_loop_invariant_gpr_load` only recognised `movq/movl/movb/movw`
/// stores, so a `movdqu %xmm0, 136(%rsp)` inside the loop clobbered the
/// hoisted `movq 136(%rsp), %r11` (torture execute/20030613-1.c at -O1);
/// `promote_loop_invariant_fp_load` only recognised `movsd` stores, so a
/// GPR or XMM store to the same slot broke the promoted `%xmm2` the same
/// way. Both now call this instead of pattern-matching stores by hand.
///
/// Rules, all fail-closed:
/// * any memory write ([`line_writes_memory`]: plain/XMM/RMW stores, string
///   ops, atomics, `xsave`, ...) that cannot prove itself disjoint from the
///   slot ([`store_cannot_alias_slot`]: same base, non-overlapping byte
///   range) clashes — including stores through non-frame pointers, indexed
///   and rip-relative destinations, and unrecognized mnemonics;
/// * any write to the base ([`writes_family`]: `sub`/`add`/`mov`/`leave`,
///   loads into the base, `setCC %spl/%bpl`) clashes — base motion
///   re-points every base-relative address between the hoist point and the
///   load. Push/pop move `%rsp` implicitly (invisible to `writes_family`,
///   which sees only the classified destination plus the tabled implicits)
///   and are refused explicitly for `%rsp`-addressed slots;
/// * an unparseable slot (`None`) clashes against every memory write;
/// * opaque lines (inline asm — [`writes_family`] answers "may write" for
///   them, so the base-motion check below clashes) and
///   unknown-destination instructions (`Other { REG_NONE }`: the
///   implicit-operand table is exact-only, so a MAY model must fall back
///   explicitly) clash;
/// * a call clashes for a red-zone (`disp < 0`) `%rsp` slot — the callee
///   owns those bytes. Ordinary frame slots survive calls (the callee
///   cannot address the caller's frame except through an escaped pointer,
///   which is the CALLER's problem: both current callers exclude calls
///   from the range, GPR directly and FP via its `%xmm2` reservation).
///
/// Control flow needs no check: the scan covers every line of the range,
/// hence every path through it.
pub(super) fn frame_slot_stable_in_range(
    store: &LineStore,
    infos: &[LineInfo],
    lo: usize,
    hi: usize,
    base: RegId,
    slot: Option<FrameSlot>,
) -> bool {
    for chk in lo..=hi {
        if infos[chk].is_nop() {
            continue;
        }
        let t = infos[chk].trimmed(store.get(chk));
        // Unknown-destination instruction: the implicit-operand table yields
        // `(0, 0)` for unknown mnemonics, so the MAY model falls back here.
        if matches!(infos[chk].kind, LineKind::Other { dest_reg } if dest_reg == REG_NONE) {
            return false;
        }
        // Push/pop move %rsp implicitly (invisible to `writes_family`).
        if base == REG_RSP
            && matches!(
                infos[chk].kind,
                LineKind::Push { .. } | LineKind::Pop { .. }
            )
        {
            return false;
        }
        if writes_family(&infos[chk], t, base) {
            return false;
        }
        // The callee owns the red zone; ordinary frame slots are call-safe
        // (escaped pointers are the caller's contract — see above).
        if base == REG_RSP
            && matches!(infos[chk].kind, LineKind::Call)
            && slot.map_or(true, |s| s.disp < 0)
        {
            return false;
        }
        if line_writes_memory(t) && !store_cannot_alias_slot(slot, t) {
            return false;
        }
    }
    true
}

/// Conservative "this instruction writes memory" test: any instruction whose
/// LAST operand is a memory reference, plus the string/atomic families.
///
/// The destination operand MUST be located with [`last_top_level_comma`], not
/// `rfind(',')`. An AT&T memory operand carries its own commas inside balanced
/// parentheses (`DISP(%base,%index,scale)`), so the last comma of a store to an
/// indexed address is the one separating the SIB base from its index — and the
/// text after it (`%r12)`) contains no `(`. The naive split therefore reported
/// "does not write memory" for EVERY store through an indexed address.
///
/// That is a miscompile, not a lost optimization: this predicate is the guard
/// that stops [`reuse_redundant_loads`] from replacing a load with a copy of an
/// older load of the same address. With the guard blind to indexed stores, the
/// reload after a swap was rewritten to reuse the pre-store value:
///
/// ```asm
///     movzbl (%r10,%r12), %edx      # t = gh.s[i]
///     movzbl (%r10,%r13), %eax      # v = gh.s[j]
///     movb   %al, (%r10,%r12)       # gh.s[i] = v      <- invisible to rfind
///     movb   %dl, (%r10,%r13)       # gh.s[j] = t
///     movzbl (%r10,%r12), %r8d      # reload gh.s[i]   -> became `movl %edx,%r8d`
///     addl   %ebp, %r8d             # t += <stale t> instead of the swapped byte
/// ```
///
/// The bug stayed dormant while every such address was materialized
/// rip-relative (`gh+2(%rip)`), because [`load_operand`] rejects `%rip`
/// operands and so the rewrite never became eligible. Hoisting a shared
/// `GlobalAddr` base into a register — a legitimate, profitable mid-end
/// transform — exposed it. Regression: `pic_indexed_store_static_global.c`.
pub(super) fn line_writes_memory(t: &str) -> bool {
    use crate::backend::peephole_common::{Pfx, first8};
    // One packed load serves every probe below (exact `starts_with`
    // semantics, see `Pfx`); 400K calls per mixed TU made the memcmp
    // ladder measurable.
    let f8 = first8(t);
    const LOCK: Pfx = Pfx::new("lock");
    const REP: Pfx = Pfx::new("rep");
    const MOVS: Pfx = Pfx::new("movs");
    if LOCK.matches(f8) || REP.matches(f8) || MOVS.matches(f8) && !t.contains('%') {
        return true;
    }
    // Implicit memory WRITERS with no AT&T memory-operand convention to
    // rely on: string stores (`stos*`, `ins*` write through RDI), CLZERO (writes
    // the cache line through RAX), the
    // streaming store `maskmov*` (writes (%rdi) with two REGISTER operands
    // — the dst-is-memory check below would misclassify it as a pure read),
    // and the read-modify-write forms `xchg*`/`cmpxchg*` (either operand
    // may be the memory one, so the last-operand rule cannot see the write
    // in `xchg (%rax), %rbx`). Every addition here is toward `true`, so
    // both consumers (dead store removal, store-forwarding barriers) only
    // get more conservative.
    const STOS: Pfx = Pfx::new("stos");
    const CLZERO: Pfx = Pfx::new("clzero");
    const INS: Pfx = Pfx::new("ins");
    const INSB: Pfx = Pfx::new("insb");
    const INSW: Pfx = Pfx::new("insw");
    const INSL: Pfx = Pfx::new("insl");
    const INSD: Pfx = Pfx::new("insd");
    const MASKMOV: Pfx = Pfx::new("maskmov");
    const MOVDIR64: Pfx = Pfx::new("movdir64");
    const ENQCMD: Pfx = Pfx::new("enqcmd");
    const XCHG: Pfx = Pfx::new("xchg");
    const CMPXCHG: Pfx = Pfx::new("cmpxchg");
    // `vmaskmovdqu` exceeds 8 bytes; its first 8 ("vmaskmov") are unique
    // enough that the rare hit re-checks the full text.
    const VMASKMOV8: Pfx = Pfx::new("vmaskmov");
    if STOS.matches(f8)
        || CLZERO.matches(f8)
        || INS.matches(f8) && t.as_bytes().get(3).is_none_or(u8::is_ascii_whitespace)
        || INSB.matches(f8)
        || INSW.matches(f8)
        || INSL.matches(f8)
        || INSD.matches(f8)
        || MASKMOV.matches(f8)
        || VMASKMOV8.matches(f8) && t.starts_with("vmaskmovdqu")
        || MOVDIR64.matches(f8) && t.starts_with("movdir64b")
        || ENQCMD.matches(f8)
        || XCHG.matches(f8)
        || CMPXCHG.matches(f8)
    {
        return true;
    }
    // Comparisons and tests READ their memory operand even when it sits in
    // AT&T destination position (`cmpb $0, (%rdx)`, `testq %rax, (%rbx)`):
    // the last-operand rule below would misfile them as writers. (`cmpxchg*`
    // is a genuine RMW writer and was handled above.)
    const CMP: Pfx = Pfx::new("cmp");
    const TEST: Pfx = Pfx::new("test");
    const UCOMI: Pfx = Pfx::new("ucomi");
    const COMI: Pfx = Pfx::new("comi");
    const LEA: Pfx = Pfx::new("lea");
    const J: Pfx = Pfx::new("j");
    if CMP.matches(f8) || TEST.matches(f8) || UCOMI.matches(f8) || COMI.matches(f8) {
        return false;
    }
    let Some(comma) = last_top_level_comma(t.as_bytes()) else {
        // Single-operand forms that write memory (`incl (%rax)`, `negq (%rax)`).
        return t.contains('(') && !LEA.matches(f8) && !J.matches(f8);
    };
    let dst = t[comma + 1..].trim_ascii();
    dst.contains('(') && !LEA.matches(f8)
}

// ── load + self-test → compare against memory ────────────────────────────────

/// `movsbq (%rbx), %rsi; testq %rsi, %rsi; je` → `cmpb $0, (%rbx); je`.
///
/// The loaded value is only used to be compared against zero, so the load can
/// disappear into the compare. CF/OF are cleared by both forms and ZF/SF/PF
/// are set from the same value (and the sign of a sign-extended byte is the
/// sign of the byte), but the rewrite is NOT flag-for-flag identical:
/// `cmp $0, mem` DEFINES AF (a subtraction from a zero subtrahend never
/// borrows, so AF=0) while `test` leaves AF carrying whatever the previous
/// writer left.  A whole-flags reader (`lahf`, `pushf`, inline asm) in the
/// window before the next flag writer therefore vetoes the fold -- see
/// [`super::flag_peepholes::flags_reach_a_whole_flags_reader`].  Condition-code
/// consumers cannot select AF, so they never veto on that account.
/// Width-matched tests (`testb` after a byte load, `testw` after a word
/// load) are flag-exact for SF and ZF (they read only the memory bytes
/// themselves), which admits the hot sieve shapes where a `testb %sil, %sil`
/// follows the widening load.  Pure register staging (mov/lea, no memory
/// operand, not touching the loaded family NOR any register the load's
/// address names) is allowed between load and test.
///
/// This needs the register to be dead after the test, ACROSS the branch that
/// follows — which is exactly what the block-local scans could never prove and
/// why the transform was rejected in an earlier session. [`FileLiveness`]
/// answers it directly.
pub(super) fn fold_load_test_into_cmp(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    use crate::backend::peephole_common::{Pfx, first8};
    const SIGNED: &[(Pfx, &str)] = &[
        (Pfx::new("movsbq "), "cmpb"),
        (Pfx::new("movsbl "), "cmpb"),
        (Pfx::new("movswq "), "cmpw"),
        (Pfx::new("movswl "), "cmpw"),
        (Pfx::new("movslq "), "cmpl"),
    ];
    const UNSIGNED: &[(Pfx, &str)] = &[
        (Pfx::new("movzbq "), "cmpb"),
        (Pfx::new("movzbl "), "cmpb"),
        (Pfx::new("movzwq "), "cmpw"),
        (Pfx::new("movzwl "), "cmpw"),
    ];
    let len = store.len();
    let mut lv = FileLiveness::new(store, infos);
    let mut changed = false;
    let mut i = 0;
    while i < len {
        if infos[i].is_nop() || infos[i].pinned {
            i += 1;
            continue;
        }
        let load = infos[i].trimmed(store.get(i));
        let lf8 = first8(load);
        let entry = SIGNED
            .iter()
            .chain(UNSIGNED.iter())
            .find(|(p, _)| p.matches(lf8));
        let Some((prefix, cmp_mnemonic)) = entry else {
            i += 1;
            continue;
        };
        let Some((mem, dst)) = split_two_operands(&load[prefix.text().len()..]) else {
            i += 1;
            continue;
        };
        if !mem.contains('(') || mem.contains("%rip") || !is_register_operand(dst) {
            i += 1;
            continue;
        }
        let Some(fam) = plain_gp_operand(dst) else {
            i += 1;
            continue;
        };
        // The self-test of the loaded register follows.  Pure, flag-neutral
        // register staging may sit between the load and the test, but the
        // compare is emitted at the TEST site with the ORIGINAL memory
        // text, so the staging must be disjoint from the fold's registers:
        // it may neither mention the LOADED family (a read would see
        // garbage once the load is gone; a write would test a value the
        // memory compare cannot reproduce) nor WRITE an ADDRESS family
        // (redefining the base/index between load and test changes what
        // the slid memory operand denotes).  Reads of the address
        // registers stay allowed: their values are untouched by the fold.
        let fam_mask = 1u16 << fam;
        let addr_mask = infos[i].reg_refs & !fam_mask;
        let mut j = i + 1;
        while j < len {
            if super::helpers::steps_over_line(&infos[j], infos[j].trimmed(store.get(j))) {
                j += 1;
                continue;
            }
            if infos[j].pinned {
                break;
            }
            let st = infos[j].trimmed(store.get(j));
            // lea only computes an address: no memory access, no flags —
            // its `(...)` operand is syntax, not an access.  mov is pure
            // only in the register/immediate forms (no memory operand).
            let dest_j = get_dest_reg(&infos[j]);
            let sf8 = first8(st);
            use crate::backend::peephole_common::pfx;
            let staging = if pfx!(sf8, "leaq ") || pfx!(sf8, "leal ") || pfx!(sf8, "leaw ") {
                true
            } else if pfx!(sf8, "movq ")
                || pfx!(sf8, "movl ")
                || pfx!(sf8, "movw ")
                || pfx!(sf8, "movb ")
            {
                !st.contains('(')
            } else {
                false
            } && infos[j].reg_refs & fam_mask == 0
                && dest_j <= REG_GP_MAX
                && addr_mask & (1u16 << dest_j) == 0;
            if !staging {
                break;
            }
            j += 1;
        }
        if j >= len || infos[j].pinned {
            i += 1;
            continue;
        }
        let test = infos[j].trimmed(store.get(j));
        let Some((width, args)) = test
            .strip_prefix("testq ")
            .map(|r| ('q', r))
            .or_else(|| test.strip_prefix("testl ").map(|r| ('l', r)))
            .or_else(|| test.strip_prefix("testw ").map(|r| ('w', r)))
            .or_else(|| test.strip_prefix("testb ").map(|r| ('b', r)))
        else {
            i += 1;
            continue;
        };
        // A NARROWER-than-loaded test reads fewer bytes than the compare
        // would (`testb` of a word load sees only the low byte), so it is
        // never equivalent; admit narrow tests only at the loaded width.
        // Wider tests (q/l after a byte/word load) keep the pre-existing
        // sign-extension rules below.
        if matches!(
            (width, *cmp_mnemonic),
            ('b', "cmpw" | "cmpl") | ('w', "cmpl")
        ) {
            i += 1;
            continue;
        }
        let Some((a, b)) = split_two_operands(args) else {
            i += 1;
            continue;
        };
        if a != b || register_family_fast(a) != fam {
            i += 1;
            continue;
        }
        // A high-byte self-test (`testb %ah, %ah`) reads bits 8..=15 —
        // the extension bits, not the loaded byte — so it can never match
        // a memory compare. (`register_family_fast` maps %ah to family 0,
        // so the family check above is blind to it; `a == b` here, so one
        // check covers both operands.)
        if HIGH_BYTE_NAMES.contains(&a) {
            i += 1;
            continue;
        }
        // SF of `cmpb`/`cmpw` is the memory operand's sign bit. That matches
        // `testq`/`testl` of a sign-extended-to-64 load (`movsbq`/`movswq`/
        // `movslq`) and `testl` of a sign-extended-to-32 load (`movsbl`/
        // `movswl`). It does NOT match:
        //   * any zero-extending load (byte 0x80: test SF=0, cmpb SF=1);
        //   * `movsbl`/`movswl` + `testq` (the 32-bit write zero-extends,
        //     so testq SF is bit 63 = 0 for a negative byte).
        // A test whose width matches the loaded width reads exactly the
        // memory bytes (the low byte / low word are identical under sign
        // AND zero extension), so SF is provably identical to the compare.
        let signed_64 = matches!(prefix.text(), "movsbq " | "movswq " | "movslq ");
        let signed_32 = matches!(prefix.text(), "movsbl " | "movswl ");
        let test_is_q = width == 'q';
        let width_matched =
            (*cmp_mnemonic == "cmpb" && width == 'b') || (*cmp_mnemonic == "cmpw" && width == 'w');
        let sf_provably_identical = width_matched || signed_64 || (signed_32 && !test_is_q);
        if !sf_provably_identical
            && super::flag_peepholes::flags_reach_an_sf_consumer(store, infos, j + 1)
        {
            i += 1;
            continue;
        }
        // AF diverges in EVERY variant of this fold: `cmp $0, mem` defines
        // it (zero subtrahend, no borrow, AF=0) while `test` leaves it
        // carrying the previous writer's value.  Whole-flags readers
        // (`lahf`, `pushf`, inline asm) observe the difference, so they
        // veto on every path -- width-matched included, whose ZF/SF/PF/CF/
        // OF exactness says nothing about AF.  Condition-code consumers
        // cannot read AF (there is no AF predicate), and the
        // NON_SF_FLAG_READERS whitelist reads CF/OF only, so `je`/`js`/
        // `cmovne`/`adc` never trigger this veto.
        if super::flag_peepholes::flags_reach_a_whole_flags_reader(store, infos, j + 1) {
            i += 1;
            continue;
        }
        // The loaded value must be dead after the test — including along the
        // branch that consumes the flags.
        if lv.live_after(j, fam) != Some(false) {
            i += 1;
            continue;
        }
        let new_line = format!("    {} $0, {}", cmp_mnemonic, mem);
        mark_nop(&mut infos[i]);
        replace_line(store, &mut infos[j], j, new_line);
        lv.refresh_at(store, infos, j);
        changed = true;
        i = j + 1;
    }
    changed
}

// ── accumulator round-trip elimination ───────────────────────────────────────

/// Read-modify-write ops whose destination is both source and result.
const RMW_OPS: &[&str] = &[
    "addq ", "addl ", "subq ", "subl ", "andq ", "andl ", "orq ", "orl ", "xorq ", "xorl ",
    "imulq ", "imull ", "shlq ", "shll ", "shrq ", "shrl ", "sarq ", "sarl ",
];

/// ```text
///     movq %r8, %rax          xorq %r10, %r8
///     xorq %r10, %rax    ->
///     movq %rax, %r8
/// ```
///
/// The accumulator is copied into a scratch register, updated, and copied back.
/// Applying the operation in place removes both copies. Sound when the scratch
/// register is dead after the copy-back, the accumulator is not read between
/// the copies, and no source operand of the RMW op mentions the accumulator
/// (`xorq %r8, %rax` with `%r8` as the accumulator would become `xorq %r8,
/// %r8`). Source operands that mention the SCRATCH register — including
/// registers embedded in compound sources like `imulq $imm, %rax` — are
/// rewritten to the accumulator, which carries the same value once the
/// staging copy is gone.
pub(super) fn fold_accumulator_roundtrip(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let mut lv = FileLiveness::new(store, infos);
    let mut rbp_roles = RbpRoles::default();
    let mut changed = false;
    let mut i = 0;
    while i < len {
        if infos[i].is_nop() || infos[i].pinned {
            i += 1;
            continue;
        }
        let first = infos[i].trimmed(store.get(i));
        // Both widths.  The 32-bit form is the one a *value* takes when it has
        // to transit %rax: every call result and every return value lives
        // there, and the allocator cannot keep a general range in %rax, so
        // `shr(call_result)` emitted `movl %eax,%r11d; sarl $1,%r11d;
        // movl %r11d,%eax` -- two wasted moves on a two-instruction function.
        // The matcher below was 64-bit only, so no 32-bit round trip could
        // ever fold.
        let (wide, rest) = if let Some(r) = first.strip_prefix("movq ") {
            (true, r)
        } else if let Some(r) = first.strip_prefix("movl ") {
            (false, r)
        } else {
            i += 1;
            continue;
        };
        let Some((acc, tmp)) = split_two_operands(rest) else {
            i += 1;
            continue;
        };
        let (Some(acc_fam), Some(tmp_fam)) = (plain_gp_operand(acc), plain_gp_operand(tmp)) else {
            i += 1;
            continue;
        };
        // `%rbp`.  As the ACCUMULATOR it needs no proof of its role: the
        // copy-back already writes it, and the in-place operation leaves the
        // same value there, the same flags, and one fewer point in between
        // -- whatever the function uses the register for, the two sequences
        // are the same program.  As the SCRATCH it is a register this
        // rewrite stops writing, which is right only where it is the
        // allocator's and dead afterwards: that takes the whole-function
        // proof the relay and dead-write passes ask for (a frame pointer is
        // read by the unwinder without being named).  `%rsp` is neither.
        //
        // (Both were refused outright, and a recurrence the allocator had
        // put in `%rbp` kept two copies that the same loop in `%rbx` lost:
        // zmm_home_control_flow.c, parade.)
        let rbp_gpr = tmp_fam == REG_RBP && rbp_roles.is_gpr(&lv, store, infos, i);
        if acc_fam == tmp_fam
            || acc_fam > REG_GP_MAX
            || acc_fam == REG_RSP
            || !is_writable_family_gpr(tmp_fam, rbp_gpr)
        {
            i += 1;
            continue;
        }
        let next_real = |from: usize| -> Option<usize> {
            let mut k = from;
            while k < len {
                if !infos[k].is_steppable() {
                    return Some(k);
                }
                k += 1;
            }
            None
        };
        let (Some(j), _) = (next_real(i + 1), ()) else {
            i += 1;
            continue;
        };
        let op_line = infos[j].trimmed(store.get(j));
        let Some(op) = RMW_OPS.iter().find(|p| op_line.starts_with(**p)) else {
            i += 1;
            continue;
        };
        // Width agreement.  A 32-bit staging copy zero-extends into the
        // scratch register, so a 64-bit op would read a value the in-place
        // form does not produce from the accumulator's high half; a 64-bit
        // staging copy followed by a 32-bit op is fine (the op truncates in
        // both forms) and is left as the historical behaviour.
        if !wide && !op.trim_ascii_end().ends_with('l') {
            i += 1;
            continue;
        }
        let Some((op_src, op_dst)) = split_two_operands(&op_line[op.len()..]) else {
            i += 1;
            continue;
        };
        if op_dst != tmp || op_src.contains('(') {
            i += 1;
            continue;
        }
        // Scan EVERY operand token on the op's source side. Compound sources
        // such as the 3-operand `imulq $imm, %rax` embed a register after the
        // immediate; parsing only the whole source string as a bare register
        // let those forms slip past the alias check, and the fold then
        // deleted the staging `movq` while the op still read the scratch
        // register — a stale-register miscompile (found via the dot8
        // magic-division loop: `imulq $magic, %rax, %rsi` reading a dead
        // `%rax` instead of the accumulator `%rsi`).
        //
        // * Source mentions the ACCUMULATOR anywhere -> reject. The in-place
        //   form would alias source and destination (historical behaviour
        //   for the bare-register case, kept conservatively).
        // * Source mentions the SCRATCH register -> rewrite that token to
        //   the accumulator: after the fold the staging copy is gone and the
        //   accumulator carries exactly the value the scratch held. Only the
        //   exact scratch text is rewritten (width-exact, mirroring the
        //   move-relay pass); any width-variant alias rejects instead.
        let mut src_tokens: Vec<&str> = op_src.split(',').map(str::trim_ascii).collect();
        let mut reject = false;
        for tok in src_tokens.iter_mut() {
            if let Some(src_fam) = plain_gp_operand(tok) {
                if src_fam == acc_fam {
                    reject = true;
                    break;
                }
                if src_fam == tmp_fam {
                    if *tok != tmp {
                        reject = true; // width-variant alias: not text-safe
                        break;
                    }
                    *tok = acc; // scratch carried the accumulator's value
                }
            }
        }
        if reject {
            i += 1;
            continue;
        }
        let Some(k) = next_real(j + 1) else {
            i += 1;
            continue;
        };
        let back = infos[k].trimmed(store.get(k));
        if infos[j].pinned || infos[k].pinned {
            i += 1;
            continue;
        }
        // The copy-back.  Its width is the staging copy's -- or, behind a
        // 32-bit round trip, the whole register:
        //
        //     movl %ebp, %esi         xorl %edi, %ebp
        //     xorl %edi, %esi    ->
        //     movq %rsi, %rbp
        //
        // A 32-bit operation zeroes the upper half of the register it
        // writes, so `%rsi` is the zero-extended result and the `movq`
        // publishes exactly what the in-place `xorl` leaves in `%rbp`.
        // (The staging copy is `movl` here, so the operation is 32-bit by
        // the width check above.)  The emitter spells the copy-back that
        // way when it is the copy-in of the next operation's destination;
        // the text comparison below could never match it and the round trip
        // stayed, two moves on a three-instruction recurrence.
        //
        // The converse is not a round trip: behind a 64-bit staging copy
        // and a 64-bit operation, a `movl` back truncates.
        let same_width = if wide {
            back.strip_prefix("movq ")
        } else {
            back.strip_prefix("movl ")
        };
        let returns = match same_width {
            Some(brest) => split_two_operands(brest) == Some((tmp, acc)),
            None if !wide => back
                .strip_prefix("movq ")
                .and_then(split_two_operands)
                .is_some_and(|(from, to)| {
                    plain_gp_operand(from) == Some(tmp_fam) && plain_gp_operand(to) == Some(acc_fam)
                }),
            None => false,
        };
        if !returns {
            i += 1;
            continue;
        }
        // The scratch register must die at the copy-back, and nothing may read
        // the accumulator in between (the op sees the copied value only).
        if lv.live_after(k, tmp_fam) != Some(false) {
            i += 1;
            continue;
        }
        let new_src = src_tokens.join(", ");
        let new_line = format!("    {}{}, {}", op, new_src, acc);
        mark_nop(&mut infos[i]);
        replace_line(store, &mut infos[j], j, new_line);
        mark_nop(&mut infos[k]);
        lv.refresh_at(store, infos, j);
        rbp_roles.edited(&lv, store, infos, j);
        changed = true;
        i = k + 1;
    }
    changed
}

#[cfg(test)]
mod tests {
    // ── Dead flag-writing arithmetic ────────────────────────────────────────
    //
    // The chain below is the shape a SIB fold leaves behind in ring_fifo: the
    // array access is absorbed into `(%rdi, %r10, 4)`, orphaning
    // `shlq $2, %r13` and — through it — the `movl` that fed it.  Neither
    // instruction may survive, and the flags written by the `shlq` must not be
    // mistaken for live.

    // ── Non-faulting frame sources ──────────────────────────────────────────
    //
    // A dead `mov` LOAD is droppable only when its address provably cannot
    // fault: a plain `%rsp`-relative slot at or above the red-zone floor.
    // Everything else keeps the conservative "loads may fault" refusal.

    #[test]
    fn frame_slot_sources_within_the_mapped_stack_are_droppable() {
        assert!(super::nonfaulting_frame_source("(%rsp)"));
        assert!(super::nonfaulting_frame_source("8(%rsp)"));
        assert!(super::nonfaulting_frame_source("-128(%rsp)")); // red-zone floor
        assert!(super::nonfaulting_frame_source("4096(%rsp)")); // caller frames
    }

    #[test]
    fn faultable_or_indexed_sources_are_refused() {
        assert!(!super::nonfaulting_frame_source("-129(%rsp)")); // below red zone
        assert!(!super::nonfaulting_frame_source("8(%rbp)")); // not %rsp-anchored
        assert!(!super::nonfaulting_frame_source("(%rsp,%rax)")); // indexed
        assert!(!super::nonfaulting_frame_source("8(%rsp,%rax,4)"));
        assert!(!super::nonfaulting_frame_source("(%rdi)"));
        assert!(!super::nonfaulting_frame_source("glob(%rip)"));
        assert!(!super::nonfaulting_frame_source("x(%rsp)")); // symbolic disp
    }

    #[test]
    fn a_dead_reload_from_a_frame_slot_is_retired() {
        use super::super::super::peephole_optimize;
        // `%r10` is never read again: the reload's only effect is the
        // register write, and the address cannot fault.
        let out = peephole_optimize(
            "f:\n.cfi_startproc\n    movq 8(%rsp), %r10\n    movl $7, %eax\n    ret\n.cfi_endproc\n"
                .to_string(),
        );
        assert!(!out.contains("movq 8(%rsp), %r10"), "{out}");
        assert!(out.contains("movl $7, %eax"), "{out}");
    }

    #[test]
    fn a_dead_load_through_a_pointer_register_survives() {
        use super::super::super::peephole_optimize;
        // Same liveness, but the address is an arbitrary pointer: dropping
        // it would delete the fault the program may rely on.
        let out = peephole_optimize(
            "f:\n.cfi_startproc\n    movq (%rdi), %r10\n    movl $7, %eax\n    ret\n.cfi_endproc\n"
                .to_string(),
        );
        assert!(out.contains("movq (%rdi), %r10"), "{out}");
    }

    #[test]
    fn dead_shift_and_feeding_move_are_retired() {
        use super::super::super::peephole_optimize;
        let out = peephole_optimize(
            "f:\n.cfi_startproc\n    pushq %r13\n    xorl %r10d, %r10d\n.L1:\n    movl %r10d, %r13d\n    shlq $2, %r13\n    addl $1, %r10d\n    cmpl $10, %r10d\n    jne .L1\n    popq %r13\n    ret\n.cfi_endproc\n"
                .to_string(),
        );
        assert!(
            !out.contains("shlq"),
            "dead flag-writing shift must go: {out}"
        );
        assert!(
            !out.contains("movl %r10d, %r13d"),
            "the move feeding the dead shift must go with it: {out}"
        );
        assert!(out.contains(".L1:"), "the loop label must survive: {out}");
        assert!(
            out.contains("jne .L1") && out.contains("ret"),
            "the loop control flow must survive: {out}"
        );
    }

    #[test]
    fn dead_shift_with_caller_saved_destination_is_retired() {
        use super::super::super::peephole_optimize;
        let out = peephole_optimize(
            "f:\n.cfi_startproc\n    xorl %r10d, %r10d\n.L1:\n    movl %r10d, %r9d\n    shlq $2, %r9\n    addl $1, %r10d\n    cmpl $10, %r10d\n    jne .L1\n    ret\n.cfi_endproc\n"
                .to_string(),
        );
        assert!(!out.contains("shlq"), "dead shift must go: {out}");
        assert!(!out.contains("r9"), "dead chain must go: {out}");
    }

    #[test]
    fn dead_shift_is_retired_across_a_label_before_the_flag_writer() {
        use super::super::super::peephole_optimize;
        // `.L2` is a join point. The fall-through path reaches `addl`, which
        // overwrites every flag before any reader, so the shift is dead.
        let out = peephole_optimize(
            "f:\n.cfi_startproc\n    xorl %r10d, %r10d\n.L1:\n    movl %r10d, %r9d\n    shlq $2, %r9\n.L2:\n    addl $1, %r10d\n    cmpl $10, %r10d\n    jne .L1\n    ret\n.cfi_endproc\n"
                .to_string(),
        );
        assert!(
            !out.contains("shlq"),
            "dead shift across a label must go: {out}"
        );
        assert!(out.contains(".L2:"), "the label must survive: {out}");
    }

    #[test]
    fn label_then_flag_reader_keeps_the_shift() {
        use super::super::super::peephole_optimize;
        // The branch after the label reads the flags the shift produced.
        let out = peephole_optimize(
            "f:\n.cfi_startproc\n.L1:\n    shlq $2, %r9\n.L2:\n    jne .L1\n    ret\n.cfi_endproc\n"
                .to_string(),
        );
        assert!(
            out.contains("shlq"),
            "flags read past a label keep the shift: {out}"
        );
    }

    #[test]
    fn live_flags_keep_the_arithmetic() {
        use super::super::super::peephole_optimize;
        // `jne` reads the flags the `shlq` produced: the shift must survive.
        let out = peephole_optimize(
            "f:\n.cfi_startproc\n.L1:\n    shlq $2, %r9\n    jne .L1\n    ret\n.cfi_endproc\n"
                .to_string(),
        );
        assert!(out.contains("shlq"), "flags are read by the branch: {out}");
    }

    #[test]
    fn memory_operand_is_never_deleted() {
        use super::super::super::peephole_optimize;
        // A load source can fault and must not be dropped, dead or not.
        let out = peephole_optimize(
            "f:\n.cfi_startproc\n    addl (%rax), %r9d\n    ret\n.cfi_endproc\n".to_string(),
        );
        assert!(
            out.contains("addl (%rax), %r9d"),
            "memory read must survive: {out}"
        );
    }

    #[test]
    fn implicit_register_form_is_never_deleted() {
        use super::super::super::peephole_optimize;
        // One-operand imul writes %rdx:%rax; its operand is not a destination.
        let out = peephole_optimize(
            "f:\n.cfi_startproc\n    imul %rcx\n    ret\n.cfi_endproc\n".to_string(),
        );
        assert!(
            out.contains("imul %rcx"),
            "implicit rdx:rax form must survive: {out}"
        );
    }

    use super::super::super::peephole_optimize;
    use super::*;

    fn run(asm: &str) -> String {
        peephole_optimize(asm.to_string())
    }

    /// Run ONLY `reuse_redundant_loads` and return the surviving lines, so an
    /// assertion is about this pass rather than about whatever the rest of the
    /// pipeline would do to the same input.
    fn run_reuse(asm: &str, policy: ReusePolicy) -> String {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        reuse_redundant_loads_with(&mut store, &mut infos, policy);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn frame(body: &str) -> String {
        format!("f:\n.cfi_startproc\n{body}    ret\n.cfi_endproc\n")
    }

    /// Run ONLY `eliminate_dead_flag_writes`, so the assertion is about guard 4
    /// (`flags_dead_after`) and not about the rest of the pipeline.
    fn run_dead_flag_writes(body: &str) -> String {
        let asm = frame(body);
        let store = LineStore::new(asm);
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        eliminate_dead_flag_writes(&store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Run only the two dead-write passes to their joint fixpoint.  Keeping
    /// the rest of the pipeline out of this fixture makes the assertions name
    /// the register-role and flag-liveness contracts under test.
    fn run_dead_write_fixpoint(asm: &str) -> String {
        let store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        loop {
            let pure = eliminate_dead_pure_writes(&store, &mut infos);
            let flagged = eliminate_dead_flag_writes(&store, &mut infos);
            if !pure && !flagged {
                break;
            }
        }
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The hazard at the pass that actually consumes it.  `.byte 0xf5`
    /// is `cmc`: it reads and writes EFLAGS, so the flags are NOT dead after it
    /// and the producer must survive.  Before the fix, every walker in both
    /// backends answered "no bytes, no effect" for the whole `LineKind::Directive` class,
    /// which silently made `.byte`/`.long`/`.fill,0xcc` invisible to
    /// `flags_dead_after`, to the liveness scans, to callee-save elimination and
    /// to store forwarding.  The positive arm is the other half of the pin: a
    /// `.cfi_*` line must stay transparent, because a fold blocked by debug
    /// noise is a lost optimisation nobody writes a test for.
    #[test]
    fn dead_flag_write_survives_data_but_not_a_cfi_line() {
        // A caller-saved scratch register: %rax would be live-out at the
        // `ret` (it is the return value), so guard 3 would veto for a reason
        // that has nothing to do with this test.
        let add = "    addl $1, %ecx\n";
        for d in [
            "    .byte 0xf5\n",
            "    .byte 0xb8,0x00,0x00,0x00,0x00\n",
            "    .p2align 4,0xcc\n",
            "    .long .L1-.L2\n",
            "    .fill 4,1,0xf8\n",
        ] {
            let out = run_dead_flag_writes(&format!("{add}{d}"));
            assert!(
                out.contains("addl $1, %ecx"),
                "{d:?}: flags declared dead across {d:?}:\n{out}"
            );
        }
        for d in [
            "    .cfi_adjust_cfa_offset 16\n",
            "    .cfi_startproc\n",
            "    .p2align 4\n",
            "    .p2align 4,,10\n",
            "    .loc 1 42 7\n",
        ] {
            let out = run_dead_flag_writes(&format!("{add}{d}"));
            assert!(
                !out.contains("addl $1, %ecx"),
                "{d:?}: bookkeeping blocked guard 4:\n{out}"
            );
        }
    }

    /// gcc.c-torture 981130-1: `if (a == b) exit (0); else abort ();`. The
    /// `xorl` stages exit's argument, and the flags it writes really are
    /// dead at the sibling call, so only the register guard protects it;
    /// that guard once read `jmp abort@PLT`'s zero-argument marker (past
    /// `.LBB2:`) as exit's and the program exited with status 1.
    #[test]
    fn argument_staging_before_a_sibling_call_survives() {
        let asm = concat!(
            "check:\n",
            ".cfi_startproc\n",
            "    cmpl %esi, %edi\n",
            "    jne .LBB2\n",
            ".LBB1:\n",
            "    xorl %edi, %edi\n",
            "    # LCCC_CALL_ARGS 1\n",
            "    # LCCC_CALL_FP 0\n",
            "    jmp exit@PLT\n",
            "    # LCCC_TAIL_CALL\n",
            "    # LCCC_CALL_ARGS 1\n",
            "    # LCCC_CALL_FP 0\n",
            ".LBB2:\n",
            "    # LCCC_CALL_ARGS 0\n",
            "    # LCCC_CALL_FP 0\n",
            "    jmp abort@PLT\n",
            "    # LCCC_TAIL_CALL\n",
            "    # LCCC_CALL_ARGS 0\n",
            "    # LCCC_CALL_FP 0\n",
            ".cfi_endproc\n",
        );
        let out = run_dead_write_fixpoint(asm);
        assert!(out.contains("xorl %edi, %edi"), "{out}");
        // The same staging for a callee that takes no argument is dead.
        let out = run_dead_write_fixpoint(&asm.replace("CALL_ARGS 1", "CALL_ARGS 0"));
        assert!(!out.contains("xorl %edi, %edi"), "{out}");
    }

    #[test]
    fn dead_flag_write_to_gpr_rbp_is_retired_but_frame_rbp_is_not() {
        let gpr = run_dead_flag_writes(concat!(
            "    pushq %rbp\n",
            ".cfi_def_cfa_offset 16\n",
            ".cfi_offset %rbp, -16\n",
            "    addl $1, %ebp\n",
            "    popq %rbp\n",
            ".cfi_def_cfa_offset 8\n",
        ));
        assert!(!gpr.contains("addl $1, %ebp"), "{gpr}");
        let frame = run_dead_flag_writes(concat!(
            "    pushq %rbp\n",
            ".cfi_def_cfa_offset 16\n",
            ".cfi_offset %rbp, -16\n",
            "    movq %rsp, %rbp\n",
            ".cfi_def_cfa_register 6\n",
            "    addl $1, %ebp\n",
            "    popq %rbp\n",
            ".cfi_def_cfa_offset 8\n",
        ));
        assert!(frame.contains("addl $1, %ebp"), "{frame}");
    }

    #[test]
    fn dead_pure_write_to_gpr_rbp_is_retired_but_frame_rbp_is_not() {
        let gpr = run_dead_write_fixpoint(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    pushq %rbp\n",
            ".cfi_def_cfa_offset 16\n",
            ".cfi_offset %rbp, -16\n",
            "    leaq (%rsi, %rdi), %rbp\n",
            "    popq %rbp\n",
            ".cfi_def_cfa_offset 8\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(!gpr.contains("leaq (%rsi, %rdi), %rbp"), "{gpr}");
        let frame = run_dead_write_fixpoint(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    pushq %rbp\n",
            ".cfi_def_cfa_offset 16\n",
            ".cfi_offset %rbp, -16\n",
            "    movq %rsp, %rbp\n",
            ".cfi_def_cfa_register 6\n",
            "    leaq (%rsi, %rdi), %rbp\n",
            "    popq %rbp\n",
            ".cfi_def_cfa_offset 8\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(frame.contains("leaq (%rsi, %rdi), %rbp"), "{frame}");
    }

    fn slot_refs(out: &str, slot: &str) -> usize {
        out.lines().filter(|l| l.contains(slot)).count()
    }

    /// A reload of the same operand into the SAME register is pure waste: it
    /// writes the destination the value it already holds. This is the shape the
    /// pass used to miss, because the destination-write break below fired on
    /// exactly that line before the match was ever attempted.
    #[test]
    fn same_destination_reload_is_deleted() {
        let out = run_reuse(
            &frame("    movq 360(%rsp), %rax\n    movl %edx, %esi\n    movq 360(%rsp), %rax\n"),
            ReusePolicy::full(),
        );
        assert_eq!(
            slot_refs(&out, "360(%rsp)"),
            1,
            "second same-dst reload must go:\n{out}"
        );
    }

    /// Same input under the legacy policy: the reload must survive, which is
    /// what proves the deletion above is the new precision and not something
    /// the pass already did.
    #[test]
    fn same_destination_reload_survives_under_legacy_policy() {
        let out = run_reuse(
            &frame("    movq 360(%rsp), %rax\n    movl %edx, %esi\n    movq 360(%rsp), %rax\n"),
            ReusePolicy::legacy(),
        );
        assert_eq!(
            slot_refs(&out, "360(%rsp)"),
            2,
            "legacy arm must keep both:\n{out}"
        );
    }

    /// The headline precision: a spill to a DIFFERENT frame slot is not an
    /// aliasing hazard for a cached reload. Slot ranges in a static frame are
    /// a fact, not a points-to guess.
    #[test]
    fn store_to_a_different_frame_slot_does_not_break_reuse() {
        let body = "    movq 360(%rsp), %rax\n    movl %edx, 24(%rsp)\n    movq 360(%rsp), %rcx\n";
        let out = run_reuse(&frame(body), ReusePolicy::full());
        assert!(
            out.contains("movq %rax, %rcx"),
            "must forward from the register:\n{out}"
        );
        assert_eq!(
            slot_refs(&out, "360(%rsp)"),
            1,
            "only one slot read:\n{out}"
        );
    }

    /// The same input under the legacy policy breaks on the intervening store.
    #[test]
    fn store_to_a_different_frame_slot_breaks_reuse_under_legacy_policy() {
        let body = "    movq 360(%rsp), %rax\n    movl %edx, 24(%rsp)\n    movq 360(%rsp), %rcx\n";
        let out = run_reuse(&frame(body), ReusePolicy::legacy());
        assert!(
            !out.contains("movq %rax, %rcx"),
            "legacy arm must not forward:\n{out}"
        );
        assert_eq!(
            slot_refs(&out, "360(%rsp)"),
            2,
            "legacy arm keeps both reads:\n{out}"
        );
    }

    /// A dword store at 364 overlaps the cached qword at [360,368).
    #[test]
    fn overlapping_frame_slot_store_breaks_reuse() {
        let body = "    movq 360(%rsp), %rax\n    movl %edx, 364(%rsp)\n    movq 360(%rsp), %rcx\n";
        let out = run_reuse(&frame(body), ReusePolicy::full());
        assert_eq!(
            slot_refs(&out, "360(%rsp)"),
            2,
            "overlapping store must break reuse:\n{out}"
        );
    }

    /// State-save instructions write hundreds of implementation-sized bytes
    /// at their frame operand (`fxsave64` = 512, `xsave64` up to 4 KiB).
    /// Charging them the 16-byte "unknown mnemonic" width would falsely
    /// prove them disjoint from nearby cached slots — a miscompile.
    #[test]
    fn bulk_state_saves_always_break_reuse() {
        for (op, dst) in [
            ("fxsave64", "32(%rsp)"),
            ("fxsave", "32(%rsp)"),
            ("xsave64", "(%rsp)"),
            ("xsaveopt64", "(%rsp)"),
            ("xrstor64", "(%rsp)"), // covered structurally like the saves
            ("fnsave", "32(%rsp)"),
            ("fnstenv", "32(%rsp)"),
            ("fbstpb", "32(%rsp)"),
        ] {
            let body =
                format!("    movq 48(%rsp), %rax\n    {op} {dst}\n    movq 48(%rsp), %rax\n");
            let out = run_reuse(&frame(&body), ReusePolicy::full());
            assert_eq!(
                slot_refs(&out, "48(%rsp)"),
                2,
                "{op} must invalidate a cached load it may overwrite:\n{out}"
            );
        }
    }

    /// `movdir64b` writes 64 direct-store bytes and `cmpxchg16b` 16; their
    /// suffix letter must not be read as a width (…b means byte elsewhere).
    #[test]
    fn oversized_special_stores_break_reuse_within_their_footprint() {
        for (op, dst, cached) in [
            ("movdir64b", "16(%rsp)", "48(%rsp)"),  // reaches [16,80)
            ("cmpxchg16b", "32(%rsp)", "40(%rsp)"), // reaches [32,48)
        ] {
            let body =
                format!("    movq {cached}, %rax\n    {op} {dst}\n    movq {cached}, %rax\n");
            let out = run_reuse(&frame(&body), ReusePolicy::full());
            assert_eq!(
                slot_refs(&out, cached),
                2,
                "{op} must invalidate a cached load inside its footprint:\n{out}"
            );
        }
        // A cache strictly beyond movdir64b's 64 bytes stays reusable.
        let body = "    movq 88(%rsp), %rax\n    movdir64b 16(%rsp)\n    movq 88(%rsp), %rax\n";
        let out = run_reuse(&frame(body), ReusePolicy::full());
        assert_eq!(
            slot_refs(&out, "88(%rsp)"),
            1,
            "a store proven out of reach must not invalidate:\n{out}"
        );
    }

    /// A same-destination reload that the stack-load→ALU memory-operand fold
    /// is about to consume (`movq slot,%rcx; addq %rcx,%rax` ⇒ `addq
    /// slot,%rax`) must survive the reuse pass. Deleting it makes the later
    /// consumer read the surviving earlier load, and the fold's register
    /// deadness proof then fails for that earlier load — so the whole reload
    /// chain stays materialized (one extra instruction per chain, the
    /// -O0 loop-carried reload regression).
    #[test]
    fn reload_feeding_memfold_consumer_is_preserved() {
        let body = "    movq -16(%rbp), %rcx\n    addq %rcx, %rax\n    movq -16(%rbp), %rcx\n    addq %rcx, %rax\n    movq -8(%rbp), %rcx\n";
        let out = run_reuse(&frame(body), ReusePolicy::full());
        assert_eq!(
            slot_refs(&out, "-16(%rbp)"),
            2,
            "both fold-feeding reloads must survive reuse:\n{out}"
        );
    }

    /// Near-miss control: a reload whose following instruction is NOT a
    /// foldable ALU consumer is still deleted as before.
    #[test]
    fn reload_without_memfold_consumer_still_deleted() {
        let body = "    movq -16(%rbp), %rcx\n    movl %edx, %esi\n    movq -16(%rbp), %rcx\n    movq %rcx, %rdi\n";
        let out = run_reuse(&frame(body), ReusePolicy::full());
        assert_eq!(
            slot_refs(&out, "-16(%rbp)"),
            1,
            "only the first load must remain:\n{out}"
        );
    }

    /// x87 store suffixes lie relative to the GP convention: `fstpl` writes
    /// an 8-byte double despite the final `l`, `fistpll` an 8-byte
    /// long-long. Verify the adjacent-slot cache is invalidated.
    #[test]
    fn x87_store_widths_are_charged_correctly() {
        for (op, dst, cached, kept) in [
            ("fstpl", "32(%rsp)", "40(%rsp)", 1), // [32,40) vs [40,48): disjoint
            ("fstpl", "32(%rsp)", "36(%rsp)", 2),
            ("fstpt", "32(%rsp)", "40(%rsp)", 2), // 10 bytes [32,42)
            ("fistpll", "32(%rsp)", "36(%rsp)", 2),
            ("fstpl", "40(%rsp)", "32(%rsp)", 1), // disjoint, cache survives
        ] {
            let body =
                format!("    movq {cached}, %rax\n    {op} {dst}\n    movq {cached}, %rax\n");
            let out = run_reuse(&frame(&body), ReusePolicy::full());
            assert_eq!(
                slot_refs(&out, cached),
                kept,
                "{op} {dst} vs cached {cached}:\n{out}"
            );
        }
    }

    /// A store through a register makes no claim at all: without points-to
    /// analysis it may write anywhere, including the cached slot.
    #[test]
    fn indirect_store_breaks_reuse() {
        let body = "    movq 360(%rsp), %rax\n    movl %edx, (%rbx)\n    movq 360(%rsp), %rcx\n";
        let out = run_reuse(&frame(body), ReusePolicy::full());
        assert_eq!(
            slot_refs(&out, "360(%rsp)"),
            2,
            "indirect store must break reuse:\n{out}"
        );
    }

    /// `%rsp` and `%rbp` are not provably a fixed distance apart in this scan,
    /// so a store to an `%rbp` slot must not be reasoned about.
    #[test]
    fn store_through_a_different_frame_base_breaks_reuse() {
        let body = "    movq 360(%rsp), %rax\n    movl %edx, 24(%rbp)\n    movq 360(%rsp), %rcx\n";
        let out = run_reuse(&frame(body), ReusePolicy::full());
        assert_eq!(
            slot_refs(&out, "360(%rsp)"),
            2,
            "different frame base must break reuse:\n{out}"
        );
    }

    /// Moving the stack pointer renames every displacement, so the offsets
    /// compared by the disjointness test would no longer name the same bytes.
    #[test]
    fn stack_pointer_movement_breaks_reuse() {
        let body = "    movq 360(%rsp), %rax\n    subq $8, %rsp\n    movq 360(%rsp), %rcx\n";
        let out = run_reuse(&frame(body), ReusePolicy::full());
        assert_eq!(
            slot_refs(&out, "360(%rsp)"),
            2,
            "an %rsp write must break reuse:\n{out}"
        );
    }

    /// `vmovdqu %ymm0, 24(%rsp)` writes 32 bytes, i.e. [24,56), which reaches
    /// the cached qword at 48. The mnemonic's suffix position holds a `v`-class
    /// letter, so the suffix rule alone charges 16 bytes and would report the
    /// two as disjoint. This test is what keeps the vector-register half of
    /// `mnemonic_mem_width` from being "simplified" away.
    #[test]
    fn wide_vector_store_reaches_a_distant_slot() {
        let body =
            "    movq 48(%rsp), %rax\n    vmovdqu %ymm0, 24(%rsp)\n    movq 48(%rsp), %rcx\n";
        let out = run_reuse(&frame(body), ReusePolicy::full());
        assert_eq!(
            slot_refs(&out, "48(%rsp)"),
            2,
            "a 32-byte store must break reuse of slot 48:\n{out}"
        );
    }

    /// AVX-512: `%zmm` reaches 64 bytes.
    #[test]
    fn zmm_store_reaches_even_further() {
        let body =
            "    movq 80(%rsp), %rax\n    vmovdqu64 %zmm0, 24(%rsp)\n    movq 80(%rsp), %rcx\n";
        let out = run_reuse(&frame(body), ReusePolicy::full());
        assert_eq!(
            slot_refs(&out, "80(%rsp)"),
            2,
            "a 64-byte store must break reuse of slot 80:\n{out}"
        );
    }

    /// A narrow store genuinely outside the cached range still permits reuse,
    /// so the vector rule is not simply "any vector register blocks everything".
    #[test]
    fn narrow_vector_store_clear_of_the_slot_permits_reuse() {
        let body =
            "    movq 360(%rsp), %rax\n    movdqu %xmm0, 24(%rsp)\n    movq 360(%rsp), %rcx\n";
        let out = run_reuse(&frame(body), ReusePolicy::full());
        assert!(
            out.contains("movq %rax, %rcx"),
            "a 16-byte store at 24 cannot touch slot 360:\n{out}"
        );
    }

    #[test]
    fn load_and_self_test_become_a_memory_compare() {
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            ".LBB1:\n",
            "    movsbq (%rbx), %rsi\n",
            "    testq %rsi, %rsi\n",
            "    je .LBB3\n",
            "    leaq 1(%rbx), %rbx\n",
            "    jmp .LBB1\n",
            ".LBB3:\n",
            "    movq %rbx, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("cmpb $0, (%rbx)"), "{out}");
        assert!(!out.contains("movsbq"), "{out}");
    }

    #[test]
    fn load_and_self_test_are_kept_when_the_value_is_used() {
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movsbq (%rbx), %rsi\n",
            "    testq %rsi, %rsi\n",
            "    je .LBB3\n",
            "    movq %rsi, %rax\n",
            "    ret\n",
            ".LBB3:\n",
            "    xorl %eax, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("movsbq (%rbx), %rsi"), "{out}");
    }

    #[test]
    fn unsigned_load_test_is_kept_for_a_sign_consumer() {
        // Byte 0x80: `testq` after `movzbl` has SF=0 (zero-extended);
        // `cmpb $0` has SF=1. A signed consumer must keep the load+test.
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movzbl (%rbx), %esi\n",
            "    testq %rsi, %rsi\n",
            "    js .LBB3\n",
            "    xorl %eax, %eax\n",
            "    ret\n",
            ".LBB3:\n",
            "    movl $1, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("movzbl (%rbx), %esi"), "{out}");
        assert!(out.contains("testq %rsi, %rsi"), "{out}");
        assert!(!out.contains("cmpb $0"), "{out}");
    }

    #[test]
    fn unsigned_load_test_still_folds_for_a_zero_consumer() {
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movzbl (%rbx), %esi\n",
            "    testq %rsi, %rsi\n",
            "    je .LBB3\n",
            "    xorl %eax, %eax\n",
            "    ret\n",
            ".LBB3:\n",
            "    movl $1, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("cmpb $0, (%rbx)"), "{out}");
        assert!(!out.contains("movzbl"), "{out}");
    }

    #[test]
    fn unsigned_load_test_folds_for_a_carry_consumer() {
        // SF is the only flag this rewrite can change, so a CF-only consumer is
        // not a reason to refuse: `testq` and `cmpb $0` both clear CF. The
        // older guard asked for ZF-only consumers and lost this fold.
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movzbl (%rbx), %esi\n",
            "    testq %rsi, %rsi\n",
            "    jc .LBB3\n",
            "    xorl %eax, %eax\n",
            "    ret\n",
            ".LBB3:\n",
            "    movl $1, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("cmpb $0, (%rbx)"), "{out}");
        assert!(!out.contains("movzbl"), "{out}");
    }

    #[test]
    fn unsigned_load_test_is_kept_when_the_sign_consumer_is_on_the_taken_edge() {
        // The fall-through path kills the flags at `addl`, so a linear scan
        // stopped there having seen only the ZF-only `je` and folded. But the
        // TAKEN edge of that `je` carries the very same flags into .LBB3, where
        // `js` reads SF -- bit 7 of the byte for `cmpb $0`, bit 63 (always 0) of
        // the zero-extended register for `testq`. Walking the edge refuses it.
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movzbl (%rbx), %esi\n",
            "    testq %rsi, %rsi\n",
            "    je .LBB3\n",
            "    addl $1, %edi\n",
            "    movl %edi, %eax\n",
            "    ret\n",
            ".LBB3:\n",
            "    js .LBB4\n",
            "    xorl %eax, %eax\n",
            "    ret\n",
            ".LBB4:\n",
            "    movl $1, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("movzbl (%rbx), %esi"), "{out}");
        assert!(!out.contains("cmpb $0"), "{out}");
    }

    #[test]
    fn byte_self_test_folds_to_a_memory_compare() {
        // Width-matched test: `testb` reads only the low byte, which is the
        // memory byte itself under sign AND zero extension, so every flag is
        // identical and the fold needs no SF-consumer walk.
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            ".LBB1:\n",
            "    movsbq (%rbx), %rsi\n",
            "    testb %sil, %sil\n",
            "    je .LBB3\n",
            "    leaq 1(%rbx), %rbx\n",
            "    jmp .LBB1\n",
            ".LBB3:\n",
            "    movq %rbx, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("cmpb $0, (%rbx)"), "{out}");
        assert!(!out.contains("movsbq"), "{out}");
    }

    #[test]
    fn zero_extended_byte_self_test_folds_even_for_a_sign_consumer() {
        // `movzbl` + `testq` is the SF-divergent shape (bit 63 = 0 vs the
        // byte's bit 7), but `testb` after the SAME load is flag-exact, so
        // a downstream `js` cannot distinguish it from `cmpb $0`.
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movzbl (%rbx), %esi\n",
            "    testb %sil, %sil\n",
            "    je .LBB3\n",
            "    js .LBB4\n",
            "    movl $1, %eax\n",
            "    ret\n",
            ".LBB3:\n",
            ".LBB4:\n",
            "    xorl %eax, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("cmpb $0, (%rbx)"), "{out}");
        assert!(!out.contains("movzbl (%rbx)"), "{out}");
    }

    #[test]
    fn byte_self_test_folds_across_pure_register_staging() {
        // The sieve count loop: the count pre-increment (`leal 1(%r10)`)
        // stages between the load and the `testb`.  mov/lea staging touches
        // neither flags nor memory nor the loaded family, so the compare
        // slides past it.
        let asm = concat!(
            "foo:\n",
            ".cfi_startproc\n",
            ".LBB1:\n",
            "    movsbq (%r11,%r8), %rdi\n",
            "    leal 1(%r10), %esi\n",
            "    testb %dil, %dil\n",
            "    cmovnel %esi, %r10d\n",
            "    addq $1, %r8\n",
            "    cmpq $100, %r8\n",
            "    jle .LBB1\n",
            "    movl %r10d, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        let out = run_fold(asm);
        assert!(out.contains("cmpb $0, (%r11,%r8)"), "{out}");
        assert!(!out.contains("movsbq"), "{out}");
        assert!(out.contains("cmovnel %esi, %r10d"), "{out}");
        // The full pipeline additionally consumes the folded memory test in
        // the carry-count peephole. Keep the isolated pass contract above.
        let final_out = run(asm);
        assert!(final_out.contains("cmpb $1, (%r11,%r8)"), "{final_out}");
        assert!(final_out.contains("sbbl $-1, %r10d"), "{final_out}");
        assert!(!final_out.contains("movsbq"), "{final_out}");
    }

    #[test]
    fn staged_write_to_the_load_base_blocks_the_fold_in_isolation() {
        // The audit's exact F2 shape, pinned against the PASS in isolation:
        // the full pipeline happens to block the `movq`-to-callee-saved
        // staging through an unrelated rewrite, which must not be what
        // soundness rests on.
        let out = run_fold(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            ".LBB1:\n",
            "    movsbq (%rbx), %rsi\n",
            "    movq %rcx, %rbx\n",
            "    testb %sil, %sil\n",
            "    je .LBB3\n",
            "    leaq 1(%rbx), %rbx\n",
            "    jmp .LBB1\n",
            ".LBB3:\n",
            "    movq %rbx, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("movsbq"), "fold must not fire: {out}");
        assert!(!out.contains("cmpb $0, (%rbx)"), "{out}");
    }

    #[test]
    fn staged_lea_write_to_the_load_base_blocks_the_fold() {
        // The lea form: `leaq 8(%rcx), %rbx` rewrites the base between the
        // load and the test; the folded compare reads the NEW base.
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            ".LBB1:\n",
            "    movsbq (%rbx), %rsi\n",
            "    leaq 8(%rcx), %rbx\n",
            "    testb %sil, %sil\n",
            "    je .LBB3\n",
            "    leaq 1(%rbx), %rbx\n",
            "    jmp .LBB1\n",
            ".LBB3:\n",
            "    movq %rbx, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("movsbq"), "fold must not fire: {out}");
        assert!(!out.contains("cmpb $0, (%rbx)"), "{out}");
    }

    #[test]
    fn staged_write_to_the_load_index_blocks_the_fold() {
        // The same hole through the INDEX register of a SIB address: the
        // staging lea writes %r8 (index), so the folded compare would read
        // (%rbx,%r8) with the NEW index.
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            ".LBB1:\n",
            "    movsbq (%rbx,%r8), %rsi\n",
            "    leaq 0(,%r9,8), %r8\n",
            "    testb %sil, %sil\n",
            "    je .LBB3\n",
            "    leaq 1(%rbx), %rbx\n",
            "    jmp .LBB1\n",
            ".LBB3:\n",
            "    movq %rbx, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("movsbq"), "fold must not fire: {out}");
        assert!(!out.contains("cmpb $0, (%rbx,%r8)"), "{out}");
    }

    #[test]
    fn dest_in_address_self_test_still_folds() {
        // Positive control for the address-family guard: a load whose
        // DESTINATION also names the address (`movsbq (%rsi), %rsi`) folds
        // soundly when the value is dead after the test — deleting the load
        // keeps %rsi at its pre-load value, which IS the address, and the
        // loaded-family mask already forbids every staging write to it.
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            ".LBB1:\n",
            "    movsbq (%rsi), %rsi\n",
            "    testb %sil, %sil\n",
            "    je .LBB3\n",
            "    movl $1, %eax\n",
            "    ret\n",
            ".LBB3:\n",
            "    xorl %eax, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("cmpb $0, (%rsi)"), "fold must fire: {out}");
        assert!(!out.contains("movsbq"), "{out}");
    }

    #[test]
    fn width_matched_fold_does_not_cross_a_whole_flags_reader() {
        // F3 (audit of PR #607): `cmp $0, mem` DEFINES AF (a subtraction
        // from zero never borrows, so AF=0) while `test` leaves AF carrying
        // whatever the previous writer left.  A whole-flags reader (`lahf`,
        // `pushf`, inline asm) between the fold point and the next flag
        // writer therefore observes a different value after the fold.  The
        // width-matched path used to skip the consumer walk entirely — the
        // fold must be vetoed here.
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            ".LBB1:\n",
            "    movl $15, %eax\n",
            "    addl $1, %eax\n", // nibble carry: AF=1
            "    movsbq (%rbx), %rsi\n",
            "    testb %sil, %sil\n", // AF still 1 (test leaves it)
            "    lahf\n",             // reads every flag incl. AF
            "    movb %ah, %dl\n",
            "    je .LBB3\n",
            "    leaq 1(%rbx), %rbx\n",
            "    jmp .LBB1\n",
            ".LBB3:\n",
            "    movq %rbx, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("movsbq"), "fold must not fire: {out}");
        assert!(!out.contains("cmpb $0, (%rbx)"), "{out}");
    }

    #[test]
    fn width_matched_fold_survives_a_cc_only_consumer() {
        // Positive control for the AF veto: condition-code consumers
        // (`je`/`js`/`cmovne`) cannot read AF, so the width-matched fold
        // stays alive under them — even an SF reader, whose value is
        // provably identical at the matched width.
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            ".LBB1:\n",
            "    movsbq (%rbx), %rsi\n",
            "    testb %sil, %sil\n",
            "    jns .LBB4\n",
            "    leaq 1(%rbx), %rbx\n",
            "    jmp .LBB1\n",
            ".LBB4:\n",
            "    movq %rbx, %rax\n",
            "    ret\n",
            ".LBB3:\n",
            "    xorl %eax, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("cmpb $0, (%rbx)"), "fold must fire: {out}");
        assert!(!out.contains("movsbq"), "{out}");
    }

    /// Run ONLY `fold_load_test_into_cmp` and return the surviving lines, so
    /// an assertion is about this pass rather than about whatever the rest
    /// of the pipeline would do to the same input (the full pipeline can
    /// block a shape through an unrelated pass's rewrite, which would make
    /// a soundness test pass for the wrong reason).
    fn run_fold(asm: &str) -> String {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        fold_load_test_into_cmp(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn byte_load_test_is_kept_when_staging_sets_flags() {
        // The intervening `imulq` writes flags; sliding the compare past it
        // would clobber them.  Not staging — the fold refuses.
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movsbq (%rbx), %rsi\n",
            "    imulq %r9, %r10\n",
            "    testb %sil, %sil\n",
            "    je .LBB3\n",
            "    movq %r10, %rax\n",
            "    ret\n",
            ".LBB3:\n",
            "    xorl %eax, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("movsbq (%rbx), %rsi"), "{out}");
        assert!(!out.contains("cmpb $0"), "{out}");
    }

    #[test]
    fn byte_load_test_is_kept_when_staging_writes_memory() {
        // The intervening store could overwrite the compared byte.
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movsbq (%rbx), %rsi\n",
            "    movb $0, (%r9)\n",
            "    testb %sil, %sil\n",
            "    je .LBB3\n",
            "    movq %r9, %rax\n",
            "    ret\n",
            ".LBB3:\n",
            "    xorl %eax, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("movsbq (%rbx), %rsi"), "{out}");
        assert!(!out.contains("cmpb $0"), "{out}");
    }

    #[test]
    fn word_self_test_folds_to_a_memory_compare() {
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            ".LBB1:\n",
            "    movswq (%rbx), %rsi\n",
            "    testw %si, %si\n",
            "    je .LBB3\n",
            "    leaq 2(%rbx), %rbx\n",
            "    jmp .LBB1\n",
            ".LBB3:\n",
            "    movq %rbx, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("cmpw $0, (%rbx)"), "{out}");
        assert!(!out.contains("movswq"), "{out}");
    }

    #[test]
    fn accumulator_roundtrip_is_applied_in_place() {
        // `cmpl`/`jne` + the closing `movq %r8, %rax` keep the folded
        // accumulator live: `eliminate_dead_flag_writes` correctly deletes a
        // fold whose result nothing reads, and this test is about the FOLD.
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            ".LBB2:\n",
            "    movq %r8, %rax\n",
            "    xorq %r10, %rax\n",
            "    movq %rax, %r8\n",
            "    addl $1, %ebx\n",
            "    cmpl $4, %ebx\n",
            "    jne .LBB2\n",
            "    movq %r8, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("xorq %r10, %r8"), "{out}");
        assert!(!out.contains("movq %rax, %r8"), "{out}");
    }

    #[test]
    fn thirty_two_bit_accumulator_roundtrip_is_applied_in_place() {
        // `f(call_result) >> 1` reaching the return value in %eax: the 32-bit
        // staging copy, the op and the copy-back are the same round trip at
        // half width, and the matcher used to accept only `movq`.
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            ".LBB2:\n",
            "    movl %eax, %r11d\n",
            "    sarl $1, %r11d\n",
            "    movl %r11d, %eax\n",
            "    addq $8, %rsp\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("sarl $1, %eax"), "{out}");
        assert!(!out.contains("%r11"), "{out}");
    }

    /// `fold_accumulator_roundtrip` alone on `asm`: whether it changed
    /// anything, and the text it left.  (The whole pipeline rewrites these
    /// shapes in other passes too -- it renames a leaf's `%rbp` to a
    /// caller-saved register, for one -- and would hide which pass did
    /// what.)
    fn roundtrip_alone(asm: &str) -> (bool, String) {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        let changed = fold_accumulator_roundtrip(&mut store, &mut infos);
        (changed, store.build_result(|i| infos[i].is_nop()))
    }

    #[test]
    fn a_thirty_two_bit_roundtrip_may_come_back_at_full_width() {
        // `acc = (t ^ acc) - t` in a loop: the subtraction's destination is
        // the accumulator's register, and the emitter copies its left
        // operand in with a `movq`.  A 32-bit operation leaves the upper
        // half of its destination zero, so that `movq` publishes what the
        // in-place `xorl` computes.  (zmm_home_control_flow.c, parade.)
        let (changed, out) = roundtrip_alone(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            ".LBB2:\n",
            "    leal (%r15,%rbx), %edi\n",
            "    movl %ebx, %esi\n",
            "    xorl %edi, %esi\n",
            "    movq %rsi, %rbx\n",
            "    subl %edi, %ebx\n",
            "    addl $1, %r15d\n",
            "    cmpl $20, %r15d\n",
            "    jbe .LBB2\n",
            "    movl %ebx, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(changed, "{out}");
        assert!(out.contains("xorl %edi, %ebx"), "{out}");
        assert!(!out.contains("%esi") && !out.contains("%rsi"), "{out}");
    }

    #[test]
    fn a_sixty_four_bit_roundtrip_never_comes_back_truncated() {
        // The converse: `movl` back behind a 64-bit copy and a 64-bit
        // operation drops the upper half, which the in-place form keeps.
        let (changed, out) = roundtrip_alone(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            ".LBB2:\n",
            "    movq %rbx, %rsi\n",
            "    xorq %rdi, %rsi\n",
            "    movl %esi, %ebx\n",
            "    movq %rbx, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(!changed, "{out}");
        assert!(out.contains("movl %esi, %ebx"), "{out}");
    }

    #[test]
    fn a_full_width_copy_back_into_another_register_is_no_roundtrip() {
        // Same shape, but the `movq` goes somewhere else: nothing to fold.
        let (changed, out) = roundtrip_alone(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            ".LBB2:\n",
            "    movl %ebx, %esi\n",
            "    xorl %edi, %esi\n",
            "    movq %rsi, %r12\n",
            "    leaq (%r12,%rbx), %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(!changed, "{out}");
    }

    #[test]
    fn rbp_as_the_accumulator_needs_no_proof_of_its_role() {
        // The function also adds through `%rbp` (`leal 16(%rbp)`), which
        // the role scan reads as possible frame traffic and answers "not
        // proven".  The round trip folds all the same: the copy-back writes
        // `%rbp` already, and the in-place form leaves the same value.
        let (changed, out) = roundtrip_alone(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    pushq %rbp\n",
            "    movl %edi, %ebp\n",
            "    leal 16(%rbp), %r8d\n",
            ".LBB2:\n",
            "    movl %ebp, %esi\n",
            "    xorl %r8d, %esi\n",
            "    movq %rsi, %rbp\n",
            "    addl $1, %r8d\n",
            "    cmpl $20, %r8d\n",
            "    jbe .LBB2\n",
            "    movl %ebp, %eax\n",
            "    popq %rbp\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(changed, "{out}");
        assert!(out.contains("xorl %r8d, %ebp"), "{out}");
        assert!(!out.contains("%esi") && !out.contains("%rsi"), "{out}");
    }

    #[test]
    fn rbp_as_the_scratch_takes_the_whole_function_proof() {
        // Scratch `%rbp`, accumulator `%rbx`.  Where `%rbp` is the frame
        // pointer the rewrite would stop writing a register the unwinder
        // reads; where the function shows it is an ordinary register (and
        // it is dead after the copy-back) the round trip folds.
        let body = |prologue: &str, epilogue: &str| {
            roundtrip_alone(&format!(
                "foo:\n\
                 .cfi_startproc\n\
                 {prologue}\
                 .LBB2:\n\
                 \x20   movq %rbx, %rbp\n\
                 \x20   xorq %rdi, %rbp\n\
                 \x20   movq %rbp, %rbx\n\
                 \x20   addl $1, %esi\n\
                 \x20   cmpl $4, %esi\n\
                 \x20   jne .LBB2\n\
                 \x20   movq %rbx, %rax\n\
                 {epilogue}\
                 \x20   ret\n\
                 .cfi_endproc\n"
            ))
        };
        let (changed, frame) = body(
            "    pushq %rbp\n    movq %rsp, %rbp\n    movq -8(%rbp), %rbx\n",
            "    leave\n",
        );
        assert!(!changed, "{frame}");
        let (changed, plain) = body("    pushq %rbp\n", "    popq %rbp\n");
        assert!(changed, "{plain}");
        assert!(plain.contains("xorq %rdi, %rbx"), "{plain}");
    }

    #[test]
    fn thirty_two_bit_staging_copy_never_folds_a_sixty_four_bit_op() {
        // `movl` zero-extends into the scratch, so a following 64-bit op reads
        // a value the in-place form does not compute from %rax's high half.
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            ".LBB2:\n",
            "    movl %eax, %r11d\n",
            "    sarq $1, %r11\n",
            "    movl %r11d, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("sarq $1, %r11"), "{out}");
    }

    #[test]
    fn accumulator_roundtrip_is_kept_when_the_scratch_survives() {
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movq %r8, %rax\n",
            "    xorq %r10, %rax\n",
            "    movq %rax, %r8\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        // %rax is the return value: the round-trip must stay.
        assert!(out.contains("%rax"), "{out}");
    }

    #[test]
    fn sib_destination_is_memory_not_a_fake_index_register() {
        // Reduced from gcc.c-torture/execute/20090207-1.c after base-index
        // folding. A raw last-comma split saw `%r8)` as the destination and
        // deleted this observable store as a dead pure register write.
        //
        // The base-index LEA fold now rewrites the pair first into the
        // canonical SIB store `movl $2, 8(%rsp, %r8)` — the SAME address
        // (rsp + r8 + 8) with the LEA folded away — so accept either the
        // folded or the pre-fold form: the invariant under guard is that the
        // observable SIB-destination store SURVIVES the dead-write pass.
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    leaq 8(%rsp), %rcx\n",
            "    movl $2, (%rcx, %r8)\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        let store_survives =
            out.contains("movl $2, 8(%rsp, %r8)") || out.contains("movl $2, (%rcx, %r8)");
        assert!(store_survives, "observable SIB store deleted: {out}");
    }

    #[test]
    fn leftover_staging_movq_before_popcnt_is_deleted() {
        // Acc-path unary used to emit `movq %rdi, %rax; popcntl %edi, %eax`.
        // popcntl writes eax without reading it, so the staging movq is dead.
        let out = run(concat!(
            "popcount32:\n",
            ".cfi_startproc\n",
            "    movq %rdi, %rax\n",
            "    popcntl %edi, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(!out.contains("movq %rdi, %rax"), "{out}");
        assert!(out.contains("popcntl %edi, %eax"), "{out}");
    }

    #[test]
    fn leftover_staging_movq_before_lzcnt_is_deleted() {
        let out = run(concat!(
            "clz32:\n",
            ".cfi_startproc\n",
            "    movq %rdi, %rax\n",
            "    lzcntl %edi, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(!out.contains("movq %rdi, %rax"), "{out}");
        assert!(out.contains("lzcntl %edi, %eax"), "{out}");
    }

    #[test]
    fn dead_scaled_lea_is_deleted() {
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            ".LBB2:\n",
            "    leaq 0(,%rbx,4), %rdi\n",
            "    movl (%rsi,%rbx,4), %eax\n",
            "    bswapl %eax\n",
            "    movl %eax, (%rsi,%rbx,4)\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(!out.contains("leaq 0(,%rbx,4)"), "{out}");
        // The subject is the dead scaled `lea`; the load/swap pair is the
        // witness that the value still reaches its store.  `movbe_fuse` (phase
        // 7a, earlier in the pipeline) may legally consume that pair into one
        // instruction, so both spellings of the swap are accepted.
        assert!(
            out.contains("bswapl %eax") || out.contains("movbel (%rsi,%rbx,4), %eax"),
            "{out}"
        );
        assert!(out.contains("movl %eax, (%rsi,%rbx,4)"), "{out}");
    }

    #[test]
    fn dead_address_chain_through_plain_gpr_rbp_is_retired() {
        // This is the orphaned SIB-address shape in zlib-ng's insertion loop:
        // the store uses (%rdx,%rbx,2), not the separately staged rbp address.
        // The add's flags die at the loop-varying sub before any consumer.
        let out = run_dead_write_fixpoint(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    pushq %rbx\n",
            ".cfi_def_cfa_offset 16\n",
            ".cfi_offset %rbx, -16\n",
            "    pushq %r14\n",
            ".cfi_def_cfa_offset 24\n",
            ".cfi_offset %r14, -24\n",
            "    pushq %rbp\n",
            ".cfi_def_cfa_offset 32\n",
            ".cfi_offset %rbp, -32\n",
            "    xorl %edi, %edi\n",
            ".L1:\n",
            "    movzwl %r10w, %ebx\n",
            "    andl $16383, %ebx\n",
            "    movl %ebx, %r14d\n",
            "    addq %r14, %r14\n",
            "    leaq (%rdx, %r14), %rbp\n",
            "    movw %r11w, (%rdx, %rbx, 2)\n",
            "    subl $1, %r8d\n",
            "    addl $1, %edi\n",
            "    cmpl $4, %edi\n",
            "    jne .L1\n",
            "    popq %rbp\n",
            ".cfi_def_cfa_offset 24\n",
            "    popq %r14\n",
            ".cfi_def_cfa_offset 16\n",
            "    popq %rbx\n",
            ".cfi_def_cfa_offset 8\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(!out.contains("leaq (%rdx, %r14), %rbp"), "{out}");
        assert!(!out.contains("addq %r14, %r14"), "{out}");
        assert!(!out.contains("movl %ebx, %r14d"), "{out}");
        assert!(out.contains("movw %r11w, (%rdx, %rbx, 2)"), "{out}");
        assert!(out.contains("andl $16383, %ebx"), "{out}");
    }

    #[test]
    fn frame_pointer_rbp_is_not_admitted_to_dead_write_cleanup() {
        // The role gate is deliberately function-wide.  Even a locally dead
        // rbp write stays untouched once rbp carries the frame/CFA contract.
        let out = run_dead_write_fixpoint(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    pushq %rbp\n",
            ".cfi_def_cfa_offset 16\n",
            ".cfi_offset %rbp, -16\n",
            "    movq %rsp, %rbp\n",
            ".cfi_def_cfa_register 6\n",
            "    leaq (%rsi, %rdi), %rbp\n",
            "    popq %rbp\n",
            ".cfi_def_cfa_offset 8\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("leaq (%rsi, %rdi), %rbp"), "{out}");
    }

    /// A register read only inside an address is a use: the dead-write pass
    /// must keep the LEA that defines it. The pass is run on its own because
    /// the full pipeline now folds this scaled-index temporary into the
    /// load (`fold_scaled_index_temp_into_mem`), which removes the LEA for a
    /// different, correct reason; that end-to-end result is pinned too.
    #[test]
    fn live_lea_is_kept() {
        let asm = concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    leaq 0(,%rbx,4), %rdi\n",
            "    movl (%rsi,%rdi), %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        let store = crate::backend::peephole_common::LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        let lea = (0..store.len())
            .find(|&i| store.get(i).contains("leaq 0(,%rbx,4), %rdi"))
            .expect("fixture LEA");
        eliminate_dead_pure_writes(&store, &mut infos);
        assert!(
            !infos[lea].is_nop(),
            "the address-only read must keep its LEA"
        );

        let out = run(asm);
        assert!(out.contains("movl (%rsi, %rbx, 4), %eax"), "{out}");
        assert!(
            !out.contains("%rdi"),
            "no read of the folded temporary may remain: {out}"
        );
    }

    #[test]
    fn dead_load_is_kept_because_it_may_fault() {
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movl (%rsi), %eax\n",
            "    movl $7, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("movl (%rsi), %eax"), "{out}");
    }

    #[test]
    fn repeated_load_becomes_a_copy() {
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movl (%rsi), %edx\n",
            "    movl (%rdi), %r8d\n",
            "    cmpl %r8d, %edx\n",
            "    jle .LBB2\n",
            "    movl (%rsi), %eax\n",
            "    movl %eax, (%rdi)\n",
            "    ret\n",
            ".LBB2:\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(!out.contains("movl (%rsi), %eax"), "{out}");
    }

    fn fallthrough_predicate(asm: &str, label: &str) -> bool {
        let store = LineStore::new(asm.to_string());
        let infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        let idx = (0..store.len())
            .position(|i| infos[i].trimmed(store.get(i)) == label)
            .expect("label present");
        label_is_fallthrough_only(&store, &infos, idx)
    }

    /// A plain guard label nobody branches to is fallthrough-only.
    #[test]
    fn fallthrough_label_without_predecessors_is_untargeted() {
        let asm = concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movq 200(%rsp), %rax\n",
            "    cmpq %rax, %rdi\n",
            ".Lg:\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        assert!(fallthrough_predicate(asm, ".Lg:"));
    }

    /// Jump-table case labels are reached through an indirect jump whose
    /// targets exist only as `.long/.quad` data references: the predicate
    /// must see those edges (regression: only jump mnemonics were scanned).
    #[test]
    fn jump_table_data_references_make_label_targeted() {
        // PC-relative .long entries (LCCC's switch lowering).
        let asm = concat!(
            "    jmpq *%rdx\n",
            ".section .rodata\n",
            ".Ljt_0:\n",
            "    .long .Lc4 - .Ljt_0\n",
            "    .long .Lc5 - .Ljt_0\n",
            ".section .text,\"ax\",@progbits\n",
            ".Lc4:\n",
            "    ret\n",
            ".Lc5:\n",
            "    ret\n",
        );
        assert!(!fallthrough_predicate(asm, ".Lc4:"));
        assert!(!fallthrough_predicate(asm, ".Lc5:"));

        // Absolute .quad entries.
        let asm2 = concat!(
            "    jmpq *%rdx\n",
            "    .quad .Ld7\n",
            ".Ld7:\n",
            "    ret\n",
        );
        assert!(!fallthrough_predicate(asm2, ".Ld7:"));

        // Token boundaries: a reference to .Lc40 must not flag .Lc4.
        let asm3 = concat!(
            "    jmp .Lc40\n",
            ".Lc4:\n",
            "    ret\n",
            ".Lc40:\n",
            "    ret\n",
        );
        assert!(fallthrough_predicate(asm3, ".Lc4:"));
        assert!(!fallthrough_predicate(asm3, ".Lc40:"));
    }

    #[test]
    fn repeated_load_crosses_a_fallthrough_only_label() {
        let out = run(concat!(
            "swapmax:\n",
            ".cfi_startproc\n",
            "    movl (%rsi), %edx\n",
            "    movl (%rdi), %r8d\n",
            "    cmpl %r8d, %edx\n",
            "    jle .LBB2\n",
            ".LBB1:\n",
            "    movl (%rsi), %eax\n",
            "    movl %eax, (%rdi)\n",
            "    movl %r8d, (%rsi)\n",
            ".LBB2:\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(!out.contains("movl (%rsi), %eax"), "{out}");
    }

    #[test]
    fn repeated_load_after_a_store_is_kept() {
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movl (%rsi), %edx\n",
            "    movl %ecx, (%rdi)\n",
            "    movl (%rsi), %eax\n",
            "    addl %edx, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("movl (%rsi), %eax"), "{out}");
    }

    #[test]
    fn repeated_load_across_a_join_label_is_kept() {
        // `.LBB7` is a real join point (something branches to it), so a store
        // on the other path may have changed the memory.
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movl (%rsi), %edx\n",
            "    cmpl $3, %edx\n",
            "    jne .LBB7\n",
            "    movl $0, (%rsi)\n",
            ".LBB7:\n",
            "    movl (%rsi), %eax\n",
            "    addl %edx, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("movl (%rsi), %eax"), "{out}");
    }

    #[test]
    fn repeated_sign_extending_load_uses_movq_to_preserve_upper_bits() {
        // Regression for the v6 miscompile: `movsbq (%rbx), %rdx` followed
        // by `movsbq (%rbx), %rax` was rewritten to `movl %edx, %eax`, which
        // zero-extends the upper 32 bits and destroys the sign extension.
        // For a byte 0x80 the original produced %rax = 0xFFFFFFFFFFFFFF80
        // and the rewrite produced %rax = 0x00000000FFFFFF80 — a miscompile
        // whenever the second load's 64-bit value was consumed.
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movsbq (%rbx), %rdx\n",
            "    addq %rdx, %r9\n",
            "    movsbq (%rbx), %rax\n",
            "    addq %rax, %r9\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        // Either the second load is kept (safest), or the substitution
        // uses `movq` to copy the full 64-bit sign-extended value.
        // It MUST NOT become `movl %edx, %eax` (the v6 bug).
        assert!(
            out.contains("movsbq (%rbx), %rax") || out.contains("movq %rdx, %rax"),
            "{out}"
        );
        assert!(!out.contains("movl %edx, %eax"), "{out}");
    }

    #[test]
    fn repeated_movslq_load_uses_movq() {
        // Same shape for the 32-bit -> 64-bit sign extension.
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movslq (%rbx), %rdx\n",
            "    addq %rdx, %r9\n",
            "    movslq (%rbx), %rax\n",
            "    addq %rax, %r9\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(
            out.contains("movslq (%rbx), %rax") || out.contains("movq %rdx, %rax"),
            "{out}"
        );
        assert!(!out.contains("movl %edx, %eax"), "{out}");
    }

    #[test]
    fn repeated_movzbl_load_still_uses_movl() {
        // `return_home` may legitimately fuse the surviving copy into the
        // return register afterwards; pin the dead-write decision alone.
        let _skip = super::super::test_skips::skip_passes(&["return_home"]);
        // Zero-extending loads to 32 bits keep using `movl` — the upper
        // 32 bits of the family are zero in both the load and the copy.
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movzbl (%rbx), %edx\n",
            "    addl %edx, %r9d\n",
            "    movzbl (%rbx), %eax\n",
            "    addl %eax, %r9d\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("movl %edx, %eax"), "{out}");
    }

    // ── accumulator round-trip: compound-source alias guards ──────────────
    //
    // Regression for the dot8 magic-division miscompile: an earlier pass
    // folded the staging copy into the imul source (`imulq $imm, %rax, %rax`
    // after `movq %rsi, %rax`), then the round-trip fold deleted the staging
    // copy while rewriting only the DESTINATION — emitting
    // `imulq $imm, %rax, %rsi` reading the now-stale scratch register.

    #[test]
    fn acc_roundtrip_rewrites_compound_src_mentioning_scratch() {
        // Direct drive of the pass (end-to-end runs may legitimately
        // pre-rewrite the staging copy elsewhere): the 3-operand imul names
        // the scratch register in its compound source; the fold must move
        // that mention onto the accumulator together with the destination.
        let asm = concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movslq %edi, %rsi\n",
            "    movq %rsi, %r11\n",
            "    imulq $1717986919, %r11, %r11\n",
            "    movq %r11, %rsi\n",
            "    sarq $33, %rsi\n",
            "    movq %rsi, (%rdx)\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        assert!(fold_accumulator_roundtrip(&mut store, &mut infos));
        let out = store.build_result(|i| infos[i].is_nop());
        assert!(
            out.contains("imulq $1717986919, %rsi, %rsi"),
            "expected in-place fold with rewritten src: {out}"
        );
        assert!(
            !out.contains("imulq $1717986919, %r11, %rsi"),
            "stale-scratch miscompile: {out}"
        );
        // The staging copies are gone.
        assert!(!out.contains("movq %rsi, %r11"), "{out}");
        assert!(!out.contains("movq %r11, %rsi"), "{out}");
    }

    #[test]
    fn acc_roundtrip_never_reads_stale_scratch_when_src_mentions_acc() {
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movslq %edi, %rsi\n",
            "    movq %rsi, %rax\n",
            "    imulq $1717986919, %rsi, %rax\n",
            "    movq %rax, %rsi\n",
            "    sarq $33, %rsi\n",
            "    movq %rsi, (%rdx)\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        // Whatever combination of folds fires, the imul must never end up
        // reading %rax as its source with %rsi as destination: %rax does not
        // hold the multiplicand once the staging copy is deleted.
        assert!(
            !out.contains("imulq $1717986919, %rax, %rsi"),
            "stale-scratch miscompile: {out}"
        );
    }

    // ── indexed-address store detection ─────────────────────────────────────
    //
    // `rfind(',')` locates the SIB comma inside `(%base,%index)`, so the
    // "does this line write memory?" guard answered FALSE for every store
    // through an indexed address. That let `reuse_redundant_loads` replace a
    // post-store reload with a copy of the pre-store value — the miscompile
    // behind tests/regression/pic_indexed_store_static_global.c.

    #[test]
    fn clzero_is_an_implicit_memory_writer() {
        assert!(line_writes_memory("clzero"));
        assert!(line_writes_memory("clzero # aligned line through rax"));
    }

    #[test]
    fn clzero_implicit_address_setup_survives_the_full_pipeline() {
        assert_ne!(classify_line("clzero").reg_refs & 1, 0, "implicit rax read");
        let out = run(&frame(
            "    movq %rdi, %rax\n    clzero\n    movq (%rdi), %rax\n",
        ));
        assert!(
            out.contains("movq %rdi, %rax"),
            "lost CLZERO address: {out}"
        );
    }

    #[test]
    fn clzero_prevents_stale_reload_reuse_directly_and_in_full_pipeline() {
        let text = frame(
            "    movq (%rdi), %r8\n    movq %rdi, %rax\n    clzero\n    movq (%rdi), %r9\n    addq %r8, %r9\n    movq %r9, %rax\n",
        );
        for out in [run_reuse(&text, ReusePolicy::full()), run(&text)] {
            assert!(
                out.matches("(%rdi)").count() >= 2,
                "reused pre-CLZERO bytes: {out}"
            );
        }
    }

    #[test]
    fn implicit_memory_writers_are_forwarding_barriers() {
        for text in [
            "vmaskmovdqu %xmm0, %xmm1",
            "maskmovdqu %xmm0, %xmm1",
            "maskmovq %mm0, %mm1",
            "movdir64b (%rsi), %rdi",
            "enqcmd (%rsi), %rdi",
            "enqcmds (%rsi), %rdi",
            "clzero",
            "ins",
            "ins # implicit destination",
            "stosb",
            "stosq",
            "rep movsq",
            "insb",
            "insw",
            "insl",
            "xchgq (%rdi), %rax",
            "cmpxchgq (%rdi), %rax",
        ] {
            assert!(line_writes_memory(text), "missed implicit writer {text}");
        }
    }

    #[test]
    fn line_writes_memory_detects_indexed_stores() {
        // The regression itself: the LAST comma is inside the SIB address.
        assert!(line_writes_memory("movb %al, (%r10,%r12)"));
        assert!(line_writes_memory("movq %rax, (%r10,%r12,8)"));
        assert!(line_writes_memory("movl %eax, 16(%rbx,%rcx,4)"));
        assert!(line_writes_memory("movw %ax, -4(%rdi,%rsi)"));
        // Read-modify-write through an indexed address.
        assert!(line_writes_memory("addl %eax, (%rbx,%rcx)"));
        assert!(line_writes_memory("incl (%rbx,%rcx,4)"));
        // Forms that were already classified correctly must stay correct.
        assert!(line_writes_memory("movq %rax, -8(%rbp)"));
        assert!(line_writes_memory("movb %al, (%rdi)"));
        assert!(line_writes_memory("incl (%rax)"));
        assert!(line_writes_memory("lock cmpxchgq %rcx, (%rdx,%r8)"));
        // Loads READ memory: their destination is a register, so the last
        // top-level comma is followed by that register, not by an address.
        assert!(!line_writes_memory("movzbl (%r10,%r12), %edx"));
        assert!(!line_writes_memory("movq 8(%rbx,%rcx,2), %rax"));
        assert!(!line_writes_memory("leaq (%rax,%rcx), %rdx"));
        assert!(!line_writes_memory("movl %eax, %ebx"));
        assert!(!line_writes_memory("cmpq $32, %r8"));
    }

    #[test]
    fn reload_after_indexed_store_is_not_replaced_by_the_stale_load() {
        // Exact shape of the miscompiled s-box swap loop:
        //     t = s[i]; v = s[j]; s[i] = v; s[j] = t; t += s[i];
        // The trailing load of (%r13,%rsi) must survive — the two stores wrote
        // that address, so the pre-store value in %r9d is stale.
        let out = run(concat!(
            "hash_final:\n",
            ".cfi_startproc\n",
            ".LBB1:\n",
            "    movzbl (%r13,%rsi), %r9d\n",
            "    movl %r9d, %ebp\n",
            "    movzbl (%r13,%rdx), %eax\n",
            "    movb %al, (%r13,%rsi)\n",
            "    movb %r9b, (%r13,%rdx)\n",
            "    movzbl (%r13,%rsi), %r10d\n",
            "    movl %ebp, %r8d\n",
            "    addl %r10d, %r8d\n",
            "    addq $1, %r15\n",
            "    cmpq $32, %r15\n",
            "    jb .LBB1\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(
            out.contains("movzbl (%r13,%rsi), %r10d"),
            "post-store reload was replaced by the stale value: {out}"
        );
        assert!(
            !out.contains("movl %r9d, %r10d"),
            "stale-value copy substituted for the reload: {out}"
        );
    }

    #[test]
    fn reuse_still_fires_when_no_store_intervenes() {
        // The optimization must survive the fix: two loads of the same indexed
        // address with nothing writing memory in between are still folded away
        // (into a register copy, which copy-propagation may then absorb).
        let out = run(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movzbl (%r13,%rsi), %r9d\n",
            "    movl %r9d, %ebp\n",
            "    movzbl (%r13,%rsi), %r10d\n",
            "    addl %r10d, %ebp\n",
            "    movl %ebp, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(
            !out.contains("movzbl (%r13,%rsi), %r10d"),
            "redundant load was not eliminated: {out}"
        );
    }

    /// i686: same-destination reload through `%esp` is deleted, mirroring
    /// `same_destination_reload_is_deleted`.
    #[test]
    fn i686_same_destination_reload_through_esp_is_deleted() {
        let out = run_reuse(
            &frame("    movl 12(%esp), %eax\n    movl %edx, %esi\n    movl 12(%esp), %eax\n"),
            ReusePolicy::full(),
        );
        assert_eq!(
            slot_refs(&out, "12(%esp)"),
            1,
            "second same-dst reload must go:\n{out}"
        );
    }

    /// i686: a store to a disjoint `%esp` slot does not break reuse.
    #[test]
    fn i686_store_to_a_different_esp_slot_does_not_break_reuse() {
        let body = "    movl 12(%esp), %eax\n    movl %edx, 24(%esp)\n    movl 12(%esp), %ecx\n";
        let out = run_reuse(&frame(body), ReusePolicy::full());
        assert!(
            out.contains("movl %eax, %ecx"),
            "must forward from the register:\n{out}"
        );
        assert_eq!(slot_refs(&out, "12(%esp)"), 1, "only one slot read:\n{out}");
    }

    /// i686: a dword store at 14 overlaps the cached dword at [12,16).
    #[test]
    fn i686_overlapping_esp_store_breaks_reuse() {
        let body = "    movl 12(%esp), %eax\n    movl %edx, 14(%esp)\n    movl 12(%esp), %ecx\n";
        let out = run_reuse(&frame(body), ReusePolicy::full());
        assert_eq!(
            slot_refs(&out, "12(%esp)"),
            2,
            "overlap must keep both reads:\n{out}"
        );
    }

    /// i686: `%esp` movement ends the scan. This is the barrier staging
    /// windows rely on: `subl $N, %esp` writes family 4, so no cached slot
    /// survives it.
    #[test]
    fn i686_esp_movement_breaks_reuse() {
        let body = "    movl 12(%esp), %eax\n    subl $16, %esp\n    movl 12(%esp), %ecx\n";
        let out = run_reuse(&frame(body), ReusePolicy::full());
        assert_eq!(
            slot_refs(&out, "12(%esp)"),
            2,
            "esp moved: both reads must survive:\n{out}"
        );
    }

    /// i686: push/pop end the scan like any other `%esp` motion.
    #[test]
    fn i686_push_breaks_reuse() {
        let body = "    movl 12(%esp), %eax\n    pushl %ebx\n    movl 12(%esp), %ecx\n";
        let out = run_reuse(&frame(body), ReusePolicy::full());
        assert_eq!(
            slot_refs(&out, "12(%esp)"),
            2,
            "push moved esp: both reads must survive:\n{out}"
        );
    }

    /// i686: `%esp` vs `%ebp` are different bases (families 4/5), not a
    /// provable fixed distance apart here — stays conservative.
    #[test]
    fn i686_esp_vs_ebp_bases_stay_conservative() {
        let body = "    movl 12(%esp), %eax\n    movl %edx, 12(%ebp)\n    movl 12(%esp), %ecx\n";
        let out = run_reuse(&frame(body), ReusePolicy::full());
        assert_eq!(
            slot_refs(&out, "12(%esp)"),
            2,
            "different base: both reads must survive:\n{out}"
        );
    }

    /// i686: disjoint `%ebp` slots forward, mirroring the `%rsp` case.
    #[test]
    fn i686_store_to_a_different_ebp_slot_does_not_break_reuse() {
        let body = "    movl 12(%ebp), %eax\n    movl %edx, 24(%ebp)\n    movl 12(%ebp), %ecx\n";
        let out = run_reuse(&frame(body), ReusePolicy::full());
        assert!(
            out.contains("movl %eax, %ecx"),
            "must forward from the register:\n{out}"
        );
        assert_eq!(slot_refs(&out, "12(%ebp)"), 1, "only one slot read:\n{out}");
    }

    /// i686: pushes do NOT disturb `%ebp`-relative scans (ebp is stable
    /// across them) — the break above is scoped to `%esp`-cached slots.
    #[test]
    fn i686_push_does_not_break_ebp_cached_reuse() {
        let body = "    movl 12(%ebp), %eax\n    pushl %ebx\n    movl %edx, 24(%ebp)\n    movl 12(%ebp), %ecx\n";
        let out = run_reuse(&frame(body), ReusePolicy::full());
        assert!(
            out.contains("movl %eax, %ecx"),
            "ebp scan must survive the push:\n{out}"
        );
    }

    /// i686: `leave` moves both `%esp` and `%ebp` (effects table), so it
    /// ends any frame-slot scan.
    #[test]
    fn i686_leave_breaks_reuse() {
        let body = "    movl 12(%ebp), %eax\n    leave\n    movl 12(%ebp), %ecx\n";
        let out = run_reuse(&frame(body), ReusePolicy::full());
        assert_eq!(
            slot_refs(&out, "12(%ebp)"),
            2,
            "leave moved the base: both reads must survive:\n{out}"
        );
    }

    /// i686 end-to-end through the FULL pipeline: an `%ebp`-cached reload
    /// separated by a disjoint-slot store survives a `pushl` (ebp is stable
    /// across pushes) and only one slot read remains. (The consumer is a
    /// store on purpose: an arithmetic consumer would let a downstream
    /// load-fold reintroduce the memory operand while deleting an
    /// instruction — a legitimate pre-existing pipeline interaction, but
    /// one that hides this pass's firing.) Guards the integration, not
    /// just the pass in isolation.
    #[test]
    fn i686_ebp_reuse_across_push_end_to_end() {
        let out = run(concat!(
            "f:\n",
            ".cfi_startproc\n",
            "    pushl %ebp\n",
            "    movl %esp, %ebp\n",
            "    movl 12(%ebp), %eax\n",
            "    pushl %ebx\n",
            "    movl %edx, 24(%ebp)\n",
            "    movl 12(%ebp), %ecx\n",
            "    movl %ecx, 4(%esp)\n",
            "    popl %ebx\n",
            "    popl %ebp\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert_eq!(
            slot_refs(&out, "12(%ebp)"),
            1,
            "full pipeline must eliminate the second slot read:\n{out}"
        );
    }

    #[cfg(test)]
    mod redteam_repro_dw {
        //! Red-team repros for the load-test fold extensions (Agent-B audit).
        //! Each test asserts CORRECT behavior: refusal-pins must PASS on base
        //! (feature absent) and on fixed code, and FAIL on the buggy revision.
        use super::super::super::peephole_optimize;

        fn run(asm: &str) -> String {
            peephole_optimize(asm.to_string())
        }

        #[test]
        fn staging_address_write_refuses_load_test_fold() {
            // The compare is emitted at the TEST site. Staging that redefines
            // the load's ADDRESS base (%rbx) between load and test changes what
            // `(%rbx)` means — folding would compare the NEW address's byte
            // against semantics computed from the OLD one. The fold must refuse.
            let out = run(concat!(
                "foo:\n",
                ".cfi_startproc\n",
                ".LBB1:\n",
                "    movsbq (%rbx), %rsi\n",
                "    movq %rax, %rbx\n",
                "    testb %sil, %sil\n",
                "    je .LBB3\n",
                "    movq %r9, %rax\n",
                "    ret\n",
                ".LBB3:\n",
                "    xorl %eax, %eax\n",
                "    ret\n",
                ".cfi_endproc\n",
            ));
            assert!(
                !out.contains("cmpb $0"),
                "fold must refuse address-write staging: {out}"
            );
        }

        /// The step law at the pass that the directive-step guard exists for.
        /// `fold_accumulator_roundtrip` looks from the staging copy to the RMW
        /// through a `next_real` walk; when that walk tested `kind
        /// != LineKind::Directive` it stepped over *any* directive, and a `.byte`
        /// in a function body is machine code -- here a `cmc`, which the folded
        /// `addq` would jump over and change the flags the data depends on.
        /// Asserted in both directions so neither a permissive nor a paranoid
        /// rewrite of the walk can pass by accident: an inert directive must not
        /// veto the fold either.
        /// The step law at the pass the directive-step guard exists for.
        /// `fold_accumulator_roundtrip` finds the RMW with a `next_real` walk; a
        /// walk that tests `kind != LineKind::Directive` steps over *any*
        /// directive -- but a `.byte` in a function body is machine code, here a
        /// `cmc`, whose flags the folded `xorq` would jump over.  Asserted in both
        /// directions: an opacity-free directive must not veto the fold either,
        /// which is what keeps this from being a test of paranoia.
        #[test]
        fn fold_accumulator_roundtrip_neither_crosses_data_nor_balks_at_bookkeeping() {
            let body = |directive: &str| {
                run(&format!(
                    "foo:\n\
                     .cfi_startproc\n\
                     .LBB2:\n\
                     \x20   movq %r8, %rax\n\
                     \x20   {directive}\n\
                     \x20   xorq %r10, %rax\n\
                     \x20   movq %rax, %r8\n\
                     \x20   addl $1, %ebx\n\
                     \x20   cmpl $4, %ebx\n\
                     \x20   jne .LBB2\n\
                     \x20   movq %r8, %rax\n\
                     \x20   ret\n\
                     .cfi_endproc\n"
                ))
            };
            let data = body("    .byte 0xf5");
            assert!(
                !data.contains("xorq %r10, %r8"),
                "the fold must not step over emitted data:\n{data}"
            );
            assert!(
                data.contains("movq %rax, %r8"),
                "the round trip survives intact when data is in the way:\n{data}"
            );
            assert!(
                data.contains(".byte 0xf5"),
                "and the data itself must not be moved or deleted:\n{data}"
            );
            let bookkeeping = body("    .cfi_adjust_cfa_offset 8");
            assert!(
                bookkeeping.contains("xorq %r10, %r8"),
                "an opacity-free directive must not veto the fold:\n{bookkeeping}"
            );
        }

        #[test]
        fn staging_lea_bump_of_address_base_refuses_fold() {
            // Same address-write hazard in LEA form: `leaq 1(%rbx), %rbx`
            // redefines the base; sliding the compare past it tests *(p+1).
            let out = run(concat!(
                "foo:\n",
                ".cfi_startproc\n",
                ".LBB1:\n",
                "    movsbq (%rbx), %rsi\n",
                "    leaq 1(%rbx), %rbx\n",
                "    testb %sil, %sil\n",
                "    je .LBB3\n",
                "    movq %rbx, %rax\n",
                "    ret\n",
                ".LBB3:\n",
                "    xorl %eax, %eax\n",
                "    ret\n",
                ".cfi_endproc\n",
            ));
            assert!(
                !out.contains("cmpb $0"),
                "fold must refuse lea-bump staging: {out}"
            );
        }

        #[test]
        fn staging_disjoint_still_folds_to_a_memory_compare() {
            // Positive control: staging on a family disjoint from BOTH the
            // loaded value and the address must still fold (the feature works).
            let out = run(concat!(
                "foo:\n",
                ".cfi_startproc\n",
                ".LBB1:\n",
                "    movsbq (%rbx), %rsi\n",
                "    movq %rax, %rcx\n",
                "    testb %sil, %sil\n",
                "    je .LBB3\n",
                "    movq %r9, %rax\n",
                "    ret\n",
                ".LBB3:\n",
                "    xorl %eax, %eax\n",
                "    ret\n",
                ".cfi_endproc\n",
            ));
            assert!(
                out.contains("cmpb $0, (%rbx)"),
                "disjoint staging must fold: {out}"
            );
        }

        #[test]
        fn high_byte_self_test_refuses_load_test_fold() {
            // `testb %ah, %ah` tests bits 8..15 (sign-extension bits under
            // movsbq), NOT the loaded memory byte — folding to `cmpb $0, mem`
            // compares the wrong value. The fold must refuse high-byte tests.
            let out = run(concat!(
                "foo:\n",
                ".cfi_startproc\n",
                ".LBB1:\n",
                "    movsbq (%rbx), %rax\n",
                "    testb %ah, %ah\n",
                "    je .LBB3\n",
                "    movq %r9, %rax\n",
                "    ret\n",
                ".LBB3:\n",
                "    xorl %eax, %eax\n",
                "    ret\n",
                ".cfi_endproc\n",
            ));
            assert!(
                !out.contains("cmpb $0"),
                "fold must refuse %ah self-test: {out}"
            );
        }

        #[test]
        fn movslq_relay_survives_imul_middle_read() {
            // The relay feeds an NDD-middle read: `imull $26, %eax, %eax`
            // reads %eax as its MIDDLE (source) operand. Retargeting the
            // movslq to %r14 and deleting the relay leaves the imul reading
            // a never-written register. The relay must survive; `addq %rax,
            // %r14` keeps the imul live so this is about the relay pass, not
            // about dead-code elimination.
            let out = run(concat!(
                "f:\n",
                ".cfi_startproc\n",
                "    movslq %edi, %rax\n",
                "    movq %rax, %r14\n",
                "    imull $26, %eax, %eax\n",
                "    addq %rax, %r14\n",
                "    movq %r14, %rax\n",
                "    ret\n",
                ".cfi_endproc\n",
            ));
            assert!(
                out.contains("movq %rax, %r14"),
                "relay feeding an imul middle-read must survive: {out}"
            );
        }
    }

    #[cfg(test)]
    mod redteam_twin64 {
        //! B3-twin: 64-bit copy arm introducing a REX low-byte name next to %ah.
        use super::super::super::peephole_optimize;

        #[test]
        fn wide_prop_refuses_rex_next_to_high_byte() {
            let out = peephole_optimize(
            "f:\n.cfi_startproc\n    movq %r12, %rcx\n    cmpb %cl, %ah\n    sete %al\n    ret\n.cfi_endproc\n"
                .to_string(),
        );
            assert!(
                !out.contains("%r12b"),
                "must not introduce a REX byte next to %ah: {out}"
            );
        }
    }

    #[cfg(test)]
    mod redteam_b1b {
        //! B1b: 16-bit first-operand read invisible to the relay fold's guard.
        use super::super::super::peephole_optimize;

        #[test]
        fn relay_survives_16bit_first_operand_read() {
            let out = peephole_optimize(
            "f:\n.cfi_startproc\n    movslq %edi, %rax\n    movq %rax, %r14\n    movzwl %ax, %eax\n    movl %r14d, (%rbx)\n    ret\n.cfi_endproc\n"
                .to_string(),
        );
            assert!(
                out.contains("movslq %edi, %rax"),
                "movslq must not be retargeted across a 16-bit read: {out}"
            );
        }
    }
}

#[cfg(test)]
mod lazy_label_ref_tests {
    use super::*;

    fn check(cache: &mut LazyLabelRefs, store: &LineStore, infos: &[LineInfo]) {
        let fresh = LabelRefs::build(store, infos);
        for (i, info) in infos.iter().enumerate() {
            if info.kind == LineKind::Label {
                assert_eq!(
                    cache.is_fallthrough_only(store, infos, i),
                    fresh.is_fallthrough_only(store, infos, i),
                    "{}",
                    store.get(i)
                );
            }
        }
    }

    #[test]
    fn incremental_references_match_fresh_scans_after_edits() {
        let mut store = LineStore::new(
            concat!(
                "f:\n",
                ".L1:\n",
                ".L10:\n",
                ".Ldata:\n",
                "je .L1\n",
                "jmp .L10\n",
                ".long .L1-.L1\n",
                "leaq .L10(%rip), %rax\n",
                "ret\n",
            )
            .to_string(),
        );
        let mut infos: Vec<_> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        let mut cache = LazyLabelRefs::default();
        check(&mut cache, &store, &infos);
        cache.replace_line(&mut store, &mut infos[4], 4, "jne .L10".into());
        check(&mut cache, &store, &infos);
        cache.mark_nop(&store, &mut infos[6], 6);
        check(&mut cache, &store, &infos);
        assert!(cache.is_fallthrough_only(&store, &infos, 1));
        infos[7].pinned = true;
        cache.mark_nop(&store, &mut infos[7], 7);
        check(&mut cache, &store, &infos);
        assert!(!infos[7].is_nop());
        infos[7].pinned = false;
        for i in [4, 5, 7] {
            cache.mark_nop(&store, &mut infos[i], i);
        }
        check(&mut cache, &store, &infos);
        assert!(cache.is_fallthrough_only(&store, &infos, 2));
        // Replacing an already deleted line must not decrement it twice.
        cache.replace_line(&mut store, &mut infos[5], 5, "jmp .L1".into());
        check(&mut cache, &store, &infos);
        assert!(!cache.is_fallthrough_only(&store, &infos, 1));
    }

    #[test]
    fn no_index_allocation_without_a_query() {
        let mut store = LineStore::new("f:\nmovq %rax, %rax\nret\n".into());
        let mut infos: Vec<_> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        let mut cache = LazyLabelRefs::default();
        cache.mark_nop(&store, &mut infos[1], 1);
        cache.replace_line(&mut store, &mut infos[1], 1, "xorl %eax, %eax".into());
        assert!(cache.refs.is_none());
    }
}

#[cfg(test)]
mod callee_saved_dead_write_tests {
    use super::super::super::peephole_optimize;
    use super::super::liveness::FileLiveness;
    use super::*;

    #[test]
    fn dead_writes_preserves_callee_saved_writes_before_ret_and_across_self_move() {
        let asm = concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movl $7, %ebx\n",
            "    movq %rbx, %rbx\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        let store = LineStore::new(asm.to_string());
        let infos: Vec<_> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        let lv = FileLiveness::new(&store, &infos);
        assert!(
            !dead_single_write_lv(&lv, &store, &infos, 2, 3),
            "callee-saved write must not be deemed dead across movq %rbx, %rbx + ret"
        );

        let out = peephole_optimize(asm.to_string());
        assert!(
            out.contains("movl $7, %ebx"),
            "standalone write to callee-saved %ebx before ret must survive:\n{out}"
        );
    }

    #[test]
    fn dead_writes_retires_caller_saved_only_when_not_referenced_by_self_move() {
        let with_self_move = concat!(
            "bar:\n",
            ".cfi_startproc\n",
            "    movl $7, %r9d\n",
            "    movq %r9, %r9\n",
            "    movq %r9, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        let store = LineStore::new(with_self_move.to_string());
        let infos: Vec<_> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        let lv = FileLiveness::new(&store, &infos);
        assert!(
            !dead_single_write_lv(&lv, &store, &infos, 2, 9),
            "SelfMove mention must keep caller-saved write live"
        );

        let dead_caller_saved = concat!(
            "baz:\n",
            ".cfi_startproc\n",
            "    movl $7, %r9d\n",
            "    xorl %eax, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        let out = peephole_optimize(dead_caller_saved.to_string());
        assert!(
            !out.contains("movl $7, %r9d"),
            "truly dead caller-saved write should still be eliminated:\n{out}"
        );
    }
}
