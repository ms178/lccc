//! Diagnostic attributes belong to a declaration's lexical binding, not its
//! basename in a translation-unit-wide table. The parser and symbol table share
//! this small record; no lowering or ABI decisions depend on it.
use std::rc::Rc;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeclarationUse {
    /// Some("") is the attribute without a message, not the absence of one.
    pub deprecated: Option<Rc<str>>,
    pub unavailable: Option<Rc<str>>,
    pub warn_unused_result: bool,
    pub callable: CallableAttributes,
}

impl DeclarationUse {
    /// Merge a later declaration of the SAME entity. The caller must establish
    /// linkage/scope first; an unrelated shadow never inherits these fields.
    pub fn merge(&mut self, newer: &Self) {
        if newer.deprecated.is_some() {
            self.deprecated.clone_from(&newer.deprecated);
        }
        if newer.unavailable.is_some() {
            self.unavailable.clone_from(&newer.unavailable);
        }
        self.warn_unused_result |= newer.warn_unused_result;
        self.callable.merge(&newer.callable);
    }
}

/// Diagnostic-only contracts follow the callable's type, not an interned
/// signature. Empty records are represented by None on FunctionType.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallableAttributes {
    pub warn_unused_result: bool,
    /// None = absent, Some(empty) = all pointer parameters, otherwise one-based.
    pub nonnull: Option<Vec<usize>>,
    pub formats: Vec<FormatContract>,
    pub format_arg: Option<usize>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatStyle {
    Printf,
    Scanf,
    Strftime,
    Strfmon,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormatContract {
    pub style: FormatStyle,
    pub format_index: usize,
    /// One-based; zero is a va_list call whose actual arguments cannot be checked.
    pub first_argument: usize,
}
impl CallableAttributes {
    pub fn merge(&mut self, other: &Self) {
        self.warn_unused_result |= other.warn_unused_result;
        match (&mut self.nonnull, &other.nonnull) {
            (Some(old), Some(new)) if !old.is_empty() && !new.is_empty() => {
                old.extend(new.iter().copied());
                old.sort_unstable();
                old.dedup();
            }
            (None, Some(new)) => self.nonnull = Some(new.clone()),
            (Some(_), Some(new)) if new.is_empty() => self.nonnull = Some(Vec::new()),
            _ => {}
        }
        for format in &other.formats {
            if !self.formats.contains(format) {
                self.formats.push(format.clone());
            }
        }
        if other.format_arg.is_some() {
            self.format_arg = other.format_arg;
        }
    }
    pub fn marks_nonnull(&self, index: usize, ty: &crate::common::types::CType) -> bool {
        matches!(ty, crate::common::types::CType::Pointer(..))
            && self
                .nonnull
                .as_ref()
                .is_some_and(|indices| indices.is_empty() || indices.contains(&(index + 1)))
    }
}
impl DeclarationUse {
    pub fn callable_attributes(&self) -> CallableAttributes {
        let mut result = self.callable.clone();
        result.warn_unused_result |= self.warn_unused_result;
        result
    }
}
