//! Delete a byte/word TEST that an AND has already answered.
//!
//! ## The same width
//!
//! `andb $1, %al; testb %al, %al` computes the same flags twice: the TEST
//! repeats the AND's own zero test.  Both instructions set SF/ZF/PF
//! identically, clear CF/OF and leave AF undefined, so deleting the TEST
//! is exact.  Exact register spelling matters: AH and AL are not aliases.
//!
//! ## A wider mask
//!
//! The same redundancy appears when the TEST is NARROWER than the AND it
//! follows, which is what a mask test of a narrow operand looks like:
//!
//! ```text
//!     andl $243, %edi        andl $243, %edi
//!     testb %dil, %dil   ->      sete %al        (the AND's ZF is the answer)
//!     sete %al
//! ```
//!
//! The mask has no bit above bit 7, so the AND's result has no bit above
//! bit 7 either, and the AND's zero flag is exactly the byte-wide test's
//! zero flag: "is the operand's low byte zero" is one question, asked
//! twice.
//!
//! The obligations, and why each one is load-bearing:
//!
//!   * the mask must fit in the tested width (`mask < 1 << width`), or the
//!     AND's result would carry bits above it and its zero flag would
//!     answer a different question;
//!   * the AND must be at least as wide as the TEST: a narrower AND leaves
//!     the operand's bits above its own width untouched, so its zero flag
//!     is about more than the TEST asks;
//!   * the TEST must name the AND's own destination at the tested width,
//!     in the canonical spelling (`%dil` is the low byte of `%rdi`; `%ah`
//!     is not the low byte of `%rax`);
//!   * the TEST must be reachable from the AND by straight-line,
//!     flag-neutral work: a copy or an extension between them leaves the
//!     AND's flags standing, so the TEST still asks a question the AND has
//!     answered.  A label or a transfer in the window ends the walk --
//!     the TEST could be reached with other flags;
//!   * that work must not WRITE the AND's destination.  A copy out of the
//!     register leaves the AND's result standing; a copy into it replaces
//!     the value the TEST asks about, and the AND's zero flag would then
//!     answer a different question.  (`movl $5, %edi` between the two is
//!     exactly that.)
//!   * SF must be dead after the TEST, but only when the two forms can
//!     disagree on it.  At the same width they cannot: `andl`'s SF and
//!     `testl`'s are both bit 31 of the same value.  At a narrower width
//!     they can: `andl`'s SF is bit 31 of a result that has no bit above
//!     the tested width, so it is always 0, while `testb`'s SF is bit 7 of
//!     the tested value.  Every other flag is equal by construction, which
//!     is why the proof asks only about SF ([`flags_dead_after_mask`]).
//!
//! The window between the AND and the TEST is bounded: a mask test is a
//! short run of instructions, and an unbounded walk would make the pass
//! quadratic in the file's size.
use super::super::types::*;
use super::flag_peepholes::{F_SF, FlagsEffect, flags_dead_after_mask, flags_effect};
use super::helpers::writes_family;
use super::mask_test::condition_ignores_sf;

/// How many instructions may separate an AND from the TEST it answers.
/// The shapes this rule exists for are two or three instructions long; the
/// bound keeps the pass linear in the file's size.
const MAX_WINDOW: usize = 16;

pub(super) fn run(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let mut changed = false;
    for i in 0..infos.len() {
        if infos[i].is_nop() || infos[i].pinned || infos[i].volatile_access {
            continue;
        }
        let text = infos[i].trimmed(store.get(i));
        let Some((opcode, operands)) = text.split_once(' ') else {
            continue;
        };
        let test = match opcode {
            "andb" | "orb" | "xorb" => "testb",
            "andw" | "orw" | "xorw" => "testw",
            _ => continue,
        };
        if operands.contains(['#', ';', '\n']) {
            continue;
        }
        let Some((_, destination)) = operands.rsplit_once(',') else {
            continue;
        };
        let destination = destination.trim_ascii();
        let valid = if test == "testb" {
            REG_NAMES[3].contains(&destination)
                || ["%ah", "%bh", "%ch", "%dh"].contains(&destination)
        } else {
            REG_NAMES[2].contains(&destination)
        };
        if !valid {
            continue;
        }
        let j = next_non_debug(store, infos, i + 1, infos.len());
        if j == infos.len() || infos[j].volatile_access || !all_editable(infos, &[i, j]) {
            continue;
        }
        if infos[j].trimmed(store.get(j)) != format!("{test} {destination}, {destination}") {
            continue;
        }
        mark_nop(&mut infos[j]);
        changed = true;
    }
    changed | fold_wide_and_test(store, infos)
}

/// The tested width and the family of a `test`'s operand, for the canonical
/// spellings `testb %dil, %dil`, `testw %di, %di`, `testl %edi, %edi` and
/// `testq %rdi, %rdi`.
///
/// The register must be the canonical name of the tested width: `%ah` is
/// not the low byte of `%rax`, and a TEST of `%ah` is a different question
/// from a TEST of `%al`.
fn zero_test_family(t: &str) -> Option<(u32, RegId)> {
    let (suffix, width, row) = if t.starts_with("testb") {
        ("b", 8u32, 3usize)
    } else if t.starts_with("testw") {
        ("w", 16, 2)
    } else if t.starts_with("testl") {
        ("l", 32, 1)
    } else if t.starts_with("testq") {
        ("q", 64, 0)
    } else {
        return None;
    };
    let rest = t.strip_prefix("test")?.strip_prefix(suffix)?;
    let (a, b) = rest.split_once(',')?;
    let (a, b) = (a.trim_ascii(), b.trim_ascii());
    if a != b || !a.starts_with('%') || a.contains('(') {
        return None;
    }
    let fam = register_family_fast(a);
    if fam == REG_NONE || fam > REG_GP_MAX || REG_NAMES[row][fam as usize] != a {
        return None;
    }
    Some((width, fam))
}

/// The mask of an `and{l,q} $imm, %R`, with the width of the AND and the
/// family of its destination.
///
/// The immediate must be a plain non-negative decimal or hexadecimal
/// number.  A negative mask (`andq $-13`) is the 64-bit spelling of an
/// 8-bit one: its bits reach above the operand's width, so it is not a
/// candidate here.
fn and_immediate_mask(t: &str) -> Option<(u32, RegId, u64)> {
    let (rest, width, row) = if let Some(rest) = t.strip_prefix("andl $") {
        (rest, 32u32, 1usize)
    } else if let Some(rest) = t.strip_prefix("andq $") {
        (rest, 64, 0)
    } else {
        return None;
    };
    let (imm, dst) = rest.split_once(',')?;
    let dst = dst.trim_ascii();
    // A memory destination (`andl $255, -8(%rbp)`) masks a slot; there is
    // no register whose value could be left unmasked.  Only a bare register
    // is in scope.
    if !dst.starts_with('%') || dst.contains('(') {
        return None;
    }
    let fam = register_family_fast(dst);
    if fam == REG_NONE || fam > REG_GP_MAX || REG_NAMES[row][fam as usize] != dst {
        return None;
    }
    let imm = imm.trim_ascii();
    let mask = if let Some(hex) = imm.strip_prefix("0x").or_else(|| imm.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()?
    } else {
        imm.parse::<u64>().ok()?
    };
    Some((width, fam, mask))
}

/// Whether a mask of `mask` bits fits in a field of `width` bits.
///
/// The width-64 case is the whole word, where every `u64` mask fits; the
/// shift is not taken there, because `1u64 << 64` overflows.
#[inline]
fn mask_fits(mask: u64, width: u32) -> bool {
    width >= 64 || mask < (1u64 << width)
}

/// The TEST that the AND at `and_idx` has already answered, if there is one.
///
/// The TEST may be separated from the AND by flag-neutral work: a copy or
/// an extension leaves the AND's flags standing, so the TEST still asks a
/// question the AND has answered.  A label or a transfer ends the walk --
/// the TEST could then be reached with flags that are not the AND's.
fn answered_test(
    store: &LineStore,
    infos: &[LineInfo],
    and_idx: usize,
    and_width: u32,
    fam: RegId,
    mask: u64,
) -> Option<(usize, u32)> {
    let mut j = and_idx;
    for _ in 0..MAX_WINDOW {
        j = next_non_debug(store, infos, j + 1, infos.len());
        if j >= infos.len() {
            return None;
        }
        let info = &infos[j];
        if info.pinned || info.volatile_access {
            return None;
        }
        // A label is a join point and a transfer leaves the straight-line
        // path: in both cases the TEST may be reached with other flags.
        if matches!(
            info.kind,
            LineKind::Label
                | LineKind::Jmp
                | LineKind::JmpIndirect
                | LineKind::CondJmp
                | LineKind::Call
                | LineKind::Ret
        ) {
            return None;
        }
        let text = info.trimmed(store.get(j));
        if let Some((test_width, test_fam)) = zero_test_family(text) {
            return (test_fam == fam && test_width <= and_width && mask_fits(mask, test_width))
                .then_some((j, test_width));
        }
        // Not the TEST: only flag-neutral work may separate the two, and
        // that work must not WRITE the AND's destination.  A copy OUT of
        // the register leaves the AND's result standing, so the TEST still
        // asks the question the AND answered; a copy INTO it replaces the
        // value the TEST asks about, and the AND's zero flag would then
        // answer a different question altogether.  (`movl $5, %edi` between
        // the two is exactly that.)
        if flags_effect(text) != FlagsEffect::Neutral {
            return None;
        }
        if writes_family(info, text, fam) || line_writes_gp_family(info, text, fam) {
            return None;
        }
    }
    None
}

/// Delete a TEST that a wider AND has already answered.
fn fold_wide_and_test(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let mut changed = false;
    for i in 0..infos.len() {
        if infos[i].is_nop() || infos[i].pinned || infos[i].volatile_access {
            continue;
        }
        let Some((and_width, fam, mask)) = and_immediate_mask(infos[i].trimmed(store.get(i)))
        else {
            continue;
        };
        // The stack pointer is never a data mask (`andl $255, %rsp` would be
        // a deliberate stack realignment), and a mask of the frame register
        // is indistinguishable from a frame adjustment.
        if fam == REG_RSP || fam == REG_RBP {
            continue;
        }
        let Some((j, test_width)) = answered_test(store, infos, i, and_width, fam, mask) else {
            continue;
        };
        // SF is the one flag the two forms can disagree on, and only when
        // the TEST is narrower than the AND: at the same width both read
        // bit 31 of the same value.  So SF alone has to be dead after the
        // TEST in the narrower case.  Every other flag is equal by
        // construction, and a reader of those sees the same answer either
        // way.
        if test_width < and_width && !flags_dead_after_mask(store, infos, j + 1, F_SF) {
            continue;
        }
        if !all_editable(infos, &[i, j]) {
            continue;
        }
        mark_nop(&mut infos[j]);
        changed = true;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    fn apply(body: &str) -> (bool, String) {
        let mut store = LineStore::new(body.into());
        let mut infos: Vec<_> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        super::super::pin_inline_asm_regions(&store, &mut infos);
        let changed = run(&mut store, &mut infos);
        (changed, store.build_result(|i| infos[i].is_nop()))
    }

    #[test]
    fn same_width_and_exact_byte_alias_only() {
        for body in [
            "andb $1, %al\ntestb %al, %al\njs .L1\n.L1:\nret\n",
            "orb %bh, %ah\ntestb %ah, %ah\nret\n",
            "xorw %r9w, %r8w\ntestw %r8w, %r8w\nret\n",
        ] {
            let (changed, output) = apply(body);
            assert!(changed && !output.contains("test"), "{output}");
        }
        for body in [
            "andb $1, %ah\ntestb %al, %al\nret\n",
            "andw $1, %ax\ntestl %eax, %eax\nret\n",
            "andb $1, %al\n.byte 0x9e\ntestb %al, %al\nret\n",
            "#APP\nandb $1, %al\ntestb %al, %al\n#NO_APP\nret\n",
        ] {
            let (changed, output) = apply(body);
            assert!(!changed, "{output}");
        }
    }

    /// The mask test of a narrow operand: the AND's zero flag is already
    /// the answer, so the TEST goes.
    #[test]
    fn a_wider_mask_answers_the_narrow_test() {
        let (changed, output) = apply(concat!(
            "    andl $243, %edi\n",
            "    testb %dil, %dil\n",
            "    sete %al\n",
            "    movzbl %al, %eax\n",
            "    ret\n",
        ));
        assert!(changed, "{output}");
        assert!(output.contains("andl $243, %edi"), "{output}");
        assert!(!output.contains("testb"), "{output}");
        assert!(output.contains("sete %al"), "{output}");
    }

    /// A copy between the AND and the TEST leaves the AND's flags
    /// standing, so the TEST is still redundant.
    #[test]
    fn flag_neutral_work_may_separate_the_and_from_the_test() {
        let (changed, output) = apply(concat!(
            "    andl $243, %edi\n",
            "    movl %edi, %ecx\n",
            "    testb %dil, %dil\n",
            "    sete %al\n",
            "    movzbl %al, %eax\n",
            "    ret\n",
        ));
        assert!(changed, "{output}");
        assert!(!output.contains("testb"), "{output}");
    }

    /// Work between the AND and the TEST must not WRITE the AND's
    /// destination: a copy into the register replaces the value the TEST
    /// asks about, and the AND's zero flag would then answer a different
    /// question.  (`movl $5, %edi` between the two is exactly that.)
    #[test]
    fn a_write_of_the_destination_between_them_keeps_the_test() {
        for body in [
            "    andl $243, %edi\n    movl $5, %edi\n    testb %dil, %dil\n    sete %al\n    movzbl %al, %eax\n    ret\n",
            "    andl $243, %edi\n    movb $5, %dil\n    testb %dil, %dil\n    sete %al\n    movzbl %al, %eax\n    ret\n",
            "    andl $243, %edi\n    movl %ecx, %edi\n    testb %dil, %dil\n    sete %al\n    movzbl %al, %eax\n    ret\n",
            "    andl $243, %edi\n    popq %rdi\n    testb %dil, %dil\n    sete %al\n    movzbl %al, %eax\n    ret\n",
            "    andl $243, %edi\n    xchgl %eax, %edi\n    testb %dil, %dil\n    sete %al\n    movzbl %al, %eax\n    ret\n",
        ] {
            let (changed, output) = apply(body);
            assert!(!changed, "the TEST was deleted: {output}");
            assert!(output.contains("testb %dil, %dil"), "{output}");
        }
    }

    /// A label between the two means the TEST can be reached with flags
    /// that are not the AND's.
    #[test]
    fn a_label_between_them_keeps_the_test() {
        let (changed, output) = apply(concat!(
            "    andl $243, %edi\n",
            ".L1:\n",
            "    testb %dil, %dil\n",
            "    sete %al\n",
            "    movzbl %al, %eax\n",
            "    ret\n",
        ));
        assert!(!changed, "{output}");
        assert!(output.contains("testb %dil, %dil"), "{output}");
    }

    /// The mask must fit in the tested width: `andl $511` keeps bit 8, and
    /// its zero flag is about the whole word, not about the byte.
    #[test]
    fn a_mask_above_the_tested_width_is_not_a_candidate() {
        let (changed, output) = apply(concat!(
            "    andl $511, %edi\n",
            "    testb %dil, %dil\n",
            "    sete %al\n",
            "    movzbl %al, %eax\n",
            "    ret\n",
        ));
        assert!(!changed, "{output}");
        assert!(output.contains("testb %dil, %dil"), "{output}");
    }

    /// The TEST must be of the AND's own destination.
    #[test]
    fn the_test_must_name_the_ands_destination() {
        let (changed, output) = apply(concat!(
            "    andl $243, %edi\n",
            "    testb %sil, %sil\n",
            "    sete %al\n",
            "    movzbl %al, %eax\n",
            "    ret\n",
        ));
        assert!(!changed, "{output}");
        assert!(output.contains("testb %sil, %sil"), "{output}");
    }

    /// SF is the flag the two forms differ in, so a reader that consults
    /// it keeps the TEST.
    #[test]
    fn an_sf_reader_keeps_the_test() {
        let (changed, output) = apply(concat!(
            "    andl $243, %edi\n",
            "    testb %dil, %dil\n",
            "    sets %al\n",
            "    movzbl %al, %eax\n",
            "    ret\n",
        ));
        assert!(!changed, "{output}");
        assert!(output.contains("testb %dil, %dil"), "{output}");
    }

    /// A later reader would see the AND's SF where it used to see the
    /// TEST's, so SF must be dead after the first one.
    #[test]
    fn live_flags_after_the_reader_keep_the_test() {
        let (changed, output) = apply(concat!(
            "    andl $243, %edi\n",
            "    testb %dil, %dil\n",
            "    sete %al\n",
            "    movzbl %al, %eax\n",
            "    js .L1\n",
            "    ret\n",
            ".L1:\n",
            "    ret\n",
        ));
        assert!(!changed, "{output}");
        assert!(output.contains("testb %dil, %dil"), "{output}");
    }

    /// The negative 64-bit spelling of an 8-bit mask reaches above the
    /// operand's width, so it is not a candidate.
    #[test]
    fn a_negative_mask_is_not_a_candidate() {
        let (changed, output) = apply(concat!(
            "    andq $-13, %rdi\n",
            "    testb %dil, %dil\n",
            "    sete %al\n",
            "    movzbl %al, %eax\n",
            "    ret\n",
        ));
        assert!(!changed, "{output}");
        assert!(output.contains("testb %dil, %dil"), "{output}");
    }

    /// A TEST whose flags nobody reads is dead code, and the AND has
    /// already answered it: the TEST goes.  (The narrower case still owes
    /// the SF proof, which the dead flags give.)
    #[test]
    fn a_test_whose_flags_are_dead_goes_too() {
        let (changed, output) = apply(concat!(
            "    andl $243, %edi\n",
            "    testb %dil, %dil\n",
            "    movl %edi, %eax\n",
            "    ret\n",
        ));
        assert!(changed, "{output}");
        assert!(!output.contains("testb"), "{output}");
    }

    /// At the same width the two forms agree on EVERY flag -- SF included,
    /// since both read bit 31 of the same value -- so no SF proof is owed
    /// and the TEST goes even with the flags live afterwards.
    #[test]
    fn the_same_width_needs_no_sf_proof() {
        let (changed, output) = apply(concat!(
            "    andl $243, %edi\n",
            "    testl %edi, %edi\n",
            "    sete %al\n",
            "    movzbl %al, %eax\n",
            "    ret\n",
        ));
        assert!(changed, "{output}");
        assert!(!output.contains("testl"), "{output}");
    }

    /// The frame and stack pointers are never data masks.
    #[test]
    fn the_frame_registers_are_not_data_masks() {
        for body in [
            "andl $243, %ebp\ntestb %bpl, %bpl\nsete %al\nmovzbl %al, %eax\nret\n",
            "andl $243, %esp\ntestb %spl, %spl\nsete %al\nmovzbl %al, %eax\nret\n",
        ] {
            let (changed, output) = apply(body);
            assert!(!changed, "{output}");
        }
    }
}
