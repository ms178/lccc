//! Macro definitions and expansion logic for the C preprocessor.
//!
//! Supports:
//! - Object-like macros: `#define FOO value`
//! - Function-like macros: `#define MAX(a,b) ((a)>(b)?(a):(b))`
//! - Variadic macros: `#define LOG(fmt, ...) printf(fmt, __VA_ARGS__)`
//! - Stringification: `#param`
//! - Token pasting: `a ## b`
//!
//! Performance: All scanning operates on byte slices (`&[u8]`) to avoid
//! the overhead of `Vec<char>` allocation. Since C preprocessor tokens are
//! ASCII, this is safe and correct. UTF-8 multi-byte sequences in string/char
//! literals are copied verbatim without interpretation.

use std::cell::Cell;

use crate::common::fx_hash::{FxHashMap, FxHashSet};

use super::utils::{
    bytes_to_str, copy_literal_bytes_to_string, hash_token_len, is_digit_separator,
    is_ident_cont_byte, is_ident_start_byte, less_punctuator_len, paste_token_len, pp_token_len,
    ppnumber_end, skip_blanks_and_comments, skip_literal_bytes,
};

/// Check if two adjacent bytes would form an unintended multi-character token
/// when concatenated during macro expansion. Returns true if a separating space
/// is needed to prevent accidental token pasting.
fn would_paste_tokens(last: u8, first: u8) -> bool {
    match (last, first) {
        // -- or -=  or -> from separate sources
        (b'-', b'-') | (b'-', b'=') | (b'-', b'>') => true,
        // ++ or +=
        (b'+', b'+') | (b'+', b'=') => true,
        // << or <= or <:
        (b'<', b'<') | (b'<', b'=') | (b'<', b':') | (b'<', b'%') => true,
        // >> or >=
        (b'>', b'>') | (b'>', b'=') => true,
        // == or ending = followed by =
        (b'=', b'=') => true,
        // != &= |= *= /= ^= %=
        (b'!', b'=')
        | (b'&', b'=')
        | (b'|', b'=')
        | (b'*', b'=')
        | (b'/', b'=')
        | (b'^', b'=')
        | (b'%', b'=') => true,
        // && ||
        (b'&', b'&') | (b'|', b'|') => true,
        // Alternative bracket/brace/hash punctuators. `:%` is conservative:
        // %: followed by %: would otherwise form the single %:%: token.
        (b':', b'>') | (b'%', b'>') | (b'%', b':') | (b':', b'%') => true,
        // ## (token paste)
        (b'#', b'#') => true,
        // / followed by * or / (comment start)
        (b'/', b'*') | (b'/', b'/') => true,
        // . followed by digit (e.g., prevent "1." + "5" pasting weirdly)
        (b'.', b'0'..=b'9') | (b'0'..=b'9', b'.') => true,
        // Identifier/number continuation: letter/digit/_ followed by letter/digit/_
        (a, b) if is_ident_cont_byte(a) && is_ident_cont_byte(b) => true,
        _ => false,
    }
}

#[path = "paste_locations.rs"]
mod paste_locations;
use paste_locations::{PrefixLocation, PrefixOrigins};

/// Represents a macro definition.
#[derive(Debug, Clone)]
pub struct MacroDef {
    /// Sparse spelling provenance for encoding tokens that can be invalid
    /// paste operands in this dialect. Not part of macro expansion semantics.
    pub(crate) paste_origins: PrefixOrigins,
    /// Name of the macro
    pub name: String,
    /// Whether this is a function-like macro
    pub is_function_like: bool,
    /// Parameters for function-like macros
    pub params: Vec<String>,
    /// Whether the macro is variadic (last param is ...)
    pub is_variadic: bool,
    /// Whether the variadic is a named parameter (e.g., `args...` vs `...`).
    /// When true, the last entry in `params` is the variadic param name.
    /// When false, variadic args are accessed via `__VA_ARGS__`.
    pub has_named_variadic: bool,
    /// The replacement body (as raw text)
    pub body: String,
}

impl MacroDef {
    /// Whether two definitions are replacement-list-identical in the sense GCC
    /// uses to keep a repeated `#define` silent: the same preprocessor token
    /// sequence with the same *presence* of separating whitespace between
    /// adjacent tokens.  Extra spaces are ignored (`1   +   2` == `1 + 2`) but
    /// adding or removing separation changes the list (`1+2` != `1 + 2`),
    /// matching GCC's measured behaviour.
    pub fn same_definition(&self, other: &MacroDef) -> bool {
        self.is_function_like == other.is_function_like
            && self.params == other.params
            && self.is_variadic == other.is_variadic
            && self.has_named_variadic == other.has_named_variadic
            && replacement_lists_equal(&self.body, &other.body)
    }
}

/// One preprocessor token slice plus whether whitespace (or a comment)
/// separated it from the previous token.
fn replacement_tokens(body: &str) -> Vec<(&str, bool)> {
    let bytes = body.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut space = false;
    while i < bytes.len() {
        let c = bytes[i];
        if matches!(c, b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c) {
            space = true;
            i += 1;
            continue;
        }
        // Comments are whitespace separators in a replacement list.
        if c == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            space = true;
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if c == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            break;
        }
        let start = i;
        let is_ident_start =
            c.is_ascii_alphabetic() || c == b'_' || c == b'$' || c >= 0x80 || c == b'\\';
        // String/char literal with an encoding prefix stays one token only
        // when the prefix is adjacent to the quote (`u8"x"` vs `u8 "x"`).
        let literal_prefix = |at: usize| -> Option<usize> {
            let rest = &bytes[at..];
            for prefix in [b"u8".as_slice(), b"u", b"U", b"L"] {
                if rest.starts_with(prefix)
                    && rest.len() > prefix.len()
                    && matches!(rest[prefix.len()], b'"' | b'\'')
                {
                    return Some(prefix.len());
                }
            }
            None
        };
        if let Some(prefix_len) = literal_prefix(i) {
            let quote = bytes[i + prefix_len];
            i += prefix_len + 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
        } else if is_ident_start {
            i += 1;
            while i < bytes.len() {
                let b = bytes[i];
                if b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80 {
                    i += 1;
                } else if b == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                } else {
                    break;
                }
            }
        } else if c.is_ascii_digit()
            || (c == b'.' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit())
        {
            i += 1;
            while i < bytes.len() {
                let b = bytes[i];
                if b.is_ascii_alphanumeric()
                    || b == b'_'
                    || b == b'.'
                    || ((b == b'+' || b == b'-')
                        && matches!(bytes[i - 1], b'e' | b'E' | b'p' | b'P'))
                {
                    i += 1;
                } else {
                    break;
                }
            }
        } else if c == b'"' || c == b'\'' {
            let quote = c;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
        } else {
            const PUNCTUATORS: &[&str] = &[
                "%:%:", "<<=", ">>=", "...", "->*", "++", "--", "->", "<<", ">>", "<=", ">=", "==",
                "!=", "&&", "||", "*=", "/=", "+=", "-=", "%=", "&=", "^=", "|=", "##", "::", ".*",
                "<:", ":>", "<%", "%>", "%:",
            ];
            let rest = &body[i..];
            let len = PUNCTUATORS
                .iter()
                .find(|p| rest.starts_with(**p))
                .map(|p| p.len())
                .unwrap_or(1);
            i += len;
        }
        out.push((&body[start..i], space));
        space = false;
    }
    out
}

fn replacement_lists_equal(a: &str, b: &str) -> bool {
    let ta = replacement_tokens(a);
    let tb = replacement_tokens(b);
    ta.len() == tb.len()
        && ta
            .iter()
            .zip(tb.iter())
            .enumerate()
            .all(|(index, ((sa, wa), (sb, wb)))| {
                // Leading whitespace is not significant; between tokens, only
                // whether separation exists matters.
                sa == sb && (index == 0 || wa == wb)
            })
}

/// Marker byte used to "blue paint" tokens that were suppressed due to
/// self-referential macro expansion (C11 §6.10.3.4).  Prefixed to
/// identifiers during rescanning so they are never re-expanded, then
/// stripped from the final output in `expand_line()`.
const BLUE_PAINT_MARKER: u8 = 0x01;
// A synthetic separator preserves preprocessing-token boundaries without
// pretending the source contained whitespace. Rescanning sees a boundary;
// stringification discards it; final token serialization renders a space.
const TOKEN_BOUNDARY: u8 = 0x04;

/// Sentinel markers used to protect text injected by `##` token-paste operations
/// from further parameter substitution in `substitute_params`. The pasted result
/// is wrapped in START..END so that `substitute_params` copies it verbatim.
/// These markers are stripped by `substitute_params` itself and never reach
/// `expand_line`, but `expand_line` strips them defensively as well.
/// Uses 0x02/0x03 to avoid collision with BLUE_PAINT_MARKER (0x01).
const PASTE_PROTECT_START: u8 = 0x02;
const PASTE_PROTECT_END: u8 = 0x03;

/// Strip all blue-paint markers from a string.
/// Used when substituting arguments into ## token paste operations,
/// since the pasted result is a new token that should be rescanned
/// without inheriting blue paint from its operands.
///
/// Returns a `Cow<str>` to avoid allocation when no markers are present
/// (the common case).
fn strip_blue_paint(s: &str) -> std::borrow::Cow<'_, str> {
    normalize_internal_markers(s, false)
}

/// Internal markers are metadata only OUTSIDE preprocessing literal tokens.
/// Raw control bytes are legal literal payloads, including when a literal is
/// stringified or pasted with a placemarker. Preserve those bytes and UTF-8.
/// In final output, discard paint/paste markers and serialize token boundaries;
/// during token paste, discard blue paint only. Allocate only for a real edit.
fn normalize_internal_markers(s: &str, final_output: bool) -> std::borrow::Cow<'_, str> {
    let is_marker = |b: u8| {
        b == BLUE_PAINT_MARKER
            || (final_output
                && matches!(b, PASTE_PROTECT_START | PASTE_PROTECT_END | TOKEN_BOUNDARY))
    };
    // The four markers are 0x01..=0x04, so the "nothing to do" test is a range
    // compare that vectorises, instead of a per-byte closure call. This runs for
    // every expanded line of every translation unit (23.5k times on a 10k-line
    // TU), and the answer is almost always "no markers".
    let hit = if final_output {
        s.as_bytes().iter().any(|&b| b.wrapping_sub(1) < 4)
    } else {
        s.as_bytes().iter().any(|&b| b == BLUE_PAINT_MARKER)
    };
    if !hit {
        return std::borrow::Cow::Borrowed(s);
    }
    let bytes = s.as_bytes();
    let mut result: Option<String> = None;
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if matches!(bytes[i], b'"' | b'\'') && !is_digit_separator(bytes, i) {
            i = skip_literal_bytes(bytes, i, bytes[i]);
        } else if is_marker(bytes[i]) {
            let out = result.get_or_insert_with(|| String::with_capacity(s.len()));
            out.push_str(&s[start..i]);
            if bytes[i] == TOKEN_BOUNDARY {
                out.push(' ');
            }
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    match result {
        Some(mut out) => {
            out.push_str(&s[start..]);
            std::borrow::Cow::Owned(out)
        }
        None => std::borrow::Cow::Borrowed(s),
    }
}

/// Expansion effects must replay in lexical order, including diagnostics
/// between two _Pragma operators on the same source line.
#[derive(Debug, Clone)]
pub(super) enum ExpansionEffect {
    Pragma(String, usize),
    DateTime {
        name: String,
        file: String,
        line: usize,
    },
    /// A macro constraint violation (arity or an invalid token paste).
    /// An invocation whose argument count does not match the definition
    /// (`C11 6.10.3p4`: "the number of arguments shall agree with the number of
    /// parameters", a constraint).  Queued like the other effects so the
    /// pipeline reports it at the invocation's own file and line, with GCC's
    /// wording and severity.
    Error {
        file: String,
        line: usize,
        col: usize,
        message: String,
    },
}

/// A pragma save preserves builtin ownership, not just a replacement list.
#[derive(Debug, Clone)]
pub(super) struct SavedMacroDefinition {
    definition: Option<MacroDef>,
    compiler_owned: bool,
    user_owned: bool,
    suppressed: bool,
}

/// Stores all macro definitions and handles expansion.
#[derive(Debug, Clone)]
pub struct MacroTable {
    macros: FxHashMap<String, MacroDef>,
    pub(super) source_filename: String,
    file_prefix_map: crate::common::path_map::PathPrefixMap,
    /// Counter for the __COUNTER__ built-in macro. Increments on each expansion.
    counter: Cell<usize>,
    /// Per-line __LINE__ resolver: maps a byte offset within the line being
    /// expanded to its physical source line. Set once per processed line by
    /// set_line_resolver().
    line_resolver: std::cell::RefCell<super::text_processing::LineResolver>,
    /// Absolute offset of the line being expanded within the comment-stripped
    /// text. Macro expansion sees byte offsets relative to the line buffer;
    /// resolve_line() adds this base to translate them into the resolver's
    /// absolute coordinate space.
    line_offset_base: Cell<usize>,
    line_column_origin: Cell<usize>,
    paste_input: std::cell::RefCell<PrefixOrigins>,
    paste_output: std::cell::RefCell<PrefixOrigins>,
    /// #line override: (target_line, source_line_at_directive). The stored
    /// base is 1-based (as passed by process_directive); see resolve_line().
    line_override: Cell<Option<(usize, usize)>>,
    /// __LINE__ value pinned while a macro body is being expanded: per C11
    /// §6.10.8, __LINE__ inside a macro body expands to the line of the
    /// INVOCATION, not of the body text.
    line_pinned: Cell<Option<usize>>,
    /// Whether an invocation is being expanded (its arguments or body); only
    /// an outermost invocation consumed source line breaks that must be
    /// re-emitted (see `restore_line_breaks`). Guarded by `InvocationGuard`
    /// to ensure panic safety — see Intel SDM Vol.3 §6.5 exception handling:
    /// leaked state after panic would corrupt subsequent macro expansions.
    in_invocation: Cell<bool>,
    /// Collects names of macros expanded during the current expand_line_reuse() call.
    /// Used by the preprocessor to build macro expansion metadata for diagnostics
    /// ("in expansion of macro 'X'" notes). Wrapped in RefCell because expansion
    /// methods take &self.
    expanded_macros: std::cell::RefCell<Vec<String>>,
    /// Names of macros expanded at least once in this preprocessing run.
    /// Used by -Wunused-macros; kept separately from `expanded_macros`, which
    /// is reset per line and controlled by diagnostic note tracking.
    used_macros: std::cell::RefCell<FxHashSet<String>>,
    /// Whether to track macro expansions (disabled by default for performance;
    /// enabled by the preprocessor for the main expansion pass).
    track_expansions: Cell<bool>,
    /// Assembly preprocessing mode: when true, '$' is NOT treated as an identifier
    /// character during macro expansion. In AT&T assembly syntax, '$' is the
    /// immediate operand prefix (e.g., `$UNIX64_RET_LAST`), not part of the
    /// identifier. Without this, `$FOO` is tokenized as one identifier and the
    /// macro `FOO` is never expanded.
    pub(super) asm_mode: bool,
    /// `_Pragma("...")` operators encountered during macro expansion (C99
    /// §6.10.9). The de-escaped string contents are queued here TOGETHER
    /// WITH the 1-based source line of the operator (resolved at enqueue
    /// time through the current line resolver); the preprocessor pipeline
    /// drains them and executes each as if a `#pragma <content>` directive
    /// had appeared at that point, with diagnostics attributed to that
    /// line (corpus pins exact lines for `#pragma GCC dependency`
    /// reached via `_Pragma`).
    pending_effects: std::cell::RefCell<Vec<ExpansionEffect>>,
    /// The chain of files being preprocessed, innermost last.
    ///
    /// This is the source of truth for two lazily expanded builtins:
    /// `__INCLUDE_LEVEL__` is `len() - 1`, and `__TIMESTAMP__` is the mtime of
    /// the path on top. Both are *lazy*: materialising the timestamp body at
    /// include time costs a `stat` per header -- measured at +16 % preprocessing
    /// time on a 500-header translation unit, for a macro most translation units
    /// never mention -- and formatting a level body per transition allocates on
    /// the include path for the same reason.
    ///
    /// One `PathBuf` per level: `push` clones the path the include resolver
    /// already produced, `pop` drops it. Maintaining the level and the path as
    /// separate fields instead measured *slower* (0.42 us per inclusion),
    /// because `Path`'s `PartialEq` walks components to decide whether the path
    /// changed; a stack needs no comparison at all.
    file_stack: std::cell::RefCell<Vec<std::path::PathBuf>>,
    /// `__TIMESTAMP__` bodies, keyed by physical path (see `file_stack`).
    timestamp_bodies: std::cell::RefCell<FxHashMap<std::path::PathBuf, String>>,
    /// The `__TIMESTAMP__` body when `SOURCE_DATE_EPOCH` fixes it: one value for
    /// the whole translation unit, formatted once on first use.
    sde_timestamp: std::cell::RefCell<Option<String>>,
    /// `__DATE__` and `__TIME__` as a pair, sampled together on first use.
    date_time_bodies: std::cell::RefCell<Option<(String, String)>>,
    /// Set when a `SOURCE_DATE_EPOCH` the compiler rejected was actually
    /// consulted, so the pipeline can diagnose it at the use site rather than at
    /// start-up (GCC does not complain about a malformed value that no macro ever
    /// reads; Clang does, and the permissive timing is the one that cannot fail a
    /// build that used to work).
    sde_invalid: Cell<bool>,
    /// Builtins whose definition *this compiler* supplied (bit set) -- see
    /// `BUILTINS`. Those are the ones a `-dM` dump omits, because both
    /// reference compilers keep them in preprocessor state rather than in the
    /// macro table and therefore never print them (measured on gcc-16 and
    /// clang-23: all eight are absent). A definition the *source* supplied is
    /// listed, again like both oracles (`-D__DATE__="x" -dM -E` prints
    /// `#define __DATE__ "x"`).
    compiler_owned: Cell<u8>,
    /// Builtins the source defined (`-D`, `#define`). A user definition wins
    /// over materialisation and over lazy expansion: `#define __FILE__ "mine"`
    /// must survive an `#include`, which both oracles do and lccc did not (it
    /// re-materialised the header's name inside the header).
    user_owned: Cell<u8>,
    /// Compiler-owned names the source removed with `#undef`.
    ///
    /// This covers both dynamic builtins and the special `__has_*` query
    /// operators. Neither is necessarily a macro-table entry that `#undef` can simply
    /// delete: `__LINE__` and `__COUNTER__` are computed per token, and
    /// `__FILE__`, `__INCLUDE_LEVEL__` and `__TIMESTAMP__` are *re-materialised*
    /// on every file transition. Without this set, `#undef __FILE__` followed by
    /// any `#include` would silently bring the macro back (measured: GCC 16.2
    /// and Clang 23.1.4 both leave all five undefined for the rest of the
    /// translation unit), which is exactly the "did my `#undef` work?" question
    /// that portable code asks in its own feature probes. The same lifetime
    /// rule applies to `__has_*`: after `#undef __has_feature`, both `#ifdef`
    /// and evaluation must stop treating the spelling as a compiler operator.
    suppressed: FxHashSet<String>,
}

/// Every builtin the preprocessor owns a definition for, in bit order, with the
/// one property that differs between them: whether it is *dynamic*.
///
/// A dynamic builtin is recognised by `#ifdef`/`defined()` whether or not it is
/// currently in the table, it can be removed for the rest of the translation unit
/// with `#undef`, and a user `#define` of it wins over the builtin value. The five
/// dynamic ones are the five whose value lccc produces itself (`__FILE__`,
/// `__LINE__`, `__COUNTER__`, `__INCLUDE_LEVEL__`, `__TIMESTAMP__`); the other
/// three are installed once and then behave like ordinary macros.
///
/// One list, both facts. Keeping the dynamic set in a second table is how the two
/// drift apart -- a name added to the ownership list but not to the dynamic one is
/// a silent hole (`-dM` omits it while `#ifdef` does not see it) and nothing
/// fails. Every mask below is derived from this list by the compiler, so none of
/// them can describe something the list does not contain.
const BUILTINS: [(&str, bool); 8] = [
    ("__FILE__", true),
    ("__BASE_FILE__", false),
    ("__DATE__", true),
    ("__TIME__", true),
    ("__LINE__", true),
    ("__COUNTER__", true),
    ("__INCLUDE_LEVEL__", true),
    ("__TIMESTAMP__", true),
];

/// Bits of the entries in [`BUILTINS`] marked dynamic.
const BUILTIN_DYNAMIC_MASK: u8 = {
    let mut mask = 0u8;
    let mut index = 0;
    while index < BUILTINS.len() {
        if BUILTINS[index].1 {
            mask |= 1 << index;
        }
        index += 1;
    }
    mask
};

/// Bit `i` is set when `BUILTINS[i]`'s name is exactly this many bytes long.
///
/// A name whose length has no bits set cannot be a builtin, so the scan below is
/// skipped after one indexed load -- which is what keeps the ownership
/// bookkeeping free on the `#define` path, where every macro in the translation
/// unit passes through here, and on `#ifdef`, where every feature probe does.
const BUILTIN_LEN_MASKS: [u8; 24] = {
    let mut masks = [0u8; 24];
    let mut index = 0;
    while index < BUILTINS.len() {
        let len = BUILTINS[index].0.len();
        assert!(
            len < masks.len(),
            "raise BUILTIN_LEN_MASKS for the new builtin"
        );
        masks[len] |= 1 << index;
        index += 1;
    }
    masks
};

/// Bit for `name` in the ownership and dynamic masks, or `None` for an ordinary
/// macro.
///
/// Only names that share a length with a builtin are compared at all, and those
/// share it with at most two of them, so the cost is one array load for the
/// macros this is called on and at most two `memcmp`s for the odd lookalike.
#[inline]
fn builtin_bit(name: &str) -> Option<u8> {
    let mut pending = *BUILTIN_LEN_MASKS.get(name.len())?;
    while pending != 0 {
        let index = pending.trailing_zeros() as usize;
        pending &= pending - 1;
        if name.as_bytes() == BUILTINS[index].0.as_bytes() {
            return Some(1 << index);
        }
    }
    None
}

/// True when `name` is one of the dynamic builtins.
///
/// Same cost as [`builtin_bit`] -- the dynamic bit and the ownership bits are
/// answerable from one lookup -- rather than a compare against each name in turn.
#[inline]
pub(super) fn is_dynamic_builtin(name: &str) -> bool {
    match builtin_bit(name) {
        Some(bit) => BUILTIN_DYNAMIC_MASK & bit != 0,
        None => false,
    }
}

/// The special preprocessor query operators. They have no MacroDef entry,
/// but GCC and Clang both let `#undef` withdraw them and `#define` replace
/// them. Keep one list so existence, suppression and evaluation cannot drift.
/// `__has_warning` and `__building_module` are LCCC's documented
/// Clang-compatible extensions; GCC does not define them, but LCCC's corpus
/// and the Clang resource headers it consumes require them to remain
/// available. `__building_module` always answers 0: LCCC has no Clang modules.
#[inline]
pub(super) fn is_query_operator(name: &str) -> bool {
    is_gcc_query_operator(name) || matches!(name, "__has_warning" | "__building_module")
}

/// The subset GCC 16.2 itself defines. `__has_warning` and
/// `__building_module` are LCCC's Clang-compatible extensions: they have the
/// same #undef/#define lifetime, but GCC emits no builtin-macro directive
/// warnings for them.
#[inline]
pub(super) fn is_gcc_query_operator(name: &str) -> bool {
    matches!(
        name,
        "__has_builtin"
            | "__has_attribute"
            | "__has_c_attribute"
            | "__has_feature"
            | "__has_extension"
            | "__has_include"
            | "__has_include_next"
            | "__has_embed"
    )
}

impl MacroTable {
    pub fn new() -> Self {
        Self {
            macros: FxHashMap::default(),
            source_filename: "\"<stdin>\"".to_string(),
            file_prefix_map: Default::default(),
            counter: Cell::new(0),
            line_resolver: std::cell::RefCell::new(super::text_processing::LineResolver::Flat(1)),
            line_offset_base: Cell::new(0),
            line_column_origin: Cell::new(0),
            paste_input: Default::default(),
            paste_output: Default::default(),
            line_override: Cell::new(None),
            line_pinned: Cell::new(None),
            in_invocation: Cell::new(false),
            expanded_macros: std::cell::RefCell::new(Vec::new()),
            used_macros: std::cell::RefCell::new(FxHashSet::default()),
            track_expansions: Cell::new(false),
            asm_mode: false,
            pending_effects: std::cell::RefCell::new(Vec::new()),
            suppressed: FxHashSet::default(),
            compiler_owned: Cell::new(0),
            user_owned: Cell::new(0),
            file_stack: std::cell::RefCell::new(Vec::new()),
            timestamp_bodies: std::cell::RefCell::new(FxHashMap::default()),
            sde_timestamp: std::cell::RefCell::new(None),
            date_time_bodies: std::cell::RefCell::new(None),
            sde_invalid: Cell::new(false),
        }
    }

    /// Take the `_Pragma` string contents queued by the last expansion,
    /// each paired with the 1-based source line of its operator.
    pub(super) fn take_pending_effects(&self) -> Vec<ExpansionEffect> {
        std::mem::take(&mut *self.pending_effects.borrow_mut())
    }

    pub(super) fn snapshot_definition(&self, name: &str) -> SavedMacroDefinition {
        SavedMacroDefinition {
            definition: self.macros.get(name).cloned(),
            compiler_owned: self.builtin_is_compiler_owned(name),
            user_owned: self.builtin_is_user_owned(name),
            suppressed: self.builtin_suppressed(name),
        }
    }

    pub(super) fn restore_definition(&mut self, name: &str, saved: SavedMacroDefinition) {
        match saved.definition {
            Some(mut definition) => {
                // A compiler __FILE__ is a use-site builtin, not the path at push.
                if name == "__FILE__" && saved.compiler_owned {
                    definition.body.clone_from(&self.source_filename);
                }
                self.macros.insert(name.to_string(), definition);
            }
            None => {
                self.macros.remove(name);
            }
        }
        if let Some(bit) = builtin_bit(name) {
            self.compiler_owned.set(
                (self.compiler_owned.get() & !bit) | if saved.compiler_owned { bit } else { 0 },
            );
            self.user_owned
                .set((self.user_owned.get() & !bit) | if saved.user_owned { bit } else { 0 });
        }
        // Query operators have no ownership bit, but their suppressed state
        // is still part of the definition snapshot.
        if saved.suppressed {
            self.suppressed.insert(name.to_string());
        } else {
            self.suppressed.remove(name);
        }
    }

    /// Define a new macro.
    ///
    /// A definition of a dynamic builtin cancels an earlier `#undef` of it: the
    /// user has taken ownership of the name, so the preprocessor must stop
    /// substituting its own value (GCC 16.2: `#undef __LINE__` then
    /// `#define __LINE__ 42` makes every later `__LINE__` expand to 42).
    pub fn define(&mut self, def: MacroDef) {
        if let Some(bit) = builtin_bit(&def.name) {
            self.user_owned.set(self.user_owned.get() | bit);
            self.compiler_owned.set(self.compiler_owned.get() & !bit);
        }
        if is_dynamic_builtin(&def.name) || is_query_operator(&def.name) {
            self.suppressed.remove(&def.name);
        }
        self.macros.insert(def.name.clone(), def);
    }

    /// Undefine a macro.
    ///
    /// For a dynamic builtin or query operator this also records the removal
    /// so that later file transitions cannot re-materialise it (see `suppressed`).
    pub fn undefine(&mut self, name: &str) {
        self.macros.remove(name);
        if let Some(bit) = builtin_bit(name) {
            // Neither the compiler's definition nor the source's survives.
            self.compiler_owned.set(self.compiler_owned.get() & !bit);
            self.user_owned.set(self.user_owned.get() & !bit);
        }
        if is_dynamic_builtin(name) || is_query_operator(name) {
            self.suppressed.insert(name.to_string());
        }
    }

    /// Whether the definition of `name` in the table (if any) was supplied by
    /// this compiler rather than by the source.
    #[inline]
    pub(super) fn builtin_is_compiler_owned(&self, name: &str) -> bool {
        match builtin_bit(name) {
            Some(bit) => self.compiler_owned.get() & bit != 0,
            None => false,
        }
    }

    /// Whether the source has taken ownership of the builtin `name`.
    #[inline]
    fn builtin_is_user_owned(&self, name: &str) -> bool {
        match builtin_bit(name) {
            Some(bit) => self.user_owned.get() & bit != 0,
            None => false,
        }
    }

    /// Whether a compiler-owned `name` is currently suppressed by `#undef`.
    #[inline]
    pub(super) fn builtin_suppressed(&self, name: &str) -> bool {
        !self.suppressed.is_empty() && self.suppressed.contains(name)
    }

    /// Whether `name` should expand to the preprocessor-computed value right
    /// now: it is a dynamic builtin, the source has not `#undef`ed it, and the
    /// table does not hold a user definition of that name.
    ///
    /// The table check comes last so the common case (a token that is not a
    /// builtin at all) costs five short comparisons.
    #[inline]
    pub(super) fn builtin_expands(&self, name: &str) -> bool {
        is_dynamic_builtin(name)
            && !self.builtin_suppressed(name)
            && !self.macros.contains_key(name)
    }

    /// Check if a macro is defined.
    pub fn is_defined(&self, name: &str) -> bool {
        (is_dynamic_builtin(name) && !self.builtin_suppressed(name))
            || self.macros.contains_key(name)
            // Special preprocessor operators are visible to #ifdef until
            // #undef withdraws them. A user definition is an ordinary macro
            // and is already covered by the table lookup above.
            || (is_query_operator(name) && !self.builtin_suppressed(name))
    }

    /// Whether `name` currently denotes a compiler-owned query operator.
    /// A user macro of the same spelling wins in both #if and code lines;
    /// `#undef` suppresses the operator until a new definition takes ownership
    /// or `pop_macro` restores a snapshot taken while it was still active.
    #[inline]
    pub(super) fn query_operator_active(&self, name: &str) -> bool {
        is_query_operator(name) && !self.builtin_suppressed(name) && !self.macros.contains_key(name)
    }

    /// Query operators whose operand must reach the resolver as the RAW token
    /// sequence the programmer wrote (or a macro replacement produced), not as
    /// the result of eagerly expanding every identifier inside the parentheses.
    ///
    /// The resolver owns the operator-specific operand rule: GCC's feature /
    /// builtin / attribute queries macro-expand the operand themselves, while
    /// Clang's `__building_module` and `__has_warning` do not. Expanding the
    /// whole code line first destroyed that distinction (`__building_module(M)`
    /// with `#define M foo bar` became a stray-token error instead of 0, and
    /// `__has_warning(W)` with `#define W "-Wcpp"` silently answered 1 where
    /// Clang requires a literal). Header-name operands (`__has_include` /
    /// `__has_embed`) keep the historical whole-line expansion because their
    /// resolver probes the expanded spelling.
    #[inline]
    fn query_operand_is_raw(name: &str) -> bool {
        matches!(
            name,
            "__has_builtin"
                | "__has_attribute"
                | "__has_c_attribute"
                | "__has_feature"
                | "__has_extension"
                | "__has_warning"
                | "__building_module"
        )
    }

    /// End offset (exclusive) of a balanced parenthesized query operand whose
    /// opening `(` is at `open`. Literal- and comment-aware and bounded by the
    /// slice; an unterminated operand consumes to EOL, matching the resolver's
    /// recovery.
    fn query_arg_end(bytes: &[u8], open: usize) -> usize {
        let len = bytes.len();
        let mut k = open + 1;
        let mut depth = 1usize;
        while k < len {
            let trivia_end = skip_blanks_and_comments(bytes, k);
            if trivia_end > k {
                k = trivia_end;
                continue;
            }
            match bytes[k] {
                quote @ (b'"' | b'\'') => {
                    k = super::utils::skip_literal_bytes(bytes, k, quote).min(len);
                    continue;
                }
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return k + 1;
                    }
                }
                _ => {}
            }
            k += 1;
        }
        len
    }

    /// Operators whose missing-`(` recovery absorbs one RAW preprocessing
    /// token (Clang persona).  GCC's feature/builtin/attribute queries instead
    /// macro-expand the following tokens normally and the resolver absorbs one
    /// resulting token, so they must not be shielded here.
    #[inline]
    fn query_missing_paren_raw(name: &str) -> bool {
        matches!(name, "__has_warning" | "__building_module")
    }

    /// Copy an active query operator and its raw operand into `result`,
    /// returning the source offset just past the operand. `i` points just after
    /// the operator identifier. Returns `None` when there is no operand to
    /// protect (the resolver will diagnose the missing `(` and the following
    /// tokens expand normally).
    fn protect_query_invocation(
        &self,
        text: &str,
        bytes: &[u8],
        i: usize,
        ident: &str,
        result: &mut String,
    ) -> Option<usize> {
        let len = bytes.len();
        let j = skip_blanks_and_comments(bytes, i);
        if j < len && bytes[j] == b'(' {
            let end = Self::query_arg_end(bytes, j);
            result.push_str(ident);
            result.push_str(&text[i..end]);
            return Some(end);
        }
        // Clang's `__has_warning` / `__building_module` missing-`(` recovery
        // absorbs exactly one RAW preprocessing token.  Shield that token so a
        // macro operand is not expanded before the resolver absorbs it
        // (`__has_warning W` with `#define W "-Wcpp"` -> `0`, not `0"-Wcpp"`).
        // GCC's feature/builtin/attribute queries deliberately expand the
        // following tokens normally; their resolver absorbs one *expanded*
        // token (`__has_feature M(1)` with `#define M foo bar` -> `0 bar(1)`).
        if Self::query_missing_paren_raw(ident) && j < len {
            let end = j + pp_token_len(bytes, j, true);
            result.push_str(ident);
            result.push_str(&text[i..end]);
            return Some(end);
        }
        None
    }

    /// Iterate over all macro definitions.
    /// Used by -dM (dump defines) to enumerate all predefined and user-defined macros.
    pub fn iter(&self) -> impl Iterator<Item = &MacroDef> {
        self.macros.values()
    }

    /// Get a macro definition.
    pub fn get(&self, name: &str) -> Option<&MacroDef> {
        self.macros.get(name)
    }

    /// Set the line resolver for the line about to be expanded.
    ///
    /// `resolver` maps byte offsets within the line to 0-based physical
    /// source lines (multi-line comment tails and spliced continuations put
    /// several physical lines' bytes into one output line). `override_` is
    /// the active `#line` directive state.
    pub(super) fn set_line_resolver(
        &self,
        resolver: super::text_processing::LineResolver,
        override_: Option<(usize, usize)>,
        offset_base: usize,
    ) {
        *self.line_resolver.borrow_mut() = resolver;
        self.line_override.set(override_);
        self.line_offset_base.set(offset_base);
        self.line_column_origin.set(offset_base);
    }

    /// Physical source line (0-based) of the byte at `offset` within the
    /// current line, with the `#line` override applied.
    #[inline]
    fn resolve_line(&self, offset: usize) -> usize {
        let phys = self
            .line_resolver
            .borrow()
            .line_at(self.line_offset_base.get() + offset);
        match self.line_override.get() {
            // The stored base is 1-based (process_directive convention); the
            // line right after `#line N` must be N.
            Some((target, base)) => target + phys.saturating_sub(base),
            None => phys + 1,
        }
    }

    /// Set the body of a file-scoped builtin (`__FILE__`, `__INCLUDE_LEVEL__`,
    /// `__TIMESTAMP__`) without allocating a whole `MacroDef`.
    ///
    /// These three change twice per `#include` (once entering, once leaving), so
    /// the body is updated in place; only the first sight of a name allocates.
    /// A name the source `#undef`ed is left alone: the transition that is asking
    /// must not resurrect a macro that is gone for the rest of the translation
    /// unit.
    pub fn set_builtin_body(&mut self, name: &'static str, body: &str) {
        if self.builtin_suppressed(name) || self.builtin_is_user_owned(name) {
            return;
        }
        if let Some(bit) = builtin_bit(name) {
            self.compiler_owned.set(self.compiler_owned.get() | bit);
        }
        match self.macros.get_mut(name) {
            Some(existing) => {
                if existing.body != body {
                    existing.body.clear();
                    existing.body.push_str(body);
                }
            }
            None => {
                self.macros.insert(
                    name.to_string(),
                    MacroDef {
                        paste_origins: Default::default(),
                        name: name.to_string(),
                        is_function_like: false,
                        params: Vec::new(),
                        is_variadic: false,
                        has_named_variadic: false,
                        body: body.to_string(),
                    },
                );
            }
        }
    }

    /// `__FILE__`'s replacement list (a quoted string).
    pub fn set_file(&mut self, body: String) {
        // Diagnostic provenance is not the user-overridable __FILE__ macro.
        self.source_filename = body.clone();
        let raw = body
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(&body);
        let mapped = self.file_prefix_map.apply(raw);
        self.set_builtin_body("__FILE__", &format!("\"{}\"", mapped));
    }

    pub(crate) fn set_file_prefix_map(&mut self, map: crate::common::path_map::PathPrefixMap) {
        self.file_prefix_map = map;
    }

    pub(crate) fn mapped_file<'a>(&self, filename: &'a str) -> std::borrow::Cow<'a, str> {
        self.file_prefix_map.apply(filename)
    }

    /// Record that preprocessor work moved into `path` (`#include`, `-include`,
    /// or the main file). Only the *stack* is maintained here; nothing is
    /// formatted and no file is examined.
    pub fn push_file_scope(&mut self, path: &std::path::Path) {
        self.file_stack.borrow_mut().push(path.to_path_buf());
    }

    /// Record that preprocessor work returned to the including file.
    pub fn pop_file_scope(&mut self) {
        self.file_stack.borrow_mut().pop();
    }

    /// Append `__INCLUDE_LEVEL__`'s replacement list (a decimal integer): the
    /// depth of the file the token is in, which is not necessarily the file
    /// whose macro body mentioned it.
    ///
    /// Formats straight into the caller's buffer, like `__LINE__` does, rather
    /// than returning a `String`: this runs once per use of the macro, and a
    /// builtin that allocates per use would be the one thing in the expansion
    /// loop that does.
    fn push_include_level(&self, result: &mut String) {
        let mut buf = itoa::Buffer::new();
        let level = self.file_stack.borrow().len().saturating_sub(1);
        result.push_str(buf.format(level));
    }

    /// Append `__TIMESTAMP__`'s replacement list.
    ///
    /// The value is the current file's modification time in `ctime` form, unless
    /// `SOURCE_DATE_EPOCH` fixes it to one instant for the whole translation unit
    /// (Clang's rule, and the one reproducible builds need: GCC leaves
    /// `__TIMESTAMP__` alone and leaks the mtime into the object file). Both
    /// cases are cached -- the fixed value once per translation unit, the mtime
    /// once per physical path -- and read by reference, so a file that names the
    /// macro a thousand times pays one `stat` and one `String` for all of them.
    ///
    /// A `SOURCE_DATE_EPOCH` the compiler rejected is *recorded* here and
    /// diagnosed by the pipeline at the token that asked for the value; the
    /// macro still expands, to the sampled value, which is what GCC does.
    fn push_timestamp(&self, result: &mut String) {
        use crate::common::host_time::{Civil, SourceDateEpoch, push_quoted};
        match crate::common::host_time::source_date_epoch() {
            SourceDateEpoch::Valid(secs) => {
                let mut cache = self.sde_timestamp.borrow_mut();
                let body = cache.get_or_insert_with(|| {
                    let mut body = String::new();
                    push_quoted(&mut body, &Civil::utc(secs).ctime());
                    body
                });
                return result.push_str(body);
            }
            SourceDateEpoch::Invalid => self.sde_invalid.set(true),
            SourceDateEpoch::Unset => {}
        }
        let Some(path) = self.file_stack.borrow().last().cloned() else {
            // No file at all (a virtual buffer): the documented unknown form.
            return crate::common::host_time::push_unknown_timestamp(result);
        };
        if let Some(cached) = self.timestamp_bodies.borrow().get(&path) {
            result.push_str(cached);
            return;
        }
        let mut body = String::new();
        match crate::common::host_time::file_mtime_secs(&path) {
            Some(secs) => push_quoted(&mut body, &Civil::local(secs).ctime()),
            None => crate::common::host_time::push_unknown_timestamp(&mut body),
        }
        result.push_str(&body);
        self.timestamp_bodies.borrow_mut().insert(path, body);
    }

    /// Append `__DATE__` (or `__TIME__`, with `date` false) as a quoted literal.
    ///
    /// Both are sampled in one step on first use and cached as a pair, so a
    /// translation unit can never see a date from one second and a time from the
    /// next -- the failure mode a build started at 23:59:59 would otherwise show
    /// as a timestamp that is a day ahead of itself. The pair is a constant after
    /// that, like every other predefined macro.
    fn push_date_time(&self, result: &mut String, date: bool) {
        use crate::common::host_time::{Civil, SourceDateEpoch, now_secs, push_quoted};
        // Fast path, and the only one after the first use: read the pair by
        // reference and copy the wanted half into the caller's buffer.
        {
            let bodies = self.date_time_bodies.borrow();
            if let Some((date_body, time_body)) = bodies.as_ref() {
                return result.push_str(if date { date_body } else { time_body });
            }
        }
        // First use: sample the clock once for both macros, emit the half that
        // was asked for, and keep the pair. No branch can leave the cache empty
        // and no `expect` is needed to say so.
        let civil = match crate::common::host_time::source_date_epoch() {
            SourceDateEpoch::Valid(secs) => Civil::utc(secs),
            SourceDateEpoch::Invalid => {
                self.sde_invalid.set(true);
                Civil::local(now_secs())
            }
            SourceDateEpoch::Unset => Civil::local(now_secs()),
        };
        let mut date_body = String::new();
        push_quoted(&mut date_body, &civil.date());
        let mut time_body = String::new();
        push_quoted(&mut time_body, &civil.time());
        result.push_str(if date { &date_body } else { &time_body });
        *self.date_time_bodies.borrow_mut() = Some((date_body, time_body));
    }

    /// Whether a rejected `SOURCE_DATE_EPOCH` has been consulted since the last
    /// time the pipeline asked. Draining it means the diagnostic is emitted once,
    /// at the first use, however many times the macros expand afterwards.
    pub(super) fn take_invalid_source_date_epoch(&self) -> bool {
        // Read before writing: the pipeline asks once per line, and the store
        // has no business running on the lines that are not the one that use the
        // macro.
        self.sde_invalid.get() && self.sde_invalid.replace(false)
    }

    /// Get the current __FILE__ macro body.
    /// Returns None if __FILE__ is not defined.
    pub fn get_file_body(&self) -> Option<&str> {
        self.macros.get("__FILE__").map(|m| m.body.as_str())
    }

    /// Enable or disable macro expansion tracking.
    /// When enabled, expand_line_reuse() records which macros were expanded,
    /// retrievable via take_expanded_macros().
    pub fn set_track_expansions(&self, enabled: bool) {
        self.track_expansions.set(enabled);
    }

    /// Take the list of macro names expanded during the last expand_line_reuse() call.
    /// Returns an empty Vec if tracking is disabled or no macros were expanded.
    pub fn take_expanded_macros(&self) -> Vec<String> {
        std::mem::take(&mut *self.expanded_macros.borrow_mut())
    }

    /// Record a macro name as used (including `#ifdef NAME` and
    /// `#if defined(NAME)`, which consult the table without expanding).
    pub fn mark_used(&self, name: &str) {
        self.used_macros.borrow_mut().insert(name.to_string());
    }

    /// Drain the set of macro names expanded or queried since the last call.
    pub fn take_used_macros(&self) -> FxHashSet<String> {
        std::mem::take(&mut *self.used_macros.borrow_mut())
    }

    /// Expand macros in a line of text.
    /// Returns the expanded text.
    pub fn expand_line(&self, line: &str) -> String {
        let mut expanding = FxHashSet::default();
        self.expand_line_reuse(line, &mut expanding)
    }

    /// Expand macros in a line of text, reusing the provided `expanding` set.
    /// The set is cleared before use. This avoids allocating a new FxHashSet
    /// for every line (the previous per-line allocation was a measurable
    /// overhead when preprocessing kernel headers with thousands of lines).
    pub fn expand_line_reuse(&self, line: &str, expanding: &mut FxHashSet<String>) -> String {
        expanding.clear();
        if self.track_expansions.get() {
            self.expanded_macros.borrow_mut().clear();
        }
        let result = self.expand_located(line, self.source_prefix_origins(line, 0), expanding);
        let result = match normalize_internal_markers(&result, true) {
            std::borrow::Cow::Borrowed(_) => result,
            std::borrow::Cow::Owned(cleaned) => cleaned,
        };
        self.rescan_pragma_operators(result, expanding)
    }

    /// C99 §6.10.9 corner case: a `_Pragma` operator can come into existence
    /// only THROUGH expansion — `#define DO_PRAGMA _Pragma` followed by
    /// `DO_PRAGMA ("GCC dependency \"x\"")`. The first-pass handler saw the
    /// body `_Pragma` without its argument (the parens live in the outer
    /// text) and had to leave it alone. After the full line is expanded the
    /// operator and its argument sit adjacent, so rescan for `_Pragma`
    /// identifiers and run them through the same handler, which queues the
    /// pragma for the pipeline and removes the operator from the stream.
    /// Other macros are NOT re-expanded here: a second `expand_text` pass
    /// would resurrect blue-painted self-references.
    fn rescan_pragma_operators(&self, text: String, expanding: &mut FxHashSet<String>) -> String {
        if !text.contains("_Pragma") {
            return text;
        }
        let bytes = text.as_bytes();
        let len = bytes.len();
        let mut out = String::with_capacity(text.len());
        let mut i = 0usize;
        while i < len {
            let c = bytes[i];
            if c == b'"' || (c == b'\'' && !is_digit_separator(bytes, i)) {
                // Copy string/char literals verbatim: `_Pragma` inside a
                // literal is ordinary text.
                let quote = c;
                let start = i;
                i += 1;
                while i < len && bytes[i] != quote {
                    if bytes[i] == b'\\' && i + 1 < len {
                        i += 1;
                    }
                    i += 1;
                }
                if i < len {
                    i += 1;
                }
                out.push_str(&text[start..i]);
                continue;
            }
            if is_ident_start_byte(c) {
                let start = i;
                i += 1;
                while i < len && is_ident_cont_byte(bytes[i]) {
                    i += 1;
                }
                let ident = bytes_to_str(bytes, start, i);
                if ident == "_Pragma" {
                    i = self.handle_pragma_operator(bytes, i, ident, &mut out, expanding);
                } else {
                    out.push_str(ident);
                }
                continue;
            }
            i = super::utils::push_char_at(&mut out, &text, i);
        }
        // Rescanning a macro alias of `_Pragma` can itself introduce painted
        // directive keywords. Strip that new metadata too, without expanding
        // the operand again or touching control bytes inside literal tokens.
        // The no-_Pragma fast path above avoids a second scan on normal lines.
        match normalize_internal_markers(&out, true) {
            std::borrow::Cow::Borrowed(_) => out,
            std::borrow::Cow::Owned(cleaned) => cleaned,
        }
    }

    /// Append `expanded` text to `result`, inserting token boundaries to prevent
    /// accidental token pasting between the end of `result` and the start/end
    /// of `expanded`, and between the end of `expanded` and `next_byte` (the
    /// next byte in the source after the expansion site).
    fn append_with_paste_guard(result: &mut String, expanded: &str, next_byte: Option<u8>) {
        if expanded.is_empty() {
            return;
        }
        // Leading edge: prevent pasting between result's last byte and expansion's first byte
        if !result.is_empty() {
            let last = result.as_bytes()[result.len() - 1];
            let first = expanded.as_bytes()[0];
            if would_paste_tokens(last, first)
                || (is_ident_cont_byte(last) && is_ident_cont_byte(first))
            {
                result.push(TOKEN_BOUNDARY as char);
            }
        }
        result.push_str(expanded);
        // Trailing edge: prevent pasting between expansion's last byte and next source byte
        if let Some(next) = next_byte {
            let last_expanded = expanded.as_bytes()[expanded.len() - 1];
            if would_paste_tokens(last_expanded, next) {
                result.push(TOKEN_BOUNDARY as char);
            }
        }
    }

    /// After expanding a function-like macro, check if the result ends with a
    /// function-like macro name and the remaining source starts with '('.
    /// If so, expand the trailing macro call, consuming the arguments from the source.
    /// Returns the updated `expanded` text and new source position.
    fn expand_trailing_func_macros(
        &self,
        mut expanded: String,
        bytes: &[u8],
        mut i: usize,
        source_level: bool,
        expanding: &mut FxHashSet<String>,
    ) -> (String, usize) {
        let len = bytes.len();
        loop {
            let trailing = extract_trailing_ident(&expanded);
            if let Some(ref trail_ident) = trailing {
                // A replacement list may end in an active query operator whose
                // operand lives in the following source tokens. Protect that
                // operand exactly as `expand_identifier` does for a directly
                // written operator, so `#define BM __building_module` + `BM(M)`
                // does not macro-expand M before the resolver sees it.
                if Self::query_operand_is_raw(trail_ident)
                    && self.query_operator_active(trail_ident)
                    && !expanding.contains(trail_ident.as_str())
                {
                    let k = skip_blanks_and_comments(bytes, i);
                    if k < len && bytes[k] == b'(' {
                        let end = Self::query_arg_end(bytes, k);
                        expanded.push_str(bytes_to_str(bytes, i, end));
                        i = end;
                        continue;
                    }
                    if Self::query_missing_paren_raw(trail_ident) && k < len {
                        let end = k + pp_token_len(bytes, k, true);
                        expanded.push_str(bytes_to_str(bytes, i, end));
                        i = end;
                        // The absorbed token belongs to the failed query, not
                        // to the replacement list.  Stop rescanning it as a
                        // trailing macro (`F() M(1)` must not expand M).
                        break;
                    }
                    // GCC-persona queries: leave the following source tokens
                    // for normal expansion; the resolver absorbs one expanded
                    // token during missing-`(` recovery.
                    break;
                }
                if !expanding.contains(trail_ident.as_str()) {
                    if let Some(trail_mac) = self.macros.get(trail_ident.as_str()) {
                        if trail_mac.is_function_like {
                            let mut k = i;
                            while k < len && bytes[k].is_ascii_whitespace() {
                                k += 1;
                            }
                            if k < len && bytes[k] == b'(' {
                                let (trail_args, trail_starts, trail_end) =
                                    self.parse_macro_args(bytes, k);
                                i = trail_end;
                                let trail_mac_clone = trail_mac.clone();
                                if source_level
                                    && Self::arity_mismatch(&trail_mac_clone, trail_args.len())
                                {
                                    self.report_macro_arity(&trail_mac_clone, trail_args.len(), k);
                                }
                                let trimmed_len = expanded.trim_end().len();
                                let prefix_len = trimmed_len - trail_ident.len();
                                expanded.truncate(prefix_len);
                                let (trail_expanded, _) = self.expand_function_macro(
                                    &trail_mac_clone,
                                    &trail_args,
                                    source_level.then_some(&trail_starts[..]),
                                    &trail_starts,
                                    expanding,
                                );
                                expanded.push_str(&trail_expanded);
                                continue;
                            }
                        }
                    }
                }
            }
            break;
        }
        (expanded, i)
    }

    /// After expanding an object-like macro, check if the result is a function-like
    /// macro name and the remaining source starts with '('. If so, expand the
    /// function-like macro call, consuming the arguments from the source.
    /// Returns Some((expanded_text, new_pos)) if resolution succeeded, or None.
    fn try_resolve_objlike_to_funclike(
        &self,
        expanded: &str,
        bytes: &[u8],
        i: usize,
        source_level: bool,
        expanding: &mut FxHashSet<String>,
    ) -> Option<(String, usize)> {
        let len = bytes.len();
        let expanded_trimmed = expanded.trim();
        if expanded_trimmed.is_empty() {
            return None;
        }
        let et_bytes = expanded_trimmed.as_bytes();
        if !is_ident_start_byte(et_bytes[0])
            || !et_bytes.iter().all(|&b| is_ident_cont_byte(b))
            || expanding.contains(expanded_trimmed)
        {
            return None;
        }
        // An object-like macro may expand directly to an active query operator
        // (`#define BM __building_module`). Its operand is the following source
        // text, not a macro argument list; keep it raw for the resolver.
        if Self::query_operand_is_raw(expanded_trimmed)
            && self.query_operator_active(expanded_trimmed)
        {
            let j = skip_blanks_and_comments(bytes, i);
            if j < len && bytes[j] == b'(' {
                let end = Self::query_arg_end(bytes, j);
                let mut out = expanded.to_string();
                out.push_str(bytes_to_str(bytes, i, end));
                return Some((out, end));
            }
            if Self::query_missing_paren_raw(expanded_trimmed) && j < len {
                let end = j + pp_token_len(bytes, j, true);
                let mut out = expanded.to_string();
                out.push_str(bytes_to_str(bytes, i, end));
                return Some((out, end));
            }
            // GCC-persona queries expand the following source tokens normally;
            // `expand_trailing_func_macros` leaves them untouched and the
            // resolver absorbs one expanded token during recovery.
            return None;
        }
        let target_mac = self.macros.get(expanded_trimmed)?;
        if !target_mac.is_function_like {
            return None;
        }
        let mut j = i;
        while j < len && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j >= len || bytes[j] != b'(' {
            return None;
        }
        let (args, starts, end_pos) = self.parse_macro_args(bytes, j);
        let target_mac_clone = target_mac.clone();
        if source_level && Self::arity_mismatch(&target_mac_clone, args.len()) {
            self.report_macro_arity(&target_mac_clone, args.len(), j);
        }
        let (func_expanded, _) = self.expand_function_macro(
            &target_mac_clone,
            &args,
            source_level.then_some(&starts[..]),
            &starts,
            expanding,
        );
        Some((func_expanded, end_pos))
    }

    /// Recursively expand macros in text, tracking which macros are
    /// currently being expanded to prevent infinite recursion.
    ///
    /// Operates on bytes for performance: avoids allocating Vec<char>.
    fn expand_text(&self, text: &str, expanding: &mut FxHashSet<String>) -> String {
        let mut result = String::with_capacity(text.len());
        let bytes = text.as_bytes();
        let len = bytes.len();
        let mut i = 0;

        let mut origins = PrefixOrigins::new();
        while i < len {
            let input_start = i;
            let output_start = result.len();
            self.paste_output.borrow_mut().clear();
            let b = bytes[i];

            if b == b'"' || (b == b'\'' && !is_digit_separator(bytes, i)) {
                i = copy_literal_bytes_to_string(bytes, i, b, &mut result);
            } else if b == BLUE_PAINT_MARKER {
                i = Self::copy_blue_painted(bytes, i, &mut result);
            } else if is_ident_start_byte(b) && !(self.asm_mode && b == b'$') {
                // `defined X` / `defined(X)` operands must not be macro-expanded
                // (C11 6.10.1p1). This matters when a macro BODY contains
                // `defined X` (e.g. glibc's ISA_SHOULD_BUILD): expanding the
                // operand here would turn `defined FOO` into `defined 1` and
                // the #if evaluator could no longer resolve it.
                if bytes[i..].starts_with(b"defined")
                    && (i + 7 >= len || !is_ident_cont_byte(bytes[i + 7]))
                {
                    let mut j = i + 7;
                    while j < len && (bytes[j] == b' ' || bytes[j] == b'\t') {
                        j += 1;
                    }
                    let has_paren = j < len && bytes[j] == b'(';
                    if has_paren {
                        j += 1;
                        while j < len && (bytes[j] == b' ' || bytes[j] == b'\t') {
                            j += 1;
                        }
                    }
                    let name_start = j;
                    while j < len && is_ident_cont_byte(bytes[j]) {
                        j += 1;
                    }
                    if name_start == j {
                        // Not a valid defined-operand; fall back to normal expansion.
                        i = self.expand_identifier(text, bytes, i, &mut result, expanding);
                        continue;
                    }
                    result.push_str(&text[i..j]); // "defined X" or "defined (X"
                    i = j;
                    if has_paren {
                        while i < len && (bytes[i] == b' ' || bytes[i] == b'\t') {
                            i += 1;
                        }
                        if i < len && bytes[i] == b')' {
                            result.push(')');
                            i += 1;
                        }
                    }
                    continue;
                }
                i = self.expand_identifier(text, bytes, i, &mut result, expanding);
            } else if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                i = Self::copy_block_comment(bytes, i, &mut result);
            } else if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
                i = Self::copy_line_comment(bytes, i, &mut result);
            } else if b.is_ascii_digit()
                || (b == b'.' && i + 1 < len && bytes[i + 1].is_ascii_digit())
            {
                i = Self::copy_ppnumber(bytes, i, &mut result);
            } else if b < 0x80 {
                // Batch consecutive non-special ASCII bytes into a single push_str.
                // This avoids per-byte push overhead for sequences of operators,
                // whitespace, punctuation etc.
                let start = i;
                i += 1;
                while i < len {
                    let c = bytes[i];
                    if c == b'"'
                        || c == b'\''
                        || c == BLUE_PAINT_MARKER
                        || (is_ident_start_byte(c) && !(self.asm_mode && c == b'$'))
                        || (c == b'/'
                            && i + 1 < len
                            && (bytes[i + 1] == b'*' || bytes[i + 1] == b'/'))
                        || c.is_ascii_digit()
                        || (c == b'.' && i + 1 < len && bytes[i + 1].is_ascii_digit())
                        || c >= 0x80
                    {
                        break;
                    }
                    i += 1;
                }
                let slice = std::str::from_utf8(&bytes[start..i]).unwrap_or("");
                result.push_str(slice);
            } else {
                let ch = text[i..].chars().next().unwrap();
                result.push(ch);
                i += ch.len_utf8();
            }
            let nested = self.paste_output.take();
            if !nested.is_empty() {
                let boundary =
                    usize::from(result.as_bytes().get(output_start) == Some(&TOKEN_BOUNDARY));
                origins.extend(
                    nested
                        .into_iter()
                        .map(|(offset, loc)| (output_start + boundary + offset, loc)),
                );
            } else if result[output_start..] == text[input_start..i] {
                origins.extend(
                    self.input_prefix_slice(input_start, i)
                        .into_iter()
                        .map(|(offset, loc)| (output_start + offset, loc)),
                );
            }
        }
        *self.paste_output.borrow_mut() = origins;
        result
    }

    /// Copy a blue-painted identifier verbatim (never re-expanded).
    /// Uses batch slice copy for the identifier bytes after the marker.
    fn copy_blue_painted(bytes: &[u8], i: usize, result: &mut String) -> usize {
        result.push(BLUE_PAINT_MARKER as char);
        let start = i + 1;
        let mut j = start;
        while j < bytes.len() && is_ident_cont_byte(bytes[j]) {
            j += 1;
        }
        let slice = std::str::from_utf8(&bytes[start..j]).unwrap_or("");
        result.push_str(slice);
        j
    }

    /// Process an identifier: expand macros, handle builtins, or copy verbatim.
    fn expand_identifier(
        &self,
        text: &str,
        bytes: &[u8],
        start: usize,
        result: &mut String,
        expanding: &mut FxHashSet<String>,
    ) -> usize {
        let len = bytes.len();
        let mut i = start + 1;
        while i < len && is_ident_cont_byte(bytes[i]) {
            i += 1;
        }
        let ident = bytes_to_str(bytes, start, i);

        // Token membership belongs to the input, not the already-expanded
        // prefix: MAJOR.MINOR must not become the single token 1.MINOR.
        if Self::is_ppnumber_suffix(&bytes[..start], ident) {
            result.push_str(ident);
            return i;
        }

        // Every name handled below begins with an underscore: `_Pragma`, the
        // four dynamic builtins and GCC's `__builtin_LINE` family. One byte
        // test therefore rules out the overwhelmingly common case -- an
        // ordinary identifier -- before any of the name comparisons run, so
        // adding a builtin here costs tokens that are not builtins nothing.
        if bytes[start] == b'_' {
            // Active query operators keep their operand raw during macro
            // expansion; the preprocessor resolver applies the operator's own
            // operand-expansion rule afterwards. This is what makes a query
            // produced by a macro (`#define BM __building_module`) see the same
            // operand tokens as one written directly in the source line.
            if Self::query_operand_is_raw(ident) && self.query_operator_active(ident) {
                if let Some(end) = self.protect_query_invocation(text, bytes, i, ident, result) {
                    return end;
                }
            }

            // Handle _Pragma("string") operator (C99 §6.10.9): queue the
            // de-escaped string content as a pragma for the pipeline to execute
            // (`_Pragma("foo")` is equivalent to `#pragma foo`).
            if ident == "_Pragma" {
                return self.handle_pragma_operator(bytes, i, ident, result, expanding);
            }

            // Handle __COUNTER__ built-in. `builtin_expands` is what makes
            // `#undef __COUNTER__` and a user `#define __COUNTER__` behave: the
            // builtin value applies only while the name is still the compiler's.
            if ident == "__COUNTER__" && self.builtin_expands(ident) {
                let val = self.counter.get();
                self.counter.set(val + 1);
                let mut buf = itoa::Buffer::new();
                result.push_str(buf.format(val));
                return i;
            }

            // `__INCLUDE_LEVEL__` and `__TIMESTAMP__` are produced here for the same
            // reason as `__LINE__`: the value depends on which file is being
            // preprocessed, and it must be read at the *use site* (an alias macro
            // must report the expander's file, not the file that wrote the body).
            if ident == "__DATE__" && self.builtin_expands(ident) {
                self.record_time_builtin_use(ident, start);
                self.push_date_time(result, true);
                return i;
            }
            if ident == "__TIME__" && self.builtin_expands(ident) {
                self.record_time_builtin_use(ident, start);
                self.push_date_time(result, false);
                return i;
            }
            if ident == "__INCLUDE_LEVEL__" && self.builtin_expands(ident) {
                self.push_include_level(result);
                return i;
            }
            if ident == "__TIMESTAMP__" && self.builtin_expands(ident) {
                self.record_time_builtin_use(ident, start);
                self.push_timestamp(result);
                return i;
            }

            // Handle __LINE__ built-in: inside a macro expansion the value is
            // pinned to the invocation line; at top level it is the physical
            // line of this very token (per-offset resolution).
            if ident == "__LINE__" && self.builtin_expands(ident) {
                let val = match self.line_pinned.get() {
                    Some(v) => v,
                    None => self.resolve_line(start),
                };
                let mut buf = itoa::Buffer::new();
                result.push_str(buf.format(val));
                return i;
            }

            // GCC's source-location builtins, `__builtin_LINE()`,
            // `__builtin_FILE()` and `__builtin_FUNCTION()`: the line (pinned to
            // the invocation inside a macro, like `__LINE__`), the presumed file
            // name (`#line` applies, like `__FILE__`) and the enclosing
            // function's name (`""` at file scope), as an `int` constant and two
            // `const char *` (GCC 16.2: `static int a[__builtin_LINE()];` is
            // valid, `sizeof __builtin_FILE()` is a pointer's size).
            if matches!(
                ident,
                "__builtin_LINE" | "__builtin_FILE" | "__builtin_FUNCTION"
            ) && !self.macros.contains_key(ident)
            {
                if let Some(after) = empty_call_parens(bytes, i) {
                    match ident {
                        "__builtin_LINE" => {
                            let val = match self.line_pinned.get() {
                                Some(v) => v,
                                None => self.resolve_line(start),
                            };
                            let mut buf = itoa::Buffer::new();
                            result.push_str(buf.format(val));
                        }
                        "__builtin_FILE" => {
                            result.push_str("((const char *)");
                            match self.macros.get("__FILE__") {
                                Some(file) => result.push_str(&file.body),
                                None => result.push_str("\"\""),
                            }
                            result.push(')');
                        }
                        _ => result.push_str("((const char *)__FUNCTION__)"),
                    }
                    return after;
                }
            }
        }

        // C11 string/char encoding prefixes: u8, u, U, L.
        // When an identifier matches one of these and is immediately followed by
        // a quote ('"' or '\''), it's a string/char literal prefix, not a macro name.
        // The preprocessor must not expand it; let the lexer handle it as a token.
        if super::utils::is_literal_prefix(ident, bytes.get(i).copied()) {
            result.push_str(ident);
            return i;
        }

        // Try macro expansion
        if !expanding.contains(ident) {
            if let Some(mac) = self.macros.get(ident) {
                return self.expand_macro_invocation(text, bytes, i, ident, mac, result, expanding);
            }
        }

        // Not a macro, or already expanding (blue-painted).
        if expanding.contains(ident) {
            result.push(BLUE_PAINT_MARKER as char);
        }
        result.push_str(ident);
        i
    }

    /// Check if an identifier is a pp-number suffix (e.g., the "I" in "1.I").
    fn is_ppnumber_suffix(result_bytes: &[u8], _ident: &str) -> bool {
        let rlen = result_bytes.len();
        if rlen == 0 {
            return false;
        }
        let prev = result_bytes[rlen - 1];
        if prev.is_ascii_digit() {
            true
        } else if prev == b'.' && rlen >= 2 && result_bytes[rlen - 2].is_ascii_digit() {
            is_ppnumber_context(result_bytes, rlen - 2)
        } else if (prev == b'+' || prev == b'-')
            && rlen >= 3
            && matches!(result_bytes[rlen - 2], b'e' | b'E' | b'p' | b'P')
        {
            is_ppnumber_context(result_bytes, rlen - 3)
        } else {
            false
        }
    }

    /// Handle a `_Pragma("...")` operator: queue the de-escaped string
    /// literal content as a pending pragma (C99 §6.10.9.1 — `\\"` becomes
    /// `"`, `\\\\` becomes `\\`), removing the operator from the token
    /// stream. Returns the index just past the closing `)`. On any parse
    /// failure the operator text is preserved verbatim for a downstream
    /// diagnostic.
    ///
    /// Per C11 §6.10.9 the argument undergoes FULL MACRO REPLACEMENT first
    /// and the result must be a string literal. The kernel's __diag macros
    /// depend on this: `__diag(s)` is `_Pragma(__diag_str(GCC diagnostic
    /// s))` where __diag_str stringizes — so the operator is routinely fed
    /// an unexpanded macro invocation that only becomes a string after
    /// expansion. Requiring a pre-formed string literal (as this handler
    /// previously did) left the whole `_Pragma(...)` text in the token
    /// stream, which the parser then rejected ("expected ')' before string
    /// literal", mm/slab_common.c via __bpf_kfunc_start_defs).
    fn handle_pragma_operator(
        &self,
        bytes: &[u8],
        i: usize,
        ident: &str,
        result: &mut String,
        expanding: &mut FxHashSet<String>,
    ) -> usize {
        let len = bytes.len();
        let mut j = i;
        while j < len && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j >= len || bytes[j] != b'(' {
            result.push_str(ident);
            return i;
        }
        // Scan the balanced parenthesized argument, respecting nested
        // parentheses and string literals.
        let mut depth = 0usize;
        let mut k = j;
        let mut in_string = false;
        let mut escaped = false;
        while k < len {
            let b = bytes[k];
            if in_string {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_string = false;
                }
            } else {
                match b {
                    b'"' => in_string = true,
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            k += 1;
        }
        if k >= len || bytes[k] != b')' {
            result.push_str(ident);
            return i;
        }
        let arg_text = std::str::from_utf8(&bytes[j + 1..k]).unwrap_or("");
        // C11 §6.10.9: macro-replace the argument, then require a string.
        let expanded = self.expand_text(arg_text, expanding);
        let et = expanded.trim();
        // Optional encoding prefix (L, u, U, u8) before the string literal.
        let mut p = 0;
        while p < et.len() && (et.as_bytes()[p].is_ascii_alphabetic() || et.as_bytes()[p] == b'8') {
            p += 1;
        }
        let et = et[p..].trim_start();
        if !et.starts_with('"') {
            // Not a string literal after expansion: preserve the operator
            // verbatim for a downstream diagnostic.
            result.push_str(ident);
            result.push('(');
            result.push_str(arg_text);
            result.push(')');
            return k + 1;
        }
        let mut content = String::new();
        let mut q = 1;
        let eb = et.as_bytes();
        let mut closed = false;
        while q < eb.len() {
            match eb[q] {
                b'\\' if q + 1 < eb.len() => {
                    // De-stringize: only quote and backslash escapes alter the
                    // pragma text; unknown escapes keep the character as-is.
                    match eb[q + 1] {
                        b'"' => {
                            content.push('"');
                            q += 2;
                        }
                        b'\\' => {
                            content.push('\\');
                            q += 2;
                        }
                        _ => {
                            content.push('\\');
                            q = super::utils::push_char_at(&mut content, et, q + 1);
                        }
                    }
                }
                b'"' => {
                    closed = true;
                    break;
                }
                _ => {
                    // Preserve characters verbatim (pragma text may be
                    // non-ASCII): one whole character at a time, so a
                    // multi-byte UTF-8 sequence is not re-encoded per byte.
                    q = super::utils::push_char_at(&mut content, et, q);
                }
            }
        }
        if !closed {
            result.push_str(ident);
            return i;
        }
        // Resolve the operator's own source line through the current
        // line resolver so diagnostics emitted while the pipeline executes
        // this queued pragma point at the `_Pragma` site, not line 0.
        let op_start = i.saturating_sub(ident.len());
        let line = self.resolve_line(op_start);
        if let Some(operand) = super::pragmas::strip_pragma_keyword(content.trim(), "message") {
            let expanded = self.expand_text(operand, expanding);
            if self.asm_mode {
                return k + 1;
            }
            // A deferred C-frontend pragma must survive preprocessing, even
            // mid-line in a macro. Preserve quoted whitespace and UTF-8.
            result.push_str("\n#\x01pragma \x01message ");
            result.push_str(&expanded);
            result.push_str(&format!("\n# {line} {}\n", self.source_filename));
            self.pending_effects
                .borrow_mut()
                .push(ExpansionEffect::Pragma(format!("message {expanded}"), line));
            return k + 1;
        }
        let operator_marker = super::pragmas::pack_operator_marker(&content).or_else(|| {
            // `_Pragma("GCC target(\"avx2\")")` and the option stack: parser
            // state like the pack setting, and marked the same way.
            super::pragmas::strip_pragma_keyword(content.trim(), "GCC")
                .and_then(super::pragmas::pragma_gcc_options_marker)
        });
        if !self.asm_mode
            && let Some(marker) = operator_marker
        {
            // Unlike preprocessor-only effects, pack changes parser-owned
            // state. Emit its marker at the operator's position, not when the
            // queued effects are drained after the line. Paint it so macro
            // rescanning cannot rewrite the internal identifier.
            result.push('\n');
            result.push(BLUE_PAINT_MARKER as char);
            result.push_str(&marker);
            result.push_str(" ;\n");
            result.push_str(&format!("# {line} {}\n", self.source_filename));
        }
        if crate::common::diagnostic_pragma::is_diagnostic_pragma(content.trim()) {
            // Blue-paint the directive keywords: the replacement is rescanned,
            // but a user macro named GCC/diagnostic/push must not rewrite it.
            result.push_str("\n#\x01pragma ");
            for word in content.split_whitespace() {
                if !word.starts_with('"') {
                    result.push(BLUE_PAINT_MARKER as char);
                }
                result.push_str(word);
                result.push(' ');
            }
            result.push_str(&format!("\n# {line} {}\n", self.source_filename));
        }
        self.pending_effects
            .borrow_mut()
            .push(ExpansionEffect::Pragma(content, line));
        k + 1
    }

    /// Queue diagnostics only for a builtin actually expanded, not a probe or
    /// user replacement. Both lazy timestamps and stored date/time bodies use it.
    fn record_time_builtin_use(&self, name: &str, offset: usize) {
        self.pending_effects
            .borrow_mut()
            .push(ExpansionEffect::DateTime {
                name: name.to_string(),
                file: self.source_filename.trim_matches('"').to_string(),
                line: self.resolve_line(offset),
            });
    }

    /// Report an invocation whose argument count cannot match `mac`'s
    /// parameters, with GCC 16.2's wording.
    ///
    /// Before this existed, a short invocation silently substituted an empty
    /// token sequence for the missing parameter (`TWO(1)` became `((1) + ())`,
    /// so the error surfaced later as a baffling "expected expression" inside
    /// what the user wrote as a two-argument call) and a long one silently
    /// dropped the extra arguments (`ZERO(1, 2)` compiled). Both hid real bugs,
    /// and the short case is what made a pre-C23 `va_start(ap)` look supported:
    /// the empty second argument happened to produce the right code.
    ///
    /// `()` on a macro that declares parameters supplies one empty argument
    /// (6.10.3p4 and GCC agree), which is why `ONE()` is a *valid* one-argument
    /// invocation of `#define ONE(a)` and only shows up as an expression error
    /// where `a` is used. `parse_macro_args` collapses that to an empty vector,
    /// so the count is restored here.
    /// Whether `args_given` cannot match `mac`'s declared parameters.
    ///
    /// This is the half of the arity check that runs on every source-level
    /// invocation, so it is a comparison against the common case -- an exact
    /// match -- before anything else. `()` on a macro that declares parameters
    /// supplies one empty argument (6.10.3p4 and GCC agree), which is why
    /// `ONE()` is a valid one-argument invocation of `#define ONE(a)`; that is
    /// the only case where the parsed count is not the supplied count.
    #[inline]
    fn arity_mismatch(mac: &MacroDef, args_given: usize) -> bool {
        let declared = mac.params.len();
        if args_given == declared {
            return false;
        }
        // A named variadic parameter (`x...`) may be omitted entirely; an
        // anonymous `...` may not consume a required slot.
        let required = if mac.is_variadic && mac.has_named_variadic {
            declared.saturating_sub(1)
        } else {
            declared
        };
        let supplied = if args_given == 0 && declared > 0 {
            1
        } else {
            args_given
        };
        supplied < required || (!mac.is_variadic && supplied > declared)
    }

    /// Report an invocation `arity_mismatch` rejected, with GCC 16.2's wording.
    ///
    /// Cold by construction: it allocates the message and resolves the line,
    /// which is wasted work on every invocation that is well formed.
    fn report_macro_arity(&self, mac: &MacroDef, args_given: usize, offset: usize) {
        let declared = mac.params.len();
        let required = if mac.is_variadic && mac.has_named_variadic {
            declared.saturating_sub(1)
        } else {
            declared
        };
        let supplied = if args_given == 0 && declared > 0 {
            1
        } else {
            args_given
        };
        let message = if supplied < required {
            format!(
                "macro '{}' requires {} argument{}, but only {} given",
                mac.name,
                required,
                if required == 1 { "" } else { "s" },
                supplied
            )
        } else {
            format!(
                "macro '{}' passed {} argument{}, but takes just {}",
                mac.name,
                supplied,
                if supplied == 1 { "" } else { "s" },
                declared
            )
        };
        self.pending_effects
            .borrow_mut()
            .push(ExpansionEffect::Error {
                file: self.source_filename.trim_matches('"').to_string(),
                line: self.resolve_line(offset),
                col: 1,
                message,
            });
    }

    /// Expand a macro invocation (function-like or object-like).
    fn expand_macro_invocation(
        &self,
        _text: &str,
        bytes: &[u8],
        i: usize,
        ident: &str,
        mac: &MacroDef,
        result: &mut String,
        expanding: &mut FxHashSet<String>,
    ) -> usize {
        // Record this macro expansion for diagnostic tracing and -Wunused-macros.
        self.used_macros.borrow_mut().insert(ident.to_string());
        if self.track_expansions.get() {
            self.expanded_macros.borrow_mut().push(ident.to_string());
        }
        let len = bytes.len();
        if mac.is_function_like {
            let mut j = i;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < len && bytes[j] == b'(' {
                // Pin __LINE__ to the invocation site for the whole expansion
                // (body AND argument prescan): C11 §6.10.8 requires __LINE__
                // in a macro body to expand to the line of the invocation.
                // Body/argument offsets are not source-line offsets, so the
                // per-offset resolver must not be consulted inside.
                // Source-level text (no __LINE__ pinned yet): the arguments
                // are source tokens too, so they are prescanned at their own
                // positions (`expand_function_macro`).
                let ident_start = i.saturating_sub(ident.len());
                let prev_pinned = self.line_pinned.get();
                let source_level = prev_pinned.is_none();
                if source_level {
                    self.line_pinned.set(Some(self.resolve_line(ident_start)));
                }
                // Use RAII guard for panic safety: Intel SDM Vol.3 §6.5 requires
                // exception-safe state cleanup. Without this, a panic in
                // expand_function_macro (e.g., OOM in FxHashSet) would leak
                // in_invocation=true, corrupting all subsequent macro expansions
                // in this MacroTable instance. Casey Muratori: "correctness
                // under panic is not optional — it's the baseline."
                struct InvocationGuard<'a>(&'a Cell<bool>, bool);
                impl Drop for InvocationGuard<'_> {
                    fn drop(&mut self) {
                        if self.1 {
                            self.0.set(false);
                        }
                    }
                }
                let outermost = !self.in_invocation.replace(true);
                let _guard = InvocationGuard(&self.in_invocation, outermost);
                let (args, starts, end_pos) = self.parse_macro_args(bytes, j);
                if source_level && Self::arity_mismatch(mac, args.len()) {
                    self.report_macro_arity(mac, args.len(), ident_start);
                }
                let mut i = end_pos;
                let (expanded, body_ended_with_func_ident) = self.expand_function_macro(
                    mac,
                    &args,
                    source_level.then_some(&starts[..]),
                    &starts,
                    expanding,
                );
                // Per C11 §6.10.3.4, only connect trailing function-like macro
                // identifiers with subsequent source `(` if the substituted body
                // (before rescan) truly ended with that identifier. If the body
                // had tokens after the identifier (e.g., `FOO EMPTY()` from deferred
                // expansion patterns like `#define DEFER(x) x EMPTY()`), those tokens
                // act as a barrier during left-to-right scanning, preventing FOO from
                // connecting with `(` in the source.
                let (expanded, new_i) = if body_ended_with_func_ident {
                    self.expand_trailing_func_macros(expanded, bytes, i, source_level, expanding)
                } else {
                    (expanded, i)
                };
                i = new_i;
                let next = if i < len { Some(bytes[i]) } else { None };
                let appended_from = result.len();
                Self::append_with_paste_guard(result, &expanded, next);
                if outermost {
                    Self::restore_line_breaks(bytes, ident_start..i, result, appended_from);
                }
                self.line_pinned.set(prev_pinned);
                return i;
            }
            result.push_str(ident);
            return i;
        }

        // Object-like macro
        expanding.insert(ident.to_string());
        // Pin __LINE__ to the invocation site (see function-like path above).
        let ident_start = i.saturating_sub(ident.len());
        let prev_pinned = self.line_pinned.get();
        let source_level = prev_pinned.is_none();
        if source_level {
            self.line_pinned.set(Some(self.resolve_line(ident_start)));
        }
        // RAII guard for panic safety — see above (Intel SDM Vol.3 §6.5).
        struct Guard2<'a>(&'a Cell<bool>, bool);
        impl Drop for Guard2<'_> {
            fn drop(&mut self) {
                if self.1 {
                    self.0.set(false);
                }
            }
        }
        let outermost = !self.in_invocation.replace(true);
        let _guard = Guard2(&self.in_invocation, outermost);
        // A replacement list may leave a function-like invocation open; the
        // rescan then continues with the following source tokens (C11
        // 6.10.3.4p1), so join them before expanding. `i` becomes the offset
        // the caller resumes at -- the joined tokens are expanded here, exactly
        // once, and must not be seen again by the enclosing scan.
        let completed;
        let mut body: &str = &mac.body;
        let mut i = i;
        if let Some(tail_end) = self.unclosed_invocation_tail(&mac.body, bytes, i) {
            if let Ok(tail) = std::str::from_utf8(&bytes[i..tail_end]) {
                completed = format!("{}{}", mac.body, tail);
                body = &completed;
                i = tail_end;
            }
        }
        let pasted = self.handle_stringify_and_paste(
            body,
            &[],
            &[],
            false,
            false,
            None,
            &mac.paste_origins,
            &[],
        );
        let clean;
        let body_origins;
        if let std::borrow::Cow::Owned(_) = pasted {
            clean =
                self.substitute_params(&pasted, &[], 0, false, false, |_| "", &[], |_| Vec::new());
            body = &clean;
            body_origins = Vec::new();
        } else {
            body_origins = mac.paste_origins.clone();
        }
        let expanded = self.expand_located(body, body_origins, expanding);
        expanding.remove(ident);

        if let Some((func_expanded, end_pos)) =
            self.try_resolve_objlike_to_funclike(&expanded, bytes, i, source_level, expanding)
        {
            let appended_from = result.len();
            result.push_str(&func_expanded);
            if outermost {
                Self::restore_line_breaks(bytes, ident_start..end_pos, result, appended_from);
            }
            self.line_pinned.set(prev_pinned);
            return end_pos;
        }

        // After expanding an object-like macro, the result may end with a function-like
        // macro name (e.g. `#define i_cmp -c_default_cmp` expands to `-c_default_cmp`).
        // If the remaining source starts with `(`, we need to chain into function-like
        // expansion for the trailing identifier.
        let (expanded, i) =
            self.expand_trailing_func_macros(expanded, bytes, i, source_level, expanding);

        let next = if i < len { Some(bytes[i]) } else { None };
        let appended_from = result.len();
        Self::append_with_paste_guard(result, &expanded, next);
        if outermost {
            Self::restore_line_breaks(bytes, ident_start..i, result, appended_from);
        }
        self.line_pinned.set(prev_pinned);
        i
    }

    /// Offset just past the source text that closes the argument list a
    /// replacement list leaves open, or `None` when it leaves none open.
    ///
    /// C11 6.10.3.4p1 rescans a replacement list *together with the rest of the
    /// source file*, so an invocation begun inside a replacement list may take its
    /// arguments from the tokens that follow the macro name:
    ///
    /// ```c
    /// #define g f
    /// #define h g(~
    /// h 5);        /* f(2 * (~ 5)), never f(2 * (~)) 5) */
    /// ```
    ///
    /// Only an *invocation* may absorb following source tokens. A replacement list
    /// that merely opens a token-level paren (`#define LP (`) must not: the caller
    /// emits the following tokens itself, so absorbing them would duplicate them.
    /// The distinction is exact -- an unmatched `(` counts only when the token
    /// before it is an identifier that is currently a macro.
    ///
    /// `body` is the raw replacement list and `start` is the source offset just
    /// past the macro name; the returned offset indexes the source the caller is
    /// scanning, so it can resume there after the joined expansion.
    fn unclosed_invocation_tail(&self, body: &str, bytes: &[u8], start: usize) -> Option<usize> {
        let body = body.as_bytes();
        // Innermost unmatched `(` of the replacement list, if any.
        let mut opens: Vec<usize> = Vec::new();
        let mut i = 0;
        while i < body.len() {
            match body[i] {
                quote @ (b'"' | b'\'') => {
                    i += skip_literal_bytes(body, i, quote);
                    continue;
                }
                b'/' if body.get(i + 1) == Some(&b'*') => {
                    let mut j = i + 2;
                    while j + 1 < body.len() && !(body[j] == b'*' && body[j + 1] == b'/') {
                        j += 1;
                    }
                    i = (j + 2).min(body.len());
                    continue;
                }
                b'/' if body.get(i + 1) == Some(&b'/') => {
                    while i < body.len() && body[i] != b'\n' {
                        i += 1;
                    }
                    continue;
                }
                b'(' => opens.push(i),
                b')' => {
                    opens.pop();
                }
                _ => {}
            }
            i += 1;
        }
        // Walk outwards: the invocation in progress is the innermost open paren
        // whose preceding token names a macro.
        let mut opens_is_macro = false;
        for &open in opens.iter().rev() {
            let mut k = open;
            while k > 0 && body[k - 1].is_ascii_whitespace() {
                k -= 1;
            }
            let end = k;
            while k > 0 && is_ident_cont_byte(body[k - 1]) {
                k -= 1;
            }
            if k == end || !is_ident_start_byte(body[k]) {
                continue;
            }
            if self.macros.contains_key(bytes_to_str(body, k, end)) {
                opens_is_macro = true;
                break;
            }
        }
        if !opens_is_macro {
            return None;
        }
        // Consume source tokens up to (and including) the `)` that closes that
        // argument list, skipping literals and comments so their parens do not
        // count.
        let mut depth = 1usize;
        let mut j = start;
        while j < bytes.len() {
            match bytes[j] {
                quote @ (b'"' | b'\'') => {
                    j += skip_literal_bytes(bytes, j, quote);
                    continue;
                }
                b'/' if bytes.get(j + 1) == Some(&b'*') => {
                    let mut k = j + 2;
                    while k + 1 < bytes.len() && !(bytes[k] == b'*' && bytes[k + 1] == b'/') {
                        k += 1;
                    }
                    j = (k + 2).min(bytes.len());
                    continue;
                }
                b'/' if bytes.get(j + 1) == Some(&b'/') => {
                    while j < bytes.len() && bytes[j] != b'\n' {
                        j += 1;
                    }
                    continue;
                }
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(j + 1);
                    }
                }
                _ => {}
            }
            j += 1;
        }
        None
    }

    /// Expand `text`, the source slice at offset `start` of the text being
    /// expanded, with offsets resolved at its own position and `__LINE__`
    /// unpinned.
    fn expand_source_slice(
        &self,
        text: &str,
        start: usize,
        expanding: &mut FxHashSet<String>,
    ) -> String {
        let base = self.line_offset_base.get();
        let pinned = self.line_pinned.replace(None);
        self.line_offset_base.set(base + start);
        let expanded = self.expand_located(text, self.source_prefix_origins(text, 0), expanding);
        self.line_offset_base.set(base);
        self.line_pinned.set(pinned);
        expanded
    }

    /// After the expansion (`result[appended_from..]`) of an outermost
    /// invocation whose source `bytes[consumed]` spans lines (arguments, or
    /// a `(` on a later line), move those line breaks after it: line breaks
    /// that survived inside the expansion (from arguments) become spaces --
    /// every expansion token belongs to the expansion point -- and all the
    /// consumed ones follow, plus spaces up to the column of the byte after
    /// the invocation. The tokens after it then keep their physical line and
    /// column (where diagnostics and line tables point) and the pipeline
    /// counts the lines exactly once. Multi-line text only reaches the
    /// expander from accumulated ordinary lines, never from a directive, so
    /// line breaks are plain white space (and never inside a literal).
    /// Nested invocations (argument prescan, rescanning) must not do this:
    /// the outermost one accounts for every line break of its source.
    fn restore_line_breaks(
        bytes: &[u8],
        consumed: std::ops::Range<usize>,
        result: &mut String,
        appended_from: usize,
    ) {
        let end = consumed.end;
        let consumed = &bytes[consumed.start..end];
        let breaks = consumed.iter().filter(|&&b| b == b'\n').count();
        if breaks == 0 {
            return;
        }
        if result.as_bytes()[appended_from..].contains(&b'\n') {
            let flat = result[appended_from..].replace('\n', " ");
            result.truncate(appended_from);
            result.push_str(&flat);
        }
        result.extend(std::iter::repeat_n('\n', breaks));
        if !matches!(bytes.get(end), None | Some(b'\n')) {
            let tail_start = consumed
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(0, |k| k + 1);
            result.extend(std::iter::repeat_n(' ', consumed.len() - tail_start));
        }
    }

    /// Copy a C-style block comment verbatim.
    /// Uses batch slice copy instead of per-byte push for the comment body.
    fn copy_block_comment(bytes: &[u8], i: usize, result: &mut String) -> usize {
        let len = bytes.len();
        let start = i;
        let mut j = i + 2; // skip /*
        while j + 1 < len && !(bytes[j] == b'*' && bytes[j + 1] == b'/') {
            j += 1;
        }
        if j + 1 < len {
            j += 2; // skip */
        }
        // All comment content is ASCII, safe to copy as str slice
        // SAFETY: bytes came from a valid UTF-8 str, and comments contain only ASCII
        let slice = std::str::from_utf8(&bytes[start..j]).unwrap_or("");
        result.push_str(slice);
        j
    }

    /// Copy a line comment verbatim.
    /// Uses batch slice copy instead of per-byte push.
    fn copy_line_comment(bytes: &[u8], i: usize, result: &mut String) -> usize {
        let len = bytes.len();
        let mut j = i;
        while j < len && bytes[j] != b'\n' {
            j += 1;
        }
        let slice = std::str::from_utf8(&bytes[i..j]).unwrap_or("");
        result.push_str(slice);
        j
    }

    /// Copy a pp-number (numeric literal) verbatim.
    /// Uses batch slice copy instead of per-byte push.
    fn copy_ppnumber(bytes: &[u8], i: usize, result: &mut String) -> usize {
        let j = ppnumber_end(bytes, i);
        result.push_str(std::str::from_utf8(&bytes[i..j]).unwrap_or(""));
        j
    }

    /// Parse function-like macro arguments from bytes starting at the opening paren.
    /// Returns (args, position after closing paren).
    ///
    /// Optimized to track byte spans directly into the source text, avoiding
    /// per-argument String allocations in the common case where arguments contain
    /// no string/char literals. When all content is plain text, arguments are
    /// extracted as trimmed `&str` slices and converted to String only once.
    /// Parse the arguments of the invocation whose `(` is at `bytes[start]`:
    /// the trimmed argument texts, the offset in `bytes` of each, and the
    /// position after the closing `)`.
    fn parse_macro_args(&self, bytes: &[u8], start: usize) -> (Vec<String>, Vec<usize>, usize) {
        let len = bytes.len();
        let mut i = start + 1; // skip '('
        let mut args: Vec<String> = Vec::new();
        let mut starts: Vec<usize> = Vec::new();
        // Offset of the trimmed argument `bytes[from..to]`.
        let trimmed_start = |from: usize, to: usize| {
            from + bytes[from..to]
                .iter()
                .take_while(|b| b.is_ascii_whitespace())
                .count()
        };
        let mut paren_depth = 0;
        // Start position of the current argument in bytes
        let mut arg_start = i;

        while i < len {
            match bytes[i] {
                b'(' => {
                    paren_depth += 1;
                    i += 1;
                }
                b')' => {
                    if paren_depth == 0 {
                        // Extract the argument as a trimmed &str from the byte span
                        let arg_slice = std::str::from_utf8(&bytes[arg_start..i]).unwrap_or("");
                        let trimmed = arg_slice.trim();
                        if !trimmed.is_empty() || !args.is_empty() {
                            args.push(trimmed.to_string());
                            starts.push(trimmed_start(arg_start, i));
                        }
                        return (args, starts, i + 1);
                    } else {
                        paren_depth -= 1;
                        i += 1;
                    }
                }
                b',' if paren_depth == 0 => {
                    let arg_slice = std::str::from_utf8(&bytes[arg_start..i]).unwrap_or("");
                    args.push(arg_slice.trim().to_string());
                    starts.push(trimmed_start(arg_start, i));
                    i += 1;
                    arg_start = i;
                }
                b'"' | b'\'' if !is_digit_separator(bytes, i) => {
                    // Skip past string/char literal (they are part of the argument
                    // text and will be included in the byte span)
                    i = skip_literal_bytes(bytes, i, bytes[i]);
                }
                _ => {
                    i += 1;
                }
            }
        }

        // Unterminated - return what we have
        let arg_slice = std::str::from_utf8(&bytes[arg_start..i]).unwrap_or("");
        let trimmed = arg_slice.trim();
        if !trimmed.is_empty() || !args.is_empty() {
            args.push(trimmed.to_string());
            starts.push(trimmed_start(arg_start, i));
        }
        (args, starts, i)
    }

    /// Expand a function-like macro with given arguments, returning
    /// (expanded_text, body_ended_with_func_ident).
    ///
    /// Per C11 §6.10.3.1: Arguments are fully macro-expanded before substitution
    /// into the body. Occurrences adjacent to # or ## use the raw (unexpanded)
    /// argument, handled by handle_stringify_and_paste. After substitution, the
    /// result is rescanned with the current macro name suppressed (§6.10.3.4).
    ///
    /// `arg_starts` holds the offset of each argument in the text being
    /// expanded when that text is source (not a macro body): the arguments
    /// are then prescanned at their own positions, unpinned, so `__LINE__`
    /// in an argument is its own physical line and a nested invocation pins
    /// its body to its own name's line, as in GCC and Clang
    /// (`F(__LINE__,\n__LINE__)` is `F(1, 2)`); body tokens keep the
    /// invocation's pinned line.
    ///
    /// The second return value indicates whether the substituted body (before rescan)
    /// ended with a function-like macro identifier. This is needed to correctly implement
    /// C11 §6.10.3.4: the rescan of the replacement list "along with all subsequent
    /// preprocessing tokens of the source file" must be left-to-right. If the body
    /// ended with tokens AFTER a function-like macro name (e.g., `FOO EMPTY()` from
    /// `#define DEFER(x) x EMPTY()`), those tokens act as a barrier preventing the
    /// function-like macro from connecting with `(` in the subsequent source tokens.
    fn expand_function_macro(
        &self,
        mac: &MacroDef,
        args: &[String],
        arg_starts: Option<&[usize]>,
        argument_offsets: &[usize],
        expanding: &mut FxHashSet<String>,
    ) -> (String, bool) {
        let raw_origins: Vec<_> = args
            .iter()
            .zip(argument_offsets)
            .map(|(arg, &start)| self.input_prefix_slice(start, start + arg.len()))
            .collect();
        let expanded_origins: Vec<std::cell::OnceCell<PrefixOrigins>> = (0..args.len())
            .map(|_| std::cell::OnceCell::new())
            .collect();
        let expanded_args: Vec<std::cell::OnceCell<String>> = (0..args.len())
            .map(|_| std::cell::OnceCell::new())
            .collect();
        let mut argument = |index: usize| {
            expanded_args[index]
                .get_or_init(|| {
                    let text = match arg_starts.and_then(|starts| starts.get(index)) {
                        Some(&start) => self.expand_source_slice(&args[index], start, expanding),
                        None => self.expand_located(
                            &args[index],
                            raw_origins.get(index).cloned().unwrap_or_default(),
                            expanding,
                        ),
                    };
                    let _ = expanded_origins[index].set(self.paste_output.take());
                    text
                })
                .as_str()
        };
        let va_body = self.expand_va_opt(&mac.body, mac, args, &mut argument);

        // Step 3: Handle stringification (#param) and token pasting (##).
        let body = self.handle_stringify_and_paste(
            &va_body,
            &mac.params,
            args,
            mac.is_variadic,
            mac.has_named_variadic,
            arg_starts,
            &mac.paste_origins,
            &raw_origins,
        );

        // Prescan only when an ordinary substituted occurrence needs the
        // argument. Unused, stringified and paste-only arguments must not
        // consume __COUNTER__, execute _Pragma or diagnose date builtins.
        // Cache each expansion once; GCC evaluates these effects in first
        // replacement-use order (REV(__COUNTER__, __COUNTER__) pins it).
        let body = self.substitute_params(
            &body,
            &mac.params,
            args.len(),
            mac.is_variadic,
            mac.has_named_variadic,
            &mut argument,
            if body.as_ref() == mac.body {
                &mac.paste_origins
            } else {
                &[]
            },
            |index| {
                expanded_origins
                    .get(index)
                    .and_then(|cell| cell.get())
                    .cloned()
                    .unwrap_or_default()
            },
        );
        let substituted_origins = self.paste_output.take();

        // Check if the substituted body (before rescan) ends with a function-like
        // macro identifier. Per C11 §6.10.3.4, the rescan processes the replacement
        // list "along with all subsequent preprocessing tokens" left-to-right. If the
        // body ends with `FOO EMPTY()` (from deferred expansion patterns), FOO should
        // NOT connect with `(` from subsequent source tokens because the EMPTY() tokens
        // act as a barrier during left-to-right scanning. Only if the body truly ends
        // with a function-like macro identifier (no tokens after it) should we allow
        // trailing resolution with subsequent source `(`.
        let body_ends_with_func_ident = {
            if let Some(trailing) = extract_trailing_ident(&body) {
                if let Some(tmac) = self.macros.get(trailing.as_str()) {
                    tmac.is_function_like
                } else {
                    false
                }
            } else {
                false
            }
        };

        // Step 5: Rescan with the current macro name suppressed
        expanding.insert(mac.name.clone());
        let result = self.expand_located(&body, substituted_origins, expanding);
        expanding.remove(&mac.name);

        // Also check the post-rescan result: token pasting through indirection
        // (e.g., CONCATENATE -> CONCAT2 -> a##b) can produce a function-like macro
        // name that wasn't visible in the pre-rescan body. For example:
        //   #define CONCATENATE(a, b) __CONCAT(a, b)
        //   #define __CONCAT(a, b) a ## b
        //   CONCATENATE(FOO_, COUNT_ARGS(x))(args)
        // After prescan + paste + rescan, result = "FOO_5" which is function-like.
        // We must detect this so expand_trailing_func_macros connects it with "(args)".
        //
        // However, if the trailing identifier was already present in the pre-rescan
        // body as a standalone token (e.g., `FOO EMPTY()` from DEFER patterns), then
        // the tokens after it acted as a barrier per C11 §6.10.3.4 left-to-right
        // scanning. Even if those barrier tokens expanded to nothing during rescan
        // (like EMPTY() -> ""), the identifier should NOT connect with subsequent
        // source `(`. Only identifiers that are NEW after rescan (produced by ##
        // concatenation or other macro expansion) should allow trailing resolution.
        let result_ends_with_func_ident = if !body_ends_with_func_ident {
            if let Some(trailing) = extract_trailing_ident(&result) {
                if let Some(tmac) = self.macros.get(trailing.as_str()) {
                    if tmac.is_function_like {
                        // Only allow if this identifier was NOT already present as a
                        // standalone token in the pre-rescan body. If it was, the
                        // barrier tokens after it were intentional (DEFER pattern).
                        !contains_standalone_ident(&body, trailing.as_str())
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            true
        };

        // A replacement list may also end in a compiler-owned query operator.
        // Its operand lives in the following source tokens, so the trailing
        // resolver must run even though the operator is not a user MacroDef.
        let result_ends_with_query_operator = extract_trailing_ident(&result)
            .is_some_and(|t| Self::query_operand_is_raw(&t) && self.query_operator_active(&t));

        (
            result,
            result_ends_with_func_ident || result_ends_with_query_operator,
        )
    }

    /// Handle # / %: (stringify) and ## / %:%: (token paste) operators.
    /// Returns `Cow::Borrowed` when neither spelling can occur (the common case),
    /// avoiding a String allocation.
    fn handle_stringify_and_paste<'a>(
        &self,
        body: &'a str,
        params: &[String],
        args: &[String],
        is_variadic: bool,
        has_named_variadic: bool,
        arg_starts: Option<&[usize]>,
        body_origins: &[(usize, PrefixLocation)],
        arg_origins: &[PrefixOrigins],
    ) -> std::borrow::Cow<'a, str> {
        let bytes = body.as_bytes();
        let len = bytes.len();

        // Short-circuit the common case without allocating.
        if !body.contains('#') && !body.contains("%:") {
            return std::borrow::Cow::Borrowed(body);
        }

        let mut result = String::with_capacity(body.len());
        let mut i = 0;

        while i < len {
            // An operator spelling inside a literal is ordinary text.
            if bytes[i] == b'"' || (bytes[i] == b'\'' && !is_digit_separator(bytes, i)) {
                i = copy_literal_bytes_to_string(bytes, i, bytes[i], &mut result);
                continue;
            }
            let less_len = less_punctuator_len(&bytes[i..]);
            if less_len != 0 {
                result.push_str(&body[i..i + less_len]);
                i += less_len;
                continue;
            }
            let paste_len = paste_token_len(&bytes[i..]);
            if paste_len != 0 {
                // Token paste operator ## or %:%:
                while result.ends_with(' ') || result.ends_with('\t') {
                    result.pop();
                }

                let left_token = extract_trailing_ident(&result);
                let left_location = left_token.as_ref().and_then(|name| {
                    if let Some(index) = params.iter().position(|p| p == name) {
                        let raw = args.get(index)?.trim_end();
                        let token = extract_trailing_ident(raw)?;
                        arg_origins
                            .get(index)?
                            .iter()
                            .find(|(offset, _)| *offset == raw.len() - token.len())
                            .map(|(_, loc)| loc.clone())
                    } else {
                        let start = body[..i].trim_end().len().saturating_sub(name.len());
                        body_origins
                            .iter()
                            .find(|(offset, _)| *offset == start)
                            .map(|(_, loc)| loc.clone())
                    }
                });
                let left_source = left_token
                    .as_ref()
                    .and_then(|name| params.iter().position(|p| p == name))
                    .and_then(|index| arg_starts.and_then(|starts| starts.get(index)))
                    .copied();
                if let Some(ref left_ident) = left_token {
                    if left_ident == "__VA_ARGS__" && is_variadic {
                        let va_args_raw = self.get_va_args(params, args);
                        let va_args = strip_blue_paint(&va_args_raw);
                        let trim_len = result.len() - "__VA_ARGS__".len();
                        result.truncate(trim_len);
                        if va_args.is_empty() {
                            while result.ends_with(' ') || result.ends_with('\t') {
                                result.pop();
                            }
                            if result.ends_with(',') {
                                result.pop();
                            }
                        } else {
                            // Wrap in paste-protection markers to prevent
                            // re-substitution in substitute_params (C11 §6.10.3.3)
                            result.push(PASTE_PROTECT_START as char);
                            result.push_str(&va_args);
                            result.push(PASTE_PROTECT_END as char);
                        }
                    } else if let Some(idx) = params.iter().position(|p| p == left_ident.as_str()) {
                        let trim_len = result.len() - left_ident.len();
                        result.truncate(trim_len);
                        let arg = args.get(idx).map(|s| s.as_str()).unwrap_or("");
                        // Strip blue paint: ## creates a new token that must be rescanned
                        // without inheriting blue paint from operands (C11 §6.10.3.3)
                        let clean_arg = strip_blue_paint(arg);
                        result.push(PASTE_PROTECT_START as char);
                        result.push_str(&clean_arg);
                        result.push(PASTE_PROTECT_END as char);
                    }
                }

                let paste_boundary = result.len();
                i += paste_len;

                while i < len && (bytes[i] == b' ' || bytes[i] == b'\t') {
                    i += 1;
                }

                if i < len && is_ident_start_byte(bytes[i]) {
                    let start = i;
                    while i < len && is_ident_cont_byte(bytes[i]) {
                        i += 1;
                    }
                    let right_ident = bytes_to_str(bytes, start, i);

                    if right_ident == "__VA_ARGS__" && is_variadic {
                        let va_args_raw = self.get_va_args(params, args);
                        let va_args = strip_blue_paint(&va_args_raw);
                        if va_args.is_empty() {
                            while result.ends_with(' ') || result.ends_with('\t') {
                                result.pop();
                            }
                            if result.ends_with(',') {
                                result.pop();
                            }
                        } else {
                            // Wrap in paste-protection markers to prevent
                            // re-substitution in substitute_params (C11 §6.10.3.3)
                            result.push(PASTE_PROTECT_START as char);
                            result.push_str(&va_args);
                            result.push(PASTE_PROTECT_END as char);
                        }
                    } else if let Some(idx) = params.iter().position(|p| p == right_ident) {
                        let is_named_variadic_param =
                            is_variadic && has_named_variadic && idx == params.len() - 1;
                        if is_named_variadic_param {
                            let va_args_raw = self.get_named_va_args(idx, args);
                            let va_args = strip_blue_paint(&va_args_raw);
                            if va_args.is_empty() {
                                while result.ends_with(' ') || result.ends_with('\t') {
                                    result.pop();
                                }
                                if result.ends_with(',') {
                                    result.pop();
                                }
                            } else {
                                result.push(PASTE_PROTECT_START as char);
                                result.push_str(&va_args);
                                result.push(PASTE_PROTECT_END as char);
                            }
                        } else {
                            let arg = args.get(idx).map(|s| s.as_str()).unwrap_or("");
                            // Strip blue paint: ## creates a new token that must be rescanned
                            // without inheriting blue paint from operands (C11 §6.10.3.3)
                            let clean_arg = strip_blue_paint(arg);
                            if clean_arg.is_empty() {
                                if i < len && !result.is_empty() {
                                    result.push(' ');
                                }
                            } else {
                                result.push(PASTE_PROTECT_START as char);
                                result.push_str(&clean_arg);
                                result.push(PASTE_PROTECT_END as char);
                            }
                        }
                    } else {
                        // Wrap non-parameter literal tokens in paste-protection markers
                        // so that the next ##'s extract_trailing_ident won't greedily
                        // absorb them and accidentally form a parameter name.
                        // e.g. _name##_##div##_div with _name=foo,_div=2:
                        //   without protection: _ and div merge into _div matching param
                        //   with protection: each literal is isolated by markers
                        result.push(PASTE_PROTECT_START as char);
                        result.push_str(right_ident);
                        result.push(PASTE_PROTECT_END as char);
                    }
                } else if i < len {
                    if matches!(bytes[i], b'"' | b'\'') {
                        i = copy_literal_bytes_to_string(bytes, i, bytes[i], &mut result);
                    } else {
                        i = super::utils::push_char_at(&mut result, body, i);
                    }
                }
                // Before C11 (GNU C99), joining an encoding identifier to a
                // quote makes TWO pp-tokens. A lexer-only boundary repair
                // would still accept CAT(u8,"x") during preprocessing.
                // Placemarkers, ordinary identifier pastes and modern prefixes
                // do not enter this diagnostic path.
                if paste_boundary <= result.len() {
                    let left = normalize_internal_markers(&result[..paste_boundary], true);
                    let right = normalize_internal_markers(&result[paste_boundary..], true);
                    if let Some(prefix) = extract_trailing_ident(left.trim_end()) {
                        if matches!(prefix.as_str(), "L" | "u" | "U" | "u8")
                            && right.trim_start().as_bytes().first().is_some_and(|&quote| {
                                matches!(quote, b'"' | b'\'')
                                    && !super::utils::dialect().literal_prefix(&prefix, quote)
                            })
                        {
                            self.pending_effects.borrow_mut().push(ExpansionEffect::Error {
                                file: left_location.as_ref().map_or_else(||self.source_filename.trim_matches('"').to_string(),|loc|loc.file.clone()),
                                line: left_location.as_ref().map_or_else(||left_source.map_or_else(||self.line_pinned.get().unwrap_or_else(||self.resolve_line(0)),|offset|self.resolve_line(offset)),|loc|loc.line),
                                col: left_location.as_ref().map_or_else(||left_source.map_or(1,|offset|self.line_resolver.borrow().column_at(self.line_offset_base.get()+offset,self.line_column_origin.get())),|loc|loc.col),
                                message: format!("pasting '{prefix}' and '{}' does not give a valid preprocessing token", right.trim()),
                            });
                        }
                    }
                }
                continue;
            }

            let hash_len = hash_token_len(&bytes[i..]);
            if hash_len != 0 {
                // Stringification operator # or %:. Preserve the original
                // spelling if this is not a parameter (diagnosed elsewhere).
                let operator = &body[i..i + hash_len];
                i += hash_len;
                while i < len && (bytes[i] == b' ' || bytes[i] == b'\t') {
                    i += 1;
                }
                if i < len && is_ident_start_byte(bytes[i]) {
                    let start = i;
                    while i < len && is_ident_cont_byte(bytes[i]) {
                        i += 1;
                    }
                    let param_name = bytes_to_str(bytes, start, i);

                    if param_name == "__VA_ARGS__" && is_variadic {
                        let va_args = self.get_va_args(params, args);
                        result.push('"');
                        result.push_str(&stringify_arg(&va_args));
                        result.push('"');
                    } else if let Some(idx) = params.iter().position(|p| p == param_name) {
                        let arg_str =
                            if is_variadic && has_named_variadic && idx == params.len() - 1 {
                                self.get_named_va_args(idx, args)
                            } else {
                                args.get(idx).map(|s| s.to_string()).unwrap_or_default()
                            };
                        result.push('"');
                        result.push_str(&stringify_arg(&arg_str));
                        result.push('"');
                    } else {
                        result.push_str(operator);
                        result.push_str(param_name);
                    }
                    continue;
                } else {
                    result.push_str(operator);
                    continue;
                }
            }

            // Regular byte
            if bytes[i] < 0x80 {
                result.push(bytes[i] as char);
            } else {
                let s = std::str::from_utf8(&bytes[i..])
                    .expect("stringify/paste: source text is not valid UTF-8");
                let ch = s.chars().next().unwrap();
                result.push(ch);
                i += ch.len_utf8();
                continue;
            }
            i += 1;
        }

        std::borrow::Cow::Owned(result)
    }

    /// Substitute parameter names with argument values in macro body.
    fn substitute_params<'a>(
        &self,
        body: &str,
        params: &[String],
        arg_count: usize,
        is_variadic: bool,
        has_named_variadic: bool,
        mut argument: impl FnMut(usize) -> &'a str,
        body_origins: &[(usize, PrefixLocation)],
        argument_origins: impl Fn(usize) -> PrefixOrigins,
    ) -> String {
        let mut origins = PrefixOrigins::new();
        let mut result = String::with_capacity(body.len() + 32);
        let bytes = body.as_bytes();
        let len = bytes.len();
        let mut i = 0;

        while i < len {
            // Skip over paste-protected regions (text injected by ## paste).
            // These regions must not be subject to further parameter substitution
            // per C11 §6.10.3.3 — the result of ## is a new token sequence that
            // only undergoes rescanning, not parameter replacement.
            if bytes[i] == PASTE_PROTECT_START {
                i += 1; // skip the start marker
                let start = i;
                while i < len && bytes[i] != PASTE_PROTECT_END {
                    if matches!(bytes[i], b'"' | b'\'') && !is_digit_separator(bytes, i) {
                        i = skip_literal_bytes(bytes, i, bytes[i]);
                    } else {
                        i += 1;
                    }
                }
                // Copy the protected region as-is (UTF-8 safe via str slice)
                result.push_str(&body[start..i]);
                if i < len {
                    i += 1; // skip the end marker
                }
                continue;
            }

            if bytes[i] == b'"' || (bytes[i] == b'\'' && !is_digit_separator(bytes, i)) {
                i = copy_literal_bytes_to_string(bytes, i, bytes[i], &mut result);
                continue;
            }

            if is_ident_start_byte(bytes[i]) {
                let start = i;
                i += 1;
                while i < len && is_ident_cont_byte(bytes[i]) {
                    i += 1;
                }
                let ident = bytes_to_str(bytes, start, i);

                // Check if this identifier is a pp-number suffix (e.g., the "L"
                // in "10L", "ULL" in "0xFFULL"). Per C11 §6.4.8, pp-numbers are
                // single tokens and their suffixes must not be treated as macro
                // parameters even if they happen to share a name.
                if Self::is_ppnumber_suffix(&bytes[..start], ident) {
                    result.push_str(ident);
                    continue;
                }

                // Encoding prefixes are part of the following literal token,
                // not standalone identifiers.  This check must happen during
                // parameter substitution as well as rescan: in
                // `#define m(L) L'1' + L`, only the final L is a parameter.
                // Treating the first L as one produced invalid `0'1'` tokens.
                if super::utils::is_literal_prefix(ident, bytes.get(i).copied()) {
                    result.push_str(ident);
                    continue;
                }

                if ident == "__VA_ARGS__" && is_variadic {
                    let va_args = (params.len()..arg_count)
                        .map(&mut argument)
                        .collect::<Vec<_>>()
                        .join(", ");
                    let next = if i < len { Some(bytes[i]) } else { None };
                    Self::append_with_paste_guard(&mut result, &va_args, next);
                } else if let Some(idx) = params.iter().position(|p| p == ident) {
                    if is_variadic && has_named_variadic && idx == params.len() - 1 {
                        let va_args = (idx..arg_count)
                            .map(&mut argument)
                            .collect::<Vec<_>>()
                            .join(", ");
                        let next = if i < len { Some(bytes[i]) } else { None };
                        Self::append_with_paste_guard(&mut result, &va_args, next);
                    } else {
                        let arg = if idx < arg_count { argument(idx) } else { "" };
                        let next = if i < len { Some(bytes[i]) } else { None };
                        let output_start = result.len();
                        Self::append_with_paste_guard(&mut result, arg, next);
                        let boundary = usize::from(
                            result.as_bytes().get(output_start) == Some(&TOKEN_BOUNDARY),
                        );
                        origins.extend(
                            argument_origins(idx)
                                .into_iter()
                                .map(|(offset, loc)| (output_start + boundary + offset, loc)),
                        );
                    }
                } else {
                    origins.extend(
                        body_origins
                            .iter()
                            .filter(|(offset, _)| *offset == start)
                            .map(|(_, loc)| (result.len(), loc.clone())),
                    );
                    result.push_str(ident);
                }
                continue;
            }

            if bytes[i] < 0x80 {
                // Batch consecutive non-special ASCII bytes
                let start = i;
                i += 1;
                while i < len
                    && bytes[i] < 0x80
                    && bytes[i] != PASTE_PROTECT_START
                    && bytes[i] != b'"'
                    && bytes[i] != b'\''
                    && !is_ident_start_byte(bytes[i])
                {
                    i += 1;
                }
                let slice = std::str::from_utf8(&bytes[start..i]).unwrap_or("");
                result.push_str(slice);
            } else {
                let s = std::str::from_utf8(&bytes[i..])
                    .expect("substitute_params: source text is not valid UTF-8");
                let ch = s.chars().next().unwrap();
                result.push(ch);
                i += ch.len_utf8();
            }
        }

        *self.paste_output.borrow_mut() = origins;
        result
    }

    /// Expand balanced `__VA_OPT__(tokens)` groups for a variadic macro.
    fn expand_va_opt<'a>(
        &self,
        body: &str,
        mac: &MacroDef,
        args: &[String],
        mut argument: impl FnMut(usize) -> &'a str,
    ) -> String {
        if !mac.is_variadic || !body.contains("__VA_OPT__") {
            return body.to_string();
        }
        let first_va = if mac.has_named_variadic {
            mac.params.len().saturating_sub(1)
        } else {
            mac.params.len()
        };
        let bytes = body.as_bytes();
        let mut out = String::with_capacity(body.len());
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i..].starts_with(b"__VA_OPT__")
                && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
                && (i + 10 == bytes.len()
                    || !(bytes[i + 10].is_ascii_alphanumeric() || bytes[i + 10] == b'_'))
            {
                let mut open = i + 10;
                while open < bytes.len() && bytes[open].is_ascii_whitespace() {
                    open += 1;
                }
                if open < bytes.len() && bytes[open] == b'(' {
                    let inner = open + 1;
                    let mut j = inner;
                    let mut depth = 1usize;
                    while j < bytes.len() && depth != 0 {
                        match bytes[j] {
                            b'(' => depth += 1,
                            b')' => depth -= 1,
                            b'"' | b'\'' if !is_digit_separator(bytes, j) => {
                                j = skip_literal_bytes(bytes, j, bytes[j]);
                                continue;
                            }
                            _ => {}
                        }
                        j += 1;
                    }
                    if depth == 0 {
                        // Preserve GCC's first-use expansion order: ordinary
                        // parameters preceding this VA_OPT are prescanned first.
                        // Raw paste/stringify operands stay protected.
                        let prefix = self.handle_stringify_and_paste(
                            &out,
                            &mac.params,
                            args,
                            mac.is_variadic,
                            mac.has_named_variadic,
                            None,
                            &[],
                            &[],
                        );
                        self.substitute_params(
                            &prefix,
                            &mac.params,
                            args.len(),
                            mac.is_variadic,
                            mac.has_named_variadic,
                            &mut argument,
                            &[],
                            |_| Vec::new(),
                        );
                        // Presence is based on EXPANDED tokens; multiple empty
                        // variadic operands still contain separating commas.
                        let mut has_tokens = args.len() > first_va + 1;
                        for index in first_va..args.len() {
                            has_tokens |= !argument(index).trim().is_empty();
                        }
                        if has_tokens {
                            out.push_str(&body[inner..j - 1]);
                        }
                        i = j;
                        continue;
                    }
                }
            }
            let ch = body[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
        out
    }

    /// Get variadic arguments (__VA_ARGS__) as a comma-separated string.
    fn get_va_args(&self, params: &[String], args: &[String]) -> String {
        let named_count = params.len();
        if args.len() > named_count {
            args[named_count..].join(", ")
        } else {
            String::new()
        }
    }

    /// Get ALL arguments for a named variadic parameter (e.g., `extra...`).
    fn get_named_va_args(&self, param_idx: usize, args: &[String]) -> String {
        if args.len() > param_idx {
            args[param_idx..].join(", ")
        } else {
            String::new()
        }
    }
}

impl Default for MacroTable {
    fn default() -> Self {
        Self::new()
    }
}

/// Check whether position `pos` in `bytes` is part of a pp-number token.
fn is_ppnumber_context(bytes: &[u8], pos: usize) -> bool {
    let mut j = pos;
    loop {
        let ch = bytes[j];
        if ch.is_ascii_alphanumeric() || ch == b'_' || ch == b'.' {
            if j == 0 {
                return ch.is_ascii_digit();
            }
            j -= 1;
        } else if (ch == b'+' || ch == b'-')
            && j >= 1
            && matches!(bytes[j - 1], b'e' | b'E' | b'p' | b'P')
        {
            if j < 2 {
                return false;
            }
            j -= 2;
        } else {
            let start = bytes[j + 1];
            return start.is_ascii_digit()
                || (start == b'.' && j + 2 <= pos && bytes[j + 2].is_ascii_digit());
        }
    }
}

/// Extract the trailing identifier from a string, if it ends with one.
/// Returns Some(ident) if the string ends with an identifier (skipping trailing whitespace).
/// Returns None if the trailing identifier is blue-painted (preceded by \x01 marker).
/// Operates on bytes for performance (no Vec<char> allocation).
fn extract_trailing_ident(s: &str) -> Option<String> {
    let bytes = s.trim_end().as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let end = bytes.len();
    if !is_ident_cont_byte(bytes[end - 1]) {
        return None;
    }
    let mut start = end - 1;
    while start > 0 && is_ident_cont_byte(bytes[start - 1]) {
        start -= 1;
    }
    if !is_ident_start_byte(bytes[start]) {
        return None;
    }
    // Check for blue-paint marker immediately before the identifier
    if start > 0 && bytes[start - 1] == BLUE_PAINT_MARKER {
        return None;
    }
    Some(bytes_to_str(bytes, start, end).to_string())
}

/// Check if a string contains a given identifier as a standalone token
/// (not part of a larger identifier). Used to detect whether a function-like
/// macro name was already present in the pre-rescan body, indicating that
/// barrier tokens after it (like EMPTY()) were intentional and the identifier
/// should not be connected to trailing `(` from subsequent source tokens.
fn contains_standalone_ident(s: &str, ident: &str) -> bool {
    let s_bytes = s.as_bytes();
    let ident_bytes = ident.as_bytes();
    let ident_len = ident_bytes.len();
    if ident_len == 0 || s_bytes.len() < ident_len {
        return false;
    }
    let mut i = 0;
    while i + ident_len <= s_bytes.len() {
        if &s_bytes[i..i + ident_len] == ident_bytes {
            // Check that the character before is not an ident character
            let before_ok = i == 0 || !is_ident_cont_byte(s_bytes[i - 1]);
            // Check that the character after is not an ident character
            let after_ok =
                i + ident_len >= s_bytes.len() || !is_ident_cont_byte(s_bytes[i + ident_len]);
            if before_ok && after_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Stringify a macro argument per C11 6.10.3.2.
/// Operates on bytes to avoid Vec<char> allocation.
fn stringify_arg(arg: &str) -> String {
    let trimmed = arg.trim();
    let mut result = String::with_capacity(64);
    let bytes = trimmed.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        // Skip blue-paint markers (they must not appear in stringified output)
        if bytes[i] == BLUE_PAINT_MARKER || bytes[i] == TOKEN_BOUNDARY {
            i += 1;
            continue;
        }

        // Collapse whitespace sequences to a single space
        if bytes[i] == b' ' || bytes[i] == b'\t' || bytes[i] == b'\n' {
            if !result.is_empty() {
                result.push(' ');
            }
            while i < len && (bytes[i] == b' ' || bytes[i] == b'\t' || bytes[i] == b'\n') {
                i += 1;
            }
            continue;
        }

        // Stringification escapes quotes and backslashes in literal tokens,
        // but preserves their payload bytes (including UTF-8 and whitespace).
        if matches!(bytes[i], b'"' | b'\'') && !is_digit_separator(bytes, i) {
            let end = skip_literal_bytes(bytes, i, bytes[i]);
            for ch in trimmed[i..end].chars() {
                if matches!(ch, '"' | '\\') {
                    result.push('\\');
                }
                result.push(ch);
            }
            i = end;
            continue;
        }

        let Some(ch) = trimmed[i..].chars().next() else {
            break;
        };
        result.push(ch);
        i += ch.len_utf8();
    }

    // Trim trailing space
    if result.ends_with(' ') {
        result.pop();
    }

    result
}

/// Why a `#define` line could not be turned into a [`MacroDef`].
///
/// The messages follow cpplib's wording, so a build log reads the same under
/// GCC and lccc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefineError {
    /// `#define` with nothing after it.
    NoName,
    /// The macro name starts with a character that cannot start an identifier.
    NotIdentifier,
    /// A name starting with a backslash or a non-ASCII byte (a universal
    /// character name or UTF-8 identifier). lccc has never defined these;
    /// the directive is skipped without a diagnostic, as before.
    UnsupportedName,
    /// A parameter name was required; the payload is the offending token
    /// (empty at the end of the line).
    ExpectedParamName(String),
    /// After a parameter name only `,` or `)` may follow.
    ExpectedCommaOrParen(String),
    /// The parameter list runs to the end of the line.
    MissingCloseParen,
    /// `...` must be followed by `)`.
    ExpectedCloseAfterEllipsis,
    /// The same parameter name appears twice.
    DuplicateParam(String),
}

impl DefineError {
    /// The diagnostic text, in cpplib's wording.
    pub fn message(&self) -> String {
        match self {
            DefineError::NoName => "no macro name given in #define directive".to_string(),
            DefineError::NotIdentifier => "macro names must be identifiers".to_string(),
            DefineError::UnsupportedName => "unsupported macro name".to_string(),
            DefineError::ExpectedParamName(t) if t.is_empty() => {
                "expected parameter name before end of line".to_string()
            }
            DefineError::ExpectedParamName(t) => format!("expected parameter name, found \"{t}\""),
            DefineError::ExpectedCommaOrParen(t) => format!("expected ',' or ')', found \"{t}\""),
            DefineError::MissingCloseParen => "expected ')' before end of line".to_string(),
            DefineError::ExpectedCloseAfterEllipsis => "expected ')' after \"...\"".to_string(),
            DefineError::DuplicateParam(n) => format!("duplicate macro parameter \"{n}\""),
        }
    }
}

/// The text of the preprocessing token starting at `bytes[i]`, for diagnostics.
///
/// This is only used to name the offending token in an error message, so it
/// follows the usual maximal-munch spellings without being a full lexer.
fn diagnostic_token(line: &str, i: usize) -> String {
    let bytes = line.as_bytes();
    let b = bytes[i];
    let mut j = i + 1;
    if b.is_ascii_digit() || (b == b'.' && bytes.get(j).is_some_and(|c| c.is_ascii_digit())) {
        // pp-number: digits, letters, '_', '.', and a sign after an exponent.
        while j < bytes.len() {
            let c = bytes[j];
            let exp_sign =
                (c == b'+' || c == b'-') && matches!(bytes[j - 1], b'e' | b'E' | b'p' | b'P');
            if c.is_ascii_alphanumeric() || c == b'_' || c == b'.' || exp_sign {
                j += 1;
            } else {
                break;
            }
        }
    } else if b == b'"' || b == b'\'' {
        while j < bytes.len() && bytes[j] != b {
            if bytes[j] == b'\\' && j + 1 < bytes.len() {
                j += 1;
            }
            j += 1;
        }
        j = (j + 1).min(bytes.len());
    } else if b >= 0x80 {
        while j < bytes.len() && !line.is_char_boundary(j) {
            j += 1;
        }
    } else {
        const THREE: [&str; 4] = ["<<=", ">>=", "...", "%:%"];
        const TWO: [&str; 22] = [
            "->", "++", "--", "<<", ">>", "<=", ">=", "==", "!=", "&&", "||", "*=", "/=", "%=",
            "+=", "-=", "&=", "^=", "|=", "##", "::", "<:",
        ];
        let rest = &line[i..];
        if let Some(t) = THREE.iter().find(|t| rest.starts_with(**t)) {
            j = i + t.len();
        } else if let Some(t) = TWO.iter().find(|t| rest.starts_with(**t)) {
            j = i + t.len();
        }
    }
    line[i..j.min(line.len())].to_string()
}

/// Parse the text after `#define` (the macro name, an optional parameter list
/// and the body) into a [`MacroDef`].
///
/// Every byte of a parameter list is either consumed or reported: a malformed
/// list is an error at the definition, never a loop and never a silently
/// different macro. The accepted grammar is cpplib's: `()`, `(a, b)`,
/// `(a, ...)`, `(...)` and the GNU named variadic `(args...)` / `(args ...)`.
pub fn try_parse_define(line: &str) -> Result<MacroDef, DefineError> {
    let line = line.trim();
    if line.is_empty() {
        return Err(DefineError::NoName);
    }

    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    // Parse macro name
    if !is_ident_start_byte(bytes[0]) {
        return Err(if bytes[0] == b'\\' || bytes[0] >= 0x80 {
            DefineError::UnsupportedName
        } else {
            DefineError::NotIdentifier
        });
    }
    while i < len && is_ident_cont_byte(bytes[i]) {
        i += 1;
    }
    let name = bytes_to_str(bytes, 0, i).to_string();

    // Function-like only when the opening paren follows the name immediately.
    if i < len && bytes[i] == b'(' {
        i += 1; // skip '('
        let mut params: Vec<String> = Vec::with_capacity(8);
        let mut is_variadic = false;
        let mut has_named_variadic = false;

        #[derive(Clone, Copy, PartialEq)]
        enum Expect {
            /// Directly after `(`: a name, `...` or `)`.
            NameOrClose,
            /// After a comma: a name or `...`.
            Name,
            /// After a name: `,`, `...` (named variadic) or `)`.
            CommaOrClose,
        }
        let mut expect = Expect::NameOrClose;

        let skip_ws = |i: &mut usize| {
            while *i < len && matches!(bytes[*i], b' ' | b'\t' | 0x0b | 0x0c) {
                *i += 1;
            }
        };
        let ellipsis_at = |i: usize| bytes[i..].starts_with(b"...");

        loop {
            skip_ws(&mut i);
            if i >= len {
                return Err(match expect {
                    Expect::CommaOrClose => DefineError::MissingCloseParen,
                    _ => DefineError::ExpectedParamName(String::new()),
                });
            }
            let c = bytes[i];
            match expect {
                Expect::NameOrClose | Expect::Name => {
                    if c == b')' && expect == Expect::NameOrClose {
                        i += 1;
                        break;
                    }
                    if ellipsis_at(i) {
                        i += 3;
                        is_variadic = true;
                        skip_ws(&mut i);
                        if i < len && bytes[i] == b')' {
                            i += 1;
                            break;
                        }
                        return Err(DefineError::ExpectedCloseAfterEllipsis);
                    }
                    if !is_ident_start_byte(c) {
                        return Err(DefineError::ExpectedParamName(diagnostic_token(line, i)));
                    }
                    let start = i;
                    while i < len && is_ident_cont_byte(bytes[i]) {
                        i += 1;
                    }
                    let param = bytes_to_str(bytes, start, i);
                    if params.iter().any(|p| p == param) {
                        return Err(DefineError::DuplicateParam(param.to_string()));
                    }
                    params.push(param.to_string());
                    expect = Expect::CommaOrClose;
                }
                Expect::CommaOrClose => {
                    if c == b',' {
                        i += 1;
                        expect = Expect::Name;
                    } else if c == b')' {
                        i += 1;
                        break;
                    } else if ellipsis_at(i) {
                        // GNU named variadic: `args...` or `args ...`.
                        i += 3;
                        is_variadic = true;
                        has_named_variadic = true;
                        skip_ws(&mut i);
                        if i < len && bytes[i] == b')' {
                            i += 1;
                            break;
                        }
                        return Err(DefineError::ExpectedCloseAfterEllipsis);
                    } else {
                        return Err(DefineError::ExpectedCommaOrParen(diagnostic_token(line, i)));
                    }
                }
            }
        }

        // Rest is the body
        let body = if i < len {
            line[i..].trim().to_string()
        } else {
            String::new()
        };

        Ok(MacroDef {
            paste_origins: Default::default(),
            name,
            is_function_like: true,
            params,
            is_variadic,
            has_named_variadic,
            body,
        })
    } else {
        // Object-like macro
        let body = if i < len {
            line[i..].trim().to_string()
        } else {
            String::new()
        };

        Ok(MacroDef {
            paste_origins: Default::default(),
            name,
            is_function_like: false,
            params: Vec::new(),
            is_variadic: false,
            has_named_variadic: false,
            body,
        })
    }
}

/// Parse a #define directive line and return a MacroDef.
/// The line should be the text after `#define ` (with leading whitespace stripped).
/// Operates on bytes for performance.
pub fn parse_define(line: &str) -> Option<MacroDef> {
    try_parse_define(line).ok()
}

/// Inline integer-to-string formatting buffer.
/// Avoids heap allocation for small integers (which __LINE__, __COUNTER__ produce).
mod itoa {
    pub struct Buffer {
        bytes: [u8; 20], // enough for u64::MAX
        len: usize,
    }

    impl Buffer {
        pub fn new() -> Self {
            Buffer {
                bytes: [0u8; 20],
                len: 0,
            }
        }

        pub fn format(&mut self, mut n: usize) -> &str {
            if n == 0 {
                self.bytes[0] = b'0';
                self.len = 1;
                return std::str::from_utf8(&self.bytes[..1])
                    .expect("digit buffer is not valid UTF-8");
            }
            let mut pos = 20;
            while n > 0 {
                pos -= 1;
                self.bytes[pos] = b'0' + (n % 10) as u8;
                n /= 10;
            }
            self.len = 20 - pos;
            // Shift to beginning for simpler return
            self.bytes.copy_within(pos..20, 0);
            // All bytes are ASCII digits (b'0'..=b'9'), which are valid UTF-8.
            std::str::from_utf8(&self.bytes[..self.len]).expect("digit buffer is not valid UTF-8")
        }
    }
}

/// The index just past `( )` (blanks allowed) starting at `i`, if the text
/// there is an empty argument list.
fn empty_call_parens(bytes: &[u8], mut i: usize) -> Option<usize> {
    let skip = |mut j: usize| {
        while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
            j += 1;
        }
        j
    };
    i = skip(i);
    if bytes.get(i) != Some(&b'(') {
        return None;
    }
    i = skip(i + 1);
    if bytes.get(i) != Some(&b')') {
        return None;
    }
    Some(i + 1)
}

#[cfg(test)]
mod token_boundary_tests {
    use super::{MacroDef, MacroTable};

    fn table() -> MacroTable {
        let mut t = MacroTable::new();
        for (name, params, body) in [
            ("MAJOR", None, "1"),
            ("MINOR", None, "5"),
            ("PATCH", None, "7"),
            ("I", None, "13"),
            ("L", None, "27"),
            ("PLUS", None, "+"),
            ("Q", Some("x"), "#x"),
            ("S", Some("x"), "Q(x)"),
            ("F", Some("x"), "x.MINOR.PATCH"),
            ("CAT", Some("x,y"), "x ## y"),
            ("XCAT", Some("x,y"), "CAT(x,y)"),
        ] {
            t.define(MacroDef {
                paste_origins: Default::default(),
                name: name.into(),
                is_function_like: params.is_some(),
                params: params
                    .map(|p| p.split(',').map(str::to_string).collect())
                    .unwrap_or_default(),
                is_variadic: false,
                has_named_variadic: false,
                body: body.into(),
            });
        }
        t
    }

    #[test]
    fn macro_formed_pragmas_strip_new_metadata_without_reexpanding_operands() {
        let mut t = table();
        t.define(MacroDef {
            paste_origins: Default::default(),
            name: "P".into(),
            is_function_like: false,
            params: Vec::new(),
            is_variadic: false,
            has_named_variadic: false,
            body: "_Pragma".into(),
        });
        for operand in ["GCC diagnostic push", "GCC diagnostic pop"] {
            let result = t.expand_line(&format!("P(\"{operand}\")"));
            assert!(result.contains(&format!("#pragma {operand}")), "{result:?}");
            assert!(!result.contains('\x01'), "{result:?}");
        }
        let result = t.expand_line("P(\"message(\\\"é  \x01\\\")\")");
        assert!(
            result.contains("#pragma message (\"é  \x01\")"),
            "{result:?}"
        );
        let result = t.expand_line("P(\"message __COUNTER__\")");
        assert!(result.contains("#pragma message 0"), "{result:?}");
        assert_eq!(t.expand_line("__COUNTER__"), "1");
    }

    #[test]
    fn internal_markers_preserve_literal_payloads() {
        let t = table();
        for marker in ['\x01', '\x02', '\x03', '\x04'] {
            for quote in ['"', '\''] {
                let input = format!("{quote}{marker}{quote}");
                assert_eq!(t.expand_line(&input), input);
                let pasted = format!("CAT(,{input})");
                assert_eq!(t.expand_line(&pasted), input);
            }
            let input = format!("Q(\"{marker}\")");
            assert_eq!(t.expand_line(&input), format!("\"\\\"{marker}\\\"\""));
        }
        // Escape-aware scanning must not mistake the escaped quote for the end.
        let input = "\"a\\\"\x04z\" PLUS+";
        assert_eq!(t.expand_line(input), "\"a\\\"\x04z\" + +");
        assert_eq!(super::strip_blue_paint("\x01x \"\x01\""), "x \"\x01\"");
    }

    #[test]
    fn stringification_preserves_utf8_and_literal_whitespace() {
        let t = table();
        for input in ["\"éλ😀\"", "'é'", "\"a  b\\\"c\\\\d\""] {
            let escaped = input.replace('\\', "\\\\").replace('"', "\\\"");
            assert_eq!(
                t.expand_line(&format!("Q({input})")),
                format!("\"{escaped}\"")
            );
            assert_eq!(
                t.expand_line(&format!("S({input})")),
                format!("\"{escaped}\"")
            );
        }
    }

    #[test]
    fn synthetic_token_boundaries_are_not_stringification_whitespace() {
        let t = table();
        for (input, expected) in [
            ("S(MAJOR.MINOR.PATCH)", "\"1.5.7\""),
            ("S(F(MAJOR))", "\"1.5.7\""),
            ("S(MAJOR.MINOR . PATCH)", "\"1.5 . 7\""),
            ("S(PLUS+)", "\"++\""),
            ("S(PLUS +)", "\"+ +\""),
            ("S(XCAT(MAJOR,MINOR))", "\"15\""),
        ] {
            assert_eq!(t.expand_line(input), expected, "{input}");
        }
    }

    #[test]
    fn real_pp_numbers_remain_single_tokens_and_final_boundaries_survive() {
        let t = table();
        for token in ["1.I", "15.IF", "0x1p2", "10L"] {
            assert_eq!(
                t.expand_line(&format!("S({token})")),
                format!("\"{token}\"")
            );
        }
        assert_eq!(t.expand_line("PLUS+"), "+ +");
        assert_eq!(t.expand_line("MAJOR.2"), "1 .2");
        assert_eq!(t.expand_line("F(MAJOR)"), "1 . 5 . 7");
    }
}

#[cfg(test)]
mod invocation_continuation_tests {
    use super::{MacroDef, MacroTable};

    fn table() -> MacroTable {
        let mut t = MacroTable::new();
        for (name, params, body) in [
            ("f", Some("a"), "f(2 * (a))"),
            ("g", None, "f"),
            ("h", None, "g(~"),
            ("LP", None, "("),
            ("twice", Some("a"), "a + a"),
        ] {
            t.define(MacroDef {
                paste_origins: Default::default(),
                name: name.into(),
                is_function_like: params.is_some(),
                params: params
                    .map(|p| p.split(',').map(str::to_string).collect())
                    .unwrap_or_default(),
                is_variadic: false,
                has_named_variadic: false,
                body: body.into(),
            });
        }
        t
    }

    #[test]
    fn a_replacement_list_that_opens_an_invocation_is_completed_from_the_source() {
        let t = table();
        // `h` expands to `g(~` -> `f(~`, whose argument list continues in the
        // source: `h 5);` must become `f(2 * (~ 5));` (C11 6.10.3.4p1).
        //
        // The tail is the shortest prefix of the source that CLOSES the open
        // argument list, so it ends at `)` and not one byte further: the `;`
        // belongs to the enclosing scan, which is why the expansion keeps it
        // outside the substituted argument. Absorbing it would splice the
        // statement terminator into the argument list.
        let source = b" 5);\n";
        let tail = t
            .unclosed_invocation_tail("g(~", source, 0)
            .expect("the `(` a replacement list opened must absorb the source that closes it");
        assert_eq!(&source[..tail], b" 5)");
        // Token identity, not spacing: the separators the preprocessor emits
        // between tokens are its own business (the exact `-E` text is pinned
        // against gcc-16 and clang-23 by check_frontend_preprocessor_rules.sh).
        let expanded = t.expand_line("h 5);");
        let tokens: String = expanded.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(tokens, "f(2*(~5));");
    }

    #[test]
    fn a_bare_token_paren_is_not_an_invocation() {
        let t = table();
        // `LP` opens a paren but names no macro before it, so nothing is
        // absorbed: the following tokens still belong to the enclosing scan.
        assert_eq!(t.unclosed_invocation_tail("(", b" twice(3))\n", 0), None);
        assert_eq!(t.expand_line("LP twice(3))").trim(), "( 3 + 3)");
    }

    #[test]
    fn a_balanced_replacement_list_absorbs_nothing() {
        let t = table();
        assert_eq!(t.unclosed_invocation_tail("f(2 * (a))", b" 5)", 0), None);
    }

    #[test]
    fn an_unterminated_argument_list_at_end_of_input_is_not_absorbed() {
        let t = table();
        // No closing `)` anywhere: leave the text alone rather than inventing
        // one (the enclosing scan will diagnose or pass it on verbatim).
        assert_eq!(t.unclosed_invocation_tail("g(~", b" 5", 0), None);
    }
}

#[cfg(test)]
mod builtin_table_tests {
    use super::*;

    /// The builtin table is the only place a builtin is declared, and every mask
    /// the preprocessor consults is derived from it. These assertions are what
    /// makes that derivation trustworthy: a name that does not follow the
    /// `__NAME__` convention, or a length that outgrows the mask array, would
    /// make one mask silently disagree with the table.
    #[test]
    fn the_builtin_table_describes_itself_consistently() {
        assert_eq!(
            BUILTINS.len(),
            8,
            "bump BUILTIN_DYNAMIC_MASK's type if more"
        );
        for (index, (name, dynamic)) in BUILTINS.iter().enumerate() {
            assert!(name.starts_with("__") && name.ends_with("__"), "{name}");
            assert!(name.len() < 24, "{name} must fit BUILTIN_LEN_MASKS");
            assert_eq!(builtin_bit(name), Some(1 << index), "{name}");
            assert_eq!(is_dynamic_builtin(name), *dynamic, "{name}");
            assert_eq!(
                BUILTIN_LEN_MASKS[name.len()] & (1 << index),
                1 << index,
                "{name}"
            );
        }
        // Seven dynamic entries (everything but `__BASE_FILE__`, which is
        // installed once), and the mask says exactly which.
        assert_eq!(BUILTIN_DYNAMIC_MASK.count_ones(), 7);
        // Names that share no length with a builtin are rejected by one load,
        // and names that look like builtins are rejected by the comparison.
        for ordinary in ["x", "FOO", "__FILE___", "__file__", "__LINE", "_Pragma", ""] {
            assert_eq!(builtin_bit(ordinary), None, "{ordinary}");
            assert!(!is_dynamic_builtin(ordinary), "{ordinary}");
        }
        // `__BASE_FILE__` is a builtin that is *not* dynamic: it is installed
        // once, so it has no per-token value to expand and no `#undef` to
        // defend against.
        assert_eq!(builtin_bit("__BASE_FILE__"), Some(1 << 1));
        assert!(!is_dynamic_builtin("__BASE_FILE__"));
    }
}

#[cfg(test)]
mod query_operator_lifetime_tests {
    use super::*;

    fn def(name: &str, body: &str) -> MacroDef {
        MacroDef {
            paste_origins: Default::default(),
            name: name.to_string(),
            is_function_like: true,
            params: vec!["x".to_string()],
            is_variadic: false,
            has_named_variadic: false,
            body: body.to_string(),
        }
    }

    #[test]
    fn undef_withdraws_every_query_operator_until_redefined() {
        for name in [
            "__has_builtin",
            "__has_attribute",
            "__has_c_attribute",
            "__has_feature",
            "__has_extension",
            "__has_include",
            "__has_include_next",
            "__has_embed",
            "__has_warning",
            "__building_module",
        ] {
            let mut t = MacroTable::new();
            assert!(t.is_defined(name), "{name} initially defined");
            assert!(t.query_operator_active(name), "{name} initially active");
            t.undefine(name);
            assert!(!t.is_defined(name), "{name} suppressed");
            assert!(!t.query_operator_active(name), "{name} inactive");
            t.define(def(name, "7"));
            assert!(t.is_defined(name), "{name} user macro defined");
            assert!(!t.query_operator_active(name), "{name} user macro wins");
            t.undefine(name);
            assert!(!t.is_defined(name), "{name} user macro removed");
            assert!(!t.query_operator_active(name), "{name} stays suppressed");
        }
    }

    #[test]
    fn push_pop_restores_operator_suppression_state() {
        let mut t = MacroTable::new();
        let active = t.snapshot_definition("__has_feature");
        t.undefine("__has_feature");
        let suppressed = t.snapshot_definition("__has_feature");
        t.restore_definition("__has_feature", active);
        assert!(t.query_operator_active("__has_feature"));
        t.undefine("__has_feature");
        t.define(def("__has_feature", "7"));
        t.restore_definition("__has_feature", suppressed);
        assert!(!t.is_defined("__has_feature"));
        assert!(t.builtin_suppressed("__has_feature"));
    }

    #[test]
    fn ordinary_macros_do_not_gain_operator_lifetime_rules() {
        let mut t = MacroTable::new();
        assert!(!t.is_defined("MY_QUERY"));
        t.undefine("MY_QUERY");
        assert!(!t.builtin_suppressed("MY_QUERY"));
        assert!(!t.query_operator_active("MY_QUERY"));
        t.define(def("MY_QUERY", "7"));
        assert!(t.is_defined("MY_QUERY"));
        assert!(!t.query_operator_active("MY_QUERY"));
    }

    fn obj(name: &str, body: &str) -> MacroDef {
        MacroDef {
            paste_origins: Default::default(),
            name: name.to_string(),
            is_function_like: false,
            params: Vec::new(),
            is_variadic: false,
            has_named_variadic: false,
            body: body.to_string(),
        }
    }

    #[test]
    fn raw_query_operands_survive_direct_alias_and_prescan_expansion() {
        let mut t = MacroTable::new();
        t.define(obj("M", "foo bar"));
        t.define(obj("W", "\"-Wcpp\""));
        // The resolver, not the line expander, owns the operand rule.
        assert_eq!(
            t.expand_line("__building_module(M)"),
            "__building_module(M)"
        );
        assert_eq!(t.expand_line("__has_warning(W)"), "__has_warning(W)");
        assert_eq!(t.expand_line("__has_feature(M)"), "__has_feature(M)");
        t.define(obj("BM", "__building_module"));
        t.define(obj("HW", "__has_warning"));
        assert_eq!(t.expand_line("BM(M)"), "__building_module(M)");
        assert_eq!(t.expand_line("HW(W)"), "__has_warning(W)");
        t.define(def("ID", "x"));
        assert_eq!(
            t.expand_line("ID(__building_module(M))"),
            "__building_module(M)"
        );
        // Missing-`(` recovery absorbs exactly one raw identifier operand.
        assert_eq!(t.expand_line("__building_module M"), "__building_module M");
    }

    #[test]
    fn user_macros_and_suppression_disable_raw_operand_protection() {
        let mut t = MacroTable::new();
        t.define(obj("M", "foo bar"));
        t.define(def("__building_module", "7"));
        assert_eq!(t.expand_line("__building_module(M)"), "7");
        t.undefine("__building_module");
        // Withdrawn operator is an ordinary identifier; M expands normally.
        assert_eq!(
            t.expand_line("__building_module(M)"),
            "__building_module(foo bar)"
        );
    }

    #[test]
    fn clang_missing_paren_shields_one_raw_token_and_stops_rescan() {
        let mut t = MacroTable::new();
        t.define(obj("W", "\"-Wcpp\""));
        t.define(obj("M", "foo bar"));
        t.define(def("F", "99"));
        // The raw token, not its replacement, reaches the resolver.
        assert_eq!(t.expand_line("__has_warning W"), "__has_warning W");
        assert_eq!(t.expand_line("__building_module M"), "__building_module M");
        // Only the identifier token is absorbed; the following `(1)` survives.
        assert_eq!(
            t.expand_line("__building_module F(1)"),
            "__building_module F(1)"
        );
        t.define(obj("BM", "__building_module"));
        assert_eq!(t.expand_line("BM F(1)"), "__building_module F(1)");
        // A function-like macro whose replacement ends in the operator must not
        // rescan the absorbed token as a trailing macro invocation.
        t.define(def("Q", "__building_module"));
        assert_eq!(t.expand_line("Q() F(1)"), "__building_module F(1)");
    }

    #[test]
    fn gcc_missing_paren_expands_following_tokens_normally() {
        let mut t = MacroTable::new();
        t.define(obj("M", "foo bar"));
        t.define(def("F", "99"));
        // GCC persona: the resolver absorbs one *expanded* token, so the macro
        // expander must not shield the operand.
        assert_eq!(
            t.expand_line("__has_feature M(1)"),
            "__has_feature foo bar(1)"
        );
        assert_eq!(t.expand_line("__has_builtin F(1)"), "__has_builtin 99");
    }

    #[test]
    fn query_arg_end_is_literal_aware_and_bounded() {
        assert_eq!(MacroTable::query_arg_end(b"(a(b))", 0), 6);
        assert_eq!(MacroTable::query_arg_end(b"(\")\")", 0), 5);
        assert_eq!(MacroTable::query_arg_end(b"(')')", 0), 5);
        assert_eq!(MacroTable::query_arg_end(b"(unterminated", 0), 13);
        assert_eq!(MacroTable::query_arg_end(b"(", 0), 1);
        assert_eq!(MacroTable::query_arg_end(b"(\"open)", 0), 7);
    }
}

#[cfg(test)]
mod define_parse_tests {
    use super::*;

    fn ok(line: &str) -> MacroDef {
        try_parse_define(line).unwrap_or_else(|e| panic!("{line:?} must parse: {}", e.message()))
    }

    fn err(line: &str) -> String {
        match try_parse_define(line) {
            Ok(def) => panic!("{line:?} must be rejected, got {def:?}"),
            Err(e) => e.message(),
        }
    }

    #[test]
    fn accepted_parameter_lists() {
        let d = ok("F() 1");
        assert!(d.is_function_like && d.params.is_empty() && !d.is_variadic);
        assert_eq!(d.body, "1");

        let d = ok("F( a , b )a+b");
        assert_eq!(d.params, ["a", "b"]);
        assert_eq!(d.body, "a+b");

        let d = ok("F(...) __VA_ARGS__");
        assert!(d.is_variadic && !d.has_named_variadic && d.params.is_empty());

        let d = ok("F(a, ...) x");
        assert!(d.is_variadic && !d.has_named_variadic);
        assert_eq!(d.params, ["a"]);

        // GNU named variadic, with and without a space before the ellipsis.
        for line in ["F(args...) args", "F(args ...) args", "F(args... ) args"] {
            let d = ok(line);
            assert!(d.is_variadic && d.has_named_variadic, "{line}");
            assert_eq!(d.params, ["args"], "{line}");
        }

        // A space before the parenthesis makes the macro object-like.
        let d = ok("X (a;b)");
        assert!(!d.is_function_like);
        assert_eq!(d.body, "(a;b)");
    }

    #[test]
    fn malformed_parameter_lists_are_rejected_with_cpplib_wording() {
        // The hang found by the mutation fuzzer: `;` was never consumed.
        assert_eq!(err("F(a;b) a"), "expected ',' or ')', found \";\"");
        assert_eq!(err("F(a,;) a"), "expected parameter name, found \";\"");
        // Two names without a comma used to be accepted as two parameters.
        assert_eq!(err("F(a b) a"), "expected ',' or ')', found \"b\"");
        assert_eq!(err("F(a,) a"), "expected parameter name, found \")\"");
        assert_eq!(err("F(,a) a"), "expected parameter name, found \",\"");
        assert_eq!(err("F(1) a"), "expected parameter name, found \"1\"");
        assert_eq!(
            err("F(0x1p+3) a"),
            "expected parameter name, found \"0x1p+3\""
        );
        assert_eq!(
            err("F(\"s\") a"),
            "expected parameter name, found \"\"s\"\""
        );
        assert_eq!(err("F(a+=b) a"), "expected ',' or ')', found \"+=\"");
    }

    #[test]
    fn unterminated_and_misplaced_lists() {
        assert_eq!(err("F(a"), "expected ')' before end of line");
        assert_eq!(err("F(a,"), "expected parameter name before end of line");
        assert_eq!(err("F("), "expected parameter name before end of line");
        assert_eq!(err("F(...x) y"), "expected ')' after \"...\"");
        assert_eq!(err("F(a...b) y"), "expected ')' after \"...\"");
        assert_eq!(err("F(a, a) y"), "duplicate macro parameter \"a\"");
        assert_eq!(err("F(a, b, a) y"), "duplicate macro parameter \"a\"");
    }

    #[test]
    fn missing_or_invalid_macro_names() {
        assert_eq!(err(""), "no macro name given in #define directive");
        assert_eq!(err("   "), "no macro name given in #define directive");
        assert_eq!(err("123 x"), "macro names must be identifiers");
        assert_eq!(err("+ x"), "macro names must be identifiers");
        // Names lccc has never defined keep their silent skip.
        assert!(matches!(
            try_parse_define("\\u00e9 1"),
            Err(DefineError::UnsupportedName)
        ));
        assert!(matches!(
            try_parse_define("é 1"),
            Err(DefineError::UnsupportedName)
        ));
        assert!(parse_define("\\u00e9 1").is_none());
    }

    /// The property behind the original hang: whatever the parameter list holds,
    /// the parser returns. Exhaustive over every string of up to four bytes drawn
    /// from the characters that matter, including multi-byte UTF-8.
    #[test]
    fn every_short_parameter_list_terminates() {
        let alphabet = ["a", "_", ",", ";", ")", " ", ".", "1", "\"", "é", "#", "\t"];
        let mut cases = vec![String::new()];
        let mut frontier = vec![String::new()];
        for _ in 0..4 {
            let mut next = Vec::new();
            for prefix in &frontier {
                for ch in alphabet {
                    next.push(format!("{prefix}{ch}"));
                }
            }
            cases.extend(next.iter().cloned());
            frontier = next;
        }
        let mut accepted = 0usize;
        for list in &cases {
            if let Ok(def) = try_parse_define(&format!("F({list}) body")) {
                accepted += 1;
                // An accepted definition has distinct identifier parameters only.
                assert!(def.is_function_like, "{list:?}");
                for (n, param) in def.params.iter().enumerate() {
                    assert!(param.bytes().all(is_ident_cont_byte), "{list:?}: {param:?}");
                    assert!(
                        !def.params[..n].contains(param),
                        "{list:?}: duplicate {param:?}"
                    );
                }
            }
        }
        assert!(accepted > 0 && accepted < cases.len());
    }
}
