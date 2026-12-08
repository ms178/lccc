/* Conforming twin of regress_global_union_array_scalar_braces_ptr_field_init.c.
 *
 * The sibling fixture keeps the clang-accepted over-braced initializer
 * `{{{{6}}}}`, which GCC 16.2 rejects, so it can only self-check (LCCC_NO_COMPARE).
 * This twin uses the single optional brace level C11 6.7.9p11 allows around a
 * scalar, `{{6}}`, for the same global union array and the same read-back of
 * the `unsigned f4` member through `f0`.  GCC 16.2 (-pedantic: no diagnostics),
 * Clang 23.1.7 and lccc all print 6 and exit 0, so the GCC oracle now covers the
 * union-array scalar-initializer path that the sibling could not. */

int printf(const char *, ...);
typedef signed char *P;
union U {
  long long f0;
  P f1;
  unsigned f4;
} g[] = {{6}};
int main(void) {
  printf("%u\n", g[0].f4);
  return g[0].f4 != 6;
}
