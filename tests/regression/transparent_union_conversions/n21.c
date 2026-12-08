union U { int a[2]; long l; } __attribute__((transparent_union)); void f(union U u); void (*fp)(long *) = f;
