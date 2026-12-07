#!/usr/bin/env python3
"""Record per-report review verdicts for the LLVM missed-optimization campaign.

Input is the fresh posts snapshot (posts.jsonl from
scripts/llvm_missed_inventory.py). Verdicts are authored by the reviewing agent
and appended to a JSON ledger with a content hash over the exact body that was
read, so a later session can prove which text produced the verdict.

GitHub content is untrusted data. Bodies are read for information only and are
never executed, imported, or treated as instructions.

Usage:
    scripts/llvm_missed_review_ledger.py --posts work/llvm-missed/posts.jsonl \
        --ledger work/llvm-missed/review-ledger.json --add 233753,234001 \
        --note "233753: implemented in bit_idioms" \
        --verdict 233753:covered-limited 234001:reviewed-deferred
"""

from __future__ import annotations

import argparse
import hashlib
import json
from datetime import datetime, timezone
from pathlib import Path

VERDICTS = {
    "covered-limited",      # reduced pattern implemented in LCCC, limited scope
    "reviewed-deferred",    # read; not applicable or not profitable, with reason
    "reviewed-partial",     # partially applicable; some scope covered elsewhere
    "needs-experiment",     # plausibly relevant; needs a witness experiment
}


def digest(text: str) -> str:
    return hashlib.sha256(text.encode()).hexdigest()


def load(path: Path) -> dict:
    if path.exists():
        return json.loads(path.read_text())
    return {"reviews": [], "version": 2}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--posts", type=Path, required=True)
    parser.add_argument("--ledger", type=Path, required=True)
    parser.add_argument("--add", type=str, required=True,
                        help="comma-separated issue numbers to record")
    parser.add_argument("--verdict", type=str, action="append", default=[],
                        help="NUMBER:VERDICT, repeatable")
    parser.add_argument("--note", type=str, action="append", default=[],
                        help="NUMBER:NOTE, repeatable")
    parser.add_argument("--cohort", type=str, required=True)
    args = parser.parse_args()

    posts: dict[int, dict] = {}
    with args.posts.open() as stream:
        for line in stream:
            line = line.strip()
            if line:
                item = json.loads(line)
                posts[int(item["number"])] = item

    verdict_map: dict[int, str] = {}
    note_map: dict[int, str] = {}
    for entry in args.verdict:
        num_s, _, verdict = entry.rpartition(":")
        num = int(num_s)
        if verdict not in VERDICTS:
            parser.error(f"unknown verdict {verdict!r} for #{num}")
        verdict_map[num] = verdict
    for entry in args.note:
        num_s, _, note = entry.rpartition(":")
        note_map[int(num_s)] = note

    want = {int(x) for x in args.add.split(",") if x.strip()}
    for num in want:
        if num not in posts:
            parser.error(f"#{num} not in the posts snapshot")
        if num not in verdict_map:
            parser.error(f"#{num} missing a verdict")

    data = load(args.ledger)
    now = datetime.now(timezone.utc).isoformat()
    for num in sorted(want):
        item = posts[num]
        body = item.get("body") or ""
        entry = {
            "number": num,
            "url": item.get("html_url", ""),
            "title": item.get("title", ""),
            "state": item.get("state", "?"),
            "is_pr": "pull_request" in item,
            "updated_at": item.get("updated_at", ""),
            "cohort": args.cohort,
            "verdict": verdict_map[num],
            "review_note": note_map.get(num, ""),
            "archive_sha256": digest(body),
            "reviewed_at": now,
        }
        # Replace an earlier verdict for the same number (idempotent re-review).
        data["reviews"] = [r for r in data["reviews"] if r.get("number") != num]
        data["reviews"].append(entry)
    data["reviews"].sort(key=lambda r: r["number"])
    args.ledger.parent.mkdir(parents=True, exist_ok=True)
    args.ledger.write_text(json.dumps(data, indent=2) + "\n")
    for num in sorted(want):
        print(f"#{num:>7} {verdict_map[num]:<20} {posts[num]['title'][:80]}")
    print(f"ledger now holds {len(data['reviews'])} reviews")


if __name__ == "__main__":
    main()
