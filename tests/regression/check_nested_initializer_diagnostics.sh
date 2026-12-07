#!/usr/bin/env bash
# Nested initializers take the constraint of their own subobject.
#
# WHY: before this check, a nested subobject was never judged by the
# assignment rules. `int *p[2] = { 1 };` and `struct S { int *p; } s = { 1 };`
# compiled silently, a string initialized an `int` array element, a record of
# another tag was accepted as a whole object (`struct S s = t;` with `t` a
# `struct T`), and the one error a record mismatch deserves was reported twice
# (once as "not constant", once as "incompatible types").
#
# Expectations were measured with gcc-16 (x86-64, -c): every reject row fails
# with exactly one `error:` line, every accept row compiles. The one divergence
# is recorded at the end of this file.
set -uo pipefail
CCC=${CCC:-./target/fastbuild/lccc}
TMP=${TMPDIR:-/tmp}/lccc-nestinit.$$
trap 'rm -rf "$TMP"' EXIT
mkdir -p "$TMP"
fail=0

reject() { # reject <case> <source>
    local name=$1 src=$2 out errors rc
    printf '%s\n' "$src" >"$TMP/t.c"
    out=$("$CCC" -c -o /dev/null "$TMP/t.c" 2>&1)
    rc=$?
    errors=$(printf '%s\n' "$out" | grep -cE ':[0-9]+:[0-9]+: error:')
    if [[ $rc -eq 0 || $errors -ne 1 ]]; then
        echo "FAIL reject $name: rc=$rc errors=$errors (want rc!=0, 1 error)"
        printf '%s\n' "$out" | head -4
        fail=1
    fi
}

accept() { # accept <case> <source>
    local name=$1 src=$2 out rc
    printf '%s\n' "$src" >"$TMP/t.c"
    out=$("$CCC" -c -o /dev/null "$TMP/t.c" 2>&1)
    rc=$?
    if [[ $rc -ne 0 ]]; then
        echo "FAIL accept $name: rc=$rc"
        printf '%s\n' "$out" | head -4
        fail=1
    fi
}

# A string or array into a subobject of another element type.
reject str_into_int_array_member 'struct V { int s[4]; } v = { "abc" };'
reject str_into_int_array_member_braced 'struct V { int s[4]; } v = { { "abc" } };'
reject str_into_int_2d 'int a[2][4] = { "abc" };'
reject str_into_int_array 'int a[2] = { "abc" };'
reject str_into_int_2d_local 'void f(void) { int a[2][4] = { "abc" }; }'
reject str_into_int_member_local 'struct V { int s[4]; }; int f(void) { struct V v = { "abc" }; return v.s[0]; }'
reject str_into_int_member_static 'struct V { int s[4]; }; int f(void) { static struct V v = { "abc" }; return 0; }'
# A record into a subobject that is an array or a scalar.
reject rec_into_int_array 'struct S { int x; }; int a[2] = { (struct S){1} };'
reject rec_into_char_array_member 'struct S { int x; }; struct W { char s[4]; } w = { (struct S){1} };'
reject rec_into_int_member 'struct S { int x; }; struct W { int a; } w = { (struct S){1} };'
# A record of another tag, nested or whole (one error, not two).
reject rec_other_tag_nested 'struct S { int x; }; struct T { int x; }; struct W { struct S s; } w = { (struct T){1} };'
reject rec_other_tag_whole 'struct S { int x; }; struct T { int x; }; struct T t; struct S s = t;'
reject rec_other_tag_assign 'struct S { int x; }; struct T { int x; }; struct T t; struct S s; void f(void) { s = t; }'
# An integer that is not a null pointer constant into a pointer subobject.
reject int_into_ptr_array 'int *p[2] = { 1 };'
reject int_into_ptr_member 'struct S { int *p; } s = { 1 };'
reject int_into_ptr_first_member 'struct S { struct S *next; int x; }; struct S b = { 1 };'
reject int_hex_into_ptr_member 'struct S { int *p; } s = { 0x10 };'
# A pointer to another pointee type.
reject ptr_other_pointee 'int *q[2] = { (char *)0 };'

# A string takes a pointer element through brace elision, and a matching
# array as a whole.
accept str_into_ptr_2d_elided 'char *pa[2][3] = { "abc" };'
accept str_into_ptr_2d_elided_local 'void f(void) { char *pa[2][3] = { "abc" }; }'
accept str_into_ptr_array 'char *a[2] = { "abc", "x" };'
accept str_into_ptr_member 'struct W { char *p; } w = { "abc" };'
accept wstr_into_int_array 'int w[4] = { L"ab" };'
accept str_into_char_2d 'char a[2][4] = { "abc", "xyz" };'
accept str_into_char_member 'struct U { char s[4]; } u = { "abc" };'
accept str_into_char_array 'char s[4] = { "abc" };'
accept str_into_char_array_local 'void f(void) { char s[4] = { "abc" }; }'
# The same record type, nested or whole.
accept rec_same_type_nested 'struct S { int x; }; struct W { struct S s; } w = { (struct S){1} };'
accept rec_same_type_local 'struct S { int x; }; void f(void) { struct S a; struct S b = a; (void)b; }'
accept rec_anon_typedef_local 'void f(void) { typedef struct { int x; } T; T a; T b = a; (void)b; }'
# A null pointer constant, and a pointer of the element type.
accept null_into_ptr_member 'struct S { int *p; } s = { 0 };'
accept null_into_ptr_array 'int *p[2] = { 0 };'
accept brace_elision_mixed 'struct S { int *p; int a[2]; } s = { 0, { 1, 2 } };'
accept void_ptr_into_ptr_member 'struct S { int *p; } s = { (void *)0 };'

if [[ $fail -ne 0 ]]; then
    echo "check_nested_initializer_diagnostics: FAIL"
    exit 1
fi
echo "check_nested_initializer_diagnostics: PASS"

# Divergence, measured and kept: gcc-16 prints a second message for a string
# address initializing an `int` at file scope ("initializer element is not
# computable at load time") after the int-conversion error. lccc prints the
# conversion error only, because the initializer is already rejected. Both
# reject the program with exit status 1.
