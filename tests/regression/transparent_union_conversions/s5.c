union U { int i; void *p; } __attribute__((transparent_union)); void f(union U u); void (*fp)(void *) = f;
