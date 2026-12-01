//! Compile time must not grow with the square of a function.
//!
//! Each pass below folds once per statement, and after every fold the
//! liveness facts must describe the rewritten text.  Re-analysing the whole
//! function per fold made a 2,000-statement `double` function compile in
//! 144 s at `-O0` (GCC 16.2: 0.3 s) and an 8,000-statement integer one in
//! 27 s at `-O2` (GCC: 6.7 s).  A fold is local, and the facts are refreshed
//! by a local splice (`FileLiveness::refresh_span`,
//! `FpLiveness::refresh_span`).
//!
//! Counted, not timed: a function of `FOLDS` statements must cost no
//! whole-function analysis beyond the one that builds the facts.
use super::liveness::{FULL_REFRESHES, LIVENESS_BUILDS};
use super::*;

const FOLDS: usize = 200;

/// A function as the compiler emits one, with both `ret` sets published.
fn function(body: &str) -> (LineStore, Vec<LineInfo>) {
    let asm = format!(
        "f:\n.cfi_startproc\n    pushq %rbp\n    movq %rsp, %rbp\n    subq $64, %rsp\n    \
         # LCCC_RET_XMM 1\n    # LCCC_RET_RDX 0\n{body}    movq %rbp, %rsp\n    popq %rbp\n    \
         ret\n.cfi_endproc\n"
    );
    let store = LineStore::new(asm);
    let infos = (0..store.len())
        .map(|i| classify_line(store.get(i)))
        .collect();
    (store, infos)
}

fn deleted(infos: &[LineInfo]) -> usize {
    infos.iter().filter(|info| info.is_nop()).count()
}

/// Whole-function analyses of both oracles since the last call:
/// `(vector re-analyses, GP re-analyses, GP builds)`.
fn take_counts() -> (usize, usize, usize) {
    (
        fp_liveness::take_refresh_count(),
        FULL_REFRESHES.with(|count| count.replace(0)),
        LIVENESS_BUILDS.with(|count| count.replace(0)),
    )
}

#[test]
fn folding_fp_loads_into_consumers_analyses_no_function_again() {
    let body: String = (0..FOLDS)
        .map(|k| format!("    movsd {}(%rdi), %xmm5\n    mulsd %xmm5, %xmm0\n", 8 * k))
        .collect();
    let (mut store, mut infos) = function(&body);
    take_counts();
    assert!(memory_fold::fold_fp_register_loads(&mut store, &mut infos));
    assert_eq!(deleted(&infos), FOLDS);
    assert_eq!(take_counts().0, 0);
}

#[test]
fn retargeting_fp_loads_into_copies_analyses_no_function_again() {
    let body: String = (0..FOLDS)
        .map(|k| {
            format!(
                "    movsd {}(%rdi), %xmm5\n    movapd %xmm5, %xmm6\n    addsd %xmm6, %xmm0\n",
                8 * k
            )
        })
        .collect();
    let (mut store, mut infos) = function(&body);
    take_counts();
    assert!(memory_fold::retarget_fp_load_into_copy(
        &mut store, &mut infos
    ));
    assert_eq!(deleted(&infos), FOLDS);
    assert_eq!(take_counts().0, 0);
}

#[test]
fn forwarding_fp_stores_to_loads_analyses_no_function_again() {
    // A spill and its reload, a statement apart; the forwarded register
    // becomes live from the reload back to the spill.
    let body: String = (0..FOLDS)
        .map(|k| {
            format!(
                "    movsd {}(%rdi), %xmm1\n    movsd %xmm1, -8(%rbp)\n    addsd %xmm1, %xmm2\n    \
                 movsd -8(%rbp), %xmm3\n    addsd %xmm3, %xmm0\n",
                8 * k
            )
        })
        .collect();
    let (mut store, mut infos) = function(&body);
    take_counts();
    assert!(store_forwarding::global_store_forwarding(
        &mut store, &mut infos
    ));
    let forwarded = (0..store.len())
        .filter(|&n| !infos[n].is_nop() && store.get(n).contains("movq %xmm1, %xmm3"))
        .count();
    assert_eq!(forwarded, FOLDS);
    let (fp_full, gp_full, gp_builds) = take_counts();
    assert_eq!((fp_full, gp_full, gp_builds), (0, 0, 1));
}

#[test]
fn forwarding_gp_stores_to_loads_analyses_no_function_again() {
    let body: String = (0..FOLDS)
        .map(|k| {
            format!(
                "    movq {}(%rdi), %rcx\n    movq %rcx, -8(%rbp)\n    addq %rcx, %rdx\n    \
                 movq -8(%rbp), %rsi\n    addq %rsi, %rax\n",
                8 * k
            )
        })
        .collect();
    let (mut store, mut infos) = function(&body);
    take_counts();
    assert!(store_forwarding::global_store_forwarding(
        &mut store, &mut infos
    ));
    let forwarded = (0..store.len())
        .filter(|&n| !infos[n].is_nop() && store.get(n).contains("movq %rcx, %rsi"))
        .count();
    assert_eq!(forwarded, FOLDS);
    let (_, gp_full, gp_builds) = take_counts();
    assert_eq!((gp_full, gp_builds), (0, 1));
}

#[test]
fn folding_copies_into_lea_bases_builds_the_facts_once() {
    let body: String = (0..FOLDS)
        .map(|_| "    leaq 8(%rsi), %rcx\n    movq %rcx, %rsi\n    addq (%rsi), %rdx\n".to_string())
        .collect();
    let (mut store, mut infos) = function(&format!("{body}    movq %rdx, %rax\n"));
    take_counts();
    assert!(relay_and_lea::fold_copy_into_lea_base(
        &mut store, &mut infos
    ));
    assert_eq!(deleted(&infos), FOLDS);
    let (_, gp_full, gp_builds) = take_counts();
    assert_eq!((gp_full, gp_builds), (0, 1));
}

#[test]
fn folding_copies_into_dying_operands_analyses_no_function_again() {
    let body: String = (0..FOLDS)
        .map(|k| {
            format!(
                "    movq %rdi, %rdx\n    addq %rcx, %rdx\n    movq %rdx, {0}(%rsi)\n    \
                 movq {0}(%rsi), %rcx\n",
                8 * k
            )
        })
        .collect();
    let (mut store, mut infos) = function(&format!("{body}    movq %rcx, %rax\n"));
    take_counts();
    assert!(load_op_fuse::fold_copy_into_dying_operand(
        &mut store, &mut infos
    ));
    assert_eq!(deleted(&infos), FOLDS);
    let (_, gp_full, gp_builds) = take_counts();
    assert_eq!((gp_full, gp_builds), (0, 1));
}
