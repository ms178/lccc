//! Constant pointer adjustment absorbed into the consumer's displacement.
//!
//! # The shape (RH-06)
//!
//! Instruction selection materialises a constant `GEP` as pointer
//! arithmetic, and the memory access that consumes it keeps a zero
//! displacement:
//!
//! ```text
//!     addq $256, %rdi
//!     vfmadd132ps (%rdi), %ymm1, %ymm0
//! ```
//!
//! x86 carries the constant in the addressing mode for free — GCC 16.2 and
//! Clang 23.1.5 both emit one instruction:
//!
//! ```text
//!     vfmadd132ps 256(%rdi), %ymm1, %ymm0
//! ```
//!
//! One instruction, one µop, one flags write and one register rename
//! lighter, and it removes an address-generation dependency from the load's
//! critical path.  The same fold applies to any scalar or vector consumer —
//! loads, stores, RMW ALU ops — and to `subq` with the sign flipped.
//!
//! # When it is legal
//!
//! 1. **Exact adjacency**: the `add{q}/sub{q} $imm, %rX` is followed by the
//!    consumer with only blank and debug-attribution lines between, both
//!    lines pinned-free, comment-free and volatile-free.  Adjacency is not
//!    cosmetic: every line the pair could straddle is one more thing that
//!    may read `%rX` or the flags.
//! 2. **`%rX` is a plain GP base**: never `%rsp`/`%rbp` (stack adjustments
//!    carry CFI meaning), and the consumer must reference the family
//!    exactly once, as the bare base of its sole memory operand —
//!    `D(%rX)` or `D(%rX, %i, s)`.  A second mention (register operand,
//!    RMW destination, index) would still read the un-adjusted value.
//! 3. **The displacement stays encodable**: `D + imm` folds only when the
//!    result fits in the 32-bit displacement field.
//! 4. **The adjustment's flags are not observed**: deleting `addq` deletes
//!    its flags write, so [`flags_dead_after`] — the single oracle every
//!    flag-discarding transform consults — must prove them dead.
//! 5. **`%rX` dies at the consumer**: the un-adjusted value must never be
//!    read again.  Within the block [`dead_in_block_after`] proves it; a
//!    `ret` directly after the consumer proves it for caller-saved
//!    families (the returning function cannot read its own caller-saved
//!    registers past `ret`, and a callee-saved family that still carried a
//!    live computed value at `ret` would already be a miscompile).
//!
//! `CCC_PEEPHOLE_SKIP=disp_absorb` disables the pass for bisection.

use super::super::types::*;
use super::flag_peepholes::flags_dead_after;
use super::helpers::implicit_read_reg_family;
use super::relay_and_lea::{
    dead_in_block_after, is_relayable_family, line_refs_family, plain_gp_operand,
    segment_prefix_len, split_two_operands,
};

/// Fold every eligible `add/sub $imm, %rX` + memory consumer pair.
pub(super) fn run(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let mut changed = false;
    let mut i = 0;
    while i < infos.len() {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }
        if let Some((use_i, new_text)) = absorb_pair(store, infos, i) {
            replace_line(store, &mut infos[use_i], use_i, new_text);
            mark_nop(&mut infos[i]);
            changed = true;
            i = use_i + 1;
            continue;
        }
        i += 1;
    }
    changed
}

/// Detect the pair anchored at the `add`/`sub` on line `adj_i`; returns the
/// consumer's line index and its rewritten text.
fn absorb_pair(store: &LineStore, infos: &[LineInfo], adj_i: usize) -> Option<(usize, String)> {
    if infos[adj_i].pinned || infos[adj_i].volatile_access {
        return None;
    }
    let raw = store.get(adj_i);
    if raw.contains('#') {
        return None;
    }
    let adj = infos[adj_i].trimmed(raw);
    let (imm, reg) = imm_adjust(adj)?;
    let fam = plain_gp_operand(reg)?;
    // Relayable = plain renameable GP: excludes %rsp/%rbp and APX/eGPR
    // families the operand oracle does not model.
    if !is_relayable_family(fam) {
        return None;
    }

    // Next real instruction: blank/debug lines may interleave, nothing else.
    let mut use_i = adj_i + 1;
    while use_i < infos.len() && infos[use_i].is_steppable() {
        use_i += 1;
    }
    if use_i >= infos.len() || infos[use_i].pinned || infos[use_i].volatile_access {
        return None;
    }
    // Only a plain in-block instruction may consume: a call/jump target, a
    // label, inline asm or a directive all have semantics beyond "one memory
    // access here".
    if !matches!(infos[use_i].kind, LineKind::Other { .. } | LineKind::Cmp) {
        return None;
    }
    let raw_use = store.get(use_i);
    if raw_use.contains('#') || raw_use.contains('*') {
        return None;
    }
    let use_line = infos[use_i].trimmed(raw_use);
    // The implicit-operand screen: `mul`, `div`, string ops and friends read
    // registers the textual scan below cannot see.
    if implicit_read_reg_family(use_line).is_some() {
        return None;
    }
    let (before, disp, mem_and_tail, tail) = split_base_mem_operand(use_line, reg)?;
    // The family must appear exactly once: excise the memory operand and
    // require the remainder to be family-free (a register operand, an RMW
    // destination or an index would read the un-adjusted value).
    let remainder = format!("{before} {tail}");
    if line_refs_family(&remainder, fam) {
        return None;
    }
    // Inside the memory operand the register may appear ONLY as the base.
    // `(%rdi, %rdi, 2)` computes base + index*scale = 3*%rdi, so absorbing
    // the adjustment as ONE displacement add is wrong by `imm*scale`
    // (caught live: `addq $11, %rdi; leaq (%rdi,%rdi,2), %rax` folded to
    // `leaq 11(...)` where only `3*(%rdi+11)` = +33 is correct).  The scan
    // is family-level, so a differently-sized spelling of the same
    // register in the index slot is refused too.
    let close = mem_and_tail.find(')')?;
    let after_base = mem_and_tail[..close]
        .split_once(',')
        .map_or("", |(_, rest)| rest);
    if line_refs_family(after_base, fam) {
        return None;
    }
    let total = disp.checked_add(imm)?;
    i32::try_from(total).ok()?;

    // The adjustment's flags write disappears with it.
    if !flags_dead_after(store, infos, adj_i + 1) {
        return None;
    }

    // The un-adjusted `%rX` must die at the consumer.
    if !family_dead_after(store, infos, use_i + 1, fam) {
        return None;
    }
    if !all_editable(infos, &[adj_i, use_i]) {
        return None;
    }

    let disp_txt = if total == 0 {
        String::new()
    } else {
        total.to_string()
    };
    Some((use_i, format!("    {before}{disp_txt}{mem_and_tail}")))
}

/// `add{q} $imm, %reg` / `sub{q} $imm, %reg` → `(signed imm, reg)`.
///
/// Only the 64-bit width: a 32-bit `addl` truncates the register, which is
/// never how a pointer adjustment is spelled, and folding it would widen the
/// arithmetic.
fn imm_adjust(t: &str) -> Option<(i64, &str)> {
    let (mnem, rest) = t.split_once(char::is_whitespace)?;
    let negate = match mnem {
        "addq" => false,
        "subq" => true,
        _ => return None,
    };
    let (src, dst) = split_two_operands(rest)?;
    let imm: i64 = src.strip_prefix('$')?.parse().ok()?;
    let imm = if negate { imm.checked_neg()? } else { imm };
    Some((imm, dst.trim_ascii()))
}

/// Split `use_line` around its single `D(%reg…)` memory operand whose BASE
/// is `reg`: returns `(text before the displacement, D, the memory operand
/// with everything after it, the text after the operand alone)`.  Declines
/// when the line has no such operand or more than one `(`.
fn split_base_mem_operand<'a>(
    line: &'a str,
    reg: &str,
) -> Option<(&'a str, i64, &'a str, &'a str)> {
    let open = line.find('(')?;
    if line[open + 1..].contains('(') {
        return None; // two memory-ish operands: not the simple shape
    }
    let close = open + line[open..].find(')')?;
    let inner = &line[open + 1..close];
    let base = inner.split(',').next()?.trim_ascii();
    if base != reg {
        return None; // the register is the index, not the base
    }
    // Displacement: runs from the end of the preceding delimiter (mnemonic
    // whitespace, operand separator `,`, or validated `%seg:` prefix) up to
    // `(`.  Scanning only the trailing digit/`-` run would mistake a symbolic
    // or hex prefix (`sym(%r)`, `sym2(%r)`, `sym-8(%r)`, `0x10(%r)`) for a
    // numeric displacement and glue the folded constant onto the prefix.
    let head = &line[..open];
    let disp_start = head
        .rfind(|c: char| c.is_ascii_whitespace() || matches!(c, ',' | ':'))
        .map_or(0, |p| p + 1);
    if disp_start > 0 && head.as_bytes()[disp_start - 1] == b':' {
        let before_colon = &head[..disp_start];
        let seg_start = before_colon
            .rfind(|c: char| c.is_ascii_whitespace() || c == ',')
            .map_or(0, |p| p + 1);
        if segment_prefix_len(&head[seg_start..]) != Some(disp_start - seg_start) {
            return None;
        }
    } else if disp_start == 0 {
        return None;
    }
    let disp_txt = &head[disp_start..];
    let disp: i64 = if disp_txt.is_empty() {
        0
    } else {
        if disp_txt.starts_with('+') {
            return None;
        }
        disp_txt.parse().ok()?
    };
    Some((&line[..disp_start], disp, &line[open..], &line[close + 1..]))
}

/// `%fam` is dead once control passes `from`: either the in-block scan
/// proves a full overwrite before any read, or the next real line is `ret`
/// and the `ret` does not read the family (see [`dead_at_ret`]).
fn family_dead_after(store: &LineStore, infos: &[LineInfo], from: usize, fam: RegId) -> bool {
    let mut n = from;
    while n < store.len() && (infos[n].is_steppable() || infos[n].is_nop()) {
        n += 1;
    }
    if n < store.len() && infos[n].kind == LineKind::Ret && dead_at_ret(store, infos, n, fam) {
        return true;
    }
    dead_in_block_after(store, infos, from, fam)
}

/// Whether the `ret` at line `ret_at` leaves `fam` dead. A caller-saved
/// family is dead there unless the function's prologue marker says its `ret`
/// reads it: `# LCCC_RET_RAX 1` for `%rax`, `# LCCC_RET_RDX 1` for `%rdx`
/// (the markers `liveness.rs` consumes; `prologue.rs` publishes them). A
/// missing or illegible marker keeps the family live, the conservative
/// answer, so `ret` alone is never taken as proof of deadness.
///
/// SysV caller-saved GP families, in REG_NAMES order: rax(0), rcx(1),
/// rdx(2), rsi(6), rdi(7), r8–r11(8–11).
fn dead_at_ret(store: &LineStore, infos: &[LineInfo], ret_at: usize, fam: RegId) -> bool {
    let marker = match fam {
        1 | 6 | 7 | 8 | 9 | 10 | 11 => return true,
        0 => "# LCCC_RET_RAX ",
        2 => "# LCCC_RET_RDX ",
        _ => return false,
    };
    // Scan back to the function entry for the marker; the prologue emits it
    // before the body, so the nearest `.cfi_startproc` bounds the search.
    let mut n = ret_at;
    while n > 0 {
        n -= 1;
        let t = infos[n].trimmed(store.get(n));
        if t == ".cfi_startproc" {
            break;
        }
        if let Some(m) = t.strip_prefix(marker) {
            return m.trim_ascii() == "0";
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_pass(asm: &str) -> String {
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
    fn a_self_scaled_lea_consumer_declines() {
        // regress_lea_self_scaled_after_lea_producer: `(%rdi,%rdi,2)` is
        // 3*%rdi — one displacement add is wrong by imm*scale.  This exact
        // shape shipped broken in the first revision of the pass and was
        // caught by the corpus at run time; it must never fold.
        let out = run_pass(&frame(concat!(
            "    addq $11, %rdi\n",
            "    leaq (%rdi, %rdi, 2), %rax\n",
            "    ret\n",
        )));
        assert!(out.contains("addq $11, %rdi"), "{out}");
        assert!(out.contains("leaq (%rdi, %rdi, 2), %rax"), "{out}");
    }

    #[test]
    fn an_index_only_use_of_the_register_declines() {
        // The adjusted register as INDEX scales the adjustment; the base
        // check refuses it before any displacement math.
        let out = run_pass(&frame(concat!(
            "    addq $16, %rdi\n",
            "    movq (%rax, %rdi, 2), %rcx\n",
            "    ret\n",
        )));
        assert!(out.contains("addq $16, %rdi"), "{out}");
        assert!(out.contains("movq (%rax, %rdi, 2), %rcx"), "{out}");
    }

    #[test]
    fn the_motivating_fma_shape_folds() {
        let out = run_pass(&frame(concat!(
            "    addq $256, %rdi\n",
            "    vfmadd132ps (%rdi), %ymm1, %ymm0\n",
            "    ret\n",
        )));
        assert!(out.contains("vfmadd132ps 256(%rdi), %ymm1, %ymm0"), "{out}");
        assert!(!out.contains("addq"), "{out}");
    }

    #[test]
    fn an_existing_displacement_accumulates() {
        let out = run_pass(&frame(concat!(
            "    addq $32, %rcx\n",
            "    movq 8(%rcx), %rax\n",
            "    ret\n",
        )));
        assert!(out.contains("movq 40(%rcx), %rax"), "{out}");
        assert!(!out.contains("addq"), "{out}");
    }

    #[test]
    fn subq_folds_with_the_sign_flipped() {
        let out = run_pass(&frame(concat!(
            "    subq $16, %rsi\n",
            "    movl (%rsi), %eax\n",
            "    ret\n",
        )));
        assert!(out.contains("movl -16(%rsi), %eax"), "{out}");
        assert!(!out.contains("subq"), "{out}");
    }

    #[test]
    fn a_store_consumer_folds() {
        let out = run_pass(&format!(
            "f:\n.cfi_startproc\n    # LCCC_RET_RDX 0\n    addq $24, %rdx\n    movq %rax, (%rdx)\n    ret\n.cfi_endproc\n"
        ));
        assert!(out.contains("movq %rax, 24(%rdx)"), "{out}");
    }

    #[test]
    fn a_sib_base_folds() {
        let out = run_pass(&frame(concat!(
            "    addq $64, %rdi\n",
            "    movl (%rdi, %rax, 4), %ecx\n",
            "    ret\n",
        )));
        assert!(out.contains("movl 64(%rdi, %rax, 4), %ecx"), "{out}");
    }

    #[test]
    fn a_zero_total_displacement_is_spelled_bare() {
        let out = run_pass(&frame(concat!(
            "    addq $8, %rdi\n",
            "    movq -8(%rdi), %rax\n",
            "    ret\n",
        )));
        assert!(out.contains("movq (%rdi), %rax"), "{out}");
    }

    #[test]
    fn a_live_register_after_the_consumer_declines() {
        let out = run_pass(&frame(concat!(
            "    addq $8, %rdi\n",
            "    movq (%rdi), %rax\n",
            "    movq %rdi, %rdx\n",
            "    ret\n",
        )));
        assert!(out.contains("addq $8, %rdi"), "{out}");
    }

    #[test]
    fn a_second_mention_in_the_consumer_declines() {
        // RMW destination: `addq (%rdi), %rdi` reads the un-adjusted value.
        let out = run_pass(&frame(concat!(
            "    addq $8, %rdi\n",
            "    addq (%rdi), %rdi\n",
            "    movq %rdi, %rax\n",
            "    ret\n",
        )));
        assert!(out.contains("addq $8, %rdi"), "{out}");
    }

    #[test]
    fn the_register_as_index_declines() {
        let out = run_pass(&frame(concat!(
            "    addq $8, %rdi\n",
            "    movl (%rax, %rdi, 4), %ecx\n",
            "    ret\n",
        )));
        assert!(out.contains("addq $8, %rdi"), "{out}");
    }

    #[test]
    fn observed_flags_decline() {
        // The consumer itself reads the addq's flags.
        let out = run_pass(&frame(concat!(
            "    addq $8, %rdi\n",
            "    cmovcq (%rdi), %rax\n",
            "    ret\n",
        )));
        assert!(out.contains("addq $8, %rdi"), "{out}");
    }

    #[test]
    fn a_later_flag_reader_declines() {
        let out = run_pass(&frame(concat!(
            "    addq $8, %rdi\n",
            "    movq (%rdi), %rdi\n",
            "    jc .L1\n",
            ".L1:\n",
            "    ret\n",
        )));
        assert!(out.contains("addq $8, %rdi"), "{out}");
    }

    #[test]
    fn rsp_and_rbp_never_fold() {
        let out = run_pass(&frame(concat!(
            "    addq $16, %rsp\n",
            "    movq (%rsp), %rax\n",
            "    ret\n",
        )));
        assert!(out.contains("addq $16, %rsp"), "{out}");
    }

    /// `ret` reads the integer return registers. A return register is dead at
    /// `ret` only when the prologue marker says the function does not return
    /// through it; here `%rax` is the return value, so the fold must decline.
    #[test]
    fn a_return_register_base_before_ret_declines() {
        let body = "    addq $4, %rax\n    movl $5, (%rax)\n    ret\n";
        let out = run_pass(&format!(
            "f:\n.cfi_startproc\n    # LCCC_RET_RAX 1\n    # LCCC_RET_RDX 0\n{body}.cfi_endproc\n"
        ));
        assert!(out.contains("addq $4, %rax"), "{out}");
        assert!(out.contains("movl $5, (%rax)"), "{out}");
    }

    /// A marker that says the `ret` does not read `%rdx` lets the fold proceed,
    /// because `%rdx` is then dead at `ret` like any other caller-saved family.
    #[test]
    fn a_return_register_base_folds_when_marked_unread() {
        let body = "    addq $4, %rdx\n    movl $5, (%rdx)\n    ret\n";
        let out = run_pass(&format!(
            "f:\n.cfi_startproc\n    # LCCC_RET_RAX 1\n    # LCCC_RET_RDX 0\n{body}.cfi_endproc\n"
        ));
        assert!(out.contains("movl $5, 4(%rdx)"), "{out}");
    }

    /// No marker is the conservative answer: `ret` alone is not proof that a
    /// return register is dead.
    #[test]
    fn a_return_register_base_without_marker_declines() {
        let out = run_pass(&frame("    addq $4, %rdx\n    movl $5, (%rdx)\n    ret\n"));
        assert!(out.contains("addq $4, %rdx"), "{out}");
    }

    #[test]
    fn a_callee_saved_base_before_ret_declines() {
        // %rbx would need an in-block overwrite proof; `ret` alone is not one.
        let out = run_pass(&frame(concat!(
            "    addq $8, %rbx\n",
            "    movq (%rbx), %rax\n",
            "    ret\n",
        )));
        assert!(out.contains("addq $8, %rbx"), "{out}");
    }

    #[test]
    fn an_intervening_instruction_declines() {
        let out = run_pass(&frame(concat!(
            "    addq $8, %rdi\n",
            "    movq %rsi, %rcx\n",
            "    movq (%rdi), %rax\n",
            "    ret\n",
        )));
        assert!(out.contains("addq $8, %rdi"), "{out}");
    }

    #[test]
    fn an_addl_width_mismatch_declines() {
        let out = run_pass(&frame(concat!(
            "    addl $8, %edi\n",
            "    movq (%rdi), %rax\n",
            "    ret\n",
        )));
        assert!(out.contains("addl $8, %edi"), "{out}");
    }

    #[test]
    fn a_call_consumer_declines() {
        let out = run_pass(&frame(concat!(
            "    addq $8, %rdi\n",
            "    call g@PLT\n",
            "    ret\n",
        )));
        assert!(out.contains("addq $8, %rdi"), "{out}");
    }

    #[test]
    fn symbolic_and_hex_displacements_decline_without_gluing() {
        // Non-PIC `leaq sym(%rsi)` / `sym2(%rsi)` / `sym-8(%rsi)` / `sym+8(%rsi)`
        // / `0x10(%rsi)` must not glue the constant onto the symbol/prefix.
        for mem in [
            "dist_code(%rsi)",
            "foo2(%rsi)",
            "foo-8(%rsi)",
            "sym+8(%rsi)",
            "0x10(%rsi)",
        ] {
            let out = run_pass(&frame(&format!(
                "    addq $256, %rsi\n    leaq {mem}, %r10\n    ret\n"
            )));
            assert!(out.contains("addq $256, %rsi"), "{mem}: {out}");
            assert!(out.contains(&format!("leaq {mem}, %r10")), "{mem}: {out}");
        }
    }

    #[test]
    fn segment_prefix_preserves_prefix() {
        let out = run_pass(&frame(concat!(
            "    addq $16, %rdi\n",
            "    movq %gs:(%rdi), %rax\n",
            "    ret\n",
        )));
        assert!(out.contains("movq %gs:16(%rdi), %rax"), "{out}");
        assert!(!out.contains("addq"), "{out}");
    }
}
