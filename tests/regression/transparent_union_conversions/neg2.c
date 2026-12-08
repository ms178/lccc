void f(union { char c[8]; void *p; } __attribute__((transparent_union)) u);
void (*fp)(void *) = f;
