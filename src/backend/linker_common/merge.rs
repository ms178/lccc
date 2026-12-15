//! Section merging and common symbol allocation for ELF64 linkers.
//!
//! Groups input sections by mapped name, computes output offsets with proper
//! alignment, sorts output sections by permission profile, and allocates
//! SHN_COMMON symbols into `.bss`.

use crate::common::fx_hash::{FxHashMap, FxHashSet};

use super::args::CommonSortOrder;
use super::section_map::map_section_name;
use super::symbols::{GlobalSymbolOps, InputSection, OutputSection};
use super::types::Elf64Object;
use crate::backend::elf::{
    SHF_ALLOC, SHF_EXCLUDE, SHF_EXECINSTR, SHF_MERGE, SHF_STRINGS, SHF_TLS, SHF_WRITE, SHN_COMMON,
    SHT_GROUP, SHT_NOBITS, SHT_NULL, SHT_PROGBITS, SHT_REL, SHT_RELA, SHT_STRTAB, SHT_SYMTAB,
};

/// Merge input sections into output sections, optionally skipping dead sections.
///
/// When `dead_sections` is non-empty (from --gc-sections), sections in the set
/// are excluded from the output, effectively garbage-collecting unreferenced code.
pub fn merge_sections_elf64_gc(
    objects: &[Elf64Object],
    output_sections: &mut Vec<OutputSection>,
    section_map: &mut FxHashMap<(usize, usize), (usize, u64)>,
    dead_sections: &FxHashSet<(usize, usize)>,
) {
    // Two-level lookup keyed by the *mapping class*, not by an owned name.
    //
    // `map_section_name` is a pure function of the input name, and after it
    // almost every input section in a real link is named one of a handful of
    // strings (".text", ".data", ".bss", ...).  The previous shape allocated
    // an owned `String` for `map_section_name(&sec.name).to_string()` on EVERY
    // input section -- on a 102-object `-ffunction-sections` link that is
    // 101 000 allocations, 31.4 ms of `merge-sections` and a measurable share
    // of the `malloc`/`free` traffic in the whole link -- to build a key that
    // the next line immediately threw away.
    //
    // The class table is built on first use and only for names that actually
    // occur, so the hash of a class string is computed once per distinct
    // class per link instead of once per input section.  `output_map` keeps
    // its own key type: a class is the exact key the old code used (the
    // mapping output for this very name), so an input section whose name maps
    // to itself is looked up through the same entry as before and the two
    // levels can never disagree.
    let mut class_of: FxHashMap<&str, usize> = FxHashMap::default();
    let mut output_map: FxHashMap<usize, usize> = FxHashMap::default();

    for obj_idx in 0..objects.len() {
        for sec_idx in 0..objects[obj_idx].sections.len() {
            let sec = &objects[obj_idx].sections[sec_idx];
            if sec.flags & SHF_ALLOC == 0 {
                continue;
            }
            if matches!(
                sec.sh_type,
                SHT_NULL | SHT_STRTAB | SHT_SYMTAB | SHT_RELA | SHT_REL | SHT_GROUP
            ) {
                continue;
            }
            if sec.flags & SHF_EXCLUDE != 0 {
                continue;
            }
            if !dead_sections.is_empty() && dead_sections.contains(&(obj_idx, sec_idx)) {
                continue;
            }

            let output_name = map_section_name(&sec.name);
            let alignment = sec.addralign.max(1);

            let class = match class_of.get(output_name) {
                Some(&class) => class,
                None => {
                    let class = class_of.len();
                    class_of.insert(output_name, class);
                    class
                }
            };
            let out_idx = if let Some(&idx) = output_map.get(&class) {
                if alignment > output_sections[idx].alignment {
                    output_sections[idx].alignment = alignment;
                }
                idx
            } else {
                let idx = output_sections.len();
                output_map.insert(class, idx);
                output_sections.push(OutputSection {
                    name: output_name.to_string(),
                    sh_type: sec.sh_type,
                    flags: sec.flags,
                    alignment,
                    inputs: Vec::new(),
                    data: Vec::new(),
                    addr: 0,
                    file_offset: 0,
                    mem_size: 0,
                });
                idx
            };

            if sec.sh_type == SHT_PROGBITS {
                output_sections[out_idx].sh_type = SHT_PROGBITS;
            }
            output_sections[out_idx].flags |=
                sec.flags & (SHF_WRITE | SHF_EXECINSTR | SHF_ALLOC | SHF_TLS);
            output_sections[out_idx].inputs.push(InputSection {
                object_idx: obj_idx,
                section_idx: sec_idx,
                output_offset: 0,
                size: sec.size,
            });
        }
    }

    // Sort .init_array/.fini_array inputs by their numeric priority suffix
    // (GNU SORT_BY_INIT_PRIORITY semantics): `.init_array.NNNNN` runs in
    // ascending N order, and unsuffixed `.init_array` entries run last.
    // Without this, __attribute__((constructor(P))) ordering is broken.
    // The same rule applies to `.ctors.N`/`.dtors.N` (whose names encode
    // 65535-P, but ascending name order is still correct within the group).
    for out_sec in output_sections.iter_mut() {
        if out_sec.name != ".init_array"
            && out_sec.name != ".fini_array"
            && out_sec.name != ".ctors"
            && out_sec.name != ".dtors"
            && out_sec.name != ".preinit_array"
        {
            continue;
        }
        let prio_key = |input: &InputSection| -> (u64, usize, usize) {
            let name = &objects[input.object_idx].sections[input.section_idx].name;
            let prio = name
                .rsplit('.')
                .next()
                .and_then(|suf| suf.parse::<u64>().ok())
                // Unsuffixed sections sort AFTER all prioritized ones.
                .unwrap_or(u64::MAX);
            (prio, input.object_idx, input.section_idx)
        };
        out_sec.inputs.sort_by_key(prio_key);
    }

    for out_sec in output_sections.iter_mut() {
        let mut off: u64 = 0;
        for input in &mut out_sec.inputs {
            let a = objects[input.object_idx].sections[input.section_idx]
                .addralign
                .max(1);
            off = (off + a - 1) & !(a - 1);
            input.output_offset = off;
            off += input.size;
        }
        out_sec.mem_size = off;
    }

    for (out_idx, out_sec) in output_sections.iter().enumerate() {
        for input in &out_sec.inputs {
            section_map.insert(
                (input.object_idx, input.section_idx),
                (out_idx, input.output_offset),
            );
        }
    }

    // Sort: RO -> Exec -> RW(progbits) -> RW(nobits)
    let len = output_sections.len();
    let mut opts: Vec<Option<OutputSection>> = output_sections.drain(..).map(Some).collect();
    let mut sort_indices: Vec<usize> = (0..len).collect();
    sort_indices.sort_by_key(|&i| {
        let sec = opts[i].as_ref().unwrap();
        let is_exec = sec.flags & SHF_EXECINSTR != 0;
        let is_write = sec.flags & SHF_WRITE != 0;
        let is_nobits = sec.sh_type == SHT_NOBITS;
        // Executable sections are ordered so PGO hot/cold partitioning is
        // honored: `.text` → `.text.hot` → `.text.unlikely` → other exec.
        // Hot functions stay in a contiguous region and cold functions are
        // pushed to the tail of the executable segment.
        let exec_rank = if is_exec {
            match sec.name.as_str() {
                ".text" => 0u32,
                ".text.hot" => 1,
                ".text.unlikely" => 2,
                _ => 3,
            }
        } else {
            0
        };
        if is_exec {
            (1u32, exec_rank, is_nobits as u32)
        } else if !is_write {
            (0, 0u32, is_nobits as u32)
        } else {
            (2, 0u32, is_nobits as u32)
        }
    });

    let mut index_remap: FxHashMap<usize, usize> = FxHashMap::default();
    for (new_idx, &old_idx) in sort_indices.iter().enumerate() {
        index_remap.insert(old_idx, new_idx);
    }
    for &old_idx in &sort_indices {
        output_sections.push(opts[old_idx].take().unwrap());
    }

    let old_map: Vec<_> = section_map.drain().collect();
    for ((obj_idx, sec_idx), (old_out_idx, off)) in old_map {
        if let Some(&new_out_idx) = index_remap.get(&old_out_idx) {
            section_map.insert((obj_idx, sec_idx), (new_out_idx, off));
        }
    }
}

/// Preserve non-allocated debug sections for x86-64 ELF links.
///
/// Ordinary section merging intentionally handles only the load image. Debug
/// sections are different: they have file offsets but no virtual address or
/// PT_LOAD membership, and they must retain their exact names so DWARF
/// cross-section relocations remain meaningful. Call this after the
/// allocatable sections have been sorted, so appended debug outputs do not
/// participate in load-segment layout or section ordering.
pub fn merge_debug_sections_elf64<'a>(
    objects: impl IntoIterator<Item = &'a Elf64Object>,
    output_sections: &mut Vec<OutputSection>,
    section_map: &mut FxHashMap<(usize, usize), (usize, u64)>,
    dead_sections: &FxHashSet<(usize, usize)>,
) -> Result<(), String> {
    merge_nonalloc_sections_elf64(
        objects,
        output_sections,
        section_map,
        dead_sections,
        is_debug_section_name,
    )
}

/// `merge_debug_sections_elf64` for the non-allocated `SHT_PROGBITS`
/// sections whose names `keep` accepts (e.g. the debug sections plus
/// `.comment`), merged by exact name in input order.
pub fn merge_nonalloc_sections_elf64<'a>(
    objects: impl IntoIterator<Item = &'a Elf64Object>,
    output_sections: &mut Vec<OutputSection>,
    section_map: &mut FxHashMap<(usize, usize), (usize, u64)>,
    dead_sections: &FxHashSet<(usize, usize)>,
    keep: impl Fn(&str) -> bool,
) -> Result<(), String> {
    let mut output_map: FxHashMap<String, usize> = FxHashMap::default();
    for (obj_idx, object) in objects.into_iter().enumerate() {
        for (section_idx, section) in object.sections.iter().enumerate() {
            if section.flags & SHF_ALLOC != 0
                || section.flags & SHF_EXCLUDE != 0
                || section.sh_type != SHT_PROGBITS
                || !keep(&section.name)
                || dead_sections.contains(&(obj_idx, section_idx))
            {
                continue;
            }

            let alignment = section.addralign.max(1);
            let output_idx = if let Some(&idx) = output_map.get(&section.name) {
                idx
            } else {
                let idx = output_sections.len();
                output_map.insert(section.name.clone(), idx);
                output_sections.push(OutputSection {
                    name: section.name.clone(),
                    sh_type: section.sh_type,
                    flags: section.flags,
                    alignment,
                    inputs: Vec::new(),
                    data: Vec::new(),
                    addr: 0,
                    file_offset: 0,
                    mem_size: 0,
                });
                idx
            };
            let output = &mut output_sections[output_idx];
            output.alignment = output.alignment.max(alignment);
            let aligned = output
                .mem_size
                .checked_add(alignment - 1)
                .map(|n| n & !(alignment - 1))
                .ok_or_else(|| format!("debug section '{}' size overflow", section.name))?;
            let end = aligned
                .checked_add(section.size)
                .ok_or_else(|| format!("debug section '{}' size overflow", section.name))?;
            output.inputs.push(InputSection {
                object_idx: obj_idx,
                section_idx,
                output_offset: aligned,
                size: section.size,
            });
            output.mem_size = end;
            section_map.insert((obj_idx, section_idx), (output_idx, aligned));
        }
    }
    Ok(())
}

/// Give each non-empty non-allocated output section a file offset starting
/// at `file_end`, in output order, and address 0: debug sections follow the
/// last segment and are never loaded. Returns the new end of the file data.
pub fn place_debug_sections(output_sections: &mut [OutputSection], mut file_end: u64) -> u64 {
    for sec in output_sections
        .iter_mut()
        .filter(|s| s.flags & SHF_ALLOC == 0 && s.mem_size > 0)
    {
        file_end = file_end.next_multiple_of(sec.alignment.max(1));
        sec.addr = 0;
        sec.file_offset = file_end;
        file_end += sec.mem_size;
    }
    file_end
}

/// Whether a non-allocated input section carries debug information that a
/// final link keeps (and `--strip-debug` drops).
pub fn is_debug_section_name(name: &str) -> bool {
    name.starts_with(".debug_")
        || name.starts_with(".zdebug_")
        || name == ".gdb_index"
        || name.starts_with(".gnu_debug")
}

/// Allocate SHN_COMMON symbols into the .bss output section.
pub fn allocate_common_symbols_elf64<K: super::symbols::LinkerSymbolKey, G: GlobalSymbolOps>(
    globals: &mut FxHashMap<K, G>,
    output_sections: &mut Vec<OutputSection>,
    sort_common: CommonSortOrder,
) -> Result<(), String> {
    let mut common_syms: Vec<(String, u64, u64)> = globals
        .iter()
        .filter(|(_, sym)| sym.section_idx() == SHN_COMMON && sym.is_defined())
        .map(|(name, sym)| (name.as_str().to_owned(), sym.value().max(1), sym.size()))
        .collect();
    if common_syms.is_empty() {
        return Ok(());
    }
    // BFD sorts COMMONs by alignment, not size.  Those often track each
    // other in ordinary C objects, which is why the old size-only order went
    // unnoticed; explicit aligned symbols expose the difference.  A name
    // tie-break gives deterministic output where BFD's equal-alignment order
    // is hash-table noise.  `sort_by` is stable, so InputOrder is preserved.
    if sort_common != CommonSortOrder::InputOrder {
        common_syms.sort_by(|a, b| sort_common.compare((a.0.as_str(), a.1), (b.0.as_str(), b.1)));
    }

    let bss_idx = output_sections
        .iter()
        .position(|s| s.name == ".bss")
        .unwrap_or_else(|| {
            let idx = output_sections.len();
            output_sections.push(OutputSection {
                name: ".bss".to_string(),
                sh_type: SHT_NOBITS,
                flags: SHF_ALLOC | SHF_WRITE,
                alignment: 1,
                inputs: Vec::new(),
                data: Vec::new(),
                addr: 0,
                file_offset: 0,
                mem_size: 0,
            });
            idx
        });

    let mut bss_off = output_sections[bss_idx].mem_size;
    for (name, alignment, size) in &common_syms {
        if !alignment.is_power_of_two() {
            return Err(format!("invalid COMMON alignment {alignment} for '{name}'"));
        }
        bss_off = bss_off
            .checked_next_multiple_of(*alignment)
            .ok_or_else(|| format!("COMMON alignment overflows .bss for '{name}'"))?;
        if let Some(sym) = globals.get_mut(name.as_str()) {
            sym.set_common_bss(bss_off);
        }
        if *alignment > output_sections[bss_idx].alignment {
            output_sections[bss_idx].alignment = *alignment;
        }
        bss_off = bss_off
            .checked_add(*size)
            .ok_or_else(|| format!("COMMON size overflows .bss for '{name}'"))?;
    }
    output_sections[bss_idx].mem_size = bss_off;
    Ok(())
}

/// Merge `.comment` input sections (compiler version strings) into one blob,
/// exactly as GNU ld does.
///
/// Every toolchain object carries a `.comment` section (e.g. `\0GCC: (Debian
/// 14.2.0-19) 14.2.0\0`) flagged `SHF_MERGE|SHF_STRINGS`, so bfd runs it
/// through `merge.c` like any other string section: each distinct string
/// once, in first-seen order, with suffixes tail-merged into longer strings
/// (`strmerge_gnu`). lld and mold additionally append their own identity
/// string; bfd does not, and lccc follows bfd, so the output is a pure
/// function of the inputs. Inputs that are not mergeable (no `SHF_MERGE`,
/// relocations, ...) are copied as they are, aligned, in input order.
pub fn merge_comment_sections(objects: &[Elf64Object]) -> Vec<u8> {
    use super::strmerge_gnu::{MergeInput, Placement, merge};
    let sections: Vec<(&Elf64Object, usize)> = objects
        .iter()
        .flat_map(|obj| {
            obj.sections
                .iter()
                .enumerate()
                .filter(|(si, sec)| {
                    sec.name == ".comment"
                        && sec.sh_type == SHT_PROGBITS
                        && sec.flags & SHF_ALLOC == 0
                        && obj.section_data.get(*si).is_some()
                })
                .map(move |(si, _)| (obj, si))
        })
        .collect();
    let inputs: Vec<MergeInput> = sections
        .iter()
        .map(|&(obj, si)| {
            let sec = &obj.sections[si];
            MergeInput {
                data: obj.section_data[si].as_slice(),
                merge: sec.flags & SHF_MERGE != 0,
                strings: sec.flags & SHF_STRINGS != 0,
                entsize: sec.entsize,
                addralign: sec.addralign.max(1),
                has_relocs: obj.relocations.get(si).is_some_and(|r| !r.is_empty()),
            }
        })
        .collect();
    let mut out = Vec::new();
    for (input, placement) in inputs.iter().zip(merge(&inputs)) {
        let bytes = match &placement {
            Placement::Raw => input.data,
            Placement::Merged {
                pool: Some(pool), ..
            } => pool.as_slice(),
            Placement::Merged { pool: None, .. } => continue,
        };
        let align = usize::try_from(input.addralign).unwrap_or(1).max(1);
        out.resize(out.len().next_multiple_of(align), 0);
        out.extend_from_slice(bytes);
    }
    out
}

#[cfg(test)]
mod tests {
    use crate::backend::linker_common::{Elf64Section, SectionData};

    use super::*;

    fn obj_with_comment(data: &[u8]) -> Elf64Object {
        Elf64Object {
            sections: vec![Elf64Section {
                name_idx: 0,
                name: ".comment".to_string(),
                sh_type: SHT_PROGBITS,
                flags: 0x30, // SHF_MERGE | SHF_STRINGS
                addr: 0,
                offset: 0,
                size: data.len() as u64,
                link: 0,
                info: 0,
                addralign: 1,
                entsize: 1,
            }],
            symbols: vec![],
            section_data: vec![SectionData::owned(data.to_vec())],
            relocations: vec![Vec::new()],
            source_name: "<test>".to_string(),
            e_flags: 0,
        }
    }

    #[test]
    fn dedupes_identical_strings_in_first_seen_order() {
        let a = obj_with_comment(b"toolchain-A\0toolchain-A\0");
        let b = obj_with_comment(b"toolchain-B\0toolchain-A\0");
        assert_eq!(
            merge_comment_sections(&[a, b]),
            b"toolchain-A\0toolchain-B\0"
        );
    }

    #[test]
    fn drops_empty_fragments_and_repairs_missing_nul() {
        let a = obj_with_comment(b"\0toolchain-A\0\0");
        let b = obj_with_comment(b"toolchain-B");
        assert_eq!(
            merge_comment_sections(&[a, b]),
            b"toolchain-A\0toolchain-B\0"
        );
    }

    #[test]
    fn tail_merges_suffixes_like_gnu_ld() {
        // `merge.c` shares a string that is a suffix of another one.
        let a = obj_with_comment(b"\0GCC: (GNU) 16.2.0\0");
        let b = obj_with_comment(b"16.2.0\0clang 23\0");
        assert_eq!(
            merge_comment_sections(&[a, b]),
            b"GCC: (GNU) 16.2.0\0clang 23\0"
        );
    }

    #[test]
    fn ignores_non_comment_sections_and_empty_input() {
        let mut o = obj_with_comment(b"");
        o.sections[0].name = ".text".to_string();
        assert!(merge_comment_sections(&[o]).is_empty());
        assert!(merge_comment_sections(&[]).is_empty());
    }
}

#[cfg(test)]
mod common_allocation_tests {
    use super::*;
    use crate::backend::elf::{STB_GLOBAL, STT_OBJECT};
    use crate::backend::linker_common::{CommonSortOrder, Elf64Symbol};
    use crate::backend::x86::linker::types::GlobalSymbol;

    fn common_set(entries: &[(&str, u64, u64)]) -> FxHashMap<String, GlobalSymbol> {
        entries
            .iter()
            .map(|(name, align, size)| {
                let input = Elf64Symbol {
                    name_idx: 0,
                    name: (*name).to_string().into(),
                    info: (STB_GLOBAL << 4) | STT_OBJECT,
                    other: 0,
                    shndx: SHN_COMMON,
                    value: *align,
                    size: *size,
                };
                ((*name).to_string(), GlobalSymbol::new_common(0, &input))
            })
            .collect()
    }

    fn common(align: u64, size: u64) -> FxHashMap<String, GlobalSymbol> {
        common_set(&[("tentative", align, size)])
    }

    #[test]
    fn common_sort_modes_follow_alignment_not_size() {
        // Deliberately invert size and alignment: a size-based sort produces
        // the opposite order from BFD's --sort-common contract.
        let input = common_set(&[("large_low_align", 1, 32), ("small_high_align", 16, 1)]);

        let mut ascending = input.clone();
        allocate_common_symbols_elf64(&mut ascending, &mut Vec::new(), CommonSortOrder::Ascending)
            .unwrap();
        assert!(ascending["large_low_align"].value < ascending["small_high_align"].value);

        let mut descending = input;
        allocate_common_symbols_elf64(
            &mut descending,
            &mut Vec::new(),
            CommonSortOrder::Descending,
        )
        .unwrap();
        assert!(descending["small_high_align"].value < descending["large_low_align"].value);
    }

    #[test]
    fn common_layout_rejects_non_power_of_two_alignment() {
        let err = allocate_common_symbols_elf64(
            &mut common(3, 8),
            &mut Vec::new(),
            CommonSortOrder::InputOrder,
        )
        .unwrap_err();
        assert!(err.contains("invalid COMMON alignment 3 for 'tentative'"));
    }

    #[test]
    fn common_layout_checks_aligned_offset_and_final_size() {
        let mut sections = Vec::new();
        allocate_common_symbols_elf64(
            &mut common(64, 8),
            &mut sections,
            CommonSortOrder::InputOrder,
        )
        .unwrap();
        assert_eq!((sections[0].alignment, sections[0].mem_size), (64, 8));

        sections[0].mem_size = u64::MAX - 2;
        let align_err = allocate_common_symbols_elf64(
            &mut common(64, 8),
            &mut sections,
            CommonSortOrder::InputOrder,
        )
        .unwrap_err();
        assert!(align_err.contains("COMMON alignment overflows .bss"));
        let size_err = allocate_common_symbols_elf64(
            &mut common(1, 8),
            &mut sections,
            CommonSortOrder::InputOrder,
        )
        .unwrap_err();
        assert!(size_err.contains("COMMON size overflows .bss"));
    }
}

#[cfg(test)]
mod section_merge_class_tests {
    //! The mapping-class interner in `merge_sections_elf64_gc`.
    //!
    //! That function replaced a per-input-section `String` key with a
    //! borrowed-name class table. The observable contract is unchanged, and
    //! these tests pin exactly the two ways such a rewrite can silently go
    //! wrong: two input names that map to the same class must still merge into
    //! ONE output section (a wrong class split duplicates the section and
    //! breaks symbol addresses), and two names that map to different classes
    //! must stay separate (a colliding class merges `.text` into `.data`).

    use super::*;
    use crate::backend::linker_common::{Elf64Section, SectionData};

    fn section(name: &str, size: u64, flags: u64) -> Elf64Section {
        Elf64Section {
            name_idx: 0,
            name: name.to_string(),
            sh_type: SHT_PROGBITS,
            flags,
            addr: 0,
            offset: 0,
            size,
            link: 0,
            info: 0,
            addralign: 1,
            entsize: 0,
        }
    }

    /// The same sections, all with the given `sh_addralign`. Section-header
    /// alignment is what the merge must honour, so a test about alignment has
    /// to state it at construction rather than patch a field afterwards.
    fn aligned(mut object: Elf64Object, addralign: u64) -> Elf64Object {
        for section in &mut object.sections {
            section.addralign = addralign;
        }
        object
    }

    fn object(name: &str, sections: Vec<Elf64Section>) -> Elf64Object {
        let section_data = sections
            .iter()
            .map(|s| SectionData::owned(vec![0u8; s.size as usize]))
            .collect();
        let relocations = sections.iter().map(|_| Vec::new()).collect();
        Elf64Object {
            sections,
            symbols: vec![],
            section_data,
            relocations,
            source_name: name.to_string(),
            e_flags: 0,
        }
    }

    fn merge(
        objects: &[Elf64Object],
    ) -> (Vec<OutputSection>, FxHashMap<(usize, usize), (usize, u64)>) {
        let mut outputs = Vec::new();
        let mut map = FxHashMap::default();
        merge_sections_elf64_gc(objects, &mut outputs, &mut map, &FxHashSet::default());
        (outputs, map)
    }

    #[test]
    fn distinct_input_names_that_map_to_one_class_produce_one_section() {
        // `.text.a`, `.text.b` and a bare `.text` all map to class ".text".
        let a = object(
            "a.o",
            vec![
                section(".text.a", 4, SHF_ALLOC | SHF_EXECINSTR),
                section(".data.x", 8, SHF_ALLOC | SHF_WRITE),
            ],
        );
        let b = object(
            "b.o",
            vec![
                section(".text", 16, SHF_ALLOC | SHF_EXECINSTR),
                section(".text.b", 2, SHF_ALLOC | SHF_EXECINSTR),
            ],
        );
        let (out, map) = merge(&[a, b]);
        let texts: Vec<&OutputSection> = out.iter().filter(|s| s.name == ".text").collect();
        assert_eq!(
            texts.len(),
            1,
            "one output .text, got {:?}",
            out.iter().map(|s| &s.name).collect::<Vec<_>>()
        );
        assert_eq!(texts[0].inputs.len(), 3);
        assert_eq!(texts[0].mem_size, 22);
        // Every input resolves into that one section at its own offset, in
        // input order. Interning the class must not collapse two inputs onto
        // the same offset (that would alias one function's body onto another)
        // and must not leave a hole.
        let placed: Vec<Option<(usize, u64)>> = [(0, 0), (1, 0), (1, 1)]
            .iter()
            .map(|&key| map.get(&key).copied())
            .collect();
        let text_idx = out.iter().position(|s| s.name == ".text").unwrap();
        assert_eq!(
            placed,
            [
                Some((text_idx, 0)),  // .text.a, 4 bytes
                Some((text_idx, 4)),  // .text,  16 bytes
                Some((text_idx, 20)), // .text.b, 2 bytes
            ]
        );
        // The layout is gap-free: each input starts where the previous ended.
        assert_eq!(texts[0].mem_size, 4 + 16 + 2);
    }

    #[test]
    fn different_classes_stay_separate_sections() {
        let a = object(
            "a.o",
            vec![
                section(".text", 4, SHF_ALLOC | SHF_EXECINSTR),
                section(".rodata.cst4", 4, SHF_ALLOC),
                section(".data", 8, SHF_ALLOC | SHF_WRITE),
                section(".bss", 8, SHF_ALLOC | SHF_WRITE),
            ],
        );
        let (out, _) = merge(&[a]);
        let names: Vec<&str> = out.iter().map(|s| s.name.as_str()).collect();
        for want in [".text", ".rodata", ".data", ".bss"] {
            assert!(names.contains(&want), "{want} missing from {names:?}");
        }
        // Section order is the permission profile the emitter relies on:
        // read-only, executable, writable PROGBITS, writable NOBITS.
        assert_eq!(names.first(), Some(&".rodata"));
    }

    #[test]
    fn an_unmapped_name_keeps_its_own_class() {
        // `map_section_name` returns custom identifiers unchanged, and those
        // must each become their own output section (they carry no `.text.`
        // style prefix, so they are not folded into a standard one).
        let a = object(
            "a.o",
            vec![
                section("my_cbs", 4, SHF_ALLOC | SHF_WRITE),
                section("my_cbs", 4, SHF_ALLOC | SHF_WRITE),
            ],
        );
        let (out, _) = merge(&[a]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "my_cbs");
        assert_eq!(out[0].inputs.len(), 2);
        assert_eq!(out[0].mem_size, 8);
    }

    #[test]
    fn alignment_of_a_later_input_raises_the_output_alignment() {
        let a = aligned(
            object("a.o", vec![section(".text", 4, SHF_ALLOC | SHF_EXECINSTR)]),
            1,
        );
        let b = aligned(
            object(
                "b.o",
                vec![section(".text.x", 4, SHF_ALLOC | SHF_EXECINSTR)],
            ),
            64,
        );
        let (out, _) = merge(&[a, b]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].alignment, 64);
        // Raising the output alignment must also re-align the second input:
        // `.text.x` needs a 64-byte boundary inside the merged section, so it
        // lands at 64, not at 4.
        assert_eq!(out[0].mem_size, 68);
    }

    /// Merged sections must be gapless. `mem_size` is the segment size the
    /// emitter lays out from, so an internal padding hole that is not
    /// accounted for silently inflates `.data`/`.text` and moves every later
    /// section — a bug that no per-symbol test would catch. Mixed input
    /// alignments (1, 16, 4, 8) are exactly where a `next_multiple_of` that
    /// rounds DOWN, or a `& !(a - 1)` mask over the wrong base, goes wrong.
    #[test]
    fn merged_layout_is_gapless_under_mixed_alignments() {
        let a = object(
            "a.o",
            vec![
                section(".text", 3, SHF_ALLOC | SHF_EXECINSTR),
                section(".data", 5, SHF_ALLOC | SHF_WRITE),
            ],
        );
        let a = {
            let mut o = a;
            o.sections[0].addralign = 1;
            o.sections[1].addralign = 16;
            o
        };
        let mut b = object(
            "b.o",
            vec![
                section(".text.b", 7, SHF_ALLOC | SHF_EXECINSTR),
                section(".data.y", 9, SHF_ALLOC | SHF_WRITE),
            ],
        );
        // `.text.b` needs 4, `.data.y` needs 8.
        b.sections[0].addralign = 4;
        b.sections[1].addralign = 8;
        let (out, map) = merge(&[a, b]);

        let text = out.iter().find(|s| s.name == ".text").unwrap();
        // 3 bytes, then pad to 4, then 7 -> 11.
        assert_eq!(text.mem_size, 11);
        // Every input offset is alignment-satisfying and monotone.
        let mut prev_bounds: Vec<(u64, u64)> = Vec::new();
        for (obj_idx, sec_idx) in [(0usize, 0usize), (1, 0)] {
            let &(out_idx, off) = map.get(&(obj_idx, sec_idx)).unwrap();
            assert_eq!(out_idx, out.iter().position(|s| s.name == ".text").unwrap());
            let align = 1u64.max(if obj_idx == 0 { 1 } else { 4 });
            assert_eq!(off % align, 0, "offset {off} breaks alignment {align}");
            prev_bounds.push((off, off + if obj_idx == 0 { 3 } else { 7 }));
        }
        assert_eq!(prev_bounds, [(0, 3), (4, 11)]);

        // The writable class: `.data` (5 bytes, 16-aligned) at 0, then
        // `.data.y` (9 bytes) at 8 — its own 8-byte alignment, not the
        // class-wide 16. Rounding every input up to the section's maximum
        // alignment would move it to 16 and waste 8 bytes per object per
        // writable section, which is exactly the kind of silent bloat this
        // test exists to catch. Only the *section* carries the maximum.
        let data = out.iter().find(|s| s.name == ".data").unwrap();
        assert_eq!(data.alignment, 16);
        assert_eq!(data.mem_size, 17);
        let data_idx = out.iter().position(|s| s.name == ".data").unwrap();
        assert_eq!(map.get(&(0, 1)).copied(), Some((data_idx, 0)));
        assert_eq!(map.get(&(1, 1)).copied(), Some((data_idx, 8)));
    }
}
