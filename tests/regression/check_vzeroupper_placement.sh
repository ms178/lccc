#!/usr/bin/env bash
# Where `vzeroupper` stands (src/backend/x86_vzeroupper.rs).
#
# Three readings of the assembly lccc writes:
#
# 1. scripts/check_vzeroupper_placement.py, a second dataflow over the text
#    that tracks each of %ymm0..15 by itself: no upper half is read after a
#    `vzeroupper` zeroed it, and no call, sibling call or return that owes a
#    clean state is reached with one in use.  Over the fixture at six option
#    sets and over the benchmark kernels at two, each time with its controls
#    (every `vzeroupper` taken out: sites must be found dirty; one planted in
#    front of a wide store: the read must be found).
# 2. The places themselves, for the shapes the placement exists for: the
#    call inside a loop, the arm that dirties, the call few rounds make, the
#    conditional sibling call whose other way keeps a wide value, the zero
#    fill, and what a program wrote itself.
# 3. `-mno-vzeroupper`, a build without AVX and IA-32, where the same text is
#    read for what must NOT be there.
#
# The values are tests/regression/vzeroupper_placement*.c in the corpus.
set -euo pipefail
CCC=${CCC:-./target/fastbuild/lccc}
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/lccc-vzeroupper.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
src=$root/tests/regression/vzeroupper_placement.c
reader=$root/scripts/check_vzeroupper_placement.py

fail() {
    echo "FAIL: $*" >&2
    exit 1
}

# ---- 1. the second reader ----
for flags in "-O2 -mavx2" "-O1 -mavx2" "-O3 -march=x86-64-v3" "-Os -mavx2" "-O0 -mavx2" \
    "-O2 -mavx512f -mavx512vl"; do
    # shellcheck disable=SC2086
    python3 "$reader" --quiet --lccc "$CCC" --min-sites 80 --min-vzeroupper 30 "$src" -- $flags
    # shellcheck disable=SC2086
    python3 "$reader" --quiet --lccc "$CCC" --control missing "$src" -- $flags
    # shellcheck disable=SC2086
    python3 "$reader" --quiet --lccc "$CCC" --control planted "$src" -- $flags
done
kernels=("$root"/tests/benchmark/programs/*.c "$root"/tests/bench/k_*.c)
python3 "$reader" --lccc "$CCC" --min-sites 400 "${kernels[@]}" -- -O2 -march=x86-64-v3
python3 "$reader" --lccc "$CCC" --min-sites 400 "${kernels[@]}" -- -O3 -march=icelake-server

# ---- 2. the places ----
"$CCC" -O2 -mavx2 -S "$src" -o "$tmp/v.s"
# The instructions and labels of a function, one a line.  (No consumer in
# this file stops reading early: under `pipefail` that is a failure of the
# producer, scripts/check_pipefail_sigpipe.py.)
body() {
    awk -v name="$1" '
        $0 == name ":" { on = 1; next }
        on && $1 == ".size" { on = 0 }
        on && $0 !~ /^[[:space:]]*(#|\.[a-z])/ { sub(/^[[:space:]]+/, ""); print }
    ' "$2"
}
placed() {
    grep -c '^vzeroupper$' <<<"$1" || true
}
# expect FUNCTION COUNT [FILE]: that many `vzeroupper` in it.
expect() {
    local b
    b=$(body "$1" "${3:-$tmp/v.s}")
    [[ -n $b ]] || fail "$1: no such function"
    [[ $(placed "$b") -eq $2 ]] || {
        echo "$b" >&2
        fail "$1: $(placed "$b") vzeroupper, $2 expected"
    }
}
# The instruction behind, and the line in front of, the first `vzeroupper`
# of a function; and whether a label stands right behind it.
behind() {
    awk '$0 == "vzeroupper" && !seen { seen = 1; next } seen == 1 && $0 !~ /:$/ { print; seen = 2 }' \
        <<<"$(body "$1" "${2:-$tmp/v.s}")"
}
at_join() {
    [[ $(awk '$0 == "vzeroupper" && !seen { seen = 1; want = NR + 1 } NR == want { print }' \
        <<<"$(body "$1" "${2:-$tmp/v.s}")") == .L*: ]]
}
before() {
    awk '$0 == "vzeroupper" && !seen { seen = 1; print last } { last = $0 }' \
        <<<"$(body "$1" "${2:-$tmp/v.s}")"
}
has() {
    grep -Eq "$2" <<<"$(body "$1" "${3:-$tmp/v.s}")"
}
# in_order FUNCTION PATTERN...: each pattern has a line, and the first lines
# of the patterns stand in that order.
in_order() {
    local name=$1 b last=0 at pattern
    shift
    b=$(body "$name" "$tmp/v.s")
    for pattern in "$@"; do
        at=$(awk -v pattern="$pattern" -v after="$last" 'NR > after && $0 ~ pattern && !at { at = NR } END { print at + 0 }' <<<"$b")
        [[ $at -gt 0 ]] || {
            echo "$b" >&2
            fail "$name: no '$pattern' behind line $last"
        }
        last=$at
    done
}

# The state a caller made goes back to it, and to nobody else.
expect st 0
expect st_call 1
[[ $(behind st_call) == "jmp sink"* ]] || fail "st_call: $(behind st_call)"
expect st_tail 1
expect dead_call 1
[[ $(behind dead_call) == "call sink"* ]] || fail "dead_call: $(behind dead_call)"
# A wide value on its way out is never cleaned.
expect pass_ret 0
expect fwd 0
expect ret8 0
expect pass8_tail 0
expect pass_then 1
[[ $(before pass_then) == "call take"* ]] ||
    fail "pass_then: '$(before pass_then)' in front of the vzeroupper, not the call that took the vector"
# A wide value on its way back leaves the state in use.
expect recv 1
expect recv_call 1
expect recv_scalar 1
# Once is enough: the second call is entered clean.
expect own2 1
expect mixed 1
expect copy_then 1
# The call stands above the write of the same round: cleaned behind the
# write, inside the loop, and nowhere else.
expect loopy 1
in_order loopy '^call sink' '%ymm' '^vzeroupper$' '^j[a-z]+ \.L'
# Only the rounds that call pay; the exit pays once.
expect rare 2
in_order rare '%ymm' '^j[a-z]+ \.L' '^vzeroupper$' '^call sink' '^j[a-z]+ \.L' '^vzeroupper$' '^ret'
# The arm that dirties cleans, in front of the join.
expect arm 1
[[ $(before arm) == *%ymm* ]] && at_join arm ||
    fail "arm: '$(before arm)' / '$(behind arm)' round the vzeroupper"
# One way keeps a wide value, the other leaves for a callee: the jump over
# the sibling call is put back, and only that side is cleaned.
expect across 2
has across '^\.Lvzu_[0-9]+:$' || fail "across: the conditional sibling call is not taken apart"
[[ $(behind across) == "jmp sink"* ]] || fail "across: $(behind across)"
# A zero fill writes no upper half: the register is cleared at 128 bits.
expect clear_then 0
has clear_then '^vpxor %xmm[0-9]+, %xmm[0-9]+, %xmm[0-9]+$' || fail "clear_then: no 128-bit clear"
! has clear_then '^v[a-z]*xor[a-z]* %ymm' || fail "clear_then: a register is cleared at 256 bits"
# What the program wrote stays.
expect clean 1
expect clean_then 1
expect store_then_clean 1
# No marker block is torn: the line behind a call is never a `vzeroupper`
# with the block behind that.
torn=$(awk '/^[[:space:]]+call / { call = NR } /^[[:space:]]*vzeroupper$/ && NR == call + 1 { v = NR }
            /^[[:space:]]*# LCCC_CALL_/ && NR == v + 1 { n++ } END { print n + 0 }' "$tmp/v.s")
[[ $torn -eq 0 ]] || fail "$torn vzeroupper stand between a call and its marker block"

# ---- 3. what must not be there ----
count() {
    grep -c "$1" "$2" || true
}
"$CCC" -O2 -mavx2 -mno-vzeroupper -S "$src" -o "$tmp/off.s"
[[ $(count '^[[:space:]]*vzeroupper$' "$tmp/off.s") -eq 3 ]] ||
    fail "-mno-vzeroupper: $(count '^[[:space:]]*vzeroupper$' "$tmp/off.s") vzeroupper, the program wrote 3"
for f in clean clean_then store_then_clean; do expect "$f" 1 "$tmp/off.s"; done
[[ $(count 'LCCC_UPPER\|LCCC_CALL_UPPER\|LCCC_TAIL_UPPER' "$tmp/off.s") -eq 0 ]] ||
    fail "-mno-vzeroupper: a marker is written"
"$CCC" -O2 -mavx2 -mno-vzeroupper -mvzeroupper -S "$src" -o "$tmp/on.s"
cmp -s "$tmp/on.s" "$tmp/v.s" || fail "-mvzeroupper does not undo -mno-vzeroupper"

"$CCC" -O2 -march=x86-64 -S "$src" -o "$tmp/sse.s"
[[ $(count 'vzeroupper\|LCCC_UPPER\|LCCC_CALL_UPPER' "$tmp/sse.s") -eq 0 ]] ||
    fail "a build without AVX has a vzeroupper or a marker"

# IA-32: the same pass in front of a peephole that does not know the markers.
"$CCC" -m32 -O2 -mavx2 -S "$src" -o "$tmp/ia32.s"
[[ $(count 'LCCC_UPPER\|LCCC_CALL_UPPER' "$tmp/ia32.s") -eq 0 ]] || fail "IA-32: a marker is left in the text"
expect st 0 "$tmp/ia32.s"
expect st_call 1 "$tmp/ia32.s"
[[ $(behind st_call "$tmp/ia32.s") == "call sink"* ]] || fail "IA-32 st_call: $(behind st_call "$tmp/ia32.s")"
expect dead_call 1 "$tmp/ia32.s"
expect take 1 "$tmp/ia32.s"
expect fwd 1 "$tmp/ia32.s"
expect ret8 0 "$tmp/ia32.s"
expect clean 1 "$tmp/ia32.s"
# The PC thunk keeps the wide parameter: nothing in front of it.
"$CCC" -m32 -O2 -mavx2 -fPIC -S "$src" -o "$tmp/pic.s"
thunk=$(awk '/^[[:space:]]*vzeroupper$/ { v = NR } /call __x86.get_pc_thunk/ && NR == v + 1 { n++ } END { print n + 0 }' "$tmp/pic.s")
[[ $thunk -eq 0 ]] || fail "IA-32: a vzeroupper stands in front of the PC thunk"
[[ $(count 'call __x86.get_pc_thunk' "$tmp/pic.s") -gt 0 ]] || fail "IA-32 -fPIC: no PC thunk to look at"
"$CCC" -m32 -O2 -mavx2 -mno-vzeroupper -S "$src" -o "$tmp/ia32off.s"
[[ $(count '^[[:space:]]*vzeroupper$' "$tmp/ia32off.s") -eq 3 ]] ||
    fail "IA-32 -mno-vzeroupper: $(count '^[[:space:]]*vzeroupper$' "$tmp/ia32off.s") vzeroupper, the program wrote 3"

echo "vzeroupper-placement gate OK"
