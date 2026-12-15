//! RISC-V shared library emission.
//!
//! Produces an ET_DYN ELF with base address 0 (position-independent).
//! Defined DEFAULT/PROTECTED global symbols are exported to .dynsym.
//! R_RISCV_RELATIVE dynamic relocations are emitted for internal absolute addresses.
//!
//! Called from `link.rs::link_shared` after input loading, section merging,
//! and symbol resolution.

use super::elf_read::*;
use super::got::{
    GotKind, GotLayout, R_RISCV_TLS_DTPMOD64, R_RISCV_TLS_DTPREL64, R_RISCV_TLS_TPREL64,
    TLS_DTV_OFFSET,
};
use super::relax::{LayoutProbe, RelaxProbeLayout, fill_relax_probe};
use super::relocations::{
    GlobalSym, MergedSection, R_RISCV_64, R_RISCV_CALL, R_RISCV_CALL_PLT, R_RISCV_JAL,
    R_RISCV_RVC_JUMP, align_up, checked_layout_add, checked_layout_align, section_order,
    write_phdr_at,
};
use super::{debug, reloc, symbols};
use crate::backend::linker_common::build_id::BuildIdStyle;
use crate::backend::linker_common::eh_frame_gnu::EhFrameLayout;
use crate::backend::linker_common::shdr::{self, ShdrSpec};
use crate::backend::linker_common::{self, DynStrTab};
use crate::common::fx_hash::{FxHashMap, FxHashSet};

use crate::backend::elf::{
    DT_FINI_ARRAY, DT_FINI_ARRAYSZ, DT_GNU_HASH, DT_INIT_ARRAY, DT_INIT_ARRAYSZ, DT_NEEDED,
    DT_NULL, DT_RELA, DT_RELAENT, DT_RELASZ, DT_STRSZ, DT_STRTAB, DT_SYMENT, DT_SYMTAB, DT_VERNEED,
    DT_VERNEEDNUM, DT_VERSYM, EM_RISCV as EM_RISCV_ELF, ET_DYN, PF_R, PF_W, PF_X, PT_DYNAMIC,
    PT_GNU_EH_FRAME, PT_GNU_RELRO, PT_GNU_STACK, PT_LOAD, PT_NOTE, PT_TLS, SHT_GNU_VERNEED,
    SHT_GNU_VERSYM, SHT_NOTE, STT_TLS,
};

const R_RISCV_RELATIVE: u64 = 3;
const R_RISCV_JUMP_SLOT: u64 = 5;
const DT_SONAME: u64 = 14;
const DT_RELACOUNT: u64 = 0x6ffffff9;
const SHT_DYNAMIC: u32 = 6;
const SHT_DYNSYM: u32 = 11;
const SHT_RELA: u32 = 4;

const PAGE_SIZE: u64 = 0x1000;
const PT_RISCV_ATTRIBUTES: u32 = 0x70000003;

const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;

/// A call to an import that needs a PLT entry in a shared object: GNU ld
/// counts `R_RISCV_CALL` and `R_RISCV_CALL_PLT` (`riscv_elf_check_relocs`);
/// `R_RISCV_JAL` and `R_RISCV_RVC_JUMP` are what relaxation turns those into.
fn is_plt_call(rela_type: u32) -> bool {
    matches!(
        rela_type,
        R_RISCV_CALL | R_RISCV_CALL_PLT | R_RISCV_JAL | R_RISCV_RVC_JUMP
    )
}

/// Whether a call to `sym` from a shared object goes through a PLT entry:
/// an import, or a default-visibility definition another object may
/// preempt (ELF interposition; GNU ld's `SYMBOL_CALLS_LOCAL` is false).
/// `-Bsymbolic` binds every definition locally, `-Bsymbolic-functions` the
/// functions; protected and hidden definitions always bind locally.
fn needs_shared_plt(sym: &GlobalSym, symbolic: linker_common::Symbolic) -> bool {
    if sym.visibility != STV_DEFAULT {
        return false;
    }
    !sym.defined || (sym.binding != STB_LOCAL && !symbolic.binds_locally(sym.sym_type))
}

/// Emit a RISC-V shared library (.so) from pre-resolved linking state.
///
/// `input_objs`, `merged_sections`, `sec_mapping`, `global_syms` etc.
/// have been prepared by the orchestration in `link.rs::link_shared`.
pub fn emit_shared_library(
    input_objs: &[(String, ElfObject)],
    merged_sections: &mut Vec<MergedSection>,
    merged_map: &mut FxHashMap<String, usize>,
    sec_mapping: &FxHashMap<(usize, usize), (usize, u64)>,
    global_syms: &mut FxHashMap<String, GlobalSym>,
    got: &GotLayout,
    local_got_sym_info: &FxHashMap<String, (usize, usize, i64)>,
    needed_sonames: &[String],
    shared_lib_syms: &super::input::SharedLibSyms,
    soname: Option<String>,
    rpath: Option<&(i64, String)>,
    debug_sections: &mut debug::DebugSections,
    keep_symtab: bool,
    discard_all: bool,
    discard_temporary: bool,
    output_path: &str,
    eh_frame: &EhFrameLayout,
    build_id: &BuildIdStyle,
    gnu_stack: Option<u32>,
    symbolic: linker_common::Symbolic,
    new_dtags: bool,
    probe: Option<&mut LayoutProbe>,
) -> Result<(), String> {
    // ── Phase 3c: Identify PLT entries needed for external function calls ──
    // Relaxation rewrites calls in place before the final emit, so a call
    // that became `jal`/`c.j` must keep its PLT entry: GNU ld sizes the PLT
    // before relaxing (`size_dynamic_sections`) and the relaxed jump still
    // targets the stub. Without this, every relaxed import call in a shared
    // object jumped to address 0.
    let mut plt_symbols: Vec<String> = Vec::new();
    {
        // Borrow names from the immutable input objects for deduplication;
        // only the ordered vector owns a copy needed by emission.
        let mut plt_set: FxHashSet<&str> = FxHashSet::default();
        for (_, obj) in input_objs.iter() {
            for relocs in &obj.relocations {
                for reloc in relocs {
                    if is_plt_call(reloc.rela_type) {
                        let sym = &obj.symbols[reloc.sym_idx as usize];
                        if !sym.name.is_empty() && sym.binding() != STB_LOCAL {
                            if let Some(gsym) = global_syms.get(sym.name.as_str()) {
                                // A non-default-visible unresolved weak is
                                // local zero, not an import. It has no dynsym
                                // entry and must never produce JUMP_SLOT(0).
                                if needs_shared_plt(gsym, symbolic)
                                    && plt_set.insert(sym.name.as_str())
                                {
                                    plt_symbols.push(sym.name.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let plt_header_size: u64 = if plt_symbols.is_empty() { 0 } else { 32 };
    let plt_entry_size: u64 = 16;
    let plt_size: u64 = if plt_symbols.is_empty() {
        0
    } else {
        plt_header_size + plt_symbols.len() as u64 * plt_entry_size
    };
    let got_plt_entries: u64 = if plt_symbols.is_empty() {
        0
    } else {
        2 + plt_symbols.len() as u64
    };
    let got_plt_size: u64 = got_plt_entries * 8;
    let rela_plt_size: u64 = plt_symbols.len() as u64 * 24;

    // .eh_frame_hdr + PT_GNU_EH_FRAME. Not optional for a shared library:
    // libgcc's unwinder finds the FDEs of a loaded object only through
    // `dl_iterate_phdr` -> PT_GNU_EH_FRAME, so without it no unwind
    // (pthread_cancel, C++ exceptions, backtrace()) passes a frame of this
    // library. Laid out with the other read-only sections (section_order
    // puts it right before `.eh_frame`); filled once `.eh_frame` is
    // relocated.
    let eh_frame_fde_count = merged_map
        .get(".eh_frame")
        .map(|&i| linker_common::count_eh_frame_fdes(&merged_sections[i].data))
        .unwrap_or(0);
    let eh_frame_hdr_size = eh_frame.hdr_size(eh_frame_fde_count);
    let eh_frame_hdr_idx = (eh_frame_hdr_size > 0).then(|| {
        let idx = merged_sections.len();
        merged_map.insert(".eh_frame_hdr".into(), idx);
        merged_sections.push(MergedSection {
            name: ".eh_frame_hdr".into(),
            sh_type: SHT_PROGBITS,
            sh_flags: SHF_ALLOC,
            data: vec![0u8; eh_frame_hdr_size],
            nobits_size: 0,
            vaddr: 0,
            entsize: 0,
            script_write: false,
            align: 4,
        });
        idx
    });

    // ── Phase 4: Layout sections ────────────────────────────────────
    let mut sec_indices: Vec<usize> = (0..merged_sections.len()).collect();
    sec_indices.sort_by_key(|&i| {
        let ms = &merged_sections[i];
        section_order(&ms.name, ms.sh_flags)
    });

    let got_size = got.size();

    // Estimate max R_RISCV_RELATIVE entries
    let mut max_rela_count: usize = 0;
    for (_, obj) in input_objs.iter() {
        for sec_relas in &obj.relocations {
            for rela in sec_relas {
                if rela.rela_type == R_RISCV_64 {
                    max_rela_count += 1;
                }
            }
        }
    }
    // One dynamic relocation per GOT word.
    max_rela_count += (got_size / 8) as usize;

    let has_init_array = merged_sections
        .iter()
        .any(|ms| ms.name == ".init_array" && !ms.data.is_empty());
    let has_fini_array = merged_sections
        .iter()
        .any(|ms| ms.name == ".fini_array" && !ms.data.is_empty());
    let has_tls = merged_sections.iter().any(|ms| ms.sh_flags & SHF_TLS != 0);

    // Version requirements of the imports: exactly the undefined
    // default-visibility names that become undefined `.dynsym` entries below.
    let verneed_plan = linker_common::symver::VerneedPlan::new(
        global_syms
            .iter()
            .filter(|(_, g)| !g.defined && g.visibility == STV_DEFAULT)
            .filter_map(|(n, _)| shared_lib_syms.import_version(n)),
        needed_sonames,
        2,
    )?;
    let mut dyn_count: u64 = needed_sonames.len() as u64 + 10;
    if !verneed_plan.is_empty() {
        dyn_count += 3; // DT_VERSYM, DT_VERNEED, DT_VERNEEDNUM
    }
    if soname.is_some() {
        dyn_count += 1;
    }
    if rpath.is_some() {
        dyn_count += 1;
    }
    let dt_symbolic = symbolic == linker_common::Symbolic::All;
    // GNU ld writes DT_FLAGS only with new dtags (`bfd_elf_size_dynamic_sections`).
    let dt_flags = dt_symbolic && new_dtags;
    dyn_count += u64::from(dt_symbolic) + u64::from(dt_flags);
    if has_init_array {
        dyn_count += 2;
    }
    if has_fini_array {
        dyn_count += 2;
    }
    if !plt_symbols.is_empty() {
        dyn_count += 4;
    }
    let dynamic_size = dyn_count * 16;

    let has_riscv_attrs = merged_sections
        .iter()
        .any(|ms| ms.name == ".riscv.attributes" && !ms.data.is_empty());
    // PT_NOTE segments as GNU ld forms them: one per run of adjacent loaded
    // SHT_NOTE sections sharing an alignment (the notes sort last among the
    // read-only sections, so a run is never split by the layout).
    let mut note_groups: Vec<Vec<usize>> = Vec::new();
    let mut prev_note = false;
    for &si in &sec_indices {
        let ms = &merged_sections[si];
        if ms.sh_flags & SHF_ALLOC == 0 || ms.size() == 0 || ms.name == ".riscv.attributes" {
            continue;
        }
        let is_note = ms.sh_type == SHT_NOTE;
        match note_groups.last_mut() {
            Some(group) if is_note && prev_note && merged_sections[group[0]].align == ms.align => {
                group.push(si);
            }
            _ if is_note => note_groups.push(vec![si]),
            _ => {}
        }
        prev_note = is_note;
    }
    let mut phdr_count: u64 = 7 + u64::from(gnu_stack.is_some()) + note_groups.len() as u64;
    if eh_frame_hdr_idx.is_some() {
        phdr_count += 1;
    }
    if has_tls {
        phdr_count += 1;
    }
    if has_riscv_attrs {
        phdr_count += 1;
    }
    let phdr_total_size = phdr_count * 56;

    // ── Layout ──
    let base_addr: u64 = 0;
    let mut offset = 64 + phdr_total_size;
    // `.note.gnu.build-id` heads the image in GNU ld's default script.
    let build_id_idx = merged_map.get(".note.gnu.build-id").copied();
    if let Some(bi) = build_id_idx {
        offset = align_up(offset, merged_sections[bi].align.max(1));
        merged_sections[bi].vaddr = base_addr + offset;
        offset += merged_sections[bi].data.len() as u64;
    }

    // Collect exported symbol names for .dynsym
    let mut dyn_sym_names: Vec<String> = Vec::new();
    let mut exported: Vec<String> = global_syms
        .iter()
        .filter(|(_, g)| {
            g.defined
                && g.binding != STB_LOCAL
                && linker_common::is_dynamic_visibility(g.visibility)
        })
        .map(|(n, _)| n.clone())
        .collect();
    exported.sort();
    for name in exported {
        dyn_sym_names.push(name);
    }
    // `global_syms` is keyed by name, so this undefined pass is disjoint from
    // the defined exports above and already unique; avoid rescanning the
    // growing dynsym vector for every import.
    for (name, gsym) in global_syms.iter() {
        if !gsym.defined {
            if gsym.visibility != STV_DEFAULT {
                if gsym.binding == STB_WEAK {
                    continue; // An unresolved non-preemptible weak reference is zero.
                }
                return Err(format!(
                    "undefined non-default-visible RISC-V symbol '{}'",
                    name
                ));
            }
            dyn_sym_names.push(name.clone());
        }
    }

    // Build dynamic string table
    let mut dynstr = DynStrTab::new();
    for lib in needed_sonames {
        dynstr.add(lib);
    }
    if let Some((_, path)) = rpath {
        dynstr.add(path);
    }
    if let Some(ref sn) = soname {
        dynstr.add(sn);
    }
    for name in &dyn_sym_names {
        dynstr.add(name);
    }
    for s in verneed_plan.strings() {
        dynstr.add(s);
    }

    let dynsym_count = 1 + dyn_sym_names.len();
    let dynsym_size = dynsym_count as u64 * 24;
    let dynstr_bytes = dynstr.as_bytes();
    let dynstr_size = dynstr_bytes.len() as u64;

    // Build .gnu.hash — shared oracle-measured sizing (linker_common/hash.rs);
    // the single 64-bit word at shift 6 used before saturated beyond ~30
    // exports.
    let num_hashed = dyn_sym_names.len();
    let gnu_hp = linker_common::gnu_hash_params(num_hashed, 64);
    let gnu_hash_nbuckets = gnu_hp.nbuckets;
    let gnu_hash_bloom_size: u32 = gnu_hp.bloom_size;
    let gnu_hash_bloom_shift: u32 = gnu_hp.bloom_shift;
    let gnu_hash_symoffset: usize = 1;

    // One hash pass feeds bloom, bucket sort and chains (index permutation
    // tracks the reorder, so a pre/post-sort mismatch is impossible).
    let mut hashed_sym_hashes: Vec<u32> = dyn_sym_names
        .iter()
        .map(|name| linker_common::gnu_hash(name.as_bytes()))
        .collect();
    let bloom_words = linker_common::build_gnu_bloom(&hashed_sym_hashes, &gnu_hp, 64);

    // Sort hashed symbols by bucket. Counting sort (shared with the other
    // backends): one histogram, one prefix sum, one scatter.
    linker_common::sort_gnu_hash_buckets(
        &mut dyn_sym_names,
        &mut hashed_sym_hashes,
        gnu_hash_nbuckets,
    );
    // The counting sort above establishes the final dynsym order. Borrow its
    // names into an index table so each dynamic relocation resolves in O(1).
    let dyn_sym_indices: FxHashMap<&str, u64> = dyn_sym_names
        .iter()
        .enumerate()
        .map(|(index, name)| (name.as_str(), index as u64 + 1))
        .collect();

    let mut gnu_hash_buckets = vec![0u32; gnu_hash_nbuckets as usize];
    let mut gnu_hash_chains = vec![0u32; num_hashed];
    for (i_idx, &h) in hashed_sym_hashes.iter().enumerate() {
        let bucket = (h % gnu_hash_nbuckets) as usize;
        if gnu_hash_buckets[bucket] == 0 {
            gnu_hash_buckets[bucket] = (gnu_hash_symoffset + i_idx) as u32;
        }
        gnu_hash_chains[i_idx] = h & !1;
    }
    // Chain-end marking in one linear pass (replaces the quadratic
    // per-bucket rescan).
    for i_idx in 0..hashed_sym_hashes.len() {
        let last = i_idx + 1 == hashed_sym_hashes.len()
            || (hashed_sym_hashes[i_idx + 1] % gnu_hash_nbuckets)
                != (hashed_sym_hashes[i_idx] % gnu_hash_nbuckets);
        if last {
            gnu_hash_chains[i_idx] |= 1;
        }
    }

    let gnu_hash_size: u64 = 16
        + (gnu_hash_bloom_size as u64 * 8)
        + (gnu_hash_nbuckets as u64 * 4)
        + (num_hashed as u64 * 4);

    // RO segment: ELF header + phdrs + .gnu.hash + .dynsym + .dynstr
    offset = align_up(offset, 8);
    let gnu_hash_offset = offset;
    let gnu_hash_addr = base_addr + offset;
    offset += gnu_hash_size;
    offset = align_up(offset, 8);
    let dynsym_offset = offset;
    let dynsym_addr = base_addr + offset;
    offset += dynsym_size;
    let dynstr_offset = offset;
    let dynstr_addr = base_addr + offset;
    offset += dynstr_size;
    let verneed_data = verneed_plan.encode(|s| dynstr.get_offset(s) as u32);
    let versym_size = if verneed_plan.is_empty() {
        0
    } else {
        2 * dynsym_count as u64
    };
    offset = align_up(offset, 2);
    let versym_offset = offset;
    offset += versym_size;
    offset = align_up(offset, 4);
    let verneed_offset = offset;
    offset += verneed_data.len() as u64;
    let rela_plt_offset = if rela_plt_size > 0 {
        offset = align_up(offset, 8);
        let o = offset;
        offset += rela_plt_size;
        o
    } else {
        0
    };
    let rela_plt_addr = base_addr + rela_plt_offset;
    let ro_seg_end = offset;

    // Text segment (RX)
    offset = align_up(offset, PAGE_SIZE);
    let text_page_offset = offset;
    let text_page_addr = base_addr + offset;
    for &si in &sec_indices {
        let flags = merged_sections[si].sh_flags;
        let a = merged_sections[si].align.max(1);
        let dlen = merged_sections[si].data.len() as u64;
        if flags & SHF_EXECINSTR != 0 && flags & SHF_ALLOC != 0 {
            offset = align_up(offset, a);
            merged_sections[si].vaddr = base_addr + offset;
            offset += dlen;
        }
    }
    let plt_offset = if plt_size > 0 {
        offset = align_up(offset, 16);
        let o = offset;
        offset += plt_size;
        o
    } else {
        0
    };
    let plt_vaddr = base_addr + plt_offset;
    let text_total_size = offset - text_page_offset;

    // Rodata segment (RO, non-exec)
    offset = align_up(offset, PAGE_SIZE);
    let rodata_page_offset = offset;
    let rodata_page_addr = base_addr + offset;
    for &si in &sec_indices {
        let flags = merged_sections[si].sh_flags;
        let sh_type = merged_sections[si].sh_type;
        let is_riscv_attr = merged_sections[si].name == ".riscv.attributes";
        let a = merged_sections[si].align.max(1);
        let dlen = merged_sections[si].data.len() as u64;
        if flags & SHF_ALLOC != 0
            && flags & SHF_EXECINSTR == 0
            && flags & SHF_WRITE == 0
            && sh_type != SHT_NOBITS
            && !is_riscv_attr
            && Some(si) != build_id_idx
        {
            offset = align_up(offset, a);
            merged_sections[si].vaddr = base_addr + offset;
            offset += dlen;
        }
    }
    let rodata_total_size = offset - rodata_page_offset;

    // RW segment
    offset = align_up(offset, PAGE_SIZE);
    let rw_page_offset = offset;
    let rw_page_addr = base_addr + offset;

    let mut init_array_addr = 0u64;
    let mut init_array_size = 0u64;
    let mut fini_array_addr = 0u64;
    let mut fini_array_size = 0u64;

    for &si in &sec_indices {
        if merged_sections[si].name == ".init_array" {
            let a = merged_sections[si].align.max(8);
            offset = align_up(offset, a);
            merged_sections[si].vaddr = base_addr + offset;
            init_array_addr = merged_sections[si].vaddr;
            init_array_size = merged_sections[si].data.len() as u64;
            offset += merged_sections[si].data.len() as u64;
        }
    }
    for &si in &sec_indices {
        if merged_sections[si].name == ".fini_array" {
            let a = merged_sections[si].align.max(8);
            offset = align_up(offset, a);
            merged_sections[si].vaddr = base_addr + offset;
            fini_array_addr = merged_sections[si].vaddr;
            fini_array_size = merged_sections[si].data.len() as u64;
            offset += merged_sections[si].data.len() as u64;
        }
    }

    // .data.rel.ro: written by dynamic relocations, read-only after them,
    // so inside the RELRO region with the arrays.
    for &si in &sec_indices {
        if merged_sections[si].name == ".data.rel.ro" {
            offset = align_up(offset, merged_sections[si].align.max(1));
            merged_sections[si].vaddr = base_addr + offset;
            offset += merged_sections[si].data.len() as u64;
        }
    }

    // .rela.dyn
    offset = align_up(offset, 8);
    let rela_dyn_offset = offset;
    let rela_dyn_addr = base_addr + offset;
    let rela_dyn_max_size = max_rela_count as u64 * 24;
    offset += rela_dyn_max_size;

    // .dynamic
    offset = align_up(offset, 8);
    let dynamic_offset = offset;
    let dynamic_addr = base_addr + offset;
    offset += dynamic_size;

    // GOT (covered by RELRO)
    offset = align_up(offset, 8);
    let got_offset = offset;
    let got_vaddr = base_addr + offset;
    offset += got_size;

    // GOT.PLT (NOT covered by RELRO): starts on a fresh page so ld.so's
    // page-rounded mprotect covers exactly [init arrays, .dynamic, .got] —
    // never .got.plt or .data sharing that page.  (Pre-fix: when .got.plt
    // shared the page the code dropped the padding and emitted a sub-page
    // memsz, which glibc rounds down to zero protection.)
    let got_plt_offset = if got_plt_size > 0 {
        offset = align_up(offset, PAGE_SIZE);
        let o = offset;
        offset += got_plt_size;
        o
    } else {
        0
    };
    let got_plt_vaddr = base_addr + got_plt_offset;

    // When no .got.plt closed the RELRO page, any other writable tail
    // (.data/TLS/.bss) must still start on a fresh page — otherwise ld.so's
    // page-rounded mprotect would either over-protect it (write fault) or,
    // if sized sub-page, protect nothing.
    let any_writable_tail = sec_indices.iter().any(|&si| {
        let ms = &merged_sections[si];
        ms.sh_flags & SHF_ALLOC != 0
            && (ms.sh_flags & SHF_WRITE != 0 || ms.sh_flags & SHF_TLS != 0)
            && ms.name != ".init_array"
            && ms.name != ".fini_array"
            && ms.name != ".data.rel.ro"
    });
    if got_plt_size == 0 && any_writable_tail {
        offset = align_up(offset, PAGE_SIZE);
    }

    // Writable data sections
    for &si in &sec_indices {
        let flags = merged_sections[si].sh_flags;
        let sh_type = merged_sections[si].sh_type;
        let is_init = merged_sections[si].name == ".init_array";
        let is_fini = merged_sections[si].name == ".fini_array";
        let is_relro_data = merged_sections[si].name == ".data.rel.ro";
        let a = merged_sections[si].align.max(1);
        let dlen = merged_sections[si].data.len() as u64;
        if flags & SHF_ALLOC != 0
            && flags & SHF_WRITE != 0
            && sh_type != SHT_NOBITS
            && !is_init
            && !is_fini
            && !is_relro_data
            && flags & SHF_TLS == 0
        {
            offset = align_up(offset, a);
            merged_sections[si].vaddr = base_addr + offset;
            offset += dlen;
        }
    }

    // TLS sections
    let mut tls_vaddr = 0u64;
    let mut tls_file_offset = 0u64;
    let mut tls_file_size = 0u64;
    let mut tls_mem_size = 0u64;
    let mut tls_align = 1u64;
    for &si in &sec_indices {
        let flags = merged_sections[si].sh_flags;
        let sh_type = merged_sections[si].sh_type;
        let a = merged_sections[si].align.max(1);
        let dlen = merged_sections[si].data.len() as u64;
        if flags & SHF_TLS != 0 && flags & SHF_ALLOC != 0 && sh_type != SHT_NOBITS {
            offset = align_up(offset, a);
            merged_sections[si].vaddr = base_addr + offset;
            if tls_vaddr == 0 {
                tls_vaddr = merged_sections[si].vaddr;
                tls_file_offset = offset;
                tls_align = a;
            }
            tls_file_size += dlen;
            tls_mem_size += dlen;
            offset += dlen;
        }
    }
    if tls_vaddr == 0 && has_tls {
        tls_vaddr = base_addr + offset;
        tls_file_offset = offset;
    }
    for &si in &sec_indices {
        let flags = merged_sections[si].sh_flags;
        let sh_type = merged_sections[si].sh_type;
        let a = merged_sections[si].align.max(1);
        let dlen = merged_sections[si].size();
        if flags & SHF_TLS != 0 && sh_type == SHT_NOBITS {
            let aligned = checked_layout_align(tls_mem_size, a)?;
            merged_sections[si].vaddr = checked_layout_add(tls_vaddr, aligned)?;
            tls_mem_size = checked_layout_add(aligned, dlen)?;
            if a > tls_align {
                tls_align = a;
            }
        }
    }
    tls_mem_size = checked_layout_align(tls_mem_size, tls_align)?;
    checked_layout_add(tls_vaddr, tls_mem_size)?;

    // BSS
    let bss_addr = base_addr + offset;
    let mut bss_size = 0u64;
    for &si in &sec_indices {
        let sh_type = merged_sections[si].sh_type;
        let flags = merged_sections[si].sh_flags;
        let a = merged_sections[si].align.max(1);
        let dlen = merged_sections[si].size();
        if sh_type == SHT_NOBITS && flags & SHF_ALLOC != 0 && flags & SHF_TLS == 0 {
            let aligned = checked_layout_align(checked_layout_add(bss_addr, bss_size)?, a)?;
            bss_size = checked_layout_add(aligned, dlen)? - bss_addr;
            merged_sections[si].vaddr = aligned;
        }
    }

    // ── Update global symbol addresses ──────────────────────────────
    let section_vaddrs: Vec<u64> = merged_sections.iter().map(|ms| ms.vaddr).collect();
    for (_, gsym) in global_syms.iter_mut() {
        if gsym.defined {
            if let Some(si) = gsym.section_idx {
                gsym.value += section_vaddrs[si];
            }
        }
    }

    // A relaxation trip needs the layout, not the image (`relax.rs`).
    if let Some(probe) = probe {
        let plt_addrs: FxHashMap<String, u64> = plt_symbols
            .iter()
            .enumerate()
            .map(|(i, name)| {
                (
                    name.clone(),
                    plt_vaddr + plt_header_size + i as u64 * plt_entry_size,
                )
            })
            .collect();
        let synthetic = [
            (gnu_hash_addr, gnu_hash_size, 8),
            (dynsym_addr, dynsym_size, 8),
            (dynstr_addr, dynstr_size, 1),
            (base_addr + versym_offset, versym_size, 2),
            (base_addr + verneed_offset, verneed_data.len() as u64, 8),
            (rela_dyn_addr, rela_dyn_max_size, 8),
            (rela_plt_addr, rela_plt_size, 8),
            (plt_vaddr, plt_size, 16),
            (dynamic_addr, dynamic_size, 8),
            (got_vaddr, got_size, 8),
            (got_plt_vaddr, got_plt_size, 8),
        ];
        let rx_seq: Vec<usize> = sec_indices
            .iter()
            .copied()
            .filter(|&si| {
                let flags = merged_sections[si].sh_flags;
                flags & SHF_EXECINSTR != 0 && flags & SHF_ALLOC != 0
            })
            .collect();
        let no_copies = FxHashMap::default();
        fill_relax_probe(
            probe,
            &RelaxProbeLayout {
                input_objs,
                merged_sections,
                section_vaddrs: &section_vaddrs,
                layout_order: &sec_indices,
                rx_seq,
                plt_addrs: Some(&plt_addrs),
                // The writable segment follows the read-only data, not the
                // code: only the RX segment is modelled as moving in a trip.
                rw_start: 0,
                synthetic: &synthetic,
                global_syms,
                copy_sym_addrs: &no_copies,
                tls_start: has_tls.then_some(tls_vaddr),
                plt: (plt_vaddr, plt_size),
            },
        );
        return Ok(());
    }

    let local_sym_vaddrs =
        symbols::build_local_sym_vaddrs(input_objs, sec_mapping, &section_vaddrs, global_syms);

    // ── Phase 5: Emit ELF ───────────────────────────────────────────
    let file_size = offset as usize;
    let mut elf = vec![0u8; file_size];

    // ELF header
    elf[0..4].copy_from_slice(&ELF_MAGIC);
    elf[4] = ELFCLASS64;
    elf[5] = ELFDATA2LSB;
    elf[6] = 1;
    elf[7] = 0;
    elf[16..18].copy_from_slice(&ET_DYN.to_le_bytes());
    elf[18..20].copy_from_slice(&EM_RISCV_ELF.to_le_bytes());
    elf[20..24].copy_from_slice(&1u32.to_le_bytes());
    elf[24..32].copy_from_slice(&0u64.to_le_bytes()); // e_entry = 0
    elf[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
    elf[40..48].copy_from_slice(&0u64.to_le_bytes()); // e_shoff placeholder
    elf[48..52].copy_from_slice(&super::relocations::merged_e_flags(input_objs)?.to_le_bytes());
    elf[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
    elf[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
    elf[56..58].copy_from_slice(&(phdr_count as u16).to_le_bytes());
    elf[58..60].copy_from_slice(&64u16.to_le_bytes()); // e_shentsize
    elf[60..62].copy_from_slice(&0u16.to_le_bytes()); // e_shnum placeholder
    elf[62..64].copy_from_slice(&0u16.to_le_bytes()); // e_shstrndx placeholder

    // Program headers
    let mut ph = 64usize;
    // Program headers in GNU ld's order: PHDR, RISCV_ATTRIBUTES, the
    // LOADs, DYNAMIC, NOTE..., TLS, GNU_EH_FRAME, GNU_STACK, RELRO.
    // PT_PHDR
    write_phdr_at(
        &mut elf,
        ph,
        6,
        PF_R,
        64,
        base_addr + 64,
        base_addr + 64,
        phdr_total_size,
        phdr_total_size,
        8,
    );
    ph += 56;
    // PT_RISCV_ATTRIBUTES: offset and size are patched once the section
    // is written (it is not loaded).
    if has_riscv_attrs {
        write_phdr_at(&mut elf, ph, PT_RISCV_ATTRIBUTES, PF_R, 0, 0, 0, 0, 0, 1);
        ph += 56;
    }

    // PT_LOAD (RO)
    write_phdr_at(
        &mut elf, ph, PT_LOAD, PF_R, 0, base_addr, base_addr, ro_seg_end, ro_seg_end, PAGE_SIZE,
    );
    ph += 56;
    // PT_LOAD (text)
    write_phdr_at(
        &mut elf,
        ph,
        PT_LOAD,
        PF_R | PF_X,
        text_page_offset,
        text_page_addr,
        text_page_addr,
        text_total_size,
        text_total_size,
        PAGE_SIZE,
    );
    ph += 56;
    // PT_LOAD (rodata)
    write_phdr_at(
        &mut elf,
        ph,
        PT_LOAD,
        PF_R,
        rodata_page_offset,
        rodata_page_addr,
        rodata_page_addr,
        rodata_total_size,
        rodata_total_size,
        PAGE_SIZE,
    );
    ph += 56;
    // PT_LOAD (RW)
    let rw_filesz = offset - rw_page_offset;
    let rw_memsz = if bss_size > 0 {
        (bss_addr + bss_size) - rw_page_addr
    } else {
        rw_filesz
    };
    write_phdr_at(
        &mut elf,
        ph,
        PT_LOAD,
        PF_R | PF_W,
        rw_page_offset,
        rw_page_addr,
        rw_page_addr,
        rw_filesz,
        rw_memsz,
        PAGE_SIZE,
    );
    ph += 56;
    // PT_DYNAMIC
    write_phdr_at(
        &mut elf,
        ph,
        PT_DYNAMIC,
        PF_R | PF_W,
        dynamic_offset,
        dynamic_addr,
        dynamic_addr,
        dynamic_size,
        dynamic_size,
        8,
    );
    ph += 56;
    // PT_NOTE
    for group in &note_groups {
        let (first, last) = (group[0], group[group.len() - 1]);
        let vaddr = merged_sections[first].vaddr;
        let size = merged_sections[last].vaddr + merged_sections[last].data.len() as u64 - vaddr;
        write_phdr_at(
            &mut elf,
            ph,
            PT_NOTE,
            PF_R,
            vaddr - base_addr,
            vaddr,
            vaddr,
            size,
            size,
            merged_sections[first].align,
        );
        ph += 56;
    }
    // PT_TLS (optional)
    if has_tls {
        write_phdr_at(
            &mut elf,
            ph,
            PT_TLS,
            PF_R,
            tls_file_offset,
            tls_vaddr,
            tls_vaddr,
            tls_file_size,
            tls_mem_size,
            tls_align,
        );
        ph += 56;
    }
    // PT_GNU_EH_FRAME (when there is unwind info)
    if let Some(hi) = eh_frame_hdr_idx {
        let (vaddr, size) = (
            merged_sections[hi].vaddr,
            merged_sections[hi].data.len() as u64,
        );
        write_phdr_at(
            &mut elf,
            ph,
            PT_GNU_EH_FRAME,
            PF_R,
            vaddr - base_addr,
            vaddr,
            vaddr,
            size,
            size,
            4,
        );
        ph += 56;
    }
    if let Some(flags) = gnu_stack {
        write_phdr_at(&mut elf, ph, PT_GNU_STACK, flags, 0, 0, 0, 0, 0, 0x10);
        ph += 56;
    }
    // PT_GNU_RELRO
    {
        let relro_start_offset = rw_page_offset;
        let relro_start_addr = rw_page_addr;
        // The layout closes the [arrays, .dynamic, .got] group at the page
        // boundary (every writable tail starts there) — exactly bfd/lld's
        // PT_GNU_RELRO right-sizing. memsz reaches the page edge, so glibc's
        // round-down mprotect covers the whole region.
        let relro_end = if got_size > 0 {
            align_up(got_vaddr + got_size, PAGE_SIZE)
        } else {
            align_up(dynamic_addr + dynamic_size, PAGE_SIZE)
        };
        let relro_filesz = relro_end - relro_start_addr;
        let relro_memsz = relro_filesz;
        write_phdr_at(
            &mut elf,
            ph,
            PT_GNU_RELRO,
            PF_R,
            relro_start_offset,
            relro_start_addr,
            relro_start_addr,
            relro_filesz,
            relro_memsz,
            1,
        );
        ph += 56;
    }
    // Every counted header was written, and nothing past the table.
    debug_assert_eq!(Some(ph as u64), phdr_count.checked_mul(56).map(|n| n + 64));
    // Write .gnu.hash
    {
        let gh = gnu_hash_offset as usize;
        elf[gh..gh + 4].copy_from_slice(&gnu_hash_nbuckets.to_le_bytes());
        elf[gh + 4..gh + 8].copy_from_slice(&(gnu_hash_symoffset as u32).to_le_bytes());
        elf[gh + 8..gh + 12].copy_from_slice(&gnu_hash_bloom_size.to_le_bytes());
        elf[gh + 12..gh + 16].copy_from_slice(&gnu_hash_bloom_shift.to_le_bytes());
        let bloom_off = gh + 16;
        for (i, &w) in bloom_words.iter().enumerate() {
            elf[bloom_off + i * 8..bloom_off + i * 8 + 8].copy_from_slice(&w.to_le_bytes());
        }
        let buckets_off = bloom_off + (gnu_hash_bloom_size as usize * 8);
        for (bi, &b) in gnu_hash_buckets.iter().enumerate() {
            let off_b = buckets_off + bi * 4;
            elf[off_b..off_b + 4].copy_from_slice(&b.to_le_bytes());
        }
        let chains_off = buckets_off + (gnu_hash_nbuckets as usize * 4);
        for (ci, &c) in gnu_hash_chains.iter().enumerate() {
            let off_c = chains_off + ci * 4;
            elf[off_c..off_c + 4].copy_from_slice(&c.to_le_bytes());
        }
    }

    // Write .dynstr
    {
        let db = dynstr.as_bytes();
        let start = dynstr_offset as usize;
        if start + db.len() <= elf.len() {
            elf[start..start + db.len()].copy_from_slice(db);
        }
    }

    // Write .gnu.version (final, hash-sorted dynsym order) and .gnu.version_r.
    if !verneed_plan.is_empty() {
        let mut vs = versym_offset as usize + 2; // null symbol: VER_NDX_LOCAL
        for name in &dyn_sym_names {
            let idx = match global_syms.get(name) {
                Some(g) if g.defined => linker_common::symver::VER_NDX_GLOBAL,
                _ => match shared_lib_syms.provider_of(name) {
                    Some(lib) => verneed_plan
                        .index_of(lib, shared_lib_syms.import_version(name).map(|v| v.1)),
                    None => 0, // unresolved weak reference: VER_NDX_LOCAL, as bfd
                },
            };
            elf[vs..vs + 2].copy_from_slice(&idx.to_le_bytes());
            vs += 2;
        }
        let vo = verneed_offset as usize;
        elf[vo..vo + verneed_data.len()].copy_from_slice(&verneed_data);
    }

    // Write section data
    for ms in merged_sections.iter() {
        if ms.sh_type == SHT_NOBITS || ms.data.is_empty() || ms.vaddr == 0 {
            continue;
        }
        if ms.name == ".riscv.attributes" {
            continue;
        }
        let file_off = (ms.vaddr - base_addr) as usize;
        if file_off + ms.data.len() <= elf.len() {
            elf[file_off..file_off + ms.data.len()].copy_from_slice(&ms.data);
        }
    }

    // Build PLT stubs and GOT.PLT
    let mut plt_sym_addrs: FxHashMap<String, u64> = FxHashMap::default();
    if !plt_symbols.is_empty() {
        let plt0_addr = plt_vaddr;
        for i in 0..plt_symbols.len() {
            let off = got_plt_offset as usize + (2 + i) * 8;
            if off + 8 <= elf.len() {
                elf[off..off + 8].copy_from_slice(&plt0_addr.to_le_bytes());
            }
        }

        // PLT[0] header
        let got_plt_rel = got_plt_vaddr as i64 - plt0_addr as i64;
        let hi = ((got_plt_rel + 0x800) >> 12) as u32;
        let lo = (got_plt_rel & 0xFFF) as u32;
        let po = plt_offset as usize;

        let insn0 = 0x00000397u32 | (hi << 12);
        elf[po..po + 4].copy_from_slice(&insn0.to_le_bytes());
        let insn1 = 0x41c30333u32;
        elf[po + 4..po + 8].copy_from_slice(&insn1.to_le_bytes());
        let insn2 = 0x0003be03u32 | (lo << 20);
        elf[po + 8..po + 12].copy_from_slice(&insn2.to_le_bytes());
        let neg_hdr = (-((plt_header_size as i32) + 12)) as u32;
        let insn3 = 0x00030313u32 | ((neg_hdr & 0xFFF) << 20);
        elf[po + 12..po + 16].copy_from_slice(&insn3.to_le_bytes());
        let insn4 = 0x00038293u32 | (lo << 20);
        elf[po + 16..po + 20].copy_from_slice(&insn4.to_le_bytes());
        let insn5 = 0x00135313u32;
        elf[po + 20..po + 24].copy_from_slice(&insn5.to_le_bytes());
        let insn6 = 0x0082b283u32;
        elf[po + 24..po + 28].copy_from_slice(&insn6.to_le_bytes());
        let insn7 = 0x000e0067u32;
        elf[po + 28..po + 32].copy_from_slice(&insn7.to_le_bytes());

        // PLT entries
        for (i, name) in plt_symbols.iter().enumerate() {
            let entry_file_off =
                plt_offset as usize + plt_header_size as usize + i * plt_entry_size as usize;
            let entry_addr = plt_vaddr + plt_header_size + i as u64 * plt_entry_size;
            let got_entry_addr = got_plt_vaddr + (2 + i) as u64 * 8;

            plt_sym_addrs.insert(name.clone(), entry_addr);

            let rel = got_entry_addr as i64 - entry_addr as i64;
            let hi = ((rel + 0x800) >> 12) as u32;
            let lo = (rel & 0xFFF) as u32;

            let insn0 = 0x00000e17u32 | (hi << 12);
            elf[entry_file_off..entry_file_off + 4].copy_from_slice(&insn0.to_le_bytes());
            let insn1 = 0x000e3e03u32 | (lo << 20);
            elf[entry_file_off + 4..entry_file_off + 8].copy_from_slice(&insn1.to_le_bytes());
            let insn2 = 0x000e0367u32;
            elf[entry_file_off + 8..entry_file_off + 12].copy_from_slice(&insn2.to_le_bytes());
            let insn3 = 0x00000013u32;
            elf[entry_file_off + 12..entry_file_off + 16].copy_from_slice(&insn3.to_le_bytes());
        }
    }

    // ── Apply relocations and collect R_RISCV_RELATIVE entries ──────
    let mut rela_dyn_entries: Vec<(u64, u64)> = Vec::new();
    let mut glob_dat_entries: Vec<(u64, String, i64)> = Vec::new();

    // What each GOT slot holds, statically or by the loader. A symbol
    // another module may preempt (default visibility, or undefined) is
    // relocated by name; anything else is resolved here, its TLS slots
    // against this module (symbol 0): the module id by DTPMOD64, the TP
    // offset by TPREL64 with the template offset as addend, and the DTPREL
    // word statically, biased by `TLS_DTV_OFFSET`.
    let mut tls_dyn_entries: Vec<(u64, Option<String>, u64, i64)> = Vec::new();
    let mut got_words: Vec<(u64, u64)> = Vec::new();
    for (key, kind, off) in got.entries() {
        let gea = got_vaddr + off;
        let (preemptible, value, absolute) = if let Some(gsym) = global_syms.get(key) {
            // A definition outside every merged section is absolute
            // (SHN_ABS): the loader must not add the load base to it.
            (
                gsym.visibility == STV_DEFAULT,
                gsym.defined.then_some(gsym.value),
                gsym.defined && gsym.section_idx.is_none(),
            )
        } else if let Some(&(oi, si, addend)) = local_got_sym_info.get(key) {
            let v = local_sym_vaddrs[oi][si].wrapping_add(addend as u64);
            (
                false,
                Some(v),
                input_objs[oi].1.symbols[si].shndx == SHN_ABS,
            )
        } else {
            return Err(format!("missing RISC-V GOT symbol '{}'", key));
        };
        let name = || Some(key.to_string());
        match kind {
            GotKind::Addr if preemptible => glob_dat_entries.push((gea, key.to_string(), 0)),
            GotKind::Addr => {
                // An unresolved non-preemptible weak reference stays 0.
                if let Some(v) = value {
                    if !absolute {
                        rela_dyn_entries.push((gea, v));
                    }
                    got_words.push((off, v));
                }
            }
            GotKind::TlsIe if preemptible => {
                tls_dyn_entries.push((gea, name(), R_RISCV_TLS_TPREL64, 0));
            }
            GotKind::TlsIe => {
                let tp = value.unwrap_or(tls_vaddr).wrapping_sub(tls_vaddr);
                tls_dyn_entries.push((gea, None, R_RISCV_TLS_TPREL64, tp as i64));
            }
            GotKind::TlsGd if preemptible => {
                tls_dyn_entries.push((gea, name(), R_RISCV_TLS_DTPMOD64, 0));
                tls_dyn_entries.push((gea + 8, name(), R_RISCV_TLS_DTPREL64, 0));
            }
            GotKind::TlsGd => {
                tls_dyn_entries.push((gea, None, R_RISCV_TLS_DTPMOD64, 0));
                let dtprel = value
                    .unwrap_or(tls_vaddr)
                    .wrapping_sub(tls_vaddr)
                    .wrapping_sub(TLS_DTV_OFFSET);
                got_words.push((off + 8, dtprel));
            }
        }
    }

    // Apply relocations with RELATIVE collection
    let empty_relax = FxHashMap::default();
    let empty_nop = FxHashSet::default();
    let ctx = reloc::RelocContext {
        symbolic,
        sec_mapping,
        section_vaddrs: &section_vaddrs,
        local_sym_vaddrs: &local_sym_vaddrs,
        global_syms,
        got_vaddr,
        got,
        got_plt_vaddr: 0,
        tls_vaddr,
        gd_tls_relax_info: &empty_relax,
        gd_tls_call_nop: &empty_nop,
        collect_relatives: true,
        executable: false,
        plt_sym_addrs: &plt_sym_addrs,
        gp: global_syms
            .get("__global_pointer$")
            .filter(|g| g.defined)
            .map_or(0, |g| g.value),
    };
    let reloc_result = reloc::apply_relocations(input_objs, merged_sections, &ctx)?;
    rela_dyn_entries.extend(reloc_result.relative_entries);
    glob_dat_entries.extend(reloc_result.symbol_entries);

    // The binary-search table over the relocated `.eh_frame`.
    if let (Some(hi), Some(&ef)) = (eh_frame_hdr_idx, merged_map.get(".eh_frame")) {
        let mut slot = std::mem::take(&mut merged_sections[hi].data);
        eh_frame.write_hdr(
            &mut slot,
            &merged_sections[ef].data,
            merged_sections[ef].vaddr,
            merged_sections[hi].vaddr,
        )?;
        merged_sections[hi].data = slot;
    }

    // Write updated section data back to elf buffer
    for ms in merged_sections.iter() {
        if ms.sh_type == SHT_NOBITS || ms.data.is_empty() || ms.vaddr == 0 {
            continue;
        }
        if ms.name == ".riscv.attributes" {
            continue;
        }
        let file_off = (ms.vaddr - base_addr) as usize;
        if file_off + ms.data.len() <= elf.len() {
            elf[file_off..file_off + ms.data.len()].copy_from_slice(&ms.data);
        }
    }

    // Emit the GOT once, after input section writes. Local GOT keys are
    // synthetic bookkeeping names and MUST NOT become dynamic symbol names.
    for &(off, value) in &got_words {
        let at = (got_offset + off) as usize;
        elf[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }

    // Write .rela.dyn entries
    let relative_count = rela_dyn_entries.len();
    let actual_rela_count = relative_count + glob_dat_entries.len() + tls_dyn_entries.len();
    let rela_dyn_size = actual_rela_count as u64 * 24;
    {
        let mut rd = rela_dyn_offset as usize;
        for &(rel_offset, rel_addend) in &rela_dyn_entries {
            if rd + 24 <= elf.len() {
                elf[rd..rd + 8].copy_from_slice(&rel_offset.to_le_bytes());
                elf[rd + 8..rd + 16].copy_from_slice(&R_RISCV_RELATIVE.to_le_bytes());
                elf[rd + 16..rd + 24].copy_from_slice(&rel_addend.to_le_bytes());
                rd += 24;
            }
        }
        for (rel_offset, sym_name, addend) in &glob_dat_entries {
            let si = dyn_sym_indices
                .get(sym_name.as_str())
                .copied()
                .ok_or_else(|| {
                    format!(
                        "missing dynamic symbol for RISC-V relocation: '{}'",
                        sym_name
                    )
                })?;
            if rd + 24 <= elf.len() {
                elf[rd..rd + 8].copy_from_slice(&rel_offset.to_le_bytes());
                elf[rd + 8..rd + 16]
                    .copy_from_slice(&((si << 32) | u64::from(R_RISCV_64)).to_le_bytes());
                elf[rd + 16..rd + 24].copy_from_slice(&addend.to_le_bytes());
                rd += 24;
            }
        }
        for (rel_offset, sym_name, r_type, addend) in &tls_dyn_entries {
            let si = match sym_name {
                Some(n) => dyn_sym_indices
                    .get(n.as_str())
                    .copied()
                    .ok_or_else(|| format!("missing dynamic symbol for RISC-V TLS slot: '{n}'"))?,
                None => 0,
            };
            if rd + 24 <= elf.len() {
                elf[rd..rd + 8].copy_from_slice(&rel_offset.to_le_bytes());
                elf[rd + 8..rd + 16].copy_from_slice(&((si << 32) | r_type).to_le_bytes());
                elf[rd + 16..rd + 24].copy_from_slice(&addend.to_le_bytes());
                rd += 24;
            }
        }
    }

    // Write .rela.plt entries
    if !plt_symbols.is_empty() {
        let mut rp = rela_plt_offset as usize;
        for (i, name) in plt_symbols.iter().enumerate() {
            let got_entry_addr = got_plt_vaddr + (2 + i) as u64 * 8;
            let si = dyn_sym_indices
                .get(name.as_str())
                .copied()
                .ok_or_else(|| format!("missing dynamic RISC-V PLT symbol '{}'", name))?;
            let r_info = (si << 32) | R_RISCV_JUMP_SLOT;
            if rp + 24 <= elf.len() {
                elf[rp..rp + 8].copy_from_slice(&got_entry_addr.to_le_bytes());
                elf[rp + 8..rp + 16].copy_from_slice(&r_info.to_le_bytes());
                elf[rp + 16..rp + 24].copy_from_slice(&0i64.to_le_bytes());
                rp += 24;
            }
        }
    }

    // Write .dynamic section
    {
        let mut dd = dynamic_offset as usize;
        for lib in needed_sonames {
            let so = dynstr.get_offset(lib) as u64;
            elf[dd..dd + 8].copy_from_slice(&(DT_NEEDED as u64).to_le_bytes());
            elf[dd + 8..dd + 16].copy_from_slice(&so.to_le_bytes());
            dd += 16;
        }
        if let Some(ref sn) = soname {
            let so = dynstr.get_offset(sn) as u64;
            elf[dd..dd + 8].copy_from_slice(&DT_SONAME.to_le_bytes());
            elf[dd + 8..dd + 16].copy_from_slice(&so.to_le_bytes());
            dd += 16;
        }
        if let Some((tag, path)) = rpath {
            let off = dynstr.get_offset(path) as u64;
            elf[dd..dd + 8].copy_from_slice(&tag.to_le_bytes());
            elf[dd + 8..dd + 16].copy_from_slice(&off.to_le_bytes());
            dd += 16;
        }
        // `-Bsymbolic` (not `-Bsymbolic-functions`), as GNU ld marks it:
        // DT_SYMBOLIC, and DF_SYMBOLIC in DT_FLAGS with new dtags.
        const DT_SYMBOLIC: u64 = 16;
        const DT_FLAGS: u64 = 30;
        let symbolic_tags = [
            (dt_symbolic, DT_SYMBOLIC, 0),
            (dt_flags, DT_FLAGS, linker_common::dyn_flags::DF_SYMBOLIC),
        ];
        for (_, tag, val) in symbolic_tags.into_iter().filter(|&(on, _, _)| on) {
            elf[dd..dd + 8].copy_from_slice(&tag.to_le_bytes());
            elf[dd + 8..dd + 16].copy_from_slice(&val.to_le_bytes());
            dd += 16;
        }
        let dyn_entries: Vec<(u64, u64)> = vec![
            (DT_STRTAB as u64, dynstr_addr),
            (DT_SYMTAB as u64, dynsym_addr),
            (DT_STRSZ as u64, dynstr_size),
            (DT_SYMENT as u64, 24),
            (DT_RELA as u64, rela_dyn_addr),
            (DT_RELASZ as u64, rela_dyn_size),
            (DT_RELAENT as u64, 24),
            (DT_RELACOUNT, relative_count as u64),
            (DT_GNU_HASH as u64, gnu_hash_addr),
        ];
        let mut dyn_entries = dyn_entries;
        if !verneed_plan.is_empty() {
            dyn_entries.push((DT_VERSYM as u64, base_addr + versym_offset));
            dyn_entries.push((DT_VERNEED as u64, base_addr + verneed_offset));
            dyn_entries.push((DT_VERNEEDNUM as u64, verneed_plan.file_count()));
        }
        for (tag, val) in dyn_entries {
            elf[dd..dd + 8].copy_from_slice(&tag.to_le_bytes());
            elf[dd + 8..dd + 16].copy_from_slice(&val.to_le_bytes());
            dd += 16;
        }
        if has_init_array {
            elf[dd..dd + 8].copy_from_slice(&(DT_INIT_ARRAY as u64).to_le_bytes());
            elf[dd + 8..dd + 16].copy_from_slice(&init_array_addr.to_le_bytes());
            dd += 16;
            elf[dd..dd + 8].copy_from_slice(&(DT_INIT_ARRAYSZ as u64).to_le_bytes());
            elf[dd + 8..dd + 16].copy_from_slice(&init_array_size.to_le_bytes());
            dd += 16;
        }
        if has_fini_array {
            elf[dd..dd + 8].copy_from_slice(&(DT_FINI_ARRAY as u64).to_le_bytes());
            elf[dd + 8..dd + 16].copy_from_slice(&fini_array_addr.to_le_bytes());
            dd += 16;
            elf[dd..dd + 8].copy_from_slice(&(DT_FINI_ARRAYSZ as u64).to_le_bytes());
            elf[dd + 8..dd + 16].copy_from_slice(&fini_array_size.to_le_bytes());
            dd += 16;
        }
        // PLT-related dynamic entries
        if !plt_symbols.is_empty() {
            const DT_PLTGOT_TAG: u64 = 3;
            const DT_PLTRELSZ_TAG: u64 = 2;
            const DT_PLTREL_TAG: u64 = 20;
            const DT_JMPREL_TAG: u64 = 23;
            let plt_dyn_entries: Vec<(u64, u64)> = vec![
                (DT_PLTGOT_TAG, got_plt_vaddr),
                (DT_PLTRELSZ_TAG, rela_plt_size),
                (DT_PLTREL_TAG, 7),
                (DT_JMPREL_TAG, rela_plt_addr),
            ];
            for (tag, val) in plt_dyn_entries {
                elf[dd..dd + 8].copy_from_slice(&tag.to_le_bytes());
                elf[dd + 8..dd + 16].copy_from_slice(&val.to_le_bytes());
                dd += 16;
            }
        }
        // DT_NULL terminator
        elf[dd..dd + 8].copy_from_slice(&(DT_NULL as u64).to_le_bytes());
        elf[dd + 8..dd + 16].copy_from_slice(&0u64.to_le_bytes());
    }

    // `.riscv.attributes` (non-loadable; PT_RISCV_ATTRIBUTES names it),
    // DWARF, then the section-header table and `.symtab`.
    let mut attr_file_offset = 0u64;
    let mut attr_size = 0u64;
    if let Some(ms) = merged_sections
        .iter()
        .find(|ms| ms.name == ".riscv.attributes")
    {
        attr_file_offset = elf.len() as u64;
        attr_size = ms.data.len() as u64;
        elf.extend_from_slice(&ms.data);
    }
    let syms = debug::Symbols {
        input_objs,
        sec_mapping,
        section_vaddrs: &section_vaddrs,
        local_sym_vaddrs: &local_sym_vaddrs,
        global_syms,
    };
    debug::write_debug_sections(&mut elf, debug_sections, &syms)?;
    // Offsets equal addresses in this layout (base 0).
    let mut specs = debug::merged_headers(merged_sections, &section_vaddrs, &section_vaddrs);
    specs.extend(shdr::dynamic_headers(&shdr::DynamicSections {
        gnu_hash: (gnu_hash_addr, gnu_hash_offset, gnu_hash_size),
        dynsym: (dynsym_addr, dynsym_offset, dynsym_size),
        dynstr: (dynstr_addr, dynstr_offset, dynstr_size),
        gnu_version: (base_addr + versym_offset, versym_offset, versym_size),
        gnu_version_r: (
            base_addr + verneed_offset,
            verneed_offset,
            verneed_data.len() as u64,
        ),
        verneed_count: verneed_plan.file_count() as u32,
        rela_dyn: (rela_dyn_addr, rela_dyn_offset, rela_dyn_size),
        rela_plt: (rela_plt_addr, rela_plt_offset, rela_plt_size),
        plt: (plt_vaddr, plt_offset, plt_size),
        plt_entsize: plt_entry_size,
        dynamic: (dynamic_addr, dynamic_offset, dynamic_size),
        got: (got_vaddr, got_offset, got_size),
        got_plt: (got_plt_vaddr, got_plt_offset, got_plt_size),
        ..Default::default()
    }));
    specs.push(ShdrSpec::new(
        ".riscv.attributes",
        SHT_RISCV_ATTRIBUTES,
        0,
        0,
        attr_file_offset,
        attr_size,
    ));
    specs.extend(debug_sections.headers());
    let headers = shdr::order_headers(specs);
    // Write .dynsym now that the header order is final: `st_shndx` names
    // the section header holding each definition, and a TLS symbol's
    // `st_value` is its offset in the TLS template (gABI; the dynamic
    // loader adds it to the module's TLS block -- an address there put
    // every importer's TLS access out of the block).
    {
        let mut ds = dynsym_offset as usize + 24;
        for name in &dyn_sym_names {
            let no = dynstr.get_offset(name) as u32;
            elf[ds..ds + 4].copy_from_slice(&no.to_le_bytes());
            if let Some(gsym) = global_syms.get(name) {
                if gsym.defined {
                    let info = (gsym.binding << 4) | gsym.sym_type;
                    elf[ds + 4] = info;
                    elf[ds + 5] = gsym.visibility;
                    let tls = gsym.sym_type == STT_TLS;
                    let section = gsym
                        .section_idx
                        .map(|si| merged_sections[si].name.as_str())
                        .filter(|n| shdr::header_index(&headers, n).is_some())
                        .map(str::to_string)
                        .map_or_else(
                            || shdr::section_of(&headers, gsym.value, tls),
                            shdr::SymSection::Named,
                        );
                    let shndx = match section {
                        shdr::SymSection::Named(n) => {
                            shdr::header_index(&headers, &n).unwrap_or(SHN_ABS)
                        }
                        shdr::SymSection::Abs => SHN_ABS,
                    };
                    let value = if tls {
                        gsym.value - tls_vaddr
                    } else {
                        gsym.value
                    };
                    elf[ds + 6..ds + 8].copy_from_slice(&shndx.to_le_bytes());
                    elf[ds + 8..ds + 16].copy_from_slice(&value.to_le_bytes());
                    elf[ds + 16..ds + 24].copy_from_slice(&gsym.size.to_le_bytes());
                } else {
                    let bind = gsym.binding;
                    let stype = gsym.sym_type;
                    elf[ds + 4] = (bind << 4) | stype;
                    elf[ds + 5] = gsym.visibility;
                    elf[ds + 6..ds + 8].copy_from_slice(&0u16.to_le_bytes());
                    elf[ds + 8..ds + 16].copy_from_slice(&0u64.to_le_bytes());
                    elf[ds + 16..ds + 24].copy_from_slice(&0u64.to_le_bytes());
                }
            } else {
                elf[ds + 4] = (STB_GLOBAL << 4) | STT_FUNC;
                elf[ds + 5] = 0;
                elf[ds + 6..ds + 8].copy_from_slice(&0u16.to_le_bytes());
                elf[ds + 8..ds + 16].copy_from_slice(&0u64.to_le_bytes());
                elf[ds + 16..ds + 24].copy_from_slice(&0u64.to_le_bytes());
            }
            ds += 24;
        }
    }

    let symtab =
        keep_symtab.then(|| debug::symtab(&syms, &headers, discard_all, discard_temporary));
    shdr::append_section_headers(&mut elf, &headers, symtab.as_deref())?;

    // Update PT_RISCV_ATTRIBUTES phdr if present
    if has_riscv_attrs && attr_size > 0 {
        let mut ph_off = 64;
        for _ in 0..phdr_count {
            let p_type = u32::from_le_bytes(elf[ph_off..ph_off + 4].try_into().unwrap());
            if p_type == PT_RISCV_ATTRIBUTES {
                elf[ph_off + 8..ph_off + 16].copy_from_slice(&attr_file_offset.to_le_bytes());
                elf[ph_off + 16..ph_off + 24].copy_from_slice(&0u64.to_le_bytes());
                elf[ph_off + 24..ph_off + 32].copy_from_slice(&0u64.to_le_bytes());
                elf[ph_off + 32..ph_off + 40].copy_from_slice(&attr_size.to_le_bytes());
                elf[ph_off + 40..ph_off + 48].copy_from_slice(&0u64.to_le_bytes());
                break;
            }
            ph_off += 56;
        }
    }

    // The build id hashes the finished image, as GNU ld's does.
    if let Some(bi) = build_id_idx.filter(|_| build_id.is_enabled()) {
        let ms = &merged_sections[bi];
        // The section is exactly the synthetic note: input notes are discarded.
        let note = ms.vaddr - base_addr;
        if !linker_common::build_id::patch_output_build_id_styled(&mut elf, Some(note), build_id) {
            return Err("internal error: the build-id note is outside the image".into());
        }
    }

    // Write output
    std::fs::write(output_path, &elf)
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
    use super::*;
    use crate::backend::elf::{STV_HIDDEN, STV_PROTECTED};
    use crate::backend::linker_common::Symbolic;

    fn sym(defined: bool, binding: u8, visibility: u8, sym_type: u8) -> GlobalSym {
        GlobalSym {
            value: 0,
            size: 0,
            binding,
            sym_type,
            visibility,
            defined,
            needs_plt: false,
            plt_idx: 0,
            section_idx: None,
            absolute: false,
            placeholder: false,
        }
    }

    #[test]
    fn preemptible_definitions_and_imports_call_through_the_plt() {
        let import = sym(false, STB_GLOBAL, STV_DEFAULT, STT_FUNC);
        let own = sym(true, STB_GLOBAL, STV_DEFAULT, STT_FUNC);
        assert!(needs_shared_plt(&import, Symbolic::None));
        assert!(needs_shared_plt(&own, Symbolic::None));
        // -Bsymbolic binds the library's own definitions, never imports.
        assert!(!needs_shared_plt(&own, Symbolic::All));
        assert!(!needs_shared_plt(&own, Symbolic::Functions));
        assert!(needs_shared_plt(&import, Symbolic::All));
    }

    #[test]
    fn local_binding_definitions_and_hidden_symbols_call_directly() {
        let protected = sym(true, STB_GLOBAL, STV_PROTECTED, STT_FUNC);
        let hidden_weak_undef = sym(false, STB_WEAK, STV_HIDDEN, STT_FUNC);
        // -Bsymbolic-functions binds functions only; a data object stays
        // preemptible.
        let object = sym(true, STB_GLOBAL, STV_DEFAULT, STT_OBJECT);
        assert!(!needs_shared_plt(&protected, Symbolic::None));
        assert!(!needs_shared_plt(&hidden_weak_undef, Symbolic::None));
        assert!(needs_shared_plt(&object, Symbolic::Functions));
    }

    #[test]
    fn relaxed_call_forms_keep_their_plt_entry() {
        for t in [
            R_RISCV_CALL,
            R_RISCV_CALL_PLT,
            R_RISCV_JAL,
            R_RISCV_RVC_JUMP,
        ] {
            assert!(is_plt_call(t), "{t}");
        }
        assert!(!is_plt_call(R_RISCV_64));
    }
}
