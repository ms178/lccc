//! Linker-script-driven ELF executable emission (x86-64).
//!
//! Implements the layout semantics of GNU ld for full `SECTIONS` scripts:
//! the location counter walks the script top-to-bottom, input sections are
//! assigned to output sections by glob pattern (first match wins, in script
//! order), symbols are defined at their point of assignment, PHDRS are
//! honored, and `AT()` gives independent load addresses (LMA).
//!
//! This is what links the Linux kernel's `vmlinux.lds`. It produces a fully
//! static ET_EXEC image with no dynamic sections; relocation types are the
//! static x86-64 set (PC32/PLT32/32/32S/64 and TLS LE forms).

use crate::backend::elf::{
    SHF_EXCLUDE, SHN_LORESERVE, STT_NOTYPE, elf64_sym_entry, push_strtab_name,
};
use crate::common::fx_hash::{FxHashMap, FxHashSet};

use super::elf::*;
use super::reloc_field::{self, w8_checked, w16_checked, w32_checked};
use crate::backend::linker_common::defsym;
use crate::backend::linker_common::{
    self,
    linker_script::{
        self, AssignOp, Assignment, EvalCtx, EvalError, InputSpec, LinkerScript, OutputSecDef,
        SecItem, SectionsItem, SortKind, eval_expr, glob_match,
    },
};

mod loads;

type Object = linker_common::Elf64Object;

const PT_LOAD_: u32 = 1;
const PT_TLS_: u32 = 7;
const PT_NOTE_: u32 = 4;
const PT_GNU_PROPERTY_: u32 = 0x6474e553;

/// ELF section permission bits and program-header bits have different positions.
fn section_segment_permissions(flags: u64) -> u32 {
    4 | if flags & SHF_WRITE_ != 0 { 2 } else { 0 }
        | if flags & SHF_EXECINSTR_ != 0 { 1 } else { 0 }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScriptMachine {
    X86_64,
    I386,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ScriptExprHome {
    Absolute,
    Section(String),
    /// The expression is relocatable, but its output section is not known yet
    /// (for example `marker = .` before the first output-section command).
    Unresolved,
}

/// Classify the section-relative semantics of an assignment expression made
/// at SECTIONS scope.  GNU ld does not decide this from the final numeric
/// address: `end = .` after an output section remains section-relative, while
/// `size = end - start` and `ABSOLUTE(.)` are SHN_ABS.
fn script_expr_home(
    expr: &linker_script::Expr,
    dot_home: Option<&str>,
    sym_home: &FxHashMap<String, String>,
    absolute_syms: &FxHashSet<String>,
) -> ScriptExprHome {
    use linker_script::{BinOp, Expr};

    let recurse = |e| script_expr_home(e, dot_home, sym_home, absolute_syms);
    match expr {
        Expr::Dot => dot_home
            .map(|name| ScriptExprHome::Section(name.to_string()))
            .unwrap_or(ScriptExprHome::Unresolved),
        Expr::Sym(name) => {
            if let Some(home) = sym_home.get(name) {
                ScriptExprHome::Section(home.clone())
            } else if absolute_syms.contains(name) {
                ScriptExprHome::Absolute
            } else {
                ScriptExprHome::Unresolved
            }
        }
        Expr::AddrOf(name) | Expr::LoadAddrOf(name) => ScriptExprHome::Section(name.clone()),
        Expr::Absolute(_)
        | Expr::Num(_)
        | Expr::SizeOf(_)
        | Expr::AlignOf(_)
        | Expr::DefinedSym(_)
        | Expr::SegmentStart(_, _) => ScriptExprHome::Absolute,
        Expr::Align1(_) => dot_home
            .map(|name| ScriptExprHome::Section(name.to_string()))
            .unwrap_or(ScriptExprHome::Unresolved),
        Expr::Align2(value, _) => recurse(value),
        Expr::Bin(op, lhs, rhs) => {
            let left = recurse(lhs);
            let right = recurse(rhs);
            match op {
                BinOp::Add => match (left, right) {
                    (ScriptExprHome::Section(s), ScriptExprHome::Absolute)
                    | (ScriptExprHome::Absolute, ScriptExprHome::Section(s)) => {
                        ScriptExprHome::Section(s)
                    }
                    (ScriptExprHome::Unresolved, ScriptExprHome::Absolute)
                    | (ScriptExprHome::Absolute, ScriptExprHome::Unresolved) => {
                        ScriptExprHome::Unresolved
                    }
                    (ScriptExprHome::Absolute, ScriptExprHome::Absolute) => {
                        ScriptExprHome::Absolute
                    }
                    _ => ScriptExprHome::Absolute,
                },
                BinOp::Sub => match (left, right) {
                    (ScriptExprHome::Section(s), ScriptExprHome::Absolute) => {
                        ScriptExprHome::Section(s)
                    }
                    // GNU ld preserves the location counter's section when
                    // subtracting a symbol in that same section (`. - start`),
                    // but `start - start` is an absolute section difference.
                    (ScriptExprHome::Section(s), ScriptExprHome::Section(r))
                        if matches!(lhs.as_ref(), Expr::Dot) && s == r =>
                    {
                        ScriptExprHome::Section(s)
                    }
                    (ScriptExprHome::Unresolved, ScriptExprHome::Absolute) => {
                        ScriptExprHome::Unresolved
                    }
                    _ => ScriptExprHome::Absolute,
                },
                _ => ScriptExprHome::Absolute,
            }
        }
        Expr::Ternary(cond, yes, no) => {
            if let Some(value) = linker_script::eval_const(cond) {
                recurse(if value != 0 { yes } else { no })
            } else {
                let yes = recurse(yes);
                let no = recurse(no);
                if yes == no {
                    yes
                } else {
                    ScriptExprHome::Absolute
                }
            }
        }
        Expr::Min(yes, no) | Expr::Max(yes, no) => {
            let yes = recurse(yes);
            let no = recurse(no);
            if yes == no {
                yes
            } else {
                ScriptExprHome::Absolute
            }
        }
        Expr::Assert(value, _) => recurse(value),
        Expr::Neg(_) | Expr::Not(_) => ScriptExprHome::Absolute,
    }
}

/// Within an output-section body GNU ld gives ordinary expressions that
/// section's home, even constants and same-section differences.  ABSOLUTE is
/// the explicit escape hatch and its absolute type propagates through the
/// containing expression.
fn expr_contains_absolute(expr: &linker_script::Expr) -> bool {
    use linker_script::Expr;
    match expr {
        Expr::Absolute(_) => true,
        Expr::SegmentStart(_, value)
        | Expr::Neg(value)
        | Expr::Not(value)
        | Expr::Align1(value)
        | Expr::Assert(value, _) => expr_contains_absolute(value),
        Expr::Bin(_, lhs, rhs)
        | Expr::Align2(lhs, rhs)
        | Expr::Min(lhs, rhs)
        | Expr::Max(lhs, rhs) => expr_contains_absolute(lhs) || expr_contains_absolute(rhs),
        Expr::Ternary(cond, yes, no) => {
            if let Some(value) = linker_script::eval_const(cond) {
                expr_contains_absolute(if value != 0 { yes } else { no })
            } else {
                expr_contains_absolute(yes) || expr_contains_absolute(no)
            }
        }
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScriptValueForm {
    Address,
    Offset,
    Unknown,
}

/// The numeric evaluator uses absolute VMAs for Dot/Sym/ADDR, but constants,
/// SIZEOF, and differences are offsets.  When GNU ld assigns an offset-valued
/// expression inside an output-section body, it adds the section VMA because
/// the resulting symbol is section-relative (`inside = 5` at 0x400000 has
/// st_value 0x400005, not 5).
fn script_value_form(
    expr: &linker_script::Expr,
    sym_home: &FxHashMap<String, String>,
    absolute_syms: &FxHashSet<String>,
) -> ScriptValueForm {
    use linker_script::{BinOp, Expr};
    let recurse = |e| script_value_form(e, sym_home, absolute_syms);
    match expr {
        Expr::Dot | Expr::AddrOf(_) | Expr::LoadAddrOf(_) | Expr::Align1(_) => {
            ScriptValueForm::Address
        }
        Expr::Sym(name) => {
            if sym_home.contains_key(name) {
                ScriptValueForm::Address
            } else if absolute_syms.contains(name) {
                ScriptValueForm::Offset
            } else {
                ScriptValueForm::Unknown
            }
        }
        Expr::Num(_)
        | Expr::SizeOf(_)
        | Expr::AlignOf(_)
        | Expr::DefinedSym(_)
        | Expr::SegmentStart(_, _) => ScriptValueForm::Offset,
        Expr::Absolute(_) => ScriptValueForm::Address,
        Expr::Align2(value, _) => recurse(value),
        Expr::Bin(op, lhs, rhs) => {
            let left = recurse(lhs);
            let right = recurse(rhs);
            match op {
                BinOp::Add => match (left, right) {
                    (ScriptValueForm::Address, ScriptValueForm::Offset)
                    | (ScriptValueForm::Offset, ScriptValueForm::Address) => {
                        ScriptValueForm::Address
                    }
                    (ScriptValueForm::Offset, ScriptValueForm::Offset) => ScriptValueForm::Offset,
                    _ => ScriptValueForm::Unknown,
                },
                BinOp::Sub => match (left, right) {
                    (ScriptValueForm::Address, ScriptValueForm::Offset) => ScriptValueForm::Address,
                    (ScriptValueForm::Address, ScriptValueForm::Address)
                    | (ScriptValueForm::Offset, ScriptValueForm::Offset) => ScriptValueForm::Offset,
                    _ => ScriptValueForm::Unknown,
                },
                _ => ScriptValueForm::Offset,
            }
        }
        Expr::Ternary(cond, yes, no) => {
            if let Some(value) = linker_script::eval_const(cond) {
                recurse(if value != 0 { yes } else { no })
            } else {
                let yes = recurse(yes);
                let no = recurse(no);
                if yes == no {
                    yes
                } else {
                    ScriptValueForm::Unknown
                }
            }
        }
        Expr::Min(yes, no) | Expr::Max(yes, no) => {
            let yes = recurse(yes);
            let no = recurse(no);
            if yes == no {
                yes
            } else {
                ScriptValueForm::Unknown
            }
        }
        Expr::Assert(value, _) => recurse(value),
        Expr::Neg(_) | Expr::Not(_) => ScriptValueForm::Offset,
    }
}

/// SIZEOF of the output section currently being built cannot be evaluated
/// until its closing brace.  The generic evaluator deliberately returns zero
/// for a genuinely absent section, so the layout driver must distinguish this
/// forward reference and defer it explicitly.
fn expr_references_sizeof(expr: &linker_script::Expr, section: &str) -> bool {
    use linker_script::Expr;
    match expr {
        Expr::SizeOf(name) => name == section,
        Expr::SegmentStart(_, value)
        | Expr::Neg(value)
        | Expr::Not(value)
        | Expr::Align1(value)
        | Expr::Absolute(value)
        | Expr::Assert(value, _) => expr_references_sizeof(value, section),
        Expr::Bin(_, lhs, rhs)
        | Expr::Align2(lhs, rhs)
        | Expr::Min(lhs, rhs)
        | Expr::Max(lhs, rhs) => {
            expr_references_sizeof(lhs, section) || expr_references_sizeof(rhs, section)
        }
        Expr::Ternary(cond, yes, no) => {
            expr_references_sizeof(cond, section)
                || expr_references_sizeof(yes, section)
                || expr_references_sizeof(no, section)
        }
        _ => false,
    }
}

impl ScriptMachine {
    fn ehdr_size(self) -> u64 {
        match self {
            Self::X86_64 => 64,
            Self::I386 => 52,
        }
    }
    fn phdr_size(self) -> u64 {
        match self {
            Self::X86_64 => 56,
            Self::I386 => 32,
        }
    }
    fn shdr_size(self) -> u64 {
        match self {
            Self::X86_64 => 64,
            Self::I386 => 40,
        }
    }
    fn sym_size(self) -> usize {
        match self {
            Self::X86_64 => 24,
            Self::I386 => 16,
        }
    }
    fn rel_size(self) -> usize {
        match self {
            Self::X86_64 => 24,
            Self::I386 => 8,
        }
    }
}

/// Bytes occupied by the ELF header plus all program headers.
///
/// This is what `SIZEOF_HEADERS` evaluates to, so it must agree exactly with
/// the number of program headers actually written. `extra_phdrs` accounts for
/// headers the linker synthesises rather than the script declaring them (today:
/// PT_TLS). Undercounting places the first section on top of the last program
/// header, and the entry point then lands in header bytes -- observed as an
/// immediate SIGILL.
fn script_header_size_with(
    script: &LinkerScript,
    extra_phdrs: usize,
    machine: ScriptMachine,
) -> u64 {
    machine.ehdr_size() + machine.phdr_size() * (script.phdrs.len().max(1) + extra_phdrs) as u64
}

/// Synthetic dynamic-link information required by an ET_DYN linker-script
/// image. Linux's vDSO script names `.dynsym`, `.dynstr`, `.hash`,
/// `.gnu.hash`, `.gnu.version*`, and `.dynamic`, but those sections are linker
/// products rather than compiler inputs. Treating unmatched patterns as empty
/// creates an ET_DYN file that looks linked yet cannot be resolved by ld.so.
struct ScriptDynamic {
    object_index: usize,
    exports: Vec<String>,
    name_offsets: Vec<u32>,
    /// Named version nodes are also absolute dynsyms, as in GNU ld.
    version_symbols: FxHashSet<String>,
    soname_offset: Option<u32>,
    verdef_count: u64,
}

fn push_u32(buf: &mut Vec<u8>, value: u32) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn build_sysv_hash(names: &[String]) -> Vec<u8> {
    let buckets = names.len().next_power_of_two().max(1);
    let mut heads = vec![0u32; buckets];
    let mut tails = vec![0u32; buckets];
    let mut chains = vec![0u32; names.len() + 1];
    for (i, name) in names.iter().enumerate() {
        let index = (i + 1) as u32;
        let bucket = linker_common::sysv_hash(name.as_bytes()) as usize % buckets;
        if heads[bucket] == 0 {
            heads[bucket] = index;
        } else {
            chains[tails[bucket] as usize] = index;
        }
        tails[bucket] = index;
    }
    let mut out = Vec::with_capacity(8 + (buckets + chains.len()) * 4);
    push_u32(&mut out, buckets as u32);
    push_u32(&mut out, chains.len() as u32);
    for value in heads {
        push_u32(&mut out, value);
    }
    for value in chains {
        push_u32(&mut out, value);
    }
    out
}

/// Build a GNU hash table and return the required dynsym order. GNU hash
/// requires all symbols belonging to a bucket to be contiguous.
fn build_gnu_hash(mut names: Vec<String>, machine: ScriptMachine) -> (Vec<u8>, Vec<String>) {
    // Bucket/bloom sizing shares the oracle-measured rule with every other
    // emitter (linker_common/hash.rs GnuHashParams): bloom words =
    // next_pow2(ceil(n/4)) — a hard glibc power-of-two requirement — and
    // buckets = n/4 (measured lld parity; bfd's n/2 wastes table bytes,
    // the old pow2(n) wasted 4x lld's).  The previous n/word_bits bloom
    // here was ~86% full at scale: ~74% of miss lookups walked a chain.
    //
    // A fixed cap (an earlier revision clamped this to 64) is a trap: it looks
    // harmless on a vDSO with four exports and silently degrades to ~78-symbol
    // chains at 5 000 exports, versus ~1.5 uncapped -- measured. The table
    // costs 4 bytes per bucket, so sizing it properly is cheap.
    let word_bits = if machine == ScriptMachine::X86_64 {
        64u32
    } else {
        32u32
    };
    let gnu_hp = linker_common::gnu_hash_params(names.len(), word_bits);
    let nbuckets = gnu_hp.nbuckets as usize;
    // Decorate once: `sort_by_key(... name.clone())` allocated and copied a
    // String on every comparator invocation (O(n log n) heap traffic), then
    // hashed every name again.  Hash once and compare borrowed names.
    let mut hashed: Vec<(String, u32)> = names
        .drain(..)
        .map(|name| {
            let hash = linker_common::gnu_hash(name.as_bytes());
            (name, hash)
        })
        .collect();
    hashed.sort_unstable_by(|(a_name, a_hash), (b_name, b_hash)| {
        (a_hash % nbuckets as u32)
            .cmp(&(b_hash % nbuckets as u32))
            .then(a_hash.cmp(b_hash))
            .then(a_name.cmp(b_name))
    });
    let (names, hashes): (Vec<String>, Vec<u32>) = hashed.into_iter().unzip();
    let bloom_size = gnu_hp.bloom_size as usize;
    let bloom_shift = gnu_hp.bloom_shift;
    // Shared bloom builder: probe bits match glibc dl-lookup.c exactly
    // (ELF32 uses the low 32 bits of each u64 word at serialisation).
    let bloom = linker_common::build_gnu_bloom(&hashes, &gnu_hp, word_bits);
    let mut buckets = vec![0u32; nbuckets];
    let mut chains = vec![0u32; names.len()];
    for (i, &hash) in hashes.iter().enumerate() {
        let bucket = hash as usize % nbuckets;
        if buckets[bucket] == 0 {
            buckets[bucket] = (i + 1) as u32;
        }
        let last =
            i + 1 == hashes.len() || hashes[i + 1] % nbuckets as u32 != hash % nbuckets as u32;
        chains[i] = (hash & !1) | u32::from(last);
    }
    let mut out = Vec::new();
    push_u32(&mut out, nbuckets as u32);
    push_u32(&mut out, 1); // first hashed dynsym follows the null entry
    push_u32(&mut out, bloom_size as u32);
    push_u32(&mut out, bloom_shift);
    for value in bloom {
        if machine == ScriptMachine::X86_64 {
            out.extend_from_slice(&value.to_le_bytes());
        } else {
            push_u32(&mut out, value as u32);
        }
    }
    for value in buckets {
        push_u32(&mut out, value);
    }
    for value in chains {
        push_u32(&mut out, value);
    }
    (out, names)
}

fn push_verdef(
    buf: &mut Vec<u8>,
    index: u16,
    flags: u16,
    name: &str,
    name_off: u32,
    parent_off: Option<u32>,
    next: u32,
) {
    // Elf{32,64}_Verdef is class-independent: a 20-byte header followed by
    // one Verdaux for the node name and, for inherited nodes, one for the
    // parent. `vd_cnt` and the first Verdaux's vda_next must describe that
    // second auxiliary entry or the loader silently loses the version edge.
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&flags.to_le_bytes());
    buf.extend_from_slice(&index.to_le_bytes());
    buf.extend_from_slice(&(if parent_off.is_some() { 2u16 } else { 1u16 }).to_le_bytes());
    push_u32(buf, linker_common::sysv_hash(name.as_bytes()));
    push_u32(buf, 20);
    push_u32(buf, next);
    push_u32(buf, name_off);
    push_u32(buf, if parent_off.is_some() { 8 } else { 0 });
    if let Some(parent_off) = parent_off {
        push_u32(buf, parent_off);
        push_u32(buf, 0);
    }
}

fn synthetic_section(
    name: &str,
    sh_type: u32,
    flags: u64,
    align: u64,
    entsize: u64,
    data: Vec<u8>,
) -> (linker_common::Elf64Section, Vec<u8>) {
    let size = data.len() as u64;
    (
        linker_common::Elf64Section {
            name_idx: 0,
            name: name.into(),
            sh_type,
            flags,
            addr: 0,
            offset: 0,
            size,
            link: 0,
            info: 0,
            addralign: align,
            entsize,
        },
        data,
    )
}

fn make_script_dynamic_object(
    object_index: usize,
    mut export_candidates: Vec<String>,
    version: &linker_common::VersionScript,
    soname: Option<&str>,
    base_name: &str,
    dt_symbolic: bool,
    machine: ScriptMachine,
) -> (Object, ScriptDynamic) {
    // Every named version node is itself an absolute dynamic symbol. Linux's
    // 32-bit vDSO has LINUX_2.6 and LINUX_2.5; emitting only the first made the
    // latter's syscall symbols claim the wrong ABI even though they remained
    // findable by name.
    let mut named_nodes: Vec<(usize, &linker_common::VersionNode)> = version
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| !node.name.is_empty())
        .collect();
    if named_nodes.is_empty() && !version.version_name.is_empty() {
        // Compatibility with a hand-constructed/legacy VersionScript whose
        // first-node fields are populated but `nodes` is empty.
        named_nodes = Vec::new();
    }
    for (_, node) in &named_nodes {
        if !export_candidates.iter().any(|name| name == &node.name) {
            export_candidates.push(node.name.clone());
        }
    }
    if named_nodes.is_empty()
        && !version.version_name.is_empty()
        && !export_candidates
            .iter()
            .any(|name| name == &version.version_name)
    {
        export_candidates.push(version.version_name.clone());
    }

    let (gnu_hash, exports) = build_gnu_hash(export_candidates, machine);
    let mut dynstr = vec![0u8];
    let mut name_offsets = Vec::with_capacity(exports.len());
    let mut dynstr_offsets: FxHashMap<String, u32> = FxHashMap::default();
    for name in &exports {
        let off = dynstr.len() as u32;
        name_offsets.push(off);
        dynstr_offsets.insert(name.clone(), off);
        dynstr.extend_from_slice(name.as_bytes());
        dynstr.push(0);
    }
    let soname_offset = soname.map(|name| {
        let off = dynstr.len() as u32;
        dynstr.extend_from_slice(name.as_bytes());
        dynstr.push(0);
        off
    });
    let base_off = if soname == Some(base_name) {
        soname_offset.expect("SONAME was inserted in dynstr")
    } else {
        let off = dynstr.len() as u32;
        dynstr.extend_from_slice(base_name.as_bytes());
        dynstr.push(0);
        off
    };

    let sysv_hash = build_sysv_hash(&exports);
    let dynsym_size = machine.sym_size();
    let dynsym = vec![0u8; (exports.len() + 1) * dynsym_size];

    // Map declaration-order nodes to consecutive ELF version indexes. Index 1
    // is the base object; named script nodes begin at 2. Anonymous nodes only
    // control visibility and do not receive a verdef index.
    let mut node_versions: FxHashMap<usize, u16> = FxHashMap::default();
    for (ordinal, (node_index, _)) in named_nodes.iter().enumerate() {
        node_versions.insert(*node_index, ordinal as u16 + 2);
    }
    let mut version_symbols: FxHashSet<String> = FxHashSet::default();
    for (_, node) in &named_nodes {
        version_symbols.insert(node.name.clone());
    }
    if named_nodes.is_empty() && !version.version_name.is_empty() {
        version_symbols.insert(version.version_name.clone());
    }

    let mut versym = Vec::with_capacity((exports.len() + 1) * 2);
    versym.extend_from_slice(&0u16.to_le_bytes());
    for name in &exports {
        let index = if let Some((ordinal, _)) = named_nodes
            .iter()
            .enumerate()
            .find(|(_, (_, node))| node.name == *name)
        {
            ordinal as u16 + 2
        } else if let Some(node_index) = version.version_node_for(name) {
            node_versions.get(&node_index).copied().unwrap_or(1)
        } else if version_symbols.contains(name) {
            2
        } else {
            1
        };
        versym.extend_from_slice(&index.to_le_bytes());
    }

    let mut verdef = Vec::new();
    let verdef_count = if named_nodes.is_empty() && version.version_name.is_empty() {
        0u64
    } else {
        let node_count = named_nodes.len().max(1);
        // VER_FLG_BASE = 1. The base entry always has one Verdaux.
        push_verdef(
            &mut verdef,
            1,
            1,
            base_name,
            base_off,
            None,
            if node_count > 0 { 28 } else { 0 },
        );
        if named_nodes.is_empty() {
            let off = *dynstr_offsets
                .get(&version.version_name)
                .expect("legacy version symbol was inserted");
            push_verdef(&mut verdef, 2, 0, &version.version_name, off, None, 0);
        } else {
            for (ordinal, (_, node)) in named_nodes.iter().enumerate() {
                let name_off = *dynstr_offsets
                    .get(&node.name)
                    .expect("version symbol was inserted");
                let parent_off = node
                    .parent
                    .as_ref()
                    .and_then(|parent| dynstr_offsets.get(parent).copied());
                let entry_len = if parent_off.is_some() { 36 } else { 28 };
                let next = if ordinal + 1 == named_nodes.len() {
                    0
                } else {
                    entry_len
                };
                push_verdef(
                    &mut verdef,
                    ordinal as u16 + 2,
                    0,
                    &node.name,
                    name_off,
                    parent_off,
                    next,
                );
            }
        }
        1 + node_count as u64
    };

    // Fixed tags plus optional SONAME and symbolic binding. Values that depend
    // on layout are patched after sections receive final virtual addresses.
    let dynamic_entries = 10usize + usize::from(soname.is_some()) + if dt_symbolic { 2 } else { 0 };
    let dynamic = vec![
        0u8;
        dynamic_entries
            * if machine == ScriptMachine::X86_64 {
                16
            } else {
                8
            }
    ];
    let word_align = if machine == ScriptMachine::X86_64 {
        8
    } else {
        4
    };

    let mut sections = Vec::new();
    let mut section_data = Vec::new();
    let pairs = [
        synthetic_section("", SHT_NULL_, 0, 0, 0, Vec::new()),
        synthetic_section(".hash", 5, SHF_ALLOC_, 4, 4, sysv_hash),
        synthetic_section(
            ".gnu.hash",
            0x6fff_fff6,
            SHF_ALLOC_,
            word_align,
            0,
            gnu_hash,
        ),
        synthetic_section(
            ".dynsym",
            11,
            SHF_ALLOC_,
            word_align,
            dynsym_size as u64,
            dynsym,
        ),
        synthetic_section(".dynstr", SHT_STRTAB_, SHF_ALLOC_, 1, 0, dynstr),
        synthetic_section(".gnu.version", 0x6fff_ffff, SHF_ALLOC_, 2, 2, versym),
        synthetic_section(".gnu.version_d", 0x6fff_fffd, SHF_ALLOC_, 4, 0, verdef),
        synthetic_section(
            ".dynamic",
            6,
            SHF_ALLOC_ | SHF_WRITE_,
            word_align,
            if machine == ScriptMachine::X86_64 {
                16
            } else {
                8
            },
            dynamic,
        ),
    ];
    for (section, data) in pairs {
        sections.push(section);
        section_data.push(linker_common::SectionData::owned(data));
    }
    let section_count = sections.len();
    let object = Object {
        sections,
        symbols: Vec::new(),
        section_data,
        relocations: vec![Vec::new(); section_count],
        source_name: "<script-dynamic>".into(),
        e_flags: 0,
    };
    let plan = ScriptDynamic {
        object_index,
        exports,
        name_offsets,
        version_symbols,
        soname_offset,
        verdef_count,
    };
    (object, plan)
}

/// One placed input section.
struct Placed {
    obj_idx: usize,
    sec_idx: usize,
    vaddr: u64,
    size: u64,
}

/// One output section after layout.
struct OutSec {
    name: String,
    vaddr: u64,
    lma: u64,
    size: u64,
    align: u64,
    sh_type: u32,
    flags: u64,
    file_offset: u64,
    is_alloc: bool,
    nobits: bool,
    phdrs: Vec<String>,
    fill: Option<u64>,
    placed: Vec<Placed>,
    /// Linker-script BYTE/SHORT/LONG/QUAD commands.  Expressions are retained
    /// until the complete layout is known, while `offset` reserves their bytes
    /// during the first layout pass.
    data_commands: Vec<(u64, u8, linker_script::Expr)>,
}

/// A script-path definition row: `(object index, shndx, value, size, info)`.
type DefRow = (usize, u16, u64, u64, u8);

/// A tentative definition has separate size/alignment maxima. Keep the
/// owner of the largest declaration (first on ties), not of its alignment.
struct ScriptCommon {
    object: usize,
    symbol: usize,
    size: u64,
    align: u64,
}

/// Give each winning object's tentative definitions one size-only input
/// section. BFD's GC marks that whole input section when any member is used;
/// one synthetic section for the whole link would retain unrelated objects,
/// while one per symbol would incorrectly drop siblings in a live object.
fn materialize_commons(
    objects: &mut [Object],
    defs: &mut FxHashMap<String, DefRow>,
    commons: FxHashMap<String, ScriptCommon>,
) -> Result<bool, String> {
    let mut commons: Vec<_> = commons
        .into_iter()
        .filter(|(name, _)| defs.get(name).is_none_or(|row| row.4 >> 4 == STB_WEAK))
        .collect();
    // BFD's hash-table iteration isn't an order contract. Sort by decreasing
    // alignment within each input object to avoid avoidable padding.
    commons.sort_unstable_by(|(an, a), (bn, b)| {
        a.object
            .cmp(&b.object)
            .then(b.align.cmp(&a.align))
            .then_with(|| an.cmp(bn))
    });
    for group in commons.chunk_by(|a, b| a.1.object == b.1.object) {
        let oi = group[0].1.object;
        let obj = &mut objects[oi];
        let si = obj.sections.len();
        if si >= usize::from(SHN_LORESERVE) {
            return Err(format!(
                "{}: no section index available for COMMON",
                obj.source_name
            ));
        }
        let mut end = 0u64;
        let mut align = 1;
        for (name, common) in group {
            if !common.align.is_power_of_two() {
                return Err(format!(
                    "invalid COMMON alignment {} for '{name}'",
                    common.align
                ));
            }
            align = align.max(common.align);
            let value = end
                .checked_next_multiple_of(common.align)
                .ok_or_else(|| format!("COMMON alignment overflows for '{name}'"))?;
            end = value
                .checked_add(common.size)
                .ok_or_else(|| format!("COMMON size overflows for '{name}'"))?;
            let sym = &mut obj.symbols[common.symbol];
            sym.shndx = si as u16;
            sym.value = value;
            sym.size = common.size;
            defs.insert(name.clone(), (oi, sym.shndx, value, common.size, sym.info));
        }
        obj.sections.push(linker_common::Elf64Section {
            name_idx: 0,
            name: "COMMON".into(),
            sh_type: SHT_NOBITS_,
            flags: SHF_ALLOC_ | SHF_WRITE_,
            addr: 0,
            offset: 0,
            size: end,
            link: 0,
            info: 0,
            addralign: align,
            entsize: 0,
        });
        obj.section_data.push(linker_common::SectionData::empty());
        obj.relocations.push(Vec::new());
    }
    Ok(!commons.is_empty())
}

/// COMMON without an explicit input matcher is appended to `.bss`, even
/// under `--orphan-handling=discard`. An actual matcher (including a glob or
/// `/DISCARD/`) takes priority over this default allocation rule.
fn add_default_common_rule(script: &mut LinkerScript) {
    if script_destination(script, "COMMON").is_some() {
        return;
    }
    let common = SecItem::Input(InputSpec {
        patterns: vec!["COMMON".into()],
        keep: false,
        sort: SortKind::None,
    });
    if let Some(bss) = script.sections.iter_mut().find_map(|item| match item {
        SectionsItem::Output(def) if def.name == ".bss" && !def.info => Some(def),
        _ => None,
    }) {
        bss.items.push(common);
    } else {
        script.sections.push(SectionsItem::Output(OutputSecDef {
            name: ".bss".into(),
            address: None,
            info: false,
            at_lma: None,
            items: vec![common],
            phdrs: Vec::new(),
            fill: None,
            align: None,
            region: None,
            lma_region: None,
        }));
    }
}

/// `--defsym`s whose values need final addresses, left for after layout.
#[derive(Debug)]
struct ScriptDefsyms {
    plan: defsym::DefsymPlan,
    /// Input definitions a `--defsym` overrides but also reads (`a=a+1`),
    /// as they were before the override.
    shadow: FxHashMap<String, DefRow>,
    /// Names still to evaluate, with the position of the defining
    /// statement.  Each has a placeholder row (`SHN_UNDEF` under object
    /// `usize::MAX`) so the name counts as defined -- a script
    /// `PROVIDE(name = ...)` must not define it -- while `lookup_sym` and
    /// relocation resolution still find no value for it.  The third field
    /// is the name that last had no value, for the final diagnostic.
    deferred: Vec<(String, usize, String)>,
}

/// The placeholder row of a deferred `--defsym` (see [`ScriptDefsyms`]).
const DEFERRED_DEFSYM: DefRow = (usize::MAX, SHN_UNDEF, 0, 0, (STB_GLOBAL << 4) | STT_NOTYPE);

/// The row of a computed `--defsym`: absolute, as GNU ld reports it.  `usize::MAX`
/// rather than 0 keeps the object index visibly unused: `lookup_sym`
/// returns `value` verbatim for `SHN_ABS`, and a stray 0 would name the
/// first input object if that test were ever reordered.
fn defsym_row(value: u64) -> DefRow {
    (
        usize::MAX,
        SHN_ABS,
        value,
        0,
        (STB_GLOBAL << 4) | STT_NOTYPE,
    )
}

/// Apply `--defsym` to the script path's definition table.
///
/// Binding and classification come from `linker_common::defsym::DefsymPlan`,
/// as on the executable and shared paths, so all three agree on what a
/// right-hand side means (forward references, redefinitions, self
/// references) and a mistake is reported identically everywhere.
///
/// This runs before layout.  An alias of an input symbol is a copy of its
/// definition row.  A value that needs no address (a constant, an
/// expression over absolutes) is computed now, so the script's own
/// expressions can use it during layout.  A value that reads an address --
/// a section-resident input symbol, or a symbol the script assigns -- is
/// deferred: [`ScriptDefsyms::resolve`] computes it once layout has placed
/// what it reads.  (This path used to refuse those outright, so
/// `--defsym b=_start+4` worked without `-T` and failed with it.)
fn apply_script_defsyms(
    def_syms: &mut FxHashMap<String, DefRow>,
    defs: &[(String, String)],
    script_assigned: &FxHashSet<String>,
) -> Result<ScriptDefsyms, String> {
    use defsym::{DefsymError, DefsymPlan, LinkSym};
    let plan = DefsymPlan::new(defs, |n| match def_syms.get(n) {
        Some(&(_, SHN_ABS, _, _, _)) => LinkSym::Absolute,
        Some(&(_, shndx, _, _, _)) if shndx != SHN_UNDEF => LinkSym::Address,
        _ if script_assigned.contains(n) => LinkSym::Address,
        _ => LinkSym::Undefined,
    })?;
    let shadow: FxHashMap<String, DefRow> = plan
        .shadowed_names()
        .into_iter()
        .filter_map(|n| def_syms.get(n).map(|&d| (n.to_string(), d)))
        .collect();
    let mut computed: Vec<(String, usize)> = Vec::new();
    for st in plan.finals() {
        let copied = plan.aliased_link_symbol(st).and_then(|t| {
            shadow
                .get(t)
                .or_else(|| def_syms.get(t))
                .copied()
                .filter(|&(_, shndx, _, _, _)| shndx != SHN_UNDEF)
        });
        match copied {
            Some(row) => {
                def_syms.insert(st.name.clone(), row);
            }
            None => computed.push((st.name.clone(), st.index - 1)),
        }
    }
    // Before layout only absolute values exist; everything else is "not
    // yet", which defers the statement rather than failing it.  The rows
    // read here are input definitions (a `Link` binding never names a
    // `--defsym`, except its own shadowed target).
    let before_layout = |n: &str| match shadow.get(n).or_else(|| def_syms.get(n)) {
        Some(&(_, SHN_ABS, value, _, _)) if !script_assigned.contains(n) => Ok(value),
        _ => Err(DefsymError::NeedsLayout(n.to_string())),
    };
    let mut rows: Vec<(String, DefRow)> = Vec::with_capacity(computed.len());
    let mut deferred = Vec::new();
    for (name, pos) in computed {
        match plan.evaluate_needed(&[pos], before_layout) {
            Ok(values) => {
                let value = values[pos]
                    .ok_or_else(|| format!("internal error: --defsym {name} was not evaluated"))?;
                rows.push((name, defsym_row(value)));
            }
            Err((_, DefsymError::NeedsLayout(missing))) => {
                rows.push((name.clone(), DEFERRED_DEFSYM));
                deferred.push((name, pos, missing));
            }
            Err((i, e)) => return Err(e.gnu_message(plan.statements[i].index)),
        }
    }
    def_syms.extend(rows);
    Ok(ScriptDefsyms {
        plan,
        shadow,
        deferred,
    })
}

impl ScriptDefsyms {
    /// Compute every deferred value whose inputs now have values, replacing
    /// the placeholder rows.  A name reads as `lookup_sym` and relocation
    /// resolution read it -- a script assignment first (`script_value`),
    /// then the definition table through `row_value` -- except a shadowed
    /// input definition, which is read from its saved row.  Returns whether
    /// anything was computed, so the caller can iterate this with the
    /// script's own deferred assignments to a common fixed point.  An
    /// error other than "not yet" is final.
    fn resolve(
        &mut self,
        def_syms: &mut FxHashMap<String, DefRow>,
        script_value: impl Fn(&str) -> Option<u64>,
        row_value: impl Fn(DefRow) -> Option<u64>,
    ) -> Result<bool, String> {
        use defsym::DefsymError;
        let mut progress = false;
        let mut still = Vec::new();
        for (name, pos, _) in std::mem::take(&mut self.deferred) {
            let r = self.plan.evaluate_needed(&[pos], |n| {
                match self.shadow.get(n) {
                    Some(&row) => row_value(row),
                    None => {
                        script_value(n).or_else(|| def_syms.get(n).copied().and_then(&row_value))
                    }
                }
                .ok_or_else(|| DefsymError::NeedsLayout(n.to_string()))
            });
            match r {
                Ok(values) => {
                    let value = values[pos].ok_or_else(|| {
                        format!("internal error: --defsym {name} was not evaluated")
                    })?;
                    def_syms.insert(name, defsym_row(value));
                    progress = true;
                }
                Err((_, DefsymError::NeedsLayout(missing))) => still.push((name, pos, missing)),
                Err((i, e)) => return Err(e.gnu_message(self.plan.statements[i].index)),
            }
        }
        self.deferred = still;
        Ok(progress)
    }

    /// The error for a value that layout never made computable (it reads a
    /// symbol of a discarded section, or a script symbol that did not
    /// resolve): GNU ld's undefined-symbol diagnostic, naming it.
    fn unresolved_error(&self) -> Option<String> {
        let (_, pos, missing) = self.deferred.first()?;
        let index = self.plan.statements[*pos].index;
        Some(defsym::DefsymError::UndefinedSymbol(missing.clone()).gnu_message(index))
    }
}

/// Ordinary ELF tables are bookkeeping, not user script inputs.
fn is_script_input(section: &linker_common::Elf64Section) -> bool {
    section.flags & SHF_EXCLUDE == 0
        && !matches!(
            section.sh_type,
            SHT_NULL_ | SHT_SYMTAB_ | SHT_RELA_ | SHT_REL_ | SHT_GROUP_
        )
        && !(section.sh_type == SHT_STRTAB_ && section.flags & SHF_ALLOC_ == 0)
        && !(section.size == 0 && section.name.is_empty())
}

/// Placement is first-match-wins, including an explicit /DISCARD/ rule.
fn script_destination<'a>(script: &'a LinkerScript, name: &str) -> Option<&'a str> {
    script.sections.iter().find_map(|item| {
        let SectionsItem::Output(def) = item else {
            return None;
        };
        def.items
            .iter()
            .any(|body| {
                matches!(body, SecItem::Input(spec)
                if spec.patterns.iter().any(|pattern| glob_match(pattern, name)))
            })
            .then_some(def.name.as_str())
    })
}

fn is_script_orphan(script: &LinkerScript, section: &linker_common::Elf64Section) -> bool {
    is_script_input(section) && script_destination(script, &section.name).is_none()
}

/// Treatment of live input sections unmatched by the caller's script.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OrphanHandling {
    #[default]
    Place,
    Warn,
    Error,
    Discard,
}

impl OrphanHandling {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "place" => Ok(Self::Place),
            "warn" => Ok(Self::Warn),
            "error" => Ok(Self::Error),
            "discard" => Ok(Self::Discard),
            _ => Err(format!(
                "invalid argument to option '--orphan-handling': '{value}'"
            )),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ScriptLinkExtras {
    pub build_id_style: linker_common::BuildIdStyle,
    pub print_memory_usage: bool,
    pub print_gc_sections: bool,
    pub orphan_handling: OrphanHandling,
    pub fatal_warnings: bool,
    pub allow_multiple_definition: bool,
}

pub fn link_with_script(
    objects: &mut [Object],
    script_src: &str,
    output_path: &str,
    emit_symtab: bool,
    is_pie: bool,
    emit_relocs: bool,
    gc_sections: bool,
    soname: Option<&str>,
    dt_symbolic: bool,
    max_page_size: u64,
    defsym_defs: &[(String, String)],
) -> Result<(), String> {
    link_with_script_with_extras(
        objects,
        script_src,
        output_path,
        emit_symtab,
        is_pie,
        emit_relocs,
        gc_sections,
        soname,
        dt_symbolic,
        max_page_size,
        defsym_defs,
        &ScriptLinkExtras {
            build_id_style: linker_common::BuildIdStyle::Sha1,
            print_memory_usage: false,
            ..ScriptLinkExtras::default()
        },
    )
}

pub fn link_with_script_with_extras(
    objects: &mut [Object],
    script_src: &str,
    output_path: &str,
    emit_symtab: bool,
    is_pie: bool,
    emit_relocs: bool,
    gc_sections: bool,
    soname: Option<&str>,
    dt_symbolic: bool,
    max_page_size: u64,
    defsym_defs: &[(String, String)],
    extras: &ScriptLinkExtras,
) -> Result<(), String> {
    link_with_script_machine(
        objects,
        script_src,
        output_path,
        emit_symtab,
        is_pie,
        emit_relocs,
        gc_sections,
        soname,
        dt_symbolic,
        max_page_size,
        defsym_defs,
        ScriptMachine::X86_64,
        extras,
    )
}

/// ELF32/i386 counterpart used by Linux's real-mode `setup.elf`.  Input
/// records have already been normalised by the i686 parser, but output field
/// widths, REL relocation semantics and machine/class headers remain distinct.
pub fn link_with_script_i386(
    objects: &mut [Object],
    script_src: &str,
    output_path: &str,
    emit_symtab: bool,
    is_pie: bool,
    emit_relocs: bool,
    gc_sections: bool,
    soname: Option<&str>,
    dt_symbolic: bool,
    max_page_size: u64,
    defsym_defs: &[(String, String)],
) -> Result<(), String> {
    link_with_script_i386_with_extras(
        objects,
        script_src,
        output_path,
        emit_symtab,
        is_pie,
        emit_relocs,
        gc_sections,
        soname,
        dt_symbolic,
        max_page_size,
        defsym_defs,
        &ScriptLinkExtras {
            build_id_style: linker_common::BuildIdStyle::Sha1,
            print_memory_usage: false,
            ..ScriptLinkExtras::default()
        },
    )
}

pub fn link_with_script_i386_with_extras(
    objects: &mut [Object],
    script_src: &str,
    output_path: &str,
    emit_symtab: bool,
    is_pie: bool,
    emit_relocs: bool,
    gc_sections: bool,
    soname: Option<&str>,
    dt_symbolic: bool,
    max_page_size: u64,
    defsym_defs: &[(String, String)],
    extras: &ScriptLinkExtras,
) -> Result<(), String> {
    link_with_script_machine(
        objects,
        script_src,
        output_path,
        emit_symtab,
        is_pie,
        emit_relocs,
        gc_sections,
        soname,
        dt_symbolic,
        max_page_size,
        defsym_defs,
        ScriptMachine::I386,
        extras,
    )
}

/// Names of non-alloc input sections that no script pattern (including
/// `/DISCARD/`) matches, in first-seen order. Empty and `SHF_EXCLUDE`
/// sections are not output material.
fn non_alloc_orphan_names(
    sections: &[SectionsItem],
    objects: &[Object],
    candidates: &[(usize, usize)],
) -> Vec<String> {
    let matched = |name: &str| {
        sections.iter().any(|item| {
            let SectionsItem::Output(def) = item else {
                return false;
            };
            def.items.iter().any(|body| {
                matches!(body, SecItem::Input(spec)
                    if spec.patterns.iter().any(|p| glob_match(p, name)))
            })
        })
    };
    let mut seen: FxHashSet<&str> = FxHashSet::default();
    let mut names = Vec::new();
    for &(oi, si) in candidates {
        let sec = &objects[oi].sections[si];
        if sec.flags & (SHF_ALLOC_ | SHF_EXCLUDE) != 0 || sec.size == 0 || sec.name.is_empty() {
            continue;
        }
        if seen.insert(sec.name.as_str()) && !matched(&sec.name) {
            names.push(sec.name.clone());
        }
    }
    names
}

fn non_alloc_orphan_def(name: String) -> SectionsItem {
    SectionsItem::Output(OutputSecDef {
        items: vec![SecItem::Input(InputSpec {
            patterns: vec![name.clone()],
            keep: false,
            sort: SortKind::None,
        })],
        name,
        address: Some(linker_script::Expr::Num(0)),
        info: false,
        at_lma: None,
        phdrs: Vec::new(),
        fill: None,
        align: None,
        region: None,
        lma_region: None,
    })
}

/// Input sections grouped by name, groups and members in input order.
fn group_by_name(sections: &[(usize, usize)], objects: &[Object]) -> Vec<Vec<(usize, usize)>> {
    let mut index: FxHashMap<&str, usize> = FxHashMap::default();
    let mut groups: Vec<Vec<(usize, usize)>> = Vec::new();
    for &(oi, si) in sections {
        let name = objects[oi].sections[si].name.as_str();
        let slot = *index.entry(name).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[slot].push((oi, si));
    }
    groups
}

fn align_script_addr(value: u64, align: u64, name: &str) -> Result<u64, String> {
    if !align.is_power_of_two() {
        return Err(format!(
            "linker script: invalid alignment {align} for {name}"
        ));
    }
    value
        .checked_next_multiple_of(align)
        .ok_or_else(|| format!("linker script: alignment overflows address space for {name}"))
}

#[expect(clippy::too_many_arguments)]
fn link_with_script_machine(
    objects: &mut [Object],
    script_src: &str,
    output_path: &str,
    emit_symtab: bool,
    is_pie: bool,
    // `--emit-relocs`: retain the (already applied) relocations in `.rela.*`
    // for ELF64 or `.rel.*` for ELF32.
    emit_relocs: bool,
    gc_sections: bool,
    soname: Option<&str>,
    dt_symbolic: bool,
    max_page_size: u64,
    defsym_defs: &[(String, String)],
    machine: ScriptMachine,
    extras: &ScriptLinkExtras,
) -> Result<(), String> {
    let mut script: LinkerScript = linker_script::parse_linker_script(script_src)?;

    let mut dead_sections = linker_common::comdat::plan_comdat(objects).dead;

    // ── Global symbol table from objects (defined globals + weak) ──
    // name -> (obj_idx, sec_idx(SHN), value, size, info)
    let mut def_syms: FxHashMap<String, DefRow> = FxHashMap::default();
    let mut commons: FxHashMap<String, ScriptCommon> = FxHashMap::default();
    for (oi, obj) in objects.iter().enumerate() {
        for (si, sym) in obj.symbols.iter().enumerate() {
            if sym.name.is_empty() || sym.is_local() || sym.is_undefined() {
                continue;
            }
            if dead_sections.contains(&(oi, sym.shndx as usize)) {
                continue;
            }
            if sym.shndx == SHN_COMMON {
                // Do not allocate storage or turn the alignment into a value
                // until all regular definitions have been considered.
                let record = commons.entry(sym.name.to_string()).or_insert(ScriptCommon {
                    object: oi,
                    symbol: si,
                    size: sym.size,
                    align: 1,
                });
                record.align = record.align.max(sym.value);
                if sym.size > record.size {
                    record.object = oi;
                    record.symbol = si;
                    record.size = sym.size;
                }
                continue;
            }
            let replace = match def_syms.get(sym.name.as_str()) {
                None => true,
                Some(&(old, shndx, value, _, info)) => {
                    let weak = (info >> 4) == STB_WEAK;
                    if sym.is_strong()
                        && !weak
                        && !extras.allow_multiple_definition
                        && !(shndx == SHN_ABS && sym.shndx == SHN_ABS && value == sym.value)
                    {
                        return Err(format!(
                            "multiple definition of '{}' in {}; first defined in {}",
                            sym.name, obj.source_name, objects[old].source_name,
                        ));
                    }
                    weak && sym.is_strong()
                }
            };
            if replace {
                def_syms.insert(
                    sym.name.to_string(),
                    (oi, sym.shndx, sym.value, sym.size, sym.info),
                );
            }
        }
    }

    if materialize_commons(objects, &mut def_syms, commons)? {
        add_default_common_rule(&mut script);
    }

    // `--gc-sections` for script links uses the same relocation-reachability
    // engine as ordinary links, with two script-specific root classes:
    // ENTRY(symbol) and every input section matched by KEEP(...).  Merely
    // assigning `start = .; *(registry); stop = .` does not root a registry in
    // GNU ld; the script author must say KEEP, which is why the distinction is
    // retained in the parsed AST.
    if gc_sections {
        let mut kept: FxHashSet<(usize, usize)> = FxHashSet::default();
        for item in &script.sections {
            let SectionsItem::Output(def) = item else {
                continue;
            };
            for body_item in &def.items {
                let SecItem::Input(spec) = body_item else {
                    continue;
                };
                if !spec.keep {
                    continue;
                }
                for (oi, obj) in objects.iter().enumerate() {
                    for (si, sec) in obj.sections.iter().enumerate() {
                        if spec
                            .patterns
                            .iter()
                            .any(|pattern| glob_match(pattern, &sec.name))
                        {
                            kept.insert((oi, si));
                        }
                    }
                }
            }
        }
        let roots: Vec<String> = script.entry.iter().cloned().collect();
        let dead =
            linker_common::gc_collect_sections_elf64_full(objects, &roots, &kept, &dead_sections);
        if extras.print_gc_sections {
            linker_common::report_gc_sections(objects, &dead);
        }
        dead_sections.extend(dead);
    }

    let explicit_discard = script
        .sections
        .iter()
        .any(|item| matches!(item, SectionsItem::Output(def) if def.name == "/DISCARD/"));
    if explicit_discard {
        // GNU applies /DISCARD/ at placement, after the GC sweep. A retained
        // input can still keep its referents even when the script omits it.
        // Keep the omission visible to FDE and dynamic-export planning.
        for (oi, obj) in objects.iter().enumerate() {
            for (si, sec) in obj.sections.iter().enumerate() {
                if is_script_input(sec)
                    && script_destination(&script, &sec.name) == Some("/DISCARD/")
                {
                    dead_sections.insert((oi, si));
                }
            }
        }
    }

    // Resolve strong/weak winners first, as GNU ld does: discarding the
    // winning strong definition must NOT resurrect a losing weak definition.
    // But prune input FDEs and exclude discarded definitions from dynamic
    // export planning before layout or synthesized metadata is built.
    if extras.orphan_handling == OrphanHandling::Discard {
        for (oi, object) in objects.iter().enumerate() {
            for (si, section) in object.sections.iter().enumerate() {
                if is_script_orphan(&script, section) {
                    dead_sections.insert((oi, si));
                }
            }
        }
    }
    if !dead_sections.is_empty() {
        linker_common::prune_dead_fdes(objects, &dead_sections);
    }

    // GNU --defsym expressions can still read a discarded input's offset
    // (its section address is zero). Expose that temporary absolute view to
    // the expression planner, not to ordinary relocations or output symbols.
    let mut discarded_values = Vec::new();
    if extras.orphan_handling == OrphanHandling::Discard && !defsym_defs.is_empty() {
        for (name, row) in &mut def_syms {
            if row.1 != SHN_ABS && dead_sections.contains(&(row.0, row.1 as usize)) {
                discarded_values.push((name.clone(), *row));
                *row = defsym_row(row.2);
            }
        }
    }

    // ── --defsym SYMBOL=EXPRESSION ──
    // Applied once the object-derived table is complete, so an alias can copy a
    // real definition and an expression can read one. The script path used to
    // ignore --defsym entirely: the name never entered def_syms, and the link
    // failed later with "undefined symbols: <name>", blaming the reference for a
    // definition the user had given on the command line.
    // A right-hand side may also read a symbol the script assigns (`_end`,
    // a PROVIDE'd marker): those have addresses only after layout.
    let script_assigned: FxHashSet<String> = script
        .sections
        .iter()
        .flat_map(|item| -> Vec<&Assignment> {
            match item {
                SectionsItem::Assign(a) => vec![a],
                SectionsItem::Output(def) => def
                    .items
                    .iter()
                    .filter_map(|i| match i {
                        SecItem::Assign(a) => Some(a),
                        _ => None,
                    })
                    .collect(),
                SectionsItem::Assert(..) => Vec::new(),
            }
        })
        .chain(script.top_assigns.iter())
        .filter(|a| a.symbol != "." && a.symbol != "__assert__")
        .map(|a| a.symbol.clone())
        .collect();
    let mut script_defsyms = apply_script_defsyms(&mut def_syms, defsym_defs, &script_assigned)?;
    if !discarded_values.is_empty() {
        let overrides: FxHashSet<&str> =
            defsym_defs.iter().map(|(name, _)| name.as_str()).collect();
        for (name, row) in discarded_values {
            // Deferred expressions can mix this absolute with a live address.
            script_defsyms
                .shadow
                .entry(name.clone())
                .or_insert_with(|| defsym_row(row.2));
            if !overrides.contains(name.as_str()) {
                def_syms.insert(name, row);
            }
        }
    }

    // Symbols the *inputs* declared STV_HIDDEN/STV_INTERNAL. Visibility is an
    // ABI property decided by the compiler; the linker must honour it before
    // any version-script globbing is applied.
    let mut hidden_object_syms: FxHashSet<String> = FxHashSet::default();
    for obj in objects.iter() {
        for sym in &obj.symbols {
            if sym.name.is_empty() || sym.is_local() {
                continue;
            }
            // STV_HIDDEN = 2, STV_INTERNAL = 1, STV_PROTECTED = 3 (still exported).
            let vis = sym.visibility();
            if vis == 1 || vis == 2 {
                hidden_object_syms.insert(sym.name.to_string());
            }
        }
    }

    // ET_DYN script links (notably Linux's vDSO) require linker-created
    // dynamic metadata. Materialise it as a synthetic input object so the
    // script's ordinary `*(.dynsym)` / `*(.dynamic)` rules decide placement,
    // exactly as they do in GNU ld.
    let embedded_version = linker_common::VersionScript::parse_text(script_src);
    let wants_dynamic = is_pie
        && script
            .sections
            .iter()
            .any(|item| matches!(item, SectionsItem::Output(def) if def.name == ".dynamic"));
    let mut owned_objects: Option<Vec<Object>> = None;
    let mut script_dynamic: Option<ScriptDynamic> = None;
    if wants_dynamic {
        if let Some(version) = embedded_version.as_ref() {
            // STV_HIDDEN / STV_INTERNAL symbols are deliberately not part of
            // the ABI: they must stay out of .dynsym even when the version
            // script says `global: *`. GNU ld applies visibility first and the
            // version script second; doing it the other way round exports the
            // vDSO's internal helpers and every -fvisibility=hidden symbol in
            // a script-linked shared object.
            let mut exports: Vec<String> = def_syms
                .iter()
                .filter(|&(_, &(oi, shndx, _, _, _))| {
                    shndx == SHN_ABS || !dead_sections.contains(&(oi, shndx as usize))
                })
                .filter(|(name, _)| version.matches_global(name))
                .filter(|(name, _)| !hidden_object_syms.contains(name.as_str()))
                .map(|(name, _)| name.clone())
                .collect();
            exports.sort();
            let mut all = objects.to_vec();
            let object_index = all.len();
            let output_base_name = soname.map(str::to_owned).unwrap_or_else(|| {
                std::path::Path::new(output_path)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("a.out")
                    .to_owned()
            });
            let (dynamic_object, plan) = make_script_dynamic_object(
                object_index,
                exports,
                version,
                soname,
                &output_base_name,
                dt_symbolic,
                machine,
            );
            all.push(dynamic_object);
            owned_objects = Some(all);
            script_dynamic = Some(plan);
        }
    }
    let objects: &mut [Object] = owned_objects.as_deref_mut().unwrap_or(objects);

    // ── Assign input sections to output sections ──
    // Collect allocatable + INFO-listed input sections.
    let mut unassigned: Vec<(usize, usize)> = Vec::new();
    for (oi, obj) in objects.iter().enumerate() {
        for (si, sec) in obj.sections.iter().enumerate() {
            if dead_sections.contains(&(oi, si)) {
                continue;
            }
            // Ordinary object string/symbol/relocation tables are linker
            // metadata rather than input sections.  An allocated string table
            // is different: .dynstr must participate in script matching.
            if !is_script_input(sec) {
                continue;
            }
            unassigned.push((oi, si));
        }
    }

    // Diagnose BEFORE synthesising output rules for non-alloc orphans. Those
    // rules implement placement, not an explicit match in the user's script.
    // Empty named sections count too; GC-dead sections and ELF bookkeeping do
    // not. Keep input order for reproducible diagnostics, without cloning data.
    if extras.orphan_handling != OrphanHandling::Place {
        let orphans: Vec<(usize, usize)> = unassigned
            .iter()
            .copied()
            .filter(|&(oi, si)| is_script_orphan(&script, &objects[oi].sections[si]))
            .collect();
        for &(oi, si) in &orphans {
            let section = &objects[oi].sections[si];
            let source = &objects[oi].source_name;
            match extras.orphan_handling {
                OrphanHandling::Error => {
                    return Err(format!(
                        "unplaced orphan section '{}' from '{}'",
                        section.name, source
                    ));
                }
                OrphanHandling::Warn => {
                    let message = format!(
                        "orphan section '{}' from '{}' being placed in section '{}'",
                        section.name, source, section.name
                    );
                    if extras.fatal_warnings {
                        return Err(format!("warning treated as error: {message}"));
                    }
                    lccc::cli::stderr_line(format_args!("lccc-ld: warning: {message}"));
                }
                OrphanHandling::Discard | OrphanHandling::Place => {}
            }
        }
        if extras.orphan_handling == OrphanHandling::Discard && !orphans.is_empty() {
            dead_sections.extend(orphans);
            unassigned.retain(|input| !dead_sections.contains(input));
            linker_common::prune_dead_fdes(objects, &dead_sections);
        }
    }

    // Non-alloc orphans (DWARF, `.comment`, ...) are kept, as GNU ld keeps
    // them: each unmatched name becomes `NAME 0 : { *(NAME) }` after the
    // script's own sections, the exact form the kernel's DWARF_DEBUG macro
    // spells out. Matching below is by name alone, so "no pattern in any
    // definition matches" is precisely "would be an orphan". Non-alloc
    // definitions never move dot, so no loaded address changes.
    script.sections.extend(
        non_alloc_orphan_names(&script.sections, objects, &unassigned)
            .into_iter()
            .map(non_alloc_orphan_def),
    );

    // Output section definitions in script order.
    let out_defs: Vec<&OutputSecDef> = script
        .sections
        .iter()
        .filter_map(|it| match it {
            SectionsItem::Output(o) => Some(o),
            _ => None,
        })
        .collect();

    // For each (output def, item order), record which input sections match.
    // First-match-wins across the whole script.
    let mut assigned: FxHashMap<(usize, usize), usize> = FxHashMap::default(); // input -> out_def index
    let mut assigned_item: FxHashMap<(usize, usize), usize> = FxHashMap::default(); // input -> item index
    let mut discard: FxHashSet<(usize, usize)> = FxHashSet::default();

    for (di, def) in out_defs.iter().enumerate() {
        for (ii, item) in def.items.iter().enumerate() {
            let SecItem::Input(spec) = item else { continue };
            for &(oi, si) in unassigned.iter() {
                if assigned.contains_key(&(oi, si)) || discard.contains(&(oi, si)) {
                    continue;
                }
                let name = &objects[oi].sections[si].name;
                if spec.patterns.iter().any(|p| glob_match(p, name)) {
                    if def.name == "/DISCARD/" {
                        discard.insert((oi, si));
                    } else {
                        assigned.insert((oi, si), di);
                        assigned_item.insert((oi, si), ii);
                    }
                }
            }
        }
    }

    // Orphan sections: allocatable sections not matched by any pattern get
    // appended after the last section (GNU --orphan-handling=place). For the
    // kernel script every real section is matched; orphans are mostly
    // .comment/.note.* metadata. Non-alloc orphans are dropped from the image
    // (we still emit .symtab/.strtab/.shstrtab ourselves).
    let mut orphans: Vec<(usize, usize)> = Vec::new();
    for &(oi, si) in unassigned.iter() {
        if assigned.contains_key(&(oi, si)) || discard.contains(&(oi, si)) {
            continue;
        }
        let sec = &objects[oi].sections[si];
        if sec.flags & SHF_ALLOC_ != 0 && sec.size > 0 {
            orphans.push((oi, si));
        }
    }

    // ── Layout: walk the script, maintaining dot ──
    let mut symbols: FxHashMap<String, u64> = FxHashMap::default();
    // The parser represents SIZEOF_HEADERS as this reserved symbol because the
    // value depends on PHDRS and therefore is not a context-free constant.
    // Seed it before the first assignment is evaluated: Linux's vDSO script
    // starts with `. = SIZEOF_HEADERS`, before any output section exists.
    // A synthesised PT_TLS adds a program header, so it must be counted here
    // too or SIZEOF_HEADERS under-reserves and the first section overlaps the
    // header table. Predict it from the inputs, since output sections do not
    // exist yet: any allocated SHF_TLS input section will produce one when the
    // linker synthesises segments.  GNU ld NEVER auto-adds a PT_TLS (or any
    // other header) to a script that declares a PHDRS clause -- measured on
    // binutils 2.44: `PHDRS { text PT_LOAD FILEHDR PHDRS; }` + .tdata emits
    // exactly one program header and SIZEOF_HEADERS reflects only the declared
    // ones.  An unconditional synthesis would inflate SIZEOF_HEADERS, shifting
    // every section address away from GNU's for the same script.
    let will_add_tls_phdr = script.phdrs.is_empty()
        && objects.iter().any(|o| {
            o.sections.iter().any(|sec| {
                (sec.flags & SHF_TLS_) != 0 && (sec.flags & SHF_ALLOC_) != 0 && sec.size > 0
            })
        });
    // GNU ld also writes one PT_NOTE program header per allocated note
    // section, plus a PT_GNU_PROPERTY alias for `.note.gnu.property` --
    // but, like PT_TLS, only for scripts with no PHDRS clause: with a
    // declared PHDRS block, GNU ld emits exactly the declared headers and
    // attaches note sections to whatever segment the script assigns them
    // (measured on binutils 2.44).  The prediction is needed only for the
    // auto-segment path.  It counts one header per input note section, which
    // is always >= the number of output sections that end up holding note
    // data (outputs may merge inputs), so SIZEOF_HEADERS can only
    // over-reserve -- never under-reserve -- the header table.  The exact
    // final count is recomputed after layout for `n_phdrs` and the section
    // file offsets.
    let has_note_property = objects.iter().flat_map(|o| o.sections.iter()).any(|sec| {
        sec.name == ".note.gnu.property" && (sec.flags & SHF_ALLOC_) != 0 && sec.size > 0
    });
    let note_phdr_pred = if script.phdrs.is_empty() {
        objects
            .iter()
            .flat_map(|o| o.sections.iter())
            .filter(|sec| {
                sec.name.starts_with(".note")
                    && (sec.flags & SHF_ALLOC_) != 0
                    && sec.size > 0
                    && !sec.name.contains('@')
            })
            .count()
            + usize::from(has_note_property)
    } else {
        0
    };
    symbols.insert(
        "__SIZEOF_HEADERS".into(),
        script_header_size_with(
            &script,
            usize::from(will_add_tls_phdr) + note_phdr_pred,
            machine,
        ),
    );
    // Script symbols carry expression relocatability, not merely a numeric
    // value or syntactic assignment scope.  In particular, a SECTIONS-scope
    // `end = .` remains relative to the current output section, while section
    // differences and explicit ABSOLUTE expressions are SHN_ABS.
    let mut sym_home: FxHashMap<String, String> = FxHashMap::default();
    let mut absolute_script_syms: FxHashSet<String> = FxHashSet::default();
    absolute_script_syms.insert("__SIZEOF_HEADERS".into());
    // Symbols defined by HIDDEN()/PROVIDE_HIDDEN(): emitted STV_HIDDEN and
    // kept out of .dynsym. Losing this bit exports internal markers from every
    // shared object built with a custom script.
    let mut hidden_syms: FxHashSet<String> = FxHashSet::default();
    let mut sections_meta: FxHashMap<String, (u64, u64, u64, u64)> = FxHashMap::default();
    let mut out_secs: Vec<OutSec> = Vec::new();
    let mut dot: u64 = 0;
    // Output section to which the SECTIONS-scope location counter currently
    // belongs.  An absolute `. = value` clears it until the next section.
    let mut dot_home: Option<String> = None;

    // MEMORY regions: base/limit for the overflow check, plus a per-region
    // allocation cursor so `> region` sections pack independently of `dot`.
    let mut region_bounds: FxHashMap<String, (u64, u64)> = FxHashMap::default();
    let mut region_cursor: FxHashMap<String, u64> = FxHashMap::default();
    for r in &script.memory {
        let empty_syms: FxHashMap<String, u64> = FxHashMap::default();
        let empty_secs: FxHashMap<String, (u64, u64, u64, u64)> = FxHashMap::default();
        let ctx = linker_script::EvalCtx {
            dot: 0,
            symbols: &empty_syms,
            sections: &empty_secs,
            segment_starts: None,
        };
        let origin = linker_script::eval_expr(&r.origin, &ctx)
            .map_err(|_| format!("MEMORY region '{}': ORIGIN is not a constant", r.name))?;
        let length = linker_script::eval_expr(&r.length, &ctx)
            .map_err(|_| format!("MEMORY region '{}': LENGTH is not a constant", r.name))?;
        region_bounds.insert(r.name.clone(), (origin, origin.saturating_add(length)));
        region_cursor.insert(r.name.clone(), origin);
    }

    // Deferred assignments that referenced not-yet-defined symbols; re-run to
    // fixed point after layout.
    let mut deferred: Vec<(Assignment, u64, Option<String>, bool)> = Vec::new();
    // (assignment, numeric dot, dot's output-section home, inside output body)

    // Symbol values that live inside output sections get resolved lazily:
    // we need input-section vaddrs first. We do a single forward pass, which
    // works because GNU scripts define symbols before use except for
    // cross-references handled via deferral.
    //
    // Pre-pass: seed `symbols` with per-object section-symbol placeholders? No —
    // symbol lookups during layout come from assignments only. References to
    // object symbols (e.g. `phys_startup_64 = ABSOLUTE(startup_64 - X)`) are
    // resolved through def_syms once their section has been placed.

    // Helper to resolve an object symbol to its final vaddr if its section is
    // already placed. Uses a by-(obj,sec) lookup of placed sections.
    let mut placed_map: FxHashMap<(usize, usize), u64> = FxHashMap::default();
    // Owning output-section index for each placed input section. Used for
    // relocation application: an address-based lookup is ambiguous because
    // empty marker sections (.init.begin) share addresses with real ones.
    let mut placed_owner: FxHashMap<(usize, usize), usize> = FxHashMap::default();

    // Resolve symbol via assignments or object definitions.
    fn lookup_sym(
        name: &str,
        symbols: &FxHashMap<String, u64>,
        def_syms: &FxHashMap<String, (usize, u16, u64, u64, u8)>,
        placed_map: &FxHashMap<(usize, usize), u64>,
    ) -> Option<u64> {
        if let Some(&v) = symbols.get(name) {
            return Some(v);
        }
        if let Some(&(oi, shndx, value, _, _)) = def_syms.get(name) {
            if shndx == SHN_ABS {
                return Some(value);
            }
            if let Some(&base) = placed_map.get(&(oi, shndx as usize)) {
                return Some(base + value);
            }
        }
        None
    }

    // Evaluate with object-symbol fallback; returns Err(name) on undefined.
    fn eval_full(
        e: &linker_script::Expr,
        dot: u64,
        symbols: &FxHashMap<String, u64>,
        sections_meta: &FxHashMap<String, (u64, u64, u64, u64)>,
        def_syms: &FxHashMap<String, (usize, u16, u64, u64, u8)>,
        placed_map: &FxHashMap<(usize, usize), u64>,
    ) -> Result<u64, String> {
        // Fast path: try direct eval; on undefined symbol, augment.
        let ctx = EvalCtx {
            dot,
            symbols,
            sections: sections_meta,
            segment_starts: None,
        };
        match eval_expr(e, &ctx) {
            Ok(v) => Ok(v),
            Err(EvalError::UndefinedSymbol(n)) => {
                if let Some(v) = lookup_sym(&n, symbols, def_syms, placed_map) {
                    // clone-augment (rare path)
                    let mut aug = symbols.clone();
                    aug.insert(n, v);
                    // may still hit more undefined symbols; recurse via loop
                    let mut aug2 = aug;
                    loop {
                        let ctx2 = EvalCtx {
                            dot,
                            symbols: &aug2,
                            sections: sections_meta,
                            segment_starts: None,
                        };
                        match eval_expr(e, &ctx2) {
                            Ok(v) => return Ok(v),
                            Err(EvalError::UndefinedSymbol(n2)) => {
                                match lookup_sym(&n2, &aug2, def_syms, placed_map) {
                                    Some(v2) => {
                                        aug2.insert(n2, v2);
                                    }
                                    None => return Err(n2),
                                }
                            }
                            Err(EvalError::UnknownSection(s)) => {
                                return Err(format!("section {}", s));
                            }
                            Err(EvalError::AssertFailed(m)) => {
                                return Err(format!("ASSERT failed: {}", m));
                            }
                        }
                    }
                } else {
                    Err(n)
                }
            }
            Err(EvalError::UnknownSection(s)) => Err(format!("section {}", s)),
            Err(EvalError::AssertFailed(m)) => Err(format!("ASSERT failed: {}", m)),
        }
    }

    for item in &script.sections {
        match item {
            SectionsItem::Assign(a) => {
                let expr_home = script_expr_home(
                    &a.expr,
                    dot_home.as_deref(),
                    &sym_home,
                    &absolute_script_syms,
                );
                match eval_full(
                    &a.expr,
                    dot,
                    &symbols,
                    &sections_meta,
                    &def_syms,
                    &placed_map,
                ) {
                    Ok(v) => {
                        if a.symbol == "." {
                            dot = if a.op == AssignOp::Add {
                                dot.wrapping_add(v)
                            } else {
                                v
                            };
                            if a.op == AssignOp::Set {
                                dot_home = match expr_home {
                                    ScriptExprHome::Section(home) => Some(home),
                                    ScriptExprHome::Absolute | ScriptExprHome::Unresolved => None,
                                };
                            }
                        } else {
                            let nv = if a.op == AssignOp::Add {
                                symbols.get(&a.symbol).copied().unwrap_or(0).wrapping_add(v)
                            } else {
                                v
                            };
                            if !(a.provide
                                && (symbols.contains_key(&a.symbol)
                                    || def_syms.contains_key(&a.symbol)))
                            {
                                symbols.insert(a.symbol.clone(), nv);
                                sym_home.remove(&a.symbol);
                                absolute_script_syms.remove(&a.symbol);
                                match expr_home {
                                    ScriptExprHome::Section(home) => {
                                        sym_home.insert(a.symbol.clone(), home);
                                    }
                                    ScriptExprHome::Absolute => {
                                        absolute_script_syms.insert(a.symbol.clone());
                                    }
                                    ScriptExprHome::Unresolved => {}
                                }
                                if a.hidden {
                                    hidden_syms.insert(a.symbol.clone());
                                }
                            }
                        }
                    }
                    Err(_) => deferred.push((a.clone(), dot, dot_home.clone(), false)),
                }
            }
            SectionsItem::Assert(e, msg) => {
                // Defer asserts until after layout (sections sized).
                deferred.push((
                    Assignment {
                        symbol: "__assert__".into(),
                        op: AssignOp::Set,
                        expr: linker_script::Expr::Assert(Box::new(e.clone()), msg.clone()),
                        provide: false,
                        hidden: false,
                    },
                    dot,
                    dot_home.clone(),
                    false,
                ));
            }
            SectionsItem::Output(def) => {
                if def.name == "/DISCARD/" {
                    continue;
                }
                let di = out_defs.iter().position(|d| std::ptr::eq(*d, def)).unwrap();

                // Non-alloc convention: explicit address 0 (debug sections) or (INFO).
                let explicit_zero = matches!(def.address, Some(linker_script::Expr::Num(0)));
                let is_alloc = !def.info && !explicit_zero;

                // Section start: explicit address, region base, or dot.
                //
                // `> region` sets the VMA from the region's allocation cursor,
                // so consecutive sections assigned to a region pack into it
                // independently of the global dot. An explicit address still
                // wins, matching GNU ld.
                let mut sec_start = if let Some(ref ae) = def.address {
                    eval_full(ae, dot, &symbols, &sections_meta, &def_syms, &placed_map)
                        .map_err(|e| format!("cannot evaluate address of {}: {}", def.name, e))?
                } else if let Some(ref rname) = def.region {
                    *region_cursor.get(rname.as_str()).ok_or_else(|| {
                        format!(
                            "linker script: section {} assigned to undefined MEMORY region '{}'",
                            def.name, rname
                        )
                    })?
                } else {
                    dot
                };
                if let Some(ref al) = def.align {
                    let a = eval_full(
                        al,
                        sec_start,
                        &symbols,
                        &sections_meta,
                        &def_syms,
                        &placed_map,
                    )
                    .unwrap_or(1)
                    .max(1);
                    sec_start = align_script_addr(sec_start, a, &def.name)?;
                } else if def.address.is_none() {
                    // GNU ld aligns the OUTPUT section start to the largest
                    // alignment among its (first-item) input sections, not
                    // just each input within the section. Without this,
                    // .text can start at an unaligned dot (observed as a
                    // 0x35-byte skew vs GNU ld on the kernel decompressor).
                    let di_self = di;
                    let max_in_align = unassigned
                        .iter()
                        .filter(|k| assigned.get(k) == Some(&di_self))
                        .map(|&(oi, si)| objects[oi].sections[si].addralign.max(1))
                        .max()
                        .unwrap_or(1);
                    if max_in_align > 1 {
                        sec_start = align_script_addr(sec_start, max_in_align, &def.name)?;
                    }
                }

                let mut cur = sec_start;
                let mut placed: Vec<Placed> = Vec::new();
                let mut max_align: u64 = 1;
                let mut sh_type = SHT_PROGBITS_;
                let mut flags: u64 = 0;
                let mut any_progbits = false;
                let mut data_commands: Vec<(u64, u8, linker_script::Expr)> = Vec::new();

                // Gather matched inputs per item, in item order.
                for (ii, sitem) in def.items.iter().enumerate() {
                    match sitem {
                        SecItem::Assign(a) => {
                            // In-section assignments evaluate against the walking dot.
                            // SIZEOF(this output section) is a forward reference
                            // until the section body has been laid out.
                            if expr_references_sizeof(&a.expr, &def.name) {
                                deferred.push((a.clone(), cur, Some(def.name.clone()), true));
                                continue;
                            }
                            match eval_full(
                                &a.expr,
                                cur,
                                &symbols,
                                &sections_meta,
                                &def_syms,
                                &placed_map,
                            ) {
                                Ok(v) => {
                                    if a.symbol == "." {
                                        let nv = if a.op == AssignOp::Add {
                                            cur.wrapping_add(v)
                                        } else {
                                            v
                                        };
                                        if nv < cur && a.op == AssignOp::Set {
                                            // moving dot backwards is an error in ld; clamp
                                            cur = nv.max(sec_start);
                                        } else {
                                            cur = nv;
                                        }
                                    } else {
                                        let v = if !expr_contains_absolute(&a.expr)
                                            && script_value_form(
                                                &a.expr,
                                                &sym_home,
                                                &absolute_script_syms,
                                            ) == ScriptValueForm::Offset
                                        {
                                            sec_start.wrapping_add(v)
                                        } else {
                                            v
                                        };
                                        let nv = if a.op == AssignOp::Add {
                                            symbols
                                                .get(&a.symbol)
                                                .copied()
                                                .unwrap_or(0)
                                                .wrapping_add(v)
                                        } else {
                                            v
                                        };
                                        if !(a.provide
                                            && (symbols.contains_key(&a.symbol)
                                                || def_syms.contains_key(&a.symbol)))
                                        {
                                            symbols.insert(a.symbol.clone(), nv);
                                            sym_home.remove(&a.symbol);
                                            absolute_script_syms.remove(&a.symbol);
                                            if expr_contains_absolute(&a.expr) {
                                                absolute_script_syms.insert(a.symbol.clone());
                                            } else {
                                                sym_home.insert(a.symbol.clone(), def.name.clone());
                                            }
                                            if a.hidden {
                                                hidden_syms.insert(a.symbol.clone());
                                            }
                                        }
                                    }
                                }
                                Err(_) => {
                                    deferred.push((a.clone(), cur, Some(def.name.clone()), true))
                                }
                            }
                        }
                        SecItem::Assert(e, msg) => {
                            deferred.push((
                                Assignment {
                                    symbol: "__assert__".into(),
                                    op: AssignOp::Set,
                                    expr: linker_script::Expr::Assert(
                                        Box::new(e.clone()),
                                        msg.clone(),
                                    ),
                                    provide: false,
                                    hidden: false,
                                },
                                cur,
                                Some(def.name.clone()),
                                true,
                            ));
                        }
                        SecItem::Data { width, expr } => {
                            // Data directives are byte-packed: unlike input
                            // sections they impose no implicit alignment.  The
                            // expression may refer to symbols defined later,
                            // so reserve its width now and evaluate it after
                            // the layout/deferred-assignment fixed point.
                            data_commands.push((cur - sec_start, *width, expr.clone()));
                            cur = cur.checked_add(*width as u64).ok_or_else(|| {
                                format!(
                                    "linker script: data directive in {} overflows address space",
                                    def.name
                                )
                            })?;
                            any_progbits = true;
                            if is_alloc {
                                flags |= SHF_ALLOC_;
                            }
                        }
                        SecItem::Constructors => { /* ELF: no-op */ }
                        SecItem::Input(spec) => {
                            // Collect matching inputs assigned to (di, ii).
                            let mut ins: Vec<(usize, usize)> = unassigned
                                .iter()
                                .filter(|k| {
                                    assigned.get(k) == Some(&di)
                                        && assigned_item.get(k) == Some(&ii)
                                })
                                .copied()
                                .collect();
                            match spec.sort {
                                SortKind::ByName | SortKind::ByInitPriority => {
                                    ins.sort_by(|a, b| {
                                        objects[a.0].sections[a.1]
                                            .name
                                            .cmp(&objects[b.0].sections[b.1].name)
                                            .then(a.cmp(b))
                                    });
                                }
                                SortKind::ByAlignment => {
                                    ins.sort_by(|a, b| {
                                        objects[b.0].sections[b.1]
                                            .addralign
                                            .cmp(&objects[a.0].sections[a.1].addralign)
                                            .then(a.cmp(b))
                                    });
                                }
                                SortKind::None => {
                                    // GNU ld: command-line (object) order, section order
                                    ins.sort();
                                }
                            }
                            for (oi, si) in ins {
                                let sec = &objects[oi].sections[si];
                                let a = sec.addralign.max(1);
                                cur = align_script_addr(cur, a, &def.name)?;
                                placed_map.insert((oi, si), cur);
                                placed_owner.insert((oi, si), out_secs.len());
                                placed.push(Placed {
                                    obj_idx: oi,
                                    sec_idx: si,
                                    vaddr: cur,
                                    size: sec.size,
                                });
                                cur = cur.checked_add(sec.size).ok_or_else(|| {
                                    format!(
                                        "linker script: section {} exceeds address space",
                                        def.name
                                    )
                                })?;
                                if a > max_align {
                                    max_align = a;
                                }
                                if sec.sh_type == SHT_PROGBITS_ {
                                    any_progbits = true;
                                }
                                if sec.sh_type != SHT_NOBITS_
                                    && sec.sh_type != SHT_PROGBITS_
                                    && sh_type == SHT_PROGBITS_
                                    && !any_progbits
                                {
                                    sh_type = sec.sh_type;
                                }
                                flags |= sec.flags
                                    & (SHF_WRITE_ | SHF_ALLOC_ | SHF_EXECINSTR_ | SHF_TLS_);
                            }
                        }
                    }
                }

                if std::env::var("LCCC_LD_MAP").is_ok() {
                    for p in &placed {
                        lccc::cli::stderr_line(format_args!(
                            "MAP {} 0x{:x} 0x{:x} {}({})",
                            def.name,
                            p.vaddr,
                            p.size,
                            objects[p.obj_idx].source_name,
                            objects[p.obj_idx].sections[p.sec_idx].name
                        ));
                    }
                }

                let size = cur.saturating_sub(sec_start);
                // Data commands contribute real bytes even when every
                // matched input (including a synthetic COMMON) is NOBITS.
                let nobits = data_commands.is_empty()
                    && def.fill.is_none()
                    && if placed.is_empty() {
                        size > 0 && (def.name.starts_with(".bss") || def.name.starts_with(".brk"))
                    } else {
                        placed
                            .iter()
                            .all(|p| objects[p.obj_idx].sections[p.sec_idx].sh_type == SHT_NOBITS_)
                    };
                if !data_commands.is_empty() {
                    sh_type = SHT_PROGBITS_;
                }

                // GNU ld's default text_read_only policy clears WRITE on
                // the canonical .text output after combining input flags
                // (ldlang.c: "Look for a text section and set the readonly
                // attribute in it"). Other output names retain the union of
                // input flags, including empty typed markers.
                if def.name == ".text" {
                    flags &= !SHF_WRITE_;
                }
                if is_alloc {
                    flags |= SHF_ALLOC_;
                }

                let lma = if let Some(ref at) = def.at_lma {
                    // AT() may reference ADDR(this-section): publish addr first.
                    sections_meta.insert(def.name.clone(), (sec_start, size, max_align, sec_start));
                    eval_full(
                        at,
                        sec_start,
                        &symbols,
                        &sections_meta,
                        &def_syms,
                        &placed_map,
                    )
                    .map_err(|e| format!("cannot evaluate AT() of {}: {}", def.name, e))?
                } else {
                    sec_start
                };
                sections_meta.insert(def.name.clone(), (sec_start, size, max_align, lma));

                // MEMORY region accounting. Overrunning a region is the single
                // most common linker-script mistake, and an unchecked overrun
                // produces an image whose sections silently overlap. Diagnose
                // it by name, with the overflow amount, like GNU ld does.
                if let Some(rname) = def.region.as_deref() {
                    let end = sec_start.saturating_add(size);
                    if let Some(&(origin, limit)) = region_bounds.get(rname) {
                        if end > limit {
                            return Err(format!(
                                "linker script: section {} overflows MEMORY region '{}' by \
                                 {} bytes (region {:#x}..{:#x}, section {:#x}..{:#x})",
                                def.name,
                                rname,
                                end - limit,
                                origin,
                                limit,
                                sec_start,
                                end
                            ));
                        }
                    }
                    region_cursor.insert(rname.to_string(), end);
                }
                if let Some(rname) = def.lma_region.as_deref() {
                    // AT> region: the load image must fit too.
                    if let Some(&(origin, limit)) = region_bounds.get(rname) {
                        let lend = lma.saturating_add(size);
                        if lend > limit {
                            return Err(format!(
                                "linker script: load image of {} overflows MEMORY region \
                                 '{}' by {} bytes (region {:#x}..{:#x})",
                                def.name,
                                rname,
                                lend - limit,
                                origin,
                                limit
                            ));
                        }
                    }
                }

                out_secs.push(OutSec {
                    name: def.name.clone(),
                    vaddr: sec_start,
                    lma,
                    size,
                    align: max_align,
                    sh_type: if nobits { SHT_NOBITS_ } else { sh_type },
                    flags,
                    file_offset: 0,
                    is_alloc,
                    nobits,
                    phdrs: def.phdrs.clone(),
                    fill: def.fill,
                    placed,
                    data_commands,
                });

                if is_alloc {
                    dot = cur;
                    dot_home = Some(def.name.clone());
                }
            }
        }
    }

    // Append orphan alloc sections at the end, one output section per name
    // (GNU ld merges same-named orphans; one header per input fragment would
    // make ADDR/SIZEOF and __start_/__stop_ see only the last fragment).
    for group in group_by_name(&orphans, objects) {
        let first = &objects[group[0].0].sections[group[0].1];
        let name = first.name.clone();
        let align = group
            .iter()
            .map(|&(oi, si)| objects[oi].sections[si].addralign.max(1))
            .max()
            .unwrap_or(1);
        dot = align_script_addr(dot, align, &name)?;
        let start = dot;
        let owner = out_secs.len();
        let mut placed = Vec::with_capacity(group.len());
        let (mut flags, mut nobits) = (0u64, true);
        for &(oi, si) in &group {
            let sec = &objects[oi].sections[si];
            dot = align_script_addr(dot, sec.addralign.max(1), &name)?;
            placed_map.insert((oi, si), dot);
            placed_owner.insert((oi, si), owner);
            placed.push(Placed {
                obj_idx: oi,
                sec_idx: si,
                vaddr: dot,
                size: sec.size,
            });
            dot = dot
                .checked_add(sec.size)
                .ok_or_else(|| format!("linker script: section {name} exceeds address space"))?;
            flags |= sec.flags & !SHF_GROUP_;
            nobits &= sec.sh_type == SHT_NOBITS_;
        }
        let size = dot - start;
        dot_home = Some(name.clone());
        sections_meta.insert(name.clone(), (start, size, align, start));
        out_secs.push(OutSec {
            name,
            vaddr: start,
            lma: start,
            size,
            align,
            // A NOBITS member mixed with file-backed ones is materialised
            // as zeros, as in any PROGBITS output section.
            sh_type: if nobits {
                SHT_NOBITS_
            } else if first.sh_type == SHT_NOBITS_ {
                SHT_PROGBITS_
            } else {
                first.sh_type
            },
            flags,
            file_offset: 0,
            is_alloc: true,
            nobits,
            phdrs: Vec::new(),
            fill: None,
            placed,
            data_commands: Vec::new(),
        });
    }

    // ── Re-run deferred assignments to fixed point ──
    // `--defsym` values that read addresses join the same fixed point: a
    // script assignment may read a `--defsym` and vice versa.
    let mut made_progress = true;
    let mut pending = deferred;
    while made_progress && !(pending.is_empty() && script_defsyms.deferred.is_empty()) {
        made_progress = script_defsyms.resolve(
            &mut def_syms,
            |n| symbols.get(n).copied(),
            |(oi, shndx, value, _, _)| {
                if shndx == SHN_ABS {
                    Some(value)
                } else {
                    placed_map.get(&(oi, shndx as usize)).map(|b| b + value)
                }
            },
        )?;
        let mut still: Vec<(Assignment, u64, Option<String>, bool)> = Vec::new();
        for (a, adot, adot_home, in_output_body) in pending.into_iter() {
            match eval_full(
                &a.expr,
                adot,
                &symbols,
                &sections_meta,
                &def_syms,
                &placed_map,
            ) {
                Ok(v) => {
                    made_progress = true;
                    if a.symbol == "__assert__" || a.symbol == "." {
                        continue;
                    }
                    if a.provide
                        && (symbols.contains_key(&a.symbol) || def_syms.contains_key(&a.symbol))
                    {
                        continue;
                    }
                    let v = if in_output_body
                        && !expr_contains_absolute(&a.expr)
                        && script_value_form(&a.expr, &sym_home, &absolute_script_syms)
                            == ScriptValueForm::Offset
                    {
                        adot_home
                            .as_ref()
                            .and_then(|home| sections_meta.get(home))
                            .map(|section| section.0.wrapping_add(v))
                            .unwrap_or(v)
                    } else {
                        v
                    };
                    let nv = if a.op == AssignOp::Add {
                        symbols.get(&a.symbol).copied().unwrap_or(0).wrapping_add(v)
                    } else {
                        v
                    };
                    symbols.insert(a.symbol.clone(), nv);
                    sym_home.remove(&a.symbol);
                    absolute_script_syms.remove(&a.symbol);
                    let home = if in_output_body && !expr_contains_absolute(&a.expr) {
                        adot_home
                            .clone()
                            .map(ScriptExprHome::Section)
                            .unwrap_or(ScriptExprHome::Unresolved)
                    } else {
                        script_expr_home(
                            &a.expr,
                            adot_home.as_deref(),
                            &sym_home,
                            &absolute_script_syms,
                        )
                    };
                    match home {
                        ScriptExprHome::Section(section) => {
                            sym_home.insert(a.symbol.clone(), section);
                        }
                        ScriptExprHome::Absolute => {
                            absolute_script_syms.insert(a.symbol.clone());
                        }
                        ScriptExprHome::Unresolved => {}
                    }
                    if a.hidden {
                        hidden_syms.insert(a.symbol.clone());
                    }
                }
                Err(_) => still.push((a, adot, adot_home, in_output_body)),
            }
        }
        pending = still;
    }
    if let Some(e) = script_defsyms.unresolved_error() {
        return Err(e);
    }
    // Evaluate top-level assigns/asserts (PROVIDE etc.) the same way.
    for a in &script.top_assigns {
        if let Ok(v) = eval_full(
            &a.expr,
            dot,
            &symbols,
            &sections_meta,
            &def_syms,
            &placed_map,
        ) {
            if a.symbol == "." {
                continue;
            }
            if a.provide && (symbols.contains_key(&a.symbol) || def_syms.contains_key(&a.symbol)) {
                continue;
            }
            symbols.insert(a.symbol.clone(), v);
            sym_home.remove(&a.symbol);
            absolute_script_syms.remove(&a.symbol);
            match script_expr_home(
                &a.expr,
                dot_home.as_deref(),
                &sym_home,
                &absolute_script_syms,
            ) {
                ScriptExprHome::Section(section) => {
                    sym_home.insert(a.symbol.clone(), section);
                }
                ScriptExprHome::Absolute => {
                    absolute_script_syms.insert(a.symbol.clone());
                }
                ScriptExprHome::Unresolved => {}
            }
            if a.hidden {
                hidden_syms.insert(a.symbol.clone());
            }
        }
    }
    for (e, msg) in &script.top_asserts {
        if let Err(err) = eval_full(e, dot, &symbols, &sections_meta, &def_syms, &placed_map) {
            return Err(format!("linker script assert: {} ({})", msg, err));
        }
    }
    for (a, adot, _, _) in &pending {
        // Remaining failures: asserts get reported, plain assigns error out.
        match eval_full(
            &a.expr,
            *adot,
            &symbols,
            &sections_meta,
            &def_syms,
            &placed_map,
        ) {
            Ok(_) => {}
            Err(e) => {
                if a.symbol == "__assert__" {
                    return Err(format!("linker script ASSERT failed: {}", e));
                }
                // PROVIDE of an unresolvable symbol that nothing references is OK.
                if !a.provide {
                    return Err(format!(
                        "linker script: cannot resolve assignment {} = ... ({})",
                        a.symbol, e
                    ));
                }
            }
        }
    }

    // GNU ld defines __start_SEC/__stop_SEC for every output section whose
    // name is a C identifier when an input references them and nothing
    // defines them (registries built with __attribute__((section)) rely on
    // it). They bracket the whole output section.
    let wanted_bounds: FxHashSet<&str> = objects
        .iter()
        .flat_map(|obj| obj.symbols.iter())
        .filter(|sym| sym.shndx == SHN_UNDEF && !sym.is_local())
        .map(|sym| sym.name.as_str())
        .filter(|name| name.starts_with("__start_") || name.starts_with("__stop_"))
        .collect();
    if !wanted_bounds.is_empty() {
        for os in &out_secs {
            if !linker_common::is_valid_c_identifier_for_section(&os.name) {
                continue;
            }
            for (symbol, value) in [
                (format!("__start_{}", os.name), os.vaddr),
                (format!("__stop_{}", os.name), os.vaddr + os.size),
            ] {
                if wanted_bounds.contains(symbol.as_str())
                    && !symbols.contains_key(&symbol)
                    && !def_syms.contains_key(&symbol)
                {
                    sym_home.insert(symbol.clone(), os.name.clone());
                    symbols.insert(symbol, value);
                }
            }
        }
    }

    // i386 PIC sequences address symbols relative to the conventional GOT
    // base. A vDSO has no GOT entries; GNU ld defines the base immediately
    // after `.dynamic`, and R_386_GOTPC/GOTOFF still use it. Define the same
    // absolute address before relocation resolution.
    if machine == ScriptMachine::I386 && !symbols.contains_key("_GLOBAL_OFFSET_TABLE_") {
        if let Some(&(addr, size, _, _)) = sections_meta.get(".dynamic") {
            symbols.insert("_GLOBAL_OFFSET_TABLE_".into(), addr + size);
            sym_home.insert("_GLOBAL_OFFSET_TABLE_".into(), ".dynamic".into());
        }
    }

    // ── Resolve every symbol needed by relocations ──
    // resolve(obj, sym) -> Option<vaddr>
    let resolve = |oi: usize, sym: &linker_common::Elf64Symbol| -> Option<u64> {
        if sym.sym_type() == STT_SECTION {
            return placed_map.get(&(oi, sym.shndx as usize)).copied();
        }
        if !sym.name.is_empty() {
            if sym.is_local() {
                if sym.shndx == SHN_ABS {
                    return Some(sym.value);
                }
                return placed_map
                    .get(&(oi, sym.shndx as usize))
                    .map(|b| b + sym.value);
            }
            if let Some(&v) = symbols.get(sym.name.as_str()) {
                return Some(v);
            }
            if let Some(&(doi, shndx, value, _, _)) = def_syms.get(sym.name.as_str()) {
                if shndx == SHN_ABS {
                    return Some(value);
                }
                return placed_map.get(&(doi, shndx as usize)).map(|b| b + value);
            }
            if sym.is_undefined() && sym.is_weak() {
                return Some(0);
            }
            return None;
        }
        if sym.shndx == SHN_ABS {
            return Some(sym.value);
        }
        placed_map
            .get(&(oi, sym.shndx as usize))
            .map(|b| b + sym.value)
    };

    // ── File layout ──
    // Compute program headers from PHDRS + section->phdr assignments.
    // Sections inherit the previous section's phdr list when unspecified (GNU rule).
    let mut cur_phdrs: Vec<String> = Vec::new();
    let mut sec_phdrs: Vec<Vec<String>> = Vec::with_capacity(out_secs.len());
    for os in &out_secs {
        if !os.phdrs.is_empty() {
            cur_phdrs = os.phdrs.clone();
        }
        if os.is_alloc {
            sec_phdrs.push(cur_phdrs.clone());
        } else {
            sec_phdrs.push(Vec::new());
        }
    }

    // ELF header + phdrs at file start.
    let declared_phdrs = &script.phdrs;
    // A script that places SHF_TLS sections but declares no PT_TLS gets one
    // synthesised -- but only on the auto-segment path (no PHDRS clause).
    // Without the header the loader never allocates the thread block, so every
    // %fs-relative access reads whatever happens to precede the TCB -- the
    // relocations are correct and the program still misbehaves.  A script that
    // declares a PHDRS block gets exactly the declared headers, matching GNU
    // ld (binutils 2.44): a `.tdata` under `PHDRS { text PT_LOAD FILEHDR
    // PHDRS; }` emits no PT_TLS, and SIZEOF_HEADERS counts the declared
    // headers only.
    //
    // This must agree with `will_add_tls_phdr` above, which fed SIZEOF_HEADERS.
    let needs_tls_phdr = script.phdrs.is_empty()
        && out_secs
            .iter()
            .any(|o| (o.flags & SHF_TLS_) != 0 && o.is_alloc);
    debug_assert_eq!(
        needs_tls_phdr, will_add_tls_phdr,
        "PT_TLS prediction disagreed with the final layout; SIZEOF_HEADERS would be wrong"
    );
    // The note segments (one PT_NOTE per allocated note output section
    // plus the PT_GNU_PROPERTY alias) count toward the header table exactly
    // like the synthesised PT_TLS does, or the first section's file offset
    // would land inside the program header table.  Counted from the final
    // layout so it is exact by construction.  Like PT_TLS, they exist only on
    // the auto-segment path: a declared PHDRS block suppresses them in GNU ld,
    // and counting them anyway desynchronised e_phnum/file-offset seeding from
    // the headers actually written -- the vDSO (PHDRS declaring `note
    // PT_NOTE`) got a phantom fifth NULL phdr, a 0x1000-skewed first-section
    // file offset (headers seeded for 5 phdrs while SIZEOF_HEADERS seeded 4)
    // and a PT_LOAD with p_filesz > p_memsz, which vdso2c rejects.
    let auto_note_phdrs = script.phdrs.is_empty();
    let has_note_property_out = out_secs.iter().any(|o| {
        o.is_alloc
            && o.size > 0
            && o.placed.iter().any(|pl| {
                pl.size > 0
                    && objects[pl.obj_idx]
                        .sections
                        .get(pl.sec_idx)
                        .is_some_and(|s| s.name == ".note.gnu.property")
            })
    });
    let note_phdr_actual = if auto_note_phdrs {
        out_secs
            .iter()
            .filter(|o| o.is_alloc && o.size > 0 && o.name.starts_with(".note"))
            .count()
            + usize::from(has_note_property_out)
    } else {
        0
    };
    let n_phdrs = declared_phdrs.len().max(1) + usize::from(needs_tls_phdr) + note_phdr_actual;
    let mut file_off = script_header_size_with(
        &script,
        usize::from(needs_tls_phdr) + note_phdr_actual,
        machine,
    );

    // Assign file offsets: alloc PROGBITS sections in vaddr order get offsets
    // congruent to their LMA modulo the requested maximum page size. The x86
    // default is 4 KiB; the kernel proper requests 2 MiB explicitly, while its
    // vDSO explicitly requests 4 KiB.
    // Public script-link entry points may be called without the command-line
    // parser. Preserve GNU's zero/default spelling and reject other invalid
    // values rather than silently substituting a 2 MiB alignment.
    let page = match max_page_size {
        0 => 0x1000,
        page if page >= 0x1000 && page.is_power_of_two() => page,
        page if page.is_power_of_two() => {
            return Err(format!(
                "unsupported maximum page size `{page:#x}': LCCC requires at least 0x1000"
            ));
        }
        _ => return Err(format!("invalid maximum page size `{max_page_size:#x}'")),
    };
    let mut order: Vec<usize> = (0..out_secs.len()).collect();
    order.sort_by_key(|&i| (!out_secs[i].is_alloc, out_secs[i].lma));

    let (implicit_load, declared_loads) = if declared_phdrs.is_empty() {
        (
            Some(loads::implicit(&mut out_secs, &mut file_off, page)?),
            Vec::new(),
        )
    } else {
        let loads = loads::declared(
            &mut out_secs,
            declared_phdrs,
            &sec_phdrs,
            &mut file_off,
            page,
            machine.ehdr_size(),
        )?;
        // File-backed sections not assigned to any LOAD (for example a
        // :NONE section) still have contents, but no mapping constrains them.
        for &i in &order {
            let os = &mut out_secs[i];
            if !os.is_alloc || os.nobits || os.size == 0 || os.file_offset != 0 {
                continue;
            }
            os.file_offset = loads::congruent(file_off, os.vaddr, os.align)?;
            file_off = os
                .file_offset
                .checked_add(os.size)
                .ok_or("linker script: section size overflows file")?;
        }
        (None, loads)
    };
    // Non-allocated PROGBITS still occupy the file. DWARF sections are often
    // hundreds of MiB in a kernel build; assigning all of them the same final
    // alloc offset while writing none of their bytes produced section headers
    // extending past EOF and made pahole/nm reject the image. Pack them after
    // the load image at their own alignment, without page congruence.
    for os in out_secs
        .iter_mut()
        .filter(|os| !os.is_alloc && !os.nobits && os.size > 0)
    {
        let align = os.align.max(1);
        file_off = file_off
            .checked_add(align - 1)
            .ok_or("non-allocated section file offset overflows")?
            & !(align - 1);
        os.file_offset = file_off;
        file_off = file_off
            .checked_add(os.size)
            .ok_or("non-allocated section size overflows output")?;
    }
    // NOBITS and empty sections point at the current file offset (no data).
    for os in out_secs.iter_mut() {
        if (os.nobits && os.file_offset == 0) || os.size == 0 {
            os.file_offset = file_off;
        }
    }

    // ── Build output image ──
    let image_size =
        usize::try_from(file_off).map_err(|_| "linker script: image too large for host")?;
    if machine == ScriptMachine::I386 && file_off > u64::from(u32::MAX) {
        return Err("linker script: file image does not fit in ELF32".into());
    }
    let mut out = Vec::new();
    out.try_reserve_exact(image_size).map_err(|e| {
        format!("linker script: cannot allocate file image of {file_off:#x} bytes: {e}")
    })?;
    out.resize(image_size, 0u8);

    // Fill patterns + section data
    for os in &out_secs {
        if os.nobits || os.size == 0 {
            continue;
        }
        let base = os.file_offset as usize;
        if let Some(fill) = os.fill {
            // GNU ld uses the fill value as a (big-endian) byte pattern; the
            // kernel's 0xcccccccc means "fill gaps with int3".
            let b = [
                (fill >> 24) as u8,
                (fill >> 16) as u8,
                (fill >> 8) as u8,
                fill as u8,
            ];
            let pat: &[u8] = if fill <= 0xff { &b[3..] } else { &b[..] };
            for k in 0..os.size as usize {
                out[base + k] = pat[k % pat.len()];
            }
        }
        for p in &os.placed {
            let data = &objects[p.obj_idx].section_data[p.sec_idx];
            if data.is_empty() {
                continue;
            }
            let off = base + (p.vaddr - os.vaddr) as usize;
            let end = off + data.len();
            if end <= out.len() {
                out[off..end].copy_from_slice(data);
            }
        }
        for (offset, width, expr) in &os.data_commands {
            let command_vaddr = os.vaddr + *offset;
            let value = eval_full(
                expr,
                command_vaddr,
                &symbols,
                &sections_meta,
                &def_syms,
                &placed_map,
            )
            .map_err(|e| {
                format!(
                    "cannot evaluate {}-byte data directive in {} at {:#x}: {}",
                    width, os.name, command_vaddr, e
                )
            })?;
            let off = base.checked_add(*offset as usize).ok_or_else(|| {
                format!(
                    "linker script: data directive offset overflows in {}",
                    os.name
                )
            })?;
            let end = off.checked_add(*width as usize).ok_or_else(|| {
                format!(
                    "linker script: data directive width overflows in {}",
                    os.name
                )
            })?;
            if end > out.len() {
                return Err(format!(
                    "linker script: data directive in {} falls outside output",
                    os.name
                ));
            }
            let bytes = value.to_le_bytes();
            out[off..end].copy_from_slice(&bytes[..*width as usize]);
        }
    }

    // ── TLS segment bounds ──
    //
    // Initial-Exec TLS offsets are measured from the *end* of the TLS block,
    // because %fs:0 points just past it on x86-64. The block spans every
    // SHF_TLS output section; .tbss contributes to the memory size but not to
    // the file image, exactly as in a PT_TLS program header.
    //
    // `tls_mem_size` below is the thread-pointer offset of the block start,
    // which is what the loader computes, not the raw p_memsz: the smallest
    // offset >= p_memsz that keeps the block congruent to p_vaddr modulo
    // p_align (glibc `_dl_determine_tlsoffset`: `roundup(memsz - fb, align)
    // + fb` with `fb = -p_vaddr & (align - 1)`; musl computes the same).
    // The script controls placement, so p_vaddr need not be aligned, and
    // p_memsz need not be a multiple of p_align.
    let (tls_addr, tls_mem_size) = {
        let mut lo = u64::MAX;
        let mut hi = 0u64;
        let mut align = 1u64;
        for os in out_secs
            .iter()
            .filter(|o| (o.flags & SHF_TLS_) != 0 && o.is_alloc)
        {
            lo = lo.min(os.vaddr);
            hi = hi.max(os.vaddr + os.size);
            align = align.max(os.align.max(1));
        }
        if lo == u64::MAX {
            (0u64, 0u64)
        } else {
            let memsz = hi - lo;
            let first_byte = lo.wrapping_neg() & (align - 1);
            (lo, memsz + (first_byte.wrapping_sub(memsz) & (align - 1)))
        }
    };

    // ── Relocation helpers ──
    //
    // A 32-bit displacement that does not fit is the classic way a large image
    // gets silently corrupted: the truncated value points somewhere plausible
    // and the failure surfaces much later as a wild jump. Diagnose instead.
    /// The one shape every range diagnostic in this linker uses.
    ///
    /// It follows GNU ld ("relocation truncated to fit: R_X86_64_PC32 against
    /// symbol `farpc'") and keeps the one piece of advice that actually helps
    /// here. The executable and shared paths already said "truncated to fit"; a
    /// third phrasing for the same failure means a user who learned to grep one
    /// cannot find the other, and a tool that reports the same class of error
    /// three different ways is three ways to be misread.
    fn reloc_range_err(kind: &str, v: i64, sym: &str, src: &str) -> String {
        format!(
            "script link: relocation truncated to fit: {kind} against symbol '{sym}' \
                 in {src}: value {v:#x} does not fit its field \
                 (image too large or wrong load address?)"
        )
    }

    /// Range-check a 32-bit PC-relative displacement.
    ///
    /// The type name in the diagnostic comes from the table that defines the type
    /// -- `reloc_field::name` for ELF64, `i386_field` for ELF32 -- rather than
    /// from a literal here. This checker serves both machines, so a hardcoded
    /// "R_X86_64_PC32" would name the wrong ABI on the i386 path, and a
    /// diagnostic that points at the wrong relocation table sends the user after
    /// a fix that cannot work. Deriving it makes the name unforgeable: it is the
    /// same source the encoder itself consults.
    fn check_pcrel32(v: i64, sym: &str, src: &str, rtype: u32, elf64: bool) -> Result<(), String> {
        if !(i32::MIN as i64..=i32::MAX as i64).contains(&v) {
            let kind = if elf64 {
                reloc_field::name(rtype)
            } else {
                i386_field(rtype).map(|(n, _)| n)
            }
            .unwrap_or("32-bit PC-relative relocation");
            return Err(reloc_range_err(kind, v, sym, src));
        }
        Ok(())
    }

    // ── Apply relocations ──
    //
    // TLS GD/LD relaxation rewrites a multi-instruction sequence, and the
    // `__tls_get_addr` call inside it carries its OWN PLT32/GOTPCRELX
    // relocation. Applying that one afterwards would patch a displacement into
    // bytes that are no longer a call. Record the consumed byte ranges and
    // skip any relocation landing inside them.
    let mut tls_consumed: Vec<(usize, usize)> = Vec::new();
    let mut undefined: Vec<String> = Vec::new();
    for (oi, obj) in objects.iter().enumerate() {
        for (si, relas) in obj.relocations.iter().enumerate() {
            if relas.is_empty() {
                continue;
            }
            let Some(&sec_vaddr) = placed_map.get(&(oi, si)) else {
                continue;
            };
            let Some(&owner) = placed_owner.get(&(oi, si)) else {
                continue;
            };
            let os = &out_secs[owner];
            if os.nobits {
                continue;
            }
            let sec_foff = os.file_offset + (sec_vaddr - os.vaddr);

            // Loop-invariant parts of the offset check below, hoisted out of the
            // per-relocation loop.
            let in_sec = &obj.sections[si];
            let (sec_size, sec_name) = (in_sec.size, in_sec.name.as_str());
            let obj_name = obj.source_name.as_str();

            for rela in relas {
                let sidx = rela.sym_idx as usize;
                if sidx >= obj.symbols.len() {
                    continue;
                }
                {
                    let fp_chk = (sec_foff + rela.offset) as usize;
                    if tls_consumed.iter().any(|&(a, b)| fp_chk >= a && fp_chk < b) {
                        continue;
                    }
                }
                let sym = &obj.symbols[sidx];
                let p = sec_vaddr + rela.offset;
                let fp = (sec_foff + rela.offset) as usize;
                let a = rela.addend;
                // GNU ld refuses a relocation whose field crosses the end of the
                // section it patches (bfd_reloc_outofrange, reported as "error
                // 4"). The parser already rejects an offset outside the section
                // altogether; this is the width-aware half of the same rule, and
                // it lives here because the field width is arch-specific while the
                // parser is shared by four backends.
                // The table is chosen by ELF class, not by backend: this function
                // links both, and relocation type numbers mean different things in
                // the two ABIs. Type 1 is R_X86_64_64 (an 8-byte field) and
                // R_386_32 (a 4-byte field), so consulting the x86-64 table for an
                // i386 object refuses valid links -- it reported a 4-byte section
                // as too small for its own 4-byte relocation, because it thought
                // the relocation was 8 bytes wide.
                let (rtype_name, rwidth) = if machine == ScriptMachine::X86_64 {
                    (
                        reloc_field::name(rela.rela_type),
                        reloc_field::patch_width(rela.rela_type),
                    )
                } else {
                    match i386_field(rela.rela_type) {
                        Some((n, w)) => (Some(n), w),
                        // A type this file has no arm for is rejected by the
                        // application match below with its own diagnostic, so
                        // there is no field width to check here.
                        None => (None, 0),
                    }
                };
                reloc_field::offset_in_section(
                    rela.rela_type,
                    rtype_name,
                    rela.offset,
                    rwidth,
                    sec_size,
                    sec_name,
                    obj_name,
                )?;
                let s = match resolve(oi, sym) {
                    Some(v) => v,
                    // DWARF commonly retains references to compiler metadata
                    // sections that the final script deliberately discards
                    // (`.discard.addressable` in Linux). GNU ld resolves those
                    // debug-only addresses to zero. Runtime references from an
                    // allocated section remain hard errors.
                    None if !os.is_alloc && {
                        if sym.is_local() || sym.sym_type() == STT_SECTION {
                            discard.contains(&(oi, sym.shndx as usize))
                                || dead_sections.contains(&(oi, sym.shndx as usize))
                        } else {
                            def_syms
                                .get(sym.name.as_str())
                                .is_some_and(|&(doi, shndx, _, _, _)| {
                                    discard.contains(&(doi, shndx as usize))
                                        || dead_sections.contains(&(doi, shndx as usize))
                                })
                        }
                    } =>
                    {
                        0
                    }
                    None => {
                        if os.is_alloc && !sym.is_local() {
                            if let Some(&(doi, shndx, _, _, _)) = def_syms.get(sym.name.as_str()) {
                                if dead_sections.contains(&(doi, shndx as usize))
                                    && objects[doi]
                                        .sections
                                        .get(shndx as usize)
                                        .is_some_and(|sec| sec.name == "COMMON")
                                {
                                    return Err(format!(
                                        "'{}' referenced in section '{}' of {}: defined in discarded section 'COMMON' of {}",
                                        sym.name, sec_name, obj_name, objects[doi].source_name,
                                    ));
                                }
                            }
                        }
                        let unresolved = if sym.name.is_empty() {
                            let section = obj
                                .sections
                                .get(sym.shndx as usize)
                                .map(|sec| sec.name.as_str())
                                .unwrap_or("<invalid>");
                            format!(
                                "<section {} '{}' in {}>",
                                sym.shndx, section, obj.source_name
                            )
                        } else {
                            sym.name.to_string()
                        };
                        if undefined.len() < 20 && !undefined.iter().any(|u| u == &unresolved) {
                            undefined.push(unresolved);
                        }
                        continue;
                    }
                };
                if machine == ScriptMachine::I386 {
                    let absolute = s as i64 + a;
                    let relative = absolute - p as i64;
                    match rela.rela_type {
                        R_386_NONE => {}
                        R_386_32 => {
                            if !(i32::MIN as i64..=u32::MAX as i64).contains(&absolute) {
                                return Err(reloc_range_err(
                                    "R_386_32",
                                    absolute,
                                    &sym.name,
                                    &obj.source_name,
                                ));
                            }
                            w32(&mut out, fp, absolute as u32);
                        }
                        R_386_PC32 | R_386_PLT32 => {
                            check_pcrel32(
                                relative,
                                &sym.name,
                                &obj.source_name,
                                rela.rela_type,
                                machine == ScriptMachine::X86_64,
                            )?;
                            w32(&mut out, fp, relative as u32);
                        }
                        R_386_GOTPC => {
                            let got = symbols
                                .get("_GLOBAL_OFFSET_TABLE_")
                                .copied()
                                .ok_or("R_386_GOTPC requires _GLOBAL_OFFSET_TABLE_")?;
                            let value = got as i64 + a - p as i64;
                            check_pcrel32(
                                value,
                                &sym.name,
                                &obj.source_name,
                                rela.rela_type,
                                machine == ScriptMachine::X86_64,
                            )?;
                            w32(&mut out, fp, value as u32);
                        }
                        R_386_GOTOFF => {
                            let got = symbols
                                .get("_GLOBAL_OFFSET_TABLE_")
                                .copied()
                                .ok_or("R_386_GOTOFF requires _GLOBAL_OFFSET_TABLE_")?;
                            w32(&mut out, fp, (s as i64 + a - got as i64) as u32);
                        }
                        R_386_16 => {
                            if !(0..=u16::MAX as i64).contains(&absolute) {
                                return Err(reloc_range_err(
                                    "R_386_16",
                                    absolute,
                                    &sym.name,
                                    &obj.source_name,
                                ));
                            }
                            w16(&mut out, fp, absolute as u16);
                        }
                        R_386_PC16 => {
                            // ELF i386 defines this relocation modulo 2^16.
                            // In Linux real-mode setup code a branch near the
                            // top of a 64 KiB segment can legitimately target
                            // its low half: the mathematical S+A-P is then
                            // below -32768, but its wrapped 16-bit displacement
                            // is exactly what the CPU consumes.  BFD accepts
                            // that case; a signed-i16 range check rejects it.
                            w16(&mut out, fp, relative as u16);
                        }
                        R_386_8 => {
                            if !(0..=u8::MAX as i64).contains(&absolute) {
                                return Err(reloc_range_err(
                                    "R_386_8",
                                    absolute,
                                    &sym.name,
                                    &obj.source_name,
                                ));
                            }
                            out[fp] = absolute as u8;
                        }
                        R_386_PC8 => {
                            if !(i8::MIN as i64..=i8::MAX as i64).contains(&relative) {
                                return Err(reloc_range_err(
                                    "R_386_PC8",
                                    relative,
                                    &sym.name,
                                    &obj.source_name,
                                ));
                            }
                            out[fp] = relative as u8;
                        }
                        R_386_SIZE32 => w32(&mut out, fp, (sym.size as i64 + a) as u32),
                        other => {
                            return Err(format!(
                                "script link: unsupported i386 relocation type {} for '{}' in {}",
                                other, sym.name, obj.source_name
                            ));
                        }
                    }
                    continue;
                }
                match rela.rela_type {
                    R_X86_64_64 => w64(&mut out, fp, (s as i64 + a) as u64),
                    R_X86_64_PC32 | R_X86_64_PLT32 => {
                        // A -T link resolves every call directly; there is no
                        // PLT, so PLT32 degenerates to PC32.
                        let v = s as i64 + a - p as i64;
                        check_pcrel32(
                            v,
                            &sym.name,
                            &obj.source_name,
                            rela.rela_type,
                            machine == ScriptMachine::X86_64,
                        )?;
                        w32(&mut out, fp, v as u32)
                    }
                    R_X86_64_32 => {
                        let v = s as i64 + a;
                        if !(0..=u32::MAX as i64).contains(&v) {
                            return Err(reloc_range_err(
                                "R_X86_64_32",
                                v,
                                &sym.name,
                                &obj.source_name,
                            ));
                        }
                        w32(&mut out, fp, v as u32)
                    }
                    R_X86_64_32S => {
                        let v = s as i64 + a;
                        if !(i32::MIN as i64..=i32::MAX as i64).contains(&v) {
                            return Err(reloc_range_err(
                                "R_X86_64_32S",
                                v,
                                &sym.name,
                                &obj.source_name,
                            ));
                        }
                        w32(&mut out, fp, v as u32)
                    }
                    R_X86_64_16 => w16_checked(
                        &mut out,
                        fp,
                        s as i64 + a,
                        rela.rela_type,
                        &sym.name,
                        &obj.source_name,
                    )?,
                    R_X86_64_PC16 => w16_checked(
                        &mut out,
                        fp,
                        s as i64 + a - p as i64,
                        rela.rela_type,
                        &sym.name,
                        &obj.source_name,
                    )?,
                    // No `if fp < out.len()` guard: w8_checked already refuses an
                    // offset outside the buffer, and a guard around it turns that
                    // refusal into a silent success -- the link would report an
                    // object it never patched.
                    R_X86_64_8 => w8_checked(
                        &mut out,
                        fp,
                        s as i64 + a,
                        rela.rela_type,
                        &sym.name,
                        &obj.source_name,
                    )?,
                    // No `if fp < out.len()` guard: w8_checked already refuses an
                    // offset outside the buffer, and a guard around it turns that
                    // refusal into a silent success -- the link would report an
                    // object it never patched.
                    R_X86_64_PC8 => w8_checked(
                        &mut out,
                        fp,
                        s as i64 + a - p as i64,
                        rela.rela_type,
                        &sym.name,
                        &obj.source_name,
                    )?,
                    R_X86_64_PC64 => w64(&mut out, fp, (s as i64 + a - p as i64) as u64),
                    // Symbol size, not address: used by some hand-written asm
                    // and by __builtin_object_size lowering.
                    R_X86_64_SIZE32 => w32_checked(
                        &mut out,
                        fp,
                        sym.size as i64 + a,
                        rela.rela_type,
                        &sym.name,
                        &obj.source_name,
                    )?,
                    R_X86_64_SIZE64 => w64(&mut out, fp, (sym.size as i64 + a) as u64),

                    // ── GOT-relative forms ──
                    //
                    // A linker-script link produces a fully-resolved image with
                    // no dynamic loader and no GOT of its own, so every GOT
                    // reference must be relaxed into direct addressing. This is
                    // exactly what GNU ld does for -no-pie/static links, and it
                    // is what the kernel's vDSO and early-boot objects rely on:
                    // they are compiled -fPIC but linked to fixed addresses.
                    t if is_gotpcrel_family(t) => {
                        // A -T link produces a fully-resolved image with no
                        // dynamic loader and no GOT, so every GOT reference
                        // must address its target directly.  The decision
                        // and the rewrite are the executable emitter's
                        // (`elf::gotpcrelx_relaxation` on the section's
                        // ORIGINAL bytes, `elf::rewrite_got_relax`): the
                        // prefix is verified and ModRM.reg moves to ModRM.rm
                        // with its REX/REX2 R bits.  This path used to patch
                        // the opcode and ModRM alone -- `addq
                        // foo@GOTPCREL(%rip), %r12` became `add $foo, %rsp`,
                        // and REX2/EVEX/MOVRS forms were garbled.
                        //
                        // The image does not move unless it is a PIE, so an
                        // absolute symbol is an ordinary target then (its
                        // RIP-relative form is exact); in a PIE it must stay
                        // an immediate.  A plain R_X86_64_GOTPCREL promises
                        // nothing about the instruction: only the rewrites
                        // that touch no prefix byte (`mov` -> `lea`, the
                        // branch forms) and only for a recognizable map-0
                        // opcode -- deciding it as a GOTPCRELX, as this path
                        // once did, turned `movrs` (`0f 38 8b`) into the
                        // undefined `0f 38 8d`, and put an absolute symbol of
                        // a PIE behind a sliding `lea`.
                        let absolute = if sym.is_local() {
                            sym.shndx == SHN_ABS
                        } else {
                            def_syms
                                .get(sym.name.as_str())
                                .is_some_and(|&(_, shndx, _, _, _)| shndx == SHN_ABS)
                        };
                        let target = if is_pie && absolute {
                            GotTarget::Absolute(s)
                        } else {
                            GotTarget::Image
                        };
                        let kind = gotpcrelx_relaxation(
                            t,
                            a,
                            obj.section_data[si].as_slice(),
                            rela.offset as usize,
                            is_pie,
                            target,
                        );
                        let Some(kind) = kind else {
                            let lo = (rela.offset as usize).saturating_sub(2);
                            let hi = (rela.offset as usize).min(obj.section_data[si].len());
                            return Err(format!(
                                "script link: {} against '{}' in {} at offset {:#x} uses an \
                                 instruction form this linker cannot relax (opcode bytes \
                                 {:02x?}); a -T link has no GOT, and pointing the load at \
                                 the symbol would read its bytes instead of its address",
                                reloc_field::name(t).unwrap_or("relocation"),
                                sym.name,
                                obj.source_name,
                                rela.offset,
                                &obj.section_data[si][lo..hi]
                            ));
                        };
                        let (at, v) = rewrite_got_relax(&mut out, fp, kind, t, s, p);
                        w32_checked(&mut out, at, v, t, &sym.name, &obj.source_name)?;
                    }
                    // GOTPC32: distance from the reference to the GOT origin.
                    // With no GOT, GNU ld still defines _GLOBAL_OFFSET_TABLE_;
                    // treat its address as the value so `lea _GLOBAL_OFFSET_TABLE_(%rip)`
                    // sequences stay self-consistent.
                    R_X86_64_GOTPC32 => {
                        let got_base = symbols.get("_GLOBAL_OFFSET_TABLE_").copied().unwrap_or(p);
                        w32_checked(
                            &mut out,
                            fp,
                            got_base as i64 + a - p as i64,
                            rela.rela_type,
                            &sym.name,
                            &obj.source_name,
                        )?
                    }
                    R_X86_64_GOTOFF64 => {
                        let got_base = symbols.get("_GLOBAL_OFFSET_TABLE_").copied().unwrap_or(0);
                        w64(&mut out, fp, (s as i64 + a - got_base as i64) as u64)
                    }
                    // ── Thread-local storage ──
                    //
                    // A -T link is always static with a fixed TLS block, so
                    // the Initial-Exec / Local-Exec forms resolve directly and
                    // no GOT slot or __tls_get_addr call is needed.
                    // ── General-Dynamic / Local-Dynamic TLS ──
                    //
                    // A -T link is static with a fixed TLS block, so there is
                    // no dynamic module and __tls_get_addr can never be
                    // reached. GNU ld therefore RELAXES these sequences to
                    // Local-Exec rather than resolving them. Rejecting them,
                    // which is what happened before, made any -fPIC C++ or
                    // pthread-using object unlinkable through a script.
                    R_X86_64_TLSGD => {
                        if tls_mem_size == 0 {
                            return Err(format!(
                                "script link: TLS relocation against '{}' in {} but the \
                                 script places no SHF_TLS section (add .tdata/.tbss)",
                                sym.name, obj.source_name
                            ));
                        }
                        // Canonical GD sequence, 16 bytes spanning [fp-4, fp+12):
                        //   66 48 8d 3d <disp32>   data16 lea sym@tlsgd(%rip),%rdi
                        //   66 66 48 e8 <disp32>   data16 data16 rex.W call __tls_get_addr
                        let st = fp.checked_sub(4).filter(|&st| {
                            st + 16 <= out.len()
                                && out[st] == 0x66
                                && out[st + 1] == 0x48
                                && out[st + 2] == 0x8d
                                && out[st + 3] == 0x3d
                                && out[fp + 4] == 0x66
                                && out[fp + 5] == 0x66
                                && out[fp + 6] == 0x48
                                && out[fp + 7] == 0xe8
                        });
                        let Some(st) = st else {
                            return Err(format!(
                                "script link: TLSGD relaxation failed for '{}' in {}: \
                                 unrecognised code sequence",
                                sym.name, obj.source_name
                            ));
                        };
                        // GD -> LE:
                        //   64 48 8b 04 25 00000000   mov %fs:0,%rax
                        //   48 8d 80 <tpoff32>        lea tpoff(%rax),%rax
                        let tpoff = (s as i64 - tls_addr as i64) - tls_mem_size as i64;
                        if !(i32::MIN as i64..=i32::MAX as i64).contains(&tpoff) {
                            return Err(reloc_range_err(
                                "TLSGD->LE offset",
                                tpoff,
                                &sym.name,
                                &obj.source_name,
                            ));
                        }
                        out[st..st + 9]
                            .copy_from_slice(&[0x64, 0x48, 0x8b, 0x04, 0x25, 0, 0, 0, 0]);
                        out[st + 9] = 0x48;
                        out[st + 10] = 0x8d;
                        out[st + 11] = 0x80;
                        w32(&mut out, st + 12, tpoff as u32);
                        tls_consumed.push((fp + 4, fp + 12));
                    }
                    R_X86_64_TLSLD => {
                        // LD sequence, 12 bytes spanning [fp-3, fp+9):
                        //   48 8d 3d <disp32>   lea sym@tlsld(%rip),%rdi
                        //   e8 <disp32>         call __tls_get_addr
                        // becomes a 12-byte `mov %fs:0,%rax`, after which the
                        // accompanying DTPOFF32 values are TP-relative.
                        let st = fp.checked_sub(3).filter(|&st| {
                            st + 12 <= out.len()
                                && out[st] == 0x48
                                && out[st + 1] == 0x8d
                                && out[st + 2] == 0x3d
                                && out[fp + 4] == 0xe8
                        });
                        let Some(st) = st else {
                            return Err(format!(
                                "script link: TLSLD relaxation failed in {}: \
                                 unrecognised code sequence",
                                obj.source_name
                            ));
                        };
                        out[st..st + 12].copy_from_slice(&[
                            0x66, 0x66, 0x66, 0x64, 0x48, 0x8b, 0x04, 0x25, 0, 0, 0, 0,
                        ]);
                        tls_consumed.push((fp + 4, fp + 9));
                    }
                    // TLSDESC: `lea sym@tlsdesc(%rip),%rax` -> `mov $tpoff,%rax`,
                    // and the indirect call through the descriptor becomes a nop.
                    R_X86_64_GOTPC32_TLSDESC
                    | R_X86_64_CODE_4_GOTPC32_TLSDESC
                    | R_X86_64_CODE_6_GOTPC32_TLSDESC => {
                        if fp >= 2 && out[fp - 2] == 0x8d && out[fp - 1] == 0x05 {
                            let tpoff = (s as i64 - tls_addr as i64) - tls_mem_size as i64;
                            out[fp - 2] = 0xc7;
                            out[fp - 1] = 0xc0;
                            w32_checked(
                                &mut out,
                                fp,
                                tpoff,
                                rela.rela_type,
                                &sym.name,
                                &obj.source_name,
                            )?;
                        } else {
                            return Err(format!(
                                "script link: TLSDESC relaxation failed for '{}' in {}: \
                                 unrecognised code sequence",
                                sym.name, obj.source_name
                            ));
                        }
                    }
                    R_X86_64_TLSDESC_CALL => {
                        // call *(%rax) [ff 10] -> xchg %ax,%ax [66 90]
                        if fp + 2 <= out.len() && out[fp] == 0xff && out[fp + 1] == 0x10 {
                            out[fp] = 0x66;
                            out[fp + 1] = 0x90;
                        }
                    }
                    t if is_gottpoff_family(t) => {
                        // Initial-Exec through a GOT slot.  A -T link has no
                        // GOT, so the instruction must be one the IE -> LE
                        // rewrite covers (the executable emitter's exact
                        // test and rewrite, on the section's ORIGINAL bytes:
                        // REX.W / REX2 / EVEX, destination moved to
                        // ModRM.rm with its REX/REX2/EVEX R bits -- the old
                        // opcode-only patch here turned `%r12` into `%rsp`
                        // and garbled REX2/EVEX forms).  The -4 of the
                        // RIP-relative addend is not part of the immediate.
                        let kind = gottpoff_ie_to_le(
                            t,
                            obj.section_data[si].as_slice(),
                            rela.offset as usize,
                        )
                        .ok_or_else(|| {
                            format!(
                                "script link: {} against '{}' in {} at offset {:#x} is not a \
                                 movq/addq sym@gottpoff(%rip), %reg form this linker can \
                                 convert to Local-Exec, and a -T link has no GOT",
                                reloc_field::name(t).unwrap_or("relocation"),
                                sym.name,
                                obj.source_name,
                                rela.offset
                            )
                        })?;
                        rewrite_ie_to_le(&mut out, fp, kind);
                        let tpoff = (s as i64 - tls_addr as i64) - tls_mem_size as i64;
                        w32_checked(
                            &mut out,
                            fp,
                            tpoff + a + 4,
                            rela.rela_type,
                            &sym.name,
                            &obj.source_name,
                        )?;
                    }
                    R_X86_64_TPOFF32 => {
                        if tls_mem_size == 0 {
                            return Err(format!(
                                "script link: TLS relocation against '{}' in {} but the \
                                 script places no SHF_TLS section (add .tdata/.tbss)",
                                sym.name, obj.source_name
                            ));
                        }
                        // %fs:0 is the end of the block: offsets are negative.
                        let tpoff = (s as i64 - tls_addr as i64) - tls_mem_size as i64;
                        let v = tpoff + a;
                        if !(i32::MIN as i64..=i32::MAX as i64).contains(&v) {
                            return Err(reloc_range_err(
                                "R_X86_64_TPOFF32",
                                v,
                                &sym.name,
                                &obj.source_name,
                            ));
                        }
                        w32(&mut out, fp, v as u32);
                    }
                    R_X86_64_TPOFF64 => {
                        let tpoff = (s as i64 - tls_addr as i64) - tls_mem_size as i64;
                        w64(&mut out, fp, (tpoff + a) as u64);
                    }
                    // DTPOFF accompanies a Local-Dynamic sequence. Because that
                    // sequence has just been relaxed to Local-Exec -- %rax now
                    // holds the thread pointer rather than the module base --
                    // the offset must be TP-relative, i.e. the same formula as
                    // TPOFF32. Using the block-relative value instead yields
                    // `cmpl $0xb,0x4(%rax)` where GNU ld emits
                    // `cmpl $0xb,-0x4(%rax)`: every Local-Dynamic access reads
                    // the wrong side of the thread pointer.
                    R_X86_64_DTPOFF32 => {
                        let tpoff = (s as i64 - tls_addr as i64) - tls_mem_size as i64;
                        w32_checked(
                            &mut out,
                            fp,
                            tpoff + a,
                            rela.rela_type,
                            &sym.name,
                            &obj.source_name,
                        )?
                    }
                    R_X86_64_DTPOFF64 => {
                        let tpoff = (s as i64 - tls_addr as i64) - tls_mem_size as i64;
                        w64(&mut out, fp, (tpoff + a) as u64)
                    }
                    R_X86_64_NONE => {}
                    other => {
                        return Err(format!(
                            "script link: unsupported relocation type {} for '{}' in {}",
                            other, sym.name, obj.source_name
                        ));
                    }
                }
            }
        }
    }
    if !undefined.is_empty() {
        undefined.sort();
        return Err(format!("undefined symbols: {}", undefined.join(", ")));
    }

    // ── ELF + program headers ──
    let entry = script
        .entry
        .as_ref()
        .and_then(|e| {
            symbols.get(e).copied().or_else(|| {
                def_syms.get(e).and_then(|&(oi, shndx, value, _, _)| {
                    if shndx == SHN_ABS {
                        Some(value)
                    } else {
                        placed_map.get(&(oi, shndx as usize)).map(|b| b + value)
                    }
                })
            })
        })
        // A shared object without an explicit ENTRY has no process entry
        // point.  Choosing its first allocated section would incorrectly make
        // the ELF hash table look executable (and differs from GNU ld).
        .unwrap_or_else(|| {
            if is_pie {
                0
            } else {
                out_secs
                    .iter()
                    .find(|o| o.is_alloc)
                    .map(|o| o.vaddr)
                    .unwrap_or(0)
            }
        });

    out[0..4].copy_from_slice(&ELF_MAGIC);
    out[5] = ELFDATA2LSB;
    out[6] = 1;
    w16(&mut out, 16, if is_pie { ET_DYN } else { ET_EXEC });
    w32(&mut out, 20, 1);
    match machine {
        ScriptMachine::X86_64 => {
            out[4] = ELFCLASS64;
            w16(&mut out, 18, EM_X86_64);
            w64(&mut out, 24, entry);
            w64(&mut out, 32, machine.ehdr_size());
            w32(&mut out, 48, 0);
            w16(&mut out, 52, machine.ehdr_size() as u16);
            w16(&mut out, 54, machine.phdr_size() as u16);
            w16(&mut out, 56, n_phdrs as u16);
            w16(&mut out, 58, machine.shdr_size() as u16);
        }
        ScriptMachine::I386 => {
            if entry > u32::MAX as u64 {
                return Err(format!(
                    "ELF32 entry point {entry:#x} does not fit in 32 bits"
                ));
            }
            out[4] = crate::backend::elf::ELFCLASS32;
            w16(&mut out, 18, crate::backend::elf::EM_386);
            w32(&mut out, 24, entry as u32);
            w32(&mut out, 28, machine.ehdr_size() as u32);
            w32(&mut out, 36, 0);
            w16(&mut out, 40, machine.ehdr_size() as u16);
            w16(&mut out, 42, machine.phdr_size() as u16);
            w16(&mut out, 44, n_phdrs as u16);
            w16(&mut out, 46, machine.shdr_size() as u16);
        }
    }

    // Program headers: for each declared phdr, span the sections assigned to it.
    let mut ph_off = machine.ehdr_size() as usize;
    for (di, decl) in declared_phdrs.iter().enumerate() {
        if let Some(load) = declared_loads[di] {
            write_script_load(machine, &mut out, ph_off, load)?;
            ph_off += machine.phdr_size() as usize;
            continue;
        }
        let mut min_v = u64::MAX;
        let mut min_f = u64::MAX;
        let mut max_f = 0u64;
        let mut max_mem = 0u64;
        let mut min_lma = u64::MAX;
        let mut segment_align = 1u64;
        let mut inferred_flags = 4u32;
        for (i, os) in out_secs.iter().enumerate() {
            if !os.is_alloc || os.size == 0 {
                continue;
            }
            if !sec_phdrs[i].contains(&decl.name) {
                continue;
            }
            inferred_flags |= section_segment_permissions(os.flags);
            segment_align = segment_align.max(os.align);
            min_v = min_v.min(os.vaddr);
            max_mem = max_mem.max(os.vaddr + os.size);
            min_lma = min_lma.min(os.lma);
            if !os.nobits {
                min_f = min_f.min(os.file_offset);
                max_f = max_f.max(os.file_offset + os.size);
            }
        }
        if min_v == u64::MAX {
            // Empty phdr
            write_script_phdr(
                machine,
                &mut out,
                ph_off,
                decl.ptype,
                decl.flags.unwrap_or(0) as u32,
                0,
                0,
                0,
                0,
                0,
                8,
            )?;
            ph_off += machine.phdr_size() as usize;
            continue;
        }
        if min_f == u64::MAX {
            min_f = 0;
            max_f = 0;
        }
        // FILEHDR/PHDRS make the ELF/program headers part of this segment.
        // Linux's vDSO verifier requires its sole PT_LOAD to begin exactly at
        // file offset and virtual address zero.
        if decl.has_filehdr {
            // Preserve the VMA-to-file-offset delta while extending the
            // segment back over every byte preceding its first section.
            min_v = min_v.saturating_sub(min_f);
            min_lma = min_lma.saturating_sub(min_f);
            min_f = 0;
        } else if decl.has_phdrs {
            let prefix = min_f.saturating_sub(machine.ehdr_size());
            min_v = min_v.saturating_sub(prefix);
            min_lma = min_lma.saturating_sub(prefix);
            min_f = machine.ehdr_size();
        }
        let filesz = max_f.saturating_sub(min_f);
        let memsz = max_mem - min_v;
        let flags = decl.flags.map_or(inferred_flags, |flags| flags as u32);
        // p_paddr = LMA
        write_script_phdr(
            machine,
            &mut out,
            ph_off,
            decl.ptype,
            flags,
            min_f,
            min_v,
            min_lma,
            filesz,
            memsz,
            segment_align,
        )?;
        ph_off += machine.phdr_size() as usize;
    }
    if let Some(load) = implicit_load {
        write_script_load(machine, &mut out, ph_off, load)?;
        ph_off += machine.phdr_size() as usize;
    }
    if needs_tls_phdr {
        // p_filesz covers .tdata only (.tbss is NOBITS); p_memsz covers both.
        let tls: Vec<&OutSec> = out_secs
            .iter()
            .filter(|o| (o.flags & SHF_TLS_) != 0 && o.is_alloc)
            .collect();
        let vlo = tls.iter().map(|o| o.vaddr).min().unwrap_or(0);
        let vhi = tls.iter().map(|o| o.vaddr + o.size).max().unwrap_or(0);
        let flo = tls
            .iter()
            .filter(|o| !o.nobits)
            .map(|o| o.file_offset)
            .min()
            .unwrap_or(0);
        let fhi = tls
            .iter()
            .filter(|o| !o.nobits)
            .map(|o| o.file_offset + o.size)
            .max()
            .unwrap_or(flo);
        let talign = tls.iter().map(|o| o.align).max().unwrap_or(1).max(1);
        write_script_phdr(
            machine,
            &mut out,
            ph_off,
            PT_TLS_,
            4, /* PF_R */
            flo,
            vlo,
            vlo,
            fhi - flo,
            vhi - vlo,
            talign,
        )?;
        // Without this the first PT_NOTE below overwrote the PT_TLS header
        // (and a NULL header was left at the end of the table).
        ph_off += machine.phdr_size() as usize;
    }
    // One PT_NOTE segment per allocated note output section (each spanning
    // exactly its own section, aligned to at least 4 as in GNU ld), plus
    // the PT_GNU_PROPERTY alias over the output section holding the merged
    // `.note.gnu.property` data (alignment 8).  Auto-segment path only:
    // a declared PHDRS block means GNU ld emits exactly the declared
    // headers (measured on binutils 2.44), so no note or property headers
    // are synthesised.  The count matches `note_phdr_actual` above by
    // construction.
    if script.phdrs.is_empty() {
        for os in out_secs.iter() {
            if os.is_alloc && os.size > 0 && os.name.starts_with(".note") {
                write_script_phdr(
                    machine,
                    &mut out,
                    ph_off,
                    PT_NOTE_,
                    4, /* PF_R */
                    os.file_offset,
                    os.vaddr,
                    os.lma,
                    os.size,
                    os.size,
                    os.align.max(4),
                )?;
                ph_off += machine.phdr_size() as usize;
            }
        }
        if has_note_property_out {
            for os in out_secs.iter() {
                if os.is_alloc
                    && os.size > 0
                    && os.placed.iter().any(|pl| {
                        pl.size > 0
                            && objects[pl.obj_idx]
                                .sections
                                .get(pl.sec_idx)
                                .is_some_and(|s| s.name == ".note.gnu.property")
                    })
                {
                    write_script_phdr(
                        machine,
                        &mut out,
                        ph_off,
                        PT_GNU_PROPERTY_,
                        4, /* PF_R */
                        os.file_offset,
                        os.vaddr,
                        os.lma,
                        os.size,
                        os.size,
                        8,
                    )?;
                    break;
                }
            }
        }
    }

    // ── Section headers (+ optional symtab) ──
    let mut shstrtab: Vec<u8> = vec![0];
    let shname = |t: &mut Vec<u8>, n: &str| -> u32 {
        let off = t.len() as u32;
        t.extend_from_slice(n.as_bytes());
        t.push(0);
        off
    };

    // symtab: linker-script symbols + object globals + locals (for kallsyms/System.map)
    let mut symtab: Vec<[u8; 24]> = vec![[0u8; 24]];
    let mut strtab: Vec<u8> = vec![0];
    let n_local_syms;

    // Map vaddr -> output section header index for st_shndx.
    // Header order: NULL + emitted sections (alloc first as laid out) + symtab/strtab/shstrtab
    let mut hdr_secs: Vec<usize> = Vec::new(); // indices into out_secs
    for (i, os) in out_secs.iter().enumerate() {
        // GNU ld drops zero-size output sections from the final image;
        // keeping them (e.g. the kernel's ASSERT-guard .got/.plt/.rela.dyn)
        // confuses objcopy and inflates the header table.
        if os.size > 0 {
            hdr_secs.push(i);
        }
    }
    let find_shndx = |vaddr: u64| -> u16 {
        // Two passes: prefer strict containment, then inclusive end.
        // End-of-section symbols like `_end` (== .brk end) must be attributed
        // to the PRECEDING section, not a follow-on section that happens to
        // start at the same address (the kernel strips .modinfo from the
        // final image; a symbol attributed to it would be stripped too).
        for (h, &i) in hdr_secs.iter().enumerate() {
            let os = &out_secs[i];
            if os.is_alloc && vaddr >= os.vaddr && vaddr < os.vaddr + os.size.max(1) {
                return (h + 1) as u16;
            }
        }
        for (h, &i) in hdr_secs.iter().enumerate() {
            let os = &out_secs[i];
            if os.is_alloc && vaddr >= os.vaddr && vaddr <= os.vaddr + os.size {
                return (h + 1) as u16;
            }
        }
        SHN_ABS
    };

    let mut header_indices = vec![0u16; out_secs.len()];
    for (h, &i) in hdr_secs.iter().enumerate() {
        header_indices[i] = (h + 1) as u16;
    }
    let input_shndx = |oi: usize, si: u16, value: u64| -> u16 {
        placed_owner
            .get(&(oi, si as usize))
            .map(|&i| header_indices[i])
            .filter(|&n| n != SHN_UNDEF)
            .unwrap_or_else(|| find_shndx(value))
    };

    // Finish linker-created ET_DYN metadata now that every exported symbol and
    // synthetic section has a final address.
    if let Some(plan) = script_dynamic.as_ref() {
        let synthetic_file_offset = |section_index: usize| -> Option<usize> {
            let &vaddr = placed_map.get(&(plan.object_index, section_index))?;
            let &owner = placed_owner.get(&(plan.object_index, section_index))?;
            let os = &out_secs[owner];
            Some((os.file_offset + vaddr - os.vaddr) as usize)
        };

        // .dynsym: null entry followed by the GNU-hash bucket order.
        if let Some(base) = synthetic_file_offset(3) {
            for (i, name) in plan.exports.iter().enumerate() {
                let (value, size, info, shndx) =
                    if let Some(&(oi, shndx, value, size, info)) = def_syms.get(name) {
                        let value = if shndx == SHN_ABS {
                            value
                        } else {
                            placed_map.get(&(oi, shndx as usize)).copied().unwrap_or(0) + value
                        };
                        (value, size, info, input_shndx(oi, shndx, value))
                    } else if plan.version_symbols.contains(name) {
                        (0, 0, (STB_GLOBAL << 4) | STT_OBJECT, SHN_ABS)
                    } else {
                        continue;
                    };
                let off = base + (i + 1) * machine.sym_size();
                match machine {
                    ScriptMachine::X86_64 => {
                        w32(&mut out, off, plan.name_offsets[i]);
                        out[off + 4] = info;
                        out[off + 5] = 0;
                        w16(&mut out, off + 6, shndx);
                        w64(&mut out, off + 8, value);
                        w64(&mut out, off + 16, size);
                    }
                    ScriptMachine::I386 => {
                        if value > u32::MAX as u64 || size > u32::MAX as u64 {
                            return Err(format!("ELF32 dynamic symbol '{}' overflows", name));
                        }
                        w32(&mut out, off, plan.name_offsets[i]);
                        w32(&mut out, off + 4, value as u32);
                        w32(&mut out, off + 8, size as u32);
                        out[off + 12] = info;
                        out[off + 13] = 0;
                        w16(&mut out, off + 14, shndx);
                    }
                }
            }
        }

        let section_addr =
            |name: &str| -> u64 { sections_meta.get(name).map(|meta| meta.0).unwrap_or(0) };
        if let Some(mut off) = synthetic_file_offset(7) {
            let mut emit = |tag: i64, value: u64| -> Result<(), String> {
                match machine {
                    ScriptMachine::X86_64 => {
                        w64(&mut out, off, tag as u64);
                        w64(&mut out, off + 8, value);
                        off += 16;
                    }
                    ScriptMachine::I386 => {
                        if value > u32::MAX as u64 {
                            return Err(format!("ELF32 dynamic value for tag {} overflows", tag));
                        }
                        w32(&mut out, off, tag as u32);
                        w32(&mut out, off + 4, value as u32);
                        off += 8;
                    }
                }
                Ok(())
            };
            if let Some(soname_offset) = plan.soname_offset {
                emit(DT_SONAME, soname_offset as u64)?;
            }
            if dt_symbolic {
                emit(16, 0)?; // DT_SYMBOLIC
                emit(DT_FLAGS, 0x2)?; // DF_SYMBOLIC
            }
            emit(DT_HASH, section_addr(".hash"))?;
            emit(DT_GNU_HASH, section_addr(".gnu.hash"))?;
            emit(DT_STRTAB, section_addr(".dynstr"))?;
            emit(DT_SYMTAB, section_addr(".dynsym"))?;
            emit(
                DT_STRSZ,
                out_secs
                    .iter()
                    .find(|s| s.name == ".dynstr")
                    .map(|s| s.size)
                    .unwrap_or(0),
            )?;
            emit(DT_SYMENT, machine.sym_size() as u64)?;
            emit(DT_VERSYM, section_addr(".gnu.version"))?;
            emit(DT_VERDEF, section_addr(".gnu.version_d"))?;
            emit(DT_VERDEFNUM, plan.verdef_count)?;
            emit(DT_NULL, 0)?;
        }
    }

    // --emit-relocs bookkeeping: input symbol -> output .symtab index.
    let mut local_sym_index: FxHashMap<(usize, usize), u32> = FxHashMap::default();
    let mut global_sym_index: FxHashMap<String, u32> = FxHashMap::default();
    // out_secs index -> index of that section's STT_SECTION symbol in .symtab
    let mut out_sec_sym_index: FxHashMap<usize, u32> = FxHashMap::default();

    // STV_* visibility lives in st_other in both ELF classes.
    fn add_sym_vis(
        machine: ScriptMachine,
        name: &str,
        value: u64,
        size: u64,
        info: u8,
        other: u8,
        shndx: u16,
        symtab: &mut Vec<[u8; 24]>,
        strtab: &mut Vec<u8>,
    ) -> Result<(), String> {
        let noff = push_strtab_name(strtab, name.as_bytes());
        symtab.push(script_sym_entry(
            machine, noff, info, other, shndx, value, size,
        )?);
        Ok(())
    }

    // `-s` drops .symtab/.strtab, except that --emit-relocs records index
    // symbols (GNU ld keeps the referenced ones under `-s --emit-relocs`;
    // the full table is a valid superset, an empty one would leave every
    // retained relocation pointing past the end of .symtab).
    let keep_symtab = emit_symtab || emit_relocs;
    if keep_symtab {
        let add_sym = |name: &str,
                       value: u64,
                       size: u64,
                       info: u8,
                       shndx: u16,
                       symtab: &mut Vec<[u8; 24]>,
                       strtab: &mut Vec<u8>| {
            add_sym_vis(machine, name, value, size, info, 0, shndx, symtab, strtab)
        };

        // --emit-relocs: one STT_SECTION symbol per output section, first in
        // the local range. GNU ld emits relocations against section symbols
        // (`.text + 0x9`) rather than folding the address into the addend,
        // and the kernel's relocs pass and objtool both expect that form.
        // Without these the records still describe the right bytes, but they
        // lose the "which section" information a consumer needs.
        if emit_relocs {
            for (h, &i) in hdr_secs.iter().enumerate() {
                out_sec_sym_index.insert(i, symtab.len() as u32);
                add_sym(
                    "",
                    out_secs[i].vaddr,
                    0,
                    // STB_LOCAL = 0, so the binding nibble is zero.
                    STT_SECTION,
                    (h + 1) as u16,
                    &mut symtab,
                    &mut strtab,
                )?;
            }
        }

        // Locals first (ELF requirement).
        for (oi, obj) in objects.iter().enumerate() {
            for (sidx, sym) in obj.symbols.iter().enumerate() {
                if !sym.is_local() || sym.name.is_empty() {
                    continue;
                }
                if sym.sym_type() == STT_SECTION {
                    continue;
                }
                if sym.shndx == SHN_ABS {
                    local_sym_index.insert((oi, sidx), symtab.len() as u32);
                    add_sym_vis(
                        machine,
                        &sym.name,
                        sym.value,
                        sym.size,
                        sym.info,
                        sym.other,
                        SHN_ABS,
                        &mut symtab,
                        &mut strtab,
                    )?;
                    continue;
                }
                if sym.shndx == SHN_UNDEF || sym.shndx == SHN_COMMON {
                    continue;
                }
                let Some(&base) = placed_map.get(&(oi, sym.shndx as usize)) else {
                    continue;
                };
                let v = base + sym.value;
                // --emit-relocs: remember where this input symbol landed in the
                // output .symtab so retained relocations can point at it.
                local_sym_index.insert((oi, sidx), symtab.len() as u32);
                add_sym(
                    &sym.name,
                    v,
                    sym.size,
                    sym.info,
                    input_shndx(oi, sym.shndx, v),
                    &mut symtab,
                    &mut strtab,
                )?;
            }
        }
        n_local_syms = symtab.len();
        // Object globals
        let mut names: Vec<&String> = def_syms.keys().collect();
        names.sort();
        for name in names {
            let &(oi, shndx, value, size, info) = def_syms.get(name).unwrap();
            let v = if shndx == SHN_ABS {
                value
            } else {
                match placed_map.get(&(oi, shndx as usize)) {
                    Some(&b) => b + value,
                    None => continue,
                }
            };
            let sx = if shndx == SHN_ABS {
                SHN_ABS
            } else {
                input_shndx(oi, shndx, v)
            };
            global_sym_index.insert(name.clone(), symtab.len() as u32);
            add_sym(name, v, size, info, sx, &mut symtab, &mut strtab)?;
        }
        // Script-defined symbols
        let mut snames: Vec<&String> = symbols.keys().collect();
        snames.sort();
        // hdr index by section name for home attribution
        let hdr_by_name: FxHashMap<&str, u16> = hdr_secs
            .iter()
            .enumerate()
            .map(|(h, &i)| (out_secs[i].name.as_str(), (h + 1) as u16))
            .collect();
        for name in snames {
            if def_syms.contains_key(name) {
                continue;
            }
            let v = symbols[name];
            let sx = if absolute_script_syms.contains(name.as_str()) {
                SHN_ABS
            } else {
                sym_home
                    .get(name)
                    .and_then(|h| hdr_by_name.get(h.as_str()).copied())
                    .unwrap_or_else(|| find_shndx(v))
            };
            // STV_HIDDEN = 2. A hidden symbol keeps GLOBAL binding in .symtab
            // (so debuggers still see it) but is excluded from .dynsym.
            let vis = if hidden_syms.contains(name.as_str()) {
                2u8
            } else {
                0u8
            };
            // --emit-relocs: script-defined symbols are first-class
            // relocation targets. The Linux kernel's realmode link
            // (arch/x86/realmode/rm) defines every `pa_*` symbol in the
            // linker script via pasyms.h and emits R_386_32 relocations
            // against them; without this index entry each retained
            // relocation fell back to STN_UNDEF with the value folded into
            // the addend, the kernel's arch/x86/tools/relocs pass dropped
            // the unnamed records (its do_reloc_real only whitelists named
            // `^pa_` / S_LIN symbols), the trampoline header's absolute
            // fields (text_start, ro_end, ...) stayed at their link-time
            // values, and set_real_mode_permissions computed
            // `PAGE_ALIGN(ro_end) - __pa(base)` with a size_t underflow —
            // numpages wrapped to a giant unsigned value and the CPA pass
            // read-only-ified the ENTIRE direct map until it faulted
            // writing its own split page-table pages (6.18.50 boot death
            // in init_real_mode).
            global_sym_index.insert(name.clone(), symtab.len() as u32);
            add_sym_vis(
                machine,
                name,
                v,
                0,
                (STB_GLOBAL << 4) | STT_NOTYPE,
                vis,
                sx,
                &mut symtab,
                &mut strtab,
            )?;
        }
    } else {
        n_local_syms = 1;
    }

    // ── --emit-relocs: retain relocations as .rela.<section> ───────────────
    //
    // The Linux kernel's arch/x86/tools/relocs pass reads these from a fully
    // linked vmlinux to build the table that lets the boot code relocate the
    // image at runtime (CONFIG_RELOCATABLE / CONFIG_RANDOMIZE_BASE, i.e.
    // KASLR). Without them the kernel links "successfully" and then fails to
    // boot, which is why accepting-and-ignoring the flag was worse than
    // rejecting it.
    //
    // Semantics (matching GNU ld):
    //   * relocations are still APPLIED to the section contents above; this
    //     only preserves a record of them;
    //   * r_offset is rebased from section-relative to the final VIRTUAL
    //     ADDRESS (bfd emits absolute addresses here for a linked image);
    //   * r_info's symbol index is remapped from the input object's symtab to
    //     the merged output .symtab;
    //   * the addend is carried through unchanged;
    //   * one .rela.NAME section per output section that has any, with
    //     sh_info = target section header index and sh_link = .symtab index.
    //
    // Relocations against symbols that did not make it into the output symtab
    // are emitted with symbol index 0 (STN_UNDEF) and the resolved value
    // folded into the addend, so the record stays self-consistent rather than
    // dangling — the same trick bfd uses for section-relative references.
    struct RetainedRelocs {
        /// index into out_secs of the section these apply to
        target: usize,
        /// raw Elf64_Rela entries, already in output form
        entries: Vec<[u8; 24]>,
    }
    let mut retained: Vec<RetainedRelocs> = Vec::new();
    if emit_relocs {
        // Group by target output section, preserving output-section order so
        // the .rela.* headers appear in a deterministic sequence.
        let mut by_target: FxHashMap<usize, Vec<[u8; 24]>> = FxHashMap::default();
        for (oi, obj) in objects.iter().enumerate() {
            for (si, relas) in obj.relocations.iter().enumerate() {
                if relas.is_empty() {
                    continue;
                }
                let Some(&sec_vaddr) = placed_map.get(&(oi, si)) else {
                    continue;
                };
                let Some(&owner) = placed_owner.get(&(oi, si)) else {
                    continue;
                };
                if !out_secs[owner].is_alloc {
                    continue;
                }
                for rela in relas {
                    if rela.rela_type == R_X86_64_NONE {
                        continue;
                    }
                    let sidx = rela.sym_idx as usize;
                    let Some(sym) = obj.symbols.get(sidx) else {
                        continue;
                    };

                    // Map the input symbol to its output .symtab index.
                    let (out_sym, extra_addend) = if sym.is_local() {
                        match local_sym_index.get(&(oi, sidx)) {
                            Some(&ix) => (ix, 0i64),
                            None => {
                                // A reference through a section symbol (the
                                // common case for .eh_frame and switch tables).
                                // Point at the OUTPUT section's symbol and
                                // rebase the addend by how far this input
                                // section sits inside it — exactly what GNU ld
                                // emits, e.g. `.text + 0x9`.
                                let secsym = out_sec_sym_index.get(&owner).copied();
                                match secsym {
                                    Some(ix) => {
                                        let delta =
                                            sec_vaddr.wrapping_sub(out_secs[owner].vaddr) as i64;
                                        (ix, delta)
                                    }
                                    // No section symbol available (symtab
                                    // suppressed): keep the record
                                    // self-consistent by folding the resolved
                                    // address into the addend.
                                    None => (0u32, resolve(oi, sym).unwrap_or(0) as i64),
                                }
                            }
                        }
                    } else {
                        match global_sym_index.get(sym.name.as_str()) {
                            Some(&ix) => (ix, 0i64),
                            None => (0u32, resolve(oi, sym).unwrap_or(0) as i64),
                        }
                    };

                    let r_offset = sec_vaddr + rela.offset;
                    let mut e = [0u8; 24];
                    match machine {
                        ScriptMachine::X86_64 => {
                            let r_info = ((out_sym as u64) << 32) | (rela.rela_type as u64);
                            let r_addend = rela.addend + extra_addend;
                            e[0..8].copy_from_slice(&r_offset.to_le_bytes());
                            e[8..16].copy_from_slice(&r_info.to_le_bytes());
                            e[16..24].copy_from_slice(&r_addend.to_le_bytes());
                        }
                        ScriptMachine::I386 => {
                            if r_offset > u32::MAX as u64
                                || out_sym > 0x00ff_ffff
                                || rela.rela_type > 0xff
                            {
                                return Err("ELF32 retained relocation fields overflow".into());
                            }
                            let r_info = (out_sym << 8) | rela.rela_type;
                            e[0..4].copy_from_slice(&(r_offset as u32).to_le_bytes());
                            e[4..8].copy_from_slice(&r_info.to_le_bytes());
                            let _ = extra_addend; // Elf32_Rel carries its addend in section data.
                        }
                    }
                    by_target.entry(owner).or_default().push(e);
                }
            }
        }
        // Deterministic order: follow the output-section header order, and
        // sort each group by r_offset (bfd emits ascending offsets, and the
        // kernel's relocs tool is easier to diff against when we match).
        for (h, &i) in hdr_secs.iter().enumerate() {
            let _ = h;
            if let Some(mut entries) = by_target.remove(&i) {
                entries.sort_by_key(|e| match machine {
                    ScriptMachine::X86_64 => u64::from_le_bytes(e[0..8].try_into().unwrap()),
                    ScriptMachine::I386 => u32::from_le_bytes(e[0..4].try_into().unwrap()) as u64,
                });
                retained.push(RetainedRelocs { target: i, entries });
            }
        }
    }

    // Append symtab/strtab/shstrtab data at the class-specific natural width.
    let table_align = if machine == ScriptMachine::X86_64 {
        8
    } else {
        4
    };
    while out.len() % table_align != 0 {
        out.push(0);
    }
    let symtab_off = out.len() as u64;
    if keep_symtab {
        for e in &symtab {
            out.extend_from_slice(&e[..machine.sym_size()]);
        }
    }
    let strtab_off = out.len() as u64;
    if keep_symtab {
        out.extend_from_slice(&strtab);
    }

    let mut rela_offsets: Vec<u64> = Vec::with_capacity(retained.len());
    for rr in &retained {
        while out.len() % table_align != 0 {
            out.push(0);
        }
        rela_offsets.push(out.len() as u64);
        for e in &rr.entries {
            out.extend_from_slice(&e[..machine.rel_size()]);
        }
    }

    // section header name offsets
    let mut name_offs: Vec<u32> = Vec::new();
    for &i in &hdr_secs {
        let n = out_secs[i].name.clone();
        name_offs.push(shname(&mut shstrtab, &n));
    }
    // ELF64 retains RELA; i386 retains the architecture's native REL form.
    let rela_names: Vec<u32> = retained
        .iter()
        .map(|rr| {
            let prefix = if machine == ScriptMachine::X86_64 {
                ".rela"
            } else {
                ".rel"
            };
            let n = format!("{}{}", prefix, out_secs[rr.target].name);
            shname(&mut shstrtab, &n)
        })
        .collect();
    let (symtab_name, strtab_name) = if keep_symtab {
        (
            shname(&mut shstrtab, ".symtab"),
            shname(&mut shstrtab, ".strtab"),
        )
    } else {
        (0, 0)
    };
    let shstrtab_name = shname(&mut shstrtab, ".shstrtab");

    while out.len() % table_align != 0 {
        out.push(0);
    }
    let shstrtab_off = out.len() as u64;
    out.extend_from_slice(&shstrtab);

    while out.len() % table_align != 0 {
        out.push(0);
    }
    let shoff = out.len() as u64;

    // NULL
    write_script_shdr(machine, &mut out, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0)?;
    let dynamic_header_index: FxHashMap<&str, u32> = hdr_secs
        .iter()
        .enumerate()
        .map(|(h, &i)| (out_secs[i].name.as_str(), (h + 1) as u32))
        .collect();
    for (h, &i) in hdr_secs.iter().enumerate() {
        let os = &out_secs[i];
        let link = match os.name.as_str() {
            ".hash" | ".gnu.hash" | ".gnu.version" => {
                dynamic_header_index.get(".dynsym").copied().unwrap_or(0)
            }
            ".dynsym" | ".dynamic" | ".gnu.version_d" => {
                dynamic_header_index.get(".dynstr").copied().unwrap_or(0)
            }
            _ => 0,
        };
        let info = if os.name == ".gnu.version_d" {
            script_dynamic
                .as_ref()
                .map(|p| p.verdef_count as u32)
                .unwrap_or(0)
        } else if os.name == ".dynsym" {
            1
        } else {
            0
        };
        let entsize = match os.name.as_str() {
            ".hash" => 4,
            ".dynsym" => machine.sym_size() as u64,
            ".gnu.version" => 2,
            ".dynamic" => {
                if machine == ScriptMachine::X86_64 {
                    16
                } else {
                    8
                }
            }
            _ => 0,
        };
        write_script_shdr(
            machine,
            &mut out,
            name_offs[h],
            os.sh_type,
            os.flags,
            os.vaddr,
            os.file_offset,
            os.size,
            link,
            info,
            os.align.max(1),
            entsize,
        )?;
    }
    let n_hdrs = 1 + hdr_secs.len();
    // Header index layout from here on:
    //   [0]              NULL
    //   [1 .. n_hdrs)    output sections (hdr_secs order)
    //   [n_hdrs ..]      .rela.* (one per retained group), if --emit-relocs
    //   then             .symtab, .strtab (unless stripped), .shstrtab
    let symtab_idx = n_hdrs + retained.len();
    let strtab_idx = symtab_idx + 1;

    // Map an out_secs index to its section-header index.
    let hdr_index_of = |target: usize| -> u32 {
        hdr_secs
            .iter()
            .position(|&i| i == target)
            .map(|p| p as u32 + 1)
            .unwrap_or(0)
    };
    for (k, rr) in retained.iter().enumerate() {
        // sh_link = .symtab, sh_info = section these relocations apply to.
        let rel_type = if machine == ScriptMachine::X86_64 {
            SHT_RELA_
        } else {
            SHT_REL_
        };
        write_script_shdr(
            machine,
            &mut out,
            rela_names[k],
            rel_type,
            0,
            0,
            rela_offsets[k],
            (rr.entries.len() * machine.rel_size()) as u64,
            symtab_idx as u32,
            hdr_index_of(rr.target),
            table_align as u64,
            machine.rel_size() as u64,
        )?;
    }

    if keep_symtab {
        write_script_shdr(
            machine,
            &mut out,
            symtab_name,
            SHT_SYMTAB_,
            0,
            0,
            symtab_off,
            (symtab.len() * machine.sym_size()) as u64,
            strtab_idx as u32,
            n_local_syms as u32,
            table_align as u64,
            machine.sym_size() as u64,
        )?;
        write_script_shdr(
            machine,
            &mut out,
            strtab_name,
            SHT_STRTAB_,
            0,
            0,
            strtab_off,
            strtab.len() as u64,
            0,
            0,
            1,
            0,
        )?;
    }
    write_script_shdr(
        machine,
        &mut out,
        shstrtab_name,
        SHT_STRTAB_,
        0,
        0,
        shstrtab_off,
        shstrtab.len() as u64,
        0,
        0,
        1,
        0,
    )?;

    let sh_count = (n_hdrs + retained.len() + if keep_symtab { 3 } else { 1 }) as u16;
    match machine {
        ScriptMachine::X86_64 => {
            w64(&mut out, 40, shoff);
            w16(&mut out, 60, sh_count);
            w16(&mut out, 62, sh_count - 1);
        }
        ScriptMachine::I386 => {
            if shoff > u32::MAX as u64 {
                return Err("ELF32 section-header offset does not fit in 32 bits".into());
            }
            w32(&mut out, 32, shoff as u32);
            w16(&mut out, 48, sh_count);
            w16(&mut out, 50, sh_count - 1);
        }
    }

    // --build-id: the synthetic "<build-id>" object carries a
    // .note.gnu.build-id section that the script's *(.note.*) pattern
    // placed like any input. Fill the header now and hash/stamp the COMPLETE
    // image with a zeroed descriptor, then patch the digest in.
    {
        let bid = objects
            .iter()
            .enumerate()
            .filter(|(_, o)| o.source_name == "<build-id>")
            .flat_map(|(oi, o)| {
                o.sections
                    .iter()
                    .enumerate()
                    .filter(|(_, sec)| sec.name == ".note.gnu.build-id")
                    .map(move |(si, _)| (oi, si))
            })
            .next();
        if let Some((oi, si)) = bid {
            if let (Some(&vaddr), Some(&owner)) =
                (placed_map.get(&(oi, si)), placed_owner.get(&(oi, si)))
            {
                let os = &out_secs[owner];
                if !os.nobits && os.is_alloc {
                    let foff = os.file_offset + (vaddr - os.vaddr);
                    let _ = linker_common::build_id::patch_output_build_id_styled(
                        &mut out,
                        Some(foff),
                        &extras.build_id_style,
                    );
                }
            }
        }
    }

    if extras.print_memory_usage && !script.memory.is_empty() {
        let rows: Vec<(String, u64, u64)> = script
            .memory
            .iter()
            .filter_map(|r| {
                let &(origin, end) = region_bounds.get(&r.name)?;
                let cursor = region_cursor.get(&r.name).copied().unwrap_or(origin);
                Some((
                    r.name.clone(),
                    cursor.saturating_sub(origin),
                    end.saturating_sub(origin),
                ))
            })
            .collect();
        lccc::cli::stdout_text(format_args!(
            "{}",
            linker_common::format_memory_usage_table(&rows)
        ));
    }

    std::fs::write(output_path, &out)
        .map_err(|e| format!("failed to write '{}': {}", output_path, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(output_path, std::fs::Permissions::from_mode(0o755));
    }
    Ok(())
}

fn write_script_load(
    machine: ScriptMachine,
    out: &mut [u8],
    off: usize,
    load: loads::Load,
) -> Result<(), String> {
    write_script_phdr(
        machine,
        out,
        off,
        PT_LOAD_,
        load.flags,
        load.offset,
        load.vaddr,
        load.paddr,
        load.filesz,
        load.memsz,
        load.align,
    )
}

#[expect(clippy::too_many_arguments)]
fn write_script_phdr(
    machine: ScriptMachine,
    out: &mut [u8],
    off: usize,
    ptype: u32,
    flags: u32,
    offset: u64,
    vaddr: u64,
    paddr: u64,
    filesz: u64,
    memsz: u64,
    align: u64,
) -> Result<(), String> {
    match machine {
        ScriptMachine::X86_64 => {
            w32(out, off, ptype);
            w32(out, off + 4, flags);
            w64(out, off + 8, offset);
            w64(out, off + 16, vaddr);
            w64(out, off + 24, paddr);
            w64(out, off + 32, filesz);
            w64(out, off + 40, memsz);
            w64(out, off + 48, align);
        }
        ScriptMachine::I386 => {
            let values = [offset, vaddr, paddr, filesz, memsz, align];
            if values.iter().any(|&value| value > u32::MAX as u64) {
                return Err(format!(
                    "ELF32 program header field does not fit in 32 bits: {values:x?}"
                ));
            }
            w32(out, off, ptype);
            w32(out, off + 4, offset as u32);
            w32(out, off + 8, vaddr as u32);
            w32(out, off + 12, paddr as u32);
            w32(out, off + 16, filesz as u32);
            w32(out, off + 20, memsz as u32);
            w32(out, off + 24, flags);
            w32(out, off + 28, align as u32);
        }
    }
    Ok(())
}

fn script_sym_entry(
    machine: ScriptMachine,
    name: u32,
    info: u8,
    other: u8,
    shndx: u16,
    value: u64,
    size: u64,
) -> Result<[u8; 24], String> {
    if machine == ScriptMachine::X86_64 {
        return Ok(elf64_sym_entry(name, info, other, shndx, value, size));
    }
    // ELF32 linker-script arithmetic is modulo 2^32. Absolute expressions
    // such as `. - 6 * PAGE_SIZE` intentionally produce 0xffffa000 while the
    // layout counter is still zero; in the u64 evaluator that is represented
    // as 0xffff_ffff_ffff_a000 and must wrap, not be rejected.
    if size > u32::MAX as u64 {
        return Err(format!("ELF32 symbol size does not fit: {size:#x}"));
    }
    let mut entry = [0u8; 24];
    entry[0..4].copy_from_slice(&name.to_le_bytes());
    entry[4..8].copy_from_slice(&(value as u32).to_le_bytes());
    entry[8..12].copy_from_slice(&(size as u32).to_le_bytes());
    entry[12] = info;
    entry[13] = other;
    entry[14..16].copy_from_slice(&shndx.to_le_bytes());
    Ok(entry)
}

#[expect(clippy::too_many_arguments)]
fn write_script_shdr(
    machine: ScriptMachine,
    out: &mut Vec<u8>,
    name: u32,
    sh_type: u32,
    flags: u64,
    addr: u64,
    offset: u64,
    size: u64,
    link: u32,
    info: u32,
    addralign: u64,
    entsize: u64,
) -> Result<(), String> {
    if machine == ScriptMachine::X86_64 {
        linker_common::write_elf64_shdr(
            out, name, sh_type, flags, addr, offset, size, link, info, addralign, entsize,
        );
        return Ok(());
    }
    let values = [flags, addr, offset, size, addralign, entsize];
    if values.iter().any(|&value| value > u32::MAX as u64) {
        return Err(format!(
            "ELF32 section header field does not fit in 32 bits: {values:x?}"
        ));
    }
    out.extend_from_slice(&name.to_le_bytes());
    out.extend_from_slice(&sh_type.to_le_bytes());
    out.extend_from_slice(&(flags as u32).to_le_bytes());
    out.extend_from_slice(&(addr as u32).to_le_bytes());
    out.extend_from_slice(&(offset as u32).to_le_bytes());
    out.extend_from_slice(&(size as u32).to_le_bytes());
    out.extend_from_slice(&link.to_le_bytes());
    out.extend_from_slice(&info.to_le_bytes());
    out.extend_from_slice(&(addralign as u32).to_le_bytes());
    out.extend_from_slice(&(entsize as u32).to_le_bytes());
    Ok(())
}

// Local aliases for constants used with underscore suffix to avoid clashes
const SHT_NULL_: u32 = 0;
const SHT_PROGBITS_: u32 = 1;
const SHT_SYMTAB_: u32 = 2;
const SHT_STRTAB_: u32 = 3;
const SHT_RELA_: u32 = 4;
const SHT_NOBITS_: u32 = 8;
const SHT_REL_: u32 = 9;
const SHT_GROUP_: u32 = 17;
const SHF_WRITE_: u64 = 0x1;
const SHF_ALLOC_: u64 = 0x2;
const SHF_EXECINSTR_: u64 = 0x4;
const SHF_MERGE_: u64 = 0x10;
const SHF_GROUP_: u64 = 0x200;
const SHF_TLS_: u64 = 0x400;
const STT_FILE: u8 = 4;

// i386 psABI relocation numbers used by ELF32 script links. Elf32_Rel carries
// the addend in the relocated field; the i686 parser normalises it to i64 for
// the shared layout engine before these formulas are applied.
/// The i386 ABI name and field width of a relocation type, for the offset check.
///
/// This file's i386 constants are its own and were verified against `<elf.h>` by
/// `tools/reloc_number_audit.py`; the x86-64 table lives in `reloc_field.rs`.
/// Only names and widths are provided here, deliberately not field signedness:
/// the i386 arms below already carry range checks whose semantics were reasoned
/// out per type -- `R_386_32` accepts the union of the signed and unsigned
/// 32-bit ranges, and `R_386_PC16` is intentionally unchecked because ELF i386
/// defines it modulo 2^16 and Linux real-mode code depends on that. Imposing a
/// generic table on those would undo decisions that have comments explaining
/// them.
///
/// `None` means the type is not one this file applies; the match below rejects it
/// with a diagnostic of its own, so there is no width to validate here.
fn i386_field(rtype: u32) -> Option<(&'static str, usize)> {
    Some(match rtype {
        R_386_32 => ("R_386_32", 4),
        R_386_PC32 => ("R_386_PC32", 4),
        R_386_PLT32 => ("R_386_PLT32", 4),
        R_386_GOTOFF => ("R_386_GOTOFF", 4),
        R_386_GOTPC => ("R_386_GOTPC", 4),
        R_386_16 => ("R_386_16", 2),
        R_386_PC16 => ("R_386_PC16", 2),
        R_386_8 => ("R_386_8", 1),
        R_386_PC8 => ("R_386_PC8", 1),
        R_386_SIZE32 => ("R_386_SIZE32", 4),
        R_386_NONE => return None,
        _ => return None,
    })
}

const R_386_NONE: u32 = 0;
const R_386_32: u32 = 1;
const R_386_PC32: u32 = 2;
const R_386_PLT32: u32 = 4;
const R_386_GOTOFF: u32 = 9;
const R_386_GOTPC: u32 = 10;
const R_386_16: u32 = 20;
const R_386_PC16: u32 = 21;
const R_386_8: u32 = 22;
const R_386_PC8: u32 = 23;
const R_386_SIZE32: u32 = 38;

#[cfg(test)]
mod tests {
    use super::{DEFERRED_DEFSYM, apply_script_defsyms};
    use crate::backend::elf::{SHN_ABS, STB_GLOBAL, STT_NOTYPE};
    use crate::common::fx_hash::{FxHashMap, FxHashSet};

    fn none() -> FxHashSet<String> {
        FxHashSet::default()
    }

    /// One `def_syms` row: (object index, section index, value, size, info).
    type DefSym = (usize, u16, u64, u64, u8);

    fn abs(value: u64) -> DefSym {
        (
            usize::MAX,
            SHN_ABS,
            value,
            0,
            (STB_GLOBAL << 4) | STT_NOTYPE,
        )
    }

    fn defs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(n, e)| (n.to_string(), e.to_string()))
            .collect()
    }

    /// Constants land as defined ABS symbols (usable by later defsyms);
    /// aliases copy the target's whole definition row; absolute
    /// expressions evaluate immediately.
    #[test]
    fn constants_aliases_and_abs_expressions_land() {
        let mut syms: FxHashMap<String, DefSym> = FxHashMap::default();
        syms.insert("foo".to_string(), (3, 5, 0x401000, 0x20, 0x12));
        syms.insert("base".to_string(), abs(100));
        apply_script_defsyms(
            &mut syms,
            &defs(&[("k", "100"), ("bar", "foo"), ("off", "base+4")]),
            &none(),
        )
        .unwrap();
        assert_eq!(syms.get("k").copied(), Some(abs(100)));
        assert_eq!(syms.get("bar").copied(), Some((3, 5, 0x401000, 0x20, 0x12)));
        assert_eq!(syms.get("off").copied(), Some(abs(104)));
        // A later defsym can build on an earlier one (command-line order).
        apply_script_defsyms(&mut syms, &defs(&[("off2", "off+1")]), &none()).unwrap();
        assert_eq!(syms.get("off2").copied(), Some(abs(105)));
    }

    /// Failures render GNU-verbatim with the 1-based `--defsym:N` counter
    /// — exactly like the builtin path, and like GNU ld.  The syntax
    /// counter is always 0 (GNU's own quirk, measured on ld 2.44).
    #[test]
    fn failures_carry_gnu_counter_and_wording() {
        let mut syms: FxHashMap<String, DefSym> = FxHashMap::default();
        let err = apply_script_defsyms(&mut syms, &defs(&[("ok", "1"), ("x", "nosuch")]), &none())
            .unwrap_err();
        assert_eq!(
            err,
            "--defsym:2: undefined symbol `nosuch' referenced in expression"
        );
        let err = apply_script_defsyms(&mut syms, &defs(&[("x", "1/0")]), &none()).unwrap_err();
        assert_eq!(err, "--defsym:1 / by zero");
        let err = apply_script_defsyms(&mut syms, &defs(&[("x", "(1+")]), &none()).unwrap_err();
        assert_eq!(err, "--defsym:0: syntax error");
    }

    /// An expression over a section-resident or script-assigned symbol
    /// has no value before layout: it is deferred behind a placeholder
    /// that keeps the name defined, and `resolve` computes it -- in GNU
    /// ld's order semantics, forward references included -- from final
    /// addresses.  A self reference reads the saved input row.
    #[test]
    fn address_expressions_resolve_after_layout() {
        let mut syms: FxHashMap<String, DefSym> = FxHashMap::default();
        syms.insert("anchor".to_string(), (2, 1, 0x10, 8, 0x12));
        syms.insert("selfy".to_string(), (2, 3, 0, 8, 0x11));
        let script: FxHashSet<String> = ["_end".to_string()].into_iter().collect();
        let mut pending = apply_script_defsyms(
            &mut syms,
            &defs(&[
                ("a", "b"),
                ("b", "anchor+4"),
                ("c", "b-anchor"),
                ("selfy", "selfy+1"),
                ("e", "_end"),
                ("k", "c*0+7"),
            ]),
            &script,
        )
        .unwrap();
        for n in ["a", "b", "c", "selfy", "e", "k"] {
            assert_eq!(syms.get(n).copied(), Some(DEFERRED_DEFSYM), "{n}");
        }
        // Input section (2, 1) placed at 0x401000, (2, 3) at 0x600000.
        let placed = |(oi, shndx, value, _, _): DefSym| match (oi, shndx) {
            (_, SHN_ABS) => Some(value),
            (2, 1) => Some(0x401000 + value),
            (2, 3) => Some(0x600000 + value),
            _ => None,
        };
        // `_end` not assigned yet: nothing that reads it resolves.
        assert!(pending.resolve(&mut syms, |_| None, placed).unwrap());
        assert_eq!(syms.get("e").copied(), Some(DEFERRED_DEFSYM));
        assert_eq!(
            pending.unresolved_error().as_deref(),
            Some("--defsym:5: undefined symbol `_end' referenced in expression")
        );
        let end = |n: &str| (n == "_end").then_some(0x700000);
        assert!(pending.resolve(&mut syms, end, placed).unwrap());
        assert!(pending.unresolved_error().is_none());
        assert_eq!(syms.get("a").copied(), Some(abs(0x401014)));
        assert_eq!(syms.get("b").copied(), Some(abs(0x401014)));
        assert_eq!(syms.get("c").copied(), Some(abs(4)));
        assert_eq!(syms.get("selfy").copied(), Some(abs(0x600001)));
        assert_eq!(syms.get("e").copied(), Some(abs(0x700000)));
        assert_eq!(syms.get("k").copied(), Some(abs(7)));
    }
}
