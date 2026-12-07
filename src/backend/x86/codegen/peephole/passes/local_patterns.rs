//! Local peephole pattern matching passes.
//!
//! Merges 7 simple local passes into a single linear scan (`combined_local_pass`)
//! to avoid redundant iteration over the lines array. Also includes
//! `fuse_movq_ext_truncation` which fuses movq + extension/truncation patterns.
//!
//! Merged passes in `combined_local_pass`:
//!   1. eliminate_redundant_movq_self: movq %reg, %reg (same src/dst)
//!   2. eliminate_reverse_move: movq %A,%B + movq %B,%A -> remove second
//!   3. eliminate_redundant_jumps: jmp to the immediately following label
//!   4. eliminate_cond_branch_inversion: jCC+jmp+label -> j!CC (inverted)
//!   5. eliminate_adjacent_store_load: store/load at same %rbp offset
//!   6. eliminate_redundant_zero_extend: redundant zero/sign extensions
//!   7. eliminate_redundant_xorl_zero: xorl %eax,%eax when %rax already zero

use super::super::types::*;
use super::dead_writes::{frame_slot_stable_in_range, parse_frame_slot};
use super::flag_peepholes::{FlagsEffect, flags_dead_after, flags_effect, walk_flag_consumers};
use super::fp_liveness::FpLiveness;
use super::helpers::{
    HIGH_BYTE_NAMES, get_dest_reg, has_implicit_reg_usage, implicit_read_reg_family,
    is_callee_saved_reg, is_read_modify_write, is_valid_gp_reg, parse_reg_to_reg_movq,
    replace_reg_family, replace_reg_name_exact, self_zeroing_full_write, src_mentions_family,
    writes_family, writes_family_full,
};
use super::liveness::FileLiveness;
use super::relay_and_lea::{
    CfiIndex, LazyDeadness, fam_written_only_as_dest, function_range, is_writable_family_gpr,
    line_refs_family, plain_gp_operand, provably_dead_lv, rbp_is_gpr_in_function,
    splice_lea_into_mem_operand, split_two_operands,
};

#[cfg(test)]
mod branch_inversion_tests {
    use super::*;

    fn run(asm: &str) -> Vec<String> {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        combined_local_pass(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect()
    }

    #[test]
    fn branch_rewrites_preserve_every_pinned_participant() {
        for (asm, participants) in [
            (
                "f:\nje .Lyes\njmp .Lno\n.Lyes:\nret\n.Lno:\nret\n",
                vec![1, 2],
            ),
            (
                "f:\nje .Lalt\nmovq $1, %rax\njmp .Lend\n.Lalt:\nmovq $2, %rax\n.Lend:\nret\n",
                vec![1, 2, 3],
            ),
        ] {
            for pin in participants {
                let mut store = LineStore::new(asm.into());
                let mut infos: Vec<_> = (0..store.len())
                    .map(|i| classify_line(store.get(i)))
                    .collect();
                infos[pin].pinned = true;
                combined_local_pass(&mut store, &mut infos);
                let out: Vec<_> = (0..store.len())
                    .filter(|&i| !infos[i].is_nop())
                    .map(|i| store.get(i).trim_ascii())
                    .collect();
                assert_eq!(out, asm.lines().collect::<Vec<_>>(), "pin={pin}");
                assert!(infos[pin].pinned);
            }
        }
    }

    #[test]
    fn branch_chain_builds_one_exact_reference_index() {
        use super::super::dead_writes::LABEL_REF_BUILDS;
        let mut asm = "f:\n".to_string();
        for i in 0..256 {
            asm.push_str(&format!("testq %rax, %rax\nje .Lt{i}\n.Lempty{i}:\njmp .Lf{i}\n.Lt{i}:\naddq $1, %rax\n.Lf{i}:\n"));
        }
        asm.push_str("ret\n");
        let before = LABEL_REF_BUILDS.with(std::cell::Cell::get);
        let out = run(&asm);
        let after = LABEL_REF_BUILDS.with(std::cell::Cell::get);
        assert_eq!(after - before, 1);
        assert_eq!(
            out.iter().filter(|line| line.starts_with("jne ")).count(),
            256
        );
    }

    /// hot_web_loop after phi coalescing emptied the common arm: the
    /// fallthrough-only `.LBB4` no longer blocks the inversion.
    #[test]
    fn inverts_across_an_emptied_fallthrough_only_block() {
        let out = run(concat!(
            "f:\n",
            "    testq %rax, %rax\n",
            "je .LBB5\n",
            ".LBB4:\n",
            "    jmp .LBB6\n",
            ".LBB5:\n",
            "    addq $1, %rbx\n",
            ".LBB6:\n",
            "    ret\n",
        ));
        assert_eq!(
            out,
            [
                "f:",
                "testq %rax, %rax",
                "jne .LBB6",
                ".LBB4:",
                ".LBB5:",
                "addq $1, %rbx",
                ".LBB6:",
                "ret"
            ]
        );
    }

    /// A label some other jump (or a jump table) enters keeps its `jmp`:
    /// deleting it would let that predecessor fall into the wrong arm.
    #[test]
    fn keeps_the_jump_when_the_middle_label_is_a_branch_target() {
        for other in [
            "    jmp .LBB4\n",
            "    .long .LBB4-.Ljt\n",
            "    leaq .LBB4(%rip), %rcx\n",
        ] {
            let asm = format!(
                "f:\n    testq %rax, %rax\nje .LBB5\n.LBB4:\n    jmp .LBB6\n.LBB5:\n    addq $1, %rbx\n.LBB6:\n    ret\n{other}"
            );
            let out = run(&asm);
            assert!(out.iter().any(|l| l == "je .LBB5"), "{other}: {out:?}");
            assert!(out.iter().any(|l| l == "jmp .LBB6"), "{other}: {out:?}");
        }
    }

    /// The jcc target itself between the jumps is not a skippable label.
    #[test]
    fn does_not_cross_the_conditional_target() {
        let out = run(concat!(
            "f:\n",
            "    testq %rax, %rax\n",
            "je .LBB5\n",
            ".LBB5:\n",
            "    jmp .LBB6\n",
            ".LBB7:\n",
            "    ret\n",
            ".LBB6:\n",
            "    ret\n",
        ));
        assert!(out.iter().any(|l| l == "jmp .LBB6"), "{out:?}");
    }
}

#[cfg(test)]
mod nonzero_bitcount_staging_tests {
    use super::*;

    fn run(asm: &str) -> Vec<String> {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        combined_local_pass(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect()
    }

    #[test]
    fn removes_exact_bsf_and_bsr_preloads_at_both_widths() {
        let out = run(concat!(
            "    movq %rdi, %rax\n",
            "    bsfq %rdi, %rax\n",
            "    movl %ecx, %r9d\n",
            "    bsrl %ecx, %r9d\n",
            "    ret\n",
        ));
        assert_eq!(out, vec!["bsfq %rdi, %rax", "bsrl %ecx, %r9d", "ret"]);
    }

    #[test]
    fn refuses_different_source_destination_or_width() {
        let out = run(concat!(
            "    movq %rdi, %rax\n",
            "    bsfq %rsi, %rax\n",
            "    movq %rcx, %r9\n",
            "    bsfl %ecx, %r9d\n",
            "    ret\n",
        ));
        assert!(out.iter().any(|x| x == "movq %rdi, %rax"));
        assert!(out.iter().any(|x| x == "movq %rcx, %r9"));
    }

    #[test]
    fn preinitialises_single_move_phi_diamond() {
        let out = run(concat!(
            "    cmpl %edx, %eax\n",
            "    jne .Lalt\n",
            ".Lfall:\n",
            "    movq %rdx, %r9\n",
            "    jmp .Lmerge\n",
            ".Lalt:\n",
            "    movl (%rsi,%r8,4), %r9d\n",
            ".Lmerge:\n",
            "    ret\n",
        ));
        assert!(
            out.windows(2)
                .any(|w| { w == ["movq %rdx, %r9".to_string(), ".Lfall:".to_string()] })
        );
        assert!(out.iter().any(|x| x == "je .Lmerge"));
        assert!(!out.iter().any(|x| x == "jmp .Lmerge"));
    }

    #[test]
    fn refuses_targeted_fallthrough_or_alt_reading_destination() {
        let targeted = run(concat!(
            "    jmp .Lfall\n",
            "    jne .Lalt\n",
            ".Lfall:\n",
            "    movq %rdx, %r9\n",
            "    jmp .Lmerge\n",
            ".Lalt:\n",
            "    movl (%rsi), %r9d\n",
            ".Lmerge:\n",
            "    ret\n",
        ));
        assert!(targeted.iter().any(|x| x == "jmp .Lmerge"));

        let reads_dst = run(concat!(
            "    jne .Lalt\n",
            "    movq %rdx, %r9\n",
            "    jmp .Lmerge\n",
            ".Lalt:\n",
            "    movl (%r9), %r9d\n",
            ".Lmerge:\n",
            "    ret\n",
        ));
        assert!(reads_dst.iter().any(|x| x == "jmp .Lmerge"));
    }

    #[test]
    fn refuses_memory_source_init_and_hoists_stack_slot() {
        // A user-memory init may fault on the path it is hoisted onto:
        // `c ? *p : *q` with a NULL p must never touch *p when c selects q.
        // The load must stay inside its arm.
        let user_mem = run(concat!(
            "    jne .Lalt\n",
            "    movl (%rsi), %r9d\n",
            "    jmp .Lmerge\n",
            ".Lalt:\n",
            "    movl (%rdx), %r9d\n",
            ".Lmerge:\n",
            "    ret\n",
        ));
        assert!(user_mem.iter().any(|x| x == "jmp .Lmerge"));
        assert!(!user_mem.iter().any(|x| x == "je .Lmerge"));

        // Indexed/scaled addressing is rejected even on the stack bases: a
        // scaled index can leave the frame.
        let indexed = run(concat!(
            "    jne .Lalt\n",
            "    movl -8(%rbp,%rcx,4), %r9d\n",
            "    jmp .Lmerge\n",
            ".Lalt:\n",
            "    movq %rdx, %r9\n",
            ".Lmerge:\n",
            "    ret\n",
        ));
        assert!(indexed.iter().any(|x| x == "jmp .Lmerge"));

        // A plain spill-slot reload reads inside the established frame and
        // is safe to preinitialise.
        let stack_slot = run(concat!(
            "    jne .Lalt\n",
            "    movl -12(%rbp), %r9d\n",
            "    jmp .Lmerge\n",
            ".Lalt:\n",
            "    movq %rdx, %r9\n",
            ".Lmerge:\n",
            "    ret\n",
        ));
        assert!(stack_slot.iter().any(|x| x == "je .Lmerge"));
        assert!(!stack_slot.iter().any(|x| x == "jmp .Lmerge"));

        // Immediates cannot fault either.
        let imm = run(concat!(
            "    jne .Lalt\n",
            "    movl $7, %r9d\n",
            "    jmp .Lmerge\n",
            ".Lalt:\n",
            "    movq %rdx, %r9\n",
            ".Lmerge:\n",
            "    ret\n",
        ));
        assert!(imm.iter().any(|x| x == "je .Lmerge"));
        assert!(!imm.iter().any(|x| x == "jmp .Lmerge"));
    }
}

/// Return which stack base register (`(%rsp)` vs `(%rbp)`) a line uses, if any.
/// Used to ensure an adjacent store and load refer to the SAME slot (same base),
/// so a numeric offset equality is meaningful.
fn line_stack_base(trimmed: &str) -> Option<&'static str> {
    if trimmed.contains("(%rsp)") {
        Some("rsp")
    } else if trimmed.contains("(%rbp)") {
        Some("rbp")
    } else {
        None
    }
}

/// Format a stack offset string for text matching/generation.
/// Checks context to decide between (%rbp) and (%rsp).
/// Convert a 64-bit register name to its 32-bit equivalent.
/// High registers (%r8-%r15) get 'd' suffix, classic regs use 'e' prefix form.
fn reg_64_to_32(r64: &str) -> String {
    match r64 {
        "%rax" => "%eax".into(),
        "%rcx" => "%ecx".into(),
        "%rdx" => "%edx".into(),
        "%rbx" => "%ebx".into(),
        "%rsp" => "%esp".into(),
        "%rbp" => "%ebp".into(),
        "%rsi" => "%esi".into(),
        "%rdi" => "%edi".into(),
        _ if r64.starts_with("%r") => format!("{}d", r64),
        _ => String::new(),
    }
}

/// 64-bit register name WITHOUT a leading `%` to its 32-bit sub-register.
///
/// Only `%r8`-`%r15` take the `d` suffix; the eight classic registers change
/// their `r` prefix to `e`. Appending `d` unconditionally produces names like
/// `rdxd`, which no assembler accepts — this rejected valid programs at the
/// integrated-assembler stage (observed building expat's xmlparse.c at -O2).
fn bare_reg_64_to_32(r64: &str) -> Option<String> {
    Some(match r64 {
        "rax" => "eax".into(),
        "rcx" => "ecx".into(),
        "rdx" => "edx".into(),
        "rbx" => "ebx".into(),
        "rsp" => "esp".into(),
        "rbp" => "ebp".into(),
        "rsi" => "esi".into(),
        "rdi" => "edi".into(),
        _ if r64.starts_with('r')
            && !r64[1..].is_empty()
            && r64[1..].chars().all(|c| c.is_ascii_digit()) =>
        {
            format!("{}d", r64)
        }
        // Already a 32-bit name: leave it alone.
        _ if r64.starts_with('e') || r64.ends_with('d') => r64.to_string(),
        _ => return None,
    })
}

fn stack_offset_str(offset: i32, context: &str) -> String {
    if context.contains("(%rsp)") {
        format!("{}(%rsp)", offset)
    } else {
        format!("{}(%rbp)", offset)
    }
}

/// Forward the low bytes of an immediately preceding plain GP stack store.
/// Keep the load opcode: its signedness, destination width and upper-bit
/// writes are observable, even when source and destination share a family.
/// Exact address equality avoids the global offset map's base/alias questions.
fn adjacent_gp_stack_load(store: &str, load: &str) -> Option<String> {
    let (sm, so) = store.trim_ascii().split_once(char::is_whitespace)?;
    let sw = match sm {
        "movb" => MoveSize::B,
        "movw" => MoveSize::W,
        "movl" => MoveSize::L,
        "movq" => MoveSize::Q,
        _ => return None,
    };
    let (src, address) = so.split_once(',')?;
    let src = src.trim_ascii();
    let address = address.trim_ascii();
    let sr = register_family_fast(src);
    if !is_valid_gp_reg(sr) || matches!(sr, 4 | 5) || src != reg_id_to_name(sr, sw) {
        return None; // In particular, AH is not AL despite the same family.
    }
    let displacement = address
        .strip_suffix("(%rsp)")
        .or_else(|| address.strip_suffix("(%rbp)"))?;
    if !displacement.is_empty() && displacement.parse::<i32>().is_err() {
        return None;
    }
    let (lm, lo) = load.trim_ascii().split_once(char::is_whitespace)?;
    let (rw, dw) = match lm {
        "movb" => (MoveSize::B, MoveSize::B),
        "movw" => (MoveSize::W, MoveSize::W),
        "movl" => (MoveSize::L, MoveSize::L),
        "movq" => (MoveSize::Q, MoveSize::Q),
        "movzbw" | "movsbw" => (MoveSize::B, MoveSize::W),
        "movzbl" | "movsbl" => (MoveSize::B, MoveSize::L),
        "movzbq" | "movsbq" => (MoveSize::B, MoveSize::Q),
        "movzwl" | "movswl" => (MoveSize::W, MoveSize::L),
        "movzwq" | "movswq" => (MoveSize::W, MoveSize::Q),
        "movslq" => (MoveSize::L, MoveSize::Q),
        _ => return None,
    };
    let (memory, dst) = lo.split_once(',')?;
    let dst = dst.trim_ascii();
    let dr = register_family_fast(dst);
    if memory.trim_ascii() != address
        || sw.byte_size() < rw.byte_size()
        || !is_valid_gp_reg(dr)
        || matches!(dr, 4 | 5)
        || dst != reg_id_to_name(dr, dw)
    {
        return None;
    }
    Some(format!("    {lm} {}, {dst}", reg_id_to_name(sr, rw)))
}

/// Run after compare/branch fusion: that pass proves boolean spill identity
/// from the original memory operands. Early register rewrites erase its proof.
/// Stores remain observable until ordinary dead-store analysis proves otherwise.
pub(super) fn forward_adjacent_gp_stack_loads(
    store: &mut LineStore,
    infos: &mut [LineInfo],
) -> bool {
    let mut changed = false;
    let len = store.len();
    for i in 0..len {
        if !matches!(infos[i].kind, LineKind::StoreRbp { .. }) {
            continue;
        }
        // A final boolean-spill fusion also owns this materialization
        // bundle. Keep its original memory operands: forwarding here can erase
        // a stronger fusion even after the CFG-aware branch pass has run.
        // This is only a profitability refusal, not a semantic exception.
        if matches!(infos[i].kind, LineKind::StoreRbp { reg: 0, .. }) {
            let mut prior = (0..i)
                .rev()
                .filter(|&k| !debug_transparent(store, infos[k], k));
            if let (Some(ext), Some(set)) = (prior.next(), prior.next()) {
                if matches!(infos[set].kind, LineKind::SetCC { reg: 0 })
                    && matches!(
                        infos[ext].ext_kind,
                        ExtKind::MovzbqAlRax | ExtKind::ProducerMovzbToEax
                    )
                {
                    continue;
                }
            }
        }
        let j = next_non_debug(store, infos, i + 1, len);
        if j < len && all_editable(infos, &[i, j]) {
            if let Some(text) = adjacent_gp_stack_load(store.get(i), store.get(j)) {
                // A full-width self copy is a real no-op; leave the old raw
                // load text available to any later memory-census consumer.
                if classify_line(&text).kind == LineKind::SelfMove {
                    mark_nop(&mut infos[j]);
                } else {
                    replace_line(store, &mut infos[j], j, text);
                }
                changed = true;
            }
        }
    }
    changed
}

/// A full-width 256-bit vector move mnemonic. All eight spellings move the
/// same 32 bytes bit-exactly; the int/float domain distinction is a bypass
/// hint, not a semantic one.
fn is_ymm_full_move(mn: &str) -> bool {
    matches!(
        mn,
        "vmovdqu" | "vmovdqa" | "vmovups" | "vmovaps" | "vmovupd" | "vmovapd"
    )
}

/// Split `"<mn> <a>, <b>"` into `(mn, a, b)` for a two-operand line.
fn split_mn_two_ops(trimmed: &str) -> Option<(&str, &str, &str)> {
    let (mn, rest) = trimmed.split_once(char::is_whitespace)?;
    let (a, b) = rest.split_once(',')?;
    Some((mn, a.trim_ascii(), b.trim_ascii()))
}

/// Delete the reload of a `vmovdqu %ymmN, OFF(%rsp|%rbp)` /
/// `vmov* OFF(...), %ymmN` ADJACENT pair: between two adjacent lines
/// neither the slot nor the register can change, and a full-width 256-bit
/// reload of the register just stored is the identity.
///
/// This is the YMM tier `store_forwarding` does not model (its slot
/// mappings stop at `MoveSize::DQ`); the shape is the call boundary of a
/// `%ymm`-marshalled vector — the capture store of an incoming `%ymm0`
/// argument followed by the argument load of a forwarding call, and the
/// hidden `%ymm0` return-buffer store followed by the `Return` reload
/// (`v8 f(v8 a){ return ext8(a); }` pays both pairs).
///
/// Refusals, all fail-closed:
/// * either line pinned, or the reload marked as a volatile access;
/// * operands not the exact same `OFF(%rsp)`/`OFF(%rbp)` text (no index,
///   no RIP, no symbol — textual equality of a pure frame slot);
/// * different `%ymm` registers (a cross-register pair is forwarding, not
///   identity; left to a stronger pass);
/// * any `%zmm` text in the ENCLOSING FUNCTION (scoped by
///   `.cfi_startproc`/`.cfi_endproc`, translation-unit fallback without
///   CFI): `vmov* mem, %ymmN` zeroes bits 256..511 of the bank, so with
///   AVX-512 state live the reload has an architectural effect beyond
///   the 32 bytes (exactly the upper-zeroing hazard `store_forwarding`
///   documents one tier down).  Across function boundaries the uppers
///   are dead ABI state, so a `%zmm` neighbour does not veto the fold;
/// * any `xsave` family instruction (inline asm) in the same scope:
///   XSAVE serialises zmm bits 256..511 to memory WITHOUT naming
///   `%zmm`, so the saved image would observe the un-zeroed uppers.
///   `xrstor` only writes registers and needs no screen, but the one
///   substring covers the whole family and this shape never appears in
///   compiled code.
pub(super) fn forward_adjacent_ymm_self_reloads(
    store: &mut LineStore,
    infos: &mut [LineInfo],
) -> bool {
    let len = store.len();
    // Per-FUNCTION AVX-512 screen.  The LineStore carries the whole
    // translation unit, and zmm upper state is dead across function
    // boundaries (caller-saved; a callee reading it unwritten is reading
    // ABI garbage), so one `%zmm` function must not veto folds in its
    // `%ymm`-only neighbours.  Functions are delimited by
    // `.cfi_startproc`/`.cfi_endproc` exactly as
    // `pin_address_taken_stack_slots` scopes its taken-slot sets; with no
    // CFI boundaries at all (unit-test snippets, unwind info disabled)
    // the screen falls back to one translation-unit-wide region, and any
    // instruction in a gap BETWEEN functions sits in a region marked
    // hazardous outright.
    let mut region_of = vec![0u32; len];
    let mut region_hazard: Vec<bool> = vec![false];
    {
        let mut cur = 0u32; // region 0: file prologue, or the whole TU
        for i in 0..len {
            if infos[i].is_nop() {
                continue;
            }
            if infos[i].is_cfi_start() {
                region_hazard.push(false);
                cur = (region_hazard.len() - 1) as u32;
            }
            region_of[i] = cur;
            let t = infos[i].trimmed(store.get(i));
            if t.contains("%zmm") || t.contains("vzeroall") || t.contains("xsave") {
                region_hazard[cur as usize] = true;
            }
            if infos[i].is_cfi_end() {
                region_hazard.push(true); // gap region: fail closed
                cur = (region_hazard.len() - 1) as u32;
            }
        }
        // Without any `.cfi_startproc` the single region 0 already holds
        // the translation-unit-wide answer, matching the TU fallback of
        // `pin_address_taken_stack_slots`.
    }
    let mut changed = false;
    for i in 0..len {
        // A deleted line's LineInfo still exposes its stale text through
        // `trimmed`; matching a store that no longer executes would let
        // this fold delete a live reload.  Skip deleted lines outright.
        if infos[i].is_nop() {
            continue;
        }
        if region_hazard[region_of[i] as usize] {
            continue;
        }
        let st = infos[i].trimmed(store.get(i));
        let Some((smn, sreg, smem)) = split_mn_two_ops(st) else {
            continue;
        };
        if !is_ymm_full_move(smn) || !sreg.starts_with("%ymm") {
            continue;
        }
        let plain_frame_slot = smem
            .strip_suffix("(%rsp)")
            .or_else(|| smem.strip_suffix("(%rbp)"))
            .is_some_and(|d| d.is_empty() || d.parse::<i64>().is_ok());
        if !plain_frame_slot {
            continue;
        }
        let j = next_non_debug(store, infos, i + 1, len);
        if j >= len || !all_editable(infos, &[i, j]) || infos[j].volatile_access {
            continue;
        }
        let ld = infos[j].trimmed(store.get(j));
        let Some((lmn, lmem, lreg)) = split_mn_two_ops(ld) else {
            continue;
        };
        if is_ymm_full_move(lmn) && lmem == smem && lreg == sreg {
            mark_nop(&mut infos[j]);
            changed = true;
        }
    }
    changed
}

/// A full-width 128-bit vector move mnemonic (SSE and VEX spellings).
fn is_xmm_full_move(mn: &str) -> bool {
    matches!(
        mn,
        "movdqu" | "movdqa" | "movups" | "movaps" | "movupd" | "movapd"
    ) || is_ymm_full_move(mn)
}

/// The displacement of a plain `D(%rsp)` suffix, `(%rsp)` counting as 0.
/// `None` for anything else (index, `%rbp`, symbol, RIP).
fn rsp_disp_of(mem: &str) -> Option<i64> {
    let d = mem.strip_suffix("(%rsp)")?;
    if d.is_empty() {
        Some(0)
    } else {
        d.parse::<i64>().ok()
    }
}

/// Every `D(%rsp)` displacement mentioned anywhere in `line`, with `None`
/// yielded for a malformed or indexed `(%rsp` form so the caller can
/// refuse. Scans RIGHT-anchored on `(%rsp)` occurrences and back-parses
/// the displacement digits.
fn each_rsp_disp(line: &str, mut f: impl FnMut(Option<i64>)) {
    let bytes = line.as_bytes();
    let mut from = 0usize;
    while let Some(pos) = line[from..].find("(%rsp") {
        let open = from + pos;
        let after = open + 5; // index just past "(%rsp"
        if bytes.get(after) != Some(&b')') {
            f(None); // "(%rsp," indexed or truncated: not a plain slot
            from = after;
            continue;
        }
        // Back-parse [-+]?digits immediately before '('.
        let mut start = open;
        while start > 0 && bytes[start - 1].is_ascii_digit() {
            start -= 1;
        }
        if start > 0 && (bytes[start - 1] == b'-' || bytes[start - 1] == b'+') {
            start -= 1;
        }
        let disp = if start == open {
            Some(0)
        } else {
            line[start..open].parse::<i64>().ok()
        };
        f(disp);
        from = after + 1;
    }
}

/// Delete a full-width `%xmm`/`%ymm` store to a plain `D(%rsp)` frame slot
/// whose SUFFIX — every line from the store to the function's `ret` — is a
/// straight-line run that provably cannot observe the slot.  The shape is
/// the hidden vector-return buffer write after the last call of a
/// round-trip caller (`v8 f(v8 a){ return ext8(a); }` keeps
/// `vmovdqu %ymm0, 48(%rsp)` in its epilogue once the paired reload is
/// folded away): the value is already in the return register, the slot is
/// dead, and the store costs a cacheline dirty + a store-buffer entry on
/// every call.
///
/// Soundness is purely suffix-local, which sidesteps the two channels that
/// make whole-function textual stack DSE unsound at this level:
/// * OUTGOING STACK ARGUMENTS: a callee reads the caller's `[0, K)` slots
///   with no textual `(%rsp)` reference in the caller — any `call` (or any
///   control transfer at all) in the suffix refuses the deletion;
/// * PRE-STORE POINTER ESCAPES: a `leaq D(%rsp), %r..` taken BEFORE the
///   store can be dereferenced later through a plain GP operand — any
///   indirect memory operand in the suffix refuses, so no read through
///   any pointer survives the screen.
///
/// Allowed suffix lines, everything else fail-closed:
/// * debug-transparent lines and deleted lines;
/// * memory-free instructions (no parenthesis at all, or `(%rip)`-only
///   constant pool reads — but no `xsave`/`xrstor`/`fnsave`/`fsave`/
///   `frstor` family, whose implicit windows exceed any operand text, and
///   no `push`/`pop`/`leave`/`enter`/`lea`, whose `%rsp` effects or
///   address materialisation are not memory operands);
/// * a plain `D(%rsp)` access whose conservative 64-byte window (the
///   widest single x86 access through a displacement operand) does not
///   overlap the stored `[D, D+width)` — refused outright once the stack
///   pointer has shifted;
/// * `addq $N, %rsp` (epilogue pop), after which any further `(%rsp)`
///   text refuses;
/// * the terminating `ret` — reaching it proves the store dead.
pub(super) fn delete_dead_vector_epilogue_stores(
    store: &mut LineStore,
    infos: &mut [LineInfo],
) -> bool {
    let len = store.len();
    let mut changed = false;
    'cand: for i in 0..len {
        if infos[i].is_nop() || infos[i].pinned || infos[i].volatile_access {
            continue;
        }
        let st = infos[i].trimmed(store.get(i));
        let Some((smn, sreg, smem)) = split_mn_two_ops(st) else {
            continue;
        };
        let width: i64 = if sreg.starts_with("%ymm") && is_ymm_full_move(smn) {
            32
        } else if sreg.starts_with("%xmm") && is_xmm_full_move(smn) {
            16
        } else {
            continue;
        };
        if st.contains('{') {
            continue; // EVEX writemask: not a plain full-width store
        }
        let Some(sdisp) = rsp_disp_of(smem) else {
            continue;
        };
        // Walk the suffix: at most SUFFIX_CAP live lines (epilogues are
        // short; anything longer is not the shape this pass is for).
        const SUFFIX_CAP: usize = 48;
        let mut live = 0usize;
        let mut frame_size: Option<i64> = None; // from `addq $N, %rsp`
        let mut j = i + 1;
        while j < len {
            if infos[j].is_nop() || debug_transparent(store, infos[j], j) {
                j += 1;
                continue;
            }
            // DIRECTIVE-LAW: selecting -- the walk reads each directive only
            // to find the function-end marker (CfiMark::End decodes exactly
            // the `.cfi_endproc` text this site compared before
            // classification cached it); reaching it without `ret` refuses
            // the candidate.  Every other directive is stepped because the
            // walk counts LIVE INSTRUCTIONS toward the epilogue shape and
            // rewrites none of the stepped lines -- a data-emitting
            // directive in the window changes no rsp-displacement fact the
            // shape match consumes.
            if infos[j].kind == LineKind::Directive {
                if infos[j].cfi == CfiMark::End {
                    continue 'cand;
                }
                j += 1;
                continue;
            }
            live += 1;
            if live > SUFFIX_CAP {
                continue 'cand;
            }
            let t = infos[j].trimmed(store.get(j));
            if is_plain_return(t) {
                // The return-address read is implicit: at `ret` the slot
                // sits at `frame_size(%rsp)` of the body (0 with no
                // `addq`), and everything at or above it is the caller's
                // (or the return address itself — the `movq %rax,(%rsp);
                // ret` computed-jump idiom must never lose its store).
                // Below it, the slot is this function's dead frame.
                let fsz = frame_size.unwrap_or(0);
                let in_dead_frame = if fsz > 0 {
                    sdisp >= 0 && sdisp + width <= fsz
                } else {
                    // Frameless: [0,8) is the return address; at/above 8
                    // is the callee-owned incoming-argument home area,
                    // dead at `ret`.
                    sdisp >= 8
                };
                if in_dead_frame {
                    mark_nop(&mut infos[i]);
                    changed = true;
                }
                continue 'cand;
            }
            // Control transfers, pointer-width stack ops, address
            // materialisation, frame-pointer text, implicit-window
            // save/restore families: refuse. (A label alone is refused
            // for strictness even though suffix reads are screened.)
            if infos[j].kind == LineKind::Label
                || infos[j].kind == LineKind::InlineAsm
                || t.starts_with('j')
                || t.starts_with("call")
                || t.starts_with("push")
                || t.starts_with("pop")
                || t.starts_with("lea")
                || t == "leave"
                || t.starts_with("enter")
                || t.contains("%rbp")
                || t.contains("xsave")
                || t.contains("xrstor")
                || t.contains("fnsave")
                || t.contains("fsave")
                || t.contains("frstor")
            {
                continue 'cand;
            }
            // The epilogue stack-pointer pop: records the frame size and
            // forbids any later `(%rsp)` text (displacements re-map).
            if let Some(n) = t
                .strip_prefix("addq $")
                .and_then(|r| r.strip_suffix(", %rsp"))
                .and_then(|n| n.parse::<i64>().ok())
            {
                if frame_size.replace(n).is_some() {
                    continue 'cand; // two pops: not a plain epilogue
                }
                j += 1;
                continue;
            }
            // Every remaining `%rsp` mention must be the base of a plain
            // memory operand — i.e. immediately preceded by `(`. This
            // refuses `subq $N, %rsp`, `movq %rsp, %r..`,
            // `andq $-32, %rsp`, AND the mixed form
            // `movq %rsp, 8(%rsp)` whose first `%rsp` is a value escape.
            {
                let bytes = t.as_bytes();
                let mut from = 0usize;
                while let Some(p) = t[from..].find("%rsp") {
                    let at = from + p;
                    if at == 0 || bytes[at - 1] != b'(' {
                        continue 'cand;
                    }
                    from = at + 4;
                }
            }
            if t.contains('(') {
                // Memory operands: only RIP-relative constant reads and
                // non-overlapping plain `D(%rsp)` slots may pass.
                let mut ok = true;
                let mut saw_rsp = false;
                each_rsp_disp(t, |d| match d {
                    Some(d) => {
                        saw_rsp = true;
                        // Conservative 64-byte access window (the widest
                        // single access through a displacement operand),
                        // and no slot access at all once the stack
                        // pointer has been popped.
                        if frame_size.is_some() || (d < sdisp + width && d + 64 > sdisp) {
                            ok = false;
                        }
                    }
                    None => ok = false,
                });
                if !ok {
                    continue 'cand;
                }
                if !saw_rsp {
                    let parens = t.matches('(').count();
                    if t.matches("(%rip)").count() != parens {
                        continue 'cand;
                    }
                }
            } else if !t.contains('%') {
                // Operand-less text: implicit-memory string/system ops
                // (`rep movsq`, `stosq`, ...) hide here. Allow only the
                // known memory-free set.
                if !matches!(
                    t,
                    "vzeroupper"
                        | "vzeroall"
                        | "endbr64"
                        | "cltq"
                        | "cltd"
                        | "cqto"
                        | "cwtl"
                        | "cbtw"
                        | "nop"
                        | "mfence"
                        | "lfence"
                        | "sfence"
                ) {
                    continue 'cand;
                }
            }
            // Register-only instructions (operands present, no memory
            // operand) are memory-free on x86-64 compiled C (`xlat`, the
            // lone implicit-memory register-form, is never emitted).
            j += 1;
        }
        // Fell off the line store without `ret`: refuse (loop ends).
    }
    changed
}

#[cfg(test)]
mod ymm_self_reload_tests {
    use super::*;

    fn run(asm: &str) -> (Vec<String>, bool) {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        let changed = forward_adjacent_ymm_self_reloads(&mut store, &mut infos);
        let lines = (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect();
        (lines, changed)
    }

    #[test]
    fn adjacent_identity_reload_is_deleted() {
        let (out, changed) = run(concat!(
            "    vmovdqu %ymm0, 96(%rsp)\n",
            "    vmovdqu 96(%rsp), %ymm0\n",
            "    call ext8@PLT\n",
            "    vmovdqu %ymm0, 48(%rsp)\n",
            "    vmovups 48(%rsp), %ymm0\n",
            "    ret\n",
        ));
        assert!(changed);
        assert!(!out.iter().any(|l| l == "vmovdqu 96(%rsp), %ymm0"));
        assert!(!out.iter().any(|l| l == "vmovups 48(%rsp), %ymm0"));
        // The stores stay: their slots may have other readers.
        assert!(out.iter().any(|l| l == "vmovdqu %ymm0, 96(%rsp)"));
        assert!(out.iter().any(|l| l == "vmovdqu %ymm0, 48(%rsp)"));
    }

    #[test]
    fn different_register_slot_or_distance_refuses() {
        // Different register.
        let (out, _) = run(concat!(
            "    vmovdqu %ymm0, 96(%rsp)\n",
            "    vmovdqu 96(%rsp), %ymm1\n",
            "    ret\n",
        ));
        assert!(out.iter().any(|l| l == "vmovdqu 96(%rsp), %ymm1"));
        // Different slot.
        let (out, _) = run(concat!(
            "    vmovdqu %ymm0, 96(%rsp)\n",
            "    vmovdqu 64(%rsp), %ymm0\n",
            "    ret\n",
        ));
        assert!(out.iter().any(|l| l == "vmovdqu 64(%rsp), %ymm0"));
        // An intervening instruction (the call clobbers %ymm0).
        let (out, _) = run(concat!(
            "    vmovdqu %ymm0, 96(%rsp)\n",
            "    call ext8@PLT\n",
            "    vmovdqu 96(%rsp), %ymm0\n",
            "    ret\n",
        ));
        assert!(out.iter().any(|l| l == "vmovdqu 96(%rsp), %ymm0"));
        // An indexed memory operand is not a plain frame slot.
        let (out, _) = run(concat!(
            "    vmovdqu %ymm0, 8(%rsp,%rax)\n",
            "    vmovdqu 8(%rsp,%rax), %ymm0\n",
            "    ret\n",
        ));
        assert!(out.iter().any(|l| l == "vmovdqu 8(%rsp,%rax), %ymm0"));
    }

    #[test]
    fn nopped_store_text_is_not_matched() {
        // A store deleted by an earlier fold still exposes stale text via
        // LineInfo::trimmed; the pair gate must not see it as a live store.
        let asm = concat!(
            "    vmovdqu %ymm0, 96(%rsp)\n",
            "    vmovdqu 96(%rsp), %ymm0\n",
            "    ret\n",
        );
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        mark_nop(&mut infos[0]); // the store is already gone
        let changed = forward_adjacent_ymm_self_reloads(&mut store, &mut infos);
        assert!(!changed);
        assert!(!infos[1].is_nop(), "reload of a deleted store must survive");
    }

    #[test]
    fn xsave_in_function_refuses() {
        // XSAVE serialises zmm uppers to memory without `%zmm` text; the
        // skipped reload's upper-zeroing would be observable in the image.
        let (out, changed) = run(concat!(
            "    vmovdqu %ymm0, 96(%rsp)\n",
            "    vmovdqu 96(%rsp), %ymm0\n",
            "    xsave (%rdi)\n",
            "    ret\n",
        ));
        assert!(!changed);
        assert!(out.iter().any(|l| l == "vmovdqu 96(%rsp), %ymm0"));
    }

    #[test]
    fn zmm_in_function_refuses_upper_zeroing_elision() {
        // `vmovdqu mem, %ymm0` zeroes zmm0 bits 256..511; with AVX-512
        // state in the function the reload has an architectural effect.
        let (out, changed) = run(concat!(
            "    vmovdqu %ymm0, 96(%rsp)\n",
            "    vmovdqu 96(%rsp), %ymm0\n",
            "    vmovdqu64 %zmm1, (%rdi)\n",
            "    ret\n",
        ));
        assert!(!changed);
        assert!(out.iter().any(|l| l == "vmovdqu 96(%rsp), %ymm0"));
    }

    #[test]
    fn zmm_screen_is_scoped_per_function() {
        // A `%zmm` NEIGHBOUR function must not veto the fold in a
        // `%ymm`-only function (zmm uppers are dead across the boundary),
        // while the hazard function itself still refuses.
        let (out, changed) = run(concat!(
            "    .cfi_startproc\n",
            "    vmovdqu %ymm0, 96(%rsp)\n",
            "    vmovdqu 96(%rsp), %ymm0\n",
            "    ret\n",
            "    .cfi_endproc\n",
            "    .cfi_startproc\n",
            "    vmovdqu %ymm0, 48(%rsp)\n",
            "    vmovdqu 48(%rsp), %ymm0\n",
            "    vmovdqu64 %zmm1, (%rdi)\n",
            "    ret\n",
            "    .cfi_endproc\n",
        ));
        assert!(changed);
        assert!(
            !out.iter().any(|l| l == "vmovdqu 96(%rsp), %ymm0"),
            "clean function folds despite the zmm neighbour"
        );
        assert!(
            out.iter().any(|l| l == "vmovdqu 48(%rsp), %ymm0"),
            "zmm function keeps its reload"
        );
    }
}

#[cfg(test)]
mod dead_vector_epilogue_store_tests {
    use super::*;

    fn run(asm: &str) -> (Vec<String>, bool) {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        let changed = delete_dead_vector_epilogue_stores(&mut store, &mut infos);
        let lines = (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect();
        (lines, changed)
    }

    #[test]
    fn framed_epilogue_ymm_store_is_deleted() {
        // The ret256 round-trip epilogue: the slot [48,80) lies inside the
        // 104-byte popped frame and nothing between store and ret reads it.
        let (out, changed) = run(concat!(
            "    vmovdqu %ymm0, 48(%rsp)\n",
            "    addq $104, %rsp\n",
            "    .cfi_def_cfa_offset 8\n",
            "    ret\n",
        ));
        assert!(changed);
        assert!(!out.iter().any(|l| l == "vmovdqu %ymm0, 48(%rsp)"));
        assert!(out.iter().any(|l| l == "ret"));
    }

    #[test]
    fn framed_epilogue_xmm_store_is_deleted() {
        let (out, changed) = run(concat!(
            "    movaps %xmm1, 16(%rsp)\n",
            "    addq $40, %rsp\n",
            "    ret\n",
        ));
        assert!(changed);
        assert!(!out.iter().any(|l| l == "movaps %xmm1, 16(%rsp)"));
    }

    #[test]
    fn slot_at_or_past_frame_edge_is_kept() {
        // [40, 72) straddles the 64-byte frame: above the pop it is the
        // caller's memory (return address / caller frame) — must stay.
        for asm in [
            concat!(
                "    vmovdqu %ymm0, 40(%rsp)\n",
                "    addq $64, %rsp\n",
                "    ret\n",
            ),
            concat!(
                "    vmovdqu %ymm0, 64(%rsp)\n",
                "    addq $64, %rsp\n",
                "    ret\n",
            ),
            // Negative displacement: not this function's popped frame.
            concat!(
                "    vmovdqu %ymm0, -32(%rsp)\n",
                "    addq $64, %rsp\n",
                "    ret\n",
            ),
        ] {
            let (_, changed) = run(asm);
            assert!(!changed, "frame-edge store must be kept:\n{asm}");
        }
    }

    #[test]
    fn frameless_return_address_region_is_kept() {
        // No `addq`: [0,8) is the return address; `movq %rax, (%rsp); ret`
        // style rewrites (and anything below 8) must never be deleted.
        let (_, changed) = run(concat!("    movaps %xmm0, (%rsp)\n", "    ret\n",));
        assert!(!changed);
        // At/above 8 in a frameless function is the dead incoming-argument
        // area: deletable.
        let (out, changed) = run(concat!("    movaps %xmm0, 16(%rsp)\n", "    ret\n",));
        assert!(changed);
        assert!(!out.iter().any(|l| l == "movaps %xmm0, 16(%rsp)"));
    }

    #[test]
    fn any_suffix_hazard_refuses() {
        for suffix in [
            "    call ext@PLT\n",            // outgoing stack args invisible
            "    jmp .Ltail\n",              // control leaves the suffix
            "    popq %rbx\n",               // pointer-width stack op
            "    leaq 48(%rsp), %rdi\n",     // address escape
            "    leave\n",                   // frame-pointer epilogue
            "    movq %rbp, %rsp\n",         // frame-pointer text
            "    xsave 0(%rsp)\n",           // implicit-window state save
            "    movq (%rax), %rcx\n",       // indirect read (escaped ptr)
            "    movq %rsp, %rax\n",         // stack-pointer value escape
            "    subq $32, %rsp\n",          // stack re-extension
            "    vmovdqu 48(%rsp), %ymm1\n", // direct overlapping read
            "    vmovdqu 16(%rsp), %ymm1\n", // 64-byte window overlap
            "    rep movsq\n",               // implicit-memory string op
            "    movq %rax, 0(%rsp,%rcx)\n", // indexed rsp operand
        ] {
            let asm =
                format!("    vmovdqu %ymm0, 48(%rsp)\n{suffix}    addq $104, %rsp\n    ret\n");
            let (out, changed) = run(&asm);
            assert!(!changed, "hazard must refuse deletion: {suffix:?}");
            assert!(out.iter().any(|l| l == "vmovdqu %ymm0, 48(%rsp)"));
        }
    }

    #[test]
    fn disjoint_slot_access_and_rip_reads_are_transparent() {
        // A read ≥64 bytes below the slot start cannot reach [48,80) even
        // through the widest access window; RIP-relative constant reads and
        // register-only ALU are memory-free.
        let (out, changed) = run(concat!(
            "    vmovdqu %ymm0, 112(%rsp)\n",
            "    movq 8(%rsp), %rbx\n",
            "    vpaddd .LC0(%rip), %ymm1, %ymm1\n",
            "    addl %ecx, %eax\n",
            "    vzeroupper\n",
            "    addq $152, %rsp\n",
            "    ret\n",
        ));
        assert!(changed);
        assert!(!out.iter().any(|l| l == "vmovdqu %ymm0, 112(%rsp)"));
        assert!(out.iter().any(|l| l == "movq 8(%rsp), %rbx"));
    }

    #[test]
    fn slot_access_after_pop_and_double_pop_refuse() {
        // After `addq $N, %rsp` every `D(%rsp)` means different memory.
        let (_, changed) = run(concat!(
            "    vmovdqu %ymm0, 48(%rsp)\n",
            "    addq $104, %rsp\n",
            "    movq 200(%rsp), %rbx\n",
            "    ret\n",
        ));
        assert!(!changed);
        // Two pops: not the plain epilogue shape.
        let (_, changed) = run(concat!(
            "    vmovdqu %ymm0, 48(%rsp)\n",
            "    addq $64, %rsp\n",
            "    addq $40, %rsp\n",
            "    ret\n",
        ));
        assert!(!changed);
    }

    #[test]
    fn masked_pinned_and_partial_stores_are_kept() {
        // EVEX writemask: not a plain full-width store.
        let (_, changed) = run(concat!(
            "    vmovdqu %ymm0 {%k1}, 48(%rsp)\n",
            "    addq $104, %rsp\n",
            "    ret\n",
        ));
        assert!(!changed);
        // Scalar store: below full width, left to eliminate_dead_stores.
        let (_, changed) = run(concat!(
            "    movsd %xmm0, 48(%rsp)\n",
            "    addq $104, %rsp\n",
            "    ret\n",
        ));
        assert!(!changed);
    }
}

/// Highest set bit: `bsr S, D; xor $W-1, D; xor $W-1, D` -> `bsr S, D`.
///
/// ClzNonZero lowers to `bsr; xor $W-1`, and simplify turns the
/// `(W-1) - clz(x)` highbit idiom (ZSTD_highbit32, BIT_highbit32, __fls)
/// into `^ (W-1)`, so a coalesced destination XORs the same constant twice.
/// The pair cancels exactly only right after `bsr`: D then holds a value in
/// [0, W-1] with every upper bit zero, and an XOR with the same small
/// positive immediate keeps them zero, so the second XOR may run at either
/// width on D's family (a later pass widens the consumer to 64 bits when it
/// proves the value small) and neither one's zero-extension changes
/// anything. Both XORs define the flags: they go only when the flags are
/// dead afterwards.
///
/// Runs inside [`combined_local_pass`] and, through
/// [`cancel_highbit_double_xors`], after the late renames (phases 3c/3d):
/// the emitter writes `xor $K, %a; mov %a, %b; xor $K, %b`, and only
/// renaming the chain into `%b` makes the two XORs adjacent.
fn cancel_highbit_double_xor_at(store: &LineStore, infos: &mut [LineInfo], i: usize) -> bool {
    let len = store.len();
    let cur = infos[i].trimmed(store.get(i));
    let Some((ops, width, mask)) = cur
        .strip_prefix("bsrl ")
        .map(|o| (o, 'l', 31))
        .or_else(|| cur.strip_prefix("bsrq ").map(|o| (o, 'q', 63)))
    else {
        return false;
    };
    // The destination is the last operand: a memory source contains ", ".
    let Some((_, dst)) = ops.rsplit_once(", ") else {
        return false;
    };
    let Some(family) = register_family(dst) else {
        return false;
    };
    let xor = format!("xor{width} ${mask}, {dst}");
    let imm = format!("${mask}");
    let next = |mut j: usize| {
        while j < len && debug_transparent(store, infos[j], j) {
            j += 1;
        }
        j
    };
    let undoes = |line: &str| {
        line.strip_prefix("xorl ")
            .or_else(|| line.strip_prefix("xorq "))
            .and_then(|o| o.split_once(", "))
            .is_some_and(|(k, reg)| k == imm && register_family(reg) == Some(family))
    };
    let first = next(i + 1);
    if first >= len || infos[first].trimmed(store.get(first)) != xor {
        return false;
    }
    let second = next(first + 1);
    if second < len
        && all_editable(infos, &[first, second])
        && undoes(infos[second].trimmed(store.get(second)))
        && flags_dead_after(store, infos, second + 1)
    {
        mark_nop(&mut infos[first]);
        mark_nop(&mut infos[second]);
        return true;
    }
    false
}

/// Sweep form of [`cancel_highbit_double_xor_at`] for the late phases.
pub(super) fn cancel_highbit_double_xors(store: &LineStore, infos: &mut [LineInfo]) -> bool {
    let mut changed = false;
    for i in 0..store.len() {
        if !infos[i].is_nop() && cancel_highbit_double_xor_at(store, infos, i) {
            changed = true;
        }
    }
    changed
}

/// Zero-defined highest set bit through BSR's zero-source passthrough:
///
/// ```text
///     movl $2W-1, %D        movl/movq $-1, %R
///     bsr  %S, %D       ->  bsr  %S, %R
///     xor  $W-1, %D         [add $(K-(W-1)), %R]   (only when K != W-1)
///     mov  $K, %R
///     sub  %D, %R
/// ```
///
/// For a general minuend K (`x ? 32 - clz(x) : 0`, the kernel's `fls`, is
/// K = W) the identity is `K - (b ^ (W-1)) = b + (K - (W-1))`, and for
/// x == 0 `K - W = -1 + (K - (W-1))`: the same addend after the same -1
/// preload, so five instructions become three.
///
/// The emitter lowers a zero-defined `Clz` without LZCNT as the first three
/// lines (`emit_zero_defined_scan_direct`), and `(W-1) - clz(x)` — zstd's
/// `ZSTD_highbit32`, `BIT_highBit32` — appends the subtraction. For x != 0
/// the scan writes the MSB index b in [0, W-1] and (W-1) - (b ^ (W-1)) = b;
/// for x == 0 the scan keeps the preload and the result is (W-1) - W = -1,
/// which is exactly what the new preload holds. Five instructions become
/// two, with the defined zero result intact.
///
/// Widths: a 64-bit scan preserves the whole destination on a zero source,
/// so `bsrq` pairs with either subtraction width (`movl $-1` reproduces the
/// zero-extended `subl` result, `movq $-1` the `subq` one). A 32-bit scan
/// may clear bits 63:32 on older processors (SDM footnote), so `bsrl` is
/// only paired with `subl`, whose result has those bits zero anyway.
///
/// `D` must be dead after the `sub` and the flags too (`bsr` defines only
/// ZF). When `S` is a register distinct from `D` and `R`, the preload moves
/// into `R` and the scan reads `S`: three instructions (two when the addend
/// vanishes).
///
/// The emitter sometimes hands the subtraction the register the scan reads --
/// `1u << (32 - __builtin_clz(x - 1))` is `leal -1(%rdi), %ecx; bsr %ecx, ...`
/// with the shift count already destined for `%cl`, so `R == S`.  Writing the
/// preload there would destroy the operand, so the scan stays in `D` (dead
/// anyway) and the result leaves through one instruction that also carries the
/// addend:
///
/// ```text
///     mov  $-1, %D            (scan width)
///     bsr  %S, %D             D == b, or -1 for a zero source
///     lea  $addend(%D), %R    R = D + addend     (addend != 0)
///     mov  %D, %R             R = D              (addend == 0)
/// ```
///
/// which is four instructions instead of five, or three when the addend
/// vanishes.  `lea` and `mov` define no flags, so the flags must still be dead
/// after the window for the same reason as above.  The preload takes the scan
/// width: a zero-source `bsrq` leaves the whole destination, so a `movl $-1`
/// would leave `0xffffffff` rather than -1 there and the `lea` would add from
/// the wrong base.
pub(super) fn fold_highbit_subs(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let mut dead = LazyDeadness::new();
    let mut changed = false;
    for i in 0..len {
        if infos[i].is_nop() {
            continue;
        }
        let mut lines = [i; 5];
        for k in 1..5 {
            lines[k] = next_non_debug(store, infos, lines[k - 1] + 1, len);
            if lines[k] >= len {
                break;
            }
        }
        if lines[4] >= len || lines[4] == i {
            continue;
        }
        let text = |k: usize| infos[lines[k]].trimmed(store.get(lines[k]));
        let Some(rewrite) = match_highbit_sub(&[text(0), text(1), text(2), text(3), text(4)])
        else {
            continue;
        };
        if !all_editable(infos, &lines)
            || !flags_dead_after(store, infos, lines[4] + 1)
            || !dead.dead_after(store, infos, lines[4], rewrite.d_fam, &lines)
        {
            continue;
        }
        replace_line(store, &mut infos[lines[0]], lines[0], rewrite.preload);
        replace_line(store, &mut infos[lines[1]], lines[1], rewrite.scan);
        let mut first_nop = 2;
        if let Some(tail) = rewrite.tail {
            replace_line(store, &mut infos[lines[2]], lines[2], tail);
            first_nop = 3;
        }
        for &k in &lines[first_nop..] {
            mark_nop(&mut infos[k]);
        }
        dead.invalidate(store, infos, lines[0]);
        changed = true;
    }
    changed
}

/// A zero guard around a bit scan is a scan with a different preload:
///
/// ```text
///     [mov  $K, %D]                     mov  $C, %R   (width: see below)
///     bs{f,r} %S, %D                ->  bs{f,r} %S, %R
///     test %S, %S      } either
///     mov  $C, %R      } order
///     cmovne %D, %R
/// ```
///
/// `S ? scan(S) : C` (`x ? __builtin_ctz(x) : -1`, a lowest-set-bit index
/// with -1 for zero) is selected by `cmovne` on the test of S, and BSF/BSR
/// leave their destination unchanged exactly when S is zero (AMD; Intel SDM
/// since the LLVM #123623 documentation fix; see
/// `emit_zero_defined_scan_direct`). Scanning straight into R preloaded with
/// C is therefore the whole select. D's own preload `K` (the zero-defined
/// count's) or the lack of one (a NonZero scan the guard protected) is
/// irrelevant: the cmov never reads D for a zero S, and D is dead after it.
///
/// Widths: the scan, test and cmov share one width. A 32-bit cmov writes
/// `%R32` on both paths, zero-extending, so the preload is the dword
/// `movl $C32, %R32` (whose zero-extension a zero-source 32-bit scan keeps
/// or clears to the same zero — SDM footnote). A 64-bit cmov keeps the
/// original `mov $C, %R` text, whose 64-bit value it would have kept.
/// Requires D, S, R pairwise distinct, D dead after the cmov and the flags
/// dead (the scan defines only ZF, and that from the same S).
pub(super) fn fold_guarded_scan_selects(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let mut dead = LazyDeadness::new();
    let mut changed = false;
    for i in 0..len {
        if infos[i].is_nop() {
            continue;
        }
        let mut lines = [i; 4];
        for k in 1..4 {
            lines[k] = next_non_debug(store, infos, lines[k - 1] + 1, len);
            if lines[k] >= len {
                break;
            }
        }
        if lines[3] >= len || lines[3] == i {
            continue;
        }
        let text = |k: usize| infos[lines[k]].trimmed(store.get(lines[k]));
        let Some(m) = match_guarded_scan_select(&[text(0), text(1), text(2), text(3)]) else {
            continue;
        };
        if !all_editable(infos, &lines)
            || !flags_dead_after(store, infos, lines[3] + 1)
            || !dead.dead_after(store, infos, lines[3], m.d_fam, &lines)
        {
            continue;
        }
        // D's preload, if it is the line right before the scan, dies too.
        let prev = prev_non_debug(store, infos, i);
        let drop_prev = prev.is_some_and(|p| {
            !infos[p].is_nop()
                && all_editable(infos, &[p])
                && is_imm_move_to(infos[p].trimmed(store.get(p)), m.d_fam)
        });
        replace_line(store, &mut infos[lines[0]], lines[0], m.preload);
        replace_line(store, &mut infos[lines[1]], lines[1], m.scan);
        mark_nop(&mut infos[lines[2]]);
        mark_nop(&mut infos[lines[3]]);
        if drop_prev {
            if let Some(p) = prev {
                mark_nop(&mut infos[p]);
            }
        }
        dead.invalidate(store, infos, lines[0]);
        changed = true;
    }
    changed
}

/// The closest earlier line that is not debug-transparent (the mirror of
/// `next_non_debug`), or None at the start of the file.
fn prev_non_debug(store: &LineStore, infos: &[LineInfo], i: usize) -> Option<usize> {
    (0..i)
        .rev()
        .find(|&j| !debug_transparent(store, infos[j], j))
}

/// A preloaded scan whose result is only copied elsewhere scans there:
///
/// ```text
///     mov  $K, %D               mov  $K', %X
///     bs{f,r} %S, %D       ->   bs{f,r} %S, %X
///     mov  %D, %X
/// ```
///
/// The copy-retarget passes keep BSF/BSR out of `PURE_PRODUCERS` because the
/// scan reads its destination; moving the preload WITH the scan is what makes
/// the retarget sound. The highbit fold produces this when the subtraction
/// was computed in a scratch register (`subl %esi, %edx; movl %edx, %eax`).
///
/// A 64-bit copy reproduces D exactly, so the preload keeps its own text
/// (whatever a zero-source 32-bit scan does to bits 63:32 of it happens to X
/// instead). A 32-bit copy zero-extends D's low half, so the preload becomes
/// the dword `movl $K32, %X32`: a nonzero source writes a small count, and a
/// zero source keeps the zero-extended K32 (a 32-bit scan may clear bits 63:32,
/// which are already zero). The flags are untouched. Requires D, S, X
/// pairwise distinct and D dead after the copy.
pub(super) fn retarget_preloaded_scan_copies(
    store: &mut LineStore,
    infos: &mut [LineInfo],
) -> bool {
    let len = store.len();
    let mut dead = LazyDeadness::new();
    let mut changed = false;
    for i in 0..len {
        if infos[i].is_nop() {
            continue;
        }
        let l1 = next_non_debug(store, infos, i + 1, len);
        if l1 >= len {
            continue;
        }
        let l2 = next_non_debug(store, infos, l1 + 1, len);
        if l2 >= len {
            continue;
        }
        let lines = [i, l1, l2];
        let text = |k: usize| infos[k].trimmed(store.get(k));
        let Some(m) = match_preloaded_scan_copy(&[text(i), text(l1), text(l2)]) else {
            continue;
        };
        if !all_editable(infos, &lines) || !dead.dead_after(store, infos, l2, m.d_fam, &lines) {
            continue;
        }
        replace_line(store, &mut infos[i], i, m.preload);
        replace_line(store, &mut infos[l1], l1, m.scan);
        mark_nop(&mut infos[l2]);
        dead.invalidate(store, infos, i);
        changed = true;
    }
    changed
}

/// Pure matcher for [`retarget_preloaded_scan_copies`].
///
/// BSF/BSR only, by design: a preloaded scan is only ever EMITTED with the
/// plain spellings (`emit_zero_defined_scan_direct` keeps `bsf` exactly so
/// that its semantic preload lives inside the RMW model), so a
/// `tzcnt`-spelled triple does not occur and adding it here would create
/// an untestable arm.
/// The four plain scan spellings, pre-joined so the probe is a static
/// 5-byte compare.  These used to be `format!`-assembled per probe, which
/// put up to four 8-byte heap allocations on EVERY window the two scan
/// matchers walked — DHAT measured 159,052 blocks per 40-function TU from
/// exactly these two call sites, all freed within the probe.
const SCAN_SPELLINGS: [(&str, &str, bool); 4] = [
    ("bsfl ", "bsf", false),
    ("bsfq ", "bsf", true),
    ("bsrl ", "bsr", false),
    ("bsrq ", "bsr", true),
];

fn match_preloaded_scan_copy(t: &[&str; 3]) -> Option<GuardedScanRewrite> {
    // Necessary condition first: every spelling starts with 'b'.  One byte
    // rejects ~every line before the four 5-byte compares.
    if t[1].as_bytes().first() != Some(&b'b') {
        return None;
    }
    let (mn, q, scan_ops) = SCAN_SPELLINGS
        .into_iter()
        .find_map(|(prefix, mn, q)| t[1].strip_prefix(prefix).map(|o| (mn, q, o)))?;
    let size = usize::from(!q);
    let (s, d) = scan_ops.split_once(", ")?;
    let s_fam = register_family(s)?;
    let d_fam = register_family(d)?;
    if s_fam > REG_GP_MAX
        || d_fam > REG_GP_MAX
        || s_fam == d_fam
        || REG_NAMES[size][s_fam as usize] != s
        || REG_NAMES[size][d_fam as usize] != d
    {
        return None;
    }
    // The preload: an immediate move into D at either width.
    let (pre_q, pre_imm) = if let Some(o) = t[0].strip_prefix("movl $") {
        (
            false,
            o.strip_suffix(&format!(", {}", REG_NAMES[1][d_fam as usize]))?,
        )
    } else {
        let o = t[0].strip_prefix("movq $")?;
        (
            true,
            o.strip_suffix(&format!(", {}", REG_NAMES[0][d_fam as usize]))?,
        )
    };
    let k = parse_imm_i64(pre_imm)?;
    // The copy out of D.
    let (copy_q, copy_ops) = if let Some(o) = t[2].strip_prefix("movq ") {
        (true, o)
    } else {
        (false, t[2].strip_prefix("movl ")?)
    };
    let copy_size = usize::from(!copy_q);
    let (src, x) = copy_ops.split_once(", ")?;
    let x_fam = register_family(x)?;
    if src != REG_NAMES[copy_size][d_fam as usize]
        || x_fam > REG_GP_MAX
        || x_fam == d_fam
        || x_fam == s_fam
        || REG_NAMES[copy_size][x_fam as usize] != x
    {
        return None;
    }
    let preload = if copy_q {
        let w = if pre_q { 'q' } else { 'l' };
        format!(
            "    mov{w} ${k}, {}",
            REG_NAMES[usize::from(!pre_q)][x_fam as usize]
        )
    } else {
        format!(
            "    movl ${}, {}",
            k as u32 as i32, REG_NAMES[1][x_fam as usize]
        )
    };
    let scan = format!(
        "    {mn}{} {s}, {}",
        if q { 'q' } else { 'l' },
        REG_NAMES[size][x_fam as usize]
    );
    Some(GuardedScanRewrite {
        d_fam,
        preload,
        scan,
    })
}

struct GuardedScanRewrite {
    d_fam: RegId,
    preload: String,
    scan: String,
}

/// `mov{l,q} $imm, <reg of family fam>` (a pure immediate write of D).
fn is_imm_move_to(t: &str, fam: RegId) -> bool {
    let Some(rest) = t
        .strip_prefix("movl $")
        .or_else(|| t.strip_prefix("movq $"))
    else {
        return false;
    };
    let Some((imm, dst)) = rest.split_once(", ") else {
        return false;
    };
    parse_imm_i64(imm).is_some() && register_family(dst) == Some(fam)
}

/// Pure matcher for [`fold_guarded_scan_selects`]: `t` is the scan, then the
/// test and the constant move in either order, then the cmov.
///
/// BSF/BSR only, by design. The rewrite's whole soundness argument is the
/// destination PASSTHROUGH on a zero source, which only the plain
/// spellings guarantee on every CPU: a `tzcnt`-spelled scan decodes as
/// TZCNT on BMI1 silicon and overwrites a preloaded select constant with
/// the operand width, so folding it would turn `x ? ctz(x) : C` into
/// `x ? ctz(x) : width` there. A guarded select around a `tzcnt` scan is
/// therefore left exactly as written.
fn match_guarded_scan_select(t: &[&str; 4]) -> Option<GuardedScanRewrite> {
    // Same one-byte necessary condition as `match_preloaded_scan_copy`:
    // every scan spelling starts with 'b'.
    if t[0].as_bytes().first() != Some(&b'b') {
        return None;
    }
    let (mn, q, scan_ops) = SCAN_SPELLINGS
        .into_iter()
        .find_map(|(prefix, mn, q)| t[0].strip_prefix(prefix).map(|o| (mn, q, o)))?;
    let size = usize::from(!q); // REG_NAMES row: 0 = 64-bit, 1 = 32-bit.
    let w = if q { 'q' } else { 'l' };
    let (s, d) = scan_ops.split_once(", ")?;
    let s_fam = register_family(s)?;
    let d_fam = register_family(d)?;
    if s_fam > REG_GP_MAX
        || d_fam > REG_GP_MAX
        || s_fam == d_fam
        || REG_NAMES[size][s_fam as usize] != s
        || REG_NAMES[size][d_fam as usize] != d
    {
        return None;
    }
    // Exact `test{w} S, S` without building the owned pattern: prefix,
    // one ", " split, both operands equal S — accepts precisely the
    // strings the old `format!` equality accepted.
    let test_pfx = if q { "testq " } else { "testl " };
    let is_test = |l: &str| {
        l.strip_prefix(test_pfx)
            .and_then(|o| o.split_once(", "))
            .is_some_and(|(a, b)| a == s && b == s)
    };
    let mov = if is_test(t[1]) {
        &t[2]
    } else if is_test(t[2]) {
        &t[1]
    } else {
        return None;
    };
    // Post-gate (a scan already matched t[0]), so this is cold; the probes
    // are still static spellings because `w` only ranges over {l, q}.
    let (cmovne, cmovnz) = if q {
        ("cmovneq ", "cmovnzq ")
    } else {
        ("cmovnel ", "cmovnzl ")
    };
    let cmov_ops = t[3]
        .strip_prefix(cmovne)
        .or_else(|| t[3].strip_prefix(cmovnz))?;
    let (cm_src, r) = cmov_ops.split_once(", ")?;
    let r_fam = register_family(r)?;
    if cm_src != d
        || r_fam > REG_GP_MAX
        || r_fam == s_fam
        || r_fam == d_fam
        || REG_NAMES[size][r_fam as usize] != r
    {
        return None;
    }
    let r32 = REG_NAMES[1][r_fam as usize];
    let r64 = REG_NAMES[0][r_fam as usize];
    // The constant as R holds it before the cmov.
    let c: i64 = if let Some(imm) = mov
        .strip_prefix("movl $")
        .and_then(|o| o.strip_suffix(&format!(", {r32}")))
    {
        i64::from((parse_imm_i64(imm)? & 0xFFFF_FFFF) as u32)
    } else {
        let imm = mov
            .strip_prefix("movq $")
            .and_then(|o| o.strip_suffix(&format!(", {r64}")))?;
        let v = parse_imm_i64(imm)?;
        i32::try_from(v).ok()?;
        v
    };
    let preload = if q {
        format!("    {mov}")
    } else {
        format!("    movl ${}, {r32}", c as u32 as i32)
    };
    let scan = format!("    {mn}{w} {s}, {}", REG_NAMES[size][r_fam as usize]);
    Some(GuardedScanRewrite {
        d_fam,
        preload,
        scan,
    })
}

struct HighbitSubRewrite {
    d_fam: RegId,
    preload: String,
    scan: String,
    /// The line that produces the result when the preload did not go to `R`:
    /// `add $(K - mask), R` in the unaliased form (absent when the addend
    /// vanishes), `lea $(K - mask)(D), R` or `mov D, R` in the aliased one.
    tail: Option<String>,
}

/// Pure matcher for [`fold_highbit_subs`]; see there for the contract.
fn match_highbit_sub(t: &[&str; 5]) -> Option<HighbitSubRewrite> {
    let (scan_q, mask, preload_imm) = if t[1].starts_with("bsrq ") {
        (true, 63u32, 127u32)
    } else if t[1].starts_with("bsrl ") {
        (false, 31, 63)
    } else {
        return None;
    };
    let (s, d) = t[1][5..].split_once(", ")?;
    let size = usize::from(!scan_q); // REG_NAMES row: 0 = 64-bit, 1 = 32-bit.
    let d_fam = register_family(d)?;
    let s_fam = register_family(s)?;
    if d_fam > REG_GP_MAX || s_fam > REG_GP_MAX || d_fam == s_fam {
        return None;
    }
    if REG_NAMES[size][d_fam as usize] != d || REG_NAMES[size][s_fam as usize] != s {
        return None;
    }
    let d32 = REG_NAMES[1][d_fam as usize];
    if t[0] != format!("movl ${preload_imm}, {d32}")
        || t[2] != format!("xor{} ${mask}, {d}", if scan_q { 'q' } else { 'l' })
    {
        return None;
    }
    let (sub_q, sub_ops) = if let Some(o) = t[4].strip_prefix("subq ") {
        (true, o)
    } else {
        (false, t[4].strip_prefix("subl ")?)
    };
    if sub_q && !scan_q {
        return None;
    }
    let (sub_src, r) = sub_ops.split_once(", ")?;
    let sub_size = usize::from(!sub_q);
    let r_fam = register_family(r)?;
    if r_fam > REG_GP_MAX
        || r_fam == d_fam
        || REG_NAMES[sub_size][r_fam as usize] != r
        || sub_src != REG_NAMES[sub_size][d_fam as usize]
    {
        return None;
    }
    // `R == S`: the emitter reused the register the scan reads for the
    // subtraction's destination (a shift count, `%cl`).  The preload cannot go
    // there without destroying the operand, so the whole computation stays in
    // the dead `D` and leaves through one `lea`/`mov`.
    let aliased = r_fam == s_fam;
    let r32 = REG_NAMES[1][r_fam as usize];
    let r64 = REG_NAMES[0][r_fam as usize];
    // The minuend K, as the value R holds before the `sub` at its width.
    let k: i64 = if let Some(imm) = t[3]
        .strip_prefix("movl $")
        .and_then(|o| o.strip_suffix(&format!(", {r32}")))
    {
        let v = parse_imm_i64(imm)?;
        // A dword move zero-extends; at `subl` width only the low half counts.
        i64::from(u32::try_from(v & 0xFFFF_FFFF).ok()?)
    } else if sub_q {
        let imm = t[3]
            .strip_prefix("movq $")
            .and_then(|o| o.strip_suffix(&format!(", {r64}")))?;
        let v = parse_imm_i64(imm)?;
        i32::try_from(v).ok()?; // GAS sign-extends a movq imm32
        v
    } else {
        return None;
    };
    // The count in D is `bsr ^ mask == mask - bsr` (bsr in 0..=mask), so
    // `K - D == bsr + (K - mask)`; for a zero source D == mask + 1 and the
    // result is `K - mask - 1`, which is exactly the -1 preload plus the
    // same addend. K == mask is the plain highest-set-bit index.
    let addend = if sub_q {
        k.checked_sub(i64::from(mask))?
    } else {
        // 32-bit arithmetic: wrap the addend into a signed imm32.
        i64::from((k as u32).wrapping_sub(mask) as i32)
    };
    if sub_q && i32::try_from(addend).is_err() {
        return None;
    }
    let (preload, scan, tail) = if aliased {
        // The preload and the scan both live in `D`, so its width is the
        // scan's: `movl $-1` would leave `0xffffffff` in a 64-bit `D` where a
        // zero-source `bsrq` keeps it, and the `lea` below would add from
        // that instead of from -1.
        let d64 = REG_NAMES[0][d_fam as usize];
        let (preload, scan) = if scan_q {
            (
                format!("    movq $-1, {d64}"),
                format!("    bsrq {s}, {d64}"),
            )
        } else {
            (format!("    movl $-1, {d}"), format!("    bsrl {s}, {d}"))
        };
        // One instruction carries both the addend and the move out of `D`;
        // with no addend that degrades to a plain move.
        let tail = if addend == 0 {
            format!("    mov{} {d}, {r}", if sub_q { 'q' } else { 'l' })
        } else if sub_q {
            format!("    leaq ${addend}({d64}), {r64}")
        } else {
            // An address-size 64 base is always encodable, and `leal` reads
            // only the low half of it.
            format!("    leal ${addend}({d64}), {r32}")
        };
        (preload, scan, Some(tail))
    } else {
        let preload = if sub_q {
            format!("    movq $-1, {r64}")
        } else {
            format!("    movl $-1, {r32}")
        };
        let scan = format!(
            "    bsr{} {s}, {}",
            if scan_q { 'q' } else { 'l' },
            REG_NAMES[size][r_fam as usize]
        );
        let add = (addend != 0).then(|| {
            if sub_q {
                format!("    addq ${addend}, {r64}")
            } else {
                format!("    addl ${addend}, {r32}")
            }
        });
        (preload, scan, add)
    };
    Some(HighbitSubRewrite {
        d_fam,
        preload,
        scan,
        tail,
    })
}

/// A decimal or `0x` hexadecimal immediate, optionally negative.
fn parse_imm_i64(imm: &str) -> Option<i64> {
    let (neg, mag) = match imm.strip_prefix('-') {
        Some(m) => (true, m),
        None => (false, imm),
    };
    let mag = match mag.strip_prefix("0x").or_else(|| mag.strip_prefix("0X")) {
        Some(h) => i64::from_str_radix(h, 16).ok()?,
        None => mag.parse::<i64>().ok()?,
    };
    Some(if neg { mag.checked_neg()? } else { mag })
}

#[cfg(test)]
mod highbit_sub_tests {
    use super::*;

    fn run(asm: &str) -> Vec<String> {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        fold_highbit_subs(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect()
    }

    fn body(lines: &[&str]) -> String {
        let mut s = String::from("f:\n    .cfi_startproc\n");
        for l in lines {
            s.push_str("    ");
            s.push_str(l);
            s.push('\n');
        }
        s.push_str("    ret\n    .cfi_endproc\n");
        s
    }

    const HB32: [&str; 5] = [
        "movl $63, %esi",
        "bsrl %edi, %esi",
        "xorl $31, %esi",
        "movl $31, %eax",
        "subl %esi, %eax",
    ];

    #[test]
    fn folds_the_32_bit_highbit_to_a_preloaded_scan() {
        let out = run(&body(&HB32));
        assert!(
            out.windows(2)
                .any(|w| w == ["movl $-1, %eax", "bsrl %edi, %eax"]),
            "{out:?}"
        );
        assert!(
            !out.iter()
                .any(|l| l.starts_with("subl") || l.starts_with("xorl"))
        );
    }

    #[test]
    fn folds_64_bit_scans_at_both_subtraction_widths() {
        let out = run(&body(&[
            "movl $127, %esi",
            "bsrq %rdi, %rsi",
            "xorq $63, %rsi",
            "movl $63, %eax",
            "subl %esi, %eax",
        ]));
        assert!(
            out.windows(2)
                .any(|w| w == ["movl $-1, %eax", "bsrq %rdi, %rax"]),
            "{out:?}"
        );
        let out = run(&body(&[
            "movl $127, %esi",
            "bsrq %rdi, %rsi",
            "xorq $63, %rsi",
            "movq $63, %rax",
            "subq %rsi, %rax",
        ]));
        assert!(
            out.windows(2)
                .any(|w| w == ["movq $-1, %rax", "bsrq %rdi, %rax"]),
            "{out:?}"
        );
    }

    #[test]
    fn refuses_a_32_bit_scan_feeding_a_64_bit_subtraction() {
        // A zero-source 32-bit scan may clear bits 63:32 of a -1 preload.
        let out = run(&body(&[
            "movl $63, %esi",
            "bsrl %edi, %esi",
            "xorl $31, %esi",
            "movq $31, %rax",
            "subq %rsi, %rax",
        ]));
        assert!(out.iter().any(|l| l == "subq %rsi, %rax"), "{out:?}");
    }

    #[test]
    fn refuses_live_count_live_flags_aliasing_and_wrong_preloads() {
        // The count register is read after the subtraction.
        let mut live_d = HB32.to_vec();
        live_d.push("addl %esi, %eax");
        assert!(run(&body(&live_d)).iter().any(|l| l == "subl %esi, %eax"));
        // The subtraction's flags are consumed.
        let mut live_flags = HB32.to_vec();
        live_flags.push("sete %al");
        assert!(
            run(&body(&live_flags))
                .iter()
                .any(|l| l == "subl %esi, %eax")
        );
        // The scan source is the result register: not a refusal any more, and
        // covered by `folds_an_aliased_highbit_through_the_dead_count`, but it
        // must still not produce a preload into the source.
        let alias = [
            "movl $63, %esi",
            "bsrl %eax, %esi",
            "xorl $31, %esi",
            "movl $31, %eax",
            "subl %esi, %eax",
        ];
        let out = run(&body(&alias));
        assert!(
            !out.iter().any(|l| l == "movl $-1, %eax"),
            "the aliased form must not preload the scan source: {out:?}"
        );
        // A dead count register that the subtraction does not clean through is
        // still refused (the preload would have to reach R before the scan).
        let mut wrong_src = HB32;
        wrong_src[4] = "subl %esi, %edx";
        assert!(
            run(&body(&wrong_src))
                .iter()
                .any(|l| l == "subl %esi, %edx")
        );
        // A preload other than 2W-1 is not the zero-defined count.
        let mut wrong = HB32;
        wrong[0] = "movl $32, %esi";
        assert!(run(&body(&wrong)).iter().any(|l| l == "subl %esi, %eax"));
        // A guarded or unpreloaded scan is not this idiom.
        assert!(
            run(&body(&HB32[1..]))
                .iter()
                .any(|l| l == "subl %esi, %eax")
        );
    }

    #[test]
    fn folds_a_general_minuend_with_one_add() {
        // x ? 32 - clz(x) : 0 (fls): K = W, addend 1.
        let mut fls = HB32;
        fls[3] = "movl $32, %eax";
        let out = run(&body(&fls));
        assert!(
            out.windows(3)
                .any(|w| w == ["movl $-1, %eax", "bsrl %edi, %eax", "addl $1, %eax"]),
            "{out:?}"
        );
        // K = 0: 0 - (b ^ 31) == b - 31 (and -32 for zero).
        let mut neg = HB32;
        neg[3] = "movl $0, %eax";
        let out = run(&body(&neg));
        assert!(out.iter().any(|l| l == "addl $-31, %eax"), "{out:?}");
        // 64-bit subtraction, K = 64.
        let out = run(&body(&[
            "movl $127, %esi",
            "bsrq %rdi, %rsi",
            "xorq $63, %rsi",
            "movq $64, %rax",
            "subq %rsi, %rax",
        ]));
        assert!(
            out.windows(3)
                .any(|w| w == ["movq $-1, %rax", "bsrq %rdi, %rax", "addq $1, %rax"]),
            "{out:?}"
        );
    }

    /// The np2 body: `1u << (32 - __builtin_clz(x - 1))` as the emitter
    /// writes it.  The shift count ends in `%ecx`, so the subtraction's
    /// destination is the register the scan reads, and `%eax` is the count's
    /// own accumulator, redefined by the shift's constant right after the
    /// window -- which is what makes it dead there.
    const NP2_32: [&str; 8] = [
        "leal -1(%rdi), %ecx",
        "movl $63, %eax",
        "bsrl %ecx, %eax",
        "xorl $31, %eax",
        "movl $32, %ecx",
        "subl %eax, %ecx",
        "movl $1, %eax",
        "shll %cl, %eax",
    ];

    #[test]
    fn folds_an_aliased_highbit_through_the_dead_count() {
        // Five instructions become three: the preload stays in the dead count
        // register, and one `lea` carries both the addend and the move out.
        let out = run(&body(&NP2_32));
        assert_eq!(
            out[2..out.len() - 3],
            [
                "leal -1(%rdi), %ecx",
                "movl $-1, %eax",
                "bsrl %ecx, %eax",
                "leal $1(%rax), %ecx",
                "movl $1, %eax",
            ],
            "{out:?}"
        );
        // The same at 64 bits, where the preload must be the whole register: a
        // zero-source `bsrq` keeps all 64 bits of it, so `movl $-1` would add
        // from 0xffff_ffff instead of from -1.
        let out = run(&body(&[
            "movl $127, %eax",
            "bsrq %rcx, %rax",
            "xorq $63, %rax",
            "movq $64, %rcx",
            "subq %rax, %rcx",
            "movl $1, %eax",
            "shlq %cl, %rax",
        ]));
        assert_eq!(
            out[2..out.len() - 3],
            [
                "movq $-1, %rax",
                "bsrq %rcx, %rax",
                "leaq $1(%rax), %rcx",
                "movl $1, %eax",
            ],
            "{out:?}"
        );
        // No addend: the plain highest-set-bit index, aliased, is one move.
        let out = run(&body(&[
            "movl $63, %eax",
            "bsrl %ecx, %eax",
            "xorl $31, %eax",
            "movl $31, %ecx",
            "subl %eax, %ecx",
            "movl $1, %eax",
            "shll %cl, %eax",
        ]));
        assert_eq!(
            out[2..out.len() - 3],
            [
                "movl $-1, %eax",
                "bsrl %ecx, %eax",
                "movl %eax, %ecx",
                "movl $1, %eax",
            ],
            "{out:?}"
        );
        // A negative addend (K = 0, `0 - clz`) is still one `lea`.
        let out = run(&body(&[
            "movl $63, %eax",
            "bsrl %ecx, %eax",
            "xorl $31, %eax",
            "movl $0, %ecx",
            "subl %eax, %ecx",
            "movl $1, %eax",
            "shll %cl, %eax",
        ]));
        assert!(out.iter().any(|l| l == "leal $-31(%rax), %ecx"), "{out:?}");
    }

    #[test]
    fn refuses_an_aliased_highbit_with_live_flags_or_a_live_count() {
        // `lea` defines no flags, so a consumer of the subtraction's flags
        // keeps the original five-instruction window.
        let out = run(&body(&[
            "movl $63, %eax",
            "bsrl %ecx, %eax",
            "xorl $31, %eax",
            "movl $32, %ecx",
            "subl %eax, %ecx",
            "sete %dl",
            "movl $1, %eax",
        ]));
        assert!(out.iter().any(|l| l == "subl %eax, %ecx"), "{out:?}");
        // A count read after the window keeps its producer.
        let out = run(&body(&[
            "movl $63, %eax",
            "bsrl %ecx, %eax",
            "xorl $31, %eax",
            "movl $32, %ecx",
            "subl %eax, %ecx",
            "addl %eax, %edx",
        ]));
        // ... and the live-flags refusal above is the one that must hold even
        // with a dead count, since the replacement's `lea` defines no flags.
        assert!(out.iter().any(|l| l == "subl %eax, %ecx"), "{out:?}");
    }

    fn run_guarded(asm: &str) -> Vec<String> {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        fold_guarded_scan_selects(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect()
    }

    const LOWBIT32: [&str; 5] = [
        "movl $32, %esi",
        "bsfl %edi, %esi",
        "testl %edi, %edi",
        "movq $-1, %rax",
        "cmovnel %esi, %eax",
    ];

    #[test]
    fn fuses_a_zero_guarded_scan_into_a_preloaded_scan() {
        // x ? ctz(x) : -1 at 32 bits: the dword cmov zero-extends, so the
        // preload is the dword -1.
        let out = run_guarded(&body(&LOWBIT32));
        assert_eq!(
            out[2..out.len() - 2],
            ["movl $-1, %eax", "bsfl %edi, %eax"],
            "{out:?}"
        );
        // Constant move before the test; no preload on D (NonZero scan).
        let out = run_guarded(&body(&[
            "bsrl %edi, %esi",
            "movl $99, %eax",
            "testl %edi, %edi",
            "cmovnel %esi, %eax",
        ]));
        assert_eq!(
            out[2..out.len() - 2],
            ["movl $99, %eax", "bsrl %edi, %eax"],
            "{out:?}"
        );
        // 64-bit forms keep the original constant move.
        let out = run_guarded(&body(&[
            "movl $64, %esi",
            "bsfq %rdi, %rsi",
            "testq %rdi, %rdi",
            "movq $-1, %rax",
            "cmovneq %rsi, %rax",
        ]));
        assert_eq!(
            out[2..out.len() - 2],
            ["movq $-1, %rax", "bsfq %rdi, %rax"],
            "{out:?}"
        );
    }

    #[test]
    fn refuses_mismatched_or_live_guarded_scans() {
        let kept = |lines: &[&str]| {
            let out = run_guarded(&body(lines));
            out.iter().any(|l| l.starts_with("cmov"))
        };
        // Width mismatch between the scan and the cmov.
        let mut m = LOWBIT32;
        m[4] = "cmovneq %rsi, %rax";
        assert!(kept(&m));
        // Inverted condition, or the test of another register.
        let mut m = LOWBIT32;
        m[4] = "cmovel %esi, %eax";
        assert!(kept(&m));
        let mut m = LOWBIT32;
        m[2] = "testl %ecx, %ecx";
        assert!(kept(&m));
        // The scan result is read after the select.
        let mut m = LOWBIT32.to_vec();
        m.push("addl %esi, %eax");
        assert!(kept(&m));
        // The test's flags are read after the select.
        let mut m = LOWBIT32.to_vec();
        m.push("sete %cl");
        assert!(kept(&m));
        // The result register is the scan source.
        assert!(kept(&[
            "bsfl %eax, %esi",
            "testl %eax, %eax",
            "movq $-1, %rax",
            "cmovnel %esi, %eax",
        ]));
    }

    fn run_scan_copy(asm: &str) -> Vec<String> {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        retarget_preloaded_scan_copies(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect()
    }

    #[test]
    fn retargets_a_preloaded_scan_into_its_copy() {
        // The highbit fold's scratch-register form (int hb64(unsigned long)).
        let out = run_scan_copy(&body(&[
            "movl $-1, %esi",
            "bsrq %rdi, %rsi",
            "movl %esi, %eax",
        ]));
        assert_eq!(
            out[2..out.len() - 2],
            ["movl $-1, %eax", "bsrq %rdi, %rax"],
            "{out:?}"
        );
        // A 32-bit copy of a qword preload takes the dword low half.
        let out = run_scan_copy(&body(&[
            "movq $-1, %rsi",
            "bsfq %rdi, %rsi",
            "movl %esi, %eax",
        ]));
        assert_eq!(
            out[2..out.len() - 2],
            ["movl $-1, %eax", "bsfq %rdi, %rax"],
            "{out:?}"
        );
        // A 64-bit copy keeps the preload's own width.
        let out = run_scan_copy(&body(&[
            "movq $-1, %rsi",
            "bsrl %edi, %esi",
            "movq %rsi, %rcx",
        ]));
        assert_eq!(
            out[2..out.len() - 2],
            ["movq $-1, %rcx", "bsrl %edi, %ecx"],
            "{out:?}"
        );
        // %rdx as the scratch is dead at `ret` only under the return-register
        // annotation the emitter writes for an int-returning function.
        let out = run_scan_copy(&body(&[
            "# LCCC_RET_RDX 0",
            "movl $-1, %edx",
            "bsrq %rdi, %rdx",
            "movl %edx, %eax",
        ]));
        assert_eq!(
            out[3..out.len() - 2],
            ["movl $-1, %eax", "bsrq %rdi, %rax"],
            "{out:?}"
        );
    }

    #[test]
    fn refuses_live_or_aliased_scan_copies() {
        let kept = |lines: &[&str]| {
            run_scan_copy(&body(lines))
                .iter()
                .any(|l| l.starts_with("movl %e") || l.starts_with("movq %r"))
        };
        // D read after the copy.
        assert!(kept(&[
            "movl $-1, %esi",
            "bsrq %rdi, %rsi",
            "movl %esi, %eax",
            "addl %esi, %eax",
        ]));
        // The copy target is the scan source.
        assert!(kept(&[
            "movl $-1, %esi",
            "bsrl %edi, %esi",
            "movl %esi, %edi"
        ]));
        // No preload: the scan's zero-source value is D's unknown content.
        assert!(kept(&[
            "xorl %ecx, %ecx",
            "bsrl %edi, %esi",
            "movl %esi, %eax"
        ]));
    }
}

pub(super) fn combined_local_pass(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    /// Stack stores the reverse-move fold looks past between `movq %a, %b`
    /// and the `movq %b, %a` it retires: seven instructions after the first
    /// move are examined in all, the reach the fold had when it counted
    /// lines.
    const REVERSE_MOVE_STORES: usize = 6;

    let mut changed = false;
    let len = store.len();
    let mut label_refs = super::dead_writes::LazyLabelRefs::default();

    // Track whether %rax is known to be zero for redundant xorl elimination.
    // This is set to true after `xorl %eax, %eax` and stays true across
    // StoreRbp instructions (which don't modify register values), but is
    // invalidated by anything that writes %rax, or by control flow barriers.
    let mut rax_is_zero = false;

    let mut i = 0;
    while i < len {
        if debug_transparent(store, infos[i], i) {
            i += 1;
            continue;
        }

        // Multi-output/implicit operations need more than the last AT&T
        // destination. In particular, XADD also overwrites its first operand.
        if rax_is_zero && has_implicit_reg_usage(infos[i].trimmed(store.get(i))) {
            rax_is_zero = false;
        }

        // --- Pattern: redundant xorl %eax, %eax elimination ---
        // When %rax is already known to be zero (from a previous xorl %eax, %eax),
        // and only StoreRbp instructions intervene (which read but don't modify
        // registers), the repeated xorl is redundant.
        //
        // Common pattern from codegen zeroing multiple local variables:
        //   xorl %eax, %eax          # sets rax = 0
        //   movq %rax, -N(%rbp)      # stores 0, rax still 0
        //   xorl %eax, %eax          # REDUNDANT
        //   movq %rax, -M(%rbp)      # stores 0, rax still 0
        if rax_is_zero {
            if let LineKind::Other { dest_reg: 0 } = infos[i].kind {
                let trimmed = infos[i].trimmed(store.get(i));
                if trimmed == "xorl %eax, %eax" {
                    label_refs.mark_nop(store, &mut infos[i], i);
                    changed = true;
                    i += 1;
                    continue;
                }
            }
        }

        // --- Pattern: dead staging move before a two-operand scan ---
        // Direct nonzero bitcount lowering can meet a conservative allocator
        // preload at the textual boundary:
        //
        //   movq %rdi, %rax
        //   tzcntq %rdi, %rax     (or bsfq/bsrq)
        //
        // BSR/BSF fully define the destination on their nonzero domain, and
        // TZCNT fully defines it on EVERY input, so the identical-source
        // preload is dead. Defined-zero IR reaches this shape only inside
        // its already-taken nonzero arm; ClzNonZero/CtzNonZero make the
        // same precondition explicit. Exact source+destination equality
        // keeps this independent of register aliases and memory effects.
        {
            let cur = infos[i].trimmed(store.get(i));
            let move_ops = cur
                .strip_prefix("movq ")
                .map(|x| (x, 'q'))
                .or_else(|| cur.strip_prefix("movl ").map(|x| (x, 'l')));
            if let Some((ops, width)) = move_ops {
                let mut j = i + 1;
                while j < len && debug_transparent(store, infos[j], j) {
                    j += 1;
                }
                if j < len {
                    let next = infos[j].trimmed(store.get(j));
                    let bit_ops = match width {
                        'q' => next
                            .strip_prefix("bsfq ")
                            .or_else(|| next.strip_prefix("bsrq "))
                            .or_else(|| next.strip_prefix("tzcntq ")),
                        _ => next
                            .strip_prefix("bsfl ")
                            .or_else(|| next.strip_prefix("bsrl "))
                            .or_else(|| next.strip_prefix("tzcntl ")),
                    };
                    if bit_ops == Some(ops) {
                        label_refs.mark_nop(store, &mut infos[i], i);
                        changed = true;
                        i += 1;
                        continue;
                    }
                }
            }
        }

        if cancel_highbit_double_xor_at(store, infos, i) {
            changed = true;
            i += 1;
            continue;
        }

        // --- Pattern: dead xorl %eax before overwriting load ---
        // When xorl %eax, %eax is immediately followed by an instruction that
        // completely overwrites %rax (a load from stack), the xorl is dead.
        //
        //   xorl %eax, %eax          # DEAD — overwritten by next instruction
        //   movq -N(%rbp), %rax      # (or movslq, movzbq, etc.)
        if let LineKind::Other { dest_reg: 0 } = infos[i].kind {
            let trimmed = infos[i].trimmed(store.get(i));
            if trimmed == "xorl %eax, %eax" {
                // Check if the next non-nop instruction overwrites %rax.
                let mut j = i + 1;
                while j < len && debug_transparent(store, infos[j], j) {
                    j += 1;
                }
                if j < len {
                    let overwrites_rax = match infos[j].kind {
                        LineKind::LoadRbp { reg: 0, .. } => true, // movq/movslq/etc → %rax
                        // Do NOT treat `call` as overwriting %rax here — for variadic
                        // functions (printf, etc.), %al is an INPUT specifying the number
                        // of SSE register arguments. Removing xorl %eax before call
                        // leaves %al with garbage, causing crashes.
                        // LineKind::Call => true,
                        LineKind::Other { dest_reg: 0 } => {
                            // Check if it's a load that writes %rax (not a read-modify-write)
                            let nj = infos[j].trimmed(store.get(j));
                            let is_mov_into_rax = nj.starts_with("movq ") || nj.starts_with("movl ")
                                || nj.starts_with("movslq ") || nj.starts_with("movzbq ")
                                || nj.starts_with("movzwq ") || nj.starts_with("movsbq ")
                                || nj.starts_with("movswq ") || nj.starts_with("leaq ")
                                || nj.starts_with("movabsq ")
                                // `movl %eax, %eax` — the codegen zero-extension idiom.
                                // Handled below via the source-register check.
                                || nj.starts_with("xorl %eax"); // duplicate xorl
                            if is_mov_into_rax {
                                // SOUNDNESS: the instruction only "overwrites"
                                // %rax with a FRESH value if its source does NOT read
                                // %rax. A self-move such as `movl %eax, %eax` (or
                                // `movq %rax, %rax`, `leaq (%rax), %rax`) READS the
                                // current %rax, so removing the preceding `xorl` would
                                // leave garbage in %rax. Extract the source (first
                                // operand) and refuse to treat rax-reading sources as
                                // an overwrite.
                                //
                                // The source operand spans up to the LAST comma:
                                // SIB-addressing forms like
                                // `leaq (%rax, %rax, 2), %rax` contain commas inside
                                // the parens, so a first-comma split would cut the
                                // source at "(%rax" and lose the register reference.
                                //
                                // register_family_fast only matches bare "%reg"
                                // operands (it returns REG_NONE for anything not
                                // starting with '%'), so memory forms that READ %rax
                                // — `movq (%rax), %rax` loads through it,
                                // `-16(%rbp,%rax,8)` uses it as index — must be
                                // detected textually. gcc.c-torture 931004-11 (both
                                // miscompilation modes) pins this: `xorl %eax,%eax`
                                // materializing a zero index was removed before
                                // `leaq (%rax, %rax, 2), %rax`, leaving the entry
                                // value of %rax scaled into the element address.
                                // "movq %r12, %rax" -> src = "%r12"; "movl %eax, %eax" -> src = "%eax".
                                let src = nj
                                    .rsplit_once(',')
                                    .map(|(s, _)| s)
                                    .unwrap_or(nj)
                                    .splitn(2, char::is_whitespace)
                                    .nth(1)
                                    .unwrap_or("")
                                    .trim_ascii();
                                let src_fam = register_family_fast(src);
                                // Source must not reference the %rax family —
                                // register form (family 0) or memory/index form
                                // (textual check; REG_NONE covers all parenthesized
                                // forms and immediates, and immediates never name
                                // a register).
                                let src_touches_rax = src_fam == 0
                                    || src.contains("%rax")
                                    || src.contains("%eax")
                                    || src.contains("%ax")
                                    || src.contains("%al")
                                    || src.contains("%ah");
                                // Overwrite only when the source cannot read %rax.
                                !src_touches_rax
                            } else {
                                false
                            }
                        }
                        _ => false,
                    };
                    if overwrites_rax {
                        label_refs.mark_nop(store, &mut infos[i], i);
                        changed = true;
                        i += 1;
                        continue;
                    }
                }
            }
        }

        // Update rax_is_zero tracking based on current instruction.
        match infos[i].kind {
            LineKind::StoreRbp { .. } => {
                // Stores to stack don't modify registers, rax_is_zero unchanged.
            }
            LineKind::Other { dest_reg: 0 } => {
                // Something writes to %rax. Check if it's xorl %eax, %eax.
                let trimmed = infos[i].trimmed(store.get(i));
                rax_is_zero = trimmed == "xorl %eax, %eax";
            }
            LineKind::Other { dest_reg: REG_NONE } => {
                // REG_NONE is not a known non-rax destination; it means line
                // classification could not determine the destination. This is
                // intentional for volatile stack accesses quarantined by
                // pin_volatile_stack_slots and also occurs for unrecognized
                // memory-source forms. Such a line MAY write rax/eax, so no
                // register-value fact survives it. Keeping rax_is_zero here
                // removed the required zero before a pushq in sqlite3MultiValues
                // and corrupted an outgoing stack argument.
                rax_is_zero = false;
            }
            LineKind::Other { dest_reg: _ } => {
                // Writes to a known non-rax register, rax_is_zero unchanged.
                // But check if it also reads/clobbers rax implicitly.
                // Most Other instructions only write their dest_reg.
                // Conservative: only keep rax_is_zero if the instruction
                // doesn't reference rax at all (via reg_refs).
                if infos[i].reg_refs & 1 != 0 {
                    // References rax - could be a read or write, invalidate
                    // But actually a read of rax is fine for rax_is_zero.
                    // Only a write to rax matters. Since dest_reg != 0,
                    // rax is not the destination, so it's a read - OK.
                    // Exception: instructions like div/idiv/mul/cqto that
                    // implicitly clobber rax through dest_reg rdx.
                    let trimmed = infos[i].trimmed(store.get(i));
                    if trimmed.starts_with("div")
                        || trimmed.starts_with("idiv")
                        || trimmed.starts_with("mul")
                        || trimmed.starts_with("imul")
                        || trimmed == "cqto"
                        || trimmed == "cqo"
                        || trimmed == "cdq"
                        || trimmed.starts_with("xchg")
                        || trimmed.starts_with("cmpxchg")
                    {
                        rax_is_zero = false;
                    }
                    // Otherwise rax is only read, not written - keep tracking.
                }
            }
            LineKind::LoadRbp { reg: 0, .. } => {
                // Load to rax - rax is no longer zero
                rax_is_zero = false;
            }
            LineKind::LoadRbp { .. } => {
                // Load to non-rax register, rax_is_zero unchanged.
            }
            LineKind::Label
            | LineKind::Jmp
            | LineKind::JmpIndirect
            | LineKind::CondJmp
            | LineKind::Ret
            | LineKind::Call => {
                // Control flow or label - invalidate tracking
                rax_is_zero = false;
            }
            LineKind::Pop { reg: 0 } | LineKind::SetCC { reg: 0 } => {
                rax_is_zero = false;
            }
            LineKind::Pop { .. }
            | LineKind::SetCC { .. }
            | LineKind::Push { .. }
            | LineKind::Cmp
            | LineKind::Directive => {
                // Don't affect rax
            }
            _ => {
                // Conservative: invalidate
                rax_is_zero = false;
            }
        }

        // --- Pattern: self-move elimination (movq %reg, %reg) ---
        // Pre-classified as SelfMove during classify_line, avoiding string parsing.
        if infos[i].kind == LineKind::SelfMove {
            label_refs.mark_nop(store, &mut infos[i], i);
            changed = true;
            i += 1;
            continue;
        }

        // --- Pattern: reverse-move elimination ---
        // Detects `movq %regA, %regB` followed by `movq %regB, %regA` and
        // eliminates the second mov (since %regA still holds the original value).
        //
        // Safety: We only skip NOPs and StoreRbp between the two instructions.
        // IMPORTANT: Don't eliminate reverse-moves where regA is caller-saved
        // and the reverse-move is needed to reload a param after a call.
        // The `pinned` check in mark_nop handles some cases, but we also skip
        // this pattern entirely when a Call appears between the two moves.
        // StoreRbp reads registers but never modifies any GP register value.
        // Any other instruction type causes the search to stop via `break`.
        if let LineKind::Other { dest_reg: dest_a } = infos[i].kind {
            if is_valid_gp_reg(dest_a) {
                let line_i = infos[i].trimmed(store.get(i));
                // Parse "movq %srcReg, %dstReg" pattern
                if let Some(rest) = line_i.strip_prefix("movq ") {
                    if let Some((src_str, dst_str)) = rest.split_once(',') {
                        let src = src_str.trim_ascii();
                        let dst = dst_str.trim_ascii();
                        let src_fam = register_family_fast(src);
                        let dst_fam = register_family_fast(dst);
                        // Both must be GP registers, different families, both register operands
                        if is_valid_gp_reg(src_fam)
                            && is_valid_gp_reg(dst_fam)
                            && src_fam != dst_fam
                            && src.starts_with('%')
                            && dst.starts_with('%')
                        {
                            // Find the next instruction that is not a
                            // StoreRbp, looking past at most
                            // `REVERSE_MOVE_STORES` of those.  The bound is
                            // on INSTRUCTIONS, not on line indices: deleted
                            // lines and hidden `-g` rows occupy indices, and
                            // an index bound made the same function lose
                            // this fold under `-g` when three debug rows sat
                            // between the stores (simd_defer_chain.c).
                            let mut j = i + 1;
                            let mut stores = 0usize;
                            while j < len {
                                if debug_transparent(store, infos[j], j) {
                                    j += 1;
                                    continue;
                                }
                                if matches!(infos[j].kind, LineKind::StoreRbp { .. })
                                    && stores < REVERSE_MOVE_STORES
                                {
                                    stores += 1;
                                    j += 1;
                                    continue;
                                }
                                break;
                            }
                            if j < len {
                                // Check if line j is the reverse: movq %dstReg, %srcReg
                                if let LineKind::Other { dest_reg: dest_b } = infos[j].kind {
                                    if dest_b == src_fam {
                                        let line_j = infos[j].trimmed(store.get(j));
                                        if let Some(rest_j) = line_j.strip_prefix("movq ") {
                                            if let Some((src_j, dst_j)) = rest_j.split_once(',') {
                                                let src_j = src_j.trim_ascii();
                                                let dst_j = dst_j.trim_ascii();
                                                let src_j_fam = register_family_fast(src_j);
                                                let dst_j_fam = register_family_fast(dst_j);
                                                if src_j_fam == dst_fam && dst_j_fam == src_fam {
                                                    label_refs.mark_nop(store, &mut infos[j], j);
                                                    changed = true;
                                                    i += 1;
                                                    continue;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // --- Pattern: redundant jump to next label ---
        if infos[i].kind == LineKind::Jmp {
            let jmp_line = infos[i].trimmed(store.get(i));
            if let Some(target) = jmp_line.strip_prefix("jmp ") {
                let target = target.trim_ascii();
                // Find the next non-NOP, non-empty line
                let mut found_redundant = false;
                for j in (i + 1)..len {
                    if infos[j].is_nop() || infos[j].kind == LineKind::Empty {
                        continue;
                    }
                    if infos[j].kind == LineKind::Label {
                        let next = infos[j].trimmed(store.get(j));
                        if let Some(label) = next.strip_suffix(':') {
                            if label == target {
                                label_refs.mark_nop(store, &mut infos[i], i);
                                changed = true;
                                found_redundant = true;
                            }
                        }
                    }
                    break;
                }
                if found_redundant {
                    i += 1;
                    continue;
                }
            }
        }

        // --- Pattern: conditional branch inversion for fall-through ---
        // Detects:
        //   jCC .Ltrue        (conditional jump)
        //   jmp .Lfalse       (unconditional jump)
        //   .Ltrue:           (label matching the conditional target)
        //
        // Transforms to:
        //   j!CC .Lfalse      (inverted condition, jump to false target)
        //   .Ltrue:           (fall through naturally)
        //
        // Labels between the two jumps are crossed only when nothing but the
        // fallthrough enters them (`label_is_fallthrough_only`: no branch,
        // jump-table entry or address-of-label names them).  That is the
        // block a later pass emptied — an if/else arm whose phi copies were
        // coalesced away leaves `je .Lrare; .Lcommon: jmp .Ljoin; .Lrare:`.
        // The label stays (unreferenced, harmless); only the jmp goes.  The
        // exact lazy index follows each deletion and branch retargeting.
        if infos[i].kind == LineKind::CondJmp {
            let cond_line = infos[i].trimmed(store.get(i));
            // Parse: "jCC target" -> extract CC and target
            if let Some(space_pos) = cond_line.find(' ') {
                let cc = &cond_line[1..space_pos]; // e.g., "l", "ge", "ne"
                let cond_target = cond_line[space_pos + 1..].trim_ascii();
                // Find the next non-NOP line (should be jmp)
                let mut j = i + 1;
                while j < len
                    && (infos[j].is_nop()
                        || infos[j].kind == LineKind::Empty
                        || (infos[j].kind == LineKind::Label
                            && infos[j]
                                .trimmed(store.get(j))
                                .strip_suffix(':')
                                .is_some_and(|l| l.trim_ascii() != cond_target)
                            && label_refs.is_fallthrough_only(store, infos, j)))
                {
                    j += 1;
                }
                if j < len && infos[j].kind == LineKind::Jmp {
                    let jmp_line = infos[j].trimmed(store.get(j));
                    if let Some(jmp_target) = jmp_line.strip_prefix("jmp ") {
                        let jmp_target = jmp_target.trim_ascii();
                        // Find the next non-NOP/non-empty line after jmp (should be a label)
                        let mut k = j + 1;
                        while k < len && (infos[k].is_nop() || infos[k].kind == LineKind::Empty) {
                            k += 1;
                        }
                        if k < len && infos[k].kind == LineKind::Label {
                            let label_line = infos[k].trimmed(store.get(k));
                            if let Some(label_name) = label_line.strip_suffix(':') {
                                if label_name == cond_target {
                                    let inv_cc = invert_cc(cc);
                                    // Only an ordinary local CFG edge may be
                                    // inverted here. External transfers need the
                                    // marked sibling-call proof in jump_thread.
                                    // In particular, Linux patches unconditional
                                    // return-thunk JMP sites; Jcc-to-thunk is not
                                    // a patchable return and triggers WARNs.
                                    if inv_cc != cc
                                        && jmp_target.starts_with(".L")
                                        && all_editable(infos, &[i, j])
                                    {
                                        let new_line = format!("    j{} {}", inv_cc, jmp_target);
                                        label_refs.replace_line(store, &mut infos[i], i, new_line);
                                        label_refs.mark_nop(store, &mut infos[j], j); // Remove the jmp
                                        changed = true;
                                        i += 1;
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // --- Pattern: preinitialise a one-move phi diamond ---
        //
        //   jCC ALT                 mov SRC, DST
        //   mov SRC, DST     =>     j!CC MERGE
        //   jmp MERGE               ALT:
        // ALT:                       mov OTHER, DST
        //   mov OTHER, DST          MERGE:
        // MERGE:
        //
        // MOV preserves compare flags. Preinitialising the cheap incoming lets
        // the alternate arm overwrite it and removes the unconditional join
        // branch. Require exact one-instruction arms, the same full GP
        // destination, and an alternate source/address independent of DST.
        if infos[i].kind == LineKind::CondJmp {
            let cond = infos[i].trimmed(store.get(i));
            if let Some(sp) = cond.find(' ') {
                let cc = &cond[1..sp];
                let alt_target = cond[sp + 1..].trim_ascii();
                let next_live = |mut p: usize| {
                    while p < len && (infos[p].is_nop() || infos[p].kind == LineKind::Empty) {
                        p += 1;
                    }
                    p
                };
                let mut j = next_live(i + 1);
                // Block emission may name the otherwise-unreferenced
                // fall-through arm. Hoisting across that label is safe only
                // when nothing else names it (checked last: it scans the
                // whole file, and the shape test below rejects almost every
                // conditional jump first -- per-jump scans made this pass
                // quadratic on long branch chains, gcc.c-torture/compile
                // 20001226-1).
                let mut fallthrough_label = None;
                if j < len && infos[j].kind == LineKind::Label {
                    fallthrough_label = Some(j);
                    j = next_live(j + 1);
                }
                let k = next_live(j + 1);
                let l = next_live(k + 1);
                let m = next_live(l + 1);
                let n = next_live(m + 1);
                if n < len
                    && infos[k].kind == LineKind::Jmp
                    && infos[l].kind == LineKind::Label
                    && infos[n].kind == LineKind::Label
                    // Any mention counts, not just direct jumps: a
                    // jump-table entry (`.long .LBBn - .Ljt`) is an edge
                    // too, and `extract_jump_target` does not see it.
                    && fallthrough_label.is_none_or(|fl| {
                        label_refs.is_fallthrough_only(store, infos, fl)
                    })
                {
                    let init = infos[j].trimmed(store.get(j));
                    let alt = infos[m].trimmed(store.get(m));
                    let init_mov = ["movq ", "movl "].iter().find_map(|p| init.strip_prefix(p));
                    let alt_mov = ["movq ", "movl "].iter().find_map(|p| alt.strip_prefix(p));
                    if let (Some(init_ops), Some(alt_ops)) = (init_mov, alt_mov)
                        && let (Some((init_src, init_dst)), Some((alt_src, alt_dst))) =
                            (init_ops.rsplit_once(','), alt_ops.rsplit_once(','))
                    {
                        let dst = init_dst.trim_ascii();
                        let dst_fam = register_family_fast(dst);
                        let alt_label = infos[l].trimmed(store.get(l)).trim_end_matches(':');
                        let merge = infos[n].trimmed(store.get(n)).trim_end_matches(':');
                        let jump_merge = infos[k]
                            .trimmed(store.get(k))
                            .strip_prefix("jmp ")
                            .map(str::trim_ascii);
                        if hoistable_mov_source(init_src)
                            && is_valid_gp_reg(dst_fam)
                            && register_family_fast(alt_dst.trim_ascii()) == dst_fam
                            && !line_refs_gp_family(alt_src, dst_fam)
                            && alt_label == alt_target
                            && jump_merge == Some(merge)
                        {
                            let inv = invert_cc(cc);
                            if inv != cc && all_editable(infos, &[i, j, k]) {
                                let init_owned = init.to_string();
                                let inv_owned = inv.to_string();
                                let merge_owned = merge.to_string();
                                label_refs.replace_line(
                                    store,
                                    &mut infos[i],
                                    i,
                                    format!("    {init_owned}"),
                                );
                                label_refs.replace_line(
                                    store,
                                    &mut infos[j],
                                    j,
                                    format!("    j{inv_owned} {merge_owned}"),
                                );
                                label_refs.mark_nop(store, &mut infos[k], k);
                                changed = true;
                                i += 1;
                                continue;
                            }
                        }
                    }
                }
            }
        }

        // --- Pattern: store/load forwarding across the stored register's
        //     own modification (post-inc/dec shape) ---
        //   movq %S, OFF(%rsp)      ; spill of OLD value
        //   <one line writing %S, not reading OFF, not touching %D or flags-consumers>
        //   movq OFF(%rsp), %D      ; reload of OLD value
        // The reload wants the PRE-modification value, so plain forwarding is
        // wrong — instead hoist the copy above the modifier:
        //   movq %S, %D
        //   <modifier>
        // (store stays; never-read elimination removes it when dead).
        // Conditions: exact width match (Q/L), S != D, the middle line's
        // destination is %S itself (LineKind-visible write), middle line does
        // not reference %D and has no memory operand at OFF, and %D is not a
        // source of the middle line.
        if let LineKind::StoreRbp {
            reg: sr,
            offset: so,
            size: ss,
        } = infos[i].kind
        {
            if matches!(ss, MoveSize::Q | MoveSize::L)
                && is_valid_gp_reg(sr)
                && sr != REG_RSP
                && sr != REG_RBP
            {
                let m = next_non_debug(store, infos, i + 1, len);
                if m < len && !infos[m].is_barrier() {
                    let l = next_non_debug(store, infos, m + 1, len);
                    if l < len && all_editable(infos, &[i, m, l]) {
                        if let LineKind::LoadRbp {
                            reg: lr,
                            offset: lo,
                            size: ls,
                        } = infos[l].kind
                        {
                            let store_base = line_stack_base(infos[i].trimmed(store.get(i)));
                            let load_base = line_stack_base(infos[l].trimmed(store.get(l)));
                            if so == lo
                                && ss == ls
                                && store_base.is_some()
                                && store_base == load_base
                                && is_valid_gp_reg(lr)
                                && lr != REG_RSP
                                && lr != REG_RBP
                                && lr != sr
                            {
                                // Middle line: FULLY redefines %S (explicitly
                                // at 32/64-bit width, or implicitly — `cqto`
                                // overwrites %rdx without naming it),
                                // doesn't read %D, no memory access, and is a
                                // plain register-dest instruction.  The
                                // full-width bar matters: a partial write
                                // (`movb $7, %sl`) leaves the upper bits of
                                // the copied value live, so deleting the
                                // copy would corrupt the later full read.
                                let mid_t = infos[m].trimmed(store.get(m));
                                let mid_writes_s = writes_family_full(&infos[m], mid_t, sr)
                                    && matches!(infos[m].kind, LineKind::Other { .. });
                                let mid_refs_d = infos[m].reg_refs & (1u16 << lr) != 0;
                                // leaq is address ARITHMETIC: `leaq 1(%r11), %r11`
                                // reads no memory (has_indirect_mem is a
                                // classification of the OPERAND TEXT, which
                                // flags any non-frame paren base — for leaq
                                // that is an arithmetic source, not a load).
                                // Any other paren operand is a real access.
                                let mid_is_lea =
                                    mid_t.starts_with("leaq ") || mid_t.starts_with("leal ");
                                let mid_has_mem = infos[m].rbp_offset != RBP_OFFSET_NONE
                                    || (!mid_is_lea
                                        && (infos[m].has_indirect_mem || mid_t.contains("(%")));
                                if mid_writes_s && !mid_refs_d && !mid_has_mem {
                                    let copy = format!(
                                        "    {} {}, {}",
                                        ls.mnemonic(),
                                        reg_id_to_name(sr, ls),
                                        reg_id_to_name(lr, ls)
                                    );
                                    // Rewrite the LOAD line into the hoisted copy and
                                    // swap it before the modifier by rewriting in place:
                                    // line i stays (store), line m becomes the copy,
                                    // line l becomes the modifier's text.
                                    let mid_text_owned = store.get(m).to_string();
                                    label_refs.replace_line(store, &mut infos[m], m, copy);
                                    label_refs.replace_line(
                                        store,
                                        &mut infos[l],
                                        l,
                                        mid_text_owned,
                                    );
                                    changed = true;
                                    i += 1;
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
        }

        // --- Pattern: redundant zero/sign extension (including cltq) ---
        // Uses pre-classified ExtKind to avoid repeated starts_with/ends_with
        // string comparisons on every iteration.
        let mut ext_idx = i + 1;
        while ext_idx < len && ext_idx < i + 10 {
            if debug_transparent(store, infos[ext_idx], ext_idx) {
                ext_idx += 1;
                continue;
            }
            if matches!(infos[ext_idx].kind, LineKind::StoreRbp { .. }) {
                ext_idx += 1;
                continue;
            }
            break;
        }

        if ext_idx < len && !debug_transparent(store, infos[ext_idx], ext_idx) {
            let next_ext = infos[ext_idx].ext_kind;
            let prev_ext = infos[i].ext_kind;

            let is_redundant_ext = match next_ext {
                ExtKind::MovzbqAlRax => matches!(
                    prev_ext,
                    ExtKind::ProducerMovzbqToRax | ExtKind::MovzbqAlRax
                ),
                ExtKind::MovzwqAxRax => matches!(
                    prev_ext,
                    ExtKind::ProducerMovzwqToRax | ExtKind::MovzwqAxRax
                ),
                ExtKind::MovsbqAlRax => matches!(
                    prev_ext,
                    ExtKind::ProducerMovsbqToRax | ExtKind::MovsbqAlRax
                ),
                ExtKind::MovslqEaxRax => matches!(
                    prev_ext,
                    ExtKind::ProducerMovslqToRax | ExtKind::MovslqEaxRax
                ),
                // A sign extension, or the zero extension of a byte or a
                // word: bit 31 is clear and the upper half zero already
                // (`setc %cl; movzbl %cl, %eax; cltq`).
                ExtKind::Cltq => matches!(
                    prev_ext,
                    ExtKind::ProducerMovsbqToRax
                        | ExtKind::ProducerMovswqToRax
                        | ExtKind::ProducerMovslqToRax
                        | ExtKind::ProducerMovqConstRax
                        | ExtKind::MovsbqAlRax
                        | ExtKind::MovslqEaxRax
                        | ExtKind::Cltq
                        | ExtKind::ProducerMovzbToEax
                        | ExtKind::ProducerMovzbqToRax
                        | ExtKind::ProducerMovzwToEax
                        | ExtKind::ProducerMovzwqToRax
                        | ExtKind::MovzbqAlRax
                        | ExtKind::MovzwqAxRax
                ),
                ExtKind::MovlEaxEax => matches!(
                    prev_ext,
                    ExtKind::ProducerArith32
                        | ExtKind::ProducerMovlToEax
                        | ExtKind::ProducerMovzbToEax
                        | ExtKind::ProducerMovzbqToRax
                        | ExtKind::ProducerMovzwToEax
                        | ExtKind::ProducerMovzwqToRax
                        | ExtKind::ProducerDiv32
                        | ExtKind::MovlEaxEax
                ),
                _ => false,
            };

            if is_redundant_ext {
                label_refs.mark_nop(store, &mut infos[ext_idx], ext_idx);
                changed = true;
                i += 1;
                continue;
            }

            // --- Extended scan: cltq past non-rax-clobbering instructions ---
            if next_ext == ExtKind::Cltq && !is_redundant_ext {
                let i_writes_rax = match infos[i].kind {
                    // Exact implicit-write half instead of the coarse
                    // `has_implicit_reg_usage` veto, which answered "yes" for
                    // `cqto` (writes %rdx), `mulx` (reads %rdx) and every other
                    // implicit-operand instruction regardless of family, and so
                    // refused folds that a `%rax`-preserving line allows.
                    LineKind::Other { dest_reg } => {
                        dest_reg == 0
                            || dest_reg == REG_NONE
                            || line_writes_gp_family(&infos[i], infos[i].trimmed(store.get(i)), 0)
                    }
                    LineKind::LoadRbp { reg, .. } => reg == 0,
                    LineKind::StoreRbp { .. } => false,
                    LineKind::Nop | LineKind::Empty => false,
                    _ => true, // conservative: barriers, calls, etc. may write rax
                };

                if !i_writes_rax && i > 0 {
                    let mut found_producer = false;
                    let scan_limit = i.saturating_sub(6);
                    let mut k = i - 1;
                    while k >= scan_limit {
                        if debug_transparent(store, infos[k], k) {
                            if k == 0 {
                                break;
                            }
                            k -= 1;
                            continue;
                        }
                        if matches!(infos[k].kind, LineKind::StoreRbp { .. }) {
                            if k == 0 {
                                break;
                            }
                            k -= 1;
                            continue;
                        }
                        // Stop at barriers (labels, calls, jumps, ret)
                        if infos[k].is_barrier() {
                            break;
                        }
                        // Check if this instruction is a sign-extension producer for rax
                        let k_ext = infos[k].ext_kind;
                        if matches!(
                            k_ext,
                            ExtKind::ProducerMovsbqToRax
                                | ExtKind::ProducerMovswqToRax
                                | ExtKind::ProducerMovslqToRax
                                | ExtKind::ProducerMovqConstRax
                                | ExtKind::MovsbqAlRax
                                | ExtKind::MovslqEaxRax
                                | ExtKind::Cltq
                                | ExtKind::ProducerMovzbToEax
                                | ExtKind::ProducerMovzbqToRax
                                | ExtKind::ProducerMovzwToEax
                                | ExtKind::ProducerMovzwqToRax
                                | ExtKind::MovzbqAlRax
                                | ExtKind::MovzwqAxRax
                        ) {
                            found_producer = true;
                            break;
                        }
                        // Check if this instruction writes to %rax (family 0)
                        let writes_rax = match infos[k].kind {
                            LineKind::Other { dest_reg } => {
                                dest_reg == 0
                                    || dest_reg == REG_NONE
                                    || line_writes_gp_family(
                                        &infos[k],
                                        infos[k].trimmed(store.get(k)),
                                        0,
                                    )
                            }
                            LineKind::LoadRbp { reg, .. } => reg == 0,
                            _ => true, // conservative: treat unknown as writing rax
                        };
                        if writes_rax {
                            break;
                        }
                        if k == 0 {
                            break;
                        }
                        k -= 1;
                    }
                    if found_producer {
                        label_refs.mark_nop(store, &mut infos[ext_idx], ext_idx);
                        changed = true;
                        i += 1;
                        continue;
                    }
                }
            }
        }

        i += 1;
    }
    changed
}

// ── Redundant sign-extension elimination for callee-saved registers ──────────
//
// The codegen emits `movslq %REGd, %REG` after every signed i32 ALU op on
// callee-saved registers. Two patterns are eliminated:
//
// 1. Self sign-extension followed by movslq to rax:
//    movslq %r11d, %r11   ← redundant (the next movslq re-extends)
//    movslq %r11d, %rax
//
// 2. cltq followed by store: the sign-extension is unnecessary since the
//    stored value will be re-extended on the next load.

pub(super) fn eliminate_dead_sign_extensions(
    store: &mut LineStore,
    infos: &mut [LineInfo],
) -> bool {
    let len = store.len();
    let mut changed = false;
    let mut i = 0;

    while i < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }

        let t = infos[i].trimmed(store.get(i));

        // Pattern 1: movslq %REGd, %REG followed by movslq %REGd, %rax
        // The first movslq is dead because the second re-extends from %REGd.
        if t.starts_with("movslq %") && t.contains("d, %") {
            // Parse: "movslq %XXXd, %XXX" (self sign-extension)
            let parts: Vec<&str> = t.split(", ").collect();
            if parts.len() == 2 {
                let src = parts[0].trim_start_matches("movslq ");
                let dst = parts[1];
                // Check if it's a self sign-extension: src without 'd' suffix == dst
                let src_base = src.trim_end_matches('d');
                if src_base == dst {
                    // Look ahead for another movslq from the same 32-bit register
                    let mut j = i + 1;
                    let mut found_re_extend = false;
                    while j < len && j < i + 4 {
                        if infos[j].is_nop() {
                            j += 1;
                            continue;
                        }
                        let t2 = infos[j].trimmed(store.get(j));
                        // Next instruction uses %REGd as source (re-extends)
                        if t2.starts_with("movslq ") && t2.contains(src) {
                            found_re_extend = true;
                            break;
                        }
                        // If the 64-bit form is used before re-extension, we can't remove
                        if t2.contains(dst) {
                            break;
                        }
                        j += 1;
                    }
                    if found_re_extend {
                        mark_nop(&mut infos[i]);
                        changed = true;
                        i += 1;
                        continue;
                    }
                }
            }
        }

        // Pattern 2: cltq is dead when the next %rax consumer is a 32-bit op
        // redefining %rax from %eax alone, OR a store of %rax whose slot is
        // only ever re-read narrow/sign-extending (smart recovery: a narrow
        // store is trivially safe; a full-width store keeps the cltq dead
        // iff every later load of the slot re-derives or ignores the upper
        // half — only a full-width movq reload observes the sign-extended
        // bits). Barriers, slot rewrites, slot-address escapes and indirect
        // memory end the scan conservatively.
        if t == "cltq" {
            let mut j = i + 1;
            let mut can_eliminate = false;
            while j < len && j < i + 8 {
                if infos[j].is_nop() {
                    j += 1;
                    continue;
                }
                if infos[j].is_barrier() {
                    break;
                }
                match infos[j].kind {
                    LineKind::StoreRbp {
                        reg: 0,
                        offset: n,
                        size,
                    } => {
                        // Narrow store persists only the low bits: the cltq
                        // upper half is discarded by the store itself — BUT
                        // only if no later full-width %rax consumer observes
                        // the extended bits before %rax is rewritten.
                        // `cltq; movl %eax,M; movq %rax,N; cmpq N(%rbp),%rax`
                        // (the add_overflow truncate/extend round-trip,
                        // gcc.c-torture execute/pr122943.c) previously
                        // eliminated the cltq on the narrow store alone,
                        // leaving the stale wide value in the full-width
                        // store's slot.
                        if !matches!(size, MoveSize::Q) {
                            let mut k2 = j + 1;
                            let mut narrow_only = true;
                            let mut scans2 = 0usize;
                            while k2 < len && scans2 < 64 {
                                scans2 += 1;
                                if infos[k2].is_nop() {
                                    k2 += 1;
                                    continue;
                                }
                                if infos[k2].is_barrier() {
                                    // Conservative: the extension may escape.
                                    narrow_only = false;
                                    break;
                                }
                                match infos[k2].kind {
                                    // Full-width store of %rax observes the
                                    // extended upper half.
                                    LineKind::StoreRbp {
                                        reg: 0,
                                        size: MoveSize::Q,
                                        ..
                                    } => {
                                        narrow_only = false;
                                        break;
                                    }
                                    // %eax-only store: upper half still stale.
                                    LineKind::StoreRbp { reg: 0, .. } => {
                                        k2 += 1;
                                        continue;
                                    }
                                    // Anything that REWRITES %rax makes the
                                    // stale extension irrelevant.
                                    LineKind::LoadRbp { reg: 0, .. }
                                    | LineKind::Other { dest_reg: 0 } => break,
                                    // Any other %rax reference (e.g. a 64-bit
                                    // `cmpq M(%rbp), %rax` or `movq %rax, %rX`)
                                    // may observe the upper half.
                                    _ => {
                                        if infos[k2].reg_refs & 1 != 0 {
                                            narrow_only = false;
                                            break;
                                        }
                                        k2 += 1;
                                        continue;
                                    }
                                }
                            }
                            if narrow_only {
                                can_eliminate = true;
                            }
                            break;
                        }
                        // A full-width store keeps the extended upper half in
                        // memory, so the extension is dead only if no reader
                        // of the slot observes it -- slot reasoning, valid for
                        // a frame slot. `disp(%rbp)` is one only while %rbp is
                        // the frame pointer; otherwise the store writes an
                        // object that later code or the caller may read in
                        // full, and the scan below cannot see those readers.
                        if infos[j].trimmed(store.get(j)).contains("(%rbp)")
                            && !super::relay_and_lea::function_range(store, infos, j).is_some_and(
                                |(fs, fe)| {
                                    super::load_op_fuse::rbp_is_frame_pointer(store, infos, fs, fe)
                                },
                            )
                        {
                            break;
                        }
                        let mut k = j + 1;
                        let mut safe = true;
                        let mut saw_load = false;
                        let mut scans = 0usize;
                        while k < len && scans < 64 {
                            scans += 1;
                            if infos[k].is_nop() {
                                k += 1;
                                continue;
                            }
                            if infos[k].is_barrier() {
                                safe = false;
                                break;
                            }
                            match infos[k].kind {
                                LineKind::LoadRbp { offset: lo, .. } if lo == n => {
                                    saw_load = true;
                                    let tk = infos[k].trimmed(store.get(k)).trim_ascii_start();
                                    if tk.starts_with("movq ") {
                                        safe = false; // full-width read of upper half
                                        break;
                                    }
                                }
                                LineKind::StoreRbp { offset: so, .. } if so == n => {
                                    safe = false; // slot rewritten
                                    break;
                                }
                                _ => {
                                    if infos[k].has_indirect_mem {
                                        safe = false;
                                        break;
                                    }
                                    // Any other slot reference (xmm load, lea
                                    // escape, ...) is not proven narrow.
                                    let tk = infos[k].trimmed(store.get(k));
                                    if let Some((_, off)) = super::direct_stack_slot_in_line(tk) {
                                        if off == n {
                                            safe = false;
                                            break;
                                        }
                                    }
                                }
                            }
                            k += 1;
                        }
                        if scans >= 64 {
                            safe = false;
                        }
                        if safe && saw_load {
                            can_eliminate = true;
                        }
                        break;
                    }
                    LineKind::Other { dest_reg: 0 } => {
                        // Something writes to %rax — check if it's a 32-bit op
                        // that only uses %eax (the cltq upper bits don't matter)
                        let tj = infos[j].trimmed(store.get(j));
                        if is_32bit_eax_consumer(tj) {
                            can_eliminate = true;
                        }
                        break;
                    }
                    _ => {
                        // Non-store, non-%rax-write — check if it reads rax
                        if infos[j].reg_refs & 1 != 0 {
                            break; // reads rax, can't eliminate
                        }
                        j += 1;
                        continue;
                    }
                }
            }
            if can_eliminate {
                mark_nop(&mut infos[i]);
                changed = true;
                i += 1;
                continue;
            }
        }

        // Pattern 3: movslq %REGd, %REG (self sign-extension) where the register
        // is overwritten before being read in 64-bit context. Also handles the
        // common accumulator pattern:
        //   movslq %REGd, %REG       → NOP (or kept if REG has other 64-bit readers)
        //   movq %REG, %rax          → movl %REGd, %eax (32-bit copy)
        //   addl/imull/.., %eax      → unchanged (only uses 32 bits)
        if t.starts_with("movslq %") {
            let parts: Vec<&str> = t.split(", ").collect();
            if parts.len() == 2 {
                let src = parts[0].trim_start_matches("movslq ");
                let dst = parts[1];
                // Use register family comparison to detect self sign-extension.
                // This handles both classic regs (%ebx→%rbx) and extended (%r8d→%r8).
                let src_family = super::super::types::register_family_fast(src);
                let dst_family = super::super::types::register_family_fast(dst);
                if src_family == dst_family && src_family != super::super::types::REG_NONE {
                    let reg_family = dst_family;
                    // GP-only: the self sign-extension only exists for
                    // general registers.  A vector spelling (`movslq %xmm0,
                    // %xmm0`) parses to the same family on both sides and
                    // would shift the 16-bit reg_ref mask by 24+ — an
                    // overflow panic, not a pattern hit.
                    if (1..=super::super::types::REG_GP_MAX).contains(&reg_family) {
                        // rax is handled by cltq pattern
                        let reg_bit = 1u16 << reg_family;

                        // Sub-pattern 3a: next non-NOP is `movq %REG, %rax` followed
                        // by a 32-bit consumer of %eax. Replace both movslq+movq with
                        // a single `movl %REGd, %eax`.
                        let mut j = i + 1;
                        while j < len && infos[j].is_nop() {
                            j += 1;
                        }
                        if j < len && !infos[j].is_barrier() {
                            let reg64 = dst; // e.g., "%rbx"
                            let expected_movq = format!("movq {}, %rax", reg64);
                            let tj = infos[j].trimmed(store.get(j));
                            if tj == expected_movq {
                                // Found movq %REG, %rax. Check the next instruction
                                // is a 32-bit consumer of %eax.
                                let mut k = j + 1;
                                while k < len && infos[k].is_nop() {
                                    k += 1;
                                }
                                // A store of %rax persists all 64 bits, so it is
                                // NOT a 32-bit consumer: replacing the sign-extending
                                // movslq+movq with a zero-extending movl would corrupt
                                // the stored upper half.
                                let next_is_32bit = if k < len && !infos[k].is_barrier() {
                                    match infos[k].kind {
                                        LineKind::Other { dest_reg: 0 } => {
                                            let tk = infos[k].trimmed(store.get(k));
                                            is_32bit_eax_consumer(tk)
                                        }
                                        _ => false,
                                    }
                                } else {
                                    false
                                };

                                if next_is_32bit {
                                    // Verify %REG is overwritten before next 64-bit read
                                    let mut m = j + 1;
                                    let mut reg_safe = true;
                                    while m < len && m < j + 12 {
                                        if infos[m].is_nop() {
                                            m += 1;
                                            continue;
                                        }
                                        if infos[m].is_barrier() {
                                            break;
                                        }
                                        if infos[m].reg_refs & reg_bit == 0 {
                                            m += 1;
                                            continue;
                                        }
                                        // Found reference to %REG
                                        match infos[m].kind {
                                            LineKind::LoadRbp { reg, .. } if reg == reg_family => {
                                                break; // overwritten → safe
                                            }
                                            LineKind::Other { dest_reg }
                                                if dest_reg == reg_family =>
                                            {
                                                break; // overwritten → safe
                                            }
                                            _ => {
                                                reg_safe = false;
                                                break;
                                            }
                                        }
                                    }

                                    if reg_safe
                                        && all_editable(infos, &[i, j])
                                        && !infos[i].volatile_access
                                        && !infos[j].volatile_access
                                    {
                                        // Replace: NOP the movslq, replace movq with movl
                                        mark_nop(&mut infos[i]);
                                        let new_movl = format!("    movl {}, %eax", src);
                                        replace_line(store, &mut infos[j], j, new_movl);
                                        changed = true;
                                        i += 1;
                                        continue;
                                    }
                                }
                            }
                        }

                        // Sub-pattern 3b: %REG is overwritten before any 64-bit read.
                        // Also safe if %REG is only read in 32-bit form (%REGd).
                        let reg32_suffix = src; // e.g. "%ebx"
                        let reg64_name = dst; // e.g. "%rbx"
                        let mut j2 = i + 1;
                        let mut can_eliminate = false;
                        while j2 < len && j2 < i + 12 {
                            if infos[j2].is_nop() {
                                j2 += 1;
                                continue;
                            }
                            if infos[j2].is_barrier() {
                                break;
                            }
                            if infos[j2].reg_refs & reg_bit == 0 {
                                j2 += 1;
                                continue;
                            }
                            // This instruction references our register family.
                            match infos[j2].kind {
                                LineKind::LoadRbp { reg, .. } if reg == reg_family => {
                                    // Overwritten by load from stack → safe
                                    can_eliminate = true;
                                    break;
                                }
                                LineKind::Other { dest_reg } if dest_reg == reg_family => {
                                    // Written to by another instruction → safe, UNLESS the
                                    // instruction also READS the 64-bit form (e.g.
                                    // `movzbl (%rcx,%rdi),%edi` uses %rdi as a SIB index
                                    // while writing %edi). NOP-ing the preceding movslq
                                    // then misaddresses the load for negative indices.
                                    let line_text = infos[j2].trimmed(store.get(j2));
                                    if line_text.contains(reg64_name) {
                                        break;
                                    }
                                    can_eliminate = true;
                                    break;
                                }
                                _ => {
                                    // Check if it only reads the 32-bit form.
                                    // If the line contains %REGd but NOT %REG (64-bit),
                                    // the sign-extension upper bits don't matter.
                                    let line_text = infos[j2].trimmed(store.get(j2));
                                    if line_text.contains(reg32_suffix)
                                        && !line_text.contains(reg64_name)
                                    {
                                        // 32-bit-only read → safe, continue scanning
                                        j2 += 1;
                                        continue;
                                    }
                                    // 64-bit read → NOT safe
                                    break;
                                }
                            }
                        }
                        if can_eliminate {
                            mark_nop(&mut infos[i]);
                            changed = true;
                            i += 1;
                            continue;
                        }
                    }
                }
            }
        }

        i += 1;
    }
    changed
}

/// Compose `leaq d(%B), %T` into an adjacent self-scaled consumer
/// `lea{q,l} d2(%T, %T, s), %D`: `(B + d) * (1 + s) + d2` is
/// `B + B*s + (d*(1+s) + d2)`, i.e. `lea{q,l} d'(%B, %B, s), %D` — exact modulo
/// 2^64 for `leaq` and modulo 2^32 for `leal` (which reads only the low bits
/// of the sum). A `leal` producer zero-extends `B + d` before the multiply,
/// which the identity survives only modulo 2^32 — so it composes into a
/// `leal` consumer only. `%B` must be a 64-bit, index-capable register
/// (not `%rsp`), both consumer slots must name `%T` at 64 bits (no addr32),
/// and `d'` must fit a signed 32-bit displacement. The caller proves the
/// producer's value dead after the consumer.
fn compose_self_scaled_lea(
    next: &str,
    producer_is_leal: bool,
    t_fam: RegId,
    base: &str,
    base_fam: RegId,
    disp_text: &str,
) -> Option<String> {
    let (b_u, t_u) = (base_fam as usize, t_fam as usize);
    if b_u >= REG_NAMES[0].len() || t_u >= REG_NAMES[0].len() || base_fam == REG_RSP {
        return None;
    }
    if REG_NAMES[0][b_u] != base {
        return None;
    }
    let op = next
        .get(..5)
        .filter(|o| *o == "leal " || (*o == "leaq " && !producer_is_leal))?;
    let (addr, dest) = next[5..].rsplit_once(',')?;
    let (addr, dest) = (addr.trim_ascii(), dest.trim_ascii());
    let d_fam = register_family_fast(dest);
    if d_fam == REG_NONE || d_fam > REG_GP_MAX {
        return None;
    }
    let open = addr.find('(')?;
    let inner = addr.strip_suffix(')')?.get(open + 1..)?;
    let f: Vec<&str> = inner.split(',').map(str::trim_ascii).collect();
    let t64 = REG_NAMES[0][t_u];
    if f.len() != 3 || f[0] != t64 || f[1] != t64 {
        return None;
    }
    let s: i64 = match f[2] {
        "1" => 1,
        "2" => 2,
        "4" => 4,
        "8" => 8,
        _ => return None,
    };
    let d = parse_lea_disp(disp_text)?;
    let d2 = parse_lea_disp(&addr[..open])?;
    let nd = d.checked_mul(1 + s)?.checked_add(d2)?;
    i32::try_from(nd).ok()?;
    let nd = if nd == 0 {
        String::new()
    } else {
        nd.to_string()
    };
    Some(format!("{op}{nd}({base}, {base}, {s}), {dest}"))
}

/// Register-name mentions of `fam` (every width, the high byte included) in
/// the SOURCE operands of `t` — everything before the last top-level comma.
/// The LEA-into-memory fold splices exactly one `%T` slot, so its redefining
/// path requires exactly one such mention.
fn source_family_mentions(t: &str, fam: RegId) -> usize {
    let fam_u = fam as usize;
    if fam_u >= REG_NAMES[0].len() {
        return usize::MAX; // fail closed
    }
    let Some(c) = last_top_level_comma(t.as_bytes()) else {
        return 0;
    };
    let src = &t[..c];
    let high = (fam_u < 4).then(|| HIGH_BYTE_NAMES[fam_u]);
    REG_NAMES
        .iter()
        .map(|row| row[fam_u])
        .chain(high)
        .map(|name| {
            src.match_indices(name)
                .filter(|(pos, _)| {
                    src.as_bytes()
                        .get(pos + name.len())
                        .is_none_or(|ch| !ch.is_ascii_alphanumeric())
                })
                .count()
        })
        .sum()
}

// ── LEA-to-memory SIB folding ───────────────────────────────────────────────
//
// Fold the already-emitted form:
//   leaq (%base,%index,scale), %tmp
//   movX (%tmp), %dst
// into:
//   movX (%base,%index,scale), %dst
//
// This is deliberately a late textual peephole. It handles GEPs whose IR
// lifetime proof is unavailable by the time the mature accumulator backend
// emits them, while the whole-function dead-register check keeps the rewrite
// sound across CFG edges.

fn try_fold_single_base_lea(
    store: &mut LineStore,
    infos: &mut [LineInfo],
    dead: &mut LazyDeadness,
    i: usize,
    len: usize,
    producer_is_leal: bool,
    dst_family: u8,
) -> Option<usize> {
    let lea = infos[i].trimmed(store.get(i));
    let (addr_text, dst_text) = lea[5..].rsplit_once(',')?;
    let addr_text = addr_text.trim_ascii();
    let dst_text = dst_text.trim_ascii();
    let open = addr_text.find('(')?;
    let close = addr_text.rfind(')')?;
    let base = addr_text[open + 1..close].trim_ascii();
    if !base.starts_with('%') {
        return None;
    }
    let base_family = register_family_fast(base);
    if base_family == REG_NONE || base_family > REG_GP_MAX {
        return None;
    }
    let mut j = i + 1;
    while j < len && infos[j].is_nop() {
        j += 1;
    }
    if j >= len || infos[j].is_barrier() {
        return None;
    }
    let next = infos[j].trimmed(store.get(j));
    // `leaq d(%B), %T; lea{q,l} d2(%T, %T, s), %D` is
    // `lea{q,l} d*(1+s)+d2(%B, %B, s), %D` (see
    // `compose_self_scaled_lea`); the double mention rules the
    // one-slot splice below out, so compose it here.
    if let Some(composed) = compose_self_scaled_lea(
        next,
        producer_is_leal,
        dst_family,
        base,
        base_family,
        &addr_text[..open],
    ) {
        let redefines = composed
            .rsplit_once(',')
            .is_some_and(|(_, d)| register_family_fast(d.trim_ascii()) == dst_family);
        if all_editable(infos, &[i, j])
            && !infos[i].volatile_access
            && !infos[j].volatile_access
            && (redefines || dead.dead_after(store, infos, j, dst_family, &[i, j]))
        {
            mark_nop(&mut infos[i]);
            replace_line(store, &mut infos[j], j, format!("    {composed}"));
            dead.invalidate_span(store, infos, i, j);
            return Some(j + 1);
        }
    }
    if producer_is_leal {
        return None;
    }
    // A consumer that full-width-redefines the LEA destination kills its
    // value here (`movq (%rdx), %rdx`), admitting even `base == dst`.
    let consumer_redefines_dst =
        fam_written_only_as_dest(next, dst_family) && source_family_mentions(next, dst_family) == 1;
    if dst_family == base_family && !consumer_redefines_dst {
        return None;
    }
    // Compose, never splice text: `8(%rdx)` after `leaq 2(%r9),%rdx`
    // is `10(%r9)`. See `splice_lea_into_mem_operand`.
    let replacement = splice_lea_into_mem_operand(next, dst_text, addr_text)?;
    if !consumer_redefines_dst && !dead.dead_after(store, infos, j, dst_family, &[i, j]) {
        return None;
    }
    // SOUNDNESS: the LEA dest must be FULLY absorbed by the address
    // replacement unless the consumer redefines it as its fresh dest.
    let residue_ok = if consumer_redefines_dst {
        fam_written_only_as_dest(&replacement, dst_family)
    } else {
        !line_refs_gp_family(&replacement, dst_family)
    };
    if !residue_ok
        || !all_editable(infos, &[i, j])
        || infos[i].volatile_access
        || infos[j].volatile_access
    {
        return None;
    }
    mark_nop(&mut infos[i]);
    replace_line(store, &mut infos[j], j, format!("    {replacement}"));
    dead.invalidate_span(store, infos, i, j);
    Some(j + 1)
}

pub(super) fn fold_lea_into_memory_op(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let mut changed = false;
    let mut dead = LazyDeadness::new();
    let mut i = 0;
    while i < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }
        let lea = infos[i].trimmed(store.get(i));
        // `leal` producers feed only the self-scaled compose below (a
        // `leal` consumer reads just the low 32 bits); every memory-operand
        // fold needs the full 64-bit address and stays `leaq`-only.
        let producer_is_leal = lea.starts_with("leal ");
        if !lea.starts_with("leaq ") && !producer_is_leal {
            i += 1;
            continue;
        }
        let Some((addr_text, dst_text)) = lea[5..].rsplit_once(',') else {
            i += 1;
            continue;
        };
        let addr_text = addr_text.trim_ascii();
        let dst_text = dst_text.trim_ascii();
        if !dst_text.starts_with('%') {
            i += 1;
            continue;
        }
        let dst_family = register_family_fast(dst_text);
        if dst_family == REG_NONE || dst_family > REG_GP_MAX {
            i += 1;
            continue;
        }
        let Some(open) = addr_text.find('(') else {
            i += 1;
            continue;
        };
        let Some(close) = addr_text.rfind(')') else {
            i += 1;
            continue;
        };
        if close <= open || close + 1 != addr_text.len() {
            i += 1;
            continue;
        }
        let fields: Vec<&str> = addr_text[open + 1..close]
            .split(',')
            .map(str::trim_ascii)
            .collect();
        // Single-base form: `leaq disp(%base), %dst` with no index/scale.
        // This is the dominant shape emitted for pointer induction in hot
        // loops (gzip longest_match): `leaq 2(%r9),%rdx; movzbl (%rdx),%edi`.
        // The SIB-only matcher below never fired on it, so each byte compare
        // paid a dead LEA + a register round-trip. Fold it to
        // `movzbl disp(%base),%edi` when the temporary is provably dead.
        if fields.len() == 1 {
            if let Some(next_i) = try_fold_single_base_lea(
                store,
                infos,
                &mut dead,
                i,
                len,
                producer_is_leal,
                dst_family,
            ) {
                changed = true;
                i = next_i;
            } else {
                i += 1;
            }
            continue;
        }
        if producer_is_leal
            || fields.len() > 3
            || fields.iter().any(|field| !field.starts_with('%'))
        {
            i += 1;
            continue;
        }
        let base = fields[0];
        let index = fields[1];
        let base_family = register_family_fast(base);
        let index_family = register_family_fast(index);
        if base_family == REG_NONE
            || index_family == REG_NONE
            || base_family > REG_GP_MAX
            || index_family > REG_GP_MAX
        {
            i += 1;
            continue;
        }
        if fields.len() == 3 && !matches!(fields[2], "1" | "2" | "4" | "8") {
            i += 1;
            continue;
        }

        let mut j = i + 1;
        while j < len && infos[j].is_nop() {
            j += 1;
        }
        if j >= len || infos[j].is_barrier() {
            i += 1;
            continue;
        }
        let next = infos[j].trimmed(store.get(j));
        // Same consumer-redefines-dst admission as the single-base arm (the
        // LEA value dies at the consumer's fresh destination write; the
        // composed address keeps reading the pre-LEA base/index).
        // One spliced slot only — see the single-base arm.
        let consumer_redefines_dst = fam_written_only_as_dest(next, dst_family)
            && source_family_mentions(next, dst_family) == 1;
        if !consumer_redefines_dst && (dst_family == base_family || dst_family == index_family) {
            i += 1;
            continue;
        }
        // Compose the LEA address with the consumer operand -- summing the
        // displacements, never gluing their text together (`8(%r9)` after
        // `leaq 8(%r13,%r10),%r9` is `16(%r13, %r10)`, not `88(...)`).
        let folded = splice_lea_into_mem_operand(next, dst_text, addr_text);
        let Some(replacement) = folded else {
            // A common store shape uses one extra address-register copy:
            //   leaq (...), %rdi
            //   movq %rdi, %rcx
            //   movb $0, (%rcx)
            // Fold that form as well, provided the copied temporary is dead.
            if let Some((src, tmp)) = next
                .strip_prefix("movq ")
                .and_then(|rest| rest.split_once(','))
            {
                let src = src.trim_ascii();
                let tmp = tmp.trim_ascii();
                let tmp_family = register_family_fast(tmp);
                if src == dst_text
                    && tmp.starts_with('%')
                    && tmp_family <= REG_GP_MAX
                    && tmp_family != base_family
                    && tmp_family != index_family
                {
                    let mut k = j + 1;
                    while k < len && infos[k].is_nop() {
                        k += 1;
                    }
                    if k < len && !infos[k].is_barrier() {
                        let mem_next = infos[k].trimmed(store.get(k));
                        if let Some(replacement) =
                            splice_lea_into_mem_operand(mem_next, tmp, addr_text)
                            && dead.dead_after(store, infos, k, tmp_family, &[j, k])
                            // SOUNDNESS (sqlite3): removing the leaq leaves the
                            // LEA destination register undefined. The
                            // temporary-copy check alone is not enough: the
                            // leaq dest (e.g. %r13 = GEP result) is commonly
                            // read by SUBSEQUENT stores through
                            // displacement-form operands like `movw $0, 2(%r13)`
                            // (field stores of a promoted struct). The fold
                            // must also prove the leaq dest is dead after the
                            // folded memory operation. Without this, sqlite3's
                            // opcode/schema-init store sequence wrote struct
                            // fields through an undefined base register.
                            && all_editable(infos, &[i, j, k])
                            && !infos[i].volatile_access
                            && !infos[j].volatile_access
                            && !infos[k].volatile_access
                            && dead.dead_after(store, infos, k, dst_family, &[i, j])
                            && !line_refs_gp_family(&replacement, tmp_family)
                            && !line_refs_gp_family(&replacement, dst_family)
                        {
                            mark_nop(&mut infos[i]);
                            mark_nop(&mut infos[j]);
                            replace_line(store, &mut infos[k], k, format!("    {}", replacement));
                            dead.invalidate_span(store, infos, i, k);
                            changed = true;
                            i = k + 1;
                            continue;
                        }
                    }
                }
            }
            i += 1;
            continue;
        };
        // The address fields were already evaluated by LEA. Removing it is
        // valid only if the temporary is dead after the memory operation —
        // or the memory op redefines the destination (its write kills the
        // LEA value; see the single-base arm).
        if !consumer_redefines_dst && !dead.dead_after(store, infos, j, dst_family, &[i, j]) {
            i += 1;
            continue;
        }
        // Same full-absorption rule as the single-base arm: a leftover
        // reference to the LEA dest outside the replaced address operand
        // means the LEA is still live and must not be dropped. On the
        // redefining path the residue may live in the composed address and
        // the fresh destination only.
        let residue_ok = if consumer_redefines_dst {
            fam_written_only_as_dest(&replacement, dst_family)
        } else {
            !line_refs_gp_family(&replacement, dst_family)
        };
        if !residue_ok
            || !all_editable(infos, &[i, j])
            || infos[i].volatile_access
            || infos[j].volatile_access
        {
            i += 1;
            continue;
        }
        mark_nop(&mut infos[i]);
        replace_line(store, &mut infos[j], j, format!("    {}", replacement));
        dead.invalidate_span(store, infos, i, j);
        changed = true;
        i = j + 1;
    }
    changed
}

/// A move source that may be executed ABOVE the branch it is hoisted past
/// without introducing a fault: register-to-register moves and immediates
/// cannot fault, and plain displacement-only stack slots (`-16(%rbp)`,
/// `8(%rsp)`) read inside the established frame. Every other memory form
/// may address user memory: hoisting `movl (%rsi), %edi` out of its arm
/// made `c ? *p : *q` dereference a NULL `p` on the path that never reads
/// it (measured: sel(0, NULL, &valid) segfaulted). Indexed/scaled stack
/// forms (any comma) are rejected too — a scaled index can leave the
/// frame. The alternate arm is never moved by the pattern, so only the
/// init source needs this classification.
fn hoistable_mov_source(src: &str) -> bool {
    let s = src.trim_ascii();
    if let Some(imm) = s.strip_prefix('$') {
        return !imm.is_empty();
    }
    if s.starts_with('%') {
        return is_valid_gp_reg(register_family_fast(s));
    }
    !s.contains(',') && (s.ends_with("(%rbp)") || s.ends_with("(%rsp)"))
}

/// Does `line` reference any name of GP register family `fam`
/// (%rax/%eax/%ax/%al tiers)? Conservative true for out-of-range families.
fn line_refs_gp_family(line: &str, fam: u8) -> bool {
    use super::super::types::REG_NAMES;
    if fam as usize >= REG_NAMES[0].len() {
        return true;
    }
    for tier in REG_NAMES.iter() {
        let name = tier[fam as usize];
        if name.is_empty() {
            continue;
        }
        // REG_NAMES entries already carry the '%' prefix (see the
        // fold_lea_all_uses_in_block comment about the "%%rdx" bug class);
        // match them verbatim, with a boundary check so %r1 does not match
        // inside %r10.
        let pat = name;
        let mut start = 0;
        while let Some(pos) = line[start..].find(pat) {
            let abs = start + pos;
            let end = abs + pat.len();
            let boundary = line
                .as_bytes()
                .get(end)
                .is_none_or(|&c| !(c as char).is_ascii_alphanumeric());
            if boundary {
                return true;
            }
            start = end;
        }
    }
    false
}

// ── SIB indexed addressing folding ──────────────────────────────────────────
//
// The accumulator-based codegen computes `base + index` manually:
//   movq %REG_IDX, %rax       ; copy index to accumulator
//   addq %REG_BASE, %rax      ; compute address
//   [movq %rax, %REG_TMP]     ; optional: copy to another register
//   movX SRC, (%rax|%REG_TMP) ; store through computed address
//   (or movX (%rax|%REG_TMP), DST for loads)
//
// This pass folds these into x86 SIB indexed addressing:
//   movX SRC, (%REG_BASE,%REG_IDX)
//
// Requirements: REG_IDX and REG_BASE must be callee-saved or otherwise
// guaranteed not clobbered between definition and use.

/// Fold `leaq (%base,%index[,scale]), %tmp` into EVERY memory operand that
/// uses `(%tmp)` within the same basic block, then delete the LEA.
///
/// `fold_lea_into_memory_op` only rewrites the IMMEDIATELY following
/// instruction and only when the temporary dies at that single use. Vectorized
/// inner loops break both assumptions at once. matmul's kernel is
///
/// ```text
///     leaq (%r8,%r10), %r11
///     leaq (%rsi,%r10), %r13          <- next insn is another LEA
///     vmovupd (%r13), %ymm0           <- %r13 used here ...
///     vfmadd231pd (%r11), %ymm1, %ymm0
///     vmovupd %ymm0, (%r13)           <- ... and again here
/// ```
///
/// so neither LEA folds and the loop pays two address computations plus two
/// registers per iteration. x86 addresses the whole thing for free in the SIB
/// byte, which is what ICX emits (`vfmadd213pd ymm1, ymm0, [rax+8*r8-64]`).
///
/// Soundness requirements, all enforced below:
///   * scan stops at the first barrier — folding across a branch would move an
///     address computation onto a path that never executed it;
///   * every intervening instruction must leave BOTH base and index untouched,
///     otherwise the folded operand would read different registers than the
///     LEA did (this is the check the older pass gets for free by only ever
///     looking at the very next line);
///   * `%tmp` must be dead after the last rewritten use, and must not be read
///     in any form the rewrite does not cover: a memory operand based on
///     `%tmp` (`(%tmp)`, `8(%tmp)`, `8(%tmp,%idx,4)`) is rewritten by address
///     COMPOSITION through `splice_lea_into_mem_operand` (displacements are
///     summed, never concatenated as text); plain register reads block the
///     fold;
///   * `%tmp` must differ from base and index, or deleting the LEA would
///     change the value the folded operand reads.
pub(super) fn fold_lea_all_uses_in_block(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let mut changed = false;
    let mut dead = LazyDeadness::new();
    let mut i = 0;

    while i < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }
        let lea = infos[i].trimmed(store.get(i));
        if !lea.starts_with("leaq ") {
            i += 1;
            continue;
        }

        let Some((addr_text, dst_text)) = lea[5..].rsplit_once(',') else {
            i += 1;
            continue;
        };
        let (addr_text, dst_text) = (addr_text.trim_ascii(), dst_text.trim_ascii());
        if !dst_text.starts_with('%') {
            i += 1;
            continue;
        }
        let dst_family = register_family_fast(dst_text);
        if dst_family == REG_NONE || dst_family > REG_GP_MAX {
            i += 1;
            continue;
        }

        let (Some(open), Some(close)) = (addr_text.find('('), addr_text.rfind(')')) else {
            i += 1;
            continue;
        };
        if close <= open || close + 1 != addr_text.len() {
            i += 1;
            continue;
        }
        let fields: Vec<&str> = addr_text[open + 1..close]
            .split(',')
            .map(str::trim_ascii)
            .collect();
        // Only the two- and three-field SIB forms; the single-base form is
        // already handled (and folding it here would duplicate that work).
        if fields.len() < 2 || fields.len() > 3 {
            i += 1;
            continue;
        }
        if fields.iter().any(|f| !f.starts_with('%')) {
            i += 1;
            continue;
        }
        if fields.len() == 3 && !matches!(fields[2], "1" | "2" | "4" | "8") {
            i += 1;
            continue;
        }

        let base_family = register_family_fast(fields[0]);
        let index_family = register_family_fast(fields[1]);
        if base_family == REG_NONE
            || index_family == REG_NONE
            || base_family > REG_GP_MAX
            || index_family > REG_GP_MAX
            || dst_family == base_family
            || dst_family == index_family
        {
            i += 1;
            continue;
        }

        let dst64 = REG_NAMES[0][dst_family as usize];

        // Collect every rewritable use up to the end of the block, with its
        // composed replacement text.
        let mut uses: Vec<(usize, String)> = Vec::new();
        let mut ok = true;
        let mut n = i + 1;
        while n < len {
            if infos[n].is_nop() {
                n += 1;
                continue;
            }
            if infos[n].is_barrier() {
                break;
            }
            let t = infos[n].trimmed(store.get(n));

            // Base or index redefined (explicitly or implicitly — `cqto`
            // overwrites %rdx without naming it) => the LEA's value is no
            // longer reproducible from them; stop (uses collected so far are
            // still valid only if we fold nothing after this point).
            if writes_family(&infos[n], t, base_family) || writes_family(&infos[n], t, index_family)
            {
                break;
            }
            if infos[n].reg_refs & (1u16 << dst_family) != 0 || line_refs_gp_family(t, dst_family) {
                // A memory operand based on %tmp absorbs the LEA by address
                // composition (`8(%tmp)` sums the displacements; it is never
                // spliced as text). The rewritten line must not mention %tmp
                // anywhere else: any such mention reads the LEA's value.
                if let Some(rep) = splice_lea_into_mem_operand(t, dst_text, addr_text)
                    && !line_refs_gp_family(&rep, dst_family)
                {
                    uses.push((n, rep));
                } else {
                    // A pure redefinition of %tmp ends its live range cleanly:
                    // everything after belongs to a different value.
                    // `writes_family` also sees architectural implicit writes
                    // (`cqto` redefining an %rdx temporary).
                    // REG_NAMES entries already include the '%' prefix; the old
                    // format!("%{}", ..) built "%%rdx", which never matched, so
                    // a redefinition of the destination register was INVISIBLE
                    // to this scan (vectorize_float_matmul: C[0][0] += ...
                    // executed against A's address).
                    if writes_family(&infos[n], t, dst_family)
                        && !t[..t.rfind(',').unwrap_or(t.len())].contains(dst64)
                    {
                        break;
                    }
                    ok = false;
                    break;
                }
            }
            n += 1;
        }

        // Need at least two rewritable uses to beat the existing single-use
        // pass; with one use that pass already fires (and is better tested).
        if !ok || uses.len() < 2 {
            i += 1;
            continue;
        }
        // %tmp must be dead after its last rewritten use (on every path,
        // including around back edges).
        let mut owned: Vec<usize> = Vec::with_capacity(uses.len() + 1);
        owned.push(i);
        owned.extend(uses.iter().map(|(u, _)| *u));
        let last_use = uses[uses.len() - 1].0;
        if !all_editable(infos, &owned)
            || uses.iter().any(|(u, _)| infos[*u].volatile_access)
            || !dead.dead_after(store, infos, last_use, dst_family, &owned)
        {
            i += 1;
            continue;
        }

        for (u, rep) in uses {
            replace_line(store, &mut infos[u], u, format!("    {}", rep));
        }
        dead.invalidate(store, infos, i);
        mark_nop(&mut infos[i]);
        changed = true;
        i += 1;
    }
    changed
}

pub(super) fn fold_base_index_addressing(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let mut changed = false;
    let mut dead = LazyDeadness::new();
    let mut i = 0;

    while i < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }

        // Look for: movq %REG, %rax (copy a GP register to accumulator)
        let ti = infos[i].trimmed(store.get(i));
        if !ti.starts_with("movq %") || !ti.ends_with(", %rax") {
            i += 1;
            continue;
        }

        // Extract the source register (the index)
        let idx_reg = &ti[5..ti.len() - 6]; // strip "movq " prefix and ", %rax" suffix
        if !idx_reg.starts_with('%') || idx_reg == "%rax" || idx_reg == "%rcx" {
            i += 1;
            continue;
        }
        // Must be a valid GP register
        let idx_family = register_family_fast(idx_reg);
        if idx_family == REG_NONE || idx_family > REG_GP_MAX {
            i += 1;
            continue;
        }

        // Next non-NOP: must be addq %REG_BASE, %rax
        let mut j = i + 1;
        while j < len && infos[j].is_nop() {
            j += 1;
        }
        if j >= len || infos[j].is_barrier() {
            i += 1;
            continue;
        }

        let tj = infos[j].trimmed(store.get(j));
        if !tj.starts_with("addq %") || !tj.ends_with(", %rax") {
            i += 1;
            continue;
        }

        let base_reg = &tj[5..tj.len() - 6]; // strip "addq " and ", %rax"
        if !base_reg.starts_with('%') || base_reg == "%rax" {
            i += 1;
            continue;
        }
        let base_family = register_family_fast(base_reg);
        if base_family == REG_NONE || base_family > REG_GP_MAX {
            i += 1;
            continue;
        }

        // Next non-NOP: either a memory op using (%rax), or movq %rax, %REG_TMP
        let mut k = j + 1;
        while k < len && infos[k].is_nop() {
            k += 1;
        }
        if k >= len || infos[k].is_barrier() {
            i += 1;
            continue;
        }

        let tk = infos[k].trimmed(store.get(k));

        // Case 1: Direct use — the mem op uses (%rax)
        if let Some(folded) = try_fold_mem_op_with_sib(tk, "(%rax)", base_reg, idx_reg, 0) {
            // Safety: verify rax is dead after k. The NOP'd instructions
            // leave rax without the computed address. If anything reads rax
            // after k expecting the address, the fold is unsafe. The scan is
            // whole-function (not window-until-barrier): a read in a LATER
            // basic block is just as unsafe as one in the same block.
            let rax_dead = dead.dead_after(store, infos, k, 0, &[i, j, k]);
            if rax_dead && all_editable(infos, &[i, j, k]) && !infos[k].volatile_access {
                mark_nop(&mut infos[i]); // remove movq %REG, %rax
                mark_nop(&mut infos[j]); // remove addq %REG_BASE, %rax
                replace_line(store, &mut infos[k], k, folded);
                dead.invalidate(store, infos, k);
                changed = true;
                i = k + 1;
                continue;
            }
        }

        // Case 2: Intermediate copy — movq %rax, %REG_TMP, then mem op on (%REG_TMP)
        // tmp can equal base_reg (common: base loaded into %rcx, then %rcx reused
        // for the computed address). After we eliminate the addq, %base_reg still
        // holds the original base value, so SIB (%base,%idx) is correct.
        if tk.starts_with("movq %rax, %") {
            let tmp_reg = &tk[11..]; // after "movq %rax, " (includes the %)
            let tmp_family = register_family_fast(tmp_reg);
            if tmp_family != REG_NONE && tmp_family <= REG_GP_MAX && tmp_family != idx_family
            // idx must differ from tmp
            {
                let mut m = k + 1;
                while m < len && infos[m].is_nop() {
                    m += 1;
                }
                if m < len && !infos[m].is_barrier() {
                    let tm = infos[m].trimmed(store.get(m));
                    let addr_pat = format!("(%{})", &tmp_reg[1..]); // e.g. "(%rcx)"
                    if let Some(folded) =
                        try_fold_mem_op_with_sib(tm, &addr_pat, base_reg, idx_reg, tmp_family)
                    {
                        // Safety: verify %TMP is dead after m. If anything
                        // reads %TMP after the folded mem op, the NOP'd movq
                        // at k means %TMP holds a stale value. Whole-function
                        // scan (not window-until-barrier): cross-block reads
                        // (e.g. phi copy-backs) are just as unsafe.
                        let tmp_dead = dead.dead_after(store, infos, m, tmp_family, &[k, m]);
                        // SOUNDNESS: the fold removes the `movq %idx, %rax`
                        // AND `addq %base, %rax`, leaving %rax undefined. The
                        // tmp-copy deadness alone is not sufficient: a later
                        // instruction may read %rax expecting the computed
                        // address (the accumulator is reused constantly).
                        let rax_dead = dead.dead_after(store, infos, m, 0, &[i, j, k, m]);

                        if tmp_dead
                            && rax_dead
                            && all_editable(infos, &[i, j, k, m])
                            && !infos[m].volatile_access
                        {
                            mark_nop(&mut infos[i]); // remove movq %REG, %rax
                            mark_nop(&mut infos[j]); // remove addq
                            mark_nop(&mut infos[k]); // remove movq %rax, %TMP
                            replace_line(store, &mut infos[m], m, folded);
                            dead.invalidate(store, infos, m);
                            changed = true;
                            i = m + 1;
                            continue;
                        }
                    }
                }
            }
        }

        i += 1;
    }
    changed
}

/// Try to replace a memory operand `(ADDR_PAT)` in an instruction with SIB `(%BASE,%IDX)`.
/// Returns the new instruction text if the pattern matches.
///
/// `(ADDR_PAT)` holds `%base + %idx` with no displacement of its own, so a
/// consumer displacement (`8(%rax)`) stays in front of the substituted
/// operand unchanged and every occurrence reads the same address.
///
/// `addr_fam` is the family `ADDR_PAT` names. The fold deletes the
/// instructions that defined it, so the consumer must not READ that family
/// through any other operand (`addq (%rax), %rax` would read an undefined
/// accumulator); a pure overwrite (`movq (%rax), %rax`) is fine.
fn try_fold_mem_op_with_sib(
    instr: &str,
    addr_pat: &str,
    base_reg: &str,
    idx_reg: &str,
    addr_fam: RegId,
) -> Option<String> {
    if !instr.contains(addr_pat) {
        return None;
    }
    // A segment-prefixed operand that gains an index is a segment SIB; the
    // `CCC_NO_SEG_SIB` kill switch must cover this fold as well.
    if !super::relay_and_lea::seg_sib_enabled()
        && (instr.contains("%gs:") || instr.contains("%fs:"))
    {
        return None;
    }
    let sib = format!("(%{}, %{})", &base_reg[1..], &idx_reg[1..]);
    let folded = instr.replace(addr_pat, &sib);
    // Judge the text OUTSIDE the substituted operands: `%base` may itself be
    // the address family (`movq %rax, %rcx; movb $0, (%rcx)` folds to
    // `(%rcx, %r14)`, which reads the ORIGINAL base in %rcx, still intact).
    let outside = instr.replace(addr_pat, "");
    if line_refs_gp_family(&outside, addr_fam) && !pure_family_write(&folded, addr_fam) {
        return None;
    }
    Some(format!("    {}", folded))
}

/// Does `td` (a trimmed asm line) REDEFINE the whole GP family `fam` from a
/// value that cannot depend on the family's previous contents?
///
/// This is the question every "the old value is dead from here on" scan has to
/// ask, and the classifier's answer is not sufficient: `LineInfo::dest_reg`
/// names the *destination* of an AT&T two-address ALU op, but such an op reads
/// that destination too. `xorl %r11d, %r8d` therefore "writes" %r8 while being
/// the last consumer of the value a fold is about to destroy — treating it as a
/// kill is a silent miscompilation (found on add-xor-rotate/ARX chains, where
/// the folded `addl 28(%rsp), %r8d` clobbered a still-live rotate result that a
/// later `xorl %r11d, %r8d` reads).
///
/// Accepted kills, and nothing else:
///   * `mov*` / `lea` writing the 32- or 64-bit register name as its sole
///     destination token (a 32-bit write zero-extends, so it does retire the
///     old 64-bit value), provided no *source* mentions the family at any
///     width — `movq 8(%r13), %r13` reads it through the base register,
///     `movzbl %al, %eax` reads it as the source byte;
///   * the `xorl/xorq %R, %R` zeroing idiom, whose result is value-independent.
///
/// Rejected (deliberately, as "may read"): RMW ALU/shift ops, `not/neg/inc/dec/
/// bswap`, `cmov*` (the old value survives the not-taken edge), `setcc` and
/// byte/word `mov` (partial writes), `pop`, and anything unclassified.
fn pure_family_write(td: &str, fam: RegId) -> bool {
    use super::super::types::REG_NAMES;
    let fam_us = fam as usize;
    if fam_us >= REG_NAMES[0].len() {
        return false;
    }
    let name64 = REG_NAMES[0][fam_us];
    let name32 = REG_NAMES[1][fam_us];
    if td == format!("xorl {0}, {0}", name32) || td == format!("xorq {0}, {0}", name64) {
        return true;
    }
    let Some(sp) = td.find(' ') else {
        return false;
    };
    let head = &td[..sp];
    // `lea` computes from its sources; `mov*` (including the zero/sign-
    // extending forms) writes its destination unconditionally.
    if !(head.starts_with("mov") || head.starts_with("lea")) {
        return false;
    }
    let Some(comma) = td.rfind(',') else {
        return false; // no explicit destination operand at all
    };
    // String moves (`movsq`, `rep movsb`, ...) and vector `movdqa`-family forms
    // never carry a bare GP register as their final operand, so requiring the
    // destination token to be exactly the 32-/64-bit register name excludes
    // them; byte/word destinations are excluded the same way (partial write)
    // and so is any memory destination such as `movl $0, (%r8)`.
    let dest = td[comma + 1..].trim_ascii();
    if dest != name32 && dest != name64 {
        return false;
    }
    // A source may still read the family: `movq 8(%r13), %r13`,
    // `movzbl %al, %eax`, `leaq (%r8,%r8,2), %r8`.
    !line_refs_gp_family(&td[..comma], fam as u8)
}

// ── Accumulator ALU + store folding ─────────────────────────────────────────
//
// Folds the pattern:
//   movl %REGd, %eax            (copy 32-bit value to accumulator)
//   addl OFFSET(%rsp), %eax     (32-bit ALU op with memory source)
//   cltq                        (sign-extend for 64-bit store)
//   movq %rax, OFFSET2(%rsp)    (64-bit store)
//
// Into:
//   addl OFFSET(%rsp), %REGd    (ALU directly in register)
//   movl %REGd, OFFSET2(%rsp)   (32-bit store, no sign-extend needed)
//
// Saves 2 instructions per occurrence. Common in arith_loop where 32-bit
// variables are stored to 64-bit stack slots through the accumulator.

pub(super) fn fold_accumulator_alu_store(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let mut changed = false;
    let mut i = 0;

    while i < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }

        // Step 1: Look for `movl %REGd, %eax`
        let (src_reg32, src_family) = {
            let ti = infos[i].trimmed(store.get(i));
            if !ti.starts_with("movl %") || !ti.ends_with(", %eax") {
                i += 1;
                continue;
            }
            let sr = &ti[5..ti.len() - 6];
            if !sr.starts_with('%') || sr == "%eax" {
                i += 1;
                continue;
            }
            let sf = register_family_fast(sr);
            if sf == REG_NONE || sf == 0 {
                i += 1;
                continue;
            }
            (sr.to_string(), sf)
        };

        // Step 2: Next non-NOP must be `addl/subl/andl/orl/xorl STACK, %eax`
        let mut j = i + 1;
        while j < len && infos[j].is_nop() {
            j += 1;
        }
        if j >= len || infos[j].is_barrier() {
            i += 1;
            continue;
        }

        let (alu_op_s, mem_src_s) = {
            let tj = infos[j].trimmed(store.get(j));
            let ao = if let Some(pos) = tj.find(' ') {
                &tj[..pos]
            } else {
                i += 1;
                continue;
            };
            if !matches!(ao, "addl" | "subl" | "andl" | "orl" | "xorl") {
                i += 1;
                continue;
            }
            if !tj.ends_with(", %eax") {
                i += 1;
                continue;
            }
            let ms = tj[ao.len() + 1..tj.len() - 6].trim_ascii().to_string();
            if !ms.ends_with("(%rsp)") && !ms.ends_with("(%rbp)") {
                i += 1;
                continue;
            }
            (ao.to_string(), ms)
        };

        // Step 3: The instruction after the ALU must be a 32-bit STORE of
        // %eax directly (no `cltq` sign-extension in between).
        //
        // SOUNDNESS: the original pattern was `movl %REGd,%eax;
        // OP mem,%eax; cltq; movq %rax,slot`, and the pass rewrote it to
        // `OP mem,%REGd; movl %REGd,slot`. That was UNSOUND: `cltq` sign-extends
        // the 32-bit ALU result to 64 bits, so the original `movq %rax,slot`
        // stores 8 bytes (upper 4 bytes = 0xFFFFFFFF when the result is
        // negative). The rewrite stored only 4 bytes (`movl %REGd`), corrupting
        // the adjacent stack slot and dropping the sign extension. We therefore
        // only fold when the ALU result is stored as 32 bits with NO sign
        // extension (`movl %eax,slot`), so `OP mem,%REGd; movl %REGd,slot` is
        // exactly equivalent.
        let mut m = j + 1;
        while m < len && infos[m].is_nop() {
            m += 1;
        }
        if m >= len || infos[m].is_barrier() {
            i += 1;
            continue;
        }

        let store_dst_s = {
            let is_32bit_store_rax = match infos[m].kind {
                LineKind::StoreRbp {
                    reg: 0,
                    size: MoveSize::L,
                    ..
                } => true,
                _ => {
                    let tm = infos[m].trimmed(store.get(m));
                    tm.starts_with("movl %eax, ")
                        && (tm.ends_with("(%rsp)") || tm.ends_with("(%rbp)"))
                }
            };
            if !is_32bit_store_rax {
                i += 1;
                continue;
            }
            let tm = infos[m].trimmed(store.get(m));
            tm[11..].to_string() // after "movl %eax, "
        };

        // Step 4: Verify %SRC_REG is dead from the point we modify it (j)
        // until it is overwritten. The transform does `OP mem, %REGd`, which
        // DESTROYS %REGd; if %REGd is read before being overwritten (or is live
        // on another edge at a barrier), the transform is unsound.
        //
        // ms178 (session 32): the old scan had TWO soundness holes that
        // miscompiled HUF_readDTableX2_wksp -O2 (kernel zstd):
        //   1. It was limited to a 16-instruction window (`n < j + 16`). A
        //      register whose next use lay beyond the window (e.g. a value
        //      homed in %r13 whose live range continues into a loop whose
        //      header is >16 instructions away) was treated as dead, the fold
        //      fired, and the loop read the clobbered register — nbBits became
        //      scaleLog (12-11=1) and HUF_fillDTableX2ForWeight overflowed the
        //      DTable with length=1<<11.
        //   2. In the fallback arm, an instruction that merely REFERENCES the
        //      source register (`tn.contains(src_reg32)`) was treated as
        //      benign and skipped. A reference is a READ: the fold destroys
        //      the value, so any read before the next overwrite is fatal.
        //   The scan must therefore run to the next barrier (labels/branches
        //   delimit the region where liveness can be proven block-locally) and
        //   treat ANY reference that is not a recognized overwrite as a use.
        let src_bit = 1u16 << src_family;
        let mut n = j + 1;
        let mut src_safe = true;
        while n < len {
            if infos[n].is_nop() {
                n += 1;
                continue;
            }
            if infos[n].is_barrier() {
                // A branch/label means %SRC may be LIVE on another path; the
                // transform overwrites %SRC with the ALU result, so we cannot
                // prove safety here. This was the soundness bug (previously it
                // broke and left src_safe=true, corrupting %SRC on other edges).
                src_safe = false;
                break;
            }
            if infos[n].reg_refs & src_bit == 0 {
                n += 1;
                continue;
            }
            match infos[n].kind {
                LineKind::LoadRbp { reg, .. } if reg == src_family => break,
                LineKind::Other { dest_reg } if dest_reg == src_family => {
                    // DEST != DEAD. The classifier reports the destination of a
                    // two-address ALU op, which ALSO reads it: `xorl %r11d, %r8d`
                    // is the last consumer of the value this fold destroys, not a
                    // redefinition of it. Only a full, value-independent write
                    // retires the old value; anything else is a use.
                    let tn = infos[n].trimmed(store.get(n));
                    if pure_family_write(tn, src_family) {
                        break;
                    }
                    src_safe = false;
                    break;
                }
                _ => {
                    // Any other reference to the source family is a READ of
                    // the value the fold is about to destroy (or an
                    // unrecognized write form): not provably safe.
                    src_safe = false;
                    break;
                }
            }
        }
        if !src_safe {
            i += 1;
            continue;
        }

        // SOUNDNESS (v9 / BUG-003): after the fold, %eax no longer holds the
        // ALU result — `OP mem, %REGd` writes %REG, and the store is rewritten
        // to `movl %REGd, slot`. Later uses that still read %eax expecting the
        // add result (inlined adler32_copy_tail: `sum2 += new_adler` after
        // `adler += byte`) would observe the *pre-add* copy, typically the
        // just-loaded byte. Require %eax to be dead or overwritten after the
        // store before folding.
        if !all_editable(infos, &[i, j, m])
            || infos[j].volatile_access
            || infos[m].volatile_access
            || !rax_elidable_after(store, infos, m + 1, len)
        {
            i += 1;
            continue;
        }

        // Transform! Replace 3 instructions with 2 (no cltq, 32-bit store).
        mark_nop(&mut infos[i]);
        let new_alu = format!("    {} {}, {}", alu_op_s, mem_src_s, src_reg32);
        replace_line(store, &mut infos[j], j, new_alu);
        let new_store = format!("    movl {}, {}", src_reg32, store_dst_s);
        replace_line(store, &mut infos[m], m, new_store);

        changed = true;
        i = m + 1;
    }
    changed
}

/// Check if an instruction is a 32-bit operation that consumes %eax,
/// meaning it only uses the lower 32 bits and then zero-extends the result.
/// Examples: addl, subl, imull, andl, orl, xorl, movl, etc.
fn is_32bit_eax_consumer(trimmed: &str) -> bool {
    // 32-bit ALU ops on %eax — these read %eax (lower 32 bits only)
    // and write back to %eax (zero-extending to 64 bits).
    if trimmed.ends_with(", %eax") || trimmed.ends_with("l %eax") {
        let op = if let Some(pos) = trimmed.find(' ') {
            &trimmed[..pos]
        } else {
            trimmed
        };
        return matches!(
            op,
            "addl"
                | "subl"
                | "imull"
                | "andl"
                | "orl"
                | "xorl"
                | "shll"
                | "shrl"
                | "sarl"
                | "movl"
                | "leal"
        );
    }
    false
}

// ── FP XMM↔GPR round-trip elimination ────────────────────────────────────────
//
// float_ops.rs emits FP binops as:
//   movq -N(%rbp), %rax    ; load lhs into GPR
//   movq %rax, %xmm0       ; shuttle to XMM ← wasteful
//   movq -M(%rbp), %rcx    ; load rhs into GPR
//   movq %rcx, %xmm1       ; shuttle to XMM ← wasteful
//   mulsd %xmm1, %xmm0     ; actual operation
//   movq %xmm0, %rax       ; result back to GPR ← wasteful
//   movq %rax, -P(%rbp)    ; store
//
// This pass eliminates the GPR intermediaries:
//   LoadRbp{rax,Q}  + "movq %rax, %xmm0"  → "movsd -N(%rbp), %xmm0"
//   LoadRbp{rcx,Q}  + "movq %rcx, %xmm1"  → "movsd -M(%rbp), %xmm1"
//   "movq %xmm0,%rax" + StoreRbp{rax,Q}   → "movsd %xmm0, -P(%rbp)"
//
// This reduces 7 instructions to 4 (then fold_fp_memory_operands reduces to 3).

pub(super) fn eliminate_fp_xmm_roundtrips(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let mut changed = false;
    let len = store.len();
    let mut gp_dead = LazyDeadness::new();
    // Frame-slot / XMM liveness oracle for Pattern E (built lazily: most
    // files never reach that pattern).
    let mut lv: Option<FpLiveness> = None;
    let mut i = 0;

    while i < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }

        // Pattern X: XMM -> GPR -> XMM relay. The mature emitter uses the
        // integer accumulator as a compatibility bridge for values that are
        // already in XMM registers. Replace the two bit-moves with one scalar
        // FP move when the bridge register is dead afterwards.
        let line_i = infos[i].trimmed(store.get(i));
        if line_i.starts_with("movq %xmm") {
            let Some((src, dst_gpr)) = line_i[5..].rsplit_once(',') else {
                i += 1;
                continue;
            };
            let src = src.trim_ascii();
            let dst_gpr = dst_gpr.trim_ascii();
            let gpr_family = register_family_fast(dst_gpr);
            if (dst_gpr == "%rax" || dst_gpr == "%rcx")
                && gpr_family <= REG_GP_MAX
                && src.starts_with('%')
            {
                let mut j = i + 1;
                while j < len && infos[j].is_nop() {
                    j += 1;
                }
                if j < len {
                    let relay = infos[j].trimmed(store.get(j));
                    let expected = format!("movq {}, %xmm", dst_gpr);
                    if relay.starts_with(&expected) {
                        let dst_xmm = relay
                            .rsplit_once(',')
                            .map(|(_, dst)| dst.trim_ascii())
                            .unwrap_or("");
                        if !dst_xmm.is_empty()
                            && all_editable(infos, &[i, j])
                            && gp_dead.dead_after(store, infos, j, gpr_family, &[i, j])
                        {
                            // GP-to-XMM MOVQ zeroes bits 127:64. A register
                            // MOVSD would merge stale bits and add a false
                            // dependency; XMM-to-XMM MOVQ is bit-exact.
                            let replacement = format!("    movq {}, {}", src, dst_xmm);
                            replace_line(store, &mut infos[i], i, replacement);
                            mark_nop(&mut infos[j]);
                            gp_dead.invalidate(store, infos, i);
                            changed = true;
                            i = j + 1;
                            continue;
                        }
                    }
                }
            }
        }

        // Pattern A: LoadRbp{rax(0) or rcx(1), Q} then "movq %gpr, %xmmN"
        if let LineKind::LoadRbp {
            reg: load_reg,
            offset,
            size: MoveSize::Q,
        } = infos[i].kind
        {
            if load_reg <= 1 {
                let mut j = i + 1;
                while j < len && j < i + 4 && infos[j].is_nop() {
                    j += 1;
                }
                if j < len && !infos[j].is_nop() {
                    let line_j = infos[j].trimmed(store.get(j));
                    // Generalize to any %xmmN destination (the emitter rotates
                    // through xmm2..xmm13); the load_reg selects the bridge GPR.
                    let bridge = if load_reg == 0 {
                        "movq %rax, "
                    } else {
                        "movq %rcx, "
                    };
                    if line_j.starts_with(bridge) {
                        let xmm_str = &line_j[bridge.len()..];
                        // SOUNDNESS: this rewrites the LOAD itself, so the
                        // bridge GPR loses its only definition. It may only be
                        // dropped when nothing reads it afterwards. Pattern B
                        // has always checked this (rax_elidable_after); Pattern
                        // A never did, and generalising it from %xmm0/%xmm1 to
                        // all sixteen XMM registers widened a latent
                        // miscompile: for
                        //     movq -24(%rbp), %rax
                        //     movq %rax, %xmm7
                        //     addq $7, %rax        <- still reads %rax
                        // the pass emitted `movsd -24(%rbp), %xmm7` and left
                        // `addq $7, %rax` reading a register nothing defines.
                        if xmm_str.starts_with("%xmm") && !xmm_str.contains(' ') {
                            let mut k = j + 1;
                            while k < len && infos[k].is_nop() {
                                k += 1;
                            }
                            let bridge_dead = if load_reg == 0 {
                                rax_elidable_after(store, infos, k, len)
                            } else {
                                gp_dead.dead_after(store, infos, j, 1 /* rcx */, &[i, j])
                            };
                            if bridge_dead && all_editable(infos, &[i, j]) {
                                let load_text = infos[i].trimmed(store.get(i));
                                let base = if load_text.contains("(%rsp)") {
                                    "rsp"
                                } else {
                                    "rbp"
                                };
                                let new_text =
                                    format!("    movsd {}(%{}), {}", offset, base, xmm_str);
                                replace_line(store, &mut infos[i], i, new_text);
                                mark_nop(&mut infos[j]);
                                if let Some(o) = lv.as_mut() {
                                    o.refresh_at(store, infos, i);
                                }
                                gp_dead.invalidate(store, infos, i);
                                changed = true;
                                i += 1;
                                continue;
                            }
                        }
                    }
                }
            }
        }

        // Pattern B: "movq %xmmN, %rax" then StoreRbp{rax, Q} → one movsd.
        // The original pass only matched %xmm0; the accumulator-based FP
        // emitter rotates through %xmm2..%xmm13, so every other spill still
        // paid the GPR round-trip. Match any %xmmN (a valid 64-bit bit-copy
        // source) whose %rax bridge register is dead afterwards.
        if let LineKind::Other { dest_reg: 0 } = infos[i].kind {
            let line_i = infos[i].trimmed(store.get(i));
            if line_i.starts_with("movq %xmm") && line_i.ends_with(", %rax") {
                let src_xmm = &line_i[5..line_i.len() - 6]; // strip "movq " and ", %rax"
                if src_xmm.starts_with("%xmm") {
                    let mut j = i + 1;
                    while j < len && j < i + 4 && infos[j].is_nop() {
                        j += 1;
                    }
                    if j < len {
                        if let LineKind::StoreRbp {
                            reg: 0,
                            offset,
                            size: MoveSize::Q,
                        } = infos[j].kind
                        {
                            let mut k = j + 1;
                            while k < len && infos[k].is_nop() {
                                k += 1;
                            }
                            if rax_elidable_after(store, infos, k, len) {
                                let store_text = infos[j].trimmed(store.get(j));
                                let base = if store_text.contains("(%rsp)") {
                                    "rsp"
                                } else {
                                    "rbp"
                                };
                                if !all_editable(infos, &[i, j]) {
                                    i += 1;
                                    continue;
                                }
                                let new_text =
                                    format!("    movsd {}, {}(%{})", src_xmm, offset, base);
                                mark_nop(&mut infos[i]);
                                replace_line(store, &mut infos[j], j, new_text);
                                if let Some(o) = lv.as_mut() {
                                    o.refresh_at(store, infos, i);
                                }
                                changed = true;
                                i = j + 1;
                                continue;
                            }
                        }
                    }
                }
            }
        }

        // Pattern E: StoreRbp{rax, O} immediately followed by "movq %rax, %xmmN"
        // The stack store is dead (value used from %rax directly). NOP it so
        // Pattern D can fire on the adjacent movq-from-ptr + movq-to-xmm.
        if let LineKind::StoreRbp {
            reg: 0,
            offset,
            size: MoveSize::Q,
        } = infos[i].kind
        {
            let mut j = i + 1;
            while j < len && j < i + 4 && infos[j].is_nop() {
                j += 1;
            }
            if j < len {
                let line_j = infos[j].trimmed(store.get(j));
                if line_j == "movq %rax, %xmm0" || line_j == "movq %rax, %xmm1" {
                    // The slot must be dead after the store on EVERY path —
                    // including the loop back-edge (patE.c: the home slot of
                    // a loop-carried double is read at the loop top of the
                    // next iteration, textually ABOVE this store).  The old
                    // forward text scan could not see that reader.
                    let base = if infos[i].trimmed(store.get(i)).contains("(%rsp)") {
                        4
                    } else {
                        5
                    };
                    let oracle = lv.get_or_insert_with(|| FpLiveness::new(store, infos));
                    if !infos[i].pinned && oracle.slot_dead_after(i, base, offset, 8) {
                        mark_nop(&mut infos[i]);
                        oracle.refresh_at(store, infos, i);
                        changed = true;
                        // Don't advance i past j; let Pattern D fire next iteration.
                        i += 1;
                        continue;
                    }
                }
            }
        }

        // Pattern D: "movq (%<ptr>), %rax" immediately followed by
        // "movq %rax, %xmmN" → "movsd (%<ptr>), %xmmN".
        // Fires after Pattern E removes the intervening dead StoreRbp.
        if let LineKind::Other { dest_reg: 0 } = infos[i].kind {
            let line_i = infos[i].trimmed(store.get(i));
            if line_i.starts_with("movq (%") && line_i.ends_with("), %rax") {
                let mut j = i + 1;
                while j < len && j < i + 4 && infos[j].is_nop() {
                    j += 1;
                }
                if j < len {
                    let line_j = infos[j].trimmed(store.get(j));
                    let xmm = if line_j == "movq %rax, %xmm0" {
                        Some("%xmm0")
                    } else if line_j == "movq %rax, %xmm1" {
                        Some("%xmm1")
                    } else {
                        None
                    };
                    if let Some(xmm_str) = xmm {
                        // Extract pointer register from "movq (%<ptr>), %rax"
                        let ptr_reg = &line_i[7..line_i.len() - 7]; // strip "movq (%" and "), %rax"
                        let mut k = j + 1;
                        while k < len && infos[k].is_nop() {
                            k += 1;
                        }
                        if all_editable(infos, &[i, j])
                            && !infos[i].volatile_access
                            && rax_elidable_after(store, infos, k, len)
                        {
                            let new_text = format!("    movsd (%{}), {}", ptr_reg, xmm_str);
                            replace_line(store, &mut infos[i], i, new_text);
                            mark_nop(&mut infos[j]);
                            if let Some(o) = lv.as_mut() {
                                o.refresh_at(store, infos, i);
                            }
                            changed = true;
                            i = j + 1;
                            continue;
                        }
                    }
                }
            }
        }

        // Pattern F: "movq %xmm0, %rax" + "movq %rax, %<gprA>" +
        //            "movq %<gprB>, %rcx" + "movq %<gprA>, (%rcx)"
        //          → "movsd %xmm0, (%<gprB>)" + NOP the rest.
        // This folds the 4-instruction store-through-pointer chain.
        if let LineKind::Other { dest_reg: 0 } = infos[i].kind {
            let line_i = infos[i].trimmed(store.get(i));
            if line_i == "movq %xmm0, %rax" {
                // Find J: "movq %rax, %<gprA>"
                let mut j = i + 1;
                while j < len && j < i + 4 && infos[j].is_nop() {
                    j += 1;
                }
                if j < len {
                    let line_j = infos[j].trimmed(store.get(j));
                    if line_j.starts_with("movq %rax, %") && !line_j.ends_with("%xmm0") {
                        let gpr_a = &line_j[12..]; // "movq %rax, %" is 12 chars
                        // Find K: "movq %<gprB>, %rcx"
                        let mut k = j + 1;
                        while k < len && k < j + 4 && infos[k].is_nop() {
                            k += 1;
                        }
                        if k < len {
                            let line_k = infos[k].trimmed(store.get(k));
                            if line_k.starts_with("movq %") && line_k.ends_with(", %rcx") {
                                let gpr_b = &line_k[6..line_k.len() - 6]; // strip "movq %" and ", %rcx"
                                // Find L: "movq %<gprA>, (%rcx)"
                                let mut l = k + 1;
                                while l < len && l < k + 4 && infos[l].is_nop() {
                                    l += 1;
                                }
                                if l < len {
                                    let expected_l = format!("movq %{}, (%rcx)", gpr_a);
                                    let line_l = infos[l].trimmed(store.get(l));
                                    if line_l == expected_l {
                                        // Check rax not live after J, gprA not live after L.
                                        let mut after_j = j + 1;
                                        while after_j < len && infos[after_j].is_nop() {
                                            after_j += 1;
                                        }
                                        if all_editable(infos, &[i, j, k, l])
                                            && !infos[l].volatile_access
                                            && rax_elidable_after(store, infos, after_j, len)
                                        {
                                            let new_text = format!("    movsd %xmm0, (%{})", gpr_b);
                                            replace_line(store, &mut infos[i], i, new_text);
                                            mark_nop(&mut infos[j]);
                                            mark_nop(&mut infos[k]);
                                            mark_nop(&mut infos[l]);
                                            if let Some(o) = lv.as_mut() {
                                                o.refresh_at(store, infos, i);
                                            }
                                            changed = true;
                                            i = l + 1;
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        i += 1;
    }
    changed
}

// ── Pointer-deref stack elimination (Pattern H) ─────────────────────────────
//
// Matches the common codegen idiom:
//   movq (%<ptr>), %rax          [I] load through pointer into GPR
//   movq %rax, -O(%rbp)          [J] spill to stack slot
//   ... (gap, no write to O(%rbp) or %<ptr>) ...
//   movsd/mulsd/addsd -O(%rbp)   [K] FP use of the spilled value
//
// Folds to:  NOP I, NOP J,  replace O(%rbp) in K with (%<ptr>).
// This eliminates the GPR round-trip and stack spill.
//
pub(super) fn fold_ptr_deref_through_stack(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let mut changed = false;
    let mut lv: Option<FpLiveness> = None;
    let mut i = 0;

    while i < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }

        // Match I: "movq (%<ptr>), %rax"
        if let LineKind::Other { dest_reg: 0 } = infos[i].kind {
            let line_i = infos[i].trimmed(store.get(i));
            if line_i.starts_with("movq (%") && line_i.ends_with("), %rax") {
                let ptr_reg = &line_i[7..line_i.len() - 7]; // between "movq (%" and "), %rax"

                // Match J: immediately adjacent StoreRbp{0, O, Q}
                let mut j = i + 1;
                while j < len && j < i + 4 && infos[j].is_nop() {
                    j += 1;
                }
                if j >= len {
                    i += 1;
                    continue;
                }
                if let LineKind::StoreRbp {
                    reg: 0,
                    offset,
                    size: MoveSize::Q,
                } = infos[j].kind
                {
                    let store_text = infos[j].trimmed(store.get(j));
                    let base = if store_text.contains("(%rsp)") {
                        "rsp"
                    } else {
                        "rbp"
                    };
                    let offset_str = format!("{}(%{})", offset, base);
                    let ptr_mem = format!("(%{})", ptr_reg);

                    // Scan forward from j+1 for first FP use of O(%rbp).
                    let mut k = j + 1;
                    let mut ptr_modified = false;
                    let mut rax_overwritten = false;
                    let mut count = 0;
                    let mut found = false;

                    while k < len && count < 20 {
                        if infos[k].is_nop() {
                            k += 1;
                            continue;
                        }
                        let t = infos[k].trimmed(store.get(k));

                        // Stop at control flow.
                        if t.starts_with('j') || t.starts_with("call") || t.starts_with("ret") {
                            break;
                        }

                        // SOUNDNESS (fp_liveness_ptr_deref_alias_negative): an
                        // intermediate store to memory through a data register —
                        // LineKind::Other with no register destination, e.g.
                        // `movq $0, (%rsi)` — may write `(*ptr)`, the memory the
                        // fold would re-read at K.  Folding the slot load into
                        // `(%ptr)` is valid only while `(%ptr)` still holds the
                        // value loaded at I and stored at J; any intervening
                        // memory write can invalidate it (p and q may alias).
                        // Bail so the slot read is kept.
                        if matches!(infos[k].kind, LineKind::Other { dest_reg: REG_NONE }) {
                            break;
                        }

                        // Check if ptr register is modified (appears as destination).
                        let ptr_with_pct = format!("%{}", ptr_reg);
                        if t.ends_with(&format!(", {}", ptr_with_pct)) {
                            ptr_modified = true;
                        }

                        // Check if %rax is read before overwritten (safety for NOP'ing I).
                        if !rax_overwritten {
                            match infos[k].kind {
                                LineKind::LoadRbp { reg: 0, .. }
                                | LineKind::Other { dest_reg: 0 } => {
                                    rax_overwritten = true;
                                }
                                _ => {
                                    if t.contains("%rax") || t.contains("%eax") || t.contains("%al")
                                    {
                                        // %rax is read before being overwritten → unsafe.
                                        break;
                                    }
                                }
                            }
                        }

                        // Check for StoreRbp writing the same offset → our store is overwritten.
                        if let LineKind::StoreRbp { offset: o, .. } = infos[k].kind {
                            if o == offset {
                                break;
                            }
                        }

                        // Found an FP instruction using O(%rbp) as source operand?
                        if t.contains(&offset_str) && !ptr_modified {
                            // Verify it's a source (not dest). StoreRbp is already caught above.
                            // For movsd/mulsd/addsd/subsd/divsd: the memory operand is the source
                            // if it comes before the comma.
                            if (t.starts_with("movsd ")
                                || t.starts_with("mulsd ")
                                || t.starts_with("addsd ")
                                || t.starts_with("subsd ")
                                || t.starts_with("divsd "))
                                && t.contains(&offset_str)
                            {
                                // The slot must be dead after K on EVERY
                                // path (patE2.c: the loop top re-reads it
                                // through the back edge) — CFG-aware oracle.
                                let oracle =
                                    lv.get_or_insert_with(|| FpLiveness::new(store, infos));
                                let base_fam = if base == "rsp" { 4 } else { 5 };
                                if all_editable(infos, &[i, j, k])
                                    && !infos[k].volatile_access
                                    && oracle.slot_dead_after(k, base_fam, offset, 8)
                                {
                                    let new_text =
                                        format!("    {}", t.replace(&offset_str, &ptr_mem));
                                    mark_nop(&mut infos[i]);
                                    mark_nop(&mut infos[j]);
                                    replace_line(store, &mut infos[k], k, new_text);
                                    oracle.refresh_at(store, infos, k);
                                    changed = true;
                                    found = true;
                                }
                                break;
                            }
                            break; // Unknown instruction using the offset → bail.
                        }

                        k += 1;
                        count += 1;
                    }

                    if found {
                        i = k + 1;
                        continue;
                    }
                }
            }
        }

        i += 1;
    }
    changed
}

// ── FP spill elimination around load (Pattern I) ─────────────────────────────
//
// Matches:
//   movsd %xmm0, O(%rbp)       [I] spill product to stack
//   ... (gap: address calc, no xmm usage) ...
//   movsd (%ptr), %xmm0        [K] load C (overwrites xmm0)
//   addsd O(%rbp), %xmm0       [L] C += spilled product
//
// Rewrites to:
//   (NOP)                       [I] eliminated
//   ... (gap) ...
//   movsd (%ptr), %xmm1        [K] load C into xmm1
//   addsd %xmm1, %xmm0         [L] product + C (register-only)
//
// This avoids the stack spill+reload by keeping the product in xmm0 and
// routing the C load through xmm1 instead.
//
pub(super) fn eliminate_fp_spill_around_load(
    store: &mut LineStore,
    infos: &mut [LineInfo],
) -> bool {
    let len = store.len();
    let mut changed = false;
    let mut lv: Option<FpLiveness> = None;
    let mut i = 0;

    while i < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }
        let line_i = infos[i].trimmed(store.get(i));

        // Match I: "movsd %xmm0, <offset>(%rbp)"
        if line_i.starts_with("movsd %xmm0, ")
            && (line_i.ends_with("(%rbp)") || line_i.ends_with("(%rsp)"))
        {
            let mem_operand = &line_i[13..]; // after "movsd %xmm0, " (13 chars)
            // Extract numeric offset from e.g. "-48(%rbp)"
            let paren_pos = mem_operand.find('(');
            if let Some(pp) = paren_pos {
                let offset_num: Result<i64, _> = mem_operand[..pp].parse();
                if let Ok(offset) = offset_num {
                    // Scan forward for K (load into xmm0) then L (addsd from same slot).
                    let mut k_pos = 0usize;
                    let mut l_pos = 0usize;
                    let mut xmm1_clear = true;
                    let mut j = i + 1;
                    let mut count = 0;

                    while j < len && count < 16 {
                        if infos[j].is_nop() {
                            j += 1;
                            continue;
                        }
                        let t = infos[j].trimmed(store.get(j));
                        if infos[j].is_barrier() || infos[j].pinned {
                            break;
                        }
                        if t.contains("%xmm1") {
                            xmm1_clear = false;
                            break;
                        }
                        // Any OTHER access to the spill slot inside the gap
                        // (a reader such as `mulsd O(%rbp)`, or a
                        // redefinition such as `movq %rax, O(%rbp)`) means
                        // the store is not a pure spill of the value L
                        // reloads: abort.  t2.c: `mulsd -112(%rbp)` read the
                        // slot and `movq %rax, -112(%rbp)` redefined it
                        // between I and L; the old scan saw neither.
                        if j != k_pos && t.contains(mem_operand) {
                            let expected_l = format!("addsd {}, %xmm0", mem_operand);
                            if t != expected_l {
                                xmm1_clear = false;
                                break;
                            }
                        }

                        // Find K: "movsd <something>, %xmm0" (load overwriting xmm0)
                        if k_pos == 0 && t.starts_with("movsd ") && t.ends_with(", %xmm0") {
                            k_pos = j;
                        }

                        // Find L: "addsd <offset>(%rbp), %xmm0" (reload from spill slot)
                        if k_pos > 0 {
                            let expected_l = format!("addsd {}, %xmm0", mem_operand);
                            if t == expected_l {
                                l_pos = j;
                                break;
                            }
                        }

                        j += 1;
                        count += 1;
                    }

                    if k_pos > 0 && l_pos > 0 && xmm1_clear {
                        // The spill slot must be dead after L and %xmm1 must
                        // be dead after L, on every path (CFG-aware oracle:
                        // the old one-line lookahead for %xmm1 and the
                        // forward text scan for the slot were both blind to
                        // loop back-edges and to calls).
                        let oracle = lv.get_or_insert_with(|| FpLiveness::new(store, infos));
                        let base = if mem_operand.ends_with("(%rsp)") {
                            4
                        } else {
                            5
                        };
                        if oracle.slot_dead_after(l_pos, base, offset as i32, 8) {
                            let xmm1_dead_after = oracle.deleted_write_regions_dead_after(
                                store,
                                infos,
                                l_pos,
                                1,
                                &[k_pos, l_pos],
                            );

                            if xmm1_dead_after {
                                // Two rewrites, chosen by what I..L outside
                                // K itself does with %xmm0:
                                //
                                //  * no other instruction names %xmm0 → ROLE SWAP:
                                //    K loads into %xmm1 instead, %xmm0 keeps
                                //    V, L becomes `addsd %xmm1, %xmm0`
                                //    (V + X; addition commutes).  Zero
                                //    extra instructions.
                                //  * gap computes on %xmm0 (f3: `roundsd`
                                //    between K and L) → RELAY: I becomes
                                //    `movapd %xmm0, %xmm1` (V parked in
                                //    %xmm1), K and the gap stay as they
                                //    are, L adds %xmm1.  The old pass
                                //    applied the role swap here too and
                                //    computed on V instead of X.
                                // Role swap keeps V in %xmm0 from I through
                                // L, so a clobber BEFORE K is just as fatal
                                // as one after it (stdarg-4.c: pxor/cvtsi2sd
                                // overwrite the pending va_arg double).
                                // Inspect the whole I..L interval except K
                                // itself; any such use selects the relay,
                                // which preserves V in %xmm1 instead.
                                let gap_uses_xmm0 = (i + 1..l_pos).any(|g| {
                                    g != k_pos
                                        && !infos[g].is_nop()
                                        && infos[g].trimmed(store.get(g)).contains("%xmm0")
                                });
                                if gap_uses_xmm0 {
                                    let new_i = "    movapd %xmm0, %xmm1".to_string();
                                    replace_line(store, &mut infos[i], i, new_i);
                                } else {
                                    // NOP I (the spill store).
                                    mark_nop(&mut infos[i]);
                                    // Change K: "movsd ..., %xmm0" → "movsd ..., %xmm1"
                                    let line_k = infos[k_pos].trimmed(store.get(k_pos));
                                    let new_k =
                                        format!("    {}", line_k.replace(", %xmm0", ", %xmm1"));
                                    replace_line(store, &mut infos[k_pos], k_pos, new_k);
                                }
                                // Change L: "addsd O(%rbp), %xmm0" → "addsd %xmm1, %xmm0"
                                let new_l = "    addsd %xmm1, %xmm0".to_string();
                                replace_line(store, &mut infos[l_pos], l_pos, new_l);
                                // I, K and L are the whole edit (I < K < L).
                                oracle.refresh_span(store, infos, i, l_pos);
                                changed = true;
                                i = l_pos + 1;
                                continue;
                            }
                        }
                    }
                }
            }
        }

        i += 1;
    }
    changed
}

// ── Loop-invariant FP stack promotion ────────────────────────────────────────
//
// Promotes a loop-invariant `movsd -O(%rbp), %xmm0` to a register:
//   Preheader: movq %rax, -O(%rbp) → movq %rax, %xmm2
//   Loop body: movsd -O(%rbp), %xmm0 → movapd %xmm2, %xmm0
//
// Conditions:
//   - The inner loop has a back-edge jmp to a label above
//   - -O(%rbp) is not written inside the loop body
//   - xmm2 is not used inside the loop body
//   - The preheader (block before loop header) stores to -O(%rbp)
//
// This pass only rewrites the preheader store and body load, never labels.
// Retain the first occurrence, just like the old prefix scan (even for
// malformed duplicate labels); a forward target is not a loop back-edge.
struct FpLoopHeaders(crate::common::fx_hash::FxHashMap<String, usize>);

#[cfg(test)]
thread_local! {
    static FP_LOOP_HEADER_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl FpLoopHeaders {
    fn build(store: &LineStore, infos: &[LineInfo]) -> Self {
        #[cfg(test)]
        FP_LOOP_HEADER_BUILDS.with(|count| count.set(count.get() + 1));
        let mut labels = crate::common::fx_hash::FxHashMap::default();
        for (i, info) in infos.iter().enumerate() {
            if info.kind == LineKind::Label {
                if let Some(name) = info.trimmed(store.get(i)).strip_suffix(':') {
                    labels.entry(name.to_owned()).or_insert(i);
                }
            }
        }
        Self(labels)
    }

    fn backward_target(&self, target: &str, jump: usize) -> Option<usize> {
        self.0.get(target).copied().filter(|&label| label < jump)
    }
}

pub(super) fn promote_loop_invariant_fp_load(
    store: &mut LineStore,
    infos: &mut [LineInfo],
) -> bool {
    let len = store.len();
    let mut changed = false;
    let mut lv: Option<FpLiveness> = None;
    let mut headers: Option<FpLoopHeaders> = None;

    // Find loop back-edges: jmp to a label that appears before the jmp.
    let mut i = 0;
    while i < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }
        if infos[i].kind != LineKind::Jmp {
            i += 1;
            continue;
        }
        let jmp_text = infos[i].trimmed(store.get(i));
        if !jmp_text.starts_with("jmp ") {
            i += 1;
            continue;
        }
        let target = &jmp_text[4..];
        let header_pos = headers
            .get_or_insert_with(|| FpLoopHeaders::build(store, infos))
            .backward_target(target, i);
        let header = match header_pos {
            Some(h) => h,
            None => {
                i += 1;
                continue;
            }
        };

        // Loop body is [header..=i]. Find movsd -O(%rbp), %xmm0 in body.
        let mut body_start = header;
        // Skip past header's condition check to the body label.
        for pos in header + 1..i {
            if infos[pos].kind == LineKind::Label {
                body_start = pos;
                break;
            }
        }

        // Scan body for "movsd -O(%rbp), %xmm0" candidates.
        for pos in body_start + 1..i {
            if infos[pos].is_nop() {
                continue;
            }
            let t = infos[pos].trimmed(store.get(pos));
            if !t.starts_with("movsd ") || !t.ends_with(", %xmm0") {
                continue;
            }
            // Check it's a stack load: "movsd -N(%rbp), %xmm0" or "movsd N(%rsp), %xmm0"
            let src = &t[6..t.len() - 7]; // between "movsd " and ", %xmm0"
            if !src.ends_with("(%rbp)") && !src.ends_with("(%rsp)") {
                continue;
            }
            let offset_str = src.to_string();

            // The slot must be STABLE over the whole loop: the promoted
            // `%xmm2` holds the pre-loop value, so any in-loop write (GPR,
            // XMM, RMW, atomic, ...) to an overlapping byte breaks it. The
            // old scan recognised only `movsd` stores (same hole class as
            // gpr_hoist's torture execute/20030613-1.c miscompile); the
            // shared engine covers every writer family plus base motion.
            // (The FpLiveness `slot_dead_after` backstop below guards the
            // READERS of the redirected slot, not its writers: a pure write
            // kills slot liveness and is invisible to it.)
            let numeric_offset_end = offset_str.find('(').unwrap_or(offset_str.len());
            let numeric_offset: i32 = offset_str[..numeric_offset_end].parse().unwrap_or(0);
            let slot_base: RegId = if src.ends_with("(%rsp)") {
                REG_RSP
            } else {
                REG_RBP
            };
            // The preheader store below only matches `StoreRbp` (an rbp
            // base): an rsp-relative load must not pair with an
            // rbp-relative store that merely shares the numeric offset —
            // the promoted %xmm2 would carry the wrong slot's value.
            if slot_base != REG_RBP {
                continue;
            }
            let slot = parse_frame_slot(src, 8);
            if !frame_slot_stable_in_range(store, infos, header, i, slot_base, slot) {
                continue;
            }

            // %xmm2 must be free across the whole loop: not mentioned in
            // [header..=i] AND not clobbered there.  Every XMM register is
            // caller-saved, so a `call` in the loop body destroys the
            // promoted copy on every iteration (hoistH.c: `sin(t)` inside
            // the loop → the loop read a dead %xmm2).  Inline asm is
            // opaque for the same reason.
            let mut xmm2_used = false;
            for chk in header..=i {
                if infos[chk].is_nop() {
                    continue;
                }
                if matches!(infos[chk].kind, LineKind::Call | LineKind::InlineAsm) {
                    xmm2_used = true;
                    break;
                }
                let ct = infos[chk].trimmed(store.get(chk));
                // All three widths alias the same register: a %ymm2/%zmm2
                // mention reads or clobbers the promoted %xmm2 too.  (Today
                // this is defense in depth: any VEX line in range already
                // vetoes via the stability engine's `Other { REG_NONE }`
                // rule (vector dests are unrepresentable there), and the
                // width-aware FpLiveness oracle independently refuses READS
                // of %ymm2.  These arms become load-bearing if the
                // classifier ever learns vector dest_regs — then a pure
                // in-loop WRITE of %ymm2 would pass the oracle (a write
                // kills liveness) and corrupt iteration 2+.)
                if ct.contains("%xmm2") || ct.contains("%ymm2") || ct.contains("%zmm2") {
                    xmm2_used = true;
                    break;
                }
            }
            if xmm2_used {
                continue;
            }

            // Find preheader store: "movq %rax, -O(%rbp)" before the header.
            // Scan backward, crossing labels but stopping at function boundaries (.size).
            let mut preheader_store = None;
            let mut ph = if header > 0 { header - 1 } else { 0 };
            let mut ph_count = 0;
            while ph_count < 60 {
                if infos[ph].is_nop() {
                    if ph == 0 {
                        break;
                    }
                    ph -= 1;
                    continue;
                }
                // Stop at function boundaries, not labels
                if infos[ph].kind == LineKind::Directive {
                    let dt = infos[ph].trimmed(store.get(ph));
                    if dt.starts_with(".size ")
                        || dt.starts_with(".globl ")
                        || dt.starts_with(".type ")
                        // The preheader store has to still describe the loop
                        // entry: a data directive in between can rewrite %rax
                        // or the stack slot itself.
                        || super::helpers::directive_emits_data(dt)
                    {
                        break;
                    }
                }
                // Labels are OK to cross — we're looking for ANY store to this offset
                // that dominates the loop header.
                if let LineKind::StoreRbp {
                    reg: 0,
                    offset: o,
                    size: MoveSize::Q,
                } = infos[ph].kind
                {
                    if o == numeric_offset {
                        preheader_store = Some(ph);
                        break;
                    }
                }
                if ph == 0 {
                    break;
                }
                ph -= 1;
                ph_count += 1;
            }

            if let Some(ph_pos) = preheader_store {
                // Both writes are replaced as one transaction. A partial GP
                // store does not define all eight bytes read by MOVSD; the
                // MoveSize::Q match above is essential, not a profitability gate.
                if infos[ph_pos].pinned || infos[pos].pinned {
                    continue;
                }
                // Soundness (CFG-aware oracle; the old pass rewrote
                // unconditionally and miscompiled fp_param_wide / hoistH):
                //
                //  1. The preheader store must DOMINATE every execution of
                //     the body load and nothing may enter the loop behind
                //     its back: the store falls through into the header
                //     (only nops/directives between them) and every branch
                //     to any label of [header..=i] originates inside
                //     [header..=i].  (`continue` branches to the header are
                //     inside; a `goto` into the loop is not.)
                //  2. %xmm2 must be dead after the preheader store in the
                //     ORIGINAL program (it is about to be overwritten
                //     there) — a later reader outside the loop would see
                //     the hoisted value instead.
                //  3. After redirecting the body load to %xmm2 the slot must
                //     be dead after the preheader store: no other reader
                //     (a second load in the loop, a read after the loop,
                //     a read on another path) may remain.  Checked on the
                //     tentatively rewritten text; reverted when it fails.
                let mut nxt = ph_pos + 1;
                // A data directive between the store and the header can rewrite
                // %xmm2 or the slot, so it ends the run instead of being
                // stepped over (`steps_over_line`).
                while nxt < header
                    && (infos[nxt].kind == LineKind::Empty
                        || super::helpers::steps_over_line(
                            &infos[nxt],
                            infos[nxt].trimmed(store.get(nxt)),
                        ))
                {
                    nxt += 1;
                }
                if nxt != header || !loop_is_single_entry(store, infos, header, i) {
                    continue;
                }
                let oracle = lv.get_or_insert_with(|| FpLiveness::new(store, infos));
                if !oracle.deleted_write_regions_dead_after(store, infos, ph_pos, 2, &[ph_pos, pos])
                {
                    continue;
                }
                let ph_text = infos[ph_pos].trimmed(store.get(ph_pos));
                let base = if ph_text.contains("(%rsp)") { 4 } else { 5 };
                let old_body = store.get(pos).to_string();
                // Replace body load: "movsd -O(%rbp), %xmm0" → "movapd %xmm2, %xmm0"
                replace_line(
                    store,
                    &mut infos[pos],
                    pos,
                    "    movapd %xmm2, %xmm0".to_string(),
                );
                oracle.refresh_at(store, infos, pos);
                if !oracle.slot_dead_after(ph_pos, base, numeric_offset, 8) {
                    replace_line(store, &mut infos[pos], pos, old_body);
                    oracle.refresh_at(store, infos, pos);
                    continue;
                }
                // Replace preheader store: "movq %rax, -O(%rbp)" → "movq %rax, %xmm2"
                replace_line(
                    store,
                    &mut infos[ph_pos],
                    ph_pos,
                    "    movq %rax, %xmm2".to_string(),
                );
                oracle.refresh_at(store, infos, ph_pos);
                changed = true;
                break; // Only promote one per loop for now.
            }
        }

        i += 1;
    }
    changed
}

// ── Copy + operation fusion ──────────────────────────────────────────────────
//
// Fuses a register copy with the following operation that reads and writes
// the destination, when the copy is the sole producer:
//
//   movq %A, %B  +  leaq disp(%B), %B   →  leaq disp(%A), %B    (copy+lea)
//   movq %A, %B  +  addq $imm, %B        →  leaq imm(%A), %B     (copy+add)
//   movq %A, %B  +  shlq $N, %B          →  leaq (,%A,2^N), %B   (copy+shl, N=1..3)
//
// The addq→leaq rewrite drops flags. We verify the next non-NOP instruction
// sets its own flags (doesn't consume ours) before applying.
//
pub(super) fn fuse_copy_and_operation(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let mut changed = false;
    let mut i = 0;

    while i < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }

        // Match: "movq %<src>, %<dst>" where src != dst, both are GP regs.
        if let LineKind::Other { dest_reg } = infos[i].kind {
            if dest_reg > 15 {
                i += 1;
                continue;
            }
            let line_i = infos[i].trimmed(store.get(i));
            // `movq` also transfers raw bits between XMM and GP registers.
            // Textually accepting every `%...` operand here used to turn
            //
            //     movq %xmm6, %r11; addq $1, %r11
            //
            // into the unencodable `leaq 1(%xmm6), %r11`.  Use the shared
            // physical-GP parser instead of inferring the source class from
            // the destination's LineKind.
            if parse_reg_to_reg_movq(&infos[i], line_i).is_none() {
                i += 1;
                continue;
            }

            // Parse the now-proven GP-to-GP "movq %<src>, %<dst>".
            if let Some(comma) = line_i.find(", %") {
                let src_reg = &line_i[6..comma]; // after "movq %"
                let dst_reg_str = &line_i[comma + 3..]; // after ", %"
                // A segment override source (e.g. `movq %fs:0, %rax` from TLS
                // initial-exec) must NOT be folded into a following lea:
                // `lea disp(%fs:0), %rax` would compute disp WITHOUT adding the
                // segment base (LEA ignores segment overrides by design), so
                // the TLS address would be wrong. `movq %fs:0, %rax` + `leaq
                // tpoff(%rax), %rax` must stay two instructions.
                if src_reg == dst_reg_str || src_reg.contains('(') || src_reg.contains(':') {
                    i += 1;
                    continue;
                }

                let mut j = i + 1;
                while j < len && j < i + 4 && infos[j].is_nop() {
                    j += 1;
                }
                if j >= len {
                    i += 1;
                    continue;
                }
                let line_j = infos[j].trimmed(store.get(j));

                // Sub-pattern: leaq disp(%<dst>), %<dst> → leaq disp(%<src>), %<dst>
                let lea_prefix = format!("leaq ");
                if line_j.starts_with(&lea_prefix)
                    && line_j.ends_with(&format!("), %{}", dst_reg_str))
                    && line_j.contains(&format!("(%{})", dst_reg_str))
                    && all_editable(infos, &[i, j])
                {
                    let new_text = format!(
                        "    {}",
                        line_j.replace(&format!("(%{})", dst_reg_str), &format!("(%{})", src_reg),)
                    );
                    mark_nop(&mut infos[i]);
                    replace_line(store, &mut infos[j], j, new_text);
                    changed = true;
                    i = j + 1;
                    continue;
                }

                // Sub-pattern: addq $imm, %<dst> → leaq imm(%<src>), %<dst>
                // Only if the add's flags are dead.  The one-instruction
                // peek this used to be let an intervening flag-NEUTRAL line
                // (`mov`, `andn`, `lea`, ...) hide a later `jcc` that still
                // reads the add's flags — the central `flags_dead_after`
                // scan walks to the next real reader or writer.
                //
                // The imm32 → disp32 width discipline: an addq's imm32 is
                // SIGN-EXTENDED (64-bit add), and so is a LEA disp32, so a
                // constant that encoded as `addq $imm` also folds as a
                // displacement — but ONLY while it stays inside the signed
                // i32 range both encodings share. Nothing wider can appear
                // here (the backend stages 64-bit immediates through
                // movabs), yet a stray wide immediate must not become a
                // silently-truncating displacement: refuse it.
                let add_suffix = format!(", %{}", dst_reg_str);
                if line_j.starts_with("addq $") && line_j.ends_with(&add_suffix) {
                    let imm_str = &line_j[6..line_j.len() - add_suffix.len()]; // between "addq $" and ", %dst"
                    let (mag, is_neg) = match imm_str.strip_prefix('-') {
                        Some(rest) => (rest, true),
                        None => (imm_str, false),
                    };
                    let in_i32 = mag
                        .parse::<i128>()
                        .map(|v| if is_neg { -v } else { v })
                        .is_ok_and(|v| v >= i32::MIN as i128 && v <= i32::MAX as i128);
                    if in_i32
                        && all_editable(infos, &[i, j])
                        && flags_dead_after(store, infos, j + 1)
                    {
                        let new_text =
                            format!("    leaq {}(%{}), %{}", imm_str, src_reg, dst_reg_str);
                        mark_nop(&mut infos[i]);
                        replace_line(store, &mut infos[j], j, new_text);
                        changed = true;
                        i = j + 1;
                        continue;
                    }
                }
            }
        }

        i += 1;
    }
    changed
}

#[cfg(test)]
mod fuse_copy_and_operation_operand_class_tests {
    use super::*;

    fn run(asm: &str) -> String {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        fuse_copy_and_operation(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i))
            .collect()
    }

    #[test]
    fn xmm_to_gp_bit_copy_never_becomes_an_xmm_address() {
        let out = run("    movq %xmm6, %r11\n    addq $1, %r11\n    retq\n");
        assert!(out.contains("movq %xmm6, %r11"), "{out}");
        assert!(out.contains("addq $1, %r11"), "{out}");
        assert!(!out.contains("(%xmm6)"), "{out}");
    }

    #[test]
    fn gp_copy_still_folds_when_the_add_flags_are_dead() {
        let out = run("    movq %r10, %r11\n    addq $1, %r11\n    testq %rax, %rax\n    retq\n");
        assert!(!out.contains("movq %r10, %r11"), "{out}");
        assert!(out.contains("leaq 1(%r10), %r11"), "{out}");
    }
}

/// Returns true if %rax is live (potentially read) at instruction index `at`.
/// Conservative: treats "movq %<non-rax>, %rax" as a pure write (not live).
/// returns true iff eliding the value currently in %rax is SOUND from
/// instruction `at` onward: nothing reads %rax before it is written, and no
/// control-flow boundary (jump/call/ret) is crossed before a write. Reads of
/// the 32-bit sub-register (%eax) also count (a later `movl %eax, ...` would
/// observe the low 32 bits the codegen may still rely on via the accumulator
/// register cache). The old check looked only ONE instruction ahead, so an
/// intervening instruction that does not touch %rax (e.g. `movabsq $imm, %rcx`)
/// hid a LATER %rax read (e.g. `cmpq %rcx, %rax`) — the fuse then elided a
/// %rax the accumulator cache still promised (v5 miscompile class, exposed by
/// _mm_cvtsi128_si64 chains).
fn rax_elidable_after(store: &LineStore, infos: &[LineInfo], mut at: usize, len: usize) -> bool {
    while at < len {
        if infos[at].is_nop() {
            at += 1;
            continue;
        }
        let t = infos[at].trimmed(store.get(at));
        // Control-flow / calls: conservative — a branch may skip any write, so
        // the value could be observed on another path. Never fuse across them.
        if t.contains("call") || t.starts_with("j") || t.starts_with("ret") || t.contains("jmp") {
            return false;
        }
        // A definitive write of %rax/%eax makes earlier values dead.
        let is_write = (t.ends_with(", %rax") || t.ends_with(", %eax"))
            && !t.starts_with("cmp")
            && !t.starts_with("test")
            && !t.starts_with("and")
            && !t.starts_with("or")
            && !t.starts_with("xor")
            && !t.starts_with("sub")
            && !t.starts_with("add")
            && !t.starts_with("imul")
            && !t.starts_with("bt")
            && !t.starts_with("shl")
            && !t.starts_with("shr")
            && !t.starts_with("clc")
            && !t.starts_with("stc")
            && !t.starts_with("cmov");
        // `xorl %eax, %eax` / `xorq %rax, %rax` are writes too.
        // SOUNDNESS (S47, the PR #602 CI RED): the old predicate was
        // `starts_with("xor") && contains("%eax"/"%rax")` — it matched ANY
        // xor MENTIONING the accumulator, including pure READS such as
        // `xorl %eax, %r9d` (the MachInst acc-resident substitution's
        // consumption of a parked value) and RMW forms like
        // `xorl 28(%rsp), %eax`. Treating a read as a kill made
        // rax_elidable_after return true at the first READER, the
        // accumulator-ALU fold then destroyed the %eax copy
        // (`andl mem,%eax` → `andl mem,%r9d` + a deleted staging mov),
        // and sha256_transform's CH read the clobbered %eax — the
        // known-answer self-check failed (legacy phi-order arm; the
        // differential gates caught it as the S46 CI RED). Only the exact
        // self-zeroing idioms retire the old value; every other mention
        // falls through to the READ check below.
        let xor_self = t == "xorl %eax, %eax" || t == "xorq %rax, %rax";
        if is_write || xor_self {
            return true;
        }
        // Any other mention of %rax/%eax is a READ.
        if t.contains("%rax") || t.contains("%eax") {
            return false;
        }
        at += 1;
    }
    true // reached block end with no read before a write
}

// ── rcx address-register copy elimination (Pattern G) ────────────────────────
//
// LCCC's codegen always copies the pointer into %rcx before a memory op:
//   movq %<ptr>, %rcx
//   movq (%rcx), %rax   OR   movsd (%rcx), %xmmN
//
// When %rcx is dead after the dereference we can fold to:
//   movq (%<ptr>), %rax   OR   movsd (%<ptr>), %xmmN
//
pub(super) fn eliminate_rcx_address_copy(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let mut changed = false;
    let mut i = 0;

    while i < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }

        // Match: "movq %<gpr>, %rcx" (any GPR → rcx, rcx = family 1)
        if let LineKind::Other { dest_reg: 1 } = infos[i].kind {
            let line_i = infos[i].trimmed(store.get(i));
            if line_i.starts_with("movq %") && line_i.ends_with(", %rcx") {
                let src_reg = &line_i[6..line_i.len() - 6]; // between "movq %" and ", %rcx"
                // src_reg must not be "rcx" itself (no-op move) and must be a plain GPR
                if src_reg != "rcx" && !src_reg.contains('(') && !src_reg.contains('$') {
                    let mut j = i + 1;
                    while j < len && j < i + 4 && infos[j].is_nop() {
                        j += 1;
                    }
                    if j < len {
                        let line_j = infos[j].trimmed(store.get(j));

                        // All three sub-patterns fold a `mov`-family use of
                        // (%rcx), and each used to rebuild the same successor
                        // index and re-run the same liveness walk — up to
                        // three scans of one region per candidate.  That walk
                        // is the dominant cost of this pass: every line it
                        // visits can pay a full-width-write test, an implicit
                        // operand classification and a read-modify-write test.
                        // The guard below is exactly the union of the
                        // three sub-pattern guards (both `movq (%rcx), %rax`
                        // and `movsd (%rcx), %xmmN` start with "mov"), so the
                        // answer is computed at most once per candidate and
                        // never for a line no fold could use.
                        let rcx_dead_after_deref = if all_editable(infos, &[i, j])
                            && !infos[j].volatile_access
                            && line_j.starts_with("mov")
                        {
                            let mut k = j + 1;
                            while k < len && infos[k].is_nop() {
                                k += 1;
                            }
                            !rcx_is_live_at(store, infos, k, len)
                        } else {
                            false
                        };

                        // Sub-pattern G1: movq (%rcx), %rax → movq (%<src>), %rax
                        if rcx_dead_after_deref && line_j == "movq (%rcx), %rax" {
                            let new = format!("    movq (%{}), %rax", src_reg);
                            mark_nop(&mut infos[i]);
                            replace_line(store, &mut infos[j], j, new);
                            changed = true;
                            i = j + 1;
                            continue;
                        }

                        // Sub-pattern G2: movsd (%rcx), %xmmN → movsd (%<src>), %xmmN
                        if rcx_dead_after_deref && line_j.starts_with("movsd (%rcx), %xmm") {
                            let xmm_dest = &line_j[14..]; // after "movsd (%rcx), " → "%xmmN"
                            let new = format!("    movsd (%{}), {}", src_reg, xmm_dest);
                            mark_nop(&mut infos[i]);
                            replace_line(store, &mut infos[j], j, new);
                            changed = true;
                            i = j + 1;
                            continue;
                        }

                        // Sub-pattern G3: a pointer copy feeding a store:
                        //   movq %<ptr>, %rcx
                        //   movq %<value>, (%rcx)
                        // becomes:
                        //   movq %<value>, (%<ptr>)
                        //
                        // This is the common scalar-store form emitted by
                        // accumulator codegen. The address copy is removable
                        // only when the store's destination is exactly
                        // (%rcx), the value does not read %rcx, and no later
                        // instruction reads %rcx. A displacement operand is
                        // deliberately excluded: replacing only the base
                        // register there would need a different parser and
                        // could change the effective address.
                        if rcx_dead_after_deref {
                            let Some((source, destination)) = line_j.rsplit_once(',') else {
                                i += 1;
                                continue;
                            };
                            if destination.trim_ascii() == "(%rcx)" && !source.contains("%rcx") {
                                let replacement =
                                    line_j.replacen("(%rcx)", &format!("(%{})", src_reg), 1);
                                if replacement != line_j && !replacement.contains("%rcx") {
                                    mark_nop(&mut infos[i]);
                                    replace_line(
                                        store,
                                        &mut infos[j],
                                        j,
                                        format!("    {}", replacement),
                                    );
                                    changed = true;
                                    i = j + 1;
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
        }

        i += 1;
    }
    changed
}

/// The `%rcx` family, and its bitmask (see `register_family_at`: family 1).
///
/// Named because the kill test below hands the family to four family-generic
/// predicates.  A bare `1` in each of those call positions reads as an
/// instruction count, an operand index or a shift amount until you already
/// know which family the fold is about — and the day a second family gets the
/// same treatment, the literals are what has to change.
const RCX_FAMILY: RegId = 1;
const RCX_FAMILY_MASK: u16 = 1 << RCX_FAMILY;

fn rcx_is_live_at(store: &LineStore, infos: &[LineInfo], at: usize, len: usize) -> bool {
    // This is a liveness query for the value copied into %rcx, not merely a
    // query about the first instruction after the dereference.  The old
    // one-line lookahead was unsound when another peephole pass folded a later
    // reload into `movq %rcx, %rax`: the address-copy pass removed the defining
    // `movq %src, %rcx`, but left that later use reading the incoming (and
    // unrelated) %rcx value.  That interaction corrupted stack-constructed
    // structs in the kernel scheduler.
    //
    // Scan the remainder of the straight-line region.  A branch/label is a
    // conservative barrier because another predecessor may observe the old
    // value; a `ret` is the opposite — it ends the region, so the value is
    // dead.  A plain write to %rcx kills the old value; every other mention is
    // a use (including %ecx/%cx/%cl, as represented by reg_refs).
    //
    // The walk is ordered cheapest-and-most-selective first.  The nop flag, the
    // barrier kind and the pre-scanned `reg_refs` bitmask are all cached in
    // `LineInfo`, so most lines are rejected without reading any text; and of
    // the lines that do mention the family, the common case is a USE, which the
    // single-pass source-operand scan settles before the full-width-write,
    // implicit-operand and read-modify-write tests are paid for at all.
    let mut i = at;
    while i < len {
        let info = &infos[i];
        if info.is_nop() {
            i += 1;
            continue;
        }
        // A `ret` ENDS the region: no later line executes on this path, so the
        // copied value is dead here even though the walk has not reached the
        // end of the text.  A path that does reach the following code entered
        // it through a branch, and such a path cannot have executed the copy
        // being folded away — reaching post-`ret` code from the copy would
        // require a label or a jump between them, and both are the
        // conservative barrier below.  This is the same reasoning
        // `dead_code.rs`'s dead-move scan already applies to this family ("a
        // return cannot observe non-result caller-saved registers"), and
        // `LineInfo::is_barrier` classifies `Ret` as a block terminator.
        //
        // Checked before the `reg_refs` filter: a bare `ret` names no register
        // at all, so the family bitmask would otherwise walk straight past it.
        if info.kind == LineKind::Ret {
            return false;
        }
        if matches!(
            info.kind,
            LineKind::Label
                | LineKind::Jmp
                | LineKind::JmpIndirect
                | LineKind::CondJmp
                | LineKind::Call
        ) {
            return true;
        }
        if info.reg_refs & RCX_FAMILY_MASK == 0 {
            i += 1;
            continue;
        }

        // A kill must be an EXACT full-width, unconditional redefinition of
        // the family.  Four predicates answer that, and they are NOT equally
        // exact — saying so matters, because a reader who believes all four
        // are exact will lean on the conjunction further than it reaches:
        //   * `writes_family_full`: the WIDTH half is exact spelling (the
        //     destination token must equal `%rcx` or `%ecx`, so `movw %ax, %cx`
        //     and `sete %cl` are refused — they leave bits of the copied
        //     64-bit value observable).  The destination IDENTITY half is
        //     `parse_dest_reg_fast`, a mnemonic-PREFIX union (`div*`/`inc*`/
        //     `shr*`/... plus a last-top-level-comma scan) that over-claims
        //     writers.  It is only safe because the next veto is conservative
        //     in the opposite direction.
        //   * `is_read_modify_write`: a prefix heuristic whose DEFAULT IS TRUE
        //     — every mnemonic outside its write-only whitelist (`mov*`,
        //     `lea*`, `set*`, the dest-only BMI forms) counts as reading its
        //     destination.  That default is what stops `testq %rax, %rcx`,
        //     whose destination the prefix union happily reports as family 1,
        //     from scoring as a kill.  `cmovcc` is refused for the same reason
        //     it deserves: it keeps the old destination when the condition is
        //     false.
        //   * `implicit_read_refs`: an exact table of architectural implicit
        //     readers (`rep movsq`'s count, `cpuid`'s subleaf), which the
        //     textual scan cannot see.
        //   * the source-side mention veto: exact spelling through the shared
        //     `register_family_at` oracle, INCLUDING the high-byte aliases, so
        //     `movq 8(%rcx), %rcx` and `movzbl %ch, %ecx` are both refused —
        //     each reads the old value even though the destination is the
        //     full-width family.
        // The self-zeroing idioms are the one exception to the last two
        // vetoes: `xorl %ecx, %ecx` names the family on its source side and
        // classifies as read-modify-write, yet it writes a CONSTANT — the
        // result is independent of the old value, so the family is retired
        // (`self_zeroing_full_write`).
        // Every other family mention is a use.
        //
        // The source operand is split once, on the last comma.  Deriving it as
        // "everything but the last `dest_token.len()` bytes" instead — where
        // `dest_token` is the *trimmed* tail — silently shifts the boundary
        // whenever the line carries trailing whitespace or a stray `\r`,
        // because `LineStore::get` returns the raw slice: with four or more
        // trailing blanks the window reaches back into the destination itself
        // and a genuine kill is reported as a use.
        let t = info.trimmed(store.get(i));
        let source = match t.rsplit_once(',') {
            Some((source, _dest)) => source,
            None => "",
        };
        // Three shapes retire the copied value, cheapest test first:
        //
        //   * `popq %rcx` redefines the family from the stack and names no
        //     register source.  Only the family itself can reach this arm:
        //     `Pop { reg }` carries `reg_refs = 1 << reg`, so the bitmask
        //     filter above already skipped every other family, and
        //     `popfq`/`popfl` classify with REG_NONE and no register refs at
        //     all.  `is_read_modify_write` answers conservatively for every
        //     mnemonic it does not know — pop included — so the general
        //     conjunction below would veto a kill that `writes_family_full`
        //     proves.  That conservative default is load-bearing elsewhere
        //     (pop shifts %rsp, and the slot-offset passes must stop there),
        //     so it is bypassed here rather than changed globally.
        //   * the self-zeroing idioms (`xorl %ecx, %ecx`, `subl %ecx, %ecx`)
        //     write a CONSTANT: their source-side mention of the family and
        //     their read-modify-write classification are both true, and both
        //     irrelevant to a result that does not depend on the old value.
        //   * everything else: the exact conjunction, unchanged.
        let killed = matches!(info.kind, LineKind::Pop { reg: RCX_FAMILY })
            || self_zeroing_full_write(t, RCX_FAMILY)
            || (!mentions_rcx_family(source)
                && !is_read_modify_write(t)
                && writes_family_full(info, t, RCX_FAMILY)
                && implicit_read_refs(t.as_bytes()) & RCX_FAMILY_MASK == 0);
        if killed {
            return false;
        }
        return true;
    }
    false
}

/// True when `operand` mentions any register of the `%rcx` family — `%rcx`,
/// `%ecx`, `%cx`, `%cl` AND the high-byte alias `%ch`.
///
/// `%ch` is bits 8..15 of the same architectural register the copy defined, so
/// a line reading it reads the copied value: `movzbl %ch, %ecx` must veto the
/// kill even though its destination is an exact full-width spelling.  This used
/// to be a private four-spelling scan that disagreed with `scan_register_refs`
/// (which has always mapped `%ch` to family 1), with `compare_branch`'s
/// `%ah`-aliasing rule and with `relay_and_lea`'s `%dh` rule; it is now the
/// shared oracle, so the disagreement cannot come back.
fn mentions_rcx_family(operand: &str) -> bool {
    mentions_family(operand.as_bytes(), RCX_FAMILY)
}

#[cfg(test)]
mod mentions_rcx_family_tests {
    use super::mentions_rcx_family;

    #[test]
    fn matches_exactly_the_rcx_family_spellings() {
        for hit in [
            "%rcx",
            "%ecx",
            "%cx",
            "%cl",
            "movq %rcx",
            "-8(%rcx)",
            "%eax,%rcx",
            "(%ecx,%rdx,4)",
            "%cl,",
            "%%rcx",
            // The high-byte alias: bits 8..15 of the same register.  Asserting
            // this was a MISS is what let the address-copy kill test delete a
            // defining copy that a later `movzbl %ch, %ecx` still read.
            "%ch",
            "movzbl %ch",
            "%ch,%ecx",
        ] {
            assert!(mentions_rcx_family(hit), "{hit} mentions the %rcx family");
        }
        // Neighbours a coarser `%c` search would over-match, and look-alikes
        // that do not name the family at all.
        for miss in [
            "",
            "%rax",
            "%eax",
            "%ax",
            "%ah",
            "%al",
            "%rdx",
            "%rbx",
            "%rsi",
            "%rdi",
            "%r8",
            "%xmm1",
            "movq %rax, %rdx",
            "%rc",
            "%r",
            "%c",
            "rcx",
            "%rrcx",
        ] {
            assert!(!mentions_rcx_family(miss), "{miss} does not mention %rcx");
        }
    }
}

// ── Movq + extension/truncation fusion ───────────────────────────────────────
//
// Fuses `movq %REG, %rax` followed by a cast instruction into a single
// instruction. The two-instruction pattern arises from the accumulator-based
// codegen model: emit_load_operand loads a 64-bit value into %rax, then
// emit_cast_instrs emits an extension/truncation on %rax/%eax/%ax/%al.
//
// Fused patterns (all require REG != rax, no intervening non-NOP instructions):
//   movq %REG, %rax + movl %eax, %eax   -> movl %REGd, %eax    (truncate to u32)
//   movq %REG, %rax + movslq %eax, %rax -> movslq %REGd, %rax  (sign-extend i32->i64)
//   movq %REG, %rax + cltq              -> movslq %REGd, %rax   (sign-extend i32->i64)
//   movq %REG, %rax + movzbq %al, %rax  -> movzbl %REGb, %eax  (zero-extend u8->i64)
//   movq %REG, %rax + movzwq %ax, %rax  -> movzwl %REGw, %eax  (zero-extend u16->i64)
//   movq %REG, %rax + movsbq %al, %rax  -> movsbq %REGb, %rax  (sign-extend i8->i64)

pub(super) fn fuse_movq_ext_truncation(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let mut changed = false;
    let len = store.len();

    let mut i = 0;
    while i + 1 < len {
        // Look for ProducerMovqRegToRax
        if infos[i].ext_kind != ExtKind::ProducerMovqRegToRax {
            i += 1;
            continue;
        }

        // Find next non-NOP instruction (skip only NOPs, not stores)
        let mut j = i + 1;
        while j < len && infos[j].is_nop() {
            j += 1;
        }
        if j >= len {
            i += 1;
            continue;
        }

        // Check if next instruction is a fusable extension/truncation on %rax
        let next_ext = infos[j].ext_kind;
        let fusable = matches!(
            next_ext,
            ExtKind::MovlEaxEax
                | ExtKind::MovslqEaxRax
                | ExtKind::Cltq
                | ExtKind::MovzbqAlRax
                | ExtKind::MovzwqAxRax
                | ExtKind::MovsbqAlRax
        );
        if !fusable {
            i += 1;
            continue;
        }

        // Extract source register family from the movq instruction
        let movq_line = infos[i].trimmed(store.get(i));
        let src_family = if let Some(rest) = movq_line.strip_prefix("movq ") {
            if let Some((src, _dst)) = rest.split_once(',') {
                let src = src.trim_ascii();
                let fam = register_family_fast(src);
                // This fusion indexes the 16-entry GPR name table. XMM/MMX
                // register families are recognized by the parser but have no
                // 8/16/32-bit GPR aliases and must take the unfused path.
                if fam != REG_NONE && fam != 0 && fam <= REG_GP_MAX {
                    fam
                } else {
                    REG_NONE
                }
            } else {
                REG_NONE
            }
        } else {
            REG_NONE
        };

        if src_family == REG_NONE {
            i += 1;
            continue;
        }

        // Build the fused instruction based on the extension type
        let new_text = match next_ext {
            ExtKind::MovlEaxEax => {
                let src_32 = REG_NAMES[1][src_family as usize];
                format!("    movl {}, %eax", src_32)
            }
            ExtKind::MovslqEaxRax | ExtKind::Cltq => {
                let src_32 = REG_NAMES[1][src_family as usize];
                format!("    movslq {}, %rax", src_32)
            }
            ExtKind::MovzbqAlRax => {
                let src_8 = REG_NAMES[3][src_family as usize];
                format!("    movzbl {}, %eax", src_8)
            }
            ExtKind::MovzwqAxRax => {
                let src_16 = REG_NAMES[2][src_family as usize];
                format!("    movzwl {}, %eax", src_16)
            }
            ExtKind::MovsbqAlRax => {
                let src_8 = REG_NAMES[3][src_family as usize];
                format!("    movsbq {}, %rax", src_8)
            }
            _ => unreachable!("mov+ext fusion matched unexpected ExtKind"),
        };

        if !all_editable(infos, &[i, j]) || infos[i].volatile_access || infos[j].volatile_access {
            i += 1;
            continue;
        }
        replace_line(store, &mut infos[i], i, new_text);
        mark_nop(&mut infos[j]);
        changed = true;
        i = j + 1;
        continue;
    }
    changed
}

// ── Sign-extend + move fusion ────────────────────────────────────────────────
//
// Fuses a sign-extend to %rax followed by a move from %rax to another register,
// when %rax is not needed afterward (or only used for a 32-bit compare that can
// be redirected to the original source register).
//
// Pattern A (rax dead):
//   movslq %Xd, %rax       →  movslq %Xd, %Y
//   movq %rax, %Y
//
// Pattern B (rax used only in cmpl):
//   movslq %Xd, %rax       →  movslq %Xd, %Y
//   movq %rax, %Y              cmpl $imm, %Xd
//   cmpl $imm, %eax
//
// Also handles cltq (= movslq %eax, %rax) as the sign-extend source.

pub(super) fn fuse_signext_and_move(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let mut changed = false;
    let mut i = 0;

    while i < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }

        // Match: movslq %Xd, %rax (or cltq)
        let ti = infos[i].trimmed(store.get(i));
        let src_family = if ti.starts_with("movslq %") && ti.ends_with(", %rax") {
            let src_32 = &ti[7..ti.len() - 6]; // between "movslq " and ", %rax"
            if !src_32.starts_with('%') {
                i += 1;
                continue;
            }
            let fam = register_family_fast(src_32);
            if fam == REG_NONE || fam == 0 {
                i += 1;
                continue;
            }
            fam
        } else if ti == "cltq" {
            0u8 // cltq sign-extends %eax → %rax, src is rax family itself
        } else {
            i += 1;
            continue;
        };

        // For cltq, we can't retarget (src == dest == rax family), skip
        if src_family == 0 {
            i += 1;
            continue;
        }

        // Next non-NOP: must be movq %rax, %Y
        let j = next_non_nop(infos, i + 1, len);
        if j >= len || infos[j].is_barrier() {
            i += 1;
            continue;
        }

        let tj = infos[j].trimmed(store.get(j));
        if !tj.starts_with("movq %rax, %") {
            i += 1;
            continue;
        }
        let dest_reg = &tj[11..]; // after "movq %rax, " (includes %)
        let dest_family = register_family_fast(dest_reg);
        // `movq %rax, %xmm0` and `movq %rax, %mm0` are spelled like the
        // general-register copy and are none: the fused `movslq %r11d,
        // %xmm0` is no instruction (`_mm256_set1_epi64x((int)x)` without
        // AVX-512 stopped the assembler with "operand type mismatch").  A
        // sign extension writes a general register, so the copy's
        // destination must be one; `REG_NONE` is above the bound too.
        if dest_family > REG_GP_MAX || dest_family == 0 || dest_family == src_family {
            i += 1;
            continue;
        }

        // Check if %rax is dead after j, or only used in a redirectable cmpl.
        // Scan forward from j+1 until the next basic block boundary (barrier).
        // No line limit — large functions like SQLite's 10K-line VDBE interpreter
        // can have long stretches of non-barrier instructions.
        let src_32_name = REG_NAMES[1][src_family as usize];
        let mut rax_dead = false; // conservative default: assume alive
        let mut cmpl_lines: Vec<usize> = Vec::new();
        let mut n = j + 1;
        while n < len {
            if infos[n].is_nop() {
                n += 1;
                continue;
            }
            if infos[n].is_barrier() {
                // At ANY barrier, conservatively assume rax is alive.
                // Even jmp/call could have successors that read rax
                // (e.g., fall-through after conditional, or rax used
                // by a different predecessor to the jmp target).
                // Only explicit overwrite (LoadRbp/Other with dest=0)
                // proves rax is dead.
                break;
            }
            // Check if this instruction references rax
            if infos[n].reg_refs & 1 != 0 {
                // rax is referenced. Check if it's a PURE write (rax overwritten → dead).
                // Instructions that both read and write rax (like movl %eax, %eax
                // for zero-extension) are NOT pure writes — they depend on the
                // current rax value.
                match infos[n].kind {
                    LineKind::LoadRbp { reg: 0, .. } => {
                        rax_dead = true;
                        break;
                    }
                    LineKind::Other { dest_reg: 0 } => {
                        // Verify it's a pure write, not a read-modify-write.
                        let tn = infos[n].trimmed(store.get(n));
                        if !is_read_modify_write(tn) {
                            // Also check: source operand must not reference any
                            // rax-family register (eax, ax, al, rax).
                            let is_rax_in_src = if let Some(comma) = tn.rfind(',') {
                                let src = &tn[..comma];
                                src.contains("%rax")
                                    || src.contains("%eax")
                                    || src.contains("%ax")
                                    || src.contains("%al")
                            } else {
                                true // single-operand → assumes reads rax
                            };
                            if !is_rax_in_src {
                                rax_dead = true;
                                break;
                            }
                        }
                        // Falls through: rax is read, not dead
                    }
                    _ => {}
                }
                // Check if it's a cmpl $imm, %eax
                let tn = infos[n].trimmed(store.get(n));
                if tn.starts_with("cmpl $") && tn.ends_with(", %eax") {
                    // Check src_family is not modified between i and n.
                    // Must check ALL instruction kinds that can write to a register,
                    // including calls (clobber caller-saved) and pop.
                    let src_bit = 1u16 << src_family;
                    let mut src_modified = false;
                    for chk in (i + 1)..n {
                        if infos[chk].is_nop() {
                            continue;
                        }
                        // Calls clobber all caller-saved registers. If src is
                        // caller-saved (rdi=6, rsi=7, r8-r11=8-11), it's modified.
                        if infos[chk].kind == LineKind::Call {
                            if src_family >= 6 {
                                // caller-saved families
                                src_modified = true;
                                break;
                            }
                        }
                        // Any barrier could modify the register
                        if infos[chk].is_barrier() && infos[chk].kind == LineKind::Call {
                            // already handled above
                        }
                        if infos[chk].reg_refs & src_bit == 0 {
                            continue;
                        }
                        match infos[chk].kind {
                            LineKind::Other { dest_reg: d } if d == src_family => {
                                src_modified = true;
                                break;
                            }
                            LineKind::LoadRbp { reg: r, .. } if r == src_family => {
                                src_modified = true;
                                break;
                            }
                            LineKind::Pop { reg: r } if r == src_family => {
                                src_modified = true;
                                break;
                            }
                            LineKind::StoreRbp { reg: r, .. } if r == src_family => {} // store reads, doesn't modify
                            _ => {} // read-only reference is fine
                        }
                    }
                    if !src_modified {
                        cmpl_lines.push(n);
                        n += 1;
                        continue;
                    }
                }
                // rax is used in a non-redirectable way → not dead
                rax_dead = false;
                break;
            }
            n += 1;
        }

        // The transform retargets the movslq away from %rax, DELETING the only
        // definition of %rax. That is legal only when %rax is provably dead
        // afterwards. Redirecting the cmpl operands we happened to find is not
        // sufficient on its own: the forward scan stops at the first barrier,
        // so a `cmpl $imm, %eax` in a SUCCESSOR block is never examined and
        // would be left reading a register nothing defines any more.
        //
        // (Reproducer: a switch lowered to a compare chain. The first
        // `cmpl $1, %eax` was redirected, the `je` ended the scan with %rax
        // still conservatively live, and the next block's `cmpl $2, %eax` read
        // a dead register -- `switch(x){case 1: ... case 2: ...}` returned the
        // default value for x == 2. This previously stayed hidden because the
        // parameter spill reloaded %rax; eliminating that dead spill exposed
        // it.)
        if !rax_dead
            || !all_editable(infos, &[i, j])
            || !all_editable(infos, &cmpl_lines)
            || infos[i].volatile_access
            || infos[j].volatile_access
        {
            i += 1;
            continue;
        }

        // Apply the transformation
        let dest_reg_stripped = &dest_reg[1..]; // without leading %
        let new_signext = format!("    movslq {}, %{}", src_32_name, dest_reg_stripped);
        replace_line(store, &mut infos[i], i, new_signext);
        mark_nop(&mut infos[j]); // remove movq %rax, %Y

        // Redirect EVERY cmpl that read %eax, not just the first one: they all
        // lose their operand's definition when the movslq is retargeted.
        for cmp_idx in cmpl_lines {
            let tc = infos[cmp_idx].trimmed(store.get(cmp_idx));
            let new_cmp = format!(
                "    {}",
                tc.replace(", %eax", &format!(", {}", src_32_name))
            );
            replace_line(store, &mut infos[cmp_idx], cmp_idx, new_cmp);
        }

        changed = true;
        i = j + 1;
    }
    changed
}

#[cfg(test)]
mod fuse_signext_and_move_tests {
    //! The copy that follows the sign extension is matched by its text, and
    //! `movq %rax, %REG` is the text of three instructions: the copy to a
    //! general register, `movq` to an XMM register and `movq` to an MMX
    //! register.  Only the first may take the extension's place.
    use super::*;

    fn fused(asm: &str) -> Vec<String> {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        fuse_signext_and_move(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect()
    }

    /// `%rax` is overwritten right behind the copy, so it is dead and the
    /// fusion is free to retarget the extension.
    fn extension_then_copy_to(destination: &str) -> String {
        format!(
            "f:\n    movslq %r11d, %rax\n    movq %rax, {destination}\n    movl $1, %eax\n    ret\n"
        )
    }

    #[test]
    fn a_copy_to_a_general_register_takes_the_extension() {
        for destination in ["%r8", "%rcx", "%rdx", "%rsi", "%rdi", "%r15", "%rbx"] {
            let lines = fused(&extension_then_copy_to(destination));
            assert_eq!(
                lines,
                [
                    "f:".to_string(),
                    format!("movslq %r11d, {destination}"),
                    "movl $1, %eax".to_string(),
                    "ret".to_string(),
                ],
                "{destination}"
            );
        }
    }

    #[test]
    fn a_move_into_a_vector_or_mmx_register_is_no_copy() {
        // `_mm256_set1_epi64x((int)x)` without AVX-512 is `movslq; movq
        // %rax, %xmm0; vpbroadcastq`: the fusion wrote `movslq %r11d,
        // %xmm0`, which no assembler takes.
        let vector = (0..16).map(|n| format!("%xmm{n}"));
        let mmx = (0..8).map(|n| format!("%mm{n}"));
        for destination in vector.chain(mmx) {
            let asm = extension_then_copy_to(&destination);
            let lines = fused(&asm);
            assert_eq!(
                lines,
                [
                    "f:".to_string(),
                    "movslq %r11d, %rax".to_string(),
                    format!("movq %rax, {destination}"),
                    "movl $1, %eax".to_string(),
                    "ret".to_string(),
                ],
                "{destination}"
            );
        }
    }

    #[test]
    fn the_extension_stays_while_rax_is_read_or_is_its_own_source() {
        // `%rax` read after the copy: the extension is its only definition.
        let lines =
            fused("f:\n    movslq %r11d, %rax\n    movq %rax, %r8\n    addq %rax, %r9\n    ret\n");
        assert_eq!(lines[1], "movslq %r11d, %rax");
        // The copy back into the extension's own source is no retarget.
        let lines = fused(&extension_then_copy_to("%r11"));
        assert_eq!(lines[1], "movslq %r11d, %rax");
        // `cltq` has `%rax` on both sides.
        let lines = fused("f:\n    cltq\n    movq %rax, %r8\n    movl $1, %eax\n    ret\n");
        assert_eq!(lines[1], "cltq");
    }
}

// ── Extension chains ─────────────────────────────────────────────────────────
//
// An extension FROM width W reads only the low W bits of its source, and any
// extension of S preserves S's low W bits. So when a W-bit extension consumes
// a register that was itself just produced by extending S from width W,
//   ext1 S, %X              (movs/movz from W bits, or movl/movslq for W=32)
//   ext2 %X_W, %Y           (movs/movz from W bits, into a 32/64-bit register)
// the pair is `ext2 S, %Y`. The first write is gone, so %X must be dead after
// ext2 -- unless Y is X's family, which ext2 overwrites in full anyway.
// Immediates are refused (`movslq $5` does not exist) and so are high-byte
// sources (`movsbq %ah` cannot be encoded).
//
// ext2 may also read MORE than the W bits ext1 produced (W2 > W), when the
// bits above W are known: a zero-extension leaves X below 2^W, so any W2-bit
// extension of X -- signed or not -- is that zero-extension (`movzbl %dl,
// %edx; movslq %edx, %rax` is `movzbl %dl, %eax`, the shape of a compare
// returned as `long`); a sign-extension leaves bits W-1.. equal, so a W2-bit
// sign-extension is the W-bit one (`movsbl %dl, %edx; movslq %edx, %rax` is
// `movsbq %dl, %rax`). A zero-extension of a sign-extended value is neither
// and is refused.
fn ext_source_width(mnemonic: &str) -> Option<u8> {
    match mnemonic {
        "movsbl" | "movsbq" | "movzbl" | "movzbq" => Some(8),
        "movswl" | "movswq" | "movzwl" | "movzwq" => Some(16),
        "movslq" | "movl" => Some(32),
        _ => None,
    }
}

pub(super) fn collapse_extension_chains(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let mut dead = LazyDeadness::new();
    let mut changed = false;
    let mut i = 0;
    while i < len {
        if infos[i].is_nop()
            || infos[i].is_barrier()
            || !all_editable(infos, &[i])
            || infos[i].volatile_access
        {
            i += 1;
            continue;
        }
        let ti = infos[i].trimmed(store.get(i));
        let Some((m1, rest1)) = ti.split_once(' ') else {
            i += 1;
            continue;
        };
        let (Some(w), Some((src, xdst))) = (ext_source_width(m1), split_two_operands(rest1)) else {
            i += 1;
            continue;
        };
        let Some(x) = plain_gp_operand(xdst) else {
            i += 1;
            continue;
        };
        // ext1 must write X's full family (a 32- or 64-bit destination) and
        // read a real register or memory operand of at least W bits.
        if x > REG_GP_MAX
            || (xdst != REG_NAMES[0][x as usize] && xdst != REG_NAMES[1][x as usize])
            || (m1 == "movl" && xdst != REG_NAMES[1][x as usize])
            || src.starts_with('$')
            || HIGH_BYTE_NAMES.contains(&src)
        {
            i += 1;
            continue;
        }
        let k = next_non_nop(infos, i + 1, len);
        if k >= len
            || infos[k].is_barrier()
            || !all_editable(infos, &[i, k])
            || infos[k].volatile_access
        {
            i += 1;
            continue;
        }
        let tk = infos[k].trimmed(store.get(k));
        let Some((m2, rest2)) = tk.split_once(' ') else {
            i += 1;
            continue;
        };
        let Some((xsub, ydst)) = split_two_operands(rest2) else {
            i += 1;
            continue;
        };
        let Some(widened) = chain_widening(m1, w, m2) else {
            i += 1;
            continue;
        };
        let read_width = if widened {
            ext_source_width(m2).unwrap_or(w)
        } else {
            w
        };
        let narrow_name = match read_width {
            8 => REG_NAMES[3][x as usize],
            16 => REG_NAMES[2][x as usize],
            _ => REG_NAMES[1][x as usize],
        };
        let Some(y) = plain_gp_operand(ydst) else {
            i += 1;
            continue;
        };
        if xsub != narrow_name
            || y > REG_GP_MAX
            || (ydst != REG_NAMES[0][y as usize] && ydst != REG_NAMES[1][y as usize])
        {
            i += 1;
            continue;
        }
        if y != x && !dead.dead_after(store, infos, k, x, &[i, k]) {
            i += 1;
            continue;
        }
        let fused = if widened {
            widened_chain_line(m1, w, src, y, ydst == REG_NAMES[0][y as usize])
        } else {
            format!("    {m2} {src}, {ydst}")
        };
        replace_line(store, &mut infos[k], k, fused);
        mark_nop(&mut infos[i]);
        dead.invalidate(store, infos, k);
        changed = true;
        i = k + 1;
    }
    changed
}

/// Whether `ext2` (`m2`) after `ext1` (`m1`, from `w` bits) collapses:
/// `Some(false)` for the same-width chain, `Some(true)` for the widening one
/// (see the section comment), `None` otherwise.
fn chain_widening(m1: &str, w: u8, m2: &str) -> Option<bool> {
    let w2 = ext_source_width(m2)?;
    if w2 == w {
        return (m2 != "movl").then_some(false);
    }
    let zero1 = matches!(m1, "movzbl" | "movzbq" | "movzwl" | "movzwq");
    let sign1 = matches!(m1, "movsbl" | "movsbq" | "movswl" | "movswq");
    let sign2 = matches!(m2, "movswl" | "movswq" | "movslq");
    (w2 > w && (zero1 || (sign1 && sign2))).then_some(true)
}

/// The single extension of `src` (from `w` bits, as `m1` extends it) into
/// register `y` that a widening chain collapses to: the zero-extension writes
/// the 32-bit name (which clears bits 32..63 as well), the sign-extension
/// keeps ext2's destination width (`wide`: 64-bit), since a 32-bit
/// destination clears bits 32..63 where a 64-bit one copies the sign.
fn widened_chain_line(m1: &str, w: u8, src: &str, y: RegId, wide: bool) -> String {
    let from = if w == 8 { 'b' } else { 'w' };
    if m1.starts_with("movz") {
        format!("    movz{from}l {src}, {}", REG_NAMES[1][y as usize])
    } else if wide {
        format!("    movs{from}q {src}, {}", REG_NAMES[0][y as usize])
    } else {
        format!("    movs{from}l {src}, {}", REG_NAMES[1][y as usize])
    }
}

#[cfg(test)]
mod extension_chain_tests {
    use super::*;

    fn run(body: &str) -> Vec<String> {
        let asm = format!(".type f, @function\nf:\n.cfi_startproc\n{body}    ret\n.cfi_endproc\n");
        let mut store = LineStore::new(asm);
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        collapse_extension_chains(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .filter(|l| l.starts_with("mov"))
            .collect()
    }

    #[test]
    fn same_width_chains_collapse_onto_the_original_source() {
        for (body, want) in [
            // the corpus shapes (float128_usual_conversions, casts_roundtrip)
            (
                "    movsbl %al, %r12d\n    movsbq %r12b, %rdx\n",
                "movsbq %al, %rdx",
            ),
            (
                "    movswl %ax, %ebx\n    movswq %bx, %rdx\n",
                "movswq %ax, %rdx",
            ),
            // signedness of ext1 is irrelevant: only the low W bits flow on
            (
                "    movzbl (%rsi), %ecx\n    movsbq %cl, %rdx\n",
                "movsbq (%rsi), %rdx",
            ),
            (
                "    movl (%rsi), %ecx\n    movslq %ecx, %rdx\n",
                "movslq (%rsi), %rdx",
            ),
            // Y == X: ext2 overwrites the family, no liveness fact needed
            (
                "    movswl %dx, %r8d\n    movswq %r8w, %r8\n",
                "movswq %dx, %r8",
            ),
            // SRC naming X reads it before either write
            (
                "    movsbl (%r12), %r12d\n    movsbq %r12b, %rdx\n",
                "movsbq (%r12), %rdx",
            ),
        ] {
            assert_eq!(run(body), vec![want.to_string()], "{body}");
        }
    }

    #[test]
    fn widening_chains_collapse_onto_the_narrow_extension() {
        for (body, want) in [
            // `long f(int a, int b) { return a < b; }`: the boolean's zext
            // and the int-to-long sext are one zero-extension (X is not
            // %rdx here: `ret` may return the %rdx:%rax pair)
            (
                "    movzbl %cl, %ecx\n    movslq %ecx, %rax\n",
                "movzbl %cl, %eax",
            ),
            (
                "    movzwl (%rsi), %ecx\n    movslq %ecx, %rdx\n",
                "movzwl (%rsi), %edx",
            ),
            (
                "    movzbl %al, %ecx\n    movswq %cx, %rdx\n",
                "movzbl %al, %edx",
            ),
            (
                "    movzbl %al, %ecx\n    movl %ecx, %edx\n",
                "movzbl %al, %edx",
            ),
            // a sign-extension's upper bits are its sign: a wider
            // sign-extension is the narrow one, at ext2's destination width
            (
                "    movsbl %al, %r12d\n    movswq %r12w, %rdx\n",
                "movsbq %al, %rdx",
            ),
            (
                "    movsbl %al, %ecx\n    movslq %ecx, %rdx\n",
                "movsbq %al, %rdx",
            ),
            (
                "    movsbl %al, %ecx\n    movswl %cx, %edx\n",
                "movsbl %al, %edx",
            ),
            (
                "    movswq %ax, %rcx\n    movslq %ecx, %rcx\n",
                "movswq %ax, %rcx",
            ),
        ] {
            assert_eq!(run(body), vec![want.to_string()], "{body}");
        }
    }

    /// Every collapsed pair computes exactly what the chain computed, for
    /// every 16-bit source value: the rule is checked against a model of
    /// the two extensions rather than trusted.
    #[test]
    fn widening_rule_matches_the_two_extension_model() {
        // (source bits, signed, 64-bit destination)
        let shape = |m: &str| match m {
            "movzbl" => (8, false, false),
            "movzbq" => (8, false, true),
            "movzwl" => (16, false, false),
            "movzwq" => (16, false, true),
            "movsbl" => (8, true, false),
            "movsbq" => (8, true, true),
            "movswl" => (16, true, false),
            "movswq" => (16, true, true),
            "movslq" => (32, true, true),
            "movl" => (32, false, false),
            other => panic!("no model for {other}"),
        };
        let ext = |m: &str, v: u64| -> u64 {
            let (from, signed, to64) = shape(m);
            let low = v & ((1u64 << from) - 1);
            let full = if signed && low >> (from - 1) == 1 {
                low | (u64::MAX << from)
            } else {
                low
            };
            if to64 { full } else { full & 0xFFFF_FFFF }
        };
        let all = [
            "movzbl", "movzbq", "movzwl", "movzwq", "movsbl", "movsbq", "movswl", "movswq",
            "movslq", "movl",
        ];
        let mut pairs = 0;
        for m1 in all {
            let w = ext_source_width(m1).expect("an extension");
            for m2 in all {
                if chain_widening(m1, w, m2) != Some(true) {
                    continue;
                }
                pairs += 1;
                let line = widened_chain_line(m1, w, "%al", 0, shape(m2).2);
                let m = line.split_whitespace().next().expect("a mnemonic");
                for v in 0..=u64::from(u16::MAX) {
                    assert_eq!(
                        ext(m, v),
                        ext(m2, ext(m1, v)),
                        "{m1} then {m2} as {m} on {v:#x}"
                    );
                }
            }
        }
        // byte zero-extensions under 6 wider readers, word ones under the 2
        // 32-bit readers; byte sign-extensions under 3 wider
        // sign-extensions, word ones under `movslq`
        assert_eq!(pairs, 2 * 6 + 2 * 2 + 2 * 3 + 2);
    }

    #[test]
    fn refused_shapes_are_untouched() {
        let cases = [
            // X read afterwards
            "    movsbl %al, %r12d\n    movsbq %r12b, %rdx\n    addl %r12d, %edx\n",
            // ext2 zero-extends more bits than ext1 sign-extended
            "    movsbl %al, %r12d\n    movzwq %r12w, %rdx\n",
            "    movsbl %al, %ecx\n    movl %ecx, %edx\n",
            // ext2 reads FEWER bits than ext1 produced (not this rule)
            "    movswl %ax, %ecx\n    movsbq %cl, %rdx\n",
            // the widening rule still needs X dead
            "    movzbl %cl, %ecx\n    movslq %ecx, %rax\n    addl %ecx, %eax\n",
            // X is still read (16 bits of the zero-extension) afterwards
            "    movzbl %al, %r12d\n    movsbq %r12b, %rdx\n    movswq %r12w, %rcx\n",
            // immediate source
            "    movl $5, %ecx\n    movslq %ecx, %rdx\n",
            // high-byte source
            "    movsbl %ah, %ecx\n    movsbq %cl, %rdx\n",
            // ext2 reads a different register
            "    movsbl %al, %r12d\n    movsbq %r13b, %rdx\n",
        ];
        // Report every collapsed case at once, not just the first.
        let collapsed: Vec<_> = cases
            .iter()
            .map(|body| (body, run(body)))
            .filter(|(_, out)| out.len() < 2)
            .collect();
        assert!(
            collapsed.is_empty(),
            "collapsed refused shapes: {collapsed:#?}"
        );
    }
}

// ── Sign-extension narrowed into its 32-bit copy ─────────────────────────────
//
// Narrow signed values live sign-extended to 64 bits in registers, so a
// narrow load (or re-extension) whose consumer is a 32-bit copy is emitted as
//   movs{b,w}q SRC, %rA        movslq SRC, %rA
//   movl %eA, %eB              movl %eA, %eB
// The copy keeps bits 0..31 and zero-extends, which is exactly what the
// 32-bit form of the extension computes on its own:
//   movs{b,w}l SRC, %eB        movl SRC, %eB
// (`char` and `int` loads returned or passed as `int`: GCC's `movsbl`.)
//
// * B == A (`movsbq %al, %rax; movl %eax, %eax`): the final register value is
//   bit-identical, so no liveness fact is needed.
// * B != A: the full 64-bit value of %rA is no longer produced, so %rA must be
//   dead after the copy ([`LazyDeadness`]: CFG liveness, `ret` keeps %rax and
//   the callee-saved registers live).
// SRC is read before %eB is written, so SRC may mention %rB. Neither form
// touches the flags. High-byte sources (`%ah`) are refused: `movsbl %ah` and
// a REX-requiring %eB cannot be encoded together.
pub(super) fn narrow_signext_into_32bit_copy(
    store: &mut LineStore,
    infos: &mut [LineInfo],
) -> bool {
    let len = store.len();
    let mut dead = LazyDeadness::new();
    let mut changed = false;
    let mut i = 0;
    while i < len {
        if infos[i].is_nop()
            || infos[i].is_barrier()
            || !all_editable(infos, &[i])
            || infos[i].volatile_access
        {
            i += 1;
            continue;
        }
        let ti = infos[i].trimmed(store.get(i));
        let Some((op32, rest)) = ["movsbq ", "movswq ", "movslq "]
            .iter()
            .find_map(|m| ti.strip_prefix(m).map(|r| (*m, r)))
            .map(|(m, r)| {
                let op32 = match m {
                    "movsbq " => "movsbl",
                    "movswq " => "movswl",
                    _ => "movl",
                };
                (op32, r)
            })
        else {
            i += 1;
            continue;
        };
        let Some((src, dst)) = split_two_operands(rest) else {
            i += 1;
            continue;
        };
        let Some(a) = plain_gp_operand(dst) else {
            i += 1;
            continue;
        };
        if a > REG_GP_MAX || dst != REG_NAMES[0][a as usize] || HIGH_BYTE_NAMES.contains(&src) {
            i += 1;
            continue;
        }
        let j = next_non_nop(infos, i + 1, len);
        if j >= len
            || infos[j].is_barrier()
            || !all_editable(infos, &[i, j])
            || infos[j].volatile_access
        {
            i += 1;
            continue;
        }
        let tj = infos[j].trimmed(store.get(j));
        let Some((csrc, cdst)) = tj.strip_prefix("movl ").and_then(split_two_operands) else {
            i += 1;
            continue;
        };
        let Some(b) = plain_gp_operand(cdst) else {
            i += 1;
            continue;
        };
        // %esp/%rsp as a copy target is never a value move; leave it alone.
        if b > REG_GP_MAX
            || b == REG_RSP
            || csrc != REG_NAMES[1][a as usize]
            || cdst != REG_NAMES[1][b as usize]
        {
            i += 1;
            continue;
        }
        if b != a && !dead.dead_after(store, infos, j, a, &[i, j]) {
            i += 1;
            continue;
        }
        let fused = format!("    {op32} {src}, {cdst}");
        replace_line(store, &mut infos[i], i, fused);
        mark_nop(&mut infos[j]);
        dead.invalidate(store, infos, i);
        changed = true;
        i = j + 1;
    }
    changed
}

#[cfg(test)]
mod narrow_signext_copy_tests {
    use super::*;

    fn run(asm: &str) -> Vec<String> {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        narrow_signext_into_32bit_copy(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    }

    fn func(body: &str) -> String {
        // Real output brackets every function with CFI; the liveness oracle
        // keys on it and refuses (fail-closed) to prove deadness without it.
        format!(".type f, @function\nf:\n.cfi_startproc\n{body}    ret\n.cfi_endproc\n")
    }

    #[test]
    fn char_and_int_loads_returned_as_int_use_the_32bit_form() {
        // `int f(void) { return b[0]; }` with `char b[]` / `int b[]`.
        for (ext, want) in [
            ("movsbq b(%rip), %rdi", "movsbl b(%rip), %eax"),
            ("movswq b(%rip), %rdi", "movswl b(%rip), %eax"),
            ("movslq b(%rip), %rdi", "movl b(%rip), %eax"),
        ] {
            let out = run(&func(&format!("    {ext}\n    movl %edi, %eax\n")));
            assert!(out.iter().any(|l| l == want), "{ext}: {out:?}");
            assert!(!out.iter().any(|l| l.starts_with("movl %edi")), "{out:?}");
        }
    }

    #[test]
    fn self_copy_needs_no_liveness() {
        // %rax stays live into `ret`, yet the value is bit-identical.
        let out = run(&func("    movsbq %al, %rax\n    movl %eax, %eax\n"));
        assert!(out.iter().any(|l| l == "movsbl %al, %eax"), "{out:?}");
        assert_eq!(out.iter().filter(|l| l.starts_with("mov")).count(), 1);
    }

    #[test]
    fn live_wide_source_is_kept() {
        // %rdi's 64-bit sign-extended value is read after the copy.
        let asm = func("    movsbq (%rsi), %rdi\n    movl %edi, %eax\n    addq %rdi, %rdx\n");
        let out = run(&asm);
        assert!(out.iter().any(|l| l == "movsbq (%rsi), %rdi"), "{out:?}");
        assert!(out.iter().any(|l| l == "movl %edi, %eax"), "{out:?}");
    }

    #[test]
    fn restored_callee_saved_source_folds() {
        // Codegen saves every callee-saved register it writes; the restore
        // kills the family, so the wide value is dead after the copy.
        let out = run(&func(
            "    pushq %rbx\n    movslq (%rsi), %rbx\n    movl %ebx, %eax\n    popq %rbx\n",
        ));
        assert!(out.iter().any(|l| l == "movl (%rsi), %eax"), "{out:?}");
        assert!(!out.iter().any(|l| l.contains("%ebx, %eax")), "{out:?}");
    }

    #[test]
    fn value_read_around_a_back_edge_is_kept() {
        // %rdi is read at the loop head -- EARLIER in the text, LATER in
        // execution. A forward text scan would call it dead; CFG liveness
        // must not.
        let out = run(&func(concat!(
            ".L1:\n",
            "    addq %rdi, %rdx\n",
            "    movsbq (%rsi), %rdi\n",
            "    movl %edi, %eax\n",
            "    decq %rcx\n",
            "    jne .L1\n",
        )));
        assert!(out.iter().any(|l| l == "movsbq (%rsi), %rdi"), "{out:?}");
        assert!(out.iter().any(|l| l == "movl %edi, %eax"), "{out:?}");
    }

    #[test]
    fn mismatched_or_unencodable_shapes_are_refused() {
        for body in [
            // the copy reads a different register
            "    movsbq (%rsi), %rdi\n    movl %ecx, %eax\n",
            // high-byte source
            "    movsbq %ah, %rdi\n    movl %edi, %eax\n",
            // 32-bit destination on the extension (not the 64-bit form)
            "    movsbl (%rsi), %edi\n    movl %edi, %eax\n",
        ] {
            let out = run(&func(body));
            assert_eq!(
                out.iter().filter(|l| l.starts_with("mov")).count(),
                2,
                "{body}: {out:?}"
            );
        }
    }

    #[test]
    fn source_may_name_the_copy_target() {
        // SRC is read before %eB is written.
        let out = run(&func("    movslq (%rax), %rdi\n    movl %edi, %eax\n"));
        assert!(out.iter().any(|l| l == "movl (%rax), %eax"), "{out:?}");
    }
}

// ── Phi-copy register coalescing ─────────────────────────────────────────────
//
// Eliminates temporary register copies used for SSA phi resolution:
//
//   movq %SRC, %TMP        →  <ops directly on SRC>
//   ... ops on %TMP ...
//   movq %TMP, %SRC
//
// Conditions:
//   - SRC is not read or written between the copy-out and copy-back
//   - TMP is dead after the copy-back (next barrier or TMP overwritten)
//   - No implicit register hazards (div, mul, etc.)
//   - Window limited to 6 instructions to keep analysis local

pub(super) fn coalesce_phi_register_copies(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let mut changed = false;
    let mut i = 0;
    // Exact post-copy-back death queries (replaces the old bounded window).
    let mut phi_lv = FileLiveness::new(store, infos);

    while i < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }

        // Match: movq %SRC, %TMP where both are GP regs, SRC != TMP
        let ti = infos[i].trimmed(store.get(i));
        if !ti.starts_with("movq %") {
            i += 1;
            continue;
        }
        if let Some(comma) = ti.find(", %") {
            let src_reg = &ti[5..comma]; // includes leading %
            let tmp_reg = &ti[comma + 2..]; // includes leading %
            if src_reg == tmp_reg || src_reg.contains('(') {
                i += 1;
                continue;
            }

            let src_family = register_family_fast(src_reg);
            let tmp_family = register_family_fast(tmp_reg);
            if src_family == REG_NONE || src_family > REG_GP_MAX {
                i += 1;
                continue;
            }
            if tmp_family == REG_NONE || tmp_family > REG_GP_MAX {
                i += 1;
                continue;
            }
            // Don't coalesce rax(0) or rcx(1) as SRC — they're accumulator regs
            // with heavy implicit use
            if src_family <= 1 || tmp_family <= 1 {
                i += 1;
                continue;
            }
            // Don't coalesce when SRC is a caller-saved register and TMP is callee-saved.
            // Caller-saved registers (rax=0, rcx=1, rdx=2, rsi=6, rdi=7, r8-r11=8-11)
            // get clobbered by function calls. Coalescing away the copy to a callee-saved
            // register loses the value across calls. This is critical for parameter
            // pre-stores (movq %rdi, %r12) that save params before calls.
            let src_is_caller_saved = matches!(src_family, 0 | 1 | 2 | 6 | 7 | 8 | 9 | 10 | 11);
            let tmp_is_callee_saved = matches!(tmp_family, 3 | 5 | 12 | 13 | 14 | 15);
            if src_is_caller_saved && tmp_is_callee_saved {
                i += 1;
                continue;
            }

            let src_bit = 1u16 << src_family;
            let tmp_bit = 1u16 << tmp_family;

            // Scan forward for the copy-back: movq %TMP, %SRC
            // Also track chains: if TMP is sign-extended to TMP2 (movslq %TMPd, %TMP2),
            // accept movq %TMP2, %SRC as the copy-back too.
            // Within a window of 8 non-NOP instructions.
            let copy_back_pat = format!("movq {}, {}", tmp_reg, src_reg);
            let mut j = i + 1;
            let mut instr_count = 0;
            let mut src_referenced = false;
            let mut has_implicit_hazard = false;
            let mut copy_back_pos = None;
            // SOUNDNESS: TMP must NOT be WRITTEN between the copy-out and the
            // copy-back (or, for a chain, before the defining movslq). If TMP is
            // modified (e.g. xorq/addq into it), then the copy-back moves the
            // MODIFIED value to SRC, and coalescing away the copy-back would lose
            // that modification. This was a miscompile: `movq %rbp,%r12;
            // xorq %r15,%r12; movslq %r12d,%r15; movq %r15,%rbp` was coalesced
            // into `xorq %rbp,%rbp` (dropping the xor).
            let mut tmp_written = false;
            // Chain tracking: if TMP gets sign-extended to a different register
            let mut chain_family: RegId = REG_NONE;
            let mut chain_bit: u16 = 0;
            let mut chain_pos: Option<usize> = None;

            while j < len && instr_count < 8 {
                if infos[j].is_nop() {
                    j += 1;
                    continue;
                }
                if infos[j].is_barrier() {
                    break;
                }

                let tj = infos[j].trimmed(store.get(j));

                // SOUNDNESS: if TMP is WRITTEN between the copy-out and the
                // copy-back, coalescing is unsound (the copy-back would carry a
                // modified value). Detect writes to TMP.
                match infos[j].kind {
                    LineKind::Other { dest_reg } if dest_reg == tmp_family => {
                        tmp_written = true;
                    }
                    LineKind::LoadRbp { reg, .. } if reg == tmp_family => {
                        tmp_written = true;
                    }
                    LineKind::Pop { reg } if reg == tmp_family => {
                        tmp_written = true;
                    }
                    _ => {}
                }
                if tmp_written {
                    break;
                }

                // Check for direct copy-back: movq %TMP, %SRC
                if tj == copy_back_pat {
                    copy_back_pos = Some(j);
                    break;
                }

                // Check for chain copy-back: movq %TMP2, %SRC (where TMP2 came from movslq %TMPd, %TMP2)
                if chain_family != REG_NONE {
                    let chain_wb =
                        format!("movq {}, {}", REG_NAMES[0][chain_family as usize], src_reg);
                    if tj == chain_wb {
                        copy_back_pos = Some(j);
                        break;
                    }
                }

                // Check SRC is not referenced between copy-out and copy-back
                if infos[j].reg_refs & src_bit != 0 {
                    src_referenced = true;
                    break;
                }

                // Track sign-extend chain: movslq %TMPd, %OTHER
                if chain_family == REG_NONE && tj.starts_with("movslq ") {
                    let tmp_32 = REG_NAMES[1][tmp_family as usize];
                    let chain_prefix = format!("movslq {}, %", tmp_32);
                    if tj.starts_with(&chain_prefix) {
                        let other_reg = &tj[chain_prefix.len() - 1..];
                        let other_fam = register_family_fast(other_reg);
                        if other_fam != REG_NONE
                            && other_fam != tmp_family
                            && other_fam != src_family
                            && other_fam > 1
                        {
                            // SOUNDNESS: the chain register (%OTHER) is DEFINED
                            // by this movslq. It may not be READ before this point:
                            // before the movslq, %OTHER holds an unrelated live value,
                            // and rewriting it to %SRC would corrupt that use. Record
                            // the defining position and verify no earlier read exists.
                            chain_family = other_fam;
                            chain_bit = 1u16 << chain_family;
                            chain_pos = Some(j);
                        }
                    }
                }

                // Check for implicit register hazards
                if has_implicit_reg_usage(tj) {
                    has_implicit_hazard = true;
                    break;
                }

                instr_count += 1;
                j += 1;
            }

            if src_referenced || has_implicit_hazard || tmp_written || copy_back_pos.is_none() {
                i += 1;
                continue;
            }

            // SOUNDNESS: if a chain register (%OTHER from movslq %TMP,%OTHER)
            // is READ before its defining movslq, it holds an unrelated live value
            // there and must NOT be rewritten to %SRC. Abort the coalesce.
            if let Some(cp) = chain_pos {
                let mut bad = false;
                for chk in (i + 1)..cp {
                    if infos[chk].is_nop() {
                        continue;
                    }
                    if infos[chk].reg_refs & chain_bit != 0 {
                        bad = true;
                        break;
                    }
                }
                if bad {
                    i += 1;
                    continue;
                }
            }

            let cb = copy_back_pos.unwrap();

            // SOUNDNESS: TMP (and chain TMP2) must be dead after the copy-back.
            // The copy-out is deleted, so after coalescing TMP holds its PRE-copy-out
            // value; any later READ of that stale value must not exist. The old
            // check scanned only 8 instructions and treated window exhaustion as
            // proof of death — a use 10 lines later kept reading the deleted
            // copy's value (narrow_36: `movq %rsi,%r10; movq %r10,%rsi` adjacent
            // pair coalesced away while `addq %r10, %r8` still read %r10).
            // Ask the exact dataflow question instead.
            if phi_lv.live_after(cb, tmp_family) != Some(false) {
                i += 1;
                continue;
            }
            if chain_family != REG_NONE && phi_lv.live_after(cb, chain_family) != Some(false) {
                i += 1;
                continue;
            }

            // The copy-back line may be PINNED (e.g. a "param pre-store" heuristic
            // pins `movq %arg_reg, %callee_saved` copies seen before the first call).
            // If the copy-back is pinned, mark_nop won't remove it, leaving a dangling
            // read of a dead temp after the copy-out is removed and the intermediate
            // ops are rewritten to SRC. That is a miscompile — abort the coalesce.
            if infos[cb].pinned {
                i += 1;
                continue;
            }

            // Apply: remove copy-out, replace TMP with SRC in intermediate ops, remove copy-back
            // For chain coalescing, also replace TMP2 with SRC
            mark_nop(&mut infos[i]);
            for mid in (i + 1)..cb {
                if infos[mid].is_nop() {
                    continue;
                }
                let needs_replace = infos[mid].reg_refs & (tmp_bit | chain_bit) != 0;
                if needs_replace {
                    let mut new_text = store.get(mid).to_string();
                    if infos[mid].reg_refs & tmp_bit != 0 {
                        new_text = replace_reg_family(&new_text, tmp_family, src_family);
                    }
                    if chain_family != REG_NONE && infos[mid].reg_refs & chain_bit != 0 {
                        new_text = replace_reg_family(&new_text, chain_family, src_family);
                    }
                    if new_text != store.get(mid) {
                        replace_line(store, &mut infos[mid], mid, new_text);
                    }
                }
            }
            mark_nop(&mut infos[cb]);

            phi_lv.refresh_at(store, infos, cb);
            changed = true;
            i = cb + 1;
            continue;
        }
        i += 1;
    }
    changed
}

/// Rule 1 for `hoist_loop_invariant_gpr_load`: the loop `[header..=latch]`
/// has exactly one entry edge from outside, and it is the preheader jump at
/// `entry` (whose replacement falls through into the header). Any second
/// outside branch into any loop label, any indirect jump, any jump-table
/// reference to a loop label, or any inline asm (opaque control flow) inside
/// the enclosing function vetoes the hoist. (`loop_is_single_entry` is the
/// fall-through-entry variant — it forbids the entry edge itself — so it
/// cannot be reused here.)
///
/// `func_range` is the enclosing function's [`function_range`] of `header`
/// (the whole store when it has no CFI).
fn loop_entry_is_unique(
    store: &LineStore,
    infos: &[LineInfo],
    (func_start, func_end): (usize, usize),
    header: usize,
    latch: usize,
    entry: usize,
    fallthrough_ok: bool,
) -> bool {
    let mut labels: Vec<&str> = Vec::new();
    for n in header..=latch {
        if !infos[n].is_nop() && infos[n].kind == LineKind::Label {
            if let Some(name) = infos[n].trimmed(store.get(n)).strip_suffix(':') {
                labels.push(name);
            }
        }
    }
    let mut entries = 0u32;
    for n in func_start..func_end {
        if n >= header && n <= latch {
            continue;
        }
        if infos[n].is_nop() {
            continue;
        }
        match infos[n].kind {
            LineKind::Jmp | LineKind::CondJmp => {
                let t = infos[n].trimmed(store.get(n));
                let tgt = t.split_whitespace().nth(1).unwrap_or("");
                if labels.contains(&tgt) {
                    if n != entry {
                        return false;
                    }
                    entries += 1;
                }
            }
            LineKind::JmpIndirect | LineKind::InlineAsm => return false,
            LineKind::Directive => {
                // Jump tables: `.quad .LBBn` / `.long .LBBn-...` entries.
                let t = infos[n].trimmed(store.get(n));
                if t.starts_with(".quad ") || t.starts_with(".long ") {
                    if labels.iter().any(|l| t.contains(l)) {
                        return false;
                    }
                }
            }
            _ => {}
        }
    }
    // A jmp-entry loop has exactly one outside edge (the preheader jump,
    // exempted at `entry`).  A fall-through-entry loop (guarded shape)
    // has ZERO jump edges — the single entry is the fall-through past the
    // guard, which the placement scan verified ends in a control-flow
    // boundary.  `fallthrough_ok` admits that shape; any jump edge into
    // the loop still returns false above (a second entry bypasses the
    // hoist placement).
    entries == 1 || (fallthrough_ok && entries == 0)
}

// ── Loop-invariant GPR load hoisting ────────────────────────────────────────
//
// Hoists stack loads that are invariant across a loop body into the loop
// preheader, by replacing the preheader's entry `jmp <header>` with the
// load (execution then falls through into the header, so the load runs on
// every entry into the loop).
//
// Pattern:
//   ..preheader..
//   jmp .LBB_header           ← replaced by the hoisted load
//   .LBB_header:
//     ...
//   .LBB_body:
//     movq OFFSET(%rsp), %REG ← invariant load (deleted)
//     ...use %REG...
//     jmp .LBB_header          ← back-edge
//
// Six proof obligations, each with a regression behind it:
// 1. unique entry: `loop_entry_is_unique` — the preheader jump is the
//    only outside edge into any loop label, so every path into the loop
//    runs the hoisted load (a `je` into the header from a second
//    predecessor bypassed the preheader and read an uninitialized
//    register: gzip's `rsync` guard into the deflate hash loop);
// 2. slot stability: `frame_slot_stable_in_range` — no overlapping write
//    and no base motion anywhere in `[entry..=i]`. The old scan recognised
//    only `movq/movl/movb/movw` stores, so a `movdqu %xmm0, 136(%rsp)`
//    struct copy inside the loop clobbered the hoisted load (torture
//    execute/20030613-1.c at -O1). The scan starts at the ENTRY jump, not
//    the header: up to 8 gap instructions can sit between them;
// 3. no calls, no `ret` in `[entry..=i]` (calls clobber caller-saved
//    destinations and own the red zone; a `ret` means the range is not a
//    natural loop);
// 4. the destination is written nowhere else in `[entry..=i]` —
//    `writes_family` (exact implicits: `div`/`mul` → `%rdx`, `cpuid`,
//    `pop %dst`, `setCC %dst`, ...) plus an explicit unknown-destination
//    fallback (the implicit-operand table is exact-only);
// 5. the destination's OLD value is dead at the hoist point: no mention of
//    it in `[entry..pos)` (any mention there is a read — rule 4 proved no
//    writes), with an implicit-usage backstop for `%rcx/%rdx/%rbx` and the
//    wide family range (`div`, shifts, `cpuid`, `syscall`, ... read them
//    without naming them, and `reg_refs` is textual);
// 6. the destination is not observed after the loop: no mention in
//    `(back-edge..function-end]` except `pop %dst` restores (a pure kill,
//    not a read), same implicit backstop, and `ret` counts as a `%rdx`
//    read (128-bit returns). Reads after a clobbering call are refused
//    too — conservatively (dominance would need a CFG).
//
// Pinned candidates (volatile / address-taken slots, param-ABI reads) are
// never touched.

pub(super) fn hoist_loop_invariant_gpr_load(
    store: &mut LineStore,
    infos: &mut Vec<LineInfo>,
) -> bool {
    let mut len = store.len();
    let mut changed = false;
    // Per-pass indices (one scan each, not one per back-edge): function
    // boundaries and label positions.  The pass never rewrites, nops or
    // inserts a label or CFI line; its single `insert_line` shifts both.
    use crate::common::fx_hash::FxHashMap;
    let mut cfi = CfiIndex::build(store, infos);
    let mut label_at: FxHashMap<String, usize> = FxHashMap::default();
    for (n, info) in infos.iter().enumerate().take(len) {
        if info.kind == LineKind::Label {
            label_at
                .entry(info.trimmed(store.get(n)).to_string())
                .or_insert(n);
        }
    }

    let mut i = 0;
    while i < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }
        // Match both unconditional (jmp) and conditional (jle, jl, jne, etc.) back-edges
        let jmp_text = infos[i].trimmed(store.get(i));
        const BACK_EDGES: &[crate::backend::peephole_common::Pfx] = &[
            crate::backend::peephole_common::Pfx::new("jmp "),
            crate::backend::peephole_common::Pfx::new("jl "),
            crate::backend::peephole_common::Pfx::new("jle "),
            crate::backend::peephole_common::Pfx::new("jne "),
            crate::backend::peephole_common::Pfx::new("jge "),
            crate::backend::peephole_common::Pfx::new("jg "),
            crate::backend::peephole_common::Pfx::new("jb "),
            crate::backend::peephole_common::Pfx::new("ja "),
        ];
        let Some(target) = crate::backend::peephole_common::find_pfx(jmp_text, BACK_EDGES)
            .map(|p| jmp_text[p.len()..].to_string())
        else {
            i += 1;
            continue;
        };
        if !target.starts_with(".L") {
            i += 1;
            continue;
        }
        let target_label = format!("{}:", target);

        // Find the target label (must be before the branch = back-edge):
        // its first occurrence, which precedes `i` iff any occurrence does.
        let header = match label_at.get(&target_label) {
            Some(&h) if h < i => h,
            _ => {
                i += 1;
                continue;
            }
        };

        // The preheader's last instruction must be the unique unconditional
        // forward `jmp <header>`: the hoisted load takes its place and falls
        // through into the header, which guarantees the load runs on every
        // path that enters the loop. Scan backward from just before the
        // header, skipping NOPs; stop at anything that ends the preheader
        // block. (Found once per loop: the entry is loop-invariant.)
        // The scan never crosses the enclosing function's start (without
        // CFI the range defaults to the whole file, i.e. today's behavior):
        // an entry above the function label would rewrite another function.
        let header_fn = cfi.function_range(header, len);
        let func_start = header_fn.map(|(s, _)| s).unwrap_or(0);
        let mut entry_jmp: Option<usize> = None;
        let mut p = header;
        while p > func_start {
            p -= 1;
            if infos[p].is_nop() {
                continue;
            }
            let t = infos[p].trimmed(store.get(p));
            if t == format!("jmp {}", target) {
                entry_jmp = Some(p);
                break;
            }
            if infos[p].kind == LineKind::Jmp
                || infos[p].kind == LineKind::CondJmp
                || infos[p].kind == LineKind::Label
                || infos[p].kind == LineKind::Call
                || infos[p].kind == LineKind::Ret
            {
                break;
            }
            if p == func_start || p + 8 < header {
                break;
            }
        }
        // Fall-through entry: a guarded loop (`guard: cmp; jcc exit; .p2align*;
        // header:`) enters by falling through the guard's conditional.
        // A LOAD cannot be placed there (it would execute even when the
        // loop body runs zero times — a load may fault), but a PURE LEA
        // can: it computes a constant address, touches no memory, writes
        // no flags.  The insertion lands after the last control-flow
        // boundary before the header's directive run, so the alignment
        // directives stay adjacent to the header label (the loop's
        // alignment is preserved exactly).
        //
        // `insert_entry` = Some(pos) selects insertion-at-pos placement
        // (LEA candidates only); `None` keeps the jmp-replacement path.
        let mut insert_entry: Option<usize> = None;
        let entry = if let Some(e) = entry_jmp {
            e
        } else {
            let mut q = header;
            let mut place = None;
            while q > func_start + 1 {
                q -= 1;
                if infos[q].kind == LineKind::Empty
                    || super::helpers::steps_over_line(&infos[q], infos[q].trimmed(store.get(q)))
                {
                    continue; // the alignment/directive run before the label
                }
                if infos[q].kind == LineKind::Directive {
                    break; // data: the hoisted LEA must not land across hidden code
                }
                // The first real instruction above the directive run must
                // be a control-flow boundary whose fall-through reaches
                // the header: the LEA lands directly after it, before the
                // directives.  A compute instruction there could be
                // feeding flags into the loop body — bail (fail closed)
                // rather than reason about cross-block flag liveness.
                // An UNCONDITIONAL `jmp` boundary is refused as well:
                // it cuts the fall-through, and `loop_entry_is_unique`
                // (fall-through mode) already proved zero jump edges
                // into the loop — such a loop is unreachable, and an
                // insertion after the `jmp` would be dead code dressed
                // up as a hoist.  `CondJmp` (the guarded-loop shape:
                // fall through when not taken) and `Label` (preheader
                // label, entered by its own edges) are the only
                // boundaries that keep the placement live.
                if matches!(infos[q].kind, LineKind::CondJmp | LineKind::Label) {
                    place = Some(q + 1);
                }
                break;
            }
            let Some(place) = place else {
                i += 1;
                continue;
            };
            insert_entry = Some(place);
            place
        };

        // Rules 1+3: single entry (no second edge into ANY loop label, no
        // indirect jumps, no jump tables, no inline asm in the file) and no
        // calls/`ret` in `[entry..=i]` (the gap between the entry jump and
        // the header executes too, so it is part of every scan).
        let mut has_ret = false;
        let mut has_call = false;
        for chk in entry..=i {
            if infos[chk].is_nop() {
                continue;
            }
            match infos[chk].kind {
                LineKind::Ret => {
                    has_ret = true;
                    break;
                }
                LineKind::Call => {
                    has_call = true;
                }
                _ => {}
            }
        }
        if has_ret
            || has_call
            || !loop_entry_is_unique(
                store,
                infos,
                header_fn.unwrap_or((0, len)),
                header,
                i,
                entry,
                insert_entry.is_some(),
            )
        {
            i += 1;
            continue;
        }

        // Loop body is [header..=i]. Find the body start (first label after header).
        let mut body_start = header;
        for pos in header + 1..i {
            if infos[pos].kind == LineKind::Label {
                body_start = pos;
                break;
            }
        }
        // Rule 6 scans to the enclosing function's end (past-the-end on
        // missing CFI: scanning into the next function only over-refuses).
        let func_end = cfi.function_range(i, len).map(|(_, e)| e).unwrap_or(len);

        // Scan body for movq OFFSET(%rsp), %REG (or %rbp) candidates.
        // Only hoist one load per loop per pass (to avoid interactions).
        let mut hoisted_one = false;

        // Shared register-safety rules for a hoist candidate at `pos`
        // writing `dst_family` (Rules 4, 4b, 5 and 6 from the load path —
        // they are about REGISTER lifetimes and apply identically to
        // every pure candidate form):
        //
        //   Rule 4:  the destination is written nowhere else in
        //            `[entry..=i]` (exact implicits plus the
        //            unknown-destination fallback);
        //   Rule 4b: no forward edge in `[header..pos)` jumps over the
        //            candidate into `(pos..i]`;
        //   Rule 5:  the old value is dead at the hoist point — no mention
        //            (read) in `[entry..pos)`;
        //   Rule 6:  the destination is not observed after the loop.
        let reg_safe_for_hoist = |store: &LineStore,
                                  infos: &[LineInfo],
                                  entry: usize,
                                  header: usize,
                                  latch: usize,
                                  func_end: usize,
                                  len: usize,
                                  pos: usize,
                                  dst_family: RegId|
         -> bool {
            // Rule 4: written nowhere else.
            for chk in entry..=latch {
                if chk == pos || infos[chk].is_nop() {
                    continue;
                }
                if matches!(infos[chk].kind, LineKind::Other { dest_reg }
                    if dest_reg == REG_NONE)
                    || writes_family(&infos[chk], infos[chk].trimmed(store.get(chk)), dst_family)
                {
                    return false;
                }
            }
            // Rule 4b: skip-edge veto.
            for chk in header..pos {
                if infos[chk].is_nop() {
                    continue;
                }
                if !matches!(infos[chk].kind, LineKind::Jmp | LineKind::CondJmp) {
                    continue;
                }
                let jt = infos[chk].trimmed(store.get(chk));
                let Some(tgt) = jt.split_whitespace().nth(1) else {
                    continue;
                };
                let tgt_label = format!("{tgt}:");
                let mut tgt_pos = None;
                for l in 0..len {
                    if infos[l].kind == LineKind::Label
                        && infos[l].trimmed(store.get(l)) == tgt_label
                    {
                        tgt_pos = Some(l);
                        break;
                    }
                }
                let Some(tp) = tgt_pos else {
                    return false;
                };
                if tp <= chk {
                    continue; // backward edge: cannot skip pos
                }
                if tp > pos && tp <= latch {
                    return false;
                }
            }
            // Rule 5: the old value is dead at the hoist point.
            let dst_bit = 1u16 << dst_family;
            for chk in entry..pos {
                if infos[chk].is_nop() {
                    continue;
                }
                if infos[chk].reg_refs & dst_bit != 0 {
                    return false;
                }
                if dst_family < 12 && has_implicit_reg_usage(infos[chk].trimmed(store.get(chk))) {
                    return false;
                }
            }
            // Rule 6: not READ after the loop.  A line that PROVES a full
            // redefinition of the destination — a "kill" — lets the scan
            // stop: the hoisted value is dead from there on (sha256's tail
            // stages `movq %rsi, %rcx` right after the 64-round loop: rcx's
            // loop value is never read, only overwritten).
            //
            // Only `pure_family_write` qualifies — it is exact on the text:
            // mov*/lea with the destination spelled at full 32/64-bit width
            // and NO source in the same family (self-referencing forms like
            // `movzbl %al, %eax` are refused), plus `xor %r, %r` zeroing.
            // Everything else OBSERVES the value and must veto, not break:
            //   * an RMW reads the family (`addq %rax, %r11` computes from
            //     the hoisted value — miscompile if the scan stopped);
            //   * a partial write leaves stale high bytes for a later full
            //     read (`movb $3, %r11b`);
            //   * an unknown-destination line classified `REG_NONE` may read
            //     the family (`movq %r11, (%rbx)` stores it);
            //   * a conditional write (`cmovcc`, `cmpxchg`) may not run.
            // The pre-#591-kill `writes_family` (any part written) plus the
            // `REG_NONE` arm answered all four "kill" — the rule6 tests pin
            // each one.
            //
            // A kill dominates the later reads only when no control transfer
            // can route around it:
            //   (a) no jump or `call` between the latch and the kill — a
            //       conditional in the post-loop tail could skip it, and a
            //       call's clobber/argument effect on the family is unknown;
            //   (b) no jump from the hoist point through the latch landing
            //       AFTER the kill — a deep loop `break` would skip it.
            //       Edges from at or before the hoist point are safe (those
            //       paths never saw the hoisted value), and a label after
            //       the kill with no such incoming edge (an epilogue block,
            //       as in sha256's tail) is harmless.  Indirect jumps,
            //       jump tables, and inline asm are function-level vetoes
            //       already enforced by `loop_entry_is_unique`.
            // A `ret` after the kill needs no special handling: it is a
            // terminal sink, and the family-2 128-bit-return read is still
            // vetoed by the mention checks below.  When dominance cannot be
            // proven the strict rule applies: any mention after the loop
            // vetoes, no scan stop.
            let kill_dominates = |k: usize| -> bool {
                for chk in latch + 1..=k {
                    if infos[chk].is_nop() {
                        continue;
                    }
                    if matches!(
                        infos[chk].kind,
                        LineKind::Jmp | LineKind::CondJmp | LineKind::Call
                    ) {
                        return false;
                    }
                }
                for chk in entry + 1..=latch {
                    if infos[chk].is_nop()
                        || !matches!(infos[chk].kind, LineKind::Jmp | LineKind::CondJmp)
                    {
                        continue;
                    }
                    let jt = infos[chk].trimmed(store.get(chk));
                    let Some(tgt) = jt.split_whitespace().nth(1) else {
                        return false; // no target: fail closed
                    };
                    let tgt_label = format!("{tgt}:");
                    let mut tp = None;
                    for l in func_start..func_end {
                        if infos[l].kind == LineKind::Label
                            && infos[l].trimmed(store.get(l)) == tgt_label
                        {
                            tp = Some(l);
                        }
                    }
                    let Some(tp) = tp else {
                        return false; // unresolved target: fail closed
                    };
                    if tp > k {
                        return false;
                    }
                }
                true
            };
            for k in latch + 1..func_end {
                if infos[k].is_nop() {
                    continue;
                }
                if matches!(infos[k].kind, LineKind::Pop { reg } if reg == dst_family) {
                    // A `pop %dst` IS a full unconditional redefinition, but
                    // it is deliberately not a scan stop: the popped value is
                    // observed by whatever reads %dst after it, and the
                    // mention checks below veto those reads.  Stopping here
                    // would trade a miss for a risk.
                    continue;
                }
                let text_k = infos[k].trimmed(store.get(k));
                if pure_family_write(text_k, dst_family) && kill_dominates(k) {
                    break; // a proven full definition dominates every later read
                }
                if infos[k].reg_refs & dst_bit != 0 {
                    return false;
                }
                if matches!(infos[k].kind, LineKind::Ret) && dst_family == 2 {
                    return false;
                }
                if dst_family < 12 && has_implicit_reg_usage(text_k) {
                    return false;
                }
            }
            true
        };

        for pos in body_start + 1..i {
            if hoisted_one {
                break;
            }
            if infos[pos].is_nop() {
                continue;
            }

            // Match: movq OFFSET(%rsp), %REG or movq OFFSET(%rbp), %REG
            let t = infos[pos].trimmed(store.get(pos));
            if !t.starts_with("movq ") {
                // Candidate class 2 — the rip-relative address
                // materialization: `leaq SYM(%rip), %REG`.  Pure (an
                // address computation, no memory read), so Rule 2 (slot
                // stability) does not apply; every register rule does.
                // This is the rematerialized global base that the array
                // lowering re-emits per access — sha256's K-table inside
                // the 64-round loop paid the LEA every round (measured:
                // sha256_transform at 1.20x gcc; the load through it is
                // `movl (%rcx, %r10, 4), %r15d`, so the base cannot fold
                // into the memory operand — RIP-relative addressing
                // takes no index register, the LEA is load-bearing and
                // only hoisting removes it).
                if !t.starts_with("leaq ") {
                    continue;
                }
                if infos[pos].pinned {
                    continue;
                }
                let after_lea = &t[5..];
                let Some(comma) = after_lea.find(", %") else {
                    continue;
                };
                let src_part = after_lea[..comma].trim_ascii();
                let dst_part = after_lea[comma + 2..].trim_ascii();
                // Exactly `SYM(%rip)` / `SYM+OFF(%rip)`: no base register,
                // no index/scale — anything else reads a register and is
                // not a constant.
                if !src_part.ends_with("(%rip)") || src_part.contains(',') {
                    continue;
                }
                let dst_family = register_family_fast(dst_part);
                if dst_family == REG_NONE
                    || dst_family > REG_GP_MAX
                    || dst_family == REG_RSP
                    || dst_family == REG_RBP
                    || dst_family == 0
                {
                    continue;
                }
                if !reg_safe_for_hoist(
                    store, infos, entry, header, i, func_end, len, pos, dst_family,
                ) {
                    continue;
                }
                let lea_text = store.get(pos).to_string();
                let lea_text = lea_text.trim_ascii_end().to_string();
                match insert_entry {
                    Some(ins) => {
                        // Fall-through entry: INSERT the LEA after the
                        // control-flow boundary, before the directive run.
                        // The insertion shifts every line at or above `ins`
                        // — adjust the backedge `i`, `len`, and the
                        // candidate `pos` (always > ins: the candidate is
                        // inside the loop, the insertion before its header).
                        store.insert_line(ins, lea_text.clone());
                        cfi.shift_for_insert(ins);
                        for at in label_at.values_mut() {
                            if *at >= ins {
                                *at += 1;
                            }
                        }
                        let new_info = classify_line(&lea_text);
                        // Vec splice: the pass contract keeps
                        // `infos.len() == store.len()` — both grew by
                        // exactly one line.
                        infos.insert(ins, new_info);
                        i += 1;
                        len += 1;
                        mark_nop(&mut infos[pos + 1]);
                    }
                    None => {
                        // Jmp entry: the LEA replaces the entry jump and
                        // falls through into the header (the load path's
                        // mechanics).
                        replace_line(store, &mut infos[entry], entry, lea_text);
                        mark_nop(&mut infos[pos]);
                    }
                }
                changed = true;
                hoisted_one = true;
                continue;
            }
            // Pinned lines (volatile / address-taken slots, param-ABI
            // reads) are never hoisted.
            if infos[pos].pinned {
                continue;
            }
            // A LOAD may only take the jmp-replacement placement: on a
            // fall-through (guarded) entry the hoisted load would execute
            // even when the loop body runs zero times, and a load may
            // fault.  Only the pure LEA candidate above may insert.
            if insert_entry.is_some() {
                continue;
            }
            // Parse: "movq SRC, %DST"
            let after_movq = &t[5..];
            let comma = match after_movq.find(", %") {
                Some(c) => c,
                None => continue,
            };
            let src_part = &after_movq[..comma];
            let dst_part = &after_movq[comma + 2..]; // includes %

            // Source must be a stack slot
            let base: RegId = if src_part.ends_with("(%rsp)") {
                4
            } else if src_part.ends_with("(%rbp)") {
                5
            } else {
                continue;
            };
            // Destination must be a GP register — and never %rsp (family 4):
            // the backend never allocates it, and writing it moves every
            // rsp-relative address. (%rbp stays legal: under
            // -fomit-frame-pointer it is an ordinary callee-saved register,
            // and with a frame pointer the allocator never deals it.)
            let dst_family = register_family_fast(dst_part);
            if dst_family == REG_NONE || dst_family > REG_GP_MAX || dst_family == REG_RSP {
                continue;
            }
            // Don't hoist into rax/rcx (accumulator) or rsp/rbp
            // Skip rax (primary accumulator), rsp, rbp (frame registers)
            if dst_family == 0 || dst_family == REG_RSP || dst_family == REG_RBP {
                continue;
            }

            // Rule 2: the slot is stable and its base cannot move in
            // `[entry..=i]` (shared engine: XMM/RMW/string/atomic stores,
            // pointer stores, push/pop, rsp arithmetic, ...).
            let slot = parse_frame_slot(src_part, 8);
            if !frame_slot_stable_in_range(store, infos, entry, i, base, slot) {
                continue;
            }

            // Rules 4, 4b, 5 and 6 — the shared register-safety
            // closure (identical semantics to the original inline block:
            // written-nowhere-else, skip-edge veto, old-value-dead,
            // not-observed-after-loop).
            if !reg_safe_for_hoist(
                store, infos, entry, header, i, func_end, len, pos, dst_family,
            ) {
                continue;
            }

            // All checks passed. Replace the entry jmp with the load;
            // execution falls through into the header.
            let load_text = store.get(pos).to_string();
            replace_line(
                store,
                &mut infos[entry],
                entry,
                load_text.trim_ascii_end().to_string(),
            );
            mark_nop(&mut infos[pos]); // remove original in-loop load
            changed = true;
            hoisted_one = true;
        }

        i += 1;
    }
    changed
}

// ── Add + sign-extend fusion ─────────────────────────────────────────────────
//
// Fuses addl + movslq when the intermediate 32-bit register is only used
// as a temporary:
//
//   addl %SRC, %TMP            →  addl %SRC, %DSTd
//   movslq %TMPd, %DST        →  (NOP)
//
// The 32-bit addl into %DSTd automatically zero-extends to 64-bit on x86-64.
// This is safe when the value is non-negative (array indices, loop counters).

// ── Increment chain collapse ─────────────────────────────────────────────────
//
// Collapses a common SSA phi-resolution pattern for loop counter increments:
//
//   leaq 1(%SRC), %TMP1       →  addl $1, %SRCd
//   movslq %TMP1d, %TMP2      →  movslq %SRCd, %SRC
//   movq %TMP2, %SRC          →  (removed)
//
// Saves 1 instruction per loop iteration. Common in loop counter increments.

pub(super) fn collapse_increment_chain(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    // Per-line liveness oracle (same rationale as fold_cascaded_shifts): the
    // rewrite retires both staging temporaries, which is sound ONLY if their
    // old values are dead after the pattern.  The previous hand-rolled
    // 8-line forward scan proved "death" from window exhaustion — unsound
    // (a use at line 9+ is invisible) — and would have miscompiled the same
    // peephole_families narrow_66 shape the cascaded-shift scan did.
    let live_out = compute_gpr_live_out(store, infos);
    let mut changed = false;
    let mut i = 0;

    while i < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }

        // Match: leaq DISP(%SRC), %TMP1
        let ti = infos[i].trimmed(store.get(i));
        if !ti.starts_with("leaq ") {
            i += 1;
            continue;
        }

        let after_leaq = &ti[5..];
        let paren_open = match after_leaq.find('(') {
            Some(p) => p,
            None => {
                i += 1;
                continue;
            }
        };
        let disp_str = &after_leaq[..paren_open];
        let paren_close = match after_leaq.find(')') {
            Some(p) => p,
            None => {
                i += 1;
                continue;
            }
        };
        let src_reg = &after_leaq[paren_open + 1..paren_close];
        let after_paren = &after_leaq[paren_close + 1..];
        if !after_paren.starts_with(", %") {
            i += 1;
            continue;
        }
        let tmp1_reg_name = &after_paren[2..];

        let src_family = register_family_fast(src_reg);
        let tmp1_family = register_family_fast(tmp1_reg_name);
        if src_family == REG_NONE || src_family > REG_GP_MAX {
            i += 1;
            continue;
        }
        if tmp1_family == REG_NONE || tmp1_family > REG_GP_MAX {
            i += 1;
            continue;
        }
        if src_family == tmp1_family || src_family <= 1 {
            i += 1;
            continue;
        }

        let disp: i32 = match disp_str.parse() {
            Ok(d) => d,
            Err(_) => {
                i += 1;
                continue;
            }
        };

        // Next non-NOP: movslq %TMP1d, %TMP2
        let j = next_non_nop(infos, i + 1, len);
        if j >= len || infos[j].is_barrier() {
            i += 1;
            continue;
        }

        let tj = infos[j].trimmed(store.get(j));
        let tmp1_32 = REG_NAMES[1][tmp1_family as usize];
        let expected_prefix = format!("movslq {}, %", tmp1_32);
        if !tj.starts_with(&expected_prefix) {
            i += 1;
            continue;
        }
        let tmp2_reg_str = &tj[expected_prefix.len() - 1..];
        let tmp2_family = register_family_fast(tmp2_reg_str);
        if tmp2_family == REG_NONE || tmp2_family > REG_GP_MAX {
            i += 1;
            continue;
        }

        // Search for movq %TMP2, %SRC within a window of 4 non-NOP instructions
        let src_64 = REG_NAMES[0][src_family as usize];
        let expected_wb = format!("movq {}, {}", tmp2_reg_str, src_64);
        let mut k = j + 1;
        let mut wb_found = false;
        let mut wb_count = 0;
        while k < len && wb_count < 4 {
            if infos[k].is_nop() {
                k += 1;
                continue;
            }
            if infos[k].is_barrier() {
                break;
            }
            let tk = infos[k].trimmed(store.get(k));
            if tk == expected_wb {
                wb_found = true;
                break;
            }
            wb_count += 1;
            k += 1;
        }
        if !wb_found {
            i += 1;
            continue;
        }

        // Check SRC not referenced between i+1 and k
        let src_bit = 1u16 << src_family;
        let mut src_ref = false;
        for mid in (i + 1)..k {
            if infos[mid].is_nop() {
                continue;
            }
            if infos[mid].reg_refs & src_bit != 0 {
                src_ref = true;
                break;
            }
        }
        if src_ref {
            i += 1;
            continue;
        }

        // Check TMPs dead after k: neither old staging value may be live at
        // the pattern's last line (exact per-line liveness oracle — the
        // previous 8-line window scan proved death from window exhaustion,
        // which is an inversion of soundness).
        let tmp1_bit = 1u16 << tmp1_family;
        let tmp2_bit = 1u16 << tmp2_family;
        if live_out[k] & (tmp1_bit | tmp2_bit) != 0 {
            i += 1;
            continue;
        }

        // Flags safety check
        let post = next_non_nop(infos, k + 1, len);
        if post < len && !infos[post].is_barrier() {
            let tp = infos[post].trimmed(store.get(post));
            if tp.starts_with("ja")
                || tp.starts_with("jb")
                || tp.starts_with("je")
                || tp.starts_with("jn")
                || tp.starts_with("jg")
                || tp.starts_with("jl")
                || tp.starts_with("js")
                || tp.starts_with("jo")
                || tp.starts_with("set")
                || tp.starts_with("cmov")
                || tp.starts_with("adc")
                || tp.starts_with("sbb")
            {
                i += 1;
                continue;
            }
        }

        if !all_editable(infos, &[i, j, k]) {
            i += 1;
            continue;
        }
        // Apply
        let src_32 = REG_NAMES[1][src_family as usize];
        let new_add = format!("    addl ${}, {}", disp, src_32);
        let new_ext = format!("    movslq {}, {}", src_32, src_64);
        replace_line(store, &mut infos[i], i, new_add);
        replace_line(store, &mut infos[j], j, new_ext);
        mark_nop(&mut infos[k]);

        changed = true;
        i = k + 1;
    }
    changed
}

// ── Cascaded shift folding ───────────────────────────────────────────────────
//
// Folds a cascaded shift pattern where a value is shifted, copied, then shifted again:
//
//   movq %SRC, %TMP            →  movq %SRC, %DST
//   shlq $A, %TMP              →  shlq $(A+B), %DST
//   movq %TMP, %DST
//   shlq $B, %DST
//
// Also matches when %TMP == %rax (accumulator pattern):
//   shlq $A, %rax
//   movq %rax, %DST
//   shlq $B, %DST
//
// Saves 2 instructions per occurrence. Common in array address computation
// where stride = element_size * vector_width (e.g., 8 * 4 = 32 for AVX2 doubles).

pub(super) fn fold_cascaded_shifts(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    // Per-line liveness oracle: the soundness of this pass (deleting %TMP's
    // producer chain) rests on proving the OLD %TMP value dead after the
    // pattern.  compute_gpr_live_out answers exactly that — including for
    // reads far beyond any fixed lookahead window and through redefinitions
    // — whereas the previous hand-rolled 8-line scan treated "no read found
    // within 8 lines" as proof of death (an inversion of soundness) and
    // counted read-modify-writes as redefinitions.  Both holes let it delete
    // `shlq $17, %r11` while `addq %r11, %rdi` further down the same block
    // still read %r11 — observed as peephole_families narrow_66 @O1+
    // reading an undefined register (sum got garbage instead of 0).
    let live_out = compute_gpr_live_out(store, infos);
    let mut changed = false;
    let mut i = 0;

    while i < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }

        let ti = infos[i].trimmed(store.get(i));

        // Pattern 1: movq %SRC, %TMP; shlq $A, %TMP; movq %TMP, %DST; shlq $B, %DST
        if ti.starts_with("movq %") && ti.contains(", %") && !ti.contains("(%") {
            let comma = match ti.find(", %") {
                Some(c) => c,
                None => {
                    i += 1;
                    continue;
                }
            };
            let src_name = &ti[5..comma];
            let tmp_name = &ti[comma + 2..];
            if src_name == tmp_name || !src_name.starts_with('%') {
                i += 1;
                continue;
            }
            let src_fam = register_family_fast(src_name);
            let tmp_fam = register_family_fast(tmp_name);
            if src_fam == REG_NONE || tmp_fam == REG_NONE {
                i += 1;
                continue;
            }

            // Next: shlq $A, %TMP
            let j = next_non_nop(infos, i + 1, len);
            if j >= len || infos[j].is_barrier() {
                i += 1;
                continue;
            }
            let tj = infos[j].trimmed(store.get(j));
            let shl_suffix = format!(", {}", tmp_name);
            if !tj.starts_with("shlq $") || !tj.ends_with(&shl_suffix) {
                i += 1;
                continue;
            }
            let shift_a: u32 = match tj[6..tj.len() - shl_suffix.len()].parse() {
                Ok(s) => s,
                Err(_) => {
                    i += 1;
                    continue;
                }
            };

            // Next: movq %TMP, %DST
            let k = next_non_nop(infos, j + 1, len);
            if k >= len || infos[k].is_barrier() {
                i += 1;
                continue;
            }
            let tk = infos[k].trimmed(store.get(k));
            let mov_prefix = format!("movq {}, %", tmp_name);
            if !tk.starts_with(&mov_prefix) {
                i += 1;
                continue;
            }
            let dst_name = &tk[mov_prefix.len() - 1..]; // includes %
            let dst_fam = register_family_fast(dst_name);
            if dst_fam == REG_NONE || dst_fam == tmp_fam {
                i += 1;
                continue;
            }

            // Next: shlq $B, %DST
            let m = next_non_nop(infos, k + 1, len);
            if m >= len || infos[m].is_barrier() {
                i += 1;
                continue;
            }
            let tm = infos[m].trimmed(store.get(m));
            let shl_dst = format!(", {}", dst_name);
            if !tm.starts_with("shlq $") || !tm.ends_with(&shl_dst) {
                i += 1;
                continue;
            }
            let shift_b: u32 = match tm[6..tm.len() - shl_dst.len()].parse() {
                Ok(s) => s,
                Err(_) => {
                    i += 1;
                    continue;
                }
            };

            let total_shift = shift_a + shift_b;
            if total_shift > 63 {
                i += 1;
                continue;
            }

            // Check TMP is dead after this sequence: the old %TMP value must
            // not be live at the pattern's last line.  The per-line liveness
            // oracle is exact (block-local AND cross-block via its CFG
            // dataflow); any live read — however far down the block — refuses
            // the transform.  (The previous 8-line window scan inverted this:
            // window exhaustion proved death, and RMW lines like
            // `addq %rsi, %r11` were accepted as "redefinitions".)
            let tmp_bit = 1u16 << tmp_fam;
            if !all_editable(infos, &[i, j, k, m]) || live_out[m] & tmp_bit != 0 {
                i += 1;
                continue;
            }

            // Apply: movq %SRC, %DST + shlq $total, %DST
            let new_mov = format!("    movq {}, {}", src_name, dst_name);
            let new_shl = format!("    shlq ${}, {}", total_shift, dst_name);
            replace_line(store, &mut infos[i], i, new_mov);
            mark_nop(&mut infos[j]);
            replace_line(store, &mut infos[k], k, new_shl);
            mark_nop(&mut infos[m]);

            changed = true;
            i = m + 1;
            continue;
        }

        i += 1;
    }
    changed
}

// ── Loop rotation ────────────────────────────────────────────────────────────
//
// Moves the loop condition from the header to the latch, eliminating one
// unconditional branch per iteration:
//
//   .header:                    →  .header:            (preheader)
//       <setup>                 →      <setup>
//       <compare>               →      <compare>
//       jCC .exit               →      jCC .exit
//   .body:                      →  .body:              (rotated loop)
//       <body>                  →      <body>
//       jmp .header             →      <setup_copy>
//                               →      <compare_copy>
//                               →      j!CC .body
//
// Only applied when the header setup is 0-3 instructions (simple cases).
// The jmp is replaced with a multi-line string (setup + cmp + inverted branch).

pub(super) fn rotate_loops(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let mut changed = false;

    let mut i = 0;
    while i < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }
        if infos[i].kind != LineKind::Jmp {
            i += 1;
            continue;
        }
        let jmp_text = infos[i].trimmed(store.get(i));
        if !jmp_text.starts_with("jmp ") {
            i += 1;
            continue;
        }
        let target = &jmp_text[4..];
        let target_label = format!("{}:", target);

        // Find the target label (must be before the jmp = back-edge)
        let mut header_pos = None;
        for lbl in 0..i {
            if infos[lbl].kind == LineKind::Label {
                if infos[lbl].trimmed(store.get(lbl)) == target_label {
                    header_pos = Some(lbl);
                    break;
                }
            }
        }
        let header = match header_pos {
            Some(h) => h,
            None => {
                i += 1;
                continue;
            }
        };

        // Validate: no ret/call in the loop body
        let mut has_ret = false;
        let mut has_call = false;
        for chk in header..=i {
            if infos[chk].is_nop() {
                continue;
            }
            match infos[chk].kind {
                LineKind::Ret => {
                    has_ret = true;
                    break;
                }
                LineKind::Call => {
                    has_call = true;
                }
                _ => {}
            }
        }
        if has_ret || has_call {
            i += 1;
            continue;
        }

        // Collect non-NOP instructions between header label and the first conditional jump.
        let mut header_instrs: Vec<usize> = Vec::new();
        let mut cond_jmp_pos = None;
        let mut body_label_pos = None;
        let mut pos = header + 1;
        while pos < i {
            if infos[pos].is_nop() {
                pos += 1;
                continue;
            }
            if infos[pos].kind == LineKind::CondJmp {
                cond_jmp_pos = Some(pos);
                // Find body label right after conditional jump
                let mut bl = pos + 1;
                while bl < i {
                    if infos[bl].is_nop() {
                        bl += 1;
                        continue;
                    }
                    if infos[bl].kind == LineKind::Label {
                        body_label_pos = Some(bl);
                    }
                    break;
                }
                break;
            }
            if infos[pos].kind == LineKind::Label {
                break;
            } // complex header
            if infos[pos].is_barrier() {
                break;
            }
            header_instrs.push(pos);
            pos += 1;
        }

        let cjmp = match cond_jmp_pos {
            Some(c) => c,
            None => {
                i += 1;
                continue;
            }
        };

        // Only handle simple headers (0-3 setup instructions before the cond jmp)
        if header_instrs.len() > 3 {
            i += 1;
            continue;
        }

        // The instruction(s) before the cond jmp must include a compare/test.
        // Find the compare in the header setup.
        let has_cmp = header_instrs.iter().any(|&idx| {
            let t = infos[idx].trimmed(store.get(idx));
            t.starts_with("cmpl ")
                || t.starts_with("cmpq ")
                || t.starts_with("cmpb ")
                || t.starts_with("cmpw ")
                || t.starts_with("testl ")
                || t.starts_with("testq ")
                || matches!(infos[idx].kind, LineKind::Cmp)
        });
        if !has_cmp {
            i += 1;
            continue;
        }

        // Get the conditional jump and invert it
        let cjmp_text = infos[cjmp].trimmed(store.get(cjmp));
        let (cond, exit_label) = match cjmp_text.find(' ') {
            Some(space) => (&cjmp_text[..space], &cjmp_text[space + 1..]),
            None => {
                i += 1;
                continue;
            }
        };

        let inv_cond = match cond {
            "je" => "jne",
            "jne" => "je",
            "jl" => "jge",
            "jge" => "jl",
            "jle" => "jg",
            "jg" => "jle",
            "jb" => "jae",
            "jae" => "jb",
            "jbe" => "ja",
            "ja" => "jbe",
            "js" => "jns",
            "jns" => "js",
            _ => {
                i += 1;
                continue;
            }
        };

        // Find the body label for the rotated backedge
        let body_label = match body_label_pos {
            Some(bl) => {
                let bt = infos[bl].trimmed(store.get(bl));
                bt.trim_end_matches(':').to_string()
            }
            None => {
                i += 1;
                continue;
            }
        };

        // Optimize the latch: detect redundant sign-extend pattern.
        // If the header setup is `movslq %Xd, %Y; cmpl $imm, %Yd` and the body
        // (just before the jmp) has `movslq %Xd, %X`, we can:
        // - NOP the body's `movslq %Xd, %X` (redundant self sign-extend)
        // - Retarget the latch's movslq to `movslq %Xd, %Y` (for next iter's index)
        // - Use `cmpl $imm, %Xd` directly instead of `cmpl $imm, %Yd`
        let mut nop_body_signext = None;
        let mut optimized_latch = false;

        if header_instrs.len() >= 2 {
            // Check: first header instr is `movslq %Xd, %Y`
            let first_setup = infos[header_instrs[0]].trimmed(store.get(header_instrs[0]));
            if first_setup.starts_with("movslq %") {
                if let Some(comma) = first_setup.find(", %") {
                    let src_32 = &first_setup[7..comma]; // e.g., "%r12d"
                    let dst_64 = &first_setup[comma + 2..]; // e.g., "%r14"
                    // src_32 should be a 32-bit register like "%r12d"
                    // Derive the 64-bit version by removing the 'd' suffix
                    let src_64 = if src_32.ends_with('d') {
                        let base = &src_32[..src_32.len() - 1];
                        if base.starts_with("%r") && base.len() >= 3 {
                            Some(base.to_string())
                        } else if base == "%eax" {
                            Some("%rax".to_string())
                        } else if base == "%ecx" {
                            Some("%rcx".to_string())
                        } else if base == "%edx" {
                            Some("%rdx".to_string())
                        } else if base == "%ebx" {
                            Some("%rbx".to_string())
                        } else if base == "%esi" {
                            Some("%rsi".to_string())
                        } else if base == "%edi" {
                            Some("%rdi".to_string())
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    if let Some(ref src_64_name) = src_64 {
                        // Look for `movslq %Xd, %X` in the body just before the jmp
                        let self_signext = format!("movslq {}, {}", src_32, src_64_name);
                        // Search backwards from the jmp for this pattern
                        let mut search = if i > 0 { i - 1 } else { 0 };
                        let mut search_count = 0;
                        while search > header && search_count < 4 {
                            if infos[search].is_nop() {
                                if search == 0 {
                                    break;
                                }
                                search -= 1;
                                continue;
                            }
                            let st = infos[search].trimmed(store.get(search));
                            if st == self_signext {
                                nop_body_signext = Some(search);
                                break;
                            }
                            search_count += 1;
                            if search == 0 {
                                break;
                            }
                            search -= 1;
                        }

                        // Check: the compare uses %Yd (the destination of the movslq)
                        if nop_body_signext.is_some() {
                            let last_setup = header_instrs.last().unwrap();
                            let cmp_text = infos[*last_setup].trimmed(store.get(*last_setup));
                            let dst_32 = reg_64_to_32(dst_64);
                            if !dst_32.is_empty() && cmp_text.contains(&dst_32) {
                                // Can optimize: replace cmpl's operand from %Yd to %Xd
                                optimized_latch = true;
                            }
                        }
                    }
                }
            }
        }

        // Build the replacement: duplicate setup + compare + inverted branch to body
        let mut replacement_lines = Vec::new();
        if optimized_latch {
            // Optimized: skip the self sign-extend in the body, keep movslq to index reg,
            // use source register directly in compare
            if let Some(nop_idx) = nop_body_signext {
                if !infos[nop_idx].pinned {
                    mark_nop(&mut infos[nop_idx]); // remove redundant movslq %Xd, %X
                }
            }
            // Emit: movslq %Xd, %Y (for next iter's index)
            let first_setup = store.get(header_instrs[0]).to_string();
            replacement_lines.push(first_setup.trim_ascii_end().to_string());
            // Emit remaining setup except the compare, then emit optimized compare
            for &setup_idx in &header_instrs[1..header_instrs.len() - 1] {
                let text = store.get(setup_idx).to_string();
                replacement_lines.push(text.trim_ascii_end().to_string());
            }
            // Emit compare with source register instead of destination register
            let first_text = infos[header_instrs[0]].trimmed(store.get(header_instrs[0]));
            if let Some(comma) = first_text.find(", %") {
                let src_32 = &first_text[7..comma]; // e.g., "%r12d"
                let dst_64 = &first_text[comma + 2..]; // e.g., "%r14"
                // `starts_with("%r")` is TRUE for %rdx/%rsi/... too, so the
                // numbered-register test must be explicit or `%rdx` becomes
                // the nonexistent `%rdxd`.
                let dst_32 = reg_64_to_32(dst_64);
                let last_setup_idx = *header_instrs.last().unwrap();
                let cmp_text = store.get(last_setup_idx).to_string();
                let optimized_cmp = cmp_text.trim_ascii_end().replace(&dst_32, src_32);
                replacement_lines.push(optimized_cmp);
            }
        } else {
            // Standard: duplicate all setup instructions verbatim
            for &setup_idx in &header_instrs {
                let text = store.get(setup_idx).to_string();
                replacement_lines.push(text.trim_ascii_end().to_string());
            }
        }
        replacement_lines.push(format!("    {} {}", inv_cond, body_label));
        // When the loop exits (inverted condition not taken), fall-through goes
        // to the next instruction. But the original loop exit target might be a
        // trampoline block elsewhere (created by phi elimination for critical
        // edges). We must emit a jmp to the original exit target so the fall-
        // through reaches the correct destination with phi initialization copies.
        replacement_lines.push(format!("    jmp {}", exit_label));

        let replacement = replacement_lines.join("\n");

        // Replace the jmp with the duplicated latch + exit jump
        store.replace(i, replacement);
        infos[i] = classify_line(store.get(i));

        changed = true;
        i += 1;
    }
    changed
}

/// Eliminate redundant `leaq src, %rax` when %rax already holds `src` from
/// a previous leaq in the same basic block.
///
/// Pattern: `leaq X, %rax` ... `leaq X, %rax` where %rax wasn't clobbered.
/// The second leaq is eliminated (marked NOP).
///
/// This handles the common accumulator pattern where alloca addresses are
/// recomputed multiple times for successive Load/Store operations.
pub(super) fn eliminate_redundant_leaq(store: &LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let mut changed = false;
    // Track: the last `leaq SRC, %rax` and the register families its source
    // READS. A later `leaq SRC, %rax` is redundant ONLY if %rax still holds
    // the value SRC evaluated to at the time of the first leaq, which requires:
    //   (a) %rax was not written in between,
    //   (b) none of the registers referenced by SRC were written in between
    //       (their values are baked into the address), and
    //   (c) SRC does not reference %rax itself — a leaq whose source reads
    //       %rax modifies the base that its own source depends on, so a later
    //       identical `leaq SRC, %rax` computes a DIFFERENT address
    //       (e.g. `leaq 24(%rax), %rax` twice = base+24 then base+48).
    //       Such leaqs are therefore never cached (and never eliminated).
    // Control flow (labels, jmp, ANY conditional jump, call, ret) invalidates
    // the cache: a jump can enter the region from anywhere, so the first leaq
    // no longer dominates the second.
    let mut rax_leaq_src: Option<(String, Vec<RegId>)> = None;

    // Register families written by a line, as a MAY-write bitmask.
    //
    // This is a CACHE-INVALIDATION query, so it must over-approximate: a
    // missed write keeps a stale `leaq X, %rax` in the cache and the next
    // identical leaq is deleted while %rax no longer holds X. The first
    // version enumerated writers by hand and missed every one-operand
    // form whose operand is not preceded by a comma — `setcc %al` above
    // all. In zstd's ZSTD_decompressSequences_body (-O1, non-BMI2 path):
    //
    //     leaq 352(%rsp), %rax      ; cached
    //     ...
    //     sete %al                  ; NOT seen as a write to %rax
    //     movzbl %al, %edx
    //     leaq 352(%rsp), %rax      ; deleted as "redundant"
    //     movsbq %dl, %rdx
    //     movq (%rax,%rdx,8), %rax  ; base = 0/1 -> wild load
    //
    // The sequence decoder read `bitD->bitContainer` from a garbage address
    // and the kernel decompressor reported "ZSTD-compressed data is
    // corrupt". The pass now asks the shared MAY-write oracle
    // (`load_op_fuse::may_write_families`: classified destination,
    // one-operand forms, the central implicit-operand table, opaque
    // instructions → everything) instead of keeping a private list.
    let written_mask = |line: &str, info: &LineInfo| -> u16 {
        super::load_op_fuse::may_write_families(line, info)
    };

    for i in 0..len {
        if infos[i].is_nop() {
            continue;
        }
        let line = infos[i].trimmed(store.get(i));

        // Block/control-flow boundary resets tracking: labels, unconditional
        // jumps, ANY conditional jump (back edges, jumps into the middle),
        // calls, returns.
        if line.ends_with(':')
            || line.starts_with(".LBB")
            || line == "ret"
            || line.starts_with("jmp ")
            || line.starts_with("call ")
            || (line.starts_with('j') && !line.starts_with("jmp "))
        {
            rax_leaq_src = None;
            continue;
        }

        // Check if this is `leaq X, %rax`
        if line.starts_with("leaq ") && line.ends_with(", %rax") {
            let src = &line[5..line.len() - 6]; // between "leaq " and ", %rax"
            // Collect the register families referenced by the source.
            let mut src_fams: Vec<RegId> = Vec::new();
            let mut rest = src;
            while let Some(pct) = rest.find('%') {
                let tok = &rest[pct + 1..];
                let end = tok
                    .find(|c: char| !c.is_ascii_alphanumeric())
                    .unwrap_or(tok.len());
                let reg = format!("%{}", &tok[..end]);
                let fam = register_family_fast(&reg);
                if fam != REG_NONE && !src_fams.contains(&fam) {
                    src_fams.push(fam);
                }
                rest = &rest[pct + 1..];
            }
            // SOUNDNESS (c): never treat leaqs whose source reads %rax as
            // redundant, and never cache them.
            let src_refs_rax = src_fams.contains(&0);
            if let Some((ref prev_src, _)) = rax_leaq_src {
                if !infos[i].pinned && !src_refs_rax && src == prev_src.as_str() {
                    // Cache is valid: no cached src register and no %rax was
                    // written since the cached leaq (any such write cleared it).
                    super::super::types::mark_nop(&mut infos[i]);
                    changed = true;
                    continue;
                }
            }
            if !src_refs_rax {
                rax_leaq_src = Some((src.to_string(), src_fams));
            } else {
                rax_leaq_src = None;
            }
            continue;
        }

        // Check if %rax or any cached source register is written (clobbered).
        // Any write to %rax invalidates; any write to a register whose value
        // is baked into the cached leaq's address invalidates as well.
        if let Some((_, ref src_fams)) = rax_leaq_src {
            let written = written_mask(line, &infos[i]);
            let mut baked = 1u16; // %rax itself
            for fam in src_fams {
                if *fam <= REG_GP_MAX {
                    baked |= 1u16 << fam;
                }
            }
            if written & baked != 0 {
                rax_leaq_src = None;
            }
        }
    }
    changed
}

/// Compute exact backward GPR liveness on the current textual CFG.
/// This is intentionally local to a peephole invocation, so transformations
/// never consult stale liveness. Direct branches are resolved through labels;
/// unknown indirect control flow is conservatively all-live.
fn compute_gpr_live_out(store: &LineStore, infos: &[LineInfo]) -> Vec<u16> {
    use crate::common::fx_hash::FxHashMap;
    let n = store.len();
    // Borrowed keys: the map only lives for this solve, and the label text
    // outlives it in the store — an owned `String` per label was pure
    // allocator churn on the hottest whole-file path (DHAT: 93k blocks).
    let mut labels: FxHashMap<&str, usize> = FxHashMap::default();
    for i in 0..n {
        if infos[i].kind == LineKind::Label {
            labels.insert(infos[i].trimmed(store.get(i)).trim_end_matches(':'), i);
        }
    }
    let mut uses = vec![0u16; n];
    let mut defs = vec![0u16; n];
    for i in 0..n {
        let refs = infos[i].reg_refs;
        // PARTIAL-WIDTH DEF GUARD.  A destination spelled in a 16-bit or
        // 8-bit form (movw/movb family) preserves the family's upper bits,
        // so the family's PREVIOUS value stays (partially) live through the
        // line.  Recording such a line as a full def would let death proofs
        // (dead-producer deletions) retire producers whose bits a later
        // wide read still consumes.  Adding the family to `uses` keeps the
        // value live through the line: `inn = uses | (out & !defs)` retains
        // the bit regardless of the def.  The dest SPELLING is
        // authoritative — zero/sign-extending loads (`movzbl off(%rbp),
        // %r10d`, `movslq ...`) carry a wide dest spelling and fully
        // redefine the family even though their memory operand is narrow.
        let partial_def = |t: &str, fam: u16, uses: &mut u16| {
            let tt = t.trim_ascii_end();
            if tt.ends_with(REG_NAMES[2][fam as usize]) || tt.ends_with(REG_NAMES[3][fam as usize])
            {
                *uses |= 1u16 << fam;
            }
        };
        match infos[i].kind {
            LineKind::LoadRbp { reg, .. } if is_valid_gp_reg(reg) => {
                defs[i] = 1u16 << reg;
                partial_def(infos[i].trimmed(store.get(i)), reg as u16, &mut uses[i]);
            }
            LineKind::StoreRbp { reg, .. } if is_valid_gp_reg(reg) => uses[i] = 1u16 << reg,
            LineKind::Push { reg } if is_valid_gp_reg(reg) => uses[i] = 1u16 << reg,
            LineKind::Pop { reg } if is_valid_gp_reg(reg) => {
                defs[i] = 1u16 << reg;
                partial_def(infos[i].trimmed(store.get(i)), reg as u16, &mut uses[i]);
            }
            LineKind::SetCC { reg } if is_valid_gp_reg(reg) => {
                uses[i] = 1u16 << reg;
                defs[i] = 1u16 << reg;
            }
            // The call-site authority shared with `FileLiveness` (argument
            // count, variadic %al, static chain, retpoline target, IPA keep
            // set, plus every register the call text names) and the SysV
            // clobber set, in the canonical family numbering. A private copy
            // here used to read {rax,rcx,rdx,RSP,RBP,r8,r9} and clobber RBP:
            // %rdi/%rsi argument staging looked dead and the callee-saved
            // frame register died at every call.
            LineKind::Call => {
                uses[i] = super::liveness::call_site_reads(store, infos, i);
                defs[i] = super::liveness::CALLER_SAVED;
            }
            LineKind::Ret => uses[i] = (1u16 << 0) | (1u16 << 2),
            LineKind::Cmp | LineKind::JmpIndirect => uses[i] = refs,
            LineKind::Other { dest_reg } if is_valid_gp_reg(dest_reg) => {
                let bit = 1u16 << dest_reg;
                defs[i] = bit;
                let t = infos[i].trimmed(store.get(i));
                // Dest-only is not enough: an NDD middle==dst read
                // (`imull $k, %r, %r`) reads the family AS A SOURCE.
                // Without the source check the middle read is erased from
                // the uses and a later transform treats the family as
                // unread here.
                uses[i] = if is_read_modify_write(t) || src_mentions_family(t, dest_reg) {
                    refs
                } else {
                    refs & !bit
                };
                // Partial-width dest (movw/movb spelling): the old family
                // value survives in the upper bits — keep it live (see the
                // PARTIAL-WIDTH DEF GUARD above).
                partial_def(t, dest_reg as u16, &mut uses[i]);
                // Implicit operands can be any family (`cpuid` writes %rbx,
                // string ops read %rsi/%rdi): every family is read here, so
                // nothing live before the line is ever judged dead
                // (live_in = uses | (live_out & !defs) is then total
                // whatever the defs are), and the ABI scratch set is
                // modelled as written.
                if has_implicit_reg_usage(t) {
                    uses[i] = u16::MAX;
                    defs[i] |= super::liveness::CALLER_SAVED;
                }
            }
            LineKind::Other { .. } => uses[i] = refs,
            _ => uses[i] = refs,
        }
    }
    let mut live_in = vec![0u16; n];
    let mut live_out = vec![0u16; n];
    for _ in 0..(n.max(1) * 2) {
        let mut changed = false;
        for i in (0..n).rev() {
            let t = infos[i].trimmed(store.get(i));
            let mut out = 0u16;
            match infos[i].kind {
                LineKind::Ret => {}
                LineKind::Jmp => {
                    if let Some(target) = t.split_whitespace().last().and_then(|x| labels.get(x)) {
                        out |= live_in[*target];
                    } else {
                        out = u16::MAX;
                    }
                }
                LineKind::JmpIndirect => out = u16::MAX,
                LineKind::CondJmp => {
                    if i + 1 < n {
                        out |= live_in[i + 1];
                    }
                    if let Some(target) = t.split_whitespace().last().and_then(|x| labels.get(x)) {
                        out |= live_in[*target];
                    } else {
                        out = u16::MAX;
                    }
                }
                _ => {
                    if i + 1 < n {
                        out = live_in[i + 1];
                    }
                }
            }
            let inn = uses[i] | (out & !defs[i]);
            if out != live_out[i] || inn != live_in[i] {
                live_out[i] = out;
                live_in[i] = inn;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    live_out
}

/// Fold a copy/32-bit-update/copy-back round trip:
///   movq SRC, TMP; <update> TMPd; movl TMPd, SRCd
/// into:
///   <update> SRCd
/// when TMP is provably dead afterwards.  The update is restricted to ordinary
/// explicit-operand integer ALU operations; one-operand IMUL and partial-width
/// forms are rejected. 32-bit writes zero-extend on x86-64, so both sequences
/// have identical SRC and flag semantics.
/// Fold a copy/32-bit-update/copy-back round trip:
///   movq SRC, TMP; <update> TMPd; movl TMPd, SRCd
/// into:
///   <update> SRCd
/// when TMP is provably dead afterwards.  The update is restricted to ordinary
/// explicit-operand integer ALU operations; one-operand IMUL and partial-width
/// forms are rejected. 32-bit writes zero-extend on x86-64, so both sequences
/// have identical SRC and flag semantics.
pub(super) fn fold_copy_shift_copyback(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let live_out = compute_gpr_live_out(store, infos);
    let mut changed = false;
    let mut i = 0;
    while i < len {
        if infos[i].is_nop() || infos[i].pinned {
            i += 1;
            continue;
        }
        let a = infos[i].trimmed(store.get(i));
        if !a.starts_with("movq %") || a.contains("(%") {
            i += 1;
            continue;
        }
        let Some((a_src, a_dst)) = a[5..].split_once(',') else {
            i += 1;
            continue;
        };
        let src = register_family_fast(a_src.trim_ascii());
        let tmp = register_family_fast(a_dst.trim_ascii());
        if !is_valid_gp_reg(src) || !is_valid_gp_reg(tmp) || src == tmp {
            i += 1;
            continue;
        }

        let j = next_non_nop(infos, i + 1, len);
        if j >= len || infos[j].is_barrier() {
            i += 1;
            continue;
        }
        let b = infos[j].trimmed(store.get(j));
        let mnemonic = b.split_ascii_whitespace().next().unwrap_or("");
        let safe_update = matches!(
            mnemonic,
            "incl"
                | "decl"
                | "negl"
                | "notl"
                | "addl"
                | "subl"
                | "andl"
                | "orl"
                | "xorl"
                | "shll"
                | "shrl"
                | "sarl"
                | "sall"
        ) || (mnemonic == "imull" && b.contains(','));
        if !safe_update || !matches!(infos[j].kind, LineKind::Other { dest_reg } if dest_reg == tmp)
        {
            i += 1;
            continue;
        }
        let tmp32 = reg_id_to_name(tmp, MoveSize::L);
        if !b.ends_with(tmp32) {
            i += 1;
            continue;
        }

        let k = next_non_nop(infos, j + 1, len);
        if k >= len || infos[k].is_barrier() {
            i += 1;
            continue;
        }
        let c = infos[k].trimmed(store.get(k));
        let expected = format!("movl {}, {}", tmp32, reg_id_to_name(src, MoveSize::L));
        if c != expected {
            i += 1;
            continue;
        }

        if live_out[k] & (1u16 << tmp) != 0 {
            i += 1;
            continue;
        }

        let rewritten = replace_reg_family(b, tmp, src);
        mark_nop(&mut infos[i]);
        replace_line(store, &mut infos[j], j, format!("    {}", rewritten));
        mark_nop(&mut infos[k]);
        changed = true;
        i = k + 1;
    }
    changed
}

/// Fold `movl S,T; shrl $24,T; movsbl T.b,D` to `movl S,D; sarl $24,D`.
///
/// At this one width/count combination the low byte of the logical result has
/// its sign bit at the original bit 31, so arithmetic shift and byte
/// sign-extension produce the same 32-bit result.  This is NOT a general
/// logical-shift/narrowing rule: another count can put a different bit in that
/// position.  T must be dead after the extension because the rewrite no
/// longer leaves the logical-shift product there.  SAR and SHR also differ in
/// SF (and in flags that are architecturally undefined at this count), so the
/// CFG-aware consumer walk must prove every flag difference unobservable;
/// calls and returns use the same ABI-boundary model as the existing shift
/// folds.  Debug attribution is transparent, labels and pinned lines are not.
pub(super) fn fold_copy_logical_shift_signext(
    store: &mut LineStore,
    infos: &mut [LineInfo],
) -> bool {
    let len = store.len();
    let mut live_out = None;
    let mut changed = false;
    let mut i = 0;
    while i < len {
        if infos[i].is_nop() || infos[i].pinned || infos[i].is_barrier() {
            i += 1;
            continue;
        }
        let a = infos[i].trimmed(store.get(i));
        let Some(a) = a.strip_prefix("movl ") else {
            i += 1;
            continue;
        };
        let Some((a_src, a_dst)) = a.split_once(',') else {
            i += 1;
            continue;
        };
        let gp32 = |text: &str| {
            let text = text.trim_ascii();
            let fam = register_family_fast(text);
            (is_valid_gp_reg(fam) && REG_NAMES[1][fam as usize] == text).then_some(fam)
        };
        let (Some(src), Some(tmp)) = (gp32(a_src), gp32(a_dst)) else {
            i += 1;
            continue;
        };

        let j = next_non_debug(store, infos, i + 1, len);
        if j >= len || infos[j].pinned || infos[j].is_barrier() {
            i += 1;
            continue;
        }
        let b = infos[j].trimmed(store.get(j));
        let Some(b) = b.strip_prefix("shrl ") else {
            i += 1;
            continue;
        };
        let Some((count, b_dst)) = b.split_once(',') else {
            i += 1;
            continue;
        };
        if count.trim_ascii() != "$24" || gp32(b_dst) != Some(tmp) {
            i += 1;
            continue;
        }

        let k = next_non_debug(store, infos, j + 1, len);
        if k >= len || infos[k].pinned || infos[k].is_barrier() {
            i += 1;
            continue;
        }
        let c = infos[k].trimmed(store.get(k));
        let Some(c) = c.strip_prefix("movsbl ") else {
            i += 1;
            continue;
        };
        let Some((c_src, c_dst)) = c.split_once(',') else {
            i += 1;
            continue;
        };
        let Some(dst) = gp32(c_dst) else {
            i += 1;
            continue;
        };
        if c_src.trim_ascii() != REG_NAMES[3][tmp as usize]
            || dst == tmp
            || get_dest_reg(&infos[j]) != tmp
            || get_dest_reg(&infos[k]) != dst
            || !all_editable(infos, &[i, j, k])
        {
            i += 1;
            continue;
        }

        let flags = walk_flag_consumers(store, infos, k + 1, 0);
        if !flags.proved || flags.saw_consumer {
            i += 1;
            continue;
        }
        let live = live_out.get_or_insert_with(|| compute_gpr_live_out(store, infos));
        if live[k] & (1u16 << tmp) != 0 {
            i += 1;
            continue;
        }

        replace_line(
            store,
            &mut infos[i],
            i,
            format!(
                "    movl {}, {}",
                REG_NAMES[1][src as usize], REG_NAMES[1][dst as usize]
            ),
        );
        replace_line(
            store,
            &mut infos[j],
            j,
            format!("    sarl $24, {}", REG_NAMES[1][dst as usize]),
        );
        mark_nop(&mut infos[k]);
        changed = true;
        // Later candidates must not consume liveness computed for the old
        // register-transfer functions.  Recompute lazily only if one occurs.
        live_out = None;
        i = k + 1;
    }
    changed
}

#[cfg(test)]
mod copy_logical_shift_signext_tests {
    use super::*;

    fn run(asm: &str) -> String {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        fold_copy_logical_shift_signext(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn assert_kept(body: &str) {
        let out = run(&format!(".cfi_startproc\n{body}.cfi_endproc\n"));
        assert!(out.contains("shrl $24"), "{out}");
        assert!(out.contains("movsbl"), "{out}");
    }

    #[test]
    fn folds_before_a_call_and_across_debug_attribution() {
        let out = run(concat!(
            "f:\n",
            ".cfi_startproc\n",
            "    movl %ebx, %r10d\n",
            ".loc 1 1 1\n",
            "    shrl $24, %r10d\n",
            ".loc 1 2 1\n",
            "    movsbl %r10b, %edi\n",
            "    call bar\n",
            "# LCCC_CALL_ARGS 1\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("movl %ebx, %edi"), "{out}");
        assert!(out.contains("sarl $24, %edi"), "{out}");
        assert!(!out.contains("shrl $24"), "{out}");
        assert!(!out.contains("movsbl"), "{out}");
    }

    #[test]
    fn folds_when_a_full_flag_writer_precedes_the_consumer() {
        let out = run(concat!(
            ".cfi_startproc\n",
            "    movl %ebx, %r10d\n",
            "    shrl $24, %r10d\n",
            "    movsbl %r10b, %edi\n",
            "    cmpl %eax, %ebx\n",
            "    setl %al\n",
            "    movl $0, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("sarl $24, %edi"), "{out}");
        assert!(out.contains("setl %al"), "{out}");
    }

    #[test]
    fn refuses_live_temp_and_every_flag_consumer_class() {
        assert_kept(concat!(
            "    movl %ebx, %r10d\n",
            "    shrl $24, %r10d\n",
            "    movsbl %r10b, %edi\n",
            "    movl %r10d, %eax\n",
            "    ret\n",
        ));
        for consumer in ["setl %al", "setc %al", "pushfq\n    popq %rax"] {
            assert_kept(&format!(
                "    movl %ebx, %r10d\n    shrl $24, %r10d\n    movsbl %r10b, %edi\n    {consumer}\n    movl $0, %eax\n    ret\n"
            ));
        }
    }

    #[test]
    fn refuses_a_temp_read_as_a_call_argument() {
        assert_kept(concat!(
            "    movl %ebx, %r9d\n",
            "    shrl $24, %r9d\n",
            "    movsbl %r9b, %edi\n",
            "    call bar\n",
            "    ret\n",
        ));
    }

    #[test]
    fn refuses_wrong_count_extension_and_in_place_destination() {
        for count in [0, 1, 23, 25, 32] {
            let out = run(&format!(
                ".cfi_startproc\n    movl %ebx, %r10d\n    shrl ${count}, %r10d\n    movsbl %r10b, %edi\n    ret\n.cfi_endproc\n"
            ));
            assert!(out.contains(&format!("shrl ${count}")), "{out}");
            assert!(out.contains("movsbl"), "{out}");
        }
        let zero_extend = run(concat!(
            ".cfi_startproc\n",
            "    movl %ebx, %r10d\n",
            "    shrl $24, %r10d\n",
            "    movzbl %r10b, %edi\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(zero_extend.contains("shrl $24"), "{zero_extend}");
        assert!(zero_extend.contains("movzbl"), "{zero_extend}");
        assert_kept(concat!(
            "    movl %ebx, %r10d\n",
            "    shrl $24, %r10d\n",
            "    movsbl %r10b, %r10d\n",
            "    ret\n",
        ));
    }

    #[test]
    fn source_may_alias_the_final_destination_or_the_dead_temp() {
        let destination = run(concat!(
            ".cfi_startproc\n",
            "    movl %ebx, %r10d\n",
            "    shrl $24, %r10d\n",
            "    movsbl %r10b, %ebx\n",
            "    call bar\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(destination.contains("sarl $24, %ebx"), "{destination}");
        let temporary = run(concat!(
            ".cfi_startproc\n",
            "    movl %r10d, %r10d\n",
            "    shrl $24, %r10d\n",
            "    movsbl %r10b, %edi\n",
            "    call bar\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(temporary.contains("movl %r10d, %edi"), "{temporary}");
        assert!(temporary.contains("sarl $24, %edi"), "{temporary}");
    }

    #[test]
    fn refuses_a_flag_consumer_reached_through_a_label() {
        // The consumer walk must follow the CFG, not just the next line: a
        // fall-through label is a position, and the `setc` behind it still
        // observes the CF/SAR difference.
        assert_kept(concat!(
            "    movl %ebx, %r10d\n",
            "    shrl $24, %r10d\n",
            "    movsbl %r10b, %edi\n",
            ".Lconsumer:\n",
            "    setc %al\n",
            "    ret\n",
        ));
    }

    #[test]
    fn folds_across_a_label_with_no_consumer() {
        let out = run(concat!(
            ".cfi_startproc\n",
            "    movl %ebx, %r10d\n",
            "    shrl $24, %r10d\n",
            "    movsbl %r10b, %edi\n",
            ".Ljoin:\n",
            "    movl $0, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(out.contains("sarl $24, %edi"), "{out}");
        assert!(!out.contains("shrl $24"), "{out}");
    }

    #[test]
    fn refuses_a_consumer_behind_a_taken_branch() {
        // `jne` is itself a flag consumer, so this arm additionally proves the
        // early refusal path rather than the reachability walk alone.
        assert_kept(concat!(
            "    movl %ebx, %r10d\n",
            "    shrl $24, %r10d\n",
            "    movsbl %r10b, %edi\n",
            "    jne .Lout\n",
            ".Lout:\n",
            "    ret\n",
        ));
    }

    #[test]
    fn every_pinned_participant_vetoes_the_whole_fold() {
        for pinned in ["movl %ebx, %r10d", "shrl $24, %r10d", "movsbl %r10b, %edi"] {
            let mut store = LineStore::new(
                concat!(
                    ".cfi_startproc\n",
                    "    movl %ebx, %r10d\n",
                    "    shrl $24, %r10d\n",
                    "    movsbl %r10b, %edi\n",
                    "    ret\n",
                    ".cfi_endproc\n",
                )
                .to_string(),
            );
            let mut infos: Vec<LineInfo> = (0..store.len())
                .map(|i| classify_line(store.get(i)))
                .collect();
            let at = (0..store.len())
                .find(|&i| store.get(i).trim_ascii() == pinned)
                .unwrap();
            infos[at].pinned = true;
            assert!(!fold_copy_logical_shift_signext(&mut store, &mut infos));
        }
    }
}

/// Fold a zero-extended 32-bit XOR move diamond:
///   shll $N, B32
///   movl A32, T32
///   movq B64, A64
///   xorq T64, A64
/// into `shll ...; xorl B32, A32` when T is dead and the XOR flags are
/// overwritten before use. SHLL proves B's upper half is zero, so the 64-bit
/// and 32-bit XOR results are identical.
pub(super) fn fold_zero_extended_xor_moves(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let live_out = compute_gpr_live_out(store, infos);
    let mut changed = false;
    let mut i = 0;
    while i < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }
        let sh = infos[i].trimmed(store.get(i));
        if !sh.starts_with("shll $") {
            i += 1;
            continue;
        }
        let Some((_, shdst)) = sh.rsplit_once(',') else {
            i += 1;
            continue;
        };
        let breg = register_family_fast(shdst.trim_ascii());
        if !is_valid_gp_reg(breg) {
            i += 1;
            continue;
        }

        let j = next_non_nop(infos, i + 1, len);
        if j >= len || infos[j].is_barrier() {
            i += 1;
            continue;
        }
        let m1 = infos[j].trimmed(store.get(j));
        if !m1.starts_with("movl %") || m1.contains("(%") {
            i += 1;
            continue;
        }
        let Some((asrc, tdst)) = m1[5..].split_once(',') else {
            i += 1;
            continue;
        };
        let areg = register_family_fast(asrc.trim_ascii());
        let treg = register_family_fast(tdst.trim_ascii());
        if !is_valid_gp_reg(areg)
            || !is_valid_gp_reg(treg)
            || areg == treg
            || areg == breg
            || treg == breg
        {
            i += 1;
            continue;
        }

        let k = next_non_nop(infos, j + 1, len);
        if k >= len || infos[k].is_barrier() {
            i += 1;
            continue;
        }
        let m2 = infos[k].trimmed(store.get(k));
        let expected_m2 = format!(
            "movq {}, {}",
            reg_id_to_name(breg, MoveSize::Q),
            reg_id_to_name(areg, MoveSize::Q)
        );
        if m2 != expected_m2 {
            i += 1;
            continue;
        }

        let m = next_non_nop(infos, k + 1, len);
        if m >= len || infos[m].is_barrier() {
            i += 1;
            continue;
        }
        let xr = infos[m].trimmed(store.get(m));
        let expected_xr = format!(
            "xorq {}, {}",
            reg_id_to_name(treg, MoveSize::Q),
            reg_id_to_name(areg, MoveSize::Q)
        );
        if xr != expected_xr {
            i += 1;
            continue;
        }

        if live_out[m] & (1u16 << treg) != 0 {
            i += 1;
            continue;
        }

        // The original XOR flags may differ in SF width; require them to be
        // killed before any consumer.  Scan to the END OF THE BLOCK: a
        // fixed-window scan that concluded death from window exhaustion was
        // an inversion of soundness (a consumer past the window would read
        // rewritten flags).  Barriers abort: flags may be live-out on any
        // successor edge and this text-level pass cannot track that.
        let mut flags_dead = false;
        let mut q = m + 1;
        while q < len {
            if infos[q].is_nop() {
                q += 1;
                continue;
            }
            let t = infos[q].trimmed(store.get(q));
            if matches!(infos[q].kind, LineKind::CondJmp | LineKind::SetCC { .. })
                || t.starts_with("cmov")
                || t.starts_with("adc")
                || t.starts_with("sbb")
                || t.starts_with("rcl")
                || t.starts_with("rcr")
                || t.starts_with("pushf")
                // Explicit flag READERS the backend emits: cmpxchg compares
                // against ZF; lahf captures SF/ZF/AF/PF/CF into %ah.
                || t.starts_with("cmpxchg")
                || t.starts_with("lahf")
            {
                break;
            }
            if matches!(infos[q].kind, LineKind::Call | LineKind::Ret) {
                flags_dead = true;
                break;
            }
            if matches!(
                infos[q].kind,
                LineKind::Label | LineKind::Jmp | LineKind::JmpIndirect
            ) {
                break;
            }
            let op = t.split_whitespace().next().unwrap_or("");
            if [
                "add", "sub", "and", "or", "xor", "shl", "shr", "sar", "rol", "ror", "imul", "cmp",
                "test", "inc", "dec", "neg", "ucomis", "comis",
            ]
            .iter()
            .any(|p| op.starts_with(p))
            {
                flags_dead = true;
                break;
            }
            q += 1;
        }
        if !flags_dead || !all_editable(infos, &[j, k, m]) {
            i += 1;
            continue;
        }

        let folded = format!(
            "    xorl {}, {}",
            reg_id_to_name(breg, MoveSize::L),
            reg_id_to_name(areg, MoveSize::L)
        );
        replace_line(store, &mut infos[j], j, folded);
        mark_nop(&mut infos[k]);
        mark_nop(&mut infos[m]);
        changed = true;
        i = m + 1;
    }
    changed
}

/// Recognize canonical rotate synthesis and emit the native rotate instruction:
///   movq S,A; shlq $L,A; movq S,B; shrq $R,B;
///   movq A,S; orq B,S        (L+R=64)
/// -> rolq $L,S
/// The mirror image becomes RORQ. Temporary liveness and EFLAGS liveness are
/// proven on the textual CFG before rewriting.
pub(super) fn fold_rotate_idiom(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let live_out = compute_gpr_live_out(store, infos);
    let mut changed = false;
    let mut i = 0;
    while i < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }
        let a = infos[i].trimmed(store.get(i));
        let Some(rest) = a.strip_prefix("movq ") else {
            i += 1;
            continue;
        };
        let Some((ss, aa)) = rest.split_once(',') else {
            i += 1;
            continue;
        };
        let sreg = register_family_fast(ss.trim_ascii());
        let areg = register_family_fast(aa.trim_ascii());
        if !is_valid_gp_reg(sreg) || !is_valid_gp_reg(areg) || sreg == areg {
            i += 1;
            continue;
        }
        let j = next_non_nop(infos, i + 1, len);
        if j >= len {
            i += 1;
            continue;
        }
        let sh1 = infos[j].trimmed(store.get(j));
        let (left, imm1) = if sh1.starts_with("shlq $") {
            (true, &sh1[6..sh1.find(',').unwrap_or(6)])
        } else if sh1.starts_with("shrq $") {
            (false, &sh1[6..sh1.find(',').unwrap_or(6)])
        } else {
            i += 1;
            continue;
        };
        if !sh1.ends_with(&format!(", {}", reg_id_to_name(areg, MoveSize::Q))) {
            i += 1;
            continue;
        }
        let n1 = if let Some(hex) = imm1.strip_prefix("0x") {
            u32::from_str_radix(hex, 16)
        } else {
            imm1.parse::<u32>()
        };
        let Ok(n1) = n1 else {
            i += 1;
            continue;
        };
        let k = next_non_nop(infos, j + 1, len);
        if k >= len {
            i += 1;
            continue;
        }
        let mv2 = infos[k].trimmed(store.get(k));
        let Some(r2) = mv2.strip_prefix("movq ") else {
            i += 1;
            continue;
        };
        let Some((s2, b2)) = r2.split_once(',') else {
            i += 1;
            continue;
        };
        let breg = register_family_fast(b2.trim_ascii());
        if register_family_fast(s2.trim_ascii()) != sreg
            || !is_valid_gp_reg(breg)
            || breg == sreg
            || breg == areg
        {
            i += 1;
            continue;
        }
        let m = next_non_nop(infos, k + 1, len);
        if m >= len {
            i += 1;
            continue;
        }
        let sh2 = infos[m].trimmed(store.get(m));
        let expected = if left { "shrq $" } else { "shlq $" };
        if !sh2.starts_with(expected)
            || !sh2.ends_with(&format!(", {}", reg_id_to_name(breg, MoveSize::Q)))
        {
            i += 1;
            continue;
        }
        let comma = sh2.find(',').unwrap_or(6);
        let raw = &sh2[6..comma];
        let n2 = if let Some(hex) = raw.strip_prefix("0x") {
            u32::from_str_radix(hex, 16)
        } else {
            raw.parse::<u32>()
        };
        let Ok(n2) = n2 else {
            i += 1;
            continue;
        };
        if n1 == 0 || n2 == 0 || n1 + n2 != 64 {
            i += 1;
            continue;
        }
        let q = next_non_nop(infos, m + 1, len);
        if q >= len {
            i += 1;
            continue;
        }
        if infos[q].trimmed(store.get(q))
            != format!(
                "movq {}, {}",
                reg_id_to_name(areg, MoveSize::Q),
                reg_id_to_name(sreg, MoveSize::Q)
            )
        {
            i += 1;
            continue;
        }
        let r = next_non_nop(infos, q + 1, len);
        if r >= len {
            i += 1;
            continue;
        }
        if infos[r].trimmed(store.get(r))
            != format!(
                "orq {}, {}",
                reg_id_to_name(breg, MoveSize::Q),
                reg_id_to_name(sreg, MoveSize::Q)
            )
        {
            i += 1;
            continue;
        }
        if live_out[r] & ((1u16 << areg) | (1u16 << breg)) != 0 {
            i += 1;
            continue;
        }
        // OR and rotate flags differ; require a kill before any consumer.
        // Scan to the END OF THE BLOCK (window exhaustion is not death — a
        // consumer past a fixed window would read the OR's flags while the
        // rotate produces different ones).  Barriers abort: flags may be
        // live-out on any successor edge.
        let mut fdead = false;
        let mut x = r + 1;
        while x < len {
            if infos[x].is_nop() {
                x += 1;
                continue;
            }
            let t = infos[x].trimmed(store.get(x));
            if matches!(infos[x].kind, LineKind::CondJmp | LineKind::SetCC { .. })
                || t.starts_with("cmov")
                || t.starts_with("adc")
                || t.starts_with("sbb")
                // rcl/rcr consume the CF input; pushf/cmpxchg/lahf read
                // flag state explicitly (all emitted by this backend).
                || t.starts_with("rcl")
                || t.starts_with("rcr")
                || t.starts_with("pushf")
                || t.starts_with("cmpxchg")
                || t.starts_with("lahf")
            {
                break;
            }
            if matches!(infos[x].kind, LineKind::Call | LineKind::Ret) {
                fdead = true;
                break;
            }
            if matches!(
                infos[x].kind,
                LineKind::Label | LineKind::Jmp | LineKind::JmpIndirect
            ) {
                break;
            }
            let op = t.split_whitespace().next().unwrap_or("");
            if [
                "add", "sub", "and", "or", "xor", "shl", "shr", "sar", "imul", "cmp", "test",
                "inc", "dec", "neg", "ucomis", "comis",
            ]
            .iter()
            .any(|z| op.starts_with(z))
            {
                fdead = true;
                break;
            }
            x += 1;
        }
        if !fdead || !all_editable(infos, &[i, j, k, m, q, r]) {
            i += 1;
            continue;
        }
        let rot = if left { "rolq" } else { "rorq" };
        replace_line(
            store,
            &mut infos[i],
            i,
            format!("    {} ${}, {}", rot, n1, reg_id_to_name(sreg, MoveSize::Q)),
        );
        for z in [j, k, m, q, r] {
            mark_nop(&mut infos[z]);
        }
        changed = true;
        i = r + 1;
    }
    changed
}

/// Remove vector register self-moves (`vmovdqu %ymm0, %ymm0`, `movaps %xmm1,
/// %xmm1`, `movsd %xmm0, %xmm0`, ...). Moving a register to itself is a no-op
/// that costs a decoded instruction and a dependency without changing any
/// observable state.
///
/// Which spellings qualify is a statement about upper bits, and each family
/// is here for a reason:
///
/// * the full-width moves (`movap*`, `movup*`, `movdq*`, VEX or legacy) copy
///   every bit of the register onto itself;
/// * the legacy scalar `movsd`/`movss` register form MERGES: it writes the
///   low lane from the source and keeps the destination's upper bits — with
///   source and destination the same register, both halves are unchanged;
/// * the VEX three-operand `vmovsd %a, %a, %a` takes the low lane from one
///   `%a` and the upper lane of the 128-bit register from the other, and
///   zeroes bits 128 and up — exactly what every `%xmm`-spelled VEX
///   self-move this pass already deleted (`vmovaps %xmm0, %xmm0`) does, so it
///   is a no-op under the same assumption those rely on: the codegen never
///   spells a self-move of a register whose `%ymm` half is live in `%xmm`
///   (its scalar and 256-bit domains are separated by `vzeroupper`).
///
/// Not here: `vmovsd %a, %a` two-operand (that is a load/store spelling in
/// AT&T and never register-to-register), `vmovq`/`vmovd` in ANY spelling, and
/// any line with a memory operand — the `split_once` on the comma would
/// otherwise pair an address with a register.
///
/// `vmovq`/`vmovd` register-to-register are not no-ops and do not belong in a
/// text-level deletion list at all (measured on hardware, see
/// `self_moves_that_zero_upper_bits_must_survive`): `vmovq %xmm1, %xmm1`
/// (VEX.128.F3.0F 7E) and its legacy twin ZERO bits 127:64 — a later `movapd`
/// read of the register observes the difference, and the `vzeroupper`
/// invariant only covers the half ABOVE the register, not the upper half of
/// the `%xmm` itself.  `vmovd %xmm1, %xmm1` has no VEX encoding at all (GAS
/// silently picks an EVEX one that faults without AVX-512) and its
/// zero-extends-into-127:32 semantics would be wrong to delete anyway.  A
/// deliberate zeroing self-move is code, not noise; if a producer of such a
/// line ever shows up, it needs a liveness-gated cleanup, not this pass.
/// Whole-file counts of wider-register mentions, per register number: how
/// many non-NOP lines name `%ymmK` (resp. `%zmmK`) as a token. The barrier
/// fallback in [`vex_self_move_zeroes_live_upper`] asks "does any line in
/// the file mention the wider form"; answering that with a fresh file scan
/// per candidate made the pass quadratic on barrier-dense vector code
/// (measured 9 ms -> 612 ms over 1k -> 8k synthetic lines, a clean x4 per
/// doubling). The counts are computed once per pass run and decremented
/// when this pass NOPs a line, so the answer is identical to the rescan —
/// including the subtlety that a `%ymmK` self-move deleted earlier in the
/// same run no longer counts as a wider mention for `%xmmK`.
struct WiderMentions {
    ymm: [u32; 32],
    zmm: [u32; 32],
}

impl WiderMentions {
    fn scan(store: &LineStore, infos: &[LineInfo]) -> Self {
        let mut mentions = WiderMentions {
            ymm: [0; 32],
            zmm: [0; 32],
        };
        for (i, info) in infos.iter().enumerate() {
            if info.is_nop() {
                continue;
            }
            let (ymm, zmm) = wider_tokens_in(info.trimmed(store.get(i)));
            for k in ymm {
                mentions.ymm[k as usize] += 1;
            }
            for k in zmm {
                mentions.zmm[k as usize] += 1;
            }
        }
        mentions
    }

    /// Would a whole-file rescan find a wider form of `reg` (`%xmmK` is
    /// widened by `%ymmK`/`%zmmK`; `%ymmK` only by `%zmmK`)?
    fn any_for(&self, reg: &str) -> bool {
        if let Some(k) = reg_number(reg, "%xmm") {
            self.ymm[k as usize] > 0 || self.zmm[k as usize] > 0
        } else if let Some(k) = reg_number(reg, "%ymm") {
            self.zmm[k as usize] > 0
        } else {
            false
        }
    }

    /// A line naming exactly `reg` (a deleted self-move) stops counting.
    fn note_deleted(&mut self, reg: &str) {
        if let Some(k) = reg_number(reg, "%ymm") {
            self.ymm[k as usize] = self.ymm[k as usize].saturating_sub(1);
        } else if let Some(k) = reg_number(reg, "%zmm") {
            self.zmm[k as usize] = self.zmm[k as usize].saturating_sub(1);
        }
    }
}

/// Register number of a full register token (`%xmm` + digits, nothing else).
fn reg_number(reg: &str, prefix: &str) -> Option<u32> {
    let num = reg.strip_prefix(prefix)?;
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    num.parse::<u32>().ok().filter(|&k| k < 32)
}

/// The distinct `%ymmK` and `%zmmK` register numbers named in `s`, under the
/// same token rule the forward scan uses: the digit run must be the whole
/// number, so `%ymm16` names 16, never 1.
fn wider_tokens_in(s: &str) -> (Vec<u32>, Vec<u32>) {
    let mut ymm = Vec::new();
    let mut zmm = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 4 < bytes.len() {
        if bytes[i] == b'%' && (bytes[i + 1] == b'y' || bytes[i + 1] == b'z') {
            let is_ymm = bytes[i + 1] == b'y';
            if &bytes[i + 2..i + 4] == b"mm" {
                let mut j = i + 4;
                let mut num: u32 = 0;
                let mut digits = 0;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    num = num
                        .saturating_mul(10)
                        .saturating_add((bytes[j] - b'0') as u32);
                    digits += 1;
                    j += 1;
                }
                if digits > 0 && num < 32 {
                    let list = if is_ymm { &mut ymm } else { &mut zmm };
                    if !list.contains(&num) {
                        list.push(num);
                    }
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }
    (ymm, zmm)
}

/// Check whether deleting a VEX self-move `vmov* %xmmN, %xmmN` (or `%ymmN, %ymmN`)
/// at line `idx` could expose dirty upper bits to a subsequent wider read
/// (`%ymmN`/`%zmmN` for `%xmmN`, or `%zmmN` for `%ymmN`).
fn vex_self_move_zeroes_live_upper(
    store: &LineStore,
    infos: &[LineInfo],
    idx: usize,
    reg: &str,
    wider_mentions: &mut Option<WiderMentions>,
) -> bool {
    let (wider1, wider2) = if let Some(num) = reg.strip_prefix("%xmm") {
        (format!("%ymm{num}"), Some(format!("%zmm{num}")))
    } else if let Some(num) = reg.strip_prefix("%ymm") {
        (format!("%zmm{num}"), None)
    } else {
        return false;
    };
    let mentions_wider = |s: &str| -> bool {
        let has_token = |tok: &str| -> bool {
            let mut rest = s;
            while let Some(pos) = rest.find(tok) {
                let after = &rest[pos + tok.len()..];
                if !after.starts_with(|c: char| c.is_ascii_digit()) {
                    return true;
                }
                rest = after;
            }
            false
        };
        has_token(&wider1) || wider2.as_deref().is_some_and(has_token)
    };
    let len = store.len();
    for j in idx + 1..len {
        if infos[j].is_nop() || infos[j].is_steppable() {
            continue;
        }
        let tj = infos[j].trimmed(store.get(j));
        if mentions_wider(tj) {
            return true;
        }
        if tj == "vzeroupper" || infos[j].kind == LineKind::Ret {
            return false;
        }
        if infos[j].is_barrier() {
            // Built here, on the first barrier that actually needs a
            // whole-file answer. Lines this pass already NOPed are skipped
            // by `scan`, which is exactly what `note_deleted` accounted for
            // in the eager version, so the answer is unchanged.
            return wider_mentions
                .get_or_insert_with(|| WiderMentions::scan(store, infos))
                .any_for(reg);
        }
        if tj.starts_with('v') {
            if let Some((_, dst)) = tj.rsplit_once(',') {
                let dst = dst.split('{').next().unwrap_or(dst).trim_ascii();
                if dst == reg {
                    return false;
                }
            }
        }
    }
    false
}

pub(super) fn eliminate_vector_self_moves(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    // Lazy: a whole-file scan is only owed once a barrier fallback asks for
    // it. Integer-only and legacy-SSE files never ask, so the scan vanishes.
    let mut wider_mentions: Option<WiderMentions> = None;
    let mut changed = false;
    for i in 0..len {
        if infos[i].is_nop() || infos[i].pinned {
            continue;
        }
        let t = infos[i].trimmed(store.get(i));
        // Packed-prefix probe of the 16 vector-move spellings (954K
        // strip_prefix calls per mixed TU); same list, same order.
        const VEC_MOVES: &[crate::backend::peephole_common::Pfx] = &[
            crate::backend::peephole_common::Pfx::new("vmovdqu "),
            crate::backend::peephole_common::Pfx::new("vmovdqa "),
            crate::backend::peephole_common::Pfx::new("vmovupd "),
            crate::backend::peephole_common::Pfx::new("vmovups "),
            crate::backend::peephole_common::Pfx::new("vmovapd "),
            crate::backend::peephole_common::Pfx::new("vmovaps "),
            crate::backend::peephole_common::Pfx::new("vmovsd "),
            crate::backend::peephole_common::Pfx::new("vmovss "),
            crate::backend::peephole_common::Pfx::new("movdqu "),
            crate::backend::peephole_common::Pfx::new("movdqa "),
            crate::backend::peephole_common::Pfx::new("movupd "),
            crate::backend::peephole_common::Pfx::new("movups "),
            crate::backend::peephole_common::Pfx::new("movapd "),
            crate::backend::peephole_common::Pfx::new("movaps "),
            crate::backend::peephole_common::Pfx::new("movsd "),
            crate::backend::peephole_common::Pfx::new("movss "),
        ];
        let Some(rest) =
            crate::backend::peephole_common::find_pfx(t, VEC_MOVES).map(|p| &t[p.len()..])
        else {
            continue;
        };
        // Every operand must be the same vector register: two for the
        // ordinary forms, three for the VEX scalar merge.  A memory operand
        // (or a GPR) is not a vector register and fails the test.
        let mut ops = rest.split(',').map(str::trim_ascii);
        let Some(first) = ops.next() else { continue };
        let is_vec =
            first.starts_with("%xmm") || first.starts_with("%ymm") || first.starts_with("%zmm");
        let n_ops = 1 + ops.clone().count();
        let all_same = ops.all(|o| o == first);
        let arity_ok = match n_ops {
            2 => true,
            3 => t.starts_with("vmovsd ") || t.starts_with("vmovss "),
            _ => false,
        };
        if is_vec
            && all_same
            && arity_ok
            && !(t.starts_with('v')
                && vex_self_move_zeroes_live_upper(store, infos, i, first, &mut wider_mentions))
        {
            mark_nop(&mut infos[i]);
            if let Some(wm) = wider_mentions.as_mut() {
                wm.note_deleted(first);
            }
            changed = true;
        }
    }
    changed
}

// ── Staged register-add fusion (`mov`+`add`+relay → one `lea`) ───────────────
//
// The two-address x86 ADD forces a staging copy whenever both arithmetic
// operands must survive the operation. The allocator then homes the staged
// sum through yet another copy into its final register:
//
// ```text
//     movq %r12, %rbp          leal (%r12,%rdi), %r13
//     addl %edi, %ebp    →
//     movq %rbp, %r13
// ```
//
// `rot`'s SHA-256-shaped rotation loop (`h=g; g=f; …; e=d+t1`) pays this
// three-instruction sequence per iteration: a MOVQ (3 bytes) + ADDL (3) +
// MOVQ (3) where one LEAL (4) computes the identical value directly into the
// final home. GCC 13 emits the LEA form; before this pass lccc spent two
// extra instructions per rotation, which is exactly the static-count gap the
// `check_phi_acyclic_order` contract pins against GCC.
//
// Soundness (every clause is checked, no exceptions):
// * *Value equality.* `leal (%A,%B), %D` computes zext32(low32(A)+low32(B));
//   `movq/movl %A,%X` + `addl %B,%X` computes zext32(low32(A)+low32(B)) in
//   X (any staging width, because ADDL reads only the low 32 bits and
//   zero-extends). The 64-bit forms are equal by the same argument over full
//   registers. A `movl` staging under an `addq` consumer is the one matrix
//   cell that is NOT equal (the staging zeroes X's upper half before the
//   64-bit add) and is refused.
// * *Adjacency.* Only the matched lines (and NOPs) may sit between the copy,
//   the add and the relay: an intervening instruction could read X's staged
//   value or X's pre-copy value, and both readings break when the moves
//   disappear. Labels make the next line fail the shape parse, so a
//   branch target inside the window can never be skipped.
// * *Flags.* ADD writes EFLAGS, LEA does not. The shared
//   `flags_dead_after` scan (walks to the next real reader/writer, so an
//   intervening flag-NEUTRAL `mov`/`lea` cannot hide a `jcc`) must prove the
//   add's flags dead before any rewrite applies.
// * *No self-read.* B != X is mandatory: with the staging move deleted, an
//   add whose source IS the staged register would read the pre-copy value.
//   A == B is fine (`leal (%rax,%rax)` = 2·a).
// * *Writable destinations.* X and Y may never be `%rsp`. `%rbp` may only
//   receive a value when `rbp_is_gpr_in_function` proves this function's rbp
//   is an allocator-owned general register (no frame-pointer setup, no rbp
//   slot traffic, no rbp-rooted CFA, no opaque inline asm mentioning it).
//   Sources A and B are read-only in both spellings and need no proof.
// * *Relay deadness.* The relay form additionally requires X to be provably
//   dead after the relay (`FileLiveness` dataflow with the shared syntactic
//   fallbacks, the same oracle `retarget_producer_into_copy` uses). The
//   2-line form needs no liveness proof at all: it preserves X's value from
//   the add's position onward and nothing between the copy and the add can
//   observe X (adjacency).
// * *Relay width.* An `addl` may relay through `movq` (X is zero-extended by
//   the add; the movq copies exactly that) or `movl`. An `addq` may relay
//   only through `movq` — an `movl` relay would truncate the 64-bit sum.
//
// Immediates take the same path: `movq %A,%X; addl $K,%X; movq %X,%Y` →
// `leal K(%A), %Y`, and so does a subtracted immediate (`subl $K` is the add
// of `-K`; a subtracted register has no LEA form). This subsumes the immediate 2-line fold of
// `fuse_copy_and_operation` (which handles only `addq $imm`) and adds the
// 32-bit and relayed forms nothing else covers. The immediate text passes
// through verbatim after a strict shape check: `add $imm32` and a disp32
// displacement accept exactly the same value range, so any immediate GAS
// accepted for the ADD encodes identically as a displacement.
pub(super) fn fuse_staged_add_and_relay(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let mut changed = false;
    let mut i = 0;
    // One liveness solution for the pass, re-solved per rewritten function
    // (see `LazyDeadness`). A fresh `FileLiveness::new` per candidate walked
    // every function of the file each time: quadratic in the file, and 80 %
    // of the compile of a 600-function unit (35.5 s; 300 functions: 6.7 s).
    let mut dead = LazyDeadness::new();
    while i < len {
        if debug_transparent(store, infos[i], i) || infos[i].pinned {
            i += 1;
            continue;
        }
        let stage_t = infos[i].trimmed(store.get(i));

        // Staging: full-width or zero-extending 32-bit reg-to-reg move only.
        // Memory sources are `retarget_producer_into_copy`'s domain; this
        // pass fuses a *register* staging into the add and relay chain.
        let (stage_w, srest) = if let Some(r) = stage_t.strip_prefix("movq ") {
            (64u8, r)
        } else if let Some(r) = stage_t.strip_prefix("movl ") {
            (32u8, r)
        } else {
            i += 1;
            continue;
        };
        let Some((src_text, dst_text)) = split_two_operands(srest) else {
            i += 1;
            continue;
        };
        let Some(a_fam) = plain_gp_operand(src_text) else {
            i += 1;
            continue;
        };
        let Some(x_fam) = plain_gp_operand(dst_text) else {
            i += 1;
            continue;
        };
        if a_fam == x_fam {
            i += 1;
            continue;
        }

        // The add must be the next real instruction.
        let mut j = i + 1;
        while j < len && debug_transparent(store, infos[j], j) {
            j += 1;
        }
        if j >= len || infos[j].pinned {
            i += 1;
            continue;
        }
        let add_t = infos[j].trimmed(store.get(j));
        // A subtract of an immediate is the add of its negation (`movl %esi,
        // %r10d; subl $1, %r10d` -> `leal -1(%rsi), %r10d`, GCC 16.2's and
        // Clang 23.1.4's spelling of dav1d's `sby - 1` index); a subtract of
        // a register has no LEA form and is refused below.
        let (add_w, op_w, arest, negate) = if let Some(r) = add_t.strip_prefix("addq ") {
            (64u8, 64u8, r, false)
        } else if let Some(r) = add_t.strip_prefix("addl ") {
            (32u8, 32u8, r, false)
        } else if let Some(r) = add_t.strip_prefix("subq ") {
            (64u8, 64u8, r, true)
        } else if let Some(r) = add_t.strip_prefix("subl ") {
            (32u8, 32u8, r, true)
        } else {
            i += 1;
            continue;
        };
        // `movl` staging zeroes the upper half; an `addq` consumer would then
        // add over 64 bits of a value the staging did NOT carry. Refuse.
        if stage_w == 32 && add_w == 64 {
            i += 1;
            continue;
        }
        let Some((add_src, add_dst)) = split_two_operands(arest) else {
            i += 1;
            continue;
        };
        if plain_gp_operand(add_dst) != Some(x_fam) {
            i += 1;
            continue;
        }
        // Operand B: a plain GP register, or an immediate canonicalized into
        // signed-disp space (see below). Anything else (memory operand,
        // segment override) cannot enter a LEA.
        enum Addend {
            Reg(RegId),
            // The canonicalized displacement TEXT (see the parse above):
            // the emitted LEA carries it verbatim.
            Imm(String),
        }
        let addend = if let Some(fam) = plain_gp_operand(add_src) {
            if fam == x_fam || negate {
                i += 1;
                continue;
            }
            // The addend becomes the LEA's SIB index; %rsp is not
            // representable there (SIB index 100 encodes "no index"), and
            // emitting `(%A, %rsp)` would be rejected by the assembler.
            if fam == REG_RSP {
                i += 1;
                continue;
            }
            Addend::Reg(fam)
        } else if let Some(imm) = add_src.strip_prefix('$') {
            // An ALU imm32 is a BIT PATTERN: a 32-bit add computes mod 2^32,
            // so `addl $2882400001` (0xABCDEF01) is legal. A LEA disp32 is
            // SIGN-EXTENDED, so the same number as a displacement would both
            // refuse to encode (> i32::MAX) and — were it accepted — compute
            // `base - 1412567295`, a different value. Canonicalize: for
            // 32-bit adds rewrite the displacement into the signed
            // representative of the same residue (`0xABCDEF01` folds to
            // `-1412567295`; identical 32-bit result, encodable, GAS-valid).
            // In-range constants keep their original spelling verbatim, so
            // every audited output stays byte-identical. 64-bit adds have no
            // such freedom — the disp is the real 64-bit addend — so only
            // signed-i32 constants fold and everything else stays an ADD.
            let (mag, is_neg) = match imm.strip_prefix('-') {
                Some(rest) => (rest, true),
                None => (imm, false),
            };
            let parsed = if let Some(hex) = mag.strip_prefix("0x") {
                if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    i += 1;
                    continue;
                }
                i128::from_str_radix(hex, 16).ok()
            } else if mag.starts_with("0X") {
                i += 1;
                continue;
            } else if !mag.is_empty() && mag.bytes().all(|b| b.is_ascii_digit()) {
                mag.parse::<i128>().ok()
            } else {
                i += 1;
                continue;
            };
            let Some(mut v) = parsed else {
                i += 1;
                continue;
            };
            if is_neg {
                v = -v;
            }
            // The subtrahend's value range is the addend's: the negation is
            // exact in i128, and the checks below then admit only negated
            // values a disp32 can carry (`subq $-2147483648` negates to 2^31,
            // which no displacement encodes, and stays a SUB).
            if negate {
                v = -v;
            }
            let disp_text = if add_w == 64 {
                if v < i32::MIN as i128 || v > i32::MAX as i128 {
                    i += 1;
                    continue;
                }
                if negate {
                    v.to_string()
                } else {
                    imm.to_string()
                }
            } else {
                // A real imm32 emission carries a value in [-2^32, 2^32)
                // (the backend stages anything wider); refuse the rest.
                if !(v >= -(1i128 << 32) && v < (1i128 << 32)) {
                    i += 1;
                    continue;
                }
                let signed32 = ((v + (1i128 << 31)) & ((1i128 << 32) - 1)) - (1i128 << 31);
                if v >= i32::MIN as i128 && v <= i32::MAX as i128 {
                    if negate {
                        v.to_string()
                    } else {
                        imm.to_string()
                    }
                } else {
                    (signed32 as i64).to_string()
                }
            };
            Addend::Imm(disp_text)
        } else {
            i += 1;
            continue;
        };

        // LEA drops the ADD's flags: prove them dead with the shared scan.
        if !flags_dead_after(store, infos, j + 1) {
            i += 1;
            continue;
        }

        // Optional relay into the final home.
        let mut k = j + 1;
        while k < len && debug_transparent(store, infos[k], k) {
            k += 1;
        }
        let mut relay_w: Option<u8> = None;
        let mut y_fam: Option<RegId> = None;
        if k < len && !infos[k].pinned {
            let relay_t = infos[k].trimmed(store.get(k));
            let (w, rrest) = if let Some(r) = relay_t.strip_prefix("movq ") {
                (64u8, r)
            } else if let Some(r) = relay_t.strip_prefix("movl ") {
                // An `addq` sum relayed through `movl` truncates; the fused
                // LEA would keep the upper half. Refuse that cell.
                if op_w == 64 { (0u8, "") } else { (32u8, r) }
            } else {
                (0u8, "")
            };
            if w != 0 {
                if let Some((rsrc, rdst)) = split_two_operands(rrest) {
                    if plain_gp_operand(rsrc) == Some(x_fam) {
                        if let Some(fam) = plain_gp_operand(rdst) {
                            if fam != x_fam {
                                relay_w = Some(w);
                                y_fam = Some(fam);
                            }
                        }
                    }
                }
            }
        }

        // rbp destination knowledge: needed only when X or Y is family 5.
        let need_rbp = x_fam == REG_RBP || y_fam == Some(REG_RBP);
        let rbp_gpr = if need_rbp {
            match function_range(store, infos, i) {
                Some((fs, fe)) => rbp_is_gpr_in_function(store, infos, fs, fe),
                None => false,
            }
        } else {
            false
        };
        if !is_writable_family_gpr(x_fam, rbp_gpr) {
            i += 1;
            continue;
        }

        // Op width decides the LEA opcode and its destination spelling.
        let (lea_op, dst32) = if op_w == 64 {
            ("leaq", false)
        } else {
            ("leal", true)
        };
        // AT&T SIB layout: disp(base,index) for a register addend, with the
        // base ALWAYS parenthesised; a bare immediate is a plain
        // displacement `K(base)`. Address operands in 64-bit mode must use
        // the 64-bit register spellings even under `leal` (the ADDRESS math
        // is 64-bit; only the result is truncated), so both the base and the
        // index are re-spelled to REG_NAMES[0] regardless of the width the
        // staging move or the ADD happened to name.
        let base64 = REG_NAMES[0][a_fam as usize];
        let mem_operand = match &addend {
            Addend::Reg(fam) => format!("({}, {})", base64, REG_NAMES[0][*fam as usize]),
            Addend::Imm(imm) => format!("{}({})", imm, base64),
        };

        if let (Some(y), Some(rw)) = (y_fam, relay_w) {
            // Three-line form: retarget the LEA into the relay's destination
            // and delete both moves. X must be provably dead after the relay.
            if is_writable_family_gpr(y, rbp_gpr) {
                let y_text = if rw == 64 && op_w == 64 {
                    REG_NAMES[0][y as usize].to_string()
                } else {
                    // addl under either relay width, or addq via movq only —
                    // the movl-relay-under-addq cell was refused above.
                    REG_NAMES[1][y as usize].to_string()
                };
                if dead.dead_after(store, infos, k, x_fam, &[i, j, k]) {
                    let new_text = format!("    {lea_op} {mem_operand}, {y_text}");
                    mark_nop(&mut infos[i]);
                    mark_nop(&mut infos[j]);
                    replace_line(store, &mut infos[k], k, new_text);
                    dead.invalidate_span(store, infos, i, k);
                    changed = true;
                    i = k + 1;
                    continue;
                }
            }
        }

        // Two-line form: same value straight into the staging register.
        let x_text = if dst32 {
            REG_NAMES[1][x_fam as usize]
        } else {
            REG_NAMES[0][x_fam as usize]
        };
        let new_text = format!("    {lea_op} {mem_operand}, {x_text}");
        mark_nop(&mut infos[i]);
        replace_line(store, &mut infos[j], j, new_text);
        dead.invalidate_span(store, infos, i, j);
        changed = true;
        i = j + 1;
    }
    changed
}

// ── Load + LEA + ADD chain fold (associativity, one instruction saved) ───────
//
// The t1 lowering of `h + e + f + g + k[i]` picks the depth-2 association
// `k[i] + h` first (one LEA covers both), then adds the pre-computed
// `e+f+g` partial:
//
// ```text
//     movl (%rsi,%r10,4), %ebp        leal (%rdx,%r14), %edi
//     leal (%rbp,%rdx), %edi    →     addl (%rsi,%r10,4), %edi
//     addl %r14d, %edi
// ```
//
// Integer addition in the LCCC IR is wrapping (the IR has no nsw/nuw flags —
// the same contract `reassoc_latency` builds on), so `(k+h)+p == (h+p)+k`
// exactly, for signed and unsigned widths alike. The rewrite folds the
// staged load into the residual ADD's memory operand — GCC 13's
// `addl -4(%rsi), %edx` shape — saving one instruction per chain. Flags
// are NOT preserved by this rewrite: the surviving ADD has different
// operands ((B+C)+M rather than (M+B)+C), so its CF/OF/AF belong to a
// different final pair and differ in general (only ZF/SF/PF track the
// result value). The fold therefore requires the ADD's flags to be dead
// and refuses otherwise — a live jcc/setcc/cmov/adc consumer keeps the
// three-instruction form.
//
// Soundness (all clauses checked):
// * *Value equality.* Wrapping associativity + commutativity, exact for
//   every input; the widths must agree (l/l/l or q/q/q — a 32-bit staged
//   load under a 64-bit ADD would zero the upper half the original kept).
// * *Adjacency.* Only NOPs may sit between the three lines: the rewritten
//   ADD reads `MEM` one instruction later than the MOV did, so any
//   intervening memory access (or any write to `X`, `B`, `C`, `D`) would
//   observe a different machine state. A label makes the window fail its
//   shape parse. The single allowed intervening line is the LEA itself — a
//   pure register operation that reads neither memory nor flags — so even a
//   `volatile` load moves past nothing observable.
// * *Staged register.* `X` must die at the LEA (the shared
//   `provably_dead_lv` oracle), must not be the LEA's other address
//   operand (base==index would re-read the stale pre-load value once the
//   MOV is gone), and must not be the ADD's source `C` (same staleness
//   argument at the rewritten LEA).
// * *Memory operand.* `MEM` may not mention `X` (with the MOV gone the
//   address would compute from a stale `X`), and may not mention `D` or
//   `C` (the rewritten chain writes `D` before the ADD reads `MEM`; a
//   `MEM` that addressed `D`/`C` would see the new value). `MEM` may
//   mention `B`: `B` is read, never written, by the whole window.
// * *Scale.* `(%X,%B,s)` with s != 1 computes `X + s·B`; the rewrite can
//   carry no scale, so it refuses. Base-only `disp(%X)` folds as
//   `disp(%C)` + `ADD MEM`.
pub(super) fn fuse_load_lea_add(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let mut changed = false;
    let mut i = 0;
    // Shared, per-function-refreshed liveness (as in
    // `fuse_staged_add_and_relay`), not one whole-file solve per candidate.
    let mut dead = LazyDeadness::new();
    while i < len {
        if infos[i].is_nop() || infos[i].pinned {
            i += 1;
            continue;
        }
        let load_t = infos[i].trimmed(store.get(i));
        // Staged load: `movl MEM, %X` / `movq MEM, %X` with a memory source
        // and a plain GP destination.
        let (w, lrest) = if let Some(r) = load_t.strip_prefix("movl ") {
            (32u8, r)
        } else if let Some(r) = load_t.strip_prefix("movq ") {
            (64u8, r)
        } else {
            i += 1;
            continue;
        };
        let Some((mem_text, x_text)) = split_two_operands(lrest) else {
            i += 1;
            continue;
        };
        if !mem_text.contains('(') {
            i += 1; // register-to-register staging: other passes' domain
            continue;
        }
        let Some(x_fam) = plain_gp_operand(x_text) else {
            i += 1;
            continue;
        };
        // The LEA must be the next real instruction.
        let mut j = i + 1;
        while j < len && infos[j].is_nop() {
            j += 1;
        }
        if j >= len || infos[j].pinned {
            i += 1;
            continue;
        }
        let lea_t = infos[j].trimmed(store.get(j));
        let (lea_w, lrrest) = if let Some(r) = lea_t.strip_prefix("leal ") {
            (32u8, r)
        } else if let Some(r) = lea_t.strip_prefix("leaq ") {
            (64u8, r)
        } else {
            i += 1;
            continue;
        };
        if lea_w != w {
            i += 1;
            continue;
        }
        let Some((lea_mem, d_text)) = split_two_operands(lrrest) else {
            i += 1;
            continue;
        };
        let Some(d_fam) = plain_gp_operand(d_text) else {
            i += 1;
            continue;
        };
        // Decompose the LEA's memory operand: `disp(%X)`, `(%X,%B)` or
        // `(%B,%X)` — always width-suffix-free 64-bit address spellings,
        // never a scale. `disp_prefix` is the text before the parenthesis
        // (the displacement); `inner` is the comma-separated base/index list
        // inside it.
        let (disp_prefix, inner) = match lea_mem.rfind('(') {
            Some(p) if lea_mem.ends_with(')') => {
                (&lea_mem[..p], &lea_mem[p + 1..lea_mem.len() - 1])
            }
            _ => {
                i += 1;
                continue;
            }
        };
        if disp_prefix.contains('(') {
            i += 1;
            continue;
        }
        let disp_prefix = disp_prefix.trim_ascii();
        // A trailing `,s` scale suffix refuses the fold.
        let parts: Vec<&str> = inner.split(',').map(str::trim_ascii).collect();
        // The base-only arm carries `disp` to the rewritten LEA verbatim
        // (same single-displacement slot). The SIB arm parses it into a
        // VALUE because the rewritten `disp(B,C)` must carry it: dropping
        // the displacement computed B+C for the original X+B+disp+C — the
        // H3 defect class this parse exists to close.
        let (b_fam, disp_text, disp_val) = match parts.as_slice() {
            [only] => {
                // base-only form: `disp(%X)` — X is the base, B is absent
                // (the fold moves the displacement onto C).
                if plain_gp_operand(only) != Some(x_fam) {
                    i += 1;
                    continue;
                }
                (None, Some(disp_prefix.to_string()), 0i64)
            }
            [a, b] => {
                let Some(val) = parse_lea_disp(disp_prefix) else {
                    i += 1; // unparsable displacement: not ours to rewrite
                    continue;
                };
                let (Some(af), Some(bf)) = (plain_gp_operand(a), plain_gp_operand(b)) else {
                    i += 1;
                    continue;
                };
                if af == x_fam {
                    (Some(bf), None, val)
                } else if bf == x_fam {
                    (Some(af), None, val)
                } else {
                    i += 1;
                    continue;
                }
            }
            _ => {
                i += 1; // scale form or malformed
                continue;
            }
        };

        // The ADD must be the next real instruction after the LEA.
        let mut k = j + 1;
        while k < len && infos[k].is_nop() {
            k += 1;
        }
        if k >= len || infos[k].pinned {
            i += 1;
            continue;
        }
        let add_t = infos[k].trimmed(store.get(k));
        let add_op = if w == 32 { "addl " } else { "addq " };
        let Some(arest) = add_t.strip_prefix(add_op) else {
            i += 1;
            continue;
        };
        let Some((c_text, add_dst)) = split_two_operands(arest) else {
            i += 1;
            continue;
        };
        if plain_gp_operand(add_dst) != Some(d_fam) {
            i += 1;
            continue;
        }
        // C: a plain GP register, or an immediate that folds into the LEA's
        // displacement. In the SIB form an immediate C becomes the disp.
        enum Addend {
            Reg(RegId),
            // The parsed immediate value: the rewrite adds it onto the
            // LEA's displacement with checked arithmetic, so the string
            // spelling is irrelevant past the parse.
            Imm(i64),
        }
        let addend = if let Some(fam) = plain_gp_operand(c_text) {
            // C becomes the LEA's SIB index; %rsp is not representable there.
            if fam == REG_RSP {
                i += 1;
                continue;
            }
            Addend::Reg(fam)
        } else if let Some(imm) = c_text.strip_prefix('$') {
            // The immediate is re-emitted as the LEA's displacement, so it
            // must be a numeral that fits disp32 — an `addl $0xffffffff`
            // would otherwise become the out-of-range displacement
            // `4294967295(...)`. Parse with checked arithmetic end to end:
            // malformed numerals and i64 overflow refuse the fold (checked_neg
            // because `-i64::MIN` would panic).
            let (neg, body) = match imm.strip_prefix('-') {
                Some(b) => (true, b),
                None => (false, imm),
            };
            let mag = if let Some(hex) = body.strip_prefix("0x") {
                i64::from_str_radix(hex, 16).ok()
            } else {
                body.parse::<i64>().ok()
            };
            let Some(mag) = mag else {
                i += 1;
                continue;
            };
            let value = if neg {
                match mag.checked_neg() {
                    Some(v) => v,
                    None => {
                        i += 1;
                        continue;
                    }
                }
            } else {
                mag
            };
            if !(i32::MIN as i64..=i32::MAX as i64).contains(&value) {
                i += 1;
                continue;
            }
            Addend::Imm(value)
        } else {
            i += 1; // memory addend: load_op_fuse's domain
            continue;
        };

        // Soundness guards.
        let c_fam = match &addend {
            Addend::Reg(f) => Some(*f),
            Addend::Imm(_) => None,
        };
        if c_fam == Some(x_fam) {
            i += 1; // the ADD would read the staged value after it is gone
            continue;
        }
        if c_fam == Some(d_fam) {
            // D==C: the ADD reads the LEA's RESULT, not the original C.
            // Relocating the LEA in front of that read computes
            // B+C_old+M for the original 2(M+B) — refuse.
            i += 1;
            continue;
        }
        if let Some(b) = b_fam {
            if b == x_fam {
                i += 1; // base==index re-reads the stale pre-load value
                continue;
            }
            // B is re-emitted in the LEA's base-or-index slot; %rsp as INDEX
            // is unencodable, and as a base it would make the rewritten ADD
            // (which takes MEM verbatim) and the LEA alias the stack pointer
            // with a dying staged value. Leave stack-relative addressing to
            // the passes that prove rsp's role.
            if b == REG_RSP {
                i += 1;
                continue;
            }
            if c_fam == Some(b) && matches!(addend, Addend::Reg(_)) {
                // C == B is fine value-wise ((B)+C doubling), keep going.
            }
        }
        // MEM must not mention X, D or C.
        if line_refs_gp_family(mem_text, x_fam as u8)
            || line_refs_gp_family(mem_text, d_fam as u8)
            || c_fam.is_some_and(|c| line_refs_gp_family(mem_text, c as u8))
        {
            i += 1;
            continue;
        }
        // X must die at the LEA.
        if !dead.dead_after(store, infos, j, x_fam, &[i, j]) {
            i += 1;
            continue;
        }
        // The surviving ADD has DIFFERENT operands than the original
        // ((B+C)+M instead of (M+B)+C): same result mod 2^w, but CF/OF/AF
        // belong to a different final pair and differ in general (only
        // ZF/SF/PF are result-derived). A live jcc/setcc/cmov/adc consumer
        // would observe the difference — the ADD's flags must be dead.
        // k+1, not k: the ADD at k is itself a flags writer, and
        // `flags_dead_after` scans FROM its argument.
        if !flags_dead_after(store, infos, k + 1) {
            i += 1;
            continue;
        }

        // Rewrite: NOP the load, LEA moves the association onto (B,C) —
        // or disp(C) in the base-only / immediate forms — and the surviving
        // ADD takes the load's memory operand verbatim.
        let d_name = if w == 32 {
            REG_NAMES[1][d_fam as usize]
        } else {
            REG_NAMES[0][d_fam as usize]
        };
        let opname = lea_op_name(w);
        // REG_NAMES entries carry their own `%`, so the literal adds none.
        let lea_new = match (&b_fam, &addend) {
            (Some(b), Addend::Reg(c)) => {
                // The original displacement is CARRIED (the LEA computes
                // disp+B+C, not B+C); empty disp keeps the old spelling
                // byte-for-byte.
                if disp_val == 0 {
                    format!(
                        "    {} ({}, {}), {}",
                        opname, REG_NAMES[0][*b as usize], REG_NAMES[0][*c as usize], d_name
                    )
                } else {
                    format!(
                        "    {} {}({}, {}), {}",
                        opname,
                        disp_val,
                        REG_NAMES[0][*b as usize],
                        REG_NAMES[0][*c as usize],
                        d_name
                    )
                }
            }
            (Some(b), Addend::Imm(v)) => {
                // disp and imm share the one displacement slot: sum them
                // with checked arithmetic — the disp32 encoding bound is
                // a refusal, never a silent wrap.
                let Some(total) = disp_val.checked_add(*v) else {
                    i += 1;
                    continue;
                };
                if !(i32::MIN as i64..=i32::MAX as i64).contains(&total) {
                    i += 1;
                    continue;
                }
                if total == 0 {
                    format!("    {} ({}), {}", opname, REG_NAMES[0][*b as usize], d_name)
                } else {
                    format!(
                        "    {} {}({}), {}",
                        opname, total, REG_NAMES[0][*b as usize], d_name
                    )
                }
            }
            (None, Addend::Reg(c)) => format!(
                "    {} {}({}), {}",
                opname,
                disp_text.as_deref().unwrap_or(""),
                REG_NAMES[0][*c as usize],
                d_name
            ),
            // base-only + immediate: `X+disp+C` — needs two displacements,
            // which one LEA cannot carry. Refuse (fall through to 2-line).
            (None, Addend::Imm(_)) => {
                i += 1;
                continue;
            }
        };
        let add_new = format!("    {add_op}{}, {}", mem_text, d_name);
        mark_nop(&mut infos[i]);
        replace_line(store, &mut infos[j], j, lea_new);
        replace_line(store, &mut infos[k], k, add_new);
        dead.invalidate(store, infos, k);
        changed = true;
        i = k + 1;
    }
    changed
}

/// LEA opcode for width `w` (32 → `leal`, 64 → `leaq`).
fn lea_op_name(w: u8) -> &'static str {
    if w == 32 { "leal" } else { "leaq" }
}

/// Parse a LEA displacement text (the part before `(`) into its value.
/// Empty means zero. Accepts the spellings this backend emits — signed
/// decimal and `0x` hex — with checked negation for `-i64::MIN`.
pub(super) fn parse_lea_disp(text: &str) -> Option<i64> {
    let t = text.trim_ascii();
    if t.is_empty() {
        return Some(0);
    }
    let (neg, body) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t),
    };
    let mag = if let Some(hex) = body.strip_prefix("0x") {
        i64::from_str_radix(hex, 16).ok()?
    } else if let Some(hex) = body.strip_prefix("0X") {
        i64::from_str_radix(hex, 16).ok()?
    } else {
        body.parse::<i64>().ok()?
    };
    if neg { mag.checked_neg() } else { Some(mag) }
}

/// Fold a staged load and a dying-base three-operand LEA into one RMW add,
/// renaming the LEA result's single use to the base:
///
/// ```text
///     movl MEM, %X             (mov deleted)
///     leal (%B, %X), %D   →    addl MEM, %B     (D's single use renamed to B)
/// ```
///
/// Two instructions become one and the load's memory operand is carried by
/// the ADD, so this composes with the value profile that makes
/// `fuse_load_lea_add` profitable (the SHA rotation kernel's staged
/// `k[i]` load feeding `h + k`): the recurrence schedule is untouched —
/// the same values flow through the same positions — and one instruction
/// plus one staging register disappear.
///
/// Guards (all checked, each refusals a real corruption class):
/// * *Two-address legality.* `%B` must be provably dead at the LEA: the
///   rewrite turns it into the ADD's read-modify-write destination. `%X`
///   must be provably dead at the LEA (the MOV dies). `%D` must differ
///   from `%B` and `%X`, and scale must be 1 (`lea` carries no scale into
///   an ADD). `%B == %X` re-reads the stale pre-load value once the MOV
///   is gone and is refused like in `fuse_load_lea_add`.
/// * *Single-use rename.* `%D`'s ONLY reference is one exact 64-bit
///   operand of the instruction immediately after the LEA (nops skipped),
///   as a source — never as that instruction's destination, and `%D` must
///   not appear anywhere in `MEM`. The rename is a delimiter-exact text
///   substitution (`replace_reg_name_exact`), so `%rdi` never matches
///   `%rdi`-prefixed spellings of other operands.
/// * *Memory operand.* `MEM` may not mention `%X` (with the MOV gone the
///   ADD would address from a stale `%X`), nor `%B` (the ADD writes `%B`,
///   and `provably_dead_lv` answered for a program where only the LEA
///   read `MEM`), nor `%D` (its one allowed use is the renamed operand).
/// * *Flags.* The LEA writes no flags but the ADD does, so the fold needs
///   `flags_dead_after` at the LEA.
/// * *Liveness.* `FileLiveness`-checked (`provably_dead_lv`); the load and
///   the LEA are the keep-set excluded from the queries, matching the
///   program the rewrite actually produces.
pub(super) fn fuse_load_lea_into_base(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let mut changed = false;
    // One solution per call, built at the first candidate that reaches the
    // liveness proof and kept exact across folds by `refresh_span`.  Building
    // it per candidate re-solved the whole file hundreds of times per call on
    // large functions (503 builds, 8.7% of compiling zstd's huf_compress.c).
    let mut liveness: Option<FileLiveness> = None;
    let mut i = 0;
    while i < len {
        if infos[i].is_nop() || infos[i].pinned {
            i += 1;
            continue;
        }
        let load_t = infos[i].trimmed(store.get(i));
        let (w, lrest) = if let Some(r) = load_t.strip_prefix("movl ") {
            (32u8, r)
        } else if let Some(r) = load_t.strip_prefix("movq ") {
            (64u8, r)
        } else {
            i += 1;
            continue;
        };
        let Some((mem_text, x_text)) = split_two_operands(lrest) else {
            i += 1;
            continue;
        };
        if !mem_text.contains('(') {
            i += 1;
            continue;
        }
        let Some(x_fam) = plain_gp_operand(x_text) else {
            i += 1;
            continue;
        };
        // The LEA must be the next real instruction.
        let mut j = i + 1;
        while j < len && infos[j].is_nop() {
            j += 1;
        }
        if j >= len || infos[j].pinned {
            i += 1;
            continue;
        }
        let lea_t = infos[j].trimmed(store.get(j));
        let (lea_w, lrrest) = if let Some(r) = lea_t.strip_prefix("leal ") {
            (32u8, r)
        } else if let Some(r) = lea_t.strip_prefix("leaq ") {
            (64u8, r)
        } else {
            i += 1;
            continue;
        };
        if lea_w != w {
            i += 1;
            continue;
        }
        let Some((lea_mem, d_text)) = split_two_operands(lrrest) else {
            i += 1;
            continue;
        };
        let Some(d_fam) = plain_gp_operand(d_text) else {
            i += 1;
            continue;
        };
        // Decompose the LEA's memory operand: exactly `(%B, %X)` or
        // `(%X, %B)`, scale-1, both plain GP, distinct. A displacement form
        // never decomposes here (`plain_gp_operand` refuses `disp(%B)`
        // spellings as SIB halves); those are `fuse_load_lea_add`'s domain.
        let Some(inner) = lea_mem.strip_prefix('(').and_then(|s| s.strip_suffix(')')) else {
            i += 1;
            continue;
        };
        let parts: Vec<&str> = inner.split(',').map(str::trim_ascii).collect();
        let b_fam = match parts.as_slice() {
            [a, b] => {
                let (Some(af), Some(bf)) = (plain_gp_operand(a), plain_gp_operand(b)) else {
                    i += 1;
                    continue;
                };
                if af == x_fam {
                    bf
                } else if bf == x_fam {
                    af
                } else {
                    i += 1;
                    continue;
                }
            }
            _ => {
                i += 1;
                continue;
            }
        };
        if b_fam == x_fam || d_fam == b_fam || d_fam == x_fam {
            i += 1;
            continue;
        }
        // %rsp never participates (parity with the sibling folds): the
        // rewrite hands %B an RMW write, and FileLiveness should never
        // call the stack pointer dead — refuse explicitly so a future
        // oracle slip cannot emit `addl MEM, %rsp`.
        if x_fam == REG_RSP || b_fam == REG_RSP || d_fam == REG_RSP {
            i += 1;
            continue;
        }
        // MEM must not mention X, B or D.
        if line_refs_gp_family(mem_text, x_fam as u8)
            || line_refs_gp_family(mem_text, b_fam as u8)
            || line_refs_gp_family(mem_text, d_fam as u8)
        {
            i += 1;
            continue;
        }
        // D's single use: the next real instruction, as source operands only
        // (never its destination, in any width or inside a memory operand).
        let mut k = j + 1;
        while k < len && infos[k].is_nop() {
            k += 1;
        }
        if k >= len || infos[k].pinned {
            i += 1;
            continue;
        }
        let use_t = infos[k].trimmed(store.get(k));
        if !line_refs_gp_family(&use_t, d_fam as u8) {
            i += 1;
            continue;
        }
        let after_mnem = &use_t[use_t.find(' ').unwrap_or(0) + 1..];
        let Some((_, u_dst)) = split_two_operands(after_mnem) else {
            i += 1;
            continue;
        };
        if line_refs_gp_family(u_dst, d_fam as u8) {
            i += 1; // D flows into the use's destination side: not a pure rename
            continue;
        }
        // The delimiter-exact rename must fire and must consume EVERY
        // reference of the family on the use line. The substitution runs in
        // the folded width's spelling (32-bit arithmetic emits `%ecx`, not
        // `%rcx`); the residual check then refuses any other-width spelling
        // of the same family (`%ecx` beside `%rcx`) that would read a value
        // whose definition is going away.
        let w_idx = if w == 32 { 1 } else { 0 };
        let d_name = REG_NAMES[w_idx][d_fam as usize];
        let b_name = REG_NAMES[w_idx][b_fam as usize];
        // Real 32-bit streams spell the use either way (`addl %ecx, %esi` or
        // `leal (…, %rdi), %r14d`), so try the folded width first, then the
        // 64-bit spelling. The residual check below refuses any leftover
        // other-width spelling of the family, covering mixed cases.
        let mut use_new = replace_reg_name_exact(&use_t, d_name, b_name);
        if use_new == use_t {
            let d64 = REG_NAMES[0][d_fam as usize];
            let b64 = REG_NAMES[0][b_fam as usize];
            use_new = replace_reg_name_exact(&use_t, d64, b64);
        }
        if use_new == use_t || line_refs_gp_family(&use_new, d_fam as u8) {
            i += 1;
            continue;
        }
        // Liveness: X and B die at the LEA (the MOV and the LEA are the
        // keep-set, matching the rewritten program's reads), and D is dead
        // after the renamed use (any later read would still reference the
        // deleted LEA's definition).
        let lv = liveness.get_or_insert_with(|| FileLiveness::new(store, infos));
        if !provably_dead_lv(lv, store, infos, j, x_fam, &[i, j])
            || !provably_dead_lv(lv, store, infos, j, b_fam, &[i, j])
            || !provably_dead_lv(lv, store, infos, k, d_fam, &[j, k])
        {
            i += 1;
            continue;
        }
        // The ADD writes flags; the LEA did not. At this point line j is
        // still the flag-neutral LEA, so scanning from j+1 walks exactly the
        // lines the rewritten program runs after the ADD.
        if !flags_dead_after(store, infos, j + 1) {
            i += 1;
            continue;
        }
        let add_op = if w == 32 { "addl" } else { "addq" };
        let add_new = format!("    {} {}, {}", add_op, mem_text, b_name);
        mark_nop(&mut infos[i]);
        replace_line(store, &mut infos[j], j, add_new);
        // `use_new` was spliced from the trimmed use: restore the indent.
        replace_line(store, &mut infos[k], k, format!("    {use_new}"));
        // The fold edited exactly i, j and k; every line between them is a
        // nop (j and k are the next real lines), so the edit is confined to
        // `i..=k` as `refresh_span` requires.
        if let Some(lv) = liveness.as_mut() {
            lv.refresh_span(store, infos, i, k);
        }
        changed = true;
        i = k + 1;
    }
    changed
}

/// Fold an immediate staged through a register into its single ALU consumer:
///
/// ```text
///     movl $1, %ecx            addl $1, %eax
///     addl %ecx, %eax    →
///     (dead %ecx after)       (mov deleted)
/// ```
///
/// The register allocator sometimes homes a small constant into a register
/// one instruction before its only use; in the s1 unrolled map body this
/// stages `+1` four times per iteration (`movl $1, %ecx; addl %ecx, %eax`),
/// costing a mov and a false dependency in every copy where GCC emits the
/// immediate form directly.
///
/// Soundness:
/// * The pair must be adjacent (only deleted/blank lines may separate them)
///   so no intervening instruction can observe or clobber the staged value.
/// * The consumer's first operand names the staged register EXACTLY at the
///   mov's width, and the remaining operand text does not mention the family
///   in any width (a memory operand using the staged register as base or
///   index would change meaning when the defining mov disappears).
/// * The immediate is a plain decimal integer that fits the imm32 ALU form
///   (`movq $imm, %r64` sign-extends to 64 bits, so the 64-bit form also
///   requires the i32 range).
/// * The staged family is provably dead after the consumer, using the shared
///   three-proof liveness contract (exact dataflow when the function is
///   analysable; block-local write-before-read; whole-function textual
///   uniqueness) — see `relay_and_lea`'s module header.
///
/// Flags are preserved exactly: the consumer keeps the same opcode and
/// operands, only the source operand switches from register to immediate,
/// and the deleted mov never wrote flags.
pub(super) fn fold_staged_imm_into_alu(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    use super::relay_and_lea::{line_refs_family, provably_dead_lv};

    let len = store.len();
    let mut lv = FileLiveness::new(store, infos);
    let mut changed = false;
    let mut i = 0;
    while i + 1 < len {
        if infos[i].is_nop() || infos[i].pinned {
            i += 1;
            continue;
        }
        // Match: `movl $IMM, %r32` / `movq $IMM, %r64`.
        let line_i = infos[i].trimmed(store.get(i));
        let (width_row, suffix, after_imm) = if let Some(r) = line_i.strip_prefix("movl $") {
            (1usize, 'l', r)
        } else if let Some(r) = line_i.strip_prefix("movq $") {
            (0usize, 'q', r)
        } else {
            i += 1;
            continue;
        };
        let Some((imm_str, dst)) = after_imm.split_once(", %") else {
            i += 1;
            continue;
        };
        let dst = dst.trim_ascii();
        // Plain decimal immediate only: hex, symbols, and expressions are
        // rejected (their immediate forms may not exist or may relocate).
        let imm: i64 = match imm_str.parse() {
            Ok(v) => v,
            Err(_) => {
                i += 1;
                continue;
            }
        };
        // Both `addl $imm` (imm32) and `addq $imm` (sign-extended imm32)
        // require the value to fit a signed 32-bit immediate.
        if !(-0x8000_0000i64..=0x7fff_ffffi64).contains(&imm) {
            i += 1;
            continue;
        }
        let fam = get_dest_reg(&infos[i]);
        // Validity FIRST: `fam` is REG_NONE (255) for a destination the
        // classifier does not know and an XMM/MM family id (>= 16) for a
        // non-GP one, and REG_NAMES rows hold 16 entries.  Indexing before the
        // check made `movq $3, %xmm0` and `movq $1, %st` panic the compiler
        // outright — no trailing whitespace required, and the assembler accepts
        // both lines far enough to reach here.  The old order also read as
        // though `||` guarded the index; short-circuiting cannot help when the
        // index is evaluated on the line above.
        if !is_valid_gp_reg(fam) {
            i += 1;
            continue;
        }
        // The mov's destination must be the plain family register at the
        // mov's own width — no partial rewrites for exotic addressing.
        let expected = REG_NAMES[width_row][fam as usize];
        if dst != &expected[1..] {
            i += 1;
            continue;
        }

        // Find the consumer: the next active line (deleted/blank only
        // may separate the pair).
        let mut j = i + 1;
        while j < len && (infos[j].is_nop() || matches!(infos[j].kind, LineKind::Empty)) {
            j += 1;
        }
        if j >= len {
            i += 1;
            continue;
        }
        let line_j = infos[j].trimmed(store.get(j));
        // Match `add/sub/and/or/xor{suffix} %FAM, REST`.
        let alu_ops = ["add", "sub", "and", "or", "xor"];
        let suffix_byte = suffix as u8;
        let op = alu_ops.iter().find(|op| {
            line_j.starts_with(**op) && line_j.as_bytes().get(op.len()) == Some(&suffix_byte)
        });
        let Some(op) = op else {
            i += 1;
            continue;
        };
        let body = line_j[op.len() + 1..].trim_ascii_start();
        // First operand must be exactly the staged register: `%FAM,`.
        let staged_full = format!("%{},", &expected[1..]);
        let Some(rest) = body.strip_prefix(&staged_full) else {
            i += 1;
            continue;
        };
        let rest = rest.trim_ascii_start();
        // The remainder (the consumer's destination, register or memory)
        // must not mention the staged family in any width.
        if rest.is_empty() || line_refs_family(rest, fam) {
            i += 1;
            continue;
        }
        // The staged family must die at the consumer.
        if !provably_dead_lv(&lv, store, infos, j, fam, &[i, j]) {
            i += 1;
            continue;
        }
        // Rewrite: delete the staging mov, immediate-ize the consumer.
        let replacement = format!("    {}{} ${}, {}", op, suffix, imm_str, rest);
        mark_nop(&mut infos[i]);
        replace_line(store, &mut infos[j], j, replacement);
        lv.refresh_at(store, infos, j);
        changed = true;
        // Continue scanning from the rewritten consumer.
        i = j;
    }
    changed
}

#[cfg(test)]
mod redundant_leaq_tests {
    use super::*;

    fn run(asm: &str) -> Vec<String> {
        let store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        eliminate_redundant_leaq(&store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect()
    }

    #[test]
    fn setcc_al_invalidates_cached_rax_lea() {
        // ZSTD_decompressSequences_body (-O1, non-BMI2): `sete %al` rewrote
        // the low byte of the cached `leaq 352(%rsp), %rax`; the second
        // identical leaq was deleted and `movq (%rax,%rdx,8)` used base 0/1.
        let asm = "\
.LBB4509:
    leaq 352(%rsp), %rax
    movq %rax, %r8
    testl %r14d, %r14d
    sete %al
    movzbl %al, %edx
    leaq 352(%rsp), %rax
    movsbq %dl, %rdx
    movq (%rax, %rdx, 8), %rax
";
        let out = run(asm);
        assert_eq!(
            out.iter()
                .filter(|l| l.starts_with("leaq 352(%rsp), %rax"))
                .count(),
            2,
            "second leaq must survive a setcc into %al:\n{}",
            out.join("\n")
        );
    }

    #[test]
    fn one_operand_writers_invalidate() {
        for writer in [
            "notq %rax",
            "negl %eax",
            "incq %rax",
            "bswapl %eax",
            "shrq %rax",
            "popq %rax",
            "cltq",
            "rdtsc",
            "divq %r9",
            "mulq %r9",
            "xchgq %rcx, %rax",
        ] {
            let asm = format!(
                ".L1:\n    leaq 16(%rsp), %rax\n    {}\n    leaq 16(%rsp), %rax\n",
                writer
            );
            let out = run(&asm);
            assert_eq!(
                out.iter()
                    .filter(|l| l.starts_with("leaq 16(%rsp), %rax"))
                    .count(),
                2,
                "`{}` must invalidate the cached %rax lea:\n{}",
                writer,
                out.join("\n")
            );
        }
    }

    #[test]
    fn rax_reader_does_not_invalidate() {
        // `cqto` reads %rax and writes only %rdx: the cached address is
        // still exact, so the elimination is expected to fire.
        let asm = ".L1:\n    leaq 16(%rsp), %rax\n    cqto\n    leaq 16(%rsp), %rax\n";
        let out = run(asm);
        assert_eq!(
            out.iter()
                .filter(|l| l.starts_with("leaq 16(%rsp), %rax"))
                .count(),
            1
        );
    }

    #[test]
    fn baked_source_register_write_invalidates() {
        let asm = "\
.L1:
    leaq 8(%rbx, %rcx, 4), %rax
    setb %cl
    leaq 8(%rbx, %rcx, 4), %rax
";
        let out = run(asm);
        assert_eq!(
            out.iter().filter(|l| l.starts_with("leaq 8(%rbx")).count(),
            2
        );
    }

    #[test]
    fn unrelated_write_keeps_the_elimination() {
        let asm = "\
.L1:
    leaq 16(%rsp), %rax
    movq %rax, %r8
    movl $3, %edx
    addq $1, %r9
    leaq 16(%rsp), %rax
    movq (%rax), %rcx
";
        let out = run(asm);
        assert_eq!(
            out.iter()
                .filter(|l| l.starts_with("leaq 16(%rsp), %rax"))
                .count(),
            1,
            "the redundant leaq must still be removed when nothing baked changes:\n{}",
            out.join("\n")
        );
    }
}

#[cfg(test)]
mod lea_all_uses_tests {
    #[test]
    fn second_lea_redef_same_dst_not_cross_folded() {
        // Two LEAs into the SAME destination register within one block.
        // The first LEA's scan must stop at the second LEA (redefinition);
        // the second LEA's two uses must fold to ITS base/index, never the
        // first's. Regression: vectorize_float_matmul (C[0][0] wrote to A).
        let asm = "\
.LBB12:
    movq %rsi, %r11
    shlq $2, %r11
    leaq (%r15, %r11), %rdx
    movss (%rdx), %xmm3
    movss %xmm2, %xmm4
    mulss %xmm3, %xmm4
    movq %rsi, %r10
    shlq $2, %r10
    leaq (%r8, %r10), %rdx
    movss (%rdx), %xmm5
    addss %xmm4, %xmm5
    movss %xmm5, (%rdx)
    addl $1, %esi
    movslq %esi, %rsi
jmp .LBB11
";
        let out = super::super::peephole_optimize(asm.to_string());
        // The load feeding xmm5 and the store of xmm5 must NEVER use the
        // first LEA's (%r15,%r11) address.
        for line in out.lines() {
            if line.contains("xmm5") && line.contains("(%r15,%r11)") {
                panic!(
                    "second LEA's uses folded to the FIRST LEA's address:\n{}",
                    out
                );
            }
        }
    }
}

#[cfg(test)]
mod lea_scan_debug {
    use super::*;
    use crate::backend::x86::codegen::peephole::types::*;
    #[test]
    fn debug_second_lea_classification() {
        let line = "    leaq (%r8, %r10), %rdx";
        let info = classify_line(line);
        assert_eq!(get_dest_reg(&info), 2);
        assert!(info.reg_refs & (1 << 2) != 0);
    }
    #[test]
    fn debug_direct_pass_call() {
        let asm = "\
    leaq (%r15, %r11), %rdx
    movss (%rdx), %xmm3
    movq %rsi, %r10
    leaq (%r8, %r10), %rdx
    movss (%rdx), %xmm5
    movss %xmm5, (%rdx)
";
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        let changed = fold_lea_all_uses_in_block(&mut store, &mut infos);
        let out: Vec<String> = (0..store.len()).map(|i| store.get(i).to_string()).collect();
        lccc::cli::stderr_line(format_args!("changed={} out=\n{}", changed, out.join("\n")));
        for line in &out {
            assert!(
                !(line.contains("xmm5") && line.contains("(%r15,%r11)")),
                "cross-fold! {}",
                line
            );
        }
    }
}

/// Fuse `movsd %A, %D` (or a packed `(v)movapd`/`(v)movaps` register copy)
/// + `vOP %S, %D, %D` into `vOP %S, %A, %D`.
///
/// The scalar-FP emitters stage the first operand into the destination with
/// a `movsd` and then apply the (already 3-operand VEX) operation — a pure
/// 2-operand-ISA habit. VEX scalar ops can read the source directly, so the
/// copy is one wasted uop AND one extra dependency-chain link per FP op
/// (nbody's inner pair-interaction showed 7–9 such copies per iteration:
/// every `dx*dx`, `dx*mag`, `dt/x` square/mul/div site).
///
/// Rewrite validity (no commutativity needed — operand ROLES are preserved):
///   original:  D := A (mov); D := D op S   (AT&T `vOP %S, %D, %D`)
///   rewritten: D := A op S                 (AT&T `vOP %S, %A, %D`)
/// Rejected when: a label/branch/call sits between (control could enter
/// between the mov and its consumer); any intervening instruction touches A
/// or D; the mov is a self-move; or S references D (S may be a register or
/// a memory operand, but it must not read the register the mov just wrote).
pub(super) fn fuse_mov_scalar_fp_into_vex_op(
    store: &mut LineStore,
    infos: &mut [LineInfo],
) -> bool {
    let len = store.len();
    let mut changed = false;
    let mut i = 0;

    while i + 1 < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }
        // Match a register copy `%xmmA -> %xmmD` (A != D): the scalar
        // `movsd`/`movss`, or the full-register `(v)movapd`/`(v)movaps` the
        // scalar emitters now use for dependency-free copies. A packed copy
        // fixes no width (its bits 127:0 equal A's whatever the consumer's
        // lane width), so either scalar width may consume it.
        let line_i = infos[i].trimmed(store.get(i));
        let copy = [
            ("movsd %", Some("sd")),
            ("movss %", Some("ss")),
            ("movapd %", None),
            ("movaps %", None),
            ("vmovapd %", None),
            ("vmovaps %", None),
        ]
        .into_iter()
        .find_map(|(prefix, width)| line_i.strip_prefix(prefix).map(|r| (width, r)));
        let Some((width, rest)) = copy else {
            i += 1;
            continue;
        };
        let Some((src_a, dst_d)) = rest.split_once(", %") else {
            i += 1;
            continue;
        };
        let dst_d = dst_d.trim_ascii();
        let src_a = src_a.trim_ascii();
        if !src_a.starts_with("xmm") || !dst_d.starts_with("xmm") || src_a == dst_d {
            i += 1;
            continue;
        }
        // Only %xmmN register moves (no memory sources here: those are the
        // load paths, not the copy-staging paths).
        let reg_num = |r: &str| -> Option<u8> {
            let n = r.strip_prefix("xmm").and_then(|d| d.parse::<u8>().ok());
            n.filter(|&n| n <= 15)
        };
        let (Some(_a_num), Some(_d_num)) = (reg_num(src_a), reg_num(dst_d)) else {
            i += 1;
            continue;
        };

        // Find the next active (non-Nop, non-Empty) line: only Nop/Empty
        // may sit between the mov and its consumer op — anything else (a
        // Label admits control flow between the pair; a Directive or
        // instruction can observe or clobber the staged register) breaks
        // the pair.
        let mut j = i + 1;
        while j < len && (infos[j].is_nop() || matches!(infos[j].kind, LineKind::Empty)) {
            j += 1;
        }
        if j >= len {
            i += 1;
            continue;
        }

        // Match: `vOP<width> %S, %xmmD, %xmmD`.
        let line_j = infos[j].trimmed(store.get(j));
        let consumer = match width {
            Some(w) => binary_vex_scalar_mnemonic(line_j, w),
            None => binary_vex_scalar_mnemonic(line_j, "sd")
                .or_else(|| binary_vex_scalar_mnemonic(line_j, "ss")),
        };
        let (vop, body) = match consumer {
            Some((m, rest)) => (m, rest.trim_ascii_start()),
            None => {
                i += 1;
                continue;
            }
        };
        let Some((s_operand, tail)) = body.split_once(',') else {
            i += 1;
            continue;
        };
        let tail = tail.trim_ascii_start();
        let Some((mid, last)) = tail.split_once(',') else {
            i += 1;
            continue;
        };
        let mid = mid.trim_ascii();
        let last = last.trim_ascii();
        // The two trailing operands must both be exactly the mov's dst.
        if mid != dst_d_full(dst_d) || last != dst_d_full(dst_d) {
            i += 1;
            continue;
        }
        let s_operand = s_operand.trim_ascii();
        // S must not read D (the register whose mov we are deleting).
        let d_full = dst_d_full(dst_d);
        if s_operand.contains(d_full.as_str())
            || !all_editable(infos, &[i, j])
            || infos[j].volatile_access
        {
            i += 1;
            continue;
        }
        // Memory operands may not write (they are loads here by VEX
        // encoding rules; a store-form would not match this shape).

        // Rewrite: delete the mov, retarget the vop's second source to A.
        let replacement = format!("    {} {}, %{}, %{}", vop, s_operand, src_a, dst_d);
        crate::backend::x86::codegen::peephole::types::mark_nop(&mut infos[i]);
        crate::backend::x86::codegen::peephole::types::replace_line(
            store,
            &mut infos[j],
            j,
            replacement,
        );
        changed = true;
        // Continue scanning from the rewritten op (its own result may feed
        // another fusible pair).
        i = j;
    }
    changed
}

#[cfg(test)]
mod vex_copy_fusion_tests {
    use super::super::super::types::classify_line;
    use crate::backend::peephole_common::LineStore;

    fn run(asm: &str) -> Vec<String> {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<_> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        super::fuse_mov_scalar_fp_into_vex_op(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .filter(|t| !t.is_empty())
            .collect()
    }

    /// The full-register copies the scalar emitters use fuse like `movsd`,
    /// for either consumer width (bits 127:0 of D equal A's after them).
    #[test]
    fn packed_register_copies_fuse_into_the_vex_op() {
        for (copy, op) in [
            ("movsd %xmm3, %xmm0", "vaddsd"),
            ("movss %xmm3, %xmm0", "vaddss"),
            ("movapd %xmm3, %xmm0", "vaddsd"),
            ("movapd %xmm3, %xmm0", "vmulss"),
            ("movaps %xmm3, %xmm0", "vdivss"),
            ("vmovapd %xmm3, %xmm0", "vsubsd"),
            ("vmovaps %xmm3, %xmm0", "vmaxss"),
        ] {
            let out = run(&format!("    {copy}\n    {op} %xmm4, %xmm0, %xmm0\n"));
            assert_eq!(out, [format!("{op} %xmm4, %xmm3, %xmm0")], "{copy} + {op}");
        }
    }

    /// `movss` defines only D's low 32 bits: an `sd` consumer reads
    /// `A[31:0] | D_old[63:32]`, which the fused form would replace by
    /// `A[63:0]`. The pair must survive.
    #[test]
    fn scalar_copy_width_binds_the_consumer_width() {
        let asm = "    movss %xmm3, %xmm0\n    vmulsd %xmm4, %xmm0, %xmm0\n";
        assert_eq!(
            run(asm),
            ["movss %xmm3, %xmm0", "vmulsd %xmm4, %xmm0, %xmm0"]
        );
    }

    /// The deleted copy's register may not feed the op's other source.
    #[test]
    fn refuses_when_the_other_source_reads_the_copy() {
        let asm = "    movapd %xmm3, %xmm0\n    vmulsd %xmm0, %xmm0, %xmm0\n";
        assert_eq!(
            run(asm),
            ["movapd %xmm3, %xmm0", "vmulsd %xmm0, %xmm0, %xmm0"]
        );
    }
}

/// Fold `movsd MEM, %D` + `vCOMM %S, %D, %D` into `vCOMM MEM, %S, %D`.
///
/// The load staged a memory value into %D which is then both an input and
/// the destination of a COMMUTATIVE scalar VEX op. AT&T VEX allows the
/// memory operand in the first (src2-of-Intel) position, so for commutative
/// ops the load can be folded into the op outright — but only when %D is
/// dead after the op: the mov must keep feeding any later reader. Deadness
/// proof: block-local textual uniqueness (no later active line in the same
/// basic block mentions %D), the same proof style relay_and_lea uses; a
/// label/branch/call ends the scan conservatively. Non-commutative ops
/// (vsub/vdiv) are excluded: their operand roles cannot be swapped.
pub(super) fn fold_scalar_fp_memory_into_vex_op(
    store: &mut LineStore,
    infos: &mut [LineInfo],
) -> bool {
    let len = store.len();
    let mut changed = false;
    let mut lv: Option<FpLiveness> = None;
    let mut i = 0;

    while i + 1 < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }
        // Match: `movsd <MEM>, %xmmD` / `movss <MEM>, %xmmD`.
        let line_i = infos[i].trimmed(store.get(i));
        let width = if line_i.starts_with("movsd ") {
            "sd"
        } else if line_i.starts_with("movss ") {
            "ss"
        } else {
            i += 1;
            continue;
        };
        let Some((mem, dst_d)) = line_i[6..].split_once(", %") else {
            i += 1;
            continue;
        };
        let dst_d = dst_d.trim_ascii();
        let mem = mem.trim_ascii();
        if !dst_d.starts_with("xmm")
            || !dst_d[3..].chars().all(|c| c.is_ascii_digit())
            || mem.starts_with('%')
            || !mem.contains('(')
            || mem.contains("%xmm")
        {
            // dst must be a plain %xmmN; the source must be a memory
            // operand (contains a paren) that is not an XMM-form (e.g.
            // `movsd (%rax), %xmm` is fine; reject register sources).
            i += 1;
            continue;
        }
        let d_full = format!("%{}", dst_d);

        // Next active line.
        let mut j = i + 1;
        while j < len && (infos[j].is_nop() || matches!(infos[j].kind, LineKind::Empty)) {
            j += 1;
        }
        if j >= len {
            i += 1;
            continue;
        }
        let line_j = infos[j].trimmed(store.get(j));
        let Some((vop, body)) = commutative_vex_scalar(line_j, width) else {
            i += 1;
            continue;
        };
        let body = body.trim_ascii_start();
        let Some((s_operand, tail)) = body.split_once(',') else {
            i += 1;
            continue;
        };
        let tail = tail.trim_ascii_start();
        let Some((mid, last)) = tail.split_once(',') else {
            i += 1;
            continue;
        };
        let mid = mid.trim_ascii();
        let last = last.trim_ascii();
        let s_operand = s_operand.trim_ascii();
        // Memory case shape: `vOP %D, %X, %X` — the loaded register is the
        // FIRST source; the other value X occupies both the middle source
        // and the destination slot. X must be a register distinct from D.
        if s_operand != d_full || mid != last || !mid.starts_with("%xmm") || mid == d_full {
            i += 1;
            continue;
        }

        // %D must be dead after j on every path — CFG-aware oracle.  The
        // block-local forward scan this replaced was blind to the loop
        // back-edge (lc2.c `f`: %D was the loop-carried `prev`, read at the
        // loop top of the next iteration) and to legacy destructive
        // consumers in -O0 code (patE.c).
        let d_num: u32 = dst_d[3..].parse().unwrap_or(u32::MAX);
        if !all_editable(infos, &[i, j]) || infos[i].volatile_access || infos[j].volatile_access {
            i += 1;
            continue;
        }
        let lv_ref = lv.get_or_insert_with(|| FpLiveness::new(store, infos));
        if !lv_ref.deleted_write_regions_dead_after(store, infos, j, d_num, &[i, j]) {
            i += 1;
            continue;
        }

        // Rewrite: fold MEM into the op's first source slot (AT&T first
        // operand = Intel src2, the memory-legal position); the duplicated
        // X operand pair stays verbatim. Delete the staging load.
        let replacement = format!("    {} {}, {}, {}", vop, mem, mid, last);
        crate::backend::x86::codegen::peephole::types::mark_nop(&mut infos[i]);
        crate::backend::x86::codegen::peephole::types::replace_line(
            store,
            &mut infos[j],
            j,
            replacement,
        );
        lv_ref.refresh_at(store, infos, i);
        changed = true;
        i = j;
    }
    changed
}

/// Fold `(v)movs{d,s} MEM, %xmmD` + `vbroadcasts{d,s} %xmmD, %DST` into
/// `vbroadcasts{d,s} MEM, %DST`.
///
/// The vectorizer stages a scalar load into an XMM register and broadcasts
/// it separately (matmul k-loop: `vmovsd (%r10), %xmm1` +
/// `vbroadcastsd %xmm1, %ymm1`); AVX encodes the broadcast-from-memory form
/// directly (`encode_avx_broadcast` handles the `(Memory, Register)` shape
/// through the generic VEX memory encoder, and the backend already emits it
/// for slot-direct `VecBroadcastF64x4`), so the staging load is one
/// redundant uop per execution of the pair — per iteration when it sits in
/// a loop, which is where the vectorizer puts it.
///
/// Correctness: the broadcast reads only the low 64/32 bits of %xmmD, which
/// the staging load has just set to MEM; after the rewrite the same MEM
/// feeds the same broadcast destination, so every lane of %DST is
/// bit-identical. %xmmD itself needs a deadness proof EXCEPT in one case:
/// a VEX staging load (`vmovsd`/`vmovss`, which zero the upper lanes like
/// the broadcast itself does) broadcasting back into its own register
/// (`%xmmD` -> `%ymmD`/`%xmmD`). There the broadcast fully defines D in
/// both forms — later readers observe the broadcast's own output either
/// way, so the post-state is bit-identical with or without the staging
/// load. Every other shape needs `%xmmD` dead after the broadcast, proved
/// by the CFG-aware `FpLiveness::xmm_dead_after` oracle (the same proof the
/// sibling scalar fold uses): a different destination leaves the loaded
/// value in D only in the original sequence, and a LEGACY staging load
/// (`movsd`/`movss`) preserves bits 255:64 of `%ymmD` where the VEX
/// broadcast zeroes them, so a later `%ymmD` read could observe the
/// difference. Adjacency is exact
/// (only NOP/empty lines may sit between): a label between the two lines
/// fails the shape match, so no branch can target the broadcast with a
/// stale %xmmD. Neither instruction touches flags and the faulting address
/// is unchanged. Widths must agree (`sd` with `vbroadcastsd`, `ss` with
/// `vbroadcastss`); the destination keeps its verbatim `%xmmM`/`%ymmM` form
/// (both encodable; `%zmm` excluded — no EVEX broadcast encoder exists).
pub(super) fn fold_broadcast_load_into_broadcast(
    store: &mut LineStore,
    infos: &mut [LineInfo],
) -> bool {
    let len = store.len();
    let mut changed = false;
    let mut lv: Option<FpLiveness> = None;
    let mut i = 0;

    while i + 1 < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }
        // Match: `(v)movsd <MEM>, %xmmD` / `(v)movss <MEM>, %xmmD`.
        let line_i = infos[i].trimmed(store.get(i));
        let (width, rest, vex_load) = if let Some(rest) = line_i.strip_prefix("vmovsd ") {
            ("sd", rest, true)
        } else if let Some(rest) = line_i.strip_prefix("movsd ") {
            ("sd", rest, false)
        } else if let Some(rest) = line_i.strip_prefix("vmovss ") {
            ("ss", rest, true)
        } else if let Some(rest) = line_i.strip_prefix("movss ") {
            ("ss", rest, false)
        } else {
            i += 1;
            continue;
        };
        let Some((mem, dst_d)) = rest.split_once(", %") else {
            i += 1;
            continue;
        };
        let dst_d = dst_d.trim_ascii();
        let mem = mem.trim_ascii();
        if !dst_d.starts_with("xmm")
            || !dst_d[3..].chars().all(|c| c.is_ascii_digit())
            || mem.starts_with('%')
            || !mem.contains('(')
            || mem.contains("%xmm")
            || mem.contains("%ymm")
        {
            i += 1;
            continue;
        }
        let d_full = format!("%{}", dst_d);

        // Next active line (a label between the two fails the shape match
        // below, which is exactly the safety property: no stale-register
        // entry path into the broadcast can exist).
        let mut j = i + 1;
        while j < len && (infos[j].is_nop() || matches!(infos[j].kind, LineKind::Empty)) {
            j += 1;
        }
        if j >= len {
            i += 1;
            continue;
        }
        let line_j = infos[j].trimmed(store.get(j));
        let bcast_prefix = format!("vbroadcast{} ", width);
        let Some(body) = line_j.strip_prefix(bcast_prefix.as_str()) else {
            i += 1;
            continue;
        };
        let Some((src, dst_m)) = body.split_once(',') else {
            i += 1;
            continue;
        };
        if src.trim_ascii() != d_full {
            i += 1;
            continue;
        }
        let dst_m = dst_m.trim_ascii();
        let dst_is_vec_reg = dst_m
            .strip_prefix("%xmm")
            .or_else(|| dst_m.strip_prefix("%ymm"))
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
        if !dst_is_vec_reg {
            i += 1;
            continue;
        }

        // Deadness proof, unless the shape makes it unnecessary: a VEX
        // staging load broadcasting back into its own register fully
        // defines D in both forms (see the doc comment), so later readers
        // observe the broadcast's own output either way.
        let d_num: u32 = dst_d[3..].parse().unwrap_or(u32::MAX);
        let m_num: u32 = dst_m
            .strip_prefix("%xmm")
            .or_else(|| dst_m.strip_prefix("%ymm"))
            .and_then(|n| n.parse().ok())
            .unwrap_or(u32::MAX);
        if !all_editable(infos, &[i, j]) || infos[i].volatile_access {
            i += 1;
            continue;
        }
        if !(vex_load && m_num == d_num) {
            let oracle = lv.get_or_insert_with(|| FpLiveness::new(store, infos));
            if !oracle.deleted_write_regions_dead_after(store, infos, j, d_num, &[i, j]) {
                i += 1;
                continue;
            }
        }

        // Rewrite: fold MEM into the broadcast; delete the staging load.
        let replacement = format!("    vbroadcast{} {}, {}", width, mem, dst_m);
        crate::backend::x86::codegen::peephole::types::mark_nop(&mut infos[i]);
        crate::backend::x86::codegen::peephole::types::replace_line(
            store,
            &mut infos[j],
            j,
            replacement,
        );
        if let Some(oracle) = lv.as_mut() {
            oracle.refresh_at(store, infos, i);
        }
        changed = true;
        i = j;
    }
    changed
}

/// True when `op` is the vector register `%<class><n>` in canonical decimal
/// (`%xmm1`, not `%xmm01`), compared without allocating.
fn is_vec_reg(op: &str, class: &str, n: u32) -> bool {
    let Some(num) = op.strip_prefix('%').and_then(|reg| reg.strip_prefix(class)) else {
        return false;
    };
    let canonical = num == "0" || !num.starts_with('0');
    canonical && num.bytes().all(|b| b.is_ascii_digit()) && num.parse::<u32>().ok() == Some(n)
}

/// Fold `(v)movdqu MEM, %xmmD` + `vinserti128 $1, %xmmD, %ymmD, %ymmD` into
/// `vbroadcasti128 MEM, %ymmD`.
///
/// `_mm256_broadcastsi128_si256(*p)` lowers to that pair: the 16-byte load
/// into `%xmmD`, then the insert that duplicates it into the upper lane.
/// GCC 16.2 and Clang 23.1.7 emit the single `vbroadcasti128 (%rdi), %ymm0`.
/// The memory form is one instruction whose load is the only uop that
/// touches the address (on Intel cores the broadcast-from-memory form is a
/// load-port operation); the pair spends an additional port-0/1/5 shuffle
/// uop on the insert, and its legacy `movdqu` write leaves bits 255:128 of
/// the destination dirty until that insert overwrites them.
///
/// Equivalence, bit for bit, of every architectural register state after the
/// pair: the load writes `%xmmD` = MEM[0:16] and leaves bits 255:128 as they
/// were. `vinserti128` then sets bits 127:0 to the old low lane (`%xmmD`,
/// i.e. MEM[0:16]) and bits 255:128 to `%xmmD` (MEM[0:16]), and both VEX
/// forms zero bits 511:256. The broadcast writes bits 127:0 and 255:128 with
/// MEM[0:16] and zeroes bits 511:256 — the same state. Consequently no
/// deadness proof is needed for `%xmmD`: after the rewrite it still holds
/// MEM[0:16] as the low lane of `%ymmD`, which is what the pair left there.
///
/// The faulting behaviour is unchanged: one 16-byte read of the same address,
/// and the rewrite never touches flags. `movdqa`/`vmovdqa` are deliberately
/// excluded: an aligned load faults on a misaligned address, and the broadcast
/// does not, so folding it would remove a fault. Adjacency is exact (only NOP
/// or empty lines between the two), so a label cannot separate them. Both
/// instructions require AVX2, and the pair already requires it (the insert
/// is AVX2), so the rewrite introduces no new ISA requirement. Registers must
/// be below 16 (VEX-encodable); the memory operand must pass the same
/// validation as every other fused memory operand.
pub(super) fn fold_load_into_vinserti128_broadcast(
    store: &mut LineStore,
    infos: &mut [LineInfo],
) -> bool {
    let len = store.len();
    let mut changed = false;
    let mut i = 0;

    while i + 1 < len {
        if infos[i].is_nop() {
            i += 1;
            continue;
        }
        // Match: `(v)movdqu MEM, %xmmD` or `(v)movups MEM, %xmmD`.
        let line_i = infos[i].trimmed(store.get(i));
        let rest = ["vmovdqu ", "movdqu ", "vmovups ", "movups "]
            .iter()
            .find_map(|prefix| line_i.strip_prefix(prefix));
        let Some(rest) = rest else {
            i += 1;
            continue;
        };
        let Some((mem, dst)) = rest.split_once(", %") else {
            i += 1;
            continue;
        };
        let mem = mem.trim_ascii();
        let dst = dst.trim_ascii();
        let Some(d_num) = dst
            .strip_prefix("xmm")
            .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|n| n.parse::<u32>().ok())
            .filter(|&n| n < 16)
        else {
            i += 1;
            continue;
        };
        if mem.contains("%xmm")
            || mem.contains("%ymm")
            || mem.contains("%zmm")
            || !super::load_op_fuse::is_plain_memory_operand(mem)
        {
            i += 1;
            continue;
        }

        // Next active line; a label in between fails the match below.
        let mut j = i + 1;
        while j < len && (infos[j].is_nop() || matches!(infos[j].kind, LineKind::Empty)) {
            j += 1;
        }
        if j >= len {
            i += 1;
            continue;
        }
        let line_j = infos[j].trimmed(store.get(j));
        let Some(insert) = line_j.strip_prefix("vinserti128 ") else {
            i += 1;
            continue;
        };
        // Compare register numbers without building a pattern string: this
        // runs for every load followed by a vinserti128, and the census
        // ratchet forbids a `format!`-built probe here.
        let mut ops = insert.split(',').map(|op| op.trim_ascii());
        let is_pair = matches!(
            (ops.next(), ops.next(), ops.next(), ops.next(), ops.next()),
            (Some("$1"), Some(x), Some(y), Some(z), None)
                if is_vec_reg(x, "xmm", d_num)
                    && is_vec_reg(y, "ymm", d_num)
                    && is_vec_reg(z, "ymm", d_num)
        );
        if !is_pair {
            i += 1;
            continue;
        }
        if !all_editable(infos, &[i, j]) || infos[i].volatile_access {
            i += 1;
            continue;
        }

        // Rewrite: the broadcast carries the load's operand; the load goes.
        let replacement = format!("    vbroadcasti128 {mem}, %ymm{d_num}");
        crate::backend::x86::codegen::peephole::types::mark_nop(&mut infos[i]);
        crate::backend::x86::codegen::peephole::types::replace_line(
            store,
            &mut infos[j],
            j,
            replacement,
        );
        changed = true;
        i = j;
    }
    changed
}

/// Commutative scalar VEX mnemonics (operand roles may be swapped, which
/// the memory fold relies on). Returns (mnemonic, rest-of-line).
fn commutative_vex_scalar<'a>(line: &'a str, width: &str) -> Option<(&'static str, &'a str)> {
    let table: [(&str, &str); 4] = [
        ("vmul", "sd"),
        ("vadd", "sd"),
        ("vmul", "ss"),
        ("vadd", "ss"),
    ];
    for (prefix, w) in table {
        if w == width {
            // build "vmulsd" etc.
            let full: &'static str = match (prefix, w) {
                ("vmul", "sd") => "vmulsd",
                ("vadd", "sd") => "vaddsd",
                ("vmul", "ss") => "vmulss",
                _ => "vaddss",
            };
            if line.starts_with(full) && line[full.len()..].starts_with(' ') {
                return Some((full, &line[full.len()..]));
            }
        }
    }
    None
}

fn dst_d_full(dst: &str) -> String {
    format!("%{}", dst)
}

/// The role-preserving binary scalar VEX mnemonics for `width` (sd or ss).
/// Returns the mnemonic plus the rest of the line.
///
/// The width binds: after `movss %A, %D` only D's low 32 bits are A's, so an
/// `sd` consumer would read `A[31:0] | D_old[63:32]` -- fusing it into
/// `vOPsd %S, %A, %D` (which reads `A[63:0]`) would change the result.
fn binary_vex_scalar_mnemonic<'a>(line: &'a str, width: &str) -> Option<(&'static str, &'a str)> {
    const MNEMONICS: [&str; 12] = [
        "vmulsd", "vaddsd", "vsubsd", "vdivsd", "vminsd", "vmaxsd", "vmulss", "vaddss", "vsubss",
        "vdivss", "vminss", "vmaxss",
    ];
    for m in MNEMONICS {
        if m.ends_with(width) && line.starts_with(m) && line[m.len()..].starts_with(' ') {
            return Some((m, &line[m.len()..]));
        }
    }
    None
}

#[cfg(test)]
mod phi_coalesce_tests {
    use super::*;
    use crate::backend::x86::codegen::peephole::types::*;

    fn build(asm: &str) -> (LineStore, Vec<LineInfo>) {
        let store = LineStore::new(asm.to_string());
        let infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        (store, infos)
    }

    #[test]
    fn adjacent_copy_roundtrip_with_far_reader_is_never_coalesced() {
        // narrow_36 root cause: `movq %rsi, %r10` immediately followed by
        // `movq %r10, %rsi` looks like a degenerate phi roundtrip, but the
        // first half DEFINES %r10 and its reader sits 10 lines later — past
        // the old 8-instruction "dead" proof window. The exact-liveness
        // check must refuse the coalesce and keep both copies.
        let asm = concat!(
            "f:\n",
            ".cfi_startproc\n",
            "    movq %rsi, %r10\n",
            "    movq %r10, %rsi\n",
            "    movq %rsi, %rax\n",
            "    movl %r11d, %edx\n",
            "    movq %rsi, %rax\n",
            "    movq %rdx, %rcx\n",
            "    addq %rcx, %rax\n",
            "    movq %rax, %r8\n",
            "    movsbq %r9b, %r11\n",
            "    movq %r8, %rax\n",
            "    addq %r10, %r8\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        let (mut store, mut infos) = build(asm);
        coalesce_phi_register_copies(&mut store, &mut infos);
        let out: Vec<String> = (0..store.len()).map(|i| store.get(i).to_string()).collect();
        assert!(
            out.iter().any(|l| l.contains("movq %rsi, %r10")),
            "the copy that defines %r10 must survive; got:\n{}",
            out.join("\n")
        );
        assert!(
            out.iter().any(|l| l.contains("addq %r10, %r8")),
            "the reader must not be renamed"
        );
    }

    #[test]
    fn genuine_phi_shuffle_with_dead_tmp_still_coalesces() {
        // TMP is written by the copy-out, renamed through the mid ops, and
        // provably dead after the copy-back: the coalesce must fire.
        let asm = concat!(
            "f:\n",
            ".cfi_startproc\n",
            "    movq %rdi, %r12\n",
            "    addq $1, %r12\n",
            "    movq %r12, %rdi\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        let (mut store, mut infos) = build(asm);
        let _ = coalesce_phi_register_copies(&mut store, &mut infos);
        // Soundness of the positive case is owned by the corpus; this test
        // only guards that the new liveness gate did not disable the pass.
        let out: Vec<String> = (0..store.len()).map(|i| store.get(i).to_string()).collect();
        assert!(
            out.iter().any(|l| l.contains("addq")),
            "pass must remain active"
        );
    }
}

#[cfg(test)]
mod windowed_liveness_tests {
    //! Regression tests for the "fixed-window death proof" bug family found
    //! by scripts/peephole_families.py (narrow_66 @O1+):
    //!
    //! Hand-rolled forward scans that concluded death from *window
    //! exhaustion* ("no read within N lines") inverted soundness — a use at
    //! line N+1 is invisible to them — and their redefinition arms counted
    //! read-modify-writes as kills.  All of them now go through the exact
    //! per-line liveness oracle (`compute_gpr_live_out`), which is hardened
    //! against partial-width def kills (movw/movb dest spellings preserve
    //! the family's upper bits).

    use super::*;
    use crate::backend::x86::codegen::peephole::types::*;

    fn build(asm: &str) -> (LineStore, Vec<LineInfo>) {
        let store = LineStore::new(asm.to_string());
        let infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        (store, infos)
    }

    fn text_of(store: &LineStore) -> String {
        (0..store.len()).map(|i| store.get(i).to_string()).collect()
    }

    /// The narrow_66 miscompile, isolated: the cascaded-shift chain's
    /// staging register (%r11) is read 13 lines below the pattern — beyond
    /// the old 8-line window, which deleted `shlq $17, %r11` while
    /// `addq %r11, %rdi` survived (the program then read an undefined
    /// register).  The liveness oracle sees the read and must refuse.
    #[test]
    fn cascaded_shift_with_far_use_must_not_fold() {
        let asm = concat!(
            "narrow_66:\n",
            ".cfi_startproc\n",
            "    andl %edi, %esi\n",
            "    movzwl %si, %r8d\n",
            "    movl %r8d, %eax\n",
            "    subl $2147483649, %eax\n",
            "    movl %eax, %r9d\n",
            "    movq %r9, %r11\n",
            "    shlq $17, %r11\n",
            "    movq %r11, %r10\n",
            "    shlq $8, %r10\n",
            "    negq %r10\n",
            "    movzwl %r10w, %esi\n",
            "    movl %edi, %edx\n",
            "    movl %r8d, %r10d\n",
            "    movq %rdx, %rax\n",
            "    addq %r10, %rax\n",
            "    addq %r9, %rax\n",
            "    movq %rax, %rdi\n",
            "    addq %r11, %rdi\n",
            "    movl %esi, %edx\n",
            "    leaq (%rdi, %rdx, 1), %rdi\n",
            "    movswl %di, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        let (mut store, mut infos) = build(asm);
        let changed = fold_cascaded_shifts(&mut store, &mut infos);
        assert!(
            !changed,
            "folding must be refused: %r11 is read far below the pattern"
        );
        let out = text_of(&store);
        assert!(
            out.contains("shlq $17, %r11"),
            "the producer of the far-read value must survive"
        );
    }

    /// The scan's redefinition arm also accepted read-modify-writes as
    /// kills (`addq %rsi, %r11` is `Other { dest_reg: 11 }` but READS
    /// %r11).  The oracle's RMW handling keeps the read live.
    #[test]
    fn cascaded_shift_rmw_read_of_tmp_must_not_fold() {
        let asm = concat!(
            "f:\n",
            ".cfi_startproc\n",
            "    movq %rsi, %r11\n",
            "    shlq $17, %r11\n",
            "    movq %r11, %r10\n",
            "    shlq $8, %r10\n",
            "    addq %rsi, %r11\n",
            "    movq %r11, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        let (mut store, mut infos) = build(asm);
        let changed = fold_cascaded_shifts(&mut store, &mut infos);
        assert!(!changed, "RMW read of %TMP must refuse the fold");
        assert!(text_of(&store).contains("shlq $17, %r11"));
    }

    /// Precision control: a genuinely dead staging register still folds
    /// (17 + 8 compose into one 25-bit shift on the copy target).
    #[test]
    fn cascaded_shift_dead_tmp_still_folds() {
        let asm = concat!(
            "f:\n",
            ".cfi_startproc\n",
            "    movq %rsi, %r11\n",
            "    shlq $17, %r11\n",
            "    movq %r11, %r10\n",
            "    shlq $8, %r10\n",
            "    movq %r10, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        let (mut store, mut infos) = build(asm);
        let changed = fold_cascaded_shifts(&mut store, &mut infos);
        assert!(changed, "dead %TMP must fold");
        let out = text_of(&store);
        assert!(out.contains("shlq $25, %r10"), "shifts compose: {}", out);
        // The old producer line is logically deleted (nop-marked in the
        // LineInfo; the raw store text may remain for patch stability).
        let nop_idx = (0..store.len())
            .find(|i| store.get(*i).contains("shlq $17, %r11"))
            .expect("producer line must still be addressable");
        assert!(infos[nop_idx].is_nop(), "old producer must be nop'd");
    }

    /// The call model of `compute_gpr_live_out` uses the canonical family
    /// numbering (`REG_NAMES`: rsp=4, rbp=5, rsi=6, rdi=7). It used to read
    /// {rax,rcx,rdx,RSP,RBP,r8,r9} and clobber {..,RSP,RBP,..}: the first two
    /// argument registers were invisible to the call, and the callee-saved
    /// frame register died at every call.
    #[test]
    fn call_reads_rdi_rsi_and_preserves_rbp() {
        let asm = concat!(
            "f:\n",
            ".cfi_startproc\n",
            "    movq %rbx, %rdi\n",
            "    movq %r12, %rsi\n",
            "    movq $5, %rbp\n",
            "    call g\n",
            "    movq %rbp, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        // Lines: 0 label, 1 cfi, 2 rdi staging, 3 rsi staging, 4 rbp def,
        // 5 call, 6 rbp read, 7 ret.
        let (store, infos) = build(asm);
        let live_out = compute_gpr_live_out(&store, &infos);
        assert!(
            live_out[2] & (1u16 << 7) != 0,
            "call reads its %rdi argument"
        );
        assert!(
            live_out[3] & (1u16 << 6) != 0,
            "call reads its %rsi argument"
        );
        assert!(
            live_out[4] & (1u16 << 5) != 0,
            "%rbp is callee-saved: the value written before the call is read after it"
        );
        // An `# LCCC_CALL_ARGS 1` site reads %rdi only: %rsi is then dead.
        let one_arg = asm.replace("    call g\n", "    call g\n    # LCCC_CALL_ARGS 1\n");
        assert_ne!(one_arg, asm, "fixture must carry the marker");
        let (store, infos) = build(&one_arg);
        let live_out = compute_gpr_live_out(&store, &infos);
        assert!(
            live_out[2] & (1u16 << 7) != 0,
            "LCCC_CALL_ARGS 1 still reads %rdi"
        );
        assert!(
            live_out[3] & (1u16 << 6) == 0,
            "LCCC_CALL_ARGS 1 does not read %rsi"
        );
    }

    /// End-to-end witness for the call model above: the increment-chain
    /// collapse retires `TMP1` and `TMP2` when the oracle calls them dead.
    /// `TMP2` (%r10) really is dead at the call (clobbered, unread); `TMP1`
    /// (%rdi) is the argument the call reads, which only the corrected call
    /// model sees.
    #[test]
    fn increment_chain_keeps_a_call_argument_temporary() {
        let asm = concat!(
            "f:\n",
            ".cfi_startproc\n",
            "    leaq 1(%rbx), %rdi\n",
            "    movslq %edi, %r10\n",
            "    movq %r10, %rbx\n",
            "    call g\n",
            "    movq %rbx, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        let (mut store, mut infos) = build(asm);
        let changed = collapse_increment_chain(&mut store, &mut infos);
        let live: Vec<&str> = (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii())
            .collect();
        assert!(
            !changed && live.contains(&"leaq 1(%rbx), %rdi"),
            "the call reads %rdi: its staging must survive: {live:?}"
        );
    }

    /// compute_gpr_live_out must treat a 16-bit dest spelling as a PARTIAL
    /// write: the family's upper bits (and therefore its previous value,
    /// partially) stay live through the line.
    #[test]
    fn partial_width_dest_keeps_family_live() {
        let partial = concat!(
            "f:\n",
            ".cfi_startproc\n",
            "    movq %rdi, %r11\n",
            "    shlq $17, %r11\n",
            "    movw $7, %r11w\n",
            "    movq %r11, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        // Lines: 0 label, 1 cfi, 2 movq, 3 shlq (producer), 4 movw, 5 read,
        // 6 ret.  The full-width read AFTER the partial write consumes the
        // producer's upper bits — the partial write must NOT kill them.
        let (store, infos) = build(partial);
        let live_out = compute_gpr_live_out(&store, &infos);
        assert!(
            live_out[3] & (1u16 << 11) != 0,
            "movw %r11w preserves the upper bits: family 11 must stay live"
        );

        let full = concat!(
            "f:\n",
            ".cfi_startproc\n",
            "    movq %rdi, %r11\n",
            "    shlq $17, %r11\n",
            "    movl $7, %r11d\n",
            "    movq %r11, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        // Same layout; the read after `movl $7, %r11d` consumes the NEW
        // (zero-extended) value — the producer's bits are dead at the write.
        let (store, infos) = build(full);
        let live_out = compute_gpr_live_out(&store, &infos);
        assert!(
            live_out[3] & (1u16 << 11) == 0,
            "movl (zero-extending) fully redefines family 11: old value dead"
        );

        // Zero-extending LOAD with a narrow memory operand: the wide dest
        // spelling proves a full redefinition.
        let zext_load = concat!(
            "f:\n",
            ".cfi_startproc\n",
            "    movq %rdi, %r11\n",
            "    shlq $17, %r11\n",
            "    movzbl 8(%rbp), %r11d\n",
            "    movq %r11, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        );
        let (store, infos) = build(zext_load);
        let live_out = compute_gpr_live_out(&store, &infos);
        assert!(
            live_out[3] & (1u16 << 11) == 0,
            "movzbl into %r11d zero-extends: full redefinition"
        );
    }

    /// The or->rotate fold's EFLAGS scan must treat `lahf` (reads
    /// SF/ZF/AF/PF/CF; emitted by this backend) as a consumer, and a full
    /// flag-writing ALU op as a kill.
    #[test]
    fn rotate_idiom_flags_reader_blocks_fold() {
        let head = concat!(
            "f:\n",
            ".cfi_startproc\n",
            "    movq %rsi, %rax\n",
            "    shlq $3, %rax\n",
            "    movq %rsi, %rdx\n",
            "    shrq $61, %rdx\n",
            "    movq %rax, %rsi\n",
            "    orq %rdx, %rsi\n",
        );
        // lahf sits between the orq and any full flag kill → refuse.
        let with_lahf = format!(
            "{}    movl %edx, %edx\n    lahf\n    movl %edx, %edx\n    xorl %eax, %eax\n    ret\n.cfi_endproc\n",
            head
        );
        let (mut store, mut infos) = build(&with_lahf);
        let changed = fold_rotate_idiom(&mut store, &mut infos);
        assert!(!changed, "lahf consumes the orq's flags: must refuse");

        // The same shape with a plain flag-writing ALU op as the first
        // flag event and genuinely dead temps: the orq's flags are dead
        // before anything reads them → the rotate synthesis still folds
        // (precision control).
        let with_kill = format!(
            "{}    movl $0, %edx\n    addl $1, %esi\n    movl %edx, %eax\n    movl %esi, %eax\n    ret\n.cfi_endproc\n",
            head
        );
        let (mut store, mut infos) = build(&with_kill);
        let changed = fold_rotate_idiom(&mut store, &mut infos);
        assert!(changed, "flag kill before any reader must still fold");
        assert!(text_of(&store).contains("rolq $3, %rsi"));
        // A `movl %edx, %edx` self-copy is NOT a kill: it reads the low
        // half of %rdx and copies it forward, so a temp flowing through
        // self-copies to `ret` (which reads %rax AND %rdx under the
        // family model) is LIVE and the fold must refuse.  The pre-V3
        // model treated the self-copy as def-only and folded here,
        // deleting the `shrq $61, %rdx` producer while %rdx flowed to the
        // return — a changed %rdx for 128-bit returns.
        let with_self_copy_flow = format!(
            "{}    movl %edx, %edx\n    addl $1, %esi\n    movl %edx, %edx\n    movl %esi, %eax\n    ret\n.cfi_endproc\n",
            head
        );
        let (mut store, mut infos) = build(&with_self_copy_flow);
        let changed = fold_rotate_idiom(&mut store, &mut infos);
        assert!(
            !changed,
            "temp flowing through self-copies to ret must refuse"
        );
    }
}

#[cfg(test)]
mod acc_fold_src_kill_tests {
    //! `fold_accumulator_alu_store` retargets the ALU op onto the copy's SOURCE
    //! register, so it may only fire when nothing reads that register again.
    //! The kill test used to ask "is the source family this line's classified
    //! destination?", which a two-address ALU op answers with a lie:
    //! `xorl %r11d, %r8d` writes %r8 *and reads it*, and it was the last
    //! consumer of the value being destroyed. Real-world symptom: ARX /
    //! ChaCha20 add-xor-rotate chains at `-O2` came out low by exactly bit 10
    //! (`artifacts/repros/rot16_arx_scalar_-O2_min.c`).
    use super::*;

    fn run(asm: &str) -> Vec<String> {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        fold_accumulator_alu_store(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect()
    }

    #[test]
    fn rmw_of_source_register_blocks_the_fold() {
        let asm = "\
    movl %r8d, %eax
    addl 28(%rsp), %eax
    movl %eax, 16(%rsp)
    xorl 16(%rsp), %r14d
    xorl %r11d, %r8d
";
        let out = run(asm);
        assert!(
            out.contains(&"movl %r8d, %eax".to_string())
                && out.contains(&"addl 28(%rsp), %eax".to_string()),
            "fold destroyed a live %r8:\\n{}",
            out.join("\n")
        );
    }

    #[test]
    fn pure_write_of_source_register_still_folds() {
        // Same three lines, but %r8 is redefined by a stack load before any
        // read: the old value is genuinely dead, and refusing here would give
        // up the instruction the pass exists to save.
        let asm = "\
    movl %r8d, %eax
    addl 28(%rsp), %eax
    movl %eax, 16(%rsp)
    movl 24(%rsp), %r8d
    xorl %r11d, %r8d
";
        let out = run(asm);
        assert!(
            out.contains(&"addl 28(%rsp), %r8d".to_string())
                && !out.contains(&"movl %r8d, %eax".to_string()),
            "fold should have fired:\\n{}",
            out.join("\n")
        );
    }

    #[test]
    fn zeroing_idiom_counts_as_a_kill() {
        let asm = "\
    movl %r8d, %eax
    addl 28(%rsp), %eax
    movl %eax, 16(%rsp)
    xorl %r8d, %r8d
    xorl %r11d, %r8d
";
        let out = run(asm);
        assert!(
            out.contains(&"addl 28(%rsp), %r8d".to_string()),
            "`xorl %r8d, %r8d` discards the old value, so the fold is legal:\\n{}",
            out.join("\n")
        );
    }

    #[test]
    fn partial_or_indexed_writes_of_source_block_the_fold() {
        // A byte/word write leaves the rest of the family alive, and a mov whose
        // own address reads the family reads it before redefining it.
        for writer in [
            "movb $3, %r8b",
            "movw $3, %r8w",
            "movl 4(%r8), %r8d",
            "movzbl %r8b, %r8d",
            "cmovel %edx, %r8d",
            "notl %r8d",
            "addl %edx, %r8d",
            "popq %r8",
        ] {
            let asm = format!(
                "\
    movl %r8d, %eax
    addl 28(%rsp), %eax
    movl %eax, 16(%rsp)
    {writer}
    xorl %r11d, %r8d
"
            );
            let out = run(&asm);
            assert!(
                out.contains(&"movl %r8d, %eax".to_string()),
                "`{writer}` is not a full redefinition of %r8, so the fold must \
                 refuse:\\n{}",
                out.join("\n")
            );
        }
    }

    #[test]
    fn read_beyond_the_barrier_still_blocks_the_fold() {
        // The scan is block-local by design: a branch means %r8 may be read on
        // another edge, so the fold cannot be proven safe.
        let asm = "\
    movl %r8d, %eax
    addl 28(%rsp), %eax
    movl %eax, 16(%rsp)
    jmp .L1
.L1:
    xorl %r11d, %r8d
";
        let out = run(asm);
        assert!(
            out.contains(&"movl %r8d, %eax".to_string()),
            "fold must not cross a barrier:\\n{}",
            out.join("\n")
        );
    }
}

#[cfg(test)]
mod staged_imm_alu_tests {
    use super::*;

    fn run(asm: &str) -> Vec<String> {
        let store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        let mut store = store;
        fold_staged_imm_into_alu(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect()
    }

    #[test]
    fn folds_unrolled_map_staging() {
        // The s1 unrolled-body shape, with the CFI delimiters real compiler
        // output always carries: `+1` staged through %ecx four times. Pairs
        // 1-3 die by block-local write-before-read (the next copy's staging
        // mov is a full rewrite of the family); the last pair dies by
        // whole-function textual uniqueness once the others are rewritten.
        let asm = "\
.cfi_startproc
.LBB3:
    movl (%rsi, %r10), %eax
    imull $3, %eax, %eax
    movl $1, %ecx
    addl %ecx, %eax
    movl %eax, (%rdi, %r10)
    movl 4(%rsi, %r11, 4), %eax
    imull $3, %eax, %eax
    movl $1, %ecx
    addl %ecx, %eax
    movl %eax, 4(%rdi, %r11, 4)
    addq $1, %r9
    cmpq %r8, %r9
    jl .LBB3
.cfi_endproc
";
        let out = run(asm);
        assert!(
            !out.iter().any(|l| l.contains("movl $1, %ecx")),
            "staging movs must be folded:\n{}",
            out.join("\n")
        );
        assert_eq!(
            out.iter().filter(|l| *l == "addl $1, %eax").count(),
            2,
            "both consumers must take the immediate form:\n{}",
            out.join("\n")
        );
    }

    #[test]
    fn without_cfi_only_write_before_read_pairs_fold() {
        // A bare fragment (no .cfi_startproc): whole-function reasoning is
        // unavailable, so only the pair whose next family event is a full
        // rewrite (proof 1) folds. The final pair before the back edge must
        // conservatively survive — this documents the soundness contract,
        // not a missed optimization: real compiler output always carries
        // the CFI delimiters.
        let asm = "\
.LBB3:
    movl $1, %ecx
    addl %ecx, %eax
    movl %eax, (%rdi)
    movl $1, %ecx
    addl %ecx, %eax
    movl %eax, 4(%rdi)
    jl .LBB3
";
        let out = run(asm);
        assert_eq!(
            out.iter().filter(|l| *l == "addl $1, %eax").count(),
            1,
            "only the write-before-read pair folds:\n{}",
            out.join("\n")
        );
        assert_eq!(
            out.iter().filter(|l| *l == "movl $1, %ecx").count(),
            1,
            "the back-edge pair must survive without function context:\n{}",
            out.join("\n")
        );
    }

    #[test]
    fn keeps_staging_when_reg_read_later() {
        // %ecx is read after the consumer (whole-function textual proof
        // fails; the read is in the same straight-line block).
        let asm = "\
    movl $1, %ecx
    addl %ecx, %eax
    movl %ecx, %edx
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "movl $1, %ecx"),
            "staging must survive a later read:\n{}",
            out.join("\n")
        );
    }

    #[test]
    fn keeps_staging_when_consumer_uses_reg_in_address() {
        // The consumer's memory operand uses the staged register as index.
        let asm = "\
    movl $4, %ecx
    addl %ecx, (%rdi, %rcx, 4)
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "movl $4, %ecx"),
            "staging must survive when the family appears in the address:\n{}",
            out.join("\n")
        );
    }

    #[test]
    fn folds_64bit_pair() {
        let asm = "\
.cfi_startproc
    movq $8, %r11
    addq %r11, %r9
    cmpq %r8, %r9
    jl .LBB3
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "addq $8, %r9"),
            "64-bit pair must fold:\n{}",
            out.join("\n")
        );
        assert!(
            !out.iter().any(|l| l.contains("movq $8, %r11")),
            "staging mov must be deleted:\n{}",
            out.join("\n")
        );
    }
}

/// True when no branch from outside `[header, latch]` targets a label
/// inside it: the loop can only be entered by falling through into
/// `header`, so the fall-through predecessor dominates the whole loop.
fn loop_is_single_entry(
    store: &LineStore,
    infos: &[LineInfo],
    header: usize,
    latch: usize,
) -> bool {
    let mut labels: Vec<&str> = Vec::new();
    for n in header..=latch {
        if !infos[n].is_nop() && infos[n].kind == LineKind::Label {
            if let Some(name) = infos[n].trimmed(store.get(n)).strip_suffix(':') {
                labels.push(name);
            }
        }
    }
    let len = store.len();
    for n in 0..len {
        if n >= header && n <= latch {
            continue;
        }
        if infos[n].is_nop() {
            continue;
        }
        match infos[n].kind {
            LineKind::Jmp | LineKind::CondJmp => {
                let t = infos[n].trimmed(store.get(n));
                let target = t.split_whitespace().nth(1).unwrap_or("");
                if labels.contains(&target) {
                    return false;
                }
            }
            LineKind::JmpIndirect | LineKind::InlineAsm => return false,
            LineKind::Directive => {
                // Jump tables: `.quad .LBBn` / `.long .LBBn-...` entries.
                let t = infos[n].trimmed(store.get(n));
                if t.starts_with(".quad ") || t.starts_with(".long ") {
                    if labels.iter().any(|l| t.contains(l)) {
                        return false;
                    }
                }
            }
            _ => {}
        }
    }
    true
}

#[cfg(test)]
mod staged_add_relay_tests {
    use super::*;

    fn run(asm: &str) -> Vec<String> {
        let store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        let mut store = store;
        fuse_staged_add_and_relay(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect()
    }

    /// The motivating `rot` shape: a register-add staged through a copy and
    /// relayed into the value's final home collapses to ONE lea.
    #[test]
    fn rot_triple_folds_into_relay_home() {
        let asm = "\
.cfi_startproc
    pushq %rbp
    movl 28(%rdi), %ebp
    movq %r12, %rbp
    addl %edi, %ebp
    movq %rbp, %r13
    popq %rbp
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "leal (%r12, %rdi), %r13d"),
            "triple must fold into the relay home:\n{}",
            out.join("\n")
        );
        assert!(
            !out.iter().any(|l| l == "movq %r12, %rbp"
                || l == "addl %edi, %ebp"
                || l == "movq %rbp, %r13"),
            "staging copy, add and relay must all disappear:\n{}",
            out.join("\n")
        );
    }

    /// A subtracted immediate is the add of its negation: dav1d's `sby - 1`
    /// bit index (`thread_task.c:649`/`:820`) stages `movl %esi, %r10d;
    /// subl $1, %r10d`, which GCC 16.2 and Clang 23.1.4 both spell as one
    /// `leal -1(%rsi)`.  The extremes stay exact: the 32-bit form wraps
    /// (`subl $-2147483648` is `+2^31` mod 2^32), the 64-bit form refuses the
    /// one negation no disp32 carries, and a subtracted register (no LEA
    /// form) is never touched.
    #[test]
    fn subtracted_immediates_fold_as_negated_displacements() {
        let fold = |sub: &str| {
            run(&format!(
                ".cfi_startproc\n    movl %esi, %r10d\n    {sub}, %r10d\n    btl %r10d, %edi\n    setc %al\n    ret\n.cfi_endproc\n"
            ))
        };
        let out = fold("subl $1");
        assert!(
            out.iter().any(|l| l == "leal -1(%rsi), %r10d"),
            "{}",
            out.join("\n")
        );
        assert!(
            !out.iter().any(|l| l.starts_with("subl")),
            "{}",
            out.join("\n")
        );
        let out = fold("subl $-2147483648");
        assert!(
            out.iter().any(|l| l == "leal -2147483648(%rsi), %r10d"),
            "the 32-bit negation wraps exactly:\n{}",
            out.join("\n")
        );
        let out = fold("subl $-7");
        assert!(
            out.iter().any(|l| l == "leal 7(%rsi), %r10d"),
            "{}",
            out.join("\n")
        );
        let wide = |sub: &str| {
            run(&format!(
                ".cfi_startproc\n    movq %rsi, %r10\n    {sub}, %r10\n    movq %r10, (%rdi)\n    ret\n.cfi_endproc\n"
            ))
        };
        let out = wide("subq $5");
        assert!(
            out.iter().any(|l| l == "leaq -5(%rsi), %r10"),
            "{}",
            out.join("\n")
        );
        let out = wide("subq $-2147483648");
        assert!(
            out.iter().any(|l| l == "subq $-2147483648, %r10"),
            "+2^31 is no disp32: the 64-bit SUB must stay:\n{}",
            out.join("\n")
        );
        let out = wide("subq %rdx");
        assert!(
            out.iter().any(|l| l == "subq %rdx, %r10"),
            "a subtracted register has no LEA form:\n{}",
            out.join("\n")
        );
        // Flags still observed after the SUB: LEA would drop them.
        let out = run(
            ".cfi_startproc\n    movl %esi, %r10d\n    subl $1, %r10d\n    je .L1\n    ret\n.L1:\n    ret\n.cfi_endproc\n",
        );
        assert!(
            out.iter().any(|l| l == "subl $1, %r10d"),
            "{}",
            out.join("\n")
        );
    }

    /// Without a relay the same pair still collapses, into the staging
    /// register itself.
    #[test]
    fn two_line_form_folds_into_staging_register() {
        let asm = "\
.cfi_startproc
    movq %r12, %rbp
    addl %edi, %ebp
    movl %ebp, (%r9)
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "leal (%r12, %rdi), %ebp"),
            "pair must fold into the staging register:\n{}",
            out.join("\n")
        );
        assert!(
            !out.iter().any(|l| l.starts_with("movq %r12")),
            "the staging copy must be gone:\n{}",
            out.join("\n")
        );
    }

    /// The phi_latch_absorb regression: an ALU imm32 is a BIT PATTERN (a
    /// 32-bit add computes mod 2^32), a disp32 is SIGN-EXTENDED. Folding
    /// `addl $2882400001` verbatim into a LEA both refused to encode
    /// (> i32::MAX) and would have computed base - 1412567295. The fold
    /// must canonicalize the displacement into signed range: same 32-bit
    /// result, encodable, GAS-valid.
    #[test]
    fn unsigned_imm32_add_canonicalizes_disp() {
        let asm = "\
.cfi_startproc
    pushq %rbp
    movl 28(%rdi), %ebp
    movq %r12, %rbp
    addl $2882400001, %ebp
    movq %rbp, %r13
    popq %rbp
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "leal -1412567295(%r12), %r13d"),
            "0xABCDEF01 must fold as its signed disp twin -1412567295:\n{}",
            out.join("\n")
        );
        assert!(
            !out.iter().any(|l| l.contains("2882400001")),
            "the raw unsigned spelling must not survive anywhere:\n{}",
            out.join("\n")
        );
    }

    /// Same canonicalization for the negative side: `addl $-3000000000` is
    /// an encodable imm32 bit pattern whose signed-disp twin is
    /// -3000000000 + 2^32 = +1294967296.
    #[test]
    fn negative_below_i32_min_add_canonicalizes_up() {
        let asm = "\
.cfi_startproc
    pushq %rbp
    movl 28(%rdi), %ebp
    movq %r12, %rbp
    addl $-3000000000, %ebp
    movq %rbp, %r13
    popq %rbp
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "leal 1294967296(%r12), %r13d"),
            "-3000000000 must fold as +1294967296:\n{}",
            out.join("\n")
        );
    }

    /// Constants inside the shared imm32/disp32 range keep their original
    /// spelling verbatim (byte-identity for every audited output).
    #[test]
    fn in_range_imm_keeps_verbatim_spelling() {
        let asm = "\
.cfi_startproc
    pushq %rbp
    movl 28(%rdi), %ebp
    movq %r12, %rbp
    addl $1000000, %ebp
    movq %rbp, %r13
    popq %rbp
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "leal 1000000(%r12), %r13d"),
            "in-range constants fold verbatim:\n{}",
            out.join("\n")
        );
    }

    /// A 64-bit add's immediate IS the 64-bit addend (sign-extended imm32);
    /// nothing wider than i32 can enter a disp32, and there is no modular
    /// freedom to rewrite it — refuse and keep the add.
    #[test]
    fn wide_sixtyfour_imm_add_refuses() {
        let asm = "\
.cfi_startproc
    movq %r12, %rbp
    addq $5000000000, %rbp
    movq %rbp, (%r9)
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "addq $5000000000, %rbp"),
            "the 64-bit add must stay:\n{}",
            out.join("\n")
        );
        assert!(
            !out.iter().any(|l| l.contains("leaq 5000000000")),
            "no lea may carry a disp32 that cannot encode:\n{}",
            out.join("\n")
        );
    }

    /// A value that is not even an imm32 bit pattern (`addl $4294967296`
    /// cannot be encoded by any real emitter) has no LEA meaning either:
    /// refuse instead of folding an unknown-provenance numeral.
    #[test]
    fn beyond_imm32_window_refuses() {
        let asm = "\
.cfi_startproc
    movq %r12, %rbp
    addl $4294967296, %ebp
    movq %rbp, (%r9)
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "addl $4294967296, %ebp"),
            "an impossible imm32 stays an add:\n{}",
            out.join("\n")
        );
        assert!(
            !out.iter().any(|l| l.starts_with("leal")),
            "nothing folds:\n{}",
            out.join("\n")
        );
    }

    /// 64-bit adds fold to `leaq` with 64-bit address spellings.
    #[test]
    fn sixtyfour_bit_form_uses_leaq() {
        let asm = "\
.cfi_startproc
    movq %r8, %r10
    addq %r9, %r10
    movq %r10, %r11
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "leaq (%r8, %r9), %r11"),
            "64-bit triple must fold to leaq with 64-bit address regs:\n{}",
            out.join("\n")
        );
    }

    /// A consumer of the ADD's flags (`jl` behind flag-neutral traffic)
    /// refuses every form: LEA does not write EFLAGS.
    #[test]
    fn flags_consumer_refuses_fusion() {
        let asm = "\
.cfi_startproc
.LBB1:
    movq %r12, %rbp
    addl %edi, %ebp
    movq %rbp, %r13
    jl .LBB1
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "addl %edi, %ebp"),
            "the add must survive while its flags are read:\n{}",
            out.join("\n")
        );
    }

    /// A read of the staged register between the copy and the add breaks
    /// adjacency: the shape must not match at all.
    #[test]
    fn nonadjacent_addend_reader_refuses() {
        let asm = "\
.cfi_startproc
    movq %r12, %rbp
    movl %ebp, (%r9)
    addl %edi, %ebp
    movq %rbp, %r13
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "addl %edi, %ebp")
                && out.iter().any(|l| *l == "movq %r12, %rbp"),
            "with a reader in between, both instructions must survive:\n{}",
            out.join("\n")
        );
    }

    /// `movl` staging under an `addq` consumer zeroes the upper half before
    /// the 64-bit add — the LEA form would add the FULL source. Refuse.
    #[test]
    fn movl_staging_under_addq_refused() {
        let asm = "\
.cfi_startproc
    movl %r12d, %ebp
    addq %rdi, %rbp
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "addq %rdi, %rbp"),
            "width-mismatched cell must stay:\n{}",
            out.join("\n")
        );
    }

    /// An `addq` sum relayed through `movl` truncates; the fused `leaq` into
    /// the relay home would keep the upper half. The RELAY is refused while
    /// the sound two-line fold into the staging register still applies.
    #[test]
    fn addq_through_movl_relay_refused() {
        let asm = "\
.cfi_startproc
    movq %r12, %rbp
    addq %rdi, %rbp
    movl %ebp, %r13d
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "leaq (%r12, %rdi), %rbp"),
            "the two-line fold into the staging register is sound and fires:\n{}",
            out.join("\n")
        );
        assert!(
            out.iter().any(|l| *l == "movl %ebp, %r13d"),
            "the truncating relay survives unchanged, reading the staging              register that now carries the sum:\n{}",
            out.join("\n")
        );
    }

    /// The addend may not BE the staged register: deleting the staging move
    /// would change what the add reads.
    #[test]
    fn self_addend_refused() {
        let asm = "\
.cfi_startproc
    movq %r12, %rbp
    addl %ebp, %ebp
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "addl %ebp, %ebp"),
            "self-addend must stay:\n{}",
            out.join("\n")
        );
    }

    /// Memory addends cannot enter a LEA.
    #[test]
    fn memory_addend_refused() {
        let asm = "\
.cfi_startproc
    movq %r12, %rbp
    addl (%rax), %ebp
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "addl (%rax), %ebp"),
            "memory addend must stay:\n{}",
            out.join("\n")
        );
    }

    /// `A == B` folds to the doubling LEA `(%rax, %rax)`.
    #[test]
    fn doubling_addend_folds() {
        let asm = "\
.cfi_startproc
    movq %rax, %rcx
    addl %eax, %ecx
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "leal (%rax, %rax), %ecx"),
            "doubling addend must fold:\n{}",
            out.join("\n")
        );
    }

    /// Immediates fold through the same path, including the relay form, with
    /// the immediate verbatim as the displacement.
    #[test]
    fn immediate_addend_with_relay() {
        let asm = "\
.cfi_startproc
    movq %r12, %rbp
    addl $-16, %ebp
    movq %rbp, %r13
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "leal -16(%r12), %r13d"),
            "immediate triple must fold:\n{}",
            out.join("\n")
        );
    }

    /// A frame-pointer build pins %rbp: the staging copy into rbp must
    /// survive (the value could alias frame slot traffic through rbp).
    #[test]
    fn frame_pointer_rbp_refused() {
        let asm = "\
.cfi_startproc
    pushq %rbp
    movq %rsp, %rbp
    movl 8(%rbp), %eax
    movq %r12, %rbp
    addl %edi, %ebp
    movq %rbp, %r13
    movq %rbp, %rsp
    popq %rbp
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "addl %edi, %ebp"),
            "rbp must not be retargeted while it carries the frame:\n{}",
            out.join("\n")
        );
    }

    /// The SAME frame in 32-bit spelling (`movl %esp, %ebp` / `(%ebp)`
    /// slot traffic) is equally frame evidence: rbp must stay pinned even
    /// though the 64-bit-only checks would have called this function a
    /// GPR-rbp function.
    #[test]
    fn frame_pointer_rbp_refused_32bit_spelled() {
        let asm = "\
.cfi_startproc
    pushq %rbp
    movl %esp, %ebp
    movl 8(%ebp), %eax
    movq %r12, %rbp
    addl %edi, %ebp
    movq %rbp, %r13
    movl %ebp, %esp
    popq %rbp
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "addl %edi, %ebp"),
            "a 32-bit-spelled frame pins rbp exactly like the 64-bit one:\n{}",
            out.join("\n")
        );
    }

    /// rbp as a saved GPR (callee-save push, no frame traffic) is writable.
    #[test]
    fn gpr_rbp_accepted() {
        let asm = "\
.cfi_startproc
    pushq %rbp
    .cfi_offset %rbp, -16
    movq %r12, %rbp
    addl %edi, %ebp
    movq %rbp, %r13
    popq %rbp
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "leal (%r12, %rdi), %r13d"),
            "rbp-as-GPR function must fold:\n{}",
            out.join("\n")
        );
    }

    /// A relay whose destination is read later keeps the two-line fold but
    /// must not delete the relay.
    #[test]
    fn live_relay_home_keeps_two_line_form() {
        let asm = "\
.cfi_startproc
    movq %r12, %rbp
    addl %edi, %ebp
    movq %rbp, %r13
    movl %ebp, (%r9)
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "leal (%r12, %rdi), %ebp"),
            "the add still folds into the staging register:\n{}",
            out.join("\n")
        );
        assert!(
            out.iter().any(|l| *l == "movq %rbp, %r13"),
            "a live relay destination keeps the relay:\n{}",
            out.join("\n")
        );
    }

    /// 32-bit staging under a 32-bit add is the zero-extension-equivalent
    /// cell and folds; the result spelling is 32-bit under `leal`.
    #[test]
    fn movl_staging_addl_folds() {
        let asm = "\
.cfi_startproc
    movl %r12d, %ebp
    addl %edi, %ebp
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "leal (%r12, %rdi), %ebp"),
            "32-bit staging must fold with 64-bit address spellings:\n{}",
            out.join("\n")
        );
    }
}

#[cfg(test)]
mod load_lea_add_tests {
    use super::*;

    fn run(asm: &str) -> Vec<String> {
        let store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        let mut store = store;
        fuse_load_lea_add(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect()
    }

    /// The motivating t1 shape: the staged k-load folds into the residual
    /// ADD's memory operand, one instruction cheaper. Sound here because
    /// the ADD's flags are DEAD — the trailing `addq $1` rewrites them
    /// before the `jl` can read them.
    #[test]
    fn rot_t1_chain_folds() {
        let asm = "\
.cfi_startproc
.LBB2:
    movl (%rsi, %r10, 4), %ebp
    leal (%rbp, %rdx), %edi
    addl %r14d, %edi
    addq $1, %r10
    jl .LBB2
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "leal (%rdx, %r14), %edi"),
            "LEA must take the association onto (h, p):\n{}",
            out.join("\n")
        );
        assert!(
            out.iter().any(|l| *l == "addl (%rsi, %r10, 4), %edi"),
            "the load must fold into the ADD's memory operand:\n{}",
            out.join("\n")
        );
        assert!(
            !out.iter().any(|l| l.starts_with("movl (%rsi")),
            "the staged load must be gone:\n{}",
            out.join("\n")
        );
    }

    /// 64-bit triple.
    #[test]
    fn sixtyfour_bit_triple_folds() {
        let asm = "\
.cfi_startproc
    movq (%rdi), %r8
    leaq (%r8, %r9), %r10
    addq %r11, %r10
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "leaq (%r9, %r11), %r10"),
            "\n{}",
            out.join("\n")
        );
        assert!(
            out.iter().any(|l| *l == "addq (%rdi), %r10"),
            "\n{}",
            out.join("\n")
        );
    }

    /// Base-only LEA: the displacement transfers onto the surviving source.
    #[test]
    fn base_only_lea_transfers_disp() {
        let asm = "\
.cfi_startproc
    movl 16(%rax), %ecx
    leal -8(%rcx), %edx
    addl %ebx, %edx
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "leal -8(%rbx), %edx"),
            "\n{}",
            out.join("\n")
        );
        assert!(
            out.iter().any(|l| *l == "addl 16(%rax), %edx"),
            "\n{}",
            out.join("\n")
        );
    }

    /// Width-mixed triple refused: a 32-bit staged load under a 64-bit ADD
    /// zero-extends where the original kept the full width.
    #[test]
    fn width_mix_refused() {
        let asm = "\
.cfi_startproc
    movl (%rdi), %r8d
    leal (%r8, %r9), %r10d
    addq %r11, %r10
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "movl (%rdi), %r8d"),
            "\n{}",
            out.join("\n")
        );
    }

    /// The staged register must die at the LEA.
    #[test]
    fn live_staged_register_refused() {
        let asm = "\
.cfi_startproc
    movl (%rdi), %r8d
    leal (%r8, %r9), %r10d
    addl %r11d, %r10d
    movl %r8d, (%rax)
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "movl (%rdi), %r8d"),
            "\n{}",
            out.join("\n")
        );
    }

    /// A memory operand that addresses the fold's own destination changes
    /// meaning once D is written first: refuse.
    #[test]
    fn mem_addressing_dest_refused() {
        let asm = "\
.cfi_startproc
    movl (%rax, %r9), %r8d
    leal (%r8, %r9), %rax
    addl %r11d, %rax
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "movl (%rax, %r9), %r8d"),
            "\n{}",
            out.join("\n")
        );
    }

    /// C == X would read the stale pre-load value at the rewritten LEA.
    #[test]
    fn add_source_is_staged_register_refused() {
        let asm = "\
.cfi_startproc
    movl (%rdi), %r8d
    leal (%r8, %r9), %r10d
    addl %r8d, %r10d
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "movl (%rdi), %r8d"),
            "\n{}",
            out.join("\n")
        );
    }

    /// base==index in the LEA re-reads the stale value; refuse.
    #[test]
    fn doubling_lea_refused() {
        let asm = "\
.cfi_startproc
    movl (%rdi), %r8d
    leal (%r8, %r8), %r10d
    addl %r9d, %r10d
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "movl (%rdi), %r8d"),
            "\n{}",
            out.join("\n")
        );
    }

    /// Scale != 1 carries no equivalent: refuse.
    #[test]
    fn scaled_lea_refused() {
        let asm = "\
.cfi_startproc
    movl (%rdi), %r8d
    leal (%r8, %r9, 4), %r10d
    addl %r11d, %r10d
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "movl (%rdi), %r8d"),
            "\n{}",
            out.join("\n")
        );
    }

    /// An immediate ADD source folds into the LEA displacement (SIB form).
    #[test]
    fn immediate_add_folds_into_disp() {
        let asm = "\
.cfi_startproc
    movl (%rdi), %r8d
    leal (%r8, %r9), %r10d
    addl $32, %r10d
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "leal 32(%r9), %r10d"),
            "\n{}",
            out.join("\n")
        );
        assert!(
            out.iter().any(|l| *l == "addl (%rdi), %r10d"),
            "\n{}",
            out.join("\n")
        );
    }

    /// base-only LEA with an immediate ADD: two displacements, one LEA
    /// cannot carry both — refuse.
    #[test]
    fn base_only_with_immediate_refused() {
        let asm = "\
.cfi_startproc
    movl (%rdi), %r8d
    leal -8(%r8), %r10d
    addl $32, %r10d
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "movl (%rdi), %r8d"),
            "\n{}",
            out.join("\n")
        );
    }

    /// The surviving ADD computes (B+C)+M where the original computed
    /// (M+B)+C: same value, but its CF/OF/AF belong to a different final
    /// pair (1+0x7fffffff sets OF; 0x80000001+(-1) does not). A live flag
    /// consumer refuses the fold — the earlier test that asserted the
    /// opposite pinned a real miscompile and is hereby retracted.
    #[test]
    fn flags_consumer_refuses_fusion() {
        let asm = "\
.cfi_startproc
.LBB1:
    movl (%rdi), %r8d
    leal (%r8, %r9), %r10d
    addl %r11d, %r10d
    jl .LBB1
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "movl (%rdi), %r8d"),
            "the load must stay under a live flag consumer:\n{}",
            out.join("\n")
        );
        assert!(
            out.iter().any(|l| *l == "leal (%r8, %r9), %r10d"),
            "\n{}",
            out.join("\n")
        );
        assert!(
            out.iter().any(|l| *l == "addl %r11d, %r10d"),
            "\n{}",
            out.join("\n")
        );
    }

    /// D==C: the ADD reads the LEA's result. The rewrite relocates the LEA
    /// in front of that read, so C would contribute its ORIGINAL value in
    /// the original program (2(M+B)) but B+C_old+M afterwards — refuse.
    #[test]
    fn lea_result_as_add_source_refuses() {
        let asm = "\
.cfi_startproc
    movl (%rdi), %r8d
    leal (%r8, %r9), %r10d
    addl %r10d, %r10d
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "movl (%rdi), %r8d"),
            "the load must stay:\n{}",
            out.join("\n")
        );
        assert!(
            out.iter().any(|l| *l == "leal (%r8, %r9), %r10d"),
            "\n{}",
            out.join("\n")
        );
        assert!(
            out.iter().any(|l| *l == "addl %r10d, %r10d"),
            "\n{}",
            out.join("\n")
        );
    }

    /// disp(X,B) carries its displacement onto the rewritten LEA: the
    /// original computed X+B+disp+C, so the folded form must compute
    /// disp+B+C+M — not B+C+M (the dropped-disp defect).
    #[test]
    fn sib_disp_is_carried_onto_rewritten_lea() {
        let asm = "\
.cfi_startproc
    movl (%rdi), %r8d
    leal 8(%r8, %r9), %r10d
    addl %r11d, %r10d
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "leal 8(%r9, %r11), %r10d"),
            "the displacement must survive the association change:\n{}",
            out.join("\n")
        );
        assert!(
            out.iter().any(|l| *l == "addl (%rdi), %r10d"),
            "\n{}",
            out.join("\n")
        );
        assert!(
            !out.iter().any(|l| l.starts_with("movl (%rdi)")),
            "\n{}",
            out.join("\n")
        );
    }

    /// disp + imm share the single displacement slot: the fold sums them
    /// (8 + 4 → 12) instead of replacing the disp with the imm.
    #[test]
    fn sib_disp_imm_addend_sums_displacement() {
        let asm = "\
.cfi_startproc
    movl (%rdi), %r8d
    leal 8(%r8, %r9), %r10d
    addl $4, %r10d
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "leal 12(%r9), %r10d"),
            "disp+imm must sum onto one displacement:\n{}",
            out.join("\n")
        );
        assert!(
            out.iter().any(|l| *l == "addl (%rdi), %r10d"),
            "\n{}",
            out.join("\n")
        );
    }

    /// disp+imm beyond the disp32 encoding bound refuses rather than
    /// wrapping the encoding — 2147483647 + 8 does not fold.
    #[test]
    fn sib_disp_imm_overflow_refuses() {
        let asm = "\
.cfi_startproc
    movl (%rdi), %r8d
    leal 2147483647(%r8, %r9), %r10d
    addl $8, %r10d
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "movl (%rdi), %r8d"),
            "\n{}",
            out.join("\n")
        );
        assert!(
            out.iter().any(|l| *l == "leal 2147483647(%r8, %r9), %r10d"),
            "\n{}",
            out.join("\n")
        );
        assert!(
            out.iter().any(|l| *l == "addl $8, %r10d"),
            "\n{}",
            out.join("\n")
        );
    }

    /// A label between load and LEA ends the window.
    #[test]
    fn label_between_refused() {
        let asm = "\
.cfi_startproc
    movl (%rdi), %r8d
.Lmid:
    leal (%r8, %r9), %r10d
    addl %r11d, %r10d
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "movl (%rdi), %r8d"),
            "\n{}",
            out.join("\n")
        );
    }
    /// The immediate becomes the LEA's displacement, so disp32 bounds apply.
    /// In-range hex input folds; the emitted displacement is the canonical
    /// decimal value (one spelling everywhere — the assembler never has to
    /// parse a hex displacement this pass produced).
    #[test]
    fn immediate_addend_in_range_hex_folds_canonically() {
        let asm = "\
.cfi_startproc
    movl (%rdi), %eax
    leal (%rbx, %rax), %ecx
    addl $-0x8, %ecx
    movl %ecx, %eax
    ret
.cfi_endproc
";
        let out = run(asm);
        let has = |p: &str| out.iter().any(|l| l.contains(p));
        assert!(
            has("leal -8(%rbx), %ecx"),
            "hex addend must fold as its canonical decimal: {out:?}"
        );
        assert!(has("addl (%rdi), %ecx"), "{out:?}");
        assert!(!has("movl (%rdi)"), "the staged load must be gone: {out:?}");
    }

    /// disp32 boundary: i32::MAX folds, i32::MAX+1 refuses. Both fixtures
    /// overwrite %eax before `ret` so the return register is not live-out —
    /// otherwise liveness (correctly) refuses for a different reason and the
    /// test would not exercise the displacement bound at all.
    #[test]
    fn immediate_addend_disp32_boundary() {
        let ok = "\
.cfi_startproc
    movl (%rdi), %eax
    leal (%rbx, %rax), %ecx
    addl $2147483647, %ecx
    movl %ecx, %eax
    ret
.cfi_endproc
";
        let out = run(ok);
        assert!(
            out.iter()
                .any(|l| l.contains("leal 2147483647(%rbx), %ecx")),
            "i32::MAX must fold: {out:?}"
        );
        let big = "\
.cfi_startproc
    movl (%rdi), %eax
    leal (%rbx, %rax), %ecx
    addl $2147483648, %ecx
    movl %ecx, %eax
    ret
.cfi_endproc
";
        let out = run(big);
        assert!(
            out.iter().any(|l| l.contains("addl $2147483648, %ecx"))
                && out.iter().any(|l| l.contains("leal (%rbx, %rax), %ecx")),
            "i32::MAX+1 must refuse the fold: {out:?}"
        );
    }

    /// A 32-bit add immediate at the uint32 spelling (GAS truncates it to
    /// imm32) exceeds disp32 as a displacement: refuse rather than emit an
    /// out-of-range displacement.
    #[test]
    fn immediate_addend_rejects_uint32_spelling() {
        let asm = "\
.cfi_startproc
    movl (%rdi), %eax
    leal (%rbx, %rax), %ecx
    addl $4294967295, %ecx
    movl %ecx, %eax
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| l.contains("addl $4294967295, %ecx")),
            "out-of-disp32-range addend must keep the ADD: {out:?}"
        );
        assert!(
            !out.iter().any(|l| l.contains("leal 4294967295")),
            "no out-of-range displacement may be emitted: {out:?}"
        );
    }
}

/// Tests for [`fuse_load_lea_into_base`].
///
/// Fixture discipline (each learned the hard way here): every fixture
/// carries the `# LCCC_RET_*` prologue markers (otherwise %rdx is
/// conservatively live at `ret` and liveness refuses before the guard the
/// test targets), establishes a frame for %rbx (push/pop — otherwise the
/// callee-saved conservatism at `ret` masks every later guard), and kills
/// %eax before `ret` (otherwise the return-register conservatism does).
/// Under those, each negative is refused by ITS guard and by nothing
/// earlier — proven by mutation below the pass.
#[cfg(test)]
mod load_lea_base_tests {
    use super::*;

    fn run(asm: &str) -> Vec<String> {
        let store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        let mut store = store;
        fuse_load_lea_into_base(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect()
    }

    /// The SHA-rotation shape: a staged k-load feeds `h + k`, the base dies,
    /// and the LEA result has exactly one source use. The load's memory
    /// operand moves onto the RMW add and the use is renamed to the base.
    #[test]
    fn staged_load_into_dying_base_folds_and_renames() {
        let asm = "\
.cfi_startproc
    # LCCC_RET_RAX 1
    # LCCC_RET_RDX 0
    pushq %rbp
    pushq %r15
.LBB2:
    movl (%rsi, %r10, 4), %ebp
    leal (%rdx, %rbp), %edi
    leal (%r15, %rdi), %r14d
    addl %r14d, %eax
    popq %r15
    popq %rbp
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| l == "addl (%rsi, %r10, 4), %edx"),
            "the load must fold into an RMW add of the base: {out:?}"
        );
        assert!(
            out.iter().any(|l| l == "leal (%r15, %rdx), %r14d"),
            "the single use must be renamed to the base: {out:?}"
        );
        assert!(
            !out.iter()
                .any(|l| l.contains("%ebp") || l.contains("movl (%rsi")),
            "the staging MOV must be gone: {out:?}"
        );
        assert_eq!(
            out.iter()
                .filter(|l| !l.starts_with('.') && !l.starts_with('#'))
                .count(),
            8,
            "{out:?}"
        );
    }

    /// Same fold with a 32-bit-spelled single use (`adcl %ecx, %edx`): the
    /// rename must run in the folded width's spelling, and the fold is legal
    /// because `stc`'s carry is dead before the rewritten ADD (no flag reader
    /// between the LEA and the RET markers).
    #[test]
    fn staged_load_folds_with_32bit_spelled_use() {
        let asm = "\
.cfi_startproc
    # LCCC_RET_RAX 1
    # LCCC_RET_RDX 0
    pushq %rbx
    movl (%rdi), %eax
    leal (%rbx, %rax), %ecx
    movl %ecx, %edx
    movl $7, %eax
    popq %rbx
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| l == "addl (%rdi), %ebx"),
            "the load must fold into an RMW add of the base: {out:?}"
        );
        assert!(
            out.iter().any(|l| l == "movl %ebx, %edx"),
            "the 32-bit-spelled use must be renamed to the base: {out:?}"
        );
        assert!(
            !out.iter().any(|l| l.contains("%ebp") || l.contains("leal")),
            "staging MOV and LEA must be gone: {out:?}"
        );
    }

    /// The base is read after the LEA: turning it into the RMW destination
    /// would clobber a live value. Refuse.
    #[test]
    fn live_base_refuses() {
        let asm = "\
.cfi_startproc
    # LCCC_RET_RAX 1
    # LCCC_RET_RDX 0
    pushq %rbx
    movl (%rdi), %eax
    leal (%rbx, %rax), %ecx
    addl %ecx, %esi
    addl %ebx, %esi
    movl $7, %eax
    popq %rbx
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| l.starts_with("movl (%rdi)")),
            "the load must stay: {out:?}"
        );
        assert!(
            out.iter().any(|l| l.starts_with("leal (%rbx, %rax)")),
            "the lea must stay: {out:?}"
        );
    }

    /// The next instruction READS the ADD's flags (`adc` parses as a plain
    /// two-operand instruction, so only the flags proof can refuse here):
    /// the LEA wrote no flags, the rewrite's ADD would clobber the carry
    /// the adc consumes. Refuse. (A jcc consumer is refused earlier, by the
    /// operand split; this test exists because that earlier guard would
    /// otherwise make the flags proof untestable.)
    #[test]
    fn flags_read_refuses() {
        let asm = "\
.cfi_startproc
    # LCCC_RET_RAX 1
    # LCCC_RET_RDX 0
    pushq %rbx
    stc
    movl (%rdi), %eax
    leal (%rbx, %rax), %ecx
    adcl %ecx, %edx
    movl $7, %eax
    popq %rbx
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| l.starts_with("movl (%rdi)")),
            "the load must stay: {out:?}"
        );
        assert!(
            out.iter().any(|l| l.starts_with("leal (%rbx, %rax)")),
            "the lea must stay: {out:?}"
        );
        assert!(
            out.iter().any(|l| l.starts_with("adcl %ecx, %edx")),
            "the flag reader must be untouched: {out:?}"
        );
    }

    /// The LEA result feeds the next instruction's DESTINATION: a rename
    /// there would corrupt the store. Refuse.
    #[test]
    fn result_used_as_destination_refuses() {
        let asm = "\
.cfi_startproc
    # LCCC_RET_RAX 1
    # LCCC_RET_RDX 0
    pushq %rbx
    movl (%rdi), %eax
    leal (%rbx, %rax), %ecx
    movl %edx, %ecx
    movl $7, %eax
    popq %rbx
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| l.starts_with("leal (%rbx, %rax)")),
            "{out:?}"
        );
    }

    /// A scale on the SIB is not carryable into an ADD. Refuse.
    #[test]
    fn scaled_index_refuses() {
        let asm = "\
.cfi_startproc
    # LCCC_RET_RAX 1
    # LCCC_RET_RDX 0
    pushq %rbx
    movl (%rdi), %eax
    leal (%rbx, %rax, 4), %ecx
    addl %ecx, %esi
    movl $7, %eax
    popq %rbx
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(out.iter().any(|l| l.starts_with("movl (%rdi)")), "{out:?}");
    }

    /// A narrower spelling of the result's family beside the exact one would
    /// survive the exact-text rename and read a deleted definition. Refuse.
    #[test]
    fn narrower_family_spelling_refuses() {
        let asm = "\
.cfi_startproc
    # LCCC_RET_RAX 1
    # LCCC_RET_RDX 0
    pushq %rbx
    movl (%rdi), %eax
    leal (%rbx, %rax), %ecx
    movzbl %cl, %edx
    movl $7, %eax
    popq %rbx
    ret
.cfi_endproc
";
        // %cl is family 1 at byte width, but the line spells neither the
        // folded width's name (%ecx) nor the 64-bit name (%rcx), so the
        // delimiter-exact rename cannot fire: a substitution would silently
        // rewrite nothing while the MOV dies and %bl would hold a different
        // value's low byte. The rename guard is the sole refuser here (the
        // use at k is in the liveness keep-set, so D is dead after it).
        let out = run(asm);
        assert!(out.iter().any(|l| l.starts_with("movl (%rdi)")), "{out:?}");
    }

    /// X is read AFTER the LEA: the staged load's value escapes past the
    /// fold point, so deleting the MOV would leave the reader with garbage.
    /// Refuse.
    #[test]
    fn index_live_after_lea_refuses() {
        let asm = "\
.cfi_startproc
    # LCCC_RET_RAX 1
    # LCCC_RET_RDX 0
    pushq %rbx
    movl (%rdi), %eax
    leal (%rbx, %rax), %ecx
    movl %ecx, %edx
    addl %eax, %esi
    movl $7, %eax
    popq %rbx
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| l.starts_with("movl (%rdi)")),
            "the load must stay: {out:?}"
        );
        assert!(
            out.iter().any(|l| l.starts_with("leal (%rbx, %rax)")),
            "the lea must stay: {out:?}"
        );
    }

    /// An rsp-involving triple never folds. Today the refusal comes from
    /// the liveness oracle (the stack pointer is never dead); the explicit
    /// `fam == REG_RSP` guard beside it is defense in depth, so this test pins
    /// the observable CONTRACT — no `add MEM, %rsp`-shaped rewrite may
    /// ever appear — rather than which guard fires.
    #[test]
    fn rsp_participation_refuses() {
        let asm = "\
.cfi_startproc
    # LCCC_RET_RAX 1
    # LCCC_RET_RDX 0
    pushq %rbx
    movl (%rdi), %eax
    leal (%rsp, %rax), %edx
    movl %edx, %esi
    movl $7, %eax
    popq %rbx
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| *l == "movl (%rdi), %eax"),
            "the load must stay: {out:?}"
        );
        assert!(
            out.iter().any(|l| *l == "leal (%rsp, %rax), %edx"),
            "the lea must stay: {out:?}"
        );
        assert!(
            !out.iter().any(|l| l.starts_with("addl (%rdi)")),
            "no RMW rewrite may materialize: {out:?}"
        );
    }

    /// D is read AFTER its single renamed use: the rename covers only the
    /// use at k — any later read still references the deleted LEA's
    /// definition. Refuse.
    #[test]
    fn result_live_after_use_refuses() {
        let asm = "\
.cfi_startproc
    # LCCC_RET_RAX 1
    # LCCC_RET_RDX 0
    pushq %rbx
    movl (%rdi), %eax
    leal (%rbx, %rax), %ecx
    movl %ecx, %edx
    addl %ecx, %esi
    movl $7, %eax
    popq %rbx
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| l.starts_with("movl (%rdi)")),
            "the load must stay: {out:?}"
        );
        assert!(
            out.iter().any(|l| l.starts_with("leal (%rbx, %rax)")),
            "the lea must stay: {out:?}"
        );
    }

    /// B == X (`leal (%rax, %rax), %ecx`): the folded ADD would read MEM
    /// into the same register whose staged load it replaces — the second
    /// addend would be the STALE pre-load value. Refuse.
    #[test]
    fn base_equals_index_refuses() {
        let asm = "\
.cfi_startproc
    # LCCC_RET_RAX 1
    # LCCC_RET_RDX 0
    pushq %rbx
    movl (%rdi), %eax
    leal (%rax, %rax), %ecx
    movl %ecx, %edx
    movl $7, %eax
    popq %rbx
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| l.starts_with("movl (%rdi)")),
            "the load must stay: {out:?}"
        );
        assert!(
            out.iter().any(|l| l.starts_with("leal (%rax, %rax)")),
            "the lea must stay: {out:?}"
        );
    }

    /// 64-bit form folds symmetrically, renaming inside a memory operand.
    #[test]
    fn wide_form_renames_into_memory_operand() {
        let asm = "\
.cfi_startproc
    # LCCC_RET_RAX 1
    # LCCC_RET_RDX 0
    pushq %rbx
    movq (%rdi), %rax
    leaq (%rbx, %rax), %rcx
    movq (%rcx), %rdx
    movl $1, %eax
    popq %rbx
    ret
.cfi_endproc
";
        let out = run(asm);
        assert!(
            out.iter().any(|l| l == "addq (%rdi), %rbx"),
            "wide form folds: {out:?}"
        );
        assert!(
            out.iter().any(|l| l == "movq (%rbx), %rdx"),
            "the use's memory operand is renamed: {out:?}"
        );
    }
}

#[cfg(test)]
mod loop_hoist_tests {
    use super::*;

    fn run_gpr(asm: &str) -> Vec<String> {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        hoist_loop_invariant_gpr_load(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect()
    }

    fn run_promote(asm: &str) -> Vec<String> {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        promote_loop_invariant_fp_load(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect()
    }

    /// Torture execute/20030613-1.c at -O1, reduced: a `movdqu` struct copy
    /// inside the loop clobbers the loaded slot, so the load must stay.
    #[test]
    fn gpr_hoist_refuses_movdqu_clobbered_slot() {
        let out = run_gpr(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    jmp .LBB2\n",
            ".LBB2:\n",
            "    subl $1, %ebx\n",
            "    testl %ebx, %ebx\n",
            "    jle .LBB4\n",
            ".LBB3:\n",
            "    movdqu 152(%rsp), %xmm0\n",
            "    movdqu %xmm0, 136(%rsp)\n",
            "    movq 136(%rsp), %r11\n",
            "    movq %r11, %rcx\n",
            "    jmp .LBB2\n",
            ".LBB4:\n",
            "    movq %rcx, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(
            out.iter().any(|l| l == "movq 136(%rsp), %r11"),
            "clobbered load must stay:\n{}",
            out.join("\n")
        );
        assert!(
            out.iter().any(|l| l == "jmp .LBB2"),
            "entry jump must stay:\n{}",
            out.join("\n")
        );
    }

    /// A `push` in the loop moves `%rsp`: the hoisted address would differ
    /// from the in-loop address.
    #[test]
    fn gpr_hoist_refuses_push_in_loop() {
        let out = run_gpr(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    jmp .LBB2\n",
            ".LBB2:\n",
            "    subl $1, %ebx\n",
            "    jle .LBB4\n",
            ".LBB3:\n",
            "    pushq %rax\n",
            "    movq 136(%rsp), %r11\n",
            "    addq %r11, %rcx\n",
            "    popq %rax\n",
            "    jmp .LBB2\n",
            ".LBB4:\n",
            "    movq %rcx, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(
            out.iter().any(|l| l == "movq 136(%rsp), %r11"),
            "load under moving %rsp must stay:\n{}",
            out.join("\n")
        );
    }

    /// `%r11` is read after the loop: hoisting would replace the last
    /// iteration's value with the pre-loop one on paths skipping the load.
    #[test]
    fn gpr_hoist_refuses_dest_observed_after_loop() {
        let out = run_gpr(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    jmp .LBB2\n",
            ".LBB2:\n",
            "    subl $1, %ebx\n",
            "    jle .LBB4\n",
            ".LBB3:\n",
            "    testl %edx, %edx\n",
            "    je .LBB5\n",
            "    movq 136(%rsp), %r11\n",
            ".LBB5:\n",
            "    addq %r11, %rcx\n",
            "    jmp .LBB2\n",
            ".LBB4:\n",
            "    movq %r11, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(
            out.iter().any(|l| l == "movq 136(%rsp), %r11"),
            "load with live-after-loop dest must stay:\n{}",
            out.join("\n")
        );
    }

    // ── Rule 6 kill-path pins (audit F1/F4 of PR #591) ─────────────────────
    // The post-loop "kill" must be a PROVEN full redefinition that dominates
    // every later read. Each refusal below is a shape where the first
    // post-loop mention of the destination observes the hoisted value
    // (RMW read, conditional skip, unknown-destination read, partial-write
    // stale high bytes, deep break) and the pass must refuse.

    /// M1: an RMW is not a kill — `addq %rax, %r11` READS the family, so
    /// the hoisted value changes its result.
    #[test]
    fn gpr_hoist_refuses_rmw_after_loop() {
        let out = run_gpr(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    jmp .LBB2\n",
            ".LBB2:\n",
            "    subl $1, %ebx\n",
            "    jle .LBB4\n",
            ".LBB3:\n",
            "    leaq K(%rip), %r11\n",
            "    addq %r11, %rcx\n",
            "    jmp .LBB2\n",
            ".LBB4:\n",
            "    addq %rax, %r11\n",
            "    movq %r11, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(
            out.iter()
                .position(|l| l == "leaq K(%rip), %r11")
                .map(|p| p > out.iter().position(|l| l == ".LBB3:").unwrap())
                .unwrap_or(false),
            "LEA under an RMW-after-loop mention must stay in the loop:\n{}",
            out.join("\n")
        );
    }

    /// M2: a conditional kill does not dominate — the `je` path skips the
    /// `movq %rsi, %r11` and still reads %r11.
    #[test]
    fn gpr_hoist_refuses_conditional_kill_after_loop() {
        let out = run_gpr(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    jmp .LBB2\n",
            ".LBB2:\n",
            "    subl $1, %ebx\n",
            "    jle .LBB4\n",
            ".LBB3:\n",
            "    leaq K(%rip), %r11\n",
            "    addq %r11, %rcx\n",
            "    jmp .LBB2\n",
            ".LBB4:\n",
            "    cmpl $0, %r14d\n",
            "    je .LBB5\n",
            "    movq %rsi, %r11\n",
            ".LBB5:\n",
            "    movq %r11, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(
            out.iter()
                .position(|l| l == "leaq K(%rip), %r11")
                .map(|p| p > out.iter().position(|l| l == ".LBB3:").unwrap())
                .unwrap_or(false),
            "LEA under a non-dominating conditional kill must stay in the loop:\n{}",
            out.join("\n")
        );
    }

    /// M3: an unknown-destination line (a register-based memory store —
    /// classified `Other { dest_reg: REG_NONE }`) that reads the family is a
    /// mention, not a kill — it stores the observed value.
    #[test]
    fn gpr_hoist_refuses_unknown_dest_read_after_loop() {
        let out = run_gpr(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    jmp .LBB2\n",
            ".LBB2:\n",
            "    subl $1, %ebx\n",
            "    jle .LBB4\n",
            ".LBB3:\n",
            "    leaq K(%rip), %r11\n",
            "    addq %r11, %rcx\n",
            "    jmp .LBB2\n",
            ".LBB4:\n",
            "    movq %r11, (%rbx)\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(
            out.iter()
                .position(|l| l == "leaq K(%rip), %r11")
                .map(|p| p > out.iter().position(|l| l == ".LBB3:").unwrap())
                .unwrap_or(false),
            "LEA under an unknown-dest read after the loop must stay in the loop:\n{}",
            out.join("\n")
        );
    }

    /// M4: a partial write leaves the stale high bytes of the hoisted value
    /// for the later full read.
    #[test]
    fn gpr_hoist_refuses_partial_write_after_loop() {
        let out = run_gpr(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    jmp .LBB2\n",
            ".LBB2:\n",
            "    subl $1, %ebx\n",
            "    jle .LBB4\n",
            ".LBB3:\n",
            "    leaq K(%rip), %r11\n",
            "    addq %r11, %rcx\n",
            "    jmp .LBB2\n",
            ".LBB4:\n",
            "    movb $3, %r11b\n",
            "    movq %r11, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(
            out.iter()
                .position(|l| l == "leaq K(%rip), %r11")
                .map(|p| p > out.iter().position(|l| l == ".LBB3:").unwrap())
                .unwrap_or(false),
            "LEA under a partial write after the loop must stay in the loop:\n{}",
            out.join("\n")
        );
    }

    /// The sha256 tail shape (F4 pin): a guarded loop whose destination is
    /// killed by a PROVEN full write in a straight-line tail.  The epilogue
    /// block labels after the kill are harmless — no control transfer routes
    /// around the kill — so the hoist must still fire (regression guard
    /// against over-refusal).
    #[test]
    fn gpr_hoist_fires_on_dominating_kill_after_loop() {
        let out = run_gpr(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    cmpl $0, %edx\n",
            "    jle .LBB4\n",
            ".LBB2:\n",
            "    leaq K(%rip), %r11\n",
            "    addq %r11, %rcx\n",
            "    subl $1, %edx\n",
            "    jg .LBB2\n",
            ".LBB4:\n",
            "    movq %rsi, %r11\n",
            "    addq %r11, %rax\n",
            ".LBB14:\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(
            out.iter()
                .position(|l| l == "leaq K(%rip), %r11")
                .map(|p| p < out.iter().position(|l| l == ".LBB2:").unwrap())
                .unwrap_or(false),
            "dominating kill must permit the guarded-loop hoist above the header:\n{}",
            out.join("\n")
        );
        assert_eq!(
            out.iter().filter(|l| *l == "leaq K(%rip), %r11").count(),
            1,
            "the hoisted LEA replaces the in-loop one:\n{}",
            out.join("\n")
        );
    }

    /// A deep loop exit landing AFTER the kill skips it — the `je` path
    /// reads the destination without passing through the kill.
    #[test]
    fn gpr_hoist_refuses_deep_break_past_kill() {
        let out = run_gpr(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    cmpl $0, %edx\n",
            "    jle .LBB4\n",
            ".LBB2:\n",
            "    leaq K(%rip), %r11\n",
            "    cmpq $5, %rax\n",
            "    je .LBB9\n",
            "    addq %r11, %rcx\n",
            "    subl $1, %edx\n",
            "    jg .LBB2\n",
            ".LBB4:\n",
            "    movq %rsi, %r11\n",
            "    addq %r11, %rax\n",
            "    ret\n",
            ".LBB9:\n",
            "    movq %r11, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(
            out.iter()
                .position(|l| l == "leaq K(%rip), %r11")
                .map(|p| p > out.iter().position(|l| l == ".LBB2:").unwrap())
                .unwrap_or(false),
            "LEA under a deep break past the kill must stay in the loop:\n{}",
            out.join("\n")
        );
    }

    /// The sound shape still fires: no stores, invariant slot, dead dest.
    #[test]
    fn gpr_hoist_fires_on_invariant_load() {
        let out = run_gpr(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    jmp .LBB2\n",
            ".LBB2:\n",
            "    subl $1, %ebx\n",
            "    jle .LBB4\n",
            ".LBB3:\n",
            "    movq 136(%rsp), %r11\n",
            "    addq %r11, %rcx\n",
            "    jmp .LBB2\n",
            ".LBB4:\n",
            "    movq %rcx, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(
            out.iter().any(|l| l == "movq 136(%rsp), %r11")
                && out.iter().position(|l| l == "movq 136(%rsp), %r11")
                    < out.iter().position(|l| l == ".LBB2:"),
            "invariant load must hoist above the header:\n{}",
            out.join("\n")
        );
        assert_eq!(
            out.iter().filter(|l| *l == "jmp .LBB2").count(),
            1,
            "only the back-edge jump remains:\n{}",
            out.join("\n")
        );
    }

    /// A second entry edge (`je` into the body) bypasses the preheader.
    #[test]
    fn gpr_hoist_refuses_second_entry_edge() {
        let out = run_gpr(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    testl %edi, %edi\n",
            "    je .LBB3\n",
            "    jmp .LBB2\n",
            ".LBB2:\n",
            "    subl $1, %ebx\n",
            "    jle .LBB4\n",
            ".LBB3:\n",
            "    movq 136(%rsp), %r11\n",
            "    addq %r11, %rcx\n",
            "    jmp .LBB2\n",
            ".LBB4:\n",
            "    movq %rcx, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(
            out.iter().any(|l| l == "movq 136(%rsp), %r11")
                && out.iter().position(|l| l == "movq 136(%rsp), %r11")
                    > out.iter().position(|l| l == ".LBB3:"),
            "load with a second entry edge must stay in the loop:\n{}",
            out.join("\n")
        );
    }

    /// Rule 4b: a forward edge skipping over the candidate to a use below
    /// vetoes the hoist — the use would read the pre-loop value while the
    /// hoisted load overwrites it.
    #[test]
    fn gpr_hoist_refuses_skip_edge_over_load() {
        let out = run_gpr(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    jmp .LBB2\n",
            ".LBB2:\n",
            ".LBBbody:\n",
            "    testl %edx, %edx\n",
            "    je .LBBskip\n",
            "    movq 48(%rsp), %r11\n",
            ".LBBskip:\n",
            "    addq %r11, %rcx\n",
            "    subl $1, %ebx\n",
            "    jl .LBB2\n",
            ".LBB4:\n",
            "    movq %rcx, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(
            out.iter().any(|l| l == "movq 48(%rsp), %r11")
                && out.iter().position(|l| l == "movq 48(%rsp), %r11")
                    > out.iter().position(|l| l == ".LBBbody:"),
            "load under a skip edge must stay in the loop:\n{}",
            out.join("\n")
        );
    }

    /// Rule 4b precision: an inner backward edge cannot skip the
    /// candidate, so the hoist still fires past it.
    #[test]
    fn gpr_hoist_fires_past_inner_backward_edge() {
        let out = run_gpr(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    jmp .LBB2\n",
            ".LBB2:\n",
            ".LBBbody:\n",
            ".LBBinner:\n",
            "    subl $1, %ebx\n",
            "    jg .LBBinner\n",
            "    movq 48(%rsp), %r11\n",
            "    addq %r11, %rcx\n",
            "    jl .LBB2\n",
            ".LBB4:\n",
            "    movq %rcx, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(
            out.iter().any(|l| l == "movq 48(%rsp), %r11")
                && out.iter().position(|l| l == "movq 48(%rsp), %r11")
                    < out.iter().position(|l| l == ".LBB2:"),
            "load past an inner backward edge must hoist:\n{}",
            out.join("\n")
        );
    }

    /// Same hole class in the FP promoter: a GPR store to the slot breaks
    /// the promoted `%xmm2`.
    #[test]
    fn promote_refuses_gpr_clobbered_slot() {
        let out = run_promote(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    pushq %rbp\n",
            "    movq %rsp, %rbp\n",
            "    movq %rax, -24(%rbp)\n",
            ".LBB2:\n",
            "    subl $1, %ebx\n",
            "    jle .LBB4\n",
            ".LBB3:\n",
            "    movsd -24(%rbp), %xmm0\n",
            "    addsd %xmm0, %xmm1\n",
            "    movq %rdx, -24(%rbp)\n",
            "    jmp .LBB2\n",
            ".LBB4:\n",
            "    movapd %xmm1, %xmm0\n",
            "    popq %rbp\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(
            out.iter().any(|l| l == "movsd -24(%rbp), %xmm0"),
            "clobbered FP load must stay:\n{}",
            out.join("\n")
        );
        assert!(
            !out.iter().any(|l| l == "movapd %xmm2, %xmm0"),
            "no promotion redirect may appear:\n{}",
            out.join("\n")
        );
    }

    /// An rsp-relative load must not pair with an rbp-relative preheader
    /// store that merely shares the numeric offset: the promoted %xmm2
    /// would carry the wrong slot's value.
    #[test]
    fn promote_refuses_base_mismatched_preheader_store() {
        let out = run_promote(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    pushq %rbp\n",
            "    movq %rsp, %rbp\n",
            "    movq %rax, -24(%rbp)\n",
            ".LBB2:\n",
            "    subl $1, %ebx\n",
            "    jle .LBB4\n",
            ".LBB3:\n",
            "    movsd -24(%rsp), %xmm0\n",
            "    addsd %xmm0, %xmm1\n",
            "    jmp .LBB2\n",
            ".LBB4:\n",
            "    movapd %xmm1, %xmm0\n",
            "    popq %rbp\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(
            out.iter().any(|l| l == "movsd -24(%rsp), %xmm0"),
            "base-mismatched load must stay:\n{}",
            out.join("\n")
        );
        assert!(
            !out.iter().any(|l| l == "movapd %xmm2, %xmm0"),
            "no promotion redirect may appear:\n{}",
            out.join("\n")
        );
    }

    fn promotion_fixture(store: &str) -> String {
        format!(
            "foo:\n.cfi_startproc\n pushq %rbp\n movq %rsp, %rbp\n {store}\n.Lhead:\n subl $1, %ebx\n jle .Lexit\n.Lbody:\n movsd -24(%rbp), %xmm0\n addsd %xmm0, %xmm1\n jmp .Lhead\n.Lexit:\n movapd %xmm1, %xmm0\n popq %rbp\n ret\n.cfi_endproc\n"
        )
    }

    #[test]
    fn promote_refuses_partial_preheader_store() {
        for instruction in [
            "movb %al, -24(%rbp)",
            "movb %ah, -24(%rbp)",
            "movw %ax, -24(%rbp)",
            "movl %eax, -24(%rbp)",
        ] {
            let out = run_promote(&promotion_fixture(instruction));
            assert!(
                out.iter().any(|line| line == instruction),
                "{instruction}: {out:?}"
            );
            assert!(
                out.iter().any(|line| line == "movsd -24(%rbp), %xmm0"),
                "{out:?}"
            );
            assert!(
                !out.iter().any(|line| line == "movq %rax, %xmm2"),
                "{out:?}"
            );
        }
    }

    /// SSE2 MOVSD m64 reads the complete slot, not the width of its
    /// preceding GP store. Execute the reviewed instruction contract too.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn partial_preheader_store_native_preserves_other_bytes() {
        let old = 0x3ff8_0000_0010_0000u64;
        let value = 0x8877_6655_4433_2211u64;
        macro_rules! check {
            ($store:literal, $mask:expr, $stored:expr) => {{
                let mut slot = old;
                let result: u64;
                // SAFETY: address points to a live writable eight-byte slot;
                // SSE2 is baseline on x86-64 and every clobber is declared.
                unsafe {
                    std::arch::asm!(
                        $store,
                        "movsd xmm0, qword ptr [rdi]",
                        "movq {result}, xmm0",
                        in("rdi") &mut slot,
                        in("rax") value,
                        result = lateout(reg) result,
                        out("xmm0") _,
                        options(nostack),
                    );
                }
                assert_eq!(result, (old & !$mask) | ($stored & $mask));
                assert_ne!(result, value, "a full MOVQ is not equivalent");
            }};
        }
        check!("mov byte ptr [rdi], al", 0xffu64, value);
        check!("mov byte ptr [rdi], ah", 0xffu64, value >> 8);
        check!("mov word ptr [rdi], ax", 0xffffu64, value);
        check!("mov dword ptr [rdi], eax", 0xffff_ffffu64, value);
    }

    #[test]
    fn promote_preserves_each_pinned_participant() {
        for pinned in ["movq %rax, -24(%rbp)", "movsd -24(%rbp), %xmm0"] {
            let mut store = LineStore::new(promotion_fixture("movq %rax, -24(%rbp)"));
            let mut infos: Vec<_> = (0..store.len())
                .map(|i| classify_line(store.get(i)))
                .collect();
            let at = (0..store.len())
                .find(|&i| store.get(i).trim_ascii() == pinned)
                .unwrap();
            infos[at].pinned = true;
            let original = store.build_result(|_| false);
            assert!(
                !promote_loop_invariant_fp_load(&mut store, &mut infos),
                "{pinned}"
            );
            assert_eq!(store.build_result(|_| false), original);
            assert!(infos[at].pinned);
        }
    }

    /// Textbook promotion shape (with a real frame-pointer prologue, which
    /// the slot-liveness oracle requires): the preheader store becomes the
    /// %xmm2 definition and the body load becomes a register copy.
    #[test]
    fn promote_fires_on_textbook_shape() {
        let out = run_promote(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    pushq %rbp\n",
            "    movq %rsp, %rbp\n",
            "    movq %rax, -24(%rbp)\n",
            ".LBB2:\n",
            "    subl $1, %ebx\n",
            "    jle .LBB4\n",
            ".LBB3:\n",
            "    movsd -24(%rbp), %xmm0\n",
            "    addsd %xmm0, %xmm1\n",
            "    jmp .LBB2\n",
            ".LBB4:\n",
            "    movapd %xmm1, %xmm0\n",
            "    popq %rbp\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        assert!(
            out.iter().any(|l| l == "movq %rax, %xmm2"),
            "preheader store must become the %xmm2 definition:\n{}",
            out.join("\n")
        );
        assert!(
            out.iter().any(|l| l == "movapd %xmm2, %xmm0"),
            "body load must redirect to %xmm2:\n{}",
            out.join("\n")
        );
        assert!(
            !out.iter().any(|l| l == "movsd -24(%rbp), %xmm0"),
            "original body load must be gone:\n{}",
            out.join("\n")
        );
    }

    // ── Fall-through (guarded-loop) insertion placement ──────────────────
    //
    // The fall-through entry INSERT path (new with the rip-relative LEA
    // candidate class) had no unit pins — only the shell gate
    // (`check_lea_hoist_rorx.sh`) exercised it end-to-end.  These pins
    // cover the placement mechanics directly: after the guard's jcc and
    // BEFORE the alignment run (so `.p2align` stays adjacent to the
    // header), the zero-trip LOAD refusal, the boundary-class rules, and
    // the entry-uniqueness / register-lifetime refusals through the
    // insert path.

    /// The golden guarded shape: the loop is entered by falling through
    /// the guard's conditional, and the pure rip-relative LEA hoists to
    /// directly after the `jcc` — before the `.p2align` run, keeping the
    /// alignment adjacent to the header exactly as emitted.
    #[test]
    fn lea_fallthrough_hoist_places_after_guard_before_alignment() {
        let out = run_gpr(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    testl %edi, %edi\n",
            "    je .LBB4\n",
            "    .p2align 4\n",
            ".LBB2:\n",
            "    subl $1, %ebx\n",
            "    jle .LBB4\n",
            ".LBB3:\n",
            "    leaq .Lk_table(%rip), %r11\n",
            "    movl (%r11,%rbx,4), %r15d\n",
            "    addl %r15d, %ecx\n",
            "    jmp .LBB2\n",
            ".LBB4:\n",
            "    movl %ecx, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        let lea_pos = out
            .iter()
            .position(|l| l == "leaq .Lk_table(%rip), %r11")
            .expect("the hoisted LEA must exist");
        assert_eq!(
            out.iter()
                .filter(|l| *l == "leaq .Lk_table(%rip), %r11")
                .count(),
            1,
            "exactly one LEA — the in-loop copy must be gone:\n{}",
            out.join("\n")
        );
        let guard_pos = out
            .iter()
            .position(|l| l == "je .LBB4")
            .expect("the guard must survive");
        let align_pos = out
            .iter()
            .position(|l| l == ".p2align 4")
            .expect("the alignment directive must survive");
        let header_pos = out
            .iter()
            .position(|l| l == ".LBB2:")
            .expect("the header label must survive");
        assert!(
            guard_pos < lea_pos && lea_pos < align_pos && align_pos < header_pos,
            "placement must be guard < LEA < .p2align < header (alignment stays \
             adjacent to the header):\n{}",
            out.join("\n")
        );
        assert!(
            out.iter().any(|l| l == "movl (%r11,%rbx,4), %r15d"),
            "the in-loop consumer must survive:\n{}",
            out.join("\n")
        );
    }

    /// A `Label` boundary (unguarded preheader label above the alignment
    /// run) is a live placement too: every edge into the label falls
    /// through the insertion point.
    #[test]
    fn lea_fallthrough_hoist_label_boundary() {
        let out = run_gpr(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    xorl %ebx, %ebx\n",
            ".LBBpre:\n",
            "    .p2align 4\n",
            ".LBB2:\n",
            "    subl $1, %r13d\n",
            "    jle .LBB4\n",
            ".LBB3:\n",
            "    leaq .Lk_table(%rip), %r11\n",
            "    movl (%r11,%r13,4), %r15d\n",
            "    addl %r15d, %ecx\n",
            "    jmp .LBB2\n",
            ".LBB4:\n",
            "    movl %ecx, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        let lea_pos = out
            .iter()
            .position(|l| l == "leaq .Lk_table(%rip), %r11")
            .expect("the hoisted LEA must exist");
        let pre_pos = out
            .iter()
            .position(|l| l == ".LBBpre:")
            .expect("the preheader label must survive");
        let align_pos = out
            .iter()
            .position(|l| l == ".p2align 4")
            .expect("the alignment directive must survive");
        assert!(
            pre_pos < lea_pos && lea_pos < align_pos,
            "placement must be label < LEA < .p2align:\n{}",
            out.join("\n")
        );
        assert_eq!(
            out.iter()
                .filter(|l| *l == "leaq .Lk_table(%rip), %r11")
                .count(),
            1,
            "exactly one LEA:\n{}",
            out.join("\n")
        );
    }

    /// Zero-trip safety: a LOAD may never take the fall-through
    /// insertion — it would execute even when the guard skips the loop
    /// body entirely, and a load may fault.  The identical shape with a
    /// pure LEA hoists (`lea_fallthrough_hoist_places_...` above), so
    /// this pin is discriminating: only the load class is refused.
    #[test]
    fn lea_fallthrough_refuses_load_candidate() {
        let out = run_gpr(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    testl %edi, %edi\n",
            "    je .LBB4\n",
            "    .p2align 4\n",
            ".LBB2:\n",
            "    subl $1, %ebx\n",
            "    jle .LBB4\n",
            ".LBB3:\n",
            "    movq 136(%rsp), %r11\n",
            "    addq %r11, %rcx\n",
            "    jmp .LBB2\n",
            ".LBB4:\n",
            "    movq %rcx, %rax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        let load_pos = out
            .iter()
            .position(|l| l == "movq 136(%rsp), %r11")
            .expect("the load must survive");
        let body_pos = out
            .iter()
            .position(|l| l == ".LBB3:")
            .expect("the body label must survive");
        assert!(
            load_pos > body_pos,
            "a load must stay inside the loop on a fall-through entry \
             (zero-trip fault safety):\n{}",
            out.join("\n")
        );
        let guard_pos = out
            .iter()
            .position(|l| l == "je .LBB4")
            .expect("the guard must survive");
        let align_pos = out
            .iter()
            .position(|l| l == ".p2align 4")
            .expect("the alignment directive must survive");
        assert!(
            align_pos == guard_pos + 1,
            "nothing may be inserted between the guard and the alignment \
             run for a load candidate:\n{}",
            out.join("\n")
        );
    }

    /// An unconditional `jmp` above the directive run cuts the
    /// fall-through; combined with the zero-entries requirement the loop
    /// is unreachable, so an insertion there would be dead code.  The
    /// boundary set must be `CondJmp | Label` only.  (Discriminating for
    /// the boundary-class fix: the pre-fix tree inserts here.)
    #[test]
    fn lea_fallthrough_refuses_unconditional_jmp_boundary() {
        let out = run_gpr(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    jmp .Lafter\n",
            "    .p2align 4\n",
            ".LBB2:\n",
            "    subl $1, %ebx\n",
            "    jle .LBB4\n",
            ".LBB3:\n",
            "    leaq .Lk_table(%rip), %r11\n",
            "    movl (%r11,%rbx,4), %r15d\n",
            "    addl %r15d, %ecx\n",
            "    jmp .LBB2\n",
            ".LBB4:\n",
            "    movl %ecx, %eax\n",
            ".Lafter:\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        let lea_pos = out
            .iter()
            .position(|l| l == "leaq .Lk_table(%rip), %r11")
            .expect("the LEA must survive in the loop");
        let header_pos = out
            .iter()
            .position(|l| l == ".LBB2:")
            .expect("the header label must survive");
        assert!(
            lea_pos > header_pos,
            "no insertion after an unconditional jmp — the loop below it is \
             unreachable, the placement would be dead code:\n{}",
            out.join("\n")
        );
        assert_eq!(
            out.iter()
                .filter(|l| *l == "leaq .Lk_table(%rip), %r11")
                .count(),
            1,
            "exactly one LEA:\n{}",
            out.join("\n")
        );
    }

    /// Only the pure rip-relative form is a candidate: a base or
    /// index/scale LEA reads a register, so hoisting it above the loop
    /// changes which value feeds the address computation.
    #[test]
    fn lea_fallthrough_refuses_base_or_index_lea() {
        for lea in ["leaq 8(%rbx), %r11", "leaq (%r12,%rbx,4), %r11"] {
            let out = run_gpr(&format!(
                concat!(
                    "foo:\n",
                    ".cfi_startproc\n",
                    "    testl %edi, %edi\n",
                    "    je .LBB4\n",
                    "    .p2align 4\n",
                    ".LBB2:\n",
                    "    subl $1, %ebx\n",
                    "    jle .LBB4\n",
                    ".LBB3:\n",
                    "    {lea}\n",
                    "    movq (%r11), %r15\n",
                    "    addq %r15, %rcx\n",
                    "    jmp .LBB2\n",
                    ".LBB4:\n",
                    "    movq %rcx, %rax\n",
                    "    ret\n",
                    ".cfi_endproc\n",
                ),
                lea = lea
            ));
            let lea_pos = out
                .iter()
                .position(|l| l == lea)
                .unwrap_or_else(|| panic!("`{lea}` must survive:\n{}", out.join("\n")));
            let header_pos = out
                .iter()
                .position(|l| l == ".LBB2:")
                .expect("the header label must survive");
            assert!(
                lea_pos > header_pos,
                "`{lea}` reads a register — it must stay inside the loop:\n{}",
                out.join("\n")
            );
        }
    }

    /// Fall-through mode demands ZERO jump edges into the loop: a guard
    /// that jumps straight into the body is a second entry bypassing the
    /// insertion point (`loop_entry_is_unique` fall-through arm).
    #[test]
    fn lea_fallthrough_refuses_second_entry() {
        let out = run_gpr(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    testl %edi, %edi\n",
            "    je .LBB3\n",
            "    .p2align 4\n",
            ".LBB2:\n",
            "    subl $1, %ebx\n",
            "    jle .LBB4\n",
            ".LBB3:\n",
            "    leaq .Lk_table(%rip), %r11\n",
            "    movl (%r11,%rbx,4), %r15d\n",
            "    addl %r15d, %ecx\n",
            "    jmp .LBB2\n",
            ".LBB4:\n",
            "    movl %ecx, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        let lea_pos = out
            .iter()
            .position(|l| l == "leaq .Lk_table(%rip), %r11")
            .expect("the LEA must survive");
        let body_pos = out
            .iter()
            .position(|l| l == ".LBB3:")
            .expect("the body label must survive");
        assert!(
            lea_pos > body_pos,
            "a jump edge into the body bypasses the insertion point — the \
             hoist must be refused:\n{}",
            out.join("\n")
        );
        let guard_pos = out
            .iter()
            .position(|l| l == "je .LBB3")
            .expect("the guard must survive");
        let align_pos = out
            .iter()
            .position(|l| l == ".p2align 4")
            .expect("the alignment directive must survive");
        assert!(
            align_pos == guard_pos + 1,
            "nothing may be inserted after the guard when the entry is not \
             unique:\n{}",
            out.join("\n")
        );
    }

    /// Rule 5 through the insert path: the destination's OLD value is
    /// read before the LEA inside the loop, so hoisting would clobber a
    /// live pre-loop value on the first iteration.
    #[test]
    fn lea_fallthrough_refuses_live_old_value() {
        let out = run_gpr(concat!(
            "foo:\n",
            ".cfi_startproc\n",
            "    movq %rdi, %r11\n",
            "    testl %edi, %edi\n",
            "    je .LBB4\n",
            "    .p2align 4\n",
            ".LBB2:\n",
            "    subl $1, %ebx\n",
            "    jle .LBB4\n",
            ".LBB3:\n",
            "    addq %r11, %rcx\n",
            "    leaq .Lk_table(%rip), %r11\n",
            "    movl (%r11,%rbx,4), %r15d\n",
            "    addl %r15d, %ecx\n",
            "    jmp .LBB2\n",
            ".LBB4:\n",
            "    movl %ecx, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
        ));
        let lea_pos = out
            .iter()
            .position(|l| l == "leaq .Lk_table(%rip), %r11")
            .expect("the LEA must survive");
        let body_pos = out
            .iter()
            .position(|l| l == ".LBB3:")
            .expect("the body label must survive");
        assert!(
            lea_pos > body_pos,
            "the old %r11 is read on the first iteration — the hoist must \
             be refused (Rule 5 via the insert path):\n{}",
            out.join("\n")
        );
    }
}

#[cfg(test)]
mod broadcast_fold_tests {
    use super::*;

    fn run(asm: &str) -> Vec<String> {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        fold_broadcast_load_into_broadcast(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect()
    }

    /// matmul k-loop shape: the staged load dies at the broadcast.
    #[test]
    fn fires_on_staged_matmul_pair() {
        // Staged on %xmm2 (not the matmul-verbatim %xmm1: %xmm0/%xmm1 are
        // FP-return registers, live at a signature-less fragment's `ret`).
        let out = run(concat!(
            "    vmovsd (%r10), %xmm2\n",
            "    vbroadcastsd %xmm2, %ymm2\n",
            "    vfmadd231pd (%r8), %ymm2, %ymm0\n",
            "    ret\n",
        ));
        assert!(
            out.iter().any(|l| l == "vbroadcastsd (%r10), %ymm2"),
            "staged load must fold into the broadcast:\n{}",
            out.join("\n")
        );
        assert!(
            !out.iter().any(|l| l.starts_with("vmovsd ")),
            "staging load must be gone:\n{}",
            out.join("\n")
        );
    }

    /// Cross-register staging (`%xmm3` -> `%ymm7`) folds when dead.
    #[test]
    fn fires_cross_register_with_dead_stage() {
        let out = run(concat!(
            "    movsd 16(%rax), %xmm3\n",
            "    vbroadcastsd %xmm3, %ymm7\n",
            "    vmovupd %ymm7, (%rdx)\n",
            "    ret\n",
        ));
        assert!(
            out.iter().any(|l| l == "vbroadcastsd 16(%rax), %ymm7"),
            "cross-register staged load must fold:\n{}",
            out.join("\n")
        );
    }

    /// `ss` width pair folds into `vbroadcastss`-from-memory.
    #[test]
    fn fires_ss_pair() {
        let out = run(concat!(
            "    vmovss (%rsi), %xmm4\n",
            "    vbroadcastss %xmm4, %ymm5\n",
            "    ret\n",
        ));
        assert!(
            out.iter().any(|l| l == "vbroadcastss (%rsi), %ymm5"),
            "ss pair must fold:\n{}",
            out.join("\n")
        );
    }

    /// A later reader of the staging register vetoes the fold (DST != D
    /// leaves the loaded value in D in the original sequence).
    #[test]
    fn refuses_live_stage_register() {
        let out = run(concat!(
            "    vmovsd (%r10), %xmm3\n",
            "    vbroadcastsd %xmm3, %ymm7\n",
            "    vaddsd %xmm3, %xmm0, %xmm0\n",
            "    ret\n",
        ));
        assert!(
            out.iter().any(|l| l == "vmovsd (%r10), %xmm3"),
            "live staging load must survive:\n{}",
            out.join("\n")
        );
        assert!(
            out.iter().any(|l| l == "vbroadcastsd %xmm3, %ymm7"),
            "broadcast must keep its register source:\n{}",
            out.join("\n")
        );
    }

    /// Width mismatch (`ss` load, `sd` broadcast) must not fold.
    #[test]
    fn refuses_width_mismatch() {
        let out = run(concat!(
            "    vmovss (%rsi), %xmm0\n",
            "    vbroadcastsd %xmm0, %ymm5\n",
            "    ret\n",
        ));
        assert!(
            out.iter().any(|l| l == "vmovss (%rsi), %xmm0"),
            "mismatched-width load must survive:\n{}",
            out.join("\n")
        );
    }

    /// Legacy `movsd` preserves bits 255:64 of %ymmD where the VEX
    /// broadcast zeroes them: same-register staging plus a later %ymmD
    /// read must NOT fold.
    #[test]
    fn refuses_legacy_self_broadcast_with_later_ymm_read() {
        let out = run(concat!(
            "    movsd (%r10), %xmm2\n",
            "    vbroadcastsd %xmm2, %ymm2\n",
            "    vmovupd %ymm2, (%rdx)\n",
            "    ret\n",
        ));
        assert!(
            out.iter().any(|l| l == "movsd (%r10), %xmm2"),
            "legacy self-broadcast with a later ymm read must survive:\n{}",
            out.join("\n")
        );
    }

    /// Register-to-register staging has no memory to fold.
    #[test]
    fn refuses_register_source() {
        let out = run(concat!(
            "    vmovsd %xmm2, %xmm1\n",
            "    vbroadcastsd %xmm1, %ymm1\n",
            "    ret\n",
        ));
        assert!(
            out.iter().any(|l| l == "vmovsd %xmm2, %xmm1"),
            "register staging must survive:\n{}",
            out.join("\n")
        );
    }
    #[test]
    fn movq_extension_fusion_rejects_xmm_for_every_consumer() {
        use super::super::super::types::classify_line;
        use crate::backend::peephole_common::LineStore;

        let run = |asm: &str| -> Vec<String> {
            let mut store = LineStore::new(asm.to_string());
            let mut infos: Vec<_> = (0..store.len())
                .map(|i| classify_line(store.get(i)))
                .collect();
            super::fuse_movq_ext_truncation(&mut store, &mut infos);
            (0..store.len())
                .filter(|&i| !infos[i].is_nop())
                .map(|i| store.get(i).trim_ascii().to_string())
                .filter(|line| !line.is_empty())
                .collect()
        };

        // XMM->RAX is classified as a producer but has no byte/word/dword GPR
        // aliases. Exercise every consumer arm: removing the REG_GP_MAX guard
        // must make this test panic or manufacture an invalid alias.
        let consumers = [
            ("movl %eax, %eax", "movl %r10d, %eax"),
            ("movslq %eax, %rax", "movslq %r10d, %rax"),
            ("cltq", "movslq %r10d, %rax"),
            ("movzbq %al, %rax", "movzbl %r10b, %eax"),
            ("movzwq %ax, %rax", "movzwl %r10w, %eax"),
            ("movsbq %al, %rax", "movsbq %r10b, %rax"),
        ];
        for (consumer, fused) in consumers {
            let xmm = format!("    movq %xmm2, %rax\n    {consumer}\n");
            assert_eq!(
                run(&xmm),
                xmm.lines()
                    .map(str::trim_ascii)
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
                "XMM source reached the {consumer} fusion"
            );

            let gpr = format!("    movq %r10, %rax\n    {consumer}\n");
            assert_eq!(
                run(&gpr),
                vec![fused],
                "plain GPR control for {consumer} must still fuse"
            );
        }
    }

    #[test]
    fn vector_self_moves_of_every_spelling_are_deleted_and_nothing_else_is() {
        use super::super::super::types::classify_line;
        use crate::backend::peephole_common::LineStore;
        let run = |asm: &str| -> Vec<String> {
            let mut store = LineStore::new(asm.to_string());
            let mut infos: Vec<_> = (0..store.len())
                .map(|i| classify_line(store.get(i)))
                .collect();
            super::eliminate_vector_self_moves(&mut store, &mut infos);
            (0..store.len())
                .filter(|&i| !infos[i].is_nop())
                .map(|i| store.get(i).trim_ascii().to_string())
                .filter(|t| !t.is_empty())
                .collect()
        };
        // Deleted: every register-to-register spelling with all operands equal.
        for line in [
            "movsd %xmm0, %xmm0",
            "movss %xmm7, %xmm7",
            "movapd %xmm1, %xmm1",
            "movaps %xmm15, %xmm15",
            "movupd %xmm2, %xmm2",
            "vmovsd %xmm3, %xmm3, %xmm3",
            "vmovss %xmm4, %xmm4, %xmm4",
            "vmovapd %ymm5, %ymm5",
            "vmovdqu %ymm6, %ymm6",
            "vmovdqa %zmm6, %zmm6",
        ] {
            assert!(
                run(&format!("    {line}\n")).is_empty(),
                "{line} should be deleted"
            );
        }
        // Kept: anything that moves data or names memory.
        for line in [
            "movsd %xmm0, %xmm1",
            "movsd %xmm0, (%rax)",
            "movsd (%rax), %xmm0",
            "vmovsd %xmm3, %xmm3, %xmm4",
            "vmovsd %xmm3, %xmm4, %xmm3",
            "vmovsd 8(%rsp), %xmm3",
            "vmovsd %xmm3, 8(%rsp)",
            "movq %xmm0, %rax",
            "movq %rax, %xmm0",
            "movq %xmm1, %xmm1",
            "movd %xmm1, %xmm1",
            "movsd %xmm10, %xmm1",
        ] {
            assert_eq!(
                run(&format!("    {line}\n")),
                vec![line.to_string()],
                "{line} must stay"
            );
        }
    }

    #[test]
    fn vex_self_move_barrier_fallback_uses_whole_file_wider_mentions() {
        use super::super::super::types::classify_line;
        use crate::backend::peephole_common::LineStore;
        let run = |asm: &str| -> Vec<String> {
            let mut store = LineStore::new(asm.to_string());
            let mut infos: Vec<_> = (0..store.len())
                .map(|i| classify_line(store.get(i)))
                .collect();
            super::eliminate_vector_self_moves(&mut store, &mut infos);
            (0..store.len())
                .filter(|&i| !infos[i].is_nop())
                .map(|i| store.get(i).trim_ascii().to_string())
                .filter(|t| !t.is_empty())
                .collect()
        };
        // A wider use behind a call barrier keeps the zeroing self-move.
        assert_eq!(
            run("    vmovdqu %xmm5, %xmm5\n    call foo\n    vaddpd %ymm5, %ymm5, %ymm5\n"),
            vec![
                "vmovdqu %xmm5, %xmm5".to_string(),
                "call foo".to_string(),
                "vaddpd %ymm5, %ymm5, %ymm5".to_string()
            ]
        );
        // The only wider mention is a %ymm5 self-move deleted earlier in the
        // same run: it stops counting, so the %xmm5 self-move is deleted too.
        assert_eq!(
            run("    vmovdqu %ymm5, %ymm5\n    vmovdqu %xmm5, %xmm5\n    call foo\n"),
            vec!["call foo".to_string()]
        );
        // With a real %zmm5 use present the %ymm5 self-move survives, and in
        // turn keeps the %xmm5 self-move alive through the barrier fallback.
        assert_eq!(
            run(
                "    vmovdqu %ymm5, %ymm5\n    vmovdqu %xmm5, %xmm5\n    call foo\n    vaddpd %zmm5, %zmm5, %zmm5\n"
            ),
            vec![
                "vmovdqu %ymm5, %ymm5".to_string(),
                "vmovdqu %xmm5, %xmm5".to_string(),
                "call foo".to_string(),
                "vaddpd %zmm5, %zmm5, %zmm5".to_string()
            ]
        );
        // %ymm16 is not a wider mention of %xmm1 (whole-token rule).
        assert_eq!(
            run("    vmovdqu %xmm1, %xmm1\n    call foo\n    vaddpd %ymm16, %ymm16, %ymm16\n"),
            vec![
                "call foo".to_string(),
                "vaddpd %ymm16, %ymm16, %ymm16".to_string()
            ]
        );
        // Barrier-dense shape that used to make the pass quadratic (a fresh
        // whole-file scan per candidate): every self-move is still deleted.
        let mut dense = String::new();
        for k in 0..2000usize {
            dense.push_str(&format!(
                "    vmovdqu %xmm{}, %xmm{}\n    addq %rax, %rbx\n    addq %rax, %rcx\n    call foo\n",
                k % 16,
                k % 16
            ));
        }
        let out = run(&dense);
        assert_eq!(out.len(), 6000);
        assert!(out.iter().all(|l| !l.starts_with("vmovdqu")));
    }

    /// `vmovq`/`vmovd` register self-moves are NOT no-ops and must survive.
    ///
    /// Measured on hardware (Zen 4, AVX2): `vmovq %xmm1, %xmm1` encodes as
    /// VEX.128.F3.0F 7E and ZEROES bits 127:64 of the register (same for the
    /// legacy `movq` twin); `vmovd %xmm1, %xmm1` has no VEX encoding (GAS
    /// picks an EVEX one that faults without AVX-512) and would zero bits
    /// 127:32.  A later full-width read of the register — exactly the
    /// `movapd` in the fixture below — observes the difference, and the
    /// vzeroupper invariant this pass's other deletions rely on covers only
    /// the half ABOVE the register, never the upper half of the `%xmm`
    /// itself.  Deleting the line would silently un-zero live bits.
    #[test]
    fn self_moves_that_zero_upper_bits_must_survive() {
        use super::super::super::types::classify_line;
        use crate::backend::peephole_common::LineStore;
        let run = |asm: &str| -> Vec<String> {
            let mut store = LineStore::new(asm.to_string());
            let mut infos: Vec<_> = (0..store.len())
                .map(|i| classify_line(store.get(i)))
                .collect();
            super::eliminate_vector_self_moves(&mut store, &mut infos);
            (0..store.len())
                .filter(|&i| !infos[i].is_nop())
                .map(|i| store.get(i).trim_ascii().to_string())
                .filter(|t| !t.is_empty())
                .collect()
        };
        for zeroing in ["vmovq %xmm1, %xmm1", "vmovd %xmm1, %xmm1"] {
            let out = run(&format!("    {zeroing}\n    movapd %xmm1, %xmm5\n"));
            assert_eq!(
                out,
                vec![zeroing.to_string(), "movapd %xmm1, %xmm5".to_string()],
                "a zeroing self-move is code, not noise:\n{}",
                out.join("\n")
            );
        }
    }
}

// ── Shift-into-addressing-mode folding ──────────────────────────────────────

/// Fold an index's `shl` into the SIB scale of the address computation:
///
/// ```text
///   shlq $3, %rax                 leaq (%r9, %rax, 8), %r9
///   addq %rax, %r9          →     (then the existing LEA-splicing passes fold
///                                  the result into the memory operand:
///                                  `addq $1, (%r9,%rax,8)`)
/// ```
///
/// `a[i]`, `p->arr[i]`, `table[idx]++` and every other scaled index lowers as
/// an explicit shift on the IR side (the frontend scales by `sizeof`), and the
/// x86 addressing mode can carry that scale for free.  Measured on
/// tests/benchmark/programs/histogram.c (`bins[bytes[i]]++`), Callgrind at
/// `-O2 -march=x86-64-v3`: this is worth two instructions per element on top of
/// the RMW fold -- `shl` plus `add` become one `lea`, and the LEA-splicing pass
/// then folds that `lea` into the memory operand, leaving GCC's exact
/// `addq $1, (%r9,%rax,8)` shape.
///
/// The fold is legal only when:
///
/// * the add is 64-bit (`addq`).  A 32-bit `addl` zero-extends the upper half
///   of its destination; `lea` never does, so the rewrite would change the
///   upper 32 bits of the base register;
/// * the shift is by 1, 2 or 3 bits -- the encodable SIB scales;
/// * the shift's destination register is dead after the add.  The fold DELETES
///   its definition, so the register reverts to holding the pre-shift value:
///   any other reader would see a different number.  (`provably_dead_lv`'s
///   whole-function uniqueness proof settles the common case where the shifted
///   temporary is a one-use value);
/// * the add's source is not its own destination (`addq %rax, %rax` doubles;
///   `leaq (%rax,%rax,8)` multiplies by nine), and neither operand is
///   `%rsp`/`%rbp`, which cannot be encoded in the SIB index field (only `%rbp`
///   when it is also the base is unencodable; `%rsp` never is);
/// * the flags are dead after the add.  `shl` and `add` both write flags;
///   `lea` writes none, so a later `jcc`/`setcc`/`adc` would read stale ones.
///
/// `addq %R, %R` (a doubling, i.e. a shift by one) is folded as well: the same
/// rewrite produces `leaq (%R, %R, 2), %R`.
pub(super) fn fold_shift_into_sib(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let len = store.len();
    let mut dead = LazyDeadness::new();
    let mut changed = false;
    let mut i = 0;
    while i < len {
        if infos[i].is_nop() || infos[i].pinned {
            i += 1;
            continue;
        }
        let ti = infos[i].trimmed(store.get(i));
        // Form A: `shlq $K, %R` (K = 1..3, the encodable SIB scales).
        // Form B: `addq %R, %R` -- a doubling, i.e. a shift by one.
        let (shifted_reg, scale) = match parse_shift_imm(&ti) {
            Some((k, reg)) if (1..=3).contains(&k) => (reg.to_string(), 1u32 << k),
            _ => match parse_self_doubling(&ti) {
                Some(reg) => (reg.to_string(), 2u32),
                None => {
                    i += 1;
                    continue;
                }
            },
        };
        let shifted_fam = register_family_fast(&shifted_reg);
        if shifted_fam == REG_NONE || shifted_fam > REG_GP_MAX {
            i += 1;
            continue;
        }
        // A SIB index field cannot name `%rsp` (that encoding means "no index"),
        // and `%rbp` as an index forces an extra displacement byte; both are
        // rejected so the produced instruction has exactly one encoding and the
        // text round-trips through the assembler unchanged.
        if shifted_reg == "%rsp" || shifted_reg == "%rbp" {
            i += 1;
            continue;
        }

        // Find the consumer: an `addq` naming the shifted register, within a
        // bounded window and never across a barrier.
        //
        // The add is routinely NOT adjacent.  The backend materialises a
        // rematerialised `GlobalAddr` as a `lea` right where its value is
        // needed, so the measured shape is
        //
        //     shlq $3, %rax
        //     leaq bins(%rip), %r9     <- GlobalAddr remat, in between
        //     addq %rax, %r9
        //
        // Intervening lines are allowed only while they cannot observe the
        // difference the fold makes:
        //
        // * none may MENTION the shifted register.  A reader would see the
        //   unshifted value once the `shl` is deleted, and a writer would make
        //   the `lea`'s scaled read consume the new value where the deleted
        //   `add` consumed the shifted one;
        // * none may READ the flags.  The deleted `shl` produced the flags a
        //   reader would see; the `lea` replacing the add writes none.  A flag
        //   WRITER is harmless -- the fold separately requires the flags to be
        //   dead after the add.
        // Debug attribution does not consume the instruction budget. In
        // particular a .loc per instruction must not change -g codegen.
        // Width pairing: a `shll` consumer is `addl` (32-bit), `shlq` is
        // `addq`.  The 32-bit pair folds to `leal` — a 32-bit lea zero-extends
        // exactly like `shll`+`addl` did, and scaled low-32 arithmetic is
        // congruent mod 2^32 whatever the upper halves hold.
        let mnem = ti.split_whitespace().next().unwrap_or("");
        let shift_w = match mnem {
            "shll" | "sall" => 'l',
            "shlq" | "salq" => 'q',
            _ => {
                i += 1;
                continue;
            }
        };
        let add_prefix = format!("add{shift_w} ");
        const WINDOW: usize = 6;
        let mut j = next_non_debug(store, infos, i + 1, len);
        let mut steps = 0usize;
        let mut add_rest: Option<String> = None;
        let mut consumer: Option<usize> = None;
        while j < len && steps <= WINDOW && !infos[j].is_barrier() && !infos[j].pinned {
            let t = infos[j].trimmed(store.get(j));
            if let Some(rest) = t.strip_prefix(add_prefix.as_str()) {
                if rest.contains(&shifted_reg) {
                    add_rest = Some(rest.to_string());
                    consumer = Some(j);
                }
                break;
            }
            // The register test must see the instruction the CPU executes,
            // not just the spelling: `cqto` and `idivq %r11` name their
            // operands implicitly (`%rdx`, and the `%rax:%rdx`
            // dividend/quotient pair), so a textual scan sails past them.
            // `LineInfo::reg_refs` is the classified mask -- explicit
            // spellings OR'd with `implicit_reg_refs` -- and is the oracle
            // every other pass in this crate uses for "does this line touch
            // that family".  The counterexample the textual test missed:
            //
            //     shlq $3, %rax
            //     cqto                  <- implicit %rax read (sign-extends it)
            //     idivq %r11            <- implicit %rax write (the quotient)
            //     addq %rax, %r9
            //
            // deleting the `shl` and folding the add into
            // `leaq (%r9,%rax,8), %r9` scales the QUOTIENT by eight.
            if infos[j].reg_refs & (1u16 << shifted_fam) != 0 {
                consumer = Some(j);
                break;
            }
            if matches!(flags_effect(t), FlagsEffect::Reads) {
                break;
            }
            steps += 1;
            j = next_non_debug(store, infos, j + 1, len);
        }
        // Absolute-symbol form (non-PIC): the shifted register is consumed
        // as the bare base of a memory operand, `OP sym+d(%R)`, and the SIB
        // index slot carries the scale instead: `OP sym+d(, %R, 2^k)`.
        if let Some(cj) = consumer
            && let Some(new_line) =
                shift_into_mem_index(store, infos, &mut dead, i, cj, &shifted_reg, scale)
        {
            replace_line(store, &mut infos[cj], cj, new_line);
            mark_nop(&mut infos[i]);
            dead.invalidate(store, infos, cj);
            changed = true;
            i = cj + 1;
            continue;
        }
        let Some(rest) = add_rest else {
            i += 1;
            continue;
        };
        let Some((src, dst)) = split_two_operands(&rest) else {
            i += 1;
            continue;
        };
        if !dst.starts_with('%') || dst.contains('(') {
            i += 1;
            continue;
        }
        let dst_fam = register_family_fast(dst);
        if dst_fam == REG_NONE || dst_fam > REG_GP_MAX {
            i += 1;
            continue;
        }
        // Two consumer shapes fold.  Their form: the add's SOURCE is the
        // shifted register (`shl; add shifted, base`), the destination is the
        // base.  In-place form: the add's DESTINATION is the shifted register
        // (`shl; add src, shifted`), the source becomes the base.
        let in_place = src != shifted_reg && dst == shifted_reg;
        if src != shifted_reg && !in_place {
            i += 1;
            continue;
        }
        // `addq %rax, %rax` doubles -- that is the `parse_self_doubling` form
        // and already carries its own scale.  For the `shl` form the base must
        // be a different register, or the rewrite would compute
        // `base + base*scale` instead of `base + shifted_source`.
        if !in_place && dst == shifted_reg && scale != 2 {
            i += 1;
            continue;
        }
        if !in_place && (dst == "%rsp" || dst == "%rbp") {
            i += 1;
            continue;
        }
        if in_place && (shifted_reg == "%rsp" || shifted_reg == "%rbp") {
            i += 1;
            continue;
        }
        if !all_editable(infos, &[i, j]) {
            i += 1;
            continue;
        }
        // Their form deletes a definition whose register reverts to its
        // pre-shift value, so no other reader may exist.  The in-place form
        // keeps the register's post-add meaning (the lea writes the same
        // destination), so nothing else can observe the deleted shift: the
        // window already proved no line between the shift and the add touches
        // the shifted register.
        if !in_place && !dead.dead_after(store, infos, j, shifted_fam, &[i, j]) {
            i += 1;
            continue;
        }
        // `lea` writes no flags; `shl`+`add` did.
        if !flags_dead_after(store, infos, j + 1) {
            i += 1;
            continue;
        }
        // Both operands keep their `%`: line classification, `reg_refs` and
        // every liveness scan in this module find registers by their full
        // spelling, and the assembler accepts bare names -- so emitting
        // `(%r9, r11, 8)` would assemble to the right bytes while the peephole
        // bookkeeping saw no read of %r11 at all.  That is not hypothetical:
        // it made `eliminate_dead_pure_writes` delete the copy that fed the
        // index (`movl %eax, %r11d`) and the kernel dereferenced `bins[i*8]`.
        // The differential fixture pins the operand spellings for this reason.
        // SIB register fields are spelled 64-bit with their `%`: the
        // bookkeeping scans operands by full spelling, and a bare `r9` or a
        // 32-bit `edi` in an address would assemble while the family oracle
        // saw no read at all.
        let sib = |fam: RegId| REG_NAMES[0][fam as usize].to_string();
        let (base_reg, index_reg) = if in_place {
            let src_fam = register_family_fast(&src);
            if src_fam == REG_NONE || src_fam > REG_GP_MAX {
                i += 1;
                continue;
            }
            (sib(src_fam), sib(shifted_fam))
        } else {
            (sib(dst_fam), sib(shifted_fam))
        };
        let new_line = format!("    lea{shift_w} ({base_reg}, {index_reg}, {scale}), {dst}");
        replace_line(store, &mut infos[j], j, new_line);
        mark_nop(&mut infos[i]);
        dead.invalidate(store, infos, j);
        changed = true;
        i = j + 1;
    }
    changed
}

/// The memory-operand arm of `fold_shift_into_sib`: line `i` scales `%R`
/// (by `scale`) and line `j`, the first later line naming `%R`, uses it only
/// as the bare base of one memory operand, `D(%R)`.  Returns `j` rewritten to
/// `D(, %R, scale)` when deleting line `i` is unobservable.
///
/// `D(%R)` addresses `D + (R << k)`; `D(, %R, 2^k)` addresses `D + R * 2^k`:
/// the same 64-bit sum, and `D` keeps its relocation (an absolute symbol
/// displacement is `R_X86_64_32S` with or without a base register).  This is
/// the non-PIC shape of `table[idx]` -- PIC stages the symbol in a register
/// and takes the `addq` arm -- measured on histogram/zstd at `-fno-pie`:
/// `shlq $3,%r11; addq $1,bins(%r11)` was one instruction per element more
/// than GCC's `addq $1,bins(,%r11,8)`.
///
/// Obligations, beyond the window scan's (no intervening mention of `%R`, no
/// intervening flag reader):
/// * `%R` is the 64-bit name (a 32-bit base is an `addr32` access) and not
///   `%rsp` (unencodable as an index; the caller already refused it);
/// * `%R` occurs in `j` exactly once, as that base, with no SIB index and no
///   implicit use -- any other read would see the unscaled value;
/// * `D` names no register: `%rip` cannot take an index and a segment
///   prefix is not worth the special case;
/// * the scaled value has no reader after `j` (`j` may overwrite `%R`);
/// * `j` itself reads no flag (`adc`/`sbb`/`cmovcc` consume the CF/ZF that
///   `shl` produced -- the window scan stops AT the consumer, before its
///   flag check, so the obligation is discharged here);
/// * the flags `shl` wrote are unobservable: `j` rewrites all of them
///   (add/sub/and/or/xor/cmp/test), or none are read after it.  `inc`,
///   `dec`, shifts and `bt` preserve some flags, so they take the second
///   branch.
fn shift_into_mem_index(
    store: &LineStore,
    infos: &[LineInfo],
    dead: &mut LazyDeadness,
    i: usize,
    j: usize,
    reg: &str,
    scale: u32,
) -> Option<String> {
    let fam = register_family_fast(reg);
    if fam > REG_GP_MAX || REG_NAMES[0][fam as usize] != reg || fam == 4 {
        return None;
    }
    if !all_editable(infos, &[i, j]) {
        return None;
    }
    let t = infos[j].trimmed(store.get(j));
    if matches!(flags_effect(t), FlagsEffect::Reads) {
        return None;
    }
    let needle = format!("({reg})");
    let at = t.find(&needle)?;
    if t[at + needle.len()..].contains(&needle) {
        return None;
    }
    // The displacement: back to the operand's start.
    let disp_start = t[..at]
        .rfind(|c: char| c == ' ' || c == ',' || c == '*')
        .map_or(0, |p| p + 1);
    let disp = &t[disp_start..at];
    if disp.contains('%') {
        return None;
    }
    let rest = format!("{}{}", &t[..disp_start], &t[at + needle.len()..]);
    let bit = 1u16 << fam;
    if line_refs_family(&rest, fam)
        || (fam < 4 && rest.contains(HIGH_BYTE_NAMES[fam as usize]))
        || implicit_reg_refs(t.as_bytes()) & bit != 0
        || has_implicit_reg_usage(t)
    {
        return None;
    }
    if !dead.dead_after(store, infos, j, fam, &[i, j]) {
        return None;
    }
    let mnemonic = t.split_whitespace().next()?;
    let full_flag_writer = matches!(flags_effect(t), FlagsEffect::Writes)
        && ["add", "sub", "and", "or", "xor", "cmp", "test"]
            .iter()
            .any(|stem| {
                mnemonic
                    .strip_prefix(stem)
                    .is_some_and(|sfx| matches!(sfx, "" | "b" | "w" | "l" | "q"))
            });
    if !full_flag_writer && !flags_dead_after(store, infos, j + 1) {
        return None;
    }
    let disp = if disp.is_empty() { "0" } else { disp };
    Some(format!(
        "    {}{}(, {}, {}){}",
        &t[..disp_start],
        disp,
        reg,
        scale,
        &t[at + needle.len()..]
    ))
}

/// `shlq $K, %R` / `shll $K, %R` / `salq $K, %R` -> `(K, "%R")`.  Only the
/// immediate form, and only a plain register destination: `shl %cl, %rax` has
/// a runtime count (no constant scale) and `shlq $3, (%rax)` is memory.
fn parse_shift_imm(t: &str) -> Option<(u32, &str)> {
    let (mnemonic, rest) = t.split_once(' ')?;
    if !matches!(mnemonic, "shlq" | "shll" | "salq" | "sall") {
        return None;
    }
    let (imm, dst) = split_two_operands(rest.trim_ascii_start())?;
    let k: u32 = imm.strip_prefix('$')?.parse().ok()?;
    if !dst.starts_with('%') || dst.contains('(') {
        return None;
    }
    Some((k, dst))
}

/// `addq %R, %R` -> `"%R"` (a doubling, which is a shift by one).
fn parse_self_doubling(t: &str) -> Option<&str> {
    let rest = t.strip_prefix("addq ")?;
    let (src, dst) = split_two_operands(rest)?;
    (src == dst && dst.starts_with('%') && !dst.contains('(')).then_some(dst)
}

#[cfg(test)]
mod shift_into_mem_index_tests {
    //! The absolute-symbol (non-PIC) arm of the shift->SIB fold.
    use super::super::super::types::classify_line;
    use crate::backend::peephole_common::LineStore;

    fn run(body: &str) -> Vec<String> {
        let asm = format!("f:\n.cfi_startproc\n{body}    ret\n.cfi_endproc\n");
        let mut store = LineStore::new(asm);
        let mut infos: Vec<_> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        super::fold_shift_into_sib(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .filter(|t| !t.is_empty() && !t.starts_with('.') && !t.ends_with(':'))
            .collect()
    }

    #[test]
    fn scaled_index_moves_into_the_sib() {
        assert_eq!(
            run("    movzbl bytes(, %rdi), %r11d\n    shlq $3, %r11\n    addq $1, bins(%r11)\n"),
            [
                "movzbl bytes(, %rdi), %r11d",
                "addq $1, bins(, %r11, 8)",
                "ret"
            ]
        );
        // symbol+offset displacement, a store, and a bare base.
        assert_eq!(
            run("    shlq $2, %r10\n    movl %esi, tab+12(%r10)\n"),
            ["movl %esi, tab+12(, %r10, 4)", "ret"]
        );
        assert_eq!(
            run("    shlq $1, %r9\n    addw $7, (%r9)\n"),
            ["addw $7, 0(, %r9, 2)", "ret"]
        );
        // `inc` keeps CF: legal here only because no flag is read after.
        assert_eq!(
            run("    shlq $3, %r8\n    incq bins(%r8)\n"),
            ["incq bins(, %r8, 8)", "ret"]
        );
    }

    #[test]
    fn refusals() {
        let keeps_shift = |body: &str| run(body).iter().any(|l| l.starts_with("shlq"));
        // The scaled value is read again after the access.
        assert!(keeps_shift(
            "    shlq $3, %r11\n    addq $1, bins(%r11)\n    movq %r11, %rax\n"
        ));
        // The consumer reads the flags `shl` wrote.
        assert!(keeps_shift("    shlq $3, %r11\n    adcq $0, bins(%r11)\n"));
        assert!(keeps_shift("    shlq $3, %r11\n    sbbl $0, bins(%r11)\n"));
        assert!(keeps_shift(
            "    shlq $3, %r11\n    cmovbq bins(%r11), %rax\n    movq %rax, %rdi\n"
        ));
        // A second mention in the consumer (data operand and base).
        assert!(keeps_shift(
            "    shlq $3, %r11\n    addq %r11, bins(%r11)\n"
        ));
        // Already indexed, RIP-relative, segment, 32-bit shift.
        assert!(keeps_shift(
            "    shlq $3, %r11\n    addq $1, bins(%r11, %rdi)\n"
        ));
        assert!(keeps_shift(
            "    shlq $3, %r11\n    addq $1, 8(%r11, %rdi, 2)\n"
        ));
        assert!(keeps_shift(
            "    shlq $3, %r11\n    movq %fs:8(%r11), %rax\n"
        ));
        assert!(
            run("    shll $3, %r11d\n    movq bins(%r11), %rax\n")
                .iter()
                .any(|l| l.starts_with("shll"))
        );
        // `inc` preserves CF from the shift, and CF is read afterwards.
        assert!(keeps_shift(
            "    shlq $3, %r8\n    incq bins(%r8)\n    adcq $0, %rax\n"
        ));
        // A flag-neutral consumer whose flags are read afterwards.
        assert!(keeps_shift(
            "    shlq $3, %r8\n    movq bins(%r8), %rax\n    setc %cl\n"
        ));
        // An intervening flag reader / mention.
        assert!(keeps_shift(
            "    shlq $3, %r8\n    setc %cl\n    movq bins(%r8), %rax\n"
        ));
    }
}

#[cfg(test)]
mod shift_into_sib_tests {
    //! The shift->SIB fold's intervening-line contract, at the assembly level.
    //!
    //! The positive cases live in `tests/regression/check_rmw_sib_folds.sh`;
    //! these pin the REFUSALS, because that is where the fold was wrong: the
    //! intervening-line scan used a textual register test
    //! (`line_refs_family`), which cannot see an instruction's implicit
    //! operands.  `cqto` reads `%rax` implicitly (it sign-extends the dividend)
    //! and `idivq` writes `%rax` implicitly (the quotient), so the scan stepped
    //! over both -- and the fold then rewrote `addq %rax, %r9` into
    //! `leaq (%r9,%rax,8), %r9`, scaling the QUOTIENT by eight where the source
    //! added it once.
    //!
    //! `still_folds_across_a_harmless_line` is the CONTROL that keeps the
    //! refusals non-vacuous: the same shape with a line that touches neither the
    //! register nor the flags must still fold.  If it ever stops folding, the
    //! refusal tests would be passing for some other reason and would no longer
    //! prove anything about implicit operands.
    use super::*;

    /// A CFI-marked function around `body`.  `FileLiveness` -- which the fold's
    /// deadness proof consults -- needs the `startproc`/`endproc` span to bound
    /// the function, so a test that omits it passes vacuously.  Lines are joined
    /// programmatically rather than embedded as one escaped literal: an escape
    /// typo in a test input is indistinguishable from a fold that did not fire.
    fn f(body: &[&str]) -> String {
        let mut lines = vec![".text", "f:", ".cfi_startproc"];
        lines.extend_from_slice(body);
        lines.push(".cfi_endproc");
        lines.join("\n")
    }

    fn run(lines: &[&str]) -> String {
        let asm = f(lines);
        let mut store = LineStore::new(asm);
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        fold_shift_into_sib(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Whitespace-normalised view: the emitter writes `leaq (%r9, %rcx, 8), %r9`
    /// with a space after every comma, and an assertion that hardcodes the
    /// compact spelling fails on a rewrite that actually HAPPENED.
    fn flat(s: &str) -> String {
        s.replace(", ", ",")
    }

    #[test]
    fn a_plain_shift_and_add_still_folds() {
        let out = run(&["shlq $3, %rcx", "addq %rcx, %r9", "movq %r9, %rax", "ret"]);
        assert!(flat(&out).contains("leaq (%r9,%rcx,8),%r9"), "{out}");
        assert!(!out.contains("shlq"), "{out}");
    }

    #[test]
    fn still_folds_across_a_harmless_line() {
        // The GlobalAddr-remat shape the intervening window exists for.
        let out = run(&[
            "shlq $3, %rax",
            "leaq bins(%rip), %r9",
            "addq %rax, %r9",
            "movq %r9, %rax",
            "ret",
        ]);
        assert!(flat(&out).contains("leaq (%r9,%rax,8),%r9"), "{out}");
        assert!(!out.contains("shlq"), "{out}");
    }

    #[test]
    fn competitive_audit_pinned_sib_interior_and_consumer_are_barriers() {
        for pinned in [4, 5] {
            let text = f(&[
                "shlq $3, %rcx",
                "leaq bins(%rip), %r9",
                "addq %rcx, %r9",
                "movq %r9, %rax",
                "ret",
            ]);
            let mut store = LineStore::new(text.clone());
            let mut infos: Vec<_> = (0..store.len())
                .map(|i| classify_line(store.get(i)))
                .collect();
            infos[pinned].pinned = true;
            assert!(
                !fold_shift_into_sib(&mut store, &mut infos),
                "crossed pinned line {pinned}"
            );
            assert!(!infos[3].is_nop());
            assert_eq!(store.get(pinned), text.lines().nth(pinned).unwrap());
        }
    }

    #[test]
    fn debug_markers_do_not_consume_the_sib_window() {
        let plain = [
            "shlq $2, %rdi",
            "movq %r13, %rax",
            "movl %eax, (%r11, %r9, 4)",
            "leaq count(%rip), %rdx",
            "addq %rdi, %rdx",
            "movq %rdx, %rax",
            "ret",
        ];
        let expected = run(&plain);
        assert!(!expected.contains("shlq"), "{expected}");
        let mut debug = Vec::new();
        for insn in plain {
            // More markers than the six-instruction search budget, including
            // markers immediately before the consumer.
            debug.extend([".loc 1 42 0", ".loc 1 43 0", insn]);
        }
        let actual = run(&debug);
        let without_loc = actual
            .lines()
            .filter(|l| !l.starts_with(".loc"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(expected, without_loc);
    }

    #[test]
    fn debug_skipping_does_not_cross_emitted_bytes() {
        for barrier in [".byte 0x90", ".long 0", ".p2align 4, 0xcc", ".Lentry:"] {
            let out = run(&[
                "shlq $3, %rcx",
                ".loc 1 42 0",
                barrier,
                "addq %rcx, %r9",
                "movq %r9, %rax",
                "ret",
            ]);
            assert!(out.contains("shlq"), "crossed {barrier}: {out}");
        }
    }

    #[test]
    fn refuses_to_cross_a_cqto_implicit_read() {
        let out = run(&[
            "shlq $3, %rax",
            "cqto",
            "addq %rax, %r9",
            "movq %r9, %rax",
            "ret",
        ]);
        assert!(
            out.contains("shlq $3, %rax"),
            "shift deleted across cqto: {out}"
        );
        assert!(!flat(&out).contains("leaq (%r9,%rax,8)"), "{out}");
    }

    #[test]
    fn refuses_to_cross_an_idivq_implicit_write() {
        // The counterexample in full: the shift scales the dividend, `idivq`
        // replaces `%rax` with the quotient, and the add consumes the quotient.
        let out = run(&[
            "shlq $3, %rax",
            "cqto",
            "idivq %r11",
            "addq %rax, %r9",
            "movq %r9, %rax",
            "ret",
        ]);
        assert!(
            out.contains("shlq $3, %rax"),
            "shift deleted across cqto/idivq: {out}"
        );
        assert!(out.contains("idivq %r11"), "{out}");
        assert!(!flat(&out).contains("leaq (%r9,%rax,8)"), "{out}");
    }
    #[test]
    fn debug_locations_do_not_consume_the_instruction_window() {
        let plain = [
            "shlq $3, %rcx",
            "movq %rsi, %rdi",
            "leaq bins(%rip), %r9",
            "addq %rcx, %r9",
            "movq %r9, %rax",
            "ret",
        ];
        let mut attributed = Vec::new();
        for line in plain {
            // Enough metadata to exceed WINDOW if it were counted as code.
            attributed.extend(std::iter::repeat_n(".loc 1 2 0", 8));
            attributed.push(line);
        }
        let out = run(&attributed);
        let code = out
            .lines()
            .filter(|l| !l.starts_with(".loc "))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(code, run(&plain));
        assert!(flat(&code).contains("leaq (%r9,%rcx,8),%r9"), "{code}");
    }

    #[test]
    fn refuses_to_cross_bytes_that_can_read_flags_or_registers() {
        for barrier in [".byte 0x9f", ".long 0", ".p2align 4,0xcc", "opaque_insn"] {
            let out = run(&[
                "shlq $3, %rcx",
                barrier,
                "addq %rcx, %r9",
                "movq %r9, %rax",
                "ret",
            ]);
            assert!(out.contains("shlq $3, %rcx"), "{barrier}: {out}");
        }
    }

    #[test]
    fn the_in_place_32_bit_pair_folds_into_a_leal() {
        // `shll $3, %edi; addl %esi, %edi` — the shifted register is the
        // add's destination.  `leal` zero-extends exactly like the pair did.
        let out = run(&["shll $3, %edi", "addl %esi, %edi", "movl %edi, %eax", "ret"]);
        assert!(flat(&out).contains("leal (%rsi,%rdi,8),%edi"), "{out}");
        assert!(!out.contains("shll"), "{out}");
    }

    #[test]
    fn the_in_place_64_bit_pair_folds_into_a_leaq() {
        let out = run(&["shlq $2, %rdi", "addq %rsi, %rdi", "movq %rdi, %rax", "ret"]);
        assert!(flat(&out).contains("leaq (%rsi,%rdi,4),%rdi"), "{out}");
        assert!(!out.contains("shlq"), "{out}");
    }

    #[test]
    fn the_32_bit_source_form_folds_into_a_leal() {
        // Their form at 32 bits: the shifted register is the add's SOURCE,
        // the destination is the base — `leal` carries the same zero-extension
        // `shll`+`addl` produced.
        let out = run(&["shll $3, %rcx", "addl %rcx, %r9d", "movl %r9d, %eax", "ret"]);
        assert!(flat(&out).contains("leal (%r9,%rcx,8),%r9d"), "{out}");
        assert!(!out.contains("shll"), "{out}");
    }

    #[test]
    fn an_in_place_pair_still_refuses_a_live_shifted_reader() {
        // The window may not cross a reader of the shifted register: after
        // the fold the register holds the pre-shift value between the two
        // original positions.
        let out = run(&["shll $3, %edi", "movl %edi, %r8d", "addl %esi, %edi", "ret"]);
        assert!(out.contains("shll $3, %edi"), "{out}");
        assert!(!out.contains("leal"), "{out}");
    }
}

#[cfg(test)]
mod extending_stack_tests {
    use super::*;

    fn run_plain(body: &str, pin: Option<usize>) -> (LineStore, Vec<LineInfo>) {
        let mut store = LineStore::new(body.to_owned());
        let mut infos: Vec<_> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        if let Some(i) = pin {
            infos[i].pinned = true;
        }
        combined_local_pass(&mut store, &mut infos);
        forward_adjacent_gp_stack_loads(&mut store, &mut infos);
        (store, infos)
    }

    #[test]
    fn plain_dword_self_reload_must_still_zero_the_upper_half() {
        let (store, infos) = run_plain(
            "movabsq $0xfedcba9876543210, %rax\nmovl %eax, 8(%rsp)\nmovl 8(%rsp), %eax\nret\n",
            None,
        );
        assert!(!infos[2].is_nop(), "32-bit load is an upper-half write");
        assert!(store.get(2).trim_ascii().starts_with("movl "));
    }

    #[test]
    fn high_and_low_byte_views_are_not_interchangeable() {
        for (src, dst) in [("%ah", "%al"), ("%al", "%ah")] {
            let asm = format!("movb {src}, 8(%rsp)\nmovb 8(%rsp), {dst}\nret\n");
            let (store, infos) = run_plain(&asm, None);
            assert!(!infos[1].is_nop(), "{src} -> {dst}");
            assert!(store.get(1).contains("8(%rsp)"));
        }
    }

    #[test]
    fn plain_reload_does_not_drop_an_access_pin() {
        for pin in [0, 1] {
            let (store, infos) =
                run_plain("movl %eax, 8(%rsp)\nmovl 8(%rsp), %ecx\nret\n", Some(pin));
            assert_eq!(store.get(1).trim_ascii(), "movl 8(%rsp), %ecx");
            assert!(infos[pin].pinned);
        }
    }

    #[test]
    fn post_modify_reload_does_not_drop_any_access_pin() {
        for pin in [0, 1, 2] {
            let (store, infos) = run_plain(
                "movl %eax, 8(%rsp)\naddl $1, %eax\nmovl 8(%rsp), %ecx\nret\n",
                Some(pin),
            );
            assert_eq!(store.get(1).trim_ascii(), "addl $1, %eax");
            assert_eq!(store.get(2).trim_ascii(), "movl 8(%rsp), %ecx");
            assert!(infos[pin].pinned);
        }
    }

    #[test]
    fn boolean_bundle_stays_available_but_ordinary_byte_loads_forward() {
        for (prefix, forwarded) in [
            ("setb %al\nmovzbl %al, %eax\n", false),
            ("setb %al\nmovzbq %al, %rax\n", false),
            ("movzbl (%rdi), %eax\n", true),
        ] {
            let mut store = LineStore::new(format!(
                "{prefix}movq %rax, 8(%rsp)\nmovsbq 8(%rsp), %rax\ntestq %rax, %rax\njne .Lyes\n"
            ));
            let mut infos: Vec<_> = (0..store.len())
                .map(|i| classify_line(store.get(i)))
                .collect();
            assert_eq!(
                forward_adjacent_gp_stack_loads(&mut store, &mut infos),
                forwarded
            );
            let output = store.build_result(|i| infos[i].is_nop());
            assert_eq!(output.contains("movsbq %al, %rax"), forwarded);
        }
    }

    #[test]
    fn every_gp_view_preserves_the_extension_opcode() {
        for sw in [MoveSize::B, MoveSize::W, MoveSize::L, MoveSize::Q] {
            for (op, rw, dw) in [
                ("movb", MoveSize::B, MoveSize::B),
                ("movw", MoveSize::W, MoveSize::W),
                ("movl", MoveSize::L, MoveSize::L),
                ("movq", MoveSize::Q, MoveSize::Q),
                ("movzbw", MoveSize::B, MoveSize::W),
                ("movsbw", MoveSize::B, MoveSize::W),
                ("movzbl", MoveSize::B, MoveSize::L),
                ("movsbl", MoveSize::B, MoveSize::L),
                ("movzbq", MoveSize::B, MoveSize::Q),
                ("movsbq", MoveSize::B, MoveSize::Q),
                ("movzwl", MoveSize::W, MoveSize::L),
                ("movswl", MoveSize::W, MoveSize::L),
                ("movzwq", MoveSize::W, MoveSize::Q),
                ("movswq", MoveSize::W, MoveSize::Q),
                ("movslq", MoveSize::L, MoveSize::Q),
            ] {
                for sr in (0..16).filter(|r| !matches!(r, 4 | 5)) {
                    for dr in (0..16).filter(|r| !matches!(r, 4 | 5)) {
                        let st = format!("{} {}, -16(%rbp)", sw.mnemonic(), reg_id_to_name(sr, sw));
                        let ld = format!("{op} -16(%rbp), {}", reg_id_to_name(dr, dw));
                        let got = adjacent_gp_stack_load(&st, &ld);
                        if sw.byte_size() >= rw.byte_size() {
                            assert_eq!(
                                got,
                                Some(format!(
                                    "    {op} {}, {}",
                                    reg_id_to_name(sr, rw),
                                    reg_id_to_name(dr, dw)
                                ))
                            );
                        } else {
                            assert!(got.is_none());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn refuses_other_addresses_high_bytes_and_malformed_views() {
        for (st, ld) in [
            ("movb %ah, 8(%rsp)", "movzbl 8(%rsp), %ecx"),
            ("movl %eax, 8(%rsp)", "movzbl 8(%rbp), %ecx"),
            ("movl %eax, 8(%rsp)", "movzbl 9(%rsp), %ecx"),
            ("movl %eax, 8(%rsp)", "movzbl 8(%rsp), %rcx"),
            ("movl %eax, 8(%rsp)", "movzbl 8(%rsp), %esp"),
            ("movb %al, 8(%rsp)", "movzwl 8(%rsp), %ecx"),
            ("movl %eax, 8(%rsp,%rcx)", "movzbl 8(%rsp,%rcx), %edx"),
            ("movl %eax, %fs:8(%rsp)", "movzbl %fs:8(%rsp), %edx"),
        ] {
            assert!(adjacent_gp_stack_load(st, ld).is_none(), "{st}; {ld}");
        }
    }

    #[test]
    fn pinned_accesses_and_control_boundaries_are_not_forwarded() {
        for gap in [
            ".Lentry:\n",
            ".p2align 4\n",
            ".cfi_def_cfa_offset 32\n",
            "call opaque\n",
        ] {
            let asm = format!("movl %eax, 12(%rsp)\n{gap}movzbl 12(%rsp), %esi\nret\n");
            let mut store = LineStore::new(asm);
            let mut infos: Vec<_> = (0..store.len())
                .map(|i| classify_line(store.get(i)))
                .collect();
            combined_local_pass(&mut store, &mut infos);
            forward_adjacent_gp_stack_loads(&mut store, &mut infos);
            assert!((0..store.len()).any(|i| store.get(i).contains("movzbl 12(%rsp), %esi")));
        }
        for pinned in [0, 1] {
            let mut store =
                LineStore::new("movl %eax, 12(%rsp)\nmovzbl 12(%rsp), %esi\nret\n".to_owned());
            let mut infos: Vec<_> = (0..store.len())
                .map(|i| classify_line(store.get(i)))
                .collect();
            infos[pinned].pinned = true;
            combined_local_pass(&mut store, &mut infos);
            forward_adjacent_gp_stack_loads(&mut store, &mut infos);
            assert!(store.get(1).contains("movzbl 12(%rsp), %esi"));
        }
    }
}

#[cfg(test)]
mod extension_fact_barrier_tests {
    use super::*;

    fn run(text: &str) -> String {
        let mut store = LineStore::new(text.into());
        let mut infos: Vec<_> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        combined_local_pass(&mut store, &mut infos);
        store.build_result(|i| infos[i].is_nop())
    }

    #[test]
    fn atomic_and_implicit_writers_kill_backward_extension_facts() {
        for instruction in [
            "lock xaddl %eax, -16(%rbp)",
            "xaddl %eax, (%rdi)",
            "xaddl %eax, %ecx",
            "xchgq %rax, %rcx",
            "lock cmpxchgl %edx, (%rdi)",
            "cpuid",
            "rdtscp",
        ] {
            for intervening in ["", "    movq %rax, %r8\n"] {
                let input = format!(
                    "    movslq -8(%rbp), %rax\n    {instruction}\n{intervening}    movl %eax, -24(%rbp)\n    cltq\n    movq %rax, -32(%rbp)\n"
                );
                let out = run(&input);
                assert!(out.contains("cltq"), "{input} => {out}");
            }
        }
    }

    #[test]
    fn multi_output_operation_also_kills_zero_fact() {
        let out = run(
            "    xorl %eax, %eax\n    xaddl %eax, %ecx\n    xorl %eax, %eax\n    movq %rax, -8(%rbp)\n",
        );
        assert_eq!(out.matches("xorl %eax, %eax").count(), 2, "{out}");
    }

    #[test]
    fn constant_extension_fact_requires_signed_i32_range() {
        for (immediate, redundant) in [
            ("0", true),
            ("-2147483648", true),
            ("2147483647", true),
            ("2147483648", false),
            ("4294967295", false),
            ("0x80000000", false),
            ("-2147483649", false),
        ] {
            let input = format!("    movq ${immediate}, %rax\n    cltq\n    movq %rax, -8(%rbp)\n");
            let out = run(&input);
            assert_eq!(!out.contains("cltq"), redundant, "{input} => {out}");
        }
    }
}

#[cfg(test)]
mod lea_mem_redefining_consumer_tests {
    //! `fold_lea_into_memory_op`'s redefining-consumer path splices ONE `%T`
    //! slot; a consumer naming `%T` twice must not be composed (it would keep
    //! reading the stale pre-LEA register in the slot left behind).
    use super::super::super::peephole_optimize;
    use super::source_family_mentions;

    fn run(body: &str) -> String {
        peephole_optimize(format!(".text\nf:\n.cfi_startproc\n{body}\n.cfi_endproc\n"))
    }

    /// The miscompile `vectorize_map_i32_scale_add` caught: `(i - 3) * 5`
    /// became `leaq -3(%rdi, %r10, 4), %r10` (index still the stale %r10).
    /// Now composed exactly: `(rdi - 3) * 5 = rdi + 4*rdi - 15`.
    #[test]
    fn self_scaled_leaq_consumer_is_composed_not_half_spliced() {
        let out = run(
            "    leaq -3(%rdi), %r10\n    leaq (%r10, %r10, 4), %r10\n    movq %r10, %rax\n    ret",
        );
        assert!(!out.contains("(%rdi, %r10"), "{out}");
        assert!(out.contains("-15(%rdi, %rdi, 4)"), "{out}");
        assert!(!out.contains("-3(%rdi)"), "{out}");
    }

    /// The 32-bit twin (`leal (%T,%T,s), %Td` — the i32 multiply shape):
    /// exact modulo 2^32: `(rdi - 3) * 9 = rdi + 8*rdi - 27`.
    #[test]
    fn self_scaled_leal_consumer_is_composed_not_half_spliced() {
        let out = run(
            "    leaq -3(%rdi), %r10\n    leal (%r10, %r10, 8), %r10d\n    movl %r10d, %eax\n    ret",
        );
        assert!(!out.contains("(%rdi, %r10"), "{out}");
        assert!(out.contains("leal -27(%rdi, %rdi, 8)"), "{out}");
    }

    /// `leal` producer into a `leal` consumer (the i32 `(i - 3) * 5` loop):
    /// both read only the low 32 bits.
    #[test]
    fn leal_producer_composes_into_leal_consumer() {
        let out = run(
            "    leal -3(%r8), %ebx\n    leal (%rbx, %rbx, 4), %ebx\n    movl %ebx, %eax\n    ret",
        );
        assert!(out.contains("leal -15(%r8, %r8, 4)"), "{out}");
        assert!(!out.contains("-3(%r8)"), "{out}");
    }

    /// Consumer displacement and a different destination (T dead after).
    #[test]
    fn self_scaled_consumer_displacement_adds_and_dest_may_differ() {
        let out = run("    leaq 5(%rsi), %r11\n    leaq 2(%r11, %r11, 2), %rax\n    ret");
        assert!(out.contains("leaq 17(%rsi, %rsi, 2), %rax"), "{out}");
    }

    #[test]
    fn self_scaled_compose_declines_live_t_rsp_overflow_and_leal_producer() {
        // T still read after a consumer writing another register.
        let out = run(
            "    leaq 5(%rsi), %r11\n    leaq (%r11, %r11, 2), %rax\n    addq %r11, %rax\n    ret",
        );
        assert!(!out.contains("(%rsi, %rsi, 2)"), "{out}");
        // %rsp cannot be an index.
        let out = run(
            "    leaq 8(%rsp), %r11\n    leaq (%r11, %r11, 2), %r11\n    movq %r11, %rax\n    ret",
        );
        assert!(!out.contains("(%rsp, %rsp"), "{out}");
        // 1e9 * 5 does not fit a disp32.
        let out = run(
            "    leaq 1000000000(%rdi), %r10\n    leaq (%r10, %r10, 4), %r10\n    movq %r10, %rax\n    ret",
        );
        assert!(!out.contains("(%rdi, %rdi, 4)"), "{out}");
        // A leal producer zero-extends between the add and the multiply.
        let out = run(
            "    leal -3(%rdi), %r10d\n    leaq (%r10, %r10, 4), %r10\n    movq %r10, %rax\n    ret",
        );
        assert!(!out.contains("(%rdi, %rdi"), "{out}");
    }

    /// Control: a single-mention redefining consumer still composes.
    #[test]
    fn single_mention_redefining_consumer_still_composes() {
        let out =
            run("    leaq 8(%rdx), %rdx\n    movq (%rdx), %rdx\n    movq %rdx, %rax\n    ret");
        assert!(out.contains("8(%rdx)"), "{out}");
        assert!(!out.contains("leaq 8(%rdx), %rdx"), "{out}");
    }

    #[test]
    fn source_mentions_count_every_width_and_skip_the_destination() {
        assert_eq!(source_family_mentions("leaq (%r10, %r10, 4), %r10", 10), 2);
        assert_eq!(source_family_mentions("leal (%r10, %r10, 4), %r10d", 10), 2);
        assert_eq!(source_family_mentions("movq (%rdx), %rdx", 2), 1);
        assert_eq!(source_family_mentions("movzbl %dh, %edx", 2), 1);
        assert_eq!(source_family_mentions("movl %r10d, %eax", 10), 1);
        assert_eq!(source_family_mentions("movl %r11d, %eax", 10), 0);
    }

    #[test]
    fn compose_self_scaled_lea_identity() {
        use super::compose_self_scaled_lea;
        let c = |n: &str, t, b: &str, bf, d: &str| compose_self_scaled_lea(n, false, t, b, bf, d);
        // leal producer: only into a leal consumer.
        assert_eq!(
            compose_self_scaled_lea("leal (%rbx, %rbx, 4), %ebx", true, 3, "%r8", 8, "-3")
                .as_deref(),
            Some("leal -15(%r8, %r8, 4), %ebx")
        );
        assert_eq!(
            compose_self_scaled_lea("leaq (%rbx, %rbx, 4), %rbx", true, 3, "%r8", 8, "-3"),
            None
        );
        assert_eq!(
            c("leaq (%r10, %r10, 4), %r10", 10, "%rdi", 7, "-3").as_deref(),
            Some("leaq -15(%rdi, %rdi, 4), %r10")
        );
        assert_eq!(
            c("leaq (%r10, %r10, 1), %r10", 10, "%rdi", 7, "3").as_deref(),
            Some("leaq 6(%rdi, %rdi, 1), %r10")
        );
        assert_eq!(
            c("leaq 15(%r10, %r10, 4), %r10", 10, "%rdi", 7, "-3").as_deref(),
            Some("leaq (%rdi, %rdi, 4), %r10")
        );
        assert_eq!(
            c("leal (%r10d, %r10d, 4), %r10d", 10, "%rdi", 7, "-3"),
            None
        );
        assert_eq!(c("leaq (%r10, %r9, 4), %r10", 10, "%rdi", 7, "-3"), None);
        assert_eq!(c("leaq (%r10, %r10, 3), %r10", 10, "%rdi", 7, "-3"), None);
        assert_eq!(c("leaq (%r10, %r10, 4), %r10", 10, "%edi", 7, "-3"), None);
        assert_eq!(c("leaq (%r10, %r10, 4), %r10", 10, "%rsp", 4, "8"), None);
        assert_eq!(
            c("leaq (%r10, %r10, 8), %r10", 10, "%rdi", 7, "300000000"),
            None
        );
        assert_eq!(c("movq (%r10, %r10, 4), %r10", 10, "%rdi", 7, "-3"), None);
    }
}

#[cfg(test)]
mod highbit_bsr_tests {
    use super::*;

    fn run(asm: &str) -> Vec<String> {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        combined_local_pass(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect()
    }

    #[test]
    fn double_xor_after_bsr_cancels_at_both_widths() {
        let out = run(concat!(
            "    bsrl %edi, %esi\n",
            "    xorl $31, %esi\n",
            "    xorl $31, %esi\n",
            "    movl %esi, %eax\n",
            "    bsrq 8(%rsp), %rcx\n",
            "    xorq $63, %rcx\n",
            "    xorq $63, %rcx\n",
            "    addq %rcx, %rax\n",
            "    ret\n",
        ));
        assert_eq!(
            out,
            vec![
                "bsrl %edi, %esi",
                "movl %esi, %eax",
                "bsrq 8(%rsp), %rcx",
                "addq %rcx, %rax",
                "ret"
            ]
        );
    }

    /// After `bsr` the upper bits are zero, so a consumer XOR widened to 64
    /// bits (or narrowed to 32) still undoes the count's XOR exactly.
    #[test]
    fn mixed_width_double_xor_after_bsr_cancels() {
        let out = run(concat!(
            "    bsrl %edi, %esi\n",
            "    xorl $31, %esi\n",
            "    xorq $31, %rsi\n",
            "    movl %esi, %eax\n",
            "    bsrq %rdi, %rdx\n",
            "    xorq $63, %rdx\n",
            "    xorl $63, %edx\n",
            "    addl %edx, %eax\n",
            "    ret\n",
        ));
        assert_eq!(
            out,
            vec![
                "bsrl %edi, %esi",
                "movl %esi, %eax",
                "bsrq %rdi, %rdx",
                "addl %edx, %eax",
                "ret"
            ]
        );
    }

    /// The emitter's real text (CCC_NO_PEEPHOLE) for `hb = 31 - clz(x | 1)`
    /// with `hb` used later: `xor $31,%eax; mov %eax,%esi; xor $31,%esi`. Only the late
    /// chain rename (phase 3d, after the local fixpoint) makes the XORs
    /// adjacent, so the whole pipeline must still cancel them.
    #[test]
    fn pair_exposed_by_the_late_chain_rename_cancels() {
        let asm = concat!(
            ".text\n",
            ".globl bucket\n",
            ".p2align 4\n",
            ".type bucket, @function\n",
            "bucket:\n",
            // FileLiveness delimits functions at the CFI directives; without
            // them no register is provably dead and the rename refuses.
            ".cfi_startproc\n",
            "    # LCCC_RET_XMM 0\n",
            "    # LCCC_RET_XMM_BITS 512\n",
            "    # LCCC_RET_RDX 0\n",
            "    # LCCC_RET_RAX 1\n",
            "    movq %rdi, %rax\n",
            "    orq $1, %rax\n",
            "    bsrl %eax, %eax\n",
            "    xorl $31, %eax\n",
            "    movl %eax, %esi\n",
            "    xorl $31, %esi\n",
            "    movl %esi, %edx\n",
            "    cmpl $20, %edx\n",
            "jbe .LBB2\n",
            ".LBB1:\n",
            "    movl %edx, %r8d\n",
            "    leal (%r8, %r8, 2), %r8d\n",
            "    movl %r8d, %eax\n",
            "    ret\n",
            ".LBB2:\n",
            "    testl %edx, %edx\n",
            "jne .LBB4\n",
            ".LBB3:\n",
            "    movl $7, %eax\n",
            "    ret\n",
            ".LBB4:\n",
            "    shll $8, %edi\n",
            "    movl %esi, %ecx\n",
            "    shrl %cl, %edi\n",
            "    addl %edi, %edx\n",
            "    movl %edx, %eax\n",
            "    ret\n",
            ".cfi_endproc\n",
            ".size bucket, .-bucket\n",
        );
        let out = super::super::peephole_optimize(asm.to_string());
        assert!(!out.contains("xorl $31"), "{out}");
        assert!(out.contains("bsrl"), "{out}");
    }

    #[test]
    fn double_xor_is_kept_when_it_is_not_the_exact_bsr_idiom() {
        // Flags read after the pair: the XOR result's ZF/SF are observable.
        let live = concat!(
            "    bsrl %edi, %esi\n",
            "    xorl $31, %esi\n",
            "    xorl $31, %esi\n",
            "    je .L1\n",
            ".L1:\n",
            "    ret\n",
        );
        assert_eq!(run(live).len(), 6);
        // A different constant in the second XOR.
        let other_k = concat!(
            "    bsrl %edi, %esi\n",
            "    xorl $31, %esi\n",
            "    xorq $15, %rsi\n",
            "    ret\n",
        );
        assert_eq!(run(other_k).len(), 4);
        // Not preceded by bsr: a lone XOR pair may also be clearing bits 32..63.
        let bare = concat!(
            "    movq %rdi, %rsi\n",
            "    xorl $31, %esi\n",
            "    xorl $31, %esi\n",
            "    ret\n",
        );
        assert_eq!(run(bare).len(), 4);
        // A different register or constant in the second XOR.
        let other = concat!(
            "    bsrl %edi, %esi\n",
            "    xorl $31, %esi\n",
            "    xorl $31, %ecx\n",
            "    ret\n",
        );
        assert_eq!(run(other).len(), 4);
    }
}

#[cfg(test)]
mod fp_loop_header_index_tests {
    use super::*;

    #[test]
    fn index_matches_first_preceding_label_scan() {
        let mut store = LineStore::new(
            "f:\n.cfi_startproc\n.Lsame:\njmp .Lforward\n.Lsame:\njmp .Lsame\n.Lforward:\njmp missing\n.Lremoved:\nret\n.cfi_endproc\n".into(),
        );
        let mut infos: Vec<_> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        mark_nop(&mut infos[8]);
        let index = FpLoopHeaders::build(&store, &infos);
        for jump in 0..store.len() {
            for target in [
                "f",
                ".Lsame",
                ".Lforward",
                ".Lremoved",
                "missing",
                "",
                ".Lsame #comment",
            ] {
                let expected = (0..jump).find(|&label| {
                    infos[label].kind == LineKind::Label
                        && infos[label].trimmed(store.get(label)) == format!("{target}:")
                });
                assert_eq!(
                    index.backward_target(target, jump),
                    expected,
                    "{target} at {jump}"
                );
            }
        }
        // The actual pass edits instruction text, not label identities.
        replace_line(
            &mut store,
            &mut infos[9],
            9,
            "    movapd %xmm2, %xmm0".into(),
        );
        assert_eq!(index.backward_target(".Lsame", 5), Some(2));
    }

    #[test]
    fn many_forward_jumps_build_one_index() {
        let mut asm = String::from("f:\n.cfi_startproc\n");
        for i in 0..256 {
            asm.push_str(&format!("jmp .Lnext{i}\n.Lnext{i}:\n"));
        }
        asm.push_str("ret\n.cfi_endproc\n");
        let mut store = LineStore::new(asm);
        let mut infos: Vec<_> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        let before = FP_LOOP_HEADER_BUILDS.with(std::cell::Cell::get);
        assert!(!promote_loop_invariant_fp_load(&mut store, &mut infos));
        assert_eq!(FP_LOOP_HEADER_BUILDS.with(std::cell::Cell::get) - before, 1);
    }

    #[test]
    fn no_jump_needs_no_header_index() {
        let mut store = LineStore::new("f:\nret\n".into());
        let mut infos: Vec<_> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        let before = FP_LOOP_HEADER_BUILDS.with(std::cell::Cell::get);
        assert!(!promote_loop_invariant_fp_load(&mut store, &mut infos));
        assert_eq!(FP_LOOP_HEADER_BUILDS.with(std::cell::Cell::get) - before, 0);
    }
}

#[cfg(test)]
mod dead_sign_extension_frame_tests {
    use super::*;

    fn run(body: &str) -> String {
        let text = format!("f:\n.cfi_startproc\n{body}\n.cfi_endproc\n");
        let mut store = LineStore::new(text);
        let mut infos: Vec<_> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        eliminate_dead_sign_extensions(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i))
            .collect::<Vec<_>>()
            .join("\n")
    }

    const BODY: &str = "    cltq\n    movq %rax, -8(%rbp)\n    movl -8(%rbp), %ecx";

    /// Under a frame pointer the slot's only reader is 32-bit, so the
    /// extension is dead (the control proving the full-width-store path
    /// fires at all).
    #[test]
    fn framed_slot_read_narrowly_drops_the_extension() {
        let out = run(&format!("    pushq %rbp\n    movq %rsp, %rbp\n{BODY}"));
        assert!(!out.contains("cltq"), "{out}");
    }

    /// The same text without a frame: `-8(%rbp)` is an object reached through
    /// a data register, whose upper half anyone may read later.
    #[test]
    fn frameless_rbp_store_keeps_the_extension() {
        let out = run(&format!("    pushq %rbx\n{BODY}"));
        assert!(out.contains("cltq"), "{out}");
    }
}

#[cfg(test)]
mod return_thunk_branch_tests {
    use super::*;

    #[test]
    fn external_thunk_transfers_are_not_inverted_into_conditional_jumps() {
        for target in [
            "__x86_return_thunk",
            "__x86_return_thunk@PLT",
            "__x86_indirect_thunk_r11",
            "ordinary_external@PLT",
        ] {
            let text = format!(
                "f:\n.cfi_startproc\n    testl %edi, %edi\n    je .LBB1\n    jmp {target}\n.LBB1:\n    ud2\n.cfi_endproc\n"
            );
            let mut store = LineStore::new(text);
            let mut infos: Vec<_> = (0..store.len())
                .map(|i| classify_line(store.get(i)))
                .collect();
            combined_local_pass(&mut store, &mut infos);
            let out = store.build_result(|i| infos[i].is_nop());
            assert!(out.contains(&format!("jmp {target}")), "{out}");
            assert!(!out.contains(&format!("jne {target}")), "{out}");
        }
    }
}

#[cfg(test)]
mod scan_matcher_probe_tests {
    //! Acceptance oracles for `match_guarded_scan_select` and
    //! `match_preloaded_scan_copy` after their probes became static
    //! spellings behind a one-byte pre-filter (the `format!`-per-window
    //! form was the top DHAT allocation site).  Every behavioural branch
    //! the rewrite touched is pinned: all four scan spellings, the
    //! pre-filter's 'b'-prefix edge cases, the zero-allocation
    //! `test S, S` equality, and both cmov spellings.
    use super::*;

    fn run_pass(asm: &str, pass: fn(&mut LineStore, &mut [LineInfo]) -> bool) -> Vec<String> {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        pass(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect()
    }

    #[test]
    fn guarded_select_folds_all_four_spellings() {
        for (scan, test, k, cmov, want_scan) in [
            (
                "bsfl %edi, %eax",
                "testl %edi, %edi",
                "movl $32, %ecx",
                "cmovnel %eax, %ecx",
                "bsfl %edi, %ecx",
            ),
            (
                "bsrl %edi, %eax",
                "testl %edi, %edi",
                "movl $31, %ecx",
                "cmovnel %eax, %ecx",
                "bsrl %edi, %ecx",
            ),
            (
                "bsfq %rdi, %rax",
                "testq %rdi, %rdi",
                "movq $64, %rcx",
                "cmovneq %rax, %rcx",
                "bsfq %rdi, %rcx",
            ),
            (
                "bsrq %rdi, %rax",
                "testq %rdi, %rdi",
                "movq $63, %rcx",
                "cmovneq %rax, %rcx",
                "bsrq %rdi, %rcx",
            ),
        ] {
            // The pass requires D dead after the cmov and dead flags:
            // the result copy redefines D (%eax/%rax) and `ret` ends both
            // live ranges, exactly like the real `x ? ctz(x) : K` tail.
            let res = if scan.contains('q') {
                "movq %rcx, %rax"
            } else {
                "movl %ecx, %eax"
            };
            let asm = format!("    {scan}\n    {test}\n    {k}\n    {cmov}\n    {res}\n    ret\n");
            let out = run_pass(&asm, fold_guarded_scan_selects);
            assert!(
                out.iter().any(|l| l == want_scan),
                "scan not retargeted for {scan}: {out:?}"
            );
            assert!(
                !out.iter().any(|l| l.starts_with("cmov")),
                "select must be folded away for {scan}: {out:?}"
            );
        }
    }

    #[test]
    fn guarded_select_accepts_cmovnz_and_swapped_mov_test() {
        // cmovnz spelling, and the `mov $K` / `test` pair in either order.
        for asm in [
            "    bsfl %edi, %eax\n    testl %edi, %edi\n    movl $32, %ecx\n    cmovnzl %eax, %ecx\n    movl %ecx, %eax\n    ret\n",
            "    bsfl %edi, %eax\n    movl $32, %ecx\n    testl %edi, %edi\n    cmovnel %eax, %ecx\n    movl %ecx, %eax\n    ret\n",
        ] {
            let out = run_pass(asm, fold_guarded_scan_selects);
            assert!(
                out.iter().any(|l| l == "bsfl %edi, %ecx"),
                "fold must fire: {out:?}"
            );
        }
    }

    #[test]
    fn prefilter_b_prefix_rejects_without_losing_scans() {
        // Lines that start with 'b' but are not plain scans must not match
        // (the one-byte pre-filter is a NECESSARY condition only), and
        // non-'b' lines must be rejected outright.
        for first in [
            "btsl $3, %eax",     // 'b' prefix, not a scan
            "bswapl %eax",       // 'b' prefix, not a scan
            "tzcntl %edi, %eax", // doc'd law: tzcnt NEVER folds (BMI1 semantics)
            "lzcntl %edi, %eax",
            "", // empty line: the pre-filter must not panic
        ] {
            let asm = format!(
                "    {first}\n    testl %edi, %edi\n    movl $32, %ecx\n    cmovnel %eax, %ecx\n"
            );
            let out = run_pass(&asm, fold_guarded_scan_selects);
            assert!(
                out.iter().any(|l| l.starts_with("cmov")),
                "no fold may fire for `{first}`: {out:?}"
            );
        }
    }

    #[test]
    fn test_equality_is_exact_not_fuzzy() {
        // The zero-allocation `test S, S` check must accept exactly the
        // canonical spelling: a test of a DIFFERENT register, or operands
        // that merely contain S, must not satisfy the guard.
        for test in [
            "testl %esi, %esi", // wrong register
            "testl %edi, %esi", // mixed
            "testq %rdi, %rdi", // wrong width for an l-scan
        ] {
            let asm = format!(
                "    bsfl %edi, %eax\n    {test}\n    movl $32, %ecx\n    cmovnel %eax, %ecx\n"
            );
            let out = run_pass(&asm, fold_guarded_scan_selects);
            assert!(
                out.iter().any(|l| l.starts_with("cmov")),
                "guard `{test}` must not satisfy `testl %edi, %edi`: {out:?}"
            );
        }
    }

    #[test]
    fn preloaded_copy_retargets_all_four_spellings() {
        for (pre, scan, copy, want_pre, want_scan) in [
            (
                "movl $32, %eax",
                "bsfl %edi, %eax",
                "movl %eax, %ecx",
                "movl $32, %ecx",
                "bsfl %edi, %ecx",
            ),
            (
                "movl $31, %eax",
                "bsrl %edi, %eax",
                "movl %eax, %ecx",
                "movl $31, %ecx",
                "bsrl %edi, %ecx",
            ),
            (
                "movq $64, %rax",
                "bsfq %rdi, %rax",
                "movq %rax, %rcx",
                "movq $64, %rcx",
                "bsfq %rdi, %rcx",
            ),
            (
                "movq $63, %rax",
                "bsrq %rdi, %rax",
                "movq %rax, %rcx",
                "movq $63, %rcx",
                "bsrq %rdi, %rcx",
            ),
        ] {
            let res = if scan.contains('q') {
                "movq %rcx, %rax"
            } else {
                "movl %ecx, %eax"
            };
            let asm = format!("    {pre}\n    {scan}\n    {copy}\n    {res}\n    ret\n");
            let out = run_pass(&asm, retarget_preloaded_scan_copies);
            assert_eq!(
                out,
                vec![
                    want_pre.to_string(),
                    want_scan.to_string(),
                    res.to_string(),
                    "ret".to_string()
                ],
                "retarget shape for {scan}"
            );
        }
    }

    #[test]
    fn preloaded_copy_prefilter_edges() {
        // 'b'-prefixed non-scans and an empty middle line must not fire.
        for mid in ["btcl $2, %eax", "bswapl %eax", "tzcntl %edi, %eax", ""] {
            let asm = format!("    movl $32, %eax\n    {mid}\n    movl %eax, %ecx\n");
            let out = run_pass(&asm, retarget_preloaded_scan_copies);
            assert!(
                out.iter().any(|l| l == "movl %eax, %ecx"),
                "copy must survive for `{mid}`: {out:?}"
            );
        }
    }
}

#[cfg(test)]
mod insert_broadcast_fold_tests {
    use super::*;

    fn run(asm: &str) -> Vec<String> {
        let mut store = LineStore::new(asm.to_string());
        let mut infos: Vec<LineInfo> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        fold_load_into_vinserti128_broadcast(&mut store, &mut infos);
        (0..store.len())
            .filter(|&i| !infos[i].is_nop())
            .map(|i| store.get(i).trim_ascii().to_string())
            .collect()
    }

    /// `_mm256_broadcastsi128_si256(*p)`: the shape lccc emits, verbatim.
    #[test]
    fn fires_on_the_pair_lccc_emits_for_a_memory_source() {
        let out = run(concat!(
            "    movdqu (%rdi), %xmm0\n",
            "    vinserti128 $1, %xmm0, %ymm0, %ymm0\n",
            "    ret\n",
        ));
        assert_eq!(out, vec!["vbroadcasti128 (%rdi), %ymm0", "ret"]);
    }

    #[test]
    fn fires_for_vex_and_single_precision_loads_and_high_registers() {
        for (load, reg) in [
            ("vmovdqu", "%xmm9"),
            ("movups", "%xmm3"),
            ("vmovups", "%xmm15"),
        ] {
            let d = reg.trim_start_matches("%xmm");
            let input = format!(
                "    {load} (%rsi,%rcx,8), {reg}\n    vinserti128 $1, {reg}, %ymm{d}, %ymm{d}\n"
            );
            let out = run(&input);
            assert_eq!(
                out,
                vec![format!("vbroadcasti128 (%rsi,%rcx,8), %ymm{d}")],
                "{load} into {reg} must fold"
            );
        }
    }

    #[test]
    fn fires_for_a_rip_relative_operand() {
        let out = run(concat!(
            "    movdqu table(%rip), %xmm1\n",
            "    vinserti128 $1, %xmm1, %ymm1, %ymm1\n",
        ));
        assert_eq!(out, vec!["vbroadcasti128 table(%rip), %ymm1"]);
    }

    /// An aligned load faults on a misaligned address; the broadcast does not.
    #[test]
    fn refuses_aligned_loads() {
        for load in ["movdqa", "vmovdqa", "movaps", "vmovaps"] {
            let input =
                format!("    {load} (%rdi), %xmm0\n    vinserti128 $1, %xmm0, %ymm0, %ymm0\n");
            let out = run(&input);
            assert!(
                out.iter().any(|l| l.starts_with(load)),
                "{load} must be kept: {out:?}"
            );
        }
    }

    #[test]
    fn refuses_a_different_insert_destination_or_source() {
        for insert in [
            "vinserti128 $1, %xmm0, %ymm1, %ymm0",
            "vinserti128 $1, %xmm1, %ymm0, %ymm0",
            "vinserti128 $1, %xmm0, %ymm0, %ymm1",
        ] {
            let input = format!("    movdqu (%rdi), %xmm0\n    {insert}\n");
            let out = run(&input);
            assert!(
                out.iter().any(|l| l.starts_with("movdqu")),
                "{insert} must not fold: {out:?}"
            );
        }
    }

    #[test]
    fn refuses_the_low_lane_insert_and_other_immediates() {
        let input = "    movdqu (%rdi), %xmm0\n    vinserti128 $0, %xmm0, %ymm0, %ymm0\n";
        assert!(run(input).iter().any(|l| l.starts_with("movdqu")));
    }

    /// A label between the load and the insert means a second entry path.
    #[test]
    fn refuses_across_a_label() {
        let out = run(concat!(
            "    movdqu (%rdi), %xmm0\n",
            ".Lentry:\n",
            "    vinserti128 $1, %xmm0, %ymm0, %ymm0\n",
        ));
        assert!(out.iter().any(|l| l.starts_with("movdqu")), "{out:?}");
    }

    /// Adjacency is exact: an intervening instruction keeps the pair (the
    /// rewrite is only proven for back-to-back lines).
    #[test]
    fn refuses_when_another_instruction_intervenes() {
        let out = run(concat!(
            "    movdqu (%rdi), %xmm0\n",
            "    addq $8, %rdi\n",
            "    vinserti128 $1, %xmm0, %ymm0, %ymm0\n",
        ));
        assert!(out.iter().any(|l| l.starts_with("movdqu")), "{out:?}");
    }

    /// A vector register in the address is not a GPR base; never fold.
    #[test]
    fn refuses_a_vector_register_in_the_address() {
        let out = run(concat!(
            "    movdqu (%xmm1), %xmm0\n",
            "    vinserti128 $1, %xmm0, %ymm0, %ymm0\n",
        ));
        assert!(out.iter().any(|l| l.starts_with("movdqu")), "{out:?}");
    }

    /// `%xmm16`+ needs EVEX, and `vbroadcasti128` has no such encoding here.
    #[test]
    fn refuses_registers_that_need_evex() {
        let out = run(concat!(
            "    vmovdqu (%rdi), %xmm16\n",
            "    vinserti128 $1, %xmm16, %ymm16, %ymm16\n",
        ));
        assert!(out.iter().any(|l| l.starts_with("vmovdqu")), "{out:?}");
    }
}
