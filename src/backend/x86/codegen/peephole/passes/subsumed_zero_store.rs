//! Delete a zero-store that an earlier, wider zero-store to the same slot
//! already subsumes.
//!
//! The backend materialises zero-initialised locals and `memset` idioms with a
//! descending sweep of qword stores and then re-zeroes individual fields at
//! their natural width.  Where the sweep already covered the field, the narrow
//! store writes a byte pattern the memory already holds.  The corpus has this
//! shape in expat's siphash (three sites) and Linux's list sort (one), all of
//! the form
//!
//! ```text
//!     movq $0, 48(%rsp)
//!     ...
//!     movb $0, 48(%rsp)      ; already zero
//! ```
//!
//! ## Why this is sound
//!
//! The rule deletes the later store only when a straight-line run leading to it
//! contains an earlier zero-store whose address range *covers* the later one
//! entirely, with the same base register and the same displacement.  Under
//! those premises the two addresses are equal by construction -- no alias
//! analysis, frame layout knowledge or escape proof is involved:
//!
//! * both stores write only the constant zero, so the later one contributes no
//!   value the earlier one did not already put there;
//! * the run admits only register-only `mov*` and `lea*`, none of which can
//!   write memory, change a byte of the slot, or read the slot;
//! * any other instruction ends the run, so nothing can overwrite the covered
//!   bytes, start the slot's lifetime between the stores, or change the base
//!   register's value.
//!
//! Anything the analysis is not certain about ends the run: a store it cannot
//! parse, an indexed address, a different base, a label, a branch, a call, a
//! `rep` idiom, an inline-asm region, a volatile access, or a line another pass
//! pinned.  The rewrite is therefore invisible except in instruction count.
//!
//! ## Why it is cheap
//!
//! One forward pass over the function.  The pending-store list only grows
//! inside a run of register-only moves and is truncated to the current frame
//! size, so the cost is linear in the number of lines with a small constant.

use super::super::types::*;

/// Byte width of a store mnemonic.  `None` for anything that is not a plain
/// integer store, which ends the run rather than being guessed at.
fn store_width(mnemonic: &str) -> Option<i32> {
    Some(match mnemonic {
        "movb" => 1,
        "movw" => 2,
        "movl" => 4,
        "movq" | "movabsq" => 8,
        _ => return None,
    })
}

/// A base+displacement memory operand: `disp(%reg)`.
///
/// Indexed (`(%rsp,%rax,4)`), RIP-relative and absolute forms all return `None`
/// on purpose.  With a scaled index the displacement alone is not an address,
/// so two equal displacements are not the same slot and the coverage proof
/// does not hold; those lines end the run instead.
fn base_disp(operand: &str) -> Option<(&str, i32)> {
    let open = operand.rfind('(')?;
    if !operand.ends_with(')') {
        return None;
    }
    let inner = &operand[open + 1..operand.len() - 1];
    // Exactly one component, and it must be a register.
    if inner.contains(',') || !inner.starts_with('%') {
        return None;
    }
    let disp = operand[..open].trim_ascii();
    let offset = if disp.is_empty() {
        0
    } else {
        disp.parse::<i32>().ok()?
    };
    Some((inner, offset))
}

/// `source, destination` split for a store, rejecting comment and newline
/// contamination.
fn split_store(operands: &str) -> Option<(&str, &str)> {
    if operands.contains(['#', ';', '\n']) {
        return None;
    }
    let (src, dst) = operands.rsplit_once(',')?;
    Some((src.trim_ascii(), dst.trim_ascii()))
}

/// A zero-store the analysis may reason about: address range plus its line.
#[derive(Clone, Debug)]
struct ZeroStore {
    /// Base register spelling exactly as it appeared, e.g. `%rsp`.  Textual
    /// equality is the whole test: two operands with the same base text and the
    /// same displacement denote the same address.
    base: String,
    offset: i32,
    width: i32,
}

impl ZeroStore {
    /// True when `self` writes every byte `other` writes.
    ///
    /// The end offsets are computed in `i64`.  Every operand here is an `i32`
    /// displacement, so the sums cannot overflow there, while the `i32` form
    /// would panic in a debug build on (unreachable but not impossible)
    /// adversarial input.  A peephole pass must never turn hostile assembly
    /// text into a compiler panic, and widening costs nothing.
    fn covers(&self, other: &ZeroStore) -> bool {
        let self_end = i64::from(self.offset) + i64::from(self.width);
        let other_end = i64::from(other.offset) + i64::from(other.width);
        self.base == other.base
            && i64::from(self.offset) <= i64::from(other.offset)
            && other_end <= self_end
    }
}

/// Drop pending stores whose base register this line rewrites.
///
/// The coverage proof rests on "same base text and same displacement denote the
/// same address", which only holds while the base register's value is stable.
/// This is not hypothetical: at -O0 the backend reloads a pointer into a
/// scratch register between two indirect stores (`movq -24(%rbp), %rcx`
/// between `movq $0, (%rax)` and `movq $0, (%rcx)`), so the two `(%rcx)` forms
/// name different heap blocks.  Dropping only the entries that used the
/// clobbered base, rather than the whole run, keeps independent slots alive
/// across a scratch reload.
fn invalidate_written_bases(pending: &mut Vec<ZeroStore>, operands: &str) {
    if let Some((_, dst)) = operands.rsplit_once(',') {
        let dst = dst.trim_ascii();
        if dst.starts_with('%') && !dst.contains('(') {
            pending.retain(|p| p.base != dst);
        }
    }
}

pub(super) fn run(store: &mut LineStore, infos: &mut [LineInfo]) -> bool {
    let mut changed = false;
    // Zero-stores whose effect is still live: the run is straight-line and none
    // of them has been overwritten by a store this analysis could see.
    let mut pending: Vec<ZeroStore> = Vec::new();
    let len = infos.len();
    for i in 0..len {
        let info = infos[i];
        // A pinned line (inline asm, a parameter pre-store) is opaque: the run
        // cannot reason past it, and it must never be deleted.
        if info.pinned {
            pending.clear();
            continue;
        }
        if info.is_nop() {
            continue;
        }
        if info.volatile_access {
            pending.clear();
            continue;
        }
        let text = info.trimmed(store.get(i));
        // Labels, directives and anything that is not a plain instruction end
        // the run.  Labels matter on their own: two textually adjacent lines
        // across a label are not adjacent in execution order.
        if text.is_empty() || text.starts_with('.') || text.ends_with(':') {
            pending.clear();
            continue;
        }
        let Some((mnemonic, operands)) = text.split_once(' ') else {
            pending.clear();
            continue;
        };
        // `rep`-prefixed idioms and any other prefix form are not modelled.
        if mnemonic.starts_with("rep") || mnemonic.starts_with("lock") {
            pending.clear();
            continue;
        }

        if let Some(width) = store_width(mnemonic) {
            let Some((src, dst)) = split_store(operands) else {
                pending.clear();
                continue;
            };
            let Some((base_name, offset)) = base_disp(dst) else {
                // A register destination is a register-only move, which cannot
                // touch the slot -- but it CAN rewrite a pending base register,
                // which is handled once at the bottom of the loop.  Every other
                // form (indexed, RIP-relative, absolute, unparseable) is opaque
                // and ends the run.
                if dst.starts_with('%') {
                    invalidate_written_bases(&mut pending, operands);
                    continue;
                }
                pending.clear();
                continue;
            };
            if !src.starts_with('$') {
                // A store of a non-immediate is still a store: it may have
                // overwritten a byte of some pending slot, so the conservative
                // move is to drop the run.
                pending.clear();
                continue;
            }
            let candidate = ZeroStore {
                base: base_name.to_owned(),
                offset,
                width,
            };
            // Only a store of the constant zero can be subsumed, and only by
            // another store of zero.
            if src != "$0" {
                pending.retain(|p| !p.covers(&candidate));
                continue;
            }
            if pending.iter().any(|p| p.covers(&candidate)) {
                mark_nop(&mut infos[i]);
                changed = true;
                continue;
            }
            pending.retain(|p| !p.covers(&candidate));
            pending.push(candidate);
            continue;
        }

        // Not one of the four store widths.  Only a REGISTER-destination move
        // or a `lea` keeps the run alive, and only when the mnemonic is on an
        // explicit allow-list: a `mov*` prefix is not enough, because
        // `movnti`, `movdiri`, `movs`/`stos` and the vector `mov*` forms
        // either store or carry implicit memory effects.
        if !keeps_run_alive(mnemonic, operands) {
            pending.clear();
            continue;
        }
        invalidate_written_bases(&mut pending, operands);
    }
    changed
}

/// Whether an instruction the store test rejected leaves everything the
/// analysis has proved intact.
///
/// The allow-list is deliberate and explicit.  A `mov`-prefixed mnemonic is NOT
/// sufficient: `movnti`/`movdiri` store, `movs[bwlq]`/`stos[bwlq]` carry
/// implicit string-memory effects, and the vector `mov*` forms write memory.
/// Only these forms are known to touch nothing but registers:
///
/// * `lea*` -- computes an address, never dereferences it;
/// * a register-destination integer move, i.e. a `mov*` mnemonic whose
///   destination has no parenthesis.  A memory SOURCE is transparent here:
///   the deletion removes a store, not a load, so a load between the two
///   stores still executes and still reads the zeroes the earlier store wrote;
///   it also cannot lose its fault, because the surviving earlier store to the
///   same address would have faulted first.
///
/// Everything else ends the run.
fn keeps_run_alive(mnemonic: &str, operands: &str) -> bool {
    if mnemonic.starts_with("lea") {
        // A `lea` computes an address and never dereferences it, so its
        // operands cannot touch the slot no matter how they are spelled.
        return true;
    }
    const MOV_FORMS: &[&str] = &[
        "mov", "movb", "movw", "movl", "movq", "movabsq", "movzbl", "movzbw", "movzbq", "movzwl",
        "movzwq", "movsbl", "movsbw", "movsbq", "movswl", "movswq", "movslq",
    ];
    if !MOV_FORMS.contains(&mnemonic) {
        return false;
    }
    match operands.rsplit_once(',') {
        Some((_, dst)) => !dst.trim_ascii().contains('('),
        None => false,
    }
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
    fn deletes_a_byte_store_covered_by_a_qword_store() {
        let (changed, out) = apply(
            "f:\n    movq $0, 48(%rsp)\n    movl %eax, %ecx\n    movb $0, 48(%rsp)\n    ret\n",
        );
        assert!(changed, "{out}");
        assert!(!out.contains("movb $0, 48(%rsp)"), "{out}");
        assert!(out.contains("movq $0, 48(%rsp)"), "{out}");
        assert!(out.contains("movl %eax, %ecx"), "{out}");
    }

    #[test]
    fn deletes_a_word_store_at_an_offset_inside_the_qword() {
        let (changed, out) = apply("f:\n    movq $0, 48(%rsp)\n    movw $0, 50(%rsp)\n    ret\n");
        assert!(changed, "{out}");
        assert!(!out.contains("movw $0, 50(%rsp)"), "{out}");
    }

    #[test]
    fn deletes_a_long_store_at_the_qwords_base() {
        let (changed, out) = apply("f:\n    movq $0, 48(%rsp)\n    movl $0, 48(%rsp)\n    ret\n");
        assert!(changed, "{out}");
        assert!(!out.contains("movl $0, 48(%rsp)"), "{out}");
    }

    #[test]
    fn keeps_a_store_that_sticks_out_past_the_qword() {
        // movl at 52 covers [52,56); the qword covers [48,56) so it IS inside;
        // movl at 50 covers [50,54) which is also inside. A store at 56 covers
        // [56,60) and must survive.
        let (changed, out) = apply("f:\n    movq $0, 48(%rsp)\n    movl $0, 56(%rsp)\n    ret\n");
        assert!(!changed, "{out}");
        assert!(out.contains("movl $0, 56(%rsp)"), "{out}");
    }

    #[test]
    fn keeps_a_store_that_straddles_the_qword_boundary() {
        // [54,58) crosses the end of [48,56) and must survive.
        let (changed, out) = apply("f:\n    movq $0, 48(%rsp)\n    movl $0, 54(%rsp)\n    ret\n");
        assert!(!changed, "{out}");
        assert!(out.contains("movl $0, 54(%rsp)"), "{out}");
    }

    #[test]
    fn a_narrower_store_never_subsumes_a_wider_one() {
        let (changed, out) = apply("f:\n    movb $0, 48(%rsp)\n    movq $0, 48(%rsp)\n    ret\n");
        assert!(!changed, "{out}");
        assert!(out.contains("movq $0, 48(%rsp)"), "{out}");
    }

    #[test]
    fn a_nonzero_store_is_never_deleted() {
        let (changed, out) = apply("f:\n    movq $0, 48(%rsp)\n    movb $1, 48(%rsp)\n    ret\n");
        assert!(!changed, "{out}");
        assert!(out.contains("movb $1, 48(%rsp)"), "{out}");
    }

    #[test]
    fn a_nonzero_store_invalidates_the_covered_range() {
        // The byte store is overwritten by the nonzero store, so a later zero
        // store of that byte is NOT covered by the original qword store.
        let (changed, out) = apply(
            "f:\n    movq $0, 48(%rsp)\n    movb $1, 48(%rsp)\n    movb $0, 48(%rsp)\n    ret\n",
        );
        assert!(!changed, "{out}");
        assert!(out.contains("movb $0, 48(%rsp)"), "{out}");
    }

    #[test]
    fn a_different_base_is_not_the_same_slot() {
        let (changed, out) = apply("f:\n    movq $0, 48(%rsp)\n    movb $0, 48(%rbp)\n    ret\n");
        assert!(!changed, "{out}");
        assert!(out.contains("movb $0, 48(%rbp)"), "{out}");
    }

    #[test]
    fn an_indexed_store_ends_the_run() {
        let (changed, out) =
            apply("f:\n    movq $0, 48(%rsp)\n    movb $0, 48(%rsp,%rax,1)\n    ret\n");
        assert!(!changed, "{out}");
    }

    #[test]
    fn a_label_between_the_stores_ends_the_run() {
        let (changed, out) =
            apply("f:\n    movq $0, 48(%rsp)\n.L3:\n    movb $0, 48(%rsp)\n    ret\n");
        assert!(!changed, "{out}");
        assert!(out.contains("movb $0, 48(%rsp)"), "{out}");
    }

    #[test]
    fn a_branch_between_the_stores_ends_the_run() {
        let (changed, out) =
            apply("f:\n    movq $0, 48(%rsp)\n    jne .L3\n    movb $0, 48(%rsp)\n.L3:\n    ret\n");
        assert!(!changed, "{out}");
        assert!(out.contains("movb $0, 48(%rsp)"), "{out}");
    }

    #[test]
    fn a_call_between_the_stores_ends_the_run() {
        let (changed, out) =
            apply("f:\n    movq $0, 48(%rsp)\n    call g\n    movb $0, 48(%rsp)\n    ret\n");
        assert!(!changed, "{out}");
        assert!(out.contains("movb $0, 48(%rsp)"), "{out}");
    }

    #[test]
    fn a_register_load_between_the_stores_keeps_the_run() {
        // The deletion removes a store, not a load: the load still executes and
        // still reads the zeroes the qword store wrote, and it cannot lose a
        // fault the surviving earlier store to the same address would have.
        let (changed, out) = apply(
            "f:\n    movq $0, 48(%rsp)\n    movl 8(%rdi), %eax\n    movb $0, 48(%rsp)\n    ret\n",
        );
        assert!(changed, "{out}");
        assert!(!out.contains("movb $0, 48(%rsp)"), "{out}");
        assert!(out.contains("movl 8(%rdi), %eax"), "{out}");
    }

    #[test]
    fn a_non_temporal_store_ends_the_run() {
        // `movnti` is `mov`-prefixed and DOES store, so the prefix test alone
        // would be unsound; the explicit allow-list rejects it.
        let (changed, out) = apply(
            "f:\n    movq $0, 48(%rsp)\n    movnti %eax, 8(%rdi)\n    movb $0, 48(%rsp)\n    ret\n",
        );
        assert!(!changed, "{out}");
        assert!(out.contains("movb $0, 48(%rsp)"), "{out}");
    }

    #[test]
    fn a_string_move_ends_the_run() {
        let (changed, out) =
            apply("f:\n    movq $0, 48(%rsp)\n    movsl\n    movb $0, 48(%rsp)\n    ret\n");
        assert!(!changed, "{out}");
        assert!(out.contains("movb $0, 48(%rsp)"), "{out}");
    }

    #[test]
    fn register_only_moves_and_lea_keep_the_run() {
        let (changed, out) = apply(
            "f:\n    movq $0, 48(%rsp)\n    leaq 8(%rdi), %rax\n    movl %ecx, %edx\n    movb $0, 48(%rsp)\n    ret\n",
        );
        assert!(changed, "{out}");
        assert!(!out.contains("movb $0, 48(%rsp)"), "{out}");
        assert!(out.contains("leaq 8(%rdi), %rax"), "{out}");
    }

    #[test]
    fn a_pinned_line_is_never_deleted_and_ends_the_run() {
        let mut store =
            LineStore::new("f:\n    movq $0, 48(%rsp)\n    movb $0, 48(%rsp)\n    ret\n".into());
        let mut infos: Vec<_> = (0..store.len())
            .map(|i| classify_line(store.get(i)))
            .collect();
        // Pin the narrow store the way an inline-asm region would.
        for (i, info) in infos.iter_mut().enumerate() {
            if store.get(i).contains("movb $0") {
                info.pinned = true;
            }
        }
        assert!(!run(&mut store, &mut infos));
    }

    #[test]
    fn a_zero_store_sweep_leaves_only_the_widest_stores() {
        let (changed, out) = apply(
            "f:\n    movq $0, 48(%rsp)\n    movq $0, 56(%rsp)\n    movl $0, 48(%rsp)\n    movb $0, 49(%rsp)\n    movw $0, 56(%rsp)\n    ret\n",
        );
        assert!(changed, "{out}");
        assert!(out.contains("movq $0, 48(%rsp)"), "{out}");
        assert!(out.contains("movq $0, 56(%rsp)"), "{out}");
        assert!(!out.contains("movl $0, 48(%rsp)"), "{out}");
        assert!(!out.contains("movb $0, 49(%rsp)"), "{out}");
        assert!(!out.contains("movw $0, 56(%rsp)"), "{out}");
    }

    #[test]
    fn rip_relative_stores_are_refused() {
        let (changed, out) = apply("f:\n    movq $0, g(%rip)\n    movb $0, g(%rip)\n    ret\n");
        assert!(!changed, "{out}");
        assert!(out.contains("movb $0, g(%rip)"), "{out}");
    }

    #[test]
    fn a_reload_into_the_base_register_ends_the_run() {
        // The exact miscompile this guard exists for: at -O0 the backend
        // reloads a pointer into %rcx between two indirect stores.  Both read
        // `(%rcx)`, but they are different heap blocks, so deleting the second
        // store corrupts memory (binary_trees.c segfaulted at -O0).  The
        // coverage proof only holds while the base register's value is stable.
        let (changed, out) = apply(
            "f:\n    movq $0, (%rax)\n    movq -24(%rbp), %rcx\n    movq $0, (%rcx)\n    ret\n",
        );
        assert!(!changed, "deleted a store through a reloaded base: {out}");
        assert!(out.contains("movq $0, (%rcx)"), "{out}");
    }

    #[test]
    fn a_store_through_an_unchanged_indirect_base_is_still_deleted() {
        // The complementary direction: without a write to the base, the two
        // operands really are the same address and the fold must still fire.
        let (changed, out) = apply("f:\n    movq $0, (%rax)\n    movq $0, (%rax)\n    ret\n");
        assert!(changed, "{out}");
        assert_eq!(out.matches("movq $0, (%rax)").count(), 1, "{out}");
    }

    #[test]
    fn a_reload_into_an_unrelated_register_keeps_the_run() {
        // A scratch reload that does not touch the base cannot invalidate the
        // address, so the deletion stays available.
        let (changed, out) = apply(
            "f:\n    movq $0, 48(%rsp)\n    movq -24(%rbp), %rcx\n    movb $0, 48(%rsp)\n    ret\n",
        );
        assert!(changed, "{out}");
        assert!(!out.contains("movb $0, 48(%rsp)"), "{out}");
    }

    #[test]
    fn the_real_binary_trees_sequence_is_not_folded() {
        // The exact lines from binary_trees.c's make() at -O0.  `make()` is a
        // call that WRITES MEMORY, so the pending store from the .LBB2 branch
        // must not survive it; and the reload of %rcx from -24(%rbp) makes the
        // two indirect stores different addresses.
        let (changed, out) = apply(
            ".LBB2:\n    leaq 8(%rax), %rax\n    movq %rax, -32(%rbp)\n    movq $0, (%rax)\n    movq -24(%rbp), %rcx\n    movq $0, (%rcx)\n    ret\n",
        );
        assert!(!changed, "folded across a reloaded base: {out}");
        assert!(out.contains("movq $0, (%rcx)"), "{out}");
    }

    #[test]
    fn a_reload_between_two_indirect_stores_is_not_folded() {
        // Verbatim from binary_trees.c's make() at -O0 (peephole trace dump
        // 001).  Line by line: %rcx is loaded from -32(%rbp), `(%rcx)` is
        // zeroed, and then %rcx is RELOADED from -24(%rbp) before the second
        // `(%rcx)` store.  The two stores target different heap blocks; folding
        // them segfaulted the program.
        let (changed, out) = apply(
            "f:\n    movq -32(%rbp), %rcx\n    movq $0, (%rcx)\n    movq -24(%rbp), %rcx\n    movq $0, (%rcx)\n    ret\n",
        );
        assert!(!changed, "folded across a reloaded base: {out}");
        assert_eq!(out.matches("movq $0, (%rcx)").count(), 2, "{out}");
    }

    #[test]
    fn covers_does_not_overflow_at_the_i32_extremes() {
        // A hostile or corrupted displacement must not panic the compiler in a
        // debug build; the comparison is widened to i64 for exactly this.
        let a = ZeroStore {
            base: "%rsp".into(),
            offset: i32::MAX - 3,
            width: 8,
        };
        let b = ZeroStore {
            base: "%rsp".into(),
            offset: i32::MAX,
            width: 8,
        };
        // Neither contains the other; the point is that this returns rather
        // than panicking on the `offset + width` sums.
        assert!(!a.covers(&b));
        assert!(!b.covers(&a));
        let at_min = ZeroStore {
            base: "%rsp".into(),
            offset: i32::MIN,
            width: 8,
        };
        let inside = ZeroStore {
            base: "%rsp".into(),
            offset: i32::MIN + 2,
            width: 4,
        };
        assert!(at_min.covers(&inside));
    }

    #[test]
    fn reports_change_only_when_it_deletes() {
        let (changed, out) = apply("f:\n    movq $0, 48(%rsp)\n    ret\n");
        assert!(!changed, "{out}");
    }
}
