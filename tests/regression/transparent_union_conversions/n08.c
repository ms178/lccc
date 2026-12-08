union U { char c[8]; void *p; } __attribute__((transparent_union)); void f(union U u); void (*fp)(void *, int) = f;
