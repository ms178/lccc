//! Sparse spelling provenance for dialect-sensitive encoding-token pastes.
//!
//! The macro engine still uses invocation locations for __LINE__. Diagnostic
//! spelling locations instead travel with the operand through prescan and
//! substitution, so a parameter and a definition token cannot contaminate each
//! other. No embedded markers or changes to replacement-list bytes are needed.
use super::{FxHashSet, MacroTable, pp_token_len};

#[derive(Debug, Clone)]
pub(crate) struct PrefixLocation {
    pub(super) file: String,
    pub(super) line: usize,
    pub(super) col: usize,
}
pub(crate) type PrefixOrigins = Vec<(usize, PrefixLocation)>;

impl MacroTable {
    pub(in crate::frontend::preprocessor) fn source_prefix_origins(
        &self,
        text: &str,
        start: usize,
    ) -> PrefixOrigins {
        // C23 accepts every encoding prefix this diagnostic checks. The
        // maps are also empty for overwhelmingly common prefix-free lines.
        if super::super::utils::dialect().c23()
            || !text.as_bytes().iter().any(|b| matches!(b, b'u' | b'U'))
        {
            return Vec::new();
        }
        let mut positions = Vec::new();
        let mut i = 0;
        while i < text.len() {
            let len = pp_token_len(text.as_bytes(), i, true).max(1);
            let end = (i + len).min(text.len());
            if matches!(text.get(i..end), Some("u" | "U" | "u8")) {
                let offset = start + i;
                positions.push((
                    i,
                    PrefixLocation {
                        file: self.source_filename.trim_matches('"').to_string(),
                        line: self.resolve_line(offset),
                        col: self.line_resolver.borrow().column_at(
                            self.line_offset_base.get() + offset,
                            self.line_column_origin.get(),
                        ),
                    },
                ));
            }
            i = end;
        }
        positions
    }

    pub(super) fn input_prefix_slice(&self, start: usize, end: usize) -> PrefixOrigins {
        self.paste_input
            .borrow()
            .iter()
            .filter(|(offset, _)| start <= *offset && *offset < end)
            .map(|(offset, loc)| (*offset - start, loc.clone()))
            .collect()
    }

    pub(super) fn expand_located(
        &self,
        text: &str,
        origins: PrefixOrigins,
        expanding: &mut FxHashSet<String>,
    ) -> String {
        // Keep spelling maps lexically scoped even if expansion unwinds. This
        // is deliberately independent of the builtin line pinning state.
        struct Restore<'a> {
            slot: &'a std::cell::RefCell<PrefixOrigins>,
            saved: PrefixOrigins,
        }
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                *self.slot.borrow_mut() = std::mem::take(&mut self.saved);
            }
        }
        let _restore = Restore {
            slot: &self.paste_input,
            saved: self.paste_input.replace(origins),
        };
        self.expand_text(text, expanding)
    }
}
