# Toolchain refresh — delivered 2026-12 subset plan

Branch: `backlog/toolchain-refresh-25`, based on `main` at
`bcaefa41c`. The branch contains `b95eafad7` (publish `harness-cache-10` and
refresh pinned oracle caches), the delivery commits, and the 2027-01-01 CI
repair.

This round is a **truthful subset** of the 25-item toolchain-refresh work,
not a claim that all 25 probes landed. The delivered behaviour is measured
against the pinned GCC 16.2.0 oracle and host GCC 16.2.1; every item below has a
live differential case in `tests/regression/check_toolchain_refresh_25.py`.
The result is recorded in [the review](../docs/reviews/toolchain-refresh-2026-12.md)
and [machine-readable evidence](evidence/toolchain-refresh-2026-12/validation.json).

| Area | Delivered contract |
|---|---|
| Cache refresh | `b95eafad7`: current Clang 23.1.8 / QEMU 11.2.0 / kernel-relocs v7.4 / Arm XML 2026-12 / ICX 2026.3 / Valgrind 3.28.1 pins and `harness-cache-10` metadata; obsolete cache-4 references removed from live scripts. |
| Driver mode queries | `-print-multi-directory` follows the last x86 mode flag (`-m32`/`-m16`/`-m64`); new `-print-multi-os-directory` returns canonical GCC 16.2 `../lib64`/`../lib32`. |
| Driver search queries | `-print-search-dirs` derives `install`/`programs`/`libraries` from the installed versioned GCC tree with GNU `=`-prefixed lists. `-print-file-name=`/`-print-libgcc-file-name` search versioned installed GCC directories, including the `x86_64-pc-linux-gnu` i686 multilib layout. |
| PGO honesty | `-fprofile-use` emits GCC-shaped `-Wmissing-profile` with GCC's `.gcda` auxiliary naming rules (compile/link, `-fprofile-dir`, absolute/relative `-o`, `.exe` stripping); native `.profraw` profiles stay silent; an existing GCC `.gcda` is explicitly refused instead of silently used. |
| AutoFDO honesty | `-fauto-profile` distinguishes missing file, bad magic and version mismatch, and explicitly refuses a valid AutoFDO v3 header because summary import is not implemented. |
| Preprocessor warnings | `-Wendif-labels` (default on), `-Wunused-macros` (off by default), macro redefinition diagnostics with token/whitespace equivalence and system-header suppression (including `-isystem` and bundled `include/`); pragma and `-Werror=` handling covered. |
| Inline-asm validation | Direction-modifier ordering, alternative-count mismatch ordering, `#` comment punctuation, named-reference errors, `Z` signed-32-bit immediate range, `V` non-offsettable memory class, `J` 0..63 range, diagnostic anchoring at `asm`. |
| Warning-registry honesty | Only genuinely emitted warning kinds are registered (`EndifLabels`, `UnusedMacros`, `MissingProfile`); unimplemented semantic kinds are not advertised. Malformed `-Wimplicit-fallthrough=` values match GCC driver errors while valid spellings remain explicitly tolerated. |
| Regression gate | `tests/regression/check_toolchain_refresh_25.py` with `--self-test`, wired into hosted CI and `scripts/ci_local.sh` with parity/lane-plan checks passing. |

The 2027-01-01 CI repair refreshed stale active version pins to Clang 23.1.8
and ICX 2026.3, extended system-header suppression to bundled/`-isystem`
headers, guarded the duplicate bundled intrinsic macro, and restored the audit
census and rootfs-policy gates without rebaselining.

## Explicitly deferred (not implemented, not claimed)

- Semantic warning emitters: `-Wredundant-decls`,
  `-Wmissing-variable-declarations`, `-Wdeclaration-after-statement`,
  `-Woverride-init`, `-Wmissing-braces`, `-Wtype-limits`,
  `-Wdouble-promotion`, `-Wimplicit-fallthrough` emission, and `-Wlong-long`.
- C90/pedantic diagnostic parity (`-pedantic`, `-pedantic-errors` extension
  diagnostics).
- Attribute argument validation.
- Valid AutoFDO import and GCC `.gcda` profile import.
- PGO architecture redesign; profile-format versioning/documentation audit.
- `harness-cache-11` immutable pin refresh to Rust 1.101.0 + mold 3.1.0.
- Remaining full GP-17 constraint matrix (`%`-modifier arity table,
  `-Wasm-operand-widths`) and full GP-21 installation/sysroot query matrix.

The 766 tolerated-options policy (MB-01) stays unchanged and
`-Wsign-compare=1` remains tolerated with its existing MB-01 diagnostic.

## Reproduction

```sh
RUSTFLAGS="-C link-arg=-fuse-ld=mold -D warnings" cargo build --profile fastbuild --locked -j 16 \
  --config 'target.x86_64-unknown-linux-gnu.linker="gcc"' \
  --config 'target.i686-unknown-linux-gnu.linker="gcc"'
python3 tests/regression/check_toolchain_refresh_25.py --self-test
LC_ALL=C python3 tests/regression/check_toolchain_refresh_25.py \
  --lccc target/fastbuild/lccc --gcc /path/to/gcc-16
python3 scripts/check_ci_gate_parity.py
python3 tests/regression/check_ci_lane_plan.py
python3 scripts/check_ci_workflow_shell.py
```
