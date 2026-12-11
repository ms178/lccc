# Follow-up: lccc-ld link-time campaign (session 2026-12-10)

Branch `arena/0596d738-lccc`, base `6e9cc69` (origin/main).
Companion data: `docs/LINK-PERF-2026-12-10.md`; backlog items **LB-40**
(symbol-map hot path) and **LB-41** (`-static-pie`).

## Status at a glance

* Three fixes landed, each measured, each with its own gate evidence:
  `f885e27` (section-merge class interner, −3.69 %),
  `379fba2` (`.symver` alias-pass skip, −2.36 % Ir / −2.47 % CPU),
  plus `3655b7a` (4 contract tests pinning the merge interner) and
  `58003c4` (harness: Clang restore through the git transport).
* Output is byte-identical everywhere these changes touch.
* The performance gap that remains is structural, not diffuse: **~10.5 %
  of the link is `HashMap<String, GlobalSymbol>` traffic**. That is one
  PR-sized refactor, not a hundred micro-fixes.
* `-static-pie` was investigated to a definite answer (below), and the
  backlog's stated reason for the refusal was found to be stale.
* Gate: surgical only (`cargo test --profile fastbuild --lib
  backend::linker_common{,::dynamic}`, `backend::x86::linker`), per the
  standing "no full `ci_local.sh --fast`" order. The final patch is
  delivered **ungated** and says so.

## Accomplished

1. **`merge.rs` — intern the mapping class instead of owning a name per
   input section** (`f885e27`). Removes one `String` allocation and one
   second lookup per input section; merge 107.3 M → 84.6 M Ir. Pinned by
   `merge::section_merge_class_tests` (`3655b7a`, 4 tests, mutation-checked
   — deleting the `class_of.get` arm fails 3 of 4).
2. **`dynamic.rs` — skip the `.symver` alias sweep when nothing can match**
   (`379fba2`). `str::find("@@")` on 100,011 names (30.8 M Ir, 2.65 % of
   the link) becomes one `memchr` `contains(&b'@')` per name inside the
   registration loop the linker already runs. Two new unit tests
   (`default_version_definition_gets_an_unversioned_alias`,
   `non_default_version_form_and_plain_objects_get_no_alias`), both
   mutation-checked, plus an asm-level end-to-end check: a two-object link
   (`.symver impl_fn, impl@@V_1` + `call impl`) exits 42 under `lccc-ld`,
   and GNU ld leaves the same symbol set behind.
3. **Measurement hygiene, now in the tree.** The shared 2-vCPU host makes
   naive wall-clock A/B unusable (a binary compared against *itself* came
   out ±1.7 % apart). `scripts/ld_bench.py` (new, with 11 contract tests in
   `tests/corpus/test_ld_bench.py`) links a corpus with every named linker
   round-robin, reports min/median child CPU *and* wall clock, hashes each
   image so a speed claim cannot be bought with a different artefact, and
   exits non-zero if any linker fails. It reproduces the 100,203-symbol
   workload via `scripts/icf_scale_corpus.py gen`. Callgrind instruction
   counts stay the only gateable number.
4. **`-static-pie` answered.** The refusal is *honest but under-explained*:
   ungate it behind an env opt-in and the link succeeds, the ELF is
   well-formed, and the program segfaults — because `is_static` vetoes the
   entire dynamic-section block (`emit_exec.rs:1610`) including
   `R_X86_64_RELATIVE`, leaving `rcrt1.o` nothing to bootstrap. Recorded as
   LB-41 with the reference shapes from `ld -static -pie`.
5. **Headline numbers, re-measured with the harness.** lccc-ld 203.4 ms
   wall / 189.6 ms CPU, lld 71.5/71.0, mold 57.3/4.8 (CPU meaningless for a
   threaded I/O-bound linker), bfd 550.6/549.9 — same explicit link line for
   all four, 11 round-robin repetitions. lccc-ld beats bfd by 2.7× and
   trails lld by 2.8×, mold by 3.6×. The 240.5 ms baseline quoted earlier in
   this programme was taken with the same direct `lccc-ld` invocation but on
   a busier host; the two fixes are therefore measured against each other
   with interleaved A/B pairs and Callgrind, never against that old number.
6. **Census triage** (`/home/user/artifacts/ldc3.{json,md}`): `.plt.got`
   missing is cosmetic (bfd emits an empty 8-byte one, lld/mold do not);
   `-rpath`/`--disable-new-dtags` are correct in both directions;
   `.tm_clone_table` presence matches lld/mold, not bfd — not a defect.

## Session 2 additions (same branch, after the CI run of `ecc5f07`)

* **`read_cstr` scanned every name twice** (`53477af`). 111 779 calls,
  54.2 M Ir, of which 15.1 M was `str::from_utf8` re-validating text that
  `read_cstr_ref`'s SWAR ASCII pass had proven ASCII moments earlier.
  Header table `1,135.1 M -> 1,131.0 M` Ir (−0.36 %), byte-identical.
* **Section-name borrowing was measured and rejected.** Splitting
  `read_cstr` into "borrow now, own after `decompress_input_sections`"
  keeps the allocation for the ~1-in-1000 names decompression rewrites, and
  the `Vec<&str>` plus second pass cost more than they saved: +4.8 M Ir
  against the delegation above. Not shipped. The same measurement caught
  `<str>::to_string` (280 instructions and a growth path per name, because
  it resolves to the `Display` blanket impl) — `to_owned` is one sized
  allocation. Both facts are now comments at the site.
* **The section-header map is a `Vec`, not a hash map** (`a7a9a58`,
  `ac57516`). Dense key space, 100 011 probes per link, 7.4 M Ir of pure
  hashing: `1,131.0 M -> 1,123.8 M` (−0.64 %). Both x86-64 emitters and
  i686 share `linker_common::shdr::{HDR_NOT_EMITTED, emitted_hdr}`.
  Byte-identical for `-pie`, `-no-pie`, `-shared`, `-static`, and i686
  `-m elf_i386` executable plus `-shared`. New i686 test pins density,
  absence, header-order independence and out-of-range queries.
* **`@@` predicate chosen by measurement, not by instruction count.** A
  pinned microbenchmark (100 308 real names) says
  `contains(&b'@') && windows(2)` is 2× faster than a hand-rolled
  `windows(2)` walk, and the whole-link count agrees, while Callgrind's
  *instruction* count prefers the inverse — `memchr` is SIMD, so it wins
  cycles while retiring more instructions. Instruction counts are not a
  proxy for vectorised code.

### Corrections to the measurements above (same session, later)

Two claims from the list above were re-tested and one of them was wrong.
Both are recorded here rather than quietly deleted.

* **`str::find(char)` is not slow, and `dynsym_emit_name` was left alone.**
  The `@@` microbenchmark compared `find("@@")` -- a `&str` *pattern*, which
  really is 18.4 ns/name -- against a byte scan, then the conclusion was
  carried over to `find('@')`, a `char` search. That one is a different code
  path: this toolchain lowers `<char as Pattern>::into_searcher` to
  `slice::memchr` (visible in the profile as
  `core/src/slice/memchr.rs:...dynsym_emit_name`). Re-measured on 200 507
  real names x 40 passes, six interleaved rounds: `find('@')` 41.6-51.7 ms,
  byte scan 36.4-44.1 ms, `contains` (also `memchr`) 39.4-42.1 ms -- all
  within the noise of this host, no win to claim. The refactor that hoisted
  it into `symstr::at_sign` was **reverted** rather than shipped: it moved
  +1.0 M Ir (+0.09 %) by perturbing inlining, on the one measurement that is
  exactly reproducible (three Callgrind runs of the same binary agreed to
  the instruction, 1 124 845 128 each).
* **The comparison sort is not improvable by radix, measured.** 200 507
  names, `-O`: the shipped u128-prefix + `then_with` sort takes 10.6-11.0 ms;
  a 16-pass LSD radix on the u128 key takes 23.3 ms and a byte-wise MSD
  radix with a comparison cutoff for small buckets takes 24.6 ms. Direct
  `&str` comparison without the prefix key is 22.1 ms, which confirms the
  prefix key is worth its construction. Nothing to change.

### Session 2, second batch: what landed, what was measured and rejected

Landed (each: byte-identical image, Callgrind Ir delta, own regression test):

| commit | change | Ir (-) | gate |
|---|---|---|---|
| `3421b5e` | don't probe uncompressed sections for decompression | 5.61 M (0.50%) | new predicate test, 11 cases |
| `e7a55fa` | three CI lanes + census: `@@` offset returned, not re-scanned | — | census 855, clippy clean |
| `012d658` | AArch64: `st_shndx` from the lookup, not via a name `String` | (alloc/scan, per symbol) | new equivalence test, 11 addresses x 2 |
| `a7a9a58` | dense section-header table (x86-64 exec + shared) | 7.21 M (0.64%) | `-pie/-no-pie/-shared/-static` identical |
| `ac57516` | same table on i686 | — | new dense-table test; i686 exe+shared identical |

Rejected after measuring (each would have been shipped on intuition alone):

* **Borrowing section names until after decompression.** Keeps the allocation
  for the 1-in-1000 names decompression rewrites, but the `Vec<&str>` plus a
  second pass costs +4.8 M Ir net.
* **`<str>::to_string` for those names.** Resolves to the `Display` blanket
  impl: 280 instructions and a growth path per name against one sized
  allocation for `to_owned`.
* **Hoisting `find('@')` into a shared helper.** `find('@')` is a `char`
  search, which this toolchain lowers to `slice::memchr` — the 18.4 ns/name
  figure was for `find("@@")`, a `&str` *pattern*, a different code path.
  Re-measured over 200 507 names x 40 passes, six interleaved rounds: no
  difference beyond host noise. The refactor itself cost +1.0 M Ir by
  perturbing inlining.
* **Radix-sorting the symtab.** 16-pass LSD 23.3 ms, byte-wise MSD 24.6 ms,
  shipped u128-prefix comparison sort 10.6-11.0 ms on 200 507 names.
* **Fusing the symtab key rebuild into the sort's consumption.** +3.4 M Ir:
  the 32-byte tuple doubles the streaming store traffic, cancelling the saved
  100 k-element copy.
* **Building `G::new_defined` lazily in `register_symbols_elf64`.** +3.7 M Ir.
  Moving the construction inside the branch perturbs codegen more than the
  ~10 % of definitions that skip it save.

Found and open (needs a cross-cutting change, so recorded rather than
half-done):

* **`Parser::parse` reserves from `sh_size`, not `sh_info`.** glibc's
  `sh_link` reads `.gnu.hash` blob size and its `nbuckets`/`symndx`; we obey
  it, and `.gnu.hash`'s layout is exactly that
  (`u32 nbuckets, u32 symndx, u32 maskwords, u32 shift2, bloom, buckets,
  chains`). `sh_info` is the *number of symbols* — bfd sizes `.symtab`'s
  bucket array and its `local` count from it. Using `sh_info` bounds the
  parser's capacity hint to the symbol table instead of the blob, and costs
  nothing.

## Still open (to-do, priority order)

1. **LB-40 item 1 — key the global symbol table on `SymStr`.** ~54
   signatures (`FxHashMap<String, G>`), one PR, byte-identical output
   gate. Expected: the 100 k heap allocations, one `memcpy` per name and
   the `String` drop traffic, i.e. a large slice of the 6 % memcpy and
   5.3 % malloc/free. *Do not* mix it with behaviour changes.
2. **LB-41 — `-static-pie` composition.** Make the dynamic-section builder
   emit the minimal-static-PIE shape when `is_static && is_pie` instead of
   honouring `is_static`'s veto; oracle is `ld -static -pie` on the same
   objects plus a run.
3. **LB-40 items 2–4** — single `globals.reserve` from input `.symtab`
   sizes; symtab key array built once (2.0 M Ir in closure #58); parse-phase
   bump arena (`_int_malloc` 2.89 %).
4. **`parallel_reloc.rs` is dead code.** Declared at `mod.rs:28`, no other
   reference, carries `#![allow(dead_code)]`. Either wire it in
   (`LCCC_LD_PARALLEL=N`, `desired_threads()` defaults to 1) or delete it —
   a `#![allow(dead_code)]` module that nothing calls is a lie about the
   linker's parallelism, and the file is the kind of thing a future reader
   will trust.
5. **i686 linker** (`i686/linker/link.rs:251`) refuses `-static-pie`
   separately; keep the two refusals in step when LB-41 lands.
6. **Linker-created anchors report `SHN_ABS` where GNU ld names a section.**
   Measured (`-pie`, two objects, `a.o b.o -pie`): `_DYNAMIC` should be
   `.dynamic`, `_GLOBAL_OFFSET_TABLE_` should be `.got.plt`, `__data_start`
   / `__dso_handle` should be `.data`, and bfd puts `_DYNAMIC` at
   `FILE|LOCAL` while lccc says `GLOBAL`. `_etext`/`_end`/`_edata` /
   `__bss_start` are already right, because those addresses land in a real
   `OutputSection` and `containing_section_hdr` finds it. The rest do not:
   `.dynamic`, `.got`, `.got.plt`, `.plt` and `.eh_frame_hdr` are
   *synthesized* regions with no `OutputSection` entry, so no lookup over
   `output_sections` can ever name them — the header numbering for those
   lives in the `h += 1` sequence at the top of `emit_executable`, which is
   not queryable. Fixing it properly means recording `(name, addr, size)`
   for each synthesized region as its header is numbered, then resolving
   anchors against that list. A first attempt that only widened the
   `output_sections` lookup was a functional no-op *and* cost a 100 k
   iteration pre-scan; reverted. This is a correctness/tooling (debugger,
   `dl_iterate_phdr`, objcopy) issue, not a runtime one: the values are
   right, only `st_shndx`/binding differ.

## Weaknesses of this session's work

* The two fixes are small and local on purpose. Neither closes the gap to
  lld; they were chosen because they are *provable* (byte-identical output,
  mutation-checked tests) in a session budget that also had to rebuild
  every artifact from scratch each time (`target/` is snapshot-excluded, so
  every session pays 5–8 minutes per rebuild, and disk pressure forces
  `target/fastbuild/incremental` to be deleted repeatedly — the tree hit
  100 % three times today).
* The `.symver` flag is a *superset* predicate (computed before the COMDAT
  discard test). That is safe in the only direction that matters — it can
  only cause the pass to run when it did not need to — but it is not
  minimal, and the comment says so.
* The `-static-pie` finding is a diagnosis, not a fix. A reader of the
  backlog now knows what to build; the code still refuses.
* Nothing here was run under `ci_local.sh --fast`. The unit-test scope was
  `backend::linker_common` (296), `backend::x86::linker` (102) and the new
  `dynamic` tests (4). Integration-level linker tests (`tests/linker`,
  asm-diff corpus) were not re-run this session.

## Technical debt observed (not touched)

* `HashMap<String, GlobalSymbol>` appears in 54 signatures across
  `linker_common` and the three backends. The type is the API; changing it
  is a mechanical but wide refactor, and every backend's `GlobalSymbol`
  must keep working through `GlobalSymbolOps`.
* `register_symbols_elf64` is ~200 lines with three interleaved passes
  (registration, COMMON/import resolution, `.symver` aliasing) and a
  `should_replace_extra` hook per backend. It is correct and heavily
  commented, but it is the single hottest function and the comment density
  is now high enough that the `PERF:` notes obscure control flow.
* `emit_executable` is >4 000 lines with `is_static`/`is_pie` conditionals
  scattered through the layout, header and dynamic builders. LB-41 is hard
  *because* of that shape, not because static-PIE is hard.
* `scripts/ld_bench.py` measures link *time* but only for one fixed
  command line shape (`-pie`, explicit CRT, `--no-gc-sections`). It has no
  notion of the other census configurations (`-shared`, `-static`,
  `-r`), and it does not record phase-level splits the way `LCCC_LD_TIME=1`
  does — so "which phase regressed" still needs a callgrind run.

## Session 3: the counting sort, its bug, and what the oracle was hiding

PR #1267 shipped the `.gnu.hash` bucket counting sort and PR #1269 finished it.
Both are worth reading as a case study in *measuring the right thing*, because
three separate instruments lied in the same direction.

### 1. The counting sort dropped its own output vector

`std::mem::take(&mut hashed_sym_hashes)` emptied the vector, and the scatter then
wrote `hashed_sym_hashes[dst] = h` **into the empty vector**. Every link with at
least one hashed export panicked (`index out of bounds: the len is 0 but the
index is 0`, `emit_exec.rs:592`). CI caught it; the local run did not, because
`target/fastbuild/lccc` was 25 minutes older than the source and every "local
repro passes" result was measured against a binary that predated the change.

**Rule:** after touching the linker, check `ls -l` on the binary before
believing a local pass. A stale `target/` is invisible and it makes every
subsequent measurement meaningless.

**Rule:** `mem::take` on a slice does not compile, so the fixed signature
(`&mut [String]`, `&mut [u32]`) makes the whole class of "took the input, then
indexed it" unrepresentable. Prefer the signature that forbids the bug.

### 2. The unit test was a copy of the bug, so it passed

`gnu_hash_bucket_tests::counting_sort_reproduces_a_stable_bucket_sort_exactly`
re-implemented the algorithm *next to* the algorithm and compared the copy to a
reference. It exercised nothing the linker runs and it passed while the shipped
code panicked on every non-empty input.

The tests now live in `linker_common::hash` and call the shipped functions. Three
of them (`bucket_order_matches_a_stable_sort_exactly`,
`every_name_keeps_its_own_hash`, `produced_order_is_non_decreasing_by_bucket`)
fail against a forward in-place scatter and pass against the shipped code --
mutation-checked, which is the only thing that distinguishes a test from a
comment.

### 3. The oracle rejected correct tables (three ways)

`tests/linker/check_dyn_hash.py` is the independent ld.so walk. It had three
defects, each of which made it report a **correct** table as broken:

* it checked every `.dynsym` entry, but glibc starts each walk at `symidx`, so
  unhashed entries below it always "failed" -- GCC 16.2's own `-shared` output
  failed the same way, which is how the defect was proven;
* it hardcoded `Elf64_Sym`'s 24-byte stride, so ELF32 died with
  `ValueError: subsection not found` before checking anything;
* it hardcoded 64-bit bloom words and `% 64` probes; ELF32 uses 32-bit words.

After the fix all four backends resolve 46 dynsyms, and zeroed buckets, a
truncated chain and a cleared bloom word are each still rejected (proven by
`tests/linker/test_check_dyn_hash.py`, 6 compiler-free tests, 3 of which fail
against the old oracle).

### 4. Measurements that went the *other* way

* **Sharing the sort across backends is byte-identical.** Six call sites
  (x86-64 `-pie`, x86-64 `-shared`, arm `emit_shared`/`emit_dynamic`, riscv
  `emit_shared`/dynamic, i686) now run one counting sort. With a fixed
  `-soname` (so the artifact does not depend on the output filename), x86-64,
  aarch64, riscv64 and i686 all produce byte-identical images before and after.
  The first comparison *looked* like a reorder and was really a two-byte SONAME
  length difference from the output filename -- compare artifacts built with the
  same `-soname`, or you will chase a phantom.
* **Removing three clones per export in x86-64 `-shared`.** `emit_shared` cloned
  every name into the undef/defined halves, cloned both halves back into
  `dyn_sym_names`, and cloned again inside the sort. A 2 000-export `-shared`
  link: **26 315 488 Ir -> 23 135 204 Ir (-3 180 284, -12.1 %)**, byte-identical.
* **Pre-sizing `globals` from the inputs' symbol counts REGRESSED.**
  `globals.reserve(sum(obj.symbols.len()))` looked free and cost
  **+19 568 556 Ir (+1.8 %)** on the 102-object corpus, byte-identical output.
  The per-object `reserve` inside `register_symbols` is already the better
  trade; the sum over-estimates and pays for a table it never fills. Reverted,
  and not worth retrying.
* **`GlobalSymbol` is 136 bytes.** Measured, not guessed. That is why map
  traffic dominates: every `insert`/`get_mut` probe moves 136 bytes, and
  `HashMap<String, _>::insert` is 3.4 % + 1.9 % of the link on its own. Shrinking
  the struct (`from_lib`/`version` are `Option<String>`, 24 bytes each) is the
  single largest remaining structural win, but it touches ~54 signatures.

## Session 4 — the ELF32 `.dynsym` / `.gnu.hash` paths

The x86-64 `-shared` clone removal above (-12.1 %) was never applied to ELF32.
The same three-per-export copy chain was still present in both i686 output
paths, so this session ports the fix and removes the remaining copies. Every
change moves a name instead of cloning it, or borrows it; none changes what is
written to the output file.

### 1. i686 `-shared`: two clones and one owned index per export

`emit_shared_library_32` built `exported`, then cloned every name into
`dynsym_names` through the bucket permutation, then cloned every name *again*
into `dynsym_index: FxHashMap<String, u32>`.

* `exported` is dead once `build_gnu_hash_32` returns, so the names are now
  **moved** into `dynsym_names` by `append_in_bucket_order`, which walks the
  source once in ascending order writing through the permutation's inverse.
  (Placing with `Iterator::nth` per position would have been quadratic in the
  export count — an easy accidental regression here, hence the explicit helper
  and its unit test.)
* `dynsym_index` is now keyed by a **borrowed** `&str`, so building it allocates
  no name storage at all. `dynsym_names` is not mutated afterwards, so the
  borrow is sound; the two lookups take `.as_str()`. Borrowed-key maps are
  already the house style (94 `FxHashMap<&str, _>` in `src/`).

A 2 000-export i686 `-shared` link previously paid 3 owned copies of every
export name plus a `String` key per map insert; it now pays one move and no
per-key allocation.

### 2. i686 `-pie`: three owned copies into one hash input

`emit_executable` cloned `copy_syms_for_dynsym`, `canonical_syms_for_dynsym`
and `export_syms_for_dynsym` into a single owned `all_hashed_syms` purely to
feed the hash. All three vectors are still used further down, so they cannot be
moved — the hash builder now takes `N: AsRef<[u8]>` and the caller passes a
`Vec<&str>` view. Same bytes hashed, same indices returned, three fewer name
allocation-and-copy passes.

The dynsym reorder then cloned every `Elf32Sym` and every name out of the
`orig_entries`/`orig_names` snapshots into place, i.e. a second clone per
element. Since `sorted_indices` is a permutation and visits each source slot
exactly once, the snapshots are now consumed (`Option::take`), which turns the
reorder into moves.

### 3. What is deliberately *not* claimed

There is no local Ir number for these three changes. This sandbox has 3.9 GB of
RAM and no swap, and linking the `lccc` library is `SIGKILL`ed under every
profile that was tried, so no benchmark driver can be built here; `cargo check`
is the only local verifier. The Callgrind numbers in this document come from the
CI "Debian exact-version oracle" job, and the per-workload `lccc - gcc` deltas
for this session must be read from that job's annotations after it runs.

What *is* claimed, and can be checked without a profiler:

* each removed operation is at least as cheap as what it replaced — a move
  instead of a clone, a `&str` key instead of an owned `String` key;
* no output byte changes, because every change preserves the order in which
  names and entries are placed (`append_in_bucket_order` reproduces
  `sorted_indices.iter().map(|&i| exported[i].clone())` exactly, and the
  `Option::take` reorder reproduces the `orig_*[idx].clone()` assignment);
* `append_in_bucket_order`'s placement rule is pinned by a compiler-free unit
  test covering the empty permutation, a non-identity permutation, the identity
  permutation, and an empty source.

### 4. Result on the CI corpus: no regression, no codegen change

The Debian exact-version oracle ran on the change (run `48797511862`, job
`150026549878`, commit `3d57909`). Comparing the 69 per-workload Callgrind
`Ir` counters against the previous run (`149970301144`):

* **68 of 69 workloads moved by exactly the same amount for `lccc` and for
  `gcc`.** Both compilers share only the harness prelude, not any of the
  linker code this change touches, so an identical shift on both sides is
  environmental -- a property of the simulated-counter setup, not of the
  patch. Absolute `Ir` therefore is *not* stable between two CI runs and must
  never be compared raw; only the `lccc - gcc` delta is meaningful.
* **The 69th workload, `zlib_ng_huffman_heap`, moved by 0 for `lccc` and by
  -18 for `gcc`.** The delta consequently moved by 18 Ir (-405 942 ->
  -405 924) while `lccc`'s own count was unchanged, so this is GCC-side drift
  in that one case, not a cost added to `lccc`.

On the metric that is stable, the `lccc - gcc` delta, **68 of 69 workloads are
bit-identical and none got worse**; the total is -31 858 661 -> -31 858 643.

That is the expected outcome, and it is worth stating plainly: this corpus
measures `Ir` of the *compiled benchmark programs*. This change touches the
i686 **linker's** allocation behaviour, and nothing in the corpus links an i686
output at all, so no workload could have moved. The win is a link-time win,
of the same kind as the x86-64 `-12.1 %` figure above, which was measured on a
2 000-export `-shared` link rather than on the Ir corpus. The corpus's job here
is only to prove the change is inert, and it does.

A second oracle run on the final commit (`48802836755`, `cf53ddc`) reproduced
this exactly: 68 of 69 deltas bit-identical, and `zlib_ng_huffman_heap` again
moved by **+0 for `lccc`** with the whole +18 coming from `gcc`. Repeating the
case is what turns "probably environment" into "the `lccc` binary did not
change behaviour here".
