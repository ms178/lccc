#!/usr/bin/env bash
# AB-09: call-free leaves with only callee-save pushes need no duplicate local frame.
set -euo pipefail
CCC=${CCC:-./target/release/lccc}; t=$(mktemp -d); trap 'rm -rf "$t"' EXIT
cat >"$t/t.c" <<'C'
__attribute__((noinline)) int leaf(const int *p,int n){if(n>0)return p[0]+n;return p[1]-n;}
int main(void){int x[2]={3,4};if(leaf(x,1)!=4)return 1;if(leaf(x,0)!=4)return 2;return 0;}
C
"$CCC" -O2 "$t/t.c" -o "$t/t"; "$t/t"
CCC_NO_LEAF_PARAM_GPR=1 "$CCC" -O2 -S "$t/t.c" -o "$t/on.s"
CCC_NO_LEAF_PARAM_GPR=1 CCC_NO_EMPTY_LOCAL_FRAME_ELISION=1 "$CCC" -O2 -S "$t/t.c" -o "$t/off.s"
on=$(sed -n '/^leaf:/,/^\.size leaf/p' "$t/on.s")
off=$(sed -n '/^leaf:/,/^\.size leaf/p' "$t/off.s")
# The invariant is "a call-free leaf with only callee-saved pushes needs no
# DUPLICATE local frame": whatever the prologue spends on pushes, it must not
# also open an rsp frame on top of it.
#
# It used to be written as "grep pushq", because the leaf ABI params were then
# homed to callee-saved registers unconditionally.  The register allocator now
# keeps them in the incoming argument registers when they survive, so the
# honest push count is whatever the prologue actually emitted -- zero is a
# perfectly good answer and a BETTER one.  Pin the real property instead of
# the spelling that used to produce it:
#
#   1. the default build opens no `%rsp` frame when nothing forces one,
#   2. the no-elision build DOES open one (so the check cannot pass by the
#      knob being ignored),
#   3. the CFI offset the default build declares matches the pushes it has,
#      i.e. `%rsp` is where the prologue left it.
pushes=$(grep -c 'pushq' <<<"$on" || true)
! grep -Eq '(subq|addq).*%rsp' <<<"$on" \
  || { echo "FAIL: default leaf opens an %rsp frame:\n$on" >&2; exit 1; }
grep -Eq 'subq.*%rsp' <<<"$off" \
  || { echo "FAIL: CCC_NO_EMPTY_LOCAL_FRAME_ELISION did not open the frame:\n$off" >&2; exit 1; }
# With no pushes %rsp never moves, so the prologue declares NO new CFA offset
# -- the caller's `.cfi_def_cfa_offset 8` is still correct at the `ret`. With
# pushes, every one of them must be accounted for.
if [ "$pushes" -eq 0 ]; then
  ! grep -q '\.cfi_def_cfa_offset' <<<"$on" \
    || { echo "FAIL: frameless leaf still declares a CFA offset:\n$on" >&2; exit 1; }
else
  want=$((8 + 8 * pushes))
  grep -q ".cfi_def_cfa_offset $want" <<<"$on" \
    || { echo "FAIL: expected .cfi_def_cfa_offset $want for $pushes push(es):\n$on" >&2; exit 1; }
fi
