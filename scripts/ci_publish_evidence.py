#!/usr/bin/env python3
"""Publish lossless small JSON receipts through the GitHub Checks API.

Artifacts remain the primary download. This deterministic, hashed transport is
for clients that can reach api.github.com but not Actions' blob/log storage.
Each invocation emits at most ten notices of less than 4,000 characters; split
large reports over explicit workflow steps with --parts/--part. Never truncate
samples or silently drop chunks to fit the annotation limit.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import json
from pathlib import Path
import re
import zlib


def encode(report, label, part=0, parts=1):
    if not re.fullmatch(r'[A-Z][A-Z0-9_]{0,39}', label):
        raise ValueError('label must be a short uppercase identifier')
    if parts < 1 or not 0 <= part < parts:
        raise ValueError('invalid part selection')
    raw = json.dumps(report, sort_keys=True, separators=(',', ':'), allow_nan=False).encode()
    digest = hashlib.sha256(raw).hexdigest()
    payload = base64.b64encode(zlib.compress(raw, 9)).decode('ascii')
    chunks = [payload[i:i+3500] for i in range(0, len(payload), 3500)]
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


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument('report', type=Path)
    ap.add_argument('--label', required=True)
    ap.add_argument('--part', type=int, default=0)
    ap.add_argument('--parts', type=int, default=1)
    ns = ap.parse_args()
    for line in encode(json.loads(ns.report.read_text()), ns.label, ns.part, ns.parts):
        print(line, flush=True)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
