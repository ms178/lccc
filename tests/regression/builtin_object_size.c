/* GP-18: object extents must not be pointer-sized recovery layouts.
 * No libc: the same independent contracts run on all four supported targets.
 * Unknown answers are tested only where no exact extent can be proven.
 */
typedef __SIZE_TYPE__ size_t;
#define UNKNOWN ((size_t)-1)
#define BOS(p, k) __builtin_object_size((p), (k))
#define DBOS(p, k) __builtin_dynamic_object_size((p), (k))
#define REQUIRE(c, n) do { if (!(c)) return (n); } while (0)

struct record { int pad; char bytes[7]; long long tail; };
struct flexible { unsigned n; unsigned char bytes[]; };
struct empty { char bytes[0]; };
union choice { char bytes[7]; long long word; };
static struct flexible image = {3, {11, 22, 33}};
static volatile size_t runtime_size = 23;
static unsigned effects;

__attribute__((noinline)) int static_vla(size_t n) {
    char bytes[n];
    REQUIRE(BOS(bytes, 0) == UNKNOWN, 1);
    REQUIRE(BOS(bytes, 1) == UNKNOWN, 2);
    REQUIRE(BOS(bytes, 2) == 0 && BOS(bytes, 3) == 0, 3);
    REQUIRE(BOS(&bytes, 0) == UNKNOWN, 4);
    return 0;
}

__attribute__((noinline)) int incomplete(struct flexible *p) {
    REQUIRE(BOS(p->bytes, 0) == UNKNOWN, 5);
    REQUIRE(BOS(p->bytes, 1) == UNKNOWN, 6);
    REQUIRE(BOS(p->bytes, 2) == 0 && BOS(p->bytes, 3) == 0, 7);
    return 0;
}

int main(void) {
    char a[24];
    struct record r;
    struct flexible f;
    struct empty z;
    union choice u;
    char matrix[3][5];
    size_t member_offset = __builtin_offsetof(struct record, bytes);
    void *unknown = (void *)(unsigned long)(unsigned char)(unsigned long)a;
    int result;
    /* The cast must be audited in the query, not hidden in a local load. */
    REQUIRE(BOS((void *)(unsigned long)(unsigned char)(unsigned long)a, 0) == UNKNOWN, 10);
    REQUIRE(DBOS((void *)(unsigned long)(unsigned char)(unsigned long)a, 1) == UNKNOWN, 11);
    REQUIRE(BOS((void *)(unsigned long)(unsigned char)(unsigned long)a, 2) == 0, 12);
    REQUIRE(BOS(unknown, 0) == UNKNOWN, 13);
    REQUIRE(BOS((void *)(unsigned long)a, 0) == sizeof(a), 14);
    REQUIRE(BOS(&*a, 0) == sizeof(a) && DBOS(&*a, 1) == sizeof(a), 15);
    REQUIRE(BOS((&r)->bytes, 0) == sizeof(r) - member_offset, 16);
    REQUIRE(BOS(&(&r)->bytes[2], 0) == sizeof(r) - member_offset - 2, 17);
    REQUIRE(BOS(&(&r)->bytes[2], 1) == 5, 18);
    REQUIRE(BOS((&u)->bytes, 0) == sizeof(u) && BOS((&u)->bytes, 1) == 7, 19);
    REQUIRE(BOS(matrix[1], 0) == 10, 20);
    REQUIRE(BOS(&matrix[1][2], 0) == 8 && BOS(&matrix[1][2], 1) == 3, 21);
    REQUIRE(BOS(&2[matrix[1]], 1) == 3, 22);
    REQUIRE(BOS(z.bytes, 0) == 0 && BOS(z.bytes, 1) == 0, 23);
    REQUIRE(BOS(f.bytes, 0) == 0 && BOS(f.bytes, 1) == 0, 24);
    REQUIRE(BOS(image.bytes, 0) == 3 && BOS(image.bytes, 1) == 3, 25);
    REQUIRE(BOS(a + 25, 0) == 0 && DBOS(a + 25, 0) == 0, 26);
    /* GCC at O0 may decline this proof; neither answer may wrap into an
     * invented finite positive extent. Candidate saturation is unit-tested. */
    REQUIRE((BOS(a - 1, 0) == 0 || BOS(a - 1, 0) == UNKNOWN) &&
            (DBOS(a - 1, 0) == 0 || DBOS(a - 1, 0) == UNKNOWN) &&
            BOS(a - 1, 2) == 0, 27);
    REQUIRE(BOS(a + 24, 0) == 0, 28);
    REQUIRE(BOS(1 ? a : r.bytes, 0) == 24, 29);
    REQUIRE(BOS(0 ? a : r.bytes, 1) == 7, 30);
#if !defined(__clang__)
    /* GCC treats effects as unknown; Clang may retain an unevaluated size. */
    REQUIRE(BOS((++effects, a), 0) == UNKNOWN && effects == 0, 31);
#endif
    REQUIRE(effects == 0, 32);
#if !defined(__clang__)
    REQUIRE(BOS(a, (effects++, 1)) == 24 && effects == 1, 33);
    REQUIRE(DBOS(a, (effects++, 1) + 1) == 24 && effects == 2, 34);
    REQUIRE(BOS(a, (int)(effects++, 2.9)) == 24 && effects == 3, 35);
    REQUIRE(BOS(a, (effects++ & 0) + 1) == 24 && effects == 4, 36);
    REQUIRE(DBOS(a, (effects++ * 0) + 1) == 24 && effects == 5, 37);
#endif
    result = static_vla(runtime_size);
    if (result) return result;
    result = incomplete(&image);
    if (result) return result;
    return 0;
}
