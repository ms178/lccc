/* A deliberately small executable oracle for the four-target value gate.
 * This is NOT a libc implementation or a timing reference. Native correctness
 * is also checked independently against actual libc by check_library_fold.py.
 * Only the documented three formatting shapes and zero-element I/O are used;
 * unsupported operations trap, rather than silently pretending to succeed.
 * Build separately at -O0 -fno-builtin so neither tested arm can inline it. */
typedef __SIZE_TYPE__ size_t;
typedef unsigned char byte;

size_t strlen(const char *s) {
    size_t n = 0;
    while (s[n]) { ++n; }
    return n;
}
size_t strnlen(const char *s, size_t bound) {
    size_t n = 0;
    while (n < bound && s[n]) { ++n; }
    return n;
}
char *strchr(const char *s, int needle) {
    byte ch = (byte)needle;
    for (;;) {
        if ((byte)*s == ch) { return (char *)s; }
        if (!*s) { return 0; }
        ++s;
    }
}
char *strrchr(const char *s, int needle) {
    char *last = 0;
    byte ch = (byte)needle;
    for (;;) {
        if ((byte)*s == ch) { last = (char *)s; }
        if (!*s) { return last; }
        ++s;
    }
}
void *memchr(const void *data, int needle, size_t n) {
    const byte *s = data;
    for (size_t i = 0; i < n; ++i) {
        if (s[i] == (byte)needle) { return (void *)(s + i); }
    }
    return 0;
}
char *strstr(const char *s, const char *needle) {
    if (!*needle) { return (char *)s; }
    for (; *s; ++s) {
        size_t n = 0;
        while (needle[n] && s[n] && needle[n] == s[n]) { ++n; }
        if (!needle[n]) { return (char *)s; }
    }
    return 0;
}
char *strpbrk(const char *s, const char *set) {
    for (; *s; ++s) {
        for (const char *p = set; *p; ++p) {
            if (*p == *s) { return (char *)s; }
        }
    }
    return 0;
}
size_t strspn(const char *s, const char *set) {
    size_t n = 0;
    while (s[n] && strchr(set, (byte)s[n])) { ++n; }
    return n;
}
size_t strcspn(const char *s, const char *set) {
    size_t n = 0;
    while (s[n] && !strchr(set, (byte)s[n])) { ++n; }
    return n;
}
int strcmp(const char *a, const char *b) {
    while (*a && *a == *b) { ++a; ++b; }
    return (byte)*a - (byte)*b;
}
int strncmp(const char *a, const char *b, size_t n) {
    for (size_t i = 0; i < n; ++i) {
        int difference = (byte)a[i] - (byte)b[i];
        if (difference || !a[i]) { return difference; }
    }
    return 0;
}
int memcmp(const void *a, const void *b, size_t n) {
    const byte *left = a, *right = b;
    for (size_t i = 0; i < n; ++i) {
        if (left[i] != right[i]) { return left[i] - right[i]; }
    }
    return 0;
}
int bcmp(const void *a, const void *b, size_t n) {
    return memcmp(a, b, n) != 0;
}
void *memcpy(void *a, const void *b, size_t n) {
    byte *d = a;
    const byte *s = b;
    for (size_t i = 0; i < n; ++i) { d[i] = s[i]; }
    return a;
}
void *memmove(void *a, const void *b, size_t n) {
    byte *d = a;
    const byte *s = b;
    if (d == s) { return a; }
    if ((size_t)d < (size_t)s) {
        for (size_t i = 0; i < n; ++i) { d[i] = s[i]; }
    } else {
        while (n) { --n; d[n] = s[n]; }
    }
    return a;
}
void *mempcpy(void *a, const void *b, size_t n) {
    memcpy(a, b, n);
    return (byte *)a + n;
}
char *strcpy(char *d, const char *s) {
    char *start = d;
    do { *d++ = *s; } while (*s++);
    return start;
}
char *stpcpy(char *d, const char *s) {
    while (*s) { *d++ = *s++; }
    *d = 0;
    return d;
}
char *strncpy(char *d, const char *s, size_t n) {
    size_t i = 0;
    for (; i < n && s[i]; ++i) { d[i] = s[i]; }
    for (; i < n; ++i) { d[i] = 0; }
    return d;
}
char *stpncpy(char *d, const char *s, size_t n) {
    size_t i = 0;
    for (; i < n && s[i]; ++i) { d[i] = s[i]; }
    size_t end = i;
    for (; i < n; ++i) { d[i] = 0; }
    return d + end;
}
char *strcat(char *d, const char *s) {
    strcpy(d + strlen(d), s);
    return d;
}
char *strncat(char *d, const char *s, size_t n) {
    size_t base = strlen(d), i = 0;
    while (i < n && s[i]) { d[base + i] = s[i]; ++i; }
    d[base + i] = 0;
    return d;
}
static int render(char *d, size_t bound, const char *fmt, __builtin_va_list args) {
    const char *text = fmt;
    byte ch = 0;
    size_t count = 0;
    int character = 0;
    if (fmt[0] == '%') {
        if (fmt[1] == 's' && !fmt[2]) {
            text = __builtin_va_arg(args, const char *);
        } else if (fmt[1] == 'c' && !fmt[2]) {
            ch = (byte)__builtin_va_arg(args, int);
            character = 1;
        } else { __builtin_trap(); }
    }
    if (character) { count = 1; }
    else { count = strlen(text); }
    if (bound) {
        size_t copied = count < bound - 1 ? count : bound - 1;
        for (size_t i = 0; i < copied; ++i) { d[i] = character ? (char)ch : text[i]; }
        d[copied] = 0;
    }
    return (int)count;
}
int sprintf(char *d, const char *fmt, ...) {
    __builtin_va_list args;
    __builtin_va_start(args, fmt);
    int count = render(d, (size_t)-1, fmt, args);
    __builtin_va_end(args);
    return count;
}
int snprintf(char *d, size_t n, const char *fmt, ...) {
    __builtin_va_list args;
    __builtin_va_start(args, fmt);
    int count = render(d, n, fmt, args);
    __builtin_va_end(args);
    return count;
}
static int stream_object;
void *tmpfile(void) { return &stream_object; }
int fclose(void *stream) {
    if (stream != &stream_object) { __builtin_trap(); }
    return 0;
}
int ferror(void *stream) { return fclose(stream); }
int feof(void *stream) { return fclose(stream); }
long ftell(void *stream) { return fclose(stream); }
size_t fread(void *p, size_t size, size_t count, void *stream) {
    (void)p;
    if (size && count) { __builtin_trap(); }
    if (stream != &stream_object) { __builtin_trap(); }
    return 0;
}
size_t fwrite(const void *p, size_t size, size_t count, void *stream) {
    (void)p;
    if (size && count) { __builtin_trap(); }
    if (stream != &stream_object) { __builtin_trap(); }
    return 0;
}
void free(void *p) {
    if (p) { __builtin_trap(); }
}
