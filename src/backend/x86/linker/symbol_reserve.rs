//! Bounded, duplicate-aware capacity planning for the global symbol map.
//!
//! The x86-64 linker registers direct input objects in command-line order.
//! Reserving each object's full non-local symbol count is safe, but it can
//! repeatedly grow and rehash the map when a link has many medium-sized
//! objects. A one-time sum of symbol-table counts avoids those growth steps,
//! but badly over-reserves when objects repeat the same names (common in
//! generated code and thin-LTO partitions).
//!
//! For larger input lists, a path-stratified sample first screens for links
//! with enough distinct names to justify pre-sizing. A fixed-memory
//! HyperLogLog sketch estimates the sample's name diversity, including the
//! unversioned aliases created for `@@` definitions. When the sample is both
//! large and diverse, a metadata-only pass counts global symbol-table entries
//! across direct ET_REL inputs and projects distinct cardinality from that
//! sample density. The estimate is deliberately only a capacity hint:
//! malformed, unsupported, archived or too-large inputs are skipped, and the
//! existing per-object `reserve` remains the correctness-independent fallback.
//!
//! Sampling is bounded to 4 input paths and 32 names per global symbol table
//! in each sampled object (with a 4 KiB sketch, a 16-symtab ceiling, and a
//! 32 MiB per-table cap).
//! It is disabled for short input lists, where extra file reads cannot pay for
//! themselves. No link ordering or symbol-resolution decision uses this
//! estimate.

use std::fs::File;
use std::hash::{Hash, Hasher};

use crate::common::fx_hash::FxHasher;

const MIN_INPUT_PATHS: usize = 32;
const MIN_OBJECT_FILES: usize = 8;
const MIN_SAMPLE_OBJECTS: usize = 4;
const MAX_SAMPLE_PATHS: usize = 4;
const SAMPLE_SYMBOLS_PER_OBJECT: u64 = 32;
const MIN_SAMPLE_NAMES: u64 = 64;
const MIN_SAMPLE_DIVERSITY: f64 = 0.70;
const MIN_RESERVE: usize = 4_096;
const MAX_RESERVE_HINT: usize = 1 << 20;
const MAX_SECTION_HEADERS: u64 = 1 << 20;
const MAX_SYMTABS: usize = 16;
const MAX_TABLE_BYTES: u64 = 32 * 1024 * 1024;
const ELF64_HEADER_SIZE: usize = 64;
const ELF64_SECTION_SIZE: usize = 64;
const ELF64_SYMBOL_SIZE: u64 = 24;
const ET_REL: u16 = 1;
const EM_X86_64: u16 = 62;
const SHN_UNDEF: u16 = 0;
const SHT_SYMTAB: u32 = 2;
const SHT_STRTAB: u32 = 3;
const SHF_COMPRESSED: u64 = 0x800;
const STT_SECTION: u8 = 3;
const STT_FILE: u8 = 4;

const HLL_PRECISION: u32 = 12;
const HLL_REGISTER_COUNT: usize = 1 << HLL_PRECISION;
const HLL_ALPHA: f64 = 0.7213 / (1.0 + 1.079 / HLL_REGISTER_COUNT as f64);

struct CardinalitySketch {
    registers: [u8; HLL_REGISTER_COUNT],
    seen: u64,
    observations: u64,
    alias_observations: u64,
}

impl Default for CardinalitySketch {
    fn default() -> Self {
        Self {
            registers: [0; HLL_REGISTER_COUNT],
            seen: 0,
            observations: 0,
            alias_observations: 0,
        }
    }
}

impl CardinalitySketch {
    fn add_name(&mut self, name: &str) {
        self.add_name_with_alias(name, true);
    }

    fn add_name_with_alias(&mut self, name: &str, may_create_alias: bool) {
        if name.is_empty() {
            return;
        }
        self.observations = self.observations.saturating_add(1);
        let mut hasher = FxHasher::default();
        name.hash(&mut hasher);
        self.add_hash(avalanche(hasher.finish()));

        // A defined default-version symbol also creates a bare-name alias in
        // the global map. Include the alias occurrence in the diversity
        // denominator; the sketch deduplicates overlap with other definitions.
        if may_create_alias
            && let Some(separator) = name.find("@@")
            && separator != 0
        {
            self.alias_observations = self.alias_observations.saturating_add(1);
            let mut alias_hasher = FxHasher::default();
            name[..separator].hash(&mut alias_hasher);
            self.add_hash(avalanche(alias_hasher.finish()));
        }
    }

    fn observations_with_aliases(&self) -> u64 {
        self.observations.saturating_add(self.alias_observations)
    }

    fn add_hash(&mut self, hash: u64) {
        self.seen = self.seen.saturating_add(1);
        let bucket = (hash >> (64 - HLL_PRECISION)) as usize;
        let tail = hash << HLL_PRECISION;
        let rank = (tail.leading_zeros() + 1).min(64 - HLL_PRECISION + 1) as u8;
        self.registers[bucket] = self.registers[bucket].max(rank);
    }

    fn merge(&mut self, other: &Self) {
        for (register, &incoming) in self.registers.iter_mut().zip(&other.registers) {
            *register = (*register).max(incoming);
        }
        self.seen = self.seen.saturating_add(other.seen);
        self.observations = self.observations.saturating_add(other.observations);
        self.alias_observations = self
            .alias_observations
            .saturating_add(other.alias_observations);
    }

    fn estimate(&self) -> usize {
        if self.seen == 0 {
            return 0;
        }
        let m = HLL_REGISTER_COUNT as f64;
        // The observed count is an upper bound on cardinality. For bounded
        // samples in HLL's small range, linear counting needs only the zero
        // registers; avoid the harmonic sum and 4,096 `powi` calls.
        if self.seen as f64 <= 2.5 * m {
            let zero_registers = self.registers.iter().filter(|&&r| r == 0).count();
            if zero_registers != 0 {
                let estimate = m * (m / zero_registers as f64).ln();
                return estimate.ceil().max(1.0).min(self.seen as f64) as usize;
            }
        }

        let mut inverse_sum = 0.0;
        let mut zero_registers = 0usize;
        for &register in &self.registers {
            inverse_sum += 2.0_f64.powi(-(register as i32));
            zero_registers += usize::from(register == 0);
        }
        let raw = HLL_ALPHA * m * m / inverse_sum;
        // Linear counting is substantially more accurate for small sets.
        let estimate = if raw <= 2.5 * m && zero_registers != 0 {
            m * (m / zero_registers as f64).ln()
        } else {
            raw
        };
        estimate.ceil().max(1.0).min(self.seen as f64) as usize
    }
}

#[inline]
fn avalanche(mut value: u64) -> u64 {
    // FxHash is excellent for map lookup but some structured name families
    // have correlated low bits. Mix before selecting HLL registers so the
    // sketch consumes a well-dispersed 64-bit value.
    value ^= value >> 30;
    value = value.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value ^= value >> 27;
    value = value.wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

#[derive(Clone, Copy)]
struct SymtabDesc {
    offset: u64,
    size: u64,
    entry_size: u64,
    first_global: u64,
    string_section: usize,
}

#[derive(Default)]
struct Scratch {
    section_headers: Vec<u8>,
    symbols: Vec<u8>,
    strings: Vec<u8>,
    symtabs: Vec<SymtabDesc>,
}

/// Estimate the number of distinct global names in a set of direct input
/// files. `paths` includes candidate object files; non-ELF files, archives,
/// DSOs and linker scripts are ignored without affecting link diagnostics.
///
/// The function is intentionally a no-op for small input sets. `reserve` is
/// only an allocation optimisation, so every failed/unsupported scan falls
/// back to normal per-object growth and registration.
#[cfg(unix)]
pub(crate) fn estimate_global_symbols(paths: &[&str]) -> usize {
    if paths.len() < MIN_INPUT_PATHS {
        return 0;
    }

    // A small, evenly-spaced sample avoids paying the full scan cost on a
    // duplicate-heavy link. Such links do not benefit from global pre-sizing:
    // the per-object reserve is already close to the final map size. Require
    // at least 70% sampled name diversity before doing the metadata-only pass.
    let (sample, sampled_objects, sampled_symbols, sampled_slots) =
        scan_paths(paths, SAMPLE_SYMBOLS_PER_OBJECT, true);
    if sampled_objects < MIN_SAMPLE_OBJECTS
        || sample.observations < MIN_SAMPLE_NAMES
        || sampled_slots == 0
    {
        return 0;
    }
    let sample_cardinality = sample.estimate();
    let sample_observations = sample.observations_with_aliases();
    if sample_observations == 0 {
        return 0;
    }
    let diversity = (sample_cardinality as f64 / sample_observations as f64).min(1.0);
    if diversity < MIN_SAMPLE_DIVERSITY {
        return 0;
    }
    // Count the versioned names and their generated aliases per sampled
    // symbol-table entry. `observations` alone would undercount aliases here.
    let names_per_slot = sample_cardinality as f64 / sampled_slots as f64;

    // Use a cheap sample projection to reject small links before another pass.
    // The stride slightly overestimates the number of unsampled paths, which
    // is safe: this is only an early-out, never a link decision.
    let path_stride = paths.len().div_ceil(MAX_SAMPLE_PATHS);
    let sample_projection = (sampled_symbols as f64 * names_per_slot * path_stride as f64).ceil();
    if sample_projection < MIN_RESERVE as f64 {
        return 0;
    }

    // This metadata-only pass reads ELF/section headers but no symbol names
    // or string tables. Multiplying exact entry counts by the sample's
    // distinct-name density avoids hashing every symbol string.
    let (_, object_files, raw_symbols, _) = scan_paths(paths, 0, false);
    if object_files < MIN_OBJECT_FILES {
        return 0;
    }
    let projected = (raw_symbols as f64 * names_per_slot).ceil();
    if projected < MIN_RESERVE as f64 {
        return 0;
    }
    let distinct = projected as usize;
    // Keep a mistaken sample from forcing an unbounded eager allocation;
    // per-object reserve/growth remains available above this hint.
    distinct
        .saturating_add(distinct / 10)
        .saturating_add(64)
        .min(MAX_RESERVE_HINT)
}

#[cfg(unix)]
fn scan_paths(
    paths: &[&str],
    max_names_per_object: u64,
    sample_paths: bool,
) -> (CardinalitySketch, usize, u64, u64) {
    let mut total = CardinalitySketch::default();
    let mut scratch = Scratch::default();
    let mut object_files = 0usize;
    let mut symbol_entries = 0u64;
    let mut sampled_slots = 0u64;
    let mut diversity_checked = false;
    let path_stride = if sample_paths {
        paths.len().div_ceil(MAX_SAMPLE_PATHS)
    } else {
        1
    };
    for (path_index, path) in paths.iter().enumerate() {
        if sample_paths && path_index % path_stride != 0 {
            continue;
        }
        if path.ends_with(".a") || path.ends_with(".so") || path.contains(".so.") {
            continue;
        }
        let Ok(file) = File::open(path) else {
            continue;
        };
        let mut one_file = CardinalitySketch::default();
        let mut one_file_entries = 0u64;
        let mut one_file_sampled_slots = 0u64;
        if scan_object(
            &file,
            &mut scratch,
            &mut one_file,
            &mut one_file_entries,
            &mut one_file_sampled_slots,
            max_names_per_object,
        ) {
            if max_names_per_object != 0 {
                total.merge(&one_file);
            }
            object_files += 1;
            symbol_entries = symbol_entries.saturating_add(one_file_entries);
            sampled_slots = sampled_slots.saturating_add(one_file_sampled_slots);
        }
        // For a clear duplicate-heavy prefix, stop reading sampled files
        // early. A false negative only skips this capacity hint; link order,
        // symbol resolution, and the per-object reserve are unaffected.
        if sample_paths && !diversity_checked && total.observations >= MIN_SAMPLE_NAMES {
            diversity_checked = true;
            let observations = total.observations_with_aliases();
            let diversity = total.estimate() as f64 / observations as f64;
            if diversity < MIN_SAMPLE_DIVERSITY {
                break;
            }
        }
    }
    (total, object_files, symbol_entries, sampled_slots)
}

#[cfg(not(unix))]
pub(crate) fn estimate_global_symbols(_paths: &[&str]) -> usize {
    0
}

#[cfg(unix)]
fn scan_object(
    file: &File,
    scratch: &mut Scratch,
    sketch: &mut CardinalitySketch,
    symbol_entries: &mut u64,
    sampled_slots: &mut u64,
    max_names: u64,
) -> bool {
    use std::os::unix::fs::FileExt;

    let Ok(file_len) = file.metadata().map(|metadata| metadata.len()) else {
        return false;
    };
    if file_len < ELF64_HEADER_SIZE as u64 {
        return false;
    }
    let mut header = [0u8; ELF64_HEADER_SIZE];
    if file.read_exact_at(&mut header, 0).is_err()
        || &header[0..4] != b"\x7fELF"
        || header[4] != 2 // ELFCLASS64
        || header[5] != 1 // ELFDATA2LSB
        || le_u16(&header, 16) != Some(ET_REL)
        || le_u16(&header, 18) != Some(EM_X86_64)
    {
        return false;
    }

    let Some(section_offset) = le_u64(&header, 40) else {
        return false;
    };
    let Some(section_entry_size) = le_u16(&header, 58).map(u64::from) else {
        return false;
    };
    let Some(short_section_count) = le_u16(&header, 60).map(u64::from) else {
        return false;
    };
    if section_offset == 0 || section_entry_size < ELF64_SECTION_SIZE as u64 {
        return false;
    }
    let mut section_zero = [0u8; ELF64_SECTION_SIZE];
    if file
        .read_exact_at(&mut section_zero, section_offset)
        .is_err()
    {
        return false;
    }
    let section_count = if short_section_count == 0 {
        let Some(count) = le_u64(&section_zero, 32) else {
            return false;
        };
        count
    } else {
        short_section_count
    };
    if section_count == 0 || section_count > MAX_SECTION_HEADERS {
        return false;
    }
    let Some(section_table_size) = section_count.checked_mul(section_entry_size) else {
        return false;
    };
    if section_table_size > MAX_TABLE_BYTES
        || !region_fits(section_offset, section_table_size, file_len)
        || !resize_scratch(&mut scratch.section_headers, section_table_size)
        || file
            .read_exact_at(&mut scratch.section_headers, section_offset)
            .is_err()
    {
        return false;
    }

    scratch.symtabs.clear();
    for index in 0..section_count as usize {
        let start = index.saturating_mul(section_entry_size as usize);
        let Some(section) = scratch
            .section_headers
            .get(start..start.saturating_add(ELF64_SECTION_SIZE))
        else {
            return false;
        };
        if le_u32(section, 4) != Some(SHT_SYMTAB) {
            continue;
        }
        let (Some(offset), Some(size), Some(first_global), Some(entry_size), Some(string_section)) = (
            le_u64(section, 24),
            le_u64(section, 32),
            le_u32(section, 44).map(u64::from),
            le_u64(section, 56),
            le_u32(section, 40).map(|index| index as usize),
        ) else {
            return false;
        };
        if scratch.symtabs.len() == MAX_SYMTABS || scratch.symtabs.try_reserve(1).is_err() {
            return false;
        }
        scratch.symtabs.push(SymtabDesc {
            offset,
            size,
            entry_size,
            first_global,
            string_section,
        });
    }

    for symtab in &scratch.symtabs {
        if symtab.entry_size < ELF64_SYMBOL_SIZE
            || symtab.size % symtab.entry_size != 0
            || symtab.size > MAX_TABLE_BYTES
            || !region_fits(symtab.offset, symtab.size, file_len)
        {
            return false;
        }
        let symbol_count = symtab.size / symtab.entry_size;
        if symtab.first_global > symbol_count {
            return false;
        }
        let global_count = symbol_count - symtab.first_global;
        *symbol_entries = (*symbol_entries).saturating_add(global_count);
        let Some(string_header_start) = symtab
            .string_section
            .checked_mul(section_entry_size as usize)
        else {
            return false;
        };
        let Some(string_header) = scratch
            .section_headers
            .get(string_header_start..string_header_start.saturating_add(ELF64_SECTION_SIZE))
        else {
            return false;
        };
        if le_u32(string_header, 4) != Some(SHT_STRTAB)
            || le_u64(string_header, 8).is_some_and(|flags| flags & SHF_COMPRESSED != 0)
        {
            return false;
        }
        let (Some(string_offset), Some(string_size)) =
            (le_u64(string_header, 24), le_u64(string_header, 32))
        else {
            return false;
        };
        if string_size > MAX_TABLE_BYTES || !region_fits(string_offset, string_size, file_len) {
            return false;
        }
        if max_names == 0 {
            continue;
        }
        if !resize_scratch(&mut scratch.symbols, symtab.size)
            || file
                .read_exact_at(&mut scratch.symbols, symtab.offset)
                .is_err()
            || !resize_scratch(&mut scratch.strings, string_size)
            || file
                .read_exact_at(&mut scratch.strings, string_offset)
                .is_err()
        {
            return false;
        }

        let scan_count = global_count.min(max_names);
        *sampled_slots = (*sampled_slots).saturating_add(scan_count);
        for sample_index in 0..scan_count {
            // Spread the sample across the full global range. The first
            // symbols in generated object files can be atypical; evenly
            // spaced positions make repeated-name controls representative.
            let relative_index = if scan_count == global_count {
                sample_index
            } else {
                sample_index.saturating_mul(global_count) / scan_count
            };
            let index = symtab.first_global + relative_index;
            let Some(start) = index
                .checked_mul(symtab.entry_size)
                .and_then(|offset| usize::try_from(offset).ok())
            else {
                return false;
            };
            let Some(symbol) = scratch.symbols.get(start..start.saturating_add(24)) else {
                return false;
            };
            let info = symbol[4];
            if matches!(info & 0xf, STT_SECTION | STT_FILE) {
                continue;
            }
            let Some(shndx) = le_u16(symbol, 6) else {
                return false;
            };
            let Some(name_offset) = le_u32(symbol, 0).map(|offset| offset as usize) else {
                return false;
            };
            if name_offset == 0 {
                continue;
            }
            let Some(remaining) = scratch.strings.get(name_offset..) else {
                return false;
            };
            let Some(name_len) = remaining.iter().position(|&byte| byte == 0) else {
                return false;
            };
            let bytes = &remaining[..name_len];
            let may_create_alias = shndx != SHN_UNDEF;
            if let Ok(name) = std::str::from_utf8(bytes) {
                sketch.add_name_with_alias(name, may_create_alias);
            } else {
                let name = String::from_utf8_lossy(bytes);
                sketch.add_name_with_alias(name.as_ref(), may_create_alias);
            }
        }
    }
    true
}

#[inline]
fn region_fits(offset: u64, size: u64, file_len: u64) -> bool {
    offset.checked_add(size).is_some_and(|end| end <= file_len)
}

#[inline]
fn resize_scratch(buffer: &mut Vec<u8>, size: u64) -> bool {
    let Ok(size) = usize::try_from(size) else {
        return false;
    };
    if buffer.capacity() < size && buffer.try_reserve_exact(size).is_err() {
        return false;
    }
    buffer.resize(size, 0);
    true
}

#[inline]
fn le_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

#[inline]
fn le_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

#[inline]
fn le_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        bytes.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

#[cfg(test)]
mod tests {
    use std::hash::{Hash, Hasher};

    use super::{CardinalitySketch, FxHasher, avalanche};

    #[test]
    fn hyperloglog_is_accurate_for_many_distinct_names() {
        let mut sketch = CardinalitySketch::default();
        for index in 0..100_000 {
            sketch.add_name(&format!("symbol_{index:06}"));
        }
        let estimate = sketch.estimate();
        assert!(
            (95_000..=105_000).contains(&estimate),
            "estimate={estimate}"
        );
    }

    #[test]
    fn hyperloglog_deduplicates_repeated_names_and_version_aliases() {
        let mut sketch = CardinalitySketch::default();
        for _ in 0..10 {
            for index in 0..1_000 {
                sketch.add_name(&format!("symbol_{index:04}"));
            }
        }
        assert!((950..=1_050).contains(&sketch.estimate()));

        let mut versioned = CardinalitySketch::default();
        versioned.add_name("callable@@V1");
        versioned.add_name("callable@@V2");
        assert_eq!(versioned.observations, 2);
        assert_eq!(versioned.alias_observations, 2);
        assert_eq!(versioned.observations_with_aliases(), 4);

        let mut undefined_versioned = CardinalitySketch::default();
        undefined_versioned.add_name_with_alias("callable@@V1", false);
        assert_eq!(undefined_versioned.observations, 1);
        assert_eq!(undefined_versioned.alias_observations, 0);
        assert_eq!(undefined_versioned.estimate(), 1);

        let mut repeated_versioned = CardinalitySketch::default();
        for _ in 0..10 {
            repeated_versioned.add_name("callable@@V1");
        }
        let repeated_diversity = repeated_versioned.estimate() as f64
            / repeated_versioned.observations_with_aliases() as f64;
        assert!(repeated_diversity < super::MIN_SAMPLE_DIVERSITY);

        // Each default-version name contributes itself plus the same bare
        // alias. The HLL registers should therefore equal the union of these
        // three names; the two alias insertions deduplicate naturally.
        let mut expected = CardinalitySketch::default();
        for name in ["callable@@V1", "callable@@V2", "callable"] {
            let mut hasher = FxHasher::default();
            name.hash(&mut hasher);
            expected.add_hash(avalanche(hasher.finish()));
        }
        assert_eq!(versioned.registers, expected.registers);
    }

    #[test]
    fn sample_diversity_separates_repeated_names_from_unique_inputs() {
        let mut repeated = CardinalitySketch::default();
        let mut unique = CardinalitySketch::default();
        for object in 0..8 {
            for index in 0..32 {
                repeated.add_name(&format!("repeat_{index:03}"));
                unique.add_name(&format!("unit_{object:02}_symbol_{index:03}"));
            }
        }
        let repeated_ratio = repeated.estimate() as f64 / repeated.observations as f64;
        let unique_ratio = unique.estimate() as f64 / unique.observations as f64;
        assert!(repeated_ratio < super::MIN_SAMPLE_DIVERSITY);
        assert!(unique_ratio >= super::MIN_SAMPLE_DIVERSITY);
    }

    #[test]
    fn merged_sketches_estimate_the_union() {
        let mut left = CardinalitySketch::default();
        let mut right = CardinalitySketch::default();
        for index in 0..5_000 {
            left.add_name(&format!("symbol_{index:05}"));
        }
        for index in 2_500..7_500 {
            right.add_name(&format!("symbol_{index:05}"));
        }
        left.merge(&right);
        assert!((7_125..=7_875).contains(&left.estimate()));
    }

    #[test]
    fn region_bounds_reject_overflow_and_truncation() {
        assert!(super::region_fits(0, 64, 64));
        assert!(super::region_fits(64, 0, 64));
        assert!(!super::region_fits(64, 1, 64));
        assert!(!super::region_fits(u64::MAX - 3, 8, u64::MAX));
    }

    #[cfg(unix)]
    #[test]
    fn elf_preflight_reserves_diverse_names_and_skips_duplicates_and_small_sets() {
        let corpus = TempCorpus::new();
        let unique_paths: Vec<_> = (0..32)
            .map(|object| {
                let names: Vec<_> = (0..256)
                    .map(|symbol| format!("u{object:02}_{symbol:03}"))
                    .collect();
                corpus.write_object(object, &names, object % 2 == 0)
            })
            .collect();
        let unique_refs: Vec<_> = unique_paths
            .iter()
            .map(|path| path.to_str().unwrap())
            .collect();
        let (sample, sampled_objects, sampled_entries, sampled_slots) =
            super::scan_paths(&unique_refs, super::SAMPLE_SYMBOLS_PER_OBJECT, true);
        assert_eq!(sampled_objects, super::MAX_SAMPLE_PATHS);
        assert!(sample.observations >= super::MIN_SAMPLE_NAMES);
        assert_eq!(sampled_entries, 4 * 256);
        assert_eq!(sampled_slots, 4 * 32);

        let hint = super::estimate_global_symbols(&unique_refs);
        assert!(hint >= super::MIN_RESERVE, "hint={hint}");
        assert!(hint <= super::MAX_RESERVE_HINT, "hint={hint}");

        let versioned_paths: Vec<_> = (0..32)
            .map(|object| {
                let names: Vec<_> = (0..256)
                    .map(|symbol| format!("v{object:02}_{symbol:03}@@V1"))
                    .collect();
                corpus.write_object(object + 1_200, &names, false)
            })
            .collect();
        let versioned_refs: Vec<_> = versioned_paths
            .iter()
            .map(|path| path.to_str().unwrap())
            .collect();
        let versioned_hint = super::estimate_global_symbols(&versioned_refs);
        assert!(
            versioned_hint > hint * 3 / 2,
            "hint={versioned_hint}, plain={hint}"
        );
        assert!(
            versioned_hint <= super::MAX_RESERVE_HINT,
            "hint={versioned_hint}"
        );

        let undefined_path = corpus.write_undefined_versioned(1_300);
        let mut scratch = super::Scratch::default();
        let mut sketch = super::CardinalitySketch::default();
        let mut raw_symbols = 0;
        let mut sampled_slots = 0;
        let file = std::fs::File::open(&undefined_path).unwrap();
        assert!(super::scan_object(
            &file,
            &mut scratch,
            &mut sketch,
            &mut raw_symbols,
            &mut sampled_slots,
            super::SAMPLE_SYMBOLS_PER_OBJECT,
        ));
        assert_eq!(sketch.observations, 1);
        assert_eq!(sketch.alias_observations, 0);

        // A sparse first sample still clears the lower observation threshold
        // when the other stratified paths contain diverse names.
        let mut sparse_paths = unique_paths.clone();
        sparse_paths[0] = corpus.write_object(
            1_001,
            &["sparse_a".to_owned(), "sparse_b".to_owned()],
            false,
        );
        let sparse_refs: Vec<_> = sparse_paths
            .iter()
            .map(|path| path.to_str().unwrap())
            .collect();
        let sparse_hint = super::estimate_global_symbols(&sparse_refs);
        assert!(sparse_hint >= super::MIN_RESERVE, "hint={sparse_hint}");
        assert!(sparse_hint <= super::MAX_RESERVE_HINT, "hint={sparse_hint}");

        // A malformed, unsampled member is ignored without suppressing a
        // useful hint from the other valid ET_REL inputs.
        let mut mixed_paths = unique_paths.clone();
        mixed_paths[1] = corpus.write_bad_symtab(1_000);
        let mixed_refs: Vec<_> = mixed_paths
            .iter()
            .map(|path| path.to_str().unwrap())
            .collect();
        let mixed_hint = super::estimate_global_symbols(&mixed_refs);
        assert!(mixed_hint >= super::MIN_RESERVE, "hint={mixed_hint}");
        assert!(mixed_hint <= super::MAX_RESERVE_HINT, "hint={mixed_hint}");

        // The sample sees only 4 of the 32 paths and 32 names per object.
        // Repeated names must not trigger a large eager reserve.
        let repeated_names: Vec<_> = (0..256).map(|symbol| format!("r{symbol:03}")).collect();
        let repeated_paths: Vec<_> = (0..32)
            .map(|object| corpus.write_object(object + 32, &repeated_names, false))
            .collect();
        let repeated_refs: Vec<_> = repeated_paths
            .iter()
            .map(|path| path.to_str().unwrap())
            .collect();
        let (repeated_sample, repeated_objects, _, repeated_slots) =
            super::scan_paths(&repeated_refs, super::SAMPLE_SYMBOLS_PER_OBJECT, true);
        assert_eq!(repeated_objects, 2, "duplicate gate stops sampling early");
        assert_eq!(repeated_sample.observations, super::MIN_SAMPLE_NAMES);
        assert_eq!(repeated_slots, 2 * 32);
        assert_eq!(super::estimate_global_symbols(&repeated_refs), 0);

        // Input counts below the trigger are a true no-op, even if the files
        // themselves contain many unique symbols.
        assert_eq!(super::estimate_global_symbols(&unique_refs[..16]), 0);
    }

    #[cfg(unix)]
    #[test]
    fn projection_uses_sampled_symbol_slots_not_only_named_observations() {
        let corpus = TempCorpus::new();
        let paths: Vec<_> = (0..32)
            .map(|object| {
                let count = if object % 8 == 0 { 1_000 } else { 15 };
                let mut names: Vec<_> = (0..count)
                    .map(|symbol| format!("p{object:02}_{symbol:04}"))
                    .collect();

                if count == 1_000 {
                    // The stratified sample selects 32 slots from this table.
                    // Make three sampled names empty and another 91
                    // unsampled names empty: 29/32 sampled names are useful,
                    // while the table's actual name density is 906/1,000.
                    // The corpus has 4,044 named globals, below MIN_RESERVE;
                    // dividing by named observations instead of all sampled
                    // slots would project above the threshold.
                    let sampled_indices: Vec<_> = (0..32).map(|i| i * count / 32).collect();
                    let mut empty_indices: Vec<_> =
                        sampled_indices.iter().take(3).copied().collect();
                    for symbol in 0..count {
                        if empty_indices.len() == 94 {
                            break;
                        }
                        if !sampled_indices.contains(&symbol) {
                            empty_indices.push(symbol);
                        }
                    }
                    assert_eq!(empty_indices.len(), 94);
                    for symbol in empty_indices {
                        names[symbol].clear();
                    }
                }

                corpus.write_object(object + 2_000, &names, false)
            })
            .collect();
        let refs: Vec<_> = paths.iter().map(|path| path.to_str().unwrap()).collect();
        let (sample, sampled_objects, sampled_symbols, sampled_slots) =
            super::scan_paths(&refs, super::SAMPLE_SYMBOLS_PER_OBJECT, true);
        assert_eq!(sampled_objects, super::MAX_SAMPLE_PATHS);
        assert_eq!(sampled_symbols, 4 * 1_000);
        assert_eq!(sampled_slots, 4 * 32);
        assert_eq!(sample.observations, 4 * 29);

        let sample_cardinality = sample.estimate();
        assert!((108..=116).contains(&sample_cardinality));
        assert!(
            sample_cardinality as f64 / sample.observations_with_aliases() as f64
                >= super::MIN_SAMPLE_DIVERSITY
        );
        let path_stride = refs.len().div_ceil(super::MAX_SAMPLE_PATHS);
        let early_projection = (sampled_symbols as f64 * sample_cardinality as f64
            / sampled_slots as f64
            * path_stride as f64)
            .ceil();
        assert!(early_projection >= super::MIN_RESERVE as f64);

        let (_, object_files, raw_symbols, _) = super::scan_paths(&refs, 0, false);
        assert_eq!(object_files, 32);
        assert_eq!(raw_symbols, 4 * 1_000 + 28 * 15);
        let final_projection =
            (raw_symbols as f64 * sample_cardinality as f64 / sampled_slots as f64).ceil();
        assert!(final_projection < super::MIN_RESERVE as f64);
        assert_eq!(super::estimate_global_symbols(&refs), 0);
    }

    #[cfg(unix)]
    #[test]
    fn malformed_and_overflowing_elf_headers_are_ignored() {
        let corpus = TempCorpus::new();
        let paths: Vec<_> = (0..32)
            .map(|index| match index % 6 {
                0 => corpus.write_malformed(index, false),
                1 => corpus.write_malformed(index, true),
                2 => corpus.write_bad_symtab(index),
                3 => corpus.write_bad_name(index, false),
                4 => corpus.write_bad_name(index, true),
                _ => corpus.write_too_many_symtabs(index),
            })
            .collect();
        let refs: Vec<_> = paths.iter().map(|path| path.to_str().unwrap()).collect();
        assert_eq!(super::estimate_global_symbols(&refs), 0);
    }

    #[cfg(unix)]
    struct TempCorpus(std::path::PathBuf);

    #[cfg(unix)]
    impl TempCorpus {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};

            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            loop {
                let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("lccc-symbol-reserve-{}-{id}", std::process::id()));
                match std::fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("create {}: {error}", path.display()),
                }
            }
        }

        fn write_object(
            &self,
            index: usize,
            names: &[String],
            extended_count: bool,
        ) -> std::path::PathBuf {
            let path = self.0.join(format!("object-{index:02}.o"));
            std::fs::write(&path, minimal_elf64(names, extended_count))
                .unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
            path
        }

        fn write_undefined_versioned(&self, index: usize) -> std::path::PathBuf {
            let names = ["undefined@@V1".to_owned()];
            let path = self.write_object(index, &names, false);
            let mut bytes = std::fs::read(&path)
                .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
            let section_offset = u64::from_le_bytes(bytes[40..48].try_into().unwrap()) as usize;
            let symbol_header = section_offset + 3 * super::ELF64_SECTION_SIZE;
            let symbol_offset = u64::from_le_bytes(
                bytes[symbol_header + 24..symbol_header + 32]
                    .try_into()
                    .unwrap(),
            ) as usize;
            put_u16(
                &mut bytes,
                symbol_offset + super::ELF64_SYMBOL_SIZE as usize + 6,
                super::SHN_UNDEF,
            );
            std::fs::write(&path, bytes)
                .unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
            path
        }

        fn write_malformed(&self, index: usize, oversized_count: bool) -> std::path::PathBuf {
            let path = self.0.join(format!("malformed-{index:02}.o"));
            let mut bytes = vec![0u8; if oversized_count { 128 } else { 64 }];
            bytes[0..4].copy_from_slice(b"\x7fELF");
            bytes[4] = 2;
            bytes[5] = 1;
            bytes[6] = 1;
            put_u16(&mut bytes, 16, super::ET_REL);
            put_u16(&mut bytes, 18, super::EM_X86_64);
            put_u64(&mut bytes, 40, if oversized_count { 64 } else { u64::MAX });
            put_u16(&mut bytes, 58, 64);
            put_u16(&mut bytes, 60, if oversized_count { 0 } else { 1 });
            if oversized_count {
                put_u64(&mut bytes, 64 + 32, super::MAX_SECTION_HEADERS + 1);
            }
            std::fs::write(&path, bytes)
                .unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
            path
        }

        fn write_bad_symtab(&self, index: usize) -> std::path::PathBuf {
            let path = self.0.join(format!("bad-symtab-{index:02}.o"));
            let names = ["bad_entry_size".to_owned()];
            let mut bytes = minimal_elf64(&names, false);
            let section_offset = u64::from_le_bytes(bytes[40..48].try_into().unwrap()) as usize;
            let symbol_header = section_offset + 3 * super::ELF64_SECTION_SIZE;
            put_u64(&mut bytes, symbol_header + 56, 0);
            std::fs::write(&path, bytes)
                .unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
            path
        }

        fn write_bad_name(&self, index: usize, missing_terminator: bool) -> std::path::PathBuf {
            let path = self.0.join(format!("bad-name-{index:02}.o"));
            let names = ["bad_name".to_owned()];
            let mut bytes = minimal_elf64(&names, false);
            let section_offset = u64::from_le_bytes(bytes[40..48].try_into().unwrap()) as usize;
            let string_header = section_offset + 2 * super::ELF64_SECTION_SIZE;
            let symbol_header = section_offset + 3 * super::ELF64_SECTION_SIZE;
            let symbol_offset = u64::from_le_bytes(
                bytes[symbol_header + 24..symbol_header + 32]
                    .try_into()
                    .unwrap(),
            ) as usize;
            if missing_terminator {
                let string_offset = u64::from_le_bytes(
                    bytes[string_header + 24..string_header + 32]
                        .try_into()
                        .unwrap(),
                ) as usize;
                let string_size = u64::from_le_bytes(
                    bytes[string_header + 32..string_header + 40]
                        .try_into()
                        .unwrap(),
                ) as usize;
                bytes[string_offset + string_size - 1] = b'x';
            } else {
                put_u32(&mut bytes, symbol_offset + 24, u32::MAX);
            }
            std::fs::write(&path, bytes)
                .unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
            path
        }

        fn write_too_many_symtabs(&self, index: usize) -> std::path::PathBuf {
            let path = self.0.join(format!("too-many-symtabs-{index:02}.o"));
            let count = super::MAX_SYMTABS + 1;
            let section_offset = super::ELF64_HEADER_SIZE;
            let mut bytes = vec![0u8; section_offset + count * super::ELF64_SECTION_SIZE];
            bytes[0..4].copy_from_slice(b"\x7fELF");
            bytes[4] = 2;
            bytes[5] = 1;
            bytes[6] = 1;
            put_u16(&mut bytes, 16, super::ET_REL);
            put_u16(&mut bytes, 18, super::EM_X86_64);
            put_u32(&mut bytes, 20, 1);
            put_u64(&mut bytes, 40, section_offset as u64);
            put_u16(&mut bytes, 52, super::ELF64_HEADER_SIZE as u16);
            put_u16(&mut bytes, 58, super::ELF64_SECTION_SIZE as u16);
            put_u16(&mut bytes, 60, count as u16);
            for section in 0..count {
                let start = section_offset + section * super::ELF64_SECTION_SIZE;
                put_u32(&mut bytes, start + 4, super::SHT_SYMTAB);
                put_u64(&mut bytes, start + 56, super::ELF64_SYMBOL_SIZE);
            }
            std::fs::write(&path, bytes)
                .unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
            path
        }
    }

    #[cfg(unix)]
    impl Drop for TempCorpus {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn minimal_elf64(names: &[String], extended_count: bool) -> Vec<u8> {
        let mut strings = vec![0u8];
        let mut name_offsets = Vec::with_capacity(names.len());
        for name in names {
            name_offsets.push(u32::try_from(strings.len()).unwrap());
            strings.extend_from_slice(name.as_bytes());
            strings.push(0);
        }

        let mut bytes = vec![0u8; super::ELF64_HEADER_SIZE];
        let string_offset = bytes.len();
        bytes.extend_from_slice(&strings);
        let symbol_offset = align_vec(&mut bytes, 8);
        let symbol_size = (names.len() + 1) * super::ELF64_SYMBOL_SIZE as usize;
        bytes.resize(symbol_offset + symbol_size, 0);
        for (index, &name_offset) in name_offsets.iter().enumerate() {
            let start = symbol_offset + (index + 1) * super::ELF64_SYMBOL_SIZE as usize;
            put_u32(&mut bytes, start, name_offset);
            bytes[start + 4] = 0x10; // STB_GLOBAL | STT_NOTYPE
            put_u16(&mut bytes, start + 6, 1); // defined in .text
        }

        let section_offset = align_vec(&mut bytes, 8);
        bytes.resize(section_offset + 4 * super::ELF64_SECTION_SIZE, 0);

        bytes[0..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 2; // ELFCLASS64
        bytes[5] = 1; // ELFDATA2LSB
        bytes[6] = 1; // EV_CURRENT
        put_u16(&mut bytes, 16, super::ET_REL);
        put_u16(&mut bytes, 18, super::EM_X86_64);
        put_u32(&mut bytes, 20, 1);
        put_u64(&mut bytes, 40, section_offset as u64);
        put_u16(&mut bytes, 52, super::ELF64_HEADER_SIZE as u16);
        put_u16(&mut bytes, 58, super::ELF64_SECTION_SIZE as u16);
        put_u16(&mut bytes, 60, if extended_count { 0 } else { 4 });
        put_u16(&mut bytes, 62, 0); // no section-name string table

        if extended_count {
            put_u64(&mut bytes, section_offset + 32, 4);
        }
        let text_header = section_offset + super::ELF64_SECTION_SIZE;
        put_u32(&mut bytes, text_header + 4, 1); // SHT_PROGBITS
        put_u64(&mut bytes, text_header + 48, 1);

        let string_header = section_offset + 2 * super::ELF64_SECTION_SIZE;
        put_u32(&mut bytes, string_header + 4, super::SHT_STRTAB);
        put_u64(&mut bytes, string_header + 24, string_offset as u64);
        put_u64(&mut bytes, string_header + 32, strings.len() as u64);
        put_u64(&mut bytes, string_header + 48, 1);

        let symbol_header = section_offset + 3 * super::ELF64_SECTION_SIZE;
        put_u32(&mut bytes, symbol_header + 4, super::SHT_SYMTAB);
        put_u64(&mut bytes, symbol_header + 24, symbol_offset as u64);
        put_u64(&mut bytes, symbol_header + 32, symbol_size as u64);
        put_u32(&mut bytes, symbol_header + 40, 2); // sh_link: .strtab
        put_u32(&mut bytes, symbol_header + 44, 1); // sh_info: one local null symbol
        put_u64(&mut bytes, symbol_header + 48, 8);
        put_u64(&mut bytes, symbol_header + 56, super::ELF64_SYMBOL_SIZE);
        bytes
    }

    #[cfg(unix)]
    fn align_vec(bytes: &mut Vec<u8>, alignment: usize) -> usize {
        let padding = (alignment - bytes.len() % alignment) % alignment;
        bytes.resize(bytes.len() + padding, 0);
        bytes.len()
    }

    #[cfg(unix)]
    fn put_u16(bytes: &mut [u8], offset: usize, value: u16) {
        bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    #[cfg(unix)]
    fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    #[cfg(unix)]
    fn put_u64(bytes: &mut [u8], offset: usize, value: u64) {
        bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
}
