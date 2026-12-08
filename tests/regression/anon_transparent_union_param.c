/* An anonymous union parameter spelled with __attribute__((transparent_union))
 * is passed as its first member (GCC 16.2 agrees on every line here).
 * Before the fix, lccc passed the anonymous union by value: `da(&x)` handed
 * the callee the value of x and `da(0)` dereferenced a null pointer.
 * A function naming the anonymous union converts to a function-pointer type
 * that names the same union (pr46866.c's shape). */
#include <stdio.h>

static int x = 41;
static void *seen;

static void da(union { void *p; int i; } __attribute__((transparent_union)) u) {
    seen = u.p;
}

typedef union { void *p; int i; } tu_t __attribute__((transparent_union));
static void db(tu_t u) { seen = u.p; }
static void (*fpb)(tu_t) = db;

int main(void) {
    da(&x);
    if (seen != (void *)&x) return 1;
    da(0);
    if (seen != 0) return 2;
    void *v = &x;
    da(v);
    if (seen != v) return 3;
    fpb(&x);
    if (seen != (void *)&x) return 4;
    /* A transparent union converts to a plain pointer-to-function type. */
    void (*fp_plain)(void *) = db;
    fp_plain(&x);
    if (seen != (void *)&x) return 5;
    puts("anon transparent union ok");
    return 0;
}
