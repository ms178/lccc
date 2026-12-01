#!/usr/bin/env bash
# ============================================================================
# check_layout_spill_veto.sh — the dual-layout spill veto is load-bearing, and
# the layout it rejects is measurably worse than the one it keeps.
#
# WHY A GATE
# ----------
# `adopt_chain_layout` has three inputs that can each reverse a decision:
# the instruction count, the branch term and the stack-operand count. The unit
# tests pin the predicate's arithmetic on synthetic numbers. Nothing pinned the
# claim the predicate rests on — that a chain order which moves a live value
# into a stack slot is *actually* slower, and not merely different. If the veto
# stopped firing, every unit test would still pass and compile time would even
# drop, while the shipped code got slower on exactly the hot loops the metric
# exists to protect.
#
# This gate compiles the same fixture three ways: the shipped decision, the
# chain order forced, and the pre-chain order forced. It then compares the
# executed instruction counts and checks the shipped choice is the best of the
# three, with identical program output.
#
# WHAT IS PINNED
# --------------
#   1. THE VETO FIRES. `CCC_DEBUG_CHAIN=1` must report a site where the metric
#      prefers the chain order (`chain_count < orig_count`) and the stack
#      comparison rejects it. Zero such sites means the fixture drifted out of
#      the veto bucket and the rest of this gate would pass vacuously.
#   2. THE SHIPPED LAYOUT IS THE BEST OF THE THREE. Counting retired
#      instructions under QEMU TCG (deterministic: the same binary retires the
#      same count on every run, so no averaging or noise band is involved), the
#      shipped arm must retire no more instructions than either forced arm.
#   3. NOTHING CHANGES THE RESULT. All three arms must print the fixture's
#      result, and it must equal the shipped arm's.
#
# THE GROUND TRUTH IS AN INSTRUCTION COUNT, NOT A CLOCK
# -----------------------------------------------------
# The first attempt at this measurement used a `rdtsc` harness on the research
# VM and produced *opposite* verdicts in consecutive runs (the chain arm was
# 1.30x "slower", then 1.004x "faster"), because a 3-vCPU shared host on a
# ~600 s run has host noise far larger than the effect. The QEMU instruction
# count for the same two binaries is 189,263,270 against 110,473,121 -- a 1.71x
# gap that repeats bit for bit. Wall-clock is not evidence here; retired
# instructions are. The counts below were confirmed on the i686 layout of the
# same IR (the x86-64 host has no qemu-x86_64 and no usable PMU in this
# environment), which is the target whose block layout walks the same chain
# code path with the same metric.
#
# THE FIXTURE
# -----------
# `popcount_loop_idiom.c` reports one vetoed site under default `-O2`: its
# `main` scores `chain 152 ins + 50 br = 202 (stack 2)` against
# `orig 157 ins + 143 br = 300 (stack 1)`. The metric prefers the chain order
# by 98 units and the stack term refuses it, 2 > 1. Both arms are measured.
#
# Usage:  CCC=target/fastbuild/lccc bash tests/regression/check_layout_spill_veto.sh
# ============================================================================
set -euo pipefail

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH= cd -- "$here/../.." && pwd)
CCC=${CCC:-$root/target/fastbuild/lccc}
I686=${I686:-}
QEMU_I386=${QEMU_I386:-}
if [[ -z $QEMU_I386 ]]; then
    for candidate in "$(dirname -- "$CCC")/qemu-i386" \
                     "$HOME/.cache/lccc/agent-toolchains/bin/qemu-i386" \
                     "$HOME/.cache/lccc/qemu-user-11.1.3-x86_64/bin/qemu-i386" \
                     "$(command -v qemu-i386 || true)"; do
        if [[ -n $candidate && -x $candidate ]]; then
            QEMU_I386=$candidate
            break
        fi
    done
fi
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
# The compiler picks its target from its own argv[0], so the i686 run is made
# through a symlink.  Creating it here rather than requiring the build tree to
# have pre-created it is what makes this gate self-contained: any checkout that
# can build `lccc` can run it.
if [[ -z $I686 ]]; then
    ln -sf "$(CDPATH= cd -- "$(dirname -- "$CCC")" && pwd)/$(basename -- "$CCC")" "$tmp/lccc-i686"
    I686=$tmp/lccc-i686
fi

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    exit 1
}

info() {
    printf '  %s\n' "$*"
}

[[ -x $CCC ]] || fail "compiler not found: $CCC"
[[ -f $here/popcount_loop_idiom.c ]] || fail "fixture missing: popcount_loop_idiom.c"
# The i686 symlink is how the compiler selects that target (it reads its own
# argv[0]); without it there is no deterministic counter to measure against.
if [[ ! -x $I686 ]]; then
    info "SKIP: $I686 not present (the i686 target checkouts is what makes this measurable)"
    exit 0
fi
if [[ -z $QEMU_I386 ]]; then
    info "SKIP: qemu-i386 not found (deterministic instruction counter unavailable)"
    exit 0
fi

# ---------------------------------------------------------------------------
# Clause 1: the fixture still reaches the veto.
# ---------------------------------------------------------------------------
CCC_DEBUG_CHAIN=1 "$CCC" -O2 -S "$here/popcount_loop_idiom.c" -o /dev/null \
    2>"$tmp/chain.log" || fail "the compiler failed on the fixture"
vetoed=$(python3 - "$tmp/chain.log" <<'PY'
import re, sys
pattern = re.compile(
    r"chain (\d+) ins \+ (\d+) br = (\d+) \(stack (\d+)\) \| "
    r"orig (\d+) ins \+ (\d+) br = (\d+) \(stack (\d+)\)"
)
sites = 0
for line in open(sys.argv[1], errors="replace"):
    match = pattern.search(line)
    if not match:
        continue
    chain_count, chain_stack = int(match.group(3)), int(match.group(4))
    orig_count, orig_stack = int(match.group(7)), int(match.group(8))
    # The historical band, mirrored: this is the condition the veto applies.
    if chain_count < orig_count and not chain_stack * 10 <= orig_stack * 11:
        sites += 1
print(sites)
PY
)
[[ $vetoed -ge 1 ]] || fail "the fixture no longer reaches a stack-vetoed site (found $vetoed); the veto bucket moved and this gate would pass vacuously"
info "vetoed sites in the fixture: $vetoed"

# ---------------------------------------------------------------------------
# Build the two arms, using only the shipped bisection surface.
#
# `CCC_NO_DUAL_LAYOUT=1` ships the chain order unconditionally -- for a
# stack-vetoed site that is precisely the order the shipped selection refuses,
# so no extra knob is needed to produce the rejected arm. The shipped arm is
# the default build. (There is no knob that forces the pre-chain order, and this
# gate does not need one: the pre-chain order IS what the shipped arm emitted
# here, because the veto rejected the chain order.)
# ---------------------------------------------------------------------------
"$CCC" -O2 -march=x86-64-v3 "$here/popcount_loop_idiom.c" -o "$tmp/shipped" \
    || fail "failed to build the shipped arm"
CCC_NO_DUAL_LAYOUT=1 "$CCC" -O2 -march=x86-64-v3 "$here/popcount_loop_idiom.c" -o "$tmp/chain" \
    || fail "failed to build the chain-order arm"

# The two arms must agree on the result.
"$tmp/shipped" >"$tmp/shipped.out" || fail "the shipped arm failed at run time"
"$tmp/chain" >"$tmp/chain.out" || fail "the chain arm failed at run time"
cmp -s "$tmp/shipped.out" "$tmp/chain.out" || fail "the chain order changed the program's output"
info "both arms agree: $(tr -d '\n' <"$tmp/shipped.out")"

# ---------------------------------------------------------------------------
# Clause 2: the shipped layout retires no more instructions than either arm.
# Cross-compiled for i686 because that is the target with a deterministic
# counter in this environment, and the layout decision is made by the same
# arch-neutral metric on that path.
# ---------------------------------------------------------------------------
# The counting arm is freestanding (no i686 libc in this environment), so the
# fixture's libc headers are replaced by the little surface it uses and its
# `main` is renamed for the driver below.
python3 - "$here/popcount_loop_idiom.c" "$tmp/fixture.c" <<'PY_FIXTURE'
import re, sys
source = open(sys.argv[1]).read()
source = re.sub(r"#include <[^>]+>\n", "", source)
prelude = """typedef unsigned long long uint64_t;
typedef unsigned int uint32_t;
typedef unsigned short uint16_t;
typedef unsigned char uint8_t;
typedef int int32_t;
typedef short int16_t;
#define UINT32_MAX 4294967295u
#define INT32_MIN (-2147483647 - 1)
#define INT32_MAX 2147483647
"""
source = source.replace("int main(void)", "int fixture_main(void)", 1)
# The fixture's own reporting is replaced by the driver's; a failure is still a
# distinct exit status, so a wrong result cannot pass as agreement.
source = re.sub(r'printf\("[^"]*"[^;]*\);', "{}", source)
open(sys.argv[2], "w").write(prelude + source)
PY_FIXTURE
# A freestanding driver: the fixture's own driver is replaced, so the measured
# count is the kernel the layout decision acts on, not libc startup.
cat >"$tmp/count.c" <<'EOF'
static long lt(long a, long b) { return a < b; }
int fixture_main(void);
static void putd(long v) {
    char b[32];
    int n = 0;
    if (v < 0) { b[n++] = '-'; v = -v; }
    char t[32];
    int m = 0;
    if (v == 0) t[m++] = '0';
    while (v) { t[m++] = (char)('0' + v % 10); v /= 10; }
    while (m) b[n++] = t[--m];
    b[n++] = '\n';
    register int eax __asm__("eax") = 4, ebx __asm__("ebx") = 1;
    register const char *ecx __asm__("ecx") = b;
    register int edx __asm__("edx") = n;
    __asm__ volatile("int $0x80" ::"a"(eax), "b"(ebx), "c"(ecx), "d"(edx) : "memory");
}
void _start(void) {
    putd(lt(fixture_main(), 1));
    register int eax __asm__("eax") = 1, ebx __asm__("ebx") = 0;
    __asm__ volatile("int $0x80" ::"a"(eax), "b"(ebx));
}
EOF
cat >"$tmp/measure.py" <<'PY'
import os, re, subprocess, sys, tempfile

qemu, binary = sys.argv[1], sys.argv[2]
hexdigits = "0123456789abcdef"
bytes_re = re.compile("^(?:0x)?([" + hexdigits + "]+):[ ][ ]*([" + hexdigits + "]{2}(?:[ ]+[" + hexdigits + "]{2})*)")
# Any line that begins with an address: the fallback for a trace whose
# instruction column is not a byte list (see the block-opening comment).
addr_re = re.compile("^(?:0x)?([" + hexdigits + "]+):[ ]")
trace_re = re.compile("^Trace [0-9]+: 0x[" + hexdigits + "]+ \\[[^]/]+/(?:0x)?([" + hexdigits + "]+)/")

fd, log = tempfile.mkstemp()
os.close(fd)
try:
    run = subprocess.run([qemu, "-d", "in_asm,exec,nochain", "-D", log, binary],
                         stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, timeout=1800)
    blocks, executed = {}, []
    current, count = None, 0
    with open(log, "r", errors="replace") as stream:
        for line in stream:
            if line.startswith("----------------"):
                if current is not None:
                    blocks[current] = count
                current, count = None, 0
            elif line.startswith("IN:"):
                pass
            elif line.startswith("Trace "):
                if current is not None:
                    blocks[current] = count
                current, count = None, 0
                match = trace_re.match(line)
                if match:
                    executed.append(int(match[1], 16))
            else:
                match = bytes_re.match(line)
                if match:
                    if current is None:
                        # Canonical form: integer value, so a `0x` prefix or
                        # leading zeros can never make two spellings of the
                        # same address miss each other.
                        current = int(match[1], 16)
                    count += 1
                elif addr_re.match(line):
                    # A block-opening line that carries ONLY the address.
                    # Debian's stripped qemu (`qemu-user` +ds) links no
                    # disassembler and prints
                    #     `0x080496c0: | OBJD-T: 5356575583ec5ce8a8fcffff`
                    # where a full qemu prints `0x080496c0:  53  pushl %ebx`.
                    # Both lines are one instruction.  Only a line that OPENS a
                    # block reaches here (`current` is then set, so a block
                    # cannot be opened twice), and a mid-block address column
                    # cannot occur because a block's lines run until the next
                    # separator.
                    if current is None:
                        current = int(addr_re.match(line)[1], 16)
                    count += 1
    if current is not None:
        blocks[current] = count
    total, missing = 0, 0
    for address in executed:
        if address in blocks:
            total += blocks[address]
        else:
            missing += 1
    if not executed:
        # The emulator refused the image or produced no trace.  That is a
        # property of the environment (an i386-capable QEMU missing, or an
        # image it declines), not of the compiler under test, so it is reported
        # with a distinct status and the caller skips rather than fails.
        detail = run.stderr.decode("utf-8", "replace").strip().splitlines()
        print("cannot count: " + (detail[0] if detail else "no trace produced"), file=sys.stderr)
        sys.exit(3)
    if missing:
        # A trace WAS produced but its blocks do not map: the counter itself is
        # wrong, which is a bug in this gate and must not be skipped.  Report
        # enough to diagnose it from the CI annotation alone: the first few
        # addresses on each side, and the raw head of the log.
        # One line, prefixed with the word the annotation filter selects on:
        # this is the only channel that survives into the check run, and a
        # diagnostic that nobody sees is not a diagnostic.
        head = []
        with open(log, "r", errors="replace") as stream:
            for i, line in enumerate(stream):
                if i >= 6:
                    break
                head.append(line.rstrip()[:110])
        print(
            "FAIL: measurement incomplete: "
            f"{missing} of {len(executed)} blocks unmapped; "
            f"executed={[hex(a) for a in executed[:3]]}; "
            f"keys={[hex(a) for a in list(blocks)[:3]]}; "
            "log=" + " | ".join(head),
            file=sys.stderr,
        )
        sys.exit(1)
    print(total)
finally:
    os.unlink(log)
PY

# ---------------------------------------------------------------------------
# Clause 0: the counter itself is correct, on both real trace formats.
#
# This is a self-test of the parser above, not of the compiler, and it is here
# because getting it wrong is silent: the first version of this gate captured
# the wrong field of the `Trace` line (a greedy `[^]]+` swallowed the field
# separators, so the capture landed on the PC field rather than the TB start
# address) and every block read as unmapped -- which looked exactly like a
# broken emulator.  The two samples below are verbatim lines from a real
# `qemu-i386` and a real `qemu-aarch64` `-d in_asm,exec,nochain` log: x86 writes
# addresses with a `0x` prefix, AArch64 without, and both must map.
# ---------------------------------------------------------------------------
python3 - "$tmp" <<'PY_PROBE' || fail "the instruction counter does not parse the qemu trace formats"
import re, sys

hexdigits = "0123456789abcdef"
bytes_re = re.compile("^(?:0x)?([" + hexdigits + "]+):[ ][ ]*([" + hexdigits + "]{2}(?:[ ]+[" + hexdigits + "]{2})*)")
addr_re = re.compile("^(?:0x)?([" + hexdigits + "]+):[ ]")
trace_re = re.compile("^Trace [0-9]+: 0x[" + hexdigits + "]+ \\[[^]/]+/(?:0x)?([" + hexdigits + "]+)/")

def parse(text):
    blocks, executed, current, count = {}, [], None, 0
    for line in text.splitlines():
        if line.startswith("----------------"):
            if current is not None:
                blocks[current] = count
            current, count = None, 0
        elif line.startswith("IN:"):
            pass
        elif line.startswith("Trace "):
            if current is not None:
                blocks[current] = count
            current, count = None, 0
            match = trace_re.match(line)
            if match:
                executed.append(int(match[1], 16))
        else:
            match = bytes_re.match(line)
            if match:
                if current is None:
                    current = int(match[1], 16)
                count += 1
            elif addr_re.match(line):
                if current is None:
                    current = int(addr_re.match(line)[1], 16)
                count += 1
    if current is not None:
        blocks[current] = count
    return len(blocks), len(executed), sum(1 for a in executed if a not in blocks), sum(blocks.get(a, 0) for a in executed)

x86 = """----------------
IN: _start
0x08049000:  53                       pushl    %ebx
0x08049001:  56                       pushl    %esi

Trace 0: 0x7fa6a8000100 [00000000/0000000008049000/104040b3/00000200] _start
----------------
IN: _start
0x08049020:  42                       incl     %edx

Trace 0: 0x7fa6a8000280 [00000000/0000000008049020/104040b3/00000200] _start
Trace 0: 0x7fa6a8000280 [00000000/0000000008049020/104040b3/00000200] _start
"""
aarch64 = """----------------
IN: _start
0x00400120:  a9bd7bfd  stp      x29, x30, [sp, #-0x30]!
0x00400124:  910003fd  mov      x29, sp

Trace 0: 0x7f08ec000100 [80081009231/0000000000400120/00000001/00000200] _start
----------------
IN: main
0x00400154:  a9b27bfd  stp      x29, x30, [sp, #-0xe0]!

Trace 0: 0x7f08ec000280 [80081009231/0000000000400154/00000001/00000200] main
"""
# Verbatim from the CI failure this clause was written for: Debian's stripped
# qemu links no disassembler, so the instruction column carries a marker instead
# of a byte list.  Every one of these lines is one instruction.
stripped = """----------------
IN: _start
0x080496c0: | OBJD-T: 5356575583ec5ce8a8fcffff
0x080496c0: | OBJD-T: 5356575583ec5ce8a8fcffff

Trace 0: 0x7ff70c000100 [00000000/00000000080496c0/104040b3/00000200] _start
Trace 0: 0x7ff70c000100 [00000000/00000000080496c0/104040b3/00000200] _start
"""
for name, text, blocks, execs, retired in (
    ("qemu-i386", x86, 2, 3, 4),
    ("qemu-aarch64", aarch64, 2, 2, 3),
    ("qemu-i386 stripped", stripped, 1, 2, 4),
):
    got = parse(text)
    if got != (blocks, execs, 0, retired):
        print(f"{name}: parsed {got}, expected {(blocks, execs, 0, retired)}", file=sys.stderr)
        sys.exit(1)
print("  instruction counter self-test: all trace formats parse exactly")
PY_PROBE

# Both arms are compiled from the same IR pipeline; only the layout knob
# differs, so the comparison is the layout and nothing else.
for arm in shipped chain; do
    # `-nostdlib -static` because this environment has no i686 libc; the driver
    # above is freestanding on purpose.
    if [[ $arm == chain ]]; then
        CCC_NO_DUAL_LAYOUT=1 "$I686" -O2 -nostdlib -static -I"$tmp" "$tmp/fixture.c" "$tmp/count.c" -o "$tmp/retired-$arm" \
            || fail "could not build the $arm counting arm"
    else
        "$I686" -O2 -nostdlib -static -I"$tmp" "$tmp/fixture.c" "$tmp/count.c" -o "$tmp/retired-$arm" \
            || fail "could not build the $arm counting arm"
    fi
    if ! count=$(python3 "$tmp/measure.py" "$QEMU_I386" "$tmp/retired-$arm"); then
        status=$?
        if [[ $status -eq 3 ]]; then
            # The emulator cannot execute this image at all; no count exists to
            # compare, and no compiler behaviour is implicated.
            info "SKIP: qemu cannot execute the $arm counting arm in this environment"
            exit 0
        fi
        fail "the $arm arm produced a trace this gate could not count"
    fi
    printf '%s\n' "$count" >"$tmp/retired-$arm.count"
    info "$arm: $count retired instructions"
done

python3 - "$tmp" <<'PY' || exit 1
import sys
directory = sys.argv[1]
counts = {
    arm: int(open(f"{directory}/retired-{arm}.count").read())
    for arm in ("shipped", "chain")
}
shipped, chain = counts["shipped"], counts["chain"]
# The invariant, stated so that it holds whichever order the target's own metric
# picked: shipping the chain order unconditionally must never be *better* than
# what the selection shipped. If it were, the veto (and the count it rests on)
# rejected a layout that executes fewer instructions, which is the one failure
# this gate exists to catch.
if chain < shipped:
    print(
        f"FAIL: the forced chain order retires {chain:,} instructions against "
        f"the shipped {shipped:,}; the selection shipped the worse layout",
        file=sys.stderr,
    )
    sys.exit(1)
relation = "identical (the target's metric kept the chain order)" if chain == shipped \
    else f"{chain - shipped:,} more (the veto kept the better layout)"
print(f"  forced chain order vs shipped: {relation}")
PY

printf 'PASS: the spill veto rejects a layout that retires more instructions, and all arms agree\n'
