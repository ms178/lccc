/* A builtin spelling is not permission to bypass an ordinary local binding. */
typedef __SIZE_TYPE__ size_t;
extern size_t __builtin_object_size(const void *, int);
extern size_t __builtin_dynamic_object_size(const void *, int);
static unsigned calls;
static size_t ordinary(const void *p, int mode) {
    ++calls;
    return 100 + *(const unsigned char *)p + (unsigned)mode;
}
int main(void) {
    unsigned char byte = 7;
    int mode = 5;
    {
        size_t (*__builtin_object_size)(const void *, int) = ordinary;
        if (__builtin_object_size(&byte, ++mode) != 113 || calls != 1 || mode != 6) return 1;
    }
    {
        typedef size_t query(const void *, int);
        query *__builtin_dynamic_object_size = ordinary;
        if (__builtin_dynamic_object_size(&byte, ++mode) != 114 || calls != 2 || mode != 7) return 2;
    }
#if !defined(__clang__)
    {
        size_t __builtin_object_size(const void *p, int k) {
            return ordinary(p, k) + 1000;
        }
        if (__builtin_object_size(&byte, ++mode) != 1115 || calls != 3 || mode != 8) return 3;
    }
#endif
    /* After the shadow ends the declared compiler interface is restored. */
    if (__builtin_object_size(&byte, 0) != 1) return 4;
    if (__builtin_dynamic_object_size(&byte, 0) != 1) return 5;
    return 0;
}
