#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
ccc=${CCC:-target/fastbuild/lccc}
gcc=${GCC:-gcc}
source=tests/regression/ivsr_reverse_affine.c
td=$(mktemp -d)
trap 'rm -rf "$td"' EXIT
inc=$("$gcc" -print-file-name=include)

# The regression's `anchor = k - 1; i < k; array[anchor - i]` loop is the
# measured x86 case for the reverse-index exit-test fusion. Verify the pass
# actually selects it, in addition to checking the program's output below.
if [[ $(uname -m) == x86_64 ]]; then
    if ! env CCC_IVSR_DEBUG=1 CCC_DEBUG_LOOP_IDIOM=1 "$ccc" -I"$inc" -O2 -S "$source" \
        -o "$td/reverse-index-fusion.s" 2>"$td/reverse-index-fusion.log"; then
        cat "$td/reverse-index-fusion.log" >&2
        echo "reverse affine: failed to inspect the x86-64 IVSR exit-test fusion" >&2
        exit 1
    fi
    if ! grep -Fq 'reverse-index exit test' "$td/reverse-index-fusion.log"; then
        cat "$td/reverse-index-fusion.log" >&2
        echo "reverse affine: expected reverse-index exit-test fusion did not fire" >&2
        exit 1
    fi
    if ! grep -Fq '[TRI-REDUCE] collapsed reverse_prefix_sum outer=' "$td/reverse-index-fusion.log"; then
        cat "$td/reverse-index-fusion.log" >&2
        echo "reverse affine: expected triangular reverse-prefix reduction did not fire" >&2
        exit 1
    fi
    if grep -Fq '[TRI-REDUCE] collapsed reverse_prefix_sum_with_latch_effect' "$td/reverse-index-fusion.log"; then
        cat "$td/reverse-index-fusion.log" >&2
        echo "reverse affine: triangular reduction discarded an outer-latch side effect" >&2
        exit 1
    fi
    echo "reverse affine: x86-64 IVSR exit fusion and fail-closed triangular reduction observed"
fi

run_case() {
    local name=$1
    shift
    "$@" -o "$td/$name" "$source"
    "$td/$name"
}

# The narrow reverse-affine address recurrence is production-enabled on
# x86-64, independently of the broader scalar-derived opt-in. Exercise both
# pipeline modes at every main optimization level; signed wrapping must keep
# the original arithmetic domain in either mode.
for opt in -O0 -O1 -O2 -O3 -Os -Oz; do
    run_case "gcc-$opt" "$gcc" "$opt"
    run_case "default-$opt" env -u CCC_IVSR_SCALAR_DERIVED "$ccc" -I"$inc" "$opt"
    run_case "opt-in-$opt" env CCC_IVSR_SCALAR_DERIVED=1 "$ccc" -I"$inc" "$opt"
    echo "reverse affine: native $opt default/opt-in PASS"
done
run_case wrapv-default env -u CCC_IVSR_SCALAR_DERIVED "$ccc" -I"$inc" -O2 -fwrapv
run_case wrapv-opt-in env CCC_IVSR_SCALAR_DERIVED=1 "$ccc" -I"$inc" -O2 -fwrapv
echo "reverse affine: native -O2 -fwrapv PASS (wrap guard holds with/without scalar opt-in)"

gcc32_ok=1
if ! printf 'int main(void) { return 0; }\n' >"$td/i386-probe.c" \
    || ! "$gcc" -m32 "$td/i386-probe.c" -o "$td/i386-probe" 2>"$td/i386-probe.err" \
    || ! "$td/i386-probe" >/dev/null 2>&1; then
    gcc32_ok=0
fi
if [[ $gcc32_ok == 1 ]]; then
    flags=(-m32 -msse2 -I"$inc")
    run_case i686-gcc "$gcc" -O2 "${flags[@]}"
    run_case i686-default env -u CCC_IVSR_SCALAR_DERIVED "$ccc" -O2 "${flags[@]}"
    run_case i686-opt-in env CCC_IVSR_SCALAR_DERIVED=1 "$ccc" -O2 "${flags[@]}"
    run_case i686-wrapv env CCC_IVSR_SCALAR_DERIVED=1 "$ccc" -O2 -fwrapv "${flags[@]}"
    echo "reverse affine: i686 -O2 default/opt-in/wrapv PASS (arm is target-gated off)"
else
    echo "reverse affine: SKIP i686 runtime (host has no working gcc -m32)"
fi
