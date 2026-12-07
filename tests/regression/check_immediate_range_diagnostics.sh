#!/usr/bin/env bash
# The immediates of the AVX-512 lane and element intrinsics are constants of a
# width GCC 16.2 gives each one. The header checks the constant at the call
# (`__builtin_lccc_imm{1,2,8}`), so:
#
#   - a value past the width (256 for an 8-bit immediate, 2 for a 1-bit one)
#     and a negative value are refused;
#   - a value that is not a constant (a parameter) is refused, as GCC refuses
#     it: the immediate must be known at the call;
#   - the largest legal value of each width compiles.
#
# Every refusal must be placed on the line of the call, which is what the
# values oracle (scripts/x86_intrinsic_values.py) checks for each constant GCC
# refuses. This script is the self-contained form of that check.
set -euo pipefail

root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
CCC=${CCC:-$root/target/fastbuild/lccc}
if [[ ! -x $CCC ]]; then
    echo "FAIL: $CCC not built" >&2
    exit 1
fi
CCC=$(cd "$(dirname -- "$CCC")" && pwd)/$(basename -- "$CCC")

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
flags=(-mavx2 -mavx512f -mavx512bw -mavx512vl -mavx512dq -O2 -c)
fail=0

# refuse NAME LINE_OF_CALL 'C source with the call on that line'
refuse() {
    local label=$1 src=$2 line=$3
    local file="$work/$label.c"
    printf '%s\n' "$src" > "$file"
    local err="$work/$label.err"
    if "$CCC" "${flags[@]}" "$file" -o "$work/$label.o" 2> "$err"; then
        echo "FAIL $label: lccc accepted a call GCC 16.2 refuses"
        fail=1
        return
    fi
    if ! grep -q "$label.c:$line:" "$err"; then
        echo "FAIL $label: refused, but not placed on line $line"
        head -3 "$err"
        fail=1
        return
    fi
    echo "PASS $label refused at line $line"
}

# accept LABEL 'C source'
accept() {
    local label=$1 src=$2
    local file="$work/$label.c"
    printf '%s\n' "$src" > "$file"
    if ! "$CCC" "${flags[@]}" "$file" -o "$work/$label.o" 2> "$work/$label.err"; then
        echo "FAIL $label: lccc refused a legal immediate"
        head -3 "$work/$label.err"
        fail=1
        return
    fi
    echo "PASS $label accepted"
}

# Header prologue shared by the cases: every call is on line 3.
H='#include <immintrin.h>
__m512 a512; __m512 b512; __m256 a256; __m256 b256; __m256i v256i; __m512i v512i;'

refuse permute_ps_256 "$H
__m512 r(void) { return _mm512_permute_ps(a512, 256); }" 3
refuse permute_ps_neg "$H
__m512 r(void) { return _mm512_permute_ps(a512, -1); }" 3
refuse shuffle_f32x4_512_256 "$H
__m512 r(void) { return _mm512_shuffle_f32x4(a512, b512, 256); }" 3
refuse shuffle_f32x4_256_4 "$H
__m256 r(void) { return _mm256_shuffle_f32x4(a256, b256, 4); }" 3
refuse extractf32x4_256_2 "$H
__m128 r(void) { return _mm256_extractf32x4_ps(a256, 2); }" 3
refuse insertf32x4_256_2 "$H
__m256 r(void) { return _mm256_insertf32x4(a256, _mm_setzero_ps(), 2); }" 3
refuse extractf64x4_512_2 "$H
__m256d r(void) { return _mm512_extractf64x4_pd(_mm512_setzero_pd(), 2); }" 3
refuse alignr_epi8_256_256 "$H
__m256i r(void) { return _mm256_alignr_epi8(v256i, v256i, 256); }" 3
refuse shufflehi_epi16_256 "$H
__m256i r(void) { return _mm256_shufflehi_epi16(v256i, 256); }" 3
# A parameter is not a constant: refused, as GCC refuses it.
refuse shuffle_f32x4_512_runtime "$H
__m512 r(int n) { return _mm512_shuffle_f32x4(a512, b512, n); }" 3

accept permute_ps_512_255 "$H
__m512 r(void) { return _mm512_permute_ps(a512, 255); }"
accept shuffle_f32x4_256_3 "$H
__m256 r(void) { return _mm256_shuffle_f32x4(a256, b256, 3); }"
accept extractf32x4_256_1 "$H
__m128 r(void) { return _mm256_extractf32x4_ps(a256, 1); }"
accept insertf32x4_512_3 "$H
__m512 r(void) { return _mm512_insertf32x4(a512, _mm_setzero_ps(), 3); }"
accept alignr_epi8_256_255 "$H
__m256i r(void) { return _mm256_alignr_epi8(v256i, v256i, 255); }"
accept permute4x64_pd_255 "$H
__m256d r(void) { return _mm256_permute4x64_pd(_mm256_setzero_pd(), 255); }"

if [[ $fail -ne 0 ]]; then
    echo "FAIL: immediate range diagnostics"
    exit 1
fi
echo "PASS: immediate range diagnostics"
