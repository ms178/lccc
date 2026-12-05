# Next-50 bounded library effect ledger

Base `dfb6a4e523fa0aa6e92cb0746b3d8571cbd3f357`; this is not the previous 25-effect batch.
**50 distinct rules implemented; complete green implementation/transport audit at `f332609`.**
The exact final delivery-head check/annotation audit is tracked in PR #1232.

An effect is a separately observable library transformation rule, not a test assertion,
ISA width, spelling alias or benchmark repetition. The 60 fixtures below group to 50 rules.
In particular, reflexive comparisons and zero string copies group their aliases; an
end-copy is separate from a destination-returning copy only where the new end-address
computation is actually observed. Bounded formatting is separate because write extent
and untruncated count differ; these are explicit output/guard-page controls, not labels.
No root parent programme or historical runtime gap is declared fully closed.

Every listed fixture retains its original call on the preserved base at O2 on all
four drivers, removes/replaces it in the new applicable mode, and retains it when
this pass is disabled. Global/per-name/no-hosted policy and prototype/ABI controls
apply throughout. Native value/extent gates use real libc; cross execution uses
separate bounded helpers and is not a full libc oracle. All 50 rules are detected
by one **compound** compiled mutation (54 value failures and six mechanism-only
failures over 60 fixtures); this is not fifty independent mutation builds.

Ratios below are candidate/disabled medians from the **complete hosted exact-trio
measurement receipt at `f3326097bdd9`**, on a virtual Xeon Platinum 8573C,
nine randomized paired rounds with GCC 16.2.0 / Clang 23.1.6 / ICX 2026.2.1.
They are bounded microkernel measurements, not application gains. Every raw
sample, checksum, source/compiler/code identity and the earlier local/adverse
experiments remain in
[`engineering/evidence/backlog-next50`](../../engineering/evidence/backlog-next50).
The measurement job is not a substitute for the full final-head CI audit.

| ID | New observable rule / grouped fixtures | Proof boundary / adverse control | Hosted ratio | Mutation detects |
|---|---|---|---:|---|
| LF-01 | **Clamp a known string length at a constant bound.** `bounded_literal` | Embedded NUL, high bytes, all bounds; unknown/negative bounds refuse | 0.402 | value |
| LF-02 | **Erase a zero-bound string scan without reading its pointer.** `bounded_zero` | Argument increments survive; nonzero dynamic pointers remain unknown | 0.364 | value |
| LF-03 | **Find the first matching execution byte, including the terminator.** `first_byte`, `first_nul` | All unsigned byte conversions; absent-byte NULL; first/last differ | 0.336 | value |
| LF-04 | **Find the last matching execution byte before/at the terminator.** `last_byte`, `last_high` | Repeated/high bytes; embedded NUL; reverse-search semantics | 0.365 | value |
| LF-05 | **Search exactly the known raw-storage prefix, across embedded NULs.** `raw_bytes`, `raw_absent` | Out-of-storage lengths refuse; bytes after a string NUL stay visible | 0.361 | value |
| LF-06 | **Return NULL for a zero-byte memory search.** `raw_zero` | All argument side effects remain; one/nonzero bounds differ | 0.335 | value |
| LF-07 | **Resolve an all-literal substring position using a linear search.** `substring` | Exhaustive small words and long repeated prefixes; absent/empty cases | 0.269 | value |
| LF-08 | **Return the dynamic haystack for an empty substring.** `substring_empty` | Unknown/nonempty needles refuse; pointer identity checked | 0.365 | value |
| LF-09 | **Resolve the first byte belonging to a literal set.** `set_search` | Unsigned byte membership; not substring/prefix semantics | 0.287 | value |
| LF-10 | **Return NULL when the search set or haystack is empty.** `set_empty`, `set_empty_haystack` | Both empty-input directions grouped; dynamic nonempty controls | 0.365 | value |
| LF-11 | **Count a known initial run contained in an accept set.** `accept_span` | Stops at first excluded byte/NUL; high-byte and empty sets | 0.251 | value |
| LF-12 | **Produce zero for an empty accept set on a dynamic string.** `accept_empty` | Unknown nonempty sets retained; no inferred length | 0.366 | value |
| LF-13 | **Count a known initial run excluded from a reject set.** `reject_span` | Stops at first included byte/NUL; opposite membership predicate | 0.239 | value |
| LF-14 | **Produce zero for an empty haystack with a dynamic reject set.** `reject_empty_haystack` | Dynamic nonempty haystack cannot use this proof | 0.297 | value |
| LF-15 | **Prove equality for two identical pointer operands.** `same_string`, `same_bounded_string`, `same_memory`, `same_bcmp` | strcmp/strncmp/memcmp/bcmp grouped; unknown distinct pointers refuse | 0.334 | value |
| LF-16 | **Prove equality for a zero comparison extent.** `zero_compare`, `zero_bounded_compare` | Memory/string spellings grouped; argument evaluation retained | 0.398 | value |
| LF-17 | **Remove a move whose source and destination are the same.** `same_move` | Overlap-safe memmove only; not an overlap inference for memcpy | 0.226 | value |
| LF-18 | **Return the original destination for a zero-length raw end-copy.** `zero_endcopy` | No source read; raw copied-length/end result differs for nonzero n | 0.286 | value |
| LF-19 | **Remove a zero-bound string copy/end-copy with no padding.** `zero_string_copy`, `zero_string_endcopy` | strncpy/stpncpy grouped at zero; positive bounds require write proofs | 0.337 | value |
| LF-20 | **Remove appending an empty source to a valid dynamic string.** `empty_append`, `empty_bounded_append` | strcat/strncat grouped; nonempty source not generalized | 0.118 | value |
| LF-21 | **Remove bounded append with zero bound and unknown source.** `zero_append` | Distinct from proving source empty; no destination contents changed | 0.307 | value |
| LF-22 | **Fold queries reached through checked native-width literal offsets.** `offset_length` | Every intermediate address bound; narrowing, wrap, duplicates and asm invalidation | 0.402 | value |
| LF-23 | **Prove strncmp equality over just the compared literal prefixes.** `bounded_equal_literals` | Unequal literal magnitude remains unfurled; tails beyond n irrelevant | 0.336 | value |
| LF-24 | **Return the haystack when it is also the substring.** `self_substring` | Identity rather than a set membership/length result | 0.216 | value |
| LF-25 | **Produce zero when string and reject set are identical.** `self_reject` | No inference for two merely similar unknown strings | 0.255 | value |
| LF-26 | **Select pointer or NULL from the first byte for a self set-search.** `self_set` | Empty string returns NULL, not the pointer; all byte values checked | 0.308 | value |
| LF-27 | **Replace self accept-span by a separately permitted length query.** `self_span` | TU/CLI withdrawal of strlen retains the original strspn | 0.706 | mechanism |
| LF-28 | **Turn NUL character search into length plus original pointer.** `nul_scan` | strchr/strrchr share rule; replacement permission and pointer provenance | 0.911 | mechanism |
| LF-29 | **Replace a singleton set search with character search.** `singleton_set` | Non-singleton/unknown sets refuse; strchr and transitive strlen policy | 0.842 | mechanism |
| LF-30 | **Replace a one-byte substring search with character search.** `singleton_substring` | Longer substring semantics remain separate; replacement policy | 0.768 | mechanism |
| LF-31 | **Store a bounded known string and terminator, return destination.** `literal_copy` | Exact write extents, source bytes, boundary pages and size budget | 0.364 | value |
| LF-32 | **Store known string and expose its terminator address.** `literal_endcopy` | Observable NUL-address result, not another name for destination return | 0.335 | value |
| LF-33 | **Materialize a bounded literal prefix plus required zero padding.** `bounded_literal_copy` | Truncated, exact and padded lengths; no write outside n bytes | 0.309 | value |
| LF-34 | **Materialize bounded copy/padding and return min(length,n) end.** `bounded_literal_endcopy` | Truncated end versus first NUL result is independently exercised | 0.366 | value |
| LF-35 | **Expand bounded raw copy and compute copied-extent end pointer.** `small_memory_endcopy` | Unknown source contents, exact n bytes, source preservation, size refusal | 0.307 | value |
| LF-36 | **Load unsigned bytes and form a one-byte ordering result.** `one_byte_compare` | Memory/strncmp/bcmp forms grouped; exhaustive 256 by 256 domain | 0.336 | value |
| LF-37 | **Compare a dynamic first byte with an empty string in either order.** `empty_string_compare` | Unsigned promotion and operand direction; all 256 byte values | 0.364 | value |
| LF-38 | **Replace length used only as zero/nonzero with its first byte.** `length_zero_test` | Full-value return/store/copy/arithmetic/ordered comparison disqualifies | 0.400 | value |
| LF-39 | **Compare one byte with converted needle and select original pointer.** `one_byte_search` | Negative/out-of-range character conversion; page-edge single byte | 0.501 | value |
| LF-40 | **Emit a percent-free format literal and its exact count.** `literal_format` | Percent directives and unsupported shapes refuse; terminator/write extent | 0.089 | value |
| LF-41 | **Render percent-c including zero/high characters and return one.** `character_format` | Promoted int to unsigned byte; argument effects and two-byte boundary | 0.066 | value |
| LF-42 | **Render exact percent-s of a known string and return its length.** `string_format` | Unknown strings/other format shapes refuse; NUL and buffer checks | 0.051 | value |
| LF-43 | **Bound literal-format writes but return untruncated length.** `bounded_literal_format` | Zero/short/full output bounds; sentinel and guard-page extents | 0.088 | value |
| LF-44 | **Render character under a bound including bound one/zero.** `bounded_character_format` | Bound one stores only NUL; zero stores nothing; return still one | 0.068 | value |
| LF-45 | **Bound percent-s output independently of its full return length.** `bounded_string_format` | Truncation and bound zero distinct from unbounded percent-s rule | 0.050 | value |
| LF-46 | **Erase fread with zero size or count without stream/buffer changes.** `zero_read` | Stream EOF/error/position and buffer bytes; unknown nonzero extents remain | 0.285 | value |
| LF-47 | **Erase fwrite with zero size or count without output/stream changes.** `zero_write` | No output side effect; stream/buffer checks, builtin-policy negatives | 0.336 | value |
| LF-48 | **Remove free of a proven null pointer only with unused Void result.** `null_free` | Unused dummy destination and no destination; every surviving use blocks | 0.335 | mechanism |
| LF-49 | **Replace rejection of an empty set with permitted strlen.** `empty_reject_set` | Original strcspn retained when synthesized strlen is forbidden | 0.698 | mechanism |
| LF-50 | **OR exact-range word/byte XORs when only equality is observed.** `word_equality` | Full-value observations refuse; unaligned inputs, every mismatch, guard pages | 0.334 | value |
