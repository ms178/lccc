//! Shared linker infrastructure for all backends.
//!
//! Split into focused submodules:
//!
//! - `types`: ELF64 object file types (Elf64Section, Elf64Symbol, Elf64Rela, Elf64Object, DynSymbol)
//! - `parse_object`: ELF64 relocatable object file parser
//! - `parse_shared`: Shared library (.so) symbol parsing and SONAME extraction
//! - `section_map`: Input-to-output section name mapping
//! - `dynstr`: Dynamic string table builder for .dynstr emission
//! - `hash`: GNU and SysV ELF hash functions
//! - `symbols`: InputSection, OutputSection, GlobalSymbolOps trait, linker-defined symbols
//! - `merge`: Section merging and common symbol allocation
//! - `dynamic`: Dynamic symbol matching, library loading, and symbol registration
//! - `archive`: Archive loading
//! - `resolve_lib`: Library name resolution helper
//! - `write`: ELF64 binary emission helpers (section/program headers, alignment)
//! - `args`: Shared linker argument parsing
//! - `check`: Post-link undefined symbol checking
//! - `eh_frame`: .eh_frame_hdr builder for stack unwinding
//! - `gc_sections`: Garbage collection (`--gc-sections`) for ELF64 linkers
//!
//! This module extracts the duplicated linker code that was copied across x86,
//! ARM, RISC-V, and (partially) i686 backends. It provides:
//!
//! - **ELF64 object parser**: `parse_elf64_object()` replaces near-identical
//!   `parse_object()` functions in x86, ARM, and RISC-V linkers.
//! - **Shared library parser**: `parse_shared_library_symbols()` and `parse_soname()`
//!   for extracting dynamic symbols from .so files.
//! - **Dynamic symbol matching**: `match_shared_library_dynsyms()`,
//!   `load_shared_library_elf64_as_needed()`, and `resolve_dynamic_symbols_elf64()` for
//!   matching undefined globals against shared library exports with WEAK alias
//!   detection and as-needed semantics.
//! - **Linker-defined symbols**: `LINKER_DEFINED_SYMBOLS` constant and
//!   `is_linker_defined_symbol()` for the superset of symbols the linker
//!   provides during layout (used by all 4 backends).
//! - **Archive loading**: `load_archive_members()` and `member_resolves_undefined()`
//!   for iterative archive resolution (the --start-group algorithm).
//! - **Section mapping**: `map_section_name()` for input-to-output section mapping.
//! - **DynStrTab**: Dynamic string table builder for dynamic linking.
//! - **GNU hash**: `build_gnu_hash()` for .gnu.hash section generation.
//! - **ELF64 writing helpers**: `write_elf64_shdr()`, `write_elf64_phdr()`,
//!   `write_elf64_phdr_at()`, `align_up_64()`, `pad_to()` for binary emission.
//! - **Argument parsing**: `parse_linker_args()` and `LinkerArgs` for shared
//!   `-Wl,` flag parsing across backends.
//! - **Undefined symbol checking**: `check_undefined_symbols_elf64()` for
//!   post-link validation via the `GlobalSymbolOps` trait.
//!
//! Each backend linker still handles its own:
//! - Architecture-specific relocation application
//! - PLT/GOT layout (different instruction sequences per arch)
//! - ELF header emission (different e_machine, base addresses)
//! - Dynamic linking specifics (version tables, etc.)

// ── Submodule declarations ──────────────────────────────────────────────

mod archive;
mod args;
pub mod binary_input;
pub mod build_id;
pub mod cet;
mod check;
pub mod comdat;
pub mod defsym;
mod dynamic;
mod dynstr;
mod eh_frame;
pub mod eh_frame_gnu;
pub mod filemap;
mod gc_sections;
mod hash;
pub mod inflate;
pub mod lap_timer;
pub mod linker_script;
mod mapfile;
mod merge;
pub mod parse_object;
mod parse_shared;
pub mod reloc_field;
pub mod relr;
mod resolve_lib;
mod secdata;
mod section_map;
pub mod shdr;
pub mod stack_note;
pub mod strmerge;
pub mod strmerge_gnu;
mod symbols;
mod symstr;
pub mod symtab;
pub mod symver;
mod types;
mod version_script;
pub mod warn_common;
mod write;
pub mod zstd;

// ── Re-exports ──────────────────────────────────────────────────────────
//
// Re-export all public items at the linker_common:: level so that external
// callers see no change from the previous flat-file layout.

// types.rs
pub use comdat::ObjectSet;
pub use types::{DynSymbol, Elf64Object, Elf64Rela, Elf64Section, Elf64Symbol};

// parse_object.rs
pub use parse_object::{parse_elf64_object, parse_elf64_object_at};
pub use section_map::map_section_name;

// parse_shared.rs
pub use parse_shared::{parse_shared_library_symbols, parse_soname, shared_library_dynsym_names};

// dynstr.rs
pub use dynstr::DynStrTab;

// hash.rs
pub use hash::{
    GnuHashParams, SysvHash, build_gnu_bloom, build_sysv_hash, gnu_hash, gnu_hash_bucket_order,
    gnu_hash_params, sort_gnu_hash_buckets, sysv_hash, write_sysv_hash,
};

// symstr.rs
pub use secdata::SectionData;
pub use symstr::SymStr;

// version_script.rs
pub use version_script::{
    DynamicList, VersionNode, VersionScript, gnu_glob_match_pattern, parse_export_dynamic_symbols,
    wildcard_match_pattern,
};

// mapfile.rs
pub use mapfile::{LinkMap, MapArchiveMember, MapSectionContribution, build_link_map};

// symbols.rs
pub use symbols::{
    GlobalSymbolOps, InputSection, LinkerSymbolKey, OutputSection, image_init_fini,
    import_strong_refs, is_dynamic_visibility, is_exported_dynamic_symbol, is_layout_anchor_symbol,
    is_linker_defined_symbol, is_valid_c_identifier_for_section, merge_object_visibility,
    most_constraining_visibility, resolve_start_stop_symbols, shared_def_overrides_common,
};

// merge.rs
pub use merge::{
    allocate_common_symbols_elf64, is_debug_section_name, merge_comment_sections,
    merge_debug_sections_elf64, merge_nonalloc_sections_elf64, merge_sections_elf64_gc,
    place_debug_sections,
};

// dynamic.rs
pub use dynamic::{
    copy_reloc_align, load_shared_library_elf64_as_needed, register_symbols_elf64,
    resolve_dynamic_symbols_elf64, unsonamed_needed_name,
};

// archive.rs
pub use archive::{
    load_archive_elf64, load_archive_elf64_backed, load_archive_elf64_shared,
    load_thin_archive_elf64,
};

// resolve_lib.rs
pub use resolve_lib::{
    cannot_find_lib, expand_file_mode_libs, require_libs, resolve_lib, resolve_lib_positional,
    resolve_script_path, script_input_spelling,
};

// write.rs
pub use write::{
    align_up_64, check_rwx_segments, convert_elf_file_to_flat_binary, extract_flat_binary_from_elf,
    format_memory_usage_table, pad_to, write_elf64_phdr, write_elf64_phdr_at, write_elf64_shdr,
};

// args.rs
pub use args::{
    CommonSortOrder, HashStyle, InputItem, LinkerArgs, Symbolic, TextrelPolicy, as_needed_states,
    dyn_flags, exclude_libs_matches, input_as_needed, object_as_needed, parse_linker_args,
    rpath_dyn_entry,
};
pub(crate) use args::{SearchOption, VALUE_TAKING, join_split_wl_values, search_option};
pub use build_id::BuildIdStyle;

// check.rs
pub use check::{check_undefined_symbols_elf64, check_undefined_symbols_elf64_verbose};

// eh_frame.rs
pub use eh_frame::{
    EhFramePacking, X86_PLT_EH_FRAME_SIZE, X86_PLT_FDE_SIZE, append_x86_plt_fde,
    apply_cie_redirects, build_eh_frame_hdr, compact_eh_frame, count_eh_frame_fdes,
    pack_eh_frame_sections, prune_dead_fdes, scan_eh_frame_records, write_eh_frame_hdr,
    x86_plt_fde_reservation_size,
};

// gc_sections.rs
pub use gc_sections::{
    gc_collect_sections_elf64, gc_collect_sections_elf64_full, gc_collect_sections_elf64_roots,
    gc_collect_sections_elf64_roots_and_sections, report_gc_sections,
};
