typedef union { int i; void *p; } U5 __attribute__((transparent_union));
void g5(U5);
void (*fp5)(void *) = (void (*)(void*))g5;
