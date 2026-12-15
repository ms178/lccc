//! Dynamic executable emission for the AArch64 linker.
//!
//! Emits a dynamically-linked ELF64 executable with PLT/GOT, `.dynamic` section,
//! `.dynsym`/`.dynstr` tables, `.rela.dyn`/`.rela.plt`, and copy relocations.
//! This is the code path used when shared library symbols are present.

use crate::common::fx_hash::{FxHashMap, FxHashSet};

use super::elf::*;
use super::tls_got::R_AARCH64_TLS_TPREL64;
use super::types::{BASE_ADDR, EhFrameHdr, GlobalSymbol, PAGE_SIZE, init_fini_entries};
use super::{debug, reloc};
use crate::backend::linker_common;
use crate::backend::linker_common::shdr;
use linker_common::{DynStrTab, OutputSection};

// ── Dynamic executable emission ─────────────────────────────────────────

/// Emit a dynamically-linked AArch64 ELF executable with PLT/GOT/.dynamic support.
pub(super) fn emit_dynamic_executable(
    objects: &[ElfObject],
    globals: &mut FxHashMap<String, GlobalSymbol>,
    output_sections: &mut [OutputSection],
    section_map: &FxHashMap<(usize, usize), (usize, u64)>,
    plt_names: &[String],
    got_entries: &[(String, bool)],
    needed_sonames: &[String],
    output_path: &str,
    export_dynamic: bool,
    rpath: Option<&(i64, String)>,
    pending_defsyms: &[(String, String, usize)],
    strip_all: bool,
    discard_all: bool,
    discard_temporary: bool,
    interp: Option<&[u8]>,
    is_pie: bool,
) -> Result<(), String> {
    let base_addr = if is_pie { 0 } else { BASE_ADDR };
    let mut dynstr = DynStrTab::new();
    for lib in needed_sonames {
        dynstr.add(lib);
    }
    if let Some((_, path)) = rpath {
        dynstr.add(path);
    }

    // Build dynamic symbol name list
    let mut dyn_sym_names: Vec<String> = Vec::new();
    for name in plt_names {
        if !dyn_sym_names.contains(name) {
            dyn_sym_names.push(name.clone());
        }
    }
    for (name, is_plt) in got_entries {
        if !name.is_empty() && !*is_plt && !dyn_sym_names.contains(name) {
            if let Some(gsym) = globals.get(name) {
                if gsym.is_dynamic && !gsym.copy_reloc {
                    dyn_sym_names.push(name.clone());
                }
            }
        }
    }
    let gnu_hash_symoffset = 1 + dyn_sym_names.len();

    // Collect copy relocation symbols
    let copy_reloc_syms: Vec<(String, u64)> = globals
        .iter()
        .filter(|(_, g)| g.copy_reloc)
        .map(|(n, g)| (n.clone(), g.size))
        .collect();
    for (name, _) in &copy_reloc_syms {
        if !dyn_sym_names.contains(name) {
            dyn_sym_names.push(name.clone());
        }
    }

    if export_dynamic {
        let mut exported: Vec<String> = globals
            .iter()
            .filter(|(_, g)| {
                g.section_idx != SHN_UNDEF && !g.is_dynamic && !g.copy_reloc && (g.info >> 4) != 0
            })
            .map(|(n, _)| n.clone())
            .collect();
        exported.sort();
        for name in exported {
            if !dyn_sym_names.contains(&name) {
                dyn_sym_names.push(name);
            }
        }
    }

    for name in &dyn_sym_names {
        dynstr.add(name);
    }

    let dynsym_count = 1 + dyn_sym_names.len();
    let dynsym_size = dynsym_count as u64 * 24;
    let dynstr_size = dynstr.as_bytes().len() as u64;
    let rela_plt_size = plt_names.len() as u64 * 24;
    let rela_dyn_glob_count = got_entries
        .iter()
        .filter(|(n, p)| {
            !n.is_empty()
                && !*p
                && globals
                    .get(n)
                    .map(|g| g.is_dynamic && !g.copy_reloc)
                    .unwrap_or(false)
        })
        .count();
    // A PIE may also need RELATIVE entries for absolute 64-bit pointers in
    // input sections and local addresses prefilled into .got. Reserve their
    // maximum before layout; the relocation walk later writes the actual
    // entries first and leaves any unused tail zeroed (R_AARCH64_NONE).
    let pie_rela_count_bound = if is_pie {
        objects
            .iter()
            .map(|obj| {
                obj.relocations
                    .iter()
                    .enumerate()
                    .filter(|(sec_idx, _)| {
                        obj.sections
                            .get(*sec_idx)
                            .is_some_and(|section| section.flags & SHF_ALLOC != 0)
                    })
                    .map(|(_, relas)| {
                        relas
                            .iter()
                            .filter(|rela| rela.rela_type == R_AARCH64_ABS64)
                            .count()
                    })
                    .sum::<usize>()
            })
            .sum::<usize>()
            + got_entries
                .iter()
                .filter(|(name, is_plt)| !name.is_empty() && !*is_plt)
                .count()
    } else {
        0
    };
    let rela_dyn_count = rela_dyn_glob_count + copy_reloc_syms.len() + pie_rela_count_bound;
    let rela_dyn_size = rela_dyn_count as u64 * 24;

    // Read-only data that receives an absolute-address relocation must remain
    // writable until ld.so applies its RELATIVE fixup. Place those sections
    // at the head of the RW segment, inside the existing RELRO window, rather
    // than leaving them in a PF_R-only LOAD.
    let mut pie_relro_sections: FxHashSet<usize> = FxHashSet::default();
    if is_pie {
        for (obj_idx, obj) in objects.iter().enumerate() {
            for (sec_idx, relas) in obj.relocations.iter().enumerate() {
                if !relas.iter().any(|rela| rela.rela_type == R_AARCH64_ABS64) {
                    continue;
                }
                let Some(&(out_idx, _)) = section_map.get(&(obj_idx, sec_idx)) else {
                    continue;
                };
                let section = &output_sections[out_idx];
                if section.flags & SHF_ALLOC != 0
                    && section.flags & (SHF_WRITE | SHF_EXECINSTR | SHF_TLS) == 0
                    && section.sh_type != SHT_NOBITS
                {
                    pie_relro_sections.insert(out_idx);
                }
            }
        }
    }

    // Build .gnu.hash — shared oracle-measured sizing (linker_common/hash.rs):
    // bloom words = next_pow2(n/4), shift = log2(bloom_bits), buckets = n/4.
    // The single 64-bit word at shift 6 used before saturated beyond ~30
    // exports (measured FPR ~1.0 at 20k symbols).
    let num_hashed = dyn_sym_names.len() - (gnu_hash_symoffset - 1);
    let gnu_hp = linker_common::gnu_hash_params(num_hashed, 64);
    let gnu_hash_nbuckets = gnu_hp.nbuckets;
    let gnu_hash_bloom_size: u32 = gnu_hp.bloom_size;
    let gnu_hash_bloom_shift: u32 = gnu_hp.bloom_shift;

    // One hash pass feeds bloom, bucket sort and chains (index permutation
    // tracks the reorder, so a pre/post-sort mismatch is impossible).
    let mut hashed_sym_hashes: Vec<u32> = dyn_sym_names[gnu_hash_symoffset - 1..]
        .iter()
        .map(|name| linker_common::gnu_hash(name.as_bytes()))
        .collect();
    let bloom_words = linker_common::build_gnu_bloom(&hashed_sym_hashes, &gnu_hp, 64);

    // Counting sort (shared with the other backends): one histogram, one
    // prefix sum, one scatter -- no O(n log n) divisions by `nbuckets`.
    linker_common::sort_gnu_hash_buckets(
        &mut dyn_sym_names[gnu_hash_symoffset - 1..],
        &mut hashed_sym_hashes,
        gnu_hash_nbuckets,
    );

    let mut gnu_hash_buckets = vec![0u32; gnu_hash_nbuckets as usize];
    let mut gnu_hash_chains = vec![0u32; num_hashed];
    for (i, &h) in hashed_sym_hashes.iter().enumerate() {
        let bucket = (h % gnu_hash_nbuckets) as usize;
        if gnu_hash_buckets[bucket] == 0 {
            gnu_hash_buckets[bucket] = (gnu_hash_symoffset + i) as u32;
        }
        gnu_hash_chains[i] = h & !1;
    }
    // Chain-end marking in one linear pass: entry i ends its chain when the
    // next entry hashes elsewhere (replaces a quadratic per-bucket rescan).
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
    // PLT: 32 bytes header + 16 bytes per entry
    let plt_size = if plt_names.is_empty() {
        0u64
    } else {
        32 + 16 * plt_names.len() as u64
    };
    let got_plt_count = 3 + plt_names.len();
    let got_plt_size = got_plt_count as u64 * 8;
    let got_globdat_count = got_entries
        .iter()
        .filter(|(n, p)| !n.is_empty() && !*p)
        .count();
    let got_size = got_globdat_count as u64 * 8;

    let has_init_array = output_sections
        .iter()
        .any(|s| s.name == ".init_array" && s.mem_size > 0);
    let has_fini_array = output_sections
        .iter()
        .any(|s| s.name == ".fini_array" && s.mem_size > 0);
    // fixed entries + DT_FLAGS + DT_FLAGS_1 + NULL, [DT_RUNPATH]
    let mut dyn_count = needed_sonames.len() as u64
        + 16
        + u64::from(rpath.is_some())
        + u64::from(is_pie); // DT_RELACOUNT
    if has_init_array {
        dyn_count += 2;
    }
    if has_fini_array {
        dyn_count += 2;
    }
    // DT_INIT / DT_FINI: whether the tags exist is known before layout
    // (symbol definedness); their values are read after it, at emission.
    let init_fini = linker_common::image_init_fini(globals);
    dyn_count += u64::from(init_fini.0) + u64::from(init_fini.1);
    let dynamic_size = dyn_count * 16;

    let has_tls_sections = output_sections
        .iter()
        .any(|s| s.flags & SHF_TLS != 0 && s.flags & SHF_ALLOC != 0);
    // phdrs: PHDR, [INTERP], LOAD(ro), LOAD(text), LOAD(rodata), LOAD(rw), DYNAMIC, GNU_STACK,
    // GNU_RELRO, [GNU_EH_FRAME], [TLS]
    let has_interpreter = interp.is_some();
    let phdr_count: u64 = 8
        + u64::from(has_interpreter)
        + u64::from(EhFrameHdr::wanted(output_sections))
        + u64::from(has_tls_sections);
    let phdr_total_size = phdr_count * 56;

    // === Layout ===
    let mut offset = 64 + phdr_total_size;
    let interp_offset = offset;
    let interp_addr = base_addr + offset;
    if let Some(interp) = interp {
        offset += interp.len() as u64;
    }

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
    offset = (offset + 7) & !7;
    let rela_dyn_offset = offset;
    let rela_dyn_addr = base_addr + offset;
    offset += rela_dyn_size;
    offset = (offset + 7) & !7;
    let rela_plt_offset = offset;
    let rela_plt_addr = base_addr + offset;
    offset += rela_plt_size;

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
    // PLT in text segment
    let (plt_addr, plt_offset) = if plt_size > 0 {
        offset = (offset + 15) & !15;
        let a = base_addr + offset;
        let o = offset;
        offset += plt_size;
        (a, o)
    } else {
        (0u64, 0u64)
    };
    let text_total_size = offset - text_page_offset;

    // Rodata segment (separate LOAD R)
    offset = (offset + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
    let rodata_page_offset = offset;
    let rodata_page_addr = base_addr + offset;
    for (sec_idx, sec) in output_sections.iter_mut().enumerate() {
        if sec.flags & SHF_ALLOC != 0
            && sec.flags & SHF_EXECINSTR == 0
            && sec.flags & SHF_WRITE == 0
            && sec.sh_type != SHT_NOBITS
            && sec.flags & SHF_TLS == 0
            && !pie_relro_sections.contains(&sec_idx)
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

    let mut init_array_addr = 0u64;
    let mut init_array_size = 0u64;
    let mut fini_array_addr = 0u64;
    let mut fini_array_size = 0u64;

    for (sec_idx, sec) in output_sections.iter_mut().enumerate() {
        if pie_relro_sections.contains(&sec_idx) {
            let a = sec.alignment.max(1);
            offset = (offset + a - 1) & !(a - 1);
            sec.addr = base_addr + offset;
            sec.file_offset = offset;
            offset += sec.mem_size;
        }
    }

    for sec in output_sections.iter_mut() {
        if sec.name == ".init_array" {
            let a = sec.alignment.max(8);
            offset = (offset + a - 1) & !(a - 1);
            sec.addr = base_addr + offset;
            sec.file_offset = offset;
            init_array_addr = sec.addr;
            init_array_size = sec.mem_size;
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
            fini_array_addr = sec.addr;
            fini_array_size = sec.mem_size;
            offset += sec.mem_size;
            break;
        }
    }

    // Data.rel.ro first — read-only after relocation, so it belongs inside
    // the RELRO window (bfd's order), not after .got.plt.
    for sec in output_sections.iter_mut() {
        if sec.name == ".data.rel.ro" {
            let a = sec.alignment.max(1);
            offset = (offset + a - 1) & !(a - 1);
            sec.addr = base_addr + offset;
            sec.file_offset = offset;
            offset += sec.mem_size;
        }
    }

    offset = (offset + 7) & !7;
    let dynamic_offset = offset;
    let dynamic_addr = base_addr + offset;
    offset += dynamic_size;
    offset = (offset + 7) & !7;
    let got_offset = offset;
    let got_addr = base_addr + offset;
    offset += got_size;

    // GOT.PLT — RELRO-covered: DT_FLAGS=DF_BIND_NOW / DT_FLAGS_1=DF_1_NOW
    // are emitted unconditionally below, so the slots are link-time final.
    // (bfd's `-z now` rule; lazy-binding toolchains leave .got.plt outside.)
    offset = (offset + 7) & !7;
    let got_plt_offset = offset;
    let got_plt_addr = base_addr + offset;
    offset += got_plt_size;

    // RELRO window [arrays, .data.rel.ro, .dynamic, .got, .got.plt] closes at
    // the page edge — ld.so rounds [vaddr, vaddr+memsz) down to pages before
    // mprotect, so a boundary not reaching the next page protects nothing.
    // bfd/lld right-size the region identically.
    let relro_boundary_offset = (offset + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
    offset = relro_boundary_offset;

    // Remaining data sections
    for sec in output_sections.iter_mut() {
        if sec.flags & SHF_ALLOC != 0
            && sec.flags & SHF_WRITE != 0
            && sec.sh_type != SHT_NOBITS
            && sec.flags & SHF_TLS == 0
            && sec.name != ".init_array"
            && sec.name != ".fini_array"
            && sec.name != ".data.rel.ro"
        {
            let a = sec.alignment.max(1);
            offset = (offset + a - 1) & !(a - 1);
            sec.addr = base_addr + offset;
            sec.file_offset = offset;
            offset += sec.mem_size;
        }
    }

    // TLS sections
    let mut tls_addr = 0u64;
    let mut tls_file_offset = 0u64;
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
                tls_file_offset = offset;
                tls_align = a;
            }
            tls_file_size += sec.mem_size;
            tls_mem_size += sec.mem_size;
            offset += sec.mem_size;
        }
    }
    if tls_addr == 0 && has_tls_sections {
        tls_addr = base_addr + offset;
        tls_file_offset = offset;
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

    // BSS space for copy relocations
    let mut copy_reloc_addr_map: FxHashMap<(String, u64), u64> = FxHashMap::default();
    for (name, size) in &copy_reloc_syms {
        let gsym = globals.get(name).cloned();
        let key = gsym.as_ref().and_then(|g| {
            g.from_lib
                .as_ref()
                .map(|lib| (lib.clone(), g.lib_sym_value))
        });
        let addr = if let Some(ref k) = key {
            if let Some(&existing_addr) = copy_reloc_addr_map.get(k) {
                existing_addr
            } else {
                let aligned = (bss_addr + bss_size + 7) & !7;
                bss_size = aligned - bss_addr + size;
                copy_reloc_addr_map.insert(k.clone(), aligned);
                aligned
            }
        } else {
            let aligned = (bss_addr + bss_size + 7) & !7;
            bss_size = aligned - bss_addr + size;
            aligned
        };
        if let Some(gsym) = globals.get_mut(name) {
            gsym.value = addr;
            gsym.defined_in = Some(usize::MAX);
        }
    }

    let rw_filesz = offset - rw_page_offset;
    let rw_memsz = if bss_size > 0 {
        (bss_addr + bss_size) - rw_page_addr
    } else {
        rw_filesz
    };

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

    // Update global symbol addresses
    for (_, gsym) in globals.iter_mut() {
        if let Some(obj_idx) = gsym.defined_in {
            if obj_idx == usize::MAX {
                continue;
            } // linker-defined or copy-reloc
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

    // Define linker-provided symbols
    let text_seg_end = text_page_addr + text_total_size;
    let linker_addrs = LinkerSymbolAddresses {
        base_addr,
        got_addr: got_plt_addr,
        dynamic_addr,
        bss_addr,
        bss_size,
        text_end: text_seg_end,
        data_start: rw_page_addr,
        init_array_start: init_array_addr,
        init_array_size,
        fini_array_start: fini_array_addr,
        fini_array_size,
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
    // --defsym: expressions deferred until now (after layout + standard
    // symbols). See x86-64 emitter for the rationale.
    super::link::evaluate_pending_defsyms(globals, pending_defsyms)?;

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

    let entry_addr = globals
        .get("_start")
        .map(|s| s.value)
        .unwrap_or(text_page_addr);

    // === Build output buffer ===
    // Debug sections follow the load image in the file, unmapped.
    let offset = linker_common::place_debug_sections(output_sections, offset);
    let file_size = offset as usize;
    let mut out = vec![0u8; file_size];

    // ELF header
    out[0..4].copy_from_slice(&ELF_MAGIC);
    out[4] = ELFCLASS64;
    out[5] = ELFDATA2LSB;
    out[6] = 1;
    out[7] = 0; // ELFOSABI_NONE for dynamic executables
    w16(&mut out, 16, if is_pie { ET_DYN } else { ET_EXEC });
    w16(&mut out, 18, EM_AARCH64);
    w32(&mut out, 20, 1);
    w64(&mut out, 24, entry_addr);
    w64(&mut out, 32, 64);
    w64(&mut out, 40, 0);
    w32(&mut out, 48, 0);
    w16(&mut out, 52, 64);
    w16(&mut out, 54, 56);
    w16(&mut out, 56, phdr_count as u16);
    w16(&mut out, 58, 64);
    w16(&mut out, 60, 0);
    w16(&mut out, 62, 0);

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
    if let Some(interp) = interp {
        wphdr(
            &mut out,
            ph,
            PT_INTERP,
            PF_R,
            interp_offset,
            interp_addr,
            interp.len() as u64,
            interp.len() as u64,
            1,
        );
        ph += 56;
    }
    let ro_seg_end = rela_plt_offset + rela_plt_size;
    wphdr(
        &mut out, ph, PT_LOAD, PF_R, 0, base_addr, ro_seg_end, ro_seg_end, PAGE_SIZE,
    );
    ph += 56;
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
    if rodata_total_size > 0 {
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
    } else {
        // Empty placeholder segment to keep phdr count consistent
        wphdr(
            &mut out,
            ph,
            PT_LOAD,
            PF_R,
            rodata_page_offset,
            rodata_page_addr,
            0,
            0,
            PAGE_SIZE,
        );
        ph += 56;
    }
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
        dynamic_addr,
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
    // SHF_EXECINSTR); without PF_X an address-taken nested function
    // segfaults on its first indirect call. (Mirrors i686/linker/emit.rs.)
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
            tls_file_offset,
            tls_addr,
            tls_file_size,
            tls_mem_size,
            tls_align,
        );
    }

    // .interp is independently optional; --no-dynamic-linker still retains
    // the dynamic tables and their program header.
    if let Some(interp) = interp {
        write_bytes(&mut out, interp_offset as usize, interp);
    }

    // .gnu.hash
    let gh = gnu_hash_offset as usize;
    w32(&mut out, gh, gnu_hash_nbuckets);
    w32(&mut out, gh + 4, gnu_hash_symoffset as u32);
    w32(&mut out, gh + 8, gnu_hash_bloom_size);
    w32(&mut out, gh + 12, gnu_hash_bloom_shift);
    let bloom_off = gh + 16;
    for (i, &w) in bloom_words.iter().enumerate() {
        w64(&mut out, bloom_off + i * 8, w);
    }
    let buckets_off = bloom_off + (gnu_hash_bloom_size as usize * 8);
    for (i, &b) in gnu_hash_buckets.iter().enumerate() {
        w32(&mut out, buckets_off + i * 4, b);
    }
    let chains_off = buckets_off + (gnu_hash_nbuckets as usize * 4);
    for (i, &c) in gnu_hash_chains.iter().enumerate() {
        w32(&mut out, chains_off + i * 4, c);
    }

    // .dynsym
    let mut ds = dynsym_offset as usize + 24;
    // Defined entries whose `st_shndx` names a section header, resolved
    // once the header table exists: (entry, address, TLS).
    let mut dynsym_sections: Vec<(usize, u64, bool)> = Vec::new();
    for name in &dyn_sym_names {
        let no = dynstr.get_offset(name) as u32;
        w32(&mut out, ds, no);
        if let Some(gsym) = globals.get(name) {
            if gsym.copy_reloc {
                if ds + 5 < out.len() {
                    // Preserve the library's type: GNU ld publishes a
                    // copy of an untyped (STT_NOTYPE) export as NOTYPE.
                    out[ds + 4] = (STB_GLOBAL << 4) | (gsym.info & 0xf);
                    out[ds + 5] = 0;
                }
                dynsym_sections.push((ds, gsym.value, false));
                w64(&mut out, ds + 8, gsym.value);
                w64(&mut out, ds + 16, gsym.size);
            } else if !gsym.is_dynamic && gsym.section_idx != SHN_UNDEF && gsym.value != 0 {
                let stt = gsym.info & 0xf;
                let stb = gsym.info >> 4;
                if ds + 5 < out.len() {
                    out[ds + 4] = (stb << 4) | stt;
                    out[ds + 5] = 0;
                }
                // A TLS symbol's value is its TLS template offset (gABI).
                let tls = stt == STT_TLS;
                dynsym_sections.push((ds, gsym.value, tls));
                let value = if tls {
                    gsym.value.wrapping_sub(tls_addr)
                } else {
                    gsym.value
                };
                w64(&mut out, ds + 8, value);
                w64(&mut out, ds + 16, gsym.size);
            } else {
                // Preserve original binding (STB_WEAK vs STB_GLOBAL) and type
                let bind = gsym.info >> 4;
                let stype = gsym.info & 0xf;
                let st_info = (bind << 4) | if stype != 0 { stype } else { STT_FUNC };
                if ds + 5 < out.len() {
                    out[ds + 4] = st_info;
                    out[ds + 5] = 0;
                }
                w16(&mut out, ds + 6, 0);
                w64(&mut out, ds + 8, 0);
                w64(&mut out, ds + 16, 0);
            }
        } else {
            if ds + 5 < out.len() {
                out[ds + 4] = (STB_GLOBAL << 4) | STT_FUNC;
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

    // .rela.dyn (GLOB_DAT + COPY; an imported TLS variable's GOT slot holds
    // its TP offset, R_AARCH64_TLS_TPREL64)
    // AArch64: R_AARCH64_GLOB_DAT = 1025, R_AARCH64_COPY = 1024 (the TLS
    // types come from `tls_got`, the one place they are defined)
    const R_AARCH64_GLOB_DAT: u64 = 1025;
    const R_AARCH64_COPY: u64 = 1024;
    const R_AARCH64_RELATIVE: u64 = 1027;
    let mut pie_relative_entries: Vec<(u64, u64)> = Vec::with_capacity(pie_rela_count_bound);
    let mut rd = rela_dyn_offset as usize;
    let mut gd_a = got_addr;
    for (name, is_plt) in got_entries {
        if name.is_empty() || *is_plt {
            continue;
        }
        let import = globals.get(name).filter(|g| g.is_dynamic && !g.copy_reloc);
        if let Some(g) = import {
            let r_type = if g.info & 0xf == STT_TLS {
                R_AARCH64_TLS_TPREL64
            } else {
                R_AARCH64_GLOB_DAT
            };
            let si = dyn_sym_names
                .iter()
                .position(|n| n == name)
                .map(|i| i + 1)
                .unwrap_or(0) as u64;
            w64(&mut out, rd, gd_a);
            w64(&mut out, rd + 8, (si << 32) | r_type);
            w64(&mut out, rd + 16, 0);
            rd += 24;
        } else if is_pie
            && globals.get(name).is_some_and(|g| {
                g.defined_in.is_some()
                    && (g.section_idx != SHN_ABS || g.defined_in == Some(usize::MAX))
                    && (g.info & 0xf) != STT_TLS
            })
        {
            let value = globals.get(name).map_or(0, |g| g.value);
            pie_relative_entries.push((gd_a, value));
        }
        gd_a += 8;
    }
    for (name, _) in &copy_reloc_syms {
        if let Some(gsym) = globals.get(name) {
            let si = dyn_sym_names
                .iter()
                .position(|n| n == name)
                .map(|i| i + 1)
                .unwrap_or(0) as u64;
            let copy_addr = gsym.value;
            w64(&mut out, rd, copy_addr);
            w64(&mut out, rd + 8, (si << 32) | R_AARCH64_COPY);
            w64(&mut out, rd + 16, 0);
            rd += 24;
        }
    }
    let rela_dyn_nonrelative_end = rd;

    // .rela.plt (R_AARCH64_JUMP_SLOT = 1026)
    const R_AARCH64_JUMP_SLOT: u64 = 1026;
    let mut rp = rela_plt_offset as usize;
    let gpb = got_plt_addr + 24;
    for (i, name) in plt_names.iter().enumerate() {
        let gea = gpb + i as u64 * 8;
        let si = dyn_sym_names
            .iter()
            .position(|n| n == name)
            .map(|j| j + 1)
            .unwrap_or(0) as u64;
        w64(&mut out, rp, gea);
        w64(&mut out, rp + 8, (si << 32) | R_AARCH64_JUMP_SLOT);
        w64(&mut out, rp + 16, 0);
        rp += 24;
    }

    // Section data
    for sec in output_sections.iter() {
        if sec.sh_type == SHT_NOBITS || sec.data.is_empty() {
            continue;
        }
        write_bytes(&mut out, sec.file_offset as usize, &sec.data);
    }

    // .plt (AArch64 PLT stubs)
    if plt_size > 0 {
        let po = plt_offset as usize;
        // PLT header (32 bytes):
        // stp x16, x30, [sp, #-16]!   ; save registers
        // adrp x16, GOT+16            ; load page of GOT[2]
        // ldr x17, [x16, #lo12(GOT+16)] ; load GOT[2] (resolver)
        // add x16, x16, #lo12(GOT+16)   ; compute address
        // br x17                        ; jump to resolver
        // nop; nop; nop                  ; padding to 32 bytes

        let got2_addr = got_plt_addr + 16;
        let page_g = got2_addr & !0xFFF;
        let page_p = plt_addr & !0xFFF;
        let page_diff = (page_g as i64).wrapping_sub(page_p as i64) >> 12;
        let adr_bits = crate::backend::arm::address::adr_imm_bits(page_diff)?;

        // STP x16, x30, [sp, #-16]!
        w32(&mut out, po, 0xa9bf7bf0);
        // ADRP x16, page_of(GOT+16)
        w32(&mut out, po + 4, 0x90000010 | adr_bits);
        // LDR x17, [x16, #lo12(GOT+16)]
        let lo12 = (got2_addr & 0xFFF) as u32;
        w32(&mut out, po + 8, 0xf9400211 | ((lo12 / 8) << 10));
        // ADD x16, x16, #lo12(GOT+16)
        w32(&mut out, po + 12, 0x91000210 | ((lo12 & 0xFFF) << 10));
        // BR x17
        w32(&mut out, po + 16, 0xd61f0220);
        // NOP padding
        w32(&mut out, po + 20, 0xd503201f);
        w32(&mut out, po + 24, 0xd503201f);
        w32(&mut out, po + 28, 0xd503201f);

        // Individual PLT entries (16 bytes each):
        // adrp x16, GOT_entry_page
        // ldr x17, [x16, #lo12(GOT_entry)]
        // add x16, x16, #lo12(GOT_entry)
        // br x17
        for (i, _) in plt_names.iter().enumerate() {
            let ep = po + 32 + i * 16;
            let pea = plt_addr + 32 + i as u64 * 16;
            let gea = got_plt_addr + 24 + i as u64 * 8;

            let page_g = gea & !0xFFF;
            let page_p = pea & !0xFFF;
            let page_diff = (page_g as i64).wrapping_sub(page_p as i64) >> 12;
            let adr_bits = crate::backend::arm::address::adr_imm_bits(page_diff)?;

            // ADRP x16, page_of(GOT entry)
            w32(&mut out, ep, 0x90000010 | adr_bits);
            // LDR x17, [x16, #lo12(GOT entry)]
            let lo12 = (gea & 0xFFF) as u32;
            w32(&mut out, ep + 4, 0xf9400211 | ((lo12 / 8) << 10));
            // ADD x16, x16, #lo12(GOT entry)
            w32(&mut out, ep + 8, 0x91000210 | ((lo12 & 0xFFF) << 10));
            // BR x17
            w32(&mut out, ep + 12, 0xd61f0220);
        }
    }

    // .dynamic
    let mut relacount_value_offset = None;
    let mut dd = dynamic_offset as usize;
    for lib in needed_sonames {
        let so = dynstr.get_offset(lib);
        w64(&mut out, dd, DT_NEEDED as u64);
        w64(&mut out, dd + 8, so as u64);
        dd += 16;
    }
    if let Some((tag, path)) = rpath {
        w64(&mut out, dd, *tag as u64);
        w64(&mut out, dd + 8, dynstr.get_offset(path) as u64);
        dd += 16;
    }
    // Right after NEEDED/RUNPATH, as GNU ld places them.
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
        (DT_DEBUG, 0),
        (DT_PLTGOT, got_plt_addr),
        (DT_PLTRELSZ, rela_plt_size),
        (DT_PLTREL, 7u64),
        (DT_JMPREL, rela_plt_addr),
        (DT_RELA, rela_dyn_addr),
        (DT_RELASZ, rela_dyn_size),
        (DT_RELAENT, 24),
        (DT_GNU_HASH, gnu_hash_addr),
        (DT_FLAGS, DF_BIND_NOW as u64),
        (
            DT_FLAGS_1,
            (DF_1_NOW | if is_pie { DF_1_PIE } else { 0 }) as u64,
        ),
    ] {
        w64(&mut out, dd, tag as u64);
        w64(&mut out, dd + 8, val);
        dd += 16;
    }
    if is_pie {
        w64(&mut out, dd, DT_RELACOUNT as u64);
        w64(&mut out, dd + 8, 0);
        relacount_value_offset = Some(dd + 8);
        dd += 16;
    }
    if has_init_array {
        w64(&mut out, dd, DT_INIT_ARRAY as u64);
        w64(&mut out, dd + 8, init_array_addr);
        dd += 16;
        w64(&mut out, dd, DT_INIT_ARRAYSZ as u64);
        w64(&mut out, dd + 8, init_array_size);
        dd += 16;
    }
    if has_fini_array {
        w64(&mut out, dd, DT_FINI_ARRAY as u64);
        w64(&mut out, dd + 8, fini_array_addr);
        dd += 16;
        w64(&mut out, dd, DT_FINI_ARRAYSZ as u64);
        w64(&mut out, dd + 8, fini_array_size);
        dd += 16;
    }
    w64(&mut out, dd, DT_NULL as u64);
    w64(&mut out, dd + 8, 0);

    // .got (GLOB_DAT entries)
    let mut go = got_offset as usize;
    for (name, is_plt) in got_entries {
        if name.is_empty() || *is_plt {
            continue;
        }
        if let Some(gsym) = globals.get(name) {
            if gsym.defined_in.is_some() && !gsym.is_dynamic {
                let sym_val = gsym.value;
                if has_tls && (gsym.info & 0xf) == STT_TLS {
                    let tpoff = (sym_val as i64 - tls_addr as i64) + 16;
                    w64(&mut out, go, tpoff as u64);
                } else {
                    w64(&mut out, go, sym_val);
                }
            } else if gsym.copy_reloc && gsym.value != 0 {
                w64(&mut out, go, gsym.value);
            }
        }
        go += 8;
    }

    // .got.plt
    let gp = got_plt_offset as usize;
    w64(&mut out, gp, dynamic_addr);
    w64(&mut out, gp + 8, 0);
    w64(&mut out, gp + 16, 0);
    for (i, _) in plt_names.iter().enumerate() {
        // Initialize GOT.plt entries to PLT[0] (resolved eagerly via DF_BIND_NOW)
        w64(&mut out, gp + 24 + i * 8, plt_addr);
    }

    // Apply relocations
    let globals_snap: FxHashMap<String, GlobalSymbol> = globals.clone();

    // Build GotInfo for GOT-only entries (non-PLT symbols accessed via ADR_GOT_PAGE/LD64_GOT_LO12_NC)
    let mut dyn_got_entries: FxHashMap<String, usize> = FxHashMap::default();
    {
        let mut got_only_idx = 0usize;
        for (name, is_plt) in got_entries.iter() {
            if name.is_empty() || *is_plt {
                continue;
            }
            // got_key for global symbols is just the name
            dyn_got_entries.insert(name.clone(), got_only_idx);
            got_only_idx += 1;
        }
    }
    let dyn_got_info = reloc::GotInfo {
        got_addr,
        entries: dyn_got_entries,
    };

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

            for (ri, rela) in relas.iter().enumerate() {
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
                if reloc::is_relaxed_tls_call(relas, ri, &sym.name) {
                    continue;
                }
                let p = sa + sec_off + rela.offset;
                let fp = (sfo + sec_off + rela.offset) as usize;
                let a = rela.addend;
                let s = resolve_sym_dynamic(
                    obj_idx,
                    sym,
                    &globals_snap,
                    section_map,
                    output_sections,
                    plt_addr,
                );

                match rela.rela_type {
                    R_AARCH64_ABS64 => {
                        let t = if !sym.name.is_empty() {
                            if let Some(g) = globals_snap.get(sym.name.as_str()) {
                                if g.is_dynamic && !g.copy_reloc {
                                    if let Some(pi) = g.plt_idx {
                                        plt_addr + 32 + pi as u64 * 16
                                    } else {
                                        s
                                    }
                                } else {
                                    s
                                }
                            } else {
                                s
                            }
                        } else {
                            s
                        };
                        let value = (t as i64 + a) as u64;
                        let needs_relative =
                            is_pie && pie_abs64_needs_relative(sym, &globals_snap, output_sections);
                        if needs_relative && output_sections[out_idx].flags & SHF_EXECINSTR != 0 {
                            return Err(format!(
                                "absolute relocation against '{}' in executable section '{}' cannot be used when making a PIE; use position-independent code",
                                sym.name, output_sections[out_idx].name
                            ));
                        }
                        w64(&mut out, fp, value);
                        if needs_relative {
                            pie_relative_entries.push((p, value));
                        }
                    }
                    R_AARCH64_ABS32 | R_AARCH64_ABS16 => {
                        if is_pie && pie_abs64_needs_relative(sym, &globals_snap, output_sections) {
                            let kind = if rela.rela_type == R_AARCH64_ABS32 {
                                "R_AARCH64_ABS32"
                            } else {
                                "R_AARCH64_ABS16"
                            };
                            return Err(format!(
                                "relocation {kind} against '{}' cannot be used when making a PIE; use position-independent relocations",
                                sym.name
                            ));
                        }
                        let v = (s as i64).wrapping_add(a);
                        reloc::write_checked_data(&mut out, fp, rela.rela_type, v, &sym.name)?;
                    }
                    R_AARCH64_PREL64 => {
                        w64(&mut out, fp, (s as i64 + a - p as i64) as u64);
                    }
                    R_AARCH64_PREL32 | R_AARCH64_PREL16 => {
                        let v = (s as i64).wrapping_add(a).wrapping_sub(p as i64);
                        reloc::write_checked_data(&mut out, fp, rela.rela_type, v, &sym.name)?;
                    }
                    R_AARCH64_ADR_PREL_PG_HI21 => {
                        if !reloc::adr_target_is_addressable(
                            obj_idx,
                            sym,
                            &globals_snap,
                            section_map,
                            output_sections,
                        ) {
                            return Err(reloc::adr_section_error(&sym.name));
                        }
                        let sa_val = (s as i64).wrapping_add(a) as u64;
                        let page_s = sa_val & !0xFFF;
                        let page_p = p & !0xFFF;
                        let imm = (page_s as i64).wrapping_sub(page_p as i64) >> 12;
                        reloc::encode_adrp(&mut out, fp, imm)?;
                    }
                    R_AARCH64_ADR_PREL_LO21 => {
                        if !reloc::adr_target_is_addressable(
                            obj_idx,
                            sym,
                            &globals_snap,
                            section_map,
                            output_sections,
                        ) {
                            return Err(reloc::adr_section_error(&sym.name));
                        }
                        let offset_val = (s as i64).wrapping_add(a).wrapping_sub(p as i64);
                        reloc::encode_adr(&mut out, fp, offset_val)?;
                    }
                    R_AARCH64_ADD_ABS_LO12_NC => {
                        let sa_val = (s as i64).wrapping_add(a) as u64;
                        reloc::encode_add_imm12(&mut out, fp, (sa_val & 0xFFF) as u32);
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
                    R_AARCH64_CALL26 | R_AARCH64_JUMP26 | R_AARCH64_CONDBR19
                    | R_AARCH64_TSTBR14 => {
                        // A branch to a function with a PLT entry goes
                        // through it, whichever branch form reaches it.
                        let t = globals_snap
                            .get(sym.name.as_str())
                            .filter(|_| !sym.name.is_empty())
                            .and_then(|g| g.plt_idx)
                            .map_or(s, |pi| plt_addr + 32 + pi as u64 * 16);
                        let sa_val = (t as i64).wrapping_add(a) as u64;
                        let is_call = matches!(rela.rela_type, R_AARCH64_CALL26 | R_AARCH64_JUMP26);
                        if sa_val == 0 && is_call {
                            if fp + 4 > out.len() {
                                return Err(format!("branch site {fp:#x} exceeds output"));
                            }
                            w32(&mut out, fp, 0xd503201f); // NOP for weak undef
                        } else {
                            let disp = (sa_val as i64).wrapping_sub(p as i64);
                            reloc::encode_branch(&mut out, fp, rela.rela_type, disp, &sym.name)?;
                        }
                    }
                    R_AARCH64_MOVW_UABS_G0
                    | R_AARCH64_MOVW_UABS_G0_NC
                    | R_AARCH64_MOVW_UABS_G1
                    | R_AARCH64_MOVW_UABS_G1_NC
                    | R_AARCH64_MOVW_UABS_G2
                    | R_AARCH64_MOVW_UABS_G2_NC
                    | R_AARCH64_MOVW_UABS_G3
                    | R_AARCH64_MOVW_SABS_G0
                    | R_AARCH64_MOVW_SABS_G1
                    | R_AARCH64_MOVW_SABS_G2 => {
                        if is_pie && pie_abs64_needs_relative(sym, &globals_snap, output_sections) {
                            return Err(format!(
                                "absolute MOVW relocation against '{}' cannot be used when making a PIE; use position-independent relocations",
                                sym.name
                            ));
                        }
                        let v = (s as i64).wrapping_add(a);
                        reloc::encode_movw_group(&mut out, fp, rela.rela_type, v, &sym.name)?;
                    }
                    R_AARCH64_ADR_GOT_PAGE | R_AARCH64_LD64_GOT_LO12_NC => {
                        // Use GOT entry address for symbols with GOT-only entries
                        let gkey = sym.name.clone();
                        let tls_info = reloc::TlsInfo {
                            tls_addr,
                            tls_size: tls_mem_size,
                        };
                        reloc::apply_one_reloc(
                            &mut out,
                            fp,
                            rela.rela_type,
                            s,
                            a,
                            p,
                            &sym.name,
                            &objects[obj_idx].source_name,
                            &tls_info,
                            &dyn_got_info,
                            &gkey,
                        )?;
                    }
                    _ => {
                        // Delegate to the standard reloc handler for TLS etc.
                        let gkey = reloc::got_key(obj_idx, sym);
                        let tls_info = reloc::TlsInfo {
                            tls_addr,
                            tls_size: tls_mem_size,
                        };
                        reloc::apply_one_reloc(
                            &mut out,
                            fp,
                            rela.rela_type,
                            s,
                            a,
                            p,
                            &sym.name,
                            &objects[obj_idx].source_name,
                            &tls_info,
                            &dyn_got_info,
                            &gkey,
                        )?;
                    }
                }
            }
        }
    }

    // PIE RELATIVE entries lead .rela.dyn so a loader can use DT_RELACOUNT
    // semantics even when the table also carries symbol and COPY relocations.
    if is_pie {
        let relative_size = pie_relative_entries.len() * 24;
        let nonrelative_size = rela_dyn_nonrelative_end - rela_dyn_offset as usize;
        if relative_size + nonrelative_size > rela_dyn_size as usize {
            return Err(format!(
                "internal error: AArch64 PIE relocations need {} bytes, reserved {rela_dyn_size}",
                relative_size + nonrelative_size
            ));
        }
        if relative_size > 0 && nonrelative_size > 0 {
            out.copy_within(
                rela_dyn_offset as usize..rela_dyn_nonrelative_end,
                rela_dyn_offset as usize + relative_size,
            );
        }
        let mut rd = rela_dyn_offset as usize;
        for &(place, addend) in &pie_relative_entries {
            w64(&mut out, rd, place);
            w64(&mut out, rd + 8, R_AARCH64_RELATIVE);
            w64(&mut out, rd + 16, addend);
            rd += 24;
        }
        if let Some(value_offset) = relacount_value_offset {
            w64(&mut out, value_offset, pie_relative_entries.len() as u64);
        }
    }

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
        interp: interp.map_or((0, 0, 0), |bytes| {
            (interp_addr, interp_offset, bytes.len() as u64)
        }),
        gnu_hash: (gnu_hash_addr, gnu_hash_offset, gnu_hash_size),
        dynsym: (dynsym_addr, dynsym_offset, dynsym_size),
        dynstr: (dynstr_addr, dynstr_offset, dynstr_size),
        rela_dyn: (rela_dyn_addr, rela_dyn_offset, rela_dyn_size),
        rela_plt: (rela_plt_addr, rela_plt_offset, rela_plt_size),
        plt: (plt_addr, plt_offset, plt_size),
        dynamic: (dynamic_addr, dynamic_offset, dynamic_size),
        got: (got_addr, got_offset, got_size),
        got_plt: (got_plt_addr, got_plt_offset, got_plt_size),
        eh_frame_hdr: eh_frame_hdr
            .as_ref()
            .map_or((0, 0, 0), |h| (h.vaddr, h.offset, h.size)),
        // bfd's AArch64 `.plt` has no entry size (measured, bfd 2.44).
        ..Default::default()
    });
    let headers = debug::section_headers(output_sections, extra);
    for &(entry, addr, tls) in &dynsym_sections {
        // Index straight from the lookup (see `section_header_of`): no
        // per-symbol name clone, no name search to undo the lookup.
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

    // Write output
    std::fs::write(output_path, &out)
        .map_err(|e| format!("failed to write '{}': {}", output_path, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(output_path, std::fs::Permissions::from_mode(0o755));
    }
    Ok(())
}

/// Whether the value written by an AArch64 absolute relocation points into
/// this PIE image and therefore needs an R_AARCH64_RELATIVE fixup. A user
/// SHN_ABS definition stays absolute; linker-provided boundary symbols are
/// image addresses when they fall within (or at the end of) a loaded section.
fn pie_abs64_needs_relative(
    sym: &Symbol,
    globals: &FxHashMap<String, GlobalSymbol>,
    output_sections: &[OutputSection],
) -> bool {
    if sym.shndx == SHN_ABS {
        return false;
    }
    if !sym.name.is_empty() && !sym.is_local() {
        if let Some(global) = globals.get(sym.name.as_str()) {
            if global.copy_reloc {
                return true;
            }
            if global.is_dynamic {
                return global.plt_idx.is_some();
            }
            if global.defined_in == Some(usize::MAX) && global.section_idx == SHN_ABS {
                return output_sections.iter().any(|section| {
                    section.flags & SHF_ALLOC != 0
                        && global.value >= section.addr
                        && global.value <= section.addr.saturating_add(section.mem_size)
                });
            }
            return global.defined_in.is_some() && global.section_idx != SHN_ABS;
        }
    }
    !sym.is_undefined()
}

/// Resolve a symbol address for dynamic linking. Dynamic symbols go through PLT.
fn resolve_sym_dynamic(
    obj_idx: usize,
    sym: &Symbol,
    globals: &FxHashMap<String, GlobalSymbol>,
    section_map: &FxHashMap<(usize, usize), (usize, u64)>,
    output_sections: &[OutputSection],
    plt_addr: u64,
) -> u64 {
    if sym.sym_type() == STT_SECTION {
        let si = sym.shndx as usize;
        return section_map
            .get(&(obj_idx, si))
            .map(|&(oi, so)| output_sections[oi].addr + so)
            .unwrap_or(0);
    }
    if !sym.name.is_empty() && !sym.is_local() {
        if let Some(g) = globals.get(sym.name.as_str()) {
            if g.defined_in.is_some() {
                return g.value;
            }
            if g.is_dynamic {
                if let Some(pi) = g.plt_idx {
                    return plt_addr + 32 + pi as u64 * 16;
                }
                if g.copy_reloc {
                    return g.value;
                }
            }
        }
        if sym.is_weak() {
            return 0;
        }
    }
    if sym.is_undefined() {
        return 0;
    }
    if sym.shndx == SHN_ABS {
        return sym.value;
    }
    section_map
        .get(&(obj_idx, sym.shndx as usize))
        .map(|&(oi, so)| output_sections[oi].addr + so + sym.value)
        .unwrap_or(sym.value)
}
