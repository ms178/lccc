#!/usr/bin/env bash
# Regression gate for reduced parser sentinel/select chains.
#
# CVP proves the modular U16 and U32 range guards describe the same
# nonnegative value as their wider subtraction, folds the redundant `r > -1`,
# then removes the false-arm select from an add whose result is observed only
# on the matching true edge. This gate pins generated shape and runtime parity
# against independent compilers; it exhausts U16, covers U32 wrap boundaries
# plus deterministic random samples, and uses -fwrapv to make signed-prefix
# wrap behavior explicit at INT_MIN/INT_MAX.
set -euo pipefail

root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
CCC=${CCC:-$root/target/fastbuild/lccc}
CCC_I686=${CCC_I686:-}
CCC_ARM=${CCC_ARM:-}
CCC_RISCV=${CCC_RISCV:-}
GCC=${GCC:-gcc-16}
CLANG=${CLANG:-clang-23}
ICX=${ICX:-}
SRC=$root/tests/regression/parse_wide_select_chain.c
CROSS_SRC=$root/tests/regression/parse_wide_u32_shape.c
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

cross_names=(i686 arm riscv)
cross_compilers=("$CCC_I686" "$CCC_ARM" "$CCC_RISCV")
if [[ ${LCCC_REQUIRE_CROSS_TARGETS:-0} == 1 ]]; then
    for i in "${!cross_names[@]}"; do
        [[ -n ${cross_compilers[i]} && -x ${cross_compilers[i]} ]] || {
            echo "parse_wide gate: required ${cross_names[i]} compiler is missing: ${cross_compilers[i]}" >&2
            exit 1
        }
    done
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

# The U32 case exercises the generic rule without an intermediate
# zero-extension: `delta` itself is the unsigned comparison operand, while
# the selected value is computed in I64.
enabled_u32 = body(sys.argv[1], "parse_wide_u32")
disabled_u32 = body(sys.argv[2], "parse_wide_u32")
if len(enabled_u32) >= len(disabled_u32):
    raise SystemExit(
        "parse_wide_u32 gate: expected shorter code with CVP "
        f"({len(enabled_u32)} vs {len(disabled_u32)} instructions)"
    )
if sentinel_cmp.search("\n".join(enabled_u32)):
    raise SystemExit("parse_wide_u32 gate: redundant sentinel comparison survived")
if not sentinel_cmp.search("\n".join(disabled_u32)):
    raise SystemExit("parse_wide_u32 gate: CVP-off control lost the sentinel comparison")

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
    f"parse_wide_u32 shape: CVP {len(enabled_u32)} instructions, "
    f"CVP-off {len(disabled_u32)}; redundant sentinel compare removed"
)
print(
    f"same-condition select/add shape: CVP {len(enabled_add)} instructions, "
    f"CVP-off {len(disabled_add)}; inner select removed"
)
PY

for i in "${!cross_names[@]}"; do
    target=${cross_names[i]}
    compiler=${cross_compilers[i]}
    [[ -n $compiler ]] || continue
    if [[ ! -x $compiler && $compiler != /* ]]; then
        compiler=$root/$compiler
    fi
    [[ -x $compiler ]] || {
        echo "parse_wide gate: ${target} compiler is not executable: $compiler" >&2
        exit 1
    }
    "$compiler" -O2 -S "$CROSS_SRC" -o "$work/$target-enabled.s"
    env CCC_DISABLE_PASSES=cvp "$compiler" -O2 -S "$CROSS_SRC" \
        -o "$work/$target-disabled.s"
    python3 - "$target" "$work/$target-enabled.s" "$work/$target-disabled.s" <<'PY'
import re
import sys
from pathlib import Path


def body(path: str) -> list[str]:
    lines = Path(path).read_text().splitlines()
    label = re.compile(r"^parse_wide_u32_shape:")
    size = re.compile(r"^\s*\.size\s+parse_wide_u32_shape\b")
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
        raise SystemExit(f"{path}: parse_wide_u32_shape body missing")
    return out


enabled = body(sys.argv[2])
disabled = body(sys.argv[3])
if len(enabled) >= len(disabled):
    raise SystemExit(
        f"{sys.argv[1]} parse_wide_u32_shape: CVP did not shorten code "
        f"({len(enabled)} vs {len(disabled)} instructions)"
    )
print(
    f"{sys.argv[1]} parse_wide_u32_shape: CVP {len(enabled)} instructions, "
    f"CVP-off {len(disabled)}"
)
PY
done

printf 'parse_wide parity: PASS (GCC 16.2.0, Clang 23.1.7, LCCC enabled and CVP-off'
if [[ -n $ICX ]]; then
    printf ', ICX 2026.2'
fi
printf ') checksum %s\n' "$expected"
