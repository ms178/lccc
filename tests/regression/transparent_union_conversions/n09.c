union U { void *p; int i; } __attribute__((transparent_union)); void f(union U u); void (*fp)(void *, void *) = f;
