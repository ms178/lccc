union U { void *p; long l; } __attribute__((transparent_union)); void f(union U u); void (*fp)(volatile void *) = f;
