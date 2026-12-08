#!/usr/bin/env bash
# Structural and runtime contract for select_direct_cmov.c.
set -euo pipefail

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH='' cd -- "$here/../.." && pwd)
CCC=${CCC:-$root/target/fastbuild/lccc}
source=$here/select_direct_cmov.c
[[ -x $CCC ]] || { echo "check_select_direct_cmov: lccc not found at $CCC" >&2; exit 1; }
work=$(mktemp -d "${TMPDIR:-/tmp}/lccc-direct-cmov.XXXXXX")
trap 'rm -rf "$work"' EXIT

flags=(-O2 -march=x86-64-v3)
"$CCC" "${flags[@]}" "$source" -o "$work/run"
"$work/run"
"$CCC" "${flags[@]}" -S "$source" -o "$work/select.s"

python3 - "$work/select.s" <<'PY'
import re
import sys
from pathlib import Path

lines = Path(sys.argv[1]).read_text().splitlines()
label = re.compile(r"^pick:")
size = re.compile(r"^\.size\s+pick\b")
inside = False
body: list[str] = []
for line in lines:
    if label.match(line):
        inside = True
        continue
    if inside and size.match(line):
        break
    if not inside:
        continue
    instruction = line.split("#", 1)[0].strip()
    if not instruction or instruction.startswith(".") or instruction.endswith(":"):
        continue
    body.append(instruction)
if not body:
    raise SystemExit("check_select_direct_cmov: no out-of-line pick body found")

cmov = re.compile(r"^cmov[a-z]+\s+%[a-z0-9]+,\s*%[a-z0-9]+\b")
if not any(cmov.match(line) for line in body):
    raise SystemExit(
        "check_select_direct_cmov: pick has no register-to-register cmov:\n"
        + "\n".join(body)
    )
staging = re.compile(r"^mov(?:b|w|l|q)\s+[^,]+,\s*%(?:e?rcx|cx|cl|ch)\b")
if any(staging.match(line) for line in body):
    raise SystemExit(
        "check_select_direct_cmov: RCX staging copy survived in pick:\n"
        + "\n".join(body)
    )
print("check_select_direct_cmov: pick uses a direct register cmov without RCX staging")
PY

echo "check_select_direct_cmov: PASS (runtime range and direct-cmov assembly contract)"
