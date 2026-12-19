#!/usr/bin/env python3
"""Enforce the repository's latest-stable Rust policy in compiler build lanes.

The project deliberately has no MSRV: ``rust-toolchain.toml`` selects stable,
``Cargo.toml`` has no ``rust-version``, and CI must not quietly add a second
compiler-version contract. This check inspects parsed workflow jobs (not raw
YAML text) and rejects fixed Rust toolchains in jobs that build or test the
current compiler. Toolchain-cache packaging jobs are intentionally out of scope:
they produce reproducible toolchain assets rather than compiling LCCC.

Run directly or through ``tests/regression/check_rust_toolchain_selector.sh``.
The self-test contains negative controls for an action pin, a job environment
override, a ``with.toolchain`` override, and a ``cargo +version`` invocation.
"""
from __future__ import annotations

import argparse
import copy
import re
import sys
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parent.parent
BUILD_HELPERS = (
    "scripts/build_lccc_fast.sh",
    "scripts/build_lccc_o1_j2.sh",
)
CARGO_BUILD = re.compile(
    r"\bcargo(?:\s+\+\S+)?\s+"
    r"(?:build|test|check|clippy|fmt|run|bench|doc|install)\b"
)
RUSTC_TEST = re.compile(r"\brustc(?:\s+\+\S+)?\b[^\n]*\s--test\b")
TOOL_OVERRIDE = re.compile(
    r"\b(?:cargo|rustc|rustfmt|clippy-driver)\s+\+([^\s;|&]+)"
)
RUSTUP_RUN = re.compile(r"\brustup\s+run\s+([^\s;|&]+)")
RUSTUP_INSTALL = re.compile(r"\brustup\s+toolchain\s+install\s+([^\s;|&]+)")
SHA1 = re.compile(r"[0-9a-fA-F]{40}\Z")


def _active_shell_text(job: dict[str, Any]) -> str:
    """Join workflow run bodies while dropping full-line shell comments."""
    bodies: list[str] = []
    for step in job.get("steps") or []:
        if not isinstance(step, dict):
            continue
        body = step.get("run")
        if isinstance(body, str):
            bodies.extend(line for line in body.splitlines()
                          if not line.lstrip().startswith("#"))
    return "\n".join(bodies)


def is_compiler_build_job(job: dict[str, Any]) -> bool:
    """Whether this workflow job builds/tests the checked-out Rust project."""
    text = _active_shell_text(job)
    return (any(helper in text for helper in BUILD_HELPERS)
            or bool(CARGO_BUILD.search(text))
            or bool(RUSTC_TEST.search(text)))


def check_build_job(job: dict[str, Any], label: str = "job") -> list[str]:
    """Return policy violations for one compiler build/test job."""
    problems: list[str] = []
    for scope, env in (("job", job.get("env") or {}),):
        if not isinstance(env, dict):
            continue
        selected = env.get("RUSTUP_TOOLCHAIN")
        if selected is not None and str(selected).strip() != "stable":
            problems.append(
                f"{label}: {scope} RUSTUP_TOOLCHAIN is {selected!r}, not stable"
            )

    steps = job.get("steps") or []
    for index, step in enumerate(steps):
        if not isinstance(step, dict):
            continue
        env = step.get("env") or {}
        if isinstance(env, dict):
            selected = env.get("RUSTUP_TOOLCHAIN")
            if selected is not None and str(selected).strip() != "stable":
                problems.append(
                    f"{label}: step {index + 1} RUSTUP_TOOLCHAIN is {selected!r}, not stable"
                )

        uses = step.get("uses")
        if isinstance(uses, str) and uses.startswith("dtolnay/rust-toolchain@"):
            ref = uses.rsplit("@", 1)[1]
            with_args = step.get("with") or {}
            channel = with_args.get("toolchain") if isinstance(with_args, dict) else None
            if channel is not None and str(channel).strip() != "stable":
                problems.append(
                    f"{label}: Rust toolchain action selects {channel!r}, not stable"
                )
            elif ref != "stable" and not (SHA1.fullmatch(ref) and channel == "stable"):
                problems.append(
                    f"{label}: Rust toolchain action ref {ref!r} is not the stable channel"
                )

    text = _active_shell_text(job)
    for match in TOOL_OVERRIDE.finditer(text):
        channel = match.group(1).strip("'\"`)")
        if channel != "stable":
            problems.append(
                f"{label}: explicit Rust command selects +{channel}, not stable"
            )
    for pattern, description in ((RUSTUP_RUN, "rustup run"),
                                 (RUSTUP_INSTALL, "rustup toolchain install")):
        for match in pattern.finditer(text):
            channel = match.group(1).strip("'\"`)")
            if channel != "stable":
                problems.append(
                    f"{label}: {description} selects {channel!r}, not stable"
                )
    return problems


def scan_workflows(root: Path = ROOT) -> tuple[list[str], int, int]:
    """Check all compiler build jobs in active ``.yml`` workflow files."""
    try:
        import yaml
    except ImportError as exc:  # pragma: no cover - environment contract
        raise RuntimeError("PyYAML is required (python3-yaml)") from exc

    problems: list[str] = []
    workflows = 0
    jobs_checked = 0
    for path in sorted((root / ".github/workflows").glob("*.yml")):
        # BaseLoader avoids YAML 1.1 interpreting the Actions key `on` as a bool;
        # all fields this policy reads are strings/mappings/lists either way.
        document = yaml.load(path.read_text(), Loader=yaml.BaseLoader)
        if not isinstance(document, dict):
            problems.append(f"{path.name}: workflow root is not a mapping")
            continue
        workflows += 1
        jobs = document.get("jobs") or {}
        if not isinstance(jobs, dict):
            problems.append(f"{path.name}: jobs is not a mapping")
            continue
        for job_id, job in jobs.items():
            if not isinstance(job, dict) or not is_compiler_build_job(job):
                continue
            jobs_checked += 1
            problems.extend(check_build_job(job, f"{path.name}:{job_id}"))
    return problems, workflows, jobs_checked


def _self_test() -> int:
    good = {
        "steps": [
            {"uses": "dtolnay/rust-toolchain@stable",
             "with": {"components": "rustfmt, clippy"}},
            {"run": "cargo build --locked --bin lccc"},
        ]
    }
    assert is_compiler_build_job(good)
    assert check_build_job(good) == []

    sha_pinned = {
        "steps": [
            {"uses": "dtolnay/rust-toolchain@" + "a" * 40,
             "with": {"toolchain": "stable"}},
            {"run": "cargo test --locked"},
        ]
    }
    assert check_build_job(sha_pinned) == []

    mutations = {
        "action ref": lambda job: job["steps"][0].update(
            uses="dtolnay/rust-toolchain@1.99.1"),
        "toolchain input": lambda job: job["steps"][0].update(
            **{"with": {"toolchain": "1.99.1"}}),
        "job environment": lambda job: job.update(
            env={"RUSTUP_TOOLCHAIN": "1.99.1"}),
        "step environment": lambda job: job["steps"][1].update(
            env={"RUSTUP_TOOLCHAIN": "1.99.1"}),
        "cargo override": lambda job: job["steps"][1].update(
            run="cargo +1.99.1 build --locked"),
        "rustup override": lambda job: job["steps"][1].update(
            run="rustup run 1.99.1 cargo test"),
    }
    for label, mutate in mutations.items():
        changed = copy.deepcopy(good)
        mutate(changed)
        found = check_build_job(changed, label)
        assert found, f"negative control was not caught: {label}"

    non_build = {"steps": [{"run": "python3 scripts/publish_toolchain_cache.py"}]}
    assert not is_compiler_build_job(non_build)
    print("check_rust_toolchain_policy: self-test PASS (6 negative, 3 positive controls)")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args(argv)
    if args.self_test:
        return _self_test()

    manifest = (ROOT / "rust-toolchain.toml").read_text()
    if not re.search(r'^channel\s*=\s*["\']stable["\']\s*$', manifest, re.M):
        print("rust-toolchain.toml must select the stable channel", file=sys.stderr)
        return 1
    cargo = (ROOT / "Cargo.toml").read_text()
    if re.search(r"^rust-version\s*=", cargo, re.M):
        print("Cargo.toml must not declare an MSRV floor", file=sys.stderr)
        return 1
    readme = (ROOT / "README.md").read_text()
    if "current stable Rust" not in readme or "rust-toolchain.toml" not in readme:
        print("README.md must document the manifest-selected current stable Rust policy",
              file=sys.stderr)
        return 1
    if "Rust 1.80+" in readme or "recommended: Rust 1.98.1" in readme:
        print("README.md still advertises a retired Rust version floor", file=sys.stderr)
        return 1
    scripts_readme = (ROOT / "scripts/README.md").read_text()
    if "1.97.0 MSRV floor" in scripts_readme:
        print("scripts/README.md still calls the retired 1.97.0 pin an MSRV floor",
              file=sys.stderr)
        return 1

    try:
        problems, workflow_count, job_count = scan_workflows()
    except (OSError, RuntimeError) as exc:
        print(f"check_rust_toolchain_policy: {exc}", file=sys.stderr)
        return 2
    if problems:
        for problem in problems:
            print(f"FAIL {problem}", file=sys.stderr)
        return 1
    print("PASS rust toolchain policy: manifest=stable, no rust-version floor, "
          f"{job_count} compiler build/test jobs across {workflow_count} workflows")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
