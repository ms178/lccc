union U { void *p; long l; } __attribute__((transparent_union)); void f(union U u); void (*fp)(_Atomic(void) *) = f;
