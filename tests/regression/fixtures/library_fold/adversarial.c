/* Native and freestanding value controls. No expected value is obtained from
 * a folded library call. All byte domains below are exhaustively enumerated. */
typedef __SIZE_TYPE__ size_t;
#define NI __attribute__((noinline))
extern void *tmpfile(void);
extern int fclose(void *);
extern int ferror(void *);
extern int feof(void *);
extern long ftell(void *);
extern size_t fread(void *,size_t,size_t,void *);
static volatile unsigned left_effect, right_effect, size_effect;
static volatile int supplied_char = 255;

NI int byte_compare(const char *a, const char *b) {
    return __builtin_memcmp(a, b, 1);
}
NI int byte_equal_bcmp(const char *a, const char *b) {
    return __builtin_bcmp(a, b, 1) == 0;
}
NI int bounded_byte_compare(const char *a, const char *b) {
    return __builtin_strncmp(a, b, 1);
}
NI int empty_compare(const char *a) { return __builtin_strcmp(a, ""); }
NI int empty_compare_reverse(const char *a) { return __builtin_strcmp("", a); }
NI int byte_search(char *p, int c) { return __builtin_memchr(p, c, 1) == p; }
NI int empty_length(const char *p) { return __builtin_strlen(p) == 0; }
NI int empty_bounded_length(const char *p) { return __builtin_strnlen(p, 7) == 0; }
NI size_t full_length(const char *p) {
    size_t n = __builtin_strlen(p);
    return n + (n == 0);
}
NI int full_order(const char *a, const char *b) {
    int n = __builtin_memcmp(a, b, 8);
    return (n > 0) - (n < 0);
}
NI int same_word(const char *a, const char *b) { return __builtin_memcmp(a, b, 8) == 0; }
NI int different_word(const char *a, const char *b) { return __builtin_memcmp(a, b, 8) != 0; }
NI int self_set(char *p) { return __builtin_strpbrk(p, p) == p; }
NI size_t self_span(char *p) { return __builtin_strspn(p, p); }
NI size_t self_reject(char *p) { return __builtin_strcspn(p, p); }
NI int emit_character(char *p, int c) { return __builtin_sprintf(p, "%c", c); }
NI int emit_bounded_character(char *p, int c) { return __builtin_snprintf(p, 1, "%c", c); }
NI int observed_char(void) { ++right_effect; return supplied_char; }

NI int argument_effects(char *p, const char *q) {
    left_effect = right_effect = size_effect = 0;
    if (__builtin_memchr((++left_effect, p), (++right_effect, 97), (++size_effect, 0))) { return 1; }
    if (left_effect != 1 || right_effect != 1 || size_effect != 1) { return 2; }
    left_effect = 0;
    if (__builtin_strnlen((++left_effect, p), 0) != 0 || left_effect != 1) { return 3; }
    left_effect = 0;
    if (__builtin_mempcpy((++left_effect, p), q, 0) != p || left_effect != 1) { return 4; }
    left_effect = right_effect = 0;
    if (__builtin_snprintf((++left_effect, (char *)0), 0, "%c", observed_char()) != 1) { return 5; }
    if (left_effect != 1 || right_effect != 1) { return 6; }
    left_effect = 0;
    __builtin_free((++left_effect, (void *)0));
    if (left_effect != 1) { return 7; }
    right_effect = 0;
    if (__builtin_sprintf(p, "%c", observed_char()) != 1 || right_effect != 1) { return 8; }
    if ((unsigned char)p[0] != 255 || p[1] != 0) { return 9; }
    void *stream = tmpfile();
    if (!stream) { return 10; }
    left_effect = right_effect = size_effect = 0;
    if (fread((++left_effect,p),(++size_effect,12),(++right_effect,0),stream)) { return 11; }
    if (left_effect != 1 || size_effect != 1 || right_effect != 1) { return 12; }
    left_effect = right_effect = size_effect = 0;
    if (__builtin_fwrite((++left_effect,p),(++size_effect,12),(++right_effect,0),stream)) { return 13; }
    if (left_effect != 1 || size_effect != 1 || right_effect != 1) { return 14; }
    if (ferror(stream) || feof(stream) || ftell(stream) || fclose(stream)) { return 15; }
    return 0;
}

int main(void) {
    char a[32] = {0}, b[32] = {0}, out[4] = {0};
    for (unsigned x = 0; x < 256; ++x) {
        a[0] = (char)x;
        if (empty_compare(a) != (int)x || empty_compare_reverse(a) != -(int)x) { return 1; }
        if (empty_length(a) != (x == 0) || empty_bounded_length(a) != (x == 0)) { return 2; }
        if (full_length(a) != 1 || self_set(a) != (x != 0)) { return 3; }
        if (self_span(a) != (x != 0) || self_reject(a) != 0) { return 4; }
        for (unsigned y = 0; y < 256; ++y) {
            b[0] = (char)y;
            int want = (int)x - (int)y;
            if (byte_compare(a, b) != want || bounded_byte_compare(a, b) != want) { return 5; }
            if (byte_equal_bcmp(a,b) != (x == y)) { return 14; }
        }
        for (int c = -257; c < 512; ++c) {
            if (byte_search(a, c) != (x == (unsigned)(unsigned char)c)) { return 6; }
        }
        out[0] = out[1] = out[2] = out[3] = 90;
        if (emit_character(out, (int)x - 256) != 1 || (unsigned)(unsigned char)out[0] != x || out[1]) { return 7; }
        if (out[2] != 90 || out[3] != 90) { return 8; }
        out[0] = out[1] = 90;
        if (emit_bounded_character(out, (int)x) != 1 || out[0] || out[1] != 90) { return 9; }
    }
    for (unsigned offset = 0; offset < 8; ++offset) {
        for (unsigned mismatch = 0; mismatch <= 8; ++mismatch) {
            for (unsigned i = 0; i < 32; ++i) { a[i] = b[i] = (char)(i * 13 + 3); }
            if (mismatch < 8) { b[offset + mismatch] ^= 1; }
            if (same_word(a + offset, b + offset) != (mismatch == 8)) { return 10; }
            if (different_word(a + offset, b + offset) != (mismatch != 8)) { return 11; }
            int order = 0;
            if (mismatch < 8) {
                unsigned left = (unsigned char)a[offset + mismatch], right = (unsigned char)b[offset + mismatch];
                order = (left > right) - (left < right);
            }
            if (full_order(a + offset, b + offset) != order) { return 12; }
        }
    }
    a[0] = b[0] = 0;
    if (argument_effects(a, b)) { return 13; }
    return 0;
}
