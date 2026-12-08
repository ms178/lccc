typedef union { int i; void *p; } U2 __attribute__((transparent_union));
void g2(U2);
void (*fp2)(int) = g2;
