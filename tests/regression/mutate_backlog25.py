#!/usr/bin/env python3
"""Opt-in compiled implementation mutation for the 25-item backlog delivery.

Run from a built checkout with GCC 16.2 on PATH. This is NOT a fake compiler
wrapper or a source-only negative control: it mutates Rust implementations,
fastbuilds all targets, and requires the ordinary effect gates to kill every
selected item. It is one compound mutant (25 missing effects), not 25 independent
mutation builds. Restores exact source bytes AND the validated binaries even
if a build or assertion fails. The Cargo cache is not restored; a later ordinary
build will recompile the restored sources. No branch/commit/worktree operations.

The opt-in --run guard prevents incidental test discovery from editing sources.
Logs and full transcripts stay in target/, never in the Git patch.
"""
from __future__ import annotations
import argparse
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
BINS = ("lccc", "lccc-x86", "lccc-i686", "lccc-arm", "lccc-riscv", "lccc-ld")


def sha(data):
    return hashlib.sha256(data).hexdigest()


def edits():
    changes = {}
    def replace(path, old, new):
        text = changes.get(path, (ROOT/path).read_text())
        if text.count(old) != 1:
            raise AssertionError(f"mutation anchor drift: {path}: {old!r}")
        changes[path] = text.replace(old, new, 1)
    for method, body in [
        ("keyword_inline", "self.revision >= 199901 || self.gnu"),
        ("keyword_restrict", "self.revision >= 199901"),
        ("unicode_literals", "self.revision >= 201112 || (self.gnu && self.revision >= 199901)"),
        ("line_comments", "self.revision >= 199901 || self.gnu"),
    ]:
        replace("src/common/dialect.rs", f"fn {method}(self) -> bool {{\n        {body}\n    }}",
                f"fn {method}(self) -> bool {{\n        true\n    }}")
    replace("src/frontend/parser/attribute_registry.rs",
            'const REFUSED: &[&str] = &["hardbool", "ms_hook_prologue", "musttail", "strub"];',
            'const REFUSED: &[&str] = &[];')
    for flag in ["-fstack-reuse=all", "-fstack-reuse=named_vars", "-fstack-reuse=none",
                 "-fzero-init-padding-bits=standard", "-fzero-init-padding-bits=unions",
                 "-fzero-init-padding-bits=all", "-fvtable-verify=std", "-fvtable-verify=preinit"]:
        replace("src/driver/option_table.rs", f'spelling: "{flag}",\n        class: Class::Refused,',
                f'spelling: "{flag}",\n        class: Class::Inert,')
    replace("src/driver/cli.rs", 'format_args!("{}", configured_target.triple())',
            'format_args!("{}", effective_target.triple())')
    replace("src/backend/linker_common/gc_sections.rs",
            "if section.size != 0 && dead.contains(&(oi, si)) {",
            "if false && section.size != 0 && dead.contains(&(oi, si)) {")
    kinds = ("Shadow", "Overflow", "Conversion", "SignConversion", "FloatConversion", "Switch",
             "SwitchEnum", "CastQual", "UnusedFunction", "UnusedParameter", "DeprecatedDeclarations", "UnusedResult")
    signature = "pub fn warning_with_kind(&mut self, message: impl Into<String>, span: Span, kind: WarningKind) {"
    replace("src/common/error.rs", signature,
            signature + "\n        if matches!(kind, " + " | ".join("WarningKind::"+k for k in kinds) + ") { return; }")
    replace("src/frontend/sema/analysis/declaration_warnings.rs", "if let Some(message) = &attrs.unavailable {",
            "if let Some(message) = attrs.unavailable.as_ref().filter(|_| false) {")
    return changes


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--run", action="store_true")
    p.add_argument("--self-test", action="store_true")
    p.add_argument("--work-dir", type=Path, default=ROOT/"target/backlog25-mutation")
    a = p.parse_args()
    mutations = edits()
    if a.self_test:
        assert len(mutations) == 7
        print("implementation mutation anchors: PASS (7 files, 25 selected effects)")
        return 0
    if not a.run:
        p.error("--run is required: this check temporarily edits Rust sources")
    work = a.work_dir.resolve()
    if work == ROOT or not work.is_relative_to(ROOT):
        p.error("work-dir must be a subdirectory of this checkout")
    work.mkdir(parents=True, exist_ok=True)
    backups = {f: (ROOT/f).read_bytes() for f in mutations}
    saved = work/"validated-binaries"
    saved.mkdir(exist_ok=True)
    for binary in BINS:
        shutil.copy2(ROOT/"target/fastbuild"/binary, saved/binary)
    original_sha = sha((saved/"lccc").read_bytes())
    env = dict(os.environ, LC_ALL="C", LCCC_SWAP_SIZE="8G", LCCC_BUILD_JOBS="1", CARGO_BUILD_JOBS="1")
    env.pop("LCCC_STRICT_OPTIONS", None)
    commands = {
        "language": ["check_backlog25_language.py"],
        "diagnostics": ["check_backlog25_diagnostics.py", "--require-cross"],
        "contracts": ["check_backlog25_contracts.py", "--require-cross"],
        "gc": ["check_print_gc_sections.py", "--require-cross"],
    }
    def gates(stage):
        all_rows = []
        statuses = {}
        for name, command in commands.items():
            output = work/f"{stage}-{name}.json"
            with (work/f"{stage}-{name}.log").open("w") as log:
                proc = subprocess.run([sys.executable, str(ROOT/"tests/regression"/command[0]),
                                       *command[1:], "--json", str(output)], cwd=ROOT, env=env,
                                      stdout=log, stderr=subprocess.STDOUT, timeout=300)
            if not output.is_file():
                raise AssertionError(f"{stage}/{name} did not produce evidence; see {log.name}")
            data = json.loads(output.read_text())
            if proc.returncode not in (0, 1):
                raise AssertionError(f"{stage}/{name} exited unexpectedly: {proc.returncode}")
            statuses[name] = proc.returncode
            all_rows.extend(dict(gate=name, **r) for r in data["rows"])
        return all_rows, statuses
    try:
        good, statuses = gates("validated")
        if any(statuses.values()) or any(not r["passed"] for r in good):
            raise AssertionError("unmutated gates must all pass before testing a mutant")
        for f, text in mutations.items():
            (ROOT/f).write_text(text)
        with (work/"build.log").open("w") as log:
            subprocess.run(["bash", "scripts/build_lccc_fast.sh"], cwd=ROOT, env=env,
                           stdout=log, stderr=subprocess.STDOUT, timeout=1800, check=True)
        mutant_sha = sha((ROOT/"target/fastbuild/lccc").read_bytes())
        assert mutant_sha != original_sha
        bad, statuses = gates("mutant")
        if any(s != 1 for s in statuses.values()):
            raise AssertionError(f"each effect gate must reject the mutant: {statuses}")
        counts = Counter(r["item"] for r in bad if not r["passed"])
        assert set(counts) == set(range(1,26)), f"surviving items: {set(range(1,26))-set(counts)}"
        # Control effects must survive: a compiler that simply crashes or
        # rejects all input is not a useful missing-effect mutation.
        controls = [r for r in bad if r["gate"] == "diagnostics" and r["name"].endswith("/source-mutation")]
        assert controls and all(r["mutation_killed"] for r in controls)
        contract_controls = [r for r in bad if r["gate"] == "contracts" and
                             ("ordinary-control" in r["name"] or r["name"] == "disabled-vtable-ELF-identity")]
        assert len(contract_controls) == 40 and all(r["passed"] for r in contract_controls)
        report = dict(schema=1, experiment="one compiled compound missing-effect mutant; not 25 independent builds",
                      commit=subprocess.check_output(["git", "rev-parse", "HEAD"],cwd=ROOT,text=True).strip(),
                      base=subprocess.check_output(["git", "rev-parse", "origin/main"],cwd=ROOT,text=True).strip(),
                      validated_sha256=original_sha, mutant_sha256=mutant_sha,
                      validated_rows=len(good), mutant_failed_rows=sum(counts.values()),
                      source_mutations={f:dict(before_sha256=sha(backups[f]), after_sha256=sha(text.encode()))
                                        for f,text in mutations.items()},
                      items=[dict(item=i, failed_assertions=counts[i],
                                  example=next(dict(gate=r["gate"], name=r["name"], target=r.get("target",r.get("mode")))
                                               for r in bad if r["item"]==i and not r["passed"])) for i in range(1,26)],
                      diagnostic_controls=len(controls), artifact_controls=len(contract_controls))
        (work/"summary.json").write_text(json.dumps(report,indent=2)+"\n")
        print(f"compiled mutation: 25/25 effects killed; {sum(counts.values())}/{len(bad)} assertions failed as required")
        print(f"independent negative controls preserved: {len(controls)} diagnostic, {len(contract_controls)} artifact")
        print(work/"summary.json")
    finally:
        for f, data in backups.items():
            (ROOT/f).write_bytes(data)
        for binary in BINS:
            shutil.copy2(saved/binary, ROOT/"target/fastbuild"/binary)
        assert all((ROOT/f).read_bytes() == data for f,data in backups.items())
        assert sha((ROOT/"target/fastbuild/lccc").read_bytes()) == original_sha
        print("restored exact production sources and validated binaries")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
