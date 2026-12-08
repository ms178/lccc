union U { void *p; } __attribute__((transparent_union));
void f(union { void *p; } *q) { (void)q; }
void g(union { void *p; } __attribute__((transparent_union)) *q) { (void)q; }
int main(void) { return 0; }
