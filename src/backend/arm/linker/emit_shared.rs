//! Shared library (.so) emission for the AArch64 linker.
//!
//! Emits an ELF64 shared library (ET_DYN) with PIC relocations, PLT stubs
//! for external function calls, and a `.dynamic` section for the dynamic linker.

use crate::backend::elf::{STB_LOCAL, STV_DEFAULT};
use crate::common::fx_hash::{FxHashMap, FxHashSet};

use super::elf::*;
use super::reloc::{
    R_AARCH64_TLSDESC_ADR_PAGE21, R_AARCH64_TLSDESC_CALL, R_AARCH64_TLSDESC_LD64_LO12,
    R_AARCH64_TLSGD_ADR_PAGE21, R_AARCH64_TLSIE_ADR_GOTTPREL_PAGE21,
    R_AARCH64_TLSIE_LD64_GOTTPREL_LO12_NC,
};
use super::tls_got::{
    R_AARCH64_TLS_DTPMOD64, R_AARCH64_TLS_DTPREL64, R_AARCH64_TLS_TPREL64, R_AARCH64_TLSDESC,
    TlsGot, TlsKind,
};
use super::types::{EhFrameHdr, GlobalSymbol, PAGE_SIZE, init_fini_entries};
use super::{debug, reloc};
use crate::backend::linker_common;
use crate::backend::linker_common::shdr;
use linker_common::{DynStrTab, OutputSection};

/// Append a dynamic symbol name only on its first encounter while retaining
/// first-seen order for the emitted `.dynsym` table.
fn push_dyn_sym_name(names: &mut Vec<String>, seen: &mut FxHashSet<String>, name: String) {
    if seen.contains(name.as_str()) {
        return;
    }
    seen.insert(name.clone());
    names.push(name);
}

/// Emit a shared library (.so) ELF file for AArch64.
pub(super) fn emit_shared_library(
    objects: &[ElfObject],
    globals: &mut FxHashMap<String, GlobalSymbol>,
    output_sections: &mut [OutputSection],
    section_map: &FxHashMap<(usize, usize), (usize, u64)>,
    needed_sonames: &[String],
    output_path: &str,
    soname: Option<String>,
    rpath: Option<&(i64, String)>,
    pending_defsyms: &[(String, String, usize)],
    strip_all: bool,
    discard_all: bool,
    discard_temporary: bool,
) -> Result<(), String> {
    let base_addr: u64 = 0;
    // Binding constraints come from the gABI-merged visibility on each
    // GlobalSymbol (`linker_common::merge_object_visibility`, run by
    // link_shared after dynamic resolution): the most constraining STV_* of
    // all references and the definition, order-independent.  There is
    // deliberately no name-only side table here — a hidden reference to a
    // dynamic resolution lands on the same globals entry and constrains it
    // (PR #821 F2).
    let not_exportable = |g: &GlobalSymbol| {
        matches!(
            g.visibility & 0x3,
            crate::backend::elf::STV_HIDDEN | crate::backend::elf::STV_INTERNAL
        )
    };

    let mut dynstr = DynStrTab::new();
    for lib in needed_sonames {
        dynstr.add(lib);
    }
    if let Some(ref sn) = soname {
        dynstr.add(sn);
    }
    if let Some((_, path)) = rpath {
        dynstr.add(path);
    }

    // Export all defined global symbols. `dyn_sym_names` remains the source of
    // deterministic .dynsym ordering; the owned set avoids repeated linear
    // scans as imports and references are appended.
    let mut dyn_sym_names: Vec<String> = Vec::new();
    let mut dyn_sym_set: FxHashSet<String> = FxHashSet::default();
    let mut exported: Vec<String> = globals
        .iter()
        .filter(|(_, g)| {
            g.defined_in.is_some()
                && !g.is_dynamic
                && (g.info >> 4) != 0
                && g.section_idx != SHN_UNDEF
                // HIDDEN/INTERNAL definitions are not part of the .so's
                // dynamic interface: exporting them as GLOBAL DEFAULT in
                // dynsym is exactly the input-visibility vs emitted-ELF
                // disagreement review F2 names.  PROTECTED stays exported
                // (it must be resolvable, but binds internally — its
                // st_other is written below).
                && !not_exportable(g)
        })
        .map(|(n, _)| n.clone())
        .collect();
    exported.sort();
    for name in exported {
        push_dyn_sym_name(&mut dyn_sym_names, &mut dyn_sym_set, name);
    }
    for (name, gsym) in globals.iter() {
        if gsym.is_dynamic {
            push_dyn_sym_name(&mut dyn_sym_names, &mut dyn_sym_set, name.clone());
        }
    }

    // Collect PLT symbols: external functions referenced by CALL26/JUMP26.
    // Keep the ordered vector for dynsym layout and borrow input names only
    // for membership checks.
    let mut so_plt_names: Vec<String> = Vec::new();
    let mut so_plt_set: FxHashSet<&str> = FxHashSet::default();
    for obj in objects.iter() {
        for sec_relas in &obj.relocations {
            for rela in sec_relas {
                let si = rela.sym_idx as usize;
                if si >= obj.symbols.len() {
                    continue;
                }
                let sym = &obj.symbols[si];
                if sym.name.is_empty() {
                    continue;
                }
                match rela.rela_type {
                    R_AARCH64_CALL26 | R_AARCH64_JUMP26 => {
                        let needs_plt = if let Some(g) = globals.get(sym.name.as_str()) {
                            g.is_dynamic || (g.defined_in.is_none() && g.section_idx == SHN_UNDEF)
                        } else {
                            sym.is_undefined() && !sym.is_local()
                        };
                        if needs_plt && so_plt_set.insert(sym.name.as_str()) {
                            so_plt_names.push(sym.name.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    // Add PLT symbols to dyn_sym_names if not already present
    for name in &so_plt_names {
        push_dyn_sym_name(&mut dyn_sym_names, &mut dyn_sym_set, name.clone());
    }
    // Assign PLT indices
    for (i, name) in so_plt_names.iter().enumerate() {
        if let Some(g) = globals.get_mut(name) {
            g.plt_idx = Some(i);
        }
    }

    // Add undefined/dynamic symbols used by address materialization and by
    // allocated ABS64 slots. Absolute imports need a symbolic relocation,
    // not a link-time value or RELATIVE+0.
    let imported_abs64 = |g: &GlobalSymbol| g.is_dynamic || g.defined_in.is_none();
    for (oi, obj) in objects.iter().enumerate() {
        for (input, sec_relas) in obj.relocations.iter().enumerate() {
            for rela in sec_relas {
                let si = rela.sym_idx as usize;
                if si >= obj.symbols.len() {
                    continue;
                }
                let sym = &obj.symbols[si];
                if sym.name.is_empty() {
                    continue;
                }
                match rela.rela_type {
                    R_AARCH64_ADR_PREL_PG_HI21
                    | R_AARCH64_ADD_ABS_LO12_NC
                    | R_AARCH64_LDST64_ABS_LO12_NC
                    | R_AARCH64_LDST32_ABS_LO12_NC
                    | R_AARCH64_LDST8_ABS_LO12_NC
                    | R_AARCH64_LDST16_ABS_LO12_NC => {
                        let sym_needs_got = if let Some(g) = globals.get(sym.name.as_str()) {
                            g.is_dynamic || g.defined_in.is_none()
                        } else {
                            sym.is_undefined() && !sym.is_local()
                        };
                        if sym_needs_got {
                            push_dyn_sym_name(
                                &mut dyn_sym_names,
                                &mut dyn_sym_set,
                                sym.name.to_string(),
                            );
                        }
                    }
                    R_AARCH64_ABS64 if !sym.is_local() => {
                        let loaded = section_map.get(&(oi, input)).is_some_and(|&(out, _)| {
                            output_sections[out].flags & SHF_ALLOC != 0
                                && output_sections[out].sh_type != SHT_NOBITS
                        });
                        if loaded
                            && globals
                                .get(sym.name.as_str())
                                .is_some_and(|g| imported_abs64(g) && g.visibility == STV_DEFAULT)
                        {
                            push_dyn_sym_name(
                                &mut dyn_sym_names,
                                &mut dyn_sym_set,
                                sym.name.to_string(),
                            );
                        }
                    }
                    // A TLS variable of another module.
                    t if TlsKind::of(t).is_some() && !sym.is_local() => {
                        let undefined = globals
                            .get(sym.name.as_str())
                            .map_or(sym.is_undefined(), |g| {
                                g.is_dynamic || g.defined_in.is_none()
                            });
                        if undefined {
                            push_dyn_sym_name(
                                &mut dyn_sym_names,
                                &mut dyn_sym_set,
                                sym.name.to_string(),
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    drop(dyn_sym_set);

    // Reorder dyn_sym_names: undefined/import symbols first, then defined/export symbols.
    // The .gnu.hash table only covers defined symbols (those after symoffset).
    // Undefined symbols must be placed before symoffset so the dynamic linker
    // doesn't incorrectly find them during symbol lookup in this library.
    let mut undef_names: Vec<String> = Vec::new();
    let mut def_names: Vec<String> = Vec::new();
    for name in &dyn_sym_names {
        let is_undef = if let Some(g) = globals.get(name) {
            g.is_dynamic || g.defined_in.is_none() || g.section_idx == SHN_UNDEF
        } else {
            true
        };
        if is_undef {
            undef_names.push(name.clone());
        } else {
            def_names.push(name.clone());
        }
    }
    dyn_sym_names = Vec::new();
    dyn_sym_names.extend(undef_names.iter().cloned());
    let so_undef_count = dyn_sym_names.len();
    dyn_sym_names.extend(def_names.iter().cloned());

    for name in &dyn_sym_names {
        dynstr.add(name);
    }

    let dynsym_count = 1 + dyn_sym_names.len();
    let dynsym_size = dynsym_count as u64 * 24;
    let dynstr_size = dynstr.as_bytes().len() as u64;

    // .gnu.hash - only covers defined symbols (after the undefined ones).
    // Shared oracle-measured sizing (linker_common/hash.rs); the previous
    // single 64-bit word at shift 6 saturated beyond ~30 exports.
    let gnu_hash_symoffset: usize = 1 + so_undef_count;
    let num_hashed = dyn_sym_names.len() - so_undef_count;
    let gnu_hp = linker_common::gnu_hash_params(num_hashed, 64);
    let gnu_hash_nbuckets = gnu_hp.nbuckets;
    let gnu_hash_bloom_size: u32 = gnu_hp.bloom_size;
    let gnu_hash_bloom_shift: u32 = gnu_hp.bloom_shift;

    // One hash pass feeds bloom, bucket sort and chains (index permutation
    // tracks the reorder, so a pre/post-sort mismatch is impossible).
    let mut hashed_sym_hashes: Vec<u32> = dyn_sym_names[so_undef_count..]
        .iter()
        .map(|name| linker_common::gnu_hash(name.as_bytes()))
        .collect();
    let bloom_words = linker_common::build_gnu_bloom(&hashed_sym_hashes, &gnu_hp, 64);

    // Counting sort (shared with the other backends): one histogram, one
    // prefix sum, one scatter -- no O(n log n) divisions by `nbuckets`.
    linker_common::sort_gnu_hash_buckets(
        &mut dyn_sym_names[so_undef_count..],
        &mut hashed_sym_hashes,
        gnu_hash_nbuckets,
    );
    // This is the final dynsym order (including the GNU-hash permutation).
    // Borrow the stable names to avoid a linear `.position()` for each
    // relocation's symbol index below.
    let dyn_sym_indices: FxHashMap<&str, u64> = dyn_sym_names
        .iter()
        .enumerate()
        .map(|(index, name)| (name.as_str(), index as u64 + 1))
        .collect();

    let mut gnu_hash_buckets = vec![0u32; gnu_hash_nbuckets as usize];
    let mut gnu_hash_chains = vec![0u32; num_hashed];
    for (i, &h) in hashed_sym_hashes.iter().enumerate() {
        let bucket = (h % gnu_hash_nbuckets) as usize;
        if gnu_hash_buckets[bucket] == 0 {
            gnu_hash_buckets[bucket] = (gnu_hash_symoffset + i) as u32;
        }
        gnu_hash_chains[i] = h & !1;
    }
    // Chain-end marking in one linear pass (replaces the quadratic
    // per-bucket rescan).
    for i in 0..hashed_sym_hashes.len() {
        let last = i + 1 == hashed_sym_hashes.len()
            || (hashed_sym_hashes[i + 1] % gnu_hash_nbuckets)
                != (hashed_sym_hashes[i] % gnu_hash_nbuckets);
        if last {
            gnu_hash_chains[i] |= 1;
        }
    }

    let gnu_hash_size: u64 = 16
        + (gnu_hash_bloom_size as u64 * 8)
        + (gnu_hash_nbuckets as u64 * 4)
        + (num_hashed as u64 * 4);

    let has_init_array = output_sections
        .iter()
        .any(|s| s.name == ".init_array" && s.mem_size > 0);
    let has_fini_array = output_sections
        .iter()
        .any(|s| s.name == ".fini_array" && s.mem_size > 0);
    let so_plt_size: u64 = if so_plt_names.is_empty() {
        0
    } else {
        32 + 16 * so_plt_names.len() as u64
    };
    let so_got_plt_count: u64 = if so_plt_names.is_empty() {
        0
    } else {
        3 + so_plt_names.len() as u64
    };
    let so_got_plt_size: u64 = so_got_plt_count * 8;
    let so_rela_plt_size: u64 = so_plt_names.len() as u64 * 24;

    let mut dyn_count = needed_sonames.len() as u64 + 12; // base 10 + 2 for FLAGS/FLAGS_1
    if soname.is_some() {
        dyn_count += 1;
    }
    if rpath.is_some() {
        dyn_count += 1;
    }
    if has_init_array {
        dyn_count += 2;
    }
    if has_fini_array {
        dyn_count += 2;
    }
    if !so_plt_names.is_empty() {
        dyn_count += 4;
    } // PLTGOT, PLTRELSZ, PLTREL, JMPREL
    // DT_INIT / DT_FINI: existence from symbol definedness before layout,
    // values read at emission once addresses are final.
    let init_fini = linker_common::image_init_fini(globals);
    dyn_count += u64::from(init_fini.0) + u64::from(init_fini.1);
    let dynamic_size = dyn_count * 16;

    let has_tls_sections = output_sections
        .iter()
        .any(|s| s.flags & SHF_TLS != 0 && s.flags & SHF_ALLOC != 0);

    // Promote read-only sections that have R_AARCH64_ABS64 relocations to writable.
    // These sections contain embedded pointers that become R_AARCH64_RELATIVE dynamic
    // relocations, so the dynamic linker must be able to write to them at load time.
    {
        // Build a set of output section indices that have ABS64 relocs targeting them
        let mut needs_write: crate::common::fx_hash::FxHashSet<usize> =
            crate::common::fx_hash::FxHashSet::default();
        for obj_idx in 0..objects.len() {
            for sec_idx in 0..objects[obj_idx].sections.len() {
                let relas = &objects[obj_idx].relocations[sec_idx];
                let has_abs64 = relas.iter().any(|r| r.rela_type == R_AARCH64_ABS64);
                if has_abs64 {
                    if let Some(&(out_idx, _)) = section_map.get(&(obj_idx, sec_idx)) {
                        needs_write.insert(out_idx);
                    }
                }
            }
        }
        for idx in needs_write {
            if output_sections[idx].flags & SHF_WRITE == 0
                && output_sections[idx].flags & SHF_EXECINSTR == 0
            {
                output_sections[idx].flags |= SHF_WRITE;
            }
        }
    }

    // Check if there are any pure-rodata (non-writable, non-executable) sections remaining
    let has_rodata = output_sections.iter().any(|s| {
        s.flags & SHF_ALLOC != 0
            && s.flags & SHF_EXECINSTR == 0
            && s.flags & SHF_WRITE == 0
            && s.sh_type != SHT_NOBITS
    });
    // A `-shared` output never has PT_INTERP, even when an input defines
    // `_start` or the user passes `--dynamic-linker` (GNU ld and LLD behavior).

    // PHDR, LOAD R, LOAD RX, [LOAD R(rodata)], LOAD RW, DYNAMIC, GNU_STACK, [TLS]
    let mut phdr_count: u64 = 7; // base: PHDR + LOAD R + LOAD RX + LOAD RW + DYNAMIC + GNU_STACK + GNU_RELRO
    if has_rodata {
        phdr_count += 1;
    }
    if has_tls_sections {
        phdr_count += 1;
    }
    if EhFrameHdr::wanted(output_sections) {
        phdr_count += 1;
    }
    let phdr_total_size = phdr_count * 56;

    // === Layout ===
    let mut offset = 64 + phdr_total_size;
    offset = (offset + 7) & !7;
    let gnu_hash_offset = offset;
    let gnu_hash_addr = base_addr + offset;
    offset += gnu_hash_size;
    offset = (offset + 7) & !7;
    let dynsym_offset = offset;
    let dynsym_addr = base_addr + offset;
    offset += dynsym_size;
    let dynstr_offset = offset;
    let dynstr_addr = base_addr + offset;
    offset += dynstr_size;

    // Text segment
    offset = (offset + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
    let text_page_offset = offset;
    let text_page_addr = base_addr + offset;
    for sec in output_sections.iter_mut() {
        if sec.flags & SHF_EXECINSTR != 0 && sec.flags & SHF_ALLOC != 0 {
            let a = sec.alignment.max(4);
            offset = (offset + a - 1) & !(a - 1);
            sec.addr = base_addr + offset;
            sec.file_offset = offset;
            offset += sec.mem_size;
        }
    }
    // PLT stubs (in text segment, after .text sections)
    let so_plt_offset: u64;
    let so_plt_addr: u64;
    if so_plt_size > 0 {
        offset = (offset + 15) & !15; // align to 16 bytes
        so_plt_offset = offset;
        so_plt_addr = base_addr + offset;
        offset += so_plt_size;
    } else {
        so_plt_offset = 0;
        so_plt_addr = 0;
    }
    let text_total_size = offset - text_page_offset;

    // Rodata
    offset = (offset + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
    let rodata_page_offset = offset;
    let rodata_page_addr = base_addr + offset;
    for sec in output_sections.iter_mut() {
        if sec.flags & SHF_ALLOC != 0
            && sec.flags & SHF_EXECINSTR == 0
            && sec.flags & SHF_WRITE == 0
            && sec.sh_type != SHT_NOBITS
        {
            let a = sec.alignment.max(1);
            offset = (offset + a - 1) & !(a - 1);
            sec.addr = base_addr + offset;
            sec.file_offset = offset;
            offset += sec.mem_size;
        }
    }
    let eh_frame_hdr = EhFrameHdr::reserve(objects, output_sections, &mut offset, base_addr);
    let rodata_total_size = offset - rodata_page_offset;

    // RW segment
    offset = (offset + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
    let rw_page_offset = offset;
    let rw_page_addr = base_addr + offset;

    let mut init_array_addr_so = 0u64;
    let mut init_array_size_so = 0u64;
    let mut fini_array_addr_so = 0u64;
    let mut fini_array_size_so = 0u64;

    for sec in output_sections.iter_mut() {
        if sec.name == ".init_array" {
            let a = sec.alignment.max(8);
            offset = (offset + a - 1) & !(a - 1);
            sec.addr = base_addr + offset;
            sec.file_offset = offset;
            init_array_addr_so = sec.addr;
            init_array_size_so = sec.mem_size;
            offset += sec.mem_size;
            break;
        }
    }
    for sec in output_sections.iter_mut() {
        if sec.name == ".fini_array" {
            let a = sec.alignment.max(8);
            offset = (offset + a - 1) & !(a - 1);
            sec.addr = base_addr + offset;
            sec.file_offset = offset;
            fini_array_addr_so = sec.addr;
            fini_array_size_so = sec.mem_size;
            offset += sec.mem_size;
            break;
        }
    }

    // Reserve space for .rela.dyn (R_AARCH64_RELATIVE + R_AARCH64_GLOB_DAT entries)
    offset = (offset + 7) & !7;
    let rela_dyn_offset = offset;
    let rela_dyn_addr = base_addr + offset;
    let mut max_rela_count: usize = 0;
    let tls_got = TlsGot::collect(objects, globals);
    max_rela_count += tls_got.dynamic_reloc_count();
    // Count ABS64 relocations (RELATIVE or symbolic imports).
    for obj in objects.iter() {
        for sec_relas in &obj.relocations {
            for rela in sec_relas {
                if rela.rela_type == R_AARCH64_ABS64 {
                    max_rela_count += 1;
                }
            }
        }
    }
    for sec in output_sections.iter() {
        if sec.name == ".init_array" || sec.name == ".fini_array" {
            max_rela_count += (sec.mem_size / 8) as usize;
        }
    }
    // Pre-count GOT entries that will need dynamic relocations (RELATIVE or GLOB_DAT).
    // This must be done before layout to correctly reserve .rela.dyn space.
    {
        let mut got_pre_count: usize = 0;
        let mut got_pre_names: FxHashSet<&str> = FxHashSet::default();
        for obj in objects.iter() {
            for sec_relas in &obj.relocations {
                for rela in sec_relas {
                    let si = rela.sym_idx as usize;
                    if si >= obj.symbols.len() {
                        continue;
                    }
                    let sym_name = &obj.symbols[si].name;
                    if sym_name.is_empty() {
                        continue;
                    }
                    let needs_got = match rela.rela_type {
                        R_AARCH64_ADR_GOT_PAGE | R_AARCH64_LD64_GOT_LO12_NC => true,
                        R_AARCH64_ADR_PREL_PG_HI21
                        | R_AARCH64_ADD_ABS_LO12_NC
                        | R_AARCH64_LDST64_ABS_LO12_NC
                        | R_AARCH64_LDST32_ABS_LO12_NC
                        | R_AARCH64_LDST8_ABS_LO12_NC
                        | R_AARCH64_LDST16_ABS_LO12_NC => {
                            if let Some(g) = globals.get(sym_name.as_str()) {
                                g.is_dynamic || g.defined_in.is_none()
                            } else {
                                obj.symbols[si].is_undefined() && !obj.symbols[si].is_local()
                            }
                        }
                        _ => false,
                    };
                    if needs_got && got_pre_names.insert(sym_name.as_str()) {
                        got_pre_count += 1;
                    }
                }
            }
        }
        max_rela_count += got_pre_count;
    }
    let rela_dyn_max_size = max_rela_count as u64 * 24;
    offset += rela_dyn_max_size;

    offset = (offset + 7) & !7;
    let dynamic_offset = offset;
    let dynamic_addr_so = base_addr + offset;
    offset += dynamic_size;

    // RELA.PLT for JUMP_SLOT relocations.  Emitted inside the RELRO window:
    // its content is link-time final (bfd keeps .rela.dyn/.rela.plt in the
    // read-only part of the dynamic-info region).
    let so_rela_plt_offset: u64;
    let so_rela_plt_addr: u64;
    if so_rela_plt_size > 0 {
        offset = (offset + 7) & !7;
        so_rela_plt_offset = offset;
        so_rela_plt_addr = base_addr + offset;
        offset += so_rela_plt_size;
    } else {
        so_rela_plt_offset = 0;
        so_rela_plt_addr = 0;
    }

    // GOT for locally-resolved symbols AND undefined/dynamic symbols referenced
    // by ADRP/ADD pairs that need GOT indirection in shared libraries.
    let got_offset = offset;
    let got_addr = base_addr + offset;
    let mut got_needed: Vec<String> = Vec::new();
    let mut got_needed_set: FxHashSet<&str> = FxHashSet::default();
    for obj in objects.iter() {
        for sec_relas in &obj.relocations {
            for rela in sec_relas {
                let si = rela.sym_idx as usize;
                if si >= obj.symbols.len() {
                    continue;
                }
                let sym = &obj.symbols[si];
                if sym.name.is_empty() {
                    continue;
                }
                // Skip local symbols - they don't need GOT entries in dynsym
                // (e.g. static _Thread_local variables)
                if sym.is_local() {
                    continue;
                }
                match rela.rela_type {
                    R_AARCH64_ADR_GOT_PAGE | R_AARCH64_LD64_GOT_LO12_NC => {
                        if got_needed_set.insert(sym.name.as_str()) {
                            got_needed.push(sym.name.to_string());
                        }
                    }
                    // In shared libraries, ADRP/ADD for undefined/dynamic symbols must
                    // go through the GOT since the symbol address is only known at runtime.
                    R_AARCH64_ADR_PREL_PG_HI21
                    | R_AARCH64_ADD_ABS_LO12_NC
                    | R_AARCH64_LDST64_ABS_LO12_NC
                    | R_AARCH64_LDST32_ABS_LO12_NC
                    | R_AARCH64_LDST8_ABS_LO12_NC
                    | R_AARCH64_LDST16_ABS_LO12_NC => {
                        let sym_needs_got = if let Some(g) = globals.get(sym.name.as_str()) {
                            g.is_dynamic || g.defined_in.is_none()
                        } else {
                            sym.is_undefined() && !sym.is_local()
                        };
                        if sym_needs_got && got_needed_set.insert(sym.name.as_str()) {
                            got_needed.push(sym.name.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    // The TLS slots (`tls_got.rs`) follow the address slots in `.got`.
    let tls_got_base = got_needed.len() as u64 * 8;
    let got_size = tls_got_base + tls_got.size;
    offset += got_size;

    // GOT.PLT for PLT symbols — covered by RELRO: this emitter always runs
    // eager binding (DT_FLAGS=DF_BIND_NOW / DT_FLAGS_1=DF_1_NOW are
    // unconditional below), so the .got.plt slots are link-time final.
    // bfd's `-z now` layout rule; lld/mold match it.
    let so_got_plt_offset: u64;
    let so_got_plt_addr: u64;
    if so_got_plt_size > 0 {
        offset = (offset + 7) & !7;
        so_got_plt_offset = offset;
        so_got_plt_addr = base_addr + offset;
        offset += so_got_plt_size;
    } else {
        so_got_plt_offset = 0;
        so_got_plt_addr = 0;
    }

    // RELRO boundary: [init/fini arrays, .dynamic, .rela.plt, .got, .got.plt]
    // closes at the page edge.  ld.so rounds [vaddr, vaddr+memsz) down to
    // page edges before mprotect(PROT_READ), so a boundary that does not
    // reach the next page protects nothing — bfd/lld right-size identically.
    let relro_boundary_offset = (offset + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);

    // Writable tails (.data/TLS/.bss) start on the fresh page after the
    // boundary; otherwise the page-rounded mprotect over-protects them
    // (write faults) — or, if sized sub-page, protects nothing.
    let any_writable_tail = output_sections.iter().any(|sec| {
        sec.flags & SHF_ALLOC != 0
            && (sec.flags & SHF_WRITE != 0 || sec.flags & SHF_TLS != 0)
            && sec.name != ".init_array"
            && sec.name != ".fini_array"
    });
    if any_writable_tail {
        offset = relro_boundary_offset;
    }

    for sec in output_sections.iter_mut() {
        if sec.flags & SHF_ALLOC != 0
            && sec.flags & SHF_WRITE != 0
            && sec.sh_type != SHT_NOBITS
            && sec.name != ".init_array"
            && sec.name != ".fini_array"
            && sec.flags & SHF_TLS == 0
        {
            let a = sec.alignment.max(1);
            offset = (offset + a - 1) & !(a - 1);
            sec.addr = base_addr + offset;
            sec.file_offset = offset;
            offset += sec.mem_size;
        }
    }

    // TLS
    let mut tls_addr = 0u64;
    let mut tls_file_offset_so = 0u64;
    let mut tls_file_size = 0u64;
    let mut tls_mem_size = 0u64;
    let mut tls_align = 1u64;
    for sec in output_sections.iter_mut() {
        if sec.flags & SHF_TLS != 0 && sec.flags & SHF_ALLOC != 0 && sec.sh_type != SHT_NOBITS {
            let a = sec.alignment.max(1);
            offset = (offset + a - 1) & !(a - 1);
            sec.addr = base_addr + offset;
            sec.file_offset = offset;
            if tls_addr == 0 {
                tls_addr = sec.addr;
                tls_file_offset_so = offset;
                tls_align = a;
            }
            tls_file_size += sec.mem_size;
            tls_mem_size += sec.mem_size;
            offset += sec.mem_size;
        }
    }
    if tls_addr == 0 && has_tls_sections {
        tls_addr = base_addr + offset;
        tls_file_offset_so = offset;
    }
    for sec in output_sections.iter_mut() {
        if sec.flags & SHF_TLS != 0 && sec.sh_type == SHT_NOBITS {
            let a = sec.alignment.max(1);
            let aligned = (tls_mem_size + a - 1) & !(a - 1);
            sec.addr = tls_addr + aligned;
            sec.file_offset = offset;
            tls_mem_size = aligned + sec.mem_size;
            if a > tls_align {
                tls_align = a;
            }
        }
    }
    tls_mem_size = (tls_mem_size + tls_align - 1) & !(tls_align - 1);
    let has_tls = tls_addr != 0;

    let bss_addr = base_addr + offset;
    let mut bss_size = 0u64;
    for sec in output_sections.iter_mut() {
        if sec.sh_type == SHT_NOBITS && sec.flags & SHF_ALLOC != 0 && sec.flags & SHF_TLS == 0 {
            let a = sec.alignment.max(1);
            let aligned = (bss_addr + bss_size + a - 1) & !(a - 1);
            bss_size = aligned - bss_addr + sec.mem_size;
            sec.addr = aligned;
            sec.file_offset = offset;
        }
    }

    // Merge section data
    for sec in output_sections.iter_mut() {
        if sec.sh_type == SHT_NOBITS {
            continue;
        }
        let mut data = vec![0u8; sec.mem_size as usize];
        for input in &sec.inputs {
            let sd = &objects[input.object_idx].section_data[input.section_idx];
            let s = input.output_offset as usize;
            let e = s + sd.len();
            if e <= data.len() && !sd.is_empty() {
                data[s..e].copy_from_slice(sd);
            }
        }
        sec.data = data;
    }

    // Update globals
    for (_, gsym) in globals.iter_mut() {
        if let Some(obj_idx) = gsym.defined_in {
            if gsym.allocated_common {
                if let Some(bss_sec) = output_sections.iter().find(|s| s.name == ".bss") {
                    gsym.value += bss_sec.addr;
                }
            } else if gsym.section_idx != SHN_UNDEF && gsym.section_idx != SHN_ABS {
                let si = gsym.section_idx as usize;
                if let Some(&(oi, so)) = section_map.get(&(obj_idx, si)) {
                    gsym.value += output_sections[oi].addr + so;
                }
            }
        }
    }

    // Linker-provided symbols for shared library
    let linker_addrs = LinkerSymbolAddresses {
        base_addr,
        got_addr,
        dynamic_addr: dynamic_addr_so,
        bss_addr,
        bss_size,
        text_end: text_page_addr + text_total_size,
        data_start: rw_page_addr,
        init_array_start: init_array_addr_so,
        init_array_size: init_array_size_so,
        fini_array_start: fini_array_addr_so,
        fini_array_size: fini_array_size_so,
        preinit_array_start: 0,
        preinit_array_size: 0,
        rela_iplt_start: 0,
        rela_iplt_size: 0,
    };
    for sym in &get_standard_linker_symbols(&linker_addrs) {
        let entry = globals.entry(sym.name.to_string()).or_insert(GlobalSymbol {
            value: 0,
            size: 0,
            info: (sym.binding << 4),
            defined_in: None,
            from_lib: None,
            plt_idx: None,
            got_idx: None,
            section_idx: SHN_ABS,
            allocated_common: false,
            is_dynamic: false,
            copy_reloc: false,
            lib_sym_value: 0,
            lib_in_exec: false,
            visibility: crate::backend::elf::STV_DEFAULT,
        });
        if entry.defined_in.is_none() && !entry.is_dynamic {
            entry.value = sym.value;
            entry.defined_in = Some(usize::MAX);
            entry.section_idx = SHN_ABS;
        }
    }

    // Auto-generate __start_<section> / __stop_<section> symbols (GNU ld feature)
    for (name, addr) in linker_common::resolve_start_stop_symbols(output_sections) {
        if let Some(entry) = globals.get_mut(&name) {
            if entry.defined_in.is_none() && !entry.is_dynamic {
                entry.value = addr;
                entry.defined_in = Some(usize::MAX);
                entry.section_idx = SHN_ABS;
            }
        }
    }

    // --defsym: expressions deferred until now (after layout + standard
    // symbols). See x86-64 emitter for the rationale.
    super::link::evaluate_pending_defsyms(globals, pending_defsyms)?;

    // Save RW segment file size before appending section headers
    let rw_end_offset = offset;

    // Debug sections follow the load image in the file, unmapped; the
    // section-header table is appended once the image is complete.
    offset = linker_common::place_debug_sections(output_sections, offset);

    // Build output buffer
    let file_size = offset as usize;
    let mut out = vec![0u8; file_size];

    // ELF header
    out[0..4].copy_from_slice(&ELF_MAGIC);
    out[4] = ELFCLASS64;
    out[5] = ELFDATA2LSB;
    out[6] = 1;
    w16(&mut out, 16, ET_DYN);
    w16(&mut out, 18, EM_AARCH64);
    w32(&mut out, 20, 1);
    // e_entry: address of _start when the link defines one (executable
    // ET_DYN, e.g. a shared-object main under a dynamic loader), else 0 —
    // the normal .so case, matching GNU ld.
    let e_entry = globals.get("_start").map(|g| g.value).unwrap_or(0);
    w64(&mut out, 24, e_entry);
    w64(&mut out, 32, 64); // e_phoff
    w64(&mut out, 40, 0); // e_shoff: set by append_section_headers
    w32(&mut out, 48, 0);
    w16(&mut out, 52, 64);
    w16(&mut out, 54, 56);
    w16(&mut out, 56, phdr_count as u16);
    w16(&mut out, 58, 64); // e_shentsize
    w16(&mut out, 60, 0); // e_shnum
    w16(&mut out, 62, 0); // e_shstrndx

    // Program headers
    let mut ph = 64usize;
    wphdr(
        &mut out,
        ph,
        PT_PHDR,
        PF_R,
        64,
        base_addr + 64,
        phdr_total_size,
        phdr_total_size,
        8,
    );
    ph += 56;
    let ro_seg_end = dynstr_offset + dynstr_size;
    wphdr(
        &mut out, ph, PT_LOAD, PF_R, 0, base_addr, ro_seg_end, ro_seg_end, PAGE_SIZE,
    );
    ph += 56;
    if text_total_size > 0 {
        wphdr(
            &mut out,
            ph,
            PT_LOAD,
            PF_R | PF_X,
            text_page_offset,
            text_page_addr,
            text_total_size,
            text_total_size,
            PAGE_SIZE,
        );
        ph += 56;
    } else {
        wphdr(
            &mut out,
            ph,
            PT_LOAD,
            PF_R | PF_X,
            text_page_offset,
            text_page_addr,
            0,
            0,
            PAGE_SIZE,
        );
        ph += 56;
    }
    if has_rodata {
        wphdr(
            &mut out,
            ph,
            PT_LOAD,
            PF_R,
            rodata_page_offset,
            rodata_page_addr,
            rodata_total_size,
            rodata_total_size,
            PAGE_SIZE,
        );
        ph += 56;
    }
    let rw_filesz = rw_end_offset - rw_page_offset;
    let rw_memsz = if bss_size > 0 {
        (bss_addr + bss_size) - rw_page_addr
    } else {
        rw_filesz
    };
    wphdr(
        &mut out,
        ph,
        PT_LOAD,
        PF_R | PF_W,
        rw_page_offset,
        rw_page_addr,
        rw_filesz,
        rw_memsz,
        PAGE_SIZE,
    );
    ph += 56;
    wphdr(
        &mut out,
        ph,
        PT_DYNAMIC,
        PF_R | PF_W,
        dynamic_offset,
        dynamic_addr_so,
        dynamic_size,
        dynamic_size,
        8,
    );
    ph += 56;
    // GNU_RELRO: [RW page start, page-aligned boundary) mprotected read-only
    // by ld.so after relocation — bfd's group composition. p_align=1 like
    // bfd/lld; glibc consumes only vaddr/memsz.
    wphdr(
        &mut out,
        ph,
        PT_GNU_RELRO,
        PF_R,
        rw_page_offset,
        rw_page_addr,
        relro_boundary_offset - rw_page_offset,
        relro_boundary_offset - rw_page_offset,
        1,
    );
    ph += 56;
    // GNU_STACK — OR of all input notes (trampoline units mark the note
    // SHF_EXECINSTR). (Mirrors i686/linker/shared.rs.)
    let exec_stack = objects.iter().any(|obj| {
        obj.sections
            .iter()
            .any(|s| s.name == ".note.GNU-stack" && (s.flags & SHF_EXECINSTR) != 0)
    });
    wphdr(
        &mut out,
        ph,
        PT_GNU_STACK,
        PF_R | PF_W | if exec_stack { PF_X } else { 0 },
        0,
        0,
        0,
        0,
        0x10,
    );
    ph += 56;
    // PT_GNU_EH_FRAME: libgcc's unwinder reaches this object's FDEs only
    // through it (dl_iterate_phdr).
    if let Some(h) = &eh_frame_hdr {
        wphdr(
            &mut out,
            ph,
            PT_GNU_EH_FRAME,
            PF_R,
            h.offset,
            h.vaddr,
            h.size,
            h.size,
            4,
        );
        ph += 56;
    }
    if has_tls {
        wphdr(
            &mut out,
            ph,
            PT_TLS,
            PF_R,
            tls_file_offset_so,
            tls_addr,
            tls_file_size,
            tls_mem_size,
            tls_align,
        );
    }

    // .gnu.hash
    let gh = gnu_hash_offset as usize;
    w32(&mut out, gh, gnu_hash_nbuckets);
    w32(&mut out, gh + 4, gnu_hash_symoffset as u32);
    w32(&mut out, gh + 8, gnu_hash_bloom_size);
    w32(&mut out, gh + 12, gnu_hash_bloom_shift);
    for (i, &w) in bloom_words.iter().enumerate() {
        w64(&mut out, gh + 16 + i * 8, w);
    }
    let buckets_off = gh + 16 + (gnu_hash_bloom_size as usize * 8);
    for (i, &b) in gnu_hash_buckets.iter().enumerate() {
        w32(&mut out, buckets_off + i * 4, b);
    }
    let chains_off = buckets_off + (gnu_hash_nbuckets as usize * 4);
    for (i, &c) in gnu_hash_chains.iter().enumerate() {
        w32(&mut out, chains_off + i * 4, c);
    }

    // .dynsym
    let import_has_strong_ref = linker_common::import_strong_refs(objects);
    // Defined entries whose `st_shndx` names a section header, resolved
    // once the header table exists: (entry, address, TLS).
    let mut dynsym_sections: Vec<(usize, u64, bool)> = Vec::new();
    let mut ds = dynsym_offset as usize + 24;
    for name in &dyn_sym_names {
        let no = dynstr.get_offset(name) as u32;
        w32(&mut out, ds, no);
        if let Some(gsym) = globals.get(name) {
            if gsym.defined_in.is_some() && !gsym.is_dynamic && gsym.section_idx != SHN_UNDEF {
                if ds + 5 < out.len() {
                    out[ds + 4] = gsym.info;
                    // The merged visibility rides in st_other: PROTECTED
                    // definitions are exported but bind internally, DEFAULT
                    // stays preemptible.  HIDDEN/INTERNAL never reach this
                    // arm (they are not exported above).
                    out[ds + 5] = gsym.visibility & 0x3;
                }
                // Absolute symbols (`--defsym k=77`) carry SHN_ABS so the
                // loader uses the value verbatim; a section-defined one names
                // its section header (below). A TLS symbol's value is its
                // offset in the TLS template (gABI): the loader adds the
                // module's TLS block offset to it.
                let tls = gsym.info & 0xf == STT_TLS;
                if gsym.section_idx == SHN_ABS {
                    w16(&mut out, ds + 6, SHN_ABS);
                } else {
                    dynsym_sections.push((ds, gsym.value, tls));
                }
                let value = if tls {
                    gsym.value.wrapping_sub(tls_addr)
                } else {
                    gsym.value
                };
                w64(&mut out, ds + 8, value);
                w64(&mut out, ds + 16, gsym.size);
            } else {
                // Import: WEAK iff every reference is weak (see
                // `import_strong_refs`), never the provider's binding --
                // libc's GLOBAL `__cxa_finalize` used to turn crtbeginS's
                // weak-only reference strong, and a weak libc alias would
                // have turned an ordinary call weak.
                let bind = match import_has_strong_ref.get(name.as_str()) {
                    Some(false) => STB_WEAK,
                    Some(true) => STB_GLOBAL,
                    None => gsym.info >> 4,
                };
                let orig_type = gsym.info & 0xf;
                let stype = if so_plt_set.contains(name.as_str()) {
                    STT_FUNC
                } else if orig_type != 0 {
                    orig_type
                } else {
                    0u8
                };
                if ds + 5 < out.len() {
                    out[ds + 4] = (bind << 4) | stype;
                    out[ds + 5] = 0;
                }
                w16(&mut out, ds + 6, 0);
                w64(&mut out, ds + 8, 0);
                w64(&mut out, ds + 16, 0);
            }
        } else {
            let stype = if so_plt_set.contains(name.as_str()) {
                STT_FUNC
            } else {
                0u8 /* STT_NOTYPE */
            };
            if ds + 5 < out.len() {
                out[ds + 4] = (STB_GLOBAL << 4) | stype;
                out[ds + 5] = 0;
            }
            w16(&mut out, ds + 6, 0);
            w64(&mut out, ds + 8, 0);
            w64(&mut out, ds + 16, 0);
        }
        ds += 24;
    }

    // .dynstr
    write_bytes(&mut out, dynstr_offset as usize, dynstr.as_bytes());

    // Section data
    for sec in output_sections.iter() {
        if sec.sh_type == SHT_NOBITS || sec.data.is_empty() {
            continue;
        }
        write_bytes(&mut out, sec.file_offset as usize, &sec.data);
    }

    // GOT entries
    let mut got_sym_addrs: FxHashMap<String, u64> = FxHashMap::default();
    for (i, name) in got_needed.iter().enumerate() {
        let gea = got_addr + i as u64 * 8;
        got_sym_addrs.insert(name.clone(), gea);
        if let Some(gsym) = globals.get(name) {
            if gsym.defined_in.is_some() && !gsym.is_dynamic {
                w64(&mut out, (got_offset + i as u64 * 8) as usize, gsym.value);
            }
        }
    }
    // For PLT symbols referenced via GOT (ADR_GOT_PAGE/LD64_GOT_LO12_NC),
    // point to the GOT.PLT entry so the dynamic linker resolves them
    for (i, name) in so_plt_names.iter().enumerate() {
        let gea = so_got_plt_addr + 24 + i as u64 * 8;
        if !got_sym_addrs.contains_key(name) {
            got_sym_addrs.insert(name.clone(), gea);
        }
    }

    // Apply relocations and collect dynamic relocation entries
    let globals_snap: FxHashMap<String, GlobalSymbol> = globals.clone();
    // Each entry: (offset, r_info, addend)
    let mut rela_dyn_entries: Vec<(u64, u64, u64)> = Vec::new();
    const R_AARCH64_RELATIVE_DYN: u64 = 1027;
    const R_AARCH64_GLOB_DAT_DYN: u64 = 1025;

    // RELATIVE for locally-defined GOT entries, GLOB_DAT for undefined/dynamic GOT entries
    for (i, name) in got_needed.iter().enumerate() {
        let gea = got_addr + i as u64 * 8;
        if let Some(gsym) = globals_snap.get(name) {
            if gsym.defined_in.is_some() && !gsym.is_dynamic {
                rela_dyn_entries.push((gea, R_AARCH64_RELATIVE_DYN, gsym.value));
            } else {
                // Dynamic/undefined symbol: emit GLOB_DAT with the dynsym index
                let si = dyn_sym_indices.get(name.as_str()).copied().unwrap_or(0);
                rela_dyn_entries.push((gea, (si << 32) | R_AARCH64_GLOB_DAT_DYN, 0));
            }
        } else {
            // Symbol not in globals - try to find in dynsym for GLOB_DAT
            let si = dyn_sym_indices.get(name.as_str()).copied().unwrap_or(0);
            if si != 0 {
                rela_dyn_entries.push((gea, (si << 32) | R_AARCH64_GLOB_DAT_DYN, 0));
            }
        }
    }

    for slot in &tls_got.slots {
        let at = got_addr + tls_got_base + slot.offset;
        let sym = &objects[slot.obj_idx].symbols[slot.sym_idx];
        let template_off = || {
            reloc::resolve_sym(
                slot.obj_idx,
                sym,
                &globals_snap,
                section_map,
                output_sections,
            )
            .wrapping_sub(tls_addr)
        };
        let si = if slot.preemptible {
            dyn_sym_indices
                .get(sym.name.as_str())
                .copied()
                .ok_or_else(|| format!("missing dynamic symbol for AArch64 TLS '{}'", sym.name))?
                << 32
        } else {
            0
        };
        match slot.kind {
            TlsKind::Ie | TlsKind::Desc => {
                let r_type = if slot.kind == TlsKind::Ie {
                    R_AARCH64_TLS_TPREL64
                } else {
                    R_AARCH64_TLSDESC
                };
                let addend = if slot.preemptible { 0 } else { template_off() };
                rela_dyn_entries.push((at, si | r_type, addend));
            }
            TlsKind::Gd => {
                rela_dyn_entries.push((at, si | R_AARCH64_TLS_DTPMOD64, 0));
                if slot.preemptible {
                    rela_dyn_entries.push((at + 8, si | R_AARCH64_TLS_DTPREL64, 0));
                } else {
                    let word = (got_offset + tls_got_base + slot.offset + 8) as usize;
                    w64(&mut out, word, template_off());
                }
            }
        }
    }

    for obj_idx in 0..objects.len() {
        for sec_idx in 0..objects[obj_idx].sections.len() {
            let relas = &objects[obj_idx].relocations[sec_idx];
            if relas.is_empty() {
                continue;
            }
            let (out_idx, sec_off) = match section_map.get(&(obj_idx, sec_idx)) {
                Some(&v) => v,
                None => continue,
            };
            // Unloaded (debug) sections resolve statically in `debug.rs`.
            if output_sections[out_idx].flags & SHF_ALLOC == 0 {
                continue;
            }
            let sa = output_sections[out_idx].addr;
            let sfo = output_sections[out_idx].file_offset;

            for rela in relas {
                if rela.rela_type == R_AARCH64_NONE {
                    continue;
                }
                reloc::validate_address_site(
                    rela.rela_type,
                    rela.offset,
                    rela.sym_idx,
                    objects[obj_idx].section_data[sec_idx].len(),
                    objects[obj_idx].symbols.len(),
                )?;
                let si = rela.sym_idx as usize;
                if si >= objects[obj_idx].symbols.len() {
                    continue;
                }
                let sym = &objects[obj_idx].symbols[si];
                let p = sa + sec_off + rela.offset;
                let fp = (sfo + sec_off + rela.offset) as usize;
                let a = rela.addend;
                let s =
                    reloc::resolve_sym(obj_idx, sym, &globals_snap, section_map, output_sections);

                match rela.rela_type {
                    R_AARCH64_ABS64 => {
                        let import = globals_snap
                            .get(sym.name.as_str())
                            .filter(|g| !sym.is_local() && imported_abs64(g));
                        if let Some(g) = import {
                            if g.visibility == STV_DEFAULT {
                                let sym_index = dyn_sym_indices
                                    .get(sym.name.as_str())
                                    .copied()
                                    .ok_or_else(|| {
                                        format!(
                                            "missing dynamic symbol for ABS64 import '{}'",
                                            sym.name
                                        )
                                    })?;
                                let info = (sym_index << 32) | u64::from(R_AARCH64_ABS64);
                                w64(&mut out, fp, 0);
                                rela_dyn_entries.push((p, info, a as u64));
                            } else if g.info >> 4 == STB_WEAK {
                                w64(&mut out, fp, a as u64);
                            } else {
                                return Err(format!(
                                    "undefined non-default-visible AArch64 symbol '{}'",
                                    sym.name
                                ));
                            }
                        } else {
                            let val = s.wrapping_add_signed(a);
                            w64(&mut out, fp, val);
                            if s != 0 {
                                rela_dyn_entries.push((p, R_AARCH64_RELATIVE_DYN, val));
                            }
                        }
                    }
                    R_AARCH64_ABS32 => {
                        w32(&mut out, fp, (s as i64 + a) as u32);
                    }
                    R_AARCH64_PREL64 => {
                        w64(&mut out, fp, (s as i64 + a - p as i64) as u64);
                    }
                    R_AARCH64_PREL32 | R_AARCH64_PREL16 => {
                        let val = (s as i64 + a - p as i64) as u32;
                        if rela.rela_type == R_AARCH64_PREL32 {
                            w32(&mut out, fp, val);
                        } else {
                            w16(&mut out, fp, val as u16);
                        }
                    }
                    R_AARCH64_ADR_PREL_PG_HI21 => {
                        // Undefined/dynamic symbols in shared libs are reached
                        // through a GOT slot: `adrp` takes the slot's page and
                        // the following `ldr` completes the address.
                        let got_page = got_sym_addrs
                            .get(sym.name.as_str())
                            .filter(|_| {
                                s == 0
                                    || globals_snap
                                        .get(sym.name.as_str())
                                        .is_some_and(|g| g.is_dynamic || g.defined_in.is_none())
                            })
                            .copied();
                        let page = match got_page {
                            Some(gea) => gea & !0xFFF,
                            None => {
                                // Direct form: same section proof as the ADR
                                // arm below. Without it a target in a
                                // non-allocated section encodes a page number
                                // for a file offset, which the loader resolves
                                // to the load bias (ADRP's +-4 GiB range never
                                // catches this, unlike ADR's +-1 MiB).
                                if !reloc::adr_target_is_addressable(
                                    obj_idx,
                                    sym,
                                    &globals_snap,
                                    section_map,
                                    output_sections,
                                ) {
                                    return Err(reloc::adr_section_error(&sym.name));
                                }
                                ((s as i64).wrapping_add(a) as u64) & !0xFFF
                            }
                        };
                        let page_p = p & !0xFFF;
                        let imm = (page as i64).wrapping_sub(page_p as i64) >> 12;
                        reloc::encode_adrp(&mut out, fp, imm)?;
                    }
                    R_AARCH64_ADR_PREL_LO21 => {
                        // Load bias cancels only for a locally bound,
                        // section-relative target. ADR cannot implement symbol
                        // interposition or an absolute address in an ET_DYN.
                        //
                        // "Non-preemptible" alone does NOT establish the
                        // section-relative precondition (review F3, model
                        // counterexample + linked-object reproducer): symbol
                        // index 0, a named local UNDEFINED symbol and a symbol
                        // whose defining input section was discarded all
                        // resolve to a numeric S = 0 that passes the signed-
                        // displacement check while baking the load bias into
                        // the instruction — at runtime the ADR yields B + S
                        // instead of S (P = 0x10000, B = 0x70000000 -> the
                        // register holds 0x70000000, not 0).  The precondition
                        // is the SECTION MAPPING, so verify it explicitly
                        // instead of inferring it from the resolved address:
                        // address zero can be a legitimate resolution.
                        if rela.sym_idx == 0 {
                            return Err(format!(
                                "ADR relocation at {:#x} references the null symbol (index 0); \
                                 a same-section label or local symbol is required",
                                p
                            ));
                        }
                        let global = globals_snap.get(sym.name.as_str());
                        // Preemption rule for an ET_DYN (PR #821 F2, with
                        // the review's binding contract): a GLOBAL/WEAK
                        // symbol is ADR-eligible only when the merged
                        // visibility is non-default (HIDDEN/PROTECTED/
                        // INTERNAL bind internally) AND the resolution is a
                        // local definition (not dynamic, not undefined).
                        // A DEFAULT-visibility global stays interposable in
                        // a shared object even when this link defines it —
                        // an executable may interpose it — so it can never
                        // take a link-time displacement.
                        let (vis, resolved_locally) = global
                            .map(|g| (g.visibility & 0x3, g.defined_in.is_some() && !g.is_dynamic))
                            .unwrap_or((STV_DEFAULT, false));
                        let preemptible =
                            sym.binding() != STB_LOCAL && (vis == STV_DEFAULT || !resolved_locally);
                        if preemptible || sym.shndx == SHN_ABS {
                            return Err(format!(
                                "ADR relocation requires a locally bound section-relative symbol: '{}'",
                                sym.name
                            ));
                        }
                        // The section-relative precondition is structural
                        // for the symbols resolve_sym() serves through the
                        // SECTION MAP (locals and section symbols): their
                        // input section must have survived the merge, or S
                        // degenerates to 0/garbage and the encoded
                        // displacement resolves to the load bias at runtime.
                        // Named global/weak symbols resolve through the
                        // globals table instead — their degenerate cases
                        // (undefined, dynamic, ABS) are already rejected by
                        // the preemptible/ABS checks above, and a hidden
                        // UNDEFINED reference whose definition lives in
                        // another input is legitimate (merged into one
                        // GlobalSymbol by registration).
                        // Surviving is not enough: the section must also be
                        // `SHF_ALLOC`. A debug or other non-loadable section is
                        // written after the image near file offset 0, so an
                        // `adr` into it encodes a displacement to a file
                        // offset, not to anything the loader maps -- and since
                        // this linker keeps `.debug_*` sections now, "section
                        // dropped" no longer covers that case. The predicate
                        // is shared with the static and dynamic writers, so
                        // all three refuse the same inputs.
                        if !reloc::adr_target_is_addressable(
                            obj_idx,
                            sym,
                            &globals_snap,
                            section_map,
                            output_sections,
                        ) {
                            return Err(reloc::adr_section_error(&sym.name));
                        }
                        let delta = (s as i64).wrapping_add(a).wrapping_sub(p as i64);
                        reloc::encode_adr(&mut out, fp, delta)?;
                    }
                    R_AARCH64_ADD_ABS_LO12_NC => {
                        // For undefined/dynamic symbols in shared libs, convert ADD to LDR from GOT
                        if let Some(&gea) = got_sym_addrs.get(sym.name.as_str()) {
                            if s == 0
                                || globals_snap
                                    .get(sym.name.as_str())
                                    .is_some_and(|g| g.is_dynamic || g.defined_in.is_none())
                            {
                                // Convert: ADD Xd, Xn, #imm -> LDR Xd, [Xn, #imm]
                                // The ADD instruction loaded address = base + lo12
                                // We need LDR to dereference the GOT entry instead
                                let lo12 = (gea & 0xFFF) as u32;
                                if fp + 4 <= out.len() {
                                    let insn = read_u32(&out, fp);
                                    let rd = insn & 0x1f;
                                    let rn = (insn >> 5) & 0x1f;
                                    // LDR Xd, [Xn, #imm] = 0xF9400000 | (imm/8 << 10) | (Rn << 5) | Rd
                                    let ldr = 0xf9400000u32 | ((lo12 / 8) << 10) | (rn << 5) | rd;
                                    w32(&mut out, fp, ldr);
                                }
                            } else {
                                let sa_val = (s as i64).wrapping_add(a) as u64;
                                reloc::encode_add_imm12(&mut out, fp, (sa_val & 0xFFF) as u32);
                            }
                        } else {
                            let sa_val = (s as i64).wrapping_add(a) as u64;
                            reloc::encode_add_imm12(&mut out, fp, (sa_val & 0xFFF) as u32);
                        }
                    }
                    R_AARCH64_CALL26 | R_AARCH64_JUMP26 => {
                        if fp + 4 > out.len() {
                            continue;
                        }
                        let mut target = (s as i64 + a) as u64;
                        // If the symbol has a PLT entry, redirect to it
                        if target == 0 && !sym.name.is_empty() {
                            if let Some(g) = globals_snap.get(sym.name.as_str()) {
                                if let Some(pi) = g.plt_idx {
                                    target = so_plt_addr + 32 + pi as u64 * 16;
                                }
                            }
                        }
                        if target == 0 {
                            // Weak undefined with no PLT - NOP it
                            w32(&mut out, fp, 0xd503201f);
                        } else {
                            let offset_val = target as i64 - p as i64;
                            let mut insn = read_u32(&out, fp);
                            let imm26 = ((offset_val >> 2) as u32) & 0x3ffffff;
                            insn = (insn & 0xfc000000) | imm26;
                            w32(&mut out, fp, insn);
                        }
                    }
                    R_AARCH64_LDST8_ABS_LO12_NC => {
                        let sa_val = (s as i64).wrapping_add(a) as u64;
                        reloc::encode_ldst_imm12(&mut out, fp, (sa_val & 0xFFF) as u32, 0);
                    }
                    R_AARCH64_LDST16_ABS_LO12_NC => {
                        let sa_val = (s as i64).wrapping_add(a) as u64;
                        reloc::encode_ldst_imm12(&mut out, fp, (sa_val & 0xFFF) as u32, 1);
                    }
                    R_AARCH64_LDST32_ABS_LO12_NC => {
                        let sa_val = (s as i64).wrapping_add(a) as u64;
                        reloc::encode_ldst_imm12(&mut out, fp, (sa_val & 0xFFF) as u32, 2);
                    }
                    R_AARCH64_LDST64_ABS_LO12_NC => {
                        let sa_val = (s as i64).wrapping_add(a) as u64;
                        reloc::encode_ldst_imm12(&mut out, fp, (sa_val & 0xFFF) as u32, 3);
                    }
                    R_AARCH64_LDST128_ABS_LO12_NC => {
                        let sa_val = (s as i64).wrapping_add(a) as u64;
                        reloc::encode_ldst_imm12(&mut out, fp, (sa_val & 0xFFF) as u32, 4);
                    }
                    R_AARCH64_ADR_GOT_PAGE => {
                        if let Some(&gea) = got_sym_addrs.get(sym.name.as_str()) {
                            let page_g = gea & !0xFFF;
                            let page_p = p & !0xFFF;
                            let imm = (page_g as i64).wrapping_sub(page_p as i64) >> 12;
                            reloc::encode_adrp(&mut out, fp, imm)?;
                        } else {
                            let sa_val = (s as i64).wrapping_add(a) as u64;
                            let page_s = sa_val & !0xFFF;
                            let page_p = p & !0xFFF;
                            let imm = (page_s as i64).wrapping_sub(page_p as i64) >> 12;
                            reloc::encode_adrp(&mut out, fp, imm)?;
                        }
                    }
                    R_AARCH64_LD64_GOT_LO12_NC => {
                        if let Some(&gea) = got_sym_addrs.get(sym.name.as_str()) {
                            reloc::encode_ldst_imm12(&mut out, fp, (gea & 0xFFF) as u32, 3);
                        } else {
                            let sa_val = (s as i64).wrapping_add(a) as u64;
                            reloc::encode_ldst_imm12(&mut out, fp, (sa_val & 0xFFF) as u32, 3);
                        }
                    }
                    R_AARCH64_MOVW_UABS_G0 | R_AARCH64_MOVW_UABS_G0_NC => {
                        let sa_val = (s as i64).wrapping_add(a) as u64;
                        reloc::encode_movw(&mut out, fp, (sa_val & 0xffff) as u32);
                    }
                    R_AARCH64_MOVW_UABS_G1_NC => {
                        let sa_val = (s as i64).wrapping_add(a) as u64;
                        reloc::encode_movw(&mut out, fp, ((sa_val >> 16) & 0xffff) as u32);
                    }
                    R_AARCH64_MOVW_UABS_G2_NC => {
                        let sa_val = (s as i64).wrapping_add(a) as u64;
                        reloc::encode_movw(&mut out, fp, ((sa_val >> 32) & 0xffff) as u32);
                    }
                    R_AARCH64_MOVW_UABS_G3 => {
                        let sa_val = (s as i64).wrapping_add(a) as u64;
                        reloc::encode_movw(&mut out, fp, ((sa_val >> 48) & 0xffff) as u32);
                    }
                    t if TlsKind::of(t).is_some() => {
                        let slot = TlsKind::of(t)
                            .and_then(|kind| tls_got.slot(&reloc::got_key(obj_idx, sym), kind))
                            .ok_or_else(|| format!("no AArch64 TLS GOT slot for '{}'", sym.name))?;
                        let at = got_addr + tls_got_base + slot.offset;
                        match t {
                            R_AARCH64_TLSDESC_ADR_PAGE21
                            | R_AARCH64_TLSGD_ADR_PAGE21
                            | R_AARCH64_TLSIE_ADR_GOTTPREL_PAGE21 => {
                                let imm =
                                    ((at & !0xFFF) as i64).wrapping_sub((p & !0xFFF) as i64) >> 12;
                                reloc::encode_adrp(&mut out, fp, imm)?;
                            }
                            R_AARCH64_TLSDESC_LD64_LO12 | R_AARCH64_TLSIE_LD64_GOTTPREL_LO12_NC => {
                                reloc::encode_ldst_imm12(&mut out, fp, (at & 0xFFF) as u32, 3);
                            }
                            _ => reloc::encode_add_imm12(&mut out, fp, (at & 0xFFF) as u32),
                        }
                    }
                    // The descriptor call stays: the loader fills the slot.
                    R_AARCH64_TLSDESC_CALL => {}
                    // R_AARCH64_TLSLE_*: a TP offset is unknown in a shared
                    // object (GNU ld refuses them too).
                    544..=551 => {
                        return Err(format!(
                            "local-exec TLS relocation against '{}' cannot be used in a shared \
                             object; recompile with -fPIC",
                            sym.name
                        ));
                    }
                    R_AARCH64_NONE => {}
                    other => {
                        return Err(format!(
                            "unsupported AArch64 relocation type {} for '{}' in shared library",
                            other, sym.name
                        ));
                    }
                }
            }
        }
    }

    // Write .rela.dyn (RELATIVE + GLOB_DAT entries)
    // Sort: put RELATIVE entries first (for DT_RELACOUNT), then GLOB_DAT
    let relative_count = rela_dyn_entries
        .iter()
        .filter(|(_, info, _)| *info == R_AARCH64_RELATIVE_DYN)
        .count();
    rela_dyn_entries.sort_by_key(|(_, info, _)| {
        if *info == R_AARCH64_RELATIVE_DYN {
            0u8
        } else {
            1u8
        }
    });
    let actual_rela_count = rela_dyn_entries.len();
    let rela_dyn_size = actual_rela_count as u64 * 24;
    let mut rd = rela_dyn_offset as usize;
    for (rel_offset, rel_info, rel_addend) in &rela_dyn_entries {
        if rd + 24 <= out.len() {
            w64(&mut out, rd, *rel_offset);
            w64(&mut out, rd + 8, *rel_info);
            w64(&mut out, rd + 16, *rel_addend);
            rd += 24;
        }
    }

    // .plt stubs (AArch64 PLT stubs for shared library)
    if so_plt_size > 0 {
        let po = so_plt_offset as usize;
        // PLT header (32 bytes)
        let got2_addr = so_got_plt_addr + 16;
        let page_g = got2_addr & !0xFFF;
        let page_p = so_plt_addr & !0xFFF;
        let page_diff = (page_g as i64).wrapping_sub(page_p as i64) >> 12;
        let adr_bits = crate::backend::arm::address::adr_imm_bits(page_diff)?;
        w32(&mut out, po, 0xa9bf7bf0u32); // stp x16, x30, [sp, #-16]!
        w32(&mut out, po + 4, 0x90000010 | adr_bits); // adrp x16, GOT+16
        let lo12 = (got2_addr & 0xFFF) as u32;
        w32(&mut out, po + 8, 0xf9400211 | ((lo12 / 8) << 10)); // ldr x17, [x16, #lo12]
        w32(&mut out, po + 12, 0x91000210 | ((lo12 & 0xFFF) << 10)); // add x16, x16, #lo12
        w32(&mut out, po + 16, 0xd61f0220u32); // br x17
        w32(&mut out, po + 20, 0xd503201fu32); // nop
        w32(&mut out, po + 24, 0xd503201fu32); // nop
        w32(&mut out, po + 28, 0xd503201fu32); // nop

        // Individual PLT entries (16 bytes each)
        for (i, _) in so_plt_names.iter().enumerate() {
            let ep = po + 32 + i * 16;
            let pea = so_plt_addr + 32 + i as u64 * 16;
            let gea = so_got_plt_addr + 24 + i as u64 * 8;
            let page_g = gea & !0xFFF;
            let page_p = pea & !0xFFF;
            let page_diff = (page_g as i64).wrapping_sub(page_p as i64) >> 12;
            let adr_bits = crate::backend::arm::address::adr_imm_bits(page_diff)?;
            w32(&mut out, ep, 0x90000010 | adr_bits); // adrp x16
            let lo12 = (gea & 0xFFF) as u32;
            w32(&mut out, ep + 4, 0xf9400211 | ((lo12 / 8) << 10)); // ldr x17, [x16, #lo12]
            w32(&mut out, ep + 8, 0x91000210 | ((lo12 & 0xFFF) << 10)); // add x16, x16, #lo12
            w32(&mut out, ep + 12, 0xd61f0220u32); // br x17
        }
    }

    // GOT.PLT entries
    if so_got_plt_size > 0 {
        let gp = so_got_plt_offset as usize;
        w64(&mut out, gp, dynamic_addr_so); // GOT[0] = _DYNAMIC
        // GOT[1] and GOT[2] are filled by the dynamic linker
        // GOT[3..] are PLT GOT entries: initialized to PLT[0] (resolved eagerly via DF_BIND_NOW)
        for i in 0..so_plt_names.len() {
            w64(&mut out, gp + 24 + i * 8, so_plt_addr);
        }
    }

    // .rela.plt (R_AARCH64_JUMP_SLOT)
    const R_AARCH64_JUMP_SLOT: u64 = 1026;
    if so_rela_plt_size > 0 {
        let mut rp = so_rela_plt_offset as usize;
        for (i, name) in so_plt_names.iter().enumerate() {
            let gea = so_got_plt_addr + 24 + i as u64 * 8;
            // Find the dynsym index for this symbol.
            let si = dyn_sym_indices.get(name.as_str()).copied().unwrap_or(0);
            w64(&mut out, rp, gea);
            w64(&mut out, rp + 8, (si << 32) | R_AARCH64_JUMP_SLOT);
            w64(&mut out, rp + 16, 0);
            rp += 24;
        }
    }

    // .dynamic
    let mut dd = dynamic_offset as usize;
    for lib in needed_sonames {
        let so = dynstr.get_offset(lib);
        w64(&mut out, dd, DT_NEEDED as u64);
        w64(&mut out, dd + 8, so as u64);
        dd += 16;
    }
    if let Some(ref sn) = soname {
        let so = dynstr.get_offset(sn);
        w64(&mut out, dd, DT_SONAME as u64);
        w64(&mut out, dd + 8, so as u64);
        dd += 16;
    }
    if let Some((tag, path)) = rpath {
        w64(&mut out, dd, *tag as u64);
        w64(&mut out, dd + 8, dynstr.get_offset(path) as u64);
        dd += 16;
    }
    // Right after NEEDED/SONAME/RUNPATH, as GNU ld places them.
    for (tag, a) in init_fini_entries(globals, init_fini) {
        w64(&mut out, dd, tag as u64);
        w64(&mut out, dd + 8, a);
        dd += 16;
    }
    for &(tag, val) in &[
        (DT_STRTAB, dynstr_addr),
        (DT_SYMTAB, dynsym_addr),
        (DT_STRSZ, dynstr_size),
        (DT_SYMENT, 24),
        (DT_RELA, rela_dyn_addr),
        (DT_RELASZ, rela_dyn_size),
        (DT_RELAENT, 24),
        (DT_RELACOUNT, relative_count as u64),
        (DT_GNU_HASH, gnu_hash_addr),
    ] {
        w64(&mut out, dd, tag as u64);
        w64(&mut out, dd + 8, val);
        dd += 16;
    }
    if !so_plt_names.is_empty() {
        for &(tag, val) in &[
            (DT_PLTGOT, so_got_plt_addr),
            (DT_PLTRELSZ, so_rela_plt_size),
            (DT_PLTREL, 7u64),
            (DT_JMPREL, so_rela_plt_addr),
        ] {
            w64(&mut out, dd, tag as u64);
            w64(&mut out, dd + 8, val);
            dd += 16;
        }
    }
    if has_init_array {
        w64(&mut out, dd, DT_INIT_ARRAY as u64);
        w64(&mut out, dd + 8, init_array_addr_so);
        dd += 16;
        w64(&mut out, dd, DT_INIT_ARRAYSZ as u64);
        w64(&mut out, dd + 8, init_array_size_so);
        dd += 16;
    }
    if has_fini_array {
        w64(&mut out, dd, DT_FINI_ARRAY as u64);
        w64(&mut out, dd + 8, fini_array_addr_so);
        dd += 16;
        w64(&mut out, dd, DT_FINI_ARRAYSZ as u64);
        w64(&mut out, dd + 8, fini_array_size_so);
        dd += 16;
    }
    // Force eager binding so GOT.PLT entries are resolved before execution
    w64(&mut out, dd, DT_FLAGS as u64);
    w64(&mut out, dd + 8, DF_BIND_NOW as u64);
    dd += 16;
    w64(&mut out, dd, DT_FLAGS_1 as u64);
    w64(&mut out, dd + 8, DF_1_NOW as u64);
    dd += 16;
    w64(&mut out, dd, DT_NULL as u64);
    w64(&mut out, dd + 8, 0);

    // .eh_frame_hdr from the relocated .eh_frame
    if let Some(h) = &eh_frame_hdr {
        h.write(&mut out)?;
    }
    debug::apply_debug_relocations(
        objects,
        &globals_snap,
        section_map,
        output_sections,
        &mut out,
    )?;

    let extra = shdr::dynamic_headers(&shdr::DynamicSections {
        interp: (0, 0, 0),
        gnu_hash: (gnu_hash_addr, gnu_hash_offset, gnu_hash_size),
        dynsym: (dynsym_addr, dynsym_offset, dynsym_size),
        dynstr: (dynstr_addr, dynstr_offset, dynstr_size),
        rela_dyn: (rela_dyn_addr, rela_dyn_offset, rela_dyn_size),
        rela_plt: (so_rela_plt_addr, so_rela_plt_offset, so_rela_plt_size),
        plt: (so_plt_addr, so_plt_offset, so_plt_size),
        dynamic: (dynamic_addr_so, dynamic_offset, dynamic_size),
        got: (got_addr, got_offset, got_size),
        got_plt: (so_got_plt_addr, so_got_plt_offset, so_got_plt_size),
        eh_frame_hdr: eh_frame_hdr
            .as_ref()
            .map_or((0, 0, 0), |h| (h.vaddr, h.offset, h.size)),
        // bfd's AArch64 `.plt` has no entry size (measured, bfd 2.44).
        ..Default::default()
    });
    let headers = debug::section_headers(output_sections, extra);
    for &(entry, addr, tls) in &dynsym_sections {
        // Index straight from the lookup, not name-then-search: the name form
        // cloned a `String` and scanned the header list for every exported
        // symbol just to recover the index the lookup had already found.
        let shndx = shdr::section_header_of(&headers, addr, tls).unwrap_or(SHN_ABS);
        w16(&mut out, entry + 6, shndx);
    }
    let syms = (!strip_all).then(|| {
        debug::symtab(
            objects,
            &globals_snap,
            section_map,
            output_sections,
            &headers,
            discard_all,
            discard_temporary,
        )
    });
    shdr::append_section_headers(&mut out, &headers, syms.as_deref())?;

    std::fs::write(output_path, &out)
        .map_err(|e| format!("failed to write '{}': {}", output_path, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(output_path, std::fs::Permissions::from_mode(0o755));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::push_dyn_sym_name;
    use crate::common::fx_hash::FxHashSet;

    #[test]
    fn dynsym_name_membership_keeps_first_seen_order() {
        let mut names = Vec::new();
        let mut seen = FxHashSet::default();
        for name in ["first", "second", "first", "third", "second"] {
            push_dyn_sym_name(&mut names, &mut seen, name.to_owned());
        }
        assert_eq!(names, ["first", "second", "third"]);
    }
}
