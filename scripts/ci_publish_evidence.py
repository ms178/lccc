#!/usr/bin/env python3
"""Publish lossless small JSON receipts through the GitHub Checks API.

Artifacts remain the primary download. This deterministic, hashed transport is
for clients that can reach api.github.com but not Actions' blob/log storage.
Each invocation emits at most ten notices of less than 4,000 characters; split
large reports over explicit workflow steps with --parts/--part. Check the sum
of all reports plus other notices with --check-budget: the job-wide cap is 50,
not ten times the number of steps. Never truncate samples or drop chunks.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import json
from pathlib import Path
import re
import zlib


def payload(report):
    raw = json.dumps(report, sort_keys=True, separators=(',', ':'), allow_nan=False).encode()
    digest = hashlib.sha256(raw).hexdigest()
    encoded = base64.b64encode(zlib.compress(raw, 9)).decode('ascii')
    chunks = [encoded[i:i+3500] for i in range(0, len(encoded), 3500)]
    return digest, chunks


def check_budget(reports, parts, reserved_notices):
    """Fail before publication if any step or the complete job would truncate.

    `reserved_notices` covers other steps (toolchain, IPA/LRS, frontend, and
    the single library identity notice). It is not a request to omit samples.
    """
    if not reports or parts < 1 or not 0 <= reserved_notices <= 50:
        raise ValueError('invalid job budget')
    counts = [len(payload(report)[1]) for report in reports]
    if any((count + parts - 1) // parts > 10 for count in counts):
        raise ValueError('receipt exceeds ten notices per step; increase --parts, never truncate it')
    total = sum(counts) + reserved_notices
    if total > 50:
        raise ValueError('receipts exceed fifty annotations per job; reduce redundant notices or use another job')
    return dict(receipt_chunks=counts, reserved_notices=reserved_notices, total=total, limit=50)


def encode(report, label, part=0, parts=1):
    if not re.fullmatch(r'[A-Z][A-Z0-9_]{0,39}', label):
        raise ValueError('label must be a short uppercase identifier')
    if parts < 1 or not 0 <= part < parts:
        raise ValueError('invalid part selection')
    digest, chunks = payload(report)
    if (len(chunks) + parts - 1) // parts > 10:
        raise ValueError('receipt exceeds ten notices per step; increase --parts, never truncate it')
    messages = []
    for index, chunk in enumerate(chunks):
        if index % parts != part:
            continue
        row = dict(label=label, part=part, parts=parts, chunk=index, chunks=len(chunks),
                   sha256=digest, codec='zlib+base64/canonical-json', data=chunk)
        message = json.dumps(row, separators=(',', ':'), sort_keys=True)
        if len(message) >= 4000:
            raise ValueError('annotation too large')
        messages.append('::notice::EVIDENCE ' + message)
    return messages


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument('report', type=Path, nargs='+')
    ap.add_argument('--label')
    ap.add_argument('--part', type=int, default=0)
    ap.add_argument('--parts', type=int, default=1)
    ap.add_argument('--check-budget', action='store_true')
    ap.add_argument('--reserved-notices', type=int, default=0)
    ns = ap.parse_args(argv)
    if ns.check_budget:
        if ns.label is not None or ns.part != 0:
            ap.error('--check-budget does not publish a label or a selected part')
        budget = check_budget([json.loads(path.read_text()) for path in ns.report],
                              ns.parts, ns.reserved_notices)
        print('evidence annotation budget: ' + json.dumps(budget, sort_keys=True))
    else:
        if len(ns.report) != 1 or ns.label is None or ns.reserved_notices:
            ap.error('publication requires one report and --label; use --check-budget for the job budget')
        for line in encode(json.loads(ns.report[0].read_text()), ns.label, ns.part, ns.parts):
            print(line, flush=True)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
