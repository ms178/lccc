//! Shared library (.so) symbol parsing.
//!
//! Extracts dynamic symbols from shared libraries by reading `.dynsym` via section
//! headers, or falling back to program headers (`PT_DYNAMIC`) for stripped libraries.
//! Also provides SONAME extraction via `parse_soname()`.

use super::types::DynSymbol;
use crate::backend::elf::{
    DT_GNU_HASH, DT_NULL, DT_SONAME, DT_STRSZ, DT_STRTAB, DT_SYMTAB, DT_VERSYM, ELF_MAGIC,
    ELFCLASS64, ELFDATA2LSB, ET_DYN, PF_X, PT_DYNAMIC, PT_LOAD, SHN_UNDEF, SHT_DYNAMIC, SHT_DYNSYM,
    SHT_GNU_VERDEF, SHT_GNU_VERSYM, read_cstr, read_i64, read_u16, read_u32, read_u64, slice_at,
    table_entry,
};

/// LOAD segments of a 64-bit library: `(p_vaddr, p_vaddr + p_memsz, is_exec)`.
/// Used to place each export in code vs data without section headers.
fn load_segments(
    data: &[u8],
    e_phoff: usize,
    e_phentsize: usize,
    e_phnum: usize,
) -> Vec<(u64, u64, bool)> {
    let mut segs = Vec::new();
    for i in 0..e_phnum {
        if e_phentsize < 56 || table_entry(data, e_phoff, i, e_phentsize).is_none() {
            break;
        }
        let ph = e_phoff + i * e_phentsize;
        if read_u32(data, ph) != PT_LOAD {
            continue;
        }
        let vaddr = read_u64(data, ph + 16);
        let memsz = read_u64(data, ph + 40);
        let flags = read_u32(data, ph + 4);
        segs.push((vaddr, vaddr.saturating_add(memsz), flags & PF_X != 0));
    }
    segs
}

/// True when `vaddr` falls inside an executable LOAD segment. An address in
/// no segment (a degenerate library) reports false: data is the safe
/// default (a stray COPY of unknown bytes reads zeros, while a stray PLT
/// on data hands out a code address for a data read).
fn addr_in_exec_segment(segs: &[(u64, u64, bool)], vaddr: u64) -> bool {
    segs.iter()
        .any(|&(lo, hi, exec)| exec && vaddr >= lo && vaddr < hi)
}

/// Extract dynamic symbols from a shared library (.so) file.
///
/// Reads the .dynsym section to find exported symbols. Used by x86 and RISC-V
/// linkers for dynamic linking resolution.
pub fn parse_shared_library_symbols(data: &[u8], lib_name: &str) -> Result<Vec<DynSymbol>, String> {
    if data.len() < 64 {
        return Err(format!("{}: file too small for ELF header", lib_name));
    }
    if data[0..4] != ELF_MAGIC {
        return Err(format!("{}: not an ELF file", lib_name));
    }
    if data[4] != ELFCLASS64 || data[5] != ELFDATA2LSB {
        return Err(format!("{}: not 64-bit little-endian ELF", lib_name));
    }

    let e_type = read_u16(data, 16);
    if e_type != ET_DYN {
        return Err(format!(
            "{}: not a shared library (type={})",
            lib_name, e_type
        ));
    }

    let e_shoff = read_u64(data, 40) as usize;
    let e_shentsize = read_u16(data, 58) as usize;
    let e_shnum = read_u16(data, 60) as usize;

    // Try section headers first (the standard approach)
    if e_shoff != 0 && e_shnum != 0 {
        let mut sections = Vec::with_capacity(e_shnum);
        for i in 0..e_shnum {
            // Overflow-safe table indexing (e_shoff is u64, i * e_shentsize
            // can overflow); a wrapped range must not read out of bounds.
            if e_shentsize < 64 || table_entry(data, e_shoff, i, e_shentsize).is_none() {
                break;
            }
            let off = e_shoff + i * e_shentsize;
            sections.push((
                read_u32(data, off + 4),  // sh_type
                read_u64(data, off + 24), // offset
                read_u64(data, off + 32), // size
                read_u32(data, off + 40), // link
            ));
        }

        // Locate .gnu.version (SHT_GNU_VERSYM) and .gnu.verdef (SHT_GNU_VERDEF) sections
        let mut versym_shdr: Option<(usize, usize)> = None; // (offset, size)
        let mut verdef_shdr: Option<(usize, usize, usize)> = None; // (offset, size, link)
        for &(sh_type, offset, size, link) in &sections {
            if sh_type == SHT_GNU_VERSYM {
                versym_shdr = Some((offset as usize, size as usize));
            } else if sh_type == SHT_GNU_VERDEF {
                verdef_shdr = Some((offset as usize, size as usize, link as usize));
            }
        }

        // Parse version definitions to build index -> version string mapping
        let mut ver_names: crate::common::fx_hash::FxHashMap<u16, String> =
            crate::common::fx_hash::FxHashMap::default();
        if let Some((vd_off, vd_size, vd_link)) = verdef_shdr {
            // Get the string table for verdef (typically the dynstr)
            let vd_strtab = if vd_link < sections.len() {
                let (_, s_off, s_sz, _) = sections[vd_link];
                let s_off = s_off as usize;
                let s_sz = s_sz as usize;
                slice_at(data, s_off, s_sz).unwrap_or(&[])
            } else {
                &[] as &[u8]
            };

            let mut pos = vd_off;
            // Saturating: a bogus vd_size near u64::MAX must not wrap `end`.
            let end = vd_off.saturating_add(vd_size);
            while pos < end && slice_at(data, pos, 20).is_some() {
                let vd_ndx = read_u16(data, pos + 4);
                let vd_cnt = read_u16(data, pos + 6);
                let vd_aux = read_u32(data, pos + 12) as usize;
                let vd_next = read_u32(data, pos + 16) as usize;

                // First verdaux entry has the version name
                if vd_cnt > 0 {
                    let aux_pos = pos.saturating_add(vd_aux);
                    if slice_at(data, aux_pos, 8).is_some() {
                        let vda_name = read_u32(data, aux_pos) as usize;
                        if vda_name < vd_strtab.len() {
                            let name = read_cstr(vd_strtab, vda_name);
                            ver_names.insert(vd_ndx, name);
                        }
                    }
                }

                // vd_next == 0 terminates the chain; a wrapping add would
                // otherwise loop forever on malformed input.
                if vd_next == 0 {
                    break;
                }
                match pos.checked_add(vd_next) {
                    Some(p) => pos = p,
                    None => break,
                }
            }
        }

        // Find .dynsym and its string table
        for i in 0..sections.len() {
            let (sh_type, offset, size, link) = sections[i];
            if sh_type == SHT_DYNSYM {
                let strtab_idx = link as usize;
                if strtab_idx >= sections.len() {
                    continue;
                }
                let (_, str_off, str_size, _) = sections[strtab_idx];
                let str_off = str_off as usize;
                let str_size = str_size as usize;
                let Some(strtab) = slice_at(data, str_off, str_size) else {
                    continue;
                };

                let sym_off = offset as usize;
                let sym_size = size as usize;
                let Some(sym_data) = slice_at(data, sym_off, sym_size) else {
                    continue;
                };
                let sym_count = sym_data.len() / 24;

                let e_phoff = read_u64(data, 32) as usize;
                let e_phentsize = read_u16(data, 54) as usize;
                let e_phnum = read_u16(data, 56) as usize;
                let segs = load_segments(data, e_phoff, e_phentsize, e_phnum);
                // Exact bound, from the table this loop walks: without it the
                // vector reallocates ~log2(n) times and copies every entry
                // already parsed, for every library on the link line.
                let mut symbols = Vec::with_capacity(sym_count.saturating_sub(1));
                for j in 1..sym_count {
                    let off = j * 24;
                    if off + 24 > sym_data.len() {
                        break;
                    }
                    let name_idx = read_u32(sym_data, off) as usize;
                    let info = sym_data[off + 4];
                    let shndx = read_u16(sym_data, off + 6);
                    let value = read_u64(sym_data, off + 8);
                    let size = read_u64(sym_data, off + 16);

                    if shndx == SHN_UNDEF {
                        continue;
                    }

                    // Versioned exports include non-default (hidden) versions
                    // such as memcpy@GLIBC_2.2.5 alongside memcpy@@GLIBC_2.14.
                    // They are KEPT here (marked via is_default_ver); binding
                    // policy lives in the linker: unversioned references may
                    // only bind to the default version, while versioned
                    // references (name@VER) bind to the exact version.
                    let name = read_cstr(strtab, name_idx);
                    if name.is_empty() {
                        continue;
                    }

                    // Look up version for this symbol from .gnu.version table
                    let (version, is_default_ver) = if let Some((vs_off, _vs_size)) = versym_shdr {
                        let vs_entry = vs_off.saturating_add(j.saturating_mul(2));
                        if slice_at(data, vs_entry, 2).is_some() {
                            let raw_ver = read_u16(data, vs_entry);
                            let hidden = raw_ver & 0x8000 != 0;
                            let ver_idx = raw_ver & 0x7fff;
                            if ver_idx >= 2 {
                                (ver_names.get(&ver_idx).cloned(), !hidden)
                            } else {
                                (None, !hidden)
                            }
                        } else {
                            (None, true)
                        }
                    } else {
                        (None, true)
                    };

                    symbols.push(DynSymbol {
                        name,
                        info,
                        value,
                        size,
                        version,
                        is_default_ver,
                        in_exec_segment: addr_in_exec_segment(&segs, value),
                    });
                }
                return Ok(symbols);
            }
        }
    }

    // Fallback: use PT_DYNAMIC program header to find DT_SYMTAB/DT_STRTAB.
    // This handles shared libraries without section headers (e.g., our own
    // emitted .so files, or stripped libraries).
    parse_shared_library_symbols_from_phdrs(data, lib_name)
}

/// Parse dynamic symbols using program headers (PT_DYNAMIC) instead of section headers.
///
/// When a shared library has no section headers (e_shoff == 0), we can still find
/// the dynamic symbol table by:
/// 1. Locating PT_DYNAMIC in the program header table
/// 2. Reading DT_SYMTAB, DT_STRTAB, DT_STRSZ from the dynamic section
/// 3. Determining symtab size from DT_GNU_HASH (number of symbols) or by
///    scanning until we hit the strtab address
fn parse_shared_library_symbols_from_phdrs(
    data: &[u8],
    lib_name: &str,
) -> Result<Vec<DynSymbol>, String> {
    let e_phoff = read_u64(data, 32) as usize;
    let e_phentsize = read_u16(data, 54) as usize;
    let e_phnum = read_u16(data, 56) as usize;

    if e_phoff == 0 || e_phnum == 0 {
        return Err(format!(
            "{}: no program headers and no section headers",
            lib_name
        ));
    }

    // Find PT_DYNAMIC
    let mut dyn_offset = 0usize;
    let mut dyn_size = 0usize;
    for i in 0..e_phnum {
        if e_phentsize < 56 || table_entry(data, e_phoff, i, e_phentsize).is_none() {
            break;
        }
        let ph = e_phoff + i * e_phentsize;
        let p_type = read_u32(data, ph);
        if p_type == PT_DYNAMIC {
            dyn_offset = read_u64(data, ph + 8) as usize;
            dyn_size = read_u64(data, ph + 32) as usize;
            break;
        }
    }

    if dyn_offset == 0 {
        return Err(format!("{}: no PT_DYNAMIC segment found", lib_name));
    }

    // Read dynamic entries to find DT_SYMTAB, DT_STRTAB, DT_STRSZ, DT_GNU_HASH, DT_VERSYM
    let mut symtab_addr: u64 = 0;
    let mut strtab_addr: u64 = 0;
    let mut strsz: u64 = 0;
    let mut gnu_hash_addr: u64 = 0;
    let mut versym_addr: u64 = 0;

    let mut pos = dyn_offset;
    let dyn_end = dyn_offset.saturating_add(dyn_size);
    while pos.saturating_add(16) <= dyn_end && slice_at(data, pos, 16).is_some() {
        let tag = read_i64(data, pos);
        let val = read_u64(data, pos + 8);
        match tag {
            x if x == DT_NULL => break,
            x if x == DT_SYMTAB => symtab_addr = val,
            x if x == DT_STRTAB => strtab_addr = val,
            x if x == DT_STRSZ => strsz = val,
            x if x == DT_GNU_HASH => gnu_hash_addr = val,
            x if x == DT_VERSYM => versym_addr = val,
            _ => {}
        }
        pos += 16;
    }

    if symtab_addr == 0 || strtab_addr == 0 {
        return Err(format!(
            "{}: missing DT_SYMTAB or DT_STRTAB in dynamic section",
            lib_name
        ));
    }

    // For shared libraries with base address 0 (PIC), the DT_ values are
    // virtual addresses. We need to convert them to file offsets.
    // For our emitted .so files, vaddr == file offset (base_addr = 0 and
    // segments are identity-mapped). For system .so files loaded at higher
    // addresses, we'd need to use the PT_LOAD mappings. Since we primarily
    // need this for our own .so output, use identity mapping and also try
    // PT_LOAD-based translation.
    let symtab_file_offset = vaddr_to_file_offset(data, e_phoff, e_phentsize, e_phnum, symtab_addr);
    let strtab_file_offset = vaddr_to_file_offset(data, e_phoff, e_phentsize, e_phnum, strtab_addr);

    if strtab_file_offset + strsz as usize > data.len() {
        return Err(format!("{}: strtab extends beyond file", lib_name));
    }
    let strtab = &data[strtab_file_offset..strtab_file_offset + strsz as usize];

    // Determine number of dynamic symbols. We can get this from .gnu.hash
    // (the symoffset + number of hashed symbols), or by scanning symbols
    // until we reach the strtab address.
    let sym_count = if gnu_hash_addr != 0 {
        let gnu_hash_file_offset =
            vaddr_to_file_offset(data, e_phoff, e_phentsize, e_phnum, gnu_hash_addr);
        count_dynsyms_from_gnu_hash(data, gnu_hash_file_offset)
    } else {
        // Fallback: symtab ends where strtab begins (they're typically adjacent)
        let sym_size = if strtab_file_offset > symtab_file_offset {
            strtab_file_offset - symtab_file_offset
        } else {
            // Can't determine size; try a reasonable max
            1024 * 24
        };
        sym_size / 24
    };

    // Resolve versym file offset if DT_VERSYM was found
    let versym_file_offset = if versym_addr != 0 {
        vaddr_to_file_offset(data, e_phoff, e_phentsize, e_phnum, versym_addr)
    } else {
        0
    };

    let segs = load_segments(data, e_phoff, e_phentsize, e_phnum);
    // `sym_count` comes from `.gnu.hash` (or, without one, from the distance
    // to `.dynstr`). It is an upper bound, not a promise: the loop below stops
    // at the end of the file. Reserving it turns a log2(n)-deep realloc
    // cascade into one allocation.
    let mut symbols = Vec::with_capacity(sym_count.saturating_sub(1));
    for j in 1..sym_count {
        let off = symtab_file_offset + j * 24;
        if off + 24 > data.len() {
            break;
        }
        let name_idx = read_u32(data, off) as usize;
        let info = data[off + 4];
        let shndx = read_u16(data, off + 6);
        let value = read_u64(data, off + 8);
        let size = read_u64(data, off + 16);

        if shndx == SHN_UNDEF {
            continue;
        }

        // Versym: keep non-default (hidden) exports but mark them so the
        // linker only binds them to explicitly versioned references. The
        // phdr fallback has no verdef section, so the exact version name is
        // unknown (version: None) — such symbols stay unbindable, which is the
        // conservative choice for a stripped library.
        let mut is_default_ver = true;
        if versym_addr != 0 {
            let ver_entry = versym_file_offset + j * 2;
            if ver_entry + 2 <= data.len() {
                let raw_ver = read_u16(data, ver_entry);
                let hidden = raw_ver & 0x8000 != 0;
                is_default_ver = !hidden;
            }
        }

        let name = read_cstr(strtab, name_idx);
        if name.is_empty() {
            continue;
        }

        symbols.push(DynSymbol {
            name,
            info,
            value,
            size,
            version: None,
            is_default_ver,
            in_exec_segment: addr_in_exec_segment(&segs, value),
        });
    }

    Ok(symbols)
}

/// Convert a virtual address to a file offset using PT_LOAD program headers.
pub(crate) fn vaddr_to_file_offset(
    data: &[u8],
    e_phoff: usize,
    e_phentsize: usize,
    e_phnum: usize,
    vaddr: u64,
) -> usize {
    use crate::backend::elf::PT_LOAD;
    for i in 0..e_phnum {
        let ph = e_phoff + i * e_phentsize;
        if ph + e_phentsize > data.len() {
            break;
        }
        let p_type = read_u32(data, ph);
        if p_type != PT_LOAD {
            continue;
        }
        let p_offset = read_u64(data, ph + 8);
        let p_vaddr = read_u64(data, ph + 16);
        let p_filesz = read_u64(data, ph + 32);
        if vaddr >= p_vaddr && vaddr < p_vaddr + p_filesz {
            return (p_offset + (vaddr - p_vaddr)) as usize;
        }
    }
    // If no PT_LOAD matches, assume identity mapping (vaddr == file offset)
    vaddr as usize
}

/// Count the total number of dynamic symbols from a .gnu.hash section.
///
/// The .gnu.hash header contains symoffset (first hashed symbol index).
/// We scan the hash chains to find the highest symbol index, then add 1.
fn count_dynsyms_from_gnu_hash(data: &[u8], offset: usize) -> usize {
    if offset + 16 > data.len() {
        return 0;
    }
    let nbuckets = read_u32(data, offset) as usize;
    let symoffset = read_u32(data, offset + 4) as usize;
    let bloom_size = read_u32(data, offset + 8) as usize;

    let buckets_off = offset + 16 + bloom_size * 8;
    let chains_off = buckets_off + nbuckets * 4;

    if buckets_off + nbuckets * 4 > data.len() {
        return symoffset;
    }

    // Find the maximum bucket value (highest starting symbol index)
    let mut max_sym = symoffset;
    for i in 0..nbuckets {
        let bucket_val = read_u32(data, buckets_off + i * 4) as usize;
        if bucket_val >= max_sym {
            // Walk the chain from this bucket to find the last symbol
            let mut idx = bucket_val;
            loop {
                let chain_pos = chains_off + (idx - symoffset) * 4;
                if chain_pos + 4 > data.len() {
                    break;
                }
                let chain_val = read_u32(data, chain_pos);
                if idx + 1 > max_sym {
                    max_sym = idx + 1;
                }
                if chain_val & 1 != 0 {
                    break;
                } // end of chain
                idx += 1;
            }
        }
    }

    max_sym
}

/// Get the SONAME from a shared library's .dynamic section.
///
/// Tries section headers first, then falls back to program headers (PT_DYNAMIC)
/// for shared libraries that lack section headers (e.g., our own emitted .so files).
pub fn parse_soname(data: &[u8]) -> Option<String> {
    if data.len() < 64 || data[0..4] != ELF_MAGIC {
        return None;
    }

    let e_shoff = read_u64(data, 40) as usize;
    let e_shentsize = read_u16(data, 58) as usize;
    let e_shnum = read_u16(data, 60) as usize;

    // Try section headers first
    if e_shoff != 0 && e_shnum != 0 {
        for i in 0..e_shnum {
            let off = e_shoff + i * e_shentsize;
            if off + 64 > data.len() {
                break;
            }
            let sh_type = read_u32(data, off + 4);
            if sh_type == SHT_DYNAMIC {
                let dyn_off = read_u64(data, off + 24) as usize;
                let dyn_size = read_u64(data, off + 32) as usize;
                let link = read_u32(data, off + 40) as usize;

                let str_sec_off = e_shoff + link * e_shentsize;
                if str_sec_off + 64 > data.len() {
                    return None;
                }
                let str_off = read_u64(data, str_sec_off + 24) as usize;
                let str_size = read_u64(data, str_sec_off + 32) as usize;
                if str_off + str_size > data.len() {
                    return None;
                }
                let strtab = &data[str_off..str_off + str_size];

                let mut pos = dyn_off;
                while pos + 16 <= dyn_off + dyn_size && pos + 16 <= data.len() {
                    let tag = read_i64(data, pos);
                    let val = read_u64(data, pos + 8);
                    if tag == DT_NULL {
                        break;
                    }
                    if tag == DT_SONAME {
                        return Some(read_cstr(strtab, val as usize));
                    }
                    pos += 16;
                }
                return None;
            }
        }
        return None;
    }

    // Fallback: use program headers (PT_DYNAMIC) to find the dynamic section
    let e_phoff = read_u64(data, 32) as usize;
    let e_phentsize = read_u16(data, 54) as usize;
    let e_phnum = read_u16(data, 56) as usize;

    if e_phoff == 0 || e_phnum == 0 {
        return None;
    }

    // Find PT_DYNAMIC
    let mut dyn_file_offset = 0usize;
    let mut dyn_filesz = 0usize;
    for i in 0..e_phnum {
        let ph = e_phoff + i * e_phentsize;
        if ph + e_phentsize > data.len() {
            break;
        }
        let p_type = read_u32(data, ph);
        if p_type == PT_DYNAMIC {
            dyn_file_offset = read_u64(data, ph + 8) as usize;
            dyn_filesz = read_u64(data, ph + 32) as usize;
            break;
        }
    }

    if dyn_file_offset == 0 {
        return None;
    }

    // First pass: find DT_STRTAB and DT_SONAME offset
    let mut strtab_addr: u64 = 0;
    let mut strsz: u64 = 0;
    let mut soname_offset: Option<u64> = None;

    let mut pos = dyn_file_offset;
    let dyn_end = dyn_file_offset + dyn_filesz;
    while pos + 16 <= dyn_end && pos + 16 <= data.len() {
        let tag = read_i64(data, pos);
        let val = read_u64(data, pos + 8);
        match tag {
            x if x == DT_NULL => break,
            x if x == DT_STRTAB => strtab_addr = val,
            x if x == DT_STRSZ => strsz = val,
            x if x == DT_SONAME => soname_offset = Some(val),
            _ => {}
        }
        pos += 16;
    }

    if strtab_addr == 0 || soname_offset.is_none() {
        return None;
    }

    let strtab_file_off = vaddr_to_file_offset(data, e_phoff, e_phentsize, e_phnum, strtab_addr);
    let name_off = soname_offset.unwrap() as usize;
    if strtab_file_off + name_off >= data.len() {
        return None;
    }
    if strsz > 0 && strtab_file_off + strsz as usize <= data.len() {
        let strtab = &data[strtab_file_off..strtab_file_off + strsz as usize];
        Some(read_cstr(strtab, name_off))
    } else {
        // Best effort: read from strtab_file_off + name_off
        Some(read_cstr(&data[strtab_file_off..], name_off))
    }
}

/// Every non-local name in a shared library's `.dynsym`, defined AND
/// undefined, in table order (duplicates across versions included).
///
/// An executable must export its own definition of any such name -- GNU
/// ld's `ref_dynamic`/`def_dynamic` rule, which lld follows too: a library
/// that *references* `hook` calls back into the program only if the
/// program's `hook` is in `.dynsym`, and a library that *defines* `malloc`
/// binds its own interposable calls to the program's `malloc` only if that
/// one is visible (otherwise `strdup` allocates from libc's heap and the
/// program's `free` releases into its own).  `parse_shared_library_symbols`
/// deliberately drops undefined entries, hence this separate walk; it
/// returns an empty list for input it cannot parse (the caller has already
/// validated the file as a library it links against).
pub fn shared_library_dynsym_names(data: &[u8]) -> Vec<String> {
    let Some((sym_off, count, strtab)) = locate_dynsym(data) else {
        return Vec::new();
    };
    let mut names = Vec::with_capacity(count.saturating_sub(1));
    for j in 1..count {
        let Some(ent) = j
            .checked_mul(24)
            .and_then(|o| o.checked_add(sym_off))
            .and_then(|o| slice_at(data, o, 24))
        else {
            break;
        };
        if ent[4] >> 4 == crate::backend::elf::STB_LOCAL {
            continue;
        }
        let name_idx = read_u32(ent, 0) as usize;
        if name_idx == 0 || name_idx >= strtab.len() {
            continue;
        }
        names.push(read_cstr(strtab, name_idx));
    }
    names
}

/// (file offset of `.dynsym`, entry count, dynamic string table) of an
/// ELF64 shared library, from the section headers or -- for a library
/// without them -- from `PT_DYNAMIC`.
fn locate_dynsym(data: &[u8]) -> Option<(usize, usize, &[u8])> {
    if data.len() < 64 || data[0..4] != ELF_MAGIC || data[4] != ELFCLASS64 {
        return None;
    }
    let e_shoff = read_u64(data, 40) as usize;
    let e_shentsize = read_u16(data, 58) as usize;
    let e_shnum = read_u16(data, 60) as usize;
    if e_shoff != 0 && e_shnum != 0 && e_shentsize >= 64 {
        let shdr = |i: usize| {
            table_entry(data, e_shoff, i, e_shentsize).map(|_| e_shoff + i * e_shentsize)
        };
        for i in 0..e_shnum {
            let off = shdr(i)?;
            if read_u32(data, off + 4) != SHT_DYNSYM {
                continue;
            }
            let (sym_off, sym_size) = (
                read_u64(data, off + 24) as usize,
                read_u64(data, off + 32) as usize,
            );
            let str_hdr = shdr(read_u32(data, off + 40) as usize)?;
            let strtab = slice_at(
                data,
                read_u64(data, str_hdr + 24) as usize,
                read_u64(data, str_hdr + 32) as usize,
            )?;
            slice_at(data, sym_off, sym_size)?;
            return Some((sym_off, sym_size / 24, strtab));
        }
    }
    let e_phoff = read_u64(data, 32) as usize;
    let e_phentsize = read_u16(data, 54) as usize;
    let e_phnum = read_u16(data, 56) as usize;
    if e_phoff == 0 || e_phentsize < 56 {
        return None;
    }
    let dyn_ph = (0..e_phnum)
        .map_while(|i| {
            table_entry(data, e_phoff, i, e_phentsize).map(|_| e_phoff + i * e_phentsize)
        })
        .find(|&ph| read_u32(data, ph) == PT_DYNAMIC)?;
    let (dyn_off, dyn_size) = (
        read_u64(data, dyn_ph + 8) as usize,
        read_u64(data, dyn_ph + 32) as usize,
    );
    let (mut symtab, mut strtab, mut strsz, mut gnu_hash) = (0u64, 0u64, 0u64, 0u64);
    let mut pos = dyn_off;
    while pos.saturating_add(16) <= dyn_off.saturating_add(dyn_size)
        && slice_at(data, pos, 16).is_some()
    {
        let (tag, val) = (read_i64(data, pos), read_u64(data, pos + 8));
        match tag {
            x if x == DT_NULL => break,
            x if x == DT_SYMTAB => symtab = val,
            x if x == DT_STRTAB => strtab = val,
            x if x == DT_STRSZ => strsz = val,
            x if x == DT_GNU_HASH => gnu_hash = val,
            _ => {}
        }
        pos += 16;
    }
    if symtab == 0 || strtab == 0 {
        return None;
    }
    let to_off = |va| vaddr_to_file_offset(data, e_phoff, e_phentsize, e_phnum, va);
    let (sym_off, str_off) = (to_off(symtab), to_off(strtab));
    let strtab = slice_at(data, str_off, strsz as usize)?;
    // Same sizing rule as `parse_shared_library_symbols_from_phdrs`.
    let count = if gnu_hash != 0 {
        count_dynsyms_from_gnu_hash(data, to_off(gnu_hash))
    } else if str_off > sym_off {
        (str_off - sym_off) / 24
    } else {
        1024
    };
    Some((sym_off, count, strtab))
}
