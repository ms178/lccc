/* A transparent union whose first member is an array (`char c[8]`): the
 * parameter is passed as that member, so `f(buf)` and `f((void *)buf)` both
 * hand the callee the address of `buf` (GCC 16.2 and LCCC agree at -O0/-O2).
 * Also converts `f` to `void (*)(void *)`, which GCC 16.2 accepts. */
static char buf[8];
static int seen_ok;

static void f(union { char c[8]; void *p; } __attribute__((transparent_union)) u) {
    seen_ok = (u.p == (void *)buf);
}

static void (*fp)(void *) = (void (*)(void *))f;

int main(void) {
    f(buf);
    if (!seen_ok) return 1;
    f((void *)buf);
    if (!seen_ok) return 2;
    seen_ok = 0;
    fp((void *)buf);
    if (!seen_ok) return 3;
    return 0;
}
