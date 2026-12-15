//! Dynamic string table builder for `.dynstr` section emission.
//!
//! Used by linkers that produce dynamically-linked executables (x86, i686, RISC-V).
//! Deduplicates strings and tracks offsets.

use crate::common::fx_hash::FxHashMap;

use super::symstr::SymStr;

/// Dynamic string table builder.
///
/// The output bytes are owned once in `data`. Lookup keys use `SymStr` so
/// common short symbol names stay inline instead of allocating a second copy
/// just to deduplicate `.dynstr` entries.
pub struct DynStrTab {
    data: Vec<u8>,
    offsets: FxHashMap<SymStr, usize>,
}

impl DynStrTab {
    pub fn new() -> Self {
        Self {
            data: vec![0],
            offsets: FxHashMap::default(),
        }
    }

    pub fn add(&mut self, s: &str) -> usize {
        if s.is_empty() {
            return 0;
        }
        if let Some(&off) = self.offsets.get(s) {
            return off;
        }
        let off = self.data.len();
        self.data.extend_from_slice(s.as_bytes());
        self.data.push(0);
        self.offsets.insert(SymStr::new(s), off);
        off
    }

    pub fn get_offset(&self, s: &str) -> usize {
        if s.is_empty() {
            0
        } else {
            self.offsets.get(s).copied().unwrap_or(0)
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }
}

#[cfg(test)]
mod tests {
    use super::DynStrTab;

    #[test]
    fn deduplicates_inline_and_heap_keys_with_borrowed_lookups() {
        let mut strings = DynStrTab::new();
        let short = "short_symbol";
        let long = "a_dynamic_symbol_name_longer_than_twenty_three_bytes";

        let short_offset = strings.add(short);
        let long_offset = strings.add(long);
        assert_eq!(strings.add(short), short_offset);
        assert_eq!(strings.add(long), long_offset);
        assert_eq!(strings.get_offset(short), short_offset);
        assert_eq!(strings.get_offset(long), long_offset);
        assert_eq!(strings.offsets.len(), 2);
        assert!(
            strings
                .offsets
                .keys()
                .any(|key| key.as_str() == short && key.is_inline())
        );
        assert!(
            strings
                .offsets
                .keys()
                .any(|key| key.as_str() == long && !key.is_inline())
        );

        let mut expected = vec![0];
        expected.extend_from_slice(short.as_bytes());
        expected.push(0);
        expected.extend_from_slice(long.as_bytes());
        expected.push(0);
        assert_eq!(strings.as_bytes(), expected);
    }
}
