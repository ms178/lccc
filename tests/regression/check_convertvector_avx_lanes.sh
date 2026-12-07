#!/usr/bin/env bash
# __builtin_convertvector over 8 x i32 <-> 8 x f32 (the 256-bit pair).
#
# Part 1 -- code shape.  With AVX in the function the pair must lower to one
# packed instruction each way (vcvtdq2ps / vcvttps2dq on a ymm) and no
# scalar lane loop.  Without AVX it must emit no ymm instruction at all and
# keep the lane loop, because a non-AVX TU cannot execute VEX.256 code.
#
# Part 2 -- values.  The same source, built by lccc with and without AVX and
# by GCC 16.2 with -mavx2, must print identical bits (rounding of 2^24 + 1,
# truncation toward zero, both signs).
#
# Regression pinned here: before this lowering both pairs took the scalar
# lane loop at every ISA level, about 40 instructions per call through the
# stack, where GCC emits one vcvtdq2ps.
set -euo pipefail
root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
ccc=${CCC:-$root/target/fastbuild/lccc}
gcc_bin=${GCC:-gcc}
src="$root/tests/regression/builtin_convertvector_avx_lanes.c"
[ -x "$ccc" ] || { echo "FAIL: compiler not built: $ccc" >&2; exit 1; }
[ -f "$src" ] || { echo "FAIL: missing $src" >&2; exit 1; }

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail=0
check() { # check <description> <0|1 result>
    if [ "$2" = 1 ]; then
        echo "  ok   $1"
    else
        echo "  FAIL $1" >&2
        fail=1
    fi
}

# Part 1a: AVX build.
"$ccc" -O2 -mavx2 -S "$src" -o "$tmp/avx.s"
n_fl=$(grep -cE '^[[:space:]]*vcvtdq2ps[[:space:]]+%ymm' "$tmp/avx.s" || true)
n_fx=$(grep -cE '^[[:space:]]*vcvttps2dq[[:space:]]+%ymm' "$tmp/avx.s" || true)
n_lane=$(grep -cE '^[[:space:]]*(vcvtsi2ssl?|cvtsi2ssl?|cvttss2sil?)[[:space:]]' "$tmp/avx.s" || true)
check "AVX: i32->f32 is one vcvtdq2ps %ymm (found $n_fl)" "$([ "$n_fl" -ge 1 ] && echo 1 || echo 0)"
check "AVX: f32->i32 is one vcvttps2dq %ymm (found $n_fx)" "$([ "$n_fx" -ge 1 ] && echo 1 || echo 0)"
check "AVX: no scalar lane conversion left (found $n_lane)" "$([ "$n_lane" -eq 0 ] && echo 1 || echo 0)"

# Part 1b: non-AVX build keeps the lane loop and emits no ymm.
"$ccc" -O2 -S "$src" -o "$tmp/sse.s"
n_ymm=$(grep -cE '%ymm' "$tmp/sse.s" || true)
n_lane2=$(grep -cE '^[[:space:]]*(vcvtsi2ssl?|cvtsi2ssl?|cvttss2sil?)[[:space:]]' "$tmp/sse.s" || true)
check "non-AVX: no ymm instruction (found $n_ymm)" "$([ "$n_ymm" -eq 0 ] && echo 1 || echo 0)"
check "non-AVX: scalar lane loop kept (found $n_lane2)" "$([ "$n_lane2" -ge 1 ] && echo 1 || echo 0)"

# Part 2: bit-exact values against GCC.
"$ccc" -O2 -mavx2 "$src" -o "$tmp/l_avx"
"$ccc" -O2 "$src" -o "$tmp/l_sse"
"$gcc_bin" -O2 -mavx2 "$src" -o "$tmp/g_avx"
"$tmp/l_avx" > "$tmp/l_avx.out"
"$tmp/l_sse" > "$tmp/l_sse.out"
"$tmp/g_avx" > "$tmp/g_avx.out"
if cmp -s "$tmp/g_avx.out" "$tmp/l_avx.out"; then
    check "AVX build matches GCC 16.2 bit for bit" 1
else
    check "AVX build matches GCC 16.2 bit for bit" 0
    diff "$tmp/g_avx.out" "$tmp/l_avx.out" >&2 || true
fi
if cmp -s "$tmp/g_avx.out" "$tmp/l_sse.out"; then
    check "non-AVX build matches GCC 16.2 bit for bit" 1
else
    check "non-AVX build matches GCC 16.2 bit for bit" 0
    diff "$tmp/g_avx.out" "$tmp/l_sse.out" >&2 || true
fi

if [ "$fail" -ne 0 ]; then
    echo "convertvector 8-lane AVX lowering: FAIL" >&2
    exit 1
fi
echo "convertvector 8-lane AVX lowering: PASS"
