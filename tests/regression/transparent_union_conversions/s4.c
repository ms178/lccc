union U { void *p; char c[16]; } __attribute__((transparent_union)); void f(union U u); void (*fp)(void *) = f;
