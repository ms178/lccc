//! AArch64 linker orchestration.
//!
//! Contains the two public entry points (`link_builtin` and `link_shared`) that
//! orchestrate the linking pipeline: load inputs, resolve symbols, merge sections,
//! build PLT/GOT, and dispatch to the appropriate ELF emission path.

use crate::common::fx_hash::{FxHashMap, FxHashSet};
use std::path::Path;

use super::elf::*;
use super::emit_dynamic::emit_dynamic_executable;
use super::emit_shared::emit_shared_library;
use super::emit_static::emit_executable;
use super::input::{
    load_file, load_file_as_needed, load_library_as_needed, resolve_lib, resolve_lib_prefer_shared,
};
use super::plt_got::create_plt_got;
use super::types::{GlobalSymbol, INTERP};
use crate::backend::linker_common;
use linker_common::OutputSection;

// ── Public entry point ─────────────────────────────────────────────────

/// Link AArch64 object files into an ELF executable (pre-resolved CRT/library variant).
///
/// Supports both static and dynamic linking. When `is_static` is false, shared
/// libraries are loaded and PLT/GOT/.dynamic sections are generated for dynamic
/// symbol references.
pub fn link_builtin(
    object_files: &[&str],
    object_as_needed: &[bool],
    output_path: &str,
    user_args: &[String],
    lib_paths: &[&str],
    needed_libs: &[&str],
    crt_objects_before: &[&str],
    crt_objects_after: &[&str],
    is_static: bool,
) -> Result<(), String> {
    if std::env::var("LINKER_DEBUG").is_ok() {
        lccc::cli::stderr_line(format_args!(
            "arm linker: object_files={:?} output={} user_args={:?} static={}",
            object_files, output_path, user_args, is_static
        ));
    }
    let mut objects = linker_common::ObjectSet::new();
    let mut globals: FxHashMap<String, GlobalSymbol> = FxHashMap::default();
    let mut needed_sonames: Vec<String> = Vec::new();

    let all_lib_paths: Vec<String> = lib_paths.iter().map(|s| s.to_string()).collect();

    let parsed_common = linker_common::parse_linker_args(user_args);
    if parsed_common.is_pie {
        return Err(
            "-pie is unsupported for AArch64 executables: this linker emits fixed-address ET_EXEC output"
                .to_owned(),
        );
    }
    objects.set_allow_multiple_definition(parsed_common.allow_multiple_definition());
    parsed_common.validate_common_options()?;
    parsed_common.warn_unimplemented_keyword_options(super::types::PAGE_SIZE)?;
    if parsed_common.warn_common {
        objects.enable_warn_common();
    }
    let rpath = linker_common::rpath_dyn_entry(&parsed_common);
    let mut export_dynamic = parsed_common.export_dynamic;
    for arg in user_args {
        if arg == "-rdynamic" {
            export_dynamic = true;
        }
        if let Some(wl_arg) = arg.strip_prefix("-Wl,") {
            for part in wl_arg.split(',') {
                if part == "--export-dynamic" || part == "-export-dynamic" || part == "-E" {
                    export_dynamic = true;
                }
            }
        }
    }

    // Load CRT objects before user objects
    for path in crt_objects_before {
        if Path::new(path).exists() {
            load_file(
                path,
                &mut objects,
                &mut globals,
                &mut needed_sonames,
                &all_lib_paths,
                is_static,
            )?;
        }
    }

    // Load user object files, each with the `--as-needed` state it was
    // named under (`linker_common::object_as_needed`).
    let as_needed_for =
        |path_or_name: &str| linker_common::input_as_needed(&parsed_common.inputs, path_or_name);
    for (i, path) in object_files.iter().enumerate() {
        load_file_as_needed(
            path,
            &mut objects,
            &mut globals,
            &mut needed_sonames,
            &all_lib_paths,
            is_static,
            linker_common::object_as_needed(object_as_needed, i, &parsed_common.inputs, path),
        )?;
    }

    // Parse user_args for -l, -L, bare files, etc.
    // One `-Wl,` stream, as GNU ld sees it: `-Wl,-L -Wl,DIR` and
    // `-Wl,--version-script -Wl,v.map` keep the value with its option.
    let joined = linker_common::join_split_wl_values(user_args);
    let args: Vec<&str> = joined.iter().map(|s| s.as_str()).collect();
    let mut defsym_defs: Vec<(String, String)> = Vec::new();
    let mut extra_lib_paths: Vec<String> = Vec::new();
    let mut gc_sections = parsed_common.gc_sections;
    let mut arg_i = 0;
    while arg_i < args.len() {
        let arg = args[arg_i];
        if let Some(path) = arg.strip_prefix("-L") {
            let p = if path.is_empty() && arg_i + 1 < args.len() {
                arg_i += 1;
                args[arg_i]
            } else {
                path
            };
            extra_lib_paths.push(p.to_string());
        } else if let Some(lib) = arg.strip_prefix("-l") {
            let l = if lib.is_empty() && arg_i + 1 < args.len() {
                arg_i += 1;
                args[arg_i]
            } else {
                lib
            };
            let resolver = if is_static {
                resolve_lib
            } else {
                resolve_lib_prefer_shared
            };
            let mut combined = extra_lib_paths.clone();
            combined.extend(all_lib_paths.iter().cloned());
            let lib_path =
                resolver(l, &combined).ok_or_else(|| linker_common::cannot_find_lib(l))?;
            load_library_as_needed(
                &lib_path,
                &mut objects,
                &mut globals,
                &mut needed_sonames,
                &combined,
                is_static,
                as_needed_for(l),
            )?;
        } else if let Some(wl_arg) = arg.strip_prefix("-Wl,") {
            let parts: Vec<&str> = wl_arg.split(',').collect();
            let mut j = 0;
            while j < parts.len() {
                let part = parts[j];
                let search = linker_common::search_option(part, parts.get(j + 1).copied());
                if let Some((_, true)) = search {
                    j += 1;
                }
                if let Some((linker_common::SearchOption::Dir(lpath), _)) = search {
                    extra_lib_paths.push(lpath.to_string());
                } else if let Some((linker_common::SearchOption::Lib(lib), _)) = search {
                    let resolver = if is_static {
                        resolve_lib
                    } else {
                        resolve_lib_prefer_shared
                    };
                    let mut combined = extra_lib_paths.clone();
                    combined.extend(all_lib_paths.iter().cloned());
                    let lib_path = resolver(lib, &combined)
                        .ok_or_else(|| linker_common::cannot_find_lib(lib))?;
                    load_library_as_needed(
                        &lib_path,
                        &mut objects,
                        &mut globals,
                        &mut needed_sonames,
                        &combined,
                        is_static,
                        as_needed_for(lib),
                    )?;
                } else if let Some(defsym_arg) = part.strip_prefix("--defsym=") {
                    // --defsym=SYMBOL=EXPR: define a symbol alias
                    // TODO: only supports symbol-to-symbol aliasing, not arbitrary expressions
                    if let Some(eq_pos) = defsym_arg.find('=') {
                        defsym_defs.push((
                            defsym_arg[..eq_pos].to_string(),
                            defsym_arg[eq_pos + 1..].to_string(),
                        ));
                    }
                } else if part == "--defsym" && j + 1 < parts.len() {
                    // Two-argument form: --defsym SYM=VAL
                    j += 1;
                    let defsym_arg = parts[j];
                    if let Some(eq_pos) = defsym_arg.find('=') {
                        defsym_defs.push((
                            defsym_arg[..eq_pos].to_string(),
                            defsym_arg[eq_pos + 1..].to_string(),
                        ));
                    }
                } else if part == "--gc-sections" {
                    gc_sections = true;
                } else if part == "--no-gc-sections" {
                    gc_sections = false;
                } else if linker_common::VALUE_TAKING.contains(&part)
                    || linker_common::binary_input::VALUE_WORDS.contains(&part)
                {
                    // The next word is this option's value, not a file.
                    j += 1;
                } else if !part.starts_with('-') && Path::new(part).exists() {
                    // A file operand inside `-Wl,` (`-Wl,extra.o`, the
                    // wrapper object of `-Wl,-b,binary,F`) is linked in
                    // place, like one outside it (`parse_linker_args` does
                    // the same for the other paths).
                    load_file_as_needed(
                        part,
                        &mut objects,
                        &mut globals,
                        &mut needed_sonames,
                        &all_lib_paths,
                        is_static,
                        as_needed_for(part),
                    )?;
                }
                j += 1;
            }
        } else if !arg.starts_with('-') && Path::new(arg).exists() {
            load_file_as_needed(
                arg,
                &mut objects,
                &mut globals,
                &mut needed_sonames,
                &all_lib_paths,
                is_static,
                as_needed_for(arg),
            )?;
        }
        arg_i += 1;
    }

    // Build combined library search paths: user -L first, then system paths
    let mut combined_lib_paths: Vec<String> = extra_lib_paths;
    combined_lib_paths.extend(all_lib_paths.iter().cloned());

    // Load default libraries in a group (like ld's --start-group)
    if !needed_libs.is_empty() {
        let resolver = if is_static {
            resolve_lib
        } else {
            resolve_lib_prefer_shared
        };
        let mut lib_paths_resolved: Vec<String> = Vec::new();
        for lib_name in needed_libs {
            if let Some(lib_path) = resolver(lib_name, &combined_lib_paths) {
                if !lib_paths_resolved.contains(&lib_path) {
                    lib_paths_resolved.push(lib_path);
                }
            }
        }
        let mut changed = true;
        while changed {
            changed = false;
            let prev_count = objects.len();
            for lib_path in &lib_paths_resolved {
                load_library_as_needed(
                    lib_path,
                    &mut objects,
                    &mut globals,
                    &mut needed_sonames,
                    &combined_lib_paths,
                    is_static,
                    true,
                )?;
            }
            if objects.len() != prev_count {
                changed = true;
            }
        }
    }

    // crtend.o/crtn.o close the link after every library member, as in
    // gcc's spec: crtend's zero terminator ends `.eh_frame` (libgcc's linear
    // FDE search stops there) and crtn's epilogue ends `.init`/`.fini`.
    for path in crt_objects_after {
        if Path::new(path).exists() {
            load_file(
                path,
                &mut objects,
                &mut globals,
                &mut needed_sonames,
                &all_lib_paths,
                is_static,
            )?;
        }
    }

    linker_common::warn_common::report_common_warnings(
        &objects.take_common_warnings(),
        parsed_common.fatal_warnings,
    )?;

    // For dynamic linking, resolve remaining undefined symbols against system libs.
    // Only when gcc's default libraries were requested: the driver passes
    // none under `-nostdlib`/`-nodefaultlibs`, and the standalone lccc-ld
    // none at all (its caller lists `-lc` etc.).  GNU ld never resolves
    // against a library absent from the command line, so without this
    // guard `-nostdlib` code calling `puts` linked against libc.so.6
    // instead of failing as it does with GCC (i686/RISC-V already failed).
    if !is_static && !needed_libs.is_empty() {
        let default_libs = [
            "libc.so.6",
            "libm.so.6",
            "libgcc_s.so.1",
            "ld-linux-aarch64.so.1",
        ];
        linker_common::resolve_dynamic_symbols_elf64(
            &mut globals,
            &mut needed_sonames,
            &combined_lib_paths,
            &default_libs,
        )?;
    }

    if parsed_common.trace_files {
        for obj in objects.iter() {
            lccc::cli::stdout_line(format_args!("{}", obj.source_name));
        }
        for soname in &needed_sonames {
            lccc::cli::stdout_line(format_args!("{soname}"));
        }
    }

    // Apply --defsym definitions: aliases are resolved here; constants and
    // expressions are evaluated after layout in the emitter (same design as
    // the x86-64 linker — classification lives in linker_common::defsym).
    let pending_defsyms = apply_defsyms(&mut globals, &defsym_defs)?;

    linker_common::merge_object_visibility(&objects, &mut globals);
    let comdat_plan = linker_common::comdat::plan_comdat(&objects);
    let mut dead_sections = comdat_plan.dead.clone();
    if gc_sections {
        let mut roots = parsed_common.undefined_symbols.clone();
        roots.extend(parsed_common.entry_symbol.iter().cloned());
        let collected = linker_common::gc_collect_sections_elf64_full(
            &objects,
            &roots,
            &FxHashSet::default(),
            &comdat_plan.dead,
        );
        if parsed_common.print_gc_sections {
            linker_common::report_gc_sections(&objects, &collected);
        }
        dead_sections.extend(collected);
    }

    // When gc-sections is active, remove globals that only exist in dead sections
    if gc_sections {
        let mut referenced_from_live: FxHashSet<String> = FxHashSet::default();
        for (obj_idx, obj) in objects.iter().enumerate() {
            for (sec_idx, relas) in obj.relocations.iter().enumerate() {
                if dead_sections.contains(&(obj_idx, sec_idx)) {
                    continue;
                }
                for rela in relas {
                    if (rela.sym_idx as usize) < obj.symbols.len() {
                        let sym = &obj.symbols[rela.sym_idx as usize];
                        if !sym.name.is_empty() {
                            referenced_from_live.insert(sym.name.to_string());
                        }
                    }
                }
            }
        }
        globals.retain(|name, sym| {
            sym.defined_in.is_some()
                || sym.is_dynamic
                || (sym.info >> 4) == STB_WEAK
                || referenced_from_live.contains(name)
        });
    }

    // Reject truly undefined symbols (weak undefined are allowed)
    let mut unresolved = Vec::new();
    for (name, sym) in &globals {
        if sym.defined_in.is_none() && !sym.is_dynamic && sym.section_idx == SHN_UNDEF {
            let binding = sym.info >> 4;
            if binding != STB_WEAK && !linker_common::is_linker_defined_symbol(name) {
                unresolved.push(name.clone());
            }
        }
    }
    if !unresolved.is_empty() {
        unresolved.sort();
        unresolved.truncate(20);
        return Err(format!(
            "undefined symbols: {}",
            unresolved
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    linker_common::comdat::check_local_references(&objects, &comdat_plan.dead, &dead_sections)?;

    // Prune FDEs whose functions were collected (see `eh_frame::prune_dead_fdes`).
    linker_common::prune_dead_fdes(&mut objects, &dead_sections);

    // Merge sections (skip dead sections when gc-sections is active)
    let mut output_sections: Vec<OutputSection> = Vec::new();
    let mut section_map: FxHashMap<(usize, usize), (usize, u64)> = FxHashMap::default();
    linker_common::merge_sections_elf64_gc(
        &objects,
        &mut output_sections,
        &mut section_map,
        &dead_sections,
    );
    // DWARF sections follow every allocated one, unloaded (see `debug.rs`).
    if !parsed_common.strip_all && !parsed_common.strip_debug {
        linker_common::merge_debug_sections_elf64(
            &objects,
            &mut output_sections,
            &mut section_map,
            &dead_sections,
        )?;
    }

    // Allocate COMMON symbols in the order requested by --sort-common.
    linker_common::allocate_common_symbols_elf64(
        &mut globals,
        &mut output_sections,
        parsed_common.sort_common,
    )?;

    // Check if we have any dynamic symbols
    let has_dynamic_syms = globals.values().any(|g| g.is_dynamic);

    if has_dynamic_syms && !is_static {
        // Create PLT/GOT for dynamic symbols
        let (plt_names, got_entries) = create_plt_got(&objects, &mut globals);
        let interpreter = parsed_common.requested_interpreter(INTERP)?;

        // Emit dynamically-linked executable
        emit_dynamic_executable(
            &objects,
            &mut globals,
            &mut output_sections,
            &section_map,
            &plt_names,
            &got_entries,
            &needed_sonames,
            output_path,
            export_dynamic,
            rpath.as_ref(),
            &pending_defsyms,
            parsed_common.strip_all,
            parsed_common.discard_all,
            parsed_common.discard_temporary,
            interpreter.as_deref(),
        )
    } else {
        // Fall back to static emit
        emit_executable(
            &objects,
            &mut globals,
            &mut output_sections,
            &section_map,
            output_path,
            &pending_defsyms,
            parsed_common.strip_all,
            parsed_common.discard_all,
            parsed_common.discard_temporary,
        )
    }
}

// ── Shared library output ────────────────────────────────────────────

/// Create a shared library (.so) from object files.
///
/// `crt_objects_before`/`crt_objects_after` and `implicit_libs` are gcc's
/// `-shared` spec as resolved by the driver (`crti.o crtbeginS.o ...
/// crtendS.o crtn.o`, `-lgcc -lgcc_s -lc`, shared objects as-needed).
/// (Pre-fix none were linked: no `__dso_handle`, and `_Unwind_*` from
/// libgcc_s.so.1 got no DT_NEEDED -- "undefined symbol:
/// _Unwind_GetRegionStart" when the library was loaded.)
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
    let mut objects = linker_common::ObjectSet::new();
    let mut globals: FxHashMap<String, GlobalSymbol> = FxHashMap::default();
    let mut needed_sonames: Vec<String> = Vec::new();
    let lib_path_strings: Vec<String> = lib_paths.iter().map(|s| s.to_string()).collect();

    let parsed_args = linker_common::parse_linker_args(user_args);
    parsed_args.require_gc_report_support(false, "AArch64 shared")?;
    objects.set_allow_multiple_definition(parsed_args.allow_multiple_definition());
    parsed_args.validate_common_options()?;
    parsed_args.warn_unimplemented_keyword_options(super::types::PAGE_SIZE)?;
    if parsed_args.warn_common {
        objects.enable_warn_common();
    }
    let rpath = linker_common::rpath_dyn_entry(&parsed_args);
    // GNU ld and LLD never put PT_INTERP in a `-shared` output, even if it
    // defines `_start` or receives `--dynamic-linker`.
    let soname = parsed_args.soname.clone();
    let defsym_defs = parsed_args.defsym_defs.clone();

    let as_needed_for =
        |path_or_name: &str| linker_common::input_as_needed(&parsed_args.inputs, path_or_name);
    // The driver's objects (or the standalone linker's operands, each with
    // the state it was named under), then the files among `user_args`.
    let operands = object_files.iter().enumerate().map(|(i, &path)| {
        (
            path,
            linker_common::object_as_needed(object_as_needed, i, &parsed_args.inputs, path),
        )
    });
    let named = parsed_args
        .extra_object_files
        .iter()
        .map(|path| (path.as_str(), as_needed_for(path)));
    let crt = crt_objects_before
        .iter()
        .map(|&path| (path, as_needed_for(path)));
    for (path, as_needed) in crt.chain(operands).chain(named) {
        load_file_as_needed(
            path,
            &mut objects,
            &mut globals,
            &mut needed_sonames,
            &lib_path_strings,
            false,
            as_needed,
        )?;
    }

    let mut all_lib_paths: Vec<String> = parsed_args.extra_lib_paths.clone();
    all_lib_paths.extend(lib_path_strings.iter().cloned());

    // User libraries first, then gcc's (`... -lfoo -lgcc -lgcc_s -lc`), as
    // one group re-scanned until no archive member is added. A missing user
    // library is an error; a missing default is not.
    linker_common::require_libs(&parsed_args.libs_to_load, &all_lib_paths, false)?;
    let mut lib_paths_resolved: Vec<String> = Vec::new();
    for lib_name in parsed_args
        .libs_to_load
        .iter()
        .map(String::as_str)
        .chain(implicit_libs.iter().copied())
    {
        if let Some(lib_path) = resolve_lib_prefer_shared(lib_name, &all_lib_paths)
            && !lib_paths_resolved.contains(&lib_path)
        {
            lib_paths_resolved.push(lib_path);
        }
    }
    let mut changed = !lib_paths_resolved.is_empty();
    while changed {
        let prev_count = objects.len();
        for lib_path in &lib_paths_resolved {
            load_library_as_needed(
                lib_path,
                &mut objects,
                &mut globals,
                &mut needed_sonames,
                &all_lib_paths,
                false,
                as_needed_for(lib_path),
            )?;
        }
        changed = objects.len() != prev_count;
    }
    for path in crt_objects_after {
        load_file(
            path,
            &mut objects,
            &mut globals,
            &mut needed_sonames,
            &lib_path_strings,
            false,
        )?;
    }

    linker_common::warn_common::report_common_warnings(
        &objects.take_common_warnings(),
        parsed_args.fatal_warnings,
    )?;

    // Select COMDAT members even when this link does not run section GC.
    let discarded = linker_common::comdat::plan_comdat(&objects).dead;
    linker_common::comdat::check_local_references(&objects, &discarded, &discarded)?;
    if !discarded.is_empty() {
        linker_common::prune_dead_fdes(&mut objects, &discarded);
    }
    let mut output_sections: Vec<OutputSection> = Vec::new();
    let mut section_map: FxHashMap<(usize, usize), (usize, u64)> = FxHashMap::default();
    linker_common::merge_sections_elf64_gc(
        &objects,
        &mut output_sections,
        &mut section_map,
        &discarded,
    );
    if !parsed_args.strip_all && !parsed_args.strip_debug {
        linker_common::merge_debug_sections_elf64(
            &objects,
            &mut output_sections,
            &mut section_map,
            &discarded,
        )?;
    }
    // Allocate COMMON symbols in the order requested by --sort-common.
    linker_common::allocate_common_symbols_elf64(
        &mut globals,
        &mut output_sections,
        parsed_args.sort_common,
    )?;

    // Resolve undefined symbols against system shared libraries to discover
    // NEEDED dependencies. Without this, the shared library would be missing
    // DT_NEEDED entries for libc.so.6 etc., causing the dynamic linker to
    // fail to resolve PLT symbols at runtime.
    // Only when gcc's default libraries were requested: the driver passes
    // no implicit libs under `-nostdlib`/`-nodefaultlibs`, and the standalone lccc-ld
    // none at all (its caller lists `-lc` etc.).  GNU ld never resolves
    // against a library absent from the command line, so without this
    // guard `-nostdlib` code calling `puts` linked against libc.so.6
    // instead of failing as it does with GCC (i686/RISC-V already failed).
    if !implicit_libs.is_empty() {
        resolve_dynamic_symbols_for_shared(&objects, &globals, &mut needed_sonames, &all_lib_paths);
    }

    // gABI visibility merge (PR #821 F2): the most constraining STV_* of
    // every reference AND the definition applies to the output symbol, so a
    // hidden declaration in one TU constrains a default definition in
    // another regardless of input order.  It runs AFTER the dynamic
    // resolution above because a replaced entry (is_dynamic) must not wipe
    // the constraint a hidden input reference put on the symbol — the ADR
    // predicate rejects exactly that case.  The shared emitter consumes the
    // merged value for its export decision, the dynsym st_other byte and
    // the ADR admission predicate — the same binding decision everywhere,
    // instead of a per-emitter name-only side table.
    linker_common::merge_object_visibility(&objects, &mut globals);

    // --defsym: aliases resolve here; expressions evaluate in the emitter
    // after layout (same design as the x86-64 linker).
    let pending_defsyms = apply_defsyms(&mut globals, &defsym_defs)?;

    // Emit shared library
    emit_shared_library(
        &objects,
        &mut globals,
        &mut output_sections,
        &section_map,
        &needed_sonames,
        output_path,
        soname,
        rpath.as_ref(),
        &pending_defsyms,
        parsed_args.strip_all,
        parsed_args.discard_all,
        parsed_args.discard_temporary,
    )
}

/// Apply `--defsym` definitions (GNU `ld --defsym` semantics).
///
/// Mirrors the x86-64 linker's `apply_defsyms`: an expression that
/// references only symbols already defined in the link is evaluated
/// immediately; any other expression is recorded in `pending` and must be
/// evaluated by the emitter after layout, via `evaluate_pending_defsyms`.
/// (This matters for symbols defined by link-time mechanisms — e.g.
/// `_etext`, which is computed from the final section layout.)
fn apply_defsyms(
    globals: &mut FxHashMap<String, GlobalSymbol>,
    defs: &[(String, String)],
) -> Result<Vec<(String, String, usize)>, String> {
    use crate::backend::linker_common::defsym::{self, Defsym, DefsymError};
    let mut pending: Vec<(String, String, usize)> = Vec::new();
    for (pos, (name, expr)) in defs.iter().enumerate() {
        let index = pos + 1;
        // "Defined" means the same thing it means to the undefined-symbol
        // check: the symbol belongs to some object, or is one this linker
        // created (defined_in == Some(usize::MAX)). Layout-derived magic
        // symbols (`_etext`, `end`, …) count as defined even though they
        // only exist after layout — GNU ld resolves them during expression
        // evaluation, and so do we (see `defsym::is_linker_defined`).
        let classified = defsym::classify(expr, |n| {
            globals.get(n).is_some_and(|g| g.defined_in.is_some()) || defsym::is_linker_defined(n)
        })
        .map_err(|e| e.gnu_message(index))?;
        let value = match classified {
            // Alias: copy the target's whole definition, exactly as the old
            // alias-only loop did. A target only the linker defines (a magic
            // symbol) has no address until layout, so it is deferred to
            // evaluation like an expression.
            Defsym::Alias(target) => {
                match globals.get(&target) {
                    Some(sym) if sym.defined_in.is_some() => {
                        if sym.is_dynamic {
                            // GNU ld: a symbol visible only through a shared
                            // library is not "defined in this link", so
                            // aliasing it is an undefined-symbol error.
                            return Err(DefsymError::UndefinedSymbol(target).gnu_message(index));
                        }
                        globals.insert(name.clone(), sym.clone());
                        continue;
                    }
                    _ => {
                        // Linker language symbol (`_etext`, `end`, …): the
                        // arm's 0 becomes the usual placeholder (defined,
                        // ABS) below, so the undefined-symbol check and the
                        // PLT/GOT need scan see it;
                        // `evaluate_pending_defsyms` overwrites the value
                        // after layout.
                        pending.push((name.clone(), target, index));
                        0
                    }
                }
            }
            Defsym::Constant(v) => v,
            Defsym::Expression(e) => {
                pending.push((name.clone(), e, index));
                0
            }
        };
        globals.insert(
            name.clone(),
            GlobalSymbol {
                value,
                size: 0,
                info: (STB_GLOBAL << 4) | STT_NOTYPE,
                defined_in: Some(usize::MAX),
                section_idx: SHN_ABS,
                allocated_common: false,
                from_lib: None,
                plt_idx: None,
                got_idx: None,
                is_dynamic: false,
                copy_reloc: false,
                lib_sym_value: 0,
                lib_in_exec: false,
                visibility: crate::backend::elf::STV_DEFAULT,
            },
        );
    }
    Ok(pending)
}

/// Evaluate defsym expressions that were deferred until after layout.
///
/// Call from the emitter, after section addresses and standard symbols
/// (`_etext`, `end`, …) are known, before any section content is emitted.
/// GNU `ld` evaluates expressions the same way — after layout — so
/// `--defsym k=_etext` and any arithmetic over defined symbols produce
/// GNU-identical values.
pub(super) fn evaluate_pending_defsyms(
    globals: &mut FxHashMap<String, GlobalSymbol>,
    pending: &[(String, String, usize)],
) -> Result<(), String> {
    use crate::backend::linker_common::defsym;
    for (name, expr, index) in pending {
        let value = defsym::eval_with_symbols(expr, &|n| {
            globals
                .get(n)
                .and_then(|g| g.defined_in.is_some().then_some(g.value))
        })
        .map_err(|err| err.gnu_message(*index))?;
        let entry = globals
            .get_mut(name)
            .ok_or_else(|| format!("--defsym {name}: symbol vanished before evaluation"))?;
        entry.value = value;
        entry.defined_in = Some(usize::MAX);
        entry.section_idx = SHN_ABS;
    }
    Ok(())
}

/// Discover NEEDED shared library dependencies for a shared library build.
/// Scans object file relocations for CALL26/JUMP26 references to undefined symbols
/// and searches system libraries to find which .so files provide them.
fn resolve_dynamic_symbols_for_shared(
    objects: &[ElfObject],
    globals: &FxHashMap<String, GlobalSymbol>,
    needed_sonames: &mut Vec<String>,
    lib_paths: &[String],
) {
    // Collect undefined symbol names referenced by function calls
    let mut undefined: Vec<String> = Vec::new();
    for obj in objects.iter() {
        for sec_relas in &obj.relocations {
            for rela in sec_relas {
                let si = rela.sym_idx as usize;
                if si >= obj.symbols.len() {
                    continue;
                }
                let sym = &obj.symbols[si];
                if sym.name.is_empty() || sym.is_local() {
                    continue;
                }
                let is_undef = if let Some(g) = globals.get(sym.name.as_str()) {
                    g.is_dynamic || (g.defined_in.is_none() && g.section_idx == SHN_UNDEF)
                } else {
                    sym.is_undefined()
                };
                if is_undef && !undefined.iter().any(|u| u == sym.name.as_str()) {
                    undefined.push(sym.name.to_string());
                }
            }
        }
    }
    if undefined.is_empty() {
        return;
    }

    let lib_names = [
        "libc.so.6",
        "libm.so.6",
        "libpthread.so.0",
        "libdl.so.2",
        "librt.so.1",
        "ld-linux-aarch64.so.1",
    ];
    let mut libs: Vec<String> = Vec::new();
    for lib_name in &lib_names {
        for dir in lib_paths {
            let candidate = format!("{}/{}", dir, lib_name);
            if Path::new(&candidate).exists() {
                libs.push(candidate);
                break;
            }
        }
    }
    for lib_path in &libs {
        let data = match std::fs::read(lib_path) {
            Ok(d) => d,
            Err(_) => continue,
        };
        let soname = linker_common::parse_soname(&data).unwrap_or_else(|| {
            Path::new(lib_path)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()
        });
        if needed_sonames.contains(&soname) {
            continue;
        }
        let dyn_syms = match linker_common::parse_shared_library_symbols(&data, lib_path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let provides_any = undefined
            .iter()
            .any(|name| dyn_syms.iter().any(|ds| ds.name == *name));
        if provides_any {
            needed_sonames.push(soname);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::link_builtin;

    #[test]
    fn pie_is_rejected_instead_of_emitting_fixed_address_exec() {
        let args = ["-pie".to_owned()];
        let error = link_builtin(&[], &[], "unused-output", &args, &[], &[], &[], &[], false)
            .expect_err("AArch64 PIE output is not implemented");
        assert!(error.contains("-pie"));
        assert!(error.contains("AArch64"));
        assert!(error.contains("fixed-address ET_EXEC"));
    }
}
