#!/usr/bin/env bash
# Regression gate for the reduced ICU parseDate select chain.
#
# The local CVP rewrite proves that the U16 modular range guard and the wide
# subtraction describe the same nonnegative value, folds the redundant
# `r > -1`, then removes the false-arm select from an add whose result is only
# observed on the matching true edge.  This gate pins both the generated shape
# and exhaustive runtime parity; -fwrapv makes the signed prefix addition's
# wrap behavior explicit at INT_MIN/INT_MAX.
set -euo pipefail

root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
CCC=${CCC:-$root/target/fastbuild/lccc}
GCC=${GCC:-gcc-16}
CLANG=${CLANG:-clang-23}
ICX=${ICX:-}
SRC=$root/tests/regression/parse_wide_select_chain.c
FLAGS_FILE=$root/tests/regression/parse_wide_select_chain.flags
read -r -a FLAGS < "$FLAGS_FILE"
[[ ${#FLAGS[@]} -gt 0 ]] || { echo "parse_wide gate: no flags in $FLAGS_FILE" >&2; exit 1; }

[[ -x $CCC ]] || { echo "parse_wide gate: lccc not executable: $CCC" >&2; exit 1; }
command -v "$GCC" >/dev/null || { echo "parse_wide gate: GCC oracle not found: $GCC" >&2; exit 1; }
command -v "$CLANG" >/dev/null || { echo "parse_wide gate: Clang oracle not found: $CLANG" >&2; exit 1; }
[[ $($GCC -dumpfullversion) == 16.2.0 ]] || {
    echo "parse_wide gate: requires GCC 16.2.0, got $($GCC -dumpfullversion)" >&2; exit 1;
}
[[ $($CLANG -dumpversion) == 23.1.7 ]] || {
    echo "parse_wide gate: requires Clang 23.1.7, got $($CLANG -dumpversion)" >&2; exit 1;
}
if [[ ${LCCC_REQUIRE_ICX:-0} == 1 && -z $ICX ]]; then
    echo "parse_wide gate: ICX is required but ICX is unset" >&2
    exit 1
fi
if [[ -n $ICX ]]; then
    command -v "$ICX" >/dev/null || { echo "parse_wide gate: ICX not found: $ICX" >&2; exit 1; }
    icx_version=$("$ICX" --version)
    if [[ $icx_version != *2026.2* ]]; then
        icx_first_line=${icx_version%%$'\n'*}
        echo "parse_wide gate: expected ICX 2026.2, got: $icx_first_line" >&2
        exit 1
    fi
fi

work=$(mktemp -d "${TMPDIR:-/tmp}/lccc-parse-wide.XXXXXX")
trap 'rm -rf "$work"' EXIT

# Compare LCCC with the transformation enabled and disabled against the same
# full-domain test driver, plus the three independent compiler front ends.
gcc_include=$($GCC -print-file-name=include)
"$GCC" "${FLAGS[@]}" "$SRC" -o "$work/gcc"
"$CLANG" "${FLAGS[@]}" "$SRC" -o "$work/clang"
"$CCC" -I"$gcc_include" "${FLAGS[@]}" "$SRC" -o "$work/lccc"
env CCC_DISABLE_PASSES=cvp "$CCC" -I"$gcc_include" "${FLAGS[@]}" "$SRC" -o "$work/lccc-no-cvp"
expected=$("$work/gcc")
for compiler in clang lccc lccc-no-cvp; do
    actual=$("$work/$compiler")
    [[ $actual == "$expected" ]] || {
        printf 'parse_wide gate: %s checksum %s != GCC 16.2 %s\n' \
            "$compiler" "$actual" "$expected" >&2
        exit 1
    }
done

if [[ -n $ICX ]]; then
    "$ICX" -O2 -fwrapv "$SRC" -o "$work/icx"
    actual=$("$work/icx")
    [[ $actual == "$expected" ]] || {
        printf 'parse_wide gate: ICX checksum %s != GCC 16.2 %s\n' "$actual" "$expected" >&2
        exit 1
    }
fi

# The pass must change code, not just preserve results: the post-fold function
# has fewer instructions and no second comparison against the -1 sentinel.
"$CCC" -I"$gcc_include" "${FLAGS[@]}" -march=x86-64-v3 -S "$SRC" -o "$work/enabled.s"
env CCC_DISABLE_PASSES=cvp "$CCC" -I"$gcc_include" "${FLAGS[@]}" -march=x86-64-v3 \
    -S "$SRC" -o "$work/disabled.s"
python3 - "$work/enabled.s" "$work/disabled.s" <<'PY'
import re
import sys
from pathlib import Path


def body(path: str, function: str) -> list[str]:
    lines = Path(path).read_text().splitlines()
    label = re.compile(rf"^{re.escape(function)}:")
    size = re.compile(rf"^\.size\s+{re.escape(function)}\b")
    inside = False
    out: list[str] = []
    for line in lines:
        if label.match(line):
            inside = True
            continue
        if inside and size.match(line):
            break
        if not inside:
            continue
        text = line.split("#", 1)[0].strip()
        if not text or text.startswith(".") or text.endswith(":"):
            continue
        out.append(text)
    if not out:
        raise SystemExit(f"parse_wide gate: no {function} body found in {path}")
    return out


enabled_wide = body(sys.argv[1], "parse_wide")
disabled_wide = body(sys.argv[2], "parse_wide")
sentinel_cmp = re.compile(r"\bcmp[bwlq]?\s+\$(?:-1|0xffffffff)\b")
if len(enabled_wide) >= len(disabled_wide):
    raise SystemExit(
        f"parse_wide gate: expected shorter code with CVP ({len(enabled_wide)} vs "
        f"{len(disabled_wide)} instructions)"
    )
if sentinel_cmp.search("\n".join(enabled_wide)):
    raise SystemExit("parse_wide gate: redundant comparison against the -1 sentinel survived")
if not sentinel_cmp.search("\n".join(disabled_wide)):
    raise SystemExit("parse_wide gate: CVP-off control did not retain the sentinel comparison")

# The second function isolates `select(c, x + select(c, a, b), other)` so its
# improvement cannot be attributed to the implied-comparison fold above.
enabled_add = body(sys.argv[1], "same_condition_select_add")
disabled_add = body(sys.argv[2], "same_condition_select_add")
if len(enabled_add) >= len(disabled_add):
    raise SystemExit(
        "same-condition select/add gate: expected shorter code with CVP "
        f"({len(enabled_add)} vs {len(disabled_add)} instructions)"
    )
print(
    f"parse_wide shape: CVP {len(enabled_wide)} instructions, CVP-off "
    f"{len(disabled_wide)}; redundant sentinel compare removed"
)
print(
    f"same-condition select/add shape: CVP {len(enabled_add)} instructions, "
    f"CVP-off {len(disabled_add)}; inner select removed"
)
PY

printf 'parse_wide parity: PASS (GCC 16.2.0, Clang 23.1.7, LCCC enabled and CVP-off'
if [[ -n $ICX ]]; then
    printf ', ICX 2026.2'
fi
printf ') checksum %s\n' "$expected"
