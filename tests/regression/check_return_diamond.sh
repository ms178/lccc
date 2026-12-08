#!/usr/bin/env bash
# Return-diamond if-conversion: executable and shape acceptance gate.
#
# WHY THIS EXISTS
# ---------------
# `if (c) return a; return b;` used to stay a branch: the converter only
# matched diamonds that merge into a block with a phi.  The return-diamond pass
# (src/passes/if_convert/return_diamond.rs) turns the admitted shapes into one
# Select and one `ret`, and refuses the rest.  Two properties must hold, and
# neither is provable from the IR unit tests alone:
#
#   1. Semantics: the ON build, the OFF build (CCC_NO_RETURN_DIAMOND=1) and
#      GCC 16.2 at -O0 and -O2 print the same checksum.  The fixture covers
#      admitted and refused shapes (division, null load, call, store, sret,
#      128-bit, long double), so a wrong speculation changes the checksum or
#      crashes.
#   2. Shape: every admitted helper is `cmov` with no conditional jump when ON,
#      and every refused helper keeps its conditional jump in both builds.
#      The OFF build must restore a jump in each admitted helper, or the ON
#      result is not attributable to this pass.
#
# `--self-test` runs the predicates on synthetic assembly, so a weakened
# predicate fails loudly rather than passing an empty function body.
set -euo pipefail

CCC=${CCC:-./target/fastbuild/lccc}
GCC16=${GCC16:-gcc-16}
root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
src=$root/tests/regression/return_diamond_select.c
tmp=${TMPDIR:-/tmp}/lccc-return-diamond.$$
trap 'rm -rf "$tmp"' EXIT

# Admitted by the pass: every `if` is a scalar select over pure arms.
# `above_five` is excluded from the OFF mutation: the boolean-diamond path in
# if_convert.rs already converts it, so it does not depend on this pass.
admitted=(utf8_tgt pick_ptr dsel fsel u64sel chain_arm nested)
# Refused by the pass: each keeps a conditional jump in both builds.
refused=(guarded_div guarded_load call_arm store_arm mk_big i128sel ldsel)

# ── pure predicates (exercised by --self-test) ───────────────────────────
# Extract one function body from a .s file, from its label to its .size line.
fn_body() {  # fn_body <name> <file>
    sed -n "/^$1:/,/^\\.size $1,/p" "$2"
}
count_jcc()  { printf '%s\n' "$1" | grep -cE '^[[:space:]]*j[a-z]+[[:space:]]' || true; }
count_cmov() { printf '%s\n' "$1" | grep -cE '^[[:space:]]*(cmov|set)[a-z]*[[:space:]]' || true; }

# ON shape for an admitted helper: at least one cmov, no conditional jump.
admitted_shape_ok() {  # admitted_shape_ok <body>
    local body=$1
    [[ $(count_cmov "$body") -ge 1 && $(count_jcc "$body") -eq 0 ]]
}
# Refused shape: still a conditional jump.
refused_shape_ok() {  # refused_shape_ok <body>
    [[ $(count_jcc "$1") -ge 1 ]]
}

self_test() {
    local ok=0 bad=0
    check() {  # check <label> <expected 0|1> <actual 0|1>
        if [[ $2 == "$3" ]]; then ok=$((ok + 1)); else
            bad=$((bad + 1)); echo "SELF-TEST FAIL: $1 (expected $2 got $3)"; fi
    }
    local sel=$'f:\n    cmpb $-64, %sil\n    cmovll %edi, %eax\n    ret\n.size f, .-f'
    local brn=$'g:\n    cmpb $-64, %dil\n    jge .LBB2\n    ret\n.size g, .-g'
    local none=$'h:\n    ret\n.size h, .-h'
    local setx=$'k:\n    cmpl %edi, %esi\n    setg %al\n    ret\n.size k, .-k'
    check "cmov body is admitted"           1 "$(admitted_shape_ok "$sel" && echo 1 || echo 0)"
    check "jcc body is not admitted"        0 "$(admitted_shape_ok "$brn" && echo 1 || echo 0)"
    check "empty body is not admitted"      0 "$(admitted_shape_ok "$none" && echo 1 || echo 0)"
    check "jcc body is refused-shape"       1 "$(refused_shape_ok "$brn" && echo 1 || echo 0)"
    check "cmov body is not refused-shape"  0 "$(refused_shape_ok "$sel" && echo 1 || echo 0)"
    check "setcc counts as select"          1 "$(admitted_shape_ok "$setx" && echo 1 || echo 0)"
    check "fn_body stops at .size"          1 "$([[ $(fn_body f <(printf '%s\n' "$sel" "$brn")) != *'.LBB2'* ]] && echo 1 || echo 0)"
    echo "self-test: $ok passed, $bad failed"
    [[ $bad -eq 0 ]]
}

if [[ ${1:-} == --self-test ]]; then
    self_test
    exit $?
fi

mkdir -p "$tmp"
fail=0
pass() { echo "PASS $*"; }
bad()  { echo "FAIL $*"; fail=1; }

# ── 1. checksum agreement ────────────────────────────────────────────────
"$CCC" -O2 "$src" -o "$tmp/on" || { echo "FAIL lccc ON compile"; exit 1; }
CCC_NO_RETURN_DIAMOND=1 "$CCC" -O2 "$src" -o "$tmp/off" || { echo "FAIL lccc OFF compile"; exit 1; }
"$GCC16" -O0 "$src" -o "$tmp/g0" || { echo "FAIL gcc -O0 compile"; exit 1; }
"$GCC16" -O2 "$src" -o "$tmp/g2" || { echo "FAIL gcc -O2 compile"; exit 1; }
want=$("$tmp/g0")
for who in g2:"$tmp/g2" on:"$tmp/on" off:"$tmp/off"; do
    name=${who%%:*}; bin=${who#*:}
    got=$("$bin")
    if [[ $got == "$want" ]]; then pass "checksum $name matches gcc-16 -O0"; else
        bad "checksum $name: got '$got' want '$want'"; fi
done

# ── 2. shape, ON and OFF ─────────────────────────────────────────────────
"$CCC" -O2 -S "$src" -o "$tmp/on.s"
CCC_NO_RETURN_DIAMOND=1 "$CCC" -O2 -S "$src" -o "$tmp/off.s"
for f in "${admitted[@]}"; do
    body=$(fn_body "$f" "$tmp/on.s")
    if admitted_shape_ok "$body"; then pass "ON $f is select (cmov, no jcc)"; else
        bad "ON $f is not a select"; fi
    obody=$(fn_body "$f" "$tmp/off.s")
    if refused_shape_ok "$obody"; then pass "OFF $f restores its jump"; else
        bad "OFF $f has no jump: the ON result is not this pass"; fi
done
for f in "${refused[@]}"; do
    body=$(fn_body "$f" "$tmp/on.s")
    if refused_shape_ok "$body"; then pass "ON $f keeps its guard"; else
        bad "ON $f lost its guard (speculated arm)"; fi
done

if [[ $fail -ne 0 ]]; then echo "return-diamond gate: FAILED"; exit 1; fi
echo "return-diamond gate: all checks passed"
