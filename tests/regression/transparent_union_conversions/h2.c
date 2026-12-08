void f(union { void *p; int i; } __attribute__((transparent_union)) u); void (*fp)(void *) = f; void (*gp)(int) = f;
