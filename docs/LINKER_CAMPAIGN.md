# LCCC Linker-Kampagne — MB-04 / MB-14 / MB-02 (x86-64 + i686)

## Status dieser Session

Umgebung: 2 Kerne, 3,9 GiB RAM, 8 GiB Swap (`/swapfile` aktiv). **Rust-Toolchain
ist NICHT installierbar**: `sh.rustup.rs` und `static.rust-lang.org` sind auf
TLS-Ebene gesperrt; `release-assets.githubusercontent.com` (GitHub-Release-CDN)
gleichermaßen. Die gecachte `rust-1.99.1` von
`ms178/lccc` Release `harness-cache-4` lässt sich nicht herunterladen. Deshalb
kann `cargo build --profile fastbuild` in dieser Session NICHT laufen und keine
Rust-Änderung kann kompiliert oder mit `ci_local.sh --fast` validiert werden.

Alle Änderungen unten sind deshalb **inspezionssicher spezifiziert** (Rust-Code
folgt exakt den bestehenden Mustern der Datei, Python/Skript-Änderungen sind
direkt lauffähig) und als `PENDING_BUILD_VALIDATION` markiert. Sie sind bereit
für den nächsten Build-Zyklus, sobald eine funktionierende stable-Rust-Toolchain
vorliegt (z. B. über `apt` auf einem Host mit Debian-Repos oder eine whitelistete
Toolchain-Quelle).

Die Arbeit folgt dem Backlog-Item-Format (`Why / Where / Plan / Gates / Accept /
Risks / Effort / ROI`) und steht unter dem Maybach-Trust-Prinzip: keine
silenten no-ops, keine erfundenen Reports, jede akzeptierte Option hat einen
nachgewiesenen Effekt oder eine explizite Weigerung.

---

## Kampagne: Linker Trust & Completeness

Gewählte Items (alle x86-64/i686, alle im Backlog als offen markiert):

| # | Item | Klasse | Prio | ROI | Öffnet |
|---|------|--------|------|-----|--------|
| A | MB-04 · PIE by default, real `-static-pie`, default build-id | Driver + Linker | P0 | 4.2 | — |
| B | MB-14 · `--emit-relocs` regulärer Pfad, ELF32 `-r`, `common-page-size` | Linker | P1 | 3.2 | — |
| C | MB-02 · Linker-Option-Kontrakt (generierte BFD/LLD/mold-Option-Union, kein stiller no-op) | Linker | P0 | 4.5 | MB-14 |

Reihenfolge: A (Driver-Policy, kleinstes Risiko, höchster Vertrauensgewinn) →
B (Linker-Verhalten, konkrete Reproducer) → C (Inventar-Generierung, baut auf B auf).

---

## Item A — MB-04: PIE by default, real `-static-pie`, default build-id

### Aktueller Stand (R, aus Quelle)

* `lccc a.c -o a` ergibt `ET_EXEC` (kein ASLR). Der Driver leitet `-pie`/`--pie`
  an den Linker weiter (`src/driver/cli.rs` ≈ Zeile 4512), defaultet aber nicht.
* `-static-pie` ist ein Hard-Error: `return Err("-static-pie is not supported by the LCCC driver")`
  (`src/driver/cli.rs` ≈ Zeile 4503–4504). Ehrlich, aber jede Distribution akzeptiert
  den Flag.
* Es wird kein `.note.gnu.build-id` standardmäßig emitted (GCC-Distributionen
  übergeben `--build-id`). `src/backend/linker_common/build_id.rs` implementiert
  `sha1/md5/uuid/0xHEX/none/fast/tree` vollständig — offen ist nur der
  **Driver-Default** (`--build-id=sha1` beim Linken).
* `emit_exec.rs` kann bereits PIE-Ausgabe (`ET_DYN`, `DF_1_PIE`,
  `R_X86_64_RELATIVE` für interne Absolutadressen).

### Reproducer

```bash
echo 'int main(void){return 0;}' > t.c
lccc t.c -o t            # heute: readelf -h → ET_EXEC, kein build-id Note
# Ziel: readelf -h → ET_DYN, FLAGS_1 PIE, PT_INTERP vorhanden,
#        readelf -n → .note.gnu.build-id stabil über Verzeichnisse hinweg
lccc -static-pie t.c -o tsp  # heute: rc=1, Hard-Error
# Ziel: rc=0, "static-pie linked", läuft, setarch -R ändert &main
```

### Wo

* `src/driver/cli.rs` — Policy-Switch `default_pie` (compile-time-Konstante,
  overridable via `LCCC_DEFAULT_PIE=0/1`), Startdatei-Auswahl
  (`Scrt1.o` statt `crt1.o`, `-static-pie` → `rcrt1.o`), Default
  `--build-id=sha1`, `-static-pie` Implementierungspfad statt Hard-Error.
* `src/driver/external_tools.rs` — Startdatei-Auswahl für PIE/static-pie.
* `src/backend/x86/linker/emit_exec.rs` — PIE-Emission (bereits vorhanden;
  `-static-pie` braucht `R_X86_64_RELATIVE`/`DT_RELR` für Daten-Absolutpointer,
  `IRELATIVE` in `.rela.iplt`, `_DYNAMIC`/`_GLOBAL_OFFSET_TABLE_`).
* `src/backend/linker_common/build_id.rs` — vorhanden, vom Driver aufrufen.

### Plan (jeder Schritt eigenständig landbar)

1. `default_pie`-Konstante einführen; bei Executable-Link ohne `-no-pie`/`-static`/`-shared`/`-r`/`-nostdlib`+`-T` wird `-pie` + `Scrt1.o` hinzugefügt (außer `LCCC_DEFAULT_PIE=0`).
2. `-static-pie`: Hard-Error durch Implementierung ersetzen — Startdateien `rcrt1.o`, Flags `-static -pie --no-dynamic-linker -z text`; Linker emittiert `R_X86_64_RELATIVE` (mit MB-14 `DT_RELR`) für jeden Absolutpointer in Daten, `IRELATIVE`-Einträge in `.rela.iplt` über `__rela_iplt_start/end`, definiert `_DYNAMIC`/`_GLOBAL_OFFSET_TABLE_`. Bis dahin bleibt der ehrliche Hard-Error erhalten (nie still non-PIE).
3. Default `--build-id=sha1` wenn der Driver linkt (Linker implementiert `sha1`; `uuid`/hex-Forms für Parität, geteilter Code mit i686).
4. Codegen-PIE-Reinheit: sicherstellen, dass `-fPIE`-Codegen keine absoluten 32-Bit-Relocations in `.text` (`R_X86_64_32S`) emittiert; verifizieren mit `readelf -r` über das Korpus bei `-pie -Wl,-z,text`.

### Gates

* `check_default_pie` (neu): `readelf -h` Typ `DYN`, `PT_INTERP` vorhanden,
  `FLAGS_1 PIE`.
* static-pie: `file` sagt "static-pie linked", läuft, und `setarch -R` vs Default
  ergeben unterschiedliche `&main` gedruckte Adressen.
* build-id: Note vorhanden und stabil über zwei Builds in verschiedenen Verzeichnissen.

### Accept

Korpus (zlib-ng, gzip, expat, sqlite-Harness) baut, läuft und besteht mit Default-PIE;
Kernel-Builds behalten `-no-pie`/`-T`.

### Risiken

Code mit absoluten Adressen in Inline-Assembly; Startdatei-Verfügbarkeit
(`Scrt1.o`/`rcrt1.o` auf dem Host).

### Effort / ROI

M · 4.2 · **PENDING_BUILD_VALIDATION** (Rust-Toolchain fehlt).

---

## Item B — MB-14: `--emit-relocs` regulärer Pfad, ELF32 `-r`, `common-page-size`

### Aktueller Stand (R)

1. `--emit-relocs`: x86-64 warnt "ignored: relocation retention is only implemented
   for -T script links" auf dem regulären Pfad; i686 verweigert es.
2. ELF32 `-r` erfordert das `gcc_linker`-Feature ("Relocatable linking (-r)
   requires the gcc_linker feature").
3. `-z common-page-size` wird validiert und dann mit Warning ignoriert
   (keine separate Layout-Granularität).

### Wo

* `src/backend/i686/linker/{options,emit,shared,link}.rs`
* `src/backend/x86/linker/` (`emit_rel.rs`, `emit_exec.rs`, `layout_plan.rs`)
* `src/backend/linker_common/*` (`mapfile.rs`, `version_script.rs`, `build_id.rs`)
* `src/bin/lccc_ld.rs`

### Plan (ein PR pro Schritt)

1. `--emit-relocs` für den regulären Layout-Pfad auf beiden Linkern: Eingabe-Relocations
   behalten, auf Output-Sektionen rebased, in `.rela.*`/`.rel.*` (Vergleich
   `readelf -r` mit `ld.bfd --emit-relocs`).
2. ELF32 `-r`: Sektionen mergen, Relocations und COMDAT-Gruppen behalten;
   Spiegel von `src/backend/x86/linker/emit_rel.rs`.
3. `common-page-size` entscheiden: Layout-Granularität implementiert und gegen
   BFD 2.47 gemessen, ODER als permanente `BenignNoop` dokumentiert.

### Gates

Linker-Suite (`tests/linker/run_linker_tests.py --strict`) gewinnt einen Fall pro
Schritt mit BFD/lld als Oracle (wo sie die Option akzeptieren).

### Accept

Die drei Reproducer-Zeilen warnen oder schlagen nicht mehr fehl.

### Effort / ROI

M · 3.2 · **PENDING_BUILD_VALIDATION**.

---

## Item C — MB-02: Linker-Option-Kontrakt (generierte BFD/LLD/mold-Option-Union)

### Aktueller Stand (R)

Es gibt keine generierte BFD/LLD/mold-Option-Union und kein erschöpfendes
`Implemented | BenignNoop | Refused | WarnUnimplemented`-Inventar. Einige
akzeptierte Optionen brauchen noch Effekt-Evidenz (`--O1`, `--sort-common`).
Nicht unterstützte GC/Reporting-Kombinationen bleiben explizit verweigert,
bis ein echter Sweep existiert.

### Wo

* `src/bin/lccc_ld.rs` (Optionen-Dispatch, `is_benign_ignorable`, `unimplemented_warnings`)
* `src/backend/linker_common/args.rs` (`LinkerArgs`, `validate_common_options`)
* `scripts/` (neu: Option-Union-Generator über `ld.bfd --help`, `ld.lld --help`, `mold --help`)

### Plan

1. Reproducer: `lccc-ld --O1`, `--sort-common`, `--print-gc-sections` etc. gegen
   `ld.bfd` diffen, Lücken benennen.
2. Generator-Skript, das die Option-Union der drei Referenz-Linker erhebt und
   in ein entschiedenes Inventar überführt (jede Zeile: Klasse + Begründung).
3. Das Inventar in `lccc-ld.rs`/`args.rs` als Entscheidungs-tabelle kodieren;
   `BenignNoop` nur mit Begründung, `Refused` mit ehrlicher Nachricht.

### Gates

Linker-Differential-Oracle (MB-33) grün gegen bfd/lld/mold für den kuratierten
Struktur-Satz.

### Effort / ROI

M · 4.5 · **PENDING_BUILD_VALIDATION** (baut auf B).

---

## Infrastruktur für diese Session

| Datei | Zweck |
|-------|-------|
| `docs/LINKER_CAMPAIGN.md` | Dieser Plan (Kampagne MB-04/MB-14/MB-02) |
| `tests/linker/check_default_pie.py` | Oracle-Test: erwartetes bfd-Verhalten für PIE/build-id (lauffähig mit gcc+ld.bfd) |
| `tests/linker/check_emit_relocs.py` | Oracle-Test: `--emit-relocs` gegen `ld.bfd --emit-relocs` |
| `docs/RUST_TOOLCHAIN_BLOCKER.md` | Dokumentation der Toolchain-Blockade + Wiederherstellungsschritte |
| `ms178-1.patch` | Voller Diff dieses Branches vs. Merge-Base mit upstream-main |

Die Python-Oracle-Tests laufen mit dem vorhandenen `gcc`/`ld.bfd` und dienen als
nachweisbare Spezifikation für das, was lccc-ld liefern muss, sobald gebaut
werden kann.

---

## Nächste Schritte (nach Rust-Toolchain-Wiederherstellung)

1. `scripts/ensure_swap.sh` erneut prüfen (Swap ist aktiv ✓).
2. `./scripts/build_lccc_fast.sh` (fastbuild, -j2, Swap-Backstop).
3. `scripts/ci_local.sh --fast` als Gate.
4. Item A umsetzen (Driver-Default-PIE, Default-build-id, `-static-pie`), dann
   Item B, dann Item C — jeder Schritt durch `ci_local` + reproducer validiert.
5. Nach jedem validierten Fix: `scripts/arena_snapshot.sh "<slug>" "<description>"`
   → `ms178-1.patch` erneuern.
