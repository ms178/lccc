//! .eh_frame_hdr builder for stack unwinding.
//!
//! Builds the .eh_frame_hdr section pointed to by PT_GNU_EH_FRAME. Contains a
//! binary search table mapping PC addresses to their FDE entries in .eh_frame.
//!
//! Format:
//!   u8  version          = 1
//!   u8  eh_frame_ptr_enc = DW_EH_PE_pcrel | DW_EH_PE_sdata4 (0x1b)
//!   u8  fde_count_enc    = DW_EH_PE_udata4 (0x03)
//!   u8  table_enc        = DW_EH_PE_datarel | DW_EH_PE_sdata4 (0x3b)
//!   i32 eh_frame_ptr     (PC-relative offset to .eh_frame start)
//!   u32 fde_count        (number of FDEs in the table)
//!   For each FDE:
//!     i32 initial_location (relative to eh_frame_hdr start)
//!     i32 fde_address      (relative to eh_frame_hdr start)

/// Bounds of one non-zero CIE/FDE record.  The length excludes its own
/// 4/12-byte header and must include the 4/8-byte CIE pointer.  Check it
/// against the *remaining input* before advancing any of the three walkers:
/// a wrapping extended length used to invent FDEs and even move backwards.
fn record_bounds(data: &[u8], pos: usize, length: u32) -> Option<(usize, usize, usize)> {
    if data.len().checked_sub(pos)? < 4 {
        return None;
    }
    let (body, id_size, size) = if length == u32::MAX {
        let body = pos.checked_add(12)?;
        if body > data.len() {
            return None;
        }
        (body, 8, read_u64_le(data, pos + 4))
    } else {
        (pos.checked_add(4)?, 4, u64::from(length))
    };
    let size = usize::try_from(size).ok()?;
    let end = body.checked_add(size)?;
    (size >= id_size && end <= data.len()).then_some((body, end, id_size))
}

/// Count the number of FDE entries in an .eh_frame section by scanning structure.
/// This only reads length and CIE_id fields, so it works on unrelocated data.
/// Used during layout to reserve space for .eh_frame_hdr (12 + 8 * count bytes).
pub fn count_eh_frame_fdes(data: &[u8]) -> usize {
    let mut count = 0;
    let mut pos = 0;
    while pos + 4 <= data.len() {
        let length = read_u32_le(data, pos);
        if length == 0 {
            pos += 4; // terminator between concatenated input sections
            continue;
        }
        let Some((entry_data_start, entry_end, id_size)) = record_bounds(data, pos, length) else {
            break;
        };
        let cie_id = if id_size == 8 {
            read_u64_le(data, entry_data_start)
        } else {
            u64::from(read_u32_le(data, entry_data_start))
        };
        if cie_id != 0 {
            count += 1;
        }
        pos = entry_end;
    }
    count
}

/// Bytes in a generated x86 PLT FDE, including its record header.
pub const X86_PLT_FDE_SIZE: usize = 36;

/// Maximum reservation for an x86 PLT CIE and FDE when no compatible CIE exists.
const X86_PLT_CIE_SIZE: usize = 24;
pub const X86_PLT_EH_FRAME_SIZE: usize = X86_PLT_CIE_SIZE + X86_PLT_FDE_SIZE;

/// Build the canonical `zR` CIE used by the generated x86 PLT FDE.
fn x86_plt_cie_record(is_64bit: bool) -> Vec<u8> {
    const CIE_BODY_SIZE: u32 = 20;

    let ra_reg = if is_64bit { 16 } else { 8 };
    let mut cie = Vec::with_capacity(X86_PLT_CIE_SIZE);
    cie.extend_from_slice(&CIE_BODY_SIZE.to_le_bytes());
    cie.extend_from_slice(&0u32.to_le_bytes()); // CIE id
    cie.push(1); // version
    cie.extend_from_slice(b"zR\0");
    cie.push(1); // code alignment factor
    cie.push(if is_64bit { 0x78 } else { 0x7c }); // data alignment: -8 / -4
    cie.push(ra_reg); // return-address column
    cie.push(1); // augmentation-data length
    cie.push(0x1b); // DW_EH_PE_pcrel | DW_EH_PE_sdata4
    cie.extend_from_slice(&[
        0x0c,
        if is_64bit { 7 } else { 4 }, // DW_CFA_def_cfa: rsp / esp
        if is_64bit { 8 } else { 4 },
        0x80 | ra_reg, // DW_CFA_offset: RIP / EIP at CFA minus word size
        1,
    ]);
    cie.resize(X86_PLT_CIE_SIZE, 0); // DW_CFA_nop alignment
    cie
}

/// Strip only trailing `DW_CFA_nop`s, which are semantically inert and may
/// differ with an input CIE's alignment.
fn trim_cie_nop_padding(mut bytes: &[u8]) -> &[u8] {
    while bytes.last() == Some(&0) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

/// Whether this ordinary 32-bit-offset CIE is equivalent to our canonical
/// x86 PLT CIE, modulo trailing alignment nops. An exact augmentation and
/// initial rule match is required: a `zPLR` personality CIE or one with an
/// extra `DW_CFA_undefined` rule is not a safe substitute.
fn is_compatible_x86_plt_cie(data: &[u8], record: &EhFrameRecord, expected: &[u8]) -> bool {
    if record.is_fde || record.id_size != 4 {
        return false;
    }
    let Some(body_start) = record.start.checked_add(4) else {
        return false;
    };
    let Some(actual_body) = data.get(body_start..record.end) else {
        return false;
    };
    let Some(expected_body) = expected.get(4..) else {
        return false;
    };
    trim_cie_nop_padding(actual_body) == trim_cie_nop_padding(expected_body)
}

/// Pick a reservation size before final ELF layout. Reuse an input CIE when
/// its complete augmentation and initial CFA program match the PLT CIE. The
/// section-size bound ensures the 32-bit `.eh_frame` CIE pointer can reach it;
/// otherwise reserve room for a private CIE/FDE pair.
pub fn x86_plt_fde_reservation_size<'a>(
    eh_frame_inputs: impl IntoIterator<Item = &'a [u8]>,
    section_size: u64,
    is_64bit: bool,
) -> usize {
    let can_reuse_cie = section_size <= u64::from(u32::MAX) - 4 && {
        let expected = x86_plt_cie_record(is_64bit);
        eh_frame_inputs.into_iter().any(|data| {
            let records = scan_eh_frame_records(data);
            records
                .iter()
                .any(|record| is_compatible_x86_plt_cie(data, record, &expected))
        })
    };
    if can_reuse_cie {
        X86_PLT_FDE_SIZE
    } else {
        X86_PLT_EH_FRAME_SIZE
    }
}

/// Insert GNU ld-compatible unwind metadata for an x86 PLT into a reserved
/// tail of the merged `.eh_frame` buffer. A compatible existing CIE is reused;
/// otherwise the helper writes its own self-contained `zR` CIE.
///
/// `original_size` is the section size before the caller reserved the size
/// returned by [`x86_plt_fde_reservation_size`]. The FDE (and a fallback CIE)
/// is inserted after the last complete input record and before any trailing
/// terminator/padding, so a linear `.eh_frame` walk can still reach every FDE.
pub fn append_x86_plt_fde(
    eh_frame: &mut [u8],
    original_size: usize,
    eh_frame_vaddr: u64,
    plt_vaddr: u64,
    plt_size: u64,
    is_64bit: bool,
) -> Result<(), String> {
    const FDE_BODY_SIZE: u32 = 32;

    if original_size > eh_frame.len() {
        return Err("internal error: .eh_frame has no reserved space for the PLT FDE".into());
    }
    if plt_size == 0 || plt_size > u64::from(u32::MAX) {
        return Err(format!(
            "x86 PLT size {plt_size:#x} cannot be described by an FDE"
        ));
    }
    let records = scan_eh_frame_records(&eh_frame[..original_size]);
    let Some(last) = records.last() else {
        return Err("internal error: cannot add a PLT FDE without input .eh_frame records".into());
    };
    let insert = last.end;
    let expected_cie = x86_plt_cie_record(is_64bit);
    let reusable_cie = records.iter().find(|record| {
        if !is_compatible_x86_plt_cie(&eh_frame[..original_size], record, &expected_cie) {
            return false;
        }
        insert
            .checked_add(4)
            .and_then(|field| field.checked_sub(record.start))
            .and_then(|offset| u32::try_from(offset).ok())
            .is_some()
    });
    let reservation_size = if reusable_cie.is_some() {
        X86_PLT_FDE_SIZE
    } else {
        X86_PLT_EH_FRAME_SIZE
    };
    if eh_frame.len() - original_size < reservation_size {
        return Err("internal error: .eh_frame has no reserved space for the PLT FDE".into());
    }
    let reserved_end = insert
        .checked_add(reservation_size)
        .ok_or(".eh_frame PLT-FDE offset overflow")?;
    if reserved_end > eh_frame.len() {
        return Err("internal error: .eh_frame PLT-FDE reservation is too small".into());
    }

    let mut generated = Vec::with_capacity(reservation_size);
    let cie_start = if let Some(cie) = reusable_cie {
        cie.start
    } else {
        generated.extend_from_slice(&expected_cie);
        insert
    };
    let fde_start = generated.len();
    generated.extend_from_slice(&FDE_BODY_SIZE.to_le_bytes());
    let cie_pointer = insert
        .checked_add(fde_start)
        .and_then(|field| field.checked_add(4))
        .and_then(|field| field.checked_sub(cie_start))
        .and_then(|offset| u32::try_from(offset).ok())
        .ok_or("internal error: x86 PLT CIE pointer overflow")?;
    generated.extend_from_slice(&cie_pointer.to_le_bytes()); // field-relative pointer to CIE
    let iloc_offset = fde_start + 8;
    let place = i128::from(eh_frame_vaddr)
        + i128::try_from(insert).map_err(|_| ".eh_frame offset exceeds i128")?
        + i128::try_from(iloc_offset).map_err(|_| ".eh_frame FDE offset exceeds i128")?;
    let displacement = i32::try_from(i128::from(plt_vaddr) - place)
        .map_err(|_| "x86 PLT is outside the .eh_frame PC-relative FDE range")?;
    generated.extend_from_slice(&displacement.to_le_bytes());
    generated.extend_from_slice(&(plt_size as u32).to_le_bytes());
    generated.push(0); // no FDE augmentation data
    if is_64bit {
        // PLT0 pushes two GOT words before the resolver call. Describe those
        // stack transitions, then the resolver's variable stack alignment.
        generated.extend_from_slice(&[
            0x0e, 0x10, 0x46, 0x0e, 0x18, 0x4a, 0x0f, 0x0b, 0x77, 0x08, 0x80, 0x00, 0x3f, 0x1a,
            0x3b, 0x2a, 0x33, 0x24, 0x22,
        ]);
    } else {
        generated.extend_from_slice(&[
            0x0e, 0x08, 0x46, 0x0e, 0x0c, 0x4a, 0x0f, 0x0b, 0x74, 0x04, 0x78, 0x00, 0x3f, 0x1a,
            0x3b, 0x2a, 0x32, 0x24, 0x22,
        ]);
    }
    if generated.len() != reservation_size || fde_start + X86_PLT_FDE_SIZE != generated.len() {
        return Err("internal error: malformed generated x86 PLT FDE size".into());
    }

    // Shift the original tail (usually crtend's zero terminator) over the
    // reserved bytes, then put the synthetic records in the newly opened gap.
    eh_frame.copy_within(insert..original_size, reserved_end);
    eh_frame[insert..reserved_end].copy_from_slice(&generated);
    Ok(())
}

/// Build .eh_frame_hdr data from the merged .eh_frame section.
///
/// `eh_frame_data`: the merged .eh_frame section bytes
/// `eh_frame_vaddr`: virtual address where .eh_frame is loaded
/// `eh_frame_hdr_vaddr`: virtual address where .eh_frame_hdr will be loaded
/// `is_64bit`: true for 64-bit ELF, false for 32-bit
///
/// Returns the .eh_frame_hdr section data, or empty vec if parsing fails.
pub fn build_eh_frame_hdr(
    eh_frame_data: &[u8],
    eh_frame_vaddr: u64,
    eh_frame_hdr_vaddr: u64,
    is_64bit: bool,
) -> Vec<u8> {
    // Parse .eh_frame to find all FDEs and their initial_location values
    let fdes = parse_eh_frame_fdes(eh_frame_data, eh_frame_vaddr, is_64bit);

    // Header: 4 bytes + eh_frame_ptr (4 bytes) + fde_count (4 bytes).
    // Every table displacement is explicitly sdata4/udata4.  Never truncate
    // an address or count into those fields: a wrapped entry makes the
    // unwinder's binary search return an unrelated FDE.  The caller treats an
    // empty result as "no usable header" and can fall back to linear scans.
    let header_size = 4usize + 4 + 4;
    let table_entry_size = 8usize; // two i32s per entry
    let Some(table_size) = fdes.len().checked_mul(table_entry_size) else {
        return Vec::new();
    };
    let Some(total_size) = header_size.checked_add(table_size) else {
        return Vec::new();
    };
    let eh_frame_ptr = i128::from(eh_frame_vaddr) - (i128::from(eh_frame_hdr_vaddr) + 4);
    let Ok(eh_frame_ptr) = i32::try_from(eh_frame_ptr) else {
        return Vec::new();
    };
    let Ok(fde_count) = u32::try_from(fdes.len()) else {
        return Vec::new();
    };

    // Append initialized bytes once instead of zero-filling the entire table
    // and overwriting every entry below.
    let mut data = Vec::with_capacity(total_size);
    data.extend_from_slice(&[1, 0x1b, 0x03, 0x3b]);
    data.extend_from_slice(&eh_frame_ptr.to_le_bytes());
    data.extend_from_slice(&fde_count.to_le_bytes());

    // Table entries: sorted by initial_location. Each entry is
    // (initial_location - eh_frame_hdr_vaddr, fde_address - eh_frame_hdr_vaddr).
    for fde in &fdes {
        let Some(loc_rel) = sdata4_relative(fde.initial_location, eh_frame_hdr_vaddr) else {
            return Vec::new();
        };
        let Some(fde_rel) = sdata4_relative(fde.fde_vaddr, eh_frame_hdr_vaddr) else {
            return Vec::new();
        };
        data.extend_from_slice(&loc_rel.to_le_bytes());
        data.extend_from_slice(&fde_rel.to_le_bytes());
    }
    debug_assert_eq!(data.len(), total_size);
    data
}

/// Encode `target - base` in the signed 32-bit range without widening every
/// table entry to i128. Subtract in the direction known not to underflow, and
/// handle `i32::MIN` explicitly because its magnitude is not an `i32`.
fn sdata4_relative(target: u64, base: u64) -> Option<i32> {
    if target >= base {
        i32::try_from(target - base).ok()
    } else {
        let magnitude = base - target;
        if magnitude == (i32::MAX as u64) + 1 {
            Some(i32::MIN)
        } else {
            i32::try_from(magnitude).ok().map(|magnitude| -magnitude)
        }
    }
}

/// Fill the `.eh_frame_hdr` slot reserved at layout time (`12 + 8 *
/// count_eh_frame_fdes(..)` bytes at `eh_frame_hdr_vaddr`) from the
/// relocated `.eh_frame`. Every linker emitting PT_GNU_EH_FRAME goes through
/// here so the failure mode is uniform.
///
/// When no binary-search table can be built (an FDE encoding the parser does
/// not support, a displacement beyond sdata4), GNU ld writes a table-less
/// header -- `eh_frame_ptr` with fde_count/table encodings DW_EH_PE_omit --
/// and warns "no .eh_frame_hdr table will be created"; libgcc then finds the
/// FDEs by a linear walk of `.eh_frame`. Leaving the zero-filled slot instead
/// (version 0) makes libgcc's `dl_iterate_phdr` callback skip the object, so
/// no unwind passes through it. Returns false when only the table-less
/// header (or, if even `eh_frame_ptr` overflows, nothing) was written.
pub fn write_eh_frame_hdr(
    slot: &mut [u8],
    eh_frame_data: &[u8],
    eh_frame_vaddr: u64,
    eh_frame_hdr_vaddr: u64,
    is_64bit: bool,
) -> bool {
    const DW_EH_PE_OMIT: u8 = 0xff;
    let hdr = build_eh_frame_hdr(eh_frame_data, eh_frame_vaddr, eh_frame_hdr_vaddr, is_64bit);
    slot.fill(0);
    if !hdr.is_empty() && hdr.len() <= slot.len() {
        slot[..hdr.len()].copy_from_slice(&hdr);
        return true;
    }
    let ptr = i128::from(eh_frame_vaddr) - (i128::from(eh_frame_hdr_vaddr) + 4);
    if let (Ok(ptr), true) = (i32::try_from(ptr), slot.len() >= 8) {
        slot[..4].copy_from_slice(&[1, 0x1b, DW_EH_PE_OMIT, DW_EH_PE_OMIT]);
        write_i32_le(slot, 4, ptr);
    }
    false
}

/// An FDE entry parsed from .eh_frame
struct EhFrameFde {
    initial_location: u64,
    fde_vaddr: u64,
}

/// Keep the common one-to-few-CIE case allocation-free, but avoid quadratic
/// lookup when a hostile or generated section contains many distinct CIEs.
///
/// The old `Vec::iter().find()` cache was optimal for ordinary objects (usually
/// one or two CIEs), but a section with `n` distinct CIEs and one FDE per CIE
/// performed `n * (n - 1) / 2` key comparisons. Eight inline entries preserve
/// the common small-input path without a heap allocation; larger caches
/// promote once to `HashMap`'s randomized hasher so input-chosen CIE offsets
/// cannot force predictable hash collisions.
const INLINE_CIE_CACHE_CAPACITY: usize = 8;

#[derive(Default)]
struct CieEncodingCache {
    inline: [Option<(usize, Option<u8>)>; INLINE_CIE_CACHE_CAPACITY],
    len: usize,
    spill: Option<std::collections::HashMap<usize, Option<u8>>>,
}

impl CieEncodingCache {
    /// `Some(None)` is a cached malformed CIE; outer `None` means not cached.
    fn get(&self, cie_pos: usize) -> Option<Option<u8>> {
        if let Some(spill) = &self.spill {
            return spill.get(&cie_pos).copied();
        }
        self.inline[..self.len]
            .iter()
            .flatten()
            .find_map(|&(pos, encoding)| (pos == cie_pos).then_some(encoding))
    }

    fn insert(&mut self, cie_pos: usize, encoding: Option<u8>) {
        if let Some(spill) = &mut self.spill {
            spill.insert(cie_pos, encoding);
            return;
        }
        if self.len < INLINE_CIE_CACHE_CAPACITY {
            self.inline[self.len] = Some((cie_pos, encoding));
            self.len += 1;
            return;
        }

        let mut spill = std::collections::HashMap::with_capacity(INLINE_CIE_CACHE_CAPACITY * 2);
        for &(pos, cached_encoding) in self.inline[..self.len].iter().flatten() {
            spill.insert(pos, cached_encoding);
        }
        spill.insert(cie_pos, encoding);
        self.spill = Some(spill);
    }
}

/// Parse .eh_frame section to extract FDE entries.
///
/// Returns a sorted list of FDEs by initial_location.
fn parse_eh_frame_fdes(data: &[u8], base_vaddr: u64, is_64bit: bool) -> Vec<EhFrameFde> {
    // Real FDEs average roughly a few dozen bytes. A small bounded hint avoids
    // repeated growth on large sections without eagerly allocating in
    // proportion to an attacker-controlled section that may contain only CIEs
    // or malformed records.
    const MAX_INITIAL_FDE_RESERVE: usize = 8192;
    let mut fdes = Vec::with_capacity((data.len() / 32).min(MAX_INITIAL_FDE_RESERVE));
    let mut pos = 0;

    // `parse_cie_fde_encoding` is pure in `(data, cie_pos)`. Share the
    // allocation-free small cache across the common case, and let it promote
    // for large, adversarial inputs (see `CieEncodingCache`).
    let mut cie_cache = CieEncodingCache::default();

    while pos + 4 <= data.len() {
        let length = read_u32_le(data, pos);
        if length == 0 {
            pos += 4;
            continue;
        }
        let entry_start = pos;
        let Some((entry_data_start, entry_end, cie_id_field_size)) =
            record_bounds(data, pos, length)
        else {
            break;
        };
        // CIE id is zero; an FDE instead points backwards to its CIE.
        let cie_id = if cie_id_field_size == 8 {
            read_u64_le(data, entry_data_start)
        } else {
            u64::from(read_u32_le(data, entry_data_start))
        };
        if cie_id != 0 {
            // This is an FDE
            // The CIE_pointer is relative: entry_data_start - cie_id points to the CIE
            let Some(cie_pos) = usize::try_from(cie_id)
                .ok()
                .and_then(|back| entry_data_start.checked_sub(back))
            else {
                pos = entry_end;
                continue;
            };

            // Parse the CIE to get the FDE encoding (memoised; see cie_cache).
            let encoding = match cie_cache.get(cie_pos) {
                Some(encoding) => encoding,
                None => {
                    let encoding = parse_cie_fde_encoding(data, cie_pos, is_64bit);
                    cie_cache.insert(cie_pos, encoding);
                    encoding
                }
            };
            let Some(fde_encoding) = encoding else {
                pos = entry_end;
                continue; // invalid CIE: never guess an FDE encoding
            };

            // After CIE_pointer comes: initial_location, address_range, ...
            let iloc_offset = entry_data_start + cie_id_field_size;
            if entry_end - iloc_offset < 4 {
                pos = entry_end;
                continue;
            }

            let Some(fde_offset) = u64::try_from(entry_start).ok() else {
                pos = entry_end;
                continue;
            };
            let Some(fde_vaddr) = base_vaddr.checked_add(fde_offset) else {
                pos = entry_end;
                continue;
            };
            let Some(pc_offset) = u64::try_from(iloc_offset).ok() else {
                pos = entry_end;
                continue;
            };
            let Some(pc) = base_vaddr.checked_add(pc_offset) else {
                // A wrapped PC-relative base can turn a corrupt layout into a
                // plausible but unrelated function address. Do not emit it.
                pos = entry_end;
                continue;
            };

            // Decode initial_location based on the CIE's FDE encoding.
            let initial_location =
                decode_eh_pointer(&data[..entry_end], iloc_offset, fde_encoding, pc, is_64bit);

            if let Some(iloc) = initial_location {
                fdes.push(EhFrameFde {
                    initial_location: iloc,
                    fde_vaddr,
                });
            }
        }

        pos = entry_end;
    }

    // Sort by initial_location for binary search
    fdes.sort_by_key(|f| f.initial_location);
    fdes
}

/// Parse a CIE to extract the FDE pointer encoding (R augmentation).
///
/// `Some(0)` means a valid absolute encoding; `None` means malformed input.
fn parse_cie_fde_encoding(data: &[u8], cie_pos: usize, is_64bit: bool) -> Option<u8> {
    if data
        .len()
        .checked_sub(cie_pos)
        .is_none_or(|remaining| remaining < 4)
    {
        return None;
    }
    let Some((start, end, id_size)) = record_bounds(data, cie_pos, read_u32_le(data, cie_pos))
    else {
        return None;
    };
    let id = if id_size == 8 {
        read_u64_le(data, start)
    } else {
        u64::from(read_u32_le(data, start))
    };
    if id != 0 {
        return None;
    }
    let Some(&version) = data.get(start + id_size).filter(|_| start + id_size < end) else {
        return None;
    };
    // `.eh_frame` CIEs in the supported DWARF32/DWARF64 formats use the
    // v1/v3/v4 layouts below.  Treat unknown versions as malformed rather
    // than interpreting a v5 CIE with the v3 layout and returning a plausible
    // but wrong FDE encoding.
    if !matches!(version, 1..=4) {
        return None;
    }
    let aug_start = start + id_size + 1;
    let Some(aug_len) = data[aug_start..end].iter().position(|&b| b == 0) else {
        return None;
    };
    let aug = &data[aug_start..aug_start + aug_len];
    let mut cur = aug_start + aug_len + 1;
    let cie = &data[..end];

    // DWARF v4 inserts address_size and segment_selector_size between the
    // augmentation string and the alignment factors.  Omitting these two
    // bytes (the old v1/v3-only parser did) shifts every subsequent read: a
    // valid v4 zR CIE is then either rejected or, worse, assigned an
    // unrelated FDE encoding.  We do not support segmented EH pointers, and
    // the CIE address size must agree with the output ELF class used by the
    // decoder, so fail closed on either case.
    if version == 4 {
        let Some(&address_size) = cie.get(cur) else {
            return None;
        };
        let Some(&segment_selector_size) = cie.get(cur + 1) else {
            return None;
        };
        let expected_address_size = if is_64bit { 8 } else { 4 };
        if address_size != expected_address_size || segment_selector_size != 0 {
            return None;
        }
        cur += 2;
    }

    // The return-address column is a byte in CIE v1, ULEB in v3/v4.
    let Some((_, n)) = read_uleb128(cie, cur) else {
        return None;
    };
    cur += n; // code alignment factor
    let Some((_, n)) = read_sleb128(cie, cur) else {
        return None;
    };
    cur += n; // data alignment factor
    if version == 1 {
        if cur >= end {
            return None;
        }
        cur += 1;
    } else {
        let Some((_, n)) = read_uleb128(cie, cur) else {
            return None;
        };
        cur += n;
    }
    if aug.first() != Some(&b'z') {
        return Some(0x00); // default absolute-pointer encoding
    }
    let Some((len, n)) = read_uleb128(cie, cur) else {
        return None;
    };
    cur += n;
    let Some(aug_end) = usize::try_from(len)
        .ok()
        .and_then(|len| cur.checked_add(len))
        .filter(|&e| e <= end)
    else {
        return None;
    };
    for &ch in &aug[1..] {
        match ch {
            b'R' => {
                return data.get(cur).filter(|_| cur < aug_end).copied();
            }
            b'L' => cur += 1,
            b'P' => {
                let Some(&enc) = data.get(cur).filter(|_| cur < aug_end) else {
                    return None;
                };
                cur += 1;
                let size = eh_pointer_size(enc, is_64bit);
                if size == 0 {
                    return None; // variable-length personality: cannot locate R
                }
                cur += size;
            }
            b'S' | b'B' => {} // no augmentation data
            _ => return None,
        }
        if cur > aug_end {
            return None;
        }
    }
    Some(0x00)
}

/// Decode an eh_frame pointer value based on its encoding.
fn decode_eh_pointer(
    data: &[u8],
    offset: usize,
    encoding: u8,
    pc: u64,
    is_64bit: bool,
) -> Option<u64> {
    if encoding == 0xFF {
        return None;
    } // DW_EH_PE_omit

    let base_enc = encoding & 0x0F;
    let rel = encoding & 0x70;

    // Indirect encodings require dereferencing a relocated address in the
    // output image.  This parser only has the section bytes, not the final
    // address space, so accepting one would manufacture the slot address as
    // the function PC.  Fail closed instead.
    if encoding & 0x80 != 0 {
        return None;
    }

    // Keep the raw value unsigned plus an explicit signedness bit.  The old
    // implementation forced udata4/udata8 through `i64`; a perfectly valid
    // 32-bit absolute address >= 0x8000_0000 was then sign-extended, and a
    // 64-bit udata8 with bit 63 set could overflow during a PC-relative add.
    // Signed encodings are sign-extended only when the relative base is
    // applied; unsigned encodings remain unsigned all the way through.
    let (raw_val, signed) = match base_enc {
        0x00 => {
            // DW_EH_PE_absptr
            if is_64bit {
                if data.len().checked_sub(offset).is_none_or(|n| n < 8) {
                    return None;
                }
                (read_u64_le(data, offset), false)
            } else {
                if data.len().checked_sub(offset).is_none_or(|n| n < 4) {
                    return None;
                }
                (u64::from(read_u32_le(data, offset)), false)
            }
        }
        0x01 => {
            // DW_EH_PE_uleb128
            let (v, _) = read_uleb128(data, offset)?;
            (v, false)
        }
        0x02 => {
            // DW_EH_PE_udata2
            if data.len().checked_sub(offset).is_none_or(|n| n < 2) {
                return None;
            }
            (
                u64::from(u16::from_le_bytes([data[offset], data[offset + 1]])),
                false,
            )
        }
        0x03 => {
            // DW_EH_PE_udata4
            if data.len().checked_sub(offset).is_none_or(|n| n < 4) {
                return None;
            }
            (u64::from(read_u32_le(data, offset)), false)
        }
        0x04 => {
            // DW_EH_PE_udata8
            if data.len().checked_sub(offset).is_none_or(|n| n < 8) {
                return None;
            }
            (read_u64_le(data, offset), false)
        }
        0x09 => {
            // DW_EH_PE_sleb128
            let (v, _) = read_sleb128(data, offset)?;
            (v as u64, true)
        }
        0x0A => {
            // DW_EH_PE_sdata2
            if data.len().checked_sub(offset).is_none_or(|n| n < 2) {
                return None;
            }
            (
                i16::from_le_bytes([data[offset], data[offset + 1]]) as i64 as u64,
                true,
            )
        }
        0x0B => {
            // DW_EH_PE_sdata4
            if data.len().checked_sub(offset).is_none_or(|n| n < 4) {
                return None;
            }
            (read_i32_le(data, offset) as i64 as u64, true)
        }
        0x0C => {
            // DW_EH_PE_sdata8
            if data.len().checked_sub(offset).is_none_or(|n| n < 8) {
                return None;
            }
            (read_u64_le(data, offset) as i64 as u64, true)
        }
        _ => return None,
    };

    match rel {
        0x00 => Some(raw_val), // DW_EH_PE_absptr
        0x10 => {
            // DW_EH_PE_pcrel.  Use checked arithmetic: malformed relocation
            // data must be rejected, never wrap to an unrelated FDE.
            if signed {
                pc.checked_add_signed(raw_val as i64)
            } else {
                pc.checked_add(raw_val)
            }
        }
        // The caller does not provide text/data bases, and treating either
        // encoding as absolute silently produces a wrong search table.
        0x20 | 0x30 => None, // DW_EH_PE_textrel/datarel
        _ => None,
    }
}

/// Return the byte size of an encoded pointer.
fn eh_pointer_size(encoding: u8, is_64bit: bool) -> usize {
    match encoding & 0x0F {
        0x00 => {
            if is_64bit {
                8
            } else {
                4
            }
        } // absptr
        0x02 | 0x0A => 2, // udata2/sdata2
        0x03 | 0x0B => 4, // udata4/sdata4
        0x04 | 0x0C => 8, // udata8/sdata8
        _ => 0,
    }
}

// ── Local binary helpers (avoid depending on elf::io to keep this self-contained) ──

// Little-endian reads reuse the shared helpers in `backend::elf::io` rather
// than re-implementing them here. The previous private copies indexed one byte
// at a time (eight bounds checks per u64) and were not even `#[inline]`;
// `read_u32_le` alone was 2.80% of a 20 000-symbol link.
use crate::backend::elf::{
    read_i32 as read_i32_le, read_u32 as read_u32_le, read_u64 as read_u64_le,
};

fn write_i32_le(data: &mut [u8], off: usize, val: i32) {
    let b = val.to_le_bytes();
    data[off..off + 4].copy_from_slice(&b);
}

/// Bounded LEB readers: malformed inputs must not truncate modulo 64 bits or
/// borrow bytes from the next CIE/FDE.  A 64-bit number needs at most 10 bytes.
fn read_uleb128(data: &[u8], off: usize) -> Option<(u64, usize)> {
    let mut result = 0u128;
    for (i, &byte) in data.get(off..)?.iter().take(10).enumerate() {
        result |= u128::from(byte & 0x7f) << (i * 7);
        if byte & 0x80 == 0 {
            return Some((u64::try_from(result).ok()?, i + 1));
        }
    }
    None
}

fn read_sleb128(data: &[u8], off: usize) -> Option<(i64, usize)> {
    let mut result = 0i128;
    for (i, &byte) in data.get(off..)?.iter().take(10).enumerate() {
        let shift = (i + 1) * 7;
        result |= i128::from(byte & 0x7f) << (i * 7);
        if byte & 0x80 == 0 {
            if byte & 0x40 != 0 {
                result |= -1i128 << shift;
            }
            return Some((i64::try_from(result).ok()?, i + 1));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Unrelocated .eh_frame record scanning and --gc-sections interaction
// ---------------------------------------------------------------------------

/// One CIE or FDE record inside an **unrelocated** input `.eh_frame` section.
///
/// [`parse_eh_frame_fdes`] decodes *values* and therefore only makes sense on
/// already-relocated bytes.  Garbage collection runs long before that, on the
/// raw input, where the `initial_location` field is still zero and only the
/// relocation entry says which function the FDE describes.  This struct is the
/// structural view needed at that stage: byte ranges plus the offset the
/// linker will later patch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EhFrameRecord {
    /// Byte offset of the record's length field.
    pub start: usize,
    /// One past the last byte of the record.
    pub end: usize,
    /// True for an FDE, false for a CIE.
    pub is_fde: bool,
    /// For an FDE: byte offset of the `initial_location` field, i.e. the slot
    /// a relocation patches with the address of the described function.
    pub iloc_offset: Option<usize>,
    /// Byte offset of the `CIE_id`/`CIE_pointer` field, which is 4 bytes for
    /// the 32-bit DWARF format and 8 for the 64-bit one.
    pub id_offset: usize,
    /// Width in bytes of that field.
    pub id_size: usize,
}

/// Walk an unrelocated `.eh_frame` section and return every CIE/FDE record.
///
/// Only length and `CIE_id` fields are read, so this is valid on raw input
/// data.  Truncated or malformed input terminates the scan instead of
/// panicking -- `.eh_frame` comes from arbitrary object files.
pub fn scan_eh_frame_records(data: &[u8]) -> Vec<EhFrameRecord> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 4 <= data.len() {
        let length = read_u32_le(data, pos);
        if length == 0 {
            pos += 4;
            continue;
        }
        let Some((data_start, end, id_size)) = record_bounds(data, pos, length) else {
            break;
        };
        let cie_id = if id_size == 8 {
            read_u64_le(data, data_start)
        } else {
            read_u32_le(data, data_start) as u64
        };
        let is_fde = cie_id != 0;
        out.push(EhFrameRecord {
            start: pos,
            end,
            is_fde,
            iloc_offset: if is_fde {
                Some(data_start + id_size)
            } else {
                None
            },
            id_offset: data_start,
            id_size,
        });
        pos = end;
    }
    out
}

/// An `.eh_frame` input section with some records removed; see
/// [`compact_eh_frame`].
pub struct EhFrameCompaction {
    /// The surviving records, packed.  No zero terminator is added: the
    /// compacted section is one of many concatenated into the output, and a
    /// terminator in the middle of `.eh_frame` ends it for every consumer
    /// that walks the section (libgcc's `__register_frame_info` path, gdb).
    /// The link's single terminator comes from `crtend.o`, as with GNU ld.
    /// (Zero-length records of the input are not records and do not
    /// survive either.)
    pub data: Vec<u8>,
    records: Vec<EhFrameRecord>,
    /// New offset of each record (`usize::MAX` when pruned).
    new_start: Vec<usize>,
}

impl EhFrameCompaction {
    /// Where a byte (a relocation offset) of the original section lives in
    /// the compacted one: `None` inside a pruned record. Offsets outside
    /// every record (malformed input) keep their position rather than being
    /// silently dropped.
    pub fn map_offset(&self, off: usize) -> Option<usize> {
        // Records are sorted and disjoint: binary search, since this runs
        // once per relocation of sections with thousands of FDEs.
        let i = self.records.partition_point(|r| r.start <= off);
        match i.checked_sub(1).filter(|&i| off < self.records[i].end) {
            Some(i) if self.new_start[i] == usize::MAX => None,
            Some(i) => Some(off - self.records[i].start + self.new_start[i]),
            None => Some(off),
        }
    }

    /// Remap relocations after compaction. Sorted relocation sections (the
    /// normal assembler output) can share one forward walk over records,
    /// replacing a binary search per relocation. If a preserved relocation in
    /// a malformed gap makes the mapped sequence non-monotonic, sort only then.
    /// Unsorted input keeps the previous stable-sort path and its original tie
    /// ordering. Offsets outside the host slice range cannot point into this
    /// section and are preserved without truncation.
    fn remap_relocations(
        &self,
        reloc_index: &EhFrameRelocIndex<'_>,
    ) -> Vec<crate::backend::linker_common::Elf64Rela> {
        // Do not reserve for every input relocation: GC can discard nearly all
        // of them, and a full-size reserve would turn a small output into an
        // avoidable memory spike. Grow only with the surviving entries.
        let mut remapped = Vec::new();
        if reloc_index.by_offset.is_none() {
            let mut record_index = 0;
            let mut mapped_in_order = true;
            let mut previous_offset = None;

            for relocation in reloc_index.input_order {
                let mapped_offset = if let Ok(offset) = usize::try_from(relocation.offset) {
                    while self
                        .records
                        .get(record_index)
                        .is_some_and(|record| record.end <= offset)
                    {
                        record_index += 1;
                    }
                    match self.records.get(record_index) {
                        Some(record) if record.start <= offset && offset < record.end => {
                            if self.new_start[record_index] == usize::MAX {
                                continue;
                            }
                            self.new_start[record_index]
                                .checked_add(offset - record.start)
                                .and_then(|offset| u64::try_from(offset).ok())
                                .unwrap_or(relocation.offset)
                        }
                        _ => relocation.offset,
                    }
                } else {
                    // Sorted input guarantees all subsequent offsets are also
                    // outside the host slice's addressable range.
                    record_index = self.records.len();
                    relocation.offset
                };

                if previous_offset.is_some_and(|previous| mapped_offset < previous) {
                    mapped_in_order = false;
                }
                previous_offset = Some(mapped_offset);
                let mut copy = relocation.clone();
                copy.offset = mapped_offset;
                remapped.push(copy);
            }

            if !mapped_in_order {
                // Stable sorting preserves the original order of relocations
                // that map to the same output byte.
                remapped.sort_by_key(|relocation| relocation.offset);
            }
            return remapped;
        }

        // Malformed/third-party relocation sections need not be sorted. Keep
        // their input tie order exactly as before, then stable-sort the mapped
        // relocations into the order expected by the ELF writer.
        for relocation in reloc_index.input_order {
            let Ok(offset) = usize::try_from(relocation.offset) else {
                remapped.push(relocation.clone());
                continue;
            };
            let Some(offset) = self.map_offset(offset) else {
                continue;
            };
            let mut copy = relocation.clone();
            copy.offset = u64::try_from(offset).unwrap_or(relocation.offset);
            remapped.push(copy);
        }
        remapped.sort_by_key(|relocation| relocation.offset);
        remapped
    }
}

/// Remove the records flagged in `prune` (FDEs only; a CIE is never pruned)
/// from an unrelocated `.eh_frame` section and pack the survivors.
///
/// Every surviving FDE's `CIE_pointer` is relative to its own position, so
/// it is re-encoded for the new layout.  The CIE is found by decoding the
/// pointer, never by assuming it is the nearest preceding CIE: GNU as emits
/// a CIE before the first FDE that needs it and later FDEs point back past
/// intervening CIEs (`zR` function, `zPLR` function with a cleanup, `zR`
/// function), and the integrated assembler places all CIEs first.  Re-aiming
/// such an FDE at the nearest CIE hands the unwinder the wrong augmentation
/// -- a phantom personality routine and LSDA for a plain C frame.
pub fn compact_eh_frame(
    data: &[u8],
    records: &[EhFrameRecord],
    prune: &[bool],
) -> EhFrameCompaction {
    // A missing mask bit means "keep": malformed or stale caller metadata
    // must not panic the linker or accidentally discard an unwind record.
    let fde_only: Vec<bool> = records
        .iter()
        .enumerate()
        .map(|(i, r)| prune.get(i).copied().unwrap_or(false) && r.is_fde)
        .collect();
    compact_records(data, records, &fde_only)
}

/// Convert an `.eh_frame` FDE's field-relative CIE pointer to a host slice
/// offset. Malformed forward pointers and offsets wider than `usize` are
/// rejected rather than wrapping into an unrelated record.
fn cie_pos_from_pointer(id_offset: usize, cie_pointer: u64) -> Option<usize> {
    let field = u64::try_from(id_offset).ok()?;
    let cie_offset = field.checked_sub(cie_pointer)?;
    usize::try_from(cie_offset).ok()
}

/// Index in `records` (from [`scan_eh_frame_records`] over `data`) of the
/// CIE that FDE `records[fde]` uses, if its `CIE_pointer` leads to one.
pub(crate) fn fde_cie_index(data: &[u8], records: &[EhFrameRecord], fde: usize) -> Option<usize> {
    let rec = records.get(fde).filter(|r| r.is_fde)?;
    let id = if rec.id_size == 8 {
        read_u64_le(data, rec.id_offset)
    } else {
        u64::from(read_u32_le(data, rec.id_offset))
    };
    cie_at(records, cie_pos_from_pointer(rec.id_offset, id)?)
}

/// Index of the CIE record starting at `pos` (records are sorted by start).
fn cie_at(records: &[EhFrameRecord], pos: usize) -> Option<usize> {
    records
        .binary_search_by_key(&pos, |r| r.start)
        .ok()
        .filter(|&i| !records[i].is_fde)
}

/// [`compact_eh_frame`] for any records, CIEs included.  An FDE whose CIE
/// is dropped keeps its old `CIE_pointer` bytes: the caller re-aims it (see
/// [`pack_eh_frame_sections`]).
fn compact_records(data: &[u8], records: &[EhFrameRecord], drop: &[bool]) -> EhFrameCompaction {
    let read_id = |rec: &EhFrameRecord| -> u64 {
        if rec.id_size == 8 {
            read_u64_le(data, rec.id_offset)
        } else {
            read_u32_le(data, rec.id_offset) as u64
        }
    };
    let mut new_start = vec![usize::MAX; records.len()];
    let mut off = 0usize;
    for (i, rec) in records.iter().enumerate() {
        if drop[i] {
            continue;
        }
        new_start[i] = off;
        off += rec.end - rec.start;
    }
    let mut out = vec![0u8; off];
    for (i, rec) in records.iter().enumerate() {
        let dst = new_start[i];
        if dst == usize::MAX {
            continue;
        }
        out[dst..dst + (rec.end - rec.start)].copy_from_slice(&data[rec.start..rec.end]);
        if !rec.is_fde {
            continue;
        }
        // CIE_pointer = offset_of(CIE_pointer field) - offset_of(CIE).
        let Some(cie_pos) = cie_pos_from_pointer(rec.id_offset, read_id(rec)) else {
            continue; // forward or unrepresentable pointer: preserve its bytes
        };
        let Some(cie) = cie_at(records, cie_pos) else {
            continue; // dangling pointer in the input: leave it as it was
        };
        if new_start[cie] == usize::MAX {
            continue; // the CIE was merged away; the caller re-aims this FDE
        }
        let field_pos = dst + (rec.id_offset - rec.start);
        if new_start[cie] >= field_pos {
            // Malformed input: the FDE precedes (or overlaps) the CIE its
            // pointer names, so the re-encoded `CIE_pointer` would be zero
            // or negative. `field_pos - new_start[cie]` underflows: a
            // panic in debug, a wild ~4 GiB-back pointer in release (and a
            // zero would even reclassify the FDE as a CIE). Well-formed
            // input always points strictly backwards, so skipping the
            // rewrite preserves every valid layout and leaves the garbage
            // bytes untouched instead of crashing the link.
            continue;
        }
        let value = field_pos - new_start[cie];
        if rec.id_size == 8 {
            out[field_pos..field_pos + 8].copy_from_slice(&(value as u64).to_le_bytes());
        } else {
            out[field_pos..field_pos + 4].copy_from_slice(&(value as u32).to_le_bytes());
        }
    }
    EhFrameCompaction {
        data: out,
        records: records.to_vec(),
        new_start,
    }
}

/// Drop the FDEs that describe garbage-collected functions.
///
/// `--gc-sections` works at *input section* granularity, but a translation
/// unit emits **one** `.eh_frame` section holding an FDE for every function it
/// defines.  With `-ffunction-sections` the functions land in their own
/// sections and are collected individually, so the FDE set and the live code
/// set diverge inside a single input section.  Leaving the stale FDEs in place
/// is not merely wasteful: after the dead sections are compacted away the
/// addresses they describe are recycled by live code, so the `.eh_frame_hdr`
/// binary-search table can hand the unwinder an FDE whose CFI belongs to a
/// different function.
///
/// This is why the FDE set must be pruned rather than the section being kept
/// or dropped wholesale.  bfd, lld and mold all do the equivalent.
///
/// # Why compaction and not zeroing
///
/// A zero-length record is the DWARF end-of-`.eh_frame` terminator.  Blanking
/// a dead FDE in place therefore *truncates* the section for every consumer
/// that walks it directly (gdb, `readelf --debug-dump=frames`, libgcc's
/// `__register_frame` path): only the FDEs before the first pruned one remain
/// visible.  The records are instead removed and the survivors compacted,
/// which also reclaims the bytes.  That requires two fixups, both handled
/// here:
///
/// * every surviving FDE's `CIE_pointer` is *relative to its own position*, so
///   it is rewritten from the new offsets; and
/// * relocations are shifted by the same delta, and those inside a pruned
///   record are dropped.
///
/// Returns the number of FDEs dropped.  FDEs whose `initial_location` has no
/// relocation (already-resolved inputs, e.g. the product of an earlier
/// `ld -r`) are conservatively kept.
pub fn prune_dead_fdes(
    objects: &mut [crate::backend::linker_common::Elf64Object],
    dead: &crate::common::fx_hash::FxHashSet<(usize, usize)>,
) -> usize {
    if dead.is_empty() {
        return 0;
    }
    use crate::backend::elf::{SHN_ABS, SHN_COMMON, SHN_UNDEF};
    let mut dropped = 0usize;
    for (obj_idx, obj) in objects.iter_mut().enumerate() {
        let crate::backend::linker_common::Elf64Object {
            sections,
            symbols,
            section_data,
            relocations,
            ..
        } = obj;
        for sec_idx in 0..sections.len() {
            let sec = &sections[sec_idx];
            if !sec.name.starts_with(".eh_frame") || sec.name.ends_with("_hdr") {
                continue;
            }
            let Some(data) = section_data.get(sec_idx) else {
                continue;
            };
            let records = scan_eh_frame_records(data);
            if records.is_empty() {
                continue;
            }
            let relocs = relocations.get(sec_idx).map(Vec::as_slice).unwrap_or(&[]);

            // Which FDEs describe a collected function? Use the sorted
            // relocation stream directly in the normal assembler case; for a
            // malformed unsorted section, the stable index provides binary
            // lookup while preserving the first relocation at duplicate
            // offsets. This avoids a predictable-hash map keyed by hostile
            // object-file offsets and avoids hashing every ordinary relocation.
            let reloc_index = EhFrameRelocIndex::new(relocs);
            let mut sorted_reloc = 0;
            let mut prune: Vec<bool> = vec![false; records.len()];
            for (i, rec) in records.iter().enumerate() {
                let Some(iloc) = rec.iloc_offset else {
                    continue;
                };
                let Some(iloc_u64) = u64::try_from(iloc).ok() else {
                    continue;
                };
                let rela = if reloc_index.by_offset.is_none() {
                    while relocs
                        .get(sorted_reloc)
                        .is_some_and(|relocation| relocation.offset < iloc_u64)
                    {
                        sorted_reloc += 1;
                    }
                    relocs
                        .get(sorted_reloc)
                        .filter(|relocation| relocation.offset == iloc_u64)
                } else {
                    reloc_index.first_at(iloc)
                };
                let Some(rela) = rela else {
                    continue; // no relocation: cannot prove the target is dead
                };
                let Some(sym) = symbols.get(rela.sym_idx as usize) else {
                    continue;
                };
                if sym.shndx == SHN_UNDEF || sym.shndx == SHN_ABS || sym.shndx == SHN_COMMON {
                    continue; // not defined in a collectable input section
                }
                if dead.contains(&(obj_idx, sym.shndx as usize)) {
                    prune[i] = true;
                }
            }
            if !prune.iter().any(|&p| p) {
                continue;
            }

            let compacted = compact_eh_frame(data, &records, &prune);
            dropped += prune.iter().filter(|&&p| p).count();
            let new_relocs = compacted.remap_relocations(&reloc_index);
            let out = compacted.data;

            // `SectionData` is immutable by design (it usually aliases the
            // mmap of the input), so the compacted section is materialised as
            // an owned buffer and the header size follows it.
            sections[sec_idx].size = out.len() as u64;
            section_data[sec_idx] = crate::backend::linker_common::SectionData::owned(out);
            if sec_idx < relocations.len() {
                relocations[sec_idx] = new_relocs;
            }
        }
    }
    dropped
}

/// An FDE whose CIE was merged into an identical one in an earlier (or the
/// same) `.eh_frame` input section; its `CIE_pointer` is written once the
/// output offsets of both sections are known ([`apply_cie_redirects`]).
#[derive(Debug, Clone, Copy)]
struct CieRedirect {
    /// The FDE's section and the offset of its `CIE_pointer` field there.
    obj: usize,
    sec: usize,
    field: usize,
    width: usize,
    /// The surviving CIE: section and offset of its length field.
    target: (usize, usize, usize),
}

/// Pending `CIE_pointer` rewrites from [`pack_eh_frame_sections`].
#[derive(Debug, Default)]
pub struct EhFramePacking {
    redirects: Vec<CieRedirect>,
    /// CIE records removed.
    pub merged: usize,
    /// Sections whose last record was lengthened to close the alignment gap.
    pub padded: usize,
}

/// Lengthen the record at `start` -- the last one of `buf` -- with
/// `DW_CFA_nop`s (zero bytes) until `buf.len()` is a multiple of `unit`.
/// Returns whether anything changed.
fn pad_last_record(buf: &mut Vec<u8>, start: usize, id_size: usize, unit: usize) -> bool {
    let pad = buf.len().next_multiple_of(unit) - buf.len();
    if pad == 0 {
        return false;
    }
    if id_size == 8 {
        let len = read_u64_le(buf, start + 4) + pad as u64;
        buf[start + 4..start + 12].copy_from_slice(&len.to_le_bytes());
    } else {
        let len = read_u32_le(buf, start) as usize + pad;
        // 0xffff_fff0.. are reserved (0xffff_ffff escapes to the 64-bit
        // format): never produce one; the gap then stays, as before.
        let Some(len) = u32::try_from(len).ok().filter(|&l| l < 0xffff_fff0) else {
            return false;
        };
        buf[start..start + 4].copy_from_slice(&len.to_le_bytes());
    }
    buf.resize(buf.len() + pad, 0);
    true
}

/// Identity of a relocation target inside a CIE (the personality pointer):
/// a global by name, anything local only within its own object.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CieRelocTarget {
    Global(String),
    Local(usize, u32),
}

/// A CIE's identity: its bytes plus the relocations applied to them. The
/// per-link randomized digest is computed once because the same large key is
/// checked and inserted in both the section-local and link-wide maps. It is
/// included in equality (all keys in these maps share one hasher state), while
/// byte-and-relocation equality still prevents a digest collision from
/// merging distinct CIEs.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CieKey {
    bytes: Vec<u8>,
    relocations: Vec<(usize, u32, i64, CieRelocTarget)>,
    randomized_hash: u64,
}

impl std::hash::Hash for CieKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // The underlying map may use any hasher. Feed it only the keyed digest,
        // not attacker-controlled bytes with a predictable hash pattern.
        std::hash::Hash::hash(&self.randomized_hash, state);
    }
}

/// Index `.eh_frame` relocations by offset so CIE deduplication visits only
/// the relocations inside each CIE, rather than rescanning the whole section
/// for every CIE. Most assemblers already emit sorted relocation sections; in
/// that common case the index borrows the slice without a separate allocation.
/// Unsorted hostile inputs are indexed once with a stable sort, preserving
/// input order for relocations that share an offset.
struct EhFrameRelocIndex<'a> {
    input_order: &'a [crate::backend::linker_common::Elf64Rela],
    by_offset: Option<Vec<(usize, &'a crate::backend::linker_common::Elf64Rela)>>,
}

impl<'a> EhFrameRelocIndex<'a> {
    fn new(relocs: &'a [crate::backend::linker_common::Elf64Rela]) -> Self {
        let is_sorted = relocs
            .windows(2)
            .all(|pair| pair[0].offset <= pair[1].offset);
        let by_offset = if is_sorted {
            None
        } else {
            let mut indexed: Vec<_> = relocs
                .iter()
                .filter_map(|reloc| {
                    usize::try_from(reloc.offset)
                        .ok()
                        .map(|offset| (offset, reloc))
                })
                .collect();
            indexed.sort_by_key(|(offset, _)| *offset);
            Some(indexed)
        };
        Self {
            input_order: relocs,
            by_offset,
        }
    }

    /// First relocation at an offset, preserving the input order of ties.
    fn first_at(&self, offset: usize) -> Option<&'a crate::backend::linker_common::Elf64Rela> {
        if let Some(indexed) = &self.by_offset {
            let first = indexed.partition_point(|(candidate, _)| *candidate < offset);
            return indexed
                .get(first)
                .filter(|(candidate, _)| *candidate == offset)
                .map(|(_, relocation)| *relocation);
        }

        let offset = u64::try_from(offset).ok()?;
        let first = self
            .input_order
            .partition_point(|relocation| relocation.offset < offset);
        self.input_order
            .get(first)
            .filter(|relocation| relocation.offset == offset)
    }

    fn for_each_in_range(
        &self,
        start: usize,
        end: usize,
        mut visit: impl FnMut(usize, &'a crate::backend::linker_common::Elf64Rela),
    ) {
        if start >= end {
            return;
        }
        if let Some(indexed) = &self.by_offset {
            let first = indexed.partition_point(|(offset, _)| *offset < start);
            let last = indexed.partition_point(|(offset, _)| *offset < end);
            for &(offset, reloc) in &indexed[first..last] {
                visit(offset, reloc);
            }
            return;
        }

        let (Ok(start), Ok(end)) = (u64::try_from(start), u64::try_from(end)) else {
            return;
        };
        let first = self
            .input_order
            .partition_point(|reloc| reloc.offset < start);
        let last = self.input_order.partition_point(|reloc| reloc.offset < end);
        for reloc in &self.input_order[first..last] {
            if let Ok(offset) = usize::try_from(reloc.offset) {
                visit(offset, reloc);
            }
        }
    }
}

/// The records of an unrelocated `.eh_frame` section, or `None` when they
/// do not tile it exactly (zero-length terminators aside).  Such a section
/// is opaque: nothing in it is merged, and none of its CIEs is offered to
/// later sections.
fn tiled_records(data: &[u8]) -> Option<Vec<EhFrameRecord>> {
    let records = scan_eh_frame_records(data);
    let mut pos = 0usize;
    let mut next = records.iter().peekable();
    while pos < data.len() {
        match next.peek() {
            Some(r) if r.start == pos => {
                pos = r.end;
                next.next();
            }
            _ if pos + 4 <= data.len() && read_u32_le(data, pos) == 0 => pos += 4,
            _ => return None,
        }
    }
    Some(records)
}

/// Prepare the link's `.eh_frame` input sections for concatenation:
/// merge identical CIEs across them and close the alignment gaps between
/// them.
///
/// Gaps: an input section is typically 8-aligned while its records only
/// sum to a multiple of 4 (crt1.o's is 0x2c bytes).  The zero bytes the
/// section merge would insert before the next input read as a zero-length
/// record, i.e. a terminator, in the middle of the output: libgcc's linear
/// FDE walk (`__register_frame_info`, the no-`.eh_frame_hdr` path) and
/// other consumers stop there and lose every later FDE.  So, as GNU ld
/// does, the last record of each section is lengthened with `DW_CFA_nop`
/// padding to a multiple of the strictest `.eh_frame` input alignment.
/// Sections that end in a terminator of their own (crtend.o's) or that
/// cannot be parsed are left alone.
///
/// CIEs:
/// Every translation unit carries its own CIE (usually the same `zR` one,
/// plus a `zPLR` one in C++), so a plain concatenation repeats a handful of
/// 24-to-32-byte records once per object -- GNU ld and lld keep one of
/// each.  The first occurrence in link order survives; later identical ones
/// are removed from their sections (compacted, relocations remapped, as for
/// pruned FDEs) and the FDEs that used them are re-aimed at the survivor.
/// Two CIEs are identical when their bytes AND the relocations inside them
/// (the personality routine) agree; a relocation against a local symbol
/// only matches within its own object.
///
/// The re-aimed `CIE_pointer`s cross input sections, so they are written
/// by [`apply_cie_redirects`] once the section merge has placed every
/// section.  That requires the merge to lay `.eh_frame` inputs out in the
/// order they are visited here (object, then section index) -- true of
/// `merge_sections_elf64*`, not of a linker script, whose path must not
/// call this.  Sections in `dead` are skipped.
pub fn pack_eh_frame_sections(
    objects: &mut [crate::backend::linker_common::Elf64Object],
    dead: &crate::common::fx_hash::FxHashSet<(usize, usize)>,
) -> EhFramePacking {
    use crate::backend::elf::{SHF_ALLOC, STB_LOCAL};
    let mut result = EhFramePacking::default();
    // CIE bytes and relocation identities are attacker-controlled object-file
    // data. Hash each full key once with a per-link RandomState, then let the
    // fast Fx maps hash only that unpredictable digest. The full key remains
    // in each entry and Eq checks it, so a digest collision cannot merge CIEs;
    // an input cannot precompute chosen bucket collisions for the per-link key.
    let cie_key_hasher = std::collections::hash_map::RandomState::new();
    let mut canon: crate::common::fx_hash::FxHashMap<CieKey, (usize, usize, usize)> =
        crate::common::fx_hash::FxHashMap::default();
    let is_candidate = |obj_idx: usize,
                        sec_idx: usize,
                        sec: &crate::backend::linker_common::Elf64Section| {
        sec.name == ".eh_frame" && sec.flags & SHF_ALLOC != 0 && !dead.contains(&(obj_idx, sec_idx))
    };
    // The padding unit: the strictest input alignment, so every padded
    // section ends where the next one may start.  (Clamped: .eh_frame
    // fields are at most 8 bytes wide, and an absurd sh_addralign must not
    // turn into kilobytes of DW_CFA_nop.)
    let unit = objects
        .iter()
        .enumerate()
        .flat_map(|(o, obj)| {
            obj.sections
                .iter()
                .enumerate()
                .filter(move |&(s, sec)| is_candidate(o, s, sec))
                .map(|(_, sec)| sec.addralign)
        })
        .max()
        .unwrap_or(1)
        .clamp(1, 8) as usize;
    for (obj_idx, obj) in objects.iter_mut().enumerate() {
        let crate::backend::linker_common::Elf64Object {
            sections,
            symbols,
            section_data,
            relocations,
            ..
        } = obj;
        for sec_idx in 0..sections.len() {
            if !is_candidate(obj_idx, sec_idx, &sections[sec_idx]) {
                continue;
            }
            let Some(data) = section_data.get(sec_idx) else {
                continue;
            };
            let Some(records) = tiled_records(data) else {
                continue;
            };
            let relocs = relocations.get(sec_idx).map(Vec::as_slice).unwrap_or(&[]);
            let reloc_index = EhFrameRelocIndex::new(relocs);
            let key_of = |rec: &EhFrameRecord| -> CieKey {
                let mut relocations = Vec::new();
                reloc_index.for_each_in_range(rec.start, rec.end, |offset, r| {
                    let target = match symbols.get(r.sym_idx as usize) {
                        Some(sym) if sym.binding() != STB_LOCAL && !sym.name.is_empty() => {
                            CieRelocTarget::Global(sym.name.to_string())
                        }
                        _ => CieRelocTarget::Local(obj_idx, r.sym_idx),
                    };
                    relocations.push((offset - rec.start, r.rela_type, r.addend, target));
                });
                let bytes = data[rec.start..rec.end].to_vec();
                let randomized_hash =
                    std::hash::BuildHasher::hash_one(&cie_key_hasher, (&bytes, &relocations));
                CieKey {
                    bytes,
                    relocations,
                    randomized_hash,
                }
            };
            // Which CIEs already exist?  (Keys of this section's own CIEs are
            // registered after its compaction, at their final offsets; an
            // identical CIE later in the SAME section merges into the first.)
            let mut drop = vec![false; records.len()];
            let mut target_of: Vec<Option<(usize, usize, usize)>> = vec![None; records.len()];
            let mut local_first: crate::common::fx_hash::FxHashMap<CieKey, usize> =
                crate::common::fx_hash::FxHashMap::default();
            let mut keys: Vec<Option<CieKey>> = vec![None; records.len()];
            for (i, rec) in records.iter().enumerate() {
                if rec.is_fde {
                    continue;
                }
                let key = key_of(rec);
                if let Some(&t) = canon.get(&key) {
                    drop[i] = true;
                    target_of[i] = Some(t);
                } else if let Some(&first) = local_first.get(&key) {
                    drop[i] = true;
                    target_of[i] = Some((obj_idx, sec_idx, first)); // record index, fixed below
                } else {
                    local_first.insert(key.clone(), i);
                    keys[i] = Some(key);
                }
            }
            if !drop.iter().any(|&d| d) {
                for (i, key) in keys.into_iter().enumerate() {
                    if let Some(key) = key {
                        canon.insert(key, (obj_idx, sec_idx, records[i].start));
                    }
                }
                // Untouched but for the tail padding, if the section ends
                // with a record (not with a terminator of its own).
                if let Some(last) = records.last().filter(|r| r.end == data.len()) {
                    let mut buf = data.to_vec();
                    if pad_last_record(&mut buf, last.start, last.id_size, unit) {
                        result.padded += 1;
                        sections[sec_idx].size = buf.len() as u64;
                        section_data[sec_idx] =
                            crate::backend::linker_common::SectionData::owned(buf);
                    }
                }
                continue;
            }
            let mut compacted = compact_records(data, &records, &drop);
            // Same-section targets were record indices; make them offsets.
            for t in target_of.iter_mut().flatten() {
                if (t.0, t.1) == (obj_idx, sec_idx) {
                    t.2 = compacted.new_start[t.2];
                }
            }
            for (i, key) in keys.into_iter().enumerate() {
                if let Some(key) = key {
                    canon.insert(key, (obj_idx, sec_idx, compacted.new_start[i]));
                }
            }
            // FDEs of a merged CIE.
            for (i, rec) in records.iter().enumerate() {
                if !rec.is_fde || compacted.new_start[i] == usize::MAX {
                    continue;
                }
                let id = if rec.id_size == 8 {
                    read_u64_le(data, rec.id_offset)
                } else {
                    u64::from(read_u32_le(data, rec.id_offset))
                };
                let Some(cie_pos) = cie_pos_from_pointer(rec.id_offset, id) else {
                    continue;
                };
                let Some(cie) = cie_at(&records, cie_pos) else {
                    continue;
                };
                if let Some(target) = target_of[cie] {
                    result.redirects.push(CieRedirect {
                        obj: obj_idx,
                        sec: sec_idx,
                        field: compacted.new_start[i] + (rec.id_offset - rec.start),
                        width: rec.id_size,
                        target,
                    });
                }
            }
            result.merged += drop.iter().filter(|&&d| d).count();
            let mut buf = std::mem::take(&mut compacted.data);
            // Compaction keeps records only, so the last survivor ends the
            // section.
            if let Some(last) = (0..records.len())
                .rev()
                .find(|&i| compacted.new_start[i] != usize::MAX)
                && pad_last_record(
                    &mut buf,
                    compacted.new_start[last],
                    records[last].id_size,
                    unit,
                )
            {
                result.padded += 1;
            }
            let new_relocs = compacted.remap_relocations(&reloc_index);
            sections[sec_idx].size = buf.len() as u64;
            section_data[sec_idx] = crate::backend::linker_common::SectionData::owned(buf);
            if sec_idx < relocations.len() {
                relocations[sec_idx] = new_relocs;
            }
        }
    }
    result
}

/// Write the `CIE_pointer`s [`pack_eh_frame_sections`] left pending, from the
/// sections' places in the merged output (`section_map`: input section to
/// output section and offset).  A pointer must lead backwards within one
/// output section; anything else means the merge did not preserve input
/// order, which is an internal error rather than a reason to emit a broken
/// unwind table.
pub fn apply_cie_redirects(
    objects: &mut [crate::backend::linker_common::Elf64Object],
    section_map: &crate::common::fx_hash::FxHashMap<(usize, usize), (usize, u64)>,
    dedup: &EhFramePacking,
) -> Result<(), String> {
    let mut patched: crate::common::fx_hash::FxHashMap<(usize, usize), Vec<u8>> =
        crate::common::fx_hash::FxHashMap::default();
    for r in &dedup.redirects {
        let placement = |obj: usize, sec: usize| section_map.get(&(obj, sec)).copied();
        let (Some((fde_out, fde_base)), Some((cie_out, cie_base))) =
            (placement(r.obj, r.sec), placement(r.target.0, r.target.1))
        else {
            return Err("internal error: merged .eh_frame CIE of an unplaced section".into());
        };
        let fde_offset = u64::try_from(r.field)
            .map_err(|_| "internal error: merged .eh_frame FDE offset exceeds u64")?;
        let cie_offset = u64::try_from(r.target.2)
            .map_err(|_| "internal error: merged .eh_frame CIE offset exceeds u64")?;
        let field = fde_base
            .checked_add(fde_offset)
            .ok_or("internal error: merged .eh_frame FDE output offset overflows")?;
        let cie = cie_base
            .checked_add(cie_offset)
            .ok_or("internal error: merged .eh_frame CIE output offset overflows")?;
        if fde_out != cie_out || cie >= field {
            return Err(format!(
                "internal error: merged .eh_frame CIE at output offset {cie:#x} does not precede \
                 the FDE field at {field:#x}"
            ));
        }
        let value = field - cie;
        let section = objects
            .get(r.obj)
            .and_then(|object| object.section_data.get(r.sec))
            .ok_or("internal error: merged .eh_frame section for CIE redirect is missing")?;
        let buf = patched
            .entry((r.obj, r.sec))
            .or_insert_with(|| section.to_vec());
        let field_end = r
            .field
            .checked_add(r.width)
            .filter(|&end| end <= buf.len())
            .ok_or("internal error: merged .eh_frame CIE redirect field is out of bounds")?;
        match r.width {
            4 => {
                let v = u32::try_from(value)
                    .map_err(|_| format!("merged .eh_frame CIE pointer {value:#x} overflows"))?;
                buf[r.field..field_end].copy_from_slice(&v.to_le_bytes());
            }
            8 => buf[r.field..field_end].copy_from_slice(&value.to_le_bytes()),
            _ => return Err("internal error: invalid .eh_frame CIE pointer width".into()),
        }
    }
    for ((obj, sec), buf) in patched {
        let section = objects
            .get_mut(obj)
            .and_then(|object| object.section_data.get_mut(sec))
            .ok_or("internal error: merged .eh_frame section for CIE redirect is missing")?;
        *section = crate::backend::linker_common::SectionData::owned(buf);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal but *valid* .eh_frame: one CIE with the given FDE
    /// pointer encoding, followed by `n` FDEs that all point back to it.
    ///
    /// The CIE augmentation is `zR`, i.e. it carries an augmentation-data
    /// block whose single byte is the FDE encoding -- this is what
    /// `parse_cie_fde_encoding` has to recover, and it is the shape gcc and
    /// clang actually emit.
    fn synth_eh_frame(n: u32, fde_enc: u8) -> Vec<u8> {
        let mut out = Vec::new();

        // ---- CIE ----
        let mut cie = Vec::new();
        cie.extend_from_slice(&0u32.to_le_bytes()); // CIE_id == 0
        cie.push(1); // version
        cie.extend_from_slice(b"zR\0"); // augmentation
        cie.push(1); // code alignment (uleb)
        cie.push(0x78); // data alignment (sleb -8)
        cie.push(16); // return address register
        cie.push(1); // augmentation data length
        cie.push(fde_enc); // FDE pointer encoding
        while (cie.len() + 4) % 8 != 0 {
            cie.push(0); // DW_CFA_nop padding to 8-byte alignment
        }
        out.extend_from_slice(&(cie.len() as u32).to_le_bytes());
        out.extend_from_slice(&cie);

        // ---- FDEs ----
        for i in 0..n {
            let fde_start = out.len();
            let cie_ptr = (fde_start + 4) as u32; // distance back to CIE at 0
            let mut fde = Vec::new();
            fde.extend_from_slice(&cie_ptr.to_le_bytes());
            // initial_location, sdata4 pcrel: descending so we can also prove
            // the header table gets sorted.
            let loc = -((i as i32 + 1) * 0x100);
            fde.extend_from_slice(&loc.to_le_bytes());
            fde.extend_from_slice(&0x10u32.to_le_bytes()); // address_range
            fde.push(0); // augmentation data length
            while (fde.len() + 4) % 8 != 0 {
                fde.push(0);
            }
            out.extend_from_slice(&(fde.len() as u32).to_le_bytes());
            out.extend_from_slice(&fde);
        }
        out
    }

    const PCREL_SDATA4: u8 = 0x1b;
    const ABS_UDATA8: u8 = 0x04;
    const ABS_UDATA4: u8 = 0x03;

    /// Build many CIEs first, then reference them in reverse order from FDEs.
    /// The ordering forces a cache promotion while checking that each FDE
    /// still uses its own encoding. One malformed CIE is referenced twice so
    /// the negative (`None`) cache entry is exercised after promotion too.
    fn synth_many_cie_eh_frame(
        n: usize,
        base_vaddr: u64,
        malformed_cie: usize,
    ) -> (Vec<u8>, Vec<u64>) {
        let mut data = Vec::new();
        let mut cie_positions = Vec::with_capacity(n);
        let mut encodings = Vec::with_capacity(n);
        for i in 0..n {
            let encoding = match i % 3 {
                0 => PCREL_SDATA4,
                1 => ABS_UDATA8,
                _ => ABS_UDATA4,
            };
            let mut cie = synth_eh_frame(0, encoding);
            if i == malformed_cie {
                cie[8] = 5; // unsupported version, still structurally bounded
            }
            cie_positions.push(data.len());
            data.extend_from_slice(&cie);
            encodings.push(encoding);
        }

        let mut expected = Vec::with_capacity(n + 1);
        for i in (0..n).rev() {
            let copies = if i == malformed_cie { 2 } else { 1 };
            for copy in 0..copies {
                let fde_start = data.len();
                let id_offset = fde_start + 4;
                let cie_pointer = u32::try_from(id_offset - cie_positions[i]).unwrap();
                let target = 0x50_0000 + ((i * 2 + copy) as u64 * 0x20);
                let mut fde = Vec::new();
                fde.extend_from_slice(&cie_pointer.to_le_bytes());
                let iloc_offset = fde_start + 8;
                match encodings[i] {
                    PCREL_SDATA4 => {
                        let pc = base_vaddr + iloc_offset as u64;
                        let displacement = i32::try_from(i128::from(target) - i128::from(pc))
                            .expect("synthetic pcrel displacement fits sdata4");
                        fde.extend_from_slice(&displacement.to_le_bytes());
                    }
                    ABS_UDATA8 => fde.extend_from_slice(&target.to_le_bytes()),
                    ABS_UDATA4 => fde.extend_from_slice(
                        &u32::try_from(target)
                            .expect("synthetic absolute address fits udata4")
                            .to_le_bytes(),
                    ),
                    _ => unreachable!("synthetic encoding table is exhaustive"),
                }
                fde.extend_from_slice(&0x10u32.to_le_bytes()); // address range
                fde.push(0); // augmentation data length
                while (fde.len() + 4) % 8 != 0 {
                    fde.push(0);
                }
                data.extend_from_slice(&(fde.len() as u32).to_le_bytes());
                data.extend_from_slice(&fde);
                if i != malformed_cie {
                    expected.push(target);
                }
            }
        }
        expected.sort_unstable();
        (data, expected)
    }

    #[test]
    fn generated_x86_plt_fde_precedes_the_terminator_and_indexes_the_plt() {
        for is_64bit in [true, false] {
            let mut data = synth_eh_frame(1, PCREL_SDATA4);
            data.extend_from_slice(&0u32.to_le_bytes()); // input terminator
            let original_size = data.len();
            let reservation = x86_plt_fde_reservation_size(
                std::iter::once(data.as_slice()),
                original_size as u64,
                is_64bit,
            );
            assert_eq!(reservation, X86_PLT_EH_FRAME_SIZE);
            data.resize(original_size + reservation, 0);

            append_x86_plt_fde(&mut data, original_size, 0x2000, 0x1000, 0x30, is_64bit).unwrap();

            assert_eq!(count_eh_frame_fdes(&data), 2);
            let fdes = parse_eh_frame_fdes(&data, 0x2000, is_64bit);
            assert!(fdes.iter().any(|fde| fde.initial_location == 0x1000));
            assert_eq!(
                u32::from_le_bytes(data[data.len() - 4..].try_into().unwrap()),
                0,
                "the original terminator remains at the end"
            );
            let hdr = build_eh_frame_hdr(&data, 0x2000, 0x3000, is_64bit);
            assert_eq!(u32::from_le_bytes(hdr[8..12].try_into().unwrap()), 2);
        }
    }

    #[test]
    fn generated_x86_plt_fde_reuses_a_compatible_cie() {
        for is_64bit in [true, false] {
            // Real assemblers align CIE records to eight bytes. Extend the
            // canonical CIE with harmless nops to ensure matching is semantic
            // and does not depend on its exact padded record length.
            let mut data = x86_plt_cie_record(is_64bit);
            data.resize(data.len() + 4, 0);
            data[..4].copy_from_slice(&24u32.to_le_bytes());
            data.extend_from_slice(&0u32.to_le_bytes()); // input terminator
            let original_size = data.len();
            let reservation = x86_plt_fde_reservation_size(
                std::iter::once(data.as_slice()),
                original_size as u64,
                is_64bit,
            );
            assert_eq!(reservation, X86_PLT_FDE_SIZE);
            data.resize(original_size + reservation, 0);

            append_x86_plt_fde(&mut data, original_size, 0x2000, 0x1000, 0x30, is_64bit).unwrap();

            let records = scan_eh_frame_records(&data);
            assert_eq!(records.len(), 2, "keep one CIE and append one FDE");
            assert!(!records[0].is_fde);
            assert!(records[1].is_fde);
            assert_eq!(fde_cie_index(&data, &records, 1), Some(0));
            assert_eq!(count_eh_frame_fdes(&data), 1);
            assert!(
                parse_eh_frame_fdes(&data, 0x2000, is_64bit)
                    .iter()
                    .any(|fde| fde.initial_location == 0x1000)
            );
            assert_eq!(
                u32::from_le_bytes(data[data.len() - 4..].try_into().unwrap()),
                0,
                "the input terminator remains after the FDE"
            );
            let hdr = build_eh_frame_hdr(&data, 0x2000, 0x3000, is_64bit);
            assert_eq!(u32::from_le_bytes(hdr[8..12].try_into().unwrap()), 1);
        }
    }

    /// Two CIEs with *different* FDE encodings, each followed by its own FDEs.
    /// This is what a real link looks like after merging .eh_frame from several
    /// objects (crt files and C++ code disagree on encodings), and it is the
    /// only shape that can distinguish a correctly-keyed CIE cache from one
    /// that just returns whatever it cached first.
    fn synth_two_cie_eh_frame() -> (Vec<u8>, usize, usize) {
        let a = synth_eh_frame(3, PCREL_SDATA4);
        let b = synth_eh_frame(2, ABS_UDATA8);
        let mut out = a;
        // Re-point the second block's FDEs at its own CIE, which now starts at
        // `split` rather than 0.
        let mut fixed = b.clone();
        let mut pos = 0usize;
        while pos + 4 <= fixed.len() {
            let len =
                u32::from_le_bytes([fixed[pos], fixed[pos + 1], fixed[pos + 2], fixed[pos + 3]])
                    as usize;
            if len == 0 || pos + 4 + len > fixed.len() {
                break;
            }
            let id_off = pos + 4;
            let id = u32::from_le_bytes([
                fixed[id_off],
                fixed[id_off + 1],
                fixed[id_off + 2],
                fixed[id_off + 3],
            ]);
            if id != 0 {
                // CIE_pointer is (position of this field) - (CIE position);
                // both shift by `split`, so the value is unchanged. Nothing to
                // do -- but assert the invariant we are relying on.
                debug_assert!(id as usize <= id_off);
            }
            pos += 4 + len;
        }
        out.append(&mut fixed);
        (out, 3, 2)
    }

    /// Independently decode every FDE's initial_location by walking the
    /// section and, for each FDE, parsing *its own* CIE from scratch -- no
    /// caching. This is the reference the cached implementation must match.
    fn expected_locations(data: &[u8], base_vaddr: u64) -> Vec<u64> {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos + 4 <= data.len() {
            let len = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
                as usize;
            if len == 0 {
                pos += 4;
                continue;
            }
            if pos + 4 + len > data.len() {
                break;
            }
            let id_off = pos + 4;
            let id = u32::from_le_bytes([
                data[id_off],
                data[id_off + 1],
                data[id_off + 2],
                data[id_off + 3],
            ]);
            if id != 0 {
                let cie_pos = id_off - id as usize;
                let enc = parse_cie_fde_encoding(data, cie_pos, true)
                    .expect("reference CIE must be valid");
                let iloc_off = id_off + 4;
                if let Some(v) =
                    decode_eh_pointer(data, iloc_off, enc, base_vaddr + iloc_off as u64, true)
                {
                    out.push(v);
                }
            }
            pos += 4 + len;
        }
        out
    }

    /// A CIE cache keyed incorrectly (or not keyed at all) silently applies one
    /// CIE's FDE encoding to another CIE's FDEs, which decodes garbage
    /// addresses into the .eh_frame_hdr search table -- the unwinder then jumps
    /// to a wrong or invalid FDE. Mutation-checked: replacing the `cie_pos`
    /// lookup with "return the first cached entry" must fail this test.
    /// A CIE cache keyed incorrectly (or not keyed at all) silently applies one
    /// CIE's FDE encoding to another CIE's FDEs, which decodes garbage
    /// addresses into the .eh_frame_hdr search table -- the unwinder then jumps
    /// to a wrong or invalid FDE. Mutation-checked: replacing the `cie_pos`
    /// lookup with "return the first cached entry" must fail this test.
    #[test]
    fn distinct_cies_keep_distinct_encodings() {
        let (data, n_a, n_b) = synth_two_cie_eh_frame();
        let fdes = parse_eh_frame_fdes(&data, 0x400000, true);
        assert_eq!(fdes.len(), n_a + n_b, "expected FDEs from both CIE groups");

        // Pin the exact decoded values, not merely that they differ.
        //
        // The two groups use different encodings (pcrel sdata4 vs absolute
        // udata8). Asserting only "all locations are distinct" is too weak: a
        // cache that returns the wrong CIE's encoding still yields distinct
        // (but wrong) numbers, so such a test passes under mutation. Compare
        // against the values produced by decoding each group with *its own*
        // CIE, which is what the reference unwinder does.
        let got: Vec<u64> = fdes.iter().map(|f| f.initial_location).collect();

        // Group A: pcrel sdata4, so location = pc_of_field + signed_offset.
        // Group B: absolute udata8, read straight out of the section.
        // Recompute both independently of the parser under test.
        // `parse_eh_frame_fdes` returns the table already sorted by
        // initial_location (the header needs that for binary search), so sort
        // the independent reference before comparing.
        let mut expect = expected_locations(&data, 0x400000);
        expect.sort_unstable();
        assert_eq!(
            got, expect,
            "decoded FDE locations differ from an independent decode; a \
                    CIE's encoding was applied to another CIE's FDEs"
        );
    }

    /// `count_eh_frame_fdes` is used to size the .eh_frame_hdr *before* the
    /// FDEs are parsed. If it ever disagrees with `parse_eh_frame_fdes`, the
    /// header is either truncated (the unwinder reads past the section and
    /// crashes) or over-sized. Pin them together across a range of counts.
    #[test]
    fn count_matches_parse_for_many_fde_counts() {
        for n in [0u32, 1, 2, 7, 64, 300] {
            let data = synth_eh_frame(n, PCREL_SDATA4);
            assert_eq!(
                count_eh_frame_fdes(&data),
                n as usize,
                "count_eh_frame_fdes disagrees at n={n}"
            );
            let fdes = parse_eh_frame_fdes(&data, 0x400000, true);
            assert_eq!(
                fdes.len(),
                n as usize,
                "parse_eh_frame_fdes disagrees at n={n}"
            );
        }
    }

    /// The CIE-encoding memoisation must be transparent: caching the encoding
    /// per `cie_pos` may not change which FDEs are found or where they point.
    /// Many FDEs share one CIE here, which is exactly the case the cache
    /// optimises (it took `build_eh_frame_hdr` from 5.4% of a link to noise).
    #[test]
    fn shared_cie_memoisation_is_transparent() {
        let data = synth_eh_frame(200, PCREL_SDATA4);
        let fdes = parse_eh_frame_fdes(&data, 0x400000, true);
        assert_eq!(fdes.len(), 200);
        // Every FDE must have decoded a distinct, correctly-decoded location.
        let mut seen = std::collections::HashSet::new();
        for f in &fdes {
            assert!(
                seen.insert(f.initial_location),
                "duplicate initial_location 0x{:x}: the cache returned a \
                     stale encoding for some FDE",
                f.initial_location
            );
        }
    }

    #[test]
    fn cie_encoding_cache_promotes_once_and_retains_negative_hits() {
        let mut cache = CieEncodingCache::default();
        for i in 0..INLINE_CIE_CACHE_CAPACITY {
            let value = (i != 3).then_some(i as u8);
            cache.insert(i * 8, value);
            assert_eq!(cache.get(i * 8), Some(value));
        }
        assert!(cache.spill.is_none(), "the common case stays inline");

        cache.insert(INLINE_CIE_CACHE_CAPACITY * 8, Some(0x1b));
        assert!(cache.spill.is_some(), "the ninth CIE promotes to a map");
        for i in 0..INLINE_CIE_CACHE_CAPACITY {
            assert_eq!(cache.get(i * 8), Some((i != 3).then_some(i as u8)));
        }
        assert_eq!(cache.get(INLINE_CIE_CACHE_CAPACITY * 8), Some(Some(0x1b)));
        assert_eq!(cache.get(0xdead), None, "absent keys stay distinguishable");
    }

    #[test]
    fn many_distinct_cies_preserve_encodings_after_cache_promotion() {
        let base_vaddr = 0x400000;
        let (data, expected) = synth_many_cie_eh_frame(64, base_vaddr, 17);
        for is_64bit in [true, false] {
            let actual: Vec<_> = parse_eh_frame_fdes(&data, base_vaddr, is_64bit)
                .into_iter()
                .map(|fde| fde.initial_location)
                .collect();
            assert_eq!(actual, expected, "wrong FDE decode for is_64bit={is_64bit}");
        }
    }

    #[test]
    fn sdata4_relative_covers_signed_boundaries_without_u64_wraparound() {
        assert_eq!(sdata4_relative(0, 0), Some(0));
        assert_eq!(sdata4_relative(i32::MAX as u64, 0), Some(i32::MAX));
        assert_eq!(sdata4_relative((i32::MAX as u64) + 1, 0), None);
        assert_eq!(sdata4_relative(0, i32::MAX as u64), Some(-i32::MAX));
        assert_eq!(sdata4_relative(0, (i32::MAX as u64) + 1), Some(i32::MIN));
        assert_eq!(sdata4_relative(0, (i32::MAX as u64) + 2), None);
        assert_eq!(sdata4_relative(u64::MAX, u64::MAX - 1), Some(1));
        assert_eq!(sdata4_relative(u64::MAX - 1, u64::MAX), Some(-1));
        assert_eq!(sdata4_relative(0, u64::MAX), None);
    }

    /// The header's binary-search table is only usable if it is sorted by
    /// initial_location -- the unwinder does a binary search over it. The
    /// synthetic input above is deliberately emitted in *descending* order.
    #[test]
    fn header_table_is_sorted_by_initial_location() {
        let data = synth_eh_frame(16, PCREL_SDATA4);
        let hdr = build_eh_frame_hdr(&data, 0x400000, 0x3f0000, true);
        assert!(!hdr.is_empty());
        let count = i32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
        assert_eq!(count, 16, "fde_count in header");
        // Header must be exactly 12 + 8*count bytes; a short section makes the
        // unwinder read past the end (observed as a SIGSEGV in __gxx_personality_v0).
        assert_eq!(hdr.len(), 12 + 8 * 16, "header size must match fde_count");
        let mut prev = i32::MIN;
        for i in 0..count as usize {
            let off = 12 + i * 8;
            let loc = i32::from_le_bytes([hdr[off], hdr[off + 1], hdr[off + 2], hdr[off + 3]]);
            assert!(loc >= prev, "table not sorted at entry {i}: {loc} < {prev}");
            prev = loc;
        }
    }

    /// `scan_eh_frame_records` must classify CIE vs FDE and report the byte
    /// offset of every FDE's `initial_location` slot -- that offset is the
    /// only thing tying an unrelocated FDE to the function it describes.
    #[test]
    fn scan_classifies_records_and_finds_initial_location() {
        let data = synth_eh_frame(4, PCREL_SDATA4);
        let recs = scan_eh_frame_records(&data);
        assert_eq!(recs.len(), 5, "1 CIE + 4 FDEs");
        assert!(
            !recs[0].is_fde && recs[0].iloc_offset.is_none(),
            "first is the CIE"
        );
        assert_eq!(recs[0].start, 0);
        for r in &recs[1..] {
            assert!(r.is_fde, "rest are FDEs");
            let iloc = r.iloc_offset.expect("FDE has initial_location");
            assert!(iloc > r.start && iloc + 4 <= r.end, "iloc inside record");
            assert!(r.end <= data.len());
        }
        // Records must tile the section without gaps or overlaps.
        for w in recs.windows(2) {
            assert_eq!(w[0].end, w[1].start, "records are contiguous");
        }
        assert_eq!(recs.last().unwrap().end, data.len());
    }

    /// FDEs may point back past an intervening CIE (GNU as: `zR` function,
    /// `zPLR` function with a cleanup, `zR` function; lccc's assembler puts
    /// every CIE first).  Compaction must re-aim each FDE at the CIE its
    /// pointer names, not at the nearest preceding one.
    #[test]
    fn compact_eh_frame_keeps_each_fde_on_its_own_cie() {
        fn cie(aug: &[u8]) -> Vec<u8> {
            let mut body = vec![0, 0, 0, 0, 1];
            body.extend_from_slice(aug);
            body.extend_from_slice(&[0, 1, 0x78, 16, 1, 0x1b]);
            while (body.len() + 4) % 8 != 0 {
                body.push(0);
            }
            let mut r = (body.len() as u32).to_le_bytes().to_vec();
            r.extend(body);
            r
        }
        fn fde(at: usize, cie_at: usize, tag: u8) -> Vec<u8> {
            let ptr = (at + 4 - cie_at) as u32;
            let mut body = ptr.to_le_bytes().to_vec();
            body.extend_from_slice(&[0, 0, 0, 0, tag, 0, 0, 0, 0, 0, 0, 0]);
            let mut r = (body.len() as u32).to_le_bytes().to_vec();
            r.extend(body);
            r
        }
        let mut data = cie(b"zR");
        let cie_a = 0;
        let fde1 = data.len();
        data.extend(fde(fde1, cie_a, 1));
        let cie_b = data.len();
        data.extend(cie(b"zPLR"));
        let fde2 = data.len();
        data.extend(fde(fde2, cie_b, 2));
        let fde3 = data.len();
        data.extend(fde(fde3, cie_a, 3));

        let recs = scan_eh_frame_records(&data);
        assert_eq!(recs.len(), 5);
        let prune = [false, true, false, false, false];
        let c = compact_eh_frame(&data, &recs, &prune);
        let out = &c.data;
        let recs2 = scan_eh_frame_records(out);
        assert_eq!(recs2.len(), 4, "FDE 1 is gone");
        let cie_of = |r: &EhFrameRecord| {
            let v = u32::from_le_bytes(out[r.id_offset..r.id_offset + 4].try_into().unwrap());
            r.id_offset - v as usize
        };
        let (a, b) = (recs2[0].start, recs2[1].start);
        assert_eq!(cie_of(&recs2[2]), b, "FDE 2 -> zPLR CIE");
        assert_eq!(cie_of(&recs2[3]), a, "FDE 3 -> zR CIE, not the nearer zPLR");
        // Relocation offsets move with their records; offsets in the pruned
        // record are dropped.
        assert_eq!(c.map_offset(fde1 + 8), None);
        assert_eq!(c.map_offset(fde3 + 8), Some(recs2[3].start + 8));
        assert_eq!(c.map_offset(cie_b + 3), Some(b + 3));
    }

    /// The core `--gc-sections` invariant: an FDE for a collected function is
    /// dropped, its relocation with it, and every surviving FDE is untouched.
    #[test]
    fn prune_dead_fdes_drops_only_the_collected_fde() {
        use crate::backend::linker_common::{Elf64Object, Elf64Rela, Elf64Section, SectionData};
        use crate::common::fx_hash::FxHashSet;

        let eh = synth_eh_frame(3, PCREL_SDATA4);
        let recs = scan_eh_frame_records(&eh);
        // Sections of the synthetic object: 0 NULL, 1..=3 code, 4 .eh_frame.
        let mut sections = vec![Elf64Section {
            name_idx: 0,
            name: String::new(),
            sh_type: 0,
            flags: 0,
            addr: 0,
            offset: 0,
            size: 0,
            link: 0,
            info: 0,
            addralign: 0,
            entsize: 0,
        }];
        for i in 1..=4u32 {
            sections.push(Elf64Section {
                name_idx: 0,
                name: if i == 4 {
                    ".eh_frame".into()
                } else {
                    format!(".text.f{i}")
                },
                sh_type: if i == 4 { 1 } else { 1 }, // SHT_PROGBITS
                flags: if i == 4 { 0x2 } else { 0x6 },
                addr: 0,
                offset: 0,
                size: eh.len() as u64,
                link: 0,
                info: 0,
                addralign: 8,
                entsize: 0,
            });
        }
        // One relocation per FDE, aimed at its own code section, plus a
        // relocation on the CIE that must never be dropped.
        let relocs: Vec<Elf64Rela> = recs
            .iter()
            .enumerate()
            .map(|(i, r)| Elf64Rela {
                offset: r.iloc_offset.unwrap_or(r.start + 4) as u64,
                sym_idx: i as u32, // sym i has shndx i
                rela_type: 2,
                addend: 0,
            })
            .collect();
        let mut symbols = Vec::new();
        for i in 0..5u16 {
            symbols.push(crate::backend::linker_common::Elf64Symbol {
                name_idx: 0,
                name: format!("s{i}").into(),
                info: 0x10,
                other: 0,
                shndx: i,
                value: 0,
                size: 0,
            });
        }
        let before = count_eh_frame_fdes(&eh);
        assert_eq!(before, 3);
        let mut objects = vec![Elf64Object {
            sections,
            symbols,
            section_data: vec![
                SectionData::empty(),
                SectionData::owned(vec![0u8; 16]),
                SectionData::owned(vec![0u8; 16]),
                SectionData::owned(vec![0u8; 16]),
                SectionData::owned(eh.clone()),
            ],
            relocations: vec![Vec::new(), Vec::new(), Vec::new(), Vec::new(), relocs],
            source_name: "<test>".into(),
            e_flags: 0,
        }];

        // Collect `.text.f2` (section 2 -> FDE index 1).
        let mut dead: FxHashSet<(usize, usize)> = FxHashSet::default();
        dead.insert((0, 2));

        let dropped = prune_dead_fdes(&mut objects, &dead);
        assert_eq!(dropped, 1, "exactly one FDE pruned");

        let after = count_eh_frame_fdes(&objects[0].section_data[4]);
        assert_eq!(after, 2, "two FDEs remain");
        assert!(
            objects[0].section_data[4].len() < eh.len(),
            "pruning compacts: the section shrinks"
        );
        assert_eq!(
            objects[0].sections[4].size as usize,
            objects[0].section_data[4].len(),
            "header size must follow the compacted bytes"
        );
        // Every surviving FDE must still resolve its CIE, i.e. the relative
        // CIE_pointer was rewritten rather than left pointing at the old
        // offset.  `parse_eh_frame_fdes` returns an FDE only when its CIE
        // decodes, so a full count proves the fixup.
        assert_eq!(
            parse_eh_frame_fdes(&objects[0].section_data[4], 0x40_0000, true).len(),
            2,
            "both surviving FDEs still decode against their CIE"
        );
        // A compacted section must remain a single contiguous record stream
        // with no zero-length terminator before the end.
        let recs_after = scan_eh_frame_records(&objects[0].section_data[4]);
        assert_eq!(recs_after.len(), 3, "CIE + 2 FDEs, no gaps");
        for w in recs_after.windows(2) {
            assert_eq!(w[0].end, w[1].start);
        }
        // 4 records (1 CIE + 3 FDEs) -> 4 relocations, minus the one inside
        // the pruned FDE.  The CIE's own relocation must survive.
        assert_eq!(
            objects[0].relocations[4].len(),
            3,
            "only the pruned FDE's relocation is removed"
        );
        // The surviving FDEs must still decode, and the pruned one must not
        // appear in the header table.
        let hdr = build_eh_frame_hdr(&objects[0].section_data[4], 0x40_0000, 0x3f_0000, true);
        assert_eq!(
            i32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]),
            2,
            "header table lists only surviving FDEs"
        );
    }

    #[test]
    fn prune_dead_fdes_handles_unsorted_duplicate_relocations_stably() {
        use crate::backend::linker_common::{
            Elf64Object, Elf64Rela, Elf64Section, Elf64Symbol, SectionData,
        };
        use crate::common::fx_hash::FxHashSet;

        let eh = synth_eh_frame(2, PCREL_SDATA4);
        let records = scan_eh_frame_records(&eh);
        let fde1 = records[1].iloc_offset.unwrap() as u64;
        let fde2 = records[2].iloc_offset.unwrap() as u64;
        let sections = vec![
            Elf64Section {
                name_idx: 0,
                name: String::new(),
                sh_type: 0,
                flags: 0,
                addr: 0,
                offset: 0,
                size: 0,
                link: 0,
                info: 0,
                addralign: 0,
                entsize: 0,
            },
            Elf64Section {
                name_idx: 0,
                name: ".text.dead".into(),
                sh_type: 1,
                flags: 0x6,
                addr: 0,
                offset: 0,
                size: 1,
                link: 0,
                info: 0,
                addralign: 1,
                entsize: 0,
            },
            Elf64Section {
                name_idx: 0,
                name: ".text.live".into(),
                sh_type: 1,
                flags: 0x6,
                addr: 0,
                offset: 0,
                size: 1,
                link: 0,
                info: 0,
                addralign: 1,
                entsize: 0,
            },
            Elf64Section {
                name_idx: 0,
                name: ".eh_frame".into(),
                sh_type: 1,
                flags: 0x2,
                addr: 0,
                offset: 0,
                size: eh.len() as u64,
                link: 0,
                info: 0,
                addralign: 8,
                entsize: 0,
            },
        ];
        let symbol = |name: &str, shndx| Elf64Symbol {
            name_idx: 0,
            name: name.into(),
            info: 0x10,
            other: 0,
            shndx,
            value: 0,
            size: 0,
        };
        let reloc = |offset, sym_idx| Elf64Rela {
            offset,
            sym_idx,
            rela_type: 2,
            addend: 0,
        };
        let mut objects = vec![Elf64Object {
            sections,
            symbols: vec![symbol("dead", 1), symbol("live", 2)],
            section_data: vec![
                SectionData::empty(),
                SectionData::owned(vec![0xc3]),
                SectionData::owned(vec![0xc3]),
                SectionData::owned(eh),
            ],
            // Unsorted input, with two relocations at FDE 1's initial_location.
            // As with the old linear find, the first relocation decides liveness.
            relocations: vec![
                Vec::new(),
                Vec::new(),
                Vec::new(),
                vec![reloc(fde2, 1), reloc(fde1, 0), reloc(fde1, 1)],
            ],
            source_name: "<unsorted-relocs>".into(),
            e_flags: 0,
        }];
        let mut dead = FxHashSet::default();
        dead.insert((0, 1));

        assert_eq!(prune_dead_fdes(&mut objects, &dead), 1);
        let out_records = scan_eh_frame_records(&objects[0].section_data[3]);
        assert_eq!(out_records.len(), 2, "CIE plus the live FDE");
        assert!(out_records[1].is_fde);
        let out_relocs = &objects[0].relocations[3];
        assert_eq!(
            out_relocs.len(),
            1,
            "both relocations in the pruned FDE are removed"
        );
        assert_eq!(out_relocs[0].sym_idx, 1);
        assert_eq!(
            out_relocs[0].offset,
            out_records[1].iloc_offset.unwrap() as u64,
            "the live relocation follows its compacted FDE"
        );
    }

    /// An FDE with no relocation on `initial_location` (the shape an earlier
    /// `ld -r` leaves behind) cannot be proven dead, so it must survive.
    #[test]
    fn prune_dead_fdes_keeps_fdes_without_a_relocation() {
        use crate::backend::linker_common::{Elf64Object, Elf64Section, SectionData};
        use crate::common::fx_hash::FxHashSet;

        let eh = synth_eh_frame(2, PCREL_SDATA4);
        let mut dead: FxHashSet<(usize, usize)> = FxHashSet::default();
        dead.insert((0, 1));
        let mut objects = vec![Elf64Object {
            sections: vec![
                Elf64Section {
                    name_idx: 0,
                    name: ".eh_frame".into(),
                    sh_type: 1,
                    flags: 0x2,
                    addr: 0,
                    offset: 0,
                    size: eh.len() as u64,
                    link: 0,
                    info: 0,
                    addralign: 8,
                    entsize: 0,
                };
                1
            ],
            symbols: Vec::new(),
            section_data: vec![SectionData::owned(eh.clone())],
            relocations: vec![Vec::new()],
            source_name: "<test>".into(),
            e_flags: 0,
        }];
        assert_eq!(prune_dead_fdes(&mut objects, &dead), 0);
        assert_eq!(count_eh_frame_fdes(&objects[0].section_data[0]), 2);
    }

    /// A damaged CIE pointer must not turn a PC-relative FDE into an
    /// apparently valid *absolute* PC and poison the header's search table.
    #[test]
    fn invalid_cie_pointer_cannot_fabricate_a_header_entry() {
        let mut data = synth_eh_frame(1, PCREL_SDATA4);
        let id_off = scan_eh_frame_records(&data)[1].id_offset;
        data[id_off..id_off + 4].copy_from_slice(&1u32.to_le_bytes());
        assert!(parse_eh_frame_fdes(&data, 0x400000, true).is_empty());
        let hdr = build_eh_frame_hdr(&data, 0x400000, 0x3f0000, true);
        assert_eq!(&hdr[8..12], &0u32.to_le_bytes());
    }

    /// Extended lengths must be checked *before* converting/adding them.
    /// On 64-bit release builds this length wraps the end offset to 11:
    /// an FDE is counted even though its record is outside the input.
    #[test]
    fn oversized_extended_record_is_not_an_fde() {
        let mut data = vec![0u8; 32];
        data[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        data[4..12].copy_from_slice(&u64::MAX.to_le_bytes());
        data[12..20].copy_from_slice(&1u64.to_le_bytes());
        assert_eq!(count_eh_frame_fdes(&data), 0);
        assert!(scan_eh_frame_records(&data).is_empty());
        assert!(parse_eh_frame_fdes(&data, 0x400000, true).is_empty());
    }

    /// Long or truncated LEBs from an object must not panic the linker or
    /// be interpreted as a truncated, apparently valid pointer/length.
    #[test]
    fn malformed_leb_does_not_panic() {
        for data in [vec![0x80; 11], vec![0xff; 10], vec![0x80; 1]] {
            assert_eq!(read_uleb128(&data, 0), None);
            assert_eq!(read_sleb128(&data, 0), None);
        }
        let mut unsigned_max = vec![0xff; 9];
        unsigned_max.push(1);
        assert_eq!(read_uleb128(&unsigned_max, 0), Some((u64::MAX, 10)));
        let mut signed_min = vec![0x80; 9];
        signed_min.push(0x7f);
        assert_eq!(read_sleb128(&signed_min, 0), Some((i64::MIN, 10)));
        assert_eq!(read_uleb128(&[0xff; 9], 0), None);
        assert_eq!(read_sleb128(&[0xff; 9], 0), None);
    }

    /// Build a DWARF v4 CIE/FDE pair.  Version 4 has two fields that v1/v3
    /// do not: address_size and segment_selector_size.  The parser must skip
    /// them before reading the alignment factors and the `zR` augmentation
    /// payload.
    fn synth_dwarf4_eh_frame(fde_enc: u8) -> Vec<u8> {
        let mut data = Vec::new();
        let mut cie = Vec::new();
        cie.extend_from_slice(&0u32.to_le_bytes()); // CIE id
        cie.push(4); // DWARF v4
        cie.extend_from_slice(b"zR\0");
        cie.push(8); // address_size for an ELF64 output
        cie.push(0); // segment_selector_size
        cie.push(1); // code alignment factor
        cie.push(0x78); // data alignment factor (-8)
        cie.push(16); // return-address register (ULEB128)
        cie.push(1); // augmentation data length
        cie.push(fde_enc);
        while (cie.len() + 4) % 8 != 0 {
            cie.push(0); // DW_CFA_nop padding
        }
        data.extend_from_slice(&(cie.len() as u32).to_le_bytes());
        data.extend_from_slice(&cie);

        let fde_start = data.len();
        let mut fde = Vec::new();
        fde.extend_from_slice(&((fde_start + 4) as u32).to_le_bytes());
        fde.extend_from_slice(&0x100i32.to_le_bytes()); // pcrel initial_location
        fde.extend_from_slice(&0x20u32.to_le_bytes()); // address_range
        fde.push(0); // z augmentation data length
        while (fde.len() + 4) % 8 != 0 {
            fde.push(0);
        }
        data.extend_from_slice(&(fde.len() as u32).to_le_bytes());
        data.extend_from_slice(&fde);
        data
    }

    #[test]
    fn pointer_decoding_preserves_unsigned_addresses_and_rejects_unsupported_bases() {
        // A 32-bit absolute pointer with bit 31 set is still an address, not
        // a negative signed displacement.
        assert_eq!(
            decode_eh_pointer(&0x8000_0000u32.to_le_bytes(), 0, 0x00, 0, false),
            Some(0x8000_0000)
        );
        // Likewise, udata8 is allowed to use the high half of the address
        // space; it must not pass through i64 and wrap.
        assert_eq!(
            decode_eh_pointer(&u64::MAX.to_le_bytes(), 0, 0x04, 0, true),
            Some(u64::MAX)
        );
        // Signed PC-relative offsets are applied without signed-overflow
        // traps, even when the PC is in the high canonical address range.
        assert_eq!(
            decode_eh_pointer(
                &(-0x100i32).to_le_bytes(),
                0,
                PCREL_SDATA4,
                0xffff_ffff_ffff_1000,
                true
            ),
            Some(0xffff_ffff_ffff_0f00)
        );
        // No text/data base is available to this section-only decoder.
        assert_eq!(
            decode_eh_pointer(&0u32.to_le_bytes(), 0, 0x3b, 0x400000, true),
            None
        );
        // Indirect encodings need a relocated image dereference and therefore
        // cannot be decoded from the section byte slice alone.
        assert_eq!(
            decode_eh_pointer(&0u32.to_le_bytes(), 0, 0x9b, 0x400000, true),
            None
        );

        // The fixed-width header fields must reject an unrepresentable
        // displacement rather than truncating it modulo 2^32.
        let data = synth_eh_frame(1, PCREL_SDATA4);
        assert!(build_eh_frame_hdr(&data, 0, 0x1_0000_0000, true).is_empty());
    }

    #[test]
    fn dwarf4_cie_skips_address_and_segment_sizes() {
        let data = synth_dwarf4_eh_frame(PCREL_SDATA4);
        assert_eq!(count_eh_frame_fdes(&data), 1);
        let fdes = parse_eh_frame_fdes(&data, 0x400000, true);
        assert_eq!(fdes.len(), 1);
        let fde_start = scan_eh_frame_records(&data)[1].start;
        let iloc = 0x400000 + (fde_start + 8) as u64 + 0x100;
        assert_eq!(fdes[0].initial_location, iloc);

        // A truncated v4 prefix and an unsupported DWARF version must fail
        // closed instead of borrowing the following record's bytes.
        let mut truncated = data.clone();
        let cie_len = u32::from_le_bytes(truncated[..4].try_into().unwrap()) as usize;
        truncated.truncate(4 + cie_len - 1);
        assert!(parse_eh_frame_fdes(&truncated, 0x400000, true).is_empty());
        let mut unknown = data;
        unknown[8] = 5; // version byte: length(4) + CIE id(4)
        assert!(parse_eh_frame_fdes(&unknown, 0x400000, true).is_empty());
    }

    #[test]
    fn extended_cie_fde_uses_its_own_encoding() {
        // DWARF64 .eh_frame, CIE v1 with zR augmentation and pcrel/sdata4.
        // Both structural scan and relocated decode must agree on the FDE.
        let mut data = Vec::new();
        let cie = [
            0u8, 0, 0, 0, 0, 0, 0, 0, // 8-byte CIE id
            1, b'z', b'R', 0, 1, 0x78, 16, 1, 0x1b,
        ];
        data.extend(u32::MAX.to_le_bytes());
        data.extend((cie.len() as u64).to_le_bytes());
        data.extend(cie);
        let fde_start = data.len();
        data.extend(u32::MAX.to_le_bytes());
        data.extend(16u64.to_le_bytes()); // 8-byte CIE pointer + 4 + 4
        data.extend(((fde_start + 12) as u64).to_le_bytes());
        data.extend(0x100i32.to_le_bytes()); // PC-relative initial location
        data.extend(4u32.to_le_bytes());
        assert_eq!(count_eh_frame_fdes(&data), 1);
        let records = scan_eh_frame_records(&data);
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].iloc_offset, Some(fde_start + 20));
        for is_64bit in [true, false] {
            let fdes = parse_eh_frame_fdes(&data, 0x400000, is_64bit);
            assert_eq!(fdes.len(), 1);
            assert_eq!(
                fdes[0].initial_location,
                0x400000 + fde_start as u64 + 20 + 0x100
            );
        }
        // Truncate inside the FDE's location: it must not borrow bytes from
        // a later record even if the input slice contains them.
        let short = &data[..fde_start + 12];
        assert_eq!(count_eh_frame_fdes(short), 0);
        assert!(parse_eh_frame_fdes(short, 0x400000, true).is_empty());
    }

    #[test]
    fn frame_virtual_address_overflow_is_not_wrapped() {
        let data = synth_eh_frame(1, PCREL_SDATA4);
        let fde = scan_eh_frame_records(&data)
            .into_iter()
            .find(|record| record.is_fde)
            .unwrap();
        // The FDE record address itself is representable, but the PC-relative
        // field address is not. The decoder must omit it rather than panic in
        // debug builds or wrap into an unrelated search-table entry in release.
        let base_vaddr = u64::MAX - u64::try_from(fde.start).unwrap();
        assert!(parse_eh_frame_fdes(&data, base_vaddr, true).is_empty());
        let hdr = build_eh_frame_hdr(&data, base_vaddr, base_vaddr - 4, true);
        assert_eq!(hdr.len(), 12);
        assert_eq!(u32::from_le_bytes(hdr[8..12].try_into().unwrap()), 0);
    }

    /// Deterministic length/pointer fuzzing of the three independent EH
    /// walkers.  An invalid record cannot cause a backwards scan, fabricate
    /// an FDE, index another record, or trap on an oversized LEB.
    #[test]
    fn arbitrary_records_do_not_escape_their_bounds() {
        let mut seed = 0x9e3779b97f4a7c15u64;
        for case in 0..2048 {
            let n = case % 113;
            let mut data = vec![0; n];
            for byte in &mut data {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                *byte = seed as u8;
            }
            if case % 4 == 0 && n >= 12 {
                data[..4].copy_from_slice(&u32::MAX.to_le_bytes());
                data[4..12].copy_from_slice(&seed.to_le_bytes());
            }
            let records = scan_eh_frame_records(&data);
            assert_eq!(
                count_eh_frame_fdes(&data),
                records.iter().filter(|r| r.is_fde).count(),
                "case {case}"
            );
            let mut prev_end = 0;
            for r in records {
                assert!(r.start >= prev_end && r.end > r.start && r.end <= n);
                assert!(r.id_offset + r.id_size <= r.end);
                prev_end = r.end;
            }
            for is_64bit in [true, false] {
                let _ = build_eh_frame_hdr(&data, 0x400000, 0x3f0000, is_64bit);
            }
        }
    }

    /// Malformed input must terminate, not hang or panic. The zero-length and
    /// truncated cases are what a fuzzer hits first.
    #[test]
    fn malformed_input_terminates_without_panic() {
        for data in [
            vec![],
            vec![0u8; 3],                 // shorter than a length field
            vec![0xff, 0xff, 0xff, 0xff], // extended length, truncated
            vec![0x10, 0, 0, 0],          // length past end of buffer
            vec![0u8; 64],                // all zero terminators
        ] {
            let _ = count_eh_frame_fdes(&data);
            let _ = parse_eh_frame_fdes(&data, 0x400000, true);
            let _ = build_eh_frame_hdr(&data, 0x400000, 0x3f0000, true);
        }
    }

    /// A std-format record shorter than its own `CIE_id` field (length 1..3)
    /// is malformed: the id read would land in the *next* record's bytes
    /// and compaction's FDE rewrite would clobber them. The scan must stop
    /// instead of emitting a record it does not own.
    #[test]
    fn scan_rejects_std_record_shorter_than_cie_id() {
        for len in [1u32, 2, 3] {
            let mut data = len.to_le_bytes().to_vec();
            data.extend_from_slice(&[0xAA; 16]);
            let recs = scan_eh_frame_records(&data);
            assert!(
                recs.is_empty(),
                "length-{len} record must terminate the scan"
            );
            assert_eq!(count_eh_frame_fdes(&data), 0, "length-{len} count");
        }
    }

    /// An extended-format record narrower than its 8-byte `CIE_id` reads
    /// and rewrites past its own end. Same law as the std form.
    #[test]
    fn scan_rejects_extended_record_shorter_than_cie_id() {
        for len in [0u64, 1, 4, 7] {
            let mut data = 0xFFFF_FFFFu32.to_le_bytes().to_vec();
            data.extend_from_slice(&len.to_le_bytes());
            data.extend_from_slice(&[0xBB; 16]);
            let recs = scan_eh_frame_records(&data);
            assert!(recs.is_empty(), "extended length-{len} must stop the scan");
            assert_eq!(count_eh_frame_fdes(&data), 0);
        }
    }

    /// A hostile `0xFFFFFFFFFFFFFFFF` extended length must not panic the
    /// linker (debug addition overflow) nor wrap into an out-of-bounds
    /// read (release). `.eh_frame` comes from arbitrary object files.
    #[test]
    fn scan_rejects_huge_extended_length_without_panic() {
        let mut data = 0xFFFF_FFFFu32.to_le_bytes().to_vec();
        data.extend_from_slice(&u64::MAX.to_le_bytes());
        data.extend_from_slice(&[0xCC; 32]);
        assert!(scan_eh_frame_records(&data).is_empty());
        assert_eq!(count_eh_frame_fdes(&data), 0);
        // `build_eh_frame_hdr` walks the same bytes during layout: a
        // header with an empty table, not a panic.
        let hdr = build_eh_frame_hdr(&data, 0x400000, 0x3f0000, true);
        assert_eq!(hdr.len(), 12);
        assert_eq!(i32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]), 0);
    }

    /// Truncated input (length past the section end) terminates every walk.
    #[test]
    fn scan_rejects_truncated_record() {
        let mut data = 64u32.to_le_bytes().to_vec();
        data.extend_from_slice(&[0xDD; 8]);
        assert!(scan_eh_frame_records(&data).is_empty());
        assert_eq!(count_eh_frame_fdes(&data), 0);
    }

    /// An FDE whose `CIE_pointer` aims *forward* at a later CIE is
    /// malformed (DWARF pointers always run backwards), but it must not
    /// crash compaction: `field_pos - new_start[cie]` underflows. The
    /// rewrite is skipped and the copied bytes are left untouched.
    ///
    /// The pointer needs its 8-byte form to reach the subtraction: a
    /// 32-bit forward pointer wraps `cie_pos` into unmapped `u64` space
    /// and takes the dangling-pointer exit first. A pruned FDE between
    /// the two records makes the test non-vacuous in release builds too
    /// (without the guard the rebased pointer differs from the input;
    /// with it the input bytes survive verbatim).
    #[test]
    fn compact_skips_fde_aimed_at_later_cie() {
        // Extended FDE at 0: body 24 bytes, 8-byte CIE_pointer forward
        // past the dead FDE to the CIE at 52.
        let ptr = 12u64.wrapping_sub(52);
        let mut data = 0xFFFF_FFFFu32.to_le_bytes().to_vec();
        data.extend_from_slice(&24u64.to_le_bytes());
        data.extend_from_slice(&ptr.to_le_bytes());
        data.extend_from_slice(&[0x11; 16]);
        // Dead std FDE at 36 (pruned): length 12, dangling id.
        assert_eq!(data.len(), 36);
        data.extend_from_slice(&12u32.to_le_bytes());
        data.extend_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&[0x33; 8]);
        // CIE at 52: length 8, CIE_id 0.
        assert_eq!(data.len(), 52);
        data.extend_from_slice(&8u32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&[0x22; 4]);

        let recs = scan_eh_frame_records(&data);
        assert_eq!(recs.len(), 3);
        assert!(recs[0].is_fde && recs[1].is_fde && !recs[2].is_fde);
        let prune = [false, true, false];
        let c = compact_eh_frame(&data, &recs, &prune);
        // The forward pointer survives byte-identical (no wild rewrite),
        // and the surviving records compact around the pruned one.
        assert_eq!(&c.data[..36], &data[..36]);
        assert_eq!(
            u64::from_le_bytes(c.data[12..20].try_into().unwrap()),
            ptr,
            "forward CIE_pointer left untouched"
        );
        assert_eq!(&c.data[36..48], &data[52..64]);
    }

    /// An object whose `.eh_frame` (section 1) is `data`, with one PC32
    /// relocation per FDE `initial_location` against `.text` (section 2)
    /// and, in `cie_relocs`, relocations inside the CIE against the named
    /// global (a personality pointer).
    fn eh_object(
        data: Vec<u8>,
        cie_reloc_target: Option<&str>,
    ) -> crate::backend::linker_common::Elf64Object {
        use crate::backend::linker_common::{Elf64Rela, Elf64Section, Elf64Symbol, SectionData};
        let sec = |name: &str, size: u64| Elf64Section {
            name_idx: 0,
            name: name.to_string(),
            sh_type: 1,
            flags: crate::backend::elf::SHF_ALLOC,
            addr: 0,
            offset: 0,
            size,
            link: 0,
            info: 0,
            addralign: 8,
            entsize: 0,
        };
        let mut relocs: Vec<Elf64Rela> = scan_eh_frame_records(&data)
            .iter()
            .filter_map(|r| r.iloc_offset)
            .map(|off| Elf64Rela {
                offset: off as u64,
                sym_idx: 1,
                rela_type: 2,
                addend: 0,
            })
            .collect();
        if cie_reloc_target.is_some() {
            relocs.push(Elf64Rela {
                offset: 12,
                sym_idx: 2,
                rela_type: 2,
                addend: 0,
            });
            relocs.sort_by_key(|r| r.offset);
        }
        let sym = |name: &str, info: u8, shndx: u16| Elf64Symbol {
            name_idx: 0,
            name: name.into(),
            info,
            other: 0,
            shndx,
            value: 0,
            size: 0,
        };
        crate::backend::linker_common::Elf64Object {
            sections: vec![
                sec("", 0),
                sec(".eh_frame", data.len() as u64),
                sec(".text", 64),
            ],
            symbols: vec![
                sym("", 0, 0),
                sym("", crate::backend::elf::STT_SECTION, 2),
                sym(cie_reloc_target.unwrap_or("unused"), 0x10, 0),
            ],
            section_data: vec![
                SectionData::owned(Vec::new()),
                SectionData::owned(data),
                SectionData::owned(vec![0; 64]),
            ],
            relocations: vec![Vec::new(), relocs, Vec::new()],
            source_name: "t.o".into(),
            e_flags: 0,
        }
    }

    /// Lay `.eh_frame` of every object out back to back (as the merge
    /// does), apply the redirects and return the concatenation.
    fn merged_eh_frame(
        objs: &mut [crate::backend::linker_common::Elf64Object],
        d: &EhFramePacking,
    ) -> Vec<u8> {
        let mut map = crate::common::fx_hash::FxHashMap::default();
        let mut off = 0u64;
        for (i, o) in objs.iter().enumerate() {
            map.insert((i, 1), (0usize, off));
            off += o.sections[1].size;
        }
        apply_cie_redirects(objs, &map, d).expect("redirects apply");
        objs.iter()
            .flat_map(|o| o.section_data[1].to_vec())
            .collect()
    }

    /// Every FDE's `CIE_pointer` must land on a CIE of the merged data.
    fn fde_cies(data: &[u8]) -> Vec<usize> {
        let recs = scan_eh_frame_records(data);
        recs.iter()
            .filter(|r| r.is_fde)
            .map(|r| {
                let cie = r.id_offset - read_u32_le(data, r.id_offset) as usize;
                assert!(
                    cie_at(&recs, cie).is_some(),
                    "FDE at {} aims at {cie}, not a CIE",
                    r.start
                );
                cie
            })
            .collect()
    }

    #[test]
    fn eh_frame_relocation_ranges_are_exact_and_stable() {
        use crate::backend::linker_common::Elf64Rela;

        let reloc = |offset, sym_idx| Elf64Rela {
            offset,
            sym_idx,
            rela_type: 2,
            addend: 0,
        };
        let unsorted = [
            reloc(20, 5),
            reloc(8, 2),
            reloc(16, 3),
            reloc(8, 4),
            reloc(7, 1),
        ];
        let index = EhFrameRelocIndex::new(&unsorted);
        assert!(
            index.by_offset.is_some(),
            "unsorted relocations need one index"
        );
        assert_eq!(index.first_at(8).map(|r| r.sym_idx), Some(2));
        assert_eq!(index.first_at(9).map(|r| r.sym_idx), None);
        let mut got = Vec::new();
        index.for_each_in_range(8, 17, |offset, r| got.push((offset, r.sym_idx)));
        assert_eq!(got, [(8, 2), (8, 4), (16, 3)]);

        let sorted = [
            reloc(7, 1),
            reloc(8, 2),
            reloc(8, 4),
            reloc(16, 3),
            reloc(20, 5),
        ];
        let index = EhFrameRelocIndex::new(&sorted);
        assert!(
            index.by_offset.is_none(),
            "sorted assembler output stays borrowed"
        );
        assert_eq!(index.first_at(8).map(|r| r.sym_idx), Some(2));
        assert_eq!(index.first_at(9).map(|r| r.sym_idx), None);
        let mut got = Vec::new();
        index.for_each_in_range(8, 17, |offset, r| got.push((offset, r.sym_idx)));
        assert_eq!(got, [(8, 2), (8, 4), (16, 3)]);
        let mut boundary_count = 0;
        index.for_each_in_range(17, 17, |_, _| boundary_count += 1);
        assert_eq!(boundary_count, 0, "empty ranges do not visit relocations");
    }

    #[test]
    fn compacted_relocation_remap_matches_stable_reference_for_sorted_and_unsorted_input() {
        use crate::backend::linker_common::Elf64Rela;

        let reloc = |offset, sym_idx| Elf64Rela {
            offset,
            sym_idx,
            rela_type: 2,
            addend: 0,
        };
        let mut data = synth_eh_frame(3, PCREL_SDATA4);
        let original_records = scan_eh_frame_records(&data);
        let gap_start = original_records[2].end;
        data.splice(gap_start..gap_start, 0u32.to_le_bytes());
        let records = scan_eh_frame_records(&data);
        assert_eq!(records.len(), 4);
        let mut prune = vec![false; records.len()];
        prune[2] = true;
        let compacted = compact_eh_frame(&data, &records, &prune);

        let fde1 = records[1].iloc_offset.unwrap() as u64;
        let fde2 = records[2].iloc_offset.unwrap() as u64; // pruned
        let gap = (records[3].start - 1) as u64; // after the pruned FDE
        let fde3 = records[3].iloc_offset.unwrap() as u64;
        assert!(
            compacted.map_offset(gap as usize).unwrap()
                > compacted.map_offset(fde3 as usize).unwrap(),
            "preserving a malformed gap can make the remapped sequence decrease"
        );
        let mut sorted = vec![
            reloc(8, 1),
            reloc(fde1, 2),
            reloc(fde1, 3), // duplicate offsets retain their input order
            reloc(gap, 4),  // malformed gap offsets remain unchanged
            reloc(fde2, 5),
            reloc(fde3, 6),
            reloc(data.len() as u64 + 7, 7),
            reloc(u64::MAX, 8),
        ];
        sorted.sort_by_key(|r| r.offset);

        let reference = |input: &[Elf64Rela]| {
            let mut expected: Vec<_> = input
                .iter()
                .filter_map(|r| {
                    let mut copy = r.clone();
                    if let Ok(offset) = usize::try_from(r.offset) {
                        let offset = compacted.map_offset(offset)?;
                        copy.offset = u64::try_from(offset).unwrap();
                    }
                    Some(copy)
                })
                .collect();
            expected.sort_by_key(|r| r.offset);
            expected
        };

        let fields = |relocs: &[Elf64Rela]| {
            relocs
                .iter()
                .map(|r| (r.offset, r.sym_idx, r.rela_type, r.addend))
                .collect::<Vec<_>>()
        };
        let sorted_index = EhFrameRelocIndex::new(&sorted);
        assert!(sorted_index.by_offset.is_none());
        let got = compacted.remap_relocations(&sorted_index);
        assert_eq!(fields(&got), fields(&reference(&sorted)));
        assert!(got.windows(2).all(|pair| pair[0].offset <= pair[1].offset));
        assert!(
            got.iter().all(|r| r.sym_idx != 5),
            "pruned FDE relocation survived"
        );
        assert_eq!(
            got.last().unwrap().offset,
            u64::MAX,
            "wide offsets are preserved"
        );

        let unsorted: Vec<_> = sorted.iter().rev().cloned().collect();
        let unsorted_index = EhFrameRelocIndex::new(&unsorted);
        assert!(unsorted_index.by_offset.is_some());
        let expected = reference(&unsorted);
        let got = compacted.remap_relocations(&unsorted_index);
        assert_eq!(
            fields(&got),
            fields(&expected),
            "unsorted input preserves stable tie order"
        );
        assert!(got.windows(2).all(|pair| pair[0].offset <= pair[1].offset));
    }

    /// Differential fuzzing of the relocation remap. Both the sorted single-pass
    /// walk and the indexed unsorted path must equal the definitional reference
    /// (map each offset through the record table, drop pruned sites, then
    /// stable-sort) for random relocation sets that mix record boundaries,
    /// duplicates, malformed gaps, and wide or out-of-section offsets. Each
    /// relocation carries a unique `sym_idx`, so any tie-order change is visible.
    #[test]
    fn remap_relocations_random_differential_matches_reference() {
        use crate::backend::linker_common::Elf64Rela;

        let mut data = synth_eh_frame(3, PCREL_SDATA4);
        let original_records = scan_eh_frame_records(&data);
        let gap_start = original_records[2].end;
        data.splice(gap_start..gap_start, 0u32.to_le_bytes());
        let records = scan_eh_frame_records(&data);
        let mut prune = vec![false; records.len()];
        prune[2] = true;
        let compacted = compact_eh_frame(&data, &records, &prune);

        let len = data.len() as u64;
        let mut pool = vec![0, 1, 7, 8, len - 1, len, len + 1, u64::MAX, u64::MAX - 1];
        for r in &records {
            for bound in [r.start, r.end] {
                let bound = bound as u64;
                pool.extend([bound.saturating_sub(1), bound, bound + 1]);
            }
            if let Some(iloc) = r.iloc_offset {
                let iloc = iloc as u64;
                pool.extend([iloc.saturating_sub(1), iloc, iloc + 1]);
            }
        }

        let reference = |input: &[Elf64Rela]| -> Vec<Elf64Rela> {
            let mut out: Vec<_> = input
                .iter()
                .filter_map(|r| {
                    let mut copy = r.clone();
                    if let Ok(offset) = usize::try_from(r.offset) {
                        let mapped = compacted.map_offset(offset)?;
                        copy.offset = mapped as u64;
                    }
                    Some(copy)
                })
                .collect();
            out.sort_by_key(|r| r.offset);
            out
        };
        let fields = |relocs: &[Elf64Rela]| {
            relocs
                .iter()
                .map(|r| (r.offset, r.sym_idx, r.rela_type, r.addend))
                .collect::<Vec<_>>()
        };

        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for case in 0..4096u32 {
            let count = (next() % 40) as usize;
            let mut relocs: Vec<Elf64Rela> = (0..count)
                .map(|i| {
                    let base = if next() % 4 == 0 {
                        next()
                    } else {
                        pool[(next() % pool.len() as u64) as usize]
                    };
                    Elf64Rela {
                        offset: base.wrapping_add(next() % 3),
                        sym_idx: i as u32 + 1,
                        rela_type: 2,
                        addend: next() as i64,
                    }
                })
                .collect();
            if case % 2 == 0 {
                relocs.sort_by_key(|r| r.offset);
            }
            let is_sorted = relocs.windows(2).all(|p| p[0].offset <= p[1].offset);
            let index = EhFrameRelocIndex::new(&relocs);
            assert_eq!(
                index.by_offset.is_none(),
                is_sorted,
                "case {case}: the sorted fast path must be taken exactly for sorted input"
            );
            let got = compacted.remap_relocations(&index);
            assert_eq!(
                fields(&got),
                fields(&reference(&relocs)),
                "case {case}: remap diverged from the reference"
            );
        }
    }

    /// One CIE of `variant` (four distinct shapes), padded to 8 bytes. Every
    /// object emits byte-identical copies of a variant, so the packer must
    /// merge them to exactly one record per variant in use.
    fn rt_cie(variant: u8) -> Vec<u8> {
        let mut rec = vec![0u8; 4]; // length, patched below
        rec.extend_from_slice(&0u32.to_le_bytes()); // CIE_id
        rec.push(1); // version
        rec.extend_from_slice(b"zR\0");
        rec.push(1 + variant); // code alignment distinguishes the variants
        rec.push(0x78); // data alignment -8
        rec.push(16); // return address register
        rec.push(1); // augmentation data length
        rec.push(0x1b); // pcrel|sdata4 FDE pointer encoding
        while rec.len() % 8 != 0 {
            rec.push(0);
        }
        let len = (rec.len() - 4) as u32;
        rec[..4].copy_from_slice(&len.to_le_bytes());
        rec
    }

    /// Randomized round-trip through the real packing pipeline (pack, then
    /// CIE redirects). Every object mixes CIEs and pcrel FDEs, with CIEs
    /// interleaved before later FDEs that point back past them. Checked after
    /// the merge:
    ///   * the output holds exactly one CIE record per distinct variant used;
    ///   * every FDE is present once, with its pc field, address range and
    ///     augmentation unchanged, and its CIE pointer resolves to that variant;
    ///   * every relocation still sits on the initial_location of its FDE.
    #[test]
    fn pack_randomized_round_trip_preserves_every_fde() {
        use crate::backend::linker_common::Elf64Rela;

        let trim = |bytes: &[u8]| -> Vec<u8> {
            let keep = bytes.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
            bytes[..keep].to_vec()
        };
        let mut seed = 0x6a09_e667_f3bc_c908u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        for case in 0..512u32 {
            // (object, FDE symbol id, CIE variant, pc field value, address range)
            let mut wants: Vec<(usize, u32, u8, i32, u32)> = Vec::new();
            let mut objects = Vec::new();
            let mut next_sym = 1u32;
            let object_count = 1 + (next() % 4) as usize;
            for obj in 0..object_count {
                let mut data = Vec::new();
                let mut relocs = Vec::new();
                let mut cie_pos: [Option<usize>; 4] = [None; 4];
                for _ in 0..1 + next() % 6 {
                    let variant = (next() % 4) as u8;
                    let cie = match cie_pos[variant as usize] {
                        Some(pos) => pos,
                        None => {
                            let pos = data.len();
                            data.extend_from_slice(&rt_cie(variant));
                            cie_pos[variant as usize] = Some(pos);
                            pos
                        }
                    };
                    let start = data.len();
                    data.extend_from_slice(&[0; 4]); // length, patched below
                    let cie_pointer = u32::try_from(start + 4 - cie).unwrap();
                    let range = next() as u32;
                    data.extend_from_slice(&cie_pointer.to_le_bytes());
                    // RELA convention: the relocated pc field is zero in place.
                    data.extend_from_slice(&0u32.to_le_bytes());
                    data.extend_from_slice(&range.to_le_bytes());
                    data.push(0); // augmentation data length
                    while data.len() % 8 != 0 {
                        data.push(0); // DW_CFA_nop
                    }
                    let len = (data.len() - start - 4) as u32;
                    data[start..start + 4].copy_from_slice(&len.to_le_bytes());
                    relocs.push(Elf64Rela {
                        offset: (start + 8) as u64,
                        sym_idx: next_sym,
                        rela_type: 2,
                        addend: 0,
                    });
                    wants.push((obj, next_sym, variant, 0, range));
                    next_sym += 1;
                }
                let mut object = eh_object(data, None);
                object.relocations[1] = relocs;
                objects.push(object);
            }

            let packing = pack_eh_frame_sections(&mut objects, &Default::default());
            let mut bases = Vec::new();
            let mut total = 0usize;
            for object in &objects {
                bases.push(total);
                total += object.sections[1].size as usize;
            }
            let merged = merged_eh_frame(&mut objects, &packing);
            assert_eq!(merged.len(), total, "case {case}: section sizes disagree");

            let records = scan_eh_frame_records(&merged);
            let mut cie_bytes: Vec<Vec<u8>> = records
                .iter()
                .filter(|r| !r.is_fde)
                .map(|r| trim(&merged[r.start..r.end]))
                .collect();
            let mut want_cies: Vec<Vec<u8>> = (0..4u8)
                .filter(|v| wants.iter().any(|w| w.2 == *v))
                .map(|v| trim(&rt_cie(v)))
                .collect();
            cie_bytes.sort();
            want_cies.sort();
            assert_eq!(
                cie_bytes,
                want_cies,
                "case {case}: CIE records must merge to one per variant\n got {cie_bytes:02x?}\nwant {want_cies:02x?}\nobjects {}",
                objects.len()
            );

            let fdes: Vec<_> = records.iter().filter(|r| r.is_fde).collect();
            assert_eq!(fdes.len(), wants.len(), "case {case}: FDE count");
            let mut seen = vec![false; wants.len()];
            for (obj, object) in objects.iter().enumerate() {
                for reloc in &object.relocations[1] {
                    let at = bases[obj] + reloc.offset as usize;
                    let fde = fdes
                        .iter()
                        .find(|r| r.iloc_offset == Some(at))
                        .unwrap_or_else(|| panic!("case {case}: relocation at {at} lost its FDE"));
                    let w = wants
                        .iter()
                        .position(|w| w.1 == reloc.sym_idx)
                        .expect("known symbol");
                    let (want_obj, _, variant, pc, range) = wants[w];
                    assert_eq!(want_obj, obj, "case {case}: FDE moved between objects");
                    assert!(!seen[w], "case {case}: FDE duplicated");
                    seen[w] = true;
                    assert_eq!(
                        i32::from_le_bytes(merged[at..at + 4].try_into().unwrap()),
                        pc,
                        "case {case}: pc field"
                    );
                    assert_eq!(
                        u32::from_le_bytes(merged[at + 4..at + 8].try_into().unwrap()),
                        range,
                        "case {case}: address range"
                    );
                    assert_eq!(merged[at + 8], 0, "case {case}: augmentation length");
                    let cie = fde.id_offset - read_u32_le(&merged, fde.id_offset) as usize;
                    let target = records
                        .iter()
                        .find(|r| !r.is_fde && r.start == cie)
                        .unwrap_or_else(|| panic!("case {case}: FDE CIE pointer misses a CIE"));
                    assert_eq!(
                        trim(&merged[target.start..target.end]),
                        trim(&rt_cie(variant)),
                        "case {case}: FDE re-aimed at the wrong CIE"
                    );
                }
            }
            assert!(
                seen.iter().all(|&s| s),
                "case {case}: an FDE lost its relocation"
            );
        }
    }

    /// Differential check of the `.eh_frame_hdr` builder. The header is decoded
    /// from raw bytes and compared against an independent decode of the same
    /// section, over mixed encodings (pcrel sdata4, absolute udata8/udata4),
    /// malformed CIEs, and both header placements (below and above the section).
    /// Checked:
    ///   * header fields are exact: version, encodings, eh_frame_ptr, count;
    ///   * the table is sorted ascending and its initial locations equal the
    ///     reference decode, pair for pair;
    ///   * every table fde_address names the FDE that decodes to that location.
    #[test]
    fn eh_frame_hdr_table_matches_independent_reference() {
        for n in [0usize, 1, 2, 7, 64, 200] {
            for base in [0x40_0000u64, 0x7fff_0000] {
                for malformed in [usize::MAX, if n > 0 { n / 2 } else { usize::MAX }] {
                    let (data, expected) = synth_many_cie_eh_frame(n, base, malformed);
                    let far = base + data.len() as u64 + 0x100;
                    for hdr_vaddr in [base - 0x2000, far] {
                        let ctx = format!(
                            "n={n} base={base:#x} malformed={malformed} hdr={hdr_vaddr:#x}"
                        );
                        let hdr = build_eh_frame_hdr(&data, base, hdr_vaddr, true);
                        assert!(hdr.len() >= 12, "{ctx}: header missing");

                        // Reference: decode every FDE whose CIE parses, independently
                        // of the builder's `parse_eh_frame_fdes`.
                        let mut reference: Vec<(u64, u64)> = scan_eh_frame_records(&data)
                            .iter()
                            .filter(|r| r.is_fde)
                            .filter_map(|r| {
                                let cie = r.id_offset - read_u32_le(&data, r.id_offset) as usize;
                                let encoding = parse_cie_fde_encoding(&data, cie, true)?;
                                let iloc = r.iloc_offset?;
                                let loc = match encoding {
                                    PCREL_SDATA4 => {
                                        let raw = i32::from_le_bytes(
                                            data[iloc..iloc + 4].try_into().unwrap(),
                                        );
                                        (i128::from(base) + iloc as i128 + i128::from(raw)) as u64
                                    }
                                    ABS_UDATA8 => {
                                        u64::from_le_bytes(data[iloc..iloc + 8].try_into().unwrap())
                                    }
                                    ABS_UDATA4 => u64::from(u32::from_le_bytes(
                                        data[iloc..iloc + 4].try_into().unwrap(),
                                    )),
                                    _ => return None,
                                };
                                Some((loc, base + r.start as u64))
                            })
                            .collect();
                        reference.sort_unstable();
                        let want_locs: Vec<u64> = reference.iter().map(|&(loc, _)| loc).collect();
                        assert_eq!(
                            want_locs, expected,
                            "{ctx}: reference disagrees with the generator"
                        );

                        // Header fields.
                        assert_eq!(hdr[..4], [1, 0x1b, 0x03, 0x3b], "{ctx}: encodings");
                        let ptr = i64::from(i32::from_le_bytes(hdr[4..8].try_into().unwrap()));
                        assert_eq!(
                            (hdr_vaddr as i128 + 4 + i128::from(ptr)) as u64,
                            base,
                            "{ctx}: eh_frame_ptr"
                        );
                        let count = u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as usize;
                        assert_eq!(count, reference.len(), "{ctx}: fde_count");
                        assert_eq!(hdr.len(), 12 + 8 * count, "{ctx}: header size");

                        // Table: pair-for-pair, sorted.
                        let table: Vec<(u64, u64)> = hdr[12..]
                            .chunks_exact(8)
                            .map(|e| {
                                let loc = i128::from(hdr_vaddr)
                                    + i128::from(i32::from_le_bytes(e[..4].try_into().unwrap()));
                                let fde = i128::from(hdr_vaddr)
                                    + i128::from(i32::from_le_bytes(e[4..].try_into().unwrap()));
                                (
                                    u64::try_from(loc).expect("loc in range"),
                                    u64::try_from(fde).expect("fde in range"),
                                )
                            })
                            .collect();
                        assert!(
                            table.windows(2).all(|w| w[0].0 < w[1].0),
                            "{ctx}: table not strictly sorted"
                        );
                        assert_eq!(table, reference, "{ctx}: table differs from the reference");
                    }
                }
            }
        }
    }

    /// The CFA rule an unwinder would apply at one location: a register plus
    /// offset, or a DWARF expression.
    #[derive(Debug, PartialEq)]
    enum PltCfa {
        Reg { reg: u64, offset: i64 },
        Expr(Vec<u8>),
    }

    /// Interpreter state for one CIE/FDE pair.
    struct CfaState {
        cfa: PltCfa,
        cfa_reg: u64,
        ra_offset: Option<i64>,
        loc: u64,
    }

    /// Run one CFA program. Returns `false` once an advance would pass
    /// `target`, leaving the state as it applies at `target`. This is a
    /// minimal DWARF interpreter covering exactly the opcodes the PLT generator
    /// emits; any other opcode panics, so a generator change cannot be
    /// silently mis-modelled.
    fn run_cfa_program(
        program: &[u8],
        data_align: i64,
        ra_column: u64,
        target: u64,
        state: &mut CfaState,
    ) -> bool {
        let mut i = 0;
        while i < program.len() {
            let op = program[i];
            i += 1;
            match op >> 6 {
                1 => {
                    // DW_CFA_advance_loc, code alignment factor 1
                    let next = state.loc + u64::from(op & 0x3f);
                    if next > target {
                        return false;
                    }
                    state.loc = next;
                }
                2 => {
                    // DW_CFA_offset
                    let (factored, n) = read_uleb128(program, i).unwrap();
                    i += n;
                    if u64::from(op & 0x3f) == ra_column {
                        state.ra_offset = Some(factored as i64 * data_align);
                    }
                }
                _ => match op {
                    0x00 => {} // DW_CFA_nop
                    0x0c => {
                        // DW_CFA_def_cfa
                        let (reg, n) = read_uleb128(program, i).unwrap();
                        i += n;
                        let (offset, n) = read_uleb128(program, i).unwrap();
                        i += n;
                        state.cfa_reg = reg;
                        state.cfa = PltCfa::Reg {
                            reg,
                            offset: offset as i64,
                        };
                    }
                    0x0e => {
                        // DW_CFA_def_cfa_offset
                        let (offset, n) = read_uleb128(program, i).unwrap();
                        i += n;
                        state.cfa = PltCfa::Reg {
                            reg: state.cfa_reg,
                            offset: offset as i64,
                        };
                    }
                    0x0f => {
                        // DW_CFA_def_cfa_expression
                        let (len, n) = read_uleb128(program, i).unwrap();
                        i += n;
                        let end = i + len as usize;
                        state.cfa = PltCfa::Expr(program[i..end].to_vec());
                        i = end;
                    }
                    other => panic!("unsupported DW_CFA opcode {other:#x}"),
                },
            }
        }
        true
    }

    /// CFA and return-address rule in force at `target` for the record pair
    /// (`cie_start`, `fde_start`). The CIE program must not advance.
    fn plt_cfa_at(
        data: &[u8],
        cie_start: usize,
        fde_start: usize,
        target: u64,
    ) -> (PltCfa, Option<i64>) {
        // CIE: length, CIE_id, version, augmentation, code/data alignment,
        // return-address column, augmentation data, then the CFA program.
        let cie_end = cie_start + 4 + read_u32_le(data, cie_start) as usize;
        let mut pos = cie_start + 8;
        assert_eq!(data[pos], 1, "CIE version");
        pos += 1;
        assert_eq!(&data[pos..pos + 3], b"zR\0", "augmentation string");
        pos += 3;
        let (_code_align, n) = read_uleb128(data, pos).unwrap();
        pos += n;
        let (data_align, n) = read_sleb128(data, pos).unwrap();
        pos += n;
        let (ra_column, n) = read_uleb128(data, pos).unwrap();
        pos += n;
        let (aug_len, n) = read_uleb128(data, pos).unwrap();
        pos += n + aug_len as usize;

        let mut state = CfaState {
            cfa: PltCfa::Reg {
                reg: u64::MAX,
                offset: 0,
            },
            cfa_reg: u64::MAX,
            ra_offset: None,
            loc: 0,
        };
        assert!(
            run_cfa_program(&data[pos..cie_end], data_align, ra_column, 0, &mut state),
            "CIE program advances"
        );

        // FDE: length, CIE_pointer, initial_location, address_range, then the
        // augmentation data (none for the PLT) and the CFA program.
        let fde_end = fde_start + 4 + read_u32_le(data, fde_start) as usize;
        let mut pos = fde_start + 16;
        let (aug_len, n) = read_uleb128(data, pos).unwrap();
        assert_eq!(aug_len, 0, "PLT FDE has no augmentation data");
        pos += n;
        state.loc = 0;
        run_cfa_program(
            &data[pos..fde_end],
            data_align,
            ra_column,
            target,
            &mut state,
        );
        (state.cfa, state.ra_offset)
    }

    /// Randomized differential test of the x86 PLT FDE generator. Each section
    /// mixes compatible CIEs (with trailing-nop padding), incompatible CIEs
    /// (wrong FDE encoding, wrong data alignment) and FDEs. Checked per case:
    ///   * the reservation reuses an input CIE exactly when a compatible one exists;
    ///   * input bytes are preserved and the terminator stays last;
    ///   * the new FDE's pc decodes to the PLT address and its range to its size;
    ///   * its CIE is a reused input CIE or a byte-exact generated one;
    ///   * the CFA rules an unwinder would apply at each location match the
    ///     PLT0 stack layout, for both bitnesses.
    #[test]
    fn x86_plt_fde_random_placement_matches_reference() {
        let mut seed = 0x3c6e_f372_fe94_f82bu64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for case in 0..512u32 {
            let is_64bit = case % 2 == 0;
            let data_align: i64 = if is_64bit { -8 } else { -4 };
            let mut section = Vec::new();
            let mut canonical_seen = false;
            for _ in 0..next() % 4 {
                let mut cies = Vec::new();
                for _ in 0..next() % 4 {
                    let mut cie = x86_plt_cie_record(is_64bit);
                    match next() % 3 {
                        0 => {
                            canonical_seen = true;
                            // Trailing DW_CFA_nops must not defeat reuse.
                            let pad = [0usize, 1, 4, 7][(next() % 4) as usize];
                            cie.extend(std::iter::repeat_n(0u8, pad));
                        }
                        1 => cie[16] = 0x03, // absolute udata4 FDE encoding
                        _ => cie[13] = if is_64bit { 0x7c } else { 0x78 }, // wrong data alignment
                    }
                    let len = (cie.len() - 4) as u32;
                    cie[..4].copy_from_slice(&len.to_le_bytes());
                    cies.push(section.len());
                    section.extend_from_slice(&cie);
                }
                for _ in 0..next() % 3 {
                    let Some(&cie) = cies.get((next() % cies.len().max(1) as u64) as usize) else {
                        break;
                    };
                    let start = section.len();
                    section.extend_from_slice(&[0; 4]); // length, patched below
                    section.extend_from_slice(&((start + 4 - cie) as u32).to_le_bytes());
                    section.extend_from_slice(&0u32.to_le_bytes()); // pc, RELA convention
                    section.extend_from_slice(&(next() as u32).to_le_bytes());
                    section.push(0); // augmentation data length
                    while section.len() % 8 != 0 {
                        section.push(0);
                    }
                    let len = (section.len() - start - 4) as u32;
                    section[start..start + 4].copy_from_slice(&len.to_le_bytes());
                }
            }
            if section.is_empty() {
                // The generator needs an input record to anchor the FDE.
                let mut cie = x86_plt_cie_record(is_64bit);
                cie[16] = 0x03;
                section.extend_from_slice(&cie);
            }
            let input_records = scan_eh_frame_records(&section);
            let insert = input_records.last().unwrap().end;
            section.extend_from_slice(&0u32.to_le_bytes()); // crtend terminator
            let original_size = section.len();

            let reservation = x86_plt_fde_reservation_size(
                std::iter::once(section.as_slice()),
                original_size as u64,
                is_64bit,
            );
            let expected_reservation = if canonical_seen {
                X86_PLT_FDE_SIZE
            } else {
                X86_PLT_EH_FRAME_SIZE
            };
            assert_eq!(
                reservation, expected_reservation,
                "case {case}: reuse decision"
            );

            let eh_vaddr = 0x40_0000u64 + (next() % 4096) * 4;
            let displacement = (next() % (1 << 20)) as i64 - (1 << 19);
            let plt_vaddr = (eh_vaddr as i64 + displacement) as u64;
            let plt_size = 16 * (1 + next() % 64);
            let mut buf = section.clone();
            buf.resize(original_size + reservation, 0);
            append_x86_plt_fde(
                &mut buf,
                original_size,
                eh_vaddr,
                plt_vaddr,
                plt_size,
                is_64bit,
            )
            .unwrap_or_else(|e| panic!("case {case}: {e}"));

            let reserved_end = insert + reservation;
            assert_eq!(
                buf[..insert],
                section[..insert],
                "case {case}: prefix changed"
            );
            assert_eq!(
                buf[reserved_end..],
                section[insert..original_size],
                "case {case}: tail not moved intact"
            );

            let records = scan_eh_frame_records(&buf);
            let new_records: Vec<_> = records.iter().filter(|r| r.start >= insert).collect();
            let mut fdes = new_records.iter().filter(|r| r.is_fde);
            let fde = *fdes
                .next()
                .unwrap_or_else(|| panic!("case {case}: no new FDE"));
            assert!(fdes.next().is_none(), "case {case}: more than one new FDE");
            assert_eq!(
                new_records.len(),
                if canonical_seen { 1 } else { 2 },
                "case {case}: new record count"
            );
            assert_eq!(
                records.len() - new_records.len(),
                input_records.len(),
                "case {case}"
            );

            let iloc = fde.iloc_offset.unwrap();
            let value = i32::from_le_bytes(buf[iloc..iloc + 4].try_into().unwrap());
            assert_eq!(
                (eh_vaddr as i64 + iloc as i64 + i64::from(value)) as u64,
                plt_vaddr,
                "case {case}: pc of the PLT FDE"
            );
            assert_eq!(
                u32::from_le_bytes(buf[iloc + 4..iloc + 8].try_into().unwrap()) as u64,
                plt_size,
                "case {case}: address range"
            );

            let cie = fde.id_offset - read_u32_le(&buf, fde.id_offset) as usize;
            let canonical = x86_plt_cie_record(is_64bit);
            if canonical_seen {
                assert!(
                    cie < insert,
                    "case {case}: reused CIE must be an input record"
                );
                // Compare record bodies after the length word, bounded by the
                // record's own length, so trailing padding is the only slack.
                let record = records.iter().find(|r| r.start == cie).expect("CIE record");
                assert_eq!(
                    trim_cie_nop_padding(&buf[cie + 4..record.end]),
                    trim_cie_nop_padding(&canonical[4..]),
                    "case {case}: reused CIE is not the canonical PLT CIE"
                );
            } else {
                assert_eq!(cie, insert, "case {case}: generated CIE position");
                assert_eq!(
                    &buf[cie..cie + canonical.len()],
                    canonical.as_slice(),
                    "case {case}"
                );
            }

            // CFA rules as an unwinder computes them at PLT offsets 0, 5, 6,
            // 15, 16 and beyond the PLT's end. PLT0 is `push; jmp`, so the CFA
            // is rsp+16 until the second push, rsp+24 until the expression.
            let (reg, offsets, expr): (u64, [i64; 2], Vec<u8>) = if is_64bit {
                (
                    7,
                    [16, 24],
                    vec![
                        0x77, 0x08, 0x80, 0x00, 0x3f, 0x1a, 0x3b, 0x2a, 0x33, 0x24, 0x22,
                    ],
                )
            } else {
                (
                    4,
                    [8, 12],
                    vec![
                        0x74, 0x04, 0x78, 0x00, 0x3f, 0x1a, 0x3b, 0x2a, 0x32, 0x24, 0x22,
                    ],
                )
            };
            for loc in [0u64, 5, 6, 15, 16, 1000] {
                let (cfa, ra) = plt_cfa_at(&buf, cie, fde.start, loc);
                let want = match loc {
                    0..=5 => PltCfa::Reg {
                        reg,
                        offset: offsets[0],
                    },
                    6..=15 => PltCfa::Reg {
                        reg,
                        offset: offsets[1],
                    },
                    _ => PltCfa::Expr(expr.clone()),
                };
                assert_eq!(cfa, want, "case {case}: CFA at loc {loc}");
                assert_eq!(
                    ra,
                    Some(data_align),
                    "case {case}: return address at loc {loc}"
                );
            }
        }
    }

    #[test]
    fn cie_digest_collisions_still_compare_full_keys() {
        use crate::common::fx_hash::FxHashMap;

        let key = CieKey {
            bytes: vec![1, 2, 3],
            relocations: Vec::new(),
            randomized_hash: 0x1234_5678,
        };
        let collision = CieKey {
            bytes: vec![3, 2, 1],
            relocations: Vec::new(),
            randomized_hash: key.randomized_hash,
        };
        let mut map = FxHashMap::default();
        map.insert(key.clone(), 7);

        assert_ne!(key, collision);
        assert_eq!(map.get(&key), Some(&7));
        assert_eq!(map.get(&collision), None);
    }

    #[test]
    fn packing_many_distinct_cies_does_not_rescan_every_relocation() {
        use crate::backend::linker_common::Elf64Rela;

        const CIE_COUNT: u32 = 4096;
        let mut data = Vec::with_capacity(CIE_COUNT as usize * 28);
        let mut relocs = Vec::with_capacity(CIE_COUNT as usize);
        for i in 0..CIE_COUNT {
            let cie_start = data.len();
            data.extend_from_slice(&8u32.to_le_bytes()); // 8-byte CIE body
            data.extend_from_slice(&0u32.to_le_bytes()); // CIE_id
            data.extend_from_slice(&(i + 1).to_le_bytes()); // distinct CIE bytes

            let fde_start = data.len();
            let id_offset = fde_start + 4;
            let cie_pointer = u32::try_from(id_offset - cie_start).unwrap();
            data.extend_from_slice(&12u32.to_le_bytes()); // FDE body
            data.extend_from_slice(&cie_pointer.to_le_bytes());
            data.extend_from_slice(&0u32.to_le_bytes()); // initial_location
            data.extend_from_slice(&0x10u32.to_le_bytes()); // address_range
            relocs.push(Elf64Rela {
                offset: (fde_start + 8) as u64,
                sym_idx: 1,
                rela_type: 2,
                addend: 0,
            });
        }

        let mut object = eh_object(data, None);
        object.relocations[1] = relocs;
        let packing =
            pack_eh_frame_sections(std::slice::from_mut(&mut object), &Default::default());
        assert_eq!(packing.merged, 0, "unique CIEs must not be deduplicated");
        assert_eq!(object.relocations[1].len(), CIE_COUNT as usize);
        let packed = &object.section_data[1];
        let records = scan_eh_frame_records(packed);
        assert_eq!(records.len(), CIE_COUNT as usize * 2);
        assert_eq!(
            records.iter().filter(|record| !record.is_fde).count(),
            CIE_COUNT as usize
        );
        assert_eq!(count_eh_frame_fdes(packed), CIE_COUNT as usize);
    }

    #[test]
    fn identical_cies_across_objects_merge() {
        let unit = synth_eh_frame(2, PCREL_SDATA4);
        let cie_len = scan_eh_frame_records(&unit)[0].end;
        let mut objs = vec![
            eh_object(unit.clone(), None),
            eh_object(unit.clone(), None),
            eh_object(unit.clone(), None),
        ];
        let d = pack_eh_frame_sections(&mut objs, &Default::default());
        assert_eq!(d.merged, 2);
        assert_eq!(objs[1].sections[1].size as usize, unit.len() - cie_len);
        // The FDE relocations moved with their records.
        let first_fde_iloc = scan_eh_frame_records(&unit)[1].iloc_offset.unwrap();
        assert_eq!(
            objs[1].relocations[1][0].offset as usize,
            first_fde_iloc - cie_len
        );
        let merged = merged_eh_frame(&mut objs, &d);
        assert_eq!(merged.len(), 3 * unit.len() - 2 * cie_len);
        let cies = fde_cies(&merged);
        assert_eq!(cies, vec![0; 6], "all six FDEs share the first CIE");
        assert_eq!(
            scan_eh_frame_records(&merged)
                .iter()
                .filter(|r| !r.is_fde)
                .count(),
            1
        );
    }

    #[test]
    fn cie_redirect_rejects_wrapping_layout_offsets_without_mutation() {
        let unit = synth_eh_frame(1, PCREL_SDATA4);
        let mut objects = vec![
            eh_object(unit.clone(), None),
            eh_object(unit.clone(), None),
            eh_object(unit, None),
        ];
        let packing = pack_eh_frame_sections(&mut objects, &Default::default());
        assert_eq!(packing.merged, 2);
        assert_eq!(packing.redirects.len(), 2);
        let before: Vec<Vec<u8>> = objects
            .iter()
            .map(|object| object.section_data[1].to_vec())
            .collect();

        let mut section_map = crate::common::fx_hash::FxHashMap::default();
        section_map.insert((0, 1), (0, 0));
        // The first redirect is valid and is staged before the second one
        // overflows. Neither section may be changed unless every redirect
        // validates successfully.
        section_map.insert((1, 1), (0, 0x100));
        section_map.insert((2, 1), (0, u64::MAX - 2));
        let error = apply_cie_redirects(&mut objects, &section_map, &packing).unwrap_err();
        assert!(error.contains("FDE output offset overflows"), "{error}");
        for (object, expected) in objects.iter().zip(before) {
            assert_eq!(object.section_data[1].to_vec(), expected);
        }
    }

    #[test]
    fn cies_with_different_encodings_or_personalities_stay() {
        let a = synth_eh_frame(1, PCREL_SDATA4);
        let b = synth_eh_frame(1, ABS_UDATA8);
        let mut objs = vec![
            eh_object(a.clone(), None),
            eh_object(b.clone(), None),
            eh_object(a.clone(), Some("__gxx_personality_v0")),
            eh_object(a.clone(), Some("__gcc_personality_v0")),
            eh_object(a.clone(), Some("__gxx_personality_v0")),
        ];
        let d = pack_eh_frame_sections(&mut objs, &Default::default());
        // Only the last merges: same bytes, same personality as the third.
        assert_eq!(d.merged, 1);
        let merged = merged_eh_frame(&mut objs, &d);
        let cies = fde_cies(&merged);
        let starts: Vec<usize> = {
            let mut o = 0;
            objs.iter()
                .map(|x| {
                    let s = o;
                    o += x.sections[1].size as usize;
                    s
                })
                .collect()
        };
        assert_eq!(
            cies,
            vec![starts[0], starts[1], starts[2], starts[3], starts[2]]
        );
    }

    #[test]
    fn duplicate_cie_within_one_section_merges() {
        let unit = synth_eh_frame(1, PCREL_SDATA4);
        let mut twice = unit.clone();
        twice.extend_from_slice(&unit); // [CIE FDE CIE FDE], the second FDE aims at the second CIE
        let mut objs = vec![eh_object(twice.clone(), None)];
        let d = pack_eh_frame_sections(&mut objs, &Default::default());
        assert_eq!(d.merged, 1);
        let merged = merged_eh_frame(&mut objs, &d);
        assert_eq!(fde_cies(&merged), vec![0, 0]);
    }

    #[test]
    fn opaque_and_dead_sections_are_left_alone() {
        let unit = synth_eh_frame(1, PCREL_SDATA4);
        let mut junk = unit.clone();
        junk.extend_from_slice(&[1, 2, 3]); // does not tile
        let mut objs = vec![
            eh_object(unit.clone(), None),
            eh_object(junk.clone(), None),
            eh_object(unit.clone(), None),
        ];
        let mut dead = crate::common::fx_hash::FxHashSet::default();
        dead.insert((2usize, 1usize));
        let d = pack_eh_frame_sections(&mut objs, &dead);
        assert_eq!(d.merged, 0);
        assert_eq!(&*objs[1].section_data[1], &junk[..]);
        assert_eq!(&*objs[2].section_data[1], &unit[..]);
    }

    #[test]
    fn sections_are_padded_to_the_strictest_alignment() {
        // crt1.o's shape: CIE (0x18) + FDE (0x14) = 0x2c bytes, 8-aligned.
        let full = synth_eh_frame(1, PCREL_SDATA4);
        let recs = scan_eh_frame_records(&full);
        let mut odd = full[..recs[1].end].to_vec();
        let fde_len = odd.len() - recs[1].start - 4;
        if odd.len() % 8 == 0 {
            // Make it 4 mod 8: drop 4 bytes of the FDE's (nop) instructions.
            odd.truncate(odd.len() - 4);
            let l = (fde_len - 4) as u32;
            odd[recs[1].start..recs[1].start + 4].copy_from_slice(&l.to_le_bytes());
        }
        assert_eq!(odd.len() % 8, 4);
        let mut term_only = eh_object(vec![0; 4], None);
        term_only.sections[1].addralign = 4;
        let mut objs = vec![
            eh_object(odd.clone(), None),
            eh_object(full.clone(), None),
            term_only,
        ];
        let d = pack_eh_frame_sections(&mut objs, &Default::default());
        assert_eq!(d.padded, 1);
        assert_eq!(objs[0].sections[1].size as usize, odd.len() + 4);
        assert_eq!(
            objs[2].sections[1].size, 4,
            "a bare terminator is not padded"
        );
        let merged = merged_eh_frame(&mut objs, &d);
        // Back to back, the only zero-length record is the final one.
        let recs = scan_eh_frame_records(&merged);
        assert_eq!(recs.last().unwrap().end, merged.len() - 4);
        assert!(
            recs.windows(2).all(|w| w[0].end == w[1].start),
            "no gap between records"
        );
        assert_eq!(
            fde_cies(&merged),
            vec![0, 0],
            "the second CIE merged, the padded FDE intact"
        );
    }

    #[test]
    fn compaction_adds_no_terminator() {
        let data = synth_eh_frame(3, PCREL_SDATA4);
        let recs = scan_eh_frame_records(&data);
        let prune: Vec<bool> = recs.iter().enumerate().map(|(i, _)| i == 2).collect();
        let c = compact_eh_frame(&data, &recs, &prune);
        assert_eq!(c.data.len(), data.len() - (recs[2].end - recs[2].start));
        assert_eq!(scan_eh_frame_records(&c.data).len(), 3);
    }

    #[test]
    fn compact_eh_frame_handles_short_and_long_prune_masks() {
        let data = synth_eh_frame(3, PCREL_SDATA4);
        let records = scan_eh_frame_records(&data);

        // Missing bits conservatively keep their records. Before this guard,
        // a short mask made compact_records index past the end and panic.
        let short = compact_eh_frame(&data, &records, &[false, true]);
        assert_eq!(
            short.data.len(),
            data.len() - (records[1].end - records[1].start)
        );
        assert_eq!(count_eh_frame_fdes(&short.data), 2);

        // Extra mask bits are irrelevant; in-range bits keep their positional
        // meaning and do not affect records after the supplied record list.
        let mut long_mask = vec![false; records.len() + 2];
        long_mask[3] = true;
        let long = compact_eh_frame(&data, &records, &long_mask);
        assert_eq!(
            long.data.len(),
            data.len() - (records[3].end - records[3].start)
        );
        assert_eq!(count_eh_frame_fdes(&long.data), 2);
    }

    #[test]
    fn eh_frame_hdr_slot_gets_table_or_gnu_tableless_header() {
        // One CIE (zR, FDE encoding pcrel|sdata4) and one FDE.
        let mut ef = Vec::new();
        // length 16 | id 0 | v1 "zR" | code 1, data -8, RA 16 | aug 0x1b | pad
        ef.extend_from_slice(&[16, 0, 0, 0, 0, 0, 0, 0, 1, b'z', b'R', 0, 1, 0x78, 16, 1]);
        ef.extend_from_slice(&[0x1b, 0, 0, 0]);
        let fde_pos = ef.len() as u32;
        ef.extend_from_slice(&16u32.to_le_bytes());
        ef.extend_from_slice(&(fde_pos + 4).to_le_bytes()); // CIE pointer
        ef.extend_from_slice(&0x100i32.to_le_bytes()); // pc_begin (pcrel)
        ef.extend_from_slice(&8u32.to_le_bytes()); // pc_range
        ef.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(count_eh_frame_fdes(&ef), 1);
        let (ef_va, hdr_va) = (0x2000u64, 0x1f00u64);
        let mut slot = vec![0xaau8; 12 + 8];
        assert!(write_eh_frame_hdr(&mut slot, &ef, ef_va, hdr_va, true));
        assert_eq!(&slot[..4], &[1, 0x1b, 0x03, 0x3b]);
        assert_eq!(u32::from_le_bytes(slot[8..12].try_into().unwrap()), 1);
        // pc_begin = &pc_begin + 0x100 = ef_va + fde_pos + 8 + 0x100.
        let loc = (ef_va + u64::from(fde_pos) + 8 + 0x100 - hdr_va) as i32;
        assert_eq!(i32::from_le_bytes(slot[12..16].try_into().unwrap()), loc);

        // A pc_begin beyond sdata4 from the header: no table can be built,
        // so GNU's table-less header (never the version-0 zero fill).
        let mut far = ef.clone();
        let pb = fde_pos as usize + 8;
        far[pb..pb + 4].copy_from_slice(&0x7fff_ff00i32.to_le_bytes());
        let mut slot = vec![0xaau8; 12 + 8];
        assert!(!write_eh_frame_hdr(&mut slot, &far, ef_va, hdr_va, true));
        assert_eq!(&slot[..4], &[1, 0x1b, 0xff, 0xff]);
        let ptr = i32::from_le_bytes(slot[4..8].try_into().unwrap());
        assert_eq!(i64::from(ptr), ef_va as i64 - (hdr_va as i64 + 4));
        assert!(slot[8..].iter().all(|&b| b == 0));

        // Even eh_frame_ptr overflows: nothing is written.
        let mut slot = vec![0xaau8; 12];
        assert!(!write_eh_frame_hdr(&mut slot, &[], 1 << 40, 0, true));
        assert!(slot.iter().all(|&b| b == 0));
    }
}
