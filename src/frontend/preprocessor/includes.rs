//! Handles `#include` and `#include_next` directive resolution, file path lookup,
//! and synthetic header declaration injection.

use std::path::{Path, PathBuf};

use super::macro_defs::{MacroDef, parse_define};
use super::pipeline::Preprocessor;

/// Maximum recursive inclusion depth, matching GCC's default of 200.
/// Prevents infinite inclusion loops in files without `#pragma once`.
const MAX_INCLUDE_DEPTH: usize = 200;

/// The directory slot is needed even when a later `include_next` names a
/// different header. Paths are kept as spelled (symlinks remain observable).
#[derive(Clone)]
pub(crate) struct IncludeResolution {
    pub(crate) path: PathBuf,
    pub(crate) origin: Option<usize>,
}

pub(super) struct IncludeSearchChain {
    dirs: Vec<PathBuf>,
    bracket_start: usize,
}

/// C23 `__has_embed` result, matching the `__STDC_EMBED_*` macro values.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum EmbedResult {
    /// `__STDC_EMBED_NOT_FOUND__`
    NotFound = 0,
    /// `__STDC_EMBED_FOUND__`
    Found = 1,
    /// `__STDC_EMBED_EMPTY__`
    Empty = 2,
}

/// Parsed C23 `#embed` parameter sequence.
#[derive(Default)]
pub(super) struct EmbedParams {
    pub limit: Option<usize>,
    pub prefix: Option<String>,
    pub suffix: Option<String>,
    pub if_empty: Option<String>,
    /// Clang vendor extension `clang::offset(N)`: skip the first N bytes of
    /// the resource before `limit` applies. Recognized because the corpus is
    /// Clang-derived and the feature-detection tests probe it.
    pub offset: Option<usize>,
}

/// Failure classes of `#embed`/`__has_embed` argument parsing. `#embed`
/// diagnoses all of them; `__has_embed` only diagnoses the syntax errors
/// (an UNKNOWN parameter is the standard feature-detection channel and must
/// stay silent, yielding `__STDC_EMBED_NOT_FOUND__`).
enum EmbedSpecError {
    NoFilename,
    UnknownParam(String),
    UnterminatedParam(String),
    InvalidLimit(String, String),
    /// A parameter appeared twice (C23 6.10.15: each embed-param may
    /// appear at most once).
    DuplicateParam(String),
    /// Non-parameter garbage after the parameter list.
    TrailingGarbage(String),
}

/// Push a byte as decimal ASCII without allocations or divisions by
/// variable denominators: branch on digit count, then fixed 10/100 steps.
/// Hot path of `#embed` expansion (runs once per embedded byte).
#[inline]
fn push_u8_decimal(out: &mut String, b: u8) {
    if b >= 100 {
        out.push(char::from(b'0' + b / 100));
        out.push(char::from(b'0' + (b / 10) % 10));
        out.push(char::from(b'0' + b % 10));
    } else if b >= 10 {
        out.push(char::from(b'0' + b / 10));
        out.push(char::from(b'0' + b % 10));
    } else {
        out.push(char::from(b'0' + b));
    }
}

/// Read exactly the byte range `#embed` can emit, starting at `offset` and
/// stopping at `limit` or EOF. Seeking to the offset avoids reading and
/// retaining a potentially huge prefix just to discard it during expansion;
/// it also avoids `offset + limit` overflow turning a huge offset into a
/// whole-file read. The open file's size bounds allocation, and the read loop
/// tolerates short reads and EINTR.
fn read_embed_bounded(
    path: &std::path::Path,
    offset: usize,
    limit: Option<usize>,
) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(path)?;
    let file_size = file.metadata()?.len();
    let offset = u64::try_from(offset).unwrap_or(u64::MAX);
    let available = file_size.saturating_sub(offset);
    let limit = limit.map_or(available, |n| {
        available.min(u64::try_from(n).unwrap_or(u64::MAX))
    });
    let len = usize::try_from(limit).map_err(|e| {
        std::io::Error::other(format!("#embed range does not fit address space: {e}"))
    })?;
    if len == 0 {
        return Ok(Vec::new());
    }

    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|e| std::io::Error::other(format!("unable to allocate #embed range: {e}")))?;
    bytes.resize(len, 0);

    let mut filled = 0usize;
    while filled < len {
        match file.read(&mut bytes[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    bytes.truncate(filled);
    Ok(bytes)
}

/// Parse a C integer preprocessing number or character literal as used in
/// `limit`/`clang::offset` embed parameters: decimal, 0x/0X hex, 0b/0B
/// binary, 0-prefixed octal, optional u/U/l/L suffixes, or a char literal
/// (simple and hex/octal escapes). Rejects any trailing garbage so
/// `limit(12abc)` or `limit(1 + 2)` are invalid, matching Clang's
/// single-pp-number contract (the spec requires a preprocessing number,
/// not an arbitrary constant expression).
fn parse_embed_int(text: &str) -> Option<u64> {
    let s = text.trim();
    if s.is_empty() {
        return None;
    }
    if s.starts_with('\'') {
        let inner = s.strip_suffix('\'')?.strip_prefix('\'')?;
        let b = inner.as_bytes();
        if b.is_empty() {
            return None;
        }
        if b[0] != b'\\' {
            // Single unescaped character.
            return if b.len() == 1 {
                Some(b[0] as u64)
            } else {
                None
            };
        }
        if b.len() < 2 {
            return None;
        }
        if b[1] == b'x' || b[1] == b'X' {
            let hex = std::str::from_utf8(&b[2..]).ok()?;
            if hex.is_empty() {
                return None;
            }
            return u64::from_str_radix(hex, 16).ok();
        }
        if b[1].is_ascii_digit() {
            // Octal escape: \0, \07, \077, ...
            let oct = std::str::from_utf8(&b[1..]).ok()?;
            if !oct.bytes().all(|c| (b'0'..=b'7').contains(&c)) {
                return None;
            }
            return u64::from_str_radix(oct, 8).ok();
        }
        let simple: Option<u64> = match b[1] {
            b'n' => Some(0x0a),
            b't' => Some(0x09),
            b'r' => Some(0x0d),
            b'a' => Some(0x07),
            b'b' => Some(0x08),
            b'f' => Some(0x0c),
            b'v' => Some(0x0b),
            b'\'' => Some(0x27),
            b'"' => Some(0x22),
            b'\\' => Some(0x5c),
            b'?' => Some(0x3f),
            _ => None,
        };
        if let Some(v) = simple {
            return if b.len() == 2 { Some(v) } else { None };
        }
        return None;
    }
    let (digits, radix) = if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        (h, 16)
    } else if let Some(bn) = s.strip_prefix("0b").or_else(|| s.strip_prefix("0B")) {
        (bn, 2)
    } else if s.len() > 1 && s.starts_with('0') && s.bytes().all(|c| c.is_ascii_digit()) {
        (s, 8)
    } else {
        (s, 10)
    };
    let mut digits = digits;
    // Strip integer suffixes (u/U/l/L in any order, at most one of each
    // width class is valid C, but be permissive: any trailing ulUL run).
    while digits
        .bytes()
        .last()
        .is_some_and(|c| matches!(c, b'u' | b'U' | b'l' | b'L'))
    {
        digits = &digits[..digits.len() - 1];
    }
    if digits.is_empty() {
        return None;
    }
    u64::from_str_radix(digits, radix).ok()
}

/// Compiler-reserved x86 intrinsic headers supplied with LCCC.  They need to
/// win over a user-supplied GCC builtin include directory: modern GCC's
/// `immintrin.h` unconditionally pulls AVX-512/_Float16 declarations that the
/// C frontend intentionally does not model yet, causing an unrelated AVX2
/// feature probe to fail before it reaches any AVX2 intrinsic.
///
/// This is intentionally a narrow reserved-header mechanism rather than a
/// global reordering of `-I`: project headers and ordinary system headers
/// retain the standard user-path precedence rules.  The check is two-tier:
/// 1) an explicit allowlist for the common umbrella headers, and
/// 2) a dynamic fallback for any `*intrin.h` that actually exists in the
/// bundled directory.  This covers newer VAES/VPCLMULQDQ/GFNI/CET headers
/// without hard-coding an ever-growing list, while still avoiding a blanket
/// “all system headers win” policy that would break user -I shadowing for
/// non-intrinsic files.
const BUNDLED_X86_INTRINSIC_HEADERS: &[&str] = &[
    "immintrin.h",
    "x86intrin.h",
    "xmmintrin.h",
    "emmintrin.h",
    "pmmintrin.h",
    "tmmintrin.h",
    "smmintrin.h",
    "nmmintrin.h",
    "avxintrin.h",
    "avx2intrin.h",
    "avx512fintrin.h",
    "fmaintrin.h",
    "bmi2intrin.h",
    "mmintrin.h",
    "shaintrin.h",
    "vaesintrin.h",
    "vpclmulqdqintrin.h",
    "gfniintrin.h",
    "cetintrin.h",
    "avx512bwintrin.h",
    "avx512cdintrin.h",
    "avx512dqintrin.h",
    "avx512vlintrin.h",
];

#[inline]
fn is_bundled_x86_intrinsic_header(include_path: &str) -> bool {
    if BUNDLED_X86_INTRINSIC_HEADERS.contains(&include_path) {
        return true;
    }
    // Dynamic fallback: any *intrin.h that is known to be bundled should be
    // treated as compiler-reserved.  This keeps the list from going stale as
    // new ISA extensions appear, while still not reserving arbitrary headers.
    if include_path.ends_with("intrin.h") {
        // Quick heuristic: intrinsic headers are flat, no directory component
        // in the include path for <*.h> includes.  Avoid reserving something
        // like "foo/barintrin.h" that is not an LCCC-owned intrinsic.
        if !include_path.contains('/') && !include_path.contains('\\') {
            return true;
        }
    }
    false
}

/// Detect if a source file has a classic include guard pattern.
///
/// The pattern we detect is:
///   - First non-blank, non-comment directive is `#ifndef GUARD_MACRO`
///   - Second directive is `#define GUARD_MACRO` (same macro name, no value or any value)
///   - Last directive is `#endif`
///   - No code/tokens exist outside the `#ifndef`/`#endif` wrapper
///
/// Returns `Some(guard_macro_name)` if the pattern is detected, `None` otherwise.
///
/// This function operates on the raw source text (before preprocessing) and
/// uses a lightweight scan that doesn't require full lexing. It handles:
///   - C-style (`/* ... */`) and C++-style (`// ...`) comments
///   - Line continuations (`\` at end of line)
///   - Whitespace and blank lines before/after the guard
///
/// Intentionally conservative: returns None for anything unusual (e.g., code
/// before the `#ifndef`, `#else` branches, multiple `#endif`s at the same level).
fn detect_include_guard(source: &str) -> Option<String> {
    // We scan directive lines at the top level. We need to track:
    // 1. Whether we've seen #ifndef MACRO as the first directive
    // 2. Whether the next directive is #define MACRO
    // 3. Whether #endif is the last directive at depth 0
    // 4. That no non-whitespace content exists outside the guard

    let mut guard_macro: Option<String> = None;
    let mut found_ifndef = false;
    let mut found_define = false;
    let mut found_endif = false;
    let mut if_depth: i32 = 0;
    let mut has_content_before_guard = false;
    let mut has_content_after_endif = false;
    let mut in_block_comment = false;

    for raw_line in source.lines() {
        // Handle block comments that span lines
        let line = if in_block_comment {
            if let Some(end_pos) = raw_line.find("*/") {
                in_block_comment = false;
                &raw_line[end_pos + 2..]
            } else {
                continue;
            }
        } else {
            raw_line
        };

        // Strip block comments within the line (simple single-line handling)
        let line = strip_inline_comments(line, &mut in_block_comment);
        let trimmed = line.trim();

        // Skip empty lines
        if trimmed.is_empty() {
            continue;
        }

        // If we already saw the final #endif, any non-empty line means
        // there's content after the guard -> not a valid include guard
        if found_endif {
            has_content_after_endif = true;
            break;
        }

        if let Some(after_hash_raw) = trimmed.strip_prefix('#') {
            let after_hash = after_hash_raw.trim_start();

            // Handle line continuations in directives
            let after_hash = if after_hash.ends_with('\\') {
                // For guard detection, we only care about simple single-line directives.
                // Multi-line #define is fine as long as the macro name is on the first line.
                after_hash.trim_end_matches('\\').trim_end()
            } else {
                after_hash
            };

            if !found_ifndef && if_depth == 0 {
                // First directive must be exactly `#ifndef`, not a longer
                // identifier such as `#ifndefGUARD`. Prefix matching here can
                // mistake an invalid directive for an include guard and then
                // suppress diagnostics on later inclusions.
                if has_content_before_guard {
                    return None;
                }
                let Some(rest) = directive_remainder(after_hash, "ifndef") else {
                    return None;
                };
                let macro_name = extract_identifier(rest)?;
                if macro_name.is_empty() {
                    return None;
                }
                guard_macro = Some(macro_name);
                found_ifndef = true;
                if_depth = 1;
            } else if !found_ifndef {
                // First directive is not #ifndef -> no guard
                return None;
            } else if !found_define && if_depth == 1 {
                // Second directive should be exactly #define with the same macro
                let Some(rest) = directive_remainder(after_hash, "define") else {
                    return None;
                };
                let macro_name = extract_identifier(rest)?;
                if let Some(ref guard) = guard_macro {
                    if macro_name == *guard {
                        found_define = true;
                    } else {
                        return None; // #define of a different macro
                    }
                }
            } else {
                // Inside the guard body - track complete directive identifiers,
                // so e.g. `#ifnot` cannot make a later `#endif` appear nested.
                if ["if", "ifdef", "ifndef"]
                    .iter()
                    .any(|word| directive_remainder(after_hash, word).is_some())
                {
                    if_depth += 1;
                } else if directive_remainder(after_hash, "endif").is_some() {
                    if_depth -= 1;
                    if if_depth == 0 {
                        // This #endif closes the guard
                        found_endif = true;
                    }
                } else if (directive_remainder(after_hash, "else").is_some()
                    || directive_remainder(after_hash, "elif").is_some())
                    && if_depth == 1
                {
                    // An #else/#elif at the outermost guard level means the
                    // header has different behavior on re-inclusion (e.g.,
                    // libev's ev_wrap.h defines macros on first include and
                    // #undef's them on second include via the #else branch).
                    // Such headers must NOT be skipped on re-inclusion.
                    return None;
                }
                // Other directives (#define, #include, #elif, #else, etc.)
                // inside nested #if blocks are fine
            }
        } else {
            // Non-directive, non-empty line
            if !found_ifndef {
                // Content before the #ifndef -> no guard
                has_content_before_guard = true;
            }
            // Content inside the guard is fine
            // Content after the guard (found_endif) is handled at the top of the loop
        }
    }

    if found_ifndef && found_define && found_endif && !has_content_after_endif {
        guard_macro
    } else {
        None
    }
}

/// Return the text after a complete preprocessing directive keyword.
///
/// A preprocessing directive name is an identifier token, so `#ifndefX` is
/// not `#ifndef X`. Include-guard detection is an optimization and must decline
/// unfamiliar spellings rather than letting a prefix match suppress work or
/// diagnostics on later includes. Comments are replaced with whitespace by
/// `strip_inline_comments` before this helper is called.
fn directive_remainder<'a>(text: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(keyword)?;
    if !rest.is_empty() && !rest.as_bytes()[0].is_ascii_whitespace() {
        return None;
    }
    Some(rest.trim_start())
}

/// Extract a C identifier from the beginning of a string.
/// Returns Some(identifier) or None if no valid identifier starts the string.
fn extract_identifier(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() {
        return Some(String::new());
    }
    let bytes = s.as_bytes();
    if !super::utils::is_ident_start(bytes[0] as char) {
        return None;
    }
    let mut end = 1;
    while end < bytes.len() && super::utils::is_ident_cont(bytes[end] as char) {
        end += 1;
    }
    Some(s[..end].to_string())
}

/// Strip inline block comments from a single line.
/// Updates `in_block_comment` state for multi-line block comments.
/// Also strips line comments (// ...).
fn strip_inline_comments<'a>(
    line: &'a str,
    in_block_comment: &mut bool,
) -> std::borrow::Cow<'a, str> {
    // Fast path: no comment markers at all
    if !line.contains("/*") && !line.contains("//") {
        return std::borrow::Cow::Borrowed(line);
    }

    let mut result = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if *in_block_comment {
            if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                *in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            // C translation phase 3 replaces each comment with one space.
            // Keep that token boundary (`#ifndef/**/GUARD` is `#ifndef GUARD`)
            // rather than accidentally concatenating the surrounding text.
            result.push(' ');
            *in_block_comment = true;
            i += 2;
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            // Line comment - ignore rest of line
            break;
        } else {
            i = super::utils::push_char_at(&mut result, line, i);
        }
    }
    std::borrow::Cow::Owned(result)
}

/// Read a C source file, tolerating non-UTF-8 content.
/// Valid UTF-8 files are returned as-is. Non-UTF-8 bytes are encoded as PUA
/// code points which the lexer decodes back to raw bytes.
fn read_c_source_file(path: &Path) -> std::io::Result<String> {
    let bytes = std::fs::read(path)?;
    Ok(crate::common::encoding::bytes_to_string(bytes))
}

/// Make a path absolute without resolving symlinks.
///
/// Unlike `std::fs::canonicalize`, this preserves symlinks in the path.
/// This is important for `#include "..."` resolution: GCC searches for
/// included files relative to the directory where the including file was
/// found (through symlinks), not relative to the symlink target's directory.
///
/// For example, if `build/local_scan.h -> ../src/local_scan.h` includes
/// `"config.h"`, we should search in `build/` (the symlink's directory),
/// not in `../src/` (the target's directory).
pub(super) fn make_absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        // Clean up . and .. components without resolving symlinks
        clean_path(path)
    } else if let Ok(cwd) = std::env::current_dir() {
        clean_path(&cwd.join(path))
    } else {
        path.to_path_buf()
    }
}

/// Format a path for use in `#line` directives.
///
/// GCC emits relative paths in `#line` directives when the file is under the
/// current working directory, and absolute paths otherwise. We replicate this
/// behavior because some build systems (notably Perl's `makedepend`) parse
/// `#line` directives and add compilation recipes for `.c` dependencies that
/// contain a `/` in their path. Using absolute paths would cause files like
/// `vutil.c` (which is `#include`d from `util.c`) to match the pattern and
/// generate a spurious inline recipe that overrides the correct `.c.o` rule.
pub(super) fn format_path_for_line_directive(path: &Path) -> String {
    if let Ok(cwd) = std::env::current_dir() {
        if let Ok(relative) = path.strip_prefix(&cwd) {
            return relative.display().to_string();
        }
    }
    path.display().to_string()
}

/// Clean a path by resolving `.` and `..` components without following symlinks.
fn clean_path(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => { /* skip */ }
            std::path::Component::ParentDir => {
                result.pop();
            }
            other => {
                result.push(other);
            }
        }
    }
    result
}

/// Normalize a macro-expanded include path by removing spaces inserted during
/// expansion.
///
/// During macro expansion, the preprocessor may insert spaces between tokens for
/// two reasons:
/// 1. Anti-paste spaces to prevent "//" from being lexed as a comment start
///    (see `would_paste_tokens` in macro_defs.rs).
/// 2. Spaces preserved from the original macro body between token positions.
///
/// Both corrupt file paths in computed `#include` directives. For example:
///
///   #define incdir tests/
///   #define funnyname 42test.h
///   #define incname < incdir funnyname >
///   #include incname
///
/// produces "tests/ 42test.h" instead of "tests/42test.h". Removing all spaces
/// fixes this. This should only be called for macro-expanded paths; direct
/// include paths (e.g., `#include "path with spaces/foo.h"`) are not affected.
fn normalize_include_path(path: String) -> String {
    if path.contains(' ') {
        path.replace(' ', "")
    } else {
        path
    }
}

impl Preprocessor {
    /// Handle #include directive. Returns the preprocessed content of the included file,
    /// or None if the include couldn't be resolved (falls back to old behavior).
    /// `line_num` is the 1-based source line and `col` is the 1-based column of `#`
    /// for diagnostics.
    pub(super) fn handle_include(
        &mut self,
        path: &str,
        line_num: usize,
        col: usize,
    ) -> Option<String> {
        let path = path.trim();

        // Expand macros in include path (for computed includes)
        let (path, was_macro_expanded) = if !path.starts_with('<') && !path.starts_with('"') {
            (self.macros.expand_line(path), true)
        } else {
            (path.to_string(), false)
        };
        let path = path.trim();

        let (include_path, is_system) = if path.starts_with('<') {
            let end = path.find('>').unwrap_or(path.len());
            (path[1..end].to_string(), true)
        } else if let Some(rest) = path.strip_prefix('"') {
            let end = rest.find('"').unwrap_or(rest.len());
            (rest[..end].to_string(), false)
        } else {
            (path.to_string(), false)
        };

        // Only normalize paths that were produced by macro expansion, since
        // those may have spurious spaces from token separation. Direct paths
        // (e.g., #include "My Headers/foo.h") should be left as-is.
        let include_path = if was_macro_expanded {
            normalize_include_path(include_path)
        } else {
            include_path
        };

        self.includes.push(include_path.clone());

        // Always inject compiler-builtin macros for well-known headers
        // (e.g., stdarg.h's va_start/va_end, stdbool.h's true/false).
        // These use compiler builtins and should always be available.
        self.inject_builtin_macros_for_header(&include_path);

        if !self.resolve_includes {
            // When not resolving includes, inject all fallback declarations
            // since we won't have any real headers to provide them.
            self.inject_fallback_declarations_for_header(&include_path);
            return None;
        }

        // Resolve the include path to an actual file (and record it for
        // make-dependency output; __has_include probes never reach here)
        if let Some(resolved) = self.resolve_include_with_origin(&include_path, is_system) {
            let resolved_path = resolved.path;
            let system_dir = self.is_system_directory(&resolved_path);
            self.record_dep_file(resolved_path.clone(), system_dir);
            // Check for #pragma once (path and device/inode identity).
            if self.is_pragma_once_file(&resolved_path) {
                return Some(String::new());
            }

            // Check for include guard: if this file has a known guard macro and
            // that macro is still defined, skip re-processing entirely.
            if let Some(guard) = self.include_guard_macros.get(&resolved_path) {
                if self.macros.is_defined(guard) {
                    return Some(String::new());
                }
            }

            // Check for excessive recursive inclusion.
            // Files WITHOUT #pragma once are allowed to be re-included with different
            // macro definitions active (e.g., TCC's x86_64-gen.c includes itself via
            // tcc.h with TARGET_DEFS_ONLY defined). Only block when nesting is excessive.
            {
                let depth = self
                    .include_stack
                    .iter()
                    .filter(|p| *p == &resolved_path)
                    .count();
                if depth >= MAX_INCLUDE_DEPTH {
                    return Some(String::new());
                }
            }

            // Read the file
            match read_c_source_file(&resolved_path) {
                Ok(content) => {
                    // Detect include guard pattern in the raw source before preprocessing.
                    // We do this before preprocessing so we're analyzing the original
                    // structure of the file, not the expanded output.
                    let detected_guard = detect_include_guard(&content);

                    // Push onto include stack
                    self.include_stack.push(resolved_path.clone());
                    self.include_origins.push(resolved.origin);

                    // Format path for line directive (relative when under cwd, matching GCC)
                    let display_path = format_path_for_line_directive(&resolved_path);

                    // Update __FILE__ (uses set_file to avoid full MacroDef allocation)
                    let old_source_filename = self.macros.source_filename.clone();
                    let old_file = self.macros.get_file_body().map(|s| s.to_string());
                    self.macros.set_file(format!("\"{}\"", display_path));
                    self.macros.push_file_scope(&resolved_path);

                    // Emit line marker for entering the included file
                    // Flag 1 indicates entering a new include file (GCC convention)
                    let mut result = format!("# 1 \"{}\" 1\n", display_path);

                    // Preprocess the included content
                    result.push_str(&self.preprocess_included(&content));

                    // Re-apply LCCC C23 compiler-header guarantees after preprocessing
                    // older host GCC headers (e.g., GCC 12's stdarg.h defines 2-arg
                    // `va_start(v,l)` unconditionally and GCC 12's stddef.h predates
                    // C23 `nullptr_t` and `unreachable()`).
                    if include_path == "stdarg.h" {
                        self.define_va_start();
                        if super::utils::c23_dialect()
                            && !self.macros.is_defined("__STDC_VERSION_STDARG_H__")
                        {
                            self.macros.define(MacroDef {
                                paste_origins: Default::default(),
                                name: "__STDC_VERSION_STDARG_H__".to_string(),
                                is_function_like: false,
                                params: Vec::new(),
                                is_variadic: false,
                                has_named_variadic: false,
                                body: "202311L".to_string(),
                            });
                        }
                    } else if include_path == "stddef.h"
                        && super::utils::c23_dialect()
                        && self.macros.is_defined("_STDDEF_H")
                    {
                        if !self.macros.is_defined("unreachable") {
                            self.macros.define(MacroDef {
                                paste_origins: Default::default(),
                                name: "unreachable".to_string(),
                                is_function_like: true,
                                params: Vec::new(),
                                is_variadic: false,
                                has_named_variadic: false,
                                body: "(__builtin_unreachable())".to_string(),
                            });
                        }
                        if !self.macros.is_defined("__STDC_VERSION_STDDEF_H__") {
                            self.macros.define(MacroDef {
                                paste_origins: Default::default(),
                                name: "__STDC_VERSION_STDDEF_H__".to_string(),
                                is_function_like: false,
                                params: Vec::new(),
                                is_variadic: false,
                                has_named_variadic: false,
                                body: "202311L".to_string(),
                            });
                        }
                        if !self.macros.is_defined("_GCC_NULLPTR_T") {
                            self.macros.define(MacroDef {
                                paste_origins: Default::default(),
                                name: "_GCC_NULLPTR_T".to_string(),
                                is_function_like: false,
                                params: Vec::new(),
                                is_variadic: false,
                                has_named_variadic: false,
                                body: String::new(),
                            });
                            result.push_str("\ntypedef __typeof__(nullptr) nullptr_t;\n");
                        }
                    }

                    self.include_stack.pop();
                    self.include_origins.pop();
                    self.macros.pop_file_scope();

                    if let Some(old) = old_file {
                        self.macros.set_file(old);
                    }
                    self.macros.source_filename = old_source_filename;

                    // Register the include guard for future fast-path skipping.
                    // We do this after preprocessing so that the guard macro is
                    // now defined (the #define inside the file was processed).
                    if let Some(guard) = detected_guard {
                        self.include_guard_macros.insert(resolved_path, guard);
                    }

                    Some(result)
                }
                Err(_) => {
                    // Silently skip unresolvable includes (many system headers
                    // may not be needed if builtins provide their macros).
                    // Inject fallback declarations since the real header failed to load.
                    self.inject_fallback_declarations_for_header(&include_path);
                    None
                }
            }
        } else {
            // Header not found - inject fallback type/extern declarations for
            // well-known standard headers so compilation can still proceed.
            self.inject_fallback_declarations_for_header(&include_path);

            // Emit a fatal error with source location.
            // Compute approximate column of the include path for better diagnostics.
            // The include path token is at col (of '#') + len("include") + whitespace.
            let include_path_col = col + "include ".len();
            self.errors.push(super::pipeline::PreprocessorDiagnostic {
                kind: Some(crate::common::error::WarningKind::Cpp),
                file: self.current_file(),
                line: line_num,
                col: include_path_col,
                message: format!("{}: No such file or directory", include_path),
            });
            None
        }
    }

    /// Handle #include_next directive (GCC extension).
    /// Searches for the header starting from the next include path after the one
    /// that contained the current file.
    /// `line_num` is the 1-based source line and `col` is the 1-based column of `#`
    /// for diagnostics.
    pub(super) fn handle_include_next(
        &mut self,
        path: &str,
        line_num: usize,
        col: usize,
    ) -> Option<String> {
        let path = path.trim();

        // Parse the include path
        let (include_path, _is_system, was_macro_expanded) = if path.starts_with('<') {
            let end = path.find('>').unwrap_or(path.len());
            (path[1..end].to_string(), true, false)
        } else if let Some(rest) = path.strip_prefix('"') {
            let end = rest.find('"').unwrap_or(rest.len());
            (rest[..end].to_string(), false, false)
        } else {
            // Try macro expansion
            let expanded = self.macros.expand_line(path);
            let expanded = expanded.trim().to_string();
            if expanded.starts_with('<') {
                let end = expanded.find('>').unwrap_or(expanded.len());
                (expanded[1..end].to_string(), true, true)
            } else if let Some(rest) = expanded.strip_prefix('"') {
                let end = rest.find('"').unwrap_or(rest.len());
                (rest[..end].to_string(), false, true)
            } else {
                (expanded, false, true)
            }
        };

        let include_path = if was_macro_expanded {
            normalize_include_path(include_path)
        } else {
            include_path
        };

        if !self.resolve_includes {
            return None;
        }

        // Continue after the slot that opened this file, regardless of the
        // new header's spelling. The result retains its own slot for nesting.
        if let Some(resolved) = self.resolve_include_next_path(&include_path) {
            let resolved_path = resolved.path;
            let system_dir = self.is_system_directory(&resolved_path);
            self.record_dep_file(resolved_path.clone(), system_dir);
            // Check for #pragma once (path and device/inode identity).
            if self.is_pragma_once_file(&resolved_path) {
                return Some(String::new());
            }

            // Check for include guard
            if let Some(guard) = self.include_guard_macros.get(&resolved_path) {
                if self.macros.is_defined(guard) {
                    return Some(String::new());
                }
            }

            // Check for excessive recursive inclusion
            {
                let depth = self
                    .include_stack
                    .iter()
                    .filter(|p| *p == &resolved_path)
                    .count();
                if depth >= MAX_INCLUDE_DEPTH {
                    return Some(String::new());
                }
            }

            // Read and preprocess the file
            match read_c_source_file(&resolved_path) {
                Ok(content) => {
                    let detected_guard = detect_include_guard(&content);

                    self.include_stack.push(resolved_path.clone());
                    self.include_origins.push(resolved.origin);

                    // Format path for line directive (relative when under cwd, matching GCC)
                    let display_path = format_path_for_line_directive(&resolved_path);

                    let old_source_filename = self.macros.source_filename.clone();
                    let old_file = self.macros.get_file_body().map(|s| s.to_string());
                    self.macros.set_file(format!("\"{}\"", display_path));
                    self.macros.push_file_scope(&resolved_path);

                    // Emit line marker for entering the included file
                    // Flag 1 indicates entering a new include file (GCC convention)
                    let mut result = format!("# 1 \"{}\" 1\n", display_path);

                    result.push_str(&self.preprocess_included(&content));

                    self.include_stack.pop();
                    self.include_origins.pop();
                    self.macros.pop_file_scope();

                    if let Some(old) = old_file {
                        self.macros.set_file(old);
                    }
                    self.macros.source_filename = old_source_filename;

                    if let Some(guard) = detected_guard {
                        self.include_guard_macros.insert(resolved_path, guard);
                    }

                    Some(result)
                }
                Err(_) => None,
            }
        } else {
            // Exhaustion is an error, not a new search from the beginning.
            // Restarting can alternate between two GCC wrapper headers until
            // the recursion cap and silently omit the real libc header.
            self.errors.push(super::pipeline::PreprocessorDiagnostic {
                kind: Some(crate::common::error::WarningKind::Cpp),
                file: self.current_file(),
                line: line_num,
                col: col + "include_next ".len(),
                message: format!("{}: No such file or directory", include_path),
            });
            None
        }
    }

    // ====================================================================
    // C23 #embed / __has_embed (N3018) — binary resource inclusion.
    //
    // `#embed "file" [params]` is replaced by a comma-separated list of
    // integer byte values; `__has_embed(...)` probes the same search and
    // yields __STDC_EMBED_NOT_FOUND__/__STDC_EMBED_FOUND__/
    // __STDC_EMBED_EMPTY__ (0/1/2).  The resource search reuses the
    // #include machinery: quoted names search the including file's
    // directory first, chevron names only the include paths — exactly the
    // contract the corpus tests exercise.
    // ====================================================================

    /// Parse the `<filename> [param(args)...]` tail shared by `#embed` and
    /// `__has_embed`. C23 forms (3)/(5): if the filename is not directly
    /// `"..."`/`<...>`, the tail undergoes macro replacement first
    /// (`#embed __FILE__ limit(2)`), then matching is retried.
    fn parse_embed_spec(
        &mut self,
        text: &str,
    ) -> Result<(String, bool, EmbedParams, String), EmbedSpecError> {
        // Match a string/chevron filename at the start of `s`.
        fn take_filename(s: &str) -> Option<(String, bool, usize)> {
            if let Some(rest) = s.strip_prefix('"') {
                let end = rest.find('"')?;
                Some((rest[..end].to_string(), false, end + 2))
            } else if let Some(rest) = s.strip_prefix('<') {
                let end = rest.find('>')?;
                Some((rest[..end].to_string(), true, end + 2))
            } else {
                None
            }
        }

        let trimmed = text.trim_start();
        let (filename, is_system, after, source) = match take_filename(trimmed) {
            Some((f, sys, consumed)) => (f, sys, consumed, None),
            None => {
                let expanded = self.macros.expand_line(text);
                let trimmed = expanded.trim_start();
                match take_filename(trimmed) {
                    Some((f, sys, consumed)) => (f, sys, consumed, Some(trimmed.to_string())),
                    None => return Err(EmbedSpecError::NoFilename),
                }
            }
        };
        let rest = match &source {
            Some(expanded) => &expanded[after..],
            None => &trimmed[after..],
        };
        let (params, remainder) = self.parse_embed_params(rest)?;
        Ok((filename, is_system, params, remainder.to_string()))
    }

    /// Parse the parameter sequence: `name(tokens)...` pairs with balanced
    /// parentheses. Failures are returned, not diagnosed: `#embed` turns
    /// every variant into an error, while `__has_embed` must silently yield
    /// __STDC_EMBED_NOT_FOUND__ for UNSUPPORTED parameters (that is how
    //  vendor extensions are feature-detected), only diagnosing true
    /// syntax errors.
    /// Returns the parsed parameters plus the UNCONSUMED remainder of the
    /// input: C23 inline `#embed` may be followed by ordinary tokens on the
    /// same line (`{#embed "f"};`), so only the callers that own the whole
    /// line (the directive form, `__has_embed`) may treat leftover text as
    /// an error.
    fn parse_embed_params<'a>(
        &mut self,
        mut rest: &'a str,
    ) -> Result<(EmbedParams, &'a str), EmbedSpecError> {
        let mut params = EmbedParams::default();
        let mut seen = std::collections::BTreeSet::<&'static str>::new();
        loop {
            rest = rest.trim_start();
            // Commas between parameters are optional (Clang accepts both
            // `limit(1), prefix(x)` and whitespace separation).
            while let Some(r) = rest.strip_prefix(',') {
                rest = r.trim_start();
            }
            if rest.is_empty() {
                return Ok((params, rest));
            }
            // Parameter name: identifier, optionally vendor-qualified a::b.
            let name_len = {
                let mut n = 0;
                let b = rest.as_bytes();
                while n < b.len() && (b[n].is_ascii_alphanumeric() || b[n] == b'_') {
                    n += 1;
                }
                if n < b.len() && b[n] == b':' && n + 1 < b.len() && b[n + 1] == b':' {
                    n += 2;
                    while n < b.len() && (b[n].is_ascii_alphanumeric() || b[n] == b'_') {
                        n += 1;
                    }
                }
                n
            };
            if name_len == 0 {
                // Not a parameter: hand the leftover text back to the
                // caller (inline tokens for the splice form, garbage for
                // the whole-line forms).
                return Ok((params, rest));
            }
            let name = &rest[..name_len];
            rest = rest[name_len..].trim_start();
            // Balanced-paren argument, if present. The balance scan is
            // literal-aware: parens inside string/char literals do not
            // count (suffix(, -1) style arguments aside, a vendor param
            // like x(")") must not close early).
            let mut args = String::new();
            if let Some(stripped) = rest.strip_prefix('(') {
                let b = stripped.as_bytes();
                let mut depth = 1usize;
                let mut end = None;
                let mut i = 0usize;
                while i < b.len() {
                    let c = b[i];
                    if c == b'"' || c == b'\'' {
                        let quote = c;
                        i += 1;
                        while i < b.len() && b[i] != quote {
                            if b[i] == b'\\' && i + 1 < b.len() {
                                i += 1;
                            }
                            i += 1;
                        }
                    } else {
                        match c {
                            b'(' => depth += 1,
                            b')' => {
                                depth -= 1;
                                if depth == 0 {
                                    end = Some(i);
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    i += 1;
                }
                match end {
                    Some(i) => {
                        args = stripped[..i].to_string();
                        rest = &stripped[i + 1..];
                    }
                    None => {
                        return Err(EmbedSpecError::UnterminatedParam(name.to_string()));
                    }
                }
            }
            // Duplicate detection (each embed-param at most once).
            let canon: &'static str = match name {
                "limit" => "limit",
                "prefix" => "prefix",
                "suffix" => "suffix",
                "if_empty" => "if_empty",
                "clang::offset" => "clang::offset",
                _ => {
                    return Err(EmbedSpecError::UnknownParam(name.to_string()));
                }
            };
            if !seen.insert(canon) {
                return Err(EmbedSpecError::DuplicateParam(canon.to_string()));
            }
            match canon {
                "limit" => match parse_embed_int(&args) {
                    Some(v) => {
                        params.limit = Some(usize::try_from(v).unwrap_or(usize::MAX));
                    }
                    None => {
                        return Err(EmbedSpecError::InvalidLimit(
                            "limit".to_string(),
                            args.trim().to_string(),
                        ));
                    }
                },
                "prefix" => params.prefix = Some(args),
                "suffix" => params.suffix = Some(args),
                "if_empty" => params.if_empty = Some(args),
                _ => match parse_embed_int(&args) {
                    // clang::offset
                    Some(v) => {
                        params.offset = Some(usize::try_from(v).unwrap_or(usize::MAX));
                    }
                    None => {
                        return Err(EmbedSpecError::InvalidLimit(
                            "clang::offset".to_string(),
                            args.trim().to_string(),
                        ));
                    }
                },
            }
        }
    }

    fn embed_diagnose_spec_error(&mut self, e: &EmbedSpecError, line_num: usize, col: usize) {
        let message = match e {
            EmbedSpecError::NoFilename => "expected \"FILENAME\" or <FILENAME>".to_string(),
            EmbedSpecError::UnknownParam(n) => {
                format!("unknown embed preprocessor parameter '{}'", n)
            }
            EmbedSpecError::UnterminatedParam(n) => {
                format!("unterminated embed parameter '{}' argument", n)
            }
            EmbedSpecError::InvalidLimit(n, v) => {
                format!("invalid embed parameter '{}' value '{}'", n, v)
            }
            EmbedSpecError::DuplicateParam(n) => format!("duplicate embed parameter '{}'", n),
            EmbedSpecError::TrailingGarbage(g) => {
                format!("unexpected token '{}' after embed parameters", g)
            }
        };
        self.errors.push(super::pipeline::PreprocessorDiagnostic {
            kind: Some(crate::common::error::WarningKind::Cpp),
            file: self.current_file(),
            line: line_num,
            col,
            message,
        });
    }

    /// C23 `#embed`: expand to the comma-separated byte list (with
    /// prefix/suffix/if_empty applied). Returns the replacement text, or
    /// None after queueing a diagnostic.
    pub(super) fn expand_embed(
        &mut self,
        rest: &str,
        line_num: usize,
        col: usize,
    ) -> Option<String> {
        let spec = match self.parse_embed_spec(rest) {
            Ok(s) => s,
            Err(e) => {
                self.embed_diagnose_spec_error(&e, line_num, col);
                return None;
            }
        };
        let (filename, is_system, params, remainder) = spec;
        // Whole-line form: the directive owns the rest of the line, so
        // anything that is not embed syntax is malformed input.
        let leftover = remainder.trim();
        if !leftover.is_empty() {
            self.embed_diagnose_spec_error(
                &EmbedSpecError::TrailingGarbage(leftover.chars().take(16).collect()),
                line_num,
                col,
            );
            return None;
        }
        let bytes = self.read_embed_resource(&filename, is_system, &params, line_num, col)?;
        self.expand_embed_bytes(&bytes, params)
    }

    /// Inline (mid-line) `#embed` as spliced by the pipeline: the same
    /// expansion as the directive form, but unconsumed trailing text is
    /// handed back instead of diagnosed, because it is ordinary code.
    pub(super) fn expand_embed_inline(
        &mut self,
        rest: &str,
        line_num: usize,
        col: usize,
    ) -> Option<(String, String)> {
        let spec = match self.parse_embed_spec(rest) {
            Ok(s) => s,
            Err(e) => {
                self.embed_diagnose_spec_error(&e, line_num, col);
                return None;
            }
        };
        let (filename, is_system, params, remainder) = spec;
        let bytes = self.read_embed_resource(&filename, is_system, &params, line_num, col)?;
        let text = self.expand_embed_bytes(&bytes, params)?;
        Some((text, remainder))
    }

    /// Resolve and read an `#embed` resource, bounded by its parameters:
    /// `clang::offset(K)` seeks directly to K and `limit(N)` caps the bytes
    /// read there, so a small slice of a large resource does not pay O(offset)
    /// I/O or allocate the discarded prefix. Missing resources report
    /// `'FILE' file not found`; other read failures retain their error context.
    fn read_embed_resource(
        &mut self,
        filename: &str,
        is_system: bool,
        params: &EmbedParams,
        line_num: usize,
        col: usize,
    ) -> Option<Vec<u8>> {
        if filename.is_empty() {
            self.errors.push(super::pipeline::PreprocessorDiagnostic {
                kind: Some(crate::common::error::WarningKind::Cpp),
                file: self.current_file(),
                line: line_num,
                col,
                message: "empty filename".to_string(),
            });
            return None;
        }
        let Some(resolved) = self.resolve_and_record_include_path(filename, is_system) else {
            self.errors.push(super::pipeline::PreprocessorDiagnostic {
                kind: Some(crate::common::error::WarningKind::Cpp),
                file: self.current_file(),
                line: line_num,
                col,
                message: format!("'{}' file not found", filename),
            });
            return None;
        };
        match read_embed_bounded(&resolved, params.offset.unwrap_or(0), params.limit) {
            Ok(b) => Some(b),
            Err(error) => {
                let message = if error.kind() == std::io::ErrorKind::NotFound {
                    format!("'{}' file not found", filename)
                } else {
                    format!("unable to read embedded file '{}': {}", filename, error)
                };
                self.errors.push(super::pipeline::PreprocessorDiagnostic {
                    kind: Some(crate::common::error::WarningKind::Cpp),
                    file: self.current_file(),
                    line: line_num,
                    col,
                    message,
                });
                None
            }
        }
    }

    /// Shared byte-list builder. `read_embed_bounded` has already applied
    /// clang::offset(N) and limit(N); prefix/suffix/if_empty are applied here
    /// per C23 6.10.15.
    fn expand_embed_bytes(&self, bytes: &[u8], params: EmbedParams) -> Option<String> {
        let take = params.limit.map_or(bytes.len(), |n| n.min(bytes.len()));
        if take == 0 {
            // Empty resource (or limit(0)): the if_empty token sequence,
            // which may itself be empty.
            return Some(params.if_empty.unwrap_or_default());
        }
        let prefix_len = params.prefix.as_deref().map_or(0, str::len);
        let suffix_len = params.suffix.as_deref().map_or(0, str::len);
        // Upper bound: 3 digits + ", " per byte.
        let mut out = String::with_capacity(prefix_len + suffix_len + take * 5);
        if let Some(p) = &params.prefix {
            out.push_str(p);
        }
        let mut first = true;
        for &b in &bytes[..take] {
            if !first {
                out.push_str(", ");
            }
            first = false;
            push_u8_decimal(&mut out, b);
        }
        if let Some(sfx) = &params.suffix {
            out.push_str(sfx);
        }
        Some(out)
    }

    /// C23 `__has_embed`: probe without emitting tokens. Unsupported
    /// parameters yield NOT_FOUND silently (feature detection); genuine
    /// syntax errors diagnose and also yield NOT_FOUND.
    pub(super) fn probe_embed(&mut self, rest: &str, diag_line: usize) -> EmbedResult {
        let spec = match self.parse_embed_spec(rest) {
            Ok(s) => s,
            // Unsupported/vendor parameters and non-parameter garbage are
            // the feature-detection channel of __has_embed: silently
            // NOT_FOUND (C23 6.10.15). Malformed syntax diagnoses.
            Err(EmbedSpecError::UnknownParam(_))
            | Err(EmbedSpecError::DuplicateParam(_))
            | Err(EmbedSpecError::TrailingGarbage(_)) => return EmbedResult::NotFound,
            Err(e) => {
                self.embed_diagnose_spec_error(&e, diag_line, 0);
                return EmbedResult::NotFound;
            }
        };
        let (filename, is_system, params, remainder) = spec;
        if !remainder.trim().is_empty() {
            // Unparseable tail: feature-detection channel stays silent.
            return EmbedResult::NotFound;
        }
        if filename.is_empty() {
            self.errors.push(super::pipeline::PreprocessorDiagnostic {
                kind: Some(crate::common::error::WarningKind::Cpp),
                file: self.current_file(),
                line: diag_line,
                col: 0,
                message: "empty filename".to_string(),
            });
            return EmbedResult::NotFound;
        }
        let Some(resolved) = self.resolve_include_path(&filename, is_system) else {
            return EmbedResult::NotFound;
        };
        if params.limit == Some(0) {
            return EmbedResult::Empty;
        }
        match std::fs::metadata(&resolved) {
            // Directories are not embeddable resources: only regular files
            // report Found/Empty (consistent with the #embed read path,
            // where reading a directory fails).
            Ok(md) if !md.file_type().is_file() => EmbedResult::NotFound,
            Ok(md) if md.len() <= params.offset.unwrap_or(0) as u64 => EmbedResult::Empty,
            Ok(_) => EmbedResult::Found,
            Err(_) => EmbedResult::NotFound,
        }
    }

    /// GCC keeps the first duplicate within each category. A directory that
    /// is also a system directory is ignored in `-I`; system and after
    /// directories are then deduplicated in their effective search order.
    /// The raw quote chain first drops a duplicate at its bracket join; only
    /// then are duplicate quote entries and system directories removed. This
    /// order matters when the same -iquote appears twice. Directory identity
    /// is canonicalized only for deduplication, never for opening a header.
    fn include_chain(&self) -> &IncludeSearchChain {
        self.include_search_chain.get_or_init(|| {
            use crate::common::fx_hash::FxHashSet;
            let id = |path: &PathBuf| {
                std::fs::canonicalize(path).unwrap_or_else(|_| make_absolute(path))
            };
            let systems: Vec<&PathBuf> = self
                .isystem_include_paths
                .iter()
                .chain(self.system_include_paths.iter())
                .chain(self.after_include_paths.iter())
                .collect();
            let system_ids: FxHashSet<PathBuf> = systems.iter().map(|p| id(p)).collect();
            let mut seen = FxHashSet::default();
            let mut bracket = Vec::new();
            for path in &self.include_paths {
                let key = id(path);
                if !system_ids.contains(&key) && seen.insert(key) {
                    bracket.push(path.clone());
                }
            }
            for path in systems {
                if seen.insert(id(path)) {
                    bracket.push(path.clone());
                }
            }
            let mut raw_quote: Vec<&PathBuf> = self.quote_include_paths.iter().collect();
            if let (Some(last), Some(first)) = (raw_quote.last(), bracket.first()) {
                if id(last) == id(first) {
                    raw_quote.pop();
                }
            }
            let mut quote_seen = FxHashSet::default();
            let mut quote = Vec::new();
            for path in raw_quote {
                let key = id(path);
                if !system_ids.contains(&key) && quote_seen.insert(key) {
                    quote.push(path.clone());
                }
            }
            let bracket_start = quote.len();
            quote.extend(bracket);
            IncludeSearchChain {
                dirs: quote,
                bracket_start,
            }
        })
    }

    /// Search after the directory which actually opened the current file.
    /// A primary/absolute/parent-directory include has no search-chain slot,
    /// so it starts at the beginning of the quote-plus-bracket chain. Unlike
    /// `#include`, GCC's `#include_next` treats angle and quote forms alike.
    pub(super) fn resolve_include_next_path(
        &self,
        include_path: &str,
    ) -> Option<IncludeResolution> {
        let direct = Path::new(include_path);
        if direct.is_absolute() && direct.is_file() {
            return Some(IncludeResolution {
                path: make_absolute(direct),
                origin: None,
            });
        }
        let start = self
            .include_origins
            .last()
            .copied()
            .flatten()
            .map_or(0, |i| i + 1);
        self.search_chain_from(include_path, start)
    }

    fn search_chain_from(&self, include_path: &str, start: usize) -> Option<IncludeResolution> {
        for (i, dir) in self.include_chain().dirs.iter().enumerate().skip(start) {
            let candidate = dir.join(include_path);
            if candidate.is_file() {
                return Some(IncludeResolution {
                    path: make_absolute(&candidate),
                    origin: Some(i),
                });
            }
        }
        None
    }

    /// After CWD, -include searches the configured chain, not the main
    /// source's directory. Preserve the matching slot for nested include_next.
    pub(crate) fn resolve_force_include_with_origin(
        &self,
        include_path: &str,
    ) -> Option<IncludeResolution> {
        self.search_chain_from(include_path, 0)
    }

    /// Resolve an include path to an actual file path.
    /// For "file.h": search current dir, then -I paths, then system paths.
    /// For <file.h>: search -I paths, then system paths.
    ///
    /// Returns the path WITHOUT resolving symlinks, matching GCC behavior.
    /// This ensures that `#include "..."` searches relative to the directory
    /// where the including file was found (through symlinks), not the target.
    ///
    /// Uses a cache to avoid repeated filesystem probing for the same include
    /// path from the same context. The cache key includes the current directory
    /// for quoted includes (since resolution depends on it).
    pub fn resolve_include_path(&mut self, include_path: &str, is_system: bool) -> Option<PathBuf> {
        self.resolve_include_with_origin(include_path, is_system)
            .map(|r| r.path)
    }

    pub(crate) fn resolve_include_with_origin(
        &mut self,
        include_path: &str,
        is_system: bool,
    ) -> Option<IncludeResolution> {
        // The current directory affects quoted lookup; the search-chain slot
        // does not, because it matters only for a later include_next.
        let current_dir_key = if !is_system {
            self.include_stack
                .last()
                .and_then(|f| f.parent().map(|p| p.to_path_buf()))
                .unwrap_or_default()
        } else {
            PathBuf::new()
        };
        let cache_key = (include_path.to_string(), is_system, current_dir_key);
        if let Some(cached) = self.include_resolve_cache.get(&cache_key) {
            return cached.clone();
        }
        let result = self.resolve_include_path_uncached(include_path, is_system);
        self.include_resolve_cache.insert(cache_key, result.clone());
        result
    }

    /// Record a successfully resolved include for make-dependency output
    /// (-MD/-MMD).  First occurrence wins (GCC lists each file once, even
    /// when guard-less includes reprocess the content); the bool is the
    /// system-directory verdict consumed by the -MMD/-MM filter.
    pub(super) fn record_dep_file(&mut self, path: PathBuf, system_dir: bool) {
        if self.dep_seen.insert(path.clone()) {
            self.dep_files.push((path, system_dir));
        }
    }

    /// True when `path` lives in a SYSTEM directory (-isystem, the default
    /// system search paths including bundled headers, or -idirafter). GCC's
    /// -MMD/-MM dependency filter is directory-based, and the
    /// verdict must follow the FILE's location — not the directive's
    /// `<>`/`""` spelling and not the search step that matched: a quoted
    /// include resolved next to an including file that itself sits in a
    /// system directory IS a system header (`/usr/include/x.h` including
    /// `"y.h"` from the same directory), which neither spelling- nor
    /// step-based verdicts get right.
    pub(super) fn is_system_directory(&self, path: &Path) -> bool {
        for dir in self
            .isystem_include_paths
            .iter()
            .chain(self.system_include_paths.iter())
            .chain(self.after_include_paths.iter())
        {
            if path.starts_with(dir) {
                return true;
            }
        }
        false
    }

    /// Resolve an include AND record it for dependency output: the entry
    /// point for `#include` / `#include_next`, i.e. files actually opened.
    /// `__has_include` probes must keep using the plain resolver — GCC
    /// does not list probed-but-not-included headers in deps.
    pub(super) fn resolve_and_record_include_path(
        &mut self,
        include_path: &str,
        is_system: bool,
    ) -> Option<PathBuf> {
        let resolved = self.resolve_include_path(include_path, is_system)?;
        let system_dir = self.is_system_directory(&resolved);
        self.record_dep_file(resolved.clone(), system_dir);
        Some(resolved)
    }

    /// Uncached lookup: return the exact search slot as well as the path.
    fn resolve_include_path_uncached(
        &self,
        include_path: &str,
        is_system: bool,
    ) -> Option<IncludeResolution> {
        let direct = Path::new(include_path);
        if direct.is_absolute() && direct.is_file() {
            return Some(IncludeResolution {
                path: make_absolute(direct),
                origin: None,
            });
        }

        // Preserve the compiler-reserved intrinsic-header override.
        if is_system && is_bundled_x86_intrinsic_header(include_path) {
            if let Some(bundled) = Preprocessor::bundled_include_dir() {
                if self
                    .system_include_paths
                    .iter()
                    .any(|path| path == &bundled)
                {
                    let candidate = bundled.join(include_path);
                    if candidate.is_file() {
                        let origin = self
                            .include_chain()
                            .dirs
                            .iter()
                            .position(|dir| *dir == bundled);
                        return Some(IncludeResolution {
                            path: make_absolute(&candidate),
                            origin,
                        });
                    }
                }
            }
        }

        if !is_system {
            if let Some(current_dir) = self.include_stack.last().and_then(|f| f.parent()) {
                let candidate = current_dir.join(include_path);
                if candidate.is_file() {
                    return Some(IncludeResolution {
                        path: make_absolute(&candidate),
                        origin: None,
                    });
                }
            }
            if !self.filename.is_empty() {
                if let Some(parent) = Path::new(&self.filename).parent() {
                    let candidate = parent.join(include_path);
                    if candidate.is_file() {
                        return Some(IncludeResolution {
                            path: make_absolute(&candidate),
                            origin: None,
                        });
                    }
                }
            }
        }

        let chain = self.include_chain();
        // GCC falls back to the quote chain for an angle include if no
        // existing bracket-search directory remains (e.g. -nostdinc -iquote).
        let bracket_exists = chain.dirs[chain.bracket_start..].iter().any(|p| p.is_dir());
        let start = if is_system && bracket_exists {
            chain.bracket_start
        } else {
            0
        };
        for (i, dir) in chain.dirs.iter().enumerate().skip(start) {
            let candidate = dir.join(include_path);
            if candidate.is_file() {
                return Some(IncludeResolution {
                    path: make_absolute(&candidate),
                    origin: Some(i),
                });
            }
        }
        None
    }

    /// Define `va_start` the way the dialect spells it.
    ///
    /// C23 (N2975) made the second parameter optional, and a variadic function
    /// may now have no named parameter at all (`void f(...)`), so `va_start(ap)`
    /// has to work there.  Up to C17 the macro has exactly two parameters and
    /// GCC's `<stdarg.h>` rejects the one-argument form in `gnu17` as well as
    /// `c17` ("macro \"va_start\" requires 2 arguments, but only 1 given"), so a
    /// one-argument call in a pre-C23 dialect is a portability bug that this
    /// compiler must report rather than quietly accept.
    ///
    /// The second argument is not evaluated in any dialect and
    /// `__builtin_va_start`'s lowering reads only `args.first()`, so the two
    /// forms differ in what they accept, never in what they generate.
    fn define_va_start(&mut self) {
        let one_argument = crate::common::dialect::Dialect::new(
            super::utils::c23_dialect(),
            super::utils::gnu_dialect(),
        )
        .va_start_one_argument();
        let (params, is_variadic) = if one_argument {
            (vec!["ap".to_string()], true)
        } else {
            (vec!["ap".to_string(), "last".to_string()], false)
        };
        self.macros.define(MacroDef {
            paste_origins: Default::default(),
            name: "va_start".to_string(),
            is_function_like: true,
            params,
            is_variadic,
            has_named_variadic: false,
            // `last` is intentionally unread: the ABI derives the argument area
            // from the named parameters, and `__builtin_va_start` ignores it.
            body: "__builtin_va_start(ap)".to_string(),
        });
    }

    /// Inject compiler-builtin macros for well-known standard headers.
    /// These are always injected regardless of whether the real header is found,
    /// because they expand to compiler builtins (`__builtin_*`) that only our
    /// compiler understands.
    fn inject_builtin_macros_for_header(&mut self, header: &str) {
        match header {
            "stdbool.h" => {
                // Define true/false macros only when stdbool.h is explicitly included
                crate::frontend::preprocessor::builtin_macros::define_stdbool_true_false(
                    &mut self.macros,
                );
            }
            "complex.h" => {
                // C99 <complex.h> support - define standard complex macros
                self.macros
                    .define(parse_define("complex _Complex").expect("static define"));
                self.macros.define(
                    parse_define("_Complex_I (__extension__ 1.0fi)").expect("static define"),
                );
                self.macros
                    .define(parse_define("I _Complex_I").expect("static define"));
                self.macros
                    .define(parse_define("__STDC_IEC_559_COMPLEX__ 1").expect("static define"));
            }
            "stdarg.h" => {
                // Define va_start/va_arg/va_end/va_copy as macros expanding to builtins.
                // These are always needed because they expand to __builtin_* forms.
                // Note: va_list / __gnuc_va_list / __builtin_va_list typedefs are NOT
                // injected as text here. The parser pre-registers them as type names
                // (parse.rs), sema seeds them in type_context.rs, and the IR lowerer
                // provides the target-specific ABI types (types_seed.rs). Injecting
                // typedef text via pending_injections would break if stdarg.h is included
                // from within a nested header, since the injected text gets emitted at
                // the include boundary -- potentially in the middle of an initializer.
                self.define_va_start();
                self.macros.define(MacroDef {
                    paste_origins: Default::default(),
                    name: "va_end".to_string(),
                    is_function_like: true,
                    params: vec!["ap".to_string()],
                    is_variadic: false,
                    has_named_variadic: false,
                    body: "__builtin_va_end(ap)".to_string(),
                });
                self.macros.define(MacroDef {
                    paste_origins: Default::default(),
                    name: "va_copy".to_string(),
                    is_function_like: true,
                    params: vec!["dest".to_string(), "src".to_string()],
                    is_variadic: false,
                    has_named_variadic: false,
                    body: "__builtin_va_copy(dest,src)".to_string(),
                });
                // va_arg is special syntax: __builtin_va_arg(ap, type)
                // It's handled by the parser as a special built-in, so we define
                // the macro to expand to __builtin_va_arg which the lexer recognizes.
                self.macros.define(MacroDef {
                    paste_origins: Default::default(),
                    name: "va_arg".to_string(),
                    is_function_like: true,
                    params: vec!["ap".to_string(), "type".to_string()],
                    is_variadic: false,
                    has_named_variadic: false,
                    body: "__builtin_va_arg(ap,type)".to_string(),
                });
                // __gnuc_va_list is also handled natively by the parser/sema/lowerer
                // (see comment above about not injecting typedef text).
            }
            "stdcountof.h" => {
                self.macros.define(MacroDef {
                    paste_origins: Default::default(),
                    name: "countof".to_string(),
                    is_function_like: false,
                    params: Vec::new(),
                    is_variadic: false,
                    has_named_variadic: false,
                    body: "_Countof".to_string(),
                });
            }
            "stdckdint.h" => {
                self.macros.define(MacroDef {
                    paste_origins: Default::default(),
                    name: "__STDC_VERSION_STDCKDINT_H__".to_string(),
                    is_function_like: false,
                    params: Vec::new(),
                    is_variadic: false,
                    has_named_variadic: false,
                    body: "202311L".to_string(),
                });
                for (name, builtin) in [
                    ("ckd_add", "__builtin_add_overflow"),
                    ("ckd_sub", "__builtin_sub_overflow"),
                    ("ckd_mul", "__builtin_mul_overflow"),
                ] {
                    self.macros.define(MacroDef {
                        paste_origins: Default::default(),
                        name: name.to_string(),
                        is_function_like: true,
                        params: vec!["r".to_string(), "a".to_string(), "b".to_string()],
                        is_variadic: false,
                        has_named_variadic: false,
                        body: format!("((_Bool){builtin}((a), (b), (r)))"),
                    });
                }
            }
            "stdbit.h" => {
                for (name, body) in [
                    ("__STDC_VERSION_STDBIT_H__", "202311L"),
                    ("__STDC_ENDIAN_LITTLE__", "1234"),
                    ("__STDC_ENDIAN_BIG__", "4321"),
                    ("__STDC_ENDIAN_NATIVE__", "__BYTE_ORDER__"),
                ] {
                    self.macros.define(MacroDef {
                        paste_origins: Default::default(),
                        name: name.to_string(),
                        is_function_like: false,
                        params: Vec::new(),
                        is_variadic: false,
                        has_named_variadic: false,
                        body: body.to_string(),
                    });
                }
                for base in [
                    "stdc_leading_zeros",
                    "stdc_leading_ones",
                    "stdc_trailing_zeros",
                    "stdc_trailing_ones",
                    "stdc_first_leading_zero",
                    "stdc_first_leading_one",
                    "stdc_first_trailing_zero",
                    "stdc_first_trailing_one",
                    "stdc_count_zeros",
                    "stdc_count_ones",
                    "stdc_has_single_bit",
                    "stdc_bit_width",
                    "stdc_bit_floor",
                    "stdc_bit_ceil",
                ] {
                    self.macros.define(MacroDef {
                        paste_origins: Default::default(),
                        name: base.to_string(),
                        is_function_like: true,
                        params: vec!["x".to_string()],
                        is_variadic: false,
                        has_named_variadic: false,
                        body: format!("__builtin_{base}(x)"),
                    });
                }
                for base in ["stdc_rotate_left", "stdc_rotate_right"] {
                    self.macros.define(MacroDef {
                        paste_origins: Default::default(),
                        name: base.to_string(),
                        is_function_like: true,
                        params: vec!["x".to_string(), "c".to_string()],
                        is_variadic: false,
                        has_named_variadic: false,
                        body: format!("__builtin_{base}((x), (c))"),
                    });
                }
            }
            _ => {}
        }
    }

    /// Inject fallback type definitions and extern declarations for standard
    /// headers. Only called when no real header file was found, to provide
    /// minimal definitions so compilation can proceed. When the project provides
    /// its own headers (e.g., dietlibc, musl), these are NOT injected to avoid
    /// conflicting type definitions.
    fn inject_fallback_declarations_for_header(&mut self, header: &str) {
        match header {
            "stdio.h" => {
                // FILE type and standard streams (fallback only)
                self.pending_injections
                    .push("typedef struct _IO_FILE FILE;\n".to_string());
                self.pending_injections
                    .push("extern FILE *stdin;\n".to_string());
                self.pending_injections
                    .push("extern FILE *stdout;\n".to_string());
                self.pending_injections
                    .push("extern FILE *stderr;\n".to_string());
            }
            "errno.h" => {
                // errno is typically a macro expanding to (*__errno_location())
                // but for our purposes, treat it as an extern int
                self.pending_injections
                    .push("extern int errno;\n".to_string());
            }
            "complex.h" => {
                // Declare complex math functions (fallback only)
                self.pending_injections.push(
                    concat!(
                        "double creal(double _Complex __z);\n",
                        "float crealf(float _Complex __z);\n",
                        "long double creall(long double _Complex __z);\n",
                        "double cimag(double _Complex __z);\n",
                        "float cimagf(float _Complex __z);\n",
                        "long double cimagl(long double _Complex __z);\n",
                        "double _Complex conj(double _Complex __z);\n",
                        "float _Complex conjf(float _Complex __z);\n",
                        "long double _Complex conjl(long double _Complex __z);\n",
                        "double cabs(double _Complex __z);\n",
                        "float cabsf(float _Complex __z);\n",
                        "double carg(double _Complex __z);\n",
                        "float cargf(float _Complex __z);\n",
                    )
                    .to_string(),
                );
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod include_guard_detection_tests {
    use super::detect_include_guard;

    #[test]
    fn recognizes_exact_guard_keywords_and_comment_separators() {
        assert_eq!(
            detect_include_guard(
                "#ifndef/**/HEADER_GUARD\n#define/**/HEADER_GUARD\nint value;\n#endif\n"
            ),
            Some("HEADER_GUARD".to_string())
        );
    }

    #[test]
    fn rejects_directive_name_prefixes_as_guard_syntax() {
        for source in [
            "#ifndefHEADER_GUARD\n#define HEADER_GUARD\n#error first\n#endif\n",
            "#ifndef HEADER_GUARD\n#defineHEADER_GUARD\n#error first\n#endif\n",
            "#ifndef HEADER_GUARD\n#define HEADER_GUARD\n#ifnot 1\n#endif\n#endif\n",
        ] {
            assert_eq!(detect_include_guard(source), None, "source: {source:?}");
        }
    }

    #[test]
    fn prefix_directives_do_not_hide_diagnostics_on_repeated_includes() {
        use super::Preprocessor;

        let dir = std::env::temp_dir().join(format!(
            "lccc_include_guard_prefix_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock before epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp include directory");
        let header = dir.join("prefix.h");
        std::fs::write(
            &header,
            "#ifndefHEADER_GUARD\n#defineHEADER_GUARD\n#error repeated\n#endif\n",
        )
        .expect("write malformed guard fixture");

        let mut preprocessor = Preprocessor::new();
        preprocessor.add_include_path(dir.to_str().expect("UTF-8 temp path"));
        preprocessor.set_filename(dir.join("main.c").to_str().expect("UTF-8 main path"));
        preprocessor
            .preprocess("#define HEADER_GUARD 1\n#include \"prefix.h\"\n#include \"prefix.h\"\n");
        assert_eq!(
            preprocessor.errors().len(),
            2,
            "a malformed directive prefix must not be cached as an include guard"
        );
        std::fs::remove_dir_all(dir).expect("remove temp include directory");
    }
}

#[cfg(test)]
mod intrinsic_include_tests {
    use super::*;

    #[test]
    fn clearing_default_paths_invalidates_cached_resolutions() {
        let mut preprocessor = Preprocessor::new();
        assert!(
            preprocessor
                .resolve_include_path("immintrin.h", true)
                .is_some()
        );
        preprocessor.clear_default_include_paths();
        assert!(
            preprocessor
                .resolve_include_path("immintrin.h", true)
                .is_none()
        );
    }

    #[test]
    fn system_intrinsics_prefer_bundled_headers_over_user_i_path() {
        let bundled = Preprocessor::bundled_include_dir()
            .expect("test tree must contain bundled intrinsic headers");
        let expected = std::fs::canonicalize(bundled.join("immintrin.h"))
            .expect("bundled immintrin.h must exist");

        let unique = format!(
            "lccc_fake_intrin_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock before epoch")
                .as_nanos()
        );
        let fake_dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&fake_dir).expect("create fake include directory");
        std::fs::write(fake_dir.join("immintrin.h"), "#error wrong header\n")
            .expect("write fake immintrin.h");

        let mut preprocessor = Preprocessor::new();
        preprocessor.add_include_path(fake_dir.to_str().expect("utf8 temp path"));
        let resolved = preprocessor
            .resolve_include_path("immintrin.h", true)
            .expect("resolve compiler intrinsic header");
        assert_eq!(
            std::fs::canonicalize(resolved).expect("canonical resolved header"),
            expected,
            "compiler-reserved intrinsic headers must not be shadowed by -I GCC paths"
        );

        std::fs::remove_dir_all(fake_dir).expect("remove fake include directory");
    }
}

#[cfg(test)]
mod embed_unit_tests {
    use super::{parse_embed_int, read_embed_bounded};

    #[test]
    fn embed_int_radices_and_suffixes() {
        assert_eq!(parse_embed_int("0"), Some(0));
        assert_eq!(parse_embed_int("255"), Some(255));
        assert_eq!(parse_embed_int("0x10"), Some(16));
        assert_eq!(parse_embed_int("0XFF"), Some(255));
        assert_eq!(parse_embed_int("0b101"), Some(5));
        assert_eq!(parse_embed_int("010"), Some(8));
        assert_eq!(parse_embed_int("12u"), Some(12));
        assert_eq!(parse_embed_int("12UL"), Some(12));
        assert_eq!(parse_embed_int(" 12 \t"), Some(12));
        assert_eq!(parse_embed_int("u64"), None); // not a pp-number
    }

    #[test]
    fn embed_int_rejects_malformed() {
        assert_eq!(parse_embed_int(""), None);
        assert_eq!(parse_embed_int("1 + 2"), None); // not a single pp-number
        assert_eq!(parse_embed_int("0x"), None);
        assert_eq!(parse_embed_int("-1"), None); // limit is non-negative
        assert_eq!(parse_embed_int("09"), None); // invalid octal digit
        assert_eq!(parse_embed_int("12abc"), None);
        assert_eq!(parse_embed_int("18446744073709551616"), None); // u64 overflow
        assert_eq!(parse_embed_int("18446744073709551615"), Some(u64::MAX));
        // Adversarial but WELL-FORMED values: u64::MAX and 1 TiB parse
        // successfully by design; the safety contract is that
        // read_embed_bounded clamps the allocation to the real file size
        // (pinned by the deep-nesting gate's embed crash class and the
        // edg_embed_adversarial_limit regression fixture).
    }

    #[test]
    fn embed_int_char_literals() {
        assert_eq!(parse_embed_int("'A'"), Some(65));
        assert_eq!(parse_embed_int("'*'"), Some(42));
        assert_eq!(parse_embed_int("'\\n'"), Some(10));
        assert_eq!(parse_embed_int("'\\''"), Some(0x27));
        assert_eq!(parse_embed_int("'\\\\'"), Some(0x5c));
        assert_eq!(parse_embed_int("'\\x41'"), Some(65));
        assert_eq!(parse_embed_int("'\\101'"), Some(65));
        assert_eq!(parse_embed_int("'\\0'"), Some(0));
        assert_eq!(parse_embed_int("''"), None);
        assert_eq!(parse_embed_int("'ab'"), None); // multichar not a pp-number
        assert_eq!(parse_embed_int("'"), None);
    }

    #[test]
    fn embed_bounded_read_slices() {
        let dir = std::env::temp_dir().join(format!("lccc_embed_ut_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("resource.bin");
        let data: Vec<u8> = (0..=255u8).cycle().take(10_000).collect();
        std::fs::write(&path, &data).unwrap();

        // Unbounded: from offset zero through EOF.
        assert_eq!(read_embed_bounded(&path, 0, None).unwrap(), data);
        // A limit reads only the requested prefix.
        assert_eq!(read_embed_bounded(&path, 0, Some(4)).unwrap(), data[..4]);
        // Offset and limit select only the bytes that expansion emits.
        assert_eq!(
            read_embed_bounded(&path, 250, Some(16)).unwrap(),
            data[250..266]
        );
        // An offset past EOF returns no bytes, even when adding the limit
        // would overflow usize. It must not fall back to reading the file.
        assert!(
            read_embed_bounded(&path, usize::MAX, Some(1))
                .unwrap()
                .is_empty()
        );
        // Offset+limit beyond EOF truncates to the available suffix.
        assert_eq!(
            read_embed_bounded(&path, 9_998, Some(16)).unwrap(),
            data[9_998..]
        );
        assert_eq!(
            read_embed_bounded(&path, 9_998, None).unwrap(),
            data[9_998..]
        );

        // A large sparse prefix must not be materialized when only its final
        // byte is selected. This also catches the old saturating
        // `offset + limit` path, which returned the entire prefix.
        use std::io::{Seek, SeekFrom, Write};
        let sparse_path = dir.join("sparse.bin");
        let mut sparse = std::fs::File::create(&sparse_path).unwrap();
        let sparse_len = 8 * 1024 * 1024u64;
        sparse.set_len(sparse_len).unwrap();
        sparse.seek(SeekFrom::Start(sparse_len - 1)).unwrap();
        sparse.write_all(&[0xa5]).unwrap();
        drop(sparse);
        assert_eq!(
            read_embed_bounded(&sparse_path, (sparse_len - 1) as usize, Some(1)).unwrap(),
            [0xa5]
        );
        assert_eq!(
            read_embed_bounded(&sparse_path, (sparse_len - 1) as usize, None).unwrap(),
            [0xa5]
        );
        // Missing file is an error.
        assert!(read_embed_bounded(&dir.join("nope.bin"), 0, Some(1)).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
