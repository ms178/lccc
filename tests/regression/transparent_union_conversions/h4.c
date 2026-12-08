void f(union { void *p; int i; } __attribute__((transparent_union)) u); void (*fp)(union { void *p; int i; } __attribute__((transparent_union))) = f;
