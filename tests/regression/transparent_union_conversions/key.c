void da(union { void *p; int i; } __attribute__((transparent_union)) u);
void da(union { void *p; int i; } __attribute__((transparent_union)) u) { (void)u; }
int main(void) { return 0; }
