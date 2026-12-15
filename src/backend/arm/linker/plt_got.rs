//! PLT/GOT construction for the AArch64 linker.
//!
//! Scans object file relocations to determine which symbols need PLT stubs
//! (for function calls via BL/B) or GOT entries (for data references via ADRP),
//! and builds the PLT/GOT entry lists.

use crate::common::fx_hash::{FxHashMap, FxHashSet};

use super::elf::*;
use super::reloc::{
    self, R_AARCH64_TLSDESC_ADR_PAGE21, R_AARCH64_TLSDESC_LD64_LO12, R_AARCH64_TLSGD_ADD_LO12_NC,
    R_AARCH64_TLSGD_ADR_PAGE21, R_AARCH64_TLSIE_ADR_GOTTPREL_PAGE21,
    R_AARCH64_TLSIE_LD64_GOTTPREL_LO12_NC,
};
use super::types::GlobalSymbol;

/// True when a dynamic symbol of ELF type `sym_type`, defined at a library
/// address inside (`lib_in_exec`) or outside an executable LOAD segment, is
/// COPY-relocated by a data reference. Mirrors the x86-64 classifier:
/// `STT_OBJECT` always qualifies, `STT_NOTYPE` only in data (an untyped
/// function keeps its PLT).
fn copy_data_type(sym_type: u8, lib_in_exec: bool) -> bool {
    sym_type == STT_OBJECT || (sym_type == STT_NOTYPE && !lib_in_exec)
}

pub(super) fn create_plt_got(
    objects: &[ElfObject],
    globals: &mut FxHashMap<String, GlobalSymbol>,
) -> (Vec<String>, Vec<(String, bool)>) {
    // Keep ordered vectors for stable PLT/GOT layout, but use borrowed hash
    // keys for membership. The previous Vec::contains checks made N distinct
    // imports quadratic and allocated a temporary String for every relocation.
    let mut plt_names: Vec<String> = Vec::new();
    let mut plt_set: FxHashSet<&str> = FxHashSet::default();
    let mut got_only_names: Vec<String> = Vec::new();
    let mut got_only_set: FxHashSet<&str> = FxHashSet::default();
    let mut copy_reloc_names: Vec<String> = Vec::new();
    let mut copy_reloc_set: FxHashSet<&str> = FxHashSet::default();

    for obj in objects {
        for sec_idx in 0..obj.sections.len() {
            let relas = &obj.relocations[sec_idx];
            for (ri, rela) in relas.iter().enumerate() {
                let si = rela.sym_idx as usize;
                if si >= obj.symbols.len() {
                    continue;
                }
                let sym = &obj.symbols[si];
                if sym.name.is_empty() || reloc::is_relaxed_tls_call(relas, ri, &sym.name) {
                    continue;
                }
                let gsym_info = globals
                    .get(sym.name.as_str())
                    .map(|g| (g.is_dynamic, g.info & 0xf, g.lib_in_exec));

                match rela.rela_type {
                    R_AARCH64_CALL26 | R_AARCH64_JUMP26
                        if gsym_info.map(|g| g.0).unwrap_or(false) =>
                    {
                        let sym_type = gsym_info.map(|g| g.1).unwrap_or(0);
                        let lib_in_exec = gsym_info.map(|g| g.2).unwrap_or(false);
                        if copy_data_type(sym_type, lib_in_exec) {
                            if copy_reloc_set.insert(sym.name.as_str()) {
                                copy_reloc_names.push(sym.name.to_string());
                            }
                        } else if plt_set.insert(sym.name.as_str()) {
                            plt_names.push(sym.name.to_string());
                        }
                    }
                    R_AARCH64_ADR_PREL_PG_HI21
                    | R_AARCH64_ADD_ABS_LO12_NC
                    | R_AARCH64_LDST64_ABS_LO12_NC
                    | R_AARCH64_LDST32_ABS_LO12_NC
                    | R_AARCH64_LDST8_ABS_LO12_NC
                    | R_AARCH64_LDST16_ABS_LO12_NC
                    | R_AARCH64_LDST128_ABS_LO12_NC
                        if gsym_info.map(|g| g.0).unwrap_or(false) =>
                    {
                        let sym_type = gsym_info.map(|g| g.1).unwrap_or(0);
                        let lib_in_exec = gsym_info.map(|g| g.2).unwrap_or(false);
                        if copy_data_type(sym_type, lib_in_exec) {
                            if copy_reloc_set.insert(sym.name.as_str()) {
                                copy_reloc_names.push(sym.name.to_string());
                            }
                        } else {
                            // Function referenced via ADRP+ADD (e.g., taking address)
                            if plt_set.insert(sym.name.as_str()) {
                                plt_names.push(sym.name.to_string());
                            }
                        }
                    }
                    R_AARCH64_ABS64 if gsym_info.map(|g| g.0).unwrap_or(false) => {
                        let sym_type = gsym_info.map(|g| g.1).unwrap_or(0);
                        let lib_in_exec = gsym_info.map(|g| g.2).unwrap_or(false);
                        if !copy_data_type(sym_type, lib_in_exec) {
                            if plt_set.insert(sym.name.as_str()) {
                                plt_names.push(sym.name.to_string());
                            }
                        } else if copy_reloc_set.insert(sym.name.as_str()) {
                            copy_reloc_names.push(sym.name.to_string());
                        }
                    }
                    // An imported TLS variable is reached through a GOT slot
                    // holding its TP offset, whatever the access model
                    // (`reloc.rs` relaxes descriptor and GD access to IE).
                    R_AARCH64_TLSIE_ADR_GOTTPREL_PAGE21
                    | R_AARCH64_TLSIE_LD64_GOTTPREL_LO12_NC
                    | R_AARCH64_TLSDESC_ADR_PAGE21
                    | R_AARCH64_TLSDESC_LD64_LO12
                    | R_AARCH64_TLSGD_ADR_PAGE21
                    | R_AARCH64_TLSGD_ADD_LO12_NC
                        if gsym_info.map(|g| g.0).unwrap_or(false) =>
                    {
                        if got_only_set.insert(sym.name.as_str()) {
                            got_only_names.push(sym.name.to_string());
                        }
                    }
                    R_AARCH64_ADR_GOT_PAGE | R_AARCH64_LD64_GOT_LO12_NC => {
                        if !plt_set.contains(sym.name.as_str())
                            && got_only_set.insert(sym.name.as_str())
                        {
                            got_only_names.push(sym.name.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // Mark copy relocation symbols and collect their library addresses. This
    // map is used only for membership; keep the ordered symbol vectors above
    // as the source of deterministic output layout.
    let mut copy_reloc_lib_addrs: FxHashMap<String, FxHashSet<u64>> = FxHashMap::default();
    for name in &copy_reloc_names {
        if let Some(gsym) = globals.get_mut(name) {
            gsym.copy_reloc = true;
            if let Some(ref lib) = gsym.from_lib {
                if copy_data_type(gsym.info & 0xf, gsym.lib_in_exec) && gsym.lib_sym_value != 0 {
                    copy_reloc_lib_addrs
                        .entry(lib.clone())
                        .or_default()
                        .insert(gsym.lib_sym_value);
                }
            }
        }
    }
    // Mark aliases
    if !copy_reloc_lib_addrs.is_empty() {
        let alias_names: Vec<String> = globals
            .iter()
            .filter(|(name, g)| {
                g.is_dynamic
                    && !g.copy_reloc
                    && copy_data_type(g.info & 0xf, g.lib_in_exec)
                    && !copy_reloc_set.contains(name.as_str())
                    && g.lib_sym_value != 0
                    && g.from_lib.as_deref().is_some_and(|lib| {
                        copy_reloc_lib_addrs
                            .get(lib)
                            .is_some_and(|values| values.contains(&g.lib_sym_value))
                    })
            })
            .map(|(n, _)| n.clone())
            .collect();
        for name in alias_names {
            if let Some(gsym) = globals.get_mut(&name) {
                gsym.copy_reloc = true;
            }
        }
    }

    // Build GOT entries: [0]=.dynamic, [1]=reserved, [2]=reserved, then PLT entries, then GOT-only
    let mut got_entries: Vec<(String, bool)> = Vec::new();
    got_entries.push((String::new(), false)); // GOT[0]
    got_entries.push((String::new(), false)); // GOT[1]
    got_entries.push((String::new(), false)); // GOT[2]

    for (plt_idx, name) in plt_names.iter().enumerate() {
        let got_idx = got_entries.len();
        got_entries.push((name.clone(), true));
        if let Some(gsym) = globals.get_mut(name) {
            gsym.plt_idx = Some(plt_idx);
            gsym.got_idx = Some(got_idx);
        }
    }

    for name in &got_only_names {
        let got_idx = got_entries.len();
        got_entries.push((name.clone(), false));
        if let Some(gsym) = globals.get_mut(name) {
            gsym.got_idx = Some(got_idx);
        }
    }

    (plt_names, got_entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::elf::{SHT_PROGBITS, STV_DEFAULT};
    use crate::backend::linker_common::{
        Elf64Object, Elf64Rela, Elf64Section, Elf64Symbol, SectionData, SymStr,
    };

    fn section() -> Elf64Section {
        Elf64Section {
            name_idx: 0,
            name: ".text".to_owned(),
            sh_type: SHT_PROGBITS,
            flags: SHF_ALLOC | SHF_EXECINSTR,
            addr: 0,
            offset: 0,
            size: 0,
            link: 0,
            info: 0,
            addralign: 4,
            entsize: 0,
        }
    }

    fn symbol(name: &str, info: u8) -> Elf64Symbol {
        Elf64Symbol {
            name_idx: 0,
            name: SymStr::new(name),
            info,
            other: 0,
            shndx: SHN_UNDEF,
            value: 0,
            size: 0,
        }
    }

    fn dynamic_global(info: u8) -> GlobalSymbol {
        GlobalSymbol {
            value: 0,
            size: 0,
            info,
            defined_in: None,
            section_idx: SHN_UNDEF,
            allocated_common: false,
            from_lib: Some("libfixture.so".to_owned()),
            plt_idx: None,
            got_idx: None,
            is_dynamic: true,
            copy_reloc: false,
            lib_sym_value: 0,
            lib_in_exec: true,
            visibility: STV_DEFAULT,
        }
    }

    fn dynamic_global_at(info: u8, lib: &str, address: u64) -> GlobalSymbol {
        let mut global = dynamic_global(info);
        global.from_lib = Some(lib.to_owned());
        global.lib_sym_value = address;
        global.lib_in_exec = false;
        global
    }

    #[test]
    fn many_imported_calls_keep_first_seen_order_and_one_got_slot_each() {
        const IMPORTS: usize = 4096;
        let func_info = (STB_GLOBAL << 4) | STT_FUNC;
        let names: Vec<String> = (0..IMPORTS).map(|i| format!("ext_{i:05}")).collect();
        let mut symbols = Vec::with_capacity(IMPORTS + 1);
        symbols.push(symbol("", 0));
        symbols.extend(names.iter().map(|name| symbol(name, func_info)));

        // An interleaved first pass catches accidental sorting; a second pass
        // in reverse order exercises duplicate elimination after every key is
        // already present.
        let first_seen: Vec<usize> = (0..IMPORTS)
            .step_by(2)
            .chain((1..IMPORTS).step_by(2))
            .collect();
        let expected: Vec<String> = first_seen.iter().map(|&i| names[i].clone()).collect();
        let relocations = first_seen
            .iter()
            .chain(first_seen.iter().rev())
            .enumerate()
            .map(|(offset, &index)| Elf64Rela {
                offset: (offset * 4) as u64,
                sym_idx: index as u32 + 1,
                rela_type: R_AARCH64_CALL26,
                addend: 0,
            })
            .collect();
        let object = Elf64Object {
            sections: vec![section()],
            symbols,
            section_data: vec![SectionData::empty()],
            relocations: vec![relocations],
            source_name: "plt-scale.o".to_owned(),
            e_flags: 0,
        };
        let mut globals: FxHashMap<String, GlobalSymbol> = names
            .iter()
            .map(|name| (name.clone(), dynamic_global(func_info)))
            .collect();

        let (plt_names, got_entries) = create_plt_got(&[object], &mut globals);

        assert_eq!(plt_names, expected);
        assert_eq!(got_entries.len(), IMPORTS + 3);
        assert!(
            got_entries[..3]
                .iter()
                .all(|(name, is_plt)| name.is_empty() && !is_plt)
        );
        for (index, name) in expected.iter().enumerate() {
            assert_eq!(got_entries[index + 3], (name.clone(), true));
            let global = globals.get(name.as_str()).expect("dynamic import");
            assert_eq!(global.plt_idx, Some(index));
            assert_eq!(global.got_idx, Some(index + 3));
        }
    }

    #[test]
    fn got_page_reference_reuses_an_existing_plt_slot() {
        let func_info = (STB_GLOBAL << 4) | STT_FUNC;
        let object = Elf64Object {
            sections: vec![section()],
            symbols: vec![symbol("", 0), symbol("imported_fn", func_info)],
            section_data: vec![SectionData::empty()],
            relocations: vec![vec![
                Elf64Rela {
                    offset: 0,
                    sym_idx: 1,
                    rela_type: R_AARCH64_CALL26,
                    addend: 0,
                },
                Elf64Rela {
                    offset: 4,
                    sym_idx: 1,
                    rela_type: R_AARCH64_ADR_GOT_PAGE,
                    addend: 0,
                },
            ]],
            source_name: "plt-got-overlap.o".to_owned(),
            e_flags: 0,
        };
        let mut globals = FxHashMap::default();
        globals.insert("imported_fn".to_owned(), dynamic_global(func_info));

        let (plt_names, got_entries) = create_plt_got(&[object], &mut globals);

        assert_eq!(plt_names, ["imported_fn"]);
        assert_eq!(got_entries.len(), 4);
        assert_eq!(got_entries[3], ("imported_fn".to_owned(), true));
        assert_eq!(globals["imported_fn"].got_idx, Some(3));
    }

    #[test]
    fn copy_reloc_aliases_match_library_and_address_only() {
        let data_info = (STB_GLOBAL << 4) | STT_OBJECT;
        let func_info = (STB_GLOBAL << 4) | STT_FUNC;
        let object = Elf64Object {
            sections: vec![section()],
            symbols: vec![
                symbol("", 0),
                symbol("copied", data_info),
                symbol("copied_alias", data_info),
            ],
            section_data: vec![SectionData::empty()],
            relocations: vec![vec![
                Elf64Rela {
                    offset: 0,
                    sym_idx: 1,
                    rela_type: R_AARCH64_ADR_PREL_PG_HI21,
                    addend: 0,
                },
                Elf64Rela {
                    offset: 4,
                    sym_idx: 2,
                    rela_type: R_AARCH64_ADR_PREL_PG_HI21,
                    addend: 0,
                },
            ]],
            source_name: "copy-aliases.o".to_owned(),
            e_flags: 0,
        };
        let mut globals = FxHashMap::default();
        globals.insert(
            "copied".to_owned(),
            dynamic_global_at(data_info, "libfixture.so", 0x1000),
        );
        globals.insert(
            "copied_alias".to_owned(),
            dynamic_global_at(data_info, "libfixture.so", 0x1000),
        );
        globals.insert(
            "implicit_alias".to_owned(),
            dynamic_global_at(data_info, "libfixture.so", 0x1000),
        );
        globals.insert(
            "other_library".to_owned(),
            dynamic_global_at(data_info, "other.so", 0x1000),
        );
        globals.insert(
            "other_address".to_owned(),
            dynamic_global_at(data_info, "libfixture.so", 0x1008),
        );
        globals.insert(
            "function_at_address".to_owned(),
            dynamic_global_at(func_info, "libfixture.so", 0x1000),
        );
        globals.insert(
            "zero_address".to_owned(),
            dynamic_global_at(data_info, "libfixture.so", 0),
        );
        let mut non_dynamic = dynamic_global_at(data_info, "libfixture.so", 0x1000);
        non_dynamic.is_dynamic = false;
        globals.insert("non_dynamic".to_owned(), non_dynamic);

        let (plt_names, got_entries) = create_plt_got(&[object], &mut globals);

        assert!(plt_names.is_empty());
        assert_eq!(got_entries.len(), 3);
        for copied in ["copied", "copied_alias", "implicit_alias"] {
            assert!(globals[copied].copy_reloc, "{copied} should join the copy");
        }
        for not_copied in [
            "other_library",
            "other_address",
            "function_at_address",
            "zero_address",
            "non_dynamic",
        ] {
            assert!(
                !globals[not_copied].copy_reloc,
                "{not_copied} must not join the copy"
            );
        }
    }
}
