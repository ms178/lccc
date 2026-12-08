void da(union { void *p; int i; } __attribute__((transparent_union)) u) { (void)u; }
void (*fp)(union { void *p; int i; } __attribute__((transparent_union))) = da;
