struct S { int a; };
void da(struct { int a; } s);
void da(struct { int a; } s) { (void)s; }
