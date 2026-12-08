union U { void *p; long l; } __attribute__((transparent_union)); void f(int k, union U u); void (*fp)(int, void *) = f;
