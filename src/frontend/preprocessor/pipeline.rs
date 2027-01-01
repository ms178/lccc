//! Full C preprocessor implementation.
//!
//! Struct definition, core preprocessing pipeline, directive dispatch,
//! and public configuration API. Predefined macros and target configuration
//! live in `predefined_macros`, pragma handling in `pragmas`, and text
//! processing (comment stripping, line joining) in `text_processing`.

use crate::common::fx_hash::{FxHashMap, FxHashSet};
use std::fmt::Write;
use std::path::PathBuf;
use std::rc::Rc;

use super::builtin_macros::define_builtin_macros;
use super::conditionals::{ConditionalStack, evaluate_condition};
use super::macro_defs::{
    DefineError, MacroDef, MacroTable, SavedMacroDefinition, try_parse_define,
};
use super::text_processing::{
    CommentSegments, LineResolver, LineResolverData, LineSegments, split_first_word,
    strip_line_comment,
};
use super::utils::{
    hash_token_len, is_digit_separator, is_ident_cont, is_ident_start, less_punctuator_len,
    paste_token_len, ppnumber_end, skip_literal_bytes,
};

/// Deduplicate a list of macro names, preserving order (first occurrence wins).
/// Used to remove duplicate names from nested macro expansions.
fn dedup_macro_names(names: Vec<String>) -> Vec<String> {
    let mut unique = Vec::with_capacity(8);
    for name in names {
        if !unique.contains(&name) {
            unique.push(name);
        }
    }
    unique
}

/// Maximum number of newlines to accumulate while joining lines for unbalanced
/// parentheses in macro arguments. Prevents runaway accumulation when a source
/// file has a genuinely unbalanced parenthesis. Must be large enough to handle
/// real-world macro calls that span many lines (e.g., QEMU's qapi-introspect.c
/// has a single QLIT_QLIST() macro invocation spanning ~32000 lines).
const MAX_PENDING_NEWLINES: usize = 100_000;

/// A preprocessor diagnostic with source location information.
///
/// Stores the file name, line number, and column where the diagnostic was
/// generated, enabling GCC-compatible `file:line:col: error:` / `file:line:col: warning:`
/// output for `#error`, `#warning`, and missing `#include` errors.
#[derive(Debug, Clone)]
pub struct PreprocessorDiagnostic {
    /// Diagnostic category. `None` is GCC's unclassified preprocessor
    /// warning: `-w` silences it and plain `-Werror` promotes it, but no
    /// leaf `-Wno-...`/`-Werror=...` switch controls it.
    pub kind: Option<crate::common::error::WarningKind>,
    /// The source file where the diagnostic originated.
    pub file: String,
    /// The 1-based line number in the source file.
    pub line: usize,
    /// The 1-based column number in the source file.
    pub col: usize,
    /// The diagnostic message text (e.g., `#error "bad config"`).
    pub message: String,
}

/// How a message pragma's diagnostic is reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PragmaSeverity {
    /// `#pragma GCC warning "..."`: a warning no `-W` option controls (GCC
    /// 16.2 reports it under `-Wno-cpp` and does not promote it with
    /// `-Werror=cpp`; plain `-Werror` promotes it like any warning).
    Warning,
    /// A malformed `#pragma message`: `-Wpragmas`, as in GCC.
    PragmasWarning,
    /// `#pragma message "..."`: a note.  GCC evaluates this pragma in the C
    /// front end, after preprocessing, so `-E` prints nothing for it.
    Note,
}

/// One diagnostic of a message pragma.  `#pragma GCC error` needs no entry
/// here: it is an ordinary preprocessor error.
#[derive(Debug, Clone)]
pub struct PragmaDiagnostic {
    pub severity: PragmaSeverity,
    pub diagnostic: PreprocessorDiagnostic,
    /// Only categorized pragma warnings need a scoped selection snapshot.
    /// Notes and uncategorized GCC warnings retain no extra allocation.
    pub warning_config: Option<Box<crate::common::error::WarningConfig>>,
}

/// Execution order across the independently stored warning and pragma payloads.
/// File/line sorting is invalid across includes, repeated includes and #line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreprocessorDiagnosticIndex {
    Warning(usize),
    Pragma(usize),
}

/// Source macro definition tracked for -Wunused-macros.
#[derive(Debug, Clone)]
struct UnusedMacroDef {
    name: String,
    file: String,
    line: usize,
    col: usize,
    config: crate::common::error::WarningConfig,
    used: bool,
    active: bool,
}

pub struct Preprocessor {
    pub(super) macros: MacroTable,
    unused_macro_defs: Vec<UnusedMacroDef>,
    active_unused_macros: FxHashMap<String, usize>,
    /// Nesting depth of `#include`/force-include preprocessing.  GCC's
    /// `-Wunused-macros` only reports macros defined in the main source file,
    /// never definitions inherited from headers or the command line.
    include_depth: usize,
    /// GNU `#assert` predicate/answer table, seeded with the target's
    /// predefined assertions (GCC target sources) by `set_target`.
    pub(super) assertions: super::assertions::AssertionTable,
    conditionals: ConditionalStack,
    pub(super) includes: Vec<String>,
    pub(super) filename: String,
    pub(super) errors: Vec<PreprocessorDiagnostic>,
    /// Collected preprocessor warnings (e.g., #warning directives).
    pub(super) warnings: Vec<PreprocessorDiagnostic>,
    pub(super) diagnostic_pragmas: crate::common::diagnostic_pragma::DiagnosticPragmas,
    warning_configs: Vec<crate::common::error::WarningConfig>,
    diagnostic_order: Vec<PreprocessorDiagnosticIndex>,
    /// Diagnostics of the message pragmas (`#pragma GCC warning`,
    /// `#pragma message`), in source order; see [`PragmaDiagnostic`].
    pub(super) pragma_diagnostics: Vec<PragmaDiagnostic>,
    /// Include search paths (from -I flags)
    pub(super) include_paths: Vec<PathBuf>,
    /// Quote include paths (from -iquote flags), searched only for #include "..."
    pub(super) quote_include_paths: Vec<PathBuf>,
    /// System include paths explicitly added (from -isystem flags)
    pub(super) isystem_include_paths: Vec<PathBuf>,
    /// After include paths (from -idirafter flags), searched last
    pub(super) after_include_paths: Vec<PathBuf>,
    /// System include paths (default search paths)
    pub(super) system_include_paths: Vec<PathBuf>,
    /// Files currently being processed (for recursion detection).
    pub(super) include_stack: Vec<PathBuf>,
    /// Search-chain slot that supplied each file, or None for the primary
    /// source, an absolute include, or an include found beside its parent.
    pub(super) include_origins: Vec<Option<usize>>,
    /// Lazily normalized once per search-path configuration.
    pub(super) include_search_chain: std::cell::OnceCell<super::includes::IncludeSearchChain>,
    /// Files that have been included with #pragma once (path fallback).
    pub(super) pragma_once_files: FxHashSet<PathBuf>,
    /// Device/inode identities for #pragma once files.  This avoids double
    /// inclusion via different paths/symlinks/hardlinks on Linux filesystems.
    pub(super) pragma_once_identities: FxHashSet<(u64, u64)>,
    /// Whether to actually resolve includes (can be disabled for testing)
    pub(super) resolve_includes: bool,
    /// Declarations to inject into the output (from #include processing).
    pub(super) pending_injections: Vec<String>,
    /// Stack for #pragma push_macro / pop_macro.
    /// Includes ownership/suppression of lazy builtins with no stored body.
    pub(super) macro_save_stack: FxHashMap<String, Vec<SavedMacroDefinition>>,
    /// Line offset set by #line directive: effective_line = line_offset + (source_line - line_offset_base)
    /// When None, no #line has been issued and __LINE__ uses the source line directly.
    line_override: Option<(usize, usize)>, // (target_line, source_line_at_directive)
    /// Set by a `#line` (or GNU linemarker) directive until the line marker
    /// that makes diagnostics follow it is emitted: the marker's trailing
    /// flags (`""` for `#line`, e.g. `" 1"` for `# 1 "x.h" 1`).
    line_marker_due: Option<String>,
    /// #pragma weak directives: (symbol, optional_alias_target)
    /// - (symbol, None) means "mark symbol as weak"
    /// - (symbol, Some(target)) means "symbol is a weak alias for target"
    pub weak_pragmas: Vec<(String, Option<String>)>,
    /// Any active STDC FENV_ACCESS ON in this TU, including _Pragma and
    /// force-includes. Monotone: later OFF cannot erase earlier obligations.
    pub fenv_access_requested: bool,
    /// #pragma redefine_extname directives: (old_name, new_name)
    pub redefine_extname_pragmas: Vec<(String, String)>,
    /// Accumulated output from force-included files (-include).
    /// Prepended to the main source's preprocessed output so that pragma
    /// synthetic tokens (e.g., visibility push/pop) take effect.
    force_include_output: String,
    /// Cache for include path resolution.
    /// Maps (include_path, is_system, current_dir_key) to the resolved filesystem path.
    /// This avoids repeated `stat()` calls when the same header is included from
    /// multiple locations with the same include search path configuration.
    /// The current_dir_key is the parent directory of the including file for quoted
    /// includes (since resolution depends on it), or empty for system includes.
    pub(super) include_resolve_cache:
        FxHashMap<(String, bool, PathBuf), Option<super::includes::IncludeResolution>>,
    /// Include guard detection: maps file paths to their guard macro names.
    ///
    /// After preprocessing an included file, we scan the raw source to detect if
    /// the entire file is wrapped in a classic include guard pattern:
    ///   #ifndef GUARD_MACRO
    ///   #define GUARD_MACRO
    ///   ...
    ///   #endif
    ///
    /// On subsequent #include of the same file, if the guard macro is still defined,
    /// we skip re-processing entirely (same optimization as GCC/Clang).
    pub(super) include_guard_macros: FxHashMap<PathBuf, String>,
    /// Reusable FxHashSet for directive-level macro expansion (handle_if, handle_elif,
    /// handle_line_directive, #error). Avoids allocating a new FxHashSet per directive.
    directive_expanding: FxHashSet<String>,
    /// Macro expansion metadata: maps preprocessed output line numbers to
    /// the macros expanded on that line. Populated during preprocessing and
    /// passed to the SourceManager for diagnostic rendering.
    macro_expansion_info: Vec<crate::common::source::MacroExpansionInfo>,
    /// Make-dependency tracking (-MD/-MMD/-M/-MM): every file the
    /// preprocessor actually opened, in first-open order, paired with a
    /// "resolved inside a system directory" verdict (GCC's -MMD/-MM omit
    /// system-directory headers; -MD/-M list them).  kbuild's fixdep greps
    /// these .d files for CONFIG_* tokens to drive config-flip rebuilds —
    /// headers missing from deps silently starve rebuilds and surface as
    /// undefined-symbol link errors far away from the cause.
    pub(super) dep_files: Vec<(PathBuf, bool)>,
    /// Dedup set for dep_files (first-open order preserved by the Vec).
    pub(super) dep_seen: FxHashSet<PathBuf>,
    /// Mode for `__has_feature` / `__has_extension` capability queries.
    pub(super) feature_mode: super::feature_queries::FeatureMode,
}

impl Preprocessor {
    pub fn new() -> Self {
        // A fresh preprocessor starts in the GCC 16.2 default dialect
        // (gnu23); an explicit older `-std=` switches both halves of it via
        // `set_c23` / `set_gnu_extensions`.
        super::utils::set_c23_dialect(true);
        super::utils::set_gnu_dialect(true);
        let mut pp = Self {
            macros: MacroTable::new(),
            unused_macro_defs: Vec::new(),
            active_unused_macros: FxHashMap::default(),
            include_depth: 0,
            // Default arch mirrors the predefined-macro default; set_target
            // replaces the table for other targets.
            assertions: super::assertions::AssertionTable::for_target("x86_64"),
            conditionals: ConditionalStack::new(),
            includes: Vec::new(),
            filename: String::new(),
            errors: Vec::new(),
            warnings: Vec::new(),
            diagnostic_pragmas: crate::common::diagnostic_pragma::DiagnosticPragmas::new(
                crate::common::error::WarningConfig::new(),
            ),
            warning_configs: Vec::new(),
            diagnostic_order: Vec::new(),
            pragma_diagnostics: Vec::new(),
            include_paths: Vec::new(),
            quote_include_paths: Vec::new(),
            isystem_include_paths: Vec::new(),
            after_include_paths: Vec::new(),
            system_include_paths: Self::default_system_include_paths(),
            include_stack: Vec::new(),
            include_origins: Vec::new(),
            include_search_chain: std::cell::OnceCell::new(),
            pragma_once_files: FxHashSet::default(),
            pragma_once_identities: FxHashSet::default(),
            resolve_includes: true,
            pending_injections: Vec::new(),
            macro_save_stack: FxHashMap::default(),
            line_override: None,
            line_marker_due: None,
            weak_pragmas: Vec::new(),
            fenv_access_requested: false,
            redefine_extname_pragmas: Vec::new(),
            feature_mode: super::feature_queries::FeatureMode::default(),
            force_include_output: String::new(),
            include_resolve_cache: FxHashMap::default(),
            include_guard_macros: FxHashMap::default(),
            directive_expanding: FxHashSet::default(),
            macro_expansion_info: Vec::new(),
            dep_files: Vec::new(),
            dep_seen: FxHashSet::default(),
        };
        pp.define_predefined_macros();
        define_builtin_macros(&mut pp.macros);
        pp
    }

    /// Process source code, expanding macros and handling conditionals.
    /// Returns the preprocessed source with embedded line markers for source tracking.
    pub fn preprocess(&mut self, source: &str) -> String {
        // Emit initial line marker for the main file
        let line_marker = format!("# 1 \"{}\"\n", self.filename);
        let main_output = self.preprocess_source(source, false);
        self.finalize_all_unused_macros();
        // Prepend any output from force-included files (e.g., pragma synthetic tokens)
        let (result, prefix_lines) = if self.force_include_output.is_empty() {
            let prefix_lines = line_marker
                .as_bytes()
                .iter()
                .filter(|&&b| b == b'\n')
                .count() as u32;
            let mut result = line_marker;
            result.push_str(&main_output);
            (result, prefix_lines)
        } else {
            let mut result = std::mem::take(&mut self.force_include_output);
            result.push_str(&line_marker);
            let prefix_lines = result.as_bytes().iter().filter(|&&b| b == b'\n').count() as u32;
            result.push_str(&main_output);
            (result, prefix_lines)
        };
        // Adjust macro expansion line numbers to account for prepended content
        // (line markers, force-include output) that shifts all line numbers.
        if prefix_lines > 0 {
            for info in &mut self.macro_expansion_info {
                info.pp_line += prefix_lines;
            }
        }
        result
    }

    /// Process source code from an included file. Same pipeline as preprocess()
    /// but saves/restores the conditional stack and skips pending_injections.
    pub(super) fn preprocess_included(&mut self, source: &str) -> String {
        self.include_depth += 1;
        let output = self.preprocess_source(source, true);
        self.include_depth -= 1;
        output
    }

    /// Unified preprocessing pipeline for both top-level and included sources.
    ///
    /// When `is_include` is true:
    /// - Saves and restores the conditional stack (each file gets its own)
    /// - Does not emit pending_injections (those only apply to top-level)
    /// - Only processes directives when no multi-line accumulation is pending
    fn preprocess_source(&mut self, source: &str, is_include: bool) -> String {
        // Per C standard (C11 5.1.1.2), translation phases are:
        // Phase 2: Line splicing (backslash-newline removal)
        // Phase 3: Comment replacement
        // So we must join continued lines BEFORE stripping comments.
        //
        // Both transforms return per-line source-position maps so __LINE__
        // can resolve the PHYSICAL line of each token: splicing and comment
        // collapse shift line numbers, and one output line may even contain
        // bytes from several physical lines (tokens after a comment's
        // closing `*/` or after a continuation splice).
        let (joined, join_map) = self.join_continued_lines(source);
        let strict_c90 = !super::utils::dialect().line_comments()
            && !self.macros.asm_mode
            && !self
                .include_stack
                .last()
                .is_some_and(|p| self.is_system_directory(p));
        let mut line_comments = Vec::new();
        let (source, comment_map) =
            Self::strip_block_comments(&joined, strict_c90.then_some(&mut line_comments));
        let mut line_comments = line_comments.into_iter().peekable();
        let mut reported_line_comment = false;
        // Share the join map across every output line. `Rc::from(&[T])` copies
        // the slice; doing that *per line* is Θ(N²) on amalgamations that have
        // both a line-continuation and a multi-line block comment (sqlite3.c
        // ~270k lines previously hung in `build_line_resolver` for minutes).
        let join_map_rc: Rc<[LineSegments]> = match join_map.as_deref() {
            Some(m) if !m.is_empty() => Rc::from(m),
            _ => Rc::from([]),
        };
        let mut output = String::with_capacity(source.len() + source.len() / 4);
        // Absolute offset of the current line's first byte within the
        // comment-stripped text: the base that translates the macro
        // expander's line-relative offsets into the resolver's absolute
        // coordinate space.
        let mut stripped_line_start: usize = 0;
        // Absolute offset of each JOINED-text line start. The join map's
        // breakpoints live in joined-text coordinates; the macro expander
        // queries in stripped-text coordinates (comments collapsed lines /
        // removed bytes). Per-line delta = stripped_start - joined_start.
        let joined_starts: Rc<[usize]> = {
            let mut v = Vec::with_capacity(64);
            let mut off = 0usize;
            for jl in joined.lines() {
                v.push(off);
                off += jl.len() + 1;
            }
            v.into()
        };

        // For included files, save and reset the conditional stack and line override
        let saved_conditionals = if is_include {
            Some(std::mem::take(&mut self.conditionals))
        } else {
            None
        };
        let saved_line_override = if is_include {
            self.line_override.take()
        } else {
            None
        };
        let saved_line_marker_due = if is_include {
            self.line_marker_due.take()
        } else {
            None
        };

        // Buffer for accumulating multi-line macro invocations
        let mut pending_line = String::with_capacity(256);
        let mut pending_newlines: usize = 0;
        // (offset in pending_line, physical line) of each accumulated line.
        let mut pending_starts: Vec<(usize, usize)> = Vec::new();

        // Physical start line of the most recently processed line; used for
        // the flat __LINE__ resolver when flushing accumulated multi-line
        // macro invocations (their text spans lines, so per-line offsets do
        // not apply).
        let mut last_source_line_num: usize = 0;
        // Track current line number in the preprocessed output for macro expansion metadata.
        // Incremented whenever a newline is appended to the output string.
        let mut pp_output_line: u32 = 0;

        // Reusable FxHashSet for macro expansion, avoiding per-line allocation.
        // This set tracks which macros are currently being expanded (to prevent
        // infinite recursion per C11 §6.10.3.4). It's cleared before each use
        // by expand_line_reuse().
        let mut expanding = crate::common::fx_hash::FxHashSet::default();

        // Enable macro expansion tracking for diagnostic "in expansion of macro" notes.
        // Only track at top level (not within included files) to avoid duplicate entries.
        if !is_include {
            self.macros.set_track_expansions(true);
        }

        for (line_num, line) in source.lines().enumerate() {
            // A macro expanded or queried on the previous line was used;
            // consume that record before a #define/#undef on this line can
            // finalize an unused definition.
            self.mark_used_macros();
            // Execute `_Pragma` operators queued by the previous line's macro
            // expansion BEFORE processing this line, so their effects (C99
            // §6.10.9) apply in source order relative to directives.
            self.drain_expansion_effects();
            let trimmed = line.trim();
            // A directive is introduced by the `#` token, which the C95 digraph
            // `%:` also denotes (`%:include <stdio.h>`), so `hash_token_len`
            // answers how many source bytes the introducer spans. It answers 0
            // for `%:%:`, which is a single `##` token: such a line is not a
            // directive at all (gcc -std=c23: `stray '%:%:' in program`), and
            // rewriting the introducer to `#` here would swallow it.

            // Build this output line's source-position resolver: comment
            // breakpoints (if any) composed with the join map give the
            // physical source line of every byte of the line.
            let line_resolver = self.build_line_resolver(
                line_num,
                stripped_line_start,
                &joined_starts,
                &comment_map,
                &join_map_rc,
            );
            let source_line_num = line_resolver.line_at(stripped_line_start);
            // Every iteration contributes exactly one output line, so a line
            // starting more than one physical line after its predecessor
            // follows a line that spanned several (backslash splices, or a
            // block comment collapsed inside a directive). Re-synchronize
            // with blank lines -- inside a multi-line macro invocation by
            // counting them -- so tokens and diagnostics on this and later
            // lines keep their physical line, as `cpp` does.
            if line_num > 0 {
                let gap = source_line_num.saturating_sub(last_source_line_num + 1);
                if gap > 0 {
                    if pending_line.is_empty() {
                        output.extend(std::iter::repeat_n('\n', gap));
                        if !is_include {
                            pp_output_line = pp_output_line
                                .saturating_add(u32::try_from(gap).unwrap_or(u32::MAX));
                        }
                    } else {
                        Self::pend_blank(&mut pending_line, &mut pending_newlines, gap);
                    }
                }
            }
            last_source_line_num = source_line_num;
            self.macros
                .set_line_resolver(line_resolver, self.line_override, stripped_line_start);
            stripped_line_start += line.len() + 1;

            // The phase-3 scanner knows literals, comments and source offsets;
            // only this phase knows conditional activity and #line provenance.
            // Diagnose once per file, including comments in macro arguments,
            // but never in an inactive group or a string/character literal.
            while let Some(comment) =
                line_comments.next_if(|c| c.stripped_offset < stripped_line_start)
            {
                if self.conditionals.is_active() && !reported_line_comment {
                    let physical = join_map_rc
                        .get(comment.joined_line)
                        .map_or(comment.joined_line, |map| {
                            map.line_at(comment.joined_offset)
                        });
                    self.errors.push(PreprocessorDiagnostic {
                        kind: None,
                        file: self.presumed_file_operand().trim_matches('"').to_string(),
                        line: self.presumed_line(physical),
                        col: comment.column,
                        message: "C++ style comments are not allowed in ISO C90".to_string(),
                    });
                    reported_line_comment = true;
                }
            }

            // Directive handling: #if/#ifdef/#ifndef/#elif/#else/#endif must always
            // be processed regardless of pending multi-line accumulation. Other
            // directives (#include, #define, etc.) are only processed when there's
            // no pending line in included files.
            let hash_len = hash_token_len(trimmed.as_bytes());
            let is_directive = hash_len != 0;
            // `col` names the position just after the full introducer, as it
            // does for `#`; `%:` spans two source bytes.
            let hash_col = if is_directive {
                line.len() - line.trim_start().len() + hash_len + 1
            } else {
                0 // never used for a non-directive
            };
            let is_conditional_directive = if is_directive {
                let after_hash = trimmed[hash_len..].trim_start();
                after_hash.starts_with("if")
                    || after_hash.starts_with("elif")
                    || after_hash.starts_with("else")
                    || after_hash.starts_with("endif")
            } else {
                false
            };

            // When we're accumulating a multi-line macro invocation (pending_line
            // is non-empty) and hit a conditional directive, we must process the
            // directive to update the conditional stack but NOT flush the pending
            // line. The macro argument collection must continue across
            // #ifdef/#endif boundaries. This handles cases like:
            //   FOO(1, #ifdef BAR 2, #endif 3)
            // where the #ifdef/#endif must be evaluated but the macro args keep
            // accumulating until the closing ')'.
            if is_conditional_directive && !pending_line.is_empty() {
                // Process the conditional directive (updates conditional stack)
                // Column of the directive keyword (1-based, after '#')
                self.process_directive(trimmed, source_line_num + 1, hash_col);
                // Don't add the directive line to pending_line, don't flush.
                // Just count a newline for line numbering preservation.
                Self::pend_blank(&mut pending_line, &mut pending_newlines, 1);
                continue;
            }

            // Similarly, when accumulating a multi-line macro invocation in an
            // included file, #define/#undef directives must be processed (to
            // register/remove macros) without interrupting the accumulation.
            // Without this, #define directives inside #ifdef blocks in included
            // files would leak into the output as literal text. This mirrors the
            // conditional directive handling above.
            let is_define_undef_directive = if is_directive && !is_conditional_directive {
                let after_hash = trimmed[hash_len..].trim_start();
                after_hash.starts_with("define") || after_hash.starts_with("undef")
            } else {
                false
            };
            if is_define_undef_directive && is_include && !pending_line.is_empty() {
                if self.conditionals.is_active() {
                    self.process_directive(trimmed, source_line_num + 1, hash_col);
                }
                Self::pend_blank(&mut pending_line, &mut pending_newlines, 1);
                continue;
            }

            // Handle #line directives during multi-line accumulation.
            // Generated code (e.g. gforth's prim.i) can have #line directives
            // between every line of code, including in the middle of multi-line
            // expressions. These must be consumed (updating line tracking state)
            // without being appended to the pending accumulation buffer.
            let is_line_directive = if is_directive && !is_conditional_directive {
                let after_hash = trimmed[hash_len..].trim_start();
                after_hash.starts_with("line ")
                    || after_hash.starts_with("line\t")
                    || after_hash
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_digit())
            } else {
                false
            };
            if is_line_directive && !pending_line.is_empty() {
                if self.conditionals.is_active() {
                    self.process_directive(trimmed, source_line_num + 1, hash_col);
                }
                Self::pend_blank(&mut pending_line, &mut pending_newlines, 1);
                continue;
            }

            let process_directive = is_directive && (!is_include || pending_line.is_empty());

            if process_directive {
                // When accumulating a multi-line expression (pending_line is non-empty)
                // and a #define or #undef directive appears, we must expand macros in
                // the accumulated text BEFORE the directive modifies the macro table.
                // This ensures tokens like D(0) are expanded using the macro definition
                // that was active when those tokens were encountered, not the definition
                // (or lack thereof) after the directive. Per C standard, directives take
                // effect for tokens that follow them, not tokens that precede them.
                let output_len_before_directive = output.len();
                if !pending_line.is_empty() && !is_include {
                    let after_hash = trimmed[hash_len..].trim_start();
                    if after_hash.starts_with("define") || after_hash.starts_with("undef") {
                        // The accumulated text spans several physical lines;
                        // expand it against a flat resolver (the current
                        // line) rather than per-line offsets.
                        // Flat resolver: the accumulated text spans several
                        // physical lines, so per-offset resolution does not
                        // apply; the offset base is irrelevant.
                        self.macros.set_line_resolver(
                            Self::accumulated_resolver(&pending_starts),
                            self.line_override,
                            0,
                        );
                        let expanded = self.macros.expand_line_reuse(&pending_line, &mut expanding);
                        self.drain_expansion_effects();
                        pending_line.clear();
                        pending_line.push_str(&expanded);
                        // Already expanded: positions no longer matter.
                        pending_starts.clear();
                        pending_starts.push((0, source_line_num));
                    } else if after_hash.starts_with("include") {
                        // When #include appears in the middle of a multi-line expression
                        // (e.g. a function call with args spanning lines), flush the
                        // pending tokens to output first. The included content must appear
                        // after the preceding tokens, not before them.
                        // Flat resolver: the accumulated text spans several
                        // physical lines, so per-offset resolution does not
                        // apply; the offset base is irrelevant.
                        self.macros.set_line_resolver(
                            Self::accumulated_resolver(&pending_starts),
                            self.line_override,
                            0,
                        );
                        let expanded = self.macros.expand_line_reuse(&pending_line, &mut expanding);
                        self.drain_expansion_effects();
                        let expanded =
                            self.resolve_has_macros_in_code(&expanded, source_line_num + 1);
                        Self::push_accumulated(&mut output, &expanded, pending_newlines);
                        pending_line.clear();
                        pending_newlines = 0;
                    }
                }
                // Column of the directive keyword (1-based, after '#')
                let include_result = self.process_directive(trimmed, source_line_num + 1, hash_col);
                let emitted_include_content =
                    include_result.as_deref().is_some_and(|c| !c.is_empty());
                if let Some(included_content) = include_result {
                    output.push_str(&included_content);
                    // After included content, emit a return-to-parent line marker
                    // so the source manager can map subsequent lines back to the
                    // correct file and line number. source_line_num is 0-based,
                    // and the next line of the parent file is source_line_num + 2
                    // (since the #include directive itself was source_line_num + 1).
                    // After a #line, the presumed line and file (as GCC).
                    let parent_file = if self.line_override.is_some() {
                        self.presumed_file_operand()
                    } else {
                        let file = self
                            .include_stack
                            .last()
                            .map(|p| super::includes::format_path_for_line_directive(p))
                            .unwrap_or_else(|| self.filename.clone());
                        format!("\"{file}\"")
                    };
                    // Flag 2 indicates returning from an include file (GCC convention)
                    let next_line = self.presumed_line(source_line_num + 1);
                    let _ = writeln!(output, "# {next_line} {parent_file} 2");
                } else if is_include {
                    // Included files always emit a newline for non-include
                    // directives (a #line's marker is one).
                    match self.take_line_marker(source_line_num + 1) {
                        Some(marker) => output.push_str(&marker),
                        None => output.push('\n'),
                    }
                }
                // Top-level: emit injected declarations from #include processing
                if !is_include && !self.pending_injections.is_empty() {
                    for decl in std::mem::take(&mut self.pending_injections) {
                        output.push_str(&decl);
                    }
                }
                // Preserve line numbering during multi-line accumulation
                if !is_include {
                    // ...unless the directive already preserved it.  A
                    // #include writes the included text plus a
                    // return-to-parent marker, and that marker names the
                    // parent's NEXT line -- so the directive's own line is
                    // accounted for.  Emitting a newline as well inserted a
                    // phantom line after every include, and every diagnostic
                    // in the rest of the file was then reported one line too
                    // high (`#include <stddef.h>\nint bad = ;` blamed line 3).
                    if !emitted_include_content {
                        if !pending_line.is_empty() {
                            Self::pend_blank(&mut pending_line, &mut pending_newlines, 1);
                        } else if let Some(marker) = self.take_line_marker(source_line_num + 1) {
                            // Stands for the directive's line.
                            output.push_str(&marker);
                        } else {
                            output.push('\n');
                        }
                    }
                    // Update pp_output_line for directive path
                    let added = &output.as_bytes()[output_len_before_directive..];
                    pp_output_line += added.iter().filter(|&&b| b == b'\n').count() as u32;
                }
            } else if self.conditionals.is_active() {
                // Regular line (or directive during include with pending line) -
                // expand macros, handling multi-line macro invocations
                let output_len_before = output.len();
                // C23 inline #embed: splice the byte-list expansion into the
                // line BEFORE macro expansion so prefix/suffix parameter
                // tokens participate in it like any other text.
                let spliced_line;
                let line: &str = match self.splice_inline_embed(line, source_line_num) {
                    Some(replaced) => {
                        spliced_line = replaced;
                        &spliced_line
                    }
                    None => line,
                };
                self.accumulate_and_expand(
                    line,
                    source_line_num,
                    &mut pending_starts,
                    &mut pending_line,
                    &mut pending_newlines,
                    &mut output,
                    &mut expanding,
                );
                // A #line inside the invocation: its marker goes before the
                // flushed text's last line, which comes from this physical
                // line (the invocation's line breaks are re-emitted). Only
                // that line is moved, never the whole output.
                if pending_line.is_empty() && output.len() > output_len_before {
                    if let Some(marker) = self.take_line_marker(source_line_num) {
                        let flushed = &output[output_len_before..output.len() - 1];
                        let last_line =
                            output_len_before + flushed.rfind('\n').map_or(0, |k| k + 1);
                        let last = output.split_off(last_line);
                        output.push_str(&marker);
                        output.push_str(&last);
                    }
                }
                // Collect macro expansion info for diagnostics.
                // If expansion added content to the output, check if macros were used.
                if !is_include && output.len() > output_len_before {
                    let expanded_names = self.macros.take_expanded_macros();
                    if !expanded_names.is_empty() {
                        let unique_names = dedup_macro_names(expanded_names);
                        self.macro_expansion_info
                            .push(crate::common::source::MacroExpansionInfo {
                                pp_line: pp_output_line,
                                macro_names: unique_names,
                            });
                    }
                }
                // Update pp_output_line by counting newlines in the newly added content
                if !is_include {
                    let added = &output.as_bytes()[output_len_before..];
                    pp_output_line += added.iter().filter(|&&b| b == b'\n').count() as u32;
                }
            } else {
                // Inactive conditional block - skip the line but preserve numbering
                if !pending_line.is_empty() {
                    Self::pend_blank(&mut pending_line, &mut pending_newlines, 1);
                } else {
                    output.push('\n');
                    if !is_include {
                        pp_output_line += 1;
                    }
                }
            }
            // A `SOURCE_DATE_EPOCH` the compiler rejected is reported at the token
            // that asked for it, which is where GCC puts it.
            self.report_invalid_source_date_epoch(source_line_num);
        }

        // Pragmas queued by the final line's expansion.
        self.drain_expansion_effects();
        self.mark_used_macros();

        // Flush any remaining pending line
        if !pending_line.is_empty() {
            self.macros.set_line_resolver(
                Self::accumulated_resolver(&pending_starts),
                self.line_override,
                0,
            );
            let expanded = self.macros.expand_line_reuse(&pending_line, &mut expanding);
            self.drain_expansion_effects();
            let expanded = self.resolve_has_macros_in_code(&expanded, last_source_line_num + 1);
            output.push_str(&expanded);
            output.push('\n');
            // Collect macro expansion info for the flushed line
            if !is_include {
                let expanded_names = self.macros.take_expanded_macros();
                if !expanded_names.is_empty() {
                    let unique_names = dedup_macro_names(expanded_names);
                    self.macro_expansion_info
                        .push(crate::common::source::MacroExpansionInfo {
                            pp_line: pp_output_line,
                            macro_names: unique_names,
                        });
                }
            }
        }

        // Disable macro expansion tracking
        if !is_include {
            self.macros.set_track_expansions(false);
        }

        // Restore conditional stack and line override for included files
        if let Some(saved) = saved_conditionals {
            self.conditionals = saved;
        }
        if is_include {
            self.line_override = saved_line_override;
            self.line_marker_due = saved_line_marker_due;
        }

        output
    }

    /// The presumed (`#line`-adjusted) 1-based number of 0-based physical
    /// line `phys`, as `MacroTable::resolve_line` computes it.
    fn presumed_line(&self, phys: usize) -> usize {
        match self.line_override {
            Some((target, base)) => target + phys.saturating_sub(base),
            None => phys + 1,
        }
    }

    /// The presumed filename as a line-marker operand. Unlike __FILE__'s
    /// macro body, provenance must survive a user #define/#undef of __FILE__.
    fn presumed_file_operand(&self) -> String {
        self.macros.source_filename.clone()
    }

    /// The line marker a preceding `#line` made due, for the output line
    /// that comes from 0-based physical line `next_phys`; it makes the
    /// source manager (diagnostics, line tables) follow the directive.
    fn take_line_marker(&mut self, next_phys: usize) -> Option<String> {
        let flags = self.line_marker_due.take()?;
        Some(format!(
            "# {} {}{}\n",
            self.presumed_line(next_phys),
            self.presumed_file_operand(),
            flags
        ))
    }

    /// Build the `__LINE__` resolver for one output line: comment-strip
    /// breakpoints composed with the join map, or the flat fast path.
    ///
    /// `line_num` is the output (comment-stripped) line index; `comment_map`
    /// is indexed by output line and carries `(stripped_offset,
    /// joined_offset, joined_line)` breakpoints (absolute text coordinates);
    /// `join_map` is indexed by joined line and carries
    /// `(joined_offset, physical_line)` splice breakpoints in ABSOLUTE
    /// joined-text coordinates. `stripped_line_start` is the output line's
    /// absolute start in the stripped text and `joined_starts` holds every
    /// joined line's absolute start; their difference is the coordinate
    /// delta that translates splice breakpoints into the expander's
    /// stripped-text coordinate space. Composition gives the physical line
    /// of any byte.
    fn build_line_resolver(
        &self,
        line_num: usize,
        stripped_line_start: usize,
        joined_starts: &Rc<[usize]>,
        comment_map: &Option<Vec<CommentSegments>>,
        join_map: &Rc<[LineSegments]>,
    ) -> LineResolver {
        let jm: &[LineSegments] = join_map.as_ref();
        // Absolute joined-text offset of the joined line this output line
        // starts at. (The joined-line index itself is recovered from the
        // comment map / join map in the match below; only the offset is
        // needed for the splice-breakpoint delta.)
        let j_start: usize = match comment_map.as_deref().and_then(|c| c.get(line_num)) {
            Some(CommentSegments::Mapped(pts)) => match pts.first() {
                Some(&(_, jo, _)) => jo,
                None => joined_starts.get(line_num).copied().unwrap_or(0),
            },
            Some(CommentSegments::Flat(jl)) => joined_starts.get(*jl).copied().unwrap_or(0),
            None => joined_starts.get(line_num).copied().unwrap_or(0),
        };
        // Stripped start - joined start: comment stripping only removes
        // bytes, so the stripped text never runs AHEAD of the joined text
        // and the splice breakpoints shift LEFT by |delta|.
        let delta = stripped_line_start as isize - j_start as isize;
        // Build splice breakpoints in stripped coordinates: (o + delta, o,
        // joined_line). Between breakpoints on this line the stripped and
        // joined offsets advance in lockstep, so line_at()'s
        // joined = jo + (abs - so) lands inside the same splice segment.
        //
        // The join map is a *shared* Rc cloned in O(1). Never `Rc::from`
        // the whole slice here: that copy is Θ(file lines) per output line.
        let splice_points = |pts: &[(usize, usize)], jl: usize| -> LineResolver {
            LineResolver::Mapped(Rc::new(LineResolverData {
                points: pts
                    .iter()
                    .map(|&(o, _)| {
                        let so = (o as isize + delta).max(0) as usize;
                        (so, o, jl)
                    })
                    .collect::<Vec<_>>()
                    .into(),
                join_map: Rc::clone(join_map),
                joined_starts: Rc::clone(joined_starts),
            }))
        };
        match comment_map.as_deref() {
            // No multi-line comments anywhere: the join map is the only
            // possible source of line shifts (single-line comment removal
            // shifts offsets, which the delta absorbs).
            None => match jm.get(line_num) {
                Some(LineSegments::Mapped(pts)) => splice_points(pts, line_num),
                // Flat(phys): a standalone joined line. When earlier lines
                // were spliced, phys is the PHYSICAL line and generally
                // differs from the joined/output line number line_num.
                Some(LineSegments::Flat(phys)) => LineResolver::Flat(*phys),
                None => LineResolver::Flat(line_num),
            },
            Some(c) => {
                match c.get(line_num) {
                    // Comment breakpoints on this line: they already carry
                    // (stripped, joined) absolute pairs.
                    Some(CommentSegments::Mapped(pts)) => {
                        LineResolver::Mapped(Rc::new(LineResolverData {
                            points: pts.clone(),
                            join_map: Rc::clone(join_map),
                            joined_starts: Rc::clone(joined_starts),
                        }))
                    }
                    // No comment breakpoints on this line; the joined line it
                    // came from decides via the join map's splice breakpoints.
                    Some(CommentSegments::Flat(jl)) => match jm.get(*jl) {
                        Some(LineSegments::Mapped(pts)) => splice_points(pts, *jl),
                        Some(LineSegments::Flat(phys)) => LineResolver::Flat(*phys),
                        None => LineResolver::Flat(*jl),
                    },
                    None => LineResolver::Flat(line_num),
                }
            }
        }
    }

    /// Accumulate lines for multi-line macro invocations (unbalanced parens)
    /// and expand when complete.
    ///
    /// The `expanding` parameter is a reusable FxHashSet that avoids per-line
    /// allocation for macro expansion tracking.
    fn accumulate_and_expand(
        &mut self,
        line: &str,
        source_line_num: usize,
        pending_starts: &mut Vec<(usize, usize)>,
        pending_line: &mut String,
        pending_newlines: &mut usize,
        output: &mut String,
        expanding: &mut crate::common::fx_hash::FxHashSet<String>,
    ) {
        if pending_line.is_empty() {
            if Self::has_unbalanced_parens(line) {
                *pending_line = line.to_string();
                *pending_newlines = 1;
                pending_starts.clear();
                pending_starts.push((0, source_line_num));
            } else if self.ends_with_funclike_macro(line) {
                // Line ends with a function-like macro name without '(' on same line.
                // Per C standard, whitespace (including newlines) between macro name
                // and '(' is allowed, so accumulate to check next line for '('.
                *pending_line = line.to_string();
                *pending_newlines = 1;
                pending_starts.clear();
                pending_starts.push((0, source_line_num));
            } else {
                let expanded = self.macros.expand_line_reuse(line, expanding);
                // _Pragma operators queued by this expansion are drained by
                // the caller (this method holds &self; pragma execution needs
                // &mut). They take effect before the next line is processed.
                // After expansion, check if the expanded result ends with a
                // function-like macro name. This handles chained macros like:
                //   #define STEP1(x) x STEP2
                //   #define STEP2(y) y STEP3
                //   STEP1(int)    <- expands to "int STEP2"
                //   (foo)         <- should be STEP2's argument
                // The original source line doesn't end with a func-like macro,
                // but the expanded result does. We need to accumulate the next
                // line so STEP2 can find its '(' argument.
                if self.ends_with_funclike_macro(&expanded) {
                    *pending_line = line.to_string();
                    *pending_newlines = 1;
                    pending_starts.clear();
                    pending_starts.push((0, source_line_num));
                } else {
                    let expanded = self.resolve_has_macros_in_code(&expanded, source_line_num + 1);
                    output.push_str(&expanded);
                    output.push('\n');
                }
            }
        } else {
            // Check if this continuation line starts with '(' (after whitespace)
            // when we were accumulating for a trailing function-like macro name.
            let needs_more = Self::has_unbalanced_parens(pending_line);
            pending_line.push('\n');
            pending_starts.push((pending_line.len(), source_line_num));
            pending_line.push_str(line);
            *pending_newlines += 1;

            if needs_more {
                // Was accumulating for unbalanced parens
                if !Self::has_unbalanced_parens(pending_line)
                    || *pending_newlines > MAX_PENDING_NEWLINES
                {
                    // Accumulated text spans several physical lines: expand
                    // against a flat resolver (the current line).
                    // Flat resolver: per-offset resolution does not apply
                    // to the multi-line accumulated buffer; the offset base
                    // is irrelevant.
                    self.macros.set_line_resolver(
                        Self::accumulated_resolver(pending_starts),
                        self.line_override,
                        0,
                    );
                    let expanded = self.macros.expand_line_reuse(pending_line, expanding);
                    // Check if the expanded result ends with a function-like macro
                    // that needs args from the next line (chained macros).
                    if self.ends_with_funclike_macro(&expanded)
                        && *pending_newlines <= MAX_PENDING_NEWLINES
                    {
                        // Don't clear pending_line - keep accumulating
                    } else {
                        let expanded =
                            self.resolve_has_macros_in_code(&expanded, source_line_num + 1);
                        Self::push_accumulated(output, &expanded, *pending_newlines);
                        pending_line.clear();
                        *pending_newlines = 0;
                    }
                }
            } else {
                // Was accumulating for a trailing function-like macro or query
                // operator.  Keep accumulating while an argument list is open,
                // or while only trivia follows the candidate: C whitespace
                // includes blank lines and comments before the operand token.
                if (Self::has_unbalanced_parens(pending_line)
                    || self.ends_with_funclike_macro(pending_line))
                    && *pending_newlines <= MAX_PENDING_NEWLINES
                {
                    // The operand has not arrived yet (or its parens are open).
                } else {
                    // Parens balanced or next line didn't start with '(' - expand now.
                    // Accumulated text spans several physical lines: expand
                    // against a flat resolver (the current line).
                    // Flat resolver: per-offset resolution does not apply
                    // to the multi-line accumulated buffer; the offset base
                    // is irrelevant.
                    self.macros.set_line_resolver(
                        Self::accumulated_resolver(pending_starts),
                        self.line_override,
                        0,
                    );
                    let expanded = self.macros.expand_line_reuse(pending_line, expanding);
                    // Check if the expanded result itself ends with a function-like
                    // macro name that needs args from the next line (chained macros).
                    if self.ends_with_funclike_macro(&expanded)
                        && *pending_newlines <= MAX_PENDING_NEWLINES
                    {
                        // Don't clear pending_line - keep accumulating
                    } else {
                        let expanded =
                            self.resolve_has_macros_in_code(&expanded, source_line_num + 1);
                        Self::push_accumulated(output, &expanded, *pending_newlines);
                        pending_line.clear();
                        *pending_newlines = 0;
                    }
                }
            }
        }
    }

    /// Account for `n` source lines that belong to an accumulated multi-line
    /// invocation without contributing text (directives, inactive lines,
    /// lines merged into the previous one): as empty lines, so the line
    /// breaks the expander re-emits after the invocation include them.
    fn pend_blank(pending_line: &mut String, pending_newlines: &mut usize, n: usize) {
        pending_line.extend(std::iter::repeat_n('\n', n));
        *pending_newlines += n;
    }

    /// Resolver for an accumulated multi-line buffer from the start offset
    /// and physical line of each of its lines. Comments and splices on
    /// ordinary lines no longer merge lines, so a line's start is exact for
    /// its bytes.
    fn accumulated_resolver(starts: &[(usize, usize)]) -> LineResolver {
        match starts {
            [] => LineResolver::Flat(0),
            [(_, line)] => LineResolver::Flat(*line),
            _ => LineResolver::Mapped(Rc::new(LineResolverData {
                points: starts.iter().map(|&(off, line)| (off, off, line)).collect(),
                // Empty: the points carry physical lines.
                join_map: Rc::from([]),
                joined_starts: Rc::from([]),
            })),
        }
    }

    /// Append the expansion of an accumulated multi-line invocation that
    /// stood for `lines` physical lines, ending in exactly `lines` newlines:
    /// the line breaks that survive expansion (those outside macro
    /// arguments) count, and blank lines make up the rest, so the next line
    /// keeps its physical line number.
    fn push_accumulated(output: &mut String, expanded: &str, lines: usize) {
        output.push_str(expanded);
        let kept = expanded.bytes().filter(|&b| b == b'\n').count();
        output.extend(std::iter::repeat_n('\n', lines.saturating_sub(kept).max(1)));
    }

    /// Check if a line ends with a token that can consume a following source
    /// operand: a defined function-like macro or an active compiler-owned
    /// query operator.  This is used to detect cases where the operand's '('
    /// (or malformed-recovery token) might be on a later physical line.
    ///
    /// Only the last physical line's trailing code is inspected; a `//`
    /// comment on an earlier accumulated line must not hide a later token.
    /// The candidate is validated outside literals/comments before any full
    /// prefix scan, so ordinary lines keep the cheap backward identifier walk.
    fn ends_with_funclike_macro(&self, line: &str) -> bool {
        let trimmed = line.trim_end();
        let last_line = trimmed.rsplit('\n').next().unwrap_or(trimmed);
        let bytes = last_line.as_bytes();
        if bytes.is_empty() || !is_ident_cont(bytes[bytes.len() - 1] as char) {
            return false;
        }
        // Lines ending in a punctuator/quote cannot end in a macro token.  For
        // identifier-shaped tails, a fast `//` probe decides whether comment
        // stripping is needed before the backward identifier walk.
        let code = if last_line.contains("//") {
            strip_line_comment(last_line)
        } else {
            std::borrow::Cow::Borrowed(last_line)
        };
        let trimmed = code.trim_end();
        let bytes = trimmed.as_bytes();
        if bytes.is_empty() || !is_ident_cont(bytes[bytes.len() - 1] as char) {
            return false;
        }
        let end = bytes.len();
        let mut start = end - 1;
        while start > 0 && is_ident_cont(bytes[start - 1] as char) {
            start -= 1;
        }
        if !is_ident_start(bytes[start] as char) {
            return false;
        }
        let ident = &trimmed[start..end];
        let candidate = self
            .macros
            .get(ident)
            .is_some_and(|mac| mac.is_function_like)
            || self.macros.query_operator_active(ident);
        candidate && Self::ident_is_code_token(trimmed, start)
    }

    /// Whether `pos` is outside a literal/comment in `line`.  Called only for
    /// a trailing macro/query candidate, not for every source line.
    fn ident_is_code_token(line: &str, pos: usize) -> bool {
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < pos {
            match bytes[i] {
                // A C23 digit separator is part of the pp-number, not the
                // opening quote of a character literal.  Skip the whole
                // number once; probing each separator backwards would make
                // a long separated number quadratic.
                b if b.is_ascii_digit()
                    || (b == b'.' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)) =>
                {
                    let end = ppnumber_end(bytes, i);
                    if end > pos {
                        return false;
                    }
                    i = end;
                }
                quote @ (b'"' | b'\'') => {
                    let end = skip_literal_bytes(bytes, i, quote);
                    if end > pos {
                        return false;
                    }
                    i = end;
                }
                b'/' if bytes.get(i + 1) == Some(&b'*') => {
                    let mut j = i + 2;
                    while j + 1 < bytes.len() && !(bytes[j] == b'*' && bytes[j + 1] == b'/') {
                        j += 1;
                    }
                    let end = if j + 1 < bytes.len() {
                        j + 2
                    } else {
                        bytes.len()
                    };
                    if end > pos {
                        return false;
                    }
                    i = end;
                }
                b'/' if bytes.get(i + 1) == Some(&b'/') => return false,
                _ => i += 1,
            }
        }
        true
    }

    /// Enable assembly preprocessing mode. In this mode, '$' is not treated
    /// as an identifier character during macro expansion, so that AT&T assembly
    /// immediates like `$MACRO_NAME` correctly expand the macro.
    pub fn set_asm_mode(&mut self, asm_mode: bool) {
        self.macros.asm_mode = asm_mode;
    }

    /// Select C23 preprocessing: `true` and `false` are keywords there, and
    /// in an `#if` they evaluate to 1 and 0 (C23 6.10.2p6). Before C23 they
    /// are ordinary identifiers, which evaluate to 0 unless `<stdbool.h>`
    /// defined them as macros (measured on GCC 16.2 and Clang 23.1.3).
    pub fn set_c23(&mut self, c23: bool) {
        super::utils::set_c23_dialect(c23);
    }

    pub fn set_language_revision(&mut self, revision: u32) {
        super::utils::set_language_revision(revision);
    }

    /// Select GNU extensions for preprocessing: `#elifdef`/`#elifndef` are
    /// directives in a GNU dialect and in C23, and an error before C23, which is
    /// what GCC 16.2 does in `-std=c17`.
    pub fn set_gnu_extensions(&mut self, gnu: bool) {
        super::utils::set_gnu_dialect(gnu);
    }

    /// Select the mode used by `__has_feature` / `__has_extension`.
    ///
    /// This is independent of the user-overridable `__STDC_VERSION__` macro:
    /// the query answers for the dialect the driver selected, not for a macro
    /// the translation unit happened to redefine.
    pub fn set_feature_query_mode(
        &mut self,
        c11: bool,
        c23: bool,
        pedantic_errors: bool,
        ubsan: bool,
    ) {
        self.feature_mode = super::feature_queries::FeatureMode {
            c11,
            c23,
            pedantic_errors,
            ubsan,
        };
    }

    /// Set the filename for __FILE__ and __BASE_FILE__ macros and set as the base include directory.
    pub fn set_filename(&mut self, filename: &str) {
        self.filename = filename.to_string();
        self.macros.set_file(format!("\"{}\"", filename));
        // __BASE_FILE__ always expands to the main input file name,
        // unlike __FILE__ which changes during #include processing.
        let mapped = self.macros.mapped_file(filename);
        self.macros
            .set_builtin_body("__BASE_FILE__", &format!("\"{}\"", mapped));
        // Push the file path onto the include stack for relative includes.
        // Use make_absolute (not canonicalize) to preserve symlinks, matching GCC
        // behavior: #include "..." searches relative to the directory where the
        // including file was found (through symlinks), not the symlink target.
        let path = PathBuf::from(filename);
        let abs = super::includes::make_absolute(&path);
        self.macros.push_file_scope(&abs);
        self.include_stack.push(abs);
        self.include_origins.push(None);
    }

    pub(crate) fn set_macro_prefix_map(&mut self, map: crate::common::path_map::PathPrefixMap) {
        self.macros.set_file_prefix_map(map);
    }

    /// Get preprocessing errors.
    pub fn errors(&self) -> &[PreprocessorDiagnostic] {
        &self.errors
    }

    pub fn set_warning_config(&mut self, config: crate::common::error::WarningConfig) {
        self.diagnostic_pragmas = crate::common::diagnostic_pragma::DiagnosticPragmas::new(config);
    }

    pub fn warning_config_at(&self, index: usize) -> &crate::common::error::WarningConfig {
        &self.warning_configs[index]
    }

    pub(super) fn push_warning(&mut self, warning: PreprocessorDiagnostic) {
        let config = self.diagnostic_pragmas.current.clone();
        self.push_warning_with_config(warning, config);
    }

    /// `-Wendif-labels` (on by default) diagnoses extra tokens after `#else`
    /// and `#endif`, including in skipped conditional groups.  The column is
    /// the first extra token in the original source line.
    fn report_extra_directive_tokens(
        &mut self,
        keyword: &str,
        rest: &str,
        line: &str,
        line_num: usize,
        col: usize,
    ) {
        let extra = rest.trim();
        if extra.is_empty()
            || !self
                .diagnostic_pragmas
                .current
                .is_enabled(crate::common::error::WarningKind::EndifLabels)
            || (self.current_file_is_system_header()
                && !self.diagnostic_pragmas.current.system_headers_enabled())
        {
            return;
        }
        let hash_len = hash_token_len(line.as_bytes());
        let after_intro = line.get(hash_len..).unwrap_or("");
        let kw_offset = hash_len
            + after_intro
                .len()
                .saturating_sub(after_intro.trim_start().len());
        let kw_end = kw_offset + keyword.len();
        let rel = line
            .get(kw_end..)
            .and_then(|tail| tail.find(extra))
            .unwrap_or(0);
        let leading = col.saturating_sub(1 + hash_len);
        let extra_col = leading + kw_end + rel + 1;
        self.push_warning(PreprocessorDiagnostic {
            kind: Some(crate::common::error::WarningKind::EndifLabels),
            file: self.current_file(),
            line: line_num.max(1),
            col: extra_col,
            message: format!("extra tokens at end of '#{keyword}' directive"),
        });
    }

    fn push_warning_with_config(
        &mut self,
        warning: PreprocessorDiagnostic,
        config: crate::common::error::WarningConfig,
    ) {
        self.warning_configs.push(config);
        self.diagnostic_order
            .push(PreprocessorDiagnosticIndex::Warning(self.warnings.len()));
        self.warnings.push(warning);
    }

    fn mark_used_macros(&mut self) {
        let used = self.macros.take_used_macros();
        for name in used {
            if let Some(&index) = self.active_unused_macros.get(&name)
                && let Some(def) = self.unused_macro_defs.get_mut(index)
            {
                def.used = true;
            }
        }
    }

    fn finalize_unused_macro(&mut self, name: &str) {
        let Some(index) = self.active_unused_macros.remove(name) else {
            return;
        };
        let Some(def) = self.unused_macro_defs.get_mut(index) else {
            return;
        };
        def.active = false;
        if def.used
            || !def
                .config
                .is_enabled(crate::common::error::WarningKind::UnusedMacros)
        {
            return;
        }
        let warning = PreprocessorDiagnostic {
            kind: Some(crate::common::error::WarningKind::UnusedMacros),
            file: def.file.clone(),
            line: def.line,
            col: def.col,
            message: format!("macro '{}' is not used", def.name),
        };
        let config = def.config.clone();
        self.push_warning_with_config(warning, config);
    }

    fn finalize_all_unused_macros(&mut self) {
        let names: Vec<String> = self
            .unused_macro_defs
            .iter()
            .filter(|def| def.active)
            .map(|def| def.name.clone())
            .collect();
        for name in names {
            self.finalize_unused_macro(&name);
        }
    }

    pub(super) fn push_pragma_diagnostic(&mut self, diagnostic: PragmaDiagnostic) {
        self.diagnostic_order
            .push(PreprocessorDiagnosticIndex::Pragma(
                self.pragma_diagnostics.len(),
            ));
        self.pragma_diagnostics.push(diagnostic);
    }

    pub fn diagnostic_order(&self) -> &[PreprocessorDiagnosticIndex] {
        &self.diagnostic_order
    }

    /// Get preprocessing warnings.
    pub fn warnings(&self) -> &[PreprocessorDiagnostic] {
        &self.warnings
    }

    /// Diagnostics of the message pragmas, in source order.
    pub fn pragma_diagnostics(&self) -> &[PragmaDiagnostic] {
        &self.pragma_diagnostics
    }

    /// Get the current source file name for diagnostic purposes.
    /// Returns the top of the include stack (the file currently being preprocessed),
    /// falling back to `self.filename` for the main translation unit.
    pub(super) fn current_file(&self) -> String {
        self.include_stack
            .last()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| self.filename.clone())
    }

    /// Whether the current diagnostic location is inside a system header.
    /// Besides the path-shape fallback for GCC/LLVM/system trees, honour the
    /// actual include search class: the bundled `include/` directory and
    /// explicit `-isystem` directories are system headers even when they do
    /// not live under `/usr/include` or `/usr/lib/gcc`.
    fn current_file_is_system_header(&self) -> bool {
        let file = self.current_file();
        crate::common::error::is_system_header_path(&file)
            || self.is_system_directory(std::path::Path::new(&file))
    }

    /// Take macro expansion metadata collected during preprocessing.
    /// This metadata maps preprocessed output line numbers to the macros
    /// that were expanded on each line, for use in diagnostic rendering.
    /// Take the collected make-dependency file list (first-open order,
    /// deduped, each with its system-directory verdict), leaving the
    /// preprocessor with an empty list.
    pub fn take_dep_files(&mut self) -> Vec<(PathBuf, bool)> {
        std::mem::take(&mut self.dep_files)
    }

    pub fn take_macro_expansion_info(&mut self) -> Vec<crate::common::source::MacroExpansionInfo> {
        std::mem::take(&mut self.macro_expansion_info)
    }

    /// Dump all macro definitions in GCC `-dM` format.
    ///
    /// Returns a string with one `#define` per line for every currently-defined
    /// macro, sorted alphabetically. Function-like macros include their parameter
    /// lists. This output is used by build systems like Meson to detect compiler
    /// features via preprocessor defines (e.g., `__GNUC__`, `__GNUC_MINOR__`).
    ///
    /// The compiler's own builtin definitions are omitted, exactly as
    /// `gcc-16 -dM -E` and `clang-23 -dM -E` omit them: `__FILE__`, `__LINE__`,
    /// `__DATE__`, `__TIME__`, `__TIMESTAMP__`, `__INCLUDE_LEVEL__`,
    /// `__BASE_FILE__` and `__COUNTER__` are preprocessor state in both
    /// references, so listing them made a `-dM` diff report seven lines that
    /// exist only here. A definition the *source* supplied is still listed --
    /// both oracles print `-D__DATE__="x"` -- which is why the filter asks
    /// whether the entry is the compiler's rather than whether its name is on a
    /// list.
    pub fn dump_defines(&self) -> String {
        let mut defs: Vec<String> = self
            .macros
            .iter()
            .filter(|def| !self.macros.builtin_is_compiler_owned(&def.name))
            .map(|def| {
                if def.is_function_like {
                    let params = def.params.join(",");
                    if def.body.is_empty() {
                        format!("#define {}({})", def.name, params)
                    } else {
                        format!("#define {}({}) {}", def.name, params, def.body)
                    }
                } else if def.body.is_empty() {
                    format!("#define {}", def.name)
                } else {
                    format!("#define {} {}", def.name, def.body)
                }
            })
            .collect();
        defs.sort();
        defs.join("\n")
    }

    /// Define a macro from a command-line -D flag.
    /// Takes a name and value (e.g., name="FOO", value="1").
    ///
    /// `-D name(args)=body` is a function-like definition: GCC processes the
    /// `-D` text "as if it appeared in a `#define` directive", so
    /// `-D'P(x)=L_##x'` defines the two-token-pasting macro `P`, not an
    /// object-like macro literally named `P(x)` (which could never be
    /// invoked and left every `P(...)` in the source unexpanded).
    ///
    /// A malformed definition (`-D'F(a;b)=1'`, `-D1X`) is an error against
    /// `<command-line>`, as in GCC, and defines nothing.
    pub fn define_macro(&mut self, name: &str, value: &str) {
        let spec = format!("{name} {value}");
        match try_parse_define(&spec) {
            Ok(def) if name.contains('(') => {
                self.macros.define(def);
                return;
            }
            // Object-like names keep the exact `value` text below.
            Ok(_) => {}
            // Names lccc has never defined (UCN / UTF-8 spellings) keep the
            // historical behaviour: an object-like macro under that name.
            Err(DefineError::UnsupportedName) if !name.contains('(') => {}
            Err(error) => {
                self.errors.push(PreprocessorDiagnostic {
                    kind: None,
                    file: "<command-line>".to_string(),
                    line: 1,
                    col: 1,
                    message: error.message(),
                });
                return;
            }
        }
        self.macros.define(MacroDef {
            paste_origins: Default::default(),
            name: name.to_string(),
            is_function_like: false,
            params: Vec::new(),
            is_variadic: false,
            has_named_variadic: false,
            body: value.to_string(),
        });
    }

    /// Undefine a macro by name.
    pub fn undefine_macro(&mut self, name: &str) {
        self.macros.undefine(name);
    }

    /// Invalidate cached lookups whenever the configured search paths change.
    pub(super) fn invalidate_include_search(&mut self) {
        self.include_search_chain.take();
        self.include_resolve_cache.clear();
    }

    /// Drop only implicit compiler/system directories; explicit paths remain.
    pub fn clear_default_include_paths(&mut self) {
        self.system_include_paths.clear();
        self.invalidate_include_search();
    }

    /// Add an include search path for #include directives (-I flag).
    /// Adds regardless of whether the directory currently exists.
    pub fn add_include_path(&mut self, path: &str) {
        self.include_paths.push(PathBuf::from(path));
        self.invalidate_include_search();
    }

    /// Add a quote-only include search path (-iquote flag).
    /// These paths are searched only for `#include "file"`, not `#include <file>`.
    /// Searched after current directory, before -I paths.
    pub fn add_quote_include_path(&mut self, path: &str) {
        self.quote_include_paths.push(PathBuf::from(path));
        self.invalidate_include_search();
    }

    /// Add a system include path (-isystem flag).
    /// These paths are searched after -I paths, before default system paths.
    pub fn add_system_include_path(&mut self, path: &str) {
        self.isystem_include_paths.push(PathBuf::from(path));
        self.invalidate_include_search();
    }

    /// Add an after include path (-idirafter flag).
    /// These paths are searched last, after all other include paths.
    pub fn add_after_include_path(&mut self, path: &str) {
        self.after_include_paths.push(PathBuf::from(path));
        self.invalidate_include_search();
    }

    /// Process a force-included file (-include flag). This preprocesses the file content
    /// as if it were #include'd at the very beginning of the main source file.
    /// All #define directives in the file take effect, and the preprocessed output
    /// is discarded (macros/typedefs persist in the preprocessor state).
    pub fn preprocess_force_include(&mut self, content: &str, resolved_path: &str) {
        self.preprocess_force_include_with_origin(content, resolved_path, None);
    }

    pub(crate) fn preprocess_force_include_with_origin(
        &mut self,
        content: &str,
        resolved_path: &str,
        origin: Option<usize>,
    ) {
        let resolved = PathBuf::from(resolved_path);

        // GCC lists -include files in make dependencies even when a guard
        // or #pragma once skips reprocessing (the file WAS opened), as a
        // user-directory dependency.
        self.record_dep_file(resolved.clone(), false);

        // Check for #pragma once (path and device/inode identity).
        if self.is_pragma_once_file(&resolved) {
            return;
        }

        // Check for include guard
        if let Some(guard) = self.include_guard_macros.get(&resolved) {
            if self.macros.is_defined(guard) {
                return;
            }
        }

        // Push onto include stack
        self.include_stack.push(resolved.clone());
        self.include_origins.push(origin);

        // Save and set __FILE__ (uses set_file to avoid full MacroDef allocation)
        let old_source_filename = self.macros.source_filename.clone();
        let old_file = self.macros.get_file_body().map(|s| s.to_string());
        self.macros.set_file(format!("\"{}\"", resolved.display()));
        self.macros.push_file_scope(&resolved);

        // Preprocess the included content (macros persist; any pragma synthetic tokens
        // like __ccc_visibility_push_hidden are collected and prepended to main output)
        let output = self.preprocess_included(content);
        // Collect any non-whitespace output (e.g., pragma synthetic tokens) for prepending
        // to the main source's preprocessed output. This ensures that pragmas like
        // #pragma GCC visibility push(hidden) in force-included files take effect.
        let trimmed = output.trim();
        if !trimmed.is_empty() {
            self.force_include_output.push_str(trimmed);
            self.force_include_output.push('\n');
        }

        // Pop include stack and its matching search provenance first: both
        // restored builtins are derived from the stack, so the parent's values
        // can only be computed once the child is gone.
        self.include_stack.pop();
        self.include_origins.pop();
        self.macros.pop_file_scope();

        if let Some(old) = old_file {
            self.macros.set_file(old);
        }
        self.macros.source_filename = old_source_filename;
    }

    /// Process a preprocessor directive line.
    /// Returns Some(content) if an #include was processed and should be inserted.
    /// `line_num` is the 1-based source line number, `col` is the 1-based column
    /// of the `#` character (used for diagnostic source locations).
    /// Execute `_Pragma("...")` operators queued by the last macro expansion
    /// (C99 §6.10.9: `_Pragma("foo")` behaves like `#pragma foo` at that
    /// point). Called after every expansion pass so pragma effects
    /// (push_macro/pop_macro, weak, visibility, ...) apply in source order.
    pub(super) fn drain_expansion_effects(&mut self) {
        for effect in self.macros.take_pending_effects() {
            match effect {
                super::macro_defs::ExpansionEffect::Pragma(content, line) => {
                    if !content.trim().is_empty() {
                        self.handle_pragma(content.trim(), line, 0);
                    }
                }
                super::macro_defs::ExpansionEffect::Error {
                    file,
                    line,
                    col,
                    message,
                } => {
                    self.errors.push(PreprocessorDiagnostic {
                        kind: Some(crate::common::error::WarningKind::Cpp),
                        file,
                        line,
                        col,
                        message,
                    });
                }
                super::macro_defs::ExpansionEffect::DateTime { name, file, line } => {
                    self.push_warning(PreprocessorDiagnostic {
                        kind: Some(crate::common::error::WarningKind::DateTime),
                        file,
                        line,
                        col: 1,
                        message: format!("macro '{name}' might prevent reproducible builds"),
                    });
                }
            }
        }
    }

    fn process_directive(&mut self, line: &str, line_num: usize, col: usize) -> Option<String> {
        // Strip the complete # / %: introducer and surrounding whitespace.
        let after_hash = line[hash_token_len(line.as_bytes())..].trim();

        // Strip trailing comments (// style)
        let after_hash = strip_line_comment(after_hash);

        // Get directive keyword
        let (keyword, rest) = split_first_word(&after_hash);

        // Handle #include<file> and #include"file" (no space between include and path)
        // This handles the common C pattern: #include<stdio.h>
        let (keyword, rest) = if keyword.starts_with("include<") || keyword.starts_with("include\"")
        {
            ("include", &after_hash["include".len()..])
        } else if keyword.starts_with("include_next<") || keyword.starts_with("include_next\"") {
            ("include_next", &after_hash["include_next".len()..])
        } else {
            (keyword, rest)
        };

        // Some directives are processed even in inactive conditional blocks
        match keyword {
            "ifdef" | "ifndef" | "if" => {
                if !self.conditionals.is_active() {
                    // In an inactive block, just push a nested inactive conditional
                    self.conditionals.push_if(false);
                    return None;
                }
            }
            "elif" => {
                self.handle_elif(rest, line_num);
                return None;
            }
            // C23 6.10.2.  In a strict pre-C23 dialect GCC has no such
            // directive, and what it does with the spelling is exactly the
            // treatment of any *unknown* directive: in a group it is compiling
            // it reports "invalid preprocessing directive #elifdef", and in a
            // group it is skipping it says nothing and does not re-open the
            // conditional.  Both halves matter -- a compiler that took the
            // `#elifdef` branch in `-std=c17` would compile a different branch
            // than GCC does for the same source, and one that errored while
            // skipping would reject a translation unit GCC accepts.  So the
            // spelling is a real directive in `gnu*` and in C23, and an unknown
            // directive before C23.
            "elifdef" | "elifndef" => {
                if crate::common::dialect::Dialect::new(
                    super::utils::c23_dialect(),
                    super::utils::gnu_dialect(),
                )
                .pp_elifdef()
                {
                    self.handle_elifdef(rest, keyword == "elifndef");
                    return None;
                }
                if self.conditionals.is_active() {
                    self.errors.push(PreprocessorDiagnostic {
                        kind: Some(crate::common::error::WarningKind::Cpp),
                        file: self.current_file(),
                        line: line_num.max(1),
                        col: 1,
                        message: format!("invalid preprocessing directive #{keyword}"),
                    });
                }
                return None;
            }
            "else" => {
                if self.conditionals.parent_active() {
                    self.report_extra_directive_tokens("else", rest, line, line_num, col);
                }
                self.conditionals.handle_else();
                return None;
            }
            "endif" => {
                if self.conditionals.parent_active() {
                    self.report_extra_directive_tokens("endif", rest, line, line_num, col);
                }
                self.conditionals.handle_endif();
                return None;
            }
            _ => {
                // Other directives only processed in active blocks
                if !self.conditionals.is_active() {
                    return None;
                }
            }
        }

        // Process directive in active block
        match keyword {
            "include" => {
                return self.handle_include(rest, line_num, col);
            }
            "include_next" => {
                // GCC extension: include_next searches from the next path after the
                // current file's directory in the include search list
                return self.handle_include_next(rest, line_num, col);
            }
            "embed" => {
                // C23 #embed: the directive line is replaced by the byte-list
                // token sequence.  The caller treats Some(_) as injected
                // content and appends the return line marker, so end the
                // expansion with a newline to keep the marker on its own line.
                return self.expand_embed(rest, line_num, col).map(|mut t| {
                    t.push('\n');
                    t
                });
            }
            "define" => self.handle_define(
                rest,
                line_num,
                col,
                col - 1 - hash_token_len(line.as_bytes()) + line.len() - rest.len(),
            ),
            "undef" => self.handle_undef(rest, line_num),
            "assert" => self.handle_assert(rest, line_num),
            "unassert" => self.handle_unassert(rest, line_num),
            "ifdef" => self.handle_ifdef(rest, false),
            "ifndef" => self.handle_ifdef(rest, true),
            "if" => self.handle_if(rest, line_num),
            "pragma" => {
                return self.handle_pragma(rest, line_num, col);
            }
            "error" => {
                // C11 6.10.5p1 / C23 6.10.6p1: preprocessing tokens in #error
                // are not subject to macro expansion.
                self.errors.push(PreprocessorDiagnostic {
                    kind: Some(crate::common::error::WarningKind::Cpp),
                    file: self.current_file(),
                    line: line_num,
                    col,
                    message: format!("#error {}", rest),
                });
            }
            "warning" => {
                // GCC extension, collect warning for structured diagnostic output
                self.push_warning(PreprocessorDiagnostic {
                    kind: Some(crate::common::error::WarningKind::Cpp),
                    file: self.current_file(),
                    line: line_num,
                    col,
                    message: format!("#warning {}", rest),
                });
            }
            "line" => {
                self.handle_line_directive(rest, line_num);
            }
            "" => {
                // Empty # directive (null directive), valid in C
            }
            _ => {
                // Handle GNU linemarker: # <digit-sequence> ["filename" [flags]]
                // This is equivalent to #line <digit-sequence> ["filename"]
                if keyword.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                    let line_rest = format!("{} {}", keyword, rest);
                    self.handle_line_directive(&line_rest, line_num);
                } else if self.macros.asm_mode {
                    // In assembler-with-cpp these are assembler hash comments,
                    // not invalid C directives. GCC still expands their tokens
                    // (including a macro-named first word), then preserves the
                    // line for the assembler. Real #warning/#error above retain
                    // their diagnostics and -Werror behavior.
                    let expanded = self.macros.expand_line(line);
                    return Some(format!("{expanded}\n"));
                } else {
                    // Unknown directives are valid preprocessing diagnostics, not
                    // hard errors.  Warn so typos like `#defin` and `#inclde`
                    // are visible while preserving compatibility with projects
                    // that intentionally use vendor-specific directives.
                    self.push_warning(PreprocessorDiagnostic {
                        kind: Some(crate::common::error::WarningKind::Cpp),
                        file: self.current_file(),
                        line: line_num,
                        col,
                        message: format!("unknown preprocessing directive #{}", keyword),
                    });
                }
            }
        }

        None
    }

    /// C23 6.10.15 makes `#embed` the one directive that may appear MID
    /// line (`unsigned char d[] = {#embed "logo.bin"};`) — the standard
    /// form, not an extension. When the line holds such an occurrence,
    /// replace it (directive text runs to end of line) and hand the
    /// spliced line to the ordinary macro-expansion path. Returns None
    /// when the line has no inline `#embed`.
    fn splice_inline_embed(&mut self, line: &str, source_line_num: usize) -> Option<String> {
        // Fast path: no candidate text at all.
        if !line.contains("embed") {
            return None;
        }
        // SINGLE scan: the first match is reused, not discarded and
        // re-found on a cloned line as before.
        let (first_hash, first_kw_end) = Self::find_inline_embed(line)?;
        // A line may carry SEVERAL inline embeds
        // (`{#embed "a"}, {#embed "b"}`); splice them left to right.
        let mut out = String::with_capacity(line.len());
        out.push_str(&line[..first_hash]);
        // `rest` owns the scannable tail from the FIRST `#` onward (the
        // splice loop needs an owned buffer because expand_embed_inline
        // hands back the unconsumed suffix by value); `base` is its offset
        // in the original line so diagnostic columns stay exact across
        // splice boundaries.
        let mut rest = line[first_hash..].to_string();
        let mut base = first_hash;
        // First occurrence already located at (0, first_kw_end - first_hash)
        // within `rest`; subsequent occurrences found in the remainder.
        let mut next = Some((0usize, first_kw_end - first_hash));
        while let Some((hash_pos, kw_end)) = next {
            out.push_str(&rest[..hash_pos]);
            // Detach the spec text: expand_embed_inline needs &mut self.
            let spec_text = rest[kw_end..].to_string();
            match self.expand_embed_inline(&spec_text, source_line_num + 1, base + hash_pos + 1) {
                Some((t, remainder)) => {
                    out.push_str(&t);
                    // Continue scanning ONLY the unconsumed source tail.
                    // The expansion is data: never re-scan it (a prefix or
                    // suffix containing `#embed` must not recurse).
                    // `remainder` is a suffix of the spec text, so the new
                    // buffer offset follows from the length difference.
                    base += rest.len() - remainder.len();
                    rest = remainder;
                    next = Self::find_inline_embed(&rest);
                }
                None => {
                    // Spec error diagnosed: the directive swallows the rest
                    // of the line, so drop the tail like a whole-line
                    // directive would.
                    return Some(out);
                }
            }
        }
        out.push_str(&rest);
        Some(out)
    }

    /// Locate an inline `#embed` occurrence: returns (hash_pos, kw_end)
    /// with kw_end one past the `embed` keyword. String/char literals are
    /// skipped (a `#embed` inside a literal is ordinary text); `#embedded`
    /// and friends do not match (keyword boundary check).
    fn find_inline_embed(text: &str) -> Option<(usize, usize)> {
        let bytes = text.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let c = bytes[i];
            if c == b'"' || (c == b'\'' && !is_digit_separator(bytes, i)) {
                let quote = c;
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 1;
                    }
                    i += 1;
                }
                i += 1;
                continue;
            }
            let less_len = less_punctuator_len(&bytes[i..]);
            if less_len != 0 {
                i += less_len;
                continue;
            }
            let paste_len = paste_token_len(&bytes[i..]);
            if paste_len != 0 {
                i += paste_len;
                continue;
            }
            let hash_len = hash_token_len(&bytes[i..]);
            if hash_len != 0 {
                let mut j = i + hash_len;
                while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                    j += 1;
                }
                if j + 5 <= bytes.len()
                    && &bytes[j..j + 5] == b"embed"
                    && (j + 5 == bytes.len()
                        || !(bytes[j + 5].is_ascii_alphanumeric() || bytes[j + 5] == b'_'))
                {
                    return Some((i, j + 5));
                }
            }
            i += 1;
        }
        None
    }

    fn handle_define(&mut self, rest: &str, line_num: usize, col: usize, rest_offset: usize) {
        let parsed = match try_parse_define(rest) {
            Ok(def) => Some(def),
            // Names lccc has never defined (UCN / UTF-8 spellings) keep the
            // historical silent skip.
            Err(DefineError::UnsupportedName) => None,
            Err(error) => {
                self.errors.push(PreprocessorDiagnostic {
                    kind: None,
                    file: self.current_file(),
                    line: line_num,
                    col,
                    message: error.message(),
                });
                None
            }
        };
        if let Some(mut def) = parsed {
            let name_col = rest_offset + 1;
            // GCC diagnoses an unused earlier definition before the
            // redefinition warning, even though both are discovered here.
            self.finalize_unused_macro(&def.name);
            // A genuine replacement of an existing macro is diagnosed;
            // repeating an identical definition is silent, and query operators
            // keep their existing special handling below.
            let is_query = super::macro_defs::is_gcc_query_operator(&def.name);
            if !is_query {
                let differs = match self.macros.get(&def.name) {
                    Some(previous) => !previous.same_definition(&def),
                    None => self.macros.is_defined(&def.name),
                };
                if differs
                    && !(self.current_file_is_system_header()
                        && !self.diagnostic_pragmas.current.system_headers_enabled())
                {
                    self.push_warning(PreprocessorDiagnostic {
                        kind: None,
                        file: self.current_file(),
                        line: line_num,
                        col: name_col,
                        message: format!("'{}' redefined", def.name),
                    });
                }
            }
            let body_offset = rest_offset + rest.trim_end().len() - def.body.len();
            def.paste_origins = self.macros.source_prefix_origins(&def.body, body_offset);
            self.validate_macro_stringize(&def, line_num, col);
            if super::macro_defs::is_gcc_query_operator(&def.name) {
                // GCC 16.2 warns on EVERY #define of these operator names.
                // Taking over the live builtin (or redefining a user macro of
                // that name) is "'x' redefined" and a pedantic error; defining
                // after #undef is the weaker "'x' defined" warning. -w still
                // inhibits both (measured on gcc-16.2).
                let after_undef = self.macros.builtin_suppressed(&def.name)
                    && self.macros.get(&def.name).is_none();
                let message = if after_undef {
                    format!("'{}' defined", def.name)
                } else {
                    format!("'{}' redefined", def.name)
                };
                let pedantic_error = !after_undef
                    && self.feature_mode.pedantic_errors
                    && !self.diagnostic_pragmas.current.inhibits_all();
                if pedantic_error {
                    self.errors.push(PreprocessorDiagnostic {
                        kind: None,
                        file: self.current_file(),
                        line: line_num,
                        col,
                        message,
                    });
                } else {
                    self.push_warning(PreprocessorDiagnostic {
                        kind: None,
                        file: self.current_file(),
                        line: line_num,
                        col,
                        message,
                    });
                }
            }
            let tracked_name = def.name.clone();
            self.macros.define(def);
            // Only record definitions made in the main file while
            // -Wunused-macros is active.  GCC never diagnoses a macro defined
            // under `diagnostic ignored`, before the option was enabled, or in
            // an included/force-included header, and this keeps the common
            // path allocation-free.
            if self.include_depth == 0
                && self
                    .diagnostic_pragmas
                    .current
                    .is_enabled(crate::common::error::WarningKind::UnusedMacros)
            {
                let config = self.diagnostic_pragmas.current.clone();
                let index = self.unused_macro_defs.len();
                self.unused_macro_defs.push(UnusedMacroDef {
                    name: tracked_name.clone(),
                    file: self.current_file(),
                    line: line_num,
                    col: name_col,
                    config,
                    used: false,
                    active: true,
                });
                self.active_unused_macros.insert(tracked_name, index);
            }
        }
    }

    /// C (and C++) constrain the `#` stringize operator: in a function-like
    /// macro it must be followed by one of the macro's parameters.  GCC
    /// diagnoses this at DEFINE time ("'#' is not followed by a macro
    /// parameter"), and the corpus pins exactly that — silently accepting it
    /// would let garbage bodies survive to expansion.
    fn validate_macro_stringize(&mut self, def: &MacroDef, line_num: usize, col: usize) {
        if !def.is_function_like {
            return;
        }
        let bytes = def.body.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
        while i < len {
            let c = bytes[i];
            // Skip string and char literals: a '#' inside a literal is
            // ordinary text, not the stringize operator (#define F(x) "#"
            // and #define G(x) '#' are both valid).
            if c == b'"' || (c == b'\'' && !is_digit_separator(bytes, i)) {
                let quote = c;
                i += 1;
                while i < len && bytes[i] != quote {
                    if bytes[i] == b'\\' && i + 1 < len {
                        i += 1;
                    }
                    i += 1;
                }
                i += 1;
                continue;
            }
            // Each alternate spelling is a single preprocessing token;
            // check the longer token first (maximal munch).
            let less_len = less_punctuator_len(&bytes[i..]);
            if less_len != 0 {
                i += less_len;
                continue;
            }
            let paste_len = paste_token_len(&bytes[i..]);
            if paste_len != 0 {
                i += paste_len;
                continue;
            }
            let hash_len = hash_token_len(&bytes[i..]);
            if hash_len == 0 {
                i += 1;
                continue;
            }
            let mut j = i + hash_len;
            while j < len && (bytes[j] == b' ' || bytes[j] == b'\t') {
                j += 1;
            }
            let start = j;
            while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            let operand = &def.body[start..j];
            let valid = !operand.is_empty()
                && (def.params.iter().any(|p| p == operand)
                    || (def.is_variadic && operand == "__VA_ARGS__"));
            if !valid {
                self.errors.push(PreprocessorDiagnostic {
                    kind: Some(crate::common::error::WarningKind::Cpp),
                    file: self.current_file(),
                    line: line_num,
                    col,
                    message: "'#' is not followed by a macro parameter".to_string(),
                });
                return; // one diagnostic per definition, like GCC
            }
            i = j;
        }
    }

    fn handle_undef(&mut self, rest: &str, line_num: usize) {
        let trimmed = rest.trim();
        let name = trimmed.split_whitespace().next().unwrap_or("");
        if name.is_empty() {
            return;
        }
        // GCC 16.2 warns on every #undef of these operator names, even a
        // repeated one. The warning is unclassified: -Wno-cpp and
        // -Wno-builtin-macro-redefined do NOT suppress it, while -w and plain
        // -Werror do.
        if super::macro_defs::is_gcc_query_operator(name) {
            self.push_warning(PreprocessorDiagnostic {
                kind: None,
                file: self.current_file(),
                line: line_num,
                col: 0,
                message: format!("undefining '{name}'"),
            });
        }
        self.finalize_unused_macro(name);
        self.macros.undefine(name);
        let after = trimmed[name.len()..].trim_start();
        if !after.is_empty() {
            self.push_warning(PreprocessorDiagnostic {
                kind: None,
                file: self.current_file(),
                line: line_num,
                col: 0,
                message: "extra tokens at end of '#undef' directive".to_string(),
            });
        }
    }

    /// Substitute GNU assertion tests in a conditional expression and emit
    /// their diagnostics (deprecation warnings and GCC-spelling syntax
    /// errors). Returns the expression with each test replaced by a marker
    /// token. Hot path: lines without '#' return immediately.
    fn resolve_assertions_in_expr(&mut self, expr: &str, line: usize) -> String {
        if !expr.as_bytes().contains(&b'#') {
            return expr.to_string();
        }
        let (resolved, incidents) = super::assertions::resolve_assertions(expr, &self.assertions);
        for incident in incidents {
            let diagnostic = PreprocessorDiagnostic {
                kind: Some(if incident.deprecated {
                    crate::common::error::WarningKind::Deprecated
                } else {
                    crate::common::error::WarningKind::Cpp
                }),
                file: self.current_file(),
                line,
                col: incident.col,
                message: incident.message,
            };
            if incident.is_error {
                self.errors.push(diagnostic);
            } else {
                self.push_warning(diagnostic);
            }
        }
        resolved
    }

    /// `#assert predicate(answer)` (GNU extension, GCC 16.2 semantics:
    /// deprecation warning, then the answer tokens up to the FIRST ')').
    fn handle_assert(&mut self, rest: &str, line_num: usize) {
        self.warn_deprecated_directive("#assert", line_num);
        let Some((predicate, after)) = Self::parse_assertion_predicate(rest) else {
            self.push_assertion_error("assertion without predicate", line_num);
            return;
        };
        let after_trim = after.trim_start();
        let Some(answer_on) = after_trim.strip_prefix('(') else {
            self.push_assertion_error("missing '(' after predicate", line_num);
            return;
        };
        let Some(close) = answer_on.find(')') else {
            self.push_assertion_error("missing ')' to complete answer", line_num);
            return;
        };
        let Some(answer) = super::assertions::canonicalize_answer(&answer_on[..close]) else {
            self.push_assertion_error("predicate's answer is empty", line_num);
            return;
        };
        if !answer_on[close + 1..].trim().is_empty() {
            self.push_warning(PreprocessorDiagnostic {
                kind: Some(crate::common::error::WarningKind::Cpp),
                file: self.current_file(),
                line: line_num,
                col: 1,
                message: "extra tokens at end of '#assert' directive".to_string(),
            });
        }
        self.assertions.assert_answer(&predicate, &answer);
    }

    /// `#unassert predicate` drops every answer, `#unassert predicate(answer)`
    /// drops one; unknown predicates/answers are silent (GCC 16.2).
    fn handle_unassert(&mut self, rest: &str, line_num: usize) {
        self.warn_deprecated_directive("#unassert", line_num);
        let Some((predicate, after)) = Self::parse_assertion_predicate(rest) else {
            self.push_assertion_error("assertion without predicate", line_num);
            return;
        };
        let after_trim = after.trim_start();
        let Some(answer_on) = after_trim.strip_prefix('(') else {
            if !after_trim.is_empty() {
                self.push_warning(PreprocessorDiagnostic {
                    kind: Some(crate::common::error::WarningKind::Cpp),
                    file: self.current_file(),
                    line: line_num,
                    col: 1,
                    message: "extra tokens at end of '#unassert' directive".to_string(),
                });
            }
            self.assertions.unassert_all(&predicate);
            return;
        };
        let Some(close) = answer_on.find(')') else {
            self.push_assertion_error("missing ')' to complete answer", line_num);
            return;
        };
        let Some(answer) = super::assertions::canonicalize_answer(&answer_on[..close]) else {
            self.push_assertion_error("predicate's answer is empty", line_num);
            return;
        };
        if !answer_on[close + 1..].trim().is_empty() {
            self.push_warning(PreprocessorDiagnostic {
                kind: Some(crate::common::error::WarningKind::Cpp),
                file: self.current_file(),
                line: line_num,
                col: 1,
                message: "extra tokens at end of '#unassert' directive".to_string(),
            });
        }
        self.assertions.unassert_answer(&predicate, &answer);
    }

    /// Split the leading predicate identifier off an `#assert`/`#unassert`
    /// operand. Returns `(predicate, remainder)`.
    fn parse_assertion_predicate(rest: &str) -> Option<(String, &str)> {
        let trimmed = rest.trim_start();
        let bytes = trimmed.as_bytes();
        if bytes
            .first()
            .copied()
            .is_none_or(|b| !super::utils::is_ident_start_byte(b))
        {
            return None;
        }
        let end = bytes
            .iter()
            .position(|&b| !super::utils::is_ident_cont_byte(b))
            .unwrap_or(bytes.len());
        Some((trimmed[..end].to_string(), &trimmed[end..]))
    }

    fn warn_deprecated_directive(&mut self, directive: &str, line_num: usize) {
        self.push_warning(PreprocessorDiagnostic {
            kind: Some(crate::common::error::WarningKind::Deprecated),
            file: self.current_file(),
            line: line_num,
            col: 2,
            message: format!("'{directive}' is a deprecated GCC extension"),
        });
    }

    fn push_assertion_error(&mut self, message: &str, line_num: usize) {
        self.errors.push(PreprocessorDiagnostic {
            kind: Some(crate::common::error::WarningKind::Cpp),
            file: self.current_file(),
            line: line_num,
            col: 1,
            message: message.to_string(),
        });
    }

    /// Apply one command-line `-A` option. `-A pred=answer` asserts,
    /// `-A -pred=answer` cancels exactly that answer (GCC 16.2). A spec
    /// without '=' is GCC's "missing '(' after predicate"; GCC prints the
    /// error against `<command-line>` and continues, so the caller treats
    /// the returned message as a non-fatal diagnostic.
    pub fn apply_cli_assertion(&mut self, spec: &str) -> Result<(), String> {
        let (negate, body) = match spec.strip_prefix('-') {
            Some(body) => (true, body),
            None => (false, spec),
        };
        let Some((predicate, answer)) = body.split_once('=') else {
            return Err("missing '(' after predicate".to_string());
        };
        let predicate = predicate.trim();
        if predicate.is_empty()
            || !predicate
                .bytes()
                .next()
                .is_some_and(super::utils::is_ident_start_byte)
            || !predicate.bytes().all(super::utils::is_ident_cont_byte)
        {
            return Err("assertion without predicate".to_string());
        }
        let Some(answer) = super::assertions::canonicalize_answer(answer) else {
            return Err("predicate's answer is empty".to_string());
        };
        if negate {
            self.assertions.unassert_answer(predicate, &answer);
        } else {
            self.assertions.assert_answer(predicate, &answer);
        }
        Ok(())
    }

    fn handle_ifdef(&mut self, rest: &str, negate: bool) {
        let name = rest.split_whitespace().next().unwrap_or("");
        self.macros.mark_used(name);
        let defined = self.macros.is_defined(name);
        let condition = if negate { !defined } else { defined };
        self.conditionals.push_if(condition);
    }

    fn evaluate_pp_condition(&mut self, expr: &str, line: usize) -> bool {
        let (value, undefined, error) = evaluate_condition(expr, &self.macros);
        if let Some(message) = error {
            self.errors.push(PreprocessorDiagnostic {
                kind: Some(crate::common::error::WarningKind::Cpp),
                file: self.current_file(),
                line,
                col: 1,
                message,
            });
        }
        for name in undefined {
            self.push_warning(PreprocessorDiagnostic {
                kind: Some(crate::common::error::WarningKind::Undef),
                file: self.current_file(),
                line,
                col: 1,
                message: format!("\"{name}\" is not defined, evaluates to 0"),
            });
        }
        value
    }

    fn handle_if(&mut self, expr: &str, diag_line: usize) {
        // GNU assertions (`#pred(answer)`) resolve BEFORE anything else:
        // their predicates and answers are never macro-expanded, while the
        // rest of the line still is (gcc.c-torture 950919-1.c:
        // `#if empty#cpu(m68k)` with an empty object macro).
        let resolved = self.resolve_assertions_in_expr(expr, diag_line);
        // Resolve `defined(X)` and `__has_*()` before macro expansion
        let resolved = self.resolve_defined_in_expr(&resolved, diag_line);
        // Expand macros in the resolved expression (reuse directive_expanding set)
        let expanded = self
            .macros
            .expand_line_reuse(&resolved, &mut self.directive_expanding);
        // Resolve again after macro expansion, in case macros expanded to
        // __has_attribute(), __has_builtin(), __has_include(), etc.
        let expanded = self.resolve_defined_in_expr(&expanded, diag_line);
        // ... or to an assertion test (GCC evaluates those too).
        let expanded = self.resolve_assertions_in_expr(&expanded, diag_line);
        // Replace any remaining identifiers with 0 (standard C behavior for #if)
        let condition = self.evaluate_pp_condition(&expanded, diag_line);
        self.conditionals.push_if(condition);
    }

    /// `#elifdef NAME` / `#elifndef NAME`: an `#elif` whose condition is
    /// whether NAME is a macro. The name is only consulted when no earlier
    /// group of the conditional was taken, like `#elif`'s expression.
    fn handle_elifdef(&mut self, rest: &str, negate: bool) {
        let name = rest.split_whitespace().next().unwrap_or("");
        self.macros.mark_used(name);
        let defined = self.macros.is_defined(name);
        self.conditionals.handle_elif(defined != negate);
    }

    fn handle_elif(&mut self, expr: &str, diag_line: usize) {
        if !self.conditionals.needs_elif_evaluation() {
            self.conditionals.handle_elif(false);
            return;
        }
        let resolved = self.resolve_assertions_in_expr(expr, diag_line);
        let resolved = self.resolve_defined_in_expr(&resolved, diag_line);
        let expanded = self
            .macros
            .expand_line_reuse(&resolved, &mut self.directive_expanding);
        // Resolve again after macro expansion (same reason as handle_if)
        let expanded = self.resolve_defined_in_expr(&expanded, diag_line);
        let expanded = self.resolve_assertions_in_expr(&expanded, diag_line);
        let condition = self.evaluate_pp_condition(&expanded, diag_line);
        self.conditionals.handle_elif(condition);
    }

    /// Diagnose a `SOURCE_DATE_EPOCH` the compiler could not accept, once, at the
    /// token that first asked for a value derived from it.
    ///
    /// The message and the severity are GCC 16.2's (Clang words it differently but
    /// also rejects the value), and so is the timing: a malformed value that no
    /// macro ever reads is not an error -- Clang fails the build at start-up even
    /// then, which would fail a build that GCC accepts. The macro that asked still
    /// expands, to the sampled value, exactly as GCC's does.
    fn report_invalid_source_date_epoch(&mut self, line: usize) {
        if !self.macros.take_invalid_source_date_epoch() {
            return;
        }
        self.errors.push(PreprocessorDiagnostic {
            kind: Some(crate::common::error::WarningKind::Cpp),
            file: self.current_file(),
            line: line.max(1),
            col: 1,
            message: "environment variable 'SOURCE_DATE_EPOCH' must expand to a \
                      non-negative integer less than or equal to 253402300799"
                .to_string(),
        });
    }

    fn handle_line_directive(&mut self, rest: &str, source_line_num: usize) {
        // #line digit-sequence ["filename"]
        // The argument undergoes macro expansion first
        let expanded = self
            .macros
            .expand_line_reuse(rest, &mut self.directive_expanding);
        let expanded = expanded.trim();

        // Parse the line number (first token)
        let mut parts = expanded.split_whitespace();
        if let Some(line_str) = parts.next() {
            if let Ok(target_line) = line_str.parse::<usize>() {
                // source_line_num is 1-based (the line where #line appears)
                // The line AFTER #line should be target_line, so we record:
                // (target_line, source_line_num_0based_of_directive)
                // source_line_num is already 1-based from process_directive caller
                self.line_override = Some((target_line, source_line_num));

                // If there's a filename argument, update __FILE__
                let mut flags = String::new();
                if let Some(filename_str) = parts.next() {
                    let filename = filename_str.trim_matches('"');
                    if !filename.is_empty() {
                        self.macros.set_file(format!("\"{}\"", filename));
                    }
                    // GNU linemarker flags (1 enter, 2 return, 3 system
                    // header, 4 extern "C") carry over to the marker.
                    for flag in parts.filter(|f| matches!(*f, "1" | "2" | "3" | "4")) {
                        flags.push(' ');
                        flags.push_str(flag);
                    }
                }
                self.line_marker_due = Some(flags);
            }
        }
    }
}

impl Default for Preprocessor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod pending_query_operand_tests {
    use super::Preprocessor;

    #[test]
    fn trailing_candidate_detection_ignores_trivia_but_not_literals() {
        let mut pp = Preprocessor::new();
        pp.define_macro("F(x)", "x");
        assert!(pp.ends_with_funclike_macro("F"));
        assert!(pp.ends_with_funclike_macro("int x=F // comment"));
        assert!(pp.ends_with_funclike_macro("F\n\n"));
        assert!(pp.ends_with_funclike_macro("__has_feature"));
        assert!(!pp.ends_with_funclike_macro("F // c\n(1);"));
        assert!(!pp.ends_with_funclike_macro("\"F"));
        assert!(!pp.ends_with_funclike_macro("/* F"));
        pp.preprocess("#undef __has_feature\n");
        assert!(!pp.ends_with_funclike_macro("__has_feature"));
    }

    #[test]
    fn c23_digit_separators_do_not_hide_a_trailing_query_candidate() {
        super::super::utils::with_c23(true, || {
            let mut pp = Preprocessor::new();
            pp.set_c23(true);
            assert!(pp.ends_with_funclike_macro("int x=1'000 + __has_feature"));
            assert!(pp.ends_with_funclike_macro("int x=0x1p+2'0 + __has_builtin"));
            assert!(!pp.ends_with_funclike_macro("int x=1'000__has_feature"));
            let out = pp.preprocess("int x=1'000 + __has_feature\n(tls);\n");
            assert!(pp.errors().is_empty(), "{:?}", pp.errors());
            assert!(!out.contains("__has_feature"), "{out}");
        });
    }

    #[test]
    fn query_operands_may_follow_newlines_blank_lines_and_comments() {
        let mut pp = Preprocessor::new();
        let out = pp.preprocess(
            "int a=__has_feature\n(tls);\n\
             int b=__has_feature\n\n(tls);\n\
             int c=__has_feature // c\n(tls);\n\
             #define Q() __has_builtin\n\
             int d=Q()\n(memcpy);\n",
        );
        assert!(pp.errors().is_empty(), "{:?}", pp.errors());
        assert!(!out.contains("__has_feature"), "{out}");
        assert!(!out.contains("__has_builtin"), "{out}");
    }

    #[test]
    fn clang_missing_paren_recovery_absorbs_the_next_lines_raw_token() {
        let mut pp = Preprocessor::new();
        let out = pp.preprocess("#define W \"-Wcpp\"\nint a=__has_warning\nW;\n");
        assert_eq!(pp.errors().len(), 1, "{:?}", pp.errors());
        assert_eq!(pp.errors()[0].message, "missing '(' after '__has_warning'");
        assert!(!out.contains("\"-Wcpp\""), "{out}");
    }
}

#[cfg(test)]
mod line_resolver_share_tests {
    use super::*;
    use std::time::Instant;

    /// One splice so `join_map` is `Some` (mid-token: a splice at white
    /// space on an ordinary line is kept as a line break, without a map);
    /// one multi-line comment so `comment_map` is `Some` (in a directive:
    /// on an ordinary line it is split, without a map); then `n` ordinary
    /// lines. The old per-line
    /// `Rc::from(join_map)` is Θ(n²) and hung sqlite3.c (~270k lines) in
    /// `build_line_resolver` for minutes. After the shared-Rc fix this is
    /// linear and must finish well under a second on the research VM.
    fn spliced_commented_source(n: usize) -> String {
        let mut src = String::with_capacity(n * 12 + 64);
        src.push_str("int a = 1\\\n2;\n");
        src.push_str("#define M 1 /* multi\n   line comment */\n");
        for i in 0..n {
            src.push_str("int x");
            src.push_str(&i.to_string());
            src.push_str(";\n");
        }
        src.push_str("int line = __LINE__;\n");
        src
    }

    #[test]
    fn build_line_resolver_is_linear_on_large_spliced_commented_file() {
        let n = 12_000usize;
        let src = spliced_commented_source(n);
        let mut pp = Preprocessor::new();
        pp.set_filename("quadratic.c");
        let t0 = Instant::now();
        let out = pp.preprocess(&src);
        let dt = t0.elapsed();
        assert!(
            dt.as_millis() < 4_000,
            "preprocess of {n} spliced+commented lines took {dt:?} \
             (quadratic join-map clone in build_line_resolver?)"
        );
        assert!(out.contains("int a = 12;"), "lost the spliced decl");
        assert!(out.contains("int x0;"), "lost first generated decl");
        assert!(
            out.contains(&format!("int x{};", n - 1)),
            "lost last generated decl"
        );
        assert!(
            pp.errors().is_empty(),
            "unexpected preprocess errors: {:?}",
            pp.errors()
        );
    }

    #[test]
    fn spliced_commented_line_macro_matches_physical_line() {
        // Physical lines:
        //  1: int a = 1 + \
        //  2:  2;
        //  3: /* multi
        //  4:    line comment */
        //  5: int line = __LINE__;
        // `__LINE__` on line 5 must expand to 5, not a joined/stripped index.
        let src = "int a = 1 + \\\n 2;\n/* multi\n   line comment */\nint line = __LINE__;\n";
        let mut pp = Preprocessor::new();
        pp.set_filename("line.c");
        let out = pp.preprocess(src);
        assert!(
            out.contains("int line = 5;"),
            "__LINE__ after splice+comment must be physical 5, got:\n{out}"
        );
    }
}

#[cfg(test)]
mod define_macro_tests {
    use super::*;

    /// `-D'NAME(args)=body'` is a FUNCTION-LIKE definition (GCC: "processed
    /// as if it appeared in a `#define` directive").  The driver splits the
    /// flag text at the first `=`, so `define_macro` receives the parameter
    /// list inside `name`.  Before the fix it defined an object-like macro
    /// literally named `P(x)`, which nothing can invoke, and every `P(...)`
    /// in the source reached the parser unexpanded.
    #[test]
    fn dash_d_function_like_macro_expands_with_token_pasting() {
        let mut pp = Preprocessor::new();
        pp.set_filename("d.c");
        pp.define_macro("P(x)", "L_##x");
        pp.define_macro("ADD(a,b)", "((a)+(b))");
        let out = pp.preprocess("int P(foo) = ADD(1, 2);\n");
        assert!(
            out.contains("int L_foo = ((1)+(2));"),
            "function-like -D macro must expand and paste, got:\n{out}"
        );
    }

    #[test]
    fn dash_d_variadic_function_like_macro() {
        let mut pp = Preprocessor::new();
        pp.set_filename("d.c");
        pp.define_macro("LOG(fmt,...)", "printf(fmt, __VA_ARGS__)");
        let out = pp.preprocess("LOG(\"%d\", 1);\n");
        assert!(out.contains("printf(\"%d\", 1);"), "got:\n{out}");
    }

    /// Object-like `-D` definitions are unchanged, including the GCC
    /// `-DNAME` (no `=`) spelling the driver turns into value `1`, and a
    /// value that itself contains parentheses.
    #[test]
    fn dash_d_object_like_macro_unchanged() {
        let mut pp = Preprocessor::new();
        pp.set_filename("d.c");
        pp.define_macro("FLAG", "1");
        pp.define_macro("EXPR", "(2*3)");
        let out = pp.preprocess("int a = FLAG, b = EXPR;\n");
        assert!(out.contains("int a = 1, b = (2*3);"), "got:\n{out}");
    }

    #[test]
    fn error_directive_does_not_macro_expand_tokens() {
        let mut pp = Preprocessor::new();
        pp.set_filename("err.c");
        let _ = pp.preprocess("#define FOO expanded_wrongly\n#error FOO must stay literal\n");
        assert_eq!(pp.errors().len(), 1);
        assert_eq!(pp.errors()[0].message, "#error FOO must stay literal");
    }
}

#[cfg(test)]
mod diagnostic_order_tests {
    use super::{Preprocessor, PreprocessorDiagnosticIndex};

    fn messages(pp: &Preprocessor) -> Vec<&str> {
        let mut warnings = 0;
        let mut pragmas = 0;
        let result = pp
            .diagnostic_order()
            .iter()
            .map(|entry| match *entry {
                PreprocessorDiagnosticIndex::Warning(index) => {
                    assert_eq!(index, warnings);
                    warnings += 1;
                    pp.warnings()[index].message.as_str()
                }
                PreprocessorDiagnosticIndex::Pragma(index) => {
                    assert_eq!(index, pragmas);
                    pragmas += 1;
                    pp.pragma_diagnostics()[index].diagnostic.message.as_str()
                }
            })
            .collect();
        assert_eq!(warnings, pp.warnings().len());
        assert_eq!(pragmas, pp.pragma_diagnostics().len());
        result
    }

    #[test]
    fn warnings_and_pragmas_share_execution_order() {
        let mut pp = Preprocessor::new();
        pp.preprocess("#warning first\n#pragma GCC warning \"second\"\n#warning third\n");
        assert_eq!(
            messages(&pp),
            ["#warning first", "second", "#warning third"]
        );
    }

    #[test]
    fn message_operand_effects_precede_the_message() {
        let mut pp = Preprocessor::new();
        pp.preprocess("#pragma message __DATE__\n#warning last\n");
        let observed = messages(&pp);
        assert!(observed[0].contains("macro '__DATE__'"));
        assert!(observed[1].starts_with("'#pragma message: "));
        assert_eq!(observed[2], "#warning last");
        let mut pp = Preprocessor::new();
        pp.preprocess(
            r#"#pragma message _Pragma("GCC warning \"inner\"") "outer"
#warning last
"#,
        );
        assert_eq!(
            messages(&pp),
            ["inner", "'#pragma message: outer'", "#warning last"]
        );
    }
}
