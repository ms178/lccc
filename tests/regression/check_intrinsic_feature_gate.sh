#!/usr/bin/env bash
# AUD-CPU-3: an intrinsic whose instruction-set extension the invocation does
# not permit must be diagnosed, and the same invocation must still emit the
# instruction when it DOES permit it.
#
# Before the fix `-march=x86-64` (SSE2 only) compiled `_mm_crc32_u8` to
# `crc32b` and `_mm_aesenc_si128` to `aesenc`: instructions the declared target
# does not have, i.e. a SIGILL on exactly the hardware the user said to assume,
# with no diagnostic at any stage.  GCC and Clang reject that same source
# ("target specific option mismatch" / "requires target feature"), so the
# verdicts below are checked against GCC wherever GCC has the intrinsic --
# the gate cannot pass by rejecting more than the oracle does.
set -euo pipefail
trap 'status=$?; printf "FAIL: %s:%d command failed (status %d): %s\n" "${BASH_SOURCE[0]}" "$LINENO" "$status" "$BASH_COMMAND" >&2; exit "$status"' ERR

repo=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
ccc=${CCC:-$repo/target/fastbuild/lccc}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

[ -x "$ccc" ] || { echo "SKIP: $ccc not built" >&2; exit 0; }

fail() { echo "FAIL: $*" >&2; exit 1; }

# 1. Raw-builtin contract: one source per family, rejected exactly when the
#    invocation lacks the extension and lowered when it has it.
cat >"$tmp/crc.c" <<'EOF'
unsigned crc_u8(unsigned c, unsigned char x) { return __builtin_ia32_crc32qi(c, x); }
EOF
cat >"$tmp/aes.c" <<'EOF'
typedef int v4si __attribute__((vector_size(16)));
v4si aes_enc(v4si a, v4si b) { return __builtin_ia32_aesenc128(a, b); }
EOF
cat >"$tmp/clmul.c" <<'EOF'
typedef int v4si __attribute__((vector_size(16)));
v4si clmul(v4si a, v4si b) { return __builtin_ia32_pclmulqdq128(a, b, 0); }
EOF

# The 256-bit AES/CLMUL forms.  They share the mnemonic with the 128-bit forms
# and are a DIFFERENT extension: `vaesenc %ymm1, %ymm0, %ymm0` came out of
# `-march=x86-64` before the fix below, i.e. a SIGILL on the hardware the user
# named.  Their permission is a conjunction -- 256-bit vector class AND the
# extension's own `-m` flag -- so the rejection cases below split along both
# halves, and both are oracle-checked against GCC further down.
cat >"$tmp/vaes256.c" <<'EOF'
typedef long long v4di __attribute__((vector_size(32)));
v4di aes_enc256(v4di a, v4di b) { return __builtin_ia32_aesenc256(a, b); }
EOF
cat >"$tmp/vpclmul256.c" <<'EOF'
typedef long long v4di __attribute__((vector_size(32)));
v4di clmul256(v4di a, v4di b) { return __builtin_ia32_vpclmulqdq256(a, b, 0); }
EOF

# verdict <source> <flags...>: print "accept" or "reject" for compiler $1
# verdict <compiler> <source> <flags...> -> accept | reject | host-gap
#
# The third answer exists because a failure only means "reject" when the
# compiler actually got as far as deciding. An image without the 32-bit libc
# headers cannot preprocess `<immintrin.h>` in `-m32` mode at all, and
# collapsing that into "reject" made this gate claim agreement it never
# measured (`ok: i686_ymm_int.c -m32 -mavx -mno-avx2 -> reject (gcc agrees)`)
# and then report a real divergence where there was only a header gap
# (`FAIL: i686_ymm_float.c with -m32 -mavx -mno-avx2: lccc accept, gcc
# reject`) -- measured on the campaign image, where `gcc-16 -m32` and the
# distro `gcc -m32` both stop at `bits/libc-header-start.h`. On a host with
# the multilib installed the third answer never occurs, so no cell goes
# unmeasured in CI.
verdict() {
    local cc=$1 src=$2
    shift 2
    local out rc
    set +e
    out=$("$cc" -O2 "$@" -c "$tmp/$src" -o /dev/null 2>&1)
    rc=$?
    set -e
    if [ "$rc" -eq 0 ]; then
        echo accept
    elif grep -q 'fatal error: .*: No such file or directory' <<<"$out"; then
        echo host-gap
    else
        echo reject
    fi
}

host_gaps=0

compare() {
    local src=$1
    shift
    local ours theirs
    ours=$(verdict "$ccc" "$src" "$@")
    theirs=$(verdict "$gcc_bin" "$src" "$@")
    if [ "$theirs" = host-gap ]; then
        # The oracle could not preprocess the probe, so it has no verdict to
        # compare against. Its own gap is not evidence about lccc.
        host_gaps=$((host_gaps + 1))
        echo "skip: $src $* -> lccc $ours; the oracle cannot preprocess this probe on this host"
        return 0
    fi
    # The mirror case is NOT a host gap in the image: the oracle compiled the
    # same probe, so lccc is the one that cannot find a header and that is a
    # real defect.
    [ "$ours" != host-gap ] ||
        fail "$src with $*: lccc cannot preprocess the probe although gcc can"
    [ "$ours" = "$theirs" ] ||
        fail "$src with $*: lccc $ours, gcc $theirs (the oracle is the tie-breaker)"
    echo "ok: $src $* -> $ours (gcc agrees)"
}

# reject <source> <flag-expected-in-message> <flags...>
reject() {
    local src=$1 want=$2
    shift 2
    local out rc asm=$tmp/reject-${src%.c}-$(echo "$@" | tr -c 'a-z0-9' '_').s
    rm -f "$asm"
    set +e
    out=$("$ccc" -O2 "$@" -S "$tmp/$src" -o "$asm" 2>&1)
    rc=$?
    set -e
    [ "$rc" -ne 0 ] || fail "$src compiled with $* (rc=0); the instruction needs an extension this target lacks"
    grep -q -- "$want" <<<"$out" ||
        { printf '%s\n' "$out" >&2; fail "$src: the diagnostic does not name $want"; }
    # An internal helper (__lccc_simd*) is the lowering of a public wrapper; the
    # user never wrote it, so no line of the diagnostic may name it: neither the
    # message nor the source snippet (render_snippet omits snippets whose line
    # carries an internal name). Every line is checked, not only `error:` lines.
    # `grep -c`, not `grep -q`: -q exits at the first match and would SIGPIPE
    # the first grep under pipefail.
    if [ "$(grep -c '__lccc_' <<<"$out")" -ne 0 ]; then
        printf '%s\n' "$out" >&2
        fail "$src: the diagnostic names an internal builtin"
    fi
    [ ! -s "$asm" ] || fail "$src: assembly was emitted despite the diagnostic"
}

# accept <source> <required-instruction> <flags...>
accept() {
    local src=$1 want=$2
    shift 2
    local asm=$tmp/accept-${src%.c}-$(echo "$@" | tr -c 'a-z0-9' '_').s
    if "$ccc" -O2 "$@" -S "$tmp/$src" -o "$asm"; then
        :
    else
        local rc=$?
        printf 'FAIL: accept witness %s with %s: compiler exited %d\n' "$src" "$*" "$rc" >&2
        return "$rc"
    fi
    # An encoding pseudo-prefix (`{vex} vpdpbusd`) precedes the mnemonic.
    grep -qE "^[[:space:]]+(\{vex\} )?v?$want" "$asm" ||
        { printf '%s\n' "$(cat "$asm")" >&2;
          fail "$src with $*: expected $want to be emitted"; }
}

reject crc.c -msse4.2 -march=x86-64
accept crc.c crc32 -msse4.2
accept crc.c crc32 -march=x86-64-v2
reject crc.c -msse4.2   # default x86-64 baseline has no SSE4.2 (GCC rejects too)

reject aes.c -maes -march=x86-64
accept aes.c aesenc -maes
accept aes.c aesenc -march=raptorlake

reject clmul.c -mpclmul -march=x86-64
accept clmul.c pclmulqdq -mpclmul

# (the second argument of `reject` is the text the diagnostic must contain;
#  every rejection names the `-m` flag that would have granted the extension.)
reject vaes256.c -mvaes -march=x86-64             # v1: neither half
reject vaes256.c -mvaes -march=x86-64-v3          # class yes, extension no
reject vaes256.c -mvaes -march=x86-64-v3 -mno-avx2  # extension yes, class no
reject vaes256.c -mvaes -march=x86-64-v3 -mno-avx   # no VEX at all
reject vaes256.c -mvaes -march=alderlake -mno-vaes  # explicit denial of the profile's grant
accept vaes256.c vaesenc -mvaes                   # -mvaes implies AVX (VEX.256 class), not AVX2
accept vaes256.c vaesenc -march=x86-64-v3 -mno-avx2 -mvaes   # GCC accepts: AVX class only
reject vaes256.c -mvaes -mno-avx                  # AVX denial removes the class
accept vaes256.c vaesenc -march=alderlake

reject vpclmul256.c -mvpclmulqdq -march=x86-64
reject vpclmul256.c -mvpclmulqdq -march=x86-64-v3
reject vpclmul256.c -mvpclmulqdq -march=alderlake -mno-vpclmulqdq
# VAES is not VPCLMULQDQ: separate bits, separate rows (GCC rejects this too).
reject vpclmul256.c -mvpclmulqdq -mvaes -march=x86-64-v3
reject vpclmul256.c -mvpclmulqdq -mvaes -march=alderlake -mno-vpclmulqdq
accept vpclmul256.c vpclmulqdq -mvpclmulqdq
accept vpclmul256.c vpclmulqdq -march=alderlake

# AVX2 broadcast.  `vbroadcasti128` is an AVX2 instruction, so the raw builtin
# (which the bundled header calls on the AVX2 path) and the public AVX2 wrapper
# `_mm256_broadcastsi128_si256` both need -mavx2.  Before this gate an -mavx
# translation unit compiled them silently to AVX2 code.
cat >"$tmp/bc128.c" <<'EOF'
typedef long long v2di __attribute__((vector_size(16)));
typedef long long v4di __attribute__((vector_size(32)));
v4di bc128(v2di x) { return __builtin_ia32_vbroadcasti128(x); }
EOF
cat >"$tmp/bc128_wrap.c" <<'EOF'
#include <immintrin.h>
__m256i bc128_wrap(__m128i x) { return _mm256_broadcastsi128_si256(x); }
EOF
reject bc128.c -mavx2 -mavx
reject bc128.c -mavx2 -march=x86-64-v2   # no AVX at all
accept bc128.c vbroadcasti128 -mavx2
accept bc128.c vbroadcasti128 -march=x86-64-v3
reject bc128_wrap.c -mavx2 -mavx
accept bc128_wrap.c vbroadcasti128 -mavx2

# The AVX1 broadcast path must stay available: `_mm256_broadcast_ps` under
# -mavx may not use the AVX2 builtin (its header branch is the AVX1 one).
cat >"$tmp/bc_avx1.c" <<'EOF'
#include <immintrin.h>
__m256 bc_avx1(const float *p) { return _mm256_broadcast_ps((const __m128 *)p); }
EOF
if ! "$ccc" -O2 -mavx -S "$tmp/bc_avx1.c" -o "$tmp/bc_avx1.s"; then
    fail "_mm256_broadcast_ps was rejected under -mavx; its AVX1 path must compile"
fi
if grep -q 'vbroadcasti128' "$tmp/bc_avx1.s"; then
    fail "_mm256_broadcast_ps under -mavx emitted the AVX2 vbroadcasti128"
fi

# AVX2 integer 256-bit intrinsics. Both are AVX2 instructions on the ymm
# class; -mavx grants VEX.256 for float only, so the integer forms are AVX2
# and must be rejected under -mavx. `_mm256_max_epu16` also covers the
# inlined-always_inline path (its diagnostic names the inner builtin).
cat >"$tmp/o_avx2_max.c" <<'EOF'
#include <immintrin.h>
__m256i max_u16(__m256i a, __m256i b) { return _mm256_max_epu16(a, b); }
EOF
cat >"$tmp/o_avx2_and.c" <<'EOF'
#include <immintrin.h>
__m256i and_si(__m256i a, __m256i b) { return _mm256_and_si256(a, b); }
EOF
reject o_avx2_max.c avx2 -mavx
reject o_avx2_and.c avx2 -mavx
accept o_avx2_max.c vpmaxuw -mavx2
accept o_avx2_and.c vpand -mavx2

# Unsigned 16-bit min/max, 128 bits (GCC 16.2: `pmaxuw` / `pminuw` under
# SSE4.1). `_mm_max_epu16` carries target("sse4.1"). A baseline caller is
# refused as GCC refuses it (always_inline target mismatch) and is never handed
# a call to a body that executes pmaxuw on an SSE2-only processor.
cat >"$tmp/o_sse41_max.c" <<'EOF'
#include <immintrin.h>
__m128i max_u16(__m128i a, __m128i b) { return _mm_max_epu16(a, b); }
EOF
cat >"$tmp/o_sse41_min.c" <<'EOF'
#include <immintrin.h>
__m128i min_u16(__m128i a, __m128i b) { return _mm_min_epu16(a, b); }
EOF
reject o_sse41_max.c "inlining failed in call to 'always_inline'" -march=x86-64
reject o_sse41_min.c "inlining failed in call to 'always_inline'" -march=x86-64
reject o_avx2_max.c avx2 -march=x86-64
accept o_sse41_max.c pmaxuw -msse4.1
accept o_sse41_min.c pminuw -msse4.1
accept o_sse41_max.c pmaxuw -mavx

# Runtime, not only codegen: build the freestanding i686 program with lccc and
# run it. Exit 0 means every lane matches the scalar result. 126/127 mean this
# host cannot execute 32-bit programs, which is a reported skip. Anything else
# is a miscompile.
run_i686_freestanding() {
    local flags=$1 name=$2
    local exe=$tmp/$name.exe
    "$ccc" -m32 -O2 -static -nostdlib -ffreestanding -fno-stack-protector $flags \
        "$repo/tests/regression/freestanding/i686_epu16_freestanding.c" -o "$exe" ||
        fail "$name: lccc could not build the freestanding i686 program"
    local rc=0
    "$exe" || rc=$?
    case $rc in
        0) echo "ok: $name runs clean on i686 (every lane matches scalar)" ;;
        126|127) echo "SKIP: $name: this host cannot execute 32-bit programs" >&2 ;;
        *) fail "$name: i686 miscompile (exit $rc)" ;;
    esac
}
run_i686_freestanding "-mavx2 -DUSE_AVX2" i686_epu16_avx2
run_i686_freestanding "-msse4.1" i686_epu16_sse41
run_i686_freestanding "-msse2 -DSIGNED16" i686_epi16_sse2
run_i686_freestanding "-mavx2 -DUSE_AVX2 -DSIGNED16" i686_epi16_avx2

# i686 has no unsigned word min/max of its own: the 128- and 256-bit forms must
# lower to pmaxuw/pminuw. They must never fall back to the saturating identity,
# and -m32 must never panic: the 256-bit form once hit "VecMaxU16x16 produces a
# value" on i686 because its backend had no arm for the op.
cat >"$tmp/i686_u16_256.c" <<'SRC'
#include <immintrin.h>
__m256i max256(__m256i a, __m256i b) { return _mm256_max_epu16(a, b); }
__m256i min256(__m256i a, __m256i b) { return _mm256_min_epu16(a, b); }
SRC
cat >"$tmp/i686_u16_128.c" <<'SRC'
#include <immintrin.h>
__m128i max128(__m128i a, __m128i b) { return _mm_max_epu16(a, b); }
__m128i min128(__m128i a, __m128i b) { return _mm_min_epu16(a, b); }
SRC
reject i686_u16_256.c avx2 -m32 -mavx
accept i686_u16_256.c vpmaxuw -m32 -mavx2
accept i686_u16_256.c vpminuw -m32 -mavx2
accept i686_u16_128.c pmaxuw -m32 -msse4.1
accept i686_u16_128.c pminuw -m32 -msse4.1
cat >"$tmp/epi16_256.c" <<'SRC'
#include <immintrin.h>
__m256i smax256(__m256i a, __m256i b) { return _mm256_max_epi16(a, b); }
__m256i smin256(__m256i a, __m256i b) { return _mm256_min_epi16(a, b); }
SRC
reject epi16_256.c avx2 -mavx
reject epi16_256.c avx2 -m32 -mavx
accept epi16_256.c vpmaxsw -mavx2
accept epi16_256.c vpminsw -m32 -mavx2
# One-bit lane immediates: GCC 16.2 rejects a value other than 0 or 1, and a
# runtime index. lccc used to mask the immediate and compile to lane 0 silently.
cat >"$tmp/lane_imm.c" <<'SRC'
#include <immintrin.h>
__m128i ext_const2(__m256i a) { return _mm256_extracti128_si256(a, 2); }
SRC
cat >"$tmp/lane_idx.c" <<'SRC'
#include <immintrin.h>
__m256i ins_var(__m256i a, __m128i b, int k) { return _mm256_inserti128_si256(a, b, k); }
SRC
reject lane_imm.c 'must be a 1-bit immediate' -mavx2
reject lane_idx.c 'must be a 1-bit immediate' -mavx2
# SHA1RNDS4 takes a 2-bit round selector. The diagnostic must name the public
# _mm_sha1rnds4_epu32 (GCC 16.2 does), not the internal builtin, and it must
# say "a 2-bit" (the article follows the number).
cat >"$tmp/sha_imm_big.c" <<'SRC'
#include <immintrin.h>
__m128i sha_big(__m128i a, __m128i b) { return _mm_sha1rnds4_epu32(a, b, 4); }
SRC
cat >"$tmp/sha_imm_var.c" <<'SRC'
#include <immintrin.h>
__m128i sha_var(__m128i a, __m128i b, int k) { return _mm_sha1rnds4_epu32(a, b, k); }
SRC
cat >"$tmp/sha_imm_ok.c" <<'SRC'
#include <immintrin.h>
__m128i sha_ok(__m128i a, __m128i b) { return _mm_sha1rnds4_epu32(a, b, 3); }
SRC
reject sha_imm_big.c "the last argument to '_mm_sha1rnds4_epu32' must be a 2-bit immediate" -msha -msse4.1
cat >"$tmp/cvtss_sh_var.c" <<'SRC'
#include <immintrin.h>
unsigned short cvt_var(float x, int i) { return _cvtss_sh(x, i); }
SRC
cat >"$tmp/cvtss_sh_256.c" <<'SRC'
#include <immintrin.h>
unsigned short cvt_256(float x) { return _cvtss_sh(x, 256); }
SRC
reject cvtss_sh_var.c "the last argument must be a constant integer immediate" -mf16c
reject cvtss_sh_256.c "the last argument must be an 8-bit immediate" -mf16c
reject sha_imm_var.c "the last argument to '_mm_sha1rnds4_epu32' must be a 2-bit immediate" -msha -msse4.1
accept sha_imm_ok.c sha1rnds4 -msha -msse4.1
# Argument counts of the public SHA names are checked against their arity
# (the table is generated from the headers; see check_intrinsic_arity.py).
cat >"$tmp/sha_arity_few.c" <<'SRC'
#include <immintrin.h>
__m128i sha_few(__m128i a) { return _mm_sha1nexte_epu32(a); }
SRC
cat >"$tmp/sha_arity_many.c" <<'SRC'
#include <immintrin.h>
__m128i sha_many(__m128i a, __m128i b) { return _mm_sha256msg1_epu32(a, b, a); }
SRC
reject sha_arity_few.c "too few arguments to function '_mm_sha1nexte_epu32'" -msha -msse4.1
reject sha_arity_many.c "too many arguments to function '_mm_sha256msg1_epu32'" -msha -msse4.1
# Lane builtins GCC does not define must stay undeclared (no silent alias).
cat >"$tmp/lane_alias.c" <<'SRC'
typedef long long v4di __attribute__((vector_size(32)));
#include <immintrin.h>
void f(void) { (void)&__builtin_ia32_vextracti128; }
SRC
reject lane_alias.c '__builtin_ia32_vextracti128' -mavx2
# The saturating-difference identity must not come back on i686.
for f in i686_u16_256.c i686_u16_128.c; do
    if "$ccc" -O2 -m32 -mavx2 -S "$tmp/$f" -o "$tmp/$f.s" 2>/dev/null &&
       grep -q 'vpsubusw' "$tmp/$f.s"; then
        fail "$f: i686 lowered max/min_epu16 through the saturating identity"
    fi
done

# A plain (non-inline) call to a function that carries target("sse4.1") is
# legal everywhere: GCC compiles the call, and the callee is the only code that
# runs the SSE4.1 instruction. Only always_inline edges are refused.  The call
# is the caller's last act and its vector arguments arrive in the registers
# they leave in, so it is a sibling call: `jmp sse41_max`, as GCC emits it.
cat >"$tmp/plain_sse41_call.c" <<'EOF'
#include <immintrin.h>
__attribute__((target("sse4.1"))) __m128i sse41_max(__m128i a, __m128i b) { return _mm_max_epu32(a, b); }
__m128i call_it(__m128i a, __m128i b) { return sse41_max(a, b); }
EOF
accept plain_sse41_call.c 'jmp sse41_max' -march=x86-64

# A target-less always_inline wrapper hands the SSE4.1 requirement to its
# callers (lccc's deferred-requirement design). A baseline caller is refused,
# as GCC refuses it. The SSE4.1 caller is an lccc extension: GCC 16.2 refuses
# that TU too (the wrapper's own body cannot inline `_mm_max_epu32`), so it is
# accepted here without a GCC `compare`, like the nested_512 case above.
cat >"$tmp/chain_plain.c" <<'EOF'
#include <immintrin.h>
static inline __attribute__((always_inline)) __m128i wrap_max(__m128i a, __m128i b) { return _mm_max_epu32(a, b); }
__m128i chain_plain(__m128i a, __m128i b) { return wrap_max(a, b); }
EOF
cat >"$tmp/chain_sse41.c" <<'EOF'
#include <immintrin.h>
static inline __attribute__((always_inline)) __m128i wrap_max(__m128i a, __m128i b) { return _mm_max_epu32(a, b); }
__attribute__((target("sse4.1"))) __m128i chain_sse41(__m128i a, __m128i b) { return wrap_max(a, b); }
EOF
reject chain_plain.c "inlining failed in call to 'always_inline'" -march=x86-64
accept chain_sse41.c pmaxud -march=x86-64

# The 32-bit target has the same rule and the same escape hatch: i686 has no
# SSE4.2 by default, and `-msse4.2` is what grants it.
reject crc.c -msse4.2 -m32
accept crc.c crc32 -m32 -msse4.2

# 2. Nothing else is affected: a source with no ISA-sensitive intrinsic still
#    compiles at the lowest target level.
cat >"$tmp/plain.c" <<'EOF'
double dot(const double *a, const double *b, int n) {
    double s = 0.0;
    for (int i = 0; i < n; i++) s += a[i] * b[i];
    return s;
}
EOF
"$ccc" -O2 -march=x86-64 -S "$tmp/plain.c" -o "$tmp/plain.s" ||
    fail "a source without ISA-sensitive intrinsics was rejected at -march=x86-64"

# 3. GCC oracle: where GCC ships the same intrinsic, its accept/reject verdict
#    must match ours.  GCC's DEFAULT is x86-64 (v1) while this project's is
#    x86-64-v3, so only the explicit cases are comparable.
gcc_bin=${GCC:-gcc-16}
if ! command -v "$gcc_bin" >/dev/null 2>&1; then
    echo "SKIP: oracle unavailable ($gcc_bin not found); the contract above still ran" >&2
    echo "PASS: intrinsic feature gate (no oracle on this host)"
    exit 0
fi

# Oracle comparisons for the SSE4.1 pmaxuw/pminuw and always_inline cases above.
# Their fixtures are written in section 2; they run only once GCC is available.
compare o_sse41_max.c -march=x86-64
compare o_sse41_max.c -msse4.1
compare o_sse41_min.c -msse4.1
compare o_avx2_max.c -march=x86-64
compare plain_sse41_call.c -march=x86-64
compare epi16_256.c -mavx
compare epi16_256.c -mavx2

cat >"$tmp/o_crc.c" <<'EOF'
#include <nmmintrin.h>
unsigned crc_u8(unsigned c, unsigned char x) { return _mm_crc32_u8(c, x); }
EOF
cat >"$tmp/o_aes.c" <<'EOF'
#include <wmmintrin.h>
__m128i aes_enc(__m128i a, __m128i b) { return _mm_aesenc_si128(a, b); }
EOF


# Native packed integer operations are not baseline SSE2 merely because
# their C arguments fit in 128 bits. Raw and public names share permission.
cat >"$tmp/o_ssse3.c" <<'EOF'
#include <tmmintrin.h>
__m128i sub(__m128i a,__m128i b) { return _mm_hsub_epi32(a,b); }
EOF
cat >"$tmp/o_sse41.c" <<'EOF'
#include <smmintrin.h>
__m128i mul(__m128i a,__m128i b) { return _mm_mullo_epi32(a,b); }
EOF
reject o_ssse3.c -mssse3 -march=x86-64
reject o_ssse3.c -mssse3 -mssse3 -mno-ssse3
accept o_ssse3.c phsubd -march=x86-64 -mssse3
accept o_ssse3.c phsubd -mno-ssse3 -mssse3
reject o_sse41.c -msse4.1 -march=x86-64
accept o_sse41.c pmulld -march=x86-64 -msse4.1
cat >"$tmp/o_local_ssse3.c" <<'EOF'
#include <tmmintrin.h>
__attribute__((target("ssse3"))) __m128i f(__m128i a,__m128i b) { return _mm_hsub_epi32(a,b); }
EOF
cat >"$tmp/o_local_sse41.c" <<'EOF'
#include <smmintrin.h>
__attribute__((target("sse4.1"))) __m128i f(__m128i a,__m128i b) { return _mm_mullo_epi32(a,b); }
EOF
accept o_local_ssse3.c phsubd -march=x86-64
accept o_local_sse41.c pmulld -march=x86-64
compare o_local_ssse3.c -march=x86-64
compare o_local_sse41.c -march=x86-64
# A local grant must not make an unrelated baseline function legal.
cat "$tmp/o_local_ssse3.c" > "$tmp/o_local_no_leak.c"
printf '%s\n' '__m128i g(__m128i a,__m128i b) { return _mm_hsub_epi32(a,b); }' >> "$tmp/o_local_no_leak.c"
reject o_local_no_leak.c -mssse3 -march=x86-64
compare o_local_no_leak.c -march=x86-64
compare o_ssse3.c -march=x86-64
compare o_ssse3.c -march=x86-64 -mssse3
compare o_ssse3.c -mssse3 -mno-ssse3
compare o_sse41.c -march=x86-64
compare o_sse41.c -march=x86-64 -msse4.1

compare o_crc.c -march=x86-64
compare o_crc.c -msse4.2
compare o_crc.c -march=x86-64-v2
compare o_aes.c -march=x86-64
compare o_aes.c -maes

# The 256-bit rows, same oracle rule.  `-march=alderlake` (not `raptorlake`:
# GCC 12 does not know that name) is the CPU profile both compilers agree on.
cat >"$tmp/o_vaes256.c" <<'EOF'
#include <immintrin.h>
__m256i aes_enc256(__m256i a, __m256i b) { return _mm256_aesenc_epi128(a, b); }
EOF
cat >"$tmp/o_vpclmul256.c" <<'EOF'
#include <immintrin.h>
__m256i clmul256(__m256i a, __m256i b) { return _mm256_clmulepi64_epi128(a, b, 0); }
EOF

compare o_vaes256.c -march=x86-64
compare o_vaes256.c -march=x86-64-v3
compare o_vaes256.c -march=x86-64-v3 -mvaes
compare o_vaes256.c -march=x86-64-v3 -mvaes -mno-avx
compare o_vaes256.c -march=alderlake
compare o_vaes256.c -march=alderlake -mno-vaes
compare o_vpclmul256.c -march=x86-64-v3
compare o_vpclmul256.c -march=x86-64-v3 -mvaes
compare o_vpclmul256.c -march=x86-64-v3 -mvpclmulqdq
compare o_vpclmul256.c -march=alderlake

# AVX2 integer rows: GCC rejects the 256-bit integer forms under -mavx and
# accepts them under -mavx2. The sources are the ones written above.
compare o_avx2_max.c -mavx
compare o_avx2_max.c -mavx2
compare o_avx2_and.c -mavx
compare o_avx2_and.c -mavx2

# VAES and VPCLMULQDQ at 256 bits are VEX.256 forms whose class is AVX, not
# AVX2 (measured gcc 14: `-mvaes -mno-avx2` and bare `-mvaes` accept the
# 256-bit intrinsic; `-mvaes -mno-avx` rejects). The extension flags also
# imply AVX, as GCC defines __AVX__ for them. These are exact GCC comparisons.
compare o_vaes256.c -march=x86-64-v3 -mvaes -mno-avx2
compare o_vaes256.c -mvaes
compare o_vaes256.c -march=x86-64 -mvaes
compare o_vaes256.c -march=x86-64-v3 -mvaes -mno-avx
compare o_vpclmul256.c -mvpclmulqdq
compare o_vpclmul256.c -march=x86-64 -mvpclmulqdq

# The same permission from the function, with nothing on the command line.
# The headers have to declare the 256-bit names for it whatever the command
# line enables: the declarations stood under `#ifdef __AVX2__`, so here (and
# under `-mvaes -mno-avx2` above) the public name had none, and a call of it
# was an implicit `int` whose value was the address of the result.
cat >"$tmp/o_vaes256_target.c" <<'EOF'
#include <immintrin.h>
__attribute__((target("avx,vaes")))
__m256i aes_enc256(__m256i a, __m256i b) { return _mm256_aesenc_epi128(a, b); }
EOF
cat >"$tmp/o_vpclmul256_target.c" <<'EOF'
#include <immintrin.h>
__attribute__((target("avx,vpclmulqdq")))
__m256i clmul256(__m256i a, __m256i b) { return _mm256_clmulepi64_epi128(a, b, 1); }
EOF
cat >"$tmp/o_vaes256_target_short.c" <<'EOF'
#include <immintrin.h>
__attribute__((target("avx")))
__m256i aes_enc256(__m256i a, __m256i b) { return _mm256_aesenc_epi128(a, b); }
EOF
compare o_vaes256_target.c -march=x86-64
compare o_vpclmul256_target.c -march=x86-64
compare o_vaes256_target_short.c -march=x86-64
compare o_vaes256_target_short.c -march=x86-64 -mvaes

# ---------------------------------------------------------------------------
# AVX-VNNI, AVX-VNNI-INT8 and AVX-VNNI-INT16: three extensions, three bits,
# three flags.  This is where the audit's live SIGILL case lived: measured
# emitting `vpdpbusd %ymm1, %ymm0, %ymm0` for `_mm_dpbusd_epi32` under
# `-march=x86-64`, an Alder-Lake-era instruction inside a v1 object.
cat >"$tmp/vnni128.c" <<'EOF'
typedef int v4si __attribute__((vector_size(16)));
v4si dpbusd128(v4si a, v4si b, v4si c) { return __builtin_ia32_vpdpbusd128(a, b, c); }
EOF
cat >"$tmp/vnni256.c" <<'EOF'
typedef int v8si __attribute__((vector_size(32)));
v8si dpbusd256(v8si a, v8si b, v8si c) { return __builtin_ia32_vpdpbusd256(a, b, c); }
EOF
cat >"$tmp/vnni_int8.c" <<'EOF'
typedef int v4si __attribute__((vector_size(16)));
v4si dpbssd128(v4si a, v4si b, v4si c) { return __builtin_ia32_vpdpbssd128(a, b, c); }
EOF
cat >"$tmp/vnni_int16.c" <<'EOF'
typedef int v4si __attribute__((vector_size(16)));
v4si dpwusd128(v4si a, v4si b, v4si c) { return __builtin_ia32_vpdpwusd128(a, b, c); }
EOF

# Both halves of the conjunction, on both widths: no vector class (v1), no
# request (v3), no class (v3 -mno-avx2), an explicit denial of a request that
# the flag itself just made, and -- the row that keeps the families apart --
# AVX-VNNI's flag must NOT grant the INT8/INT16 instructions.
reject vnni128.c -mavxvnni -march=x86-64
reject vnni256.c -mavxvnni -march=x86-64
reject vnni128.c -mavxvnni -march=x86-64-v3
reject vnni256.c -mavxvnni -march=x86-64-v3
reject vnni256.c -mavxvnni -march=x86-64-v3 -mno-avx2
reject vnni256.c -mavxvnni -mavxvnni -mno-avxvnni
reject vnni128.c -mavxvnni -march=alderlake -mno-avxvnni
reject vnni_int8.c -mavxvnniint8 -march=x86-64
reject vnni_int8.c -mavxvnniint8 -mavxvnni
reject vnni_int8.c -mavxvnniint8 -march=alderlake
reject vnni_int16.c -mavxvnniint16 -mavxvnni
reject vnni_int16.c -mavxvnniint16 -march=alderlake
accept vnni128.c vpdpbusd -mavxvnni
accept vnni256.c vpdpbusd -mavxvnni
accept vnni128.c vpdpbusd -march=alderlake
accept vnni256.c vpdpbusd -mavx512vnni -mavx512vl
accept vnni_int8.c vpdpbssd -mavxvnniint8
accept vnni_int16.c vpdpwusd -mavxvnniint16
accept vnni128.c vpdpbusd -mavxvnni -mno-avxvnni -mavxvnni  # re-enabled after denial

# The i686 driver shares the flag spelling and rejects without it -- but its
# fold reaches the intrinsic table through `x86_isa()`, which is `NONE` for
# anything but x86-64 (by design: the 32-bit backend does not route its
# *scalar/SSE* work through that model), so the 256-bit VEX intrinsics are
# refused there even when `-mavx -mavxvnni` asks for them.  Refusing is the safe
# direction and the row below pins it; the inconsistent half -- the `__m256`
# *vector-op* path emitting `%ymm` on i686 with no permission at all -- is
# latched separately as AUD-CPU-4 at the bottom of this gate.
reject vnni128.c -mavxvnni -m32 -march=i686
reject vnni128.c -mavxvnni -m32 -msse2 -mavx -mavxvnni

# Encoding: the four AVX-VNNI forms are also AVX512-VNNI (EVEX) instructions,
# and assemblers pick EVEX unless told `{vex}`. An AVX-VNNI CPU without
# AVX-512 (Alder Lake, Raptor Lake, Arrow Lake, Sierra Forest) faults on the
# EVEX form; a Cascade/Ice Lake (AVX512-VNNI, no AVX-VNNI) faults on the VEX
# form. lccc emitted EVEX for `-march=alderlake`. Checked on both the
# integrated assembler's object and GNU as's encoding of the `-S` output.
cat >"$tmp/vnni_enc.c" <<'EOF'
#include <immintrin.h>
__m256i e0(__m256i a, __m256i b, __m256i c) { return _mm256_dpbusd_epi32(a, b, c); }
__m256i e1(__m256i a, __m256i b, __m256i c) { return _mm256_dpbusds_epi32(a, b, c); }
__m128i e2(__m128i a, __m128i b, __m128i c) { return _mm_dpwssd_epi32(a, b, c); }
__m128i e3(__m128i a, __m128i b, __m128i c) { return _mm_dpwssds_epi32(a, b, c); }
__attribute__((target("arch=alderlake"))) __m256i e4(__m256i a, __m256i b, __m256i c) {
    return _mm256_dpbusd_epi32(a, b, c);
}
EOF
# vnni_encoding <encoding of e0-e3: vex|evex> <encoding of e4> <flags...>
vnni_encoding() {
    local want=$1 want4=$2 obj fn got w
    shift 2
    if ! command -v objdump >/dev/null || ! command -v as >/dev/null; then
        echo "SKIP: VNNI encoding (no binutils)"
        return
    fi
    "$ccc" -O2 "$@" -c "$tmp/vnni_enc.c" -o "$tmp/enc_i.o"
    "$ccc" -O2 "$@" -S "$tmp/vnni_enc.c" -o "$tmp/enc.s"
    as --64 "$tmp/enc.s" -o "$tmp/enc_g.o"
    for obj in enc_i enc_g; do
        for fn in e0 e1 e2 e3 e4; do
            got=$(objdump -d "$tmp/$obj.o" |
                awk -v f="<$fn>:" '$2 == f { p = 1; next } /^$/ { p = 0 } p && /vpdp/' |
                awk -F'\t' 'NR == 1 { print $2 }')
            case $got in
                62*) got=evex ;;
                c4* | c5*) got=vex ;;
                *) fail "VNNI encoding: no vpdp* in $fn ($obj, $*)" ;;
            esac
            w=$want
            [ "$fn" != e4 ] || w=$want4
            [ "$got" = "$w" ] || fail "VNNI encoding: $fn is $got, needs $w ($obj, $*)"
        done
    done
}
vnni_encoding vex vex -march=alderlake
vnni_encoding vex vex -mavxvnni
vnni_encoding vex vex -march=sapphirerapids
vnni_encoding evex vex -march=cascadelake
vnni_encoding evex vex -march=icelake-server
vnni_encoding evex vex -mavx2 -mavx512vnni -mavx512vl

# GCC oracle for the classic AVX-VNNI group (`-mavxvnni` exists in GCC 12).
# The INT8/INT16 halves get no oracle on this toolchain and are declared as
# such below rather than compared against a compiler that cannot express them.
cat >"$tmp/o_vnni128.c" <<'EOF'
#include <immintrin.h>
__m128i dpbusd128(__m128i a, __m128i b, __m128i c) { return _mm_dpbusd_epi32(a, b, c); }
EOF
cat >"$tmp/o_vnni256.c" <<'EOF'
#include <immintrin.h>
__m256i dpbusd256(__m256i a, __m256i b, __m256i c) { return _mm256_dpbusd_epi32(a, b, c); }
EOF

compare o_vnni128.c -march=x86-64
compare o_vnni256.c -march=x86-64
compare o_vnni128.c -march=x86-64-v3
compare o_vnni256.c -march=x86-64-v3
compare o_vnni128.c -mavxvnni
compare o_vnni256.c -mavxvnni
compare o_vnni256.c -mavxvnni -mno-avx
compare o_vnni256.c -mavxvnni -mno-avx2
compare o_vnni128.c -mavx512vnni
compare o_vnni256.c -mavx512vnni
compare o_vnni128.c -mavx512vnni -mavx512vl
compare o_vnni256.c -mavx512vnni -mavx512vl
compare o_vnni128.c -march=alderlake
compare o_vnni256.c -march=alderlake

# `-mavxvnni` implies AVX2 (GCC 14 accepts the 256-bit form under
# `-march=x86-64 -mavxvnni` and rejects it under `-mavxvnni -mno-avx2`), so the
# 256-bit class is granted by the extension itself, not by the v1 baseline.
ours=$(verdict "$ccc" o_vnni128.c -march=x86-64 -mavxvnni)
[ "$ours" = accept ] ||
    fail "o_vnni128.c -march=x86-64 -mavxvnni: lccc $ours, expected accept (-mavxvnni implies AVX2, as GCC 14 accepts)"
echo "ok: o_vnni128.c -march=x86-64 -mavxvnni -> accept (gcc agrees: -mavxvnni implies AVX2)"

# Declared no-oracle region: GCC 12.2 neither knows `-mavxvnniint8` /
# `-mavxvnniint16` (measured: "unrecognized command-line option") nor declares
# those intrinsics in its headers, so there is nothing to compare against.  The
# rows above still pin the contract on the lccc side, and the two families are
# accepted by no flag but their own.
if "$gcc_bin" -mavxvnniint8 -E - </dev/null >/dev/null 2>&1; then
    cat >"$tmp/o_vnni_int8.c" <<'EOF'
#include <immintrin.h>
__m128i dpbssd128(__m128i a, __m128i b, __m128i c) { return _mm_dpbssd_epi32(a, b, c); }
EOF
    compare o_vnni_int8.c -mavxvnniint8
else
    echo "note: no GCC oracle for AVX-VNNI-INT8/-INT16 on this toolchain ($gcc_bin rejects the flag); the lccc contract rows above are the whole gate for those two families"
fi

# ---------------------------------------------------------------------------
# GFNI: the Galois-field byte instructions.  Legacy-encoded (no VEX), so this
# is the one extension whose permission is the flag ALONE -- `-mno-avx` must
# not remove it, and, measured before the row below existed, `-march=x86-64`
# emitted `gf2p8mulb %xmm1, %xmm0` with no diagnostic.  GCC rejects that same
# source, and GCC 12.2 knows `-mgfni`, so every row here is oracle-checked.
cat >"$tmp/gfni.c" <<'EOF'
typedef char v16qi __attribute__((vector_size(16)));
v16qi gmul(v16qi a, v16qi b) { return __builtin_ia32_gf2p8mulb(a, b); }
EOF

reject gfni.c -mgfni -march=x86-64
reject gfni.c -mgfni -march=x86-64-v3
reject gfni.c -mgfni -maes
reject gfni.c -mgfni -march=alderlake -mno-gfni
accept gfni.c gf2p8mulb -mgfni
accept gfni.c gf2p8mulb -mgfni -mavx
accept gfni.c gf2p8mulb -mgfni -mno-avx
accept gfni.c gf2p8mulb -march=alderlake

cat >"$tmp/o_gfni.c" <<'EOF'
#include <immintrin.h>
__m128i gmul(__m128i a, __m128i b) { return _mm_gf2p8mul_epi8(a, b); }
EOF
compare o_gfni.c -march=x86-64
compare o_gfni.c -march=x86-64-v3
compare o_gfni.c -mgfni
compare o_gfni.c -mgfni -mavx
compare o_gfni.c -mgfni -mno-avx
compare o_gfni.c -march=alderlake
compare o_gfni.c -maes
compare o_gfni.c -march=alderlake -mno-gfni

# AUD-CPU-4: YMM intrinsic permission must agree with GCC on both ABIs.
cat >"$tmp/i686_ymm_float.c" <<'EOF'
#include <immintrin.h>
__m256 add256(__m256 a, __m256 b) { return _mm256_add_ps(a, b); }
EOF
cat >"$tmp/i686_ymm_int.c" <<'EOF'
#include <immintrin.h>
__m256i addi256(__m256i a, __m256i b) { return _mm256_add_epi32(a, b); }
EOF
# Regression for the former AUD-CPU-4 SIGILL debt: require the same
# rejection and permitted native forms as GCC in both x86 modes.
for mode in -m32 -m64; do
    reject i686_ymm_float.c -mavx "$mode" -mno-avx
    reject i686_ymm_int.c -mavx2 "$mode" -mavx -mno-avx2
    accept i686_ymm_float.c vaddps "$mode" -mavx -mno-avx2
    accept i686_ymm_int.c vpaddd "$mode" -mavx2
    compare i686_ymm_float.c "$mode" -mno-avx
    compare i686_ymm_int.c "$mode" -mavx -mno-avx2
    compare i686_ymm_float.c "$mode" -mavx -mno-avx2
    compare i686_ymm_int.c "$mode" -mavx2
done

# Scalar-count packed shifts retain their ISA requirement even though their
# runtime count uses an XMM register rather than an immediate.
cat >"$tmp/shift128.c" <<'EOF'
#include <immintrin.h>
__m128i shift(__m128i a, int n) { return _mm_slli_epi16(a, n); }
EOF
cat >"$tmp/shift256.c" <<'EOF'
#include <immintrin.h>
__m256i shift(__m256i a, int n) { return _mm256_slli_epi16(a, n); }
EOF
for mode in -m32 -m64; do
    reject shift128.c -msse2 "$mode" -mno-sse2 -msse
    accept shift128.c psllw "$mode" -msse2
    reject shift256.c -mavx2 "$mode" -mavx -mno-avx2
    accept shift256.c vpsllw "$mode" -mavx2
    compare shift128.c "$mode" -mno-sse2 -msse
    compare shift128.c "$mode" -msse2
    compare shift256.c "$mode" -mavx -mno-avx2
    compare shift256.c "$mode" -mavx2
done

echo "CHECK: VTEST scalar flags and XMM/YMM encodings"
# All VTEST scalar flags require AVX even at 128 bits; none require AVX2.
# Compile-only raw vector sources need no target libc headers in either mode.
for bits in 128 256; do
    for kind in ps pd; do
        element=float
        [ "$kind" = pd ] && element=double
        suffix=
        [ "$bits" = 256 ] && suffix=256
        for flag in z c nzc; do
            src=vtest-$bits-$kind-$flag.c
            cat >"$tmp/$src" <<EOF
typedef $element vec __attribute__((vector_size($((bits / 8)))));
int test(vec a, vec b) { return __builtin_ia32_vtest$flag$kind$suffix(a, b); }
EOF
            for mode in -m64 -m32; do
                reject "$src" -mavx "$mode" -mavx -mno-avx
                accept "$src" "vtest$kind" "$mode" -mavx -mno-avx2
            done
        done
    done
done

# 256-bit integer PTEST is AVX (VEX.256 66 0F38 17), not AVX2, like VTEST.
for flag in z c nzc; do
    src=ptest-256-$flag.c
    cat >"$tmp/$src" <<EOF
typedef long long vec __attribute__((vector_size(32)));
int test(vec a, vec b) { return __builtin_ia32_ptest${flag}256(a, b); }
EOF
    for mode in -m64 -m32; do
        reject "$src" -mavx "$mode" -mavx -mno-avx
        accept "$src" vptest "$mode" -mavx -mno-avx2
    done
done

# A scalar test result must remain eligible for a GPR when widened through
# the public inline API. A direct raw-builtin return is NOT a discriminating
# witness: its final peepholes also remove the spill on the pre-fix compiler.
# Every public form below acquired a frame before the allocator repair, and
# none may do so now. Pointer inputs avoid a by-value vector ABI home.
scalar_result_forms=0
for form in '128 ps float' '128 pd double' '256 ps float' '256 pd double' '256 si256 long long'; do
    read -r bits kind element <<< "$form"
    prefix=_mm
    [ "$bits" = 256 ] && prefix=_mm256
    mnemonic=vtest$kind
    [ "$kind" = si256 ] && mnemonic=vptest
    for flag in z c nzc; do
        stem=scalar-result-$bits-$kind-$flag
        cat >"$tmp/$stem.c" <<EOF
#include <immintrin.h>
typedef $element vec __attribute__((vector_size($((bits / 8)))));
long test(const vec *pa, const vec *pb) { return ${prefix}_test${flag}_${kind}(*pa, *pb); }
EOF
        asm="$tmp/$stem.s"
        "$ccc" -O2 -m64 -mavx -mno-avx2 -Wall -Wextra -Werror -S \
            "$tmp/$stem.c" -o "$asm"
        grep -q "$mnemonic" "$asm" || fail "$stem: missing scalar test instruction"
        if grep -Eq '%[re]sp|%[re]bp' "$asm"; then
            cat "$asm" >&2
            fail "$stem: widened scalar test acquired a frame or a stack round-trip"
        fi
        scalar_result_forms=$((scalar_result_forms + 1))
    done
done
[ "$scalar_result_forms" = 15 ] || fail "incomplete public scalar-result family"
echo "PASS: all 15 public scalar AVX flag results remain frame-free when widened"

# A function that wrote YMM state must clean it before every `ret` (IS-20;
# GCC 16.2 does the same on both ABIs); a 128-bit-only function must not pay
# for a vzeroupper it does not need.
vzeroupper_before_each_ret() {
    awk '/^[[:space:]]+vzeroupper/ { clean = 1 }
         /^[[:space:]]+ret/ { if (!clean) bad = 1; clean = 0; rets++ }
         END { exit (bad || !rets) }' "$1"
}
for mode in -m64 -m32; do
    for src in vtest-256-ps-z.c vtest-256-pd-nzc.c ptest-256-z.c ptest-256-c.c; do
        asm=$tmp/vzu-${src%.c}$mode.s
        "$ccc" -O2 "$mode" -mavx -S "$tmp/$src" -o "$asm"
        vzeroupper_before_each_ret "$asm" ||
            { cat "$asm" >&2; fail "$src $mode: a return leaves dirty upper YMM state"; }
    done
    asm=$tmp/vzu-vtest-128$mode.s
    "$ccc" -O2 "$mode" -mavx -S "$tmp/vtest-128-ps-z.c" -o "$asm"
    ! grep -q vzeroupper "$asm" ||
        { cat "$asm" >&2; fail "vtest-128-ps-z.c $mode: needless vzeroupper"; }
done

# The same discipline before an ordinary (non-tail) call, as GCC 16.2 and
# Clang 23.1.5 do: a legacy-SSE callee must not inherit dirty upper halves.
# A YMM argument is the exception -- vzeroupper there would destroy the
# argument itself. 256-bit PTEST is used because i686 emits it natively
# (GNU vector arithmetic is still per-lane there).
# Match the ABI call itself: i686 PIC code calls __x86.get_pc_thunk first.
cat >"$tmp/vzu-call.c" <<'EOF'
typedef long long v4 __attribute__((vector_size(32)));
extern void sink(int);
extern void take(v4);
int before_call(v4 *p, v4 *q) { sink(__builtin_ia32_ptestz256(*p, *q)); return 1; }
int wide_arg(v4 *p) { take(*p); return 1; }
EOF
for mode in -m64 -m32; do
    asm=$tmp/vzu-call$mode.s
    "$ccc" -O2 "$mode" -mavx2 -S "$tmp/vzu-call.c" -o "$asm"
    awk '/^before_call:/ { f = 1 } /^wide_arg:/ { f = 0 }
         f && /%ymm/ { dirty = 1; seen = 1 }
         f && /^[[:space:]]+vzeroupper/ { dirty = 0 }
         f && /^[[:space:]]+call[[:space:]]+sink/ { calls++; if (dirty) bad = 1 }
         END { exit (bad || !calls || !seen) }' "$asm" ||
        { cat "$asm" >&2; fail "vzu-call.c $mode: before_call calls with dirty upper YMM state"; }
    awk '/^wide_arg:/ { f = 1 } /^before_call:/ { f = 0 }
         f && /%ymm0/ { arg = 1 }
         f && /^[[:space:]]+vzeroupper/ && !called { bad = 1 }
         f && /^[[:space:]]+call[[:space:]]+take/ { called = 1 }
         END { exit (bad || !called || !arg) }' "$asm" ||
        { cat "$asm" >&2; fail "vzu-call.c $mode: wide_arg zeroed its own YMM argument"; }
done
# i686 fastcall calls take their own emitter and classification.
cat >"$tmp/vzu-fastcall.c" <<'EOF'
typedef long long v4 __attribute__((vector_size(32)));
extern void __attribute__((fastcall)) takef(int, v4);
int wide_fastcall(v4 *p) { takef(7, *p); return 1; }
EOF
asm=$tmp/vzu-fastcall-m32.s
"$ccc" -O2 -m32 -mavx2 -S "$tmp/vzu-fastcall.c" -o "$asm"
# The vector travels in %ymm0, as in cdecl (GCC 16.2), so it must be loaded
# there and not zeroed before the call.
awk '/^[[:space:]]+vzeroupper/ && !called { bad = 1 }
     /^[[:space:]]+vmov[a-z]*[[:space:]].*,[[:space:]]*%ymm0$/ && !called { loaded = 1 }
     /^[[:space:]]+call[[:space:]]+takef/ { called = 1 }
     END { exit (bad || !called || !loaded) }' "$asm" ||
    { cat "$asm" >&2; fail "vzu-fastcall.c -m32: fastcall YMM argument not passed intact in %ymm0"; }

echo "CHECK: AVX2 widening permissions"
# Widening instructions are AVX2, unlike floating-point VTEST. Even when
# only four low source bytes participate, the C input remains a 128-bit value.
for sign in sx zx; do
    for shape in bw bd bq wd wq dq; do
        input=char
        output=short
        case "$shape" in
            wd|wq) input=short ;;
            dq) input=int ;;
        esac
        case "$shape" in
            bd|wd) output=int ;;
            bq|wq|dq) output='long long' ;;
        esac
        src=widen-$sign-$shape.c
        cat >"$tmp/$src" <<EOF
typedef $input source __attribute__((vector_size(16)));
typedef $output result __attribute__((vector_size(32)));
result widen(source a) { return __builtin_ia32_pmov$sign${shape}256(a); }
EOF
        for mode in -m64 -m32; do
            reject "$src" -mavx2 "$mode" -mavx -mno-avx2
            accept "$src" "vpmov$sign$shape" "$mode" -mavx2
        done
    done
done

echo "CHECK: malformed SIMD builtin operands"
# Native builtins must reject scalar or wrong-width operands before codegen.
cat >"$tmp/vtest_wrong_shape.c" <<'EOF'
typedef float v4sf __attribute__((vector_size(16)));
int wrong(v4sf a) { return __builtin_ia32_vtestzps256(a, a); }
EOF
cat >"$tmp/ptest_wrong_shape.c" <<'EOF'
typedef float v8sf __attribute__((vector_size(32)));
int wrong(v8sf a) { return __builtin_ia32_ptestz256(a, a); }
EOF
cat >"$tmp/widen_wrong_shape.c" <<'EOF'
typedef char v32qi __attribute__((vector_size(32)));
typedef short v16hi __attribute__((vector_size(32)));
v16hi wrong(v32qi a) { return __builtin_ia32_pmovsxbw256(a); }
EOF
for mode in -m64 -m32; do
    reject vtest_wrong_shape.c 'requires two' "$mode" -mavx
    reject ptest_wrong_shape.c 'requires two 256-bit 64-bit integer' "$mode" -mavx
    reject widen_wrong_shape.c 'requires a 128-bit vector' "$mode" -mavx2
done

echo "CHECK: AVX-512 subset and function-local gates"
# AVX-512 permissions follow the architectural subset conjunction, including
# EVEX.128/256 VL encodings. The test operations are public wrappers so this
# checks the same generic builtin path real headers use.
cat >"$tmp/avx512_bw_vl.c" <<'EOF'
#include <immintrin.h>
__mmask16 cmp_u8(__m128i a, __m128i b) { return _mm_cmp_epu8_mask(a, b, _MM_CMPINT_EQ); }
EOF
cat >"$tmp/avx512_ternlog_vl.c" <<'EOF'
#include <immintrin.h>
__m128i tern(__m128i a, __m128i b, __m128i c) { return _mm_ternarylogic_epi32(a, b, c, 0x96); }
EOF
cat >"$tmp/avx512_maskload_bw_vl.c" <<'EOF'
#include <immintrin.h>
__m256i load(const void *p, __mmask32 k) { return _mm256_maskz_loadu_epi8(k, p); }
EOF
cat >"$tmp/avx512_f_qword.c" <<'EOF'
#include <immintrin.h>
__m512i absq(__m512i a) { return _mm512_abs_epi64(a); }
EOF
cat >"$tmp/avx512_bitalg.c" <<'EOF'
#include <immintrin.h>
__m512i pop8(__m512i a) { return _mm512_popcnt_epi8(a); }
EOF
cat >"$tmp/avx512_vpopcnt.c" <<'EOF'
#include <immintrin.h>
__m512i pop32(__m512i a) { return _mm512_popcnt_epi32(a); }
EOF
cat >"$tmp/avx512_vnni.c" <<'EOF'
#include <immintrin.h>
__m512i dot(__m512i a, __m512i b, __m512i c) { return _mm512_dpbusd_epi32(c, a, b); }
EOF
cat >"$tmp/avx512_fma.c" <<'EOF'
#include <immintrin.h>
__m512 fma512f(__m512 a, __m512 b, __m512 c) { return _mm512_fmadd_ps(a, b, c); }
__m512d fma512d(__m512d a, __m512d b, __m512d c) { return _mm512_fmadd_pd(a, b, c); }
EOF
cat >"$tmp/avx512_fma_runtime.c" <<'EOF'
#include <immintrin.h>
__attribute__((noinline)) static float f32(float a, float b, float c) {
    /* Use vector initializers: the feature-gate test should depend only on
       the FMA helpers under test, not on optional broadcast helper coverage. */
    __m512 x = {a,a,a,a,a,a,a,a,a,a,a,a,a,a,a,a};
    __m512 y = {b,b,b,b,b,b,b,b,b,b,b,b,b,b,b,b};
    __m512 z = {c,c,c,c,c,c,c,c,c,c,c,c,c,c,c,c};
    return _mm512_fmadd_ps(x, y, z)[0];
}
__attribute__((noinline)) static double f64(double a, double b, double c) {
    __m512d x = {a,a,a,a,a,a,a,a};
    __m512d y = {b,b,b,b,b,b,b,b};
    __m512d z = {c,c,c,c,c,c,c,c};
    return _mm512_fmadd_pd(x, y, z)[0];
}
int main(void) {
    if (!__builtin_cpu_supports("avx512f")) return 77;
    volatile float a = 0x1.000002p0f, b = 0x1.fffffcp-1f, c = -1.0f;
    volatile double x = 0x1.0000000000001p0, y = 0x1.ffffffffffffep-1, z = -1.0;
    return f32(a, b, c) == -0x1p-46f && f64(x, y, z) == -0x1p-104 ? 0 : 1;
}
EOF
reject avx512_bw_vl.c -mavx512bw -mno-avx512vl -march=x86-64
reject avx512_bw_vl.c -mavx512vl -mno-avx512bw -march=x86-64
accept avx512_bw_vl.c vpcmpub -mavx512bw -mavx512vl
accept avx512_bw_vl.c vpcmpub -mavx512bw -mavx512vl -mno-avx512bw -mavx512bw
reject avx512_bw_vl.c 'not implemented for i686' -m32 -mavx512bw -mavx512vl
reject avx512_ternlog_vl.c -mavx512f -mno-avx512vl -march=x86-64
accept avx512_ternlog_vl.c vpternlogd -mavx512f -mavx512vl
reject avx512_maskload_bw_vl.c -mavx512bw -mno-avx512vl -march=x86-64
accept avx512_maskload_bw_vl.c vmovdqu8 -mavx512bw -mavx512vl
reject avx512_f_qword.c -mavx512f -march=x86-64
accept avx512_f_qword.c vpabsq -march=x86-64 -mavx512f -mno-avx512dq
reject avx512_bitalg.c -mavx512f -mno-avx512bitalg
accept avx512_bitalg.c vpopcntb -mavx512bitalg
reject avx512_vpopcnt.c -mavx512f -mno-avx512vpopcntdq
accept avx512_vpopcnt.c vpopcntd -mavx512vpopcntdq
reject avx512_vnni.c -mavx512f -mno-avx512vnni
accept avx512_vnni.c vpdpbusd -mavx512vnni
# EVEX FMA belongs to AVX512F; VEX FMA remains FMA3 and is not conflated.
reject avx512_fma.c -mavx512f -march=x86-64
accept avx512_fma.c vfmadd -mavx512f

# Function-local FMA permission is independent of -ffp-contract; local AVX-512
# subset grants must work without leaking into a neighboring baseline function.
cat >"$tmp/local_fma.c" <<'EOF'
#include <immintrin.h>
__attribute__((target("fma"))) __m256 f(__m256 a, __m256 b, __m256 c) { return _mm256_fmadd_ps(a, b, c); }
EOF
accept local_fma.c vfmadd -march=x86-64
cat >"$tmp/local_fma_no_avx.c" <<'EOF'
#include <immintrin.h>
__attribute__((target("fma,no-avx"))) __m256 f(__m256 a, __m256 b, __m256 c) { return _mm256_fmadd_ps(a, b, c); }
EOF
reject local_fma_no_avx.c -mfma -march=x86-64
# Disabling AVX-512F inside one function must not revoke unrelated SSE
# permission from the translation unit.
cat >"$tmp/local_no_avx512f_preserves_sse.c" <<'EOF'
#include <xmmintrin.h>
__attribute__((target("no-avx512f"))) __m128 f(__m128 a, __m128 b) { return _mm_add_ps(a, b); }
EOF
accept local_no_avx512f_preserves_sse.c addps -march=x86-64
cat >"$tmp/local_bw_vl.c" <<'EOF'
#include <immintrin.h>
__attribute__((target("avx512bw,avx512vl"))) __mmask16 f(__m128i a, __m128i b) { return _mm_cmp_epu8_mask(a,b,_MM_CMPINT_EQ); }
EOF
accept local_bw_vl.c vpcmpub -march=x86-64
cat >"$tmp/local_bw_denied.c" <<'EOF'
#include <immintrin.h>
__attribute__((target("no-avx512bw"))) __mmask16 f(__m128i a, __m128i b) { return _mm_cmp_epu8_mask(a,b,_MM_CMPINT_EQ); }
EOF
reject local_bw_denied.c -mavx512bw -march=x86-64 -mavx512bw -mavx512vl
# A function's options apply in order through GCC 16.2's implication graph
# (`isa::function_feature_bits`): AVX512BMM brings AVX512BW and AVX512F, a
# later `no-avx512bw` takes BW away, and `no-avx2` every AVX-512 subset.
# Public intrinsics only: an internal `__lccc_*` name would be refused by GCC
# for being undeclared, a fake agreement.
cat >"$tmp/local_bmm_implies_bw.c" <<'EOF'
#include <immintrin.h>
__attribute__((target("avx512bmm"))) __m512i f(__m512i a, __m512i b) { return _mm512_add_epi8(a, b); }
EOF
accept local_bmm_implies_bw.c vpaddb -march=x86-64
accept local_bmm_implies_bw.c vpaddb -march=x86-64 -O0
# The 512-bit intrinsics are `always_inline` bodies (lcccsimd.h) that a
# `-march=x86-64` unit cannot check where they are written: their requirement
# is deferred to the function they inline into (`X86IsaNeeds`). A function
# without the grant is GCC 16.2's "inlining failed in call to 'always_inline'
# ...: target specific option mismatch" at every optimization level, and a
# unit that merely includes the header compiles.
cat >"$tmp/plain_512.c" <<'EOF'
#include <immintrin.h>
__m512i f(__m512i a, __m512i b) { return _mm512_add_epi8(a, b); }
EOF
reject plain_512.c "inlining failed in call to 'always_inline'" -march=x86-64
reject plain_512.c "inlining failed in call to 'always_inline'" -march=x86-64 -O0
accept plain_512.c vpaddb -march=x86-64 -mavx512bw
cat >"$tmp/local_bw_512.c" <<'EOF'
#include <immintrin.h>
__attribute__((target("avx512bw"))) __m512i f(__m512i a, __m512i b) { return _mm512_add_epi8(a, b); }
int g(int x) { return x + 1; }
EOF
accept local_bw_512.c vpaddb -march=x86-64
accept local_bw_512.c vpaddb -march=x86-64 -O0
# lccc extension (GCC refuses the helper itself): a plain `always_inline`
# helper hands the requirement on, as lcccsimd.h's own wrappers do, and is
# checked where it finally lands.
cat >"$tmp/nested_512.c" <<'EOF'
#include <immintrin.h>
static inline __attribute__((always_inline)) __m512i h(__m512i a, __m512i b) { return _mm512_add_epi8(a, b); }
__attribute__((target("avx512bw"))) __m512i f(__m512i a, __m512i b) { return h(a, b); }
EOF
accept nested_512.c vpaddb -march=x86-64
accept nested_512.c vpaddb -march=x86-64 -O0
cat >"$tmp/nested_512_plain.c" <<'EOF'
#include <immintrin.h>
static inline __attribute__((always_inline)) __m512i h(__m512i a, __m512i b) { return _mm512_add_epi8(a, b); }
__m512i f(__m512i a, __m512i b) { return h(a, b); }
EOF
reject nested_512_plain.c "in function 'f'" -march=x86-64
reject nested_512_plain.c "in function 'f'" -march=x86-64 -O0
cat >"$tmp/local_bmm_no_bw.c" <<'EOF'
#include <immintrin.h>
__attribute__((target("avx512bmm,no-avx512bw"))) __m512i f(__m512i a, __m512i b) { return _mm512_add_epi8(a, b); }
EOF
reject local_bmm_no_bw.c -mavx512bw -march=x86-64
cat >"$tmp/local_bmm_undone.c" <<'EOF'
#include <immintrin.h>
__attribute__((target("avx512bmm,no-avx512bmm"))) __m512i f(__m512i a, __m512i b) { return _mm512_add_epi8(a, b); }
EOF
accept local_bmm_undone.c vpaddb -march=x86-64
cat >"$tmp/local_f_no_avx2.c" <<'EOF'
#include <immintrin.h>
__attribute__((target("avx512f,no-avx2"))) __m512i f(__m512i a, __m512i b) { return _mm512_add_epi32(a, b); }
EOF
reject local_f_no_avx2.c -mavx512f -march=x86-64
# AES, PCLMUL and GFNI keep their bit under a later `no-sse2` but GCC's
# builtin masks also require SSE2; an `aes` after `no-sse2` grants it back.
cat >"$tmp/local_aes_no_sse2.c" <<'EOF'
#include <immintrin.h>
__attribute__((target("aes,no-sse2"))) __m128i f(__m128i a, __m128i b) { return _mm_aesenc_si128(a, b); }
EOF
reject local_aes_no_sse2.c "SSE2 (-msse2)" -march=x86-64
cat >"$tmp/local_no_sse2_aes.c" <<'EOF'
#include <immintrin.h>
__attribute__((target("no-sse2,aes"))) __m128i f(__m128i a, __m128i b) { return _mm_aesenc_si128(a, b); }
EOF
accept local_no_sse2_aes.c aesenc -march=x86-64
cat >"$tmp/local_gfni_no_sse2.c" <<'EOF'
#include <immintrin.h>
__attribute__((target("gfni,no-sse2"))) __m128i f(__m128i a, __m128i b) { return _mm_gf2p8mul_epi8(a, b); }
EOF
reject local_gfni_no_sse2.c -mgfni -march=x86-64
cat >"$tmp/local_fma_no_leak.c" <<'EOF'
#include <immintrin.h>
__attribute__((target("fma"))) __m256 f(__m256 a, __m256 b, __m256 c) { return _mm256_fmadd_ps(a,b,c); }
__m256 g(__m256 a, __m256 b, __m256 c) { return _mm256_fmadd_ps(a,b,c); }
EOF
reject local_fma_no_leak.c -mfma -march=x86-64

# GCC 16.2 is the authoritative verdict for feature flags, including each
# independent subset and its VL conjunction. Older system GCC is not used as
# an AVX-512 semantic oracle; run the exact compiler when the script is given.
if "$gcc_bin" -dumpfullversion 2>/dev/null | grep -x '16.2.0' >/dev/null; then
    # The scalar target flags are a dependency graph, not independent bits.
    # Compare the complete AVX512 macro set for subset grants, prerequisite
    # revocation, and re-grant order against the pinned GCC 16.2 oracle.
    compare_avx512_macros() {
        "$ccc" "$@" -dM -E -x c /dev/null | awk '/^#define __AVX512/ { print }' | sort >"$tmp/lccc-avx512-macros"
        "$gcc_bin" "$@" -dM -E -x c /dev/null | awk '/^#define __AVX512/ { print }' | sort >"$tmp/gcc-avx512-macros"
        diff -u "$tmp/gcc-avx512-macros" "$tmp/lccc-avx512-macros" ||
            fail "AVX-512 predefined macros differ from GCC for flags: $*"
    }
    compare_avx512_macros -march=x86-64 -mavx512bmm
    compare_avx512_macros -march=x86-64 -mavx512bmm -mno-avx512bmm
    compare_avx512_macros -march=x86-64 -mavx512f -mavx512bmm -mno-avx512bmm
    compare_avx512_macros -march=x86-64 -mavx512bw -mavx512bmm -mno-avx512bmm
    compare_avx512_macros -march=x86-64 -mavx512bmm -mno-avx512bw
    compare_avx512_macros -march=x86-64 -mavx512vbmi -mno-avx512bw
    compare_avx512_macros -march=x86-64 -mavx512bf16
    compare_avx512_macros -march=x86-64 -mavx512fp16
    compare_avx512_macros -march=x86-64 -mavx512vbmi
    compare_avx512_macros -march=x86-64 -mavx512vbmi2
    compare_avx512_macros -march=x86-64 -mavx512bitalg
    compare_avx512_macros -march=x86-64 -mavx512vp2intersect
    compare_avx512_macros -march=x86-64 -mavx512vp2intersect -mno-avx512dq
    compare_avx512_macros -march=x86-64 -mavx512vbmi -mno-avx512f
    compare_avx512_macros -march=x86-64 -mavx512vbmi -mno-avx512f -mavx512vbmi

    for src in avx512_bw_vl.c avx512_ternlog_vl.c avx512_maskload_bw_vl.c avx512_f_qword.c avx512_bitalg.c avx512_vpopcnt.c avx512_vnni.c avx512_fma.c; do
        compare "$src" -march=x86-64
        compare "$src" -march=x86-64 -mavx512f -mavx512bw -mavx512dq -mavx512vl -mavx512bitalg -mavx512vpopcntdq -mavx512vnni
    done
    compare avx512_bw_vl.c -march=x86-64 -mavx512f -mavx512vl
    compare avx512_bw_vl.c -march=x86-64 -mavx512f -mavx512bw
    compare avx512_bw_vl.c -march=x86-64 -mavx512bw -mavx512vl
    compare avx512_f_qword.c -march=x86-64 -mavx512f -mno-avx512dq
    compare avx512_vnni.c -march=x86-64 -mavx512f -mno-avx512vnni
    compare local_fma.c -march=x86-64
    compare local_fma_no_avx.c -march=x86-64
    compare local_fma_no_leak.c -march=x86-64
    compare local_bw_vl.c -march=x86-64
    compare local_bw_denied.c -march=x86-64 -mavx512bw -mavx512vl
    for src in local_bmm_implies_bw.c local_bmm_no_bw.c local_bmm_undone.c local_f_no_avx2.c \
               local_aes_no_sse2.c local_no_sse2_aes.c local_gfni_no_sse2.c; do
        compare "$src" -march=x86-64
    done

    "$ccc" -O2 -mavx512f -ffp-contract=off "$tmp/avx512_fma_runtime.c" -o "$tmp/lccc-avx512-fma"
    "$gcc_bin" -O2 -mavx512f -ffp-contract=off "$tmp/avx512_fma_runtime.c" -o "$tmp/gcc-avx512-fma"
    if "$tmp/lccc-avx512-fma"; then
        lccc_rc=0
    else
        lccc_rc=$?
    fi
    if [ "$lccc_rc" -eq 77 ]; then
        echo "SKIP: host CPU does not advertise AVX512F; FMA runtime fixture compiled with both compilers"
    else
        if "$tmp/gcc-avx512-fma"; then
            gcc_rc=0
        else
            gcc_rc=$?
        fi
        [ "$lccc_rc" -eq 0 ] && [ "$gcc_rc" -eq 0 ] ||
            fail "AVX512F fused multiply-add exact-rounding runtime: lccc=$lccc_rc gcc=$gcc_rc"
    fi
fi

if [ "$host_gaps" -gt 0 ]; then
    # Report the skips so a shrinking oracle window is visible rather than
    # silent: the gate still proves every cell it could measure.
    echo "note: $host_gaps oracle comparison(s) skipped (this host cannot preprocess the probe in that mode)"
fi
# Snippet control: a diagnostic inside a USER macro names no internal helper,
# so its source snippet and caret line must still be printed. The suppression
# in render_snippet must not over-reach onto ordinary macro diagnostics.
printf '%s\n' '#define ADD(a, b) ((a) + (b) + undefined_name)' \
    'int f(int x) { return ADD(x, 2); }' > "$tmp/macro_snippet_control.c"
# The compile is an `if` condition on purpose: a failing command outside a
# condition fires the top-level ERR trap, and this rejection is the expected
# outcome.
if out=$("$ccc" -O0 -c "$tmp/macro_snippet_control.c" -o /dev/null 2>&1); then
    fail "macro snippet control compiled; it must be rejected"
fi
[ "$(grep -c '^ *\^' <<<"$out")" -ge 1 ] ||
    { printf '%s\n' "$out" >&2; fail "macro snippet control: the caret line was suppressed"; }
echo "PASS: ISA-sensitive intrinsics are gated on the permitted feature set, oracle-checked"

# Legacy SSE1 / SSE2 permission, exact instruction ceiling and native ABI legs.
python3 "$repo/tests/regression/check_legacy_sse_permissions.py" --lccc "$ccc"
python3 "$repo/tests/regression/check_legacy_sse_native.py" --lccc "$ccc"
