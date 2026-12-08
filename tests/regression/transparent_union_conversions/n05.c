union U { const char *p; long l; } __attribute__((transparent_union)); void f(union U u); void (*fp)(const char *) = f;
