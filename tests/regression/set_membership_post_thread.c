/* Regression test for post-jump-threading ASCII classifier chain folding
 * (empty relay peeling in set_membership) and indexed pos++ byte copy idiom.
 */
#include <stddef.h>

extern void abort(void);

static inline int is_ascii_delim(unsigned char c) {
    if (c == '<' || c == '>' || c == '&')
        return 1;
    if (c == ' ' || c == '\t' || c == '\n' || c == '\r')
        return 1;
    return 0;
}

__attribute__((noinline)) int count_delims(const unsigned char *s, size_t n) {
    int count = 0;
    for (size_t i = 0; i < n; i++) {
        unsigned char c = s[i];
        if (c == '<' || c == '>' || c == '&' || is_ascii_delim(c)) {
            count++;
        }
    }
    return count;
}

__attribute__((noinline)) void copy_indexed_pos(
    unsigned char * restrict dst,
    const unsigned char * restrict src,
    size_t n
) {
    size_t pos = 0;
    for (size_t i = 0; i < n; i++) {
        dst[pos++] = src[i];
    }
}

int main(void) {
    const unsigned char xml[] = "<tag attr=\"a & b\">\n\ttext\r</tag>";
    unsigned char out[sizeof(xml)];
    copy_indexed_pos(out, xml, sizeof(xml));
    for (size_t i = 0; i < sizeof(xml); i++) {
        if (out[i] != xml[i]) abort();
    }
    if (count_delims(out, sizeof(out) - 1) != 11) abort();
    return 0;
}
