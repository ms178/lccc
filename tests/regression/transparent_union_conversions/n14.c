union U { void (*fn)(void); long l; } __attribute__((transparent_union)); void f(union U u); void (*fp)(void (*)(void)) = f;
