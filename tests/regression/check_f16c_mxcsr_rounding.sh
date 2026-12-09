#!/usr/bin/env bash
# Gate: the F16C scalar and MXCSR-controlled narrowing forms are correct.
#
# Four properties, each decided by the software reference in
# tests/intrinsics/f16_softref.h, never by another compiler:
#
#   1. tests/regression/f16c_mxcsr_rounding.c prints mxcsr_mismatches 0 at
#      -O0, -O1, -O2 and -O3 (a loop-invariant conversion under each
#      MXCSR.RC, the full narrowing grid under MXCSR, and the VEX.128 rule that
#      bits 127:64 of a register destination are zeroed).
#   2. _cvtss_sh's immediate is a compile-time constant in [0, 255]: a
#      non-constant immediate, and 256, are each one `file:line:col: error:`
#      diagnostic and a nonzero exit; 255 compiles. These are the rules GCC 16.2
#      applies (both reject the same three programs).
#   3. _cvtsh_ss and _cvtss_sh require -mf16c: without it the build fails.
#   4. Informational only, not gated: GCC 16.2 and Clang 23.1.7 run the same
#      program. GCC -O2 and Clang -O2 are wrong on it (measured in the commit
#      that added this gate); the numbers are printed so the difference stays
#      visible.
#
# Usage:
#   tests/regression/check_f16c_mxcsr_rounding.sh [--lccc PATH] [--reference CC]
set -euo pipefail

LCCC=""
REFERENCE=""
while [ $# -gt 0 ]; do
    case "$1" in
        --lccc) LCCC="$2"; shift 2 ;;
        --reference) REFERENCE="$2"; shift 2 ;;
        -h|--help) sed -n '2,24p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "check_f16c_mxcsr_rounding: unknown argument '$1'" >&2; exit 2 ;;
    esac
done

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
CC="${LCCC:-$ROOT/target/fastbuild/lccc}"
SRC="$ROOT/tests/regression/f16c_mxcsr_rounding.c"
INC="$ROOT/include"
[ -x "$CC" ] || { echo "FAIL: lccc binary '$CC' is not executable" >&2; exit 1; }
[ -f "$SRC" ] || { echo "FAIL: missing source $SRC" >&2; exit 1; }

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
fail=0

echo "check_f16c_mxcsr_rounding: MXCSR-controlled and scalar F16C narrowing"

# 1. The program, at every optimization level, against the software reference.
for O in -O0 -O1 -O2 -O3; do
    if ! "$CC" -mavx -mf16c "$O" -w -I"$INC" "$SRC" -o "$WORK/mx$O" 2>"$WORK/c$O.log"; then
        echo "FAIL: lccc $O cannot build the MXCSR fixture:" >&2
        cat "$WORK/c$O.log" >&2
        fail=1
        continue
    fi
    rc=0
    "$WORK/mx$O" > "$WORK/out$O.txt" || rc=$?
    if [ "$rc" -ne 0 ] || ! grep -qx 'mxcsr_mismatches 0' "$WORK/out$O.txt"; then
        echo "FAIL: lccc $O disagrees with the software reference (rc=$rc):" >&2
        cat "$WORK/out$O.txt" >&2
        fail=1
    else
        echo "  ok  lccc $O: $(grep -c '' "$WORK/out$O.txt") output lines, mxcsr_mismatches 0"
    fi
done

# 2. Immediate range and constness: one diagnostic each, the same verdicts as GCC.
probe() { # probe <name> <source> <want: reject|accept>
    local name=$1 src=$2 want=$3 rc errs
    printf '%s\n' "$src" > "$WORK/$name.c"
    rc=0
    "$CC" -mf16c -c -I"$INC" "$WORK/$name.c" -o "$WORK/$name.o" 2>"$WORK/$name.log" || rc=$?
    errs=$(grep -cE ':[0-9]+:[0-9]+: error:' "$WORK/$name.log" || true)
    if [ "$want" = reject ]; then
        if [ "$rc" -eq 0 ] || [ "$errs" -ne 1 ]; then
            echo "FAIL: $name should be rejected with one error (rc=$rc errors=$errs)" >&2
            fail=1
        else
            echo "  ok  $name rejected with one diagnostic"
        fi
    else
        if [ "$rc" -ne 0 ]; then
            echo "FAIL: $name should compile (rc=$rc):" >&2
            sed -n '1,3p' "$WORK/$name.log" >&2
            fail=1
        else
            echo "  ok  $name compiles"
        fi
    fi
}
probe imm_nonconstant '#include <immintrin.h>
unsigned short f(float x, int i) { return _cvtss_sh(x, i); }' reject
probe imm_256 '#include <immintrin.h>
unsigned short f(float x) { return _cvtss_sh(x, 256); }' reject
probe imm_255 '#include <immintrin.h>
unsigned short f(float x) { return _cvtss_sh(x, 255); }' accept

# 3. The scalar forms need the extension.
rc=0
printf '%s\n' '#include <immintrin.h>
float g(unsigned short h) { return _cvtsh_ss(h); }' > "$WORK/noext.c"
"$CC" -c -I"$INC" "$WORK/noext.c" -o "$WORK/noext.o" 2>"$WORK/noext.log" || rc=$?
if [ "$rc" -eq 0 ]; then
    echo "FAIL: _cvtsh_ss compiled without -mf16c" >&2
    fail=1
else
    echo "  ok  _cvtsh_ss without -mf16c is rejected"
fi

# 4. Information only: the reference compilers on the same program.
if [ -n "$REFERENCE" ]; then
    if ! command -v "$REFERENCE" >/dev/null 2>&1; then
        echo "  note reference '$REFERENCE' not found: not compared"
    else
        for O in -O0 -O2; do
            # The reference is built WITHOUT lccc's include directory.
            if "$REFERENCE" -mavx -mf16c "$O" -w "$SRC" -o "$WORK/ref$O" 2>/dev/null; then
                rc=0
                "$WORK/ref$O" > "$WORK/ref$O.txt" 2>/dev/null || rc=$?
                echo "  info $REFERENCE $O (not gated): rc=$rc $(tail -1 "$WORK/ref$O.txt")"
            else
                echo "  info $REFERENCE $O (not gated): cannot build the fixture"
            fi
        done
    fi
fi

# 5. A literal _cvtsh_ss is folded: no vcvtph2ps in the literal functions, at
#    -O1 and -O2, while the runtime control keeps its single conversion. The
#    fixture also checks every value against hand-written bit patterns.
FOLD_SRC="$ROOT/tests/regression/f16c_literal_widen_fold.c"
for O in -O1 -O2; do
    asm="$WORK/fold$O.s"
    if ! "$CC" "$O" -mf16c -S -o "$asm" "$FOLD_SRC" 2>"$WORK/fold$O.log"; then
        echo "  FAIL $O: the fold fixture does not compile" >&2
        fail=1
        continue
    fi
    for fn in lit_one lit_min_denormal lit_neg_zero lit_quiet_nan lit_snan_quieted; do
        if ! grep -q "^$fn:" "$asm"; then
            echo "  FAIL $O: $fn is not emitted, so its fold cannot be checked" >&2
            fail=1
            continue
        fi
        n=$(awk "/^$fn:/,/\\.size $fn,/" "$asm" | grep -c vcvtph2ps || true)
        if [ "$n" -ne 0 ]; then
            echo "  FAIL $O: $fn still converts at runtime ($n vcvtph2ps)" >&2
            fail=1
        fi
    done
    if ! grep -q "^runtime_widen:" "$asm"; then
        echo "  FAIL $O: runtime_widen is not emitted" >&2
        fail=1
        continue
    fi
    n=$(awk "/^runtime_widen:/,/\\.size runtime_widen,/" "$asm" | grep -c vcvtph2ps || true)
    if [ "$n" -ne 1 ]; then
        echo "  FAIL $O: runtime_widen has $n vcvtph2ps, expected 1" >&2
        fail=1
    else
        echo "  ok  $O: literal widens fold to constants, runtime widen keeps vcvtph2ps"
    fi
done
fold_bin="$WORK/fold_bin"
if "$CC" -O2 -mf16c -o "$fold_bin" "$FOLD_SRC" && "$fold_bin" > "$WORK/fold_bin.txt"; then
    echo "  ok  literal fold fixture: $(tail -1 "$WORK/fold_bin.txt")"
else
    echo "  FAIL literal fold fixture: $(cat "$WORK/fold_bin.txt" 2>/dev/null)" >&2
    fail=1
fi

# 6. The fold is target-independent. The AArch64 and RISC-V sibling binaries,
#    built with the same fastbuild, fold a literal half widen to the exact
#    constant 0x3f800000. AArch64 keeps one fcvt for the runtime widen.
TGT_SRC="$ROOT/tests/regression/f16_literal_widen_targets.c"
SIB="$(dirname "$CC")"
for tgt in arm riscv; do
    bin="$SIB/lccc-$tgt"
    if [ ! -x "$bin" ]; then
        echo "  FAIL $tgt: sibling binary '$bin' is missing" >&2
        fail=1
        continue
    fi
    asm="$WORK/tgt-$tgt.s"
    if ! "$bin" -O2 -S -o "$asm" "$TGT_SRC" 2>"$WORK/tgt-$tgt.log"; then
        echo "  FAIL $tgt: the target fixture does not compile" >&2
        fail=1
        continue
    fi
    if ! grep -q "^lit_one:" "$asm" || ! grep -q "^rt_widen:" "$asm"; then
        echo "  FAIL $tgt: lit_one or rt_widen is not emitted" >&2
        fail=1
        continue
    fi
    lit=$(awk '/^lit_one:/,/\.size lit_one,/' "$asm")
    if echo "$lit" | grep -q "fcvt"; then
        echo "  FAIL $tgt: literal widen still converts at runtime" >&2
        fail=1
    fi
    case "$tgt" in
        arm)
            if ! echo "$lit" | grep -q "movz x0, #16256, lsl #16"; then
                echo "  FAIL arm: literal widen does not fold to 0x3f800000" >&2
                fail=1
            fi
            n=$(awk '/^rt_widen:/,/\.size rt_widen,/' "$asm" | grep -c "fcvt s0, h0" || true)
            if [ "$n" -ne 1 ]; then
                echo "  FAIL arm: runtime widen has $n fcvt, expected 1" >&2
                fail=1
            fi
            ;;
        riscv)
            if ! echo "$lit" | grep -q "li t0, 1065353216"; then
                echo "  FAIL riscv: literal widen does not fold to 0x3f800000" >&2
                fail=1
            fi
            ;;
    esac
    echo "  ok  $tgt: literal half widen folds to 0x3f800000"
done

if [ "$fail" -ne 0 ]; then
    echo "check_f16c_mxcsr_rounding: FAIL" >&2
    exit 1
fi
echo "check_f16c_mxcsr_rounding: PASS"
