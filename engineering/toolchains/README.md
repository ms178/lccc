# Reviewed toolchain caches

`cache-lock.json` pins content-addressed Rust and Clang release assets on the
existing `harness-cache-4` release. `agent-cache-lock.json` pins the immutable
`harness-cache-10` tag, its commit/tree/CACHE.json hashes and each tool archive.
These are restoration inputs, not disposable measurement dumps.

## One Clang revision and one slice

ABI tests, research comparisons, release assets and the GitHub-only tag use
**Clang 23.1.8**. The slice includes Clang, LLD, resource headers and x86-64
ASan/UBSan.

- Official `LLVM-23.1.8-Linux-X64.tar.zst`: 1,196,156,092 bytes;
  SHA-256 `d14d3b1a4aa77813d489e79ea27c9dd8f9d560f6be416ece307dffaf8e3a4c0b`.
- Both cache transports carry the same 107,695,884-byte archive;
  SHA-256 `eb817e8eef3b1c7f0a270137ca4e2fc13538c39abcd3c00732ea606d83779291`.
- `harness-cache-10` reuses the reviewed non-Clang tag blobs without
  rebuilding or relabelling them.

```sh
# Ordinary network: reviewed release assets.
python3 scripts/restore_toolchain_cache.py --prefix /path/to/oracles
# GitHub-only network: verified tag blobs, including the same Clang slice.
python3 scripts/restore_agent_toolchain_cache.py --prefix /path/to/tools
. /path/to/tools/env.sh
# CI/export wrapper; also checks headers, LLD and sanitizer execution.
bash scripts/ci_install_clang_oracle.sh --prefix /path/to/clang-23.1.8
```

Archive hashes are checked before secure extraction. The slice is staged and
probed before publication; warm reuse checks every installed payload file and
driver alias against its receipt, then repeats the runtime probes. Receipts
protect against damage, not an attacker controlling both receipt and prefix.
Unpatched Python needs `backports.tarfile`; unrestricted extraction is never a
fallback. Prefixes are private installations, not system-directory overlays.

## Refresh and consistency

The opt-in `Publish GitHub-only agent toolchain cache` workflow can refresh
Clang alone with `scripts/refresh_clang_toolchain_cache.py`, or rebuild the full
cache. Every refresh needs a **new** tag; an existing tag is never moved. The
incremental publisher verifies the old tag/commit/tree/manifest against the
reviewed lock before reusing non-Clang blobs. New Clang bytes come from the
upstream archive, never from a previously labelled cache.

Review and commit the returned locks. `scripts/check_toolchain_cache_freshness.py
--offline` checks the installer, slice, release/tag versions and archive
identity, plus live CI/local selections. Its online mode separately checks
upstream releases. The release-only publisher reuses the reviewed Clang tag
archive verbatim instead of repacking an installation with extra cache markers.

Other current tools are GCC 16.2.0, Rust 1.100.1, GDB 18.1 (`-march=haswell`),
binutils 2.47, mold 3.0.0, QEMU user 11.2.0, kernel relocs v7.4 and Arm A64
ISA XML 2026-12, plus the bookworm runtime snapshot. ICX 2026.3 and Valgrind
3.28.1 have their own enforcing provisioners. The repository tracks Rust stable
without a declared MSRV floor.
