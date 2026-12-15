#!/usr/bin/env python3
"""Reject mutable GitHub Action references in active repository workflows.

Every third-party action is a build input. Pinning to a full commit SHA makes
workflow execution immutable; Dependabot is configured separately to propose
reviewed SHA updates. Local reusable workflows remain path references.
"""
from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
USES = re.compile(r"^\s*(?:-\s*)?uses:\s*([^\s#]+)", re.MULTILINE)
FULL_SHA = re.compile(r"^[0-9a-fA-F]{40}$")


def violations_in_text(text: str, label: str = "workflow") -> list[str]:
    problems = []
    for value in USES.findall(text):
        if value.startswith("./"):
            continue
        if value.startswith("docker://"):
            problems.append(f"{label}: container action must use an immutable image digest: {value}")
            continue
        if "@" not in value:
            problems.append(f"{label}: action reference has no immutable ref: {value}")
            continue
        ref = value.rsplit("@", 1)[1]
        if not FULL_SHA.fullmatch(ref):
            problems.append(f"{label}: action ref is not a full 40-character commit SHA: {value}")
    return problems


def self_test() -> None:
    pinned = """steps:
  - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
  - uses: ./.github/workflows/reusable.yml
"""
    mutable = "steps:\n  - uses: actions/checkout@v7\n"
    container = "steps:\n  - uses: docker://alpine:3.20\n"
    assert not violations_in_text(pinned, "pinned fixture")
    assert len(violations_in_text(mutable, "mutable fixture")) == 1
    assert len(violations_in_text(container, "container fixture")) == 1


def main() -> int:
    self_test()
    workflow_dir = ROOT / ".github" / "workflows"
    files = sorted(
        p for p in workflow_dir.iterdir()
        if p.is_file() and p.suffix in {".yml", ".yaml"} and not p.name.endswith(".rej")
    )
    problems = []
    for path in files:
        problems.extend(violations_in_text(path.read_text(encoding="utf-8"), str(path.relative_to(ROOT))))
    if problems:
        for problem in problems:
            print(f"ERROR: {problem}", file=sys.stderr)
        print(f"GitHub Actions pin check FAILED: {len(problems)} mutable reference(s)", file=sys.stderr)
        return 1
    count = sum(len(USES.findall(p.read_text(encoding="utf-8"))) for p in files)
    print(f"GitHub Actions pin check OK: {count} references across {len(files)} workflows")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
