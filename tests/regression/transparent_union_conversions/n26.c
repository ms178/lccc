union U { void *p; long l; } __attribute__((transparent_union)); void f(union U u, int k); void (*fp)(void *) = f;
