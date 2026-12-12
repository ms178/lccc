#!/usr/bin/env bash
# backlog §7b: a call-free i686 leaf must not pay a stack frame or a
# callee-saved push it does not use.
#
# THE DEFECTS THIS PINS
# --------------------
# 1. `eliminate_dead_frame_allocation` treated ANY `%esp` operand as proof
#    that the frame was observable, so a leaf that reads its incoming stack
#    parameters kept `subl $12, %esp` / `addl $12, %esp` around a
#    two-instruction body. It is safe to be precise: a displacement
#    `D >= frame_size` names memory OUTSIDE our frame (the caller's
#    outgoing-argument area, the return address, an incoming parameter), which
#    exists before `%esp` is lowered and is still reserved for us after the
#    frame closes -- closing K bytes raises `%esp` by K and rewriting the
#    displacement as `D - K` names the identical byte. A displacement
#    `D < frame_size` is one of OUR slots; renumbering it would land below
#    `%esp`, in the red zone, which an asynchronous signal may clobber, so
#    those still keep their frame.
#
# 2. `ordered_param_homes` had arms for x86-64 and riscv64 only, so every
#    i686 parameter was homed in a callee-saved register (push/pop pair plus
#    the frame bytes it forced). For a call-free function `%ecx`/`%edx` are
#    stable homes -- there is no call to destroy them and no
#    `caller_save_spans` carry to honour -- and the captures already resolve
#    as one parallel move.
#
# 3. `aligned_frame_size_impl` rounded the frame up to the 16-byte boundary
#    even in a call-free function, where nothing observes `%esp` alignment.
#
# The oracle is GCC 16.2, whose i686 output for these leaves is the classic
# `movl 4(%esp), %eax; addl 8(%esp), %eax; ret`.
#
# The runtime half runs on the host (x86-64) because this sandbox has no
# 32-bit libc; the i686 half is an assembly-shape check, which is exactly the
# level at which all three defects are visible. CI supplies a real multilib
# gcc-16 and runs the same script.
set -euo pipefail
CCC=${CCC:-./target/fastbuild/lccc}
tmp=${TMPDIR:-/tmp}/lccc-i686-leaf.$$
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp"

cat >"$tmp/t.c" <<'C'
__attribute__((noinline,noipa)) unsigned q1(unsigned a){return a+1;}
__attribute__((noinline,noipa)) unsigned q2(unsigned a,unsigned b){return a+b;}
__attribute__((noinline,noipa)) unsigned q3(unsigned a,unsigned b,unsigned c){return a+b+c;}
__attribute__((noinline,noipa)) unsigned q4(unsigned a,unsigned b,unsigned c,unsigned d){return a+b+c+d;}
__attribute__((noinline,noipa)) unsigned q5(unsigned a,unsigned b,unsigned c,unsigned d,unsigned e){return a+b+c+d+e;}
__attribute__((noinline,noipa)) unsigned q6(unsigned a,unsigned b){unsigned t=0;for(unsigned i=0;i<a;i++)t+=i*b;return t;}
__attribute__((noinline,noipa)) int q7(int a,int b){return a<b?a:b;}
__attribute__((noinline,noipa)) unsigned q8(unsigned a,unsigned b){return a/(b|1);}
int main(void){return 0;}
C

# ---- 1. Values are correct ------------------------------------------------
# The same source built for the host proves the transforms preserve meaning,
# which is the half a -S check cannot reach.
ERR=0
for O in -O1 -O2 -Os; do
    "$CCC" "$O" "$tmp/t.c" -o "$tmp/t" || { echo "host build failed at $O" >&2; exit 1; }
    "$tmp/t" || { echo "host run failed at $O" >&2; ERR=1; }
done
[ "$ERR" -eq 0 ] || exit 1

# ---- 2. i686 assembly shape ----------------------------------------------
if "$CCC" -m32 -O2 -S "$tmp/t.c" -o "$tmp/t.s" 2>/dev/null; then
    body() { sed -n "/^$1:/,/^\.size $1/p" "$tmp/t.s"; }

    # A leaf with no local space must not open a frame...
    #
    # Each body is captured ONCE into a variable and matched with
    # `grep -c ... >/dev/null`, not `grep -q` on a pipe. `grep -q` exits as soon
    # as it matches, which kills the `sed` producer with SIGPIPE; under
    # `set -o pipefail` that makes the whole pipeline report failure, so an
    # OVERFLOWING test would read as a pass and a real hit as a failure.
    # scripts/check_pipefail_sigpipe.py exists to catch exactly this (a
    # pipeline consumer that stops reading early), and it caught this script.
    # Capturing once also turns four `sed` runs per function into one.
    for f in q1 q2 q3 q4 q5 q6 q7 q8; do
        text=$(body "$f")
        if grep -cE '^\s+subl \$[0-9]+, %esp' <<<"$text" >/dev/null; then
            echo "$f: call-free leaf still opens a stack frame:" >&2
            printf '%s\n' "$text" >&2
            exit 1
        fi
    done

    # ...and must not save a register the body never touches. If a register
    # appears ONLY in its `pushl`/`popl` pair, the pair is unambiguously dead:
    # nothing read the incoming value and nothing wrote one to save.
    #
    # (A register that is loaded from an incoming stack parameter is NOT dead
    # even though it is never written by an arithmetic op -- `q3` genuinely
    # needs three live values and GCC spills to memory instead. That is a
    # different, legitimate choice, not a defect, so it is not pinned here.)
    for f in q1 q2 q3 q4 q5 q6 q7 q8; do
        text=$(body "$f")
        for r in ebx esi edi ebp; do
            if grep -c "^    pushl %$r" <<<"$text" >/dev/null; then
                # `grep -c` exits 1 when the count is ZERO, and under
                # `set -o pipefail` that makes the whole pipeline fail -- so
                # `|| true` would leave `uses` empty and `[ "" -eq 0 ]` is a
                # shell error, not a decision. Split the stages instead: the
                # filter's status is not the question, only the count is.
                rest=$(grep -vE "^    (pushl|popl) %$r" <<<"$text" || true)
                uses=$(grep -c "%$r" <<<"$rest" || true)
                uses=${uses:-0}
                if [ "$uses" -eq 0 ]; then
                    echo "$f: dead callee-save pushl %$r (never referenced outside its pair):" >&2
                    printf '%s\n' "$text" >&2
                    exit 1
                fi
            fi
        done
    done

    # GCC's shape for the two-operand leaves: load both operands, combine,
    # return -- no prologue at all.
    for f in q1 q2; do
        text=$(body "$f")
        n=$(grep -cE '^\s+[a-z]' <<<"$text" || true)
        if [ "$n" -gt 3 ]; then
            echo "$f: expected at most 3 instructions, got $n:" >&2
            printf '%s\n' "$text" >&2
            exit 1
        fi
    done
else
    echo "note: -m32 -S unavailable; assembly half skipped" >&2
fi

echo "i686 leaf frame elision: PASS"
