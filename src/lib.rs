#![recursion_limit = "512"]
// Crate policy: `unused_mut` and `unused_assignments` are deliberately NOT
// allowed. An assignment whose value is never read is dead state, and dead
// state has hidden live defects in this codebase twice -- `fold_induction_copyback`
// computed a refusal flag it never read, and the nested-function parser computed
// an alignment attribute nothing could consume. Both lints are enforced
// crate-wide so that cannot recur quietly. The remaining allows are structural:
// `dead_code` covers backend entry points reached only from the CLI and trait
// impls; `unused_imports` covers cfg-gated re-exports; `unreachable_code` covers
// faithful mirrors of C semantics that are provably unreachable.
#![allow(dead_code, unused_imports, unreachable_code)]
//! Clippy policy.
//!
//! This codebase deliberately does not conform to the default `clippy::all` /
//! `clippy::perf` / `clippy::style` / `clippy::complexity` lint set. In a
//! correctness-critical compiler that is fuzzed, differentially tested against
//! GCC, and boot-tested on the Linux kernel, mechanically "fixing" a lint that
//! fires 1000+ times across ~70 categories is churn with real (if small) risk:
//! e.g. `clone_on_copy` rewrites are semantics-preserving by construction, but a
//! `needless_range_loop` or `question_mark` rewrite in an else-if chain is not —
//! and clippy-1.98's own `--fix` emits *non-compiling* `let...else` for the
//! latter, which is why it is suppressed rather than applied wholesale here.
//!
//! The lints below are the exact set the tree violates. They are allowed at the
//! crate root (the same mechanism this file already uses for the rustc lints
//! above) rather than suppressed per-site, so a future contributor who does
//! fix a category can delete its line here and get an immediate, complete list
//! of the remaining sites from a fresh `cargo clippy` run. Generated code is
//! byte-identical with and without this block; it only affects compiler-build
//! diagnostics. CI runs clippy **strict** -- `cargo clippy --all-targets
//! --profile fastbuild --locked -j 2 -- -D warnings`, with no
//! `continue-on-error` anywhere in `.github/workflows/ci.yml` -- so this list is
//! load-bearing rather than advisory: any category removed from it before its
//! sites are fixed turns hosted CI red. That is the intended failure mode, and
//! the reason the list is kept to the exact set the tree violates instead of a
//! comfortable superset.
// A *newer* Clippy spells names this list cannot avoid naming (see
// scripts/clippy_msrv_lints.txt). An older Clippy reports those names as
// `unknown_lints`, which `-D warnings` promotes to an error and the declared
// `rust-version` in Cargo.toml would stop building; this allow is scoped to
// this crate for exactly that reason. It is not a licence to misspell: the
// `clippy` CI gate runs scripts/check_clippy_policy.py, which fails on any
// unknown lint that is not a documented, dated entry in that file.
#![allow(unknown_lints)]
#![allow(
    clippy::bind_instead_of_map,
    clippy::chunks_exact_to_as_chunks,
    clippy::clone_on_copy,
    clippy::collapsible_if,
    clippy::collapsible_match,
    clippy::doc_lazy_continuation,
    clippy::doc_overindented_list_items,
    clippy::empty_line_after_doc_comments,
    clippy::enum_variant_names,
    clippy::explicit_counter_loop,
    clippy::extend_with_drain,
    clippy::field_reassign_with_default,
    clippy::for_kv_map,
    clippy::if_same_then_else,
    clippy::implicit_saturating_sub,
    clippy::int_plus_one,
    clippy::iter_cloned_collect,
    clippy::large_enum_variant,
    clippy::len_zero,
    clippy::let_and_return,
    clippy::manual_checked_ops,
    clippy::manual_clamp,
    clippy::manual_contains,
    clippy::manual_div_ceil,
    clippy::manual_find,
    clippy::manual_flatten,
    clippy::manual_is_multiple_of,
    clippy::manual_pattern_char_comparison,
    clippy::manual_range_contains,
    clippy::manual_range_patterns,
    clippy::manual_saturating_arithmetic,
    clippy::manual_slice_fill,
    clippy::manual_split_once,
    clippy::manual_strip,
    clippy::map_entry,
    clippy::map_flatten,
    clippy::match_like_matches_macro,
    clippy::match_result_ok,
    clippy::mut_range_bound,
    clippy::needless_borrow,
    clippy::needless_borrows_for_generic_args,
    clippy::needless_ifs,
    clippy::needless_late_init,
    clippy::needless_lifetimes,
    clippy::needless_range_loop,
    clippy::needless_return,
    clippy::new_without_default,
    clippy::op_ref,
    clippy::precedence,
    clippy::ptr_arg,
    clippy::question_mark,
    clippy::redundant_closure,
    clippy::redundant_closure_call,
    clippy::redundant_guards,
    clippy::redundant_slicing,
    clippy::single_match,
    clippy::slow_vector_initialization,
    clippy::too_many_arguments,
    clippy::trim_split_whitespace,
    clippy::type_complexity,
    clippy::unnecessary_cast,
    clippy::unnecessary_get_then_check,
    clippy::unnecessary_lazy_evaluations,
    clippy::unnecessary_map_or,
    clippy::unnecessary_sort_by,
    clippy::unnecessary_to_owned,
    clippy::unnecessary_unwrap,
    clippy::unneeded_struct_pattern,
    clippy::unneeded_wildcard_pattern,
    clippy::unwrap_or_default,
    clippy::useless_borrows_in_formatting,
    clippy::useless_format,
    clippy::vec_init_then_push,
    clippy::while_let_loop,
    clippy::wrong_self_convention
)]

// Every module -- library or standalone binary, including macro bodies
// expanded at a binary call site -- spells the CLI output path as
// `lccc::cli::*`. `extern crate self` supplies that name inside the
// library itself; the binaries already have it as an extern crate.
extern crate self as lccc;

pub mod backend;
pub(crate) mod common;
pub mod driver;

/// Best-effort CLI text output. Public so `lccc-ld` and the per-ISA drivers
/// cannot reintroduce a panicking `eprintln!` on a closed stderr pipe.
///
/// The short alias is deliberate: all 1,100 CLI-text call sites spell
/// `lccc::cli::stderr_line(...)`. The full `lccc::cli_output::...` path
/// pushed debug-print lines past rustfmt's 100-column limit, which wrapped
/// one-line statements into four and grew `emit_int_binop_impl` from 498 to
/// 501 lines -- tripping the `fns_over_500` audit ratchet. Ten saved columns
/// per call site keep those statements on one line and keep the ratchet flat.
pub use common::cli_output as cli;
pub(crate) mod frontend;
pub(crate) mod ir;
pub mod linker_entry;
pub(crate) mod passes;
pub(crate) mod pgo;
#[cfg(test)]
pub(crate) mod test_support;

/// Convert process arguments to the compiler's textual option representation.
///
/// Rust's `std::env::args()` panics while iterating if any argument is not
/// valid Unicode. Unix pathnames are arbitrary byte sequences, so malformed
/// argv must be reported as a user input error, never as an internal compiler
/// panic. The driver still has a String-based path model; until that is
/// migrated end-to-end, reject non-Unicode arguments explicitly rather than
/// lossy-converting them into a different pathname.
fn collect_cli_args(
    args: impl IntoIterator<Item = std::ffi::OsString>,
) -> Result<Vec<String>, String> {
    args.into_iter()
        .enumerate()
        .map(|(index, arg)| {
            arg.into_string().map_err(|arg| {
                format!(
                    "command-line argument {index} is not valid UTF-8 ({arg:?}); \
                     non-UTF-8 path arguments are not supported yet"
                )
            })
        })
        .collect()
}

/// Shared entry point for all compiler binaries. Spawns the real work on a
/// thread with a large stack so deeply recursive C files don't overflow.
pub fn compiler_main() {
    const STACK_SIZE: usize = 64 * 1024 * 1024; // 64 MB
    let builder = std::thread::Builder::new().stack_size(STACK_SIZE);
    let handler = builder
        .spawn(|| {
            let args = collect_cli_args(std::env::args_os())?;
            let mut driver = driver::Driver::new();
            if driver.parse_cli_args(&args)? {
                return Ok(());
            }
            if !driver.has_input_files() {
                return Err("no input files".to_string());
            }
            driver.run()
        })
        .expect("failed to spawn main thread");

    match handler.join() {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            // With several inputs each failure has been reported under the
            // diagnostics of its own file.
            if e != driver::Driver::REPORTED {
                lccc::cli::stderr_line(format_args!("ccc: error: {}", e));
            }
            std::process::exit(1);
        }
        Err(e) => {
            if let Some(s) = e.downcast_ref::<&str>() {
                lccc::cli::stderr_line(format_args!("ccc: internal error: {}", s));
            } else if let Some(s) = e.downcast_ref::<String>() {
                lccc::cli::stderr_line(format_args!("ccc: internal error: {}", s));
            } else {
                lccc::cli::stderr_line(format_args!("ccc: internal error (thread panicked)"));
            }
            std::process::exit(1);
        }
    }
}

/// Print the MachInst instruction-selection coverage census (no-op unless
/// `CCC_ISEL_STATS=1`). Exposed for the driver binary.
pub fn isel_stats_report() {
    crate::backend::x86::codegen::isel::stats::report();
}


#[cfg(test)]
mod cli_argument_tests {
    use super::collect_cli_args;

    #[test]
    fn utf8_arguments_are_preserved() {
        let args = vec![
            std::ffi::OsString::from("lccc"),
            std::ffi::OsString::from("-O2"),
            std::ffi::OsString::from("source.c"),
        ];
        assert_eq!(
            collect_cli_args(args).unwrap(),
            vec!["lccc".to_string(), "-O2".to_string(), "source.c".to_string()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_arguments_are_reported_without_panicking() {
        use std::os::unix::ffi::OsStringExt;

        let args = vec![
            std::ffi::OsString::from("lccc"),
            std::ffi::OsString::from_vec(b"source-\\xff.c".to_vec()),
        ];
        let error = collect_cli_args(args).unwrap_err();
        assert!(error.contains("argument 1"), "{error}");
        assert!(error.contains("not valid UTF-8"), "{error}");
        assert!(
            error.contains("non-UTF-8 path arguments are not supported yet"),
            "{error}"
        );
    }
}
