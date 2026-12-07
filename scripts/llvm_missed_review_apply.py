#!/usr/bin/env python3
"""Apply a batch of review verdicts to the LLVM missed-optimization ledger.

Reads a JSON batch file: {"cohort": "...", "reviews": [{"number": N,
"verdict": "...", "review_note": "..."}]} and merges them into the ledger
produced by scripts/llvm_missed_review_ledger.py (same schema, idempotent by
issue number). Bodies are hashed from the posts snapshot so the verdict is
bound to the exact text that was read.

Usage:
    scripts/llvm_missed_review_apply.py --posts work/llvm-missed/posts.jsonl \
        --ledger work/llvm-missed/review-ledger.json --batch batch.json
"""

from __future__ import annotations

import argparse
import hashlib
import json
from datetime import datetime, timezone
from pathlib import Path

VERDICTS = {"covered-limited", "reviewed-deferred", "reviewed-partial", "needs-experiment"}


def digest(text: str) -> str:
    return hashlib.sha256(text.encode()).hexdigest()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--posts", type=Path, required=True)
    parser.add_argument("--ledger", type=Path, required=True)
    parser.add_argument("--batch", type=Path, required=True)
    args = parser.parse_args()

    posts: dict[int, dict] = {}
    with args.posts.open() as stream:
        for line in stream:
            line = line.strip()
            if line:
                item = json.loads(line)
                posts[int(item["number"])] = item

    batch = json.loads(args.batch.read_text())
    cohort = batch["cohort"]
    now = datetime.now(timezone.utc).isoformat()

    data = json.loads(args.ledger.read_text()) if args.ledger.exists() else {
        "reviews": [], "version": 2
    }
    existing = {r["number"] for r in data["reviews"]}
    added = 0
    for rev in batch["reviews"]:
        num = int(rev["number"])
        verdict = rev["verdict"]
        if verdict not in VERDICTS:
            parser.error(f"unknown verdict {verdict!r} for #{num}")
        if num not in posts:
            parser.error(f"#{num} not in the posts snapshot")
        item = posts[num]
        entry = {
            "number": num,
            "url": item.get("html_url", ""),
            "title": item.get("title", ""),
            "state": item.get("state", "?"),
            "is_pr": "pull_request" in item,
            "updated_at": item.get("updated_at", ""),
            "cohort": cohort,
            "verdict": verdict,
            "review_note": rev.get("review_note", ""),
            "archive_sha256": digest(item.get("body") or ""),
            "reviewed_at": now,
        }
        data["reviews"] = [r for r in data["reviews"] if r.get("number") != num]
        data["reviews"].append(entry)
        if num not in existing:
            added += 1
    data["reviews"].sort(key=lambda r: r["number"])
    args.ledger.write_text(json.dumps(data, indent=2) + "\n")
    print(f"applied {len(batch['reviews'])} verdicts ({added} new); "
          f"ledger now holds {len(data['reviews'])} reviews")


if __name__ == "__main__":
    main()
