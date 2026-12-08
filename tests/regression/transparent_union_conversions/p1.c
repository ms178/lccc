typedef union { void *p; int i; } U1 __attribute__((transparent_union));
void g1(U1);
void (*fp1)(void *) = g1;
