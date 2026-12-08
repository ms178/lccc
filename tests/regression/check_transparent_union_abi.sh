#!/usr/bin/env bash
# Cross-compiler ABI for GCC `transparent_union` parameters. Two fixtures:
#
# * transparent_union_abi_cases.c: shapes GCC keeps transparent. A transparent
#   union is passed exactly as its first member, so its eightbyte classes come
#   from that member alone: `union { struct { float a, b; } s; void *p; }` is one
#   SSE eightbyte, not the INTEGER a merge of all members gives.
# * transparent_union_rejected_abi_cases.c: shapes GCC REJECTS (it warns and
#   passes an ordinary union). lccc must drop the attribute there too, or its
#   double-first union is passed in SSE where GCC passes INTEGER.
#
# Each fixture is built once as the caller and once as the callee; the gate links
# each caller against each callee across the four compiler pairs (gcc:gcc is the
# oracle that proves the fixture itself is valid).
#
# Host capability is decided the same way as check_aggregate_call_abi.sh: -m32
# runs only where the host can execute i386 binaries, and an unmeasured leg is
# counted and reported as unmeasured, never as a pass.
set -euo pipefail
ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
CCC=${CCC:-$ROOT/target/fastbuild/lccc}
GCC=${GCC:-gcc}
TIMEOUT=${TIMEOUT:-30}
[[ $TIMEOUT =~ ^[1-9][0-9]*$ ]] || { echo 'invalid TIMEOUT' >&2; exit 2; }
[[ -x $CCC ]] || { echo "missing compiler: $CCC" >&2; exit 2; }
command -v "$GCC" >/dev/null
command -v timeout >/dev/null
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
# name and extra flags. "-" means none. The rejected fixture compiles with -w:
# GCC's "cannot be made transparent" warning is the outcome it tests.
FIXTURES=(
    "transparent_union_abi_cases.c -"
    "transparent_union_rejected_abi_cases.c -w"
)
printf 'int main(void) { return 0; }\n' >"$WORK/preflight.c"

source "$ROOT/tests/regression/i386_exec.sh"
_i386_ensure_memo "$GCC"   # populate the PARENT-side memo before any $( ) read
i386_cap=$(i386_capability "$GCC")

OPTS=(-O0 -O1 -O2 -O3 -Os)
PAIRS=(gcc:gcc lccc:lccc lccc:gcc gcc:lccc)
PER_MODE=$(( ${#OPTS[@]} * ${#PAIRS[@]} * ${#FIXTURES[@]} ))
count=0
unmeasured=0
for bits in -m64 -m32; do
    case $bits in
    -m32) mode_cap=$i386_cap ;;
    -m64) mode_cap=run
          # The 64-bit leg is the oracle, so an inability to build and run a
          # trivial hosted program is a broken harness, and says so.
          if ! timeout "$TIMEOUT" "$GCC" $bits "$WORK/preflight.c" -o "$WORK/preflight" 2>"$WORK/preflight.err"; then
              echo "FAIL: $GCC cannot build a hosted -m64 program; this gate has no oracle to compare against" >&2
              sed -n '1,3p' "$WORK/preflight.err" >&2
              exit 1
          fi
          if ! timeout "$TIMEOUT" "$WORK/preflight"; then
              echo "FAIL: a -m64 program built by $GCC did not execute; the host cannot run what this gate measures" >&2
              exit 1
          fi ;;
    esac
    if [[ $mode_cap == none ]]; then
        echo "SKIP $bits: $GCC cannot link a 32-bit executable on this host -- $PER_MODE configurations unmeasured, not passed"
        unmeasured=$((unmeasured + PER_MODE))
        continue
    fi
    run_legs=0
    [[ $mode_cap == run ]] && run_legs=1
    for entry in "${FIXTURES[@]}"; do
        name=${entry%% *}
        flags=${entry#* }
        SRC=$ROOT/tests/regression/$name
        extra=()
        [[ $flags == - ]] || extra=("$flags")
        for opt in "${OPTS[@]}"; do
            for key in gcc lccc; do
                cc=$GCC; [[ $key != lccc ]] || cc=$CCC
                timeout "$TIMEOUT" "$cc" "$bits" "$opt" ${extra[@]+"${extra[@]}"} -std=gnu17 -DCALLER_ONLY -c "$SRC" -o "$WORK/$key-caller.o"
                timeout "$TIMEOUT" "$cc" "$bits" "$opt" ${extra[@]+"${extra[@]}"} -std=gnu17 -DCALLEE_ONLY -c "$SRC" -o "$WORK/$key-callee.o"
            done
            for pair in "${PAIRS[@]}"; do
                caller=${pair%:*}; callee=${pair#*:}
                timeout "$TIMEOUT" "$GCC" "$bits" "$WORK/$caller-caller.o" "$WORK/$callee-callee.o" -o "$WORK/mixed"
                if [[ $run_legs == 0 ]]; then
                    # The mixed link is still an assertion; the value is what this
                    # host cannot judge.
                    unmeasured=$((unmeasured + 1))
                    continue
                fi
                if ! timeout "$TIMEOUT" "$WORK/mixed"; then
                    echo "FAIL $bits $name $opt caller=$caller callee=$callee" >&2
                    exit 1
                fi
                count=$((count + 1))
            done
            [[ $run_legs == 1 ]] && printf 'PASS %s %s %s (gcc:gcc oracle, lccc:lccc, lccc:gcc, gcc:lccc)\n' "$bits" "$name" "$opt"
        done
    done
    if [[ $run_legs == 0 ]]; then
        printf '%s %s: mixed pairs linked, %d executions unmeasurable (host cannot run 32-bit binaries)\n' \
            SKIP-RUN "$bits" $PER_MODE
    fi
done
printf 'transparent-union ABI: %d mixed-pair execution(s) passed, %d unmeasured (host i386 capability: %s)\n' \
    "$count" "$unmeasured" "$i386_cap"
if [[ $count -eq 0 ]]; then
    # The vacuity latch: with nothing executed, "0 failures" is a statement
    # about the host, not about lccc.
    echo "FAIL: no configuration was executable -- the harness or the host is broken" >&2
    exit 1
fi
if [[ $unmeasured -gt 0 && ${LCCC_REQUIRE_I686:-0} == 1 ]]; then
    echo "FAIL: LCCC_REQUIRE_I686=1 but $unmeasured i386 configuration(s) were unmeasurable" >&2
    exit 1
fi
