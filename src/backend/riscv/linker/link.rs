//! RISC-V 64-bit ELF linker: orchestration of linking phases.
//!
//! Contains the two public entry points (`link_builtin` and `link_shared`) that
//! orchestrate the linking pipeline: load inputs, resolve symbols, merge sections,
//! and dispatch to the appropriate ELF emission path.
//!
//! All heavy ELF writing is delegated to:
//! - `emit_exec`: executable emission (static and dynamic)
//! - `emit_shared`: shared library (.so) emission

use super::elf_read::*;
use super::got::{GotKind, GotLayout};
use super::relocations::section_order;
use super::{input, sections, symbols};
use crate::backend::linker_common;
use crate::common::fx_hash::{FxHashMap, FxHashSet};

// ── Public entry point: executable linking ───────────────────────────────

/// Link object files into a RISC-V ELF executable (pre-resolved CRT/library variant).
///
/// This is the primary entry point, matching the pattern used by x86-64 and i686 linkers.
/// CRT objects and library paths are resolved by common.rs before being passed in.
///
/// `object_files`: paths to user .o files and .a archives
/// `output_path`: path for the output executable
/// `user_args`: additional linker flags from the user
/// `lib_paths`: pre-resolved library search paths (user -L first, then system)
/// `needed_libs_default`: the driver's default libraries (e.g., ["gcc", "gcc_s", "c", "m"]),
///   searched after the user's `-l` libraries
/// `crt_objects_before`: CRT objects to link before user objects (e.g., crt1.o, crti.o, crtbegin.o)
/// `crt_objects_after`: CRT objects to link after user objects (e.g., crtend.o, crtn.o)
pub fn link_builtin(
    object_files: &[&str],
    object_as_needed: &[bool],
    output_path: &str,
    user_args: &[String],
    lib_paths: &[&str],
    needed_libs_default: &[&str],
    crt_objects_before: &[&str],
    crt_objects_after: &[&str],
) -> Result<(), String> {
    // Parse user arguments using shared infrastructure
    let parsed_args = linker_common::parse_linker_args(user_args);
    if parsed_args.is_pie {
        return Err(
            "-pie is unsupported for RISC-V executables: this linker emits fixed-address ET_EXEC output"
                .to_owned(),
        );
    }
    parsed_args.require_gc_report_support(false, "RISC-V")?;
    parsed_args.validate_common_options()?;
    parsed_args.warn_unimplemented_keyword_options(0x1000)?;
    let allow_multiple_definition = parsed_args.allow_multiple_definition();
    let trace = parsed_args.trace_files;
    let rpath = linker_common::rpath_dyn_entry(&parsed_args);
    let is_static = parsed_args.is_static;
    let interpreter = if is_static {
        None
    } else {
        parsed_args.requested_interpreter(super::emit_exec::INTERP)?
    };
    let (strip_all, strip_debug) = (parsed_args.strip_all, parsed_args.strip_debug);
    let discard_all = parsed_args.discard_all;
    let discard_temporary = parsed_args.discard_temporary;
    let build_id = parsed_args.resolved_build_id_style()?;
    let defsym_defs = parsed_args.defsym_defs;

    // Collect all input files: CRT before + user objects + bare files from args + CRT after
    let mut all_inputs: Vec<String> = Vec::new();
    for crt in crt_objects_before {
        all_inputs.push(crt.to_string());
    }
    for obj in object_files {
        all_inputs.push(obj.to_string());
    }
    all_inputs.extend(parsed_args.extra_object_files);

    // The user's -L directories, then the driver's: GNU ld searches -L first
    // (pre-fix the driver's came first, so a library the user supplied with
    // -L lost to a system copy of the same name).
    let mut lib_search_paths: Vec<String> = parsed_args.extra_lib_paths;
    for p in lib_paths {
        if !lib_search_paths.iter().any(|q| q == p) {
            lib_search_paths.push(p.to_string());
        }
    }
    // gcc's order: the user's `-l` libraries, then the defaults. DT_NEEDED
    // follows it, and with it the loader's symbol search order -- a user
    // library interposing a libc function must come first.
    let mut needed_libs: Vec<String> = parsed_args.libs_to_load;
    linker_common::require_libs(&needed_libs, &lib_search_paths, is_static)?;
    let implicit_from = needed_libs.len();
    needed_libs.extend(needed_libs_default.iter().map(|s| s.to_string()));
    let lib_as_needed = input::libs_as_needed(&needed_libs, implicit_from, &parsed_args.inputs);

    // ── Phase 1: Load inputs, discover shared libs, resolve archives ────

    let mut input_objs: Vec<(String, ElfObject)> = Vec::new();
    let mut inline_archive_paths: Vec<String> = Vec::new();
    let mut positional_shared_libs: Vec<(String, usize)> = Vec::new();
    input::load_input_files(
        &all_inputs,
        &mut input_objs,
        &mut inline_archive_paths,
        &mut positional_shared_libs,
    )?;

    let mut defined_syms: FxHashSet<String> = FxHashSet::default();
    let mut undefined_syms: FxHashSet<String> = FxHashSet::default();
    input::collect_initial_symbols(&input_objs, &mut defined_syms, &mut undefined_syms);

    let mut shared_lib_syms = input::SharedLibSyms::default();
    if parsed_args.warn_common {
        shared_lib_syms.record_libraries();
    }
    // The objects read before any library: their commons meet the libraries
    // "common first"; any read later (archive members) "library first".
    let late_from = input_objs.len();
    shared_lib_syms.expect_commons(&input_objs);
    let mut actual_needed_libs: Vec<String> = Vec::new();
    if !is_static {
        // Positionally-named .so inputs (./libfoo.so on the command line):
        // same NEEDED/symbol treatment as -l-discovered libraries.  They
        // precede the driver's implicit `-lc` on every command line, so they
        // are registered first: the first provider of a name binds it and
        // DT_NEEDED follows link order, as with GNU ld.
        input::register_positional_shared_libs(
            &positional_shared_libs,
            |path| operand_as_needed(object_files, object_as_needed, &parsed_args.inputs, path),
            &input_objs,
            &mut shared_lib_syms,
            &mut actual_needed_libs,
        );
        input::discover_shared_lib_symbols(
            &needed_libs,
            &lib_as_needed,
            &lib_search_paths,
            &mut input_objs,
            &mut defined_syms,
            &mut undefined_syms,
            &mut shared_lib_syms,
            &mut actual_needed_libs,
        );
    }

    if trace {
        for (name, _) in &input_objs {
            lccc::cli::stdout_line(format_args!("{name}"));
        }
        for lib in &actual_needed_libs {
            lccc::cli::stdout_line(format_args!("{lib}"));
        }
    }

    // Treat symbols available from shared libs as "defined" for archive resolution
    let shared_defined: FxHashSet<String> = shared_lib_syms
        .keys()
        .filter(|s| undefined_syms.contains(*s))
        .cloned()
        .collect();
    for s in &shared_defined {
        undefined_syms.remove(s);
    }

    input::resolve_archives(
        &inline_archive_paths,
        &needed_libs,
        is_static,
        &lib_search_paths,
        &mut input_objs,
        &mut defined_syms,
        &mut undefined_syms,
        &shared_lib_syms,
    );

    // Restore shared-lib-defined symbols back into undefined_syms
    for s in shared_defined {
        if !defined_syms.contains(&s) {
            undefined_syms.insert(s);
        }
    }
    // crtend*.o/crtn.o close the link after every library member, as in
    // gcc's spec: crtend's zero terminator ends `.eh_frame` (libgcc's linear
    // FDE search stops there) and crtn's epilogue ends `.init`/`.fini`.
    load_trailing_crt_objects(crt_objects_after, &mut input_objs)?;

    report_common_warnings(
        parsed_args.warn_common,
        parsed_args.fatal_warnings,
        &input_objs,
        late_from,
        &shared_lib_syms,
    )?;
    symbols::import_shared_commons(&mut input_objs, late_from, &shared_lib_syms);
    let gnu_stack = gnu_stack_flags(
        parsed_args.z_execstack,
        parsed_args.warn_execstack,
        parsed_args.error_execstack,
        parsed_args.fatal_warnings,
        &input_objs,
    )?;
    push_build_id_note(&mut input_objs, &build_id);
    discard_comdat(&mut input_objs)?;
    let eh_frame = edit_eh_frame(&mut input_objs, false)?;
    let merge_aliases = sections::merge_alloc_sections(&mut input_objs);

    // ── Relaxation ──────────────────────────────────────────────────────
    //
    // Each relaxation trip lays the objects out with the same Phase 2-4 code
    // the final link runs (`link_objects` in probe mode), so every decision
    // is taken against the layout this link will actually produce.
    let link = ExecLink {
        allow_multiple_definition,
        sort_common: parsed_args.sort_common,
        defsym_defs: &defsym_defs,
        shared_lib_syms: &shared_lib_syms,
        is_static,
        interpreter: interpreter.as_deref(),
        actual_needed_libs: &actual_needed_libs,
        rpath: rpath.as_ref(),
        strip_all,
        strip_debug,
        discard_all,
        discard_temporary,
        output_path,
        z_relro: parsed_args.z_relro,
        eh_frame: &eh_frame,
        merge_aliases: &merge_aliases,
        build_id: &build_id,
        gnu_stack,
    };
    relax_inputs(
        &mut input_objs,
        parsed_args.no_relax,
        false,
        parsed_args.z_relro,
        &mut |objs, probe| link_objects(&link, objs, Some(probe)),
    )?;
    link_objects(&link, &input_objs, None)
}

/// Retain object/section indices for relocation provenance while suppressing
/// losing input sections in all later layout and relaxation passes.
fn discard_comdat(input_objs: &mut [(String, ElfObject)]) -> Result<(), String> {
    let plan = linker_common::comdat::plan_comdat_iter(input_objs.iter().map(|(_, obj)| obj));
    if plan.dead.is_empty() {
        return Ok(());
    }
    // Check surviving allocated sites before mutating indices or FDEs.
    for (oi, (_, obj)) in input_objs.iter().enumerate() {
        let uses = linker_common::comdat::discarded_symbol_uses(
            obj,
            |si| plan.dead.contains(&(oi, si)),
            |si| plan.dead.contains(&(oi, si)),
        );
        linker_common::comdat::check_local_uses(obj, uses)?;
    }
    let mut by_object: FxHashMap<usize, FxHashSet<(usize, usize)>> = FxHashMap::default();
    for &(oi, si) in &plan.dead {
        by_object.entry(oi).or_default().insert((0, si));
    }
    for (oi, dead) in by_object {
        let obj = &mut input_objs[oi].1;
        linker_common::prune_dead_fdes(std::slice::from_mut(obj), &dead);
        let needed: FxHashSet<usize> = linker_common::comdat::discarded_symbol_uses(
            obj,
            |si| dead.contains(&(0, si)),
            |si| dead.contains(&(0, si)),
        )
        .map(|(_, index, _)| index)
        .collect();
        for index in needed {
            let sym = &mut obj.symbols[index];
            sym.shndx = SHN_UNDEF;
            sym.value = 0;
            sym.size = 0;
        }
        for (_, si) in dead {
            let section = &mut obj.sections[si];
            section.name.clear();
            section.flags = 0;
            section.size = 0;
            if let Some(relocs) = obj.relocations.get_mut(si) {
                relocs.clear();
            }
        }
    }
    Ok(())
}

/// GNU ld's editing of the `.eh_frame` inputs (`eh_frame_gnu`), in the order
/// `merge_sections` concatenates them: link order (`.eh_frame` has a single
/// input rank).  Runs once, before relaxation; relaxation only changes the
/// values the `.eh_frame` relocations resolve to, never its layout.
fn edit_eh_frame(
    input_objs: &mut [(String, ElfObject)],
    pic: bool,
) -> Result<linker_common::eh_frame_gnu::EhFrameLayout, String> {
    let inputs: Vec<(usize, usize)> = input_objs
        .iter()
        .enumerate()
        .flat_map(|(o, (_, obj))| {
            obj.sections.iter().enumerate().filter_map(move |(s, sec)| {
                let out =
                    super::relocations::output_section_name(&sec.name, sec.sh_type, sec.flags);
                (sec.sh_type != SHT_GROUP && out.as_deref() == Some(".eh_frame")).then_some((o, s))
            })
        })
        .collect();
    let target = linker_common::eh_frame_gnu::EhTarget {
        ptr_size: 8,
        pic,
        aarch64: false,
    };
    linker_common::eh_frame_gnu::edit(input_objs, &inputs, target)
}

/// Run the link's relaxation over the loaded inputs: GNU ld's full
/// relaxation (`relax.rs`) by default, only the mandatory `R_RISCV_ALIGN`
/// trimming under `--no-relax` (bfd forces that pass even then).  `layout`
/// performs one layout of the current objects into the probe.
pub(super) fn relax_inputs(
    input_objs: &mut [(String, ElfObject)],
    no_relax: bool,
    pic: bool,
    relro: bool,
    layout: &mut dyn FnMut(
        &[(String, ElfObject)],
        &mut super::relax::LayoutProbe,
    ) -> Result<(), String>,
) -> Result<(), String> {
    super::reloc::validate_input_relocations(input_objs)?;
    super::relocations::merged_e_flags(input_objs)?;
    if no_relax {
        for (_, obj) in input_objs.iter_mut() {
            super::align::relax_align(obj)?;
        }
        return Ok(());
    }
    if !super::relax::needs_relaxation(input_objs) {
        return Ok(());
    }
    super::relax::relax(input_objs, &mut |objs| {
        let mut probe = super::relax::LayoutProbe {
            relro,
            pic,
            ..Default::default()
        };
        layout(objs, &mut probe)?;
        Ok(probe)
    })
}

/// `PT_GNU_STACK` as GNU ld decides it for RISC-V, whose ABI does not default
/// to an executable stack (`elf_backend_default_execstack` 0): the command
/// line, else the inputs' `.note.GNU-stack` markers (an executable one comes
/// from a nested-function trampoline), else no header at all.
///
/// Also prints GNU ld's executable-stack warning (`--warn-execstack`), so a
/// trampoline that silently widens the program's attack surface is reported
/// exactly as with GNU ld.
fn gnu_stack_flags(
    z_execstack: Option<bool>,
    warn: Option<bool>,
    error: bool,
    fatal_warnings: bool,
    input_objs: &[(String, ElfObject)],
) -> Result<Option<u32>, String> {
    linker_common::stack_note::report_execstack(
        linker_common::stack_note::ExecstackOptions {
            z_execstack,
            warn,
            error,
        },
        fatal_warnings,
        input_objs.iter().map(|(name, o)| (name.as_str(), o)),
    )?;
    Ok(linker_common::stack_note::gnu_stack_flags(
        z_execstack,
        false,
        input_objs.iter().map(|(_, o)| o),
    ))
}

/// The name of the synthetic object holding the `--build-id` note.
pub(super) const BUILD_ID_OBJECT: &str = "<build-id>";

/// `--build-id` (Debian's gcc passes it on every link): the note GNU ld
/// creates, as a linker-made input object whose contents are hashed once the
/// image is final.
fn push_build_id_note(
    input_objs: &mut Vec<(String, ElfObject)>,
    style: &linker_common::build_id::BuildIdStyle,
) {
    if style.is_enabled() {
        input_objs.push((
            BUILD_ID_OBJECT.into(),
            linker_common::build_id::synthetic_note_object_styled(style),
        ));
    }
}

/// What Phases 2-4 of an executable link read besides the objects: fixed for
/// the whole link, so every relaxation trip and the final link agree.
struct ExecLink<'a> {
    allow_multiple_definition: bool,
    sort_common: linker_common::CommonSortOrder,
    defsym_defs: &'a [(String, String)],
    shared_lib_syms: &'a input::SharedLibSyms,
    is_static: bool,
    /// Interpreter payload, or `None` for --no-dynamic-linker.
    interpreter: Option<&'a [u8]>,
    actual_needed_libs: &'a [String],
    rpath: Option<&'a (i64, String)>,
    strip_all: bool,
    strip_debug: bool,
    discard_all: bool,
    discard_temporary: bool,
    output_path: &'a str,
    z_relro: bool,
    eh_frame: &'a linker_common::eh_frame_gnu::EhFrameLayout,
    /// Merged `SHF_MERGE` members and their representatives
    /// (`sections::merge_alloc_sections`).
    merge_aliases: &'a sections::MergeAliases,
    build_id: &'a linker_common::build_id::BuildIdStyle,
    /// `PT_GNU_STACK`'s flags, if the output has one.
    gnu_stack: Option<u32>,
}

/// Phases 2-4 of an executable link.  With `probe`, stop after layout and
/// record it (no DWARF is collected, nothing is relocated or written).
fn link_objects(
    link: &ExecLink,
    input_objs: &[(String, ElfObject)],
    mut probe: Option<&mut super::relax::LayoutProbe>,
) -> Result<(), String> {
    let ExecLink {
        allow_multiple_definition,
        sort_common,
        defsym_defs,
        shared_lib_syms,
        is_static,
        interpreter,
        actual_needed_libs,
        rpath,
        strip_all,
        strip_debug,
        discard_all,
        discard_temporary,
        output_path,
        z_relro,
        eh_frame,
        merge_aliases,
        build_id,
        gnu_stack,
    } = *link;

    // ── Phase 2: Merge sections ─────────────────────────────────────────

    let (mut merged_sections, mut merged_map, input_sec_refs) =
        sections::merge_sections(input_objs, merge_aliases)?;
    let attr_warnings =
        super::attributes::merge_into_output(input_objs, &mut merged_sections, &merged_map)?;
    if probe.is_none() {
        for warning in attr_warnings {
            lccc::cli::stderr_line(format_args!("lccc-ld: warning: {warning}"));
        }
    }
    let mut debug_sections = super::debug::DebugSections::collect(
        input_objs,
        !strip_all && !strip_debug && probe.is_none(),
        probe.is_none(),
    )?;

    // ── Phase 3: Build global symbol table ──────────────────────────────

    let mut sec_mapping: FxHashMap<(usize, usize), (usize, u64)> = FxHashMap::default();
    for r in &input_sec_refs {
        sec_mapping.insert(
            (r.obj_idx, r.sec_idx),
            (r.merged_sec_idx, r.offset_in_merged),
        );
    }
    eh_frame.verify(&sec_mapping)?;

    if let Some(p) = probe.as_deref_mut() {
        p.sec_mapping = sec_mapping.clone();
        p.aliases = merge_aliases.clone();
    }

    let mut global_syms = symbols::build_global_symbols(
        input_objs,
        &sec_mapping,
        &mut merged_sections,
        &mut merged_map,
        allow_multiple_definition,
        sort_common,
    )?;

    // `--defsym ALIAS=TARGET` with an object-defined TARGET makes ALIAS a
    // local definition BEFORE dynamic classification, as GNU ld resolves it:
    // a reference to ALIAS must bind to TARGET, never to a same-named
    // shared-library import (`--defsym=sqrt=test_sqrt` used to keep a
    // `sqrt@GLIBC` JUMP_SLOT -- a crash without -lm, the wrong function
    // with it).
    for (alias, target) in defsym_defs {
        if let Some(target_sym) = global_syms.get(target).filter(|s| s.defined).cloned() {
            global_syms.insert(alias.clone(), target_sym);
        }
    }

    let (plt_symbols, copy_symbols) = if !is_static {
        symbols::mark_plt_and_copy_symbols(&mut global_syms, shared_lib_syms)
    } else {
        (Vec::new(), Vec::new())
    };

    // An alias of a shared-library symbol takes the classified import (its
    // PLT/copy slot), so it is applied after classification.
    for (alias, target) in defsym_defs {
        if let Some(target_sym) = global_syms.get(target).filter(|s| !s.defined).cloned() {
            global_syms.insert(alias.clone(), target_sym);
        }
    }

    if !is_static {
        symbols::check_undefined_symbols(&global_syms, shared_lib_syms)?;
    } else {
        symbols::check_undefined_symbols(&global_syms, &FxHashMap::default())?;
    }

    // General-dynamic access to a variable the executable defines is
    // relaxed to local-exec (`reloc::collect_gd_tls_relax_info`) and needs
    // no `tls_index`; one to an import keeps it, filled by the loader.
    let (wanted_got, local_got_sym_info) = symbols::collect_got_entries(input_objs);
    let got = GotLayout::new(wanted_got.into_iter().filter(|(key, kind)| {
        *kind != GotKind::TlsGd
            || (!local_got_sym_info.contains_key(key)
                && global_syms.get(key).is_some_and(|g| !g.defined))
    }));
    // TLS imports: dynamic symbols reached only through GOT slots.
    let tls_imports: Vec<String> = got
        .entries()
        .filter(|(key, kind, _)| {
            *kind != GotKind::Addr
                && global_syms.get(*key).is_some_and(|g| !g.defined)
                && shared_lib_syms.contains_key(*key)
        })
        .map(|(key, _, _)| key.to_string())
        .fold(Vec::new(), |mut v, k| {
            if !v.contains(&k) {
                v.push(k);
            }
            v
        });

    // Sort sections by canonical order
    let mut sec_indices: Vec<usize> = (0..merged_sections.len()).collect();
    sec_indices.sort_by_key(|&i| {
        let ms = &merged_sections[i];
        section_order(&ms.name, ms.sh_flags)
    });

    // ── Phase 4+: Emit executable ───────────────────────────────────────

    super::emit_exec::emit_executable(
        input_objs,
        &mut merged_sections,
        &mut merged_map,
        &sec_mapping,
        &mut global_syms,
        &got,
        &tls_imports,
        &local_got_sym_info,
        &plt_symbols,
        &copy_symbols,
        &sec_indices,
        actual_needed_libs,
        shared_lib_syms,
        rpath,
        is_static,
        interpreter,
        &mut debug_sections,
        !strip_all,
        discard_all,
        discard_temporary,
        output_path,
        z_relro,
        eh_frame,
        build_id,
        gnu_stack,
        probe,
    )
}

// ── Public entry point: shared library linking ──────────────────────────

/// Link object files into a RISC-V shared library (.so).
///
/// Produces an ET_DYN ELF with base address 0 (position-independent).
/// All defined global symbols are exported to .dynsym.
///
/// `crt_objects_before`/`crt_objects_after` and `implicit_libs` are gcc's
/// `-shared` spec as resolved by the driver (`crti.o crtbeginS.o ...
/// crtendS.o crtn.o`, `-lgcc --as-needed -lgcc_s -lc`); inputs go through
/// the same loading, archive-member extraction, linker-script and
/// DT_NEEDED logic as executables. (Pre-fix the shared path linked no
/// startup objects -- no `__dso_handle`, so `atexit` from libc_nonshared.a
/// was unresolvable -- recorded DT_NEEDED only for user `-l` ELF objects
/// (`-lc`, a linker script, recorded nothing, and `_Unwind_*` from
/// libgcc_s.so.1 never: "undefined symbol: _Unwind_Backtrace" at load
/// time), pulled every member of an archive, and dropped `-rpath`.)
pub fn link_shared(
    object_files: &[&str],
    object_as_needed: &[bool],
    output_path: &str,
    user_args: &[String],
    lib_paths: &[&str],
    crt_objects_before: &[&str],
    crt_objects_after: &[&str],
    implicit_libs: &[&str],
) -> Result<(), String> {
    let parsed_args = linker_common::parse_linker_args(user_args);
    parsed_args.require_gc_report_support(false, "RISC-V")?;
    parsed_args.validate_common_options()?;
    parsed_args.warn_unimplemented_keyword_options(0x1000)?;
    let allow_multiple_definition = parsed_args.allow_multiple_definition();
    let build_id = parsed_args.resolved_build_id_style()?;
    let (strip_all, strip_debug) = (parsed_args.strip_all, parsed_args.strip_debug);
    let discard_all = parsed_args.discard_all;
    let discard_temporary = parsed_args.discard_temporary;
    let rpath = linker_common::rpath_dyn_entry(&parsed_args);

    let mut all_inputs: Vec<String> = Vec::new();
    all_inputs.extend(crt_objects_before.iter().map(|s| s.to_string()));
    all_inputs.extend(object_files.iter().map(|s| s.to_string()));
    all_inputs.extend(parsed_args.extra_object_files);

    let mut lib_search_paths: Vec<String> = parsed_args.extra_lib_paths;
    for p in lib_paths {
        if !lib_search_paths.iter().any(|q| q == p) {
            lib_search_paths.push(p.to_string());
        }
    }
    let mut needed_libs: Vec<String> = parsed_args.libs_to_load;
    linker_common::require_libs(&needed_libs, &lib_search_paths, false)?;
    let implicit_from = needed_libs.len();
    needed_libs.extend(implicit_libs.iter().map(|s| s.to_string()));
    let lib_as_needed = input::libs_as_needed(&needed_libs, implicit_from, &parsed_args.inputs);

    // ── Phase 1: Load inputs, discover shared libs, resolve archives ──

    let mut input_objs: Vec<(String, ElfObject)> = Vec::new();
    let mut inline_archive_paths: Vec<String> = Vec::new();
    let mut positional_shared_libs: Vec<(String, usize)> = Vec::new();
    input::load_input_files(
        &all_inputs,
        &mut input_objs,
        &mut inline_archive_paths,
        &mut positional_shared_libs,
    )?;
    if input_objs.is_empty() && inline_archive_paths.is_empty() {
        return Err("No input files for shared library".to_string());
    }

    let mut defined_syms: FxHashSet<String> = FxHashSet::default();
    let mut undefined_syms: FxHashSet<String> = FxHashSet::default();
    input::collect_initial_symbols(&input_objs, &mut defined_syms, &mut undefined_syms);

    let mut shared_lib_syms = input::SharedLibSyms::default();
    if parsed_args.warn_common {
        shared_lib_syms.record_libraries();
    }
    let late_from = input_objs.len();
    shared_lib_syms.expect_commons(&input_objs);
    let mut needed_sonames: Vec<String> = Vec::new();
    // Positional .so inputs first: link order (see `link_builtin`).
    input::register_positional_shared_libs(
        &positional_shared_libs,
        |path| operand_as_needed(object_files, object_as_needed, &parsed_args.inputs, path),
        &input_objs,
        &mut shared_lib_syms,
        &mut needed_sonames,
    );
    input::discover_shared_lib_symbols(
        &needed_libs,
        &lib_as_needed,
        &lib_search_paths,
        &mut input_objs,
        &mut defined_syms,
        &mut undefined_syms,
        &mut shared_lib_syms,
        &mut needed_sonames,
    );
    // Symbols a shared library provides must not pull archive members.
    let shared_defined: Vec<String> = shared_lib_syms
        .keys()
        .filter(|s| undefined_syms.contains(*s))
        .cloned()
        .collect();
    for s in &shared_defined {
        undefined_syms.remove(s);
    }
    input::resolve_archives(
        &inline_archive_paths,
        &needed_libs,
        false,
        &lib_search_paths,
        &mut input_objs,
        &mut defined_syms,
        &mut undefined_syms,
        &shared_lib_syms,
    );
    // crtend*.o/crtn.o close the link after every library member, as in
    // gcc's spec: crtend's zero terminator ends `.eh_frame` (libgcc's linear
    // FDE search stops there) and crtn's epilogue ends `.init`/`.fini`.
    load_trailing_crt_objects(crt_objects_after, &mut input_objs)?;
    let soname = parsed_args.soname;

    report_common_warnings(
        parsed_args.warn_common,
        parsed_args.fatal_warnings,
        &input_objs,
        late_from,
        &shared_lib_syms,
    )?;
    symbols::import_shared_commons(&mut input_objs, late_from, &shared_lib_syms);
    let gnu_stack = gnu_stack_flags(
        parsed_args.z_execstack,
        parsed_args.warn_execstack,
        parsed_args.error_execstack,
        parsed_args.fatal_warnings,
        &input_objs,
    )?;
    push_build_id_note(&mut input_objs, &build_id);
    discard_comdat(&mut input_objs)?;
    let eh_frame = edit_eh_frame(&mut input_objs, true)?;
    let merge_aliases = sections::merge_alloc_sections(&mut input_objs);

    let link = SharedLink {
        allow_multiple_definition,
        sort_common: parsed_args.sort_common,
        needed_sonames: &needed_sonames,
        shared_lib_syms: &shared_lib_syms,
        soname: soname.as_deref(),
        rpath: rpath.as_ref(),
        strip_all,
        strip_debug,
        discard_all,
        discard_temporary,
        output_path,
        eh_frame: &eh_frame,
        merge_aliases: &merge_aliases,
        build_id: &build_id,
        gnu_stack,
        symbolic: parsed_args.symbolic,
        new_dtags: parsed_args.use_runpath,
    };
    // GNU ld relaxes a shared object too, minus the absolute and pc-relative
    // data rewrites a position-independent image cannot use (`pic`).
    relax_inputs(
        &mut input_objs,
        parsed_args.no_relax,
        true,
        parsed_args.z_relro,
        &mut |objs, probe| link_shared_objects(&link, objs, Some(probe)),
    )?;
    link_shared_objects(&link, &input_objs, None)
}

/// What Phases 2-4 of a shared-library link read besides the objects.
struct SharedLink<'a> {
    allow_multiple_definition: bool,
    sort_common: linker_common::CommonSortOrder,
    needed_sonames: &'a [String],
    shared_lib_syms: &'a input::SharedLibSyms,
    soname: Option<&'a str>,
    rpath: Option<&'a (i64, String)>,
    strip_all: bool,
    strip_debug: bool,
    discard_all: bool,
    discard_temporary: bool,
    output_path: &'a str,
    eh_frame: &'a linker_common::eh_frame_gnu::EhFrameLayout,
    /// Merged `SHF_MERGE` members and their representatives
    /// (`sections::merge_alloc_sections`).
    merge_aliases: &'a sections::MergeAliases,
    build_id: &'a linker_common::build_id::BuildIdStyle,
    /// `PT_GNU_STACK`'s flags, if the output has one.
    gnu_stack: Option<u32>,
    /// `-Bsymbolic*`: which of the library's own definitions bind locally.
    symbolic: linker_common::Symbolic,
    /// `--enable-new-dtags` (lccc's default; `--disable-new-dtags` clears
    /// it): DT_RUNPATH, and DT_FLAGS when a flag is set.
    new_dtags: bool,
}

/// Phases 2-4 of a shared-library link; with `probe`, layout only.
fn link_shared_objects(
    link: &SharedLink,
    input_objs: &[(String, ElfObject)],
    mut probe: Option<&mut super::relax::LayoutProbe>,
) -> Result<(), String> {
    // ── Phase 2: Merge sections ─────────────────────────────────────

    let (mut merged_sections, mut merged_map, input_sec_refs) =
        sections::merge_sections(input_objs, link.merge_aliases)?;
    let attr_warnings =
        super::attributes::merge_into_output(input_objs, &mut merged_sections, &merged_map)?;
    if probe.is_none() {
        for warning in attr_warnings {
            lccc::cli::stderr_line(format_args!("lccc-ld: warning: {warning}"));
        }
    }
    let mut debug_sections = super::debug::DebugSections::collect(
        input_objs,
        !link.strip_all && !link.strip_debug && probe.is_none(),
        probe.is_none(),
    )?;

    // ── Phase 3: Build global symbol table ───────────────────────────

    let mut sec_mapping: FxHashMap<(usize, usize), (usize, u64)> = FxHashMap::default();
    for r in &input_sec_refs {
        sec_mapping.insert(
            (r.obj_idx, r.sec_idx),
            (r.merged_sec_idx, r.offset_in_merged),
        );
    }
    link.eh_frame.verify(&sec_mapping)?;
    if let Some(p) = probe.as_deref_mut() {
        p.sec_mapping = sec_mapping.clone();
        p.aliases = link.merge_aliases.clone();
    }

    let mut global_syms = symbols::build_global_symbols(
        input_objs,
        &sec_mapping,
        &mut merged_sections,
        &mut merged_map,
        link.allow_multiple_definition,
        link.sort_common,
    )?;

    // Identify GOT entries needed
    let (wanted_got, local_got_sym_info) = symbols::collect_got_entries(input_objs);
    let got = GotLayout::new(wanted_got);

    // ── Phase 4+: Emit shared library ───────────────────────────────

    super::emit_shared::emit_shared_library(
        input_objs,
        &mut merged_sections,
        &mut merged_map,
        &sec_mapping,
        &mut global_syms,
        &got,
        &local_got_sym_info,
        link.needed_sonames,
        link.shared_lib_syms,
        link.soname.map(str::to_string),
        link.rpath,
        &mut debug_sections,
        !link.strip_all,
        link.discard_all,
        link.discard_temporary,
        link.output_path,
        link.eh_frame,
        link.build_id,
        link.gnu_stack,
        link.symbolic,
        link.new_dtags,
        probe,
    )
}

/// Append the trailing startup objects (`crtend*.o`, `crtn.o`) once archive
/// members are resolved. They define and reference nothing a library
/// member could need, so loading them last changes no symbol resolution.
fn load_trailing_crt_objects(
    crt_objects_after: &[&str],
    input_objs: &mut Vec<(String, ElfObject)>,
) -> Result<(), String> {
    let paths: Vec<String> = crt_objects_after.iter().map(|s| s.to_string()).collect();
    let (mut archives, mut shared) = (Vec::new(), Vec::new());
    input::load_input_files(&paths, input_objs, &mut archives, &mut shared)?;
    if let Some(p) = archives.first().or(shared.first().map(|(path, _)| path)) {
        return Err(format!("{p}: trailing startup file is not an object"));
    }
    Ok(())
}

/// `--warn-common`: the objects in link order, then the libraries in the
/// order they were read -- the order this linker resolves them in.
/// The `--as-needed` state of a shared object named on the command line:
/// that of its position, else GNU's `--no-as-needed` default (an operand the
/// driver passed through is still one the user named).
/// The `--as-needed` state of the positional shared library `path`: the one
/// the caller recorded for it among `object_files` (the standalone linker's
/// operands; the last mention wins), else the one it was named under in the
/// arguments (`positional_as_needed`).
fn operand_as_needed(
    object_files: &[&str],
    object_as_needed: &[bool],
    inputs: &[linker_common::InputItem],
    path: &str,
) -> bool {
    object_files
        .iter()
        .rposition(|&f| f == path)
        .and_then(|i| object_as_needed.get(i).copied())
        .unwrap_or_else(|| positional_as_needed(inputs, path))
}

fn positional_as_needed(inputs: &[linker_common::InputItem], path: &str) -> bool {
    inputs
        .iter()
        .rev()
        .find(|it| !it.is_lib && it.name == path)
        .is_some_and(|it| it.as_needed)
}

/// `--warn-common` in this linker's link order: the objects read before the
/// libraries (`input_objs[..late_from]`), the libraries in the link, then
/// the archive members and trailing objects read after them.
fn report_common_warnings(
    warn_common: bool,
    fatal_warnings: bool,
    input_objs: &[(String, ElfObject)],
    late_from: usize,
    shared_lib_syms: &input::SharedLibSyms,
) -> Result<(), String> {
    if !warn_common {
        return Ok(());
    }
    let mut common = linker_common::warn_common::CommonDiagnostics::default();
    let (early, late) = input_objs.split_at(late_from);
    for (_, obj) in early {
        common.add_object(obj);
    }
    shared_lib_syms.replay_libraries(&mut common);
    for (_, obj) in late {
        common.add_object(obj);
    }
    linker_common::warn_common::report_common_warnings(&common.into_warnings(), fatal_warnings)
}

#[cfg(test)]
mod tests {
    use super::link_builtin;

    #[test]
    fn pie_is_rejected_instead_of_emitting_fixed_address_exec() {
        let args = ["-pie".to_owned()];
        let error = link_builtin(&[], &[], "unused-output", &args, &[], &[], &[], &[])
            .expect_err("RISC-V PIE output is not implemented");
        assert!(error.contains("-pie"));
        assert!(error.contains("RISC-V"));
        assert!(error.contains("fixed-address ET_EXEC"));
    }
}
