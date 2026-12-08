//! Dependency-free terminal integer boolean materialization.
//!
//! `cmp/test; setcc tmp8; movzx tmp8,eax; ret` needlessly merges a partial
//! temporary and then copies it. Clear eax BEFORE the flag producer and set al
//! directly. This removes the extension and often two REX prefixes without
//! changing function alignment. The comparison must not read any rax alias.
//!
//! The producer need not be a compare: the lattice fold's own mask test --
//! `andl $mask, %edi`, whose zero flag IS the answer -- is an ALU operation
//! and the terminal boolean behind it has exactly the same shape.  Because
//! the rewrite moves the producer one slot later, past the inserted
//! `xorl %eax, %eax`, and that xor DOES set the flags, the producer must
//! define every flag the `setcc` reads; otherwise the `setcc` would read the
//! xor's value where it used to read the value the producer preserved.
//! See [`super::flag_peepholes::flags_defined_mask`].
//!
//! The rewrite drops the write of `tmp8`, so `tmp8` must be dead at `ret`.
//! That holds for every caller-saved non-return family, but `%rdx` carries
//! the high half of `__int128` and two-INTEGER-eightbyte returns: `%dl` is
//! admitted only when the enclosing function's prologue publishes
//! `# LCCC_RET_RDX 0` (absent or legible-live markers fail closed).
use super::super::types::*;
use super::flag_peepholes::{cc_read_mask, flags_defined_mask};
use super::liveness::FileLiveness;

pub(super) fn run(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let mut changed = false;
    // Whether the current `.cfi_startproc` function provably does not
    // return in `%rdx` (same function boundaries as `FileLiveness`).
    let mut rdx_dead_at_ret = false;
    for a in 0..infos.len() {
        if !infos[a].is_nop() {
            if infos[a].is_cfi_start() {
                // Bound the marker scan by this function's `.cfi_endproc`
                // (as `FileLiveness` does). Defence in depth: the scan also
                // stops at the first `ret`, which any matching function has.
                let end = (a + 1..infos.len())
                    .find(|&n| infos[n].is_cfi_end())
                    .unwrap_or(infos.len());
                rdx_dead_at_ret =
                    FileLiveness::ret_rdx_marker(store, infos, a + 1, end) == Some(false);
                continue;
            }
            if infos[a].is_cfi_end() {
                rdx_dead_at_ret = false;
                continue;
            }
        }
        if infos[a].is_nop() || infos[a].pinned || infos[a].reg_refs & 1 != 0 {
            continue;
        }
        let cmp = infos[a].trimmed(store.get(a));
        let Some((op, args)) = cmp.split_once(char::is_whitespace) else {
            continue;
        };
        // The flag producer.  A compare is the common one, but the lattice
        // fold's own mask test -- `andl $243, %edi`, whose zero flag IS the
        // answer -- is an ALU operation, and the terminal boolean behind it
        // is exactly the same shape.
        //
        // What the rewrite needs of the producer is that it does not READ a
        // rax alias (the inserted `xorl %eax, %eax` would change its input)
        // and that it has no memory operand (a memory operand could alias
        // rax).  The flags are the third requirement: the producer moves one
        // slot later, past the inserted xor, and that xor DOES set the
        // flags.  The producer therefore has to define every flag the
        // `setcc` reads -- see the check against `defined` below.
        let defined = flags_defined_mask(op);
        if defined == 0 || args.contains(['(', ')', '\n', '#']) {
            continue;
        }
        let b = next_non_debug(store, infos, a + 1, infos.len());
        let c = next_non_debug(store, infos, b + 1, infos.len());
        let d = next_non_debug(store, infos, c + 1, infos.len());
        if d >= infos.len() || !all_editable(infos, &[a, b, c, d]) {
            continue;
        }
        let set = infos[b].trimmed(store.get(b));
        let Some(cc) = parse_setcc(set) else { continue };
        // The producer has to define every flag this condition reads: the
        // inserted xor sets them all, and a flag the producer does not
        // define would be read as the xor's value instead of the value it
        // had when the `setcc` ran in the original order.
        let Some(read) = cc_read_mask(cc) else {
            continue;
        };
        if read & !defined != 0 {
            continue;
        }
        let Some((_, byte)) = set.split_once(char::is_whitespace) else {
            continue;
        };
        let byte = byte.trim_ascii();
        let Some(family) = REG_NAMES[3].iter().position(|&r| r == byte) else {
            continue;
        };
        // Do not change an ABI-preserved register's observable low byte.
        if !matches!(family, 0 | 1 | 2 | 6 | 7 | 8 | 9 | 10 | 11)
            || (family == 2 && !rdx_dead_at_ret)
        {
            continue;
        }
        let ext = infos[c].trimmed(store.get(c));
        let Some(rest) = ext
            .strip_prefix("movzbl ")
            .or_else(|| ext.strip_prefix("movzbq "))
        else {
            continue;
        };
        let Some((src, dst)) = rest.split_once(',') else {
            continue;
        };
        if src.trim_ascii() != byte || !matches!(dst.trim_ascii(), "%eax" | "%rax") {
            continue;
        }
        // Enforce the destination spelling appropriate to the extension.
        if (ext.starts_with("movzbl ") && dst.trim_ascii() != "%eax")
            || (ext.starts_with("movzbq ") && dst.trim_ascii() != "%rax")
        {
            continue;
        }
        if !is_plain_return(infos[d].trimmed(store.get(d))) {
            continue;
        }
        let cmp = format!("    {cmp}");
        let set = format!("    set{cc} %al");
        replace_line(store, &mut infos[a], a, "    xorl %eax, %eax".into());
        replace_line(store, &mut infos[b], b, cmp);
        replace_line(store, &mut infos[c], c, set);
        changed = true;
    }
    fold_negated_copy(store, infos)
        | fold_return_select(store, infos)
        | retarget_zeroed_setcc(store, infos)
        | changed
}

/// Lines a retargeting window may cross: straight-line instructions only.
fn straight_line(info: &LineInfo) -> bool {
    !matches!(
        info.kind,
        LineKind::Label
            | LineKind::Jmp
            | LineKind::JmpIndirect
            | LineKind::CondJmp
            | LineKind::Call
            | LineKind::Ret
    ) && !info.pinned
}

/// Retarget a zero-idiom boolean into the register it is finally copied to:
///
/// ```text
///   xorl %R, %R          ->   xorl %D, %D
///   <...>                     <...>          (the flag producer)
///   setCC %R8            ->   setCC %D8
///   <...>                     <...>
///   movl %R, %D          ->   (deleted)
/// ```
///
/// The emitters zero a boolean's register before its flag producer (`xor;
/// bt; setc` -- the form GCC 16.2 and Clang 23.1.4 emit), but when the value
/// is then copied (into `%eax` for a return, or a phi home) the copy costs the
/// instruction the zero idiom saved over `setc; movzbl`, which the copy
/// coalescer could fold into the extension.  This rewrite is that fold for
/// the zero-idiom form.
///
/// Sound when, strictly between the `xor` and the `mov`, no line references
/// `D` (any alias) and only the `setCC` references `R`; the window is
/// straight-line; `R` is dead after the `mov`; and `R != D`.  `D` is then
/// written earlier than before, but nothing reads or writes it in between;
/// the `xor` still clobbers the flags at the same point; `D` ends with the
/// same zero-extended byte; `R` keeps its old value, which nothing reads.
fn retarget_zeroed_setcc(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    const WINDOW: usize = 24;
    let mut lv = FileLiveness::new(store, infos);
    let mut changed = false;
    for a in 0..infos.len() {
        if infos[a].is_nop() || infos[a].pinned {
            continue;
        }
        let Some(ops) = infos[a].trimmed(store.get(a)).strip_prefix("xorl ") else {
            continue;
        };
        let Some((x, y)) = ops.split_once(',') else {
            continue;
        };
        let (x, y) = (x.trim_ascii(), y.trim_ascii());
        if x != y {
            continue;
        }
        let Some(r) = REG_NAMES[1].iter().position(|n| *n == x) else {
            continue;
        };
        if matches!(r, 4 | 5) {
            continue;
        }
        let r_bit = 1u16 << r;
        // The setcc of R8: R untouched before it.
        let mut c = a;
        let mut setcc = None;
        for _ in 0..WINDOW {
            c = next_non_debug(store, infos, c + 1, infos.len());
            if c >= infos.len() || !straight_line(&infos[c]) {
                break;
            }
            let line = infos[c].trimmed(store.get(c));
            if let Some(cc) = parse_setcc(line) {
                let target = line
                    .split_once(char::is_whitespace)
                    .map(|(_, t)| t.trim_ascii());
                if target == Some(REG_NAMES[3][r]) {
                    setcc = Some((c, cc.to_string()));
                    break;
                }
            }
            if infos[c].reg_refs & r_bit != 0 {
                break;
            }
        }
        let Some((c, cc)) = setcc else {
            continue;
        };
        // The copy of R into D: R untouched between.
        let mut d = c;
        let mut copy = None;
        for _ in 0..WINDOW {
            d = next_non_debug(store, infos, d + 1, infos.len());
            if d >= infos.len() || !straight_line(&infos[d]) {
                break;
            }
            let line = infos[d].trimmed(store.get(d));
            let parsed = line
                .strip_prefix("movl ")
                .map(|o| (1usize, o))
                .or_else(|| line.strip_prefix("movq ").map(|o| (0usize, o)));
            if let Some((width, o)) = parsed {
                if let Some((src, dst)) = o.split_once(',') {
                    if src.trim_ascii() == REG_NAMES[width][r] {
                        copy = REG_NAMES[width]
                            .iter()
                            .position(|n| *n == dst.trim_ascii())
                            .map(|dfam| (d, dfam));
                        break;
                    }
                }
            }
            if infos[d].reg_refs & r_bit != 0 {
                break;
            }
        }
        let Some((d, dfam)) = copy else {
            continue;
        };
        if dfam == r || matches!(dfam, 4 | 5) || !all_editable(infos, &[a, c, d]) {
            continue;
        }
        let d_bit = 1u16 << dfam;
        let mut clean = true;
        let mut i = a;
        loop {
            i = next_non_debug(store, infos, i + 1, infos.len());
            if i >= d {
                break;
            }
            if infos[i].reg_refs & d_bit != 0 || (i != c && infos[i].reg_refs & r_bit != 0) {
                clean = false;
                break;
            }
        }
        if !clean || lv.live_after(d, r as RegId) != Some(false) {
            continue;
        }
        let d32 = REG_NAMES[1][dfam];
        replace_line(store, &mut infos[a], a, format!("    xorl {d32}, {d32}"));
        replace_line(
            store,
            &mut infos[c],
            c,
            format!("    set{cc} {}", REG_NAMES[3][dfam]),
        );
        mark_nop(&mut infos[d]);
        lv.refresh_span(store, infos, a, d);
        changed = true;
    }
    changed
}

/// Coalesce the short-lived negated arm with its result home. All work
/// stays at the same program points, and the optional flag producer cannot
/// observe either the temporary or the earlier-written result register.
fn fold_negated_copy(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    use super::liveness::FileLiveness;
    let mut lv = FileLiveness::new(store, infos);
    let mut changed = false;
    for a in 0..infos.len() {
        if infos[a].is_nop() || infos[a].pinned {
            continue;
        }
        let t = infos[a].trimmed(store.get(a));
        let (suffix, width, ops) = if let Some(ops) = t.strip_prefix("movl ") {
            ("l", 1usize, ops)
        } else if let Some(ops) = t.strip_prefix("movq ") {
            ("q", 0usize, ops)
        } else {
            continue;
        };
        let Some((s, d)) = ops.split_once(',') else {
            continue;
        };
        let (s, d) = (s.trim_ascii(), d.trim_ascii());
        if !REG_NAMES[width].contains(&s) {
            continue;
        }
        let Some(temp) = REG_NAMES[width].iter().position(|r| *r == d) else {
            continue;
        };
        if !matches!(temp, 1 | 2 | 6 | 7 | 8 | 9 | 10 | 11) {
            continue;
        }
        let b = next_non_debug(store, infos, a + 1, infos.len());
        if b >= infos.len() || infos[b].trimmed(store.get(b)) != format!("neg{suffix} {d}") {
            continue;
        }
        let mut c = next_non_debug(store, infos, b + 1, infos.len());
        if c < infos.len() {
            let mid = infos[c].trimmed(store.get(c));
            let op = mid.split_whitespace().next().unwrap_or("");
            if matches!(
                op,
                "testb" | "testw" | "testl" | "testq" | "cmpb" | "cmpw" | "cmpl" | "cmpq"
            ) && infos[c].reg_refs & ((1 << temp) | 1) == 0
                && !infos[c].pinned
            {
                c = next_non_debug(store, infos, c + 1, infos.len());
            }
        }
        if c >= infos.len()
            || !all_editable(infos, &[a, b, c])
            || infos[c].trimmed(store.get(c)) != format!("mov{suffix} {d}, {}", REG_NAMES[width][0])
            || lv.live_after(c, temp as RegId) != Some(false)
        {
            continue;
        }
        let init = format!("    mov{suffix} {s}, {}", REG_NAMES[width][0]);
        replace_line(store, &mut infos[a], a, init);
        replace_line(
            store,
            &mut infos[b],
            b,
            format!("    neg{suffix} {}", REG_NAMES[width][0]),
        );
        mark_nop(&mut infos[c]);
        lv.refresh_span(store, infos, a, c);
        changed = true;
    }
    changed
}

/// Commute a terminal register select into the ABI result register. This
/// removes the post-CMOV dependency (not an instruction-count win):
/// `cmovcc S,D; mov D,A; ret` -> `mov S,A; cmov!cc D,A; ret`.
/// Keep identical 32/64-bit widths and reject memory sources. No shift flag
/// assumptions are made: a preceding TEST, especially after BMI2 or an
/// effectively-zero variable shift, remains intact.
fn fold_return_select(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    use super::liveness::FileLiveness;
    let mut lv = FileLiveness::new(store, infos);
    let mut changed = false;
    for a in 0..infos.len() {
        if infos[a].is_nop() || infos[a].pinned {
            continue;
        }
        let t = infos[a].trimmed(store.get(a));
        let Some((op, operands)) = t.split_once(' ') else {
            continue;
        };
        let Some(cc_width) = op.strip_prefix("cmov") else {
            continue;
        };
        let (cc, width) = match cc_width.strip_suffix('l') {
            Some(cc) => (cc, 1usize),
            None => match cc_width.strip_suffix('q') {
                Some(cc) => (cc, 0usize),
                None => continue,
            },
        };
        let inverse = invert_cc(cc);
        if inverse == cc {
            continue;
        }
        let Some((src, dst)) = operands.split_once(',') else {
            continue;
        };
        let (src, dst) = (src.trim_ascii(), dst.trim_ascii());
        let Some(sfam) = REG_NAMES[width].iter().position(|r| *r == src) else {
            continue;
        };
        let Some(dfam) = REG_NAMES[width].iter().position(|r| *r == dst) else {
            continue;
        };
        // Never change a preserved register or a second ABI return value.
        if !matches!(dfam, 1 | 2 | 6 | 7 | 8 | 9 | 10 | 11) {
            continue;
        }
        let b = next_non_debug(store, infos, a + 1, infos.len());
        let c = next_non_debug(store, infos, b + 1, infos.len());
        if c >= infos.len() || !all_editable(infos, &[a, b, c]) {
            continue;
        }
        let suffix = if width == 0 { "q" } else { "l" };
        let copy = format!("mov{suffix} {dst}, {}", REG_NAMES[width][0]);
        if infos[b].trimmed(store.get(b)) != copy
            || !is_plain_return(infos[c].trimmed(store.get(c)))
            || lv.live_after(b, dfam as RegId) != Some(false)
        {
            continue;
        }
        let init = format!(
            "    mov{suffix} {}, {}",
            REG_NAMES[width][sfam], REG_NAMES[width][0]
        );
        let select = format!(
            "    cmov{inverse}{suffix} {}, {}",
            REG_NAMES[width][dfam], REG_NAMES[width][0]
        );
        replace_line(store, &mut infos[a], a, init);
        replace_line(store, &mut infos[b], b, select);
        lv.refresh_span(store, infos, a, b);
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
    /// The lattice fold's own mask test is an ALU producer, and its zero
    /// flag IS the answer: the terminal boolean behind it has the same
    /// shape as the one behind a compare.
    #[test]
    fn mask_test_producer_reaches_the_xor_form() {
        let (changed, out) = apply(
            ".cfi_startproc\n    andl $-13, %edi\n    sete %sil\n    movzbl %sil, %eax\n    ret\n.cfi_endproc\n",
        );
        assert!(changed, "{out}");
        assert!(out.contains("xorl %eax, %eax"), "{out}");
        assert!(out.contains("andl $-13, %edi"), "{out}");
        assert!(out.contains("sete %al"), "{out}");
        assert!(!out.contains("movzb"), "{out}");
    }
    /// The producer must define every flag the condition reads.  `bt` defines
    /// CF only, so it can carry a carry condition but never a zero
    /// condition: ZF is not something `bt` pins down.
    #[test]
    fn producer_must_define_every_flag_the_condition_reads() {
        // `bt` reads no rax alias and has no memory operand, yet ZF is not
        // defined by it, so `sete`/`setne` must not be rewritten -- and
        // neither may a condition that reads CF *and* ZF.
        for cc in ["e", "ne", "z", "nz", "be", "a"] {
            let body = format!("btl $3, %edi\nset{cc} %sil\nmovzbl %sil, %eax\nret\n");
            assert!(!apply(&body).0, "accepted bt + set{cc}");
        }
        // A carry condition is fine: CF is exactly what `bt` defines.
        for cc in ["b", "ae", "c", "nc"] {
            let body = format!("btl $3, %edi\nset{cc} %sil\nmovzbl %sil, %eax\nret\n");
            let (changed, out) = apply(&body);
            assert!(changed, "{out}");
            assert!(out.contains("btl $3, %edi"), "{out}");
            assert!(out.contains(&format!("set{cc} %al")), "{out}");
        }
    }
    /// `inc`/`dec` preserve CF, `not` defines no flag at all, and the shift
    /// and rotate families depend on their count operand -- a count of zero
    /// leaves every flag alone -- so none of them can answer a condition
    /// the mnemonic alone does not describe.  Each is rejected for exactly
    /// the conditions it cannot answer, and accepted for the ones it can.
    #[test]
    fn preserved_and_undefined_flags_gate_the_rewrite() {
        const ALL: &[&str] = &[
            "e", "ne", "l", "le", "g", "ge", "b", "be", "a", "ae", "o", "no", "s", "ns", "p", "np",
        ];
        for (op, accepted, rejected) in [
            (
                "incl %edi",
                &["e", "ne", "s", "ns"][..],
                &["b", "be", "a", "ae", "c", "nc"][..],
            ),
            (
                "decl %edi",
                &["e", "ne", "s", "ns"][..],
                &["b", "be", "a", "ae", "c", "nc"][..],
            ),
            ("notl %edi", &[][..], ALL),
            ("shll $2, %edi", &[][..], ALL),
            ("shll %cl, %edi", &[][..], ALL),
            ("roll %edi", &[][..], ALL),
            ("rorl %edi", &[][..], ALL),
        ] {
            for cc in accepted {
                let body = format!("{op}\nset{cc} %sil\nmovzbl %sil, %eax\nret\n");
                assert!(apply(&body).0, "rejected {op} + set{cc}");
            }
            for cc in rejected {
                let body = format!("{op}\nset{cc} %sil\nmovzbl %sil, %eax\nret\n");
                assert!(!apply(&body).0, "accepted {op} + set{cc}");
            }
        }
    }
    /// `and`/`or`/`xor`/`test` clear CF and OF, `add`/`sub`/`cmp`/`neg`
    /// define every arithmetic flag: both answer every condition.
    #[test]
    fn logic_and_arithmetic_producers_answer_every_condition() {
        for op in [
            "andl $-13, %edi",
            "orl $-13, %edi",
            "xorl $-13, %edi",
            "testl %edi, %edi",
            "addl %esi, %edi",
            "subl %esi, %edi",
            "cmpl %esi, %edi",
            "negl %edi",
        ] {
            for cc in [
                "e", "ne", "l", "le", "g", "ge", "b", "be", "a", "ae", "o", "no", "s", "ns", "p",
                "np",
            ] {
                let body = format!("{op}\nset{cc} %sil\nmovzbl %sil, %eax\nret\n");
                assert!(apply(&body).0, "rejected {op} + set{cc}");
            }
        }
    }
    #[test]
    fn all_conditions_widths_and_caller_saved_bytes() {
        for op in ["testl %edi, %edi", "cmpq %r9, %r10", "cmpb $3, %dil"] {
            for cc in [
                "e", "ne", "l", "le", "g", "ge", "b", "be", "a", "ae", "o", "no", "s", "ns", "p",
                "np",
            ] {
                for byte in [
                    "%al", "%cl", "%dl", "%sil", "%dil", "%r8b", "%r9b", "%r10b", "%r11b",
                ] {
                    let (changed, out) = apply(&format!(
                        ".cfi_startproc\n# LCCC_RET_RDX 0\n{op}\nset{cc} {byte}\nmovzbl {byte}, %eax\nret\n.cfi_endproc\n"
                    ));
                    assert!(changed, "{op} {cc} {byte}");
                    assert!(out.contains("xorl %eax, %eax"));
                    assert!(out.contains(&format!("set{cc} %al")));
                    assert!(!out.contains("movzb"));
                    assert!(!apply(&out).0, "not idempotent");
                }
            }
        }
    }
    #[test]
    fn blocks_aliases_barriers_nonterminal_and_preserved_registers() {
        for input in [
            "testl %eax, %edi\nsete %sil\nmovzbl %sil, %eax\nret\n",
            "cmpq %rax, %rdi\nsete %sil\nmovzbl %sil, %eax\nret\n",
            "testl (%rdi), %esi\nsete %sil\nmovzbl %sil, %eax\nret\n",
            "testl %edi, %edi\nL:\nsete %sil\nmovzbl %sil, %eax\nret\n",
            "testl %edi, %edi\nsete %sil\nmovzbl %sil, %eax\naddl $1, %eax\nret\n",
            "testl %edi, %edi\nsete %bl\nmovzbl %bl, %eax\nret\n",
            "testl %edi, %edi\nsete %ah\nmovzbl %ah, %eax\nret\n",
            "#APP\ntestl %edi, %edi\nsete %sil\nmovzbl %sil, %eax\nret\n#NO_APP\n",
            "testl %edi, %edi\nsete %sil\nmovzbl %sil, %edx\nret\n",
            // The producer may not touch the rax family through a high-byte
            // alias either: the inserted `xorl %eax, %eax` zeroes %ah, and
            // the producer would then write bits 8..15 of the result
            // register, which the `movzbl` used to clear.
            "andb $-13, %ah\nsete %sil\nmovzbl %sil, %eax\nret\n",
        ] {
            assert!(!apply(input).0, "accepted {input}");
        }
        // The check is on the FAMILY, not on the byte register: %bh belongs
        // to rbx, which the inserted xor does not touch, so a producer that
        // writes it is fine.
        assert!(apply("andb $-13, %bh\nsete %sil\nmovzbl %sil, %eax\nret\n").0);
        let mut store =
            LineStore::new("testl %edi, %edi\nsete %sil\nmovzbl %sil, %eax\nret\n".into());
        let initial: Vec<_> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        for pinned in 0..4 {
            let mut infos = initial.clone();
            infos[pinned].pinned = true;
            assert!(!run(&mut store, &mut infos));
        }
    }
    /// `%rdx` is a return register for 128-bit and `[INTEGER, INTEGER]`
    /// returns: dropping `setcc %dl` would change the returned high half.
    #[test]
    fn dl_requires_proof_that_rdx_is_not_returned() {
        let body = "testl %edi, %edi\nsete %dl\nmovzbl %dl, %eax\nret\n";
        for (prefix, expect) in [
            (".cfi_startproc\n# LCCC_RET_RDX 0\n", true),
            (".cfi_startproc\n# LCCC_RET_RDX 1\n", false),
            (".cfi_startproc\n", false),
            ("", false),
            // The proof does not leak into the next function.
            (
                ".cfi_startproc\n# LCCC_RET_RDX 0\nret\n.cfi_endproc\n",
                false,
            ),
        ] {
            assert_eq!(apply(&format!("{prefix}{body}")).0, expect, "{prefix:?}");
        }
        // A non-return caller-saved byte needs no marker.
        assert!(apply("testl %edi, %edi\nsete %cl\nmovzbl %cl, %eax\nret\n").0);
    }
    #[test]
    fn survives_whole_pipeline() {
        let input = ".text\nf:\n.cfi_startproc\ntestl %edi, %edi\nsete %sil\nmovzbl %sil, %eax\nret\n.cfi_endproc\n";
        let out = super::super::peephole_optimize(input.into());
        assert!(out.contains("xorl %eax, %eax"), "{out}");
        assert!(out.contains("sete %al"), "{out}");
        assert!(!out.contains("movzbl"), "{out}");
    }
}

#[cfg(test)]
mod terminal_select_tests {
    use super::*;
    fn apply(body: &str) -> String {
        let mut store = LineStore::new(format!(
            ".text\nf:\n.cfi_startproc\n# LCCC_RET_RDX 0\n{body}\n.cfi_endproc\n"
        ));
        let mut infos: Vec<_> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        super::super::pin_inline_asm_regions(&store, &mut infos);
        run(&mut store, &mut infos);
        store.build_result(|i| infos[i].is_nop())
    }
    #[test]
    fn terminal_select_commutes_all_conditions_without_touching_test_flags() {
        for cc in [
            "e", "ne", "l", "ge", "le", "g", "b", "ae", "be", "a", "s", "ns", "o", "no", "p", "np",
        ] {
            for (w, s, d, a) in [("l", "%edx", "%ecx", "%eax"), ("q", "%r9", "%r8", "%rax")] {
                let out = apply(&format!(
                    "testl %edi, %edi\ncmov{cc}{w} {s}, {d}\nmov{w} {d}, {a}\nret"
                ));
                assert!(out.contains("testl %edi, %edi"), "{out}");
                assert!(out.contains(&format!("mov{w} {s}, {a}")), "{out}");
                assert!(
                    out.contains(&format!("cmov{}{w} {d}, {a}", invert_cc(cc))),
                    "{out}"
                );
            }
        }
    }
    #[test]
    fn terminal_select_keeps_memory_width_barriers_and_other_return_registers() {
        for body in [
            "cmovnel (%rdi), %ecx\nmovl %ecx, %eax\nret",
            "cmovneq %rdx, %rcx\nmovl %ecx, %eax\nret",
            "cmovnel %edx, %ecx\n.Lentry:\nmovl %ecx, %eax\nret",
            "cmovnel %esi, %edx\n# LCCC_RET_RDX 1\nmovl %edx, %eax\nret",
        ] {
            let out = apply(body);
            assert!(out.contains(body), "{out}");
        }
    }
    #[test]
    fn negated_arm_is_computed_directly_in_return_home() {
        for (w, s, t, a) in [("l", "%edi", "%r9d", "%eax"), ("q", "%rdi", "%rdx", "%rax")] {
            let out = apply(&format!(
                "mov{w} {s}, {t}\nneg{w} {t}\ntestl %esi, %esi\nmov{w} {t}, {a}\ncmove{w} {s}, {a}\nret"
            ));
            assert!(out.contains(&format!("mov{w} {s}, {a}")), "{out}");
            assert!(out.contains(&format!("neg{w} {a}")), "{out}");
            assert!(!out.contains(&format!("mov{w} {t}, {a}")), "{out}");
        }
    }
    #[test]
    fn negated_arm_cannot_change_an_early_result_read_or_shared_temporary() {
        for mid in [
            "testl %eax, %eax",
            "testl %r9d, %r9d",
            "addl $1, %esi",
            ".Lentry:",
            ".cfi_def_cfa_offset 16",
        ] {
            let body = format!("movl %edi, %r9d\nnegl %r9d\n{mid}\nmovl %r9d, %eax\nret");
            assert!(apply(&body).contains(&body), "{mid}");
        }
        let body =
            "movl %edi, %r9d\nnegl %r9d\ntestl %esi, %esi\nmovl %r9d, %eax\naddl %r9d, (%rdi)\nret";
        assert!(apply(body).contains(body));
    }
}
