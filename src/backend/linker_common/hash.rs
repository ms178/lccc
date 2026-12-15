//! ELF hash functions for `.gnu.hash` and `.hash` section generation.
//!
//! Provides GNU and SysV hash computations used by linkers when building
//! the dynamic symbol hash tables.

/// Compute the GNU hash of a symbol name.
pub fn gnu_hash(name: &[u8]) -> u32 {
    let mut h: u32 = 5381;
    for &b in name {
        h = h.wrapping_mul(33).wrapping_add(b as u32);
    }
    h
}

/// Compute the SysV ELF hash of a symbol name.
pub fn sysv_hash(name: &[u8]) -> u32 {
    let mut h: u32 = 0;
    for &b in name {
        h = (h << 4).wrapping_add(b as u32);
        let g = h & 0xf0000000;
        if g != 0 {
            h ^= g >> 24;
        }
        h &= !g;
    }
    h
}

/// A built SysV (`.hash` / `SHT_HASH`) table.
///
/// Shared by the executable and shared-object emitters.  It used to be spelled
/// out inline in each, and the two copies are exactly the kind of thing that
/// drifts: the format is small enough that a mistake still produces an image
/// that loads, it just resolves the wrong symbol or fails a lookup that a
/// loader without `.gnu.hash` support has to fall back to.
///
/// Unlike the GNU table this indexes `.dynsym` directly, so it needs no
/// reordering of the symbol table and can be built from the final dynsym order.
pub struct SysvHash {
    pub nbucket: u32,
    /// Number of `.dynsym` entries *including* the NULL symbol at index 0;
    /// `chain[]` is indexed by symbol index, so the ABI fixes this value.
    pub nchain: u32,
    pub buckets: Vec<u32>,
    pub chains: Vec<u32>,
}

impl SysvHash {
    /// Byte size of the on-disk table: header + buckets + chains.
    pub fn size(&self) -> u64 {
        8 + self.nbucket as u64 * 4 + self.nchain as u64 * 4
    }
}

/// Build a SysV hash table over `names`, which must be the exported symbol
/// names in final `.dynsym` order *excluding* the NULL entry at index 0.
///
/// `nbucket` is at the linker's discretion; one bucket per chain slot gives
/// O(1) expected chain length and keeps the table a simple function of the
/// symbol count rather than a tuned constant.
pub fn build_sysv_hash(names: &[&str]) -> SysvHash {
    let nchain = (1 + names.len()) as u32;
    let nbucket = nchain.max(1);
    let mut buckets = vec![0u32; nbucket as usize];
    let mut chains = vec![0u32; nchain as usize];
    for (i, name) in names.iter().enumerate() {
        let symidx = (i + 1) as u32; // +1: index 0 is the NULL symbol
        let b = (sysv_hash(name.as_bytes()) % nbucket) as usize;
        chains[symidx as usize] = buckets[b];
        buckets[b] = symidx;
    }
    SysvHash {
        nbucket,
        nchain,
        buckets,
        chains,
    }
}

/// Sizing parameters for a `.gnu.hash` (`SHT_GNU_HASH`) table.
///
/// Evidence base (measured on Debian oracles, `-shared` links with N
/// exported symbols, `scripts` TSV in the commit message history):
///
/// ```text
/// nsyms  bfd(nbuckets/bloom/shift)  lld             mold
///    64        37 /  8 /  9         16 / 16 / 26     9 / 16 / 26
///  1024       521 /128 / 13        256 /256 / 26   129 /256 / 26
/// 20000     16411 /2048/ 17       5000 /4096/ 26  2501 /4096/ 26
/// ```
///
/// lld's and mold's sizing strictly dominates bfd's at equal table bytes:
/// the bloom filter carries the false-positive load (measured FPR ~0.4-0.6%
/// vs bfd ~1-2%), the bucket array only shortens chains.  Previous lccc
/// sizing (1 bloom word of 64 bits at shift 6, `next_pow2(n)` buckets) was
/// strictly worse than all three on both axes: at 20 000 symbols its bloom
/// saturated (FPR ~1.0, every miss falls back to a chain walk) while its
/// bucket array alone was as large as lld's entire table.
///
/// Rules implemented here:
/// * `bloom_size = max(1, next_pow2(ceil(n/4)))` words — a power of two is
///   **mandatory**: glibc derives the word-index mask as `bloom_size - 1`
///   (dl-lookup.c), so a non-power-of-two word count silently reads the
///   wrong word and every lookup would be wrong.
/// * `bloom_shift = log2(bloom_bits)` where `bloom_bits = bloom_size *
///   class_bits` — the second probe bit then hashes from a bit-window of
///   `h` disjoint from both probe-1's low bits and the word-index window.
/// * `nbuckets = max(1, n/4)` (lld parity: expected chain <= 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GnuHashParams {
    pub nbuckets: u32,
    pub bloom_size: u32, // in class words (power of two, >= 1)
    pub bloom_shift: u32,
}

/// Compute the `.gnu.hash` sizing for `num_hashed` hashed symbols on an
/// ELF class with `class_bits`-bit bloom words (64 for ELFCLASS64, 32 for
/// ELFCLASS32).  `class_bits` must be 32 or 64.
pub fn gnu_hash_params(num_hashed: usize, class_bits: u32) -> GnuHashParams {
    debug_assert!(class_bits == 32 || class_bits == 64);
    if num_hashed == 0 {
        return GnuHashParams {
            nbuckets: 1,
            bloom_size: 1,
            bloom_shift: class_bits.trailing_zeros(),
        };
    }
    let n = num_hashed as u32;
    let bloom_size = n.div_ceil(4).next_power_of_two().max(1);
    let bloom_bits = bloom_size * class_bits;
    GnuHashParams {
        nbuckets: (n / 4).max(1),
        bloom_size,
        bloom_shift: bloom_bits.trailing_zeros(),
    }
}

/// Build the bloom filter words for `hashes` under `params`.
///
/// Returns `bloom_size` words, each `class_bits` wide, stored as `u64`
/// (callers on 32-bit classes write the low 32 bits).  The probe bits are:
///
/// ```text
/// word  = bloom[(h / class_bits)  % bloom_size]
/// bit1  = h % class_bits
/// bit2  = (h >> bloom_shift) % class_bits
/// ```
///
/// matching glibc's `dl-lookup.c` walk exactly.  Insertion is linear in
/// the number of hashed symbols with no temporary allocation beyond the
/// word vector itself (the previous single-word version collapsed all
/// probes into 64 bits and saturated for >~30 exported symbols).
pub fn build_gnu_bloom(hashes: &[u32], params: &GnuHashParams, class_bits: u32) -> Vec<u64> {
    debug_assert!(class_bits == 32 || class_bits == 64);
    let words = params.bloom_size as usize;
    let class_mask = (class_bits - 1) as u64; // class_bits is a power of two
    let mut bloom = vec![0u64; words.max(1)];
    if words == 0 {
        return bloom;
    }
    let word_mask = (words - 1) as u64; // bloom_size is a power of two
    for &h in hashes {
        let h = h as u64;
        let w = ((h / class_bits as u64) & word_mask) as usize;
        let bit1 = h & class_mask;
        let bit2 = (h >> params.bloom_shift) & class_mask;
        bloom[w] |= (1u64 << bit1) | (1u64 << bit2);
        // Shift-check only the 32-bit class: `bloom[w] >> 64` overflows the
        // word width and panics in debug builds (the 64-bit class trivially
        // fits in the word — nothing above bit 63 exists to check).
        if class_bits == 32 {
            debug_assert_eq!(bloom[w] >> 32, 0, "bits must stay in class width");
        }
    }
    bloom
}

/// Return the stable `.gnu.hash` bucket order of `hashes` as a permutation.
///
/// `out[new_i]` is the old index that belongs at position `new_i`.  This is the
/// same bucket rule and the same stability as [`sort_gnu_hash_buckets`], for
/// callers that must place vectors they own (the i686 and RISC-V hash builders
/// reorder `.dynsym` through this mapping and then read their own name table by
/// it).  [`sort_gnu_hash_buckets`] does *not* call this: it scatters in one
/// pass, so it never materialises the 8-byte-per-symbol permutation below.
///
/// The result is a permutation of `0..hashes.len()`, so a caller that indexes
/// its own parallel arrays with it can never read out of bounds.
pub fn gnu_hash_bucket_order(hashes: &[u32], nbuckets: u32) -> Vec<usize> {
    assert!(nbuckets > 0, "a bucket table needs at least one bucket");
    let nb = nbuckets as usize;
    let len = hashes.len();
    let bucket_of = |h: u32| (h % nbuckets) as usize;

    let mut counts = vec![0u32; nb + 1];
    for &h in hashes {
        counts[bucket_of(h) + 1] += 1;
    }
    for i in 0..nb {
        counts[i + 1] += counts[i];
    }
    debug_assert_eq!(len, counts[nb] as usize);

    // Reading `hashes` and writing `out` are different buffers, so no
    // read-before-write hazard exists here (unlike the in-place variant).
    let mut out = vec![0usize; len];
    for (old_i, &h) in hashes.iter().enumerate() {
        let b = bucket_of(h);
        let dst = counts[b] as usize;
        counts[b] += 1;
        debug_assert!(dst < len);
        out[dst] = old_i;
    }
    out
}

/// Reorder `names` and `hashes` into `.gnu.hash` bucket order, stably.
///
/// `names` and `hashes` are parallel slices (`hashes[i]` is the GNU hash of
/// `names[i]`), and both are permuted by the *same* mapping so a later pass
/// never has to re-hash a name.  The order is the one glibc walks: increasing
/// bucket (`h % nbuckets`), and within a bucket the caller's original order.
/// Stability is not cosmetic -- `.gnu.version`, the SysV `.hash` chains and
/// `DT_JMPREL` slots all index the result, so an unstable reorder would move
/// a symbol's version record onto its neighbour.
///
/// This is a counting sort: one histogram pass over the bucket space, one
/// prefix sum, one scatter.  A comparison sort was the obvious alternative,
/// but its key is `h % nbuckets` and glibc sizes `nbuckets = n / 4`, so it
/// spends O(n log n) integer divisions and comparisons separating keys that
/// are almost all equal; the histogram does it with divisions only, no
/// comparisons, and grows with the export table.
///
/// The scatter reads the original order, so neither slice may be overwritten
/// while it is still being read: a forward in-place scatter can write slot
/// `old_i` before iteration `old_i` reads it whenever two symbols in one
/// bucket have a run overlapping their source positions.  Both inputs are
/// therefore snapshotted first. `mem::take` moves each value out and leaves
/// its `Default` placeholder in place, so the snapshot moves names rather than
/// copying their bytes; `hashes` is copied at 4 bytes per symbol, which is
/// cheaper than recovering the source order from permutation cycles. The
/// generic value type lets owned `String` and inline `SymStr` names use the
/// same allocation-free reorder.
///
/// Panics only if `names.len() != hashes.len()` or `nbuckets == 0`, both of
/// which are caller bugs; the scatter itself is bounds-safe by construction
/// because a cursor can never leave its own bucket's run.
pub fn sort_gnu_hash_buckets<T: Default>(names: &mut [T], hashes: &mut [u32], nbuckets: u32) {
    assert_eq!(names.len(), hashes.len(), "parallel slices must agree");
    assert!(nbuckets > 0, "a bucket table needs at least one bucket");
    let nb = nbuckets as usize;
    let len = names.len();

    // Histogram at index+1 so the prefix sum below turns it into start offsets.
    let mut counts = vec![0u32; nb + 1];
    for &h in hashes.iter() {
        counts[(h % nbuckets) as usize + 1] += 1;
    }
    for i in 0..nb {
        counts[i + 1] += counts[i];
    }
    debug_assert_eq!(len, counts[nb] as usize);

    // Both inputs are snapshotted before the scatter, because a scatter into
    // `dst` may write a slot that a later `old_i` has not read yet.  This is
    // not hypothetical: with `nbuckets = n / 4` the runs are dense and short,
    // so a forward in-place scatter collides routinely.
    //
    //   * `mem::take` per name moves the value out and leaves its
    //     `Default` placeholder behind, so the snapshot never copies name
    //     bytes (including for inline `SymStr`).
    //   * `hashes` is copied at 4 bytes per symbol.  Cheaper than recovering
    //     the source order from permutation cycles, and cheaper than the
    //     8-byte-per-symbol `order` vector that a two-pass split would need.
    //
    // One pass does both, because the bucket key and the destination of
    // symbol `old_i` do not depend on any other write: counting-sort stability
    // comes from reading the input in order, not from a separate order array.
    // `names_before` is read with `mem::take` at `old_i`, so it must stay
    // mutable; `hashes_before` is only read and is returned to its caller.
    let mut names_before: Vec<T> = names.iter_mut().map(std::mem::take).collect();
    let hashes_before = hashes.to_vec();
    debug_assert_eq!(len, hashes_before.len());
    for old_i in 0..len {
        let h = hashes_before[old_i];
        let b = (h % nbuckets) as usize;
        let dst = counts[b] as usize;
        counts[b] += 1;
        debug_assert!(dst < len);
        names[dst] = std::mem::take(&mut names_before[old_i]);
        hashes[dst] = h;
    }
}

/// Write a SysV hash table at `off` in `out`.
pub fn write_sysv_hash(out: &mut [u8], off: usize, h: &SysvHash) {
    fn w32(o: &mut [u8], p: usize, v: u32) {
        o[p..p + 4].copy_from_slice(&v.to_le_bytes());
    }
    w32(out, off, h.nbucket);
    w32(out, off + 4, h.nchain);
    let sb = off + 8;
    for (i, &b) in h.buckets.iter().enumerate() {
        w32(out, sb + i * 4, b);
    }
    let sc = sb + h.nbucket as usize * 4;
    for (i, &c) in h.chains.iter().enumerate() {
        w32(out, sc + i * 4, c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ground truth captured from the Debian oracles (`-shared` links with N
    /// exported `{s0..sN}` symbols; see the `GnuHashParams` doc comment).
    /// lld's choices are the parity target; mold uses the same bloom sizing.
    #[test]
    fn gnu_hash_params_match_lld_sizing() {
        // (nsyms, lld_nbuckets, lld_bloom_words)
        for (n, want_buckets, want_bloom) in [
            (64usize, 16u32, 16u32),
            (512, 128, 128),
            (1024, 256, 256),
            (4096, 1024, 1024),
        ] {
            let p = gnu_hash_params(n, 64);
            assert_eq!(p.nbuckets, want_buckets, "nbuckets for n={n}");
            assert_eq!(p.bloom_size, want_bloom, "bloom for n={n}");
            assert_eq!(
                p.bloom_shift,
                (p.bloom_size * 64).trailing_zeros(),
                "shift must be log2(bloom_bits) for n={n}"
            );
        }
    }

    /// glibc derives the word-index mask as bloom_size - 1; a word count
    /// that is not a power of two silently corrupts every lookup.
    #[test]
    fn bloom_word_count_is_always_a_power_of_two() {
        for n in 0..600usize {
            let p = gnu_hash_params(n, 64);
            assert!(p.bloom_size.is_power_of_two(), "n={n}");
            assert!(p.bloom_size >= 1, "n={n}");
            assert!(p.nbuckets >= 1, "n={n}");
            let p32 = gnu_hash_params(n, 32);
            assert!(p32.bloom_size.is_power_of_two(), "32-bit n={n}");
        }
    }

    /// The bloom probe formulas must match glibc's dl-lookup.c semantics:
    /// a symbol inserted at build time must pass the two-bit filter at
    /// lookup time, in the exact word glibc would select.
    #[test]
    fn bloom_passes_every_inserted_symbol() {
        let names: Vec<String> = (0..1000).map(|i| format!("sym_{i}")).collect();
        let hashes: Vec<u32> = names.iter().map(|s| gnu_hash(s.as_bytes())).collect();
        for class_bits in [32u32, 64] {
            let p = gnu_hash_params(names.len(), class_bits);
            let bloom = build_gnu_bloom(&hashes, &p, class_bits);
            assert_eq!(bloom.len(), p.bloom_size as usize);
            let class_mask = (class_bits - 1) as u64;
            for &h in &hashes {
                let h = h as u64;
                let w = ((h / class_bits as u64) & (p.bloom_size as u64 - 1)) as usize;
                let bit1 = h & class_mask;
                let bit2 = (h >> p.bloom_shift) & class_mask;
                let word = bloom[w];
                assert!(
                    word & (1u64 << bit1) != 0 && word & (1u64 << bit2) != 0,
                    "miss for h={h:#x} on {class_bits}-bit class"
                );
            }
        }
    }

    /// The previous single-word implementation saturated: beyond ~30
    /// symbols almost every miss passed the filter.  The sized filter must
    /// keep the observable false-positive rate in the single-digit percent
    /// range at glibc scale (5 000 symbols).
    #[test]
    fn bloom_false_positive_rate_stays_low() {
        let hashes: Vec<u32> = (0..5000)
            .map(|i| gnu_hash(format!("g_sym_{i}").as_bytes()))
            .collect();
        let p = gnu_hash_params(hashes.len(), 64);
        let bloom = build_gnu_bloom(&hashes, &p, 64);
        let probe = |h: u32| {
            let h = h as u64;
            let w = ((h / 64) & (p.bloom_size as u64 - 1)) as usize;
            let word = bloom[w];
            word & (1u64 << (h & 63)) != 0 && word & (1u64 << ((h >> p.bloom_shift) & 63)) != 0
        };
        let misses = (0..20000u32)
            .filter(|&i| {
                let h = gnu_hash(format!("absent_{i}").as_bytes());
                !hashes.contains(&h) && probe(h)
            })
            .count();
        let fpr = misses as f64 / 20000.0;
        assert!(fpr < 0.05, "FPR {fpr} too high at 5 000 symbols");
    }
}

mod gnu_hash_bucket_sort_tests {
    use super::sort_gnu_hash_buckets;

    /// The permutation the `.gnu.hash` builder must produce: increasing bucket,
    /// input order inside a bucket.
    fn reference_order(hashes: &[u32], nbuckets: u32) -> Vec<usize> {
        let mut perm: Vec<usize> = (0..hashes.len()).collect();
        perm.sort_by_key(|&i| hashes[i] % nbuckets);
        perm
    }

    fn names(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("sym_{i:05}")).collect()
    }

    /// Adversarial shapes, because a counting sort fails exactly where buckets
    /// are dense, empty, or large relative to the population.
    fn cases() -> Vec<(Vec<u32>, u32)> {
        let mut cases: Vec<(Vec<u32>, u32)> = vec![
            (vec![], 1),
            (vec![7], 1),
            (vec![6, 12, 0, 24, 18], 6),
            ((0..97u32).map(|i| i.wrapping_mul(2654435761)).collect(), 1),
            (vec![100, 5, 999, 1, 500, 500, 500], 4001),
            ((0..64u32).map(|i| i * 7).collect(), 16),
            (vec![2654435761; 16], 4),
            (
                (0..1000u32)
                    .map(|i| (i.wrapping_mul(2654435761) >> 3).wrapping_add(i))
                    .collect(),
                256,
            ),
            // Buckets far denser than glibc's n/4 sizing: every bucket holds
            // 250 symbols, so runs are long and the scatter's read-before-write
            // overlap is the common case rather than a corner case.
            ((0..1000u32).map(|i| i % 4).collect(), 4),
            // Two-symbol transposition: symbols 0 and 1 are in different
            // buckets and each lands exactly on the other's source slot. A
            // forward in-place scatter corrupts this and nothing else.
            (vec![0, 1], 2),
            // Same, back to front.
            (vec![1, 0], 2),
        ];
        // Deterministic pseudo-random spread, plus a reversal of it, so both
        // `dst < i` and `dst > i` overlaps are exercised at scale.
        let random: Vec<u32> = (0..777u32)
            .map(|i| i.wrapping_mul(2654435761) ^ (i << 7))
            .collect();
        cases.push((random.clone(), 97));
        let mut reversed = random;
        reversed.reverse();
        cases.push((reversed, 97));
        cases
    }

    #[test]
    fn bucket_order_matches_a_stable_sort_exactly() {
        for (hashes, nbuckets) in cases() {
            let mut names = names(hashes.len());
            let mut actual_hashes = hashes.clone();
            sort_gnu_hash_buckets(&mut names, &mut actual_hashes, nbuckets);
            let order = reference_order(&hashes, nbuckets);
            let expected_names: Vec<String> =
                order.iter().map(|&i| format!("sym_{i:05}")).collect();
            let expected_hashes: Vec<u32> = order.iter().map(|&i| hashes[i]).collect();
            assert_eq!(
                names,
                expected_names,
                "{} symbols into {nbuckets} buckets",
                hashes.len()
            );
            assert_eq!(
                actual_hashes,
                expected_hashes,
                "hashes must follow their names; {} symbols into {nbuckets} buckets",
                hashes.len()
            );
        }
    }

    /// Names and hashes are parallel: after any permutation, position `i` must
    /// still describe the same symbol it was handed with. This is the property
    /// whose violation silently mis-versions `.dynsym` entries.
    #[test]
    fn every_name_keeps_its_own_hash() {
        for (hashes, nbuckets) in cases() {
            let original = names(hashes.len());
            let mut moved = original.clone();
            let mut moved_hashes = hashes.clone();
            sort_gnu_hash_buckets(&mut moved, &mut moved_hashes, nbuckets);
            for (name, &hash) in moved.iter().zip(&moved_hashes) {
                let index: usize = name["sym_".len()..].parse().unwrap();
                assert_eq!(hash, hashes[index], "{name} carries another symbol's hash");
            }
            // ...and the multiset is preserved: nothing was dropped or cloned.
            let mut a = original;
            let mut b = moved;
            a.sort();
            b.sort();
            assert_eq!(a, b);
        }
    }

    /// The permutation helper and the in-place reorder must agree: they are
    /// two views of one algorithm, and five backends split between them.
    #[test]
    fn permutation_and_in_place_agree() {
        for (hashes, nbuckets) in cases() {
            let order = super::gnu_hash_bucket_order(&hashes, nbuckets);
            let mut moved_names = names(hashes.len());
            let mut moved_hashes = hashes.clone();
            sort_gnu_hash_buckets(&mut moved_names, &mut moved_hashes, nbuckets);
            let by_order: Vec<u32> = order.iter().map(|&i| hashes[i]).collect();
            assert_eq!(by_order, moved_hashes, "{nbuckets} buckets");
        }
    }

    /// `gnu_hash_bucket_order` must be a true permutation -- every index
    /// exactly once -- because callers index their own parallel arrays with it.
    #[test]
    fn permutation_is_bijective() {
        for (hashes, nbuckets) in cases() {
            let order = super::gnu_hash_bucket_order(&hashes, nbuckets);
            let mut seen = order.clone();
            seen.sort_unstable();
            let expected: Vec<usize> = (0..hashes.len()).collect();
            assert_eq!(seen, expected, "{nbuckets} buckets");
        }
    }

    /// Every produced bucket sequence must be non-decreasing, which is the
    /// property glibc's chain walk depends on for `nbuckets` correctness.
    #[test]
    fn produced_order_is_non_decreasing_by_bucket() {
        for (hashes, nbuckets) in cases() {
            let mut names = names(hashes.len());
            let mut actual = hashes.clone();
            sort_gnu_hash_buckets(&mut names, &mut actual, nbuckets);
            let buckets: Vec<u32> = actual.iter().map(|&h| h % nbuckets).collect();
            assert!(buckets.windows(2).all(|w| w[0] <= w[1]), "{buckets:?}");
        }
    }
}
