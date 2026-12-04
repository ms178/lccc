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
    }
}
