# Bounded library folds — merged outcome

[PR #1232](https://github.com/ms178/lccc/pull/1232) delivered 50 rules / 60 grouped
fixtures at head `8d32733e26960aeb1e20326bace04df6ebd4420f`, merged as
`19d9de2906fda3030f5f2edf9a11aebe7f37bd7c`.

Its exact-head hosted audit completed with 28 successful checks, three configured
skips (`kernel`, `diagnostic-transport`, `host-prerequisites`) and no warning or
failure annotations. The [measurement job](https://github.com/ms178/lccc/actions/runs/47514954196/job/145658310473)
recovered all 80 interactions, 50 bounded effects and nine ROI workloads using
GCC 16.2.0, Clang **23.1.6** and Intel-PPA ICX 2026.2.1. This is the historical
compiler identity, not a claim of a 23.1.7 rerun.

On that virtualized Xeon host, scaled compare256 remained 1.393× Clang and
scaled SQLite 1.092× GCC. The bounded microkernel improvements did **not**
establish a whole-application win. Native non-x86 profitability, dynamic scans
and broader formatting remain open.

Durable material:

- [Rule/contract ledger](../../../docs/reviews/backlog-next50-ledger.md).
- [Design and adverse-case review](../../../docs/reviews/backlog-next50-redteam.md).
- `tests/regression/check_library_fold{,_cross}.py`,
  `tests/regression/measure_library_fold.py` and their fixtures.
- CI splitter input: `.github/ci-backend-contract-costs.tsv`.

Only this compact record remains here. Repeated local/hosted JSON, transient
failed-repair records and debugger logs are not maintained source artifacts;
Git history retains the previous committed records. New raw runs belong in
ignored scratch space or hosted artifacts, not another in-tree archive.
