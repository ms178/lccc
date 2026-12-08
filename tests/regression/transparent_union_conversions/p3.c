typedef union { void *p; int i; } U3 __attribute__((transparent_union));
void g3(void *);
void (*fp3)(U3) = g3;
