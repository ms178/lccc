typedef union { int i; void *p; } U4 __attribute__((transparent_union));
void g4(U4);
void (*fp4)(void *) = g4;
