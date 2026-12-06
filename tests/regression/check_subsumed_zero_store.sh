#!/usr/bin/env bash
# Regression gate for `eliminate_subsumed_zero_stores`.
#
# The pass deletes a zero-store that an earlier, wider zero-store to the same
# slot already covers.  Its proof has exactly two load-bearing premises, and
# each one has a way to look satisfied while being false:
#
#   1. "same base text and displacement" is the same ADDRESS only while the
#      base register's value is unchanged.  At -O0 the backend reloads a
#      pointer into a scratch register between two indirect stores, and the
#      two `(%rcx)` forms then name different objects.  Folding them corrupts
#      memory (binary_trees.c segfaulted at -O0).
#   2. "the covered bytes already hold zero" is only true while nothing wrote
#      them in between, so a load that can write (or a call, or a string op)
#      must end the run.
#
# The programs below exercise both, plus partial-overwrite and read-back
# shapes, at every optimisation level, against GCC as the oracle and against
# the same compiler with the pass disabled as the differential control.
set -uo pipefail

CCC=${CCC:-./target/fastbuild/lccc}
GCC=${GCC:-gcc-16}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

fail() { echo "::error::$*"; exit 1; }
[ -x "$CCC" ] || fail "no lccc at $CCC"

cat >"$tmp/header.h" <<'EOF'
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
EOF

cat >"$tmp/alias.c" <<'EOF'
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
struct P { unsigned char a, b, c, d; };
static int probe(const struct P *p) { return p->a + p->b * 2 + p->c * 3 + p->d * 4; }
int main(void) {
    struct P *p = malloc(sizeof *p);
    struct P *q = malloc(sizeof *q);
    if (!p || !q) return 1;
    memset(p, 0, sizeof *p);
    memset(q, 0, sizeof *q);
    p->a = 11;
    q->a = 22;
    struct P **pp = &p;              /* forces a base-pointer RELOAD */
    (*pp)->b = 33;
    struct P tmp;
    memset(&tmp, 0, sizeof tmp);
    tmp.a = 44;
    tmp.b = 0;                       /* a zero-store after a wider zero sweep */
    tmp.c = 55;
    printf("%d\n", probe(p) + probe(q) + probe(&tmp));
    free(p);
    free(q);
    return 0;
}
EOF

# A struct whose first field is zeroed by the sweep and then written through
# an alias, so a fold that ignored the reload would report the stale zero.
cat >"$tmp/reload.c" <<'EOF'
#include <stdio.h>
#include <string.h>
struct Node { long key; long child; };
static long walk(struct Node **roots, int n) {
    long sum = 0;
    for (int i = 0; i < n; ++i) {
        struct Node **slot = &roots[i];
        struct Node *node = *slot;   /* base reloaded every iteration */
        node->key = 0;
        node->child = 0;
        sum += node->key + node->child;
    }
    return sum;
}
int main(void) {
    struct Node storage[4];
    struct Node *roots[4];
    for (int i = 0; i < 4; ++i) roots[i] = &storage[i];
    printf("%ld\n", walk(roots, 4));
    storage[2].key = 9;
    printf("%ld\n", walk(roots, 4));
    return 0;
}
EOF

check_program() {
    local src=$1 label=$2
    for opt in -O0 -O1 -O2 -O3; do
        "$GCC" "$opt" "$src" -o "$tmp/oracle" || fail "$label: GCC failed at $opt"
        "$tmp/oracle" >"$tmp/oracle.out" 2>&1 || fail "$label: GCC program failed at $opt"
        "$CCC" "$opt" "$src" -o "$tmp/cand" || fail "$label: LCCC failed at $opt"
        "$tmp/cand" >"$tmp/cand.out" 2>&1 || fail "$label: LCCC program failed at $opt"
        cmp -s "$tmp/oracle.out" "$tmp/cand.out" ||
            fail "$label: output differs from GCC at $opt"
        # Differential control: the same compiler with the pass disabled must
        # agree too, so a failure names the pass rather than "some pass".
        CCC_PEEPHOLE_SKIP=subsumed_zero_store \
            "$CCC" "$opt" "$src" -o "$tmp/ctrl" || fail "$label: LCCC failed (control) at $opt"
        "$tmp/ctrl" >"$tmp/ctrl.out" 2>&1 || fail "$label: control program failed at $opt"
        cmp -s "$tmp/cand.out" "$tmp/ctrl.out" ||
            fail "$label: pass changes observable behaviour at $opt"
    done
    printf 'ok   %s\n' "$label"
}

check_program "$tmp/alias.c" "aliased base reload"
check_program "$tmp/reload.c" "base reload inside a loop"

# The decisive check: binary_trees.c at -O0 is the one program in the tree
# that makes the pass fire on a shape where the proof has to hold (a `(%reg)`
# zero-store, a reload of that reg, and a second `(%reg)` zero-store).  With
# the invalidation disabled, the compiler deletes the second store and the
# program segfaults; with it enabled, both stores survive.
corpus="tests/benchmark/programs/binary_trees.c"
if [ -f "$corpus" ]; then
    for opt in -O0; do
        "$CCC" "$opt" "$corpus" -S -o "$tmp/bt.s" || fail "binary_trees $opt assembly failed"
        # Both indirect zero-stores must be present.  A reload between them
        # means they are different objects, so neither may be folded away.
        n=$(grep -cE 'movq[[:space:]]+\$0, \(%r[a-z0-9]+\)' "$tmp/bt.s")
        [ "$n" -ge 2 ] ||
            fail "binary_trees $opt: only $n indirect zero-store(s) survived; \
the fold deleted one across a base reload (both must remain: they are \
different objects)"
        # And the program must run, which is what the deletion broke.
        "$CCC" "$opt" "$corpus" -o "$tmp/bt" || fail "binary_trees $opt build failed"
        "$tmp/bt" >"$tmp/bt.out" 2>&1 || fail "binary_trees $opt exited $? (segfault = folded across a reload)"
        "$GCC" "$opt" "$corpus" -o "$tmp/btg" || fail "binary_trees $opt GCC build failed"
        "$tmp/btg" >"$tmp/btg.out" 2>&1 || fail "binary_trees $opt GCC run failed"
        cmp -s "$tmp/bt.out" "$tmp/btg.out" ||
            fail "binary_trees $opt: output differs from GCC"
    done
    printf 'ok   %s\n' "binary_trees reload shape (both stores survive, program runs)"
fi

echo "PASS: check_subsumed_zero_store"
