#!/usr/bin/env bash
# Sibling-call conversion (TODO-3 / §5b of the codegen-gaps ledger).
#
# A call that is the last instruction of its block, whose result is returned
# verbatim by the block's Return (or whose result is dead under Return(None)),
# with zero stack-passed arguments, no local whose address escapes, no dynamic
# alloca, no inline asm, non-variadic, not sret, is converted to
# `<arg setup>; <epilogue>; jmp target` — the §5b soundness core: with no
# stack-passed arguments the callee reads nothing below %rsp, so the 16-byte
# window shift between `call` and `jmp` cannot change any byte it observes
# (pr23324 stays impossible by construction).
#
# This gate pins:
#   * the converted x86 shapes (fp, integer, void-forwarder, indirect) —
#     `jmp target` present, `call target`/`ret` absent in that body;
#   * the refusals the design demands, asserted AS refusals:
#     the 7-stack-argument forwarder (pr23324's shape), the variadic
#     forwarder, the address-taken-local forwarder, and the dynamic-alloca
#     user — each must keep `call` + `ret`;
#   * the kill switch (CCC_NO_SIBCALL=1 restores `call` + `ret` everywhere);
#   * the user-facing option: `-fno-optimize-sibling-calls` must withdraw the
#     same conversion (and be *recognised*, not tolerated with a warning),
#     must agree with the kill switch byte for byte, must leave runtime
#     results unchanged, and `-foptimize-sibling-calls` must restore the
#     default with GCC's last-spelling-wins ordering;
#   * runtime parity: every positive shape, run with the conversion on and
#     off, must produce identical output (the conversion may not change a
#     single observable result);
#   * the §5.3 oracle shape: GCC 16.2 compiles `dmin2` to `jmp fmin`;
#     lccc must match it (when the gcc-16 oracle is on PATH).
set -euo pipefail
CCC=${LCCC_BIN:-${CCC:-target/fastbuild/lccc}}
tmp=${TMPDIR:-/tmp}/lccc-sibcall.$$
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp"

cat > "$tmp/shapes.c" <<'C'
#include <stdio.h>
#include <math.h>

__attribute__((noinline)) long sink7(long a,long b,long c,long d,long e,long f,long g)
{ return a+b+c+d+e+f+g; }
__attribute__((noinline)) int g6(int a,int b,int c,int d,int e,int f)
{ return a+b+c+d+e+f; }
__attribute__((noinline)) int g6p(int *p,int a,int b,int c,int d,int e)
{ return p[0] + p[1] + a+b+c+d+e; }
__attribute__((noinline)) int vsum(int n, ...) { return n; }

/* §5.3: the textbook fp forwarder. */
double dmin2(double x, double y) { return __builtin_fmin(x, y); }
double dmax2(double x, double y) { return __builtin_fmax(x, y); }
/* Integer forwarder. */
int iw(int a, int b) { return g6(a, b, 0, 0, 0, 0); }
/* Void forwarder with a discarded result. */
void vfwd(void) { puts("hi"); }
/* Indirect forwarder: the tail target rides in a register. */
typedef int (*fp6)(int,int,int,int,int,int);
int icall(fp6 g, int a, int b, int c, int d, int e, int f)
{ return g(a, b, c, d, e, f); }

/* Refusals the design demands, each asserted AS a refusal. */
long fwd7(long v) { return sink7(v, v, v, v, v, v, 77L); }      /* 7th arg on stack (pr23324) */
int vwrap(const char *s) { return printf("%s", s); }            /* variadic callee */
int addr_taken(int x) {                                        /* &local reaches the call */
    int t[2]; t[0] = x; t[1] = x + 1;
    return g6p(t, x, 0, 0, 0, 0);
}
int dyn_alloca(int n) {                                        /* dynamic stack below %rsp */
    int *p = __builtin_alloca(n);
    p[0] = n;
    return g6(p[0], n, 0, 0, 0, 0);
}
C

run_shapes() { # $1 = out suffix; env prefix in $2 ("" or "1")
    if [ "$2" = "1" ]; then
        CCC_NO_SIBCALL=1 "$CCC" -O2 -S "$tmp/shapes.c" -o "$tmp/shapes$1.s"
    else
        "$CCC" -O2 -S "$tmp/shapes.c" -o "$tmp/shapes$1.s"
    fi
}
run_shapes "" ""
run_shapes "_ctl" "1"

body() { # $1 asm, $2 label; body text from label to end of function
    sed -n "/^$2:/,/^\.size/p" "$1" | sed '/^\.size/q'
}
has()  { grep -q -e "$2" <<<"$1"; }
lacks() { if grep -q -e "$2" <<<"$1"; then echo "unexpected '$2' in: $1" >&2; return 1; fi; }

# --- Positive shapes: converted, no call, no ret in the body ---
for fn in dmin2 dmax2 iw vfwd icall; do
    b=$(body "$tmp/shapes.s" "$fn")
    case "$fn" in
        dmin2) want='jmp fmin@PLT' ;;
        dmax2) want='jmp fmax@PLT' ;;
        iw)    want='jmp g6@PLT' ;;
        vfwd)  want='jmp puts@PLT' ;;
        icall) want='jmpq \*%r10' ;;
    esac
    has "$b" "$want" || { echo "$fn: missing '$want':"; echo "$b" >&2; exit 1; }
    lacks "$b" '^[[:space:]]*call ' || { echo "$fn: tail still calls"; exit 1; }
    lacks "$b" '^[[:space:]]*ret$' || { echo "$fn: tail still rets"; exit 1; }
done

# --- Refusals: asserted AS refusals (call + ret survive, no jmp out) ---
for fn in fwd7 vwrap addr_taken dyn_alloca; do
    b=$(body "$tmp/shapes.s" "$fn")
    has "$b" '^[[:space:]]*call ' || { echo "$fn: refusal converted a site it must not:"; echo "$b" >&2; exit 1; }
    has "$b" '^[[:space:]]*ret$' || { echo "$fn: refusal lost its ret:"; echo "$b" >&2; exit 1; }
done
# fwd7 specifically: the 7th argument is materialised on the stack — the
# pr23324 window-shift hazard the zero-stack-argument guard exists to refuse.
b=$(body "$tmp/shapes.s" fwd7)
has "$b" 'call sink7@PLT' || { echo "fwd7: not the sink7 call"; exit 1; }

# --- Kill switch: every positive site reverts to call + ret ---
for fn in dmin2 iw vfwd icall; do
    b=$(body "$tmp/shapes_ctl.s" "$fn")
    has "$b" '^[[:space:]]*call ' || { echo "$fn (control): kill switch lost the call"; exit 1; }
    has "$b" '^[[:space:]]*ret$' || { echo "$fn (control): kill switch lost the ret"; exit 1; }
done

# --- The user-facing option: -fno-optimize-sibling-calls -------------------
# GCC converts a returned-verbatim call into a tail jump at -O2+ and this is
# the spelling that withdraws it. The Linux kernel passes it in every
# translation unit, because a tail jump reuses the caller's frame and thereby
# breaks frame-pointer unwinding (UNWINDER_FRAME_POINTER=y), ftrace
# function-graph and objtool's ORC/CFI checks. Accepting the spelling while
# emitting the tail jump anyway is not a compatibility no-op, it is a defect:
# so the option must withdraw exactly what the kill switch withdraws, must be
# recognised (no tolerated-option warning), and its positive spelling must
# restore the default with GCC's last-one-wins ordering.
"$CCC" -O2 -fno-optimize-sibling-calls -S "$tmp/shapes.c" -o "$tmp/shapes_opt.s" \
    2>"$tmp/opt.err" || { echo "-fno-optimize-sibling-calls: compile failed" >&2; cat "$tmp/opt.err" >&2; exit 1; }
if grep -q 'sibling-calls' "$tmp/opt.err"; then
    echo "-fno-optimize-sibling-calls is not a recognised option:" >&2
    cat "$tmp/opt.err" >&2
    exit 1
fi
for fn in dmin2 dmax2 iw vfwd icall; do
    b=$(body "$tmp/shapes_opt.s" "$fn")
    has "$b" '^[[:space:]]*call ' || { echo "$fn (option): -fno-optimize-sibling-calls lost the call"; echo "$b" >&2; exit 1; }
    has "$b" '^[[:space:]]*ret$' || { echo "$fn (option): -fno-optimize-sibling-calls lost the ret"; echo "$b" >&2; exit 1; }
    lacks "$b" '^[[:space:]]*jmp' || { echo "$fn (option): the tail jump survived -fno-optimize-sibling-calls"; echo "$b" >&2; exit 1; }
done
# The option and the kill switch are one withdrawal, not two code paths: they
# must agree byte for byte, or the driver flag and CCC_NO_SIBCALL have drifted.
cmp -s "$tmp/shapes_ctl.s" "$tmp/shapes_opt.s" || {
    echo "-fno-optimize-sibling-calls does not match the CCC_NO_SIBCALL withdrawal" >&2
    diff -u "$tmp/shapes_ctl.s" "$tmp/shapes_opt.s" >&2
    exit 1
}
# The positive spelling asks for the default lccc already performs, so it must
# be byte-identical to the baseline; and the last spelling on the command line
# wins, exactly as in GCC.
"$CCC" -O2 -foptimize-sibling-calls -S "$tmp/shapes.c" -o "$tmp/shapes_pos.s" 2>/dev/null
cmp -s "$tmp/shapes.s" "$tmp/shapes_pos.s" || {
    echo "-foptimize-sibling-calls changed the default conversion" >&2
    diff -u "$tmp/shapes.s" "$tmp/shapes_pos.s" >&2
    exit 1
}
"$CCC" -O2 -fno-optimize-sibling-calls -foptimize-sibling-calls -S "$tmp/shapes.c" \
    -o "$tmp/shapes_laston.s" 2>/dev/null
cmp -s "$tmp/shapes.s" "$tmp/shapes_laston.s" || {
    echo "-fno-optimize-sibling-calls -foptimize-sibling-calls: the last spelling must win" >&2
    exit 1
}
"$CCC" -O2 -foptimize-sibling-calls -fno-optimize-sibling-calls -S "$tmp/shapes.c" \
    -o "$tmp/shapes_lastoff.s" 2>/dev/null
cmp -s "$tmp/shapes_ctl.s" "$tmp/shapes_lastoff.s" || {
    echo "-foptimize-sibling-calls -fno-optimize-sibling-calls: the last spelling must win" >&2
    exit 1
}
# The kill switch must stay a kill switch: with the option asking for the
# conversion ON, CCC_NO_SIBCALL=1 still withdraws it.
CCC_NO_SIBCALL=1 "$CCC" -O2 -foptimize-sibling-calls -S "$tmp/shapes.c" \
    -o "$tmp/shapes_envwins.s" 2>/dev/null
cmp -s "$tmp/shapes_ctl.s" "$tmp/shapes_envwins.s" || {
    echo "CCC_NO_SIBCALL=1 no longer overrides -foptimize-sibling-calls" >&2
    exit 1
}
echo "PASS: -f[no-]optimize-sibling-calls withdraws and restores the conversion"

# --- Runtime parity: conversion on vs off must be byte-identical, and
# --- the values must be right (tail results are real results).
cat > "$tmp/rt.c" <<'C'
#include <stdio.h>
#include <math.h>
#include <string.h>
__attribute__((noinline)) int g6(int a,int b,int c,int d,int e,int f)
{ return a+b+c+d+e+f; }
typedef int (*fp6)(int,int,int,int,int,int);
int icall(fp6 g, int a, int b, int c, int d, int e, int f)
{ return g(a, b, c, d, e, f); }
double dmin2(double x, double y) { return __builtin_fmin(x, y); }
double dmax2(double x, double y) { return __builtin_fmax(x, y); }
void vfwd(void) { puts("hi"); }
int iw_call(void);
static int gi(int a,int b,int c,int d,int e,int f){ return g6(a,b,c,d,e,f); }
int main(void) {
    vfwd();
    double z = dmin2(3.5, -2.5) + dmax2(3.5, -2.5);
    int r = iw_call();
    printf("%.6f %d %d %d\n", z, r, icall(g6, 1, 2, 3, 4, 5, 6), gi(1,2,3,4,5,6));
    return 0;
}
int iw_call(void) { return g6(1, 2, 0, 0, 0, 0); }
C
"$CCC" -O2 "$tmp/rt.c" -o "$tmp/rt_on"
CCC_NO_SIBCALL=1 "$CCC" -O2 "$tmp/rt.c" -o "$tmp/rt_off"
"$CCC" -O2 -fno-optimize-sibling-calls "$tmp/rt.c" -o "$tmp/rt_opt"
on=$("$tmp/rt_on")
off=$("$tmp/rt_off")
opt=$("$tmp/rt_opt")
if [ "$on" != "$off" ]; then
    echo "runtime parity broken:"; echo "on : $on"; echo "off: $off"; exit 1
fi
# Withdrawing the conversion through the user-facing option must be as
# unobservable at runtime as through the kill switch: same bytes out.
if [ "$on" != "$opt" ]; then
    echo "runtime parity broken for -fno-optimize-sibling-calls:"
    echo "on  : $on"; echo "opt : $opt"; exit 1
fi
case "$on" in
    *"hi"*"1.000000"*"3"*"21"*) ;;
    *) echo "unexpected runtime values: $on"; exit 1 ;;
esac

# --- §5.3 oracle: GCC 16.2 compiles dmin2 to `jmp fmin`; match it ---
gcc=${GCC:-gcc-16}
if "$gcc" --version 2>/dev/null | grep -c "16\.2" >/dev/null; then
    printf 'double dmin2(double x, double y) { return __builtin_fmin(x, y); }\n' > "$tmp/o.c"
    o=$("$gcc" -O2 -S "$tmp/o.c" -o - | sed -n "/^dmin2:/,/^\.size/p" | sed '/^\.size/q')
    if ! grep -q 'jmp.*fmin' <<<"$o"; then
        echo "note: gcc-16.2 did not sibcall dmin2 here (skipping shape pin)"
    else
        b=$(body "$tmp/shapes.s" dmin2)
        has "$b" 'jmp fmin@PLT' || { echo "lccc shape diverges from gcc-16.2"; exit 1; }
    fi
else
    echo "SKIP: gcc-16.2 oracle not on PATH (shape parity leg)"
fi

# --- Adversarial per-site and ABI contracts ---------------------------------
# The positive cases above are deliberately simple.  These cases exercise the
# states that a block-wide hint or a partial ABI classifier misses: two void
# IR calls at different instruction indices, constants in the two aligned
# stack-argument classes, returns-twice callees, both retpoline modes, and
# outgoing YMM/ZMM arguments with dirty upper lanes.
cat > "$tmp/instrumented.c" <<'C'
void __cyg_profile_func_enter(void *this_fn, void *call_site);
void __cyg_profile_func_exit(void *this_fn, void *call_site);
void observed(void) {}
C
"$CCC" -O2 -finstrument-functions -S "$tmp/instrumented.c" -o "$tmp/instrumented.s"
b=$(body "$tmp/instrumented.s" observed)
has "$b" 'call __cyg_profile_func_enter@PLT' || {
    echo "instrumented per-site identity: entry hook was suppressed or moved" >&2
    echo "$b" >&2
    exit 1
}
has "$b" 'jmp __cyg_profile_func_exit@PLT' || {
    echo "instrumented per-site identity: final exit hook was not the tail site" >&2
    echo "$b" >&2
    exit 1
}
lacks "$b" 'jmp __cyg_profile_func_enter@PLT' || {
    echo "instrumented per-site identity: entry hook aliases the final void site" >&2
    exit 1
}
lacks "$b" 'call __cyg_profile_func_exit@PLT' || {
    echo "instrumented per-site identity: exit hook emitted twice" >&2
    exit 1
}

cat > "$tmp/abi.c" <<'C'
typedef __int128 i128;
typedef float V32 __attribute__((vector_size(32)));
typedef float V64 __attribute__((vector_size(64)));

long double ld_target(long double x);
long double ld_const_fwd(void) { return ld_target(1.25L); }
i128 i128_target(long a, long b, long c, long d, long e, i128 x);
i128 i128_const_fwd(void) { return i128_target(1, 2, 3, 4, 5, 6); }
int _setjmp(void *env);
int returns_twice_fwd(void *env) { return _setjmp(env); }

typedef int (*fp6)(int, int, int, int, int, int);
int indirect(fp6 f, int a, int b, int c, int d, int e, int f6) {
    return f(a, b, c, d, e, f6);
}

V32 global32, global32_out;
V64 global64, global64_out;
long avx32_target(V32 x);
long avx64_target(V64 x);
long avx32_dirty_global_fwd(void) {
    global32_out = global32 + global32;
    return avx32_target(global32);
}
long avx64_dirty_global_fwd(void) {
    global64_out = global64 + global64;
    return avx64_target(global64);
}
C
"$CCC" -O2 -S "$tmp/abi.c" -o "$tmp/abi.s"
for fn_target in 'ld_const_fwd ld_target' 'i128_const_fwd i128_target' \
                 'returns_twice_fwd _setjmp'; do
    set -- $fn_target
    fn=$1
    target=$2
    b=$(body "$tmp/abi.s" "$fn")
    has "$b" "call $target@PLT" || {
        echo "$fn: $target must remain an ordinary call" >&2
        echo "$b" >&2
        exit 1
    }
    has "$b" '^[[:space:]]*ret$' || {
        echo "$fn: ordinary-call refusal lost its return" >&2
        exit 1
    }
    lacks "$b" "jmp $target@PLT" || {
        echo "$fn: unsafe sibling conversion" >&2
        exit 1
    }
done

for mode in thunk-extern thunk-inline; do
    "$CCC" -O2 "-mindirect-branch=$mode" -S "$tmp/abi.c" -o "$tmp/$mode.s"
    b=$(body "$tmp/$mode.s" indirect)
    lacks "$b" 'jmp \*%r10' || {
        echo "$mode: sibling call bypassed the indirect-branch thunk" >&2
        exit 1
    }
    if [ "$mode" = thunk-extern ]; then
        has "$b" 'jmp __x86_indirect_thunk_r10' || {
            echo "$mode: missing external tail thunk" >&2
            echo "$b" >&2
            exit 1
        }
    else
        has "$b" 'call \.Lthunk_set_' || {
            echo "$mode: missing inline tail-retpoline sequence" >&2
            echo "$b" >&2
            exit 1
        }
        has "$b" 'movq %r10, (%rsp)' || {
            echo "$mode: inline sequence does not dispatch through r10" >&2
            exit 1
        }
    fi
done

for width in 32 64; do
    isa=-mavx2
    [ "$width" = 64 ] && isa=-mavx512f
    "$CCC" -O2 "$isa" -S "$tmp/abi.c" -o "$tmp/abi$width.s"
    b=$(body "$tmp/abi$width.s" "avx${width}_dirty_global_fwd")
    has "$b" "jmp avx${width}_target@PLT" || {
        echo "avx$width: expected a safe register-only sibling call" >&2
        echo "$b" >&2
        exit 1
    }
    lacks "$b" 'vzeroupper' || {
        echo "avx$width: epilogue zeroes live outgoing upper vector lanes" >&2
        exit 1
    }
done

# --- Runtime witnesses for every repaired ABI class -------------------------
cat > "$tmp/abi_runtime.c" <<'C'
#include <stdio.h>
typedef __int128 i128;
typedef float V32 __attribute__((vector_size(32)));
typedef float V64 __attribute__((vector_size(64)));

__attribute__((noinline)) long double ld_target(long double x) { return x + 2.5L; }
long double ld_const_fwd(void) { return ld_target(1.25L); }
__attribute__((noinline)) i128 i128_target(long a, long b, long c, long d, long e, i128 x) {
    return a + b + c + d + e + x;
}
i128 i128_const_fwd(void) { return i128_target(1, 2, 3, 4, 5, 6); }

V32 global32, global32_out;
__attribute__((noinline)) long avx32_target(V32 x) {
    long mask = 0;
    for (int i = 0; i < 8; ++i) if (x[i] == global32[i]) mask |= 1L << i;
    return mask;
}
long avx32_dirty_global_fwd(void) {
    global32_out = global32 + global32;
    return avx32_target(global32);
}
#ifdef RUN64
V64 global64, global64_out;
__attribute__((noinline)) long avx64_target(V64 x) {
    long mask = 0;
    for (int i = 0; i < 16; ++i) if (x[i] == global64[i]) mask |= 1L << i;
    return mask;
}
long avx64_dirty_global_fwd(void) {
    global64_out = global64 + global64;
    return avx64_target(global64);
}
#endif

int main(void) {
    unsigned long long ld_ok = ld_const_fwd() == 3.75L;
    unsigned long long i128_bits = (unsigned long long)i128_const_fwd();
    for (int i = 0; i < 8; ++i) global32[i] = (float)(i + 1);
    long mask32 = avx32_dirty_global_fwd();
#ifdef RUN64
    for (int i = 0; i < 16; ++i) global64[i] = (float)(i + 1);
    long mask64 = avx64_dirty_global_fwd();
#else
    long mask64 = 0xffff;
#endif
    printf("%llu %llu %lx %lx\n", ld_ok, i128_bits, mask32, mask64);
    return !(ld_ok == 1 && i128_bits == 21 && mask32 == 0xff && mask64 == 0xffff);
}
C
for width in 32 64; do
    isa=-mavx2
    extra=()
    if [ "$width" = 64 ]; then
        isa=-mavx512f
        extra=(-DRUN64)
        grep -qw avx512f /proc/cpuinfo 2>/dev/null || {
            echo "note: avx512f runtime leg skipped (host CPU lacks AVX-512F)"
            continue
        }
    fi
    "$CCC" -O2 "$isa" "${extra[@]}" "$tmp/abi_runtime.c" -o "$tmp/abi${width}_on"
    CCC_NO_SIBCALL=1 "$CCC" -O2 "$isa" "${extra[@]}" "$tmp/abi_runtime.c" -o "$tmp/abi${width}_off"
    on=$(timeout 10 "$tmp/abi${width}_on") || {
        echo "avx$width runtime failed with sibling calls enabled" >&2
        exit 1
    }
    off=$(timeout 10 "$tmp/abi${width}_off") || {
        echo "avx$width runtime failed with sibling calls disabled" >&2
        exit 1
    }
    [ "$on" = "$off" ] && [ "$on" = '1 21 ff ffff' ] || {
        echo "avx$width runtime mismatch: on='$on' off='$off' (want '1 21 ff ffff')" >&2
        exit 1
    }
    echo "PASS: avx$width sibling-call runtime and aligned stack arguments"
done

cat > "$tmp/instrumented_runtime.c" <<'C'
#include <stdio.h>
static int events[2];
static int count;
__attribute__((no_instrument_function)) void __cyg_profile_func_enter(void *a, void *b) {
    (void)a; (void)b; events[count++] = 1;
}
__attribute__((no_instrument_function)) void __cyg_profile_func_exit(void *a, void *b) {
    (void)a; (void)b; events[count++] = 2;
}
void observed(void) {}
__attribute__((no_instrument_function)) int main(void) {
    observed();
    printf("%d%d\n", events[0], events[1]);
    return !(count == 2 && events[0] == 1 && events[1] == 2);
}
C
"$CCC" -O2 -finstrument-functions "$tmp/instrumented_runtime.c" -o "$tmp/instrumented_on"
CCC_NO_SIBCALL=1 "$CCC" -O2 -finstrument-functions "$tmp/instrumented_runtime.c" -o "$tmp/instrumented_off"
on=$("$tmp/instrumented_on")
off=$("$tmp/instrumented_off")
[ "$on" = "$off" ] && [ "$on" = 12 ] || {
    echo "instrumented runtime order mismatch: on='$on' off='$off' (want '12')" >&2
    exit 1
}
echo "PASS: per-instruction void-call identity and runtime hook order"

# --- Branch-arm sibling calls, frame-less tails, tail-call liveness ---------
# backend::x86::ret_dup hands each call arm the shared return block's
# `Return`, so `if (c) f(); else g();` / `return c ? f(x) : g(x);` end in two
# `jmp`s (GCC 16.2, Clang 23.1.5 and ICX 2026.2 all emit that).  A function
# whose every call converts owes no call-alignment pad (no `subq $8`), and
# the `# LCCC_TAIL_CALL` marker lets the liveness oracle delete argument-
# staging copies the tail callee never reads (`movq %rdi, %rax`).
cat > "$tmp/arms.c" <<'C'
extern void fast(void), slow(void);
extern int G;
void dispatch(void) { if (G & 32) fast(); else slow(); }
extern int g1(int), g2(int);
int sel(int c, int x) { return c ? g1(x) : g2(x); }
extern int h3(int, int, int);
int sel3(int c, int x, int y) { if (c > 0) return h3(x, y, c); if (c < 0) return g1(y); return g2(x); }
int one(int x) { return g1(x); }
int swap2(int x, int y) { return h3(y, x, 0); }
void vf(void) { fast(); }
int const_arm(int c, int x) { return c ? g1(x) : 0; }
/* Refusals and mixed shapes: a stack-argument arm keeps its call (and the
 * function its pad); a non-tail call keeps the pad for the tail arm too. */
extern long sink7(long, long, long, long, long, long, long), gl(long);
long arm7(int c, long v) { if (c) return sink7(v, v, v, v, v, v, 7); return gl(v); }
/* The callee's int result must be sign-extended after it returns: never a
 * tail call (gcc-16.2 / clang-23.1.5: call g1; cltq). */
long widen(int x) { return g1(x); }
int mixed(int c, int x) { int r = g1(x); if (c) return g2(r); return r + 1; }
C
"$CCC" -O2 -S "$tmp/arms.c" -o "$tmp/arms.s"
CCC_NO_SIBCALL=1 "$CCC" -O2 -S "$tmp/arms.c" -o "$tmp/arms_ctl.s"
# call_aligned BODY: forward dataflow over the function's frame adjustments
# (entry %rsp is 8 mod 16 after the caller's call); require 0 mod 16 at every
# `call`.  A conditional jump records its offset for the target label; a label
# reached only by a jump (previous instruction ret/jmp) takes that offset, so
# per-arm epilogues laid out before another arm's call do not skew the walk.
# Fails if a label is reached with conflicting offsets or a target is unknown.
call_aligned() {
    awk 'function adj(v) { gsub(/[$,]/, "", v); return v + 0 }
         BEGIN { off = 8; bad = 0; calls = 0; dead = 0 }
         /^[[:space:]]*#/ || /^[[:space:]]*\./ && !/^\.[A-Za-z0-9_]+:/ { next }
         /^\.?[A-Za-z0-9_.]+:/ {
             l = $1; sub(/:$/, "", l)
             if (dead) { if (!(l in at)) { bad++; next } off = at[l]; dead = 0 }
             else if ((l in at) && at[l] != off) bad++
             next }
         dead { next }
         /^[[:space:]]*push[ql]?[[:space:]]/ { off += 8 }
         /^[[:space:]]*pop[ql]?[[:space:]]/  { off -= 8 }
         /^[[:space:]]*subq[[:space:]]+\$[0-9]+, %rsp/ { off += adj($2) }
         /^[[:space:]]*addq[[:space:]]+\$[0-9]+, %rsp/ { off -= adj($2) }
         /^[[:space:]]*call[[:space:]]/ { calls++; if (off % 16 != 0) bad++ }
         /^[[:space:]]*j[a-z]+[[:space:]]+\.L/ {
             t = $2
             if ((t in at) && at[t] != off) bad++
             at[t] = off
             if ($1 == "jmp") dead = 1
             next }
         /^[[:space:]]*(ret|jmp)/ { dead = 1 }
         END { exit (calls > 0 && bad == 0) ? 0 : 1 }' <<<"$1"
}
insns() { grep -Ev '^[[:space:]]*($|#|\.)|^[A-Za-z_.][A-Za-z0-9_.]*:' <<<"$1"; }
for spec in 'dispatch fast slow' 'sel g1 g2' 'sel3 h3 g1 g2' 'one g1' 'swap2 h3' 'vf fast' \
            'const_arm g1'; do
    set -- $spec
    fn=$1; shift
    b=$(body "$tmp/arms.s" "$fn")
    for t in "$@"; do
        # `jmp sym` or the conditional sibling call `jcc sym` (Clang's form).
        has "$b" "^[[:space:]]*j[a-z]* $t@PLT" || { echo "$fn: arm to $t is not a sibling call:" >&2; echo "$b" >&2; exit 1; }
    done
    lacks "$b" '^[[:space:]]*call ' || { echo "$fn: a call survived" >&2; exit 1; }
    lacks "$b" '%rsp' || { echo "$fn: frame (call pad) without any call:" >&2; echo "$b" >&2; exit 1; }
done
# The tail callee reads only its arguments: no staging copy into %rax.
for fn in one swap2 sel; do
    b=$(body "$tmp/arms.s" "$fn")
    lacks "$b" '%rax\|%eax' || { echo "$fn: dead accumulator staging survived:" >&2; echo "$b" >&2; exit 1; }
done
[ "$(insns "$(body "$tmp/arms.s" one)")" = "    jmp g1@PLT" ] || {
    echo "one: expected exactly 'jmp g1@PLT' (gcc-16.2: jmp g1):" >&2; body "$tmp/arms.s" one >&2; exit 1; }
# `if (G & 32) fast(); else slow();`: the load+mask folds into a memory
# test (GCC 16.2: `testb $32, G(%rip)`) and the slow arm becomes a
# conditional sibling call (Clang 23.1.5: `je slow@PLT`) -- three
# instructions, one fewer than GCC.
b=$(insns "$(body "$tmp/arms.s" dispatch)")
[ "$(wc -l <<<"$b")" -eq 3 ] && has "$b" '^    testb \$32, G(%rip)$' && has "$b" '^    je slow@PLT$' \
    && has "$b" '^    jmp fast@PLT$' || {
    echo "dispatch: expected testb \$32, G(%rip); je slow@PLT; jmp fast@PLT:" >&2; echo "$b" >&2; exit 1; }
# Bisection switches restore the longer forms: no conditional tail call
# without cond_tail_call, no memory test without load_mask_test.
CCC_PEEPHOLE_SKIP=cond_tail_call "$CCC" -O2 -S "$tmp/arms.c" -o "$tmp/arms_nct.s"
b=$(body "$tmp/arms_nct.s" dispatch)
has "$b" 'jmp slow@PLT' && lacks "$b" 'je slow@PLT' || {
    echo "dispatch: CCC_PEEPHOLE_SKIP=cond_tail_call did not keep the relay" >&2; echo "$b" >&2; exit 1; }
CCC_PEEPHOLE_SKIP=load_mask_test "$CCC" -O2 -S "$tmp/arms.c" -o "$tmp/arms_nlm.s"
b=$(body "$tmp/arms_nlm.s" dispatch)
lacks "$b" 'testb \$32, G' || {
    echo "dispatch: CCC_PEEPHOLE_SKIP=load_mask_test still folded the load" >&2; echo "$b" >&2; exit 1; }
[ "$(insns "$(body "$tmp/arms.s" vf)")" = "    jmp fast@PLT" ] || {
    echo "vf: expected exactly 'jmp fast@PLT':" >&2; body "$tmp/arms.s" vf >&2; exit 1; }
b=$(body "$tmp/arms.s" const_arm)
has "$b" '^[[:space:]]*ret$' || { echo "const_arm: the constant arm lost its return" >&2; exit 1; }
b=$(body "$tmp/arms.s" arm7)
has "$b" 'call sink7@PLT' || { echo "arm7: stack-argument arm converted" >&2; echo "$b" >&2; exit 1; }
has "$b" 'jmp gl@PLT' || { echo "arm7: register arm not converted" >&2; echo "$b" >&2; exit 1; }
call_aligned "$b" || { echo "arm7: call reached with a misaligned stack (pad dropped next to a real call)" >&2; echo "$b" >&2; exit 1; }
b=$(body "$tmp/arms.s" widen)
has "$b" 'call g1@PLT' && lacks "$b" 'jmp g1@PLT' && has "$b" 'movslq %eax, %rax\|cltq' && call_aligned "$b" || {
    echo "widen: an int result widened to long was tail-called or not sign-extended:" >&2; echo "$b" >&2; exit 1; }
b=$(body "$tmp/arms.s" mixed)
has "$b" 'call g1@PLT' && has "$b" 'jmp g2@PLT' && call_aligned "$b" || {
    echo "mixed: expected call g1 + jmp g2 with the call aligned:" >&2; echo "$b" >&2; exit 1; }
# Kill switch: every arm back to call + ret.
for fn in dispatch sel sel3 one vf; do
    b=$(body "$tmp/arms_ctl.s" "$fn")
    has "$b" '^[[:space:]]*call ' && has "$b" '^[[:space:]]*ret$' || {
        echo "$fn (control): CCC_NO_SIBCALL did not restore call + ret" >&2; exit 1; }
done
# Oracle: no more instructions than gcc-16.2 in the converted functions.
if "$gcc" --version 2>/dev/null | grep -c "16\.2" >/dev/null; then
    "$gcc" -O2 -S "$tmp/arms.c" -o "$tmp/arms_gcc.s"
    for fn in dispatch sel sel3 one swap2 vf const_arm; do
        g=$(sed -n "/^$fn:/,/\.size[[:space:]]*$fn,/p" "$tmp/arms_gcc.s" | grep -Ev '^[[:space:]]*($|#|\.)|^[A-Za-z_.][A-Za-z0-9_.]*:' | wc -l)
        l=$(insns "$(body "$tmp/arms.s" "$fn")" | wc -l)
        [ "$l" -le "$g" ] || { echo "$fn: lccc $l instructions > gcc-16.2 $g" >&2; body "$tmp/arms.s" "$fn" >&2; exit 1; }
    done
    echo "PASS: branch-arm sibling calls within gcc-16.2's instruction count"
fi
# Runtime: values, and 16-byte stack alignment at every callee entry
# (a frame without the pad must never reach a real `call`), at -O1 and -O2,
# conversion on and off.
cat > "$tmp/arms_rt.c" <<'C'
#include <stdio.h>
#include <stdint.h>
static int misaligned, trace;
#define CHECK() do { if (((uintptr_t)__builtin_frame_address(0) & 15) != 0) misaligned++; } while (0)
__attribute__((noinline)) void fast(void) { CHECK(); trace = trace * 3 + 1; }
__attribute__((noinline)) void slow(void) { CHECK(); trace = trace * 3 + 2; }
int G;
__attribute__((noinline)) int g1(int x) { CHECK(); return x * 7; }
__attribute__((noinline)) int g2(int x) { CHECK(); return x * 11; }
__attribute__((noinline)) int h3(int a, int b, int c) { CHECK(); return a * 100 + b * 10 + c; }
__attribute__((noinline)) long sink7(long a, long b, long c, long d, long e, long f, long g)
{ CHECK(); return a + b + c + d + e + f + g; }
__attribute__((noinline)) void dispatch(void) { if (G & 32) fast(); else slow(); }
__attribute__((noinline)) int sel(int c, int x) { return c ? g1(x) : g2(x); }
__attribute__((noinline)) int sel3(int c, int x, int y) { if (c > 0) return h3(x, y, c); if (c < 0) return g1(y); return g2(x); }
__attribute__((noinline)) int one(int x) { return g1(x); }
__attribute__((noinline)) int swap2(int x, int y) { return h3(y, x, 0); }
__attribute__((noinline)) void vf(void) { fast(); }
__attribute__((noinline)) int const_arm(int c, int x) { return c ? g1(x) : 0; }
__attribute__((noinline)) long gl(long x) { CHECK(); return x * 13 - 5; }
__attribute__((noinline)) long arm7(int c, long v) { if (c) return sink7(v, v, v, v, v, v, 7); return gl(v); }
__attribute__((noinline)) long widen(int x) { return g1(x); }
__attribute__((noinline)) int mixed(int c, int x) { int r = g1(x); if (c) return g2(r); return r + 1; }
int main(void) {
    long acc = 0;
    for (int i = -2; i <= 2; i++) {
        G = i & 1 ? 32 : 0;
        dispatch(); vf();
        acc = acc * 31 + sel(i, i + 3) + sel3(i, i + 1, i + 2) + one(i) + swap2(i, i + 5)
            + const_arm(i & 1, i) + arm7(i & 1, i) + mixed(i & 1, i)
            + widen(i - 1) + widen(-100000 * (i + 3));
    }
    printf("%ld %d %d\n", acc, trace, misaligned);
    return misaligned != 0;
}
C
ref=""
for opt in -O1 -O2; do
    for sib in on off nct nlm; do
        case $sib in
            off) CCC_NO_SIBCALL=1 "$CCC" "$opt" "$tmp/arms_rt.c" -o "$tmp/arms_rt" ;;
            nct) CCC_PEEPHOLE_SKIP=cond_tail_call "$CCC" "$opt" "$tmp/arms_rt.c" -o "$tmp/arms_rt" ;;
            nlm) CCC_PEEPHOLE_SKIP=load_mask_test "$CCC" "$opt" "$tmp/arms_rt.c" -o "$tmp/arms_rt" ;;
            *) "$CCC" "$opt" "$tmp/arms_rt.c" -o "$tmp/arms_rt" ;;
        esac
        out=$("$tmp/arms_rt") || { echo "arms runtime $opt sibcalls=$sib failed: $out" >&2; exit 1; }
        [ -z "$ref" ] && ref=$out
        [ "$out" = "$ref" ] || { echo "arms runtime $opt sibcalls=$sib: '$out' != '$ref'" >&2; exit 1; }
    done
done
if "$gcc" --version 2>/dev/null | grep -c "16\.2" >/dev/null; then
    # The reference keeps every call 16-byte aligned, as lccc does. GCC's
    # -fipa-stack-alignment (on at -O2) may call a local callee it proved
    # alignment-free with %rsp = 8 mod 16, which `misaligned` counts (15 with
    # gcc 16.2.0 here: `widen`/`mixed` call `g1` without realigning). That is
    # legal IPA, not a parity property, and it varies between GCC builds.
    "$gcc" -O2 -fno-ipa-stack-alignment "$tmp/arms_rt.c" -o "$tmp/arms_rt_gcc"
    g=$("$tmp/arms_rt_gcc")
    [ "$g" = "$ref" ] || { echo "arms runtime differs from gcc-16.2: lccc '$ref' gcc '$g'" >&2; exit 1; }
fi
echo "PASS: branch-arm sibling calls (shapes, refusals, alignment, runtime parity: $ref)"

# --- Sibling calls through a pointer that is loaded --------------------------
# `icall` above jumps through a parameter, which is in a register when the
# function begins.  A target that is LOADED -- a member, a table entry, a
# global -- has a home in the frame, and the code generator parks it there
# before it moves it to %r10.  Nothing reads the home: the store and the frame
# around it are dead.  Both stayed, because the two passes that would take
# them (the never-read stores of `dead_code`, the dead leaf frame of
# `frame_compact`) read `jmpq *%r10` as a jump they could not follow:
#
#     subq $8, %rsp
#     movq (%rdi), %r10
#     movq %r10, 0(%rsp)
#     movl $1, %edi
#     addq $8, %rsp
#     jmpq *%r10
#
# GCC 16.2: `movq (%rdi), %rax; movl $1, %edi; jmp *%rax`.  The marker the
# code generator publishes behind a sibling call's jump says what it is, and
# each function below is now its load, its argument and its jump, with no
# mention of %rsp.  The kill switch brings back a call that returns, and the
# values are the same either way.
cat > "$tmp/loaded.c" <<'C'
struct ops { int (*fn)(int); };
int through_member(struct ops *o) { return o->fn(1); }
int through_table(int (**tab)(int), int i) { return tab[i](3); }
extern int (*gfp)(int);
int through_global(void) { return gfp(4); }
C
"$CCC" -O2 -S "$tmp/loaded.c" -o "$tmp/loaded.s"
CCC_NO_SIBCALL=1 "$CCC" -O2 -S "$tmp/loaded.c" -o "$tmp/loaded_ctl.s"
for spec in 'through_member 3' 'through_table 4' 'through_global 3'; do
    set -- $spec
    b=$(body "$tmp/loaded.s" "$1")
    has "$b" '^[[:space:]]*jmpq\? \*' || { echo "$1: no jump through the loaded target:" >&2; echo "$b" >&2; exit 1; }
    lacks "$b" '^[[:space:]]*call' || { echo "$1: tail still calls" >&2; exit 1; }
    lacks "$b" '^[[:space:]]*ret$' || { echo "$1: tail still returns" >&2; exit 1; }
    lacks "$b" '%rsp' || { echo "$1: a frame, or the target parked in one, around a sibling call:" >&2; echo "$b" >&2; exit 1; }
    n=$(insns "$b" | grep -c .)
    [ "$n" -le "$2" ] || { echo "$1: $n instructions, at most $2 expected:" >&2; echo "$b" >&2; exit 1; }
    c=$(body "$tmp/loaded_ctl.s" "$1")
    has "$c" '^[[:space:]]*call' || { echo "$1 (control): kill switch lost the call" >&2; exit 1; }
    has "$c" '^[[:space:]]*ret$' || { echo "$1 (control): kill switch lost the return" >&2; exit 1; }
done
cat > "$tmp/loaded_rt.c" <<'C'
#include <stdio.h>
struct ops { int (*fn)(int); };
__attribute__((noinline)) int through_member(struct ops *o) { return o->fn(1); }
__attribute__((noinline)) int through_table(int (**tab)(int), int i) { return tab[i](3); }
int (*gfp)(int);
__attribute__((noinline)) int through_global(void) { return gfp(4); }
static int twice(int x) { return 2 * x; }
static int plus7(int x) { return x + 7; }
int main(void) {
    struct ops o = { twice };
    int (*tab[2])(int) = { twice, plus7 };
    gfp = plus7;
    int a = through_member(&o), b = through_table(tab, 1), c = through_global();
    o.fn = plus7;
    gfp = twice;
    printf("%d %d %d %d %d %d\n", a, b, c, through_member(&o), through_table(tab, 0), through_global());
    return 0;
}
C
for sib in on off; do
    for opt in -O1 -O2 -O3 -Os; do
        if [ "$sib" = on ]; then "$CCC" $opt "$tmp/loaded_rt.c" -o "$tmp/loaded_rt"
        else CCC_NO_SIBCALL=1 "$CCC" $opt "$tmp/loaded_rt.c" -o "$tmp/loaded_rt"; fi
        out=$("$tmp/loaded_rt")
        [ "$out" = "2 10 11 8 6 8" ] || { echo "loaded targets $opt sibcalls=$sib: '$out'" >&2; exit 1; }
    done
done
echo "PASS: sibling calls through a loaded target keep neither the target nor a frame"

# --- Locals: an access does not hold the frame, an escaped address does ------
# The tail callee runs on the stack that held this function's locals, so the
# conversion needs "no local's address can still be held by anybody".  It used
# to ask for "no local is used", which refused a function for reading its own
# vector parameter (`return g(a, b);` kept `subq; call; addq; ret`).  The
# positive half pins locals that are loaded and stored through -- a volatile,
# an array indexed by a variable, vectors that only travel to the callee; the
# negative half pins, AS refusals, every way an address leaves: a call
# argument, an address derived by indexing, a store to a global.
cat > "$tmp/locals.c" <<'C'
#include <stdio.h>
typedef float v4 __attribute__((vector_size(16)));
__attribute__((noinline)) int g6(int a,int b,int c,int d,int e,int f)
{ return a+b+c+d+e+f; }
__attribute__((noinline)) int gp(volatile int *p) { return p[0] * 3; }
__attribute__((noinline)) v4 gv(v4 a, v4 b) { return a * 2.0f - b; }
int *leak;

int vol_local(int x) { volatile int v = x; return g6(v, 1, 2, 3, 4, 5); }
int arr_local(int x, int i)
{ int t[4]; t[0] = x; t[1] = x + 1; t[2] = x + 2; t[3] = x + 3; return g6(t[i & 3], 0, 0, 0, 0, 0); }
v4 vec_pass(v4 a, v4 b) { return gv(a, b); }
v4 vec_swap(v4 a, v4 b) { return gv(b, a); }
v4 vec_sum(v4 a, v4 b) { return gv(a + b, b); }
v4 vec_chain(v4 a, v4 b) { return gv(gv(a, b), b); }

int esc_arg(int x) { volatile int t = x; return gp(&t); }
int esc_gep(int x) { volatile int t[2]; t[0] = x; t[1] = x + 1; return gp(&t[1]); }
int esc_global(int x) { volatile int t = x; leak = (int *)&t; return g6(x, 0, 0, 0, 0, 0); }

int main(void)
{
    v4 a = {1, 2, 3, 4}, b = {10, 20, 30, 40};
    v4 r1 = vec_pass(a, b), r2 = vec_swap(a, b), r3 = vec_sum(a, b), r4 = vec_chain(a, b);
    printf("%d %d %d %d %d\n", vol_local(7), arr_local(5, 2), esc_arg(9), esc_gep(4), esc_global(6));
    printf("%g %g %g %g | %g %g %g %g | %g %g %g %g | %g %g %g %g\n",
           r1[0], r1[1], r1[2], r1[3], r2[0], r2[1], r2[2], r2[3],
           r3[0], r3[1], r3[2], r3[3], r4[0], r4[1], r4[2], r4[3]);
    return 0;
}
C
"$CCC" -O2 -S "$tmp/locals.c" -o "$tmp/locals.s"
for fn in vol_local arr_local vec_pass vec_swap vec_sum vec_chain; do
    b=$(body "$tmp/locals.s" "$fn")
    case "$fn" in
        vol_local|arr_local) want='jmp g6' ;;
        *) want='jmp gv' ;;
    esac
    has "$b" "^[[:space:]]*$want" || { echo "$fn: a local that is only accessed kept the frame:" >&2; echo "$b" >&2; exit 1; }
    lacks "$b" '^[[:space:]]*ret$' || { echo "$fn: tail still rets" >&2; exit 1; }
done
# The inner call of `vec_chain` is a real call; the outer one is the jump.
b=$(body "$tmp/locals.s" vec_chain)
[ "$(grep -c '^[[:space:]]*call ' <<<"$b")" = 1 ] || { echo "vec_chain: expected exactly one call:" >&2; echo "$b" >&2; exit 1; }
for fn in vec_pass vec_swap vec_sum; do
    b=$(body "$tmp/locals.s" "$fn")
    lacks "$b" '^[[:space:]]*call ' || { echo "$fn: tail still calls" >&2; exit 1; }
    # A vector that only travels to the callee never touches the stack.
    lacks "$b" '(%rsp)' || { echo "$fn: a forwarded vector went through memory:" >&2; echo "$b" >&2; exit 1; }
done
for fn in esc_arg esc_gep esc_global; do
    b=$(body "$tmp/locals.s" "$fn")
    has "$b" '^[[:space:]]*call ' || { echo "$fn: an escaped local did not hold the frame:" >&2; echo "$b" >&2; exit 1; }
    has "$b" '^[[:space:]]*ret$' || { echo "$fn: refusal lost its ret" >&2; exit 1; }
done
# Runtime: every level, conversion on and off, against the same values.
for opt in -O1 -O2 -O3; do
    "$CCC" $opt "$tmp/locals.c" -o "$tmp/locals_on"
    CCC_NO_SIBCALL=1 "$CCC" $opt "$tmp/locals.c" -o "$tmp/locals_off"
    on=$("$tmp/locals_on"); off=$("$tmp/locals_off")
    [ "$on" = "$off" ] || { echo "locals $opt: conversion changed the output:" >&2; echo "on : $on" >&2; echo "off: $off" >&2; exit 1; }
    want='22 7 27 15 6
-8 -16 -24 -32 | 19 38 57 76 | 12 24 36 48 | -26 -52 -78 -104'
    [ "$on" = "$want" ] || { echo "locals $opt: unexpected values:" >&2; echo "$on" >&2; exit 1; }
done
# GCC 16.2 is the yardstick for the vector shapes: no function may need more
# instructions than it does (`vec_pass` is one `jmp`, `vec_sum` is `addps` and
# a `jmp`, `vec_chain` saves `b` across the inner call and jumps to the outer).
count_insns() { # $1 asm, $2 label
    body "$1" "$2" | grep -c '^[[:space:]]\+[a-z]' || true
}
if "$gcc" --version 2>/dev/null | grep -c "16\.2" >/dev/null; then
    "$gcc" -O2 -S "$tmp/locals.c" -o "$tmp/locals_gcc.s"
    for fn in vec_pass vec_swap vec_sum vec_chain vol_local; do
        ours=$(count_insns "$tmp/locals.s" "$fn")
        theirs=$(count_insns "$tmp/locals_gcc.s" "$fn")
        [ "$ours" -le "$theirs" ] || {
            echo "$fn: $ours instructions, gcc-16.2 needs $theirs:" >&2
            body "$tmp/locals.s" "$fn" >&2
            exit 1
        }
    done
    echo "PASS: locals that are only accessed do not hold the frame (within gcc-16.2's instruction counts)"
else
    echo "PASS: locals that are only accessed do not hold the frame (gcc-16.2 not on PATH: counts not compared)"
fi

# --- Vectors round a loop, through a join, and at 256 bits -------------------
# Three more ways a vector reaches a call, each of which used to go through
# the stack:
#   * a loop-carried accumulator (`a = g(a, b)`): the result was stored,
#     read back as two integers, written to `a` as two integers and loaded
#     as a vector for the next round;
#   * the join of two call results (`c ? g(a, b) : g(b, a)`): each arm ends
#     in the call, so each arm is a sibling call;
#   * a `%ymm0`-returning callee: the IR hands such a call a result buffer
#     that no ABI passes, so `return h(a, b);` stored `%ymm0` to the buffer
#     and loaded it back instead of jumping.
cat > "$tmp/vec2.c" <<'C'
#include <stdio.h>
typedef float v4 __attribute__((vector_size(16)));
typedef float v8 __attribute__((vector_size(32)));
__attribute__((noinline)) v4 gv(v4 a, v4 b) { return a * 2.0f - b; }
__attribute__((noinline)) v8 gv8(v8 a, v8 b) { return a * 2.0f - b; }
v4 vec_loop(v4 a, v4 b, int n) { for (int i = 0; i < n; i++) a = gv(a, b); return a; }
v4 vec_tern(v4 a, v4 b, int c) { return c ? gv(a, b) : gv(b, a); }
v8 vec8_pass(v8 a, v8 b) { return gv8(a, b); }
v8 vec8_swap(v8 a, v8 b) { return gv8(b, a); }
v8 vec8_sum(v8 a, v8 b) { return gv8(a + b, b); }
v8 vec8_chain(v8 a, v8 b) { return gv8(gv8(a, b), b); }
static void p4(v4 r) { printf("%g %g %g %g\n", r[0], r[1], r[2], r[3]); }
static void p8(v8 r)
{ printf("%g %g %g %g %g %g %g %g\n", r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7]); }
int main(void)
{
    v4 a = {1, 2, 3, 4}, b = {10, 20, 30, 40};
    v8 a8 = {1, 2, 3, 4, 5, 6, 7, 8}, b8 = {10, 20, 30, 40, 50, 60, 70, 80};
    p4(vec_loop(a, b, 3)); p4(vec_loop(a, b, 0));
    p4(vec_tern(a, b, 1)); p4(vec_tern(a, b, 0));
    p8(vec8_pass(a8, b8)); p8(vec8_swap(a8, b8)); p8(vec8_sum(a8, b8)); p8(vec8_chain(a8, b8));
    return 0;
}
C
"$CCC" -O2 -mavx2 -S "$tmp/vec2.c" -o "$tmp/vec2.s"
b=$(body "$tmp/vec2.s" vec_loop)
[ "$(grep -c '^[[:space:]]*call ' <<<"$b")" = 1 ] || { echo "vec_loop: expected exactly one call:" >&2; echo "$b" >&2; exit 1; }
lacks "$b" '^[[:space:]]*movq .*(%rsp), %r[a-d]x$' || { echo "vec_loop: the accumulator travels as two integers:" >&2; echo "$b" >&2; exit 1; }
b=$(body "$tmp/vec2.s" vec_tern)
[ "$(grep -c '^[[:space:]]*jmp gv' <<<"$b")" = 2 ] || { echo "vec_tern: both arms must be sibling calls:" >&2; echo "$b" >&2; exit 1; }
lacks "$b" '^[[:space:]]*call ' || { echo "vec_tern: an arm still calls" >&2; exit 1; }
lacks "$b" '(%rsp)' || { echo "vec_tern: a forwarded vector went through memory:" >&2; echo "$b" >&2; exit 1; }
for fn in vec8_pass vec8_swap vec8_sum; do
    b=$(body "$tmp/vec2.s" "$fn")
    has "$b" '^[[:space:]]*jmp gv8' || { echo "$fn: a %ymm0-returning callee was not jumped to:" >&2; echo "$b" >&2; exit 1; }
    lacks "$b" '^[[:space:]]*call ' || { echo "$fn: tail still calls" >&2; exit 1; }
    lacks "$b" '^[[:space:]]*ret$' || { echo "$fn: tail still rets" >&2; exit 1; }
    lacks "$b" '(%rsp)' || { echo "$fn: a forwarded 256-bit vector went through memory:" >&2; echo "$b" >&2; exit 1; }
done
b=$(body "$tmp/vec2.s" vec8_chain)
[ "$(grep -c '^[[:space:]]*call ' <<<"$b")" = 1 ] || { echo "vec8_chain: expected exactly one call:" >&2; echo "$b" >&2; exit 1; }
has "$b" '^[[:space:]]*jmp gv8' || { echo "vec8_chain: the outer call is not a sibling call:" >&2; echo "$b" >&2; exit 1; }
want='-62 -124 -186 -248
1 2 3 4
-8 -16 -24 -32
19 38 57 76
-8 -16 -24 -32 -40 -48 -56 -64
19 38 57 76 95 114 133 152
12 24 36 48 60 72 84 96
-26 -52 -78 -104 -130 -156 -182 -208'
for opt in -O1 -O2 -O3; do
    "$CCC" $opt -mavx2 "$tmp/vec2.c" -o "$tmp/vec2_on"
    CCC_NO_SIBCALL=1 "$CCC" $opt -mavx2 "$tmp/vec2.c" -o "$tmp/vec2_off"
    on=$("$tmp/vec2_on"); off=$("$tmp/vec2_off")
    [ "$on" = "$off" ] || { echo "vec2 $opt: conversion changed the output:" >&2; echo "on : $on" >&2; echo "off: $off" >&2; exit 1; }
    [ "$on" = "$want" ] || { echo "vec2 $opt: unexpected values:" >&2; echo "$on" >&2; exit 1; }
done
if "$gcc" --version 2>/dev/null | grep -c "16\.2" >/dev/null; then
    "$gcc" -O2 -mavx2 -S "$tmp/vec2.c" -o "$tmp/vec2_gcc.s"
    for fn in vec8_pass vec8_swap vec8_sum vec8_chain; do
        ours=$(count_insns "$tmp/vec2.s" "$fn")
        theirs=$(count_insns "$tmp/vec2_gcc.s" "$fn")
        [ "$ours" -le "$theirs" ] || {
            echo "$fn: $ours instructions, gcc-16.2 needs $theirs:" >&2
            body "$tmp/vec2.s" "$fn" >&2
            exit 1
        }
    done
    echo "PASS: vectors round a loop, through a join and at 256 bits (within gcc-16.2's instruction counts)"
else
    echo "PASS: vectors round a loop, through a join and at 256 bits (gcc-16.2 not on PATH: counts not compared)"
fi

# --- A vector parameter that outlives a call, and the state it arrives in ----
# Every vector register is call-clobbered, so a vector parameter that is read
# after a call lives in memory.  The prologue stores the incoming register
# once, into the one slot that is both the parameter object and the value's
# home; it used to store it to the object and then copy the object into a
# second slot (`movups %xmm0, O; movdqu O, %xmm0; movups %xmm0, H`).
#
# A `%ymm` parameter also arrives with the upper halves in use.  A callee that
# is handed no `%ymm` argument may be legacy SSE code, and it must not run in
# that state: on the Ice Lake build host a scalar `mulsd` loop entered with a
# dirty upper half ran 6.98 times slower.  So `vzeroupper` stands in front of
# every call and sibling call that passes no wide vector, whether the
# function writes a `%ymm` itself or only received one, and in front of the
# return of a function that passed one on.  A function that only reads what
# it was given and returns hands the state back as it found it.
cat > "$tmp/vparam.c" <<'C'
typedef float v4 __attribute__((vector_size(16)));
typedef float v8 __attribute__((vector_size(32)));
void sink(void);
void take8(v8 *, v8);
v4 keep2(v4 a, v4 b) { sink(); return a + b; }
v8 keep8(v8 a, v8 b) { sink(); return a + b; }
v4 keep_web(v4 a, int n) { sink(); v4 s = a; do { s += s; sink(); } while (--n > 0); return s; }
int unread8(v8 a, int x) { sink(); return x + 1; }
void store8_tail(v8 a, v8 *p) { *p = a; sink(); }
void store8(v8 *p, v8 a) { *p = a; }
int pass8_ret(v8 *p, v8 *q) { take8(p, *q); return 1; }
void pass8_tail(v8 *p, v8 *q) { take8(p, *q); }
void pass8_then_tail(v8 *p, v8 *q) { take8(p, *q); sink(); }
C
"$CCC" -O2 -mavx2 -S "$tmp/vparam.c" -o "$tmp/vparam.s"
"$CCC" -O2 -S "$tmp/vparam.c" -o "$tmp/vparam_sse.s" 2>/dev/null
frame_bytes() { # $1 asm, $2 label: the bytes `subq` takes from %rsp
    body "$1" "$2" | sed -n 's/^[[:space:]]*subq \$\([0-9]*\), %rsp$/\1/p' | sed -n '1p'
}
stack_stores() { # $1 asm, $2 label: vector stores into the frame
    body "$1" "$2" | grep -cE '^[[:space:]]*v?mov(ups|dqu|aps|dqa) %[xy]mm[0-9]+, [0-9]*\(%rsp\)' || true
}
# before_line TEXT A B: the first line matching A comes before the first matching B.
before_line() {
    local a b
    a=$(grep -n -m1 -e "$2" <<<"$1" | cut -d: -f1)
    b=$(grep -n -m1 -e "$3" <<<"$1" | cut -d: -f1)
    [ -n "$a" ] && [ -n "$b" ] && [ "$a" -lt "$b" ]
}
# keep2: two parameters, two stores.  (The sum is the function's result and
# the dead-store pass retires its own store.)
for asm in vparam vparam_sse; do
    b=$(body "$tmp/$asm.s" keep2)
    [ "$(stack_stores "$tmp/$asm.s" keep2)" -eq 2 ] || {
        echo "keep2 ($asm): a parameter is stored more than once:" >&2; echo "$b" >&2; exit 1; }
    [ "$(frame_bytes "$tmp/$asm.s" keep2)" -le 56 ] || {
        echo "keep2 ($asm): frame larger than 56 bytes:" >&2; echo "$b" >&2; exit 1; }
done
b=$(body "$tmp/vparam.s" keep8)
[ "$(stack_stores "$tmp/vparam.s" keep8)" -eq 2 ] || {
    echo "keep8: a parameter is stored more than once:" >&2; echo "$b" >&2; exit 1; }
[ "$(frame_bytes "$tmp/vparam.s" keep8)" -le 104 ] || {
    echo "keep8: frame larger than 104 bytes:" >&2; echo "$b" >&2; exit 1; }
before_line "$b" '^[[:space:]]*vzeroupper$' '^[[:space:]]*call sink' || {
    echo "keep8: sink() is entered with dirty upper halves:" >&2; echo "$b" >&2; exit 1; }
# keep_web: the parameter joins the accumulator's copy web after a call.  The
# prologue stores it where the web lives; the loop then reads and writes that
# one slot.
b=$(body "$tmp/vparam.s" keep_web)
entry=$(sed '/call sink/q' <<<"$b")
[ "$(grep -cE '^[[:space:]]*v?mov(ups|dqu|aps|dqa) %xmm0, [0-9]*\(%rsp\)' <<<"$entry")" -eq 1 ] || {
    echo "keep_web: the parameter is not stored exactly once before the first call:" >&2
    echo "$b" >&2; exit 1; }
lacks "$entry" '(%rsp), %xmm' || {
    echo "keep_web: the parameter is read back before the first call:" >&2; echo "$b" >&2; exit 1; }
# unread8: the `%ymm0` argument is never read, and the state it arrived in is
# still cleaned for sink(); after sink() there is nothing left to clean.
b=$(body "$tmp/vparam.s" unread8)
before_line "$b" '^[[:space:]]*vzeroupper$' '^[[:space:]]*call sink' || {
    echo "unread8: sink() is entered with dirty upper halves:" >&2; echo "$b" >&2; exit 1; }
# store8_tail: the sibling call is a call.
b=$(body "$tmp/vparam.s" store8_tail)
before_line "$b" '^[[:space:]]*vzeroupper$' '^[[:space:]]*jmp sink' || {
    echo "store8_tail: the tail callee is entered with dirty upper halves:" >&2
    echo "$b" >&2; exit 1; }
# store8: reads what it was given and returns -- nothing to clean (GCC 16.2
# agrees; the caller that made the state owns it).
b=$(body "$tmp/vparam.s" store8)
lacks "$b" 'vzeroupper' || { echo "store8: cleans a state it did not make" >&2; exit 1; }
# pass8_ret: this function loaded `%ymm0` itself and take8() need not clean.
b=$(body "$tmp/vparam.s" pass8_ret)
lacks "$(sed '/call take8/q' <<<"$b")" 'vzeroupper' || {
    echo "pass8_ret: vzeroupper destroys the argument:" >&2; echo "$b" >&2; exit 1; }
before_line "$(sed '1,/call take8/d' <<<"$b")" '^[[:space:]]*vzeroupper$' '^[[:space:]]*ret$' || {
    echo "pass8_ret: returns with dirty upper halves:" >&2; echo "$b" >&2; exit 1; }
# pass8_tail: the argument travels in `%ymm0` through the jump.
b=$(body "$tmp/vparam.s" pass8_tail)
has "$b" '^[[:space:]]*jmp take8' || { echo "pass8_tail: not a sibling call:" >&2; echo "$b" >&2; exit 1; }
lacks "$b" 'vzeroupper' || { echo "pass8_tail: vzeroupper destroys the argument:" >&2; echo "$b" >&2; exit 1; }
# pass8_then_tail: clean between the callee that took the vector and the one
# that takes none.
b=$(body "$tmp/vparam.s" pass8_then_tail)
before_line "$(sed '1,/call take8/d' <<<"$b")" '^[[:space:]]*vzeroupper$' '^[[:space:]]*jmp sink' || {
    echo "pass8_then_tail: sink() is entered with dirty upper halves:" >&2; echo "$b" >&2; exit 1; }
echo "PASS: a vector parameter that outlives a call is stored once, and no callee inherits dirty upper halves"

# --- A vector inside an aggregate, and through a function pointer ------------
# `struct W { __m128 v; }` has the SysV classes [Sse, SseUp]: a function that
# returns it returns in `%xmm0`, exactly like one that returns the bare vector.
# Three places asked for the C type instead of the classes:
#
#   * the call was only marked as returning a vector when its C result type
#     was one, and never when it was made through a pointer, so `return gw(a);`
#     homed `%xmm0`, read the home back in two halves and rebuilt the vector
#     (eleven instructions and a 72-byte frame for a `jmp`);
#   * `*p = gw(a);` wrote the result as two 8-byte halves through `%rax`
#     (twelve instructions; the next 16-byte load of `*p` cannot be forwarded
#     from two stores);
#   * `a = gw(a);` in a loop kept the object in memory for the address of its
#     high half, which nothing read any more.
#
# A union of the vector with two integers is [Integer, Integer] and travels in
# `%rax:%rdx`; `return gu(a);` took the pair apart and put it together again.
cat > "$tmp/wrapped.c" <<'C'
#include <stdio.h>
typedef float v4 __attribute__((vector_size(16)));
struct W { v4 v; };
union U { v4 v; long long q[2]; };
__attribute__((noinline)) struct W gw(struct W a) { a.v = a.v * 2.0f + 1.0f; return a; }
__attribute__((noinline)) v4 gv(v4 a) { return a - 0.5f; }
__attribute__((noinline)) union U gu(union U a) { a.q[0] += 1; a.q[1] ^= 5; return a; }

struct W wrap_tail(struct W a) { return gw(a); }
struct W wrap_copy(struct W a) { struct W t = gw(a); return t; }
struct W wrap_chain(struct W a) { return gw(gw(a)); }
v4 wrap_add(struct W a) { return gw(a).v + a.v; }
void wrap_store(struct W *p, struct W a) { *p = gw(a); }
struct W wrap_loop(struct W a, int n) { for (int i = 0; i < n; i++) a = gw(a); return a; }
v4 ptr_tail(v4 (*f)(v4), v4 a) { return f(a); }
struct W wrap_ptr_tail(struct W (*f)(struct W), struct W a) { return f(a); }
v4 ptr_add(v4 (*f)(v4), v4 a) { return f(a) + a; }
union U union_tail(union U a) { return gu(a); }

static void p4(v4 r) { printf("%g %g %g %g\n", r[0], r[1], r[2], r[3]); }
int main(void)
{
    struct W a = {{1, 2, 3, 4}}, out = {{0}};
    p4(wrap_tail(a).v); p4(wrap_copy(a).v); p4(wrap_chain(a).v); p4(wrap_add(a));
    wrap_store(&out, a); p4(out.v);
    p4(wrap_loop(a, 0).v); p4(wrap_loop(a, 3).v);
    p4(ptr_tail(gv, a.v)); p4(wrap_ptr_tail(gw, a).v); p4(ptr_add(gv, a.v));
    union U u; u.q[0] = 41; u.q[1] = 0x70;
    u = union_tail(u);
    printf("%lld %lld\n", u.q[0], u.q[1]);
    return 0;
}
C
"$CCC" -O2 -S "$tmp/wrapped.c" -o "$tmp/wrapped.s"
for fn in wrap_tail wrap_copy; do
    b=$(body "$tmp/wrapped.s" "$fn")
    has "$b" '^[[:space:]]*jmp gw' || { echo "$fn: a vector returned in a struct was not jumped to:" >&2; echo "$b" >&2; exit 1; }
    lacks "$b" '(%rsp)' || { echo "$fn: a vector returned in a struct went through memory:" >&2; echo "$b" >&2; exit 1; }
done
for fn in ptr_tail wrap_ptr_tail; do
    b=$(body "$tmp/wrapped.s" "$fn")
    has "$b" '^[[:space:]]*jmpq\? \*%' || { echo "$fn: a vector returned through a pointer was not jumped to:" >&2; echo "$b" >&2; exit 1; }
    lacks "$b" '(%rsp)' || { echo "$fn: a vector returned through a pointer went through memory:" >&2; echo "$b" >&2; exit 1; }
done
b=$(body "$tmp/wrapped.s" wrap_chain)
has "$b" '^[[:space:]]*jmp gw' || { echo "wrap_chain: the outer call is not the jump:" >&2; echo "$b" >&2; exit 1; }
lacks "$b" '(%rsp)' || { echo "wrap_chain: the inner result went through memory:" >&2; echo "$b" >&2; exit 1; }
# One 16-byte store of `%xmm0` through the pointer, and no general register
# carries half a vector anywhere.
b=$(body "$tmp/wrapped.s" wrap_store)
[ "$(grep -cE '^[[:space:]]*v?mov(ups|dqu|aps|dqa) %xmm0, \(%r[a-z0-9]+\)' <<<"$b")" -eq 1 ] || {
    echo "wrap_store: the result is not stored as the one vector it is:" >&2; echo "$b" >&2; exit 1; }
lacks "$b" '(%rsp)' || { echo "wrap_store: the result went through the frame:" >&2; echo "$b" >&2; exit 1; }
for fn in wrap_add wrap_loop ptr_add; do
    b=$(body "$tmp/wrapped.s" "$fn")
    lacks "$b" '^[[:space:]]*movq [0-9]*(%rsp), %r' || {
        echo "$fn: half a vector was read into a general register:" >&2; echo "$b" >&2; exit 1; }
done
# The accumulator of the loop is a register across the back edge.
b=$(sed -n '/^wrap_loop:/,/^\.size/p' "$tmp/wrapped.s" | sed -n '/^\.LBB[0-9]*:/,$p')
lacks "$(sed -n '1,/^[[:space:]]*j[a-z]* \.LBB/p' <<<"$b")" '(%rsp)' || {
    echo "wrap_loop: the accumulator lives in memory round the loop:" >&2; body "$tmp/wrapped.s" wrap_loop >&2; exit 1; }
# The pair comes back in `%rax:%rdx` and leaves in them: nothing rebuilds it.
b=$(body "$tmp/wrapped.s" union_tail)
lacks "$b" '^[[:space:]]*\(or\|xor\|shl\|shr\)' || {
    echo "union_tail: a two-register result was taken apart and rebuilt:" >&2; echo "$b" >&2; exit 1; }
for opt in -O0 -O1 -O2 -O3 "-O2 -mavx2"; do
    # shellcheck disable=SC2086
    "$CCC" $opt "$tmp/wrapped.c" -o "$tmp/wrapped_on"
    # shellcheck disable=SC2086
    CCC_NO_SIBCALL=1 "$CCC" $opt "$tmp/wrapped.c" -o "$tmp/wrapped_off"
    on=$("$tmp/wrapped_on"); off=$("$tmp/wrapped_off")
    [ "$on" = "$off" ] || { echo "wrapped $opt: conversion changed the output:" >&2; echo "on : $on" >&2; echo "off: $off" >&2; exit 1; }
    want='3 5 7 9
3 5 7 9
7 11 15 19
4 7 10 13
3 5 7 9
1 2 3 4
15 23 31 39
0.5 1.5 2.5 3.5
3 5 7 9
1.5 3.5 5.5 7.5
42 117'
    [ "$on" = "$want" ] || { echo "wrapped $opt: unexpected values:" >&2; echo "$on" >&2; exit 1; }
done
if "$gcc" --version 2>/dev/null | grep -c "16\.2" >/dev/null; then
    "$gcc" -O2 -S "$tmp/wrapped.c" -o "$tmp/wrapped_gcc.s"
    # Within GCC 16.2's count; `ptr_tail` and `wrap_ptr_tail` move the target
    # to the scratch register the jump goes through, one instruction more.
    for fn in wrap_tail wrap_copy wrap_chain; do
        ours=$(count_insns "$tmp/wrapped.s" "$fn")
        theirs=$(count_insns "$tmp/wrapped_gcc.s" "$fn")
        [ "$ours" -le "$theirs" ] || {
            echo "$fn: $ours instructions, gcc-16.2 needs $theirs:" >&2
            body "$tmp/wrapped.s" "$fn" >&2
            exit 1
        }
    done
    for fn in ptr_tail wrap_ptr_tail wrap_store; do
        ours=$(count_insns "$tmp/wrapped.s" "$fn")
        theirs=$(count_insns "$tmp/wrapped_gcc.s" "$fn")
        [ "$ours" -le $((theirs + 1)) ] || {
            echo "$fn: $ours instructions, gcc-16.2 needs $theirs:" >&2
            body "$tmp/wrapped.s" "$fn" >&2
            exit 1
        }
    done
    echo "PASS: a vector in an aggregate or behind a function pointer is the %xmm0 it is (within gcc-16.2's instruction counts)"
else
    echo "PASS: a vector in an aggregate or behind a function pointer is the %xmm0 it is (gcc-16.2 not on PATH: counts not compared)"
fi

# The shared driver computes hints on every target.  i686 implements no
# conversion and must not grow a silent partial tail-call path: its code is
# identical with and without the kill switch.  AArch64 and RISC-V convert
# like x86-64 (`b target` / `tail target`, frameless), including the branch
# arms `ret_dup` hands a return of their own -- Clang 23.1.5's `cbz w0, .L;
# mov w0, w1; b target; .L: mov w0, w1; b other` and `beqz a0, .L; mv a0,
# a1; tail target; .L: mv a0, a1; tail other` -- while CCC_NO_SIBCALL=1
# restores ordinary calls that return.
cat > "$tmp/cross.c" <<'C'
extern int target(int), other(int), targetp(volatile int *);
int forward(int x) { return target(x); }
int arms(int c, int x) { return c ? target(x) : other(x); }
int local(int x) { volatile int v = x; return target(v); }
int escaped(int x) { volatile int v = x; return targetp(&v); }
C
bindir=$(dirname "$CCC")
for target_cc in lccc-i686 lccc-arm lccc-riscv; do
    [ -x "$bindir/$target_cc" ] || {
        echo "missing cross-target compiler: $bindir/$target_cc" >&2
        exit 1
    }
    "$bindir/$target_cc" -O2 -S "$tmp/cross.c" -o "$tmp/$target_cc.on.s"
    CCC_NO_SIBCALL=1 "$bindir/$target_cc" -O2 -S "$tmp/cross.c" -o "$tmp/$target_cc.off.s"
    "$bindir/$target_cc" -O2 -fno-optimize-sibling-calls -S "$tmp/cross.c" \
        -o "$tmp/$target_cc.opt.s"
    # One behaviour, two spellings: the user-facing option must withdraw
    # exactly what the kill switch withdraws on every target -- including
    # i686, where the honest answer is that neither changes anything.
    cmp -s "$tmp/$target_cc.off.s" "$tmp/$target_cc.opt.s" || {
        echo "$target_cc: -fno-optimize-sibling-calls disagrees with CCC_NO_SIBCALL=1" >&2
        diff -u "$tmp/$target_cc.off.s" "$tmp/$target_cc.opt.s" >&2
        exit 1
    }
    case $target_cc in
        lccc-i686)
            cmp -s "$tmp/$target_cc.on.s" "$tmp/$target_cc.off.s" || {
                echo "$target_cc: unsupported sibling-call path changed target assembly" >&2
                diff -u "$tmp/$target_cc.off.s" "$tmp/$target_cc.on.s" >&2
                exit 1
            }
            echo "PASS: $target_cc leaves sibling-call lowering disabled"
            continue ;;
        lccc-arm) jump='b'; call='bl'; ret='ret' ;;
        lccc-riscv) jump='tail'; call='call'; ret='ret' ;;
    esac
    for fn in forward arms local; do
        b=$(body "$tmp/$target_cc.on.s" "$fn")
        has "$b" "^[[:space:]]*$jump target\$" || {
            echo "$target_cc $fn: missing '$jump target':" >&2; echo "$b" >&2; exit 1; }
        lacks "$b" "^[[:space:]]*$call " || { echo "$target_cc $fn: tail still calls" >&2; exit 1; }
        lacks "$b" "^[[:space:]]*$ret\$" || { echo "$target_cc $fn: tail still returns" >&2; exit 1; }
        c=$(body "$tmp/$target_cc.off.s" "$fn")
        has "$c" "^[[:space:]]*$call target" || {
            echo "$target_cc $fn (control): kill switch lost the call" >&2; echo "$c" >&2; exit 1; }
        has "$c" "^[[:space:]]*$ret\$" || {
            echo "$target_cc $fn (control): kill switch lost the return" >&2; exit 1; }
    done
    b=$(body "$tmp/$target_cc.on.s" arms)
    has "$b" "^[[:space:]]*$jump other\$" || {
        echo "$target_cc arms: the second arm is not a sibling call:" >&2; echo "$b" >&2; exit 1; }
    # The callee holds the address of `v`: the frame stays until it returns.
    b=$(body "$tmp/$target_cc.on.s" escaped)
    has "$b" "^[[:space:]]*$call targetp" || {
        echo "$target_cc escaped: a local whose address the callee holds lost its frame:" >&2; echo "$b" >&2; exit 1; }
    has "$b" "^[[:space:]]*$ret\$" || { echo "$target_cc escaped: refusal lost its return" >&2; exit 1; }
    echo "PASS: $target_cc converts straight-line and branch-arm sibling calls"
done

echo "sibcall-shapes gate OK"
