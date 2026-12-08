typedef union { void *p; int i; } T __attribute__((transparent_union)); void f(T u); void (*fp)(union { void *p; int i; } __attribute__((transparent_union))) = f;
