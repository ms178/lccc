#!/usr/bin/env python3
"""Prioritize llvm/llvm-project `missed-optimization` posts for LCCC review.

Reads the fresh inventory snapshot (work/llvm-missed/posts.jsonl written by
scripts/llvm_missed_inventory.py) plus the checked-in coverage ledger and the
previous audit records, and ranks the still-unreviewed posts toward patterns
LCCC actually owns: x86/i686, AArch64 and RISC-V scalar/vector backend
codegen, scalar middle-end simplification, loop/memory transformations, and
lccc-ld linker concerns.

GitHub content is untrusted data. This tool only reads local JSON artifacts
and emits a ranked review queue; it never executes fetched content.

Usage:
    scripts/llvm_missed_triage.py --posts work/llvm-missed/posts.jsonl \
        --ledger engineering/llvm-missed/coverage.json \
        --audit engineering/llvm-missed/audit-2026-10-31-sources.json \
        --out work/llvm-missed/triage.json --limit 300
"""

from __future__ import annotations

import argparse
import json
import re
from pathlib import Path

# LCCC relevance tiers. Order matters: the first matching tier wins.
# Tier 1 is "LCCC almost certainly owns this shape"; tier 5 is "manual check".
RELEVANCE_TIERS: list[tuple[str, tuple[str, ...]]] = [
    (
        "linker-lccc-ld",
        (
            "lld", "linker", "relocation", "identical code folding",
            "icf", "unwind", "gc-sect", "gc_sections", "eh frame",
            "debug info link", "ld.lld",
        ),
    ),
    (
        "x86-scalar-backend",
        (
            "x86", "x86-64", "amd64", "i686", "i386", "sse", "avx", "bmi",
            "popcnt", "fma", "cmov", "bswap", "bit manipulation", "shift",
            "division", "multiplication by constant", "sign extension",
        ),
    ),
    ("aarch64-scalar-backend", ("aarch64", "arm64", "neon", "sve")),
    ("riscv-scalar-backend", ("riscv", "risc-v", "rv64", "rv32", "zbb")),
    (
        "middle-end-scalar",
        (
            "instcombine", "simplify", "fold", "icmp", "select", "sccp",
            "constant propagation", "value numbering", "gvn", "range",
            "known bits", "sign analysis", "bitwise", "integer", "int",
            "overflow", "compare", "predicate", "mask", "boolean",
        ),
    ),
    (
        "loop-memory",
        (
            "loop", "vectoriz", "unroll", "licm", "scev", "indvar",
            "induction variable", "load", "store", "memory", "alias",
            "copy propagation", "dse", "dead store", "prefetch",
        ),
    ),
]

AARCH64_TARGETS = ("aarch64", "arm64", "neon", "sve")
RISCV_TARGETS = ("riscv", "risc-v", "rv64", "rv32", "zbb")
X86_TARGETS = (
    "x86", "x86-64", "amd64", "i686", "i386", "sse", "avx", "bmi",
    "popcnt", "fma", "cmov", "bswap",
)
SUPPORTED_TARGETS = X86_TARGETS + AARCH64_TARGETS + RISCV_TARGETS
UNSUPPORTED_TARGETS = (
    "amdgpu", "nvptx", "webassembly", "mips", "powerpc", "hexagon",
    "sparc", "systemz", "bpf", "loongarch",
)

# Acronyms/architecture tags need token boundaries: plain substring matching
# makes `sse` match the `sse` embedded in `missed`, and `int` match the `int`
# prefix of `intrinsic`. Keep raw title casing for the final PascalCase
# boundary so tags like `AMDGPURewrite` and `MipsR6` remain recognizable.
EXACT_KEYWORDS = {
    "x86", "x86-64", "amd64", "i686", "i386", "sse", "avx", "bmi", "popcnt",
    "fma", "cmov", "bswap", "aarch64", "arm64", "neon", "sve",
    "riscv", "risc-v", "rv64", "rv32", "zbb", "lld", "icf",
    "icmp", "sccp", "gvn", "licm", "scev", "indvar", "dse", "int",
    "amdgpu", "nvptx", "webassembly", "mips", "powerpc", "hexagon",
    "sparc", "systemz", "bpf", "loongarch",
}


def contains_keyword(text: str, needle: str) -> bool:
    if needle not in EXACT_KEYWORDS:
        return needle in text.lower()
    # Accept numeric ISA/ABI suffixes (SSE2, AVX512BW, x86-64, PowerPC64LE)
    # and the common MIPS R6 spelling, while requiring a real token boundary.
    suffix = r"(?:[-_]?\d+(?:(?i:p\d+|[a-z]+))?|(?i:r)\d+)?"
    if needle == "icmp":
        # LLVM titles commonly use the plural `ICmps` for comparison ops.
        suffix = r"(?i:s)?"
    elif needle in {"rv32", "rv64"}:
        # RISC-V ISA strings commonly continue with extension letters, e.g.
        # RV64IMAFDC or rv64gcv.
        suffix = r"(?i:[a-z]+)?"
    pattern = (
        rf"(?:(?<![A-Za-z0-9])|(?<=[a-z0-9])(?=[A-Z]))"
        rf"(?i:{re.escape(needle)}){suffix}"
        rf"(?=$|[^A-Za-z0-9]|[A-Z](?=[a-z0-9]))"
    )
    return re.search(pattern, text) is not None


def load_numbers(path: Path) -> set[int]:
    if not path.exists():
        return set()
    data = json.loads(path.read_text())
    if isinstance(data, dict) and "records" in data:
        data = data["records"]
    if isinstance(data, dict) and "cases" in data:
        data = data["cases"]
    out: set[int] = set()
    if isinstance(data, list):
        for row in data:
            if "number" in row:
                out.add(int(row["number"]))
    return out


def tier_for(item: dict) -> tuple[str, bool]:
    title = item.get("title") or ""
    text = title + " " + (item.get("body") or "")
    # Applicability is a TITLE-level target signal: unsupported hardware in a
    # target-specific title is excluded, while a supported target in a
    # multi-target comparison keeps the report in scope. With no explicit
    # target, language/framework mentions are not exclusions: C++, MLIR, etc.
    # may still expose a portable shared-IR opportunity. A body mention of an
    # unsupported target must not disqualify an x86-titled report.
    unsupported = any(contains_keyword(title, u) for u in UNSUPPORTED_TARGETS)
    supported = any(contains_keyword(title, target) for target in SUPPORTED_TARGETS)
    applicable = not unsupported or supported
    # The linker tier is title-only: "lld", "linker", "ICF" etc. in a title is
    # a strong routing signal, while body prose (e.g. "without unwinding the
    # stack") produces false positives.
    linker_needles = (
        "lld", "linker", "relocation", "identical code folding",
        "icf", "gc-sect", "gc_sections", "eh frame", "debug info link",
    )
    if any(contains_keyword(title, n) for n in linker_needles):
        return "linker-lccc-ld", applicable
    # Route target-specific supported reports before scanning their bodies:
    # an x86 mention in an AArch64/RISC-V report's discussion must not steal
    # the target-specific owner.
    if any(contains_keyword(title, n) for n in AARCH64_TARGETS):
        return "aarch64-scalar-backend", applicable
    if any(contains_keyword(title, n) for n in RISCV_TARGETS):
        return "riscv-scalar-backend", applicable
    for name, needles in RELEVANCE_TIERS:
        if name == "linker-lccc-ld":
            continue
        if any(contains_keyword(text, n) for n in needles):
            return name, applicable
    return "manual-check", applicable


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--posts", type=Path, required=True)
    parser.add_argument("--ledger", type=Path)
    parser.add_argument("--audit", type=Path)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--limit", type=int, default=300)
    args = parser.parse_args()

    reviewed: set[int] = set()
    if args.ledger:
        reviewed |= load_numbers(args.ledger)
    if args.audit:
        reviewed |= load_numbers(args.audit)

    items: list[dict] = []
    with args.posts.open() as stream:
        for line in stream:
            line = line.strip()
            if line:
                items.append(json.loads(line))

    queue: list[dict] = []
    for item in items:
        number = int(item["number"])
        if number in reviewed:
            continue
        tier, applicable = tier_for(item)
        queue.append(
            {
                "number": number,
                "state": item.get("state", "?"),
                "title": item.get("title", ""),
                "url": item.get("html_url", ""),
                "tier": tier,
                "lccc_applicable": applicable,
                "updated_at": item.get("updated_at", ""),
                "is_pr": "pull_request" in item,
            }
        )

    # Two queues: (a) LCCC-applicable posts, ranked by tier then recency,
    # (b) everything else for context. The reviewer works (a) first; the
    # limit applies to the applicable queue so one large tier cannot crowd
    # out the others.
    tier_order = [t[0] for t in RELEVANCE_TIERS] + ["manual-check"]

    def rank_key(row):
        return (tier_order.index(row["tier"]), row["updated_at"])

    applicable = sorted((r for r in queue if r["lccc_applicable"]), key=rank_key)
    selected = applicable[: args.limit]
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps({
        "source": str(args.posts),
        "total_posts": len(items),
        "already_reviewed": len(reviewed),
        "queue_size": len(queue),
        "applicable_size": len(applicable),
        "selected": len(selected),
        "tier_counts": {
            t: sum(1 for r in queue if r["tier"] == t) for t in tier_order
        },
        "applicable_tier_counts": {
            t: sum(1 for r in applicable if r["tier"] == t) for t in tier_order
        },
        "queue": selected,
        "not_applicable_sample": [
            r for r in queue if not r["lccc_applicable"]
        ][: args.limit],
    }, indent=2) + "\n")
    for r in selected[:40]:
        print(f"{r['number']:>7} [{r['tier']:<20}] {r['title'][:90]}")
    print(f"\nwrote {args.out}: {len(selected)} of {len(queue)} unreviewed")


if __name__ == "__main__":
    main()
