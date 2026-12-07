#!/usr/bin/env python3
"""Prioritize llvm/llvm-project `missed-optimization` posts for LCCC review.

Reads the fresh inventory snapshot (work/llvm-missed/posts.jsonl written by
scripts/llvm_missed_inventory.py) plus the checked-in coverage ledger and the
previous audit records, and ranks the still-unreviewed posts toward patterns
LCCC actually owns: x86/i686 scalar and vector backend codegen, scalar
middle-end simplification, loop/memory transformations, and lccc-ld linker
concerns.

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

UNSUPPORTED = (
    "amdgpu", "nvptx", "webassembly", "mips", "powerpc", "hexagon",
    "sparc", "systemz", "bpf", "loongarch", "risc-v", "riscv", "aarch64",
    "arm64", "fortran", "flang", "mlir", "libc++", "c++",
)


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
    title = (item.get("title") or "").lower()
    text = title + " " + (item.get("body") or "").lower()
    # Applicability is a TITLE-level target signal: a "[AArch64]"/"[RISCV]"
    # prefix means the report demonstrates the pattern on that target. The
    # underlying scalar identity may still be portable, so such reports stay
    # in the queue (the reviewer decides portability); a body mention of an
    # unsupported target must not disqualify an x86-titled report.
    applicable = not any(u in title for u in UNSUPPORTED)
    # The linker tier is title-only: "lld", "linker", "ICF" etc. in a title is
    # a strong routing signal, while body prose (e.g. "without unwinding the
    # stack") produces false positives.
    linker_needles = (
        "lld", "linker", "relocation", "identical code folding",
        "icf", "gc-sect", "gc_sections", "eh frame", "debug info link",
    )
    if any(n in title for n in linker_needles):
        return "linker-lccc-ld", applicable
    for name, needles in RELEVANCE_TIERS:
        if name == "linker-lccc-ld":
            continue
        if any(n in text for n in needles):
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
