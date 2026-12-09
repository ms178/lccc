# LCCC — Rust-Toolchain-Blocker (diese Session)

## Was passiert ist

Die Build-Wrapper (`scripts/build_lccc_fast.sh`, `scripts/build_lccc_o1_j2.sh`)
rufen `scripts/ensure_swap.sh` auf und bauen dann mit `cargo build`. Auf diesem
Host ist **keine** Rust-Toolchain installiert (`rustc`, `cargo`, `rustup` fehlen
alle).

## Warum sie nicht nachgeholt werden konnte

| Quelle | Erreichbar? | Ergebnis |
|--------|-------------|----------|
| `github.com` / `api.github.com` | Ja | Releases-Metadaten lesbar |
| `sh.rustup.rs` | Nein | TLS-Verbindung wird nicht aufgebaut |
| `static.rust-lang.org` | Nein | `SSL_ERROR_SYSCALL` beim TLS-Handshake (Host gesperrt) |
| `release-assets.githubusercontent.com` | Nein | `SSL_ERROR_SYSCALL` (GitHub-Release-Artifacts landen hier; `github.com` 302-t dorthin) |
| `api.github.com` mit `Accept: application/octet-stream` | Nein | Leitet ebenfalls auf `release-assets.githubusercontent.com` um |
| `deb.debian.org` (`apt`) | Nein | Nicht erreichbar; `apt-get update` schlägt fehl |
| `registry.npmjs.org` / `pypi.org` | Ja | Keine Rust-Toolchain-Verteilung dort |

Die gecachte `rust-1.99.1` auf dem Release `harness-cache-4` von
`ms178/lccc` (Asset
`rust-1.99.1-2876570cf5dd56b3d101aa3321126d2bcb30a3e8c3b692b4c4d45f10cd95d190.tar.xz`,
151 MiB) lässt sich deshalb **nicht** herunterladen — der Download-Host ist
nicht in der Outbound-Whitelist.

## Was in dieser Session trotzdem geliefert wurde

Da `cargo build` und `ci_local.sh --fast` nicht laufen können, wurde die
Arbeit quellenbasiert erledigt (alles inspizionssicher, kein Build):

1. `docs/LINKER_CAMPAIGN.md` — Linker-Kampagne MB-04 / MB-14 / MB-02 (x86-64 +
   i686) mit vollständigen Reproducern, Where/Plan/Gates/Accept/Risks/Effort/ROI
   pro Item.
2. `tests/linker/check_default_pie.py` — Oracle-Test für Default-PIE /
   `-static-pie` / Default-`--build-id`, gemessen an `ld.bfd` (**PASS**).
3. `tests/linker/check_emit_relocs.py` — Oracle-Test für `--emit-relocs`
   (MB-14), gemessen an `ld.bfd -r --emit-relocs` (**PASS**).
4. `docs/RUST_TOOLCHAIN_BLOCKER.md` — dieses Dokument.
5. `ms178-1.patch` — erzeugter Diff via `scripts/arena_snapshot.sh` (UNGATED,
   da kein `ci_local`-Stamp existiert).

## Was als Nächstes zu tun ist (sobald eine stabile Rust-Toolchain da ist)

1. Swap prüfen: `cat /proc/swaps` (muss 8 GiB zeigen; `scripts/ensure_swap.sh`
   mit `LCCC_SWAP_SIZE=8G` neu anwerfen).
2. Rust installieren (z. B. `apt install rustc cargo` auf einem Host mit
   Debian-Repos, oder eine whitelistete Toolchain-Quelle).
3. `export PATH="$HOME/.cargo/bin:$PATH"` (oder wo die Toolchain landet).
4. `./scripts/build_lccc_fast.sh` (fastbuild, `-j2`, Swap-Backstop; nie
   parallel zu einem anderen Heavy-Job).
5. `scripts/ci_local.sh --fast` als Gate.
6. Linker-Kampagne umsetzen (Item A = MB-04, dann B = MB-14, dann C = MB-02),
   jeden Schritt durch `ci_local` + Reproducer validieren.
7. Nach jedem validierten Fix:
   `scripts/arena_snapshot.sh "<slug>" "<description>"` → `ms178-1.patch`
   erneuern.

## Hinweis zur Mikroarchitektur

Dieser Host ist ein Intel Xeon @ 2.60 GHz (2 Kerne), **nicht** das im
Backlog genannte i7-14700KF (Raptor Lake). Cost-Model-Kalibrierung (MB-30)
und P-Core/E-Core-Scheduling-Experimente sind hier nicht repräsentativ und
gehören auf die Zielhardware.
