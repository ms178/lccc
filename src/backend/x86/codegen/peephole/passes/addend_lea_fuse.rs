//! A constant adjustment of an addend folded into a three-operand LEA.
//!
//! Instruction selection lowers `a + (b - 48)` as an adjustment of the
//! addend followed by a two-operand add, so the constant travels through an
//! ALU op of its own:
//!
//! ```text
//!     movzwl %di, %r8d        ; r8 = zext(ch)
//!     subl   $48, %r8d        ; r8 -= 48           (adjustment)
//!     addl   %r8d, %esi       ; esi += r8         (add)
//! ```
//!
//! The adjustment is the displacement of one LEA that reads both registers
//! and writes the sum:
//!
//! ```text
//!     leal   -48(%r8, %rsi), %esi
//! ```
//!
//! Two shapes are recognised, with `D` the add's other operand:
//!
//! * **S1, addend consumed** — `adj $K, %T; add %T, %D` with `D != T`. The
//!   LEA writes `%D`, so `%T` must be dead afterwards: the un-adjusted value
//!   is never materialised. The liveness proof is the exact CFG solution
//!   [`FileLiveness`] (the same oracle the other deletion passes consult).
//! * **S2, addend in place** — `adj $K, %T; add %D, %T` with `D != T`. The
//!   add overwrites `%T`, so the LEA can too; no liveness fact is needed.
//!
//! # Legality
//!
//! 1. **Exact adjacency**: the adjustment and the add are separated only by
//!    blank and debug-attribution lines; neither is pinned, volatile, or
//!    carries a comment.
//! 2. **Same width, exact spelling**: `sub`/`add` and every register operand
//!    share one width, and each register is spelled with that width's name
//!    (so `%r8d` never pairs with `addq`). Both immediates fit in `imm32`,
//!    and the negated displacement too (`sub $INT_MIN` cannot be encoded).
//! 3. **Registers**: `%rsp` and `%rbp` never take part, as in
//!    [`is_relayable_family`]; the two operands differ, because one SIB
//!    cannot name the same register twice and `add %T,%T` is not an S1/S2
//!    shape.
//! 4. **Flags**: the add writes every arithmetic flag and the LEA writes
//!    none, so the add's flags must be dead on every path ([`flags_dead_after`]).
//!    The adjustment's flags are overwritten by the add with no reader in
//!    between, so they are dead as well.
//! 5. **Value equality**: the LEA reads `%T` and `%D` before writing its
//!    destination, so it computes exactly `T - K + D` (S1) or `T + K + D`
//!    (`add`) — the adjusted value the original pair produced.  The low
//!    `width` bits are the same for every operand width: `lea` truncates the
//!    64-bit sum, and the operands' upper halves never reach those bits.
//!
//! `CCC_PEEPHOLE_SKIP=addend_lea_fuse` disables the pass.

use super::super::types::*;
use super::flag_peepholes::flags_dead_after;
use super::liveness::FileLiveness;
use super::relay_and_lea::{is_relayable_family, plain_gp_operand, split_two_operands};

/// Fuse every eligible adjustment + add pair.  Returns whether the text
/// changed.
pub(super) fn run(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let mut changed = false;
    // Built on the first S1 query and kept exact across the pass: every
    // rewrite below refreshes the function it edited.
    let mut liveness: Option<FileLiveness> = None;
    let mut i = 0;
    while i < infos.len() {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }
        if let Some((add_i, new_lea)) = fuse_pair(store, infos, i, &mut liveness) {
            replace_line(store, &mut infos[add_i], add_i, new_lea);
            mark_nop(&mut infos[i]);
            if let Some(lv) = liveness.as_mut() {
                lv.refresh_at(store, infos, add_i);
            }
            changed = true;
            i = add_i + 1;
            continue;
        }
        i += 1;
    }
    changed
}

/// Operand width of the pair: `l` (32-bit) or `q` (64-bit).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Width {
    L,
    Q,
}

impl Width {
    fn suffix(self) -> char {
        match self {
            Width::L => 'l',
            Width::Q => 'q',
        }
    }

    /// The spelling of family `fam` at this width (`%r8d` or `%r8`).
    fn name(self, fam: RegId) -> &'static str {
        match self {
            Width::L => REG_NAMES[1][fam as usize],
            Width::Q => REG_NAMES[0][fam as usize],
        }
    }
}

/// `add{l,q} $K, %reg` / `sub{l,q} $K, %reg` → `(width, signed delta, reg)`
/// where `delta` is the value the register gains (`+K` for add, `-K` for
/// sub).  `None` for anything else, including a non-immediate source,
/// a memory operand, or `K` outside `imm32`.
fn parse_adjust(line: &str) -> Option<(Width, i64, &str)> {
    let (mnem, rest) = line.split_once(char::is_whitespace)?;
    let (negate, width) = match mnem {
        "addl" => (false, Width::L),
        "addq" => (false, Width::Q),
        "subl" => (true, Width::L),
        "subq" => (true, Width::Q),
        _ => return None,
    };
    let (src, dst) = split_two_operands(rest)?;
    let imm = src.strip_prefix('$')?;
    let k: i64 = imm.parse().ok()?;
    i32::try_from(k).ok()?; // the immediate is imm32 in both widths
    let delta = if negate { k.checked_neg()? } else { k };
    i32::try_from(delta).ok()?; // the LEA displacement is disp32
    Some((width, delta, dst))
}

/// `add{l,q} SRC, DST` → `(width, SRC, DST)`.
fn parse_add(line: &str) -> Option<(Width, &str, &str)> {
    let (mnem, rest) = line.split_once(char::is_whitespace)?;
    let width = match mnem {
        "addl" => Width::L,
        "addq" => Width::Q,
        _ => return None,
    };
    let (src, dst) = split_two_operands(rest)?;
    Some((width, src, dst))
}

/// A plain GP register spelled exactly at `width`, relayable as a LEA
/// operand.  Returns its family.
fn width_reg(text: &str, width: Width) -> Option<RegId> {
    let fam = plain_gp_operand(text)?;
    if !is_relayable_family(fam) || text != width.name(fam) {
        return None;
    }
    Some(fam)
}

/// Detect the pair anchored at the adjustment on line `adj_i`.  Returns the
/// add's line index and the fused LEA text.
fn fuse_pair(
    store: &LineStore,
    infos: &[LineInfo],
    adj_i: usize,
    liveness: &mut Option<FileLiveness>,
) -> Option<(usize, String)> {
    if infos[adj_i].pinned || infos[adj_i].volatile_access {
        return None;
    }
    let raw = store.get(adj_i);
    if raw.contains('#') {
        return None;
    }
    let adj = infos[adj_i].trimmed(raw);
    let (width, delta, adj_reg) = parse_adjust(adj)?;
    let t_fam = width_reg(adj_reg, width)?;

    // Next real instruction: blank/debug lines may interleave, nothing else.
    let mut add_i = adj_i + 1;
    while add_i < infos.len() && infos[add_i].is_steppable() {
        add_i += 1;
    }
    if add_i >= infos.len() || infos[add_i].pinned || infos[add_i].volatile_access {
        return None;
    }
    let raw_add = store.get(add_i);
    if raw_add.contains('#') {
        return None;
    }
    let add = infos[add_i].trimmed(raw_add);
    let (add_width, src, dst) = parse_add(add)?;
    if add_width != width {
        return None;
    }

    // Choose the shape from which operand of the add is the adjusted register.
    let (lea_dst, index_text, consumes_addend) = if src == adj_reg {
        // S1: `add %T, %D` — the sum lands in D.
        (dst, dst, true)
    } else if dst == adj_reg {
        // S2: `add %D, %T` — the sum lands back in T.
        (dst, src, false)
    } else {
        return None;
    };
    let d_fam = width_reg(index_text, width)?;
    if d_fam == t_fam {
        return None; // `add %T,%T` is not a two-register sum
    }
    width_reg(lea_dst, width)?;

    if consumes_addend {
        // The un-adjusted value must be dead after the add on every path.
        // `Some(false)` is the only answer that licenses the deletion; an
        // unanalysable function (`None`) declines.
        let lv = liveness.get_or_insert_with(|| FileLiveness::new(store, infos));
        if lv.live_after(add_i, t_fam) != Some(false) {
            return None;
        }
    }
    // The add's flags die on every path; the adjustment's die with them.
    if !flags_dead_after(store, infos, add_i + 1) {
        return None;
    }
    if !all_editable(infos, &[adj_i, add_i]) {
        return None;
    }

    // Base = the adjusted register (read as the value the adjustment left
    // behind, which is what it holds now because the adjustment is deleted
    // and the register is unchanged until the LEA).  Index = the other
    // operand.  Both are spelled 64-bit as SIB operands.
    let base64 = REG_NAMES[0][t_fam as usize];
    let index64 = REG_NAMES[0][d_fam as usize];
    let address = if delta == 0 {
        format!("({base64}, {index64})")
    } else {
        format!("{delta}({base64}, {index64})")
    };
    let suffix = width.suffix();
    Some((add_i, format!("    lea{suffix} {address}, {lea_dst}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_fuse(asm: &str) -> String {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        run(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn frame(body: &str) -> String {
        format!("f:\n.cfi_startproc\n{body}.cfi_endproc\n")
    }

    #[test]
    fn the_parse_wide_shape_fuses_with_a_negative_displacement() {
        let out = run_fuse(&frame(concat!(
            "    movzwl %di, %r8d\n",
            "    subl $48, %r8d\n",
            "    addl %r8d, %esi\n",
            "    cmpw $10, %dx\n",
            "    ret\n",
        )));
        assert!(out.contains("leal -48(%r8, %rsi), %esi"), "{out}");
        assert!(!out.contains("subl"), "{out}");
        assert!(!out.contains("addl"), "{out}");
    }

    #[test]
    fn an_add_adjustment_fuses_with_a_positive_displacement() {
        let out = run_fuse(&frame(concat!(
            "    addq $24, %r9\n",
            "    addq %r9, %rax\n",
            "    ret\n",
        )));
        assert!(out.contains("leaq 24(%r9, %rax), %rax"), "{out}");
    }

    #[test]
    fn an_addend_consumed_into_a_new_register_fuses_as_s1() {
        // %r8 dies at the return; the sum lands in %rsi.
        let out = run_fuse(&frame(concat!(
            "    subq $16, %r8\n",
            "    addq %r8, %rsi\n",
            "    ret\n",
        )));
        assert!(out.contains("leaq -16(%r8, %rsi), %rsi"), "{out}");
    }

    #[test]
    fn an_addend_in_place_fuses_as_s2_without_a_liveness_proof() {
        // %rbx is callee-saved and read after the add: S2 overwrites it
        // anyway, so the LEA is still exact.
        let out = run_fuse(&frame(concat!(
            "    subq $16, %rbx\n",
            "    addq %r9, %rbx\n",
            "    movq %rbx, %rax\n",
            "    ret\n",
        )));
        assert!(out.contains("leaq -16(%rbx, %r9), %rbx"), "{out}");
        assert!(!out.contains("subq"), "{out}");
    }

    #[test]
    fn a_zero_adjustment_drops_the_displacement() {
        let out = run_fuse(&frame(concat!(
            "    addl $0, %ecx\n",
            "    addl %edx, %ecx\n",
            "    ret\n",
        )));
        assert!(out.contains("leal (%rcx, %rdx), %ecx"), "{out}");
    }

    #[test]
    fn a_live_addend_in_s1_declines() {
        let out = run_fuse(&frame(concat!(
            "    subl $48, %r8d\n",
            "    addl %r8d, %esi\n",
            "    movl %r8d, %eax\n",
            "    ret\n",
        )));
        assert!(out.contains("subl $48, %r8d"), "{out}");
        assert!(out.contains("addl %r8d, %esi"), "{out}");
    }

    #[test]
    fn a_flag_reader_after_the_add_declines() {
        let out = run_fuse(&frame(concat!(
            "    subl $48, %r8d\n",
            "    addl %r8d, %esi\n",
            "    jc .Lskip\n",
            "    ret\n",
            ".Lskip:\n",
            "    ret\n",
        )));
        assert!(out.contains("subl $48, %r8d"), "{out}");
    }

    #[test]
    fn the_adjustment_and_add_must_be_adjacent() {
        let out = run_fuse(&frame(concat!(
            "    subl $48, %r8d\n",
            "    movl %edi, %eax\n",
            "    addl %r8d, %esi\n",
            "    ret\n",
        )));
        assert!(out.contains("subl $48, %r8d"), "{out}");
        assert!(out.contains("addl %r8d, %esi"), "{out}");
    }

    #[test]
    fn a_width_mismatch_declines() {
        // The 64-bit adjustment cannot fold into a 32-bit add: the upper
        // half of %r8 carries into the adjusted value.
        let out = run_fuse(&frame(concat!(
            "    subq $48, %r8\n",
            "    addl %r8d, %esi\n",
            "    ret\n",
        )));
        assert!(out.contains("subq $48, %r8"), "{out}");
    }

    #[test]
    fn a_register_spelled_at_the_wrong_width_declines() {
        let out = run_fuse(&frame(concat!(
            "    subl $48, %r8d\n",
            "    addl %r8, %esi\n",
            "    ret\n",
        )));
        assert!(out.contains("subl $48, %r8d"), "{out}");
    }

    #[test]
    fn a_same_register_pair_declines() {
        let out = run_fuse(&frame(concat!(
            "    subl $4, %ecx\n",
            "    addl %ecx, %ecx\n",
            "    ret\n",
        )));
        assert!(out.contains("subl $4, %ecx"), "{out}");
    }

    #[test]
    fn rsp_and_rbp_never_take_part() {
        let out = run_fuse(&frame(concat!(
            "    subq $8, %rbp\n",
            "    addq %rbp, %rax\n",
            "    ret\n",
        )));
        assert!(out.contains("subq $8, %rbp"), "{out}");
        let out = run_fuse(&frame(concat!(
            "    subq $8, %rax\n",
            "    addq %rax, %rsp\n",
            "    ret\n",
        )));
        assert!(out.contains("subq $8, %rax"), "{out}");
    }

    #[test]
    fn an_immediate_outside_imm32_declines() {
        // -(-2^31) = 2^31 has no disp32 encoding.
        let out = run_fuse(&frame(concat!(
            "    subq $-2147483648, %r8\n",
            "    addq %r8, %rsi\n",
            "    ret\n",
        )));
        assert!(out.contains("subq $-2147483648, %r8"), "{out}");
        let out = run_fuse(&frame(concat!(
            "    subq $2147483648, %r8\n",
            "    addq %r8, %rsi\n",
            "    ret\n",
        )));
        assert!(out.contains("subq $2147483648, %r8"), "{out}");
    }

    #[test]
    fn a_memory_operand_or_register_source_adjustment_declines() {
        let out = run_fuse(&frame(concat!(
            "    subl %edx, %r8d\n",
            "    addl %r8d, %esi\n",
            "    ret\n",
        )));
        assert!(out.contains("subl %edx, %r8d"), "{out}");
    }

    #[test]
    fn a_pinned_adjustment_declines_without_a_partial_rewrite() {
        let mut store = LineStore::new(frame(concat!(
            "    subl $48, %r8d\n",
            "    addl %r8d, %esi\n",
            "    ret\n",
        )));
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        let adj = (0..store.len())
            .find(|&i| store.get(i).trim_ascii() == "subl $48, %r8d")
            .unwrap();
        infos[adj].pinned = true;
        assert!(!run(&mut store, &mut infos));
        assert_eq!(store.get(adj).trim_ascii(), "subl $48, %r8d");
    }

    #[test]
    fn a_commented_adjustment_declines() {
        let out = run_fuse(&frame(concat!(
            "    subl $48, %r8d # keep\n",
            "    addl %r8d, %esi\n",
            "    ret\n",
        )));
        assert!(out.contains("addl %r8d, %esi"), "{out}");
    }
}
