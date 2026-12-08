union U { int i; float g; } __attribute__((transparent_union)); void f(union U u); void (*fp)(int) = f;
